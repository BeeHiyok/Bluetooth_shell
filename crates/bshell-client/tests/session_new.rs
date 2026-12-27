//! `--new` 的端到端验收：拿一个**假执行端**当对端，跑真的 `bsh-client.exe`。
//!
//! 为什么要这一层（而不是等真执行端）：`--new` 这条路上有四个东西必须一起对
//! ——客户端发出去的消息形状、它怎么认那条应答、它拿**哪个令牌**去附身、
//! 以及失败时屏幕上是什么话。真执行端那几行一旦改错，这四件事里任何一件都
//! 会静静地不对（例如「新建成功但附不回去」）。假执行端把客户端这一段钉死，
//! 真执行端那边只要形状对得上就通。
//!
//! 这里**只**驱动客户端进程，不去调 core 的会话实现：假执行端就是一个
//! 手写的 TCP 对端 + `bshell-proto` 的编解码。

use std::io::Read;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use bshell_proto::{
    read_message, write_message, Elevate, Envelope, Message, SessionMode, DEFAULT_MAX_FRAME,
};

const TOKEN: &str = "12345678";
const CONN_TOKEN: [u8; 32] = [0xA1; 32];
const NEW_TOKEN: [u8; 32] = [0xB2; 32];
const NEW_ID: &str = "aaaaaaaaaaaabbbbccccddddeeeeffff";

fn codec_err(e: bshell_proto::CodecError) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Other, e.to_string())
}

fn recv(stream: &mut TcpStream) -> Option<Envelope> {
    read_message(stream, DEFAULT_MAX_FRAME)
        .map_err(codec_err)
        .ok()
        .flatten()
}

/// 假执行端：按脚本回答，并把「客户端实际发了什么」记下来给断言用。
struct Mock {
    addr: SocketAddr,
    seen: mpsc::Receiver<String>,
    _join: thread::JoinHandle<()>,
    _listener: TcpListener,
}

/// 脚本：`SESSION_NEW` 之后回什么。
enum Script {
    /// 正常：回 `SESSION_OK{id, attach_token=新令牌}` + `SESSION_INFO`。
    CreateOk,
    /// 执行端明确拒绝（身份拿不到）。
    Deny(String),
}

fn start_mock(script: Script) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let accept_listener = listener.try_clone().unwrap();
    let (tx, rx) = mpsc::channel::<String>();

    let join = thread::spawn(move || {
        let Ok((mut stream, _peer)) = accept_listener.accept() else {
            return;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(20)));

        // ---- 握手 ----
        let Some(hello) = recv(&mut stream) else { return };
        let Message::Hello { version, .. } = hello.message else {
            let _ = tx.send(format!("expected HELLO, got {}", hello.message.kind_name()));
            return;
        };
        let _ = tx.send(format!("hello version={version}"));
        let _ = write_message(
            &mut stream,
            &Envelope::new(
                hello.id,
                Message::HelloOk {
                    version: 2,
                    server: "mock-server".to_string(),
                    os: "windows/x86_64".to_string(),
                    mode: SessionMode::Shell,
                    cwd: "C:\\mock".to_string(),
                    shell: "cmd.exe".to_string(),
                    attach_token: CONN_TOKEN.to_vec(),
                },
            ),
        );

        // ---- 收请求 ----
        loop {
            let Some(env) = recv(&mut stream) else { return };
            match env.message {
                Message::SessionNew {
                    cols,
                    rows,
                    elevate,
                    open,
                } => {
                    // ★ 这一行就是「形状对不对」的判据：四个字段都要按协议读到。
                    //   `open` 是 2026-10-07 追加的（凭据可选）✓ 命令行客户端
                    //   固定发 0 = 要凭据 ✓。
                    let _ = tx.send(format!(
                        "session_new cols={cols} rows={rows} elevate={elevate} open={open}"
                    ));
                    match &script {
                        Script::CreateOk => {
                            let _ = write_message(
                                &mut stream,
                                &Envelope::new(
                                    env.id,
                                    Message::SessionOk {
                                        id: NEW_ID.to_string(),
                                        next_seq: 0,
                                        attached: false,
                                        attach_token: NEW_TOKEN.to_vec(),
                                        open: 0,
                                    },
                                ),
                            );
                            let _ = write_message(
                                &mut stream,
                                &Envelope::new(
                                    env.id,
                                    Message::SessionInfo {
                                        info: bshell_proto::SessionInfo {
                                            id: NEW_ID.to_string(),
                                            cols,
                                            rows,
                                            elevate: Elevate::from_u8(elevate)
                                                .unwrap_or_default(),
                                            ..Default::default()
                                        },
                                    },
                                ),
                            );
                        }
                        Script::Deny(why) => {
                            let _ = write_message(
                                &mut stream,
                                &Envelope::new(
                                    env.id,
                                    Message::Error {
                                        code: bshell_proto::ErrorCode::Denied,
                                        message: why.clone(),
                                    },
                                ),
                            );
                        }
                    }
                }
                Message::SessionAttach { id, token, .. } => {
                    // ★ 客户端必须拿**新会话自己的令牌**来附身。
                    let _ = tx.send(format!(
                        "attach id_ok={} token_is_new={} token_is_conn={}",
                        id == NEW_ID,
                        token == NEW_TOKEN,
                        token == CONN_TOKEN
                    ));
                    let _ = write_message(
                        &mut stream,
                        &Envelope::new(
                            env.id,
                            Message::SessionOk {
                                id: id.clone(),
                                next_seq: 0,
                                attached: true,
                                attach_token: Vec::new(),
                                open: 0,
                            },
                        ),
                    );
                    // 一条回放：证明客户端把新会话的输出显示出来了。
                    let _ = write_message(
                        &mut stream,
                        &Envelope::new(
                            env.id,
                            Message::SessionReplay {
                                id: id.clone(),
                                seq_start: 0,
                                data: b"NEW-SESSION-REPLAY-OK\r\n".to_vec(),
                            },
                        ),
                    );
                }
                Message::Bye { .. } => return,
                other => {
                    let _ = tx.send(format!("unexpected {}", other.kind_name()));
                }
            }
        }
    });

    Mock {
        addr,
        seen: rx,
        _join: join,
        _listener: listener,
    }
}

fn client_exe() -> std::path::PathBuf {
    // 集成测试的可执行文件在 target\<triple>\release\deps\ 下，客户端在上一层。
    let mut p = std::env::current_exe().expect("test exe path");
    p.pop(); // deps
    if p.ends_with("deps") {
        p.pop();
    }
    p.push("bsh-client.exe");
    p
}

/// 跑一次客户端，返回 `(退出码, 屏幕输出)`。
fn run_client(mock_addr: SocketAddr, state: &std::path::Path, extra: &[&str]) -> (i32, String) {
    let mut cmd = Command::new(client_exe());
    cmd.arg("--addr")
        .arg(mock_addr.to_string())
        .arg("--token")
        .arg(TOKEN)
        .arg("-m")
        .arg("shell")
        .arg("--state")
        .arg(state)
        .arg("--shell-wait-ms")
        .arg("1200");
    for a in extra {
        cmd.arg(a);
    }
    let mut child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn bsh-client");

    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let out_handle = thread::spawn(move || {
        let mut s = Vec::new();
        let mut r = stdout;
        let _ = r.read_to_end(&mut s);
        s
    });
    let err_handle = thread::spawn(move || {
        let mut s = Vec::new();
        let mut r = stderr;
        let _ = r.read_to_end(&mut s);
        s
    });
    let status = child.wait().expect("wait");
    let mut text = String::from_utf8_lossy(&out_handle.join().unwrap()).into_owned();
    text.push_str(&String::from_utf8_lossy(&err_handle.join().unwrap()));
    (status.code().unwrap_or(-1), text)
}

fn temp_state(tag: &str) -> std::path::PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("bsh-client-newtest-{tag}-{}.json", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

/// 正常路径：`--new --new-elevate shizuku --new-size 120x40`
/// ⇒ 发出去的形状对、拿**新令牌**附身、回放显示出来、退出码 0。
#[test]
fn new_creates_attaches_and_shows_the_new_session_output() {
    let mock = start_mock(Script::CreateOk);
    let state = temp_state("ok");
    let (code, screen) = run_client(
        mock.addr,
        &state,
        &["--new-elevate", "shizuku", "--new-size", "120x40"],
    );

    let mut seen = Vec::new();
    while let Ok(line) = mock.seen.recv_timeout(Duration::from_secs(2)) {
        seen.push(line);
    }
    let seen = seen.join("\n");

    assert!(
        seen.contains("session_new cols=120 rows=40 elevate=2"),
        "the request must carry cols/rows/elevate; saw:\n{seen}"
    );
    assert!(
        seen.contains("attach id_ok=true token_is_new=true token_is_conn=false"),
        "the client must attach with the NEW session's own token; saw:\n{seen}"
    );
    assert!(
        screen.contains("NEW-SESSION-REPLAY-OK"),
        "the new session's replay must reach the screen; screen:\n{screen}"
    );
    assert_eq!(code, 0, "a successful --new must exit 0; screen:\n{screen}");

    // 状态文件：own 与 last 都指向新会话，且带的是**新令牌**。
    let text = std::fs::read_to_string(&state).expect("state file must exist");
    let new_hex = bshell_core::attach_token_hex(&NEW_TOKEN);
    assert!(text.contains(NEW_ID), "state must point at the new session:\n{text}");
    assert_eq!(
        text.matches(new_hex.as_str()).count(),
        2,
        "both own and last must carry the new session's own token:\n{text}"
    );
    let _ = std::fs::remove_file(&state);
}

/// 失败路径：执行端拒绝 ⇒ 屏幕上一句人话（带执行端的原话）、退出码非 0、
/// 而且**没有**去附身、也没有杀掉任何东西。
#[test]
fn a_refused_new_session_reports_why_and_exits_non_zero() {
    let mock = start_mock(Script::Deny("no root identity on this host".into()));
    let state = temp_state("deny");
    let (code, screen) = run_client(mock.addr, &state, &["--new", "--new-elevate", "root"]);

    let mut seen = Vec::new();
    while let Ok(line) = mock.seen.recv_timeout(Duration::from_secs(2)) {
        seen.push(line);
    }
    let seen = seen.join("\n");

    assert!(
        seen.contains("session_new cols=0 rows=0 elevate=1"),
        "the request must still carry the asked-for identity; saw:\n{seen}"
    );
    assert!(
        !seen.contains("attach"),
        "a refused --new must not attach anywhere; saw:\n{seen}"
    );
    assert!(
        screen.contains("no root identity on this host"),
        "the execution end's own words must reach the user; screen:\n{screen}"
    );
    assert!(
        screen.contains("已有会话不受影响"),
        "the user must be told nothing else was disturbed; screen:\n{screen}"
    );
    assert_ne!(code, 0, "a refused --new must exit non-zero; screen:\n{screen}");
    let _ = std::fs::remove_file(&state);
}
