//! Windows WinFsp local control plane (named pipe) and upload monitor wire
//! types.
//!
//! Reuses the JSON framing limits of the Unix control plane, but transports
//! frames over `\\.\pipe\brewfs-winfsp-<pid>` so `brewfs-winfsp status` can
//! talk to a live mount from another process.

pub mod cli;
pub mod client;
pub mod protocol;
pub mod registry;
pub(crate) mod server;
