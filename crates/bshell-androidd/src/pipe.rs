//! 内存里的单向管道，用来把 Kotlin 那侧的蓝牙 socket 接到 `bshell_core::serve` 上。
//!
//! `serve()` 要一对阻塞式的 `Read`/`Write`，而安卓的 RFCOMM socket 只有 Java API
//! 能拿到。所以：
//!
//! ```text
//!   BluetoothSocket.inputStream  --feed()-->  [inbound 管道]  --> serve() 的 reader
//!   BluetoothSocket.outputStream <--takeOut()-- [outbound 管道] <-- serve() 的 writer
//! ```
//!
//! 两端都带条件变量：Rust 那侧读不到数据就睡，Kotlin 塞进字节时唤醒它。

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::sync::{Arc, Condvar, Mutex};

#[derive(Default)]
struct State {
    buf: VecDeque<u8>,
    /// 写端不会再写了（对端断开）。读端读到空缓冲 + eof 就返回 0。
    eof: bool,
}

/// 管道的共享内核。
#[derive(Default)]
pub struct Channel {
    state: Mutex<State>,
    ready: Condvar,
    /// 「队列不再满了」的通知，给 [`Channel::push`] 的背压用。
    room: Condvar,
}

/// 发送队列的高水位（字节）。
///
/// **必须有上限，否则「边读边发」会变成「把整个文件读进内存」。**
/// 蓝牙只有 ~150 KB/s，读本地文件是几 GB/s——没有背压的话，几百 MB 的文件
/// 会在几秒内被整个塞进这个 `VecDeque`，进程直接被撑爆。
/// （实测：蓝牙下载 444 MB 的 APK 卡死在 352 KB，就是死在这儿。）
///
/// 512 KB × 两侧缓冲 ≈ 1~2 MB，对手机来说完全可以忽略。
const HIGH_WATER: usize = 512 * 1024;

impl Channel {
    pub fn new() -> Arc<Channel> {
        Arc::new(Channel::default())
    }

    /// 塞一批字节进去，并唤醒等待中的读端。
    ///
    /// **队列满时会阻塞**，直到读端（Kotlin 的写线程）把它排空一些。
    /// 这就是背压：生产文件数据的那一方会被拖慢到蓝牙的实际速度。
    pub fn push(&self, data: &[u8]) -> usize {
        if data.is_empty() {
            return 0;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        // 等到有空位。`eof` 时不再等——那边已经没人来取了，再等就是死锁。
        while state.buf.len() >= HIGH_WATER && !state.eof {
            state = self
                .room
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
        state.buf.extend(data.iter().copied());
        drop(state);
        self.ready.notify_all();
        data.len()
    }

    /// 取走当前所有可读字节，立刻返回（绝不阻塞）。
    pub fn drain(&self, out: &mut Vec<u8>) -> usize {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let n = state.buf.len();
        out.extend(state.buf.drain(..));
        drop(state);
        // 腾出空位了，叫醒被背压挡住的写端。
        self.room.notify_all();
        n
    }

    /// 当前可读字节数。
    pub fn len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .buf
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 宣布写端关闭。读端把缓冲读完后会拿到 EOF。
    pub fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.eof = true;
        drop(state);
        self.ready.notify_all();
        // **也要叫醒被背压挡住的写端**：那边已经没人来取了，不唤醒的话
        // 会话线程会永远卡在 push 里，连收尾都做不了。
        self.room.notify_all();
    }

    pub fn is_closed(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .eof
    }

    /// 给 Rust 侧用的阻塞读端。
    pub fn reader(self: &Arc<Self>) -> ChannelReader {
        ChannelReader(self.clone())
    }

    /// 给 Rust 侧用的写端。
    pub fn writer(self: &Arc<Self>) -> ChannelWriter {
        ChannelWriter(self.clone())
    }
}

/// 阻塞读端。
pub struct ChannelReader(Arc<Channel>);

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if !state.buf.is_empty() {
                let n = buf.len().min(state.buf.len());
                for slot in buf.iter_mut().take(n) {
                    *slot = state.buf.pop_front().expect("checked len");
                }
                return Ok(n);
            }
            if state.eof {
                // 对端关闭且缓冲已空 = 干净的结束，不是错误。
                return Ok(0);
            }
            state = self
                .0
                .ready
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// 写端。写永不阻塞：数据直接进队列，由 Kotlin 取走。
pub struct ChannelWriter(Arc<Channel>);

impl Write for ChannelWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.0.is_closed() {
            // 对端没了，让 serve() 感知到并收尾。
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "the Android side closed the connection",
            ));
        }
        Ok(self.0.push(data))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
        use super::*;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn bytes_written_are_read_back() {
        let ch = Channel::new();
        let mut reader = ch.reader();
        ch.push(b"hello");
        let mut buf = [0u8; 5];
        reader.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello");
    }

    #[test]
    fn reading_blocks_until_data_arrives() {
        let ch = Channel::new();
        let mut reader = ch.reader();
        let producer = {
            let ch = ch.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(50));
                ch.push(b"late");
            })
        };
        let mut buf = [0u8; 4];
        reader.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"late");
        producer.join().unwrap();
    }

    #[test]
    fn closing_gives_a_clean_eof_after_draining() {
        let ch = Channel::new();
        let mut reader = ch.reader();
        ch.push(b"tail");
        ch.close();
        let mut buf = [0u8; 4];
        reader.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"tail");
        // 缓冲读完后是 EOF，不是错误。
        assert_eq!(reader.read(&mut buf).unwrap(), 0);
    }

    #[test]
    fn writing_after_close_is_a_broken_pipe() {
        let ch = Channel::new();
        let mut writer = ch.writer();
        assert!(writer.write(b"x").is_ok());
        ch.close();
        let err = writer.write(b"y").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn drain_takes_everything_and_leaves_nothing() {
        let ch = Channel::new();
        ch.push(b"abc");
        ch.push(b"def");
        let mut out = Vec::new();
        assert_eq!(ch.drain(&mut out), 6);
        assert_eq!(out, b"abcdef");
        assert!(ch.is_empty());
        assert_eq!(ch.drain(&mut out), 0);
    }

    #[test]
    fn ordering_is_preserved_across_many_pushes() {
        let ch = Channel::new();
        let mut reader = ch.reader();
        let producer = {
            let ch = ch.clone();
            thread::spawn(move || {
                for i in 0..500u32 {
                    ch.push(&i.to_be_bytes());
                }
                ch.close();
            })
        };
        let mut buf = [0u8; 4];
        for i in 0..500u32 {
            reader.read_exact(&mut buf).unwrap();
            assert_eq!(u32::from_be_bytes(buf), i);
        }
        assert_eq!(reader.read(&mut buf).unwrap(), 0);
        producer.join().unwrap();
    }

    // -----------------------------------------------------------------------
    // 背压
    //
    // 这一组是给「蓝牙下载大文件卡死」那个 bug 守门的：发送队列必须有上限，
    // 否则写文件的速度远快过蓝牙，几百 MB 会在几秒内全进内存。
    // -----------------------------------------------------------------------

    /// 队列满了以后 `push` 必须**阻塞**，而不是继续吃内存。
    #[test]
    fn push_blocks_once_the_queue_is_full() {
        let ch = Channel::new();
        let chunk = vec![7u8; 64 * 1024];

        // 先塞到高水位。
        while ch.len() < HIGH_WATER {
            ch.push(&chunk);
        }

        // 再塞一块：应该卡住。放到别的线程里，主线程确认它没返回。
        let flag = Arc::new(AtomicBool::new(false));
        let writer = {
            let ch = ch.clone();
            let flag = flag.clone();
            std::thread::spawn(move || {
                ch.push(&chunk);
                flag.store(true, Ordering::Release);
            })
        };

        std::thread::sleep(std::time::Duration::from_millis(150));
        assert!(
            !flag.load(Ordering::Acquire),
            "队列已满，push 不该立刻返回——没有背压就会把整个文件读进内存"
        );

        // 取走一批，腾出空位，它就该被放行。
        let mut out = Vec::new();
        ch.drain(&mut out);
        writer.join().unwrap();
        assert!(
            flag.load(Ordering::Acquire),
            "腾出空位后 push 应该放行"
        );
    }

    /// 关掉管道时必须叫醒被背压挡住的写端，否则会话线程永远退不出来。
    #[test]
    fn closing_wakes_a_blocked_writer() {
        let ch = Channel::new();
        let chunk = vec![0u8; 64 * 1024];
        while ch.len() < HIGH_WATER {
            ch.push(&chunk);
        }

        let flag = Arc::new(AtomicBool::new(false));
        let writer = {
            let ch = ch.clone();
            let flag = flag.clone();
            std::thread::spawn(move || {
                ch.push(&chunk);
                flag.store(true, Ordering::Release);
            })
        };
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!flag.load(Ordering::Acquire), "前提：这会儿应该是卡住的");

        ch.close();
        writer.join().unwrap();
        assert!(
            flag.load(Ordering::Acquire),
            "close 之后阻塞的 push 必须被唤醒，否则收尾会死锁"
        );
    }}
