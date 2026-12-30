//! Eco driving dashboard for the top screen ("Light Foot").
//!
//! Displays instantaneous gentleness derived from the 5-second peak horizontal acceleration, a
//! trip gentleness score averaged over driving time above 5 km/h after the first minute, a
//! coasting indicator, and fuel consumption and range readouts.

mod draw;
mod meter;

use std::process::ExitCode;
use std::time::Duration;

use nac_app::{Canvas, Car, Dashboard};

use crate::meter::EcoMeter;

/// Top-screen Light Foot dashboard application.
struct LightFoot {
    meter: EcoMeter,
}

impl LightFoot {
    /// Creates a new dashboard with no accumulated trip or acceleration history.
    fn new() -> Self {
        Self { meter: EcoMeter::new() }
    }
}

impl Dashboard for LightFoot {
    fn draw(&self, car: &Car, canvas: &mut Canvas) {
        draw::render(&self.meter, car, canvas);
    }

    fn update(&mut self, car: &Car, elapsed: Duration) {
        self.meter.update(car, elapsed);
    }

    fn ignition_on(&mut self) {
        self.meter.reset();
    }
}

fn main() -> ExitCode {
    nac_app::dashboard(LightFoot::new())
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use nac_app::{Car, Dashboard, assert_pictures, signal};

    use super::LightFoot;

    #[test]
    fn draws_unknown_dashboard_pictures() {
        let app = LightFoot::new();
        assert_pictures(
            &app,
            &Car::unknown(),
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/unknown"),
        );
    }

    #[test]
    fn draws_gentle_coasting_sample_pictures() {
        let mut app = LightFoot::new();

        // Warm up trip score to 86 over 60 seconds of driving > 5 km/h:
        // gentleness 86 corresponds to 0.142 g ((0.40 - 0.142) / 0.30 * 100 = 86).
        let warmup = Car::unknown()
            .with(signal::SPEED_KMH, 70.0)
            .with(signal::FORWARD_G, 0.142)
            .with(signal::SIDEWAYS_G, 0.0);
        for _ in 0..60 {
            app.update(&warmup, Duration::from_secs(1));
        }

        // Now present a 0.16 g peak (gentleness 80 -> 8 segments, Gentle in mint) while coasting.
        let coasting = Car::unknown()
            .with(signal::SPEED_KMH, 70.0)
            .with(signal::ACCELERATOR_PERCENT, 0.0)
            .with(signal::CONSUMPTION_L_PER_100KM, 0.0)
            .with(signal::TRIP_CONSUMPTION_L_PER_100KM, 5.7)
            .with(signal::RANGE_KM, 624.0)
            .with(signal::FORWARD_G, 0.16)
            .with(signal::SIDEWAYS_G, 0.0);
        app.update(&coasting, Duration::from_millis(33));

        assert_pictures(
            &app,
            &coasting,
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/coasting"),
        );
    }

    #[test]
    fn draws_firm_non_coasting_pictures() {
        let mut app = LightFoot::new();
        let firm = Car::unknown()
            .with(signal::SPEED_KMH, 55.0)
            .with(signal::ACCELERATOR_PERCENT, 40.0)
            .with(signal::CONSUMPTION_L_PER_100KM, 9.4)
            .with(signal::TRIP_CONSUMPTION_L_PER_100KM, 7.1)
            .with(signal::RANGE_KM, 480.0)
            .with(signal::FORWARD_G, 0.31)
            .with(signal::SIDEWAYS_G, 0.0);
        app.update(&firm, Duration::from_millis(33));

        assert_pictures(&app, &firm, Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/firm"));
    }

    #[test]
    fn draws_steady_pictures() {
        let mut app = LightFoot::new();
        let steady = Car::unknown()
            .with(signal::SPEED_KMH, 80.0)
            .with(signal::ACCELERATOR_PERCENT, 15.0)
            .with(signal::CONSUMPTION_L_PER_100KM, 5.2)
            .with(signal::TRIP_CONSUMPTION_L_PER_100KM, 5.9)
            .with(signal::RANGE_KM, 590.0)
            .with(signal::FORWARD_G, 0.25)
            .with(signal::SIDEWAYS_G, 0.0);
        app.update(&steady, Duration::from_millis(33));

        assert_pictures(&app, &steady, Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/steady"));
    }

    #[test]
    fn ignition_on_resets_dashboard_trip_and_window_state() {
        let mut app = LightFoot::new();
        let driving = Car::unknown()
            .with(signal::SPEED_KMH, 60.0)
            .with(signal::FORWARD_G, 0.10)
            .with(signal::SIDEWAYS_G, 0.0);
        for _ in 0..60 {
            app.update(&driving, Duration::from_secs(1));
        }
        assert!(app.meter.trip_score().is_some());

        app.ignition_on();
        assert_eq!(app.meter.trip_score(), None);
        assert_eq!(app.meter.gentleness_now(), None);
    }
}
