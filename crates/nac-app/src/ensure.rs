//! `ensure(Switch, Position)` — switch state machine and single-threaded runner, plus
//! `--release` button cleanup via `SensorSession`.

use std::process::ExitCode;
use std::time::{Duration, Instant};

use crate::car::Car;
use crate::process;
use crate::signal::{Position, STOP_START, StopStart, Switch};
use crate::systemd::Systemd;

const ENSURE_LIMIT: Duration = Duration::from_secs(30);
const CONFIRM_WAIT: Duration = Duration::from_secs(5);
const PRESS_HOLD: Duration = Duration::from_millis(150);
const RELEASE_RETRY_DELAY: Duration = Duration::from_millis(250);
const RELEASE_FLUSH_LIMIT: Duration = Duration::from_millis(2000);
const MAX_PRESSES: u8 = 3;

/// Maximum time [`release_all_buttons`] may take (systemd's `TimeoutStopSec=3` leaves 3 s).
pub const RELEASE_TIMEOUT: Duration = Duration::from_millis(2500);

/// Outcome of the pure [`EnsureMachine`] state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EnsureOutcome {
    /// Switch reached the wanted position (e.g. `"Off"`).
    Done(&'static str),
    /// Stopped cleanly because ignition went off or the unit is shutting down.
    Stopped(&'static str),
    /// Could not bring the switch into position; message is shown to the driver.
    Failed(&'static str),
}

/// Actions requested by [`EnsureMachine::step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EnsureAction {
    /// Keep waiting; wake by `until`.
    Wait(Instant),
    /// Send button press (`true`) or release (`false`) to `SensorFramework`.
    SendButton(bool),
    /// Finished with final outcome.
    Finish(EnsureOutcome),
}

/// Pure, I/O-free state machine implementing `docs/design.md` §Switches.
///
/// Tracks one safety invariant: `release_owed`. Once a press (`1`) is sent, `release_owed` is set
/// to `press_sent_at + 150 ms` and is cleared ONLY by a successful ack to a release (`0`). While
/// `release_owed` is set, the only thing allowed is sending `0` — never another press, with at
/// least 250 ms between failed release retries so the sensor service is never hammered.
#[derive(Debug)]
pub(crate) struct EnsureMachine {
    switch: Switch,
    wanted: Position,
    deadline: Instant,
    presses: u8,
    release_owed: Option<Instant>,
    release_in_flight: bool,
    confirm_until: Option<Instant>,
    stopping: Option<(EnsureOutcome, Instant)>,
}

impl EnsureMachine {
    pub(crate) fn new(switch: Switch, wanted: Position, now: Instant) -> Self {
        Self {
            switch,
            wanted,
            deadline: now + ENSURE_LIMIT,
            presses: 0,
            release_owed: None,
            release_in_flight: false,
            confirm_until: None,
            stopping: None,
        }
    }

    /// Records the completion (or failure/disconnect) of an in-flight `setSignals` call.
    pub(crate) fn on_button_ack(&mut self, pressed: bool, ok: bool, now: Instant) {
        if !pressed {
            self.release_in_flight = false;
            if ok {
                self.release_owed = None;
                self.confirm_until = Some((now + CONFIRM_WAIT).min(self.deadline));
            } else {
                // Pause at least 250 ms before retrying so the sensor service is never hammered.
                self.release_owed = Some(now + RELEASE_RETRY_DELAY);
            }
        }
    }

    /// Advances the state machine at monotonic time `now`.
    pub(crate) fn step(
        &mut self,
        now: Instant,
        car: &mut Car,
        shutting_down: bool,
    ) -> EnsureAction {
        let current = read_switch_state(car, self.switch);

        // Latch early stop once so a stale flush deadline can never survive an ignition return.
        if self.stopping.is_none() {
            let reason = if shutting_down {
                Some(EnsureOutcome::Stopped("Stopped"))
            } else if car.is_ignition_off() {
                Some(EnsureOutcome::Stopped("Ignition off"))
            } else if now >= self.deadline {
                let msg = if !car.is_connected() {
                    "Sensor service unavailable"
                } else if current == Some(SwitchState::Fault) {
                    "Car reported a fault"
                } else if self.presses == 0 {
                    "Car didn't report the switch"
                } else {
                    "The car didn't switch it"
                };
                Some(EnsureOutcome::Failed(msg))
            } else {
                None
            };
            if let Some(outcome) = reason {
                self.stopping = Some((outcome, now + RELEASE_FLUSH_LIMIT));
            }
        }

        // Single invariant branch: while `release_owed` is set, only sending `0` is allowed.
        if let Some(next_release_at) = self.release_owed {
            if let Some((outcome, flush_until)) = self.stopping
                && now >= flush_until
            {
                return EnsureAction::Finish(outcome);
            }
            if now < next_release_at {
                let wait = match self.stopping {
                    Some((_, flush_until)) => next_release_at.min(flush_until),
                    None => next_release_at,
                };
                return EnsureAction::Wait(wait);
            }
            if !self.release_in_flight && car.is_connected() {
                self.release_in_flight = true;
                return EnsureAction::SendButton(false);
            }
            let wait = self.stopping.map_or(self.deadline, |(_, flush_until)| flush_until);
            return EnsureAction::Wait(wait);
        }

        if let Some((outcome, _)) = self.stopping {
            return EnsureAction::Finish(outcome);
        }

        if let Some(until) = self.confirm_until {
            if current == Some(SwitchState::At(self.wanted)) {
                return EnsureAction::Finish(EnsureOutcome::Done(done_label(
                    self.switch,
                    self.wanted,
                )));
            }
            if now < until {
                return EnsureAction::Wait(until);
            }
            self.confirm_until = None;
        }

        match current {
            Some(SwitchState::At(pos)) if pos == self.wanted => {
                EnsureAction::Finish(EnsureOutcome::Done(done_label(self.switch, self.wanted)))
            }
            Some(SwitchState::At(_)) => {
                if self.presses >= MAX_PRESSES || now + PRESS_HOLD >= self.deadline {
                    return EnsureAction::Finish(EnsureOutcome::Failed("The car didn't switch it"));
                }
                self.presses += 1;
                car.forget_id(self.switch.feedback_signal_id(), now);
                self.release_owed = Some(now + PRESS_HOLD);
                EnsureAction::SendButton(true)
            }
            Some(SwitchState::Fault) | None => EnsureAction::Wait(self.deadline),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SwitchState {
    At(Position),
    Fault,
}

fn done_label(switch: Switch, position: Position) -> &'static str {
    match (switch, position) {
        (Switch::StopStart, Position::Off) => "Stop and Start is off",
        (Switch::StopStart, Position::On) => "Stop and Start is on",
    }
}

fn read_switch_state(car: &Car, switch: Switch) -> Option<SwitchState> {
    match switch {
        Switch::StopStart => match car.get(STOP_START)? {
            StopStart::On => Some(SwitchState::At(Position::On)),
            StopStart::Off => Some(SwitchState::At(Position::Off)),
            StopStart::Fault => Some(SwitchState::Fault),
        },
    }
}

/// Brings `switch` into `position` and ends. Returns what `main` returns.
///
/// Deletes any stale `/run/nac-launcher/<id>.result`, installs the panic hook, runs the
/// single-threaded non-blocking loop bounded by 30 seconds, writes the outcome text to
/// `/run/nac-launcher/<id>.result`, and notifies systemd.
pub fn ensure(switch: Switch, position: Position) -> ExitCode {
    let app_id = process::detect_app_id();
    process::clear_result(app_id.as_deref());
    process::install_panic_hook(app_id.clone());

    let mut systemd = Systemd::from_env();
    let outcome = run_ensure_live(switch, position, &mut systemd);

    let (code, text) = match outcome {
        EnsureOutcome::Done(msg) | EnsureOutcome::Stopped(msg) => (ExitCode::SUCCESS, msg),
        EnsureOutcome::Failed(msg) => (ExitCode::FAILURE, msg),
    };

    process::write_result(app_id.as_deref(), text);
    systemd.status(text);
    systemd.stopping();
    code
}

/// Drives [`crate::sensor::SensorSession`] (without subscribing to any signals) until ready and
/// sends release (`0`) for every switch in [`Switch::ALL`], bounded by [`RELEASE_TIMEOUT`] (2.5 s)
/// with at least 250 ms between failed tries.
pub fn release_all_buttons() -> Result<(), &'static str> {
    #[cfg(unix)]
    {
        unix_live::release_all_buttons_unix(RELEASE_TIMEOUT)
    }
    #[cfg(not(unix))]
    {
        Err("only supported on the unit")
    }
}

fn run_ensure_live(switch: Switch, position: Position, systemd: &mut Systemd) -> EnsureOutcome {
    #[cfg(unix)]
    {
        unix_live::run_ensure_unix(switch, position, systemd)
    }
    #[cfg(not(unix))]
    {
        let _ = (switch, position, systemd);
        EnsureOutcome::Failed("Sensor service unavailable")
    }
}

#[cfg(unix)]
mod unix_live {
    use super::*;
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::thread;

    use nac_dbus::{Connection, Mode};

    use crate::Health;
    use crate::sensor::SensorSession;
    use crate::shutdown::Shutdown;
    use crate::signal::IGNITION;
    use crate::sys::{POLLIN, POLLOUT, PollFd, current_uid, poll_fds};

    pub(super) fn run_ensure_unix(
        switch: Switch,
        position: Position,
        systemd: &mut Systemd,
    ) -> EnsureOutcome {
        let uid = current_uid();
        let now = Instant::now();
        let mut car = Car::new();
        let mut session: SensorSession<UnixStream> =
            SensorSession::new(now, &[IGNITION.id, switch.feedback_signal_id()]);
        let shutdown = Shutdown::install();
        let mut machine = EnsureMachine::new(switch, position, now);

        let mut open = |path: &str, mode: Mode, deadline: Instant| {
            Connection::connect_unix(Path::new(path), mode, uid, deadline)
        };

        loop {
            let now = Instant::now();
            if let Some(ack) = session.step(now, &mut car, &mut open) {
                machine.on_button_ack(ack.pressed, ack.ok, now);
            }
            match car.health() {
                Health::Ok => systemd.status(""),
                Health::Degraded(msg) => systemd.status(&msg),
            }
            systemd.watchdog(now);

            let wait_until = match machine.step(now, &mut car, shutdown.is_requested()) {
                EnsureAction::Finish(outcome) => return outcome,
                EnsureAction::SendButton(pressed) => {
                    if !session.send_button(switch, pressed, now) {
                        machine.on_button_ack(pressed, false, now);
                    }
                    now + Duration::from_millis(50)
                }
                EnsureAction::Wait(until) => until,
            };

            let now = Instant::now();
            let mut max_wait =
                wait_until.saturating_duration_since(now).min(Duration::from_millis(250));
            if let Some(dl) = session.next_deadline(&car) {
                max_wait = max_wait.min(dl.saturating_duration_since(now));
            }

            let mut fds = Vec::with_capacity(2);
            if let Some((fd, wants_write)) = session.poll_fd() {
                let events = if wants_write { POLLIN | POLLOUT } else { POLLIN };
                fds.push(PollFd { fd, events, revents: 0 });
            }
            if let Some(wfd) = shutdown.wake_fd() {
                fds.push(PollFd { fd: wfd, events: POLLIN, revents: 0 });
            }
            if !fds.is_empty() {
                poll_fds(&mut fds, max_wait);
                shutdown.drain_wake();
            } else if !max_wait.is_zero() {
                thread::sleep(max_wait.min(Duration::from_millis(50)));
            }
        }
    }

    pub(super) fn release_all_buttons_unix(timeout: Duration) -> Result<(), &'static str> {
        let uid = current_uid();
        let start = Instant::now();
        let deadline = start + timeout;
        let mut open = |path: &str, mode: Mode, dl: Instant| {
            Connection::connect_unix(Path::new(path), mode, uid, dl.min(deadline))
        };
        release_loop(start, deadline, &mut open)
    }

    pub(super) fn release_loop<F>(
        start: Instant,
        deadline: Instant,
        open: &mut F,
    ) -> Result<(), &'static str>
    where
        F: FnMut(&str, Mode, Instant) -> Result<Connection<UnixStream>, nac_dbus::Error>,
    {
        let mut car = Car::new();
        let mut session: SensorSession<UnixStream> = SensorSession::new(start, &[]);
        let mut in_flight = false;
        let mut next_try_at = start;

        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err("timed out releasing buttons");
            }
            if let Some(ack) = session.step(now, &mut car, open) {
                in_flight = false;
                if ack.ok {
                    return Ok(());
                }
                next_try_at = now + RELEASE_RETRY_DELAY;
            }
            if !in_flight && now >= next_try_at && session.is_peer_ready() {
                if session.send_release_all(now) {
                    in_flight = true;
                } else {
                    next_try_at = now + RELEASE_RETRY_DELAY;
                }
            }
            let wait = deadline.saturating_duration_since(now).min(Duration::from_millis(50));
            if let Some((fd, wants_write)) = session.poll_fd() {
                let events = if wants_write { POLLIN | POLLOUT } else { POLLIN };
                poll_fds(&mut [PollFd { fd, events, revents: 0 }], wait);
            } else if !wait.is_zero() {
                thread::sleep(wait);
            }
        }
    }

    #[cfg(test)]
    mod unix_tests {
        use super::*;
        use std::io::Write;

        #[test]
        fn release_loop_times_out_on_silent_or_closing_unix_pair() {
            // Silent peer: must time out cleanly within budget.
            let (c1, _s1) = UnixStream::pair().unwrap();
            c1.set_nonblocking(true).unwrap();
            let mut c1 = Some(c1);
            let t0 = Instant::now();
            let res = release_loop(t0, t0 + Duration::from_millis(120), &mut |_, mode, dl| {
                let s = c1.take().ok_or(nac_dbus::Error::Disconnected)?;
                Ok(Connection::new(s, mode, 0, dl))
            });
            assert!(res.is_err());

            // Peer that rejects auth and closes: must time out cleanly without panicking.
            let (c2, mut s2) = UnixStream::pair().unwrap();
            c2.set_nonblocking(true).unwrap();
            let _ = s2.write_all(b"REJECTED EXTERNAL\r\n");
            drop(s2);
            let mut c2 = Some(c2);
            let t1 = Instant::now();
            let res2 = release_loop(t1, t1 + Duration::from_millis(120), &mut |_, mode, dl| {
                let s = c2.take().ok_or(nac_dbus::Error::Disconnected)?;
                Ok(Connection::new(s, mode, 0, dl))
            });
            assert!(res2.is_err());
        }

        fn wire_reply_bytes(
            kind: u8,
            serial: u32,
            reply_to: u32,
            err_name: Option<&str>,
            body: &nac_dbus::Body,
        ) -> Vec<u8> {
            let mut fields = nac_dbus::Body::new();
            let _ = fields.structure(|s| {
                s.byte(5).variant("u", |v| {
                    v.uint32(reply_to);
                    Ok(())
                })?;
                Ok(())
            });
            if let Some(name) = err_name {
                let _ = fields.structure(|s| {
                    s.byte(4).variant("s", |v| {
                        v.string(name)?;
                        Ok(())
                    })?;
                    Ok(())
                });
            }
            if !body.signature().is_empty() {
                let _ = fields.structure(|s| {
                    s.byte(8).variant("g", |v| {
                        v.dbus_signature(body.signature())?;
                        Ok(())
                    })?;
                    Ok(())
                });
            }
            let mut out = Vec::new();
            out.extend_from_slice(&[b'l', kind, 0, 1]);
            out.extend_from_slice(&(body.bytes().len() as u32).to_le_bytes());
            out.extend_from_slice(&serial.to_le_bytes());
            out.extend_from_slice(&(fields.bytes().len() as u32).to_le_bytes());
            out.extend_from_slice(fields.bytes());
            while !out.len().is_multiple_of(8) {
                out.push(0);
            }
            out.extend_from_slice(body.bytes());
            out
        }

        #[test]
        fn release_loop_succeeds_directly_and_after_initial_error() {
            use std::io::Read;

            fn read_until(s: &mut UnixStream, needle: &[u8]) {
                let mut buf = Vec::new();
                let mut byte = [0u8; 1];
                while !buf.ends_with(needle) {
                    if s.read(&mut byte).unwrap_or(0) == 0 {
                        break;
                    }
                    buf.push(byte[0]);
                }
            }

            fn read_one_msg(s: &mut UnixStream) {
                let mut hdr = [0u8; 16];
                if s.read_exact(&mut hdr).is_err() {
                    return;
                }
                let body_len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
                let fields_len = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]) as usize;
                let total = (16 + fields_len).next_multiple_of(8) + body_len - 16;
                let mut rest = vec![0u8; total];
                let _ = s.read_exact(&mut rest);
            }

            for fail_first in [false, true] {
                let (sys_c, mut sys_s) = UnixStream::pair().unwrap();
                let (peer_c, mut peer_s) = UnixStream::pair().unwrap();
                sys_c.set_nonblocking(true).unwrap();
                peer_c.set_nonblocking(true).unwrap();
                sys_s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                peer_s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();

                let sys_thread = thread::spawn(move || {
                    read_until(&mut sys_s, b"\r\n");
                    let _ = sys_s.write_all(b"OK 1\r\n");
                    read_until(&mut sys_s, b"BEGIN\r\n");
                    read_one_msg(&mut sys_s);
                    let mut hello_rep = nac_dbus::Body::new();
                    hello_rep.string(":1.9").unwrap();
                    let _ = sys_s.write_all(&wire_reply_bytes(2, 10, 1, None, &hello_rep));
                    read_one_msg(&mut sys_s);
                    let mut addr_rep = nac_dbus::Body::new();
                    addr_rep.string("unix:path=/tmp/mock-sensor").unwrap();
                    let _ = sys_s.write_all(&wire_reply_bytes(2, 11, 2, None, &addr_rep));
                });

                let peer_thread = thread::spawn(move || {
                    read_until(&mut peer_s, b"\r\n");
                    let _ = peer_s.write_all(b"OK 2\r\n");
                    read_until(&mut peer_s, b"BEGIN\r\n");
                    read_one_msg(&mut peer_s);
                    if fail_first {
                        let _ = peer_s.write_all(&wire_reply_bytes(
                            3,
                            20,
                            1,
                            Some("org.example.Busy"),
                            &nac_dbus::Body::new(),
                        ));
                        read_one_msg(&mut peer_s);
                        let _ = peer_s.write_all(&wire_reply_bytes(
                            2,
                            21,
                            2,
                            None,
                            &nac_dbus::Body::new(),
                        ));
                    } else {
                        let _ = peer_s.write_all(&wire_reply_bytes(
                            2,
                            20,
                            1,
                            None,
                            &nac_dbus::Body::new(),
                        ));
                    }
                });

                let mut sys_slot = Some(sys_c);
                let mut peer_slot = Some(peer_c);
                let t0 = Instant::now();
                let res = release_loop(t0, t0 + Duration::from_secs(2), &mut |_, mode, dl| {
                    let s = match mode {
                        Mode::Bus => sys_slot.take(),
                        Mode::Peer => peer_slot.take(),
                    }
                    .ok_or(nac_dbus::Error::Disconnected)?;
                    Ok(Connection::new(s, mode, 0, dl))
                });
                drop(sys_slot);
                drop(peer_slot);
                let _ = sys_thread.join();
                let _ = peer_thread.join();
                assert_eq!(res, Ok(()), "fail_first={fail_first}");
                if fail_first {
                    assert!(
                        t0.elapsed() >= RELEASE_RETRY_DELAY,
                        "expected 250 ms retry pause before second release attempt"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::car::ValueSource;
    use crate::signal::IGNITION;

    struct Sim {
        now: Instant,
        car: Car,
        machine: EnsureMachine,
        shutting_down: bool,
        presses: Vec<(bool, Instant)>,
        /// True car state (toggles when each press's delayed effect arrives).
        car_state: Option<u8>,
        /// Pending BSI toggles scheduled at `deliver_at`.
        pending_toggles: Vec<Instant>,
        bsi_flip_delay: Option<Duration>,
    }

    impl Sim {
        fn new(initial: Option<u8>) -> Self {
            let now = Instant::now();
            let mut car = Car::new();
            car.on_connected(now);
            car.apply_signal(IGNITION.id, 0, &[1], ValueSource::Read, now);
            if let Some(v) = initial {
                // First notification after registerFor is SensorFramework's cached value -> Read.
                car.apply_signal(STOP_START.id, 0, &[v], ValueSource::Read, now);
            }
            Self {
                now,
                car,
                machine: EnsureMachine::new(Switch::StopStart, Position::Off, now),
                shutting_down: false,
                presses: Vec::new(),
                car_state: initial,
                pending_toggles: Vec::new(),
                bsi_flip_delay: None,
            }
        }

        fn deliver_toggles_up_to(&mut self, until: Instant) {
            self.pending_toggles.sort();
            let mut rest = Vec::new();
            for at in self.pending_toggles.drain(..) {
                if at <= until {
                    if let Some(ref mut v) = self.car_state
                        && *v <= 1
                    {
                        *v = 1 - *v;
                        self.car.apply_signal(STOP_START.id, 0, &[*v], ValueSource::Push, at);
                    }
                } else {
                    rest.push(at);
                }
            }
            self.pending_toggles = rest;
        }

        fn run(&mut self) -> EnsureOutcome {
            for _ in 0..5000 {
                self.deliver_toggles_up_to(self.now);

                if let Some(poll_at) = self.car.next_poll_read_at(STOP_START.id)
                    && self.now >= poll_at
                    && let Some(v) = self.car_state
                {
                    self.car.apply_signal(STOP_START.id, 0, &[v], ValueSource::Read, self.now);
                }

                match self.machine.step(self.now, &mut self.car, self.shutting_down) {
                    EnsureAction::Finish(out) => return out,
                    EnsureAction::SendButton(pressed) => {
                        self.presses.push((pressed, self.now));
                        self.machine.on_button_ack(pressed, true, self.now);
                        if !pressed && let Some(delay) = self.bsi_flip_delay {
                            self.pending_toggles.push(self.now + delay);
                        }
                    }
                    EnsureAction::Wait(until) => {
                        let next_toggle = self.pending_toggles.iter().copied().min();
                        let next_poll = self.car.next_poll_read_at(STOP_START.id);
                        let mut target = until;
                        if let Some(t) = next_toggle
                            && t > self.now
                        {
                            target = target.min(t);
                        }
                        if let Some(t) = next_poll
                            && t > self.now
                        {
                            target = target.min(t);
                        }
                        self.now = target.max(self.now + Duration::from_millis(10));
                    }
                }
            }
            panic!("simulation did not terminate");
        }
    }

    #[test]
    fn stop_start_on_switches_off_in_one_press() {
        let mut sim = Sim::new(Some(0));
        sim.bsi_flip_delay = Some(Duration::from_millis(200));
        assert_eq!(sim.run(), EnsureOutcome::Done("Stop and Start is off"));
        assert_eq!(sim.presses.len(), 2);
        assert_eq!(sim.presses[1].1.duration_since(sim.presses[0].1), PRESS_HOLD);
        assert_eq!(sim.car_state, Some(1));
    }

    #[test]
    fn stop_start_already_off_does_not_press() {
        // Cached Off without a change waits for the 5 s read, then exits Off with 0 presses.
        let mut sim = Sim::new(Some(1));
        let start = sim.now;
        assert_eq!(sim.run(), EnsureOutcome::Done("Stop and Start is off"));
        assert!(sim.presses.is_empty());
        assert_eq!(sim.car_state, Some(1));
        assert!(sim.now.duration_since(start) >= Duration::from_secs(5));
    }

    #[test]
    fn cached_off_then_car_reports_on_switches_off_in_one_press() {
        // After a short ignition off/on, SensorFramework still remembers Off (1), which arrives
        // as a Read and stays unknown. When the car then pushes On (0), ensure presses once.
        let mut sim = Sim::new(Some(1));
        sim.bsi_flip_delay = Some(Duration::from_millis(200));
        // Advance 1 s while cached Off is still unknown: must NOT finish or press.
        sim.now += Duration::from_secs(1);
        assert!(matches!(sim.machine.step(sim.now, &mut sim.car, false), EnsureAction::Wait(_)));
        // Car reports real state On (0) as a push.
        sim.car_state = Some(0);
        sim.car.apply_signal(STOP_START.id, 0, &[0], ValueSource::Push, sim.now);
        assert_eq!(sim.run(), EnsureOutcome::Done("Stop and Start is off"));
        assert_eq!(sim.presses.iter().filter(|(p, _)| *p).count(), 1);
        assert_eq!(sim.car_state, Some(1));
    }

    #[test]
    fn late_8s_toggling_car_gets_second_press_and_toggles_back_on() {
        // Real car slower than 5 s: press 1 at t=0 -> press 2 at t=5 s (because 5 s read still
        // sees On) -> press 1 flips On->Off at t=8 s (ensure exits "Off"), then press 2's toggle
        // arrives at t=13 s and flips Off->On again. Accepted per design.md.
        let mut sim = Sim::new(Some(0));
        sim.bsi_flip_delay = Some(Duration::from_secs(8));
        assert_eq!(sim.run(), EnsureOutcome::Done("Stop and Start is off"));
        assert_eq!(sim.presses.iter().filter(|(p, _)| *p).count(), 2);
        assert_eq!(sim.car_state, Some(1));
        // Drain the second toggle that was already in flight -> car flips back to On (0).
        let later = sim.now + Duration::from_secs(10);
        sim.deliver_toggles_up_to(later);
        assert_eq!(sim.car_state, Some(0));
    }

    #[test]
    fn stop_start_never_answered_retries_three_times_and_fails() {
        let mut sim = Sim::new(Some(0));
        assert_eq!(sim.run(), EnsureOutcome::Failed("The car didn't switch it"));
        assert_eq!(sim.presses.iter().filter(|(p, _)| *p).count(), 3);
        assert_eq!(sim.presses.iter().filter(|(p, _)| !*p).count(), 3);
        assert_eq!(sim.car_state, Some(0));
    }

    #[test]
    fn stop_start_fault_never_presses() {
        let mut sim = Sim::new(Some(2));
        assert_eq!(sim.run(), EnsureOutcome::Failed("Car reported a fault"));
        assert!(sim.presses.is_empty());
    }

    #[test]
    fn sensor_service_gone_fails_cleanly() {
        let mut sim = Sim::new(None);
        sim.car.on_disconnected();
        assert_eq!(sim.run(), EnsureOutcome::Failed("Sensor service unavailable"));
    }

    #[test]
    fn press_error_or_timeout_still_sends_release_at_150ms() {
        let t0 = Instant::now();
        let mut car = Car::new();
        car.on_connected(t0);
        car.apply_signal(IGNITION.id, 0, &[1], ValueSource::Push, t0);
        car.apply_signal(STOP_START.id, 0, &[0], ValueSource::Push, t0);

        let mut m = EnsureMachine::new(Switch::StopStart, Position::Off, t0);
        assert_eq!(m.step(t0, &mut car, false), EnsureAction::SendButton(true));
        m.on_button_ack(true, false, t0 + Duration::from_millis(20));

        assert_eq!(
            m.step(t0 + Duration::from_millis(100), &mut car, false),
            EnsureAction::Wait(t0 + PRESS_HOLD)
        );
        assert_eq!(m.step(t0 + PRESS_HOLD, &mut car, false), EnsureAction::SendButton(false));
    }

    #[test]
    fn connection_lost_while_holding_sends_release_after_reconnecting() {
        let t0 = Instant::now();
        let mut car = Car::new();
        car.on_connected(t0);
        car.apply_signal(IGNITION.id, 0, &[1], ValueSource::Push, t0);
        car.apply_signal(STOP_START.id, 0, &[0], ValueSource::Push, t0);

        let mut m = EnsureMachine::new(Switch::StopStart, Position::Off, t0);
        assert_eq!(m.step(t0, &mut car, false), EnsureAction::SendButton(true));
        m.on_button_ack(true, true, t0 + Duration::from_millis(5));

        car.on_disconnected();
        assert!(matches!(
            m.step(t0 + Duration::from_millis(200), &mut car, false),
            EnsureAction::Wait(_)
        ));

        car.on_connected(t0 + Duration::from_secs(1));
        assert_eq!(
            m.step(t0 + Duration::from_secs(1), &mut car, false),
            EnsureAction::SendButton(false)
        );
    }

    #[test]
    fn failed_release_waits_250ms_before_retrying() {
        let t0 = Instant::now();
        let mut car = Car::new();
        car.on_connected(t0);
        car.apply_signal(IGNITION.id, 0, &[1], ValueSource::Push, t0);
        car.apply_signal(STOP_START.id, 0, &[0], ValueSource::Push, t0);

        let mut m = EnsureMachine::new(Switch::StopStart, Position::Off, t0);
        m.step(t0, &mut car, false);
        m.on_button_ack(true, true, t0);

        assert_eq!(m.step(t0 + PRESS_HOLD, &mut car, false), EnsureAction::SendButton(false));
        let fail_at = t0 + Duration::from_millis(200);
        m.on_button_ack(false, false, fail_at);

        // Must pause 250 ms before retrying (no immediate tight retry loop!).
        assert_eq!(
            m.step(fail_at + Duration::from_millis(100), &mut car, false),
            EnsureAction::Wait(fail_at + RELEASE_RETRY_DELAY)
        );
        assert_eq!(
            m.step(fail_at + RELEASE_RETRY_DELAY, &mut car, false),
            EnsureAction::SendButton(false)
        );
    }

    #[test]
    fn ignition_off_and_sigterm_during_hold_keep_150ms_and_respect_flush_deadline() {
        // Ignition off 50 ms into hold: keeps 150 ms hold, sends release, finishes on ack.
        let t0 = Instant::now();
        let mut car = Car::new();
        car.on_connected(t0);
        car.apply_signal(IGNITION.id, 0, &[1], ValueSource::Push, t0);
        car.apply_signal(STOP_START.id, 0, &[0], ValueSource::Push, t0);

        let mut m = EnsureMachine::new(Switch::StopStart, Position::Off, t0);
        assert_eq!(m.step(t0, &mut car, false), EnsureAction::SendButton(true));
        m.on_button_ack(true, true, t0);

        let t1 = t0 + Duration::from_millis(50);
        car.apply_signal(IGNITION.id, 0, &[0], ValueSource::Push, t1);
        // Still waiting for 150 ms hold to finish.
        assert_eq!(m.step(t1, &mut car, false), EnsureAction::Wait(t0 + PRESS_HOLD));
        assert_eq!(m.step(t0 + PRESS_HOLD, &mut car, false), EnsureAction::SendButton(false));
        m.on_button_ack(false, true, t0 + Duration::from_millis(160));
        assert_eq!(
            m.step(t0 + Duration::from_millis(160), &mut car, false),
            EnsureAction::Finish(EnsureOutcome::Stopped("Ignition off"))
        );

        // SIGTERM during hold when release never acks: finishes once RELEASE_FLUSH_LIMIT expires.
        let mut car2 = Car::new();
        car2.on_connected(t0);
        car2.apply_signal(IGNITION.id, 0, &[1], ValueSource::Push, t0);
        car2.apply_signal(STOP_START.id, 0, &[0], ValueSource::Push, t0);
        let mut m2 = EnsureMachine::new(Switch::StopStart, Position::Off, t0);
        assert_eq!(m2.step(t0, &mut car2, false), EnsureAction::SendButton(true));
        m2.on_button_ack(true, true, t0);

        assert_eq!(m2.step(t1, &mut car2, true), EnsureAction::Wait(t0 + PRESS_HOLD));
        assert_eq!(m2.step(t0 + PRESS_HOLD, &mut car2, true), EnsureAction::SendButton(false));
        assert_eq!(
            m2.step(t1 + RELEASE_FLUSH_LIMIT, &mut car2, true),
            EnsureAction::Finish(EnsureOutcome::Stopped("Stopped"))
        );
    }

    #[test]
    fn deadline_while_holding_flushes_release_before_finishing() {
        let t0 = Instant::now();
        let mut car = Car::new();
        car.on_connected(t0);
        car.apply_signal(IGNITION.id, 0, &[1], ValueSource::Push, t0);
        car.apply_signal(STOP_START.id, 0, &[0], ValueSource::Push, t0);

        let mut m = EnsureMachine::new(Switch::StopStart, Position::Off, t0);
        let t_press = t0 + ENSURE_LIMIT - Duration::from_millis(160);
        assert_eq!(m.step(t_press, &mut car, false), EnsureAction::SendButton(true));
        m.on_button_ack(true, true, t_press);

        let t_end = t0 + ENSURE_LIMIT;
        assert_eq!(m.step(t_end, &mut car, false), EnsureAction::SendButton(false));
        assert!(matches!(
            m.step(t_end + Duration::from_millis(10), &mut car, false),
            EnsureAction::Wait(_)
        ));
        m.on_button_ack(false, true, t_end + Duration::from_millis(20));
        assert_eq!(
            m.step(t_end + Duration::from_millis(20), &mut car, false),
            EnsureAction::Finish(EnsureOutcome::Failed("The car didn't switch it"))
        );
    }
}
