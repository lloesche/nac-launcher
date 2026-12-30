//! Live integration tests on an emulated NAC head unit via `nac-testbed`.
//!
//! Requires a prepared read-only base machine whose `/` is read-only (`NACTWIN_TEST_MACHINE`),
//! a built ARMv7 `nac-launcher-setup` (`NAC_LAUNCHER_SETUP`), and a stand-in ARMv7 launcher binary
//! that claims `conn.brw.Browser1000000` and answers `WATCHDOG=1` (`NAC_TEST_LAUNCHER`):
//!
//! ```text
//! NACTWIN_TEST_MACHINE=... NAC_LAUNCHER_SETUP=... NAC_TEST_LAUNCHER=... \
//!   cargo test -p nac-launcher-install --test live -- --ignored --nocapture --test-threads=1
//! ```

use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use nac_testbed::{Options, TestUnit};

fn start_unit() -> TestUnit {
    TestUnit::start_with(Options { boot_timeout: Duration::from_secs(300), ..Options::default() })
        .expect("start test unit")
}

fn required_binary(var: &str) -> Vec<u8> {
    let path = env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| panic!("set {var} to the ARMv7 binary path before running live tests"));
    fs::read(&path).unwrap_or_else(|err| panic!("read {} ({var}): {err}", path.display()))
}

fn root_mount_mode(unit: &TestUnit) -> String {
    let out = unit
        .exec("awk '$2 == \"/\" { print $4 }' /proc/mounts | tail -n 1", Duration::from_secs(10))
        .expect("read /proc/mounts");
    assert_eq!(out.exit_code, 0, "stdout: {}", out.stdout);
    let opts = out.stdout.trim();
    if opts.split(',').any(|o| o == "ro") {
        "ro".to_owned()
    } else if opts.split(',').any(|o| o == "rw") {
        "rw".to_owned()
    } else {
        panic!("unexpected root mount options: {opts:?}");
    }
}

/// Ensures `/` is read-only before running `nac-launcher-setup`. Fails the test if `/` cannot be
/// read-only so read-only assertions are never silently skipped.
fn ensure_root_ro(unit: &TestUnit) {
    if root_mount_mode(unit) == "ro" {
        return;
    }
    let out =
        unit.exec("sync && mount -o remount,ro /", Duration::from_secs(20)).expect("remount / ro");
    assert_eq!(
        out.exit_code, 0,
        "root filesystem must be read-only for live tests (remount failed: {})",
        out.stdout
    );
    assert_eq!(root_mount_mode(unit), "ro");
}

fn wm_md5(unit: &TestUnit) -> String {
    let out = unit
        .exec("md5sum /etc/windowmanager.conf | awk '{print $1}'", Duration::from_secs(10))
        .expect("md5sum windowmanager.conf");
    assert_eq!(out.exit_code, 0, "stdout: {}", out.stdout);
    out.stdout.trim().to_owned()
}

fn wait_for_status(unit: &TestUnit, setup_bin: &[u8], expected: &str, msg: &str) {
    unit.put_bytes(setup_bin, "/tmp/setup-status", 0o700, Duration::from_secs(30))
        .expect("upload setup for status poll");
    let out = unit
        .wait_until(Duration::from_secs(45), Duration::from_secs(2), |u| {
            let st = u.exec("/tmp/setup-status status", Duration::from_secs(15))?;
            if st.exit_code == 0 && st.stdout.contains(expected) {
                Ok(Some(st.stdout))
            } else {
                Ok(None)
            }
        })
        .expect(msg);
    assert!(out.contains(expected), "{msg}:\n{out}");
}

#[test]
#[ignore = "boots an emulated unit; requires NACTWIN_TEST_MACHINE, NAC_LAUNCHER_SETUP, NAC_TEST_LAUNCHER"]
fn read_only_root_install_reboot_status_uninstall_reboot() {
    let setup_bin = required_binary("NAC_LAUNCHER_SETUP");
    let launcher_bin = required_binary("NAC_TEST_LAUNCHER");

    let mut unit = start_unit();
    let orig_wm_md5 = wm_md5(&unit);

    unit.put_bytes(&setup_bin, "/tmp/nac-launcher-setup-live", 0o700, Duration::from_secs(30))
        .expect("upload nac-launcher-setup");
    unit.put_bytes(&launcher_bin, "/tmp/test-launcher", 0o755, Duration::from_secs(30))
        .expect("upload test launcher");

    // 1. Verify / is read-only, install, and verify / is read-only again.
    ensure_root_ro(&unit);
    let out = unit
        .exec(
            &format!(
                "/tmp/nac-launcher-setup-live install {} </tmp/test-launcher",
                launcher_bin.len()
            ),
            Duration::from_secs(120),
        )
        .expect("run install");
    assert_eq!(out.exit_code, 0, "install failed:\n{}", out.stdout);
    assert!(out.stdout.contains("DONE ok wm=1"), "stdout:\n{}", out.stdout);
    assert_eq!(root_mount_mode(&unit), "ro", "/ must be read-only again after install");
    let swapped_wm_md5 = wm_md5(&unit);
    assert_ne!(swapped_wm_md5, orig_wm_md5, "windowmanager.conf should have swapped priorities");

    // 2. Reboot and check status: launcher must start at boot, windowmanager.conf stays swapped.
    unit.reboot().expect("reboot after install");
    wait_for_status(
        &unit,
        &setup_bin,
        "STATUS state=installed running=yes wm=swapped writable=no",
        "launcher should reach running=yes after reboot",
    );

    // 3. Verify / is read-only, uninstall, and verify / is read-only again.
    unit.put_bytes(&setup_bin, "/tmp/nac-launcher-setup-live", 0o700, Duration::from_secs(30))
        .expect("re-upload setup before uninstall");
    ensure_root_ro(&unit);
    let uout = unit
        .exec("/tmp/nac-launcher-setup-live uninstall", Duration::from_secs(90))
        .expect("run uninstall");
    assert_eq!(uout.exit_code, 0, "uninstall failed:\n{}", uout.stdout);
    assert!(uout.stdout.contains("DONE ok wm=1"), "stdout:\n{}", uout.stdout);
    assert_eq!(root_mount_mode(&unit), "ro", "/ must be read-only again after uninstall");
    assert_eq!(
        wm_md5(&unit),
        orig_wm_md5,
        "windowmanager.conf must be byte-for-byte original after uninstall"
    );

    // 4. Reboot again and verify the original browser comes up cleanly.
    unit.reboot().expect("reboot after uninstall");
    wait_for_status(
        &unit,
        &setup_bin,
        "STATUS state=original running=yes wm=stock writable=no",
        "original browser should reach running=yes after reboot",
    );
}

#[test]
#[ignore = "boots an emulated unit; requires NACTWIN_TEST_MACHINE, NAC_LAUNCHER_SETUP, NAC_TEST_LAUNCHER"]
fn interrupted_states_recover_on_install_and_uninstall() {
    let setup_bin = required_binary("NAC_LAUNCHER_SETUP");
    let launcher_bin = required_binary("NAC_TEST_LAUNCHER");

    let mut unit = start_unit();
    let orig_wm_md5 = wm_md5(&unit);
    ensure_root_ro(&unit);

    // Create a half-finished state by hand: leftover temp files + swapped windowmanager.conf
    // without a drop-in, then reboot.
    let seed = unit
        .exec(
            "mount -o remount,rw / && \
             sed -i -e '/^NAV /s/ 2 / 3 /' -e '/^WMDM /s/ 3 / 2 /' /etc/windowmanager.conf && \
             mkdir -p /etc/systemd/system/ovip-pi-wb-0-0.service.d && \
             printf partial >/etc/.windowmanager.conf.tmp && \
             printf partial >/etc/systemd/system/ovip-pi-wb-0-0.service.d/.99-launcher.conf.tmp && \
             sync && mount -o remount,ro /",
            Duration::from_secs(20),
        )
        .expect("seed interrupted state");
    assert_eq!(seed.exit_code, 0, "seed failed: {}", seed.stdout);

    // Reboot, then recover with `install`: temp files gone, launcher running, / back to ro.
    unit.reboot().expect("reboot with interrupted state");
    ensure_root_ro(&unit);
    unit.put_bytes(&setup_bin, "/tmp/nac-launcher-setup-live", 0o700, Duration::from_secs(30))
        .expect("upload setup");
    unit.put_bytes(&launcher_bin, "/tmp/test-launcher", 0o755, Duration::from_secs(30))
        .expect("upload launcher");
    let iout = unit
        .exec(
            &format!(
                "/tmp/nac-launcher-setup-live install {} </tmp/test-launcher",
                launcher_bin.len()
            ),
            Duration::from_secs(120),
        )
        .expect("install from interrupted state");
    assert_eq!(iout.exit_code, 0, "install recovery failed:\n{}", iout.stdout);
    assert_eq!(root_mount_mode(&unit), "ro");
    assert_no_leftovers(&unit);

    // Now seed the half-finished state again (remove drop-in, leave swapped wm + temp files),
    // reboot, and recover with `uninstall`: temp files gone, original wm byte-for-byte, / ro.
    let seed2 = unit
        .exec(
            "mount -o remount,rw / && \
             rm -f /etc/systemd/system/ovip-pi-wb-0-0.service.d/99-launcher.conf && \
             printf partial >/etc/.windowmanager.conf.tmp && \
             printf partial >/etc/systemd/system/ovip-pi-wb-0-0.service.d/.99-launcher.conf.tmp && \
             sync && mount -o remount,ro /",
            Duration::from_secs(20),
        )
        .expect("seed interrupted state for uninstall");
    assert_eq!(seed2.exit_code, 0, "seed2 failed: {}", seed2.stdout);

    unit.reboot().expect("reboot before uninstall recovery");
    ensure_root_ro(&unit);
    unit.put_bytes(&setup_bin, "/tmp/nac-launcher-setup-live", 0o700, Duration::from_secs(30))
        .expect("upload setup for uninstall recovery");
    let uout = unit
        .exec("/tmp/nac-launcher-setup-live uninstall", Duration::from_secs(90))
        .expect("uninstall from interrupted state");
    assert_eq!(uout.exit_code, 0, "uninstall recovery failed:\n{}", uout.stdout);
    assert_eq!(root_mount_mode(&unit), "ro");
    assert_eq!(wm_md5(&unit), orig_wm_md5);
    assert_no_leftovers(&unit);
}

#[test]
#[ignore = "boots an emulated unit; requires NACTWIN_TEST_MACHINE, NAC_LAUNCHER_SETUP, NAC_TEST_LAUNCHER"]
fn power_cut_during_writable_phase_recovers_cleanly() {
    let setup_bin = required_binary("NAC_LAUNCHER_SETUP");
    let launcher_bin = required_binary("NAC_TEST_LAUNCHER");

    let mut unit = start_unit();
    let orig_wm_md5 = wm_md5(&unit);

    unit.put_bytes(&setup_bin, "/tmp/nac-launcher-setup-live", 0o700, Duration::from_secs(30))
        .expect("upload nac-launcher-setup");
    unit.put_bytes(&launcher_bin, "/tmp/test-launcher", 0o755, Duration::from_secs(30))
        .expect("upload test launcher");
    ensure_root_ro(&unit);

    // The writable phase is short, so the loop that waits for it starts no other program.
    let start = unit
        .exec(
            &format!(
                r#"(
                (exec /tmp/nac-launcher-setup-live install {} </tmp/test-launcher >/tmp/inst.log 2>&1) &
                pid=$!
                root_is_writable() {{
                    while read -r _ at _ options _; do
                        [ "$at" = / ] && last=$options
                    done </proc/mounts
                    case ",$last," in *,rw,*) true ;; *) false ;; esac
                }}
                while kill -0 $pid 2>/dev/null; do
                    root_is_writable || continue
                    kill -STOP $pid
                    root_is_writable && echo FROZEN_RW && exit 0
                    kill -CONT $pid
                done
                echo MISSED; cat /tmp/inst.log; exit 1
                )"#,
                launcher_bin.len()
            ),
            Duration::from_secs(120),
        )
        .expect("trigger writable phase");
    assert_eq!(start.exit_code, 0, "missed writable phase:\n{}", start.stdout);
    assert!(start.stdout.contains("FROZEN_RW"), "stdout:\n{}", start.stdout);
    unit.cut_power().expect("cut power during writable phase");

    // Reboot against the same storage overlay, verify /etc/windowmanager.conf is intact, and
    // verify uninstall recovers cleanly back to original state with / read-only.
    unit.reboot().expect("reboot after power cut");
    let wm_check = unit
        .exec(
            "test -s /etc/windowmanager.conf && grep -q '^RVC ' /etc/windowmanager.conf",
            Duration::from_secs(10),
        )
        .expect("check windowmanager.conf");
    assert_eq!(wm_check.exit_code, 0, "windowmanager.conf was damaged by power cut");

    unit.put_bytes(&setup_bin, "/tmp/nac-launcher-setup-live", 0o700, Duration::from_secs(30))
        .expect("re-upload setup after power cut");
    ensure_root_ro(&unit);
    let uout = unit
        .exec("/tmp/nac-launcher-setup-live uninstall", Duration::from_secs(90))
        .expect("uninstall after power cut");
    assert_eq!(uout.exit_code, 0, "uninstall recovery failed:\n{}", uout.stdout);
    assert_eq!(root_mount_mode(&unit), "ro", "/ must be read-only after recovery");
    assert_eq!(wm_md5(&unit), orig_wm_md5, "windowmanager.conf must be restored byte-for-byte");
    assert_no_leftovers(&unit);
}

/// Minimal 96-byte static 32-bit ARM EABI ELF that executes `_exit(1)` (`mov r0,#1; mov r7,#1; svc 0`).
const ARM_EXIT_1_ELF: &[u8] = &[
    // ELF32 header (52 bytes)
    0x7f, b'E', b'L', b'F', 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, // e_ident
    2, 0, // e_type = ET_EXEC
    40, 0, // e_machine = EM_ARM
    1, 0, 0, 0, // e_version = 1
    0x54, 0x00, 0x01, 0x00, // e_entry = 0x00010054
    52, 0, 0, 0, // e_phoff = 52
    0, 0, 0, 0, // e_shoff = 0
    0x00, 0x00, 0x00, 0x05, // e_flags = EF_ARM_EABI_VER5
    52, 0, // e_ehsize = 52
    32, 0, // e_phentsize = 32
    1, 0, // e_phnum = 1
    0, 0, 0, 0, 0, 0, // e_shentsize, e_shnum, e_shstrndx
    // Program header (32 bytes): PT_LOAD
    1, 0, 0, 0, // p_type = PT_LOAD
    0, 0, 0, 0, // p_offset = 0
    0x00, 0x00, 0x01, 0x00, // p_vaddr = 0x00010000
    0x00, 0x00, 0x01, 0x00, // p_paddr = 0x00010000
    96, 0, 0, 0, // p_filesz = 96
    96, 0, 0, 0, // p_memsz = 96
    5, 0, 0, 0, // p_flags = PF_R | PF_X
    0x00, 0x10, 0x00, 0x00, // p_align = 0x1000
    // ARM instructions at offset 0x54 (12 bytes): mov r0, #1; mov r7, #1; svc #0
    0x01, 0x00, 0xa0, 0xe3, // mov r0, #1
    0x01, 0x70, 0xa0, 0xe3, // mov r7, #1
    0x00, 0x00, 0x00, 0xef, // svc #0
];

#[test]
#[ignore = "boots an emulated unit; requires NACTWIN_TEST_MACHINE, NAC_LAUNCHER_SETUP, NAC_TEST_LAUNCHER"]
fn update_good_and_broken_restores_previous_launcher() {
    let setup_bin = required_binary("NAC_LAUNCHER_SETUP");
    let v1 = required_binary("NAC_TEST_LAUNCHER");
    let mut v2 = v1.clone();
    v2.extend_from_slice(b"v2-pad");

    let unit = start_unit();
    ensure_root_ro(&unit);

    // 1. First install (v1).
    unit.put_bytes(&setup_bin, "/tmp/nac-launcher-setup-live", 0o700, Duration::from_secs(30))
        .expect("upload setup");
    unit.put_bytes(&v1, "/tmp/launcher-v1", 0o755, Duration::from_secs(30)).expect("upload v1");
    let out1 = unit
        .exec(
            &format!("/tmp/nac-launcher-setup-live install {} </tmp/launcher-v1", v1.len()),
            Duration::from_secs(120),
        )
        .expect("install v1");
    assert_eq!(out1.exit_code, 0, "install v1 failed:\n{}", out1.stdout);
    assert_eq!(root_mount_mode(&unit), "ro");

    // 2. Good update (v2): succeeds without remounting / and updates the binary on eMMC.
    unit.put_bytes(&setup_bin, "/tmp/nac-launcher-setup-live", 0o700, Duration::from_secs(30))
        .expect("re-upload setup");
    unit.put_bytes(&v2, "/tmp/launcher-v2", 0o755, Duration::from_secs(30)).expect("upload v2");
    let out2 = unit
        .exec(
            &format!("/tmp/nac-launcher-setup-live install {} </tmp/launcher-v2", v2.len()),
            Duration::from_secs(120),
        )
        .expect("update to v2");
    assert_eq!(out2.exit_code, 0, "update to v2 failed:\n{}", out2.stdout);
    assert_eq!(root_mount_mode(&unit), "ro");
    let v2_md5 = unit
        .exec(
            "md5sum /mnt/mmc_ovip_rw/launcher/nac-launcher | awk '{print $1}'",
            Duration::from_secs(10),
        )
        .expect("md5 v2")
        .stdout
        .trim()
        .to_owned();

    // 3. Broken update (exits 1): fails and restores v2 automatically.
    unit.put_bytes(&setup_bin, "/tmp/nac-launcher-setup-live", 0o700, Duration::from_secs(30))
        .expect("re-upload setup for broken update");
    unit.put_bytes(ARM_EXIT_1_ELF, "/tmp/launcher-bad", 0o755, Duration::from_secs(30))
        .expect("upload broken binary");
    let out3 = unit
        .exec(
            &format!(
                "/tmp/nac-launcher-setup-live install {} </tmp/launcher-bad",
                ARM_EXIT_1_ELF.len()
            ),
            Duration::from_secs(120),
        )
        .expect("broken update");
    assert_ne!(out3.exit_code, 0, "broken update must fail:\n{}", out3.stdout);
    assert!(
        out3.stdout.contains("The previous launcher is running again."),
        "expected rollback to previous launcher:\n{}",
        out3.stdout
    );
    assert_eq!(root_mount_mode(&unit), "ro");
    let restored_md5 = unit
        .exec(
            "md5sum /mnt/mmc_ovip_rw/launcher/nac-launcher | awk '{print $1}'",
            Duration::from_secs(10),
        )
        .expect("md5 restored")
        .stdout
        .trim()
        .to_owned();
    assert_eq!(restored_md5, v2_md5, "previous launcher binary v2 must be restored");

    wait_for_status(
        &unit,
        &setup_bin,
        "STATUS state=installed running=yes wm=swapped writable=no",
        "previous launcher must stay running after failed update",
    );
}

fn assert_no_leftovers(unit: &TestUnit) {
    let leftovers = unit
        .exec(
            "test ! -e /etc/.windowmanager.conf.tmp && \
             test ! -e /etc/systemd/system/ovip-pi-wb-0-0.service.d/.99-launcher.conf.tmp",
            Duration::from_secs(10),
        )
        .expect("check leftover temp files");
    assert_eq!(leftovers.exit_code, 0, "leftover temp files remained after recovery");
}
