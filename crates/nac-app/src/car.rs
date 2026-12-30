//! Pure state machine for the car's signals and freshness rules. Contains no I/O so every edge
//! case is tested deterministically.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::Health;
use crate::signal::{self, IGNITION, Signal};

/// Minimum time after connecting, ignition on, or a press before a read counts as current.
pub(crate) const NEW_READ_DELAY: Duration = Duration::from_secs(5);

/// How a signal value arrived from `SensorFramework`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ValueSource {
    /// Pushed as a change via `newSignalNotification` (after the initial cached notification).
    Push,
    /// Returned by `getSignals` or delivered as the first cached notification after `registerFor`.
    Read,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IgnitionState {
    Unknown,
    Off,
    On { since: Instant },
}

/// Car signal cache and freshness state machine.
///
/// Enforces every rule from `docs/design.md` ("The car"):
/// - No age limits (`SensorFramework` only reports changes).
/// - Ignition `1` and `2` count at once from any source; `0` counts when reported as a change or
///   when still `0` at least 5 seconds after connecting (a read `0` never overrides a known state
///   before that).
/// - Other signals are `None` (unknown) when disconnected, while ignition is unknown or off,
///   during the first 5 seconds after ignition on / connect / button press unless pushed as a
///   change since then, or when marked invalid by the car.
#[derive(Debug)]
pub struct Car {
    connected_since: Option<Instant>,
    ignition: IgnitionState,
    min_fresh_at: HashMap<i32, Instant>,
    entries: HashMap<i32, Vec<u8>>,
}

impl Car {
    /// Creates a new disconnected car state.
    pub(crate) fn new() -> Self {
        Self {
            connected_since: None,
            ignition: IgnitionState::Unknown,
            min_fresh_at: HashMap::new(),
            entries: HashMap::new(),
        }
    }

    /// Creates a car in which every signal is unknown (for tests).
    pub fn unknown() -> Self {
        let now = Instant::now();
        let mut car = Self::new();
        car.connected_since = Some(now);
        car.ignition = IgnitionState::On { since: now };
        car
    }

    /// Sets `signal` to `value` on this test car and returns `self` for chaining.
    pub fn with<T: Copy>(mut self, signal: Signal<T>, value: T) -> Self {
        self.entries.insert(signal.id, signal.encode(value));
        self
    }

    /// Returns `true` when connected to `SensorFramework`.
    pub(crate) fn is_connected(&self) -> bool {
        self.connected_since.is_some()
    }

    /// Reports [`Health::Ok`] when connected or [`Health::Degraded`] when disconnected.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn health(&self) -> Health {
        if self.is_connected() {
            Health::Ok
        } else {
            Health::Degraded("Sensor service unavailable".into())
        }
    }

    /// Returns the signal's value, or `None` if it isn't known now.
    pub fn get<T: Copy>(&self, signal: Signal<T>) -> Option<T> {
        if !self.is_connected() {
            return None;
        }
        if signal.id != IGNITION.id && !matches!(self.ignition, IgnitionState::On { .. }) {
            return None;
        }
        let bytes = self.entries.get(&signal.id)?;
        signal.decode(bytes)
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn is_ignition_off(&self) -> bool {
        self.ignition == IgnitionState::Off
    }

    pub(crate) fn is_ignition_unknown(&self) -> bool {
        self.ignition == IgnitionState::Unknown
    }

    pub(crate) fn on_connected(&mut self, now: Instant) {
        self.connected_since = Some(now);
    }

    pub(crate) fn on_disconnected(&mut self) {
        self.connected_since = None;
        self.reset_unknown();
    }

    fn reset_unknown(&mut self) {
        self.ignition = IgnitionState::Unknown;
        self.entries.clear();
        self.min_fresh_at.clear();
    }

    fn on_ignition_off(&mut self) {
        self.ignition = IgnitionState::Off;
        self.entries.clear();
        self.min_fresh_at.clear();
    }

    fn on_ignition_on(&mut self, now: Instant) {
        self.ignition = IgnitionState::On { since: now };
        self.entries.clear();
        self.min_fresh_at.clear();
    }

    fn fresh_since(&self, signal_id: i32) -> Option<Instant> {
        let conn = self.connected_since?;
        let IgnitionState::On { since: ign } = self.ignition else {
            return None;
        };
        let mut floor = conn.max(ign);
        if let Some(&since) = self.min_fresh_at.get(&signal_id) {
            floor = floor.max(since);
        }
        Some(floor)
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn forget_id(&mut self, signal_id: i32, now: Instant) {
        self.entries.remove(&signal_id);
        self.min_fresh_at.insert(signal_id, now);
    }

    pub(crate) fn apply_signal(
        &mut self,
        id: i32,
        status: i32,
        data: &[u8],
        source: ValueSource,
        now: Instant,
    ) {
        if id == IGNITION.id {
            if status != 0 {
                self.reset_unknown();
                return;
            }
            match IGNITION.decode(data) {
                Some(false) => {
                    // 0 counts when reported as a change, or when still 0 five seconds after
                    // connecting; a read 0 never overrides a known state before that.
                    let confirmed = source == ValueSource::Push
                        || self
                            .connected_since
                            .is_some_and(|c| now.saturating_duration_since(c) >= NEW_READ_DELAY);
                    if confirmed {
                        self.on_ignition_off();
                        self.entries.insert(id, data.to_vec());
                    }
                    return;
                }
                Some(true) => {
                    if !matches!(self.ignition, IgnitionState::On { .. }) {
                        self.on_ignition_on(now);
                    }
                    self.entries.insert(id, data.to_vec());
                    return;
                }
                None => {
                    self.reset_unknown();
                    return;
                }
            }
        }

        if status != 0 || !signal::is_valid(id, data) {
            self.entries.remove(&id);
            return;
        }

        let Some(floor) = self.fresh_since(id) else {
            return;
        };
        if !is_new(source, now, floor) {
            return;
        }

        self.entries.insert(id, data.to_vec());
    }

    pub(crate) fn next_poll_read_at(&self, signal_id: i32) -> Option<Instant> {
        if self.entries.contains_key(&signal_id) {
            return None;
        }
        Some(self.fresh_since(signal_id)? + NEW_READ_DELAY)
    }
}

/// The single freshness rule: a push counts immediately at or after `since`; a read counts once at
/// least [`NEW_READ_DELAY`] (5 seconds) has elapsed since `since`.
fn is_new(source: ValueSource, now: Instant, since: Instant) -> bool {
    match source {
        ValueSource::Push => now >= since,
        ValueSource::Read => now.saturating_duration_since(since) >= NEW_READ_DELAY,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signal::{STOP_START, StopStart};

    #[test]
    fn unknown_and_with_helpers_work_for_tests() {
        let empty = Car::unknown();
        assert_eq!(empty.get(STOP_START), None);

        let car = Car::unknown().with(STOP_START, StopStart::Off);
        assert_eq!(car.get(STOP_START), Some(StopStart::Off));
    }

    #[test]
    fn cached_ignition_zero_then_one_does_not_stop_and_read_zero_never_overrides_early() {
        let t0 = Instant::now();
        let mut car = Car::new();
        car.on_connected(t0);

        // Cached / read 0 of ignition before 5 s -> Unknown (NOT Off).
        car.apply_signal(IGNITION.id, 0, &[0], ValueSource::Read, t0);
        assert!(car.is_ignition_unknown());
        assert!(!car.is_ignition_off());
        assert_eq!(car.get(IGNITION), None);

        // Contact (1) counts at once from any source.
        car.apply_signal(IGNITION.id, 0, &[1], ValueSource::Read, t0 + Duration::from_secs(1));
        assert_eq!(car.get(IGNITION), Some(true));

        // A stale read 0 before 5 s must not override a known On state.
        car.apply_signal(IGNITION.id, 0, &[0], ValueSource::Read, t0 + Duration::from_secs(2));
        assert_eq!(car.get(IGNITION), Some(true));

        // A pushed 0 immediately counts as Off.
        car.apply_signal(IGNITION.id, 0, &[0], ValueSource::Push, t0 + Duration::from_secs(3));
        assert!(car.is_ignition_off());
        assert_eq!(car.get(IGNITION), Some(false));
    }

    #[test]
    fn ignition_zero_for_five_seconds_becomes_off() {
        let t0 = Instant::now();
        let mut car = Car::new();
        car.on_connected(t0);

        car.apply_signal(IGNITION.id, 0, &[0], ValueSource::Read, t0);
        car.apply_signal(IGNITION.id, 0, &[0], ValueSource::Read, t0 + Duration::from_secs(4));
        assert!(car.is_ignition_unknown());
        assert_eq!(car.get(IGNITION), None);

        car.apply_signal(IGNITION.id, 0, &[0], ValueSource::Read, t0 + Duration::from_secs(5));
        assert!(car.is_ignition_off());
        assert_eq!(car.get(IGNITION), Some(false));
    }

    #[test]
    fn signals_stay_unknown_until_ignition_is_confirmed_on_and_reset_on_disconnect() {
        let t0 = Instant::now();
        let mut car = Car::new();
        car.on_connected(t0);

        car.apply_signal(STOP_START.id, 0, &[0], ValueSource::Read, t0);
        assert_eq!(car.get(STOP_START), None);

        car.apply_signal(IGNITION.id, 0, &[1], ValueSource::Read, t0);
        car.apply_signal(STOP_START.id, 0, &[0], ValueSource::Push, t0);
        assert_eq!(car.get(STOP_START), Some(StopStart::On));

        car.apply_signal(STOP_START.id, 0, &[3], ValueSource::Push, t0);
        assert_eq!(car.get(STOP_START), None);
        assert!(car.next_poll_read_at(STOP_START.id).is_some());

        car.on_disconnected();
        assert_eq!(car.get(STOP_START), None);

        let t_rec = t0 + Duration::from_secs(10);
        car.on_connected(t_rec);
        car.apply_signal(IGNITION.id, 0, &[1], ValueSource::Read, t_rec);
        car.apply_signal(STOP_START.id, 0, &[0], ValueSource::Read, t_rec + Duration::from_secs(4));
        assert_eq!(car.get(STOP_START), None);
        car.apply_signal(STOP_START.id, 0, &[0], ValueSource::Read, t_rec + Duration::from_secs(5));
        assert_eq!(car.get(STOP_START), Some(StopStart::On));
    }
}
