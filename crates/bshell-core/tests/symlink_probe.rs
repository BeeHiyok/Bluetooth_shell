//! 一次性探针：确认 `DirEntry::metadata()` 对符号链接的语义。
//!
//! 为什么要单独写它 ✗：安卓上「`/sdcard` 不显示」这条缺陷，修复方向完全取决于
//! 这一个事实 —— 跟随链接 ⇒ 解析失败走 `Err` ✓；不跟随 ⇒ `is_dir()` 为假 ✓。
//! 我不靠文档推断 ✓ 直接跑一遍 ✓。
//!
//! 跑法：cargo test -p bshell-core --test symlink_probe -- --nocapture

use std::fs;

#[test]
fn does_direntry_metadata_follow_symlinks() {
    let base = std::env::temp_dir().join(format!("bsh-symprobe-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(base.join("realdir")).expect("mkdir realdir");
    fs::write(base.join("real.txt"), b"x").expect("write real.txt");

    let linkdir = base.join("linkdir");
    let linkfile = base.join("linkfile");

    // 造链接。Windows 要开发者模式/管理员；失败就跳过（这个探针只在能建链接时有意义）。
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(base.join("realdir"), &linkdir).expect("symlink dir");
        std::os::unix::fs::symlink(base.join("real.txt"), &linkfile).expect("symlink file");
    }
    #[cfg(windows)]
    {
        if std::os::windows::fs::symlink_dir(base.join("realdir"), &linkdir).is_err() {
            eprintln!("跳过：这台机器建不了符号链接（需要开发者模式）");
            return;
        }
        let _ = std::os::windows::fs::symlink_file(base.join("real.txt"), &linkfile);
    }

    for item in fs::read_dir(&base).expect("read_dir").flatten() {
        let name = item.file_name().to_string_lossy().into_owned();
        let meta = item.metadata();
        let sym = fs::symlink_metadata(item.path());
        match meta {
            Ok(m) => println!(
                "{name}: metadata OK, is_dir={}, is_symlink={} | symlink_metadata is_dir={}",
                m.is_dir(),
                m.file_type().is_symlink(),
                sym.map(|s| s.is_dir()).unwrap_or(false)
            ),
            Err(e) => println!("{name}: metadata ERR ({e})"),
        }
    }

    let _ = fs::remove_dir_all(&base);
}
