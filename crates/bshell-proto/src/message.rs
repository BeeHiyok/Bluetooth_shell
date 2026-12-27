//! Message layer: the typed payload that travels inside a [`crate::codec`] frame.
//!
//! Encoding of a payload:
//!
//! ```text
//! +--------+-----------------+--------------------------+
//! | u8 kind| u32 id (big end)| kind specific body       |
//! +--------+-----------------+--------------------------+
//! ```
//!
//! All integers are big-endian. Strings are `u32` byte length followed by UTF-8
//! bytes. Byte blobs are `u32` byte length followed by the raw bytes.

use std::fmt;
use std::io::{Read, Write};

use crate::codec::{read_frame, write_frame, CodecError};

/// Protocol version implemented by this crate.
///
/// ## v1 → v2（会话保活 / 重连续接）
///
/// v2 只**增加**能力，不改动任何既有消息的字段：
///
/// * 新增 [`Message::SessionList`] / [`Message::SessionInfo`] /
///   [`Message::SessionAttach`] / [`Message::SessionDetach`] /
///   [`Message::SessionKill`] / [`Message::SessionReplay`]（kind `0x70..0x75`；
///   这一**段**后来还接着排了 `SESSION_OK` 0x76、`SESSION_CLEAR_LOG` 0x77、
///   `SESSION_NEW` 0x78、`SESSION_RENAME` 0x79）
/// * [`Message::HelloOk`] 尾部**追加** `attach_token`（v1 端读不到，不会报错）
///
/// 执行端**同时接受 v1 与 v2**（见 [`MIN_PROTOCOL_VERSION`]）：v1 客户端照旧
/// 工作，只是没有会话保活——**旧客户端不能被新服务端打死**。
pub const PROTOCOL_VERSION: u16 = 2;

/// 服务端仍然接受的最低协议版本。
///
/// v1 连接走**旧行为**：不注册会话、断开即杀。新服务端必须继续接待它们。
pub const MIN_PROTOCOL_VERSION: u16 = 1;

/// 会话保活需要的**最低**协议版本。
///
/// 低于它的对端不认识 `SESSION_*`（会被解码器当成未知 kind 直接报错、断开），
/// 所以客户端**必须**先看 `HELLO_OK.version` 再决定发不发这些消息。
pub const KEEPALIVE_PROTOCOL_VERSION: u16 = 2;

/// `attach_token` 的字节长度（32 字节随机数）。
pub const ATTACH_TOKEN_LEN: usize = 32;
/// Default SDP service name advertised by the Windows server.
pub const DEFAULT_SERVICE_NAME: &str = "Bluetooth Shell";
/// Bluetooth Serial Port Profile UUID, understood by every Android and Windows
/// Bluetooth stack.
pub const SPP_UUID: &str = "00001101-0000-1000-8000-00805f9b34fb";

/// Whether a session runs one process per command or one long lived shell.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SessionMode {
    /// Every `Exec` starts a fresh process and reports its own exit code.
    Exec,
    /// One persistent shell process per connection; `cd` and friends keep state.
    Shell,
}

/// 客户端希望以什么身份执行。
///
/// **由客户端决定，不是服务端。** 服务端只负责「有没有这个能力」：root 有没有
/// 探测到 `su`、Shizuku 有没有授权。用哪个身份是每次会话的选择——就像在终端里
/// 敲不敲 `su` 是用户自己决定的一样。
///
/// 服务端拿不到请求的身份时**必须明确报错**，不能悄悄降级：用户以为自己是 root，
/// 实际命令以应用身份跑，这种偏差排查起来很费劲。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Elevate {
    /// 应用自身身份（默认）。
    #[default]
    None,
    /// root：走 `su`。
    Root,
    /// Shizuku：走 `rish`，免 root 的 shell 身份。
    Shizuku,
}

impl Elevate {
    pub fn to_u8(self) -> u8 {
        match self {
            Elevate::None => 0,
            Elevate::Root => 1,
            Elevate::Shizuku => 2,
        }
    }

    pub fn from_u8(v: u8) -> Option<Elevate> {
        match v {
            0 => Some(Elevate::None),
            1 => Some(Elevate::Root),
            2 => Some(Elevate::Shizuku),
            _ => None,
        }
    }

    /// 给界面和日志看的名字。
    pub fn name(self) -> &'static str {
        match self {
            Elevate::None => "普通",
            Elevate::Root => "root",
            Elevate::Shizuku => "shizuku",
        }
    }
}

impl SessionMode {
    pub fn as_u8(self) -> u8 {
        match self {
            SessionMode::Exec => 0,
            SessionMode::Shell => 1,
        }
    }

    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(SessionMode::Exec),
            1 => Some(SessionMode::Shell),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            SessionMode::Exec => "exec",
            SessionMode::Shell => "shell",
        }
    }
}

impl fmt::Display for SessionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Machine-readable failure reasons returned in an [`Message::Error`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u16)]
pub enum ErrorCode {
    /// Client and server speak different protocol versions.
    BadVersion = 1,
    /// Missing or wrong shared token.
    Unauthorized = 2,
    /// Frame was structurally valid but semantically wrong.
    BadRequest = 3,
    /// No running command with that correlation id.
    NotFound = 4,
    /// The local policy refused the command.
    Denied = 5,
    /// Too many commands in flight.
    Busy = 6,
    /// The command exceeded its timeout.
    Timeout = 7,
    /// The server failed internally.
    Internal = 8,
    /// A field was too large for the server to accept.
    TooLarge = 9,
}

impl ErrorCode {
    pub fn as_u16(self) -> u16 {
        self as u16
    }

    pub fn from_u16(v: u16) -> Option<Self> {
        Some(match v {
            1 => ErrorCode::BadVersion,
            2 => ErrorCode::Unauthorized,
            3 => ErrorCode::BadRequest,
            4 => ErrorCode::NotFound,
            5 => ErrorCode::Denied,
            6 => ErrorCode::Busy,
            7 => ErrorCode::Timeout,
            8 => ErrorCode::Internal,
            9 => ErrorCode::TooLarge,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            ErrorCode::BadVersion => "BAD_VERSION",
            ErrorCode::Unauthorized => "UNAUTHORIZED",
            ErrorCode::BadRequest => "BAD_REQUEST",
            ErrorCode::NotFound => "NOT_FOUND",
            ErrorCode::Denied => "DENIED",
            ErrorCode::Busy => "BUSY",
            ErrorCode::Timeout => "TIMEOUT",
            ErrorCode::Internal => "INTERNAL",
            ErrorCode::TooLarge => "TOO_LARGE",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Bit flags attached to [`Message::Exit`].
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct ExitFlags(pub u8);

impl ExitFlags {
    /// The process ended on its own.
    pub const NONE: ExitFlags = ExitFlags(0);
    /// The process tree was terminated because the client asked for it.
    pub const KILLED: u8 = 1 << 0;
    /// The process tree was terminated because the timeout expired.
    pub const TIMED_OUT: u8 = 1 << 1;
    /// The process could not be started at all; `code` is meaningless.
    pub const SPAWN_FAILED: u8 = 1 << 2;

    pub fn empty() -> Self {
        ExitFlags(0)
    }

    pub fn contains(self, bit: u8) -> bool {
        self.0 & bit != 0
    }

    pub fn with(self, bit: u8) -> Self {
        ExitFlags(self.0 | bit)
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Short human readable summary such as `killed,timed-out`.
    pub fn describe(self) -> String {
        let mut parts = Vec::new();
        if self.contains(Self::KILLED) {
            parts.push("killed");
        }
        if self.contains(Self::TIMED_OUT) {
            parts.push("timed-out");
        }
        if self.contains(Self::SPAWN_FAILED) {
            parts.push("spawn-failed");
        }
        if parts.is_empty() {
            "ok".to_string()
        } else {
            parts.join(",")
        }
    }
}

impl fmt::Display for ExitFlags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.describe())
    }
}

/// A protocol message.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Message {
    /// First message of a session. `mode` is a request; the server may refuse it.
    Hello {
        version: u16,
        token: String,
        client: String,
        mode: SessionMode,
        /// 客户端希望以什么身份执行。
        ///
        /// 用 `#[serde]` 之外的方式兼容旧客户端：`from_u8` 不认的值一律当成
        /// [`Elevate::None`]，老客户端不发这个字段时读到的也是 0。
        elevate: Elevate,
        /// 客户端终端的列数。
        ///
        /// **必须在握手时就带过来**：服务端握完手立刻建 PTY，那时候再发
        /// RESIZE 已经晚了——PTY 会按默认的 80x24 建起来，于是远近两端对
        /// 「一行有多宽」的理解不一致，长输出的换行位置就对不上，屏幕上会
        /// 留下上一段的半截旧字（实测踩过，看着像乱码）。
        /// 0 表示客户端没说，服务端用自己的配置。
        cols: u16,
        /// 客户端终端的行数。语义同 [`Message::Hello::cols`]。
        rows: u16,
    },
    /// Handshake accepted. Tells the client what the server actually granted.
    HelloOk {
        version: u16,
        server: String,
        os: String,
        mode: SessionMode,
        cwd: String,
        shell: String,
        /// 本会话的**附身令牌**（32 字节随机数），会话保活用。
        ///
        /// **只在会话创建时经这条已鉴权的信道交给客户端**：它不出现在
        /// [`Message::SessionList`] / [`Message::SessionInfo`] 里，也不写日志。
        /// 没有它就附不回自己的会话（`ATTACH` / `DETACH` / `KILL` 一律校验）。
        ///
        /// 客户端应当**本地持久化**（它是重连后自动附回上次会话的唯一凭据）。
        /// v1 服务端不发这个字段，客户端读到的就是空——空 = 这台执行端不支持
        /// 会话保活，客户端必须据此停止发送 `SESSION_*`（发了会被直接断开）。
        ///
        /// 追加在最后：v1 客户端读到自己的字段就停了，多出来的它看不见。
        attach_token: Vec<u8>,
    },
    /// A request failed, or an asynchronous failure is being reported.
    Error { code: ErrorCode, message: String },
    /// Run one command line.
    Exec {
        cmd: String,
        cwd: Option<String>,
        timeout_ms: u32,
        env: Vec<(String, String)>,
    },
    /// Raw bytes for the running command's stdin.
    Stdin { data: Vec<u8> },
    /// Close the running command's stdin.
    StdinEof,
    /// Terminate the process tree for this correlation id.
    Cancel,
    /// 会话中途切换执行身份。
    ///
    /// **为什么要有这条消息**：常驻解释器是会话开始时起的，身份写在进程上，
    /// 之后改客户端界面上的选择不会有任何效果。要么重连，要么告诉服务端
    /// 「把解释器换成这个身份重开一个」——那就是这条消息。
    ///
    /// exec 模式最简单：每条命令本来就是新进程，改完下一条就是新身份。
    /// shell / PTY 模式要**重启解释器**，所以会丢掉 shell 状态（cd、变量）。
    /// 这和使用者自己 `exit` 再 `su` 是一回事，不是缺陷。
    SetElevate {
        elevate: Elevate,
    },
    /// 身份切换成功，附上现在真正在用的解释器。
    ElevateOk {
        elevate: Elevate,
        shell: String,
    },
    /// 终端窗口大小变了。
    ///
    /// 只在 PTY 会话（安卓上的交互式终端）里有意义：服务端会把它转成
    /// `TIOCSWINSZ`，让远端程序知道该按几列几行排版。
    Resize { cols: u16, rows: u16 },
    /// Liveness probe.
    Ping,
    /// Answer to [`Message::Ping`].
    Pong { echo: Vec<u8> },
    /// Standard output chunk.
    Stdout { data: Vec<u8> },
    /// Standard error chunk.
    Stderr { data: Vec<u8> },
    /// The command finished.
    Exit {
        code: i32,
        duration_ms: u64,
        flags: ExitFlags,
    },
    /// Graceful shutdown request / notification.
    Bye { reason: String },

    // -----------------------------------------------------------------------
    // 文件传输
    //
    // 设计成**和传输层无关**：这一组消息只是字节流上的帧，所以同一套代码
    // 既能跑在蓝牙 RFCOMM 上，也能跑在 WiFi 的 TCP 上。WiFi 那边靠的是
    // 「同时开 N 条连接、每条各自跑一遍这个协议」，所以这里不需要任何
    // 并发概念——每条连接只管自己那一段。
    //
    // 一次只传一个文件（每条连接）。要并行传多个文件就开多条连接。
    // -----------------------------------------------------------------------
    /// 开始写入一个文件。
    ///
    /// `offset` 让传输可以从文件的任意位置开始——分片并行、断点续传都靠它。
    /// 服务端会用 `FileOk` 回一个它**实际**接受的位置。
    FilePut {
        /// 目标路径（相对路径按服务端的接收目录解析）。
        path: String,
        /// 声明的总大小，0 表示未知。
        size: u64,
        /// 从哪个字节开始写。
        offset: u64,
    },
    /// 请求读取一个文件。服务端回 `FileOk` + 若干 `FileData` + `FileEnd`。
    FileGet {
        path: String,
        /// 从哪个字节开始读。
        offset: u64,
        /// 读多少字节，0 表示读到文件尾。
        length: u64,
    },
    /// 文件数据块（两个方向都用）。
    FileData { data: Vec<u8> },
    /// 这个文件传完了。
    FileEnd,
    /// 文件操作成功。写模式下 `size` 是**实际写入的字节数**，
    /// 读模式下是文件总大小；`offset` 是实际生效的起始位置。
    FileOk {
        path: String,
        size: u64,
        offset: u64,
    },
    /// 问一个文件现在多大（不存在就是 0）。
    ///
    /// **断点续传靠它**：接着传之前必须先知道对端已经收了多少字节。
    /// 只记「自己发出去了多少」是不够的——连接断掉时，在途的那部分
    /// 字节到底落盘没有只有对端清楚，按自己记的数续传会**跳过一段数据**。
    FileStat { path: String },

    /// 列一个目录。
    ///
    /// 发送端要能在**不敲命令**的情况下看到对端有什么文件、再决定拿哪个，
    /// 所以单独给一条消息，而不是让界面去解析 `ls` 的输出——
    /// 各家 `ls` 的格式、颜色、时间格式都不一样，解析必然踩坑。
    FileList { path: String },
    /// 目录内容。
    FileListOk {
        path: String,
        entries: Vec<FileEntry>,
    },

    /// 服务端的网络信息。
    ///
    /// **为什么需要它**：发送端走蓝牙连上执行端之后，要在「WiFi 文件传输」
    /// 里填执行端的地址——可蓝牙根本不给 IP，发送端自己无从得知。
    /// 执行端当然知道自己网卡的地址，握手后主动报一声最省事：
    /// 用户连上蓝牙，WiFi 地址就自动填好了，不用去执行端界面上看一眼再手抄。
    NetInfo {
        /// 服务端可用的 IPv4 地址（可能不止一个：WiFi、热点、USB 网卡）。
        addrs: Vec<String>,
        /// WiFi **文件传输**通道的端口，0 = 没开。
        port: u16,
        /// WiFi **终端**通道的端口，0 = 没开。
        ///
        /// 和文件传输分开是有意的：传大文件时会同时开几十条连接（并行分片），
        /// 挤在同一个监听队列上会和终端的交互抢 accept。分两个端口，
        /// 共享一个「怎么找到对方」的地址，互不干扰。
        ///
        /// 追加在最后，是为了**兼容老客户端**：解码器不检查尾部多余字节，
        /// 老客户端读到自己的字段就停了，多出来的这个它看不见。
        terminal_port: u16,
        /// 执行端**自己的**蓝牙名（对方扫描时会看到的名字）。
        ///
        /// 客户端用 IP 直连时本来不知道对面是哪台机器，这个字段让它能把
        /// 设备行显示成真实的设备名，而不是一串地址。
        device_name: String,
        /// 执行端自己的蓝牙地址。
        ///
        /// 安卓对普通应用隐藏了本机地址，执行端要借 root / Shizuku 去读
        /// （见 `android/server` 里的 `localBluetoothIdentity`）；读不到
        /// 就是空串，客户端那边显示成空——**宁可空着也不要瞎编一个**。
        bt_address: String,
    },

    /// 在服务端**就地**复制或移动一个文件 / 目录。
    ///
    /// 用在「浏览对端文件 → 长按 → 复制到某个目录」：文件根本不用离开
    /// 服务端，走这条消息比下载再上传快几个数量级——几十 GB 的东西
    /// 也可能只是一次 rename。
    FileCopy {
        /// 源路径（绝对路径，或相对接收目录）。
        from: String,
        /// 目标路径。给的是**目录**时，会拼上源文件名。
        to: String,
        /// true = 移动（复制完删掉源）；false = 复制。
        move_it: bool,
    },

    // -----------------------------------------------------------------------
    // 会话保活 / 重连续接（**只有 v2 及以上使用**）
    //
    // 解决的问题：连接断了（蓝牙掉线、切后台、换链路）就等于会话没了，
    // 跑了一半的任务跟着被杀。这一组消息让**会话活在执行端**、连接只是
    // 一个可换的「窗口」：断开 = 脱附，重连 = 附回并补齐断线期间的输出。
    //
    // 两个方向都只有 v2 才会发这些 kind。v1 对端收到会直接按未知 kind 断开，
    // 所以客户端**必须先看 HELLO_OK.version**（见 `KEEPALIVE_PROTOCOL_VERSION`）。
    // -----------------------------------------------------------------------
    /// 枚举执行端**还活着**的会话。
    ///
    /// 请求体为空；应答是一条 [`Message::SessionList`]，`sessions` 非空。
    /// 用「空 = 请求 / 非空 = 应答」区分方向，省一个 kind。
    SessionList {
        /// 会话元数据；请求方向为空。
        sessions: Vec<SessionInfo>,
        /// 执行端本次启动的标识（安卓上是 boot id）。
        ///
        /// 客户端拿它区分两件长得一样的事：**一个会话都没有**，到底是
        /// 「会话都被结束了」（boot 没变）还是「执行端重启过，会话跟着没了」
        /// （boot 变了）。空串 = 执行端不报，客户端只能看到「没有会话」。
        ///
        /// 追加在 `sessions` 之后：解码时容错读，老实现不发它。
        boot_id: String,
    },
    /// 一个会话的元数据（作为 [`Message::SessionList`] 的元素，或独立发一条）。
    ///
    /// **不含 `attach_token`**：枚举结果走的是「刚接上、还没附身」的窗口，
    /// 不该把凭据摊在上面。
    SessionInfo {
        info: SessionInfo,
    },
    /// 附回一个会话，并从 `from_seq` 起补齐输出。
    ///
    /// `from_seq` = 客户端**已经显示到**的下一个字节序号（从
    /// [`Message::SessionOk::next_seq`] 或上一次 [`Message::SessionReplay`]
    /// 的 `seq_start + data.len()` 得到）。第一次附传 0。
    ///
    /// 执行端先回一条 [`Message::SessionOk`]（带对齐后的 `next_seq`），
    /// 再回若干 [`Message::SessionReplay`]，然后转入实时转发。
    SessionAttach {
        /// 32 位十六进制会话 id。
        id: String,
        /// 从这个序号（含）开始给。
        from_seq: u64,
        /// **必须**匹配会话创建时下发的 [`Message::HelloOk::attach_token`]。
        token: Vec<u8>,
    },
    /// 从会话上脱附。
    ///
    /// **会话不受影响**：解释器、前台作业、输出落盘全部继续。这就是「断开」
    /// 在 v2 里的全部含义。
    SessionDetach {
        id: String,
        /// 同 [`Message::SessionAttach::token`]。
        token: Vec<u8>,
    },
    /// **真的**结束一个会话：解释器体面退出（不行再杀进程树），日志保留。
    ///
    /// 和 [`Message::SessionDetach`] 的区别就是这条会动手，那条不会。
    SessionKill {
        id: String,
        /// 同 [`Message::SessionAttach::token`]。
        token: Vec<u8>,
    },
    /// 会话输出（回放或实时）。
    ///
    /// `data` 为空 = **纯定位标记**：告诉客户端「我这里从 `seq_start` 开始给你」。
    /// 回放时执行端会先发一条这样的标记，客户端据此知道断线期间有没有丢字节
    /// （`seq_start` 比你请求的 `from_seq` 大 = 确实丢了一段）。
    SessionReplay {
        id: String,
        /// 对齐后**实际**的起始序号——不是客户端请求的那个。
        seq_start: u64,
        /// 原始输出字节（PTY 下 stdout/stderr 已合并）。
        data: Vec<u8>,
    },
    /// 会话类请求的成功应答。
    ///
    /// 失败一律走 [`Message::Error`]（`NotFound` / `Unauthorized` /
    /// `BadRequest`），这样客户端只需要一套错误处理。
    SessionOk {
        id: String,
        /// 这次操作之后，客户端应当记住的「已收到」序号。
        next_seq: u64,
        /// 当前是否有人附着（`ATTACH` 之后必然为 true）。
        attached: bool,
        /// **新建会话时**，这个会话自己的附身令牌（其它操作时为空）。
        ///
        /// 为什么要有它：自动会话用的是**这条连接握手时拿到的**令牌，所以客户端
        /// 一直靠 `HELLO_OK.attach_token` 附身就够了；但
        /// [`Message::SessionNew`] 建出来的会话有**它自己**的令牌，客户端手上
        /// 没有那个值，不告诉它就永远附不回去（会收到 `Unauthorized`）。
        ///
        /// ⚠️ 这是**凭据**：只在「新建成功」这条应答里出现一次，方向是
        /// 服务端 → 客户端。客户端应当把它按会话存起来（和自动会话那条令牌
        /// 一样对待：杀掉 App 也要能接回来）。
        ///
        /// 追加在末尾、容错读：老实现发的 `SESSION_OK` 没有这个字段，
        /// 读不到就是空（= 用连接握手那个令牌）。
        attach_token: Vec<u8>,
        /// ★ 2026-10-07（凭据可选）★：这条会话是不是**开放**的
        /// （`open` = 1 ⇒ 不校验令牌，谁都能附 ✓）。
        ///
        /// 为什么要把这个**事实**回给客户端 ✗：客户端需要知道它**要不要**
        /// 保存并携带令牌 ✓
        /// * `open != 0` ⇒ 客户端**不必**存令牌 ✓ 任何设备直接附就行 ✓
        ///   （这正是用户要的「多设备用同一个会话」✓）；
        /// * `open == 0` ⇒ 照旧存下来 ✓。
        ///
        /// ⚠️ 它同时也是一个**执行端兼容性判据** ✓：老执行端不认识
        /// [`Message::SessionNew::open`] ⇒ 它建的会话一律要凭据 ✓
        /// 而它回的 `SESSION_OK` 里也没有这个字节 ⇒ 客户端读到 0 ✓
        /// ⇒ 客户端就知道「我虽然请求了开放，但这条执行端没照办」✓
        /// 于是照旧存令牌 ✓ 不会出现"客户端以为不用带、执行端却要"的死结 ✓。
        ///
        /// 追加在末尾、容错读 ✓（老实现读不到就是 0 ✓）。
        open: u8,
    },
    /// 清掉一个会话的**磁盘日志**（内存里的 ring 不动）。
    ///
    /// **为什么要单独一条**：客户端早先想用「0 字节上传把日志截断」凑合，
    /// 那是文件传输接口，语义完全不对（而且会把别人正在传的文件当日志截了）。
    /// 日志**不设上限**是用户明确要的，所以清理必须由用户显式触发一次。
    ///
    /// 语义：把 `<session_dir>/sessions/<id>.log` 截断为 0 字节，
    /// `log_start_seq` 抬到**当前总序号**——那之前的字节从此只能靠 ring 回放
    /// （客户端重新 `ATTACH` 时 `SESSION_OK.next_seq` 会把这个事实如实报给它）。
    /// **会话、解释器、ring 都不受影响**。
    SessionClearLog {
        id: String,
        /// 同 [`Message::SessionAttach::token`]。
        token: Vec<u8>,
    },
    /// **主动新建**一条保活会话（用户要的「多任务并行」）。
    ///
    /// ## 为什么要单独一条（2026-10-06 追加）
    ///
    /// 在这之前，执行端只在**握手时**给每条连接建一条自动会话；客户端想要
    /// 第二条会话，唯一的办法是**断开再重连**——代价是整条连接上的其它事情
    /// 全被打断，而且新会话还是「连着连接」的。有了这条消息，客户端可以在
    /// 同一条连接上要第二条、第三条会话，各干各的。
    ///
    /// ## 语义
    ///
    /// * 新会话建好之后是**未附着**状态：**发起请求的这条连接仍然附着在它
    ///   原来那条会话上**，不会自动切过去（要不要切是客户端的事）。
    /// * 它和别的会话一样受保活保护：断开只脱附，没人显式
    ///   [`Message::SessionKill`] 就不许杀。
    /// * 身份（`elevate`）拿不到时**不建**，回 [`Message::Error`]。
    ///   执行端配了「特权会话不保活」时同样不建——降级成「断开就没」的会话
    ///   不是用户要的东西。
    ///
    /// ## 应答
    ///
    /// 1. 一条 [`Message::SessionOk`]，`id` = 新会话 id、`attached` = false，
    ///    并**带上该会话自己的附身令牌**（[`Message::SessionOk::attach_token`]）
    ///    ——客户端以后靠它附回来；
    /// 2. 接着一条 [`Message::SessionInfo`]，带上新会话的完整元数据
    ///    （`own` 恒为 false：它不是「发起本次请求那条连接的自动会话」）。
    ///
    /// 失败一律走 [`Message::Error`]（`BadRequest` / `Denied` / `Internal`）。
    SessionNew {
        /// 新会话的终端列数（0 = 用执行端的配置）。
        cols: u16,
        /// 新会话的终端行数（0 = 用执行端的配置）。
        rows: u16,
        /// 执行身份，编码同 [`Elevate::to_u8`]（0 普通 / 1 root / 2 shizuku）。
        ///
        /// 用裸 `u8` 而不是 [`Elevate`]：这是**追加式**协议改动，
        /// 老执行端读到不认识的取值时按 `Elevate::from_u8(...).unwrap_or_default()`
        /// 退化成「普通身份」，不会因为一个枚举值把整条消息解失败。
        elevate: u8,
        /// **不要凭据**：任何人都能附身到这条会话（0 = 要凭据，默认）。
        ///
        /// ## 为什么要有它（2026-10-07 用户要求）
        ///
        /// 用户原话：「多会话不应该需要凭据才能连接，否则无法在多设备使用同一个
        /// 会话」✓ —— 凭据是**每条会话各自一份**的随机数，只在创建它的那条连接
        /// 的 `SESSION_OK` 里给一次 ✗ 于是另一台设备（或者同一个 App 重装之后）
        /// **拿不到它** ⇒ 那条会话对别的设备就是**永远打不开** ✓
        ///
        /// ## 语义（这是**逐会话**的选择，不是全局开关）
        ///
        /// * `0`（默认）⇒ 与以前**完全一样**：附身/脱附/改名/结束/清日志
        ///   都要带这条会话自己的令牌 ✓ 安全性一点没变 ✓
        /// * 非 `0` ⇒ 这条会话**不设令牌** ✓ 任何连接都能附、脱、改名、
        ///   结束、清日志 ✓（多设备共用一条会话的场景 ✓）
        ///
        /// ⚠️ **由客户端在创建会话时选** ✓（用户的明确要求：「在客户端创建会话
        /// 的时候就能选」✓）。创建之后**不可改** —— 会话的凭据属性一旦建立，
        /// 中途切换会让「谁有权限」变得说不清（与 `attach_token` 建会话时就定下
        /// 是同一个理由 ✓ 见 `SessionInit::attach_token` 的注释 ✓）。
        ///
        /// ⚠️ 用裸 `u8` 而不是 `bool`：追加式改动 + 老执行端兼容 ✓
        /// 老执行端根本不读这个字节 ⇒ 它建出来的会话**一律要凭据** ✓
        /// 而客户端会从 `SESSION_OK` 的 `open` 字段知道执行端到底认不认 ✓
        /// （见 [`Message::SessionOk::open`] ✓）。
        open: u8,
    },
    /// **给会话取个名字**（或者清掉名字）。
    ///
    /// ## 为什么要有它（2026-10-06 追加）
    ///
    /// 名字只是客户端本地的一行字符串的话，**换设备、换客户端就看不见了**：
    /// 用户在手机上把一条会话叫「构建」，坐到电脑前打开同一个执行端，看到的
    /// 还是 32 位十六进制 id。名字是**会话自己的属性**，所以它得存在执行端、
    /// 由执行端下发（见 [`SessionInfo::name`]）。
    ///
    /// ## 语义
    ///
    /// * `name` 为**空串 = 清除名称**（不是「重命名成空字符串」，两者等价，
    ///   但客户端应当把它当「没名字」显示）。
    /// * 执行端**必须清洗**：去首尾空白、去 `\n`/`\r`（行分隔符）、去 `\t`
    ///   （字段分隔符），再按**字符数**截到 24。客户端不该假设一定清过。
    /// * `token` 校验与 [`Message::SessionAttach`] **完全一致**：必须是**这条
    ///   会话自己的**令牌，不是别的会话的。
    ///
    /// ## 应答
    ///
    /// 一条 [`Message::SessionInfo`]，内容是**改名之后**的那条会话（含新名称）。
    /// 客户端据此刷新列表，不需要再问一次。
    ///
    /// ## 失败
    ///
    /// * id 不存在 ⇒ [`Message::Error`] + `NotFound`；
    /// * 令牌不匹配 ⇒ [`Message::Error`] + `Unauthorized`。
    ///
    /// ## 兼容
    ///
    /// **追加式**：老执行端的解码白名单不认识 0x79，会回
    /// `CodecError::UnknownMessage`（不是静默丢弃），客户端据此优雅降级
    /// ——与 [`Message::SessionNew`] 完全一样的处理方式。
    SessionRename {
        /// 32 位十六进制会话 id。
        id: String,
        /// 同 [`Message::SessionAttach::token`]。
        token: Vec<u8>,
        /// 新名称；空串 = 清除。
        name: String,
    },
}

/// 一个保活会话的元数据。
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct SessionInfo {
    /// 32 位十六进制会话 id。
    pub id: String,
    /// 会话创建时间（Unix 秒）。
    pub created_at: u64,
    /// 最后一次产出输出的时间（Unix 秒）。
    pub last_activity: u64,
    /// 会话的执行身份。
    pub elevate: Elevate,
    /// 终端列数 x 行数（PTY 尺寸；管道会话报配置值）。
    pub cols: u16,
    pub rows: u16,
    /// 现在有没有客户端附着。
    pub attached: bool,
    /// 日志文件字节数（**不设上限**，只报大小）。
    pub log_bytes: u64,
    /// 内存环形缓冲里现在有多少字节（上限可配，默认 512 KiB）。
    pub ring_bytes: u64,
    /// 已经产出的**总**字节数 = 下一个字节的序号。
    ///
    /// 客户端用它判断「我落后了多少」：`total_seq - 我记住的 seq`。
    pub total_seq: u64,
    /// 环形缓冲里**最老**的那个字节的序号。
    ///
    /// 客户端记住的 seq 小于它、且大于等于 `log_start_seq`，就要从日志文件补；
    /// 小于 `log_start_seq` 说明那一段日志也被清掉了，只能从最早的可读位置开始。
    pub ring_start_seq: u64,
    /// 日志文件里**第一个**字节的序号（会话重建日志时才会不为 0）。
    pub log_start_seq: u64,
    /// 日志文件的**绝对路径**（客户端打开日志文件用）。
    ///
    /// 执行端建会话时注入的那个目录 + `sessions/<id>.log`。空串 = 这个会话
    /// 没落盘（目录建不出来），客户端应当退化成「只有内存回放」。
    ///
    /// 这只是一个**路径**，不是凭据：`attach_token` 绝不会出现在这里。
    pub log_path: String,
    /// **这一条就是发起本次请求那条连接的自动会话**吗。
    ///
    /// 「自动会话」= 这条连接一连上，服务端就替它建好的那条（客户端一进来
    /// 就该看到提示符）。所以一条 `SESSION_LIST` 应答里**最多只有一行为
    /// `true`**：问的那条连接自己那条。
    ///
    /// ## 为什么需要它（2026-10-06 真机缺陷）
    ///
    /// 客户端要「杀掉 App 再回来接回原会话」：它必须把**自己那条会话的 id**
    /// 和**自己握手拿到的 attach_token** 成对存下来。真机上它挑错了 id
    /// （挑了上一次连接留下的旧会话），却存了这次连接的令牌，下次重连附身
    /// 就被判 `bad attach token`。而在这一列出现之前，客户端**没有任何字段**
    /// 能区分「哪条是这条连接自己新建的」——`attached` 说的是「有没有人附着
    /// 在上面」，不是「是不是你的」；`created_at` 只能靠「挑最新」猜。
    ///
    /// 所以这个字段是**确定判据**，客户端不该再用启发式去猜。
    ///
    /// ⚠️ **离线/别人的会话一律 `false`**：旧会话没人附着、或者附着的是别的
    /// 连接，都不算自己的。
    pub own: bool,
    /// 会话名称（用户取的），空串 = 没有名字。
    ///
    /// ## 为什么放在协议里（2026-10-06 追加）
    ///
    /// 名字如果只存在某一台客户端的本地存储里，**换设备、换客户端就看不见了**：
    /// 用户在手机上把「构建」这个名字给了一条会话，坐到电脑前打开同一个执行端，
    /// 看到的却是 32 位十六进制 id。名称是**会话自己的属性**，所以它跟会话走、
    /// 由执行端保存与下发。
    ///
    /// ## 清洗（执行端负责，见 core 的 `sanitize_session_name`）
    ///
    /// 名称会出现在**字段行**里，所以执行端必须去掉：
    /// * 首尾空白；
    /// * `\n` / `\r`（它们是**行**的分隔符）；
    /// * `\t`（它是**字段**的分隔符——客户端就是按 TAB 切的）。
    ///
    /// 再按**字符数**截到 24（中文一个字算一个）。客户端不该假设执行端一定
    /// 清过：老的、别家的执行端可能原样发回来。
    ///
    /// ## 兼容
    ///
    /// 第 15 个字段，**追加在末尾**。新客户端读老执行端（只有 14 个字段）
    /// 读不到就是空串；老客户端读新执行端时按字段数分支，多一个不认识的字段
    /// 不该崩（安卓那边就是 `f.size < 13` 才丢弃）。
    pub name: String,
}

impl fmt::Display for SessionInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "session {} created={} activity={} elevate={} {}x{} attached={} log={}B ring={}B seq={}..{}",
            self.id,
            self.created_at,
            self.last_activity,
            self.elevate.name(),
            self.cols,
            self.rows,
            self.attached,
            self.log_bytes,
            self.ring_bytes,
            self.ring_start_seq,
            self.total_seq
        )
    }
}

/// 目录里的一项。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct FileEntry {
    /// 文件名（不含路径）。
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    /// 修改时间，Unix 秒；拿不到就是 0。
    pub mtime: u64,
}

const KIND_HELLO: u8 = 0x01;
const KIND_HELLO_OK: u8 = 0x02;
const KIND_ERROR: u8 = 0x03;
const KIND_EXEC: u8 = 0x10;
const KIND_STDIN: u8 = 0x11;
const KIND_STDIN_EOF: u8 = 0x12;
const KIND_CANCEL: u8 = 0x13;
const KIND_RESIZE: u8 = 0x14;
const KIND_PING: u8 = 0x20;
const KIND_PONG: u8 = 0x21;
const KIND_STDOUT: u8 = 0x30;
const KIND_STDERR: u8 = 0x31;
const KIND_EXIT: u8 = 0x32;
const KIND_BYE: u8 = 0x40;
const KIND_FILE_PUT: u8 = 0x50;
const KIND_FILE_GET: u8 = 0x51;
const KIND_FILE_DATA: u8 = 0x52;
const KIND_FILE_END: u8 = 0x53;
const KIND_FILE_OK: u8 = 0x54;
const KIND_FILE_STAT: u8 = 0x55;
const KIND_FILE_LIST: u8 = 0x56;
const KIND_FILE_LIST_OK: u8 = 0x57;
/// 会话中途切换执行身份。
const KIND_SET_ELEVATE: u8 = 0x15;
/// 切换成功。
const KIND_ELEVATE_OK: u8 = 0x16;
const KIND_NET_INFO: u8 = 0x60;
const KIND_FILE_COPY: u8 = 0x58;

// 会话保活（v2）。0x70 起是**新的一段**：以后再加会话类消息接着往后排，
// 不会和命令 / 文件那两段挤在一起。
/// 枚举 / 应答活着的会话。
const KIND_SESSION_LIST: u8 = 0x70;
/// 一条会话元数据。
const KIND_SESSION_INFO: u8 = 0x71;
/// 附回一个会话。
const KIND_SESSION_ATTACH: u8 = 0x72;
/// 从会话上脱附（会话继续活着）。
const KIND_SESSION_DETACH: u8 = 0x73;
/// 真的要了一个会话的命。
const KIND_SESSION_KILL: u8 = 0x74;
/// 会话输出（回放 / 实时）。
const KIND_SESSION_REPLAY: u8 = 0x75;
/// 会话请求成功的应答。
const KIND_SESSION_OK: u8 = 0x76;
/// 清掉会话的磁盘日志（内存里的 ring 不动）。
const KIND_SESSION_CLEAR_LOG: u8 = 0x77;
/// **主动新建**一条保活会话（2026-10-06 追加）。
const KIND_SESSION_NEW: u8 = 0x78;
/// 给会话**改名**（或者说「设置名称」；空串 = 清除）（2026-10-06 追加）。
const KIND_SESSION_RENAME: u8 = 0x79;

impl Message {
    /// Convenience constructor for the opening message.
    pub fn hello(token: impl Into<String>, client: impl Into<String>, mode: SessionMode) -> Self {
        Message::hello_elevated(token, client, mode, Elevate::None)
    }

    /// 同上，但指定执行身份。
    pub fn hello_elevated(
        token: impl Into<String>,
        client: impl Into<String>,
        mode: SessionMode,
        elevate: Elevate,
    ) -> Self {
        Self::hello_sized(token, client, mode, elevate, 0, 0)
    }

    /// 同上，但**连终端尺寸一起带上**。
    ///
    /// 必须握手时给：服务端握手完立刻建 PTY，之后再发 RESIZE 就晚了，
    /// PTY 会按默认 80x24 建起来，两端对行宽的理解不一致——长输出换行
    /// 位置对不上，屏幕上留下半截旧字（看着像乱码）。
    /// `cols`/`rows` 传 0 表示没说，服务端用自己的配置。
    pub fn hello_sized(
        token: impl Into<String>,
        client: impl Into<String>,
        mode: SessionMode,
        elevate: Elevate,
        cols: u16,
        rows: u16,
    ) -> Self {
        Message::Hello {
            version: PROTOCOL_VERSION,
            token: token.into(),
            client: client.into(),
            mode,
            elevate,
            cols,
            rows,
        }
    }

    /// Convenience constructor for a one-shot command.
    pub fn exec(cmd: impl Into<String>) -> Self {
        Message::Exec {
            cmd: cmd.into(),
            cwd: None,
            timeout_ms: 0,
            env: Vec::new(),
        }
    }

    pub fn kind(&self) -> u8 {
        match self {
            Message::Hello { .. } => KIND_HELLO,
            Message::HelloOk { .. } => KIND_HELLO_OK,
            Message::Error { .. } => KIND_ERROR,
            Message::Exec { .. } => KIND_EXEC,
            Message::Stdin { .. } => KIND_STDIN,
            Message::StdinEof => KIND_STDIN_EOF,
            Message::Cancel => KIND_CANCEL,
            Message::SetElevate { .. } => KIND_SET_ELEVATE,
            Message::ElevateOk { .. } => KIND_ELEVATE_OK,
            Message::Resize { .. } => KIND_RESIZE,
            Message::Ping => KIND_PING,
            Message::Pong { .. } => KIND_PONG,
            Message::Stdout { .. } => KIND_STDOUT,
            Message::Stderr { .. } => KIND_STDERR,
            Message::Exit { .. } => KIND_EXIT,
            Message::Bye { .. } => KIND_BYE,
            Message::FilePut { .. } => KIND_FILE_PUT,
            Message::FileGet { .. } => KIND_FILE_GET,
            Message::FileData { .. } => KIND_FILE_DATA,
            Message::FileEnd => KIND_FILE_END,
            Message::FileOk { .. } => KIND_FILE_OK,
            Message::FileStat { .. } => KIND_FILE_STAT,
            Message::FileList { .. } => KIND_FILE_LIST,
            Message::FileListOk { .. } => KIND_FILE_LIST_OK,
            Message::NetInfo { .. } => KIND_NET_INFO,
            Message::FileCopy { .. } => KIND_FILE_COPY,
            Message::SessionList { .. } => KIND_SESSION_LIST,
            Message::SessionInfo { .. } => KIND_SESSION_INFO,
            Message::SessionAttach { .. } => KIND_SESSION_ATTACH,
            Message::SessionDetach { .. } => KIND_SESSION_DETACH,
            Message::SessionKill { .. } => KIND_SESSION_KILL,
            Message::SessionReplay { .. } => KIND_SESSION_REPLAY,
            Message::SessionOk { .. } => KIND_SESSION_OK,
            Message::SessionClearLog { .. } => KIND_SESSION_CLEAR_LOG,
            Message::SessionNew { .. } => KIND_SESSION_NEW,
            Message::SessionRename { .. } => KIND_SESSION_RENAME,
        }
    }

    pub fn kind_name(&self) -> &'static str {
        kind_name(self.kind())
    }

    fn encode_body(&self, out: &mut Vec<u8>) {
        match self {
            Message::Hello {
                version,
                token,
                client,
                mode,
                elevate,
                cols,
                rows,
            } => {
                put_u16(out, *version);
                put_str(out, token);
                put_str(out, client);
                put_u8(out, mode.as_u8());
                put_u8(out, elevate.to_u8());
                // 尺寸追加在最后：老服务端读不到这两个字段，但不会报错。
                put_u16(out, *cols);
                put_u16(out, *rows);
            }
            Message::HelloOk {
                version,
                server,
                os,
                mode,
                cwd,
                shell,
                attach_token,
            } => {
                put_u16(out, *version);
                put_str(out, server);
                put_str(out, os);
                put_u8(out, mode.as_u8());
                put_str(out, cwd);
                put_str(out, shell);
                // 追加在最后：v1 客户端读到 shell 就停了，多出来的字节它看不见
                // （解码器不检查尾部多余字节，见 `read_message` 的说明）。
                put_bytes(out, attach_token);
            }
            Message::Error { code, message } => {
                put_u16(out, code.as_u16());
                put_str(out, message);
            }
            Message::Exec {
                cmd,
                cwd,
                timeout_ms,
                env,
            } => {
                put_str(out, cmd);
                match cwd {
                    Some(c) => {
                        put_u8(out, 1);
                        put_str(out, c);
                    }
                    None => put_u8(out, 0),
                }
                put_u32(out, *timeout_ms);
                put_u32(out, env.len() as u32);
                for (k, v) in env {
                    put_str(out, k);
                    put_str(out, v);
                }
            }
            Message::Stdin { data } => put_bytes(out, data),
            Message::StdinEof => {}
            Message::Cancel => {}
            Message::SetElevate { elevate } => put_u8(out, elevate.to_u8()),
            Message::ElevateOk { elevate, shell } => {
                put_u8(out, elevate.to_u8());
                put_str(out, shell);
            }
            Message::Resize { cols, rows } => {
                put_u16(out, *cols);
                put_u16(out, *rows);
            }
            Message::Ping => {}
            Message::Pong { echo } => put_bytes(out, echo),
            Message::Stdout { data } => put_bytes(out, data),
            Message::Stderr { data } => put_bytes(out, data),
            Message::Exit {
                code,
                duration_ms,
                flags,
            } => {
                put_i32(out, *code);
                put_u64(out, *duration_ms);
                put_u8(out, flags.0);
            }
            Message::Bye { reason } => put_str(out, reason),
            Message::FilePut { path, size, offset } => {
                put_str(out, path);
                put_u64(out, *size);
                put_u64(out, *offset);
            }
            Message::FileGet {
                path,
                offset,
                length,
            } => {
                put_str(out, path);
                put_u64(out, *offset);
                put_u64(out, *length);
            }
            Message::FileData { data } => put_bytes(out, data),
            Message::FileEnd => {}
            Message::FileOk {
                path,
                size,
                offset,
            } => {
                put_str(out, path);
                put_u64(out, *size);
                put_u64(out, *offset);
            }
            Message::FileStat { path } => put_str(out, path),
            Message::FileList { path } => put_str(out, path),
            Message::FileCopy { from, to, move_it } => {
                put_str(out, from);
                put_str(out, to);
                out.push(if *move_it { 1 } else { 0 });
            }
            Message::NetInfo {
                addrs,
                port,
                terminal_port,
                device_name,
                bt_address,
            } => {
                put_u16(out, *port);
                put_u32(out, addrs.len() as u32);
                for a in addrs {
                    put_str(out, a);
                }
                // 追加在最后：老客户端读不到它，但也不会因此出错。
                put_u16(out, *terminal_port);
                // 设备身份也追加在最后，同样是老客户端读不到但不报错。
                put_str(out, device_name);
                put_str(out, bt_address);
            }
            Message::FileListOk { path, entries } => {
                put_str(out, path);
                put_u32(out, entries.len() as u32);
                for e in entries {
                    put_str(out, &e.name);
                    // 一个字节装所有标志位，以后加字段不用改格式。
                    out.push(if e.is_dir { 1 } else { 0 });
                    put_u64(out, e.size);
                    put_u64(out, e.mtime);
                }
            }
            Message::SessionList { sessions, boot_id } => {
                put_u32(out, sessions.len() as u32);
                for s in sessions {
                    put_session_info(out, s);
                }
                // 追加在最后：容错读，老实现读到这儿已经收工了。
                put_str(out, boot_id);
            }
            Message::SessionInfo { info } => put_session_info(out, info),
            Message::SessionAttach { id, from_seq, token } => {
                put_str(out, id);
                put_u64(out, *from_seq);
                put_bytes(out, token);
            }
            Message::SessionDetach { id, token } => {
                put_str(out, id);
                put_bytes(out, token);
            }
            Message::SessionKill { id, token } => {
                put_str(out, id);
                put_bytes(out, token);
            }
            Message::SessionReplay {
                id,
                seq_start,
                data,
            } => {
                put_str(out, id);
                put_u64(out, *seq_start);
                put_bytes(out, data);
            }
            Message::SessionOk {
                id,
                next_seq,
                attached,
                attach_token,
                open,
            } => {
                put_str(out, id);
                put_u64(out, *next_seq);
                out.push(if *attached { 1 } else { 0 });
                // 追加在末尾：老实现读到这儿已经收工了。
                put_bytes(out, attach_token);
                // ★ 2026-10-07（凭据可选）追加：这条会话是不是开放的 ✓
                //   老实现读到 `attach_token` 就收工 ✓ 多一个字节它不读 ✓
                //   所以这个字段对老客户端是"读不到 = 0 = 要凭据" ✓ 安全 ✓
                out.push(*open);
            }
            Message::SessionClearLog { id, token } => {
                put_str(out, id);
                put_bytes(out, token);
            }
            Message::SessionNew {
                cols,
                rows,
                elevate,
                open,
            } => {
                put_u16(out, *cols);
                put_u16(out, *rows);
                out.push(*elevate);
                // ★ 2026-10-07 追加（用户要求：凭据可选、创建时选）✓
                //   追加在最后 ✓ 老执行端的解码读到 `finish()` 之前多一个字节
                //   也不报错（它只读它认识的那几个字段 ✓ 见 decode_body ✓）
                //   —— 但**老执行端不会读它** ⇒ 它建出来的会话一律要凭据 ✓
                //   客户端靠 `SESSION_OK.open` 判断执行端到底认不认 ✓
                out.push(*open);
            }
            Message::SessionRename { id, token, name } => {
                put_str(out, id);
                put_bytes(out, token);
                put_str(out, name);
            }
        }
    }

    fn decode_body(kind: u8, body: &[u8]) -> Result<Message, CodecError> {
        let mut d = Dec::new(body);
        let msg = match kind {
            KIND_HELLO => {
                let version = d.u16("hello.version")?;
                let token = d.string("hello.token")?;
                let client = d.string("hello.client")?;
                let mode_raw = d.u8("hello.mode")?;
                let mode = SessionMode::from_u8(mode_raw).ok_or_else(|| {
                    CodecError::Malformed(format!("unknown session mode {mode_raw}"))
                })?;
                // 不认识的取值一律当成「普通身份」：老客户端不发这个字节时
                // 读到的是 0，更新版客户端发了个更新的值也不该让连接失败。
                let elevate = Elevate::from_u8(d.u8("hello.elevate")?).unwrap_or_default();
                // 容错读：老客户端不发这两个字段，读到 0（= 让服务端用配置）。
                let cols = d.u16("hello.cols").unwrap_or(0);
                let rows = d.u16("hello.rows").unwrap_or(0);
                Message::Hello {
                    version,
                    token,
                    client,
                    mode,
                    elevate,
                    cols,
                    rows,
                }
            }
            KIND_HELLO_OK => {
                let version = d.u16("hello_ok.version")?;
                let server = d.string("hello_ok.server")?;
                let os = d.string("hello_ok.os")?;
                let mode_raw = d.u8("hello_ok.mode")?;
                let mode = SessionMode::from_u8(mode_raw).ok_or_else(|| {
                    CodecError::Malformed(format!("unknown session mode {mode_raw}"))
                })?;
                let cwd = d.string("hello_ok.cwd")?;
                let shell = d.string("hello_ok.shell")?;
                // 容错读：v1 服务端不发这个字段，读到空 = 「这台执行端不支持
                // 会话保活」，客户端据此停发 SESSION_*。
                let attach_token = d.bytes("hello_ok.attach_token").unwrap_or_default();
                Message::HelloOk {
                    version,
                    server,
                    os,
                    mode,
                    cwd,
                    shell,
                    attach_token,
                }
            }
            KIND_ERROR => {
                let raw = d.u16("error.code")?;
                let code = ErrorCode::from_u16(raw)
                    .ok_or_else(|| CodecError::Malformed(format!("unknown error code {raw}")))?;
                let message = d.string("error.message")?;
                Message::Error { code, message }
            }
            KIND_EXEC => {
                let cmd = d.string("exec.cmd")?;
                let cwd = match d.u8("exec.has_cwd")? {
                    0 => None,
                    1 => Some(d.string("exec.cwd")?),
                    other => {
                        return Err(CodecError::Malformed(format!(
                            "exec.has_cwd must be 0 or 1, got {other}"
                        )))
                    }
                };
                let timeout_ms = d.u32("exec.timeout_ms")?;
                let count = d.u32("exec.env_count")?;
                // Each pair needs at least 8 bytes (two empty length prefixes).
                if count as usize > d.remaining() / 8 {
                    return Err(CodecError::Truncated { what: "exec.env" });
                }
                let mut env = Vec::with_capacity(count as usize);
                for _ in 0..count {
                    let k = d.string("exec.env.key")?;
                    let v = d.string("exec.env.value")?;
                    env.push((k, v));
                }
                Message::Exec {
                    cmd,
                    cwd,
                    timeout_ms,
                    env,
                }
            }
            KIND_STDIN => Message::Stdin {
                data: d.bytes("stdin.data")?,
            },
            KIND_STDIN_EOF => Message::StdinEof,
            KIND_CANCEL => Message::Cancel,
            KIND_SET_ELEVATE => {
                let raw = d.u8("set_elevate.elevate")?;
                let elevate = Elevate::from_u8(raw)
                    .ok_or_else(|| CodecError::Malformed(format!("unknown elevate {raw}")))?;
                Message::SetElevate { elevate }
            }
            KIND_ELEVATE_OK => {
                let raw = d.u8("elevate_ok.elevate")?;
                let elevate = Elevate::from_u8(raw)
                    .ok_or_else(|| CodecError::Malformed(format!("unknown elevate {raw}")))?;
                let shell = d.string("elevate_ok.shell")?;
                Message::ElevateOk { elevate, shell }
            }
            KIND_RESIZE => Message::Resize {
                cols: d.u16("resize.cols")?,
                rows: d.u16("resize.rows")?,
            },
            KIND_PING => Message::Ping,
            KIND_PONG => Message::Pong {
                echo: d.bytes("pong.echo")?,
            },
            KIND_STDOUT => Message::Stdout {
                data: d.bytes("stdout.data")?,
            },
            KIND_STDERR => Message::Stderr {
                data: d.bytes("stderr.data")?,
            },
            KIND_EXIT => {
                let code = d.i32("exit.code")?;
                let duration_ms = d.u64("exit.duration_ms")?;
                let flags = ExitFlags(d.u8("exit.flags")?);
                Message::Exit {
                    code,
                    duration_ms,
                    flags,
                }
            }
            KIND_BYE => Message::Bye {
                reason: d.string("bye.reason")?,
            },
            KIND_FILE_PUT => Message::FilePut {
                path: d.string("file.path")?,
                size: d.u64("file.size")?,
                offset: d.u64("file.offset")?,
            },
            KIND_FILE_GET => Message::FileGet {
                path: d.string("file.path")?,
                offset: d.u64("file.offset")?,
                length: d.u64("file.length")?,
            },
            KIND_FILE_DATA => Message::FileData {
                data: d.bytes("file.data")?,
            },
            KIND_FILE_END => Message::FileEnd,
            KIND_FILE_OK => Message::FileOk {
                path: d.string("file.path")?,
                size: d.u64("file.size")?,
                offset: d.u64("file.offset")?,
            },
            KIND_FILE_STAT => Message::FileStat {
                path: d.string("file.path")?,
            },
            KIND_FILE_LIST => Message::FileList {
                path: d.string("file.path")?,
            },
            KIND_FILE_COPY => Message::FileCopy {
                from: d.string("copy.from")?,
                to: d.string("copy.to")?,
                move_it: d.u8("copy.move")? & 1 != 0,
            },
            KIND_NET_INFO => {
                let port = d.u16("net.port")?;
                let count = d.u32("net.count")?;
                let mut addrs = Vec::new();
                for _ in 0..count {
                    addrs.push(d.string("net.addr")?);
                }
                // 容错读：老服务端不发这个字段，读不到就当「没开终端通道」，
                // 客户端用自己存的那个端口补上。**不能因为少一个字段就让整条
                // 消息失败**——那只是地址报得旧一点，却会让握手后的第一条
                // 消息报错。
                let terminal_port = d.u16("net.terminal_port").unwrap_or(0);
                // 同样是容错读：老服务端不报这两个字段。
                let device_name = d.string("net.device_name").unwrap_or_default();
                let bt_address = d.string("net.bt_address").unwrap_or_default();
                Message::NetInfo {
                    addrs,
                    port,
                    terminal_port,
                    device_name,
                    bt_address,
                }
            }
            KIND_FILE_LIST_OK => {
                let path = d.string("file.path")?;
                let count = d.u32("file.count")?;
                // 别信对端报的数量：按帧的实际长度收口，避免一个坏包让我们
                // 去分配一个天文数字的 Vec。
                let mut entries = Vec::new();
                for _ in 0..count {
                    let name = d.string("entry.name")?;
                    let flags = d.u8("entry.flags")?;
                    let size = d.u64("entry.size")?;
                    let mtime = d.u64("entry.mtime")?;
                    entries.push(FileEntry {
                        name,
                        is_dir: flags & 1 != 0,
                        size,
                        mtime,
                    });
                }
                Message::FileListOk { path, entries }
            }
            KIND_SESSION_LIST => {
                let count = d.u32("session.count")?;
                // 别信对端报的数量：按帧的实际长度收口。一条元数据最少 60 字节，
                // 拿它当分母，一个坏包就没法让我们去分配天文数字的 Vec。
                if count as usize > d.remaining() / 60 + 1 {
                    return Err(CodecError::Truncated { what: "session.list" });
                }
                let mut sessions = Vec::with_capacity(count.min(64) as usize);
                for _ in 0..count {
                    sessions.push(read_session_info(&mut d)?);
                }
                // 容错读：老实现不发这个字段（请求方向本来也是空的）。
                let boot_id = d.string("session.boot_id").unwrap_or_default();
                Message::SessionList { sessions, boot_id }
            }
            KIND_SESSION_INFO => Message::SessionInfo {
                info: read_session_info(&mut d)?,
            },
            KIND_SESSION_ATTACH => Message::SessionAttach {
                id: d.string("session.id")?,
                from_seq: d.u64("session.from_seq")?,
                token: d.bytes("session.token")?,
            },
            KIND_SESSION_DETACH => Message::SessionDetach {
                id: d.string("session.id")?,
                token: d.bytes("session.token")?,
            },
            KIND_SESSION_KILL => Message::SessionKill {
                id: d.string("session.id")?,
                token: d.bytes("session.token")?,
            },
            KIND_SESSION_REPLAY => Message::SessionReplay {
                id: d.string("session.id")?,
                seq_start: d.u64("session.seq_start")?,
                data: d.bytes("session.data")?,
            },
            KIND_SESSION_OK => Message::SessionOk {
                id: d.string("session.id")?,
                next_seq: d.u64("session.next_seq")?,
                attached: d.u8("session.attached")? & 1 != 0,
                // 容错读：老实现不发这个字段（只有「新建会话」那条应答才有）。
                attach_token: d.bytes("session.attach_token").unwrap_or_default(),
                // ★ 2026-10-07（凭据可选）✓ 容错读：老执行端不发 ⇒ 读到 0 ✓
                //   = 「这条要凭据」✓ 客户端照旧存令牌 ✓ 不会误以为不用带 ✓。
                open: d.u8("session.open").unwrap_or(0),
            },
            KIND_SESSION_CLEAR_LOG => Message::SessionClearLog {
                id: d.string("session.id")?,
                token: d.bytes("session.token")?,
            },
            KIND_SESSION_NEW => Message::SessionNew {
                cols: d.u16("session.cols")?,
                rows: d.u16("session.rows")?,
                elevate: d.u8("session.elevate")?,
                // ★ 2026-10-07 追加（凭据可选）✓ **容错读**：老客户端不发这个
                //   字节 ⇒ 读到 0 ⇒ 建出来的会话要凭据 ✓ 与以前完全一样 ✓。
                open: d.u8("session.open").unwrap_or(0),
            },
            KIND_SESSION_RENAME => Message::SessionRename {
                id: d.string("session.id")?,
                token: d.bytes("session.token")?,
                name: d.string("session.name")?,
            },
            other => return Err(CodecError::UnknownMessage(other)),
        };
        d.finish()?;
        Ok(msg)
    }
}

pub fn kind_name(kind: u8) -> &'static str {
    match kind {
        KIND_HELLO => "HELLO",
        KIND_HELLO_OK => "HELLO_OK",
        KIND_ERROR => "ERROR",
        KIND_EXEC => "EXEC",
        KIND_STDIN => "STDIN",
        KIND_STDIN_EOF => "STDIN_EOF",
        KIND_CANCEL => "CANCEL",
        KIND_SET_ELEVATE => "SET_ELEVATE",
        KIND_ELEVATE_OK => "ELEVATE_OK",
        KIND_RESIZE => "RESIZE",
        KIND_PING => "PING",
        KIND_PONG => "PONG",
        KIND_STDOUT => "STDOUT",
        KIND_STDERR => "STDERR",
        KIND_EXIT => "EXIT",
        KIND_BYE => "BYE",
        KIND_FILE_PUT => "FILE_PUT",
        KIND_FILE_GET => "FILE_GET",
        KIND_FILE_DATA => "FILE_DATA",
        KIND_FILE_END => "FILE_END",
        KIND_FILE_OK => "FILE_OK",
        KIND_FILE_STAT => "FILE_STAT",
        KIND_FILE_LIST => "FILE_LIST",
        KIND_FILE_LIST_OK => "FILE_LIST_OK",
        KIND_NET_INFO => "NET_INFO",
        KIND_FILE_COPY => "FILE_COPY",
        KIND_SESSION_LIST => "SESSION_LIST",
        KIND_SESSION_INFO => "SESSION_INFO",
        KIND_SESSION_ATTACH => "SESSION_ATTACH",
        KIND_SESSION_DETACH => "SESSION_DETACH",
        KIND_SESSION_KILL => "SESSION_KILL",
        KIND_SESSION_REPLAY => "SESSION_REPLAY",
        KIND_SESSION_OK => "SESSION_OK",
        KIND_SESSION_CLEAR_LOG => "SESSION_CLEAR_LOG",
        KIND_SESSION_NEW => "SESSION_NEW",
        KIND_SESSION_RENAME => "SESSION_RENAME",
        _ => "UNKNOWN",
    }
}

/// 会话元数据的线格式（`SessionList` 的每个元素、以及独立的 `SessionInfo`）。
fn put_session_info(out: &mut Vec<u8>, s: &SessionInfo) {
    put_str(out, &s.id);
    put_u64(out, s.created_at);
    put_u64(out, s.last_activity);
    put_u8(out, s.elevate.to_u8());
    put_u16(out, s.cols);
    put_u16(out, s.rows);
    out.push(if s.attached { 1 } else { 0 });
    put_u64(out, s.log_bytes);
    put_u64(out, s.ring_bytes);
    put_u64(out, s.total_seq);
    put_u64(out, s.ring_start_seq);
    put_u64(out, s.log_start_seq);
    put_str(out, &s.log_path);
    // 第 14 个字段（2026-10-06 追加）：这一条是不是请求方自己的自动会话。
    // 追加在末尾，前 13 个字段的次序与含义一个都没动。
    out.push(if s.own { 1 } else { 0 });
    // 第 15 个字段（2026-10-06 追加）：会话名称，空串 = 没有名字。
    // 同样追加在末尾，前 14 个一个都没动。
    put_str(out, &s.name);
}

fn read_session_info(d: &mut Dec<'_>) -> Result<SessionInfo, CodecError> {
    let id = d.string("session.id")?;
    let created_at = d.u64("session.created_at")?;
    let last_activity = d.u64("session.last_activity")?;
    // 不认识的取值当普通身份：和 HELLO 里对 elevate 的宽容策略一致。
    let elevate = Elevate::from_u8(d.u8("session.elevate")?).unwrap_or_default();
    let cols = d.u16("session.cols")?;
    let rows = d.u16("session.rows")?;
    let attached = d.u8("session.attached")? & 1 != 0;
    let log_bytes = d.u64("session.log_bytes")?;
    let ring_bytes = d.u64("session.ring_bytes")?;
    let total_seq = d.u64("session.total_seq")?;
    let ring_start_seq = d.u64("session.ring_start_seq")?;
    let log_start_seq = d.u64("session.log_start_seq")?;
    // 容错读：v2 早期实现没报这个字段，读不到就是空串（= 没落盘）。
    let log_path = d.string("session.log_path").unwrap_or_default();
    // ⚠️ **必须容错，不能用 `?`**（2026-10-06 追加 `own` 时特意确认过）：
    // `Dec` 是**顺序读**的，老执行端不发这第 14 个字节时，`?` 会让整个
    // `read_session_info` 失败 ⇒ 连累**整条 `SESSION_LIST` 解析失败** ⇒
    // 客户端一个会话都看不到（而不是退化成「不知道是不是自己的」）。
    // 读不到就 false = 「不是你的」，客户端照旧走它自己的兜底。
    let own = d.u8("session.own").map(|b| b & 1 != 0).unwrap_or(false);
    // 第 15 个字段（2026-10-06 追加）：「会话名称」。
    // ⚠️ 同样**必须容错**，理由与上面 `own` 一模一样：老执行端只发 14 个字段，
    // 用 `?` 会让整条 `SESSION_LIST` 解析失败。读不到就是**没有名字**（空串）——
    // 这也是「老执行端上的会话」唯一正确的解释：它根本没有名字这个概念。
    let name = d.string("session.name").unwrap_or_default();
    Ok(SessionInfo {
        id,
        created_at,
        last_activity,
        elevate,
        cols,
        rows,
        attached,
        log_bytes,
        ring_bytes,
        total_seq,
        ring_start_seq,
        log_start_seq,
        log_path,
        own,
        name,
    })
}

/// A message plus the correlation id it belongs to.
///
/// The server echoes the id of a request in every message it emits for that
/// request, which is what lets several commands stream concurrently over one
/// connection.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Envelope {
    pub id: u32,
    pub message: Message,
}

impl Envelope {
    pub fn new(id: u32, message: Message) -> Self {
        Envelope { id, message }
    }

    pub fn kind_name(&self) -> &'static str {
        self.message.kind_name()
    }
}

/// Read one envelope, or `None` at a clean end of stream.
pub fn read_message<R: Read + ?Sized>(
    r: &mut R,
    max_frame: u32,
) -> Result<Option<Envelope>, CodecError> {
    let payload = match read_frame(r, max_frame)? {
        Some(p) => p,
        None => return Ok(None),
    };
    if payload.len() < 5 {
        return Err(CodecError::Truncated {
            what: "message header (kind + id)",
        });
    }
    let kind = payload[0];
    let id = u32::from_be_bytes([payload[1], payload[2], payload[3], payload[4]]);
    let message = Message::decode_body(kind, &payload[5..])?;
    Ok(Some(Envelope { id, message }))
}

/// Serialise and send one envelope. Returns the bytes written.
pub fn write_message<W: Write + ?Sized>(w: &mut W, env: &Envelope) -> Result<usize, CodecError> {
    let mut payload = Vec::with_capacity(64);
    payload.push(env.message.kind());
    payload.extend_from_slice(&env.id.to_be_bytes());
    env.message.encode_body(&mut payload);
    write_frame(w, &payload)
}

/// Decode a payload without any transport, used by tests and by tools that want
/// to inspect a captured stream.
pub fn decode_payload(payload: &[u8]) -> Result<Envelope, CodecError> {
    if payload.len() < 5 {
        return Err(CodecError::Truncated {
            what: "message header (kind + id)",
        });
    }
    let kind = payload[0];
    let id = u32::from_be_bytes([payload[1], payload[2], payload[3], payload[4]]);
    let message = Message::decode_body(kind, &payload[5..])?;
    Ok(Envelope { id, message })
}

/// Take one whole frame out of an in-memory buffer, leaving a partial frame
/// behind for the next call.
///
/// This is what a client needs when it wants to drain "everything that has
/// arrived so far" without risking a desynchronised stream: a partial frame
/// simply stays buffered. Returns `Ok(None)` when the buffer does not yet hold a
/// complete frame.
pub fn take_frame(buf: &mut Vec<u8>, max_frame: u32) -> Result<Option<Envelope>, CodecError> {
    if buf.len() < 4 {
        return Ok(None);
    }
    let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let max = max_frame.clamp(crate::codec::MIN_MAX_FRAME, crate::codec::MAX_FRAME_LIMIT);
    if len == 0 {
        return Err(CodecError::Malformed("zero-length frame".to_string()));
    }
    if len > max {
        return Err(CodecError::FrameTooLarge { len, max });
    }
    let total = 4 + len as usize;
    if buf.len() < total {
        return Ok(None);
    }
    let payload: Vec<u8> = buf[4..total].to_vec();
    buf.drain(..total);
    decode_payload(&payload).map(Some)
}

/// Encode an envelope to a bare payload, used by tests.
pub fn encode_payload(env: &Envelope) -> Vec<u8> {
    let mut payload = Vec::with_capacity(64);
    payload.push(env.message.kind());
    payload.extend_from_slice(&env.id.to_be_bytes());
    env.message.encode_body(&mut payload);
    payload
}

// ---------------------------------------------------------------------------
// primitive encoding helpers
// ---------------------------------------------------------------------------

fn put_u8(out: &mut Vec<u8>, v: u8) {
    out.push(v);
}

fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn put_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_u32(out, b.len() as u32);
    out.extend_from_slice(b);
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    put_bytes(out, s.as_bytes());
}

struct Dec<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Dec<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Dec { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn take(&mut self, n: usize, what: &'static str) -> Result<&'a [u8], CodecError> {
        if self.remaining() < n {
            return Err(CodecError::Truncated { what });
        }
        let slice = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(slice)
    }

    fn u8(&mut self, what: &'static str) -> Result<u8, CodecError> {
        Ok(self.take(1, what)?[0])
    }

    fn u16(&mut self, what: &'static str) -> Result<u16, CodecError> {
        let b = self.take(2, what)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    fn u32(&mut self, what: &'static str) -> Result<u32, CodecError> {
        let b = self.take(4, what)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self, what: &'static str) -> Result<u64, CodecError> {
        let b = self.take(8, what)?;
        Ok(u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
    }

    fn i32(&mut self, what: &'static str) -> Result<i32, CodecError> {
        Ok(self.u32(what)? as i32)
    }

    fn bytes(&mut self, what: &'static str) -> Result<Vec<u8>, CodecError> {
        let len = self.u32(what)? as usize;
        Ok(self.take(len, what)?.to_vec())
    }

    fn string(&mut self, what: &'static str) -> Result<String, CodecError> {
        let raw = self.bytes(what)?;
        String::from_utf8(raw).map_err(|_| CodecError::InvalidUtf8(what))
    }

    fn finish(self) -> Result<(), CodecError> {
        if self.remaining() != 0 {
            Err(CodecError::TrailingBytes {
                count: self.remaining(),
            })
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn all_messages() -> Vec<Message> {
        vec![
            Message::Hello {
                version: PROTOCOL_VERSION,
                token: "s3cr3t".into(),
                client: "android-pixel".into(),
                mode: SessionMode::Exec,
                elevate: Elevate::Shizuku,
                cols: 100,
                rows: 40,
            },
            Message::HelloOk {
                version: PROTOCOL_VERSION,
                server: "bsh-server 0.1.0".into(),
                os: "windows/x86_64".into(),
                mode: SessionMode::Shell,
                cwd: "C:\\Users\\me".into(),
                shell: "cmd.exe".into(),
                attach_token: (0u8..32).collect(),
            },
            Message::Error {
                code: ErrorCode::Denied,
                message: "denied by policy: shutdown".into(),
            },
            Message::Exec {
                cmd: "dir /b".into(),
                cwd: Some("C:\\".into()),
                timeout_ms: 2500,
                env: vec![
                    ("PATH".into(), "C:\\Windows".into()),
                    ("EMPTY".into(), String::new()),
                ],
            },
            Message::Exec {
                cmd: "whoami".into(),
                cwd: None,
                timeout_ms: 0,
                env: Vec::new(),
            },
            Message::Stdin {
                data: vec![0, 1, 2, 254, 255],
            },
            Message::StdinEof,
            Message::Cancel,
            Message::Resize {
                cols: 120,
                rows: 40,
            },
            Message::Ping,
            Message::Pong {
                echo: b"pong".to_vec(),
            },
            Message::Stdout {
                data: "中文输出\n".as_bytes().to_vec(),
            },
            Message::Stderr {
                data: Vec::new(),
            },
            Message::Exit {
                code: -1073741510,
                duration_ms: 12_345,
                flags: ExitFlags::empty().with(ExitFlags::KILLED).with(ExitFlags::TIMED_OUT),
            },
            Message::Bye {
                reason: "client going away".into(),
            },
            Message::FilePut {
                path: "docs/报告.txt".into(),
                size: 1 << 40,
                offset: 4096,
            },
            Message::FileGet {
                path: "/sdcard/1.bin".into(),
                offset: 0,
                length: 0,
            },
            Message::FileData {
                data: vec![0, 1, 2, 253, 254, 255],
            },
            Message::FileEnd,
            Message::FileOk {
                path: "docs/报告.txt".into(),
                size: 123_456,
                offset: 4096,
            },
            Message::FileStat {
                path: "/sdcard/1.bin".into(),
            },
            Message::FileList {
                path: "/sdcard".into(),
            },
            Message::NetInfo {
                addrs: vec!["192.168.10.7".into(), "172.20.10.1".into()],
                port: 8899,
                terminal_port: 8900,
                device_name: "Xiaomi 13".into(),
                bt_address: "DC:6A:E7:29:31:44".into(),
            },
            Message::FileCopy {
                from: "/sdcard/a.apk".into(),
                to: "/sdcard/Backup".into(),
                move_it: false,
            },
            Message::FileListOk {
                path: "/sdcard".into(),
                entries: vec![
                    FileEntry {
                        name: "Download".into(),
                        is_dir: true,
                        size: 4096,
                        mtime: 1_700_000_000,
                    },
                    FileEntry {
                        name: "原神-6.7.0.apk".into(),
                        is_dir: false,
                        size: 466_303_608,
                        mtime: 1_700_000_001,
                    },
                ],
            },
            // --- 会话保活（v2）------------------------------------------------
            Message::SessionList {
                sessions: vec![session_info("0123456789abcdef0123456789abcdef")],
                boot_id: "5f2c1a7e-0d3b-4c9a-9f11-7a2b3c4d5e6f".into(),
            },
            // 请求方向：空列表 + 空 boot id。
            Message::SessionList {
                sessions: Vec::new(),
                boot_id: String::new(),
            },
            Message::SessionInfo {
                info: session_info("fedcba9876543210fedcba9876543210"),
            },
            Message::SessionAttach {
                id: "0123456789abcdef0123456789abcdef".into(),
                from_seq: 4096,
                token: (0u8..32).collect(),
            },
            Message::SessionDetach {
                id: "0123456789abcdef0123456789abcdef".into(),
                token: (0u8..32).collect(),
            },
            Message::SessionKill {
                id: "0123456789abcdef0123456789abcdef".into(),
                token: vec![0xFF; 32],
            },
            // 回放数据块。
            Message::SessionReplay {
                id: "0123456789abcdef0123456789abcdef".into(),
                seq_start: 1234,
                data: "总目录 中文输出\r\n".as_bytes().to_vec(),
            },
            // 纯定位标记：data 为空。
            Message::SessionReplay {
                id: "0123456789abcdef0123456789abcdef".into(),
                seq_start: 0,
                data: Vec::new(),
            },
            Message::SessionOk {
                id: "0123456789abcdef0123456789abcdef".into(),
                next_seq: 987_654,
                attached: true,
                // 非空：让往返测试真的覆盖「新建会话要把令牌带回去」这条。
                attach_token: vec![9u8; 32],
                // 2026-10-07（凭据可选）：1 = 这条会话开放（不校验令牌）。
                open: 1,
            },
            // 再覆盖一次默认：0 = 要凭据（老执行端的表现）。
            Message::SessionOk {
                id: "0123456789abcdef0123456789abcdef".into(),
                next_seq: 1,
                attached: false,
                attach_token: Vec::new(),
                open: 0,
            },
            Message::SessionClearLog {
                id: "0123456789abcdef0123456789abcdef".into(),
                token: vec![7u8; 32],
            },
            // 主动新建一条会话（2026-10-06）。
            Message::SessionNew {
                cols: 120,
                rows: 40,
                elevate: 2,
                // 2026-10-07：凭据可选，1 = 开放会话（谁都能附）。
                open: 1,
            },
            // 再覆盖一次默认值：0 = 要凭据（与老客户端发的完全一样）。
            Message::SessionNew {
                cols: 80,
                rows: 24,
                elevate: 0,
                open: 0,
            },
            // 改名（2026-10-06）。名称用中文，顺带覆盖「按字符数而不是字节数」
            // 那条约定在编解码上的表现。
            Message::SessionRename {
                id: "0123456789abcdef0123456789abcdef".into(),
                token: vec![7u8; 32],
                name: "构建 环境".into(),
            },
            // 清除名称：空串也是一种合法请求。
            Message::SessionRename {
                id: "0123456789abcdef0123456789abcdef".into(),
                token: vec![7u8; 32],
                name: String::new(),
            },
        ]
    }

    fn session_info(id: &str) -> SessionInfo {
        SessionInfo {
            id: id.to_string(),
            created_at: 1_700_000_000,
            last_activity: 1_700_000_123,
            elevate: Elevate::Shizuku,
            cols: 120,
            rows: 40,
            attached: true,
            log_bytes: 12_345_678,
            ring_bytes: 512 * 1024,
            total_seq: 987_654,
            ring_start_seq: 475_270,
            log_start_seq: 0,
            log_path: "/data/data/com.bshell/files/sessions/0123456789abcdef0123456789abcdef.log"
                .to_string(),
            // 第 14 个字段：这份用例里它是「请求方自己的会话」。
            own: true,
            // 第 15 个字段：名称。用中文，覆盖「按字符数」那条约定。
            name: "构建 环境".to_string(),
        }
    }

    #[test]
    fn every_message_roundtrips_through_a_stream() {
        for (i, msg) in all_messages().into_iter().enumerate() {
            let env = Envelope::new(0xDEAD_BEEF, msg.clone());
            let mut wire = Vec::new();
            write_message(&mut wire, &env).unwrap();
            let mut cursor = Cursor::new(wire);
            let got = read_message(&mut cursor, crate::codec::DEFAULT_MAX_FRAME)
                .unwrap()
                .unwrap();
            assert_eq!(got, env, "message #{i} ({}) did not roundtrip", msg.kind_name());
        }
    }

    /// 中途切换身份这条消息要能原样往返——它是「随时切换」的全部依据。
    #[test]
    fn set_elevate_round_trip() {
        for elevate in [Elevate::None, Elevate::Root, Elevate::Shizuku] {
            let env = Envelope::new(7, Message::SetElevate { elevate });
            let payload = encode_payload(&env);
            assert_eq!(decode_payload(&payload).unwrap(), env);
        }
        let env = Envelope::new(
            8,
            Message::ElevateOk {
                elevate: Elevate::Shizuku,
                shell: "librish.so (sh)".to_string(),
            },
        );
        let payload = encode_payload(&env);
        assert_eq!(decode_payload(&payload).unwrap(), env);
    }    #[test]
    fn payload_helpers_agree_with_stream_helpers() {
        for msg in all_messages() {
            let env = Envelope::new(7, msg);
            let payload = encode_payload(&env);
            assert_eq!(decode_payload(&payload).unwrap(), env);
        }
    }

    #[test]
    fn trailing_bytes_are_rejected() {
        let env = Envelope::new(1, Message::Ping);
        let mut payload = encode_payload(&env);
        payload.push(0);
        assert!(matches!(
            decode_payload(&payload),
            Err(CodecError::TrailingBytes { count: 1 })
        ));
    }

    #[test]
    fn unknown_kind_is_rejected() {
        let payload = vec![0xEE, 0, 0, 0, 1];
        assert!(matches!(
            decode_payload(&payload),
            Err(CodecError::UnknownMessage(0xEE))
        ));
    }

    /// 新增的 6 条会话消息**必须**是白名单里的，不能被当成未知 kind 拒掉。
    #[test]
    fn session_kinds_are_known() {
        for kind in [
            KIND_SESSION_LIST,
            KIND_SESSION_INFO,
            KIND_SESSION_ATTACH,
            KIND_SESSION_DETACH,
            KIND_SESSION_KILL,
            KIND_SESSION_REPLAY,
            KIND_SESSION_OK,
            KIND_SESSION_CLEAR_LOG,
            // 2026-10-06 追加。**漏了它**在真机上就是「新建会话失败：
            // unexpected UNKNOWN message」——这条用例就是防这个的。
            KIND_SESSION_NEW,
            // 2026-10-06 追加：改名。
            KIND_SESSION_RENAME,
        ] {
            assert_ne!(kind_name(kind), "UNKNOWN", "kind 0x{kind:02x} is not mapped");
        }
        // 0x6F（命令段之后）与 **0x7A**（会话段当前最后一个之后）仍然属于
        // 「这一版不认识」。⚠️ 这里**故意用紧邻的下一个号**，而不是随便一个
        // 远端的值：将来谁把 0x7A 分出去，这条用例会当场红，提醒他回来改。
        //
        // 这个设计意图已经**兑现过一次**：上一版这里写的是 0x79，0x79 被
        // `SESSION_RENAME` 占用时它确实当场红了，于是换成 0x7A。
        for kind in [0x6F, 0x7A] {
            let payload = vec![kind, 0, 0, 0, 1];
            assert!(matches!(
                decode_payload(&payload),
                Err(CodecError::UnknownMessage(k)) if k == kind
            ));
        }
    }

    /// 版本常量之间的关系：服务端接受 v1 与 v2，保活要从 v2 起。
    #[test]
    fn version_constants_are_consistent() {
        assert_eq!(PROTOCOL_VERSION, KEEPALIVE_PROTOCOL_VERSION);
        assert!(MIN_PROTOCOL_VERSION < KEEPALIVE_PROTOCOL_VERSION);
        assert_eq!(ATTACH_TOKEN_LEN, 32);
    }

    /// **v1 客户端读 v2 服务端的 `HELLO_OK` 不能出错。**
    ///
    /// v1 的解码器读到 `shell` 就停了，多出来的 `attach_token` 字段它看不见
    /// ——这正是「旧客户端不能被新服务端打死」的全部依据。
    #[test]
    fn a_v1_reader_ignores_the_new_hello_ok_field() {
        let env = Envelope::new(
            0,
            Message::HelloOk {
                version: PROTOCOL_VERSION,
                server: "bsh-server 0.1.0".into(),
                os: "android/aarch64".into(),
                mode: SessionMode::Shell,
                cwd: "/sdcard".into(),
                shell: "sh".into(),
                attach_token: (0u8..32).collect(),
            },
        );
        let payload = encode_payload(&env);
        // 把 attach_token 那段（4 字节长度 + 32 字节）砍掉，模拟 v1 的帧。
        let v1_payload = &payload[..payload.len() - 36];
        let decoded = decode_payload(v1_payload).expect("v1 帧必须能解开");
        match decoded.message {
            Message::HelloOk {
                shell,
                attach_token,
                ..
            } => {
                assert_eq!(shell, "sh");
                // 读不到 = 空 = 「这台执行端不支持保活」。
                assert!(attach_token.is_empty());
            }
            other => panic!("expected HELLO_OK, got {other:?}"),
        }
    }

    /// 反过来：v2 的 `HELLO_OK` 带上令牌必须原样往返（一个字节都不能错）。
    #[test]
    fn the_attach_token_survives_a_roundtrip_byte_for_byte() {
        let token: Vec<u8> = (0u8..32).map(|i| i.wrapping_mul(7)).collect();
        let env = Envelope::new(
            0,
            Message::HelloOk {
                version: PROTOCOL_VERSION,
                server: "s".into(),
                os: "o".into(),
                mode: SessionMode::Exec,
                cwd: "c".into(),
                shell: "sh".into(),
                attach_token: token.clone(),
            },
        );
        let decoded = decode_payload(&encode_payload(&env)).unwrap();
        match decoded.message {
            Message::HelloOk { attach_token, .. } => assert_eq!(attach_token, token),
            other => panic!("expected HELLO_OK, got {other:?}"),
        }
    }

    /// 会话消息的尾部多余字节**必须**被拒：这些消息带令牌和偏移，
    /// 静默容忍尾部垃圾就等于容忍一个被篡改的包。
    #[test]
    fn session_messages_reject_trailing_bytes() {
        let env = Envelope::new(
            1,
            Message::SessionAttach {
                id: "a".repeat(32),
                from_seq: 7,
                token: vec![1, 2, 3],
            },
        );
        let mut payload = encode_payload(&env);
        payload.push(0);
        assert!(matches!(
            decode_payload(&payload),
            Err(CodecError::TrailingBytes { count: 1 })
        ));
    }

    /// 会话列表里报的数量不能让我们分配一个天文数字的 Vec。
    #[test]
    fn a_session_count_cannot_force_a_huge_allocation() {
        let mut payload = vec![KIND_SESSION_LIST, 0, 0, 0, 1];
        payload.extend_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
        assert!(matches!(
            decode_payload(&payload),
            Err(CodecError::Truncated { .. })
        ));
    }

    /// 会话 id 是字符串：非法 UTF-8 要报错，不能悄悄变成空串（那会指向错误的会话）。
    #[test]
    fn an_invalid_session_id_is_rejected() {
        let mut payload = vec![KIND_SESSION_ATTACH, 0, 0, 0, 1];
        payload.extend_from_slice(&2u32.to_be_bytes());
        payload.extend_from_slice(&[0xFF, 0xFE]);
        payload.extend_from_slice(&0u64.to_be_bytes()); // from_seq
        payload.extend_from_slice(&0u32.to_be_bytes()); // 空令牌
        assert!(matches!(
            decode_payload(&payload),
            Err(CodecError::InvalidUtf8(_))
        ));
    }

    #[test]
    fn truncated_bodies_are_rejected_not_panicking() {
        // Walk every prefix of every message; decoding must never panic.
        for msg in all_messages() {
            let payload = encode_payload(&Envelope::new(3, msg.clone()));
            for cut in 0..payload.len() {
                let _ = decode_payload(&payload[..cut]);
            }
            // Flipping single bytes must not panic either.
            for i in 0..payload.len() {
                let mut corrupt = payload.clone();
                corrupt[i] ^= 0xFF;
                let _ = decode_payload(&corrupt);
            }
        }
    }

    #[test]
    fn absurd_length_prefix_is_not_allocated() {
        // STDOUT with a claimed length of u32::MAX but no payload.
        let payload = vec![KIND_STDOUT, 0, 0, 0, 1, 0xFF, 0xFF, 0xFF, 0xFF];
        assert!(matches!(
            decode_payload(&payload),
            Err(CodecError::Truncated { .. })
        ));
    }

    #[test]
    fn env_count_cannot_force_a_huge_allocation() {
        let mut payload = vec![KIND_EXEC, 0, 0, 0, 1];
        payload.extend_from_slice(&0u32.to_be_bytes()); // empty cmd
        payload.push(0); // no cwd
        payload.extend_from_slice(&0u32.to_be_bytes()); // timeout
        payload.extend_from_slice(&0xFFFF_FFFFu32.to_be_bytes()); // env count
        assert!(matches!(
            decode_payload(&payload),
            Err(CodecError::Truncated { .. })
        ));
    }

    #[test]
    fn invalid_utf8_string_is_rejected() {
        let mut payload = vec![KIND_STDOUT, 0, 0, 0, 1];
        payload.extend_from_slice(&2u32.to_be_bytes());
        payload.extend_from_slice(&[0xFF, 0xFE]);
        // Stdout is a byte blob, so this is fine; Error.message is a string.
        assert!(decode_payload(&payload).is_ok());

        let mut payload = vec![KIND_BYE, 0, 0, 0, 1];
        payload.extend_from_slice(&2u32.to_be_bytes());
        payload.extend_from_slice(&[0xFF, 0xFE]);
        assert!(matches!(
            decode_payload(&payload),
            Err(CodecError::InvalidUtf8(_))
        ));
    }

    #[test]
    fn take_frame_waits_for_a_complete_frame() {
        let max = crate::codec::DEFAULT_MAX_FRAME;

        let mut empty = Vec::new();
        assert!(take_frame(&mut empty, max).unwrap().is_none());

        // A truncated header is not an error, just not enough data yet.
        let mut partial_header = vec![0u8, 0];
        assert!(take_frame(&mut partial_header, max).unwrap().is_none());
        assert_eq!(partial_header, vec![0u8, 0], "nothing may be consumed");

        // Announce a body but only send part of it.
        let env = Envelope::new(3, Message::Stdout { data: b"abcdef".to_vec() });
        let payload = encode_payload(&env);
        let mut buf = Vec::new();
        buf.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        buf.extend_from_slice(&payload[..3]);
        assert!(take_frame(&mut buf, max).unwrap().is_none());
        assert_eq!(buf.len(), 4 + 3, "partial frame must stay buffered");

        // Complete it.
        buf.extend_from_slice(&payload[3..]);
        let got = take_frame(&mut buf, max).unwrap().unwrap();
        assert_eq!(got, env);
        assert!(buf.is_empty(), "the whole frame must be consumed");
    }

    #[test]
    fn take_frame_handles_several_frames_back_to_back() {
        let mut buf = Vec::new();
        let messages = vec![
            Envelope::new(1, Message::Ping),
            Envelope::new(2, Message::Stdout { data: b"one".to_vec() }),
            Envelope::new(3, Message::Exit {
                code: 0,
                duration_ms: 1,
                flags: ExitFlags::empty(),
            }),
        ];
        for env in &messages {
            let payload = encode_payload(env);
            buf.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            buf.extend_from_slice(&payload);
        }
        let mut decoded = Vec::new();
        while let Some(env) = take_frame(&mut buf, crate::codec::DEFAULT_MAX_FRAME).unwrap() {
            decoded.push(env);
        }
        assert_eq!(decoded, messages);
        assert!(buf.is_empty());
    }

    #[test]
    fn take_frame_rejects_an_oversized_announcement() {
        let mut buf = vec![0x00, 0x20, 0x00, 0x00];
        let err = take_frame(&mut buf, 1024).unwrap_err();
        assert!(matches!(err, CodecError::FrameTooLarge { .. }), "{err}");
    }
}
