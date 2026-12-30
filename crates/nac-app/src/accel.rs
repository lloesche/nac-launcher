//! Onboard accelerometer (`/dev/i2c-0`, address `0x18`) calibration and 50 Hz background reader.
//!
//! The stock NAC Wave 2 firmware does not use this accelerometer. **Address `0x68` (the
//! navigation's A3G4250D gyroscope) is never touched.**
//!
//! Pure calibration math lives in [`AccelCalibrator`] and the I2C polling state machine lives in
//! [`run_reader`], so both are tested deterministically on the PC without hardware.

use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::time::{Duration, Instant};

use crate::process::log;

/// Minimum continuous standstill time required for a stop to contribute to gravity calibration.
pub(crate) const STANDSTILL_DURATION: Duration = Duration::from_secs(2);

/// Speed threshold at or below which the car counts as standing still (km/h).
pub(crate) const STANDSTILL_MAX_KMH: f32 = 0.5;

/// Minimum accelerometer samples required during a 2-second standstill window.
const MIN_CALIBRATION_SAMPLES: usize = 20;

/// Sensor forward axis in sensor coordinates (`board-bl01.dts`: `+1,0,0; 0,-1,0; 0,0,-1`).
const SENSOR_FORWARD: [f32; 3] = [1.0, 0.0, 0.0];

/// Plausible rest gravity magnitude bounds (in g) to reject saturated or faulty readings.
const MIN_GRAVITY_G: f32 = 0.8;
const MAX_GRAVITY_G: f32 = 1.2;

/// Minimum length of the horizontal projection of [`SENSOR_FORWARD`] perpendicular to gravity.
const MIN_FORWARD_PROJ: f32 = 0.2;

const WHO_AM_I_REG: u8 = 0x0f;
const LIS3DH_WHO_AM_I: u8 = 0x33;
const CTRL_REG1: u8 = 0x20;
const CTRL_REG4: u8 = 0x23;
/// 50 Hz ODR, normal/high-res mode, X/Y/Z axes enabled.
const CTRL_REG1_50HZ_XYZ: u8 = 0x47;
/// BDU = 1 (block data update), ±2g full-scale, HR = 1 (12-bit, 1 mg/LSB).
const CTRL_REG4_BDU_2G_HR: u8 = 0x88;
/// `STATUS_REG` (`0x27`) with ST's auto-increment bit (`0x80`): reads status + 6 XYZ bytes in one
/// transaction so a powered-down/reset chip returning zeros is caught immediately.
const STATUS_AND_XYZ_AUTO: u8 = 0x27 | 0x80;
/// `STATUS_REG` bit 3 (`ZYXDA`): new X, Y, Z data available.
const STATUS_ZYXDA: u8 = 0x08;

const SAMPLE_PERIOD: Duration = Duration::from_millis(20);
const STALE_DATA_LIMIT: Duration = Duration::from_millis(500);
const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);
/// Consecutive good samples required before resetting failure count and retry backoff.
const GOOD_SAMPLES_TO_RESET: u32 = 5;
/// Consecutive failures after which the reader stops permanently so it never risks blocking
/// `/dev/i2c-0` (shared with the navigation's gyroscope on `0x68`).
const MAX_CONSECUTIVE_FAILURES: u32 = 5;

/// Event sent from the background accelerometer thread to the main dashboard loop.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum AccelEvent {
    /// One calibrated-input sample `[x, y, z]` in sensor axes (`g`) with its monotonic timestamp.
    Sample(Instant, [f32; 3]),
    /// A chip responded with an unrecognised `WHO_AM_I` byte; reported once in `Health`.
    Unsupported(String),
}

/// Decodes 6 bytes (`OUT_X_L..=OUT_Z_H`) from an ST LIS3DH / LIS2DH12 in ±2g high-resolution mode
/// (12-bit left-justified, `1 mg/LSB`) into `[x, y, z]` in standard gravities (`g`).
pub(crate) fn decode_lis3dh_xyz(raw: [u8; 6]) -> [f32; 3] {
    let axis = |lo: u8, hi: u8| f32::from(i16::from_le_bytes([lo, hi]) >> 4) * 0.001;
    [axis(raw[0], raw[1]), axis(raw[2], raw[3]), axis(raw[4], raw[5])]
}

#[derive(Clone, Copy, Debug)]
struct Calibration {
    gravity: [f32; 3],
    forward: [f32; 3],
    left: [f32; 3],
}

impl Calibration {
    fn from_gravity(mean: [f32; 3]) -> Option<Self> {
        let g_mag = norm(mean);
        if !g_mag.is_finite() || !(MIN_GRAVITY_G..=MAX_GRAVITY_G).contains(&g_mag) {
            return None;
        }
        let up = scale(mean, 1.0 / g_mag);
        let proj = dot(SENSOR_FORWARD, up);
        let f_perp = sub(SENSOR_FORWARD, scale(up, proj));
        let f_mag = norm(f_perp);
        if !f_mag.is_finite() || f_mag < MIN_FORWARD_PROJ {
            return None;
        }
        let forward = scale(f_perp, 1.0 / f_mag);
        // Right-handed car frame: up (+Z) × forward (+X) = left (+Y).
        let left = cross(up, forward);
        Some(Self { gravity: mean, forward, left })
    }

    fn project(&self, sample_g: [f32; 3]) -> (f32, f32) {
        let linear = sub(sample_g, self.gravity);
        (dot(linear, self.forward), dot(linear, self.left))
    }
}

/// Pure, I/O-free standstill gravity calibrator and axis projector.
///
/// Averages gravity across all completed 2-second stops since ignition on so a single stop on a
/// hill does not leave a permanent slope offset for the rest of the drive.
#[derive(Debug, Default)]
pub(crate) struct AccelCalibrator {
    standstill_since: Option<Instant>,
    window_sum: [f64; 3],
    window_count: usize,
    trip_gravity_sum: [f64; 3],
    trip_stops: usize,
    calibration: Option<Calibration>,
}

impl AccelCalibrator {
    /// Clears trip calibration and any in-progress standstill window (on ignition off).
    pub(crate) fn reset(&mut self) {
        self.clear_window();
        self.trip_gravity_sum = [0.0; 3];
        self.trip_stops = 0;
        self.calibration = None;
    }

    /// Aborts any in-progress standstill window without discarding the trip's calibration.
    pub(crate) fn clear_window(&mut self) {
        self.standstill_since = None;
        self.window_sum = [0.0; 3];
        self.window_count = 0;
    }

    /// Feeds one accelerometer sample in sensor coordinates (`g`) at monotonic time `now`.
    ///
    /// Returns `Some((forward_g, sideways_g))` once calibrated, or `None` while uncalibrated.
    pub(crate) fn update(
        &mut self,
        now: Instant,
        sample_g: [f32; 3],
        standstill: bool,
    ) -> Option<(f32, f32)> {
        if !sample_g.iter().all(|v| v.is_finite()) {
            return None;
        }

        if standstill {
            let since = *self.standstill_since.get_or_insert(now);
            for (acc, &v) in self.window_sum.iter_mut().zip(&sample_g) {
                *acc += f64::from(v);
            }
            self.window_count += 1;
            if now.saturating_duration_since(since) >= STANDSTILL_DURATION
                && self.window_count >= MIN_CALIBRATION_SAMPLES
            {
                let inv = 1.0 / self.window_count as f64;
                let stop_mean = [
                    (self.window_sum[0] * inv) as f32,
                    (self.window_sum[1] * inv) as f32,
                    (self.window_sum[2] * inv) as f32,
                ];
                if Calibration::from_gravity(stop_mean).is_some() {
                    for (acc, &v) in self.trip_gravity_sum.iter_mut().zip(&stop_mean) {
                        *acc += f64::from(v);
                    }
                    self.trip_stops += 1;
                    let inv_stops = 1.0 / self.trip_stops as f64;
                    let trip_mean = [
                        (self.trip_gravity_sum[0] * inv_stops) as f32,
                        (self.trip_gravity_sum[1] * inv_stops) as f32,
                        (self.trip_gravity_sum[2] * inv_stops) as f32,
                    ];
                    if let Some(cal) = Calibration::from_gravity(trip_mean) {
                        self.calibration = Some(cal);
                    }
                }
                self.clear_window();
            }
        } else {
            self.clear_window();
        }

        self.calibration.map(|cal| cal.project(sample_g))
    }
}

/// One-loop accelerometer reader state machine driven by a caller-supplied I2C transfer closure,
/// clock, and sleep closure so every error, stale-status, backoff, give-up, and unknown-chip path
/// is tested deterministically on the PC.
pub(crate) fn run_reader<T, N, S>(
    tx: SyncSender<AccelEvent>,
    mut transfer: T,
    mut now: N,
    mut sleep: S,
) where
    T: FnMut(&[u8], &mut [u8]) -> bool,
    N: FnMut() -> Instant,
    S: FnMut(Duration),
{
    let mut failures: u32 = 0;
    let mut backoff = RETRY_MIN;
    let mut logged_failure = false;

    loop {
        // 1. Probe WHO_AM_I and configure the chip.
        let mut who = [0u8; 1];
        if !transfer(&[WHO_AM_I_REG], &mut who) {
            if record_failure(&mut failures, &mut backoff, &mut logged_failure, "probe", &mut sleep)
            {
                return;
            }
            continue;
        }
        if who[0] != LIS3DH_WHO_AM_I {
            let msg = format!("Acceleration sensor 0x{:02x} isn't supported", who[0]);
            log(format_args!("{msg}"));
            let _ = tx.try_send(AccelEvent::Unsupported(msg));
            return;
        }
        if !transfer(&[CTRL_REG1, CTRL_REG1_50HZ_XYZ], &mut [])
            || !transfer(&[CTRL_REG4, CTRL_REG4_BDU_2G_HR], &mut [])
        {
            if record_failure(
                &mut failures,
                &mut backoff,
                &mut logged_failure,
                "configure",
                &mut sleep,
            ) {
                return;
            }
            continue;
        }

        // 2. Poll STATUS_REG + OUT_X_L..=OUT_Z_H at 50 Hz until a read fails, data goes stale
        //    for 500 ms (e.g. chip reset after supply loss), or the receiver is dropped.
        let mut last_new_at = now();
        let mut good_streak: u32 = 0;
        let mut next_tick = last_new_at;
        loop {
            let mut raw = [0u8; 7];
            if !transfer(&[STATUS_AND_XYZ_AUTO], &mut raw) {
                if record_failure(
                    &mut failures,
                    &mut backoff,
                    &mut logged_failure,
                    "read",
                    &mut sleep,
                ) {
                    return;
                }
                break;
            }

            let t = now();
            if raw[0] & STATUS_ZYXDA != 0 {
                last_new_at = t;
                good_streak = good_streak.saturating_add(1);
                if good_streak >= GOOD_SAMPLES_TO_RESET {
                    failures = 0;
                    backoff = RETRY_MIN;
                    logged_failure = false;
                }
                let xyz: [u8; 6] = [raw[1], raw[2], raw[3], raw[4], raw[5], raw[6]];
                if matches!(
                    tx.try_send(AccelEvent::Sample(t, decode_lis3dh_xyz(xyz))),
                    Err(TrySendError::Disconnected(_))
                ) {
                    return;
                }
            } else if t.saturating_duration_since(last_new_at) >= STALE_DATA_LIMIT {
                if record_failure(
                    &mut failures,
                    &mut backoff,
                    &mut logged_failure,
                    "no new data for 500 ms",
                    &mut sleep,
                ) {
                    return;
                }
                break;
            }

            next_tick += SAMPLE_PERIOD;
            let after = now();
            if next_tick < after {
                next_tick = after + SAMPLE_PERIOD;
            }
            sleep(next_tick.saturating_duration_since(after));
        }
    }
}

/// Records one failure, logs once, sleeps with growing backoff, and returns `true` when the
/// consecutive failure limit is reached and the thread must stop permanently.
fn record_failure(
    failures: &mut u32,
    backoff: &mut Duration,
    logged: &mut bool,
    what: &str,
    sleep: &mut impl FnMut(Duration),
) -> bool {
    *failures += 1;
    if !*logged {
        log(format_args!("accelerometer {what} failed"));
        *logged = true;
    }
    if *failures >= MAX_CONSECUTIVE_FAILURES {
        log(format_args!("accelerometer stopped after {MAX_CONSECUTIVE_FAILURES} failures"));
        return true;
    }
    sleep(*backoff);
    *backoff = (*backoff * 2).min(RETRY_MAX);
    false
}

/// Non-blocking receiver handle for the background 50 Hz accelerometer thread.
///
/// Dropping `AccelReader` closes the channel immediately without blocking on I2C; the thread
/// exits on its next send.
pub(crate) struct AccelReader {
    rx: Receiver<AccelEvent>,
}

impl AccelReader {
    /// Spawns the real `/dev/i2c-0` `0x18` reader thread (never touching `0x68`).
    #[cfg(all(target_arch = "arm", target_os = "linux", target_env = "gnu"))]
    pub(crate) fn start() -> Self {
        use std::fs::OpenOptions;
        use std::os::unix::io::AsRawFd;
        use std::thread;

        use crate::sys::i2c_transfer;

        const I2C_DEV: &str = "/dev/i2c-0";
        /// Unowned accelerometer address. NEVER touch `0x68` (navigation gyroscope).
        const ACCEL_ADDR: u16 = 0x18;
        const CHANNEL_CAPACITY: usize = 128;

        let (tx, rx) = std::sync::mpsc::sync_channel(CHANNEL_CAPACITY);
        let _ = thread::Builder::new().name("accel-i2c".into()).spawn(move || {
            let mut file = OpenOptions::new().read(true).write(true).open(I2C_DEV).ok();
            let mut max_xfer = Duration::ZERO;
            let mut xfer_count: u64 = 0;
            run_reader(
                tx,
                |tx_buf, rx_buf| {
                    let Some(ref f) = file else {
                        file = OpenOptions::new().read(true).write(true).open(I2C_DEV).ok();
                        return false;
                    };
                    let start = Instant::now();
                    let ok = i2c_transfer(f.as_raw_fd(), ACCEL_ADDR, tx_buf, rx_buf);
                    let dt = start.elapsed();
                    xfer_count += 1;
                    if dt > max_xfer {
                        max_xfer = dt;
                        if xfer_count > 5 && dt >= Duration::from_millis(5) {
                            log(format_args!(
                                "accelerometer longest I2C transfer: {} us",
                                dt.as_micros()
                            ));
                        }
                    }
                    if !ok {
                        file = None;
                    }
                    ok
                },
                Instant::now,
                thread::sleep,
            );
            if xfer_count > 0 {
                log(format_args!(
                    "accelerometer stopped (longest I2C transfer: {} us over {xfer_count} transfers)",
                    max_xfer.as_micros()
                ));
            }
        });
        Self { rx }
    }

    #[cfg(not(all(target_arch = "arm", target_os = "linux", target_env = "gnu")))]
    #[allow(dead_code)]
    pub(crate) fn from_receiver(rx: Receiver<AccelEvent>) -> Self {
        Self { rx }
    }

    /// Drains all queued events without blocking.
    #[allow(dead_code)]
    pub(crate) fn drain(&self, out: &mut Vec<AccelEvent>) {
        while let Ok(ev) = self.rx.try_recv() {
            out.push(ev);
        }
    }
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn scale(a: [f32; 3], s: f32) -> [f32; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}

fn norm(a: [f32; 3]) -> f32 {
    dot(a, a).sqrt()
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::mpsc;

    #[test]
    fn lis3dh_decoder_parses_left_justified_12bit_mg_samples() {
        // -1000 mg on Z -> -16000 = 0xc180; +250 mg on X -> 4000 = 0x0fa0; -125 mg on Y -> -2000 = 0xf830.
        let raw = [0xa0, 0x0f, 0x30, 0xf8, 0x80, 0xc1];
        let g = decode_lis3dh_xyz(raw);
        assert!((g[0] - 0.25).abs() < 1e-5);
        assert!((g[1] - (-0.125)).abs() < 1e-5);
        assert!((g[2] - (-1.0)).abs() < 1e-5);
    }

    #[test]
    fn calibrator_averages_gravity_across_stops_and_projects_level_and_tilted() {
        let t0 = Instant::now();
        let mut cal = AccelCalibrator::default();

        // Stop 1 on level ground: at rest [0, 0, -1].
        for i in 0..99 {
            let t = t0 + Duration::from_millis(i * 20);
            assert_eq!(cal.update(t, [0.0, 0.0, -1.0], true), None);
        }
        let (f, s) = cal.update(t0 + Duration::from_secs(2), [0.0, 0.0, -1.0], true).unwrap();
        assert!(f.abs() < 1e-4 && s.abs() < 1e-4);

        // Moving: +0.5 g forward (+X in sensor), +0.4 g left (-Y in sensor).
        let (f, s) =
            cal.update(t0 + Duration::from_millis(2020), [0.5, -0.4, -1.0], false).unwrap();
        assert!((f - 0.5).abs() < 1e-4, "forward={f}");
        assert!((s - 0.4).abs() < 1e-4, "sideways={s}");

        // Stop 2 on an 8% hill (sin ~ 0.08): trip mean averages both stops (~0.04 g, not 0.08 g).
        let slope = 0.08f32;
        let g_hill = [slope, 0.0, -(1.0 - slope * slope).sqrt()];
        for i in 0..=100 {
            let t = t0 + Duration::from_millis(3000 + i * 20);
            let _ = cal.update(t, g_hill, true);
        }
        // Back on level ground at rest [0, 0, -1]: residual offset is ~0.04 g (half of 0.08 g).
        let (f_level, _) =
            cal.update(t0 + Duration::from_millis(5040), [0.0, 0.0, -1.0], false).unwrap();
        assert!((f_level.abs() - 0.04).abs() < 0.01, "expected averaged ~0.04 g, got {f_level}");

        // Tilted 20 degrees nose-up after reset (fresh ignition cycle).
        cal.reset();
        let pitch = 20.0f32.to_radians();
        let g_tilted = [pitch.sin(), 0.0, -pitch.cos()];
        let f_axis = [pitch.cos(), 0.0, pitch.sin()];
        for i in 0..=100 {
            let t = t0 + Duration::from_millis(6000 + i * 20);
            let _ = cal.update(t, g_tilted, true);
        }
        let accel = [
            g_tilted[0] + 0.6 * f_axis[0],
            g_tilted[1] + 0.6 * f_axis[1],
            g_tilted[2] + 0.6 * f_axis[2],
        ];
        let (f, s) = cal.update(t0 + Duration::from_millis(8040), accel, false).unwrap();
        assert!((f - 0.6).abs() < 1e-3, "tilted forward={f}");
        assert!(s.abs() < 1e-3, "tilted sideways={s}");
    }

    #[test]
    fn moving_resets_standstill_window_and_bad_gravity_is_rejected() {
        let t0 = Instant::now();
        let mut cal = AccelCalibrator::default();

        for i in 0..75 {
            assert_eq!(
                cal.update(t0 + Duration::from_millis(i * 20), [0.0, 0.0, -1.0], true),
                None
            );
        }
        assert_eq!(cal.update(t0 + Duration::from_millis(1500), [0.0, 0.0, -1.0], false), None);
        for i in 0..50 {
            assert_eq!(
                cal.update(t0 + Duration::from_millis(1520 + i * 20), [0.0, 0.0, -1.0], true),
                None
            );
        }

        let mut bad = AccelCalibrator::default();
        for i in 0..=100 {
            assert_eq!(
                bad.update(t0 + Duration::from_millis(i * 20), [0.0, 0.0, -0.2], true),
                None
            );
        }
    }

    #[test]
    fn reader_reports_unsupported_chip_once_and_stops_permanently() {
        let (tx, rx) = mpsc::sync_channel(8);
        let probes = Rc::new(Cell::new(0usize));
        let probes_c = Rc::clone(&probes);
        let now = Instant::now();

        run_reader(
            tx,
            move |w, r| {
                if w == [WHO_AM_I_REG] {
                    probes_c.set(probes_c.get() + 1);
                    r[0] = 0x32;
                    return true;
                }
                panic!("must not configure unknown chip");
            },
            || now,
            |_| panic!("must not sleep/retry on unknown chip"),
        );

        assert_eq!(probes.get(), 1);
        assert_eq!(
            rx.try_recv().unwrap(),
            AccelEvent::Unsupported("Acceleration sensor 0x32 isn't supported".into())
        );
    }

    #[test]
    fn reader_backs_off_and_gives_up_permanently_after_five_failures() {
        let (tx, _rx) = mpsc::sync_channel(8);
        let now = Rc::new(Cell::new(Instant::now()));
        let now_s = Rc::clone(&now);
        let mut sleeps = Vec::new();
        let mut attempts = 0usize;

        run_reader(
            tx,
            |_, _| {
                attempts += 1;
                false
            },
            || now.get(),
            |d| {
                sleeps.push(d);
                now_s.set(now_s.get() + d);
            },
        );

        assert_eq!(attempts, 5);
        assert_eq!(
            sleeps,
            vec![
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(4),
                Duration::from_secs(8),
            ]
        );
    }

    #[test]
    fn reader_reconfigures_after_supply_loss_stale_status_and_resets_backoff_after_good_samples() {
        let (tx, rx) = mpsc::sync_channel(32);
        let now = Rc::new(Cell::new(Instant::now()));
        let now_s = Rc::clone(&now);
        let mut configs = 0usize;
        let mut read_idx = 0usize;
        let mut backoff_sleeps = Vec::new();
        let mut rx_slot = Some(rx);

        run_reader(
            tx,
            |w, r| {
                if w == [WHO_AM_I_REG] {
                    r[0] = LIS3DH_WHO_AM_I;
                    return true;
                }
                if w[0] == CTRL_REG1 {
                    configs += 1;
                    return true;
                }
                if w[0] == CTRL_REG4 {
                    return true;
                }
                if w == [STATUS_AND_XYZ_AUTO] {
                    read_idx += 1;
                    // First 27 reads (540 ms): chip powered down -> STATUS_REG == 0 -> stale failure!
                    if read_idx <= 27 {
                        r.fill(0);
                        return true;
                    }
                    // After re-config #2: deliver 6 good samples, then simulate one bus error,
                    // then drop receiver so reader exits cleanly.
                    if read_idx <= 33 {
                        r[0] = 0x0f; // ZYXDA set
                        r[1..7].copy_from_slice(&[0, 0, 0, 0, 0x80, 0xc1]); // [0, 0, -1 g]
                        return true;
                    }
                    if read_idx == 34 {
                        return false; // transient bus error: backoff must be reset to 1 s!
                    }
                    // Drop receiver on next sample to end loop cleanly.
                    rx_slot.take();
                    r[0] = 0x0f;
                    r[1..7].copy_from_slice(&[0, 0, 0, 0, 0x80, 0xc1]);
                    return true;
                }
                false
            },
            || now.get(),
            |d| {
                if d >= RETRY_MIN {
                    backoff_sleeps.push(d);
                }
                now_s.set(now_s.get() + d);
            },
        );

        // Configured initially, after 500 ms stale status, and after the transient read error.
        assert_eq!(configs, 3);
        // Second backoff was reset back to 1 s (not 2 s) because 6 >= 5 good samples arrived!
        assert_eq!(backoff_sleeps, vec![Duration::from_secs(1), Duration::from_secs(1)]);
    }
}
