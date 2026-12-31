//! Live integration tests on an emulated NAC head unit via `nac-testbed`.
//!
//! Requires a prepared read-only base machine whose `/` is read-only (`NACTWIN_TEST_MACHINE`),
//! a built ARMv7 `nac-launcher-setup` (`NAC_LAUNCHER_SETUP`), and a working ARMv7 `nac-launcher`
//! binary (`NAC_TEST_LAUNCHER`):
//!
//! ```text
//! NACTWIN_TEST_MACHINE=... NAC_LAUNCHER_SETUP=... NAC_TEST_LAUNCHER=... \
//!   cargo test --release --locked -p nac-launcher-install --test live -- --ignored --nocapture --test-threads=1
//! ```

use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use nac_launcher_setup::bundle::encode_bundle;
use nac_testbed::{Options, Picture, Screen, TestUnit};

fn test_bundle(launcher: &[u8]) -> Vec<u8> {
    encode_bundle(&[
        ("launcher/nac-launcher", 0o755, launcher),
        ("launcher/glibc/ld-linux.so.3", 0o755, b"ld-test-v1"),
        (
            "apps/start-stop-stopper/app.toml",
            0o644,
            b"id = \"start-stop-stopper\"\nversion = \"0.1.0\"\nname = \"Stop\"\nprogram = \"sss\"\nkind = \"task\"\n",
        ),
        ("apps/start-stop-stopper/sss", 0o755, b"sss-v1"),
    ])
}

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
        .exec("awk '$2 == \"/\" { print $4 }' /proc/mounts | tail -n 1", Duration::from_secs(30))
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

fn wait_for_status(unit: &TestUnit, setup_bin: &[u8], expected: &str, msg: &str) -> String {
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
    out
}

#[test]
#[ignore = "boots an emulated unit; requires NACTWIN_TEST_MACHINE, NAC_LAUNCHER_SETUP, NAC_TEST_LAUNCHER"]
fn read_only_root_install_reboot_status_uninstall_reboot() {
    let setup_bin = required_binary("NAC_LAUNCHER_SETUP");
    let launcher_bin = required_binary("NAC_TEST_LAUNCHER");
    let bundle = test_bundle(&launcher_bin);

    let mut unit = start_unit();
    let orig_wm_md5 = wm_md5(&unit);

    // Seed a third-party user app without `.bundled` plus its settings to verify `uninstall`
    // preserves both while removing bundled apps and their settings.
    let seed_user = unit
        .exec(
            "mkdir -p /mnt/mmc_ovip_rw/apps/user-custom-0.1.0.app /mnt/mmc_ovip_rw/settings && \
             printf 'id = \"user-custom\"\\nversion = \"0.1.0\"\\nname = \"User\"\\nprogram = \"u\"\\nkind = \"task\"\\n' \
               >/mnt/mmc_ovip_rw/apps/user-custom-0.1.0.app/app.toml && \
             printf 'k = 1\\n' >/mnt/mmc_ovip_rw/settings/user-custom.toml && sync",
            Duration::from_secs(15),
        )
        .expect("seed user app");
    assert_eq!(seed_user.exit_code, 0);

    unit.put_bytes(&setup_bin, "/tmp/nac-launcher-setup-live", 0o700, Duration::from_secs(30))
        .expect("upload nac-launcher-setup");
    unit.put_bytes(&bundle, "/tmp/test-bundle.nacb", 0o644, Duration::from_secs(30))
        .expect("upload test bundle");

    // 1. Verify / is read-only, install, verify / is read-only again, ld-linux.so.3 is +x, and
    //    bundled app is installed with `.bundled`.
    ensure_root_ro(&unit);
    let out = unit
        .exec(
            &format!(
                "/tmp/nac-launcher-setup-live install {} </tmp/test-bundle.nacb",
                bundle.len()
            ),
            Duration::from_secs(120),
        )
        .expect("run install");
    assert_eq!(out.exit_code, 0, "install failed:\n{}", out.stdout);
    assert!(out.stdout.contains("DONE ok wm=1"), "stdout:\n{}", out.stdout);
    assert_eq!(root_mount_mode(&unit), "ro", "/ must be read-only again after install");
    let check_bundle = unit
        .exec(
            "test -x /mnt/mmc_ovip_rw/launcher/glibc/ld-linux.so.3 && \
             test -f /mnt/mmc_ovip_rw/apps/start-stop-stopper-0.1.0.app/.bundled && \
             test -x /mnt/mmc_ovip_rw/apps/start-stop-stopper-0.1.0.app/sss",
            Duration::from_secs(10),
        )
        .expect("check deployed bundle");
    assert_eq!(check_bundle.exit_code, 0, "deployed bundle modes/files check failed");
    let swapped_wm_md5 = wm_md5(&unit);
    assert_ne!(swapped_wm_md5, orig_wm_md5, "windowmanager.conf should have swapped priorities");

    // 2. Reboot and check status: launcher must start at boot, report its version, and keep
    //    windowmanager.conf swapped.
    unit.reboot().expect("reboot after install");
    let st_out = wait_for_status(
        &unit,
        &setup_bin,
        "STATUS state=installed running=yes wm=swapped writable=no",
        "launcher should reach running=yes after reboot",
    );
    assert!(st_out.contains("ver="), "status should report launcher version:\n{st_out}");

    // 3. Verify / is read-only, uninstall, and verify bundled app is gone while user app stays.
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
    let check_apps = unit
        .exec(
            "test ! -e /mnt/mmc_ovip_rw/apps/start-stop-stopper-0.1.0.app && \
             test ! -e /mnt/mmc_ovip_rw/settings/start-stop-stopper.toml && \
             test ! -e /mnt/mmc_ovip_rw/settings/launcher.toml && \
             test -f /mnt/mmc_ovip_rw/apps/user-custom-0.1.0.app/app.toml && \
             test -f /mnt/mmc_ovip_rw/settings/user-custom.toml",
            Duration::from_secs(10),
        )
        .expect("check apps after uninstall");
    assert_eq!(check_apps.exit_code, 0, "bundled app should be gone and user app kept");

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
    let bundle = test_bundle(&launcher_bin);

    let mut unit = start_unit();
    let orig_wm_md5 = wm_md5(&unit);
    ensure_root_ro(&unit);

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

    unit.reboot().expect("reboot with interrupted state");
    ensure_root_ro(&unit);
    unit.put_bytes(&setup_bin, "/tmp/nac-launcher-setup-live", 0o700, Duration::from_secs(30))
        .expect("upload setup");
    unit.put_bytes(&bundle, "/tmp/test-bundle.nacb", 0o644, Duration::from_secs(30))
        .expect("upload bundle");
    let iout = unit
        .exec(
            &format!(
                "/tmp/nac-launcher-setup-live install {} </tmp/test-bundle.nacb",
                bundle.len()
            ),
            Duration::from_secs(180),
        )
        .expect("install from interrupted state");
    assert_eq!(iout.exit_code, 0, "install recovery failed:\n{}", iout.stdout);
    assert_eq!(root_mount_mode(&unit), "ro");
    assert_no_leftovers(&unit);
    let check_installed = unit
        .exec(
            "test -x /mnt/mmc_ovip_rw/launcher/glibc/ld-linux.so.3 && \
             test -f /mnt/mmc_ovip_rw/apps/start-stop-stopper-0.1.0.app/.bundled",
            Duration::from_secs(10),
        )
        .expect("check bundle after recovery install");
    assert_eq!(check_installed.exit_code, 0, "bundle files missing after recovery install");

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
    let check_cleaned = unit
        .exec(
            "test ! -e /mnt/mmc_ovip_rw/launcher && \
             test ! -e /mnt/mmc_ovip_rw/apps/start-stop-stopper-0.1.0.app",
            Duration::from_secs(10),
        )
        .expect("check bundle removed after recovery uninstall");
    assert_eq!(check_cleaned.exit_code, 0, "bundle files remained after recovery uninstall");
}

#[test]
#[ignore = "boots an emulated unit; requires NACTWIN_TEST_MACHINE, NAC_LAUNCHER_SETUP, NAC_TEST_LAUNCHER"]
fn power_cut_during_writable_phase_recovers_cleanly() {
    let setup_bin = required_binary("NAC_LAUNCHER_SETUP");
    let launcher_bin = required_binary("NAC_TEST_LAUNCHER");
    let bundle = test_bundle(&launcher_bin);

    let mut unit = start_unit();
    let orig_wm_md5 = wm_md5(&unit);

    unit.put_bytes(&setup_bin, "/tmp/nac-launcher-setup-live", 0o700, Duration::from_secs(30))
        .expect("upload nac-launcher-setup");
    unit.put_bytes(&bundle, "/tmp/test-bundle.nacb", 0o644, Duration::from_secs(30))
        .expect("upload test bundle");
    ensure_root_ro(&unit);

    // The writable phase is short, so the loop that waits for it starts no other program.
    let start = unit
        .exec(
            &format!(
                r#"(
                (exec /tmp/nac-launcher-setup-live install {} </tmp/test-bundle.nacb >/tmp/inst.log 2>&1) &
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
                bundle.len()
            ),
            Duration::from_secs(120),
        )
        .expect("trigger writable phase");
    assert_eq!(start.exit_code, 0, "missed writable phase:\n{}", start.stdout);
    assert!(start.stdout.contains("FROZEN_RW"), "stdout:\n{}", start.stdout);
    unit.cut_power().expect("cut power during writable phase");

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
    let check_cleaned = unit
        .exec(
            "test ! -e /mnt/mmc_ovip_rw/launcher && \
             test ! -e /mnt/mmc_ovip_rw/apps/start-stop-stopper-0.1.0.app",
            Duration::from_secs(10),
        )
        .expect("check bundle removed after power-cut uninstall");
    assert_eq!(check_cleaned.exit_code, 0, "bundle files remained after power-cut uninstall");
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

/// Minimal 167-byte static 32-bit ARM EABI ELF that answers `nac-launcher 0.0.0-bad\n` (exit 0)
/// when invoked with an argument (`--version`, `argc > 1`) and exits 1 otherwise (`argc <= 1`).
/// Used to exercise post-swap runtime rollback past the pre-live `--version` check.
const ARM_VERSION_THEN_EXIT_1_ELF: &[u8] = &[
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
    167, 0, 0, 0, // p_filesz = 167
    167, 0, 0, 0, // p_memsz = 167
    5, 0, 0, 0, // p_flags = PF_R | PF_X
    0x00, 0x10, 0x00, 0x00, // p_align = 0x1000
    // ARM instructions at offset 0x54 (60 bytes):
    0x00, 0x00, 0x9d, 0xe5, // 0x54: ldr r0, [sp]         (argc)
    0x01, 0x00, 0x50, 0xe3, // 0x58: cmp r0, #1
    0x08, 0x00, 0x00, 0xda, // 0x5c: ble fail (0x84)
    0x01, 0x00, 0xa0, 0xe3, // 0x60: mov r0, #1         (stdout)
    0x24, 0x10, 0x8f, 0xe2, // 0x64: add r1, pc, #36    (msg at 0x90)
    0x17, 0x20, 0xa0, 0xe3, // 0x68: mov r2, #23        (len)
    0x04, 0x70, 0xa0, 0xe3, // 0x6c: mov r7, #4         (SYS_write)
    0x00, 0x00, 0x00, 0xef, // 0x70: svc #0
    0x00, 0x00, 0xa0, 0xe3, // 0x74: mov r0, #0
    0x01, 0x70, 0xa0, 0xe3, // 0x78: mov r7, #1         (SYS_exit)
    0x00, 0x00, 0x00, 0xef, // 0x7c: svc #0
    0x00, 0x00, 0xa0, 0xe1, // 0x80: nop
    0x01, 0x00, 0xa0, 0xe3, // 0x84: fail: mov r0, #1
    0x01, 0x70, 0xa0, 0xe3, // 0x88: mov r7, #1         (SYS_exit)
    0x00, 0x00, 0x00, 0xef, // 0x8c: svc #0
    // Message at offset 0x90 (23 bytes): "nac-launcher 0.0.0-bad\n"
    b'n', b'a', b'c', b'-', b'l', b'a', b'u', b'n', b'c', b'h', b'e', b'r', b' ', b'0', b'.', b'0',
    b'.', b'0', b'-', b'b', b'a', b'd', b'\n',
];

#[test]
#[ignore = "boots an emulated unit; requires NACTWIN_TEST_MACHINE, NAC_LAUNCHER_SETUP, NAC_TEST_LAUNCHER"]
fn update_good_and_broken_restores_previous_launcher() {
    let setup_bin = required_binary("NAC_LAUNCHER_SETUP");
    let v1 = required_binary("NAC_TEST_LAUNCHER");
    let mut v2 = v1.clone();
    v2.extend_from_slice(b"v2-pad");

    let b1 = test_bundle(&v1);
    let b2 = test_bundle(&v2);
    let b_bad_version = test_bundle(ARM_EXIT_1_ELF);
    let b_bad_runtime = test_bundle(ARM_VERSION_THEN_EXIT_1_ELF);

    let unit = start_unit();
    ensure_root_ro(&unit);

    // 1. First install (v1).
    unit.put_bytes(&setup_bin, "/tmp/nac-launcher-setup-live", 0o700, Duration::from_secs(30))
        .expect("upload setup");
    unit.put_bytes(&b1, "/tmp/bundle-v1.nacb", 0o644, Duration::from_secs(30)).expect("upload b1");
    let out1 = unit
        .exec(
            &format!("/tmp/nac-launcher-setup-live install {} </tmp/bundle-v1.nacb", b1.len()),
            Duration::from_secs(120),
        )
        .expect("install v1");
    assert_eq!(out1.exit_code, 0, "install v1 failed:\n{}", out1.stdout);
    assert_eq!(root_mount_mode(&unit), "ro");

    // 2. Good update (v2): succeeds without remounting / and updates the binary on eMMC.
    unit.put_bytes(&setup_bin, "/tmp/nac-launcher-setup-live", 0o700, Duration::from_secs(30))
        .expect("re-upload setup");
    unit.put_bytes(&b2, "/tmp/bundle-v2.nacb", 0o644, Duration::from_secs(30)).expect("upload b2");
    let out2 = unit
        .exec(
            &format!("/tmp/nac-launcher-setup-live install {} </tmp/bundle-v2.nacb", b2.len()),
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

    // 3a. Broken update (exits 1 on --version): rejected by pre-live `--version` check before
    //     touching v2.
    unit.put_bytes(&setup_bin, "/tmp/nac-launcher-setup-live", 0o700, Duration::from_secs(30))
        .expect("re-upload setup for pre-live rejection");
    unit.put_bytes(&b_bad_version, "/tmp/bundle-bad-ver.nacb", 0o644, Duration::from_secs(30))
        .expect("upload broken-version bundle");
    let out3a = unit
        .exec(
            &format!(
                "/tmp/nac-launcher-setup-live install {} </tmp/bundle-bad-ver.nacb",
                b_bad_version.len()
            ),
            Duration::from_secs(120),
        )
        .expect("broken-version update");
    assert_ne!(out3a.exit_code, 0, "broken-version update must fail:\n{}", out3a.stdout);
    assert!(
        out3a.stdout.contains("--version"),
        "expected pre-live --version rejection:\n{}",
        out3a.stdout
    );
    assert_eq!(root_mount_mode(&unit), "ro");

    // 3b. Broken update that passes `--version` but exits 1 under systemd: swapped in, fails to
    //     start, and genuinely rolls back to v2.
    unit.put_bytes(&setup_bin, "/tmp/nac-launcher-setup-live", 0o700, Duration::from_secs(30))
        .expect("re-upload setup for post-swap rollback");
    unit.put_bytes(&b_bad_runtime, "/tmp/bundle-bad-run.nacb", 0o644, Duration::from_secs(30))
        .expect("upload broken-runtime bundle");
    let out3b = unit
        .exec(
            &format!(
                "/tmp/nac-launcher-setup-live install {} </tmp/bundle-bad-run.nacb",
                b_bad_runtime.len()
            ),
            Duration::from_secs(120),
        )
        .expect("broken-runtime update");
    assert_ne!(out3b.exit_code, 0, "broken-runtime update must fail:\n{}", out3b.stdout);
    assert!(
        out3b.stdout.contains("The previous launcher is running again."),
        "expected post-swap rollback to previous launcher:\n{}",
        out3b.stdout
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

#[test]
#[ignore = "boots an emulated unit; requires NACTWIN_TEST_MACHINE, NAC_LAUNCHER_SETUP, NAC_TEST_LAUNCHER"]
fn install_launcher_good_exits_after_version_and_dies_after_10s() {
    let setup_bin = required_binary("NAC_LAUNCHER_SETUP");
    let v1 = required_binary("NAC_TEST_LAUNCHER");
    let mut v2 = v1.clone();
    v2.extend_from_slice(b"v2-pad");
    let mut v3 = v1.clone();
    v3.extend_from_slice(b"v3-pad");

    let b1 = test_bundle(&v1);
    let pkg_v2 = encode_bundle(&[
        ("nac-launcher-setup", 0o755, &setup_bin),
        ("launcher/nac-launcher", 0o755, &v2),
        ("launcher/glibc/ld-linux.so.3", 0o755, b"ld-test-v2"),
    ]);
    let pkg_bad_after_ver =
        encode_bundle(&[("launcher/nac-launcher", 0o755, ARM_VERSION_THEN_EXIT_1_ELF)]);
    let pkg_v3 = encode_bundle(&[("launcher/nac-launcher", 0o755, &v3)]);

    let unit = start_unit();
    ensure_root_ro(&unit);

    // 1. Seed unit with v1 via full `install`.
    unit.put_bytes(&setup_bin, "/tmp/nac-launcher-setup-live", 0o700, Duration::from_secs(30))
        .expect("upload setup");
    unit.put_bytes(&b1, "/tmp/bundle-v1.nacb", 0o644, Duration::from_secs(30)).expect("upload b1");
    let out1 = unit
        .exec(
            &format!("/tmp/nac-launcher-setup-live install {} </tmp/bundle-v1.nacb", b1.len()),
            Duration::from_secs(120),
        )
        .expect("install v1");
    assert_eq!(out1.exit_code, 0, "install v1 failed:\n{}", out1.stdout);
    assert_eq!(root_mount_mode(&unit), "ro");

    // 2. Good `install-launcher` (v2): waits 45 s stability, keeps `/` ro, skips nac-launcher-setup
    //    on disk, updates binary + glibc.
    unit.put_bytes(&setup_bin, "/tmp/nac-launcher-setup-live", 0o700, Duration::from_secs(30))
        .expect("re-upload setup");
    unit.put_bytes(&pkg_v2, "/tmp/pkg-v2.nacb", 0o644, Duration::from_secs(30))
        .expect("upload pkg_v2");
    let out2 = unit
        .exec(
            &format!(
                "/tmp/nac-launcher-setup-live install-launcher {} </tmp/pkg-v2.nacb",
                pkg_v2.len()
            ),
            Duration::from_secs(150),
        )
        .expect("install-launcher v2");
    assert_eq!(out2.exit_code, 0, "install-launcher v2 failed:\n{}", out2.stdout);
    assert!(out2.stdout.contains("DONE ok wm=0"), "stdout:\n{}", out2.stdout);
    assert_eq!(root_mount_mode(&unit), "ro");
    let check_v2 = unit
        .exec(
            "test ! -e /mnt/mmc_ovip_rw/launcher/nac-launcher-setup && \
             test ! -e /mnt/mmc_ovip_rw/launcher/.nac-launcher.prev && \
             test ! -e /mnt/mmc_ovip_rw/launcher/.glibc.old && \
             md5sum /mnt/mmc_ovip_rw/launcher/nac-launcher | awk '{print $1}'",
            Duration::from_secs(10),
        )
        .expect("check v2");
    assert_eq!(check_v2.exit_code, 0, "v2 post-check failed: {}", check_v2.stdout);
    let v2_md5 = check_v2.stdout.trim().to_owned();

    // 3. `install-launcher` with binary that passes `--version` and exits 1 immediately: rolls back
    //    to v2.
    unit.put_bytes(&setup_bin, "/tmp/nac-launcher-setup-live", 0o700, Duration::from_secs(30))
        .expect("re-upload setup");
    unit.put_bytes(&pkg_bad_after_ver, "/tmp/pkg-bad.nacb", 0o644, Duration::from_secs(30))
        .expect("upload pkg_bad");
    let out3 = unit
        .exec(
            &format!(
                "/tmp/nac-launcher-setup-live install-launcher {} </tmp/pkg-bad.nacb",
                pkg_bad_after_ver.len()
            ),
            Duration::from_secs(120),
        )
        .expect("install-launcher bad");
    assert_ne!(out3.exit_code, 0, "bad install-launcher must fail:\n{}", out3.stdout);
    assert!(
        out3.stdout.contains("The previous launcher is running again."),
        "expected rollback to v2:\n{}",
        out3.stdout
    );
    assert_eq!(root_mount_mode(&unit), "ro");

    // 4. `install-launcher` with v3 killed 10 s after startup (inside the 45 s stability window):
    //    must detect the death and roll back to v2.
    unit.put_bytes(&setup_bin, "/tmp/nac-launcher-setup-live", 0o700, Duration::from_secs(30))
        .expect("re-upload setup");
    unit.put_bytes(&pkg_v3, "/tmp/pkg-v3.nacb", 0o644, Duration::from_secs(30))
        .expect("upload pkg_v3");
    let out4 = unit
        .exec(
            &format!(
                r#"(
                old_pid=$(systemctl show -p MainPID --value ovip-pi-wb-0-0.service 2>/dev/null || \
                          systemctl show -p MainPID ovip-pi-wb-0-0.service | sed 's/^MainPID=//')
                (
                    for i in $(seq 1 40); do
                        cur=$(systemctl show -p MainPID ovip-pi-wb-0-0.service | sed 's/^MainPID=//')
                        if [ -n "$cur" ] && [ "$cur" != "0" ] && [ "$cur" != "$old_pid" ]; then
                            sleep 10
                            kill -9 "$cur" 2>/dev/null || true
                            exit 0
                        fi
                        sleep 1
                    done
                ) &
                /tmp/nac-launcher-setup-live install-launcher {} </tmp/pkg-v3.nacb
                )"#,
                pkg_v3.len()
            ),
            Duration::from_secs(150),
        )
        .expect("install-launcher killed at 10s");
    assert_ne!(out4.exit_code, 0, "10s-killed install-launcher must fail:\n{}", out4.stdout);
    assert!(
        out4.stdout.contains("The previous launcher is running again."),
        "expected rollback to v2 after 10s crash:\n{}",
        out4.stdout
    );
    assert_eq!(root_mount_mode(&unit), "ro");
    let final_md5 = unit
        .exec(
            "md5sum /mnt/mmc_ovip_rw/launcher/nac-launcher | awk '{print $1}'",
            Duration::from_secs(10),
        )
        .expect("md5 final")
        .stdout
        .trim()
        .to_owned();
    assert_eq!(final_md5, v2_md5, "v2 must be restored after 10s crash");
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

fn is_launcher_bg(pic: &Picture) -> bool {
    let Some([r, g, b, _]) = pic.pixel(400, 320) else {
        return false;
    };
    r <= 40 && g <= 55 && (25..=70).contains(&b)
}

#[test]
#[ignore = "boots an emulated unit; requires NACTWIN_TEST_MACHINE, NAC_LAUNCHER_SETUP, NAC_TEST_LAUNCHER"]
fn install_during_early_boot_shows_launcher_page_without_reboot() {
    let setup_bin = required_binary("NAC_LAUNCHER_SETUP");
    let launcher_bin = required_binary("NAC_TEST_LAUNCHER");
    let bundle = test_bundle(&launcher_bin);

    let mut unit = start_unit();
    // Pre-stage setup and bundle on eMMC, enable Connect Apps, and add a small delay only on the
    // stock browser's boot startup (no-op once 99-launcher.conf exists) so SSH is deterministically
    // ready while stock WebBrowser has not yet claimed conn.brw.Browser1000000.
    let prep = unit
        .exec(
            "mkdir -p /mnt/mmc_ovip_rw/.live-boot-test && \
             mount -o remount,rw / && \
             touch /usr/share/brw/local/ActivateWebPortal.txt && \
             mkdir -p /etc/systemd/system/ovip-pi-wb-0-0.service.d && \
             printf '[Service]\\nExecStartPre=/bin/sleep 10\\n' \
               >/etc/systemd/system/ovip-pi-wb-0-0.service.d/00-test-delay.conf && \
             sync && mount -o remount,ro /",
            Duration::from_secs(30),
        )
        .expect("prepare unit for early-boot test");
    assert_eq!(prep.exit_code, 0, "prepare failed:\n{}", prep.stdout);
    unit.put_bytes(
        &setup_bin,
        "/mnt/mmc_ovip_rw/.live-boot-test/setup",
        0o700,
        Duration::from_secs(60),
    )
    .expect("upload setup");
    unit.put_bytes(
        &bundle,
        "/mnt/mmc_ovip_rw/.live-boot-test/bundle.nacb",
        0o644,
        Duration::from_secs(60),
    )
    .expect("upload bundle");
    let _ = unit.exec("sync", Duration::from_secs(15));
    unit.reboot().expect("reboot stock unit");

    // Confirm we are in the early-boot window where stock WebBrowser has NOT yet claimed
    // conn.brw.Browser1000000 (without the boot wait, installing here leaves a black page).
    let before_owner = unit
        .exec(
            "dbus-send --system --print-reply --dest=org.freedesktop.DBus \
             /org/freedesktop/DBus org.freedesktop.DBus.GetNameOwner \
             string:conn.brw.Browser1000000 2>&1 || true",
            Duration::from_secs(15),
        )
        .expect("query initial bus owner");
    assert!(
        before_owner.stdout.contains("NameHasNoOwner"),
        "expected early-boot window with unowned conn.brw.Browser1000000, got:\n{}",
        before_owner.stdout
    );

    let inst = unit
        .exec(
            &format!(
                "/mnt/mmc_ovip_rw/.live-boot-test/setup install {} \
                 </mnt/mmc_ovip_rw/.live-boot-test/bundle.nacb",
                bundle.len()
            ),
            Duration::from_secs(180),
        )
        .expect("install during early boot");
    let _ = unit.exec(
        "rm -rf /mnt/mmc_ovip_rw/.live-boot-test && \
         mount -o remount,rw / && \
         rm -f /etc/systemd/system/ovip-pi-wb-0-0.service.d/00-test-delay.conf && \
         sync && mount -o remount,ro /",
        Duration::from_secs(30),
    );
    assert_eq!(inst.exit_code, 0, "install failed:\n{}", inst.stdout);
    assert!(
        inst.stdout.contains("Waiting for the unit to finish starting."),
        "expected setup to wait for unit browser:\n{}",
        inst.stdout
    );
    assert!(
        !inst.stdout.contains("may stay black"),
        "unexpected timeout warning:\n{}",
        inst.stdout
    );
    assert_eq!(root_mount_mode(&unit), "ro");

    // Without rebooting, open Connect Apps and verify the launcher page renders (not black).
    // Retry sltShowPortalBrowserScreen while the HMI finishes its boot transition, just like
    // `nac-launcher/tests/live.rs`.
    let mut shown = false;
    for _ in 0..6 {
        let _ = unit.exec(
            "dbus-send --system --print-reply --dest=com.ovip.hmi.PortalBrowserService \
             /OPortalBrowserHMIService \
             com.ovip.hmi.PortalBrowserHMIService.sltShowPortalBrowserScreen int32:0 || true",
            Duration::from_secs(20),
        );
        if unit.wait_for_picture(Screen::Touch, Duration::from_secs(10), is_launcher_bg).is_ok() {
            shown = true;
            break;
        }
    }
    assert!(
        shown,
        "Connect Apps stayed black after early-boot install without reboot\nsetup stdout:\n{}",
        inst.stdout
    );
}

#[test]
#[ignore = "boots an emulated unit; requires NACTWIN_TEST_MACHINE, NAC_LAUNCHER_SETUP, NAC_TEST_LAUNCHER"]
fn install_on_fully_booted_uncoded_unit_skips_wait_and_warning() {
    let setup_bin = required_binary("NAC_LAUNCHER_SETUP");
    let launcher_bin = required_binary("NAC_TEST_LAUNCHER");
    let bundle = test_bundle(&launcher_bin);

    let unit = start_unit();
    // Base test machine has Connect Apps off in coding (no ActivateWebPortal.txt). Wait until
    // the unit has finished booting (NodeState >= 5) and log what ovip-pi-wb-0-0.service shows.
    let ns = unit
        .wait_until(Duration::from_secs(120), Duration::from_secs(2), |u| {
            let out = u.exec(
                "dbus-send --system --print-reply --dest=org.genivi.NodeStateManager \
                 /org/genivi/NodeStateManager/Consumer \
                 org.genivi.NodeStateManager.Consumer.GetNodeState 2>/dev/null \
                 | awk '/int32/{print $2; exit}'",
                Duration::from_secs(10),
            )?;
            let val: i32 = out.stdout.trim().parse().unwrap_or(0);
            Ok((val >= 5).then_some(val))
        })
        .expect("wait for NodeState >= 5 on uncoded unit");
    let probe = unit
        .exec(
            "systemctl show --no-pager -p ActiveState -p SubState -p MainPID ovip-pi-wb-0-0.service; \
             dbus-send --system --print-reply --dest=org.freedesktop.DBus \
             /org/freedesktop/DBus org.freedesktop.DBus.GetNameOwner \
             string:conn.brw.Browser1000000 2>&1 || true",
            Duration::from_secs(30),
        )
        .expect("probe uncoded unit state");
    eprintln!("uncoded booted unit (NodeState={ns}):\n{}", probe.stdout);

    unit.put_bytes(&setup_bin, "/tmp/nac-launcher-setup-live", 0o700, Duration::from_secs(60))
        .expect("upload setup");
    unit.put_bytes(&bundle, "/tmp/bundle.nacb", 0o644, Duration::from_secs(60))
        .expect("upload bundle");
    let inst = unit
        .exec(
            &format!("/tmp/nac-launcher-setup-live install {} </tmp/bundle.nacb", bundle.len()),
            Duration::from_secs(90),
        )
        .expect("install on uncoded booted unit");
    assert_eq!(inst.exit_code, 0, "install failed:\n{}", inst.stdout);
    assert!(
        !inst.stdout.contains("Waiting for the unit to finish starting."),
        "must not wait on a fully booted uncoded unit:\n{}",
        inst.stdout
    );
    assert!(
        !inst.stdout.contains("may stay black"),
        "must not emit black-page warning on an uncoded unit:\n{}",
        inst.stdout
    );
    assert!(
        nac_launcher_install::CODING_HINT.contains("nac-coding set BZ3=on EHT=on"),
        "coding hint must still point to nac-coding"
    );
}
