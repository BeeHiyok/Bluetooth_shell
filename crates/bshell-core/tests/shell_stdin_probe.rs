//! 最小复现：常驻解释器的 stdin 到底通不通。
//!
//! 直接调 `exec::spawn_shell`（和会话循环用的是同一个函数），写一行命令，
//! 看解释器会不会执行。
//!
//! 「敲 `exit` 而 stdin 不关，解释器会不会自己走」那个前置实验在
//! `session_keepalive.rs` 的
//! `the_pipe_interpreter_exits_when_it_is_told_to_even_with_stdin_open`
//! （放在那边是为了让它落在同一条测试命令里，见那条用例的说明）。

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bshell_core::{ShellKind, ShellProgram};

/// 和会话循环一模一样的写法：`Arc<Mutex<Option<ChildStdin>>>`。
fn write_to_shell(stdin: &Arc<Mutex<Option<std::process::ChildStdin>>>, data: &[u8]) {
    let mut guard = stdin.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(handle) = guard.as_mut() {
        if handle.write_all(data).is_err() || handle.flush().is_err() {
            *guard = None;
        }
    }
}

#[test]
fn the_shell_reacts_to_a_line_on_stdin() {
    let shell = ShellProgram::new(ShellKind::host_default());
    let cwd = std::env::current_dir().unwrap();
    let mut sp = bshell_core::exec::spawn_shell(&shell, &cwd, &[], None).unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut stdout = sp.stdout.take().unwrap();
    let mut stderr = sp.stderr.take().unwrap();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match stdout.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx
                        .send(String::from_utf8_lossy(&buf[..n]).into_owned())
                        .is_err()
                    {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = stderr.read(&mut buf) {
            if n == 0 {
                break;
            }
        }
    });

    // 和会话循环一样：先包进 Arc<Mutex<Option<..>>>，再写。
    let stdin = Arc::new(Mutex::new(sp.stdin.take()));
    std::thread::sleep(Duration::from_millis(300));
    write_to_shell(&stdin, b"echo stdin-probe-42\r\n");

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = String::new();
    while Instant::now() < deadline && !seen.contains("stdin-probe-42") {
        if let Ok(chunk) = rx.recv_timeout(Duration::from_millis(200)) {
            seen.push_str(&chunk);
        }
    }
    let _ = sp.child.kill();
    assert!(
        seen.contains("stdin-probe-42"),
        "the persistent shell never reacted to a line on stdin; saw {seen:?}"
    );
}

/// 同一条路，但**命令在 spawn 之后立刻写**（会话循环就是这么干的）。
#[test]
fn a_command_written_immediately_after_spawn_still_runs() {
    let shell = ShellProgram::new(ShellKind::host_default());
    let cwd = std::env::current_dir().unwrap();
    let mut sp = bshell_core::exec::spawn_shell(&shell, &cwd, &[], None).unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut stdout = sp.stdout.take().unwrap();
    let mut stderr = sp.stderr.take().unwrap();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match stdout.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx
                        .send(String::from_utf8_lossy(&buf[..n]).into_owned())
                        .is_err()
                    {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = stderr.read(&mut buf) {
            if n == 0 {
                break;
            }
        }
    });

    let stdin = Arc::new(Mutex::new(sp.stdin.take()));
    write_to_shell(&stdin, b"echo immediate-probe-7\r\n");

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = String::new();
    while Instant::now() < deadline && !seen.contains("immediate-probe-7") {
        if let Ok(chunk) = rx.recv_timeout(Duration::from_millis(200)) {
            seen.push_str(&chunk);
        }
    }
    let _ = sp.child.kill();
    assert!(
        seen.contains("immediate-probe-7"),
        "a command written right after spawn never ran; saw {seen:?}"
    );
}
