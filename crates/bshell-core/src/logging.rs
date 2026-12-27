//! Tiny dependency-free logger.
//!
//! Writes `YYYY-MM-DDTHH:MM:SSZ LEVEL message` lines to stderr and, optionally,
//! to a file. Timestamps are UTC and formatted without pulling in a date crate.

use std::fmt;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// Log severity. Higher numbers are more verbose.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
#[repr(u8)]
pub enum Level {
    Error = 1,
    Warn = 2,
    Info = 3,
    Debug = 4,
    Trace = 5,
}

impl Level {
    pub fn from_name(s: &str) -> Option<Level> {
        Some(match s.to_ascii_lowercase().as_str() {
            "error" | "err" => Level::Error,
            "warn" | "warning" => Level::Warn,
            "info" => Level::Info,
            "debug" => Level::Debug,
            "trace" => Level::Trace,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Level::Error => "ERROR",
            Level::Warn => "WARN ",
            Level::Info => "INFO ",
            Level::Debug => "DEBUG",
            Level::Trace => "TRACE",
        }
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name().trim_end())
    }
}

struct Inner {
    level: AtomicU8,
    to_stderr: bool,
    file: Mutex<Option<std::fs::File>>,
}

/// Cheap to clone handle to the process wide log sink.
#[derive(Clone)]
pub struct Logger {
    inner: Arc<Inner>,
}

impl Logger {
    pub fn new(level: Level, to_stderr: bool) -> Self {
        Logger {
            inner: Arc::new(Inner {
                level: AtomicU8::new(level as u8),
                to_stderr,
                file: Mutex::new(None),
            }),
        }
    }

    /// Attach a log file. Existing content is appended to.
    pub fn with_file(self, path: &Path) -> std::io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        *self.inner.file.lock().unwrap_or_else(|e| e.into_inner()) = Some(file);
        Ok(self)
    }

    /// A logger that swallows everything, useful in tests.
    pub fn silent() -> Self {
        Logger::new(Level::Error, false)
    }

    pub fn set_level(&self, level: Level) {
        self.inner.level.store(level as u8, Ordering::Relaxed);
    }

    pub fn level(&self) -> Level {
        match self.inner.level.load(Ordering::Relaxed) {
            1 => Level::Error,
            2 => Level::Warn,
            3 => Level::Info,
            4 => Level::Debug,
            _ => Level::Trace,
        }
    }

    #[inline]
    pub fn enabled(&self, level: Level) -> bool {
        level as u8 <= self.inner.level.load(Ordering::Relaxed)
    }

    pub fn log(&self, level: Level, args: fmt::Arguments<'_>) {
        if !self.enabled(level) {
            return;
        }
        let line = format!("{} {} {}\n", timestamp(), level.name(), args);
        if self.inner.to_stderr {
            let _ = std::io::stderr().write_all(line.as_bytes());
        }
        if let Some(file) = self
            .inner
            .file
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            let _ = file.write_all(line.as_bytes());
            let _ = file.flush();
        }
    }

    pub fn error(&self, args: fmt::Arguments<'_>) {
        self.log(Level::Error, args);
    }
    pub fn warn(&self, args: fmt::Arguments<'_>) {
        self.log(Level::Warn, args);
    }
    pub fn info(&self, args: fmt::Arguments<'_>) {
        self.log(Level::Info, args);
    }
    pub fn debug(&self, args: fmt::Arguments<'_>) {
        self.log(Level::Debug, args);
    }
    pub fn trace(&self, args: fmt::Arguments<'_>) {
        self.log(Level::Trace, args);
    }
}

/// Log only when the level is enabled, avoiding the formatting cost otherwise.
#[macro_export]
macro_rules! logf {
    ($logger:expr, $level:expr, $($arg:tt)*) => {{
        let __l = &$logger;
        if __l.enabled($level) {
            __l.log($level, format_args!($($arg)*));
        }
    }};
}

/// RFC3339-ish UTC timestamp, second resolution, no external crates.
pub fn timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (y, mo, d, h, mi, s) = civil_from_unix(secs as i64);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

/// Convert a Unix timestamp to a civil UTC date/time.
///
/// Howard Hinnant's `civil_from_days` algorithm, valid for the whole range we
/// care about.
fn civil_from_unix(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (h, mi, s) = (
        (rem / 3600) as u32,
        ((rem % 3600) / 60) as u32,
        (rem % 60) as u32,
    );

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d, h, mi, s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn level_parsing() {
        assert_eq!(Level::from_name("info"), Some(Level::Info));
        assert_eq!(Level::from_name("TRACE"), Some(Level::Trace));
        assert_eq!(Level::from_name("nope"), None);
        assert!(Level::Error < Level::Trace);
    }

    #[test]
    fn timestamp_has_expected_shape() {
        let t = timestamp();
        assert_eq!(t.len(), 20, "{t}");
        assert!(t.ends_with('Z'));
        assert_eq!(&t[4..5], "-");
        assert_eq!(&t[10..11], "T");
    }

    #[test]
    fn civil_conversion_matches_known_values() {
        assert_eq!(civil_from_unix(0), (1970, 1, 1, 0, 0, 0));
        // 2001-09-09T01:46:40Z, the classic 1e9 timestamp.
        assert_eq!(civil_from_unix(1_000_000_000), (2001, 9, 9, 1, 46, 40));
        // Leap day.
        assert_eq!(civil_from_unix(1_582_934_400), (2020, 2, 29, 0, 0, 0));
    }

    #[test]
    fn level_filter_suppresses_lower_priorities() {
        let logger = Logger::new(Level::Info, false);
        assert!(logger.enabled(Level::Error));
        assert!(logger.enabled(Level::Warn));
        assert!(logger.enabled(Level::Info));
        assert!(!logger.enabled(Level::Debug));
        assert!(!logger.enabled(Level::Trace));

        logger.set_level(Level::Trace);
        assert!(logger.enabled(Level::Trace));
        assert_eq!(logger.level(), Level::Trace);
    }
}
