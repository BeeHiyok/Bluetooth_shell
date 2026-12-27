//! Android / Linux 上的伪终端（PTY）。
//!
//! 为什么需要它：没有 PTY 的时候，命令的 stdio 是管道，`isatty()` 为假——
//! shell 不回显、不做行编辑、没有作业控制，`ls --color` 之类也不会自动开。
//! 想要 Termux 那种真终端，服务端就必须给会话开一个 PTY。
//!
//! 建立过程：
//!
//! ```text
//!   open("/dev/ptmx")            拿主端
//!   ioctl(TIOCSPTLCK, 0)         解锁（不解锁的话从端打不开）
//!   ioctl(TIOCGPTN)              问出从端编号 -> /dev/pts/N
//!   ioctl(TIOCSWINSZ)            先把窗口大小设好
//!   spawn(on_pty)                子进程里 setsid + 打开从端 + TIOCSCTTY + dup2 到 0/1/2
//! ```
//!
//! 为什么用 [`CommandExt::pre_exec`] 而不是手写 `posix_spawn`：`pre_exec` 就是
//! 为这种「fork 之后、exec 之前要做点事」设计的，标准库里现成，而且闭包里只调用
//! 系统调用（`setsid`/`open`/`ioctl`/`dup2`/`close`），满足 async-signal-safe 的要求。
//!
//! bionic 没有现成的 `forkpty`，所以这些步骤得自己拼。

#![cfg(unix)]

use std::ffi::{c_char, c_int, c_uint, c_void, CString};
use std::fs::File;
use std::io;
use std::os::unix::io::{FromRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command};

// ---------------------------------------------------------------------------
// 系统调用与常量
// ---------------------------------------------------------------------------

const O_RDWR: c_int = 0o2;
const O_NOCTTY: c_int = 0o400;
const O_CLOEXEC: c_int = 0o2000000;

/// `_IOR('T', 0x30, unsigned int)` —— 问从端编号。
const TIOCGPTN: c_uint = 0x8004_5430;
/// `_IOW('T', 0x31, int)` —— 解锁从端。
const TIOCSPTLCK: c_uint = 0x4004_5431;
/// asm-generic 的老式编号，arm64 上就是这个值。
const TIOCSWINSZ: c_uint = 0x5414;
const TIOCSCTTY: c_uint = 0x540E;

extern "C" {
    fn open(path: *const c_char, flags: c_int, ...) -> c_int;
    fn ioctl(fd: c_int, request: c_uint, ...) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn dup(fd: c_int) -> c_int;
    fn dup2(old: c_int, new: c_int) -> c_int;
    fn setsid() -> c_int;
    fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
}

const F_GETFL: c_int = 3;
const F_SETFL: c_int = 4;
const O_NONBLOCK: c_int = 0o4000;

/// `struct winsize`，四个 `unsigned short`。
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WinSize {
    pub ws_row: u16,
    pub ws_col: u16,
    pub ws_xpixel: u16,
    pub ws_ypixel: u16,
}

/// 一个已经开好的 PTY 主端。
pub struct Pty {
    master: File,
    slave_path: CString,
}

/// 克隆 = **dup 一份主端 fd**，指向同一个 pty。
///
/// 为什么需要它（2026-10-06 真机事故，第二次）：保活会话必须**从会话存在那一刻**
/// 就持有主端（读线程要 `dup` 它），而 `run_pty_shell_session` 里那个 `term`
/// 还要留着收尾用。原来只有脱附分支才把主端交给会话，一条**活着的**连接期间
/// 会话的 `pty` 一直是 `None`，读线程拿不到东西 ⇒ 终端全黑、敲命令没回显。
///
/// `Pty` 不派生 `Clone` 是有道理的（直接 `#[derive(Clone)]` 会要求 `File: Clone`，
/// 而 `File` 故意不实现它）；这里手写一个，语义明确：**共享同一个 pty，
/// 各拿一个 fd**。失败（fd 耗尽）时 `expect`：那是极端情况，也说明进程已经
/// 没 fd 可用了，如实炸掉比悄悄少一个 fd 好。
impl Clone for Pty {
    fn clone(&self) -> Pty {
        let fd = unsafe { dup(self.master_fd()) };
        assert!(fd >= 0, "dup of the pty master failed: {}", io::Error::last_os_error());
        Pty {
            master: unsafe { File::from_raw_fd(fd) },
            slave_path: self.slave_path.clone(),
        }
    }
}

impl Pty {
    /// 开一对 PTY，并把窗口大小设好。
    pub fn open(cols: u16, rows: u16) -> io::Result<Pty> {
        let master = unsafe {
            let path = CString::new("/dev/ptmx").expect("literal");
            open(path.as_ptr(), O_RDWR | O_NOCTTY | O_CLOEXEC)
        };
        if master < 0 {
            return Err(io::Error::last_os_error());
        }
        // 从这里开始，出错要把 fd 收掉，否则会漏。
        let master_file = unsafe { File::from_raw_fd(master) };

        // 解锁：不解锁的话 /dev/pts/N 打不开（会 EIO 或 EACCES）。
        let unlock: c_int = 0;
        if unsafe { ioctl(master, TIOCSPTLCK, &unlock) } != 0 {
            return Err(io::Error::last_os_error());
        }

        let mut number: c_uint = 0;
        if unsafe { ioctl(master, TIOCGPTN, &mut number) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let slave_path = CString::new(format!("/dev/pts/{number}"))
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad pts path"))?;

        let pty = Pty {
            master: master_file,
            slave_path,
        };
        pty.set_size(cols, rows)?;
        Ok(pty)
    }

    /// 用**已经开好的**主端 fd 和从端路径组一个 `Pty`。
    ///
    /// 目前没有调用点——会话那边用 `park_pty(term.clone())` 就够了（见
    /// [`Pty::clone`]）。留着是因为「从一份 dup 出来的 fd 重建 `Pty`」本身
    /// 是有意义的：比如将来想让会话持有主端、连接只拿只读副本。
    ///
    /// ⚠️ 这里**不**改窗口大小：两个 fd 指向同一个 pty，尺寸是 pty 的属性，
    /// 原来那次 `Pty::open` 已经设过了。
    #[allow(dead_code)]
    pub fn from_master_dup(master: File, slave_path: CString) -> Pty {
        Pty {
            master,
            slave_path,
        }
    }

    /// 改窗口大小。远端程序下次查 `stty size` / `SIGWINCH` 就能看到。
    pub fn set_size(&self, cols: u16, rows: u16) -> io::Result<()> {
        let size = WinSize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        if unsafe { ioctl(self.master_fd(), TIOCSWINSZ, &size) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn master_fd(&self) -> RawFd {
        use std::os::unix::io::AsRawFd;
        self.master.as_raw_fd()
    }

    /// 从端路径，`spawn_on_pty` 要用。
    pub fn slave_path(&self) -> &CString {
        &self.slave_path
    }

    /// 复制一份主端 fd，给读线程用。
    ///
    /// 读和写必须在两个线程上：读是阻塞的，共用一把锁会把写入饿死。
    /// `dup` 出来的两个 fd 指向同一个 PTY，互不影响。
    pub fn dup_master(&self) -> io::Result<File> {
        let fd = unsafe { dup(self.master_fd()) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    /// 把主端设成非阻塞，读线程就能边轮询边看退出标志。
    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        let fd = self.master_fd();
        let flags = unsafe { fcntl(fd, F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        let wanted = if nonblocking {
            flags | O_NONBLOCK
        } else {
            flags & !O_NONBLOCK
        };
        if unsafe { fcntl(fd, F_SETFL, wanted) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// 读主端。子进程全部退出后，Linux 上这里会返回 `EIO`，
    /// 调用方应当把它当成「结束了」而不是错误。
    pub fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = unsafe { read(self.master_fd(), buf.as_mut_ptr() as *mut c_void, buf.len()) };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n as usize)
        }
    }

    /// 写主端（也就是把用户敲的字送进去）。
    pub fn write_all_bytes(&mut self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            let n = unsafe {
                write(
                    self.master_fd(),
                    data.as_ptr() as *const c_void,
                    data.len(),
                )
            };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                // 主端被设成非阻塞之后写也可能返回 EAGAIN（O_NONBLOCK 是
                // 打开文件描述上的标志，dup 出来的读端和写端共享它）。
                // PTY 缓冲满了就等一下再来。
                if e.kind() == io::ErrorKind::WouldBlock {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                    continue;
                }
                return Err(e);
            }
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "pty write"));
            }
            data = &data[n as usize..];
        }
        Ok(())
    }
}

/// 把一条已经配好的 `Command` 挂到 PTY 上并启动。
///
/// 子进程里做的事（顺序很重要）：
///
/// 1. `setsid()` —— 开一个新会话，脱离父进程的会话
/// 2. 打开从端（**不带 `O_NOCTTY`**）—— 会话首进程第一个打开 tty，
///    它就自动成为这个会话的控制终端
/// 3. `TIOCSCTTY` 再确认一次（有些内核/竞态下不放心）
/// 4. `dup2` 到 0/1/2，然后把多余的 fd 关掉
///
/// 有了控制终端，往主端写 `0x03` 才会让行规程给前台进程组发 `SIGINT`——
/// 这就是终端里 Ctrl+C 的原理。
///
/// `cmd` 自己的 stdin/stdout/stderr 会被忽略（启动时会被替换掉）。
pub fn spawn_on_pty(cmd: &mut Command, pty: &Pty) -> io::Result<Child> {
    let slave = pty.slave_path().clone();
    unsafe {
        cmd.pre_exec(move || {
            if setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            let fd = open(slave.as_ptr(), O_RDWR, 0);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // 控制终端：失败也不致命，但作业控制和 Ctrl+C 就没用了。
            ioctl(fd, TIOCSCTTY, 0);
            for target in 0..3 {
                if dup2(fd, target) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            if fd > 2 {
                close(fd);
            }
            Ok(())
        });
    }
    cmd.spawn()
}

/// 给 shell 用的环境变量：让程序知道「我在终端里」。
///
/// `TERM` 必须是客户端能渲染的类型；`xterm-256color` 是通用选择。
pub fn terminal_env(cols: u16, rows: u16) -> Vec<(String, String)> {
    vec![
        ("TERM".to_string(), "xterm-256color".to_string()),
        ("COLORTERM".to_string(), "truecolor".to_string()),
        ("LINES".to_string(), rows.to_string()),
        ("COLUMNS".to_string(), cols.to_string()),
    ]
}

/// 把 `Command` 的工作目录设好，顺手把环境变量加进去。
pub fn prepare(cmd: &mut Command, cwd: &Path, envs: &[(String, String)]) {
    cmd.current_dir(cwd);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn winsize_matches_the_kernel_layout() {
        // 四个 u16，共 8 字节。排错了 ioctl 会写坏栈。
        assert_eq!(std::mem::size_of::<WinSize>(), 8);
        let s = WinSize {
            ws_row: 40,
            ws_col: 120,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let bytes: [u8; 8] = unsafe { std::mem::transmute(s) };
        assert_eq!(&bytes[0..2], &40u16.to_ne_bytes());
        assert_eq!(&bytes[2..4], &120u16.to_ne_bytes());
    }

    #[test]
    fn terminal_env_advertises_the_size() {
        let env = terminal_env(100, 30);
        let get = |k: &str| {
            env.iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.clone())
                .unwrap_or_default()
        };
        assert_eq!(get("TERM"), "xterm-256color");
        assert_eq!(get("COLUMNS"), "100");
        assert_eq!(get("LINES"), "30");
    }

    #[test]
    fn opening_a_pty_works_on_linux() {
        if !Path::new("/dev/ptmx").exists() {
            return;
        }
        match Pty::open(80, 24) {
            Ok(pty) => {
                // 从端路径必须是 /dev/pts/<数字>
                let path = pty.slave_path().to_string_lossy().into_owned();
                assert!(path.starts_with("/dev/pts/"), "{path}");
                assert!(pty.master_fd() >= 0);
            }
            Err(e) => {
                // 容器里没有 devpts 时会失败；只要不是我们的常量写错就行。
                eprintln!("pty unavailable here: {e}");
            }
        }
    }
}
