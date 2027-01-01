//! Has the unit's navigation ask for the top screen again whenever the right to draw there changed.
//!
//! The navigation draws its map there by the window manager's answer to its own last request, and
//! requests only when it is told the cluster's view. Told "stop" in between, it goes on drawing over
//! our picture; refused once, it stays away after we have left. So [`Navigation`] tells it the
//! present view again, with the same call that the unit's own navigation app uses. See "The top
//! screen" in `docs/design.md`.

use std::io::{Read, Write};
use std::time::{Duration, Instant};

use nac_dbus::{Body, Connection, Error as DbusError, Event, Method, Mode};

use crate::car::Car;
use crate::process::log;
use crate::signal::CLUSTER_DISPLAY_MODE;

/// How long the cluster's view and our screen must have stayed the same before the call, so that it
/// never carries a view that the unit has already left.
const SETTLE: Duration = Duration::from_millis(300);

const CALL_TIMEOUT: Duration = Duration::from_secs(3);

const SHOW_MAP: Method<'static> = Method {
    destination: "com.tomtom.mapviewer.MapViewerControl",
    path: "/com/tomtom/mapviewer",
    interface: "com.tomtom.mapviewer.MapViewerControl",
    member: "SetMapViewMode",
};

/// The navigation has one map for the cluster, and doesn't look at the session.
const SESSION: u32 = 0;
const CLUSTER_MAP: u32 = 1;

/// A view of the instrument cluster in which the navigation draws if nobody else does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapView {
    Full,
    Half,
    PopUp,
}

impl MapView {
    /// The cluster's present view; `None` if it shows nothing of the unit, or that is unknown.
    pub(crate) fn of(car: &Car) -> Option<Self> {
        match car.get(CLUSTER_DISPLAY_MODE)? {
            1 => Some(Self::Full),
            2 => Some(Self::PopUp),
            3 => Some(Self::Half),
            _ => None,
        }
    }

    /// The call that tells the navigation this view, for a connection to the system bus.
    pub fn call(self) -> Result<(Method<'static>, Body), DbusError> {
        let (width, height, mode) = match self {
            Self::Full => (768, 400, 0x1040),
            Self::Half => (384, 400, 0x1041),
            Self::PopUp => (384, 400, 0x1042),
        };
        let mut body = Body::new();
        body.uint32(SESSION).uint32(CLUSTER_MAP).structure(|size| {
            size.uint16(width).uint16(height);
            Ok(())
        })?;
        body.uint16(mode);
        Ok((SHOW_MAP, body))
    }
}

/// Watches an app's top screen and the cluster's view, and makes the call when it is due.
///
/// Nothing here waits, and no error reaches the app: the call is a favour to the navigation, and the
/// next change brings the next one.
pub(crate) struct Navigation<S> {
    /// The app's screen (see [`Navigation::step`]) and the cluster's view at the last step.
    seen: (Option<u32>, Option<MapView>),
    due: Option<Instant>,
    /// Opened for the first call and then kept, so that the last one can go out at the app's end.
    bus: Option<Connection<S>>,
    failure_logged: bool,
}

impl<S: Read + Write> Navigation<S> {
    pub(crate) fn new() -> Self {
        Self { seen: (None, None), due: None, bus: None, failure_logged: false }
    }

    /// Takes the next step, at every step of the app.
    ///
    /// `screen` is `TopScreen::view_changes` while the app has the top screen open, else `None`.
    pub(crate) fn step(
        &mut self,
        now: Instant,
        screen: Option<u32>,
        view: Option<MapView>,
        open: &mut impl FnMut(&str, Mode, Instant) -> Result<Connection<S>, DbusError>,
    ) {
        // Before its first view, the screen hasn't changed anything for the navigation.
        let seen = (screen.filter(|&changes| changes > 0), view);
        if seen != self.seen {
            if seen.0.is_some() || self.seen.0.is_some() {
                self.due = Some(now + SETTLE);
            }
            self.seen = seen;
        }
        let result = self.drive(now).and_then(|()| match (self.due, view) {
            (Some(due), Some(view)) if now >= due => {
                if self.bus.is_none() {
                    self.bus =
                        Some(open(nac_dbus::SYSTEM_BUS_PATH, Mode::Bus, now + CALL_TIMEOUT)?);
                }
                self.tell(now, view)
            }
            (Some(due), None) if now >= due => {
                self.due = None;
                Ok(())
            }
            _ => Ok(()),
        });
        if let Err(err) = result {
            self.bus = None;
            self.due = None;
            self.log_once(&err);
        }
    }

    /// The app ends and has just given the top screen back: makes the last call at once, if that
    /// is possible without waiting. Otherwise the launcher's call follows.
    pub(crate) fn finish(&mut self, now: Instant, view: Option<MapView>) {
        if let Some(view) = view
            && (self.seen.0.is_some() || self.due.is_some())
        {
            let _ = self.tell(now, view);
        }
    }

    /// Makes the call, or leaves it due while the connection is being set up.
    fn tell(&mut self, now: Instant, view: MapView) -> Result<(), DbusError> {
        if let Some(bus) = self.bus.as_mut().filter(|bus| bus.is_ready()) {
            let (method, body) = view.call()?;
            bus.call_no_auto_start(method, &body, now + CALL_TIMEOUT)?;
            self.due = None;
        }
        self.drive(now)
    }

    fn drive(&mut self, now: Instant) -> Result<(), DbusError> {
        let Some(bus) = &mut self.bus else {
            return Ok(());
        };
        bus.drive(now)?;
        let mut refused = None;
        while let Some(event) = bus.pop_event() {
            if let Event::Reply { result: Err(err), .. } = event {
                refused = Some(err);
            }
        }
        if let Some(err) = refused {
            self.log_once(&err);
        }
        Ok(())
    }

    fn log_once(&mut self, err: &DbusError) {
        if !std::mem::replace(&mut self.failure_logged, true) {
            log(format_args!("the navigation can't be told the cluster's view: {err}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::io;
    use std::rc::Rc;

    use super::*;

    /// The system bus with the navigation behind it, in memory.
    #[derive(Default)]
    struct FakeBus {
        to_app: VecDeque<u8>,
        from_app: Vec<u8>,
        signed_in: bool,
        /// Doesn't answer, not even the handshake.
        hangs: bool,
        opened: usize,
        /// Mode of each `SetMapViewMode`.
        told: Vec<u16>,
    }

    impl FakeBus {
        fn take_messages(&mut self) {
            if self.hangs {
                return;
            }
            if !self.signed_in {
                let Some(end) = self.from_app.windows(2).position(|w| w == b"\r\n") else {
                    return;
                };
                self.from_app.drain(..end + 2);
                self.to_app.extend(b"OK 0123456789abcdef0123456789abcdef\r\n");
                self.signed_in = true;
            }
            if self.from_app.starts_with(b"BEGIN\r\n") {
                self.from_app.drain(..7);
            }
            while self.from_app.len() >= 16 {
                let word = |at: usize| {
                    u32::from_le_bytes(self.from_app[at..at + 4].try_into().unwrap()) as usize
                };
                let (body_len, serial, fields_len) = (word(4), word(8), word(12));
                let body_at = (16 + fields_len).next_multiple_of(8);
                if self.from_app.len() < body_at + body_len {
                    return;
                }
                let message: Vec<u8> = self.from_app.drain(..body_at + body_len).collect();
                let header = String::from_utf8_lossy(&message[..body_at]).into_owned();
                let mut answer = Body::new();
                if header.contains("SetMapViewMode") {
                    assert!(header.contains("uu(qq)q"), "{header}");
                    let body = &message[body_at..];
                    assert_eq!(body[..8], [0, 0, 0, 0, 1, 0, 0, 0], "session and map");
                    self.told.push(u16::from_le_bytes([body[12], body[13]]));
                } else {
                    answer.string(":1.99").unwrap();
                }
                self.answer(serial as u32, &answer);
            }
        }

        fn answer(&mut self, serial: u32, body: &Body) {
            let mut fields = Body::new();
            fields
                .structure(|s| {
                    s.byte(5).variant("u", |v| {
                        v.uint32(serial);
                        Ok(())
                    })?;
                    Ok(())
                })
                .unwrap();
            if !body.signature().is_empty() {
                fields
                    .structure(|s| {
                        s.byte(8).variant("g", |v| {
                            v.dbus_signature(body.signature())?;
                            Ok(())
                        })?;
                        Ok(())
                    })
                    .unwrap();
            }
            let mut out = vec![b'l', 2, 0, 1];
            for word in [body.bytes().len() as u32, serial, fields.bytes().len() as u32] {
                out.extend(word.to_le_bytes());
            }
            out.extend(fields.bytes());
            out.resize(out.len().next_multiple_of(8), 0);
            out.extend(body.bytes());
            self.to_app.extend(out);
        }
    }

    struct FakeStream(Rc<RefCell<FakeBus>>);

    impl Read for FakeStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self.0.borrow_mut().to_app.read(buf)? {
                0 => Err(io::ErrorKind::WouldBlock.into()),
                n => Ok(n),
            }
        }
    }

    impl Write for FakeStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut bus = self.0.borrow_mut();
            bus.from_app.extend(buf);
            bus.take_messages();
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    const FULL: u16 = 0x1040;
    const HALF: u16 = 0x1041;
    const POP_UP: u16 = 0x1042;

    struct Rig {
        bus: Rc<RefCell<FakeBus>>,
        /// Connecting fails.
        no_bus: bool,
        navigation: Navigation<FakeStream>,
        now: Instant,
        screen: Option<u32>,
        view: Option<MapView>,
    }

    impl Rig {
        fn new() -> Self {
            Self {
                bus: Rc::default(),
                no_bus: false,
                navigation: Navigation::new(),
                now: Instant::now(),
                screen: None,
                view: Some(MapView::Full),
            }
        }

        /// An app that has shown its picture for a while.
        fn showing() -> Self {
            let mut rig = Self::new();
            rig.screen = Some(1);
            assert_eq!(rig.run(1_000), [FULL]);
            rig
        }

        /// Lets `ms` milliseconds pass in steps of 30 a second; returns what the navigation was told.
        fn run(&mut self, ms: u64) -> Vec<u16> {
            let end = self.now + Duration::from_millis(ms);
            while self.now < end {
                self.now += Duration::from_millis(33);
                let (shared, no_bus) = (Rc::clone(&self.bus), self.no_bus);
                let mut open = |path: &str, mode, deadline| {
                    assert_eq!((path, mode), (nac_dbus::SYSTEM_BUS_PATH, Mode::Bus));
                    if no_bus {
                        return Err(DbusError::Disconnected);
                    }
                    shared.borrow_mut().opened += 1;
                    Ok(Connection::new(FakeStream(Rc::clone(&shared)), mode, 0, deadline))
                };
                self.navigation.step(self.now, self.screen, self.view, &mut open);
            }
            self.told()
        }

        fn told(&self) -> Vec<u16> {
            std::mem::take(&mut self.bus.borrow_mut().told)
        }
    }

    #[test]
    fn the_navigation_is_told_once_after_our_picture_appeared_and_again_after_it_has_gone() {
        let mut rig = Rig::new();
        assert!(rig.run(2_000).is_empty(), "the app has no top screen");
        rig.screen = Some(0);
        assert!(rig.run(2_000).is_empty(), "the screen is still opening");

        rig.screen = Some(1);
        assert!(rig.run(250).is_empty(), "too early: the view may still change");
        assert_eq!(rig.run(350), [FULL]);
        assert!(rig.run(5_000).is_empty(), "once is enough");

        rig.screen = Some(2);
        assert_eq!(rig.run(1_000), [FULL], "hidden by the app, the cluster's view is the same");
        rig.screen = None;
        assert_eq!(rig.run(1_000), [FULL], "given back");
        rig.view = Some(MapView::Half);
        assert!(rig.run(1_000).is_empty(), "no longer our business");
        assert_eq!(rig.bus.borrow().opened, 1, "one connection for all calls");
    }

    #[test]
    fn each_view_of_the_cluster_is_told_after_it_has_settled_and_only_the_last_one() {
        let mut rig = Rig::showing();
        for (view, mode) in [(MapView::Half, HALF), (MapView::PopUp, POP_UP), (MapView::Full, FULL)]
        {
            rig.view = Some(view);
            assert!(rig.run(250).is_empty());
            // Our screen follows the cluster a little later, and the time starts again.
            rig.screen = rig.screen.map(|changes| changes + 1);
            assert!(rig.run(250).is_empty());
            assert_eq!(rig.run(1_000), [mode]);
        }
        for view in [MapView::Half, MapView::PopUp, MapView::Half] {
            rig.view = Some(view);
            assert!(rig.run(100).is_empty());
        }
        assert_eq!(rig.run(1_000), [HALF]);
    }

    #[test]
    fn nothing_is_told_while_the_cluster_shows_nothing_of_the_unit() {
        let mut rig = Rig::showing();
        rig.view = None;
        rig.screen = Some(2);
        assert!(rig.run(5_000).is_empty());
        rig.navigation.finish(rig.now, rig.view);
        assert!(rig.told().is_empty());

        rig.view = Some(MapView::Full);
        rig.screen = Some(3);
        assert_eq!(rig.run(1_000), [FULL]);
    }

    #[test]
    fn an_app_that_ends_tells_the_navigation_at_once() {
        let mut rig = Rig::showing();
        rig.navigation.finish(rig.now, Some(MapView::Half));
        assert_eq!(rig.told(), [HALF]);

        // One that gave the screen back long ago has nothing to say.
        let mut rig = Rig::showing();
        rig.screen = None;
        assert_eq!(rig.run(1_000), [FULL]);
        rig.navigation.finish(rig.now, rig.view);
        assert!(rig.told().is_empty());

        // Without a connection, it doesn't wait for one.
        let mut rig = Rig::new();
        rig.screen = Some(1);
        rig.run(100);
        rig.navigation.finish(rig.now, rig.view);
        assert_eq!(rig.bus.borrow().opened, 0);
    }

    #[test]
    fn a_missing_or_hanging_bus_is_tried_again_with_the_next_change() {
        let mut rig = Rig::new();
        rig.no_bus = true;
        rig.screen = Some(1);
        assert!(rig.run(1_000).is_empty());
        rig.no_bus = false;
        rig.bus.borrow_mut().hangs = true;
        rig.screen = Some(2);
        assert!(rig.run(10_000).is_empty());
        assert_eq!(rig.bus.borrow().opened, 1, "no endless attempts");

        *rig.bus.borrow_mut() = FakeBus::default();
        rig.screen = Some(3);
        assert_eq!(rig.run(1_000), [FULL]);
    }

    #[test]
    fn map_view_follows_the_cluster_and_is_unknown_without_it() {
        use crate::car::ValueSource;
        use crate::signal::{CLUSTER_DISPLAY_MODE_ID, IGNITION_ID};

        let t0 = Instant::now();
        let mut car = Car::new();
        assert_eq!(MapView::of(&car), None);
        car.on_connected(t0);
        car.apply_signal(IGNITION_ID, &[1], ValueSource::Push, t0);
        for (mode, view) in [
            (0, None),
            (1, Some(MapView::Full)),
            (2, Some(MapView::PopUp)),
            (3, Some(MapView::Half)),
        ] {
            car.apply_signal(CLUSTER_DISPLAY_MODE_ID, &[mode], ValueSource::Push, t0);
            assert_eq!(MapView::of(&car), view);
        }
    }
}
