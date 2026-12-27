//! WiFi 通道：监听 TCP，每条连接一个线程跑一份完整协议。
//!
//! **多线程不是靠协议里加东西**。协议本身完全不知道并发这回事，它只是
//! 一条字节流上的一串帧；客户端想快就**多开几条连接**，服务端这边
//! 只要每条连接给一个线程就够了。传大文件时把文件切成 N 段、每段一条
//! 连接并行写（`FilePut` 里的 `offset` 就是为这个留的），这一层不用改。
//!
//! 蓝牙那条路走的是 Kotlin 的 `BluetoothServerSocket`（安卓没有 `AF_BTH`），
//! 所以这里只管 TCP。

use std::io;
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::session::{serve, ServerRuntime};
use crate::tcp::connection_from_stream;

/// 正在跑的 WiFi 监听器。丢掉它会自动停掉。
pub struct WifiListener {
    stop: Arc<AtomicBool>,
    local_addr: SocketAddr,
    live: Arc<AtomicUsize>,
    handle: Option<JoinHandle<()>>,
}

impl WifiListener {
    /// 在 `addr` 上开始监听。`addr` 用 `0.0.0.0:0` 可以让系统随便挑个端口。
    pub fn start(addr: &str, rt: Arc<ServerRuntime>) -> io::Result<WifiListener> {
        let listener = TcpListener::bind(addr)?;
        let local_addr = listener.local_addr()?;
        // 非阻塞 + 轮询：这样停止标志能被及时看到。
        // 阻塞在 accept 上的话，想停就只能去 connect 自己一下，很难看。
        listener.set_nonblocking(true)?;

        let stop = Arc::new(AtomicBool::new(false));
        let live = Arc::new(AtomicUsize::new(0));
        let thread_stop = stop.clone();
        let thread_live = live.clone();

        let handle = thread::Builder::new()
            .name("bsh-wifi-accept".into())
            .spawn(move || {
                while !thread_stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, peer)) => {
                            // 监听套接字是非阻塞的，但**能不能继承到 accept
                            // 出来的连接上各个平台不一样**（Linux 不继承、
                            // 有些 BSD 继承）。显式设回阻塞，别让会话循环
                            // 拿到一个非阻塞的流后到处 WouldBlock。
                            let _ = stream.set_nonblocking(false);

                            let rt = rt.clone();
                            let live = thread_live.clone();
                            let _ = thread::Builder::new()
                                .name(format!("bsh-wifi-{peer}"))
                                .spawn(move || {
                                    live.fetch_add(1, Ordering::Relaxed);
                                    if let Ok(conn) =
                                        connection_from_stream(stream, peer.to_string())
                                    {
                                        let _ = serve(conn, rt);
                                    }
                                    live.fetch_sub(1, Ordering::Relaxed);
                                });
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            // 轮询间隔**必须短**。
                            //
                            // 实测（4 MB / adb over USB）：1 线程 1138ms、
                            // 32 线程 4052ms——每多一条连接就多花约 94ms。
                            // 罪魁祸首就是这里的 40ms：非阻塞 accept 要等下一轮
                            // 才轮得到新连接，32 条连接光排队就白等一秒多。
                            //
                            // 2ms 约等于 500 次空轮询/秒，每次只是一个廉价系统调用，
                            // 换来的是连接几乎立刻被接住。
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => {
                            // 单个连接 accept 失败（比如对端刚连上就断了）
                            // 不该把整个监听器搞死，歇一下继续。
                            thread::sleep(Duration::from_millis(100));
                        }
                    }
                }
            })?;

        Ok(WifiListener {
            stop,
            local_addr,
            live,
            handle: Some(handle),
        })
    }

    /// 实际绑上的地址。端口传 0 时用它把系统挑的端口读出来。
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// 当前还活着的连接数。UI 上显示「N 条连接」用。
    pub fn live_connections(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }

    /// 主动停掉（析构时也会调）。
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for WifiListener {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bshell_proto::{
        read_message, write_message, Elevate, Envelope, Message, SessionMode, PROTOCOL_VERSION,
    };
    use std::io::Write;
    use std::net::TcpStream;

    fn runtime() -> Arc<ServerRuntime> {
        let mut cfg = crate::config::ServerConfig::default();
        cfg.token = Some("testtoken123".into());
        ServerRuntime::new(Arc::new(cfg), crate::logging::Logger::silent())
    }

    /// 走一遍握手，返回连接。
    fn handshake(addr: SocketAddr, mode: SessionMode) -> TcpStream {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_nodelay(true).unwrap();
        write_message(
            &mut s,
            &Envelope::new(
                1,
                Message::Hello {
                    version: PROTOCOL_VERSION,
                    token: "testtoken123".into(),
                    client: "wifi-test".into(),
                    mode,
                    elevate: Elevate::None,
                    // 测试里报一个真实尺寸，顺便覆盖 Hello 带尺寸这条路径。
                    cols: 100,
                    rows: 40,
                },
            ),
        )
        .unwrap();
        s.flush().unwrap();
        match read_message(&mut s, 1 << 20).unwrap().unwrap().message {
            Message::HelloOk { .. } => s,
            other => panic!("handshake failed: {other:?}"),
        }
    }

    #[test]
    fn listener_accepts_and_serves_a_session() {
        let mut l = WifiListener::start("127.0.0.1:0", runtime()).unwrap();
        let addr = l.local_addr();
        assert_ne!(addr.port(), 0, "端口 0 时要把系统挑的端口读回来");

        let mut s = handshake(addr, SessionMode::Exec);

        // 跑一条命令，确认整条链路是通的
        write_message(
            &mut s,
            &Envelope::new(
                2,
                Message::Exec {
                    cmd: "echo wifi-works".into(),
                    cwd: None,
                    timeout_ms: 5_000,
                    env: Vec::new(),
                },
            ),
        )
        .unwrap();
        s.flush().unwrap();

        let mut out = Vec::new();
        loop {
            let env = read_message(&mut s, 1 << 20).unwrap().unwrap();
            match env.message {
                Message::Stdout { data } => out.extend_from_slice(&data),
                Message::Exit { .. } => break,
                _ => {}
            }
        }
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("wifi-works"), "实际输出: {text:?}");
        l.stop();
    }

    /// **这条就是「多线程」的证明**：同时开 4 条连接，各自独立完成会话。
    #[test]
    fn several_connections_run_in_parallel() {
        let l = WifiListener::start("127.0.0.1:0", runtime()).unwrap();
        let addr = l.local_addr();

        let workers: Vec<_> = (0..4)
            .map(|i| {
                thread::spawn(move || {
                    let mut s = handshake(addr, SessionMode::Exec);
                    write_message(
                        &mut s,
                        &Envelope::new(
                            2,
                            Message::Exec {
                                cmd: format!("echo worker-{i}"),
                                cwd: None,
                                timeout_ms: 5_000,
                                env: Vec::new(),
                            },
                        ),
                    )
                    .unwrap();
                    s.flush().unwrap();
                    let mut out = Vec::new();
                    loop {
                        let env = read_message(&mut s, 1 << 20).unwrap().unwrap();
                        match env.message {
                            Message::Stdout { data } => out.extend_from_slice(&data),
                            Message::Exit { .. } => break,
                            _ => {}
                        }
                    }
                    String::from_utf8_lossy(&out).into_owned()
                })
            })
            .collect();

        for (i, w) in workers.into_iter().enumerate() {
            let text = w.join().unwrap();
            assert!(
                text.contains(&format!("worker-{i}")),
                "第 {i} 条连接拿到的输出串了: {text:?}"
            );
        }
    }

    #[test]
    fn stopping_frees_the_port() {
        let mut l = WifiListener::start("127.0.0.1:0", runtime()).unwrap();
        let addr = l.local_addr();
        l.stop();
        // 端口应该能立刻重新绑定（监听线程确实退出了）
        let again = TcpListener::bind(addr);
        assert!(again.is_ok(), "停止后端口仍然占着: {:?}", again.err());
    }
}
