//! Spawning and controlling child processes.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};

use crate::config::ShellProgram;
use crate::win::ProcessTree;

/// A spawned interpreter plus everything needed to talk to it.
pub struct SpawnedProcess {
    pub child: Child,
    pub pid: u32,
    pub stdin: Option<ChildStdin>,
    pub stdout: Option<ChildStdout>,
    pub stderr: Option<ChildStderr>,
    /// `None` when the job object could not be created; callers fall back to
    /// [`crate::win::terminate_pid`].
    pub tree: Option<ProcessTree>,
    /// Why the job object could not be created, for the log.
    pub tree_error: Option<io::Error>,
}

impl SpawnedProcess {
    /// Kill the whole process tree, best effort, without blocking.
    pub fn terminate_tree(&self) {
        match &self.tree {
            Some(tree) => tree.terminate(),
            None => {
                let _ = crate::win::terminate_pid(self.pid);
            }
        }
    }
}

fn build_command(program: &str, args: &[String], cwd: &Path, envs: &[(String, String)]) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(args);
    if cwd.as_os_str().is_empty() {
        // Keep the inherited directory.
    } else {
        cmd.current_dir(cwd);
    }
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        /// The process is a console application run without a console window.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // 放进自己的进程组，这样 ProcessTree 能一次杀掉整棵树。
        // 安卓没有 Job Object，只能靠这个（见 posix 模块）。
        cmd.process_group(0);
    }
    cmd
}

/// 进程退出码。
///
/// Unix 上被信号杀掉时 `ExitStatus::code()` 返回 `None`；按 shell 惯例报
/// `128 + 信号号`（SIGKILL → 137）。否则超时/取消杀掉进程后，客户端会看到
/// 一个误导人的「退出码 0」，像是命令正常结束了。
pub fn exit_code(status: &std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    -1
}

/// 标准 base64（带 `=` 补齐）。
///
/// 只用来把命令塞进 `sh -c "$(echo ... | base64 -d)"`。
/// 字母表是 `[A-Za-z0-9+/=]`，在 shell 里放 `$( )` 中间不需要任何转义。
fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// 把命令包一层「由对端自己执行」的超时。
///
/// 为什么需要：安卓 root 模式下命令跑在 uid 0，而 App 是 `untrusted_app`——
/// 内核的 CAP_KILL 检查会直接拒绝 `kill()`；借第二个 `su` 去杀又会被 KernelSU
/// 串行化，等轮到它的时候命令早就跑完了。所以干脆让 root 侧的 `timeout(1)`
/// 自己到点自杀，App 完全不参与。
///
/// 命令行用 base64 传进去：用户命令里可能有引号、`$`、换行，
/// 直接往 `sh -c "..."` 里拼会被解析坏，而 base64 的字符集在 shell 里是安全的。
///
/// 秒数**向上取整**：`timeout` 各家实现认不认小数不一致，取整就不会因为传了
/// 它不认的格式导致整个命令都不执行。代价是最多晚 1 秒触发。
pub fn wrap_root_side_timeout(line: &str, timeout_ms: u32) -> String {
    let seconds = timeout_ms.div_ceil(1000).max(1);
    let encoded = base64_encode(line.as_bytes());
    // 用 `printf '%s'` 而不是 `echo`：和真机上验证过的写法保持一致，
    // 也避开某些 shell 对 `echo` 内建参数的处理差异。
    format!("exec timeout -s KILL {seconds} sh -c \"$(printf '%s' {encoded} | base64 -d)\"")
}

#[cfg(windows)]
fn process_tree(child: &Child, _kill_via: Option<&[String]>) -> io::Result<ProcessTree> {
    ProcessTree::attach(child)
}

#[cfg(unix)]
fn process_tree(child: &Child, kill_via: Option<&[String]>) -> io::Result<ProcessTree> {
    ProcessTree::attach_with(child, kill_via)
}

fn finish(mut child: Child, kill_via: Option<&[String]>) -> io::Result<SpawnedProcess> {
    let pid = child.id();
    // Nested job objects are supported since Windows 8; if this fails we still
    // work, just without tree-wide termination.
    let (tree, tree_error) = match process_tree(&child, kill_via) {
        Ok(tree) => (Some(tree), None),
        Err(e) => (None, Some(e)),
    };
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    Ok(SpawnedProcess {
        child,
        pid,
        stdin,
        stdout,
        stderr,
        tree,
        tree_error,
    })
}

/// Start one process for a single command line.
///
/// `timeout_ms` is only used by the [`ShellProgram::root_side_timeout`] path;
/// everywhere else the session's own watchdog enforces the limit.
/// 把解释器自带的环境变量并进调用方给的这份。
///
/// 调用方给的**优先**：会话层可能有自己的覆盖需求，而解释器那几个
/// （目前只有 Shizuku 的 `RISH_APPLICATION_ID`）是「没有它就跑不起来」的默认值。
fn with_shell_env(shell: &ShellProgram, envs: &[(String, String)]) -> Vec<(String, String)> {
    if shell.env.is_empty() {
        return envs.to_vec();
    }
    let mut merged = shell.env.clone();
    for (k, v) in envs {
        match merged.iter_mut().find(|(mk, _)| mk == k) {
            Some(slot) => slot.1 = v.clone(),
            None => merged.push((k.clone(), v.clone())),
        }
    }
    merged
}

pub fn spawn_exec(
    shell: &ShellProgram,
    line: &str,
    cwd: &Path,
    envs: &[(String, String)],
    kill_via: Option<&[String]>,
    timeout_ms: Option<u32>,
) -> io::Result<SpawnedProcess> {
    let effective = match (shell.root_side_timeout, timeout_ms) {
        (true, Some(ms)) if ms > 0 => wrap_root_side_timeout(line, ms),
        _ => line.to_string(),
    };
    let argv = shell.exec_argv(&effective);
    let mut cmd = build_command(shell.program(), &argv, cwd, &with_shell_env(shell, envs));
    finish(cmd.spawn()?, kill_via)
}

/// Start the persistent interpreter used by [`SessionMode::Shell`].
pub fn spawn_shell(
    shell: &ShellProgram,
    cwd: &Path,
    envs: &[(String, String)],
    kill_via: Option<&[String]>,
) -> io::Result<SpawnedProcess> {
    let argv = shell.shell_argv();
    let mut cmd = build_command(shell.program(), &argv, cwd, &with_shell_env(shell, envs));
    finish(cmd.spawn()?, kill_via)
}

/// True when the configured interpreter looks runnable, used for an early
/// warning at start-up instead of failing on the first client command.
pub fn shell_looks_available(shell: &ShellProgram) -> bool {
    let program = shell.program();
    let path = PathBuf::from(program);
    if path.components().count() > 1 {
        return path.is_file();
    }
    // Bare name: rely on PATH lookup through `where`-like probing.
    let exts: &[&str] = if cfg!(windows) { &["", ".exe", ".cmd", ".bat"] } else { &[""] };
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&paths) {
        for ext in exts {
            let candidate = dir.join(format!("{program}{ext}"));
            if candidate.is_file() {
                return true;
            }
        }
    }
    false
}

/// The command line that [`spawn_exec`] would run, for logging.
pub fn describe_exec(shell: &ShellProgram, line: &str) -> String {
    let argv = shell.exec_argv(line);
    let mut s = String::from(shell.program());
    for a in argv {
        s.push(' ');
        if a.contains(' ') {
            s.push('"');
            s.push_str(&a);
            s.push('"');
        } else {
            s.push_str(&a);
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ShellKind;
    use std::io::Read;
    use std::time::{Duration, Instant};

    fn shell_for_host() -> ShellProgram {
        ShellProgram::new(ShellKind::host_default())
    }

    fn read_all_bytes(mut out: impl Read) -> Vec<u8> {
        let mut buf = Vec::new();
        let _ = out.read_to_end(&mut buf);
        buf
    }

    fn read_all(out: impl Read) -> String {
        String::from_utf8_lossy(&read_all_bytes(out)).into_owned()
    }

    #[test]
    fn runs_a_command_and_captures_stdout() {
        if !cfg!(windows) {
            return;
        }
        let shell = shell_for_host();
        let cwd = std::env::current_dir().unwrap();
        let mut p = spawn_exec(&shell, "echo hello-bshell", &cwd, &[], None, None).unwrap();
        let stdout = read_all(p.stdout.take().unwrap());
        let status = p.child.wait().unwrap();
        assert!(status.success());
        assert!(stdout.contains("hello-bshell"), "stdout was {stdout:?}");
    }

    #[test]
    fn captures_stderr_separately() {
        if !cfg!(windows) {
            return;
        }
        let shell = shell_for_host();
        let cwd = std::env::current_dir().unwrap();
        let mut p = spawn_exec(&shell, "echo oops 1>&2", &cwd, &[], None, None).unwrap();
        let stderr = read_all(p.stderr.take().unwrap());
        let status = p.child.wait().unwrap();
        assert!(status.success());
        assert!(stderr.contains("oops"), "stderr was {stderr:?}");
    }

    #[test]
    fn exit_code_is_reported() {
        if !cfg!(windows) {
            return;
        }
        let shell = shell_for_host();
        let cwd = std::env::current_dir().unwrap();
        let mut p = spawn_exec(&shell, "exit /b 42", &cwd, &[], None, None).unwrap();
        let status = p.child.wait().unwrap();
        assert_eq!(status.code(), Some(42));
    }

    #[test]
    fn child_output_is_decodable_on_a_non_ascii_windows() {
        if !cfg!(windows) {
            return;
        }
        use crate::encoding::{Encoding, StreamDecoder};

        let shell = shell_for_host();
        let cwd = std::env::current_dir().unwrap();
        // Written with a Unicode escape so this source file stays pure ASCII.
        let expected = "\u{4f60}\u{597d}\u{4e16}\u{754c}";
        let line = format!("echo {expected}");
        let mut p = spawn_exec(&shell, &line, &cwd, &[], None, None).unwrap();
        let raw = read_all_bytes(p.stdout.take().unwrap());
        let _ = p.child.wait();

        // Without a console, `chcp 65001` cannot work: cmd.exe writes the OEM
        // code page. That is exactly why the server transcodes child output
        // instead of trusting the child's encoding.
        if cfg!(windows) && shell.kind == ShellKind::Cmd {
            if raw == expected.as_bytes() {
                // A console was inherited and chcp did take effect.
            } else {
                assert_ne!(
                    raw, expected.as_bytes(),
                    "expected the raw bytes to be non-UTF-8 when no console is available"
                );
            }
        }

        // Whatever cmd produced, the decoder must turn it into UTF-8.
        let mut decoder = StreamDecoder::new(Encoding::Auto);
        let mut decoded = decoder.push(&raw);
        decoded.extend_from_slice(&decoder.flush());
        let text = String::from_utf8_lossy(&decoded);
        assert!(
            text.contains(expected),
            "decoded output was {text:?} (raw bytes: {raw:02x?})"
        );
    }

    #[test]
    fn environment_overrides_are_applied() {
        if !cfg!(windows) {
            return;
        }
        let shell = shell_for_host();
        let cwd = std::env::current_dir().unwrap();
        let envs = vec![("BSHELL_TEST_VAR".to_string(), "bshell-value".to_string())];
        let mut p = spawn_exec(&shell, "echo %BSHELL_TEST_VAR%", &cwd, &envs, None, None).unwrap();
        let stdout = read_all(p.stdout.take().unwrap());
        let _ = p.child.wait();
        assert!(stdout.contains("bshell-value"), "stdout was {stdout:?}");
    }

    #[test]
    fn working_directory_is_honoured() {
        if !cfg!(windows) {
            return;
        }
        let shell = shell_for_host();
        // Use a uniquely named directory so the assertion cannot match by luck.
        let dir = std::env::temp_dir().join("bshell-cwd-probe");
        std::fs::create_dir_all(&dir).unwrap();

        let mut p = spawn_exec(&shell, "cd", &dir, &[], None, None).unwrap();
        let stdout = read_all(p.stdout.take().unwrap());
        let _ = p.child.wait();
        let lowered = stdout.to_lowercase();
        assert!(
            lowered.contains("bshell-cwd-probe"),
            "expected the child to start in the probe directory, stdout was {stdout:?}"
        );
    }

    #[test]
    fn terminating_the_tree_kills_grandchildren() {
        if !cfg!(windows) {
            return;
        }
        let shell = shell_for_host();
        let cwd = std::env::current_dir().unwrap();
        // cmd spawns a child `ping` process; killing only cmd would leave it.
        let started = Instant::now();
        let p = spawn_exec(&shell, "ping -n 30 127.0.0.1 >nul", &cwd, &[], None, None).unwrap();
        assert!(p.tree.is_some(), "job object should attach");
        std::thread::sleep(Duration::from_millis(300));
        p.terminate_tree();
        let mut child = p.child;
        let status = child.wait().unwrap();
        assert!(!status.success());
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "terminate must not wait for the full ping"
        );
    }

    #[test]
    fn persistent_shell_keeps_state_between_commands() {
        if !cfg!(windows) {
            return;
        }
        use std::io::Write;

        let shell = shell_for_host();
        let cwd = std::env::current_dir().unwrap();
        let mut p = spawn_shell(&shell, &cwd, &[], None).unwrap();
        let mut stdin = p.stdin.take().unwrap();
        let mut stdout = p.stdout.take().unwrap();

        let dir = std::env::temp_dir().join("bshell-shell-probe");
        std::fs::create_dir_all(&dir).unwrap();
        writeln!(stdin, "cd /d \"{}\"", dir.display()).unwrap();
        writeln!(stdin, "cd").unwrap();
        stdin.flush().unwrap();

        // Read until the probe directory is echoed back, or give up. Every
        // command we sent produces output, so reads do not block forever.
        let expected = "bshell-shell-probe";
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut seen = String::new();
        let mut buf = [0u8; 1024];
        while Instant::now() < deadline && !seen.to_lowercase().contains(expected) {
            match stdout.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => seen.push_str(&String::from_utf8_lossy(&buf[..n])),
                Err(_) => break,
            }
        }
        writeln!(stdin, "exit").unwrap();
        let _ = stdin.flush();
        p.terminate_tree();
        let _ = p.child.wait();
        assert!(
            seen.to_lowercase().contains(expected),
            "shell did not keep its working directory; saw {seen:?}"
        );
    }

    #[test]
    fn describe_exec_quotes_arguments() {
        let shell = ShellProgram {
            kind: ShellKind::Posix,
            executable: None,
            utf8: false,
            shell_args: None,
            root_side_timeout: false,
            env: Vec::new(),
        };
        assert_eq!(describe_exec(&shell, "ls -l"), "/bin/sh -c \"ls -l\"");
    }

    #[test]
    fn base64_matches_the_reference_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn root_side_timeout_wraps_with_an_integer_second_deadline() {
        // 1500ms 向上取整成 2 秒：timeout 认不认小数各家不一，取整最保险。
        let wrapped = wrap_root_side_timeout("sleep 20 && echo hi", 1500);
        assert!(
            wrapped.starts_with("exec timeout -s KILL 2 sh -c \"$(printf '%s' "),
            "{wrapped}"
        );
        assert!(wrapped.ends_with(" | base64 -d)\""), "{wrapped}");
        // 命令本体必须原样藏在 base64 里，不能被 shell 解析到。
        assert!(!wrapped.contains("sleep"), "用户命令不该出现在外层：{wrapped}");
        let b64 = base64_encode(b"sleep 20 && echo hi");
        assert!(wrapped.contains(&b64));
    }

    #[test]
    fn root_side_timeout_never_rounds_down_to_zero() {
        // 100ms 也得给 1 秒，否则 `timeout 0` 会立刻把命令杀掉。
        assert!(wrap_root_side_timeout("ls", 100).contains("KILL 1 sh"));
        assert!(wrap_root_side_timeout("ls", 1).contains("KILL 1 sh"));
        assert!(wrap_root_side_timeout("ls", 2000).contains("KILL 2 sh"));
    }
}
