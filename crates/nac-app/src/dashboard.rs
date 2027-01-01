//! Dashboard trait, number formatting, golden-picture test helper, and 30 fps dashboard runner.

use std::process::ExitCode;
use std::time::Duration;

use nac_draw::Canvas;

use crate::Health;
use crate::car::Car;

/// Maximum decimal places accepted by [`number`] to prevent absurd allocations from bad callers.
const MAX_DECIMALS: usize = 12;

/// A top-screen dashboard app.
///
/// The app holds its own state and implements plain functions without loops, threads, or OS
/// handles, so it can be tested directly on the PC including its rendered pictures.
pub trait Dashboard {
    /// Draws the whole picture. The library calls it only while the top screen shows the app, and
    /// shows the result only if it differs from the picture before.
    fn draw(&self, car: &Car, canvas: &mut Canvas);

    /// Takes the app's own data on by one step: 30 times a second, also while the app isn't shown.
    /// `elapsed` is the time since the step before.
    fn update(&mut self, _car: &Car, _elapsed: Duration) {}

    /// The ignition was switched on: a new trip begins.
    fn ignition_on(&mut self) {}

    /// How the app is, for the launcher's page. The library adds lost connections by itself.
    fn health(&self) -> Health {
        Health::Ok
    }
}

/// Formats `value` with `decimals` digits after the decimal point, or `"--"` if unknown or
/// non-finite. Negative values that round to zero are normalized to positive zero (`"0"`, `"0.0"`).
pub fn number(value: Option<f32>, decimals: usize) -> String {
    let Some(v) = value.filter(|v| v.is_finite()) else {
        return "--".to_owned();
    };
    let decimals = decimals.min(MAX_DECIMALS);
    let mut s = format!("{v:.decimals$}");
    if s.starts_with('-') && s[1..].bytes().all(|b| b == b'0' || b == b'.') {
        s.remove(0);
    }
    s
}

/// Draws `app` with `car` at both top-screen sizes (`768×400` and `384×400`) on the PC and
/// compares them against `<base_path>-full.png` and `<base_path>-half.png`.
///
/// If a reference picture does not exist yet, writes it to disk for inspection and panics.
#[cfg(not(target_arch = "arm"))]
pub fn assert_pictures(app: &impl Dashboard, car: &Car, base_path: impl AsRef<std::path::Path>) {
    nac_draw::assert_pictures(|canvas| app.draw(car, canvas), base_path);
}

/// Runs a [`Dashboard`] on the unit's top screen at 30 steps a second until `SIGTERM` or
/// `/run/prohibit_service_start`.
///
/// Returns what `main` returns.
pub fn dashboard(app: impl Dashboard) -> ExitCode {
    #[cfg(all(target_arch = "arm", target_os = "linux", target_env = "gnu"))]
    {
        unit_live::run_dashboard(app)
    }
    #[cfg(not(all(target_arch = "arm", target_os = "linux", target_env = "gnu")))]
    {
        let _ = app;
        ExitCode::FAILURE
    }
}

#[cfg(unix)]
pub(crate) use beat::Beat;
#[cfg(any(test, unix))]
pub(crate) use beat::{
    IgnitionEdge, SCREEN_STUCK_LIMIT, STEP_INTERVAL, cluster_view, health_status,
};

#[cfg(any(test, unix))]
mod beat {
    use std::time::{Duration, Instant};

    use nac_draw::top_screen::TopView;

    use crate::Health;
    use crate::car::Car;
    use crate::signal::CLUSTER_DISPLAY_MODE;

    /// Duration after which a silent top-screen worker thread counts as stuck and stops watchdog
    /// pings. Changing the view takes two calls to the window manager, and its library gives up on
    /// each only after six seconds.
    pub(crate) const SCREEN_STUCK_LIMIT: Duration = Duration::from_secs(15);

    /// Steady app step period: 30 steps per second (~33.33 ms).
    pub(crate) const STEP_INTERVAL: Duration = Duration::from_nanos(1_000_000_000 / 30);

    /// Tracks ignition `off/unknown -> on` edges for both dashboards and windowed apps.
    #[derive(Debug, Default)]
    pub(crate) struct IgnitionEdge {
        was_on: bool,
    }

    impl IgnitionEdge {
        /// Returns `(entered_on, became_off)` for the current `car` state.
        pub(crate) fn update(&mut self, car: &Car) -> (bool, bool) {
            if car.is_ignition_on() && !self.was_on {
                self.was_on = true;
                (true, false)
            } else if car.is_ignition_off() {
                let was = self.was_on;
                self.was_on = false;
                (false, was)
            } else {
                (false, false)
            }
        }
    }

    /// The view that the instrument cluster has for the app, from CAN `0x2D7`: full or half, and
    /// hidden for a pop-up, an unknown mode, or while the ignition is off.
    pub(crate) fn cluster_view(car: &Car) -> TopView {
        car.get(CLUSTER_DISPLAY_MODE).map_or(TopView::Hidden, TopView::from_can_mode)
    }

    /// Formats the systemd `STATUS=` text with library priority: `Car` > `extra` > `app`.
    pub(crate) fn health_status(car: &Car, extra: Option<String>, app: Health) -> String {
        match car.health() {
            Health::Degraded(msg) => msg,
            Health::Ok => extra.unwrap_or_else(|| match app {
                Health::Ok => String::new(),
                Health::Degraded(msg) => msg,
            }),
        }
    }

    /// Steady-rate step scheduler that absorbs long pauses or slow draws without burst catch-up.
    #[derive(Debug)]
    pub(crate) struct Beat {
        period: Duration,
        next: Instant,
        last: Instant,
    }

    impl Beat {
        pub(crate) fn new(now: Instant, period: Duration) -> Self {
            Self { period, next: now, last: now }
        }

        pub(crate) fn next_at(&self) -> Instant {
            self.next
        }

        /// If a step is due at `now`, advances the schedule and returns the elapsed time since the
        /// previous step. After a long pause or slow `draw`, jumps `next` forward to `now + period`
        /// so the loop does not fire a burst of catch-up steps.
        pub(crate) fn take_due(&mut self, now: Instant) -> Option<Duration> {
            if now < self.next {
                return None;
            }
            let elapsed = now.saturating_duration_since(self.last);
            self.last = now;
            self.next += self.period;
            if self.next <= now {
                self.next = now + self.period;
            }
            Some(elapsed)
        }
    }
}

#[cfg(any(test, all(target_arch = "arm", target_os = "linux", target_env = "gnu")))]
mod runner {
    use std::time::{Duration, Instant};

    use nac_draw::Canvas;
    use nac_draw::top_screen::TopView;

    use super::Dashboard;
    pub(crate) use super::beat::{
        Beat, IgnitionEdge, SCREEN_STUCK_LIMIT, STEP_INTERVAL, cluster_view, health_status,
    };
    use crate::accel::{AccelCalibrator, AccelEvent, STANDSTILL_MAX_KMH};
    use crate::car::Car;
    use crate::signal::{FORWARD_G, SIDEWAYS_G, SPEED_KMH};
    use crate::systemd::Systemd;

    /// Duration after which missing 50 Hz accelerometer samples make `FORWARD_G` / `SIDEWAYS_G`
    /// unknown again (so a stalled I2C bus never leaves stale g-forces frozen on screen).
    const ACCEL_STALE_LIMIT: Duration = Duration::from_millis(500);

    /// Narrow display interface matching `nac_draw::top_screen::TopScreen` so the 30 fps dashboard
    /// step logic is tested deterministically on the PC.
    pub(super) trait DashboardDisplay {
        fn set_view(&self, view: TopView);
        fn draw(&mut self, f: impl FnOnce(&mut Canvas)) -> bool;
        fn is_stuck(&self, limit: Duration) -> bool;
        fn health(&self) -> Option<String>;
    }

    /// Pure step coordinator for a [`Dashboard`]: drives CAN `0x2D7` view changes, ignition edges,
    /// accelerometer gravity calibration, 30 fps `update` + `draw`, health priority, and watchdog
    /// gating.
    pub(super) struct DashboardStep<A, D> {
        pub(super) app: A,
        pub(super) display: D,
        calibrator: AccelCalibrator,
        last_accel_at: Option<Instant>,
        accel_unsupported: Option<String>,
        ignition: IgnitionEdge,
    }

    impl<A: Dashboard, D: DashboardDisplay> DashboardStep<A, D> {
        pub(super) fn new(app: A, display: D) -> Self {
            Self {
                app,
                display,
                calibrator: AccelCalibrator::default(),
                last_accel_at: None,
                accel_unsupported: None,
                ignition: IgnitionEdge::default(),
            }
        }

        /// Runs one dashboard beat at monotonic time `now` with `elapsed` since the previous beat.
        pub(super) fn tick(
            &mut self,
            now: Instant,
            elapsed: Duration,
            car: &mut Car,
            accel_events: &[AccelEvent],
            systemd: &mut Systemd,
        ) {
            let ign_on = car.is_ignition_on();
            let (entered_on, became_off) = self.ignition.update(car);
            if entered_on {
                self.app.ignition_on();
            } else if became_off {
                self.calibrator.reset();
                self.last_accel_at = None;
            }

            // On a transient SensorFramework disconnect, preserve the established gravity
            // calibration and trip state so g-forces recover mid-drive without another 2 s stop.
            if !car.is_connected() {
                self.calibrator.clear_window();
                self.last_accel_at = None;
            }

            let mut got_sample = false;
            for event in accel_events {
                match event {
                    AccelEvent::Sample(at, sample) => {
                        got_sample = true;
                        let standstill =
                            ign_on && car.get(SPEED_KMH).is_some_and(|v| v <= STANDSTILL_MAX_KMH);
                        self.last_accel_at = Some(*at);
                        let (fg, sg) = self.calibrator.update(*at, *sample, standstill).unzip();
                        car.apply_local(FORWARD_G, fg, *at);
                        car.apply_local(SIDEWAYS_G, sg, *at);
                    }
                    AccelEvent::Unsupported(msg) => {
                        self.accel_unsupported = Some(msg.clone());
                    }
                }
            }
            if !got_sample
                && self
                    .last_accel_at
                    .is_some_and(|last| now.saturating_duration_since(last) >= ACCEL_STALE_LIMIT)
            {
                self.last_accel_at = None;
                car.apply_local(FORWARD_G, None, now);
                car.apply_local(SIDEWAYS_G, None, now);
            }

            self.display.set_view(cluster_view(car));

            car.set_step_time(now);
            self.app.update(car, elapsed);
            let app = &self.app;
            self.display.draw(|canvas| app.draw(car, canvas));
            car.clear_arrivals();

            // Health priority: SensorFramework > top-screen worker > unsupported accel > app.
            let extra = self.display.health().or_else(|| self.accel_unsupported.clone());
            let status = health_status(car, extra, self.app.health());
            systemd.status(&status);

            // Stop answering the watchdog if the top-screen worker thread is stuck.
            if !self.display.is_stuck(SCREEN_STUCK_LIMIT) {
                systemd.watchdog(now);
            }
        }
    }
}

#[cfg(all(target_arch = "arm", target_os = "linux", target_env = "gnu"))]
mod unit_live {
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::time::{Duration, Instant};

    use nac_dbus::{Connection, Mode};
    use nac_draw::Canvas;
    use nac_draw::top_screen::{TopScreen, TopView};

    use super::Dashboard;
    use super::runner::{Beat, DashboardDisplay, DashboardStep, STEP_INTERVAL};
    use crate::accel::{AccelEvent, AccelReader};
    use crate::car::Car;
    use crate::navigation::{MapView, Navigation};
    use crate::process;
    use crate::sensor::SensorSession;
    use crate::shutdown::Shutdown;
    use crate::signal::{CLUSTER_DISPLAY_MODE_ID, IGNITION_ID};
    use crate::sys::current_uid;
    use crate::systemd::Systemd;

    impl DashboardDisplay for TopScreen {
        fn set_view(&self, view: TopView) {
            TopScreen::set_view(self, view);
        }

        fn draw(&mut self, f: impl FnOnce(&mut Canvas)) -> bool {
            TopScreen::draw(self, f)
        }

        fn is_stuck(&self, limit: Duration) -> bool {
            TopScreen::is_stuck(self, limit)
        }

        fn health(&self) -> Option<String> {
            TopScreen::health(self)
        }
    }

    pub(super) fn run_dashboard(app: impl Dashboard) -> std::process::ExitCode {
        let app_id = process::detect_app_id();
        process::install_panic_hook(app_id);

        let uid = current_uid();
        let now = Instant::now();
        let shutdown = Shutdown::install();
        let mut systemd = Systemd::from_env();
        let mut car = Car::new();
        let mut session: SensorSession<UnixStream> =
            SensorSession::new(now, &[IGNITION_ID, CLUSTER_DISPLAY_MODE_ID]);
        let mut runner = DashboardStep::new(app, TopScreen::start());
        let mut navigation = Navigation::new();
        let mut beat = Beat::new(now, STEP_INTERVAL);
        let mut accel: Option<AccelReader> = None;
        let mut accel_buf: Vec<AccelEvent> = Vec::with_capacity(16);

        let mut open = |path: &str, mode: Mode, deadline: Instant| {
            Connection::connect_unix(Path::new(path), mode, uid, deadline)
        };

        // Ready as soon as the loop runs, even before SensorFramework connects (design.md).
        systemd.ready();

        while !shutdown.is_requested() {
            let now = Instant::now();
            let _ = session.step(now, &mut car, &mut open);

            if let Some(elapsed) = beat.take_due(now) {
                accel_buf.clear();
                if let Some(ref reader) = accel {
                    reader.drain(&mut accel_buf);
                }
                runner.tick(now, elapsed, &mut car, &accel_buf, &mut systemd);
                let screen = Some(runner.display.view_changes());
                navigation.step(now, screen, MapView::of(&car), &mut open);
                session.subscribe(&car.requested_sensor_ids());
                if accel.is_none() && car.needs_accelerometer() {
                    accel = Some(AccelReader::start());
                }
            }

            session.poll_with_shutdown(&car, &shutdown, beat.next_at());
        }

        // Notify systemd and return the top screen to navigation before closing the I2C receiver.
        systemd.stopping();
        drop(runner);
        // The cluster may have changed its view meanwhile.
        let now = Instant::now();
        let _ = session.step(now, &mut car, &mut open);
        navigation.finish(now, MapView::of(&car));
        drop(accel);
        std::process::ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::runner::{Beat, DashboardDisplay, DashboardStep, STEP_INTERVAL};
    use super::*;
    use std::cell::Cell;
    use std::time::Instant;

    use nac_draw::top_screen::TopView;

    use crate::accel::AccelEvent;
    use crate::car::ValueSource;
    use crate::signal::{
        CLUSTER_DISPLAY_MODE_ID, FORWARD_G, IGNITION_ID, SIDEWAYS_G, SPEED_KMH, SPEED_KMH_ID,
    };
    use crate::systemd::Systemd;

    struct MockDisplay {
        wanted: Cell<TopView>,
        stuck: bool,
        degraded: Option<String>,
        draw_calls: usize,
        picture: nac_draw::Picture,
    }

    impl MockDisplay {
        fn new() -> Self {
            Self {
                wanted: Cell::new(TopView::Hidden),
                stuck: false,
                degraded: None,
                draw_calls: 0,
                picture: nac_draw::Picture::new(),
            }
        }
    }

    impl DashboardDisplay for MockDisplay {
        fn set_view(&self, view: TopView) {
            self.wanted.set(view);
        }

        fn draw(&mut self, f: impl FnOnce(&mut Canvas)) -> bool {
            let Some((w, h)) = self.wanted.get().size() else {
                return false;
            };
            self.picture.record(w, h, f);
            self.draw_calls += 1;
            true
        }

        fn is_stuck(&self, _limit: Duration) -> bool {
            self.stuck
        }

        fn health(&self) -> Option<String> {
            self.degraded.clone()
        }
    }

    struct ProbeApp {
        updates: usize,
        ignitions: usize,
        last_forward_g: Option<f32>,
        last_sideways_g: Option<f32>,
        health: Health,
    }

    impl ProbeApp {
        fn new() -> Self {
            Self {
                updates: 0,
                ignitions: 0,
                last_forward_g: None,
                last_sideways_g: None,
                health: Health::Ok,
            }
        }
    }

    impl Dashboard for ProbeApp {
        fn draw(&self, car: &Car, _canvas: &mut Canvas) {
            let _ = car.get(SPEED_KMH);
        }

        fn update(&mut self, car: &Car, _elapsed: Duration) {
            self.updates += 1;
            self.last_forward_g = car.get(FORWARD_G);
            self.last_sideways_g = car.get(SIDEWAYS_G);
        }

        fn ignition_on(&mut self) {
            self.ignitions += 1;
        }

        fn health(&self) -> Health {
            self.health.clone()
        }
    }

    fn connected_car(t0: Instant) -> Car {
        let mut car = Car::new();
        car.on_connected(t0);
        car.apply_signal(IGNITION_ID, &[1], ValueSource::Push, t0);
        car.apply_signal(crate::signal::SPEED_VALID_ID, &[1], ValueSource::Push, t0);
        car.apply_signal(SPEED_KMH_ID, &[0, 0], ValueSource::Push, t0);
        car
    }

    #[test]
    fn beat_advances_steadily_and_skips_burst_after_long_pause_or_slow_draw() {
        let t0 = Instant::now();
        let mut beat = Beat::new(t0, STEP_INTERVAL);

        assert_eq!(beat.take_due(t0), Some(Duration::ZERO));
        assert_eq!(beat.next_at(), t0 + STEP_INTERVAL);
        assert_eq!(beat.take_due(t0 + Duration::from_millis(10)), None);

        // Slightly late step (50 ms) keeps the steady 30 Hz phase grid (t0 + 2 * period).
        let t_late = t0 + Duration::from_millis(50);
        assert_eq!(beat.take_due(t_late), Some(Duration::from_millis(50)));
        assert_eq!(beat.next_at(), t0 + STEP_INTERVAL * 2);

        // Slow draw that overruns multiple frames (120 ms later): jumps to now + period so there
        // is no catch-up burst.
        let t_slow = t_late + Duration::from_millis(120);
        assert_eq!(beat.take_due(t_slow), Some(Duration::from_millis(120)));
        assert_eq!(beat.next_at(), t_slow + STEP_INTERVAL);
        assert_eq!(beat.take_due(t_slow + Duration::from_millis(1)), None);

        // Long pause (2 seconds): emits one step with full elapsed time and no catch-up burst.
        let t_pause = t_slow + Duration::from_secs(2);
        assert_eq!(beat.take_due(t_pause), Some(Duration::from_secs(2)));
        assert_eq!(beat.next_at(), t_pause + STEP_INTERVAL);
        assert_eq!(beat.take_due(t_pause + Duration::from_millis(10)), None);
    }

    #[test]
    fn dashboard_view_follows_can_0x2d7_and_hides_on_popup() {
        let t0 = Instant::now();
        let mut car = connected_car(t0);
        let mut sd = Systemd::for_test();
        let mut runner = DashboardStep::new(ProbeApp::new(), MockDisplay::new());

        car.apply_signal(CLUSTER_DISPLAY_MODE_ID, &[1], ValueSource::Push, t0);
        runner.tick(t0, STEP_INTERVAL, &mut car, &[], &mut sd);
        assert_eq!(runner.display.wanted.get(), TopView::Full);
        assert_eq!(runner.display.draw_calls, 1);

        // PopUp (2) hides the app while update() continues running.
        car.apply_signal(CLUSTER_DISPLAY_MODE_ID, &[2], ValueSource::Push, t0 + STEP_INTERVAL);
        runner.tick(t0 + STEP_INTERVAL, STEP_INTERVAL, &mut car, &[], &mut sd);
        assert_eq!(runner.display.wanted.get(), TopView::Hidden);
        assert_eq!(runner.display.draw_calls, 1);
        assert_eq!(runner.app.updates, 2);

        // Window (3) resumes drawing in Half view.
        car.apply_signal(CLUSTER_DISPLAY_MODE_ID, &[3], ValueSource::Push, t0 + STEP_INTERVAL * 2);
        runner.tick(t0 + STEP_INTERVAL * 2, STEP_INTERVAL, &mut car, &[], &mut sd);
        assert_eq!(runner.display.wanted.get(), TopView::Half);
        assert_eq!(runner.display.draw_calls, 2);
    }

    #[test]
    fn accelerometer_calibrates_survives_disconnect_clears_when_stale_and_resets_on_ignition_off() {
        let t0 = Instant::now();
        let mut car = connected_car(t0);
        let mut sd = Systemd::for_test();
        let mut runner = DashboardStep::new(ProbeApp::new(), MockDisplay::new());

        let samples: Vec<_> = (0..=100)
            .map(|i| AccelEvent::Sample(t0 + Duration::from_millis(i * 20), [0.0, 0.0, -1.0]))
            .collect();
        runner.tick(t0 + Duration::from_secs(2), STEP_INTERVAL, &mut car, &samples, &mut sd);
        assert!(runner.app.last_forward_g.unwrap().abs() < 1e-4);
        assert!(runner.app.last_sideways_g.unwrap().abs() < 1e-4);

        // Moving: +0.35 g forward, +0.25 g left.
        car.apply_signal(
            crate::signal::SPEED_VALID_ID,
            &[1],
            ValueSource::Push,
            t0 + Duration::from_millis(2020),
        );
        car.apply_signal(
            SPEED_KMH_ID,
            &5000u16.to_be_bytes(),
            ValueSource::Push,
            t0 + Duration::from_millis(2020),
        );
        let t_move = t0 + Duration::from_millis(2040);
        runner.tick(
            t_move,
            STEP_INTERVAL,
            &mut car,
            &[AccelEvent::Sample(t_move, [0.35, -0.25, -1.0])],
            &mut sd,
        );
        assert!((runner.app.last_forward_g.unwrap() - 0.35).abs() < 1e-4);
        assert!((runner.app.last_sideways_g.unwrap() - 0.25).abs() < 1e-4);

        // Stale limit (500 ms): still known at +400 ms, cleared to None at +500 ms!
        runner.tick(t_move + Duration::from_millis(400), STEP_INTERVAL, &mut car, &[], &mut sd);
        assert!(runner.app.last_forward_g.is_some());
        runner.tick(t_move + Duration::from_millis(500), STEP_INTERVAL, &mut car, &[], &mut sd);
        assert_eq!(runner.app.last_forward_g, None);
        assert_eq!(runner.app.last_sideways_g, None);

        // Transient SensorFramework disconnect does NOT start a new trip or wipe calibration.
        car.on_disconnected();
        runner.tick(t_move + Duration::from_millis(600), STEP_INTERVAL, &mut car, &[], &mut sd);
        car.on_connected(t_move + Duration::from_millis(700));
        car.apply_signal(IGNITION_ID, &[1], ValueSource::Push, t_move + Duration::from_millis(700));
        let t_rec = t_move + Duration::from_millis(720);
        runner.tick(
            t_rec,
            STEP_INTERVAL,
            &mut car,
            &[AccelEvent::Sample(t_rec, [0.20, 0.0, -1.0])],
            &mut sd,
        );
        assert_eq!(runner.app.ignitions, 1, "transient disconnect must not start a new trip");
        assert!((runner.app.last_forward_g.unwrap() - 0.20).abs() < 1e-4);

        // Real ignition off -> on starts a new trip and clears calibration.
        car.apply_signal(IGNITION_ID, &[0], ValueSource::Push, t_rec + Duration::from_millis(50));
        runner.tick(t_rec + Duration::from_millis(60), STEP_INTERVAL, &mut car, &[], &mut sd);
        car.apply_signal(IGNITION_ID, &[1], ValueSource::Push, t_rec + Duration::from_millis(100));
        let t_new = t_rec + Duration::from_millis(120);
        runner.tick(
            t_new,
            STEP_INTERVAL,
            &mut car,
            &[AccelEvent::Sample(t_new, [0.20, 0.0, -1.0])],
            &mut sd,
        );
        assert_eq!(runner.app.ignitions, 2, "real ignition off -> on starts a new trip");
        assert_eq!(runner.app.last_forward_g, None, "ignition off clears calibration");
    }

    #[test]
    fn health_priority_and_watchdog_stuck_gate_work_as_specified() {
        let t0 = Instant::now();
        let mut car = Car::new();
        let mut sd = Systemd::for_test();
        let mut runner = DashboardStep::new(ProbeApp::new(), MockDisplay::new());

        // Disconnected takes highest priority; watchdog fires while not stuck.
        runner.tick(t0, STEP_INTERVAL, &mut car, &[], &mut sd);
        assert_eq!(
            sd.recorded().iter().rfind(|m| m.starts_with("STATUS=")).map(String::as_str),
            Some("STATUS=Sensor service unavailable")
        );
        assert!(sd.recorded().contains(&"WATCHDOG=1".to_owned()));

        // Connect: display degraded > unsupported accel > app degraded > Ok.
        car.on_connected(t0);
        runner.display.degraded = Some("WM restarting".into());
        runner.app.health = Health::Degraded("app warn".into());
        runner.tick(
            t0 + Duration::from_secs(1),
            STEP_INTERVAL,
            &mut car,
            &[AccelEvent::Unsupported("Acceleration sensor 0x32 isn't supported".into())],
            &mut sd,
        );
        assert_eq!(sd.recorded().last().map(String::as_str), Some("STATUS=WM restarting"));

        runner.display.degraded = None;
        runner.tick(t0 + Duration::from_secs(2), STEP_INTERVAL, &mut car, &[], &mut sd);
        assert!(
            sd.recorded().contains(&"STATUS=Acceleration sensor 0x32 isn't supported".to_owned())
        );

        // Stuck display stops watchdog pings.
        let wd_before = sd.recorded().iter().filter(|m| m.as_str() == "WATCHDOG=1").count();
        runner.display.stuck = true;
        runner.tick(t0 + Duration::from_secs(6), STEP_INTERVAL, &mut car, &[], &mut sd);
        let wd_after = sd.recorded().iter().filter(|m| m.as_str() == "WATCHDOG=1").count();
        assert_eq!(wd_before, wd_after);
    }

    #[test]
    fn number_formats_known_unknown_non_finite_and_negative_zero() {
        assert_eq!(number(None, 0), "--");
        assert_eq!(number(None, 2), "--");
        assert_eq!(number(Some(f32::NAN), 1), "--");
        assert_eq!(number(Some(f32::INFINITY), 0), "--");
        assert_eq!(number(Some(f32::NEG_INFINITY), 1), "--");

        assert_eq!(number(Some(83.4), 0), "83");
        assert_eq!(number(Some(83.6), 0), "84");
        assert_eq!(number(Some(5.8), 1), "5.8");
        assert_eq!(number(Some(0.35), 2), "0.35");
        assert_eq!(number(Some(-0.42), 2), "-0.42");

        // Values that round to zero must never show a leading minus sign.
        assert_eq!(number(Some(-0.0), 0), "0");
        assert_eq!(number(Some(-0.0), 1), "0.0");
        assert_eq!(number(Some(-0.004), 2), "0.00");
        assert_eq!(number(Some(-0.006), 2), "-0.01");
    }

    #[cfg(not(target_arch = "arm"))]
    #[test]
    fn assert_pictures_creates_and_matches_dashboard_pngs() {
        use crate::{Align, Color, Shape, TextStyle, signal};

        struct MiniSpeedo;

        impl Dashboard for MiniSpeedo {
            fn draw(&self, car: &Car, canvas: &mut Canvas) {
                let (w, h) = canvas.size();
                canvas.fill(Shape::rectangle((0.0, 0.0), (w, h), 0.0), Color::rgb(0x101418));
                let style = TextStyle::readout(64.0, Color::rgb(0xffffff)).align(Align::Center);
                canvas.text(&number(car.get(signal::SPEED_KMH), 0), (w / 2.0, h / 2.0), &style);
            }
        }

        let dir = std::env::temp_dir().join(format!("nac_app_dash_pic_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let base = dir.join("speedo");
        let car = Car::unknown().with(signal::SPEED_KMH, 83.4);

        // First call creates both reference PNGs and fails for inspection.
        let first = std::panic::catch_unwind(|| assert_pictures(&MiniSpeedo, &car, &base));
        assert!(first.is_err());
        assert!(dir.join("speedo-full.png").exists());
        assert!(dir.join("speedo-half.png").exists());

        // Second call with identical car matches cleanly.
        assert_pictures(&MiniSpeedo, &car, &base);

        // Different speed fails the check.
        let faster = Car::unknown().with(signal::SPEED_KMH, 120.0);
        let diff = std::panic::catch_unwind(|| assert_pictures(&MiniSpeedo, &faster, &base));
        assert!(diff.is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
