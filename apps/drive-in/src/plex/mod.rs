//! Talks to the account and the server in the background, so that the pages never wait.
//!
//! The pages send a [`Request`] and get [`Event`]s back, in any order and at any time.

mod account;
pub(crate) mod api;
mod desk;
mod entries;
mod lists;
mod pictures;
mod route;
mod service;
#[cfg(test)]
mod tests;

use nac_app::Image;
use serde::{Deserialize, Serialize};

pub use service::{PlayTarget, Service};

/// What is kept on the unit: the link to the account and what the user chose. Nothing else is.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Saved {
    /// Made once at random; the account lists the unit under it.
    pub client_id: String,
    pub account_token: Option<String>,
    pub server: Option<SavedServer>,
    /// The libraries of this server in the bar on the left, by [`Library::key`].
    pub pinned: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedServer {
    pub id: String,
    pub name: String,
}

/// What a page wants to know. A newer request of the same kind replaces one that still waits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// A new code to link the unit with; asks by itself until it was entered or has expired.
    NewCode,
    Servers,
    /// Finds the fastest direct way to the server.
    Connect {
        server: String,
    },
    Libraries,
    /// All films or series of a library, in the server's order of titles.
    Items {
        library: String,
    },
    /// The library's shelves, such as "Continue watching".
    Shelves {
        library: String,
    },
    Seasons {
        series: String,
    },
    Episodes {
        season: String,
    },
    /// Pictures the page shows now, then those it will show next. Replaces the list before: what
    /// is no longer in it isn't loaded any more.
    Pictures(Vec<PictureId>),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Code {
        code: String,
    },
    CodeExpired,
    /// The code was entered. [`Service::saved`] has the token now.
    Linked,
    /// The account no longer accepts the unit: link again.
    Unlinked,
    Servers(Vec<Server>),
    Connected {
        server: String,
    },
    Libraries(Vec<Library>),
    Items {
        library: String,
        items: Vec<Item>,
    },
    Shelves {
        library: String,
        shelves: Vec<Shelf>,
    },
    Seasons {
        series: String,
        seasons: Vec<Item>,
    },
    Episodes {
        season: String,
        episodes: Vec<Item>,
    },
    /// `None`: the server has no picture, or it can't be read.
    Picture {
        id: PictureId,
        image: Option<Image>,
    },
    Failed {
        request: Request,
        why: Failure,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// No connection to the internet or no answer in time.
    Offline,
    /// The account works, but there is no direct way to the server.
    ServerUnreachable,
    /// An answer that we don't understand.
    Unexpected,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Server {
    pub id: String,
    pub name: String,
    /// The account's own server, not one that someone shares.
    pub owned: bool,
    pub online: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Library {
    pub key: String,
    pub title: String,
    pub kind: LibraryKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LibraryKind {
    Films,
    Series,
}

/// A film, a series, a season or an episode; only what the pages show.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Item {
    pub key: String,
    pub kind: ItemKind,
    pub title: String,
    /// The first letter in the server's order, upper case; `#` for anything that isn't a letter.
    pub letter: char,
    /// Film: the year. Season and episode: the number.
    pub number: Option<u32>,
    /// Series: the number of seasons.
    pub seasons: Option<u32>,
    /// Series and seasons: episodes not watched yet. Films and episodes: 1 or 0.
    pub unwatched: u32,
    pub minutes: Option<u32>,
    /// Full duration in milliseconds (0 if unknown).
    pub duration_ms: u64,
    /// Saved resume offset in milliseconds (0 if unstarted or finished).
    pub view_offset_ms: u64,
    /// How far it was watched, from 0 to 100; `None` if it wasn't begun or is finished.
    pub percent: Option<u8>,
    /// The server's path of the cover or still.
    pub picture: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ItemKind {
    #[default]
    Film,
    Series,
    Season,
    Episode,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shelf {
    pub title: String,
    /// Seasons and episodes have the name of their series in front of the title, and the cover of
    /// the series.
    pub items: Vec<Item>,
}

/// A picture in the size it is shown in; the server scales it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PictureId {
    pub path: String,
    pub width: u16,
    pub height: u16,
}
