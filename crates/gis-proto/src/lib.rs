//! The socket protocol between `gisd` and its clients: one JSON object per
//! line, and binary frames for terminal bytes, on one Unix socket.

mod client;
mod frame;
mod message;

use std::path::PathBuf;

pub use client::{Client, ClientError, DaemonHello};
pub use frame::{FRAME_MARKER, Frame};
pub use message::{ClientMessage, DaemonMessage, Incoming, Outcome, read_incoming, write_message};

pub const PROTOCOL_VERSION: u32 = 1;

/// The daemon's socket: `GIS_SOCKET` when set, else the platform's default.
/// Linux adds its own default here and changes no caller.
pub fn socket_path() -> PathBuf {
    if let Some(path) = std::env::var_os("GIS_SOCKET").filter(|path| !path.is_empty()) {
        return PathBuf::from(path);
    }
    let home = std::env::var_os("HOME").unwrap_or_default();
    PathBuf::from(home).join("Library/Application Support/ghostinshell/gisd.sock")
}
