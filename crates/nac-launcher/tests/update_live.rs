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
//!   NAC_LAUNCHER_SETUP=target/armv7-unknown-linux-musleabi/release/nac-launcher-setup \
//!   NAC_LAUNCHER_TEST_BIN=target/armv7-unknown-linux-musleabi/release/nac-launcher \
//!   NAC_TEST_UPDATE_SERVER=target/armv7-unknown-linux-musleabi/release/examples/test_update_server \
//!   cargo test --release -p nac-launcher --test update_live -- --ignored --nocapture --test-threads=1
//! ```

use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use nac_apps::AppVersion;
use nac_launcher::update::manifest::{SIG_HEADER_PREFIX, verify_and_parse};
use nac_launcher::update::nacb::BUNDLE_MAGIC;
use nac_launcher::update::status::{UpdatePhase, UpdateStatus};
use nac_testbed::{Options, TestUnit};
use rcgen::{CertificateParams, DnType, KeyPair, SanType};
use ring::digest;
use ring::signature::{Ed25519KeyPair, KeyPair as _};

const SERVER_PORT: u16 = 18443;

fn required_binary(var: &str) -> Vec<u8> {
    let path = env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| panic!("set {var} to the ARMv7 binary path before running live tests"));
    fs::read(&path).unwrap_or_else(|err| panic!("read {} ({var}): {err}", path.display()))
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn encode_nacb(entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(BUNDLE_MAGIC);
    for &(rel, mode, data) in entries {
        out.extend_from_slice(&(rel.len() as u16).to_le_bytes());
        out.extend_from_slice(&mode.to_le_bytes());
        out.extend_from_slice(&(data.len() as u64).to_le_bytes());
        out.extend_from_slice(rel.as_bytes());
        out.extend_from_slice(data);
    }
    out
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
    unit.wait_until(Duration::from_secs(90), Duration::from_millis(500), |u| {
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
#[ignore = "boots an emulated unit; requires NACTWIN_TEST_MACHINE, NAC_LAUNCHER_SETUP, NAC_LAUNCHER_TEST_BIN, NAC_TEST_UPDATE_SERVER"]
fn live_app_update_revert_and_failure_modes_on_unit() {
    let setup_bin = required_binary("NAC_LAUNCHER_SETUP");
    let launcher_bin = required_binary("NAC_LAUNCHER_TEST_BIN");
    let server_bin = required_binary("NAC_TEST_UPDATE_SERVER");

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

    // 3. Boot fresh emulated unit and install the test-override launcher.
    let mut unit = TestUnit::start_with(Options {
        boot_timeout: Duration::from_secs(300),
        ..Options::default()
    })
    .expect("start fresh test unit");

    let launcher_bundle = encode_nacb(&[("launcher/nac-launcher", 0o755, &launcher_bin)]);
    unit.put_bytes(&setup_bin, "/tmp/nac-launcher-setup-live", 0o700, Duration::from_secs(90))
        .expect("upload nac-launcher-setup");
    unit.put_bytes(&launcher_bundle, "/tmp/nac-launcher-live.nacb", 0o644, Duration::from_secs(90))
        .expect("upload nac-launcher bundle");

    let install = unit
        .exec(
            &format!(
                "/tmp/nac-launcher-setup-live install {} </tmp/nac-launcher-live.nacb",
                launcher_bundle.len()
            ),
            Duration::from_secs(120),
        )
        .expect("install nac-launcher");
    assert_eq!(install.exit_code, 0, "install failed:\n{}", install.stdout);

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
