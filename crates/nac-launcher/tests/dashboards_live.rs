//! End-to-end live integration test for `van-diesel` and `light-foot` started by the real
//! `nac-launcher` on an emulated Continental NAC head unit via `nac-testbed`.
//!
//! Installs `nac-launcher` via `nac-launcher-setup`, deploys the Debian 12 armel glibc 2.36
//! runtime and both dashboards in the versioned `.app` layout, lets the real launcher generate
//! their systemd units and start each dashboard, drives the emulated car through standstill,
//! sprint (0–100 and 80–120), coasting, full view, half view, pop-up, and ignition off/on,
//! waits for each top-screen picture to update instead of sleeping blindly, asserts every capture
//! is non-black, changed from the previous state, and shows live values rather than dashes, and
//! writes every PNG into a per-run output folder for inspection.
//!
//! ```text
//! NACTWIN_TEST_MACHINE=... \
//!   NAC_LAUNCHER_SETUP=target/armv7-unknown-linux-musleabi/release/nac-launcher-setup \
//!   NAC_LAUNCHER_BIN=target/armv7-unknown-linux-musleabi/release/nac-launcher \
//!   NAC_GLIBC_DIR=data/glibc/runtime \
//!   NAC_LIGHT_FOOT_BIN=target/armv7-unknown-linux-gnueabi/release/light-foot \
//!   NAC_VAN_DIESEL_BIN=target/armv7-unknown-linux-gnueabi/release/van-diesel \
//!   cargo test --release -p nac-launcher --test dashboards_live -- --ignored --nocapture --test-threads=1
//! ```

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nac_testbed::{
    ClusterDisplayMode, DrivingState, DrivingTelemetry, ForwardGear, Gear, Ignition, Options,
    Picture, Screen, TestUnit,
};

const WORKSPACE_ROOT: &str = env!("CARGO_MANIFEST_DIR");

fn repo_root() -> PathBuf {
    Path::new(WORKSPACE_ROOT).join("../..").canonicalize().expect("resolve workspace root")
}

fn required_binary(var: &str) -> Vec<u8> {
    let path = env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| panic!("set {var} to the ARMv7 binary path before running live tests"));
    fs::read(&path).unwrap_or_else(|err| panic!("read {} ({var}): {err}", path.display()))
}

fn app_assets_dir(id: &str, env_var: &str) -> PathBuf {
    env::var_os(env_var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| repo_root().join(format!("apps/{id}")))
}

fn glibc_runtime_dir() -> PathBuf {
    env::var_os("NAC_GLIBC_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| repo_root().join("data/glibc/runtime"))
}

fn run_shots_dir() -> PathBuf {
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let dir = match env::var_os("NAC_DASHBOARD_SHOTS_DIR").filter(|v| !v.is_empty()) {
        Some(base) => PathBuf::from(base).join(format!("run-{stamp}-{}", std::process::id())),
        None => env::temp_dir().join(format!("nac-dashboards-live-{stamp}-{}", std::process::id())),
    };
    fs::create_dir_all(&dir).expect("create per-run screenshots directory");
    dir
}

fn save_shot(dir: &Path, name: &str, pic: &Picture) {
    let path = dir.join(format!("{name}.png"));
    fs::write(&path, pic.png()).expect("write screenshot PNG");
    eprintln!(
        "[shot] {} ({}x{}, {} bytes)",
        path.display(),
        pic.width(),
        pic.height(),
        pic.png().len()
    );
}

fn wait_shot(
    unit: &TestUnit,
    shots_dir: &Path,
    name: &str,
    service: &str,
    timeout: Duration,
    predicate: impl FnMut(&Picture) -> bool,
) -> Picture {
    match unit.wait_for_picture(Screen::Cluster, timeout, predicate) {
        Ok(pic) => {
            save_shot(shots_dir, name, &pic);
            pic
        }
        Err(err) => {
            if let Ok(raw) = unit.screenshot(Screen::Cluster)
                && let Ok(pic) = Picture::from_png(raw)
            {
                save_shot(shots_dir, &format!("TIMEOUT-{name}"), &pic);
                eprintln!(
                    "[timeout-diag] {name}: is_black={} is_half={} lf_now_white={} lf_score_white={} vd_t1_white={} vd_t2_white={}",
                    pic.is_black(),
                    is_half_view(&pic),
                    count_pixels(&pic, 370, 70, 540, 140, is_primary_white),
                    count_pixels(&pic, 575, 220, 745, 290, is_primary_white),
                    count_pixels(&pic, 110, 345, 250, 390, is_primary_white),
                    count_pixels(&pic, 500, 345, 640, 390, is_primary_white),
                );
            }
            if let Ok(st) = unit.exec(
                &format!(
                    "SYSTEMD_PAGER=cat systemctl show --no-pager -p ActiveState,SubState,StatusText,Result {service}"
                ),
                Duration::from_secs(10),
            ) {
                eprintln!("[timeout-diag] {service}:\n{}", st.stdout);
            }
            if let Ok(j) = unit.exec(
                &format!("journalctl -u {service} -b --no-pager | tail -n 20"),
                Duration::from_secs(10),
            ) {
                eprintln!("[timeout-diag] {service} journal:\n{}", j.stdout);
            }
            if let Ok(wm) = unit.exec(
                "journalctl -u ovip-core-hm-windowmanager -b --no-pager | tail -n 25; echo '---prohibit---'; ls -la /run/prohibit_service_start 2>&1; echo '---vuc---'; journalctl -b --no-pager | grep -iE 'vuc|visual|shutdown|AppMode|0x2d7|cluster' | tail -n 25",
                Duration::from_secs(10),
            ) {
                eprintln!("[timeout-diag] wm/vuc:\n{}", wm.stdout);
            }
            panic!("{name} timed out: {err}");
        }
    }
}

/// Counts pixels inside `(x0..x1, y0..y1)` matching `pred(r, g, b)`.
fn count_pixels(
    pic: &Picture,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    pred: impl Fn(u8, u8, u8) -> bool,
) -> usize {
    let w = pic.width();
    let h = pic.height();
    let rgba = pic.rgba();
    let mut n = 0usize;
    for y in y0.min(h)..y1.min(h) {
        for x in x0.min(w)..x1.min(w) {
            let i = ((y * w + x) * 4) as usize;
            if pred(rgba[i], rgba[i + 1], rgba[i + 2]) {
                n += 1;
            }
        }
    }
    n
}

/// Primary bright readout text (`#f4faff`), distinct from dim unknown dashes (`#adc4db`).
fn is_primary_white(r: u8, g: u8, b: u8) -> bool {
    r >= 220 && g >= 230 && b >= 235
}

/// Amber (`#ffb46f`) for Light Foot's `Firm` band and Van Diesel's G-ball/peaks.
fn is_amber(r: u8, g: u8, b: u8) -> bool {
    r >= 220 && (140..=210).contains(&g) && b <= 140
}

/// Mint (`#72efbd`) for Light Foot's `Gentle` band and `>> Coasting` indicator (excludes blue `#69dcff`).
fn is_mint(r: u8, g: u8, b: u8) -> bool {
    r <= 145 && g >= 205 && (155..=215).contains(&b)
}

/// Blue (`#69dcff`) or red (`#ff615c`) or mint/amber active accent pixel.
fn is_accent(r: u8, g: u8, b: u8) -> bool {
    is_amber(r, g, b)
        || is_mint(r, g, b)
        || (r <= 135 && g >= 190 && b >= 220)
        || (r >= 220 && g <= 120 && b <= 120)
}

/// True when the cluster feed shows a 384×400 half-view (left half populated, right half black).
fn is_half_view(pic: &Picture) -> bool {
    let left_lit = count_pixels(pic, 0, 0, 384, 400, |r, g, b| r > 24 || g > 24 || b > 24);
    let right_lit = count_pixels(pic, 400, 0, 768, 400, |r, g, b| r > 12 || g > 12 || b > 12);
    left_lit > 5_000 && right_lit == 0
}

fn deploy_app(unit: &TestUnit, id: &str, assets_dir: &Path, bin: &[u8]) {
    let app_dir = format!("/mnt/mmc_ovip_rw/apps/{id}-0.1.0.app");
    let mk = unit.exec(&format!("mkdir -p {app_dir}"), Duration::from_secs(45)).expect("mkdir app");
    assert_eq!(mk.exit_code, 0, "mkdir {app_dir} failed: {}", mk.stdout);

    unit.put_bytes(bin, &format!("{app_dir}/{id}"), 0o755, Duration::from_secs(120))
        .expect("upload app binary");
    // The dashboards are started by hand. Here, the launcher starts them, so that no tap is needed.
    let app_toml = fs::read_to_string(assets_dir.join("app.toml"))
        .unwrap_or_else(|e| panic!("read {}/app.toml: {e}", assets_dir.display()))
        .replace("on_boot = false", "on_boot = true");
    unit.put_bytes(
        app_toml.as_bytes(),
        &format!("{app_dir}/app.toml"),
        0o644,
        Duration::from_secs(60),
    )
    .expect("upload app.toml");
    let icon = fs::read(assets_dir.join("icon.png"))
        .unwrap_or_else(|e| panic!("read {}/icon.png: {e}", assets_dir.display()));
    unit.put_bytes(&icon, &format!("{app_dir}/icon.png"), 0o644, Duration::from_secs(60))
        .expect("upload icon.png");
}

fn deploy_glibc(unit: &TestUnit, dir: &Path) {
    let mk = unit
        .exec("mkdir -p /mnt/mmc_ovip_rw/launcher/glibc", Duration::from_secs(45))
        .expect("mkdir glibc");
    assert_eq!(mk.exit_code, 0, "mkdir glibc failed: {}", mk.stdout);

    for entry in fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display())) {
        let entry = entry.expect("dir entry");
        if !entry.file_type().expect("file type").is_file() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let bytes = fs::read(entry.path()).expect("read glibc file");
        let mode = if name_str.contains("ld-linux")
            || name_str.ends_with(".so")
            || name_str.contains(".so.")
        {
            0o755
        } else {
            0o644
        };
        unit.put_bytes(
            &bytes,
            &format!("/mnt/mmc_ovip_rw/launcher/glibc/{name_str}"),
            mode,
            Duration::from_secs(120),
        )
        .expect("upload glibc file");
    }
}

fn wait_for_service_healthy(unit: &TestUnit, service: &str) {
    unit.wait_until(Duration::from_secs(120), Duration::from_secs(2), |u| {
        let Ok(out) = u.exec(
            &format!(
                "SYSTEMD_PAGER=cat systemctl show --no-pager -p ActiveState,SubState,StatusText {service}"
            ),
            Duration::from_secs(45),
        ) else {
            return Ok(None);
        };
        if out.exit_code == 0
            && out.stdout.contains("ActiveState=active")
            && out.stdout.lines().any(|l| l.trim() == "StatusText=")
        {
            Ok(Some(()))
        } else {
            Ok(None)
        }
    })
    .unwrap_or_else(|e| panic!("{service} did not become active and healthy: {e}"));
}

#[allow(clippy::too_many_arguments)]
fn set_driving(
    unit: &TestUnit,
    speed_kmh: f32,
    rpm: u16,
    gear: Gear,
    accel_pct: f32,
    instant_l100: Option<f32>,
    trip_l100: Option<f32>,
    range_km: u16,
    forward_g: f32,
    sideways_g: f32,
) {
    unit.set_car(|car| {
        let mut telemetry = DrivingTelemetry {
            rpm,
            accel_pedal: (accel_pct * 2.0).round() as u8,
            instant_consumption_tenths: instant_l100.map(|v| (v * 10.0).round() as u16),
            range_km,
            ..DrivingTelemetry::default()
        };
        telemetry.trip1.avg_consumption_tenths = trip_l100.map(|v| (v * 10.0).round() as u16);
        telemetry.trip1.avg_speed_kmh = Some(54);
        telemetry.trip1.distance_km = 12;

        car.set_driving(DrivingState {
            speed: (speed_kmh * 100.0).round() as u16,
            gear,
            handbrake: speed_kmh < 0.5,
            odometer: 123_450,
            telemetry,
        });
        car.set_acceleration(forward_g, sideways_g);
    })
    .expect("set_car driving");
}

#[test]
#[ignore = "boots an emulated unit; requires NACTWIN_TEST_MACHINE, NAC_LAUNCHER_SETUP, NAC_LAUNCHER_BIN, NAC_LIGHT_FOOT_BIN, NAC_VAN_DIESEL_BIN"]
fn launcher_runs_light_foot_and_van_diesel_on_top_screen() {
    let setup_bin = required_binary("NAC_LAUNCHER_SETUP");
    let launcher_bin = required_binary("NAC_LAUNCHER_BIN");
    let light_foot_bin = required_binary("NAC_LIGHT_FOOT_BIN");
    let van_diesel_bin = required_binary("NAC_VAN_DIESEL_BIN");
    let light_foot_dir = app_assets_dir("light-foot", "NAC_LIGHT_FOOT_DIR");
    let van_diesel_dir = app_assets_dir("van-diesel", "NAC_VAN_DIESEL_DIR");
    let glibc_dir = glibc_runtime_dir();
    let shots_dir = run_shots_dir();
    eprintln!("[live] screenshots will be saved to {}", shots_dir.display());

    let mut unit = TestUnit::start_with(Options {
        boot_timeout: Duration::from_secs(300),
        ..Options::default()
    })
    .expect("start fresh test unit");

    // 1. Install real nac-launcher via nac-launcher-setup (also swaps NAV/WMDM in windowmanager.conf).
    unit.put_bytes(&setup_bin, "/tmp/nac-launcher-setup-live", 0o700, Duration::from_secs(60))
        .expect("upload setup");
    unit.put_bytes(&launcher_bin, "/tmp/nac-launcher-live", 0o755, Duration::from_secs(60))
        .expect("upload launcher");
    let install = unit
        .exec(
            &format!(
                "/tmp/nac-launcher-setup-live install {} </tmp/nac-launcher-live",
                launcher_bin.len()
            ),
            Duration::from_secs(120),
        )
        .expect("install launcher");
    assert_eq!(install.exit_code, 0, "install failed:\n{}", install.stdout);

    // 2. Deploy glibc and both dashboards in the versioned .app layout; enable light-foot autostart.
    deploy_glibc(&unit, &glibc_dir);
    deploy_app(&unit, "light-foot", &light_foot_dir, &light_foot_bin);
    deploy_app(&unit, "van-diesel", &van_diesel_dir, &van_diesel_bin);
    let cfg = unit
        .exec(
            "mkdir -p /mnt/mmc_ovip_rw/settings && printf '[autostart]\\nlight-foot = true\\n' >/mnt/mmc_ovip_rw/settings/launcher.toml && sync",
            Duration::from_secs(60),
        )
        .expect("configure light-foot autostart");
    assert_eq!(cfg.exit_code, 0, "configure failed: {}", cfg.stdout);

    // --- Phase A: Light Foot started by the real nac-launcher ---
    unit.reboot().expect("reboot into real launcher (Light Foot)");
    wait_for_service_healthy(&unit, "nac-app-light-foot.service");

    unit.set_car(|car| {
        car.set_ignition(Ignition::On);
        car.set_cluster_display(ClusterDisplayMode::FullScreen);
    })
    .expect("ignition on + full screen");
    set_driving(&unit, 0.0, 850, Gear::Park, 0.0, None, None, 624, 0.0, 0.0);

    let lf_init = unit
        .wait_for_picture(Screen::Cluster, Duration::from_secs(45), |p| !p.is_black())
        .expect("Light Foot did not draw initial full-view frame");
    save_shot(&shots_dir, "01-light-foot-initial", &lf_init);

    // Wait until standstill accelerometer gravity calibration completes (gauge turns mint Gentle)
    // rather than sleeping blindly.
    let _lf_calibrated = wait_shot(
        &unit,
        &shots_dir,
        "01b-light-foot-calibrated",
        "nac-app-light-foot.service",
        Duration::from_secs(45),
        |p| count_pixels(p, 35, 30, 330, 310, is_mint) > 400,
    );

    // Full-view firm driving: Now 4.8, Trip 5.7, Range 624, steady 0.38 g cornering -> amber Firm
    // (pure lateral g keeps constant 15 m/s so AccelMotion never hits its 90 m/s speed clamp).
    set_driving(
        &unit,
        65.0,
        2100,
        Gear::Drive(ForwardGear::Fourth),
        20.0,
        Some(4.8),
        Some(5.7),
        624,
        0.0,
        0.38,
    );
    let lf_firm = wait_shot(
        &unit,
        &shots_dir,
        "02-light-foot-full-firm",
        "nac-app-light-foot.service",
        Duration::from_secs(45),
        |p| {
            *p != lf_init
                && count_pixels(p, 35, 30, 330, 310, is_amber) > 400
                && count_pixels(p, 370, 70, 540, 140, is_primary_white) > 150
                && count_pixels(p, 575, 70, 745, 140, is_primary_white) > 150
                && count_pixels(p, 370, 220, 540, 290, is_primary_white) > 150
        },
    );

    // Coasting (> 20 km/h, pedal 0%, consumption 0.0, gentle 0.05 g): wait for 5 s peak window to
    // clear so gauge turns mint Gentle and bottom bar shows `>> Coasting`.
    set_driving(
        &unit,
        70.0,
        1400,
        Gear::Drive(ForwardGear::Fifth),
        0.0,
        Some(0.0),
        Some(5.7),
        624,
        0.05,
        0.0,
    );
    let lf_coast = unit
        .wait_for_picture(Screen::Cluster, Duration::from_secs(45), |p| {
            *p != lf_firm
                && count_pixels(p, 35, 30, 330, 310, is_mint) > 400
                && count_pixels(p, 290, 340, 520, 390, is_mint) > 120
        })
        .expect("Light Foot full-view coasting picture did not show mint Gentle + Coasting");
    save_shot(&shots_dir, "03-light-foot-full-coasting", &lf_coast);

    // Half view (384×400) while coasting.
    unit.set_car(|car| car.set_cluster_display(ClusterDisplayMode::Window)).expect("half view");
    let lf_half = unit
        .wait_for_picture(Screen::Cluster, Duration::from_secs(45), |p| {
            *p != lf_coast
                && is_half_view(p)
                && count_pixels(p, 10, 15, 185, 185, is_mint) > 200
                && count_pixels(p, 90, 345, 300, 395, is_mint) > 120
        })
        .expect("Light Foot half-view coasting picture did not render");
    save_shot(&shots_dir, "04-light-foot-half-coasting", &lf_half);

    // Pop-up: verify service stays active while cluster requests pop-up, then return to full view.
    unit.set_car(|car| car.set_cluster_display(ClusterDisplayMode::PopUp)).expect("pop-up");
    thread::sleep(Duration::from_secs(2));
    wait_for_service_healthy(&unit, "nac-app-light-foot.service");

    // Verify returning from PopUp -> FullScreen works before cycling ignition.
    unit.set_car(|car| car.set_cluster_display(ClusterDisplayMode::FullScreen))
        .expect("return from pop-up to full screen");
    let lf_after_popup = wait_shot(
        &unit,
        &shots_dir,
        "04b-light-foot-after-popup",
        "nac-app-light-foot.service",
        Duration::from_secs(45),
        |p| *p != lf_half && !p.is_black() && !is_half_view(p),
    );

    // Ignition off while parked, then back on -> switch to full view and verify trip resets.
    set_driving(&unit, 0.0, 0, Gear::Park, 0.0, None, None, 624, 0.0, 0.0);
    unit.set_car(|car| car.set_ignition(Ignition::Off)).expect("ignition off");
    thread::sleep(Duration::from_secs(2));
    unit.set_car(|car| {
        car.set_ignition(Ignition::On);
        car.set_cluster_display(ClusterDisplayMode::FullScreen);
    })
    .expect("ignition on");
    let _lf_reset = wait_shot(
        &unit,
        &shots_dir,
        "05-light-foot-ign-reset",
        "nac-app-light-foot.service",
        Duration::from_secs(45),
        |p| {
            *p != lf_after_popup
                && !p.is_black()
                && !is_half_view(p)
                && count_pixels(p, 370, 70, 540, 140, is_primary_white) == 0
                && count_pixels(p, 575, 220, 745, 290, is_primary_white) == 0
        },
    );

    // --- Phase B: Van Diesel started by the real nac-launcher ---
    let cfg_vd = unit
        .exec(
            "printf '[autostart]\\nvan-diesel = true\\n' >/mnt/mmc_ovip_rw/settings/launcher.toml && sync",
            Duration::from_secs(60),
        )
        .expect("configure van-diesel autostart");
    assert_eq!(cfg_vd.exit_code, 0, "configure van-diesel failed: {}", cfg_vd.stdout);

    unit.reboot().expect("reboot into real launcher (Van Diesel)");
    wait_for_service_healthy(&unit, "nac-app-van-diesel.service");

    unit.set_car(|car| {
        car.set_ignition(Ignition::On);
        car.set_cluster_display(ClusterDisplayMode::FullScreen);
    })
    .expect("van-diesel ignition on + full screen");
    set_driving(&unit, 0.0, 850, Gear::Drive(ForwardGear::First), 0.0, None, None, 624, 0.0, 0.0);

    // Wait until standstill speed ("0") and calibrated G-ball (amber) are both live on screen.
    let vd_stand = unit
        .wait_for_picture(Screen::Cluster, Duration::from_secs(45), |p| {
            !p.is_black()
                && count_pixels(p, 120, 100, 310, 250, is_primary_white) > 500
                && count_pixels(p, 495, 105, 695, 300, is_amber) > 100
        })
        .expect("Van Diesel did not render standstill speed + calibrated G-ball");
    save_shot(&shots_dir, "06-van-diesel-standstill", &vd_stand);

    // Sprint 0 -> 125 km/h with forward + lateral acceleration (100 ms steps) so both 0–100 and
    // 80–120 timers complete cleanly and G-ball + peaks record acceleration and turn.
    for step in 1..=50 {
        let spd = (step as f32 * 2.5).min(125.0);
        let (gear, rpm) = match spd as u32 {
            0..=30 => (Gear::Drive(ForwardGear::First), 2200),
            31..=60 => (Gear::Drive(ForwardGear::Second), 2900),
            61..=90 => (Gear::Drive(ForwardGear::Third), 3400),
            91..=110 => (Gear::Drive(ForwardGear::Fourth), 3800),
            _ => (Gear::Drive(ForwardGear::Fifth), 4100),
        };
        set_driving(&unit, spd, rpm, gear, 90.0, Some(14.5), Some(8.2), 540, 0.45, 0.35);
        thread::sleep(Duration::from_millis(100));
    }
    // Gentle coasting/braking after sprint (note: braking while moving avoids standstill jump).
    set_driving(
        &unit,
        92.0,
        1900,
        Gear::Drive(ForwardGear::Fifth),
        0.0,
        Some(0.0),
        Some(8.2),
        540,
        -0.25,
        0.0,
    );

    let vd_sprint = unit
        .wait_for_picture(Screen::Cluster, Duration::from_secs(45), |p| {
            *p != vd_stand
                && count_pixels(p, 110, 345, 250, 390, is_primary_white) > 100
                && count_pixels(p, 500, 345, 640, 390, is_primary_white) > 100
                && count_pixels(p, 495, 105, 695, 300, is_amber) > 100
                && count_pixels(p, 0, 0, 768, 400, is_accent) > 500
        })
        .expect("Van Diesel full-view sprint picture did not render both timers and G-meter");
    save_shot(&shots_dir, "07-van-diesel-full-sprint", &vd_sprint);

    // Half view (384×400) holding both completed sprint results.
    unit.set_car(|car| car.set_cluster_display(ClusterDisplayMode::Window))
        .expect("van-diesel half");
    let vd_half = unit
        .wait_for_picture(Screen::Cluster, Duration::from_secs(45), |p| {
            *p != vd_sprint
                && is_half_view(p)
                && count_pixels(p, 15, 345, 160, 390, is_primary_white) > 100
                && count_pixels(p, 210, 345, 355, 390, is_primary_white) > 100
        })
        .expect("Van Diesel half-view sprint picture did not render both timers");
    save_shot(&shots_dir, "08-van-diesel-half-sprint", &vd_half);

    // Pop-up: verify service stays active while cluster requests pop-up, then return to full view.
    unit.set_car(|car| car.set_cluster_display(ClusterDisplayMode::PopUp))
        .expect("van-diesel pop-up");
    thread::sleep(Duration::from_secs(2));
    wait_for_service_healthy(&unit, "nac-app-van-diesel.service");

    unit.set_car(|car| car.set_cluster_display(ClusterDisplayMode::FullScreen))
        .expect("van-diesel return from pop-up to full screen");
    let vd_after_popup = wait_shot(
        &unit,
        &shots_dir,
        "08b-van-diesel-after-popup",
        "nac-app-van-diesel.service",
        Duration::from_secs(45),
        |p| *p != vd_half && !p.is_black() && !is_half_view(p),
    );

    // Ignition off while parked, then back on -> full view with reset trip timers (dim dashes).
    set_driving(&unit, 0.0, 0, Gear::Park, 0.0, None, None, 624, 0.0, 0.0);
    unit.set_car(|car| car.set_ignition(Ignition::Off)).expect("van-diesel ignition off");
    thread::sleep(Duration::from_secs(2));
    unit.set_car(|car| {
        car.set_ignition(Ignition::On);
        car.set_cluster_display(ClusterDisplayMode::FullScreen);
    })
    .expect("van-diesel ignition on");
    let _vd_reset = wait_shot(
        &unit,
        &shots_dir,
        "09-van-diesel-ign-reset",
        "nac-app-van-diesel.service",
        Duration::from_secs(45),
        |p| {
            *p != vd_after_popup
                && !p.is_black()
                && !is_half_view(p)
                && count_pixels(p, 110, 345, 250, 390, is_primary_white) == 0
                && count_pixels(p, 500, 345, 640, 390, is_primary_white) == 0
        },
    );

    // Verify launcher journal had zero LoadFailed or memory-limit kills.
    let journal = unit
        .exec("journalctl -u ovip-pi-wb-0-0.service -b --no-pager", Duration::from_secs(45))
        .expect("read launcher journal");
    assert!(
        !journal.stdout.contains("failed to load"),
        "LoadFailed in journal:\n{}",
        journal.stdout
    );
    assert!(
        !journal.stdout.contains("memory limit"),
        "memory-limit kill in journal:\n{}",
        journal.stdout
    );
}
