//! Unit-side installer logic, testable on the PC over [`UnitOps`] and a temporary filesystem.

pub mod bundle;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(not(target_arch = "arm"))]
pub mod packages;
pub mod sysfiles;

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::bundle::{
    MIN_SPACE_HEADROOM, has_interrupted_glibc_swap, install_bundled_app, remove_bundled_apps,
    remove_bundled_files, swap_dir_atomic, unpack_launcher_stream, unpack_stream,
};
use crate::sysfiles::{Target, fsync_dir, is_still_writable, wm_label};

/// Only supported firmware version for `install`.
pub const SUPPORTED_FIRMWARE: &str = "21.08.90.52";

/// Systemd unit replaced by the launcher.
pub const SERVICE_NAME: &str = "ovip-pi-wb-0-0.service";

/// System D-Bus name owned by the browser or launcher.
pub const BUS_NAME: &str = "conn.brw.Browser1000000";

/// Wait limit for starting and verifying the launcher or original browser.
const START_WAIT_LIMIT: Duration = Duration::from_secs(35);

/// Wait limit for the unit's browser to claim `BUS_NAME` during boot before modifying unit files
/// or restarting `ovip-pi-wb-0-0.service`. Restarting it while `BUS_NAME` still has no owner
/// leaves `PortalBrowserApplication` without a page window (black Connect Apps screen) until the
/// next real start.
const BROWSER_READY_WAIT_LIMIT: Duration = Duration::from_secs(60);

/// Warning appended when `BUS_NAME` still had no owner after [`BROWSER_READY_WAIT_LIMIT`].
const BLACK_PAGE_WARNING: &str = "The unit's browser did not finish starting in time; the \
    launcher's page may stay black until the unit's next real start.";

/// Stability window for PC installs, uninstalls, and rollback verification.
const PC_STABILITY_SECS: usize = 3;

/// Stability window for on-car `install-launcher` updates: exceeds `WatchdogSec=30` so a new
/// launcher that crashes after startup or stops petting the watchdog is rolled back before
/// `.nac-launcher.prev` and `.glibc.old` are deleted.
const UPDATE_STABILITY_SECS: usize = 45;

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
    pub fn launcher_prev(&self) -> PathBuf {
        self.launcher_dir().join(".nac-launcher.prev")
    }
    pub fn stage_dir(&self) -> PathBuf {
        self.launcher_dir().join(".stage")
    }
    pub fn glibc_dir(&self) -> PathBuf {
        self.launcher_dir().join("glibc")
    }
    pub fn glibc_old(&self) -> PathBuf {
        self.launcher_dir().join(".glibc.old")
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
    fn emmc_free_bytes(&self) -> io::Result<u64>;
    /// Runs `bin --version` (3 s limit) and returns the parsed version string if it exits 0 with
    /// a `nac-launcher <ver>` line. Used both for `status` and as a pre-live check proving a
    /// staged launcher binary executes and matches the unit's architecture (before D-Bus/Wayland).
    fn check_binary_version(&self, bin: &Path) -> Option<String>;
    fn remount(&mut self, mode: MountMode) -> io::Result<()>;
    fn is_shutting_down(&self) -> bool;
    /// Current `CLOCK_MONOTONIC` timestamp in microseconds (same clock as systemd's
    /// `ExecMainStartTimestampMonotonic`).
    fn monotonic_micros(&self) -> u64;
    fn restart_service(&mut self, reload: bool) -> io::Result<()>;
    fn stop_app_service(&mut self, app_id: &str);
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
    pub warnings: Vec<String>,
    pub message: String,
}

impl ActionResult {
    fn ok<O: UnitOps>(
        paths: &Paths,
        ops: &O,
        mut message: String,
        wm_changed: bool,
        warnings: Vec<String>,
    ) -> Self {
        if is_still_writable(paths, ops) {
            message.push_str(&format!(
                " However, the system partition is still writable. {RESTART_HINT}"
            ));
        }
        Self { ok: true, wm_changed, warnings, message }
    }

    fn fail<O: UnitOps>(
        paths: &Paths,
        ops: &O,
        mut message: String,
        warnings: Vec<String>,
    ) -> Self {
        if is_still_writable(paths, ops) {
            message.push_str(&format!(" The system partition is still writable. {RESTART_HINT}"));
        }
        Self { ok: false, wm_changed: false, warnings, message }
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InstallMode {
    Full,
    LauncherOnly,
}

#[derive(Clone, Copy, Debug)]
struct InstallPlan {
    mode: InstallMode,
    installed: bool,
    had_prev: bool,
    prev_existed: bool,
}

impl InstallPlan {
    fn is_full(self) -> bool {
        self.mode == InstallMode::Full
    }

    fn stability_secs(self) -> usize {
        match self.mode {
            InstallMode::Full => PC_STABILITY_SECS,
            InstallMode::LauncherOnly => UPDATE_STABILITY_SECS,
        }
    }
}

fn preflight_install<O: UnitOps>(
    paths: &Paths,
    ops: &O,
    expected_len: usize,
    mode: InstallMode,
) -> Result<PathBuf, String> {
    check_firmware(paths)?;
    if mode == InstallMode::LauncherOnly
        && (!paths.dropin().is_file() || !paths.launcher_bin().is_file())
    {
        return Err(
            "The launcher is not installed on this unit; install it from a PC first.".to_owned()
        );
    }
    if ops.is_shutting_down() {
        return Err("The unit is shutting down; try again after the next start.".to_owned());
    }
    match ops.emmc_is_rw() {
        Ok(true) => {}
        Ok(false) => return Err("The unit's storage partition is not writable.".to_owned()),
        Err(err) => return Err(format!("Could not check the unit's storage partition [{err}].")),
    }

    // Delete any leftover staging folder from an interrupted upload before checking free space
    // so a retry isn't falsely blocked by its own previous upload.
    let stage = paths.stage_dir();
    if stage.exists() {
        let _ = fs::remove_dir_all(&stage);
    }

    let needed = (expected_len as u64).saturating_add(MIN_SPACE_HEADROOM);
    match ops.emmc_free_bytes() {
        Ok(free) if free >= needed => {}
        Ok(free) => {
            let need_mb = needed.div_ceil(1024 * 1024);
            let free_mb = free / (1024 * 1024);
            return Err(format!(
                "Not enough free space on the unit's storage ({free_mb} MiB free, need at \
                 least {need_mb} MiB)."
            ));
        }
        Err(err) => {
            return Err(format!("Could not check free space on the unit's storage [{err}]."));
        }
    }

    fs::create_dir_all(paths.launcher_dir())
        .and_then(|()| {
            if mode == InstallMode::Full {
                fs::create_dir_all(paths.apps_dir())?;
                fs::create_dir_all(paths.settings_dir())?;
            }
            Ok(())
        })
        .map_err(|err| format!("Could not prepare folders on the unit's storage [{err}]."))?;

    // Recover any interrupted glibc swap left by a power cut before staging new files.
    nac_apps::recover_interrupted_glibc(&paths.launcher_dir());

    fs::create_dir_all(&stage)
        .map_err(|err| format!("Could not create staging folder on storage [{err}]."))?;
    Ok(stage)
}

/// Runs `install`, reading a full PC installer `NACB` bundle (`launcher/` + `apps/`) of
/// `expected_len` bytes from `input` into eMMC staging, verifying `--version` on the staged
/// launcher binary, swapping changed `glibc/` and bundled `apps/` folders first, placing
/// `nac-launcher`, updating the system partition, restarting the service, verifying stability, and
/// rolling back on failure.
pub fn run_install<O: UnitOps, R: Read>(
    paths: &Paths,
    ops: &mut O,
    expected_len: usize,
    input: R,
    on_detached: &mut dyn FnMut(),
    on_progress: &mut dyn FnMut(&str),
) -> ActionResult {
    run_install_inner(paths, ops, expected_len, input, InstallMode::Full, on_detached, on_progress)
}

/// Runs `install-launcher`, reading a launcher-only `NACB` update package (`launcher/nac-launcher`,
/// optional `launcher/glibc/...`, optional `nac-launcher-setup` ignored on disk) of exact length
/// `expected_len` from `input`. Rejects any `apps/...` entry, never touches `apps/`, `settings/`,
/// or `/etc/windowmanager.conf` (including on rollback), verifies `--version` before touching the
/// live binary, and rolls back to `.nac-launcher.prev` (and `.glibc.old` if present) if the new
/// launcher does not stay running for 45 seconds (> `WatchdogSec=30`).
pub fn run_install_launcher<O: UnitOps, R: Read>(
    paths: &Paths,
    ops: &mut O,
    expected_len: usize,
    input: R,
    on_detached: &mut dyn FnMut(),
    on_progress: &mut dyn FnMut(&str),
) -> ActionResult {
    run_install_inner(
        paths,
        ops,
        expected_len,
        input,
        InstallMode::LauncherOnly,
        on_detached,
        on_progress,
    )
}

fn run_install_inner<O: UnitOps, R: Read>(
    paths: &Paths,
    ops: &mut O,
    expected_len: usize,
    mut input: R,
    mode: InstallMode,
    on_detached: &mut dyn FnMut(),
    on_progress: &mut dyn FnMut(&str),
) -> ActionResult {
    let stage = match preflight_install(paths, ops, expected_len, mode) {
        Ok(s) => s,
        Err(msg) => return ActionResult::fail(paths, ops, msg, Vec::new()),
    };

    let staged = match mode {
        InstallMode::Full => unpack_stream(&mut input, expected_len, &stage),
        InstallMode::LauncherOnly => unpack_launcher_stream(&mut input, expected_len, &stage)
            .map(|has_glibc| bundle::StagedBundle { has_glibc, app_ids: Default::default() }),
    };
    let staged = match staged {
        Ok(s) => s,
        Err(msg) => {
            let _ = fs::remove_dir_all(&stage);
            return ActionResult::fail(paths, ops, msg, Vec::new());
        }
    };

    // Pre-live sanity check: running `--version` before touching live files proves the binary
    // executes and matches the unit's architecture (before D-Bus or Wayland initialization).
    if ops.check_binary_version(&stage.join("launcher/nac-launcher")).is_none() {
        let _ = fs::remove_dir_all(&stage);
        return ActionResult::fail(
            paths,
            ops,
            "The new launcher binary failed its pre-install --version check; nothing was changed."
                .to_owned(),
            Vec::new(),
        );
    }

    // Wait for the unit's browser to finish claiming `BUS_NAME` BEFORE detaching or touching any
    // live files, so Ctrl+C during the wait leaves nothing behind.
    let mut warnings = Vec::new();
    match wait_for_browser_ready(ops, on_progress) {
        BrowserWait::Ready => {}
        BrowserWait::ShuttingDown => {
            let _ = fs::remove_dir_all(&stage);
            return ActionResult::fail(
                paths,
                ops,
                "The unit is shutting down; try again after the next start.".to_owned(),
                warnings,
            );
        }
        BrowserWait::TimedOut => warnings.push(BLACK_PAGE_WARNING.to_owned()),
    }

    // Upload is verified: ignore HUP and finish on the unit even if SSH drops now.
    on_detached();
    on_progress(match mode {
        InstallMode::Full => "Upload complete; installing runtime, apps, and launcher.",
        InstallMode::LauncherOnly => "Package verified; updating launcher.",
    });

    let installed = paths.dropin().is_file();
    if !installed {
        nac_apps::confirm_launcher_update(&paths.launcher_dir());
    }
    let prev_existed = installed && paths.launcher_prev().is_file();
    let had_prev = installed && (prev_existed || paths.launcher_bin().is_file());
    let plan = InstallPlan { mode, installed, had_prev, prev_existed };

    let (wm_changed, dropin_changed) =
        match install_staged(paths, ops, &stage, &staged, plan, &mut warnings) {
            Ok(changed) => changed,
            Err(msg) => {
                let _ = fs::remove_dir_all(&stage);
                if plan.is_full() && !plan.installed {
                    let _ = cleanup_bundled(paths, ops, false);
                }
                return ActionResult::fail(paths, ops, msg, warnings);
            }
        };

    if ops.is_shutting_down() {
        return handle_mid_shutdown(paths, ops, plan.had_prev, warnings);
    }

    on_progress("Starting the launcher.");
    match restart_and_wait(
        ops,
        true,
        dropin_changed,
        plan.stability_secs(),
        "Could not start the launcher",
        on_progress,
    ) {
        WaitOutcome::Stable => {
            nac_apps::confirm_launcher_update(&paths.launcher_dir());
            let ok_msg = match plan.mode {
                InstallMode::Full => "The launcher is installed and running.",
                InstallMode::LauncherOnly => "The launcher is updated and running.",
            };
            ActionResult::ok(paths, ops, ok_msg.to_owned(), wm_changed, warnings)
        }
        WaitOutcome::ShuttingDown => handle_mid_shutdown(paths, ops, plan.had_prev, warnings),
        WaitOutcome::TimedOut(reason) | WaitOutcome::Failed(reason) => {
            rollback_install(paths, ops, plan, warnings, reason, on_progress)
        }
    }
}

/// Applies the already-verified staged bundle to eMMC and the system partition. Returns
/// `(wm_changed, dropin_changed)`. On `Err`, the caller removes `.stage` and, for a first install,
/// cleans up any bundled files placed on eMMC.
fn install_staged<O: UnitOps>(
    paths: &Paths,
    ops: &mut O,
    stage: &Path,
    staged: &bundle::StagedBundle,
    plan: InstallPlan,
    warnings: &mut Vec<String>,
) -> Result<(bool, bool), String> {
    // 1. Back up any previously installed launcher BEFORE swapping glibc so `.nac-launcher.prev`
    //    is always present if a glibc swap or binary commit fails halfway.
    if plan.had_prev && !plan.prev_existed {
        fs::hard_link(paths.launcher_bin(), paths.launcher_prev())
            .map_err(|err| format!("Could not back up the existing launcher [{err}]."))?;
        fsync_dir(&paths.launcher_dir());
    }

    // 2. Exchange glibc (preserving any existing `.glibc.old` from an unconfirmed prior update)
    //    and (for full install) bundled apps FIRST (skipping unchanged folders) so the launcher
    //    sees the new apps on its single restart.
    if staged.has_glibc {
        let stage_glibc = stage.join("launcher/glibc");
        if let Err(err) =
            swap_dir_atomic(&stage_glibc, &paths.glibc_dir(), &paths.glibc_old(), plan.had_prev)
        {
            if !plan.prev_existed {
                let _ = fs::remove_file(paths.launcher_prev());
                fsync_dir(&paths.launcher_dir());
            }
            return Err(format!("Could not update the runtime libraries on storage [{err}]."));
        }
    }

    if plan.is_full() {
        for id in &staged.app_ids {
            let stage_app = stage.join("apps").join(id);
            if let Some(warning) = install_bundled_app(&paths.apps_dir(), &stage_app, id)? {
                warnings.push(warning);
            }
        }

        remove_bundled_apps(&paths.apps_dir(), None, Some(&staged.app_ids), &mut |id| {
            ops.stop_app_service(id);
        })
        .map_err(|err| format!("Could not clean up retired apps on storage [{err}]."))?;
    }

    // 3. Move the new launcher binary into place.
    let staged_launcher = stage.join("launcher/nac-launcher");
    if let Err(err) = commit_binary(&staged_launcher, &paths.launcher_bin()) {
        if plan.had_prev {
            let _ = restore_prev_binary(paths);
        }
        return Err(format!("Could not place the launcher on storage [{err}]."));
    }

    let _ = fs::remove_dir_all(stage);
    fsync_dir(&paths.launcher_dir());

    // 3. Apply system-partition changes in one writable phase.
    //    `install-launcher` never modifies `/etc/windowmanager.conf`.
    let before_files = match sysfiles::read(paths) {
        Ok(f) => f,
        Err(err) => {
            if plan.had_prev {
                let _ = restore_prev_binary(paths);
            }
            return Err(format!("Could not read system files [{err}]."));
        }
    };
    let wanted_files = if plan.is_full() {
        let (w, wm_warning) = sysfiles::wanted(&before_files, Target::Installed);
        if let Some(warn) = wm_warning {
            warnings.push(warn);
        }
        w
    } else {
        sysfiles::SystemFiles {
            dropin: Some(sysfiles::DROPIN_CONTENT.to_vec()),
            window_manager: before_files.window_manager.clone(),
        }
    };
    let wm_changed = before_files.window_manager != wanted_files.window_manager;
    let dropin_changed = before_files.dropin != wanted_files.dropin;

    if let Err(msg) = sysfiles::apply(paths, ops, &before_files, &wanted_files) {
        if plan.had_prev {
            let _ = restore_prev_binary(paths);
            return Err(msg);
        }
        if !plan.is_full() {
            return Err(msg);
        }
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
        return Err(format!("{msg}.{revert_note}"));
    }

    Ok((wm_changed, dropin_changed))
}

/// Runs `uninstall`: works on any firmware, restores system partition first, verifies the original
/// browser comes up and stays running, then removes bundled apps (marked with `.bundled`) and the
/// launcher folder while keeping user-installed apps in `apps/`.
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
            Vec::new(),
        );
    }

    let mut warnings = Vec::new();
    match wait_for_browser_ready(ops, on_progress) {
        BrowserWait::Ready => {}
        BrowserWait::ShuttingDown => {
            return ActionResult::fail(
                paths,
                ops,
                "The unit is shutting down; try again after the next start.".to_owned(),
                warnings,
            );
        }
        BrowserWait::TimedOut => warnings.push(BLACK_PAGE_WARNING.to_owned()),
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
                warnings,
            );
        }
    };
    let (wanted_files, wm_warning) = sysfiles::wanted(&before_files, Target::Original);
    if let Some(w) = wm_warning {
        warnings.push(w);
    }
    let wm_changed = before_files.window_manager != wanted_files.window_manager;
    let dropin_changed = before_files.dropin != wanted_files.dropin;

    if let Err(msg) = sysfiles::apply(paths, ops, &before_files, &wanted_files) {
        let msg = msg.trim_end_matches('.');
        return ActionResult::fail(paths, ops, format!("{msg}. Run uninstall again."), warnings);
    }

    if ops.is_shutting_down() {
        let _ = cleanup_bundled(paths, ops, true);
        return ActionResult::fail(
            paths,
            ops,
            "The original files are back; it will be there after the next restart.".to_owned(),
            warnings,
        );
    }

    on_progress("Starting the original browser.");
    match restart_and_wait(
        ops,
        false,
        dropin_changed,
        PC_STABILITY_SECS,
        "Could not start the original browser",
        on_progress,
    ) {
        WaitOutcome::Stable => {}
        WaitOutcome::ShuttingDown => {
            let _ = cleanup_bundled(paths, ops, true);
            return ActionResult::fail(
                paths,
                ops,
                "The original files are back; it will be there after the next restart.".to_owned(),
                warnings,
            );
        }
        WaitOutcome::TimedOut(reason) => {
            let _ = cleanup_bundled(paths, ops, true);
            return ActionResult::fail(
                paths,
                ops,
                format!(
                    "The original files are back; it will be there after the next restart \
                     [{reason}]."
                ),
                warnings,
            );
        }
        WaitOutcome::Failed(reason) => {
            return ActionResult::fail(
                paths,
                ops,
                format!("The original browser did not come back cleanly [{reason}]."),
                warnings,
            );
        }
    }

    if let Err(err) = cleanup_bundled(paths, ops, true) {
        return ActionResult::fail(
            paths,
            ops,
            format!("Original browser is running, but could not remove launcher files [{err}]."),
            warnings,
        );
    }

    ActionResult::ok(
        paths,
        ops,
        "The original browser is back; your other apps were kept.".to_owned(),
        wm_changed,
        warnings,
    )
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
            let interrupted = has_interrupted_glibc_swap(&paths.launcher_dir());
            let st = if interrupted {
                "incomplete"
            } else {
                match (has_dropin, has_bin) {
                    (true, true) => "installed",
                    (false, false) => "original",
                    (true, false) => "incomplete",
                    (false, true) => "inactive",
                }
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
    if let Some(ver) = ops.check_binary_version(&paths.launcher_bin()) {
        details.push(format!("ver={ver}"));
    }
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

fn cleanup_bundled<O: UnitOps>(
    paths: &Paths,
    ops: &mut O,
    delete_settings: bool,
) -> io::Result<()> {
    let settings = paths.settings_dir();
    remove_bundled_files(
        &paths.emmc_dir,
        &paths.launcher_dir(),
        &paths.apps_dir(),
        delete_settings.then_some(settings.as_path()),
        &mut |id| ops.stop_app_service(id),
    )
}

fn commit_binary(tmp: &Path, dest: &Path) -> io::Result<()> {
    fs::rename(tmp, dest)?;
    if let Some(parent) = dest.parent() {
        fsync_dir(parent);
    }
    Ok(())
}

fn restore_prev_binary(paths: &Paths) -> io::Result<()> {
    if nac_apps::rollback_launcher_update(&paths.launcher_dir())? {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::NotFound, "no previous launcher binary"))
    }
}

enum BrowserWait {
    Ready,
    ShuttingDown,
    TimedOut,
}

/// Waits up to [`BROWSER_READY_WAIT_LIMIT`] for `BUS_NAME` to have an owner before touching live
/// files or restarting `ovip-pi-wb-0-0.service`. Returns immediately with no progress line when
/// `BUS_NAME` is already owned or the service is already in a failed state.
fn wait_for_browser_ready<O: UnitOps>(
    ops: &mut O,
    on_progress: &mut dyn FnMut(&str),
) -> BrowserWait {
    if ops.bus_owner().is_some() || ops.service_state().is_some_and(|s| s.failed) {
        return BrowserWait::Ready;
    }
    on_progress("Waiting for the unit to finish starting.");
    let start_at = ops.elapsed();
    while ops.elapsed().saturating_sub(start_at) < BROWSER_READY_WAIT_LIMIT {
        if ops.is_shutting_down() {
            return BrowserWait::ShuttingDown;
        }
        if ops.bus_owner().is_some() || ops.service_state().is_some_and(|s| s.failed) {
            return BrowserWait::Ready;
        }
        ops.sleep(Duration::from_secs(1));
    }
    if ops.is_shutting_down() {
        BrowserWait::ShuttingDown
    } else if ops.bus_owner().is_some() {
        BrowserWait::Ready
    } else {
        BrowserWait::TimedOut
    }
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
    reload: bool,
    stability_secs: usize,
    start_err_prefix: &str,
    on_progress: &mut dyn FnMut(&str),
) -> WaitOutcome {
    let restart_at_us = ops.monotonic_micros();
    if let Err(err) = ops.restart_service(reload) {
        if ops.is_shutting_down() {
            return WaitOutcome::ShuttingDown;
        }
        return WaitOutcome::Failed(format!("{start_err_prefix} [{err}]"));
    }
    on_progress(if want_launcher {
        "Checking that the launcher stays running."
    } else {
        "Checking that the original browser stays running."
    });
    wait_for_stable(ops, restart_at_us, want_launcher, START_WAIT_LIMIT, stability_secs)
}

/// Waits up to wall-clock `start_limit` for a service instance started at or after `restart_at_us`
/// to claim `BUS_NAME`, match `want_launcher`, and keep the same owner for `stability_secs`.
fn wait_for_stable<O: UnitOps>(
    ops: &mut O,
    restart_at_us: u64,
    want_launcher: bool,
    start_limit: Duration,
    stability_secs: usize,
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
        let diag = match ops.service_state() {
            Some(s) => format!(
                "{} pid={} stamp={} since={} launcher={} bus={:?}",
                s.diag,
                s.main_pid,
                s.start_stamp,
                restart_at_us,
                s.exe_is_launcher,
                ops.bus_owner().map(|b| b.pid)
            ),
            None => "service=unknown".to_owned(),
        };
        return WaitOutcome::TimedOut(format!(
            "did not become ready within {}s [{diag}]",
            start_limit.as_secs()
        ));
    };

    // Stability window: `stability_secs` seconds, ending with a confirmed tick (`misses == 0`).
    // One slow systemctl/D-Bus reply is tolerated; a different owner or a real stopped state fails.
    let mut misses = 0usize;
    let mut tick = 0usize;
    while tick < stability_secs || misses > 0 {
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
    warnings: Vec<String>,
) -> ActionResult {
    if had_prev {
        let msg = if restore_prev_binary(paths).is_ok() {
            "The unit began shutting down during the update; the previous launcher was restored \
             on storage."
        } else {
            "The unit began shutting down during the update, and the previous launcher could not \
             be restored on storage."
        };
        ActionResult::fail(paths, ops, msg.to_owned(), warnings)
    } else {
        ActionResult::fail(
            paths,
            ops,
            "The launcher is installed, but was not checked because the unit is shutting down; \
             ask status after the next start."
                .to_owned(),
            warnings,
        )
    }
}

fn rollback_install<O: UnitOps>(
    paths: &Paths,
    ops: &mut O,
    plan: InstallPlan,
    warnings: Vec<String>,
    reason: String,
    on_progress: &mut dyn FnMut(&str),
) -> ActionResult {
    on_progress("The new launcher did not start cleanly; rolling back.");

    if plan.had_prev && restore_prev_binary(paths).is_ok() {
        match restart_and_wait(
            ops,
            true,
            false,
            PC_STABILITY_SECS,
            "Could not restart previous launcher",
            on_progress,
        ) {
            WaitOutcome::Stable => {
                return ActionResult::fail(
                    paths,
                    ops,
                    format!(
                        "The new launcher failed [{reason}]. The previous launcher is running \
                         again."
                    ),
                    warnings,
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
                    warnings,
                );
            }
            WaitOutcome::TimedOut(_) | WaitOutcome::Failed(_) => {
                // On-car `install-launcher` keeps the restored previous launcher and drop-in on a
                // double failure instead of removing `99-launcher.conf` and falling back to the
                // original browser.
                if !plan.is_full() {
                    return ActionResult::fail(
                        paths,
                        ops,
                        format!(
                            "The new launcher failed [{reason}], and the restored previous \
                             launcher did not start either. The previous launcher was kept; \
                             restart the unit or use nac-launcher-install from a PC."
                        ),
                        warnings,
                    );
                }
            }
        }
    }

    if !plan.is_full() {
        return ActionResult::fail(
            paths,
            ops,
            format!(
                "The new launcher failed [{reason}], and the previous launcher could not be \
                 restored. Use nac-launcher-install from a PC to recover."
            ),
            warnings,
        );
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
                warnings,
            );
        }
    };
    let (orig_files, _) = sysfiles::wanted(&now_files, Target::Original);
    let dropin_changed = now_files.dropin != orig_files.dropin;

    match sysfiles::apply(paths, ops, &now_files, &orig_files) {
        Ok(()) => {
            // For a failed full install, remove bundled apps and launcher/glibc while keeping
            // user settings intact (only `uninstall` deletes settings).
            let _ = cleanup_bundled(paths, ops, false);
            if matches!(
                restart_and_wait(
                    ops,
                    false,
                    dropin_changed,
                    PC_STABILITY_SECS,
                    "Could not start original browser",
                    on_progress,
                ),
                WaitOutcome::Stable
            ) {
                ActionResult::fail(
                    paths,
                    ops,
                    format!(
                        "The launcher failed [{reason}]. The original browser is running again."
                    ),
                    warnings,
                )
            } else {
                ActionResult::fail(
                    paths,
                    ops,
                    format!(
                        "The launcher failed [{reason}]. The original files are back; the \
                         original browser will be there after the next restart."
                    ),
                    warnings,
                )
            }
        }
        Err(rb_err) => ActionResult::fail(
            paths,
            ops,
            format!("The launcher failed [{reason}], and rollback also failed [{rb_err}]."),
            warnings,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bundle::{BUNDLED_MARKER, classify_storage_err, encode_bundle};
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

    fn app_toml(id: &str, version: &str, program: &str) -> String {
        format!(
            "id = \"{id}\"\nversion = \"{version}\"\nname = \"{id}\"\nprogram = \"{program}\"\n\
             kind = \"task\"\n"
        )
    }

    fn simple_bundle(launcher: &[u8]) -> Vec<u8> {
        let toml = app_toml("start-stop-stopper", "0.1.0", "start-stop-stopper");
        encode_bundle(&[
            ("launcher/nac-launcher", 0o755, launcher),
            ("launcher/glibc/ld-linux.so.3", 0o755, b"ld-v1"),
            ("launcher/glibc/libc.so.6", 0o644, b"libc-v1"),
            ("apps/start-stop-stopper/app.toml", 0o644, toml.as_bytes()),
            ("apps/start-stop-stopper/start-stop-stopper", 0o755, b"sss-v1"),
        ])
    }

    type RemountHook = Box<dyn FnMut(MountMode, &Paths)>;

    struct FakeUnit {
        paths: Paths,
        root_mode: MountMode,
        free_bytes: u64,
        version: Option<String>,
        fail_staged_version: bool,
        fail_ro: bool,
        fail_rw_calls: usize,
        rw_calls: usize,
        shutting_down: bool,
        shutdown_after_ticks: Option<usize>,
        ticks: usize,
        clock: Duration,
        mono_us: u64,
        remount_calls: Vec<MountMode>,
        reload_calls: usize,
        stopped_apps: Vec<String>,
        svc: ServiceState,
        pending_svc: Option<(usize, ServiceState)>,
        old_stays_active_ticks: usize,
        next_pid: u32,
        fail_next_launcher: bool,
        fail_next_restart_timeout: bool,
        hang_original: bool,
        svc_none_once: bool,
        svc_always_none: bool,
        bus_always_none: bool,
        bus_none_until_secs: u64,
        crash_loop: bool,
        die_after_secs: Option<usize>,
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
                free_bytes: 256 * 1024 * 1024,
                version: Some("0.1.0+abc1234".to_owned()),
                fail_staged_version: false,
                fail_ro: false,
                fail_rw_calls: 0,
                rw_calls: 0,
                shutting_down: false,
                shutdown_after_ticks: None,
                ticks: 0,
                clock: Duration::ZERO,
                mono_us: 1_000_000,
                remount_calls: Vec::new(),
                reload_calls: 0,
                stopped_apps: Vec::new(),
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
                fail_next_restart_timeout: false,
                hang_original: false,
                svc_none_once: false,
                svc_always_none: false,
                bus_always_none: false,
                bus_none_until_secs: 0,
                crash_loop: false,
                die_after_secs: None,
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
        fn emmc_free_bytes(&self) -> io::Result<u64> {
            // Simulate `.stage` consuming space if it wasn't cleaned before the check.
            let penalty = if self.paths.stage_dir().exists() { 200 * 1024 * 1024 } else { 0 };
            Ok(self.free_bytes.saturating_sub(penalty))
        }
        fn check_binary_version(&self, bin: &Path) -> Option<String> {
            if !bin.is_file() {
                return None;
            }
            if self.fail_staged_version && bin.starts_with(self.paths.stage_dir()) {
                return None;
            }
            self.version.clone()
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
        fn restart_service(&mut self, reload: bool) -> io::Result<()> {
            if reload {
                self.reload_calls += 1;
            }
            if self.fail_next_restart_timeout {
                self.fail_next_restart_timeout = false;
                return Err(io::Error::new(io::ErrorKind::TimedOut, "systemctl timed out"));
            }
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
        fn stop_app_service(&mut self, app_id: &str) {
            self.stopped_apps.push(app_id.to_owned());
        }
        fn service_state(&self) -> Option<ServiceState> {
            if self.svc_always_none || (self.svc_none_once && self.ticks == 1) {
                return None;
            }
            Some(self.svc.clone())
        }
        fn bus_owner(&self) -> Option<BusOwner> {
            if self.bus_always_none
                || !self.svc.active
                || self.svc.main_pid == 0
                || self.clock < Duration::from_secs(self.bus_none_until_secs)
            {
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
            if let Some(n) = self.die_after_secs
                && self.svc.exe_is_launcher
                && self.svc.active
                && self.ticks >= n
            {
                self.die_after_secs = None;
                self.svc.active = false;
                self.svc.failed = true;
                self.svc.diag = format!("ActiveState=failed Result=watchdog after {n}s");
            }
            if let Some(n) = self.shutdown_after_ticks
                && self.ticks >= n
            {
                self.shutting_down = true;
            }
        }
    }

    #[test]
    fn install_and_uninstall_on_read_only_root_preserves_third_party_apps() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        // Pre-existing third-party app without `.bundled` + its settings.
        let custom_dir = paths.apps_dir().join("custom-app-0.1.0.app");
        fs::create_dir_all(&custom_dir).unwrap();
        fs::write(custom_dir.join("app.toml"), app_toml("custom-app", "0.1.0", "custom")).unwrap();
        fs::write(custom_dir.join("custom"), b"bin").unwrap();
        fs::create_dir_all(paths.settings_dir()).unwrap();
        fs::write(paths.settings_dir().join("custom-app.toml"), b"k = 1\n").unwrap();

        let b = simple_bundle(b"launcher-v1");
        let res = run_install(&paths, &mut unit, b.len(), &b[..], &mut || {}, &mut |_| {});
        assert!(res.ok, "{res:?}");
        assert!(res.wm_changed);
        assert!(!is_still_writable(&paths, &unit));
        assert_eq!(unit.root_mode, MountMode::Ro);
        assert_eq!(unit.remount_calls, vec![MountMode::Rw, MountMode::Ro]);
        assert_eq!(fs::read(paths.wm_conf()).unwrap(), SWAPPED_WM);
        assert_eq!(fs::read(paths.dropin()).unwrap(), sysfiles::DROPIN_CONTENT);
        assert!(paths.glibc_dir().join("ld-linux.so.3").is_file());
        let sss_app = paths.apps_dir().join("start-stop-stopper-0.1.0.app");
        assert!(sss_app.join(BUNDLED_MARKER).is_file());

        // Simulate runtime settings written by the launcher and bundled app.
        fs::write(paths.settings_dir().join("start-stop-stopper.toml"), b"on = true\n").unwrap();
        fs::write(paths.settings_dir().join("launcher.toml"), b"safe = false\n").unwrap();

        let st = collect_status(&paths, &unit);
        assert_eq!(st.state, "installed");
        assert_eq!(st.running, RunningState::Yes);
        assert_eq!(st.wm, "swapped");
        assert!(st.detail.contains("ver=0.1.0+abc1234"), "{}", st.detail);

        let ures = run_uninstall(&paths, &mut unit, &mut || {}, &mut |_| {});
        assert!(ures.ok, "{ures:?}");
        assert!(ures.wm_changed);
        assert_eq!(unit.root_mode, MountMode::Ro);
        assert_eq!(fs::read(paths.wm_conf()).unwrap(), STOCK_WM);
        assert!(!paths.dropin().exists());
        assert!(!paths.launcher_dir().exists());
        assert!(!sss_app.exists(), "bundled app must be removed");
        assert!(!paths.settings_dir().join("start-stop-stopper.toml").exists());
        assert!(!paths.settings_dir().join("launcher.toml").exists());
        assert!(custom_dir.is_dir(), "third-party app must stay");
        assert!(paths.settings_dir().join("custom-app.toml").is_file());
        assert_eq!(unit.stopped_apps, vec!["start-stop-stopper"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn leftover_stage_is_deleted_before_space_check() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        unit.free_bytes = 200 * 1024 * 1024 + 40 * 1024 * 1024;
        let paths = unit.paths.clone();
        fs::create_dir_all(paths.stage_dir()).unwrap();
        fs::write(paths.stage_dir().join("leftover"), b"old").unwrap();

        let b = simple_bundle(b"launcher-v1");
        let res = run_install(&paths, &mut unit, b.len(), &b[..], &mut || {}, &mut |_| {});
        assert!(res.ok, "leftover .stage must be removed before free-space check: {res:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn insufficient_emmc_space_refuses_before_writing_anything() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        unit.free_bytes = 4 * 1024 * 1024;
        let paths = unit.paths.clone();
        let b = simple_bundle(b"launcher-v1");

        let res = run_install(&paths, &mut unit, b.len(), &b[..], &mut || {}, &mut |_| {});
        assert!(!res.ok);
        assert!(res.message.contains("Not enough free space"), "{}", res.message);
        assert!(unit.remount_calls.is_empty());
        assert!(!paths.launcher_dir().exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn colliding_third_party_app_is_left_untouched_with_warning_and_retired_bundled_app_removed() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();

        let toml_a1 = app_toml("app-a", "0.1.0", "bin-a");
        let toml_b1 = app_toml("app-b", "0.1.0", "bin-b");
        let b1 = encode_bundle(&[
            ("launcher/nac-launcher", 0o755, b"launcher-v1"),
            ("apps/app-a/app.toml", 0o644, toml_a1.as_bytes()),
            ("apps/app-a/bin-a", 0o755, b"a1"),
            ("apps/app-b/app.toml", 0o644, toml_b1.as_bytes()),
            ("apps/app-b/bin-b", 0o755, b"b1"),
        ]);
        assert!(run_install(&paths, &mut unit, b1.len(), &b1[..], &mut || {}, &mut |_| {}).ok);

        // User also has a third-party folder `app-c` without `.bundled`, plus a copied folder
        // `app-copy` whose `.bundled` still says `app-a`.
        let user_c = paths.apps_dir().join("app-c-0.1.0.app");
        fs::create_dir_all(&user_c).unwrap();
        fs::write(user_c.join("app.toml"), app_toml("app-c", "0.1.0", "bin-c")).unwrap();
        fs::write(user_c.join("bin-c"), b"user-c").unwrap();

        let app_copy = paths.apps_dir().join("app-copy-0.1.0.app");
        fs::create_dir_all(&app_copy).unwrap();
        fs::write(app_copy.join("app.toml"), app_toml("app-copy", "0.1.0", "bin-copy")).unwrap();
        fs::write(app_copy.join("bin-copy"), b"copy").unwrap();
        fs::write(app_copy.join(BUNDLED_MARKER), b"app-a\n").unwrap();

        // Update bundle removes `app-b`, updates `app-a` to 0.2.0, and includes `app-c`.
        let toml_a2 = app_toml("app-a", "0.2.0", "bin-a");
        let toml_c2 = app_toml("app-c", "0.2.0", "bin-c");
        let b2 = encode_bundle(&[
            ("launcher/nac-launcher", 0o755, b"launcher-v2"),
            ("apps/app-a/app.toml", 0o644, toml_a2.as_bytes()),
            ("apps/app-a/bin-a", 0o755, b"a2"),
            ("apps/app-c/app.toml", 0o644, toml_c2.as_bytes()),
            ("apps/app-c/bin-c", 0o755, b"bundled-c"),
        ]);
        let res = run_install(&paths, &mut unit, b2.len(), &b2[..], &mut || {}, &mut |_| {});
        assert!(res.ok, "{res:?}");
        assert!(
            !paths.apps_dir().join("app-b-0.1.0.app").exists(),
            "retired bundled app must be removed"
        );
        assert_eq!(unit.stopped_apps, vec!["app-b"]);
        assert!(app_copy.is_dir(), "copied folder with mismatched id must stay");
        assert!(paths.apps_dir().join("app-a-0.2.0.app").is_dir());
        assert!(paths.apps_dir().join("app-a-0.1.0.bak").is_dir(), "previous version becomes .bak");
        assert_eq!(
            fs::read(user_c.join("bin-c")).unwrap(),
            b"user-c",
            "user-owned app-c must not be overwritten"
        );
        assert!(res.warnings.iter().any(|w| w.contains("app-c")), "{:?}", res.warnings);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn interrupted_dir_swap_reports_incomplete_and_recovers_on_install() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        let b = simple_bundle(b"launcher-v1");
        assert!(run_install(&paths, &mut unit, b.len(), &b[..], &mut || {}, &mut |_| {}).ok);

        // Simulate power cut between `rename(glibc, .glibc.old)` and `rename(.stage/glibc, glibc)`.
        fs::rename(paths.glibc_dir(), paths.glibc_old()).unwrap();
        let st = collect_status(&paths, &unit);
        assert_eq!(st.state, "incomplete");

        let res = run_install(&paths, &mut unit, b.len(), &b[..], &mut || {}, &mut |_| {});
        assert!(res.ok, "{res:?}");
        assert!(paths.glibc_dir().join("ld-linux.so.3").is_file());
        assert!(!paths.glibc_old().exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn second_install_is_idempotent_without_remount() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        let b1 = simple_bundle(b"launcher-v1");
        let b2 = simple_bundle(b"launcher-v2");

        assert!(run_install(&paths, &mut unit, b1.len(), &b1[..], &mut || {}, &mut |_| {}).ok);
        assert_eq!(unit.reload_calls, 1, "first install must reload systemd once");
        unit.remount_calls.clear();
        unit.reload_calls = 0;

        let res = run_install(&paths, &mut unit, b2.len(), &b2[..], &mut || {}, &mut |_| {});
        assert!(res.ok, "{res:?}");
        assert!(!res.wm_changed);
        assert!(unit.remount_calls.is_empty(), "should not remount `/` on update");
        assert_eq!(unit.reload_calls, 0, "update with unchanged drop-in must skip daemon-reload");
        assert_eq!(fs::read(paths.launcher_bin()).unwrap(), b"launcher-v2");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_read_only_remount_still_starts_launcher_and_reports_restart_hint() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        unit.fail_ro = true;
        let paths = unit.paths.clone();
        let b = simple_bundle(b"launcher-v1");

        let res = run_install(&paths, &mut unit, b.len(), &b[..], &mut || {}, &mut |_| {});
        assert!(res.ok, "{res:?}");
        assert!(is_still_writable(&paths, &unit));
        assert!(res.message.contains("Switch the ignition off"), "{}", res.message);
        assert!(unit.svc.active && unit.svc.exe_is_launcher);

        unit.fail_ro = false;
        let res2 = run_install(&paths, &mut unit, b.len(), &b[..], &mut || {}, &mut |_| {});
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
        let b = simple_bundle(b"launcher-v1");

        let res = run_install(&paths, &mut unit, b.len(), &b[..], &mut || {}, &mut |_| {});
        assert!(!res.ok);
        assert!(unit.remount_calls.is_empty(), "must not remount if marker write failed");
        assert_eq!(unit.root_mode, MountMode::Ro);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn second_file_staging_failure_leaves_first_file_untouched() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        fs::create_dir_all(paths.dropin_tmp()).unwrap();
        let b = simple_bundle(b"launcher-v1");

        let res = run_install(&paths, &mut unit, b.len(), &b[..], &mut || {}, &mut |_| {});
        assert!(!res.ok);
        assert_eq!(fs::read(paths.wm_conf()).unwrap(), STOCK_WM, "first file must stay untouched");
        assert!(!paths.dropin().exists());
        assert!(!paths.wm_tmp().exists());
        assert!(!paths.launcher_dir().exists(), "failed first install must clean up launcher/");
        assert!(
            !paths.apps_dir().join("start-stop-stopper-0.1.0.app").exists(),
            "failed first install must clean up bundled apps"
        );
        assert_eq!(unit.root_mode, MountMode::Ro);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn second_rename_failure_reverts_first_file_through_run_install() {
        let b = simple_bundle(b"launcher-v1");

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
        let res = run_install(&paths, &mut unit, b.len(), &b[..], &mut || {}, &mut |_| {});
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
        let res2 = run_install(&paths2, &mut unit2, b.len(), &b[..], &mut || {}, &mut |_| {});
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
        let res3 = run_install(&paths3, &mut unit3, b.len(), &b[..], &mut || {}, &mut |_| {});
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
        fs::write(paths.launcher_prev(), b"old-launcher-v1").unwrap();
        unit.fail_next_launcher = true;

        let b = simple_bundle(b"broken-launcher");
        let res = run_install(&paths, &mut unit, b.len(), &b[..], &mut || {}, &mut |_| {});
        assert!(!res.ok);
        assert!(res.message.contains("original browser is running again"), "{}", res.message);
        assert!(!paths.dropin().exists());
        assert!(!paths.launcher_dir().exists());
        assert!(!paths.apps_dir().join("start-stop-stopper-0.1.0.app").exists());
        assert_eq!(fs::read(paths.wm_conf()).unwrap(), STOCK_WM);
        assert_eq!(unit.root_mode, MountMode::Ro);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_waits_for_new_timestamp_while_old_launcher_is_still_stopping() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        let b1 = simple_bundle(b"launcher-v1");
        let b2 = simple_bundle(b"launcher-v2-broken");

        assert!(run_install(&paths, &mut unit, b1.len(), &b1[..], &mut || {}, &mut |_| {}).ok);
        unit.old_stays_active_ticks = 4;
        unit.fail_next_launcher = true;

        let res = run_install(&paths, &mut unit, b2.len(), &b2[..], &mut || {}, &mut |_| {});
        assert!(!res.ok, "broken v2 must not pass while old v1 is still stopping: {res:?}");
        assert!(res.message.contains("previous launcher is running again"), "{}", res.message);
        assert_eq!(fs::read(paths.launcher_bin()).unwrap(), b"launcher-v1");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn interrupted_upload_leaves_existing_setup_untouched() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        let b = simple_bundle(b"launcher-v1");
        let partial = &b[..b.len() / 2];

        let res = run_install(&paths, &mut unit, b.len(), partial, &mut || {}, &mut |_| {});
        assert!(!res.ok);
        assert!(res.message.contains("interrupted"), "{}", res.message);
        assert!(unit.remount_calls.is_empty());
        assert!(!paths.stage_dir().exists());
        assert_eq!(fs::read(paths.wm_conf()).unwrap(), STOCK_WM);

        let full_msg = classify_storage_err("write", &io::Error::from(io::ErrorKind::StorageFull));
        assert!(full_msg.contains("storage is full"), "{full_msg}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rollback_from_incomplete_state_removes_dropin_and_restores_original() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        fs::write(paths.dropin(), sysfiles::DROPIN_CONTENT).unwrap();
        fs::write(paths.wm_conf(), SWAPPED_WM).unwrap();
        unit.fail_next_launcher = true;

        let b = simple_bundle(b"broken-launcher");
        let res = run_install(&paths, &mut unit, b.len(), &b[..], &mut || {}, &mut |_| {});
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
        let b1 = simple_bundle(b"launcher-good");
        let b3 = simple_bundle(b"launcher-broken");

        assert!(run_install(&paths, &mut unit, b1.len(), &b1[..], &mut || {}, &mut |_| {}).ok);
        fs::write(paths.launcher_prev(), b"launcher-good").unwrap();
        fs::write(paths.launcher_bin(), b"launcher-unchecked").unwrap();

        unit.fail_next_launcher = true;
        let res = run_install(&paths, &mut unit, b3.len(), &b3[..], &mut || {}, &mut |_| {});
        assert!(!res.ok);
        assert!(res.message.contains("previous launcher is running again"), "{}", res.message);
        assert_eq!(fs::read(paths.launcher_bin()).unwrap(), b"launcher-good");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unanswered_systemctl_show_does_not_roll_back_healthy_launcher() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        unit.svc_none_once = true;
        let paths = unit.paths.clone();
        let b = simple_bundle(b"launcher-v1");

        let res = run_install(&paths, &mut unit, b.len(), &b[..], &mut || {}, &mut |_| {});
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
        let b1 = simple_bundle(b"launcher-v1-good");
        let b2 = simple_bundle(b"launcher-v2-broken");

        assert!(run_install(&paths, &mut unit, b1.len(), &b1[..], &mut || {}, &mut |_| {}).ok);
        unit.remount_calls.clear();
        unit.reload_calls = 0;
        unit.fail_next_launcher = true;

        let res = run_install(&paths, &mut unit, b2.len(), &b2[..], &mut || {}, &mut |_| {});
        assert!(!res.ok);
        assert!(res.message.contains("previous launcher is running again"), "{}", res.message);
        assert_eq!(fs::read(paths.launcher_bin()).unwrap(), b"launcher-v1-good");
        assert!(!paths.launcher_prev().exists());
        assert!(unit.remount_calls.is_empty(), "update rollback stayed on eMMC only");
        assert_eq!(unit.reload_calls, 0, "update rollback must skip daemon-reload");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn systemctl_timeout_during_update_restores_previous_launcher_cleanly() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        let b1 = simple_bundle(b"launcher-v1-good");
        let b2 = simple_bundle(b"launcher-v2");

        assert!(run_install(&paths, &mut unit, b1.len(), &b1[..], &mut || {}, &mut |_| {}).ok);
        unit.remount_calls.clear();
        unit.reload_calls = 0;
        unit.fail_next_restart_timeout = true;

        let res = run_install(&paths, &mut unit, b2.len(), &b2[..], &mut || {}, &mut |_| {});
        assert!(!res.ok);
        assert!(res.message.contains("systemctl timed out"), "{}", res.message);
        assert!(res.message.contains("previous launcher is running again"), "{}", res.message);
        assert_eq!(fs::read(paths.launcher_bin()).unwrap(), b"launcher-v1-good");
        assert!(unit.remount_calls.is_empty());
        assert_eq!(unit.reload_calls, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_update_where_both_starts_fail_preserves_settings() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        let b1 = simple_bundle(b"launcher-v1");
        let b2 = simple_bundle(b"launcher-v2");

        assert!(run_install(&paths, &mut unit, b1.len(), &b1[..], &mut || {}, &mut |_| {}).ok);
        let launcher_toml = paths.settings_dir().join("launcher.toml");
        let app_toml_settings = paths.settings_dir().join("start-stop-stopper.toml");
        fs::write(&launcher_toml, b"[autostart]\nstart-stop-stopper = true\n").unwrap();
        fs::write(&app_toml_settings, b"enabled = true\n").unwrap();

        // Both the new launcher start and the previous launcher restart fail -> rolls back to
        // original browser, but must NEVER delete the owner's settings.
        unit.crash_loop = true;
        let res = run_install(&paths, &mut unit, b2.len(), &b2[..], &mut || {}, &mut |_| {});
        assert!(!res.ok);
        assert!(res.message.contains("original browser is running again"), "{}", res.message);
        assert!(launcher_toml.is_file(), "launcher.toml must survive a failed update");
        assert!(app_toml_settings.is_file(), "app settings must survive a failed update");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_launcher_updates_launcher_and_glibc_only_and_rejects_apps_and_bad_version() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        let b1 = simple_bundle(b"launcher-v1");
        assert!(run_install(&paths, &mut unit, b1.len(), &b1[..], &mut || {}, &mut |_| {}).ok);
        unit.remount_calls.clear();
        unit.reload_calls = 0;

        // 1. Rejects any `apps/...` entry before touching live files.
        let with_app = simple_bundle(b"launcher-v2");
        let bad_res = run_install_launcher(
            &paths,
            &mut unit,
            with_app.len(),
            &with_app[..],
            &mut || {},
            &mut |_| {},
        );
        assert!(!bad_res.ok);
        assert!(bad_res.message.contains("unexpected top-level"), "{}", bad_res.message);
        assert_eq!(fs::read(paths.launcher_bin()).unwrap(), b"launcher-v1");

        // 2. Rejects a staged binary failing `--version` before touching live binary or glibc.
        let pkg = encode_bundle(&[
            ("nac-launcher-setup", 0o755, b"setup-v2"),
            ("launcher/nac-launcher", 0o755, b"launcher-v2"),
            ("launcher/glibc/ld-linux.so.3", 0o755, b"ld-v2"),
        ]);
        unit.fail_staged_version = true;
        let ver_res =
            run_install_launcher(&paths, &mut unit, pkg.len(), &pkg[..], &mut || {}, &mut |_| {});
        assert!(!ver_res.ok);
        assert!(ver_res.message.contains("--version"), "{}", ver_res.message);
        assert_eq!(fs::read(paths.launcher_bin()).unwrap(), b"launcher-v1");
        assert_eq!(fs::read(paths.glibc_dir().join("ld-linux.so.3")).unwrap(), b"ld-v1");

        // 3. Succeeds when valid: updates launcher + glibc, skips daemon-reload and `/`, keeps apps.
        unit.fail_staged_version = false;
        let ok_res =
            run_install_launcher(&paths, &mut unit, pkg.len(), &pkg[..], &mut || {}, &mut |_| {});
        assert!(ok_res.ok, "{ok_res:?}");
        assert!(!ok_res.wm_changed);
        assert!(unit.remount_calls.is_empty());
        assert_eq!(unit.reload_calls, 0);
        assert_eq!(fs::read(paths.launcher_bin()).unwrap(), b"launcher-v2");
        assert_eq!(fs::read(paths.glibc_dir().join("ld-linux.so.3")).unwrap(), b"ld-v2");
        assert!(!paths.launcher_dir().join("nac-launcher-setup").exists());
        assert!(paths.apps_dir().join("start-stop-stopper-0.1.0.app").is_dir());

        // 4. Double failure during `install-launcher` keeps the restored previous launcher and
        //    drop-in WITHOUT touching `apps/`, `settings/`, or `windowmanager.conf`.
        let launcher_toml = paths.settings_dir().join("launcher.toml");
        fs::write(&launcher_toml, b"[autostart]\n").unwrap();
        unit.crash_loop = true;
        let pkg3 = encode_bundle(&[("launcher/nac-launcher", 0o755, b"launcher-v3-crash")]);
        let dbl_res =
            run_install_launcher(&paths, &mut unit, pkg3.len(), &pkg3[..], &mut || {}, &mut |_| {});
        assert!(!dbl_res.ok);
        assert!(dbl_res.message.contains("previous launcher was kept"), "{}", dbl_res.message);
        assert!(paths.dropin().is_file(), "drop-in kept on double failure");
        assert_eq!(fs::read(paths.launcher_bin()).unwrap(), b"launcher-v2");
        assert_eq!(fs::read(paths.wm_conf()).unwrap(), SWAPPED_WM, "windowmanager.conf untouched");
        assert!(
            paths.apps_dir().join("start-stop-stopper-0.1.0.app").is_dir(),
            "bundled apps untouched by install-launcher rollback"
        );
        assert!(launcher_toml.is_file(), "settings untouched by install-launcher rollback");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn crash_loop_on_first_install_rolls_back_and_cleans_bundled_apps() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        unit.crash_loop = true;
        let paths = unit.paths.clone();
        let user_app = paths.apps_dir().join("user-app-0.1.0.app");
        fs::create_dir_all(&user_app).unwrap();
        let b = simple_bundle(b"launcher-crashloop");

        let res = run_install(&paths, &mut unit, b.len(), &b[..], &mut || {}, &mut |_| {});
        assert!(!res.ok);
        assert!(res.message.contains("crash loop"), "{}", res.message);
        assert!(res.message.contains("original browser is running again"), "{}", res.message);
        assert!(!paths.dropin().exists());
        assert!(
            !paths.launcher_dir().exists(),
            "first-install rollback must remove launcher/glibc"
        );
        assert!(
            !paths.apps_dir().join("start-stop-stopper-0.1.0.app").exists(),
            "must remove bundled app"
        );
        assert!(user_app.is_dir(), "must keep user app");
        assert_eq!(fs::read(paths.wm_conf()).unwrap(), STOCK_WM);
        assert_eq!(unit.root_mode, MountMode::Ro);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shutdown_during_first_install_skips_second_writable_phase() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        unit.shutdown_after_ticks = Some(1);
        let paths = unit.paths.clone();
        let b = simple_bundle(b"launcher-v1");

        let res = run_install(&paths, &mut unit, b.len(), &b[..], &mut || {}, &mut |_| {});
        assert!(!res.ok);
        assert!(res.message.contains("not checked"), "{}", res.message);
        assert!(res.message.contains("status"), "{}", res.message);
        assert_eq!(unit.remount_calls, vec![MountMode::Rw, MountMode::Ro]);
        assert!(paths.dropin().exists());
        assert_eq!(unit.root_mode, MountMode::Ro);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shutdown_during_update_restores_previous_launcher_on_emmc_only() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        let b1 = simple_bundle(b"launcher-v1");
        let b2 = simple_bundle(b"launcher-v2");

        assert!(run_install(&paths, &mut unit, b1.len(), &b1[..], &mut || {}, &mut |_| {}).ok);
        unit.remount_calls.clear();
        unit.shutdown_after_ticks = Some(1);

        let res = run_install(&paths, &mut unit, b2.len(), &b2[..], &mut || {}, &mut |_| {});
        assert!(!res.ok);
        assert!(res.message.contains("previous launcher was restored"), "{}", res.message);
        assert_eq!(fs::read(paths.launcher_bin()).unwrap(), b"launcher-v1");
        assert!(unit.remount_calls.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn uninstall_leaves_unexpected_windowmanager_conf_untouched_with_warning() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        let b = simple_bundle(b"launcher-v1");
        assert!(run_install(&paths, &mut unit, b.len(), &b[..], &mut || {}, &mut |_| {}).ok);

        let custom = b"NAV /tmp/a /tmp/b 3 200 190\nCUSTOM 9 9 9\n";
        fs::write(paths.wm_conf(), custom).unwrap();

        let res = run_uninstall(&paths, &mut unit, &mut || {}, &mut |_| {});
        assert!(res.ok, "{res:?}");
        assert!(!res.wm_changed);
        assert!(res.warnings.iter().any(|w| w.contains("windowmanager.conf")));
        assert_eq!(fs::read(paths.wm_conf()).unwrap(), custom);
        assert!(!paths.dropin().exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn uninstall_works_on_another_firmware() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        let b = simple_bundle(b"launcher-v1");
        assert!(run_install(&paths, &mut unit, b.len(), &b[..], &mut || {}, &mut |_| {}).ok);

        fs::write(paths.os_release(), "NAME=\"NAC\"\nVERSION_ID=\"NAC_SOC_SYS_21.08.99.99_NAC\"\n")
            .unwrap();
        let ires = run_install(&paths, &mut unit, b.len(), &b[..], &mut || {}, &mut |_| {});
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
        let b = simple_bundle(b"launcher-v1");
        assert!(run_install(&paths, &mut unit, b.len(), &b[..], &mut || {}, &mut |_| {}).ok);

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

    #[test]
    fn install_launcher_rolls_back_on_crash_at_10s() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        let b1 = simple_bundle(b"launcher-v1");
        assert!(run_install(&paths, &mut unit, b1.len(), &b1[..], &mut || {}, &mut |_| {}).ok);
        unit.remount_calls.clear();

        let pkg = encode_bundle(&[
            ("launcher/nac-launcher", 0o755, b"launcher-v2-crash10"),
            ("launcher/glibc/ld-linux.so.3", 0o755, b"ld-v2"),
            ("launcher/glibc/libc.so.6", 0o644, b"libc-v2"),
        ]);
        unit.die_after_secs = Some(10);
        let res =
            run_install_launcher(&paths, &mut unit, pkg.len(), &pkg[..], &mut || {}, &mut |_| {});
        assert!(!res.ok);
        assert!(res.message.contains("previous launcher is running again"), "{}", res.message);
        assert_eq!(fs::read(paths.launcher_bin()).unwrap(), b"launcher-v1");
        assert_eq!(fs::read(paths.glibc_dir().join("ld-linux.so.3")).unwrap(), b"ld-v1");
        assert!(!paths.launcher_prev().exists());
        assert!(!paths.glibc_old().exists());
        assert!(unit.remount_calls.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_launcher_rolls_back_on_watchdog_kill_at_30s() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        let b1 = simple_bundle(b"launcher-v1");
        assert!(run_install(&paths, &mut unit, b1.len(), &b1[..], &mut || {}, &mut |_| {}).ok);

        let pkg = encode_bundle(&[
            ("launcher/nac-launcher", 0o755, b"launcher-v2-watchdog30"),
            ("launcher/glibc/ld-linux.so.3", 0o755, b"ld-v2"),
            ("launcher/glibc/libc.so.6", 0o644, b"libc-v2"),
        ]);
        unit.die_after_secs = Some(30);
        let res =
            run_install_launcher(&paths, &mut unit, pkg.len(), &pkg[..], &mut || {}, &mut |_| {});
        assert!(!res.ok);
        assert!(res.message.contains("previous launcher is running again"), "{}", res.message);
        assert_eq!(fs::read(paths.launcher_bin()).unwrap(), b"launcher-v1");
        assert_eq!(fs::read(paths.glibc_dir().join("ld-linux.so.3")).unwrap(), b"ld-v1");
        assert!(!paths.glibc_old().exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_launcher_double_failure_keeps_restored_launcher_and_dropin() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        let b1 = simple_bundle(b"launcher-v1");
        assert!(run_install(&paths, &mut unit, b1.len(), &b1[..], &mut || {}, &mut |_| {}).ok);
        unit.remount_calls.clear();

        let pkg = encode_bundle(&[("launcher/nac-launcher", 0o755, b"launcher-v2-bad")]);
        // Fail both the new launcher and the restored previous launcher.
        unit.fail_next_launcher = true;
        unit.crash_loop = true;
        let res =
            run_install_launcher(&paths, &mut unit, pkg.len(), &pkg[..], &mut || {}, &mut |_| {});
        assert!(!res.ok);
        assert!(res.message.contains("previous launcher was kept"), "{}", res.message);
        assert!(paths.dropin().is_file(), "drop-in must stay after double failure in car");
        assert_eq!(fs::read(paths.launcher_bin()).unwrap(), b"launcher-v1");
        assert!(unit.remount_calls.is_empty(), "must not remount / on double failure");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unconfirmed_second_update_preserves_confirmed_prev_and_glibc_old() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        let b1 = simple_bundle(b"launcher-v1");
        assert!(run_install(&paths, &mut unit, b1.len(), &b1[..], &mut || {}, &mut |_| {}).ok);

        // Simulate a power cut during update v1 -> v2: v2 is live, v1 is in `.nac-launcher.prev`
        // and `.glibc.old`.
        fs::write(paths.launcher_prev(), b"launcher-v1").unwrap();
        fs::write(paths.launcher_bin(), b"launcher-v2-unconfirmed").unwrap();
        fs::create_dir_all(paths.glibc_old()).unwrap();
        fs::write(paths.glibc_old().join("ld-linux.so.3"), b"ld-v1").unwrap();
        fs::write(paths.glibc_dir().join("ld-linux.so.3"), b"ld-v2-unconfirmed").unwrap();

        // Now a third update v3 fails at 10 s: rollback MUST restore confirmed v1 (both binary and
        // glibc), NOT unconfirmed v2.
        let pkg3 = encode_bundle(&[
            ("launcher/nac-launcher", 0o755, b"launcher-v3-bad"),
            ("launcher/glibc/ld-linux.so.3", 0o755, b"ld-v3"),
        ]);
        unit.die_after_secs = Some(10);
        let res =
            run_install_launcher(&paths, &mut unit, pkg3.len(), &pkg3[..], &mut || {}, &mut |_| {});
        assert!(!res.ok);
        assert!(res.message.contains("previous launcher is running again"), "{}", res.message);
        assert_eq!(fs::read(paths.launcher_bin()).unwrap(), b"launcher-v1");
        assert_eq!(fs::read(paths.glibc_dir().join("ld-linux.so.3")).unwrap(), b"ld-v1");
        assert!(!paths.launcher_prev().exists());
        assert!(!paths.glibc_old().exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_launcher_refuses_unit_without_installed_launcher() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        let pkg = encode_bundle(&[("launcher/nac-launcher", 0o755, b"launcher-v1")]);

        // Neither drop-in nor binary exists.
        let res =
            run_install_launcher(&paths, &mut unit, pkg.len(), &pkg[..], &mut || {}, &mut |_| {});
        assert!(!res.ok);
        assert!(res.message.contains("not installed"), "{}", res.message);
        assert!(!paths.dropin().exists());
        assert!(!paths.launcher_bin().exists());

        // Drop-in exists, but launcher binary is missing.
        fs::write(paths.dropin(), sysfiles::DROPIN_CONTENT).unwrap();
        let res2 =
            run_install_launcher(&paths, &mut unit, pkg.len(), &pkg[..], &mut || {}, &mut |_| {});
        assert!(!res2.ok);
        assert!(res2.message.contains("not installed"), "{}", res2.message);
        assert!(!paths.launcher_bin().exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_waits_for_browser_bus_owner_before_touching_files_or_detaching() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        unit.bus_none_until_secs = 4;
        let paths = unit.paths.clone();
        let bundle = simple_bundle(b"launcher-v1");

        let mut progress = Vec::new();
        let mut detached_at = None;
        let res = run_install(
            &paths,
            &mut unit,
            bundle.len(),
            &bundle[..],
            &mut || detached_at = Some(true),
            &mut |msg| progress.push(msg.to_owned()),
        );
        assert!(res.ok, "{}", res.message);
        assert!(res.warnings.is_empty(), "unexpected warnings: {:?}", res.warnings);
        assert_eq!(detached_at, Some(true));
        assert_eq!(
            progress
                .iter()
                .filter(|m| m.as_str() == "Waiting for the unit to finish starting.")
                .count(),
            1
        );
        // The wait line must appear BEFORE the upload-complete/installing line (which follows detach).
        let wait_idx =
            progress.iter().position(|m| m == "Waiting for the unit to finish starting.").unwrap();
        let inst_idx = progress.iter().position(|m| m.starts_with("Upload complete;")).unwrap();
        assert!(wait_idx < inst_idx);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_when_bus_already_owned_prints_no_wait_line_and_has_no_delay() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        let bundle = simple_bundle(b"launcher-v1");

        let mut progress = Vec::new();
        let res =
            run_install(&paths, &mut unit, bundle.len(), &bundle[..], &mut || {}, &mut |msg| {
                progress.push(msg.to_owned())
            });
        assert!(res.ok, "{}", res.message);
        assert!(!progress.iter().any(|m| m.contains("Waiting for the unit")));
        assert!(res.warnings.is_empty(), "unexpected warnings: {:?}", res.warnings);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_proceeds_with_black_page_warning_when_browser_wait_times_out() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        // Bus stays unowned past the entire 60 s wait, then the new launcher claims it after restart.
        unit.bus_none_until_secs = 61;
        let paths = unit.paths.clone();
        let bundle = simple_bundle(b"launcher-v1");

        let mut progress = Vec::new();
        let res =
            run_install(&paths, &mut unit, bundle.len(), &bundle[..], &mut || {}, &mut |msg| {
                progress.push(msg.to_owned())
            });
        assert!(res.ok, "{}", res.message);
        assert!(progress.iter().any(|m| m == "Waiting for the unit to finish starting."));
        assert!(
            res.warnings
                .iter()
                .any(|w| w.contains("may stay black until the unit's next real start")),
            "expected black-page warning, got {:?}",
            res.warnings
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_and_uninstall_abort_cleanly_if_shutdown_arrives_during_browser_wait() {
        // 1. install
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        unit.bus_none_until_secs = 30;
        unit.shutdown_after_ticks = Some(2);
        let paths = unit.paths.clone();
        let bundle = simple_bundle(b"launcher-v1");

        let mut detached = false;
        let res = run_install(
            &paths,
            &mut unit,
            bundle.len(),
            &bundle[..],
            &mut || detached = true,
            &mut |_| {},
        );
        assert!(!res.ok);
        assert!(res.message.contains("shutting down"), "{}", res.message);
        assert!(!detached, "must not detach while still waiting before touching files");
        assert!(unit.remount_calls.is_empty(), "must not remount / during boot wait");
        assert!(!paths.dropin().exists());
        assert!(!paths.launcher_bin().exists());
        assert!(!paths.stage_dir().exists());
        let _ = fs::remove_dir_all(&dir);

        // 2. uninstall
        let (mut unit2, dir2) = FakeUnit::new(MountMode::Ro);
        unit2.bus_none_until_secs = 30;
        unit2.shutdown_after_ticks = Some(2);
        let paths2 = unit2.paths.clone();
        fs::write(paths2.dropin(), sysfiles::DROPIN_CONTENT).unwrap();
        let mut detached2 = false;
        let res2 = run_uninstall(&paths2, &mut unit2, &mut || detached2 = true, &mut |_| {});
        assert!(!res2.ok);
        assert!(res2.message.contains("shutting down"), "{}", res2.message);
        assert!(!detached2);
        assert!(unit2.remount_calls.is_empty());
        assert!(paths2.dropin().exists());
        let _ = fs::remove_dir_all(&dir2);
    }

    #[test]
    fn uninstall_waits_for_browser_bus_owner_before_detaching() {
        let (mut unit, dir) = FakeUnit::new(MountMode::Ro);
        let paths = unit.paths.clone();
        fs::write(paths.dropin(), sysfiles::DROPIN_CONTENT).unwrap();
        fs::write(paths.wm_conf(), SWAPPED_WM).unwrap();
        unit.bus_none_until_secs = 3;

        let mut progress = Vec::new();
        let res =
            run_uninstall(&paths, &mut unit, &mut || {}, &mut |msg| progress.push(msg.to_owned()));
        assert!(res.ok, "{}", res.message);
        assert!(res.warnings.is_empty(), "unexpected warnings: {:?}", res.warnings);
        assert_eq!(progress[0], "Waiting for the unit to finish starting.");
        let _ = fs::remove_dir_all(&dir);
    }
}
