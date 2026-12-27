//! WiFi 文件传输（多线程）。
//!
//! # 为什么不用 Kotlin 的 socket
//!
//! 蓝牙那条路 Kotlin 必须持有 socket（安卓没有 `AF_BTH`，只能用
//! `BluetoothServerSocket`），Rust 只能通过内存管道拿字节。**TCP 不一样**：
//! Rust 在安卓上能直接开 TCP。所以并行传输整个放在 Rust 里最干净——
//! N 条连接就是 N 个线程，每条各自跑一遍完整协议。
//!
//! # 并发正确性：那个「先截断」的坑
//!
//! 服务端收到 `offset == 0` 的 `FilePut` 会**截断**文件。并行时如果第 0 段
//! 那条连接动手比其他连接晚，已经写进去的数据会被清掉。
//!
//! 所以分两阶段，中间加**屏障**：
//!
//! 1. 每条连接先握手、发 `FilePut`、等服务端回 `FileOk`
//!    —— 截断就发生在这一步，此时还没有任何数据流过；
//! 2. 屏障放行，各线程才开始发 `FileData`。
//!
//! 这样「截断」一定早于「写数据」，和线程调度顺序无关。

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;

use bshell_proto::{Elevate, 
    read_message, write_message, Envelope, FileEntry, Message, SessionMode, DEFAULT_MAX_FRAME,
    PROTOCOL_VERSION,
};

/// 一次传输的数据块大小。
///
/// WiFi 上块大一点吞吐更好：64 KB 摊到包头上几乎可以忽略。
const CHUNK: usize = 64 * 1024;

/// 线程数上限。用户能选 1~64。
pub const MAX_THREADS: usize = 64;

/// 单条连接**最少**负责这么多字节。
///
/// 用户选的线程数是**上限**，不是硬性条数：每条连接都要一次 TCP 握手加
/// 一次 `FilePut` 往返，分到的数据还没握手开销大就纯亏。
/// 实测 4 MB 拆成 64 条反而比 1 条慢三倍，就是这个原因。
pub const MIN_CHUNK: u64 = 128 * 1024;

/// 传输进度。UI 轮询它来画进度条。
#[derive(Default)]
pub struct TransferState {
    pub total: AtomicU64,
    pub done: AtomicU64,
    pub running: AtomicBool,
    /// 用户按了取消。
    ///
    /// 传输是**在途**的：几十个连接可能正各自读着一块数据，直接掐断会留下
    /// 半截文件。所以取消是「打个标记，让每个 worker 在自己下一个检查点
    /// 收手」，而不是从外面强杀。
    pub cancel: AtomicBool,
    /// 失败原因，成功时是 None。
    pub error: Mutex<Option<String>>,
    /// 传输结束后的最终字节数。
    pub finished: AtomicU64,
}

impl TransferState {
    pub fn new(total: u64) -> Arc<TransferState> {
        let s = TransferState {
            total: AtomicU64::new(total),
            ..Default::default()
        };
        s.running.store(true, Ordering::Release);
        Arc::new(s)
    }

    /// 打包成一行给 JNI 读：`已传\t总数\t是否在跑\t错误`。
    pub fn encode(&self) -> String {
        let err = self
            .error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_default();
        format!(
            "{}\t{}\t{}\t{}",
            self.done.load(Ordering::Relaxed),
            self.total.load(Ordering::Relaxed),
            if self.running.load(Ordering::Acquire) { 1 } else { 0 },
            err
        )
    }
}

/// 把总长度切成若干段，返回每段的 `(起始偏移, 长度)`。
///
/// `threads` 是**上限**：实际条数还会按文件大小收一收（见 [`MIN_CHUNK`]），
/// 免得为了 200 KB 的文件去开 64 条连接、光握手就把时间花光。
///
/// 空文件会退化成一个长度 0 的段——还是要发一次 `FilePut`，
/// 否则服务端那边不会创建出这个空文件。
pub fn split_ranges(total: u64, threads: usize) -> Vec<(u64, u64)> {
    if total == 0 {
        return vec![(0, 0)];
    }
    // 按文件大小算出一个「值得开几条」的上限，再和用户要的取小。
    let worth = (total / MIN_CHUNK).max(1);
    let n = (threads.clamp(1, MAX_THREADS) as u64).min(worth);
    let per = total.div_ceil(n);
    let mut out = Vec::new();
    let mut start = 0u64;
    while start < total {
        let len = per.min(total - start);
        out.push((start, len));
        start += len;
    }
    out
}

/// 连上去并完成握手。
fn connect(host: &str, port: u16, token: &str) -> Result<TcpStream, String> {
    let addr = format!("{host}:{port}");
    let stream = TcpStream::connect(&addr).map_err(|e| format!("连不上 {addr}：{e}"))?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let mut s = stream;
    write_message(
        &mut s,
        &Envelope::new(
            0,
            Message::Hello {
                version: PROTOCOL_VERSION,
                token: token.to_string(),
                client: "bsh-android".to_string(),
                mode: SessionMode::Exec,
                // 传文件不需要提权：读写的就是接收目录，普通身份足够。
                elevate: Elevate::None,
                // 文件传输不建 PTY，终端尺寸无所谓——0 = 让服务端用配置。
                cols: 0,
                rows: 0,
            },
        ),
    )
    .map_err(|e| format!("握手写入失败：{e}"))?;
    s.flush().ok();
    match read_message(&mut s, DEFAULT_MAX_FRAME).map_err(|e| format!("握手读取失败：{e}"))? {
        Some(env) => match env.message {
            Message::HelloOk { .. } => Ok(s),
            Message::Error { code, message } => Err(format!("服务端拒绝：{code}: {message}")),
            other => Err(format!("握手回复意外：{}", other.kind_name())),
        },
        None => Err("握手途中连接断了".into()),
    }
}

/// 请取消一次传输。
///
/// 只是**打个标记**，不掐连接：worker 会在下一个检查点自己收手，
/// 这样已写出去的都是完整块。取消后 `start` 那边的 join 会正常返回
/// 一个 [`CANCELLED`] 错误，调用方据此区分「取消」和「失败」。
pub fn cancel(state: &TransferState) {
    state.cancel.store(true, Ordering::Release);
}

/// 用户主动取消时用的「错误」。调用方据此区分「失败」和「取消」——
/// 取消不是故障，不该弹红色报错。
pub const CANCELLED: &str = "已取消";

/// 等一条文件回复，跳过无关消息。
fn wait_file(s: &mut TcpStream) -> Result<Message, String> {
    loop {
        match read_message(s, DEFAULT_MAX_FRAME).map_err(|e| format!("读取失败：{e}"))? {
            Some(env) => match env.message {
                m @ (Message::FileOk { .. }
                | Message::FileData { .. }
                | Message::FileEnd
                | Message::FileListOk { .. }) => return Ok(m),
                Message::Error { code, message } => return Err(format!("{code}: {message}")),
                _ => continue,
            },
            None => return Err("传输途中连接断了".into()),
        }
    }
}

/// 列对端一个目录，返回 `(实际路径, 目录内容)`。
///
/// `path` 传空串表示「对端的接收目录」——界面第一次打开浏览器时用它，
/// 不用让用户先知道对端的工作目录在哪。
pub fn list(
    host: &str,
    port: u16,
    token: &str,
    path: &str,
) -> Result<(String, Vec<FileEntry>), String> {
    let mut s = connect(host, port, token)?;
    write_message(
        &mut s,
        &Envelope::new(
            1,
            Message::FileList {
                path: path.to_string(),
            },
        ),
    )
    .map_err(|e| format!("FileList 写入失败：{e}"))?;
    s.flush().ok();
    match wait_file(&mut s)? {
        Message::FileListOk { path, entries } => Ok((path, entries)),
        other => Err(format!("列目录失败：{}", other.kind_name())),
    }
}

/// 问对端某个文件现在多大（不存在就是 0）。
///
/// **断点续传的第一步。** 不能拿「自己上次发出去了多少」当依据：连接断掉时
/// 在途的那部分字节到底落盘没有，只有对端清楚；按自己记的数续传会跳过一段。
fn remote_size(host: &str, port: u16, token: &str, remote: &str) -> Result<u64, String> {
    let mut s = connect(host, port, token)?;
    write_message(
        &mut s,
        &Envelope::new(
            1,
            Message::FileStat {
                path: remote.to_string(),
            },
        ),
    )
    .map_err(|e| format!("FileStat 写入失败：{e}"))?;
    s.flush().ok();
    match wait_file(&mut s)? {
        Message::FileOk { size, .. } => Ok(size),
        other => Err(format!("查询文件大小失败：{}", other.kind_name())),
    }
}

/// 请对端在**它自己那边**复制或移动一个文件 / 目录。
///
/// 返回值是最终的落点路径。文件不离开对端——这正是它的价值。
pub fn copy(
    host: &str,
    port: u16,
    token: &str,
    from: &str,
    to: &str,
    move_it: bool,
) -> Result<String, String> {
    let mut s = connect(host, port, token)?;
    write_message(
        &mut s,
        &Envelope::new(
            1,
            Message::FileCopy {
                from: from.to_string(),
                to: to.to_string(),
                move_it,
            },
        ),
    )
    .map_err(|e| format!("FileCopy 写入失败：{e}"))?;
    s.flush().ok();
    match wait_file(&mut s)? {
        Message::FileOk { path, .. } => Ok(path),
        other => Err(format!("复制失败：{}", other.kind_name())),
    }
}

/// 多线程上传。
///
/// `threads` 会被夹到 1~64。实际用几条连接由文件大小决定——比文件还多的
/// 连接没有意义，只会白白多几次握手。
///
/// **自动断点续传**：如果对端已经有一份**比本地短**的同名文件，就认为上次
/// 传到一半断了，从那里接着传，不重头再来。
pub fn upload(
    host: &str,
    port: u16,
    token: &str,
    local: &Path,
    remote: &str,
    threads: usize,
    state: &Arc<TransferState>,
) -> Result<u64, String> {
    let total = fs::metadata(local).map_err(|e| format!("读不到 {local:?}：{e}"))?.len();
    state.total.store(total, Ordering::Relaxed);

    // 对端已经有这么多字节了（0 = 全新传）。
    let existing = remote_size(host, port, token, remote).unwrap_or(0);
    let resume_from = if existing > 0 && existing < total {
        existing
    } else {
        // 已经传完 / 对端那份比本地还长（换了个文件）：重头来。
        0
    };
    if resume_from > 0 {
        state.done.store(resume_from, Ordering::Relaxed);
    }

    // 切分**剩下**的那一段，再整体平移到文件的真实偏移上。
    let remaining = total - resume_from;
    let ranges: Vec<(u64, u64)> = split_ranges(remaining, threads)
        .into_iter()
        .map(|(start, len)| (start + resume_from, len))
        .collect();

    let barrier = Arc::new(Barrier::new(ranges.len()));
    let mut handles = Vec::new();

    for (index, (start, len)) in ranges.into_iter().enumerate() {
        let (host, port, token, remote) =
            (host.to_string(), port, token.to_string(), remote.to_string());
        let local = local.to_path_buf();
        let state = state.clone();
        let barrier = barrier.clone();
        let h = std::thread::Builder::new()
            .name(format!("bsh-up-{index}"))
            .spawn(move || -> Result<(), String> {
                let mut s = connect(&host, port, &token)?;

                // 阶段 1：只发 FilePut 并等 FileOk。offset == 0 的那条会截断
                // 文件——这正是我们要的，而且此时还没有数据流过。
                // 续传时所有分片的 offset 都 > 0，所以谁都不会截断，
                // 对端已经收下的那一段得以保留。
                write_message(
                    &mut s,
                    &Envelope::new(
                        1,
                        Message::FilePut {
                            path: remote.clone(),
                            size: total,
                            offset: start,
                        },
                    ),
                )
                .map_err(|e| format!("FilePut 写入失败：{e}"))?;
                s.flush().ok();
                match wait_file(&mut s)? {
                    Message::FileOk { .. } => {}
                    other => return Err(format!("开始传输被拒：{}", other.kind_name())),
                }

                // 屏障：所有连接都 FilePut 完了才放数据出去。
                barrier.wait();

                // 阶段 2：读自己那一段发过去。
                let mut file =
                    fs::File::open(&local).map_err(|e| format!("打不开 {local:?}：{e}"))?;
                file.seek(SeekFrom::Start(start))
                    .map_err(|e| format!("定位失败：{e}"))?;
                let mut left = len;
                let mut buf = vec![0u8; CHUNK];
                while left > 0 {
                    // 取消检查点。放在块边界上，写出去的消息才都是完整的。
                    if state.cancel.load(Ordering::Acquire) {
                        return Err(CANCELLED.into());
                    }
                    let want = buf.len().min(left as usize);
                    let n = file.read(&mut buf[..want]).map_err(|e| format!("读失败：{e}"))?;
                    if n == 0 {
                        break;
                    }
                    write_message(
                        &mut s,
                        &Envelope::new(1, Message::FileData { data: buf[..n].to_vec() }),
                    )
                    .map_err(|e| format!("发送失败：{e}"))?;
                    left -= n as u64;
                    state.done.fetch_add(n as u64, Ordering::Relaxed);
                }
                s.flush().ok();

                write_message(&mut s, &Envelope::new(1, Message::FileEnd))
                    .map_err(|e| format!("FileEnd 写入失败：{e}"))?;
                s.flush().ok();
                match wait_file(&mut s)? {
                    Message::FileOk { size, .. } => {
                        let _ = size;
                        Ok(())
                    }
                    other => Err(format!("传输没有正常结束：{}", other.kind_name())),
                }
            })
            .map_err(|e| format!("起线程失败：{e}"))?;
        handles.push(h);
    }

    let mut first_error: Option<String> = None;
    for h in handles {
        match h.join() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                if first_error.is_none() {
                    first_error = Some(e);
                }
            }
            Err(_) => {
                if first_error.is_none() {
                    first_error = Some("传输线程崩了".into());
                }
            }
        }
    }

    state.running.store(false, Ordering::Release);
    match first_error {
        Some(e) => {
            *state.error.lock().unwrap_or_else(|x| x.into_inner()) = Some(e.clone());
            Err(e)
        }
        None => {
            state.finished.store(total, Ordering::Relaxed);
            Ok(total)
        }
    }
}

/// 多线程下载。
pub fn download(
    host: &str,
    port: u16,
    token: &str,
    remote: &str,
    local: &Path,
    threads: usize,
    state: &Arc<TransferState>,
) -> Result<u64, String> {
    // 先用一条连接问出文件大小，再决定怎么切。
    let mut probe = connect(host, port, token)?;
    write_message(
        &mut probe,
        &Envelope::new(
            1,
            Message::FileGet {
                path: remote.to_string(),
                offset: 0,
                length: 0,
            },
        ),
    )
    .map_err(|e| format!("FileGet 写入失败：{e}"))?;
    probe.flush().ok();
    let total = match wait_file(&mut probe)? {
        Message::FileOk { size, .. } => size,
        other => return Err(format!("服务端没有开始发送：{}", other.kind_name())),
    };
    drop(probe);
    state.total.store(total, Ordering::Relaxed);

    // 先按最终大小把本地文件撑开，各线程才能各自 seek 到自己的位置写。
    if let Some(parent) = local.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| format!("建目录失败：{e}"))?;
        }
    }
    let out = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(local)
        .map_err(|e| format!("创建 {local:?} 失败：{e}"))?;
    out.set_len(total).map_err(|e| format!("预分配失败：{e}"))?;
    drop(out);

    let ranges = split_ranges(total, threads);
    let mut handles = Vec::new();
    for (index, (start, len)) in ranges.into_iter().enumerate() {
        let (host, port, token, remote) =
            (host.to_string(), port, token.to_string(), remote.to_string());
        let local = local.to_path_buf();
        let state = state.clone();
        let h = std::thread::Builder::new()
            .name(format!("bsh-down-{index}"))
            .spawn(move || -> Result<(), String> {
                let mut s = connect(&host, port, &token)?;
                write_message(
                    &mut s,
                    &Envelope::new(
                        1,
                        Message::FileGet {
                            path: remote.clone(),
                            offset: start,
                            length: len,
                        },
                    ),
                )
                .map_err(|e| format!("FileGet 写入失败：{e}"))?;
                s.flush().ok();
                match wait_file(&mut s)? {
                    Message::FileOk { .. } => {}
                    other => return Err(format!("读取被拒：{}", other.kind_name())),
                }

                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .open(&local)
                    .map_err(|e| format!("打开 {local:?} 失败：{e}"))?;
                file.seek(SeekFrom::Start(start))
                    .map_err(|e| format!("定位失败：{e}"))?;

                loop {
                    // 取消检查点：每个数据块之间看一眼。**不能在写文件中间中断**，
                    // 那样会留下半截数据。
                    if state.cancel.load(Ordering::Acquire) {
                        return Err(CANCELLED.into());
                    }
                    match wait_file(&mut s)? {
                        Message::FileData { data } => {
                            file.write_all(&data).map_err(|e| format!("写失败：{e}"))?;
                            state.done.fetch_add(data.len() as u64, Ordering::Relaxed);
                        }
                        Message::FileEnd => break,
                        other => {
                            return Err(format!("传输中断：{}", other.kind_name()));
                        }
                    }
                }
                file.flush().ok();
                Ok(())
            })
            .map_err(|e| format!("起线程失败：{e}"))?;
        handles.push(h);
    }

    let mut first_error: Option<String> = None;
    for h in handles {
        match h.join() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                if first_error.is_none() {
                    first_error = Some(e);
                }
            }
            Err(_) => {
                if first_error.is_none() {
                    first_error = Some("传输线程崩了".into());
                }
            }
        }
    }

    state.running.store(false, Ordering::Release);
    match first_error {
        Some(e) => {
            *state.error.lock().unwrap_or_else(|x| x.into_inner()) = Some(e.clone());
            Err(e)
        }
        None => {
            state.finished.store(total, Ordering::Relaxed);
            Ok(total)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_cover_everything_exactly_once() {
        // 这一段切分是并行写文件的正确性基础：必须**无缝无重叠**地覆盖
        // 整个文件，否则要么丢数据、要么互相覆盖。
        for total in [0u64, 1, 2, 63, 100, 4096, 100_000, 1_048_576] {
            for threads in [1usize, 2, 3, 7, 8, 16, 64] {
                let ranges = split_ranges(total, threads);
                let mut covered = 0u64;
                let mut expected_start = 0u64;
                for (start, len) in &ranges {
                    assert_eq!(*start, expected_start, "total={total} threads={threads} 有缝");
                    covered += len;
                    expected_start += len;
                }
                assert_eq!(covered, total, "total={total} threads={threads} 没盖全");
                if total > 0 {
                    assert!(ranges.len() <= threads, "连接数不该超过线程数");
                }
            }
        }
    }

    #[test]
    fn empty_file_still_produces_one_range() {
        // 空文件也要发一次 FilePut，否则服务端不会创建这个文件。
        let r = split_ranges(0, 8);
        assert_eq!(r, vec![(0, 0)]);
    }

    #[test]
    fn thread_count_is_clamped() {
        assert_eq!(split_ranges(1000, 0).len(), 1, "0 线程要当成 1");
        assert!(split_ranges(100_000, 999).len() <= MAX_THREADS, "超过 64 要夹住");
    }

    /// 用户选的线程数是**上限**：小文件不该为它开满连接。
    #[test]
    fn small_files_do_not_open_a_connection_per_thread() {
        // 200 KB 的文件要 64 线程：每段至少 MIN_CHUNK，所以最多 1~2 条。
        let r = split_ranges(200 * 1024, 64);
        assert!(
            r.len() <= 2,
            "200 KB 拆成 {} 条毫无意义——握手比数据还贵",
            r.len()
        );
        // 大文件才真的用满用户要的线程数。
        assert_eq!(split_ranges(64 * 1024 * 1024, 16).len(), 16);
        // 边界：刚好一条 MIN_CHUNK 时还是一条（一条连接就干完了）。
        // 注意是整除：MIN_CHUNK + 1 仍然只值一条，要到 2×MIN_CHUNK 才值得开第二条。
        assert_eq!(split_ranges(MIN_CHUNK, 64).len(), 1);
        assert_eq!(split_ranges(MIN_CHUNK + 1, 64).len(), 1);
        assert_eq!(split_ranges(2 * MIN_CHUNK, 64).len(), 2);
    }

    #[test]
    fn state_encodes_progress() {
        let s = TransferState::new(100);
        s.done.store(40, Ordering::Relaxed);
        let encoded = s.encode();
        let parts: Vec<&str> = encoded.split('\t').collect();
        assert_eq!(parts[0], "40");
        assert_eq!(parts[1], "100");
        assert_eq!(parts[2], "1", "还在跑");
        assert_eq!(parts[3], "", "没有错误");
        s.running.store(false, Ordering::Release);
        let encoded = s.encode();
        assert_eq!(encoded.split('\t').nth(2).unwrap(), "0");
    }

    // -----------------------------------------------------------------------
    // 真刀真枪：起一个真的 WiFi 监听器，多线程传一个真的文件，逐字节比对。
    //
    // 这一段是并行传输正确性的**决定性验证**——切分公式对不对、屏障有没有
    // 生效、带 offset 的写有没有互相踩，只有把数据收齐了比一遍才算数。
    // -----------------------------------------------------------------------

    use crate::config::ServerConfig;
    use crate::logging::Logger;
    use crate::session::ServerRuntime;
    use crate::wifi::WifiListener;
    use std::sync::Arc;

    fn start_server(dir: &Path) -> (WifiListener, u16) {
        let mut cfg = ServerConfig::default();
        cfg.token = Some("transfertest123".into());
        cfg.cwd = dir.to_path_buf();
        cfg.receive_dir = Some(dir.to_path_buf());
        let rt = ServerRuntime::new(Arc::new(cfg), Logger::silent());
        let l = WifiListener::start("127.0.0.1:0", rt).unwrap();
        let port = l.local_addr().port();
        (l, port)
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("bsh-xfer-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// 造一份**每个字节都不一样**的数据：这样任何错位、覆盖、丢块都会被发现。
    /// 全零或重复模式是测不出并行写错位的。
    fn patterned(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn parallel_upload_reassembles_the_file_exactly() {
        let dir = temp_dir("upload");
        let (_l, port) = start_server(&dir);

        let content = patterned(300 * 1024 + 7); // 故意不是块大小的整数倍
        let src = dir.join("src.bin");
        fs::write(&src, &content).unwrap();

        for threads in [1usize, 2, 3, 8, 17] {
            let state = TransferState::new(content.len() as u64);
            let remote = format!("out-{threads}.bin");
            let n = upload(
                "127.0.0.1",
                port,
                "transfertest123",
                &src,
                &remote,
                threads,
                &state,
            )
            .unwrap_or_else(|e| panic!("{threads} 线程上传失败：{e}"));

            assert_eq!(n, content.len() as u64, "{threads} 线程：回报的字节数不对");
            assert!(!state.running.load(Ordering::Acquire), "结束后不该还在跑");

            let got = fs::read(dir.join(&remote)).unwrap();
            assert_eq!(
                got.len(),
                content.len(),
                "{threads} 线程：文件长度不对（有段没写或写重了）"
            );
            assert!(
                got == content,
                "{threads} 线程：内容不一致——切分或屏障有问题"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parallel_download_reassembles_the_file_exactly() {
        let dir = temp_dir("download");
        let (_l, port) = start_server(&dir);

        let content = patterned(200 * 1024 + 13);
        fs::write(dir.join("remote.bin"), &content).unwrap();

        for threads in [1usize, 4, 16] {
            let dst = dir.join(format!("got-{threads}.bin"));
            let state = TransferState::new(0);
            let n = download(
                "127.0.0.1",
                port,
                "transfertest123",
                "remote.bin",
                &dst,
                threads,
                &state,
            )
            .unwrap_or_else(|e| panic!("{threads} 线程下载失败：{e}"));

            assert_eq!(n, content.len() as u64);
            assert_eq!(
                fs::read(&dst).unwrap(),
                content,
                "{threads} 线程下载内容不一致"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_file_transfers_as_an_empty_file() {
        let dir = temp_dir("empty");
        let (_l, port) = start_server(&dir);
        let src = dir.join("empty.bin");
        fs::write(&src, b"").unwrap();

        let state = TransferState::new(0);
        upload(
            "127.0.0.1",
            port,
            "transfertest123",
            &src,
            "empty-out.bin",
            8,
            &state,
        )
        .unwrap();

        let got = fs::read(dir.join("empty-out.bin")).unwrap();
        assert!(got.is_empty(), "空文件应该传成空文件");
        let _ = fs::remove_dir_all(&dir);
    }

    /// **断点续传**：对端已经有半截文件时，从那儿接着传，前面的字节不动。
    #[test]
    fn upload_resumes_from_what_the_peer_already_has() {
        let dir = temp_dir("resume");
        let (_l, port) = start_server(&dir);

        let content = patterned(300 * 1024);
        let src = dir.join("full.bin");
        fs::write(&src, &content).unwrap();

        // 假装上次传到 100 KB 就断了：对端留着前 100 KB。
        let half = 100 * 1024;
        fs::write(dir.join("part.bin"), &content[..half]).unwrap();

        let state = TransferState::new(0);
        let n = upload(
            "127.0.0.1",
            port,
            "transfertest123",
            &src,
            "part.bin",
            4,
            &state,
        )
        .unwrap();
        assert_eq!(n, content.len() as u64);

        let got = fs::read(dir.join("part.bin")).unwrap();
        assert_eq!(got.len(), content.len(), "续传后长度应该补齐");
        assert!(got == content, "续传后内容必须和原件一致");

        // 进度条应该从续传点开始，而不是从 0——否则用户会以为前 100 KB 白传了。
        assert!(
            state.done.load(Ordering::Relaxed) >= content.len() as u64,
            "进度累加要把续传前已有的字节算进去"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// 对端那份比本地还长（换了个同名文件）时不能瞎续，要重头传。
    #[test]
    fn upload_restarts_when_the_peer_copy_is_longer() {
        let dir = temp_dir("restart");
        let (_l, port) = start_server(&dir);

        let content = patterned(64 * 1024);
        let src = dir.join("new.bin");
        fs::write(&src, &content).unwrap();
        // 对端有一份更长的同名旧文件
        fs::write(dir.join("same.bin"), patterned(200 * 1024)).unwrap();

        let state = TransferState::new(0);
        upload("127.0.0.1", port, "transfertest123", &src, "same.bin", 2, &state).unwrap();

        assert_eq!(
            fs::read(dir.join("same.bin")).unwrap(),
            content,
            "对端旧文件更长时必须整份重写"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// 浏览对端目录：结果要能直接拿来画界面（目录在前、按名字排好）。
    #[test]
    fn listing_over_the_wire_sorts_and_reports_sizes() {
        let dir = temp_dir("listwire");
        let (_l, port) = start_server(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("note.txt"), b"hello").unwrap();
        fs::write(dir.join("zz.bin"), patterned(1234)).unwrap();

        // 空路径 = 对端的接收目录
        let (path, entries) = list("127.0.0.1", port, "transfertest123", "").unwrap();
        assert!(!path.is_empty(), "服务端要把实际路径回给客户端");
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["sub", "note.txt", "zz.bin"]);

        let note = entries.iter().find(|e| e.name == "note.txt").unwrap();
        assert_eq!(note.size, 5);
        assert!(!note.is_dir);
        assert!(entries[0].is_dir, "目录要排在前面");

        // 列子目录
        let (_p, sub) = list("127.0.0.1", port, "transfertest123", "sub").unwrap();
        assert!(sub.is_empty(), "空目录就是空的");

        // 列不存在的目录要报错，不能悄悄返回空列表——那样界面会显示成
        // 「这是个空目录」，用户根本不知道是自己点错了。
        let e = list("127.0.0.1", port, "transfertest123", "no/such").unwrap_err();
        assert!(e.contains("打不开") || e.contains("NotFound"), "实际：{e}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bad_token_is_reported_not_silently_ignored() {
        let dir = temp_dir("badtoken");
        let (_l, port) = start_server(&dir);
        let src = dir.join("x.bin");
        fs::write(&src, b"hello").unwrap();

        let state = TransferState::new(5);
        let err = upload("127.0.0.1", port, "wrong-token-xx", &src, "y.bin", 4, &state)
            .expect_err("token 不对必须报错");
        assert!(
            err.contains("拒绝") || err.contains("token") || err.contains("认证"),
            "错误信息应该说明是认证问题，实际：{err}"
        );
        assert!(!state.running.load(Ordering::Acquire), "失败后不该还在跑");
        let _ = fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------------
    // 取消
    // -----------------------------------------------------------------------

    /// 取消标记已经打上时开始下载：一个字节都不该写。
    ///
    /// 这条是**确定性**的——不靠抢时间窗，所以不会时灵时不灵。
    #[test]
    fn a_cancel_that_is_already_set_stops_the_download_at_once() {
        let dir = temp_dir("cancel-first");
        let (_l, port) = start_server(&dir);
        let data = patterned(1024 * 1024);
        fs::write(dir.join("src.bin"), &data).unwrap();

        let local = dir.join("out.bin");
        let state = TransferState::new(0);
        cancel(&state); // 出发前就按了取消

        let r = download(
            "127.0.0.1",
            port,
            "transfertest123",
            "src.bin",
            &local,
            2,
            &state,
        );
        assert_eq!(r, Err(CANCELLED.to_string()), "应该报「已取消」，而不是别的错");
        // **不能看长度**：文件是预分配的，长度一开始就等于完整大小。
        // 要看内容——取消得早，应该一个字节都没写，全是预分配留下的零。
        let got = fs::read(&local).unwrap_or_default();
        assert!(
            got.iter().all(|b| *b == 0),
            "取消后不该写入任何数据，但已经有非零字节了"
        );
        assert!(
            !state.running.load(Ordering::Acquire),
            "结束后 running 必须是 false，否则界面上会一直显示在传"
        );
    }

    /// 传一半取消：已经落盘的部分必须是**正确的前缀**。
    ///
    /// 取消是在块边界上生效的，所以文件会短一截，但绝不能有一段是坏的——
    /// 那样用户拿到的东西看起来完整、其实是废的，比直接失败更糟。
    #[test]
    fn cancelling_midway_leaves_a_correct_prefix() {
        let dir = temp_dir("cancel-mid");
        let (_l, port) = start_server(&dir);
        // 大一点，好让取消有时间插进去。
        let big = patterned(16 * 1024 * 1024);
        fs::write(dir.join("big.bin"), &big).unwrap();

        let local = dir.join("part.bin");
        let state = TransferState::new(0);
        let canceller = {
            let s = state.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(5));
                cancel(&s);
            })
        };
        // **必须单线程。**
        // 多线程时每个 worker 写的是各自那一段，落盘内容是几段互不相连的
        // 数据，根本不成其为「前缀」——那句断言也就无从谈起。
        // 单线程才是一条从前往后的顺序流。
        let r = download(
            "127.0.0.1",
            port,
            "transfertest123",
            "big.bin",
            &local,
            1,
            &state,
        );
        canceller.join().unwrap();

        // 断言要**无条件成立**，不能写成「如果取消赶上了就……」——
        // 那样的测试在没赶上时会静默通过，等于没测。
        //
        // 下面两条不管取消有没有赶上都必须成立：
        // （预分配让文件长度失去意义，所以一律按内容判断。）
        let got = fs::read(&local).unwrap_or_default();
        let matched = got.iter().zip(big.iter()).take_while(|(g, e)| g == e).count();
        if matched < big.len() {
            assert!(
                got[matched..].iter().all(|b| *b == 0),
                "取消之后不该再往文件里写数据（第 {matched} 字节之后还有非零内容）"
            );
        }
        assert!(
            !state.running.load(Ordering::Acquire),
            "传输结束了 running 必须是 false，否则界面上会一直显示在传"
        );
        // 拿到了取消错误的话，必须正好是「已取消」，不能是别的东西。
        if let Err(e) = &r {
            assert_eq!(e, CANCELLED, "中途失败只可能是取消");
        }
    }
}
