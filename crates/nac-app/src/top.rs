//! The top screen of a windowed app: asking the launcher for it, showing video on it, and giving it
//! back.
//!
//! The launcher decides who has the screen, and the app opens it itself, as dashboards do. Only
//! [`Top::tick`] asks for it or reports it as given back; the launcher's answers arrive in between
//! and take effect at once. Nothing here waits: a screen that is given back closes on its own worker
//! thread, and the launcher hears of it once that has finished.

use std::time::{Duration, Instant};

use nac_draw::Nv12Frame;
use nac_draw::top_screen::{TopScreen, TopView};

use crate::car::Car;
use crate::dashboard::{SCREEN_STUCK_LIMIT, cluster_view};
use crate::handover::TopNotice;
use crate::window::WindowApp;

/// How long the app waits for the launcher's answer: an older launcher doesn't know the request, and
/// a dashboard that hangs has to be killed first.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the screen may take to open after that. The unit needs about 5 seconds.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// How often the process may open the screen before it should make way for a fresh one. Each opening
/// costs about 14 MB that the unit's libraries never give back, and an app gets 200 MB.
const MAX_OPENINGS: u32 = 5;

/// What [`Top`] needs of [`TopScreen`], so that it is tested on the PC.
pub(crate) trait TopDisplay {
    fn set_view(&self, view: TopView);
    fn draw_video(&mut self, frame: Nv12Frame) -> bool;
    fn is_ready(&self) -> bool;
    fn openings(&self) -> u32;
    fn view_changes(&self) -> u32;
    fn begin_stop(&mut self);
    fn is_stopped(&self) -> bool;
    fn is_stuck(&self, limit: Duration) -> bool;
    fn health(&self) -> Option<String>;
    fn set_drop_deadline(&mut self, deadline: Instant);
}

impl TopDisplay for TopScreen {
    fn set_view(&self, view: TopView) {
        TopScreen::set_view(self, view);
    }

    fn draw_video(&mut self, frame: Nv12Frame) -> bool {
        TopScreen::draw_video(self, frame)
    }

    fn is_ready(&self) -> bool {
        TopScreen::is_ready(self)
    }

    fn openings(&self) -> u32 {
        TopScreen::openings(self)
    }

    fn view_changes(&self) -> u32 {
        TopScreen::view_changes(self)
    }

    fn begin_stop(&mut self) {
        TopScreen::begin_stop(self);
    }

    fn is_stopped(&self) -> bool {
        TopScreen::is_stopped(self)
    }

    fn is_stuck(&self, limit: Duration) -> bool {
        TopScreen::is_stuck(self, limit)
    }

    fn health(&self) -> Option<String> {
        TopScreen::health(self)
    }

    fn set_drop_deadline(&mut self, deadline: Instant) {
        TopScreen::set_drop_deadline(self, deadline);
    }
}

type OpenDisplay = Box<dyn Fn() -> Box<dyn TopDisplay>>;

#[derive(Default)]
enum State {
    #[default]
    Off,
    /// The launcher hasn't answered yet.
    Asked { since: Instant },
    /// The launcher said yes, and the screen opens (since the first step after that). The app
    /// doesn't know yet, so that its picture stays where it is meanwhile.
    Opening { display: Box<dyn TopDisplay>, since: Option<Instant> },
    /// The app has the screen, whether it shows something there or not.
    Held(Box<dyn TopDisplay>),
    /// On its way back to the launcher; without a display if the app never got as far as opening it.
    Closing(Option<Box<dyn TopDisplay>>),
}

/// The top screen of one app. The default has none and never asks.
#[derive(Default)]
pub(crate) struct Top {
    open: Option<OpenDisplay>,
    state: State,
    /// The app's present wish was already refused or ended by the launcher. Asking again by itself
    /// would take the screen from the dashboard that the driver has just chosen.
    refused: bool,
    /// How often the screens given back so far were opened.
    openings: u32,
}

impl Top {
    #[cfg_attr(
        not(any(test, all(target_arch = "arm", target_os = "linux", target_env = "gnu"))),
        allow(dead_code)
    )]
    pub(crate) fn new(open: impl Fn() -> Box<dyn TopDisplay> + 'static) -> Self {
        Self { open: Some(Box::new(open)), ..Self::default() }
    }

    /// `TOP YOURS`: opens the screen. Ignored unless the app waits for it: it can cross the app's
    /// `TOP OFF`, which then ends the launcher's loan as well.
    pub(crate) fn on_yours(&mut self, app: &impl WindowApp) {
        if let (State::Asked { .. }, Some(open)) = (&self.state, &self.open)
            && app.wants_top_screen()
        {
            self.state = State::Opening { display: open(), since: None };
        }
    }

    /// `TOP LOST`, no answer, or a screen that doesn't open: takes the picture away at once and tells the app.
    pub(crate) fn on_lost(&mut self, app: &mut impl WindowApp) {
        if matches!(self.state, State::Asked { .. } | State::Opening { .. } | State::Held(_)) {
            self.let_go();
            app.top_screen(TopNotice::Lost);
            self.refused = app.wants_top_screen();
        }
    }

    /// Takes the next step. Returns `Some(true)` to send `TOP ON` and `Some(false)` to send
    /// `TOP OFF`.
    pub(crate) fn tick(
        &mut self,
        now: Instant,
        car: &Car,
        app: &mut impl WindowApp,
    ) -> Option<bool> {
        let wanted = app.wants_top_screen();
        self.refused &= wanted;
        if !wanted {
            self.let_go();
        } else if self.is_overdue(now) {
            self.on_lost(app);
        }
        self.finish_opening(now, car, app);

        match &mut self.state {
            State::Off if wanted && !self.refused && self.open.is_some() => {
                self.state = State::Asked { since: now };
                Some(true)
            }
            State::Off | State::Asked { .. } | State::Opening { .. } => None,
            State::Held(display) => {
                let frame = app.top_frame();
                display.set_view(frame.as_ref().map_or(TopView::Hidden, |_| cluster_view(car)));
                if let Some(frame) = frame {
                    display.draw_video(frame);
                }
                None
            }
            State::Closing(display) => {
                if let Some(display) = display {
                    if !display.is_stopped() {
                        return None;
                    }
                    self.openings = self.openings.saturating_add(display.openings());
                }
                self.state = State::Off;
                Some(false)
            }
        }
    }

    fn is_overdue(&self, now: Instant) -> bool {
        let (since, limit) = match self.state {
            State::Asked { since } => (since, ANSWER_TIMEOUT),
            State::Opening { since: Some(since), .. } => (since, OPEN_TIMEOUT),
            _ => return false,
        };
        now.saturating_duration_since(since) >= limit
    }

    /// Tells the app that it has the screen once a picture can be shown there, or the cluster hides
    /// it anyway. The app's first picture follows in the same step.
    fn finish_opening(&mut self, now: Instant, car: &Car, app: &mut impl WindowApp) {
        if let State::Opening { display, since } = &mut self.state {
            since.get_or_insert(now);
            display.set_view(cluster_view(car));
            if !display.is_ready() {
                return;
            }
        }
        self.state = match std::mem::take(&mut self.state) {
            State::Opening { display, .. } => {
                app.top_screen(TopNotice::Yours);
                State::Held(display)
            }
            other => other,
        };
    }

    /// The process has opened the screen so often that a fresh one should take over. Only while
    /// the screen is given back, so that no picture ends for it.
    pub(crate) fn is_worn_out(&self) -> bool {
        matches!(self.state, State::Off) && self.openings >= MAX_OPENINGS
    }

    /// The program ends: takes the picture away without waiting. Dropping `Top` then waits for the
    /// screen until `deadline` at most.
    pub(crate) fn begin_stop(&mut self, deadline: Instant) {
        self.let_go();
        if let State::Closing(Some(display)) = &mut self.state {
            display.set_drop_deadline(deadline);
        }
    }

    /// The screen's worker thread ended although nobody asked it to.
    pub(crate) fn gave_up(&self) -> bool {
        self.active().is_some_and(TopDisplay::is_stopped)
    }

    /// The window manager or the graphics library doesn't answer, also while closing.
    pub(crate) fn is_stuck(&self) -> bool {
        self.active().or(self.closing()).is_some_and(|display| display.is_stuck(SCREEN_STUCK_LIMIT))
    }

    /// [`TopScreen::view_changes`] from the opening until the screen has been given back, for
    /// [`Navigation::step`](crate::navigation::Navigation::step).
    pub(crate) fn view_changes(&self) -> Option<u32> {
        self.active().or(self.closing()).map(TopDisplay::view_changes)
    }

    pub(crate) fn health(&self) -> Option<String> {
        self.active().and_then(TopDisplay::health)
    }

    /// The display while it opens or is held.
    fn active(&self) -> Option<&dyn TopDisplay> {
        match &self.state {
            State::Opening { display, .. } | State::Held(display) => Some(display.as_ref()),
            _ => None,
        }
    }

    fn closing(&self) -> Option<&dyn TopDisplay> {
        match &self.state {
            State::Closing(display) => display.as_deref(),
            _ => None,
        }
    }

    fn let_go(&mut self) {
        self.state = match std::mem::take(&mut self.state) {
            State::Asked { .. } => State::Closing(None),
            State::Opening { mut display, .. } | State::Held(mut display) => {
                display.begin_stop();
                State::Closing(Some(display))
            }
            other => other,
        };
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;

    use super::*;
    use crate::car::ValueSource;
    use crate::signal::{CLUSTER_DISPLAY_MODE_ID, IGNITION_ID};

    /// What the fake display was told, and how it behaves.
    #[derive(Default)]
    struct Screen {
        opened: usize,
        /// Opening takes the unit a while.
        slow: bool,
        dropped: usize,
        view: Option<TopView>,
        /// Id of the picture on the screen.
        shows: Option<u64>,
        stop_begun: bool,
        /// Its worker thread has ended.
        stopped: bool,
        stuck: bool,
        drop_deadline: Option<Instant>,
        view_changes: u32,
    }

    struct FakeDisplay(Rc<RefCell<Screen>>);

    impl TopDisplay for FakeDisplay {
        fn set_view(&self, view: TopView) {
            let mut screen = self.0.borrow_mut();
            if screen.view != Some(view) {
                screen.view = Some(view);
                screen.view_changes += 1;
                screen.shows = None;
            }
        }

        fn draw_video(&mut self, frame: Nv12Frame) -> bool {
            let mut screen = self.0.borrow_mut();
            let visible = screen.view.is_some_and(|v| v != TopView::Hidden);
            if visible {
                screen.shows = Some(frame.id);
            }
            visible
        }

        fn is_ready(&self) -> bool {
            !self.0.borrow().slow
        }

        fn openings(&self) -> u32 {
            1
        }

        fn view_changes(&self) -> u32 {
            self.0.borrow().view_changes
        }

        fn begin_stop(&mut self) {
            let mut screen = self.0.borrow_mut();
            screen.stop_begun = true;
            screen.shows = None;
        }

        fn is_stopped(&self) -> bool {
            self.0.borrow().stopped
        }

        fn is_stuck(&self, _limit: Duration) -> bool {
            self.0.borrow().stuck
        }

        fn health(&self) -> Option<String> {
            self.0.borrow().stuck.then(|| "stuck".to_owned())
        }

        fn set_drop_deadline(&mut self, deadline: Instant) {
            self.0.borrow_mut().drop_deadline = Some(deadline);
        }
    }

    impl Drop for FakeDisplay {
        fn drop(&mut self) {
            self.0.borrow_mut().dropped += 1;
        }
    }

    /// A film player: `wants` the screen, and shows its picture there while `on_top`.
    struct Film {
        wants: bool,
        on_top: bool,
        /// Goes on wanting the screen after it was lost, which a polite app doesn't.
        stubborn: bool,
        notices: Vec<TopNotice>,
    }

    impl WindowApp for Film {
        fn wants_top_screen(&self) -> bool {
            self.wants
        }

        fn top_frame(&self) -> Option<Nv12Frame> {
            self.on_top.then(|| Nv12Frame {
                id: 7,
                y: Arc::from([16u8; 4]),
                uv: Arc::from([128u8; 2]),
                stride: 2,
                coded_height: 2,
                crop: (0, 0, 2, 2),
                dest: (0, 0, 2, 2),
                color_space: nac_draw::Nv12ColorSpace::Bt601,
            })
        }

        fn top_screen(&mut self, notice: TopNotice) {
            self.notices.push(notice);
            if notice == TopNotice::Lost && !self.stubborn {
                self.wants = false;
            }
        }
    }

    struct Rig {
        t0: Instant,
        top: Top,
        screen: Rc<RefCell<Screen>>,
        film: Film,
        car: Car,
    }

    impl Rig {
        /// The cluster shows its full view, and a film on the touchscreen wants to move up.
        fn new() -> Self {
            let t0 = Instant::now();
            let screen = Rc::new(RefCell::new(Screen::default()));
            let shared = Rc::clone(&screen);
            let top = Top::new(move || {
                let mut screen = shared.borrow_mut();
                *screen = Screen {
                    opened: screen.opened + 1,
                    slow: screen.slow,
                    dropped: screen.dropped,
                    ..Screen::default()
                };
                Box::new(FakeDisplay(Rc::clone(&shared)))
            });
            let mut car = Car::new();
            car.on_connected(t0);
            car.apply_signal(IGNITION_ID, &[1], ValueSource::Push, t0);
            let film = Film { wants: true, on_top: true, stubborn: false, notices: Vec::new() };
            let mut rig = Self { t0, top, screen, film, car };
            rig.cluster(1);
            rig
        }

        /// Like [`Self::new`], with the film on the top screen.
        fn on_top() -> Self {
            let mut rig = Self::new();
            assert_eq!(rig.tick(0), Some(true));
            rig.yours();
            assert_eq!(rig.tick(0), None);
            assert_eq!(rig.screen.borrow().shows, Some(7));
            rig
        }

        fn cluster(&mut self, mode: u8) {
            self.car.apply_signal(CLUSTER_DISPLAY_MODE_ID, &[mode], ValueSource::Push, self.t0);
        }

        fn tick(&mut self, secs: u64) -> Option<bool> {
            self.top.tick(self.t0 + Duration::from_secs(secs), &self.car, &mut self.film)
        }

        fn yours(&mut self) {
            self.top.on_yours(&self.film);
        }

        fn lost(&mut self) {
            self.top.on_lost(&mut self.film);
        }

        /// The display's worker thread has given the screen back.
        fn worker_ends(&self) {
            self.screen.borrow_mut().stopped = true;
        }
    }

    #[test]
    fn opens_only_once_the_launcher_says_yours_and_asks_only_once() {
        let mut rig = Rig::new();
        assert_eq!(rig.tick(0), Some(true));
        assert_eq!(rig.tick(1), None);
        assert_eq!(rig.screen.borrow().opened, 0, "a dashboard may still have the screen");

        rig.yours();
        assert_eq!(rig.tick(1), None);
        assert_eq!(rig.film.notices, [TopNotice::Yours]);
        assert_eq!(rig.screen.borrow().shows, Some(7));

        // Said twice, it changes nothing.
        rig.yours();
        assert_eq!(rig.screen.borrow().opened, 1);
        assert_eq!(rig.film.notices, [TopNotice::Yours]);
    }

    #[test]
    fn the_app_has_the_screen_only_once_it_is_open_and_its_picture_follows_at_once() {
        let mut rig = Rig::new();
        rig.screen.borrow_mut().slow = true;
        // The launcher's answer and the opening each have their own time.
        assert_eq!(rig.tick(0), Some(true));
        assert_eq!(rig.tick(9), None);
        rig.yours();
        for secs in [9, 14, 18] {
            assert_eq!(rig.tick(secs), None);
            assert!(rig.film.notices.is_empty(), "nothing could be shown yet");
            assert_eq!(rig.screen.borrow().view, Some(TopView::Full), "opens for this view");
        }

        rig.screen.borrow_mut().slow = false;
        assert_eq!(rig.tick(18), None);
        assert_eq!(rig.film.notices, [TopNotice::Yours]);
        assert_eq!(rig.screen.borrow().shows, Some(7));
    }

    #[test]
    fn view_changes_are_known_from_the_opening_until_the_screen_is_given_back() {
        let mut rig = Rig::new();
        assert_eq!(rig.tick(0), Some(true));
        assert_eq!(rig.top.view_changes(), None);
        rig.yours();
        assert_eq!(rig.tick(0), None);
        assert_eq!(rig.top.view_changes(), Some(1));
        // The app shows nothing there for a while: the navigation draws again.
        rig.film.on_top = false;
        assert_eq!(rig.tick(0), None);
        assert_eq!(rig.top.view_changes(), Some(2));

        rig.film.wants = false;
        assert_eq!(rig.tick(0), None);
        assert_eq!(rig.top.view_changes(), Some(2), "still closing");
        rig.worker_ends();
        assert_eq!(rig.tick(0), Some(false));
        assert_eq!(rig.top.view_changes(), None);
    }

    #[test]
    fn a_screen_that_does_not_open_within_ten_seconds_is_lost() {
        let mut rig = Rig::new();
        rig.screen.borrow_mut().slow = true;
        assert_eq!(rig.tick(0), Some(true));
        rig.yours();
        assert_eq!(rig.tick(5), None);
        assert_eq!(rig.tick(14), None);
        assert!(!rig.screen.borrow().stop_begun);

        assert_eq!(rig.tick(15), None);
        assert!(rig.screen.borrow().stop_begun);
        assert_eq!(rig.film.notices, [TopNotice::Lost]);
        rig.worker_ends();
        assert_eq!(rig.tick(16), Some(false));
    }

    #[test]
    fn a_screen_that_still_opens_is_watched_and_can_be_lost() {
        let mut rig = Rig::new();
        rig.screen.borrow_mut().slow = true;
        assert_eq!(rig.tick(0), Some(true));
        rig.yours();
        assert!(!rig.top.is_stuck() && !rig.top.gave_up());
        rig.screen.borrow_mut().stuck = true;
        rig.worker_ends();
        assert!(rig.top.is_stuck() && rig.top.gave_up());

        rig.lost();
        assert!(rig.screen.borrow().stop_begun);
        assert_eq!(rig.film.notices, [TopNotice::Lost]);
    }

    #[test]
    fn is_worn_out_after_five_openings_but_never_while_it_has_the_screen() {
        let mut rig = Rig::new();
        for opening in 1..=MAX_OPENINGS {
            assert!(!rig.top.is_worn_out());
            rig.film.wants = true;
            assert_eq!(rig.tick(0), Some(true));
            rig.yours();
            assert_eq!(rig.tick(0), None);
            rig.lost();
            assert_eq!(rig.tick(0), None);
            assert!(!rig.top.is_worn_out(), "opening {opening} is still closing");
            rig.worker_ends();
            assert_eq!(rig.tick(0), Some(false));
        }
        assert!(rig.top.is_worn_out());

        // The driver was faster: this film goes on, and the end waits until the screen is free.
        rig.film.wants = true;
        assert_eq!(rig.tick(0), Some(true));
        rig.yours();
        assert_eq!(rig.tick(0), None);
        assert!(!rig.top.is_worn_out());
        rig.lost();
        assert!(!rig.top.is_worn_out(), "still closing");
    }

    #[test]
    fn moving_back_and_forth_hides_the_picture_and_never_opens_the_screen_again() {
        let mut rig = Rig::on_top();
        for _ in 0..20 {
            rig.film.on_top = false;
            assert_eq!(rig.tick(1), None);
            assert_eq!(rig.screen.borrow().view, Some(TopView::Hidden));
            rig.film.on_top = true;
            assert_eq!(rig.tick(1), None);
            assert_eq!(rig.screen.borrow().shows, Some(7));
        }
        let screen = rig.screen.borrow();
        assert_eq!((screen.opened, screen.dropped), (1, 0));
    }

    #[test]
    fn follows_the_clusters_view_and_brings_a_paused_picture_back() {
        let mut rig = Rig::on_top();
        for (mode, view) in [
            (3, TopView::Half),
            (2, TopView::Hidden), // the navigation's pop-up
            (1, TopView::Full),
            (0, TopView::Hidden),
            (3, TopView::Half),
        ] {
            rig.cluster(mode);
            assert_eq!(rig.tick(1), None);
            let screen = rig.screen.borrow();
            assert_eq!(screen.view, Some(view));
            assert_eq!(screen.shows, (view != TopView::Hidden).then_some(7), "mode {mode}");
        }
    }

    #[test]
    fn lost_takes_the_picture_away_at_once_and_says_off_only_when_it_is_given_back() {
        let mut rig = Rig::on_top();
        rig.lost();
        // Before any further step.
        assert!(rig.screen.borrow().stop_begun);
        assert_eq!(rig.film.notices, [TopNotice::Yours, TopNotice::Lost]);

        assert_eq!(rig.tick(1), None);
        rig.lost();
        assert_eq!(rig.tick(2), None);
        assert_eq!(rig.screen.borrow().dropped, 0, "dropping it now would block the main loop");

        rig.worker_ends();
        assert_eq!(rig.tick(3), Some(false));
        assert_eq!(rig.screen.borrow().dropped, 1);
        assert_eq!(rig.tick(4), None);
        assert_eq!(rig.film.notices.len(), 2);
    }

    #[test]
    fn a_wish_that_outlives_the_loss_does_not_take_the_screen_back() {
        let mut rig = Rig::on_top();
        rig.film.stubborn = true;
        rig.lost();
        rig.worker_ends();
        assert_eq!(rig.tick(1), Some(false));
        assert_eq!(rig.tick(2), None);

        // The driver asks for it again.
        rig.film.wants = false;
        assert_eq!(rig.tick(3), None);
        rig.film.wants = true;
        assert_eq!(rig.tick(4), Some(true));
    }

    #[test]
    fn an_app_that_drops_its_wish_when_lost_can_ask_again_right_away() {
        let mut rig = Rig::new();
        assert_eq!(rig.tick(0), Some(true));
        rig.lost();
        rig.film.wants = true;
        assert_eq!(rig.tick(1), Some(false));
        assert_eq!(rig.tick(1), Some(true));
    }

    #[test]
    fn gives_up_after_ten_seconds_without_an_answer_and_ignores_a_late_one() {
        let mut rig = Rig::new();
        assert_eq!(rig.tick(0), Some(true));
        assert_eq!(rig.tick(9), None);
        assert_eq!(rig.tick(10), Some(false));
        assert_eq!(rig.film.notices, [TopNotice::Lost]);

        rig.yours();
        assert_eq!(rig.tick(11), None);
        assert_eq!(rig.screen.borrow().opened, 0);
    }

    #[test]
    fn a_wish_taken_back_before_the_answer_opens_nothing() {
        let mut rig = Rig::new();
        assert_eq!(rig.tick(0), Some(true));
        rig.film.wants = false;
        rig.yours();
        assert_eq!(rig.screen.borrow().opened, 0);
        assert_eq!(rig.tick(1), Some(false));
        assert!(rig.film.notices.is_empty(), "the app gave up by itself");
    }

    #[test]
    fn a_new_wish_while_closing_waits_for_the_old_screen() {
        let mut rig = Rig::on_top();
        rig.film.wants = false;
        assert_eq!(rig.tick(1), None);
        assert!(rig.screen.borrow().stop_begun);

        rig.film.wants = true;
        assert_eq!(rig.tick(2), None);
        rig.worker_ends();
        assert_eq!(rig.tick(3), Some(false));
        assert_eq!(rig.tick(4), Some(true));
        rig.yours();
        let screen = rig.screen.borrow();
        assert_eq!((screen.opened, screen.dropped), (2, 1));
    }

    #[test]
    fn a_hung_screen_is_reported_as_stuck_also_while_it_closes() {
        let mut rig = Rig::on_top();
        assert!(!rig.top.is_stuck());
        rig.screen.borrow_mut().stuck = true;
        assert!(rig.top.is_stuck());
        assert_eq!(rig.top.health().as_deref(), Some("stuck"));
        rig.lost();
        assert!(rig.top.is_stuck());
        rig.worker_ends();
        assert_eq!(rig.tick(1), Some(false));
        assert!(!rig.top.is_stuck());
    }

    #[test]
    fn a_worker_that_ends_by_itself_has_given_up() {
        let mut rig = Rig::on_top();
        assert!(!rig.top.gave_up());
        rig.worker_ends();
        assert!(rig.top.gave_up());
        // One that was asked to end hasn't.
        rig.lost();
        assert!(!rig.top.gave_up());
    }

    #[test]
    fn the_programs_end_hides_the_picture_and_limits_the_wait() {
        let mut rig = Rig::on_top();
        let deadline = rig.t0 + Duration::from_secs(2);
        rig.top.begin_stop(deadline);
        let screen = rig.screen.borrow();
        assert!(screen.stop_begun);
        assert_eq!(screen.drop_deadline, Some(deadline));
    }

    #[test]
    fn without_a_display_it_never_asks() {
        let mut rig = Rig::new();
        rig.top = Top::default();
        assert_eq!(rig.tick(0), None);
        assert!(rig.film.notices.is_empty());
    }
}
