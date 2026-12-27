//! 在真机上验证 PTY：开一个、跑一个交互式 sh、问它是不是 tty、
//! 改窗口大小再看 `stty size` 有没有跟着变。
//!
//! 这是集成进会话之前的一次单独验证——FFI 的常量（尤其 ioctl 编号）
//! 写错的话，这里会立刻暴露出来。
//!
//! 构建并跑到安卓设备上：
//!
//! ```powershell
//! cargo build -p bshell-core --example pty_probe --target aarch64-linux-android --release
//! adb push target/aarch64-linux-android/release/examples/pty_probe /data/local/tmp/
//! adb shell /data/local/tmp/pty_probe
//! ```

#[cfg(unix)]
mod probe {
    use std::path::Path;
    use std::process::Command;
    use std::thread;
    use std::time::Duration;

    use bshell_core::posix::pty;

    pub fn run() {
        println!("== PTY 探针 ==");

        let mut session = match pty::Pty::open(100, 30) {
            Ok(p) => p,
            Err(e) => {
                println!("[x] 开 PTY 失败: {e}");
                std::process::exit(2);
            }
        };
        println!("[ok] 主端 fd = {}", session.master_fd());
        println!("[ok] 从端路径 = {}", session.slave_path().to_string_lossy());

        let mut cmd = Command::new("/system/bin/sh");
        let env = pty::terminal_env(100, 30);
        pty::prepare(&mut cmd, Path::new("/data/local/tmp"), &env);
        let mut child = match pty::spawn_on_pty(&mut cmd, &session) {
            Ok(c) => c,
            Err(e) => {
                println!("[x] 启动失败: {e}");
                std::process::exit(3);
            }
        };
        println!("[ok] 子进程 pid = {}", child.id());

        // 一条条喂进去。PTY 会把输出缓冲住，最后一次性读出来就行。
        let script: &[(&str, u64)] = &[
            ("tty\n", 400),
            ("echo $TERM\n", 300),
            ("stty size\n", 300),
            ("echo -e \"\\033[1;32mGREEN-BOLD\\033[0m\"\n", 300),
        ];
        for (line, pause) in script {
            if let Err(e) = session.write_all_bytes(line.as_bytes()) {
                println!("[x] 写入失败: {e}");
                break;
            }
            thread::sleep(Duration::from_millis(*pause));
        }

        // 改窗口大小，再看一次。
        println!("[..] 把窗口改成 60x40");
        if let Err(e) = session.set_size(60, 40) {
            println!("[x] 设置窗口大小失败: {e}");
        }
        thread::sleep(Duration::from_millis(200));
        let _ = session.write_all_bytes(b"stty size\n");
        thread::sleep(Duration::from_millis(300));
        let _ = session.write_all_bytes(b"exit\n");

        // 子进程退出后主端会返回 EIO，用它当结束信号。
        let mut out = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            match session.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(e) => {
                    println!("[ok] 读到结束（这是正常的）: {e}");
                    break;
                }
            }
            if out.len() > 64 * 1024 {
                break;
            }
        }

        let _ = child.wait();

        println!("--- 原始输出（含转义序列） ---");
        println!("{}", String::from_utf8_lossy(&out));
        println!("--- 判定 ---");
        let text = String::from_utf8_lossy(&out);
        let checks = [
            (
                "有 /dev/pts/ 说明拿到了真正的 tty",
                text.contains("/dev/pts/"),
            ),
            ("TERM 被正确传进去", text.contains("xterm-256color")),
            ("初始窗口是 30 行 100 列", text.contains("30 100")),
            ("改大小后是 40 行 60 列", text.contains("40 60")),
            ("ANSI 颜色序列原样透传", text.contains("\u{1b}[1;32m")),
        ];
        let mut failed = 0;
        for (name, ok) in checks {
            println!("  [{}] {name}", if ok { "ok" } else { "!!" });
            if !ok {
                failed += 1;
            }
        }
        if failed == 0 {
            println!("PTY 探针全部通过");
        } else {
            println!("PTY 探针有 {failed} 项没过");
            std::process::exit(1);
        }
    }
}

#[cfg(unix)]
fn main() {
    probe::run();
}

#[cfg(not(unix))]
fn main() {
    println!("PTY 探针只在 unix（安卓/Linux）上有意义，这里是 {}。", std::env::consts::OS);
}

