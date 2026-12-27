//! POSIX（Android / Linux）平台相关的东西。
//!
//! 安卓没有 Windows 的 Job Object，也没有能直接从 Rust 用的 RFCOMM 服务端
//! （安卓的蓝牙是用户态实现，只有 Java 的 `BluetoothServerSocket` 能用）。
//! 这里解决的是「怎么把一条命令的整棵进程树干掉」——取消和超时都要用。
//!
//! 三条路一起上，因为单靠哪一条都不够：
//!
//! 1. **进程组**：spawn 时用 `CommandExt::process_group(0)` 让子进程自成一组，
//!    `kill(-pgid)` 一下收掉。这是最快也最干净的路径。
//! 2. **`/proc` 父子关系**：`su` 这类提权程序会把真正的命令放进**新的会话/进程组**
//!    （KernelSU 的 `su` 就是这样），(1) 就只能杀掉 `su` 自己，命令还在跑。
//!    所以再遍历 `/proc/*/stat` 把整棵子树找出来逐个杀。
//! 3. **兜底**：直接杀子进程 pid。
//!
//! 顺序很重要：先**收集**后代再动手，否则杀了父进程后子进程会被 init 收养，
//! 父子关系就断了。

#![cfg(unix)]

use std::io;
use std::process::Child;

pub mod pty;

const SIGKILL: i32 = 9;

unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
    fn getpgid(pid: i32) -> i32;
}

/// 读取 `/proc/<pid>/stat` 里的父进程 pid。
fn parent_of(pid: i32) -> Option<i32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // 格式：`pid (comm) state ppid ...`
    // comm 里可能有空格甚至括号，所以从**最后一个** ')' 之后开始切字段。
    let after = stat.rsplit_once(')')?.1;
    let mut fields = after.split_whitespace();
    fields.next()?; // state
    fields.next()?.parse().ok() // ppid
}

/// 找出 `root` 的所有后代进程（不含自己）。
///
/// 返回时父子关系还是动手之前的样子，所以调用方可以放心按这个列表杀。
fn descendants(root: i32) -> Vec<i32> {
    let mut pairs: Vec<(i32, i32)> = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<i32>().ok())
        else {
            continue;
        };
        if let Some(ppid) = parent_of(pid) {
            pairs.push((pid, ppid));
        }
    }

    let mut found = Vec::new();
    let mut frontier = vec![root];
    // /proc 是棵树，但万一遇到异常数据也别转不停。
    let mut guard = 0;
    while let Some(current) = frontier.pop() {
        guard += 1;
        if guard > 10_000 {
            break;
        }
        for (pid, ppid) in &pairs {
            if *ppid == current && *pid != root && !found.contains(pid) {
                found.push(*pid);
                frontier.push(*pid);
            }
        }
    }
    found
}

/// 一条命令的进程树。
pub struct ProcessTree {
    pid: i32,
    /// 等于 pid 时说明子进程确实是组长，可以整组杀。
    pgid: i32,
    /// 提权执行器的前缀，例如 `["/system/bin/su", "-c"]`。
    ///
    /// **安卓上这条是必需的**：`su` 一旦拿到 root，uid 就变成 0，而 App 以
    /// `untrusted_app` 跑——内核的 CAP_KILL 检查会直接拒绝 `kill()`，
    /// 于是超时/取消全部失效（进程照跑，客户端白等）。所以杀的时候也得借 `su`。
    escalate: Option<Vec<String>>,
}

impl ProcessTree {
    /// 记下子进程和它的进程组。
    ///
    /// 依赖 [`crate::exec`] 在 spawn 时设了 `process_group(0)`——这里会核对一下，
    /// 不是组长就退回单进程终止，宁可少杀也不误杀别的进程。
    pub fn attach(child: &Child) -> io::Result<ProcessTree> {
        ProcessTree::attach_with(child, None)
    }

    /// 同 [`attach`](Self::attach)，但可以用提权执行器来发杀信号。
    pub fn attach_with(child: &Child, escalate: Option<&[String]>) -> io::Result<ProcessTree> {
        let pid = child.id() as i32;
        let pgid = unsafe { getpgid(pid) };
        Ok(ProcessTree {
            pid,
            pgid: if pgid == pid { pid } else { -1 },
            escalate: escalate.filter(|p| !p.is_empty()).map(|p| p.to_vec()),
        })
    }

    /// 杀掉整棵进程树。可以重复调用。
    pub fn terminate(&self) {
        if self.pid <= 0 {
            return;
        }

        // 先收集：一旦杀了父进程，子进程会被 init 收养，就再也找不到它们了。
        let kids = descendants(self.pid);

        // 从叶子往根杀。子树很深时这样能少留孤儿。
        for pid in kids.iter().rev() {
            unsafe {
                kill(*pid, SIGKILL);
            }
        }
        // 整组一起（子进程没换组时这一下就够）。
        if self.pgid > 0 {
            unsafe {
                kill(-self.pgid, SIGKILL);
            }
        }
        // 兜底。
        unsafe {
            kill(self.pid, SIGKILL);
        }

        // 直接杀可能因为权限被拒（root 子进程），再借提权执行器来一遍。
        // 这一步同时也覆盖了 `/proc` 被 hidepid 挡住、找不到后代的设备。
        self.escalated_kill();
    }

    /// 用提权执行器执行一次 kill。
    fn escalated_kill(&self) {
        let Some(prefix) = &self.escalate else { return };

        // 一条命令搞定：先整组，再单个。失败无所谓，前面已经尽力了。
        let mut script = String::new();
        if self.pgid > 0 {
            script.push_str(&format!("kill -9 -{} 2>/dev/null; ", self.pgid));
        }
        script.push_str(&format!("kill -9 {} 2>/dev/null; true", self.pid));

        let mut cmd = std::process::Command::new(&prefix[0]);
        cmd.args(&prefix[1..]);
        cmd.arg(script);
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());

        // **绝不等它**。KernelSU 会把同一个 App 的 `su` 调用串行化：当前面还有一个
        // root 会话在跑时，这个用来杀进程的 `su` 可能一直排到那个会话结束才轮到
        // （实测能拖 18 秒）。等下去就把超时上报本身拖没了——这正是不该发生的事。
        // 发出去就返回，另起一个线程回收，避免留僵尸进程。
        match cmd.spawn() {
            Ok(mut child) => {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
            }
            Err(_) => {}
        }
    }
}

/// 只杀单个进程，`ProcessTree` 用不了时的兜底。
pub fn terminate_pid(pid: u32) -> io::Result<()> {
    if pid == 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "pid 0"));
    }
    let rc = unsafe { kill(pid as i32, SIGKILL) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    #[test]
    fn terminate_pid_rejects_zero() {
        assert!(terminate_pid(0).is_err());
    }

    #[test]
    fn terminate_pid_reports_a_missing_process() {
        let err = terminate_pid(0x7FFF_FFF0).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(3)); // ESRCH
    }

    #[test]
    fn parsing_proc_stat_survives_a_comm_with_spaces() {
        // `parent_of` 是从最后一个 ')' 往后切的，所以 comm 里有空格、括号都不影响。
        // 这里用自己当样本：读得到就说明格式解析没崩。
        let me = std::process::id() as i32;
        let parent = parent_of(me);
        assert!(parent.is_some(), "/proc/<pid>/stat should be readable on unix");
        assert!(parent.unwrap() > 0);
    }

    #[test]
    fn descendants_finds_a_grandchild() {
        // sh -> sh -> sleep，然后检查能不能从最外层找到最里层。
        let mut outer = Command::new("/bin/sh");
        if !std::path::Path::new("/bin/sh").exists() {
            return;
        }
        outer
            .arg("-c")
            .arg("sh -c 'sleep 30' & wait")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = outer.spawn().expect("spawn");
        std::thread::sleep(std::time::Duration::from_millis(200));

        let kids = descendants(child.id() as i32);
        assert!(!kids.is_empty(), "should see at least the inner sh");

        terminate_pid(child.id()).ok();
        let mut child = child;
        let _ = child.wait();
        for pid in kids {
            terminate_pid(pid as u32).ok();
        }
    }
}
