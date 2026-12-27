//! Transport independent client engine for the Android sender.
//!
//! The engine never touches a socket. The Android side feeds it the bytes that
//! arrived on the `BluetoothSocket` and pulls back the bytes that should be
//! written to it:
//!
//! ```text
//!   BluetoothSocket.InputStream  -->  feed(bytes)  -->  events()
//!   BluetoothSocket.OutputStream <--  take_outbox()
//! ```
//!
//! Keeping it this way means all of the protocol logic is ordinary Rust that can
//! be unit tested on the host, and the JNI layer stays a dumb byte shuffler.

use bshell_proto::{Elevate, 
    encode_payload, take_frame, Envelope, ErrorCode, Message, SessionMode, DEFAULT_MAX_FRAME,
    PROTOCOL_VERSION,
};

/// What the UI needs to know about.
/// 文件传输用哪个命令 id。
///
/// 文件是一个独立的顺序流，和命令的并发 id 空间分开，用一个固定值即可
/// （和服务端 `file.rs` 的约定一致）。
const FILE_ID: u32 = 0;

/// 把目录内容编成一段文本，让 Kotlin 那边好解析。
///
/// 格式（每行一条，`\n` 分隔）：
/// ```text
/// 第一行：实际路径
/// 之后每行：D 或 F，TAB，名字，TAB，大小，TAB，修改时间
/// ```
/// 为什么不用二进制：这一层已经是在 JNI 边界上了，Kotlin 拿到的本来就是
/// 字节数组；文本格式在 `adb logcat` 里能直接看，出问题时省一半时间。
/// 名字里可能出现 TAB？文件系统允许，但那种文件名本来就没法用，
/// 真遇到也只是显示错位，不影响传输。
fn encode_listing(path: &str, entries: &[bshell_proto::FileEntry]) -> Vec<u8> {
    let mut out = String::with_capacity(64 + entries.len() * 48);
    out.push_str(path);
    for e in entries {
        out.push('\n');
        out.push(if e.is_dir { 'D' } else { 'F' });
        out.push('\t');
        out.push_str(&e.name);
        out.push('\t');
        out.push_str(&e.size.to_string());
        out.push('\t');
        out.push_str(&e.mtime.to_string());
    }
    out.into_bytes()
}

/// 把一条会话元数据编成一行制表符分隔的文本。
///
/// 格式（和文件列表那套一样：**文本**，`adb logcat` 里能直接看）：
///
/// ```text
/// id \t created_at \t last_activity \t elevate \t cols \t rows \t attached
///    \t log_bytes \t ring_bytes \t total_seq \t ring_start_seq \t log_start_seq \t log_path
///    \t own \t name
/// ```
///
/// 第 14 个字段 `own`（0 或 1）是 2026-10-06 真机验收时补上的。语义是
/// 「**这一条就是发起本次请求那条连接的自动会话**」，由执行端在处理
/// SESSION_LIST 时按连接的附着关系标出来（见 core 的 `sessions_with_own`）。
/// 客户端拿它做**认领**的硬判据：挑出真正属于自己的那条会话，把 id 与该会话
/// 的令牌一起存下来，下次重连才附得回去。在它之前客户端只能靠启发式猜，
/// 真机上确实挑错过一次（认领了自己上一次的会话，于是令牌对不上）。
/// 老执行端不发这第 14 个字节时 proto 会容错读成 false，这里照实编成 0。
///
/// 第 15 个字段 `name`（2026-10-06 追加）= 用户给会话取的名字，空串 = 没有名字。
/// 名字由**执行端**保存与下发（不是客户端本地字段），所以换设备、换客户端都能
/// 看到同一个名字。执行端已经清洗过它（去首尾空白、去控制字符含 TAB 与换行、
/// 按字符数截到 24），所以它**不会**把这一行拆坏；客户端仍应按「字段数 ≥ 13」
/// 判形状、多出来的字段不读即可，不要假设一定有 15 个。
///
/// 时间戳是 **Unix 秒**（协议里就是秒），客户端要毫秒自己乘 1000。
/// `log_path` 可能为空串 = 这个会话没落盘，客户端退化成「只有内存回放」。
/// 路径里可能有 TAB？安卓的 App 私有目录不会，真遇到也只是显示错位。
fn encode_session_info(s: &bshell_proto::SessionInfo) -> String {
    format!(
        "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
        s.id,
        s.created_at,
        s.last_activity,
        s.elevate.to_u8(),
        s.cols,
        s.rows,
        if s.attached { 1 } else { 0 },
        s.log_bytes,
        s.ring_bytes,
        s.total_seq,
        s.ring_start_seq,
        s.log_start_seq,
        s.log_path,
        if s.own { 1 } else { 0 },
        // 名称放**最后**：追加式约定，老客户端按字段数读就自然忽略它。
        s.name,
    )
}

/// 把 [`encode_session_info`] 编出来的那一行解回来：`(id, attached, own)`。
///
/// ⚠️ 为什么要有它：会话信息的**权威形状在 proto 里**（`SessionInfo`），但那行
/// 文本是要发给 Kotlin 的；引擎内部偶尔需要按「这条是不是我自己的会话」
/// 做点记账（见 `remember_own_session`）。与其手写一套索引（`fields[13]` 之类，
/// 字段一多就会错位），不如把**同一个** `SessionInfo` 编一遍再解一遍——
/// 编码器只有一份，索引就永远跟着它走。
///
/// 只取这三个字段，够用就行；`name` 里可能有空格，所以**按 TAB 切**、
/// 不按空格切。
fn decode_session_info_row(row: &str) -> (String, bool, bool) {
    let all: Vec<&str> = row.split('\t').collect();
    let id = all.first().copied().unwrap_or_default().to_string();
    // 索引与 `encode_session_info` 的字段次序一一对应：
    // 0 id / 1 created / 2 activity / 3 elevate / 4 cols / 5 rows / **6 attached**
    // … / **13 own** / 14 name。
    let attached = all.get(6).map(|f| *f == "1").unwrap_or(false);
    let own = all.get(13).map(|f| *f == "1").unwrap_or(false);
    (id, attached, own)
}

/// 一次「按会话取令牌」用到了哪一路（**只用于诊断日志**）。
///
/// 这三条路的修法完全不同，所以日志里必须写清是哪一条：
///
/// * [`TokenSource::SessionTable`]：命中 `session_tokens` 里这条会话自己的令牌。
///   主动新建的会话走这条；**上一次连接的过期值**也可能藏在这条路上。
/// * [`TokenSource::Handshake`]：表里没有，回落到本次连接的握手令牌
///   （自动会话的正常路径）。
/// * [`TokenSource::None`]：两边都没有（既没命中表、握手令牌也还没到位）。
///   这不是「回落成功」——把它记成 handshake 会让排查时误判。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TokenSource {
    SessionTable,
    Handshake,
    None,
}

impl TokenSource {
    fn as_str(self) -> &'static str {
        match self {
            TokenSource::SessionTable => "session-table",
            TokenSource::Handshake => "handshake",
            TokenSource::None => "none",
        }
    }
}

/// 最近一次按会话取令牌的记账（见 [`Engine::last_token_use_line`]）。
struct TokenUse {
    /// 哪个操作（`sessionRename` / `sessionAttach` / …）。
    op: &'static str,
    session_id: String,
    /// 令牌的**指纹**（SHA-256 前 8 个 hex 字符）——**不是**令牌本身。
    token_sha: String,
    from: TokenSource,
}

/// 会话 id 只显示前 8 位：日志里够用来对齐两侧，又不至于把整行塞满。
fn short_session_id(id: &str) -> &str {
    if id.len() > 8 {
        &id[..8]
    } else {
        id
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum EventKind {
    /// Handshake accepted. `code` is the granted [`SessionMode`] as an int,
    /// `payload` is a human readable summary.
    HelloOk = 0,
    Stdout = 1,
    Stderr = 2,
    /// The command finished. `code` is the exit code, `flags` the `ExitFlags`.
    Exit = 3,
    /// The request failed. `code` is the `ErrorCode`, `payload` the message.
    Error = 4,
    Pong = 5,
    /// The byte stream is broken; the connection must be dropped.
    ProtocolError = 6,
    /// 文件操作被接受 / 完成。`payload` 是 `"大小\t偏移\t路径"`。
    FileOk = 7,
    /// 从对端收到的文件数据块，`payload` 就是原始字节。
    FileData = 8,
    /// 一个文件传完了。
    FileEnd = 9,
    /// 目录内容。`payload` 是文本，见 [`Engine`] 里 `file_list` 的说明。
    FileListOk = 10,
    /// 服务端的网络信息。`payload` 是 `"端口\t地址1\t地址2..."`。
    NetInfo = 11,
    /// 中途切换执行身份成功。`code` 是新的 `Elevate` 取值，`payload` 是解释器描述。
    ElevateOk = 12,
    /// 会话列表 / 单个会话的元数据。
    ///
    /// `payload` 是**每个会话一行**的文本（制表符分隔），见
    /// [`encode_session_info`]。`code` 是会话个数，`id` 无意义（恒为 0）。
    SessionInfo = 13,
    /// 会话回放数据。
    ///
    /// `payload` 是**原始字节**（终端要的就是逐字节精确）；`seq_start` 走
    /// 独立的 [`Event::seq_start`] 字段（`i64`，和 `code` 一样是 8 字节，
    /// 不占用 payload，也不会被 UTF-8 解码弄坏）。
    SessionReplay = 14,
    /// 会话没了：被杀掉、或者解释器自己退出了。
    ///
    /// `payload` 是会话 id。客户端收到它应当把自己记的「上次会话」清掉，
    /// 否则下次重连会去附一个不存在的会话。
    SessionGone = 15,
}

impl EventKind {
    pub fn name(self) -> &'static str {
        match self {
            EventKind::HelloOk => "HELLO_OK",
            EventKind::Stdout => "STDOUT",
            EventKind::Stderr => "STDERR",
            EventKind::Exit => "EXIT",
            EventKind::Error => "ERROR",
            EventKind::Pong => "PONG",
            EventKind::ProtocolError => "PROTOCOL_ERROR",
            EventKind::FileOk => "FILE_OK",
            EventKind::FileData => "FILE_DATA",
            EventKind::FileEnd => "FILE_END",
            EventKind::FileListOk => "FILE_LIST_OK",
            EventKind::NetInfo => "NET_INFO",
            EventKind::ElevateOk => "ELEVATE_OK",
            EventKind::SessionInfo => "SESSION_INFO",
            EventKind::SessionReplay => "SESSION_REPLAY",
            EventKind::SessionGone => "SESSION_GONE",
        }
    }
}

/// One thing that happened.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Event {
    pub kind: EventKind,
    pub id: u32,
    pub code: i32,
    pub flags: u8,
    pub payload: Vec<u8>,
}

impl Event {
    fn new(kind: EventKind, id: u32) -> Event {
        Event {
            kind,
            id,
            code: 0,
            flags: 0,
            payload: Vec::new(),
        }
    }

    /// `SESSION_REPLAY` 的**起始序号**。
    ///
    /// ## 为什么走 `code` 而不是 payload 前缀
    ///
    /// 事件批次是**顺序解析**的（`u32 count` 之后按 `kind/id/code/flags/len/payload`
    /// 一条条读），在中间插一个字段会让**所有后续事件错位**——Kotlin 那边的
    /// 老解析器会读到一堆垃圾。所以既有字段不动，`seq_start` 借 `code`
    /// （`i32`）承载。
    ///
    /// **为什么 `i32` 够**：回放一次最多 16 MiB（`registry::MAX_REPLAY_BYTES`），
    /// 而序号只在「一次回放窗口」里用来判断对齐，所以 `code` 里存的是
    /// **相对于这次回放起点的低 32 位**，客户端按 `(code as u32) as Long`
    /// 还原即可。序号本身是 u64，超过 4 GiB 输出后回绕——那时候客户端本来
    /// 也回放不完（ring 只有 512 KiB，日志按偏移随机读）。
    /// 真需要完整 64 位的场景请用 `SESSION_INFO.total_seq`（u64，走文本）。
    pub fn replay_seq_start(&self) -> u64 {
        (self.code as u32) as u64
    }

    /// 造一条带 `seq_start` 的回放事件。
    fn with_seq_start(mut self, seq_start: u64) -> Event {
        self.code = seq_start as u32 as i32;
        self
    }

    fn with_code(mut self, code: i32) -> Event {
        self.code = code;
        self
    }

    fn with_payload(mut self, payload: impl Into<Vec<u8>>) -> Event {
        self.payload = payload.into();
        self
    }

    pub fn payload_text(&self) -> String {
        String::from_utf8_lossy(&self.payload).into_owned()
    }
}

pub struct Engine {
    next_id: u32,
    /// Bytes waiting to be written to the socket.
    outbox: Vec<u8>,
    /// Bytes received, possibly containing a partial frame.
    inbound: Vec<u8>,
    events: Vec<Event>,
    /// Granted session mode, learned from HELLO_OK.
    pub mode: SessionMode,
    /// 客户端请求的执行身份（HELLO 里发出去的那份，留个记录）。
    pub elevate: Elevate,
    max_frame: u32,
    /// Set once the stream is desynchronised; the caller must reconnect.
    pub fatal: Option<String>,
    /// 服务端报的协议版本（`HELLO_OK.version`）。握手之前按 v1 算。
    ///
    /// **这是「能不能发 SESSION_*」的唯一判据**：v1 执行端收到未知 kind 会
    /// 直接断开（它的解码器是白名单），所以发之前必须先看这个值。
    pub server_version: u16,
    /// 服务端给的**附身令牌**（32 字节）。**只留在这里**：
    ///
    /// * 不返回给 Kotlin（界面拿不到就不存在泄漏面）
    /// * 不写日志（`HelloOk` 的摘要里**没有它**，见 [`Engine::handle`]）
    /// * 只在 v2 且 shell 模式下非空；空 = 这台执行端不支持保活
    attach_token: Vec<u8>,
    /// 上一次附身成功的会话 id / 已经收到哪（`seq_start + len`）。
    ///
    /// 客户端「重连后自动附回上次会话」全靠这两个值：断开时它们还在，
    /// 重连后拿来 `session_attach(id, received)`。
    pub attached_session: Option<String>,
    pub received_seq: u64,
    /// **主动新建出来的**会话各自的令牌（`SESSION_OK.attach_token` 那条）。
    ///
    /// 为什么需要一份映射：自动会话用的是握手那个令牌（`self.attach_token`），
    /// 而 `SESSION_NEW` 建出来的会话有**它自己**的令牌——客户端手上原本没有，
    /// 是服务端在那条应答里交给它的。不记下来的话，用户新建了会话却永远
    /// 附不回去（会收到 `Unauthorized`）。
    ///
    /// 只留在引擎里：和 `attach_token` 一样**不下发 Kotlin、不写日志**。
    /// 断线重连时清空（那批会话的令牌只在本次连接上有效）。
    session_tokens: std::collections::HashMap<String, Vec<u8>>,
    /// 最近一次「按会话取令牌」的诊断记账（见 [`Engine::last_token_use_line`]）。
    ///
    /// 只存**指纹 + 来源 + 操作名**，绝不存令牌本身。
    last_token_use: Option<TokenUse>,
    /// **服务端已经给过令牌了**（本次连接的 `HELLO_OK` 到过）。
    ///
    /// 置位之后 [`Engine::set_attach_token_hex`] 一律**拒绝导入**——理由见那里
    /// 的说明：磁盘上的那个值必然属于**上一次**连接，写进来只会把正确的改坏。
    token_from_handshake: bool,
}

impl Default for Engine {
    fn default() -> Self {
        Engine::new()
    }
}

impl Engine {
    pub fn new() -> Engine {
        Engine {
            // Id 0 is reserved for the handshake.
            next_id: 1,
            outbox: Vec::new(),
            inbound: Vec::new(),
            events: Vec::new(),
            mode: SessionMode::Exec,
            elevate: Elevate::None,
            max_frame: DEFAULT_MAX_FRAME,
            fatal: None,
            server_version: 1,
            attach_token: Vec::new(),
            attached_session: None,
            received_seq: 0,
            session_tokens: std::collections::HashMap::new(),
            last_token_use: None,
            token_from_handshake: false,
        }
    }

    /// 这台执行端支持会话保活吗（v2 且给了令牌）。
    ///
    /// 客户端**必须**先问这个再调 `session_*`：老执行端会把 `SESSION_*`
    /// 当成未知 kind 直接断开，用户看到的是「一连上就掉线」。
    pub fn keep_alive_available(&self) -> bool {
        self.server_version >= bshell_proto::KEEPALIVE_PROTOCOL_VERSION
            && self.attach_token.len() == bshell_proto::ATTACH_TOKEN_LEN
    }

    /// 附身令牌的 **hex** 形式（给 Kotlin 持久化用，例如存进 SharedPreferences）。
    ///
    /// ⚠️ **别把它写进日志、别显示在界面上**。它只在「下次重连自动附回同一个
    /// 会话」这一件事上有用；拿到它的人可以接管这个会话（root 会话也一样）。
    /// 服务端只在握手时经已鉴权的信道下发一次，丢了就只能等下一次握手。
    pub fn attach_token_hex(&self) -> String {
        crate::engine::hex(&self.attach_token)
    }

    /// 用界面存下来的令牌恢复（例如进程被系统杀掉之后重建引擎时）。
    ///
    /// 正常情况下**不需要**调它：同一个会话里令牌由 `HELLO_OK` 自动带上。
    /// 这条是给「客户端自己重启、但执行端那边会话还活着」准备的——
    /// 那种情况下客户端手里只剩持久化过的令牌。
    ///
    /// ## ⚠️ 服务端已经给过令牌时，**拒绝导入**（2026-10-06 真机缺陷）
    ///
    /// 真机现场：`from=handshake` 带出去的却是**上一次连接**的令牌，而执行端
    /// 明确说 `this connection is handshake #2 (its own token sha=c643cdc0)`。
    /// 能造成这一点的只有一条路——**本次连接的 `HELLO_OK` 已经把新令牌放进来了，
    /// 之后又被一次「导入」用磁盘上的旧值覆盖掉**。
    ///
    /// 而磁盘上那个旧值**必然**是过期的：执行端**每条连接都新生成令牌**
    /// （`AttachToken::generate()`），旧令牌只属于旧会话。所以「服务端已经
    /// 给过令牌」之后，导入只会把正确的东西改坏。
    ///
    /// 注释里原先写的是「等 `HelloOk` 到了也无妨——那时引擎会带上服务端新给
    /// 的令牌，覆盖掉这个旧值」——那个假设要求导入**一定**发生在 `HELLO_OK`
    /// **之前**。真机上事件与线程的先后不由我们决定，这个假设不成立。
    /// 现在改成由引擎自己守住这条不变量：**服务端的新令牌只进不出**。
    ///
    /// 返回 `false` = 没写进去（长度不对 / 不是 hex / **服务端已经给过令牌**）。
    pub fn set_attach_token_hex(&mut self, hex: &str) -> bool {
        // ⚠️ `HelloOk` 一到就把它置位，之后所有导入都只被拒、不再覆盖。
        if self.token_from_handshake {
            // 记一笔给诊断用（**只有指纹与来源，没有令牌内容**）。
            self.last_token_use = Some(TokenUse {
                op: "sessionImportToken(rejected)",
                session_id: String::new(),
                token_sha: if self.attach_token.is_empty() {
                    String::new()
                } else {
                    bshell_core::registry::token_fingerprint(&self.attach_token)
                },
                from: TokenSource::Handshake,
            });
            return false;
        }
        match from_hex(hex) {
            Some(bytes) if bytes.len() == bshell_proto::ATTACH_TOKEN_LEN => {
                self.attach_token = bytes;
                true
            }
            _ => false,
        }
    }

    // -----------------------------------------------------------------------
    // 会话保活（v2）
    //
    // 四条命令都**只排进发送队列**，结果以事件回来（蓝牙这条路上所有往返
    // 都是异步的）。调用方拿到返回值 = 关联 id；`-1` 表示**根本没排进去**
    // （没握手 / 执行端不支持），界面据此显示「这台执行端版本过旧」，
    // 而不是干等一个永远不来的回复。
    // -----------------------------------------------------------------------

    /// 枚举执行端还活着的会话。结果是一条 [`EventKind::SessionInfo`]。
    ///
    /// 返回 -1 = 现在不能发（没握手，或者执行端不支持保活）。
    pub fn session_list(&mut self) -> i32 {
        if !self.keep_alive_available() {
            return -1;
        }
        self.queue(
            0,
            Message::SessionList {
                sessions: Vec::new(),
                boot_id: String::new(),
            },
        ) as i32
    }

    /// 这条会话该用哪个附身令牌。
    ///
    /// * **主动新建的**会话：`SESSION_OK.attach_token` 给过它自己的令牌，
    ///   用那个（见 `session_tokens`）；
    /// * 其它（自动会话、以及服务端没给令牌的老路径）：用握手那个。
    ///
    /// 判据是「这条会话有没有自己的令牌」，不是「它是不是新建的」——
    /// 这样服务端哪天给自动会话也发一个，这里不用改。
    ///
    /// ⚠️ 它**同时负责记账「这次用的是哪一路」**（见 [`Engine::last_token_use_line`]）：
    /// 收 `&mut self` 就是为了这个。排查真机上那类「同一次握手、两边指纹不同」
    /// 的问题时，`from=` 是**唯一**能区分「表里命中」与「回落握手令牌」的东西，
    /// 而这两条路的修法完全不同。
    fn token_for(&mut self, op: &'static str, id: &str) -> Vec<u8> {
        let (token, from) = match self.session_tokens.get(id).cloned() {
            Some(t) => (t, TokenSource::SessionTable),
            None => (self.attach_token.clone(), TokenSource::Handshake),
        };
        // 两边都没有（既没命中表、握手令牌也还没到位）：如实记 `none`。
        // 这不是「回落成功」——把它记成 handshake 会让排查时误判。
        let from = if token.is_empty() {
            TokenSource::None
        } else {
            from
        };
        self.last_token_use = Some(TokenUse {
            op,
            session_id: id.to_string(),
            token_sha: bshell_core::registry::token_fingerprint(&token),
            from,
        });
        token
    }

    /// 最近一次「按会话取令牌」的诊断摘要（**给共享侧打一行日志**）。
    ///
    /// ## 为什么由引擎算，而不是让共享侧自己拼
    ///
    /// 令牌**不进 Kotlin**（`attach_token` 与 `session_tokens` 都只留在引擎里），
    /// 所以共享侧既拿不到指纹、更不知道用的是哪一路。而排查真机上
    /// 「客户端说他发的是 X、执行端说收到的不是 X」这类问题时，
    /// **指纹与来源缺一不可**：
    ///
    /// * 两侧指纹**相同**而服务端仍拒绝 ⇒ 令牌其实一致，问题在服务端比较或
    ///   会话侧的令牌来源；
    /// * 两侧指纹**不同** + `from=session-table` ⇒ 表里那条（可能是上一次连接的
    ///   过期值）被命中；
    /// * 两侧指纹**不同** + `from=handshake` ⇒ 本次连接那个令牌本身不对。
    ///
    /// 返回**一行现成的文本**，例如：
    ///
    /// ```text
    /// sessionRename id=2ad2aec6 token_sha=3f1a9c2b from=handshake
    /// ```
    ///
    /// 共享侧拿到直接 `Log.i(...)` 就行——**里面没有任何令牌内容**，只有不可
    /// 反推的 8 个十六进制字符与一个来源枚举。还没做过任何按会话操作时返回空串。
    pub fn last_token_use_line(&self) -> String {
        match &self.last_token_use {
            Some(u) => format!(
                "{} id={} token_sha={} from={}",
                u.op,
                short_session_id(&u.session_id),
                if u.token_sha.is_empty() {
                    "(none)".to_string()
                } else {
                    u.token_sha.clone()
                },
                u.from.as_str()
            ),
            None => String::new(),
        }
    }

    /// 把「会话 id → 它的令牌」记进表里（只收 32 字节的令牌）。
    ///
    /// 谁往这里写：
    /// * `SESSION_OK` **带令牌**（主动新建那条应答）；
    /// * `SESSION_OK` **不带令牌 + `attached = true`**（附身成功）——那条会话的
    ///   令牌就是本次握手这个。这样表里**自动会话也在**，导出给客户端持久化之后
    ///   才完整（否则「建了新会话 → 重启 → 自动会话也附不回去」）。
    fn remember_session_token(&mut self, session_id: &str, token: &[u8]) {
        if token.len() == bshell_proto::ATTACH_TOKEN_LEN {
            self.session_tokens
                .insert(session_id.to_string(), token.to_vec());
        }
    }

    /// **忘掉**某条会话的令牌（2026-10-07，为「凭据可选」而加）。
    ///
    /// 为什么要能忘 ✗：执行端可能把一条会话建成**开放**的（不要凭据 ✓
    /// 谁都能附 ✓ 见 `Message::SessionNew::open` ✓）。而这条 id 以前可能
    /// **是**一条要凭据的会话（例如会话被杀之后 id 被重用 ✓ 概率极低但语义上
    /// 必须处理 ✓），表里就留着一份**过期的**令牌 ✗
    /// ⇒ 客户端会拿着它去附一条其实不需要凭据的会话 ✓
    /// 更糟的是它会**导出**给客户端持久化 ✓ 于是那份脏值一直跟着用户 ✓
    /// （真机上"令牌表里有脏值"已经制造过好几次难查的 `Unauthorized` ✓）。
    ///
    /// 开放会话本来就不需要凭据 ⇒ 表里**不该有**它的条目 ✓
    /// 所以收到「这条是开放的」时，先把旧条目清掉 ✓。
    fn forget_session_token(&mut self, session_id: &str) {
        self.session_tokens.remove(session_id);
    }

    /// 把**本连接的自动会话**记进令牌表：它的令牌就是本次握手那个。
    ///
    /// ⚠️ **为什么必须有这一步**（2026-10-06 真机缺陷）：在这之前，自动会话的
    /// 令牌只有「客户端显式 `SESSION_ATTACH` 过一次」才会进表——而正常客户端
    /// **永远不会**去附身自己那条自动会话（服务端建会话时就替它附好了，
    /// 客户端直接认领）。于是表里根本没有这条会话，所有按会话的操作只能走
    /// [`Engine::token_for`] 的回落分支。
    ///
    /// 回落的**值**是对的（握手令牌），但它有两个致命前提：
    ///
    /// 1. 握手令牌此刻**已经到位**——刚连上那一小段时间里它是空的；
    /// 2. 那条路**真的被别人走过**——事实上没有：`SESSION_ATTACH` / `DETACH` /
    ///    `KILL` 在真机上一直走的是「显式附身」那条（表里有值），
    ///    所以这条回落分支在真机上**从来没有流量**。`SESSION_RENAME` 是第一个
    ///    依赖它的操作，于是真机第一次跑就撞上了。
    ///
    /// 现在改成：一知道「这条是本连接自己的会话」（`SESSION_INFO` 的
    /// `own = 1`），就把 id 与握手令牌记进表。
    /// 这样表始终是完整的，回落分支只留给「老执行端 / 极端时序」。
    fn remember_own_session(&mut self, session_id: &str) {
        if session_id.is_empty() {
            return;
        }
        // 握手令牌还没到位时**别写**：写进去就是一条空令牌，比不写更糟
        // （它会挡住回落，让 `token_for` 返回空）。等到位了自然会再走一遍。
        let token = self.attach_token.clone();
        self.remember_session_token(session_id, &token);
    }

    /// **导出**这张「会话 id → 令牌」表，给客户端持久化用。
    ///
    /// 格式与客户端 prefs 里已有的那份**完全一致**：每行一条
    /// `id:hex`，行间 `\n`，末尾**不带**换行。示例：
    ///
    /// ```text
    /// 0123456789abcdef0123456789abcdef:00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff
    /// ```
    ///
    /// ⚠️ 这是**凭据**：调用方只该把它写进自己的私有存储，**不要记日志、
    /// 不要显示**。表里包含本次连接的自动会话与所有主动新建的会话。
    pub fn session_token_table_export(&self) -> String {
        let mut ids: Vec<&String> = self.session_tokens.keys().collect();
        // 稳定输出顺序：Map 的迭代顺序是随机的，导出结果每次不一样会让
        // 「存下来的东西有没有变」这件事没法比对（也难写测试）。
        ids.sort();
        let mut out = String::new();
        for id in ids {
            if let Some(token) = self.session_tokens.get(id) {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(id);
                out.push(':');
                out.push_str(&hex(token));
            }
        }
        out
    }

    /// **导入**客户端存下来的那张表。语义是**合并**（同 id 覆盖），
    /// **绝不清空已有的**。
    ///
    /// 为什么必须合并：握手时引擎里已经装了本次连接的令牌（自动会话那条），
    /// 导入一清空就把它冲掉了——那种 bug 表现为「导入之后反而附不回去」。
    ///
    /// 返回成功收下的条数。格式不对的行**跳过**（不因为一行坏数据把整张表丢了），
    /// 令牌长度不是 32 字节的也跳过（宁可当没存过，也不要拿残缺凭据去附身）。
    pub fn session_token_table_import(&mut self, table: &str) -> usize {
        let mut taken = 0usize;
        for line in table.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Some((id, token_hex)) = line.split_once(':') else {
                continue;
            };
            let id = id.trim();
            let token_hex = token_hex.trim();
            // 会话 id 的形状：32 位十六进制（和协议一致）。
            if id.len() != 32 || !id.chars().all(|c| c.is_ascii_hexdigit()) {
                continue;
            }
            let Some(token) = from_hex(token_hex) else {
                continue;
            };
            if token.len() != bshell_proto::ATTACH_TOKEN_LEN {
                continue;
            }
            self.session_tokens.insert(id.to_string(), token);
            taken += 1;
        }
        taken
    }

    /// 附回一个会话（或接着要没回放完的历史）。
    ///
    /// `from_seq` = 客户端**已经显示到**的下一个字节序号；第一次附传 0。
    /// 令牌由引擎自己带上（自动会话用 `HELLO_OK` 那个，主动新建的用
    /// `SESSION_OK.attach_token` 交回来的那个），**不走 Kotlin**。
    ///
    /// 返回 -1 = 现在不能发。成功时记住 `attached_session`，供重连自动附回。
    pub fn session_attach(&mut self, id: &str, from_seq: u64) -> i32 {
        if !self.keep_alive_available() {
            return -1;
        }
        self.attached_session = Some(id.to_string());
        self.received_seq = from_seq;
        let token = self.token_for("sessionAttach", id);
        self.queue(
            0,
            Message::SessionAttach {
                id: id.to_string(),
                from_seq,
                token,
            },
        ) as i32
    }

    /// 从会话上脱附（**会话继续跑**，这是「断开」在 v2 里的全部含义）。
    pub fn session_detach(&mut self, id: &str) -> i32 {
        if !self.keep_alive_available() {
            return -1;
        }
        if self.attached_session.as_deref() == Some(id) {
            self.attached_session = None;
        }
        let token = self.token_for("sessionDetach", id);
        self.queue(
            0,
            Message::SessionDetach {
                id: id.to_string(),
                token,
            },
        ) as i32
    }

    /// **真的**结束一个会话（解释器体面退出，不行再杀）。
    pub fn session_kill(&mut self, id: &str) -> i32 {
        if !self.keep_alive_available() {
            return -1;
        }
        if self.attached_session.as_deref() == Some(id) {
            self.attached_session = None;
        }
        let token = self.token_for("sessionKill", id);
        self.queue(
            0,
            Message::SessionKill {
                id: id.to_string(),
                token,
            },
        ) as i32
    }

    /// 清掉一个会话的磁盘日志（内存里的 ring 不动，会话也不受影响）。
    pub fn session_clear_log(&mut self, id: &str) -> i32 {
        if !self.keep_alive_available() {
            return -1;
        }
        let token = self.token_for("sessionClearLog", id);
        self.queue(
            0,
            Message::SessionClearLog {
                id: id.to_string(),
                token,
            },
        ) as i32
    }

    /// **主动新建**一条保活会话（用户要的「多任务并行」）。
    ///
    /// 语义与其它 `session_*` 一致：返回 -1 = 现在不能发（没握手 / 执行端不支持
    /// 保活），否则返回排队的关联 id（`>= 0`）。
    ///
    /// 成功之后服务端会回**两条**：
    /// 1. `SESSION_OK`（`attached = false` + **新会话自己的** `attach_token`）
    ///    —— 引擎把令牌按会话记下来，`session_attach` 会自动用它；
    /// 2. `SESSION_INFO` —— 客户端据此把新会话加进列表（`own = 0`）。
    ///
    /// `cols` / `rows` 传 0 表示「用执行端的配置」。`elevate` 用
    /// [`Elevate::to_u8`] 的编码。
    ///
    /// ★ 2026-10-07（用户要求：凭据可选、创建时选）★ `open`：
    /// `true` ⇒ 请求执行端建一条**不要凭据**的会话 ✓
    /// 任何设备都能附上去 ✓（多设备共用一条会话 ✓）。
    /// 执行端到底照办没有，由它回的 `SESSION_OK.open` 告诉我们 ✓
    /// 老执行端不认识这个字段 ⇒ 它建的会话一律要凭据 ✓ 客户端照旧存令牌 ✓。
    pub fn session_new(&mut self, cols: u16, rows: u16, elevate: Elevate, open: bool) -> i32 {
        if !self.keep_alive_available() {
            return -1;
        }
        self.queue(
            0,
            Message::SessionNew {
                cols,
                rows,
                elevate: elevate.to_u8(),
                open: u8::from(open),
            },
        ) as i32
    }

    /// **给会话取个名字**（空串 = 清除名称）。
    ///
    /// 语义与其它 `session_*` 一致：返回 -1 = 现在不能发，否则返回排队的关联 id。
    ///
    /// 服务端应答一条 `SESSION_INFO`（**改名之后**那条会话，含新名称），
    /// 走的是既有的 `EventKind::SessionInfo` 通路——**没有新事件类型**。
    /// 客户端拿它刷新列表即可，不用再问一次。
    ///
    /// 名称清洗（去首尾空白、去控制字符、按字符数截到 24）由**执行端**做；
    /// 这里原样转发，免得两端各截一次、结果不一致。
    pub fn session_rename(&mut self, id: &str, name: &str) -> i32 {
        if !self.keep_alive_available() {
            return -1;
        }
        let token = self.token_for("sessionRename", id);
        self.queue(
            0,
            Message::SessionRename {
                id: id.to_string(),
                token,
                name: name.to_string(),
            },
        ) as i32
    }
}

/// 小工具：字节转 hex（避免为了这一处引入依赖）。
fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    let text = text.trim();
    if text.is_empty() || text.len() % 2 != 0 {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let mut i = 0;
    while i < bytes.len() {
        let hi = (bytes[i] as char).to_digit(16)?;
        let lo = (bytes[i + 1] as char).to_digit(16)?;
        out.push((hi * 16 + lo) as u8);
        i += 2;
    }
    Some(out)
}

impl Engine {
    pub fn set_max_frame(&mut self, max_frame: u32) {
        self.max_frame = max_frame;
    }

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    fn queue(&mut self, id: u32, message: Message) -> u32 {
        let payload = encode_payload(&Envelope::new(id, message));
        self.outbox.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        self.outbox.extend_from_slice(&payload);
        id
    }

    /// Queue the opening handshake. Returns the correlation id (always 0).
    pub fn hello(&mut self, token: &str, client: &str, mode: SessionMode) -> u32 {
        self.hello_elevated(token, client, mode, Elevate::None)
    }

    /// 会话中途切换执行身份。
    ///
    /// 服务端收到 `SET_ELEVATE` 之后：exec 模式下一条命令就是新身份；shell / PTY
    /// 模式会**重启常驻解释器**（所以 shell 状态会丢，和 `exit` 再 `su` 一样）。
    /// 结果通过 [`EventKind::ElevateOk`] 回来。
    pub fn set_elevate(&mut self, elevate: Elevate) -> u32 {
        self.elevate = elevate;
        self.queue(0, Message::SetElevate { elevate })
    }

    /// 同上，但指定要用的身份。
    ///
    /// **身份由客户端点名**：服务端只负责「有没有这个能力」，用哪个是每次
    /// 会话的选择。
    pub fn hello_elevated(
        &mut self,
        token: &str,
        client: &str,
        mode: SessionMode,
        elevate: Elevate,
    ) -> u32 {
        self.hello_sized(token, client, mode, elevate, 0, 0)
    }

    /// 同上，但**连终端尺寸一起带上**。
    ///
    /// 尺寸必须握手时给：服务端握完手立刻建 PTY，之后再发 RESIZE 就晚了。
    /// PTY 会按默认 80x24 建起来，两端对行宽的理解不一致——长输出的换行
    /// 位置对不上，屏幕上会留下上一段的半截旧字（看着像乱码）。
    /// 0 表示没说，服务端用自己的配置。
    pub fn hello_sized(
        &mut self,
        token: &str,
        client: &str,
        mode: SessionMode,
        elevate: Elevate,
        cols: u16,
        rows: u16,
    ) -> u32 {
        self.mode = mode;
        self.elevate = elevate;
        self.queue(
            0,
            Message::Hello {
                version: PROTOCOL_VERSION,
                token: token.to_string(),
                client: client.to_string(),
                mode,
                elevate,
                cols,
                rows,
            },
        )
    }

    // -----------------------------------------------------------------------
    // 文件传输（走当前这条连接 = 蓝牙）
    //
    // 和 WiFi 那条并行的路子不同：这里只有一条链路，所以是**顺序**发。
    // 调用方要自己做背压——`outbox_len()` 太大就先别塞，等 Kotlin 把字节
    // 抽走写进 socket 再说。不控的话一个几百 MB 的文件会全堆在内存里。
    // -----------------------------------------------------------------------

    /// 开始上传：`offset` 让分片 / 续传成为可能。
    pub fn file_put(&mut self, path: &str, size: u64, offset: u64) -> u32 {
        self.queue(
            FILE_ID,
            Message::FilePut {
                path: path.to_string(),
                size,
                offset,
            },
        )
    }

    /// 一块文件数据。
    pub fn file_data(&mut self, data: &[u8]) -> u32 {
        self.queue(FILE_ID, Message::FileData { data: data.to_vec() })
    }

    /// 这个文件传完了。
    pub fn file_end(&mut self) -> u32 {
        self.queue(FILE_ID, Message::FileEnd)
    }

    /// 请求下载：`length` 传 0 表示读到文件尾。
    pub fn file_get(&mut self, path: &str, offset: u64, length: u64) -> u32 {
        self.queue(
            FILE_ID,
            Message::FileGet {
                path: path.to_string(),
                offset,
                length,
            },
        )
    }

    /// 让对端在**它自己那边**复制或移动一个文件 / 目录。
    ///
    /// 结果以 [`EventKind::FileOk`] 事件回来。
    pub fn file_copy(&mut self, from: &str, to: &str, move_it: bool) -> u32 {
        self.queue(
            FILE_ID,
            Message::FileCopy {
                from: from.to_string(),
                to: to.to_string(),
                move_it,
            },
        )
    }

    /// 列对端一个目录（`path` 传空串 = 对端的接收目录）。
    ///
    /// 结果不是立刻返回的，而是以 [`EventKind::FileListOk`] 事件的形式回来，
    /// 因为蓝牙这条路上所有往返都是异步的。
    pub fn file_list(&mut self, path: &str) -> u32 {
        self.queue(
            FILE_ID,
            Message::FileList {
                path: path.to_string(),
            },
        )
    }

    /// Queue a command line. Returns the id its output will be tagged with.
    pub fn exec(&mut self, cmd: &str, timeout_ms: u32) -> u32 {        let id = self.alloc_id();
        self.queue(
            id,
            Message::Exec {
                cmd: cmd.to_string(),
                cwd: None,
                timeout_ms,
                env: Vec::new(),
            },
        )
    }

    pub fn cancel(&mut self, id: u32) -> u32 {
        self.queue(id, Message::Cancel)
    }

    pub fn send_stdin(&mut self, id: u32, data: &[u8]) -> u32 {
        self.queue(
            id,
            Message::Stdin {
                data: data.to_vec(),
            },
        )
    }

    pub fn stdin_eof(&mut self, id: u32) -> u32 {
        self.queue(id, Message::StdinEof)
    }

    /// 告诉服务端终端窗口大小变了。
    ///
    /// 只在 PTY 会话里有意义：服务端会把它转成 `TIOCSWINSZ`，
    /// 远端全屏程序就能按新的行列数重排。
    pub fn resize(&mut self, id: u32, cols: u16, rows: u16) -> u32 {
        self.queue(id, Message::Resize { cols, rows })
    }

    pub fn ping(&mut self) -> u32 {
        let id = self.alloc_id();
        self.queue(id, Message::Ping)
    }

    pub fn bye(&mut self, reason: &str) -> u32 {
        let id = self.alloc_id();
        self.queue(
            id,
            Message::Bye {
                reason: reason.to_string(),
            },
        )
    }

    /// Hand raw socket bytes to the engine.
    ///
    /// Returns the number of frames that were decoded. On a protocol error the
    /// engine records [`Engine::fatal`], emits a `ProtocolError` event, and
    /// stops parsing (the stream cannot be resynchronised).
    pub fn feed(&mut self, bytes: &[u8]) -> usize {
        if self.fatal.is_some() {
            return 0;
        }
        self.inbound.extend_from_slice(bytes);
        let mut decoded = 0;
        loop {
            match take_frame(&mut self.inbound, self.max_frame) {
                Ok(Some(envelope)) => {
                    decoded += 1;
                    self.handle(envelope);
                }
                Ok(None) => break,
                Err(e) => {
                    let message = e.to_string();
                    self.fatal = Some(message.clone());
                    self.inbound.clear();
                    self.events.push(
                        Event::new(EventKind::ProtocolError, 0).with_payload(message.into_bytes()),
                    );
                    break;
                }
            }
        }
        decoded
    }

    fn handle(&mut self, envelope: Envelope) {
        let id = envelope.id;
        match envelope.message {
            Message::ElevateOk { elevate, shell } => {
                let mut ev = Event::new(EventKind::ElevateOk, id).with_code(elevate.to_u8() as i32);
                ev = ev.with_payload(shell.into_bytes());
                self.events.push(ev);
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
                self.mode = mode;
                self.server_version = version;
                // 令牌**只留在引擎里**：摘要里一个字节都不出现（摘要会进日志、
                // 会显示在界面上，凭据不能走那两条路）。
                self.attach_token = attach_token;
                // ★ **从这一刻起，磁盘上的旧令牌不许再覆盖它**。
                //
                // 真机缺陷（2026-10-06）：客户端 `from=handshake` 带出去的却是
                // **上一次连接**的令牌，而执行端说 `this connection is handshake
                // #2 (its own token sha=c643cdc0)`。能造成这一点的只有一条路：
                // 本次连接的 `HELLO_OK` 已经把新令牌放进来了，**之后又被一次
                // 「导入」用磁盘上的旧值盖掉**。而磁盘上那个值必然过期——执行端
                // **每条连接都新生成令牌**。
                self.token_from_handshake = true;
                // 诊断记账（**只有指纹**）：下一次真机一看就知道这次 `HELLO_OK`
                // 到了没有、到了之后引擎认的是哪个令牌。
                self.last_token_use = Some(TokenUse {
                    op: "hello_ok",
                    session_id: String::new(),
                    token_sha: if self.attach_token.is_empty() {
                        String::new()
                    } else {
                        bshell_core::registry::token_fingerprint(&self.attach_token)
                    },
                    from: TokenSource::Handshake,
                });
                // `key=value` lines rather than prose: the UI renders its own
                // localised labels from these fields, so no English text ever
                // reaches the screen.
                //
                // `keepalive` 是新加的一行：**老的 Kotlin 解析器按 `=` 切分**，
                // 多一行它只是多一条没人读的键，不会崩（见 `MainActivity` 的
                // 摘要解析）。客户端据此决定要不要显示「会话」入口。
                let summary = format!(
                    "version={version}\nserver={server}\nos={os}\nmode={mode}\nshell={shell}\ncwd={cwd}\nkeepalive={}",
                    i32::from(self.keep_alive_available())
                );
                self.events.push(
                    Event::new(EventKind::HelloOk, id)
                        .with_code(mode.as_u8() as i32)
                        .with_payload(summary.into_bytes()),
                );
            }
            Message::Stdout { data } => {
                self.events
                    .push(Event::new(EventKind::Stdout, id).with_payload(data));
            }
            Message::Stderr { data } => {
                self.events
                    .push(Event::new(EventKind::Stderr, id).with_payload(data));
            }
            Message::Exit {
                code,
                flags,
                duration_ms,
            } => {
                let mut event = Event::new(EventKind::Exit, id).with_code(code);
                event.flags = flags.0;
                event.payload = format!("{duration_ms}").into_bytes();
                self.events.push(event);
            }
            // `Message::Error` 的**完整**处理在下面（它还要兼管「会话没了」的
            // 记账）。这里只留一句注释，免得后来人以为漏了一条。
            Message::Pong { echo } => {
                self.events
                    .push(Event::new(EventKind::Pong, id).with_payload(echo));
            }
            // 文件传输。注意 `id` 在文件这套消息里没有意义（一次只传一个文件），
            // 但保留它让事件格式和别的种类一致。
            Message::FileOk {
                path,
                size,
                offset,
            } => {
                self.events.push(
                    Event::new(EventKind::FileOk, id)
                        .with_payload(format!("{size}\t{offset}\t{path}").into_bytes()),
                );
            }
            Message::FileData { data } => {
                self.events
                    .push(Event::new(EventKind::FileData, id).with_payload(data));
            }
            Message::FileEnd => {
                self.events.push(Event::new(EventKind::FileEnd, id));
            }
            // 服务端报自己的网络地址：界面拿它预填 WiFi 的地址框。
            //
            // 文本格式（字段次序固定，界面按位置取）：
            //   `文件端口 \t 终端端口 \t 设备名 \t 蓝牙地址 \t 地址1 \t 地址2...`
            //
            // 端口为 0 表示那条通道没开；设备名和蓝牙地址可能为空串
            // （执行端没权限探到自己的地址时）——**空就是空，界面显示成空**，
            // 不要瞎编一个地址出来。
            Message::NetInfo {
                addrs,
                port,
                terminal_port,
                device_name,
                bt_address,
            } => {
                let mut text = format!("{port}\t{terminal_port}\t{device_name}\t{bt_address}");
                for a in &addrs {
                    text.push('\t');
                    text.push_str(a);
                }
                self.events
                    .push(Event::new(EventKind::NetInfo, id).with_payload(text.into_bytes()));
            }
            Message::FileListOk { path, entries } => {
                self.events.push(
                    Event::new(EventKind::FileListOk, id).with_payload(encode_listing(&path, &entries)),
                );
            }
            // --- 会话保活（v2）------------------------------------------------
            //
            // 会话列表：**每个会话一行**文本，客户端按 TAB 切。
            // 空列表也要发一条事件（客户端据此把界面清空），所以不能因为
            // `sessions.is_empty()` 就跳过。
            //
            // `boot_id` 拼在**最后一行之后**不好解析，所以放在 payload 的
            // 第一行（`boot=<id>`），之后每个会话一行。第一行以 `boot=` 开头，
            // 客户端一眼就能分开「执行端的启动标识」和「会话行」。
            Message::SessionList { sessions, boot_id } => {
                let mut text = format!("boot={boot_id}");
                for s in sessions.iter() {
                    text.push('\n');
                    text.push_str(&encode_session_info(s));
                }
                self.events.push(
                    Event::new(EventKind::SessionInfo, id)
                        .with_code(sessions.len() as i32)
                        .with_payload(text.into_bytes()),
                );
            }
            // 服务端也可以单发一条（例如刚创建会话时主动报一声）。
            Message::SessionInfo { info } => {
                // ★ 如果这一条是**本连接的自动会话**（`own = 1`），就把「本连接
                // 握手那个令牌」按它的 id 记进令牌表。
                //
                // ⚠️ **这是 2026-10-06 真机缺陷的补丁**：在这之前，自动会话的
                // 令牌只有在客户端**显式 `SESSION_ATTACH` 过一次**之后才会进表
                // （见下面 `SessionOk` 那条分支）。而正常客户端根本不会去附身
                // 「自己那条自动会话」——服务端建会话时就替它附好了，它直接认领。
                // 于是表里没有这条会话，`token_for(id)` 只能回落到握手令牌……
                // 回落值本身是对的，问题是**当回落值还不可用时**（引擎刚起、
                // 令牌表刚从磁盘导入、握手令牌还没到位）就会发出去一个空令牌；
                // 更要紧的是：只要表里没有这条，任何**新加**的按会话操作
                // （第一个就是 `SESSION_RENAME`）都只能靠回落，而回落这条路
                // 在真机上从来没有流量走过（`SESSION_ATTACH` 不走它）。
                // 把 id 在「知道它是我们自己的」那一刻就记进来，表就完整了。
                let (info_id, _attached, own) = decode_session_info_row(&encode_session_info(&info));
                if own {
                    self.remember_own_session(&info_id);
                }
                self.events.push(
                    Event::new(EventKind::SessionInfo, id)
                        .with_code(1)
                        .with_payload(encode_session_info(&info).into_bytes()),
                );
            }
            Message::SessionReplay {
                id: _session_id,
                seq_start,
                data,
            } => {
                // ⚠️ `data` 为空 = **纯定位标记**（服务端在回放开头发的），
                // 也要如实交给客户端：它靠 `seq_start` 判断「有没有丢一段」，
                // 靠「这次给的起点 == 我请求的起点」决定要不要清屏。
                let event = Event::new(EventKind::SessionReplay, id)
                    .with_payload(data)
                    .with_seq_start(seq_start);
                // 记账：客户端下次 `ATTACH` 要从这里接着要。
                self.received_seq = seq_start + event.payload.len() as u64;
                self.events.push(event);
            }
            Message::SessionOk {
                id: session_id,
                next_seq,
                attached,
                // ★ 新建会话时服务端把**该会话自己的**令牌交回来（其它路径为空）。
                attach_token,
                // ★ 2026-10-07（凭据可选）：这条会话是不是**开放**的 ✓
                //   1 = 不校验令牌 ✓ 谁都能附 ✓
                //   老执行端不发这个字节 ⇒ 读到 0 ✓ = 要凭据 ✓ 安全默认 ✓。
                open,
            } => {
                if open != 0 {
                    self.forget_session_token(&session_id);
                } else if !attach_token.is_empty() {
                    self.remember_session_token(&session_id, &attach_token);
                } else if attached && !self.session_tokens.contains_key(&session_id) {
                    // A normal attach acknowledges the token we already sent. The current
                    // handshake token is only the fallback when that request had no table entry.
                    self.remember_own_session(&session_id);
                }
                // 记住会话 id，供「重连之后自动附回」用。
                //
                // `attached == false`（新建会话那条应答）**也要记**：客户端拿到的
                // 就是「以后附回这一条」。至于「现在谁附在上面」，由服务端随后
                // 那条 `SESSION_INFO` 的 attached 位如实告诉客户端——这里只管
                // 「下次附回哪条」。
                self.attached_session = Some(session_id.clone());
                self.received_seq = next_seq;
                self.events.push(
                    Event::new(EventKind::SessionInfo, id)
                        .with_code(if attached { 1 } else { 0 })
                        .with_payload(
                            format!("{session_id}\t{next_seq}\t{}", i32::from(attached)).into_bytes(),
                        ),
                );
            }
            // 会话没了（被杀 / 解释器退出）：客户端要把自己记的那个 id 清掉，
            // 否则下次重连会去附一个不存在的会话。
            Message::Error { code, message } => {
                let mut gone = None;
                if code == ErrorCode::NotFound {
                    if let Some(id) = self.attached_session.clone() {
                        if message.contains(&id) {
                            self.attached_session = None;
                            self.received_seq = 0;
                            // 它的令牌也一起丢掉：这条会话没了，留着只会误导。
                            self.session_tokens.remove(&id);
                            gone = Some(id);
                        }
                    }
                }
                self.events.push(
                    Event::new(EventKind::Error, id)
                        .with_code(code.as_u16() as i32)
                        .with_payload(message.into_bytes()),
                );
                if let Some(session_id) = gone {
                    self.events.push(
                        Event::new(EventKind::SessionGone, id).with_payload(session_id.into_bytes()),
                    );
                }
            }
            // Server-to-client messages we do not need to act on.
            _ => {}
        }
    }

    /// Take everything queued for the socket.
    pub fn take_outbox(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.outbox)
    }

    pub fn outbox_len(&self) -> usize {
        self.outbox.len()
    }

    /// Take everything that happened since the last call.
    pub fn take_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }

    pub fn pending_event_count(&self) -> usize {
        self.events.len()
    }

    /// Encode the pending events without consuming them, so a caller with a
    /// fixed buffer can discover the required size first.
    pub fn encode_pending_events(&self) -> Vec<u8> {
        Engine::encode_events(&self.events)
    }

    pub fn clear_events(&mut self) {
        self.events.clear();
    }

    /// Wire format of the batch returned by `take_events`, described once here
    /// so the JNI bridge and the Kotlin parser cannot drift apart:
    ///
    /// ```text
    /// u32 count
    /// repeat count times:
    ///   u8  kind
    ///   u32 id
    ///   i32 code
    ///   u8  flags
    ///   u32 payload_len
    ///   payload bytes
    /// ```
    pub fn encode_events(events: &[Event]) -> Vec<u8> {
        // An empty batch is encoded as zero bytes so that "nothing happened" is
        // simply "length 0" for the C ABI and the Kotlin side.
        if events.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(16 + events.len() * 24);
        out.extend_from_slice(&(events.len() as u32).to_be_bytes());
        for e in events {
            out.push(e.kind as u8);
            out.extend_from_slice(&e.id.to_be_bytes());
            out.extend_from_slice(&e.code.to_be_bytes());
            out.push(e.flags);
            out.extend_from_slice(&(e.payload.len() as u32).to_be_bytes());
            out.extend_from_slice(&e.payload);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bshell_proto::{decode_payload, ErrorCode, ExitFlags};

    /// Read the frames the engine queued, as a fake server would.
    fn drain_outbox(engine: &mut Engine) -> Vec<Envelope> {
        let bytes = engine.take_outbox();
        let mut buf = bytes;
        let mut out = Vec::new();
        while let Some(env) = take_frame(&mut buf, DEFAULT_MAX_FRAME).unwrap() {
            out.push(env);
        }
        assert!(buf.is_empty(), "engine produced a partial frame");
        out
    }

    fn server_frame(id: u32, message: Message) -> Vec<u8> {
        let payload = encode_payload(&Envelope::new(id, message));
        let mut out = (payload.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(&payload);
        out
    }

    #[test]
    fn hello_is_queued_as_the_first_frame_with_id_zero() {
        let mut engine = Engine::new();
        engine.hello("tok", "app", SessionMode::Exec);
        let frames = drain_outbox(&mut engine);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].id, 0);
        match &frames[0].message {
            Message::Hello {
                version,
                token,
                client,
                mode,
                ..
            } => {
                assert_eq!(*version, PROTOCOL_VERSION);
                assert_eq!(token, "tok");
                assert_eq!(client, "app");
                assert_eq!(*mode, SessionMode::Exec);
            }
            other => panic!("expected HELLO, got {other:?}"),
        }
    }

    #[test]
    fn command_ids_are_unique_and_start_at_one() {
        let mut engine = Engine::new();
        engine.hello("tok", "app", SessionMode::Exec);
        let _ = engine.take_outbox();
        let a = engine.exec("echo a", 0);
        let b = engine.exec("echo b", 0);
        let c = engine.ping();
        assert_eq!((a, b, c), (1, 2, 3));
        let frames = drain_outbox(&mut engine);
        assert_eq!(frames.iter().map(|f| f.id).collect::<Vec<_>>(), vec![1, 2, 3]);
    }

    /// 一条 32 字节的假令牌，内容按字节序号排（便于在断言里认出「是不是它」）。
    fn handshake_token() -> Vec<u8> {
        (0u8..32).collect()
    }

    /// 握手（v2 + 32 字节令牌 + shell 模式 ⇒ 保活可用）。
    fn handshaken_engine() -> Engine {
        let mut engine = Engine::new();
        engine.hello("tok", "app", SessionMode::Shell);
        let _ = engine.take_outbox();
        engine.feed(&server_frame(
            0,
            Message::HelloOk {
                version: PROTOCOL_VERSION,
                server: "bsh-server".into(),
                os: "android/aarch64".into(),
                mode: SessionMode::Shell,
                cwd: "/sdcard".into(),
                shell: "/system/bin/sh".into(),
                attach_token: handshake_token(),
            },
        ));
        let _ = engine.take_events();
        assert!(engine.keep_alive_available());
        engine
    }

    /// 服务端报一条会话（`own = 1` = 本连接的自动会话）。
    fn feed_session_info(engine: &mut Engine, id: &str, own: bool, name: &str) {
        let info = bshell_proto::SessionInfo {
            id: id.to_string(),
            cols: 80,
            rows: 24,
            attached: own,
            own,
            name: name.to_string(),
            ..Default::default()
        };
        engine.feed(&server_frame(1, Message::SessionInfo { info }));
        let _ = engine.take_events();
    }

    /// ★ **端到端（引擎层）：改名的令牌必须是那条会话的令牌**。
    ///
    /// 这条用例是 2026-10-06 真机缺陷的直接产物，**core 的 24 条集成用例照不到
    /// 它**：那 24 条用的是 core 层的原生测试客户端，`SESSION_RENAME` 直接带
    /// `self.attach_token`，根本不经过 `bshell-android` 的 `token_for`。
    /// 所以它们可以全绿而真机不通——真机第一次走 `token_for` 的就是改名。
    ///
    /// 要验的三件事：
    /// 1. 客户端**从没附身过**自己那条自动会话（真机就是这样：服务端建会话时
    ///    替它附好了），改名仍必须带对令牌；
    /// 2. 带出去的令牌**等于握手那个**（自动会话的令牌就是它）；
    /// 3. 空串改名（清除）走同一条路。
    #[test]
    fn session_rename_carries_the_sessions_own_token() {
        let mut engine = handshaken_engine();
        let id = "57b3bbe0a26231a0ba8a249152ef336e";

        // 服务端报会话列表：这一条是本连接的自动会话（own = 1）。
        // ⚠️ 全程**没有**任何 SESSION_ATTACH —— 真机就是这条路径。
        feed_session_info(&mut engine, id, true, "");

        // 改名。
        let rc = engine.session_rename(id, "构建环境");
        assert!(rc >= 0, "the engine must queue the rename (rc = {rc})");
        let frames = drain_outbox(&mut engine);
        assert_eq!(frames.len(), 1, "exactly one frame: {frames:?}");
        match &frames[0].message {
            Message::SessionRename {
                id: got_id,
                token,
                name,
            } => {
                assert_eq!(got_id, id);
                assert_eq!(name, "构建环境");
                assert_eq!(
                    token.len(),
                    bshell_proto::ATTACH_TOKEN_LEN,
                    "the rename must carry a full 32-byte token, not an empty fallback"
                );
                assert_eq!(
                    token.as_slice(),
                    handshake_token().as_slice(),
                    "the auto session's token IS the handshake token — the rename must send \
                     exactly that. This is the assertion the core-level tests cannot make: \
                     they never go through the engine's per-session token table."
                );
            }
            other => panic!("expected SESSION_RENAME, got {other:?}"),
        }

        // 清除名称（空串）走同一条路，令牌一样要对。
        let rc = engine.session_rename(id, "");
        assert!(rc >= 0);
        let frames = drain_outbox(&mut engine);
        match &frames[0].message {
            Message::SessionRename { token, name, .. } => {
                assert_eq!(name, "");
                assert_eq!(token.as_slice(), handshake_token().as_slice());
            }
            other => panic!("expected SESSION_RENAME, got {other:?}"),
        }
    }

    /// 改名**不需要先附身**（用户可能给一条没附着的会话改名）。
    ///
    /// 真机上客户端从来没发过 `SESSION_ATTACH`，所以这条必须成立：
    /// `token_for` 不许把「有没有附身过」当成前提。
    #[test]
    fn renaming_a_session_that_was_never_attached_still_carries_its_token() {
        let mut engine = handshaken_engine();
        let id = "9d558ec95577e16f2259957f56970e24";

        // 列表里这条**不是**自己的（own = 0），而且客户端从没附身过它。
        // 这种会话自己没有令牌在客户端手上——引擎只能回落到握手令牌，
        // 而服务端对「别人建的会话」本来就会拒（Unauthorized）。
        // 这里要验的是**别发空令牌**：空令牌连会话都定位不到，
        // 排进队列只是浪费一次往返。
        feed_session_info(&mut engine, id, false, "");
        let rc = engine.session_rename(id, "别人的会话");
        assert!(rc >= 0, "the engine must still queue it (rc = {rc})");
        let frames = drain_outbox(&mut engine);
        match &frames[0].message {
            Message::SessionRename { token, .. } => assert_eq!(
                token.len(),
                bshell_proto::ATTACH_TOKEN_LEN,
                "even for someone else's session the frame must carry a full token \
                 (the server decides; the engine must not send an empty one)"
            ),
            other => panic!("expected SESSION_RENAME, got {other:?}"),
        }
    }

    #[test]
    fn reattaching_keeps_the_original_session_token() {
        let id = "57b3bbe0a26231a0ba8a249152ef336e";
        let original_token = vec![0x11; bshell_proto::ATTACH_TOKEN_LEN];
        let mut engine = handshaken_engine();
        engine.attached_session = Some(id.to_string());
        engine.remember_session_token(id, &original_token);

        engine.feed(&server_frame(
            0,
            Message::HelloOk {
                version: PROTOCOL_VERSION,
                server: "bsh-server".into(),
                os: "android/aarch64".into(),
                mode: SessionMode::Shell,
                cwd: "/sdcard".into(),
                shell: "/system/bin/sh".into(),
                attach_token: handshake_token(),
            },
        ));
        let _ = engine.take_outbox();

        for _ in 0..2 {
            assert!(engine.session_attach(id, 0) >= 0);
            let frames = drain_outbox(&mut engine);
            match &frames[0].message {
                Message::SessionAttach { token, .. } => assert_eq!(token, &original_token),
                other => panic!("expected SESSION_ATTACH, got {other:?}"),
            }
            engine.feed(&server_frame(
                0,
                Message::SessionOk {
                    id: id.to_string(),
                    next_seq: 0,
                    attached: true,
                    attach_token: Vec::new(),
                    open: 0,
                },
            ));
            assert_eq!(engine.session_tokens.get(id), Some(&original_token));
        }
    }

    /// ★ **诊断摘要必须能区分「表里命中」与「回落握手令牌」**。
    ///
    /// 这是排查真机那类「同一次握手、两边指纹不同」问题的唯一抓手：
    /// 两条路的修法完全不同，所以 `from=` 必须准。同时验指纹与两侧算法一致
    /// （它调的就是 core 那一个函数）。
    #[test]
    fn the_token_use_diagnostic_names_the_source_and_the_fingerprint() {
        let mut engine = handshaken_engine();
        let id = "2ad2aec6bddb35f4753189c601786106";

        // --- ① 表里没有这条 ⇒ 回落握手令牌 ---
        let rc = engine.session_rename(id, "x");
        assert!(rc >= 0);
        let line = engine.last_token_use_line();
        assert_eq!(
            line,
            format!(
                "sessionRename id=2ad2aec6 token_sha={} from=handshake",
                bshell_core::registry::token_fingerprint(&handshake_token())
            ),
            "a session that is not in the table must report from=handshake"
        );
        // 摘要里**不许**出现令牌内容（长度 64 的 hex 也不许）。
        assert!(
            !line.contains(&crate::engine::hex(&handshake_token())),
            "the diagnostic must never contain the token itself: {line}"
        );

        // --- ② 表里有这条（例如主动新建的会话）⇒ 表里命中 ---
        let own_token = vec![0x77u8; 32];
        engine.remember_session_token(id, &own_token);
        let rc = engine.session_rename(id, "x");
        assert!(rc >= 0);
        let line = engine.last_token_use_line();
        assert_eq!(
            line,
            format!(
                "sessionRename id=2ad2aec6 token_sha={} from=session-table",
                bshell_core::registry::token_fingerprint(&own_token)
            ),
            "a session that HAS its own token must report from=session-table"
        );

        // --- ③ 其它按会话操作也走同一套记账（attach / detach / kill / clearLog）---
        for (op, line) in [
            ("sessionAttach", {
                engine.session_attach(id, 0);
                engine.last_token_use_line()
            }),
            ("sessionDetach", {
                engine.session_detach(id);
                engine.last_token_use_line()
            }),
            ("sessionKill", {
                engine.session_kill(id);
                engine.last_token_use_line()
            }),
            ("sessionClearLog", {
                engine.session_clear_log(id);
                engine.last_token_use_line()
            }),
        ] {
            assert!(
                line.starts_with(op),
                "every per-session op must record its own name: expected {op}, got {line}"
            );
            assert!(
                line.contains("from=session-table"),
                "and it must report the source: {line}"
            );
        }
        let _ = engine.take_outbox();

        // --- ④ 两边都没有 ⇒ none（不是「回落成功」）---
        let mut fresh = Engine::new();
        // 没握手（attach_token 为空）、表也空。这里直接调内部函数最省事。
        let token = fresh.token_for("sessionRename", id);
        assert!(token.is_empty());
        assert!(
            fresh.last_token_use_line().contains("from=none"),
            "no token at all must be reported as from=none, never as handshake: {}",
            fresh.last_token_use_line()
        );
    }

    /// ★ **`HELLO_OK` 之后，导入旧令牌不许再覆盖它**（2026-10-06 真机缺陷）。
    ///
    /// 真机现场一句话：客户端 `from=handshake` 带出去的却是**上一次连接**的
    /// 令牌，而执行端说 `this connection is handshake #2 (its own token
    /// sha=c643cdc0)`、客户端带的是 `#1` 那个。
    ///
    /// 引擎里能写 `attach_token` 的只有两处：`HelloOk` 与 `set_attach_token_hex`
    /// （Kotlin 的 `sessionImportToken`）。既然 `HELLO_OK` 给的是 #2 而引擎认的是
    /// #1，那就只能是**导入发生在 `HELLO_OK` 之后**，用磁盘上的旧值盖掉了新值。
    /// 而磁盘上那个值必然过期：执行端**每条连接都新生成令牌**。
    ///
    /// 所以引擎自己守住这条不变量：**服务端的新令牌只进不出**。
    #[test]
    fn a_late_import_cannot_clobber_the_handshake_token() {
        let mut engine = handshaken_engine();
        let id = "0a4ec55971faec1331a5b5e0afce4292";

        // 本次连接的令牌已经在引擎里了（HelloOk 给的）。
        assert_eq!(
            engine.attach_token.as_slice(),
            handshake_token().as_slice(),
            "sanity: the handshake token is in place"
        );

        // 磁盘上那个**旧**令牌（上一次连接的）想写进来。
        let stale = vec![0xEEu8; 32];
        assert!(
            !engine.set_attach_token_hex(&crate::engine::hex(&stale)),
            "the engine must REFUSE to import a token once the server has given one"
        );
        assert_eq!(
            engine.attach_token.as_slice(),
            handshake_token().as_slice(),
            "and the handshake token must still be the one in use"
        );

        // 改名带出去的必须还是本次连接那个（这正是真机失败的那一步）。
        let rc = engine.session_rename(id, "改名");
        assert!(rc >= 0, "the rename must still be queued");
        let frames = drain_outbox(&mut engine);
        match &frames[0].message {
            Message::SessionRename { token, .. } => {
                assert_eq!(
                    token.as_slice(),
                    handshake_token().as_slice(),
                    "the rename must carry THIS connection's token (the real-device bug was \
                     that a late import replaced it with the previous connection's)"
                );
                assert_ne!(token.as_slice(), stale.as_slice());
            }
            other => panic!("expected SESSION_RENAME, got {other:?}"),
        }

        // 而且被拒的导入要留下诊断痕迹（只有指纹，没有令牌内容）。
        let line = engine.last_token_use_line();
        assert!(
            line.starts_with("sessionRename"),
            "the later rename overwrites the record; got {line}"
        );
    }

    /// 反过来：**`HELLO_OK` 之前**导入是允许的（客户端重启、会话还活着那条路），
    /// 之后 `HELLO_OK` 会把它换成服务端的新令牌。
    #[test]
    fn an_import_before_the_handshake_is_still_accepted() {
        let mut engine = Engine::new();
        let restored = vec![0x33u8; 32];
        assert!(
            engine.set_attach_token_hex(&crate::engine::hex(&restored)),
            "before any handshake the engine must accept the persisted token"
        );
        assert_eq!(engine.attach_token.as_slice(), restored.as_slice());

        // 握手到了：服务端的新令牌赢。
        engine.feed(&server_frame(
            0,
            Message::HelloOk {
                version: PROTOCOL_VERSION,
                server: "bsh-server".into(),
                os: "android/aarch64".into(),
                mode: SessionMode::Shell,
                cwd: "/sdcard".into(),
                shell: "/system/bin/sh".into(),
                attach_token: handshake_token(),
            },
        ));
        let _ = engine.take_events();
        assert_eq!(engine.attach_token.as_slice(), handshake_token().as_slice());

        // 之后再来一次导入（真机上就是这一下把东西改坏的）⇒ 必须被拒。
        assert!(!engine.set_attach_token_hex(&crate::engine::hex(&restored)));
        assert_eq!(engine.attach_token.as_slice(), handshake_token().as_slice());
    }

    #[test]
    fn hello_ok_teaches_the_engine_which_mode_it_got() {        let mut engine = Engine::new();
        engine.hello("tok", "app", SessionMode::Exec);
        let _ = engine.take_outbox();
        engine.feed(&server_frame(
            0,
            Message::HelloOk {
                version: PROTOCOL_VERSION,
                server: "bsh-server 0.1.0".into(),
                os: "windows/x86_64".into(),
                mode: SessionMode::Shell,
                cwd: "C:\\tmp".into(),
                shell: "cmd.exe".into(),
                // 32 字节 = 协议要求的长度：`keep_alive_available()` 会校验它，
                // 所以这条测试也必须给一个**合法长度**的令牌（给空串的话
                // 引擎会认为「这台执行端不支持保活」，summary 里的
                // keepalive= 就变成 0，覆盖不到真正想验的那条路）。
                attach_token: (0u8..32).collect(),
            },
        ));
        assert_eq!(engine.mode, SessionMode::Shell);
        let events = engine.take_events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, EventKind::HelloOk);
        assert_eq!(events[0].code, SessionMode::Shell.as_u8() as i32);

        // The payload is a stable key=value contract that the Android UI parses
        // to render its own localised labels.
        let text = events[0].payload_text();
        assert!(text.contains("shell=cmd.exe"), "{text}");
        assert!(text.contains("mode=shell"), "{text}");
        assert!(text.contains("cwd=C:\\tmp"), "{text}");
        assert!(text.contains("server=bsh-server 0.1.0"), "{text}");
        for line in text.lines() {
            assert!(line.contains('='), "every line is a key=value pair: {line:?}");
        }
    }

    #[test]
    fn output_and_exit_become_events_tagged_with_the_command_id() {
        let mut engine = Engine::new();
        engine.feed(&server_frame(
            7,
            Message::Stdout {
                data: b"hello\r\n".to_vec(),
            },
        ));
        engine.feed(&server_frame(
            7,
            Message::Stderr {
                data: b"oops\n".to_vec(),
            },
        ));
        engine.feed(&server_frame(
            7,
            Message::Exit {
                code: 3,
                duration_ms: 120,
                flags: ExitFlags::empty().with(ExitFlags::TIMED_OUT),
            },
        ));

        let events = engine.take_events();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].kind, EventKind::Stdout);
        assert_eq!(events[0].payload, b"hello\r\n");
        assert_eq!(events[1].kind, EventKind::Stderr);
        assert_eq!(events[2].kind, EventKind::Exit);
        assert_eq!(events[2].id, 7);
        assert_eq!(events[2].code, 3);
        assert!(ExitFlags(events[2].flags).contains(ExitFlags::TIMED_OUT));
    }

    #[test]
    fn a_frame_split_across_two_feeds_is_reassembled() {
        let mut engine = Engine::new();
        let frame = server_frame(
            1,
            Message::Stdout {
                data: b"split me".to_vec(),
            },
        );
        let cut = frame.len() - 4;
        assert_eq!(engine.feed(&frame[..cut]), 0, "no complete frame yet");
        assert_eq!(engine.feed(&frame[cut..]), 1);
        let events = engine.take_events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].payload, b"split me");
    }

    #[test]
    fn several_frames_in_one_feed_are_all_decoded() {
        let mut engine = Engine::new();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&server_frame(
            1,
            Message::Stdout {
                data: b"a".to_vec(),
            },
        ));
        bytes.extend_from_slice(&server_frame(
            2,
            Message::Stderr {
                data: b"b".to_vec(),
            },
        ));
        bytes.extend_from_slice(&server_frame(
            3,
            Message::Exit {
                code: 0,
                duration_ms: 1,
                flags: ExitFlags::empty(),
            },
        ));
        assert_eq!(engine.feed(&bytes), 3);
        assert_eq!(engine.take_events().len(), 3);
    }

    #[test]
    fn a_ping_from_the_server_produces_no_event() {
        // PING is a client-to-server message; seeing one must be harmless.
        let mut engine = Engine::new();
        assert_eq!(engine.feed(&server_frame(1, Message::Ping)), 1);
        assert!(engine.take_events().is_empty());
        assert!(engine.encode_pending_events().is_empty());
    }

    #[test]
    fn errors_surface_as_events_with_the_error_code() {
        let mut engine = Engine::new();
        engine.feed(&server_frame(
            4,
            Message::Error {
                code: ErrorCode::Denied,
                message: "blocked by policy".into(),
            },
        ));
        let events = engine.take_events();
        assert_eq!(events[0].kind, EventKind::Error);
        assert_eq!(events[0].code, ErrorCode::Denied.as_u16() as i32);
        assert_eq!(events[0].payload_text(), "blocked by policy");
    }

    #[test]
    fn a_broken_stream_is_reported_once_and_stops_parsing() {
        let mut engine = Engine::new();
        // Announce a 4 MiB frame; the default ceiling is 1 MiB.
        engine.feed(&(4u32 * 1024 * 1024).to_be_bytes());
        let events = engine.take_events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, EventKind::ProtocolError);
        assert!(engine.fatal.is_some());

        // Further input is ignored rather than misparsed.
        assert_eq!(engine.feed(&server_frame(1, Message::Ping)), 0);
        assert!(engine.take_events().is_empty());
    }

    #[test]
    fn event_encoding_round_trips_through_a_hand_written_parser() {
        let mut engine = Engine::new();
        engine.feed(&server_frame(
            9,
            Message::Stdout {
                data: b"abc".to_vec(),
            },
        ));
        engine.feed(&server_frame(
            9,
            Message::Exit {
                code: 0,
                duration_ms: 5,
                flags: ExitFlags::empty(),
            },
        ));
        let blob = Engine::encode_events(&engine.take_events());

        // Parse it the way the Kotlin side does: walk field by field, consume
        // every byte, and check both events.
        let mut p = 0usize;
        let count = u32::from_be_bytes(blob[p..p + 4].try_into().unwrap());
        p += 4;
        assert_eq!(count, 2);

        let mut parsed = Vec::new();
        for _ in 0..count {
            let kind = blob[p];
            p += 1;
            let id = u32::from_be_bytes(blob[p..p + 4].try_into().unwrap());
            p += 4;
            let code = i32::from_be_bytes(blob[p..p + 4].try_into().unwrap());
            p += 4;
            let flags = blob[p];
            p += 1;
            let len = u32::from_be_bytes(blob[p..p + 4].try_into().unwrap()) as usize;
            p += 4;
            let payload = blob[p..p + len].to_vec();
            p += len;
            parsed.push((kind, id, code, flags, payload));
        }
        assert_eq!(p, blob.len(), "every byte of the batch must be consumed");
        assert_eq!(
            parsed[0],
            (EventKind::Stdout as u8, 9, 0, 0, b"abc".to_vec())
        );
        assert_eq!(parsed[1].0, EventKind::Exit as u8);
        assert_eq!(parsed[1].1, 9);
    }

    #[test]
    fn cancel_and_bye_use_the_right_message_kinds_and_ids() {
        let mut engine = Engine::new();
        engine.cancel(42);
        engine.bye("done");
        let frames = drain_outbox(&mut engine);
        assert_eq!(frames[0].id, 42);
        assert!(matches!(frames[0].message, Message::Cancel));
        assert!(matches!(frames[1].message, Message::Bye { .. }));

        // The queued bytes must be decodable by the shared codec.
        let payload = encode_payload(&frames[1]);
        assert_eq!(decode_payload(&payload).unwrap().id, frames[1].id);
    }

    // -----------------------------------------------------------------------
    // 「会话 id → 令牌」表的导出 / 导入（2026-10-06）
    // -----------------------------------------------------------------------

    const ID_A: &str = "0123456789abcdef0123456789abcdef";
    const ID_B: &str = "fedcba9876543210fedcba9876543210";

    fn tok(byte: u8) -> Vec<u8> {
        vec![byte; bshell_proto::ATTACH_TOKEN_LEN]
    }

    /// 导出的格式必须和客户端 prefs 里那份一致：`id:hex` 每行一条、末尾无换行。
    #[test]
    fn the_token_table_exports_one_id_colon_hex_per_line() {
        let mut engine = Engine::new();
        engine.remember_session_token(ID_A, &tok(0x11));
        engine.remember_session_token(ID_B, &tok(0x22));
        let table = engine.session_token_table_export();
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 2, "{table}");
        // 排序过：输出稳定，便于比对「存下来的东西有没有变」。
        assert_eq!(lines[0], format!("{ID_A}:{}", "11".repeat(32)));
        assert_eq!(lines[1], format!("{ID_B}:{}", "22".repeat(32)));
        assert!(!table.ends_with('\n'), "末尾不该有换行：{table:?}");
    }

    /// 没有条目时导出**空串**（正常状态，不是错误）。
    #[test]
    fn an_empty_token_table_exports_an_empty_string() {
        let engine = Engine::new();
        assert_eq!(engine.session_token_table_export(), "");
    }

    /// ★ 导入是**合并**：同 id 覆盖，**已有的条目不能被清掉**。
    ///
    /// 这条是核心：握手时引擎里已经装了本次连接的令牌，导入一清空就把它冲掉，
    /// 表现为「导入之后反而附不回去」。
    #[test]
    fn importing_the_token_table_merges_instead_of_replacing() {
        let mut engine = Engine::new();
        // 引擎里先有本次连接那条（模拟握手后的状态）。
        engine.remember_session_token(ID_A, &tok(0x01));
        engine.remember_session_token(ID_B, &tok(0x02));

        // 磁盘上那份：A 是新值（覆盖），另有一条 C（新增）。
        let id_c = "11112222333344445555666677778888";
        let table = format!(
            "{ID_A}:{}\n{id_c}:{}",
            "aa".repeat(32),
            "cc".repeat(32)
        );
        assert_eq!(engine.session_token_table_import(&table), 2);

        let exported = engine.session_token_table_export();
        assert!(exported.contains(&format!("{ID_A}:{}", "aa".repeat(32))), "{exported}");
        assert!(exported.contains(&format!("{id_c}:{}", "cc".repeat(32))), "{exported}");
        // ★ B 没被清掉。
        assert!(
            exported.contains(&format!("{ID_B}:{}", "02".repeat(32))),
            "import must merge, not replace: {exported}"
        );
    }

    /// 坏行只跳过它自己：不因为一行脏数据把整张表丢了。
    #[test]
    fn bad_lines_are_skipped_not_fatal() {
        let mut engine = Engine::new();
        let table = format!(
            "not-a-session:{}",
            "11".repeat(32)
        );
        let table = format!(
            "{table}\nno-colon-here\n{ID_A}:zznothex\n{ID_B}:{}\n{ID_A}:{}",
            "22".repeat(31), // 31 字节：长度不对，跳过
            "33".repeat(32)
        );
        assert_eq!(engine.session_token_table_import(&table), 1, "只该收下最后那条合法的");
        let exported = engine.session_token_table_export();
        assert_eq!(exported, format!("{ID_A}:{}", "33".repeat(32)));
    }

    /// 导出 → 导入 → 导出：**幂等**（客户端「存了再读回来」不该改变内容）。
    #[test]
    fn export_import_round_trips() {
        let mut engine = Engine::new();
        engine.remember_session_token(ID_A, &tok(0x5A));
        engine.remember_session_token(ID_B, &tok(0xA5));
        let first = engine.session_token_table_export();

        let mut other = Engine::new();
        assert_eq!(other.session_token_table_import(&first), 2);
        assert_eq!(other.session_token_table_export(), first);
    }
}
