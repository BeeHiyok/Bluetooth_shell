//! Wire protocol shared by the Windows execution end and the client (Android or
//! desktop).
//!
//! The crate is deliberately dependency free so it can be compiled for the
//! Android NDK as well as for Windows.
//!
//! ```text
//!   client                                   server (Windows)
//!     |  HELLO {version, token, mode}              |
//!     |------------------------------------------->|
//!     |  HELLO_OK {version, mode, cwd, shell}      |
//!     |<-------------------------------------------|
//!     |  EXEC {cmd}   (id = 7)                     |
//!     |------------------------------------------->|
//!     |  STDOUT {..}  (id = 7)                     |
//!     |<-------------------------------------------|
//!     |  STDERR {..}  (id = 7)                     |
//!     |<-------------------------------------------|
//!     |  EXIT {code, duration} (id = 7)            |
//!     |<-------------------------------------------|
//! ```
//!
//! Every message after the handshake carries the correlation id of the request
//! it belongs to, so a single connection can stream several commands at once.

pub mod codec;
pub mod message;

pub use codec::{
    read_frame, write_frame, CodecError, DEFAULT_MAX_FRAME, MAX_FRAME_LIMIT, MIN_MAX_FRAME,
};
pub use message::{Elevate, 
    decode_payload, encode_payload, kind_name, read_message, take_frame, write_message, Envelope,
    ErrorCode, ExitFlags, FileEntry, Message, SessionMode, SessionInfo, ATTACH_TOKEN_LEN,
    DEFAULT_SERVICE_NAME, KEEPALIVE_PROTOCOL_VERSION, MIN_PROTOCOL_VERSION, PROTOCOL_VERSION,
    SPP_UUID,
};

/// Maximum size of a single command line the server will accept.
pub const MAX_COMMAND_BYTES: usize = 32 * 1024;
/// Maximum number of environment overrides accepted in one `EXEC`.
pub const MAX_ENV_VARS: usize = 64;
/// Maximum number of bytes accepted in one `STDIN` chunk.
pub const MAX_STDIN_CHUNK: usize = 256 * 1024;

/// Sentinel for `EXEC.timeout_ms` meaning "this command must never time out",
/// overriding whatever default the server would otherwise apply.
///
/// The three values are:
///
/// | `timeout_ms`      | meaning                                    |
/// |-------------------|--------------------------------------------|
/// | `0`               | no preference, use the server's default    |
/// | `1 ..= u32::MAX-1`| time out this command after that many ms   |
/// | [`TIMEOUT_NONE`]  | never time this command out                |
///
/// A server configured with a hard ceiling (`--max-timeout-ms`) still caps
/// this, because that is an explicit administrative policy.
pub const TIMEOUT_NONE: u32 = u32::MAX;
