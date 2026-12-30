//! Live integration test on a fresh emulated NAC head unit via `nac-testbed`.
//!
//! Verifies that on a fresh boot, `nac-launcher` discovers an app in the versioned `.app` layout,
//! writes its systemd unit file on startup, reloads systemd once, and starts the app on its very
//! first `StartUnit` without systemd 204 returning `LoadFailed`, handing over `NAC_APP_ID`.
//!
//! ```text
//! NACTWIN_TEST_MACHINE=... NAC_LAUNCHER_SETUP=... NAC_LAUNCHER_BIN=... \
//!   cargo test --release -p nac-launcher --test live -- --ignored --nocapture --test-threads=1
//! ```

use std::collections::BTreeSet;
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

fn failed_unit_services(unit: &TestUnit) -> BTreeSet<String> {
    let out = unit
        .exec(
            "systemctl --failed --no-legend --no-pager | awk '{print $1}' | grep -v '^nac-app-' || true",
            Duration::from_secs(15),
        )
        .expect("query failed unit services");
    out.stdout.lines().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect()
}

#[test]
#[ignore = "boots an emulated unit; requires NACTWIN_TEST_MACHINE, NAC_LAUNCHER_SETUP, NAC_LAUNCHER_BIN"]
fn first_start_of_app_on_fresh_unit() {
    let setup_bin = required_binary("NAC_LAUNCHER_SETUP");
    let launcher_bin = required_binary("NAC_LAUNCHER_BIN");

    let mut unit = TestUnit::start_with(Options {
        boot_timeout: Duration::from_secs(300),
        ..Options::default()
    })
    .expect("start fresh test unit");

    // Baseline before installing the launcher (no startup Reload from us).
    let baseline_failed = failed_unit_services(&unit);

    unit.put_bytes(&setup_bin, "/tmp/nac-launcher-setup-live", 0o700, Duration::from_secs(30))
        .expect("upload nac-launcher-setup");
    unit.put_bytes(&launcher_bin, "/tmp/nac-launcher-live", 0o755, Duration::from_secs(30))
        .expect("upload nac-launcher");

    let install = unit
        .exec(
            &format!(
                "/tmp/nac-launcher-setup-live install {} </tmp/nac-launcher-live",
                launcher_bin.len()
            ),
            Duration::from_secs(120),
        )
        .expect("install nac-launcher");
    assert_eq!(install.exit_code, 0, "install failed:\n{}", install.stdout);

    // Place a brand-new app in the versioned `.app` layout and enable its `on_boot` switch in
    // `/mnt/mmc_ovip_rw/settings/launcher.toml`, then reboot into a clean `/run/systemd/system`.
    let seed = unit
        .exec(
            r#"mkdir -p /mnt/mmc_ovip_rw/apps/first-start-0.1.0.app /mnt/mmc_ovip_rw/settings && \
cat >/mnt/mmc_ovip_rw/apps/first-start-0.1.0.app/app.toml <<'EOF'
id = "first-start"
version = "0.1.0"
name = "First Start"
program = "run.sh"
kind = "task"
on_boot = true
on_ignition = false
EOF
cat >/mnt/mmc_ovip_rw/apps/first-start-0.1.0.app/run.sh <<'EOF'
#!/bin/sh
mkdir -p /run/nac-launcher
printf '%s\n' "$NAC_APP_ID" >/run/nac-launcher/first-start.ran
EOF
chmod 755 /mnt/mmc_ovip_rw/apps/first-start-0.1.0.app/run.sh && \
printf '[autostart]\nfirst-start = true\n' >/mnt/mmc_ovip_rw/settings/launcher.toml && \
sync"#,
            Duration::from_secs(20),
        )
        .expect("seed test app and launcher.toml");
    assert_eq!(seed.exit_code, 0, "seed failed:\n{}", seed.stdout);

    unit.reboot().expect("reboot unit for fresh first start");

    // Generous, as a busy host can be several times slower: this isn't about speed.
    let seen_id = unit
        .wait_until(Duration::from_secs(300), Duration::from_secs(2), |u| {
            let out = u.exec(
                "test -f /run/nac-launcher/first-start.ran && cat /run/nac-launcher/first-start.ran",
                Duration::from_secs(10),
            )?;
            if out.exit_code == 0 { Ok(Some(out.stdout.trim().to_owned())) } else { Ok(None) }
        })
        .unwrap_or_else(|err| {
            let state = unit.exec(
                "uptime; systemctl list-jobs --no-pager | head -20; \
                 systemctl status --no-pager nac-app-first-start.service; \
                 ls -la /mnt/mmc_ovip_rw/apps /mnt/mmc_ovip_rw/settings /run/nac-launcher; \
                 journalctl -b --no-pager | grep -i 'nac-' | tail -60",
                Duration::from_secs(30),
            );
            panic!("first-start app did not run on fresh boot: {err:?}\n{state:#?}")
        });
    assert_eq!(seen_id, "first-start", "app must receive NAC_APP_ID from generated unit");

    let unit_file = unit
        .exec("cat /run/systemd/system/nac-app-first-start.service", Duration::from_secs(10))
        .expect("read generated unit file");
    assert_eq!(unit_file.exit_code, 0, "unit file missing:\n{}", unit_file.stdout);
    assert!(
        unit_file.stdout.contains("Environment=NAC_APP_ID=first-start"),
        "unit file missing NAC_APP_ID:\n{}",
        unit_file.stdout
    );

    let journal = unit
        .exec("journalctl -u ovip-pi-wb-0-0.service -b --no-pager", Duration::from_secs(10))
        .expect("read launcher journal");
    assert!(
        !journal.stdout.contains("failed to load"),
        "unexpected systemd LoadFailed in launcher journal:\n{}",
        journal.stdout
    );

    // Compare the unit's own failed services after our startup Reload against the baseline
    // without our reload: our Reload must not break any of the unit's own services.
    let after_reload_failed = failed_unit_services(&unit);
    let newly_failed: Vec<&String> = after_reload_failed.difference(&baseline_failed).collect();
    assert!(
        newly_failed.is_empty(),
        "startup Reload caused new unit service failures: {newly_failed:?} (baseline={baseline_failed:?}, after={after_reload_failed:?})"
    );
}
