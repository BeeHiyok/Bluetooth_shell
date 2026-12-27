//! `bsh-server` — the Windows execution end.
//!
//! Listens for shell commands over Bluetooth RFCOMM/SPP (or TCP, for testing and
//! for machines without a radio) and runs them locally.

#[cfg(windows)]
use bshell_core::win::bt;

use std::io;
use std::net::{TcpListener, ToSocketAddrs};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bshell_core::tcp::connection_from_stream;
use bshell_core::{
    serve, Encoding, Level, Logger, ModePolicy, Policy, ServerConfig, ServerRuntime, ShellKind,
    ShellProgram,
};
use bshell_proto::DEFAULT_MAX_FRAME;

/// Serial Port Profile. Android's `createRfcommSocketToServiceRecord` looks for
/// exactly this UUID, and Windows advertises it as a serial port service.
const DEFAULT_SERVICE_UUID: &str = bshell_proto::SPP_UUID;

const VERSION: &str = env!("CARGO_PKG_VERSION");

// ---------------------------------------------------------------------------
// options
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TransportKind {
    Bluetooth,
    Tcp,
}

#[derive(Debug)]
struct Options {
    transport: TransportKind,
    tcp_addr: String,
    uuid: String,
    service_name: String,
    channel: u32,
    advertise: bool,
    bt_authenticate: bool,
    bt_encrypt: bool,
    backlog: i32,
    bt_self_test: bool,

    mode: ModePolicy,
    shell_kind: ShellKind,
    shell_path: Option<String>,
    utf8: bool,
    cwd: PathBuf,
    default_timeout_ms: u32,
    max_timeout_ms: u32,
    max_concurrent: usize,
    encoding: Encoding,

    token: Option<String>,
    deny: Vec<String>,
    deny_preset: bool,

    max_frame: u32,
    handshake_timeout_ms: u64,
    once: bool,
    max_connections: usize,

    log_file: Option<PathBuf>,
    log_level: Level,

    /// 会话目录：保活会话的日志落在它下面的 `sessions/<id>.log`。
    ///
    /// **这里绝不允许是 `None`** ✗ —— core 的兜底是
    /// `std::env::temp_dir()/bsh-sessions`，而临时目录会被系统清理；
    /// 用户明确要的是「会话日志保留不上限」。所以要么用 `--sessions` 给的，
    /// 要么用 [`default_session_dir`]（自己数据目录下），两者都是**固定**位置。
    session_dir: PathBuf,
    /// 单个会话内存环形缓冲的上限（字节）。0 = 用 core 的默认值。
    session_ring_bytes: usize,
    /// 「特权会话（root / Shizuku）不保活」。Windows 命令行服务端没有提权通道，
    /// 这个位在这里**没有实际影响**，保持默认 false（如实反映"不特殊对待"）。
    no_keepalive_privileged: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            transport: if cfg!(windows) {
                TransportKind::Bluetooth
            } else {
                TransportKind::Tcp
            },
            tcp_addr: "127.0.0.1:8765".to_string(),
            uuid: DEFAULT_SERVICE_UUID.to_string(),
            service_name: bshell_proto::DEFAULT_SERVICE_NAME.to_string(),
            channel: 0,
            advertise: true,
            bt_authenticate: true,
            bt_encrypt: false,
            backlog: 8,
            bt_self_test: false,

            mode: ModePolicy::default(),
            shell_kind: ShellKind::host_default(),
            shell_path: None,
            utf8: true,
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            default_timeout_ms: 0,
            max_timeout_ms: 0,
            max_concurrent: 8,
            encoding: Encoding::Auto,

            token: None,
            deny: Vec::new(),
            deny_preset: false,

            max_frame: DEFAULT_MAX_FRAME,
            handshake_timeout_ms: 15_000,
            once: false,
            max_connections: 0,

            log_file: None,
            log_level: Level::Info,

            session_dir: default_session_dir(),
            // 0 = 用 core 的 `DEFAULT_RING_BYTES`（512 KiB）。
            // 只有这条**一个上限**：会话数量和日志文件大小都按用户要求不设上限。
            session_ring_bytes: 0,
            no_keepalive_privileged: false,
        }
    }
}

/// 桌面服务端默认把会话日志放在哪儿。
///
/// **为什么不交给 core 兜底**：core 的兜底是 `temp_dir()/bsh-sessions`，
/// 而临时目录会被系统（清理工具、重启策略）当垃圾清掉——用户要的是
/// 「会话日志保留不上限」，丢了就找不回来。
///
/// 优先 `<exe 所在目录>/bsh-sessions`：这是**绿色版/便携**的语义——
/// 整个安装目录拷走，历史会话跟着走，和 Windows 上跑服务端的直觉一致。
/// 拿不到 exe 路径（理论上不会有）才退回「每个用户自己的数据目录」。
///
/// 注意这是**会话目录**，不是 `sessions` 子目录：core 会在它下面再建一层
/// `sessions/`，多套一层的话客户端按 `SESSION_INFO.log_path` 打不开文件。
fn default_session_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.join("bsh-sessions");
        }
    }
    match std::env::var_os("LOCALAPPDATA") {
        Some(base) => PathBuf::from(base).join("bshell").join("sessions"),
        None => std::env::temp_dir().join("bsh-sessions"),
    }
}

const HELP: &str = "\
bsh-server — run shell commands sent over Bluetooth (or TCP)

USAGE:
    bsh-server [OPTIONS]

TRANSPORT
    --transport <bt|tcp>     bluetooth (default on Windows) or tcp
    --tcp-addr <addr:port>   TCP listen address (default 127.0.0.1:8765)
    --uuid <guid>            service class UUID (default: Serial Port Profile)
    --service-name <text>    SDP service name shown to remote devices
    --channel <auto|1-30>    pin a specific RFCOMM channel instead of auto
    --no-sdp                 do not publish an SDP record (then the client must
                             know the RFCOMM channel)
    --bt-open                do NOT require an authenticated (paired) device
    --bt-encrypt             require an encrypted link
    --backlog <n>            listen backlog (default 8)
    --bt-self-test           bind the RFCOMM socket, publish the SDP record,
                             then query it back from the local radio and exit.
                             This proves the service is really discoverable.

EXECUTION
    --mode <auto|exec|shell>
                             auto (default): grant whatever the client asks for
                             exec: force one process per command, exit codes included
                             shell: force one persistent interpreter, state preserved
    --shell <kind>           cmd | powershell | pwsh | sh (default: cmd on Windows)
    --shell-path <exe>       override the interpreter executable
    --cwd <dir>              working directory for every command
    --encoding <how>         auto | utf8 | keep | oem | ansi | cpNNN
                             auto (default) forwards UTF-8 and transcodes the
                             rest (e.g. GBK from cmd) into UTF-8
    --no-utf8                do not try to switch the child console to UTF-8
    --timeout-ms <n>         default per-command timeout, 0 = none
    --max-timeout-ms <n>     ceiling for a client requested timeout, 0 = none
    --max-concurrent <n>     commands running at once per connection (default 8)

SECURITY
    --token <secret>         shared secret; a random one is generated and
                             printed when this option is omitted
    --no-auth                accept any client (DANGEROUS, testing only)
    --deny <substring>       refuse commands containing this text (repeatable)
    --deny-preset dangerous  also refuse a curated list of destructive commands

SERVER
    --max-frame <bytes>      largest accepted frame payload (default 1048576)
    --handshake-timeout-ms <n>  how long a new connection may take to say HELLO
    --once                   serve exactly one connection then exit
    --max-connections <n>    exit after n connections (0 = unlimited)
    --log <file>             append a log file
    --log-level <level>      error | warn | info | debug | trace (default info)
    -h, --help               show this help
    -V, --version            show the version

SESSION KEEP-ALIVE (protocol v2)
    --sessions <dir>         where kept-alive sessions write their logs
                             (default: <exe dir>\\bsh-sessions). The logs live in
                             <dir>\\sessions\\<id>.log and are NOT capped — they
                             are kept until the user clears them, so pick a
                             directory that is not the system temp folder.
    --session-ring-bytes <n> in-memory replay window per session
                             (default 524288; this is the only cap)
    --no-keepalive-privileged  do not keep privileged sessions alive. This
                             command line server has no privilege escalation
                             path, so the flag currently changes nothing.

STOPPING: press Ctrl+C. The SDP service record disappears with the process.
";

fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut o = Options::default();
    let mut i = 0;

    while i < args.len() {
        let arg = args[i].clone();
        let (name, inline) = match arg.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };

        macro_rules! take {
            ($flag:expr) => {
                match &inline {
                    Some(v) => v.clone(),
                    None => {
                        i += 1;
                        if i >= args.len() {
                            return Err(format!("{} needs a value", $flag));
                        }
                        args[i].clone()
                    }
                }
            };
        }

        match name.as_str() {
            "-h" | "--help" => {
                print!("{HELP}");
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!(
                    "bsh-server {VERSION} (protocol {})",
                    bshell_proto::PROTOCOL_VERSION
                );
                std::process::exit(0);
            }
            "--transport" => {
                let v = take!("--transport");
                o.transport = match v.to_ascii_lowercase().as_str() {
                    "bt" | "bluetooth" | "rfcomm" | "spp" => TransportKind::Bluetooth,
                    "tcp" | "socket" => TransportKind::Tcp,
                    other => return Err(format!("unknown transport {other:?}")),
                };
            }
            "--tcp-addr" => o.tcp_addr = take!("--tcp-addr"),
            "--uuid" => o.uuid = take!("--uuid"),
            "--service-name" => o.service_name = take!("--service-name"),
            "--channel" => {
                let v = take!("--channel");
                o.channel = match v.to_ascii_lowercase().as_str() {
                    "auto" | "any" => 0,
                    other => other.parse::<u32>().map_err(|_| {
                        format!("--channel must be auto or a number, got {other:?}")
                    })?,
                };
            }
            "--no-sdp" => o.advertise = false,
            "--bt-self-test" => o.bt_self_test = true,
            "--bt-open" => o.bt_authenticate = false,
            "--bt-encrypt" => o.bt_encrypt = true,
            "--backlog" => {
                o.backlog = take!("--backlog")
                    .parse()
                    .map_err(|_| "--backlog must be a number".to_string())?
            }

            "--mode" => {
                let v = take!("--mode");
                o.mode = ModePolicy::from_name(&v)
                    .ok_or_else(|| format!("unknown mode {v:?} (auto, exec or shell)"))?;
            }
            "--shell" => {
                let v = take!("--shell");
                o.shell_kind = ShellKind::from_name(&v)
                    .ok_or_else(|| format!("unknown shell {v:?} (cmd, powershell, pwsh, sh)"))?;
            }
            "--shell-path" => o.shell_path = Some(take!("--shell-path")),
            "--cwd" => o.cwd = PathBuf::from(take!("--cwd")),
            "--encoding" => {
                let v = take!("--encoding");
                o.encoding =
                    Encoding::from_name(&v).ok_or_else(|| format!("unknown encoding {v:?}"))?;
            }
            "--no-utf8" => o.utf8 = false,
            "--timeout-ms" => {
                o.default_timeout_ms = take!("--timeout-ms")
                    .parse()
                    .map_err(|_| "--timeout-ms must be a number".to_string())?
            }
            "--max-timeout-ms" => {
                o.max_timeout_ms = take!("--max-timeout-ms")
                    .parse()
                    .map_err(|_| "--max-timeout-ms must be a number".to_string())?
            }
            "--max-concurrent" => {
                o.max_concurrent = take!("--max-concurrent")
                    .parse()
                    .map_err(|_| "--max-concurrent must be a number".to_string())?
            }

            "--token" => o.token = Some(take!("--token")),
            "--no-auth" => o.token = None,
            "--deny" => o.deny.push(take!("--deny")),
            "--deny-preset" => {
                let v = take!("--deny-preset");
                match v.to_ascii_lowercase().as_str() {
                    "dangerous" | "destructive" | "safe" => o.deny_preset = true,
                    other => return Err(format!("unknown deny preset {other:?}")),
                }
            }

            "--max-frame" => {
                o.max_frame = take!("--max-frame")
                    .parse()
                    .map_err(|_| "--max-frame must be a number".to_string())?
            }
            "--handshake-timeout-ms" => {
                o.handshake_timeout_ms = take!("--handshake-timeout-ms")
                    .parse()
                    .map_err(|_| "--handshake-timeout-ms must be a number".to_string())?
            }
            "--once" => o.once = true,
            "--max-connections" => {
                o.max_connections = take!("--max-connections")
                    .parse()
                    .map_err(|_| "--max-connections must be a number".to_string())?
            }
            "--log" => o.log_file = Some(PathBuf::from(take!("--log"))),
            // 会话日志目录。**给了就是给了**：不再往下再套一层
            // （core 会在它下面建 `sessions/`）。
            "--sessions" => o.session_dir = PathBuf::from(take!("--sessions")),
            "--session-ring-bytes" => {
                o.session_ring_bytes = take!("--session-ring-bytes")
                    .parse()
                    .map_err(|_| "--session-ring-bytes must be a number".to_string())?
            }
            "--no-keepalive-privileged" => o.no_keepalive_privileged = true,
            "--log-level" => {
                let v = take!("--log-level");
                o.log_level =
                    Level::from_name(&v).ok_or_else(|| format!("unknown log level {v:?}"))?;
            }
            "--quiet" => o.log_level = Level::Error,

            other => return Err(format!("unknown option {other:?} (try --help)")),
        }
        i += 1;
    }

    Ok(o)
}

/// A random shared secret. `RandomState` is seeded by the OS, so hashing a few
/// varying values through it gives 128 bits that are not guessable from the
/// clock alone.
fn generate_token() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut token = String::with_capacity(64);
    for round in 0..4u64 {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(round);
        hasher.write_u64(std::process::id() as u64);
        hasher.write_u128(nanos);
        token.push_str(&format!("{:016x}", hasher.finish()));
    }
    token
}

// ---------------------------------------------------------------------------
// transports
// ---------------------------------------------------------------------------

enum Transport {
    Tcp(TcpListener),
    #[cfg(windows)]
    Bluetooth(Box<bt::BluetoothListener>),
}

impl Transport {
    fn accept(&self) -> io::Result<bshell_core::Connection> {
        match self {
            Transport::Tcp(listener) => {
                let (stream, peer) = listener.accept()?;
                connection_from_stream(stream, peer.to_string())
            }
            #[cfg(windows)]
            Transport::Bluetooth(listener) => {
                let stream = listener.accept()?;
                let peer = stream.peer().to_string();
                let timeout_handle = stream.clone();
                Ok(bshell_core::Connection {
                    reader: Box::new(stream.clone()),
                    writer: Box::new(stream),
                    peer,
                    transport: "bluetooth",
                    set_read_timeout: Some(Box::new(move |d: Option<Duration>| {
                        let _ = timeout_handle.set_read_timeout(d);
                    })),
                })
            }
        }
    }

    fn describe(&self) -> String {
        match self {
            Transport::Tcp(l) => match l.local_addr() {
                Ok(a) => format!("tcp {a}"),
                Err(_) => "tcp".to_string(),
            },
            #[cfg(windows)]
            Transport::Bluetooth(l) => {
                let local = l
                    .peer_address()
                    .map(bt::format_bt_addr)
                    .unwrap_or_else(|| "unknown".to_string());
                format!(
                    "bluetooth {local} channel {} (service {})",
                    l.channel(),
                    l.guid()
                )
            }
        }
    }

    /// 让阻塞中的 `accept()` 返回，用于优雅退出。
    ///
    /// TCP 没这个必要：进程退出时监听套接字自然关闭。蓝牙则必须显式关，
    /// 否则注销不掉 SDP 记录、链路也可能留成半开状态。
    fn shutdown(&self) {
        match self {
            Transport::Tcp(_) => {}
            #[cfg(windows)]
            Transport::Bluetooth(l) => l.close(),
        }
    }
}

fn open_transport(o: &Options, log: &Logger) -> Result<Transport, String> {
    match o.transport {
        TransportKind::Tcp => {
            let addr = o
                .tcp_addr
                .to_socket_addrs()
                .map_err(|e| format!("cannot resolve {}: {e}", o.tcp_addr))?
                .next()
                .ok_or_else(|| format!("{} resolved to no address", o.tcp_addr))?;
            let listener =
                TcpListener::bind(addr).map_err(|e| format!("cannot listen on {addr}: {e}"))?;
            log.info(format_args!("listening on tcp {addr}"));
            Ok(Transport::Tcp(listener))
        }
        TransportKind::Bluetooth => {
            #[cfg(windows)]
            {
                let guid = bt::Guid::parse(&o.uuid).map_err(|e| e.to_string())?;
                let options = bt::ListenerOptions {
                    guid,
                    service_name: o.service_name.clone(),
                    authenticate: o.bt_authenticate,
                    encrypt: o.bt_encrypt,
                    advertise: o.advertise,
                    channel: o.channel,
                    backlog: o.backlog,
                };
                let listener = bt::BluetoothListener::bind(&options).map_err(|e| {
                    format!(
                        "{e}\n\
                         hint: check that Bluetooth is turned on in Windows settings and that the \
                         'Bluetooth Support Service' (bthserv) is running.\n\
                         hint: on a machine without a radio use --transport tcp to test the server."
                    )
                })?;
                log.info(format_args!(
                    "listening on bluetooth channel {} (service {guid})",
                    listener.channel()
                ));
                Ok(Transport::Bluetooth(Box::new(listener)))
            }
            #[cfg(not(windows))]
            {
                let _ = log;
                Err(
                    "the Bluetooth transport is only available on Windows; use --transport tcp"
                        .to_string(),
                )
            }
        }
    }
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------

impl Options {
    /// 报给客户端的本机地址列表。
    ///
    /// 绑的是具体地址（比如 `192.168.1.5:8765`）就直接报它；
    /// 绑 `0.0.0.0` 时本机真实 IP 是哪个只有系统知道，标准库又没有网卡枚举，
    /// 那就**不报**——客户端会退回它自己记住的地址，比报一个错的强。
    fn tcp_addr_list(&self) -> Vec<String> {
        let host = self.tcp_addr.rsplit_once(':').map(|(h, _)| h).unwrap_or("");
        match host {
            "" | "0.0.0.0" | "::" | "[::]" => Vec::new(),
            h => vec![h.to_string()],
        }
    }

    /// WiFi 文件通道的端口（没开就是 0）。
    fn tcp_port(&self) -> u16 {
        if self.transport != TransportKind::Tcp {
            return 0;
        }
        self.tcp_addr
            .rsplit_once(':')
            .and_then(|(_, p)| p.parse().ok())
            .unwrap_or(0)
    }
}

fn build_config(o: &Options) -> ServerConfig {
    let mut shell = ShellProgram::new(o.shell_kind);
    shell.executable = o.shell_path.clone();
    shell.utf8 = o.utf8;

    ServerConfig {
        mode: o.mode,
        shell,
        // 命令行服务端没有 Shizuku——那是安卓特有的免 root 提权。
        shizuku_shell: None,
        cwd: o.cwd.clone(),
        // 命令行服务端：接收目录就用工作目录（客户端传相对路径时落在这里）。
        receive_dir: None,
        // 自己监听在哪儿自己最清楚，直接报给客户端，省得对方手填。
        net_addrs: o.tcp_addr_list(),
        net_port: o.tcp_port(),
        // 命令行服务端不开终端通道：那是安卓执行端用来把终端放到
        // 独立端口上的。这里保持 0，客户端就用自己存的那个。
        net_terminal_port: 0,
        // 命令行服务端没有蓝牙，设备身份报空。
        device_name: String::new(),
        bt_address: String::new(),
        default_timeout_ms: o.default_timeout_ms,
        max_timeout_ms: o.max_timeout_ms,
        max_concurrent: o.max_concurrent,
        max_frame: o.max_frame,
        output_chunk: 16 * 1024,
        encoding: o.encoding,
        token: o.token.clone(),
        policy: Policy::new(&o.deny, o.deny_preset),
        server_name: format!("bsh-server {VERSION}"),
        handshake_timeout_ms: o.handshake_timeout_ms,
        // Windows 上直接 kill 就够了（Job Object 负责整棵树），
        // 不需要安卓那种「借 su 提权去杀」的路径。
        kill_via: None,
        // Windows 服务端不提供「输入 su 提权」——它本来就跑在管理员会话里。
        elevation: None,
        // PTY 只有 unix 上有；Windows 上这个开关会被忽略。
        use_pty: false,
        pty_cols: 80,
        pty_rows: 24,
        // 会话保活（协议 v2）。**这里绝不能留 `None`** ✗ ——
        // core 对 `None` 的兜底是 `temp_dir()/bsh-sessions`，临时目录会被
        // 系统清理，而用户要的是「会话日志保留不上限」。默认值就在
        // `Options::default()` 里（exe 旁边的 `bsh-sessions`），`--sessions`
        // 可以覆盖。建不出来时会话照跑，只是不落盘（core 会报一条 warn）。
        session_dir: Some(o.session_dir.clone()),
        session_ring_bytes: o.session_ring_bytes,
        // 保活**总开关**：桌面服务端默认开，和 core 的默认值一致。
        // 关掉它整条功能就退回 v1 的行为（断开即结束），这里不提供开关——
        // 用户要的就是「断开之后会话还在」。
        keepalive: true,
        no_keepalive_privileged: o.no_keepalive_privileged,
        // 桌面服务端**不生成** boot id：那是安卓上读
        // `/proc/sys/kernel/random/boot_id` 的事（core 不生成，见
        // `ServerConfig::boot_id` 的注释）。客户端会看到空串 = 执行端不报。
        boot_id: None,
    }
}

/// Banner text for the mode policy: it matters that "auto" is the default,
/// otherwise a client's "persistent shell" switch looks broken.
fn describe_mode(policy: ModePolicy) -> String {
    match policy {
        ModePolicy::Auto => "auto (each client picks exec or shell)".to_string(),
        ModePolicy::Exec => "exec (forced; clients cannot ask for a shell)".to_string(),
        ModePolicy::Shell => "shell (forced; clients cannot ask for exec)".to_string(),
    }
}

fn print_banner(o: &Options, cfg: &ServerConfig, transport: &Transport) {
    println!(
        "bsh-server {VERSION}  (protocol {})",
        bshell_proto::PROTOCOL_VERSION
    );
    println!("  transport : {}", transport.describe());
    println!("  mode      : {}", describe_mode(cfg.mode));
    println!("  shell     : {}", cfg.shell.describe());
    println!("  cwd       : {}", cfg.cwd.display());
    println!("  encoding  : {}", cfg.encoding.name());
    // 会话日志落在哪儿，用户必须一眼看得见：它是「日志保留不上限」的唯一落点，
    // 也是清理时唯一要手动删的目录。
    println!(
        "  sessions  : {} (ring {}, no cap on the log files)",
        bshell_core::registry::sessions_dir(&cfg.session_dir()).display(),
        cfg.session_ring_bytes()
    );
    if cfg.policy.is_empty() {
        println!("  policy    : no command filter (--deny / --deny-preset to add one)");
    } else {
        println!(
            "  policy    : {} pattern(s){}",
            cfg.policy.patterns().len(),
            if o.deny_preset {
                " (including the dangerous preset)"
            } else {
                ""
            }
        );
    }
    match &cfg.token {
        Some(t) => {
            println!("  token     : {t}");
            println!("              ^ type this exact string into the client");
        }
        None => println!("  token     : DISABLED (--no-auth): anyone in range can run commands"),
    }
    if o.transport == TransportKind::Bluetooth {
        #[cfg(windows)]
        if let Ok(guid) = bt::Guid::parse(&o.uuid) {
            let short = guid
                .bluetooth_short_id()
                .map(|s| format!(" (Bluetooth short id 0x{s:04x})"))
                .unwrap_or_default();
            println!("  service   : {guid}{short}");
        }
        println!();
        println!("  Pair the phone with this PC first (Windows Settings > Bluetooth).");
        if !o.advertise {
            println!(
                "  --no-sdp: the client must connect to RFCOMM channel {} directly",
                o.channel
            );
        }
        if !o.bt_authenticate {
            println!("  --bt-open: unauthenticated devices are accepted");
        }
    }
    println!();
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut options = match parse_args(&args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("bsh-server: {e}");
            return ExitCode::from(2);
        }
    };

    // Authentication is on by default; generate a secret when none was given.
    if options.token.is_none() && !args.iter().any(|a| a == "--no-auth" || a == "--token") {
        options.token = Some(generate_token());
    }

    let mut log = Logger::new(options.log_level, true);
    if let Some(path) = &options.log_file {
        match log.clone().with_file(path) {
            Ok(with_file) => log = with_file,
            Err(e) => {
                eprintln!("bsh-server: cannot open log file {}: {e}", path.display());
                return ExitCode::from(1);
            }
        }
    }

    let cfg = build_config(&options);
    if let Err(e) = cfg.validate() {
        log.error(format_args!("{e}"));
        eprintln!("bsh-server: {e}");
        return ExitCode::from(2);
    }
    // 会话日志目录**开机就建**（不是等第一个会话）：建不出来要**当场**说清楚，
    // 而不是等用户去看「为什么历史会话回放不了」。建不出来服务照跑 ——
    // core 那边也是这个策略（会话活着，只是不落盘）。
    let session_dir = cfg.session_dir();
    if let Err(e) = std::fs::create_dir_all(bshell_core::registry::sessions_dir(&session_dir)) {
        log.warn(format_args!(
            "cannot create session log directory {}: {e}; \
             kept-alive sessions will run but their output will not be replayable from disk",
            bshell_core::registry::sessions_dir(&session_dir).display()
        ));
    }
    if !bshell_core::exec::shell_looks_available(&cfg.shell) {
        log.warn(format_args!(
            "interpreter {:?} was not found on PATH; commands will fail until it exists",
            cfg.shell.program()
        ));
    }
    if cfg.token.is_none() {
        log.warn(format_args!(
            "authentication is disabled: any device that pairs with this PC can run commands"
        ));
    }

    let transport = Arc::new(match open_transport(&options, &log) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("bsh-server: {e}");
            return ExitCode::from(1);
        }
    });

    print_banner(&options, &cfg, &transport);
    log.info(format_args!(
        "ready: transport={} mode={} shell={} auth={}",
        transport.describe(),
        cfg.mode,
        cfg.shell.describe(),
        if cfg.token.is_some() { "token" } else { "none" }
    ));

    #[cfg(windows)]
    if options.bt_self_test {
        return run_bt_self_test(&options, &transport);
    }

    // Ctrl+C 走优雅退出：关掉监听让 accept() 立刻返回，再让 Drop 注销 SDP、
    // 关闭套接字。直接杀进程会在蓝牙栈里留下半开的链路。
    let stop = Arc::new(AtomicBool::new(false));
    #[cfg(windows)]
    {
        let flag = stop.clone();
        let listener = transport.clone();
        if bshell_core::win::console::on_ctrl_c(move || {
            flag.store(true, Ordering::SeqCst);
            listener.shutdown();
        }) {
            log.info(format_args!(
                "press Ctrl+C to stop cleanly (deregisters the SDP record and closes the socket)"
            ));
        }
    }

    let rt = ServerRuntime::new(Arc::new(cfg), log.clone());
    let mut served = 0usize;

    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let conn = match transport.accept() {
            Ok(conn) => conn,
            Err(e) => {
                if stop.load(Ordering::SeqCst) {
                    log.info(format_args!("监听已关闭，正在退出"));
                    break;
                }
                log.error(format_args!("accept failed: {e}"));
                if options.once {
                    break;
                }
                // A transient accept failure (for example a client that vanished
                // mid-handshake) must not kill the server.
                thread::sleep(Duration::from_millis(200));
                continue;
            }
        };
        served += 1;
        rt.sessions.fetch_add(1, Ordering::Relaxed);

        if options.once {
            // Serve inline so `--once` really exits after the session.
            let stats = serve(conn, rt.clone());
            log.info(format_args!(
                "session finished: {} command(s), {} denied, {} byte(s) out",
                stats.commands, stats.denied, stats.bytes_out
            ));
            break;
        }

        let rt_for_thread = rt.clone();
        thread::spawn(move || {
            let stats = serve(conn, rt_for_thread.clone());
            rt_for_thread.log.info(format_args!(
                "session finished: {} command(s), {} denied, {} byte(s) out",
                stats.commands, stats.denied, stats.bytes_out
            ));
        });

        if options.max_connections > 0 && served >= options.max_connections {
            log.info(format_args!(
                "reached --max-connections {served}; shutting down"
            ));
            break;
        }
    }

    println!("\nbsh-server: {}", rt.summary());
    ExitCode::SUCCESS
}

/// Bind, publish and then *read back* the SDP record from the local radio.
///
/// This is the only way to tell "WSASetService returned success" apart from
/// "a remote device can actually find this service by UUID".
#[cfg(windows)]
fn run_bt_self_test(options: &Options, transport: &Transport) -> ExitCode {
    println!("SDP self test");
    let Transport::Bluetooth(listener) = transport else {
        eprintln!("bsh-server: --bt-self-test needs --transport bt");
        return ExitCode::from(2);
    };

    let local = match listener.peer_address() {
        Some(a) => a,
        None => {
            eprintln!("bsh-server: cannot read the local radio address");
            return ExitCode::from(1);
        }
    };
    let expected_guid = match bt::Guid::parse(&options.uuid) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("bsh-server: {e}");
            return ExitCode::from(2);
        }
    };

    println!(
        "  local radio     : {}",
        bt::format_bt_addr(local)
    );
    println!("  expected channel: {}", listener.channel());
    println!("  expected service: {expected_guid}");
    println!("  querying the local SDP database ...");

    let records = match bt::query_services(
        local,
        Some(expected_guid),
        Duration::from_secs(5),
    ) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("  query failed: {e}");
            return ExitCode::from(1);
        }
    };

    if records.is_empty() {
        println!("  RESULT: no matching SDP record. A remote device would not find this service.");
        return ExitCode::from(1);
    }

    let mut ok = false;
    for r in &records {
        println!(
            "  found: name={:?} class={} channel={} comment={:?}",
            r.name,
            r.service_class
                .map(|g| g.to_string_canonical())
                .unwrap_or_else(|| "-".to_string()),
            r.channel,
            r.comment
        );
        if r.channel == listener.channel() {
            ok = true;
        }
    }
    if ok {
        println!("  RESULT: the service is published and discoverable by UUID.");
        ExitCode::SUCCESS
    } else {
        println!(
            "  RESULT: a record was found but the RFCOMM channel does not match {}.",
            listener.channel()
        );
        ExitCode::from(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bshell_proto::{MAX_FRAME_LIMIT, MIN_MAX_FRAME};

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn defaults_are_sane() {
        let o = parse_args(&args(&[])).unwrap();
        assert_eq!(o.mode, ModePolicy::Auto);
        assert_eq!(o.encoding, Encoding::Auto);
        assert!(o.advertise);
        assert!(o.bt_authenticate);
        assert_eq!(o.max_concurrent, 8);
        assert_eq!(o.max_frame, DEFAULT_MAX_FRAME);
    }

    #[test]
    fn flags_and_values_are_parsed() {
        let o = parse_args(&args(&[
            "--transport",
            "tcp",
            "--tcp-addr",
            "0.0.0.0:9000",
            "--mode",
            "shell",
            "--shell",
            "powershell",
            "--token",
            "abcdefgh",
            "--deny",
            "format",
            "--deny",
            "shutdown",
            "--deny-preset",
            "dangerous",
            "--encoding",
            "gbk",
            "--timeout-ms",
            "1500",
            "--max-concurrent",
            "3",
            "--once",
            "--log-level",
            "debug",
        ]))
        .unwrap();
        assert_eq!(o.transport, TransportKind::Tcp);
        assert_eq!(o.tcp_addr, "0.0.0.0:9000");
        assert_eq!(o.mode, ModePolicy::Shell);
        assert_eq!(o.shell_kind, ShellKind::PowerShell);
        assert_eq!(o.token.as_deref(), Some("abcdefgh"));
        assert_eq!(o.deny, vec!["format".to_string(), "shutdown".to_string()]);
        assert!(o.deny_preset);
        assert_eq!(o.encoding, Encoding::CodePage(936));
        assert_eq!(o.default_timeout_ms, 1500);
        assert_eq!(o.max_concurrent, 3);
        assert!(o.once);
        assert_eq!(o.log_level, Level::Debug);
    }

    #[test]
    fn equals_syntax_works() {
        let o = parse_args(&args(&["--transport=tcp", "--mode=shell", "--deny=rm -rf"])).unwrap();
        assert_eq!(o.transport, TransportKind::Tcp);
        assert_eq!(o.mode, ModePolicy::Shell);
        assert_eq!(o.deny, vec!["rm -rf".to_string()]);
    }

    #[test]
    fn every_mode_spelling_is_accepted() {
        assert_eq!(parse_args(&args(&["--mode", "auto"])).unwrap().mode, ModePolicy::Auto);
        assert_eq!(parse_args(&args(&["--mode", "exec"])).unwrap().mode, ModePolicy::Exec);
        assert_eq!(parse_args(&args(&["--mode", "shell"])).unwrap().mode, ModePolicy::Shell);
        assert_eq!(
            parse_args(&args(&["--mode", "interactive"])).unwrap().mode,
            ModePolicy::Shell
        );
        assert_eq!(parse_args(&args(&["--mode", "client"])).unwrap().mode, ModePolicy::Auto);
    }

    #[test]
    fn the_banner_explains_who_picks_the_mode() {
        assert!(describe_mode(ModePolicy::Auto).contains("client"));
        assert!(describe_mode(ModePolicy::Exec).contains("forced"));
        assert!(describe_mode(ModePolicy::Shell).contains("forced"));
    }

    #[test]
    fn no_sdp_and_bt_open_flip_booleans() {
        let o = parse_args(&args(&["--no-sdp", "--bt-open", "--bt-encrypt"])).unwrap();
        assert!(!o.advertise);
        assert!(!o.bt_authenticate);
        assert!(o.bt_encrypt);
    }

    #[test]
    fn channel_accepts_auto_or_a_number() {
        assert_eq!(parse_args(&args(&["--channel", "auto"])).unwrap().channel, 0);
        assert_eq!(parse_args(&args(&["--channel", "7"])).unwrap().channel, 7);
    }

    #[test]
    fn bad_input_is_reported() {
        assert!(parse_args(&args(&["--nope"])).is_err());
        assert!(parse_args(&args(&["--transport"])).is_err());
        assert!(parse_args(&args(&["--transport", "carrier-pigeon"])).is_err());
        assert!(parse_args(&args(&["--mode", "telepathy"])).is_err());
        assert!(parse_args(&args(&["--encoding", "klingon"])).is_err());
        assert!(parse_args(&args(&["--max-frame", "not-a-number"])).is_err());
        assert!(parse_args(&args(&["--channel", "not-a-number"])).is_err());
        assert!(parse_args(&args(&["--channel", "999"])).is_ok());
    }

    #[test]
    fn generated_tokens_are_long_hex_and_unique() {
        let a = generate_token();
        let b = generate_token();
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn config_validation_catches_impossible_combinations() {
        let o = parse_args(&args(&["--token", "short"])).unwrap();
        assert!(build_config(&o).validate().is_err());

        let o = parse_args(&args(&["--token", "long-enough-token"])).unwrap();
        assert!(build_config(&o).validate().is_ok());

        let o = parse_args(&args(&["--max-frame", "10"])).unwrap();
        assert!(build_config(&o).validate().is_err());

        let o = parse_args(&args(&["--max-frame", &(MAX_FRAME_LIMIT + 1).to_string()])).unwrap();
        assert!(build_config(&o).validate().is_err());

        let o = parse_args(&args(&["--max-frame", &MIN_MAX_FRAME.to_string()])).unwrap();
        assert!(build_config(&o).validate().is_ok());
    }

    #[test]
    fn help_text_mentions_every_option_the_parser_accepts() {
        for flag in [
            "--transport",
            "--tcp-addr",
            "--uuid",
            "--service-name",
            "--channel",
            "--no-sdp",
            "--bt-open",
            "--bt-encrypt",
            "--backlog",
            "--mode",
            "--shell",
            "--shell-path",
            "--cwd",
            "--encoding",
            "--no-utf8",
            "--timeout-ms",
            "--max-timeout-ms",
            "--max-concurrent",
            "--token",
            "--no-auth",
            "--deny",
            "--deny-preset",
            "--max-frame",
            "--handshake-timeout-ms",
            "--once",
            "--max-connections",
            "--log",
            "--log-level",
        ] {
            assert!(HELP.contains(flag), "help does not document {flag}");
        }
    }
}
