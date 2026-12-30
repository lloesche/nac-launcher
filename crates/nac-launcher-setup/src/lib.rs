//! Unit-side installer logic, testable on the PC over [`UnitOps`] and a temporary filesystem.

#[cfg(target_os = "linux")]
pub mod linux;
pub mod sysfiles;

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::sysfiles::{Target, fsync_dir, is_still_writable, wm_label};

/// Only supported firmware version for `install`.
pub const SUPPORTED_FIRMWARE: &str = "21.08.90.52";

/// Systemd unit replaced by the launcher.
pub const SERVICE_NAME: &str = "ovip-pi-wb-0-0.service";

/// System D-Bus name owned by the browser or launcher.
pub const BUS_NAME: &str = "conn.brw.Browser1000000";

/// Wait limit for starting and verifying the launcher or original browser.
const START_WAIT_LIMIT: Duration = Duration::from_secs(35);

/// Instructions shown whenever the system partition could not be returned to read-only.
const RESTART_HINT: &str = "Switch the ignition off, lock the car and wait until the screens have been dark for some \
     minutes.";

/// Mount mode of the root filesystem.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MountMode {
    Ro,
    Rw,
}

/// Whether the active browser/launcher service is confirmed running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunningState {
    Yes,
    No,
    Unknown,
}

impl RunningState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Yes => "yes",
            Self::No => "no",
            Self::Unknown => "unknown",
        }
    }
}

/// Observed state of `ovip-pi-wb-0-0.service`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServiceState {
    pub active: bool,
    pub failed: bool,
    pub main_pid: u32,
    pub start_stamp: u64,
    pub exe_is_launcher: bool,
    pub diag: String,
}

/// Observed owner of `conn.brw.Browser1000000` on the system bus.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BusOwner {
    pub unique_name: String,
    pub pid: u32,
}

/// Paths on the unit, overridable for unit tests.
#[derive(Clone, Debug)]
pub struct Paths {
    pub sys_root: PathBuf,
    pub emmc_dir: PathBuf,
    pub run_dir: PathBuf,
}

impl Default for Paths {
    fn default() -> Self {
        Self {
            sys_root: PathBuf::from("/"),
            emmc_dir: PathBuf::from("/mnt/mmc_ovip_rw"),
            run_dir: PathBuf::from("/run"),
        }
    }
}

impl Paths {
    pub fn os_release(&self) -> PathBuf {
        self.sys_root.join("etc/os-release")
    }
    pub fn dropin_dir(&self) -> PathBuf {
        self.sys_root.join("etc/systemd/system/ovip-pi-wb-0-0.service.d")
    }
    pub fn dropin(&self) -> PathBuf {
        self.dropin_dir().join("99-launcher.conf")
    }
    pub fn dropin_tmp(&self) -> PathBuf {
        self.dropin_dir().join(".99-launcher.conf.tmp")
    }
    pub fn wm_conf(&self) -> PathBuf {
        self.sys_root.join("etc/windowmanager.conf")
    }
    pub fn wm_tmp(&self) -> PathBuf {
        self.sys_root.join("etc/.windowmanager.conf.tmp")
    }
    pub fn launcher_dir(&self) -> PathBuf {
        self.emmc_dir.join("launcher")
    }
    pub fn launcher_bin(&self) -> PathBuf {
        self.launcher_dir().join("nac-launcher")
    }
    pub fn launcher_tmp(&self) -> PathBuf {
        self.launcher_dir().join(".nac-launcher.tmp")
    }
    pub fn launcher_prev(&self) -> PathBuf {
        self.launcher_dir().join(".nac-launcher.prev")
    }
    pub fn apps_dir(&self) -> PathBuf {
        self.emmc_dir.join("apps")
    }
    pub fn settings_dir(&self) -> PathBuf {
        self.emmc_dir.join("settings")
    }
    pub fn lock_file(&self) -> PathBuf {
        self.run_dir.join("nac-launcher-install.lock")
    }
    pub fn ro_marker(&self) -> PathBuf {
        self.run_dir.join("nac-launcher-install.was-ro")
    }
    pub fn shutdown_flag(&self) -> PathBuf {
        self.run_dir.join("prohibit_service_start")
    }
}

/// Platform boundary for unit operations; implemented by `linux::RealUnit` on the unit and by
/// in-memory fakes in unit tests.
pub trait UnitOps {
    fn root_mount(&self) -> io::Result<MountMode>;
    fn emmc_is_rw(&self) -> io::Result<bool>;
    fn remount(&mut self, mode: MountMode) -> io::Result<()>;
    fn is_shutting_down(&self) -> bool;
    /// Current `CLOCK_MONOTONIC` timestamp in microseconds (same clock as systemd's
    /// `ExecMainStartTimestampMonotonic`).
    fn monotonic_micros(&self) -> u64;
    fn restart_service(&mut self) -> io::Result<()>;
    fn service_state(&self) -> Option<ServiceState>;
    fn bus_owner(&self) -> Option<BusOwner>;
    fn elapsed(&self) -> Duration;
    fn sleep(&mut self, d: Duration);
}

/// Structured outcome of `install` or `uninstall`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionResult {
    pub ok: bool,
    pub wm_changed: bool,
    pub warning: Option<String>,
    pub message: String,
}

impl ActionResult {
    fn ok<O: UnitOps>(
        paths: &Paths,
        ops: &O,
        mut message: String,
        wm_changed: bool,
        warning: Option<String>,
    ) -> Self {
        if is_still_writable(paths, ops) {
            message.push_str(&format!(
                " However, the system partition is still writable. {RESTART_HINT}"
            ));
        }
        Self { ok: true, wm_changed, warning, message }
    }

    fn fail<O: UnitOps>(
        paths: &Paths,
        ops: &O,
        mut message: String,
        warning: Option<String>,
    ) -> Self {
        if is_still_writable(paths, ops) {
            message.push_str(&format!(" The system partition is still writable. {RESTART_HINT}"));
        }
        Self { ok: false, wm_changed: false, warning, message }
    }
}

/// Parses `VERSION_ID="NAC_SOC_SYS_21.08.90.52_NAC"` from `/etc/os-release`.
pub fn parse_firmware(os_release: &str) -> Option<&str> {
    let id = os_release.lines().find_map(|line| line.strip_prefix("VERSION_ID="))?;
    id.trim().trim_matches('"').strip_prefix("NAC_SOC_SYS_")?.strip_suffix("_NAC")
}

fn check_firmware(paths: &Paths) -> Result<(), String> {
    let text = fs::read_to_string(paths.os_release())
        .map_err(|err| format!("Couldn't read the unit's firmware version [{err}]."))?;
    match parse_firmware(&text) {
        Some(fw) if fw == SUPPORTED_FIRMWARE => Ok(()),
        Some(other) => Err(format!(
            "This unit has firmware {other}, and only {SUPPORTED_FIRMWARE} is supported."
        )),
        None => Err(format!(
            "Couldn't identify the unit's firmware; only {SUPPORTED_FIRMWARE} is supported."
        )),
    }
}

/// Runs `install`, reading `expected_len` bytes from `input` into the eMMC, updating the system
/// partition, restarting the service, verifying stability, and rolling back on failure.
pub fn run_install<O: UnitOps, R: Read>(
    paths: &Paths,
    ops: &mut O,
    expected_len: usize,
    mut input: R,
    on_detached: &mut dyn FnMut(),
    on_progress: &mut dyn FnMut(&str),
) -> ActionResult {
    if let Err(msg) = check_firmware(paths) {
        return ActionResult::fail(paths, ops, msg, None);
    }
    if ops.is_shutting_down() {
        return ActionResult::fail(
            paths,
            ops,
            "The unit is shutting down; try again after the next start.".to_owned(),
            None,
        );
    }
    match ops.emmc_is_rw() {
        Ok(true) => {}
        Ok(false) => {
            return ActionResult::fail(
                paths,
                ops,
                "The unit's storage partition is not writable.".to_owned(),
                None,
            );
        }
        Err(err) => {
            return ActionResult::fail(
                paths,
                ops,
                format!("Could not check the unit's storage partition [{err}]."),
                None,
            );
        }
    }

    if let Err(err) = fs::create_dir_all(paths.launcher_dir())
        .and_then(|()| fs::create_dir_all(paths.apps_dir()))
        .and_then(|()| fs::create_dir_all(paths.settings_dir()))
    {
        return ActionResult::fail(
            paths,
            ops,
            format!("Could not prepare folders on the unit's storage [{err}]."),
            None,
        );
    }

    // Receive the launcher binary into a fixed-name temp file on eMMC and verify its exact length.
    let tmp = paths.launcher_tmp();
    if let Err(msg) = receive_binary(&tmp, expected_len, &mut input) {
        let _ = fs::remove_file(&tmp);
        return ActionResult::fail(paths, ops, msg, None);
    }

    // Upload is verified: ignore HUP and finish on the unit even if SSH drops now.
    on_detached();
    on_progress("Upload complete; installing launcher.");

    // A `.prev` without a drop-in is a leftover from an interrupted uninstall and must not be
    // treated as a previously active launcher. When installed, an existing `.prev` means a
    // previous update was never confirmed, so keep it rather than overwriting it with an unchecked
    // binary; otherwise hard-link the current launcher so `nac-launcher` never disappears on eMMC.
    let installed = paths.dropin().is_file();
    if !installed && paths.launcher_prev().exists() {
        let _ = fs::remove_file(paths.launcher_prev());
        fsync_dir(&paths.launcher_dir());
    }
    let prev_existed = installed && paths.launcher_prev().is_file();
    let had_prev = installed && (prev_existed || paths.launcher_bin().is_file());
    if had_prev && !prev_existed {
        if let Err(err) = fs::hard_link(paths.launcher_bin(), paths.launcher_prev()) {
            let _ = fs::remove_file(&tmp);
            return ActionResult::fail(
                paths,
                ops,
                format!("Could not back up the existing launcher [{err}]."),
                None,
            );
        }
        fsync_dir(&paths.launcher_dir());
    }

    if let Err(err) = commit_binary(&tmp, &paths.launcher_bin()) {
        let _ = fs::remove_file(&tmp);
        if !prev_existed {
            let _ = fs::remove_file(paths.launcher_prev());
            fsync_dir(&paths.launcher_dir());
        }
        return ActionResult::fail(
            paths,
            ops,
            format!("Could not place the launcher on storage [{err}]."),
            None,
        );
    }

    let before_files = match sysfiles::read(paths) {
        Ok(f) => f,
        Err(err) => {
            if had_prev {
                let _ = restore_prev_binary(paths);
            }
            return ActionResult::fail(
                paths,
                ops,
                format!("Could not read system files [{err}]."),
                None,
            );
        }
    };
    let (wanted_files, wm_warning) = sysfiles::wanted(&before_files, Target::Installed);
    let wm_changed = before_files.window_manager != wanted_files.window_manager;

    if let Err(msg) = sysfiles::apply(paths, ops, &before_files, &wanted_files) {
        if had_prev {
            let _ = restore_prev_binary(paths);
            return ActionResult::fail(paths, ops, msg, wm_warning);
        }
        // If a partial system-partition write happened (e.g. second rename failed after the
        // first), read the current state and revert to Original.
        let revert_note = match sysfiles::read(paths) {
            Ok(now) if now != before_files => {
                let (orig, _) = sysfiles::wanted(&now, Target::Original);
                match sysfiles::apply(paths, ops, &now, &orig) {
                    Ok(()) => " Partial system changes were reverted.",
                    Err(_) => " Partial system changes could not be reverted; run uninstall.",
                }
            }
            Ok(_) => "",
            Err(_) => " Could not check whether partial system changes remain; run uninstall.",
        };
        let msg = msg.trim_end_matches('.');
        return ActionResult::fail(paths, ops, format!("{msg}.{revert_note}"), wm_warning);
    }

    if ops.is_shutting_down() {
        return handle_mid_shutdown(paths, ops, had_prev, wm_warning);
    }

    on_progress("Starting the launcher.");
    match restart_and_wait(ops, true, "Could not start the launcher", on_progress) {
        WaitOutcome::Stable => {
            let _ = fs::remove_file(paths.launcher_prev());
            fsync_dir(&paths.launcher_dir());
            ActionResult::ok(
                paths,
                ops,
                "The launcher is installed and running.".to_owned(),
                wm_changed,
                wm_warning,
            )
        }
        WaitOutcome::ShuttingDown => handle_mid_shutdown(paths, ops, had_prev, wm_warning),
        WaitOutcome::TimedOut(reason) | WaitOutcome::Failed(reason) => {
            rollback_install(paths, ops, had_prev, wm_warning, reason, on_progress)
        }
    }
}

/// Runs `uninstall`: works on any firmware, restores system partition first, verifies the original
/// browser comes up and stays running, then removes the launcher folder while keeping `apps/`.
pub fn run_uninstall<O: UnitOps>(
    paths: &Paths,
    ops: &mut O,
    on_detached: &mut dyn FnMut(),
    on_progress: &mut dyn FnMut(&str),
) -> ActionResult {
    if ops.is_shutting_down() {
        return ActionResult::fail(
            paths,
            ops,
            "The unit is shutting down; try again after the next start.".to_owned(),
            None,
        );
    }

    on_detached();
    on_progress("Restoring the original browser configuration.");

    let before_files = match sysfiles::read(paths) {
        Ok(f) => f,
        Err(err) => {
            return ActionResult::fail(
                paths,
                ops,
                format!("Could not read system files [{err}]."),
                None,
            );
        }
    };
    let (wanted_files, wm_warning) = sysfiles::wanted(&before_files, Target::Original);
    let wm_changed = before_files.window_manager != wanted_files.window_manager;

    if let Err(msg) = sysfiles::apply(paths, ops, &before_files, &wanted_files) {
        let msg = msg.trim_end_matches('.');
        return ActionResult::fail(paths, ops, format!("{msg}. Run uninstall again."), wm_warning);
    }

    if ops.is_shutting_down() {
        let _ = remove_launcher_dir(paths);
        return ActionResult::fail(
            paths,
            ops,
            "The original files are back; it will be there after the next restart.".to_owned(),
            wm_warning,
        );
    }

    on_progress("Starting the original browser.");
    match restart_and_wait(ops, false, "Could not start the original browser", on_progress) {
        WaitOutcome::Stable => {}
        WaitOutcome::ShuttingDown => {
            let _ = remove_launcher_dir(paths);
            return ActionResult::fail(
                paths,
                ops,
                "The original files are back; it will be there after the next restart.".to_owned(),
                wm_warning,
            );
        }
        WaitOutcome::TimedOut(reason) => {
            let _ = remove_launcher_dir(paths);
            return ActionResult::fail(
                paths,
                ops,
                format!(
                    "The original files are back; it will be there after the next restart \
                     [{reason}]."
                ),
                wm_warning,
            );
        }
        WaitOutcome::Failed(reason) => {
            return ActionResult::fail(
                paths,
                ops,
                format!("The original browser did not come back cleanly [{reason}]."),
                wm_warning,
            );
        }
    }

    if let Err(err) = remove_launcher_dir(paths) {
        return ActionResult::fail(
            paths,
            ops,
            format!("Original browser is running, but could not remove launcher files [{err}]."),
            wm_warning,
        );
    }

    ActionResult::ok(
        paths,
        ops,
        "The original browser is back; the apps folder was kept.".to_owned(),
        wm_changed,
        wm_warning,
    )
}

fn remove_launcher_dir(paths: &Paths) -> io::Result<()> {
    if paths.launcher_dir().exists() {
        fs::remove_dir_all(paths.launcher_dir())?;
        fsync_dir(&paths.emmc_dir);
    }
    Ok(())
}

/// Snapshot returned by [`collect_status`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusInfo {
    pub state: &'static str,
    pub running: RunningState,
    pub wm: &'static str,
    pub still_writable: bool,
    pub detail: String,
}

/// Collects a read-only status snapshot of the unit.
pub fn collect_status<O: UnitOps>(paths: &Paths, ops: &O) -> StatusInfo {
    let firmware = fs::read_to_string(paths.os_release())
        .ok()
        .and_then(|s| parse_firmware(&s).map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned());

    let (state, wm) = match sysfiles::read(paths) {
        Ok(sys) => {
            let has_dropin = sys.dropin.is_some();
            let has_bin = paths.launcher_bin().is_file();
            let st = match (has_dropin, has_bin) {
                (true, true) => "installed",
                (false, false) => "original",
                (true, false) => "incomplete",
                (false, true) => "inactive",
            };
            (st, wm_label(sys.window_manager.as_deref()))
        }
        Err(_) => ("unknown", "unknown"),
    };

    let svc = ops.service_state();
    let bus = ops.bus_owner();
    let running = match (&svc, &bus) {
        (Some(s), Some(b)) if s.active && s.main_pid != 0 && b.pid == s.main_pid => {
            RunningState::Yes
        }
        (None, _) => RunningState::Unknown,
        (Some(s), None) if s.active && s.main_pid != 0 => RunningState::Unknown,
        _ => RunningState::No,
    };

    let root_mode = ops.root_mount().ok();
    let still_writable = is_still_writable(paths, ops);

    let mut details = Vec::new();
    details.push(format!("fw={firmware}"));
    match &svc {
        Some(s) if s.main_pid != 0 => details.push(format!("pid={}", s.main_pid)),
        None => details.push("service=unknown".to_owned()),
        _ => {}
    }
    if let Some(b) = bus {
        details.push(format!("bus={}", b.unique_name));
    }
    if let Some(m) = root_mode {
        details.push(format!("root={}", if m == MountMode::Ro { "ro" } else { "rw" }));
    }

    StatusInfo { state, running, wm, still_writable, detail: details.join(", ") }
}

fn receive_binary<R: Read>(tmp: &Path, expected_len: usize, input: &mut R) -> Result<(), String> {
    if expected_len == 0 {
        return Err("The launcher file is empty.".to_owned());
    }
    let mut file =
        OpenOptions::new().write(true).create(true).truncate(true).open(tmp).map_err(|err| {
            classify_write_err("Could not create temporary file on storage", &err)
        })?;

    let mut total = 0usize;
    let mut buf = [0u8; 32 * 1024];
    loop {
        match input.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if total.saturating_add(n) > expected_len {
                    return Err(format!("Upload exceeded expected size ({expected_len} bytes)."));
                }
                file.write_all(&buf[..n]).map_err(|err| {
                    classify_write_err("Could not write launcher to storage", &err)
                })?;
                total += n;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == io::ErrorKind::TimedOut => {
                return Err("Upload timed out on the unit.".to_owned());
            }
            Err(err) => {
                return Err(format!("Upload was interrupted [{err}]."));
            }
        }
    }
    if total != expected_len {
        return Err(format!("Upload was interrupted (received {total} of {expected_len} bytes)."));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o755))
            .map_err(|err| format!("Could not set permissions on launcher [{err}]."))?;
    }
    file.sync_all()
        .map_err(|err| classify_write_err("Could not flush launcher to storage", &err))?;
    Ok(())
}

fn classify_write_err(context: &str, err: &io::Error) -> String {
    if err.kind() == io::ErrorKind::StorageFull || err.raw_os_error() == Some(28) {
        "The unit's storage is full; free space on the eMMC and try again.".to_owned()
    } else {
        format!("{context} [{err}].")
    }
}

fn commit_binary(tmp: &Path, dest: &Path) -> io::Result<()> {
    fs::rename(tmp, dest)?;
    if let Some(parent) = dest.parent() {
        fsync_dir(parent);
    }
    Ok(())
}

fn restore_prev_binary(paths: &Paths) -> io::Result<()> {
    fs::rename(paths.launcher_prev(), paths.launcher_bin())?;
    fsync_dir(&paths.launcher_dir());
    Ok(())
}

enum WaitOutcome {
    Stable,
    ShuttingDown,
    TimedOut(String),
    Failed(String),
}

fn restart_and_wait<O: UnitOps>(
    ops: &mut O,
    want_launcher: bool,
    start_err_prefix: &str,
    on_progress: &mut dyn FnMut(&str),
) -> WaitOutcome {
    let restart_at_us = ops.monotonic_micros();
    if let Err(err) = ops.restart_service() {
        return WaitOutcome::Failed(format!("{start_err_prefix} [{err}]"));
    }
    on_progress(if want_launcher {
        "Checking that the launcher stays running."
    } else {
        "Checking that the original browser stays running."
    });
    wait_for_stable(ops, restart_at_us, want_launcher, START_WAIT_LIMIT)
}

/// Waits up to wall-clock `start_limit` for a service instance started at or after `restart_at_us`
/// to claim `BUS_NAME`, match `want_launcher`, and keep the same owner for 3 seconds.
fn wait_for_stable<O: UnitOps>(
    ops: &mut O,
    restart_at_us: u64,
    want_launcher: bool,
    start_limit: Duration,
) -> WaitOutcome {
    let start_at = ops.elapsed();
    let mut first_owner: Option<BusOwner> = None;

    while ops.elapsed().saturating_sub(start_at) < start_limit {
        if ops.is_shutting_down() {
            return WaitOutcome::ShuttingDown;
        }
        if let Some(svc) = ops.service_state() {
            let is_new = svc.main_pid != 0 && svc.start_stamp >= restart_at_us;

            if is_new && svc.active && svc.exe_is_launcher == want_launcher {
                if let Some(owner) = ops.bus_owner()
                    && owner.pid == svc.main_pid
                {
                    first_owner = Some(owner);
                    break;
                }
            } else if (is_new || ops.elapsed().saturating_sub(start_at) >= Duration::from_secs(2))
                && svc.failed
            {
                return WaitOutcome::Failed(format!("program exited on start [{}]", svc.diag));
            }
        }

        ops.sleep(Duration::from_secs(1));
    }

    let Some(expected) = first_owner else {
        let diag = ops.service_state().map_or_else(|| "service=unknown".to_owned(), |s| s.diag);
        return WaitOutcome::TimedOut(format!(
            "did not become ready within {}s [{diag}]",
            start_limit.as_secs()
        ));
    };

    // Stability window: 3 seconds, ending with a confirmed tick (`misses == 0`). One slow
    // systemctl/D-Bus reply is tolerated; a different owner or a real stopped state fails.
    let mut misses = 0usize;
    let mut tick = 0usize;
    while tick < 3 || misses > 0 {
        tick += 1;
        ops.sleep(Duration::from_secs(1));
        if ops.is_shutting_down() {
            return WaitOutcome::ShuttingDown;
        }
        match ops.service_state() {
            Some(svc) if !svc.active => {
                return WaitOutcome::Failed(format!("stopped right after starting [{}]", svc.diag));
            }
            Some(_) => match ops.bus_owner() {
                Some(owner) if owner == expected => misses = 0,
                Some(_) => {
                    return WaitOutcome::Failed("restarted repeatedly (crash loop)".to_owned());
                }
                None => {
                    misses += 1;
                    if misses >= 2 {
                        return WaitOutcome::Failed("stopped responding on D-Bus".to_owned());
                    }
                }
            },
            None => {
                misses += 1;
                if misses >= 2 {
                    return WaitOutcome::Failed("service status stopped responding".to_owned());
                }
            }
        }
    }

    WaitOutcome::Stable
}

/// Handles a shutdown that begins after the writable phase without ever starting a new writable
/// phase on `/`.
fn handle_mid_shutdown<O: UnitOps>(
    paths: &Paths,
    ops: &O,
    had_prev: bool,
    warning: Option<String>,
) -> ActionResult {
    if had_prev {
        let msg = if restore_prev_binary(paths).is_ok() {
            "The unit began shutting down during the update; the previous launcher was restored \
             on storage."
        } else {
            "The unit began shutting down during the update, and the previous launcher could not \
             be restored on storage."
        };
        ActionResult::fail(paths, ops, msg.to_owned(), warning)
    } else {
        ActionResult::fail(
            paths,
            ops,
            "The launcher is installed, but was not checked because the unit is shutting down; \
             ask status after the next start."
                .to_owned(),
            warning,
        )
    }
}

fn rollback_install<O: UnitOps>(
    paths: &Paths,
    ops: &mut O,
    had_prev: bool,
    warning: Option<String>,
    reason: String,
    on_progress: &mut dyn FnMut(&str),
) -> ActionResult {
    on_progress("The new launcher did not start cleanly; rolling back.");

    if had_prev && restore_prev_binary(paths).is_ok() {
        match restart_and_wait(ops, true, "Could not restart previous launcher", on_progress) {
            WaitOutcome::Stable => {
                return ActionResult::fail(
                    paths,
                    ops,
                    format!(
                        "The new launcher failed [{reason}]. The previous launcher is running \
                         again."
                    ),
                    warning,
                );
            }
            WaitOutcome::ShuttingDown => {
                return ActionResult::fail(
                    paths,
                    ops,
                    format!(
                        "The new launcher failed [{reason}]. The previous launcher was restored \
                         on storage before shutdown."
                    ),
                    warning,
                );
            }
            WaitOutcome::TimedOut(_) | WaitOutcome::Failed(_) => {}
        }
    }

    let now_files = match sysfiles::read(paths) {
        Ok(f) => f,
        Err(err) => {
            return ActionResult::fail(
                paths,
                ops,
                format!(
                    "The launcher failed [{reason}], and rollback could not read system files \
                     [{err}]."
                ),
                warning,
            );
        }
    };
    let (orig_files, _) = sysfiles::wanted(&now_files, Target::Original);

    match sysfiles::apply(paths, ops, &now_files, &orig_files) {
        Ok(()) => {
            let _ = fs::remove_file(paths.launcher_prev());
            fsync_dir(&paths.launcher_dir());
            if matches!(
                restart_and_wait(ops, false, "Could not start original browser", on_progress),
                WaitOutcome::Stable
            ) {
                ActionResult::fail(
                    paths,
                    ops,
                    format!(
                        "The launcher failed [{reason}]. The original browser is running again."
                    ),
                    warning,
                )
            } else {
                ActionResult::fail(
                    paths,
                    ops,
                    format!(
                        "The launcher failed [{reason}]. The original files are back; the \
                         original browser will be there after the next restart."
                    ),
                    warning,
                )
            }
        }
        Err(rb_err) => ActionResult::fail(
            paths,
            ops,
            format!("The launcher failed [{reason}], and rollback also failed [{rb_err}]."),
            warning,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sysfiles::SystemFiles;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(1);

    const STOCK_WM: &[u8] = b"\
NAV /tmp/wm_nav_o /tmp/wm_nav_i 2 200 190
RVC /tmp/wm_rvc_o /tmp/wm_rvc_i 1 200 190
WMDM /tmp/wm_demo_o /tmp/wm_demo_i 3 200 190
WindowManagerService 200 180
";

    const SWAPPED_WM: &[u8] = b"\
NAV /tmp/wm_nav_o /tmp/wm_nav_i 3 200 190
RVC /tmp/wm_rvc_o /tmp/wm_rvc_i 1 200 190
WMDM /tmp/wm_demo_o /tmp/wm_demo_i 2 200 190
WindowManagerService 200 180
";

    type RemountHook = Box<dyn FnMut(MountMode, &Paths)>;

    struct FakeUnit {
        paths: Paths,
        root_mode: MountMode,
        fail_ro: bool,
        fail_rw_calls: usize,
        rw_calls: usize,
        shutting_down: bool,
        shutdown_after_ticks: Option<usize>,
        ticks: usize,
        clock: Duration,
        mono_us: u64,
        remount_calls: Vec<MountMode>,
        svc: ServiceState,
        pending_svc: Option<(usize, ServiceState)>,
        old_stays_active_ticks: usize,
        next_pid: u32,
        fail_next_launcher: bool,
        hang_original: bool,
        svc_none_once: bool,
        svc_always_none: bool,
        bus_always_none: bool,
        crash_loop: bool,
        on_remount: Option<RemountHook>,
    }

    impl FakeUnit {
        fn new(root_mode: MountMode) -> (Self, PathBuf) {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("nac-setup-test-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            let paths = Paths {
                sys_root: dir.join("sys"),
                emmc_dir: dir.join("emmc"),
                run_dir: dir.join("run"),
            };
            fs::create_dir_all(paths.dropin_dir()).unwrap();
            fs::create_dir_all(&paths.emmc_dir).unwrap();
            fs::create_dir_all(&paths.run_dir).unwrap();
            fs::write(
                paths.os_release(),
                "NAME=\"NAC\"\nVERSION_ID=\"NAC_SOC_SYS_21.08.90.52_NAC\"\n",
            )
            .unwrap();
            fs::write(paths.wm_conf(), STOCK_WM).unwrap();
            let unit = Self {
                paths,
                root_mode,
                fail_ro: false,
                fail_rw_calls: 0,
                rw_calls: 0,
                shutting_down: false,
                shutdown_after_ticks: None,
                ticks: 0,
                clock: Duration::ZERO,
                mono_us: 1_000_000,
                remount_calls: Vec::new(),
                svc: ServiceState {
                    active: true,
                    failed: false,
                    main_pid: 100,
                    start_stamp: 500_000,
                    exe_is_launcher: false,
                    diag: "ActiveState=active".to_owned(),
                },
                pending_svc: None,
                old_stays_active_ticks: 0,
                next_pid: 200,
                fail_next_launcher: false,
                hang_original: false,
                svc_none_once: false,
                svc_always_none: false,
                bus_always_none: false,
                crash_loop: false,
                on_remount: None,
            };
            (unit, dir)
        }
    }

    impl UnitOps for FakeUnit {
        fn root_mount(&self) -> io::Result<MountMode> {
            Ok(self.root_mode)
        }
        fn emmc_is_rw(&self) -> io::Result<bool> {
            Ok(true)
        }
        fn remount(&mut self, mode: MountMode) -> io::Result<()> {
            self.remount_calls.push(mode);
            if mode == MountMode::Rw {
                self.rw_calls += 1;
                if self.fail_rw_calls != 0 && self.rw_calls >= self.fail_rw_calls {
                    return Err(io::Error::other("remount rw denied"));
                }
            }
            if mode == MountMode::Ro && self.fail_ro {
                return Err(io::Error::other("busy"));
            }
            self.root_mode = mode;
            if let Some(cb) = self.on_remount.as_mut() {
                cb(mode, &self.paths);
            }
            Ok(())
        }
        fn is_shutting_down(&self) -> bool {
            self.shutting_down
        }
        fn monotonic_micros(&self) -> u64 {
            self.mono_us
        }
        fn restart_service(&mut self) -> io::Result<()> {
            let pid = self.next_pid;
            self.next_pid += 1;
            self.ticks = 0;
            self.mono_us += 10_000;
            let stamp = self.mono_us;
            let has_dropin = self.paths.dropin().exists();
            let next_svc = if has_dropin {
                if self.fail_next_launcher {
                    self.fail_next_launcher = false;
                    ServiceState {
                        active: false,
                        failed: true,
                        main_pid: pid,
                        start_stamp: stamp,
                        exe_is_launcher: true,
                        diag: "ActiveState=failed ExecMainStatus=42".to_owned(),
                    }
                } else {
                    ServiceState {
                        active: true,
                        failed: false,
                        main_pid: pid,
                        start_stamp: stamp,
                        exe_is_launcher: true,
                        diag: "ActiveState=active".to_owned(),
                    }
                }
            } else if self.hang_original {
                ServiceState {
                    active: true,
                    failed: false,
                    main_pid: pid,
                    start_stamp: stamp,
                    exe_is_launcher: false,
                    diag: "ActiveState=activating".to_owned(),
                }
            } else {
                ServiceState {
                    active: true,
                    failed: false,
                    main_pid: pid,
                    start_stamp: stamp,
                    exe_is_launcher: false,
                    diag: "ActiveState=active".to_owned(),
                }
            };
            if self.old_stays_active_ticks > 0 {
                let delay = self.old_stays_active_ticks;
                self.old_stays_active_ticks = 0;
                self.pending_svc = Some((delay, next_svc));
            } else {
                self.svc = next_svc;
            }
            Ok(())
        }
        fn service_state(&self) -> Option<ServiceState> {
            if self.svc_always_none || (self.svc_none_once && self.ticks == 1) {
                return None;
            }
            Some(self.svc.clone())
        }
        fn bus_owner(&self) -> Option<BusOwner> {
            if self.bus_always_none || !self.svc.active || self.svc.main_pid == 0 {
                return None;
            }
            if !self.svc.exe_is_launcher && self.hang_original {
                return None;
            }
            let pid = if self.crash_loop && self.svc.exe_is_launcher && self.ticks >= 2 {
                self.svc.main_pid + 99
            } else {
                self.svc.main_pid
            };
            Some(BusOwner { unique_name: format!(":1.{pid}"), pid })
        }
        fn elapsed(&self) -> Duration {
            self.clock
        }
        fn sleep(&mut self, d: Duration) {
            self.clock += d;
            self.mono_us += d.as_micros() as u64;
            self.ticks += 1;
            if let Some((delay, _)) = &self.pending_svc
                && self.ticks >= *delay
                && let Some((_, next)) = self.pending_svc.take()
            {
                self.svc = next;
            }
            if let Some(n) = self.shutdown_after_ticks
                && self.ticks >= n
            {
                self.shutting_down = true;
            }
        }
    }

    #[test]
    fn install_and_uninstall_on_read_only_root() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        let bin = b"launcher-v1";

        let res = run_install(&paths, &mut unit, bin.len(), &bin[..], &mut || {}, &mut |_| {});
        assert!(res.ok, "{res:?}");
        assert!(res.wm_changed);
        assert!(!is_still_writable(&paths, &unit));
        assert_eq!(unit.root_mode, MountMode::Ro);
        assert_eq!(unit.remount_calls, vec![MountMode::Rw, MountMode::Ro]);
        assert_eq!(fs::read(paths.wm_conf()).unwrap(), SWAPPED_WM);
        assert_eq!(fs::read(paths.dropin()).unwrap(), sysfiles::DROPIN_CONTENT);

        let st = collect_status(&paths, &unit);
        assert_eq!(st.state, "installed");
        assert_eq!(st.running, RunningState::Yes);
        assert_eq!(st.wm, "swapped");
        assert!(!st.still_writable);

        let ures = run_uninstall(&paths, &mut unit, &mut || {}, &mut |_| {});
        assert!(ures.ok, "{ures:?}");
        assert!(ures.wm_changed);
        assert!(!is_still_writable(&paths, &unit));
        assert_eq!(unit.root_mode, MountMode::Ro);
        assert_eq!(fs::read(paths.wm_conf()).unwrap(), STOCK_WM);
        assert!(!paths.dropin().exists());
        assert!(!paths.launcher_dir().exists());
        assert!(paths.apps_dir().exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn second_install_is_idempotent_without_remount() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        let bin1 = b"launcher-v1";
        let bin2 = b"launcher-v2";

        assert!(run_install(&paths, &mut unit, bin1.len(), &bin1[..], &mut || {}, &mut |_| {}).ok);
        unit.remount_calls.clear();

        let res = run_install(&paths, &mut unit, bin2.len(), &bin2[..], &mut || {}, &mut |_| {});
        assert!(res.ok, "{res:?}");
        assert!(!res.wm_changed);
        assert!(unit.remount_calls.is_empty(), "should not remount `/` on update");
        assert_eq!(fs::read(paths.launcher_bin()).unwrap(), bin2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_read_only_remount_still_starts_launcher_and_reports_restart_hint() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        unit.fail_ro = true;
        let paths = unit.paths.clone();
        let bin = b"launcher-v1";

        let res = run_install(&paths, &mut unit, bin.len(), &bin[..], &mut || {}, &mut |_| {});
        assert!(res.ok, "{res:?}");
        assert!(is_still_writable(&paths, &unit));
        assert!(res.message.contains("Switch the ignition off"), "{}", res.message);
        assert!(unit.svc.active && unit.svc.exe_is_launcher);

        // Next run sees the marker and restores ro once mount is no longer busy.
        unit.fail_ro = false;
        let res2 = run_install(&paths, &mut unit, bin.len(), &bin[..], &mut || {}, &mut |_| {});
        assert!(res2.ok, "{res2:?}");
        assert!(!is_still_writable(&paths, &unit));
        assert_eq!(unit.root_mode, MountMode::Ro);
        assert!(!paths.ro_marker().exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn marker_write_failure_stops_before_remounting_writable() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        fs::remove_dir_all(&paths.run_dir).unwrap();
        let bin = b"launcher-v1";

        let res = run_install(&paths, &mut unit, bin.len(), &bin[..], &mut || {}, &mut |_| {});
        assert!(!res.ok);
        assert!(unit.remount_calls.is_empty(), "must not remount if marker write failed");
        assert_eq!(unit.root_mode, MountMode::Ro);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn second_file_staging_failure_leaves_first_file_untouched() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        // Place a real directory at the second temp file path so opening it fails with EISDIR/AccessDenied.
        fs::create_dir_all(paths.dropin_tmp()).unwrap();
        let bin = b"launcher-v1";

        let res = run_install(&paths, &mut unit, bin.len(), &bin[..], &mut || {}, &mut |_| {});
        assert!(!res.ok);
        assert_eq!(fs::read(paths.wm_conf()).unwrap(), STOCK_WM, "first file must stay untouched");
        assert!(!paths.dropin().exists());
        assert!(!paths.wm_tmp().exists());
        assert_eq!(unit.root_mode, MountMode::Ro);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn second_rename_failure_reverts_first_file_through_run_install() {
        // Case A: second rename fails after wm_conf swaps, and automatic revert succeeds.
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        let mut first_rw = true;
        unit.on_remount = Some(Box::new(move |mode, p| {
            if mode == MountMode::Rw && first_rw {
                first_rw = false;
                fs::create_dir_all(p.dropin()).unwrap();
                fs::write(p.dropin().join("blocker"), b"x").unwrap();
            } else if mode == MountMode::Ro && p.dropin().is_dir() {
                fs::remove_dir_all(p.dropin()).unwrap();
            }
        }));
        let bin = b"launcher-v1";
        let res = run_install(&paths, &mut unit, bin.len(), &bin[..], &mut || {}, &mut |_| {});
        assert!(!res.ok);
        assert!(res.message.contains("Partial system changes were reverted."), "{}", res.message);
        assert!(!res.message.contains(".."), "no double full stops: {}", res.message);
        assert_eq!(fs::read(paths.wm_conf()).unwrap(), STOCK_WM);
        assert_eq!(unit.root_mode, MountMode::Ro);
        let _ = fs::remove_dir_all(&dir);

        // Case B: second rename fails and the revert remount also fails.
        let (mut unit2, dir2) = FakeUnit::new(MountMode::Ro);
        let paths2 = unit2.paths.clone();
        let mut first_rw2 = true;
        unit2.fail_rw_calls = 2;
        unit2.on_remount = Some(Box::new(move |mode, p| {
            if mode == MountMode::Rw && first_rw2 {
                first_rw2 = false;
                fs::create_dir_all(p.dropin()).unwrap();
                fs::write(p.dropin().join("blocker"), b"x").unwrap();
            } else if mode == MountMode::Ro && p.dropin().is_dir() {
                fs::remove_dir_all(p.dropin()).unwrap();
            }
        }));
        let res2 = run_install(&paths2, &mut unit2, bin.len(), &bin[..], &mut || {}, &mut |_| {});
        assert!(!res2.ok);
        assert!(
            res2.message.contains("Partial system changes could not be reverted; run uninstall."),
            "{}",
            res2.message
        );
        let _ = fs::remove_dir_all(&dir2);

        // Case C: second rename fails and reading back the system files also fails.
        let (mut unit3, dir3) = FakeUnit::new(MountMode::Ro);
        let paths3 = unit3.paths.clone();
        unit3.on_remount = Some(Box::new(|mode, p| {
            if mode == MountMode::Rw && !p.dropin().exists() {
                fs::create_dir_all(p.dropin()).unwrap();
                fs::write(p.dropin().join("blocker"), b"x").unwrap();
            }
        }));
        let res3 = run_install(&paths3, &mut unit3, bin.len(), &bin[..], &mut || {}, &mut |_| {});
        assert!(!res3.ok);
        assert!(
            res3.message
                .contains("Could not check whether partial system changes remain; run uninstall."),
            "{}",
            res3.message
        );
        let _ = fs::remove_dir_all(&dir3);
    }

    #[test]
    fn stale_prev_without_dropin_rolls_back_to_original_browser() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        fs::create_dir_all(paths.launcher_dir()).unwrap();
        // Leftover `.prev` from an interrupted uninstall; no drop-in is installed.
        fs::write(paths.launcher_prev(), b"old-launcher-v1").unwrap();
        unit.fail_next_launcher = true;

        let broken = b"broken-launcher";
        let res =
            run_install(&paths, &mut unit, broken.len(), &broken[..], &mut || {}, &mut |_| {});
        assert!(!res.ok);
        assert!(res.message.contains("original browser is running again"), "{}", res.message);
        assert!(!paths.dropin().exists());
        assert!(!paths.launcher_prev().exists());
        assert_eq!(fs::read(paths.wm_conf()).unwrap(), STOCK_WM);
        assert_eq!(unit.root_mode, MountMode::Ro);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_waits_for_new_timestamp_while_old_launcher_is_still_stopping() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        let v1 = b"launcher-v1";
        let v2_broken = b"launcher-v2-broken";

        assert!(run_install(&paths, &mut unit, v1.len(), &v1[..], &mut || {}, &mut |_| {}).ok);
        // Keep the old v1 active for 4 ticks (longer than the 3-second stability window) before
        // the failing v2 starts; without `start_stamp >= restart_at_us`, v2 would falsely pass.
        unit.old_stays_active_ticks = 4;
        unit.fail_next_launcher = true;

        let res = run_install(
            &paths,
            &mut unit,
            v2_broken.len(),
            &v2_broken[..],
            &mut || {},
            &mut |_| {},
        );
        assert!(!res.ok, "broken v2 must not pass while old v1 is still stopping: {res:?}");
        assert!(res.message.contains("previous launcher is running again"), "{}", res.message);
        assert_eq!(fs::read(paths.launcher_bin()).unwrap(), v1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn interrupted_upload_leaves_existing_setup_untouched() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        let partial = b"only-part";

        let res = run_install(&paths, &mut unit, 1024, &partial[..], &mut || {}, &mut |_| {});
        assert!(!res.ok);
        assert!(res.message.contains("interrupted"), "{}", res.message);
        assert!(unit.remount_calls.is_empty());
        assert!(!paths.launcher_tmp().exists());
        assert_eq!(fs::read(paths.wm_conf()).unwrap(), STOCK_WM);

        // Also verify StorageFull classification reports the clear full-disk message.
        let full_msg = classify_write_err("write", &io::Error::from(io::ErrorKind::StorageFull));
        assert!(full_msg.contains("storage is full"), "{full_msg}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rollback_from_incomplete_state_removes_dropin_and_restores_original() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        // Start "incomplete": drop-in and swapped windowmanager.conf exist, but launcher binary is missing.
        fs::write(paths.dropin(), sysfiles::DROPIN_CONTENT).unwrap();
        fs::write(paths.wm_conf(), SWAPPED_WM).unwrap();
        unit.fail_next_launcher = true;

        let bin = b"broken-launcher";
        let res = run_install(&paths, &mut unit, bin.len(), &bin[..], &mut || {}, &mut |_| {});
        assert!(!res.ok);
        assert!(res.message.contains("original browser is running again"), "{}", res.message);
        assert!(!paths.dropin().exists(), "rollback must remove pre-existing drop-in");
        assert_eq!(fs::read(paths.wm_conf()).unwrap(), STOCK_WM);
        assert_eq!(unit.root_mode, MountMode::Ro);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn existing_prev_is_preserved_across_failed_second_update() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        let good = b"launcher-good";
        let unchecked = b"launcher-unchecked";
        let broken = b"launcher-broken";

        assert!(run_install(&paths, &mut unit, good.len(), &good[..], &mut || {}, &mut |_| {}).ok);
        // Simulate an earlier unconfirmed update that left `.prev` holding `good` while
        // `nac-launcher` holds `unchecked`.
        fs::write(paths.launcher_prev(), good).unwrap();
        fs::write(paths.launcher_bin(), unchecked).unwrap();

        unit.fail_next_launcher = true;
        let res =
            run_install(&paths, &mut unit, broken.len(), &broken[..], &mut || {}, &mut |_| {});
        assert!(!res.ok);
        assert!(res.message.contains("previous launcher is running again"), "{}", res.message);
        assert_eq!(
            fs::read(paths.launcher_bin()).unwrap(),
            good,
            "must restore original good `.prev`, not overwrite it with unchecked binary"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unanswered_systemctl_show_does_not_roll_back_healthy_launcher() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        unit.svc_none_once = true;
        let paths = unit.paths.clone();
        let bin = b"launcher-v1";

        let res = run_install(&paths, &mut unit, bin.len(), &bin[..], &mut || {}, &mut |_| {});
        assert!(res.ok, "single missed systemctl show must not trigger rollback: {res:?}");
        assert!(paths.dropin().exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_reports_unknown_when_service_or_bus_unanswered() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();

        unit.svc_always_none = true;
        let st1 = collect_status(&paths, &unit);
        assert_eq!(st1.running, RunningState::Unknown);

        unit.svc_always_none = false;
        unit.bus_always_none = true;
        let st2 = collect_status(&paths, &unit);
        assert_eq!(st2.running, RunningState::Unknown);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_update_restores_previous_launcher() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        let bin1 = b"launcher-v1-good";
        let bin2 = b"launcher-v2-broken";

        assert!(run_install(&paths, &mut unit, bin1.len(), &bin1[..], &mut || {}, &mut |_| {}).ok);
        unit.remount_calls.clear();
        unit.fail_next_launcher = true;

        let res = run_install(&paths, &mut unit, bin2.len(), &bin2[..], &mut || {}, &mut |_| {});
        assert!(!res.ok);
        assert!(res.message.contains("previous launcher is running again"), "{}", res.message);
        assert_eq!(fs::read(paths.launcher_bin()).unwrap(), bin1);
        assert!(!paths.launcher_prev().exists());
        assert!(unit.remount_calls.is_empty(), "update rollback stayed on eMMC only");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn crash_loop_on_first_install_rolls_back_to_original_browser() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        unit.crash_loop = true;
        let paths = unit.paths.clone();
        let bin = b"launcher-crashloop";

        let res = run_install(&paths, &mut unit, bin.len(), &bin[..], &mut || {}, &mut |_| {});
        assert!(!res.ok);
        assert!(res.message.contains("crash loop"), "{}", res.message);
        assert!(res.message.contains("original browser is running again"), "{}", res.message);
        assert!(!paths.dropin().exists());
        assert_eq!(fs::read(paths.wm_conf()).unwrap(), STOCK_WM);
        assert_eq!(unit.root_mode, MountMode::Ro);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shutdown_during_first_install_skips_second_writable_phase() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        unit.shutdown_after_ticks = Some(1);
        let paths = unit.paths.clone();
        let bin = b"launcher-v1";

        let res = run_install(&paths, &mut unit, bin.len(), &bin[..], &mut || {}, &mut |_| {});
        assert!(!res.ok);
        assert!(res.message.contains("not checked"), "{}", res.message);
        assert!(res.message.contains("status"), "{}", res.message);
        assert_eq!(
            unit.remount_calls,
            vec![MountMode::Rw, MountMode::Ro],
            "must never start a second writable phase during shutdown"
        );
        assert!(paths.dropin().exists());
        assert_eq!(unit.root_mode, MountMode::Ro);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shutdown_during_update_restores_previous_launcher_on_emmc_only() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        let bin1 = b"launcher-v1";
        let bin2 = b"launcher-v2";

        assert!(run_install(&paths, &mut unit, bin1.len(), &bin1[..], &mut || {}, &mut |_| {}).ok);
        unit.remount_calls.clear();
        unit.shutdown_after_ticks = Some(1);

        let res = run_install(&paths, &mut unit, bin2.len(), &bin2[..], &mut || {}, &mut |_| {});
        assert!(!res.ok);
        assert!(res.message.contains("previous launcher was restored"), "{}", res.message);
        assert_eq!(fs::read(paths.launcher_bin()).unwrap(), bin1);
        assert!(unit.remount_calls.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn uninstall_leaves_unexpected_windowmanager_conf_untouched_with_warning() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        let bin = b"launcher-v1";
        assert!(run_install(&paths, &mut unit, bin.len(), &bin[..], &mut || {}, &mut |_| {}).ok);

        let custom = b"NAV /tmp/a /tmp/b 3 200 190\nCUSTOM 9 9 9\n";
        fs::write(paths.wm_conf(), custom).unwrap();

        let res = run_uninstall(&paths, &mut unit, &mut || {}, &mut |_| {});
        assert!(res.ok, "{res:?}");
        assert!(!res.wm_changed);
        assert!(res.warning.as_deref().unwrap_or("").contains("windowmanager.conf"));
        assert_eq!(fs::read(paths.wm_conf()).unwrap(), custom);
        assert!(!paths.dropin().exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn uninstall_works_on_another_firmware() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        let bin = b"launcher-v1";
        assert!(run_install(&paths, &mut unit, bin.len(), &bin[..], &mut || {}, &mut |_| {}).ok);

        fs::write(paths.os_release(), "NAME=\"NAC\"\nVERSION_ID=\"NAC_SOC_SYS_21.08.99.99_NAC\"\n")
            .unwrap();
        let ires = run_install(&paths, &mut unit, bin.len(), &bin[..], &mut || {}, &mut |_| {});
        assert!(!ires.ok);
        assert!(ires.message.contains("21.08.99.99"));

        let ures = run_uninstall(&paths, &mut unit, &mut || {}, &mut |_| {});
        assert!(ures.ok, "{ures:?}");
        assert!(!paths.dropin().exists());
        assert!(!paths.launcher_dir().exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn slow_original_browser_reports_reassuring_restart_message() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        let bin = b"launcher-v1";
        assert!(run_install(&paths, &mut unit, bin.len(), &bin[..], &mut || {}, &mut |_| {}).ok);

        unit.hang_original = true;
        let ures = run_uninstall(&paths, &mut unit, &mut || {}, &mut |_| {});
        assert!(!ures.ok);
        assert!(
            ures.message.starts_with(
                "The original files are back; it will be there after the next restart"
            ),
            "{}",
            ures.message
        );
        assert!(!paths.dropin().exists());
        assert!(!paths.launcher_dir().exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn uninstall_cleans_leftover_temp_files_even_when_already_original() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        fs::write(paths.wm_tmp(), b"partial").unwrap();
        fs::write(paths.dropin_tmp(), b"partial").unwrap();

        let ures = run_uninstall(&paths, &mut unit, &mut || {}, &mut |_| {});
        assert!(ures.ok, "{ures:?}");
        assert!(!paths.wm_tmp().exists());
        assert!(!paths.dropin_tmp().exists());
        assert_eq!(unit.remount_calls, vec![MountMode::Rw, MountMode::Ro]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn windowmanager_swap_is_exact_two_byte_involution() {
        let stock = SystemFiles { dropin: None, window_manager: Some(STOCK_WM.to_vec()) };
        let (installed, warn1) = sysfiles::wanted(&stock, Target::Installed);
        assert!(warn1.is_none());
        let swapped = installed.window_manager.as_ref().unwrap();
        assert_eq!(swapped.as_slice(), SWAPPED_WM);
        let diffs = STOCK_WM.iter().zip(swapped.iter()).filter(|(a, b)| a != b).count();
        assert_eq!(diffs, 2);

        let (restored, warn2) = sysfiles::wanted(&installed, Target::Original);
        assert!(warn2.is_none());
        assert_eq!(restored.window_manager.as_deref(), Some(STOCK_WM));
    }
}
