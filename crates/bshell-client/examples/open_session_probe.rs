//! 一次性真机探针：**用一条全新的连接、不带任何令牌**去附一条会话。
//!
//! 验证目标（2026-10-07 用户要求「多会话不应该需要凭据才能连接，否则无法在
//! 多设备使用同一个会话」）：
//!   * 开放会话（`SESSION_NEW.open != 0`）⇒ 另一台设备/另一条连接**不带令牌**
//!     也能附上去 ✓
//!   * 普通会话 ⇒ 不带令牌**必须被拒** ✓（反向对照 ✓ 否则这次改动就是把
//!     所有会话都变成公开的 ✗）
//!
//! 跑法：cargo run -p bshell-client --example open_session_probe -- <addr> <token> <session-id>
//! 这个文件在验证完成后**保留**作记录（它说明"多设备共用"是怎么验的）。

use std::net::TcpStream;

use bshell_proto::{
    read_message, write_message, Envelope, Message, SessionMode, DEFAULT_MAX_FRAME,
    PROTOCOL_VERSION,
};

fn send(stream: &mut TcpStream, id: u32, msg: Message) {
    let env = Envelope::new(id, msg);
    if let Err(e) = write_message(stream, &env) {
        eprintln!("write failed: {e}");
    }
}

fn recv(stream: &mut TcpStream) -> Option<Message> {
    match read_message(stream, DEFAULT_MAX_FRAME) {
        // `None` = 对端关了连接（EOF）。
        Ok(Some(env)) => Some(env.message),
        Ok(None) => {
            eprintln!("peer closed the connection");
            None
        }
        Err(e) => {
            eprintln!("read failed: {e}");
            None
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 3 {
        eprintln!("usage: open_session_probe <addr> <token> <session-id>");
        std::process::exit(2);
    }
    let (addr, token, sid) = (&args[0], &args[1], &args[2]);

    let mut s = TcpStream::connect(addr).expect("connect");
    send(
        &mut s,
        1,
        Message::Hello {
            version: PROTOCOL_VERSION,
            token: token.clone(),
            client: "open-session-probe".into(),
            mode: SessionMode::Shell,
            elevate: bshell_proto::Elevate::None,
            cols: 80,
            rows: 24,
        },
    );
    let hello = recv(&mut s).expect("hello reply");
    println!("handshake: {}", hello.kind_name());

    // ★ 关键：**不带任何令牌**去附（空 token）✓
    send(
        &mut s,
        2,
        Message::SessionAttach {
            id: sid.clone(),
            from_seq: 0,
            token: Vec::new(),
        },
    );
    // ⚠️ 应答之前可能夹着若干条**通知**（`NET_INFO` 这类服务端主动发的）✗
    // 所以这里要**跳过它们**再等我们那条 `SESSION_OK` / `ERROR` ✓
    // （第一版没跳 ⇒ 直接读到 `NET_INFO` ⇒ 探针报 UNEXPECTED ✓ 教训 ✓）。
    for _ in 0..16 {
        match recv(&mut s).expect("attach reply") {
            Message::SessionOk { .. } => {
                println!("RESULT: ATTACHED-WITHOUT-TOKEN (this session is OPEN)");
                return;
            }
            Message::Error { code, message } => {
                println!("RESULT: REJECTED code={code:?} message={message}");
                return;
            }
            // 其它一律当通知跳过 ✓（打印出来便于核对到底夹了什么 ✓）。
            other => println!("(skipping notification: {})", other.kind_name()),
        }
    }
    println!("RESULT: NO-ANSWER (16 notifications and no attach reply)");
}
