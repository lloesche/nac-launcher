//! Pure eco-driving calculations: 5-second peak horizontal acceleration, gentleness mapping,
//! trip score accumulation, and coasting detection.

use std::collections::VecDeque;
use std::time::Duration;

use nac_app::{Car, signal};

/// Sliding window for instantaneous gentleness (largest horizontal acceleration in the last 5 s).
const ACCEL_WINDOW: Duration = Duration::from_secs(5);

/// Horizontal acceleration at or below which gentleness is 100.
const GENTLE_CEIL_G: f32 = 0.10;

/// Horizontal acceleration at or above which gentleness is 0.
const FIRM_FLOOR_G: f32 = 0.40;

/// Minimum speed (exclusive) for accumulating trip gentleness.
const TRIP_MIN_SPEED_KMH: f32 = 5.0;

/// Driving duration required before the trip score is shown instead of `"--"`.
const TRIP_WARMUP: Duration = Duration::from_secs(60);

/// Minimum speed (exclusive) for the coasting indicator.
const COAST_MIN_SPEED_KMH: f32 = 20.0;

/// Defensive cap on entries retained in the 5-second window (~150 at 30 Hz).
const MAX_WINDOW_SAMPLES: usize = 512;

/// Display band for the gentleness gauge, ordered for direct array indexing in [`crate::draw`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum Band {
    /// 0–39: Firm (amber).
    Firm = 0,
    /// 40–69: Steady (blue).
    Steady = 1,
    /// 70–100: Gentle (mint).
    Gentle = 2,
}

impl Band {
    /// Classifies a gentleness score (`0..=100`) into its display band.
    pub(crate) fn from_gentleness(value: f32) -> Self {
        match value.clamp(0.0, 100.0).round() as u8 {
            0..=39 => Self::Firm,
            40..=69 => Self::Steady,
            _ => Self::Gentle,
        }
    }

    /// Driver-facing adjective shown beneath the leaf.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Firm => "Firm",
            Self::Steady => "Steady",
            Self::Gentle => "Gentle",
        }
    }
}

/// State of the bottom-row coasting indicator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CoastHint {
    /// Moving > 20 km/h with accelerator released and zero consumption.
    Active,
    /// At least one known signal proves the car is not coasting.
    Inactive,
    /// No known signal rules out coasting, and at least one required signal is unknown.
    Unknown,
}

/// Tracks the 5-second sliding peak horizontal acceleration and trip gentleness mean.
#[derive(Debug)]
pub(crate) struct EcoMeter {
    now: Duration,
    window: VecDeque<(Duration, f32)>,
    trip_gentleness_sum: f64,
    trip_driving: Duration,
}

impl EcoMeter {
    pub(crate) fn new() -> Self {
        Self {
            now: Duration::ZERO,
            window: VecDeque::new(),
            trip_gentleness_sum: 0.0,
            trip_driving: Duration::ZERO,
        }
    }

    /// Clears all trip and acceleration history (called on ignition on).
    pub(crate) fn reset(&mut self) {
        self.now = Duration::ZERO;
        self.window.clear();
        self.trip_gentleness_sum = 0.0;
        self.trip_driving = Duration::ZERO;
    }

    /// Advances the sliding window by `elapsed`, records the largest horizontal acceleration of
    /// this step, and accumulates trip gentleness when driving faster than 5 km/h.
    pub(crate) fn update(&mut self, car: &Car, elapsed: Duration) {
        self.now = self.now.saturating_add(elapsed);
        let cutoff = self.now.saturating_sub(ACCEL_WINDOW);
        while self.window.front().is_some_and(|&(at, _)| at < cutoff) {
            self.window.pop_front();
        }

        if let Some((fx, fy)) = car.get(signal::FORWARD_G).zip(car.get(signal::SIDEWAYS_G)) {
            let step_max = car
                .arrivals(signal::FORWARD_G)
                .zip(car.arrivals(signal::SIDEWAYS_G))
                .map(|((_, ax), (_, ay))| ax.hypot(ay))
                .fold(fx.hypot(fy), f32::max);
            if self.window.len() >= MAX_WINDOW_SAMPLES {
                self.window.pop_front();
            }
            self.window.push_back((self.now, step_max));
        } else {
            self.window.clear();
        }

        if !elapsed.is_zero()
            && car.get(signal::SPEED_KMH).is_some_and(|v| v > TRIP_MIN_SPEED_KMH)
            && let Some(gentleness) = self.gentleness_now()
        {
            self.trip_gentleness_sum += f64::from(gentleness) * elapsed.as_secs_f64();
            self.trip_driving = self.trip_driving.saturating_add(elapsed);
        }
    }

    /// Current instantaneous gentleness (`0.0..=100.0`) from the 5-second peak acceleration.
    pub(crate) fn gentleness_now(&self) -> Option<f32> {
        self.window.iter().map(|&(_, g)| g).reduce(f32::max).map(gentleness_from_accel)
    }

    /// Mean gentleness over driving time above 5 km/h, or `None` during the first minute.
    pub(crate) fn trip_score(&self) -> Option<f32> {
        (self.trip_driving >= TRIP_WARMUP)
            .then(|| (self.trip_gentleness_sum / self.trip_driving.as_secs_f64()) as f32)
    }
}

/// Maps horizontal acceleration in `g` to gentleness in `0.0..=100.0`:
/// `<= 0.10 g` -> `100`, `>= 0.40 g` -> `0`, linear in between.
pub(crate) fn gentleness_from_accel(accel_g: f32) -> f32 {
    if accel_g <= GENTLE_CEIL_G {
        100.0
    } else if accel_g >= FIRM_FLOOR_G {
        0.0
    } else {
        ((FIRM_FLOOR_G - accel_g) / (FIRM_FLOOR_G - GENTLE_CEIL_G)) * 100.0
    }
}

/// Number of arc segments (`0..=10`) lit for `gentleness`.
pub(crate) fn segments_lit(gentleness: f32) -> usize {
    (gentleness.clamp(0.0, 100.0) / 10.0).round() as usize
}

/// Evaluates whether the car is coasting (> 20 km/h, accelerator released, zero consumption).
///
/// Uses three-valued logic so standing at a traffic light or accelerating below ~30 km/h (where
/// PSA cars report unknown instantaneous consumption) leaves the hint clear instead of showing
/// `"--"`, while still showing `"--"` whenever unknown signals leave coasting undecided.
pub(crate) fn coast_hint(car: &Car) -> CoastHint {
    let speed = car.get(signal::SPEED_KMH);
    let accel = car.get(signal::ACCELERATOR_PERCENT);
    let consumption = car.get(signal::CONSUMPTION_L_PER_100KM);

    if speed.is_some_and(|v| v <= COAST_MIN_SPEED_KMH)
        || accel.is_some_and(|v| v > 0.0)
        || consumption.is_some_and(|v| v > 0.0)
    {
        return CoastHint::Inactive;
    }

    match (speed, accel, consumption) {
        (Some(_), Some(_), Some(_)) => CoastHint::Active,
        _ => CoastHint::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linear_gentleness_mapping_and_clamping() {
        assert_eq!(gentleness_from_accel(0.0), 100.0);
        assert_eq!(gentleness_from_accel(0.10), 100.0);
        assert!((gentleness_from_accel(0.16) - 80.0).abs() < 1e-4);
        assert!((gentleness_from_accel(0.25) - 50.0).abs() < 1e-4);
        assert_eq!(gentleness_from_accel(0.40), 0.0);
        assert_eq!(gentleness_from_accel(0.95), 0.0);
    }

    #[test]
    fn bands_and_segment_counts_follow_artwork_spec_including_rounding_boundaries() {
        assert_eq!(Band::from_gentleness(0.0), Band::Firm);
        assert_eq!(Band::from_gentleness(39.4), Band::Firm);
        assert_eq!(Band::from_gentleness(39.5), Band::Steady);
        assert_eq!(Band::from_gentleness(40.0), Band::Steady);
        assert_eq!(Band::from_gentleness(69.4), Band::Steady);
        assert_eq!(Band::from_gentleness(69.5), Band::Gentle);
        assert_eq!(Band::from_gentleness(70.0), Band::Gentle);
        assert_eq!(Band::from_gentleness(100.0), Band::Gentle);

        assert_eq!(segments_lit(0.0), 0);
        assert_eq!(segments_lit(4.9), 0);
        assert_eq!(segments_lit(5.0), 1);
        assert_eq!(segments_lit(80.0), 8);
        assert_eq!(segments_lit(94.9), 9);
        assert_eq!(segments_lit(95.0), 10);
        assert_eq!(segments_lit(100.0), 10);
    }

    #[test]
    fn sliding_window_tracks_five_second_peak_horizontal_acceleration_and_exact_expiry() {
        let mut meter = EcoMeter::new();

        // Braking (-0.30 g) + right turn (-0.40 g) -> hypot = 0.50 g -> gentleness 0.
        let spike = Car::unknown()
            .with_arrival(signal::FORWARD_G, Duration::from_millis(20), -0.30)
            .with_arrival(signal::SIDEWAYS_G, Duration::from_millis(20), -0.40)
            .with_arrival(signal::FORWARD_G, Duration::from_millis(5), 0.05)
            .with_arrival(signal::SIDEWAYS_G, Duration::from_millis(5), 0.0);
        meter.update(&spike, Duration::from_millis(33));
        assert_eq!(meter.gentleness_now(), Some(0.0));

        // 5.000 s later -> still inside the 5 s window.
        let calm = Car::unknown().with(signal::FORWARD_G, 0.05).with(signal::SIDEWAYS_G, 0.0);
        meter.update(&calm, Duration::from_secs(5));
        assert_eq!(meter.gentleness_now(), Some(0.0));

        // 1 ms later -> expired, gentleness recovers to 100.
        meter.update(&calm, Duration::from_millis(1));
        assert_eq!(meter.gentleness_now(), Some(100.0));
    }

    #[test]
    fn losing_accelerometer_clears_gentleness_to_unknown() {
        let mut meter = EcoMeter::new();
        let known = Car::unknown().with(signal::FORWARD_G, 0.10).with(signal::SIDEWAYS_G, 0.0);
        meter.update(&known, Duration::from_millis(33));
        assert_eq!(meter.gentleness_now(), Some(100.0));

        let missing = Car::unknown().with(signal::FORWARD_G, 0.10);
        meter.update(&missing, Duration::from_millis(33));
        assert_eq!(meter.gentleness_now(), None);
    }

    #[test]
    fn trip_score_averages_driving_above_five_kmh_after_first_minute_and_ignores_missing_accel() {
        let mut meter = EcoMeter::new();

        // Standing or crawling <= 5 km/h does not advance trip driving time.
        let slow = Car::unknown()
            .with(signal::SPEED_KMH, 5.0)
            .with(signal::FORWARD_G, 0.40)
            .with(signal::SIDEWAYS_G, 0.0);
        for _ in 0..90 {
            meter.update(&slow, Duration::from_secs(1));
        }
        assert_eq!(meter.trip_score(), None);

        // Driving > 5 km/h without accelerometer does not advance trip driving time.
        let no_accel = Car::unknown().with(signal::SPEED_KMH, 60.0);
        for _ in 0..90 {
            meter.update(&no_accel, Duration::from_secs(1));
        }
        assert_eq!(meter.trip_score(), None);

        // 30 s at 100 gentleness (0.05 g) -> still under 60 s, so None.
        let gentle = Car::unknown()
            .with(signal::SPEED_KMH, 60.0)
            .with(signal::FORWARD_G, 0.05)
            .with(signal::SIDEWAYS_G, 0.0);
        for _ in 0..30 {
            meter.update(&gentle, Duration::from_secs(1));
        }
        assert_eq!(meter.trip_score(), None);

        // 30 s at 50 gentleness (0.25 g) -> total 60 s driving, mean = 75.
        let steady = Car::unknown()
            .with(signal::SPEED_KMH, 60.0)
            .with(signal::FORWARD_G, 0.25)
            .with(signal::SIDEWAYS_G, 0.0);
        for _ in 0..30 {
            meter.update(&steady, Duration::from_secs(1));
        }
        let score = meter.trip_score().expect("score available after 60 s driving");
        assert!((score - 75.0).abs() < 0.01, "expected 75, got {score}");

        // Ignition on resets the trip score back to None.
        meter.reset();
        assert_eq!(meter.trip_score(), None);
        assert_eq!(meter.gentleness_now(), None);
    }

    #[test]
    fn subsecond_steps_reach_exact_sixty_second_warmup_without_float_drift() {
        let mut meter = EcoMeter::new();
        let gentle = Car::unknown()
            .with(signal::SPEED_KMH, 50.0)
            .with(signal::FORWARD_G, 0.05)
            .with(signal::SIDEWAYS_G, 0.0);
        for _ in 0..5_999 {
            meter.update(&gentle, Duration::from_millis(10));
        }
        assert_eq!(meter.trip_score(), None);
        meter.update(&gentle, Duration::from_millis(10));
        assert!((meter.trip_score().unwrap() - 100.0).abs() < 0.01);
    }

    #[test]
    fn coast_hint_uses_three_valued_logic_for_active_inactive_and_unknown() {
        let coasting = Car::unknown()
            .with(signal::SPEED_KMH, 20.1)
            .with(signal::ACCELERATOR_PERCENT, 0.0)
            .with(signal::CONSUMPTION_L_PER_100KM, 0.0);
        assert_eq!(coast_hint(&coasting), CoastHint::Active);

        // Known falsifying signals -> Inactive even when another signal is unknown (e.g. PSA
        // consumption is unknown below ~30 km/h).
        let traffic_light =
            Car::unknown().with(signal::SPEED_KMH, 0.0).with(signal::ACCELERATOR_PERCENT, 0.0);
        assert_eq!(coast_hint(&traffic_light), CoastHint::Inactive);

        let low_speed_accel =
            Car::unknown().with(signal::SPEED_KMH, 25.0).with(signal::ACCELERATOR_PERCENT, 40.0);
        assert_eq!(coast_hint(&low_speed_accel), CoastHint::Inactive);

        let pedal_only = Car::unknown().with(signal::ACCELERATOR_PERCENT, 10.0);
        assert_eq!(coast_hint(&pedal_only), CoastHint::Inactive);

        let too_slow = Car::unknown()
            .with(signal::SPEED_KMH, 20.0)
            .with(signal::ACCELERATOR_PERCENT, 0.0)
            .with(signal::CONSUMPTION_L_PER_100KM, 0.0);
        assert_eq!(coast_hint(&too_slow), CoastHint::Inactive);

        let burning_fuel = Car::unknown()
            .with(signal::SPEED_KMH, 60.0)
            .with(signal::ACCELERATOR_PERCENT, 0.0)
            .with(signal::CONSUMPTION_L_PER_100KM, 0.1);
        assert_eq!(coast_hint(&burning_fuel), CoastHint::Inactive);

        // Undecided cases -> Unknown (centred dashes).
        assert_eq!(coast_hint(&Car::unknown()), CoastHint::Unknown);
        assert_eq!(
            coast_hint(
                &Car::unknown()
                    .with(signal::SPEED_KMH, 25.0)
                    .with(signal::ACCELERATOR_PERCENT, 0.0)
            ),
            CoastHint::Unknown
        );
        assert_eq!(
            coast_hint(
                &Car::unknown()
                    .with(signal::SPEED_KMH, 60.0)
                    .with(signal::CONSUMPTION_L_PER_100KM, 0.0)
            ),
            CoastHint::Unknown
        );
        assert_eq!(
            coast_hint(
                &Car::unknown()
                    .with(signal::ACCELERATOR_PERCENT, 0.0)
                    .with(signal::CONSUMPTION_L_PER_100KM, 0.0)
            ),
            CoastHint::Unknown
        );
    }
}
