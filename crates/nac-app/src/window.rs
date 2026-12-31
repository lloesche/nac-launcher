//! Windowed touchscreen app trait (`kind = "window"`) and 30 fps runner.
//!
//! The library owns the Wayland surface and the handover socket with `nac-launcher`, ensuring the
//! surface is always destroyed before replying `RELEASED` and reclaimed automatically if the app
//! crashes or hangs.

use std::process::ExitCode;
use std::time::Duration;

use nac_draw::{Canvas, Nv12Frame, SubmitTiming};

use crate::Health;
use crate::car::Car;
pub use crate::handover::SoundNotice;
pub use crate::wayland::Touch;

/// Current touchscreen window state handed to [`WindowApp::update`] on every step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Window {
    /// This app holds the touchscreen window and it is visible.
    Open,
    /// This app holds the touchscreen window, but another unit page covers it.
    Covered,
    /// The launcher holds the touchscreen; the app keeps running in the background.
    Closed,
}

/// Action returned by [`WindowApp::update`] and [`WindowApp::back`] to keep or close the
/// touchscreen window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WindowAction {
    /// Keep the current window state.
    #[default]
    Keep,
    /// Destroy the touchscreen surface and hand the touchscreen back to the launcher.
    /// The app keeps running.
    Close,
}

/// A long-running app with a window on the touchscreen (`kind = "window"` in `app.toml`).
pub trait WindowApp {
    /// Draws the page (`800×425`). Called while the window is [`Window::Open`] (and once for the
    /// initial frame if covered at open), and shown only if the picture changed.
    fn draw(&self, _canvas: &mut Canvas) {}

    /// Optional NV12 video frame drawn on the GPU behind [`WindowApp::draw`] when running under
    /// [`gles_window`]. Ignored by the CPU renderer ([`window`]).
    fn video_frame(&self) -> Option<Nv12Frame> {
        None
    }

    /// Called after a frame is handed over to the GPU worker with CPU-side upload and submission
    /// durations in microseconds.
    fn on_submit_timing(&mut self, _timing: SubmitTiming) {}

    /// A finger touch on the touchscreen, in canvas pixels.
    fn touch(&mut self, _touch: Touch) {}

    /// Advances the app by one step: 30 times a second, also while the window is
    /// [`Window::Covered`] or [`Window::Closed`]. An app that has nothing to do while closed
    /// should simply return [`WindowAction::Keep`].
    ///
    /// Return [`WindowAction::Close`] to give the touchscreen back to the launcher while keeping
    /// the app running.
    fn update(&mut self, _car: &Car, _window: Window, _elapsed: Duration) -> WindowAction {
        WindowAction::Keep
    }

    /// Called when the launcher reports a change in main sound ownership (`SRC_INTERNET_STEREO`).
    fn sound(&mut self, _notice: SoundNotice) {}

    /// Optional edge-triggered sound ownership request drained after each step:
    /// `Some(true)` sends `SOUND ON`, `Some(false)` sends `SOUND OFF`.
    fn take_sound_request(&mut self) -> Option<bool> {
        None
    }

    /// Called once on graceful shutdown (`SIGTERM` or `/run/prohibit_service_start`), right after
    /// the touchscreen surface is closed and `SOUND OFF` is queued, within systemd's 3 s stop
    /// budget.
    fn on_stop(&mut self) {}

    /// The ignition was switched on: a new trip begins.
    fn ignition_on(&mut self) {}

    /// How the app is, for the launcher's page (shown as the row's status while running, or
    /// `"Running"` when `Health::Ok`). The library adds lost connections by itself.
    fn health(&self) -> Health {
        Health::Ok
    }
}

/// Runs a [`WindowApp`] on the head unit at 30 steps a second using the CPU (`wl_shm`) renderer
/// until `SIGTERM` or `/run/prohibit_service_start`.
pub fn window(app: impl WindowApp) -> ExitCode {
    #[cfg(unix)]
    {
        unit_live::run_window(app)
    }
    #[cfg(not(unix))]
    {
        let _ = app;
        ExitCode::FAILURE
    }
}

/// Runs a [`WindowApp`] on the head unit at 30 steps a second using the hardware OpenGL ES 2.0
/// (`nac_draw::top_screen::TouchScreen` worker thread) renderer with GPU NV12 video support.
///
/// Available on `armv7-unknown-linux-gnueabi` builds; returns [`ExitCode::FAILURE`] on other
/// targets.
pub fn gles_window(app: impl WindowApp) -> ExitCode {
    #[cfg(all(target_arch = "arm", target_os = "linux", target_env = "gnu"))]
    {
        unit_live::run_gles_window(app)
    }
    #[cfg(not(all(target_arch = "arm", target_os = "linux", target_env = "gnu")))]
    {
        let _ = app;
        ExitCode::FAILURE
    }
}

#[cfg(any(test, unix))]
mod runner {
    use std::time::{Duration, Instant};

    use nac_draw::{Nv12Frame, Picture, SubmitTiming};

    use super::{Window, WindowAction, WindowApp};
    use crate::car::Car;
    use crate::dashboard::{IgnitionEdge, health_status};
    use crate::handover::{ServerMsg, WINDOW_HEIGHT, WINDOW_WIDTH};
    use crate::systemd::Systemd;
    use crate::wayland::{SingleTouch, TouchEvent};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum PresentOutcome {
        Presented(Option<SubmitTiming>),
        #[cfg_attr(not(unix), allow(dead_code))]
        Skipped,
        #[cfg_attr(
            not(any(test, all(target_arch = "arm", target_os = "linux", target_env = "gnu"))),
            allow(dead_code)
        )]
        FatalError,
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(super) struct TickOutcome {
        pub(super) send_released: bool,
        pub(super) exit_fatal: bool,
    }

    /// Narrow surface abstraction so [`WindowStep`] is tested deterministically on the PC.
    pub(super) trait WindowSurface {
        fn open(&mut self);
        fn close(&mut self);
        /// Returns `true` once the surface is actually hidden/destroyed (for asynchronous GPU
        /// workers, `RELEASED` is held back until this returns `true`).
        fn is_closed(&self) -> bool {
            true
        }
        /// Clears any pending or cached video frame without presenting a new frame (used when the
        /// app withdraws video while [`Window::Covered`]).
        fn clear_video(&mut self) {}
        fn can_draw(&self) -> bool;
        fn needs_first_frame(&self) -> bool;
        fn take_fatal_error(&mut self) -> bool {
            false
        }
        fn is_stuck(&self) -> bool {
            false
        }
        fn screen_health(&self) -> Option<String> {
            None
        }
        fn present(
            &mut self,
            video: Option<&Nv12Frame>,
            picture: &Picture,
            now: Instant,
        ) -> PresentOutcome;
    }

    /// Pure step coordinator for a [`WindowApp`].
    pub(super) struct WindowStep<A, S> {
        pub(super) app: A,
        pub(super) surface: S,
        held: bool,
        covered: bool,
        pending_released: bool,
        touch: SingleTouch,
        picture: Picture,
        last_picture: Picture,
        have_drawn: bool,
        last_video_id: Option<u64>,
        ignition: IgnitionEdge,
    }

    impl<A: WindowApp, S: WindowSurface> WindowStep<A, S> {
        pub(super) fn new(app: A, surface: S) -> Self {
            Self {
                app,
                surface,
                held: false,
                covered: false,
                pending_released: false,
                touch: SingleTouch::default(),
                picture: Picture::new(),
                last_picture: Picture::new(),
                have_drawn: false,
                last_video_id: None,
                ignition: IgnitionEdge::default(),
            }
        }

        pub(super) fn state(&self) -> Window {
            if !self.held {
                Window::Closed
            } else if self.covered {
                Window::Covered
            } else {
                Window::Open
            }
        }

        /// Processes incoming handover messages immediately.
        ///
        /// Returns `true` if `RELEASED` can be sent back to `nac-launcher` right now (always AFTER
        /// the Wayland surface is confirmed hidden/destroyed). If an async worker has not yet
        /// confirmed hiding, `RELEASED` is deferred to [`WindowStep::tick`].
        pub(super) fn handle_handover(&mut self, msgs: &[ServerMsg]) -> bool {
            for &msg in msgs {
                match msg {
                    ServerMsg::Show => {
                        if !self.held {
                            self.held = true;
                            self.covered = false;
                            self.have_drawn = false;
                            self.surface.open();
                        }
                        self.pending_released = false;
                    }
                    ServerMsg::Release => {
                        if self.held {
                            self.close_surface();
                            self.pending_released = true;
                        }
                    }
                    ServerMsg::Covered(c) => {
                        if self.covered != c {
                            self.covered = c;
                            if c && let Some(cancel) = self.touch.cancel() {
                                self.app.touch(cancel);
                            }
                        }
                    }
                    ServerMsg::SoundPlaying => self.app.sound(super::SoundNotice::Playing),
                    ServerMsg::SoundPaused => self.app.sound(super::SoundNotice::Paused),
                    ServerMsg::SoundLost => self.app.sound(super::SoundNotice::Lost),
                }
            }
            self.take_ready_released()
        }

        fn take_ready_released(&mut self) -> bool {
            if self.pending_released && !self.held && self.surface.is_closed() {
                self.pending_released = false;
                true
            } else {
                false
            }
        }

        /// Delivers raw Wayland touch events immediately while [`Window::Open`].
        pub(super) fn handle_touches(&mut self, touches: &[TouchEvent]) {
            if self.state() != Window::Open {
                return;
            }
            for &tev in touches {
                if let Some(t) = self.touch.feed(tev) {
                    self.app.touch(t);
                }
            }
        }

        #[cfg(unix)]
        pub(super) fn take_sound_request(&mut self) -> Option<bool> {
            self.app.take_sound_request()
        }

        #[cfg(unix)]
        pub(super) fn on_stop(&mut self) {
            self.app.on_stop();
        }

        /// Runs one 30 Hz step (`update`, `draw`, health, watchdog).
        pub(super) fn tick(
            &mut self,
            now: Instant,
            elapsed: Duration,
            car: &mut Car,
            systemd: &mut Systemd,
        ) -> TickOutcome {
            let (entered_on, _) = self.ignition.update(car);
            if entered_on {
                self.app.ignition_on();
            }

            car.set_step_time(now);
            let action = self.app.update(car, self.state(), elapsed);
            car.clear_arrivals();

            let mut exit_fatal = false;
            if self.surface.take_fatal_error() {
                exit_fatal = true;
                if self.held {
                    self.close_surface();
                    self.pending_released = true;
                }
            } else if action == WindowAction::Close && self.held {
                self.close_surface();
                self.pending_released = true;
            }
            // Apps with an open window poll SensorFramework every 1 s; covered or closed windows
            // fall back to the 10 s interval.
            car.set_fast_poll(self.state() == Window::Open);

            // If the app withdraws video while covered (e.g. parking brake released), clear any
            // pending or cached video frame AND commit one empty frame immediately so uncovering
            // cannot flash an old film picture. Keep `last_video_id` until `Presented` succeeds so
            // a skipped frame retries on the next tick.
            let need_covered_blank = self.state() == Window::Covered
                && self.last_video_id.is_some()
                && self.app.video_frame().is_none();
            if need_covered_blank {
                self.surface.clear_video();
            }

            // Draw while Open, commit the first frame if Covered at SHOW, or commit a blank frame
            // immediately if video was withdrawn while Covered.
            let should_draw = self.state() == Window::Open
                || (self.held && !self.have_drawn)
                || need_covered_blank;
            if should_draw && self.surface.can_draw() {
                let app = &self.app;
                self.picture.record(WINDOW_WIDTH as u32, WINDOW_HEIGHT as u32, |canvas| {
                    app.draw(canvas);
                });
                let video = self.app.video_frame();
                let video_id = video.as_ref().map(|v| v.id);
                if need_covered_blank
                    || !self.have_drawn
                    || self.surface.needs_first_frame()
                    || self.picture != self.last_picture
                    || video_id != self.last_video_id
                {
                    match self.surface.present(video.as_ref(), &self.picture, now) {
                        PresentOutcome::Presented(timing) => {
                            std::mem::swap(&mut self.last_picture, &mut self.picture);
                            self.have_drawn = true;
                            self.last_video_id = video_id;
                            if let Some(t) = timing {
                                self.app.on_submit_timing(t);
                            }
                        }
                        PresentOutcome::Skipped => {}
                        PresentOutcome::FatalError => {
                            self.close_surface();
                            self.pending_released = true;
                            exit_fatal = true;
                        }
                    }
                }
            }

            let status = health_status(car, self.surface.screen_health(), self.app.health());
            systemd.status(&status);
            if !self.surface.is_stuck() {
                systemd.watchdog(now);
            }

            TickOutcome { send_released: self.take_ready_released(), exit_fatal }
        }

        pub(super) fn close_surface(&mut self) {
            self.surface.close();
            self.held = false;
            self.covered = false;
            self.have_drawn = false;
            self.last_video_id = None;
            if let Some(cancel) = self.touch.cancel() {
                self.app.touch(cancel);
            }
        }
    }
}

#[cfg(unix)]
mod unit_live {
    use std::os::unix::io::RawFd;
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::process::ExitCode;
    use std::time::{Duration, Instant};

    use nac_dbus::{Connection, Mode};
    use nac_draw::{CpuRenderer, Nv12Frame, Picture};

    use super::WindowApp;
    use super::runner::{PresentOutcome, WindowStep, WindowSurface};
    use crate::car::Car;
    use crate::dashboard::{Beat, STEP_INTERVAL};
    use crate::handover::unix::HandoverClient;
    use crate::handover::{WINDOW_HEIGHT, WINDOW_SOCK_PATH, WINDOW_SURFACE_NAME, WINDOW_WIDTH};
    use crate::process;
    use crate::runtime::poll;
    use crate::sensor::SensorSession;
    use crate::shutdown::Shutdown;
    use crate::signal::IGNITION_ID;
    use crate::sys::current_uid;
    use crate::systemd::Systemd;
    use crate::wayland::TouchEvent;
    use crate::wayland::unix::Window as WaylandWindow;

    trait LiveWindowSurface: WindowSurface {
        fn step(&mut self, now: Instant) -> Vec<TouchEvent>;
        fn poll_fd(&self) -> Option<RawFd>;
    }

    struct LiveSurface {
        wl: WaylandWindow,
        renderer: CpuRenderer,
    }

    impl LiveSurface {
        fn new() -> Self {
            let mut wl = WaylandWindow::new(WINDOW_SURFACE_NAME, WINDOW_WIDTH, WINDOW_HEIGHT);
            wl.set_active(false);
            Self { wl, renderer: CpuRenderer::new() }
        }
    }

    impl WindowSurface for LiveSurface {
        fn open(&mut self) {
            self.wl.set_active(true);
        }

        fn close(&mut self) {
            self.wl.set_active(false);
        }

        fn can_draw(&self) -> bool {
            self.wl.can_draw()
        }

        fn needs_first_frame(&self) -> bool {
            self.wl.needs_first_frame()
        }

        fn present(
            &mut self,
            _video: Option<&Nv12Frame>,
            picture: &Picture,
            now: Instant,
        ) -> PresentOutcome {
            if self.wl.present_picture(&mut self.renderer, picture, now) {
                PresentOutcome::Presented(None)
            } else {
                PresentOutcome::Skipped
            }
        }
    }

    impl LiveWindowSurface for LiveSurface {
        fn step(&mut self, now: Instant) -> Vec<TouchEvent> {
            self.wl.step(now)
        }

        fn poll_fd(&self) -> Option<RawFd> {
            self.wl.fd()
        }
    }

    #[cfg(all(target_arch = "arm", target_os = "linux", target_env = "gnu"))]
    struct GlesLiveSurface {
        screen: nac_draw::top_screen::TouchScreen,
    }

    #[cfg(all(target_arch = "arm", target_os = "linux", target_env = "gnu"))]
    impl GlesLiveSurface {
        fn new() -> Self {
            Self {
                screen: nac_draw::top_screen::TouchScreen::start(
                    WINDOW_SURFACE_NAME,
                    WINDOW_WIDTH,
                    WINDOW_HEIGHT,
                ),
            }
        }
    }

    #[cfg(all(target_arch = "arm", target_os = "linux", target_env = "gnu"))]
    impl WindowSurface for GlesLiveSurface {
        fn open(&mut self) {
            self.screen.set_open(true);
        }

        fn close(&mut self) {
            self.screen.set_open(false);
        }

        fn is_closed(&self) -> bool {
            self.screen.is_hidden()
        }

        fn clear_video(&mut self) {
            self.screen.clear_video();
        }

        fn can_draw(&self) -> bool {
            self.screen.can_draw()
        }

        fn needs_first_frame(&self) -> bool {
            false
        }

        fn take_fatal_error(&mut self) -> bool {
            self.screen.is_stopped()
        }

        fn is_stuck(&self) -> bool {
            self.screen.is_stuck(Duration::from_secs(10))
        }

        fn screen_health(&self) -> Option<String> {
            self.screen.health()
        }

        fn present(
            &mut self,
            video: Option<&Nv12Frame>,
            picture: &Picture,
            _now: Instant,
        ) -> PresentOutcome {
            if self.screen.is_stopped() {
                return PresentOutcome::FatalError;
            }
            if self.screen.present_picture(video.cloned(), picture) {
                PresentOutcome::Presented(self.screen.take_timing())
            } else {
                PresentOutcome::Skipped
            }
        }
    }

    #[cfg(all(target_arch = "arm", target_os = "linux", target_env = "gnu"))]
    impl LiveWindowSurface for GlesLiveSurface {
        fn step(&mut self, _now: Instant) -> Vec<TouchEvent> {
            use nac_draw::top_screen::ScreenTouch;
            self.screen
                .take_touches()
                .into_iter()
                .map(|t| match t {
                    ScreenTouch::Down { id, x, y } => {
                        TouchEvent::Down { id, x: x.round() as i32, y: y.round() as i32 }
                    }
                    ScreenTouch::Motion { id, x, y } => {
                        TouchEvent::Move { id, x: x.round() as i32, y: y.round() as i32 }
                    }
                    ScreenTouch::Up { id } => TouchEvent::Up { id },
                    ScreenTouch::Cancel => TouchEvent::Cancel,
                })
                .collect()
        }

        fn poll_fd(&self) -> Option<RawFd> {
            None
        }
    }

    pub(super) fn run_window(app: impl WindowApp) -> ExitCode {
        run_window_with_surface(app, LiveSurface::new())
    }

    #[cfg(all(target_arch = "arm", target_os = "linux", target_env = "gnu"))]
    pub(super) fn run_gles_window(app: impl WindowApp) -> ExitCode {
        run_window_with_surface(app, GlesLiveSurface::new())
    }

    fn run_window_with_surface<S: LiveWindowSurface>(app: impl WindowApp, surface: S) -> ExitCode {
        let app_id = process::detect_app_id();
        process::install_panic_hook(app_id.clone());

        let uid = current_uid();
        let now = Instant::now();
        let shutdown = Shutdown::install();
        if shutdown.prohibit_exists() {
            return ExitCode::SUCCESS;
        }

        let id_str = app_id.unwrap_or_else(|| "unknown".to_owned());
        let mut systemd = Systemd::from_env();
        let mut car = Car::new();
        let mut sensor: SensorSession<UnixStream> = SensorSession::new(now, &[IGNITION_ID]);
        let mut handover = HandoverClient::new(WINDOW_SOCK_PATH, id_str);
        let mut step = WindowStep::new(app, surface);
        let mut beat = Beat::new(now, STEP_INTERVAL);

        let mut open = |path: &str, mode: Mode, deadline: Instant| {
            Connection::connect_unix(Path::new(path), mode, uid, deadline)
        };

        systemd.ready();

        let mut exit_code = ExitCode::SUCCESS;
        while !shutdown.is_requested() {
            let now = Instant::now();
            let _ = sensor.step(now, &mut car, &mut open);

            let handover_msgs = handover.step(now);
            if step.handle_handover(&handover_msgs) {
                handover.send_released(now);
            }

            // Drive Wayland once right after handover so `Show` connects immediately.
            let touches = step.surface.step(now);
            step.handle_touches(&touches);

            if let Some(elapsed) = beat.take_due(now) {
                let outcome = step.tick(now, elapsed, &mut car, &mut systemd);
                sensor.subscribe(&car.requested_sensor_ids());
                if let Some(want_sound) = step.take_sound_request() {
                    let t = Instant::now();
                    if want_sound {
                        if !handover.send_sound_on(t) {
                            let _ = step
                                .handle_handover(&[crate::runtime::handover::ServerMsg::SoundLost]);
                        }
                    } else {
                        handover.send_sound_off(t);
                    }
                    let extra = handover.step(t);
                    if step.handle_handover(&extra) {
                        handover.send_released(t);
                    }
                }
                if outcome.send_released {
                    handover.send_released(Instant::now());
                }
                if outcome.exit_fatal {
                    exit_code = ExitCode::FAILURE;
                    break;
                }
            }

            let mut fds = Vec::with_capacity(4);
            if let Some(fd) = handover.poll_fd() {
                fds.push(fd);
            }
            if let Some(fd) = step.surface.poll_fd() {
                fds.push((fd, false));
            }
            if let Some(fd) = sensor.poll_fd() {
                fds.push(fd);
            }
            if let Some(fd) = shutdown.wake_fd() {
                fds.push((fd, false));
            }

            let now = Instant::now();
            let mut wait = beat.next_at().saturating_duration_since(now);
            if let Some(dl) = sensor.next_deadline(&car) {
                wait = wait.min(dl.saturating_duration_since(now));
            }
            poll(&fds, wait.max(Duration::from_millis(1)));
        }

        // Shutdown order: blank/close surface, release sound immediately, then run app teardown
        // (e.g. final timeline + /stop within the 3 s budget) before replying RELEASED.
        step.close_surface();
        let stop_now = Instant::now();
        handover.send_sound_off(stop_now);
        let _ = handover.step(stop_now);
        step.on_stop();
        // Drop the screen/worker before sending RELEASED so the Wayland surface is guaranteed to
        // be destroyed before the launcher claims it.
        drop(step);
        let rel_now = Instant::now();
        handover.send_released(rel_now);
        let _ = handover.step(rel_now);
        systemd.stopping();
        exit_code
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use nac_draw::{Canvas, Color, Nv12Frame, Picture, Shape, SubmitTiming};

    use super::runner::{PresentOutcome, WindowStep, WindowSurface};
    use super::{Touch, Window, WindowAction, WindowApp};
    use crate::car::Car;
    use crate::dashboard::STEP_INTERVAL;
    use crate::handover::ServerMsg;
    use crate::systemd::Systemd;
    use crate::wayland::TouchEvent;

    struct MockSurface {
        is_open: bool,
        closed_confirmed: bool,
        stuck: bool,
        clear_video_calls: usize,
        events: Vec<&'static str>,
        presents: usize,
        last_presented_video: Option<u64>,
        fail_next_present: bool,
        fatal_on_open: bool,
    }

    impl MockSurface {
        fn new() -> Self {
            Self {
                is_open: false,
                closed_confirmed: true,
                stuck: false,
                clear_video_calls: 0,
                events: Vec::new(),
                presents: 0,
                last_presented_video: None,
                fail_next_present: false,
                fatal_on_open: false,
            }
        }
    }

    impl WindowSurface for MockSurface {
        fn open(&mut self) {
            self.is_open = true;
            self.events.push("open");
        }

        fn close(&mut self) {
            self.is_open = false;
            self.events.push("close");
        }

        fn is_closed(&self) -> bool {
            self.closed_confirmed
        }

        fn clear_video(&mut self) {
            self.clear_video_calls += 1;
            self.events.push("clear_video");
        }

        fn can_draw(&self) -> bool {
            self.is_open
        }

        fn needs_first_frame(&self) -> bool {
            self.is_open && self.presents == 0
        }

        fn take_fatal_error(&mut self) -> bool {
            std::mem::take(&mut self.fatal_on_open)
        }

        fn is_stuck(&self) -> bool {
            self.stuck
        }

        fn present(
            &mut self,
            video: Option<&Nv12Frame>,
            _picture: &Picture,
            _now: Instant,
        ) -> PresentOutcome {
            if self.fail_next_present {
                self.fail_next_present = false;
                self.events.push("fatal");
                return PresentOutcome::FatalError;
            }
            self.presents += 1;
            self.last_presented_video = video.map(|v| v.id);
            self.events.push("present");
            PresentOutcome::Presented(Some(SubmitTiming::default()))
        }
    }

    struct TestApp {
        updates: Vec<Window>,
        touches: Vec<Touch>,
        close_on_next: bool,
        frame_color: u32,
        video: Option<Nv12Frame>,
    }

    impl TestApp {
        fn new() -> Self {
            Self {
                updates: Vec::new(),
                touches: Vec::new(),
                close_on_next: false,
                frame_color: 0x112233,
                video: None,
            }
        }
    }

    impl WindowApp for TestApp {
        fn draw(&self, canvas: &mut Canvas) {
            canvas.fill(
                Shape::rectangle((0.0, 0.0), (100.0, 100.0), 0.0),
                Color::rgb(self.frame_color),
            );
        }

        fn video_frame(&self) -> Option<Nv12Frame> {
            self.video.clone()
        }

        fn touch(&mut self, touch: Touch) {
            self.touches.push(touch);
        }

        fn update(&mut self, _car: &Car, window: Window, _elapsed: Duration) -> WindowAction {
            self.updates.push(window);
            if self.close_on_next {
                self.close_on_next = false;
                WindowAction::Close
            } else {
                WindowAction::Keep
            }
        }
    }

    #[test]
    fn window_step_draws_first_frame_when_covered_and_closes_before_release() {
        let t0 = Instant::now();
        let mut car = Car::unknown();
        let mut sd = Systemd::for_test();
        let mut step = WindowStep::new(TestApp::new(), MockSurface::new());

        // Starts closed: update runs, nothing drawn.
        assert!(!step.tick(t0, STEP_INTERVAL, &mut car, &mut sd).send_released);
        assert_eq!(step.app.updates, vec![Window::Closed]);
        assert_eq!(step.surface.presents, 0);

        // SHOW + Covered(true) at open -> still draws the first frame so uncovering isn't black!
        assert!(!step.handle_handover(&[ServerMsg::Show, ServerMsg::Covered(true)]));
        assert_eq!(step.state(), Window::Covered);
        assert!(!step.tick(t0 + STEP_INTERVAL, STEP_INTERVAL, &mut car, &mut sd).send_released);
        assert_eq!(step.surface.presents, 1);

        // Uncovered -> touches work.
        assert!(!step.handle_handover(&[ServerMsg::Covered(false)]));
        step.handle_touches(&[TouchEvent::Down { id: 1, x: 40, y: 50 }]);
        assert_eq!(step.app.touches, vec![Touch::Down { x: 40, y: 50 }]);

        // Self-close via WindowAction::Close destroys surface before sending RELEASED.
        step.app.close_on_next = true;
        assert!(step.tick(t0 + STEP_INTERVAL * 2, STEP_INTERVAL, &mut car, &mut sd).send_released);
        assert!(!step.surface.is_open);
        assert_eq!(step.state(), Window::Closed);
        assert_eq!(step.surface.events.last(), Some(&"close"));
    }

    #[cfg(unix)]
    #[test]
    fn unix_socket_handover_covers_crash_hang_launcher_restart_partial_lines_and_peer_cap() {
        use std::cell::Cell;
        use std::io::Write;
        use std::os::unix::net::UnixStream;

        use crate::handover::unix::{HandoverClient, HandoverServer, MAX_PEERS};
        use crate::handover::{MAX_LINE_BYTES, RELEASE_TIMEOUT, SurfaceCmd};

        let sock = std::env::temp_dir()
            .join(format!("nac_window_handover_test_{}.sock", std::process::id()));
        let mut server = HandoverServer::bind(&sock);
        let t0 = Instant::now();
        let last_cmd = Cell::new(SurfaceCmd::Acquire);
        let mut on_surf = |cmd: SurfaceCmd| last_cmd.set(cmd);
        let _ = server.on_visible(true, &mut on_surf);

        // 1. Crashing client -> server reclaims surface immediately.
        let mut crasher = HandoverClient::new(&sock, "crash-app");
        let _ = crasher.step(t0);
        let _ = server.step(t0, &mut on_surf);
        assert!(server.request_show("crash-app".into(), t0, &mut on_surf).is_empty());
        assert_eq!(last_cmd.get(), SurfaceCmd::Release);

        drop(crasher);
        std::thread::sleep(Duration::from_millis(20));
        let _ = server.step(t0 + Duration::from_millis(20), &mut on_surf);
        assert_eq!(last_cmd.get(), SurfaceCmd::Acquire);
        assert!(server.host().launcher_owns_surface());

        // 2. Hanging client -> StopApp at 2 s, surface NOT reclaimed until process exits (EOF)!
        let mut hanger = HandoverClient::new(&sock, "hung-app");
        let _ = hanger.step(t0);
        let _ = server.step(t0, &mut on_surf);
        let _ = server.request_show("hung-app".into(), t0, &mut on_surf);
        assert_eq!(hanger.step(t0), vec![ServerMsg::Show]);

        let _ = server.request_show("other-app".into(), t0 + Duration::from_secs(1), &mut on_surf);
        assert_eq!(hanger.step(t0 + Duration::from_secs(1)), vec![ServerMsg::Release]);

        let stops = server.step(t0 + Duration::from_secs(1) + RELEASE_TIMEOUT, &mut on_surf);
        assert_eq!(stops, vec!["hung-app".to_owned()]);
        assert!(!server.host().launcher_owns_surface(), "must wait for hung process to exit");
        assert_eq!(last_cmd.get(), SurfaceCmd::Release);

        drop(hanger);
        std::thread::sleep(Duration::from_millis(20));
        let _ = server.step(t0 + Duration::from_secs(4), &mut on_surf);
        assert!(server.host().launcher_owns_surface());
        assert_eq!(last_cmd.get(), SurfaceCmd::Acquire);

        // 3. Half line + overlong line handling.
        let mut half = UnixStream::connect(&sock).unwrap();
        half.write_all(b"HEL").unwrap();
        let _ = server.step(t0, &mut on_surf);
        half.write_all(b"LO split-app\n").unwrap();
        let _ = server.step(t0, &mut on_surf);
        assert!(server.request_show("split-app".into(), t0, &mut on_surf).is_empty());
        assert_eq!(server.host().holder(), Some("split-app"));
        drop(half);
        std::thread::sleep(Duration::from_millis(20));
        let _ = server.step(t0, &mut on_surf);

        let mut overlong = UnixStream::connect(&sock).unwrap();
        overlong.write_all(&vec![b'a'; MAX_LINE_BYTES * 5]).unwrap();
        let _ = server.step(t0, &mut on_surf);
        drop(overlong);

        // 4. Launcher gone while app holds window -> client emits Release and reconnects cleanly.
        let mut survivor = HandoverClient::new(&sock, "survivor");
        let _ = survivor.step(t0);
        let _ = server.step(t0, &mut on_surf);
        let _ = server.request_show("survivor".into(), t0, &mut on_surf);
        assert_eq!(survivor.step(t0), vec![ServerMsg::Show]);
        drop(server);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(survivor.step(t0 + Duration::from_millis(20)), vec![ServerMsg::Release]);

        // 5. 32-peer cap (33rd peer dropped without panicking).
        let mut server2 = HandoverServer::bind(&sock);
        let mut conns = Vec::new();
        for _ in 0..=MAX_PEERS {
            if let Ok(s) = UnixStream::connect(&sock) {
                conns.push(s);
            }
        }
        let _ = server2.step(t0, &mut on_surf);
        drop(conns);
        let _ = std::fs::remove_file(&sock);
    }

    #[test]
    fn open_window_sets_fast_poll_through_tick_and_covered_or_closed_clears_it() {
        let mut car = Car::new();
        let mut systemd = Systemd::for_test();
        let mut step = WindowStep::new(TestApp::new(), MockSurface::new());
        let t0 = Instant::now();
        let dt = STEP_INTERVAL;

        // Closed: 10 s polling.
        assert!(!step.tick(t0, dt, &mut car, &mut systemd).send_released);
        assert!(!car.wants_fast_poll());

        // Open: 1 s polling survives clear_arrivals() inside tick.
        assert!(!step.handle_handover(&[ServerMsg::Show]));
        assert!(!step.tick(t0 + dt, dt, &mut car, &mut systemd).send_released);
        assert!(car.wants_fast_poll());

        // Covered: back to 10 s polling.
        assert!(!step.handle_handover(&[ServerMsg::Covered(true)]));
        assert!(!step.tick(t0 + dt * 2, dt, &mut car, &mut systemd).send_released);
        assert!(!car.wants_fast_poll());

        // Uncovered: 1 s polling again.
        assert!(!step.handle_handover(&[ServerMsg::Covered(false)]));
        assert!(!step.tick(t0 + dt * 3, dt, &mut car, &mut systemd).send_released);
        assert!(car.wants_fast_poll());

        // App closes itself: back to 10 s polling immediately on the same tick.
        step.app.close_on_next = true;
        assert!(step.tick(t0 + dt * 4, dt, &mut car, &mut systemd).send_released);
        assert!(!car.wants_fast_poll());
    }

    #[test]
    fn fatal_surface_error_closes_window_and_exits_without_looping() {
        let mut car = Car::new();
        let mut systemd = Systemd::for_test();
        let mut step = WindowStep::new(TestApp::new(), MockSurface::new());
        let t0 = Instant::now();

        // 1. EGL context lost during present -> immediately closes, sends RELEASED, and asks the
        //    runner to exit fatally so systemd can restart the app cleanly.
        assert!(!step.handle_handover(&[ServerMsg::Show]));
        step.surface.fail_next_present = true;
        let out = step.tick(t0, STEP_INTERVAL, &mut car, &mut systemd);
        assert!(out.send_released);
        assert!(out.exit_fatal);
        assert_eq!(step.state(), Window::Closed);
        assert!(!step.surface.is_open);

        // Next tick stays closed and does NOT reopen or loop.
        let out2 = step.tick(t0 + STEP_INTERVAL, STEP_INTERVAL, &mut car, &mut systemd);
        assert!(!out2.send_released);
        assert!(!out2.exit_fatal);
        assert_eq!(step.state(), Window::Closed);

        // 2. Surface open failure -> closes, sends RELEASED, and asks to exit fatally.
        assert!(!step.handle_handover(&[ServerMsg::Show]));
        step.surface.fatal_on_open = true;
        let out3 = step.tick(t0 + STEP_INTERVAL * 2, STEP_INTERVAL, &mut car, &mut systemd);
        assert!(out3.send_released);
        assert!(out3.exit_fatal);
        assert_eq!(step.state(), Window::Closed);
    }

    #[test]
    fn released_waits_until_surface_reports_closed() {
        let mut car = Car::new();
        let mut systemd = Systemd::for_test();
        let mut surface = MockSurface::new();
        surface.closed_confirmed = false;
        let mut step = WindowStep::new(TestApp::new(), surface);
        let t0 = Instant::now();

        assert!(!step.handle_handover(&[ServerMsg::Show]));
        // Launcher asks to release while async worker has not yet hidden the surface.
        assert!(!step.handle_handover(&[ServerMsg::Release]));
        assert_eq!(step.state(), Window::Closed);
        assert!(!step.surface.is_open);

        // While worker hasn't confirmed hidden, RELEASED is NOT sent.
        assert!(!step.tick(t0, STEP_INTERVAL, &mut car, &mut systemd).send_released);
        assert!(
            !step.tick(t0 + STEP_INTERVAL, STEP_INTERVAL, &mut car, &mut systemd).send_released
        );

        // Once worker confirms hidden, the next tick sends RELEASED exactly once.
        step.surface.closed_confirmed = true;
        assert!(
            step.tick(t0 + STEP_INTERVAL * 2, STEP_INTERVAL, &mut car, &mut systemd).send_released
        );
        assert!(
            !step.tick(t0 + STEP_INTERVAL * 3, STEP_INTERVAL, &mut car, &mut systemd).send_released
        );
    }

    #[test]
    fn withdrawing_video_while_covered_clears_it_immediately() {
        let mut car = Car::new();
        let mut systemd = Systemd::for_test();
        let mut step = WindowStep::new(TestApp::new(), MockSurface::new());
        let t0 = Instant::now();

        let frame = Nv12Frame {
            id: 7,
            y: std::sync::Arc::from(vec![16u8; 64]),
            uv: std::sync::Arc::from(vec![128u8; 32]),
            stride: 8,
            coded_height: 8,
            crop: (0, 0, 8, 8),
            dest: (0, 0, 800, 425),
            color_space: nac_draw::Nv12ColorSpace::Bt601,
        };
        step.app.video = Some(frame);

        assert!(!step.handle_handover(&[ServerMsg::Show]));
        assert!(!step.tick(t0, STEP_INTERVAL, &mut car, &mut systemd).send_released);
        assert_eq!(step.surface.presents, 1);

        // Window becomes covered and app withdraws video (e.g. parking brake released).
        assert!(!step.handle_handover(&[ServerMsg::Covered(true)]));
        step.app.video = None;
        assert!(
            !step.tick(t0 + STEP_INTERVAL, STEP_INTERVAL, &mut car, &mut systemd).send_released
        );
        assert_eq!(
            step.surface.clear_video_calls, 1,
            "withdrawing video while covered must clear the pending/cached video immediately"
        );
        assert_eq!(
            step.surface.presents, 2,
            "withdrawing video while covered must commit one empty frame immediately"
        );
        assert_eq!(step.surface.last_presented_video, None);
        // Repeating while still covered and None does not spam clear_video or present.
        assert!(
            !step.tick(t0 + STEP_INTERVAL * 2, STEP_INTERVAL, &mut car, &mut systemd).send_released
        );
        assert_eq!(step.surface.clear_video_calls, 1);
        assert_eq!(step.surface.presents, 2);
    }

    #[test]
    fn stuck_worker_stops_feeding_systemd_watchdog() {
        let mut car = Car::new();
        let mut systemd = Systemd::for_test();
        let mut step = WindowStep::new(TestApp::new(), MockSurface::new());
        let t0 = Instant::now();

        // Healthy tick feeds WATCHDOG=1.
        let _ = step.tick(t0, STEP_INTERVAL, &mut car, &mut systemd);
        let before = systemd.recorded().iter().filter(|m| m.as_str() == "WATCHDOG=1").count();
        assert_eq!(before, 1);

        // Worker becomes stuck -> even past WATCHDOG_INTERVAL, WATCHDOG=1 is NOT sent.
        step.surface.stuck = true;
        let _ = step.tick(t0 + Duration::from_secs(5), STEP_INTERVAL, &mut car, &mut systemd);
        let after = systemd.recorded().iter().filter(|m| m.as_str() == "WATCHDOG=1").count();
        assert_eq!(after, 1, "stuck worker must stop feeding systemd watchdog");
    }
}
