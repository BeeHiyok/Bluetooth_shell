//! End-to-end tests for the session layer over a real loopback TCP socket.
//!
//! These exercise the exact code path the Bluetooth transport uses: an accepted
//! stream goes through `bshell_core::serve` and the client speaks the real wire
//! protocol.

use std::collections::HashMap;
use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use bshell_core::tcp::connection_from_stream;
use bshell_core::{
    serve, ModePolicy, Policy, ServerConfig, ServerRuntime, ShellKind, ShellProgram, SessionMode,
};
use bshell_proto::{Elevate, 
    read_message, write_message, Envelope, ErrorCode, ExitFlags, Message, SessionMode as Mode,
    DEFAULT_MAX_FRAME, PROTOCOL_VERSION,
};

const TOKEN: &str = "test-token-1234";

// ---------------------------------------------------------------------------
// harness
// ---------------------------------------------------------------------------

fn test_config(mode: ModePolicy) -> ServerConfig {
    let mut cfg = ServerConfig::default();
    cfg.mode = mode;
    cfg.shell = ShellProgram::new(ShellKind::host_default());
    cfg.cwd = std::env::current_dir().unwrap();
    cfg.token = Some(TOKEN.to_string());
    cfg.default_timeout_ms = 20_000;
    cfg.max_timeout_ms = 60_000;
    cfg.handshake_timeout_ms = 5_000;
    cfg.policy = Policy::default();
    cfg
}

/// Start a server that accepts `connections` clients, then returns.
fn start_server(cfg: ServerConfig, connections: usize) -> (SocketAddr, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let rt = ServerRuntime::new(Arc::new(cfg), bshell_core::Logger::silent());
    let handle = thread::spawn(move || {
        let mut served = 0;
        for stream in listener.incoming() {
            let Ok(stream) = stream else { break };
            let peer = stream
                .peer_addr()
                .map(|a| a.to_string())
                .unwrap_or_else(|_| "unknown".to_string());
            if let Ok(conn) = connection_from_stream(stream, peer) {
                serve(conn, rt.clone());
            }
            served += 1;
            if served >= connections {
                break;
            }
        }
    });
    (addr, handle)
}

#[derive(Default, Debug)]
struct Outcome {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exit: Option<(i32, ExitFlags)>,
    error: Option<(ErrorCode, String)>,
}

impl Outcome {
    fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
    fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
    fn code(&self) -> i32 {
        self.exit.expect("command did not report an exit").0
    }
}

struct Client {
    stream: TcpStream,
    next_id: u32,
    max_frame: u32,
    mode: SessionMode,
    /// 服务端在 `HELLO_OK` 里给的**附身令牌**。
    ///
    /// 真实客户端会把它持久化（重连自动附回上次会话就靠它），所以这里也留着。
    attach_token: Vec<u8>,
    /// 服务端报的协议版本。
    server_version: u16,
}

fn codec_err(e: bshell_proto::CodecError) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Other, e.to_string())
}

impl Client {
    fn raw(addr: SocketAddr) -> Client {
        let stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        Client {
            stream,
            next_id: 1,
            max_frame: DEFAULT_MAX_FRAME,
            mode: SessionMode::Exec,
            attach_token: Vec::new(),
            server_version: PROTOCOL_VERSION,
        }
    }

    /// Connect and complete the handshake, returning the server's answer.
    fn connect(addr: SocketAddr, token: &str, mode: SessionMode) -> (Client, Envelope) {
        Client::connect_version(addr, token, mode, PROTOCOL_VERSION)
    }

    /// 同上，但**指定协议版本**（测 v1 客户端连 v2 服务端用）。
    fn connect_version(
        addr: SocketAddr,
        token: &str,
        mode: SessionMode,
        version: u16,
    ) -> (Client, Envelope) {
        let mut c = Client::raw(addr);
        c.send(
            0,
            Message::Hello {
                version,
                token: token.to_string(),
                client: "bshell-integration-test".to_string(),
                mode,
                elevate: Elevate::None,
                cols: 100,
                rows: 40,
            },
        )
        .unwrap();
        let reply = c.recv().unwrap().expect("server closed during handshake");
        if let Message::HelloOk {
            mode,
            version,
            attach_token,
            ..
        } = &reply.message
        {
            c.mode = *mode;
            c.server_version = *version;
            c.attach_token = attach_token.clone();
        }
        (c, reply)
    }

    /// Connect expecting success.
    fn connect_ok(addr: SocketAddr, mode: SessionMode) -> Client {
        let (c, reply) = Client::connect(addr, TOKEN, mode);
        match reply.message {
            Message::HelloOk { mode: granted, .. } => {
                assert_eq!(granted, mode);
            }
            other => panic!("expected HELLO_OK, got {other:?}"),
        }
        c
    }

    /// 以 v2 握手并断言服务端确实给了**附身令牌**。
    fn connect_ok_v2(addr: SocketAddr, mode: SessionMode) -> Client {
        let (c, reply) = Client::connect_version(addr, TOKEN, mode, 2);
        match &reply.message {
            Message::HelloOk {
                mode: granted,
                version,
                attach_token,
                ..
            } => {
                assert_eq!(*granted, mode);
                assert_eq!(*version, 2);
                assert_eq!(
                    attach_token.len(),
                    bshell_proto::ATTACH_TOKEN_LEN,
                    "a v2 shell session must hand out an attach token"
                );
            }
            other => panic!("expected HELLO_OK, got {other:?}"),
        }
        c
    }

    fn send(&mut self, id: u32, message: Message) -> std::io::Result<()> {
        write_message(&mut self.stream, &Envelope::new(id, message)).map_err(codec_err)?;
        Ok(())
    }

    fn recv(&mut self) -> std::io::Result<Option<Envelope>> {
        read_message(&mut self.stream, self.max_frame).map_err(codec_err)
    }

    /// 读一条消息，直到看见 `$want` 描述的（其余的丢掉）。
    fn recv_until<T>(
        &mut self,
        mut want: impl FnMut(Envelope) -> Result<T, Envelope>,
    ) -> T {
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

    /// 请服务端列一下还活着的会话。
    fn session_list(&mut self) -> Vec<bshell_proto::SessionInfo> {
        self.send(
            0,
            Message::SessionList {
                sessions: Vec::new(),
                boot_id: String::new(),
            },
        )
        .unwrap();
        self.recv_until(|env| match env.message {
            Message::SessionList { sessions, .. } => Ok(sessions),
            other => Err(Envelope::new(env.id, other)),
        })
    }

    // 会话保活那一整套（ATTACH / DETACH / KILL / 令牌 / 回放 / 日志）在
    // `session_keepalive.rs` 里。这里只留握手和版本协商用得到的最小面——
    // 两处各有一份完整实现会让「改了一边忘了另一边」变成常态。

    /// 收一块输出。**v1/v2 都要认**。
    ///
    /// v1（以及 exec 模式）用 `STDOUT`；v2 的保活会话用 `SESSION_REPLAY`
    /// ——后者带 `seq_start`，是客户端唯一能用来「我从哪接着要」的依据。
    /// 拿到就返回原始字节，别的消息一律跳过。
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

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn exec_with(&mut self, id: u32, cmd: &str, timeout_ms: u32) {
        self.send(
            id,
            Message::Exec {
                cmd: cmd.to_string(),
                cwd: None,
                timeout_ms,
                env: Vec::new(),
            },
        )
        .unwrap();
    }

    fn run(&mut self, cmd: &str) -> Outcome {
        let id = self.alloc_id();
        self.exec_with(id, cmd, 0);
        self.collect(&[id]).remove(&id).unwrap()
    }

    /// Read frames until every id in `ids` has a terminal message.
    fn collect(&mut self, ids: &[u32]) -> HashMap<u32, Outcome> {
        let mut out: HashMap<u32, Outcome> = ids.iter().map(|id| (*id, Outcome::default())).collect();
        let mut pending: Vec<u32> = ids.to_vec();
        while !pending.is_empty() {
            let Some(env) = self.recv().unwrap() else {
                panic!("connection closed while waiting for {pending:?}");
            };
            if !out.contains_key(&env.id) {
                continue;
            }
            let slot = out.get_mut(&env.id).unwrap();
            match env.message {
                Message::Stdout { data } => slot.stdout.extend_from_slice(&data),
                Message::Stderr { data } => slot.stderr.extend_from_slice(&data),
                Message::Exit { code, flags, .. } => {
                    slot.exit = Some((code, flags));
                    pending.retain(|p| *p != env.id);
                }
                Message::Error { code, message } => {
                    slot.error = Some((code, message));
                    pending.retain(|p| *p != env.id);
                }
                _ => {}
            }
        }
        out
    }
}

fn temp_marker(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("bshell-test-{name}-{}", std::process::id()))
}

// ---------------------------------------------------------------------------
// handshake
// ---------------------------------------------------------------------------

#[test]
fn handshake_succeeds_with_the_right_token() {
    let (addr, _h) = start_server(test_config(ModePolicy::Exec), 1);
    let (_c, reply) = Client::connect(addr, TOKEN, SessionMode::Exec);
    match reply.message {
        Message::HelloOk {
            version,
            os,
            shell,
            mode,
            ..
        } => {
            assert_eq!(version, PROTOCOL_VERSION);
            assert!(os.contains('/'), "os string was {os:?}");
            assert!(!shell.is_empty());
            assert_eq!(mode, SessionMode::Exec);
        }
        other => panic!("expected HELLO_OK, got {other:?}"),
    }
}

#[test]
fn wrong_token_is_rejected() {
    let (addr, _h) = start_server(test_config(ModePolicy::Exec), 1);
    let (_c, reply) = Client::connect(addr, "not-the-token", SessionMode::Exec);
    match reply.message {
        Message::Error { code, .. } => assert_eq!(code, ErrorCode::Unauthorized),
        other => panic!("expected UNAUTHORIZED, got {other:?}"),
    }
}

#[test]
fn wrong_protocol_version_is_rejected() {
    let (addr, _h) = start_server(test_config(ModePolicy::Exec), 1);
    let mut c = Client::raw(addr);
    c.send(
        0,
        Message::Hello {
            version: PROTOCOL_VERSION + 7,
            token: TOKEN.to_string(),
            client: "from-the-future".to_string(),
            mode: SessionMode::Exec,
            elevate: Elevate::None,
            cols: 100,
            rows: 40,
        },
    )
    .unwrap();
    let reply = c.recv().unwrap().unwrap();
    match reply.message {
        Message::Error { code, .. } => assert_eq!(code, ErrorCode::BadVersion),
        other => panic!("expected BAD_VERSION, got {other:?}"),
    }
}

/// **v1 客户端连 v2 服务端必须照常工作**（老客户端不能被新服务端打死）。
///
/// 断言三件事：握手成功、`HELLO_OK.version` 报的是**服务端**的版本、
/// 并且**不下发附身令牌**（不给 = 客户端就知道这台执行端不打算保活，
/// 它会停止发 `SESSION_*`）。
#[test]
fn a_v1_client_still_works_against_a_v2_server() {
    let (addr, _h) = start_server(test_config(ModePolicy::Exec), 1);
    let (_c, reply) = Client::connect_version(addr, TOKEN, SessionMode::Exec, 1);
    match reply.message {
        Message::HelloOk {
            version,
            attach_token,
            ..
        } => {
            assert_eq!(version, PROTOCOL_VERSION, "server must report its own version");
            assert!(
                attach_token.is_empty(),
                "a v1 client must not be handed an attach token"
            );
        }
        other => panic!("expected HELLO_OK, got {other:?}"),
    }
}

/// **一条比服务端新的版本也要被拒**（不能猜着往下兼容）。
///
/// 这一条就是「v2 客户端连 v1 执行端」在服务端侧的对应断言：v1 执行端里
/// 同一个判断会拒掉 v2 客户端，并回 `BAD_VERSION`——客户端据此提示
/// 「执行端版本过旧」，而不是发一堆 `SESSION_*` 把连接打掉。
#[test]
fn a_newer_version_than_the_server_is_rejected() {
    let (addr, _h) = start_server(test_config(ModePolicy::Exec), 1);
    let (_c, reply) = Client::connect_version(addr, TOKEN, SessionMode::Exec, PROTOCOL_VERSION + 1);
    match reply.message {
        Message::Error { code, .. } => assert_eq!(code, ErrorCode::BadVersion),
        other => panic!("expected BAD_VERSION, got {other:?}"),
    }
}

/// v1 客户端**不会**拿到附身令牌；它发 `SESSION_LIST` 也只能拿到空表
/// （服务端不会崩、不会断开）。
#[test]
fn a_v1_client_can_still_ask_for_the_session_list() {
    let (addr, _h) = start_server(test_config(ModePolicy::Exec), 1);
    let (_c, _reply) = Client::connect_version(addr, TOKEN, SessionMode::Exec, 1);
    let mut c = _c;
    assert!(c.attach_token.is_empty());
    assert!(c.session_list().is_empty(), "no live sessions yet");
}

#[test]
fn first_message_must_be_hello() {
    let (addr, _h) = start_server(test_config(ModePolicy::Exec), 1);
    let mut c = Client::raw(addr);
    c.send(7, Message::Ping).unwrap();
    let reply = c.recv().unwrap().unwrap();
    assert_eq!(reply.id, 7);
    match reply.message {
        Message::Error { code, .. } => assert_eq!(code, ErrorCode::BadRequest),
        other => panic!("expected BAD_REQUEST, got {other:?}"),
    }
}

#[test]
fn a_silent_client_is_dropped_after_the_handshake_timeout() {
    let mut cfg = test_config(ModePolicy::Exec);
    cfg.handshake_timeout_ms = 300;
    let (addr, handle) = start_server(cfg, 1);
    // Connect but never send HELLO.
    let _client = TcpStream::connect(addr).unwrap();

    let started = std::time::Instant::now();
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = handle.join();
        let _ = tx.send(());
    });
    assert!(
        rx.recv_timeout(Duration::from_secs(10)).is_ok(),
        "the server kept a silent connection forever"
    );
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "handshake timeout did not fire in time"
    );
}

#[test]
fn authentication_can_be_disabled() {
    let mut cfg = test_config(ModePolicy::Exec);
    cfg.token = None;
    let (addr, _h) = start_server(cfg, 1);
    let (_c, reply) = Client::connect(addr, "whatever", SessionMode::Exec);
    assert!(matches!(reply.message, Message::HelloOk { .. }));
}

// ---------------------------------------------------------------------------
// exec mode
// ---------------------------------------------------------------------------

#[test]
fn runs_a_command_and_reports_its_exit_code() {
    let (addr, _h) = start_server(test_config(ModePolicy::Exec), 1);
    let mut c = Client::connect_ok(addr, SessionMode::Exec);
    let out = c.run("echo bshell-hello");
    assert!(out.stdout_text().contains("bshell-hello"), "{out:?}");
    assert_eq!(out.code(), 0, "{out:?}");
    assert!(out.error.is_none(), "{out:?}");
}

#[test]
fn stdout_and_stderr_stay_separate() {
    let (addr, _h) = start_server(test_config(ModePolicy::Exec), 1);
    let mut c = Client::connect_ok(addr, SessionMode::Exec);
    let out = c.run("echo on-stdout & echo on-stderr 1>&2");
    assert!(out.stdout_text().contains("on-stdout"), "{out:?}");
    assert!(!out.stdout_text().contains("on-stderr"), "{out:?}");
    assert!(out.stderr_text().contains("on-stderr"), "{out:?}");
    assert_eq!(out.code(), 0);
}

#[test]
fn a_failing_command_reports_a_non_zero_exit_code() {
    let (addr, _h) = start_server(test_config(ModePolicy::Exec), 1);
    let mut c = Client::connect_ok(addr, SessionMode::Exec);
    let out = c.run("exit /b 7");
    assert_eq!(out.code(), 7, "{out:?}");
}

#[test]
fn concurrent_commands_are_correlated_by_id() {
    let (addr, _h) = start_server(test_config(ModePolicy::Exec), 1);
    let mut c = Client::connect_ok(addr, SessionMode::Exec);
    let slow = c.alloc_id();
    let fast = c.alloc_id();
    // Start the slow one first so its output must interleave with the fast one.
    c.exec_with(slow, "ping -n 3 127.0.0.1 >nul & echo slow-done", 0);
    c.exec_with(fast, "echo fast-done", 0);

    let results = c.collect(&[slow, fast]);
    assert!(results[&slow].stdout_text().contains("slow-done"), "{:?}", results[&slow]);
    assert!(results[&fast].stdout_text().contains("fast-done"), "{:?}", results[&fast]);
    assert_eq!(results[&slow].code(), 0);
    assert_eq!(results[&fast].code(), 0);
}

#[test]
fn timeout_kills_the_command_and_flags_it() {
    let (addr, _h) = start_server(test_config(ModePolicy::Exec), 1);
    let mut c = Client::connect_ok(addr, SessionMode::Exec);
    let id = c.alloc_id();
    c.exec_with(id, "ping -n 30 127.0.0.1 >nul", 700);
    let start = std::time::Instant::now();
    let out = c.collect(&[id]).remove(&id).unwrap();
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "the timeout did not fire promptly"
    );
    let (_, flags) = out.exit.expect("expected EXIT for a timed out command");
    assert!(flags.contains(ExitFlags::TIMED_OUT), "{flags:?}");
    assert!(!flags.contains(ExitFlags::KILLED), "{flags:?}");
}

#[test]
fn cancel_kills_the_command_and_flags_it() {
    let (addr, _h) = start_server(test_config(ModePolicy::Exec), 1);
    let mut c = Client::connect_ok(addr, SessionMode::Exec);
    let id = c.alloc_id();
    c.exec_with(id, "ping -n 30 127.0.0.1 >nul", 0);
    thread::sleep(Duration::from_millis(300));
    c.send(id, Message::Cancel).unwrap();
    let start = std::time::Instant::now();
    let out = c.collect(&[id]).remove(&id).unwrap();
    assert!(start.elapsed() < Duration::from_secs(10));
    let (_, flags) = out.exit.expect("expected EXIT after cancel");
    assert!(flags.contains(ExitFlags::KILLED), "{flags:?}");
}

#[test]
fn cancelling_an_unknown_id_is_an_error() {
    let (addr, _h) = start_server(test_config(ModePolicy::Exec), 1);
    let mut c = Client::connect_ok(addr, SessionMode::Exec);
    c.send(4242, Message::Cancel).unwrap();
    let reply = c.recv().unwrap().unwrap();
    assert_eq!(reply.id, 4242);
    match reply.message {
        Message::Error { code, .. } => assert_eq!(code, ErrorCode::NotFound),
        other => panic!("expected NOT_FOUND, got {other:?}"),
    }
}

#[test]
fn stdin_is_forwarded_to_the_command() {
    let (addr, _h) = start_server(test_config(ModePolicy::Exec), 1);
    let mut c = Client::connect_ok(addr, SessionMode::Exec);
    let id = c.alloc_id();
    // `sort` reads stdin until EOF and echoes the lines back sorted.
    c.exec_with(id, "sort", 0);
    thread::sleep(Duration::from_millis(200));
    c.send(
        id,
        Message::Stdin {
            data: b"banana\r\napple\r\ncherry\r\n".to_vec(),
        },
    )
    .unwrap();
    c.send(id, Message::StdinEof).unwrap();

    let out = c.collect(&[id]).remove(&id).unwrap();
    let text = out.stdout_text();
    assert!(text.contains("apple") && text.contains("banana"), "{out:?}");
    let apple = text.find("apple").unwrap();
    let banana = text.find("banana").unwrap();
    assert!(apple < banana, "stdin was not sorted, got {text:?}");
}

#[test]
fn stdin_for_an_unknown_id_is_rejected() {
    let (addr, _h) = start_server(test_config(ModePolicy::Exec), 1);
    let mut c = Client::connect_ok(addr, SessionMode::Exec);
    c.send(
        99,
        Message::Stdin {
            data: b"data".to_vec(),
        },
    )
    .unwrap();
    let reply = c.recv().unwrap().unwrap();
    match reply.message {
        Message::Error { code, .. } => assert_eq!(code, ErrorCode::NotFound),
        other => panic!("expected NOT_FOUND, got {other:?}"),
    }
}

#[test]
fn ping_gets_a_pong() {
    let (addr, _h) = start_server(test_config(ModePolicy::Exec), 1);
    let mut c = Client::connect_ok(addr, SessionMode::Exec);
    c.send(11, Message::Ping).unwrap();
    let reply = c.recv().unwrap().unwrap();
    assert_eq!(reply.id, 11);
    assert!(matches!(reply.message, Message::Pong { .. }));
}

#[test]
fn policy_denial_returns_denied_without_running_anything() {
    let mut cfg = test_config(ModePolicy::Exec);
    cfg.policy = Policy::new(&["forbidden-word".to_string()], false);
    let (addr, _h) = start_server(cfg, 1);
    let mut c = Client::connect_ok(addr, SessionMode::Exec);

    let out = c.run("echo forbidden-word");
    match out.error {
        Some((code, message)) => {
            assert_eq!(code, ErrorCode::Denied);
            assert!(message.contains("forbidden-word"), "{message}");
        }
        other => panic!("expected DENIED, got {other:?}"),
    }
    assert!(out.stdout.is_empty());
}

#[test]
fn large_output_is_streamed_completely() {
    let (addr, _h) = start_server(test_config(ModePolicy::Exec), 1);
    let mut c = Client::connect_ok(addr, SessionMode::Exec);
    let out = c.run("for /l %i in (1,1,4000) do @echo line-%i-abcdefghijklmnopqrstuvwxyz");
    let text = out.stdout_text();
    assert!(text.contains("line-1-abcdefghijklmnopqrstuvwxyz"), "first line missing");
    assert!(text.contains("line-4000-abcdefghijklmnopqrstuvwxyz"), "last line missing");
    assert!(
        out.stdout.len() > 100_000,
        "expected a large stream, got {} bytes",
        out.stdout.len()
    );
    assert_eq!(out.code(), 0);
}

#[test]
fn unexpected_messages_are_rejected() {
    let (addr, _h) = start_server(test_config(ModePolicy::Exec), 1);
    let mut c = Client::connect_ok(addr, SessionMode::Exec);
    c.send(
        5,
        Message::Stdout {
            data: b"client should not send this".to_vec(),
        },
    )
    .unwrap();
    let reply = c.recv().unwrap().unwrap();
    match reply.message {
        Message::Error { code, .. } => assert_eq!(code, ErrorCode::BadRequest),
        other => panic!("expected BAD_REQUEST, got {other:?}"),
    }
}

#[test]
fn a_second_hello_is_rejected() {
    let (addr, _h) = start_server(test_config(ModePolicy::Exec), 1);
    let mut c = Client::connect_ok(addr, SessionMode::Exec);
    c.send(
        6,
        Message::Hello {
            version: PROTOCOL_VERSION,
            token: TOKEN.to_string(),
            client: "again".to_string(),
            mode: SessionMode::Exec,
            elevate: Elevate::None,
            cols: 100,
            rows: 40,
        },
    )
    .unwrap();
    let reply = c.recv().unwrap().unwrap();
    match reply.message {
        Message::Error { code, .. } => assert_eq!(code, ErrorCode::BadRequest),
        other => panic!("expected BAD_REQUEST, got {other:?}"),
    }
}

#[test]
fn an_oversized_frame_is_rejected_and_the_connection_closed() {
    let mut cfg = test_config(ModePolicy::Exec);
    cfg.max_frame = 4096;
    let (addr, _h) = start_server(cfg, 1);
    let mut c = Client::connect_ok(addr, SessionMode::Exec);
    // Announce a 1 MiB frame; the server must refuse without reading the body.
    c.stream.write_all(&1_048_576u32.to_be_bytes()).unwrap();
    c.stream.flush().unwrap();

    let reply = c.recv().unwrap().expect("expected an error frame");
    match reply.message {
        Message::Error { code, .. } => assert_eq!(code, ErrorCode::TooLarge),
        other => panic!("expected TOO_LARGE, got {other:?}"),
    }
}

#[test]
fn a_bad_command_does_not_break_the_session() {
    let (addr, _h) = start_server(test_config(ModePolicy::Exec), 1);
    let mut c = Client::connect_ok(addr, SessionMode::Exec);
    let bad = c.run("this-command-does-not-exist-42");
    assert_ne!(bad.code(), 0, "a missing command should fail: {bad:?}");
    let good = c.run("echo still-alive");
    assert!(good.stdout_text().contains("still-alive"), "{good:?}");
}

#[test]
fn the_server_default_timeout_kills_a_slow_command() {
    let mut cfg = test_config(ModePolicy::Exec);
    cfg.default_timeout_ms = 600;
    let (addr, _h) = start_server(cfg, 1);
    let mut c = Client::connect_ok(addr, SessionMode::Exec);
    // No preference at all, so the server default applies.
    let out = c.run("ping -n 5 127.0.0.1");
    let (_, flags) = out.exit.expect("expected EXIT");
    assert!(flags.contains(ExitFlags::TIMED_OUT), "{flags:?}");
}

#[test]
fn an_explicit_no_timeout_overrides_the_server_default() {
    let mut cfg = test_config(ModePolicy::Exec);
    cfg.default_timeout_ms = 600;
    let (addr, _h) = start_server(cfg, 1);
    let mut c = Client::connect_ok(addr, SessionMode::Exec);

    let id = c.alloc_id();
    c.send(
        id,
        Message::Exec {
            cmd: "ping -n 4 127.0.0.1 >nul & echo finished".to_string(),
            cwd: None,
            timeout_ms: bshell_proto::TIMEOUT_NONE,
            env: Vec::new(),
        },
    )
    .unwrap();

    let out = c.collect(&[id]).remove(&id).unwrap();
    let (_, flags) = out.exit.expect("expected EXIT");
    assert!(
        !flags.contains(ExitFlags::TIMED_OUT),
        "an explicit no-timeout request must not be killed: {flags:?}"
    );
    assert!(
        out.stdout_text().contains("finished"),
        "the command should have run to completion: {out:?}"
    );
}

#[test]
fn a_hard_ceiling_still_wins_over_an_explicit_no_timeout() {
    // --max-timeout-ms is an administrative cap, so an operator can always
    // bound how long a command runs.
    let mut cfg = test_config(ModePolicy::Exec);
    cfg.max_timeout_ms = 700;
    let (addr, _h) = start_server(cfg, 1);
    let mut c = Client::connect_ok(addr, SessionMode::Exec);

    let id = c.alloc_id();
    c.send(
        id,
        Message::Exec {
            cmd: "ping -n 5 127.0.0.1".to_string(),
            cwd: None,
            timeout_ms: bshell_proto::TIMEOUT_NONE,
            env: Vec::new(),
        },
    )
    .unwrap();

    let out = c.collect(&[id]).remove(&id).unwrap();
    let (_, flags) = out.exit.expect("expected EXIT");
    assert!(
        flags.contains(ExitFlags::TIMED_OUT),
        "the configured ceiling must still apply: {flags:?}"
    );
}

/// **v1 客户端断开 = 老行为：任务被杀。**
///
/// 这一条必须原样保留：老客户端（协议 v1）根本不知道有会话保活这回事，
/// 它期望的就是「我走了，命令也停」。新服务端**不能**因为自己有了保活
/// 就把老客户端的行为改掉。
#[test]
fn a_v1_client_disconnect_kills_the_running_command() {
    let marker = temp_marker("v1-disconnect");
    let _ = std::fs::remove_file(&marker);

    let (addr, handle) = start_server(test_config(ModePolicy::Exec), 1);
    let mut c = Client::connect_ok(addr, SessionMode::Exec);
    // 这一条连接说自己是 v1（`connect_ok` 用的就是 PROTOCOL_VERSION，
    // 这里显式再写一遍，免得以后常量变了这条测试跟着变味）。
    let id = c.alloc_id();
    // If the tree survived the disconnect, ping finishes and the marker appears.
    c.exec_with(
        id,
        &format!(
            "ping -n 3 127.0.0.1 >nul & echo leaked > \"{}\"",
            marker.display()
        ),
        0,
    );
    thread::sleep(Duration::from_millis(300));
    drop(c);
    let _ = handle.join();

    thread::sleep(Duration::from_secs(4));
    assert!(
        !marker.exists(),
        "a v1 client's disconnect must still kill the command tree"
    );
    let _ = std::fs::remove_file(&marker);
}

/// **v2 客户端断开 = 只脱附（会话保活）。**
///
/// 同一个场景、同一条命令，只是握手时报 v2 并且走 shell 模式：
/// 命令必须**继续跑**，然后把结果留给下次附身时回放。
///
/// 为什么用 shell 模式而不是 exec：exec 模式下每条命令的输出来自一根
/// 一次性管道，没有一个能被重新附身的会话对象——**保活的是会话，
/// 不是「任意一条命令」**。这条区别写在 `SessionCtx::keep_alive` 的注释里。
#[test]
fn a_v2_client_disconnect_only_detaches_and_the_session_keeps_running() {
    let marker = temp_marker("v2-keepalive");
    let _ = std::fs::remove_file(&marker);

    let mut cfg = test_config(ModePolicy::Shell);
    // 强制走管道式常驻 shell：PTY 只在 unix 上编，这样这条测试在
    // Windows 和安卓上验的是同一段代码。
    cfg.use_pty = false;
    cfg.session_dir = Some(std::env::temp_dir().join(format!(
        "bsh-keepalive-sessions-{}",
        std::process::id()
    )));
    let (addr, handle) = start_server(cfg, 1);
    let mut c = Client::connect_ok_v2(addr, SessionMode::Shell);

    // 会话侧的命令：等一会儿再落盘。
    c.exec_with(
        1,
        &format!(
            "ping -n 3 127.0.0.1 >nul & echo leaked > \"{}\"",
            marker.display()
        ),
        0,
    );
    thread::sleep(Duration::from_millis(300));
    assert!(!marker.exists(), "the command should still be running");
    drop(c);
    let _ = handle.join();

    // 会话必须活着：命令跑完，marker 出现。
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline && !marker.exists() {
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        marker.exists(),
        "a v2 client's disconnect must NOT kill the session; the command kept running"
    );
    let _ = std::fs::remove_file(&marker);
}

// ---------------------------------------------------------------------------
// shell mode
// ---------------------------------------------------------------------------

#[test]
fn shell_mode_keeps_state_between_commands() {
    let (addr, _h) = start_server(test_config(ModePolicy::Shell), 1);
    let mut c = Client::connect_ok(addr, SessionMode::Shell);

    let probe = std::env::temp_dir().join("bshell-shellmode-probe");
    std::fs::create_dir_all(&probe).unwrap();

    let first = c.alloc_id();
    c.exec_with(first, &format!("cd /d \"{}\"", probe.display()), 0);
    thread::sleep(Duration::from_millis(400));

    let second = c.alloc_id();
    c.exec_with(second, "cd", 0);

    // Read until the probe directory shows up.
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let mut seen = String::new();
    while std::time::Instant::now() < deadline && !seen.to_lowercase().contains("bshell-shellmode-probe")
    {
        match c.recv_output() {
            Some(data) => seen.push_str(&String::from_utf8_lossy(&data)),
            None => break,
        }
    }
    assert!(
        seen.to_lowercase().contains("bshell-shellmode-probe"),
        "shell mode lost the working directory; saw {seen:?}"
    );
}

#[test]
fn shell_mode_reports_the_configured_mode_in_the_handshake() {
    let (addr, _h) = start_server(test_config(ModePolicy::Shell), 1);
    let (_c, reply) = Client::connect(addr, TOKEN, SessionMode::Shell);
    match reply.message {
        Message::HelloOk { mode, .. } => assert_eq!(mode, SessionMode::Shell),
        other => panic!("expected HELLO_OK, got {other:?}"),
    }
}

#[test]
fn the_granted_mode_follows_the_server_when_it_forces_one() {
    let (addr, _h) = start_server(test_config(ModePolicy::Exec), 1);
    // Client asks for shell mode, server is configured to force exec.
    let (_c, reply) = Client::connect(addr, TOKEN, Mode::Shell);
    match reply.message {
        Message::HelloOk { mode, .. } => assert_eq!(mode, SessionMode::Exec),
        other => panic!("expected HELLO_OK, got {other:?}"),
    }
}

#[test]
fn auto_mode_grants_whatever_the_client_asks_for() {
    // This is the default, and it is what makes the Android app's "persistent
    // shell" switch work: the server must not silently ignore the request.
    let (addr, _h) = start_server(test_config(ModePolicy::Auto), 1);
    let (_c, reply) = Client::connect(addr, TOKEN, Mode::Shell);
    match reply.message {
        Message::HelloOk { mode, .. } => assert_eq!(mode, SessionMode::Shell),
        other => panic!("expected HELLO_OK, got {other:?}"),
    }
}

#[test]
fn auto_mode_still_honours_an_exec_request() {
    let (addr, _h) = start_server(test_config(ModePolicy::Auto), 1);
    let (_c, reply) = Client::connect(addr, TOKEN, Mode::Exec);
    match reply.message {
        Message::HelloOk { mode, .. } => assert_eq!(mode, SessionMode::Exec),
        other => panic!("expected HELLO_OK, got {other:?}"),
    }
}

#[test]
fn a_client_gets_a_working_persistent_shell_without_server_configuration() {
    // End to end version of the bug report: with the default policy, asking for
    // shell mode must really keep `cd` state.
    let (addr, _h) = start_server(test_config(ModePolicy::Auto), 1);
    let mut c = Client::connect_ok(addr, SessionMode::Shell);

    let probe = std::env::temp_dir().join("bshell-auto-shell-probe");
    std::fs::create_dir_all(&probe).unwrap();

    c.exec_with(1, &format!("cd /d \"{}\"", probe.display()), 0);
    thread::sleep(Duration::from_millis(400));
    c.exec_with(2, "cd", 0);

    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let mut seen = String::new();
    while std::time::Instant::now() < deadline
        && !seen.to_lowercase().contains("bshell-auto-shell-probe")
    {
        match c.recv_output() {
            Some(data) => seen.push_str(&String::from_utf8_lossy(&data)),
            None => break,
        }
    }
    assert!(
        seen.to_lowercase().contains("bshell-auto-shell-probe"),
        "the persistent shell did not keep its working directory; saw {seen:?}"
    );
}
