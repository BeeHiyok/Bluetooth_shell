//! Transport plumbing shared by every session: the accepted connection and a
//! thread safe framed writer.

use std::io::{Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bshell_proto::{write_message, CodecError, Envelope, ErrorCode, Message};

use crate::logging::{Level, Logger};

/// One accepted connection split into halves, plus transport metadata.
pub struct Connection {
    pub reader: Box<dyn Read + Send>,
    pub writer: Box<dyn Write + Send>,
    /// Human readable peer description used in logs.
    pub peer: String,
    /// `"tcp"` or `"bluetooth"`.
    pub transport: &'static str,
    /// Sets/clears `SO_RCVTIMEO` on the underlying socket when supported.
    pub set_read_timeout: Option<Box<dyn Fn(Option<Duration>) + Send + Sync>>,
}

impl Connection {
    pub fn set_read_timeout(&self, timeout: Option<Duration>) {
        if let Some(f) = &self.set_read_timeout {
            f(timeout);
        }
    }
}

/// Thread safe, frame aware writer.
///
/// Every command thread streams through the same `Sender`, so frames can never
/// interleave inside a message.
#[derive(Clone)]
pub struct Sender {
    inner: Arc<Mutex<Box<dyn Write + Send>>>,
    max_frame: u32,
    log: Logger,
    bytes_out: Arc<AtomicU64>,
}

impl Sender {
    pub fn new(writer: Box<dyn Write + Send>, max_frame: u32, log: Logger) -> Sender {
        Sender {
            inner: Arc::new(Mutex::new(writer)),
            max_frame,
            log,
            bytes_out: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn bytes_out(&self) -> u64 {
        self.bytes_out.load(Ordering::Relaxed)
    }

    /// Clone of the process wide logger, for threads that only hold a `Sender`.
    pub fn logger(&self) -> Logger {
        self.log.clone()
    }

    /// Send one already built envelope.
    pub fn send(&self, env: &Envelope) -> Result<(), CodecError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match write_message(&mut *guard, env) {
            Ok(written) => {
                self.bytes_out.fetch_add(written as u64, Ordering::Relaxed);
                Ok(())
            }
            Err(e) => {
                if let CodecError::FrameTooLarge { len, max } = &e {
                    crate::logf!(
                        self.log,
                        Level::Warn,
                        "dropping {len} byte message: exceeds the {max} byte frame budget"
                    );
                }
                Err(e)
            }
        }
    }

    /// Convenience wrapper: send `message` under correlation `id`.
    pub fn send_message(&self, id: u32, message: Message) -> Result<(), CodecError> {
        self.send(&Envelope::new(id, message))
    }

    /// Send an `ERROR` and swallow transport failures (the connection is gone
    /// anyway if this fails).
    pub fn error(&self, id: u32, code: ErrorCode, message: impl Into<String>) -> bool {
        self.send_message(
            id,
            Message::Error {
                code,
                message: message.into(),
            },
        )
        .is_ok()
    }

    /// Maximum payload we may emit.
    pub fn max_frame(&self) -> u32 {
        self.max_frame
    }
}

/// Compare two secrets without an early exit, to avoid leaking the token
/// through response timing.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        // Length is not secret: the server prints its own token length.
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use bshell_proto::read_message;
    use std::io::Cursor;

    #[test]
    fn constant_time_eq_matches_normal_equality() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn sender_produces_readable_frames() {
        let log = Logger::silent();
        let buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));

        struct Shared(Arc<Mutex<Vec<u8>>>);
        impl Write for Shared {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let sender = Sender::new(Box::new(Shared(buf.clone())), 4096, log);
        sender
            .send_message(9, Message::Stdout { data: b"chunk".to_vec() })
            .unwrap();
        sender.error(9, ErrorCode::Denied, "nope");

        let bytes = buf.lock().unwrap().clone();
        let mut cursor = Cursor::new(bytes);
        let first = read_message(&mut cursor, 4096).unwrap().unwrap();
        assert_eq!(first.id, 9);
        assert_eq!(first.message, Message::Stdout { data: b"chunk".to_vec() });
        let second = read_message(&mut cursor, 4096).unwrap().unwrap();
        assert!(matches!(
            second.message,
            Message::Error { code: ErrorCode::Denied, .. }
        ));
        assert!(read_message(&mut cursor, 4096).unwrap().is_none());
    }
}
