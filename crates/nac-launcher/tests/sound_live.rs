//! Live integration test for launcher-owned GENIVI `AudioManager` sound (`SRC_INTERNET_STEREO`)
//! on a fresh emulated head unit via `nac-testbed`.
//!
//! Runs completely from `/tmp` (zero eMMC writes) and verifies that `SRC_RADIO (1)` is back
//! after every scenario:
//! 1. Normal `SOUND ON` -> source 54 active (radio gone) -> `SOUND OFF` -> source 54 gone and
//!    radio back.
//! 2. Two apps (newest wins): second gets sound, first gets `SOUND LOST`, and source 54 stays
//!    active without reconnecting.
//! 3. Preemption by radio (`AudioManager.Connect(1, 1)`): active app receives `SOUND LOST`,
//!    source 54 gone, radio back.
//! 4. App `kill -9` while holding sound: launcher sees socket EOF, disconnects source 54, radio
//!    returns.
//! 5. Launcher `kill -9` while holding sound: app sees socket EOF, restarted launcher cleans up
//!    orphan source 54 on startup, radio returns.
//!
//! ```text
//! NACTWIN_TEST_MACHINE=... \
//!   NAC_LAUNCHER_BIN=target/armv7-unknown-linux-musleabihf/release/nac-launcher \
//!   NAC_SOUND_TEST_PEER=target/armv7-unknown-linux-musleabihf/release/examples/sound_test_peer \
//!   cargo test --release -p nac-launcher --test sound_live -- --ignored --nocapture --test-threads=1
//! ```

use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use nac_testbed::{Options, TestUnit};

fn required_binary(var: &str) -> Vec<u8> {
    let path = env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| panic!("set {var} to the ARMv7 binary path before running live tests"));
    fs::read(&path).unwrap_or_else(|err| panic!("read {} ({var}): {err}", path.display()))
}

#[test]
#[ignore = "boots an emulated unit; requires NACTWIN_TEST_MACHINE, NAC_LAUNCHER_BIN, NAC_SOUND_TEST_PEER"]
fn sound_ownership_and_recovery_on_unit() {
    let launcher_bin = required_binary("NAC_LAUNCHER_BIN");
    let peer_bin = required_binary("NAC_SOUND_TEST_PEER");

    let unit = TestUnit::start_with(Options {
        boot_timeout: Duration::from_secs(300),
        ..Options::default()
    })
    .expect("start fresh test unit");

    let prep = unit.exec("mkdir -p /tmp/sound-live", Duration::from_secs(15)).expect("mkdir");
    assert_eq!(prep.exit_code, 0);

    unit.put_bytes(&launcher_bin, "/tmp/sound-live/nac-launcher", 0o755, Duration::from_secs(90))
        .expect("upload nac-launcher");
    unit.put_bytes(&peer_bin, "/tmp/sound-live/sound_test_peer", 0o755, Duration::from_secs(90))
        .expect("upload sound_test_peer");

    // Generate a 20-second 440 Hz stereo 48 kHz S16_LE tone so a real "internet" PulseAudio
    // stream stays open across all scenarios and Dirana3 Primary gain[0] goes non-zero while playing.
    let samples = 48_000usize * 20;
    let mut tone = Vec::with_capacity(samples * 4);
    for i in 0..samples {
        let phase = 2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 48_000.0;
        let v = (phase.sin() * 12_000.0) as i16;
        let b = v.to_le_bytes();
        tone.extend_from_slice(&b);
        tone.extend_from_slice(&b);
    }
    unit.put_bytes(&tone, "/tmp/sound-live/tone.pcm", 0o644, Duration::from_secs(60))
        .expect("upload tone.pcm");

    let script = r#"#!/bin/sh
set -e
PEER=/tmp/sound-live/sound_test_peer
Q_CONNS='dbus-send --system --print-reply --dest=com.contiautomotive.Multimedia.AudioManager /com/contiautomotive/Multimedia/AudioManager org.genivi.audiomanager.CommandInterface.GetListMainConnections'

query_conns() {
    OUT=$($Q_CONNS) || return 1
    printf '%s\n' "$OUT"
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

has_src() {
    has_src_state "$1" ""
}

wait_src54_connected() {
    for i in $(seq 1 40); do
        if has_src_state 54 2; then return 0; fi
        sleep 0.2
    done
    return 1
}

wait_radio_back() {
    for i in $(seq 1 40); do
        OUT=$(query_conns) || { echo "FAIL: GetListMainConnections failed"; return 1; }
        if ! printf '%s\n' "$OUT" | awk '/struct \{/{idx=0;next}/uint16 /{idx++;if(idx==2&&$2==54)f=1}END{exit(f?0:1)}' \
           && printf '%s\n' "$OUT" | awk '/struct \{/{idx=0;next}/uint16 /{idx++;if(idx==2&&$2==1)f=1}END{exit(f?0:1)}'; then
            return 0
        fi
        sleep 0.2
    done
    return 1
}

wait_log_match() {
    FILE="$1"
    PAT="$2"
    for i in $(seq 1 40); do
        if grep -qE "$PAT" "$FILE" 2>/dev/null; then return 0; fi
        sleep 0.1
    done
    return 1
}

start_launcher() {
    rm -f /run/nac-launcher/window.sock
    /tmp/sound-live/nac-launcher >/tmp/sound-live/launcher.log 2>&1 </dev/null &
    LPID=$!
    for i in $(seq 1 40); do
        [ -S /run/nac-launcher/window.sock ] && return 0
        sleep 0.2
    done
    echo "FAIL: window.sock never appeared"
    cat /tmp/sound-live/launcher.log || true
    return 1
}

# Stop stock browser synchronously so com.contiautomotive.internet and conn.brw.Browser1000000 are free.
systemctl stop ovip-pi-wb-0-0.service 2>/dev/null || true
start_launcher
sleep 1

# Start a real PulseAudio client using unmodified /usr/bin/paplay with
# PULSE_PROP='application.process.binary=internet' (verified kept by libpulse on the unit).
# Sink #0 (alsa_output.hw_imxesai_0) must stay loaded across every scenario.
PAPID=""
start_tone() {
    if [ -n "$PAPID" ]; then
        kill "$PAPID" 2>/dev/null || true
        wait "$PAPID" 2>/dev/null || true
        PAPID=""
    fi
    HOME=/tmp PULSE_SERVER=/var/run/pulse/native pactl list sinks short 2>/dev/null | grep -q '^0	' || {
        echo "FAIL: PulseAudio Sink #0 (alsa_output.hw_imxesai_0) missing"
        HOME=/tmp PULSE_SERVER=/var/run/pulse/native pactl list sinks short 2>&1 || true
        exit 1
    }
    HOME=/tmp PULSE_SERVER=/var/run/pulse/native PULSE_PROP='application.process.binary=internet' \
        /usr/bin/paplay --playback --raw --rate=48000 --channels=2 --format=s16le /tmp/sound-live/tone.pcm >/tmp/sound-live/paplay.log 2>&1 &
    PAPID=$!
    sleep 0.5
}

echo "=== 0. SOUND ON without any PulseAudio stream -> SOUND_LOST after 3s & radio back ==="
$PEER app-none try >/tmp/sound-live/t0.log 2>&1
grep -q "SOUND_LOST" /tmp/sound-live/t0.log || { echo "FAIL 0a: expected SOUND_LOST without stream"; cat /tmp/sound-live/t0.log; exit 1; }
wait_radio_back || { echo "FAIL 0b: radio not back after no-stream SOUND ON"; query_conns; exit 1; }
echo "PASS 0"

echo "=== 1. Corked stream (application.process.binary=internet) -> CS_CONNECTED (SOUND_PLAYING) + gain[0]>0 -> SOUND OFF -> gain[0]==0 & radio back ==="
rm -f /tmp/sound-live/stop1
$PEER app-a corked /tmp/sound-live/stop1 >/tmp/sound-live/t1.log 2>&1 &
P1=$!
wait_log_match /tmp/sound-live/t1.log "PULSE_CORKED" || { echo "FAIL 1_cork: peer did not open corked stream"; cat /tmp/sound-live/t1.log; exit 1; }
HOME=/tmp PULSE_SERVER=/var/run/pulse/native pactl list sink-inputs 2>&1 | grep -q 'media.name = "corked-tone"' || {
    echo "FAIL 1_cork2: corked-tone sink-input not found"
    HOME=/tmp PULSE_SERVER=/var/run/pulse/native pactl list sink-inputs 2>&1 || true
    exit 1
}
HOME=/tmp PULSE_SERVER=/var/run/pulse/native pactl list sink-inputs 2>&1 | grep -q 'application.process.binary = "internet"' || { echo "FAIL 1_prop: binary prop missing"; exit 1; }
wait_src54_connected || {
    echo "FAIL 1a: src 54 never reached CS_CONNECTED (2) with corked stream"
    echo "gain: $(cat /sys/module/snd_imxesai_sdmamux/parameters/gain)"
    cat /tmp/sound-live/t1.log
    cat /tmp/sound-live/launcher.log
    query_conns
    exit 1
}
wait_log_match /tmp/sound-live/t1.log "SOUND_PLAYING" || { echo "FAIL 1b: no SOUND_PLAYING"; cat /tmp/sound-live/t1.log; exit 1; }
# Verify main channel gain (stream 0) is non-zero while playing (Dirana3 Primary routed to ESAI).
GAIN_PLAY=$(awk '{print $1}' /sys/module/snd_imxesai_sdmamux/parameters/gain)
echo "gain while playing: $(cat /sys/module/snd_imxesai_sdmamux/parameters/gain)"
[ "${GAIN_PLAY:-0}" -gt 0 ] || { echo "FAIL 1e: gain[0] stayed 0 while source 54 playing"; exit 1; }
touch /tmp/sound-live/stop1
wait $P1
grep -q "SOUND_OFF_SENT" /tmp/sound-live/t1.log || { echo "FAIL 1c: no SOUND_OFF_SENT"; cat /tmp/sound-live/t1.log; exit 1; }
wait_radio_back || { echo "FAIL 1d: src 54 lingered or radio not back"; query_conns; exit 1; }
GAIN_OFF=$(awk '{print $1}' /sys/module/snd_imxesai_sdmamux/parameters/gain)
echo "gain after SOUND OFF: $(cat /sys/module/snd_imxesai_sdmamux/parameters/gain)"
[ "${GAIN_OFF:-1}" -eq 0 ] || { echo "FAIL 1f: gain[0] did not return to 0 after SOUND OFF ($GAIN_OFF)"; exit 1; }
echo "PASS 1"

echo "=== 2. Two apps (newest wins): second gets SOUND_PLAYING, first gets SOUND_LOST ==="
start_tone
rm -f /tmp/sound-live/stop2a /tmp/sound-live/stop2b
$PEER app-a hold /tmp/sound-live/stop2a >/tmp/sound-live/t2a.log 2>&1 &
P2A=$!
wait_src54_connected || { echo "FAIL 2a: first app did not reach CS_CONNECTED"; cat /tmp/sound-live/t2a.log; query_conns; exit 1; }
$PEER app-b hold /tmp/sound-live/stop2b >/tmp/sound-live/t2b.log 2>&1 &
P2B=$!
wait $P2A || true
grep -q "SOUND_LOST" /tmp/sound-live/t2a.log || { echo "FAIL 2b: first app did not get SOUND_LOST"; cat /tmp/sound-live/t2a.log; exit 1; }
wait_log_match /tmp/sound-live/t2b.log "SOUND_PLAYING" || { echo "FAIL 2c: second app did not get SOUND_PLAYING"; cat /tmp/sound-live/t2b.log; exit 1; }
has_src_state 54 2 || { echo "FAIL 2d: src 54 dropped or left CS_CONNECTED during handoff"; query_conns; exit 1; }
echo "PASS 2"

echo "=== 3. Preemption by radio Connect(1, 1) ==="
dbus-send --system --print-reply --dest=com.contiautomotive.Multimedia.AudioManager \
    /com/contiautomotive/Multimedia/AudioManager \
    org.genivi.audiomanager.CommandInterface.Connect uint16:1 uint16:1 >/dev/null
wait $P2B || true
grep -q "SOUND_LOST" /tmp/sound-live/t2b.log || { echo "FAIL 3a: second app did not receive SOUND_LOST"; cat /tmp/sound-live/t2b.log; exit 1; }
wait_radio_back || { echo "FAIL 3b: src 54 still present or radio not back"; query_conns; exit 1; }
echo "PASS 3"

echo "=== 4. App kill -9 while holding sound -> launcher disconnects src 54 and radio returns ==="
start_tone
rm -f /tmp/sound-live/stop4
$PEER app-a hold /tmp/sound-live/stop4 >/tmp/sound-live/t4.log 2>&1 &
P4=$!
wait_src54_connected || { echo "FAIL 4a: src 54 never reached CS_CONNECTED"; query_conns; exit 1; }
kill -9 $P4
wait $P4 2>/dev/null || true
wait_radio_back || { echo "FAIL 4b: src 54 lingered or radio not back after app kill -9"; query_conns; exit 1; }
echo "PASS 4"

echo "=== 5. Launcher kill -9 while holding sound -> restart cleans orphan src 54 and radio returns ==="
start_tone
rm -f /tmp/sound-live/stop5
$PEER app-a hold /tmp/sound-live/stop5 >/tmp/sound-live/t5.log 2>&1 &
P5=$!
wait_src54_connected || { echo "FAIL 5a: src 54 never reached CS_CONNECTED"; query_conns; exit 1; }
kill -9 $LPID
wait $LPID 2>/dev/null || true
wait $P5 || true
grep -q "SOUND_EOF" /tmp/sound-live/t5.log || { echo "FAIL 5b: app did not see EOF"; cat /tmp/sound-live/t5.log; exit 1; }
has_src 54 || { echo "FAIL 5c: expected orphan src 54 before launcher restart"; query_conns; exit 1; }
start_launcher
wait_radio_back || { echo "FAIL 5d: restarted launcher did not clean orphan src 54 or restore radio"; cat /tmp/sound-live/launcher.log; query_conns; exit 1; }
echo "PASS 5"

echo "=== 6. AudioManager kill -9 during playback -> SOUND_LOST and radio returns automatically ==="
start_tone
rm -f /tmp/sound-live/stop6
$PEER app-a hold /tmp/sound-live/stop6 >/tmp/sound-live/t6.log 2>&1 &
P6=$!
wait_src54_connected || { echo "FAIL 6a: src 54 never reached CS_CONNECTED"; query_conns; exit 1; }
AMPID=$(pidof AudioManager)
[ -n "$AMPID" ] || { echo "FAIL 6b: AudioManager pid not found"; exit 1; }
kill -9 "$AMPID"
wait $P6 || true
grep -q "SOUND_LOST" /tmp/sound-live/t6.log || { echo "FAIL 6c: app did not receive SOUND_LOST on AM kill -9"; cat /tmp/sound-live/t6.log; exit 1; }
for i in $(seq 1 50); do
    if has_src_state 1 2 && ! has_src 54; then break; fi
    sleep 0.2
done
(has_src_state 1 2 && ! has_src 54) || { echo "FAIL 6d: radio did not return after AM kill -9"; query_conns || true; exit 1; }
GAIN_AM=$(awk '{print $1}' /sys/module/snd_imxesai_sdmamux/parameters/gain)
[ "${GAIN_AM:-1}" -eq 0 ] || { echo "FAIL 6e: gain[0] did not return to 0 after AM kill -9 ($GAIN_AM)"; exit 1; }
kill $LPID 2>/dev/null || true
wait $LPID 2>/dev/null || true
kill $PAPID 2>/dev/null || true
wait $PAPID 2>/dev/null || true
echo "PASS 6"
"#;

    unit.put_bytes(script.as_bytes(), "/tmp/sound-live/run.sh", 0o755, Duration::from_secs(30))
        .expect("upload run.sh");
    let out =
        unit.exec("/tmp/sound-live/run.sh", Duration::from_secs(120)).expect("run sound live");
    assert_eq!(out.exit_code, 0, "sound_live failed (exit {}):\n{}", out.exit_code, out.stdout);
    for step in ["PASS 0", "PASS 1", "PASS 2", "PASS 3", "PASS 4", "PASS 5", "PASS 6"] {
        assert!(out.stdout.contains(step), "missing {step} in output:\n{}", out.stdout);
    }
}
