//! Pure state machine for the car's signals and freshness rules. Contains no I/O so every edge
//! case is tested deterministically.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use crate::Health;
use crate::signal::{self, CLUSTER_DISPLAY_MODE_ID, IGNITION, Signal, SignalKey, SignalValue};

/// Minimum time after connecting, ignition on, or a press before a read counts as current.
pub(crate) const NEW_READ_DELAY: Duration = Duration::from_secs(5);

/// Maximum arrivals buffered per signal between two dashboard steps so a burst cannot grow
/// without bound.
const MAX_ARRIVALS_PER_SIGNAL: usize = 256;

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

#[derive(Clone, Copy, Debug)]
enum ArrivalTime {
    /// Monotonic arrival timestamp for live events.
    Live(Instant),
    /// Fixed age before the current step for test-injected arrivals.
    FixedAge(Duration),
}

#[derive(Clone, Copy, Debug)]
struct Arrival {
    time: ArrivalTime,
    value: SignalValue,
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
/// - The cluster's view counts at once from any source, and is read again after these 5 seconds.
#[derive(Debug)]
pub struct Car {
    connected_since: Option<Instant>,
    ignition: IgnitionState,
    min_fresh_at: HashMap<i32, Instant>,
    entries: HashMap<SignalKey, SignalValue>,
    arrivals: HashMap<SignalKey, VecDeque<Arrival>>,
    /// The cluster's view was read too early to be certainly the present one.
    view_unconfirmed: bool,
    step_now: Instant,
    /// Bit mask of signals requested by the app via [`Car::get`] or [`Car::arrivals`] so the
    /// runtime can subscribe lazily on first use.
    requested_mask: AtomicU32,
    /// Set by windowed apps while their window is open so `SensorFramework` is polled every 1 s
    /// instead of 10 s.
    fast_poll: bool,
}

impl Car {
    /// Creates a new disconnected car state.
    pub(crate) fn new() -> Self {
        Self {
            connected_since: None,
            ignition: IgnitionState::Unknown,
            min_fresh_at: HashMap::new(),
            entries: HashMap::new(),
            arrivals: HashMap::new(),
            view_unconfirmed: false,
            step_now: Instant::now(),
            requested_mask: AtomicU32::new(0),
            fast_poll: false,
        }
    }

    /// Creates a car in which every signal is unknown (for tests).
    pub fn unknown() -> Self {
        let now = Instant::now();
        let mut car = Self::new();
        car.connected_since = Some(now);
        car.ignition = IgnitionState::On { since: now };
        car.step_now = now;
        car
    }

    /// Sets `signal` to `value` on this test car and returns `self` for chaining.
    ///
    /// Setting [`signal::IGNITION`] keeps the ignition state machine consistent (setting it to
    /// `false` clears all other signals). Non-finite `f32` values leave the signal unknown.
    pub fn with<T: Copy>(mut self, signal: Signal<T>, value: T) -> Self {
        if let Some(wrapped) = (signal.wrap)(value) {
            self.apply_test_ignition(signal.key, wrapped);
            if let Some(gate) = signal::validity_gate(signal.key) {
                self.entries
                    .insert(SignalKey::Sensor(gate.id), SignalValue::Bool(!gate.invalid_when));
            }
            self.entries.insert(signal.key, wrapped);
        }
        self
    }

    /// Records a sample of `signal` that arrived `ago` before the current step on this test car
    /// (also updating its current value) and returns `self` for chaining.
    pub fn with_arrival<T: Copy>(mut self, signal: Signal<T>, ago: Duration, value: T) -> Self {
        if let Some(wrapped) = (signal.wrap)(value) {
            self.apply_test_ignition(signal.key, wrapped);
            if let Some(gate) = signal::validity_gate(signal.key) {
                self.entries
                    .insert(SignalKey::Sensor(gate.id), SignalValue::Bool(!gate.invalid_when));
            }
            self.entries.insert(signal.key, wrapped);
            self.push_arrival_entry(
                signal.key,
                Arrival { time: ArrivalTime::FixedAge(ago), value: wrapped },
            );
        }
        self
    }

    fn apply_test_ignition(&mut self, key: SignalKey, value: SignalValue) {
        if key != IGNITION.key {
            return;
        }
        match value {
            SignalValue::Bool(false) => self.set_ignition(IgnitionState::Off),
            SignalValue::Bool(true) if !matches!(self.ignition, IgnitionState::On { .. }) => {
                self.set_ignition(IgnitionState::On { since: self.step_now });
            }
            _ => {}
        }
    }

    fn record_requested(&self, bit: u32) {
        self.requested_mask.fetch_or(bit, Ordering::Relaxed);
    }

    /// Returns the `SensorFramework` signal IDs requested by the app so far (never accelerometer
    /// axes).
    #[allow(dead_code)]
    pub(crate) fn requested_sensor_ids(&self) -> Vec<i32> {
        signal::sensor_ids_from_mask(self.requested_mask.load(Ordering::Relaxed))
    }

    /// Returns `true` if the app has requested `FORWARD_G` or `SIDEWAYS_G`.
    #[allow(dead_code)]
    pub(crate) fn needs_accelerometer(&self) -> bool {
        self.requested_mask.load(Ordering::Relaxed) & signal::ACCEL_MASK != 0
    }

    /// Sets the reference monotonic time used by [`Car::arrivals`] for the current step.
    #[allow(dead_code)]
    pub(crate) fn set_step_time(&mut self, now: Instant) {
        self.step_now = now;
    }

    /// Enables ~1 s `SensorFramework` polling (used by windowed apps while their window is open).
    #[allow(dead_code)]
    pub(crate) fn set_fast_poll(&mut self, fast: bool) {
        self.fast_poll = fast;
    }

    pub(crate) fn wants_fast_poll(&self) -> bool {
        self.fast_poll
    }

    /// Clears arrivals buffered since the previous step.
    #[allow(dead_code)]
    pub(crate) fn clear_arrivals(&mut self) {
        self.arrivals.clear();
    }

    /// Returns `true` when connected to `SensorFramework`.
    pub(crate) fn is_connected(&self) -> bool {
        self.connected_since.is_some()
    }

    fn can_read(&self, key: SignalKey) -> bool {
        if !self.is_connected() {
            return false;
        }
        if key != IGNITION.key && !matches!(self.ignition, IgnitionState::On { .. }) {
            return false;
        }
        if let Some(gate) = signal::validity_gate(key)
            && self.entries.get(&SignalKey::Sensor(gate.id))
                != Some(&SignalValue::Bool(!gate.invalid_when))
        {
            return false;
        }
        true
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
        self.record_requested(signal.bit);
        if !self.can_read(signal.key) {
            return None;
        }
        let &value = self.entries.get(&signal.key)?;
        (signal.extract)(value)
    }

    /// Each value that has come since the step before, with how long ago it came. For measuring:
    /// [`Car::get`] only knows the last one.
    pub fn arrivals<T: Copy>(&self, signal: Signal<T>) -> impl Iterator<Item = (Duration, T)> {
        self.record_requested(signal.bit);
        let step_now = self.step_now;
        let list = self.can_read(signal.key).then(|| self.arrivals.get(&signal.key)).flatten();
        list.into_iter().flatten().filter_map(move |a| {
            let value = (signal.extract)(a.value)?;
            let age = match a.time {
                ArrivalTime::Live(at) => step_now.saturating_duration_since(at),
                ArrivalTime::FixedAge(age) => age,
            };
            Some((age, value))
        })
    }

    #[allow(dead_code)]
    pub(crate) fn is_ignition_on(&self) -> bool {
        matches!(self.ignition, IgnitionState::On { .. })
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
        self.set_ignition(IgnitionState::Unknown);
    }

    fn set_ignition(&mut self, state: IgnitionState) {
        self.ignition = state;
        self.entries.clear();
        self.arrivals.clear();
        self.view_unconfirmed = false;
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
        let key = SignalKey::Sensor(signal_id);
        self.entries.remove(&key);
        self.arrivals.remove(&key);
        self.min_fresh_at.insert(signal_id, now);
    }

    fn push_arrival_entry(&mut self, key: SignalKey, entry: Arrival) {
        let list = self.arrivals.entry(key).or_default();
        if list.len() >= MAX_ARRIVALS_PER_SIGNAL {
            list.pop_front();
        }
        list.push_back(entry);
    }

    fn record_value(&mut self, key: SignalKey, value: SignalValue, now: Instant) {
        self.entries.insert(key, value);
        self.push_arrival_entry(key, Arrival { time: ArrivalTime::Live(now), value });
    }

    /// Updates a local (non-`SensorFramework`) signal such as [`signal::FORWARD_G`] or
    /// [`signal::SIDEWAYS_G`], or clears it when `value` is `None`.
    #[allow(dead_code)]
    pub(crate) fn apply_local<T: Copy>(
        &mut self,
        signal: Signal<T>,
        value: Option<T>,
        now: Instant,
    ) {
        if !self.is_connected() || !self.is_ignition_on() {
            self.entries.remove(&signal.key);
            return;
        }
        match value.and_then(signal.wrap) {
            Some(wrapped) => self.record_value(signal.key, wrapped, now),
            None => {
                self.entries.remove(&signal.key);
            }
        }
    }

    pub(crate) fn apply_signal(&mut self, id: i32, data: &[u8], source: ValueSource, now: Instant) {
        let key = SignalKey::Sensor(id);
        if key == IGNITION.key {
            match signal::decode_sensor(id, data) {
                Some(val @ SignalValue::Bool(false)) => {
                    // 0 counts when reported as a change, or when still 0 five seconds after
                    // connecting; a read 0 never overrides a known state before that.
                    let confirmed = source == ValueSource::Push
                        || self
                            .connected_since
                            .is_some_and(|c| now.saturating_duration_since(c) >= NEW_READ_DELAY);
                    if confirmed {
                        self.set_ignition(IgnitionState::Off);
                        self.record_value(key, val, now);
                    }
                    return;
                }
                Some(val @ SignalValue::Bool(true)) => {
                    if !matches!(self.ignition, IgnitionState::On { .. }) {
                        self.set_ignition(IgnitionState::On { since: now });
                    }
                    self.record_value(key, val, now);
                    return;
                }
                _ => {
                    self.set_ignition(IgnitionState::Unknown);
                    return;
                }
            }
        }

        let Some(value) = signal::decode_sensor(id, data) else {
            self.entries.remove(&key);
            return;
        };

        let Some(floor) = self.fresh_since(id) else {
            return;
        };
        let immediate_inhibit =
            signal::is_active_high_inhibit(id) && value == SignalValue::Bool(true);
        let new = is_new(source, now, floor);
        if id == CLUSTER_DISPLAY_MODE_ID {
            // An old view does no harm until the change comes, but without one the navigation's
            // map would cover the app for five seconds at every start.
            if !new && self.entries.contains_key(&key) && !self.view_unconfirmed {
                return;
            }
            self.view_unconfirmed = !new;
        } else if !immediate_inhibit && !new {
            return;
        }

        self.record_value(key, value, now);
    }

    pub(crate) fn next_poll_read_at(&self, signal_id: i32) -> Option<Instant> {
        let since = self.fresh_since(signal_id)?;
        let is_view = signal_id == CLUSTER_DISPLAY_MODE_ID;
        match self.entries.contains_key(&SignalKey::Sensor(signal_id)) {
            false if is_view => Some(since),
            true if !(is_view && self.view_unconfirmed) => None,
            _ => Some(since + NEW_READ_DELAY),
        }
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
    use crate::signal::{FORWARD_G, SPEED_KMH, STOP_START, StopStart};

    #[test]
    fn unknown_and_with_helpers_work_and_keep_ignition_consistent() {
        let empty = Car::unknown();
        assert_eq!(empty.get(STOP_START), None);
        assert_eq!(empty.arrivals(SPEED_KMH).count(), 0);

        let car = Car::unknown().with(STOP_START, StopStart::Off).with(SPEED_KMH, 83.4);
        assert_eq!(car.get(STOP_START), Some(StopStart::Off));
        assert_eq!(car.get(SPEED_KMH), Some(83.4));

        // Non-finite f32 is ignored rather than stored.
        let nan_car = Car::unknown().with(SPEED_KMH, f32::NAN);
        assert_eq!(nan_car.get(SPEED_KMH), None);

        // Setting IGNITION to false updates the ignition state and clears other signals.
        let off = car.with(IGNITION, false);
        assert!(off.is_ignition_off());
        assert_eq!(off.get(IGNITION), Some(false));
        assert_eq!(off.get(SPEED_KMH), None);
        assert_eq!(off.get(STOP_START), None);
    }

    #[test]
    fn with_arrival_and_live_arrivals_report_ages_and_clear_between_steps() {
        let car = Car::unknown()
            .with_arrival(SPEED_KMH, Duration::from_millis(25), 95.0)
            .with_arrival(SPEED_KMH, Duration::from_millis(8), 101.2);
        let got: Vec<(Duration, f32)> = car.arrivals(SPEED_KMH).collect();
        assert_eq!(got, vec![(Duration::from_millis(25), 95.0), (Duration::from_millis(8), 101.2)]);
        assert_eq!(car.get(SPEED_KMH), Some(101.2));

        // Live arrivals compute age against step_now and clear on clear_arrivals().
        let t0 = Instant::now();
        let mut live = Car::new();
        live.on_connected(t0);
        live.apply_signal(IGNITION.sensor_id().unwrap(), &[1], ValueSource::Read, t0);
        live.apply_signal(crate::signal::SPEED_VALID_ID, &[1], ValueSource::Push, t0);
        live.apply_signal(
            SPEED_KMH.sensor_id().unwrap(),
            &5000u16.to_be_bytes(),
            ValueSource::Push,
            t0 + Duration::from_millis(10),
        );
        live.apply_signal(
            SPEED_KMH.sensor_id().unwrap(),
            &5250u16.to_be_bytes(),
            ValueSource::Push,
            t0 + Duration::from_millis(25),
        );
        live.set_step_time(t0 + Duration::from_millis(33));
        let samples: Vec<_> = live.arrivals(SPEED_KMH).collect();
        assert_eq!(
            samples,
            vec![(Duration::from_millis(23), 50.0), (Duration::from_millis(8), 52.5)]
        );

        live.clear_arrivals();
        assert_eq!(live.arrivals(SPEED_KMH).count(), 0);
        assert_eq!(live.get(SPEED_KMH), Some(52.5));
    }

    #[test]
    fn arrivals_cap_evicts_oldest_samples_on_burst() {
        let mut car = Car::unknown();
        let total = MAX_ARRIVALS_PER_SIGNAL + 10;
        for i in 0..total {
            car = car.with_arrival(SPEED_KMH, Duration::from_millis(i as u64), i as f32);
        }
        let samples: Vec<_> = car.arrivals(SPEED_KMH).collect();
        assert_eq!(samples.len(), MAX_ARRIVALS_PER_SIGNAL);
        assert_eq!(samples.first(), Some(&(Duration::from_millis(10), 10.0)));
        assert_eq!(
            samples.last(),
            Some(&(Duration::from_millis((total - 1) as u64), (total - 1) as f32))
        );
    }

    #[test]
    fn get_and_arrivals_track_sensor_and_accelerometer_subscriptions_separately() {
        let car = Car::unknown();
        assert!(!car.needs_accelerometer());
        let _ = car.get(SPEED_KMH);
        assert!(!car.needs_accelerometer());
        assert_eq!(
            car.requested_sensor_ids(),
            vec![SPEED_KMH.sensor_id().unwrap(), signal::SPEED_VALID_ID]
        );

        let _ = car.arrivals(FORWARD_G).count();
        assert!(car.needs_accelerometer());
        // Accelerometer axes never appear in SensorFramework subscription IDs.
        assert_eq!(
            car.requested_sensor_ids(),
            vec![SPEED_KMH.sensor_id().unwrap(), signal::SPEED_VALID_ID]
        );
    }

    #[test]
    fn car_validity_and_inhibit_bits_hide_speed_consumption_trip_and_range() {
        use crate::signal::{
            CONSO_INHIBIT_ID, CONSUMPTION_ID, CONSUMPTION_L_PER_100KM, RANGE_INHIBIT_ID, RANGE_KM,
            RANGE_KM_ID, SPEED_KMH_ID, SPEED_VALID_ID, TRIP_CONSUMPTION_ID,
            TRIP_CONSUMPTION_L_PER_100KM,
        };

        let t0 = Instant::now();
        let mut car = Car::new();
        car.on_connected(t0);
        car.apply_signal(signal::IGNITION_ID, &[1], ValueSource::Read, t0);

        // Speed valid bit (294): 0 = invalid hides speed even when 293 pushes 0.
        car.apply_signal(SPEED_KMH_ID, &[0, 0], ValueSource::Push, t0);
        car.apply_signal(SPEED_VALID_ID, &[0], ValueSource::Push, t0);
        assert_eq!(car.get(SPEED_KMH), None);
        assert_eq!(car.arrivals(SPEED_KMH).count(), 0);
        car.apply_signal(SPEED_VALID_ID, &[1], ValueSource::Push, t0);
        assert_eq!(car.get(SPEED_KMH), Some(0.0));

        // Consumption inhibit (593 = 1) counts immediately even from Read and covers BOTH
        // instant consumption (595) and trip average consumption (651).
        car.apply_signal(CONSO_INHIBIT_ID, &[1], ValueSource::Read, t0);
        car.apply_signal(CONSUMPTION_ID, &[0, 0], ValueSource::Push, t0);
        car.apply_signal(TRIP_CONSUMPTION_ID, &[0, 0], ValueSource::Push, t0);
        assert_eq!(car.get(CONSUMPTION_L_PER_100KM), None);
        assert_eq!(car.get(TRIP_CONSUMPTION_L_PER_100KM), None);

        car.apply_signal(CONSO_INHIBIT_ID, &[0], ValueSource::Push, t0);
        assert_eq!(car.get(CONSUMPTION_L_PER_100KM), Some(0.0));
        assert_eq!(car.get(TRIP_CONSUMPTION_L_PER_100KM), Some(0.0));

        // Range inhibit (594 = 1) hides RANGE_KM even when 596 sends 0.
        car.apply_signal(RANGE_INHIBIT_ID, &[1], ValueSource::Read, t0);
        car.apply_signal(RANGE_KM_ID, &[0, 0], ValueSource::Push, t0);
        assert_eq!(car.get(RANGE_KM), None);
        car.apply_signal(RANGE_INHIBIT_ID, &[0], ValueSource::Push, t0);
        assert_eq!(car.get(RANGE_KM), Some(0.0));
    }

    #[test]
    fn cached_ignition_zero_then_one_does_not_stop_and_read_zero_never_overrides_early() {
        let ign_id = IGNITION.sensor_id().unwrap();
        let t0 = Instant::now();
        let mut car = Car::new();
        car.on_connected(t0);

        // Cached / read 0 of ignition before 5 s -> Unknown (NOT Off).
        car.apply_signal(ign_id, &[0], ValueSource::Read, t0);
        assert!(car.is_ignition_unknown());
        assert!(!car.is_ignition_off());
        assert_eq!(car.get(IGNITION), None);

        // Contact (1) counts at once from any source.
        car.apply_signal(ign_id, &[1], ValueSource::Read, t0 + Duration::from_secs(1));
        assert_eq!(car.get(IGNITION), Some(true));

        // A stale read 0 before 5 s must not override a known On state.
        car.apply_signal(ign_id, &[0], ValueSource::Read, t0 + Duration::from_secs(2));
        assert_eq!(car.get(IGNITION), Some(true));

        // A pushed 0 immediately counts as Off.
        car.apply_signal(ign_id, &[0], ValueSource::Push, t0 + Duration::from_secs(3));
        assert!(car.is_ignition_off());
        assert_eq!(car.get(IGNITION), Some(false));
    }

    #[test]
    fn ignition_zero_for_five_seconds_becomes_off() {
        let ign_id = IGNITION.sensor_id().unwrap();
        let t0 = Instant::now();
        let mut car = Car::new();
        car.on_connected(t0);

        car.apply_signal(ign_id, &[0], ValueSource::Read, t0);
        car.apply_signal(ign_id, &[0], ValueSource::Read, t0 + Duration::from_secs(4));
        assert!(car.is_ignition_unknown());
        assert_eq!(car.get(IGNITION), None);

        car.apply_signal(ign_id, &[0], ValueSource::Read, t0 + Duration::from_secs(5));
        assert!(car.is_ignition_off());
        assert_eq!(car.get(IGNITION), Some(false));
    }

    #[test]
    fn signals_stay_unknown_until_ignition_is_confirmed_on_and_reset_on_disconnect() {
        let ign_id = IGNITION.sensor_id().unwrap();
        let stt_id = STOP_START.sensor_id().unwrap();
        let t0 = Instant::now();
        let mut car = Car::new();
        car.on_connected(t0);

        car.apply_signal(stt_id, &[0], ValueSource::Read, t0);
        assert_eq!(car.get(STOP_START), None);

        car.apply_signal(ign_id, &[1], ValueSource::Read, t0);
        car.apply_signal(stt_id, &[0], ValueSource::Push, t0);
        assert_eq!(car.get(STOP_START), Some(StopStart::On));

        car.apply_signal(stt_id, &[3], ValueSource::Push, t0);
        assert_eq!(car.get(STOP_START), None);
        assert!(car.next_poll_read_at(stt_id).is_some());

        car.on_disconnected();
        assert_eq!(car.get(STOP_START), None);

        let t_rec = t0 + Duration::from_secs(10);
        car.on_connected(t_rec);
        car.apply_signal(ign_id, &[1], ValueSource::Read, t_rec);
        car.apply_signal(stt_id, &[0], ValueSource::Read, t_rec + Duration::from_secs(4));
        assert_eq!(car.get(STOP_START), None);
        car.apply_signal(stt_id, &[0], ValueSource::Read, t_rec + Duration::from_secs(5));
        assert_eq!(car.get(STOP_START), Some(StopStart::On));
    }

    #[test]
    fn the_remembered_view_counts_at_once_until_a_change_or_a_later_read_corrects_it() {
        use crate::signal::{CLUSTER_DISPLAY_MODE, IGNITION_ID, STOP_START_ID};

        let t0 = Instant::now();
        let early = t0 + Duration::from_millis(100);
        let mut car = Car::new();
        car.on_connected(t0);
        car.apply_signal(CLUSTER_DISPLAY_MODE_ID, &[1], ValueSource::Read, t0);
        assert_eq!(car.get(CLUSTER_DISPLAY_MODE), None, "ignition unknown");

        car.apply_signal(IGNITION_ID, &[1], ValueSource::Read, t0);
        car.apply_signal(CLUSTER_DISPLAY_MODE_ID, &[1], ValueSource::Read, early);
        car.apply_signal(STOP_START_ID, &[0], ValueSource::Read, early);
        assert_eq!(car.get(CLUSTER_DISPLAY_MODE), Some(1));
        assert_eq!(car.get(STOP_START), None, "all others wait");

        // Without a change, it is read again once the memory is current.
        let due = t0 + NEW_READ_DELAY;
        assert_eq!(car.next_poll_read_at(CLUSTER_DISPLAY_MODE_ID), Some(due));
        car.apply_signal(CLUSTER_DISPLAY_MODE_ID, &[3], ValueSource::Read, due);
        assert_eq!(car.get(CLUSTER_DISPLAY_MODE), Some(3));
        assert_eq!(car.next_poll_read_at(CLUSTER_DISPLAY_MODE_ID), None);

        // After the next ignition on, a memory from before counts until the change comes.
        let on = t0 + Duration::from_secs(60);
        car.apply_signal(IGNITION_ID, &[0], ValueSource::Push, on - Duration::from_secs(30));
        assert_eq!(car.get(CLUSTER_DISPLAY_MODE), None);
        car.apply_signal(IGNITION_ID, &[1], ValueSource::Push, on);
        assert_eq!(car.next_poll_read_at(CLUSTER_DISPLAY_MODE_ID), Some(on), "read at once");
        car.apply_signal(CLUSTER_DISPLAY_MODE_ID, &[3], ValueSource::Read, on);
        assert_eq!(car.get(CLUSTER_DISPLAY_MODE), Some(3));
        car.apply_signal(CLUSTER_DISPLAY_MODE_ID, &[2], ValueSource::Push, on);
        assert_eq!(car.next_poll_read_at(CLUSTER_DISPLAY_MODE_ID), None);
        car.apply_signal(CLUSTER_DISPLAY_MODE_ID, &[3], ValueSource::Read, on);
        assert_eq!(car.get(CLUSTER_DISPLAY_MODE), Some(2), "a late answer changes nothing");
    }

    #[test]
    fn gated_signal_is_unknown_when_validity_flag_is_missing() {
        use crate::signal::{SPEED_KMH, SPEED_KMH_ID, SPEED_VALID_ID};

        let ign_id = IGNITION.sensor_id().unwrap();
        let t0 = Instant::now();
        let mut car = Car::new();
        car.on_connected(t0);
        car.apply_signal(ign_id, &[1], ValueSource::Push, t0);

        // SPEED_KMH arrives without SPEED_VALID ever being seen -> MUST remain unknown (None).
        car.apply_signal(SPEED_KMH_ID, &[0x00, 0x00], ValueSource::Push, t0);
        assert_eq!(car.get(SPEED_KMH), None);

        // SPEED_VALID = 0 (invalid) -> still unknown.
        car.apply_signal(SPEED_VALID_ID, &[0], ValueSource::Push, t0);
        assert_eq!(car.get(SPEED_KMH), None);

        // SPEED_VALID = 1 (valid) -> now known as 0.0 km/h.
        car.apply_signal(SPEED_VALID_ID, &[1], ValueSource::Push, t0);
        assert_eq!(car.get(SPEED_KMH), Some(0.0));
    }
}
