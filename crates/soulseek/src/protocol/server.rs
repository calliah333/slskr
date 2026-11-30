//! Server messages (client <-> Soulseek server).

use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::{BufMut, Bytes, BytesMut};
use md5::{Digest, Md5};

use crate::model::{
    PrivateMessage, PrivilegeNotification, RoomData, RoomInfo, RoomList, RoomMessage, RoomTicker,
    UserData, UserPresence, UserStatistics, UserStatus,
};
use crate::protocol::codec::{MessageBuilder, MessageReader, ProtocolError};
use crate::protocol::codes::ServerCode;

/// Protocol major version sent at login.
pub const MAJOR_VERSION: u32 = 170;

/// Username of the server administrator for private messages.
pub const SERVER_USERNAME: &str = "server";

/// A primitive that can be written to / read from a message.
trait Field: Sized {
    fn put(&self, b: &mut MessageBuilder);
    fn get(r: &mut MessageReader) -> Result<Self, ProtocolError>;
}

impl Field for String {
    fn put(&self, b: &mut MessageBuilder) {
        b.string(self);
    }
    fn get(r: &mut MessageReader) -> Result<Self, ProtocolError> {
        r.string()
    }
}

impl Field for u32 {
    fn put(&self, b: &mut MessageBuilder) {
        b.u32(*self);
    }
    fn get(r: &mut MessageReader) -> Result<Self, ProtocolError> {
        r.u32()
    }
}

impl Field for i32 {
    fn put(&self, b: &mut MessageBuilder) {
        b.i32(*self);
    }
    fn get(r: &mut MessageReader) -> Result<Self, ProtocolError> {
        r.i32()
    }
}

impl Field for bool {
    fn put(&self, b: &mut MessageBuilder) {
        b.u8(u8::from(*self));
    }
    fn get(r: &mut MessageReader) -> Result<Self, ProtocolError> {
        Ok(r.u8()? > 0)
    }
}

impl Field for UserPresence {
    fn put(&self, b: &mut MessageBuilder) {
        b.u32(self.as_u32());
    }
    fn get(r: &mut MessageReader) -> Result<Self, ProtocolError> {
        Ok(UserPresence::from_u32(r.u32()?))
    }
}

fn builder(code: ServerCode) -> MessageBuilder {
    let mut b = MessageBuilder::new();
    b.code_u32(code as u32);
    b
}

fn read_strings(r: &mut MessageReader) -> Result<Vec<String>, ProtocolError> {
    let n = r.u32()? as usize;
    let mut v = Vec::with_capacity(n.min(4096));
    for _ in 0..n {
        v.push(r.string()?);
    }
    Ok(v)
}

fn write_strings(b: &mut MessageBuilder, v: &[String]) {
    b.u32(v.len() as u32);
    for s in v {
        b.string(s);
    }
}

fn read_port(r: &mut MessageReader) -> Result<u16, ProtocolError> {
    let p = r.u32()?;
    u16::try_from(p).map_err(|_| ProtocolError::Invalid(format!("port out of range: {p}")))
}

/// Defines a message made of primitive fields with `to_bytes` and `decode`.
macro_rules! message {
    ($(#[$m:meta])* $name:ident = $code:ident { $($(#[$fm:meta])* $field:ident : $ty:ty),* $(,)? }) => {
        $(#[$m])*
        #[derive(Debug, Clone, PartialEq, Eq, Default)]
        pub struct $name {
            $($(#[$fm])* pub $field: $ty,)*
        }

        impl $name {
            /// Wire code of this message.
            pub const CODE: ServerCode = ServerCode::$code;

            /// Serializes into a length-prefixed frame.
            pub fn to_bytes(&self) -> Bytes {
                #[allow(unused_mut)]
                let mut b = builder(ServerCode::$code);
                $(Field::put(&self.$field, &mut b);)*
                b.build()
            }

            /// Decodes from a reader positioned after the code.
            #[allow(unused_variables)]
            pub fn decode(r: &mut MessageReader) -> Result<Self, ProtocolError> {
                Ok(Self { $($field: <$ty as Field>::get(r)?,)* })
            }
        }
    };
}

// ---------------------------------------------------------------------------
// Login / session
// ---------------------------------------------------------------------------

/// Login request (code 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
    pub minor_version: u32,
}

impl LoginRequest {
    pub fn new(
        username: impl Into<String>,
        password: impl Into<String>,
        minor_version: u32,
    ) -> Self {
        Self {
            username: username.into(),
            password: password.into(),
            minor_version,
        }
    }

    /// Lowercase hex MD5 of `username + password`.
    pub fn hash(&self) -> String {
        let mut h = Md5::new();
        h.update(self.username.as_bytes());
        h.update(self.password.as_bytes());
        format!("{:x}", h.finalize())
    }

    pub fn to_bytes(&self) -> Bytes {
        let mut b = builder(ServerCode::Login);
        b.string(&self.username)
            .string(&self.password)
            .u32(MAJOR_VERSION)
            .string(&self.hash())
            .u32(self.minor_version);
        b.build()
    }
}

/// Login response (code 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginResponse {
    pub succeeded: bool,
    pub message: String,
    pub ip_address: Option<Ipv4Addr>,
    pub hash: Option<String>,
    pub is_supporter: bool,
}

impl LoginResponse {
    pub fn decode(r: &mut MessageReader) -> Result<Self, ProtocolError> {
        let succeeded = r.u8()? == 1;
        let mut message = r.string()?;
        let mut ip_address = None;
        let mut hash = None;
        let mut is_supporter = false;
        if succeeded {
            ip_address = Some(r.ip()?);
            hash = Some(r.string()?);
            if r.has_remaining() {
                is_supporter = r.u8()? == 1;
            }
        } else if r.has_remaining() {
            let detail = r.string()?;
            if !detail.trim().is_empty() {
                message.push_str(": ");
                message.push_str(&detail);
            }
        }
        Ok(Self {
            succeeded,
            message,
            ip_address,
            hash,
            is_supporter,
        })
    }
}

message! {
    /// Sets the port we listen on (code 2).
    SetListenPortCommand = SetListenPort { port: u32 }
}
message! {
    /// Sets our online status (code 28).
    SetOnlineStatusCommand = SetOnlineStatus { status: UserPresence }
}
message! {
    /// Keepalive ping (code 32), both directions.
    ServerPing = Ping {}
}
message! {
    /// Reports shared directory and file counts (code 35).
    SetSharedCountsCommand = SharedFoldersAndFiles { directory_count: u32, file_count: u32 }
}
message! {
    /// Reports our upload speed (code 121).
    SendUploadSpeedCommand = SendUploadSpeed { speed: u32 }
}

// ---------------------------------------------------------------------------
// Users
// ---------------------------------------------------------------------------

message! {
    /// Requests a user's address (code 3).
    UserAddressRequest = GetPeerAddress { username: String }
}

/// A user's address (code 3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserAddressResponse {
    pub username: String,
    pub ip_address: Ipv4Addr,
    pub port: u16,
}

impl UserAddressResponse {
    pub fn endpoint(&self) -> SocketAddrV4 {
        SocketAddrV4::new(self.ip_address, self.port)
    }

    pub fn decode(r: &mut MessageReader) -> Result<Self, ProtocolError> {
        let username = r.string()?;
        let ip_address = r.ip()?;
        let port = read_port(r)?;
        Ok(Self {
            username,
            ip_address,
            port,
        })
    }
}

message! {
    /// Starts watching a user (code 5).
    WatchUserRequest = WatchUser { username: String }
}

/// Watch user response (code 5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchUserResponse {
    pub username: String,
    pub exists: bool,
    pub user_data: Option<UserData>,
}

impl WatchUserResponse {
    pub fn decode(r: &mut MessageReader) -> Result<Self, ProtocolError> {
        let username = r.string()?;
        let exists = r.u8()? > 0;
        let mut user_data = None;
        if exists {
            let status = UserPresence::get(r)?;
            let average_speed = r.u32()?;
            let upload_count = r.u64()?;
            let file_count = r.u32()?;
            let directory_count = r.u32()?;
            let country_code = if r.has_remaining() {
                Some(r.string()?)
            } else {
                None
            };
            user_data = Some(UserData {
                username: username.clone(),
                status,
                average_speed,
                upload_count,
                file_count,
                directory_count,
                country_code,
                slots_free: None,
            });
        }
        Ok(Self {
            username,
            exists,
            user_data,
        })
    }
}

message! {
    /// Requests a user's status (code 7).
    UserStatusRequest = GetStatus { username: String }
}

impl UserStatus {
    /// Decodes a GetStatus (7) response.
    pub fn decode(r: &mut MessageReader) -> Result<Self, ProtocolError> {
        let username = r.string()?;
        let presence = UserPresence::get(r)?;
        let is_privileged = if r.has_remaining() {
            r.u8()? > 0
        } else {
            false
        };
        Ok(Self {
            username,
            presence,
            is_privileged,
        })
    }
}

message! {
    /// Requests a user's statistics (code 36).
    UserStatisticsRequest = GetUserStats { username: String }
}

impl UserStatistics {
    /// Decodes a GetUserStats (36) response.
    pub fn decode(r: &mut MessageReader) -> Result<Self, ProtocolError> {
        Ok(Self {
            username: r.string()?,
            average_speed: r.u32()?,
            upload_count: r.u64()?,
            file_count: r.u32()?,
            directory_count: r.u32()?,
        })
    }
}

// ---------------------------------------------------------------------------
// Peer connections
// ---------------------------------------------------------------------------

message! {
    /// Asks the server to have a peer connect to us (code 18).
    ConnectToPeerRequest = ConnectToPeer {
        token: u32,
        username: String,
        /// Connection type: "P", "F" or "D".
        connection_type: String,
    }
}

/// A peer asks us to connect to it (code 18).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectToPeerResponse {
    pub username: String,
    pub connection_type: String,
    pub ip_address: Ipv4Addr,
    pub port: u16,
    pub token: u32,
    pub is_privileged: bool,
}

impl ConnectToPeerResponse {
    pub fn endpoint(&self) -> SocketAddrV4 {
        SocketAddrV4::new(self.ip_address, self.port)
    }

    pub fn decode(r: &mut MessageReader) -> Result<Self, ProtocolError> {
        let username = r.string()?;
        let connection_type = r.string()?;
        let ip_address = r.ip()?;
        let port = read_port(r)?;
        let token = r.u32()?;
        let is_privileged = if r.has_remaining() {
            r.u8()? > 0
        } else {
            false
        };
        Ok(Self {
            username,
            connection_type,
            ip_address,
            port,
            token,
            is_privileged,
        })
    }
}

/// Failed to connect to a peer (code 1001), both directions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CannotConnect {
    pub token: u32,
    pub username: Option<String>,
}

impl CannotConnect {
    pub fn to_bytes(&self) -> Bytes {
        let mut b = builder(ServerCode::CannotConnect);
        b.u32(self.token);
        if let Some(u) = self.username.as_deref().filter(|u| !u.is_empty()) {
            b.string(u);
        }
        b.build()
    }

    pub fn decode(r: &mut MessageReader) -> Result<Self, ProtocolError> {
        let token = r.u32()?;
        let username = if r.has_remaining() {
            Some(r.string()?)
        } else {
            None
        };
        Ok(Self { token, username })
    }
}

// ---------------------------------------------------------------------------
// Private messages
// ---------------------------------------------------------------------------

message! {
    /// Sends a private message (code 22).
    PrivateMessageCommand = PrivateMessage { username: String, message: String }
}
message! {
    /// Acknowledges a private message (code 23).
    AcknowledgePrivateMessageCommand = AcknowledgePrivateMessage { id: u32 }
}

impl PrivateMessage {
    /// Decodes an incoming PrivateMessage (22).
    pub fn decode(r: &mut MessageReader) -> Result<Self, ProtocolError> {
        let id = r.u32()?;
        let seconds = r.u32()?;
        let username = r.string()?;
        let message = r.string()?;
        let replayed = if r.has_remaining() {
            r.u8()? != 1
        } else {
            false
        };
        Ok(Self {
            id,
            timestamp: UNIX_EPOCH + Duration::from_secs(u64::from(seconds)),
            is_admin: username == SERVER_USERNAME,
            username,
            message,
            replayed,
        })
    }

    /// Encodes as the server would send it (for tests/tools).
    pub fn to_bytes(&self) -> Bytes {
        let secs = self
            .timestamp
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as u32)
            .unwrap_or(0);
        let mut b = builder(ServerCode::PrivateMessage);
        b.u32(self.id)
            .u32(secs)
            .string(&self.username)
            .string(&self.message)
            .u8(u8::from(!self.replayed));
        b.build()
    }
}

// ---------------------------------------------------------------------------
// Rooms
// ---------------------------------------------------------------------------

message! {
    /// Says something in a chat room (code 13).
    RoomMessageCommand = SayInChatRoom { room_name: String, message: String }
}

impl RoomMessage {
    /// Decodes SayInChatRoom (13) or PublicChat (152).
    pub fn decode(r: &mut MessageReader) -> Result<Self, ProtocolError> {
        Ok(Self {
            room: r.string()?,
            username: r.string()?,
            message: r.string()?,
        })
    }
}

/// Joins a room (code 14).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct JoinRoomRequest {
    pub room_name: String,
    pub is_private: bool,
}

impl JoinRoomRequest {
    pub fn to_bytes(&self) -> Bytes {
        let mut b = builder(ServerCode::JoinRoom);
        b.string(&self.room_name).u32(u32::from(self.is_private));
        b.build()
    }
}

impl RoomData {
    /// Decodes a JoinRoom (14) response.
    pub fn decode(r: &mut MessageReader) -> Result<Self, ProtocolError> {
        let name = r.string()?;
        let names = read_strings(r)?;

        let n = r.u32()? as usize;
        let mut statuses = Vec::with_capacity(n.min(4096));
        for _ in 0..n {
            statuses.push(UserPresence::get(r)?);
        }

        let n = r.u32()? as usize;
        let mut stats = Vec::with_capacity(n.min(4096));
        for _ in 0..n {
            stats.push((r.u32()?, r.u64()?, r.u32()?, r.u32()?));
        }

        let n = r.u32()? as usize;
        let mut slots = Vec::with_capacity(n.min(4096));
        for _ in 0..n {
            slots.push(r.u32()?);
        }

        let countries = read_strings(r)?;

        let users = names
            .into_iter()
            .enumerate()
            .map(|(i, username)| {
                let (average_speed, upload_count, file_count, directory_count) =
                    stats.get(i).copied().unwrap_or_default();
                UserData {
                    username,
                    status: statuses.get(i).copied().unwrap_or_default(),
                    average_speed,
                    upload_count,
                    file_count,
                    directory_count,
                    country_code: countries.get(i).cloned(),
                    slots_free: slots.get(i).copied(),
                }
            })
            .collect();

        let (owner, operators) = if r.has_remaining() {
            (Some(r.string()?), read_strings(r)?)
        } else {
            (None, Vec::new())
        };

        Ok(Self {
            name,
            users,
            is_private: owner.is_some(),
            owner,
            operators,
        })
    }

    /// Encodes as the server would send it (for tests/tools).
    pub fn to_bytes(&self) -> Bytes {
        let mut b = builder(ServerCode::JoinRoom);
        b.string(&self.name);
        b.u32(self.users.len() as u32);
        for u in &self.users {
            b.string(&u.username);
        }
        b.u32(self.users.len() as u32);
        for u in &self.users {
            b.u32(u.status.as_u32());
        }
        b.u32(self.users.len() as u32);
        for u in &self.users {
            b.u32(u.average_speed)
                .u64(u.upload_count)
                .u32(u.file_count)
                .u32(u.directory_count);
        }
        b.u32(self.users.len() as u32);
        for u in &self.users {
            b.u32(u.slots_free.unwrap_or(0));
        }
        b.u32(self.users.len() as u32);
        for u in &self.users {
            b.string(u.country_code.as_deref().unwrap_or(""));
        }
        if let Some(owner) = &self.owner {
            b.string(owner);
            write_strings(&mut b, &self.operators);
        }
        b.build()
    }
}

message! {
    /// Leaves a room (code 15).
    LeaveRoomRequest = LeaveRoom { room_name: String }
}
message! {
    /// Confirmation of leaving a room (code 15).
    LeaveRoomResponse = LeaveRoom { room_name: String }
}

/// A user joined a room (code 16).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserJoinedRoomNotification {
    pub room_name: String,
    pub user_data: UserData,
}

impl UserJoinedRoomNotification {
    pub fn decode(r: &mut MessageReader) -> Result<Self, ProtocolError> {
        let room_name = r.string()?;
        let username = r.string()?;
        let status = UserPresence::get(r)?;
        let average_speed = r.u32()?;
        let upload_count = r.u64()?;
        let file_count = r.u32()?;
        let directory_count = r.u32()?;
        let slots_free = r.u32()?;
        let country_code = if r.has_remaining() {
            Some(r.string()?)
        } else {
            None
        };
        Ok(Self {
            room_name,
            user_data: UserData {
                username,
                status,
                average_speed,
                upload_count,
                file_count,
                directory_count,
                country_code,
                slots_free: Some(slots_free),
            },
        })
    }
}

message! {
    /// A user left a room (code 17).
    UserLeftRoomNotification = UserLeftRoom { room_name: String, username: String }
}
message! {
    /// Requests the room list (code 64).
    RoomListRequest = RoomList {}
}

fn read_room_info_list(r: &mut MessageReader) -> Result<Vec<RoomInfo>, ProtocolError> {
    let names = read_strings(r)?;
    let n = r.u32()? as usize;
    let mut counts = Vec::with_capacity(n.min(4096));
    for _ in 0..n {
        counts.push(r.u32()?);
    }
    Ok(names
        .into_iter()
        .enumerate()
        .map(|(i, name)| RoomInfo::with_count(name, counts.get(i).copied().unwrap_or(0)))
        .collect())
}

fn write_room_info_list(b: &mut MessageBuilder, rooms: &[RoomInfo]) {
    b.u32(rooms.len() as u32);
    for room in rooms {
        b.string(&room.name);
    }
    b.u32(rooms.len() as u32);
    for room in rooms {
        b.u32(room.user_count);
    }
}

impl RoomList {
    /// Decodes a RoomList (64) response.
    pub fn decode(r: &mut MessageReader) -> Result<Self, ProtocolError> {
        let public = read_room_info_list(r)?;
        let owned = if r.has_remaining() {
            read_room_info_list(r)?
        } else {
            Vec::new()
        };
        let private = if r.has_remaining() {
            read_room_info_list(r)?
        } else {
            Vec::new()
        };
        let moderated_rooms = if r.has_remaining() {
            read_strings(r)?
                .into_iter()
                .map(|n| RoomInfo::with_count(n, 0))
                .collect()
        } else {
            Vec::new()
        };
        Ok(Self {
            public,
            private,
            owned,
            moderated_rooms,
        })
    }

    /// Encodes as the server would send it (for tests/tools).
    pub fn to_bytes(&self) -> Bytes {
        let mut b = builder(ServerCode::RoomList);
        write_room_info_list(&mut b, &self.public);
        write_room_info_list(&mut b, &self.owned);
        write_room_info_list(&mut b, &self.private);
        b.u32(self.moderated_rooms.len() as u32);
        for room in &self.moderated_rooms {
            b.string(&room.name);
        }
        b.build()
    }
}

/// List of rooms' tickers (code 113).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomTickerListNotification {
    pub room_name: String,
    pub tickers: Vec<RoomTicker>,
}

impl RoomTickerListNotification {
    pub fn decode(r: &mut MessageReader) -> Result<Self, ProtocolError> {
        let room_name = r.string()?;
        let n = r.u32()? as usize;
        let mut tickers = Vec::with_capacity(n.min(4096));
        for _ in 0..n {
            tickers.push(RoomTicker {
                username: r.string()?,
                message: r.string()?,
            });
        }
        Ok(Self { room_name, tickers })
    }
}

/// A ticker was added to a room (code 114).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomTickerAddedNotification {
    pub room_name: String,
    pub ticker: RoomTicker,
}

impl RoomTickerAddedNotification {
    pub fn decode(r: &mut MessageReader) -> Result<Self, ProtocolError> {
        let room_name = r.string()?;
        let ticker = RoomTicker {
            username: r.string()?,
            message: r.string()?,
        };
        Ok(Self { room_name, ticker })
    }
}

message! {
    /// A ticker was removed from a room (code 115).
    RoomTickerRemovedNotification = RoomTickerRemove { room_name: String, username: String }
}
message! {
    /// Sets our ticker in a room (code 116).
    SetRoomTickerCommand = SetRoomTicker { room_name: String, message: String }
}
message! {
    /// Adds a member to a private room (code 134), both directions.
    PrivateRoomAddUser = PrivateRoomAddUser { room_name: String, username: String }
}
message! {
    /// Toggles acceptance of private room invitations (code 141).
    PrivateRoomToggle = PrivateRoomToggle { accept_invitations: bool }
}
message! {
    /// We could not join a room (code 1003).
    CannotJoinRoomNotification = CannotJoinRoom { room_name: String }
}

impl RoomInfo {
    /// Decodes PrivateRoomUsers (133) or PrivateRoomOwned (148): name + user list.
    pub fn decode(r: &mut MessageReader) -> Result<Self, ProtocolError> {
        let name = r.string()?;
        let users = read_strings(r)?;
        Ok(Self::with_users(name, users))
    }
}

// ---------------------------------------------------------------------------
// Searches
// ---------------------------------------------------------------------------

message! {
    /// Network-wide file search (code 26).
    SearchRequest = FileSearch { token: u32, search_text: String }
}
message! {
    /// Incoming file search from the server (code 26).
    ServerSearchRequest = FileSearch { username: String, token: u32, query: String }
}
message! {
    /// Search a single user's shares (code 42).
    UserSearchRequest = UserSearch { username: String, token: u32, search_text: String }
}
message! {
    /// Wishlist search (code 103).
    WishlistSearchRequest = WishlistSearch { token: u32, search_text: String }
}
message! {
    /// Search within a room (code 120).
    RoomSearchRequest = RoomSearch { room_name: String, token: u32, search_text: String }
}

/// Phrases excluded from search results (code 160).
pub fn decode_excluded_search_phrases(r: &mut MessageReader) -> Result<Vec<String>, ProtocolError> {
    read_strings(r)
}

// ---------------------------------------------------------------------------
// Interests & recommendations
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Privileges
// ---------------------------------------------------------------------------

message! {
    /// Asks for our remaining privilege time (code 92); response is seconds (u32).
    CheckPrivilegesRequest = CheckPrivileges {}
}
message! {
    /// Acknowledges a privilege notification (code 125).
    AcknowledgePrivilegeNotificationCommand = AcknowledgeNotifyPrivileges { id: u32 }
}

impl PrivilegeNotification {
    /// Decodes a NotifyPrivileges (124) message.
    pub fn decode(r: &mut MessageReader) -> Result<Self, ProtocolError> {
        let id = r.u32()?;
        let username = r.string()?;
        Ok(Self {
            id: Some(id),
            username,
        })
    }
}

// ---------------------------------------------------------------------------
// Distributed network
// ---------------------------------------------------------------------------

message! {
    /// Whether we have no distributed parent (code 71).
    HaveNoParentsCommand = HaveNoParents { have_no_parents: bool }
}
message! {
    /// Whether we accept distributed children (code 100).
    AcceptChildrenCommand = AcceptChildren { accepted: bool }
}
message! {
    /// Our distributed branch level (code 126).
    BranchLevelCommand = BranchLevel { level: u32 }
}
message! {
    /// Our distributed branch root (code 127).
    BranchRootCommand = BranchRoot { username: String }
}
message! {
    /// Depth of our distributed children (code 129).
    ChildDepthCommand = ChildDepth { depth: u32 }
}

/// Reports our parent's IP (code 73); no IP writes an empty body.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParentsIpCommand {
    pub ip_address: Option<Ipv4Addr>,
}

impl ParentsIpCommand {
    pub fn to_bytes(&self) -> Bytes {
        let mut b = builder(ServerCode::ParentsIP);
        if let Some(ip) = self.ip_address {
            b.ip(ip);
        }
        b.build()
    }
}

/// A candidate distributed parent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetInfoParent {
    pub username: String,
    pub ip_address: Ipv4Addr,
    pub port: u16,
}

impl NetInfoParent {
    pub fn endpoint(&self) -> SocketAddrV4 {
        SocketAddrV4::new(self.ip_address, self.port)
    }
}

/// Candidate distributed parents (code 102).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NetInfoNotification {
    pub parents: Vec<NetInfoParent>,
}

impl NetInfoNotification {
    pub fn decode(r: &mut MessageReader) -> Result<Self, ProtocolError> {
        let n = r.u32()? as usize;
        let mut parents = Vec::with_capacity(n.min(4096));
        for _ in 0..n {
            let username = r.string()?;
            let ip_address = r.ip()?;
            let port = read_port(r)?;
            parents.push(NetInfoParent {
                username,
                ip_address,
                port,
            });
        }
        Ok(Self { parents })
    }

    /// Encodes as the server would send it (for tests/tools).
    pub fn to_bytes(&self) -> Bytes {
        let mut b = builder(ServerCode::NetInfo);
        b.u32(self.parents.len() as u32);
        for p in &self.parents {
            b.string(&p.username)
                .ip(p.ip_address)
                .u32(u32::from(p.port));
        }
        b.build()
    }
}

/// A distributed message embedded in a server message (code 93).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddedMessage {
    pub distributed_code: u8,
    /// Distributed message body after its code.
    pub payload: Bytes,
}

impl EmbeddedMessage {
    pub fn decode(r: &mut MessageReader) -> Result<Self, ProtocolError> {
        let distributed_code = r.u8()?;
        let len = r.remaining();
        let payload = r.bytes(len)?;
        Ok(Self {
            distributed_code,
            payload,
        })
    }

    /// Distributed message body (u8 code + payload, no length prefix).
    pub fn distributed_body(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(1 + self.payload.len());
        buf.put_u8(self.distributed_code);
        buf.put_slice(&self.payload);
        buf.freeze()
    }

    /// Length-prefixed distributed frame, ready to forward to children.
    pub fn distributed_frame(&self) -> Bytes {
        let mut b = MessageBuilder::new();
        b.code_u8(self.distributed_code).bytes(&self.payload);
        b.build()
    }

    pub fn to_bytes(&self) -> Bytes {
        let mut b = builder(ServerCode::EmbeddedMessage);
        b.u8(self.distributed_code).bytes(&self.payload);
        b.build()
    }
}

// ---------------------------------------------------------------------------
// Incoming dispatch
// ---------------------------------------------------------------------------

/// Every message the server can send us.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerIncoming {
    Login(LoginResponse),
    PeerAddress(UserAddressResponse),
    WatchUser(WatchUserResponse),
    UserStatus(UserStatus),
    RoomMessage(RoomMessage),
    JoinRoom(RoomData),
    LeaveRoom(LeaveRoomResponse),
    UserJoinedRoom(UserJoinedRoomNotification),
    UserLeftRoom(UserLeftRoomNotification),
    ConnectToPeer(ConnectToPeerResponse),
    PrivateMessage(PrivateMessage),
    FileSearch(ServerSearchRequest),
    Ping,
    UserStatistics(UserStatistics),
    KickedFromServer,
    RoomList(RoomList),
    PrivilegedUsers(Vec<String>),
    ParentMinSpeed(u32),
    ParentSpeedRatio(u32),
    ParentInactivityTimeout(u32),
    SearchInactivityTimeout(u32),
    MinimumParentsInCache(u32),
    DistributedAliveInterval(u32),
    /// Remaining privilege time in seconds.
    CheckPrivileges(u32),
    EmbeddedMessage(EmbeddedMessage),
    NetInfo(NetInfoNotification),
    /// Wishlist search interval in seconds.
    WishlistInterval(u32),
    RoomTickers(RoomTickerListNotification),
    RoomTickerAdd(RoomTickerAddedNotification),
    RoomTickerRemove(RoomTickerRemovedNotification),
    NotifyPrivileges(PrivilegeNotification),
    DistributedReset,
    PrivateRoomAddUser(PrivateRoomAddUser),
    /// We were made operator of the named private room.
    PrivateRoomOperatorAdded(String),
    /// We are no longer operator of the named private room.
    PrivateRoomOperatorRemoved(String),
    ExcludedSearchPhrases(Vec<String>),
    CannotConnect(CannotConnect),
    CannotJoinRoom(CannotJoinRoomNotification),
    Unknown {
        code: u32,
        body: Bytes,
    },
}

impl ServerIncoming {
    /// Decodes a frame body (no length prefix) starting with the u32 code.
    pub fn decode(body: Bytes) -> Result<Self, ProtocolError> {
        let mut r = MessageReader::new(body);
        let code = r.code_u32()?;
        let r = &mut r;
        use ServerCode as S;
        Ok(match ServerCode::try_from(code) {
            Ok(S::Login) => Self::Login(LoginResponse::decode(r)?),
            Ok(S::GetPeerAddress) => Self::PeerAddress(UserAddressResponse::decode(r)?),
            Ok(S::WatchUser) => Self::WatchUser(WatchUserResponse::decode(r)?),
            Ok(S::GetStatus) => Self::UserStatus(UserStatus::decode(r)?),
            Ok(S::SayInChatRoom) => Self::RoomMessage(RoomMessage::decode(r)?),
            Ok(S::JoinRoom) => Self::JoinRoom(RoomData::decode(r)?),
            Ok(S::LeaveRoom) => Self::LeaveRoom(LeaveRoomResponse::decode(r)?),
            Ok(S::UserJoinedRoom) => Self::UserJoinedRoom(UserJoinedRoomNotification::decode(r)?),
            Ok(S::UserLeftRoom) => Self::UserLeftRoom(UserLeftRoomNotification::decode(r)?),
            Ok(S::ConnectToPeer) => Self::ConnectToPeer(ConnectToPeerResponse::decode(r)?),
            Ok(S::PrivateMessage) => Self::PrivateMessage(PrivateMessage::decode(r)?),
            Ok(S::FileSearch) => Self::FileSearch(ServerSearchRequest::decode(r)?),
            Ok(S::Ping) => Self::Ping,
            Ok(S::GetUserStats) => Self::UserStatistics(UserStatistics::decode(r)?),
            Ok(S::KickedFromServer) => Self::KickedFromServer,
            Ok(S::RoomList) => Self::RoomList(RoomList::decode(r)?),
            Ok(S::PrivilegedUsers) => Self::PrivilegedUsers(read_strings(r)?),
            Ok(S::ParentMinSpeed) => Self::ParentMinSpeed(r.u32()?),
            Ok(S::ParentSpeedRatio) => Self::ParentSpeedRatio(r.u32()?),
            Ok(S::ParentInactivityTimeout) => Self::ParentInactivityTimeout(r.u32()?),
            Ok(S::SearchInactivityTimeout) => Self::SearchInactivityTimeout(r.u32()?),
            Ok(S::MinimumParentsInCache) => Self::MinimumParentsInCache(r.u32()?),
            Ok(S::DistributedAliveInterval) => Self::DistributedAliveInterval(r.u32()?),
            Ok(S::CheckPrivileges) => Self::CheckPrivileges(r.u32()?),
            Ok(S::EmbeddedMessage) => Self::EmbeddedMessage(EmbeddedMessage::decode(r)?),
            Ok(S::NetInfo) => Self::NetInfo(NetInfoNotification::decode(r)?),
            Ok(S::WishlistInterval) => Self::WishlistInterval(r.u32()?),
            Ok(S::RoomTickers) => Self::RoomTickers(RoomTickerListNotification::decode(r)?),
            Ok(S::RoomTickerAdd) => Self::RoomTickerAdd(RoomTickerAddedNotification::decode(r)?),
            Ok(S::RoomTickerRemove) => {
                Self::RoomTickerRemove(RoomTickerRemovedNotification::decode(r)?)
            }
            Ok(S::NotifyPrivileges) => Self::NotifyPrivileges(PrivilegeNotification::decode(r)?),
            Ok(S::DistributedReset) => Self::DistributedReset,
            Ok(S::PrivateRoomAddUser) => Self::PrivateRoomAddUser(PrivateRoomAddUser::decode(r)?),
            Ok(S::PrivateRoomOperatorAdded) => Self::PrivateRoomOperatorAdded(r.string()?),
            Ok(S::PrivateRoomOperatorRemoved) => Self::PrivateRoomOperatorRemoved(r.string()?),
            Ok(S::ExcludedSearchPhrases) => {
                Self::ExcludedSearchPhrases(decode_excluded_search_phrases(r)?)
            }
            Ok(S::CannotConnect) => Self::CannotConnect(CannotConnect::decode(r)?),
            Ok(S::CannotJoinRoom) => Self::CannotJoinRoom(CannotJoinRoomNotification::decode(r)?),
            _ => {
                let len = r.remaining();
                Self::Unknown {
                    code,
                    body: r.bytes(len)?,
                }
            }
        })
    }

    /// Wishlist interval as a duration, if this is a `WishlistInterval` message.
    pub fn wishlist_interval(&self) -> Option<Duration> {
        match self {
            Self::WishlistInterval(s) => Some(Duration::from_secs(u64::from(*s))),
            _ => None,
        }
    }
}

/// Converts a server UNIX timestamp (seconds) to `SystemTime`.
pub fn timestamp_from_secs(secs: u32) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(u64::from(secs))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Independent little-endian frame writer for byte-exact checks.
    #[derive(Default)]
    struct W(Vec<u8>);

    impl W {
        fn code(code: ServerCode) -> Self {
            let mut w = W::default();
            w.u32(code as u32);
            w
        }
        fn u8(&mut self, v: u8) -> &mut Self {
            self.0.push(v);
            self
        }
        fn u32(&mut self, v: u32) -> &mut Self {
            self.0.extend_from_slice(&v.to_le_bytes());
            self
        }
        fn u64(&mut self, v: u64) -> &mut Self {
            self.0.extend_from_slice(&v.to_le_bytes());
            self
        }
        fn s(&mut self, v: &str) -> &mut Self {
            self.u32(v.len() as u32);
            self.0.extend_from_slice(v.as_bytes());
            self
        }
        fn ip(&mut self, ip: Ipv4Addr) -> &mut Self {
            let mut o = ip.octets();
            o.reverse();
            self.0.extend_from_slice(&o);
            self
        }
        fn body(&self) -> Bytes {
            Bytes::copy_from_slice(&self.0)
        }
        fn frame(&self) -> Bytes {
            let mut v = (self.0.len() as u32).to_le_bytes().to_vec();
            v.extend_from_slice(&self.0);
            Bytes::from(v)
        }
    }

    fn incoming(w: &W) -> ServerIncoming {
        ServerIncoming::decode(w.body()).expect("decode")
    }

    #[test]
    fn login_request_bytes_and_hash() {
        let req = LoginRequest::new("username", "password", 100);
        assert_eq!(req.hash(), "d51c9a7e9353746a6020f9602d452929");
        let expected = W::code(ServerCode::Login)
            .s("username")
            .s("password")
            .u32(170)
            .s("d51c9a7e9353746a6020f9602d452929")
            .u32(100)
            .frame();
        assert_eq!(req.to_bytes(), expected);
        assert_eq!(
            LoginRequest::new("foo", "bar", 0).hash(),
            "3858f62230ac3c915f300c664312c63f"
        );
    }

    #[test]
    fn login_response_success() {
        let ip = Ipv4Addr::new(1, 2, 3, 4);
        let mut w = W::code(ServerCode::Login);
        w.u8(1).s("welcome").ip(ip).s("hash").u8(1);
        match incoming(&w) {
            ServerIncoming::Login(l) => {
                assert!(l.succeeded);
                assert_eq!(l.message, "welcome");
                assert_eq!(l.ip_address, Some(ip));
                assert_eq!(l.hash.as_deref(), Some("hash"));
                assert!(l.is_supporter);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn login_response_failure_with_detail() {
        let mut w = W::code(ServerCode::Login);
        w.u8(0).s("INVALIDUSERNAME").s("too long");
        match incoming(&w) {
            ServerIncoming::Login(l) => {
                assert!(!l.succeeded);
                assert_eq!(l.message, "INVALIDUSERNAME: too long");
                assert_eq!(l.ip_address, None);
            }
            other => panic!("{other:?}"),
        }
        let mut w = W::code(ServerCode::Login);
        w.u8(0).s("INVALIDUSERNAME").s("  ");
        match incoming(&w) {
            ServerIncoming::Login(l) => assert_eq!(l.message, "INVALIDUSERNAME"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn simple_outgoing_bytes() {
        let cases: Vec<(Bytes, Bytes)> = vec![
            (
                SetListenPortCommand { port: 50000 }.to_bytes(),
                W::code(ServerCode::SetListenPort).u32(50000).frame(),
            ),
            (
                UserAddressRequest {
                    username: "u".into(),
                }
                .to_bytes(),
                W::code(ServerCode::GetPeerAddress).s("u").frame(),
            ),
            (
                WatchUserRequest {
                    username: "u".into(),
                }
                .to_bytes(),
                W::code(ServerCode::WatchUser).s("u").frame(),
            ),
            (
                UserStatusRequest {
                    username: "u".into(),
                }
                .to_bytes(),
                W::code(ServerCode::GetStatus).s("u").frame(),
            ),
            (
                RoomMessageCommand {
                    room_name: "r".into(),
                    message: "m".into(),
                }
                .to_bytes(),
                W::code(ServerCode::SayInChatRoom).s("r").s("m").frame(),
            ),
            (
                JoinRoomRequest {
                    room_name: "r".into(),
                    is_private: true,
                }
                .to_bytes(),
                W::code(ServerCode::JoinRoom).s("r").u32(1).frame(),
            ),
            (
                LeaveRoomRequest {
                    room_name: "r".into(),
                }
                .to_bytes(),
                W::code(ServerCode::LeaveRoom).s("r").frame(),
            ),
            (
                ConnectToPeerRequest {
                    token: 7,
                    username: "u".into(),
                    connection_type: "P".into(),
                }
                .to_bytes(),
                W::code(ServerCode::ConnectToPeer)
                    .u32(7)
                    .s("u")
                    .s("P")
                    .frame(),
            ),
            (
                PrivateMessageCommand {
                    username: "u".into(),
                    message: "hi".into(),
                }
                .to_bytes(),
                W::code(ServerCode::PrivateMessage).s("u").s("hi").frame(),
            ),
            (
                AcknowledgePrivateMessageCommand { id: 9 }.to_bytes(),
                W::code(ServerCode::AcknowledgePrivateMessage)
                    .u32(9)
                    .frame(),
            ),
            (
                SearchRequest {
                    token: 5,
                    search_text: "q".into(),
                }
                .to_bytes(),
                W::code(ServerCode::FileSearch).u32(5).s("q").frame(),
            ),
            (
                SetOnlineStatusCommand {
                    status: UserPresence::Away,
                }
                .to_bytes(),
                W::code(ServerCode::SetOnlineStatus).u32(1).frame(),
            ),
            (ServerPing {}.to_bytes(), W::code(ServerCode::Ping).frame()),
            (
                SetSharedCountsCommand {
                    directory_count: 3,
                    file_count: 4,
                }
                .to_bytes(),
                W::code(ServerCode::SharedFoldersAndFiles)
                    .u32(3)
                    .u32(4)
                    .frame(),
            ),
            (
                UserStatisticsRequest {
                    username: "u".into(),
                }
                .to_bytes(),
                W::code(ServerCode::GetUserStats).s("u").frame(),
            ),
            (
                UserSearchRequest {
                    username: "u".into(),
                    token: 2,
                    search_text: "q".into(),
                }
                .to_bytes(),
                W::code(ServerCode::UserSearch).s("u").u32(2).s("q").frame(),
            ),
            (
                RoomListRequest {}.to_bytes(),
                W::code(ServerCode::RoomList).frame(),
            ),
            (
                HaveNoParentsCommand {
                    have_no_parents: true,
                }
                .to_bytes(),
                W::code(ServerCode::HaveNoParents).u8(1).frame(),
            ),
            (
                ParentsIpCommand {
                    ip_address: Some(Ipv4Addr::new(1, 2, 3, 4)),
                }
                .to_bytes(),
                W::code(ServerCode::ParentsIP)
                    .ip(Ipv4Addr::new(1, 2, 3, 4))
                    .frame(),
            ),
            (
                ParentsIpCommand { ip_address: None }.to_bytes(),
                W::code(ServerCode::ParentsIP).frame(),
            ),
            (
                CheckPrivilegesRequest {}.to_bytes(),
                W::code(ServerCode::CheckPrivileges).frame(),
            ),
            (
                AcceptChildrenCommand { accepted: false }.to_bytes(),
                W::code(ServerCode::AcceptChildren).u8(0).frame(),
            ),
            (
                WishlistSearchRequest {
                    token: 1,
                    search_text: "w".into(),
                }
                .to_bytes(),
                W::code(ServerCode::WishlistSearch).u32(1).s("w").frame(),
            ),
            (
                SetRoomTickerCommand {
                    room_name: "r".into(),
                    message: "t".into(),
                }
                .to_bytes(),
                W::code(ServerCode::SetRoomTicker).s("r").s("t").frame(),
            ),
            (
                RoomSearchRequest {
                    room_name: "r".into(),
                    token: 3,
                    search_text: "q".into(),
                }
                .to_bytes(),
                W::code(ServerCode::RoomSearch).s("r").u32(3).s("q").frame(),
            ),
            (
                SendUploadSpeedCommand { speed: 1000 }.to_bytes(),
                W::code(ServerCode::SendUploadSpeed).u32(1000).frame(),
            ),
            (
                AcknowledgePrivilegeNotificationCommand { id: 4 }.to_bytes(),
                W::code(ServerCode::AcknowledgeNotifyPrivileges)
                    .u32(4)
                    .frame(),
            ),
            (
                BranchLevelCommand { level: 2 }.to_bytes(),
                W::code(ServerCode::BranchLevel).u32(2).frame(),
            ),
            (
                BranchRootCommand {
                    username: "root".into(),
                }
                .to_bytes(),
                W::code(ServerCode::BranchRoot).s("root").frame(),
            ),
            (
                ChildDepthCommand { depth: 6 }.to_bytes(),
                W::code(ServerCode::ChildDepth).u32(6).frame(),
            ),
            (
                CannotConnect {
                    token: 8,
                    username: Some("u".into()),
                }
                .to_bytes(),
                W::code(ServerCode::CannotConnect).u32(8).s("u").frame(),
            ),
            (
                CannotConnect {
                    token: 8,
                    username: None,
                }
                .to_bytes(),
                W::code(ServerCode::CannotConnect).u32(8).frame(),
            ),
        ];
        for (i, (actual, expected)) in cases.into_iter().enumerate() {
            assert_eq!(actual, expected, "case {i}");
        }
    }

    #[test]
    fn bidirectional_round_trips() {
        let m = PrivateRoomAddUser {
            room_name: "r".into(),
            username: "u".into(),
        };
        assert_eq!(
            ServerIncoming::decode(m.to_bytes().slice(4..)).unwrap(),
            ServerIncoming::PrivateRoomAddUser(m)
        );
        let m = PrivateRoomToggle {
            accept_invitations: true,
        };
        assert_eq!(
            m.to_bytes(),
            W::code(ServerCode::PrivateRoomToggle).u8(1).frame()
        );
        assert_eq!(
            ServerIncoming::decode(ServerPing {}.to_bytes().slice(4..)).unwrap(),
            ServerIncoming::Ping
        );
        let m = CannotConnect {
            token: 1,
            username: Some("u".into()),
        };
        assert_eq!(
            ServerIncoming::decode(m.to_bytes().slice(4..)).unwrap(),
            ServerIncoming::CannotConnect(m)
        );
        let m = CannotConnect {
            token: 1,
            username: None,
        };
        assert_eq!(
            ServerIncoming::decode(m.to_bytes().slice(4..)).unwrap(),
            ServerIncoming::CannotConnect(m)
        );
    }

    #[test]
    fn peer_address_and_connect_to_peer() {
        let ip = Ipv4Addr::new(127, 0, 0, 1);
        let mut w = W::code(ServerCode::GetPeerAddress);
        w.s("bob").ip(ip).u32(2234);
        assert_eq!(
            incoming(&w),
            ServerIncoming::PeerAddress(UserAddressResponse {
                username: "bob".into(),
                ip_address: ip,
                port: 2234
            })
        );

        let mut w = W::code(ServerCode::ConnectToPeer);
        w.s("bob").s("F").ip(ip).u32(2234).u32(42).u8(1);
        match incoming(&w) {
            ServerIncoming::ConnectToPeer(c) => {
                assert_eq!(c.username, "bob");
                assert_eq!(c.connection_type, "F");
                assert_eq!(c.endpoint(), SocketAddrV4::new(ip, 2234));
                assert_eq!(c.token, 42);
                assert!(c.is_privileged);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn watch_user_status_stats() {
        let mut w = W::code(ServerCode::WatchUser);
        w.s("bob")
            .u8(1)
            .u32(2)
            .u32(100)
            .u64(5)
            .u32(6)
            .u32(7)
            .s("US");
        match incoming(&w) {
            ServerIncoming::WatchUser(r) => {
                assert!(r.exists);
                let d = r.user_data.unwrap();
                assert_eq!(d.status, UserPresence::Online);
                assert_eq!(
                    (
                        d.average_speed,
                        d.upload_count,
                        d.file_count,
                        d.directory_count
                    ),
                    (100, 5, 6, 7)
                );
                assert_eq!(d.country_code.as_deref(), Some("US"));
            }
            other => panic!("{other:?}"),
        }
        let mut w = W::code(ServerCode::WatchUser);
        w.s("bob").u8(0);
        assert_eq!(
            incoming(&w),
            ServerIncoming::WatchUser(WatchUserResponse {
                username: "bob".into(),
                exists: false,
                user_data: None
            })
        );

        let mut w = W::code(ServerCode::GetStatus);
        w.s("bob").u32(1).u8(1);
        assert_eq!(
            incoming(&w),
            ServerIncoming::UserStatus(UserStatus {
                username: "bob".into(),
                presence: UserPresence::Away,
                is_privileged: true
            })
        );

        let mut w = W::code(ServerCode::GetUserStats);
        w.s("bob").u32(10).u64(11).u32(12).u32(13);
        assert_eq!(
            incoming(&w),
            ServerIncoming::UserStatistics(UserStatistics {
                username: "bob".into(),
                average_speed: 10,
                upload_count: 11,
                file_count: 12,
                directory_count: 13
            })
        );
    }

    #[test]
    fn private_message() {
        let mut w = W::code(ServerCode::PrivateMessage);
        w.u32(5).u32(1_600_000_000).s("server").s("hello").u8(0);
        match incoming(&w) {
            ServerIncoming::PrivateMessage(pm) => {
                assert_eq!(pm.id, 5);
                assert_eq!(pm.timestamp, timestamp_from_secs(1_600_000_000));
                assert!(pm.is_admin);
                assert!(pm.replayed);
                assert_eq!(pm.message, "hello");
                assert_eq!(pm.to_bytes(), w.frame());
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn rooms() {
        let room = RoomData {
            name: "room".into(),
            users: vec![
                UserData {
                    username: "a".into(),
                    status: UserPresence::Online,
                    average_speed: 1,
                    upload_count: 2,
                    file_count: 3,
                    directory_count: 4,
                    country_code: Some("US".into()),
                    slots_free: Some(1),
                },
                UserData {
                    username: "b".into(),
                    status: UserPresence::Away,
                    average_speed: 5,
                    upload_count: 6,
                    file_count: 7,
                    directory_count: 8,
                    country_code: Some("DE".into()),
                    slots_free: Some(0),
                },
            ],
            is_private: true,
            owner: Some("a".into()),
            operators: vec!["b".into()],
        };
        assert_eq!(
            ServerIncoming::decode(room.to_bytes().slice(4..)).unwrap(),
            ServerIncoming::JoinRoom(room.clone())
        );
        let public = RoomData {
            is_private: false,
            owner: None,
            operators: vec![],
            ..room
        };
        assert_eq!(
            ServerIncoming::decode(public.to_bytes().slice(4..)).unwrap(),
            ServerIncoming::JoinRoom(public)
        );

        let mut w = W::code(ServerCode::UserJoinedRoom);
        w.s("room")
            .s("c")
            .u32(2)
            .u32(9)
            .u64(10)
            .u32(11)
            .u32(12)
            .u32(1)
            .s("FR");
        match incoming(&w) {
            ServerIncoming::UserJoinedRoom(n) => {
                assert_eq!(n.room_name, "room");
                assert_eq!(n.user_data.username, "c");
                assert_eq!(n.user_data.slots_free, Some(1));
                assert_eq!(n.user_data.country_code.as_deref(), Some("FR"));
                assert_eq!(n.user_data.upload_count, 10);
            }
            other => panic!("{other:?}"),
        }

        let mut w = W::code(ServerCode::UserLeftRoom);
        w.s("room").s("c");
        assert_eq!(
            incoming(&w),
            ServerIncoming::UserLeftRoom(UserLeftRoomNotification {
                room_name: "room".into(),
                username: "c".into()
            })
        );

        let mut w = W::code(ServerCode::LeaveRoom);
        w.s("room");
        assert_eq!(
            incoming(&w),
            ServerIncoming::LeaveRoom(LeaveRoomResponse {
                room_name: "room".into()
            })
        );

        let mut w = W::code(ServerCode::SayInChatRoom);
        w.s("room").s("a").s("msg");
        let msg = RoomMessage {
            room: "room".into(),
            username: "a".into(),
            message: "msg".into(),
        };
        assert_eq!(incoming(&w), ServerIncoming::RoomMessage(msg));

        let mut w = W::code(ServerCode::CannotJoinRoom);
        w.s("room");
        assert_eq!(
            incoming(&w),
            ServerIncoming::CannotJoinRoom(CannotJoinRoomNotification {
                room_name: "room".into()
            })
        );
    }

    #[test]
    fn room_list() {
        let mut w = W::code(ServerCode::RoomList);
        // public
        w.u32(2).s("a").s("b").u32(2).u32(10).u32(20);
        // owned
        w.u32(1).s("o").u32(1).u32(3);
        // private
        w.u32(1).s("p").u32(1).u32(4);
        // moderated names
        w.u32(1).s("m");
        let expected = RoomList {
            public: vec![RoomInfo::with_count("a", 10), RoomInfo::with_count("b", 20)],
            owned: vec![RoomInfo::with_count("o", 3)],
            private: vec![RoomInfo::with_count("p", 4)],
            moderated_rooms: vec![RoomInfo::with_count("m", 0)],
        };
        assert_eq!(incoming(&w), ServerIncoming::RoomList(expected.clone()));
        assert_eq!(expected.to_bytes(), w.frame());
    }

    #[test]
    fn private_room_operator_strings() {
        for (code, make) in [
            (
                ServerCode::PrivateRoomOperatorAdded,
                ServerIncoming::PrivateRoomOperatorAdded as fn(String) -> ServerIncoming,
            ),
            (
                ServerCode::PrivateRoomOperatorRemoved,
                ServerIncoming::PrivateRoomOperatorRemoved,
            ),
        ] {
            let mut w = W::code(code);
            w.s("x");
            assert_eq!(incoming(&w), make("x".into()));
        }
    }

    #[test]
    fn tickers() {
        let mut w = W::code(ServerCode::RoomTickers);
        w.s("r").u32(2).s("a").s("t1").s("b").s("t2");
        match incoming(&w) {
            ServerIncoming::RoomTickers(t) => {
                assert_eq!(t.room_name, "r");
                assert_eq!(
                    t.tickers[1],
                    RoomTicker {
                        username: "b".into(),
                        message: "t2".into()
                    }
                );
            }
            other => panic!("{other:?}"),
        }
        let mut w = W::code(ServerCode::RoomTickerAdd);
        w.s("r").s("a").s("t");
        assert_eq!(
            incoming(&w),
            ServerIncoming::RoomTickerAdd(RoomTickerAddedNotification {
                room_name: "r".into(),
                ticker: RoomTicker {
                    username: "a".into(),
                    message: "t".into()
                }
            })
        );
        let mut w = W::code(ServerCode::RoomTickerRemove);
        w.s("r").s("a");
        assert_eq!(
            incoming(&w),
            ServerIncoming::RoomTickerRemove(RoomTickerRemovedNotification {
                room_name: "r".into(),
                username: "a".into()
            })
        );
    }

    #[test]
    fn integer_messages() {
        type Decoded = fn(u32) -> ServerIncoming;
        let cases: [(ServerCode, Decoded); 8] = [
            (ServerCode::ParentMinSpeed, ServerIncoming::ParentMinSpeed),
            (
                ServerCode::ParentSpeedRatio,
                ServerIncoming::ParentSpeedRatio,
            ),
            (
                ServerCode::ParentInactivityTimeout,
                ServerIncoming::ParentInactivityTimeout,
            ),
            (
                ServerCode::SearchInactivityTimeout,
                ServerIncoming::SearchInactivityTimeout,
            ),
            (
                ServerCode::MinimumParentsInCache,
                ServerIncoming::MinimumParentsInCache,
            ),
            (
                ServerCode::DistributedAliveInterval,
                ServerIncoming::DistributedAliveInterval,
            ),
            (ServerCode::CheckPrivileges, ServerIncoming::CheckPrivileges),
            (
                ServerCode::WishlistInterval,
                ServerIncoming::WishlistInterval,
            ),
        ];
        for (code, make) in cases {
            let mut w = W::code(code);
            w.u32(720);
            assert_eq!(incoming(&w), make(720));
        }
        let mut w = W::code(ServerCode::WishlistInterval);
        w.u32(720);
        assert_eq!(
            incoming(&w).wishlist_interval(),
            Some(Duration::from_secs(720))
        );
    }

    #[test]
    fn privileges_and_lists() {
        let mut w = W::code(ServerCode::NotifyPrivileges);
        w.u32(3).s("u");
        assert_eq!(
            incoming(&w),
            ServerIncoming::NotifyPrivileges(PrivilegeNotification {
                id: Some(3),
                username: "u".into()
            })
        );
        let mut w = W::code(ServerCode::PrivilegedUsers);
        w.u32(2).s("a").s("b");
        assert_eq!(
            incoming(&w),
            ServerIncoming::PrivilegedUsers(vec!["a".into(), "b".into()])
        );
        let mut w = W::code(ServerCode::ExcludedSearchPhrases);
        w.u32(1).s("bad");
        assert_eq!(
            incoming(&w),
            ServerIncoming::ExcludedSearchPhrases(vec!["bad".into()])
        );
    }

    #[test]
    fn distributed() {
        let ip = Ipv4Addr::new(10, 0, 0, 1);
        let mut w = W::code(ServerCode::NetInfo);
        w.u32(1).s("parent").ip(ip).u32(4000);
        let expected = NetInfoNotification {
            parents: vec![NetInfoParent {
                username: "parent".into(),
                ip_address: ip,
                port: 4000,
            }],
        };
        assert_eq!(incoming(&w), ServerIncoming::NetInfo(expected.clone()));
        assert_eq!(expected.to_bytes(), w.frame());

        let mut w = W::code(ServerCode::EmbeddedMessage);
        w.u8(3).s("user").u32(9).s("query");
        match incoming(&w) {
            ServerIncoming::EmbeddedMessage(e) => {
                assert_eq!(e.distributed_code, 3);
                let mut inner = W::default();
                inner.u8(3).s("user").u32(9).s("query");
                assert_eq!(e.distributed_body(), inner.body());
                assert_eq!(e.distributed_frame(), inner.frame());
                assert_eq!(e.to_bytes(), w.frame());
            }
            other => panic!("{other:?}"),
        }

        assert_eq!(
            incoming(&W::code(ServerCode::DistributedReset)),
            ServerIncoming::DistributedReset
        );
        assert_eq!(
            incoming(&W::code(ServerCode::KickedFromServer)),
            ServerIncoming::KickedFromServer
        );
    }

    #[test]
    fn server_search_request() {
        let mut w = W::code(ServerCode::FileSearch);
        w.s("bob").u32(77).s("some query");
        assert_eq!(
            incoming(&w),
            ServerIncoming::FileSearch(ServerSearchRequest {
                username: "bob".into(),
                token: 77,
                query: "some query".into()
            })
        );
    }

    #[test]
    fn unknown_code() {
        let mut w = W::default();
        w.u32(9999).u8(1).u8(2);
        assert_eq!(
            incoming(&w),
            ServerIncoming::Unknown {
                code: 9999,
                body: Bytes::from_static(&[1, 2])
            }
        );
    }

    #[test]
    fn truncated_is_error() {
        let mut w = W::code(ServerCode::GetPeerAddress);
        w.s("bob");
        assert!(ServerIncoming::decode(w.body()).is_err());
    }
}
