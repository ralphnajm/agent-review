//! Where an item lives when it isn't only here: its host (Linear, GitHub),
//! and its identity there. A local item has no remote.

use std::fmt;

use serde::{Deserialize, Serialize};

/// A service items are kept on. Local is the absence of a [`Remote`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Host {
    Linear,
    Github,
}

impl Host {
    pub const ALL: [Self; 2] = [Self::Linear, Self::Github];

    /// What it's called.
    pub fn label(self) -> &'static str {
        match self {
            Self::Linear => "Linear",
            Self::Github => "GitHub",
        }
    }

    /// The host that is `key` (`linear`).
    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|host| host.key() == key)
    }

    /// How it's stored and told in tools: `linear`.
    pub fn key(self) -> &'static str {
        match self {
            Self::Linear => "linear",
            Self::Github => "github",
        }
    }
}

impl fmt::Display for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// An item's identity on its host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Remote {
    pub host: Host,
    /// The connection it syncs through.
    pub connection: String,
    /// The provider's stable id; none while its creation waits to be sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// What people call it there: `WW-9514`, `agent-review#123`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The Linear team's id, or the GitHub repo as `owner/name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// The provider's own updated time, in Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_updated: Option<i64>,
    /// When a pull last stored it, in Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synced: Option<i64>,
}

impl Remote {
    /// A remote with only what a fixture or a first sight knows.
    pub fn new(host: Host, connection: &str) -> Self {
        Self {
            host,
            connection: connection.to_owned(),
            id: None,
            key: None,
            url: None,
            scope: None,
            remote_updated: None,
            synced: None,
        }
    }
}

/// A comment's, thread's or round's identity on its item's host: enough to
/// update, reply to or resolve it there.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteId {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// A person's account on a host.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}
