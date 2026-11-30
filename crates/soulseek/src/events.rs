//! Client events delivered over [`crate::SoulseekClient::subscribe`].

use std::net::SocketAddr;
use std::sync::Arc;

use crate::error::Error;
use crate::model::{
    ClientState, DistributedNetworkInfo, PrivateMessage, RoomMessage, RoomTicker, Transfer,
    TransferState, UserData, UserStatistics, UserStatus,
};
use crate::options::DiagnosticLevel;

/// One variant per Soulseek.NET `ISoulseekClient` event (plus diagnostics).
#[derive(Clone, Debug)]
pub enum Event {
    /// Browse response data received.
    BrowseProgressUpdated {
        username: String,
        bytes_transferred: u64,
        size: u64,
    },
    /// The server connection was established.
    Connected,
    /// The server connection was closed; `error` is the cause, if any
    /// (e.g. [`Error::KickedFromServer`]).
    Disconnected {
        message: String,
        error: Option<Arc<Error>>,
    },
    DistributedChildDisconnected {
        username: String,
        ip_endpoint: SocketAddr,
    },
    DistributedNetworkStateChanged(DistributedNetworkInfo),
    DistributedParentAdopted {
        username: String,
        ip_endpoint: SocketAddr,
        branch_level: u32,
        branch_root: String,
    },
    ExcludedSearchPhrasesReceived(Vec<String>),
    /// Another client logged in with the same username.
    KickedFromServer,
    LoggedIn,
    PrivateMessageReceived(PrivateMessage),
    PrivateRoomModerationAdded(String),
    PrivateRoomModerationRemoved(String),
    PrivilegedUserListReceived(Vec<String>),
    PromotedToDistributedBranchRoot,
    /// A user (possibly us) joined a room.
    RoomJoined {
        room: String,
        username: String,
        user_data: Option<UserData>,
    },
    RoomLeft {
        room: String,
        username: String,
    },
    RoomMessageReceived(RoomMessage),
    RoomTickerAdded {
        room: String,
        ticker: RoomTicker,
    },
    RoomTickerListReceived {
        room: String,
        tickers: Vec<RoomTicker>,
    },
    RoomTickerRemoved {
        room: String,
        username: String,
    },
    StateChanged {
        previous: ClientState,
        state: ClientState,
        message: Option<String>,
        error: Option<Arc<Error>>,
    },
    TransferStateChanged {
        previous: TransferState,
        transfer: Transfer,
    },
    UserStatisticsChanged(UserStatistics),
    /// Status of a watched user changed.
    UserStatusChanged(UserStatus),
    /// Diagnostic message at or below the configured minimum level.
    DiagnosticGenerated {
        level: DiagnosticLevel,
        message: String,
    },
}
