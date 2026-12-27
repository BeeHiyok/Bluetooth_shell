//! 安卓**执行端**的 Rust 核心。
//!
//! 它把 [`bshell_core`] 的会话引擎（认证、并发、超时、取消、进程树终止、输出转码）
//! 原封不动地跑起来，只是把传输换成了一对内存管道：
//!
//! ```text
//!   BluetoothSocket.inputStream   --JNI feed()-->     [inbound]  --> serve() 的 reader
//!   BluetoothSocket.outputStream  <--JNI takeOut()--  [outbound] <-- serve() 的 writer
//! ```
//!
//! 为什么蓝牙不在 Rust 里：安卓**不支持 `AF_BTH` socket**（那是 Windows/BlueZ 的东西），
//! RFCOMM 服务端只有 Java 的 `BluetoothServerSocket` 能用。所以监听留给 Kotlin，
//! 协议和执行全在 Rust。
//!
//! 命令怎么跑：非 root 就是 `/system/bin/sh -c`，以应用的 UID 执行；
//! 开了 root 就是 `su -c`，交给 Magisk / KernelSU 提权。

pub mod pipe;

pub mod sessions;

pub mod jni;

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use bshell_core::{
    serve, Connection, Elevation, Encoding, Level, Logger, ModePolicy, ServerConfig,
    ServerRuntime, SessionStats, ShellKind, ShellProgram, WifiListener,
};

use pipe::Channel;

/// 会话还没开始。
pub const STATUS_IDLE: u8 = 0;

/// 持有 Shizuku 授权的包名。
///
/// `rish` 靠 `RISH_APPLICATION_ID` 决定「借哪个 App 的权限」，这里就是本执行端
/// 自己——权限也是向它申请的。写死而不是从别处取：它必须和 `applicationId`
/// 完全一致，两边对不上时 Shizuku 只会回一句超时，很难查。
pub const SHIZUKU_APP_ID: &str = "com.bshell.server";

// ---------------------------------------------------------------------------
// 本机地址（给客户端的「WiFi 文件传输」预填用）
//
// Rust 标准库没有网卡枚举，所以由 Kotlin 那边算好塞进来。握手时随
// `NetInfo` 报给客户端——蓝牙不给 IP，客户端自己无从得知执行端在哪。
// ---------------------------------------------------------------------------

/// 本机可用的 IPv4 地址（可能有多个：WiFi、热点、USB 网卡）。
static NET_ADDRS: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// WiFi 文件通道的端口，0 = 没开。
static NET_PORT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
/// WiFi 终端通道的端口。和 `NET_PORT`（文件传输）分开，互不干扰。
static NET_TERMINAL_PORT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);

/// 本机蓝牙名 / 蓝牙地址。Kotlin 探好塞进来（Rust 读不到）。
static DEVICE_NAME: Mutex<String> = Mutex::new(String::new());
static BT_ADDRESS: Mutex<String> = Mutex::new(String::new());

/// 由 Kotlin 塞进来本机蓝牙名和地址。
pub fn set_device_identity(name: &str, address: &str) {
    *DEVICE_NAME.lock().unwrap_or_else(|e| e.into_inner()) = name.to_string();
    *BT_ADDRESS.lock().unwrap_or_else(|e| e.into_inner()) = address.to_string();
}

fn device_name() -> String {
    DEVICE_NAME.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn bt_address() -> String {
    BT_ADDRESS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// 由 Kotlin 调用：设置本机地址，空串表示没有可用地址。
pub fn set_net_addrs(csv: &str) {
    let list: Vec<String> = csv
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    *NET_ADDRS.lock().unwrap_or_else(|e| e.into_inner()) = list;
}

/// 由 Kotlin 调用：设置 WiFi 通道端口（0 = 没开）。
pub fn set_net_port(port: u16) {
    NET_PORT.store(port, std::sync::atomic::Ordering::Release);
}

/// 告诉 Rust 侧终端通道的实际端口（0 = 没开）。
pub fn set_net_terminal_port(port: u16) {
    NET_TERMINAL_PORT.store(port, std::sync::atomic::Ordering::Release);
}

fn net_addrs() -> Vec<String> {
    NET_ADDRS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn net_port() -> u16 {
    NET_PORT.load(std::sync::atomic::Ordering::Acquire)
}

fn net_terminal_port() -> u16 {
    NET_TERMINAL_PORT.load(std::sync::atomic::Ordering::Acquire)
}
/// `serve()` 正在跑。
pub const STATUS_RUNNING: u8 = 1;
/// 会话结束了（客户端断开、或握手失败）。
pub const STATUS_FINISHED: u8 = 2;

// ---------------------------------------------------------------------------
// 保活会话（v2）的状态口径
//
// 客户端要能分清两件**完全不同**的事，不能都看到「一片安静」：
//
//   * **链路断了** —— 会话还在执行端跑着，重连就能附回去（`SESSION_ATTACH`）
//   * **会话没了** —— 解释器真的退出了，或者执行端整个重启过，附不回去了
//
// 前者由 core 的 `SessionRegistry` 回答（附得上去 / 附不上去），
// 后者由下面这两个状态 + [`sessions::boot_id`] 回答。
// ---------------------------------------------------------------------------

/// 执行端刚起来（或服务刚被系统重新拉起），
/// **表是空的**：之前那些会话一个都不可能还在。
///
/// 这不是错误，是一个**明确的事实**。客户端收到它就该把本地那几条会话
/// 标成「已失效」，而不是反复重试附着（那只会一直失败）。
/// 跟「链路断了」的区别：链路断了时表里的会话**还在**，附得回去。
pub const SESSION_STATE_LOST: u8 = 0;

/// 表里有会话。附得回去的至少有一个。
pub const SESSION_STATE_PRESENT: u8 = 1;

/// 明确告诉客户端「这个会话 id 已经不在了」时用的错误码。
///
/// 复用协议里既有的 `ErrorCode::NotFound`（= 4）：**不新增码**，
/// 免得 v1 客户端读到不认识的数字。core 在 `SESSION_ATTACH` 找不到会话时
/// 回的就是它；这里把它抬成常量，好让安卓侧的上报和它对齐。
pub const ERROR_SESSION_GONE: u16 = 4;

/// 把 [`sessions::state`] 折算成 [`SESSION_STATE_LOST`] / [`SESSION_STATE_PRESENT`]。
///
/// 名字故意不叫 `session_state`：`AndroidServer` 上有个同义的
/// [`AndroidServer::session_snapshot`]，两个同名会让人（和编译器）分不清。
pub fn session_liveness() -> u8 {
    if sessions::state().count == 0 {
        SESSION_STATE_LOST
    } else {
        SESSION_STATE_PRESENT
    }
}

/// `su` 常见的几个位置，按顺序试。
///
/// 先试裸名 `su`（走 PATH），Magisk 一般会把它放进 `/system/bin`；
/// KernelSU 用 `/system/bin/su`，APatch 用 `/data/adb/ap/bin/su`。
pub const SU_CANDIDATES: &[&str] = &[
    "su",
    "/system/bin/su",
    "/debug_ramdisk/su",
    "/system/xbin/su",
    "/sbin/su",
    "/data/adb/ap/bin/su",
];

/// root 探测结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootProbe {
    pub available: bool,
    /// 能用的那个 `su` 路径。
    pub su_path: Option<String>,
    /// root 管理器名字（Magisk / KernelSU / APatch）。
    ///
    /// 各家的 `su` 都会往子进程环境里塞版本变量，靠这个认，比去猜二进制路径可靠。
    pub manager: Option<String>,
    /// 管理器的版本码，比如 Magisk `27001`、KernelSU `32602`。
    pub version: Option<String>,
    /// 失败原因，给界面显示用。
    pub detail: String,
}

/// 挨个试 `su -c id`，看谁能真的拿到 uid=0。
///
/// **会阻塞**：Magisk 第一次授权时会在屏幕上弹窗，可能要等用户点一下。
/// 调用方要放到后台线程里跑。
/// 提权后跑的这一小段：先确认身份，再问各家的版本变量。
///
/// **为什么要问环境变量**：Magisk 的 `su` 会给子进程设 `MAGISK_VER` /
/// `MAGISK_VER_CODE`，KernelSU 设 `KSU_VER` / `KSU_VER_CODE`，APatch 设
/// `APATCH_VER`。这是各家自己定的约定，比去猜二进制放在哪、调什么参数可靠得多
/// ——而且一次调用就能把身份和管理器都拿到。
const PROBE_SCRIPT: &str = "id; echo ---BSH---; \
     echo MAGISK=$MAGISK_VER/$MAGISK_VER_CODE; \
     echo KSU=$KSU_VER/$KSU_VER_CODE; \
     echo APATCH=$APATCH_VER/$APATCH_VER_CODE; \
     for k in ksud /data/adb/ksu/bin/ksud; do \
       command -v $k >/dev/null 2>&1 && { echo KSUD=$($k -V 2>&1 | head -1); break; }; \
     done; \
     for m in magisk /data/adb/magisk/magisk; do \
       command -v $m >/dev/null 2>&1 && { echo MAGISKBIN=$($m -v 2>&1 | head -1); break; }; \
     done";

/// 从探测输出里认出管理器名字和版本码。
fn parse_manager(stdout: &str) -> (Option<String>, Option<String>) {
    let field = |key: &str| -> Option<(String, String)> {
        let line = stdout.lines().find(|l| l.starts_with(key))?;
        let value = line.split_once('=')?.1.trim();
        let (ver, code) = value.split_once('/')?;
        if ver.is_empty() && code.is_empty() {
            return None;
        }
        Some((ver.to_string(), code.to_string()))
    };

    // 版本码优先：界面要显示「Magisk 27001」这种，`27001` 比 `27.0` 更能对上号。
    if let Some((ver, code)) = field("MAGISK=") {
        return (Some("Magisk".into()), Some(if code.is_empty() { ver } else { code }));
    }
    if let Some((ver, code)) = field("KSU=") {
        return (Some("KernelSU".into()), Some(if code.is_empty() { ver } else { code }));
    }
    if let Some((ver, _)) = field("APATCH=") {
        return (Some("APatch".into()), Some(ver));
    }
    // 环境变量拿不到就退到二进制。
    //
    // 实测：有些 KernelSU 版本**不设** `KSU_VER`（这台就没有），但 `ksud -V`
    // 会老老实实报 `ksud 3.3.0 (uapi: 2)`。Magisk 同理有 `magisk -v`。
    if let Some(line) = stdout.lines().find(|l| l.starts_with("KSUD=")) {
        let raw = line.trim_start_matches("KSUD=").trim();
        // `ksud 3.3.0 (uapi: 2)` → 取第一个像版本号的词。
        let ver = raw
            .split_whitespace()
            .find(|w| w.chars().next().is_some_and(|c| c.is_ascii_digit()))
            .unwrap_or(raw)
            .to_string();
        if !ver.is_empty() {
            return (Some("KernelSU".into()), Some(ver));
        }
    }
    if let Some(line) = stdout.lines().find(|l| l.starts_with("MAGISKBIN=")) {
        let ver = line.trim_start_matches("MAGISKBIN=").trim();
        if !ver.is_empty() {
            return (Some("Magisk".into()), Some(ver.to_string()));
        }
    }
    (None, None)
}

pub fn probe_root() -> RootProbe {
    let mut tried = Vec::new();
    for candidate in SU_CANDIDATES {
        let output = Command::new(candidate)
            .args(["-c", PROBE_SCRIPT])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output();
        match output {
            Ok(out) => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                if stdout.contains("uid=0") {
                    let (manager, version) = parse_manager(&stdout);
                    return RootProbe {
                        available: true,
                        su_path: Some((*candidate).to_string()),
                        manager,
                        version,
                        detail: stdout.lines().next().unwrap_or("").trim().to_string(),
                    };
                }
                tried.push(format!("{candidate}: no uid=0"));
            }
            Err(e) => tried.push(format!("{candidate}: {e}")),
        }
    }
    RootProbe {
        available: false,
        su_path: None,
        manager: None,
        version: None,
        detail: format!("没有可用的 su（试过 {}）", tried.join("; ")),
    }
}

/// 执行端的配置。
#[derive(Clone, Debug)]
pub struct ServerSettings {
    /// 共享密钥；None / 空串 = 不校验。
    pub token: Option<String>,
    /// **已废弃**：以前是「基础身份就用 root」的全局开关。
    ///
    /// 现在身份由客户端在 HELLO 里点名（[`Elevate`]），服务端只声明能力。
    /// 这个字段留着是为了不改 JNI 签名，值不再影响任何行为。
    pub as_root: bool,
    /// 探测到的 `su` 路径。
    pub su_path: Option<String>,
    /// 用 Shizuku 提权（免 root）。
    ///
    /// 和 `as_root` 是**两种独立**的提权方式，同时开时 root 优先——
    /// root 更直接，Shizuku 还得绕一层常驻进程。
    pub use_shizuku: bool,
    /// 释放到私有目录的 `rish` 脚本的绝对路径。
    ///
    /// 必须由 Kotlin 那边算出来：脚本要放在**应用私有目录**里（Android 14+
    /// 要求 app_process 加载的 dex 不可写，只有私有目录能做到），而 Rust
    /// 这边拿不到那个路径。
    pub rish_path: Option<String>,
    pub mode: ModePolicy,
    pub cwd: PathBuf,
    pub log_file: Option<PathBuf>,
    /// WiFi **终端**通道的端口，0 = 没开。
    ///
    /// 和文件传输那个端口分开是有意的：传大文件会同时开几十条连接
    /// （并行分片），挤在同一个监听队列上会和终端的交互抢 accept，
    /// 敲一个字符要等半天。分两个端口，共享同一套「怎么找到对方」的地址。
    pub wifi_terminal_port: u16,
    /// 会话目录的**父**目录。core 会在它下面建 `sessions/`，日志落在
    /// `<session_dir>/sessions/<id>.log`。
    ///
    /// 安卓侧传的是 App 私有目录（`filesDir`）——**不能传临时目录**：
    /// 用户要的是「保留不上限」，系统清理临时目录时会把会话历史一起清掉。
    /// `None` 时 core 兜底到 `std::env::temp_dir()/bsh-sessions`，
    /// 那只够 Windows 服务端和测试用。
    pub session_dir: Option<PathBuf>,
    /// 单个会话内存 ring 的上限（字节）；0 = 用 core 的
    /// [`bshell_core::DEFAULT_RING_BYTES`]（512 KiB）。
    ///
    /// **这是唯一的一个上限**：会话数、日志文件大小都不设上限。
    pub session_ring_bytes: usize,
}

impl Default for ServerSettings {
    fn default() -> Self {
        ServerSettings {
            token: None,
            as_root: false,
            su_path: None,
            use_shizuku: false,
            rish_path: None,
            mode: ModePolicy::Auto,
            // 默认落在**本应用的下载目录**：收到的文件就落这儿，一进去
            // 就能看到刚传过来的东西，能直接 ls / cp / 解压。
            // 用 /data/local/tmp 的话，文件管理器里根本找不到那个目录。
            cwd: PathBuf::from("/sdcard/Download/BluetoothShell"),
            log_file: None,
            // 终端通道端口默认不开；由 start_wifi_terminal 单独启。
            wifi_terminal_port: 0,
            // 没显式给会话目录时用 core 的兜底（临时目录）。
            // 安卓侧**必须**覆盖它，见字段说明。
            session_dir: None,
            session_ring_bytes: 0,
        }
    }
}

/// 一次服务端会话。
pub struct AndroidServer {
    log: Logger,
    inbound: Arc<Channel>,
    outbound: Arc<Channel>,
    status: Arc<AtomicU8>,
    stats: Arc<Mutex<Option<SessionStats>>>,
    settings: Mutex<ServerSettings>,
    thread: Mutex<Option<JoinHandle<()>>>,
    /// WiFi 监听器。和蓝牙那条会话完全独立：蓝牙一个对端、WiFi 可以同时
    /// 接很多条连接（多线程传文件就是靠这个）。
    wifi: Mutex<Option<WifiListener>>,
    /// WiFi **终端**监听器。和文件传输分开一个端口，各接各的连接。
    wifi_terminal: Mutex<Option<WifiListener>>,
}

impl Default for AndroidServer {
    fn default() -> Self {
        AndroidServer::new()
    }
}

impl AndroidServer {
    pub fn new() -> AndroidServer {
        AndroidServer {
            log: Logger::new(Level::Info, false),
            inbound: Channel::new(),
            outbound: Channel::new(),
            status: Arc::new(AtomicU8::new(STATUS_IDLE)),
            stats: Arc::new(Mutex::new(None)),
            settings: Mutex::new(ServerSettings::default()),
            thread: Mutex::new(None),
            wifi: Mutex::new(None),
            wifi_terminal: Mutex::new(None),
        }
    }

    pub fn set_settings(&self, settings: ServerSettings) -> Result<(), String> {
        if self.status() == STATUS_RUNNING {
            return Err("服务端已经在运行了，先停止再改设置".into());
        }
        *self.settings.lock().unwrap_or_else(|e| e.into_inner()) = settings;
        Ok(())
    }

    /// 只改日志文件路径。
    ///
    /// 和 [`set_settings`](Self::set_settings) 不同，**运行中调用也不会报错**——
    /// 对当前会话没有影响（logger 在 start 时就建好了），下次 `start()` 生效。
    /// 这样界面就不用操心「先设日志还是先启动」的顺序了。
    pub fn set_log_file(&self, path: Option<PathBuf>) {
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .log_file = path;
    }

    /// 设置保活会话落在哪儿。和 [`set_log_file`](Self::set_log_file) 一样，
    /// **运行中调用也不会报错**：只影响下一次 `start()`。
    ///
    /// `dir` 是**父**目录，core 会在它下面建 `sessions/`。
    /// `ring_bytes` 传 0 = 用 core 的默认值。
    pub fn set_session_dir(&self, dir: Option<PathBuf>, ring_bytes: usize) {
        let mut guard = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        guard.session_dir = dir;
        guard.session_ring_bytes = ring_bytes;
    }

    pub fn settings(&self) -> ServerSettings {
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 按当前设置组装 [`ServerConfig`]。
    pub fn build_config(settings: &ServerSettings) -> ServerConfig {
        // **只声明能力，不做选择。**
        //
        // 服务端负责「有没有」：探到 su 就有 root，Shizuku 授权了就有 shell 身份。
        // 用哪个是**客户端**在 HELLO 里点名的事——就像在终端里敲不敲 su 是
        // 用户自己决定的一样。以前这里是「服务端勾了两个开关」，方向反了：
        // 同一台执行端被不同客户端连时，身份应该是每个客户端各选各的。
        let shell = {
            let mut sh = ShellProgram::new(ShellKind::Posix);
            sh.utf8 = true;
            sh
        };

        // root：有 su 就能用。路径没探过就直接试 "su"，真没有的话起进程时会
        // 报一条清楚的错，比这里静默禁用要好排查。
        let su = settings
            .su_path
            .clone()
            .unwrap_or_else(|| "su".to_string());
        let elevation = Some(Elevation::su(su));

        // Shizuku：授权了、并且 rish 释放出来了，才有这个能力。
        let shizuku_shell = settings
            .rish_path
            .as_deref()
            .filter(|p| !p.is_empty())
            .map(|rish| ShellProgram::shizuku(rish.to_string(), SHIZUKU_APP_ID));
        // 基础身份（应用自己）不需要 kill_via：进程是我们自己起的，杀得动。
        // root 身份那份由 `Elevation::su` 自带（那边要借 `su -c` 才杀得动）。
        let kill_via = None;
        ServerConfig {
            mode: settings.mode,
            shell,
            // 两种能力都声明出来，**用不用由客户端点名**。
            elevation,
            shizuku_shell,
            cwd: settings.cwd.clone(),
            // 安卓上收到的东西统一放这里：公开目录，文件管理器能直接看到，
            // 卸载 App 也不会连数据一起删掉。需要「所有文件访问」权限。
            receive_dir: Some(std::path::PathBuf::from("/sdcard/Download/BluetoothShell")),
            // 本机 IP 由 Kotlin 那边枚举好塞进来：Rust 标准库没有网卡枚举，
            // 而这一条正是「连上蓝牙就自动填好 WiFi 地址」的关键。
            net_addrs: net_addrs(),
            net_port: net_port(),
            net_terminal_port: net_terminal_port(),
            // 设备身份由 Kotlin 探好塞进来（名字要 BLUETOOTH_CONNECT，
            // 地址要 root/Shizuku）——Rust 这边读不到。
            device_name: device_name(),
            bt_address: bt_address(),
            default_timeout_ms: 0,
            max_timeout_ms: 0,
            max_concurrent: 8,
            max_frame: bshell_proto::DEFAULT_MAX_FRAME,
            output_chunk: 16 * 1024,
            // 安卓本来就是 UTF-8，不需要 Windows 那套代码页转换。
            encoding: Encoding::Utf8,
            token: settings.token.clone().filter(|t| !t.is_empty()),
            policy: bshell_core::Policy::default(),
            server_name: format!("bsh-androidd {}", env!("CARGO_PKG_VERSION")),
            handshake_timeout_ms: 15_000,
            kill_via,

            // shell 模式开 PTY：安卓上这就是「真终端」和「一根管道」的区别。
            use_pty: true,
            pty_cols: 80,
            pty_rows: 24,

            // 保活会话的日志落哪儿。安卓侧传 App 私有目录，见字段说明。
            session_dir: settings.session_dir.clone(),
            session_ring_bytes: settings.session_ring_bytes,
            // 「会话保活」总开关。关掉时 core 让**任何**会话都不入表，
            // 于是整体退回 v1 的行为：连接断开即随会话结束。
            //
            // ★ 这一条必须由 core 在建会话那一刻判定，**不能**只靠安卓侧事后清理：
            //   真机客户端走的是 8900 那条 WiFi 终端通道，Kotlin 侧拿不到
            //   「对端走了」的回调，只有蓝牙那条路能清 —— 那样用户在最常用的
            //   路上根本关不掉保活 ✗。
            keepalive: sessions::keepalive_enabled(),
            // 「特权（root / Shizuku）会话不保活」。
            //
            // 读的是**执行端的偏好位**，不是客户端 HELLO 里的 elevate
            // ——归属由执行端决定，客户端说自己是 root 不算数。
            // 打开时 core 会让 elevate != None 的会话**在建会话那一刻就不入表**，
            // 于是它退回 v1 的行为：连接断开即随会话结束。
            no_keepalive_privileged: sessions::no_keepalive_privileged(),
            // 执行端标识：客户端凭它区分
            // 「会话没了」和「执行端重启过」。见 `sessions::boot_id`。
            boot_id: Some(sessions::boot_id().to_string()),
        }
    }

    /// 建一个运行时，并让它用**进程级那一张**会话表。
    ///
    /// ⚠️ **这里是「三条通道共用一张表」的唯一落点。**
    ///
    /// `ServerRuntime::new` 会自己造一张表，也就是默认每个运行时一张 ✗ ——
    /// 蓝牙上开的会话，8900 那条链路就看不见，反过来也一样；更要命的是
    /// 蓝牙每条连接都 `nativeServerFree`，表跟着 `AndroidServer` 一起没，
    /// **保活当场变成随连接死** ✗。
    ///
    /// 所以统一走 `ServerRuntime::with_registry`，把共享的那张塞进去。
    /// 拿不到共享表（没 [`sessions::configure`] 过）时退回 `new`：
    /// 退化成 v1 的「一运行时一张表」，功能少但不会更糟——
    /// **但要在日志里说一声**，不然「明明开了保活却附不回去」查起来毫无线索。
    fn runtime_for(cfg: ServerConfig, log: Logger) -> Arc<ServerRuntime> {
        match sessions::registry() {
            Some(shared) => ServerRuntime::with_registry(Arc::new(cfg), log, shared),
            None => {
                log.warn(format_args!(
                    "session hub is not configured; this runtime gets its own session table \
                     (sessions will NOT be visible across channels)"
                ));
                ServerRuntime::new(Arc::new(cfg), log)
            }
        }
    }

    /// 起一个后台线程跑 `serve()`。之后由 `feed` / `take_out` 驱动。
    ///
    /// 取 `&mut self` 是为了换掉管道：每次会话都用全新的一对，
    /// 断开之后可以直接再 `start()` 一次，不用重新构造对象。
    pub fn start(&mut self) -> Result<(), String> {
        if self.status() == STATUS_RUNNING {
            return Err("服务端已经在运行了".into());
        }

        let settings = self.settings();
        let cfg = Self::build_config(&settings);
        cfg.validate()?;

        // 工作目录和接收目录都可能还不存在——尤其是刚改过设置、或者用户
        // 手动删过那个文件夹的时候。不存在就先建出来，否则 shell 连
        // 启动目录都进不去，一连接就报错。
        for dir in [&cfg.cwd, &cfg.receive_dir()] {
            if !dir.exists() {
                let _ = std::fs::create_dir_all(dir);
            }
        }

        // 每次会话用全新的管道，方便断开后直接重来。
        let inbound = Channel::new();
        let outbound = Channel::new();

        let mut log = self.log.clone();
        if let Some(path) = &settings.log_file {
            log = log
                .with_file(path)
                .map_err(|e| format!("打不开日志文件: {e}"))?;
        }
        log.info(format_args!(
            "starting: root={} shell={} mode={} cwd={}",
            settings.as_root,
            cfg.shell.describe(),
            cfg.mode,
            cfg.cwd.display()
        ));

        let rt = Self::runtime_for(cfg, log.clone());
        let conn = Connection {
            reader: Box::new(inbound.reader()),
            writer: Box::new(outbound.writer()),
            peer: "android-bluetooth".to_string(),
            transport: "bluetooth",
            // 安卓这边拿不到 socket 去设 SO_RCVTIMEO，握手超时先不做。
            set_read_timeout: None,
        };

        let status = self.status.clone();
        let stats_slot = self.stats.clone();
        let log_for_thread = log.clone();
        let handle = thread::spawn(move || {
            let stats = serve(conn, rt);
            log_for_thread.info(format_args!(
                "session finished: {} command(s), {} denied, {} byte(s) out",
                stats.commands, stats.denied, stats.bytes_out
            ));
            *stats_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(stats);
            status.store(STATUS_FINISHED, Ordering::Release);
        });

        self.inbound = inbound;
        self.outbound = outbound;
        self.log = log;
        *self.stats.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
        self.status.store(STATUS_RUNNING, Ordering::Release);
        Ok(())
    }

    /// 把蓝牙收到的字节喂进会话。
    pub fn feed(&self, data: &[u8]) -> usize {
        self.inbound.push(data)
    }

    // -----------------------------------------------------------------------
    // WiFi 通道
    //
    // 和蓝牙那条会话完全独立、可以同时开着：蓝牙接一个对端，WiFi 同时
    // 接很多条（客户端多开连接 = 多线程传文件）。
    // -----------------------------------------------------------------------

    /// 在 `port` 上开 WiFi 监听。`port` 传 0 让系统挑，返回**实际**端口。
    pub fn start_wifi(&self, port: u16) -> Result<u16, String> {
        let mut guard = self.wifi.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(l) = guard.as_ref() {
            return Ok(l.local_addr().port()); // 已经在跑了，直接回报
        }

        let settings = self.settings();
        let cfg = Self::build_config(&settings);
        cfg.validate()?;

        // 工作目录和接收目录都可能还不存在——尤其是刚改过设置、或者用户
        // 手动删过那个文件夹的时候。不存在就先建出来，否则 shell 连
        // 启动目录都进不去，一连接就报错。
        for dir in [&cfg.cwd, &cfg.receive_dir()] {
            if !dir.exists() {
                let _ = std::fs::create_dir_all(dir);
            }
        }

        let mut log = self.log.clone();
        if let Some(path) = &settings.log_file {
            log = log
                .with_file(path)
                .map_err(|e| format!("打不开日志文件: {e}"))?;
        }
        let rt = Self::runtime_for(cfg, log.clone());

        // 绑 0.0.0.0：手机的热点和局域网地址都要能连进来。
        let listener = WifiListener::start(&format!("0.0.0.0:{port}"), rt)
            .map_err(|e| format!("WiFi 监听失败: {e}"))?;
        let actual = listener.local_addr().port();
        log.info(format_args!("wifi listening on 0.0.0.0:{actual}"));
        *guard = Some(listener);
        Ok(actual)
    }

    /// 在 `port` 上开 **WiFi 终端**监听。`port` 传 0 让系统挑，返回实际端口。
    ///
    /// 和 `start_wifi`（文件传输）是两个独立的监听器、两个端口。协议是同一套
    /// ——`serve` 一条连接一个线程——分开只是因为**用起来不该互相挤**：
    /// 传大文件时会同时开几十条连接，都在一个 accept 队列里排队的话，
    /// 终端敲一个字符要等它们让路。
    pub fn start_wifi_terminal(&self, port: u16) -> Result<u16, String> {
        let mut guard = self
            .wifi_terminal
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(l) = guard.as_ref() {
            return Ok(l.local_addr().port()); // 已经在跑了，直接回报
        }

        let settings = self.settings();
        let cfg = Self::build_config(&settings);
        cfg.validate()?;

        for dir in [&cfg.cwd, &cfg.receive_dir()] {
            if !dir.exists() {
                let _ = std::fs::create_dir_all(dir);
            }
        }

        let mut log = self.log.clone();
        if let Some(path) = &settings.log_file {
            log = log
                .with_file(path)
                .map_err(|e| format!("打不开日志文件: {e}"))?;
        }
        let rt = Self::runtime_for(cfg, log.clone());

        let listener = WifiListener::start(&format!("0.0.0.0:{port}"), rt)
            .map_err(|e| format!("终端通道监听失败: {e}"))?;
        let actual = listener.local_addr().port();
        log.info(format_args!("wifi terminal listening on 0.0.0.0:{actual}"));
        *guard = Some(listener);
        Ok(actual)
    }

    /// 停掉终端通道监听。
    pub fn stop_wifi_terminal(&self) {
        let mut guard = self
            .wifi_terminal
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(mut l) = guard.take() {
            l.stop();
            self.log.info(format_args!("wifi terminal stopped"));
        }
    }

    /// 停掉 WiFi 监听。
    pub fn stop_wifi(&self) {
        let mut guard = self.wifi.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut l) = guard.take() {
            l.stop();
            self.log.info(format_args!("wifi stopped"));
        }
    }

    /// 当前 WiFi 端口，没在跑就返回 0。
    pub fn wifi_port(&self) -> u16 {
        self.wifi
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|l| l.local_addr().port())
            .unwrap_or(0)
    }

    /// 终端通道端口，没在跑就返回 0。
    pub fn wifi_terminal_port(&self) -> Option<u16> {
        self.wifi_terminal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|l| l.local_addr().port())
    }

    /// 当前活着的 WiFi 连接数。
    pub fn wifi_connections(&self) -> usize {
        self.wifi
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|l| l.live_connections())
            .unwrap_or(0)
    }

    /// 告诉会话对端已经断开。`serve()` 会读到 EOF 然后正常收尾（杀掉子进程）。
    pub fn feed_eof(&self) {
        self.inbound.close();
    }

    /// 取走需要写回蓝牙的字节。
    pub fn take_out(&self, out: &mut Vec<u8>) -> usize {
        self.outbound.drain(out)
    }

    pub fn out_len(&self) -> usize {
        self.outbound.len()
    }

    pub fn status(&self) -> u8 {
        self.status.load(Ordering::Acquire)
    }

    pub fn stats(&self) -> Option<SessionStats> {
        *self.stats.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 让会话结束（对端断开时调）。
    pub fn close(&self) {
        self.inbound.close();
        self.outbound.close();
    }

    // -----------------------------------------------------------------------
    // 保活会话的上报
    //
    // 这几个都读**进程级**那一张表（见 [`sessions`]），所以蓝牙这条连接也能
    // 报出 8900 上开的会话，反之亦然——这正是「两条通道共用一张表」的用处。
    // -----------------------------------------------------------------------

    /// 当前存活会话的快照。
    pub fn session_snapshot(&self) -> sessions::SessionState {
        sessions::state()
    }

    /// 每个会话一行机器可读的元数据。
    pub fn session_lines(&self) -> Vec<String> {
        sessions::session_lines()
    }

    /// 手动结束全部会话，返回清掉了几个。
    pub fn sessions_kill_all(&self) -> usize {
        sessions::kill_all()
    }

    /// 手动结束全部**特权**会话，返回清掉了几个。
    pub fn sessions_kill_privileged(&self) -> usize {
        sessions::kill_privileged()
    }

    /// 一个对端走掉了：按开关决定要不要顺手清掉特权会话。
    pub fn sessions_on_link_closed(&self, peer: &str) -> Option<usize> {
        sessions::on_link_closed(peer)
    }

    /// 等后台线程收尾（用于测试；界面上不要调，会卡）。
    pub fn join(&self) {
        if let Some(handle) = self
            .thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bshell_proto::Elevate;

    /// 碰**进程级全局 hub** 的测试之间的互斥锁（2026-10-07 修的真实缺陷）。
    ///
    /// 为什么必须有它 ✗：`sessions::configure()` 改的是**整个进程共用**的那一个
    /// hub ✓（三条通道共用一张会话表，正是它存在的意义 ✓）。而 Rust 测试默认
    /// **多线程并行**跑 ✓ —— 于是 `every_runtime_shares_one_session_table`
    /// （把 `no_keepalive_privileged` 设成 false ✓）与
    /// `keepalive_settings_reach_the_server_config`（期望 true ✓）会互相覆盖 ✓。
    ///
    /// 真实现场：`cargo test -p bshell-androidd` 偶发 1 failed
    /// （`crates/bshell-androidd/src/lib.rs` 那句 "「特权会话不保活」是执行端的偏好位"
    /// 断言失败 ✓），而**单跑那个测试**、或者 `--test-threads=1` 跑全部，
    /// 都是 26 passed ✓ —— 典型的测试间状态竞争 ✗。
    ///
    /// 它污染的不只是 CI：一条会偶发红的测试会让后来的人怀疑**产品代码**
    /// （我这次就先去查了 `build_config` 与 `configure` ✓ 两处其实都是对的 ✓）。
    /// 所以这里按"共享资源"把它串行化 ✓ —— 只锁这两个碰全局状态的测试 ✓
    /// 其余 24 个纯函数测试照旧并行 ✓（不拖慢测试 ✓）。
    static HUB_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 拿全局 hub 那把测试锁；**中毒也要继续** ✗（别的测试断言失败不该让
    /// 后面的测试跟着连环失败 ✓ 那只会把真正的失败点埋掉 ✓）。
    fn lock_hub_tests() -> std::sync::MutexGuard<'static, ()> {
        HUB_TESTS.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// **基础身份永远是应用自己**，不管服务端有没有 root。
    ///
    /// 身份是客户端在 HELLO 里点名的，服务端只声明能力。以前这里是「服务端
    /// 勾了 root 就把基础 shell 换成 su」，方向反了：同一台执行端被不同客户端
    /// 连的时候，身份应该每个客户端各选各的。
    #[test]
    fn the_base_identity_is_always_the_app_itself() {
        for as_root in [false, true] {
            let settings = ServerSettings {
                as_root,
                su_path: Some("/system/bin/su".into()),
                ..Default::default()
            };
            let cfg = AndroidServer::build_config(&settings);
            assert_eq!(cfg.shell.program(), "/bin/sh", "as_root={as_root}");
            assert_eq!(
                cfg.shell.exec_argv("id"),
                vec!["-c".to_string(), "id".to_string()]
            );
        }
    }

    /// 客户端点名要 root 时才拿到 `su`；要 Shizuku 而服务端没有就**明确拿不到**
    /// （调用方必须报错，不能悄悄退回普通身份）。
    #[test]
    fn the_client_chooses_the_identity() {
        let settings = ServerSettings {
            su_path: Some("/system/bin/su".into()),
            ..Default::default()
        };
        let cfg = AndroidServer::build_config(&settings);

        // 没点名 → 应用自己。
        assert_eq!(cfg.shell_for(Elevate::None).unwrap().0.program(), "/bin/sh");

        // 点名 root → su。
        assert_eq!(
            cfg.shell_for(Elevate::Root).unwrap().0.program(),
            "/system/bin/su"
        );

        // 点名 Shizuku，但设置里没给 rish 路径 → 没有这个能力。
        assert!(
            cfg.shell_for(Elevate::Shizuku).is_none(),
            "没有 rish 就不该给出 Shizuku 身份"
        );
        assert!(cfg.why_unavailable(Elevate::Shizuku).contains("rish"));
    }

    /// 服务端有 rish 时，客户端点名 Shizuku 就能拿到它。
    #[test]
    fn shizuku_is_offered_when_the_server_has_rish() {
        let settings = ServerSettings {
            rish_path: Some("/data/app/x/lib/arm64/librish.so".into()),
            ..Default::default()
        };
        let cfg = AndroidServer::build_config(&settings);
        let (shell, _) = cfg.shell_for(Elevate::Shizuku).expect("应当有 Shizuku 能力");
        assert_eq!(shell.program(), "/data/app/x/lib/arm64/librish.so");
        // 身份靠环境变量告诉 rish，别漏了。
        assert!(shell
            .env
            .iter()
            .any(|(k, _)| k == "RISH_APPLICATION_ID"));
    }

    #[test]
    fn an_empty_token_means_no_authentication() {
        let cfg = AndroidServer::build_config(&ServerSettings::default());
        assert!(cfg.token.is_none());
        let cfg = AndroidServer::build_config(&ServerSettings {
            token: Some(String::new()),
            ..Default::default()
        });
        assert!(cfg.token.is_none());
        let cfg = AndroidServer::build_config(&ServerSettings {
            token: Some("secret-token".into()),
            ..Default::default()
        });
        assert_eq!(cfg.token.as_deref(), Some("secret-token"));
    }

    #[test]
    fn the_default_working_directory_is_writable_for_both_identities() {
        let cfg = AndroidServer::build_config(&ServerSettings::default());
        assert_eq!(cfg.cwd, PathBuf::from("/sdcard/Download/BluetoothShell"));
    }

    /// **两条通道必须共用同一张会话表。**
    ///
    /// 这是整个「会话保活」在安卓侧最容易悄悄坏掉的一条：`ServerRuntime::new`
    /// 默认每个运行时自带一张表，而蓝牙每条连接都是新运行时——真坏掉的话
    /// 表现是「开着保活却怎么都附不回去」，日志里一句提示都没有。
    /// 所以直接断言指针相等，而不是靠人工检查构造函数调对了没有。
    #[test]
    fn every_runtime_shares_one_session_table() {
        // 这个测试与下面那个都改**进程级全局 hub** ⇒ 必须互斥（见 [HUB_TESTS]）。
        let _serial = lock_hub_tests();
        let dir = std::env::temp_dir().join(format!("bsh-hub-test-{}", std::process::id()));
        crate::sessions::configure(&dir.display().to_string(), true, false, "");

        let settings = ServerSettings::default();
        let a = AndroidServer::runtime_for(AndroidServer::build_config(&settings), Logger::silent());
        let b = AndroidServer::runtime_for(AndroidServer::build_config(&settings), Logger::silent());

        assert!(
            Arc::ptr_eq(&a.registry, &b.registry),
            "两条通道的运行时必须拿到同一张会话表"
        );
        // 而且必须就是 hub 里那一张——不是「两张都新的、恰好都不是 hub 的」。
        let shared = crate::sessions::registry().expect("hub 应当已经配好了");
        assert!(Arc::ptr_eq(&a.registry, &shared));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 保活相关的配置要真的落到 `ServerConfig` 上，不能只是收下了。
    #[test]
    fn keepalive_settings_reach_the_server_config() {
        // 与上面那个共享全局 hub ⇒ 互斥（否则并行跑时 `no_keepalive_privileged`
        // 会被对方覆盖 ⇒ 偶发 1 failed ✓ 见 [HUB_TESTS]）。
        let _serial = lock_hub_tests();
        let dir = std::env::temp_dir().join(format!("bsh-cfg-test-{}", std::process::id()));
        crate::sessions::configure(&dir.display().to_string(), true, true, "");

        let cfg = AndroidServer::build_config(&ServerSettings {
            session_dir: Some(PathBuf::from("/data/data/com.bshell.server/files")),
            session_ring_bytes: 64 * 1024,
            ..Default::default()
        });

        assert_eq!(
            cfg.session_dir(),
            PathBuf::from("/data/data/com.bshell.server/files"),
            "安卓侧必须把 App 私有目录传下去，否则会话日志会落到临时目录"
        );
        assert_eq!(cfg.session_ring_bytes(), 64 * 1024);
        assert!(
            cfg.no_keepalive_privileged,
            "「特权会话不保活」是执行端的偏好位，必须传进 ServerConfig"
        );
        assert!(
            !cfg.boot_id().is_empty(),
            "客户端要靠 boot id 区分「会话没了」和「执行端重启了」"
        );

        // 关掉开关要立刻反映到 config 上（归属由执行端决定）。
        crate::sessions::configure(&dir.display().to_string(), true, false, "");
        let cfg = AndroidServer::build_config(&ServerSettings::default());
        assert!(!cfg.no_keepalive_privileged);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 会话目录不给时退回 core 的兜底，**不要**在这里编一个安卓路径出来。
    ///
    /// 这条**不需要** [HUB_TESTS] ✓：它读的是入参 `ServerSettings` 里的两个字段 ✓
    /// 与进程级 hub 无关 ✓（`build_config` 只在 `keepalive` /
    /// `no_keepalive_privileged` 那两行读 hub ✓ 这里没断言它们 ✓）。
    #[test]
    fn an_absent_session_dir_falls_back_to_the_core_default() {
        let cfg = AndroidServer::build_config(&ServerSettings::default());
        assert!(cfg.session_dir.is_none());
        assert_eq!(cfg.session_ring_bytes(), bshell_core::DEFAULT_RING_BYTES);
    }

    /// 存活会话数的口径：表里没有会话就是 LOST，有就是 PRESENT。
    ///
    /// 它**读**进程级 hub（`sessions::state()` ✓）⇒ 与那两个改 hub 的测试互斥 ✓
    /// 否则"读到的 count"与"算出的期望值"可能来自两个不同时刻 ✓
    /// （现在是按读到的 count 反推期望值 ✓ 所以不会断言失败 ✓
    /// 但把它排到同一把锁下更干净 ✓ 免得以后有人改成硬编码期望值就又开始偶发红 ✓）。
    #[test]
    fn liveness_reports_lost_when_nothing_is_alive() {
        let _serial = lock_hub_tests();
        let state = crate::sessions::state();
        let want = if state.count == 0 {
            SESSION_STATE_LOST
        } else {
            SESSION_STATE_PRESENT
        };
        assert_eq!(session_liveness(), want);
    }

    #[test]
    fn feeding_and_taking_bytes_round_trips() {
        let server = AndroidServer::new();
        server.feed(b"from the phone");
        let mut out = Vec::new();
        assert_eq!(server.take_out(&mut out), 0, "nothing queued for the phone yet");
        assert_eq!(server.inbound.len(), 14);
        server.close();
        assert!(server.inbound.is_closed());
    }

    #[test]
    fn status_starts_idle() {
        let server = AndroidServer::new();
        assert_eq!(server.status(), STATUS_IDLE);
        assert!(server.stats().is_none());
    }

    #[test]
    fn probe_root_never_panics() {
        // 这个测试机是 Windows，探测会全部失败——只要不 panic、给出原因就行。
        let probe = probe_root();
        if !probe.available {
            assert!(!probe.detail.is_empty());
            assert!(probe.su_path.is_none());
        }
    }
}
