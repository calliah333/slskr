//! Transfer model: direction, state flags and snapshot.

use std::fmt;
use std::net::SocketAddr;
use std::time::SystemTime;

/// Direction of a file transfer (wire values 0 and 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransferDirection {
    Download = 0,
    Upload = 1,
}

impl TransferDirection {
    /// Name as rendered by .NET (`"Download"`, `"Upload"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Download => "Download",
            Self::Upload => "Upload",
        }
    }
}

impl fmt::Display for TransferDirection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

flags! {
    /// Transfer state flags (Soulseek.NET `TransferStates`).
    ///
    /// `COMPLETED` is accompanied by exactly one disposition flag (`SUCCEEDED`,
    /// `CANCELLED`, `TIMED_OUT`, `ERRORED`, `REJECTED` or `ABORTED`); `QUEUED` by
    /// `LOCALLY` or `REMOTELY`.
    TransferState {
        REQUESTED = 1,
        QUEUED = 2,
        INITIALIZING = 4,
        IN_PROGRESS = 8,
        COMPLETED = 16,
        SUCCEEDED = 32,
        CANCELLED = 64,
        TIMED_OUT = 128,
        ERRORED = 256,
        REJECTED = 512,
        ABORTED = 1024,
        LOCALLY = 2048,
        REMOTELY = 4096,
    }
}

impl TransferState {
    /// Whether the transfer reached a terminal state.
    pub const fn is_completed(self) -> bool {
        self.contains(Self::COMPLETED)
    }
}

/// Immutable snapshot of a transfer (Soulseek.NET `Transfer`).
#[derive(Debug, Clone, PartialEq)]
pub struct Transfer {
    pub direction: TransferDirection,
    pub username: String,
    /// Remote filename (as known by the uploading peer).
    pub filename: String,
    /// Local, unique token.
    pub token: u32,
    pub state: TransferState,
    /// Total size in bytes.
    pub size: u64,
    /// Offset at which the transfer started (resume).
    pub start_offset: u64,
    /// Bytes transferred, including `start_offset`.
    pub bytes_transferred: u64,
    /// Average speed in bytes per second.
    pub average_speed: f64,
    pub start_time: Option<SystemTime>,
    pub end_time: Option<SystemTime>,
    /// Token assigned by the remote peer, if any.
    pub remote_token: Option<u32>,
    /// Endpoint of the remote peer, once known.
    pub ip_endpoint: Option<SocketAddr>,
    /// Message of the error that ended the transfer, if any.
    pub exception: Option<String>,
}

impl Transfer {
    /// New transfer with no progress.
    pub fn new(
        direction: TransferDirection,
        username: impl Into<String>,
        filename: impl Into<String>,
        token: u32,
        state: TransferState,
        size: u64,
        start_offset: u64,
    ) -> Self {
        Self {
            direction,
            username: username.into(),
            filename: filename.into(),
            token,
            state,
            size,
            start_offset,
            bytes_transferred: 0,
            average_speed: 0.0,
            start_time: None,
            end_time: None,
            remote_token: None,
            ip_endpoint: None,
            exception: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags() {
        let s = TransferState::COMPLETED | TransferState::CANCELLED;
        assert!(s.contains(TransferState::COMPLETED));
        assert!(!s.contains(TransferState::SUCCEEDED));
        assert!(s.is_completed());
    }
}
