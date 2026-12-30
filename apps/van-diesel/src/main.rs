//! Van Diesel: racing dashboard for the top screen.
//!
//! Shows an RPM bar with numeric readout, speed, engaged gear, a 2D G-force meter with four-way
//! trip peaks, and interpolated 0–100 km/h and 80–120 km/h acceleration timers.

mod timing;

use std::process::ExitCode;
use std::time::Duration;

use nac_app::{
    Align, Canvas, Car, Color, Dashboard, Gear, Image, Point, Shape, TextStyle, number, signal,
};

use crate::timing::Timers;

const BG: Color = Color::rgb(0x101827);
const PRIMARY: Color = Color::rgb(0xf4faff);
const SECONDARY: Color = Color::rgb(0xadc4db);
const BLUE: Color = Color::rgb(0x69dcff);
const AMBER: Color = Color::rgb(0xffb46f);
const RED: Color = Color::rgb(0xff615c);

const FULL_BASE_PNG: &[u8] = include_bytes!("../assets/full-base.png");
const HALF_BASE_PNG: &[u8] = include_bytes!("../assets/half-base.png");

const RPM_BLOCKS: usize = 50;
const RPM_REDLINE_START: usize = 45;
const RPM_MAX: f32 = 5000.0;
const RPM_STEP: f32 = 100.0;
const RPM_BAR_X0: f32 = 18.0;
const RPM_BAR_Y0: f32 = 43.0;
const RPM_BAR_HEIGHT: f32 = 24.0;
const RPM_BAR_GAP: f32 = 2.0;
const RPM_BAR_MARGIN: f32 = 40.0;
const RPM_SKEW_DEG: f32 = 10.0;

const MISSING_G_PATCH: (f32, f32) = (50.0, 26.0);
const PEAK_HALF_LEN: f32 = 5.0;
const PEAK_STROKE_W: f32 = 4.0;

const TIMER_VALUE_OFFSET_X: f32 = -9.0;
const TIMER_VALUE_PX: f32 = 35.0;
const TIMER_UNIT_GAP: f32 = 8.0;

struct Layout {
    width: f32,
    base_png: &'static [u8],
    g_pivot: Point,
    g_radius: f32,
    g_label_baseline: f32,
    g_missing_baseline: f32,
    ball_outer_r: f32,
    ball_inner_r: f32,
    speed_pos: Point,
    speed_px: f32,
    unit_pos: Point,
    unit_px: f32,
    gear_pos: Point,
    gear_px: f32,
    timer_left_x: f32,
    timer_right_x: f32,
}

impl Layout {
    const fn rpm_bar_width(&self) -> f32 {
        self.width - RPM_BAR_MARGIN
    }
}

const FULL: Layout = Layout {
    width: 768.0,
    base_png: FULL_BASE_PNG,
    g_pivot: (594.0, 200.0),
    g_radius: 95.0,
    g_label_baseline: 94.0,
    g_missing_baseline: 209.0,
    ball_outer_r: 14.0,
    ball_inner_r: 12.0,
    speed_pos: (215.0, 237.0),
    speed_px: 157.0,
    unit_pos: (151.0, 290.0),
    unit_px: 30.0,
    gear_pos: (308.0, 293.0),
    gear_px: 52.0,
    timer_left_x: 192.0,
    timer_right_x: 576.0,
};

const HALF: Layout = Layout {
    width: 384.0,
    base_png: HALF_BASE_PNG,
    g_pivot: (285.0, 214.0),
    g_radius: 72.0,
    g_label_baseline: 131.0,
    g_missing_baseline: 223.0,
    ball_outer_r: 11.0,
    ball_inner_r: 9.0,
    speed_pos: (104.0, 203.0),
    speed_px: 86.0,
    unit_pos: (60.0, 251.0),
    unit_px: 23.0,
    gear_pos: (149.0, 256.0),
    gear_px: 38.0,
    timer_left_x: 96.0,
    timer_right_x: 288.0,
};

fn layout_for(width: f32) -> &'static Layout {
    if width >= 576.0 { &FULL } else { &HALF }
}

fn label_style(px: f32, color: Color) -> TextStyle {
    TextStyle::new(px, color).align(Align::Center).on_baseline()
}

fn readout_style(px: f32, color: Color) -> TextStyle {
    TextStyle::readout(px, color).align(Align::Center).on_baseline()
}

fn draw_still_base(canvas: &mut Canvas) {
    let (w, h) = canvas.size();
    let layout = layout_for(w);

    canvas.fill(Shape::rectangle((0.0, 0.0), (w, h), 0.0), BG);
    // `Canvas::still` caches the rendered static layer per size, so decode on demand and let the
    // temporary RGBA buffer drop right after rather than pinning ~1.8 MB in RAM forever.
    let base = Image::from_png(layout.base_png).expect("embedded base PNG is valid");
    canvas.image(&base, (0.0, 0.0), (w, h));

    // RPM scale labels 0..=5.
    let tick_step = layout.rpm_bar_width() / 5.0;
    for i in 0..=5 {
        let color = if i == 5 { RED } else { PRIMARY };
        let x = RPM_BAR_X0 + i as f32 * tick_step;
        canvas.text(&i.to_string(), (x, 33.0), &label_style(21.0, color));
    }

    // Static titles and units.
    canvas.text("rpm \u{00d7} 1000", (72.0, 92.0), &label_style(18.0, SECONDARY));
    canvas.text(
        "1.0 g",
        (layout.g_pivot.0, layout.g_label_baseline),
        &label_style(18.0, SECONDARY),
    );
    canvas.text("km/h", layout.unit_pos, &label_style(layout.unit_px, SECONDARY));

    // Timer titles and "s" unit placed cleanly behind the widest possible tabular time ("88.88").
    let timer_unit_offset = TIMER_VALUE_OFFSET_X
        + readout_style(TIMER_VALUE_PX, PRIMARY).width("88.88") * 0.5
        + TIMER_UNIT_GAP;
    let unit_style = TextStyle::new(22.0, SECONDARY).on_baseline();
    for (center_x, title) in
        [(layout.timer_left_x, "0\u{2013}100 km/h"), (layout.timer_right_x, "80\u{2013}120 km/h")]
    {
        canvas.text(title, (center_x, 338.0), &label_style(19.0, SECONDARY));
        canvas.text("s", (center_x + timer_unit_offset, 382.0), &unit_style);
    }
}

/// Largest observed acceleration magnitude in each of the four display directions since ignition
/// on (in standard gravities, positive magnitudes).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Peaks {
    right: Option<f32>,
    left: Option<f32>,
    up: Option<f32>,
    down: Option<f32>,
}

impl Peaks {
    fn record_forward(&mut self, forward_g: f32) {
        // Braking (negative forward_g) pushes the ball up; accelerating pushes it down.
        record_axis(&mut self.up, &mut self.down, -forward_g);
    }

    fn record_sideways(&mut self, sideways_g: f32) {
        // A left turn (positive sideways_g) pushes the ball right; a right turn pushes it left.
        record_axis(&mut self.right, &mut self.left, sideways_g);
    }
}

fn record_axis(pos: &mut Option<f32>, neg: &mut Option<f32>, value: f32) {
    if value > 0.0 {
        *pos = Some(pos.map_or(value, |prev| prev.max(value)));
    } else if value < 0.0 {
        let mag = -value;
        *neg = Some(neg.map_or(mag, |prev| prev.max(mag)));
    }
}

#[derive(Default)]
struct VanDiesel {
    peaks: Peaks,
    timers: Timers,
}

fn for_each_sample<T: Copy>(car: &Car, sig: nac_app::Signal<T>, mut f: impl FnMut(T)) {
    let mut saw = false;
    for (_, value) in car.arrivals(sig) {
        saw = true;
        f(value);
    }
    if !saw && let Some(value) = car.get(sig) {
        f(value);
    }
}

impl Dashboard for VanDiesel {
    fn update(&mut self, car: &Car, elapsed: Duration) {
        for_each_sample(car, signal::FORWARD_G, |g| self.peaks.record_forward(g));
        for_each_sample(car, signal::SIDEWAYS_G, |g| self.peaks.record_sideways(g));
        self.timers.update(car, elapsed);
    }

    fn ignition_on(&mut self) {
        self.peaks = Peaks::default();
        self.timers.reset();
    }

    fn draw(&self, car: &Car, canvas: &mut Canvas) {
        let layout = layout_for(canvas.size().0);
        canvas.still(draw_still_base);

        let rpm = car.get(signal::ENGINE_RPM);
        let accel = car.get(signal::FORWARD_G).zip(car.get(signal::SIDEWAYS_G));

        draw_rpm_blocks(canvas, layout, rpm);
        draw_g_meter(canvas, layout, accel, self.peaks);
        draw_readouts(canvas, layout, car, rpm, &self.timers);
    }
}

fn rpm_block_count(rpm: Option<f32>) -> usize {
    let Some(rpm) = rpm else {
        return 0;
    };
    ((rpm.clamp(0.0, RPM_MAX) / RPM_STEP).round() as usize).min(RPM_BLOCKS)
}

fn draw_rpm_blocks(canvas: &mut Canvas, layout: &Layout, rpm: Option<f32>) {
    let count = rpm_block_count(rpm);
    if count == 0 {
        return;
    }

    let pitch = layout.rpm_bar_width() / RPM_BLOCKS as f32;
    let block_w = pitch - RPM_BAR_GAP;
    let skew_dx = -RPM_BAR_HEIGHT * RPM_SKEW_DEG.to_radians().tan();
    let y0 = RPM_BAR_Y0;
    let y1 = y0 + RPM_BAR_HEIGHT;

    for i in 0..count {
        let x0 = RPM_BAR_X0 + i as f32 * pitch;
        let color = if i < RPM_REDLINE_START { BLUE } else { RED };
        let pts = [(x0, y0), (x0 + block_w, y0), (x0 + block_w + skew_dx, y1), (x0 + skew_dx, y1)];
        canvas.fill(Shape::polygon(&pts), color);
    }
}

/// Converts `(forward_g, sideways_g)` into display `(right, up)` in g, clamped to the unit circle.
fn ball_offset_g(forward_g: f32, sideways_g: f32) -> (f32, f32) {
    let right = sideways_g;
    let up = -forward_g;
    let mag = right.hypot(up);
    if mag > 1.0 { (right / mag, up / mag) } else { (right, up) }
}

fn draw_g_meter(canvas: &mut Canvas, layout: &Layout, accel: Option<(f32, f32)>, peaks: Peaks) {
    let (px, py) = layout.g_pivot;
    let r = layout.g_radius;

    // Peaks are rendered independently along each axis.
    for (peak, (dx, dy), deg) in [
        (peaks.right, (1.0, 0.0), 90.0),
        (peaks.left, (-1.0, 0.0), 90.0),
        (peaks.up, (0.0, -1.0), 0.0),
        (peaks.down, (0.0, 1.0), 0.0),
    ] {
        if let Some(g) = peak {
            let offset = g.min(1.0) * r;
            canvas.place((px + dx * offset, py + dy * offset), deg, |c| {
                c.stroke(
                    Shape::line(&[(-PEAK_HALF_LEN, 0.0), (PEAK_HALF_LEN, 0.0)]),
                    PEAK_STROKE_W,
                    AMBER,
                );
            });
        }
    }

    match accel {
        Some((fg, sg)) => {
            let (right, up) = ball_offset_g(fg, sg);
            let pos = (px + right * r, py - up * r);
            canvas.fill(Shape::circle(pos, layout.ball_outer_r), BG);
            canvas.fill(Shape::circle(pos, layout.ball_inner_r), AMBER);
        }
        None => {
            let (pw, ph) = MISSING_G_PATCH;
            canvas.fill(Shape::rectangle((px - pw * 0.5, py - ph * 0.5), (pw, ph), 0.0), BG);
            canvas.text("--", (px, layout.g_missing_baseline), &readout_style(27.0, SECONDARY));
        }
    }
}

fn draw_readouts(
    canvas: &mut Canvas,
    layout: &Layout,
    car: &Car,
    rpm: Option<f32>,
    timers: &Timers,
) {
    let rpm_thousands = rpm.map(|v| v / 1000.0);
    let rpm_color = if rpm_thousands.is_some() { BLUE } else { SECONDARY };
    canvas.text(&number(rpm_thousands, 1), (168.0, 92.0), &readout_style(21.0, rpm_color));

    let speed = car.get(signal::SPEED_KMH);
    let speed_color = if speed.is_some() { PRIMARY } else { SECONDARY };
    canvas.text(&number(speed, 0), layout.speed_pos, &readout_style(layout.speed_px, speed_color));

    let gear = car.get(signal::GEAR);
    let gear_color = if gear.is_some() { BLUE } else { SECONDARY };
    canvas.text(&format_gear(gear), layout.gear_pos, &readout_style(layout.gear_px, gear_color));

    for (center_x, seconds) in [
        (layout.timer_left_x, timers.zero_to_hundred_s()),
        (layout.timer_right_x, timers.eighty_to_one_twenty_s()),
    ] {
        let color = if seconds.is_some() { PRIMARY } else { SECONDARY };
        canvas.text(
            &number(seconds, 2),
            (center_x + TIMER_VALUE_OFFSET_X, 382.0),
            &readout_style(TIMER_VALUE_PX, color),
        );
    }
}

fn format_gear(gear: Option<Gear>) -> String {
    match gear {
        None => "--".to_owned(),
        Some(Gear::Park) => "P".to_owned(),
        Some(Gear::Reverse) => "R".to_owned(),
        Some(Gear::Neutral) => "N".to_owned(),
        Some(Gear::Drive(None)) => "D".to_owned(),
        Some(Gear::Drive(Some(n))) => format!("D{n}"),
        Some(Gear::Manual(n)) => format!("M{n}"),
    }
}

fn main() -> ExitCode {
    nac_app::dashboard(VanDiesel::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn gear_formatting_covers_all_variants_and_unknown() {
        assert_eq!(format_gear(None), "--");
        assert_eq!(format_gear(Some(Gear::Park)), "P");
        assert_eq!(format_gear(Some(Gear::Reverse)), "R");
        assert_eq!(format_gear(Some(Gear::Neutral)), "N");
        assert_eq!(format_gear(Some(Gear::Drive(None))), "D");
        assert_eq!(format_gear(Some(Gear::Drive(Some(5)))), "D5");
        assert_eq!(format_gear(Some(Gear::Manual(3))), "M3");
    }

    #[test]
    fn rpm_block_count_rounds_clamps_and_handles_unknown() {
        assert_eq!(rpm_block_count(None), 0);
        assert_eq!(rpm_block_count(Some(-100.0)), 0);
        assert_eq!(rpm_block_count(Some(0.0)), 0);
        assert_eq!(rpm_block_count(Some(49.0)), 0);
        assert_eq!(rpm_block_count(Some(50.0)), 1);
        assert_eq!(rpm_block_count(Some(2200.0)), 22);
        assert_eq!(rpm_block_count(Some(5000.0)), 50);
        assert_eq!(rpm_block_count(Some(6500.0)), 50);
    }

    #[test]
    fn ball_moves_up_on_braking_right_on_left_turn_and_clamps_to_unit_circle() {
        // Braking (negative FORWARD_G) pushes the ball up (+y).
        assert_eq!(ball_offset_g(-0.5, 0.0), (0.0, 0.5));
        // Accelerating (positive FORWARD_G) pushes the ball down (-y).
        assert_eq!(ball_offset_g(0.4, 0.0), (0.0, -0.4));
        // Left turn (positive SIDEWAYS_G) pushes the ball right (+x).
        assert_eq!(ball_offset_g(0.0, 0.6), (0.6, 0.0));
        // Right turn (negative SIDEWAYS_G) pushes the ball left (-x).
        assert_eq!(ball_offset_g(0.0, -0.3), (-0.3, 0.0));

        // Outside the unit circle: normalized to length 1.
        let (rx, ry) = ball_offset_g(-3.0, 4.0);
        assert!((rx - 0.8).abs() < 1e-6);
        assert!((ry - 0.6).abs() < 1e-6);
    }

    #[test]
    fn peaks_track_largest_value_in_each_of_four_directions_and_reset_on_ignition_on() {
        let mut app = VanDiesel::default();

        // Feed multiple arrivals in one step so intra-frame peaks are captured.
        let car = Car::unknown()
            .with_arrival(signal::SIDEWAYS_G, ms(20), 0.59) // left turn -> right peak
            .with_arrival(signal::SIDEWAYS_G, ms(10), -0.34) // right turn -> left peak
            .with_arrival(signal::SIDEWAYS_G, ms(2), 0.10)
            .with_arrival(signal::FORWARD_G, ms(20), -0.47) // braking -> up peak
            .with_arrival(signal::FORWARD_G, ms(10), 0.61) // accelerating -> down peak
            .with_arrival(signal::FORWARD_G, ms(2), 0.05);
        app.update(&car, ms(33));

        assert_eq!(app.peaks.right, Some(0.59));
        assert_eq!(app.peaks.left, Some(0.34));
        assert_eq!(app.peaks.up, Some(0.47));
        assert_eq!(app.peaks.down, Some(0.61));

        // Lower readings do not shrink recorded peaks.
        let calm = Car::unknown().with(signal::FORWARD_G, 0.1).with(signal::SIDEWAYS_G, -0.1);
        app.update(&calm, ms(33));
        assert_eq!(app.peaks.right, Some(0.59));
        assert_eq!(app.peaks.down, Some(0.61));

        // New ignition resets all peaks.
        app.ignition_on();
        assert_eq!(app.peaks, Peaks::default());
    }

    #[cfg(not(target_arch = "arm"))]
    #[test]
    fn unknown_matches_stored_pictures() {
        let app = VanDiesel::default();
        nac_app::assert_pictures(&app, &Car::unknown(), "tests/pictures/unknown");
    }

    #[cfg(not(target_arch = "arm"))]
    #[test]
    fn sample_matches_stored_pictures() {
        let mut app = VanDiesel::default();

        // Populate the four peaks: [0.59, -0.34, 0.47, -0.61].
        let peak_car = Car::unknown()
            .with_arrival(signal::SIDEWAYS_G, ms(20), 0.59)
            .with_arrival(signal::SIDEWAYS_G, ms(10), -0.34)
            .with_arrival(signal::FORWARD_G, ms(20), -0.47)
            .with_arrival(signal::FORWARD_G, ms(10), 0.61);
        app.update(&peak_car, ms(0));

        // Complete a 0-100 run of 11.82 s and an 80-120 run of 8.64 s with 100 ms steps.
        app.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), 0.0), ms(0));
        let mut feed_ramp = |v0: f32, v1: f32, total_ms: u64| {
            let steps = total_ms / 100;
            let rem = total_ms % 100;
            for i in 1..=steps {
                let v = v0 + (v1 - v0) * (i * 100) as f32 / total_ms as f32;
                app.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), v), ms(100));
            }
            if rem > 0 {
                app.update(&Car::unknown().with_arrival(signal::SPEED_KMH, ms(0), v1), ms(rem));
            }
        };
        feed_ramp(0.0, 80.0, 6_000);
        feed_ramp(80.0, 100.0, 5_820);
        feed_ramp(100.0, 120.0, 2_820);

        let sample_car = Car::unknown()
            .with(signal::ENGINE_RPM, 2200.0)
            .with(signal::SPEED_KMH, 97.0)
            .with(signal::GEAR, Gear::Drive(Some(5)))
            .with(signal::SIDEWAYS_G, 0.34)
            .with(signal::FORWARD_G, -0.23);

        nac_app::assert_pictures(&app, &sample_car, "tests/pictures/sample");
    }
}
