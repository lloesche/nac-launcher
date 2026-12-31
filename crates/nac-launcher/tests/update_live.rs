//! End-to-end live integration test for on-unit app updates and offline revert via `nac-testbed`.
//!
//! Runs against a real emulated head unit (systemd 204) with a local HTTPS server inside the guest
//! and a fresh throwaway Ed25519 signing key + throwaway TLS certificate generated per run.
//! Requires `nac-launcher` built with `--features test-update-override` (never enabled in
//! production builds) and the `test_update_server` example binary.
//!
//! Verifies:
//! 1. `nac-update@check.service` fetches and verifies the signed `update.toml` over TLS.
//! 2. `nac-update@app-demo.service` stops the running `nac-app-demo.service` (0.1.0), installs
//!    `demo-0.2.0.app` with `demo-0.1.0.bak`, rewrites its unit file, and restarts it (0.2.0).
//! 3. With the server stopped (offline), `nac-update@revert-demo.service` stops 0.2.0, swaps back
//!    to `demo-0.1.0.app`, and restarts 0.1.0.
//! 4. A truncated `.nacb` download fails cleanly without touching the live app or leaving `.stg`.
//! 5. A wrong Ed25519 signature on `update.toml` fails cleanly without changing anything.
//! 6. `SIGKILL` of the worker mid-download leaves a non-terminal status while releasing the lock,
//!    and a subsequent `nac-update@check.service` recovers cleanly.
//!
//! ```text
//! NACTWIN_TEST_MACHINE=... \
//!   NAC_LAUNCHER_SETUP=target/armv7-unknown-linux-musleabihf/release/nac-launcher-setup \
//!   NAC_LAUNCHER_BIN=target/armv7-unknown-linux-musleabihf/release/nac-launcher \
//!   NAC_TEST_UPDATE_SERVER=target/armv7-unknown-linux-musleabihf/release/examples/test_update_server \
//!   cargo test --release -p nac-launcher --test update_live -- --ignored --nocapture --test-threads=1
//! ```

mod common;

use std::collections::BTreeMap;
use std::time::Duration;

use nac_apps::AppVersion;
use nac_apps::nacb::encode_map;
use nac_launcher::update::manifest::{SIG_HEADER_PREFIX, verify_and_parse};
use nac_launcher::update::status::{UpdatePhase, UpdateStatus};
use nac_testbed::{Options, TestUnit};
use rcgen::{CertificateParams, DnType, KeyPair, SanType};
use ring::digest;
use ring::signature::{Ed25519KeyPair, KeyPair as _};

const SERVER_PORT: u16 = 18443;

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn encode_nacb(entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
    let map: BTreeMap<String, (u32, Vec<u8>)> =
        entries.iter().map(|&(p, m, d)| (p.to_owned(), (m, d.to_vec()))).collect();
    encode_map(&map).expect("valid nacb entries")
}

fn sign_manifest(body: &str, kp: &Ed25519KeyPair) -> String {
    let sig = kp.sign(body.as_bytes());
    format!("{SIG_HEADER_PREFIX}{}\n{body}", hex_lower(sig.as_ref()))
}

fn read_unit_status(unit: &TestUnit) -> UpdateStatus {
    let out = unit
        .exec("cat /run/nac-launcher/update-status.toml", Duration::from_secs(10))
        .expect("read update-status.toml");
    if out.exit_code != 0 {
        let diag = unit.exec(
            "ls -la /run/nac-launcher /run/systemd/system/nac-update*; \
             journalctl -b --no-pager | grep -iE 'nac-launcher|nac-update' | tail -40",
            Duration::from_secs(15),
        );
        panic!("update-status.toml missing:\n{}\ndiag: {diag:#?}", out.stdout);
    }
    toml::from_str(&out.stdout).expect("parse update-status.toml")
}

fn run_update_unit(unit: &TestUnit, instance: &str) {
    run_update_unit_timeout(unit, instance, Duration::from_secs(90));
}

fn run_update_unit_timeout(unit: &TestUnit, instance: &str, timeout: Duration) {
    // Delete stale status first, matching what the launcher does before starting a job.
    let _ = unit.exec("rm -f /run/nac-launcher/update-status.toml", Duration::from_secs(10));
    let _ = unit.exec(
        &format!("systemctl reset-failed nac-update@{instance}.service 2>/dev/null || true"),
        Duration::from_secs(10),
    );
    let start = unit
        .exec(&format!("systemctl start nac-update@{instance}.service"), Duration::from_secs(30))
        .expect("run nac-update@.service");
    assert_eq!(
        start.exit_code, 0,
        "systemctl start nac-update@{instance}.service failed:\n{}",
        start.stdout
    );
    // `nac-update@.service` is Type=simple, so wait for it to finish (inactive or failed).
    unit.wait_until(timeout, Duration::from_millis(500), |u| {
        let out = u.exec(
            &format!("systemctl is-active nac-update@{instance}.service || true"),
            Duration::from_secs(10),
        )?;
        let state = out.stdout.trim();
        if state == "inactive" || state == "failed" { Ok(Some(())) } else { Ok(None) }
    })
    .unwrap_or_else(|err| {
        let diag = unit.exec(
            &format!(
                "systemctl status --no-pager nac-update@{instance}.service; \
                 cat /run/nac-launcher/update-status.toml 2>/dev/null || true; \
                 journalctl -b --no-pager | grep -iE 'nac-launcher|nac-update' | tail -40"
            ),
            Duration::from_secs(15),
        );
        panic!("nac-update@{instance}.service did not finish: {err:?}\n{diag:#?}")
    });
}

#[test]
#[ignore = "boots an emulated unit; requires NACTWIN_TEST_MACHINE, NAC_LAUNCHER_SETUP, NAC_LAUNCHER_BIN, NAC_TEST_UPDATE_SERVER"]
fn live_app_update_revert_and_failure_modes_on_unit() {
    let server_bin = common::required_binary("NAC_TEST_UPDATE_SERVER");

    // 1. Generate throwaway TLS cert for 127.0.0.1 and throwaway Ed25519 keypair.
    let mut cert_params = CertificateParams::default();
    cert_params.distinguished_name.push(DnType::CommonName, "127.0.0.1");
    cert_params.subject_alt_names = vec![SanType::IpAddress("127.0.0.1".parse().unwrap())];
    let tls_key = KeyPair::generate().expect("generate TLS key");
    let tls_cert = cert_params.self_signed(&tls_key).expect("self-sign TLS cert");
    let cert_der = tls_cert.der().to_vec();
    let key_der = tls_key.serialize_der();

    let ed_seed = [0x42u8; 32];
    let ed_kp = Ed25519KeyPair::from_seed_unchecked(&ed_seed).expect("Ed25519 keypair");
    let pub_hex = hex_lower(ed_kp.public_key().as_ref());

    // 2. Build valid demo-0.2.0.nacb (with a real ARM32 ELF `demo` binary) and signed update.toml.
    let app_toml_v2 = b"id = \"demo\"\nversion = \"0.2.0\"\nname = \"Demo\"\nprogram = \"demo\"\nkind = \"task\"\non_boot = true\non_ignition = false\n";
    let demo_v2_nacb = encode_nacb(&[
        ("app.toml", 0o644, app_toml_v2),
        ("demo", 0o755, &server_bin),
        (".bundled", 0o644, b"demo\n"),
    ]);
    let v2_sha = hex_lower(digest::digest(&digest::SHA256, &demo_v2_nacb).as_ref());

    let manifest_body = format!(
        "schema = 1\nrelease = \"0.2.0\"\n\n\
         [launcher]\nversion = \"0.2.0\"\nfile = \"nac-launcher-0.2.0.nacb\"\n\
         size = 1024\nsha256 = \"{}\"\n\n\
         [[apps]]\nid = \"demo\"\nname = \"Demo\"\nversion = \"0.2.0\"\n\
         file = \"demo-0.2.0.nacb\"\nsize = {}\nsha256 = \"{v2_sha}\"\n\
         min_launcher_version = \"0.1.0\"\n",
        "00".repeat(32),
        demo_v2_nacb.len(),
    );
    let signed_manifest = sign_manifest(&manifest_body, &ed_kp);
    let pub_key_arr: [u8; 32] = ed_kp.public_key().as_ref().try_into().unwrap();
    verify_and_parse(signed_manifest.as_bytes(), &pub_key_arr, AppVersion::parse("0.1.0").unwrap())
        .expect("host self-check of signed manifest");

    // 3. Boot fresh emulated unit and install the test-override launcher via shared `tests/common`.
    let mut unit = TestUnit::start_with(Options {
        boot_timeout: Duration::from_secs(300),
        ..Options::default()
    })
    .expect("start fresh test unit");

    common::install_launcher(&unit);

    // Seed demo 0.1.0 as a bundled, on-boot running service (using the real ARM32 ELF binary).
    let seed = unit
        .exec(
            r#"mkdir -p /mnt/mmc_ovip_rw/apps/demo-0.1.0.app /mnt/mmc_ovip_rw/settings && \
cat >/mnt/mmc_ovip_rw/apps/demo-0.1.0.app/app.toml <<'EOF'
id = "demo"
version = "0.1.0"
name = "Demo"
program = "demo"
kind = "task"
on_boot = true
on_ignition = false
EOF
printf 'demo\n' >/mnt/mmc_ovip_rw/apps/demo-0.1.0.app/.bundled && \
printf '[on_boot]\ndemo = true\n' >/mnt/mmc_ovip_rw/settings/launcher.toml"#,
            Duration::from_secs(20),
        )
        .expect("seed demo 0.1.0");
    assert_eq!(seed.exit_code, 0, "seed failed:\n{}", seed.stdout);
    unit.put_bytes(
        &server_bin,
        "/mnt/mmc_ovip_rw/apps/demo-0.1.0.app/demo",
        0o755,
        Duration::from_secs(90),
    )
    .expect("upload demo 0.1.0 binary");
    let _ = unit.exec("sync", Duration::from_secs(10));

    unit.reboot().expect("reboot unit for fresh boot");

    // Wait for launcher to generate nac-update@.service and start demo 0.1.0.
    let initial_ver = unit
        .wait_until(Duration::from_secs(300), Duration::from_secs(2), |u| {
            let out = u.exec(
                "test -f /run/systemd/system/nac-update@.service && \
                 test -f /run/nac-launcher/demo.version && \
                 cat /run/nac-launcher/demo.version",
                Duration::from_secs(10),
            )?;
            if out.exit_code == 0 { Ok(Some(out.stdout.trim().to_owned())) } else { Ok(None) }
        })
        .expect("wait for demo 0.1.0 to start");
    assert_eq!(initial_ver, "0.1.0");

    // Upload test server, cert/key, served files, and /run/nac-launcher/test-update.toml.
    let prep = unit
        .exec(
            "mkdir -p /tmp/update-srv/releases/download/v0.2.0 /run/nac-launcher",
            Duration::from_secs(10),
        )
        .expect("mkdir serve dir");
    assert_eq!(prep.exit_code, 0);

    unit.put_bytes(&server_bin, "/tmp/test-update-server", 0o755, Duration::from_secs(90))
        .expect("upload test-update-server");
    unit.put_bytes(&cert_der, "/tmp/update-cert.der", 0o644, Duration::from_secs(60))
        .expect("upload cert.der");
    unit.put_bytes(&key_der, "/tmp/update-key.der", 0o600, Duration::from_secs(60))
        .expect("upload key.der");
    unit.put_bytes(
        signed_manifest.as_bytes(),
        "/tmp/update-srv/update.toml",
        0o644,
        Duration::from_secs(60),
    )
    .expect("upload update.toml");
    unit.put_bytes(
        &demo_v2_nacb,
        "/tmp/update-srv/releases/download/v0.2.0/demo-0.2.0.nacb",
        0o644,
        Duration::from_secs(90),
    )
    .expect("upload demo-0.2.0.nacb");

    let override_toml = format!(
        "manifest_url = \"https://127.0.0.1:{SERVER_PORT}/update.toml\"\n\
         release_download_base = \"https://127.0.0.1:{SERVER_PORT}/releases/download\"\n\
         public_key_hex = \"{pub_hex}\"\n\
         ca_der_path = \"/tmp/update-cert.der\"\n\
         allowed_redirect_hosts = [\"127.0.0.1\"]\n"
    );
    unit.put_bytes(
        override_toml.as_bytes(),
        "/run/nac-launcher/test-update.toml",
        0o644,
        Duration::from_secs(60),
    )
    .expect("upload test-update.toml");

    // Start local HTTPS server in the background on 127.0.0.1:18443.
    let start_srv = unit
        .exec(
            &format!(
                "nohup /tmp/test-update-server {SERVER_PORT} /tmp/update-cert.der /tmp/update-key.der /tmp/update-srv >/tmp/test-update-server.log 2>&1 </dev/null & \
                 echo $! >/tmp/test-update-server.pid; sleep 1; kill -0 $(cat /tmp/test-update-server.pid)"
            ),
            Duration::from_secs(15),
        )
        .expect("start test-update-server");
    assert_eq!(start_srv.exit_code, 0, "server failed to start:\n{}", start_srv.stdout);

    // --- Scenario 1: Check for updates ---
    run_update_unit(&unit, "check");
    let st = read_unit_status(&unit);
    assert_eq!(st.phase, UpdatePhase::Done, "check failed: {st:?}");
    let cached = unit
        .exec("test -f /run/nac-launcher/update-manifest.toml", Duration::from_secs(10))
        .expect("check cached manifest");
    assert_eq!(cached.exit_code, 0, "cached update-manifest.toml missing");

    // --- Scenario 2: Update running app 0.1.0 -> 0.2.0 ---
    run_update_unit(&unit, "app-demo");
    let st = read_unit_status(&unit);
    assert_eq!(st.phase, UpdatePhase::Done, "app update failed: {st:?}");
    let v2_running = unit
        .wait_until(Duration::from_secs(30), Duration::from_secs(1), |u| {
            let out = u.exec(
                "cat /run/nac-launcher/demo.version && systemctl is-active nac-app-demo.service",
                Duration::from_secs(10),
            )?;
            if out.exit_code == 0 && out.stdout.contains("0.2.0") && out.stdout.contains("active") {
                Ok(Some(out.stdout))
            } else {
                Ok(None)
            }
        })
        .expect("wait for restarted demo 0.2.0");
    assert!(v2_running.contains("0.2.0"));
    let ls_after_upd = unit
        .exec("ls /mnt/mmc_ovip_rw/apps", Duration::from_secs(10))
        .expect("ls apps after update");
    assert!(ls_after_upd.stdout.contains("demo-0.2.0.app"), "{}", ls_after_upd.stdout);
    assert!(ls_after_upd.stdout.contains("demo-0.1.0.bak"), "{}", ls_after_upd.stdout);

    // --- Scenario 3: Offline way back (server stopped) ---
    let stop_srv = unit
        .exec("kill $(cat /tmp/test-update-server.pid) && sleep 1", Duration::from_secs(15))
        .expect("stop test-update-server");
    assert_eq!(stop_srv.exit_code, 0);

    run_update_unit(&unit, "revert-demo");
    let st = read_unit_status(&unit);
    assert_eq!(st.phase, UpdatePhase::Done, "offline revert failed: {st:?}");
    let v1_running = unit
        .wait_until(Duration::from_secs(30), Duration::from_secs(1), |u| {
            let out = u.exec(
                "cat /run/nac-launcher/demo.version && systemctl is-active nac-app-demo.service",
                Duration::from_secs(10),
            )?;
            if out.exit_code == 0 && out.stdout.contains("0.1.0") && out.stdout.contains("active") {
                Ok(Some(out.stdout))
            } else {
                Ok(None)
            }
        })
        .expect("wait for restarted demo 0.1.0");
    assert!(v1_running.contains("0.1.0"));
    let ls_after_rev = unit
        .exec("ls /mnt/mmc_ovip_rw/apps", Duration::from_secs(10))
        .expect("ls apps after revert");
    assert!(ls_after_rev.stdout.contains("demo-0.1.0.app"), "{}", ls_after_rev.stdout);
    assert!(ls_after_rev.stdout.contains("demo-0.2.0.bak"), "{}", ls_after_rev.stdout);

    // Restart local HTTPS server for failure-mode tests.
    let restart_srv = unit
        .exec(
            &format!(
                "nohup /tmp/test-update-server {SERVER_PORT} /tmp/update-cert.der /tmp/update-key.der /tmp/update-srv >/tmp/test-update-server.log 2>&1 </dev/null & \
                 echo $! >/tmp/test-update-server.pid; sleep 1; kill -0 $(cat /tmp/test-update-server.pid)"
            ),
            Duration::from_secs(15),
        )
        .expect("restart test-update-server");
    assert_eq!(restart_srv.exit_code, 0);

    // --- Scenario 4: Broken (truncated) download ---
    let _ = unit.exec("touch /tmp/update-srv/.truncate", Duration::from_secs(10));
    run_update_unit(&unit, "app-demo");
    let st = read_unit_status(&unit);
    assert_eq!(st.phase, UpdatePhase::Error, "truncated download must fail: {st:?}");
    assert!(
        st.message.contains("Download interrupted") || st.message.contains("truncated"),
        "unexpected error message: {:?}",
        st.message
    );
    let ls_after_trunc = unit
        .exec("ls /mnt/mmc_ovip_rw/apps", Duration::from_secs(10))
        .expect("ls apps after truncated download");
    assert!(ls_after_trunc.stdout.contains("demo-0.1.0.app"), "{}", ls_after_trunc.stdout);
    assert!(!ls_after_trunc.stdout.contains(".stg"), "leftover .stg: {}", ls_after_trunc.stdout);
    let _ = unit.exec("rm -f /tmp/update-srv/.truncate", Duration::from_secs(10));

    // --- Scenario 5: Wrong signature ---
    let mut tampered_bytes = signed_manifest.as_bytes().to_vec();
    let idx = SIG_HEADER_PREFIX.len();
    tampered_bytes[idx] = if tampered_bytes[idx] == b'0' { b'1' } else { b'0' };
    unit.put_bytes(&tampered_bytes, "/tmp/update-srv/update.toml", 0o644, Duration::from_secs(60))
        .expect("upload tampered update.toml");
    run_update_unit(&unit, "check");
    let st = read_unit_status(&unit);
    assert_eq!(st.phase, UpdatePhase::Error, "wrong signature must fail: {st:?}");
    assert_eq!(st.message, "Update signature check failed; nothing was changed.");

    // --- Scenario 6: Worker killed (SIGKILL) in the middle ---
    unit.put_bytes(
        signed_manifest.as_bytes(),
        "/tmp/update-srv/update.toml",
        0o644,
        Duration::from_secs(60),
    )
    .expect("restore valid update.toml");
    let _ = unit.exec("touch /tmp/update-srv/.stall", Duration::from_secs(10));
    let _ = unit.exec(
        "rm -f /run/nac-launcher/update-status.toml; \
         systemctl reset-failed nac-update@app-demo.service 2>/dev/null || true; \
         systemctl start --no-block nac-update@app-demo.service",
        Duration::from_secs(15),
    );

    // Wait until the worker has written `phase = "downloading"`.
    unit.wait_until(Duration::from_secs(30), Duration::from_millis(500), |u| {
        let out =
            u.exec("cat /run/nac-launcher/update-status.toml 2>/dev/null", Duration::from_secs(5))?;
        if out.exit_code == 0 && out.stdout.contains("phase = \"downloading\"") {
            Ok(Some(()))
        } else {
            Ok(None)
        }
    })
    .expect("wait for worker to enter downloading phase");

    // Kill the worker hard with SIGKILL.
    let _ =
        unit.exec("systemctl kill -s KILL nac-update@app-demo.service", Duration::from_secs(15));
    unit.wait_until(Duration::from_secs(20), Duration::from_millis(500), |u| {
        let out = u.exec(
            "systemctl is-active nac-update@app-demo.service || true",
            Duration::from_secs(5),
        )?;
        let state = out.stdout.trim();
        if state == "failed" || state == "inactive" { Ok(Some(())) } else { Ok(None) }
    })
    .expect("wait for killed worker to exit");

    // Status file must still be non-terminal (`Downloading`) — proving the worker died without
    // writing `Done`/`Error` — and the kernel must have released `update.lock` so a fresh check
    // succeeds immediately.
    let st_killed = read_unit_status(&unit);
    assert_eq!(
        st_killed.phase,
        UpdatePhase::Downloading,
        "expected non-terminal status after SIGKILL: {st_killed:?}"
    );

    let _ = unit.exec("rm -f /tmp/update-srv/.stall", Duration::from_secs(10));
    run_update_unit(&unit, "check");
    let st_after = read_unit_status(&unit);
    assert_eq!(st_after.phase, UpdatePhase::Done, "recovery after SIGKILL failed: {st_after:?}");

    // --- Scenario 7: Real Let's Encrypt TLS check against https://nacapps.opensourcery.eu/update.toml ---
    // Remove the local test override so the worker uses the compiled-in URL and webpki-roots.
    let _ = unit.exec("rm -f /run/nac-launcher/test-update.toml", Duration::from_secs(10));
    run_update_unit(&unit, "check");
    let st_live = read_unit_status(&unit);
    eprintln!("[live] nacapps.opensourcery.eu check status: {st_live:?}");
    assert_eq!(st_live.phase, UpdatePhase::Done, "live TLS check failed: {st_live:?}");
    assert_eq!(
        st_live.message, "No updates published yet.",
        "expected 404 'No updates published yet.' from nacapps.opensourcery.eu: {st_live:?}"
    );
}

/// Minimal 167-byte ARM32 ELF that prints `nac-launcher 0.0.0-bad\n` and exits 0 on `--version`
/// (`argc > 1`), then exits 1 when started normally (`argc <= 1`) to exercise post-swap rollback.
const ARM_VERSION_THEN_EXIT_1_ELF: &[u8] = &[
    0x7f, b'E', b'L', b'F', 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 40, 0, 1, 0, 0, 0, 0x54,
    0x00, 0x01, 0x00, 52, 0, 0, 0, 0, 0, 0, 0, 0x00, 0x00, 0x00, 0x05, 52, 0, 32, 0, 1, 0, 0, 0, 0,
    0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 167, 0, 0, 0,
    167, 0, 0, 0, 5, 0, 0, 0, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x9d, 0xe5, 0x01, 0x00, 0x50,
    0xe3, 0x08, 0x00, 0x00, 0xda, 0x01, 0x00, 0xa0, 0xe3, 0x24, 0x10, 0x8f, 0xe2, 0x17, 0x20, 0xa0,
    0xe3, 0x04, 0x70, 0xa0, 0xe3, 0x00, 0x00, 0x00, 0xef, 0x00, 0x00, 0xa0, 0xe3, 0x01, 0x70, 0xa0,
    0xe3, 0x00, 0x00, 0x00, 0xef, 0x00, 0x00, 0xa0, 0xe1, 0x01, 0x00, 0xa0, 0xe3, 0x01, 0x70, 0xa0,
    0xe3, 0x00, 0x00, 0x00, 0xef, b'n', b'a', b'c', b'-', b'l', b'a', b'u', b'n', b'c', b'h', b'e',
    b'r', b' ', b'0', b'.', b'0', b'.', b'0', b'-', b'b', b'a', b'd', b'\n',
];

#[test]
#[ignore = "boots an emulated unit; requires NACTWIN_TEST_MACHINE, NAC_LAUNCHER_SETUP, NAC_LAUNCHER_BIN, NAC_TEST_UPDATE_SERVER"]
fn live_launcher_self_update_rollback_and_power_cut() {
    let setup_bin = common::required_binary("NAC_LAUNCHER_SETUP");
    let v1_bin = common::required_binary("NAC_LAUNCHER_BIN");
    let server_bin = common::required_binary("NAC_TEST_UPDATE_SERVER");

    let mut v2_bin = v1_bin.clone();
    v2_bin.extend_from_slice(b"launcher-v2");
    let mut v3_bin = v1_bin.clone();
    v3_bin.extend_from_slice(b"launcher-v3");

    let mut cert_params = CertificateParams::default();
    cert_params.distinguished_name.push(DnType::CommonName, "127.0.0.1");
    cert_params.subject_alt_names = vec![SanType::IpAddress("127.0.0.1".parse().unwrap())];
    let tls_key = KeyPair::generate().expect("generate TLS key");
    let tls_cert = cert_params.self_signed(&tls_key).expect("self-sign TLS cert");
    let cert_der = tls_cert.der().to_vec();
    let key_der = tls_key.serialize_der();

    let ed_kp = Ed25519KeyPair::from_seed_unchecked(&[0x53u8; 32]).expect("Ed25519 keypair");
    let pub_hex = hex_lower(ed_kp.public_key().as_ref());

    let pkg_v2 = encode_nacb(&[
        ("nac-launcher-setup", 0o755, &setup_bin),
        ("launcher/nac-launcher", 0o755, &v2_bin),
    ]);
    let pkg_bad = encode_nacb(&[
        ("nac-launcher-setup", 0o755, &setup_bin),
        ("launcher/nac-launcher", 0o755, ARM_VERSION_THEN_EXIT_1_ELF),
    ]);
    let pkg_v3 = encode_nacb(&[
        ("nac-launcher-setup", 0o755, &setup_bin),
        ("launcher/nac-launcher", 0o755, &v3_bin),
    ]);

    let make_manifest = |ver: &str, file: &str, pkg: &[u8]| {
        let sha = hex_lower(digest::digest(&digest::SHA256, pkg).as_ref());
        let body = format!(
            "schema = 1\nrelease = \"{ver}\"\n\n\
             [launcher]\nversion = \"{ver}\"\nfile = \"{file}\"\n\
             size = {}\nsha256 = \"{sha}\"\n",
            pkg.len()
        );
        sign_manifest(&body, &ed_kp)
    };
    let manifest_v2 = make_manifest("0.2.0", "nac-launcher-0.2.0.nacb", &pkg_v2);
    let manifest_bad = make_manifest("0.3.0", "nac-launcher-0.3.0.nacb", &pkg_bad);
    let manifest_v3 = make_manifest("0.3.0", "nac-launcher-0.3.0.nacb", &pkg_v3);

    let mut unit = TestUnit::start_with(Options {
        boot_timeout: Duration::from_secs(300),
        ..Options::default()
    })
    .expect("start fresh test unit");
    common::install_launcher(&unit);
    unit.reboot().expect("reboot unit for fresh boot");

    unit.wait_until(Duration::from_secs(300), Duration::from_secs(2), |u| {
        let out = u.exec(
            "test -f /run/systemd/system/nac-update@.service && \
             systemctl is-active ovip-pi-wb-0-0.service",
            Duration::from_secs(10),
        )?;
        if out.exit_code == 0 && out.stdout.contains("active") { Ok(Some(())) } else { Ok(None) }
    })
    .expect("wait for launcher v1");

    let prep = unit
        .exec(
            "mkdir -p /tmp/update-srv/releases/download/v0.2.0 \
                      /tmp/update-srv/releases/download/v0.3.0 \
                      /run/nac-launcher",
            Duration::from_secs(10),
        )
        .expect("mkdir serve dir");
    assert_eq!(prep.exit_code, 0);

    unit.put_bytes(&server_bin, "/tmp/test-update-server", 0o755, Duration::from_secs(90))
        .expect("upload test-update-server");
    unit.put_bytes(&cert_der, "/tmp/update-cert.der", 0o644, Duration::from_secs(60))
        .expect("upload cert");
    unit.put_bytes(&key_der, "/tmp/update-key.der", 0o600, Duration::from_secs(60))
        .expect("upload key");
    unit.put_bytes(
        &pkg_v2,
        "/tmp/update-srv/releases/download/v0.2.0/nac-launcher-0.2.0.nacb",
        0o644,
        Duration::from_secs(90),
    )
    .expect("upload pkg_v2");
    unit.put_bytes(
        manifest_v2.as_bytes(),
        "/tmp/update-srv/update.toml",
        0o644,
        Duration::from_secs(60),
    )
    .expect("upload manifest_v2");

    let override_toml = format!(
        "manifest_url = \"https://127.0.0.1:{SERVER_PORT}/update.toml\"\n\
         release_download_base = \"https://127.0.0.1:{SERVER_PORT}/releases/download\"\n\
         public_key_hex = \"{pub_hex}\"\n\
         ca_der_path = \"/tmp/update-cert.der\"\n\
         allowed_redirect_hosts = [\"127.0.0.1\"]\n"
    );
    unit.put_bytes(
        override_toml.as_bytes(),
        "/run/nac-launcher/test-update.toml",
        0o644,
        Duration::from_secs(60),
    )
    .expect("upload override");

    let start_srv = unit
        .exec(
            &format!(
                "nohup /tmp/test-update-server {SERVER_PORT} /tmp/update-cert.der /tmp/update-key.der /tmp/update-srv >/tmp/test-update-server.log 2>&1 </dev/null & \
                 echo $! >/tmp/test-update-server.pid; sleep 1; kill -0 $(cat /tmp/test-update-server.pid)"
            ),
            Duration::from_secs(15),
        )
        .expect("start server");
    assert_eq!(start_srv.exit_code, 0);

    // --- 1. Good launcher self-update (v1 -> v2) ---
    run_update_unit(&unit, "check");
    assert_eq!(read_unit_status(&unit).phase, UpdatePhase::Done);

    run_update_unit_timeout(&unit, "launcher", Duration::from_secs(200));
    let st_v2 = read_unit_status(&unit);
    assert_eq!(st_v2.phase, UpdatePhase::Done, "good launcher update failed: {st_v2:?}");
    let v2_md5 = unit
        .exec(
            "md5sum /mnt/mmc_ovip_rw/launcher/nac-launcher | awk '{print $1}'",
            Duration::from_secs(10),
        )
        .expect("md5 v2")
        .stdout
        .trim()
        .to_owned();
    let check_clean = unit
        .exec(
            "test ! -e /mnt/mmc_ovip_rw/launcher/.nac-launcher.prev && \
             systemctl is-active ovip-pi-wb-0-0.service",
            Duration::from_secs(10),
        )
        .expect("check v2 clean");
    assert_eq!(check_clean.exit_code, 0, "v2 not clean/active:\n{}", check_clean.stdout);

    // --- 2. Broken launcher self-update (rolls back to v2) ---
    unit.put_bytes(
        &pkg_bad,
        "/tmp/update-srv/releases/download/v0.3.0/nac-launcher-0.3.0.nacb",
        0o644,
        Duration::from_secs(90),
    )
    .expect("upload pkg_bad");
    unit.put_bytes(
        manifest_bad.as_bytes(),
        "/tmp/update-srv/update.toml",
        0o644,
        Duration::from_secs(60),
    )
    .expect("upload manifest_bad");

    run_update_unit(&unit, "check");
    assert_eq!(read_unit_status(&unit).phase, UpdatePhase::Done);

    run_update_unit_timeout(&unit, "launcher", Duration::from_secs(200));
    let st_bad = read_unit_status(&unit);
    assert_eq!(st_bad.phase, UpdatePhase::Error, "broken launcher update must fail: {st_bad:?}");
    assert_eq!(
        st_bad.message, "Update failed; the version above runs.",
        "expected short rollback message, got: {:?}",
        st_bad.message
    );
    let after_bad_md5 = unit
        .exec(
            "md5sum /mnt/mmc_ovip_rw/launcher/nac-launcher | awk '{print $1}'",
            Duration::from_secs(10),
        )
        .expect("md5 after bad")
        .stdout
        .trim()
        .to_owned();
    assert_eq!(after_bad_md5, v2_md5, "v2 binary must be restored after broken update");

    // --- 3. Power cut during confirmation window (v2 -> v3) ---
    unit.put_bytes(
        &pkg_v3,
        "/tmp/update-srv/releases/download/v0.3.0/nac-launcher-0.3.0.nacb",
        0o644,
        Duration::from_secs(90),
    )
    .expect("upload pkg_v3");
    unit.put_bytes(
        manifest_v3.as_bytes(),
        "/tmp/update-srv/update.toml",
        0o644,
        Duration::from_secs(60),
    )
    .expect("upload manifest_v3");

    run_update_unit(&unit, "check");
    assert_eq!(read_unit_status(&unit).phase, UpdatePhase::Done);

    let start_v3 = unit
        .exec(
            "rm -f /run/nac-launcher/update-status.toml; \
             systemctl reset-failed nac-update@launcher.service 2>/dev/null || true; \
             systemctl start --no-block nac-update@launcher.service",
            Duration::from_secs(30),
        )
        .expect("start v3 update");
    assert_eq!(start_v3.exit_code, 0, "v3 start failed:\n{}", start_v3.stdout);

    // Wait until `.nac-launcher.prev` exists AND the live binary hash has actually changed
    // (swapped to v3, inside the 45 s confirmation window), then pull the plug!
    let wait_swapped_cmd = format!(
        "test -f /mnt/mmc_ovip_rw/launcher/.nac-launcher.prev && \
         [ \"$(md5sum /mnt/mmc_ovip_rw/launcher/nac-launcher | awk '{{print $1}}')\" != \"{v2_md5}\" ]"
    );
    unit.wait_until(Duration::from_secs(90), Duration::from_millis(500), |u| {
        let out = u.exec(&wait_swapped_cmd, Duration::from_secs(5))?;
        if out.exit_code == 0 { Ok(Some(())) } else { Ok(None) }
    })
    .expect("wait for v3 binary swap during confirmation window");

    unit.cut_power().expect("cut power mid-confirmation");
    unit.reboot().expect("reboot after power cut");

    // Unit boots cleanly on v3, and after 60 s outside safe mode v3 confirms itself and removes
    // `.nac-launcher.prev`.
    unit.wait_until(Duration::from_secs(300), Duration::from_secs(2), |u| {
        let out = u.exec("systemctl is-active ovip-pi-wb-0-0.service", Duration::from_secs(10))?;
        if out.exit_code == 0 && out.stdout.contains("active") { Ok(Some(())) } else { Ok(None) }
    })
    .expect("wait for launcher after power cut");

    let after_cut_md5 = unit
        .exec(
            "md5sum /mnt/mmc_ovip_rw/launcher/nac-launcher | awk '{print $1}'",
            Duration::from_secs(10),
        )
        .expect("md5 after power cut")
        .stdout
        .trim()
        .to_owned();
    assert_ne!(after_cut_md5, v2_md5, "unit should boot into v3 after post-swap power cut");

    unit.wait_until(Duration::from_secs(120), Duration::from_secs(3), |u| {
        let out = u.exec(
            "test ! -e /mnt/mmc_ovip_rw/launcher/.nac-launcher.prev",
            Duration::from_secs(30),
        )?;
        if out.exit_code == 0 { Ok(Some(())) } else { Ok(None) }
    })
    .expect("wait for v3 launcher to confirm update and remove .nac-launcher.prev");

    // Restart local test update server (lost across power cut) for scenarios 4 and 5.
    let prep2 = unit
        .exec(
            "mkdir -p /tmp/update-srv/releases/download/v0.4.0 \
                      /tmp/update-srv/releases/download/v0.5.0 \
                      /run/nac-launcher",
            Duration::from_secs(10),
        )
        .expect("mkdir serve dir 2");
    assert_eq!(prep2.exit_code, 0);
    unit.put_bytes(&server_bin, "/tmp/test-update-server", 0o755, Duration::from_secs(90))
        .expect("re-upload test-update-server");
    unit.put_bytes(&cert_der, "/tmp/update-cert.der", 0o644, Duration::from_secs(60))
        .expect("re-upload cert");
    unit.put_bytes(&key_der, "/tmp/update-key.der", 0o600, Duration::from_secs(60))
        .expect("re-upload key");
    unit.put_bytes(
        override_toml.as_bytes(),
        "/run/nac-launcher/test-update.toml",
        0o644,
        Duration::from_secs(60),
    )
    .expect("re-upload override");
    let srv2 = unit
        .exec(
            &format!(
                "nohup /tmp/test-update-server {SERVER_PORT} /tmp/update-cert.der /tmp/update-key.der /tmp/update-srv >/tmp/test-update-server.log 2>&1 </dev/null & \
                 echo $! >/tmp/test-update-server.pid; sleep 1; kill -0 $(cat /tmp/test-update-server.pid)"
            ),
            Duration::from_secs(15),
        )
        .expect("restart test-update-server");
    assert_eq!(srv2.exit_code, 0);

    // Scenario 4: worker killed with SIGKILL while setup is in its 45 s watch -> KillMode=process
    // keeps setup alive and it finishes confirming v4.
    let mut v4_bin = v1_bin.clone();
    v4_bin.extend_from_slice(b"launcher-v4-worker-killed");
    let pkg_v4 = encode_nacb(&[
        ("nac-launcher-setup", 0o755, &setup_bin),
        ("launcher/nac-launcher", 0o755, &v4_bin),
    ]);
    let manifest_v4 = make_manifest("0.4.0", "nac-launcher-0.4.0.nacb", &pkg_v4);
    unit.put_bytes(
        &pkg_v4,
        "/tmp/update-srv/releases/download/v0.4.0/nac-launcher-0.4.0.nacb",
        0o644,
        Duration::from_secs(90),
    )
    .expect("upload pkg_v4");
    unit.put_bytes(
        manifest_v4.as_bytes(),
        "/tmp/update-srv/update.toml",
        0o644,
        Duration::from_secs(60),
    )
    .expect("upload manifest_v4");
    run_update_unit(&unit, "check");
    let start_v4 = unit
        .exec(
            "rm -f /run/nac-launcher/update-status.toml; \
             systemctl reset-failed nac-update@launcher.service 2>/dev/null || true; \
             systemctl start --no-block nac-update@launcher.service",
            Duration::from_secs(30),
        )
        .expect("start v4");
    assert_eq!(start_v4.exit_code, 0);
    let wait_v4_swapped = format!(
        "test -f /mnt/mmc_ovip_rw/launcher/.nac-launcher.prev && \
         [ \"$(md5sum /mnt/mmc_ovip_rw/launcher/nac-launcher | awk '{{print $1}}')\" != \"{after_cut_md5}\" ]"
    );
    unit.wait_until(Duration::from_secs(90), Duration::from_millis(500), |u| {
        let out = u.exec(&wait_v4_swapped, Duration::from_secs(5))?;
        if out.exit_code == 0 { Ok(Some(())) } else { Ok(None) }
    })
    .expect("wait for v4 swap");
    // Kill ONLY the worker process; setup must survive (KillMode=process) and finish confirming v4.
    let _ = unit.exec(
        "systemctl kill -s SIGKILL --kill-who=main nac-update@launcher.service",
        Duration::from_secs(15),
    );
    unit.wait_until(Duration::from_secs(120), Duration::from_secs(2), |u| {
        let out = u.exec(
            "test ! -e /mnt/mmc_ovip_rw/launcher/.nac-launcher.prev",
            Duration::from_secs(30),
        )?;
        if out.exit_code == 0 { Ok(Some(())) } else { Ok(None) }
    })
    .expect("setup must survive worker SIGKILL and confirm v4");
    let v4_md5 = unit
        .exec(
            "md5sum /mnt/mmc_ovip_rw/launcher/nac-launcher | awk '{print $1}'",
            Duration::from_secs(10),
        )
        .expect("v4 md5")
        .stdout
        .trim()
        .to_owned();
    assert_ne!(v4_md5, after_cut_md5, "v4 binary must remain active after worker SIGKILL");

    // Scenario 5: unit shutdown (/run/prohibit_service_start) mid-watch -> setup rolls back to v4
    // within seconds.
    let mut v5_bin = v1_bin;
    v5_bin.extend_from_slice(b"launcher-v5-shutdown-rollback");
    let pkg_v5 = encode_nacb(&[
        ("nac-launcher-setup", 0o755, &setup_bin),
        ("launcher/nac-launcher", 0o755, &v5_bin),
    ]);
    let manifest_v5 = make_manifest("0.5.0", "nac-launcher-0.5.0.nacb", &pkg_v5);
    unit.put_bytes(
        &pkg_v5,
        "/tmp/update-srv/releases/download/v0.5.0/nac-launcher-0.5.0.nacb",
        0o644,
        Duration::from_secs(90),
    )
    .expect("upload pkg_v5");
    unit.put_bytes(
        manifest_v5.as_bytes(),
        "/tmp/update-srv/update.toml",
        0o644,
        Duration::from_secs(60),
    )
    .expect("upload manifest_v5");
    run_update_unit(&unit, "check");
    let start_v5 = unit
        .exec(
            "rm -f /run/nac-launcher/update-status.toml; \
             systemctl reset-failed nac-update@launcher.service 2>/dev/null || true; \
             systemctl start --no-block nac-update@launcher.service",
            Duration::from_secs(30),
        )
        .expect("start v5");
    assert_eq!(start_v5.exit_code, 0);
    let wait_v5_swapped = format!(
        "test -f /mnt/mmc_ovip_rw/launcher/.nac-launcher.prev && \
         [ \"$(md5sum /mnt/mmc_ovip_rw/launcher/nac-launcher | awk '{{print $1}}')\" != \"{v4_md5}\" ]"
    );
    unit.wait_until(Duration::from_secs(90), Duration::from_millis(500), |u| {
        let out = u.exec(&wait_v5_swapped, Duration::from_secs(5))?;
        if out.exit_code == 0 { Ok(Some(())) } else { Ok(None) }
    })
    .expect("wait for v5 swap");
    // Trigger shutdown marker mid-watch: setup must roll back to v4 promptly.
    let _ = unit.exec("touch /run/prohibit_service_start", Duration::from_secs(10));
    unit.wait_until(Duration::from_secs(30), Duration::from_secs(1), |u| {
        let out = u.exec(
            "md5sum /mnt/mmc_ovip_rw/launcher/nac-launcher | awk '{print $1}'",
            Duration::from_secs(5),
        )?;
        if out.exit_code == 0 && out.stdout.trim() == v4_md5 { Ok(Some(())) } else { Ok(None) }
    })
    .expect("setup must roll back to v4 when unit shutdown begins mid-watch");
    let _ = unit.exec("rm -f /run/prohibit_service_start", Duration::from_secs(10));
}
