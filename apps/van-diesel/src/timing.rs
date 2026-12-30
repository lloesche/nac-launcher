//! Acceleration sprint timers (0–100 km/h and 80–120 km/h) driven by `Car::arrivals()`.

use std::time::Duration;

use nac_app::{Car, signal};

const STANDSTILL_KMH: f32 = 0.0;
const SPRINT_80_KMH: f32 = 80.0;
const SPRINT_100_KMH: f32 = 100.0;
const SPRINT_120_KMH: f32 = 120.0;

/// Maximum time a previously reported speed is assumed to have been ramping before the next
/// change arrives. `SensorFramework` only reports changes, so a value held for seconds stayed
/// constant until just before the new reading.
const MAX_HOLD_SECS: f64 = 0.1;

/// Maximum duration of a sprint before it ends without a result (keeps normal city driving from
/// counting up indefinitely and bounds displayed times to `<= 30.00 s`).
const MAX_SPRINT_SECS: f64 = 30.0;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Sprint {
    active_start: Option<f64>,
    last_result: Option<f64>,
}

impl Sprint {
    fn display_seconds(&self, clock_s: f64) -> Option<f32> {
        match self.active_start {
            Some(start) => Some((clock_s - start).max(0.0) as f32),
            None => self.last_result.map(|s| s as f32),
        }
    }

    fn abort(&mut self) {
        self.active_start = None;
    }

    fn expire_if_over(&mut self, now_s: f64) {
        if self.active_start.is_some_and(|start| now_s - start > MAX_SPRINT_SECS) {
            self.active_start = None;
        }
    }

    fn finish(&mut self, end_s: f64) {
        if let Some(start) = self.active_start.take() {
            let duration = (end_s - start).max(0.0);
            if duration <= MAX_SPRINT_SECS {
                self.last_result = Some(duration);
            }
        }
    }
}

/// Pure state machine for the 0–100 km/h and 80–120 km/h acceleration timers.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Timers {
    clock_s: f64,
    last_speed: Option<(f64, f32)>,
    zero_to_hundred: Sprint,
    eighty_to_one_twenty: Sprint,
}

impl Timers {
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn update(&mut self, car: &Car, elapsed: Duration) {
        self.clock_s += elapsed.as_secs_f64();

        let current = car.get(signal::SPEED_KMH);
        let mut saw_arrival = false;
        for (age, speed) in car.arrivals(signal::SPEED_KMH) {
            saw_arrival = true;
            self.feed_sample(self.clock_s - age.as_secs_f64(), speed);
        }

        match current {
            None => self.on_missing_speed(),
            Some(speed) if !saw_arrival && self.last_speed.is_none() => {
                self.feed_sample(self.clock_s, speed);
            }
            Some(_) => {}
        }

        self.zero_to_hundred.expire_if_over(self.clock_s);
        self.eighty_to_one_twenty.expire_if_over(self.clock_s);
    }

    fn on_missing_speed(&mut self) {
        self.zero_to_hundred.abort();
        self.eighty_to_one_twenty.abort();
        self.last_speed = None;
    }

    fn feed_sample(&mut self, t: f64, speed: f32) {
        // Cap the previous sample's age so a value held constant for seconds does not get
        // interpolated as if it had been ramping across the whole quiet gap.
        let prev = self.last_speed.map(|(pt, pv)| (pt.max(t - MAX_HOLD_SECS), pv));

        // 0–100 km/h: from the last moment at standstill until 100 km/h.
        if speed <= STANDSTILL_KMH {
            self.zero_to_hundred.abort();
        } else if let Some((pt, pv)) = prev {
            if self.zero_to_hundred.active_start.is_none() && pv <= STANDSTILL_KMH {
                self.zero_to_hundred.active_start = Some(pt.min(t));
            }
            if self.zero_to_hundred.active_start.is_some() && speed >= SPRINT_100_KMH {
                let end_t = interpolate_crossing(pt, pv, t, speed, SPRINT_100_KMH);
                self.zero_to_hundred.finish(end_t);
            }
        }

        // 80–120 km/h: from passing 80 upwards until 120 km/h.
        if speed < SPRINT_80_KMH {
            self.eighty_to_one_twenty.abort();
        } else if let Some((pt, pv)) = prev {
            if self.eighty_to_one_twenty.active_start.is_none() && pv < SPRINT_80_KMH {
                let start_t = interpolate_crossing(pt, pv, t, speed, SPRINT_80_KMH);
                self.eighty_to_one_twenty.active_start = Some(start_t);
            }
            if self.eighty_to_one_twenty.active_start.is_some() && speed >= SPRINT_120_KMH {
                let end_t = interpolate_crossing(pt, pv, t, speed, SPRINT_120_KMH);
                self.eighty_to_one_twenty.finish(end_t);
            }
        }

        self.last_speed = Some((t, speed));
    }

    pub(crate) fn zero_to_hundred_s(&self) -> Option<f32> {
        self.zero_to_hundred.display_seconds(self.clock_s)
    }

    pub(crate) fn eighty_to_one_twenty_s(&self) -> Option<f32> {
        self.eighty_to_one_twenty.display_seconds(self.clock_s)
    }
}

fn interpolate_crossing(t0: f64, v0: f32, t1: f64, v1: f32, target: f32) -> f64 {
    let dv = f64::from(v1) - f64::from(v0);
    if dv.abs() < 1e-9 || t1 <= t0 {
        return t1;
    }
    let frac = ((f64::from(target) - f64::from(v0)) / dv).clamp(0.0, 1.0);
    t0 + frac * (t1 - t0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// Feeds linearly interpolated speed arrivals every `step_ms` from `v0` to `v1` over `total_ms`.
    fn ramp_speed(timers: &mut Timers, v0: f32, v1: f32, total_ms: u64, step_ms: u64) {
        let steps = (total_ms / step_ms).max(1);
        for i in 1..=steps {
            let frac = i as f32 / steps as f32;
            let v = v0 + (v1 - v0) * frac;
            timers.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), v), ms(step_ms));
        }
    }

    #[test]
    fn zero_to_hundred_starts_at_last_standstill_interpolates_crossing_and_holds_result() {
        let mut timers = Timers::default();

        // Standing still for 5 s without new arrivals: prev age is capped at 0.1 s on launch.
        timers.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), 0.0), ms(0));
        timers.update(&Car::unknown().with(signal::SPEED_KMH, 0.0), Duration::from_secs(5));
        assert_eq!(timers.zero_to_hundred_s(), None);

        // Launch at t = 5.1 s: prev (0.0) is capped at t = 5.0 s, so running time is 0.1 s.
        timers.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), 5.0), ms(100));
        let running = timers.zero_to_hundred_s().unwrap();
        assert!((running - 0.1).abs() < 1e-4, "expected 0.1s, got {running}");

        // Ramp to 95 km/h over 10.8 s (t = 15.9 s), then 105 km/h at t = 16.0 s -> crosses 100 at 15.95 s.
        ramp_speed(&mut timers, 5.0, 95.0, 10_800, 100);
        timers.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), 105.0), ms(100));
        let done = timers.zero_to_hundred_s().unwrap();
        assert!((done - 10.95).abs() < 1e-3, "expected 10.95s, got {done}");

        // Result stays while continuing to drive and after stopping again.
        timers.update(&Car::unknown().with(signal::SPEED_KMH, 120.0), Duration::from_secs(3));
        assert!((timers.zero_to_hundred_s().unwrap() - 10.95).abs() < 1e-3);
        timers.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), 0.0), ms(100));
        assert!((timers.zero_to_hundred_s().unwrap() - 10.95).abs() < 1e-3);
    }

    #[test]
    fn held_speed_does_not_interpolate_across_long_quiet_gap() {
        let mut timers = Timers::default();

        // Hold 79.5 km/h for 10 s without changes, then accelerate to 80.5 km/h.
        // Without the 0.1 s hold cap, the crossing would be placed 5 s in the past.
        timers.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), 79.5), ms(0));
        timers.update(
            &Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), 80.5),
            Duration::from_secs(10),
        );
        // Capped prev is (9.9, 79.5) -> crossing at 9.95 s -> running time at 10.0 s is 0.05 s.
        let running = timers.eighty_to_one_twenty_s().unwrap();
        assert!((running - 0.05).abs() < 1e-4, "expected 0.05s, got {running}");
    }

    #[test]
    fn eighty_to_one_twenty_interpolates_both_crossings_using_arrivals() {
        let mut timers = Timers::default();

        // Two arrivals in one step cross 80 km/h: 75 at age 30ms, 85 at age 10ms -> crosses at age 20ms.
        let step1 = Car::unknown().with_arrival(signal::SPEED_KMH, ms(30), 75.0).with_arrival(
            signal::SPEED_KMH,
            ms(10),
            85.0,
        );
        timers.update(&step1, ms(50)); // clock = 0.050s, start = 0.030s
        let running = timers.eighty_to_one_twenty_s().unwrap();
        assert!((running - 0.020).abs() < 1e-4, "expected 0.020s, got {running}");

        // Ramp smoothly to 115 km/h over 8.6 s, then cross 120 between 115 (age 20ms) and 125 (age 0ms).
        ramp_speed(&mut timers, 85.0, 115.0, 8_600, 100); // clock = 8.650s
        let step2 = Car::unknown().with_arrival(signal::SPEED_KMH, ms(20), 115.0).with_arrival(
            signal::SPEED_KMH,
            ms(0),
            125.0,
        );
        timers.update(&step2, ms(50)); // clock = 8.700s, crossing at 8.690s
        let done = timers.eighty_to_one_twenty_s().unwrap();
        assert!((done - 8.660).abs() < 1e-3, "expected 8.660s, got {done}");
    }

    #[test]
    fn quiet_ticks_between_arrivals_do_not_bias_crossing_interpolation() {
        let mut timers = Timers::default();

        // CAN speed arrives at t = 0.000 s (75 km/h), two quiet 33 ms ticks pass, then 85 km/h at 0.100 s.
        timers.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), 75.0), ms(0));
        timers.update(&Car::unknown().with(signal::SPEED_KMH, 75.0), ms(33));
        timers.update(&Car::unknown().with(signal::SPEED_KMH, 75.0), ms(33));
        timers.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), 85.0), ms(34));
        let running = timers.eighty_to_one_twenty_s().unwrap();
        assert!((running - 0.050).abs() < 1e-4, "expected 0.050s, got {running}");
    }

    #[test]
    fn runs_over_thirty_seconds_expire_without_result_and_keep_previous_result() {
        let mut timers = Timers::default();

        // Complete a 0-100 run in 10.0 s first.
        timers.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), 0.0), ms(0));
        ramp_speed(&mut timers, 0.0, 100.0, 10_000, 100);
        assert!((timers.zero_to_hundred_s().unwrap() - 10.0).abs() < 1e-3);

        // Stop and start a slow city drive (never reaches 100 within 30 s).
        timers.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), 0.0), ms(100));
        timers.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), 20.0), ms(100));
        assert!((timers.zero_to_hundred_s().unwrap() - 0.1).abs() < 1e-4);

        // At 29.9 s it is still running.
        timers.update(&Car::unknown().with(signal::SPEED_KMH, 50.0), ms(29_800));
        assert!((timers.zero_to_hundred_s().unwrap() - 29.9).abs() < 1e-3);

        // Past 30.0 s it expires without a result and shows the previous 10.0 s result again.
        timers.update(&Car::unknown().with(signal::SPEED_KMH, 50.0), ms(200));
        assert!((timers.zero_to_hundred_s().unwrap() - 10.0).abs() < 1e-3);

        // Same for 80-120 with no prior result: expires back to None.
        timers.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), 75.0), ms(100));
        timers.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), 85.0), ms(100));
        assert!(timers.eighty_to_one_twenty_s().is_some());
        timers.update(&Car::unknown().with(signal::SPEED_KMH, 90.0), Duration::from_secs(31));
        assert_eq!(timers.eighty_to_one_twenty_s(), None);
    }

    #[test]
    fn falling_below_80_standing_still_and_missing_speed_abort_runs_without_result() {
        let mut timers = Timers::default();

        // Start 0-100, then brake back to standstill before 100 -> aborted without result.
        timers.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), 0.0), ms(0));
        timers.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), 40.0), ms(100));
        assert!(timers.zero_to_hundred_s().is_some());
        timers.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), 0.0), ms(100));
        assert_eq!(timers.zero_to_hundred_s(), None);

        // Start 80-120, then fall below 80 -> aborted without result.
        timers.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), 75.0), ms(100));
        timers.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), 85.0), ms(100));
        assert!(timers.eighty_to_one_twenty_s().is_some());
        timers.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), 79.5), ms(100));
        assert_eq!(timers.eighty_to_one_twenty_s(), None);

        // Start both 0-100 and 80-120, then speed goes missing -> both end without a result.
        timers.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), 0.0), ms(100));
        timers.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), 75.0), ms(100));
        timers.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), 85.0), ms(100));
        assert!(timers.zero_to_hundred_s().is_some());
        assert!(timers.eighty_to_one_twenty_s().is_some());

        timers.update(&Car::unknown(), ms(100));
        assert_eq!(timers.zero_to_hundred_s(), None);
        assert_eq!(timers.eighty_to_one_twenty_s(), None);
    }

    #[test]
    fn eighty_to_one_twenty_requires_upward_crossing_and_resets_on_reset() {
        let mut timers = Timers::default();

        // Starting already above 80 km/h does not start an 80-120 run.
        timers.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), 90.0), ms(0));
        timers.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), 125.0), ms(100));
        assert_eq!(timers.eighty_to_one_twenty_s(), None);

        // Drop below 80, then cross 80..120 in a single 60 ms step (70 -> 130): 40 ms span.
        timers.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), 70.0), ms(100));
        timers.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), 130.0), ms(60));
        let span = timers.eighty_to_one_twenty_s().unwrap();
        assert!((span - 0.040).abs() < 1e-4, "expected 0.040s, got {span}");

        timers.reset();
        assert_eq!(timers.zero_to_hundred_s(), None);
        assert_eq!(timers.eighty_to_one_twenty_s(), None);
    }
}
