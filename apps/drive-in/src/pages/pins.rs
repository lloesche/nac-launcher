//! The choice of the libraries in the bar on the left.

use std::time::Duration;

use nac_app::{Canvas, Point};

use super::geometry::Rect;
use super::gesture::Gesture;
use super::icons::Icon;
use super::list::List;
use super::look::{self, ACCENT, NO_LIBRARY, PRIMARY, SECONDARY};
use super::pictures::Pictures;
use super::rows::{self, ROWS};
use super::view::{Go, View};
use crate::plex::{Failure, Library, LibraryKind, Request};

const TITLE_WIDTH: f32 = 460.0;
const HALF_WIDTH: f32 = 96.0;
const OFF_X: f32 = 580.0;
const ON_X: f32 = OFF_X + HALF_WIDTH;
const SWITCH_BASELINE: f32 = 40.0;
const UNDERLINE_Y: f32 = 50.0;
const DONE: Rect = Rect::new(609.0, 361.0, 160.0, 58.0);

pub struct Pins {
    libraries: List<Library>,
    pinned: Vec<String>,
}

impl Pins {
    pub fn new(pinned: Vec<String>) -> Self {
        Self { libraries: List::new(&ROWS), pinned }
    }

    pub fn set(&mut self, libraries: Vec<Library>) {
        // One that is gone would count as chosen without being seen.
        self.pinned.retain(|key| libraries.iter().any(|library| library.key == *key));
        self.libraries.set(libraries);
    }

    fn is_pinned(&self, library: &Library) -> bool {
        self.pinned.contains(&library.key)
    }

    fn can_finish(&self) -> bool {
        self.libraries.gap().is_none() && !self.pinned.is_empty()
    }

    fn finish(&self) -> Go {
        // In the server's order, however they were chosen.
        let libraries = self.libraries.items();
        let pinned = libraries.iter().filter(|library| self.is_pinned(library));
        Go::Pinned {
            pinned: pinned.map(|library| library.key.clone()).collect(),
            libraries: libraries.to_vec(),
        }
    }

    fn switch(&mut self, index: usize, on: bool) {
        let key = self.libraries.items()[index].key.clone();
        self.pinned.retain(|pinned| *pinned != key);
        if on {
            self.pinned.push(key);
        }
    }
}

impl View for Pins {
    fn needs(&self) -> Option<Request> {
        self.libraries.wanted().then_some(Request::Libraries)
    }

    fn fail(&mut self, why: Failure) {
        self.libraries.fail(why);
    }

    fn outdate(&mut self) {
        self.libraries.outdate();
    }

    fn gesture(&mut self, gesture: Gesture) -> Option<Go> {
        let tapped = self.libraries.gesture(gesture);
        let Gesture::Tap(at) = gesture else { return None };
        if DONE.contains(at) && self.can_finish() {
            return Some(self.finish());
        }
        if (OFF_X..ON_X + HALF_WIDTH).contains(&at.0) {
            self.switch(tapped?, at.0 >= ON_X);
        }
        None
    }

    fn catch(&mut self, at: Point) -> bool {
        self.libraries.catch(at)
    }

    fn step(&mut self, elapsed: Duration) -> bool {
        self.libraries.step(elapsed)
    }

    fn draw(&self, canvas: &mut Canvas, _pictures: &Pictures) {
        rows::draw(canvas, "Pin libraries", &self.libraries, NO_LIBRARY, |canvas, library, y| {
            rows::name(canvas, y, library_icon(library.kind), &library.title, TITLE_WIDTH, true);
            let pinned = self.is_pinned(library);
            half(canvas, OFF_X, y, "OFF", !pinned);
            half(canvas, ON_X, y, "ON", pinned);
        });
        if self.libraries.gap().is_none() {
            look::button(canvas, DONE, "Done", self.can_finish());
        }
    }
}

/// One half of a switch, `OFF` or `ON`, like on the launcher's page.
fn half(canvas: &mut Canvas, x: f32, y: f32, text: &str, active: bool) {
    let (color, height) = if active { (PRIMARY, 8.0) } else { (SECONDARY, 2.0) };
    let style = look::centred(23.0, color);
    canvas.text(text, (x + HALF_WIDTH / 2.0, y + SWITCH_BASELINE), &style);
    look::fill(canvas, Rect::new(x, y + UNDERLINE_Y, HALF_WIDTH, height), ACCENT);
}

pub fn library_icon(kind: LibraryKind) -> Icon {
    match kind {
        LibraryKind::Films => Icon::Films,
        LibraryKind::Series => Icon::Series,
    }
}
