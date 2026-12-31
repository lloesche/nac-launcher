//! Unit-side app package installation and offline revert (`UnitInstaller`), extracted from
//! `main.rs` so every swap, stop/reload/restart, and cleanup path is unit-testable on the PC.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use nac_apps::nacb::{BUNDLED_MARKER, extract_entry, is_arm32_elf, is_bundled_app, unpack_stream};
use nac_apps::{AppId, AppManifest, AppVersion};

use crate::units::{RUNTIME_DIR, unit_name, write_unit_file};
use crate::update::manifest::{AppPackage, LauncherPackage};
use crate::update::worker::PackageInstaller;

/// Default on-unit apps directory.
pub const APPS_DIR: &str = "/mnt/mmc_ovip_rw/apps";

/// Total wait budget for `nac-launcher-setup install-launcher <len>` — strictly above the sum of
/// setup's own limits (unpack, 3 s version check, start, 45 s watch, rollback). The worker never
/// kills setup; if this wait expires it reports "still working", drops `update.lock`, and exits
/// while setup finishes on its own.
pub const LAUNCHER_INSTALL_TIMEOUT: Duration = Duration::from_secs(240);

/// Maximum stdout bytes read from `nac-launcher-setup` (prevents unbounded RAM growth).
const MAX_SETUP_STDOUT_BYTES: u64 = 64 * 1024;

/// Bounded wait for a timed-out `systemctl` helper after `SIGKILL`, or for stdout EOF after setup
/// exits.
const REAP_WAIT_LIMIT: Duration = Duration::from_secs(2);

static SETUP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Result of running `nac-launcher-setup install-launcher <len>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetupResult {
    /// Setup exited within the worker's wait budget.
    Exited { exit_ok: bool, stdout: String },
    /// Setup is still running past the worker's wait budget; left untouched to finish on its own.
    StillWorking,
}

/// Parses the final `DONE ok|fail wm=0|1 <text>` line emitted by `nac-launcher-setup`.
pub fn parse_setup_done_line(stdout: &str) -> Option<(bool, String)> {
    stdout.lines().rev().find_map(|raw| {
        let rest = raw.trim().strip_prefix("DONE ")?;
        let (ok, after_status) = if let Some(r) = rest.strip_prefix("ok ") {
            (true, r)
        } else {
            (false, rest.strip_prefix("fail ")?)
        };
        let (wm, msg) = after_status.split_once(' ').unwrap_or((after_status, ""));
        if wm != "wm=0" && wm != "wm=1" {
            return None;
        }
        Some((ok, msg.trim().to_owned()))
    })
}

/// What the page says after a failed launcher update. It is always true: whichever launcher shows it
/// is the one that runs, and its version stands in the row. The reason is in the log.
const LAUNCHER_UPDATE_FAILED: &str = "Update failed; the version above runs.";

/// Executes `<setup_path> install-launcher <nacb_bytes.len()>`, streaming `nacb_bytes` on stdin,
/// logging stdout lines, and waiting up to `timeout` without ever killing the child or blocking on
/// an unbounded thread join.
pub fn run_install_launcher_with_timeout(
    setup_path: &Path,
    nacb_bytes: Vec<u8>,
    timeout: Duration,
) -> Result<SetupResult, String> {
    let len_arg = nacb_bytes.len().to_string();
    let mut child = Command::new(setup_path)
        .args(["install-launcher", &len_arg])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Could not start launcher updater [{e}]."))?;

    let stdin_pipe = child.stdin.take();
    let stdout_pipe = child.stdout.take();

    // Detached writer thread: if setup hangs or closes stdin early, the worker never blocks on it.
    std::thread::spawn(move || {
        if let Some(mut pipe) = stdin_pipe {
            let _ = pipe.write_all(&nacb_bytes);
        }
    });

    // Detached bounded stdout reader thread signalling EOF via channel.
    let stdout_buf = Arc::new(Mutex::new(String::new()));
    let stdout_buf_bg = Arc::clone(&stdout_buf);
    let (eof_tx, eof_rx) = mpsc::channel();
    std::thread::spawn(move || {
        if let Some(pipe) = stdout_pipe {
            let limited = pipe.take(MAX_SETUP_STDOUT_BYTES);
            for line in BufReader::new(limited).lines().map_while(Result::ok) {
                nac_app::runtime::log(format_args!("nac-launcher-setup: {line}"));
                if let Ok(mut buf) = stdout_buf_bg.lock() {
                    buf.push_str(&line);
                    buf.push('\n');
                }
            }
        }
        let _ = eof_tx.send(());
    });

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let _ = eof_rx.recv_timeout(REAP_WAIT_LIMIT);
                let stdout = stdout_buf.lock().map(|s| s.clone()).unwrap_or_default();
                return Ok(SetupResult::Exited { exit_ok: status.success(), stdout });
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    nac_app::runtime::log(format_args!(
                        "nac-launcher: launcher updater still running after {} s; leaving it to finish",
                        timeout.as_secs()
                    ));
                    return Ok(SetupResult::StillWorking);
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                nac_app::runtime::log(format_args!("nac-launcher: wait on setup failed: {e}"));
                return Ok(SetupResult::StillWorking);
            }
        }
    }
}

/// RAII guard removing a temporary executable in `/run/nac-launcher/setup-*` on drop if
/// `nac-launcher-setup` did not already unlink itself on startup.
struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Abstraction over `systemctl` and `nac-launcher-setup` so unit tests verify stop/reload/restart
/// and launcher self-update handling without spawning real system processes.
pub trait ServiceControl {
    /// Returns `Ok(true)` when `unit` is currently `active`, `activating`, or `reloading`,
    /// `Ok(false)` when stopped/inactive, or `Err` if the state could not be read.
    fn is_starting_or_running(&mut self, unit: &str) -> Result<bool, String>;
    /// Unconditionally stops `unit` (including one that is still starting), returning `Err` if
    /// systemd failed to stop it.
    fn stop(&mut self, unit: &str) -> Result<(), String>;
    fn start(&mut self, unit: &str);
    fn daemon_reload(&mut self);
    /// Executes `<setup_path> install-launcher <nacb_bytes.len()>` streaming `nacb_bytes` on stdin.
    fn run_install_launcher(
        &mut self,
        setup_path: &Path,
        nacb_bytes: Vec<u8>,
    ) -> Result<SetupResult, String>;
}

/// Production [`ServiceControl`] invoking `systemctl` with bounded wait timeouts.
#[derive(Clone, Copy, Debug, Default)]
pub struct Systemctl;

impl ServiceControl for Systemctl {
    fn is_starting_or_running(&mut self, unit: &str) -> Result<bool, String> {
        let out = run_cmd_stdout_bounded(
            "systemctl",
            &["show", "-p", "ActiveState", unit],
            Duration::from_secs(5),
        )
        .ok_or_else(|| "Could not read app state before updating.".to_owned())?;
        let state = out.trim().strip_prefix("ActiveState=").unwrap_or(out.trim());
        if state.is_empty() {
            return Err("Could not read app state before updating.".to_owned());
        }
        Ok(matches!(state, "active" | "activating" | "reloading"))
    }

    fn stop(&mut self, unit: &str) -> Result<(), String> {
        if run_cmd_bounded("systemctl", &["stop", unit], Duration::from_secs(10)) {
            Ok(())
        } else {
            Err("Could not stop the running app before updating.".to_owned())
        }
    }

    fn start(&mut self, unit: &str) {
        let _ = run_cmd_bounded("systemctl", &["start", unit], Duration::from_secs(10));
    }

    fn daemon_reload(&mut self) {
        let _ = run_cmd_bounded("systemctl", &["daemon-reload"], Duration::from_secs(15));
    }

    fn run_install_launcher(
        &mut self,
        setup_path: &Path,
        nacb_bytes: Vec<u8>,
    ) -> Result<SetupResult, String> {
        run_install_launcher_with_timeout(setup_path, nacb_bytes, LAUNCHER_INSTALL_TIMEOUT)
    }
}

/// Applies verified launcher and app `.nacb` packages and offline reverts on the unit filesystem.
pub struct UnitInstaller<S: ServiceControl = Systemctl> {
    pub apps_dir: PathBuf,
    pub systemd_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub launcher_bin: String,
    pub require_arm_elf: bool,
    pub services: S,
}

impl UnitInstaller<Systemctl> {
    /// Creates a production installer targeting the real unit paths.
    pub fn for_unit(launcher_bin: String) -> Self {
        Self {
            apps_dir: PathBuf::from(APPS_DIR),
            systemd_dir: PathBuf::from(crate::units::SYSTEMD_RUN_DIR),
            runtime_dir: PathBuf::from(RUNTIME_DIR),
            launcher_bin,
            require_arm_elf: cfg!(target_arch = "arm"),
            services: Systemctl,
        }
    }
}

impl<S: ServiceControl> UnitInstaller<S> {
    /// Records whether `id` was starting or running, and ALWAYS stops `nac-app-<id>.service`
    /// before touching its folders (catching an app that is still starting). Fails before any
    /// swap if state cannot be read or `stop` fails.
    fn stop_before_swap(&mut self, id: &AppId) -> Result<bool, String> {
        let unit = unit_name(id);
        let was_running = self.services.is_starting_or_running(&unit)?;
        self.services.stop(&unit)?;
        Ok(was_running)
    }

    fn sync_unit_and_restart(&mut self, manifest: &AppManifest, was_running: bool) {
        let unit = unit_name(&manifest.id);
        if matches!(write_unit_file(&self.systemd_dir, manifest, &self.launcher_bin), Ok(true)) {
            self.services.daemon_reload();
        }
        if was_running {
            self.services.start(&unit);
        }
    }
}

impl<S: ServiceControl> PackageInstaller for UnitInstaller<S> {
    fn install_launcher(
        &mut self,
        pkg: &LauncherPackage,
        nacb_bytes: Vec<u8>,
    ) -> Result<String, String> {
        let setup_bytes = extract_entry(&nacb_bytes, "nac-launcher-setup")?
            .ok_or_else(|| "Launcher update package is missing nac-launcher-setup.".to_owned())?;
        if self.require_arm_elf && !is_arm32_elf(&setup_bytes) {
            return Err("Launcher updater binary is not a valid ARM executable.".to_owned());
        }

        fs::create_dir_all(&self.runtime_dir)
            .map_err(|e| format!("Could not prepare runtime folder [{e}]."))?;
        let seq = SETUP_SEQ.fetch_add(1, Ordering::Relaxed);
        let setup_path = self.runtime_dir.join(format!("setup-{}-{seq}", std::process::id()));
        let _guard = TempFileGuard(setup_path.clone());
        {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&setup_path)
                .map_err(|e| format!("Could not stage launcher updater [{e}]."))?;
            f.write_all(&setup_bytes)
                .map_err(|e| format!("Could not write launcher updater [{e}]."))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                f.set_permissions(fs::Permissions::from_mode(0o700))
                    .map_err(|e| format!("Could not mark launcher updater executable [{e}]."))?;
            }
        }
        drop(setup_bytes);

        match self.services.run_install_launcher(&setup_path, nacb_bytes)? {
            SetupResult::StillWorking => Ok("Launcher update is still working.".to_owned()),
            SetupResult::Exited { exit_ok, stdout } => match parse_setup_done_line(&stdout) {
                Some((true, _)) if exit_ok => Ok(format!("Updated to {}.", pkg.version)),
                done => {
                    let detail = done.map_or_else(|| "no result line".to_owned(), |(_, msg)| msg);
                    nac_app::runtime::log(format_args!(
                        "nac-launcher: launcher update failed (exit ok={exit_ok}): {detail}"
                    ));
                    Err(LAUNCHER_UPDATE_FAILED.to_owned())
                }
            },
        }
    }

    fn install_app(&mut self, pkg: &AppPackage, nacb_bytes: &[u8]) -> Result<String, String> {
        let stage_dir = self.apps_dir.join(format!("{}-{}.stg", pkg.id, pkg.version));
        unpack_app_package(nacb_bytes, &stage_dir, &pkg.id, &pkg.version, self.require_arm_elf)?;
        let was_running = match self.stop_before_swap(&pkg.id) {
            Ok(r) => r,
            Err(err) => {
                let _ = fs::remove_dir_all(&stage_dir);
                return Err(err);
            }
        };
        let mut log_fn = |a: std::fmt::Arguments<'_>| {
            nac_app::runtime::log(format_args!("nac-launcher: {a}"));
        };
        let installed = match nac_apps::install_staged(&self.apps_dir, &stage_dir, &mut log_fn) {
            Ok(m) => m,
            Err(err) => {
                let _ = fs::remove_dir_all(&stage_dir);
                if was_running {
                    self.services.start(&unit_name(&pkg.id));
                }
                return Err(err);
            }
        };
        self.sync_unit_and_restart(&installed, was_running);
        Ok(format!("Updated to {}", installed.version))
    }

    fn revert_app(&mut self, id: &AppId) -> Result<String, String> {
        let was_running = self.stop_before_swap(id)?;
        let reverted = match nac_apps::revert_app(&self.apps_dir, id) {
            Ok(m) => m,
            Err(err) => {
                if was_running {
                    self.services.start(&unit_name(id));
                }
                return Err(err);
            }
        };
        self.sync_unit_and_restart(&reverted, was_running);
        Ok(format!("Reverted to {}", reverted.version))
    }
}

fn run_cmd_bounded(program: &str, args: &[&str], timeout: Duration) -> bool {
    let Ok(mut child) = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    wait_child_bounded(&mut child, timeout)
}

fn run_cmd_stdout_bounded(program: &str, args: &[&str], timeout: Duration) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if !wait_child_bounded(&mut child, timeout) {
        return None;
    }
    let mut out = String::new();
    if let Some(stdout) = child.stdout.take() {
        use std::io::Read as _;
        let _ = stdout.take(1024).read_to_string(&mut out);
    }
    Some(out)
}

fn wait_child_bounded(child: &mut Child, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let reap_deadline = Instant::now() + REAP_WAIT_LIMIT;
                    while Instant::now() < reap_deadline {
                        if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    return false;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => return false,
        }
    }
}

/// Unpacks a verified per-app `NACB` package into `stage_dir` via [`nac_apps::nacb::unpack_stream`],
/// validating `.bundled`, `app.toml` id/version, and (when `require_arm_elf` is true) that the
/// app binary is a 32-bit ARM ELF executable. Cleans up `stage_dir` on any error.
pub fn unpack_app_package(
    nacb_bytes: &[u8],
    stage_dir: &Path,
    expected_id: &AppId,
    expected_version: &AppVersion,
    require_arm_elf: bool,
) -> Result<(), String> {
    let res =
        unpack_app_inner(nacb_bytes, stage_dir, expected_id, expected_version, require_arm_elf);
    if res.is_err() {
        let _ = fs::remove_dir_all(stage_dir);
    }
    res
}

fn unpack_app_inner(
    nacb_bytes: &[u8],
    stage_dir: &Path,
    expected_id: &AppId,
    expected_version: &AppVersion,
    require_arm_elf: bool,
) -> Result<(), String> {
    if stage_dir.exists() {
        fs::remove_dir_all(stage_dir)
            .map_err(|e| format!("Could not clean staging folder [{e}]."))?;
    }
    fs::create_dir_all(stage_dir).map_err(|e| format!("Could not create staging folder [{e}]."))?;

    let mut slice = nacb_bytes;
    let written = unpack_stream(&mut slice, nacb_bytes.len(), stage_dir, None, &[])?;
    if written.is_empty() {
        return Err("Package is empty.".to_owned());
    }
    if let Some(bad) = written.iter().find(|p| p.starts_with("apps/") || p.starts_with("launcher/"))
    {
        return Err(format!("Unexpected path in app package: {bad}"));
    }
    if !is_bundled_app(stage_dir, expected_id) {
        return Err(format!("App package is missing valid {BUNDLED_MARKER} marker."));
    }
    let manifest = nac_apps::load_manifest(stage_dir.to_path_buf())
        .map_err(|e| format!("Invalid app.toml in package: {e}"))?;
    if &manifest.id != expected_id {
        return Err(format!(
            "Package app id '{}' does not match expected '{expected_id}'.",
            manifest.id
        ));
    }
    if &manifest.version != expected_version {
        return Err(format!(
            "Package app version '{}' does not match signed version '{expected_version}'.",
            manifest.version
        ));
    }
    let prog_path = manifest.program_path();
    if !prog_path.is_file() {
        return Err("Package is missing its app binary.".to_owned());
    }
    if require_arm_elf {
        let mut hdr = [0u8; 52];
        let mut f =
            File::open(&prog_path).map_err(|e| format!("Could not open app binary [{e}]."))?;
        if f.read_exact(&mut hdr).is_err() || !is_arm32_elf(&hdr) {
            return Err("App binary is not a 32-bit ARM ELF executable.".to_owned());
        }
    }
    Ok(())
}

/// Filters `all_backups` (from a single `nac-apps` scan) down to bundled apps (those carrying a
/// valid `.bundled` marker) and returns `(backups, bundled_ids)`.
pub fn scan_update_inventory(
    apps: &[AppManifest],
    all_backups: &BTreeMap<AppId, AppVersion>,
) -> (BTreeMap<AppId, AppVersion>, BTreeSet<AppId>) {
    let mut backups = BTreeMap::new();
    let mut bundled = BTreeSet::new();
    for app in apps {
        if is_bundled_app(&app.dir, &app.id) {
            bundled.insert(app.id.clone());
            if let Some(&bak_ver) = all_backups.get(&app.id) {
                backups.insert(app.id.clone(), bak_ver);
            }
        }
    }
    (backups, bundled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    use nac_apps::nacb::encode_map;

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn encode_nacb(entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
        let map: BTreeMap<String, (u32, Vec<u8>)> =
            entries.iter().map(|&(p, m, d)| (p.to_owned(), (m, d.to_vec()))).collect();
        encode_map(&map).expect("valid nacb entries")
    }

    fn temp_root(label: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("nac-inst-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[derive(Default)]
    struct FakeServices {
        running: bool,
        fail_check: bool,
        fail_stop: bool,
        setup_reply: Option<SetupResult>,
        log: Vec<String>,
    }

    impl ServiceControl for FakeServices {
        fn is_starting_or_running(&mut self, unit: &str) -> Result<bool, String> {
            self.log.push(format!("check:{unit}"));
            if self.fail_check {
                return Err("Could not read app state before updating.".to_owned());
            }
            Ok(self.running)
        }
        fn stop(&mut self, unit: &str) -> Result<(), String> {
            self.log.push(format!("stop:{unit}"));
            if self.fail_stop {
                return Err("Could not stop the running app before updating.".to_owned());
            }
            self.running = false;
            Ok(())
        }
        fn start(&mut self, unit: &str) {
            self.log.push(format!("start:{unit}"));
            self.running = true;
        }
        fn daemon_reload(&mut self) {
            self.log.push("daemon-reload".to_owned());
        }
        fn run_install_launcher(
            &mut self,
            setup_path: &Path,
            nacb_bytes: Vec<u8>,
        ) -> Result<SetupResult, String> {
            assert!(setup_path.exists(), "setup binary must be staged before spawning");
            self.log.push(format!("install-launcher:{}", nacb_bytes.len()));
            Ok(self.setup_reply.clone().unwrap_or(SetupResult::Exited {
                exit_ok: true,
                stdout: "DETACHED\nPROGRESS ok\nDONE ok wm=0 Launcher updated.\n".to_owned(),
            }))
        }
    }

    #[test]
    fn install_and_revert_always_stop_and_restart_when_previously_running() {
        let root = temp_root("lifecycle");
        let apps_dir = root.join("apps");
        let systemd_dir = root.join("systemd");
        let v1_dir = apps_dir.join("van-diesel-0.1.0.app");
        fs::create_dir_all(&v1_dir).unwrap();
        fs::write(
            v1_dir.join("app.toml"),
            "id = \"van-diesel\"\nversion = \"0.1.0\"\nname = \"Van Diesel\"\nprogram = \"van-diesel\"\nkind = \"top\"\n",
        )
        .unwrap();
        fs::write(v1_dir.join("van-diesel"), b"v1").unwrap();
        fs::write(v1_dir.join(".bundled"), b"van-diesel\n").unwrap();

        let v2_nacb = encode_nacb(&[
            (
                "app.toml",
                0o644,
                b"id = \"van-diesel\"\nversion = \"0.2.0\"\nname = \"Van Diesel\"\nprogram = \"van-diesel\"\nkind = \"top\"\n",
            ),
            ("van-diesel", 0o755, b"v2"),
            (".bundled", 0o644, b"van-diesel\n"),
        ]);

        let mut inst = UnitInstaller {
            apps_dir: apps_dir.clone(),
            systemd_dir,
            runtime_dir: root.join("run"),
            launcher_bin: "/mnt/mmc_ovip_rw/launcher/nac-launcher".to_owned(),
            require_arm_elf: false,
            services: FakeServices { running: true, ..FakeServices::default() },
        };
        let id = AppId::parse("van-diesel").unwrap();
        let pkg = AppPackage {
            id: id.clone(),
            name: "Van Diesel".to_owned(),
            version: AppVersion::parse("0.2.0").unwrap(),
            file: "van-diesel-0.2.0.nacb".to_owned(),
            size: v2_nacb.len() as u64,
            sha256: "0".repeat(64),
            min_launcher_version: AppVersion::parse("0.1.0").unwrap(),
        };

        // Failed state check or failed stop aborts before touching the live folder or leaking .stg.
        inst.services.fail_check = true;
        assert!(inst.install_app(&pkg, &v2_nacb).is_err());
        assert!(v1_dir.exists());
        assert!(!apps_dir.join("van-diesel-0.2.0.stg").exists());

        inst.services.fail_check = false;
        inst.services.fail_stop = true;
        assert!(inst.install_app(&pkg, &v2_nacb).is_err());
        assert!(v1_dir.exists());
        assert!(!apps_dir.join("van-diesel-0.2.0.stg").exists());

        inst.services.fail_stop = false;
        inst.services.log.clear();
        let msg = inst.install_app(&pkg, &v2_nacb).unwrap();
        assert_eq!(msg, "Updated to 0.2.0");
        assert_eq!(
            inst.services.log,
            vec![
                "check:nac-app-van-diesel.service",
                "stop:nac-app-van-diesel.service",
                "daemon-reload",
                "start:nac-app-van-diesel.service",
            ]
        );

        // Even when not running, stop is still called before revert, and start is skipped.
        inst.services.running = false;
        inst.services.log.clear();
        let rev_msg = inst.revert_app(&id).unwrap();
        assert_eq!(rev_msg, "Reverted to 0.1.0");
        assert_eq!(
            inst.services.log,
            vec![
                "check:nac-app-van-diesel.service",
                "stop:nac-app-van-diesel.service",
                "daemon-reload",
            ]
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unpack_app_package_rejects_version_mismatch_and_non_arm_elf_and_cleans_stage() {
        let root = temp_root("unpack-checks");
        let stg = root.join("van-diesel-0.2.0.stg");
        let id = AppId::parse("van-diesel").unwrap();
        let ver = AppVersion::parse("0.2.0").unwrap();
        let toml = b"id = \"van-diesel\"\nversion = \"0.2.0\"\nname = \"Van Diesel\"\nprogram = \"van-diesel\"\nkind = \"top\"\n";
        let mut elf = vec![0u8; 64];
        elf[..6].copy_from_slice(b"\x7fELF\x01\x01");
        elf[18..20].copy_from_slice(&[40, 0]);

        let good_pkg = encode_nacb(&[
            ("app.toml", 0o644, toml),
            ("van-diesel", 0o755, &elf),
            (".bundled", 0o644, b"van-diesel\n"),
        ]);
        unpack_app_package(&good_pkg, &stg, &id, &ver, true).unwrap();
        assert!(is_bundled_app(&stg, &id));

        let err =
            unpack_app_package(&good_pkg, &stg, &id, &AppVersion::parse("0.3.0").unwrap(), true)
                .unwrap_err();
        assert!(err.contains("signed version"), "{err}");
        assert!(!stg.exists(), "failed unpack must clean up stage_dir");

        let bad_elf_pkg = encode_nacb(&[
            ("app.toml", 0o644, toml),
            ("van-diesel", 0o755, b"not-an-elf"),
            (".bundled", 0o644, b"van-diesel\n"),
        ]);
        let err2 = unpack_app_package(&bad_elf_pkg, &stg, &id, &ver, true).unwrap_err();
        assert!(err2.contains("ARM ELF"), "{err2}");
        assert!(!stg.exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn install_launcher_parses_done_line_and_rejects_missing_setup_or_missing_done() {
        let root = temp_root("install-launcher");
        let run_dir = root.join("run");
        let mut elf = vec![0u8; 64];
        elf[..6].copy_from_slice(b"\x7fELF\x01\x01");
        elf[18..20].copy_from_slice(&[40, 0]);

        let pkg = LauncherPackage {
            version: AppVersion::parse("0.2.0").unwrap(),
            file: "nac-launcher-0.2.0.nacb".to_owned(),
            size: 128,
            sha256: "0".repeat(64),
        };
        let good_nacb = encode_nacb(&[
            ("nac-launcher-setup", 0o755, &elf),
            ("launcher/nac-launcher", 0o755, &elf),
        ]);
        let missing_setup_nacb = encode_nacb(&[("launcher/nac-launcher", 0o755, &elf)]);

        let mut inst = UnitInstaller {
            apps_dir: root.join("apps"),
            systemd_dir: root.join("systemd"),
            runtime_dir: run_dir.clone(),
            launcher_bin: "/mnt/mmc_ovip_rw/launcher/nac-launcher".to_owned(),
            require_arm_elf: true,
            services: FakeServices::default(),
        };

        // Missing nac-launcher-setup fails before spawning.
        let err = inst.install_launcher(&pkg, missing_setup_nacb).unwrap_err();
        assert!(err.contains("missing nac-launcher-setup"), "{err}");
        assert!(inst.services.log.is_empty());

        // Non-ARM32 nac-launcher-setup is rejected before staging/spawning.
        let bad_elf_nacb = encode_nacb(&[
            ("nac-launcher-setup", 0o755, b"not-an-arm-elf"),
            ("launcher/nac-launcher", 0o755, &elf),
        ]);
        let err_elf = inst.install_launcher(&pkg, bad_elf_nacb).unwrap_err();
        assert!(err_elf.contains("valid ARM executable"), "{err_elf}");
        assert!(inst.services.log.is_empty());

        // Loose wm=01 prefix is rejected by parse_setup_done_line.
        assert_eq!(parse_setup_done_line("DONE ok wm=01 bad\n"), None);

        // DONE ok + exit 0 -> short notice and staged setup file cleaned up on drop.
        let ok_msg = inst.install_launcher(&pkg, good_nacb.clone()).unwrap();
        assert_eq!(ok_msg, "Updated to 0.2.0.");
        assert!(ok_msg.len() <= 45);
        assert!(fs::read_dir(&run_dir).unwrap().next().is_none());

        // Whatever setup reports as failed, and also no result at all, is a failure in the same words.
        for stdout in [
            "DETACHED\nDONE fail wm=0 The previous launcher is running again.\n",
            "DETACHED\nDONE fail wm=0 No previous launcher could be restored.\n",
            "DETACHED\nPROGRESS almost\n",
        ] {
            inst.services.setup_reply =
                Some(SetupResult::Exited { exit_ok: true, stdout: stdout.to_owned() });
            let err = inst.install_launcher(&pkg, good_nacb.clone()).unwrap_err();
            assert_eq!(err, LAUNCHER_UPDATE_FAILED);
        }
        assert!(LAUNCHER_UPDATE_FAILED.len() <= 45);

        // StillWorking (setup exceeded worker wait budget) -> short notice, setup NOT killed.
        inst.services.setup_reply = Some(SetupResult::StillWorking);
        let still = inst.install_launcher(&pkg, good_nacb).unwrap();
        assert_eq!(still, "Launcher update is still working.");
        assert!(still.len() <= 45);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn run_install_launcher_with_timeout_handles_real_standin_and_hang_without_killing() {
        let root = temp_root("real-standin");

        // 1. Fast stand-in program echoing DONE ok.
        #[cfg(windows)]
        let fast_script = {
            let p = root.join("fast-setup.cmd");
            fs::write(&p, "@echo off\r\necho DETACHED\r\necho DONE ok wm=0 ok\r\n").unwrap();
            p
        };
        #[cfg(unix)]
        let fast_script = {
            use std::os::unix::fs::PermissionsExt;
            let p = root.join("fast-setup.sh");
            fs::write(&p, "#!/bin/sh\necho DETACHED\necho 'DONE ok wm=0 ok'\n").unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
            p
        };

        let res = run_install_launcher_with_timeout(
            &fast_script,
            b"fake-nacb".to_vec(),
            Duration::from_secs(5),
        )
        .unwrap();
        match res {
            SetupResult::Exited { exit_ok, stdout } => {
                assert!(exit_ok);
                assert_eq!(parse_setup_done_line(&stdout), Some((true, "ok".to_owned())));
            }
            SetupResult::StillWorking => panic!("fast stand-in should have exited"),
        }

        // 2. Hanging stand-in program that outlives timeout and writes a marker after timeout
        //    proving the worker returned StillWorking promptly AND did not kill the child.
        let marker = root.join("survived.txt");
        #[cfg(windows)]
        let slow_script = {
            let p = root.join("slow-setup.cmd");
            fs::write(
                &p,
                format!(
                    "@echo off\r\nping -n 3 127.0.0.1 >nul\r\necho alive>\"{}\"\r\n",
                    marker.display()
                ),
            )
            .unwrap();
            p
        };
        #[cfg(unix)]
        let slow_script = {
            use std::os::unix::fs::PermissionsExt;
            let p = root.join("slow-setup.sh");
            fs::write(&p, format!("#!/bin/sh\nsleep 1\necho alive > '{}'\n", marker.display()))
                .unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
            p
        };

        let start = Instant::now();
        let res2 = run_install_launcher_with_timeout(
            &slow_script,
            b"fake-nacb".to_vec(),
            Duration::from_millis(250),
        )
        .unwrap();
        assert_eq!(res2, SetupResult::StillWorking);
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "worker must return promptly without blocking on join"
        );

        // Wait briefly to prove the child was NOT killed and finished writing its marker.
        let wait_end = Instant::now() + Duration::from_secs(4);
        while !marker.exists() && Instant::now() < wait_end {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(marker.exists(), "worker must never kill setup on wait timeout");

        let _ = fs::remove_dir_all(&root);
    }
}
