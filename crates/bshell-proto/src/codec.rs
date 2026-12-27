//! Framing layer for the Bluetooth shell protocol.
//!
//! Every message travels in a length-prefixed frame:
//!
//! ```text
//! +----------------+----------------------------+
//! | u32 big-endian | payload (length bytes)     |
//! | payload length |                            |
//! +----------------+----------------------------+
//! ```
//!
//! A frame length of `0` is never valid: the payload must at least contain the
//! message kind and the correlation id. Frames larger than the negotiated
//! maximum (and never larger than [`MAX_FRAME_LIMIT`]) are rejected before any
//! allocation happens, so a hostile peer cannot make the server allocate
//! unbounded memory.

use std::fmt;
use std::io::{self, Read, Write};

/// Smallest frame ceiling a peer is allowed to negotiate.
pub const MIN_MAX_FRAME: u32 = 256;
/// Default frame ceiling: 1 MiB of payload.
pub const DEFAULT_MAX_FRAME: u32 = 1024 * 1024;
/// Absolute frame ceiling, enforced regardless of what a peer asks for.
pub const MAX_FRAME_LIMIT: u32 = 16 * 1024 * 1024;

/// Errors produced by the framing and message layers.
#[derive(Debug)]
pub enum CodecError {
    /// Underlying transport failed.
    Io(io::Error),
    /// The peer announced a frame bigger than the negotiated or hard ceiling.
    FrameTooLarge { len: u32, max: u32 },
    /// The payload ended before a field could be read.
    Truncated { what: &'static str },
    /// The message kind byte is not known to this protocol version.
    UnknownMessage(u8),
    /// The payload is structurally invalid.
    Malformed(String),
    /// A string field was not valid UTF-8.
    InvalidUtf8(&'static str),
    /// The payload contained bytes past the end of the last field.
    TrailingBytes { count: usize },
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CodecError::Io(e) => write!(f, "transport error: {e}"),
            CodecError::FrameTooLarge { len, max } => {
                write!(f, "frame of {len} bytes exceeds the {max} byte limit")
            }
            CodecError::Truncated { what } => write!(f, "payload truncated while reading {what}"),
            CodecError::UnknownMessage(k) => write!(f, "unknown message kind 0x{k:02x}"),
            CodecError::Malformed(m) => write!(f, "malformed payload: {m}"),
            CodecError::InvalidUtf8(what) => write!(f, "{what} is not valid UTF-8"),
            CodecError::TrailingBytes { count } => {
                write!(f, "{count} unexpected trailing byte(s) in payload")
            }
        }
    }
}

impl std::error::Error for CodecError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            CodecError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for CodecError {
    fn from(e: io::Error) -> Self {
        CodecError::Io(e)
    }
}

impl CodecError {
    /// True when the failure is a clean end of stream rather than a protocol
    /// violation, i.e. the peer simply closed the connection.
    pub fn is_eof(&self) -> bool {
        matches!(
            self,
            CodecError::Io(e) if matches!(
                e.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::BrokenPipe
            )
        )
    }
}

/// Read one frame.
///
/// Returns `Ok(None)` when the peer closed the connection cleanly before the
/// next frame started, which is the normal way a session ends.
pub fn read_frame<R: Read + ?Sized>(r: &mut R, max_frame: u32) -> Result<Option<Vec<u8>>, CodecError> {
    let max_frame = max_frame.clamp(MIN_MAX_FRAME, MAX_FRAME_LIMIT);

    let mut header = [0u8; 4];
    let mut filled = 0usize;
    while filled < header.len() {
        match r.read(&mut header[filled..]) {
            Ok(0) => {
                if filled == 0 {
                    return Ok(None);
                }
                return Err(CodecError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed inside a frame header",
                )));
            }
            Ok(n) => filled += n,
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(CodecError::Io(e)),
        }
    }

    let len = u32::from_be_bytes(header);
    if len == 0 {
        return Err(CodecError::Malformed("zero-length frame".to_string()));
    }
    if len > max_frame {
        return Err(CodecError::FrameTooLarge { len, max: max_frame });
    }

    let mut payload = vec![0u8; len as usize];
    let mut filled = 0usize;
    while filled < payload.len() {
        match r.read(&mut payload[filled..]) {
            Ok(0) => {
                return Err(CodecError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed inside a frame body",
                )))
            }
            Ok(n) => filled += n,
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(CodecError::Io(e)),
        }
    }
    Ok(Some(payload))
}

/// Write one frame and flush it, so a short-lived peer sees it immediately.
///
/// Returns the number of bytes pushed into `w`, including the length header.
pub fn write_frame<W: Write + ?Sized>(w: &mut W, payload: &[u8]) -> Result<usize, CodecError> {
    if payload.is_empty() {
        return Err(CodecError::Malformed("refusing to send an empty frame".to_string()));
    }
    if payload.len() > MAX_FRAME_LIMIT as usize {
        return Err(CodecError::FrameTooLarge {
            len: payload.len() as u32,
            max: MAX_FRAME_LIMIT,
        });
    }
    let mut buf = Vec::with_capacity(4 + payload.len());
    buf.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    buf.extend_from_slice(payload);
    w.write_all(&buf)?;
    w.flush()?;
    Ok(buf.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_frame() {
        let mut buf = Vec::new();
        write_frame(&mut buf, b"hello").unwrap();
        assert_eq!(&buf, b"\x00\x00\x00\x05hello");

        let mut cursor = io::Cursor::new(buf);
        let got = read_frame(&mut cursor, DEFAULT_MAX_FRAME).unwrap();
        assert_eq!(got.as_deref(), Some(&b"hello"[..]));
        assert!(read_frame(&mut cursor, DEFAULT_MAX_FRAME).unwrap().is_none());
    }

    #[test]
    fn clean_eof_is_none() {
        let mut cursor = io::Cursor::new(Vec::new());
        assert!(read_frame(&mut cursor, DEFAULT_MAX_FRAME).unwrap().is_none());
    }

    #[test]
    fn truncated_header_is_eof_error() {
        let mut cursor = io::Cursor::new(vec![0u8, 0u8]);
        let err = read_frame(&mut cursor, DEFAULT_MAX_FRAME).unwrap_err();
        assert!(err.is_eof(), "{err}");
    }

    #[test]
    fn truncated_body_is_eof_error() {
        let mut cursor = io::Cursor::new(b"\x00\x00\x00\x09short".to_vec());
        let err = read_frame(&mut cursor, DEFAULT_MAX_FRAME).unwrap_err();
        assert!(err.is_eof(), "{err}");
    }

    #[test]
    fn zero_length_frame_rejected() {
        let mut cursor = io::Cursor::new(b"\x00\x00\x00\x00".to_vec());
        let err = read_frame(&mut cursor, DEFAULT_MAX_FRAME).unwrap_err();
        assert!(matches!(err, CodecError::Malformed(_)), "{err}");
    }

    #[test]
    fn oversize_frame_rejected_without_allocating() {
        let mut cursor = io::Cursor::new(b"\xff\xff\xff\xff".to_vec());
        let err = read_frame(&mut cursor, 1024).unwrap_err();
        match err {
            CodecError::FrameTooLarge { len, max } => {
                assert_eq!(len, u32::MAX);
                assert_eq!(max, 1024);
            }
            other => panic!("expected FrameTooLarge, got {other}"),
        }
    }

    #[test]
    fn max_frame_is_clamped_to_hard_limit() {
        // A peer asking for an absurd ceiling still gets the hard limit applied.
        let mut cursor = io::Cursor::new(b"\x10\x00\x00\x01".to_vec());
        let err = read_frame(&mut cursor, u32::MAX).unwrap_err();
        match err {
            CodecError::FrameTooLarge { max, .. } => assert_eq!(max, MAX_FRAME_LIMIT),
            other => panic!("expected FrameTooLarge, got {other}"),
        }
    }

    #[test]
    fn empty_payload_is_never_written() {
        let mut buf = Vec::new();
        assert!(write_frame(&mut buf, b"").is_err());
        assert!(buf.is_empty());
    }
}
