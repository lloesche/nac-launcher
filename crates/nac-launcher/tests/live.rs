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

mod common;

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use common::{install_launcher, required_binary};
use nac_testbed::{Options, Picture, Screen, TestUnit};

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
    let mut unit = TestUnit::start_with(Options {
        boot_timeout: Duration::from_secs(300),
        ..Options::default()
    })
    .expect("start fresh test unit");

    // Baseline before installing the launcher (no startup Reload from us).
    let baseline_failed = failed_unit_services(&unit);

    install_launcher(&unit);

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

fn is_launcher_bg(pic: &Picture) -> bool {
    // Sample inside the launcher's empty lower list area (screen y = 260..360, below rows 1-2).
    // Launcher background is #101827 (16, 24, 39).
    let Some([r, g, b, _]) = pic.pixel(400, 320) else {
        return false;
    };
    r <= 40 && g <= 55 && (25..=70).contains(&b)
}

fn is_solid_green(pic: &Picture) -> bool {
    // win-a fills the 800x425 surface (screen y = 55..480) with #20d040 (tolerating display dimming).
    let Some([r, g, b, _]) = pic.pixel(400, 260) else {
        return false;
    };
    g > 90 && g > r.saturating_mul(2) && g > b.saturating_mul(2)
}

fn is_solid_magenta(pic: &Picture) -> bool {
    // win-b fills the 800x425 surface (screen y = 55..480) with #d020c0 (tolerating display dimming).
    let Some([r, g, b, _]) = pic.pixel(400, 260) else {
        return false;
    };
    r > 90 && b > 80 && r > g.saturating_mul(2) && b > g.saturating_mul(2)
}

fn service_main_pid(unit: &TestUnit, service: &str) -> u32 {
    let out = unit
        .exec(
            &format!("systemctl show -p MainPID {service} | cut -d= -f2"),
            Duration::from_secs(30),
        )
        .expect("query service MainPID");
    let pid: u32 = out
        .stdout
        .trim()
        .parse()
        .unwrap_or_else(|e| panic!("invalid MainPID for {service} ({:?}): {e}", out.stdout));
    assert!(pid > 0, "MainPID for {service} must be > 0");
    pid
}

/// Prints `ActiveState=…` of win-a's service. `systemctl is-active` won't do for one that has ended:
/// once the unit's systemd has unloaded it, the answer is `unknown`.
const WIN_A_STATE: &str =
    "SYSTEMD_PAGER=cat systemctl show --no-pager -p ActiveState nac-app-win-a.service";

fn shot_dir() -> PathBuf {
    env::var_os("NAC_LIVE_SHOT_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| env::temp_dir().join("nac-window-live-shots"))
}

fn save_shot(unit: &TestUnit, name: &str) -> Option<PathBuf> {
    let dir = shot_dir();
    let _ = fs::create_dir_all(&dir);
    let path = dir.join(format!("{name}.png"));
    let png = unit.screenshot(Screen::Touch).ok()?;
    fs::write(&path, png).ok()?;
    Some(path)
}

fn wait_touch_or_diag(
    unit: &TestUnit,
    step: &str,
    timeout: Duration,
    predicate: impl FnMut(&Picture) -> bool,
) {
    match unit.wait_for_picture(Screen::Touch, timeout, predicate) {
        Ok(pic) => {
            let dir = shot_dir();
            if fs::create_dir_all(&dir).is_ok() {
                let _ = fs::write(dir.join(format!("{step}.png")), pic.png());
            }
        }
        Err(err) => {
            let shot = save_shot(unit, &format!("FAIL-{step}"));
            let diag = unit.exec(
                "systemctl status --no-pager -n 20 ovip-pi-wb-0-0.service nac-app-win-a.service nac-app-win-b.service",
                Duration::from_secs(30),
            );
            panic!("{step} failed: {err:?}\nscreenshot={shot:?}\n{diag:#?}");
        }
    }
}

fn open_connect_apps(unit: &TestUnit) {
    let _ = unit.exec(
        "dbus-send --system --print-reply --dest=com.ovip.hmi.PortalBrowserService \
         /OPortalBrowserHMIService \
         com.ovip.hmi.PortalBrowserHMIService.sltShowPortalBrowserScreen int32:0 || true",
        Duration::from_secs(20),
    );
}

#[test]
#[ignore = "boots an emulated unit; requires NACTWIN_TEST_MACHINE, NAC_LAUNCHER_SETUP, NAC_LAUNCHER_BIN, NAC_WINDOW_TEST_APP"]
fn window_handover_on_unit() {
    let app_bin = required_binary("NAC_WINDOW_TEST_APP");

    let mut unit = TestUnit::start_with(Options {
        boot_timeout: Duration::from_secs(300),
        ..Options::default()
    })
    .expect("start fresh test unit");

    install_launcher(&unit);
    unit.put_bytes(&app_bin, "/tmp/window-test-app", 0o755, Duration::from_secs(30))
        .expect("upload window-test-app");

    let seed = unit
        .exec(
            r#"mount -o remount,rw / && touch /usr/share/brw/local/ActivateWebPortal.txt && mount -o remount,ro / && \
mkdir -p /mnt/mmc_ovip_rw/apps/win-a-0.1.0.app /mnt/mmc_ovip_rw/apps/win-b-0.1.0.app && \
cp /tmp/window-test-app /mnt/mmc_ovip_rw/apps/win-a-0.1.0.app/win-a && \
cp /tmp/window-test-app /mnt/mmc_ovip_rw/apps/win-b-0.1.0.app/win-b && \
chmod 755 /mnt/mmc_ovip_rw/apps/win-a-0.1.0.app/win-a /mnt/mmc_ovip_rw/apps/win-b-0.1.0.app/win-b && \
cat >/mnt/mmc_ovip_rw/apps/win-a-0.1.0.app/app.toml <<'EOF'
id = "win-a"
version = "0.1.0"
name = "Win A"
program = "win-a"
kind = "window"
on_boot = false
on_ignition = false
EOF
cat >/mnt/mmc_ovip_rw/apps/win-b-0.1.0.app/app.toml <<'EOF'
id = "win-b"
version = "0.1.0"
name = "Win B"
program = "win-b"
kind = "window"
on_boot = false
on_ignition = false
EOF
sync"#,
            Duration::from_secs(60),
        )
        .expect("seed win-a and win-b");
    assert_eq!(seed.exit_code, 0, "seed failed:\n{}", seed.stdout);

    unit.reboot().expect("reboot unit with win-a and win-b");

    // Wait for launcher to be running and its handover socket bound.
    unit.wait_until(Duration::from_secs(300), Duration::from_secs(2), |u| {
        let out = u.exec("test -S /run/nac-launcher/window.sock", Duration::from_secs(30))?;
        Ok((out.exit_code == 0).then_some(()))
    })
    .unwrap_or_else(|err| {
        let diag = unit.exec(
            "systemctl status --no-pager ovip-pi-wb-0-0.service; ls -la /run/nac-launcher; \
             journalctl -u ovip-pi-wb-0-0.service -b --no-pager | tail -40",
            Duration::from_secs(30),
        );
        panic!("launcher window.sock did not appear: {err:?}\n{diag:#?}")
    });

    // Wait for HMI to finish booting and open Connect Apps via PortalBrowserService.
    let mut launcher_shown = false;
    for attempt in 0..8 {
        open_connect_apps(&unit);
        if unit.wait_for_picture(Screen::Touch, Duration::from_secs(15), is_launcher_bg).is_ok() {
            launcher_shown = true;
            break;
        }
        eprintln!("waiting for launcher page (attempt {attempt})...");
    }
    if !launcher_shown {
        let px = unit
            .screenshot(Screen::Touch)
            .ok()
            .and_then(|png| Picture::from_png(png).ok())
            .map(|p| (p.pixel(700, 440), p.pixel(400, 260), p.pixel(100, 100)));
        let diag = unit.exec(
            "systemctl status --no-pager ovip-pi-wb-0-0.service ovip-sys-brw-webbrowser.service; \
             journalctl -u ovip-pi-wb-0-0.service -b --no-pager | tail -40",
            Duration::from_secs(30),
        );
        panic!("launcher page did not appear (pixels={px:?})\n{diag:#?}");
    }

    // 1. Tap tile 1 (Win A, screen x = 140, y = 150) -> green window appears.
    eprintln!("step 1: open win-a");
    unit.tap(140, 150).expect("tap win-a tile");
    wait_touch_or_diag(&unit, "01-win-a-open", Duration::from_secs(60), is_solid_green);
    let pid_a1 = service_main_pid(&unit, "nac-app-win-a.service");

    // 2. Tap left half of win-a (screen x=200, y=260) -> WindowAction::Close -> launcher returns.
    eprintln!("step 2: close win-a (pid={pid_a1}) via tap");
    unit.tap(200, 260).expect("tap win-a to close");
    wait_touch_or_diag(&unit, "02-launcher-after-close", Duration::from_secs(45), is_launcher_bg);

    // 3. Tap tile 1 again -> win-a reopens with the SAME PID (no restart!).
    eprintln!("step 3: reopen win-a (expect same pid)");
    unit.tap(140, 150).expect("reopen win-a");
    wait_touch_or_diag(&unit, "03-win-a-reopen", Duration::from_secs(45), is_solid_green);
    let pid_a2 = service_main_pid(&unit, "nac-app-win-a.service");
    assert_eq!(pid_a1, pid_a2, "reopening win-a must not restart the app");

    // 4. Switch to Radio (setVisible false) and back (setVisible true) -> green window stays!
    eprintln!("step 4: cover/uncover via setVisible false/true");
    let _ = unit.exec(
        "dbus-send --system --type=method_call --dest=conn.brw.Browser1000000 \
         /Browser/IWebPageWindow1 conn.brw.IWebPageWindow.setVisible boolean:false",
        Duration::from_secs(30),
    );
    std::thread::sleep(Duration::from_millis(300));
    let _ = unit.exec(
        "dbus-send --system --type=method_call --dest=conn.brw.Browser1000000 \
         /Browser/IWebPageWindow1 conn.brw.IWebPageWindow.setVisible boolean:true",
        Duration::from_secs(30),
    );
    wait_touch_or_diag(&unit, "04-win-a-after-radio", Duration::from_secs(30), is_solid_green);

    // 5. kill -9 win-a -> launcher reclaims touchscreen automatically!
    eprintln!("step 5: kill -9 win-a");
    let _ = unit.exec(&format!("kill -9 {pid_a2}"), Duration::from_secs(30));
    wait_touch_or_diag(&unit, "05-launcher-after-kill9", Duration::from_secs(45), is_launcher_bg);

    // 6. Open win-b (tile 2, screen x = 400, y = 150) -> magenta; kill -STOP win-b ->
    // systemd watchdog stops hung win-b, its socket closes, and launcher reclaims touchscreen.
    eprintln!("step 6: open win-b + kill -STOP");
    unit.tap(400, 150).expect("tap win-b tile");
    wait_touch_or_diag(&unit, "06a-win-b-open", Duration::from_secs(60), is_solid_magenta);
    let pid_b = service_main_pid(&unit, "nac-app-win-b.service");
    let _ = unit.exec(&format!("kill -STOP {pid_b}"), Duration::from_secs(30));
    wait_touch_or_diag(
        &unit,
        "06b-launcher-after-kill-stop",
        Duration::from_secs(60),
        is_launcher_bg,
    );

    // 7. Restart launcher while win-a holds the window -> win-a sees EOF and closes surface,
    // new launcher re-registers on HELLO HELD, launcher page reappears AND accepts a tap without
    // hiding/reopening Connect Apps!
    eprintln!("step 7: restart launcher while win-a holds window");
    unit.tap(140, 150).expect("open win-a before launcher restart");
    wait_touch_or_diag(&unit, "07a-win-a-before-restart", Duration::from_secs(60), is_solid_green);
    let launcher_pid_1 = service_main_pid(&unit, "ovip-pi-wb-0-0.service");
    let restart1 = unit
        .exec(&format!("kill -TERM {launcher_pid_1}"), Duration::from_secs(30))
        .expect("trigger launcher restart 1");
    assert_eq!(restart1.exit_code, 0, "restart 1 failed: {}", restart1.stdout);
    let launcher_pid_2 = unit
        .wait_until(Duration::from_secs(60), Duration::from_secs(1), |u| {
            let out = u.exec(
                "systemctl show -p MainPID ovip-pi-wb-0-0.service | cut -d= -f2",
                Duration::from_secs(15),
            )?;
            let pid = out.stdout.trim().parse::<u32>().unwrap_or(0);
            Ok((pid > 0 && pid != launcher_pid_1).then_some(pid))
        })
        .expect("launcher did not get a new PID in step 7");
    wait_touch_or_diag(
        &unit,
        "07b-launcher-after-restart",
        Duration::from_secs(60),
        is_launcher_bg,
    );
    // Let the restarted launcher complete its initial systemd unit poll before tapping.
    std::thread::sleep(Duration::from_secs(4));
    eprintln!(
        "step 7b: tap win-a right after launcher restart (pid {launcher_pid_1} -> {launcher_pid_2}, no hide/show)"
    );
    unit.tap(140, 150).expect("tap win-a after launcher restart");
    wait_touch_or_diag(&unit, "07c-win-a-after-restart", Duration::from_secs(60), is_solid_green);

    // 8. Close win-a so the launcher page itself is on screen, restart launcher, and verify a tap
    // works right away without hiding/reopening Connect Apps.
    eprintln!("step 8: restart launcher while launcher page is visible, then tap win-a");
    unit.tap(200, 260).expect("close win-a before step 8");
    wait_touch_or_diag(
        &unit,
        "08a-launcher-before-restart",
        Duration::from_secs(45),
        is_launcher_bg,
    );
    let restart2 = unit
        .exec(&format!("kill -TERM {launcher_pid_2}"), Duration::from_secs(30))
        .expect("trigger launcher restart 2");
    assert_eq!(restart2.exit_code, 0, "restart 2 failed: {}", restart2.stdout);
    let launcher_pid_3 = unit
        .wait_until(Duration::from_secs(60), Duration::from_secs(1), |u| {
            let out = u.exec(
                "systemctl show -p MainPID ovip-pi-wb-0-0.service | cut -d= -f2",
                Duration::from_secs(15),
            )?;
            let pid = out.stdout.trim().parse::<u32>().unwrap_or(0);
            Ok((pid > 0 && pid != launcher_pid_2).then_some(pid))
        })
        .expect("launcher did not get a new PID in step 8");
    wait_touch_or_diag(
        &unit,
        "08b-launcher-after-restart",
        Duration::from_secs(60),
        is_launcher_bg,
    );
    std::thread::sleep(Duration::from_secs(4));
    eprintln!(
        "step 8b: tap win-a right after visible launcher restart (pid {launcher_pid_2} -> {launcher_pid_3})"
    );
    unit.tap(140, 150).expect("tap win-a after visible launcher restart");
    wait_touch_or_diag(
        &unit,
        "08c-win-a-after-visible-restart",
        Duration::from_secs(60),
        is_solid_green,
    );

    // 9. One app per screen: close win-a back to the grid (win-a stays running in the background),
    // then tap win-b -> win-b opens immediately and nac-app-win-a.service is stopped.
    eprintln!("step 9: close win-a to grid, then tap win-b (win-a must stop, win-b opens)");
    unit.tap(200, 260).expect("close win-a before step 9");
    wait_touch_or_diag(&unit, "09a-launcher-before-win-b", Duration::from_secs(45), is_launcher_bg);
    assert_ne!(
        service_main_pid(&unit, "nac-app-win-a.service"),
        0,
        "win-a should still be running when returning to launcher"
    );
    unit.tap(400, 150).expect("tap win-b while win-a runs");
    wait_touch_or_diag(
        &unit,
        "09b-win-b-replaced-win-a",
        Duration::from_secs(60),
        is_solid_magenta,
    );
    unit.wait_until(Duration::from_secs(30), Duration::from_secs(1), |u| {
        let out =
            u.exec("systemctl is-active nac-app-win-a.service || true", Duration::from_secs(10))?;
        let state = out.stdout.trim();
        Ok((state == "inactive" || state == "failed").then_some(()))
    })
    .expect("nac-app-win-a.service should be stopped after tapping win-b");

    // 10. Stop button in App info: start win-a, return to grid, open App info, confirm win-a is
    // still running, tap Stop on win-a -> clean stop (`inactive`), process gone, and stays stopped
    // past `RestartSec` (5 s).
    eprintln!("step 10: start win-a, open App info, tap Stop on win-a");
    unit.tap(200, 260).expect("close win-b before step 10");
    wait_touch_or_diag(&unit, "10a-launcher-before-win-a", Duration::from_secs(45), is_launcher_bg);
    unit.tap(140, 150).expect("tap win-a tile");
    wait_touch_or_diag(&unit, "10b-win-a-open", Duration::from_secs(60), is_solid_green);
    let pid_a10 = service_main_pid(&unit, "nac-app-win-a.service");
    unit.tap(200, 260).expect("close win-a to launcher grid");
    wait_touch_or_diag(&unit, "10c-launcher-grid", Duration::from_secs(45), is_launcher_bg);
    // Tap bottom-right "App info" corner (page [610, 365, 190, 60] -> screen y + 55).
    unit.tap(700, 450).expect("open App info");
    std::thread::sleep(Duration::from_millis(600));
    let before_stop = unit
        .exec("systemctl is-active nac-app-win-a.service || true", Duration::from_secs(10))
        .expect("check win-a active before Stop tap");
    assert_eq!(
        before_stop.stdout.trim(),
        "active",
        "win-a must still be running right before tapping Stop in App info"
    );
    // Row 0 is Launcher (y=60), Row 1 is win-a (y=162). Stop button is [100, 198, 110, 60] ->
    // center (155, 228) in page coords, (155, 283) in screen coords.
    unit.tap(155, 283).expect("tap Stop on win-a in App info");
    unit.wait_until(Duration::from_secs(30), Duration::from_secs(1), |u| {
        let out = u.exec(
            &format!("{WIN_A_STATE}; test ! -d /proc/{pid_a10} && echo GONE || true"),
            Duration::from_secs(10),
        )?;
        let gone = out.stdout.lines().any(|l| l.trim() == "GONE");
        let inactive = out.stdout.lines().any(|l| l.trim() == "ActiveState=inactive");
        Ok((gone && inactive).then_some(()))
    })
    .expect("nac-app-win-a.service must stop cleanly (inactive, process gone) after Stop tap");
    // Verify it does not auto-restart after RestartSec (5 s).
    std::thread::sleep(Duration::from_secs(7));
    let after_wait = unit
        .exec(WIN_A_STATE, Duration::from_secs(10))
        .expect("check win-a stays stopped after RestartSec");
    assert_eq!(
        after_wait.stdout.trim(),
        "ActiveState=inactive",
        "win-a must stay inactive after RestartSec (5 s)"
    );

    eprintln!("all 10 handover steps passed! screenshots in {}", shot_dir().display());
}
