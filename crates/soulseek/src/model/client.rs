//! Client state and distributed network info.

use std::fmt;
use std::net::SocketAddr;

flags! {
    /// Client state flags (Soulseek.NET `SoulseekClientStates`).
    ///
    /// A fully operational client is `CONNECTED | LOGGED_IN`.
    ClientState {
        DISCONNECTED = 1,
        CONNECTED = 2,
        LOGGED_IN = 4,
        CONNECTING = 8,
        LOGGING_IN = 16,
        DISCONNECTING = 32,
    }
}

impl ClientState {
    const NAMES: [(u32, &'static str); 6] = [
        (1, "Disconnected"),
        (2, "Connected"),
        (4, "LoggedIn"),
        (8, "Connecting"),
        (16, "LoggingIn"),
        (32, "Disconnecting"),
    ];

    /// Whether the client is `CONNECTED | LOGGED_IN`.
    pub const fn is_logged_in(self) -> bool {
        self.contains(Self(Self::CONNECTED.0 | Self::LOGGED_IN.0))
    }

    /// .NET `[Flags]` `ToString()`, e.g. `"Connected, LoggedIn"`.
    pub fn to_slskd_string(self) -> String {
        flags_to_string(self.0, &Self::NAMES)
    }
}

/// .NET flags formatting: zero → `"None"`; set flags ascending, joined by `", "`;
/// unknown bits → the decimal value.
fn flags_to_string(bits: u32, names: &[(u32, &str)]) -> String {
    if bits == 0 {
        return "None".to_string();
    }
    let mut remaining = bits;
    let mut parts = Vec::new();
    for &(value, name) in names {
        if bits & value == value {
            parts.push(name);
            remaining &= !value;
        }
    }
    if remaining != 0 {
        return bits.to_string();
    }
    parts.join(", ")
}

impl fmt::Display for ClientState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_slskd_string())
    }
}

/// A peer on the distributed network (parent or child).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DistributedPeer {
    pub username: String,
    pub ip_endpoint: SocketAddr,
}

/// Snapshot of the distributed network state (Soulseek.NET `DistributedNetworkInfo`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DistributedNetworkInfo {
    pub branch_level: u32,
    /// Username of the branch root (our own username when we are the root).
    pub branch_root: String,
    pub is_branch_root: bool,
    pub child_limit: u32,
    pub can_accept_children: bool,
    pub children: Vec<DistributedPeer>,
    pub parent: Option<DistributedPeer>,
    pub has_parent: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_strings() {
        assert_eq!(
            (ClientState::LOGGED_IN | ClientState::CONNECTED).to_slskd_string(),
            "Connected, LoggedIn"
        );
        assert_eq!(ClientState::DISCONNECTED.to_slskd_string(), "Disconnected");
        assert!((ClientState::CONNECTED | ClientState::LOGGED_IN).is_logged_in());
        assert!(!ClientState::CONNECTED.is_logged_in());
    }
}
