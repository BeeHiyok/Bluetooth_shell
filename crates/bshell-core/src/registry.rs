//! 会话注册表：让会话**活在执行端**，而不是活在连接上。
//!
//! ## 为什么要有这个模块
//!
//! 原来一条连接就等于一个会话：蓝牙一断（切后台、走远、换链路），连接没了，
//! 会话跟着结束，跑了一半的任务被杀。用户看到的是「断了，重来」。
//!
//! 现在会话是执行端的一个**对象**，连接只是它的一个可换的「窗口」：
//!
//! ```text
//!   连接（可断可换）            会话（活在执行端，不随连接走）
//!        |                            |
//!        |  SESSION_ATTACH ---------> |  附身：回放历史 + 开始实时转发
//!        |  <------- SESSION_REPLAY   |  补齐断线期间攒下的输出
//!        |                            |  ring（最近 512KB）+ 日志文件（不上限）
//!        |  SESSION_DETACH ---------> |  脱附：**会话照常跑**，输出继续攒
//!        |                            |
//!        |  SESSION_KILL -----------> |  真的结束它（唯一会动手的一条）
//! ```
//!
//! ## 三条设计约束（踩过就知道为什么）
//!
//! 1. **读线程永远不阻塞**。原来的读线程直接往连接里写，写不进去就退出——
//!    一个慢客户端就能把会话拖死；更糟的是读线程一停，PTY 主端没人读，
//!    内核缓冲满了之后**后台任务自己的 `write` 会被卡死**（用户看到的是
//!    「命令卡住了」）。现在输出只做三件事：进 ring、落日志、（有人附着时）
//!    转发。转发失败只 **detach**，会话继续跑、读线程继续读。
//! 2. **顺序号就是字节偏移**。`seq` 单调递增，每来一个字节加一。客户端只要
//!    记住「我已经显示到第 n 个字节」，重连时就能精确接上——不需要任何
//!    额外的确认协议。
//! 3. **回放靠两段存储**：ring 只有最近的（快，但会丢最老的），日志全都有
//!    （慢，但完整）。客户端落后得太多时从**日志文件按偏移**补，所以
//!    「日志起点序号」必须记在会话里，才能把序号翻译成文件偏移。

use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use bshell_proto::{Elevate, Message, SessionInfo};

use crate::logging::{Level, Logger};

/// 默认的单会话 ring 上限：512 KiB。
///
/// 够装下一整屏滚动的历史（一屏几十 KB），又不至于因为会话多而吃爆内存。
/// 超上限**丢最老的**——ring 是「快速回放窗口」，不是「完整历史」，
/// 完整历史在日志文件里。
pub const DEFAULT_RING_BYTES: usize = 512 * 1024;

/// 一次附身时允许的最大回放字节数（单次 `SESSION_ATTACH`）。
///
/// 客户端落后 200 MB 时不能一口气把它塞进蓝牙——回放是**流式**的，
/// 客户端随时可以再 `SESSION_ATTACH` 一次接着要（`SESSION_OK` 会告诉它
/// 这次给到哪了）。这个上限只是防止一次请求把执行端长时间占住。
pub const MAX_REPLAY_BYTES: u64 = 16 * 1024 * 1024;

/// 一帧回放数据的最大字节数。
///
/// 比 `DEFAULT_MAX_FRAME` 小得多：蓝牙的 MTU 不大，块太大会让交互变卡，
/// 而且执行端的 `max_frame` 是可配的（可能小到 256 字节），调用方会再夹一次。
pub const REPLAY_CHUNK: usize = 64 * 1024;

// ---------------------------------------------------------------------------
// 附身通道
// ---------------------------------------------------------------------------

/// 一个附身客户端能看到的东西。
///
/// 故意做成 trait 而不是直接传 `Sender`：注册表要能**独立于连接**存在
/// （会话比连接活得久），而且这样 `SESSION_*` 的全部逻辑都能在单元测试里
/// 用假 sink 跑一遍，不需要真 PTY、真 socket。
pub trait SessionSink: Send + Sync + 'static {
    /// 发一条消息。失败 = 这条附身通道坏了（调用方只会 detach，不会退会话）。
    fn send_sink(&self, id: u32, message: Message) -> Result<(), String>;

    /// 有没有人在回放。
    ///
    /// **必须诚实**：读线程靠它决定要不要转发实时输出。回放期间转发是**重复
    /// 输出**（客户端会看到同一段字出现两遍），所以宁可漏也要如实报。
    fn replaying(&self) -> bool;

    /// 回放结束（或中断）。
    fn set_replaying(&self, replaying: bool);

    /// 这条通道**已经送出去**的字节序号（回放和实时转发共用的一本账）。
    ///
    /// 返回 `None` = 这个 sink 不记账（测试用的假 sink），调用方就普通转发。
    /// 有它才能保证「回放刚走完的那一段不会被实时转发送第二遍」。
    fn replay_progress(&self) -> Option<Arc<AtomicU64>> {
        None
    }
}

// ---------------------------------------------------------------------------
// 附身令牌
// ---------------------------------------------------------------------------

/// 附身令牌：32 字节随机数。
///
/// **只在会话创建时经已鉴权的 `HELLO_OK` 交给客户端**。它不出现在
/// `SESSION_LIST` / `SESSION_INFO` 里，也**不写日志**——日志是本项目排查问题
/// 时最常被贴出去的东西，凭据不能躺在里面。
///
/// 用 `Arc` 而不是 `[u8; 32]`：校验时可以直接拿引用做定长时间比较，
/// 不需要把秘钥复制到别的地方去；`Clone` 也只是加一次引用计数
/// （会话建立时要从 `SessionCtx` 搬进 `LiveSession`）。
#[derive(Default, Clone)]
pub struct AttachToken(Arc<Mutex<Option<Arc<Vec<u8>>>>>, u64, bool);

impl AttachToken {
    /// 新生成一个 32 字节令牌。
    ///
    /// 顺手记下「这是本次进程第几条连接生成的令牌」（[`next_handshake_seq`]）。
    /// 那个序号**只进日志**，给排查用——真机上出现过「客户端带出去的令牌与
    /// 执行端认的不是同一次握手发的」，而两边日志里没有任何能区分「哪一次」的
    /// 东西。序号本身不是凭据，也不能当身份用。
    pub fn generate() -> AttachToken {
        AttachToken(
            Arc::new(Mutex::new(Some(Arc::new(new_attach_token())))),
            next_handshake_seq(),
            false,
        )
    }

    /// ★ **开放会话**（2026-10-07 用户要求：凭据可选，创建时选）★
    ///
    /// 这条会话**不设令牌** ⇒ [`matches`](Self::matches) 对**任何**输入都返回真
    /// ⇒ 任何连接都能附身 / 脱附 / 改名 / 结束 / 清日志 ✓
    ///
    /// ## 为什么要有它
    ///
    /// 用户原话：「多会话不应该需要凭据才能连接，否则无法在多设备使用同一个
    /// 会话」✓ —— 令牌是**每条会话各自一份**、只在创建它的那条连接的
    /// `SESSION_OK` 里给一次 ✗ ⇒ 另一台设备拿不到 ⇒ 那条会话对它就**永远打不开** ✓
    /// 开放会话正是为「多设备共用一条会话」准备的 ✓。
    ///
    /// ## 为什么用第三个字段而不是「`None` 就是开放」
    ///
    /// `None` 在**现有**语义里是「没设过令牌」⇒ [`matches`](Self::matches)
    /// **一律拒绝** ✓（那句注释写得很明确：「没有凭据」不等于「谁都能进」✓）。
    /// 若把 `None` 直接改成"谁都能进"，所有**还没设过令牌**的会话（例如握手
    /// 中途、或者测试里 `AttachToken::default()` 建出来的）都会突然变成公开的 ✗
    /// —— 那是一次**静默的安全降级** ✓ 绝对不能这么改 ✓。
    /// 所以另开一个显式标志 ✓：**只有明确要求开放的会话**才是开放的 ✓。
    pub fn open() -> AttachToken {
        AttachToken(Arc::new(Mutex::new(None)), 0, true)
    }

    /// 这条会话是不是**开放**的（不校验令牌）。
    pub fn is_open(&self) -> bool {
        self.2
    }

    /// 装一个已知的令牌（测试、以及「从旧会话恢复」用）。
    ///
    /// 序号给 0 = 「不知道是哪一次握手的」（测试里就是这样）。
    pub fn from_bytes(bytes: Vec<u8>) -> AttachToken {
        AttachToken(Arc::new(Mutex::new(Some(Arc::new(bytes)))), 0, false)
    }

    /// 当前令牌。没设过就是 `None`。
    pub fn get(&self) -> Option<Arc<Vec<u8>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// 这个令牌是哪一次握手生成的（0 = 不知道 / 测试里手装的）。
    ///
    /// **只用于日志**。别拿它做任何判断。
    pub fn handshake_seq(&self) -> u64 {
        self.1
    }

    /// 定长时间比较。**没设过令牌的会话一律拒绝**——「没有凭据」不等于
    /// 「谁都能进」。
    ///
    /// ★ 2026-10-07 追加**开放会话**（用户要求：凭据可选）★：
    /// [`is_open`](Self::is_open) 为真时**任何输入都接受** ✓ ——
    /// 那是用户**明确**在创建会话时选的「这条不要凭据」✓
    /// （为的是多设备共用一条会话 ✓ 见 [`AttachToken::open`] ✓）。
    ///
    /// ⚠️ 注意它与下面 `None => false` **不是**同一件事 ✗：
    /// 开放 = **明确选过**的公开会话 ✓；`None` = **没设过令牌**（例如握手
    /// 中途、或者测试里 `default()` 出来的）⇒ 仍然一律拒绝 ✓。
    /// 把这两者混为一谈会是一次静默的安全降级 ✓ 所以分开表达 ✓。
    pub fn matches(&self, presented: &[u8]) -> bool {
        if self.2 {
            return true;
        }
        match self.get() {
            Some(expected) => {
                presented.len() == expected.len()
                    && crate::stream::constant_time_eq(presented, expected.as_slice())
            }
            None => false,
        }
    }
}

// ---------------------------------------------------------------------------
// 会话
// ---------------------------------------------------------------------------

/// 建会话时要用的东西。
pub struct SessionInit {
    /// 32 位十六进制 id。
    pub id: String,
    /// 当前 Unix 秒。
    pub created_at: u64,
    pub elevate: Elevate,
    pub cols: u16,
    pub rows: u16,
    /// 日志文件路径；`None` = 这个会话不落盘（调试/测试用）。
    pub log_path: Option<PathBuf>,
    /// ring 上限（字节）。
    pub ring_bytes: usize,
    /// 附身令牌。**建会话时就给**——`LiveSession` 一旦被 `Arc` 起来，
    /// 再改它就会让「谁拿着有效令牌」变得说不清。
    pub attach_token: AttachToken,
}

/// 会话名称最长多少个**字符**（不是字节）。
///
/// 中文一个字算一个：用户写「构建 环境」是 5 个字符、十几个字节——
/// 按字节截会把中文名字腰斩成半个字（UTF-8 中间截断还会得到非法序列）。
pub const SESSION_NAME_MAX_CHARS: usize = 24;

/// 清洗用户给的会话名称。**执行端负责**，客户端不该假设一定清过。
///
/// * 去首尾空白（含 `\n` / `\t` / 全角空格之类，`char::is_whitespace` 全覆盖）；
/// * 丢掉**控制字符**（`\n` / `\r` 是**行**分隔符，`\t` 是**字段**分隔符——
///   它们会把 `SESSION_INFO` 那一行拆坏，那是协议层的硬约束）；
/// * 按**字符数**截到 [`SESSION_NAME_MAX_CHARS`]；
/// * 全空 ⇒ `None`（= 没有名字，和「清除名称」是同一个状态）。
///
/// 返回 `None` 和返回 `Some("")` 在这里没有区别，统一成 `None` 少一种状态。
pub fn sanitize_session_name(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        // 控制字符一律不要：`\t` 拆字段、`\n`/`\r` 拆行，其余（退格、响铃…）
        // 显示出来是乱码。真要显示控制字符的地方不存在，直接丢最省事。
        .filter(|c| !c.is_control())
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    let capped: String = trimmed.chars().take(SESSION_NAME_MAX_CHARS).collect();
    if capped.is_empty() {
        None
    } else {
        Some(capped)
    }
}

/// 一个还活着的会话。
pub struct LiveSession {
    /// 32 位十六进制 id。
    pub id: String,
    pub created_at: u64,
    /// 最后一次产出输出的时间（Unix 秒）。
    pub last_activity: AtomicU64,
    pub elevate: Elevate,
    pub cols: u16,
    pub rows: u16,
    /// 已经产出的**总**字节数 = 下一个字节的序号。
    ///
    /// 和 ring 共用一把锁，这样「追加字节」和「推进序号」是一个原子动作——
    /// 分开加锁的话，读者会看到「长度变了但序号没变」这种中间态。
    seq: AtomicU64,
    ring: Mutex<VecDeque<u8>>,
    /// ring 上限（字节）。每个会话独立，会话之间互不影响。
    ring_cap: AtomicUsize,
    /// 日志文件里**第一个**字节的序号。
    ///
    /// 正常情况下是 0。会话重建日志（进程重启后接上旧文件）时才不为 0，
    /// 那时候「文件偏移 = seq - log_start_seq」。
    log_start_seq: AtomicU64,
    log: Mutex<Option<File>>,
    /// 日志文件字节数（**不设上限**，只在 `SESSION_INFO` 里报出去）。
    log_bytes: AtomicU64,
    /// 日志文件的绝对路径（报给客户端，它要打开来看）。
    log_path: Option<PathBuf>,
    /// 现在是谁附在上面。同一时刻只有一个（第二个 ATTACH 会顶掉第一个）。
    attached: Mutex<Option<Arc<dyn SessionSink>>>,
    /// 实时转发的**下限**：序号小于它的字节不转。
    ///
    /// 附身时把它抬到「回放起点」，回放期间的实时转发就自动被挡住；
    /// 回放结束后剩下的正好是从起点往后的全部内容。
    forward_floor: AtomicU64,
    /// **附身令牌**：32 字节随机数，只在会话创建时经已鉴权的 `HELLO_OK`
    /// 交给客户端。`ATTACH` / `DETACH` / `KILL` 一律校验它。
    pub attach_token: AttachToken,
    /// 会话结束时要不要「先礼后兵」。PTY 会话为 true（敲 `exit`），
    /// 管道式会话为 false（关 stdin 就是礼）。
    pub graceful_kill: AtomicBool,
    /// 有人已经**要求**结束这个会话（`SESSION_KILL`）。
    ///
    /// 它只是「有人要求过」的标记（日志/排查用），**不代表可以动手**：
    /// 真正授权回收线程收尸的是 [`force_kill`](Self::force_kill)。
    pub kill_requested: AtomicBool,
    /// **唯一**授权回收线程动手结束进程的信号（`SESSION_KILL` 走
    /// [`request_end`](Self::request_end) 时置位）。
    ///
    /// ⚠️ **为什么必须有它**（2026-10-06 真机缺陷）：
    ///
    /// 回收线程原来把「等了 2000 ms 还没走」等同于「该杀」，于是**客户端一断开
    /// 就数到 2000 ms 然后 `child.kill()`**——那是 SIGKILL，日志上留下
    /// `exited with code 137`。断开是**脱附**，绝不许杀解释器。
    ///
    /// 所以现在的判据是**意图**而不是**时间**：
    ///
    /// * `false`（默认，断开 / 恢复出厂之前的任何时刻）⇒ 回收线程只 `wait`，
    ///   一个信号都不发。解释器爱活多久活多久。
    /// * `true`（只有 `request_end` 置位 = 用户显式 `SESSION_KILL`、
    ///   一键清理、特权会话清理，或执行端自己退出）⇒ 回收线程在
    ///   `KILL_GRACE` 之后还没等到它走，才动粗。
    ///
    /// **一条会话从建到死，只有这三种显式销毁路径能让它变成 `true`**；
    /// 没有任何一条时间/超时路径能改它。
    ///
    /// 两种会话都要它：PTY 会话是主要使用者（主端还在，进程可能赖着不走），
    /// 管道式会话同样需要——`request_end` 那一步是**关 stdin + 杀进程树**，
    /// 万一 `terminate_tree` 在安卓上杀不动 root 子进程，这就是回收线程
    /// 唯一的兜底出口。
    pub force_kill: AtomicBool,
    /// 用户给这条会话取的名字；`None` = 没有名字。
    ///
    /// ## 为什么不落盘（**别以为这是漏了**）
    ///
    /// 名字**不写进会话目录**，也不进日志文件。理由：会话本身就是**内存对象**
    /// ——执行端一重启，会话连同它的解释器、ring、序号全部消失（客户端会通过
    /// `boot_id` 看出来），名字跟着会话一起消失是**一致的语义**。单独把名字
    /// 落盘反而会留下「有名字、没会话」的孤儿记录，下次还得判断它属于谁。
    ///
    /// 所以：名字的生命周期 = 会话的生命周期，就这么简单。
    ///
    /// 并发上只需要一把小锁：改名是低频操作，读它的地方（`info()`）也只在
    /// 会话列表 / 单条应答时走一趟。**别把它做成 `AtomicPtr` 之类的花活**。
    pub name: Mutex<Option<String>>,
    /// PTY 会话的主端。**连接断开之后必须留在这里**。
    ///
    /// ⚠️ 这是「保活到底成不成立」的关键一项：主端一 `close`，从端就收到
    /// `SIGHUP`，解释器和它手底下的作业**全部跟着死**——那就不是保活，
    /// 只是把断开动作推迟了几毫秒。所以 v2 断开时这个字段要**从会话循环里
    /// 搬进来**（而不是被 drop 掉），直到会话真的结束才关。
    #[cfg(unix)]
    pub pty: Mutex<Option<crate::posix::pty::Pty>>,
    /// 会话的主进程。留在这里是为了**回收**（不 `wait` 就是僵尸）。
    pub child: Mutex<Option<std::process::Child>>,
    /// 解释器的标准输入（管道式会话用）。结束会话时先关它，
    /// 让解释器有机会自己把收尾命令写完再退出。
    pub stdin: Mutex<Option<std::process::ChildStdin>>,
    /// **进程树控制**（Windows 上是 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 的作业对象）。
    ///
    /// ⚠️ **这个字段是保活在 Windows 上能不能成立的关键。**
    ///
    /// 作业对象设了「最后一个句柄关闭时杀掉整棵树」。会话循环收尾时如果把
    /// 它跟着局部变量一起 drop，那**整棵树当场被杀**——症状是「客户端一断开，
    /// 会话就没了」，而且日志上看起来一切正常（进程「自己退出了」，退出码 0）。
    ///
    /// 所以断线时必须把它**搬进会话**，和 `pty` / `child` 一样托管起来；
    /// 只有会话真的结束（`SESSION_KILL`、或者执行端自己退出）才允许关。
    pub tree: Mutex<Option<crate::win::ProcessTree>>,
    /// 这张表是自己所在的那张。
    ///
    /// 只有一处用途：**回收线程在解释器自己退出之后把会话从表里摘掉**
    /// （见 [`crate::session`] 的 `spawn_reaper`）。没有它的话，「敲了 `exit`」
    /// 的会话会一直挂在 `SESSION_LIST` 里——客户端看到一个永远结束不了的会话。
    ///
    /// `Weak` 是刻意的：表持有会话，会话再强引用表就成了环，谁都释放不掉。
    /// 表没了（执行端在关）就什么都不用摘——那时候整个进程都要走了。
    ///
    /// 直接存 `Weak` 而不是 `Weak::new()`（那个构造函数只在 nightly 上）：
    /// 没设过就是 `None`，语义正好是「还不知道自己属于哪张表」。
    registry: Mutex<Option<std::sync::Weak<SessionRegistry>>>,
}

/// 打开（必要时建出）会话日志文件：**只追加，不截断**。
///
/// 专门抽出来，是因为截断之后需要**重开一个新句柄**（见
/// [`LiveSession::truncate_log`]）——两处必须打开成同一个样子，否则
/// 会出现「重开之后就写不进去了」这种只在某一台上复现的问题。
fn open_log_file(path: &Path) -> Option<File> {
    OpenOptions::new().create(true).append(true).open(path).ok()
}

impl LiveSession {
    /// 造一个会话。`ring_bytes == 0` 用 [`DEFAULT_RING_BYTES`]。
    pub fn open(init: SessionInit) -> Arc<LiveSession> {
        let log = init.log_path.as_ref().and_then(|p| open_log_file(p));
        Arc::new(LiveSession {
            id: init.id,
            created_at: init.created_at,
            last_activity: AtomicU64::new(init.created_at),
            elevate: init.elevate,
            cols: init.cols,
            rows: init.rows,
            seq: AtomicU64::new(0),
            ring: Mutex::new(VecDeque::new()),
            ring_cap: AtomicUsize::new(if init.ring_bytes == 0 {
                DEFAULT_RING_BYTES
            } else {
                init.ring_bytes
            }),
            log_start_seq: AtomicU64::new(0),
            log: Mutex::new(log),
            log_bytes: AtomicU64::new(0),
            log_path: init.log_path,
            attached: Mutex::new(None),
            forward_floor: AtomicU64::new(0),
            attach_token: init.attach_token,
            graceful_kill: AtomicBool::new(false),
            kill_requested: AtomicBool::new(false),
            force_kill: AtomicBool::new(false),
            // 建会话时没有名字（`SESSION_RENAME` 才会给）。
            name: Mutex::new(None),
            #[cfg(unix)]
            pty: Mutex::new(None),
            child: Mutex::new(None),
            stdin: Mutex::new(None),
            tree: Mutex::new(None),
            registry: Mutex::new(None),
        })
    }

    /// 把这个会话记上「它属于哪张表」。
    ///
    /// [SessionRegistry::insert] 会调它（建会话的路径都经过 `insert`）。
    /// 单独开一个方法是为了测试能造一个「入过表」的会话，而不用真起一套服务。
    pub fn set_registry(&self, registry: &Arc<SessionRegistry>) {
        self.set_registry_weak(Arc::downgrade(registry));
    }

    /// 自己所在的那张表（还没入过表、或者表已经被 drop 时是 `None`）。
    ///
    /// 回收线程用它把「解释器已经走了」的会话从表里摘掉。
    pub fn owning_registry(&self) -> Option<Arc<SessionRegistry>> {
        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|w| w.upgrade())
    }
}

impl LiveSession {
    /// 同 [`set_registry`](Self::set_registry)，但收的是已经降级好的弱引用。
    ///
    /// 存在的理由很实际：`insert` 手里只有 `&self`（`Arc<SessionRegistry>`
    /// 是自己），拿不到自己的那个 `Arc` 去 `downgrade`——
    /// `Arc::downgrade(self)` 里的 `self` 就是它，正好省一次 `clone`。
    pub(crate) fn set_registry_weak(&self, registry: std::sync::Weak<SessionRegistry>) {
        *self.registry.lock().unwrap_or_else(|e| e.into_inner()) = Some(registry);
    }

    /// 下一个字节的序号 = 已经产出的总字节数。
    pub fn total_seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    /// ring 里最老的字节的序号。
    pub fn ring_start_seq(&self) -> u64 {
        self.seq
            .load(Ordering::Acquire)
            .saturating_sub(self.ring_len() as u64)
    }

    /// ring 现在装了多少字节。
    pub fn ring_len(&self) -> usize {
        self.ring.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// 日志文件字节数（未落盘时为 0）。
    pub fn log_bytes(&self) -> u64 {
        self.log_bytes.load(Ordering::Acquire)
    }

    /// 日志里第一个字节的序号。
    pub fn log_start_seq(&self) -> u64 {
        self.log_start_seq.load(Ordering::Acquire)
    }

    /// 现在有没有人附着。
    pub fn attached(&self) -> bool {
        self.attached
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// 当前的附身通道。
    pub fn sink(&self) -> Option<Arc<dyn SessionSink>> {
        self.attached
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 元数据快照，给 `SESSION_INFO` / `SESSION_LIST` 用。
    ///
    /// **不含 `attach_token`**：枚举结果走的是「刚接上、还没附身」的窗口，
    /// 不该把凭据摊在上面。
    pub fn info(&self) -> SessionInfo {
        let total = self.total_seq();
        let ring_len = self.ring_len() as u64;
        SessionInfo {
            id: self.id.clone(),
            created_at: self.created_at,
            last_activity: self.last_activity.load(Ordering::Acquire),
            elevate: self.elevate,
            cols: self.cols,
            rows: self.rows,
            attached: self.attached(),
            log_bytes: self.log_bytes(),
            ring_bytes: ring_len,
            total_seq: total,
            ring_start_seq: total.saturating_sub(ring_len),
            log_start_seq: self.log_start_seq(),
            // 空串 = 这个会话没落盘，客户端退化成「只有内存回放」。
            log_path: self
                .log_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            // ⚠️ 这里**一律 false**：`own` 是**请求方相对**的属性
            // （「这一条是不是发起本次请求那条连接的自动会话」），
            // 单看一条会话是算不出来的——得有「谁在问」这个上下文。
            // 标 true 的唯一地方是 `crate::session` 处理 `SESSION_LIST` 时
            // （见 `sessions_with_own`）。默认 false 保证「谁忘了标，也只是
            // 少一个提示，不会把别人的会话误报成自己的」。
            own: false,
            // 第 15 个字段：名称。`None` 编成空串（= 没有名字）。
            name: self.name().unwrap_or_default(),
        }
    }

    /// 这条会话的名字；`None` = 没有名字。
    pub fn name(&self) -> Option<String> {
        self.name
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 设置（或清除）名称。`None` 与 `Some("")` 都表示**清除**。
    ///
    /// 存进去的一定是 [`sanitize_session_name`] 的产物——清洗放在这一层，
    /// 免得每个调用点各写一遍（漏一处就会有一条会话带着 `\t` 混进字段行）。
    ///
    /// ⚠️ 改名**不碰任何别的东西**：不摘表、不结束、不动 `total_seq`、
    /// 不影响 `attached`。它只是换了一个字符串。
    pub fn set_name(&self, raw: Option<&str>) {
        let cleaned = raw.and_then(sanitize_session_name);
        *self.name.lock().unwrap_or_else(|e| e.into_inner()) = cleaned;
    }

    // -----------------------------------------------------------------------
    // 产出（读线程调，**绝不阻塞**）
    // -----------------------------------------------------------------------

    /// 会话产出了一段输出。
    ///
    /// 做三件事，一件都不能少：
    ///
    /// 1. 追加进 ring（超上限丢最老的）
    /// 2. 追加进日志文件（不设上限；失败就关掉文件、不再重试——不能因为
    ///    磁盘满了就把会话搞死）
    /// 3. 有人附着且不在回放时，转发给他；**转发失败只 detach**
    ///
    /// 返回 `(实际转发的起始序号, 是否真的转发出去)`。
    pub fn write_output(&self, log: &Logger, data: &[u8]) -> (u64, bool) {
        self.write_output_from(log, data, None)
    }

    /// 同 [`LiveSession::write_output`]，但由调用方**自己保证** `[.., already_sent)`
    /// 已经在这条连接上送过了（比如它刚做完回放）。
    ///
    /// **为什么需要它**：回放是「读历史 → 写连接」两步，中间有一段时间新输出
    /// 会同时从两条路冲向客户端（回放的那段 + 实时转发的那段），客户端就会
    /// 看到重复的字。实时转发认出「这段我已经给过了」就不再送第二遍。
    ///
    /// `already_sent` 只该来自**同一条连接**的回放；别的连接的进度与这里无关。
    pub fn write_output_from(
        &self,
        log: &Logger,
        data: &[u8],
        already_sent: Option<&AtomicU64>,
    ) -> (u64, bool) {
        if data.is_empty() {
            return (self.total_seq(), false);
        }
        let start = self.append(data);
        self.last_activity.store(now_unix(), Ordering::Release);

        // ① 回放窗口内的字节由回放负责送；实时转发再送一遍就是重复输出。
        let floor = self.forward_floor.load(Ordering::Acquire);
        if start < floor {
            return (start, false);
        }
        // ② 同一条连接已经送过的部分（回放刚走完，实时转发还在追）也不重复送。
        let skip = match already_sent {
            Some(at) => (at.load(Ordering::Acquire)).saturating_sub(start),
            None => 0,
        };
        if skip >= data.len() as u64 {
            return (start, false);
        }
        let data = &data[skip as usize..];
        let start = start + skip;

        let sink = self.attached.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(sink) = sink else {
            return (start, false);
        };
        // 回放期间不转发：客户端正在接历史，插一段新的进去就乱了。
        if sink.replaying() {
            return (start, false);
        }
        let msg = Message::SessionReplay {
            id: self.id.clone(),
            seq_start: start,
            data: data.to_vec(),
        };
        match sink.send_sink(0, msg) {
            Ok(()) => {
                if let Some(at) = already_sent {
                    at.store(start + data.len() as u64, Ordering::Release);
                }
                (start, true)
            }
            Err(e) => {
                // **只脱附，不退会话**——这是「读线程永远不阻塞」的关键一步：
                // 客户端写不进去（蓝牙断了）不该把会话搞死。
                self.detach_sink(&sink);
                crate::logf!(
                    log,
                    Level::Warn,
                    "session {} forwarding failed ({e}); detached, the session keeps running",
                    self.id
                );
                (start, false)
            }
        }
    }

    /// 追加到 ring + 日志，返回起始序号。
    fn append(&self, data: &[u8]) -> u64 {
        let mut ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
        let start = self.seq.load(Ordering::Acquire);
        ring.extend(data.iter().copied());
        let cap = self.ring_cap.load(Ordering::Acquire).max(1);
        if ring.len() > cap {
            let drop = ring.len() - cap;
            ring.drain(..drop);
        }
        // 先推进序号再放锁：读者看到「序号已经包含这段」时，ring 里一定也有它。
        self.seq.store(start + data.len() as u64, Ordering::Release);
        drop(ring);

        self.append_log(data);
        start
    }

    /// 写日志。失败**不致命**：日志是「完整历史」，不是「会话能不能跑」的前提。
    ///
    /// ⚠️ **每写一次就 flush 一次**（2026-10-06 实测）：
    /// 「断开之后会话日志文件继续增长」是保活的核心判据，而判据是靠
    /// **从外部看文件长度**来读的。不 flush 的时候文件长度是 OS 缓冲的
    /// 函数：实测出现过服务端已经报 `48 byte(s) recorded`、磁盘上仍是
    /// **0 字节**（读的人会直接判成「保活没落盘」）；进程被杀还会丢掉最后
    /// 一段历史。一次 `flush` 的开销远小于「判据读不出来」的代价。
    fn append_log(&self, data: &[u8]) {
        let mut guard = self.log.lock().unwrap_or_else(|e| e.into_inner());
        let Some(file) = guard.as_mut() else {
            return;
        };
        if file.write_all(data).is_err() || file.flush().is_err() {
            // 盘满了 / 被删了：关掉它，后面不再重试。
            *guard = None;
            return;
        }
        let written = self.log_bytes.load(Ordering::Acquire) + data.len() as u64;
        self.log_bytes.store(written, Ordering::Release);
    }

    // -----------------------------------------------------------------------
    // 回放
    // -----------------------------------------------------------------------

    /// 从 `from_seq` 起读一段，**优先 ring，落后太多就回日志文件**。
    ///
    /// 返回 `(实际起始序号, 数据)`。`from_seq` 太老（ring 里已经没了、日志又
    /// 从更晚的地方开始）时，返回的是**能给的最早**位置——调用方必须如实
    /// 把这个序号报给客户端（`SESSION_OK.next_seq` / `SESSION_REPLAY.seq_start`），
    /// 客户端据此知道中间丢了一段，而不是悄悄错位。
    ///
    /// ## `max == 0`：**只问起点，不读数据**
    ///
    /// `LiveSession::attach` 就是拿 `read_from(from_seq, 0)` 来定「回放从哪开始」
    /// 的。所以 `max == 0` 这一支必须给出**和真读时一致的起点**。
    ///
    /// 这里连踩过两个坑（都是同一条测试报出来的，
    /// `ring_overflow_keeps_the_newest_bytes_and_the_sequence_stays_continuous`
    /// 与 `a_client_that_fell_behind_is_told_the_real_start`）：
    ///
    /// 1. `read_log` 开头是 `if max == 0 { return None }`，于是「日志能不能覆盖
    ///    这一段」这个**起点问题**被「这次不用读」这个**数据问题**连带答成了
    ///    「不能」 ⇒ 起点退回 ring 起点 ⇒ 日志里明明有的那段被当成丢了
    ///    （`start=9102`，期望 0）。
    /// 2. 反过来**只**看 `from_seq` 与 `log_start_seq` 的先后也不行：日志
    ///    **不存在或者被清空了**的时候，按这个口径会如实报 `from_seq`，
    ///    等于向客户端承诺一段根本给不出来的历史
    ///    （`a_client_that_fell_behind_is_told_the_real_start` 报
    ///    「the reported start (0) must not be older than the ring's start (3489)」）。
    ///
    /// 所以判据是**日志文件真的覆盖得到 `from_seq`**：文件长度 > 请求偏移，
    /// 而不是「日志起点不晚于它」。覆盖不到就老实报最早能给的（ring 起点）。
    pub fn read_from(&self, from_seq: u64, max: usize) -> (u64, Vec<u8>) {
        let total = self.total_seq();
        let want = from_seq.min(total);
        let ring_start = self.ring_start_seq();
        if want >= ring_start {
            let read = self.read_ring(want, max);
            return (read.start_seq, read.data);
        }
        // 落后于 ring 起点：先从日志补（真读）。
        if let Some(read) = self.read_log(want, max) {
            return (read.start_seq, read.data);
        }
        // 这次不读（`max == 0`）：只回答「起点在哪」。
        if max == 0 && self.log_covers(want) {
            return (want, Vec::new());
        }
        // 日志覆盖不到（不落盘、被清过、还没写到那里）：如实报最早能给的起点。
        let read = self.read_ring(ring_start, max);
        (read.start_seq, read.data)
    }

    /// 日志文件**真的**覆盖得到 `from_seq` 吗（能给出从它开始的一段）。
    ///
    /// 实现在**写侧那把锁**下读文件长度：文件正在被同一个进程追加，
    /// 拿 `log_bytes` 之外的第二个真相只会让判断摇摆（两者本来就可能差一拍）。
    fn log_covers(&self, from_seq: u64) -> bool {
        let guard = self.log.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            // 不落盘：那就什么都覆盖不到。
            return false;
        }
        let log_start = self.log_start_seq();
        if from_seq < log_start {
            // 这一段在清日志时被丢掉了。
            return false;
        }
        self.log_path
            .as_ref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map(|m| m.len() > from_seq - log_start)
            .unwrap_or(false)
    }

    /// 从 ring 里取 `[from_seq, ...)` 最多 `max` 字节。
    fn read_ring(&self, from_seq: u64, max: usize) -> RingRead {
        let ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
        let start = self
            .seq
            .load(Ordering::Acquire)
            .saturating_sub(ring.len() as u64);
        let begin = from_seq.max(start);
        let skip = (begin - start) as usize;
        if skip >= ring.len() || max == 0 {
            return RingRead {
                start_seq: begin,
                data: Vec::new(),
            };
        }
        let take = (ring.len() - skip).min(max);
        let data: Vec<u8> = ring.iter().skip(skip).take(take).copied().collect();
        RingRead {
            start_seq: begin,
            data,
        }
    }

    /// 从日志文件按偏移补。**能对齐到行首就对齐**。
    ///
    /// 为什么非要对齐：客户端拿到的片段如果从某一行中间开始，终端上就会先
    /// 出现半截旧字（正是本项目一直在避免的那类错位）。往前找到最近的 `\n`，
    /// 从它后面开始；找不到就老实从头给，并把真实的起点序号报回去。
    ///
    /// 最多往前找 `LINE_ALIGN_SCAN` 字节，避免在一段没有换行的二进制输出里
    /// 扫一个大文件。
    ///
    /// ## 为什么这里**重新开一个只读句柄**
    ///
    /// 写句柄是以 `append` 打开的（**只有写权限，没有读权限**）。拿它去
    /// `read` 会一直失败——而这个失败曾经被 `Err(_) => break` 静默吃掉，
    /// 表现成「日志文件明明有 18 字节，回放却拿到空数组」。
    /// 分开两个句柄还顺带解决了另一件事：读操作不会再把写句柄的文件位置
    /// 带跑（那会让后续 `append` 写到错的地方）。
    fn read_log(&self, from_seq: u64, max: usize) -> Option<RingRead> {
        const LINE_ALIGN_SCAN: u64 = 64 * 1024;
        if max == 0 {
            return None;
        }
        let path = self.log_path.clone()?;
        let mut file = File::open(&path).ok()?;
        let log_start = self.log_start_seq();
        if from_seq < log_start {
            return None;
        }
        let offset = from_seq - log_start;
        let size = file.metadata().ok()?.len();
        if offset >= size {
            return None;
        }

        // 对齐到行首。
        let mut begin = offset;
        if begin > 0 {
            let back = begin.min(LINE_ALIGN_SCAN);
            let mut probe = vec![0u8; back as usize];
            file.seek(SeekFrom::Start(begin - back)).ok()?;
            let read = file.read(&mut probe).ok()?;
            probe.truncate(read);
            match probe.iter().rposition(|b| *b == b'\n') {
                Some(pos) => begin = begin - back + pos as u64 + 1,
                None => begin = begin - back,
            }
        }

        let want = ((size - begin).min(max as u64)) as usize;
        let mut buf = vec![0u8; want];
        file.seek(SeekFrom::Start(begin)).ok()?;
        let mut filled = 0usize;
        while filled < buf.len() {
            match file.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        buf.truncate(filled);
        Some(RingRead {
            start_seq: log_start + begin,
            data: buf,
        })
    }

    // -----------------------------------------------------------------------
    // 附身 / 脱附
    // -----------------------------------------------------------------------

    /// 把 `sink` 附到这个会话上，返回**回放计划**。
    ///
    /// **重复 ATTACH 是幂等的**：新的顶掉旧的（旧的那条只会发现写不进去、
    /// 自己 detach，不会把新的挤掉——见 [`LiveSession::detach_sink`]）。
    ///
    /// 顺序很重要：
    ///
    /// 1. 先关掉实时转发（`forward_floor = 回放起点`），免得回放和实时转发
    ///    把同一段字节送两遍
    /// 2. 再把 sink 挂上去
    /// 3. 调用方回放完必须调 [`LiveSession::finish_attach`]，否则这个会话
    ///    就永远不再转发实时输出了
    pub fn attach(&self, sink: Arc<dyn SessionSink>, from_seq: u64) -> AttachGranted {
        let (replay_start, _) = self.read_from(from_seq, 0);
        self.forward_floor.store(replay_start, Ordering::Release);
        sink.set_replaying(true);
        let previous = self
            .attached
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(sink);
        AttachGranted {
            replay_start,
            total_seq: self.total_seq(),
            replaced_previous: previous.is_some(),
        }
    }

    /// 回放结束，恢复实时转发。
    pub fn finish_attach(&self) {
        if let Some(sink) = self.sink() {
            sink.set_replaying(false);
        }
    }

    /// 脱附。**会话不受任何影响**：解释器、前台作业、输出落盘全部继续。
    ///
    /// 只有 `sink` 就是当前那个才摘——否则会把「刚附上来的新客户端」误摘掉
    /// （旧客户端的读线程发现写不进去时，正好会走到这里）。
    pub fn detach_sink(&self, sink: &Arc<dyn SessionSink>) -> bool {
        let mut guard = self.attached.lock().unwrap_or_else(|e| e.into_inner());
        let same = match guard.as_ref() {
            Some(current) => Arc::ptr_eq(current, sink),
            None => false,
        };
        if same {
            guard.take();
        }
        same
    }

    /// 不管是谁附着的，直接摘掉（`SESSION_DETACH` / `SESSION_KILL`）。
    pub fn detach_current(&self) -> bool {
        self.attached
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .is_some()
    }

    /// 这个信道是当前附身者吗。
    pub fn is_attached_sink(&self, sink: &Arc<dyn SessionSink>) -> bool {
        match self.attached.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            Some(current) => Arc::ptr_eq(current, sink),
            None => false,
        }
    }

    // -----------------------------------------------------------------------
    // 进程托管：断开之后进程还留在这里，只有结束会话才动手
    // -----------------------------------------------------------------------

    /// 会话的主进程交给注册表托管。**断开时绝不能 drop 掉它**——
    /// 主进程被 drop 之后 `wait` 就没人做了，会留下僵尸（安卓上 App 杀不掉
    /// root 子进程，僵尸会一直挂着）。
    pub fn park_child(&self, child: std::process::Child) {
        *self.child.lock().unwrap_or_else(|e| e.into_inner()) = Some(child);
    }

    pub fn park_stdin(&self, stdin: std::process::ChildStdin) {
        *self.stdin.lock().unwrap_or_else(|e| e.into_inner()) = Some(stdin);
    }

    /// 进程树控制权交给会话托管。**见 `tree` 字段的说明**：
    /// 断开时漏了这一步，Windows 上的作业对象会把整棵树带走。
    pub fn park_tree(&self, tree: crate::win::ProcessTree) {
        *self.tree.lock().unwrap_or_else(|e| e.into_inner()) = Some(tree);
    }

    /// 主动结束整棵树（`SESSION_KILL` 用；拿不到作业对象时退回杀主进程）。
    pub fn terminate_tree(&self) {
        let killed = match self.tree.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            Some(tree) => {
                tree.terminate();
                true
            }
            None => false,
        };
        if !killed {
            let pid = self
                .child
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map(|c| c.id());
            if let Some(pid) = pid {
                let _ = crate::win::terminate_pid(pid);
            }
        }
    }

    /// 回收线程取走主进程（**唯一的 `wait` 所有者**）。
    pub fn take_child(&self) -> Option<std::process::Child> {
        self.child.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// 这个会话的 stdin 还在不在（管道式会话用）。
    ///
    /// **没有人往这个会话里写命令**，它就不该算「还活着」——
    /// 客户端要的就是「附上去还能敲命令」。
    pub fn stdin_is_empty(&self) -> bool {
        self.stdin
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none()
    }

    /// 往这个会话的解释器 stdin 写原始字节。
    ///
    /// 这是「**附身到哪条会话，输入就进哪条会话**」的落点：
    /// 重连的客户端附身到旧会话之后，它的 `EXEC` / `STDIN` 必须写进
    /// **那条旧会话**的解释器，而不是这条连接自己新建的那条。
    ///
    /// 写失败（管道断了）就把句柄丢掉，后面不再重试——和会话循环里
    /// [`crate::session`] 的 `write_to_shell` 是同一套语义。
    pub fn write_stdin(&self, data: &[u8]) {
        let mut guard = self.stdin.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(handle) = guard.as_mut() {
            if handle.write_all(data).is_err() || handle.flush().is_err() {
                *guard = None;
            }
        }
    }

    /// 往这个会话的 PTY 主端写原始字节（PTY 会话用）。
    ///
    /// 和 [`write_stdin`](Self::write_stdin) 是同一件事的两条实现：
    /// PTY 会话的「键盘」是主端，管道式会话的「键盘」是子进程 stdin。
    #[cfg(unix)]
    pub fn write_pty(&self, data: &[u8]) -> bool {
        let mut guard = self.pty.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_mut() {
            Some(pty) => pty.write_all_bytes(data).is_ok(),
            // 没有主端（管道式会话，或者会话已经结束）：调用方自己想办法。
            None => false,
        }
    }

    /// 复制一份这个会话的 PTY 主端，给**读**线程用。
    ///
    /// 这是「读侧也跟着附身走」的落点：重连的客户端附身到会话 A 之后，
    /// 它的读线程必须去读 **A 的主端**，否则回显还落在它自己那条旧会话上
    /// ——界面上看起来就是「附着成功、敲什么都没反应」。
    ///
    /// 每条连接**各自** `dup` 一份，而不是共享同一个 `File`：
    /// `dup` 出来的 fd 指向同一个 PTY，各读各的互不影响，
    /// 也就不存在「一个主端被两个线程抢着读同一份数据」。
    ///
    /// 没有主端（管道式会话，或者已经结束）时返回 `None`。
    #[cfg(unix)]
    pub fn dup_pty_master(&self) -> Option<std::fs::File> {
        let guard = self.pty.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().and_then(|pty| pty.dup_master().ok())
    }

    /// 把一段输出记进**这个会话**（ring + 日志 + 有人附着才转发）。
    ///
    /// 给「跟着附身走」的读线程用：它读到的是被附身会话的主端，输出就应当
    /// 记进**那条**会话。
    ///
    /// 返回值和 [`write_output`](Self::write_output) 一致：
    /// `(实际转发的起始序号, 是否真的转发出去)`。
    /// **那个 `u64` 不是过渡产物**，它是「这段字节在会话里的起始序号」——
    /// 转发的判据、和客户端对齐位置的依据都用它；读线程这条路只是不需要
    /// 回看它（会话自己会记进 ring / 日志），所以调用点用 `let _ =` 显式丢弃，
    /// 而不是把签名砍成 `bool`。
    /// 参数收 `&[u8]`（和 `write_output` 一样）：调用方给 `Vec<u8>` 时由
    /// 自动借用转换，不必先 clone。
    pub fn emit_output(&self, log: &Logger, data: &[u8]) -> (u64, bool) {
        self.write_output(log, data)
    }

    /// PTY 主端交给会话托管——**这是保活成立的关键一步**（见 `pty` 字段）。
    #[cfg(unix)]
    pub fn park_pty(&self, pty: crate::posix::pty::Pty) {
        *self.pty.lock().unwrap_or_else(|e| e.into_inner()) = Some(pty);
    }

    /// 请求结束这个会话：**先礼后兵**，但**不在这里 `wait`**。
    ///
    /// * `graceful` 为真（PTY 会话）：敲 `exit`，让解释器自己收尾。
    ///   这是「用户点了结束会话」该有的样子，也是**唯一**允许触发它的地方
    ///   （另一处是执行端自己退出）。客户端断开**不会**走到这里。
    /// * `graceful` 为假（管道会话）：关掉 stdin 就是请它退出。
    ///
    /// 回收（`wait`）由会话自己的回收线程独家负责——见
    /// [`crate::session`] 里的 `spawn_reaper`。这里**不碰 `child` 的所有权**，
    /// 免得和它抢同一个 pid。
    ///
    /// ## 这里也是**唯一**允许置 [`force_kill`](Self::force_kill) 的地方
    ///
    /// 回收线程原来自己数 2000 ms，超时就 `child.kill()`——那等于「断开 2 秒后
    /// 必杀解释器」（真机 code 137）。现在「要不要动粗」这件事**只由这里的
    /// 显式意图决定**，回收线程只负责等和收尸。
    ///
    /// **标志先置位、再动手**：置位顺序反过来的话，回收线程可能先看到
    /// `force_kill == false`（于是它按「只等」行事），然后才看到进程被杀——
    /// 那一次侥幸没事，但下一次就难说了。先置位是**确定的**。
    ///
    /// 返回 `false` 表示这个会话已经没有可动手的进程了（早就结束了）。
    pub fn request_end(&self, graceful: bool) -> bool {
        // 1) **先表态**：用户（或执行端退出）要求结束这个会话。
        //    这两行必须在任何 `return` 之前——否则「进程刚好已经被回收线程
        //    `take_child` 搬走」时我们会既不表态也不动手，会话就悬在那里了。
        self.kill_requested.store(true, Ordering::Release);
        self.force_kill.store(true, Ordering::Release);

        // 2) 只有还攥着主进程时才需要「动手」。
        if self
            .child
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none()
        {
            return false;
        }

        // 先把整棵树标记成「要结束了」：作业对象一关就是整棵树一起走，
        // 这一步比杀主进程可靠得多（安卓上 root 子进程 App 杀不动，
        // 但作业对象是内核在管）。
        self.terminate_tree();

        #[cfg(unix)]
        {
            let mut guard = self.pty.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pty) = guard.as_mut() {
                if graceful {
                    // 先礼：敲一句 `exit`。
                    let _ = pty.write_all_bytes(b"exit\r");
                }
                // 主端**留着**：现在关它就是立刻 SIGHUP，那是「兵」不是「礼」。
                // 真正的关闭在回收线程里，等主进程走了之后。
            } else if graceful {
                // 没有主端（管道会话）：关 stdin 是「礼」。
                let _ = self.stdin.lock().unwrap_or_else(|e| e.into_inner()).take();
            }
        }
        #[cfg(not(unix))]
        {
            let _ = graceful;
            let _ = self.stdin.lock().unwrap_or_else(|e| e.into_inner()).take();
        }
        true
    }

    /// 关掉 PTY 主端。**只有在会话真的结束之后才该调**：
    /// 主端一关，从端收到 SIGHUP，挂在终端上的作业会一起死。
    #[cfg(unix)]
    pub fn close_pty(&self) {
        let _ = self.pty.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    /// 把磁盘日志截断成 0 字节（`SESSION_CLEAR_LOG`）。
    ///
    /// **ring 不动、会话不动、解释器不动**。截断之后 `log_start_seq` 抬到
    /// 当前总序号：那之前的字节从磁盘上永远拿不回来了，客户端重新附身时
    /// `SESSION_OK.next_seq` 会如实把这个事实报给它（它就知道「更早的没了」，
    /// 而不是以为日志还能往后翻）。
    ///
    /// 返回截断**之前**的日志字节数（给客户端显示「清掉了多少」）。
    ///
    /// ## 为什么是「重开一个句柄」而不是 `set_len` + `seek`
    ///
    /// 原来的实现是 `file.set_len(0)` 再 `file.seek(Start(0))`，失败就把句柄
    /// 丢掉（等于**这个会话以后再也不落盘**）。2026-10-06 实测这条路是坏的：
    /// 清完之后会话照跑、输出照出，**日志却永远停在 0 字节**——
    /// `clearing_the_log_does_not_disturb_the_session` 报
    /// 「the log must start growing again」。
    ///
    /// 原因是句柄的**打开方式**：日志是用 `append(true)` 打开的，Windows 上
    /// 那是 `FILE_APPEND_DATA`（**不给 `FILE_WRITE_DATA`**），而 `set_len`
    /// 走的是 `SetEndOfFile`，需要写数据权限 ⇒ **失败**（Linux 上看不出问题，
    /// 所以只在安卓/真机上暴露）。失败之后句柄被丢掉，日志从此不再增长。
    ///
    /// 现在改成：**关掉旧句柄、用 `create + write + truncate` 重开一个**
    /// （不是 append 打开），截断由 `O_TRUNC` / `CREATE_ALWAYS` 完成，
    /// 然后照旧把新句柄装回去。这样
    ///
    /// * 不依赖 `set_len` 的权限；
    /// * 新句柄的写偏移**天然是 0**，不用再 `seek`；
    /// * 之后照旧用 `append` 语义写（新句柄带 `append` 吗？不带——见下）。
    ///
    /// ⚠️ 重开的句柄**故意不带 `append`**：那样 `append_log` 的
    /// `write_all` 会从当前位置顺序往下写，和 `log_bytes` 记的偏移一致。
    /// 带 `append` 也一样对（永远写在末尾），但少一层依赖。
    ///
    /// 重开失败（进程句柄耗尽之类）时**如实把句柄置空**：这个会话不落盘了，
    /// 但 ring 照旧、会话照跑——不因为一个文件把会话搞死。
    pub fn truncate_log(&self) -> u64 {
        let mut guard = self.log.lock().unwrap_or_else(|e| e.into_inner());
        // 先把「现在有多少字节」拿到手（返回值要给客户端显示清掉了多少）。
        let before = self.log_bytes.load(Ordering::Acquire);
        // 有落盘才需要重开（`log_path` 是 `None` = 这个会话本来就不落盘）。
        if guard.is_some() {
            let reopened = self
                .log_path
                .as_ref()
                // `create + write + truncate`：截断由 `CREATE_ALWAYS` / `O_TRUNC`
                // 完成，不碰 `set_len` 的权限要求；新句柄的写偏移天然是 0。
                .and_then(|path| {
                    OpenOptions::new()
                        .create(true)
                        .write(true)
                        .truncate(true)
                        .open(path)
                        .ok()
                });
            // 重开不出来就**如实置空**（这个会话不再落盘），而不是继续拿一个
            // 已经和磁盘对不上的旧句柄写。
            *guard = reopened;
        }
        // 两句都在**持锁**期间做：`append_log` 也要这把锁，所以不存在
        // 「刚清完就被写进去一段、计数却从 0 开始」的窗口。
        self.log_bytes.store(0, Ordering::Release);
        self.log_start_seq.store(self.total_seq(), Ordering::Release);
        before
    }
}

/// ring 里读了哪一段。
#[derive(Clone, Debug)]
struct RingRead {
    start_seq: u64,
    data: Vec<u8>,
}

/// 附身请求被接受了，调用方据此做回放。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttachGranted {
    /// 回放应该从这个序号开始（可能比客户端请求的大——那说明确实丢了一段）。
    pub replay_start: u64,
    /// 会话当前的总序号（回放的上界，之后是实时转发）。
    pub total_seq: u64,
    /// 是不是顶掉了上一个附身者（重复 ATTACH）。
    pub replaced_previous: bool,
}

// ---------------------------------------------------------------------------
// 注册表
// ---------------------------------------------------------------------------

/// 执行端**所有还活着**的会话。
///
/// 挂在 [`crate::session::ServerRuntime`] 上（而不是搞一个 lazy static 的全局），
/// 这样测试可以拿到独立的实例，多个服务实例也互不干扰。
pub struct SessionRegistry {
    map: Mutex<HashMap<String, Arc<LiveSession>>>,
    log: Logger,
}

impl SessionRegistry {
    pub fn new(log: Logger) -> Arc<SessionRegistry> {
        Arc::new(SessionRegistry {
            map: Mutex::new(HashMap::new()),
            log,
        })
    }

    /// 自己那份 logger（会话句柄转发失败时要记一行）。
    pub fn logger(&self) -> Logger {
        self.log.clone()
    }

    /// 登记一个会话。**不淘汰**：用户明确要求「会话数量不上限」，
    /// 要清理只能由用户 `SESSION_KILL`（或客户端的一键清理）。
    ///
    /// 接收者是 `self: &Arc<Self>` 而不是 `&self`：登记时要顺手把
    /// 「这个会话属于哪张表」记进会话（回收线程之后要靠它把已经结束的会话
    /// 从表里摘掉），而 `Weak` 只能从 `Arc` 降级出来。
    /// 调用方（`ctx.rt.registry` 是一个 `Arc<SessionRegistry>`）写法不变。
    pub fn insert(self: &Arc<Self>, session: Arc<LiveSession>) -> String {
        let id = session.id.clone();
        // 日志里要带**这条会话认的令牌是哪次握手发的**（诊断用，不是凭据）与它的
        // 指纹：真机排查「客户端带的令牌与执行端认的不是同一次」时，
        // 这一行与 `check_token` 那行并排看就能定位。
        // ⚠️ 必须在 `session` 被 move 进表**之前**取：`AttachToken` 是 clone 廉价的
        // 句柄（内部 Arc），复制一份留着就行。
        let token_handle = session.attach_token.clone();
        session.set_registry_weak(Arc::downgrade(self));
        self.map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.clone(), session);
        let session_seq = token_handle.handshake_seq();
        let session_sha = token_handle
            .get()
            .map(|t| token_fingerprint(t.as_slice()))
            .unwrap_or_else(|| "(none)".to_string());
        crate::logf!(
            self.log,
            Level::Info,
            "session {id} registered; {} live session(s) (its token: handshake #{session_seq}, \
             sha={session_sha})",
            self.len()
        );
        id
    }

    pub fn get(&self, id: &str) -> Option<Arc<LiveSession>> {
        self.map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
    }

    /// 从表里摘掉（**不代表会话死了**：调用方通常紧接着让它退出）。
    pub fn remove(&self, id: &str) -> Option<Arc<LiveSession>> {
        self.map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id)
    }

    /// 只有当表里那一条**就是** `session` 时才摘掉。
    ///
    /// 解释器自己退出（PTY 上敲了 `exit`）时由回收线程调用：它手上攥着
    /// 「哪一条会话」的句柄，但表里的位置可能**早就被别人换过了**。
    /// 无脑按 id 摘的话，万一那一刻正好有一条新会话用了同一个 id
    /// （128 位随机，概率极低但不是零），我们就把**活的**那条误摘了。
    ///
    /// 判等用 `Arc::ptr_eq`：同一个 id 只可能由同一个 `Arc` 持有。
    ///
    /// 返回是否真的摘掉了。
    pub fn remove_if_same(&self, session: &Arc<LiveSession>) -> bool {
        let mut guard = self.map.lock().unwrap_or_else(|e| e.into_inner());
        let same = match guard.get(&session.id) {
            Some(current) => Arc::ptr_eq(current, session),
            None => false,
        };
        if same {
            guard.remove(&session.id);
        }
        same
    }

    pub fn len(&self) -> usize {
        self.map.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 全部会话，**按创建时间排序**（界面上的顺序才稳定）。
    pub fn snapshot(&self) -> Vec<Arc<LiveSession>> {
        let mut all: Vec<Arc<LiveSession>> = self
            .map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        all.sort_by_key(|s| (s.created_at, s.id.clone()));
        all
    }

    /// 全部会话的元数据，给 `SESSION_LIST` 用。
    pub fn list(&self) -> Vec<SessionInfo> {
        self.snapshot().iter().map(|s| s.info()).collect()
    }

    /// 「一键清理」：摘掉表里**全部**会话并逐个请求结束，返回清了几个。
    ///
    /// 这是给「会话不上限」配的**手动**出口——不自动淘汰，但用户想清就能清。
    pub fn kill_all(&self) -> usize {
        let all: Vec<Arc<LiveSession>> = {
            let mut guard = self.map.lock().unwrap_or_else(|e| e.into_inner());
            let all = guard.values().cloned().collect();
            guard.clear();
            all
        };
        for session in &all {
            // 先脱附再动手：别让客户端等一个已经要死的会话的输出。
            let sink = session.sink();
            session.detach_current();
            if let Some(sink) = sink {
                let _ = sink.send_sink(
                    0,
                    Message::Error {
                        code: bshell_proto::ErrorCode::NotFound,
                        message: format!("session {} was killed", session.id),
                    },
                );
            }
            let graceful = session.graceful_kill.load(Ordering::Acquire);
            session.request_end(graceful);
        }
        if !all.is_empty() {
            crate::logf!(self.log, Level::Info, "killed {} session(s)", all.len());
        }
        all.len()
    }

    /// 校验附身令牌。
    ///
    /// **一律校验**，特权会话（root / Shizuku）也不例外：令牌是唯一的凭据，
    /// 少了它任何人只要猜到 id 就能接管一个 root 会话。
    ///
    /// 校验失败**要记日志**（谁在什么时候拿错令牌敲过哪个会话）。日志里记
    /// **指纹与握手序号**，**绝不记令牌内容**（也不记它的任何可逆编码）：
    ///
    /// * `sha=` 是**收到的**那个令牌的指纹，`wanted sha=` 是这条会话认的；
    /// * `handshake #N` 说明这条会话的令牌是哪次握手发的，`this connection is
    ///   handshake #M` 说明来敲门的是哪次握手。
    ///
    /// 两行并排一读就能分清责任：
    ///
    /// * **两个 sha 相同**却仍然走到这里 ⇒ 会话侧的令牌来源有问题（core 的 bug）；
    /// * **两个 sha 不同** ⇒ 客户端交出去的就是另一个值（客户端的 bug，
    ///   它那边的 `from=` 标记会说清它取的是哪一路）；
    /// * **握手序号不同** ⇒ 这条会话是**别的连接**建的，而那条连接的令牌
    ///   客户端手上没有（换连接 / 换设备 / 重启执行端之后的正常拒绝）。
    pub fn check_token(&self, session: &LiveSession, token: &[u8]) -> bool {
        self.check_token_diag(session, token, None)
    }

    /// 同 [`SessionRegistry::check_token`]，但多带一条诊断信息：
    /// **发起这次请求的那条连接，自己的令牌是哪次握手的**。
    ///
    /// 分开两个函数是为了不动既有调用点（别的调用点没有「本次连接的令牌」
    /// 可给，硬编一个参数只会让它们传 `None`）。
    pub fn check_token_diag(
        &self,
        session: &LiveSession,
        token: &[u8],
        this_connection_token: Option<&AttachToken>,
    ) -> bool {
        let ok = session.attach_token.matches(token);
        if !ok {
            let session_sha = session
                .attach_token
                .get()
                .map(|t| token_fingerprint(t.as_slice()))
                .unwrap_or_else(|| "(none)".to_string());
            let caller = match this_connection_token {
                Some(t) => format!(
                    ", this connection is handshake #{} (its own token sha={})",
                    t.handshake_seq(),
                    t.get()
                        .map(|v| token_fingerprint(v.as_slice()))
                        .unwrap_or_else(|| "(none)".to_string())
                ),
                None => String::new(),
            };
            crate::logf!(
                self.log,
                Level::Warn,
                "session {} rejected a bad attach token ({} byte(s) presented, sha={}; the \
                 session wants sha={}, handshake #{}{caller})",
                session.id,
                token.len(),
                token_fingerprint(token),
                session_sha,
                session.attach_token.handshake_seq()
            );
        }
        ok
    }
}

// ---------------------------------------------------------------------------
// 工具
// ---------------------------------------------------------------------------

/// 当前 Unix 秒。拿不到系统时间就是 0（显示成 1970，**不瞎编**）。
pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 32 位十六进制 id（128 位随机数）。
///
/// 随机来源见 [`random_bytes`]：它负责「猜不到」，这里只负责「看着像个 id」。
pub fn new_session_id() -> String {
    let raw = random_bytes(16);
    let mut out = String::with_capacity(32);
    for b in raw {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// 32 字节附身令牌。
pub fn new_attach_token() -> Vec<u8> {
    random_bytes(bshell_proto::ATTACH_TOKEN_LEN).to_vec()
}

/// 附身令牌的**指纹**：SHA-256 的**前 8 个十六进制字符**。
///
/// ## 用途：只为了把两边的日志并排看
///
/// 「客户端说他发的就是 X、服务端说收到的不是 X」这类问题，光看两边日志
/// **看不出所以然**——因为两边都**不许**把令牌打出来（那是凭据）。指纹让两边
/// 各打一行**不可反推**的标记，人一眼就能比：
///
/// ```text
/// 客户端：rename ... token_sha=3f1a9c2b from=session-table
/// 服务端：... rejected a bad attach token (32 byte(s), sha=8d02ee41, wanted sha=3f1a9c2b)
/// ```
///
/// 8 个 hex 字符 = 32 bit。拿它当口令去猜是 2^32 次**在线**尝试，而且每次校验
/// 都是定长比较、没有可用旁路；唯一的实际风险是两个不同令牌撞上同一前缀，
/// 那只会让一次排查白跑，不会泄露凭据。
///
/// ## 纪律
///
/// **绝不打令牌本身，也不打它的任何可逆编码**（hex / base64 / 十进制…）。
/// 这个函数是**唯一**允许出现在日志里的令牌派生值；想打更长的指纹先想清楚
/// 为什么。
pub fn token_fingerprint(token: &[u8]) -> String {
    let digest = sha256(token);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(8);
    for byte in &digest[..4] {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0F) as usize] as char);
    }
    out
}

/// 裸 SHA-256（FIPS 180-4）。
///
/// 为什么自己写：整仓**零依赖**是硬约束，而 `token_fingerprint` 需要一个
/// 不可反推的摘要。这个实现只服务指纹，**不是**通用密码学设施——别拿它去做
/// 别的事（要用得先当正式算法过一遍评审）。
fn sha256(data: &[u8]) -> [u8; 32] {
    // 初始哈希值（前 8 个素数平方根小数部分的前 32 位）。
    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    // 64 个轮常量（前 64 个素数立方根小数部分的前 32 位）。
    const K: [u32; 64] = [
        0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5, 0x3956_c25b, 0x59f1_11f1,
        0x923f_82a4, 0xab1c_5ed5, 0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3,
        0x72be_5d74, 0x80de_b1fe, 0x9bdc_06a7, 0xc19b_f174, 0xe49b_69c1, 0xefbe_4786,
        0x0fc1_9dc6, 0x240c_a1cc, 0x2de9_2c6f, 0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da,
        0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7, 0xc6e0_0bf3, 0xd5a7_9147,
        0x06ca_6351, 0x1429_2967, 0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc, 0x5338_0d13,
        0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85, 0xa2bf_e8a1, 0xa81a_664b,
        0xc24b_8b70, 0xc76c_51a3, 0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070,
        0x19a4_c116, 0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5, 0x391c_0cb3, 0x4ed8_aa4a,
        0x5b9c_ca4f, 0x682e_6ff3, 0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208,
        0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7, 0xc671_78f2,
    ];

    // 填充：0x80 + 补零到 ≡ 56 (mod 64)，再补 64 bit 大端**比特**长度。
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            let b = &chunk[i * 4..i * 4 + 4];
            *word = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// 本次进程里的第几条连接（**诊断用**，见 [`token_fingerprint`]）。
///
/// 为什么需要它：真机上出现过「客户端带出去的令牌与执行端认的不是同一次握手
/// 发的」这种情况，而两边日志里没有任何能区分「哪一次」的东西。给每条连接发
/// 一个自增序号、让会话记住自己是哪条连接建的，日志就能并排看：
///
/// ```text
/// session ... created by handshake #7
/// ... rejected a bad attach token (32 byte(s)): presented sha=3f1a9c2b, session sha=8d02ee41,
///     session's handshake #7, this connection is handshake #8
/// ```
///
/// 序号本身**不是凭据**，也不该被当成身份使用；它只是给人读的数字。
static HANDSHAKE_SEQ: AtomicU64 = AtomicU64::new(0);

/// 取下一个握手序号（每条连接一次）。
pub fn next_handshake_seq() -> u64 {
    HANDSHAKE_SEQ.fetch_add(1, Ordering::Relaxed) + 1
}

/// 附身令牌的 hex 形式（给需要文本的调用方，例如 JNI 边界）。
pub fn attach_token_hex(token: &[u8]) -> String {
    let mut out = String::with_capacity(token.len() * 2);
    for b in token {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// 把 hex 文本解回令牌。长度不对或含非法字符返回 `None`——
/// **绝不「尽量解析」**：一个被截断的令牌必须报错，不能悄悄变成别的东西。
pub fn attach_token_from_hex(text: &str) -> Option<Vec<u8>> {
    let text = text.trim();
    if text.is_empty() || text.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let hi = (bytes[i] as char).to_digit(16)?;
        let lo = (bytes[i + 1] as char).to_digit(16)?;
        out.push((hi * 16 + lo) as u8);
        i += 2;
    }
    Some(out)
}

/// 取 `n` 字节随机数。
///
/// 优先 `/dev/urandom`（安卓和 Linux 上都有）；拿不到就退回一个
/// 「时间 + 进程号 + 计数器」播种的 splitmix64 流。
///
/// ⚠️ **退路不是密码学安全的**：它靠的是「进程启动时刻 + pid + 调用次序」
/// 不可预测。安卓执行端上 `/dev/urandom` 一定存在，所以实际不会走到退路；
/// 留着它只是为了让「读不到随机源」不至于变成「会话建不起来」。
pub fn random_bytes(n: usize) -> Vec<u8> {
    let mut out = vec![0u8; n];
    #[cfg(unix)]
    {
        if let Ok(mut f) = File::open("/dev/urandom") {
            if f.read_exact(&mut out).is_ok() {
                return out;
            }
        }
    }
    fallback_random(&mut out);
    out
}

/// 退路随机源：splitmix64。
fn fallback_random(out: &mut [u8]) {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut state = nanos
        ^ (std::process::id() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ (COUNTER.fetch_add(1, Ordering::Relaxed) as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9);

    let mut emit = || {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };
    for chunk in out.chunks_mut(8) {
        let v = emit().to_le_bytes();
        for (dst, src) in chunk.iter_mut().zip(v.iter()) {
            *dst = *src;
        }
    }
}

/// 会话日志文件路径：`<会话目录>/sessions/<id>.log`。
///
/// **目录由调用方注入**（`ServerConfig::session_dir`），这里不硬编码任何
/// 安卓私有目录——那是 `bshell-androidd` 的事。
///
/// 注意 `dir` 是**会话目录**，不是 `sessions` 子目录（两者别搞混：
/// 传错就会多套一层 `sessions/sessions/`，客户端按 `SESSION_INFO.log_path`
/// 打开文件时才发现找不着）。
pub fn session_log_path(dir: &Path, id: &str) -> PathBuf {
    sessions_dir(dir).join(format!("{id}.log"))
}

/// `sessions` 子目录的路径（**只算不改**）。
pub fn sessions_dir(dir: &Path) -> PathBuf {
    dir.join("sessions")
}

/// 确保日志目录存在，返回 `sessions` 子目录。
///
/// 建不出来就返回 `None`（会话照跑，只是不落盘）。
pub fn ensure_log_dir(dir: &Path) -> Option<PathBuf> {
    let sessions = sessions_dir(dir);
    match std::fs::create_dir_all(&sessions) {
        Ok(()) => Some(sessions),
        Err(_) => None,
    }
}

/// 一个「存在但从不转发」的 sink，给只需要落盘 / ring 的场景用。
pub struct NullSink;

impl SessionSink for NullSink {
    fn send_sink(&self, _id: u32, _message: Message) -> Result<(), String> {
        Ok(())
    }
    fn replaying(&self) -> bool {
        false
    }
    fn set_replaying(&self, _replaying: bool) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 手写 SHA-256 必须真的对——**两端的指纹要靠它对齐**。
    ///
    /// 用标准测试向量钉：
    /// * `""` ⇒ `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`
    /// * `"abc"` ⇒ `ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad`
    ///
    /// 指纹取前 4 字节（8 个 hex 字符），所以这两个向量对应的指纹分别是
    /// `e3b0c442` 与 `ba7816bf`。客户端那边用同一种算法、同一种截断，
    /// 两边日志才能并排比。
    #[test]
    fn the_fingerprint_uses_real_sha256() {
        let digest = sha256(b"");
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex, "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "the empty-string vector must match FIPS 180-4"
        );
        assert_eq!(token_fingerprint(b""), "e3b0c442");

        let digest = sha256(b"abc");
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            "the \"abc\" vector must match FIPS 180-4"
        );
        assert_eq!(token_fingerprint(b"abc"), "ba7816bf");

        // 指纹必须**定长 8 个 hex 字符**，而且不同令牌不该撞上（这里只是
        // 抽查两个真实场景：32 字节令牌与空令牌）。
        let token = vec![0x5Au8; 32];
        assert_eq!(token_fingerprint(&token).len(), 8);
        assert_ne!(token_fingerprint(&token), token_fingerprint(&[]));
    }

    /// 收集所有发出去的 `SESSION_REPLAY`，用来验证转发行为。
    #[derive(Default)]
    struct CollectSink {
        sent: Mutex<Vec<Message>>,
        replaying: AtomicBool,
        fail: AtomicBool,
    }

    impl CollectSink {
        fn text(&self) -> String {
            let mut out = String::new();
            for m in self.sent.lock().unwrap().iter() {
                if let Message::SessionReplay { data, .. } = m {
                    out.push_str(&String::from_utf8_lossy(data));
                }
            }
            out
        }
    }

    impl SessionSink for CollectSink {
        fn send_sink(&self, _id: u32, message: Message) -> Result<(), String> {
            if self.fail.load(Ordering::Acquire) {
                return Err("transport gone".to_string());
            }
            self.sent.lock().unwrap().push(message);
            Ok(())
        }
        fn replaying(&self) -> bool {
            self.replaying.load(Ordering::Acquire)
        }
        fn set_replaying(&self, replaying: bool) {
            self.replaying.store(replaying, Ordering::Release);
        }
    }

    fn session(cap: usize) -> Arc<LiveSession> {
        session_with(cap, None, AttachToken::default())
    }

    fn session_with(
        cap: usize,
        log_path: Option<PathBuf>,
        attach_token: AttachToken,
    ) -> Arc<LiveSession> {
        LiveSession::open(SessionInit {
            id: "0123456789abcdef0123456789abcdef".to_string(),
            created_at: 1_700_000_000,
            elevate: Elevate::None,
            cols: 80,
            rows: 24,
            log_path,
            ring_bytes: cap,
            attach_token,
        })
    }

    fn with_temp_log(name: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("bsh-registry-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ensure_log_dir(&dir).expect("temp dir");
        let log = session_log_path(&dir, "0123456789abcdef0123456789abcdef");
        // 路径只允许**一层** `sessions`：多套一层的话客户端按 `log_path`
        // 打不开文件，而测试用同一个函数算路径就会「一起错、一起过」。
        assert_eq!(
            log.parent().unwrap().file_name().unwrap(),
            "sessions",
            "the log must live directly under <dir>/sessions"
        );
        assert_eq!(
            log.parent().unwrap().parent().unwrap(),
            dir.as_path(),
            "there must be exactly one 'sessions' level"
        );
        (dir, log)
    }

    #[test]
    fn sequence_numbers_are_a_byte_offset() {
        let s = session(1024);
        let log = Logger::silent();
        assert_eq!(s.total_seq(), 0);
        s.write_output(&log, b"hello");
        assert_eq!(s.total_seq(), 5);
        s.write_output(&log, b" world");
        assert_eq!(s.total_seq(), 11);
        let (start, data) = s.read_from(0, 1024);
        assert_eq!(start, 0);
        assert_eq!(data, b"hello world");
    }

    #[test]
    fn ring_overflow_keeps_the_newest_bytes_and_the_sequence_stays_continuous() {
        let cap = 8;
        let s = session(cap);
        let log = Logger::silent();
        // 每块 4 字节，写 5 块 = 20 字节，ring 只留最近 8 字节。
        let mut written = Vec::new();
        for i in 0..5u8 {
            let chunk = vec![b'a' + i; 4];
            written.extend_from_slice(&chunk);
            s.write_output(&log, &chunk);
        }
        assert_eq!(s.total_seq(), 20);
        assert_eq!(s.ring_len(), cap, "ring must be capped");
        assert_eq!(s.ring_start_seq(), 12, "oldest kept byte is #12");

        // 从很老的位置读：ring 里没有，也只能给最早能给的。
        let (start, data) = s.read_from(0, 1024);
        assert_eq!(start, 12);
        assert_eq!(data, &written[12..]);
        // 序号连续：start + len == total。
        assert_eq!(start + data.len() as u64, s.total_seq());
    }

    #[test]
    fn a_session_without_a_log_file_still_works() {
        let s = session(4);
        let log = Logger::silent();
        s.write_output(&log, b"0123456789");
        assert_eq!(s.log_bytes(), 0);
        let (start, data) = s.read_from(0, 100);
        assert_eq!((start, data.as_slice()), (6, &b"6789"[..]));
    }

    #[test]
    fn the_log_file_holds_everything_the_ring_forgot() {
        let (dir, path) = with_temp_log("logfull");
        let s = session_with(4, Some(path.clone()), AttachToken::default());
        let log = Logger::silent();
        s.write_output(&log, b"line1\n");
        s.write_output(&log, b"line2\n");
        s.write_output(&log, b"line3\n");
        assert_eq!(s.log_bytes(), 18);

        // ring 只有最后 4 字节，但从 0 起要能得到全部——走日志文件。
        let (start, data) = s.read_from(0, 4096);
        assert_eq!(start, 0);
        assert_eq!(data, b"line1\nline2\nline3\n");
        assert_eq!(s.read_from(6, 4096).0, 6);
        assert_eq!(s.read_from(6, 4096).1, b"line2\nline3\n");

        let on_disk = std::fs::read(&path).unwrap();
        assert_eq!(on_disk, b"line1\nline2\nline3\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_partial_line_is_aligned_back_to_the_previous_newline() {
        let (dir, path) = with_temp_log("align");
        let s = session_with(1, Some(path), AttachToken::default());
        let log = Logger::silent();
        s.write_output(&log, b"aaaa\nbbbb\ncccc\n");
        // 从第 7 个字节（"bbb" 中间）要：必须回退到第 5 个字节，也就是 "bbbb" 行首。
        let (start, data) = s.read_from(7, 4096);
        assert_eq!(start, 5, "must align to the start of a line");
        assert_eq!(data, b"bbbb\ncccc\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn forwarding_only_happens_while_attached_and_not_replaying() {
        let s = session(1024);
        let log = Logger::silent();
        // 没人附着：输出只进 ring。
        s.write_output(&log, b"before");
        let sink = Arc::new(CollectSink::default());
        let granted = s.attach(sink.clone(), 0);
        assert_eq!(granted.replay_start, 0);
        assert_eq!(granted.total_seq, 6);
        // 回放期间不转发实时输出。
        s.write_output(&log, b"during");
        assert_eq!(sink.text(), "");
        s.finish_attach();
        // 回放结束后接着转发。
        s.write_output(&log, b"after");
        assert_eq!(sink.text(), "after");
    }

    #[test]
    fn a_failed_forward_only_detaches() {
        let s = session(1024);
        let log = Logger::silent();
        let sink = Arc::new(CollectSink::default());
        s.attach(sink.clone(), 0);
        s.finish_attach();
        sink.fail.store(true, Ordering::Release);
        s.write_output(&log, b"boom");
        assert!(!s.attached(), "a broken sink must be detached");
        // 会话照常活着，输出照常落进 ring。
        assert_eq!(s.total_seq(), 4);
        assert_eq!(s.read_from(0, 100).1, b"boom");
    }

    #[test]
    fn detaching_the_old_sink_does_not_evict_the_new_one() {
        let s = session(1024);
        let old: Arc<dyn SessionSink> = Arc::new(CollectSink::default());
        let new: Arc<dyn SessionSink> = Arc::new(CollectSink::default());
        s.attach(old.clone(), 0);
        s.finish_attach();
        // 重复 ATTACH：新的顶掉旧的。
        let granted = s.attach(new.clone(), 0);
        assert!(granted.replaced_previous);
        // 旧的那条通道发现自己写不进去，来 detach —— 不能把新的摘掉。
        assert!(!s.detach_sink(&old), "the old sink is no longer attached");
        assert!(s.attached(), "the new sink must stay attached");
        assert!(s.is_attached_sink(&new));
    }

    #[test]
    fn attach_reports_a_gap_when_the_client_fell_behind() {
        let s = session(4);
        let log = Logger::silent();
        s.write_output(&log, b"0123456789");
        let sink = Arc::new(CollectSink::default());
        // 客户端只记住 0，但 ring 里最老的是 6：如实报 6。
        let granted = s.attach(sink, 0);
        assert_eq!(granted.replay_start, 6);
        assert_eq!(granted.total_seq, 10);
    }

    /// 回放刚走完、实时转发还在追的那一小段不能重复送。
    #[test]
    fn bytes_already_replayed_are_not_forwarded_twice() {
        let s = session(1024);
        let log = Logger::silent();
        let sink = Arc::new(CollectSink::default());
        s.attach(sink.clone(), 0);
        s.finish_attach();
        // 模拟：回放已经送到了 100。
        let sent = AtomicU64::new(100);
        s.write_output_from(&log, &[b'x'; 130], Some(&sent));
        let text = sink.text();
        assert_eq!(
            text.len(),
            30,
            "only the tail past 100 may be forwarded: {text:?}"
        );
        assert_eq!(sent.load(Ordering::Acquire), 130);
    }

    #[test]
    fn registry_indexes_sessions_by_id_and_never_evicts() {
        let reg = SessionRegistry::new(Logger::silent());
        for i in 0..8u8 {
            reg.insert(LiveSession::open(SessionInit {
                id: format!("{i:032x}"),
                created_at: i as u64,
                elevate: Elevate::None,
                cols: 80,
                rows: 24,
                log_path: None,
                ring_bytes: 64,
                attach_token: AttachToken::from_bytes(vec![i; 32]),
            }));
        }
        assert_eq!(reg.len(), 8, "八个会话一个都不许被自动淘汰");
        let listed = reg.list();
        assert_eq!(listed.len(), 8);
        // 按创建时间排序。
        assert_eq!(listed[0].id, format!("{:032x}", 0));
        assert_eq!(listed[7].id, format!("{:032x}", 7));
        assert!(reg.get(&format!("{:032x}", 3)).is_some());
        assert!(reg.get("nope").is_none());
        assert!(reg.remove(&format!("{:032x}", 3)).is_some());
        assert_eq!(reg.len(), 7);
    }

    #[test]
    fn a_wrong_token_is_rejected() {
        let reg = SessionRegistry::new(Logger::silent());
        let token = new_attach_token();
        let s = LiveSession::open(SessionInit {
            id: "0123456789abcdef0123456789abcdef".to_string(),
            created_at: 0,
            // 特权会话也一样校验：令牌是唯一凭据。
            elevate: Elevate::Root,
            cols: 80,
            rows: 24,
            log_path: None,
            ring_bytes: 64,
            attach_token: AttachToken::from_bytes(token.clone()),
        });
        reg.insert(s.clone());

        assert!(reg.check_token(&s, &token), "right token must pass");
        assert!(!reg.check_token(&s, b"short"), "wrong length must fail");
        let mut wrong = token.clone();
        wrong[0] ^= 0xFF;
        assert!(!reg.check_token(&s, &wrong), "one flipped byte must fail");
        assert!(
            !reg.check_token(&s, &[]),
            "an empty token must never pass (not even for a privileged session)"
        );

        // 从没设过令牌的会话：谁都不许进（「没有凭据」不等于「谁都能进」）。
        let bare = LiveSession::open(SessionInit {
            id: "ffffffffffffffffffffffffffffffff".to_string(),
            created_at: 0,
            elevate: Elevate::None,
            cols: 80,
            rows: 24,
            log_path: None,
            ring_bytes: 64,
            attach_token: AttachToken::default(),
        });
        assert!(!reg.check_token(&bare, &[]));
        assert!(!reg.check_token(&bare, &token));
    }

    #[test]
    fn kill_all_clears_the_table() {
        let reg = SessionRegistry::new(Logger::silent());
        for i in 0..3u8 {
            reg.insert(LiveSession::open(SessionInit {
                id: format!("{i:032x}"),
                created_at: i as u64,
                elevate: Elevate::None,
                cols: 80,
                rows: 24,
                log_path: None,
                ring_bytes: 64,
                attach_token: AttachToken::default(),
            }));
        }
        assert_eq!(reg.kill_all(), 3);
        assert!(reg.is_empty());
        assert_eq!(reg.kill_all(), 0, "空注册表清 0 个");
    }

    #[test]
    fn session_ids_and_tokens_have_the_right_shape() {
        let a = new_session_id();
        let b = new_session_id();
        assert_eq!(a.len(), 32, "{a}");
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b, "two ids must not collide");

        let t = new_attach_token();
        assert_eq!(t.len(), bshell_proto::ATTACH_TOKEN_LEN);
        assert_ne!(t, new_attach_token());

        let hex = attach_token_hex(&t);
        assert_eq!(hex.len(), 64);
        assert_eq!(attach_token_from_hex(&hex).unwrap(), t);
        // 非法输入一律 None，绝不「尽量解析」。
        assert!(attach_token_from_hex("xyz").is_none());
        assert!(attach_token_from_hex("abc").is_none());
        assert!(attach_token_from_hex(&hex[..63]).is_none());
        assert!(attach_token_from_hex("").is_none());
    }

    /// ★ 2026-10-07（用户要求：凭据可选、创建时选）★ 开放会话的语义。
    ///
    /// 用户原话：「多会话不应该需要凭据才能连接，否则无法在多设备使用同一个
    /// 会话」✓ —— 令牌只在创建它的那条连接里给过一次 ✗ 别的设备拿不到 ⇒
    /// 那种会话对它就永远打不开 ✓ 开放会话正是为这个场景 ✓。
    #[test]
    fn an_open_session_accepts_any_token() {
        let open = AttachToken::open();
        assert!(open.is_open(), "open() 建出来的必须是开放的");
        // 任何输入都接受 —— 包括空、随便一段、以及别的会话那种 32 字节。
        assert!(open.matches(&[]), "开放会话对空令牌也必须放行");
        assert!(open.matches(b"whatever"));
        assert!(open.matches(&[7u8; 32]));
        assert!(open.get().is_none(), "开放会话不该有令牌值");
    }

    /// ★ 2026-10-07 ★ **反向对照**：普通会话与"没设过令牌"的会话**一律拒绝**。
    ///
    /// 这条是上一条的反面 ✓ —— 它保证「开放」是**显式选择**的结果 ✓
    /// 而不是把现有语义整体放宽 ✓：
    /// * `generate()` ⇒ 只认它自己那个值 ✓；
    /// * `default()`（没设过令牌）⇒ **一律拒绝** ✓
    ///   （那句老注释：「没有凭据」不等于「谁都能进」✓
    ///    若把 `None` 直接当成开放，所有还没设令牌的会话都会突然公开 ✗
    ///    那是一次静默的安全降级 ✓ 绝对不能发生 ✓）。
    #[test]
    fn a_normal_session_still_rejects_anything_but_its_own_token() {
        let t = AttachToken::generate();
        assert!(!t.is_open(), "generate() 建出来的不是开放会话");
        let mine = t.get().expect("刚生成的会话必须有令牌").to_vec();
        assert!(t.matches(&mine), "自己的令牌必须通过");
        assert!(!t.matches(&[]), "空令牌不能通过普通会话");
        assert!(!t.matches(b"whatever"));
        let mut other = mine.clone();
        other[0] ^= 0xFF;
        assert!(!t.matches(&other), "改一个字节就必须失败");

        // 没设过令牌（`default()`）：**仍然一律拒绝** ✓ 不能变成开放 ✓
        let never_set = AttachToken::default();
        assert!(!never_set.is_open(), "default() 不是开放会话");
        assert!(
            !never_set.matches(&[]),
            "没设过令牌的会话一律拒绝 —— 这是老语义，不能被这次改动放宽"
        );
        assert!(!never_set.matches(&mine));
    }

    #[test]
    fn info_reports_both_stores() {
        let (dir, path) = with_temp_log("info");
        let s = LiveSession::open(SessionInit {
            id: "0123456789abcdef0123456789abcdef".to_string(),
            created_at: 1_700_000_000,
            elevate: Elevate::Shizuku,
            cols: 120,
            rows: 40,
            log_path: Some(path),
            ring_bytes: 8,
            attach_token: AttachToken::default(),
        });
        let log = Logger::silent();
        s.write_output(&log, b"0123456789ab");
        let info = s.info();
        assert_eq!(info.total_seq, 12);
        assert_eq!(info.ring_bytes, 8);
        assert_eq!(info.ring_start_seq, 4);
        assert_eq!(info.log_bytes, 12);
        assert_eq!(info.log_start_seq, 0);
        assert_eq!(info.elevate, Elevate::Shizuku);
        assert_eq!((info.cols, info.rows), (120, 40));
        assert!(!info.attached);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 清完日志之后，**日志必须重新开始增长**，而且文件大小要和报出去的字节数一致。
    ///
    /// 回归的是 2026-10-06 实测的缺陷（端到端用例
    /// `clearing_the_log_does_not_disturb_the_session` 报
    /// 「the log must start growing again」）：
    ///
    /// 老实现用 `file.set_len(0)` + `seek(0)`。日志句柄是 `append(true)` 打开的，
    /// Windows 上那是 `FILE_APPEND_DATA`（不给 `FILE_WRITE_DATA`），
    /// 而 `set_len` 走 `SetEndOfFile` 需要写数据权限 ⇒ **截断失败** ⇒
    /// 句柄被丢掉 ⇒ 这个会话**再也不落盘**（计数器被清零，所以看起来像
    /// 「清掉了」，其实是「关掉了」）。
    ///
    /// 现在改成重开一个 `create + write + truncate` 的句柄，这条用例盯着三件事：
    /// 文件真的空了、写偏移回到 0、之后写进去的字节数对得上。
    #[test]
    fn clearing_the_log_starts_it_growing_again() {
        let (dir, path) = with_temp_log("clearlog");
        let s = session_with(8, Some(path.clone()), AttachToken::default());
        let log = Logger::silent();

        s.write_output(&log, b"before-clear");
        assert_eq!(s.log_bytes(), 12);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 12);

        let dropped = s.truncate_log();
        assert_eq!(dropped, 12, "返回的是清掉之前有多少字节");
        assert_eq!(s.log_bytes(), 0);
        assert_eq!(s.log_start_seq(), 12, "日志的第一个字节现在的序号");
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            0,
            "文件必须真的被清空"
        );

        // ★ 关键：**还能继续写**，而且是从偏移 0 开始写（不是接在旧数据后面）。
        s.write_output(&log, b"after-clear");
        assert_eq!(s.log_bytes(), 11, "清完之后日志要重新开始增长");
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            11,
            "文件大小要和报出去的字节数一致（不然客户端按偏移读会读到 NUL）"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"after-clear".to_vec(),
            "文件内容必须是清完之后的那一段，不能留着旧数据"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `read_from(from_seq, 0)`：**只问起点**时也要算准，不能退化成 ring 起点。
    ///
    /// 回归的是端到端用例
    /// `ring_overflow_keeps_the_newest_bytes_and_the_sequence_stays_continuous`
    /// 报的 `the log file must cover what the ring dropped (start=9102)`：
    /// `attach` 用 `read_from(from_seq, 0)` 定回放起点，而 `read_log` 开头是
    /// `if max == 0 { return None }` ⇒ 「日志覆盖得到这一段」被答成「覆盖不到」
    /// ⇒ 起点退回 ring 起点 ⇒ **日志里明明有的那一段被当成丢了**。
    #[test]
    fn asking_only_for_the_start_still_honours_the_log_file() {
        let (dir, path) = with_temp_log("start-only");
        // ring 只留 4 字节，日志不限量：这正是「两段存储」要解决的场景。
        let s = session_with(4, Some(path.clone()), AttachToken::default());
        let log = Logger::silent();
        s.write_output(&log, b"0123456789");

        // ring 里只剩最后 4 字节（序号 6..10），10 之前的那段只有日志里有。
        assert_eq!(s.ring_start_seq(), 6);
        assert_eq!(s.log_start_seq(), 0);

        // 只问起点：从 0 要，日志覆盖得到 ⇒ 起点就是 0。
        let (start, data) = s.read_from(0, 0);
        assert_eq!(
            start, 0,
            "the log file must cover what the ring dropped (start={start})"
        );
        assert!(data.is_empty(), "max == 0 时不读数据");

        // 真读的时候也必须从 0 起，而且拿得到完整内容。
        let (start, data) = s.read_from(0, 64);
        assert_eq!(start, 0);
        assert_eq!(data, b"0123456789".to_vec());

        // 日志覆盖不到（清过日志）时，仍然如实报「最早能给的是 ring 起点」。
        s.truncate_log();
        let (start, _) = s.read_from(0, 0);
        assert_eq!(
            start,
            s.ring_start_seq(),
            "清过日志之后，比 ring 起点更早的那段是真的没了，要如实报"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 日志**根本用不了**（不落盘）时，只问起点也**不许**报得比 ring 起点更老。
    ///
    /// 回归的是端到端用例 `a_client_that_fell_behind_is_told_the_real_start`：
    /// 它把会话目录指到一个建不出来的路径 ⇒ `log_path` 是 `None`，
    /// 于是客户端要一个比 ring 起点更老的序号时，服务端必须如实回
    /// **ring 起点**（= 那段真的没了），而不是回 0 让它以为没丢东西。
    ///
    /// 这一条是「日志起点不晚于请求」那个**错口径**的照妖镜：
    /// `log_start_seq` 在没日志时也是 0，按那个口径 0 就"覆盖得到"，于是报 0。
    /// 正确口径是**日志文件真的覆盖得到**——它连文件都没有。
    #[test]
    fn an_unavailable_log_never_advertises_an_older_start() {
        // 建不出来的路径：`\0` 在 Windows / Unix 上都不是合法文件名。
        let impossible = PathBuf::from("/nonexistent/\u{0}impossible".to_string());
        let s = session_with(4, Some(impossible), AttachToken::default());
        let log = Logger::silent();
        s.write_output(&log, b"0123456789");

        assert_eq!(s.log_bytes(), 0, "落不了盘 = 日志里 0 字节");
        assert_eq!(s.ring_start_seq(), 6, "ring 只留最后 4 字节");

        let (start, data) = s.read_from(0, 0);
        assert_eq!(
            start,
            s.ring_start_seq(),
            "日志用不了的时候，起点不能比 ring 起点更老（报出来就是骗客户端）"
        );
        assert!(data.is_empty(), "max == 0 时不读数据");

        // 真读也一样：只给得出 ring 里那一段。
        let (start, data) = s.read_from(0, 64);
        assert_eq!(start, s.ring_start_seq());
        assert_eq!(data, b"6789".to_vec());
    }
}
