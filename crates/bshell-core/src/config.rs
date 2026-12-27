//! Server configuration: which shell to drive, limits, authentication, policy.

use std::path::PathBuf;

use bshell_proto::{Elevate, SessionMode, DEFAULT_MAX_FRAME};
use std::fmt;

use crate::encoding::Encoding;
use crate::policy::Policy;

/// Which interpreter runs the command lines.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ShellKind {
    /// `cmd.exe` — the Windows default.
    Cmd,
    /// Windows PowerShell 5.x (`powershell.exe`).
    PowerShell,
    /// PowerShell 7+ (`pwsh.exe`).
    Pwsh,
    /// A POSIX shell (`/bin/sh`); used on non-Windows hosts and in tests.
    Posix,
}

impl ShellKind {
    pub fn from_name(s: &str) -> Option<ShellKind> {
        Some(match s.to_ascii_lowercase().as_str() {
            "cmd" | "cmd.exe" => ShellKind::Cmd,
            "powershell" | "powershell.exe" | "ps" => ShellKind::PowerShell,
            "pwsh" | "pwsh.exe" => ShellKind::Pwsh,
            "sh" | "posix" | "bash" => ShellKind::Posix,
            _ => return None,
        })
    }

    /// Sensible default for the host we were compiled for.
    pub fn host_default() -> ShellKind {
        if cfg!(windows) {
            ShellKind::Cmd
        } else {
            ShellKind::Posix
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            ShellKind::Cmd => "cmd",
            ShellKind::PowerShell => "powershell",
            ShellKind::Pwsh => "pwsh",
            ShellKind::Posix => "sh",
        }
    }
}

/// How command lines are turned into a process invocation.
#[derive(Clone, Debug)]
pub struct ShellProgram {
    pub kind: ShellKind,
    /// Overrides the executable path while keeping the chosen dialect.
    pub executable: Option<String>,
    /// Reconfigure the child so that it emits UTF-8 where the dialect allows it.
    pub utf8: bool,
    /// Extra arguments for **shell (常驻) mode** only. `None` = use the dialect's
    /// default.
    ///
    /// An empty vector means "pass no arguments at all". That is what a root
    /// shell needs: `su` with no arguments gives you a root interpreter reading
    /// stdin, while `su -s` is rejected outright (KernelSU parses `-s` as its
    /// own option, Magisk's `su` does not know it either).
    ///
    /// `exec` mode is unaffected: it always uses [`ShellProgram::exec_argv`].
    pub shell_args: Option<Vec<String>>,
    /// 让**对端自己**执行超时，而不是靠这边的看门狗去杀。
    ///
    /// 安卓 root 模式必须这么做：命令跑在 uid 0，App（untrusted_app）没有权限
    /// `kill()` 它；借第二个 `su` 去杀又会被 KernelSU 串行化，等轮到的时候命令
    /// 早就结束了。设成 true 后，带超时的命令会被包成
    /// `timeout -s KILL <秒> sh -c <命令>`，由 root 侧的 `timeout(1)` 到点自杀。
    ///
    /// 只在 `exec` 模式生效（`shell` 模式只有一个常驻进程，本来就不带超时）。
    pub root_side_timeout: bool,
    /// 起进程时额外设置的环境变量。
    ///
    /// 目前只有 Shizuku 用得上：`rish` 靠 `RISH_APPLICATION_ID` 决定
    /// 「借哪个 App 的权限」，不设这个变量它不知道该以谁的身份去要权限。
    pub env: Vec<(String, String)>,
}

impl Default for ShellProgram {
    fn default() -> Self {
        ShellProgram {
            kind: ShellKind::host_default(),
            executable: None,
            utf8: true,
            shell_args: None,
            root_side_timeout: false,
            env: Vec::new(),
        }
    }
}

impl ShellProgram {
    pub fn new(kind: ShellKind) -> Self {
        ShellProgram {
            kind,
            executable: None,
            utf8: true,
            shell_args: None,
            root_side_timeout: false,
            env: Vec::new(),
        }
    }

    /// 一个提权解释器（`su`），常驻模式下**不加任何参数**。
    ///
    /// 设成空 Vec 而不是 None：`su -s` 会被 KernelSU 当成自己的选项直接报错，
    /// 而裸 `su` 正好就是「给我一个读 stdin 的 root shell」。
    ///
    /// 同时打开 [`root_side_timeout`](Self::root_side_timeout)：提权之后的进程
    /// 这边杀不动，超时只能交给对端。
    pub fn root_shell(executable: impl Into<String>) -> Self {
        ShellProgram {
            kind: ShellKind::Posix,
            executable: Some(executable.into()),
            utf8: true,
            shell_args: Some(Vec::new()),
            root_side_timeout: true,
            env: Vec::new(),
        }
    }

    /// 借 Shizuku 提权的解释器。
    ///
    /// `rish` 是 Shizuku 自带的脚本（APK 的 assets 里），它把命令转交给
    /// Shizuku 那个常驻进程去执行——**不需要 root**，Shizuku 用 adb 或 root
    /// 起一次就够了。
    ///
    /// 直接把它当 `executable`：脚本自带 `#!/system/bin/sh`，可执行，
    /// 而且它把参数原样透传给 loader，所以 `<rish> -c <命令>` 就是
    /// 「以提权身份跑这条命令」。
    ///
    /// `app_id` 是**持有 Shizuku 授权的那个包名**（就是本 App），
    /// 通过 `RISH_APPLICATION_ID` 告诉脚本。
    pub fn shizuku(rish_path: impl Into<String>, app_id: impl Into<String>) -> Self {
        ShellProgram {
            kind: ShellKind::Posix,
            executable: Some(rish_path.into()),
            utf8: true,
            // 常驻模式：不带参数，让 rish 自己给一个读 stdin 的解释器。
            shell_args: Some(Vec::new()),
            // 提权后的进程这边杀不动，超时交给对端——和 su 同理。
            root_side_timeout: true,
            env: vec![("RISH_APPLICATION_ID".into(), app_id.into())],
        }
    }

    pub fn program(&self) -> &str {
        if let Some(exe) = &self.executable {
            return exe;
        }
        match self.kind {
            ShellKind::Cmd => "cmd.exe",
            ShellKind::PowerShell => "powershell.exe",
            ShellKind::Pwsh => "pwsh.exe",
            ShellKind::Posix => "/bin/sh",
        }
    }

    /// Arguments for `exec` mode: run `line` and exit.
    pub fn exec_argv(&self, line: &str) -> Vec<String> {
        match self.kind {
            ShellKind::Cmd => {
                let body = if self.utf8 {
                    // Switch the child console to UTF-8 before the user command
                    // so that Chinese/Japanese output survives a GBK console.
                    format!("chcp 65001>nul & {line}")
                } else {
                    line.to_string()
                };
                vec!["/Q".into(), "/D".into(), "/C".into(), body]
            }
            ShellKind::PowerShell | ShellKind::Pwsh => {
                let body = if self.utf8 {
                    format!("[Console]::OutputEncoding=[System.Text.Encoding]::UTF8;{line}")
                } else {
                    line.to_string()
                };
                vec![
                    "-NoLogo".into(),
                    "-NoProfile".into(),
                    "-NonInteractive".into(),
                    "-ExecutionPolicy".into(),
                    "Bypass".into(),
                    "-Command".into(),
                    body,
                ]
            }
            ShellKind::Posix => vec!["-c".into(), line.to_string()],
        }
    }

    /// Arguments for `shell` mode: a persistent interpreter reading stdin.
    ///
    /// [`shell_args`](Self::shell_args) overrides the per-kind defaults.
    pub fn shell_argv(&self) -> Vec<String> {
        if let Some(args) = &self.shell_args {
            return args.clone();
        }
        match self.kind {
            ShellKind::Cmd => {
                if self.utf8 {
                    vec!["/Q".into(), "/D".into(), "/K".into(), "chcp 65001>nul".into()]
                } else {
                    vec!["/Q".into(), "/D".into()]
                }
            }
            ShellKind::PowerShell | ShellKind::Pwsh => vec![
                "-NoLogo".into(),
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-ExecutionPolicy".into(),
                "Bypass".into(),
                "-Command".into(),
                "-".into(),
            ],
            ShellKind::Posix => vec!["-s".into()],
        }
    }

    /// A line to send to the persistent shell once, right after spawning.
    pub fn shell_preamble(&self) -> Option<&'static str> {
        match self.kind {
            ShellKind::PowerShell | ShellKind::Pwsh if self.utf8 => {
                Some("[Console]::OutputEncoding=[System.Text.Encoding]::UTF8")
            }
            _ => None,
        }
    }

    /// Human readable description used in the handshake and in logs.
    pub fn describe(&self) -> String {
        if let Some(exe) = &self.executable {
            format!("{} ({})", exe, self.kind.name())
        } else {
            self.program().to_string()
        }
    }
}

/// Who decides whether a session runs in exec or shell mode.
///
/// The client always *requests* a mode in its `HELLO`; this says what the
/// server does with that request.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ModePolicy {
    /// Grant whatever the client asked for.
    ///
    /// This is the default because it is what clients expect: the Android app
    /// has a "persistent shell" checkbox, and silently ignoring it looks like a
    /// bug (it did, in practice).
    #[default]
    Auto,
    /// Always run one process per command, whatever the client wants.
    Exec,
    /// Always run a persistent interpreter.
    Shell,
}

impl ModePolicy {
    pub fn from_name(s: &str) -> Option<ModePolicy> {
        Some(match s.to_ascii_lowercase().as_str() {
            "auto" | "client" => ModePolicy::Auto,
            "exec" | "command" | "one-shot" => ModePolicy::Exec,
            "shell" | "session" | "interactive" => ModePolicy::Shell,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            ModePolicy::Auto => "auto",
            ModePolicy::Exec => "exec",
            ModePolicy::Shell => "shell",
        }
    }

    /// The mode actually granted for a session the client opened with
    /// `requested`.
    pub fn resolve(self, requested: SessionMode) -> SessionMode {
        match self {
            ModePolicy::Auto => requested,
            ModePolicy::Exec => SessionMode::Exec,
            ModePolicy::Shell => SessionMode::Shell,
        }
    }
}

impl fmt::Display for ModePolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Everything the session handler needs to know.
#[derive(Clone, Debug)]
pub struct ServerConfig {
    /// What to do with a client's requested session mode.
    pub mode: ModePolicy,
    pub shell: ShellProgram,
    /// Starting directory for every command.
    pub cwd: PathBuf,
    /// Default timeout applied when a request asks for none. 0 means "no limit".
    pub default_timeout_ms: u32,
    /// Ceiling for a client supplied timeout. 0 means "no ceiling".
    pub max_timeout_ms: u32,
    /// Maximum number of commands streaming at the same time per connection.
    pub max_concurrent: usize,
    /// Maximum frame payload accepted from a client.
    pub max_frame: u32,
    /// Bytes read from a pipe per chunk before forwarding a frame.
    pub output_chunk: usize,
    /// How child output bytes are converted to UTF-8 before being sent.
    pub encoding: Encoding,
    /// Shared secret. `None` disables authentication entirely.
    pub token: Option<String>,
    pub policy: Policy,
    /// Name reported in `HELLO_OK`.
    pub server_name: String,
    /// How long a freshly accepted connection may take to send `HELLO`.
    pub handshake_timeout_ms: u64,
    /// Optional command prefix used to **send signals** to a running command.
    ///
    /// Needed on Android: when the command runs through `su`, the child becomes
    /// uid 0 and the app (running as `untrusted_app`) is no longer allowed to
    /// `kill()` it — the kernel's CAP_KILL check rejects it, so timeouts and
    /// cancellations silently do nothing. Setting this to `["<path>/su", "-c"]`
    /// makes termination run through the same escalation the command used.
    ///
    /// `None` (the default) uses a plain `kill()`, which is right everywhere
    /// else.
    pub kill_via: Option<Vec<String>>,
    /// 「输入某条命令就切换执行身份」的支持。
    ///
    /// 安卓上就是**在客户端输入 `su`**：不必让服务端预先开开关，
    /// 连上之后想提权随时提，和终端里敲 `su` 是一个感觉。`None` = 不支持。
    pub elevation: Option<Elevation>,
    /// Shizuku 提权用的解释器（`rish`）。
    ///
    /// `None` = 服务端没这个能力。它不是开关：客户端在 HELLO 里点名要
    /// Shizuku 时才用得上。
    pub shizuku_shell: Option<ShellProgram>,
    /// `shell` 模式是否给会话开一个 **PTY**（伪终端）。
    ///
    /// 开了之后子进程的 stdio 是一个真正的 tty：`isatty()` 为真，shell 会回显、
    /// 做行编辑、支持作业控制，`Ctrl+C` 也能真的发 `SIGINT`——也就是 Termux
    /// 那种交互式终端。没开的话就是一根管道，适合脚本但不适合交互。
    ///
    /// 只在 unix（安卓/Linux）上有效；Windows 上会被忽略。
    pub use_pty: bool,
    /// 客户端没报窗口大小时使用的初始终端尺寸。
    pub pty_cols: u16,
    pub pty_rows: u16,
    /// 文件传输的接收目录。
    ///
    /// 客户端传相对路径（`put a.txt`）时落在它下面；绝对路径原样使用。
    /// `None` = 用工作目录。
    pub receive_dir: Option<std::path::PathBuf>,
    /// 本机自己对外可用的 IPv4 地址，握手后报给客户端。
    ///
    /// 客户端没法自己知道（蓝牙不给 IP），而 WiFi 传输又必须填地址。
    pub net_addrs: Vec<String>,
    /// WiFi 文件通道的端口，0 = 没开（那就不报）。
    pub net_port: u16,
    /// WiFi **终端**通道的端口，0 = 没开。
    ///
    /// 和 `net_port`（文件传输）分开：传大文件会同时开几十条连接，
    /// 挤在同一个监听队列上会和终端的交互抢 accept。
    pub net_terminal_port: u16,
    /// 执行端**自己的**蓝牙名（对方扫描时看到的名字）。
    ///
    /// 客户端用 IP 直连时不知道对面是哪台机器，靠这个把设备行显示成真实
    /// 设备名。空串表示没探到——客户端就显示地址，不瞎编。
    pub device_name: String,
    /// 执行端自己的蓝牙地址。安卓对普通应用隐藏，要借 root / Shizuku 读。
    pub bt_address: String,
    /// 会话目录：保活会话的**日志**落在这里的 `sessions/<id>.log`。
    ///
    /// **由调用方注入，core 不硬编码任何平台路径**——安卓那边要传
    /// App 的私有目录（`filesDir/sessions`），Windows 那边传数据目录。
    /// `bshell-androidd` 负责把 `filesDir` 传进来。
    ///
    /// 目录建不出来时**会话照跑**，只是不落盘（`SESSION_INFO.log_bytes` 报 0，
    /// 客户端据此知道「这个会话回放不了太久远的历史」，而不是以为丢数据了）。
    pub session_dir: Option<PathBuf>,
    /// 单个会话的内存环形缓冲上限（字节）。0 = 用 [`crate::registry::DEFAULT_RING_BYTES`]。
    ///
    /// ⚠️ 这是**唯一**的一个上限：会话数量、日志文件大小都**不设上限**
    /// （用户明确要求「保留不上限」）。ring 有上限是为了保护内存——
    /// 它是「快速回放窗口」，完整历史在日志文件里。
    pub session_ring_bytes: usize,
    /// 会话保活的**总开关**（默认开）。
    ///
    /// 关掉之后 `start_live_session()` 直接返回 `None`，所有会话都退回 v1 的
    /// 老行为：连接断开即结束。
    ///
    /// ⚠️ **必须在 core 里判**，不能只靠客户端断开时去清扫：执行端上会有
    /// **多条通道**（蓝牙、WiFi 文件、WiFi 终端），后两条的连接生命周期完全
    /// 在 core 里，客户端那边**拿不到任何回调**——只靠客户端清扫等于
    /// 「用户在界面上关了总开关，但最常用的那条路上没关掉」。
    pub keepalive: bool,
    /// **特权会话（root / Shizuku）不保活**。
    ///
    /// 默认 `false`（特权会话照样保活——用户要的就是「断开之后 root 会话还在」）。
    /// 打开它之后，`elevate != None` 的会话**在建会话那一刻就不入表**，
    /// 于是它退回 v1 的老行为：连接断开即随会话结束。
    ///
    /// 为什么要有这个开关：留下一个没人看着的 root shell，是安全审计上最难
    /// 解释的一件事。有些部署（公用设备、演示机）宁愿牺牲保活也不要它。
    /// **归属由执行端决定，不由客户端**——客户端说自己是 root 不算数。
    pub no_keepalive_privileged: bool,
    /// 执行端本次启动的**标识**（安卓上就是 boot id）。
    ///
    /// 客户端用它区分两件长得一样的事：
    ///
    /// * `sessions=0` + boot 没变 ⇒ 会话真的结束了（被杀 / 解释器退出）
    /// * `sessions=0` + boot 变了 ⇒ **执行端重启过**，会话是跟着进程没的
    ///
    /// `None`/空串 = 执行端不报（客户端就只能看到「一个会话都没有」）。
    /// core 自己**不生成**它（安卓上要读 `/proc/sys/kernel/random/boot_id`，
    /// 那是执行端的事）。
    pub boot_id: Option<String>,
}

impl ServerConfig {
    /// 实际生效的接收目录。
    pub fn receive_dir(&self) -> std::path::PathBuf {
        self.receive_dir.clone().unwrap_or_else(|| self.cwd.clone())
    }

    /// 实际生效的会话目录。
    ///
    /// 配置没给就用 `std::env::temp_dir()/bsh-sessions`——**这只是兜底**，
    /// 让 Windows 服务端和测试也能跑起来；安卓执行端必须显式传 App 私有目录
    /// （临时目录会被系统清理，用户要的是「保留不上限」）。
    pub fn session_dir(&self) -> std::path::PathBuf {
        self.session_dir
            .clone()
            .unwrap_or_else(|| std::env::temp_dir().join("bsh-sessions"))
    }

    /// 实际生效的单会话 ring 上限。
    pub fn session_ring_bytes(&self) -> usize {
        if self.session_ring_bytes == 0 {
            crate::registry::DEFAULT_RING_BYTES
        } else {
            self.session_ring_bytes
        }
    }

    /// 执行端的启动标识（空串 = 不报）。
    pub fn boot_id(&self) -> String {
        self.boot_id.clone().unwrap_or_default()
    }
}

/// 一条命令触发执行身份切换（安卓上就是 `su`）。
#[derive(Clone, Debug)]
pub struct Elevation {
    /// 触发的命令，比较时去掉首尾空白，例如 `"su"`。
    pub command: String,
    /// 切换之后用的解释器（安卓上就是 `su`，自带 root 侧超时等设置）。
    pub shell: ShellProgram,
    /// 切换之后发信号用的前缀，和 [`shell`](Self::shell) 配套。
    pub kill_via: Option<Vec<String>>,
    /// 切换成功时回给客户端的一行说明。
    pub message: String,
}

impl Elevation {
    /// 安卓执行端的默认配置：输入 `su` 提权。
    pub fn su(su_path: impl Into<String>) -> Elevation {
        let su: String = su_path.into();
        Elevation {
            command: "su".to_string(),
            shell: ShellProgram::root_shell(su.clone()),
            kill_via: Some(vec![su, "-c".to_string()]),
            message: "已切换到 root，后续命令以 root 身份执行。".to_string(),
        }
    }
}

impl Default for Elevation {
    fn default() -> Self {
        Elevation::su("su")
    }
}

impl ServerConfig {
    /// 当前生效的解释器和发信号前缀。
    ///
    /// 提权是**会话级**的：客户端发过一次提权命令之后，这条连接上的后续命令
    /// 都走提权身份，直到断开。
    pub fn active_identity(&self, elevated: bool) -> (&ShellProgram, Option<&[String]>) {
        if elevated {
            if let Some(e) = &self.elevation {
                return (&e.shell, e.kill_via.as_deref());
            }
        }
        (&self.shell, self.kill_via.as_deref())
    }

    /// 按客户端请求的身份挑解释器。
    ///
    /// **身份由客户端决定**：服务端只负责「有没有这个能力」（探测到没探测到
    /// `su`、Shizuku 有没有授权），用哪个是每次会话的选择。
    ///
    /// 拿不到就返回 `None`——调用方**必须明确报错**，不能悄悄退回普通身份：
    /// 用户以为自己是 root，实际命令以应用身份跑，这种偏差排查起来很费劲。
    pub fn shell_for(&self, elevate: Elevate) -> Option<(&ShellProgram, Option<&[String]>)> {
        match elevate {
            Elevate::None => Some((&self.shell, self.kill_via.as_deref())),
            Elevate::Root => self
                .elevation
                .as_ref()
                .map(|e| (&e.shell, e.kill_via.as_deref())),
            Elevate::Shizuku => self.shizuku_shell.as_ref().map(|s| (s, None)),
        }
    }

    /// 拿不到时给用户看的原因。
    pub fn why_unavailable(&self, elevate: Elevate) -> String {
        match elevate {
            Elevate::None => "服务端没有可用的普通 shell".to_string(),
            Elevate::Root => {
                "客户端请求 root 身份，但服务端没有可用的 su".to_string()
            }
            Elevate::Shizuku => {
                "客户端请求 Shizuku 身份，但服务端没有可用的 rish\
                 （Shizuku 没装、没启动，或者没授权）"
                    .to_string()
            }
        }
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfig {
            mode: ModePolicy::default(),
            shell: ShellProgram::default(),
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            default_timeout_ms: 0,
            max_timeout_ms: 0,
            max_concurrent: 8,
            max_frame: DEFAULT_MAX_FRAME,
            output_chunk: 16 * 1024,
            encoding: Encoding::Auto,
            token: None,
            policy: Policy::default(),
            server_name: format!("bsh-server {}", env!("CARGO_PKG_VERSION")),
            handshake_timeout_ms: 15_000,
            kill_via: None,
            elevation: None,
            shizuku_shell: None,
            use_pty: false,
            pty_cols: 80,
            pty_rows: 24,
            receive_dir: None,
            net_addrs: Vec::new(),
            net_port: 0,
            net_terminal_port: 0,
            device_name: String::new(),
            bt_address: String::new(),
            session_dir: None,
            session_ring_bytes: 0,
            keepalive: true,
            no_keepalive_privileged: false,
            boot_id: None,
        }
    }
}

impl ServerConfig {
    /// Reject configurations that cannot work before a socket is ever opened.
    pub fn validate(&self) -> Result<(), String> {
        if self.max_concurrent == 0 {
            return Err("max_concurrent must be at least 1".into());
        }
        if self.output_chunk == 0 {
            return Err("output_chunk must be at least 1".into());
        }
        if self.max_frame < bshell_proto::MIN_MAX_FRAME {
            return Err(format!(
                "max_frame must be at least {} bytes",
                bshell_proto::MIN_MAX_FRAME
            ));
        }
        if self.max_frame > bshell_proto::MAX_FRAME_LIMIT {
            return Err(format!(
                "max_frame must not exceed {} bytes",
                bshell_proto::MAX_FRAME_LIMIT
            ));
        }
        if self.max_timeout_ms != 0
            && self.default_timeout_ms != 0
            && self.default_timeout_ms > self.max_timeout_ms
        {
            return Err("default_timeout_ms exceeds max_timeout_ms".into());
        }
        if self.default_timeout_ms == bshell_proto::TIMEOUT_NONE
            || self.max_timeout_ms == bshell_proto::TIMEOUT_NONE
        {
            return Err("a timeout of 0 means \"none\"; there is no need for the TIMEOUT_NONE sentinel in server options".into());
        }
        if !self.cwd.is_dir() {
            return Err(format!(
                "working directory {} does not exist or is not a directory",
                self.cwd.display()
            ));
        }
        if let Some(token) = &self.token {
            if token.is_empty() {
                return Err("token must not be empty; use --no-auth to disable authentication".into());
            }
            if token.len() < 8 {
                return Err("token must be at least 8 characters".into());
            }
        }
        Ok(())
    }

    /// Clamp a client supplied timeout to the configured ceiling.
    ///
    /// Returns `None` when the command must not be timed out at all.
    ///
    /// * `requested == 0` — the client expressed no preference, so the server's
    ///   `default_timeout_ms` applies (itself 0 = no timeout).
    /// * `requested == TIMEOUT_NONE` — the client explicitly asked for no
    ///   timeout.
    /// * `requested == n` — that many milliseconds.
    ///
    /// `max_timeout_ms`, when non-zero, is an administrative cap and wins over
    /// everything: it clamps a larger request *and* turns an explicit "no
    /// timeout" into the cap, so an operator can always bound how long a command
    /// may run. With both server values at their default of 0, nothing ever
    /// times out unless a client asks for it.
    pub fn effective_timeout_ms(&self, requested: u32) -> Option<u32> {
        let cap = self.max_timeout_ms;
        let base = match requested {
            0 => self.default_timeout_ms,
            bshell_proto::TIMEOUT_NONE => 0,
            other => other,
        };
        // A configured cap is a hard limit: even "no timeout" becomes the cap.
        let ms = if base == 0 { cap } else { base };
        if cap != 0 && ms > cap {
            Some(cap)
        } else if ms == 0 {
            None
        } else {
            Some(ms)
        }
    }

    pub fn os_string() -> String {
        format!("{}/{}", std::env::consts::OS, std::env::consts::ARCH)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cmd_exec_wraps_utf8_switch() {
        let sh = ShellProgram::new(ShellKind::Cmd);
        let argv = sh.exec_argv("dir");
        assert_eq!(argv[0], "/Q");
        assert_eq!(argv[1], "/D");
        assert_eq!(argv[2], "/C");
        assert_eq!(argv[3], "chcp 65001>nul & dir");
    }

    #[test]
    fn cmd_exec_without_utf8_passes_the_line_through() {
        let sh = ShellProgram {
            kind: ShellKind::Cmd,
            executable: None,
            utf8: false,
            shell_args: None,
            root_side_timeout: false,
            env: Vec::new(),
        };
        assert_eq!(sh.exec_argv("dir")[3], "dir");
    }

    #[test]
    fn powershell_exec_sets_console_encoding() {
        let sh = ShellProgram::new(ShellKind::PowerShell);
        let argv = sh.exec_argv("Get-Date");
        assert_eq!(argv[argv.len() - 1], "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8;Get-Date");
        assert!(argv.contains(&"-NonInteractive".to_string()));
    }

    #[test]
    fn posix_exec_uses_dash_c() {
        let sh = ShellProgram::new(ShellKind::Posix);
        assert_eq!(sh.exec_argv("ls -l"), vec!["-c".to_string(), "ls -l".to_string()]);
    }

    #[test]
    fn root_shell_passes_no_arguments_in_shell_mode() {
        // `su -s` 会被 KernelSU 当成它自己的选项直接报错；裸 `su` 才是
        // 「给我一个读 stdin 的 root shell」。
        let sh = ShellProgram::root_shell("/system/bin/su");
        assert_eq!(sh.program(), "/system/bin/su");
        assert!(
            sh.shell_argv().is_empty(),
            "root shell 常驻模式不能带参数，实际是 {:?}",
            sh.shell_argv()
        );
        // exec 模式不受影响，还是 su -c <命令>。
        assert_eq!(sh.exec_argv("id"), vec!["-c".to_string(), "id".to_string()]);
    }

    #[test]
    fn shell_args_override_the_dialect_default() {
        let mut sh = ShellProgram::new(ShellKind::Posix);
        assert_eq!(sh.shell_argv(), vec!["-s".to_string()]);
        sh.shell_args = Some(vec!["-i".to_string()]);
        assert_eq!(sh.shell_argv(), vec!["-i".to_string()]);
    }

    #[test]
    fn explicit_path_overrides_the_program_name() {
        let sh = ShellProgram {
            kind: ShellKind::Cmd,
            executable: Some("C:\\tools\\cmd.exe".into()),
            utf8: true,
            shell_args: None,
            root_side_timeout: false,
            env: Vec::new(),
        };
        assert_eq!(sh.program(), "C:\\tools\\cmd.exe");
        assert_eq!(sh.describe(), "C:\\tools\\cmd.exe (cmd)");
    }

    #[test]
    fn timeout_is_clamped_by_the_ceiling() {
        let mut cfg = ServerConfig::default();
        cfg.default_timeout_ms = 5_000;
        cfg.max_timeout_ms = 10_000;
        // 0 = no preference -> the server default
        assert_eq!(cfg.effective_timeout_ms(0), Some(5_000));
        assert_eq!(cfg.effective_timeout_ms(1_000), Some(1_000));
        assert_eq!(cfg.effective_timeout_ms(60_000), Some(10_000));

        // A ceiling of 0 means "no ceiling".
        cfg.max_timeout_ms = 0;
        cfg.default_timeout_ms = 0;
        assert_eq!(cfg.effective_timeout_ms(0), None);
        assert_eq!(cfg.effective_timeout_ms(123), Some(123));
    }

    #[test]
    fn everything_is_off_by_default() {
        let cfg = ServerConfig::default();
        assert_eq!(cfg.default_timeout_ms, 0);
        assert_eq!(cfg.max_timeout_ms, 0);
        // Nothing times out unless a client explicitly asks for one.
        assert_eq!(cfg.effective_timeout_ms(0), None);
        assert_eq!(cfg.effective_timeout_ms(bshell_proto::TIMEOUT_NONE), None);
        assert_eq!(cfg.effective_timeout_ms(30_000), Some(30_000));
    }

    #[test]
    fn a_client_can_explicitly_opt_out_of_the_server_default() {
        let mut cfg = ServerConfig::default();
        cfg.default_timeout_ms = 2_000;
        // No preference gets the default...
        assert_eq!(cfg.effective_timeout_ms(0), Some(2_000));
        // ...but an explicit "never" is honoured.
        assert_eq!(cfg.effective_timeout_ms(bshell_proto::TIMEOUT_NONE), None);
    }

    #[test]
    fn a_configured_ceiling_always_wins_even_over_an_explicit_opt_out() {
        let mut cfg = ServerConfig::default();
        cfg.max_timeout_ms = 30_000;
        assert_eq!(cfg.effective_timeout_ms(bshell_proto::TIMEOUT_NONE), Some(30_000));
        assert_eq!(cfg.effective_timeout_ms(0), Some(30_000));
        assert_eq!(cfg.effective_timeout_ms(5_000), Some(5_000));
        assert_eq!(cfg.effective_timeout_ms(600_000), Some(30_000));
    }

    #[test]
    fn a_ceiling_does_not_invent_a_timeout_when_there_is_none() {
        // Regression: a client asking for "no timeout" used to be forced into
        // the ceiling value even when the operator only meant "cap my requests".
        let mut cfg = ServerConfig::default();
        cfg.max_timeout_ms = 0;
        assert_eq!(cfg.effective_timeout_ms(bshell_proto::TIMEOUT_NONE), None);
    }

    #[test]
    fn validate_rejects_broken_configurations() {
        let mut cfg = ServerConfig::default();
        assert!(cfg.validate().is_ok(), "{:?}", cfg.validate());

        cfg.max_concurrent = 0;
        assert!(cfg.validate().is_err());

        let mut cfg = ServerConfig::default();
        cfg.token = Some("short".into());
        assert!(cfg.validate().is_err());

        let mut cfg = ServerConfig::default();
        cfg.token = Some("long-enough-token".into());
        assert!(cfg.validate().is_ok());

        let mut cfg = ServerConfig::default();
        cfg.cwd = PathBuf::from("Z:\\definitely\\not\\here");
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn shell_kind_parsing() {
        assert_eq!(ShellKind::from_name("CMD"), Some(ShellKind::Cmd));
        assert_eq!(ShellKind::from_name("pwsh"), Some(ShellKind::Pwsh));
        assert_eq!(ShellKind::from_name("nope"), None);
    }

    #[test]
    fn mode_policy_defaults_to_honouring_the_client() {
        assert_eq!(ModePolicy::default(), ModePolicy::Auto);
        assert_eq!(ServerConfig::default().mode, ModePolicy::Auto);
    }

    #[test]
    fn mode_policy_resolution() {
        // auto hands the client's request straight through
        assert_eq!(
            ModePolicy::Auto.resolve(SessionMode::Shell),
            SessionMode::Shell
        );
        assert_eq!(ModePolicy::Auto.resolve(SessionMode::Exec), SessionMode::Exec);
        // the forced policies ignore the request
        assert_eq!(
            ModePolicy::Exec.resolve(SessionMode::Shell),
            SessionMode::Exec
        );
        assert_eq!(
            ModePolicy::Shell.resolve(SessionMode::Exec),
            SessionMode::Shell
        );
    }

    #[test]
    fn mode_policy_parsing() {
        assert_eq!(ModePolicy::from_name("auto"), Some(ModePolicy::Auto));
        assert_eq!(ModePolicy::from_name("EXEC"), Some(ModePolicy::Exec));
        assert_eq!(ModePolicy::from_name("shell"), Some(ModePolicy::Shell));
        assert_eq!(ModePolicy::from_name("telepathy"), None);
        assert_eq!(ModePolicy::Shell.name(), "shell");
    }
}
