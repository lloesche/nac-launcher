//! The whole app with a made-up server: by touch and by picture, without a window or a network.

mod flows;
mod pictures;
#[cfg(feature = "test-decoder")]
mod playback_flows;
mod server;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Duration;

use nac_app::{Car, Store, Touch, Window, WindowAction, WindowApp};
use nac_draw::Picture;

use super::{Backend, DriveIn};
use crate::plex::{Event, Failure, Request, Saved, SavedServer};

const STEP: Duration = Duration::from_millis(33);

#[derive(Default)]
struct Line {
    sent: Vec<Request>,
    events: VecDeque<Event>,
    /// Nothing was sent since the backend was told to rest.
    rests: bool,
    #[cfg(feature = "video-playback")]
    play_target: Option<crate::plex::PlayTarget>,
}

/// Takes down what is sent, and hands over what the test wants to have answered.
struct Fake {
    line: Rc<RefCell<Line>>,
    saved: Saved,
}

impl Backend for Fake {
    fn send(&self, request: Request) {
        let mut line = self.line.borrow_mut();
        line.sent.push(request);
        line.rests = false;
    }

    fn next_event(&mut self) -> Option<Event> {
        let event = self.line.borrow_mut().events.pop_front()?;
        // What the real one keeps by itself.
        if matches!(event, Event::Linked | Event::Unlinked) {
            let linked = matches!(event, Event::Linked);
            self.saved.account_token = linked.then(|| "token".into());
            self.saved.server = None;
        }
        Some(event)
    }

    fn saved(&self) -> &Saved {
        &self.saved
    }

    fn pin(&mut self, server: SavedServer, libraries: Vec<String>) {
        self.saved.server = Some(server);
        self.saved.pinned = libraries;
    }

    fn rest(&self) {
        self.line.borrow_mut().rests = true;
    }

    #[cfg(feature = "video-playback")]
    fn play_target(&self) -> Option<crate::plex::PlayTarget> {
        self.line.borrow().play_target.clone()
    }
}

struct Unit {
    app: DriveIn<Fake>,
    line: Rc<RefCell<Line>>,
    window: Window,
}

impl Unit {
    fn with(saved: Saved) -> Self {
        let line = Rc::<RefCell<Line>>::default();
        let fake = Fake { line: line.clone(), saved: saved.clone() };
        let app = DriveIn::with(fake, Store::in_memory(saved));
        Self { app, line, window: Window::Open }
    }

    /// Never linked before.
    fn new() -> Self {
        Self::with(Saved::default())
    }

    /// Linked, with a server and two pinned libraries, and everything loaded.
    fn at_home() -> Self {
        let mut unit = Self::with(linked(&["films", "series"]));
        unit.settle();
        unit
    }

    fn step(&mut self) -> WindowAction {
        self.app.update(&Car::unknown(), self.window, STEP)
    }

    fn steps(&mut self, time: Duration) {
        for _ in 0..time.div_duration_f32(STEP).ceil() as usize {
            self.step();
        }
    }

    /// What was sent since the last time.
    fn sent(&mut self) -> Vec<Request> {
        std::mem::take(&mut self.line.borrow_mut().sent)
    }

    fn event(&mut self, event: Event) {
        self.line.borrow_mut().events.push_back(event);
    }

    /// Steps once, and once more for each few events that are waiting.
    fn take_in(&mut self) {
        self.step();
        while !self.line.borrow().events.is_empty() {
            self.step();
        }
    }

    /// Lets the made-up server answer until nothing more is asked.
    fn settle(&mut self) {
        self.settle_with(server::answer);
    }

    /// The same with answers of the test's own; an empty list leaves a request
    /// without one.
    fn settle_with(&mut self, answer: impl Fn(&Request) -> Vec<Event>) {
        for _ in 0..100 {
            self.take_in();
            let sent = self.sent();
            if sent.is_empty() {
                return;
            }
            sent.iter().flat_map(&answer).for_each(|event| self.event(event));
        }
        panic!("it never stops asking");
    }

    fn fail(&mut self, request: Request, why: Failure) {
        self.event(Event::Failed { request, why });
        self.take_in();
    }

    fn tap(&mut self, x: i32, y: i32) {
        self.app.touch(Touch::Down { x, y });
        self.app.touch(Touch::Up { x, y });
    }

    /// Drags slowly and rests before lifting the finger, so nothing glides on.
    fn drag(&mut self, from: (i32, i32), to: (i32, i32)) {
        self.app.touch(Touch::Down { x: from.0, y: from.1 });
        self.app.touch(Touch::Move { x: to.0, y: to.1 });
        self.steps(Duration::from_secs(1));
        self.app.touch(Touch::Up { x: to.0, y: to.1 });
    }

    fn picture(&self) -> Picture {
        let mut picture = Picture::new();
        picture.record(800, 425, |canvas| self.app.draw(canvas));
        picture
    }
}

fn linked(pinned: &[&str]) -> Saved {
    Saved {
        client_id: "unit".into(),
        account_token: Some("token".into()),
        server: Some(SavedServer { id: "living-room".into(), ..SavedServer::default() }),
        pinned: pinned.iter().map(|&key| key.into()).collect(),
    }
}
