//! What all pages have in common.

use std::time::Duration;

use nac_app::{Canvas, Point};

use super::gesture::Gesture;
use super::pictures::{Pictures, Wanted};
use crate::plex::{Failure, Item, Library, Request, SavedServer};

/// One page: its state, its drawing and its touches. It neither sends nor waits, it only says what
/// it needs, so it works without a window and without a server.
pub trait View {
    /// The next thing that is missing, the same until it has come.
    fn needs(&self) -> Option<Request>;

    /// What it needed can't be had now.
    fn fail(&mut self, why: Failure);

    /// What it shows may have changed meanwhile, so it needs it again.
    fn outdate(&mut self);

    fn gesture(&mut self, gesture: Gesture) -> Option<Go>;

    /// A finger came down there. Returns whether it stopped a list that still moved: then it isn't
    /// meant for what is under it.
    fn catch(&mut self, _at: Point) -> bool {
        false
    }

    /// Moves on what still moves. Returns whether anything did.
    fn step(&mut self, _elapsed: Duration) -> bool {
        false
    }

    /// Those that are seen or will be soon. Asked only after something moved or changed.
    fn pictures(&self) -> Wanted {
        Wanted::default()
    }

    /// The background is already there.
    fn draw(&self, canvas: &mut Canvas, pictures: &Pictures);
}

/// Where a page leads.
#[derive(Debug, PartialEq, Eq)]
pub enum Go {
    /// This server was chosen.
    Server(SavedServer),
    /// These libraries were chosen, out of all there are.
    Pinned { libraries: Vec<Library>, pinned: Vec<String> },
    /// To the choice of server and libraries.
    Settings,
    /// To the launcher, with all other apps.
    AllApps,
    /// A film, a series, a season or an episode was tapped.
    Open(Item),
}
