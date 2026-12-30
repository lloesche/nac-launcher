//! The choice of a server.

use std::time::Duration;

use nac_app::{Align, Canvas, Point};

use super::gesture::Gesture;
use super::icons::Icon;
use super::list::List;
use super::look::{self, ACCENT, SECONDARY};
use super::pictures::Pictures;
use super::rows::{self, ROW_HEIGHT, ROWS};
use super::view::{Go, View};
use crate::plex::{Failure, Request, SavedServer, Server};

const EMPTY: (&str, &str) = ("No media server", "There is no server in this account yet.");
const NAME_WIDTH: f32 = 470.0;
const STATE_RIGHT: f32 = 716.0;
const STATE_BASELINE: f32 = 43.0;
const CHEVRON_X: f32 = 753.0;

pub struct Servers {
    servers: List<Server>,
}

impl Servers {
    pub fn new() -> Self {
        Self { servers: List::new(&ROWS) }
    }

    /// If there is only one, there is nothing to choose. But someone who came back from the page
    /// that follows wants to see the list.
    pub fn set(&mut self, servers: Vec<Server>) -> Option<Go> {
        let first_time = self.servers.items().is_empty();
        self.servers.set(servers);
        match self.servers.items() {
            [only] if first_time => Some(choice(only)),
            _ => None,
        }
    }
}

fn choice(server: &Server) -> Go {
    Go::Server(SavedServer { id: server.id.clone(), name: server.name.clone() })
}

impl View for Servers {
    fn needs(&self) -> Option<Request> {
        self.servers.wanted().then_some(Request::Servers)
    }

    fn fail(&mut self, why: Failure) {
        self.servers.fail(why);
    }

    fn outdate(&mut self) {
        self.servers.outdate();
    }

    fn gesture(&mut self, gesture: Gesture) -> Option<Go> {
        let index = self.servers.gesture(gesture)?;
        let server = &self.servers.items()[index];
        server.online.then(|| choice(server))
    }

    fn catch(&mut self, at: Point) -> bool {
        self.servers.catch(at)
    }

    fn step(&mut self, elapsed: Duration) -> bool {
        self.servers.step(elapsed)
    }

    fn draw(&self, canvas: &mut Canvas, _pictures: &Pictures) {
        rows::draw(canvas, "Choose a server", &self.servers, EMPTY, |canvas, server, y| {
            rows::name(canvas, y, Icon::Server, &server.name, NAME_WIDTH, server.online);
            let state = match (server.online, server.owned) {
                (false, _) => "Offline",
                (true, false) => "Shared with you",
                (true, true) => "",
            };
            let style = look::label(20.0, SECONDARY).align(Align::Right);
            canvas.text(state, (STATE_RIGHT, y + STATE_BASELINE), &style);
            if server.online {
                look::chevron(canvas, (CHEVRON_X, y + ROW_HEIGHT / 2.0), ACCENT);
            }
        });
    }
}
