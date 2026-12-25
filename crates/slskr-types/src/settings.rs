//! `/api/settings`: the merged configuration as the web UI edits it.
//!
//! Settings come from layers, lowest precedence first: built-in defaults, the app-managed
//! `settings.json` (written from this API), `slskr.toml`, `SLSKR_*` environment variables and
//! command-line flags. A key set by the file, the environment or the command line is
//! *pinned*: it is listed in [`Settings::pinned`] and `PATCH` refuses to change it.
//!
//! Keys are dotted paths into [`Config`] (`web.listen`, `uploads.limits.daily_files`,
//! `groups.friends.members`). Secrets ([`crate::config::SECRET_KEYS`]) are never returned;
//! [`Settings::secrets_set`] says which ones have a value. API keys are listed in
//! [`Settings::api_keys`] without their keys.

use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::config::{ApiKeyRole, Config};

/// Inserts `value` at the key segments in `path` of a JSON object tree.
pub fn insert(
    tree: &mut Map<String, Value>,
    path: impl IntoIterator<Item = impl AsRef<str>>,
    value: Value,
) {
    let mut parts = path.into_iter().peekable();
    let mut node = tree;
    while let Some(part) = parts.next() {
        let part = part.as_ref();
        if parts.peek().is_none() {
            node.insert(part.to_owned(), value);
            return;
        }
        let child = node
            .entry(part.to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        if !child.is_object() {
            *child = Value::Object(Map::new());
        }
        node = child.as_object_mut().expect("object");
    }
}

/// True when `a` is `b` or a key above or below it.
pub fn related(a: &str, b: &str) -> bool {
    a == b
        || a.strip_prefix(b).is_some_and(|rest| rest.starts_with('.'))
        || b.strip_prefix(a).is_some_and(|rest| rest.starts_with('.'))
}

/// `GET`/`PATCH /api/settings` response.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    /// The merged configuration without secrets and API keys (see [`Config::public_json`]).
    #[serde(serialize_with = "public")]
    pub values: Config,
    /// Dotted keys set by `slskr.toml`, the environment or the command line, sorted.
    pub pinned: Vec<String>,
    /// Dotted keys saved in `settings.json` (changed from the UI), sorted. Lists are one
    /// key (`shares.directories`). `DELETE /api/settings/{key}` returns such a key to its
    /// default; keys not listed here already have their default or a pinned value.
    #[serde(default)]
    pub stored: Vec<String>,
    /// Dotted secret keys that have a value.
    pub secrets_set: Vec<String>,
    /// True when a changed setting only takes effect after a restart.
    pub pending_restart: bool,
    /// Configured API keys, without the keys themselves.
    pub api_keys: Vec<ApiKeyInfo>,
}

fn public<S: Serializer>(config: &Config, serializer: S) -> Result<S::Ok, S::Error> {
    config.public_json().serialize(serializer)
}

/// An API key as listed by [`Settings::api_keys`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiKeyInfo {
    pub name: String,
    pub role: ApiKeyRole,
    pub allow: Vec<String>,
    /// True for keys from `slskr.toml`, which can not be deleted from the API.
    pub pinned: bool,
}

/// `POST /api/api-keys` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateApiKey {
    pub name: String,
    #[serde(default)]
    pub role: ApiKeyRole,
    /// CIDR ranges allowed to use the key; empty or absent allows every address.
    #[serde(default)]
    pub allow: Vec<String>,
}

/// `POST /api/api-keys` response: the only time the key is shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatedApiKey {
    pub name: String,
    pub role: ApiKeyRole,
    pub allow: Vec<String>,
    pub key: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_leave_secrets_out_and_round_trip() {
        let mut settings = Settings {
            pinned: vec!["web.listen".into()],
            stored: vec!["uploads.slots".into()],
            secrets_set: vec!["web.password".into()],
            ..Default::default()
        };
        settings.values.web.password = "secret".into();
        let json = serde_json::to_value(&settings).unwrap();
        assert!(json["values"]["web"].get("password").is_none());
        assert_eq!(json["values"]["web"]["listen"], "127.0.0.1:5031");
        assert_eq!(json["pinned"][0], "web.listen");
        assert_eq!(json["stored"][0], "uploads.slots");
        let back: Settings = serde_json::from_value(json).unwrap();
        assert_eq!(back.values.web.password, "");
        assert_eq!(back.secrets_set, ["web.password"]);
    }

    #[test]
    fn dotted_settings_paths() {
        let mut tree = Map::new();
        insert(
            &mut tree,
            "uploads.limits.daily_files".split('.'),
            Value::from(1),
        );
        insert(&mut tree, "uploads.slots".split('.'), Value::from(2));
        assert_eq!(
            Value::Object(tree),
            serde_json::json!({"uploads": {"slots": 2, "limits": {"daily_files": 1}}})
        );
        assert!(related("web.listen", "web.listen"));
        assert!(related("groups.friends.members", "groups.friends"));
        assert!(!related("web.listen", "web.listener"));
    }
}
