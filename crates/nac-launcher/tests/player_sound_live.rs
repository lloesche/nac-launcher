//! Live integration test for Drive-in's player sound pipeline on a fresh emulated head unit:
//! fake Plex HLS (HTTPS) -> `TsDemuxer` -> `AacDecoder` (`symphonia`) -> corked `PulseOutput`
//! (`application.process.binary=internet`) -> `nac-launcher` (`SOUND ON` / `SOUND PLAYING` /
//! `SOUND LOST` / `SOUND OFF`).
//!
//! Includes a 20 s user pause and a 20 s call interruption, verifying actual non-zero recorded PCM
//! energy from PulseAudio's sink monitor afterwards (not `gain` alone), plus radio preemption and
//! 0 ms brake-release stop. Runs completely from `/tmp` (zero eMMC writes).
//!
//! ```text
//! NACTWIN_TEST_MACHINE=... \
//!   NAC_LAUNCHER_BIN=target/armv7-unknown-linux-musleabihf/release/nac-launcher \
//!   NAC_PLAYER_SOUND_PROBE=target/armv7-unknown-linux-gnueabi/release/examples/player_sound_probe \
//!   NAC_GLIBC_DIR=data/glibc/runtime \
//!   NAC_PLAYER_TEST_TS=/path/to/test.ts \
//!   cargo test --release -p nac-launcher --test player_sound_live -- --ignored --nocapture --test-threads=1
//! ```

use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use nac_testbed::{Options, TestUnit};

fn required_file(var: &str) -> Vec<u8> {
    let path = env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| panic!("set {var} before running player_sound_live"));
    fs::read(&path).unwrap_or_else(|err| panic!("read {} ({var}): {err}", path.display()))
}

#[test]
#[ignore = "boots an emulated unit; requires NACTWIN_TEST_MACHINE, NAC_LAUNCHER_BIN, NAC_PLAYER_SOUND_PROBE, NAC_GLIBC_DIR, NAC_PLAYER_TEST_TS"]
fn player_hls_aac_pulse_and_sound_lifecycle_on_unit() {
    let launcher_bin = required_file("NAC_LAUNCHER_BIN");
    let probe_bin = required_file("NAC_PLAYER_SOUND_PROBE");
    let test_ts = required_file("NAC_PLAYER_TEST_TS");
    let glibc_dir = PathBuf::from(
        env::var_os("NAC_GLIBC_DIR")
            .filter(|v| !v.is_empty())
            .expect("set NAC_GLIBC_DIR to data/glibc/runtime"),
    );

    let unit = TestUnit::start_with(Options {
        boot_timeout: Duration::from_secs(300),
        ..Options::default()
    })
    .expect("start fresh test unit");

    let prep = unit
        .exec(
            "mkdir -p /tmp/player-sound/ctrl1 /tmp/player-sound/ctrl2 /tmp/player-sound/glibc",
            Duration::from_secs(15),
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
            &format!("/tmp/player-sound/glibc/{name_str}"),
            mode,
            Duration::from_secs(90),
        )
        .expect("upload glibc file");
    }

    unit.put_bytes(&launcher_bin, "/tmp/player-sound/nac-launcher", 0o755, Duration::from_secs(90))
        .expect("upload nac-launcher");
    unit.put_bytes(
        &probe_bin,
        "/tmp/player-sound/player_sound_probe",
        0o755,
        Duration::from_secs(90),
    )
    .expect("upload player_sound_probe");
    unit.put_bytes(&test_ts, "/tmp/player-sound/test.ts", 0o644, Duration::from_secs(90))
        .expect("upload test.ts");

    let script = r#"#!/bin/sh
set -e
LD=/tmp/player-sound/glibc/ld-linux.so.3
LIBPATH=/tmp/player-sound/glibc:/usr/lib:/lib
PROBE=/tmp/player-sound/player_sound_probe
TS=/tmp/player-sound/test.ts
Q_CONNS='dbus-send --system --print-reply --dest=com.contiautomotive.Multimedia.AudioManager /com/contiautomotive/Multimedia/AudioManager org.genivi.audiomanager.CommandInterface.GetListMainConnections'

query_conns() {
    $Q_CONNS
}

has_src_state() {
    OUT=$(query_conns) || return 2
    printf '%s\n' "$OUT" | awk -v target="$1" -v want_st="$2" '
        $1 == "struct" { q = 0; n = 0; src = -1; next }
        $1 == "uint16" { q++; if (q == 2) src = $2 }
        $1 == "int16"  { n++; if (n == 2 && src == target && (want_st == "" || $2 == want_st)) found = 1 }
        END { exit(found ? 0 : 1) }
    '
}

wait_src54_connected() {
    for i in $(seq 1 60); do
        if has_src_state 54 2; then return 0; fi
        sleep 0.2
    done
    return 1
}

wait_radio_back() {
    for i in $(seq 1 50); do
        if ! has_src_state 54 "" && has_src_state 1 ""; then return 0; fi
        sleep 0.2
    done
    return 1
}

wait_log_match() {
    FILE="$1"
    PAT="$2"
    for i in $(seq 1 60); do
        if grep -qE "$PAT" "$FILE" 2>/dev/null; then return 0; fi
        sleep 0.2
    done
    return 1
}

# Records ~0.5 s from the active sink's PulseAudio monitor and checks that actual non-zero PCM
# samples are flowing (proving audible output, not just AudioManager gain).
verify_recorded_audio() {
    LABEL="$1"
    MON=$(HOME=/tmp PULSE_SERVER=/var/run/pulse/native pactl list sources short 2>/dev/null | awk '/monitor/{print $2; exit}')
    [ -n "$MON" ] || { echo "FAIL $LABEL: no PulseAudio monitor source found"; exit 1; }
    rm -f /tmp/player-sound/rec.pcm
    HOME=/tmp PULSE_SERVER=/var/run/pulse/native parec -d "$MON" --raw --rate=48000 --channels=2 --format=s16le >/tmp/player-sound/rec.pcm 2>/dev/null &
    RPID=$!
    sleep 1
    kill "$RPID" 2>/dev/null || true
    wait "$RPID" 2>/dev/null || true
    BYTES=$(wc -c </tmp/player-sound/rec.pcm)
    NONZERO=$(tr -d '\000' </tmp/player-sound/rec.pcm | wc -c)
    echo "recorded [$LABEL] from $MON: total=${BYTES}B nonzero=${NONZERO}B"
    [ "${NONZERO:-0}" -gt 1024 ] || { echo "FAIL $LABEL: recorded audio is silent (nonzero=$NONZERO)"; exit 1; }
}

systemctl stop ovip-pi-wb-0-0.service 2>/dev/null || true
rm -f /run/nac-launcher/window.sock
/tmp/player-sound/nac-launcher >/tmp/player-sound/launcher.log 2>&1 </dev/null &
LPID=$!
for i in $(seq 1 40); do
    [ -S /run/nac-launcher/window.sock ] && break
    sleep 0.2
done
[ -S /run/nac-launcher/window.sock ] || { echo "FAIL: window.sock missing"; cat /tmp/player-sound/launcher.log; exit 1; }
sleep 1

echo "=== 1. HLS -> AAC -> PulseAudio -> 20s pause -> 20s call -> recorded audio -> radio preemption ==="
rm -rf /tmp/player-sound/ctrl1/*
HOME=/tmp PULSE_SERVER=/var/run/pulse/native "$LD" --inhibit-rpath "" --library-path "$LIBPATH" "$PROBE" "$TS" /tmp/player-sound/ctrl1 >/tmp/player-sound/p1.log 2>&1 &
P1=$!

wait_log_match /tmp/player-sound/p1.log "SOUND_PLAYING" || {
    echo "FAIL 1a: did not reach SOUND_PLAYING"
    cat /tmp/player-sound/p1.log
    cat /tmp/player-sound/launcher.log
    query_conns || true
    exit 1
}
wait_src54_connected || { echo "FAIL 1b: src 54 not CS_CONNECTED"; query_conns; exit 1; }
wait_log_match /tmp/player-sound/p1.log "PCM_CLOCK=" || { echo "FAIL 1c: PCM clock never advanced"; cat /tmp/player-sound/p1.log; exit 1; }
verify_recorded_audio "initial"

echo "--- 20 s user pause ---"
touch /tmp/player-sound/ctrl1/pause
sleep 20
rm -f /tmp/player-sound/ctrl1/pause
sleep 2
verify_recorded_audio "after-20s-pause"

echo "--- 20 s call interruption (SOUND PAUSED) ---"
touch /tmp/player-sound/ctrl1/call
sleep 20
rm -f /tmp/player-sound/ctrl1/call
sleep 2
verify_recorded_audio "after-20s-call"
grep -E '^(VmHWM|VmRSS):' "/proc/$P1/status" 2>/dev/null || true

# Preempt with radio -> SOUND LOST -> Stopped -> /stop -> no auto SOUND ON -> radio back.
dbus-send --system --print-reply --dest=com.contiautomotive.Multimedia.AudioManager \
    /com/contiautomotive/Multimedia/AudioManager \
    org.genivi.audiomanager.CommandInterface.Connect uint16:1 uint16:1 >/dev/null
wait $P1
cat /tmp/player-sound/p1.log
grep -q "SOUND_LOST" /tmp/player-sound/p1.log || { echo "FAIL 1e: missing SOUND_LOST"; exit 1; }
grep -q "PLEX_STOP_SEEN=true" /tmp/player-sound/p1.log || { echo "FAIL 1f: missing /stop"; exit 1; }
grep -q "AUTO_SOUND_ON_AFTER_LOST=0" /tmp/player-sound/p1.log || { echo "FAIL 1g: auto SOUND ON after LOST"; exit 1; }
wait_radio_back || { echo "FAIL 1h: radio not back after preemption"; query_conns; exit 1; }
echo "PASS 1"

echo "=== 2. Brake release / unsafe during playback -> 0 ms stop -> SOUND OFF -> radio back ==="
rm -rf /tmp/player-sound/ctrl2/*
HOME=/tmp PULSE_SERVER=/var/run/pulse/native "$LD" --inhibit-rpath "" --library-path "$LIBPATH" "$PROBE" "$TS" /tmp/player-sound/ctrl2 >/tmp/player-sound/p2.log 2>&1 &
P2=$!
wait_log_match /tmp/player-sound/p2.log "SOUND_PLAYING" || { echo "FAIL 2a: did not reach SOUND_PLAYING"; cat /tmp/player-sound/p2.log; exit 1; }
wait_src54_connected || { echo "FAIL 2b: src 54 not CS_CONNECTED"; query_conns; exit 1; }
touch /tmp/player-sound/ctrl2/unsafe
wait $P2
cat /tmp/player-sound/p2.log
grep -q "STOPPED_UNSAFE" /tmp/player-sound/p2.log || { echo "FAIL 2c: missing STOPPED_UNSAFE"; exit 1; }
grep -q "SENT_SOUND_OFF" /tmp/player-sound/p2.log || { echo "FAIL 2d: missing SENT_SOUND_OFF"; exit 1; }
grep -q "PLEX_STOP_SEEN=true" /tmp/player-sound/p2.log || { echo "FAIL 2e: missing /stop"; exit 1; }
wait_radio_back || { echo "FAIL 2f: radio not back after brake release"; query_conns; exit 1; }
GAIN_OFF=$(awk '{print $1}' /sys/module/snd_imxesai_sdmamux/parameters/gain)
echo "gain after unsafe stop: $(cat /sys/module/snd_imxesai_sdmamux/parameters/gain)"
[ "${GAIN_OFF:-1}" -eq 0 ] || { echo "FAIL 2g: gain[0] did not return to 0 ($GAIN_OFF)"; exit 1; }
kill $LPID 2>/dev/null || true
wait $LPID 2>/dev/null || true
echo "PASS 2"
"#;

    unit.put_bytes(script.as_bytes(), "/tmp/player-sound/run.sh", 0o755, Duration::from_secs(30))
        .expect("upload run.sh");
    let out = unit
        .exec("/tmp/player-sound/run.sh", Duration::from_secs(180))
        .expect("run player sound live");
    assert_eq!(
        out.exit_code, 0,
        "player_sound_live failed (exit {}):\n{}",
        out.exit_code, out.stdout
    );
    for step in ["PASS 1", "PASS 2"] {
        assert!(out.stdout.contains(step), "missing {step} in output:\n{}", out.stdout);
    }
    println!("{}", out.stdout);
}
