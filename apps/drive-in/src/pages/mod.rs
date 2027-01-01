//! The pages, and how one leads to the next.
//!
//! A page only says what it needs ([`View::needs`]) and where it leads ([`Go`]). Everything that
//! has to do with the connection is here, once: asking for what the page on show needs, connecting
//! to the chosen server before that, and trying again after a failure. A server that was found once
//! and is lost again is the business of [`Service`].

mod asking;
mod geometry;
mod gesture;
mod grid;
mod home;
mod icons;
mod letters;
mod link;
mod list;
mod load;
mod look;
mod pictures;
mod pins;
#[cfg(any(test, feature = "video-playback"))]
pub mod playback;
#[cfg(any(test, feature = "video-playback"))]
pub mod playback_draw;
mod rows;
mod scroll;
mod series;
mod servers;
mod shelves;
#[cfg(test)]
mod tests;
mod view;

use std::time::Duration;

use nac_app::{Canvas, Car, Store, Touch, Window, WindowAction, WindowApp};

use crate::plex::{Event, Failure, ItemKind, Library, Request, Saved, SavedServer, Service};
use asking::{Asking, Next};
use geometry::{HEIGHT, Rect, WIDTH};
use gesture::{Finger, Gesture};
use home::Home;
use icons::Icon;
use link::Link;
use pictures::Pictures;
use pins::Pins;
use rows::HEADER_HEIGHT;
use series::Series;
use servers::Servers;
use view::{Go, View};

/// Far more than arrive in a step; it only keeps a flood of them from holding up the page. Taking
/// one in is quick, even a picture or a long list: all the work on them is done before.
const EVENTS_PER_STEP: usize = 64;
/// The arrow back, on each page but the main one: that has a button of its own to the other apps.
const BACK: Rect = Rect::new(0.0, 0.0, 72.0, HEADER_HEIGHT);
const NOTICE_TIME: Duration = Duration::from_millis(2500);

#[cfg(not(feature = "video-playback"))]
#[derive(Default)]
struct PlaybackHost;

#[cfg(not(feature = "video-playback"))]
impl PlaybackHost {
    fn new() -> Self {
        Self
    }
    fn is_active(&self) -> bool {
        false
    }
    fn open_item<B: Backend>(&mut self, _backend: &B, _item: &crate::plex::Item) -> bool {
        false
    }
    fn handle_touch<B: Backend>(&mut self, _backend: &B, _touch: Touch) -> Option<WindowAction> {
        None
    }
    fn cancel_touch(&mut self) {}
    fn update(&mut self, _window: Window, _elapsed: Duration) -> bool {
        false
    }
    fn draw(&self, _canvas: &mut Canvas) -> bool {
        false
    }
    fn video_frame(&self) -> Option<nac_draw::Nv12Frame> {
        None
    }
    fn wants_top_screen(&self) -> bool {
        false
    }
    fn top_frame(&self) -> Option<nac_draw::Nv12Frame> {
        None
    }
    fn top_screen(&mut self, _notice: nac_app::TopNotice) {}
    fn sound(&mut self, _notice: nac_app::SoundNotice) {}
    fn take_sound_request(&mut self) -> Option<bool> {
        None
    }
    fn on_stop(&mut self) {}
}

#[cfg(feature = "video-playback")]
use playback::PlaybackHost;

/// What the pages use of [`Service`], so that tests can do without a network.
pub trait Backend {
    fn send(&self, request: Request);
    fn next_event(&mut self) -> Option<Event>;
    fn saved(&self) -> &Saved;
    fn pin(&mut self, server: SavedServer, libraries: Vec<String>);
    fn rest(&self);
    #[cfg(feature = "video-playback")]
    fn play_target(&self) -> Option<crate::plex::PlayTarget> {
        None
    }
}

impl Backend for Service {
    fn send(&self, request: Request) {
        Service::send(self, request);
    }

    fn next_event(&mut self) -> Option<Event> {
        Service::next_event(self)
    }

    fn saved(&self) -> &Saved {
        Service::saved(self)
    }

    fn pin(&mut self, server: SavedServer, libraries: Vec<String>) {
        Service::pin(self, server, libraries);
    }

    fn rest(&self) {
        Service::rest(self);
    }

    #[cfg(feature = "video-playback")]
    fn play_target(&self) -> Option<crate::plex::PlayTarget> {
        Service::play_target(self)
    }
}

enum Page {
    Link(Link),
    Servers(Servers),
    Pins(Pins),
    Home(Home),
    Series(Series),
}

impl Page {
    /// Where the app starts, given what is known already.
    fn first(saved: &Saved) -> Self {
        if saved.account_token.is_none() {
            Self::Link(Link::new())
        } else if saved.server.is_none() || saved.pinned.is_empty() {
            Self::Servers(Servers::new())
        } else {
            Self::Home(Home::new(saved.pinned.clone()))
        }
    }

    fn view(&self) -> &dyn View {
        match self {
            Self::Link(page) => page,
            Self::Servers(page) => page,
            Self::Pins(page) => page,
            Self::Home(page) => page,
            Self::Series(page) => page,
        }
    }

    fn view_mut(&mut self) -> &mut dyn View {
        match self {
            Self::Link(page) => page,
            Self::Servers(page) => page,
            Self::Pins(page) => page,
            Self::Home(page) => page,
            Self::Series(page) => page,
        }
    }
}

pub struct DriveIn<B> {
    backend: B,
    store: Store<Saved>,
    /// The page on show.
    top: Page,
    /// Where "back" leads, the last one first.
    below: Vec<Page>,
    /// The chosen server.
    server: Option<SavedServer>,
    /// The one that the pinned libraries and the main page belong to. Another one takes its place
    /// only when libraries of it were pinned: until then "back" leads to where everything was.
    home_server: Option<SavedServer>,
    /// It was found since it was chosen or the app started. Before, it isn't asked for anything.
    connected: bool,
    asking: Asking,
    pictures: Pictures,
    /// Other pictures may be seen than before, so they have to be worked out again.
    view_changed: bool,
    finger: Finger,
    /// How much longer the message about playing is shown.
    notice: Duration,
    /// The window is on the screen, or only covered.
    open: bool,
    /// A touch has asked to close the window, which happens with the next step.
    closing: bool,
    playback: PlaybackHost,
}

impl DriveIn<Service> {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        let store = Store::<Saved>::open();
        Self::with(Service::start(store.get().clone()), store)
    }
}

impl<B: Backend> DriveIn<B> {
    fn with(backend: B, store: Store<Saved>) -> Self {
        let saved = backend.saved();
        let server = saved.server.clone();
        Self {
            top: Page::first(saved),
            below: Vec::new(),
            server: server.clone(),
            home_server: server,
            connected: false,
            asking: Asking::default(),
            pictures: Pictures::default(),
            view_changed: true,
            finger: Finger::default(),
            notice: Duration::ZERO,
            open: false,
            closing: false,
            playback: PlaybackHost::new(),
            backend,
            store,
        }
    }

    /// One page back; from the first one, the window closes and the app goes on.
    fn back(&mut self) -> WindowAction {
        let Some(page) = self.below.pop() else {
            return WindowAction::Close;
        };
        self.replace(page);
        self.asking.hurry();
        if matches!(self.top, Page::Home(_)) && !self.is_at_home() {
            // Another server was chosen, but none of its libraries.
            self.turn_to(self.home_server.clone());
            self.top.view_mut().outdate();
        }
        WindowAction::Keep
    }

    /// Shows `page` in the place of the one on show.
    fn replace(&mut self, page: Page) {
        self.top = page;
        self.page_changed();
    }

    /// Shows `page`, from which "back" leads to the one on show now.
    fn show(&mut self, page: Page) {
        let before = std::mem::replace(&mut self.top, page);
        self.below.push(before);
        self.page_changed();
    }

    fn page_changed(&mut self) {
        self.finger = Finger::default();
        self.view_changed = true;
    }

    /// Shows `page` as the first one.
    fn start_over(&mut self, page: Page) {
        self.below.clear();
        self.replace(page);
    }

    fn go(&mut self, go: Go) {
        match go {
            Go::AllApps => self.closing = true,
            Go::Settings => self.show(Page::Servers(Servers::new())),
            Go::Server(server) => {
                let pins = self.choose_server(server);
                self.show(pins);
            }
            Go::Pinned { libraries, pinned } => {
                if let Some(server) = &self.server {
                    self.backend.pin(server.clone(), pinned.clone());
                }
                self.home_server.clone_from(&self.server);
                let mut home = Home::new(pinned);
                home.set_libraries(libraries);
                self.start_over(Page::Home(home));
            }
            Go::Open(item) => match item.kind {
                ItemKind::Series => self.show(Page::Series(Series::new(item))),
                ItemKind::Season => self.show(Page::Series(Series::of_season(item))),
                ItemKind::Film | ItemKind::Episode => self.open_playable(item),
            },
        }
    }

    /// Returns the page that follows.
    fn choose_server(&mut self, server: SavedServer) -> Page {
        self.turn_to(Some(server));
        // Another server has other libraries, even if their keys are the same.
        let pinned = self.is_at_home().then(|| self.backend.saved().pinned.clone());
        Page::Pins(Pins::new(pinned.unwrap_or_default()))
    }

    fn turn_to(&mut self, server: Option<SavedServer>) {
        let stays = id(&self.server) == id(&server);
        self.server = server;
        if !stays {
            self.disconnect();
        }
    }

    /// Whether the chosen server is the one of the main page.
    fn is_at_home(&self) -> bool {
        id(&self.server) == id(&self.home_server)
    }

    fn connected_to(&mut self, server: &str) {
        if id(&self.server) == Some(server) {
            self.connected = true;
            // Also after a failure, as soon as there is a way again.
            self.asking.hurry();
        }
    }

    /// The service has forgotten what it was asked for, so nothing is on its way any more.
    fn disconnect(&mut self) {
        self.connected = false;
        self.pictures = Pictures::default();
    }

    /// An event for a page that is gone finds nobody and is dropped.
    fn event(&mut self, event: Event) {
        match event {
            Event::Code { code } => {
                if let Page::Link(link) = &mut self.top {
                    link.show_code(code);
                }
            }
            Event::CodeExpired => {
                if let Page::Link(link) = &mut self.top {
                    link.expire();
                }
            }
            Event::Linked => {
                if matches!(self.top, Page::Link(_)) {
                    self.disconnect();
                    let first = Page::first(self.backend.saved());
                    self.start_over(first);
                }
            }
            Event::Unlinked => {
                self.disconnect();
                if !matches!(self.top, Page::Link(_)) {
                    self.start_over(Page::Link(Link::new()));
                }
            }
            Event::Servers(servers) => {
                if let Page::Servers(page) = &mut self.top
                    && let Some(Go::Server(only)) = page.set(servers)
                {
                    let pins = self.choose_server(only);
                    self.replace(pins);
                }
            }
            Event::Connected { server } => self.connected_to(&server),
            // Before the connection is there, they are those of the server chosen before.
            Event::Libraries(libraries) if self.connected => {
                if let Page::Pins(pins) = &mut self.top {
                    pins.set(libraries);
                } else if self.is_at_home()
                    && let Some(home) = self.home()
                {
                    home.set_libraries(libraries.clone());
                    if home.has_no_library() {
                        self.choose_libraries(libraries);
                    }
                }
            }
            Event::Libraries(_) => {}
            Event::Items { library, items } => {
                if let Some(home) = self.home() {
                    home.set_items(&library, items);
                }
            }
            Event::Shelves { library, shelves } => {
                if let Some(home) = self.home() {
                    home.set_shelves(&library, shelves);
                }
            }
            Event::Seasons { series, seasons } => {
                if let Page::Series(page) = &mut self.top {
                    page.set_seasons(&series, seasons);
                }
            }
            Event::Episodes { season, episodes } => {
                if let Page::Series(page) = &mut self.top {
                    page.set_episodes(&season, episodes);
                }
            }
            Event::Picture { id, image } => self.pictures.arrived(id, image),
            Event::Failed { request, why } => self.request_failed(&request, why),
        }
    }

    /// The main page, also while another one is on top of it.
    fn home(&mut self) -> Option<&mut Home> {
        std::iter::once(&mut self.top).chain(&mut self.below).find_map(|page| match page {
            Page::Home(home) => Some(home),
            _ => None,
        })
    }

    /// The pinned libraries are all gone from the server. If it has no others, "back" leads to the
    /// choice of another server.
    fn choose_libraries(&mut self, libraries: Vec<Library>) {
        let mut pins = Pins::new(Vec::new());
        pins.set(libraries);
        self.start_over(Page::Servers(Servers::new()));
        self.show(Page::Pins(pins));
    }

    fn request_failed(&mut self, request: &Request, why: Failure) {
        if self.asking.is_waiting_for(request) {
            self.page_failed(why);
        }
    }

    fn page_failed(&mut self, why: Failure) {
        self.top.view_mut().fail(why);
        self.asking.failed();
    }

    /// What has to be asked for next: the page's own need, or the connection it takes.
    fn need(&self) -> Option<Request> {
        let need = self.top.view().needs()?;
        let of_account = matches!(need, Request::NewCode | Request::Servers);
        match &self.server {
            Some(server) if !of_account && !self.connected => {
                Some(Request::Connect { server: server.id.clone() })
            }
            _ => Some(need),
        }
    }

    fn ask(&mut self, elapsed: Duration) {
        if std::mem::take(&mut self.view_changed) {
            self.ask_for_pictures();
        }
        match self.asking.step(self.need(), elapsed) {
            Next::Nothing => {}
            Next::Send(request) => self.backend.send(request),
            Next::GiveUp => self.page_failed(Failure::Offline),
        }
    }

    fn ask_for_pictures(&mut self) {
        let mut wanted = self.top.view().pictures();
        for page in &self.below {
            wanted.append(page.view().pictures().behind());
        }
        self.pictures.want(wanted);
        if self.connected
            && let Some(request) = self.pictures.request()
        {
            self.backend.send(request);
        }
    }

    fn save(&mut self) {
        let saved = self.backend.saved();
        if self.store.get() != saved {
            self.store.change(|stored| stored.clone_from(saved));
        }
    }

    /// What was loaded before may be hours old: it is shown, and asked for again.
    fn opened(&mut self) {
        self.top.view_mut().outdate();
        for page in &mut self.below {
            page.view_mut().outdate();
        }
        self.asking.restart();
        self.view_changed = true;
    }

    fn has_arrow(&self) -> bool {
        !matches!(self.top, Page::Home(_))
    }

    fn closed(&mut self) {
        self.closing = false;
        self.notice = Duration::ZERO;
        self.finger = Finger::default();
        self.playback.cancel_touch();
        self.pictures.clear();
        if let Some(request) = self.pictures.request() {
            self.backend.send(request);
        }
        self.backend.rest();
    }

    fn open_playable(&mut self, item: crate::plex::Item) {
        if self.playback.open_item(&self.backend, &item) {
            self.finger = Finger::default();
            self.view_changed = true;
        } else {
            self.notice = NOTICE_TIME;
        }
    }

    fn after_playback_ended(&mut self) {
        self.top.view_mut().outdate();
        self.asking.hurry();
        self.view_changed = true;
    }
}

fn id(server: &Option<SavedServer>) -> Option<&str> {
    server.as_ref().map(|server| server.id.as_str())
}

impl<B: Backend> WindowApp for DriveIn<B> {
    fn draw(&self, canvas: &mut Canvas) {
        if self.playback.draw(canvas) {
            return;
        }
        look::fill(canvas, Rect::new(0.0, 0.0, WIDTH, HEIGHT), look::BACKGROUND);
        self.top.view().draw(canvas, &self.pictures);
        if self.has_arrow() {
            Icon::Back.draw(canvas, BACK.centre(), look::PRIMARY);
        }
        if !self.notice.is_zero() {
            look::notice(canvas, "Playing isn't built in yet");
        }
    }

    fn video_frame(&self) -> Option<nac_draw::Nv12Frame> {
        self.playback.video_frame()
    }

    fn wants_top_screen(&self) -> bool {
        self.playback.wants_top_screen()
    }

    fn top_frame(&self) -> Option<nac_draw::Nv12Frame> {
        self.playback.top_frame()
    }

    fn top_screen(&mut self, notice: nac_app::TopNotice) {
        self.playback.top_screen(notice);
    }

    fn is_idle(&self) -> bool {
        !self.playback.is_active()
    }

    fn sound(&mut self, notice: nac_app::SoundNotice) {
        self.playback.sound(notice);
    }

    fn take_sound_request(&mut self) -> Option<bool> {
        self.playback.take_sound_request()
    }

    fn on_stop(&mut self) {
        self.playback.on_stop();
    }

    fn touch(&mut self, touch: Touch) {
        if self.playback.is_active() {
            match self.playback.handle_touch(&self.backend, touch) {
                Some(WindowAction::Keep) => self.after_playback_ended(),
                Some(WindowAction::Close) => self.closing = true,
                None => {}
            }
            return;
        }
        let caught = match touch {
            Touch::Down { x, y } => self.top.view_mut().catch((x as f32, y as f32)),
            _ => false,
        };
        let Some(gesture) = self.finger.feed(touch, caught) else {
            return;
        };
        self.view_changed = true;
        if matches!(gesture, Gesture::Tap(_)) {
            self.asking.hurry();
        }
        if matches!(gesture, Gesture::Tap(at) if self.has_arrow() && BACK.contains(at)) {
            self.closing = self.back() == WindowAction::Close;
            return;
        }
        if let Some(go) = self.top.view_mut().gesture(gesture) {
            self.go(go);
        }
    }

    fn update(&mut self, _car: &Car, window: Window, elapsed: Duration) -> WindowAction {
        if self.playback.update(window, elapsed) {
            self.after_playback_ended();
        }
        // Also while the window is closed: the code may be entered then, and the car switched off
        // before anyone looks here again.
        for _ in 0..EVENTS_PER_STEP {
            let Some(event) = self.backend.next_event() else { break };
            self.event(event);
            self.view_changed = true;
        }
        self.save();
        let open = window != Window::Closed;
        if open != self.open {
            self.open = open;
            if open { self.opened() } else { self.closed() }
        }
        if !open {
            return WindowAction::Keep;
        }
        self.notice = self.notice.saturating_sub(elapsed);
        self.view_changed |= self.top.view_mut().step(elapsed);
        // Behind another page of the unit, nobody waits for anything.
        if window == Window::Open {
            self.ask(elapsed);
        }
        if std::mem::take(&mut self.closing) { WindowAction::Close } else { WindowAction::Keep }
    }
}
