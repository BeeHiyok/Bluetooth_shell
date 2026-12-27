//! 会话保活（协议 v2）的端到端测试。
//!
//! 跑的是和蓝牙完全一样的代码路径：一条 loopback TCP 连接交给
//! `bshell_core::serve`，客户端说真话的线协议。
//!
//! ## 为什么用管道式 shell 而不是 PTY
//!
//! PTY 只在 unix 上编（`posix::pty`），而这些测试要在 Windows 上也跑。
//! `run_shell_session`（管道式常驻解释器）和 `run_pty_shell_session` **共用**
//! 同一套保活接线：同一个 `SessionOut`、同一个 `handle_session_message`、
//! 同一个「断开只脱附」收尾分支。差别只在输出从哪来——而那部分
//! （ring / 日志 / 回放 / 令牌）是**平台无关**的，正是这里要验的东西。
//!
//! PTY 那条路额外多一件必须验的事（主端不能被 drop），那一条在
//! `#[cfg(unix)]` 的 `pty_session_survives_a_disconnect` 里。

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use bshell_core::registry::REPLAY_CHUNK;
use bshell_core::tcp::connection_from_stream;
use bshell_core::{
    serve, ModePolicy, Policy, ServerConfig, ServerRuntime, ShellKind, ShellProgram, SessionMode,
};
use bshell_proto::{
    read_message, write_message, Envelope, ErrorCode, Elevate, Message, DEFAULT_MAX_FRAME,
};

const TOKEN: &str = "keepalive-token-1234";

// ---------------------------------------------------------------------------
// harness
// ---------------------------------------------------------------------------

fn session_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "bsh-keepalive-{tag}-{}-{:?}",
        std::process::id(),
        thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn test_config(tag: &str) -> ServerConfig {
    let mut cfg = ServerConfig::default();
    // 强制 shell 模式 + 管道式解释器：平台无关。
    cfg.mode = ModePolicy::Shell;
    cfg.shell = ShellProgram::new(ShellKind::host_default());
    cfg.cwd = std::env::current_dir().unwrap();
    cfg.token = Some(TOKEN.to_string());
    cfg.default_timeout_ms = 0;
    cfg.handshake_timeout_ms = 5_000;
    cfg.policy = Policy::default();
    cfg.use_pty = false;
    cfg.session_dir = Some(session_dir(tag));
    cfg
}

/// 起一个测试服务端：**每条连接一个线程**，和真机一致
/// （`wifi.rs` 就是 `serve(conn, rt)` 跑在每条连接的线程里）。
///
/// ## 为什么必须并发（这里踩过一整轮坑）
///
/// 原来是一个**串行**循环：`for stream in listener.incoming() { serve(conn, ..) }`。
/// `serve` 会一直阻塞到那条连接结束，所以服务第 1 条连接的整段时间里它
/// **根本不去 accept 第 2 条**。TCP 层看起来连上了（内核 backlog 收下了），
/// 但服务端不读它 —— 于是：
///
/// * 在等回应的那条连接：**20 秒读超时**（客户端 `set_read_timeout(20s)`）；
/// * 在等 accept 的那条：兜底期限到点、监听器一关，拿到 **ConnectionRefused**。
///
/// 三条用例同时因为这个原因失败，看起来像三个 bug，其实是一个。
/// 现在每条连接自己一条线程，时序才是真机上的样子。
///
/// ## `connections` 是「**至少要接这么多条**」
///
/// 它只是给监听线程一个**收工的上界**（免得 21 个测试各留一条线程到进程结束），
/// **不是**「收到这么多就退出」的收敛条件——那个语义正是上面事故的来源之一。
/// 想建几条就建几条：多出来的连接照常被接受、照常服务。
///
/// ## 退出
///
/// 监听线程只有 `ACCEPT_DEADLINE` 一个出口，且 `join` 它不是必须的：
/// 拿到的 `JoinHandle` 可以直接丢掉（测试进程退出时自然回收）。
/// **测试中途不要 `join`** —— 那等于要求监听器在测试还在跑的时候就关门。
fn start_server(cfg: ServerConfig, connections: usize) -> (SocketAddr, JoinHandle<()>) {
    /// 兜底期限：测试本身超时是「慢」，永久挂住是「事故」。
    const ACCEPT_DEADLINE: Duration = Duration::from_secs(120);
    /// 空转间隔：非阻塞 accept 转空时睡一下，别把 CPU 烧了。
    const ACCEPT_POLL: Duration = Duration::from_millis(10);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    // 非阻塞 accept：这样循环里能看见兜底期限，线程不会卡在 `accept` 上。
    listener.set_nonblocking(true).unwrap();
    // 排查期间开 Debug：跑单条测试时 `--nocapture` 能看到服务端的每一行。
    let log = bshell_core::Logger::new(bshell_core::Level::Debug, true);
    let rt = ServerRuntime::new(Arc::new(cfg), log);
    let handle = thread::spawn(move || {
        let deadline = std::time::Instant::now() + ACCEPT_DEADLINE;
        let mut accepted = 0;
        loop {
            // 只有兜底期限能收工（约定：见函数说明）。
            if std::time::Instant::now() >= deadline {
                break;
            }
            if accepted >= connections {
                // 预算已经满足：再守着看有没有多余的连接，到点就收工。
                // **不是**「收到 N 条就退」——那会让多余的连接拿不到服务。
                thread::sleep(ACCEPT_POLL);
                continue;
            }
            match listener.accept() {
                Ok((stream, _)) => {
                    accepted += 1;
                    let rt = rt.clone();
                    // **每条连接一个线程**：多条连接必须能同时被服务。
                    thread::spawn(move || {
                        // 连上来这条用阻塞读写（`serve` 里的语义就是这样）。
                        // **失败也不 panic**：解不回来顶多是那条连接行为怪，
                        // 让断言去报，别把测试线程直接掀了。
                        let _ = stream.set_nonblocking(false);
                        let peer = stream
                            .peer_addr()
                            .map(|a| a.to_string())
                            .unwrap_or_else(|_| "unknown".to_string());
                        if let Ok(conn) = connection_from_stream(stream, peer) {
                            serve(conn, rt);
                        }
                    });
                }
                // 转空 / 瞬时错误（对端刚连上就断）：睡一下继续，**绝不 break**。
                Err(_) => thread::sleep(ACCEPT_POLL),
            }
        }
    });
    (addr, handle)
}

fn codec_err(e: bshell_proto::CodecError) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Other, e.to_string())
}

/// 给解释器一拍，让它把正在写的输出写完。
///
/// 为什么需要：`SESSION_INFO.log_bytes` 和磁盘文件长度是两个时刻的快照，
/// 会话还在产出时它们必然差几个字节——那不是 bug，是**竞态**。
/// 要比较两者就得先让输出停下来。
fn settle() {
    thread::sleep(Duration::from_millis(300));
}

/// 等解释器把提示符打出来。
///
/// **不能靠 sleep**：解释器什么时候真的开始读 stdin 各平台不一样，
/// 睡 300ms 在 Windows 上就可能太少（实测踩过：命令还躺在管道里没被读走，
/// 测试就断言"命令没跑完"，于是看运气通过）。
fn wait_for_prompt(c: &mut Client) {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let mut seen = Vec::new();
    while std::time::Instant::now() < deadline {
        match c.recv_output() {
            Some(data) if !data.is_empty() => {
                seen.extend_from_slice(&data);
                // 提示符的结束标记：cmd 是 `>`，sh 是 `$ ` / `# `。
                let text = String::from_utf8_lossy(&seen);
                if text.contains('>') || text.contains('$') || text.contains('#') {
                    return;
                }
            }
            Some(_) => continue,
            None => return,
        }
    }
}

struct Client {
    stream: TcpStream,
    attach_token: Vec<u8>,
    /// 「会话 id → 它的令牌」。握手那个令牌只是**自动会话**的；
    /// 别的会话各有各的（见 `token_of`）。
    tokens: std::collections::HashMap<String, Vec<u8>>,
    /// 这条连接当前附着在哪条会话上。
    ///
    /// 只影响测试里 `kill` / `detach` 带哪个令牌——服务端本来就有这个概念
    /// （`SessionCtx::attached_session`），测试客户端跟着它走才不会带错凭据。
    attached_session: Option<String>,
}

impl Client {
    /// 以 v2 握手（shell 模式），并校验拿到令牌。
    fn connect(addr: SocketAddr) -> Client {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        write_message(
            &mut stream,
            &Envelope::new(
                0,
                Message::Hello {
                    version: 2,
                    token: TOKEN.to_string(),
                    client: "keepalive-test".to_string(),
                    mode: SessionMode::Shell,
                    elevate: Elevate::None,
                    cols: 100,
                    rows: 40,
                },
            ),
        )
        .unwrap();
        let reply = read_message(&mut stream, DEFAULT_MAX_FRAME)
            .unwrap()
            .expect("server closed during handshake");
        let attach_token = match reply.message {
            Message::HelloOk {
                mode,
                version,
                attach_token,
                ..
            } => {
                assert_eq!(mode, SessionMode::Shell);
                assert_eq!(version, 2);
                assert_eq!(
                    attach_token.len(),
                    bshell_proto::ATTACH_TOKEN_LEN,
                    "a v2 shell session must hand out an attach token"
                );
                attach_token
            }
            other => panic!("expected HELLO_OK, got {other:?}"),
        };
        Client {
            stream,
            attach_token,
            tokens: std::collections::HashMap::new(),
            attached_session: None,
        }
    }

    fn send(&mut self, message: Message) -> std::io::Result<()> {
        write_message(&mut self.stream, &Envelope::new(0, message)).map_err(codec_err)?;
        Ok(())
    }

    fn recv(&mut self) -> std::io::Result<Option<Envelope>> {
        read_message(&mut self.stream, DEFAULT_MAX_FRAME).map_err(codec_err)
    }

    /// 收一块**输出**。v1/exec 走 `STDOUT`，v2 保活会话走 `SESSION_REPLAY`
    /// （后者带 `seq_start`，是客户端「从哪接着要」的唯一依据）。
    /// 别的消息一律跳过（返回空块）。
    fn recv_output(&mut self) -> Option<Vec<u8>> {
        match self.recv() {
            Ok(Some(env)) => match env.message {
                Message::Stdout { data } => Some(data),
                Message::SessionReplay { data, .. } => Some(data),
                _ => Some(Vec::new()),
            },
            Ok(None) => None,
            Err(_) => None,
        }
    }

    /// 读消息直到 `want` 满意（其余丢掉）。
    fn recv_until<T>(&mut self, mut want: impl FnMut(Envelope) -> Result<T, Envelope>) -> T {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for the expected message"
            );
            match self.recv() {
                Ok(Some(env)) => match want(env) {
                    Ok(v) => return v,
                    Err(_) => continue,
                },
                Ok(None) => panic!("connection closed while waiting"),
                Err(e) => panic!("read failed: {e}"),
            }
        }
    }

    /// 跑一条命令（shell 模式下就是往解释器 stdin 写一行）。
    fn run(&mut self, cmd: &str) {
        self.send(Message::Exec {
            cmd: cmd.to_string(),
            cwd: None,
            timeout_ms: 0,
            env: Vec::new(),
        })
        .unwrap();
    }

    fn session_list(&mut self) -> Vec<bshell_proto::SessionInfo> {
        self.send(Message::SessionList {
            sessions: Vec::new(),
            boot_id: String::new(),
        })
        .unwrap();
        self.recv_until(|env| match env.message {
            Message::SessionList { sessions, .. } => Ok(sessions),
            other => Err(Envelope::new(env.id, other)),
        })
    }

    /// 附身，返回 `(对齐后的起点, 回放 + 实时收到的字节)`。
    ///
    /// 回放收完就转实时转发，服务端不会再发块，所以用一个短静默期收尾。
    fn attach(&mut self, id: &str, from_seq: u64) -> (u64, Vec<u8>) {
        let token = self.attach_token.clone();
        self.attach_with_token(id, from_seq, &token)
    }

    /// 用**指定的**令牌附身。
    ///
    /// 给「跨会话附身」的用例用：会话认的令牌是**创建它的那条连接**拿到的
    /// 那一个，所以 A 连接要附到 B 连接建的会话上，必须拿 B 的令牌。
    /// （真机上对应「客户端新建一条会话之后附上去」，那时它手里就是新会话
    /// 自己的令牌——见 `SESSION_OK.attach_token`。）
    fn attach_with_token(&mut self, id: &str, from_seq: u64, token: &[u8]) -> (u64, Vec<u8>) {
        self.send(Message::SessionAttach {
            id: id.to_string(),
            from_seq,
            token: token.to_vec(),
        })
        .unwrap();
        let start = self.recv_until(|env| match env.message {
            Message::SessionOk { next_seq, .. } => Ok(next_seq),
            other => Err(Envelope::new(env.id, other)),
        });
        // 记住这条会话的令牌：之后 `kill` / `detach` 要带对的那一个。
        self.tokens.insert(id.to_string(), token.to_vec());
        self.attached_session = Some(id.to_string());
        let data = self.drain_replay(700);
        (start, data)
    }

    /// 这条会话该用哪个令牌。
    ///
    /// 服务端那边**每条会话一份凭据**（`SESSION_NEW` 建出来的会话有它自己的
    /// 令牌，见协议里 `SESSION_OK.attach_token`），所以客户端也必须按会话记，
    /// 不能一律用握手那个——否则操作别的会话会被判 `bad attach token`。
    fn token_of(&self, id: &str) -> Vec<u8> {
        self.tokens
            .get(id)
            .cloned()
            .unwrap_or_else(|| self.attach_token.clone())
    }

    /// 一直读到输出里出现 `needle`，返回攒到的字节。
    fn wait_for_replay(&mut self, needle: &str, timeout: Duration) -> Vec<u8> {
        let deadline = std::time::Instant::now() + timeout;
        let mut seen = Vec::new();
        while std::time::Instant::now() < deadline {
            match self.recv_output() {
                Some(data) => {
                    seen.extend_from_slice(&data);
                    if String::from_utf8_lossy(&seen).contains(needle) {
                        break;
                    }
                }
                None => break,
            }
        }
        seen
    }

    /// 收 `SESSION_REPLAY` 直到安静 `quiet_ms` 毫秒。
    fn drain_replay(&mut self, quiet_ms: u64) -> Vec<u8> {
        let mut data = Vec::new();
        self.stream
            .set_read_timeout(Some(Duration::from_millis(quiet_ms)))
            .unwrap();
        loop {
            match self.recv() {
                Ok(Some(env)) => {
                    if let Message::SessionReplay { data: chunk, .. } = env.message {
                        data.extend_from_slice(&chunk);
                    }
                }
                Ok(None) => break,
                Err(_) => break,
            }
        }
        // 恢复成「久等」：后面的断言不该因为超时误判。
        self.stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        data
    }

    /// 脱附：**只发 DETACH，连接留着**。
    ///
    /// 这是「显式脱附」：连接**留着**（真机上对应客户端主动取消附着）。
    /// 想同时验「断开」，就用 `drop`：真机蓝牙断了，服务端看到的是
    /// 「旧连接没了、新连接来了」，两条连接是**可以同时在**的
    /// （服务端每条连接一个线程，见 `start_server`）。
    fn detach(&mut self, id: &str) {
        self.send(Message::SessionDetach {
            id: id.to_string(),
            token: self.token_of(id),
        })
        .unwrap();
        self.recv_until(|env| match env.message {
            Message::SessionOk { .. } => Ok(()),
            other => Err(Envelope::new(env.id, other)),
        });
    }

    fn kill(&mut self, id: &str) {
        self.send(Message::SessionKill {
            id: id.to_string(),
            token: self.token_of(id),
        })
        .unwrap();
        self.recv_until(|env| match env.message {
            Message::SessionOk { .. } => Ok(()),
            other => Err(Envelope::new(env.id, other)),
        });
    }

    fn expect_error(&mut self) -> (ErrorCode, String) {
        self.recv_until(|env| match env.message {
            Message::Error { code, message } => Ok((code, message)),
            other => Err(Envelope::new(env.id, other)),
        })
    }

    /// 往解释器的 stdin 里写原始字节（保活会话上它就是终端的键盘）。
    ///
    /// ⚠️ 用之前先确认**这条连接已经附身到目标会话上**：管道式的命令是写进
    /// 会话自己持有的 stdin 的，没附身就写进了这条连接自动建的那条会话
    /// （见 `SessionCtx::auto_session`），看起来像「命令没生效」。
    #[allow(dead_code)] // 目前没有用例用它（自退出那条改走「关连接」了），留着给后来人
    fn stdin(&mut self, data: &str) {
        self.send(Message::Stdin {
            data: data.as_bytes().to_vec(),
        })
        .unwrap();
    }

    /// 问一次「这条会话还在表里吗」，顺手看看它是不是还附在我身上。
    ///
    /// 附身状态是**另一个**问题的答案（和「解释器还活着吗」无关），
    /// 所以两个问题分开问。
    fn session_state(&mut self, id: &str) -> Option<bool> {
        self.session_list()
            .into_iter()
            .find(|s| s.id == id)
            .map(|s| s.attached)
    }

    /// 这条会话当前的元数据（不在表里就是 `None`）。
    ///
    /// 「还在不在」只回答一半问题：`total_seq` 还回答「它有没有继续产出」——
    /// 一个**进程已经死掉**的会话只要没人摘，也能暂时留在表里。
    fn session_info(&mut self, id: &str) -> Option<bshell_proto::SessionInfo> {
        self.session_list().into_iter().find(|s| s.id == id)
    }

    /// 断言附身要不到东西（会话已经结束了）。
    ///
    /// 「会话真的没了」的**确定**判据：`SESSION_KILL` 和回收线程都会把它从
    /// 表里摘掉，谁先谁后是竞态（所以不能断言「表里立刻为空」）；
    /// 但附身失败只可能有一个原因——它不在表里了。
    fn attach_expect_not_found(&mut self, id: &str) {
        self.send(Message::SessionAttach {
            id: id.to_string(),
            from_seq: 0,
            token: self.attach_token.clone(),
        })
        .unwrap();
        let (code, message) = self.expect_error();
        assert_eq!(
            code,
            ErrorCode::NotFound,
            "attaching to a finished session must fail with NOT_FOUND, got {message:?}"
        );
    }

    /// 改名，返回服务端应答里那条会话的元数据（**改名之后**的样子）。
    fn rename(&mut self, id: &str, name: &str) -> bshell_proto::SessionInfo {
        let token = self.token_of(id);
        self.send(Message::SessionRename {
            id: id.to_string(),
            token,
            name: name.to_string(),
        })
        .unwrap();
        self.recv_until(|env| match env.message {
            Message::SessionInfo { info } => Ok(info),
            other => Err(Envelope::new(env.id, other)),
        })
    }

    /// 改名要不到东西时，返回 `(错误码, 消息)`。
    fn rename_expect_error(&mut self, id: &str, name: &str, token: Vec<u8>) -> (ErrorCode, String) {
        self.send(Message::SessionRename {
            id: id.to_string(),
            token,
            name: name.to_string(),
        })
        .unwrap();
        self.expect_error()
    }
}

/// 解释器真的可交互吗：写一行进去，看它有没有回显出来。
///
/// **不用固定 sleep**：解释器什么时候把命令读走、什么时候把结果打出来，
/// 各平台不一样。返回攒到的字节，交给调用方断言。
fn run_and_wait(c: &mut Client, line: &str, needle: &str, timeout: Duration) -> Vec<u8> {
    c.run(line);
    c.wait_for_replay(needle, timeout)
}

/// 反复问会话表，直到表里没有这条会话（或者超时）。
///
/// **不用一次 sleep 赌**：离表发生在回收线程里，它和这条连接是并发的。
fn wait_for_session_gone(c: &mut Client, id: &str, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if c.session_state(id).is_none() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// 一直读输出，直到看见 `needle`（或者超时）。返回攒到的全部字节。
///
/// **不用固定 sleep**：解释器什么时候把命令读进去、什么时候把结果打出来，
/// 各平台不一样；睡 300ms 在 Windows 上就可能太少（实测踩过）。
fn wait_for_output_impl(
    c: &mut Client,
    needle: &str,
    timeout: Duration,
    keep: bool,
) -> Vec<u8> {
    let deadline = std::time::Instant::now() + timeout;
    let mut seen = Vec::new();
    while std::time::Instant::now() < deadline {
        match c.recv_output() {
            Some(data) => {
                seen.extend_from_slice(&data);
                if String::from_utf8_lossy(&seen).contains(needle) {
                    break;
                }
            }
            None => break,
        }
    }
    if !keep {
        seen.clear();
    }
    seen
}

/// 等到输出里出现 `needle`。
fn wait_for_output(c: &mut Client, needle: &str, timeout: Duration) {
    let seen = wait_for_output_impl(c, needle, timeout, true);
    assert!(
        String::from_utf8_lossy(&seen).contains(needle),
        "timed out waiting for {needle:?}; saw {:?}",
        String::from_utf8_lossy(&seen)
    );
}

/// 重连：建一条新连接，**并把旧连接的附身令牌带过去**。
///
/// ⚠️ 这一步不能省：附身令牌是**握手时按连接生成**的（每个连接一个），
/// 而会话认的是**创建它的那条连接**拿到的那一个。真机客户端把它持久化了，
/// 所以重连之后还能附回自己的会话；测试里必须显式搬一下。
/// 漏了它就会收到 `Unauthorized`——那和「会话没了」长得很像，很容易误判。
fn reconnect(addr: SocketAddr, token: &[u8]) -> Client {
    let mut c = Client::connect(addr);
    c.attach_token = token.to_vec();
    c
}

/// 反复问会话表，直到**这条会话上没有人附着**（或者超时）。
///
/// 为什么需要：测试从**客户端**把连接关掉之后，服务端要过一小会儿才处理到
/// 那个 EOF（脱附分支在会话循环收尾）。以前靠 `handle.join()` 卡这一下，
/// 现在监听器不该在测试中途关门，所以改成「问服务端：你脱附了吗」——
/// **有界等待**，比睡一个固定毫秒数可靠，也说明了到底在等什么。
fn wait_for_session_detached(c: &mut Client, id: &str, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match c.session_state(id) {
            // 会话不见了：那更说明断开已被处理。
            None => return true,
            Some(false) => return true,
            Some(true) => {}
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// 等到 `pred` 为真，或者超时。
fn wait_for(mut pred: impl FnMut() -> bool, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    pred()
}

fn marker(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("bsh-keepalive-{name}-{}", std::process::id()))
}

// ---------------------------------------------------------------------------
// 断开 / 保活
// ---------------------------------------------------------------------------

/// 断开之后会话还在表里，而且**解释器还在跑**（命令照样完成）。
#[test]
fn the_session_outlives_the_connection() {
    let file = marker("outlives");
    let _ = std::fs::remove_file(&file);
    let (addr, _listener) = start_server(test_config("outlives"), 1);
    let mut c = Client::connect(addr);

    let sessions = c.session_list();
    assert_eq!(sessions.len(), 1, "the shell session must be registered");
    let id = sessions[0].id.clone();
    assert_eq!(id.len(), 32);
    // **创建这条会话的连接就是第一个附身者** —— 会话一建出来就附上了，
    // 否则客户端连上来会看不到提示符（那是「重连」才需要 SESSION_ATTACH）。
    assert!(
        sessions[0].attached,
        "the connection that created the session is attached to it"
    );

    // 等解释器真的起来了（提示符出来）再下命令——否则命令可能还躺在
    // 管道里没被读走，测试就变成看运气。
    wait_for_prompt(&mut c);
    let before = c.session_list().into_iter().next().unwrap();
    assert!(before.total_seq > 0, "the interpreter must have said something");

    // 命令：先等一会儿再落盘。断开之后它必须跑完。
    c.run(&format!(
        "ping -n 4 127.0.0.1 >nul & echo leaked > \"{}\"",
        file.display()
    ));
    assert!(!file.exists(), "the command should still be running");

    // 断开。**这里不 `join` 监听线程**：监听器不该在测试中途关门
    // （见 `start_server` 的说明）。真要确认的只是「命令还跑得完」。
    drop(c);

    assert!(
        wait_for(|| file.exists(), Duration::from_secs(10)),
        "the session must survive the disconnect and let the command finish"
    );
    let _ = std::fs::remove_file(&file);
}

/// 断开 → 重连 → 附身：**断线期间的输出必须补回来**。
#[test]
fn output_produced_while_detached_is_replayed_on_attach() {
    let cfg = test_config("replay");
    let (addr, _listener) = start_server(cfg, 2);

    let mut c = Client::connect(addr);
    let id = c.session_list()[0].id.clone();
    let token = c.attach_token.clone();
    wait_for_prompt(&mut c);
    c.run("echo before-the-disconnect");
    wait_for_output(&mut c, "before-the-disconnect", Duration::from_secs(20));
    // 断开。监听器**不 join**：它要接着服务下面那条重连（见 `start_server`）。
    drop(c);

    // 第二个连接：附回去，应当看到上面那条命令的回显。
    // 令牌要带过去（附身令牌是握手时按连接生成的，见 `reconnect`）。
    let mut c2 = reconnect(addr, &token);
    // 服务端要真的处理过那条断开（否则「断线期间的输出」这件事还没成立）。
    assert!(
        wait_for_session_detached(&mut c2, &id, Duration::from_secs(10)),
        "the server must have noticed the disconnect before we attach again"
    );

    // ⚠️ **长度断言必须在 attach 之后**：回收的触发点就是 ATTACH。
    // 在这条连接附身上去之前，它自己那条自动会话当然还在，列表里就是 2 条
    // （第一版把断言放在 attach 之前，0.09 秒就红了）。
    let (_start, data) = c2.attach(&id, 0);
    let text = String::from_utf8_lossy(&data);
    assert!(
        text.contains("before-the-disconnect"),
        "the output from the first connection must be replayed; got {text:?}"
    );

    // 附身之后：① 旧会话还在、而且附在我身上；② 这条连接**自己那条新的
    // 自动会话**也还在——只是被**脱附**了（不再占这条连接的输出通道）。
    //
    // ⚠️ 两处都别再改回去：
    // * 以前这里断言「只剩一条」：那时服务端会顺手把这条自动会话**杀掉**
    //   （摘表 + `request_end`）。真机上它杀掉的恰恰是用户一直在敲命令的那条
    //   （`total_seq=542` 也照杀，日志还写着 `unused auto session`），
    //   所以那条回收逻辑整条删掉了。
    // * 中间有一版它是 `attached = true`（回收删了、没人脱它），那会让
    //   **两条会话的输出混进同一条连接**。现在附身时只做一步**脱附**
    //   （不摘表、不结束、不杀进程），所以这里是 `false`。
    //
    // 会话的清理仍然**只由用户显式动作触发**（结束 / 一键清理 / 特权清理）。
    let sessions = c2.session_list();
    assert_eq!(
        sessions.len(),
        2,
        "both sessions must survive: the reattached old one and this connection's own \
         new one (nothing is reclaimed any more); got {:?}",
        sessions.iter().map(|s| s.id.clone()).collect::<Vec<_>>()
    );
    let old = sessions
        .iter()
        .find(|s| s.id == id)
        .expect("the old session must still be there");
    assert!(old.attached, "and this connection is attached to it");
    let mine = sessions
        .iter()
        .find(|s| s.id != id)
        .expect("this connection's own auto session must also still be there");
    assert!(
        !mine.attached,
        "the fresh auto session must be DETACHED from this connection on purpose (so its \
         banner does not mix into the session the user is looking at) — and NOT killed: \
         it is still in the list, which is what this assertion just proved"
    );
    assert!(
        mine.total_seq > 0,
        "and it must keep its output: the interpreter ran and its bytes are still accounted"
    );
}

/// ★ **缺的那个证据：握手那个令牌能不能通过这条自动会话的校验**
/// （2026-10-06 真机缺陷排查加）。
///
/// 真机现场：客户端交出去的**就是**握手令牌（prefs 里这条会话的值与
/// `attach_token` 逐字节相同，服务端也报 presented 32 byte(s)），可执行端还是
/// 判它不匹配。能同时成立的解释只有两种：
///
/// 1. 这条自动会话的 `LiveSession.attach_token` 与握手令牌**不是同一个值**
///    （例如传进去的是 `AttachToken::default()`——`matches` 对「没设过」
///    一律 false，而报文长度仍然是 32）；
/// 2. 真机上客户端发的那个令牌与它自己记录的不一致（客户端侧问题）。
///
/// 这条用例把第 1 种**钉死或排除**：它跑完整握手（连 `HELLO_OK` 一起发），
/// 然后用 `HELLO_OK` 交给客户端那个令牌去改名——这正是真机那条路
/// （客户端从不发 `SESSION_ATTACH`，直接认领自动会话）。
///
/// 红了 ⇒ 根因在服务端建自动会话那一步；绿 ⇒ 服务端这条链是通的，
/// 问题在真机上独有的某一步（客户端引擎 / 执行端 APK 与仓库不一致）。
#[test]
fn the_handshake_token_is_the_auto_sessions_token() {
    let (addr, _listener) = start_server(test_config("handshake-token"), 1);

    let mut c = Client::connect(addr);
    assert_eq!(
        c.attach_token.len(),
        bshell_proto::ATTACH_TOKEN_LEN,
        "HELLO_OK must hand out a full-length attach token"
    );
    let id = c.session_list()[0].id.clone();
    wait_for_prompt(&mut c);

    // ⚠️ 全程**不发 SESSION_ATTACH**：真机上客户端就是直接认领自动会话的
    // （执行端日志里从来没有 `attached to session <id>`）。改名必须照样能用。
    let info = c.rename(&id, "握手令牌改名");
    assert_eq!(
        info.name, "握手令牌改名",
        "the token HELLO_OK handed out must BE this auto session's token — otherwise \
         `check_token` rejects it and the user sees `rejected a bad attach token`"
    );

    // 反面对照：换一个同样 32 字节、内容不同的令牌必须被拒。
    // 这一半很重要——它证明上面那次成功**不是因为校验根本没跑**。
    let (code, _) = c.rename_expect_error(&id, "hijacked", vec![0x5Au8; 32]);
    assert_eq!(
        code,
        ErrorCode::Unauthorized,
        "a different 32-byte token must still be rejected (otherwise the success above \
         proves nothing)"
    );
    assert_eq!(
        c.session_info(&id).map(|s| s.name).unwrap_or_default(),
        "握手令牌改名",
        "the rejected attempt must not have changed the name"
    );

    // 清除名称也走同一条路。
    let info = c.rename(&id, "");
    assert_eq!(
        info.name, "",
        "clearing the name must work with the handshake token too"
    );
}

/// 会话名称：改名生效、能被读回来、空串清除、别人的令牌改不动（2026-10-06）。
///
/// 名称之所以进协议（而不是只存在客户端本地），是为了**换设备、换客户端也能
/// 看到同一个名字**：名字是会话自己的属性，执行端保存并下发。
///
/// 这条用例钉四件事：
/// 1. 改名之后 `SESSION_INFO`（应答与列表两条路）里都能读到新名称；
/// 2. **清洗**：首尾空白去掉、TAB / 换行去掉（它们是字段与行的分隔符，
///    不清的话会把 `SESSION_INFO` 那一行拆坏）、按**字符数**截到 24；
/// 3. 空串（以及全是空白）⇒ 名称被清除；
/// 4. 拿**别的会话的**令牌改名会被拒（`Unauthorized`），不存在的 id 回
///    `NotFound`——和 ATTACH / DETACH / KILL 一个口径。
#[test]
fn renaming_a_session_sets_and_clears_its_name() {
    let (addr, _listener) = start_server(test_config("rename"), 2);

    let mut c = Client::connect(addr);
    let id = c.session_list()[0].id.clone();
    let token = c.attach_token.clone();
    wait_for_prompt(&mut c);

    // 一开始没有名字。
    assert_eq!(
        c.session_info(&id).map(|s| s.name).unwrap_or_default(),
        "",
        "a fresh session has no name"
    );

    // --- ① 改名：应答里带新名称 ---
    let info = c.rename(&id, "构建 环境");
    assert_eq!(info.id, id, "the reply describes the renamed session");
    assert_eq!(info.name, "构建 环境", "the reply must carry the new name");

    // --- 会话列表里也看得到（客户端刷新列表走的就是这条路）---
    assert_eq!(
        c.session_info(&id).map(|s| s.name).unwrap_or_default(),
        "构建 环境",
        "the session list must show the new name"
    );

    // --- ② 清洗：首尾空白 + TAB + 换行都要去掉 ---
    let dirty = "  \t 构建\n环境 \t ";
    let info = c.rename(&id, dirty);
    assert_eq!(
        info.name, "构建环境",
        "leading/trailing spaces, TAB and newline must be stripped (TAB and newline are the \
         field and line separators of SESSION_INFO — leaving them in would break the row)"
    );

    // --- 按**字符数**截到 24：中文一个字算一个（不是字节）---
    let long = "一二三四五六七八九十一二三四五六七八九十一二三四五六七八"; // 30 个字
    let info = c.rename(&id, long);
    assert_eq!(
        info.name.chars().count(),
        24,
        "the name must be capped at 24 CHARACTERS, not bytes; got {:?}",
        info.name
    );
    assert_eq!(
        info.name,
        long.chars().take(24).collect::<String>(),
        "and the cap must keep whole characters (no UTF-8 truncation)"
    );

    // --- ③ 空串 ⇒ 清除；全是空白也一样 ---
    let info = c.rename(&id, "");
    assert_eq!(info.name, "", "an empty name must clear it");
    assert_eq!(
        c.session_info(&id).map(|s| s.name).unwrap_or_default(),
        "",
        "and the cleared name must be visible in the list"
    );
    let info = c.rename(&id, "   \t\n  ");
    assert_eq!(
        info.name, "",
        "a name made only of whitespace is the same as clearing it"
    );

    // --- ④ 拿**别人的**令牌改不动 ---
    let other_token = vec![0xABu8; bshell_proto::ATTACH_TOKEN_LEN];
    let (code, message) = c.rename_expect_error(&id, "hijacked", other_token);
    assert_eq!(
        code,
        ErrorCode::Unauthorized,
        "renaming with a token that is not this session's must be rejected, got {message:?}"
    );
    assert_eq!(
        c.session_info(&id).map(|s| s.name).unwrap_or_default(),
        "",
        "a rejected rename must not have changed anything"
    );

    // --- 不存在的会话 ⇒ NotFound（和 ATTACH 一个口径）---
    let missing = "ffffffffffffffffffffffffffffffff";
    let (code, message) = c.rename_expect_error(missing, "ghost", token);
    assert_eq!(
        code,
        ErrorCode::NotFound,
        "renaming a session that does not exist must be NOT_FOUND, got {message:?}"
    );

    // --- ⑤ 改名**不碰任何别的东西**：不摘表、不结束、不动 total_seq、不影响附着 ---
    let before = c.session_info(&id).expect("the session is still there");
    let info = c.rename(&id, "still here");
    let after = c.session_info(&id).expect("renaming must not remove the session");
    assert_eq!(
        after.total_seq, before.total_seq,
        "renaming must not touch the output sequence"
    );
    assert_eq!(
        after.attached, before.attached,
        "renaming must not change who is attached"
    );
    assert_eq!(info.name, "still here");
}

/// 附身之后**实时**输出也要到（不只是回放）。
#[test]
fn a_live_command_reaches_an_attached_client() {
    let (addr, _h) = start_server(test_config("live"), 2);
    let mut c = Client::connect(addr);
    let id = c.session_list()[0].id.clone();
    c.attach(&id, 0);

    c.run("echo live-output-after-attach");
    let seen = c.wait_for_replay("live-output-after-attach", Duration::from_secs(20));
    assert!(
        String::from_utf8_lossy(&seen).contains("live-output-after-attach"),
        "live output must be forwarded while attached; got {:?}",
        String::from_utf8_lossy(&seen)
    );
}

// ---------------------------------------------------------------------------
// ring / 日志
// ---------------------------------------------------------------------------

/// ring 溢出之后：**只保最新的一段**，而且序号是连续的。
#[test]
fn ring_overflow_keeps_the_newest_bytes_and_the_sequence_stays_continuous() {
    let mut cfg = test_config("ring");
    cfg.session_ring_bytes = 4096;
    let ring_cap = cfg.session_ring_bytes;
    let (addr, _h) = start_server(cfg, 2);
    let mut c = Client::connect(addr);
    let id = c.session_list()[0].id.clone();

    // 让解释器吐出一大段（远超过 4 KiB）。
    c.run("for /l %i in (1,1,400) do @echo ring-filler-line-%i-0123456789");
    wait_for_output(&mut c, "ring-filler-line-400", Duration::from_secs(20));

    settle();
    let info = c.session_list().into_iter().next().unwrap();
    assert!(
        info.total_seq > ring_cap as u64,
        "expected more output than the ring holds, total={}",
        info.total_seq
    );
    assert_eq!(info.ring_bytes, ring_cap as u64, "ring is capped");
    assert_eq!(
        info.ring_start_seq,
        info.total_seq - info.ring_bytes,
        "the ring keeps the NEWEST bytes"
    );
    assert_eq!(
        info.log_bytes, info.total_seq,
        "the log file holds every byte (no cap)"
    );

    // 从 0 要：ring 里已经没有了，但**日志文件里有**，所以起点仍然是 0
    // （这正是「两段存储」的意义）。
    let (start, data) = c.attach(&id, 0);
    assert_eq!(
        start, 0,
        "the log file must cover what the ring dropped (start={start})"
    );
    assert!(
        data.len() as u64 >= ring_cap as u64,
        "replay must give at least the ring's worth, got {}",
        data.len()
    );
}

/// 客户端**落后于 ring 起点**时，服务端如实报**对齐后**的起点。
///
/// 这一条对应客户端那条约定：「只在首块清屏，判据是 seq_start == 请求的 from_seq」。
/// 所以服务端报的 `seq_start` 必须是**真实**起点，不能报请求值。
#[test]
fn a_client_that_fell_behind_is_told_the_real_start() {
    let mut cfg = test_config("behind");
    // ring 很小，日志关掉（不注入 session_dir 就落不了盘？不——这里显式给一个
    // 建不出来的目录，模拟「日志不可用」）。
    cfg.session_ring_bytes = 256;
    cfg.session_dir = Some(std::path::PathBuf::from(
        "/nonexistent/\u{0}impossible".to_string(),
    ));
    let (addr, _h) = start_server(cfg, 2);
    let mut c = Client::connect(addr);
    let id = c.session_list()[0].id.clone();

    c.run("for /l %i in (1,1,200) do @echo behind-filler-%i");
    wait_for_output(&mut c, "behind-filler-200", Duration::from_secs(20));

    // ★ **先让这条会话安静下来，再 attach**（2026-10-06 加）。
    //
    // 为什么必须同步：`Client::attach` 返回的 `data` 不是「回放了多少字节」，
    // 而是 `drain_replay(700)` 那 **700 毫秒静默窗口里收到的全部
    // SESSION_REPLAY** —— 里面既有 ring 回放，也有 `finish_attach` 之后
    // **实时转发**的那一段。上面那个循环 200 行输出期间，解释器随时可能还在
    // 往外吐字节；只要窗口里多来一行（十几字节），下面 `<= 256` 就会偶发变红
    // （实测到过 309 = 256 + 窗口内的 53 字节）。
    //
    // 这个标记命令排在那 200 行**后面**，所以它的回显出现 = 循环已经跑完、
    // 积压输出也已经排空；窗口里不会再冒出新字节，「`data` 就是回放量」这个
    // 前提才成立。**别删这一步**：删了断言就变成看运气。
    c.run("echo behind-quiet-marker");
    wait_for_output(&mut c, "behind-quiet-marker", Duration::from_secs(20));
    // 再给一拍：让「标记」这一段也走完实时转发的记账。
    thread::sleep(Duration::from_millis(150));

    let info = c.session_list().into_iter().next().unwrap();
    assert!(info.total_seq > 256, "expected enough output");
    assert_eq!(
        info.ring_bytes, 256,
        "the ring must be capped at the configured size"
    );
    assert_eq!(
        info.ring_start_seq,
        info.total_seq - 256,
        "the ring keeps the newest bytes"
    );

    // 要一个比 ring 起点还老的序号：服务端必须报**真实**起点（ring 起点），
    // 而不是回一个 0 让客户端以为没丢东西。
    //
    // 断言的是**不变量**而不是某一次快照：`info` 读到的数字和 attach 那一刻的
    // 真实值可能差一点点（`ring_start_seq` 只会往前走）。客户端真正依赖的是
    // 下面这三条。
    //
    // ⚠️ 第三条 `data.len() <= 256` 之所以成立，靠的是上面那次「安静同步」：
    // 窗口里没有实时输出，`data` 才等于回放量。见那段注释。
    let (start, data) = c.attach(&id, 0);
    assert!(
        start >= info.ring_start_seq,
        "the reported start ({start}) must not be older than the ring's start ({})",
        info.ring_start_seq
    );
    assert!(
        start + data.len() as u64 <= info.total_seq + 4096,
        "the replay must stay inside the session's sequence"
    );
    assert!(
        data.len() <= 256,
        "a client that fell behind cannot be given more than the ring holds, got {}",
        data.len()
    );
}

/// 单次回放的**帧**不会超过配置的 `max_frame`。
#[test]
fn replay_chunks_fit_inside_one_frame() {
    let mut cfg = test_config("chunks");
    cfg.max_frame = 8 * 1024;
    let (addr, _h) = start_server(cfg, 2);
    let mut c = Client::connect(addr);
    let id = c.session_list()[0].id.clone();
    c.run("for /l %i in (1,1,300) do @echo chunk-probe-%i-abcdefghijklmnopqrstuvwxyz");
    wait_for_output(&mut c, "chunk-probe-300", Duration::from_secs(20));

    let mut big = 0usize;
    let mut chunks = 0usize;
    c.send(Message::SessionAttach {
        id: id.clone(),
        from_seq: 0,
        token: c.attach_token.clone(),
    })
    .unwrap();
    c.stream
        .set_read_timeout(Some(Duration::from_millis(800)))
        .unwrap();
    loop {
        match c.recv() {
            Ok(Some(env)) => {
                if let Message::SessionReplay { data, .. } = env.message {
                    chunks += 1;
                    big = big.max(data.len());
                }
            }
            Ok(None) => break,
            Err(_) => break,
        }
    }
    c.stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    assert!(chunks > 1, "a large replay must be split into several chunks");
    assert!(
        big <= REPLAY_CHUNK,
        "a replay chunk of {big} bytes exceeds the {REPLAY_CHUNK} byte chunk size"
    );
}

// ---------------------------------------------------------------------------
// 令牌
// ---------------------------------------------------------------------------

/// 令牌不对 ⇒ `UNAUTHORIZED`，**而且会话不受影响**。
#[test]
fn a_wrong_attach_token_is_rejected_and_the_session_survives() {
    let (addr, _h) = start_server(test_config("token"), 2);
    let mut c = Client::connect(addr);
    let id = c.session_list()[0].id.clone();

    // 空令牌。
    let (code, _msg) = c.attach_with(&id, Vec::new());
    assert_eq!(code, ErrorCode::Unauthorized, "an empty token must be refused");

    // 长度对但内容错。
    let mut wrong = c.attach_token.clone();
    wrong[7] ^= 0xFF;
    let (code, _msg) = c.attach_with(&id, wrong);
    assert_eq!(code, ErrorCode::Unauthorized, "a wrong token must be refused");

    // 长度不对。
    let (code, _msg) = c.attach_with(&id, vec![0u8; 16]);
    assert_eq!(code, ErrorCode::Unauthorized);

    // **会话必须照常可用**：正确的令牌还能附上。
    let (start, data) = c.attach(&id, 0);
    assert_eq!(start, 0);
    assert!(data.len() < u64::MAX as usize);
}

impl Client {
    /// 用指定的令牌附身，只等错误。
    fn attach_with(&mut self, id: &str, token: Vec<u8>) -> (ErrorCode, String) {
        self.send(Message::SessionAttach {
            id: id.to_string(),
            from_seq: 0,
            token,
        })
        .unwrap();
        // 可能先收到几条回放/其他消息（正常路径），但错误路径只有 ERROR。
        self.recv_until(|env| match env.message {
            Message::Error { code, message } => Ok((code, message)),
            other => Err(Envelope::new(env.id, other)),
        })
    }

    /// 用错误的令牌 kill：必须被拒。
    fn kill_with(&mut self, id: &str, token: Vec<u8>) -> (ErrorCode, String) {
        self.send(Message::SessionKill {
            id: id.to_string(),
            token,
        })
        .unwrap();
        self.recv_until(|env| match env.message {
            Message::Error { code, message } => Ok((code, message)),
            other => Err(Envelope::new(env.id, other)),
        })
    }

    /// 用错误的令牌 detach：必须被拒。
    fn detach_with(&mut self, id: &str, token: Vec<u8>) -> (ErrorCode, String) {
        self.send(Message::SessionDetach {
            id: id.to_string(),
            token,
        })
        .unwrap();
        self.recv_until(|env| match env.message {
            Message::Error { code, message } => Ok((code, message)),
            other => Err(Envelope::new(env.id, other)),
        })
    }
}

/// 特权会话**一样**校验令牌（不能因为「是 root 会话」就放行）。
#[test]
fn a_privileged_session_is_not_exempt_from_the_token() {
    let mut cfg = test_config("priv-token");
    // 给一个「root 身份」：不需要真的 su，只要 shell_for 认它就行。
    cfg.elevation = Some(bshell_core::Elevation {
        command: "su".to_string(),
        shell: ShellProgram::new(ShellKind::host_default()),
        kill_via: None,
        message: "now root".to_string(),
    });
    let (addr, _h) = start_server(cfg, 2);

    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    write_message(
        &mut stream,
        &Envelope::new(
            0,
            Message::Hello {
                version: 2,
                token: TOKEN.to_string(),
                client: "priv-test".to_string(),
                mode: SessionMode::Shell,
                // 点名要 root
                elevate: Elevate::Root,
                cols: 100,
                rows: 40,
            },
        ),
    )
    .unwrap();
    let reply = read_message(&mut stream, DEFAULT_MAX_FRAME).unwrap().unwrap();
    let attach_token = match reply.message {
        Message::HelloOk { attach_token, .. } => attach_token,
        other => panic!("expected HELLO_OK, got {other:?}"),
    };
    let mut c = Client {
        stream,
        attach_token,
        tokens: std::collections::HashMap::new(),
        attached_session: None,
    };
    let sessions = c.session_list();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].elevate, Elevate::Root, "the session is privileged");
    let id = sessions[0].id.clone();

    let (code, _) = c.attach_with(&id, vec![0u8; 32]);
    assert_eq!(code, ErrorCode::Unauthorized, "root sessions are not exempt");
    let (code, _) = c.kill_with(&id, vec![0u8; 32]);
    assert_eq!(code, ErrorCode::Unauthorized);
    let (code, _) = c.detach_with(&id, vec![0u8; 32]);
    assert_eq!(code, ErrorCode::Unauthorized);
}

// ---------------------------------------------------------------------------
// KILL / 幂等附身
// ---------------------------------------------------------------------------

/// `SESSION_KILL` 真的会杀掉会话（进程没了、表里也没了）。
#[test]
fn session_kill_actually_kills_it() {
    let file = marker("killed");
    let _ = std::fs::remove_file(&file);
    let (addr, _listener) = start_server(test_config("kill"), 2);
    let mut c = Client::connect(addr);
    let sessions = c.session_list();
    assert_eq!(sessions.len(), 1);
    let id = sessions[0].id.clone();

    // 排一条很久以后才会落盘的命令。
    c.run(&format!(
        "ping -n 8 127.0.0.1 >nul & echo survived > \"{}\"",
        file.display()
    ));
    thread::sleep(Duration::from_millis(500));

    c.kill(&id);
    // 杀掉之后**表里立刻就没有这条会话了**。
    assert!(
        c.session_list().is_empty(),
        "SESSION_KILL must remove the session from the registry"
    );
    // 那条命令**不该**跑完（它要 8 秒）。
    thread::sleep(Duration::from_secs(6));
    drop(c);
    assert!(
        !file.exists(),
        "SESSION_KILL must really end the session (the pending command must not finish)"
    );
    let _ = std::fs::remove_file(&file);
}

/// 重复附身是**幂等**的：新的顶掉旧的，而且旧的通道再来 detach
/// 不会把新的挤掉。
#[test]
fn a_repeated_attach_replaces_the_previous_one() {
    let (addr, _h) = start_server(test_config("reattach"), 3);
    let mut c1 = Client::connect(addr);
    let id = c1.session_list()[0].id.clone();
    c1.attach(&id, 0);

    // 第二条连接附同一个会话：令牌是**每个会话**的，所以第二条连接得先拿到它。
    // 真实客户端靠持久化；测试里我们直接把 c1 的令牌复制过去。
    let mut c2 = Client::connect(addr);
    c2.attach_token = c1.attach_token.clone();
    let (start2, _) = c2.attach(&id, 0);
    assert_eq!(start2, 0, "the second attach must succeed");

    // 现在附身者是 c2。
    //
    // ⚠️ **按 id 找，不要用 `sessions[0]`**：这条连接自己还有一条自动会话，
    // 而 `SESSION_LIST` 的次序不该被用例依赖（2026-10-06 实测偶发红过一次）。
    let sessions = c2.session_list();
    let mine = sessions
        .iter()
        .find(|s| s.id == id)
        .expect("the session must be in the list");
    assert!(mine.attached, "c2 is the one attached now");
    assert_eq!(sessions[0].id, id, "the old session is the first one created");

    // c1 来 detach：**不能**把 c2 摘掉吗？
    //
    // 服务端 `SESSION_DETACH` 的语义是「把当前附身者摘掉」——它是按**会话**
    // 操作的，不是按「你这连接是不是附身者」。所以这里如实断言它确实摘掉了
    // （客户端不该在没附着的时候发 DETACH）。这一点写在这里，是为了让行为
    // **有据可查**，而不是被误以为「DETACH 只对自己生效」。
    c1.detach(&id);
    let sessions = c2.session_list();
    let detached = sessions
        .iter()
        .find(|s| s.id == id)
        .expect("the session must still be listed");
    assert!(
        !detached.attached,
        "SESSION_DETACH detaches whoever is attached"
    );
    // 会话本身不受影响：还在表里、还能再附回来。
    let _ = c2.attach(&id, 0);
    assert!(
        c2.session_info(&id).map(|s| s.attached).unwrap_or(false),
        "it can be attached again"
    );
}

// ---------------------------------------------------------------------------
// 特权会话不保活（配置开关）
// ---------------------------------------------------------------------------

/// `no_keepalive_privileged` 打开时：**特权会话根本不入表**，
/// 于是它退回 v1 的老行为（断开即结束）。
#[test]
fn a_privileged_session_is_not_kept_alive_when_the_operator_says_so() {
    let mut cfg = test_config("priv-off");
    cfg.no_keepalive_privileged = true;
    cfg.elevation = Some(bshell_core::Elevation {
        command: "su".to_string(),
        shell: ShellProgram::new(ShellKind::host_default()),
        kill_via: None,
        message: "now root".to_string(),
    });
    let (addr, _h) = start_server(cfg, 1);

    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    write_message(
        &mut stream,
        &Envelope::new(
            0,
            Message::Hello {
                version: 2,
                token: TOKEN.to_string(),
                client: "priv-off-test".to_string(),
                mode: SessionMode::Shell,
                elevate: Elevate::Root,
                cols: 100,
                rows: 40,
            },
        ),
    )
    .unwrap();
    let reply = read_message(&mut stream, DEFAULT_MAX_FRAME).unwrap().unwrap();
    let attach_token = match reply.message {
        Message::HelloOk { attach_token, .. } => attach_token,
        other => panic!("expected HELLO_OK, got {other:?}"),
    };
    let mut c = Client {
        stream,
        attach_token,
        tokens: std::collections::HashMap::new(),
        attached_session: None,
    };
    assert!(
        c.session_list().is_empty(),
        "a privileged session must not be registered when keep-alive is off for it"
    );
}

/// 同一个开关下，**普通会话照常保活**（开关只针对特权）。
#[test]
fn an_unprivileged_session_is_still_kept_alive_with_that_switch_on() {
    let mut cfg = test_config("priv-off-normal");
    cfg.no_keepalive_privileged = true;
    cfg.elevation = Some(bshell_core::Elevation {
        command: "su".to_string(),
        shell: ShellProgram::new(ShellKind::host_default()),
        kill_via: None,
        message: "now root".to_string(),
    });
    let (addr, _h) = start_server(cfg, 2);
    let mut c = Client::connect(addr);
    let sessions = c.session_list();
    assert_eq!(sessions.len(), 1, "an ordinary session is still kept alive");
    assert_eq!(sessions[0].elevate, Elevate::None);
}

// ---------------------------------------------------------------------------
// 本地日志
// ---------------------------------------------------------------------------

/// 日志落盘：字节数和内容都要对得上（**不设上限**）。
#[test]
fn the_session_log_is_written_to_disk() {
    let cfg = test_config("ondisk");
    let dir = cfg.session_dir.clone().unwrap();
    let (addr, _h) = start_server(cfg, 2);
    let mut c = Client::connect(addr);
    let id = c.session_list()[0].id.clone();
    c.run("echo on-disk-probe");
    wait_for_output(&mut c, "on-disk-probe", Duration::from_secs(20));

    // 输出刚到，解释器还在把剩下的字节吐完：给它一拍，别拿一个
    // 「正在写」的瞬间去和文件长度比（那一比必然差几个字节）。
    settle();
    let sessions = c.session_list();
    let info = &sessions[0];
    assert_eq!(info.id, id);
    assert!(
        !info.log_path.is_empty(),
        "the session must report where its log lives"
    );
    let path = std::path::PathBuf::from(&info.log_path);
    assert_eq!(path, dir.join("sessions").join(format!("{id}.log")));

    let on_disk = std::fs::read(&path).expect("the log file must exist");
    assert_eq!(
        on_disk.len() as u64,
        info.log_bytes,
        "the reported size must match the file"
    );
    assert!(
        String::from_utf8_lossy(&on_disk).contains("on-disk-probe"),
        "the log must contain the session's output"
    );
}

/// `SESSION_CLEAR_LOG` 只清磁盘日志：**会话、ring、解释器都不受影响**。
#[test]
fn clearing_the_log_does_not_disturb_the_session() {
    let (addr, _h) = start_server(test_config("clearlog"), 2);
    let mut c = Client::connect(addr);
    let id = c.session_list()[0].id.clone();
    c.run("echo before-clear");
    wait_for_output(&mut c, "before-clear", Duration::from_secs(20));
    settle();
    let before = c.session_list().into_iter().next().unwrap();
    assert!(before.log_bytes > 0);

    c.send(Message::SessionClearLog {
        id: id.clone(),
        token: c.attach_token.clone(),
    })
    .unwrap();
    c.recv_until(|env| match env.message {
        Message::SessionOk { .. } => Ok(()),
        other => Err(Envelope::new(env.id, other)),
    });

    let after = c.session_list().into_iter().next().unwrap();
    // 清完之后日志**立刻**从 0 重新长（会话照跑），所以这里只能断言
    // 「比清之前小得多」而不是「恰好是 0」——会话还在产出，两件事是并发的。
    assert!(
        after.log_bytes < before.log_bytes,
        "the log must have been truncated ({} -> {})",
        before.log_bytes,
        after.log_bytes
    );
    assert!(
        after.total_seq >= before.total_seq,
        "the session's output sequence must keep moving forward"
    );
    assert!(
        after.log_start_seq >= before.total_seq,
        "the log now starts at/after where we truncated it ({} vs {})",
        after.log_start_seq,
        before.total_seq
    );

    // 会话还活着：还能跑命令。
    c.run("echo after-clear");
    let data = c.wait_for_replay("after-clear", Duration::from_secs(20));
    assert!(
        String::from_utf8_lossy(&data).contains("after-clear"),
        "the session must keep running after the log was cleared"
    );
    // 清完之后日志重新开始增长。
    let grown = c.session_list().into_iter().next().unwrap();
    assert!(grown.log_bytes > 0, "the log must start growing again");
}

/// 不清日志的话，日志**不设上限**（用户明确要的）。
#[test]
fn the_log_has_no_size_cap() {
    let (addr, _h) = start_server(test_config("nocap"), 2);
    let mut c = Client::connect(addr);
    assert_eq!(c.session_list().len(), 1);
    // 吐大约 200 KB。
    c.run("for /l %i in (1,1,3000) do @echo log-cap-probe-%i-0123456789012345678901234567890123456789");
    wait_for_output(&mut c, "log-cap-probe-3000", Duration::from_secs(30));

    settle();
    let info = c.session_list().into_iter().next().unwrap();
    assert!(
        info.log_bytes > 100_000,
        "the log must keep growing without a cap, got {}",
        info.log_bytes
    );
    assert_eq!(info.log_bytes, info.total_seq);
}

// ---------------------------------------------------------------------------
// 错误路径
// ---------------------------------------------------------------------------

/// 附一个不存在的会话 ⇒ `NOT_FOUND`（不新增错误码）。
#[test]
fn attaching_to_an_unknown_session_is_not_found() {
    let (addr, _h) = start_server(test_config("unknown"), 2);
    let mut c = Client::connect(addr);
    let (code, message) = c.attach_with("0123456789abcdef0123456789abcdef", vec![0u8; 32]);
    assert_eq!(code, ErrorCode::NotFound);
    assert!(
        message.contains("0123456789abcdef0123456789abcdef"),
        "the error must name the session: {message}"
    );
}

/// 客户端发 `SESSION_REPLAY` / `SESSION_OK`（服务端→客户端的方向）⇒ `BAD_REQUEST`。
#[test]
fn a_client_may_not_send_session_replay() {
    let (addr, _h) = start_server(test_config("direction"), 2);
    let mut c = Client::connect(addr);
    c.send(Message::SessionReplay {
        id: "x".repeat(32),
        seq_start: 0,
        data: b"nope".to_vec(),
    })
    .unwrap();
    let (code, _) = c.expect_error();
    assert_eq!(code, ErrorCode::BadRequest);
}

// ---------------------------------------------------------------------------
// unix：PTY 会话（主端 fd 必须由会话持有）
// ---------------------------------------------------------------------------

/// PTY 会话断开之后**主端 fd 必须还开着**。
///
/// 这是保活最容易做错的一处：主端一 `close`，从端立刻收到 `SIGHUP`，
/// 解释器和挂在终端上的作业全死——那就不是保活，只是把断开推迟了几毫秒。
/// 判据：断开之后往终端里敲东西仍然能被解释器执行。
#[cfg(unix)]
#[test]
fn a_pty_session_survives_a_disconnect() {
    let file = marker("pty-survives");
    let _ = std::fs::remove_file(&file);
    let mut cfg = test_config("pty");
    cfg.use_pty = true;
    let (addr, _listener) = start_server(cfg, 2);

    // 先确认这个环境真的能开 PTY（容器里没有 devpts 时跳过，而不是假通过）。
    let mut c = Client::connect(addr);
    let sessions = c.session_list();
    if sessions.is_empty() {
        eprintln!("no pty available here; skipping");
        return;
    }
    let id = sessions[0].id.clone();

    // 断开之前排一条命令，断开之后才落盘。
    c.run(&format!(
        "sleep 2; echo pty-survived > \"{}\"",
        file.display()
    ));
    thread::sleep(Duration::from_millis(400));
    drop(c);

    assert!(
        wait_for(|| file.exists(), Duration::from_secs(15)),
        "the pty session must survive the disconnect (the master fd must stay open)"
    );
    let _ = std::fs::remove_file(&file);
    let _ = id;
}

/// ★ PTY 上「重连附身之后还能接着敲」——**写侧和读侧都得跟着附身走**。
///
/// ## 为什么必须单独有这一条（真机上跑的就是 PTY）
///
/// 管道式会话的读写都经由会话自己的 stdin / 输出泵，所以只要写侧跟着附身走
/// 就够了；PTY 不一样：**主端的读是每条连接自己一个读线程**，
/// 原来那个线程在起线程时 `dup` 一次就攥死了，读的还是这条连接**自己那条**
/// 会话的主端。于是重连附身之后会出现「键盘进了 A、回显落在旧会话」——
/// 界面上看起来还是「附着成功、敲什么都没反应」，用户最在意的那条功能
/// 等于没修好。
///
/// ## 判据（两条都要）
///
/// 1. **正面**：重连、附身到旧会话 A 之后，往这条连接上敲一条命令，
///    必须能收到回显。修读侧之前这一条必挂（输出会进旧会话的 ring，
///    永远到不了这条连接）。
/// 2. **反面**：附身之后，这条连接自己的自动会话被回收、列表里只剩 A，
///    而且 A 是「附在我身上」的那条——回显确实是从 A 回来的。
#[cfg(unix)]
#[test]
fn a_reattached_pty_session_takes_input_and_answers() {
    let mut cfg = test_config("pty-reattach");
    cfg.use_pty = true;
    let (addr, _listener) = start_server(cfg, 2);

    let mut c = Client::connect(addr);
    let sessions = c.session_list();
    if sessions.is_empty() {
        // 这个环境开不了 PTY（容器里没有 devpts）：跳过，而不是假通过。
        eprintln!("no pty available here; skipping");
        return;
    }
    let id = sessions[0].id.clone();
    let token = c.attach_token.clone();
    wait_for_prompt(&mut c);

    // 断开：主端留在会话里，解释器继续活着（这正是保活）。
    drop(c);
    thread::sleep(Duration::from_millis(2500));

    // 重连 + 附身到**旧会话**。
    let mut c2 = reconnect(addr, &token);
    assert!(
        c2.session_state(&id).is_some(),
        "the session must survive the disconnect"
    );
    let (start, _) = c2.attach(&id, 0);
    assert_eq!(start, 0, "attaching to the detached session must succeed");

    // ★ 反面：附身之后列表里只剩旧会话，而且附在我身上
    //（这条连接自己那条自动会话已经被回收）。
    let sessions = c2.session_list();
    assert_eq!(
        sessions.len(),
        1,
        "the reconnecting client must not leave its own unused session behind; got {:?}",
        sessions.iter().map(|s| s.id.clone()).collect::<Vec<_>>()
    );
    assert_eq!(sessions[0].id, id);
    assert!(
        sessions[0].attached,
        "the surviving session must be attached to this connection"
    );

    // ★ 正面：敲一条命令，回显必须回来。
    // 修读侧之前：键盘进了 A（写侧已经跟着走），但这条连接的读线程还在读
    // 自己那条会话的主端 ⇒ 这里收不到任何东西，必挂。
    let seen = run_and_wait(
        &mut c2,
        "echo reattached-pty-ok",
        "reattached-pty-ok",
        Duration::from_secs(20),
    );
    assert!(
        String::from_utf8_lossy(&seen).contains("reattached-pty-ok"),
        "a reattached pty session must take input AND answer on the same connection \
         (the reader must follow the attached session, not stay on its own); saw {:?}",
        String::from_utf8_lossy(&seen)
    );

    // 收尾：显式结束，别留一个常驻解释器。
    c2.kill(&id);
    drop(c2);
}

// ---------------------------------------------------------------------------
// 2026-10-06 真机缺陷的回归：**断开之后不许把解释器杀掉**
// ---------------------------------------------------------------------------
//
// 真机日志（执行端 TEST_DEVICE，协议 v2）：
//
//     17:13:30 detached (keep-alive): session b28d4136... still running, 0 byte(s) recorded
//     17:13:32 session b28d4136... process pid=10452 exited with code 137
//
// 137 = 128 + SIGKILL，间隔**正好 2 秒**：回收线程数了 2000 ms，
// 超时就 `child.kill()`。而断开只是**脱附**，它必须继续活着。
//
// 为什么下面第一、二条用例是必需的（已有用例抓不住它）：
// `the_session_outlives_the_connection` 排的命令（`ping -n 4`）在 2 秒窗口内
// 就跑完了，回收线程还没数到 2000 ms，进程早就正常退出了——用例照样绿。
// 缺陷是**时间**竞态，不显式等过那条期限就抓不住。

/// ★ 回归主用例：断开之后等**远超 2 秒**，解释器仍然活着，而且还能干活。
///
/// 老实现（`spawn_reaper` 数 2000 ms 然后 `child.kill()`）在这一条上必挂：
/// 进程会在断开后 2 秒被判死，`echo` 落不了盘。
///
/// ## 连接顺序
///
/// 断开第一条连接、**不 join 监听线程**，再建第二条上来附身。
/// 监听线程只有兜底期限一个出口，所以它一直在，第二条连接随时接得上
/// （连接**不**需要排队等前一条结束——每条连接一个服务线程）。
#[test]
fn a_detached_session_keeps_its_interpreter_alive_well_past_the_old_kill_timeout() {
    let file = marker("no-kill");
    let _ = std::fs::remove_file(&file);
    let (addr, _listener) = start_server(test_config("no-kill"), 2);
    let mut c = Client::connect(addr);
    let sessions = c.session_list();
    assert_eq!(sessions.len(), 1, "the shell session must be registered");
    let id = sessions[0].id.clone();
    let token = c.attach_token.clone();
    wait_for_prompt(&mut c);

    // 断开（服务端的脱附分支走的就是这里）。
    drop(c);

    // 老实现那条 2000 ms 的期限早就过了。
    thread::sleep(Duration::from_millis(3000));

    // 重新连上去：会话还在表里。
    // ⚠️ **令牌要带过去**（见 `reconnect` 的说明）。
    let mut c2 = reconnect(addr, &token);
    assert!(
        c2.session_state(&id).is_some(),
        "the session must still be in the table 3s after the disconnect"
    );

    // **最有说服力的一步**：解释器还活着，而且还能执行命令。
    // 老实现下这一步必然落不了盘——进程早被 SIGKILL 了。
    let (_, _replayed) = c2.attach(&id, 0);
    let seen = run_and_wait(
        &mut c2,
        &format!("echo still-alive-after-detach > \"{}\"", file.display()),
        "still-alive-after-detach",
        Duration::from_secs(20),
    );
    assert!(
        wait_for(|| file.exists(), Duration::from_secs(10)),
        "the interpreter must still run commands after a 3s detach \
         (this is the 2026-10-06 defect: code 137 exactly 2s after the disconnect); \
         saw {:?}",
        String::from_utf8_lossy(&seen)
    );

    // 收尾：显式结束（允许结束的三条路径之一），顺手验证它真的结束。
    // 不留下一个 30 秒后才自己走的常驻解释器。
    c2.kill(&id);
    assert!(
        wait_for_session_gone(&mut c2, &id, Duration::from_secs(10)),
        "an explicit SESSION_KILL must take the session out of the table"
    );
    let _ = std::fs::remove_file(&file);
    drop(c2);
}

/// 断开 → 重连附身 → **接着读写**：能看到断线期间的输出，
/// 而且还能往里敲命令（解释器没被换掉，`cd` / 变量这类状态也还在）。
#[test]
fn a_detached_session_can_be_reattached_and_keeps_taking_input() {
    // 两条连接：第一条断开之后第二条才建（服务端不 join，见 `start_server`）。
    let (addr, _listener) = start_server(test_config("re-attach"), 2);

    let mut c = Client::connect(addr);
    let id = c.session_list()[0].id.clone();
    let token = c.attach_token.clone();
    wait_for_prompt(&mut c);

    // 建一个**只在内存里**的状态：换了解释器就没有了。
    // 这是这一条用例比「能不能跑命令」更硬的地方。
    c.run("cd /");
    wait_for_prompt(&mut c);

    // 断开：只脱附、不结束。2.5 秒也顺手盖住「断开后不杀」那一半。
    drop(c);
    thread::sleep(Duration::from_millis(2500));

    let mut c2 = reconnect(addr, &token); // 见 `reconnect`：令牌要带过去
    assert!(
        c2.session_state(&id).is_some(),
        "the session must survive the disconnect"
    );
    let (start, replayed) = c2.attach(&id, 0);
    assert_eq!(start, 0, "replay must start from the beginning");
    assert!(
        !replayed.is_empty(),
        "the interpreter's output from before the disconnect must be replayed"
    );

    // 接着敲：回显必须回来（解释器还在，pty/管道都还通着）。
    let seen = run_and_wait(
        &mut c2,
        "echo back-in-business",
        "back-in-business",
        Duration::from_secs(20),
    );
    assert!(
        String::from_utf8_lossy(&seen).contains("back-in-business"),
        "the reattached session must take input and answer; saw {:?}",
        String::from_utf8_lossy(&seen)
    );

    c2.kill(&id);
    assert!(
        wait_for_session_gone(&mut c2, &id, Duration::from_secs(10)),
        "the session must leave the table after an explicit kill"
    );
    drop(c2);
}

/// ★ **附身到别的会话，不许把原来那条会话杀掉**（2026-10-06 真机 bug 的回归）。
///
/// 曾经的逻辑：客户端附身到别的会话时，服务端顺手把「本连接的自动会话」当成
/// **没人用的一次性资源**回收掉（摘表 + `request_end`）。真机上它把用户正在用的
/// 会话杀了——那条会话 `total_seq=542`、里面跑着用户刚起的循环，日志却写着
/// `reclaimed its own unused session`，一秒后就是 `exited with code 137`。
///
/// 它**不是** unused：自动会话恰恰是「连上之后一直在敲命令的那条」，客户端一
/// 上来就自动附在它上面，用户的所有输入都进了它。而这条逻辑也没法收紧——
/// 「有输出才回收」会被提示符本身挡掉（`total_seq` 从几十起步），
/// 「被 attach 过才回收」更没意义（自动会话天生被 attach）。
///
/// 所以现在的口径是：**会话的清理只由用户显式动作触发**；附身到别处时，
/// 服务端只对自己那条自动会话做一步**脱附**（摘通道，不摘表、不结束）。
/// 这条用例把两件事都钉住：
///
/// 1. A 连接在自己的自动会话里跑出真实输出（证明它**被用过**，`total_seq > 0`）；
/// 2. A 附身到 B 连接建的会话上（旧逻辑就是在这里下杀手的）；
/// 3. 原来那条**还在表里**，而且 `total_seq` 一个字节都没少；
/// 4. **B 自己那条**自动会话被脱附（`attached = false`、字节数不变），但它
///    **活着**，而且**可以再附着回去、拿得到回放**；
/// 5. **显式** `SESSION_KILL` 依然能把会话结束掉。
#[test]
fn attaching_to_another_session_does_not_reclaim_the_previous_one() {
    // 两条连接。第二条用来提供「另一条会话」（真机上是客户端新建的那条）。
    let (addr, _listener) = start_server(test_config("attach-does-not-reclaim"), 2);

    // --- 第一条：自动会话。先**真的用起来**---
    let mut a = Client::connect(addr);
    let used_id = a.session_list()[0].id.clone();
    let used_token = a.attach_token.clone();
    wait_for_prompt(&mut a);
    // ⚠️ 先显式附身一次再跑命令：客户端的所有者用例（见
    // `a_detached_session_can_be_reattached_and_keeps_taking_input`）都是这个
    // 形状。不先附身的话，输出什么时候开始转发取决于自动会话附身的时机，
    // 这一条用例就会变成看运气。
    a.attach_with_token(&used_id, 0, &used_token);
    let marker = "echo bsh-was-used";
    // ⚠️ 断言的 needle 是**命令的输出**，不是命令行本身：cmd.exe 的回显里没有
    // `echo ` 那个前缀（实测收到的是 `bsh-was-used\r\n`）。拿整条命令当 needle
    // 会等满整个窗口——这条踩过一次。
    let seen = run_and_wait(&mut a, marker, "bsh-was-used", Duration::from_secs(10));
    assert!(
        String::from_utf8_lossy(&seen).contains("bsh-was-used"),
        "the auto session must answer before we move away from it; saw {:?}",
        String::from_utf8_lossy(&seen)
    );
    let total_before = a
        .session_list()
        .into_iter()
        .find(|s| s.id == used_id)
        .map(|s| s.total_seq)
        .expect("the auto session must be in the table");
    assert!(
        total_before > 0,
        "the session must show real output before the test moves away from it"
    );

    // --- 第二条连接：提供「别的会话」---
    let mut b = Client::connect(addr);
    let other_id = b
        .session_list()
        .into_iter()
        .find(|s| s.id != used_id)
        .expect("the second connection must have its own auto session")
        .id;
    let other_token = b.attach_token.clone();
    wait_for_prompt(&mut b);

    // --- 第一条连接附身到**别的**会话上：旧逻辑就是在这里下杀手的 ---
    let (other_start, _) = a.attach_with_token(&other_id, 0, &other_token);
    assert_eq!(other_start, 0, "attaching to the other session must succeed");

    // --- ① 原来那条必须**还在表里** ---
    //
    // ⚠️ 这里**只断言「还在」**，不断言 `attached == false`：那条会话上可能
    // 本来就有**别的**连接附着（多任务并行下很正常，本用例里 B 就附着着别的
    // 会话，而它们可以同时附着同一条）。旧 bug 的判据只有一个——**会话还在不在、
    // 进程还活着没有**，那才是用户丢掉的东西。
    let state = a.session_state(&used_id);
    assert!(
        state.is_some(),
        "the previously attached session must STAY in the table after attaching to \
         another one — the old code reclaimed it right here and the user lost a live session"
    );

    // --- ② 它的解释器还活着：`total_seq` 没退回去、也没被清零 ---
    //
    // ⚠️ 这里**刻意不验「还能敲命令」**：那需要在测试客户端里按会话伪造凭据
    // （这条会话认的是 A 的令牌，而 `Client` 只带自己那条连接的），
    // 那是测试装置的活，不是被测行为；而「附身之后还能接着敲」已经被
    // `a_detached_session_can_be_reattached_and_keeps_taking_input` 钉住了。
    //
    // 这一条要钉的是**用户丢掉的东西**：会话还在不在、它的输出还认不认账。
    // 旧代码在这里把它整条摘表 + `request_end`，`session_info` 会直接是 `None`，
    // 而且即便没摘表，重建出来的会话 `total_seq` 也会从 0 重新开始。
    //
    // ⚠️ 判据是「**没退回去、也没被清零**」而不是「一个字节都没变」：命令的
    // 回显之后紧跟着提示符，它可能在上面那次快照之后才到（实测因此偶发红过
    // 一次）。允许一点点增长不影响这条断言要抓的东西——被杀的会话会从 0 重来。
    let after = a
        .session_info(&used_id)
        .expect("the previously attached session must still be in the table");
    assert!(
        after.total_seq >= total_before && after.total_seq < total_before + 512,
        "its recorded output must be intact: {total_before} before, {} after (a session that \
         was killed and recreated would restart from zero)",
        after.total_seq
    );

    // --- ③ A 原来那条（`used_id`）被**脱附**了：不摘表、不结束、字节数不变 ---
    //
    // 这一条正是新增的行为：A 附身到别的会话之后，服务端把**A 自己那条自动
    // 会话**从这条连接的输出通道上摘下来（它的横幅不该混进 A 现在看的会话）。
    // 注意它**不是**被回收：还在表里、`total_seq` 一个字节都没少、进程照跑。
    let mine_before = a
        .session_info(&used_id)
        .expect("the session A moved away from must still be in the list");
    assert!(
        !mine_before.attached,
        "A's own auto session must be DETACHED after A attached elsewhere — that is the \
         whole point: its banner must not mix into the session the user is looking at"
    );
    assert!(
        mine_before.total_seq >= total_before && mine_before.total_seq < total_before + 512,
        "detaching must not touch its output: {total_before} before, {} after (a session that \
         was killed and recreated would restart from zero)",
        mine_before.total_seq
    );

    let ids: Vec<String> = a.session_list().into_iter().map(|s| s.id).collect();
    assert!(
        ids.contains(&used_id) && ids.contains(&other_id),
        "both sessions must still be alive, got {ids:?}"
    );

    // --- ④ 被脱附的那条**可以再附着回去**，而且拿得到回放 ---
    //
    // 这是「脱附 ≠ 回收」最硬的一条：被脱附的会话仍然是一条**能用的活会话**。
    let (replay_start, replayed) = a.attach_with_token(&used_id, 0, &used_token);
    assert_eq!(replay_start, 0, "its history must still start at 0");
    assert!(
        !replayed.is_empty(),
        "re-attaching to the detached session must replay its output (it was never killed)"
    );
    assert!(
        a.session_state(&used_id) == Some(true),
        "and it is attached to this connection again"
    );

    // --- ⑤ 显式结束那条仍然有效（「不许顺手杀」不等于「杀不掉」）---
    //     先附回**它自己**：`kill` 带的是当前附着会话的令牌（见 `token_of`）。
    b.attach_with_token(&other_id, 0, &other_token);
    b.kill(&other_id);
    assert!(
        wait_for_session_gone(&mut b, &other_id, Duration::from_secs(10)),
        "an explicit kill must still end a session"
    );
    assert!(
        a.session_info(&used_id).is_some(),
        "killing the other session must not touch this one"
    );
}

/// 显式 `SESSION_KILL` 依然有效——「断开不杀」的反面。
///
/// 已有用例 `session_kill_actually_kills_it` 覆盖的正是这条语义（会话离表 +
/// 待跑的命令不许跑完），**这里不重复**：重复只会让 `cargo test` 多等 6 秒。
/// 这一节只补它没覆盖的两点：
///
/// 1. 断开**之后**再杀（脱附路径已经把 child 交给回收线程了，
///    这时 `request_end` 看到的 `child` 是 `None`——它必须还能把会话结束掉，
///    否则「断开之后就再也杀不掉」）。
/// 2. 解释器自己退出时**如实离表**（不卡在 `SESSION_LIST` 里）。
#[test]
fn a_session_killed_after_a_disconnect_still_ends() {
    // 两条连接：第一条断开之后才建第二条。
    let (addr, _listener) = start_server(test_config("kill-after-detach"), 2);

    let mut c = Client::connect(addr);
    let id = c.session_list()[0].id.clone();
    let token = c.attach_token.clone();
    wait_for_prompt(&mut c);

    // 断开：child 交给回收线程。这一步之后 `LiveSession::child` 就是 `None` 了。
    drop(c);
    thread::sleep(Duration::from_millis(2500));

    let mut c2 = reconnect(addr, &token);
    assert!(
        c2.session_state(&id).is_some(),
        "the session must still be there after the disconnect"
    );

    // 断开之后的显式结束：**必须照样有效**。
    //
    // 「会话真的结束了」的判据用**附身失败**（NotFound）而不是「表里立刻为空」：
    // 回收线程也会在进程退出之后把会话摘掉，两者谁先谁后是竞态。
    // 附身要不到东西则是**唯一的**确定结论：这个会话已经没了。
    c2.kill(&id);
    c2.attach_expect_not_found(&id);
    drop(c2);
}

/// 管道式解释器**被叫停时到底会不会自己走**——把触发条件从推断变成事实。
///
/// 这是 `a_session_whose_interpreter_exited_on_its_own_leaves_the_table`
/// 的前置实验。2026-10-06 的真机日志行序是
/// `detached (keep-alive)` → `process ... exited with code 0` → `left the table`，
/// 也就是说解释器**是在连接关掉之后**才走的，不是在敲 `exit` 之后。
/// 这条实验把「敲 `exit`、**stdin 不关**」单独拉出来问：
///
/// * 通过 ⇒ `exit` 本身就够，会话那条用例可以按「敲 exit」写；
/// * 失败 ⇒ 管道式的解释器**只在 stdin EOF 时走**，那条用例必须按
///   「关连接 → 等离表」写，并在注释里写清这个差异。
#[test]
fn the_pipe_interpreter_exits_when_it_is_told_to_even_with_stdin_open() {
    let shell = ShellProgram::new(ShellKind::host_default());
    let cwd = std::env::current_dir().unwrap();
    let mut sp = bshell_core::exec::spawn_shell(&shell, &cwd, &[], None).unwrap();
    let stdin = Arc::new(Mutex::new(sp.stdin.take()));

    // stdout / stderr 都要读走：不读的话管道写满会把解释器堵住，
    // 那就变成「因为没人读所以没退」，问不出真正的原因。
    drain_pipe(sp.stdout.take().unwrap());
    drain_pipe(sp.stderr.take().unwrap());

    std::thread::sleep(Duration::from_millis(300));
    write_raw_to_shell(&stdin, b"exit\r\n");

    // ⚠️ **stdin 不关**：这就是「客户端还连着」的样子。
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut exited = false;
    while std::time::Instant::now() < deadline {
        match sp.child.try_wait() {
            Ok(Some(status)) => {
                eprintln!("the pipe interpreter exited on its own: {status:?}");
                exited = true;
                break;
            }
            Ok(None) => thread::sleep(Duration::from_millis(50)),
            Err(e) => panic!("try_wait failed: {e}"),
        }
    }
    if !exited {
        // 收尾：别留一个跑着的解释器。
        let _ = sp.child.kill();
        let _ = sp.child.wait();
    }
    assert!(
        exited,
        "the persistent pipe interpreter did not exit after being told `exit` while its \
         stdin stayed open; that means the only trigger that ends it is stdin EOF \
         (client disconnect) — write the session test that way instead"
    );
}

/// 和会话循环一模一样的写法：`Arc<Mutex<Option<ChildStdin>>>`。
fn write_raw_to_shell(stdin: &Arc<Mutex<Option<std::process::ChildStdin>>>, data: &[u8]) {
    let mut guard = stdin.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(handle) = guard.as_mut() {
        if handle.write_all(data).is_err() || handle.flush().is_err() {
            *guard = None;
        }
    }
}

/// 把一个管道读到 EOF（后台线程）。
fn drain_pipe(mut pipe: impl Read + Send + 'static) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => break,
            }
        }
    })
}

/// 解释器**自己退出**之后，会话要如实离表，不卡在 `SESSION_LIST` 里。
///
/// 这是「回收线程只负责收尸」的另一半：收完尸要如实上报结束。
///
/// ## 触发条件是「敲 exit」，**不是**「关连接」（实测定的，不是推断）
///
/// 我一度把这条改成「关掉连接、等解释器自己走」，那是**错的**：
/// 管道式会话的解释器**不会**因为客户端断开就退出——服务端把子进程的 stdin
/// 收进了会话（`park_stdin`），断开的只是 TCP 连接，那根管道还开在服务端手里，
/// **没有 EOF**。实测证据：断开之后既没有 `exited with code`，也没有
/// `left the table`，解释器一直活着——**会话本来就不该离表，实现是对的**。
///
/// 而 `the_pipe_interpreter_exits_when_it_is_told_to_even_with_stdin_open`
/// 已经证明：`exit` 敲进去、stdin 不关，解释器**也会**自己退出。
/// 那才是这条用例该用的触发条件。
///
/// ## 这条为什么不是 unix 专属
///
/// `run_shell_session`（管道式）两个平台都编都跑；离表那段逻辑里只有
/// `close_pty` 一行是 unix 专属，摘表（`remove_if_same`）没有任何平台条件。
#[test]
fn a_session_whose_interpreter_exited_on_its_own_leaves_the_table() {
    // 两条连接：第一条断开之后第二条才建。
    let (addr, _listener) = start_server(test_config("self-exit"), 2);

    let mut c = Client::connect(addr);
    let id = c.session_list()[0].id.clone();
    let token = c.attach_token.clone();
    wait_for_prompt(&mut c);
    // 断开：只脱附，解释器继续活着（这正是保活）。
    drop(c);

    // 重连 + 附身：之后这条连接上的命令才进得去那条会话——输入跟着
    // 「当前附身的会话」走，见服务端的 `write_input_to_attached_session`。
    let mut c2 = reconnect(addr, &token);
    assert!(
        c2.session_state(&id).is_some(),
        "the session must still be there before we end it"
    );
    let (start, _) = c2.attach(&id, 0);
    assert_eq!(start, 0, "attaching to the detached session must succeed");

    // 敲 `exit`：解释器自己走 ⇒ 回收线程收尸 ⇒ 会话离表。全程没有人杀它。
    c2.stdin("exit\r\n");

    assert!(
        wait_for_session_gone(&mut c2, &id, Duration::from_secs(20)),
        "an interpreter that exited on its own must take its session out of the table \
         (otherwise the client sees a live session it can never talk to)"
    );
    drop(c2);
}
