//! 文件传输。
//!
//! 消息定义在 `bshell-proto` 里（`FilePut` / `FileData` / `FileEnd` / `FileGet`
//! / `FileOk`），这一层负责把它们落实成真正的文件读写。
//!
//! **每条连接一次只处理一个文件**。要并行传多个文件就开多条连接——WiFi
//! 那套多线程就是靠这个做的：每条连接各自跑一遍完整的协议，互不干扰，
//! 所以这里一行并发代码都不需要。
//!
//! 路径规则：绝对路径原样用；相对路径落在服务端的「接收目录」下
//! （默认就是工作目录）。这样客户端说 `put a.txt` 时不会意外写到
//! 什么奇怪的地方去。

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use bshell_proto::{Elevate, ErrorCode, FileEntry, Message};

use crate::config::{ServerConfig, ShellProgram};

/// 一次读写的数据块大小。
///
/// 32 KB 是权衡：蓝牙那条链路本来就窄，块太大只会让延迟变差；
/// WiFi 上块太小又会把时间都花在包头上。
pub const CHUNK: usize = 32 * 1024;

/// 权限不够时借 root / Shizuku 跑一条命令。
///
/// 安卓 11 起 `/Android/data`、`/Android/obb` 对普通应用是**内核层面**拦死的
/// （FUSE 拦的，连「所有文件访问权限」都绕不过）。实测 adb shell（uid 2000）
/// 就能读、root 更能读，所以碰到权限拒绝时走这条通道重试一次——否则浏览器
/// 点进 `/Android/data` 只能看到一句「权限拒绝」，而用户手上明明有 root。
///
/// 只在**权限拒绝**时兜底，正常路径还是一个 `std::fs` 调用都不多。
pub struct Elevator {
    shell: ShellProgram,
}

impl Elevator {
    /// 挑一条可用的提权通道：**root 优先**（它什么都能读），其次 Shizuku
    /// （跑在 shell uid 上，受限目录通常也放行）。
    pub fn best(cfg: &ServerConfig) -> Option<Elevator> {
        for which in [Elevate::Root, Elevate::Shizuku] {
            if let Some((shell, _)) = cfg.shell_for(which) {
                return Some(Elevator {
                    shell: shell.clone(),
                });
            }
        }
        None
    }

    /// 跑一条命令，把它的标准输出读回来（最多 [limit] 字节）。
    fn output(&self, line: &str, limit: usize) -> std::io::Result<Vec<u8>> {
        let mut child = self.spawn(line)?;
        let mut buf = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            // take() 防止 `cat` 一个几百 MB 的文件把内存吃光。
            let _ = stdout.take(limit as u64).read_to_end(&mut buf);
        }
        let _ = child.wait();
        Ok(buf)
    }

    /// 起一条命令，把 stdout 交出来（下载要流式读，不能先全读进内存）。
    fn spawn(&self, line: &str) -> std::io::Result<Child> {
        let mut cmd = Command::new(self.shell.program());
        cmd.args(self.shell.exec_argv(line));
        for (key, value) in &self.shell.env {
            cmd.env(key, value);
        }
        cmd.stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
    }
}

/// 把一个路径包成 shell 里的单个参数。
///
/// 单引号包起来，内部的单引号按 POSIX 的写法转义。路径是用户给的，
/// 不转义就等于把任意命令执行权交出去。
fn shell_quote(path: &Path) -> String {
    let text = path.to_string_lossy();
    let mut out = String::with_capacity(text.len() + 2);
    out.push('\'');
    for ch in text.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// 一次 `ls -la` 的输出行 → 目录项。解析不了就返回 `None`（跳过）。
///
/// 字段是 `权限 链接数 属主 属组 大小 日期 时间 名字`，名字里**可以有空格**、
/// 属主/属组那两列宽度还会变，所以不能按固定下标取：先认权限列，再从
/// 日期那列往回推大小、往后取名字。
fn parse_ls_line(line: &str, tz_offset_secs: i64) -> Option<FileEntry> {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    if tokens.len() < 8 {
        return None;
    }
    let mode = tokens[0];
    if !is_mode_token(mode) {
        return None; // "total 12" 这类汇总行
    }
    // 日期列：`YYYY-MM-DD`。它前面的那列就是大小。
    //
    // ★★ 2026-10-07 修的真实缺陷（写回归测试时抓到）★★
    //
    // 原来只按"长度 10 且第 4、7 位是 `-`"找日期列 ✗ —— 而**权限串**完全可能
    // 长这样：`drwx--x---` 正好 10 个字符 ✓ 第 4、7 位正是 `-` ✓
    // ⇒ 它被误判成日期列 ⇒ `date_idx == 0` ⇒ 撞上下面的守卫 ⇒ 返回 `None`
    // ⇒ **整行被丢掉** ✗
    // ⇒ 真机上 `storage` 的权限串就是 `drwx--x---` ✓ 于是它**永远不出现** ✓
    //   （`/` 列表里少东西，有一部分就是它 ✓）。
    //
    // 现在要求**真的是日期**：除了形状，还必须「第 0..4 位是数字」✓
    // 且「第 5、6 位是数字」✓（月、日）—— 权限串里含 `r`/`w`/`x`/`-`
    // 绝不可能满足 ✓ 所以这个判据不会误伤 ✓。
    // 另外**跳过 tokens[0]** ✓：那是权限串本身 ✓ 日期列只可能在它后面 ✓。
    let date_idx = tokens.iter().skip(1).position(|t| {
        t.len() == 10
            && t.as_bytes()[4] == b'-'
            && t.as_bytes()[7] == b'-'
            && t.as_bytes()[..4].iter().all(u8::is_ascii_digit)
            && t.as_bytes()[5..7].iter().all(u8::is_ascii_digit)
            && t.as_bytes()[8..10].iter().all(u8::is_ascii_digit)
    })? + 1;
    if date_idx == 0 || date_idx + 1 >= tokens.len() {
        return None;
    }
    let size: u64 = tokens[date_idx - 1].parse().ok()?;
    let mtime = epoch_from_local(tokens[date_idx], tokens[date_idx + 1], tz_offset_secs)?;
    // 是不是符号链接：**由权限串首字符决定** ✓（`ls` 只在链接行输出 ` -> 目标` ✓
    // 所以这个判据也决定了名字要不要切掉箭头 —— 见 [name_after_time] ✓）。
    let is_link = mode.starts_with('l');
    // 名字 = 时间那列之后的**整段原文**，这样带空格的名字不会被切碎；
    // 符号链接行再切掉 ` -> 目标` ✓（不切的话名字会变成一整句 ✗
    // 客户端拿它拼路径就永远找不到那个目录 ✓ 见 [name_after_time] 的注释 ✓）。
    let name = name_after_time(line, tokens[date_idx + 1], is_link)?;
    if name == "." || name == ".." {
        return None;
    }
    Some(FileEntry {
        name,
        // ★ 2026-10-07 与 [list_dir] 同一处缺陷的另一半（用户报「找不到 sdcard」）：
        //   权限串以 `l` 开头 = **符号链接** ✓ 原来只认 `d` ⇒ `/sdcard`、
        //   `/storage`、`/bin`、`/etc` 这些全被当成**文件** ✗
        //   ⇒ 客户端点不进去 ✓（而它们指向的确实是目录 ✓）。
        //   与 [list_dir] 保持同一口径：**符号链接按目录给** ✓
        //   能不能进去由真正 read_dir 那一步说了算 ✓ 这里不替它下结论 ✗。
        //   （`is_mode_token` 本来就接受 `l` ✓ 说明当初想到了链接会出现在输出里 ✓
        //    只是这里漏了 ✓。）
        is_dir: mode.starts_with('d') || mode.starts_with('l'),
        size: if mode.starts_with('d') || mode.starts_with('l') {
            0
        } else {
            size
        },
        mtime,
    })
}

/// `-rw-rw----` / `drwxrws---` 这种权限串。
fn is_mode_token(token: &str) -> bool {
    let bytes = token.as_bytes();
    if bytes.len() < 10 {
        return false;
    }
    if !matches!(bytes[0], b'-' | b'd' | b'l' | b'b' | b'c' | b'p' | b's') {
        return false;
    }
    bytes[1..10]
        .iter()
        .all(|b| matches!(b, b'r' | b'w' | b'x' | b's' | b'S' | b't' | b'T' | b'-'))
}

/// 从 `ls` 那一行里取出「时间列之后」的原文（保留名字里的空格）。
///
/// ★★ 2026-10-07 修的真实缺陷（用户报「回到 / 后找不到 sdcard 目录」）★★
///
/// **符号链接行会多带一段 ` -> 目标`** ✗ —— `ls -la` 的真机输出：
/// ```text
/// lrw-r--r-- 1 root root 21 2009-01-01 08:00 sdcard -> /storage/self/primary
/// ```
/// 原来这里取「时间列之后的整段原文」⇒ 名字变成
/// **`sdcard -> /storage/self/primary`** ✗（不是 `sdcard` ✓）
/// ⇒ 客户端拿这个"名字"去拼路径 ⇒ 那个路径**根本不存在** ✓
/// ⇒ 用户退回 `/` 之后，`sdcard`、`bin`、`etc`、`storage`、`d`…… **全都不见了** ✗
/// （真机实测：`/` 列表里一个符号链接都没有 ✓ 21 项全是真目录 ✓）。
///
/// 修法：**只对 `l` 开头的行**切掉 ` -> 目标` ✓ —— 普通文件名里
/// 出现 ` -> ` 是完全合法的（`a -> b.txt` ✓）✗ 所以**不能无条件切** ✓
/// 必须由权限串（[is_mode_token] 的第一个字符）决定 ✓ 这也是唯一可靠的判据 ✓
/// （`ls` 只在链接行输出这个箭头 ✓）。
///
/// 切的位置取**最后一个** ` -> ` ✗：目标是文件名时它自己也可能含 ` -> ` ✓
/// （`ln -s 'x -> y' link` ✓ 虽然罕见 ✓ 但取最后一个才与 `ls` 的输出规则一致 ✓）。
fn name_after_time(line: &str, time_token: &str, is_symlink: bool) -> Option<String> {
    let at = line.find(time_token)?;
    let rest = line[at + time_token.len()..].trim_start();
    if rest.is_empty() {
        return None;
    }
    if is_symlink {
        if let Some(arrow) = rest.rfind(" -> ") {
            let name = rest[..arrow].trim_end();
            if !name.is_empty() {
                return Some(name.to_string());
            }
        }
    }
    Some(rest.to_string())
}

/// 把 `YYYY-MM-DD` + `HH:MM` 按**设备本地时间**转成 epoch 秒。
///
/// `ls` 打的是本地时间，所以得加上时区偏移（`date +%z` 拿的）。
/// 算错时区只会让「修改时间」差几个小时，不该因此丢掉整个目录项。
fn epoch_from_local(date: &str, time: &str, tz_offset_secs: i64) -> Option<u64> {
    let mut d = date.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: i64 = d.next()?.parse().ok()?;
    let day: i64 = d.next()?.parse().ok()?;
    let mut t = time.split(':');
    let hour: i64 = t.next()?.parse().ok()?;
    let minute: i64 = t.next()?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // 民用历 → 天数（Howard Hinnant 的算法，不用引入时间库）。
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let secs = days * 86400 + hour * 3600 + minute * 60 - tz_offset_secs;
    // ★★ 2026-10-07 修的真实缺陷（写回归测试时抓到的）★★
    //
    // **负数要钳到 0，不能返回 None** ✗ —— 原来这里是
    //     u64::try_from(secs).ok()
    // ⇒ 只要算出来的秒数是负的（**1970-01-01 之前** ✓）就返回 `None` ✓
    // ⇒ 而调用方 [parse_ls_line] 把 `None` 当成"这行解析不了" ⇒ **整项被丢掉** ✗
    //
    // 安卓上这**很常见**：系统目录的 mtime 大量是 `1970-01-04 06:31`
    // （真机 `ls -la /` 里 `storage`、`config`、`apex`、`proc` 全是这个时间 ✓）。
    // 东八区（+28800 秒）下 `1970-01-04 06:31` 减掉偏移是**负数** ✓
    // ⇒ 那些目录在提权列表里**整项消失** ✓（用户看到的"根目录少东西"里
    // 也有一部分是它 ✓）。
    //
    // 语义上钳到 0 是对的 ✓：`mtime` 只用于**显示**"修改时间" ✓
    // 一个 1970 年的时间戳显示成 `1970-01-01 00:00`（epoch 0）完全可接受 ✓
    // 而"因为时间算不出来就把整个目录项丢掉"是**明显错误**的取舍 ✗
    // —— 文件本身是存在的、名字是对的、能不能进去与 mtime 无关 ✓。
    Some(u64::try_from(secs).unwrap_or(0))
}

/// `date +%z` 的输出（`+0800` / `-0530`）→ 秒。
///
/// 全程按**字节**取，且用 `get()` 而不是下标：`date` 真要吐出点非 ASCII
/// （本地化的报错文本之类），下标切片会直接 panic —— 那是**整个执行端进程
/// 崩掉**，不是一句报错。这里的任何异常都只该让「修改时间」退回 0。
fn parse_tz_offset(text: &str) -> i64 {
    let t = text.trim();
    let (sign, digits) = match t.as_bytes().first() {
        Some(b'+') => (1, &t[1..]),
        Some(b'-') => (-1, &t[1..]),
        _ => return 0,
    };
    let (Some(hh), Some(mm)) = (digits.get(0..2), digits.get(2..4)) else {
        return 0;
    };
    let (Ok(hours), Ok(minutes)) = (hh.parse::<i64>(), mm.parse::<i64>()) else {
        return 0;
    };
    sign * (hours * 3600 + minutes * 60)
}

/// 当前这条连接上正在进行的传输。
///
/// 只有「写入」需要记状态（要跨多个 `FileData` 消息累积）。下载是一口气
/// 边读边发完的，不需要留在状态里。
enum Active {
    Writing {
        file: fs::File,
        path: PathBuf,
        written: u64,
    },
}

/// 一条连接上的文件传输状态。
#[derive(Default)]
pub struct FileSession {
    active: Option<Active>,
    /// 本次会话累计传了多少字节（给日志和统计用）。
    pub bytes: u64,
    /// 权限不够时借来重试的提权通道（没 root 也没 Shizuku 时是 `None`）。
    elevator: Option<Elevator>,
}

impl FileSession {
    pub fn new() -> FileSession {
        FileSession::default()
    }

    /// 带上提权通道。会话里有 root / Shizuku 时调用，
    /// 碰到受限目录（`/Android/data` 之类）会自动重试一次。
    pub fn with_elevator(mut self, elevator: Option<Elevator>) -> Self {
        self.elevator = elevator;
        self
    }

    /// 权限拒绝 → 用提权通道把目录列出来。失败返回 `None`（调用方报错）。
    fn elevated_list_dir(&self, full: &Path) -> Option<Vec<FileEntry>> {
        let elevator = self.elevator.as_ref()?;
        let quoted = shell_quote(full);
        // 两个 fork：一次列目录、一次问时区（`ls` 打的是本地时间）。
        let raw = elevator
            .output(&format!("ls -la --color=never {quoted}"), 4 << 20)
            .ok()?;
        let tz = elevator
            .output("date +%z", 64)
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .map(|s| parse_tz_offset(&s))
            .unwrap_or(0);
        let text = String::from_utf8_lossy(&raw);
        let mut entries: Vec<FileEntry> = text
            .lines()
            .filter_map(|line| parse_ls_line(line, tz))
            .collect();
        if entries.is_empty() && !text.trim().is_empty() {
            // 有输出却一行都没解析出来：格式和预期不一样，别假装目录是空的。
            return None;
        }
        entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
        Some(entries)
    }

    /// 权限拒绝时，为什么读不了、以及怎么才能读。
    fn denied_hint(&self, full: &Path, original: &std::io::Error) -> String {
        let path = full.display();
        match self.elevator {
            Some(_) => format!(
                "打不开目录 {path}: {original}（已尝试用提权身份重试，仍然失败——\
                 该目录可能被系统保护）"
            ),
            None => format!(
                "打不开目录 {path}: 权限不足。安卓从 11 起禁止普通应用访问 \
                 /Android/data 和 /Android/obb；执行端有 root 或 Shizuku 时\
                 会自动改用提权身份，现在两者都没有（原始错误：{original}）"
            ),
        }
    }

    /// 往受限目录里**写**时的说明。
    ///
    /// 读取（列表 / 下载）已经能借提权通道绕过去，**写入还没有**——写要维持
    /// 一条打开的文件句柄，和读取的两条 fork 不是一回事。与其让用户看到一句
    /// 光秃秃的 `Permission denied`，不如把「为什么」和「往哪儿传才行」说清楚。
    fn upload_denied_hint(&self, full: &Path, original: &std::io::Error) -> String {
        let path = full.display();
        match self.elevator {
            Some(_) => format!(
                "写不进 {path}: {original}。读取（浏览、下载）能借 root / Shizuku，\
                 **写入暂时不能**——请改传到 /sdcard/Download 这类普通目录"
            ),
            None => format!(
                "写不进 {path}: 权限不足（原始错误：{original}）。\
                 安卓从 11 起禁止普通应用写入 /Android/data 和 /Android/obb"
            ),
        }
    }

    /// 这条消息是不是文件传输类的。
    ///
    /// 会话主循环先用它分流：文件消息完全由这里处理，不参与命令那套逻辑。
    pub fn is_file_message(msg: &Message) -> bool {
        matches!(
            msg,
            Message::FilePut { .. }
                | Message::FileGet { .. }
                | Message::FileData { .. }
                | Message::FileEnd
                | Message::FileOk { .. }
                | Message::FileStat { .. }
                | Message::FileList { .. }
                | Message::FileListOk { .. }
                | Message::FileCopy { .. }
        )
    }

    /// 处理一条文件消息。
    ///
    /// `send` 用来把回复写回去——下载是大文件，一块一块边读边发，
    /// 不先攒成一个巨大的 `Vec`。
    pub fn handle<F>(&mut self, receive_dir: &Path, msg: Message, send: &mut F)
    where
        F: FnMut(Message),
    {
        match msg {
            Message::FilePut { path, size, offset } => {
                self.begin_write(receive_dir, &path, size, offset, send)
            }
            Message::FileData { data } => self.write_chunk(&data, send),
            Message::FileEnd => self.finish_write(send),
            Message::FileGet {
                path,
                offset,
                length,
            } => self.begin_read(receive_dir, &path, offset, length, send),
            // 问文件多大。**断点续传的第一步**：客户端据此决定从哪儿接着传。
            Message::FileStat { path } => {
                let full = match resolve(receive_dir, &path) {
                    Ok(path) => path,
                    Err(message) => {
                        send(err(ErrorCode::BadRequest, message));
                        return;
                    }
                };
                let size = fs::metadata(&full).map(|m| m.len()).unwrap_or(0);
                send(Message::FileOk {
                    path: full.to_string_lossy().into_owned(),
                    size,
                    offset: size,
                });
            }
            // 列目录。发送端的「浏览服务端文件」全靠它。
            Message::FileList { path } => self.list_dir(receive_dir, &path, send),
            // 就地复制 / 移动。
            Message::FileCopy { from, to, move_it } => {
                self.copy_entry(receive_dir, &from, &to, move_it, send)
            }
            // FileOk 是我们要发出去的方向，收到就说明对端搞反了。
            Message::FileOk { .. } => send(Message::Error {
                code: ErrorCode::BadRequest,
                message: "unexpected FILE_OK".into(),
            }),
            other => send(Message::Error {
                code: ErrorCode::BadRequest,
                message: format!("unexpected {} message", other.kind_name()),
            }),
        }
    }

    /// 会话结束时收尾：把还没关的文件关掉。
    pub fn finish(&mut self) {
        self.active = None;
    }

    /// 列一个目录。
    ///
    /// 排序放在这里做，不留给客户端：两边各排一遍、规则稍有出入，界面看起来
    /// 就像「顺序乱跳」。统一成**目录在前、然后按名字**。
    fn list_dir<F>(&mut self, receive_dir: &Path, path: &str, send: &mut F)
    where
        F: FnMut(Message),
    {
        // 空路径 = 接收目录本身。客户端第一次打开浏览器时用它。
        let full = if path.trim().is_empty() {
            receive_dir.to_path_buf()
        } else {
            match resolve(receive_dir, path) {
                Ok(path) => path,
                Err(message) => {
                    send(err(ErrorCode::BadRequest, message));
                    return;
                }
            }
        };

        let rd = match fs::read_dir(&full) {
            Ok(rd) => Some(rd),
            Err(e) if is_permission_denied(&e) => {
                // 受限目录（/Android/data 之类）：借 root / Shizuku 再试一次。
                match self.elevated_list_dir(&full) {
                    Some(entries) => {
                        send(Message::FileListOk {
                            path: full.to_string_lossy().into_owned(),
                            entries,
                        });
                        return;
                    }
                    None => {
                        send(err(ErrorCode::NotFound, self.denied_hint(&full, &e)));
                        return;
                    }
                }
            }
            Err(e) => {
                send(err(
                    ErrorCode::NotFound,
                    format!("打不开目录 {}: {e}", full.display()),
                ));
                return;
            }
        };
        let Some(rd) = rd else { return };

        let mut entries: Vec<FileEntry> = Vec::new();
        for item in rd.flatten() {
            let path = item.path();
            let link_meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(_) => continue,
            };
            let target_meta = path.metadata().ok();
            let meta = target_meta.as_ref().unwrap_or(&link_meta);
            let is_link = link_meta.file_type().is_symlink();
            let is_dir = meta.is_dir() || (is_link && target_meta.is_none());
            let name = item.file_name().to_string_lossy().into_owned();
            let size = if is_dir { 0 } else { meta.len() };
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            entries.push(FileEntry {
                name,
                is_dir,
                // 目录的大小没有意义，报 0 比报 inode 的 4096 更不容易误导。
                size,
                mtime,
            });
        }
        entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));

        send(Message::FileListOk {
            path: full.to_string_lossy().into_owned(),
            entries,
        });
    }

    /// 就地复制 / 移动。
    ///
    /// **文件不离开服务端**——这正是它的价值：几十 GB 的东西要么是一次
    /// `rename`（同分区），要么是服务端本地的一次顺序读写，比「下载再上传」
    /// 快几个数量级，也不占网络。
    fn copy_entry<F>(
        &mut self,
        receive_dir: &Path,
        from: &str,
        to: &str,
        move_it: bool,
        send: &mut F,
    ) where
        F: FnMut(Message),
    {
        let src = match resolve(receive_dir, from) {
            Ok(path) => path,
            Err(message) => {
                send(err(ErrorCode::BadRequest, message));
                return;
            }
        };
        let dst_raw = match resolve(receive_dir, to) {
            Ok(path) => path,
            Err(message) => {
                send(err(ErrorCode::BadRequest, message));
                return;
            }
        };

        if !src.exists() {
            send(err(
                ErrorCode::NotFound,
                format!("源不存在：{}", src.display()),
            ));
            return;
        }

        // 目标是已存在的目录 → 拼上源文件名。
        // 界面是「长按文件 → 复制到某个目录」，用户点的是目录，
        // 不该让他再打一遍文件名。
        let dst = if dst_raw.is_dir() {
            match src.file_name() {
                Some(n) => dst_raw.join(n),
                None => {
                    send(err(ErrorCode::BadRequest, "源路径没有文件名".into()));
                    return;
                }
            }
        } else {
            dst_raw
        };

        // 词法 starts_with 无法识别符号链接；比较目标现有父目录的真实路径，
        // 避免把目录复制到它自身或自身的符号链接下导致递归。
        if src.is_dir() {
            let src_real = fs::canonicalize(&src).ok();
            let mut existing_dst = dst.as_path();
            while !existing_dst.exists() {
                existing_dst = match existing_dst.parent() {
                    Some(parent) => parent,
                    None => break,
                };
            }
            if let (Some(src_real), Ok(dst_real)) = (src_real, fs::canonicalize(existing_dst)) {
                if dst_real.starts_with(&src_real) {
                    send(err(
                        ErrorCode::BadRequest,
                        format!("不能把 {} 放进它自己里面", src.display()),
                    ));
                    return;
                }
            }
        }

        if let Some(parent) = dst.parent() {
            if let Err(e) = fs::create_dir_all(parent) {
                send(err(ErrorCode::Internal, format!("建目录失败：{e}")));
                return;
            }
        }

        // 移动先试 rename：同分区上是瞬时的。
        if move_it {
            match fs::rename(&src, &dst) {
                Ok(()) => {
                    send(Message::FileOk {
                        path: dst.to_string_lossy().into_owned(),
                        size: 0,
                        offset: 0,
                    });
                    return;
                }
                // 跨分区 rename 会失败，落到下面「复制 + 删源」。
                Err(_) => {}
            }
        }

        let result = if src.is_dir() {
            copy_tree(&src, &dst).map(|n| {
                if move_it {
                    let _ = fs::remove_dir_all(&src);
                }
                n
            })
        } else {
            fs::copy(&src, &dst).map(|n| {
                if move_it {
                    let _ = fs::remove_file(&src);
                }
                n
            })
        };

        match result {
            Ok(n) => {
                self.bytes += n;
                send(Message::FileOk {
                    path: dst.to_string_lossy().into_owned(),
                    size: n,
                    offset: 0,
                });
            }
            Err(e) => send(err(
                ErrorCode::Internal,
                format!("复制失败 {} → {}：{e}", src.display(), dst.display()),
            )),
        }
    }

    fn begin_write<F>(
        &mut self,
        receive_dir: &Path,
        path: &str,
        size: u64,
        offset: u64,
        send: &mut F,
    ) where
        F: FnMut(Message),
    {
        // 上一个文件没结束就开始新的：先把它收掉，别把数据写串。
        self.active = None;

        let full = match resolve(receive_dir, path) {
            Ok(path) => path,
            Err(message) => {
                send(err(ErrorCode::BadRequest, message));
                return;
            }
        };
        if let Some(parent) = full.parent() {
            if let Err(e) = fs::create_dir_all(parent) {
                if e.kind() == std::io::ErrorKind::PermissionDenied {
                    send(err(ErrorCode::Denied, self.upload_denied_hint(parent, &e)));
                } else {
                    send(err(
                        ErrorCode::Internal,
                        format!("创建目录失败 {parent:?}: {e}"),
                    ));
                }
                return;
            }
        }

        let mut file = match fs::OpenOptions::new()
            .create(true)
            .write(true)
            .read(true)
            .truncate(offset == 0)
            .open(&full)
        {
            Ok(f) => f,
            Err(e) if is_permission_denied(&e) => {
                send(err(ErrorCode::Denied, self.upload_denied_hint(&full, &e)));
                return;
            }
            Err(e) => {
                send(err(ErrorCode::Denied, format!("打不开 {full:?}: {e}")));
                return;
            }
        };

        // offset > 0 是分片/续传：定位过去接着写，不动前面已有的内容。
        if offset > 0 {
            if let Err(e) = file.seek(SeekFrom::Start(offset)) {
                send(err(ErrorCode::Internal, format!("定位失败: {e}")));
                return;
            }
        }

        self.active = Some(Active::Writing {
            file,
            path: full.clone(),
            written: offset,
        });
        let _ = size; // 声明的大小仅供参考，实际以写进去的字节数为准
        send(Message::FileOk {
            path: full.to_string_lossy().into_owned(),
            size: 0,
            offset,
        });
    }

    fn write_chunk<F>(&mut self, data: &[u8], send: &mut F)
    where
        F: FnMut(Message),
    {
        match self.active.as_mut() {
            Some(Active::Writing { file, written, .. }) => match file.write_all(data) {
                Ok(()) => {
                    *written += data.len() as u64;
                    self.bytes += data.len() as u64;
                }
                Err(e) => {
                    self.active = None;
                    send(err(ErrorCode::Internal, format!("写文件失败: {e}")));
                }
            },
            _ => send(err(
                ErrorCode::BadRequest,
                "还没有开始传文件就收到了数据块".into(),
            )),
        }
    }

    fn finish_write<F>(&mut self, send: &mut F)
    where
        F: FnMut(Message),
    {
        match self.active.take() {
            Some(Active::Writing {
                mut file,
                path,
                written,
            }) => {
                // 刷盘：不 flush 的话最后一块可能还在缓冲里，
                // 对端却已经以为传完了。
                if let Err(e) = file.flush() {
                    send(err(ErrorCode::Internal, format!("落盘失败: {e}")));
                    return;
                }
                send(Message::FileOk {
                    path: path.to_string_lossy().into_owned(),
                    size: written,
                    offset: 0,
                });
            }
            _ => send(err(
                ErrorCode::BadRequest,
                "没有正在接收的文件就收到了 FILE_END".into(),
            )),
        }
    }

    fn begin_read<F>(
        &mut self,
        receive_dir: &Path,
        path: &str,
        offset: u64,
        length: u64,
        send: &mut F,
    ) where
        F: FnMut(Message),
    {
        self.active = None;
        let full = match resolve(receive_dir, path) {
            Ok(path) => path,
            Err(message) => {
                send(err(ErrorCode::BadRequest, message));
                return;
            }
        };
        let mut file = match fs::File::open(&full) {
            Ok(f) => f,
            Err(e) if is_permission_denied(&e) => {
                // 受限目录里的文件：借 root / Shizuku 用 `tail -c +N` 从头读。
                self.elevated_read(&full, offset, length, send);
                return;
            }
            Err(e) => {
                send(err(ErrorCode::NotFound, format!("打不开 {full:?}: {e}")));
                return;
            }
        };
        let total = file.metadata().map(|m| m.len()).unwrap_or(0);
        if offset > 0 {
            if let Err(e) = file.seek(SeekFrom::Start(offset)) {
                send(err(ErrorCode::Internal, format!("定位失败: {e}")));
                return;
            }
        }
        // length = 0 表示「读到文件尾」。
        let remaining = if length == 0 {
            total.saturating_sub(offset)
        } else {
            length.min(total.saturating_sub(offset))
        };

        send(Message::FileOk {
            path: full.to_string_lossy().into_owned(),
            size: total,
            offset,
        });

        // 边读边发。不先读进一个大 Vec：几百 MB 的文件那样会直接吃爆内存。
        let mut buf = vec![0u8; CHUNK];
        let mut left = remaining;
        while left > 0 {
            let want = buf.len().min(left as usize);
            match file.read(&mut buf[..want]) {
                Ok(0) => break, // 文件比声明的短，按实际长度结束
                Ok(n) => {
                    self.bytes += n as u64;
                    left -= n as u64;
                    send(Message::FileData {
                        data: buf[..n].to_vec(),
                    });
                }
                Err(e) => {
                    send(err(ErrorCode::Internal, format!("读文件失败: {e}")));
                    return;
                }
            }
        }
        send(Message::FileEnd);
    }

    /// 权限拒绝时的下载：借 root / Shizuku 用 `tail -c +N` 把文件从头吐出来。
    ///
    /// `tail -c +N` 是「从第 N 个字节开始」（1 起数），所以偏移 O 对应 `+O+1`。
    /// 长度靠读到够了就停、然后把子进程收掉，不用再拼一条 `head`。
    fn elevated_read<F>(&self, full: &Path, offset: u64, length: u64, send: &mut F)
    where
        F: FnMut(Message),
    {
        let Some(elevator) = self.elevator.as_ref() else {
            send(err(
                ErrorCode::NotFound,
                format!(
                    "打不开 {}: 权限不足。执行端有 root 或 Shizuku 时才能读这个位置",
                    full.display()
                ),
            ));
            return;
        };
        let quoted = shell_quote(full);
        // 先问大小：客户端要拿它显示进度、也要拿它判断还剩多少。
        let total = elevator
            .output(&format!("stat -c %s {quoted}"), 64)
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);

        let mut child = match elevator.spawn(&format!("tail -c +{} {quoted}", offset + 1)) {
            Ok(c) => c,
            Err(e) => {
                send(err(ErrorCode::Internal, format!("提权读取失败: {e}")));
                return;
            }
        };
        let remaining = if length == 0 {
            total.saturating_sub(offset)
        } else {
            length.min(total.saturating_sub(offset))
        };
        send(Message::FileOk {
            path: full.to_string_lossy().into_owned(),
            size: total,
            offset,
        });

        let mut buf = vec![0u8; CHUNK];
        let mut left = if remaining == 0 { u64::MAX } else { remaining };
        if let Some(stdout) = child.stdout.take() {
            let mut reader = std::io::BufReader::new(stdout);
            while left > 0 {
                let want = buf.len().min(left.min(CHUNK as u64) as usize);
                match reader.read(&mut buf[..want]) {
                    Ok(0) => break,
                    Ok(n) => {
                        left = left.saturating_sub(n as u64);
                        send(Message::FileData {
                            data: buf[..n].to_vec(),
                        });
                    }
                    Err(e) => {
                        send(err(ErrorCode::Internal, format!("提权读取中断: {e}")));
                        break;
                    }
                }
            }
        }
        // 读够了就收掉 `tail`，不然它会把剩下的字节一直往外写。
        let _ = child.kill();
        let _ = child.wait();
        send(Message::FileEnd);
    }
}

/// 这个错误是不是「权限不够」。
///
/// 安卓上受限目录给的是 `EACCES`（个别 ROM 报 `EPERM`），Rust 两种都归到
/// `PermissionDenied`，所以只看 kind 就够。**不要**把 `NotFound` 也算进来：
/// 真的不存在时应该老老实实报「不存在」，不该去试提权。
fn is_permission_denied(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::PermissionDenied
}

/// 递归复制一棵目录树，返回总共复制的字节数。
fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<u64> {
    fs::create_dir_all(dst)?;
    let mut total = 0u64;
    for item in fs::read_dir(src)? {
        let item = item?;
        let target = dst.join(item.file_name());
        let meta = item.metadata()?;
        if meta.is_dir() {
            total += copy_tree(&item.path(), &target)?;
        } else {
            total += fs::copy(item.path(), &target)?;
        }
    }
    Ok(total)
}

/// 把协议里的路径落到实际文件系统路径上。
fn resolve(receive_dir: &Path, path: &str) -> Result<PathBuf, String> {
    let p = Path::new(path);
    if p.is_absolute() {
        return Ok(p.to_path_buf());
    }
    if p.components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(format!("路径不能包含 '..'：{path}"));
    }
    let base = fs::canonicalize(receive_dir)
        .map_err(|e| format!("接收目录不可用 {}：{e}", receive_dir.display()))?;
    let candidate = receive_dir.join(p);
    let mut existing = candidate.as_path();
    if let Ok(meta) = fs::symlink_metadata(existing) {
        if meta.file_type().is_symlink() {
            let canonical_link =
                fs::canonicalize(existing).map_err(|e| format!("无法解析符号链接 {path}：{e}"))?;
            if !canonical_link.starts_with(&base) {
                return Err(format!("路径必须位于接收目录内：{path}"));
            }
        }
    }
    while !existing.exists() {
        existing = existing
            .parent()
            .ok_or_else(|| format!("无法解析路径：{path}"))?;
    }
    let canonical_existing =
        fs::canonicalize(existing).map_err(|e| format!("无法解析路径 {path}：{e}"))?;
    if !canonical_existing.starts_with(&base) {
        return Err(format!("路径必须位于接收目录内：{path}"));
    }
    Ok(candidate)
}

fn err(code: ErrorCode, message: String) -> Message {
    Message::Error { code, message }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `ls -la` 的一行 → 目录项。字段宽度会变、名字可能带空格。
    #[test]
    fn ls_line_is_parsed_with_spaces_in_the_name() {
        let entry = parse_ls_line(
            "-rw-rw---- 1 u0_a247 media_rw 466303608 2026-09-26 17:14 a b c.txt",
            0,
        )
        .expect("should parse");
        assert_eq!(entry.name, "a b c.txt");
        assert!(!entry.is_dir);
        assert_eq!(entry.size, 466303608);
    }

    #[test]
    fn ls_line_strips_the_target_from_a_symlink_name() {
        let entry = parse_ls_line(
            "lrwxrwxrwx 1 u0_a1 u0_a1 12 2026-09-26 12:00 link.txt -> target.txt",
            0,
        )
        .unwrap();
        assert_eq!(entry.name, "link.txt");
        assert!(entry.is_dir);
    }

    #[test]
    fn ls_line_marks_directories_and_zeroes_their_size() {
        let entry = parse_ls_line(
            "drwxrws--- 3 u0_a247 media_rw 3452 2026-09-26 23:13 temp",
            0,
        )
        .expect("should parse");
        assert_eq!(entry.name, "temp");
        assert!(entry.is_dir);
        // 目录的大小没有意义，报 0 比报 inode 的 4096 更不容易误导。
        assert_eq!(entry.size, 0);
    }

    /// ★ 2026-10-07 回归测试（用户报「回到 / 后找不到 sdcard 目录」的真因）★
    ///
    /// 这三行是**真机 `ls -la /` 的原样输出** ✓（在 fuxi 上抓的 ✓）。
    /// 关键：符号链接行会多带一段 ` -> 目标` ✗ —— 修之前名字被取成整句 ✓
    /// 客户端拿它拼路径 ⇒ 路径不存在 ⇒ `/` 里一个链接都看不见 ✓
    /// 用户就再也回不到 sdcard ✓（正是他报的现象 ✓）。
    #[test]
    fn ls_line_strips_the_arrow_from_a_symlink_name() {
        let entry = parse_ls_line(
            "lrw-r--r--    1 root   root        21 2009-01-01 08:00 sdcard -> /storage/self/primary",
            0,
        )
        .expect("符号链接行必须能解析");
        assert_eq!(entry.name, "sdcard", "名字里不能带 ' -> 目标'");
        assert!(entry.is_dir, "指向目录的链接要能点进去");

        let bin = parse_ls_line(
            "lrw-r--r--    1 root   root        11 2009-01-01 08:00 bin -> /system/bin",
            0,
        )
        .expect("符号链接行必须能解析");
        assert_eq!(bin.name, "bin");

        let storage = parse_ls_line(
            "drwx--x---    4 shell  everybody   80 1970-01-04 06:31 storage",
            0,
        )
        .expect("目录行必须能解析");
        assert_eq!(storage.name, "storage");
        assert!(storage.is_dir);
    }

    /// 普通文件的名字里**可以**含 ` -> `（`ls` 不会为它加箭头）⇒ 绝不能切。
    ///
    /// 这是上一条的**反向对照** ✓：若按"看到箭头就切"实现，
    /// 一个叫 `a -> b.txt` 的真文件会被切成 `a` ✗ 那是另一个 bug ✓。
    #[test]
    fn ls_line_keeps_an_arrow_inside_a_regular_filename() {
        let entry = parse_ls_line(
            "-rw-rw---- 1 u0_a247 media_rw 466 2026-09-26 17:14 a -> b.txt",
            0,
        )
        .expect("普通文件行必须能解析");
        assert_eq!(
            entry.name, "a -> b.txt",
            "普通文件名里的箭头是名字的一部分，不能切"
        );
        assert!(!entry.is_dir);
    }

    /// ★ 2026-10-07 回归测试（用户报「回到 / 后找不到 sdcard 目录」）★
    ///
    /// **这是真缺陷的正面测试** ✓：真机 `/sdcard -> /storage/self/primary` ✓
    /// 而 `DirEntry::metadata()` **不跟随符号链接** ⇒ `is_dir()` 为假 ✗
    /// ⇒ 修之前它被当成**文件** ⇒ 客户端点不进去 ⇒ 用户退回 `/` 就回不到 sdcard ✓。
    ///
    /// 这里在临时目录里真造一个指向目录的链接 ✓ 然后走完整的 `list_dir` ✓
    /// 断言它被列成**目录** ✓（不 mock ✓ 用真文件系统 ✓ 否则测不到这个语义 ✓）。
    #[test]
    fn listing_marks_a_symlink_to_a_directory_as_enterable() {
        let base = std::env::temp_dir().join(format!("bsh-symlist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("realdir")).expect("mkdir realdir");
        let link = base.join("linkdir");
        #[cfg(unix)]
        std::os::unix::fs::symlink(base.join("realdir"), &link).expect("symlink");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(base.join("realdir"), &link).is_err() {
                eprintln!("跳过：这台机器建不了符号链接（需要开发者模式）");
                return;
            }
        }

        let mut server = FileSession::new();
        let mut sent: Vec<Message> = Vec::new();
        let mut send = |m: Message| sent.push(m);
        server.handle(
            &base,
            Message::FileList {
                path: String::new(),
            },
            &mut send,
        );

        let entries = match sent.into_iter().next() {
            Some(Message::FileListOk { entries, .. }) => entries,
            other => panic!("期望 FileListOk，得到 {other:?}"),
        };
        let link_entry = entries
            .iter()
            .find(|e| e.name == "linkdir")
            .expect("指向目录的符号链接必须出现在列表里（不能被跳过）");
        assert!(
            link_entry.is_dir,
            "符号链接要按目录列出来，否则界面上点不进去（这就是 sdcard 那条缺陷）"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// ★ 2026-10-07 回归测试（用户报「回到 / 后找不到 sdcard 目录」）★
    ///
    /// 真机上 `/sdcard -> /storage/self/primary` ✓ 而 `/storage` 是
    /// `drwx--x--- shell everybody` ⇒ 应用身份解析不了链接目标 ✓
    /// 于是权限串是 `l` 开头 ✓ **不是** `d` ✓。
    ///
    /// 修之前只认 `d` ⇒ `/sdcard` 被当成**文件** ⇒ 客户端点不进去 ✗
    /// ⇒ 用户退回 `/` 就再也回不到 sdcard ✓（正是他报的现象 ✓）。
    #[test]
    fn ls_line_treats_a_symlink_as_enterable() {
        let entry = parse_ls_line("lrw-r--r-- 1 root root 21 2009-01-01 08:00 sdcard", 0)
            .expect("符号链接必须被解析出来（不能当成解析失败而跳过）");
        assert_eq!(entry.name, "sdcard");
        assert!(
            entry.is_dir,
            "符号链接要按目录给，否则 /sdcard 在界面上点不进去"
        );
        assert_eq!(entry.size, 0, "链接自身的大小没有意义");
    }

    /// 属主/属组那两列在真机上宽度会变（见过 `media_rw ext_data_rw`），
    /// 所以解析不能按固定下标取字段。
    #[test]
    fn ls_line_survives_wide_owner_columns() {
        let entry = parse_ls_line(
            "drwxrws--x 56 media_rw ext_data_rw 4096 2026-09-26 12:00 com.example.app",
            0,
        )
        .expect("should parse");
        assert_eq!(entry.name, "com.example.app");
        assert!(entry.is_dir);
    }

    #[test]
    fn ls_header_and_dot_entries_are_skipped() {
        assert!(parse_ls_line("total 455827", 0).is_none());
        assert!(parse_ls_line(
            "drwxrws--x 56 media_rw ext_data_rw 4096 2026-09-26 12:00 .",
            0
        )
        .is_none());
        assert!(parse_ls_line(
            "drwxrws--x 56 media_rw ext_data_rw 4096 2026-09-26 12:00 ..",
            0
        )
        .is_none());
    }

    /// `ls` 打的是**设备本地时间**，时区偏移要补上，否则「修改时间」会差几小时。
    #[test]
    fn local_time_is_converted_with_the_timezone_offset() {
        let utc = parse_ls_line("-rw-r--r-- 1 u0_a1 u0_a1 10 2026-09-26 12:00 f", 0)
            .unwrap()
            .mtime;
        let plus8 = parse_ls_line("-rw-r--r-- 1 u0_a1 u0_a1 10 2026-09-26 12:00 f", 8 * 3600)
            .unwrap()
            .mtime;
        // 东八区的 12:00 比 UTC 的 12:00 早 8 小时。
        assert_eq!(utc - plus8, 8 * 3600);
        // 2026-09-26T12:00:00Z 的已知值，防止历法算法写错。
        assert_eq!(utc, 1790424000);
    }

    #[test]
    fn timezone_offsets_are_parsed() {
        assert_eq!(parse_tz_offset("+0800"), 8 * 3600);
        assert_eq!(parse_tz_offset("-0530"), -(5 * 3600 + 30 * 60));
        assert_eq!(parse_tz_offset("garbage"), 0);
    }

    /// 路径是用户给的，进 shell 之前必须转义——不然就是一个任意命令执行漏洞。
    #[test]
    fn shell_quoting_escapes_single_quotes() {
        assert_eq!(shell_quote(Path::new("/a b/c")), "'/a b/c'");
        assert_eq!(shell_quote(Path::new("/a'b")), "'/a'\\''b'");
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("bsh-file-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 跑一轮完整的「上传」：FilePut -> FileData* -> FileEnd。
    fn upload(dir: &Path, name: &str, content: &[u8], offset: u64) -> Vec<Message> {
        let mut s = FileSession::new();
        let mut out = Vec::new();
        let mut send = |m: Message| out.push(m);
        s.handle(
            dir,
            Message::FilePut {
                path: name.into(),
                size: content.len() as u64,
                offset,
            },
            &mut send,
        );
        // 故意切成不等长的块，模拟真实网络分片。
        for chunk in content.chunks(7) {
            s.handle(
                dir,
                Message::FileData {
                    data: chunk.to_vec(),
                },
                &mut send,
            );
        }
        s.handle(dir, Message::FileEnd, &mut send);
        out
    }

    #[test]
    fn upload_writes_the_file_and_reports_the_size() {
        let dir = temp_dir("up");
        let content = b"hello bluetooth shell";
        let replies = upload(&dir, "sub/a.txt", content, 0);

        // 第一条是 FileOk（开始），最后一条是 FileOk（结束，带实际字节数）
        assert!(matches!(replies.first(), Some(Message::FileOk { .. })));
        match replies.last() {
            Some(Message::FileOk { size, .. }) => assert_eq!(*size, content.len() as u64),
            other => panic!("expected a final FileOk, got {other:?}"),
        }
        let written = fs::read(dir.join("sub/a.txt")).unwrap();
        assert_eq!(written, content, "目录会被自动创建，内容要一字不差");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn upload_at_an_offset_keeps_the_prefix() {
        let dir = temp_dir("off");
        fs::write(dir.join("b.bin"), b"AAAAAAAA").unwrap();
        // 从第 4 个字节开始覆盖 BBBB
        upload(&dir, "b.bin", b"BBBB", 4);
        assert_eq!(fs::read(dir.join("b.bin")).unwrap(), b"AAAABBBB");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn download_streams_the_requested_range() {
        let dir = temp_dir("down");
        fs::write(dir.join("c.bin"), b"0123456789").unwrap();
        let mut s = FileSession::new();
        let mut out = Vec::new();
        let mut send = |m: Message| out.push(m);
        s.handle(
            &dir,
            Message::FileGet {
                path: "c.bin".into(),
                offset: 2,
                length: 4,
            },
            &mut send,
        );

        let mut got = Vec::new();
        for m in &out {
            if let Message::FileData { data } = m {
                got.extend_from_slice(data);
            }
        }
        assert_eq!(got, b"2345");
        assert!(matches!(out.last(), Some(Message::FileEnd)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn data_without_a_start_is_rejected() {
        let dir = temp_dir("nope");
        let mut s = FileSession::new();
        let mut out = Vec::new();
        let mut send = |m: Message| out.push(m);
        s.handle(
            &dir,
            Message::FileData {
                data: vec![1, 2, 3],
            },
            &mut send,
        );
        assert!(matches!(out.first(), Some(Message::Error { .. })));
        let _ = fs::remove_dir_all(&dir);
    }

    /// 列目录：目录排前面，然后按名字。
    #[test]
    fn listing_puts_directories_first_then_sorts_by_name() {
        let dir = temp_dir("list");
        fs::create_dir_all(dir.join("beta")).unwrap();
        fs::create_dir_all(dir.join("alpha")).unwrap();
        fs::write(dir.join("z.txt"), b"z").unwrap();
        fs::write(dir.join("a.txt"), b"aa").unwrap();

        let mut s = FileSession::new();
        let mut out = Vec::new();
        let mut send = |m: Message| out.push(m);
        // 空路径 = 接收目录本身
        s.handle(
            &dir,
            Message::FileList {
                path: String::new(),
            },
            &mut send,
        );

        let entries = match out.last() {
            Some(Message::FileListOk { entries, .. }) => entries.clone(),
            other => panic!("expected FileListOk, got {other:?}"),
        };
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["alpha", "beta", "a.txt", "z.txt"],
            "目录在前、各自按名字"
        );
        assert!(entries[0].is_dir);
        assert!(!entries[2].is_dir);
        // 文件的真实大小要报出来，目录报 0
        assert_eq!(entries[2].size, 2);
        assert_eq!(entries[0].size, 0, "目录的大小没有意义，报 0");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn listing_a_missing_directory_reports_not_found() {
        let dir = temp_dir("list404");
        let mut s = FileSession::new();
        let mut out = Vec::new();
        let mut send = |m: Message| out.push(m);
        s.handle(
            &dir,
            Message::FileList {
                path: "no/such/dir".into(),
            },
            &mut send,
        );
        match out.last() {
            Some(Message::Error { code, .. }) => assert_eq!(*code, ErrorCode::NotFound),
            other => panic!("expected NotFound, got {other:?}"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// 列一个**文件**（不是目录）也要报错，而不是返回空列表。
    #[test]
    fn listing_a_file_is_an_error() {
        let dir = temp_dir("listfile");
        fs::write(dir.join("f.txt"), b"x").unwrap();
        let mut s = FileSession::new();
        let mut out = Vec::new();
        let mut send = |m: Message| out.push(m);
        s.handle(
            &dir,
            Message::FileList {
                path: "f.txt".into(),
            },
            &mut send,
        );
        assert!(matches!(out.last(), Some(Message::Error { .. })));
        let _ = fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------------
    // 就地复制 / 移动（浏览对端文件 → 长按 → 复制到某个目录）
    // -----------------------------------------------------------------------

    fn copy_call(dir: &Path, from: &str, to: &str, move_it: bool) -> Message {
        let mut s = FileSession::new();
        let mut out = Vec::new();
        let mut send = |m: Message| out.push(m);
        s.handle(
            dir,
            Message::FileCopy {
                from: from.into(),
                to: to.into(),
                move_it,
            },
            &mut send,
        );
        out.pop().unwrap()
    }

    #[test]
    fn copy_into_a_directory_keeps_the_file_name() {
        let dir = temp_dir("cp1");
        fs::create_dir_all(dir.join("Backup")).unwrap();
        fs::write(dir.join("a.txt"), b"hello").unwrap();

        // 目标是**目录**时自动拼上文件名——用户点的是目录，不该再让他打名字
        match copy_call(&dir, "a.txt", "Backup", false) {
            Message::FileOk { path, size, .. } => {
                // 回报的是**最终文件路径**（Backup/a.txt），不是目录——
                // 这样界面直接拿它显示，不用自己再拼一次。
                assert!(
                    path.ends_with("a.txt") && path.contains("Backup"),
                    "最终落点：{path}"
                );
                assert_eq!(size, 5, "回报复制的字节数");
            }
            other => panic!("expected FileOk, got {other:?}"),
        }
        assert_eq!(fs::read(dir.join("Backup/a.txt")).unwrap(), b"hello");
        assert!(dir.join("a.txt").exists(), "复制不该动源文件");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn copy_to_an_explicit_path_renames() {
        let dir = temp_dir("cp2");
        fs::write(dir.join("a.txt"), b"xyz").unwrap();
        copy_call(&dir, "a.txt", "b.txt", false);
        assert_eq!(fs::read(dir.join("b.txt")).unwrap(), b"xyz");
        assert!(dir.join("a.txt").exists(), "源还在");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn move_removes_the_source() {
        let dir = temp_dir("mv1");
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("a.txt"), b"data").unwrap();
        copy_call(&dir, "a.txt", "sub", true);
        assert_eq!(fs::read(dir.join("sub/a.txt")).unwrap(), b"data");
        assert!(!dir.join("a.txt").exists(), "移动要删掉源");
        let _ = fs::remove_dir_all(&dir);
    }

    /// 整棵目录树要能一起复制。
    #[test]
    fn copying_a_directory_is_recursive() {
        let dir = temp_dir("cpdir");
        fs::create_dir_all(dir.join("src/inner")).unwrap();
        fs::write(dir.join("src/one.txt"), b"1").unwrap();
        fs::write(dir.join("src/inner/two.txt"), b"22").unwrap();

        match copy_call(&dir, "src", "dst", false) {
            Message::FileOk { size, .. } => assert_eq!(size, 3, "大小要含子目录里的文件"),
            other => panic!("expected FileOk, got {other:?}"),
        }
        assert_eq!(fs::read(dir.join("dst/one.txt")).unwrap(), b"1");
        assert_eq!(fs::read(dir.join("dst/inner/two.txt")).unwrap(), b"22");
        let _ = fs::remove_dir_all(&dir);
    }

    /// 把目录复制进它自己里面 = 无限递归，必须拦住。
    #[test]
    fn copying_a_directory_into_itself_is_refused() {
        let dir = temp_dir("cpself");
        fs::create_dir_all(dir.join("src")).unwrap();
        match copy_call(&dir, "src", "src/inner", false) {
            Message::Error { code, message } => {
                assert_eq!(code, ErrorCode::BadRequest);
                assert!(message.contains("自己"), "提示要说清原因：{message}");
            }
            other => panic!("expected an error, got {other:?}"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn copying_a_missing_source_reports_not_found() {
        let dir = temp_dir("cp404");
        match copy_call(&dir, "nope.txt", "x", false) {
            Message::Error { code, .. } => assert_eq!(code, ErrorCode::NotFound),
            other => panic!("expected NotFound, got {other:?}"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn relative_paths_land_under_the_receive_dir() {
        let dir = temp_dir("rel");
        let resolved = resolve(&dir, "x/y.txt").unwrap();
        assert!(resolved.starts_with(&dir), "{resolved:?} 必须在接收目录下");
        assert!(resolve(&dir, "../outside.txt").is_err());
        assert!(resolve(&dir, "nested/../../outside.txt").is_err());

        // 绝对路径原样使用。这里用平台自己的临时目录——不能写死 `/tmp/...`：
        // Windows 上 `/tmp/z.txt` 不算绝对路径（要有盘符），那个断言会挂。
        let abs_input = std::env::temp_dir().join("z.txt");
        let abs = resolve(&dir, &abs_input.to_string_lossy()).unwrap();
        assert_eq!(abs, abs_input, "绝对路径不该被拼到接收目录后面");

        let _ = fs::remove_dir_all(&dir);
    }
}
