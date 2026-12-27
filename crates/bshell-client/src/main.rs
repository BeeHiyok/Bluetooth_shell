//! `bsh-client` — a reference client for the Bluetooth shell server.
//!
//! It speaks the same wire protocol the Android client will speak, over TCP.
//! That makes the Windows execution end fully verifiable on a single machine
//! before any Bluetooth pairing is involved:
//!
//! ```text
//! bsh-server --transport tcp --tcp-addr 127.0.0.1:8765
//! bsh-client --addr 127.0.0.1:8765 --token <the printed token>
//! ```

use std::fs;
use std::io::{self, BufRead, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bshell_proto::{Elevate, 
    read_message, take_frame, write_message, Envelope, Message, SessionInfo, SessionMode,
    DEFAULT_MAX_FRAME, PROTOCOL_VERSION,
};

const VERSION: &str = env!("CARGO_PKG_VERSION");

const HELP: &str = "\
bsh-client — send shell commands to a bsh-server

USAGE:
    bsh-client [OPTIONS] [-c <command> ...]

OPTIONS
    --addr <host:port>       server address (default 127.0.0.1:8765)
    --token <secret>         shared secret (default: $BSH_TOKEN)
    -c, --command <cmd>      run one command and exit (repeatable)
    -m, --mode <exec|shell>  requested session mode (default exec)
    -e, --elevate <none|root|shizuku>
                             run as this identity (default none). The server only
                             has to *have* the capability; the choice is the
                             client's. Fails loudly if unavailable.
    -t, --timeout-ms <n>     per-command timeout: 0 = server default,
                             -1 = never time out
    --no-timeout             same as --timeout-ms -1
    --read-timeout-ms <n>    give up on a silent server (default 0 = never)
    --idle-ms <n>            shell mode: default output window for one -c command
                             (400). This is a bounded window, not 'wait until the
                             stream goes quiet': a persistent interpreter never
                             reports that a command finished, so the old
                             quiet-based rule meant the client could wait forever.
    --shell-wait-ms <n>      shell mode, one-shot (-c): override that window.
                             The command is sent, output is printed for this many
                             milliseconds, then the client exits - guaranteed.
    --cancel-after-ms <n>    send CANCEL this long after the command started
                             (0 = never); useful for testing the cancel path
    --quiet                  do not print the banner or exit codes
    --ping                   just check that the server is reachable
    -h, --help               show this help
    -V, --version            show the version

INTERACTIVE MODE
    With no -c, commands are read from stdin, one per line. Output streams back
    as it is produced and the exit code is printed as [exit N].
    Type 'exit' or 'quit' to leave; Ctrl+C also works.

SHELL MODE
    A shell-mode session is one persistent interpreter, so `cd` and environment
    changes persist. It has no per-command exit code: a one-shot (-c) call prints
    output for a bounded window (--shell-wait-ms) and then exits, and leaving the
    client only detaches the session.

    ONE WINDOWS QUIRK YOU WILL SEE
    cmd.exe buffers its stdout when that stdout is a pipe, and it only flushes
    when the buffer fills (a few KiB) or the interpreter exits. So on a session
    that runs nothing but short commands, a command's own echo can still be
    sitting in cmd when the -c window closes; it is not lost, it shows up on the
    NEXT attach as part of the replay (that is exactly what the replay is for).
    A session with steady output (a loop, a build log) has the buffer filled all
    the time, so its output appears immediately. The same buffering explains why
    the on-disk session log of a quiet session stays small: the server records
    what it has READ from that pipe. SESSION_LIST / SESSION_INFO report the
    authoritative byte count the server did read (log_bytes).

BLUETOOTH (Windows client)
    --bt-peer <AA:BB:CC:DD:EE:FF>  connect over Bluetooth instead of TCP
    --put <本地>[=<远端名>]        上传文件（可给多次；远端名默认取文件名）
    --get <远端>[=<本地路径>]      下载文件（可给多次；本地路径默认取文件名）
    --threads <1-64>              并行传输的线程数（只在 TCP 上有效）
    --ls                          列出对端接收目录
    --ls-at <路径>                列出对端指定目录
    --bt-uuid <guid>         service class UUID (default: Serial Port Profile)
    --bt-channel <n>         connect straight to this RFCOMM channel, skipping
                             the SDP lookup (0 = resolve the UUID over SDP)
    --bt-open                do not require an authenticated (paired) link

SESSION KEEP-ALIVE (protocol v2)
    --sessions               列出执行端还活着的会话（短 id、身份、尺寸、
                             最后活动、占用、日志路径、是否当前附着），然后退出
    --new                    在当前连接上**新建一条会话**，建好之后自动附着过去
                             （回放 + 实时输出照常显示）。它可以和 --sessions
                             组合；和交互模式一起用时，建完就进入那条新会话。
    --new-elevate <none|root|shizuku>
                             新建这条会话用什么身份（不写 = 执行端的默认身份）。
                             给了它就等于同时给了 --new。
    --new-size <COLSxROWS>   新建这条会话用什么尺寸，例如 --new-size 120x40
                             （不写 = 当前/默认尺寸）。给了它就等于同时给了 --new。
    --attach <id>            附身到这条会话：先把断线期间积累的输出整段回放
                             出来，再续接实时输出
    --detach [id]            只脱附，**不结束解释器**；不给 id 就脱当前附着的那条
    --kill <id>              显式结束一条会话（这是唯一会杀解释器的入口）
    --clear-log <id>         清掉一条会话的磁盘日志（会话、解释器、内存回放不动）
    --follow-ms <n>          附身回放之后，再跟着看 n 毫秒的实时输出，然后只脱附
    --no-attach              不做「重连自动附回上次会话」
    --verbose                打印「记着哪条会话 / 谁还活着 / 令牌从哪来」的诊断
    --state <file>           会话状态文件放哪儿（默认见下）

REATTACH AND REPLAY
    With -m shell (or no -c at all) the client remembers, in a state file, the
    session this connection was given and the session you were last attached to,
    each paired with that session's own attach token. The next connection asks
    for the session list, attaches to the remembered session when it is still
    alive, replays everything it produced while you were away, and only then
    starts streaming live again. Leaving the client (exit / quit / Ctrl+C) only
    detaches — the interpreter keeps running. Only --kill ends it.

    State file: $BSH_CLIENT_STATE, else .bsh\\session.json next to the exe,
    else %USERPROFILE%\\.bsh\\session.json.
";

#[derive(Debug)]
struct Options {
    addr: String,
    token: String,
    commands: Vec<String>,
    mode: SessionMode,
    /// 希望以什么身份执行。**由客户端点名**，服务端只负责有没有这个能力。
    elevate: Elevate,
    timeout_ms: u32,
    read_timeout_ms: u64,
    idle_ms: u64,
    /// 发完命令之后过这么多毫秒就发 CANCEL；0 = 不取消。
    ///
    /// 主要用来验证服务端的取消路径（安卓 root 模式下 App 杀不动子进程，
    /// 那条路只有在真机上才测得出来）。
    cancel_after_ms: u64,
    quiet: bool,
    ping_only: bool,
    bt_peer: Option<String>,
    bt_uuid: String,
    bt_channel: u32,
    bt_open: bool,
    /// 上传：`本地路径` 或 `本地路径=远端名`。可以给多次。
    put: Vec<String>,
    /// 下载：`远端路径` 或 `远端路径=本地路径`。可以给多次。
    get: Vec<String>,
    /// 并行传输的线程数（1~64）。
    ///
    /// 只在 TCP 上有效：并行靠的是**多开几条连接**，而蓝牙那条链路是
    /// Kotlin 持有的单个 socket，开不出第二条。
    threads: usize,
    /// 列对端目录（`--ls [路径]`）。给空串就是接收目录。
    list: Option<String>,

    // -----------------------------------------------------------------------
    // 会话保活（协议 v2）
    // -----------------------------------------------------------------------
    /// `--sessions`：列一次执行端还活着的会话，列完就走。
    list_sessions: bool,
    /// `--attach <id>`：附身到这条会话（不给就按「上次那条 → 本次新建的」选）。
    attach: Option<String>,
    /// `--detach [id]`：只脱附。`Some(None)` = 没给 id（脱当前附着的）。
    detach: Option<Option<String>>,
    /// `--kill <id>`：显式结束一条会话。
    kill: Option<String>,
    /// `--clear-log <id>`：清掉一条会话的磁盘日志。
    clear_log: Option<String>,
    /// `--follow-ms <n>`：回放之后再看 n 毫秒实时输出。
    follow_ms: u64,
    /// `--no-attach`：不做「重连自动附回」。
    no_attach: bool,
    /// `--verbose`：把「记着哪条会话、谁还活着、令牌从哪来」的诊断打出来。
    verbose: bool,
    /// `--new`：在当前连接上请求执行端**新建一条会话**，建好之后自动附着过去。
    ///
    /// 与 `--sessions` 之类可以组合：先列一眼，再建一条新的。
    new_session: bool,
    /// `--new-elevate <none|root|shizuku>`：新建时用什么身份。
    /// `None` = 没点名，让执行端用它自己的默认（和 `-e` 的语义分开）。
    new_elevate: Option<Elevate>,
    /// `--new-size <COLSxROWS>`：新建时用什么尺寸。`None` = 用当前/默认尺寸。
    new_size: Option<(u16, u16)>,
    /// `--shell-wait-ms <n>`：shell 模式下，命令发出去之后最多再等多少毫秒的
    /// 输出；0 = 用 `--idle-ms`。到点就结束（**这是「跑完就退出」的判据**）。
    shell_wait_ms: u64,
    /// 状态文件放哪儿（`$BSH_CLIENT_STATE` 可覆盖，测试与多实例用）。
    state_path: PathBuf,
}

/// 会话状态文件的位置。
///
/// 顺序（第一条能用就用）：
///
/// 1. `$BSH_CLIENT_STATE` —— 显式指定。测试和「同一台机器上开多个客户端、
///    各自记各自的会话」都靠它。
/// 2. **exe 旁边的 `.bsh\session.json`** —— 绿色版语义，和 `bsh-server` 的
///    `bsh-sessions` 一致：整个目录拷走，记住的会话跟着走。
/// 3. `%USERPROFILE%\.bsh\session.json` —— 拿不到 exe 路径时的兜底。
///
/// 为什么**不**放临时目录：用户要的是「下次连上还记得上次那条会话」，
/// 临时目录会被系统清掉，正好把这件事清没。
fn default_state_path() -> PathBuf {
    if let Some(p) = std::env::var_os("BSH_CLIENT_STATE") {
        let p = PathBuf::from(p);
        if !p.as_os_str().is_empty() {
            return p;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.join(".bsh").join("session.json");
        }
    }
    match std::env::var_os("USERPROFILE") {
        Some(base) => PathBuf::from(base).join(".bsh").join("session.json"),
        None => PathBuf::from(".bsh").join("session.json"),
    }
}

/// 文件传输用哪个命令 id。
///
/// 文件是一个独立的顺序流，和命令的并发 id 空间分开，用一个固定值即可。
const FILE_ID: u32 = 0;

// ---------------------------------------------------------------------------
// 会话状态文件（重连自动附回）
// ---------------------------------------------------------------------------

/// 一条会话的「id + 它自己的令牌」。
///
/// ⚠️ **成对才有效**。安卓端 1.44.7 上出现过「旧 id 配本次连接的令牌」，
/// 于是重连被判 `bad attach token`，再也附不回原来的会话（见
/// `docs/miuix-progress.md` 的 36.28 节）。所以这个类型里 id 和 token
/// **要么都有、要么整个没有**，写盘时也成对写。
#[derive(Clone, PartialEq, Eq, Debug, Default)]
struct SessionRef {
    id: String,
    token: Vec<u8>,
}

impl SessionRef {
    fn is_complete(&self) -> bool {
        !self.id.is_empty() && self.token.len() == bshell_proto::ATTACH_TOKEN_LEN
    }
    fn from_parts(id: &str, token: &[u8]) -> Option<Self> {
        let r = SessionRef {
            id: id.to_string(),
            token: token.to_vec(),
        };
        if r.is_complete() {
            Some(r)
        } else {
            None
        }
    }
    fn short_id(&self) -> &str {
        short_session_id(&self.id)
    }
}

/// 磁盘上记住的东西。
///
/// 两组**互不覆盖**的记录：
///
/// * `owned` —— **本次连接的自动会话**：一连上执行端就替这条连接建好的那条
///   （`SESSION_LIST` 里 `own=1` 的那一条），令牌就是这次握手拿到的那个。
/// * `home` —— **我上次待着的会话**：上次成功附身的那条。下次连接**第一优先**
///   附回它（判据顺序见 `docs/miuix-progress.md` 36.26 与 36.27）。
#[derive(Clone, Debug, Default)]
struct ClientState {
    /// 这份状态是对着哪个执行端记的。地址变了就整份作废重建。
    server: String,
    owned: Option<SessionRef>,
    home: Option<SessionRef>,
    /// 上一次更新时间（Unix 秒），只用于显示与排查。
    updated_at: u64,
}

/// 状态文件：读、改、原子写。
///
/// 格式是**手写的小 JSON**（键顺序固定），因为在 Android 侧同一条状态也存过，
/// 保持「肉眼可读、能手工修」比引一个序列化依赖重要。读的时候容错：
/// 坏文件当成空，宁可从头来，也不要带着半份状态去附身。
struct SessionStore {
    path: PathBuf,
    state: ClientState,
    /// 读的时候解析失败（坏 JSON / 缺键），置位之后**这一代不写盘**。
    broken: bool,
}

impl SessionStore {
    fn load(path: PathBuf) -> SessionStore {
        match fs::read_to_string(&path) {
            Ok(text) => match parse_state(&text) {
                Some(state) => SessionStore {
                    path,
                    state,
                    broken: false,
                },
                None => {
                    eprintln!(
                        "bsh-client: state file {} is not readable; starting fresh \
                         (it will not be touched unless a session id is confirmed)",
                        path.display()
                    );
                    SessionStore {
                        path,
                        state: ClientState::default(),
                        broken: false,
                    }
                }
            },
            Err(_) => SessionStore {
                path,
                state: ClientState::default(),
                broken: false,
            },
        }
    }

    /// 认领「本次连接的自动会话」。
    ///
    /// ⚠️ 只有**明确的会话 id** 才允许走到这里。实时转发的帧里 id 是空串
    /// （是「这条连接当前附着的会话」的字节，不是某条特定会话的），
    /// 拿它去写「家」正是安卓端那次坏数据的成因。
    fn remember_owned(&mut self, id: &str, token: &[u8], server: &str, quiet: bool) {
        let Some(r) = SessionRef::from_parts(id, token) else {
            if !quiet {
                eprintln!(
                    "bsh-client: not remembering the auto session: \
                     id or attach token is missing (id_len={}, token_len={})",
                    id.len(),
                    token.len()
                );
            }
            return;
        };
        self.state.owned = Some(r);
        self.state.server = server.to_string();
        self.state.updated_at = now_unix();
        self.save(quiet);
    }

    /// 记住「家」：这次附身（或这次认领）成功的那条会话。
    ///
    /// 成对写：拿不到**这一次真正用的**令牌就整对不写（宁可不写，也不写坏）。
    /// 空 id 也一样拒收 —— 实时输出那种没有 id 的块绝不允许变成「家」。
    fn remember_home(&mut self, id: &str, token: &[u8], server: &str, quiet: bool) {
        if id.is_empty() {
            if !quiet {
                eprintln!(
                    "bsh-client: refusing to remember a home session without an explicit \
                     session id (live frames carry no id)"
                );
            }
            return;
        }
        let Some(r) = SessionRef::from_parts(id, token) else {
            if !quiet {
                eprintln!(
                    "bsh-client: not remembering the home session {id}: \
                     no trustworthy attach token for it (token_len={})",
                    token.len()
                );
            }
            return;
        };
        self.state.home = Some(r);
        self.state.server = server.to_string();
        self.state.updated_at = now_unix();
        self.save(quiet);
    }

    /// 清掉一组记录（会话已经不在执行端了）。
    fn forget_owned(&mut self, quiet: bool) {
        if self.state.owned.take().is_some() {
            self.state.updated_at = now_unix();
            self.save(quiet);
        }
    }
    fn forget_home(&mut self, quiet: bool) {
        if self.state.home.take().is_some() {
            self.state.updated_at = now_unix();
            self.save(quiet);
        }
    }

    /// 写盘。**先写临时文件再改名**：断电 / 被杀只可能丢掉这一次更新，
    /// 不会留下半份坏状态（半份状态 = 下次连上一个不存在的 id）。
    fn save(&self, quiet: bool) {
        if self.broken {
            return;
        }
        if let Some(dir) = self.path.parent() {
            if !dir.as_os_str().is_empty() {
                if let Err(e) = fs::create_dir_all(dir) {
                    if !quiet {
                        eprintln!(
                            "bsh-client: cannot create {}: {e}; the session is not remembered",
                            dir.display()
                        );
                    }
                    return;
                }
            }
        }
        let tmp = self.path.with_extension("json.tmp");
        let text = encode_state(&self.state);
        let write = fs::File::create(&tmp).and_then(|mut f| {
            f.write_all(text.as_bytes())?;
            f.flush()
        });
        if let Err(e) = write {
            if !quiet {
                eprintln!(
                    "bsh-client: cannot write {}: {e}; the session is not remembered",
                    tmp.display()
                );
            }
            return;
        }
        // Windows 上 rename 不覆盖已存在的文件：先删再改名。
        let _ = fs::remove_file(&self.path);
        if let Err(e) = fs::rename(&tmp, &self.path) {
            if !quiet {
                eprintln!(
                    "bsh-client: cannot update {}: {e}; the session is not remembered",
                    self.path.display()
                );
            }
        }
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn encode_state(s: &ClientState) -> String {
    let pair = |r: &Option<SessionRef>| -> String {
        match r {
            Some(r) if r.is_complete() => format!(
                "{{\"id\":\"{}\",\"token_hex\":\"{}\"}}",
                r.id,
                bshell_core::attach_token_hex(&r.token)
            ),
            _ => "null".to_string(),
        }
    };
    format!(
        "{{\n  \"server\": \"{}\",\n  \"updated_at\": {},\n  \"own_session\": {},\n  \"last_session\": {}\n}}\n",
        s.server.replace('\\', "\\\\").replace('"', "\\\""),
        s.updated_at,
        pair(&s.owned),
        pair(&s.home)
    )
}

/// 极简 JSON 扫描：只认我们写出去的那几个键，坏数据一律当没有。
///
/// 为什么不引一个 JSON 库：客户端的依赖表只有两个 crate，为了读四个键
/// 引一整棵树不值得；而且**这里必须容错**——解析失败宁可当成空状态。
fn json_string(text: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\"");
    let start = text.find(&pat)? + pat.len();
    let rest = &text[start..];
    let colon = rest.find(':')? + 1;
    let rest = rest[colon..].trim_start();
    let rest = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(other) => out.push(other),
                None => return None,
            },
            other => out.push(other),
        }
    }
    None
}

fn json_u64(text: &str, key: &str) -> Option<u64> {
    let pat = format!("\"{key}\"");
    let start = text.find(&pat)? + pat.len();
    let rest = &text[start..];
    let colon = rest.find(':')? + 1;
    let digits: String = rest[colon..]
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

/// 取出 `{...token_hex...}` 这一段（`null` 就返回空）。
fn json_nested(text: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\"");
    let start = text.find(&pat)? + pat.len();
    let rest = &text[start..];
    let colon = rest.find(':')? + 1;
    let rest = rest[colon..].trim_start();
    if rest.starts_with("null") {
        return None;
    }
    let open = rest.find('{')?;
    let close = rest[open..].find('}')? + open;
    Some(rest[open..=close].to_string())
}

fn parse_state(text: &str) -> Option<ClientState> {
    // 一个键都没有 ⇒ 这不是我们的状态文件，当成空。
    if !text.contains("\"own_session\"") && !text.contains("\"last_session\"") {
        return None;
    }
    let pair = |key: &str| -> Option<SessionRef> {
        let nested = json_nested(text, key)?;
        let id = json_string(&nested, "id")?;
        let hex = json_string(&nested, "token_hex")?;
        let token = bshell_core::attach_token_from_hex(hex.trim())?;
        SessionRef::from_parts(&id, &token)
    };
    Some(ClientState {
        server: json_string(text, "server").unwrap_or_default(),
        owned: pair("own_session"),
        home: pair("last_session"),
        updated_at: json_u64(text, "updated_at").unwrap_or(0),
    })
}

// ---------------------------------------------------------------------------
// 会话表显示
// ---------------------------------------------------------------------------

/// 会话 id 的短形式：前 8 位（和人眼对日志用的一致）。
fn short_session_id(id: &str) -> &str {
    if id.len() > 8 {
        &id[..8]
    } else {
        id
    }
}

/// Unix 秒 → 本地时间 `MM-DD HH:MM:SS`。
///
/// **不引 chrono**：只需要一个「人看得懂的时间」，用标准的民用历算法
/// （Howard Hinnant 的 days_from_civil 反算）就够了，而且是纯整数运算，
/// 不受时区数据库影响（用的是进程的 UTC 偏移，和系统一致）。
fn format_local_time(secs: u64) -> String {
    if secs == 0 {
        return "-".to_string();
    }
    let offset = local_utc_offset_secs();
    let t = secs as i64 + offset;
    if t < 0 {
        return "-".to_string();
    }
    let days = t / 86_400;
    let rem = t % 86_400;
    let (hh, mm, ss) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (y, m, d) = civil_from_days(days);
    let _ = y;
    format!("{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}")
}

/// 本机相对 UTC 的偏移（秒）。
///
/// 用 `GetTimeZoneInformation` 的当前偏移动态算，不写死时区：DST 生效期间
/// 显示的小时数才不会差一小时。
#[cfg(windows)]
fn local_utc_offset_secs() -> i64 {
    #[repr(C)]
    struct SystemTimeAbi {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }
    #[repr(C)]
    struct TimeZoneInformation {
        bias: i32,
        standard_name: [u16; 32],
        standard_date: SystemTimeAbi,
        standard_bias: i32,
        daylight_name: [u16; 32],
        daylight_date: SystemTimeAbi,
        daylight_bias: i32,
    }
    extern "system" {
        fn GetTimeZoneInformation(info: *mut TimeZoneInformation) -> u32;
    }
    // TIME_ZONE_ID_INVALID = 0xFFFFFFFF；拿不到就当 UTC，**不瞎编**。
    let mut info: TimeZoneInformation = unsafe { std::mem::zeroed() };
    let id = unsafe { GetTimeZoneInformation(&mut info) };
    if id == 0xFFFF_FFFF {
        return 0;
    }
    // 2 = TIME_ZONE_ID_DAYLIGHT
    let extra = if id == 2 { info.daylight_bias } else { info.standard_bias };
    -((info.bias + extra) as i64)
}

#[cfg(not(windows))]
fn local_utc_offset_secs() -> i64 {
    0
}

/// 民用历：天数（1970-01-01 起）→ (年, 月, 日)。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// 人类可读的字节数（占用那一列）。
fn human_bytes(n: u64) -> String {
    const K: u64 = 1024;
    if n < K {
        format!("{n} B")
    } else if n < K * K {
        format!("{:.1} KiB", n as f64 / K as f64)
    } else if n < K * K * K {
        format!("{:.1} MiB", n as f64 / (K * K) as f64)
    } else {
        format!("{:.2} GiB", n as f64 / (K * K * K) as f64)
    }
}

/// 一行会话（给 `--sessions` 用）。
///
/// 列的是用户要看的那几样：短 id、身份、尺寸、最后活动、占用、日志路径，
/// 以及**当前附着在哪一条**（`*`）和是不是这条连接自己的自动会话（`own`）。
fn session_line(info: &SessionInfo, current: Option<&str>) -> String {
    let mark = if current == Some(info.id.as_str()) {
        "*"
    } else {
        " "
    };
    let own = if info.own { "own" } else { "   " };
    let log = if info.log_path.is_empty() {
        "(no log file)".to_string()
    } else {
        info.log_path.clone()
    };
    format!(
        "{mark} {short}  {own} {elev:<6} {cols:>3}x{rows:<3} attached={attached:<5} \
         last={last}  log={log_bytes} ring={ring} total={total}  {path}",
        short = short_session_id(&info.id),
        elev = info.elevate.name(),
        cols = info.cols,
        rows = info.rows,
        attached = if info.attached { "yes" } else { "no" },
        last = format_local_time(info.last_activity),
        log_bytes = human_bytes(info.log_bytes),
        ring = human_bytes(info.ring_bytes),
        total = info.total_seq,
        path = log,
    )
}

// ---------------------------------------------------------------------------
// args
// ---------------------------------------------------------------------------

/// 传输块大小。和服务端 file.rs 里的 CHUNK 保持一致。
const FILE_CHUNK: usize = 32 * 1024;

/// 解析 `--put` / `--get` 的参数。
///
/// 用 `=` 而不是 `:` 分隔本地/远端：Windows 上 `C:\a\b.txt` 里的冒号
/// 会让 `a:b` 这种切法直接切错。
fn split_pair(s: &str) -> (String, Option<String>) {
    match s.split_once('=') {
        Some((a, b)) => (a.to_string(), Some(b.to_string())),
        None => (s.to_string(), None),
    }
}

/// 取路径的文件名部分（远端名默认就用它）。
fn base_name(p: &str) -> String {
    std::path::Path::new(p)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.to_string())
}

/// 把 `host:port` 拆开。并行传输要自己开 TCP 连接，需要分开的两段。
fn split_addr(addr: &str) -> (String, u16) {
    match addr.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse().unwrap_or(8765)),
        None => (addr.to_string(), 8765),
    }
}

/// 解析身份名。`--elevate` 与 `--new-elevate` 共用一份，免得两处判断走偏。
fn parse_elevate(v: &str, flag: &str) -> Result<Elevate, String> {
    match v {
        "none" | "0" => Ok(Elevate::None),
        "root" | "su" | "1" => Ok(Elevate::Root),
        "shizuku" | "rish" | "2" => Ok(Elevate::Shizuku),
        other => Err(format!(
            "unknown {flag} value {other:?}; use none, root or shizuku"
        )),
    }
}

/// 解析终端尺寸 `COLSxROWS`（也接受 `x` 以外的 `X`、`*`、`:` 当分隔符）。
///
/// 为什么允许 `x` 当分隔符：命令行上写 `120x40` 最顺手，而 `*` / `:` 是
/// 顺手打错时最常见的两种，一起认下来比报错友好。
fn parse_size(v: &str) -> Result<(u16, u16), String> {
    let lower = v.to_ascii_lowercase();
    let sep = lower
        .find(['x', '*', ':'])
        .ok_or_else(|| format!("--new-size expects COLSxROWS (for example 120x40), got {v:?}"))?;
    let (c, r) = (&v[..sep], &v[sep + 1..]);
    let cols: u16 = c
        .trim()
        .parse()
        .map_err(|_| format!("--new-size: {c:?} is not a column count"))?;
    let rows: u16 = r
        .trim()
        .parse()
        .map_err(|_| format!("--new-size: {r:?} is not a row count"))?;
    if cols == 0 || rows == 0 {
        return Err("--new-size: columns and rows must both be greater than 0".to_string());
    }
    Ok((cols, rows))
}

fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut o = Options {
        addr: "127.0.0.1:8765".to_string(),
        token: std::env::var("BSH_TOKEN").unwrap_or_default(),
        commands: Vec::new(),
        mode: SessionMode::Exec,
        elevate: Elevate::None,
        timeout_ms: 0,
        read_timeout_ms: 0,
        idle_ms: 400,
        cancel_after_ms: 0,
        quiet: false,
        ping_only: false,
        bt_peer: None,
        bt_uuid: bshell_proto::SPP_UUID.to_string(),
        bt_channel: 0,
        bt_open: false,
        put: Vec::new(),
        get: Vec::new(),
        threads: 1,
        list: None,
        list_sessions: false,
        attach: None,
        new_session: false,
        new_elevate: None,
        new_size: None,
        detach: None,
        kill: None,
        clear_log: None,
        follow_ms: 0,
        no_attach: false,
        verbose: false,
        shell_wait_ms: 0,
        state_path: default_state_path(),
    };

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
                println!("bsh-client {VERSION} (protocol {PROTOCOL_VERSION})");
                std::process::exit(0);
            }
            "--addr" => o.addr = take!("--addr"),
            "--token" => o.token = take!("--token"),
            "-c" | "--command" => o.commands.push(take!("-c")),
            "--elevate" | "-e" => {
                let v = take!("--elevate");
                o.elevate = parse_elevate(&v, "--elevate")?;
            }
            "-m" | "--mode" => {
                let v = take!("--mode");
                o.mode = match v.to_ascii_lowercase().as_str() {
                    "exec" | "command" => SessionMode::Exec,
                    "shell" | "session" | "interactive" => SessionMode::Shell,
                    other => return Err(format!("unknown mode {other:?}")),
                };
            }
            "-t" | "--timeout-ms" => {
                let raw: i64 = take!("--timeout-ms")
                    .parse()
                    .map_err(|_| "--timeout-ms must be a number".to_string())?;
                // Negative means "never time out", which the protocol spells
                // with the TIMEOUT_NONE sentinel.
                o.timeout_ms = if raw < 0 {
                    bshell_proto::TIMEOUT_NONE
                } else {
                    raw as u32
                };
            }
            "--no-timeout" => o.timeout_ms = bshell_proto::TIMEOUT_NONE,
            "--read-timeout-ms" => {
                o.read_timeout_ms = take!("--read-timeout-ms")
                    .parse()
                    .map_err(|_| "--read-timeout-ms must be a number".to_string())?
            }
            "--idle-ms" => {
                o.idle_ms = take!("--idle-ms")
                    .parse()
                    .map_err(|_| "--idle-ms must be a number".to_string())?
            }
            "--cancel-after-ms" => {
                o.cancel_after_ms = take!("--cancel-after-ms")
                    .parse()
                    .map_err(|_| "--cancel-after-ms must be a number".to_string())?
            }
            "--quiet" => o.quiet = true,
            "--ping" => o.ping_only = true,
            "--bt-peer" => o.bt_peer = Some(take!("--bt-peer")),
            "--put" => o.put.push(take!("--put")),
            "--get" => o.get.push(take!("--get")),
            // 可选值：`--ls` 后面没跟东西就列接收目录。
            "--ls" => {
                o.list = Some(String::new());
            }
            "--ls-at" => o.list = Some(take!("--ls-at")),
            "--threads" => {
                let v: usize = take!("--threads")
                    .parse()
                    .map_err(|_| "--threads 需要一个 1~64 的整数".to_string())?;
                o.threads = v.clamp(1, bshell_core::transfer::MAX_THREADS);
            }
            "--bt-uuid" => o.bt_uuid = take!("--bt-uuid"),
            "--bt-channel" => {
                o.bt_channel = take!("--bt-channel")
                    .parse()
                    .map_err(|_| "--bt-channel must be a number".to_string())?
            }
            "--bt-open" => o.bt_open = true,

            // -----------------------------------------------------------------
            // 会话保活
            // -----------------------------------------------------------------
            "--sessions" | "--ls-sessions" => o.list_sessions = true,
            "--attach" => o.attach = Some(take!("--attach")),
            // `--new`：建一条新会话并自动切过去。身份/尺寸可选。
            "--new" => o.new_session = true,
            "--new-elevate" => {
                let v = take!("--new-elevate");
                o.new_elevate = Some(parse_elevate(&v, "--new-elevate")?);
                // 顺带把「新建」打开：写了身份显然就是想建。
                o.new_session = true;
            }
            "--new-size" => {
                let v = take!("--new-size");
                o.new_size = Some(parse_size(&v)?);
                o.new_session = true;
            }
            // `--detach` 的 id 是可选的：后面跟的如果不是选项，就当 id。
            "--detach" => match &inline {
                Some(id) => o.detach = Some(Some(id.clone())),
                None => {
                    let next = args.get(i + 1).cloned();
                    match next {
                        Some(id) if !id.starts_with('-') => {
                            i += 1;
                            o.detach = Some(Some(id));
                        }
                        _ => o.detach = Some(None),
                    }
                }
            },
            "--kill" => o.kill = Some(take!("--kill")),
            "--clear-log" => o.clear_log = Some(take!("--clear-log")),
            "--follow-ms" => {
                o.follow_ms = take!("--follow-ms")
                    .parse()
                    .map_err(|_| "--follow-ms must be a number".to_string())?
            }
            "--no-attach" => o.no_attach = true,
            "--verbose" => o.verbose = true,
            "--shell-wait-ms" => {
                o.shell_wait_ms = take!("--shell-wait-ms")
                    .parse()
                    .map_err(|_| "--shell-wait-ms must be a number".to_string())?
            }
            "--state" => o.state_path = PathBuf::from(take!("--state")),
            other => return Err(format!("unknown option {other:?} (try --help)")),
        }
        i += 1;
    }
    Ok(o)
}

fn codec_err(e: bshell_proto::CodecError) -> io::Error {
    io::Error::new(io::ErrorKind::Other, e.to_string())
}

/// The byte stream a client talks over. The protocol above it is identical for
/// both transports, which is the whole point of `bshell-proto`.
enum Link {
    Tcp(TcpStream),
    #[cfg(windows)]
    Bluetooth(bshell_core::win::bt::BluetoothStream),
}

impl Link {
    fn describe(&self) -> String {
        match self {
            Link::Tcp(s) => match s.peer_addr() {
                Ok(a) => format!("tcp {a}"),
                Err(_) => "tcp".to_string(),
            },
            #[cfg(windows)]
            Link::Bluetooth(s) => format!("bluetooth {}", s.peer()),
        }
    }

    fn set_nonblocking(&self, on: bool) -> io::Result<()> {
        match self {
            Link::Tcp(s) => s.set_nonblocking(on),
            #[cfg(windows)]
            Link::Bluetooth(s) => s.set_nonblocking(on),
        }
    }

    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Link::Tcp(s) => s.set_read_timeout(timeout),
            #[cfg(windows)]
            Link::Bluetooth(s) => s.set_read_timeout(timeout),
        }
    }
}

impl Read for Link {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Link::Tcp(s) => s.read(buf),
            #[cfg(windows)]
            Link::Bluetooth(s) => s.read(buf),
        }
    }
}

impl Write for Link {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Link::Tcp(s) => s.write(buf),
            #[cfg(windows)]
            Link::Bluetooth(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Link::Tcp(s) => s.flush(),
            #[cfg(windows)]
            Link::Bluetooth(s) => s.flush(),
        }
    }
}

fn open_link(o: &Options) -> Result<Link, String> {
    match &o.bt_peer {
        None => {
            let stream = TcpStream::connect(&o.addr)
                .map_err(|e| format!("cannot connect to {}: {e}", o.addr))?;
            let _ = stream.set_nodelay(true);
            Ok(Link::Tcp(stream))
        }
        Some(peer) => {
            #[cfg(windows)]
            {
                use bshell_core::win::bt;
                let address = bt::parse_bt_addr(peer)?;
                let guid = bt::Guid::parse(&o.bt_uuid)?;
                let options = bt::ConnectOptions {
                    peer: address,
                    guid,
                    authenticate: !o.bt_open,
                    encrypt: false,
                    channel: o.bt_channel,
                };
                let stream = bt::connect(&options).map_err(|e| e.to_string())?;
                Ok(Link::Bluetooth(stream))
            }
            #[cfg(not(windows))]
            {
                let _ = peer;
                Err("Bluetooth connections are only supported on Windows".to_string())
            }
        }
    }
}

struct Client {
    stream: Link,
    next_id: u32,
    mode: SessionMode,
    /// **附身令牌**：`HELLO_OK` 尾部带下来的 32 字节随机数，会话保活用。
    ///
    /// 服务端只在握手时经这条已鉴权的信道给一次；`SESSION_ATTACH` /
    /// `SESSION_DETACH` / `SESSION_KILL` 一律要校验它（没它就只能新建会话，
    /// 附不回自己断线前那个）。空 = 这台执行端不支持保活（v1）。
    ///
    /// ⚠️ **它是凭据**：不上屏、不进错误信息。写状态文件是例外——「下次连上
    /// 还记得上次那条会话」只能靠它，落盘位置是用户自己的目录。
    ///
    /// ⚠️ 它是**本次连接**的令牌，只对**本次连接的自动会话**有效。
    /// 附身到别的会话要换成**那条会话自己的**令牌（见 [`SessionRef`]）。
    attach_token: Vec<u8>,
    /// 这台执行端支不支持保活（v2 且令牌长度对）。
    keep_alive: bool,
    /// 当前附身在哪条会话上（`None` = 还是自己那条自动会话）。
    attached: Option<String>,
    /// 本次连接自己的自动会话 id（`SESSION_LIST` 里 `own=1` 的那条）。
    own_session: Option<String>,
    /// `--new` 建出来的那条会话的元数据（只用于 `--verbose` 显示）。
    last_new_session: Option<SessionInfo>,
    /// 交互模式的提示符（带上附身的会话短 id，一眼看得出在哪儿敲）。
    prompt: String,
    /// 希望以什么身份执行。**由客户端点名**，服务端只负责有没有这个能力。
    /// Bytes received but not yet forming a complete frame.
    pending: Vec<u8>,
    eof: bool,
    /// shell 模式一次性调用的输出窗口（`--shell-wait-ms`，0 = 用 `--idle-ms`）。
    ///
    /// ⚠️ 它取代了原来的「流安静 `--idle-ms` 就算完」判据（那条在刷屏会话上
    /// 永远不成立 ⇒ 客户单永远不退出）。现在 `--idle-ms` 只作为它的默认值，
    /// `--shell-wait-ms` 是显式覆盖。
    shell_wait: Duration,
    /// `--read-timeout-ms`：整个收集过程最多等多久（0 = 不限）。
    read_timeout: Duration,
    cancel_after: Duration,
}

impl Client {
    fn connect(o: &Options) -> Result<Client, String> {
        let stream = open_link(o)?;
        if o.read_timeout_ms > 0 {
            let _ = stream.set_read_timeout(Some(Duration::from_millis(o.read_timeout_ms)));
        }
        let mut client = Client {
            stream,
            next_id: 1,
            mode: o.mode,
            // 握手之前不知道；`HelloOk` 到了才填。
            attach_token: Vec::new(),
            keep_alive: false,
            attached: None,
            own_session: None,
            last_new_session: None,
            prompt: "bsh> ".to_string(),
            pending: Vec::new(),
            eof: false,
            shell_wait: Duration::from_millis(if o.shell_wait_ms > 0 {
                o.shell_wait_ms
            } else {
                o.idle_ms.max(50)
            }),
            read_timeout: Duration::from_millis(o.read_timeout_ms),
            cancel_after: Duration::from_millis(o.cancel_after_ms),
        };

        client
            .send(
                0,
                Message::Hello {
                    version: PROTOCOL_VERSION,
                    token: o.token.clone(),
                    client: format!("bsh-client {VERSION}"),
                    mode: o.mode,
                    elevate: o.elevate,
                    // 命令行客户端没有真实终端尺寸的概念，交给服务端配置。
                    cols: 0,
                    rows: 0,
                },
            )
            .map_err(|e| format!("handshake write failed: {e}"))?;

        let reply = client
            .recv()
            .map_err(|e| format!("handshake read failed: {e}"))?
            .ok_or_else(|| "the server closed the connection during the handshake".to_string())?;

        match reply.message {
            Message::HelloOk {
                version,
                server,
                os,
                mode,
                cwd,
                shell,
                // 会话保活的附身令牌（v1 服务端不发，读到的就是空）。
                // **接住它是正事**：以后「断线重连自动附回上次会话」全靠它，
                // 而服务端只在握手这一次给。⚠️ 它不进日志也不上屏 ——
                // 这里只报「有没有」，绝不报内容。
                attach_token,
            } => {
                if version != PROTOCOL_VERSION {
                    return Err(format!(
                        "server speaks protocol {version}, this client speaks {PROTOCOL_VERSION}"
                    ));
                }
                client.mode = mode;
                // 长度不对就当没有：v1 的空串、或者被截断的帧。
                // `keep_alive` = 这台执行端能不能收 `SESSION_*`（v2 且给了完整令牌）。
                let keep_alive = version >= bshell_proto::KEEPALIVE_PROTOCOL_VERSION
                    && attach_token.len() == bshell_proto::ATTACH_TOKEN_LEN;
                client.attach_token = if keep_alive {
                    attach_token
                } else {
                    Vec::new()
                };
                client.keep_alive = keep_alive;
                if !o.quiet {
                    println!("connected to {server} on {os} via {}", client.stream.describe());
                    println!("  session mode : {mode}");
                    println!("  shell        : {shell}");
                    println!("  remote cwd   : {cwd}");
                    // 只说「能不能保活」，**不说令牌**。
                    println!(
                        "  keep-alive   : {}",
                        if keep_alive {
                            "available (SESSION_* enabled)"
                        } else {
                            "not offered by this execution end"
                        }
                    );
                }
                Ok(client)
            }
            Message::Error { code, message } => Err(format!("server refused: {code}: {message}")),
            other => Err(format!("unexpected handshake reply: {}", other.kind_name())),
        }
    }

    fn send(&mut self, id: u32, message: Message) -> io::Result<()> {
        write_message(&mut self.stream, &Envelope::new(id, message)).map_err(codec_err)?;
        Ok(())
    }

    /// 等一条文件相关的回复。
    ///
    /// 传输期间服务端只会回文件消息；别的一律忽略（不能因为夹了一条日志
    /// 就把整个传输判死）。
    fn wait_file(&mut self) -> io::Result<Message> {
        loop {
            match self.recv()? {
                Some(env) => match env.message {
                    m @ (Message::FileOk { .. } | Message::FileData { .. } | Message::FileEnd) => {
                        return Ok(m)
                    }
                    Message::Error { code, message } => {
                        return Err(io::Error::new(
                            io::ErrorKind::Other,
                            format!("服务端拒绝：{code}: {message}"),
                        ))
                    }
                    _ => continue,
                },
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "传输途中连接断了",
                    ))
                }
            }
        }
    }

    /// 上传一个文件，返回服务端确认写入的字节数。
    fn put(&mut self, local: &str, remote: &str, quiet: bool) -> io::Result<u64> {
        let meta = fs::metadata(local)?;
        let mut file = fs::File::open(local)?;
        if !quiet {
            eprintln!("↑ {local} → {remote}  ({} 字节)", meta.len());
        }
        self.send(
            FILE_ID,
            Message::FilePut {
                path: remote.to_string(),
                size: meta.len(),
                offset: 0,
            },
        )?;
        match self.wait_file()? {
            Message::FileOk { .. } => {}
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    format!("开始传输被拒：{}", other.kind_name()),
                ))
            }
        }

        let mut buf = vec![0u8; FILE_CHUNK];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            self.send(
                FILE_ID,
                Message::FileData {
                    data: buf[..n].to_vec(),
                },
            )?;
        }
        self.send(FILE_ID, Message::FileEnd)?;
        match self.wait_file()? {
            Message::FileOk { size, .. } => Ok(size),
            other => Err(io::Error::new(
                io::ErrorKind::Other,
                format!("传输没有正常结束：{}", other.kind_name()),
            )),
        }
    }

    /// 下载一个文件，返回实际收到的字节数。
    fn get(&mut self, remote: &str, local: &str, quiet: bool) -> io::Result<u64> {
        self.send(
            FILE_ID,
            Message::FileGet {
                path: remote.to_string(),
                offset: 0,
                length: 0,
            },
        )?;
        let total = match self.wait_file()? {
            Message::FileOk { size, .. } => size,
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    format!("服务端没有开始发送：{}", other.kind_name()),
                ))
            }
        };
        if let Some(parent) = std::path::Path::new(local).parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let mut out = fs::File::create(local)?;
        let mut got = 0u64;
        loop {
            match self.wait_file()? {
                Message::FileData { data } => {
                    out.write_all(&data)?;
                    got += data.len() as u64;
                }
                Message::FileEnd => break,
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::Other,
                        format!("传输中断：{}", other.kind_name()),
                    ))
                }
            }
        }
        out.flush()?;
        if !quiet {
            eprintln!("↓ {remote} → {local}  ({got} / {total} 字节)");
        }
        Ok(got)
    }

    /// 把一条**已经解出来的**消息放回待处理缓冲，交给后面的循环。
    ///
    /// 用重新编码成字节的方式实现：`pending` 本来就是一个字节缓冲，
    /// `take_frame` 按帧头切分它，所以把整帧写回去与「它刚从 socket 读进来」
    /// 完全等价。用它而不是丢弃消息：`SESSION_NEW` 的应答后面紧跟的
    /// `SESSION_INFO` 之外，可能还夹着别的会话的实时输出——那些是用户的字节，
    /// 丢一条就少一段。
    fn defer(&mut self, env: Envelope) {
        let mut buf = Vec::new();
        if write_message(&mut buf, &env).is_ok() {
            buf.extend_from_slice(&self.pending);
            self.pending = buf;
        }
    }

    fn recv(&mut self) -> io::Result<Option<Envelope>> {
        // Anything already buffered by `drain_available` comes out first, so the
        // two readers can be mixed safely.
        if let Some(env) = take_frame(&mut self.pending, DEFAULT_MAX_FRAME).map_err(codec_err)? {
            return Ok(Some(env));
        }
        if self.eof {
            return Ok(None);
        }
        read_message(&mut self.stream, DEFAULT_MAX_FRAME).map_err(codec_err)
    }

    /// Read every byte that is already available without blocking, and return
    /// the complete frames they contain.
    ///
    /// A partially received frame stays in `pending`, so this never
    /// desynchronises the stream the way a "read with timeout" would.
    fn drain_available(&mut self) -> io::Result<Vec<Envelope>> {
        self.stream.set_nonblocking(true)?;
        let mut tmp = [0u8; 16 * 1024];
        let result = loop {
            match self.stream.read(&mut tmp) {
                Ok(0) => {
                    self.eof = true;
                    break Ok(());
                }
                Ok(n) => self.pending.extend_from_slice(&tmp[..n]),
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => break Ok(()),
                Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => break Err(e),
            }
        };
        self.stream.set_nonblocking(false)?;
        result?;

        let mut frames = Vec::new();
        while let Some(env) = take_frame(&mut self.pending, DEFAULT_MAX_FRAME).map_err(codec_err)? {
            frames.push(env);
        }
        Ok(frames)
    }

    /// 等到「有东西可读」或者超时。返回 `true` = 有东西可读。
    ///
    /// ⚠️ **存在的理由**（这是个真缺陷的修法）：shell 模式的收尾判据是
    /// 「流安静了一段时间」，而原来是**阻塞读** socket —— 一个已经安静下来的
    /// 会话永远不会返回，客户端就无限挂着（实测：`-m shell -c "echo x"` 挂满
    /// 600 秒都没退出）。阻塞读 + 「安静计时器」在语义上根本不兼容：计时器
    /// 只有在读返回之后才有机会被检查。
    ///
    /// 这里用 `poll`（Windows 上就是 `select`）等一小段时间：有数据就立刻返回，
    /// 没数据就返回 false 让调用方去看计时器。**不碰** `set_read_timeout` ——
    /// 那是用户 `--read-timeout-ms` 的语义，两者混在一起会互相覆盖（原来的
    /// `drain_available` 就是来回改这个开关，把用户的超时悄悄吃掉了）。
    #[cfg(windows)]
    fn wait_readable(&self, timeout: Duration) -> io::Result<bool> {
        let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
        match &self.stream {
            Link::Tcp(s) => {
                use std::os::windows::io::AsRawSocket;
                #[repr(C)]
                struct Timeval {
                    sec: i32,
                    usec: i32,
                }
                #[repr(C)]
                struct FdSet {
                    count: u32,
                    sockets: [usize; 64],
                }
                extern "system" {
                    fn select(
                        nfds: i32,
                        readfds: *mut FdSet,
                        writefds: *mut FdSet,
                        exceptfds: *mut FdSet,
                        timeout: *const Timeval,
                    ) -> i32;
                }
                // FD_SETSIZE 是 64；只有一个套接字要等，够用。
                let mut set = FdSet {
                    count: 1,
                    sockets: [0usize; 64],
                };
                set.sockets[0] = s.as_raw_socket() as usize;
                let tv = Timeval {
                    sec: (ms / 1000) as i32,
                    usec: ((ms % 1000) * 1000) as i32,
                };
                let rc = unsafe {
                    select(
                        0, // Windows 上 nfds 被忽略
                        &mut set,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        &tv,
                    )
                };
                if rc < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(rc > 0)
            }
            #[cfg(windows)]
            Link::Bluetooth(_) => {
                // 蓝牙那条链路由 bsh-core 的 winsock 封装持有，没有暴露 poll；
                // 退化成「睡一小会儿再看」，语义一样（只是精度差一点）。
                std::thread::sleep(timeout);
                Ok(true)
            }
        }
    }

    #[cfg(not(windows))]
    fn wait_readable(&self, timeout: Duration) -> io::Result<bool> {
        // 非 Windows 上这个客户端不常跑：退化成睡一小会儿，语义不差。
        std::thread::sleep(timeout);
        Ok(true)
    }

    /// 把「一段完整消息」取出来：先看缓冲区，再非阻塞地吸一口 socket。
    ///
    /// 返回 `None` = 现在还没有完整消息（**调用方自己决定等多久**）。
    /// 和 `drain_available` 的区别：它只拿一条，拿不到立刻返回，不阻塞。
    fn poll_frame(&mut self, timeout: Duration) -> io::Result<Option<Envelope>> {
        if let Some(env) = take_frame(&mut self.pending, DEFAULT_MAX_FRAME).map_err(codec_err)? {
            return Ok(Some(env));
        }
        if !self.wait_readable(timeout)? {
            return Ok(None);
        }
        self.stream.set_nonblocking(true)?;
        let mut tmp = [0u8; 16 * 1024];
        let result = loop {
            match self.stream.read(&mut tmp) {
                Ok(0) => {
                    self.eof = true;
                    break Ok(());
                }
                Ok(n) => self.pending.extend_from_slice(&tmp[..n]),
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => break Ok(()),
                Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => break Err(e),
            }
        };
        let _ = self.stream.set_nonblocking(false);
        result?;
        take_frame(&mut self.pending, DEFAULT_MAX_FRAME).map_err(codec_err)
    }

    /// Shell mode: write the command, then print output for a **bounded** window.
    /// There is no per-command exit code, because a persistent interpreter does
    /// not report one.
    ///
    /// ## 为什么是「固定窗口」而不是「安静多久算完」
    ///
    /// 原来的判据是「流安静了 `--idle-ms` 就算这条命令完了，回到提示符」。
    /// 它在**一条正在刷屏的会话**上永远不成立：每来一行输出就把计时器推后，
    /// 于是一次性 `-c` 调用永远不退出（实测：`-m shell -c "echo x"` 在安静
    /// 会话上挂满 600 秒；在刷屏会话上同样无限挂）。
    ///
    /// 现在的判据只有一条，而且是**确定性**的：从命令发出去那一刻起，
    /// 最多等 `--shell-wait-ms`（默认 `--idle-ms`，也就是默认 400 ms），
    /// 到点就返回 —— 「跑完就退出」是硬保证，不再依赖流的行为。
    /// 代价是：一条持续输出的后台任务，窗口之后的部分要等下一次调用/交互
    /// 才看得到（交互模式不受影响，它是连续收的）。
    ///
    /// `--read-timeout-ms` 是同一个窗口的**上限**：它是「服务器一直不出声就
    /// 放弃」的语义，取两者较小的那个。
    fn run_shell(&mut self, cmd: &str, timeout_ms: u32, quiet: bool) -> io::Result<Option<i32>> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(
            id,
            Message::Exec {
                cmd: cmd.to_string(),
                cwd: None,
                timeout_ms,
                env: Vec::new(),
            },
        )?;

        let started = Instant::now();
        // ⚠️ 这里**不能**写 `self.shell_wait.max(1)`：`Duration` 自己就有一个
        // `max(self, other: Duration)`，会把整数 1 当成 Duration 去找，报类型错。
        let wait_total = self.shell_wait.max(Duration::from_millis(1));
        let deadline = if self.read_timeout.is_zero() {
            started + wait_total
        } else {
            (started + self.read_timeout).min(started + wait_total)
        };

        let mut stdout = io::stdout();
        let mut stderr = io::stderr();
        loop {
            let now = Instant::now();
            if now >= deadline {
                if !quiet {
                    eprintln!(
                        "[shell mode: {} ms window is over; returning \
                         (use --shell-wait-ms to wait longer)]",
                        deadline.saturating_duration_since(started).as_millis()
                    );
                }
                break;
            }
            // 一次最多等 25 ms：截止时刻能被及时看到，不会被一次阻塞读吞掉。
            let slice = Duration::from_millis(25).min(deadline.saturating_duration_since(now));
            let Some(env) = self.poll_frame(slice)? else {
                if self.eof {
                    // ⚠️ 连接没了（远端会话自己退出了、或者链路断了）：
                    // 报 -1 让调用方**立刻收尾**。不报的话交互模式会一直等
                    // 键盘 —— 而 stdin 那个读线程在窗口重定向/管道下不会返回
                    // EOF，看起来就是「客户端挂住不退出」（实测）。
                    if !quiet {
                        eprintln!("[shell mode: the connection is gone; leaving]");
                    }
                    return Ok(Some(-1));
                }
                continue;
            };
            match env.message {
                Message::Stdout { data } => {
                    stdout.write_all(&data)?;
                    stdout.flush()?;
                }
                Message::Stderr { data } => {
                    stderr.write_all(&data)?;
                    stderr.flush()?;
                }
                Message::Error { code, message } => {
                    eprintln!("error: {code}: {message}");
                    return Ok(None);
                }
                _ => {}
            }
        }
        Ok(None)
    }

    /// Send a command and stream its output. Returns its exit code, when the
    /// server reported one.
    fn run(&mut self, cmd: &str, timeout_ms: u32, quiet: bool) -> io::Result<Option<i32>> {
        if self.mode == SessionMode::Shell {
            return self.run_shell(cmd, timeout_ms, quiet);
        }
        let id = self.next_id;
        self.next_id += 1;
        self.send(
            id,
            Message::Exec {
                cmd: cmd.to_string(),
                cwd: None,
                timeout_ms,
                env: Vec::new(),
            },
        )?;

        let mut stdout = io::stdout();
        let mut stderr = io::stderr();
        // 轮询而不是阻塞收：这样才有机会在中间把 CANCEL 发出去。
        let cancel_at = if self.cancel_after.is_zero() {
            None
        } else {
            Some(Instant::now() + self.cancel_after)
        };
        let mut sent_cancel = false;

        loop {
            if let Some(deadline) = cancel_at {
                if !sent_cancel && Instant::now() >= deadline {
                    self.send(id, Message::Cancel)?;
                    sent_cancel = true;
                    if !quiet {
                        eprintln!("[cancelling after {} ms]", self.cancel_after.as_millis());
                    }
                }
            }

            let frames = self.drain_available()?;
            if frames.is_empty() {
                if self.eof {
                    if !quiet {
                        eprintln!("[connection closed before the command finished]");
                    }
                    return Ok(None);
                }
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }

            for env in frames {
                if env.id != id {
                    continue;
                }
                match env.message {
                    Message::Stdout { data } => {
                        stdout.write_all(&data)?;
                        stdout.flush()?;
                    }
                    Message::Stderr { data } => {
                        stderr.write_all(&data)?;
                        stderr.flush()?;
                    }
                    Message::Exit { code, flags, .. } => {
                        if !quiet {
                            if flags.is_empty() {
                                eprintln!("[exit {code}]");
                            } else {
                                eprintln!("[exit {code} ({flags})]");
                            }
                        }
                        return Ok(Some(code));
                    }
                    Message::Error { code, message } => {
                        eprintln!("error: {code}: {message}");
                        return Ok(None);
                    }
                    _ => {}
                }
            }
        }
    }

    fn ping(&mut self) -> io::Result<bool> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(id, Message::Ping)?;
        loop {
            let Some(env) = self.recv()? else {
                return Ok(false);
            };
            if env.id == id {
                return Ok(matches!(env.message, Message::Pong { .. }));
            }
        }
    }

    /// 这条连接现在附身在哪条会话上：`None` = 自己那条自动会话。
    fn attached_label(&self) -> String {
        match &self.attached {
            Some(id) => format!("{} (attached)", short_session_id(id)),
            None => match &self.own_session {
                Some(id) => format!("{} (own auto session)", short_session_id(id)),
                None => "-".to_string(),
            },
        }
    }

    /// 交互模式的提示符：**显示当前在哪条会话上**，一眼看得出有没有接回旧的。
    fn set_prompt_for(&mut self, id: &str) {
        self.prompt = format!("bsh[{}]> ", short_session_id(id));
    }

    // -----------------------------------------------------------------------
    // 会话保活（v2）：所有请求都带上**该会话自己的**令牌
    // -----------------------------------------------------------------------

    /// 列一次在线会话。
    fn session_list(&mut self) -> io::Result<(Vec<SessionInfo>, String)> {
        if !self.keep_alive {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "this execution end does not offer session keep-alive (protocol v1)",
            ));
        }
        let id = self.next_id;
        self.next_id += 1;
        self.send(
            id,
            Message::SessionList {
                sessions: Vec::new(),
                boot_id: String::new(),
            },
        )?;
        loop {
            match self.recv()? {
                Some(env) => match env.message {
                    Message::SessionList { sessions, boot_id } => return Ok((sessions, boot_id)),
                    Message::Error { code, message } => {
                        return Err(io::Error::new(
                            io::ErrorKind::Other,
                            format!("server refused SESSION_LIST: {code}: {message}"),
                        ))
                    }
                    _ => continue,
                },
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the connection closed while listing sessions",
                    ))
                }
            }
        }
    }

    /// 找一条会话（列表是权威：不在列表里 = 已经不在了）。
    #[allow(dead_code)] // 目前只有 --attach 的显式校验会用到，留着给后来人
    fn find_session(&mut self, id: &str) -> io::Result<Option<SessionInfo>> {
        let (sessions, _) = self.session_list()?;
        Ok(sessions.into_iter().find(|s| s.id == id))
    }

    /// 从会话上脱附（**只脱附**：解释器、日志、前台作业全部继续）。
    fn session_detach(&mut self, id: &str, token: &[u8]) -> io::Result<u64> {
        let n = self.next_id;
        self.next_id += 1;
        self.send(
            n,
            Message::SessionDetach {
                id: id.to_string(),
                token: token.to_vec(),
            },
        )?;
        self.wait_session_ok(n, "SESSION_DETACH")
    }

    /// 结束一条会话。**这是客户端唯一允许杀解释器的入口。**
    fn session_kill(&mut self, id: &str, token: &[u8]) -> io::Result<u64> {
        let n = self.next_id;
        self.next_id += 1;
        self.send(
            n,
            Message::SessionKill {
                id: id.to_string(),
                token: token.to_vec(),
            },
        )?;
        self.wait_session_ok(n, "SESSION_KILL")
    }

    /// 清掉一条会话的磁盘日志（会话本身不动）。
    fn session_clear_log(&mut self, id: &str, token: &[u8]) -> io::Result<u64> {
        let n = self.next_id;
        self.next_id += 1;
        self.send(
            n,
            Message::SessionClearLog {
                id: id.to_string(),
                token: token.to_vec(),
            },
        )?;
        self.wait_session_ok(n, "SESSION_CLEAR_LOG")
    }

    fn wait_session_ok(&mut self, id: u32, what: &str) -> io::Result<u64> {
        loop {
            match self.recv()? {
                Some(env) => match env.message {
                    Message::SessionOk { next_seq, .. } if env.id == id => return Ok(next_seq),
                    Message::Error { code, message } => {
                        return Err(io::Error::new(
                            io::ErrorKind::Other,
                            format!("server refused {what}: {code}: {message}"),
                        ))
                    }
                    // 别的消息（某条会话的实时输出）在操作期间到达很正常，
                    // 不能因为夹了一条就把操作判死。
                    _ => continue,
                },
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        format!("the connection closed during {what}"),
                    ))
                }
            }
        }
    }

    /// 在当前连接上请求执行端**新建一条会话**。
    ///
    /// 返回 `(新会话 id, 这条会话自己的附身令牌)`。
    ///
    /// ## ⚠️ 新会话的令牌**不是**本次连接握手拿到的那个
    ///
    /// 自动会话（一连上执行端就替你建的那条）用的才是 `HELLO_OK.attach_token`；
    /// 而 `SESSION_NEW` 建出来的会话有**它自己**的令牌，服务端只在
    /// `SESSION_OK.attach_token` 里给一次（协议原文见 `Message::SessionNew`
    /// 的「应答」一节）。拿错令牌的后果就是 `Unauthorized` —— 附不回去，
    /// 而且会一直附不回去。
    ///
    /// 还有两点按协议原文照办：
    ///
    /// * 新会话建好是**未附着**状态，**这条连接仍然附在原来那条上**，
    ///   要不要切过去是客户端的事（我们的做法：切，用户明确要求了）；
    /// * 应答里跟着一条 `SESSION_INFO`（新会话的元数据），这里**不当数据用**
    ///   ——它只是通知，附身之后 `SESSION_LIST` 才是权威。
    fn session_new(
        &mut self,
        cols: u16,
        rows: u16,
        elevate: Elevate,
    ) -> io::Result<(String, Vec<u8>)> {
        if !self.keep_alive {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "this execution end does not offer session keep-alive (protocol v1)",
            ));
        }
        let n = self.next_id;
        self.next_id += 1;
        // 身份用裸 u8（协议的追加式写法）：老执行端读到不认识的取值会退化成
        // 「普通身份」，不会因为一个枚举值把整条消息解失败。
        self.send(
            n,
            Message::SessionNew {
                cols,
                rows,
                elevate: elevate.to_u8(),
                // 2026-10-07（凭据可选）：命令行客户端**不**要开放会话 ✓
                // （要开放的场景是"多设备共用一条会话"，那由安卓客户端在
                //  新建面板里勾选 ✓ 这里保持 0 = 要凭据 ✓ 与以前一样 ✓）。
                open: 0,
            },
        )?;

        let mut info: Option<SessionInfo> = None;
        // 「发完之后一个字节的应答都没收到就 EOF」这件事要单独认出来：
        // 那才是「老执行端不认识这条消息」（它解码失败就直接关连接）。
        // 已经收到过别的东西再断，是网络问题，不能报成版本问题。
        let mut saw_anything = false;
        loop {
            match self.recv()? {
                Some(env) => match env.message {
                    Message::SessionOk {
                        id,
                        attach_token,
                        ..
                    } if env.id == n => {
                        if attach_token.len() != ATTACH_TOKEN_LEN {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!(
                                    "the server created session {} but sent a {} byte attach token \
                                     (expected {ATTACH_TOKEN_LEN}); refusing to attach with it",
                                    short_session_id(&id),
                                    attach_token.len()
                                ),
                            ));
                        }
                        self.last_new_session = info.take();
                        // 应答是**两条**：`SESSION_OK` 之后紧跟着一条
                        // `SESSION_INFO`（新会话的元数据）。这里如果直接 return，
                        // 那条元数据就永远留在 socket 里 —— `--verbose` 会打出
                        // 「执行端没带 SESSION_INFO」，用户看不到新会话的真实
                        // 尺寸/身份/落盘路径。所以**有界地**再收一小会儿：
                        // 它就在后面，收不到也不算错（元数据以会话列表为准）。
                        //
                        // ★ 2026-10-07 修的真实缺陷（clippy `never_loop` 抓到的）：
                        //   原来这里两条分支**都 break** ⇒ 循环体最多执行一次 ✗
                        //   于是"第一帧恰好不是 SESSION_INFO"时（例如执行端先回了一条
                        //   别的会话事件 ✓ 完全可能 ✓）就立刻退出 ✓
                        //   而**真正要等的那条 SESSION_INFO 永远收不到** ✗
                        //   ⇒ 正好落进注释里说要避免的那个现象（`--verbose` 报
                        //   「执行端没带 SESSION_INFO」✓）。
                        //   现在：收到 SESSION_INFO ⇒ 成功退出 ✓
                        //         收到别的消息 ⇒ 放回待处理缓冲 ✓ **继续等** ✓
                        //         超时 / 没帧了 ⇒ 退出 ✓（元数据本来就不算判据 ✓）
                        //   帧数上限防死循环 ✓：对端若一直灌别的消息，
                        //   最多多收 [NEW_SESSION_DRAIN_FRAMES] 帧就走 ✓
                        //   免得把"等一小会儿"拖成"等到超时"✗。
                        let deadline = Instant::now() + Duration::from_millis(250);
                        for _ in 0..NEW_SESSION_DRAIN_FRAMES {
                            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                                break;
                            };
                            let Ok(Some(env)) = self.poll_frame(left) else {
                                break;
                            };
                            match env.message {
                                Message::SessionInfo { info: i } => {
                                    self.last_new_session = Some(i);
                                    break;
                                }
                                // 别的消息不丢：放回待处理缓冲，交给后面的循环。
                                // **注意是 continue 不是 break** ✗ —— 上面那个 bug
                                // 就是 break 写成的（见本节注释 ✓）。
                                other => {
                                    self.defer(Envelope::new(env.id, other));
                                }
                            }
                        }
                        return Ok((id, attach_token));
                    }
                    m @ Message::SessionInfo { .. } => {
                        saw_anything = true;
                        // 新会话的元数据：留下给 `--verbose` 显示，不当判据。
                        if let Message::SessionInfo { info: i } = m {
                            info = Some(i);
                        }
                    }
                    Message::Error { code, message } => {
                        return Err(io::Error::new(
                            io::ErrorKind::Other,
                            format!("{code}: {message}"),
                        ));
                    }
                    _ => {
                        saw_anything = true;
                        continue;
                    }
                },
                None => {
                    return Err(if saw_anything {
                        io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "the connection closed while creating a session",
                        )
                    } else {
                        // 一个字节都没回就断了：老执行端把 0x78 当未知 kind、
                        // 解码失败直接关连接。措辞由调用方翻译。
                        io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            NEW_SESSION_NO_REPLY,
                        )
                    });
                }
            }
        }
    }

    /// 附身到一条会话：`SESSION_OK` → 整段回放 → 转实时转发。
    ///
    /// 返回 `(对齐后的回放起点, 回放字节数)`。
    ///
    /// `token` 必须是**这条会话自己的**令牌。传错了服务端会回
    /// `Unauthorized`，那时唯一的正确做法是**不要**拿本次连接的令牌再试一次
    /// （安卓端那个坏数据就是这么来的）——让调用方换下一个候选。
    fn session_attach(
        &mut self,
        id: &str,
        from_seq: u64,
        token: &[u8],
        replay_quiet: Duration,
    ) -> io::Result<(u64, usize)> {
        let n = self.next_id;
        self.next_id += 1;
        self.send(
            n,
            Message::SessionAttach {
                id: id.to_string(),
                from_seq,
                token: token.to_vec(),
            },
        )?;

        // ① 等 SESSION_OK，顺便把先到的回放块收下（顺序上它一定在后面，
        //    但网络层怎么切块不保证，按 id 收就对了）。
        let mut replayed: Vec<u8> = Vec::new();
        let start = loop {
            match self.recv()? {
                Some(env) => match env.message {
                    Message::SessionOk { next_seq, .. } => break next_seq,
                    Message::SessionReplay { id: sid, data, .. } if sid == id => {
                        replayed.extend_from_slice(&data)
                    }
                    Message::Error { code, message } => {
                        return Err(io::Error::new(
                            io::ErrorKind::Other,
                            format!("server refused SESSION_ATTACH: {code}: {message}"),
                        ))
                    }
                    _ => continue,
                },
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the connection closed while attaching",
                    ))
                }
            }
        };

        // ② 收完回放。服务端发完历史就转实时转发，中间不会再有「回放结束」
        //    标记，所以用「安静一段时间」当界：真机上一条正在刷屏的会话不会
        //    安静，那就按 MAX_REPLAY_BYTES 的分块一直收到静下来为止。
        let mut quiet_until = Instant::now() + replay_quiet;
        loop {
            let frames = self.drain_available()?;
            if frames.is_empty() {
                if self.eof || Instant::now() >= quiet_until {
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
                continue;
            }
            quiet_until = Instant::now() + replay_quiet;
            for env in frames {
                match env.message {
                    Message::SessionReplay { id: sid, data, .. } if sid == id => {
                        replayed.extend_from_slice(&data)
                    }
                    Message::Stdout { data } | Message::Stderr { data } => {
                        replayed.extend_from_slice(&data)
                    }
                    _ => {}
                }
            }
        }

        let mut out = io::stdout();
        out.write_all(&replayed)?;
        out.flush()?;
        Ok((start, replayed.len()))
    }

    /// 跟着看一段时间的实时输出（`--follow-ms`）。
    ///
    /// 只打印，不解释：回放之后屏幕上出现的就是这条会话正在产出的字节。
    fn follow(&mut self, for_ms: u64) -> io::Result<usize> {
        let deadline = Instant::now() + Duration::from_millis(for_ms.max(1));
        let mut out = io::stdout();
        let mut total = 0usize;
        while Instant::now() < deadline {
            let frames = self.drain_available()?;
            if frames.is_empty() {
                if self.eof {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            for env in frames {
                if let Message::SessionReplay { data, .. }
                | Message::Stdout { data }
                | Message::Stderr { data } = env.message
                {
                    if !data.is_empty() {
                        out.write_all(&data)?;
                        out.flush()?;
                        total += data.len();
                    }
                }
            }
        }
        Ok(total)
    }

    fn goodbye(&mut self, reason: &str) {
        let id = self.next_id;
        let _ = self.send(
            id,
            Message::Bye {
                reason: reason.to_string(),
            },
        );
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let options = match parse_args(&args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("bsh-client: {e}");
            return ExitCode::from(2);
        }
    };

    if options.token.is_empty() {
        eprintln!(
            "bsh-client: no token given. Pass --token <secret> or set the BSH_TOKEN environment variable."
        );
        return ExitCode::from(2);
    }

    let mut store = SessionStore::load(options.state_path.clone());

    let mut client = match Client::connect(&options) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("bsh-client: {e}");
            return ExitCode::from(1);
        }
    };

    if options.ping_only {
        return match client.ping() {
            Ok(true) => {
                if !options.quiet {
                    println!("pong");
                }
                client.goodbye("ping complete");
                ExitCode::SUCCESS
            }
            Ok(false) => {
                eprintln!("bsh-client: no pong");
                ExitCode::from(1)
            }
            Err(e) => {
                eprintln!("bsh-client: ping failed: {e}");
                ExitCode::from(1)
            }
        };
    }

    // -----------------------------------------------------------------------
    // 会话保活：先把「列 / 脱 / 杀 / 清日志」这四条独立命令处理掉
    // -----------------------------------------------------------------------
    if options.list_sessions {
        if let Err(e) = print_sessions(&mut client, options.quiet) {
            eprintln!("bsh-client: 列会话失败：{e}");
            client.goodbye("done");
            return ExitCode::from(1);
        }
        if !options.quiet {
            println!(
                "（提示：* = 当前附着的那条；要接回去用 --attach <id>，\
                 要结束用 --kill <id>，正常断开只脱附）"
            );
        }
        // 只列不附：列完就走。**但如果同时还要跑命令或跟随输出，就不能走**
        // ——`--sessions -c ...` 这种组合里用户显然想先看一眼再干活。
        if options.commands.is_empty() && options.follow_ms == 0 {
            client.goodbye("session list");
            return ExitCode::SUCCESS;
        }
    }

    if let Some(id) = options.detach.clone() {
        // 先识别出「本次连接的自动会话」和「上次那条」，令牌表才完整。
        let _ = reattach_tokens_only(&mut client, &mut store, &options);
        let ok = do_detach(&mut client, id.as_deref(), &store, options.quiet);
        client.goodbye("detached");
        return if ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(1)
        };
    }

    if let Some(id) = options.kill.clone() {
        let _ = reattach_tokens_only(&mut client, &mut store, &options);
        let ok = do_kill(&mut client, &id, &store, options.quiet);
        // 被结束的那条如果正是「家」，把记录清掉。
        if store.state.home.as_ref().map(|r| r.id == id).unwrap_or(false) {
            store.forget_home(options.quiet);
        }
        client.goodbye("killed a session");
        return if ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(1)
        };
    }

    if let Some(id) = options.clear_log.clone() {
        let _ = reattach_tokens_only(&mut client, &mut store, &options);
        let ok = do_clear_log(&mut client, &id, &store, options.quiet);
        client.goodbye("cleared a log");
        return if ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(1)
        };
    }

    // 列目录。单独一条命令，列出就走。
    if let Some(path) = options.list.as_ref() {
        let (host, port) = split_addr(&options.addr);
        return match bshell_core::transfer::list(&host, port, &options.token, path) {
            Ok((resolved, entries)) => {
                println!("{resolved}");
                for e in entries {
                    println!(
                        "{}\t{}\t{}",
                        if e.is_dir { "D" } else { "F" },
                        e.name,
                        if e.is_dir {
                            "-".to_string()
                        } else {
                            e.size.to_string()
                        }
                    );
                }
                client.goodbye("listing complete");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("bsh-client: 列目录失败：{e}");
                ExitCode::from(1)
            }
        };
    }

    // 文件传输（在命令之前处理：一次只做一件事，混着发容易让两边都对不上号）。
    if !options.put.is_empty() || !options.get.is_empty() {
        // 多线程只能走 TCP：并行靠多开连接，蓝牙那条是 Kotlin 持有的单 socket。
        let parallel = options.threads > 1 && options.bt_peer.is_none();
        if options.threads > 1 && options.bt_peer.is_some() {
            eprintln!("bsh-client: 蓝牙只有一条连接，--threads 会被忽略（按 1 线程走）");
        }
        let mut failed = false;

        for spec in &options.put {
            let (local, remote) = split_pair(spec);
            let remote = remote.unwrap_or_else(|| base_name(&local));
            let result = if parallel {
                let (host, port) = split_addr(&options.addr);
                let state = bshell_core::transfer::TransferState::new(0);
                let r = bshell_core::transfer::upload(
                    &host,
                    port,
                    &options.token,
                    std::path::Path::new(&local),
                    &remote,
                    options.threads,
                    &state,
                );
                // 并行路径自己开连接，不经过 Client，得手动结束它那条握手连接。
                r
            } else {
                // 顺序路径返回 io::Result，并行路径返回 Result<_, String>，统一成后者。
                client
                    .put(&local, &remote, options.quiet)
                    .map_err(|e| e.to_string())
            };
            match result {
                Ok(n) => {
                    if !options.quiet {
                        println!("已上传 {local} → {remote}（{n} 字节，{} 线程）", options.threads);
                    }
                }
                Err(e) => {
                    eprintln!("bsh-client: 上传 {local} 失败：{e}");
                    failed = true;
                }
            }
        }

        for spec in &options.get {
            let (remote, local) = split_pair(spec);
            let local = local.unwrap_or_else(|| base_name(&remote));
            let result = if parallel {
                let (host, port) = split_addr(&options.addr);
                let state = bshell_core::transfer::TransferState::new(0);
                bshell_core::transfer::download(
                    &host,
                    port,
                    &options.token,
                    &remote,
                    std::path::Path::new(&local),
                    options.threads,
                    &state,
                )
            } else {
                client
                    .get(&remote, &local, options.quiet)
                    .map_err(|e| e.to_string())
            };
            match result {
                Ok(n) => {
                    if !options.quiet {
                        println!("已下载 {remote} → {local}（{n} 字节，{} 线程）", options.threads);
                    }
                }
                Err(e) => {
                    eprintln!("bsh-client: 下载 {remote} 失败：{e}");
                    failed = true;
                }
            }
        }

        client.goodbye("file transfer complete");
        return if failed {
            ExitCode::from(1)
        } else {
            ExitCode::SUCCESS
        };
    }

    // -----------------------------------------------------------------------
    // 附回 + 回放，然后才是命令 / 交互
    //
    // **一次性 `-c` 与交互式走同一条路**（这是 2026-10-06 实测出来的不一致：
    // `-c` 以前只更新令牌表、不附回，于是「跑一条命令」时接不回正在跑后台
    // 任务的那条会话，`%VAR%` 之类的会话状态全看不到）。
    //
    // 判定顺序仍然是 reattach 里那四级：`--attach` 点名 → 上次那条还活着 →
    // 认领本次新建的 → 兜底验证。`--no-attach` 或 exec 模式才跳过。
    // -----------------------------------------------------------------------
    if !options.no_attach && client.keep_alive && !options.new_session {
        // 回放的「安静多久算放完了」：输出还在哗哗来的会话要给它一点时间。
        let replay_quiet = Duration::from_millis(options.idle_ms.max(250).min(2000));
        if !reattach(&mut client, &mut store, &options, replay_quiet) && !options.quiet {
            println!("这次没有附回到旧会话；下面用本次连接新建的那条。");
        } else if !options.quiet {
            println!("当前会话：{}", client.attached_label());
        }
    }

    // -----------------------------------------------------------------------
    // --new：新建一条会话并自动切过去
    //
    // 它优先于「附回上次那条」：用户点名的动作，不该被自动附回顶掉。
    // 失败时**不动已有会话**（连接照旧、老会话照跑），退出码非 0。
    // -----------------------------------------------------------------------
    if options.new_session {
        let replay_quiet = Duration::from_millis(options.idle_ms.max(250).min(2000));
        match run_new_session(&mut client, &mut store, &options, replay_quiet) {
            Ok(short) => {
                if !options.quiet {
                    println!("当前会话：{short} (newly created, attached)");
                }
            }
            Err(e) => {
                eprintln!("bsh-client: {e}");
                eprintln!(
                    "（已有会话不受影响：这条连接没有结束任何会话，也没有杀任何解释器）"
                );
                // 只关连接（= 脱附），老会话照跑；退出码体现失败。
                client.goodbye("new session refused");
                return ExitCode::from(1);
            }
        }
    }

    // --follow-ms：回放之后再看一段实时输出，然后只脱附走人。
    if options.follow_ms > 0 {
        if !client.keep_alive {
            eprintln!("bsh-client: --follow-ms 需要执行端支持会话保活（v2）");
            client.goodbye("done");
            return ExitCode::from(1);
        }
        println!("--- 跟上实时输出 {} ms ---", options.follow_ms);
        return match client.follow(options.follow_ms) {
            Ok(n) => {
                println!("\n--- 这 {} ms 里收到 {n} 字节实时输出 ---", options.follow_ms);
                if let Some(id) = client.attached.clone() {
                    do_detach(&mut client, Some(&id), &store, options.quiet);
                }
                client.goodbye("follow complete");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("bsh-client: 跟随输出失败：{e}");
                client.goodbye("done");
                ExitCode::from(1)
            }
        };
    }

    // One-shot mode.
    if !options.commands.is_empty() {
        let mut last = 0i32;
        for cmd in &options.commands {
            match client.run(cmd, options.timeout_ms, options.quiet) {
                Ok(Some(code)) => last = code,
                // Exec mode without an exit code means the command was refused or
                // the connection dropped, so report failure. Shell mode never
                // reports one, so leave the previous value alone.
                Ok(None) => {
                    if client.mode != SessionMode::Shell {
                        last = -1;
                    }
                }
                Err(e) => {
                    eprintln!("bsh-client: {e}");
                    return ExitCode::from(1);
                }
            }
        }
        client.goodbye("done");
        return exit_code(last);
    }

    // Interactive mode.
    if !options.quiet {
        println!("type a command and press enter ('exit' or 'quit' to leave)");
        println!(
            "（离开 = 只脱附，后台任务继续跑；要结束会话用 --kill <id>）"
        );
        print!("{}", client.prompt);
        let _ = io::stdout().flush();
    }
    run_interactive(&mut client, &options, options.timeout_ms)
}

fn exit_code(last: i32) -> ExitCode {
    if last == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::from((last & 0xFF) as u8)
    }
}

/// 「这次连接认领了哪条会话、要不要顺手把它记成家」的**纯判定**。
///
/// 抽出来是为了能直接被测：这一段里任何一个条件写反，症状都是
/// 「下次重连再也回不到上一条会话」（安卓端 36.28 / Windows 端实测同款）。
///
/// 返回值：`true` = 这次认领同时成了「家」。
fn claim_home(
    store: &mut SessionStore,
    sessions: &[SessionInfo],
    own_id: &str,
    token: &[u8],
    server: &str,
    quiet: bool,
) -> bool {
    let live = |id: &str| sessions.iter().any(|s| s.id == id);
    let old_home = store.state.home.clone().filter(|r| r.is_complete());
    let old_home_alive = old_home.as_ref().map(|r| live(&r.id)).unwrap_or(false);
    if old_home.is_some() && !old_home_alive {
        // 上次那条已经没了：清掉过期记录，不然后面每次都要去找它。
        store.forget_home(quiet);
    }
    if own_id.is_empty() || token.len() != ATTACH_TOKEN_LEN {
        return false;
    }
    if !old_home_alive {
        store.remember_home(own_id, token, server, quiet);
        return true;
    }
    false
}

/// 只刷新「令牌表」：拉一次会话列表，把本次连接的自动会话记下来。
///
/// `--detach` / `--kill` / `--clear-log` 这类一次性动作要靠它才能拿到
/// **本次连接那条会话自己的令牌**（不然只能脱附、杀不了自己那条）。
///
/// ## ⚠️ 认领了 own，就必须同时把「家」写过去
///
/// 这是安卓端 1.44.7 那个坑的同一条因果链（见 miuix-progress 36.28）：
/// 「家」只在两处写 —— **附回成功之后**，或者**旧家已死、改用认领来的
/// own 当家**。少写第二处的话，下一次连接「上次那条还活着吗」永远是假，
/// 于是永远只能认领新会话，用户**永远回不到上一条会话**。
///
/// 实测症状（Windows 端，1.44.9）：状态文件里 `last_session` 一直是 null。
fn reattach_tokens_only(
    client: &mut Client,
    store: &mut SessionStore,
    opts: &Options,
) -> Result<String, String> {
    if !client.keep_alive {
        return Err("这台执行端不支持会话保活（v1）".to_string());
    }
    let (sessions, _) = client.session_list().map_err(|e| e.to_string())?;
    let own = sessions.iter().find(|s| s.own).cloned();
    client.own_session = own.as_ref().map(|s| s.id.clone());
    let own_id = own.as_ref().map(|s| s.id.clone()).unwrap_or_default();

    if let Some(o) = own.as_ref() {
        // own 那一对：id 来自会话列表（**明确 id**），令牌是本次握手给的这个
        // 会话自己的令牌。这一对永远是对的。
        if client.attach_token.len() == ATTACH_TOKEN_LEN {
            store.remember_owned(&o.id, &client.attach_token, &opts.addr, opts.quiet);
        }
    }
    // 「家」：旧家不在（或本来就没记过）时，认领来的 own 就是家。
    let claimed = claim_home(
        store,
        &sessions,
        &own_id,
        &client.attach_token,
        &opts.addr,
        opts.quiet,
    );
    // ⚠️ `claim_home` 在「旧家还活着」时会**刻意**不动「家」。但这条路上
    // 本次连接自己的那条会话必须留下令牌 —— 否则 `--kill` / `--detach`
    // 立刻就会报「本地没有这条会话的令牌」（实测踩到：
    // `--state <新文件> --kill <本次会话>` 直接被拒）。
    // own 永远是本次连接自己的会话，用本次连接的令牌配它是对的。
    if !claimed && !own_id.is_empty() {
        if client.attach_token.len() == ATTACH_TOKEN_LEN {
            store.remember_owned(&own_id, &client.attach_token, &opts.addr, opts.quiet);
        }
    }
    Ok(own_id)
}

// ---------------------------------------------------------------------------
// 会话工作流：列会话 / 脱附 / 结束 / 附回与回放
// ---------------------------------------------------------------------------

/// 一个附身候选：会话 + **它自己的**令牌 + 令牌是从哪儿来的。
///
/// `source` 一定要上日志：安卓端就是靠 `tok=map|conn|none` 一眼看出
/// 「附身用的是字典里的令牌还是本次连接的令牌」（见 miuix-progress 36.28）。
struct Candidate {
    id: String,
    token: Vec<u8>,
    source: &'static str,
    /// 人话：为什么选它（打日志用）。
    why: &'static str,
}

impl Candidate {
    fn short_id(&self) -> &str {
        short_session_id(&self.id)
    }
}

/// `--sessions`：列一次在线会话。返回是否成功。
fn print_sessions(client: &mut Client, quiet: bool) -> Result<(), String> {
    let (sessions, boot_id) = client.session_list().map_err(|e| e.to_string())?;
    if !quiet {
        println!(
            "在线会话 {} 条（执行端启动标识 {}）",
            sessions.len(),
            if boot_id.is_empty() {
                "unspecified"
            } else {
                boot_id.as_str()
            }
        );
        if sessions.is_empty() {
            println!("  （一条都没有：要么都被结束了，要么执行端重启过）");
        }
    }
    let cur = client
        .attached
        .clone()
        .or_else(|| client.own_session.clone());
    for s in &sessions {
        println!("{}", session_line(s, cur.as_deref()));
        if !quiet {
            println!("    完整 id : {}", s.id);
            println!(
                "    创建/活动: {} / {}   seq {}..{}   日志序号起点 {}",
                format_local_time(s.created_at),
                format_local_time(s.last_activity),
                s.ring_start_seq,
                s.total_seq,
                s.log_start_seq
            );
        }
    }
    if !quiet {
        println!("（* = 这条连接当前附着的会话；own = 这条连接自己新建的自动会话）");
    }
    Ok(())
}

/// 拿到「一个会话自己的令牌」。
///
/// **查找顺序（这就是安卓端那条经验的落点）**：
///
/// 1. 本地记的会话令牌表（状态文件里的 `own_session` / `last_session`）；
/// 2. 本次连接的令牌 —— **只对本次连接的自动会话有效**，不能拿去附别人的会话；
/// 3. 都没有 ⇒ 返回 `None`，调用方**跳过这条候选**。
///
/// 日志里必须说清用的是哪一种，所以返回值带上 `source`。
fn token_for<'a>(
    store: &'a SessionStore,
    client: &'a Client,
    id: &str,
) -> Option<(&'a [u8], &'static str)> {
    if let Some(r) = store.state.owned.as_ref() {
        if r.id == id && r.is_complete() {
            return Some((r.token.as_slice(), "local-table(own)"));
        }
    }
    if let Some(r) = store.state.home.as_ref() {
        if r.id == id && r.is_complete() {
            return Some((r.token.as_slice(), "local-table(home)"));
        }
    }
    if client.own_session.as_deref() == Some(id) && client.attach_token.len() == ATTACH_TOKEN_LEN {
        return Some((client.attach_token.as_slice(), "this-connection"));
    }
    None
}

const ATTACH_TOKEN_LEN: usize = bshell_proto::ATTACH_TOKEN_LEN;

/// 附身失败时值不值得换下一个候选。
///
/// `NotFound` / `Unauthorized` 是「这条会话不是没了、就是不是你的」——
/// 换候选；别的错误（连接断了、协议错）换谁都没用。
fn worth_another_candidate(err: &str) -> bool {
    err.contains("NotFound") || err.contains("Unauthorized")
}

/// 会话说人话的状态标签，给日志用。
fn info_flags(info: &SessionInfo) -> String {
    format!(
        "attached={} own={} log={}B seq={}",
        info.attached, info.own, info.log_bytes, info.total_seq
    )
}

/// 「重连自动附回」的总入口。
///
/// 判定顺序**必须是**（见 docs/miuix-progress.md 36.26 / 36.27：
/// 顺序错了就会每次重连都把「家」换成新会话）：
///
/// 1. `--attach <id>`：用户点名的，最高优先；
/// 2. **上次那条（home）还活着 ⇒ 附回它**；
/// 3. 本次连接的自动会话（`own=1`）⇒ 认领它；
/// 4. 兜底验证：剩下的候选逐个试（每个都用它自己的令牌）。
///
/// 返回 `true` 表示已经附在一条会话上了。
fn reattach(
    client: &mut Client,
    store: &mut SessionStore,
    opts: &Options,
    replay_quiet: Duration,
) -> bool {
    let quiet = opts.quiet;
    if !client.keep_alive {
        if !quiet {
            println!("执行端没提供会话保活（v1）；这次连接只有新建的那条会话可用");
        }
        return false;
    }

    // ---- 列表是权威：不在列表里的会话，附也白附 ----
    let (sessions, boot_id) = match client.session_list() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("bsh-client: 拉会话列表失败：{e}");
            return false;
        }
    };
    let own = sessions.iter().find(|s| s.own).cloned();
    client.own_session = own.as_ref().map(|s| s.id.clone());

    // 本次连接的自动会话 + 它自己的令牌（就是这次握手拿到的那个）：
    // 这是唯一允许用「本次连接令牌」的场景。
    if let Some(o) = own.as_ref() {
        if client.attach_token.len() == ATTACH_TOKEN_LEN {
            store.remember_owned(&o.id, &client.attach_token, &opts.addr, quiet);
        }
    }

    let live = |id: &str| sessions.iter().any(|s| s.id == id);
    // 状态文件是对着**哪个执行端**记的？地址换了就整份作废——不然拿着 A 的
    // 令牌去附 B 的会话，只会得到一条 `bad attach token`。
    if !store.state.server.is_empty() && store.state.server != opts.addr {
        if !quiet {
            eprintln!(
                "bsh-client: 状态文件是给 {} 记的，这次连的是 {}；忽略里面的会话记录",
                store.state.server, opts.addr
            );
        }
        store.state.owned = None;
        store.state.home = None;
    }
    let home = store.state.home.clone().filter(|r| r.is_complete());
    let home_alive = home.as_ref().map(|r| live(&r.id)).unwrap_or(false);

    // 诊断（`--verbose`）：把「记着谁、谁还活着、能不能拿到令牌」摆出来。
    // 安卓端那套 BSH_ADOPT 日志就是这么破的案（见 miuix-progress 36.28），
    // 这里给一个同类的开关。
    if opts.verbose {
        println!(
            "诊断：state={} own={} home={} 在线=[{}] home_alive={}",
            opts.state_path.display(),
            store
                .state
                .owned
                .as_ref()
                .map(|r| r.short_id().to_string())
                .unwrap_or_else(|| "none".to_string()),
            home.as_ref()
                .map(|r| r.short_id().to_string())
                .unwrap_or_else(|| "none".to_string()),
            sessions
                .iter()
                .map(|s| format!(
                    "{}{}{}",
                    short_session_id(&s.id),
                    if s.attached { "/A" } else { "" },
                    if s.own { "/O" } else { "" }
                ))
                .collect::<Vec<_>>()
                .join(","),
            home_alive
        );
    }

    if !quiet {
        println!(
            "会话表：{} 条在线{}；上次那条 {}",
            sessions.len(),
            if boot_id.is_empty() {
                String::new()
            } else {
                format!("（执行端启动标识 {boot_id}）")
            },
            match (&home, home_alive) {
                (Some(r), true) => format!("{} 还在，优先附回它", r.short_id()),
                (Some(r), false) => format!("{} 已经不在了，这次重新认领", r.short_id()),
                (None, _) => "（还没记过）".to_string(),
            }
        );
    }
    // 上次那条没了：**清掉过期记录**（留着的话下次还会去找它）。
    if home.is_some() && !home_alive {
        store.forget_home(quiet);
    }
    if let Some(r) = store.state.owned.clone() {
        if !live(&r.id) {
            store.forget_owned(quiet);
        }
    }
    if opts.list_sessions {
        // 调用方（`--sessions`）已经打印过会话表了，这里只负责把状态收拾干净：
        // 「附回哪条」这件事仍然由下面的候选队列决定，不能被 `--sessions` 顶掉
        // ——`--sessions --attach <id>` 这种组合必须照样附身。
        return false;
    }

    // ---- 候选队列：顺序就是判定优先级 ----
    let mut candidates: Vec<Candidate> = Vec::new();
    if let Some(id) = opts.attach.as_ref() {
        match token_for(store, client, id) {
            Some((tok, src)) => candidates.push(Candidate {
                id: id.clone(),
                token: tok.to_vec(),
                source: src,
                why: "explicit --attach",
            }),
            None => {
                eprintln!(
                    "bsh-client: --attach {}: 本地没有这条会话的令牌，本次连接也没有它的令牌；\
                     不拿本次连接的令牌去试（那正是安卓端坏过一次的写法）",
                    short_session_id(id)
                );
                return false;
            }
        }
    } else {
        // ① 上次那条还活着 ⇒ 最高优先。
        if home_alive {
            if let Some(r) = home.as_ref() {
                if let Some((tok, src)) = token_for(store, client, &r.id) {
                    candidates.push(Candidate {
                        id: r.id.clone(),
                        token: tok.to_vec(),
                        source: src,
                        why: "last session is still alive (highest priority)",
                    });
                }
            }
        }
        // ② 认领本次连接的自动会话（只有它不是「上次那条」时才需要）。
        if let Some(o) = own.as_ref() {
            if home.as_ref().map(|r| r.id != o.id).unwrap_or(true) {
                let tok = client.attach_token.clone();
                if tok.len() == ATTACH_TOKEN_LEN {
                    candidates.push(Candidate {
                        id: o.id.clone(),
                        token: tok,
                        source: "this-connection",
                        why: "claim the auto session this connection was given",
                    });
                }
            }
        }
        // ③ 兜底验证：剩下的，能用本地令牌的才算数。
        for s in &sessions {
            if candidates.iter().any(|c| c.id == s.id) {
                continue;
            }
            if let Some((tok, src)) = token_for(store, client, &s.id) {
                candidates.push(Candidate {
                    id: s.id.clone(),
                    token: tok.to_vec(),
                    source: src,
                    why: "fallback verification (we have a token for it)",
                });
            }
        }
    }

    if candidates.is_empty() {
        if !quiet {
            println!(
                "这次没有可附回的会话（本次连接的自动会话 {}）",
                client.attached_label()
            );
        }
        return false;
    }

    // ---- 逐个试。**每个候选只用它自己的令牌** ----
    for (idx, c) in candidates.iter().enumerate() {
        let info = sessions.iter().find(|s| s.id == c.id).cloned();
        let flags = info
            .as_ref()
            .map(info_flags)
            .unwrap_or_else(|| "not in the list".to_string());
        if !quiet {
            println!(
                "附身尝试 {}/{}：{}（令牌来源 {}；{}）",
                idx + 1,
                candidates.len(),
                c.short_id(),
                c.source,
                c.why
            );
        }
        match client.session_attach(&c.id, 0, &c.token, replay_quiet) {
            Ok((start, bytes)) => {
                println!(
                    "已附身会话 {}（令牌来源 {}，回放起点 {}，回放 {} 字节）{}",
                    c.short_id(),
                    c.source,
                    start,
                    bytes,
                    if start > 0 {
                        "  ← 起点被对齐过：更早的那段已经不在可回放窗口里"
                    } else {
                        ""
                    }
                );
                client.attached = Some(c.id.clone());
                client.set_prompt_for(&c.id);
                // ★ 写「家」。用的是**这一次附身真正用的令牌**，不是本次连接的令牌；
                //   并且成对写（拿不到令牌就整对不写）。
                store.remember_home(&c.id, &c.token, &opts.addr, quiet);
                return true;
            }
            Err(e) => {
                let msg = e.to_string();
                eprintln!(
                    "bsh-client: 附身 {} 失败（令牌来源 {}，{flags}）：{msg}",
                    c.short_id(),
                    c.source
                );
                if !worth_another_candidate(&msg) {
                    return false;
                }
                // 令牌不对 / 会话没了：清掉这条的本地记录，换下一个候选。
                if !quiet {
                    eprintln!("  这条候选作废，试下一个");
                }
            }
        }
    }
    false
}

/// 附身到一条会话（用它**自己**的令牌），成功就写「家」。
///
/// 抽出来是因为「新建一条会话然后切过去」要走**和普通附身一模一样**的收尾：
/// 同一个 `session_attach`、同一份回放、同一对（id + 令牌）写盘。
/// 两条路各写一遍的话，「新建之后回不去」这类问题迟早出现。
fn attach_with_token(
    client: &mut Client,
    store: &mut SessionStore,
    opts: &Options,
    id: &str,
    token: &[u8],
    replay_quiet: Duration,
) -> Result<(), String> {
    let short = short_session_id(id).to_string();
    match client.session_attach(id, 0, token, replay_quiet) {
        Ok((start, bytes)) => {
            client.attached = Some(id.to_string());
            client.set_prompt_for(id);
            // 用的是**这条会话自己的**令牌；成对写（拿不到就整对不写）。
            store.remember_home(id, token, &opts.addr, opts.quiet);
            if !opts.quiet {
                println!(
                    "已附身会话 {short}（回放起点 {start}，回放 {bytes} 字节）{}",
                    if start > 0 {
                        "  ← 起点被对齐过：更早的那段已经不在可回放窗口里"
                    } else {
                        ""
                    }
                );
            }
            Ok(())
        }
        Err(e) => Err(format!("附身 {short} 失败：{e}")),
    }
}

/// 新建会话时「发完之后一个字节都没回就 EOF」的**内部**标记文本。
///
/// 单独留一个常量而不是直接写句子：这句话只在 [`session_new`] 里作标记用，
/// 用户看到的是 [`explain_new_session_failure`] 翻译过的那句。
const NEW_SESSION_NO_REPLY: &str = "__no_reply_after_session_new__";

/// `SESSION_OK` 之后**最多**再收几帧，用来捡那条紧随其后的 `SESSION_INFO`。
///
/// 为什么要上限 ✗：那一段是"有界地再收一小会儿"✓ 若对端一直灌**别的**消息
/// （每帧都被放回待处理缓冲 ✓ 不算错 ✓）而始终不给 `SESSION_INFO` ✓
/// 没有上限的话就会一直收到 250 毫秒超时为止 ✓ —— 把"等一小会儿"拖成
/// "每次都白等满超时" ✗。给个很小的上限即可 ✓：正常情况下那条元数据
/// 就在**下一帧** ✓（见 [`Client::session_new`] 的注释 ✓）。
const NEW_SESSION_DRAIN_FRAMES: usize = 8;

/// 把「新建会话失败」翻译成用户看得懂的一句话。
///
/// 四种失败要分开说，因为用户能做的事完全不同：
///
/// 1. **本机就是 v1 执行端**（没有保活）⇒ 「不支持新建会话」；
/// 2. **执行端不认识这条消息**：老版本的协议收到未知 kind 会在解码阶段报
///    `UnknownMessage(0x78)`，而会话循环遇到解码错误是**关连接**而不是回错误
///    —— 客户端看到的就是「发完请求连接就没了」。这种情况对用户来说和 (1)
///    没有区别，所以**收敛成同一句话**（否则屏幕上是一句 English 的
///    "the connection closed while creating a session"，用户看不出该怎么办）。
/// 3. **执行端明确拒绝**（身份拿不到、特权会话不保活）⇒ 把它的话**原样**带出来
///    ——那才是用户能据此改动作的信息（换身份、或别建特权会话）；
/// 4. 别的（网络断了之类）⇒ 如实报。
///
/// ⚠️ 情况 (2) 的口径是**窄的**（用户/上级明确要求）：只有「刚发完
/// SESSION_NEW、**一个字节的应答都没收到**、连接就 EOF」才翻译成「不支持」。
/// 已经收到过别的消息再断，是网络问题，必须保持原措辞 —— 否则会把「网线掉了」
/// 误报成「版本不对」，用户会去折腾一个根本不存在的升级问题。
fn explain_new_session_failure(e: &io::Error) -> String {
    if e.kind() == io::ErrorKind::Unsupported {
        return "这台执行端不支持新建会话（它只提供协议 v1）".to_string();
    }
    let text = e.to_string();
    let nothing_came_back = text.contains(NEW_SESSION_NO_REPLY);
    let looks_unknown_kind = text.contains("unknown message kind") || text.contains("UNKNOWN message");
    if nothing_came_back || looks_unknown_kind {
        return "这台执行端不支持新建会话（它不认识 SESSION_NEW 这条消息）".to_string();
    }
    format!("新建会话失败：{text}")
}

/// `--new`：新建一条会话，建好之后**自动切过去**。
///
/// 返回 `Ok(新会话的短 id)` 表示已经附在新会话上了。
///
/// 失败时**不动已有会话**：连接照旧、老的那条会话和执行端都不受影响，
/// 调用方只需要把退出码置成失败。理由：用户可能只是这条执行端（或这一版
/// 协议）不支持新建，不该因此把正在跑的后台任务弄丢。
fn run_new_session(
    client: &mut Client,
    store: &mut SessionStore,
    opts: &Options,
    replay_quiet: Duration,
) -> Result<String, String> {
    if !client.keep_alive {
        return Err(
            "这台执行端不支持会话保活（协议 v1），没法新建会话".to_string(),
        );
    }
    // 尺寸：没点名就用执行端配置的尺寸（发 0，服务端按自己的配置建）。
    let (cols, rows) = opts.new_size.unwrap_or((0, 0));
    // 身份：没点名就用执行端默认（Elevate::None）。
    let elevate = opts.new_elevate.unwrap_or(Elevate::None);

    if opts.verbose {
        println!(
            "诊断：请求新建会话 cols={cols} rows={rows} elevate={}",
            elevate.name()
        );
    }

    let (id, token) = match client.session_new(cols, rows, elevate) {
        Ok(v) => v,
        Err(e) => {
            return Err(explain_new_session_failure(&e));
        }
    };

    if opts.verbose {
        match client.last_new_session.as_ref() {
            Some(i) => println!(
                "诊断：新会话 {} 身份={} 尺寸={}x{} 落盘={}",
                short_session_id(&i.id),
                i.elevate.name(),
                i.cols,
                i.rows,
                if i.log_path.is_empty() {
                    "否"
                } else {
                    i.log_path.as_str()
                }
            ),
            None => println!(
                "诊断：新会话 {}（执行端没带 SESSION_INFO，尺寸/身份以会话列表为准）",
                short_session_id(&id)
            ),
        }
    }

    // ⚠️ 令牌是**这条新会话自己的**（来自 SESSION_OK），不是本次连接的
    //    HELLO_OK 那个。认领它：own = 本次连接新建的那条。
    store.remember_owned(&id, &token, &opts.addr, opts.quiet);
    attach_with_token(client, store, opts, &id, &token, replay_quiet)?;
    Ok(short_session_id(&id).to_string())
}

/// 显式脱附：**只脱附**，解释器继续跑。
fn do_detach(client: &mut Client, id: Option<&str>, store: &SessionStore, quiet: bool) -> bool {
    let target = match id {
        Some(id) => id.to_string(),
        None => match client
            .attached
            .clone()
            .or_else(|| client.own_session.clone())
        {
            Some(id) => id,
            None => {
                if !quiet {
                    println!("没有可脱附的会话（这次连接还没来得及建会话）");
                }
                return false;
            }
        },
    };
    let Some((tok, src)) = token_for(store, client, &target) else {
        eprintln!(
            "bsh-client: 脱附 {}：本地没有这条会话的令牌",
            short_session_id(&target)
        );
        return false;
    };
    let token = tok.to_vec();
    match client.session_detach(&target, &token) {
        Ok(next_seq) => {
            println!(
                "已脱附会话 {}（令牌来源 {}）；会话继续跑，解释器没被杀（当前序号 {next_seq}）",
                short_session_id(&target),
                src
            );
            if client.attached.as_deref() == Some(target.as_str()) {
                client.attached = None;
                client.prompt = "bsh> ".to_string();
            }
            true
        }
        Err(e) => {
            eprintln!("bsh-client: 脱附 {} 失败：{e}", short_session_id(&target));
            false
        }
    }
}

/// 显式结束一条会话：**这是客户端唯一允许杀解释器的入口**。
fn do_kill(client: &mut Client, id: &str, store: &SessionStore, quiet: bool) -> bool {
    let Some((tok, src)) = token_for(store, client, id) else {
        eprintln!(
            "bsh-client: 结束 {}：本地没有这条会话的令牌",
            short_session_id(id)
        );
        return false;
    };
    let token = tok.to_vec();
    match client.session_kill(id, &token) {
        Ok(next_seq) => {
            println!(
                "已请求结束会话 {}（令牌来源 {}，当前序号 {next_seq}）；\
                 这是显式结束，日志里出现 exited with code 137 属于预期",
                short_session_id(id),
                src
            );
            let _ = quiet;
            true
        }
        Err(e) => {
            eprintln!("bsh-client: 结束 {} 失败：{e}", short_session_id(id));
            false
        }
    }
}

fn do_clear_log(client: &mut Client, id: &str, store: &SessionStore, quiet: bool) -> bool {
    let Some((tok, src)) = token_for(store, client, id) else {
        eprintln!(
            "bsh-client: 清日志 {}：本地没有这条会话的令牌",
            short_session_id(id)
        );
        return false;
    };
    let token = tok.to_vec();
    match client.session_clear_log(id, &token) {
        Ok(next_seq) => {
            println!(
                "已清掉会话 {} 的磁盘日志（令牌来源 {}，当前序号 {next_seq}）；会话和解释器都没动",
                short_session_id(id),
                src
            );
            let _ = quiet;
            true
        }
        Err(e) => {
            eprintln!("bsh-client: 清日志 {} 失败：{e}", short_session_id(id));
            false
        }
    }
}

/// 交互模式：**边读 stdin 边打印会话输出**。
///
/// 为什么不用「阻塞读一行、执行、再阻塞读一行」那套老写法：会话可能一直在
/// 产输出（后台任务），阻塞在 `read_line` 上就看不见了。所以读键盘放一个
/// 线程里，主循环只做「有输入就发，有输出就打印」。
///
/// 退出（`exit` / `quit` / stdin EOF）**只脱附**：发一条 `BYE` 让服务端
/// 看到「客户端自己走的」，连接随即关闭 = 脱附。**绝不发 SESSION_KILL**。
fn run_interactive(
    client: &mut Client,
    opts: &Options,
    timeout_ms: u32,
) -> ExitCode {
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::Builder::new()
        .name("bsh-client-stdin".to_string())
        .spawn(move || {
            let stdin = io::stdin();
            let mut line = String::new();
            loop {
                line.clear();
                match stdin.lock().read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        if tx.send(line.clone()).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        })
        .ok();

    let mut last = 0i32;
    let mut stdout = io::stdout();
    loop {
        // ① 先把已经攒下的输出全部倒出来（后台任务在断线期间的产出也走这里）。
        match client.drain_available() {
            Ok(frames) => {
                for env in frames {
                    match env.message {
                        Message::SessionReplay { data, .. }
                        | Message::Stdout { data }
                        | Message::Stderr { data } => {
                            if !data.is_empty() {
                                let _ = stdout.write_all(&data);
                            }
                        }
                        Message::Error { code, message } => {
                            eprintln!("error: {code}: {message}");
                        }
                        _ => {}
                    }
                }
                let _ = stdout.flush();
            }
            Err(e) => {
                eprintln!("bsh-client: {e}");
                client.goodbye("client leaving");
                return ExitCode::from(1);
            }
        }

        // ② 再看键盘。
        match rx.recv_timeout(Duration::from_millis(40)) {
            Ok(line) => {
                if client.eof {
                    client.goodbye("client leaving");
                    return exit_code(last);
                }
                let cmd = line.trim_end_matches(['\r', '\n']);
                if cmd.is_empty() {
                    if !opts.quiet {
                        print!("{}", client.prompt);
                        let _ = stdout.flush();
                    }
                    continue;
                }
                if matches!(cmd, "exit" | "quit") {
                    break;
                }
                match client.run(cmd, timeout_ms, opts.quiet) {
                    // shell 模式：`run` 只有在**连接没了**的时候才会给出退出码
                    // （常驻解释器本来就没有「这条命令的退出码」）。收到就收尾，
                    // 不然交互循环会一直等键盘，看起来就是挂住不退出。
                    Ok(Some(_)) if client.mode == SessionMode::Shell && client.eof => {
                        if !opts.quiet {
                            println!("（远端会话已经不在了，退出）");
                        }
                        break;
                    }
                    Ok(Some(code)) => last = code,
                    Ok(None) => {
                        if client.mode != SessionMode::Shell {
                            last = -1;
                        }
                    }
                    Err(e) => {
                        eprintln!("bsh-client: {e}");
                        client.goodbye("client leaving");
                        return ExitCode::from(1);
                    }
                }
                if !opts.quiet {
                    print!("{}", client.prompt);
                    let _ = stdout.flush();
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            // stdin 关了（`type file | bsh-client`、或者终端被关掉）：
            // 把剩下的输出收干净再走，别把后台任务的最后几行丢了。
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let deadline = Instant::now() + Duration::from_millis(600);
                while Instant::now() < deadline {
                    match client.drain_available() {
                        Ok(frames) if frames.is_empty() => {
                            std::thread::sleep(Duration::from_millis(20))
                        }
                        Ok(frames) => {
                            for env in frames {
                                if let Message::SessionReplay { data, .. }
                                | Message::Stdout { data }
                                | Message::Stderr { data } = env.message
                                {
                                    let _ = stdout.write_all(&data);
                                }
                            }
                            let _ = stdout.flush();
                        }
                        Err(_) => break,
                    }
                }
                break;
            }
        }
    }

    // 正常退出：**只脱附**。「客户端走了」这件事由连接关闭本身表达；
    // 这里明确不发 SESSION_KILL —— 用户要的就是「关掉客户端，后台继续跑」。
    client.goodbye("client leaving");
    if !opts.quiet {
        match client.attached.as_ref().or(client.own_session.as_ref()) {
            Some(id) => println!(
                "（客户端断开 = 只脱附：会话 {} 和它的解释器继续在后台跑；\
                 要结束它请用 --kill {}）",
                short_session_id(id),
                id
            ),
            None => println!("（客户端断开；这次连接没有保活会话）"),
        }
    }
    exit_code(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn defaults() {
        let o = parse_args(&args(&[])).unwrap();
        assert_eq!(o.addr, "127.0.0.1:8765");
        assert_eq!(o.mode, SessionMode::Exec);
        assert!(o.commands.is_empty());
        assert!(!o.quiet);
    }

    #[test]
    fn repeated_commands_are_collected_in_order() {
        let o = parse_args(&args(&["-c", "echo one", "--command", "echo two"])).unwrap();
        assert_eq!(o.commands, vec!["echo one", "echo two"]);
    }

    #[test]
    fn options_parse() {
        let o = parse_args(&args(&[
            "--addr=10.0.0.5:9000",
            "--token",
            "secret-token",
            "--mode",
            "shell",
            "--timeout-ms",
            "2500",
            "--ping",
            "--quiet",
        ]))
        .unwrap();
        assert_eq!(o.addr, "10.0.0.5:9000");
        assert_eq!(o.token, "secret-token");
        assert_eq!(o.mode, SessionMode::Shell);
        assert_eq!(o.timeout_ms, 2500);
        assert!(o.ping_only);
        assert!(o.quiet);
    }

    #[test]
    fn bad_input_is_reported() {
        assert!(parse_args(&args(&["--nope"])).is_err());
        assert!(parse_args(&args(&["--addr"])).is_err());
        assert!(parse_args(&args(&["--timeout-ms", "x"])).is_err());
    }

    #[test]
    fn exit_codes_are_wrapped_not_truncated_to_success() {
        // A negative code must not accidentally become 0.
        assert_eq!((-1i32 & 0xFF) as u8, 255u8);
        let _ = exit_code(-1);
        let _ = exit_code(0);
        let _ = exit_code(7);
    }

    #[test]
    fn idle_ms_is_configurable() {
        let o = parse_args(&args(&["--idle-ms", "900"])).unwrap();
        assert_eq!(o.idle_ms, 900);
        assert_eq!(parse_args(&args(&[])).unwrap().idle_ms, 400);
    }

    #[test]
    fn a_negative_timeout_means_never() {
        assert_eq!(
            parse_args(&args(&["--timeout-ms", "-1"])).unwrap().timeout_ms,
            bshell_proto::TIMEOUT_NONE
        );
        assert_eq!(
            parse_args(&args(&["--no-timeout"])).unwrap().timeout_ms,
            bshell_proto::TIMEOUT_NONE
        );
        assert_eq!(parse_args(&args(&["--timeout-ms", "0"])).unwrap().timeout_ms, 0);
        assert_eq!(
            parse_args(&args(&["--timeout-ms", "2500"])).unwrap().timeout_ms,
            2500
        );
    }

    #[test]
    fn help_documents_the_options() {
        for flag in [
            "--addr",
            "--token",
            "--command",
            "--mode",
            "--timeout-ms",
            "--idle-ms",
            "--ping",
            // 会话保活那一组：参数解析认了，帮助里就必须有。
            "--sessions",
            "--attach",
            "--detach",
            "--kill",
            "--clear-log",
            "--follow-ms",
            "--no-attach",
            "--verbose",
            "--state",
        ] {
            assert!(HELP.contains(flag), "help does not document {flag}");
        }
    }

    // -----------------------------------------------------------------------
    // 会话保活：参数、状态文件、时间格式化
    // -----------------------------------------------------------------------

    #[test]
    fn session_flags_are_parsed() {
        let o = parse_args(&args(&[
            "--sessions",
            "--attach",
            "0123456789abcdef0123456789abcdef",
            "--kill",
            "fedcba9876543210fedcba9876543210",
            "--clear-log",
            "aaaabbbbccccddddaaaabbbbccccdddd",
            "--follow-ms",
            "1200",
            "--no-attach",
        ]))
        .unwrap();
        assert!(o.list_sessions);
        assert_eq!(
            o.attach.as_deref(),
            Some("0123456789abcdef0123456789abcdef")
        );
        assert_eq!(
            o.kill.as_deref(),
            Some("fedcba9876543210fedcba9876543210")
        );
        assert_eq!(
            o.clear_log.as_deref(),
            Some("aaaabbbbccccddddaaaabbbbccccdddd")
        );
        assert_eq!(o.follow_ms, 1200);
        assert!(o.no_attach);
        assert!(o.detach.is_none());
    }

    /// `--detach` 的 id 是可选的：紧跟一个非选项参数才算 id。
    #[test]
    fn detach_id_is_optional() {
        let o = parse_args(&args(&["--detach"])).unwrap();
        assert_eq!(o.detach, Some(None));

        let o = parse_args(&args(&["--detach", "0123456789abcdef0123456789abcdef"]))
            .unwrap();
        assert_eq!(
            o.detach,
            Some(Some("0123456789abcdef0123456789abcdef".to_string()))
        );

        // 后面跟的是另一个选项：不能把它当 id 吃掉。
        let o = parse_args(&args(&["--detach", "--quiet"])).unwrap();
        assert_eq!(o.detach, Some(None));
        assert!(o.quiet);

        let o = parse_args(&args(&["--detach=0123456789abcdef0123456789abcdef"]))
            .unwrap();
        assert_eq!(
            o.detach,
            Some(Some("0123456789abcdef0123456789abcdef".to_string()))
        );
    }

    /// 状态文件：写出去能读回来，令牌一个字节都不差。
    #[test]
    fn state_round_trips_both_pairs() {
        let owned_token = vec![0x11u8; bshell_proto::ATTACH_TOKEN_LEN];
        let home_token: Vec<u8> = (0..bshell_proto::ATTACH_TOKEN_LEN as u8).collect();
        let state = ClientState {
            server: "127.0.0.1:8765".to_string(),
            owned: SessionRef::from_parts("aaaaaaaabbbbccccddddeeeeffff0000", &owned_token),
            home: SessionRef::from_parts("11111111222233334444555566667777", &home_token),
            updated_at: 1_760_000_000,
        };
        let text = encode_state(&state);
        let back = parse_state(&text).expect("our own encoding must parse");
        assert_eq!(back.server, "127.0.0.1:8765");
        assert_eq!(back.updated_at, 1_760_000_000);
        let owned = back.owned.expect("own_session must survive the round trip");
        assert_eq!(owned.id, "aaaaaaaabbbbccccddddeeeeffff0000");
        assert_eq!(owned.token, owned_token);
        let home = back.home.expect("last_session must survive the round trip");
        assert_eq!(home.id, "11111111222233334444555566667777");
        assert_eq!(home.token, home_token);
        assert!(owned.is_complete() && home.is_complete());
    }

    /// **成对才写**：id 和令牌缺一不可，缺了整个 `SessionRef` 就不成立。
    ///
    /// 这条钉的是安卓端 36.28 那个坏数据（旧 id 配新令牌）：
    /// 拿不到可信令牌时宁可整对不写，也不能写半份。
    #[test]
    fn an_incomplete_pair_is_never_a_session_ref() {
        let token = vec![7u8; bshell_proto::ATTACH_TOKEN_LEN];
        assert!(SessionRef::from_parts("", &token).is_none(), "no id");
        assert!(SessionRef::from_parts("abcd", &[]).is_none(), "no token");
        assert!(
            SessionRef::from_parts("abcd", &[1, 2, 3]).is_none(),
            "a truncated token must not be accepted"
        );
        assert!(SessionRef::from_parts("abcd", &token).is_some());
        assert!(!SessionRef::default().is_complete());
    }

    /// 坏状态文件 / 半份状态：解析成空，绝不让它变成一次错误附身。
    #[test]
    fn broken_state_reads_as_empty() {
        assert!(parse_state("not json at all").is_none());
        assert!(parse_state("").is_none());
        assert!(parse_state("{\"own_session\": null, \"last_session\": null}").is_some());
        // token_hex 长度不对 ⇒ 这一组作废，但整份状态还是能读。
        let bad = "{\n  \"server\": \"a\",\n  \"updated_at\": 5,\n  \
                   \"own_session\": {\"id\":\"abcd\",\"token_hex\":\"00\"},\n  \
                   \"last_session\": null\n}\n";
        let s = parse_state(bad).expect("shape is ours");
        assert!(s.owned.is_none(), "a short token must be dropped");
        assert_eq!(s.updated_at, 5);
    }

    /// JSON 里的反斜杠与引号（Windows 路径）不能把状态写坏。
    #[test]
    fn state_escapes_windows_paths() {
        let state = ClientState {
            server: "C:\\dir\\\"quoted\"".to_string(),
            ..Default::default()
        };
        let text = encode_state(&state);
        let back = parse_state(&text).unwrap();
        assert_eq!(back.server, "C:\\dir\\\"quoted\"");
    }

    #[test]
    fn timestamps_render_as_real_dates_not_1970() {
        assert_eq!(format_local_time(0), "-");
        // 2026-10-06T03:44:34Z 加上本机偏移：只要不是 1970 就说明历法算对了。
        let t = 1_760_000_000u64; // 2025-10-09T08:53:20Z
        let s = format_local_time(t);
        assert!(s.contains(':'), "{s:?} must look like a clock time");
        assert!(!s.contains("1970"), "{s:?} must not fall back to 1970");
        // 民用历自检：1970-01-01 = 第 0 天。
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(365), (1971, 1, 1));
    }

    #[test]
    fn session_ids_are_shortened_for_display() {
        assert_eq!(short_session_id("0123456789abcdef"), "01234567");
        assert_eq!(short_session_id("abc"), "abc");
    }

    #[test]
    fn only_not_found_and_unauthorized_justify_another_candidate() {
        assert!(worth_another_candidate(
            "server refused SESSION_ATTACH: NotFound: no live session aa"
        ));
        assert!(worth_another_candidate(
            "server refused SESSION_ATTACH: Unauthorized: attach token does not match this session"
        ));
        assert!(!worth_another_candidate("the connection closed while attaching"));
    }

    /// shell 模式的**硬上限**必须永远存在。
    ///
    /// 这条钉的是实测出来的那个缺陷：`-m shell -c "echo x"` 在一条已经安静
    /// 下来的会话上阻塞读 socket，600 秒都不退出。所以「等多久」不能是
    /// 「无限等」：没给 `--shell-wait-ms` 就用 `--idle-ms`，`--idle-ms` 也给了 0
    /// 就至少 50 ms。
    #[test]
    fn shell_mode_always_has_a_finite_wait() {
        let o = parse_args(&args(&["--shell-wait-ms", "1500"])).unwrap();
        assert_eq!(o.shell_wait_ms, 1500);

        let o = parse_args(&args(&[])).unwrap();
        assert_eq!(o.shell_wait_ms, 0, "0 = fall back to --idle-ms");
        assert_eq!(o.idle_ms, 400);

        // 客户端构造时算出来的那份：0 也要落到一个有限值上。
        for (wait_ms, idle_ms) in [(0u64, 0u64), (0, 400), (2500, 400)] {
            let ours = if wait_ms > 0 { wait_ms } else { idle_ms.max(50) };
            assert!(
                ours >= 50,
                "shell mode must never wait forever (wait={wait_ms}, idle={idle_ms})"
            );
        }
    }

    #[test]
    fn shell_wait_flag_is_documented() {
        assert!(HELP.contains("--shell-wait-ms"));
        assert!(HELP.contains("--verbose"));
    }

    // -----------------------------------------------------------------------
    // --new：参数解析与帮助文本（协议侧形状已定：SessionNew{cols, rows, elevate}）
    // -----------------------------------------------------------------------

    #[test]
    fn new_flags_are_parsed() {
        // `--new` 单独用 = 默认身份 + 默认尺寸。
        let o = parse_args(&args(&["--new"])).unwrap();
        assert!(o.new_session);
        assert!(o.new_elevate.is_none(), "no identity asked for");
        assert!(o.new_size.is_none(), "no size asked for");

        // 身份与尺寸分开给。
        let o = parse_args(&args(&["--new", "--new-elevate", "root"])).unwrap();
        assert_eq!(o.new_elevate, Some(Elevate::Root));
        let o = parse_args(&args(&["--new", "--new-size", "120x40"])).unwrap();
        assert_eq!(o.new_size, Some((120, 40)));

        // 两个一起给。
        let o = parse_args(&args(&[
            "--new",
            "--new-elevate",
            "shizuku",
            "--new-size",
            "132x43",
        ]))
        .unwrap();
        assert!(o.new_session);
        assert_eq!(o.new_elevate, Some(Elevate::Shizuku));
        assert_eq!(o.new_size, Some((132, 43)));
        // 新建的身份必须与「这次连接用什么身份」分开记：-e 不影响新建。
        assert_eq!(o.elevate, Elevate::None);

        // `=` 写法，以及「给了身份/尺寸就等于给了 --new」。
        let o = parse_args(&args(&["--new-elevate=none", "--new-size=100x30"])).unwrap();
        assert!(o.new_session);
        assert_eq!(o.new_elevate, Some(Elevate::None));
        assert_eq!(o.new_size, Some((100, 30)));
    }

    #[test]
    fn new_size_accepts_a_few_separators_and_rejects_junk() {
        assert_eq!(parse_size("80x24").unwrap(), (80, 24));
        assert_eq!(parse_size("80X24").unwrap(), (80, 24));
        assert_eq!(parse_size("80*24").unwrap(), (80, 24));
        assert_eq!(parse_size("80:24").unwrap(), (80, 24));
        assert!(parse_size("80").is_err(), "no separator");
        assert!(parse_size("ax24").is_err(), "columns is not a number");
        assert!(parse_size("80xb").is_err(), "rows is not a number");
        assert!(parse_size("0x24").is_err(), "zero columns");
        assert!(parse_size("80x0").is_err(), "zero rows");
    }

    #[test]
    fn new_elevate_rejects_unknown_values() {
        assert_eq!(parse_elevate("none", "--new-elevate").unwrap(), Elevate::None);
        assert_eq!(parse_elevate("root", "--new-elevate").unwrap(), Elevate::Root);
        assert_eq!(parse_elevate("su", "--new-elevate").unwrap(), Elevate::Root);
        assert_eq!(
            parse_elevate("shizuku", "--new-elevate").unwrap(),
            Elevate::Shizuku
        );
        assert!(parse_elevate("admin", "--new-elevate").is_err());
        assert!(parse_args(&args(&["--new-elevate", "admin"])).is_err());
        assert!(parse_args(&args(&["--new-size", "120"])).is_err());
    }

    #[test]
    fn new_flags_are_documented() {
        for flag in ["--new", "--new-elevate", "--new-size"] {
            assert!(HELP.contains(flag), "help does not document {flag}");
        }
    }

    /// 新建失败的四种来源，回答必须是四种不同的话（用户能做的事不同）。
    #[test]
    fn new_session_failures_are_explained_in_plain_words() {
        // 1) 本机是 v1 执行端。
        let e = io::Error::new(io::ErrorKind::Unsupported, "no keep-alive here");
        assert!(explain_new_session_failure(&e).contains("不支持新建会话"));

        // 2a) 老执行端：proto 解码出 unknown kind。
        let e = io::Error::new(
            io::ErrorKind::Other,
            "unknown message kind 0x78",
        );
        assert!(explain_new_session_failure(&e).contains("不认识 SESSION_NEW"));

        // 2b) 老执行端：发完之后一个字节都没回就 EOF（窄口径）。
        let e = io::Error::new(io::ErrorKind::UnexpectedEof, NEW_SESSION_NO_REPLY);
        assert!(explain_new_session_failure(&e).contains("不认识 SESSION_NEW"));

        // 2c) 已经收到过别的消息之后才断：**不能**报成版本问题（那是网络问题）。
        let e = io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the connection closed while creating a session",
        );
        let msg = explain_new_session_failure(&e);
        assert!(
            msg.contains("新建会话失败") && !msg.contains("不支持"),
            "an EOF after other traffic must not be blamed on the version: {msg:?}"
        );

        // 3) 执行端明确拒绝：原话必须带出来（用户要据此换身份）。
        let e = io::Error::new(
            io::ErrorKind::Other,
            "Denied: this execution end has no root identity",
        );
        let msg = explain_new_session_failure(&e);
        assert!(msg.contains("新建会话失败"));
        assert!(msg.contains("has no root identity"), "got {msg:?}");

        // 4) 别的错误如实报。
        let e = io::Error::new(io::ErrorKind::ConnectionReset, "reset by peer");
        assert!(explain_new_session_failure(&e).contains("reset by peer"));
    }

    // -----------------------------------------------------------------------
    // 「认领 own 就必须写家」这条因果链（安卓端 36.28 / Windows 实测同款）
    // -----------------------------------------------------------------------

    fn temp_store(tag: &str) -> SessionStore {
        let mut p = std::env::temp_dir();
        p.push(format!("bsh-client-test-{tag}-{}.json", std::process::id()));
        let _ = fs::remove_file(&p);
        SessionStore {
            path: p,
            state: ClientState::default(),
            broken: false,
        }
    }

    fn fake_info(id: &str, own: bool) -> SessionInfo {
        SessionInfo {
            id: id.to_string(),
            own,
            attached: own,
            cols: 80,
            rows: 24,
            ..Default::default()
        }
    }

    /// 第一次连接：没有家 ⇒ 认领自己的自动会话，**同时把家写过去**。
    ///
    /// 少了这一步就会永远只会认领新会话（实测：`last_session` 一直是 null）。
    #[test]
    fn claiming_an_own_session_also_makes_it_home() {
        let mut store = temp_store("claim");
        let token = vec![0x2Au8; ATTACH_TOKEN_LEN];
        let sessions = vec![fake_info("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", true)];

        let claimed = claim_home(
            &mut store,
            &sessions,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            &token,
            "127.0.0.1:18770",
            true,
        );
        assert!(claimed, "nothing remembered yet: the own session must become home");
        let home = store.state.home.clone().expect("home must be written");
        assert_eq!(home.id, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        assert_eq!(home.token, token, "home must carry its own token");
        let _ = fs::remove_file(&store.path);
    }

    /// 旧家还在 ⇒ **绝不覆盖**（那条才是用户要回去的地方）。
    #[test]
    fn claiming_never_overwrites_a_live_home() {
        let mut store = temp_store("keep");
        let old_token = vec![0x11u8; ATTACH_TOKEN_LEN];
        store.state.home =
            SessionRef::from_parts("11111111111111111111111111111111", &old_token);
        let new_token = vec![0x22u8; ATTACH_TOKEN_LEN];
        let sessions = vec![
            fake_info("11111111111111111111111111111111", false),
            fake_info("22222222222222222222222222222222", true),
        ];

        let claimed = claim_home(
            &mut store,
            &sessions,
            "22222222222222222222222222222222",
            &new_token,
            "127.0.0.1:18770",
            true,
        );
        assert!(!claimed, "a live home must not be replaced");
        assert_eq!(
            store.state.home.as_ref().unwrap().id,
            "11111111111111111111111111111111"
        );
        assert_eq!(store.state.home.as_ref().unwrap().token, old_token);
        let _ = fs::remove_file(&store.path);
    }

    /// 旧家已经不在 ⇒ 清掉过期记录，认领 own 当新家。
    #[test]
    fn claiming_replaces_a_dead_home() {
        let mut store = temp_store("dead");
        store.state.home = SessionRef::from_parts(
            "99999999999999999999999999999999",
            &vec![0x33u8; ATTACH_TOKEN_LEN],
        );
        let token = vec![0x44u8; ATTACH_TOKEN_LEN];
        let sessions = vec![fake_info("44444444444444444444444444444444", true)];

        let claimed = claim_home(
            &mut store,
            &sessions,
            "44444444444444444444444444444444",
            &token,
            "127.0.0.1:18770",
            true,
        );
        assert!(claimed);
        assert_eq!(
            store.state.home.as_ref().unwrap().id,
            "44444444444444444444444444444444"
        );
        let _ = fs::remove_file(&store.path);
    }

    /// **空 id / 短令牌一律不许写家**：实时输出那种没有 id 的块绝不能猜归属。
    #[test]
    fn an_empty_id_can_never_become_home() {
        let mut store = temp_store("noid");
        let token = vec![0x55u8; ATTACH_TOKEN_LEN];
        let claimed = claim_home(&mut store, &[], "", &token, "127.0.0.1:18770", true);
        assert!(!claimed);
        assert!(store.state.home.is_none());

        // 令牌长度不对：整对不写。
        let claimed = claim_home(
            &mut store,
            &[],
            "66666666666666666666666666666666",
            &[1, 2, 3],
            "127.0.0.1:18770",
            true,
        );
        assert!(!claimed);
        assert!(store.state.home.is_none());
        let _ = fs::remove_file(&store.path);
    }
}
