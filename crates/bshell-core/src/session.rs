//! Session handling: handshake, dispatching, streaming and cleanup.
//!
//! One [`serve`] call handles one accepted connection, on its own thread.
//!
//! ## Exec mode
//!
//! Every `EXEC` starts a fresh process. Commands run concurrently, each one
//! tagged with the correlation id of the request that started it, so their
//! output can interleave safely on a single connection.
//! Invariant: **every `EXEC` gets exactly one terminal message**, either
//! `EXIT` (the process ran) or `ERROR` (it was refused or could not start).
//!
//! ## Shell mode
//!
//! One persistent interpreter per connection, so `cd` and environment changes
//! survive. `EXEC` writes the command line to the shell's stdin and `STDIN`
//! passes raw bytes through, for full interactivity. Output is tagged with the
//! id of the most recent `EXEC`.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use bshell_proto::{Elevate, 
    read_message, CodecError, Envelope, ErrorCode, ExitFlags, Message, SessionMode,
    MAX_COMMAND_BYTES, MAX_ENV_VARS, MAX_STDIN_CHUNK, PROTOCOL_VERSION,
};

use crate::config::ServerConfig;
use crate::encoding::{Encoding, StreamDecoder};
use crate::exec;
use crate::logging::{Level, Logger};
use crate::registry::{
    new_session_id, AttachToken, LiveSession, SessionInit, SessionRegistry, SessionSink,
    MAX_REPLAY_BYTES, REPLAY_CHUNK,
};
use crate::stream::{constant_time_eq, Connection, Sender};
use crate::win::ProcessTree;

const STATE_RUNNING: u8 = 0;
const STATE_FINISHED: u8 = 1;
const STATE_KILLED: u8 = 2;
const STATE_TIMED_OUT: u8 = 3;

/// 请求终止之后，最多再等子进程这么久。
///
/// 安卓上 `su` 提权出来的进程，App 是杀不动的（uid 0，CAP_KILL 检查会拒绝），
/// 借第二个 `su` 去杀又会被串行化到很久以后。所以杀是尽力而为，到点就上报，
/// 不能因为收不干净就把客户端的超时一起拖没。
const KILL_GRACE: Duration = Duration::from_millis(600);

/// Process wide counters, shared by every session.
pub struct ServerRuntime {
    pub cfg: Arc<ServerConfig>,
    pub log: Logger,
    pub started: Instant,
    pub sessions: AtomicU64,
    pub commands_run: AtomicU64,
    pub commands_denied: AtomicU64,
    pub auth_failures: AtomicU64,
    /// **还活着**的保活会话（v2）。
    ///
    /// 挂在运行时而不是搞一个 lazy static 的全局：测试要能拿到独立实例，
    /// 同一进程里也不会把两个服务端的会话混在一起。
    pub registry: Arc<SessionRegistry>,
}

impl ServerRuntime {
    pub fn new(cfg: Arc<ServerConfig>, log: Logger) -> Arc<ServerRuntime> {
        let registry = SessionRegistry::new(log.clone());
        ServerRuntime::with_registry(cfg, log, registry)
    }

    /// 用一个**进程级共享**的注册表建运行时。
    ///
    /// 为什么需要它：执行端可能同时开好几条通道（蓝牙 + WiFi 文件 + WiFi 终端），
    /// 每条通道各有一个 `ServerRuntime`。如果每个运行时自带一张表，那么
    /// 「连接断了会话还在」这件事就只在自己那条通道里成立——用户从 WiFi 掉线、
    /// 想从蓝牙附回自己的会话，就会**找不到**（两张表互不相识）。
    ///
    /// 共享一张表，会话才真的属于「执行端」，而不是属于「某条连接」。
    pub fn with_registry(
        cfg: Arc<ServerConfig>,
        log: Logger,
        registry: Arc<SessionRegistry>,
    ) -> Arc<ServerRuntime> {
        Arc::new(ServerRuntime {
            cfg,
            log,
            started: Instant::now(),
            sessions: AtomicU64::new(0),
            commands_run: AtomicU64::new(0),
            commands_denied: AtomicU64::new(0),
            auth_failures: AtomicU64::new(0),
            registry,
        })
    }

    /// One line summary, printed when the server stops.
    pub fn summary(&self) -> String {
        format!(
            "{} session(s), {} command(s) run, {} denied, {} auth failure(s), {} live session(s) in {:.1}s",
            self.sessions.load(Ordering::Relaxed),
            self.commands_run.load(Ordering::Relaxed),
            self.commands_denied.load(Ordering::Relaxed),
            self.auth_failures.load(Ordering::Relaxed),
            self.registry.len(),
            self.started.elapsed().as_secs_f64()
        )
    }
}

/// What one connection did, for the log line at the end.
#[derive(Clone, Copy, Debug, Default)]
pub struct SessionStats {
    pub commands: u64,
    pub denied: u64,
    pub bytes_out: u64,
    pub authenticated: bool,
}

/// One running command.
struct CommandSlot {
    pid: u32,
    started: Instant,
    /// Set to `STATE_*`; the first writer wins, which is how the timeout,
    /// cancel and natural-exit paths stay consistent.
    state: AtomicU8,
    stdin: Mutex<Option<std::process::ChildStdin>>,
    tree: Mutex<Option<ProcessTree>>,
    /// Guards the timeout watchdog's sleep and is signalled on exit.
    finished: Mutex<bool>,
    cv: Condvar,
    /// 进程杀不动、但已经强制按「已结束」上报了。
    ///
    /// 上报线程看到它就跳过「等管道读完」——不然那两个读取线程会一直挂在
    /// 活着的子进程上，把 EXIT 也一起拖住。
    forced: AtomicBool,
}

impl CommandSlot {
    fn new(pid: u32, stdin: Option<std::process::ChildStdin>, tree: Option<ProcessTree>) -> Self {
        CommandSlot {
            pid,
            started: Instant::now(),
            state: AtomicU8::new(STATE_RUNNING),
            stdin: Mutex::new(stdin),
            tree: Mutex::new(tree),
            finished: Mutex::new(false),
            cv: Condvar::new(),
            forced: AtomicBool::new(false),
        }
    }

    /// Claim the slot for `state`, returning false if the process already
    /// finished or another killer got there first.
    fn request_kill(&self, state: u8) -> bool {
        let claimed = self
            .state
            .compare_exchange(STATE_RUNNING, state, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        if claimed {
            // 叫醒正在等这个进程收尾的线程：它需要知道「已经要求终止了」，
            // 好从「无限等」切成「限时等」。
            self.cv.notify_all();
        }
        claimed
    }

    fn terminate(&self) {
        let guard = self.tree.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(tree) => tree.terminate(),
            None => {
                let _ = crate::win::terminate_pid(self.pid);
            }
        }
    }

    fn mark_finished(&self) {
        *self.finished.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.cv.notify_all();
    }

    /// 杀掉这条命令，并且**保证收尾不会被拖住**。
    ///
    /// `terminate()` 是尽力而为：安卓上 `su` 提权出来的子进程，App 根本没权限
    /// 杀（uid 0，CAP_KILL 检查会拒绝），借第二个 `su` 去杀又会被串行化到很久以后。
    /// 所以这里杀完只给 [`KILL_GRACE`] 的时间，到点还没结束就标记成已结束，
    /// 让上报线程立刻往下走——客户端该收到的超时/取消，不能因为收不干净就没了。
    fn kill_and_settle(&self, state: u8) -> bool {
        if !self.request_kill(state) {
            return false;
        }
        self.terminate();
        if !self.is_finished() {
            thread::sleep(KILL_GRACE);
        }
        if !self.is_finished() {
            self.forced.store(true, Ordering::SeqCst);
            self.mark_finished();
        }
        true
    }

    fn is_finished(&self) -> bool {
        *self.finished.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Everything shared between the reader loop and the per-command threads.
struct SessionCtx {
    rt: Arc<ServerRuntime>,
    sender: Sender,
    peer: String,
    active: Mutex<HashMap<u32, Arc<CommandSlot>>>,
    running: AtomicUsize,
    /// 这条连接是否已经提权。
    ///
    /// **会话级**：客户端在这条连接上发过一次提权命令之后，后续命令都走提权身份，
    /// 断开即失效。放在 `ServerRuntime` 上就变成全局了，那是错的。
    elevated: AtomicBool,
    /// 客户端点名的执行身份。
    ///
    /// **身份由客户端决定**：服务端只声明能力（有没有 su、有没有 rish），
    /// 用哪个是每次会话的选择——同一台执行端被不同客户端连时各选各的。
    ///
    /// 故意用原子而不是普通字段：客户端**会话中途**也能改（`SET_ELEVATE`）。
    /// 常驻解释器的身份写在进程上，改它要重启进程——但「能不能改」和
    /// 「改了要不要重启」是两件事，前者不该被后者绑住。
    elevate: AtomicU8,
    /// 客户端终端的列数（0 = 客户端没说，用配置里的）。
    ///
    /// **Resize 也要更新它**：PTY 自己的尺寸是改了，但重启解释器（切换身份）
    /// 时用的是这两个值——不更新的话窗口尺寸会被打回初始值，换行位置又和
    /// 客户端对不上。
    // PTY 只在 unix 上编，Windows 构建里这两个字段没有读者——那不是死代码，
    // 是平台差异，别让它变成警告。
    #[allow(dead_code)]
    pty_cols: AtomicU16,
    /// 客户端终端的行数。语义同 [`SessionCtx::pty_cols`]。
    #[allow(dead_code)]
    pty_rows: AtomicU16,
    /// 这条连接协商到的协议版本。
    ///
    /// v1 与 v2 的**唯一**行为差别就在会话保活上：v1 断开即杀（老行为，
    /// 老客户端不能被新服务端打死），v2 断开只脱附。
    ///
    /// 目前只用来记日志，但**必须留着**：客户端报「我这边是 v1」时，
    /// 排查问题第一眼要看的就是这个值。
    #[allow(dead_code)]
    proto: u16,
    /// 这条连接是不是保活会话（v2 + shell 模式）。
    ///
    /// exec 模式**永远**为 false：每条命令的输出来自 `CommandSlot` 的一次性
    /// 管道，没有可回放的会话对象，断开后留着进程只会变成一个「还在跑但
    /// 谁也看不到输出」的孤儿——那不是保活，是泄漏。
    keep_alive: bool,
    /// 本次会话的附身令牌。v2 在握手时生成、随 `HELLO_OK` 交给客户端；
    /// v1 为空（那台客户端根本不知道有这回事）。
    ///
    /// ⚠️ **core 里面它现在只有一个读者**：[`start_live_session`]，用来把
    /// 「客户端手里那个令牌」写进**自动会话**——两边必须是同一个值，否则客户端
    /// 附身会被判 `bad attach token`（2026-10-06 回归：`create_session` 一度
    /// 自己生成令牌，把自动会话的令牌换掉了，保活用例 22 条挂了 12 条）。
    ///
    /// 主动新建的会话（`SESSION_NEW`）**不用它**：那种会话有自己的令牌（见
    /// [`create_session`]）。
    ///
    /// 除此之外它还是**握手事实**：排查「客户端说附不上去」时，第一眼要看的就是
    /// 「这条连接发出去的是哪个令牌」，而这个字段就是它。
    attach_token: Option<AttachToken>,
    /// 这条连接**当前附在哪条会话上**（自动会话，或者后来附身上的旧会话）。
    ///
    /// 两个用途：
    ///
    /// 1. **输入路由**：`EXEC` / `STDIN` 必须写进**这条会话**的解释器。
    ///    重连的客户端附身到旧会话之后，命令却写进「这条连接自己新建的那条」
    ///    ——那就是「附身成功、敲什么都没反应」（2026-10-06 实测）。
    /// 2. **`SESSION_ATTACH` 只改「我附在哪」，绝不动别人**：附身到别的会话时，
    ///    这条连接原来那条**自动会话不许被回收**（2026-10-06 删掉的那条逻辑
    ///    正是它，真机上把用户正在用的会话杀了：`total_seq=542` 也照杀）。
    ///    见 `handle_session_message` 里 `SESSION_ATTACH` 分支的注释。
    ///
    /// 存 `Weak` 不存 `Arc`：会话的归属是注册表，这里只是「指一下」，
    /// 用强引用会让会话在摘表之后还被这条连接拖着。
    ///
    /// ⚠️ 这里记的是**会话**，不是「附身通道」：附身时服务端会新建一个
    /// `SessionAttachSink`，它和这条连接自己的那个不是同一个对象，
    /// 按通道指针去找会找不到（第一版就这么错过一次）。
    attached_session: Mutex<Option<std::sync::Weak<LiveSession>>>,
}

impl SessionCtx {
    /// 记下「这条连接现在附在哪条会话上」。见 [`SessionCtx::attached_session`]。
    fn remember_attached_session(&self, session: &Arc<LiveSession>) {
        *self
            .attached_session
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Arc::downgrade(session));
    }

    /// 这条连接现在附的那条会话（已被回收/摘表时是 `None`）。
    fn attached_session(&self) -> Option<Arc<LiveSession>> {
        self.attached_session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|w| w.upgrade())
    }

    /// 把**本连接自己那条自动会话**从这条连接的输出通道上摘下来
    /// （`SESSION_ATTACH` 附身到别的会话时调）。
    ///
    /// ## 这是**脱附**，不是回收——两者差得很远
    ///
    /// 2026-10-06 真机 bug：这里原来干的是「**回收**」（摘表 + `request_end`），
    /// 于是用户一直在敲命令的那条会话被杀了（`total_seq=542`，日志却写着
    /// `unused auto session`，一秒后就是 `exited with code 137`）。
    /// 那条逻辑**整条删掉了**，不要以任何形式加回来。
    ///
    /// 现在这里只做一件事：**摘通道**。会话照旧——
    /// 不摘表、不结束、不杀进程、不清日志、不动 `total_seq`，
    /// 用户可以随时附着回去，它的输出照常落盘。
    ///
    /// ## 为什么还是需要摘一下
    ///
    /// 不摘的话，这条连接会**同时**收到两条会话的输出：自己那条自动会话的
    /// 横幅与提示符，会混进用户真正在看的那条会话里。而那条自动会话是本次连接
    /// 刚建的、用户从没在里面工作过——它对用户没有价值，只该让出通道。
    /// 由服务端做这一处，两端客户端都不用改。
    ///
    /// ## 边界（严格按这个写，别放宽）
    ///
    /// 1. **只动本连接自己那条自动会话**（`Arc::ptr_eq` 比句柄，不比 id）。
    ///    用户一直在用的那条、用户主动新建的那些，**一个都不许碰**。
    /// 2. 只在「这条连接**明确附身到别的会话**」时触发。断开、重连、清理日志、
    ///    结束别人——都不触发（调用点只有 `SESSION_ATTACH` 一处）。
    /// 3. 摘完**不做任何别的清理**。别为了省资源再引入一条会动用户会话的路径。
    /// 4. 日志里**不许**出现「回收 / 结束 / 清理」这类词：那不是这里发生的事。
    fn detach_own_auto_session(&self, other: &Arc<LiveSession>) {
        let Some(own) = self.attached_session() else {
            return;
        };
        // 附身回自己那条自动会话（正常客户端就是这么用的）：什么都不用做。
        if Arc::ptr_eq(&own, other) {
            return;
        }
        // `detach_current` 只摘 `attached` 那个 sink；返回 false = 本来就没
        // 人附着（或者已经被别人摘了），那也没什么可摘的。
        if own.detach_current() {
            crate::logf!(
                self.rt.log,
                Level::Info,
                "peer={} attached to session {}; detached its own auto session {} from this \
                 connection's output (the session itself keeps running, stays in the list, \
                 and can be attached again)",
                self.peer,
                other.id,
                own.id
            );
        }
    }

    /// 记下终端尺寸；0 不覆盖已有值（客户端可能只是没带上）。
    #[allow(dead_code)]
    fn set_pty_size(&self, cols: u16, rows: u16) {
        if cols > 0 {
            self.pty_cols.store(cols, Ordering::Release);
        }
        if rows > 0 {
            self.pty_rows.store(rows, Ordering::Release);
        }
    }

    /// 建 PTY / 重启解释器时该用的尺寸。
    ///
    /// 客户端没说（0）才退回服务端配置，这样 PTY 从**第一行输出**起就和
    /// 客户端的行宽一致——晚一步发 RESIZE 已经来不及了。
    #[allow(dead_code)]
    fn pty_size(&self, cfg: &ServerConfig) -> (u16, u16) {
        let cols = self.pty_cols.load(Ordering::Acquire);
        let rows = self.pty_rows.load(Ordering::Acquire);
        (
            if cols > 0 { cols } else { cfg.pty_cols.max(1) },
            if rows > 0 { rows } else { cfg.pty_rows.max(1) },
        )
    }
}

impl SessionCtx {
    /// 当前会话的执行身份。
    fn elevate(&self) -> Elevate {
        Elevate::from_u8(self.elevate.load(Ordering::Acquire)).unwrap_or_default()
    }

    /// 换一个身份。返回是否真的变了。
    ///
    /// 只改这个字段**不会**影响已经在跑的解释器——常驻进程的身份写在进程上。
    /// shell / PTY 模式由各自的循环负责重启解释器；exec 模式每条命令都是新进程，
    /// 改完下一条就是新身份。
    fn set_elevate(&self, elevate: Elevate) -> bool {
        let old = self.elevate.swap(elevate.to_u8(), Ordering::AcqRel);
        old != elevate.to_u8()
    }
    fn active_snapshot(&self) -> Vec<Arc<CommandSlot>> {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect()
    }

    fn lookup(&self, id: u32) -> Option<Arc<CommandSlot>> {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .cloned()
    }

    fn forget(&self, id: u32) {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PipeKind {
    Stdout,
    Stderr,
}

impl PipeKind {
    fn message(self, data: Vec<u8>) -> Message {
        match self {
            PipeKind::Stdout => Message::Stdout { data },
            PipeKind::Stderr => Message::Stderr { data },
        }
    }
}

// ---------------------------------------------------------------------------
// 会话保活（v2）：输出走哪条路 + `SESSION_*` 的处理
// ---------------------------------------------------------------------------

/// 一段输出的去处。
///
/// 两种会话循环（PTY / 管道）共用它：
///
/// * `Plain` —— 老行为：直接写连接。v1、以及没注册成保活会话的连接走这条。
/// * `Session` —— 保活会话：先记进会话（ring + 日志），**有人附着才转发**。
///
/// 这就是「读线程永远不阻塞」的落点：`Session` 那一支里没有任何一处会因为
/// 客户端慢 / 断开而卡住或退出——转发失败只脱附。
#[derive(Clone)]
enum SessionOut {
    Plain(Sender),
    Session(SessionRuntime),
}

impl SessionOut {
    /// 输出一个块。返回值只表示「这条连接还能不能用」，**不表示会话要不要继续**。
    fn emit(&self, id: u32, kind: PipeKind, data: Vec<u8>) -> bool {
        match self {
            SessionOut::Plain(sender) => sender.send_message(id, kind.message(data)).is_ok(),
            // 保活会话：**先 ring + 落盘，再（有人附着时）转发**。
            // 转发失败也不返回 false——会话照跑、读线程照读（见模块注释第 1 条）。
            SessionOut::Session(runtime) => {
                if !data.is_empty() {
                    match runtime.session.sink() {
                        Some(sink) => {
                            // 有人附着：转发时**跳过这条连接已经回放过的部分**，
                            // 免得刚回放完那一段又被实时转发送一遍。
                            if let Some(sent) = sink.replay_progress() {
                                runtime.session.write_output_from(
                                    &runtime.log,
                                    &data,
                                    Some(&sent),
                                );
                            } else {
                                runtime.session.write_output(&runtime.log, &data);
                            }
                        }
                        None => {
                            runtime.session.write_output(&runtime.log, &data);
                        }
                    }
                }
                // 会话已经不在注册表里（被 SESSION_KILL 了）：让调用方收尾。
                runtime.still_registered()
            }
        }
    }

    fn logger(&self) -> Logger {
        match self {
            SessionOut::Plain(sender) => sender.logger(),
            SessionOut::Session(runtime) => runtime.log.clone(),
        }
    }
}

/// 一条保活会话在服务端的句柄：注册表 + 这个会话 + 它的 id。
#[derive(Clone)]
struct SessionRuntime {
    id: String,
    registry: Arc<SessionRegistry>,
    session: Arc<LiveSession>,
    log: Logger,
    /// **创建这条会话的连接**的通道。
    ///
    /// 会话一建出来就把它附上：客户端连上来当然要立刻看到输出，而不是
    /// 先发一条 `SESSION_ATTACH` 才给（那是**重连**才需要的动作）。
    /// 断线时脱掉的也正是它——「断开 = 只脱附」里的那个「附」。
    ///
    /// 存成 `dyn` 而不是具体类型：附身/脱附/转发都要按 trait 对象用，
    /// 具体类型只在建它的那一处需要。
    sink: Arc<dyn SessionSink>,
}

impl SessionRuntime {
    /// 这个会话还在注册表里吗（`SESSION_KILL` 会把它摘掉）。
    ///
    /// 会话循环用它判断「还要不要继续读写解释器」——被别的客户端杀掉的会话，
    /// 这边不该继续往里塞命令。
    fn still_registered(&self) -> bool {
        self.registry.get(&self.id).is_some()
    }
}

/// 把「这条连接的发送端」包成一个可以挂到会话上的字节通道。
///
/// 一个附身通道 = 一条连接的一个方向。`SESSION_DETACH` 之后它就没人用了，
/// 但**会话不会因此结束**。
///
/// ⚠️ 管道式会话里 stdout 和 stderr 是两路，但**回放窗口只有一条字节流**：
/// 重连之后两路按产出顺序合并，客户端分不出哪段是错误输出。这是刻意的
/// 取舍——给 stderr 插标记会污染字节流（终端会把标记显示成乱码），
/// 而「丢原始字节」比「分不出颜色」严重得多。实时那一趟照样带着 STDERR kind。
struct SessionAttachSink {
    sender: Sender,
    /// 回放期间读线程不转发实时输出（见 [`SessionSink::replaying`]）。
    replaying: AtomicBool,
    /// 这条连接**已经送出去**的字节序号（回放和实时转发共用的一本账）。
    ///
    /// 为什么必须记账：回放是「读历史 → 写连接」两步，中间新输出会同时从
    /// 回放和实时转发两条路冲向客户端；没有这本账，用户重连后就会看到
    /// 重复的字（在终端上表现为「同一行出现两遍」）。
    sent_seq: Arc<AtomicU64>,
}

impl SessionSink for SessionAttachSink {
    fn send_sink(&self, id: u32, message: Message) -> Result<(), String> {
        self.sender
            .send_message(id, message)
            .map_err(|e| e.to_string())
    }

    fn replaying(&self) -> bool {
        self.replaying.load(Ordering::Acquire)
    }

    fn set_replaying(&self, replaying: bool) {
        self.replaying.store(replaying, Ordering::Release);
    }

    fn replay_progress(&self) -> Option<Arc<AtomicU64>> {
        Some(self.sent_seq.clone())
    }
}

/// 会话类消息一共 10 种 kind，只有它们的**语义**是「操作一个保活会话」。
///
/// 单独拎出来是为了让三种会话循环（exec / 管道 shell / PTY shell）都用同一段
/// 处理代码：`FileSession::is_file_message` 是同样的做法（先例）。
///
/// ⚠️ **这是白名单，漏一条就等于那条消息不存在**。2026-10-06 实测踩过：
/// `SessionNew` 写好了处理分支、协议也发了 0x78，但这里没列它 ⇒ 消息进不了
/// [`handle_session_message`]，掉进会话循环最后那个兜底 arm，回一句
/// `unexpected SESSION_NEW message`（BAD_REQUEST），客户端看到的是
/// 「新建会话失败」，服务端日志里连一行「新建」都没有。
///
/// 所以**加会话类消息时，这里和 [`handle_session_message`] 必须一起改**：
/// 一个决定「进不进得来」，一个决定「进来之后干什么」。
fn is_session_message(message: &Message) -> bool {
    matches!(
        message,
        Message::SessionList { .. }
            | Message::SessionInfo { .. }
            | Message::SessionAttach { .. }
            | Message::SessionDetach { .. }
            | Message::SessionKill { .. }
            | Message::SessionReplay { .. }
            | Message::SessionOk { .. }
            | Message::SessionClearLog { .. }
            | Message::SessionNew { .. }
            | Message::SessionRename { .. }
    )
}

/// `SESSION_LIST` 的应答内容：每条会话一行元数据，**其中最多一条 `own = true`**。
///
/// `own` 说的是「**这一条就是发起本次请求那条连接的自动会话**」（客户端一连上，
/// 服务端替它建好的那条）。要算它，必须同时知道两件事：
///
/// * 表里现在有哪几条会话（`registry.snapshot()`）；
/// * **是谁在问**（`ctx.attached_session()`）。
///
/// 所以它只能在这里算，不能放进 [`LiveSession::info`](crate::registry::LiveSession::info)
/// ——那条路没有「谁在问」这个上下文，[`SessionInfo::own`] 在那边一律是 `false`。
///
/// 判等用 `Arc::ptr_eq`（比句柄），**不比 id 字符串**：id 是 32 位十六进制随机数，
/// 比字符串等于把「是不是同一条」这件事交给运气。`ctx.attached_session()` 给的
/// 就是那个 `Arc`，直接比就行。
///
/// 客户端拿它干什么（2026-10-06 真机缺陷）：它要把「自己那条会话的 id」和
/// 「自己握手拿到的 attach_token」成对存下来，杀掉 App 之后再回来附身。
/// 没有这个字段之前它只能猜（优先 attached、否则挑最新），真机上挑错了一条旧会话、
/// 却存了本次连接的令牌，重连就被判 `bad attach token`。
fn sessions_with_own(
    ctx: &Arc<SessionCtx>,
    registry: &Arc<SessionRegistry>,
) -> Vec<bshell_proto::SessionInfo> {
    let own = ctx.attached_session();
    let mut sessions: Vec<bshell_proto::SessionInfo> =
        registry.snapshot().iter().map(|s| s.info()).collect();
    // 一条应答里最多一条 true：先全部清掉，再标那一条。
    for info in sessions.iter_mut() {
        info.own = false;
    }
    if let Some(own) = own {
        for info in sessions.iter_mut() {
            if info.id == own.id {
                info.own = true;
                break;
            }
        }
    }
    sessions
}

/// 处理一条 `SESSION_*` 请求。返回 true 表示消息已经被处理掉了。
///
/// `own_sink`：这条连接是不是本来就是某个会话的附身者（从会话循环里传进来），
/// 用来判断 `SESSION_DETACH` 之后要不要顺手把当前会话也脱掉。
fn handle_session_message(
    ctx: &Arc<SessionCtx>,
    id: u32,
    message: Message,
    own_sink: Option<&Arc<SessionAttachSink>>,
) -> bool {
    let registry = ctx.rt.registry.clone();
    let sender = ctx.sender.clone();
    let log = ctx.rt.log.clone();
    let peer = ctx.peer.clone();

    match message {
        Message::SessionList { .. } => {
            let sessions = sessions_with_own(ctx, &registry);
            crate::logf!(
                log,
                Level::Info,
                "peer={peer} asked for the session list ({} live)",
                sessions.len()
            );
            let _ = sender.send_message(
                id,
                Message::SessionList {
                    sessions,
                    // 执行端的启动标识：客户端拿它区分「会话都没了」和
                    // 「执行端重启过」。core 不生成它（安卓那边读 boot_id）。
                    boot_id: ctx.rt.cfg.boot_id(),
                },
            );
        }
        Message::SessionInfo { .. } => {
            // 请求方向：单条的 `SESSION_INFO` 只有服务端会发，客户端发过来
            // 是协议用错，如实报错而不是猜。
            let _ = sender.error(
                id,
                ErrorCode::BadRequest,
                "SESSION_INFO is a server-to-client message; use SESSION_LIST",
            );
        }
        Message::SessionAttach {
            id: session_id,
            from_seq,
            token,
        } => {
            let Some(session) = registry.get(&session_id) else {
                let _ = sender.error(
                    id,
                    ErrorCode::NotFound,
                    format!("no live session {session_id}"),
                );
                return true;
            };
            if !registry.check_token_diag(&session, &token, ctx.attach_token.as_ref()) {
                let _ = sender.error(
                    id,
                    ErrorCode::Unauthorized,
                    "attach token does not match this session",
                );
                return true;
            }
            let sink = Arc::new(SessionAttachSink {
                sender: sender.clone(),
                replaying: AtomicBool::new(false),
                // 起点未知：回放第一件事就是把它校准到**对齐后**的起点。
                sent_seq: Arc::new(AtomicU64::new(0)),
            });
            // ★ **这里曾经有一条「顺手回收自己那条自动会话」的逻辑，2026-10-06
            // 删掉了**——它在真机上把用户正在用的会话杀了：
            //
            // ```text
            // created session cf644015… (普通 pty, 70x41, unattached)
            // attached to session cf644015…; reclaimed its own unused session 0033a12b…
            // session 0033a12b… process pid=11597 exited with code 137
            // ```
            //
            // 那条 0033a12b 当时 `total_seq=542`、里面跑着用户刚起的循环：
            // 它**不是** unused，它就是用户一直在敲命令的那条。
            //
            // 为什么不能靠「收紧条件」补救：
            // * 「有输出才回收」不成立——提示符本身就让 total_seq 从 47 起步，
            //   等于永不回收；
            // * 「曾被 attach 过才回收」更不成立——自动会话天生就被 attach。
            //
            // 也就是说「自动会话是没人用的一次性资源」这个前提本身就是错的。
            // 所以现在的口径是：**会话的清理只由用户显式动作触发**
            // （`SESSION_KILL` / 一键清理 / 特权清理 / 特权不保活那条配置），
            // 与「保留不设上限、只显示占用并给手动清理入口」一致。
            //
            // 代价是每条连接都会留下它自己的自动会话（连十次就有十条）——
            // 这是**有意接受**的：会话行里的 `own` 字段能标出「这条是本连接的
            // 自动会话」，用户看得见、也删得掉。**不要再为了省这几条会话，
            // 加任何会自动杀用户会话的机制。**
            //
            // 取而代之的只是一步**脱附**：把自己那条自动会话从这条连接的输出
            // 通道上摘下来（它活着、在表里、随时能附回去），免得它的横幅与
            // 提示符混进用户正在看的那条会话里。见 `detach_own_auto_session`。
            ctx.detach_own_auto_session(&session);
            let granted = session.attach(sink.clone() as Arc<dyn SessionSink>, from_seq);
            // 从现在起，这条连接的输入进**这条**会话（见 `attached_session`）。
            ctx.remember_attached_session(&session);
            sink.sent_seq.store(granted.replay_start, Ordering::Release);
            crate::logf!(
                log,
                Level::Info,
                "peer={peer} attached to session {session_id} from seq {from_seq} \
                 (replay starts at {}, total {}, replaced={})",
                granted.replay_start,
                granted.total_seq,
                granted.replaced_previous
            );
            // 确认里带的是**对齐后**的起点：客户端据此知道有没有丢一段。
            let _ = sender.send_message(id, session_ok(&session_id, granted.replay_start, true));
            let replayed = replay_session(&session, &sink, id, granted.replay_start);
            session.finish_attach();
            crate::logf!(
                log,
                Level::Info,
                "peer={peer} session {session_id} replayed {replayed} byte(s), live from seq {}",
                session.total_seq()
            );
        }
        Message::SessionDetach { id: session_id, token } => {
            let Some(session) = registry.get(&session_id) else {
                let _ = sender.error(
                    id,
                    ErrorCode::NotFound,
                    format!("no live session {session_id}"),
                );
                return true;
            };
            if !registry.check_token_diag(&session, &token, ctx.attach_token.as_ref()) {
                let _ = sender.error(
                    id,
                    ErrorCode::Unauthorized,
                    "attach token does not match this session",
                );
                return true;
            }
            // **只脱附**：解释器、前台作业、日志全部继续跑。
            let was_attached = session.detach_current();
            crate::logf!(
                log,
                Level::Info,
                "peer={peer} detached from session {session_id} (was_attached={was_attached}); \
                 the session keeps running"
            );
            let _ = sender.send_message(
                id,
                session_ok(&session_id, session.total_seq(), false),
            );
        }
        Message::SessionKill { id: session_id, token } => {
            let Some(session) = registry.get(&session_id) else {
                let _ = sender.error(
                    id,
                    ErrorCode::NotFound,
                    format!("no live session {session_id}"),
                );
                return true;
            };
            if !registry.check_token_diag(&session, &token, ctx.attach_token.as_ref()) {
                let _ = sender.error(
                    id,
                    ErrorCode::Unauthorized,
                    "attach token does not match this session",
                );
                return true;
            }
            // 这是**唯一**会真的动手结束会话的地方（另一处是执行端自己退出）。
            // 从表里摘掉 + 请求结束；**回收由该会话的回收线程独家负责**。
            registry.remove(&session_id);
            session.detach_current();
            let graceful = session.graceful_kill.load(Ordering::Acquire);
            let total = session.total_seq();
            let did = session.request_end(graceful);
            crate::logf!(
                log,
                Level::Info,
                "peer={peer} killed session {session_id} (graceful={graceful}, signalled={did})"
            );
            let _ = sender.send_message(id, session_ok(&session_id, total, false));
        }
        Message::SessionClearLog { id: session_id, token } => {
            let Some(session) = registry.get(&session_id) else {
                let _ = sender.error(
                    id,
                    ErrorCode::NotFound,
                    format!("no live session {session_id}"),
                );
                return true;
            };
            if !registry.check_token_diag(&session, &token, ctx.attach_token.as_ref()) {
                let _ = sender.error(
                    id,
                    ErrorCode::Unauthorized,
                    "attach token does not match this session",
                );
                return true;
            }
            let was = session.truncate_log();
            crate::logf!(
                log,
                Level::Info,
                "peer={peer} cleared the log of session {session_id} ({was} byte(s) dropped); \
                 the session keeps running"
            );
            let _ = sender.send_message(
                id,
                session_ok(&session_id, session.total_seq(), session.attached()),
            );
        }
        Message::SessionNew {
            cols,
            rows,
            elevate,
            open,
        } => {
            // 1) 身份：拿不到就别建。**不降级**——用户要的是「再来一条能干活的
            //    会话」，悄悄退回普通身份等于给了他一条身份不对的会话，
            //    比直接报错难查得多。
            let wanted = Elevate::from_u8(elevate).unwrap_or_default();
            if ctx.rt.cfg.shell_for(wanted).is_none() {
                let _ = sender.error(id, ErrorCode::Denied, ctx.rt.cfg.why_unavailable(wanted));
                crate::logf!(
                    log,
                    Level::Warn,
                    "peer={peer} asked for a new {} session but this execution end has no \
                     such identity",
                    wanted.name()
                );
                return true;
            }
            // 2) 这个身份要不要保活：和自动会话**同一条规则**（同一个配置项）。
            //    `no_keepalive_privileged` 打开时不建：那种会话断开就没，
            //    不是用户要的「多任务并行」。
            if !ctx.rt.cfg.keepalive || (ctx.rt.cfg.no_keepalive_privileged && wanted != Elevate::None)
            {
                let _ = sender.error(
                    id,
                    ErrorCode::Denied,
                    "this execution end does not create new keep-alive sessions for that \
                     identity",
                );
                crate::logf!(
                    log,
                    Level::Warn,
                    "peer={peer} asked for a new {} session; keep-alive is off for it here",
                    wanted.name()
                );
                return true;
            }
            // 3) 尺寸：0 = 没说，用执行端的配置（和握手那条路一致）。
            let (cc, rr) = ctx.pty_size(&ctx.rt.cfg);
            let cols = if cols == 0 { cc } else { cols };
            let rows = if rows == 0 { rr } else { rows };
            // 4) 建会话并登记。**不附着**：发起请求的这条连接仍然附着在它原来
            //    那条会话上（要不要切过去是客户端的事）。所以整段都**不**调
            //    `remember_attached_session`——那会把「我附在哪儿」改错，
            //    输入路由和孤儿回收都跟着错。
            //
            //    令牌：**新会话自己生成一个**（不是本次连接握手时那个）。
            //    为什么和自动会话不同：自动会话必须用**握手那个**（客户端从
            //    `HELLO_OK` 拿到的就是它）；主动新建的这条则各自一份，客户端把
            //    「会话 id + 它的令牌」成对存起来，某一条的凭据泄露不会牵连别的
            //    会话。这个令牌由下面那条 `SESSION_OK.attach_token` 交给客户端
            //    ——**和写进 `LiveSession` 的必须是同一个**（就是从
            //    `session.attach_token` 读出来的这一个）。
            //
            //    ★ 2026-10-07（用户要求：凭据可选、创建时选）★：
            //    `open != 0` ⇒ **这条会话不设令牌** ✓ 谁都能附 ✓
            //    为的是「多设备共用一条会话」——令牌只在创建它的那条连接里给过
            //    一次 ✗ 另一台设备拿不到 ⇒ 那种会话对它就永远打不开 ✓
            //    ⚠️ 这是**逐会话**的选择 ✓ 默认（`open == 0`）与以前**完全一样** ✓
            //    ⚠️ 会话建好之后**不可改** ✓ 中途改会让「谁有权限」说不清 ✓
            //    （与 `attach_token` 建会话时就定下是同一个理由 ✓）。
            let attach_token = if open != 0 {
                AttachToken::open()
            } else {
                AttachToken::generate()
            };
            let session = create_session(ctx, wanted, cols, rows, attach_token);
            // 5) ★ **真把解释器起起来**，并把输出接进这条会话。
            //
            //    2026-10-06 真机缺陷：这一步漏了 ⇒ 建出来的是一条**空壳**
            //    （列表里看得见、attached=yes、total_seq 恒为 0、敲什么都没反应、
            //    日志 0 字节）。只入表不等于会话能用。
            //
            //    起不来就**别留一条死会话**：摘表 + 回错误。留着的危害比报错大
            //    ——用户会以为「多任务并行能用了」。
            if let Err(e) = start_interpreter_in_session(ctx, &session, wanted, cols, rows) {
                registry.remove(&session.id);
                let _ = sender.error(
                    id,
                    ErrorCode::Internal,
                    format!("cannot start an interpreter for the new session: {e}"),
                );
                crate::logf!(
                    log,
                    Level::Warn,
                    "peer={peer} asked for a new {} session but the interpreter did not start: {e}",
                    wanted.name()
                );
                return true;
            }
            // 令牌：**新会话自己的那一个**（不是本次连接握手时那个）。
            //
            // ⚠️ 这里读出来的必须和上面 `create_session` 写进去的是**同一个**
            // （同一个对象、同一个值）：它就是客户端要存下来的那份凭据。
            let token = session.attach_token.get().map(|t| t.to_vec()).unwrap_or_default();
            // ★ 2026-10-07（凭据可选）：**在移动 `attach_token` 之前**记下
            //   这条会话是不是开放的 ✓ 下面 `SessionOk` 要如实回报它 ✓
            //   （`session.attach_token` 是个字段 ✓ 不会因为 `create_session`
            //    收了所有权就失效 ✓ 这里读的是**会话自己**那份 ✓）。
            let session_is_open = session.attach_token.is_open();
            let total = session.total_seq();
            crate::logf!(
                log,
                Level::Info,
                "peer={peer} created session {} ({} {}, {}x{}, unattached); {} live session(s)",
                session.id,
                wanted.name(),
                if ctx.rt.cfg.use_pty { "pty" } else { "pipe" },
                cols,
                rows,
                registry.len()
            );
            // 应答一：确认 + **把新会话的令牌交回去**（客户端要存下来）。
            let _ = sender.send_message(
                id,
                Message::SessionOk {
                    id: session.id.clone(),
                    next_seq: total,
                    // 新会话是**未附着**的（发起连接仍附在自己那条上）。
                    attached: false,
                    attach_token: token,
                    // ★ 2026-10-07（凭据可选）：**如实回报**这条会话是不是开放的 ✓
                    //   客户端据此决定「要不要存令牌」✓
                    //   也用它判断老执行端有没有照办 ✓（见字段注释 ✓）。
                    open: u8::from(session_is_open),
                },
            );
            // 应答二：新会话的元数据，客户端拿到就能上新任务页。
            // `own` 恒为 false —— 它不是「发起本次请求那条连接的自动会话」。
            let _ = sender.send_message(
                id,
                Message::SessionInfo {
                    info: session.info(),
                },
            );
        }
        Message::SessionRename { id: session_id, token, name } => {
            let Some(session) = registry.get(&session_id) else {
                let _ = sender.error(
                    id,
                    ErrorCode::NotFound,
                    format!("no live session {session_id}"),
                );
                return true;
            };
            // 令牌校验与 ATTACH / DETACH / KILL 完全一致：必须是**这条会话自己的**。
            if !registry.check_token_diag(&session, &token, ctx.attach_token.as_ref()) {
                let _ = sender.error(
                    id,
                    ErrorCode::Unauthorized,
                    "attach token does not match this session",
                );
                return true;
            }
            // 清洗放在 `set_name` 里（去首尾空白、去控制字符含 TAB/换行、
            // 按字符数截到 24）。空串 / 全是空白 ⇒ 清除名称。
            session.set_name(Some(&name));
            let cleaned = session.name();
            crate::logf!(
                log,
                Level::Info,
                "peer={peer} renamed session {session_id} to {}",
                match &cleaned {
                    Some(n) => format!("{n:?}"),
                    // 说清是「清除」而不是「改成一个空名字」。
                    None => "(no name: cleared)".to_string(),
                }
            );
            // 应答：**改名之后**的那条会话（含新名称），客户端据此刷新列表。
            let _ = sender.send_message(
                id,
                Message::SessionInfo {
                    info: session.info(),
                },
            );
        }
        Message::SessionReplay { .. } | Message::SessionOk { .. } => {
            let _ = sender.error(
                id,
                ErrorCode::BadRequest,
                "SESSION_REPLAY / SESSION_OK are server-to-client messages",
            );
        }
        other => {
            let _ = sender.error(
                id,
                ErrorCode::BadRequest,
                format!("unexpected {} message", other.kind_name()),
            );
        }
    }
    // 顺带把「当前这条连接还是不是某个会话的附身者」记一笔：`SESSION_DETACH`
    // 之后调用方（会话循环）要据此决定还转不转发。
    let _ = own_sink;
    true
}

/// `SESSION_OK`。`next_seq` 是**这次操作之后客户端应该记住的位置**。
///
/// `ATTACH` 时它是**对齐后**的回放起点（可能比客户端请求的大，那就是丢了
/// 一段）；`DETACH` / `KILL` 时它是会话当前的总序号。
fn session_ok(session_id: &str, next_seq: u64, attached: bool) -> Message {
    Message::SessionOk {
        id: session_id.to_string(),
        next_seq,
        attached,
        // 这些应答（ATTACH / DETACH / KILL / CLEAR_LOG）不走「新建」那条路：
        // 令牌留在客户端手上（自动会话用的就是握手那个），这里不必重复发。
        attach_token: Vec::new(),
        // 2026-10-07（凭据可选）：`open` 只在**新建会话**那条应答里才有意义 ✓
        // 这几个操作与"这条会话开不开放"无关 ✓ 一律报 0 ✓
        // （客户端只认新建那条应答里的 `open` ✓ 见 `SessionOk::open` 注释 ✓）。
        open: 0,
    }
}

/// 建一条保活会话并登记进注册表。
///
/// **必须在起解释器之前调**：客户端附上来时要能看到「从第一个字节起」的输出，
/// 晚一步注册就会缺掉开头那一屏（用户重连之后第一眼看到的就是残缺的提示符）。
///
/// 附身令牌是**握手时**生成的（那时候才来得及随 `HELLO_OK` 交给客户端），
/// 这里只是把它搬进会话。所以客户端附回自己的会话时用的是同一条连接握完手
/// 拿到的那个令牌。
///
/// ## 入表那一刻就要判「这个身份要不要保活」
///
/// `ServerConfig::no_keepalive_privileged` 打开时，`elevate != None` 的会话
/// **根本不入表**（返回 `None`）：调用方退回 v1 的老行为（连接断开即结束）。
///
/// 为什么判在这里而不是在客户端断开时：断开那条路有三条通道（蓝牙 / WiFi
/// 文件 / WiFi 终端），而且 `SESSION_LIST` 也会把会话报出去。**建会话时判一次**
/// 是唯一对所有路径都精确生效的位置。
fn start_live_session(
    ctx: &Arc<SessionCtx>,
    elevate: Elevate,
    cols: u16,
    rows: u16,
) -> Option<SessionRuntime> {
    let cfg = &ctx.rt.cfg;
    // **总开关先判**：关掉时任何身份都不入表。
    if !cfg.keepalive {
        return None;
    }
    if cfg.no_keepalive_privileged && elevate != Elevate::None {
        crate::logf!(
            ctx.rt.log,
            Level::Warn,
            "peer={} asked for a {} session; this execution end does not keep privileged \
             sessions alive, falling back to the v1 behaviour",
            ctx.peer,
            elevate.name()
        );
        return None;
    }
    // 建会话（含入表）走 `create_session`，这里只负责把**发起连接的**通道附上去。
    //
    // ★ 令牌传**握手那个**（`ctx.attach_token`）：客户端从 `HELLO_OK` 拿到的
    // 就是它，两边必须是同一个，否则客户端附身会被判 `bad attach token`。
    // （2026-10-06 回归：`create_session` 一度自己生成令牌，自动会话的令牌被换掉，
    //   保活用例 22 条挂了 12 条。）
    let session = create_session(
        ctx,
        elevate,
        cols,
        rows,
        ctx.attach_token
            .clone()
            .unwrap_or_else(AttachToken::default),
    );
    let id = session.id.clone();
    // **建好就附上**：客户端连上来当然要立刻看到提示符和输出。
    // 断线时脱掉的也正是这条通道（见各会话循环的收尾分支）。
    let sink_ref = Arc::new(SessionAttachSink {
        sender: ctx.sender.clone(),
        replaying: AtomicBool::new(false),
        sent_seq: Arc::new(AtomicU64::new(0)),
    });
    let sink: Arc<dyn SessionSink> = sink_ref;
    let granted = session.attach(sink.clone(), session.total_seq());
    // 从零开始附，没有历史要回放，所以直接恢复实时转发。
    session.finish_attach();
    if let Some(sent) = sink.replay_progress() {
        sent.store(granted.replay_start, Ordering::Release);
    }
    let runtime = SessionRuntime {
        id,
        registry: ctx.rt.registry.clone(),
        session: session.clone(),
        log: ctx.rt.log.clone(),
        sink,
    };
    // 记下「这条连接现在附在哪条会话上」——输入路由和孤儿会话回收都要它
    // （见 `SessionCtx::attached_session`）。`start_live_session` 是**唯一**
    // 建自动会话的地方，所以这里登记就够了，不需要别处再补。
    ctx.remember_attached_session(&runtime.session);
    Some(runtime)
}

/// 建一条会话并登记进表，**但不附任何通道**。
///
/// 和 [`start_live_session`] 的区别只有一点：那条会顺手把**发起连接的**通道
/// 附上去（「连上就该看到提示符」），这条**不附**——用户主动要的第二条会话，
/// 发起请求的那条连接仍然附着在它原来那条会话上，要不要切过去是客户端的事。
///
/// ## 令牌**由调用方给**，这里绝不自己生成
///
/// ⚠️ 2026-10-06 回归（集成测试抓到的，12/22 条挂）：这个函数一度自己
/// `AttachToken::generate()`，而 [`start_live_session`] 又改成调用它 ⇒
/// **自动会话也拿到了一个新令牌**，客户端手里却是握手时那个 ⇒ 附身被拒
/// `bad attach token` ⇒ 保活用例大面积读超时（不是断言失败，是「等不到应答」）。
/// 所以令牌**必须由调用方决定**：
///
/// * 自动会话（`start_live_session`）传**握手那个**（`SessionCtx.attach_token`）
///   ——客户端从 `HELLO_OK` 拿到的就是它；
/// * 主动新建（`SESSION_NEW`）传 `AttachToken::generate()`——「一个会话一份凭据」。
///
/// 「建」和「附」拆开之后，两条路都只走这一份建会话的代码：
/// id 生成、日志路径、ring 上限、令牌、入表，全在一起，不会漂移。
fn create_session(
    ctx: &Arc<SessionCtx>,
    elevate: Elevate,
    cols: u16,
    rows: u16,
    attach_token: AttachToken,
) -> Arc<LiveSession> {
    let cfg = &ctx.rt.cfg;
    let id = new_session_id();
    // 先确保 `sessions/` 子目录存在，再算文件名——`session_log_path` 要的是
    // **会话目录**，不是子目录（传错会多套一层，客户端按 `log_path` 打不开）。
    let log_path = crate::registry::ensure_log_dir(&cfg.session_dir())
        .map(|_| crate::registry::session_log_path(&cfg.session_dir(), &id));
    if log_path.is_none() {
        crate::logf!(
            ctx.rt.log,
            Level::Warn,
            "session {id}: cannot create {}; this session will not be replayable from disk",
            cfg.session_dir().display()
        );
    }
    let session = LiveSession::open(SessionInit {
        id,
        created_at: crate::registry::now_unix(),
        elevate,
        cols,
        rows,
        log_path,
        ring_bytes: cfg.session_ring_bytes(),
        attach_token,
    });
    ctx.rt.registry.insert(session.clone());
    session
}

/// 给一条**已经建好的**会话起解释器，并把输出接进它自己。
///
/// ## 为什么必须有这一步（2026-10-06 真机缺陷）
///
/// `SESSION_NEW` 第一版只做了 `LiveSession::open` + 入表——**没有起解释器、
/// 没有接输出泵**。结果是一条「空壳会话」：列表里看得见、`attached=yes`、
/// `last_activity` 不再更新、`total_seq` 恒为 0，敲什么都没反应，日志 0 字节。
/// 用户以为「多任务并行能用了」，实际拿到一条死会话。
///
/// 自动会话那条路之所以能用，是因为 `run_shell_session` /
/// `run_pty_shell_session` 在循环外面替它起了进程、接了泵。所以这里把
/// 「起进程 + 接输出」抽出来，让**新建的会话**也走同一条路。
///
/// ## 输出接到哪里
///
/// 接进**这条会话自己**（`SessionOut::Session(rt)`）：于是 ring、磁盘日志、
/// 「有人附着才转发」这三件事全都自动成立，不需要为新建的会话另写一套。
///
/// ## 保活
///
/// 这里只负责把进程起起来。谁都不许动它：`force_kill` 仍然只在
/// [`LiveSession::request_end`](crate::registry::LiveSession::request_end)
/// 里置位，客户端断开只脱附。
fn start_interpreter_in_session(
    ctx: &Arc<SessionCtx>,
    session: &Arc<LiveSession>,
    elevate: Elevate,
    // ⚠️ Windows 构建里 `cols` / `rows` 没有读者：管道式的尺寸由环境变量在
    // `spawn_shell` 里给（PTY 才有「终端尺寸」这回事，而 PTY 是 unix 专属）。
    // 这不是死参数，是平台差异——别让它们变成警告。
    #[cfg_attr(not(unix), allow(unused_variables))] cols: u16,
    #[cfg_attr(not(unix), allow(unused_variables))] rows: u16,
) -> Result<(), String> {
    let cfg = &ctx.rt.cfg;
    let Some((shell, kill_via)) = cfg.shell_for(elevate) else {
        return Err(cfg.why_unavailable(elevate));
    };
    let kill_via = kill_via.map(|v| v.to_vec());
    let shell = shell.clone();

    // 这条会话自己的输出通道（和自动会话那套是同一种东西）。
    let ids = Arc::new(AtomicU32::new(0));
    let sink = Arc::new(SessionAttachSink {
        sender: ctx.sender.clone(),
        replaying: AtomicBool::new(false),
        sent_seq: Arc::new(AtomicU64::new(0)),
    });
    let out = SessionOut::Session(SessionRuntime {
        id: session.id.clone(),
        registry: ctx.rt.registry.clone(),
        session: session.clone(),
        log: ctx.rt.log.clone(),
        sink,
    });

    #[cfg(unix)]
    if cfg.use_pty {
        start_interpreter_on_new_pty(ctx, session, &shell, cols, rows, &ids, &out)?;
        return Ok(());
    }

    // 管道式：起进程 + 两个泵，stdin 交给会话托管（附身回来的连接往里写命令）。
    let sh = spawn_pipe_shell(ctx, &ids, &shell, kill_via.as_deref(), &out)?;
    crate::logf!(
        ctx.rt.log,
        Level::Info,
        "session {}: interpreter started (pid={}, {})",
        session.id,
        sh.pid,
        shell.describe()
    );
    let PipeShell {
        stdin, child, slot, ..
    } = sh;
    if let Some(h) = stdin.lock().unwrap_or_else(|e| e.into_inner()).take() {
        session.park_stdin(h);
    }
    // ⚠️ **进程树控制权必须一起托管**（2026-10-06 真机缺陷：漏了它，新建的会话
    // 「起来一秒就自己走、code=0」）。它是「最后一个句柄关闭时杀整棵树」的作业
    // 对象（Windows）；留在这里跟着 `slot` 一起 drop 的话，会话**当场**被杀，
    // 而日志上显示成「进程自己退出了，code=0」——和 `LiveSession::tree` 的注释
    // 里预言的一模一样，特别难查。
    //
    // 自动会话那条路（`run_shell_session` 的脱附分支）是同样的三行，这里对齐。
    let tree = slot.tree.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(tree) = tree {
        session.park_tree(tree);
    } else {
        crate::logf!(
            ctx.rt.log,
            Level::Debug,
            "session {} has no process tree control; cancel will only kill the top process",
            session.id
        );
    }
    session.park_child(child);
    // 回收线程接手 `wait`：它只等、只收尸，绝不主动杀（见 `spawn_reaper`）。
    spawn_reaper(session.clone(), ctx.rt.log.clone());
    Ok(())
}

/// PTY 版：给新建的会话开一个**自己的**终端，起解释器，并起一个
/// **属于会话**的读线程。
///
/// 为什么读线程不属于任何连接（这一点和自动会话不同）：自动会话的读线程挂在
/// 创建它的那条连接上，**连接断开之后那条线程继续活着**（这是保活成立的关键），
/// 但它终究随连接线程的代码走。新建的会话可能从来没有任何连接服务过它
/// （`SESSION_NEW` 之后客户端还没附着），所以它必须自己有一条读线程，否则
/// 解释器的输出没人读——终端缓冲一满，解释器就把自己堵死在 `write` 上。
#[cfg(unix)]
fn start_interpreter_on_new_pty(
    ctx: &Arc<SessionCtx>,
    session: &Arc<LiveSession>,
    shell: &crate::config::ShellProgram,
    cols: u16,
    rows: u16,
    ids: &Arc<AtomicU32>,
    out: &SessionOut,
) -> Result<(), String> {
    use std::io::Read as _;

    let term = crate::posix::pty::Pty::open(cols, rows)
        .map_err(|e| format!("cannot allocate a pty: {e}"))?;
    let child = spawn_on_pty(ctx, &term, cols, rows, shell)?;
    let pid = child.id();
    // 非阻塞读：读线程要能看见「子进程走了」和「会话结束了」。
    if let Err(e) = term.set_nonblocking(true) {
        crate::logf!(ctx.rt.log, Level::Warn, "pty set_nonblocking failed: {e}");
    }
    // 主端与主进程都归会话：断开只脱附时它们不能被 drop。
    session.park_pty(term.clone());
    session.park_child(child);
    crate::logf!(
        ctx.rt.log,
        Level::Info,
        "session {}: interpreter started (pid={pid}, {}, {}x{})",
        session.id,
        shell.describe(),
        cols,
        rows
    );

    // ★ 读线程：读会话自己的主端，输出记进会话（ring + 日志 + 有人附着才转发）。
    let session_for_reader = session.clone();
    let log = ctx.rt.log.clone();
    let ids = ids.clone();
    let out = out.clone();
    let mut file = match term.dup_master() {
        Ok(f) => f,
        Err(e) => return Err(format!("pty dup failed: {e}")),
    };
    thread::spawn(move || {
        let mut buf = vec![0u8; 8192];
        loop {
            match file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let data = buf[..n].to_vec();
                    // `.emit(..)` 的返回值只表示「这条连接还能不能用」，
                    // 不表示会话要不要继续；会话不在表里（被结束了）就退出。
                    if !out.emit(ids.load(Ordering::Acquire), PipeKind::Stdout, data) {
                        break;
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(4));
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                // 子进程全部退出后主端读会返回 EIO：那是**正常的结束信号**。
                Err(_) => break,
            }
        }
        crate::logf!(
            log,
            Level::Debug,
            "session {}: pty reader stopped",
            session_for_reader.id
        );
    });

    // 回收线程：唯一的 `wait` 调用者，只收尸、不主动杀。
    spawn_reaper(session.clone(), ctx.rt.log.clone());
    Ok(())
}

/// 把 `[from_seq, ...)` 的历史补发给刚附上来的客户端。
///
/// 三条语义（对应计划里的第 9 条）：
///
/// * **从 `from_seq` 起**：客户端已经显示到哪，就从哪接着给
/// * **落后于 ring 起点就走日志文件**：按偏移读，并**对齐到行首**
/// * **对齐之后起点会变**：第一条 `SESSION_REPLAY` 是不带数据的**定位标记**，
///   把「实际从哪开始」如实报回去——客户端据此知道中间到底丢没丢
///
/// 单次最多补 `MAX_REPLAY_BYTES`：蓝牙上把 200 MB 一口气塞完只会让客户端
/// 看上去像卡死。补不完客户端可以再 `SESSION_ATTACH` 一次接着要。
///
/// `sink` 是这条连接的附身通道：回放每送一段都要把 `sent_seq` 往前推，
/// 这样紧接着的实时转发不会把同一段字节再送一遍（终端上表现为同一行出现两遍）。
fn replay_session(
    session: &Arc<LiveSession>,
    sink: &Arc<SessionAttachSink>,
    id: u32,
    from_seq: u64,
) -> u64 {
    let mut seq = from_seq;
    let sender = &sink.sender;
    // 定位标记：data 为空，客户端据此校准自己的位置。
    let _ = sender.send_message(
        id,
        Message::SessionReplay {
            id: session.id.clone(),
            seq_start: seq,
            data: Vec::new(),
        },
    );
    let per_frame = (sender.max_frame() as usize).saturating_sub(256).max(1024);
    let mut sent = 0u64;
    while sent < MAX_REPLAY_BYTES {
        let want = per_frame
            .min(REPLAY_CHUNK)
            .min((MAX_REPLAY_BYTES - sent) as usize);
        let (start, data) = session.read_from(seq, want);
        if data.is_empty() {
            break;
        }
        if start != seq {
            // 对齐把起点往前挪了（行首对齐 / ring 起点）：**如实报**新的起点。
            seq = start;
            let _ = sender.send_message(
                id,
                Message::SessionReplay {
                    id: session.id.clone(),
                    seq_start: seq,
                    data: Vec::new(),
                },
            );
        }
        let len = data.len() as u64;
        if sender
            .send_message(
                id,
                Message::SessionReplay {
                    id: session.id.clone(),
                    seq_start: seq,
                    data,
                },
            )
            .is_err()
        {
            // 这条通道坏了：**只停止回放**，会话照跑（读线程下次转发时
            // 会发现写不进去，自己脱附）。
            break;
        }
        seq += len;
        sent += len;
        // 记账：这段已经在这条连接上送过了。
        sink.sent_seq.store(seq, Ordering::Release);
    }
    sent
}

/// Forward a pipe to the client until it closes.
fn spawn_pump<R: Read + Send + 'static>(
    mut pipe: R,
    ids: Arc<AtomicU32>,
    kind: PipeKind,
    out: SessionOut,
    chunk: usize,
    encoding: Encoding,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut decoder = StreamDecoder::new(encoding);
        let mut buf = vec![0u8; chunk.max(1)];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let data = decoder.push(&buf[..n]);
                    if data.is_empty() {
                        continue;
                    }
                    if !out.emit(ids.load(Ordering::Acquire), kind, data) {
                        return;
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    crate::logf!(out.logger(), Level::Debug, "pipe read ended: {e}");
                    break;
                }
            }
        }
        // Flush any character the decoder was still holding together.
        let tail = decoder.flush();
        if !tail.is_empty() {
            let _ = out.emit(ids.load(Ordering::Acquire), kind, tail);
        }
    })
}

struct ExecRequest {
    cmd: String,
    cwd: Option<String>,
    timeout_ms: u32,
    env: Vec<(String, String)>,
}

/// Start one command and stream its output. Never blocks.
fn start_command(ctx: &Arc<SessionCtx>, id: u32, req: ExecRequest, stats: &mut SessionStats) {
    let cfg = &ctx.rt.cfg;
    let cmd = req.cmd.trim().to_string();

    if cmd.is_empty() {
        ctx.sender.error(id, ErrorCode::BadRequest, "empty command");
        return;
    }
    if cmd.len() > MAX_COMMAND_BYTES {
        ctx.sender.error(
            id,
            ErrorCode::TooLarge,
            format!("command exceeds {MAX_COMMAND_BYTES} bytes"),
        );
        return;
    }
    if req.env.len() > MAX_ENV_VARS {
        ctx.sender.error(
            id,
            ErrorCode::TooLarge,
            format!("at most {MAX_ENV_VARS} environment overrides are accepted"),
        );
        return;
    }
    if let Err(reason) = cfg.policy.check(&cmd) {
        ctx.rt.commands_denied.fetch_add(1, Ordering::Relaxed);
        stats.denied += 1;
        crate::logf!(
            ctx.rt.log,
            Level::Warn,
            "denied peer={} id={id} cmd={cmd:?}",
            ctx.peer
        );
        ctx.sender.error(id, ErrorCode::Denied, reason);
        return;
    }

    let cwd = req
        .cwd
        .as_deref()
        .map(PathBuf::from)
        .map(|p| if p.as_os_str().is_empty() { cfg.cwd.clone() } else { p })
        .unwrap_or_else(|| cfg.cwd.clone());
    let timeout_ms = cfg.effective_timeout_ms(req.timeout_ms);

    // 「输入 su 就提权」：这是一次**合成**的执行——不真的跑进程，只切身份、
    // 回一行说明和一个成功退出码。放在配额检查之前，因为它根本不占进程。
    if let Some(elev) = &cfg.elevation {
        if cmd == elev.command {
            let was = ctx.elevated.swap(true, Ordering::AcqRel);
            let text = if was {
                format!("（已经是 root 了）{}\n", elev.message)
            } else {
                format!("{}\n", elev.message)
            };
            let _ = ctx
                .sender
                .send_message(id, Message::Stdout { data: text.into_bytes() });
            let _ = ctx.sender.send_message(
                id,
                Message::Exit {
                    code: 0,
                    duration_ms: 0,
                    flags: ExitFlags::empty(),
                },
            );
            ctx.rt.commands_run.fetch_add(1, Ordering::Relaxed);
            stats.commands += 1;
            crate::logf!(
                ctx.rt.log,
                Level::Info,
                "elevate peer={} id={id} already={was}",
                ctx.peer
            );
            return;
        }
    }

    // 提权是会话级的：这条连接一旦提过，后面的命令都走提权身份。
    // 已经敲过 `su` 就按 root 走；否则用客户端点名的那个身份。
    let elevated = ctx.elevated.load(Ordering::Acquire);
    let want = if elevated { Elevate::Root } else { ctx.elevate() };
    let Some((shell, kill_via)) = cfg.shell_for(want) else {
        ctx.sender.error(id, ErrorCode::BadRequest, cfg.why_unavailable(want));
        return;
    };

    // Reserve a concurrency slot; every early return below must release it.
    if ctx.running.fetch_add(1, Ordering::AcqRel) >= cfg.max_concurrent {
        ctx.running.fetch_sub(1, Ordering::AcqRel);
        ctx.sender.error(
            id,
            ErrorCode::Busy,
            format!("at most {} command(s) may run at once", cfg.max_concurrent),
        );
        return;
    }

    let mut sp = match exec::spawn_exec(
        shell,
        &cmd,
        &cwd,
        &req.env,
        kill_via,
        timeout_ms,
    ) {
        Ok(sp) => sp,
        Err(e) => {
            ctx.running.fetch_sub(1, Ordering::AcqRel);
            crate::logf!(
                ctx.rt.log,
                Level::Warn,
                "spawn failed peer={} id={id} cmd={cmd:?}: {e}",
                ctx.peer
            );
            ctx.sender.error(
                id,
                ErrorCode::Internal,
                format!("failed to start {}: {e}", cfg.shell.program()),
            );
            return;
        }
    };

    let pid = sp.pid;
    if let Some(e) = sp.tree_error.take() {
        crate::logf!(
            ctx.rt.log,
            Level::Debug,
            "pid {pid}: process tree control unavailable ({e}); cancel will only kill the top process"
        );
    }
    let slot = Arc::new(CommandSlot::new(
        pid,
        sp.stdin.take(),
        sp.tree.take(),
    ));
    ctx.active
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, slot.clone());
    ctx.rt.commands_run.fetch_add(1, Ordering::Relaxed);
    stats.commands += 1;
    crate::logf!(
        ctx.rt.log,
        Level::Info,
        "exec peer={} id={id} pid={pid} via={} timeout={} cwd={} cmd={cmd:?}",
        ctx.peer,
        shell.describe(),
        match timeout_ms {
            Some(ms) => format!("{ms}ms"),
            None => "none".to_string(),
        },
        cwd.display()
    );

    let ids = Arc::new(AtomicU32::new(id));
    // exec 模式**永远不是保活会话**：每条命令的输出来自一根一次性管道，
    // 没有一个能被重新附身的会话对象。这里固定走 `Plain`。
    let stdout_out = SessionOut::Plain(ctx.sender.clone());
    let stderr_out = stdout_out.clone();
    let out = sp.stdout.take().map(|p| {
        spawn_pump(
            p,
            ids.clone(),
            PipeKind::Stdout,
            stdout_out,
            cfg.output_chunk,
            cfg.encoding,
        )
    });
    let err = sp.stderr.take().map(|p| {
        spawn_pump(
            p,
            ids.clone(),
            PipeKind::Stderr,
            stderr_out,
            cfg.output_chunk,
            cfg.encoding,
        )
    });

    // No watchdog at all when the command is not supposed to time out.
    if let Some(timeout_ms) = timeout_ms {
        let watchdog_slot = slot.clone();
        let log = ctx.rt.log.clone();
        thread::spawn(move || {
            let guard = watchdog_slot
                .finished
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if *guard {
                return;
            }
            let (guard, wait) = watchdog_slot
                .cv
                .wait_timeout(guard, Duration::from_millis(timeout_ms as u64))
                .unwrap_or_else(|e| e.into_inner());
            let expired = wait.timed_out() && !*guard;
            drop(guard);
            if expired && watchdog_slot.request_kill(STATE_TIMED_OUT) {
                crate::logf!(
                    log,
                    Level::Warn,
                    "pid {} exceeded its {timeout_ms} ms timeout, killing process tree",
                    watchdog_slot.pid
                );
                watchdog_slot.terminate();
                // 杀不动也要保证到点上桌，别让客户端白等。
                if !watchdog_slot.is_finished() {
                    thread::sleep(KILL_GRACE);
                }
                if !watchdog_slot.is_finished() {
                    crate::logf!(
                        log,
                        Level::Warn,
                        "pid {} survived the kill; reporting the timeout anyway",
                        watchdog_slot.pid
                    );
                    watchdog_slot.forced.store(true, Ordering::SeqCst);
                    watchdog_slot.mark_finished();
                }
            }
        });
    }

    let ctx2 = ctx.clone();
    let mut child = sp.child;
    thread::spawn(move || {
        // `child.wait()` 单独占一个线程：被终止过的命令可能根本杀不动
        // （安卓上 su 提权后的子进程就是这样，见 posix 模块），
        // 不能让它的收尾把超时上报也一起拖住。
        let status_slot: Arc<Mutex<Option<std::io::Result<std::process::ExitStatus>>>> =
            Arc::new(Mutex::new(None));
        // 结束那一刻的「上一个状态」，决定 KILLED / TIMED_OUT 两个标记。
        // 必须由 swap 的返回值记下来：swap 会把状态覆盖成 FINISHED。
        let previous_slot: Arc<Mutex<Option<u8>>> = Arc::new(Mutex::new(None));
        let waiter = {
            let slot = slot.clone();
            let store = status_slot.clone();
            let prev_store = previous_slot.clone();
            thread::spawn(move || {
                let status = child.wait();
                let previous = slot.state.swap(STATE_FINISHED, Ordering::AcqRel);
                *store.lock().unwrap_or_else(|e| e.into_inner()) = Some(status);
                *prev_store.lock().unwrap_or_else(|e| e.into_inner()) = Some(previous);
                // 真正的结束才置 finished，watchdog 和下面的等待都靠它。
                slot.mark_finished();
            })
        };

        // 等子进程结束。看门狗/取消那边负责「到点强制标记结束」，
        // 所以这里睡着等就行，不需要自己算时限。
        let gave_up;
        {
            let mut guard = slot.finished.lock().unwrap_or_else(|e| e.into_inner());
            while !*guard {
                let (g, _) = slot
                    .cv
                    .wait_timeout(guard, Duration::from_secs(3600))
                    .unwrap_or_else(|e| e.into_inner());
                guard = g;
            }
            drop(guard);
            gave_up = slot.forced.load(Ordering::SeqCst);
        }

        let status = status_slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();

        // 正常结束用 swap 记下的那个状态；赖着不走的话当前状态就是
        // TIMED_OUT / KILLED，直接拿来用。这个值同时决定 KILLED/TIMED_OUT 标记，
        // 以及要不要再等管道。
        let previous = previous_slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .unwrap_or_else(|| slot.state.load(Ordering::Acquire));

        if !gave_up {
            // Drain the pipes before reporting the exit so the client can never
            // see EXIT before the last STDOUT chunk.
            //
            // 但如果这条命令是**被终止**的，就别等管道了：安卓上 root 子进程杀不动，
            // 它 fork 出来的孙子还攥着管道写端，等下去就是把超时上报一起拖没。
            // 代价是终止后可能丢掉结尾那几行输出——比让客户端白等划算。
            let killed = previous == STATE_KILLED || previous == STATE_TIMED_OUT;
            if !killed {
                if let Some(handle) = out {
                    let _ = handle.join();
                }
                if let Some(handle) = err {
                    let _ = handle.join();
                }
            }
        } else {
            // 进程赖着不走：不再等它，也不再等管道（那两个读取线程会一直
            // 挂到进程真正退出为止，属于已知代价，不会阻塞本次上报）。
            crate::logf!(
                ctx2.rt.log,
                Level::Warn,
                "pid {} survived the kill; reporting the exit anyway",
                slot.pid
            );
        }

        // 正常结束用 swap 记下的那个状态；赖着不走的话当前状态就是
        // TIMED_OUT / KILLED，直接拿来用。
        let code = match &status {
            Some(Ok(s)) => crate::exec::exit_code(s),
            // 杀不动、超时上报：按 shell 惯例给 128+SIGKILL，别报成 0。
            _ => 137,
        };
        let mut flags = ExitFlags::empty();
        if previous == STATE_KILLED {
            flags = flags.with(ExitFlags::KILLED);
        }
        if previous == STATE_TIMED_OUT {
            flags = flags.with(ExitFlags::TIMED_OUT);
        }
        let duration_ms = slot.started.elapsed().as_millis() as u64;
        crate::logf!(
            ctx2.rt.log,
            Level::Info,
            "exit id={id} pid={} code={code} flags={flags} in {duration_ms} ms",
            slot.pid
        );
        let _ = ctx2.sender.send_message(
            id,
            Message::Exit {
                code,
                duration_ms,
                flags,
            },
        );
        ctx2.forget(id);
        ctx2.running.fetch_sub(1, Ordering::AcqRel);
        // waiter 可能在 gave_up 之后才结束；不 join 它，让它自己收尾。
        drop(waiter);
    });
}

fn handle_stdin(ctx: &Arc<SessionCtx>, id: u32, data: Vec<u8>) {
    if data.len() > MAX_STDIN_CHUNK {
        ctx.sender.error(
            id,
            ErrorCode::TooLarge,
            format!("stdin chunk exceeds {MAX_STDIN_CHUNK} bytes"),
        );
        return;
    }
    let Some(slot) = ctx.lookup(id) else {
        ctx.sender
            .error(id, ErrorCode::NotFound, "no running command with that id");
        return;
    };
    let mut guard = slot.stdin.lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_mut() {
        Some(stdin) => {
            if let Err(e) = stdin.write_all(&data) {
                crate::logf!(
                    ctx.rt.log,
                    Level::Debug,
                    "id={id}: writing to stdin failed: {e}"
                );
                // A broken pipe just means the command stopped reading.
                *guard = None;
            }
        }
        None => {
            ctx.sender
                .error(id, ErrorCode::BadRequest, "stdin has already been closed");
        }
    }
}

fn handle_stdin_eof(ctx: &Arc<SessionCtx>, id: u32) {
    let Some(slot) = ctx.lookup(id) else {
        ctx.sender
            .error(id, ErrorCode::NotFound, "no running command with that id");
        return;
    };
    // Dropping the handle closes the pipe, which the child sees as EOF.
    let taken = slot
        .stdin
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    drop(taken);
}

fn handle_cancel(ctx: &Arc<SessionCtx>, id: u32) {
    let Some(slot) = ctx.lookup(id) else {
        ctx.sender
            .error(id, ErrorCode::NotFound, "no running command with that id");
        return;
    };
    if slot.kill_and_settle(STATE_KILLED) {
        crate::logf!(
            ctx.rt.log,
            Level::Info,
            "cancel peer={} id={id} pid={}",
            ctx.peer,
            slot.pid
        );
    }
}

fn run_exec_session(
    ctx: &Arc<SessionCtx>,
    reader: &mut (dyn Read + Send),
    stats: &mut SessionStats,
) {
    let max_frame = ctx.rt.cfg.max_frame;
    // 带上提权通道：受限目录（/Android/data 之类）普通应用读不了，
    // 有 root / Shizuku 时自动改用提权身份重试一次。
    let mut file = crate::file::FileSession::new()
        .with_elevator(crate::file::Elevator::best(&ctx.rt.cfg));
    loop {
        let env = match read_message(reader, max_frame) {
            Ok(Some(env)) => env,
            Ok(None) => break,
            Err(e) => {
                if let CodecError::FrameTooLarge { len, max } = &e {
                    // The oversized body was never consumed, so the stream is
                    // desynchronised: report and drop the connection.
                    ctx.sender.error(
                        0,
                        ErrorCode::TooLarge,
                        format!("frame of {len} bytes exceeds the {max} byte limit"),
                    );
                }
                if !e.is_eof() {
                    crate::logf!(ctx.rt.log, Level::Warn, "peer={} read error: {e}", ctx.peer);
                }
                break;
            }
        };

        // 文件传输走独立通道：这类消息完全由 FileSession 处理，
        // 不参与命令那套逻辑（exec / shell / PTY 三种会话都一样）。
        if crate::file::FileSession::is_file_message(&env.message) {
            let id = env.id;
            let dir = ctx.rt.cfg.receive_dir();
            let sender = ctx.sender.clone();
            // ★ **到达就记一行**（INFO 级，2026-10-04 为查"TCP 会话链路文件消息不回"加的）
            // 原来只有一条 Debug 的"处理完了"✗ —— 而执行端日志默认是 INFO ✗
            // 于是"请求到底有没有到执行端"这件事**在日志里看不出来** ✓
            // 现在：到了就有一行 ✓ 没到就一行都没有 ✓ —— 一句话把范围砍一半 ✓
            crate::logf!(
                ctx.rt.log,
                Level::Info,
                "peer={} file message {} arrived ({} byte(s) so far)",
                ctx.peer,
                env.message.kind_name(),
                file.bytes
            );
            file.handle(&dir, env.message, &mut |m| {
                // ★ 发送失败**必须记下来**（2026-10-04 查"TCP 会话链路收不到回复"）
                // 原来是 `let _ = sender.send_message(...)` ✗ —— 写 socket 出错、
                // 帧超限、对端已断，全都**静默消失** ✓ 日志里就只剩"handled"那一行 ✓
                // 看起来像"处理了却没回" ✓ 其实可能是回失败了 ✓
                if let Err(e) = sender.send_message(id, m) {
                    crate::logf!(
                        ctx.rt.log,
                        Level::Warn,
                        "peer={} FILE REPLY WRITE FAILED: {e}",
                        ctx.peer
                    );
                }
            });
            crate::logf!(
                ctx.rt.log,
                Level::Info,
                "peer={} file transfer handled, {} byte(s) so far",
                ctx.peer,
                file.bytes
            );
            continue;
        }

        match env.message {
            Message::Exec {
                cmd,
                cwd,
                timeout_ms,
                env: extra,
            } => start_command(
                ctx,
                env.id,
                ExecRequest {
                    cmd,
                    cwd,
                    timeout_ms,
                    env: extra,
                },
                stats,
            ),
            Message::Stdin { data } => handle_stdin(ctx, env.id, data),
            Message::StdinEof => handle_stdin_eof(ctx, env.id),
            Message::Cancel => handle_cancel(ctx, env.id),
            Message::SetElevate { elevate } => {
                // exec 模式每条命令都是新进程，**改完就生效，不用重启**，
                // 所以校验通过就可以直接提交。
                if let Some(shell) = check_set_elevate(ctx, env.id, elevate) {
                    commit_set_elevate(ctx, elevate, &shell);
                    let _ = ctx
                        .sender
                        .send_message(env.id, Message::ElevateOk { elevate, shell });
                }
            }
            Message::Ping => {
                let _ = ctx.sender.send_message(env.id, Message::Pong { echo: Vec::new() });
            }
            Message::Bye { reason } => {
                crate::logf!(
                    ctx.rt.log,
                    Level::Info,
                    "peer={} said goodbye: {reason}",
                    ctx.peer
                );
                break;
            }
            Message::Hello { .. } => {
                ctx.sender
                    .error(env.id, ErrorCode::BadRequest, "this session is already authenticated");
            }
            // 终端尺寸。没有 PTY 的会话（exec 模式、以及没开 PTY 的管道式 shell）
            // 里这个信息无处可用。
            //
            // **必须静默忽略，不能报错**：客户端在每次窗口尺寸变化时都会发它
            // （键盘弹出/收起就会触发），报错的话用户每点一下终端，
            // 屏幕上就刷一行「unexpected RESIZE message」。
            Message::Resize { .. } => {}
            other => {
                ctx.sender.error(
                    env.id,
                    ErrorCode::BadRequest,
                    format!("unexpected {} message", other.kind_name()),
                );
            }
        }
    }

    // The client is gone or said goodbye: never leave orphan processes behind.
    for slot in ctx.active_snapshot() {
        if slot.request_kill(STATE_KILLED) {
            crate::logf!(
                ctx.rt.log,
                Level::Debug,
                "session ending, killing leftover pid {}",
                slot.pid
            );
            slot.terminate();
            if !slot.is_finished() {
                slot.forced.store(true, Ordering::SeqCst);
                slot.mark_finished();
            }
        }
    }
}

/// 处理客户端的 `SET_ELEVATE`。
///
/// 校验「服务端有没有这个能力」，成功就改会话身份，并回一条 [`Message::ElevateOk`]
/// 告诉对方现在真正在用的是哪个解释器。
///
/// **不负责重启解释器**——常驻解释器是各会话循环自己的局部变量，只有它们知道
/// 怎么重启。exec 模式根本不需要重启（每条命令都是新进程）。
///
/// 返回 `Some(解释器描述)` 表示身份已经改好；`None` 表示失败（错误已经发走了）。
/// 处理客户端的 `SET_ELEVATE` 的**第一步：只校验，不改任何状态**。
///
/// 返回 `Some(解释器描述)` 表示这个身份服务端有；`None` 表示没有
/// （错误已经发给客户端了）。
///
/// **为什么校验和提交要分开**：常驻解释器的身份写在进程上，换身份要重启进程，
/// 而重启**可能失败**。如果先提交再重启，一旦新解释器起不来，会话就会对外
/// 声称自己是 root、实际跑的还是应用自己——正是这个项目一直在避免的静默降级。
/// 所以顺序必须是：校验 → 重启 → 成功了再提交。
///
/// 调用方在成功后要调 [`commit_set_elevate`]。
fn check_set_elevate(ctx: &Arc<SessionCtx>, id: u32, elevate: Elevate) -> Option<String> {
    let cfg = &ctx.rt.cfg;
    let Some((shell, _kill_via)) = cfg.shell_for(elevate) else {
        ctx.sender
            .error(id, ErrorCode::BadRequest, cfg.why_unavailable(elevate));
        return None;
    };
    Some(shell.describe())
}

/// 处理 `SET_ELEVATE` 的**第二步：提交**。重启成功（或根本不用重启）之后调用。
fn commit_set_elevate(ctx: &Arc<SessionCtx>, elevate: Elevate, describe: &str) -> bool {
    let changed = ctx.set_elevate(elevate);
    // 显式提权过一次之后，`elevated` 那个「敲过 su」的标记就不该再压着它了：
    // 用户刚刚亲手指定了身份，以这个为准。
    ctx.elevated.store(false, Ordering::Release);
    crate::logf!(
        ctx.rt.log,
        Level::Info,
        "peer={} identity switched to {} ({}){}",
        ctx.peer,
        elevate.name(),
        describe,
        if changed { "" } else { ", unchanged" }
    );
    changed
}

/// 管道版常驻解释器：进程 + 输出泵 + 一份用来收尾的 slot。
struct PipeShell {
    stdin: Arc<Mutex<Option<std::process::ChildStdin>>>,
    child: std::process::Child,
    slot: Arc<CommandSlot>,
    pid: u32,
}

/// 起一个管道版常驻解释器，并把它的 stdout / stderr 接上客户端。
///
/// 切换身份时用它重建：身份写在进程上，改不了，只能换一个进程。
/// 和 PTY 版一样**先起新的、成功了再杀旧的**——反过来的话新解释器起不来，
/// 这个会话就没解释器可用了。
fn spawn_pipe_shell(
    ctx: &Arc<SessionCtx>,
    current_id: &Arc<AtomicU32>,
    shell: &crate::config::ShellProgram,
    kill_via: Option<&[String]>,
    out: &SessionOut,
) -> Result<PipeShell, String> {
    let cfg = &ctx.rt.cfg;
    let mut sp = exec::spawn_shell(shell, &cfg.cwd, &[], kill_via)
        .map_err(|e| format!("failed to start {}: {e}", shell.program()))?;
    let pid = sp.pid;
    if let Some(e) = sp.tree_error.take() {
        crate::logf!(ctx.rt.log, Level::Debug, "shell pid {pid}: {e}");
    }
    let slot = Arc::new(CommandSlot::new(pid, None, sp.tree.take()));
    if let Some(p) = sp.stdout.take() {
        spawn_pump(
            p,
            current_id.clone(),
            PipeKind::Stdout,
            out.clone(),
            cfg.output_chunk,
            cfg.encoding,
        );
    }
    if let Some(p) = sp.stderr.take() {
        spawn_pump(
            p,
            current_id.clone(),
            PipeKind::Stderr,
            out.clone(),
            cfg.output_chunk,
            cfg.encoding,
        );
    }
    Ok(PipeShell {
        stdin: Arc::new(Mutex::new(sp.stdin.take())),
        child: sp.child,
        slot,
        pid,
    })
}

fn run_shell_session(
    ctx: &Arc<SessionCtx>,
    reader: &mut (dyn Read + Send),
    stats: &mut SessionStats,
) {
    let cfg = &ctx.rt.cfg;

    // **用客户端点名的身份**，不是配置里的基础解释器。
    // 以前这里写的是 `cfg.shell`，于是 shell 模式下选了 root / Shizuku
    // 也只会跑成应用自己——界面说一套、进程做一套。
    let elevated = ctx.elevated.load(Ordering::Acquire);
    let want = if elevated { Elevate::Root } else { ctx.elevate() };
    let Some((shell, kill_via)) = cfg.shell_for(want) else {
        ctx.sender
            .error(0, ErrorCode::BadRequest, cfg.why_unavailable(want));
        return;
    };

    let current_id = Arc::new(AtomicU32::new(0));

    // 保活会话（v2）先注册：**输出从第一个字节起就要被记下来**（ring + 日志），
    // 不然「断线期间那一段」正好是空的——那正是客户端最想看的一段。
    //
    // 特权会话在 `no_keepalive_privileged` 打开时会是 `None`：那就退回 v1 的
    // 老行为（断开即结束），**不能**出现「以为在保活、其实没入表」的中间态。
    let live = if ctx.keep_alive {
        start_live_session(ctx, want, cfg.pty_cols, cfg.pty_rows)
    } else {
        None
    };
    let out = match &live {
        Some(rt) => SessionOut::Session(rt.clone()),
        None => SessionOut::Plain(ctx.sender.clone()),
    };

    let mut sh = match spawn_pipe_shell(ctx, &current_id, shell, kill_via, &out) {
        Ok(sh) => sh,
        Err(e) => {
            ctx.sender.error(0, ErrorCode::Internal, e);
            return;
        }
    };
    let pid = sh.pid;

    // 进程交给会话托管：断开之后它还得活着，而且**必须有人回收**（不然是僵尸）。
    if let Some(rt) = &live {
        // 管道式会话的「体面退出」= 关掉 stdin，让解释器自己收尾。
        rt.session.graceful_kill.store(false, Ordering::Release);
    }

    if let Some(preamble) = shell.shell_preamble() {
        write_to_shell(&sh.stdin, preamble.as_bytes());
    }
    crate::logf!(
        ctx.rt.log,
        Level::Info,
        "shell session peer={} pid={pid} shell={} keep_alive={}",
        ctx.peer,
        shell.describe(),
        ctx.keep_alive
    );

    // 带上提权通道：受限目录（/Android/data 之类）普通应用读不了，
    // 有 root / Shizuku 时自动改用提权身份重试一次。
    let mut file = crate::file::FileSession::new()
        .with_elevator(crate::file::Elevator::best(cfg));
    let mut last_id = 0u32;
    loop {
        let env = match read_message(reader, cfg.max_frame) {
            Ok(Some(env)) => env,
            Ok(None) => break,
            Err(e) => {
                if !e.is_eof() {
                    crate::logf!(ctx.rt.log, Level::Warn, "peer={} read error: {e}", ctx.peer);
                }
                break;
            }
        };

        // 文件传输走独立通道：这类消息完全由 FileSession 处理，
        // 不参与命令那套逻辑（exec / shell / PTY 三种会话都一样）。
        if crate::file::FileSession::is_file_message(&env.message) {
            let id = env.id;
            let dir = ctx.rt.cfg.receive_dir();
            let sender = ctx.sender.clone();
            // ★ **到达就记一行**（INFO 级，2026-10-04 为查"TCP 会话链路文件消息不回"加的）
            // 原来只有一条 Debug 的"处理完了"✗ —— 而执行端日志默认是 INFO ✗
            // 于是"请求到底有没有到执行端"这件事**在日志里看不出来** ✓
            // 现在：到了就有一行 ✓ 没到就一行都没有 ✓ —— 一句话把范围砍一半 ✓
            crate::logf!(
                ctx.rt.log,
                Level::Info,
                "peer={} file message {} arrived ({} byte(s) so far)",
                ctx.peer,
                env.message.kind_name(),
                file.bytes
            );
            file.handle(&dir, env.message, &mut |m| {
                // ★ 发送失败**必须记下来**（2026-10-04 查"TCP 会话链路收不到回复"）
                // 原来是 `let _ = sender.send_message(...)` ✗ —— 写 socket 出错、
                // 帧超限、对端已断，全都**静默消失** ✓ 日志里就只剩"handled"那一行 ✓
                // 看起来像"处理了却没回" ✓ 其实可能是回失败了 ✓
                if let Err(e) = sender.send_message(id, m) {
                    crate::logf!(
                        ctx.rt.log,
                        Level::Warn,
                        "peer={} FILE REPLY WRITE FAILED: {e}",
                        ctx.peer
                    );
                }
            });
            crate::logf!(
                ctx.rt.log,
                Level::Info,
                "peer={} file transfer handled, {} byte(s) so far",
                ctx.peer,
                file.bytes
            );
            continue;
        }

        // 会话保活：`SESSION_*` 由注册表统一处理，和命令那套完全分开
        // （先例：FileSession 旁路处理文件消息）。
        if is_session_message(&env.message) {
            handle_session_message(ctx, env.id, env.message, None);
            continue;
        }

        match env.message {
            Message::Exec { cmd, timeout_ms, .. } => {
                let cmd = cmd.trim().to_string();
                if cmd.is_empty() {
                    continue;
                }
                if timeout_ms != 0 {
                    // A persistent interpreter has no per-command completion, so
                    // there is nothing to time out. Say so instead of ignoring it
                    // silently.
                    let asked = if timeout_ms == bshell_proto::TIMEOUT_NONE {
                        "no timeout".to_string()
                    } else {
                        format!("a {timeout_ms} ms timeout")
                    };
                    crate::logf!(
                        ctx.rt.log,
                        Level::Debug,
                        "peer={} id={} asked for {asked}; shell mode has no per-command timeout",
                        ctx.peer,
                        env.id
                    );
                }
                if let Err(reason) = cfg.policy.check(&cmd) {
                    ctx.rt.commands_denied.fetch_add(1, Ordering::Relaxed);
                    stats.denied += 1;
                    ctx.sender.error(env.id, ErrorCode::Denied, reason);
                    continue;
                }
                current_id.store(env.id, Ordering::Release);
                last_id = env.id;
                ctx.rt.commands_run.fetch_add(1, Ordering::Relaxed);
                stats.commands += 1;
                crate::logf!(
                    ctx.rt.log,
                    Level::Info,
                    "shell peer={} id={} cmd={cmd:?}",
                    ctx.peer,
                    env.id
                );
                let mut line = cmd.into_bytes();
                line.extend_from_slice(b"\r\n");
                // 附身到别处时，命令要进**那条**会话的解释器（见
                // `write_input_to_attached_session`）。
                if !write_input_to_attached_session(ctx, &live, &line) {
                    write_to_shell(&sh.stdin, &line);
                }
            }
            Message::Stdin { data } => {
                current_id.store(env.id, Ordering::Release);
                last_id = env.id;
                if !write_input_to_attached_session(ctx, &live, &data) {
                    write_to_shell(&sh.stdin, &data);
                }
            }
            Message::StdinEof => {
                *sh.stdin.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
            Message::Cancel => {
                sh.slot.kill_and_settle(STATE_KILLED);
                break;
            }
            Message::SetElevate { elevate } => {
                // 管道版也一样：身份写在进程上，换它就得换进程。
                // **先起新的、成功了再杀旧的**——反过来新解释器起不来，
                // 这个会话就没解释器可用了。
                if let Some(describe) = check_set_elevate(ctx, env.id, elevate) {
                    // 同 PTY：身份没变就别重启解释器（下拉框"打开看一眼"也会
                    // 触发一次回调，白重启一次就把用户的 shell 状态清空了）。
                    if ctx.elevate() == elevate {
                        let _ = ctx.sender.send_message(
                            env.id,
                            Message::ElevateOk {
                                elevate,
                                shell: describe,
                            },
                        );
                        continue;
                    }
                    let Some((next, next_kill)) = cfg.shell_for(elevate) else {
                        unreachable!("check_set_elevate 已经校验过了");
                    };
                    match spawn_pipe_shell(ctx, &current_id, next, next_kill, &out) {
                        Ok(new) => {
                            let _ = sh.child.kill();
                            let _ = sh.child.wait();
                            sh = new;
                            // **重启成功了才提交身份**：失败还提交的话，
                            // 会话会声称自己是新身份、实际跑着旧的。
                            commit_set_elevate(ctx, elevate, &describe);
                            let _ = ctx.sender.send_message(
                                env.id,
                                Message::ElevateOk {
                                    elevate,
                                    shell: describe,
                                },
                            );
                        }
                        Err(e) => {
                            // 新的没起来，旧的继续用——会话还能干活。
                            let _ = ctx.sender.error(env.id, ErrorCode::Internal, e);
                        }
                    }
                }
            }
            Message::Ping => {
                let _ = ctx.sender.send_message(env.id, Message::Pong { echo: Vec::new() });
            }
            Message::Bye { reason } => {
                crate::logf!(
                    ctx.rt.log,
                    Level::Info,
                    "peer={} said goodbye: {reason}",
                    ctx.peer
                );
                break;
            }
            Message::Hello { .. } => {
                ctx.sender
                    .error(env.id, ErrorCode::BadRequest, "this session is already authenticated");
            }
            // 终端尺寸。没有 PTY 的会话（exec 模式、以及没开 PTY 的管道式 shell）
            // 里这个信息无处可用。
            //
            // **必须静默忽略，不能报错**：客户端在每次窗口尺寸变化时都会发它
            // （键盘弹出/收起就会触发），报错的话用户每点一下终端，
            // 屏幕上就刷一行「unexpected RESIZE message」。
            Message::Resize { .. } => {}
            other => {
                ctx.sender.error(
                    env.id,
                    ErrorCode::BadRequest,
                    format!("unexpected {} message", other.kind_name()),
                );
            }
        }
    }

    // -----------------------------------------------------------------------
    // 收尾：v2 保活会话**断开只脱附**，绝不走下面那套「关 stdin + kill」
    // -----------------------------------------------------------------------
    if let Some(rt) = &live {
        // 整台进程托管给会话：断开之后它还得活着，而且必须有人回收。
        // 这里把 `PipeShell` 拆开——`child` 和 `stdin` 搬进会话，
        // `slot` / `pid` 只用于日志。
        let PipeShell {
            stdin,
            child,
            slot,
            pid,
        } = sh;
        if let Some(h) = stdin.lock().unwrap_or_else(|e| e.into_inner()).take() {
            rt.session.park_stdin(h);
        }
        rt.session.park_child(child);
        // ⚠️ **进程树控制权必须一起托管**：它是「最后一个句柄关闭时杀整棵树」
        // 的作业对象（Windows）。留在这里跟着 `slot` 一起 drop 的话，
        // 会话会**当场**被杀——日志上还会显示成「进程自己退出了，code=0」，
        // 特别难查。
        let tree = slot
            .tree
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(tree) = tree {
            rt.session.park_tree(tree);
        } else {
            crate::logf!(
                ctx.rt.log,
                Level::Debug,
                "session {} has no process tree control; cancel will only kill the top process",
                rt.id
            );
        }
        // **只脱附**：这条连接没了，会话继续。
        rt.session.detach_sink(&rt.sink);
        crate::logf!(
            ctx.rt.log,
            Level::Info,
            "shell session peer={} detached (keep-alive): session {} pid={pid} still running, \
             {} byte(s) recorded",
            ctx.peer,
            rt.id,
            rt.session.total_seq()
        );
        // 回收线程：**唯一的 `wait` 调用者**。进程自然退出也好、被
        // `SESSION_KILL` 杀掉也好，都不会留僵尸。
        //
        // **它不会主动杀还活着的解释器**：只有 `SESSION_KILL`
        // （`request_end`）才会给回收线程「动粗」的许可（`force_kill`）。
        // 断开这条路上那个标志恒为 false ⇒ 解释器必须继续活着。
        spawn_reaper(rt.session.clone(), ctx.rt.log.clone());
        return;
    }

    // Close sh.stdin so the shell can exit, then force it if it lingers.
    *sh.stdin.lock().unwrap_or_else(|e| e.into_inner()) = None;
    let mut status = None;
    let deadline = Instant::now() + Duration::from_millis(2000);
    while Instant::now() < deadline {
        match sh.child.try_wait() {
            Ok(Some(s)) => {
                status = Some(s);
                break;
            }
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(_) => break,
        }
    }
    if status.is_none() {
        sh.slot.request_kill(STATE_KILLED);
        sh.slot.terminate();
        // 杀不动就别死等：安卓上 root 子进程可能根本收不掉，
        // 但会话该结束还是要结束（见 KILL_GRACE）。
        let deadline = Instant::now() + KILL_GRACE;
        loop {
            match sh.child.try_wait() {
                Ok(Some(s)) => {
                    status = Some(s);
                    break;
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                Err(_) => break,
            }
        }
    }
    // 输出泵由 spawn_pipe_shell 起，句柄没留着——它们靠管道关闭自行结束。
    let code = status
        .as_ref()
        .map(crate::exec::exit_code)
        .unwrap_or(-1);
    let _ = ctx.sender.send_message(
        last_id,
        Message::Exit {
            code,
            duration_ms: sh.slot.started.elapsed().as_millis() as u64,
            flags: ExitFlags::empty(),
        },
    );
    crate::logf!(
        ctx.rt.log,
        Level::Info,
        "shell session peer={} ended, code={code}",
        ctx.peer
    );
}

fn write_to_shell(stdin: &Arc<Mutex<Option<std::process::ChildStdin>>>, data: &[u8]) {
    let mut guard = stdin.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(handle) = guard.as_mut() {
        if handle.write_all(data).is_err() || handle.flush().is_err() {
            *guard = None;
        }
    }
}

/// 输入该去哪条会话。
///
/// ## 为什么需要它（2026-10-06 实测的真缺陷）
///
/// 服务端「每条连接自己持有一个解释器」的老结构里，`EXEC` / `STDIN` 都是往
/// **这条连接自己那条会话**的 stdin 写的。重连的客户端**附身到了旧会话**，
/// 但它的敲键照样进了新会话——于是「附身成功、却敲什么都没反应」。
/// 实测日志里那一眼就看得出来：附着到 A 成功之后，断开的却还是这条连接
/// 自己那条 B。
///
/// 正确的语义只有一条：**附身到哪条会话，输入就进哪条会话**，
/// 和输出（转发到被附身会话的 sink）对称。这里的依据就是
/// [`SessionCtx::attached_session`]。
///
/// 返回 `true` 表示**这次写走的是「另一条会话」那条路**，调用方就不要再
/// 写自己那份 stdin 了。
fn write_input_to_attached_session(
    ctx: &Arc<SessionCtx>,
    live: &Option<SessionRuntime>,
    data: &[u8],
) -> bool {
    let Some(rt) = live else { return false };
    let Some(attached) = ctx.attached_session() else {
        // 还没附上任何会话（或者已经被回收）：写自己那份。
        return false;
    };
    if Arc::ptr_eq(&attached, &rt.session) {
        // 附的还是这条连接自己那条会话：走原来那条路。
        return false;
    }
    if attached.stdin_is_empty() {
        // 那条会话没有可写的 stdin（PTY 会话，或者已经结束）：不瞎猜。
        return false;
    }
    attached.write_stdin(data);
    crate::logf!(
        ctx.rt.log,
        Level::Debug,
        "peer={} input routed to the attached session {} ({} byte(s))",
        ctx.peer,
        attached.id,
        data.len()
    );
    true
}

/// 同 [`write_input_to_attached_session`]，走 **PTY 主端**那条路。
///
/// 两条路分开是因为「键盘」不是同一个东西：管道式会话是子进程的 stdin，
/// PTY 会话是主端。但语义完全一样——**附身到哪条会话，按键就进哪条会话**。
#[cfg(unix)]
fn write_input_to_attached_pty(
    ctx: &Arc<SessionCtx>,
    live: &Option<SessionRuntime>,
    data: &[u8],
) -> bool {
    let Some(rt) = live else { return false };
    let Some(attached) = ctx.attached_session() else {
        return false;
    };
    if Arc::ptr_eq(&attached, &rt.session) {
        return false;
    }
    if !attached.write_pty(data) {
        // 那条会话没有主端（管道式，或者已经结束）：不瞎猜。
        return false;
    }
    crate::logf!(
        ctx.rt.log,
        Level::Debug,
        "peer={} input routed to the attached pty session {} ({} byte(s))",
        ctx.peer,
        attached.id,
        data.len()
    );
    true
}

/// 接管一个保活会话的进程回收。
///
/// ## 不变量一：**谁的 child 谁 `wait`**
///
/// **唯一的 `wait` 调用者**：`sh.child` 从这里被 `take_child()` 搬走之后，
/// 别的路径（包括 `SESSION_KILL`）看到的都是 `None`，不会有两个线程 `wait`
/// 同一个 pid。`take_child` 的 `Mutex::take` 决定了「搬走」是原子的：
/// 两个回收线程不可能同时拿到同一个 `Child`。
/// [`LiveSession::request_end`](crate::registry::LiveSession::request_end)
/// 因此**只管发信号，从不 `wait`**。
///
/// 为什么必须有它：会话**活得比连接久**，但没有 `wait` 的子进程会变成僵尸。
/// 安卓上 App 杀不掉 root 子进程，僵尸堆起来会很难看。
///
/// ## 不变量二：**回收线程绝不主动杀一个还活着的解释器**
///
/// ⚠️ **2026-10-06 真机缺陷就出在这里**（执行端 TEST_DEVICE，协议 v2）：
///
/// ```text
/// 17:13:30 detached (keep-alive): session b28d4136... still running, 0 byte(s) recorded
/// 17:13:32 session b28d4136... process pid=10452 exited with code 137
/// ```
///
/// 137 = 128 + SIGKILL。断开之后**正好 2 秒**进程就没了——因为原来的实现数了
/// 2000 ms 就 `child.kill()`：「等了 2 秒它还没走」被当成了「该杀」。
/// 而脱附路径的语义是**断开只脱附，解释器继续活着**，`kill_requested` 那一刻
/// 是 `false`，所以它走的正是那条 2000 ms 的分支，**每次断开必杀**。
/// 更糟的是 `take_child()` 之后 `child` 已经不在会话里了，
/// `SESSION_KILL` 再看到的就是 `None`，进程回不到会话、也救不回来。
///
/// 所以现在的判据是**意图**，不是**时间**：
///
/// * 没人显式要求结束（断开、正常使用）⇒ **只 `wait`，一个信号都不发**。
///   它会一直等下去，等解释器自己走（用户敲 `exit`、它自己崩）。
/// * [`request_end`](crate::registry::LiveSession::request_end) 把
///   [`force_kill`](crate::registry::LiveSession::force_kill) 置位了
///   （= 用户显式 `SESSION_KILL` / 一键清理 / 特权会话清理 / 执行端退出）
///   ⇒ 先给 `KILL_GRACE` 让它自己收尾（那时 `request_end` 已经敲过 `exit`、
///   也已经 `terminate_tree()` 了），**到点还没走才动粗**。
///
/// 换句话说：`child.kill()` 这一下**只有在有人明确说过「结束这条会话」之后**
/// 才可能发生。没有任何一条「时间到了」的路径能走到它。
fn spawn_reaper(session: Arc<LiveSession>, log: Logger) {
    let session_for_log = session.clone();
    let log_for_thread = log.clone();
    let spawned = thread::Builder::new()
        .name("bsh-session-reaper".to_string())
        .spawn(move || {
            let Some(mut child) = session.take_child() else {
                return;
            };
            let pid = child.id();
            // 有人明确要求结束时才谈「动粗」；这个标志**只在** `request_end`
            // 里被置位，所以它是一张「许可」，不是倒计时。
            //
            // ⚠️ **它是启动那一刻的快照，只用作「已经许可了」的初值**。
            // 原来这里是个**闭包变量**，跑起来之后再也不更新 —— 而
            // `request_end` 往往在这之后才被调用（回收线程是**断开时**起的，
            // 用户的 `SESSION_KILL` 是**之后**才来的）。于是：
            //
            // ```text
            // 20:40:12 killed session 740ed6ef... (graceful=false, signalled=false)
            // （之后什么都没有：进程一直活着，日志文件也被它攥着）
            // ```
            //
            // 实测（Windows，2026-10-06）：`--kill` 之后解释器 cmd.exe
            // **8 秒还在**、`exited with code` 一行都没有。安卓那边这条路上
            // PTY 主端一关进程就跟着走了，所以从来没暴露出来。
            // 修法：许可**每一轮重新读**，只有「从来没人要求」时才不动手。
            let mut may_kill = session.force_kill.load(Ordering::Acquire);
            // 许可的有效期从这里开始算：`request_end` 是先置位再动手的，
            // 所以「置位之后杀不动」和「杀完之后才置位」两种情况都覆盖得到。
            let mut kill_deadline = Instant::now() + KILL_GRACE;
            // 只动一次粗：动手之后继续等它退，不要每 20 ms 反复 TerminateProcess。
            let mut killed = false;
            // 还没结束时的轮询间隔：**只是看一眼，不是期限**。
            const POLL: Duration = Duration::from_millis(20);
            let mut code = -1;
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        code = crate::exec::exit_code(&status);
                        break;
                    }
                    Ok(None) => {
                        let requested = session.force_kill.load(Ordering::Acquire);
                        match (requested, may_kill) {
                            // 从「没人要求」变成「有人要求」：宽限期从这一刻算起，
                            // 不要拿线程启动时刻的旧值去算（那可能早就过期了，
                            // 会变成「刚说要结束就立刻 SIGKILL」——用户点结束
                            // 的语义是先礼后兵，不是当场爆头）。
                            (true, false) => {
                                kill_deadline = Instant::now() + KILL_GRACE;
                                // 许可到了：下一轮开始就有资格动粗了。
                                may_kill = true;
                            }
                            // 有人要求结束、宽限期也过了，它还在：现在可以动粗。
                            // 这是**唯一**一处允许主动结束一个还活着的解释器。
                            (true, true) if !killed && Instant::now() >= kill_deadline => {
                                let _ = child.kill();
                                killed = true;
                            }
                            // 其余情况（没人要求结束 / 刚要求、还在给面子）：
                            // **只睡一觉再看一眼**。绝不因为「等久了」就动手。
                            _ => {}
                        }
                        thread::sleep(POLL);
                    }
                    Err(_) => break,
                }
            }
            crate::logf!(
                log_for_thread,
                Level::Info,
                "session {} process pid={pid} exited with code {code}",
                session_for_log.id
            );
            // 主进程走了，主端也该关了：从端收到 SIGHUP 之后，还挂在终端上的
            // 作业会一起退出——这正是「会话结束」应有的样子。
            #[cfg(unix)]
            session_for_log.close_pty();
            // 解释器自己走了（PTY 上敲了 `exit`、或者被显式结束）⇒ 这条会话
            // 的使命结束了，**如实离表**。
            //
            // 为什么必须在这里摘：不摘的话 `SESSION_LIST` 会一直把它报成
            // 「活着的会话」，客户端附上去只能看到一屏历史、敲什么都没反应
            // （进程早没了）——用户看到的正是「会话卡住不走」。
            // 用 `remove_if_same` 而不是按 id 硬摘：见它的说明。
            //
            // 已经有人先摘过（`SESSION_KILL` 那条路）时是**幂等**的，
            // 这里什么都不做。
            if let Some(registry) = session_for_log.owning_registry() {
                if registry.remove_if_same(&session_for_log) {
                    crate::logf!(
                        log_for_thread,
                        Level::Info,
                        "session {} left the table: pid={pid} exited with code {code}",
                        session_for_log.id
                    );
                }
            }
        });
    if let Err(e) = spawned {
        // 起不了线程是极端情况（资源耗尽）。如实记下来——这条会话的进程
        // 会变成僵尸，直到执行端自己退出。
        crate::logf!(log, Level::Warn, "cannot spawn a session reaper: {e}");
    }
}

/// PTY 版 shell 会话：给客户端一个**真正的终端**。
/// 让 PTY 上的解释器**体面地退出**：先敲 `exit`，等一小会儿，不行再动粗。
///
/// 会话结束和**切换执行身份**都走这里。直接 `kill` 的后果是：解释器手底下的
/// 作业（`vim`、`sleep`）被孤儿化，并且 PTY 上会留下半截输出。
#[cfg(unix)]
fn graceful_exit(
    term: &mut crate::posix::pty::Pty,
    child: &mut std::process::Child,
) -> Option<std::process::ExitStatus> {
    let _ = term.write_all_bytes(b"exit\r");
    let mut status = None;
    let deadline = Instant::now() + Duration::from_millis(800);
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(s)) => {
                status = Some(s);
                break;
            }
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(_) => break,
        }
    }
    if status.is_none() {
        let _ = child.kill();
        let deadline = Instant::now() + KILL_GRACE;
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(s)) => {
                    status = Some(s);
                    break;
                }
                Ok(None) => thread::sleep(Duration::from_millis(20)),
                Err(_) => break,
            }
        }
    }
    status
}

/// 在**已有的** PTY 上起一个解释器。
///
/// 切换身份时复用它：reader 线程读的是 master，新进程往同一个终端里写，
/// 照样读得到，不用重建线程、也不用重开终端。
///
/// **必须带上 `shell.env`**：Shizuku 那条路靠 `RISH_APPLICATION_ID` 告诉
/// `rish` 该借谁的权限，漏了它 rish 根本不知道找谁——会话看上去连上了，
/// 一敲命令就报错。
#[cfg(unix)]
fn spawn_on_pty(
    ctx: &Arc<SessionCtx>,
    term: &crate::posix::pty::Pty,
    cols: u16,
    rows: u16,
    shell: &crate::config::ShellProgram,
) -> Result<std::process::Child, String> {
    let argv = shell.shell_argv();
    let mut cmd = std::process::Command::new(shell.program());
    cmd.args(&argv);
    let mut envs = crate::posix::pty::terminal_env(cols, rows);
    // 解释器自带的 env（Shizuku 的 RISH_APPLICATION_ID 就在这里）。
    envs.extend(shell.env.iter().cloned());
    // ★ 让**普通身份**下也能直接敲 `rish` 提到 Shizuku（用户 2026-10-05 要的 ✓）
    //
    // 现状 ✗：`rish` 只在"客户端把身份选成 Shizuku"时才被当成解释器用 ✓，
    // 普通身份下用户敲 `rish` 会说找不到命令 ✗（它躺在执行端的 files/rish/ 里 ✓）
    // 现在：把这台机器上**已知的 rish 目录**加进 PATH ✓ 并把 rish 需要的环境变量
    // （RISH_APPLICATION_ID ✓ 告诉它"借哪个 App 的权限" ✓）一并带上 ✓
    // → 普通身份下敲 `rish` 就能借 Shizuku 开一个 shell ✓（`rish -c '命令'` 也行 ✓）
    if let Some(sp) = &ctx.rt.cfg.shizuku_shell {
        if let Some(rish) = &sp.executable {
            if let Some(dir) = std::path::Path::new(rish).parent() {
                let dir = dir.to_string_lossy().to_string();
                // ★★ 必须**保留**继承来的 PATH（第 121 轮修）★★
                //
                // `terminal_env()` 里**没有** PATH ✗（只有 TERM/COLORTERM/LINES/COLUMNS ✓）
                // —— 所以子进程的 PATH 本来是**从执行端进程继承**的 ✓。
                // 第 120 轮我在这里直接 `unwrap_or_default()` ✗ → 一推就把 PATH
                // **整个换成** "rish 目录 + 一个空串" ✗✗
                // 症状（真机实测）：rish 脚本第 12 行的 `dirname` 找不到 ✗
                //   → `dirname: inaccessible or not found` ✗
                //   → `Cannot find /librishdex.so` ✗ → rish 一起来就退出 ✗
                // 现在三级兜底：先看 envs ✓ 再看本进程继承的 PATH ✓ 最后给安卓默认值 ✓
                let old = envs
                    .iter()
                    .find(|(k, _)| k == "PATH")
                    .map(|(_, v)| v.clone())
                    .or_else(|| std::env::var("PATH").ok())
                    .unwrap_or_else(|| "/system/bin:/system/xbin".to_string());
                envs.retain(|(k, _)| k != "PATH");
                let path = if old.is_empty() {
                    dir
                } else {
                    format!("{dir}:{old}")
                };
                envs.push(("PATH".to_string(), path));
            }
        }
        // rish 需要的环境变量（RISH_APPLICATION_ID：借哪个 App 的权限 ✓）
        for (k, v) in &sp.env {
            if !envs.iter().any(|(ek, _)| ek == k) {
                envs.push((k.clone(), v.clone()));
            }
        }
        // ★★ 光有 PATH 还不够：文件名**必须**叫 `lib*.so` ✗（见 ShizukuShell.kt ✓）
        // 所以那个目录里躺的是 `librish.so` ✓ —— 敲 `rish` 永远找不到 ✗
        // （第 121 轮实测：PATH 里明明有那个目录 ✓，`rish -c whoami` 还是
        //   `/bin/sh: rish: inaccessible or not found` ✗；
        //   换成 `librish.so -c whoami` 就**立刻能用** ✓ = root ✓）
        //
        // 而 `jniLibs/` 里放不了别的名字 ✗、App 数据目录里的文件安卓**不许执行** ✗
        // → 只剩一条路：**给交互 shell 塞一个函数** ✓
        // mksh（安卓的 /system/bin/sh）会 source `$ENV` 指向的文件 ✓✓
        // 于是 `rish -c whoami`、`rish` 都能用 ✓ 名字和 Shizuku 官方文档一致 ✓
        if let Some(rish) = sp.executable.as_ref() {
            if let Some(script) = write_rish_env_script(&ctx.rt.cfg.cwd, rish) {
                envs.retain(|(k, _)| k != "ENV");
                envs.push(("ENV".to_string(), script));
            }
        }
    }
    crate::posix::pty::prepare(&mut cmd, &ctx.rt.cfg.cwd, &envs);
    crate::posix::pty::spawn_on_pty(&mut cmd, term)
        .map_err(|e| format!("failed to start {}: {e}", shell.program()))
}

/// 写一个「给交互 shell source 的启动文件」，里面把 `rish` 定义成函数 ✓。
///
/// 为什么非得是函数 ✗：
///   * `lib/arm64/` 是**只读**的 ✓ —— 建不了名叫 `rish` 的软链 ✗
///   * App 数据目录、`/data/local/tmp` 里的文件安卓 **SELinux 不许执行** ✗
///     （这正是 rish 本体要伪装成 `lib*.so` 打包的原因 ✓）
///   * 只有**读**一个文件是完全合法的 ✓ —— `source` 走的正是读 ✓
///
/// 位置选**会话的工作目录**（公开目录 ✓）：root（su）、shell（Shizuku 走 adb 启动时）、
/// App 自己，三种身份**都读得到** ✓；换成 App 私有目录就只有前两种能读 ✗
///
/// 每次起解释器都重写一遍 ✓：重装 App 之后 `lib/` 那个随机路径会变 ✗ 重写即自愈 ✓
///
/// ## ⚠️ 第一行必须把 `/system/etc/mkshrc` 拉回来 ✗（第 124 轮修，用户截图指出）
///
/// **mksh 拿 `ENV` *代替* 默认的 `/system/etc/mkshrc`** ✗ —— 不是"追加" ✓。
/// 而那个文件里装的正是安卓的标准提示符：
/// ```sh
/// PS1='${| local e=$?; (( e )) && REPLY+="$e|"; return $e }$HOSTNAME:${PWD:-?} $ '
/// ```
/// 也就是 `<主机名>:<当前目录> $` ✓（命令失败时前面还带 `退出码|` ✓）。
/// 我们占了 `ENV` 之后它就**不再被读** ✓ → 提示符退化成光秃秃的 `$` ✗
/// → **当前目录在终端里看不见了** ✗，只剩连接横幅尾巴上那一段 ✓
/// （用户 2026-10-05 截图："这个目录的位置有误，和常见的终端不同"✓）
/// 所以先 `. /system/etc/mkshrc` 把它补回来 ✓，再定义 `rish` ✓ —— 两件事都要 ✓
#[cfg(unix)]
fn write_rish_env_script(dir: &std::path::Path, rish: &str) -> Option<String> {
    // 单引号会破坏下面那层包裹；安卓的 lib 路径里不可能出现 ✗ 真出现就放弃（功能降级 ✓）
    if rish.is_empty() || rish.contains('\'') || rish.contains('\n') {
        return None;
    }
    let body = format!(
        "# 这个文件由 BSH 执行端自动生成：让普通身份下直接敲 `rish` 借 Shizuku 提权 ✓\n\
         # 内容每次起解释器都会重写 ✗ 改了也不会留下 ✓\n\
         #\n\
         # ★ 先把系统 mkshrc 拉回来 ✗：mksh 用 ENV **代替** /system/etc/mkshrc ✓\n\
         #   不补这一行，提示符就没有「主机:当前目录 $」了 ✗\n\
         [ -f /system/etc/mkshrc ] && . /system/etc/mkshrc\n\
         # ★ 提示符下按 Ctrl-D **不退出**（用户 2026-10-05 要的）\n\
         #   为什么放在 shell 这一层、而不是在客户端拦 ✗：\n\
         #   客户端分不清「解释器在等命令」和「cat / python / ssh 在读输入」✓\n\
         #   后者必须让 Ctrl-D 正常当 EOF 用 ✗ —— 只有解释器自己知道这两种情况 ✓\n\
         #   `ignoreeof` 正是 ksh/mksh 为此提供的开关 ✓\n\
         #   效果：在提示符下按 Ctrl-D，mksh 打一行提示（Use \"exit\" to leave the shell.）\n\
         #   然后继续等命令 ✓ 而 `cat` 之类照样能被 Ctrl-D 结束 ✓\n\
         set -o ignoreeof\n\
         rish() {{ '{rish}' \"$@\"; }}\n"
    );
    let path = dir.join(".bsh-rish-env.sh");
    std::fs::write(&path, body).ok()?;
    Some(path.to_string_lossy().into_owned())
}

/// PTY 版 shell 会话：给客户端一个**真正的终端**。
///
/// 和管道版的区别：
///
/// * 子进程的 stdio 是一个 tty —— 有回显、有行编辑、有作业控制，`Ctrl+C`
///   （往主端写 `0x03`）真的会给前台进程组发 `SIGINT`
/// * stdout 和 stderr 合成一路（终端本来就只有一路）
/// * 输出**原样透传，不做任何转码**：ANSI 转义序列必须一个字节都不动
/// * `RESIZE` 消息会被转成 `TIOCSWINSZ`，全屏程序能跟着排版
///
/// 结束方式：先往终端里敲一个 `exit`，等一小会儿；不行再杀进程树；
/// 最后关掉主端，让会话自然挂断。
#[cfg(unix)]
fn run_pty_shell_session(
    ctx: &Arc<SessionCtx>,
    reader: &mut (dyn Read + Send),
    stats: &mut SessionStats,
) {
    use crate::posix::pty;

    let cfg = &ctx.rt.cfg;
    let elevated = ctx.elevated.load(Ordering::Acquire);
    let want = if elevated { Elevate::Root } else { ctx.elevate() };
    let Some((shell, _kill_via)) = cfg.shell_for(want) else {
        ctx.sender
            .error(0, ErrorCode::BadRequest, cfg.why_unavailable(want));
        return;
    };

    // **尺寸优先用客户端握手时报的那个**：它和客户端视图的行宽一致，
    // PTY 从第一行输出起就对得上。晚一步发 RESIZE 已经来不及了——
    // 在那之前输出的行会按默认宽度排版，之后所有光标位置都跟着错位。
    let (cols, rows) = ctx.pty_size(cfg);

    let mut term = match pty::Pty::open(cols, rows) {
        Ok(p) => p,
        Err(e) => {
            ctx.sender.error(
                0,
                ErrorCode::Internal,
                format!("cannot allocate a pty: {e}"),
            );
            return;
        }
    };

    let mut child = match spawn_on_pty(ctx, &term, cols, rows, shell) {
        Ok(c) => c,
        Err(e) => {
            ctx.sender.error(0, ErrorCode::Internal, e);
            return;
        }
    };

    let pid = child.id();
    let started = Instant::now();

    // 保活会话（v2）：**先注册再读第一个字节**，这样客户端附上来时能看到完整
    // 的开场输出（提示符、motd、上次没跑完的命令的回显）。
    let live = if ctx.keep_alive {
        let rt = start_live_session(ctx, want, cols, rows);
        if let Some(rt) = &rt {
            rt.session.graceful_kill.store(true, Ordering::Release);
        }
        rt
    } else {
        None
    };

    // ★★ **会话必须从这一刻起就有主端** ★★
    //
    // 真机事故（2026-10-06，第二次）：原来 `park_pty` **只在脱附分支**里执行
    // （见本函数收尾那一段）。也就是说，一条**活着的**连接期间，主端一直攥在
    // 这个局部变量 `term` 手里，会话的 `pty` 字段是 `None`——
    // 于是读线程那句 `dup_pty_master()` 永远拿不到东西，日志里就是
    // `pty reader: the session has no master yet; will retry`，之后一直
    // 每 4 毫秒重试一次，提示符和后续输出**一个字节都没人读**：
    // 终端全黑、敲命令没回显，但连接（因为不再误发 Exit）又不会断。
    //
    // `Pty::clone` 就是 dup 一份主端 fd（指向同一个 pty），所以这里交一份给
    // 会话、本函数继续留着 `term`（收尾的 `graceful_exit` 还要用），
    // 两条路互不干扰。
    //
    // ⚠️ 顺序要求：必须在起读线程**之前**。读线程一上来就要
    // `dup_pty_master()`，晚一步它就又拿到 `None`。
    if let Some(rt) = &live {
        rt.session.park_pty(term.clone());
    }

    crate::logf!(
        ctx.rt.log,
        Level::Info,
        "pty shell session peer={} pid={pid} shell={} size={cols}x{rows} keep_alive={}{}",
        ctx.peer,
        shell.describe(),
        ctx.keep_alive,
        match &live {
            Some(rt) => format!(" session={}", rt.id),
            None => String::new(),
        }
    );

    // 读线程和主循环必须分开：读是阻塞的，写和 resize 都在主循环里，
    // 挤在一起会让「用户敲一个键」等到「终端有输出」才被处理。
    let stop = Arc::new(AtomicBool::new(false));
    let current_id = Arc::new(AtomicU32::new(0));
    let reader_handle = {
        // 非阻塞读：这样循环里能看见 stop 标志，会话结束时线程能干净退出。
        // 注意 O_NONBLOCK 是设在「打开文件描述」上的，duplicate 出来的 fd 共享它，
        // 所以写端也会变成非阻塞——`write_all_bytes` 里对 EAGAIN 做了重试。
        if let Err(e) = term.set_nonblocking(true) {
            crate::logf!(ctx.rt.log, Level::Warn, "pty set_nonblocking failed: {e}");
        }
        let stop = stop.clone();
        let ids = current_id.clone();
        let sender = ctx.sender.clone();
        let log = ctx.rt.log.clone();
        let chunk = cfg.output_chunk.max(1024);
        // 读线程**跟着附身走**（见下面循环里那段注释）：
        // * 保活会话：起点是这条连接自己那条会话，之后每轮重新解析；
        // * v1 / 非保活：没有会话可跟，还是读这条连接自己的主端（老行为）。
        let ctx_for_reader = ctx.clone();
        let own_session = live.as_ref().map(|rt| rt.session.clone());
        let local_master = if own_session.is_some() {
            None
        } else {
            Some(term.dup_master())
        };
        thread::spawn(move || {
            use std::io::Read as _;
            let mut buf = vec![0u8; chunk];
            // v1 / 非保活：这条连接自己的主端，从起线程到退出都不换。
            let mut standalone = match local_master {
                Some(Ok(f)) => Some(f),
                Some(Err(e)) => {
                    crate::logf!(log, Level::Warn, "pty dup failed: {e}");
                    None
                }
                None => None,
            };
            // 这条连接**自己那条会话**：切走的退路，也是「本连接的起点」。
            // 附身到的那条会话死掉之后，靠它把读侧接回来（见 EOF 那一支）。
            let own_session = own_session;
            let mut target: Option<Arc<LiveSession>> = own_session.clone();
            // ⚠️ **主端必须在这里就拿到**，不能等循环里那个 `changed` 分支。
            //
            // 真机事故（2026-10-06）：`target` 一开始就等于 `own_session`，
            // 所以每轮算出来的 `desired` 和它**指针相同**、`changed == false`，
            // 而 `file` 只在 `changed == true` 时才赋值 ⇒ `file` 永远是 `None`
            // ⇒ `active` 也是 `None` ⇒ 读线程**第一轮就发 `Exit{code:-1}` 并
            // 退出**。后果是每一条 v2 连接「连上就断」、终端永远没有回显，
            // 日志上表现为 `0 byte(s) recorded` 而且没有 `... ended, code=...`
            // ——因为 /bin/sh 根本没退出，是读的人先走了。
            //
            // 循环里那个 `changed` 分支负责的是**换**主端（附身到别处去了），
            // 「第一份」必须在这里拿。两个地方都要有，谁也别指望谁。
            let mut file: Option<std::fs::File> = target.as_ref().and_then(|s| s.dup_pty_master());
            // 已经为哪条会话「退回过一次」（见 EOF 那一支的说明）。
            let mut last_fallback: Option<Arc<LiveSession>> = None;
            if own_session.is_some() && file.is_none() {
                crate::logf!(
                    log,
                    Level::Warn,
                    "pty reader: the session has no master yet; will retry"
                );
            }
            loop {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                // ★ **每一轮都解析「我现在该读谁的主端」**。
                //
                // 为什么不能像原来那样在起线程时 `dup` 一次就完事：
                // 客户端重连并附身到**旧会话 A** 之后，键盘进了 A（写侧已经
                // 跟着附身走），可读线程还攥着这条连接**自己那条**会话的
                // 主端 ⇒ 回显落在旧会话上、A 的输出没人读。界面上看起来就是
                // 「附着成功、敲什么都没反应」。
                //
                // 三条规则：
                //
                // * 附身到了别处 ⇒ 读**那条**会话的主端；
                // * 还附在自己那条、或者谁都没附（刚脱附）⇒ 继续读当前目标
                //   （脱附时**不切回**：会话还在，主端得有人读，不然解释器
                //   往终端里写会把自己堵住）；
                // * 目标变了才重新 `dup`（按 `Arc` 指针比较），所以稳态下
                //   每轮只是一次短锁，没有额外系统调用。
                let desired = match ctx_for_reader.attached_session() {
                    Some(s) if !target.as_ref().is_some_and(|t| Arc::ptr_eq(t, &s)) => Some(s),
                    _ => target.clone(),
                };
                if let Some(s) = desired.as_ref() {
                    // ⚠️ 这里用 `desired.as_ref()` 取出 `&Arc`，**不能**把
                    // `desired` 整个 move 进来：下面要给 `target` 赋值，
                    // 而 `target` 正是 `desired` 的借用来源。
                    let changed = !target.as_ref().is_some_and(|t| Arc::ptr_eq(t, s));
                    // 两件事都会走到这里：
                    //
                    // * `changed`：目标换了（附身到别处去了），重新 `dup` 一份；
                    // * **`file` 还是空**：第一份主端没拿到（比如 pty 还没被
                    //   `park_pty` 收进会话，或者那次 dup 失败）。**这一支必须
                    //   有**：真机上「第一轮 `file` 为空 ⇒ 直接发 Exit」就是这么
                    //   发生的，而 `changed` 那条路**永远不会**救它（第一轮
                    //   `desired` 和 `target` 是同一个指针，`changed` 恒为 false）。
                    if changed || file.is_none() {
                        // 换目标时顺手**恢复实时转发**——刚附身时回放已经送完
                        // （`finish_attach` 做过一次），这里再确认一次，
                        // 免得别的路径留下的 replaying 标志把实时输出吃掉。
                        s.finish_attach();
                        match s.dup_pty_master() {
                            Some(f) => {
                                if changed {
                                    crate::logf!(
                                        log,
                                        Level::Debug,
                                        "pty reader switched to session {}",
                                        s.id
                                    );
                                }
                                file = Some(f);
                                target = Some(s.clone());
                            }
                            None => {
                                // 还没有主端（pty 还没收进会话，或者已经结束）。
                                // **目标照样更新**：不然每一轮都会重复走到这里
                                // 刷日志。读不到就等下一轮再试。
                                target = Some(s.clone());
                                file = None;
                                if changed {
                                    crate::logf!(
                                        log,
                                        Level::Debug,
                                        "pty reader: session {} has no master yet",
                                        s.id
                                    );
                                }
                            }
                        }
                    }
                }
                // 读哪一个：跟着会话走的那份优先，其次才是自己的主端。
                let active = file.as_mut().or(standalone.as_mut());
                let Some(active) = active else {
                    if target.is_some() {
                        // 还有会话可跟，只是这一刻没拿到主端（pty 还没被
                        // `park_pty` 收进会话、或者刚发生过一次瞬时失败）。
                        // **等一拍再试，绝不在这里发 Exit**——真机事故就是
                        // 「第一轮拿不到就发 Exit」，把一条好好的连接判死了。
                        thread::sleep(Duration::from_millis(4));
                        continue;
                    }
                    // 连会话都没有（v1 / 非保活，而且自己那份也 dup 失败了）：
                    // 如实告诉客户端解释器没了，然后收工——干等下去
                    // 会让用户对着一条半死的连接敲字。
                    let _ = sender.send_message(
                        ids.load(Ordering::Acquire),
                        Message::Exit {
                            code: -1,
                            duration_ms: 0,
                            flags: ExitFlags::NONE,
                        },
                    );
                    break;
                };
                match active.read(&mut buf) {
                    Ok(0) => {
                        // 读到了 EOF：**当前目标那条会话**的解释器走了
                        // （所有从端 fd 关闭 → 主端读到 EOF）。
                        //
                        // 两种情形要分开处理，不能一律发 Exit：
                        //
                        // * 读的就是自己那条会话 ⇒ 这个连接真的没解释器了，
                        //   如实告诉客户端（老行为）；
                        // * 读的是**附身来的**那条 ⇒ 那条会话死了，但这条连接
                        //   自己那条还活着，要**退回读自己那条**。否则「附身的
                        //   会话一死，整条连接的读线程也跟着死」，连接变成半死。
                        //
                        // **每条会话最多退一次**（last_fallback）：退回之后又读到
                        // EOF 就说明自己那条也没了，那时候发 Exit 才是对的——
                        // 不然会变成一个疯狂的「读→EOF→退→再读」循环。
                        let can_fall_back = own_session
                            .as_ref()
                            .is_some_and(|own| !target.as_ref().is_some_and(|t| Arc::ptr_eq(t, own)))
                            && last_fallback.as_ref().map_or(true, |seen| {
                                !target.as_ref().is_some_and(|t| Arc::ptr_eq(t, seen))
                            });
                        if can_fall_back {
                            let dead = target.as_ref().map(|s| s.id.clone()).unwrap_or_default();
                            crate::logf!(
                                log,
                                Level::Info,
                                "pty reader: session {dead} ended; falling back to this \
                                 connection's own session"
                            );
                            last_fallback = target.clone();
                            file = None;
                            target = own_session.clone();
                            match target.as_ref().and_then(|s| s.dup_pty_master()) {
                                Some(f) => {
                                    file = Some(f);
                                    continue;
                                }
                                None => {
                                    // 自己那条也读不到了：等一拍再看一眼
                                    // （上面那道「只退一次」的闸门保证不会转圈）。
                                    thread::sleep(Duration::from_millis(20));
                                    continue;
                                }
                            }
                        }
                        // 解释器退出了（所有从端 fd 关闭 → 主端读到 EOF）。
                        //
                        // **必须告诉客户端**：否则连接还挂着，用户对着死屏幕
                        // 打字、命令发过去没人接，只能手动断开重连（实测症状）。
                        //
                        // code 用 -1：此刻还拿不到退出码（收割子进程要等号，
                        // 本项目零依赖没有 libc）；而客户端在 shell 模式下只把它
                        // 当「解释器没了」的信号，不显示这个码。
                        let _ = sender.send_message(
                            ids.load(Ordering::Acquire),
                            Message::Exit {
                                code: -1,
                                duration_ms: 0,
                                flags: ExitFlags::NONE,
                            },
                        );
                        break;
                    }
                    Ok(n) => {
                        let data = buf[..n].to_vec();
                        // ★★ **绝不因为「写不进去」而退出循环** ★★
                        //
                        // 原实现里 `send_message` 一失败就 break：一次蓝牙抖动
                        // 就让读线程停了 ⇒ 主端没人读 ⇒ 内核缓冲满 ⇒
                        // **后台任务自己的 write 被卡死**（用户看到的是"命令
                        // 卡住了"）。保活会话必须始终读下去：转发那一步失败
                        // 只脱附，数据照样进 ring 和日志。
                        match &target {
                            // 跟着附身走：输出记进**目标那条会话**
                            // （ring + 日志 + 有人附着才转发）。
                            // 返回值是 `(起始序号, 是否转发出去)`，读线程这条路
                            // 不需要它——会话自己会记账——所以显式丢弃。
                            Some(s) => {
                                let _ = s.emit_output(&log, &data);
                            }
                            // 没有会话（v1 / 非保活）：还是老行为，直接写连接。
                            None => {
                                if sender
                                    .send_message(
                                        ids.load(Ordering::Acquire),
                                        Message::Stdout { data },
                                    )
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(4));
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        // 子进程全部退出后，Linux 上主端读会返回 EIO，
                        // 这是**正常的结束信号**，不是错误。
                        //
                        // 它和上面的 EOF 同义：解释器没了。**两处都要通知**，
                        // 缺一处就会留下一条半死的连接（实测踩过）。
                        let _ = sender.send_message(
                            ids.load(Ordering::Acquire),
                            Message::Exit {
                                code: -1,
                                duration_ms: 0,
                                flags: ExitFlags::NONE,
                            },
                        );
                        crate::logf!(log, Level::Debug, "pty read ended: {e}");
                        break;
                    }
                }
            }
        })
    };

    // 带上提权通道：受限目录（/Android/data 之类）普通应用读不了，
    // 有 root / Shizuku 时自动改用提权身份重试一次。
    let mut file = crate::file::FileSession::new()
        .with_elevator(crate::file::Elevator::best(cfg));
    let mut last_id = 0u32;
    loop {
        let env = match read_message(reader, cfg.max_frame) {
            Ok(Some(env)) => env,
            Ok(None) => break,
            Err(e) => {
                if !e.is_eof() {
                    crate::logf!(ctx.rt.log, Level::Warn, "peer={} read error: {e}", ctx.peer);
                }
                break;
            }
        };

        // 文件传输走独立通道：这类消息完全由 FileSession 处理，
        // 不参与命令那套逻辑（exec / shell / PTY 三种会话都一样）。
        if crate::file::FileSession::is_file_message(&env.message) {
            let id = env.id;
            let dir = ctx.rt.cfg.receive_dir();
            let sender = ctx.sender.clone();
            // ★ **到达就记一行**（INFO 级，2026-10-04 为查"TCP 会话链路文件消息不回"加的）
            // 原来只有一条 Debug 的"处理完了"✗ —— 而执行端日志默认是 INFO ✗
            // 于是"请求到底有没有到执行端"这件事**在日志里看不出来** ✓
            // 现在：到了就有一行 ✓ 没到就一行都没有 ✓ —— 一句话把范围砍一半 ✓
            crate::logf!(
                ctx.rt.log,
                Level::Info,
                "peer={} file message {} arrived ({} byte(s) so far)",
                ctx.peer,
                env.message.kind_name(),
                file.bytes
            );
            file.handle(&dir, env.message, &mut |m| {
                // ★ 发送失败**必须记下来**（2026-10-04 查"TCP 会话链路收不到回复"）
                // 原来是 `let _ = sender.send_message(...)` ✗ —— 写 socket 出错、
                // 帧超限、对端已断，全都**静默消失** ✓ 日志里就只剩"handled"那一行 ✓
                // 看起来像"处理了却没回" ✓ 其实可能是回失败了 ✓
                if let Err(e) = sender.send_message(id, m) {
                    crate::logf!(
                        ctx.rt.log,
                        Level::Warn,
                        "peer={} FILE REPLY WRITE FAILED: {e}",
                        ctx.peer
                    );
                }
            });
            crate::logf!(
                ctx.rt.log,
                Level::Info,
                "peer={} file transfer handled, {} byte(s) so far",
                ctx.peer,
                file.bytes
            );
            continue;
        }

        // 会话保活：`SESSION_*` 由注册表统一处理（先例：FileSession 旁路处理
        // 文件消息）。**PTY 会话自己就是那个被操作的会话**，所以这里传的是
        // 本会话的 `SessionRuntime`，`SESSION_DETACH` 才能把当前这条连接摘掉。
        if is_session_message(&env.message) {
            handle_session_message(ctx, env.id, env.message, None);
            continue;
        }

        match env.message {
            Message::Exec { cmd, .. } => {
                let cmd = cmd.trim().to_string();
                if cmd.is_empty() {
                    continue;
                }
                if let Err(reason) = cfg.policy.check(&cmd) {
                    ctx.rt.commands_denied.fetch_add(1, Ordering::Relaxed);
                    stats.denied += 1;
                    ctx.sender.error(env.id, ErrorCode::Denied, reason);
                    continue;
                }
                current_id.store(env.id, Ordering::Release);
                last_id = env.id;
                ctx.rt.commands_run.fetch_add(1, Ordering::Relaxed);
                stats.commands += 1;
                crate::logf!(
                    ctx.rt.log,
                    Level::Info,
                    "pty shell peer={} id={} cmd={cmd:?}",
                    ctx.peer,
                    env.id
                );
                // 终端里按回车发的是 CR，不是 LF。
                let mut line = cmd.into_bytes();
                line.push(b'\r');
                // 附身到别处时，按键要进**那条**会话的终端（见
                // `write_input_to_attached_session`）。
                if !write_input_to_attached_pty(ctx, &live, &line) {
                    let _ = term.write_all_bytes(&line);
                }
            }
            Message::Stdin { data } => {
                current_id.store(env.id, Ordering::Release);
                last_id = env.id;
                if !write_input_to_attached_pty(ctx, &live, &data) {
                    let _ = term.write_all_bytes(&data);
                }
            }
            Message::Resize { cols, rows } => {
                let _ = term.set_size(cols.max(1), rows.max(1));
                // 记进会话：切换身份要重启解释器，那时用的是这里的值。
                // 不记的话窗口尺寸会被打回初始值，换行位置又对不上。
                ctx.set_pty_size(cols, rows);
            }
            Message::SetElevate { elevate } => {
                // 常驻解释器换身份**必须重启进程**：身份写在进程上，改不了。
                // 先起新的、起成功了再杀旧的——反过来的话，新解释器起不来
                // 这个会话就没有解释器了，用户只能重连。
                if let Some(describe) = check_set_elevate(ctx, env.id, elevate) {
                    // **身份没变就别重启解释器。**
                    //
                    // 客户端的下拉框在"打开看一眼"时也会对当前项回调一次，别的
                    // 客户端也可能重复发同一条消息。无条件重启的代价是把用户
                    // shell 里的 cd、变量全清掉——只为了一次"没变"。
                    if ctx.elevate() == elevate {
                        let _ = ctx
                            .sender
                            .send_message(env.id, Message::ElevateOk { elevate, shell: describe });
                        continue;
                    }
                    let Some((next, _kill)) = cfg.shell_for(elevate) else {
                        unreachable!("check_set_elevate 已经校验过了");
                    };
                    // 重启解释器要用**当前**尺寸（窗口可能已经变过），不能拿
                    // 会话开始时的快照。
                    let (cc, rr) = ctx.pty_size(cfg);
                    // ★⚠️ 顺序**必须**是"先送走旧的、再起新的"（2026-10-05 修，用户报的 bug）
                    //
                    // 原来是**先起新的** ✗ —— 理由是"起不来就还有旧的顶着" ✓ 听着稳 ✓
                    // 但新解释器在 `pre_exec` 里要做 `setsid` + `TIOCSCTTY` ✓
                    // 那一刻**旧解释器还是这个 tty 的会话首进程** ✗ → TIOCSCTTY 失败 ✓
                    // → 新 shell 没有控制终端 ✓ 于是 /bin/sh 抱怨
                    //   `No controlling tty: open /dev/tty: No such device or address`
                    //   `warning: won't have full job control` ✓（用户截图就是这两句 ✓）
                    //
                    // 现在：先 `exit` + 回收（等 tty 真正释放 ✓），再起新的 ✓
                    // 并且**带重试** ✓ —— 万一 tty 释放得慢，重试几次就起来了 ✓
                    // （这样既修了控制终端，也保住了原来"新解释器没起来"的顾虑 ✓）
                    // ★★ 换之前先**攥住一个从端 fd** ✗（2026-10-05 实测补的）
                    // 旧解释器一退出，它那份从端 fd 就关了 ✓ → 这个 tty 上一瞬间
                    // **一个从端都没有** ✗ → 主端 `read` 立刻 EOF ✓
                    // → 读线程判定"解释器退出了" ✓ 报 Exit、客户端重连 ✓
                    // 实测日志正是这样：`identity switched to 普通` 紧跟 `session ended, code=0` ✓
                    // 然后客户端重连、用的还是旧身份 ✓ → 看起来"切了没生效" ✓
                    // 攥住它，这条链就断了 ✓ 等新解释器起来再松手 ✓（drop 在作用域结束 ✓）
                    let slave_path = term.slave_path().to_string_lossy().into_owned();
                    let _keep_slave = std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(slave_path)
                        .ok();
                    graceful_exit(&mut term, &mut child);
                    let _ = child.wait();
                    let mut spawned: Option<std::process::Child> = None;
                    let mut last_err = String::new();
                    for attempt in 0..5 {
                        match spawn_on_pty(ctx, &term, cc, rr, next) {
                            Ok(c) => {
                                spawned = Some(c);
                                break;
                            }
                            Err(e) => {
                                last_err = e;
                                if attempt < 4 {
                                    thread::sleep(Duration::from_millis(60));
                                }
                            }
                        }
                    }
                    match spawned {
                        Some(new_child) => {
                            child = new_child;
                            // **重启成功了才提交身份**：失败还提交的话，
                            // 会话会声称自己是新身份、实际跑着旧的。
                            commit_set_elevate(ctx, elevate, &describe);
                            // 终端里那行提示由客户端自己打；这里只报状态。
                            let _ = ctx
                                .sender
                                .send_message(env.id, Message::ElevateOk { elevate, shell: describe });
                        }
                        None => {
                            // 实在起不来（极罕见 ✓）：如实报错，用户重连即可 ✓
                            let _ = ctx.sender.error(
                                env.id,
                                ErrorCode::Internal,
                                format!("切换身份后新解释器起不来：{last_err}"),
                            );
                        }
                    }
                }
            }
            Message::StdinEof | Message::Cancel => break,
            Message::Ping => {
                let _ = ctx
                    .sender
                    .send_message(env.id, Message::Pong { echo: Vec::new() });
            }
            Message::Bye { reason } => {
                crate::logf!(
                    ctx.rt.log,
                    Level::Info,
                    "peer={} said goodbye: {reason}",
                    ctx.peer
                );
                break;
            }
            Message::Hello { .. } => {
                ctx.sender.error(
                    env.id,
                    ErrorCode::BadRequest,
                    "this session is already authenticated",
                );
            }
            other => {
                ctx.sender.error(
                    env.id,
                    ErrorCode::BadRequest,
                    format!("unexpected {} message", other.kind_name()),
                );
            }
        }
    }

    // -----------------------------------------------------------------------
    // 收尾。**这里是整个功能的分水岭**：
    //
    //   v2 保活会话 → 只脱附。`graceful_exit`（写 `exit\r` + SIGKILL +
    //                 `drop(term)`）**一次都不许走**：主端一关，从端
    //                 立刻收到 SIGHUP，解释器和它手底下的作业全死——
    //                 那就不是保活，只是把断开动作推迟了几毫秒。
    //   v1 / 非保活   → 老行为原样保留（用户断开 = 不留孤儿进程）。
    // -----------------------------------------------------------------------
    if let Some(rt) = live {
        // 1) 把**这条连接**从会话上摘掉：只脱附。
        //    用 `detach_sink(&rt.sink)` 而不是 `detach_current()`：万一会话已经
        //    被别的连接抢走附身权（重复 ATTACH），我们不该把新客户端一起摘了。
        rt.session.detach_sink(&rt.sink);
        // 2) 主端和主进程搬进会话——**不能被 drop**。
        rt.session.park_pty(term);
        rt.session.park_child(child);
        // 3) 回收线程接手 `wait`（唯一的回收者）。
        //
        //    ⚠️ **它只等、只收尸，绝不因为「等久了」而杀解释器**
        //    （2026-10-06 真机缺陷：断开 2 秒后 code 137）。
        //    要结束这条会话只有三条路：用户显式 `SESSION_KILL`、执行端自己退出、
        //    以及别的显式销毁路径——**断开不在其中**。见 `spawn_reaper`。
        spawn_reaper(rt.session.clone(), ctx.rt.log.clone());
        // 4) 读线程**继续读**：这是保活真正的关键。停在这里的话，主端没人读
        //    ⇒ 内核缓冲满 ⇒ 后台任务自己的 write 卡死（用户看到的是"命令卡住"）。
        //    它的 `stop` 标志保持 false，所以它会一直读到解释器退出为止。
        let total = rt.session.total_seq();
        crate::logf!(
            ctx.rt.log,
            Level::Info,
            "pty shell session peer={} detached (keep-alive): session {} still running, \
             {total} byte(s) recorded",
            ctx.peer,
            rt.id
        );
        return;
    }

    // 收尾：先礼貌地让 shell 自己退出，再动粗。
    let status = graceful_exit(&mut term, &mut child);

    // 关掉主端：从端会收到 SIGHUP，可能还挂在上面的程序一并退出。
    stop.store(true, Ordering::SeqCst);
    drop(term);
    let _ = reader_handle.join();

    let code = status
        .as_ref()
        .map(crate::exec::exit_code)
        .unwrap_or(-1);
    let _ = ctx.sender.send_message(
        last_id,
        Message::Exit {
            code,
            duration_ms: started.elapsed().as_millis() as u64,
            flags: ExitFlags::empty(),
        },
    );
    crate::logf!(
        ctx.rt.log,
        Level::Info,
        "pty shell session peer={} ended, code={code}",
        ctx.peer
    );
}

/// 把 `graceful_exit` 包成「拿到 PTY 和 Child 的所有权」的版本，给注册表用。
///
/// 注册表在 `SESSION_KILL` 时把主端和主进程从会话里取出来交给它——
/// 和会话循环里那句 `graceful_exit(&mut term, &mut child)` 是**同一套逻辑**，
/// 只是所有权不同。这样「谁在收尾」不会跑出两条不同的代码路径。
#[cfg(unix)]
pub(crate) fn graceful_exit_owned(
    mut term: crate::posix::pty::Pty,
    mut child: std::process::Child,
) {
    // 先礼后兵，和下面那个 `graceful_exit` 一模一样。
    let status = graceful_exit(&mut term, &mut child);
    let code = status
        .as_ref()
        .map(crate::exec::exit_code)
        .unwrap_or(-1);
    let _ = code;
    // 主端在这里才关：上面那一步已经等过它了。
    drop(term);
}

/// Serve one accepted connection to completion.
pub fn serve(conn: Connection, rt: Arc<ServerRuntime>) -> SessionStats {
    let Connection {
        mut reader,
        writer,
        peer,
        transport,
        set_read_timeout,
    } = conn;
    let sender = Sender::new(writer, rt.cfg.max_frame, rt.log.clone());
    let mut stats = SessionStats::default();
    let max_frame = rt.cfg.max_frame;

    crate::logf!(
        rt.log,
        Level::Info,
        "connection from {peer} over {transport}"
    );

    // --- handshake -------------------------------------------------------
    if rt.cfg.handshake_timeout_ms > 0 {
        if let Some(f) = &set_read_timeout {
            f(Some(Duration::from_millis(rt.cfg.handshake_timeout_ms)));
        }
    }
    let first = read_message(&mut reader, max_frame);
    if let Some(f) = &set_read_timeout {
        f(None);
    }

    let first = match first {
        Ok(Some(env)) => env,
        Ok(None) => {
            crate::logf!(rt.log, Level::Debug, "peer={peer} closed before HELLO");
            return stats;
        }
        Err(e) => {
            crate::logf!(rt.log, Level::Warn, "peer={peer} handshake failed: {e}");
            return stats;
        }
    };

    let (version, token, client_name, requested_mode, requested_elevate, hello_cols, hello_rows) =
        match first.message {
            Message::Hello {
                version,
                token,
                client,
                mode,
                elevate,
                // 客户端报的终端尺寸：PTY 要按它建（0 = 没说，用配置）。
                cols,
                rows,
            } => (version, token, client, mode, elevate, cols, rows),
            other => {
                sender.error(
                    first.id,
                    ErrorCode::BadRequest,
                    format!("expected HELLO, got {}", other.kind_name()),
                );
                return stats;
            }
        };

    // **同时接受 v1 与 v2**：v1 客户端照旧工作，只是没有会话保活。
    // 旧客户端不能被新服务端打死——这条是硬要求。
    if version < bshell_proto::MIN_PROTOCOL_VERSION || version > PROTOCOL_VERSION {
        sender.error(
            first.id,
            ErrorCode::BadVersion,
            format!("server speaks protocol {PROTOCOL_VERSION}, client speaks {version}"),
        );
        crate::logf!(
            rt.log,
            Level::Warn,
            "peer={peer} protocol mismatch: client {version}, server {PROTOCOL_VERSION}"
        );
        return stats;
    }

    if let Some(expected) = &rt.cfg.token {
        if !constant_time_eq(token.as_bytes(), expected.as_bytes()) {
            rt.auth_failures.fetch_add(1, Ordering::Relaxed);
            sender.error(first.id, ErrorCode::Unauthorized, "invalid token");
            crate::logf!(
                rt.log,
                Level::Warn,
                "peer={peer} presented an invalid token (client={client_name:?})"
            );
            return stats;
        }
    }
    stats.authenticated = true;

    let mode = rt.cfg.mode.resolve(requested_mode);

    // **在握手阶段就把身份定下来**，别等到第一条命令。
    //
    // 两个理由：一是 HelloOk 里要如实报出本次会话用的是什么解释器（不然界面上
    // 根本看不出自己点的是 root 还是 Shizuku）；二是客户端请求了一个服务端
    // 没有的身份时，应该**当场拒掉**，而不是等用户敲了命令才报错。
    let identity = match rt.cfg.shell_for(requested_elevate) {
        Some((shell, kill_via)) => Some((shell.clone(), kill_via.map(|v| v.to_vec()))),
        None => {
            sender.error(
                first.id,
                ErrorCode::BadRequest,
                rt.cfg.why_unavailable(requested_elevate),
            );
            crate::logf!(
                rt.log,
                Level::Warn,
                "peer={peer} asked to run as {} but the server has no such capability",
                requested_elevate.name()
            );
            return stats;
        }
    };
    if mode != requested_mode {
        // Loud on purpose: a client that asked for a persistent shell and got
        // one process per command looks like a broken checkbox, not a policy.
        crate::logf!(
            rt.log,
            Level::Warn,
            "peer={peer} asked for {} mode but this server forces {mode} \
             (start it with --mode auto to honour the client)",
            requested_mode
        );
    }
    // 会话保活只对 v2 客户端开；**令牌也只在 v2 生成并随 HELLO_OK 下发**。
    //
    // 为什么在握手里生成、而不是等 PTY 建起来再生成：`HELLO_OK` 是这条连接上
    // 唯一一次「已鉴权、可控」的下发时机。晚一步就得再发明一条「令牌消息」，
    // 而令牌又绝不能出现在 `SESSION_LIST` 里（那是「刚接上、还没附身」的窗口）。
    let keep_alive = version >= bshell_proto::KEEPALIVE_PROTOCOL_VERSION
        && mode == SessionMode::Shell;
    let attach_token = if keep_alive {
        Some(AttachToken::generate())
    } else {
        None
    };
    // 交给客户端的只有**字节**，日志里一个字节都不许出现。
    let token_for_client = attach_token
        .as_ref()
        .and_then(|t| t.get())
        .map(|t| t.to_vec())
        .unwrap_or_default();

    if sender
        .send_message(
            first.id,
            Message::HelloOk {
                version: PROTOCOL_VERSION,
                server: rt.cfg.server_name.clone(),
                os: ServerConfig::os_string(),
                mode,
                cwd: rt.cfg.cwd.display().to_string(),
                // 报**本次会话真正会用**的那个解释器。以前这里报的是基础身份，
                // 于是客户端点名的 root / Shizuku 在界面上完全看不出来。
                shell: identity
                    .as_ref()
                    .map(|(s, _)| s.describe())
                    .unwrap_or_else(|| rt.cfg.shell.describe()),
                // v1 客户端读不到这个字段（追加在最后），读到空 = 「这台执行端
                // 不支持会话保活」，客户端据此停发 SESSION_*。
                attach_token: token_for_client,
            },
        )
        .is_err()
    {
        return stats;
    }
    if keep_alive {
        crate::logf!(
            rt.log,
            Level::Info,
            "peer={peer} negotiated protocol v{version}: session keep-alive is on"
        );
    }

    // 紧接着报一次自己的网络地址。
    //
    // 蓝牙不给 IP，客户端没法自己知道执行端的 WiFi 地址；而「WiFi 文件传输」
    // 又必须填。执行端顺手报一声，用户连上蓝牙地址就自动填好了。
    // **任一条通道开着就要报地址**（端口 0 = 那条没开）。
    //
    // 只判 `net_port` 是不够的：用户完全可以只开终端通道、不开文件传输，
    // 那时候客户端收不到地址，WiFi 终端就只能靠手填——正是这个功能想避免的。
    if (rt.cfg.net_port > 0 || rt.cfg.net_terminal_port > 0) && !rt.cfg.net_addrs.is_empty() {
        let _ = sender.send_message(
            first.id,
            Message::NetInfo {
                addrs: rt.cfg.net_addrs.clone(),
                port: rt.cfg.net_port,
                terminal_port: rt.cfg.net_terminal_port,
                // 设备身份：客户端用 IP 直连时靠它把设备行显示成真实的
                // 设备名和蓝牙地址，而不是一串 IP。
                device_name: rt.cfg.device_name.clone(),
                bt_address: rt.cfg.bt_address.clone(),
            },
        );
    }

    let ctx = Arc::new(SessionCtx {
        rt: rt.clone(),
        sender: sender.clone(),
        peer: peer.clone(),
        active: Mutex::new(HashMap::new()),
        running: AtomicUsize::new(0),
        elevated: AtomicBool::new(false),
        elevate: AtomicU8::new(requested_elevate.to_u8()),
        // 握手时客户端就报了终端尺寸：PTY 必须按它建，否则两端对行宽的
        // 理解不一致，长输出就会错位（见 `Hello::cols` 的说明）。
        pty_cols: AtomicU16::new(hello_cols),
        pty_rows: AtomicU16::new(hello_rows),
        proto: version,
        keep_alive,
        attach_token,
        attached_session: Mutex::new(None),
    });

    match mode {
        SessionMode::Exec => run_exec_session(&ctx, &mut reader, &mut stats),
        SessionMode::Shell => {
            // 开了 PTY 就给客户端一个真正的终端；否则退回管道版。
            #[cfg(unix)]
            if rt.cfg.use_pty {
                run_pty_shell_session(&ctx, &mut reader, &mut stats);
            } else {
                run_shell_session(&ctx, &mut reader, &mut stats);
            }
            #[cfg(not(unix))]
            run_shell_session(&ctx, &mut reader, &mut stats);
        }
    }

    stats.bytes_out = sender.bytes_out();
    crate::logf!(
        rt.log,
        Level::Info,
        "peer={peer} disconnected after {} command(s)",
        stats.commands
    );
    stats
}

/// Send a single message to a connection that is not running a session, used by
/// transports to report accept-time problems.
pub fn send_standalone(sender: &Sender, id: u32, message: Message) -> Result<(), CodecError> {
    sender.send(&Envelope::new(id, message))
}

// ---------------------------------------------------------------------------
// 回收线程的单元测试
// ---------------------------------------------------------------------------
//
// 这些测试**不起真服务**：直接把一个真进程 `park_child` 进会话、起回收线程，
// 然后看它到底会不会把还活着的解释器杀掉。
//
// 为什么单元测试在这里是必要的（而不是只在端到端里测）：
// `the_session_outlives_the_connection` 那条端到端用例**测不出**这个缺陷——
// 它排的命令（`ping -n 4`）在 2 秒窗口内就跑完了，回收线程还没来得及数到
// 2000 ms。真机上「断开后正好 2 秒被 SIGKILL」是**时间**竞态，
// 只有把「等 2 秒以上」这件事显式写进测试才抓得住。
#[cfg(test)]
mod tests {
    use super::*;

    /// 等到 `pred` 为真，或者超时。
    fn wait_for(mut pred: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if pred() {
                return true;
            }
            thread::sleep(Duration::from_millis(50));
        }
        pred()
    }

    /// 一个**过一会儿自己落盘**的假解释器。
    ///
    /// ## 为什么用「落盘」而不是探进程表
    ///
    /// 这些测试要回答的唯一问题是「回收线程有没有把一个**还活着**的进程杀掉」。
    /// 直接去查进程表（`/proc`、`tasklist`、`GetExitCodeProcess`）看着更直接，
    /// 但在 Windows 上全是坑：
    ///
    /// * 一个**已经退出、却还有人攥着句柄**的进程在 `tasklist` 里照样列出来
    ///   （状态列是空的）——而「回收线程手里的 `Child` 还没被 drop」正好长这样；
    /// * `/NH /FO CSV` 是子串匹配 pid 的，`123` 会撞上 `4123`；
    /// * 退出码要 `OpenProcess` + 权限，测出来的「活/死」还依赖探测者自己的
    ///   权限，**假阳性比假阴性更难发现**。
    ///
    /// 所以这里换成一个**只有活到那一刻才会出现**的副作用：命令在 N 秒之后
    /// 往文件里写一行。进程被杀 ⇒ 文件永远不出现；进程活着 ⇒ 文件出现。
    /// 这个判据在 Windows 和 Unix 上都是真的，而且和被测代码**没有共享状态**。
    ///
    /// ## 它为什么不持有 `Child`
    ///
    /// `Child` 是**唯一的所有权**（`Child::try_clone` 在 stable 上还没有），
    /// 所以它整个交给会话——这正是「谁的 child 谁 `wait`」，测试不该再攥一份
    /// 去和回收线程抢。测试自己只留一个标记文件路径 + 一个 pid（用来收尾）。
    struct FakeInterpreter {
        marker: std::path::PathBuf,
    }

    impl FakeInterpreter {
        /// 起一个「`after` 之后才落盘」的进程。
        ///
        /// 返回 `(child, 假解释器)`：`child` 是**唯一所有权**，调用方负责把它
        /// 交给会话（`park_child`）——测试不攥着它，也就不会和回收线程抢 `wait`。
        fn spawn(tag: &str, after: Duration) -> (std::process::Child, FakeInterpreter) {
            // ⚠️ **工作目录必须是「没有空格的路径」**，脚本里也只写**相对**文件名。
            //
            // 踩过的坑：本机 `TEMP` 是 `%USERPROFILE%\AppData\Local\Temp`，
            // 而仓库路径里有个空格（`F:\AI\Bluetooth shell\...\target\linktmp`）。
            // 一开始把**绝对**路径塞进 `cmd.exe /C "... > \"C:\\...\\x.txt\""`，
            // Windows 的命令行重建会把那对引号弄坏（`Command` 参数列表 →
            // 命令行字符串这一步是有损的），子进程什么都没写，于是测试
            // 把「文件没出现」误读成「进程被杀了」——**假阳性**。
            // 换成「cd 到无空格目录 + 只写相对文件名」，这一整类问题消失。
            let dir = std::env::temp_dir().join(format!("bsh-reaper-{}", std::process::id()));
            let _ = std::fs::create_dir_all(&dir);
            let marker = dir.join(format!("{tag}-{}.txt", new_session_id()));
            let _ = std::fs::remove_file(&marker);
            let script = dir.join(format!(
                "{tag}-{}.{}",
                new_session_id(),
                if cfg!(windows) { "bat" } else { "sh" }
            ));
            let file_name = marker.file_name().unwrap().to_string_lossy().to_string();
            let secs = after.as_secs().max(1);
            let body = if cfg!(windows) {
                format!("@echo off\r\nping -n {secs} 127.0.0.1 >nul\r\necho alive > \"{file_name}\"\r\n")
            } else {
                format!("sleep {secs}\necho alive > \"{file_name}\"\n")
            };
            std::fs::write(&script, body).expect("write the fake interpreter script");

            let mut cmd = if cfg!(windows) {
                let mut c = std::process::Command::new("cmd.exe");
                c.arg("/C").arg(script.file_name().unwrap());
                c
            } else {
                let mut c = std::process::Command::new("/bin/sh");
                c.arg(script.file_name().unwrap());
                c
            };
            let child = cmd
                .current_dir(&dir)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn the fake interpreter");
            (child, FakeInterpreter { marker })
        }

        /// 它活到了落盘那一刻吗。
        fn survived(&self) -> bool {
            self.marker.exists()
        }

        /// 测试自己的收尾：把这个 pid 收掉（**不留一个谁都不管的进程**）。
        ///
        /// 会话那边由回收线程负责；这里只保证「测试没跑完就失败」时也不留孤儿。
        fn clean_up(&self, pid: u32) {
            let _ = crate::win::terminate_pid(pid);
            let _ = std::fs::remove_file(&self.marker);
        }
    }

    /// 把一次「起会话 + 登记 + 托管进程」打包，返回 `(会话, 表, 假解释器, pid)`。
    fn live_session_with_a_real_process(
        tag: &str,
        survives_after: Duration,
    ) -> (Arc<LiveSession>, Arc<SessionRegistry>, FakeInterpreter, u32) {
        let log = Logger::new(Level::Debug, false);
        let registry = SessionRegistry::new(log);
        let session = LiveSession::open(SessionInit {
            id: format!("{tag}-{}", new_session_id()),
            created_at: crate::registry::now_unix(),
            elevate: Elevate::None,
            cols: 80,
            rows: 24,
            log_path: None,
            ring_bytes: 4096,
            attach_token: AttachToken::generate(),
        });
        registry.insert(session.clone());
        let (child, fake) = FakeInterpreter::spawn(tag, survives_after);
        let pid = child.id();
        // 假解释器**交给会话**：从这里起，`wait` 是回收线程的事。
        session.park_child(child);
        (session, registry, fake, pid)
    }

    /// 解释器自己走了 ⇒ 会话**如实离表**（不能卡在表里）。
    #[test]
    fn a_child_that_exits_on_its_own_leaves_the_table() {
        // 1 秒就自己落盘走人 = 用户在 PTY 上敲了 `exit`。
        let (session, registry, fake, pid) =
            live_session_with_a_real_process("leaves", Duration::from_secs(1));
        spawn_reaper(session.clone(), registry.logger());

        assert!(
            wait_for(
                || registry.get(&session.id).is_none(),
                Duration::from_secs(20)
            ),
            "when the interpreter exits on its own the session must leave the table \
             (otherwise SESSION_LIST keeps reporting a session with no process behind it)"
        );
        fake.clean_up(pid);
    }

    /// ⚠️ **回归主用例**：没人要求结束 ⇒ 回收线程**绝不能**杀掉还活着的解释器。
    ///
    /// 老实现在这里必挂：它数 2000 ms，超时就 `child.kill()`（SIGKILL），
    /// 于是这个「4 秒之后才落盘」的进程永远等不到落盘那一步。
    /// 真机日志上就是 `detached (keep-alive)` 之后**正好 2 秒** `code 137`。
    #[test]
    fn a_reaper_never_kills_a_live_interpreter_on_its_own() {
        // 4 秒之后才落盘：**远在**老实现那条 2000 ms 的期限之外。
        let (session, registry, fake, pid) =
            live_session_with_a_real_process("no-kill", Duration::from_secs(4));
        // 「没人要求结束」：断开走的就是这一支。
        assert!(!session.force_kill.load(Ordering::Acquire));
        assert!(!session.kill_requested.load(Ordering::Acquire));

        spawn_reaper(session.clone(), registry.logger());

        // 老实现那条期限已经过去很久了。
        thread::sleep(Duration::from_millis(2600));
        assert!(
            !fake.survived(),
            "sanity: the fake interpreter must not have written its marker yet"
        );
        assert!(
            registry.get(&session.id).is_some(),
            "the session must stay in the table while its interpreter is alive"
        );

        // ★ 真正的断言：它**活到了自己落盘那一刻**。
        // 回收线程要是动过手（老实现就在 2000 ms 动手），这个文件永远不会出现。
        assert!(
            wait_for(|| fake.survived(), Duration::from_secs(20)),
            "the reaper must NOT kill a live interpreter just because it waited \
             (this is the 2026-10-06 real-device defect: code 137 exactly 2s after detach)"
        );

        // 收尾：显式结束（三个允许结束的路径之一）。
        //
        // ⚠️ **返回值这里不检查**：`request_end` 返回的是「我有没有直接动到手」，
        // 而 `child` 已经被上面的回收线程 `take_child()` 搬走了，所以它如实
        // 返回 `false`——但标志（`kill_requested` / `force_kill`）它照样置了，
        // 回收线程会接手把进程收掉。这正是「谁的 child 谁 wait」：
        // **表态归调用方，收尸归持有 child 的那个线程**。
        let _ = session.request_end(false);
        assert!(
            session.force_kill.load(Ordering::Acquire),
            "an explicit end request must record the intent even when the reaper owns the child"
        );
        // 「回收线程看到了这个许可」的唯一可观测证据：会话离表
        // （那是 `try_wait` 返回之后才做的事）。
        assert!(
            wait_for(
                || registry.get(&session.id).is_none(),
                Duration::from_secs(20)
            ),
            "after an explicit end request the process must actually end"
        );
        fake.clean_up(pid);
    }

    /// 显式要求结束 ⇒ 回收线程才会动手；而且**只动自己那一个 pid**。
    ///
    /// 后半句是「不误杀」的回归：会话外面再放一个同款进程当哨兵，
    /// 谁都不该碰它。
    #[test]
    fn an_explicit_end_request_lets_the_reaper_kill_and_only_that_child() {
        let (session, registry, fake, pid) =
            live_session_with_a_real_process("kill", Duration::from_secs(30));
        // 哨兵：**不**交给会话（它的 child 由测试自己收）。
        let (canary_child, canary) = FakeInterpreter::spawn("canary", Duration::from_secs(5));
        let canary_pid = canary_child.id();
        let mut canary_child = canary_child;

        spawn_reaper(session.clone(), registry.logger());

        // `SESSION_KILL` 的落点。主动结束的那个进程由回收线程收尸（不在这 wait）。
        assert!(session.request_end(false));
        assert!(session.force_kill.load(Ordering::Acquire));

        assert!(
            wait_for(
                || registry.get(&session.id).is_none(),
                Duration::from_secs(20)
            ),
            "an explicitly requested end must actually end the interpreter"
        );
        // 哨兵活着（它 5 秒后落盘；要是被误杀，文件永远不会出现）。
        assert!(
            wait_for(|| canary.survived(), Duration::from_secs(25)),
            "the reaper must only touch the child it owns (a stray kill would take this too)"
        );

        let _ = canary_child.kill();
        let _ = canary_child.wait();
        fake.clean_up(pid);
        canary.clean_up(canary_pid);
    }

    /// 起了两个回收线程，也**只有一个**能拿到 child。
    ///
    /// 不变量：`take_child()` 是唯一的所有权转移点，所以不可能有两个线程
    /// `wait` 同一个 pid（那在 POSIX 上是未定义行为：谁先 `wait` 谁拿到状态，
    /// 另一个直接 ECHILD）。
    #[test]
    fn only_one_reaper_can_own_the_child() {
        let (session, registry, fake, pid) =
            live_session_with_a_real_process("one-waiter", Duration::from_secs(30));
        spawn_reaper(session.clone(), registry.logger());
        // 第二个回收线程：它必然拿到 `None`，然后立刻返回。
        spawn_reaper(session.clone(), registry.logger());

        let _ = session.request_end(false);
        assert!(
            wait_for(
                || registry.get(&session.id).is_none(),
                Duration::from_secs(20)
            ),
            "the process must still be ended exactly once, by whichever reaper owns it"
        );
        fake.clean_up(pid);
    }
}
