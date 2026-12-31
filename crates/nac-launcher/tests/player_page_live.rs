//! Live touchscreen integration test for Drive-in's playback controls page on an emulated unit.
//!
//! Exercises the complete user flow strictly by touching the screen and toggling real CAN signals:
//! 1. Tap film tile -> film starts with 4 coloured pattern edges + controls overlay + recorded audio.
//! 2. Tap picture -> controls hide (`playing-basic`).
//! 3. Tap picture -> controls appear -> tap Pause -> paused.
//! 4. Tap Play -> resumes -> jump to two positions on the seek bar by tapping it.
//! 5. Real CAN parking brake release -> `parked-only` (video blanked, `gain[0] == 0`).
//! 6. Re-engage brake -> `resume` on black (never auto-playing!) -> tap Resume -> playback returns.
//! 7. Tap Back -> stops playback (`gain[0] == 0`) and returns to the library screen.
//!
//! ```text
//! NACTWIN_TEST_MACHINE=... \
//!   NAC_LAUNCHER_SETUP=target/armv7-unknown-linux-musleabihf/release/nac-launcher-setup \
//!   NAC_LAUNCHER_BIN=target/armv7-unknown-linux-musleabihf/release/nac-launcher \
//!   NAC_PLAYER_PAGE_PROBE=target/armv7-unknown-linux-gnueabi/release/examples/player_page_probe \
//!   NAC_GLIBC_DIR=data/glibc/runtime \
//!   NAC_PLAYER_AV_TS=/path/to/player_av_60s.ts \
//!   cargo test --release -p nac-launcher --test player_page_live -- --ignored --nocapture --test-threads=1
//! ```

mod common;

use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use common::install_launcher;
use nac_testbed::{
    DrivingState, DrivingTelemetry, Gear, Ignition, Options, Picture, Screen, TestUnit,
};

/// Window Y offset below the native 55 px status bar.
const WIN_Y: u16 = 55;

fn required_file(var: &str) -> Vec<u8> {
    let path = env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| panic!("set {var} before running player_page_live"));
    fs::read(&path).unwrap_or_else(|err| panic!("read {} ({var}): {err}", path.display()))
}

fn open_connect_apps(unit: &TestUnit) {
    let _ = unit.exec(
        "dbus-send --system --print-reply --dest=com.ovip.hmi.PortalBrowserService \
         /OPortalBrowserHMIService \
         com.ovip.hmi.PortalBrowserHMIService.sltShowPortalBrowserScreen int32:0 >/dev/null 2>&1 || true",
        Duration::from_secs(20),
    );
}

fn set_parked_brake(unit: &TestUnit, handbrake: bool) {
    unit.set_car(|car| {
        car.set_ignition(Ignition::On);
        car.set_driving(DrivingState {
            speed: 0,
            gear: Gear::Neutral,
            handbrake,
            odometer: 123_450,
            telemetry: DrivingTelemetry::default(),
        });
    })
    .expect("set_car handbrake");
}

fn is_launcher_bg(pic: &Picture) -> bool {
    let Some([r, g, b, _]) = pic.pixel(400, 320) else { return false };
    r <= 40 && g <= 55 && (25..=70).contains(&b)
}

fn has_library_tile(pic: &Picture) -> bool {
    // Distinct orange film tile (#ee8822) at window (100..260, 100..220) -> screen (180, 215).
    let Some([r, g, b, _]) = pic.pixel(180, u32::from(WIN_Y) + 160) else { return false };
    r > 150 && g > 70 && r > b.saturating_add(90)
}

fn has_pattern_edges(pic: &Picture) -> bool {
    let (Some(top), Some(bot), Some(left), Some(right)) =
        (pic.pixel(400, 57), pic.pixel(400, 476), pic.pixel(2, 260), pic.pixel(797, 260))
    else {
        return false;
    };
    let is_red =
        top[0] > 90 && top[0] > top[1].saturating_add(40) && top[0] > top[2].saturating_add(40);
    let is_green =
        bot[1] > 80 && bot[1] > bot[0].saturating_add(30) && bot[1] > bot[2].saturating_add(30);
    let is_blue = left[2] > 80
        && left[2] > left[0].saturating_add(30)
        && left[2] > left[1].saturating_add(30);
    let is_yellow = right[0] > 90 && right[1] > 90 && right[2] < 80;
    is_red && is_green && is_blue && is_yellow
}

/// Checks for the cyan Play/Pause circle at window `(400, 365)` (screen `(400, 420)`),
/// tolerating head-unit display dimming.
fn has_play_pause_circle(pic: &Picture) -> bool {
    // Sample edge of circle (offset 20 px right of center, clear of pause bars/play triangle).
    let Some([r, g, b, _]) = pic.pixel(420, u32::from(WIN_Y) + 365) else { return false };
    g > 90 && b > 110 && b > r.saturating_add(35)
}

/// Checks for the cyan Resume button at window `[307, 183, 186, 58]` (edge pixel `(325, 200)`),
/// tolerating head-unit display dimming.
fn has_resume_button(pic: &Picture) -> bool {
    let Some([r, g, b, _]) = pic.pixel(325, u32::from(WIN_Y) + 200) else { return false };
    g > 90 && b > 110 && b > r.saturating_add(35)
}

fn is_no_video(pic: &Picture) -> bool {
    !has_pattern_edges(pic)
}

fn assert_gain(unit: &TestUnit, want_nonzero: bool, label: &str) {
    unit.wait_until(Duration::from_secs(15), Duration::from_millis(250), |u| {
        let gain =
            u.exec("cat /sys/module/snd_imxesai_sdmamux/parameters/gain", Duration::from_secs(10))?;
        let g0: i32 = gain.stdout.split_whitespace().next().unwrap_or("0").parse().unwrap_or(0);
        let ok = if want_nonzero { g0 > 0 } else { g0 == 0 };
        Ok(ok.then_some(()))
    })
    .unwrap_or_else(|e| panic!("gain check ({label}, nonzero={want_nonzero}) failed: {e:?}"));
}

fn verify_recorded_audio(unit: &TestUnit, label: &str) {
    let cmd = format!(
        r#"MON=$(HOME=/tmp PULSE_SERVER=/var/run/pulse/native pactl list sources short </dev/null 2>/dev/null | awk '/monitor/{{print $2; exit}}')
[ -n "$MON" ] || {{ echo "FAIL {label}: no monitor source"; exit 1; }}
rm -f /tmp/player-page/rec.pcm
HOME=/tmp PULSE_SERVER=/var/run/pulse/native parec -d "$MON" --raw --rate=48000 --channels=2 --format=s16le </dev/null >/tmp/player-page/rec.pcm 2>/dev/null &
RPID=$!
sleep 1
kill "$RPID" 2>/dev/null || true
kill -9 "$RPID" 2>/dev/null || true
wait "$RPID" 2>/dev/null || true
BYTES=$(wc -c </tmp/player-page/rec.pcm)
NONZERO=$(tr -d '\000' </tmp/player-page/rec.pcm | wc -c)
echo "recorded [{label}] from $MON: total=${{BYTES}}B nonzero=${{NONZERO}}B"
[ "${{NONZERO:-0}}" -gt 1024 ] || {{ echo "FAIL {label}: silent (nonzero=$NONZERO)"; exit 1; }}"#
    );
    let out = unit.exec(&cmd, Duration::from_secs(40)).expect("record audio");
    eprintln!("{}", out.stdout.trim());
    assert_eq!(out.exit_code, 0, "audio check [{label}] failed:\n{}", out.stdout);
}

#[test]
#[ignore = "boots an emulated unit; requires NACTWIN_TEST_MACHINE, NAC_LAUNCHER_SETUP, NAC_LAUNCHER_BIN, NAC_PLAYER_PAGE_PROBE, NAC_GLIBC_DIR, NAC_PLAYER_AV_TS"]
fn player_page_touch_flow_on_unit() {
    let probe_bin = required_file("NAC_PLAYER_PAGE_PROBE");
    let film_ts = required_file("NAC_PLAYER_AV_TS");
    let glibc_dir = PathBuf::from(
        env::var_os("NAC_GLIBC_DIR")
            .filter(|v| !v.is_empty())
            .expect("set NAC_GLIBC_DIR to data/glibc/runtime"),
    );

    let mut unit = TestUnit::start_with(Options {
        boot_timeout: Duration::from_secs(300),
        ..Options::default()
    })
    .expect("start fresh test unit");

    install_launcher(&unit);

    let prep = unit
        .exec(
            "mkdir -p /mnt/mmc_ovip_rw/launcher/glibc /mnt/mmc_ovip_rw/apps/player-page-0.1.0.app /tmp/player-page",
            Duration::from_secs(20),
        )
        .expect("mkdir");
    assert_eq!(prep.exit_code, 0);

    for entry in fs::read_dir(&glibc_dir).expect("read NAC_GLIBC_DIR") {
        let entry = entry.expect("glibc entry");
        if !entry.file_type().expect("ft").is_file() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let mode = if name_str.contains("ld-linux") { 0o755 } else { 0o644 };
        let bytes = fs::read(entry.path()).expect("read glibc file");
        unit.put_bytes(
            &bytes,
            &format!("/mnt/mmc_ovip_rw/launcher/glibc/{name_str}"),
            mode,
            Duration::from_secs(90),
        )
        .expect("upload glibc file");
    }

    unit.put_bytes(
        &probe_bin,
        "/mnt/mmc_ovip_rw/apps/player-page-0.1.0.app/player-page",
        0o755,
        Duration::from_secs(90),
    )
    .expect("upload probe");

    let seed = unit
        .exec(
            r#"cat >/mnt/mmc_ovip_rw/apps/player-page-0.1.0.app/app.toml <<'EOF'
id = "player-page"
version = "0.1.0"
name = "Player Page"
program = "player-page"
kind = "window"
on_boot = false
on_ignition = false
EOF
sync"#,
            Duration::from_secs(20),
        )
        .expect("write app.toml");
    assert_eq!(seed.exit_code, 0);

    unit.reboot().expect("reboot unit with player-page");

    let mk = unit.exec("mkdir -p /tmp/player-page", Duration::from_secs(15)).unwrap();
    assert_eq!(mk.exit_code, 0);
    unit.put_bytes(&film_ts, "/tmp/player-page/film.ts", 0o644, Duration::from_secs(90))
        .expect("upload film.ts");

    unit.wait_until(Duration::from_secs(300), Duration::from_secs(2), |u| {
        let out = u.exec("test -S /run/nac-launcher/window.sock", Duration::from_secs(20))?;
        Ok((out.exit_code == 0).then_some(()))
    })
    .expect("window.sock ready");

    set_parked_brake(&unit, true);

    let mut shown = false;
    for _ in 0..8 {
        open_connect_apps(&unit);
        if unit.wait_for_picture(Screen::Touch, Duration::from_secs(15), is_launcher_bg).is_ok() {
            shown = true;
            break;
        }
    }
    assert!(shown, "launcher page did not appear");

    // 1. Open player-page app -> tap film tile -> playback starts with controls + sound.
    eprintln!("=== 1. Open app & tap film tile -> starts with controls + sound ===");
    unit.tap(140, 150).expect("tap player-page app tile");
    unit.wait_for_picture(Screen::Touch, Duration::from_secs(45), has_library_tile)
        .expect("library tile did not appear");
    // Give SensorFramework a moment to deliver the initial CAN safety signals after boot.
    std::thread::sleep(Duration::from_secs(4));
    unit.tap(180, WIN_Y + 160).expect("tap film tile");
    unit.wait_for_picture(Screen::Touch, Duration::from_secs(45), has_pattern_edges).unwrap_or_else(
        |e| {
            let log = unit
                .exec(
                    "journalctl -u nac-app-player-page.service -u nac-launcher.service -b --no-pager | tail -50",
                    Duration::from_secs(15),
                )
                .map(|o| o.stdout)
                .unwrap_or_default();
            panic!("film picture did not appear: {e:?}\n--- journal ---\n{log}");
        },
    );
    assert_gain(&unit, true, "after-start");
    verify_recorded_audio(&unit, "playing");

    // 2. Verify controls auto-hide -> tap picture to reveal controls -> tap Pause (controls stay
    //    visible while paused, keeping the software-GLES worker idle for seek taps).
    eprintln!("=== 2. Hide controls -> tap to show -> pause -> seek x2 -> resume ===");
    unit.wait_for_picture(Screen::Touch, Duration::from_secs(15), |p| {
        has_pattern_edges(p) && !has_play_pause_circle(p)
    })
    .expect("controls did not hide");

    unit.tap(400, WIN_Y + 180).expect("tap picture to reveal controls");
    std::thread::sleep(Duration::from_millis(300));
    unit.tap(400, WIN_Y + 365).expect("tap pause");
    unit.wait_for_picture(Screen::Touch, Duration::from_secs(30), has_play_pause_circle)
        .expect("paused controls overlay did not appear");

    // 3. Jump by tapping two distinct points on the seek bar while controls are visible.
    unit.tap(400, WIN_Y + 296).expect("tap seek bar (middle)");
    std::thread::sleep(Duration::from_millis(800));
    unit.tap(540, WIN_Y + 296).expect("tap seek bar (forward)");
    std::thread::sleep(Duration::from_millis(800));

    // 4. Tap Play to resume playback, wait for controls to auto-hide (so software GLES is idle),
    //    and verify sound returns.
    unit.tap(400, WIN_Y + 365).expect("tap play/resume");
    unit.wait_for_picture(Screen::Touch, Duration::from_secs(30), |p| {
        has_pattern_edges(p) && !has_play_pause_circle(p)
    })
    .expect("playback did not resume and auto-hide controls");
    verify_recorded_audio(&unit, "after-pause-seek-resume");

    // Verify journal recorded both Pause, Resume, and >= 2 Seeks from real touches!
    let cmds = unit
        .exec(
            "journalctl -u nac-app-player-page.service -b --no-pager | grep PAGE_CMD || true",
            Duration::from_secs(15),
        )
        .unwrap();
    eprintln!("Recorded touch commands:\n{}", cmds.stdout.trim());
    assert!(cmds.stdout.contains("PAGE_CMD=Pause"), "missing Pause command");
    assert!(cmds.stdout.contains("PAGE_CMD=Resume"), "missing Resume command");
    assert!(
        cmds.stdout.matches("PAGE_CMD=Seek(").count() >= 2,
        "expected >= 2 Seek commands (two seek-bar taps)"
    );

    // 5. Real CAN brake release -> parked-only (video gone, gain[0]==0).
    eprintln!("=== 4. Brake release -> parked-only -> brake on -> Resume on black ===");
    set_parked_brake(&unit, false);
    unit.wait_for_picture(Screen::Touch, Duration::from_secs(15), is_no_video)
        .expect("video did not blank on brake release");
    assert_gain(&unit, false, "after-brake-release");

    // 6. Re-engage brake -> Resume button on black (never auto-playing!) -> tap Resume.
    set_parked_brake(&unit, true);
    unit.wait_for_picture(Screen::Touch, Duration::from_secs(15), has_resume_button)
        .expect("Resume button did not appear after brake re-engaged");
    assert_gain(&unit, false, "must-not-auto-play-on-brake-reengage");
    unit.tap(400, WIN_Y + 212).expect("tap Resume button");
    unit.wait_for_picture(Screen::Touch, Duration::from_secs(30), has_pattern_edges)
        .expect("film did not resume after tapping Resume");
    assert_gain(&unit, true, "after-resume");
    verify_recorded_audio(&unit, "after-brake-resume");

    // 7. Tap Back -> stops playback (gain[0]==0) and returns to library screen.
    eprintln!("=== 5. Tap Back -> stops playback and returns to library ===");
    unit.wait_for_picture(Screen::Touch, Duration::from_secs(20), |p| {
        has_pattern_edges(p) && !has_play_pause_circle(p)
    })
    .expect("controls did not auto-hide before Back");
    unit.tap(400, WIN_Y + 180).expect("reveal controls before Back");
    std::thread::sleep(Duration::from_millis(300));
    unit.tap(400, WIN_Y + 365).expect("pause before Back so controls stay visible");
    unit.wait_for_picture(Screen::Touch, Duration::from_secs(30), has_play_pause_circle)
        .expect("paused controls visible before Back");
    unit.tap(36, WIN_Y + 35).expect("tap Back");
    unit.wait_for_picture(Screen::Touch, Duration::from_secs(25), has_library_tile)
        .expect("did not return to library after tapping Back");
    assert_gain(&unit, false, "after-back");

    let st = unit
        .exec(
            "SYSTEMD_PAGER=cat systemctl show --no-pager -p ActiveState nac-app-player-page.service",
            Duration::from_secs(15),
        )
        .unwrap();
    eprintln!("Service state: {}", st.stdout.trim());
    assert!(st.stdout.contains("ActiveState=active"));
}
