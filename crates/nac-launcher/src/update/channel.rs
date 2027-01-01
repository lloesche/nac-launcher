//! Release channels: which build of the launcher or of an app its row on `"App info"` follows.

use std::fmt;

use serde::{Deserialize, Serialize};

/// A release channel. Each has an update manifest of its own on the project's site.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    /// The latest build of `main`.
    Development,
    /// The newest tagged release. Also stands for a channel that this launcher doesn't know, so
    /// that a settings file of a later launcher still loads.
    #[default]
    #[serde(other)]
    Stable,
}

impl Channel {
    /// All channels in the order of the menu.
    pub const ALL: [Self; 2] = [Self::Stable, Self::Development];

    /// Name on the page.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Stable => "Stable",
            Self::Development => "Development",
        }
    }

    /// Name in settings, file names and systemd instance names.
    pub const fn key(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Development => "development",
        }
    }

    /// The channel with this [`Channel::key`].
    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.key() == key)
    }
}

impl fmt::Display for Channel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.key())
    }
}
