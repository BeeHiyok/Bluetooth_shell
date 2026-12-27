//! Execution engine and session handling for the Bluetooth shell server.
//!
//! The crate knows nothing about Bluetooth or TCP: a transport hands it a
//! [`stream::Connection`] and [`session::serve`] runs the protocol to
//! completion on that connection. That keeps the interesting logic (command
//! execution, streaming, cancellation, timeouts) testable over a plain
//! loopback socket.
//!
//! It is cross platform: the only OS specific pieces are
//!
//! * [`win`] — Windows job objects, the console ctrl handler, the Winsock
//!   Bluetooth server, and
//! * [`posix`] — the same process-tree termination built out of process groups,
//!   used by the Android server.
//!
//! Everything else (protocol session handling, command spawning, output
//! transcoding, policy, logging) is shared, so the Android execution end runs
//! the exact code the Windows one does.

pub mod config;
pub mod encoding;
pub mod exec;
pub mod file;
pub mod logging;
pub mod policy;
pub mod registry;
pub mod session;
pub mod stream;
pub mod tcp;
pub mod transfer;
pub mod wifi;
pub mod win;

#[cfg(unix)]
pub mod posix;

pub use config::{Elevation, ModePolicy, ServerConfig, ShellKind, ShellProgram};
pub use encoding::{Encoding, StreamDecoder};
pub use logging::{Level, Logger};
pub use policy::Policy;
pub use registry::{
    attach_token_from_hex, attach_token_hex, new_attach_token, new_session_id, AttachToken,
    LiveSession, SessionInit, SessionRegistry, SessionSink, DEFAULT_RING_BYTES, MAX_REPLAY_BYTES,
    REPLAY_CHUNK,
};
pub use session::{serve, ServerRuntime, SessionStats};
pub use stream::{constant_time_eq, Connection, Sender};
pub use transfer::{split_ranges, TransferState, MAX_THREADS};
pub use wifi::WifiListener;

pub use bshell_proto::SessionMode;
