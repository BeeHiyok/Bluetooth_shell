//! Windows specific helpers.

#[cfg(windows)]
pub mod bt;
#[cfg(windows)]
pub mod console;
#[cfg(windows)]
pub mod job;

#[cfg(windows)]
pub use job::{terminate_pid, ProcessTree};

#[cfg(not(windows))]
pub use crate::posix::{terminate_pid, ProcessTree};
