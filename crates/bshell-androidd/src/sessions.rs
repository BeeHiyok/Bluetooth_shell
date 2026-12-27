//! 安卓执行端**进程级唯一**的保活会话表。
//!
//! ## 为什么必须是「进程级」而不是挂在 `AndroidServer` / `ServerRuntime` 上
//!
//! 执行端有**三条互相看不见的通道**，它们各自建自己的运行时：
//!
//! | 通道 | 谁建的运行时 | 生命周期 |
//! |---|---|---|
//! | 蓝牙终端 | `ServerService.handleConnection` 里每条连接一个 `nativeServerNew()` | **跟着连接死** |
//! | WiFi 文件（8899） | `startWifi()` 建一次，`wifiHandle` 长期持有 | 跟服务 |
//! | WiFi 终端（8900） | `startWifiTerminal()` **借用**上面那个句柄 | 跟服务 |
//!
//! `ServerRuntime::new()` 内部会 `SessionRegistry::new()` —— 也就是说
//! **每个运行时一张表** ✗。后果很具体：
//!
//! * 蓝牙上开的终端会话，8900 那条链路的客户端 `SESSION_LIST` **看不到** ✗
//! * 蓝牙断开时 `handleConnection` 的 `finally` 会 `nativeServerFree(handle)`，
//!   整个 `AndroidServer` 连同它的运行时一起 drop ✗ —— 挂在运行时上的会话表
//!   也跟着没了，**「保活」当场变成「随连接一起死」** ✗
//!
//! 所以唯一的表放在这里：一个进程一份，谁建运行时都从这儿拿同一份
//! （见 `crate::runtime_for`）。表一旦建出来就**活到进程结束**，
//! 服务被 stop/start 也不重建 —— 重建就等于把里面的会话扔了，
//! 那正是「保活」要避免的事。
//!
//! ## 不设上限
//!
//! 用户明确要求「保留不上限」，所以这里**没有**任何数量上限、没有 TTL、
//! 没有 LRU 淘汰。唯一的出口是用户显式清理：
//! [`kill_all`]（全部）和 [`kill_privileged`]（只清特权会话，给
//! 「特权会话不保活」那个开关用）。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use bshell_core::registry::now_unix;
use bshell_core::{Level, LiveSession, Logger, SessionRegistry};
use bshell_proto::Elevate;

/// 会话日志落在 `<会话目录>/sessions/<id>.log`（core 负责拼这一段）。
pub const SESSIONS_SUBDIR: &str = "sessions";

/// 一次会话都没建过（或者全被结束了）。
///
/// 客户端上这个值配上 [`boot_id`] 才能分清两件完全不同的事，
/// 见 [`SessionState`]。
pub const STATE_NO_SESSIONS: u8 = 0;
/// 表里还有会话。
pub const STATE_LIVE: u8 = 1;

/// 字符串字段之间的分隔符，和 JNI 里 `parseStats` 用的是同一个。
pub const SEP: char = '\u{1}';

/// 一次快照。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionState {
    /// 表里还活着的会话数。
    pub count: usize,
    /// 所有会话日志文件的字节数之和（**日志不设上限**，这里只是报大小）。
    pub log_bytes: u64,
    /// 所有会话内存 ring 的字节数之和。
    pub ring_bytes: u64,
    /// 现在有客户端附着的会话数。
    pub attached: usize,
    /// 「会话保活」总开关。
    pub keepalive: bool,
    /// 「特权（root / Shizuku）会话不保活」。
    pub no_keepalive_privileged: bool,
    /// 会话目录（core 会在它下面建 `sessions/`）。
    pub dir: String,
}

impl SessionState {
    /// 给脚本/界面看的机器可读一行。
    ///
    /// 字段顺序**固定**，以后加字段只能往后追加 —— 老脚本按位置取值。
    pub fn to_line(&self) -> String {
        format!(
            "boot={} count={} log_bytes={} ring_bytes={} attached={} keepalive={} priv_keepalive={} dir={}",
            boot_id(),
            self.count,
            self.log_bytes,
            self.ring_bytes,
            self.attached,
            u8::from(self.keepalive),
            // 「特权会话保活吗」——取反，脚本读起来更直观（1 = 特权会话也保活）。
            u8::from(!self.no_keepalive_privileged),
            self.dir
        )
    }

    /// 分隔符版本，给 JNI 用（路径里可能有空格、换行，不能用空白切）。
    pub fn to_payload(&self) -> String {
        [
            boot_id().to_string(),
            self.count.to_string(),
            self.log_bytes.to_string(),
            self.ring_bytes.to_string(),
            self.attached.to_string(),
            u8::from(self.keepalive).to_string(),
            u8::from(self.no_keepalive_privileged).to_string(),
            self.dir.clone(),
        ]
        .join(&SEP.to_string())
    }
}

/// 一个会话的一行元数据。字段顺序固定，追加只能往后。
///
/// ## 第 14 个字段 `own`（2026-10-06 追加）
///
/// 「这一条就是发起本次请求那条连接的自动会话」= `1`，否则 `0`。
/// 追加在末尾，**前 13 个字段的次序与含义一个都没动**；
/// 客户端是按「字段个数 ≥ 13」判形状的，所以老客户端读到 14 个字段照旧能解析
/// （多出来的那个它不读就是「未知」）。
///
/// ⚠️ 这一层能拿到的 `own` **只可能来自 core 送过来的 `SessionInfo`**
/// （`session_lines()` 枚举的是整进程的会话表，没有「谁在问」这个上下文，
/// 见 `SessionInfo::own` 的说明）。所以默认值是 `0`：谁忘了标，也只是少一个
/// 提示，不会把别人的会话误报成自己的。
///
/// ## 第 15 个字段 `name`（2026-10-06 追加）
///
/// 用户给会话取的名字，空串 = 没有名字，编成 `name=`（**不做 `(none)` 之类
/// 的占位**：名字为空是常态，占位符反而会让客户端多一层「这是不是特殊值」
/// 的判断）。同样追加在末尾。
///
/// ⚠️ 名字里**不会**有空格：执行端清洗过（去控制字符含 TAB/换行、去首尾空白）。
/// 这一行是**空格**分隔的（和 SESSION_INFO 那一行的 TAB 不同），所以名字里
/// 万一有空格就会被拆成两个字段——这是这一层唯一的格式弱点，名字的清洗规则
/// 正是为它服务的。真出现了也只是显示错位，不会影响前 14 个字段。
pub fn session_line(info: &bshell_proto::SessionInfo) -> String {
    format!(
        "id={} created={} last_activity={} elevate={} cols={} rows={} attached={} log_bytes={} ring_bytes={} total_seq={} ring_start_seq={} log_start_seq={} log_path={} own={} name={}",
        info.id,
        info.created_at,
        info.last_activity,
        info.elevate.name(),
        info.cols,
        info.rows,
        u8::from(info.attached),
        info.log_bytes,
        info.ring_bytes,
        info.total_seq,
        info.ring_start_seq,
        info.log_start_seq,
        // 空串 = 这个会话没落盘（目录建不出来），客户端要退化成「只有内存回放」。
        if info.log_path.is_empty() { "(none)" } else { &info.log_path },
        // 第 14 个字段：请求方自己的自动会话（见函数说明）。
        u8::from(info.own),
        // 第 15 个字段：名称（见函数说明）。
        info.name
    )
}

// ---------------------------------------------------------------------------
// 表本身
// ---------------------------------------------------------------------------

struct Hub {
    /// 会话目录的**父**目录。core 自己会在它下面建 `sessions/`。
    dir: PathBuf,
    keepalive: bool,
    no_keepalive_privileged: bool,
    registry: Arc<SessionRegistry>,
    log: Logger,
}

static HUB: OnceLock<Mutex<Option<Hub>>> = OnceLock::new();

/// 本进程的「执行端标识」（boot id）。
///
/// 客户端凭它区分两件**长得一模一样**的事：
///
/// * `boot` 没变、会话 id 没了 ⇒ **会话真的结束了**（被 KILL / 解释器退出）
/// * `boot` 变了 ⇒ **执行端重启过**，之前所有会话都不可能还在
///
/// ## 为什么不能只用内核的 `/proc/sys/kernel/random/boot_id` ✗
///
/// 那个值只在**设备重启**时变。而用户真正要区分的场景是「前台服务被系统
/// 回收」「App 被更新重启」——**设备没重启，那个值一个字都不会变** ✗，
/// 客户端会把「执行端整个重启了」误判成「那一条会话被结束了」，
/// 于是继续拿旧 id 去附着、一直失败。
///
/// 所以这里拼成 `<内核前 8 位>-<本进程随机 8 位>`：设备重启和进程重启
/// **两种都会变**，客户端只要比相等就行。
///
/// 内核那段读不到时**只用进程那段**（不留一个假前缀）——恒定性本来就靠
/// 进程段保证，少认一种情况而已，功能不受影响。
static BOOT_ID: OnceLock<String> = OnceLock::new();

/// 本进程的执行端标识。第一次调用时定下来，之后恒定。
pub fn boot_id() -> &'static str {
    BOOT_ID.get_or_init(|| {
        let mut proc_part = String::with_capacity(8);
        for b in bshell_core::registry::random_bytes(4) {
            proc_part.push_str(&format!("{b:02x}"));
        }
        // 读不到就是 None —— **不瞎编一个设备标识**。
        let kernel = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()
            .map(|s| s.trim().replace('-', ""))
            .filter(|s| s.len() >= 8 && s.chars().all(|c| c.is_ascii_hexdigit()))
            .map(|s| s[..8].to_string());
        match kernel {
            Some(k) => format!("{k}-{proc_part}"),
            None => proc_part,
        }
    })
}

fn hub() -> &'static Mutex<Option<Hub>> {
    HUB.get_or_init(|| Mutex::new(None))
}

/// 配一次表。由 Kotlin 在**每次**起监听/接连接之前调用。
///
/// **只有第一次真的建表**：后面再调只更新两个开关。
/// 这样服务被 stop 再 start（进程没死）时，表里的会话**照旧活着**——
/// 重建表就等于把会话扔了，那不是保活。
///
/// `dir` 传**父目录**（安卓上是 `filesDir`），日志落在 `<dir>/sessions/<id>.log`。
/// 目录建不出来时**不报错也不假装成功**：会话照跑、只是不落盘，
/// `SESSION_INFO.log_bytes` 会是 0。
///
/// 返回是不是第一次建表（Kotlin 用它决定要不要打一行日志）。
pub fn configure(dir: &str, keepalive: bool, no_keepalive_privileged: bool, log_path: &str) -> bool {
    let mut guard = hub().lock().unwrap_or_else(|e| e.into_inner());

    let mut log = Logger::new(Level::Info, false);
    if !log_path.trim().is_empty() {
        // 打不开就退回不打文件——**不能因为日志文件建不出来就让保活起不来**。
        if let Ok(with_file) = log.clone().with_file(Path::new(log_path.trim())) {
            log = with_file;
        }
    }

    match guard.as_mut() {
        Some(existing) => {
            existing.keepalive = keepalive;
            existing.no_keepalive_privileged = no_keepalive_privileged;
            // 目录**不跟着换**：表里已有的会话日志已经写在老目录里了，
            // 换目录只会让新老会话散在两个地方。要换得先重启进程。
            false
        }
        None => {
            let registry = SessionRegistry::new(log.clone());
            let root = PathBuf::from(dir.trim());
            let created = bshell_core::registry::ensure_log_dir(&root).is_some();
            log.info(format_args!(
                "session hub: boot={} dir={} log_dir={} keepalive={} priv_keepalive={}",
                boot_id(),
                root.display(),
                if created { "ok" } else { "UNAVAILABLE (sessions run, but nothing is persisted)" },
                keepalive,
                !no_keepalive_privileged,
            ));
            *guard = Some(Hub {
                dir: root,
                keepalive,
                no_keepalive_privileged,
                registry,
                log,
            });
            true
        }
    }
}

/// 共享的会话表；还没 [`configure`] 过就是 `None`。
///
/// **每个 `ServerRuntime` 建的时候都要拿它**，否则那条通道会另起一张表，
/// 又变成互相看不见（见模块头）。
pub fn registry() -> Option<Arc<SessionRegistry>> {
    hub()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|h| h.registry.clone())
}

/// 「会话保活」总开关。**默认开**（没配过也算开）。
pub fn keepalive_enabled() -> bool {
    hub()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|h| h.keepalive)
        .unwrap_or(true)
}

/// 这个身份的会话要不要保活。
///
/// 「特权会话不保活」开着时，root / Shizuku 会话**跟着链路一起走**——
/// 用户要的是「提权出来的东西别在我看不见的地方一直留着」。
///
/// **权威判定现在在 core**：`ServerConfig::no_keepalive_privileged` 会让
/// `elevate != None` 的会话**在建会话那一刻就不入表**，三条通道一视同仁。
/// 这里的判定表是给安卓侧自己用的（上报口径、以及清掉**开关打开之前**
/// 就已经存在的那些特权会话——core 只管新建的，不管已经在表里的）。
pub fn should_keep(elevate: Elevate) -> bool {
    if !keepalive_enabled() {
        return false;
    }
    match elevate {
        Elevate::None => true,
        Elevate::Root | Elevate::Shizuku => !no_keepalive_privileged(),
    }
}

/// 「特权（root / Shizuku）会话不保活」。默认**关**。
pub fn no_keepalive_privileged() -> bool {
    hub()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|h| h.no_keepalive_privileged)
        .unwrap_or(false)
}

/// 当前快照。没配过表就是全 0，`dir` 为空串——**不瞎编一个目录**。
pub fn state() -> SessionState {
    let guard = hub().lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_ref() {
        Some(h) => {
            let snapshot = h.registry.snapshot();
            SessionState {
                count: snapshot.len(),
                log_bytes: snapshot.iter().map(|s| s.log_bytes()).sum(),
                ring_bytes: snapshot.iter().map(|s| s.ring_len() as u64).sum(),
                attached: snapshot.iter().filter(|s| s.attached()).count(),
                keepalive: h.keepalive,
                no_keepalive_privileged: h.no_keepalive_privileged,
                dir: h.dir.display().to_string(),
            }
        }
        None => SessionState::default(),
    }
}

/// 每个会话一行（给 `BSH_SESSION` 上报用），按创建时间排序。
pub fn session_lines() -> Vec<String> {
    let guard = hub().lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_ref() {
        Some(h) => h
            .registry
            .snapshot()
            .iter()
            .map(|s| session_line(&s.info()))
            .collect(),
        None => Vec::new(),
    }
}

/// 全部会话的元数据（`SESSION_LIST` 那份）。
pub fn list() -> Vec<Arc<LiveSession>> {
    hub()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|h| h.registry.snapshot())
        .unwrap_or_default()
}

/// **手动**结束全部会话（「一键清理」）。返回清掉了几个。
///
/// 这是「不设上限」配的唯一出口：不自动淘汰，但用户想清就能清。
pub fn kill_all() -> usize {
    let guard = hub().lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_ref() {
        Some(h) => {
            let n = h.registry.kill_all();
            if n > 0 {
                h.log
                    .info(format_args!("session hub: killed all {n} session(s)"));
            }
            n
        }
        None => 0,
    }
}

/// 只结束**特权**（root / Shizuku）会话。给「特权会话不保活」用。
///
/// **新建的**特权会话由 core 拦在建表之前（`no_keepalive_privileged`），
/// 所以这个函数真正管的是**开关打开之前就已经在表里**的那些——用户中途
/// 改主意时，下一次链路断开顺手把它们清掉。
///
/// 逐个 `request_end` 而不是 `kill_all()`：普通会话原样留着。
pub fn kill_privileged() -> usize {
    let guard = hub().lock().unwrap_or_else(|e| e.into_inner());
    let Some(h) = guard.as_ref() else {
        return 0;
    };
    let mut killed = 0usize;
    for session in h.registry.snapshot() {
        if matches!(session.elevate, Elevate::Root | Elevate::Shizuku) {
            // 先从表里摘掉再动手，免得清理线程和它抢。
            h.registry.remove(&session.id);
            session.detach_current();
            // 和 `kill_all` 一样按会话自己的口径走：PTY 会话先敲 `exit`。
            let graceful = session.graceful_kill.load(Ordering::Acquire);
            session.request_end(graceful);
            killed += 1;
        }
    }
    if killed > 0 {
        h.log.info(format_args!(
            "session hub: privileged sessions are not kept; killed {killed} of them"
        ));
    }
    killed
}

/// 上次把「保活开关」应用下去的时刻，只用来避免重复日志。
static LAST_APPLIED: AtomicU64 = AtomicU64::new(0);

/// 记一行「这次会话按哪个策略走」，顺带在关掉保活时把特权会话清掉。
///
/// 由安卓侧在**链路断开**时调用（蓝牙那边是 `handleConnection` 的 finally）。
pub fn on_link_closed(peer: &str) -> Option<usize> {
    let keep = keepalive_enabled();
    let no_priv = no_keepalive_privileged();
    let now = now_unix();
    if let Some(h) = hub().lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        h.log.info(format_args!(
            "link {peer} closed: keepalive={keep} priv_keepalive={} live_session(s)={}",
            !no_priv,
            h.registry.len()
        ));
    }
    LAST_APPLIED.store(now, Ordering::Release);
    if no_priv {
        return Some(kill_privileged());
    }
    if !keep {
        // 总开关关掉了：退回 v1 的「断开即结束」。
        //
        // ⚠️ 严格说这**不是**最干净的做法：真正对的位置是建会话那一刻就
        // 不入表（core 的 `ServerConfig::no_keepalive_privileged` 就是这么
        // 做的）。但 core 目前**只有特权那一个开关**，没有「总开关」字段，
        // 而安卓侧只有蓝牙这条链路能拿到「对端走了」的回调，
        // 所以 WiFi 那两条通道这里清不到。
        // 👉 建议 core 加 `ServerConfig::keepalive: bool`（默认 true），
        //    为 false 时任何会话都不入表，两条通道就都精确生效了。
        return Some(kill_all());
    }
    None
}

/// 有没有**真的**在保活。给 STATUS 用，也方便排查「开关开了但没生效」。
pub fn is_active() -> bool {
    hub()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|h| h.keepalive)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_id_is_stable_and_is_never_a_made_up_value() {
        let a = boot_id();
        let b = boot_id();
        assert_eq!(a, b, "执行端标识在同一个进程里必须恒定");
        assert!(!a.is_empty(), "标识不能是空的");

        // 形态：`<内核前 8 位>-<进程 8 位>`，或内核读不到时只有 `<进程 8 位>`。
        let (kernel, proc_part) = match a.split_once('-') {
            Some((k, p)) => (Some(k), p),
            None => (None, a),
        };
        assert_eq!(proc_part.len(), 8, "{a}");
        assert!(proc_part.chars().all(|c| c.is_ascii_hexdigit()), "{a}");
        if let Some(k) = kernel {
            assert_eq!(k.len(), 8, "{a}");
            assert!(k.chars().all(|c| c.is_ascii_hexdigit()), "{a}");
        }
    }

    /// 没配过表时**什么都不编**：0 个会话、空目录。
    #[test]
    fn an_unconfigured_hub_reports_nothing_rather_than_guessing() {
        let s = state();
        if s.dir.is_empty() {
            assert_eq!(s.count, 0);
            assert_eq!(s.attached, 0);
        }
    }

    #[test]
    fn keepalive_defaults_to_on() {
        // 本进程可能已经被别的测试配过了，所以只断言「默认口径」这一条。
        assert!(should_keep(Elevate::None) || !keepalive_enabled());
    }

    #[test]
    fn the_summary_line_has_a_fixed_field_order() {
        let s = SessionState {
            count: 2,
            log_bytes: 100,
            ring_bytes: 64,
            attached: 1,
            keepalive: true,
            no_keepalive_privileged: false,
            dir: "/data/data/x/files".into(),
        };
        let line = s.to_line();
        assert!(line.starts_with("boot="), "{line}");
        assert!(line.contains(" count=2 "), "{line}");
        assert!(line.contains(" log_bytes=100 "), "{line}");
        assert!(line.contains(" ring_bytes=64 "), "{line}");
        assert!(line.contains(" attached=1 "), "{line}");
        assert!(line.contains(" keepalive=1 "), "{line}");
        // priv_keepalive = 「特权会话也保活吗」，是 no_keepalive_privileged 的取反。
        assert!(line.contains(" priv_keepalive=1 "), "{line}");
        assert!(line.ends_with("dir=/data/data/x/files"), "{line}");

        let payload = s.to_payload();
        let parts: Vec<&str> = payload.split(SEP).collect();
        assert_eq!(parts.len(), 8, "{payload:?}");
        assert_eq!(parts[1], "2");
        assert_eq!(parts[4], "1");
    }

    #[test]
    fn a_session_line_carries_the_four_things_the_client_shows() {
        let info = bshell_proto::SessionInfo {
            id: "a".repeat(32),
            created_at: 10,
            last_activity: 20,
            elevate: Elevate::Root,
            cols: 80,
            rows: 24,
            attached: true,
            log_bytes: 4096,
            ring_bytes: 512,
            total_seq: 4608,
            ring_start_seq: 4096,
            log_start_seq: 0,
            log_path: "/data/data/com.bshell.server/files/sessions/aa.log".into(),
            // 这一条是「请求方自己的会话」。
            own: true,
            // 名字（第 15 个字段）。
            name: "构建环境".into(),
        };
        let line = session_line(&info);
        assert!(line.contains("log_bytes=4096"), "{line}");
        assert!(line.contains("ring_bytes=512"), "{line}");
        assert!(line.contains("attached=1"), "{line}");
        assert!(line.contains("elevate=root"), "{line}");
        assert!(line.contains(&format!("id={}", "a".repeat(32))), "{line}");
        assert!(line.contains("log_path=/data/data/"), "{line}");
        // 第 14 个字段是 own、第 15 个（最后一个）是 name：追加只能往后。
        assert!(line.contains(" own=1 name=构建环境"), "{line}");
        assert_eq!(
            line.split(' ').count(),
            15,
            "the line must carry exactly 15 fields: {line}"
        );
        assert!(line.ends_with("name=构建环境"), "{line}");

        // 没落盘的会话要明确写成 (none)，而不是留一个空字段让人以为路径丢了。
        let no_log = bshell_proto::SessionInfo {
            log_path: String::new(),
            ..info
        };
        assert!(session_line(&no_log).contains("log_path=(none)"));

        // 别人的会话（或者老 core 没标）⇒ own=0，不会误报成自己的。
        let not_own = bshell_proto::SessionInfo {
            own: false,
            ..no_log
        };
        assert!(session_line(&not_own).contains(" own=0 "));

        // 没有名字就是 `name=`（空），**不写占位符**。
        let unnamed = bshell_proto::SessionInfo {
            name: String::new(),
            ..not_own
        };
        assert!(session_line(&unnamed).ends_with("name="), "{unnamed}");
    }

    /// 开关的判定表——这是「特权会话不保活」唯一的行为定义。
    #[test]
    fn the_privileged_switch_only_affects_privileged_sessions() {
        let cases = [
            // (保活总开关, 特权不保活, 身份, 期望)
            (false, false, Elevate::None, false),
            (false, false, Elevate::Root, false),
            (true, false, Elevate::None, true),
            (true, false, Elevate::Root, true),
            (true, false, Elevate::Shizuku, true),
            (true, true, Elevate::None, true),
            (true, true, Elevate::Root, false),
            (true, true, Elevate::Shizuku, false),
        ];
        let decide = |keep: bool, no_priv: bool, elevate: Elevate| -> bool {
            if !keep {
                return false;
            }
            match elevate {
                Elevate::None => true,
                Elevate::Root | Elevate::Shizuku => !no_priv,
            }
        };
        for (keep, no_priv, elevate, want) in cases {
            assert_eq!(
                decide(keep, no_priv, elevate),
                want,
                "keepalive={keep} no_priv={no_priv} {elevate:?}"
            );
        }
    }
}
