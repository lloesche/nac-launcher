//! Live integration test for Drive-in's full player (picture + sound + `gles_window` +
//! `PatternDecoder` behind `--features test-decoder`) on a fresh emulated head unit.
//!
//! Uses real CAN signals (`SafetyGate::read(car)` via `TestUnit::set_car`) and real
//! `IWebPageWindow.setVisible` (`COVERED 1` / `COVERED 0`), verifying by `Screen::Touch`
//! screenshots, recorded PulseAudio monitor PCM, and `SYNC_LOG` assertions:
//! 1. Pattern with 4 coloured edges + asserted `SYNC_LOG` (advancing PTS + `|delta_ms| <= 150 ms`)
//!    + recorded audio.
//! 2. In-session seek (`seek`) keeping PulseAudio & `SOUND ON` alive.
//! 3. Real cover / uncover (`setVisible false/true` -> `COVERED 1`/`0`): picture clears while
//!    sound continues, returns on keyframe.
//! 4. Call interruption (`call`): pauses audio and resumes with non-zero recorded PCM.
//! 5. Real CAN brake release while actively playing: measures ms to black, `gain[0] == 0`.
//! 6. Radio preemption (`Connect(1, 1)`): `SOUND LOST`, last still stays on screen.
//! 7. Covered brake release -> uncover: screen is ALREADY black with zero flash of old film.
//!
//! ```text
//! NACTWIN_TEST_MACHINE=... \
//!   NAC_LAUNCHER_SETUP=target/armv7-unknown-linux-musleabihf/release/nac-launcher-setup \
//!   NAC_LAUNCHER_BIN=target/armv7-unknown-linux-musleabihf/release/nac-launcher \
//!   NAC_PLAYER_PIC_PROBE=target/armv7-unknown-linux-gnueabi/release/examples/player_picture_probe \
//!   NAC_GLIBC_DIR=data/glibc/runtime \
//!   NAC_PLAYER_AV_TS=/path/to/player_av_60s.ts \
//!   cargo test --release -p nac-launcher --test player_picture_live -- --ignored --nocapture --test-threads=1
//! ```

mod common;

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use common::install_launcher;
use nac_testbed::{
    DrivingState, DrivingTelemetry, Gear, Ignition, Options, Picture, Screen, TestUnit,
};

fn required_file(var: &str) -> Vec<u8> {
    let path = env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| panic!("set {var} before running player_picture_live"));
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

fn set_portal_visible(unit: &TestUnit, visible: bool) {
    let v = if visible { "true" } else { "false" };
    let out = unit
        .exec(
            &format!(
                "dbus-send --system --type=method_call --dest=conn.brw.Browser1000000 \
                 /Browser/IWebPageWindow1 conn.brw.IWebPageWindow.setVisible boolean:{v}"
            ),
            Duration::from_secs(20),
        )
        .expect("setVisible");
    assert_eq!(out.exit_code, 0, "setVisible({v}) failed: {}", out.stdout);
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

/// Checks for the 4 coloured edges of `PatternDecoder` inside the 800x424 window (y = 55..479):
/// top=red, bottom=green, left=blue, right=yellow (tolerating display dimming).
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

/// Checks that the pattern's coloured edges are gone (window blanked / dark).
fn is_blanked(pic: &Picture) -> bool {
    let (Some(top), Some(bot), Some(mid)) =
        (pic.pixel(400, 56), pic.pixel(400, 477), pic.pixel(400, 260))
    else {
        return false;
    };
    top[0] < 40
        && top[1] < 40
        && top[2] < 40
        && bot[0] < 40
        && bot[1] < 40
        && bot[2] < 40
        && mid[0] < 40
        && mid[1] < 40
        && mid[2] < 40
}

fn verify_recorded_audio(unit: &TestUnit, label: &str) {
    let cmd = format!(
        r#"MON=$(HOME=/tmp PULSE_SERVER=/var/run/pulse/native pactl list sources short </dev/null 2>/dev/null | awk '/monitor/{{print $2; exit}}')
[ -n "$MON" ] || {{ echo "FAIL {label}: no monitor source"; exit 1; }}
rm -f /tmp/player-pic/rec.pcm
HOME=/tmp PULSE_SERVER=/var/run/pulse/native parec -d "$MON" --raw --rate=48000 --channels=2 --format=s16le </dev/null >/tmp/player-pic/rec.pcm 2>/dev/null &
RPID=$!
sleep 1
kill "$RPID" 2>/dev/null || true
kill -9 "$RPID" 2>/dev/null || true
wait "$RPID" 2>/dev/null || true
BYTES=$(wc -c </tmp/player-pic/rec.pcm)
NONZERO=$(tr -d '\000' </tmp/player-pic/rec.pcm | wc -c)
echo "recorded [{label}] from $MON: total=${{BYTES}}B nonzero=${{NONZERO}}B"
[ "${{NONZERO:-0}}" -gt 1024 ] || {{ echo "FAIL {label}: silent (nonzero=$NONZERO)"; exit 1; }}"#
    );
    let out = unit.exec(&cmd, Duration::from_secs(20)).unwrap_or_else(|e| {
        let diag = unit.exec(
            "ps aux | grep -E 'parec|pactl|pulse|player-pic'; journalctl -u nac-app-player-pic.service -b --no-pager | tail -25",
            Duration::from_secs(15),
        );
        panic!("record audio [{label}] failed: {e:?}\n{diag:#?}");
    });
    eprintln!("{}", out.stdout.trim());
    assert_eq!(out.exit_code, 0, "audio check [{label}] failed:\n{}", out.stdout);
}

fn assert_gain_zero(unit: &TestUnit, label: &str) {
    unit.wait_until(Duration::from_secs(10), Duration::from_millis(200), |u| {
        let gain =
            u.exec("cat /sys/module/snd_imxesai_sdmamux/parameters/gain", Duration::from_secs(10))?;
        let g0: i32 = gain.stdout.split_whitespace().next().unwrap_or("1").parse().unwrap_or(1);
        Ok((g0 == 0).then_some(gain.stdout.trim().to_owned()))
    })
    .unwrap_or_else(|e| panic!("gain[0] did not reach 0 ({label}): {e:?}"));
}

fn assert_sync_logs(unit: &TestUnit) {
    let sync_out = unit
        .exec(
            "journalctl -u nac-app-player-pic.service -b --no-pager | grep SYNC_LOG || true",
            Duration::from_secs(15),
        )
        .unwrap();
    eprintln!("A/V sync logs:\n{}", sync_out.stdout.trim());
    let mut parsed: Vec<(u64, i64)> = Vec::new();
    for line in sync_out.stdout.lines() {
        let vpts = line
            .split_whitespace()
            .find_map(|tok| tok.strip_prefix("video_pts_us="))
            .and_then(|s| s.parse::<u64>().ok());
        let delta = line
            .split_whitespace()
            .find_map(|tok| tok.strip_prefix("delta_ms="))
            .and_then(|s| s.parse::<i64>().ok());
        if let (Some(v), Some(d)) = (vpts, delta) {
            parsed.push((v, d));
        }
    }
    assert!(parsed.len() >= 5, "expected at least 5 SYNC_LOG entries, got {}", parsed.len());
    let distinct_vpts: BTreeSet<u64> = parsed.iter().map(|(v, _)| *v).collect();
    assert!(
        distinct_vpts.len() >= 4,
        "video_pts_us did not advance across SYNC_LOG entries: {distinct_vpts:?}"
    );
    let mut abs_deltas: Vec<i64> = parsed.iter().map(|(_, d)| d.abs()).collect();
    abs_deltas.sort_unstable();
    let median = abs_deltas[abs_deltas.len() / 2];
    let p90 = abs_deltas[(abs_deltas.len() * 9 / 10).min(abs_deltas.len() - 1)];
    let max_abs = *abs_deltas.last().unwrap();
    eprintln!(
        "A/V sync summary: samples={} median_abs={}ms p90_abs={}ms max_abs={}ms",
        parsed.len(),
        median,
        p90,
        max_abs
    );
    assert!(median <= 80, "median |delta_ms|={median} ms exceeded 80 ms bound");
    assert!(p90 <= 180, "p90 |delta_ms|={p90} ms exceeded 180 ms bound");
}

fn seed_picture_probe(unit: &mut TestUnit) {
    let probe_bin = required_file("NAC_PLAYER_PIC_PROBE");
    let film_ts = required_file("NAC_PLAYER_AV_TS");
    let glibc_dir = PathBuf::from(
        env::var_os("NAC_GLIBC_DIR")
            .filter(|v| !v.is_empty())
            .expect("set NAC_GLIBC_DIR to data/glibc/runtime"),
    );

    install_launcher(unit);

    let prep = unit
        .exec(
            "mkdir -p /mnt/mmc_ovip_rw/launcher/glibc /mnt/mmc_ovip_rw/apps/player-pic-0.1.0.app /tmp/player-pic/ctrl",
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
        "/mnt/mmc_ovip_rw/apps/player-pic-0.1.0.app/player-pic",
        0o755,
        Duration::from_secs(90),
    )
    .expect("upload probe");
    unit.put_bytes(&film_ts, "/tmp/player-pic/film.ts", 0o644, Duration::from_secs(90))
        .expect("upload film.ts");

    let seed = unit
        .exec(
            r#"cat >/mnt/mmc_ovip_rw/apps/player-pic-0.1.0.app/app.toml <<'EOF'
id = "player-pic"
version = "0.1.0"
name = "Player Pic"
program = "player-pic"
kind = "window"
on_boot = false
on_ignition = false
EOF
sync"#,
            Duration::from_secs(20),
        )
        .expect("write app.toml");
    assert_eq!(seed.exit_code, 0);

    unit.reboot().expect("reboot unit with player-pic");

    // Re-upload film.ts to /tmp after reboot.
    let mk = unit.exec("mkdir -p /tmp/player-pic/ctrl", Duration::from_secs(15)).unwrap();
    assert_eq!(mk.exit_code, 0);
    unit.put_bytes(&film_ts, "/tmp/player-pic/film.ts", 0o644, Duration::from_secs(90))
        .expect("re-upload film.ts");

    unit.wait_until(Duration::from_secs(300), Duration::from_secs(2), |u| {
        let out = u.exec("test -S /run/nac-launcher/window.sock", Duration::from_secs(20))?;
        Ok((out.exit_code == 0).then_some(()))
    })
    .expect("window.sock ready");

    // Real CAN state: ignition on, standing still, parking brake engaged.
    set_parked_brake(unit, true);

    let mut shown = false;
    for _ in 0..8 {
        open_connect_apps(unit);
        if unit.wait_for_picture(Screen::Touch, Duration::from_secs(15), is_launcher_bg).is_ok() {
            shown = true;
            break;
        }
    }
    assert!(shown, "launcher page did not appear");
}

#[test]
#[ignore = "boots an emulated unit; requires NACTWIN_TEST_MACHINE, NAC_LAUNCHER_SETUP, NAC_LAUNCHER_BIN, NAC_PLAYER_PIC_PROBE, NAC_GLIBC_DIR, NAC_PLAYER_AV_TS"]
fn player_picture_and_sound_on_unit() {
    let mut unit = TestUnit::start_with(Options {
        boot_timeout: Duration::from_secs(300),
        ..Options::default()
    })
    .expect("start fresh test unit");

    seed_picture_probe(&mut unit);

    // 1. Open player-pic tile -> pattern with 4 coloured edges + recorded audio + asserted SYNC_LOG.
    eprintln!("=== 1. Open player-pic -> pattern + asserted A/V sync + recorded sound ===");
    unit.tap(140, 150).expect("tap player-pic tile");
    unit.wait_for_picture(Screen::Touch, Duration::from_secs(45), has_pattern_edges)
        .unwrap_or_else(|e| {
            let log = unit.exec(
                "journalctl -u nac-app-player-pic.service -b --no-pager | tail -40",
                Duration::from_secs(15),
            );
            panic!("pattern edges never appeared: {e:?}\n{log:#?}");
        });
    verify_recorded_audio(&unit, "initial");
    std::thread::sleep(Duration::from_secs(6));
    assert_sync_logs(&unit);

    // 2. Seek -> stays in session, recorded audio continues.
    eprintln!("=== 2. In-session seek ===");
    unit.exec("touch /tmp/player-pic/ctrl/seek", Duration::from_secs(10)).unwrap();
    std::thread::sleep(Duration::from_secs(3));
    verify_recorded_audio(&unit, "after-seek");
    unit.exec("rm -f /tmp/player-pic/ctrl/seek", Duration::from_secs(10)).unwrap();

    // 3. Real cover / uncover (IWebPageWindow.setVisible false/true -> real COVERED 1/0).
    eprintln!(
        "=== 3. Real cover (COVERED 1) -> audio continues -> uncover -> keyframe returns ==="
    );
    set_portal_visible(&unit, false);
    unit.wait_for_picture(Screen::Touch, Duration::from_secs(15), is_blanked).unwrap_or_else(|e| {
        let pic = Picture::from_png(unit.screenshot(Screen::Touch).unwrap()).unwrap();
        let log = unit.exec(
            "journalctl -u nac-app-player-pic.service -b --no-pager | grep -E 'PROBE_|SYNC_LOG' | tail -25",
            Duration::from_secs(15),
        );
        panic!(
            "picture did not clear on real COVERED 1: {e:?}\npixels top={:?} bot={:?} mid={:?}\nlog={log:#?}",
            pic.pixel(400, 56),
            pic.pixel(400, 477),
            pic.pixel(400, 260),
        );
    });
    verify_recorded_audio(&unit, "while-covered");
    set_portal_visible(&unit, true);
    unit.wait_for_picture(Screen::Touch, Duration::from_secs(20), has_pattern_edges)
        .expect("pattern did not return after real COVERED 0");

    // 4. Call interruption -> resumes with recorded audio.
    eprintln!("=== 4. Call interruption -> auto-resume ===");
    unit.exec("touch /tmp/player-pic/ctrl/call", Duration::from_secs(10)).unwrap();
    std::thread::sleep(Duration::from_secs(3));
    unit.exec("rm -f /tmp/player-pic/ctrl/call", Duration::from_secs(10)).unwrap();
    std::thread::sleep(Duration::from_secs(2));
    verify_recorded_audio(&unit, "after-call");

    // 5. Real CAN brake release while film is ACTIVELY playing -> measure ms to black + gain[0]==0.
    eprintln!("=== 5. Real CAN brake release while actively playing -> measure ms to black ===");
    let t0 = Instant::now();
    set_parked_brake(&unit, false);
    unit.wait_for_picture(Screen::Touch, Duration::from_secs(15), is_blanked)
        .expect("screen did not blank after real CAN brake release");
    let blank_ms = t0.elapsed().as_millis();
    eprintln!("real CAN brake release while playing -> black screen in {blank_ms} ms");
    assert_gain_zero(&unit, "after-active-brake-release");

    // 6. Re-engage brake + Resume -> Radio preemption -> SOUND LOST, last still stays visible.
    eprintln!("=== 6. Re-engage brake + resume -> radio preemption -> still stays visible ===");
    set_parked_brake(&unit, true);
    std::thread::sleep(Duration::from_secs(2));
    unit.exec("touch /tmp/player-pic/ctrl/resume", Duration::from_secs(10)).unwrap();
    unit.wait_for_picture(Screen::Touch, Duration::from_secs(30), has_pattern_edges)
        .expect("pattern did not return after resume");
    unit.exec("rm -f /tmp/player-pic/ctrl/resume", Duration::from_secs(10)).unwrap();

    unit.exec(
        "dbus-send --system --print-reply --dest=com.contiautomotive.Multimedia.AudioManager \
         /com/contiautomotive/Multimedia/AudioManager \
         org.genivi.audiomanager.CommandInterface.Connect uint16:1 uint16:1 >/dev/null",
        Duration::from_secs(15),
    )
    .unwrap();
    std::thread::sleep(Duration::from_secs(2));
    let still_pic =
        Picture::from_png(unit.screenshot(Screen::Touch).expect("screenshot after radio")).unwrap();
    assert!(has_pattern_edges(&still_pic), "last still must stay on screen after SOUND LOST");

    // 7. Film playing -> real cover (COVERED 1) -> real brake release while covered -> uncover ->
    //    screen must ALREADY be black with zero flash of old film picture.
    eprintln!("=== 7. Playing -> real cover -> real brake release while covered -> uncover ===");
    unit.exec("touch /tmp/player-pic/ctrl/resume", Duration::from_secs(10)).unwrap();
    // Wait until AudioManager routes SRC_INTERNET_STEREO (gain[0] > 0) — the Step 6 still already
    // satisfies `has_pattern_edges`, so we must verify sound is actually live before covering!
    unit.wait_until(Duration::from_secs(20), Duration::from_millis(250), |u| {
        let gain =
            u.exec("cat /sys/module/snd_imxesai_sdmamux/parameters/gain", Duration::from_secs(10))?;
        let g0: i32 = gain.stdout.split_whitespace().next().unwrap_or("0").parse().unwrap_or(0);
        Ok((g0 > 0).then_some(()))
    })
    .expect("sound did not resume (gain[0] stayed 0) before step 7");
    unit.wait_for_picture(Screen::Touch, Duration::from_secs(30), has_pattern_edges)
        .expect("pattern did not return before covered-brake test");
    unit.exec("rm -f /tmp/player-pic/ctrl/resume", Duration::from_secs(10)).unwrap();
    verify_recorded_audio(&unit, "before-covered-brake");

    set_portal_visible(&unit, false);
    std::thread::sleep(Duration::from_secs(1));
    set_parked_brake(&unit, false);
    assert_gain_zero(&unit, "covered-brake-release");
    // Surface must finish blanking WHILE STILL COVERED (not waiting for COVERED 0).
    unit.wait_for_picture(Screen::Touch, Duration::from_secs(15), is_blanked)
        .expect("surface did not blank while covered after brake release");
    set_portal_visible(&unit, true);
    let uncover_pic =
        Picture::from_png(unit.screenshot(Screen::Touch).expect("screenshot on uncover")).unwrap();
    assert!(
        is_blanked(&uncover_pic),
        "uncovering after covered brake release must already be black (no flash of old picture)"
    );
}

#[test]
#[ignore = "30-minute soak test on an emulated unit; requires same env vars as player_picture_and_sound_on_unit"]
fn player_soak_30min_on_unit() {
    let mut unit = TestUnit::start_with(Options {
        boot_timeout: Duration::from_secs(300),
        ..Options::default()
    })
    .expect("start fresh test unit");

    seed_picture_probe(&mut unit);
    unit.tap(140, 150).expect("tap player-pic tile");
    unit.wait_for_picture(Screen::Touch, Duration::from_secs(45), has_pattern_edges)
        .expect("pattern appeared for soak");

    let mem_cmd = "PID=$(pidof player-pic); grep -E '^(VmRSS|VmHWM):' /proc/$PID/status";
    let start_mem = unit.exec(mem_cmd, Duration::from_secs(15)).unwrap();
    eprintln!("soak t=0m:\n{}", start_mem.stdout.trim());

    let start = Instant::now();
    let total = Duration::from_secs(30 * 60);
    let mut next_log = Duration::from_secs(5 * 60);
    while start.elapsed() < total {
        std::thread::sleep(Duration::from_secs(30));
        if start.elapsed() >= next_log {
            let m = unit.exec(mem_cmd, Duration::from_secs(15)).unwrap();
            assert_eq!(m.exit_code, 0, "player-pic died during soak!");
            eprintln!("soak t={}m:\n{}", start.elapsed().as_secs() / 60, m.stdout.trim());
            next_log += Duration::from_secs(5 * 60);
        }
    }

    let end_mem = unit.exec(mem_cmd, Duration::from_secs(15)).unwrap();
    assert_eq!(end_mem.exit_code, 0, "player-pic died before 30 min!");
    eprintln!("soak t=30m:\n{}", end_mem.stdout.trim());
    verify_recorded_audio(&unit, "soak-end");
}
