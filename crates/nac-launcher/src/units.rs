//! Systemd unit generation, unit state snapshots, and `/run/nac-launcher` result helpers.
//!
//! All app lifecycle state belongs to systemd; the launcher reads snapshots of `nac-app-<id>.service`
//! and never keeps a shadow copy. Task results and launcher-initiated stop reasons are stored in
//! `/run/nac-launcher/<id>.result` because systemd 204 drops the status of cleanly exited units.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use nac_app::runtime::write_atomic;

use crate::manifest::{AppId, AppKind, AppManifest};

/// Default runtime state directory in RAM.
pub const RUNTIME_DIR: &str = "/run/nac-launcher";

/// Default systemd transient unit directory in RAM.
pub const SYSTEMD_RUN_DIR: &str = "/run/systemd/system";

/// Default path to the launcher binary on the unit (used for `ExecStopPost=--release`).
pub const DEFAULT_LAUNCHER_BIN: &str = "/mnt/mmc_ovip_rw/launcher/nac-launcher";

/// Only supported head-unit firmware version.
pub const SUPPORTED_FIRMWARE: &str = "21.08.90.52";

/// Standard path to `/etc/os-release` on the unit.
pub const OS_RELEASE_PATH: &str = "/etc/os-release";

/// Per-app RSS memory limit (200 MiB). Apps exceeding this are stopped by the launcher.
pub const MEMORY_LIMIT_BYTES: u64 = 200 * 1024 * 1024;

/// Maximum byte size of a `<id>.result` or `<id>.panic` file read by the launcher.
const MAX_RESULT_BYTES: usize = 256;

/// Systemd `ActiveState` for an app unit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ActiveState {
    #[default]
    Inactive,
    Activating,
    Active,
    Deactivating,
    Failed,
    Unknown,
}

impl ActiveState {
    /// Parses systemd's `ActiveState` string.
    pub fn parse(raw: &str) -> Self {
        match raw {
            "inactive" => Self::Inactive,
            "activating" | "reloading" => Self::Activating,
            "active" => Self::Active,
            "deactivating" => Self::Deactivating,
            "failed" => Self::Failed,
            _ => Self::Unknown,
        }
    }
}

/// Latest snapshot of an app's systemd unit, as reported by `org.freedesktop.systemd1`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnitSnapshot {
    pub active_state: ActiveState,
    pub result: String,
    pub status_text: String,
    pub main_pid: u32,
    /// `true` when systemd has a queued job for this unit (`Job.0 != 0`).
    ///
    /// Right after `StartUnit`, a unit can still report `ActiveState = "inactive"` while its start
    /// job is queued; treating `has_job` as starting prevents the queue from thinking it ended.
    pub has_job: bool,
    /// Resident set size in bytes, sampled from `/proc/<main_pid>/statm`.
    pub rss_bytes: Option<u64>,
}

impl UnitSnapshot {
    /// Returns `true` if the unit is currently starting or running (including a queued job on an
    /// inactive unit).
    pub fn is_starting_or_running(&self) -> bool {
        matches!(self.active_state, ActiveState::Activating | ActiveState::Active)
            || (self.active_state == ActiveState::Inactive && self.has_job)
    }

    /// Returns `true` if the unit is currently stopping (`deactivating`).
    pub fn is_stopping(&self) -> bool {
        self.active_state == ActiveState::Deactivating
    }

    /// Returns `true` if the unit is neither running, starting, nor stopping.
    pub fn is_stopped(&self) -> bool {
        !self.is_starting_or_running() && !self.is_stopping()
    }

    /// Returns `true` if the unit has reached `active` (ready) or has finished/failed without a
    /// pending job. Used by the serial queue to know when to advance to the next app.
    pub fn is_settled(&self) -> bool {
        self.active_state == ActiveState::Active || self.is_stopped()
    }
}

/// Returns the systemd service name for an app (`nac-app-<id>.service`).
pub fn unit_name(id: &AppId) -> String {
    format!("nac-app-{id}.service")
}

/// Renders the systemd unit file contents for `app`, matching `docs/design.md`.
///
/// The launcher binary path is used for `ExecStopPost=<launcher_bin> --release` on `Task` apps so
/// a car button is never left pressed even if the task crashes or is killed.
pub fn render_unit(app: &AppManifest, launcher_bin: &str) -> String {
    let dir = app.dir.to_string_lossy();
    let exec = app.program_path();
    let exec_str = exec.to_string_lossy();

    let mut out = String::with_capacity(512);
    let _ = writeln!(out, "[Unit]");
    let _ = writeln!(out, "ConditionPathExists=!/run/prohibit_service_start");
    let _ = writeln!(out);
    let _ = writeln!(out, "[Service]");
    let _ = writeln!(out, "ExecStart={exec_str}");
    let _ = writeln!(out, "WorkingDirectory={dir}");
    let _ = writeln!(out, "Environment=XDG_RUNTIME_DIR=/tmp");
    let _ = writeln!(out, "Environment={}={}", nac_app::runtime::APP_ID_ENV, app.id);
    let _ = writeln!(out, "NotifyAccess=main");
    let _ = writeln!(out, "LimitCORE=1");
    let _ = writeln!(out, "TimeoutAbortSec=2");
    let _ = writeln!(out, "TimeoutStopSec=3");
    let _ = writeln!(out, "CPUAffinity=3");
    let _ = writeln!(out, "ControlGroup=cpu:/nac-apps");
    let _ = writeln!(out, "ControlGroupAttribute=cpu.shares 64");
    let _ = writeln!(out, "OOMScoreAdjust=900");

    match app.kind {
        AppKind::Top | AppKind::Window => {
            let _ = writeln!(out, "Type=notify");
            let _ = writeln!(out, "TimeoutStartSec=15");
            let _ = writeln!(out, "WatchdogSec=10");
            let _ = writeln!(out, "Restart=on-failure");
            let _ = writeln!(out, "RestartSec=5");
            let _ = writeln!(out, "StartLimitInterval=600");
            let _ = writeln!(out, "StartLimitBurst=5");
        }
        AppKind::Task => {
            let _ = writeln!(out, "ExecStopPost={launcher_bin} --release");
        }
    }

    out
}

/// Writes a systemd unit file into `systemd_dir` atomically (via `.tmp` + rename), skipping
/// the write when the file on disk is already byte-identical. Returns `true` if the file was
/// created or updated.
pub(crate) fn write_systemd_unit(
    systemd_dir: &Path,
    name: &str,
    content: &str,
) -> io::Result<bool> {
    fs::create_dir_all(systemd_dir)?;
    let path = systemd_dir.join(name);
    if fs::read(&path).ok().as_deref() == Some(content.as_bytes()) {
        return Ok(false);
    }
    write_atomic(&path, content.as_bytes(), false)?;
    Ok(true)
}

/// Writes `nac-app-<id>.service` into `systemd_dir` atomically if changed. Returns `true` if the
/// file was created or updated.
pub fn write_unit_file(
    systemd_dir: &Path,
    app: &AppManifest,
    launcher_bin: &str,
) -> io::Result<bool> {
    write_systemd_unit(systemd_dir, &unit_name(&app.id), &render_unit(app, launcher_bin))
}

/// Writes unit files for all `apps` into `systemd_dir`, returning the ids whose unit files could
/// not be written and whether any unit file was created or changed.
pub fn sync_unit_files_checked(
    systemd_dir: &Path,
    apps: &[AppManifest],
    launcher_bin: &str,
) -> (BTreeSet<AppId>, bool) {
    let mut errors = BTreeSet::new();
    let mut changed = false;
    for app in apps {
        match write_unit_file(systemd_dir, app, launcher_bin) {
            Ok(wrote) => changed |= wrote,
            Err(err) => {
                nac_app::runtime::log(format_args!(
                    "nac-launcher: write unit for {} failed: {err}",
                    app.id
                ));
                errors.insert(app.id.clone());
            }
        }
    }
    (errors, changed)
}

/// Writes unit files for all `apps` into `systemd_dir`, returning the ids whose unit files could
/// not be written so the launcher can surface them in each app's row.
pub fn sync_unit_files(
    systemd_dir: &Path,
    apps: &[AppManifest],
    launcher_bin: &str,
) -> BTreeSet<AppId> {
    sync_unit_files_checked(systemd_dir, apps, launcher_bin).0
}

/// Finds `nac-app-<id>.service` unit files in `systemd_dir` that have no matching live app.
pub fn orphan_unit_ids(systemd_dir: &Path, live_apps: &[AppManifest]) -> Vec<AppId> {
    let live: BTreeSet<&AppId> = live_apps.iter().map(|a| &a.id).collect();
    let Ok(entries) = fs::read_dir(systemd_dir) else {
        return Vec::new();
    };
    let mut orphans = Vec::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some(raw_id) = name.strip_prefix("nac-app-").and_then(|s| s.strip_suffix(".service"))
        else {
            continue;
        };
        if let Ok(id) = AppId::parse(raw_id)
            && !live.contains(&id)
        {
            orphans.push(id);
        }
    }
    orphans.sort();
    orphans
}

/// Removes `nac-app-<id>.service` from `systemd_dir`, ignoring `NotFound`.
pub fn remove_unit_file(systemd_dir: &Path, id: &AppId) {
    let path = systemd_dir.join(unit_name(id));
    if let Err(err) = fs::remove_file(&path)
        && err.kind() != io::ErrorKind::NotFound
    {
        nac_app::runtime::log(format_args!(
            "nac-launcher: remove orphan unit {} failed: {err}",
            path.display()
        ));
    }
}

/// Path to `/run/nac-launcher/<id>.result`.
pub fn result_path(runtime_dir: &Path, id: &AppId) -> PathBuf {
    runtime_dir.join(format!("{id}.result"))
}

/// Reads a single-line bounded result text for `id`, if present and non-empty.
pub fn read_result(runtime_dir: &Path, id: &AppId) -> Option<String> {
    let file = File::open(result_path(runtime_dir, id)).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_RESULT_BYTES as u64).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes).replace(['\r', '\n'], " ");
    let trimmed = text.trim().to_owned();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// Writes `<id>.result` in RAM (used by the launcher when stopping an app for excessive memory).
pub fn write_result(runtime_dir: &Path, id: &AppId, text: &str) -> io::Result<()> {
    write_atomic(&result_path(runtime_dir, id), text.as_bytes(), false)
}

/// Deletes `<id>.result` before starting an app so stale status text is not shown.
pub fn clear_result(runtime_dir: &Path, id: &AppId) {
    let _ = fs::remove_file(result_path(runtime_dir, id));
}

/// Parses RSS in bytes from Linux `/proc/<pid>/statm` contents (second field is resident pages).
pub fn parse_statm_rss_bytes(statm: &str, page_size: u64) -> Option<u64> {
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    pages.checked_mul(page_size)
}

/// Parses `VERSION_ID="NAC_SOC_SYS_21.08.90.52_NAC"` from `/etc/os-release`.
pub fn parse_firmware(os_release: &str) -> Option<&str> {
    let id = os_release.lines().find_map(|line| line.strip_prefix("VERSION_ID="))?;
    id.trim().trim_matches('"').strip_prefix("NAC_SOC_SYS_")?.strip_suffix("_NAC")
}

/// Checks whether the unit's `/etc/os-release` matches [`SUPPORTED_FIRMWARE`].
pub fn check_firmware(os_release_path: &Path) -> bool {
    fs::read_to_string(os_release_path)
        .ok()
        .and_then(|text| parse_firmware(&text).map(|fw| fw == SUPPORTED_FIRMWARE))
        .unwrap_or(false)
}

/// Parses monotonic uptime in whole seconds from `/proc/uptime`.
pub fn parse_uptime_secs(proc_uptime: &str) -> Option<u64> {
    let first = proc_uptime.split_whitespace().next()?;
    let whole = first.split('.').next()?;
    whole.parse().ok()
}

/// Lock file held exclusively by `nac-launcher-setup` while installing or updating.
pub const SETUP_LOCK_PATH: &str = "/run/nac-launcher-install.lock";

/// How long a launcher must run outside safe mode before confirming a power-cut-interrupted
/// update and removing `.nac-launcher.prev` and `.glibc.old`.
pub const UPDATE_CONFIRM_DELAY: std::time::Duration = std::time::Duration::from_secs(60);

fn try_acquire_setup_lock(lock_path: &Path) -> Option<File> {
    if let Some(parent) = lock_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
        .ok()?;
    file.try_lock().ok()?;
    Some(file)
}

/// Confirms a power-cut-interrupted launcher update by deleting `.nac-launcher.prev` and
/// `.glibc.old` under `lock_path`. Returns `false` (leaving files untouched) if `nac-launcher-setup`
/// currently holds the lock or if no backup files are present. Intended to run off the main loop.
pub fn try_confirm_launcher_update(launcher_dir: &Path, lock_path: &Path) -> bool {
    let Some(_lock) = try_acquire_setup_lock(lock_path) else {
        return false;
    };
    if !launcher_dir.join(".nac-launcher.prev").exists()
        && !launcher_dir.join(".glibc.old").exists()
    {
        return false;
    }
    nac_apps::confirm_launcher_update(launcher_dir);
    true
}

/// Rolls back a power-cut-interrupted launcher update when the launcher enters safe mode while
/// `.nac-launcher.prev` exists. Returns `false` (leaving files untouched) if `nac-launcher-setup`
/// currently holds `lock_path` or no `.nac-launcher.prev` exists.
pub fn try_rollback_launcher_update_on_safe_mode(launcher_dir: &Path, lock_path: &Path) -> bool {
    let Some(_lock) = try_acquire_setup_lock(lock_path) else {
        return false;
    };
    match nac_apps::rollback_launcher_update(launcher_dir) {
        Ok(true) => true,
        Ok(false) => false,
        Err(err) => {
            nac_app::runtime::log(format_args!(
                "nac-launcher: rollback of unconfirmed update failed: {err}"
            ));
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_app(kind: AppKind) -> AppManifest {
        AppManifest {
            id: AppId::parse("van-diesel").unwrap(),
            version: crate::manifest::AppVersion::parse("0.2.0").unwrap(),
            name: "Van Diesel".to_owned(),
            icon: Some("icon.png".to_owned()),
            program: "van-diesel".to_owned(),
            kind,
            on_boot: false,
            on_ignition: true,
            dir: PathBuf::from("/mnt/mmc_ovip_rw/apps/van-diesel-0.2.0.app"),
        }
    }

    #[test]
    fn dashboard_unit_matches_design_spec() {
        let app = sample_app(AppKind::Top);
        let unit = render_unit(&app, DEFAULT_LAUNCHER_BIN);
        assert!(unit.contains("ConditionPathExists=!/run/prohibit_service_start"));
        assert!(unit.contains(&format!("ExecStart={}", app.program_path().display())));
        assert!(unit.contains("WorkingDirectory=/mnt/mmc_ovip_rw/apps/van-diesel-0.2.0.app"));
        assert!(unit.contains("Environment=NAC_APP_ID=van-diesel"));
        assert!(unit.contains("Type=notify"));
        assert!(unit.contains("WatchdogSec=10"));
        assert!(unit.contains("StartLimitInterval=600"));
        assert!(unit.contains("StartLimitBurst=5"));
        assert!(unit.contains("ControlGroup=cpu:/nac-apps"));
        assert!(unit.contains("ControlGroupAttribute=cpu.shares 64"));
        assert!(unit.contains("LimitCORE=1"));
        assert!(!unit.contains("ExecStopPost="));
    }

    #[test]
    fn task_unit_has_release_exec_stop_post_and_no_notify() {
        let unit = render_unit(&sample_app(AppKind::Task), DEFAULT_LAUNCHER_BIN);
        assert!(unit.contains("Environment=NAC_APP_ID=van-diesel"));
        assert!(unit.contains("ExecStopPost=/mnt/mmc_ovip_rw/launcher/nac-launcher --release"));
        assert!(!unit.contains("Type=notify"));
        assert!(!unit.contains("Restart=on-failure"));
    }

    #[test]
    fn inactive_unit_with_pending_job_counts_as_starting() {
        let snap = UnitSnapshot {
            active_state: ActiveState::Inactive,
            has_job: true,
            ..UnitSnapshot::default()
        };
        assert!(snap.is_starting_or_running());
        assert!(!snap.is_settled());
    }

    #[test]
    fn statm_rss_parses_second_field() {
        assert_eq!(parse_statm_rss_bytes("1024 256 128 0 0 0 0\n", 4096), Some(256 * 4096));
        assert_eq!(parse_statm_rss_bytes("bad", 4096), None);
    }

    #[test]
    fn parse_firmware_and_uptime_handle_unit_formats() {
        let os_rel = "NAME=\"NAC\"\nVERSION_ID=\"NAC_SOC_SYS_21.08.90.52_NAC\"\n";
        assert_eq!(parse_firmware(os_rel), Some(SUPPORTED_FIRMWARE));
        assert_eq!(
            parse_firmware("VERSION_ID=\"NAC_SOC_SYS_21.08.87.32_NAC\"\n"),
            Some("21.08.87.32")
        );
        assert_eq!(parse_firmware("NAME=\"Other\"\n"), None);
        assert_eq!(parse_uptime_secs("123.45 456.78\n"), Some(123));
        assert_eq!(parse_uptime_secs(""), None);
    }

    #[test]
    fn write_unit_file_skips_rewriting_identical_content() {
        let dir = std::env::temp_dir().join(format!("nac_unit_idem_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let app = sample_app(AppKind::Top);
        let path = dir.join(unit_name(&app.id));
        assert!(write_unit_file(&dir, &app, DEFAULT_LAUNCHER_BIN).unwrap());
        let m1 = fs::metadata(&path).unwrap().modified().unwrap();
        assert!(!write_unit_file(&dir, &app, DEFAULT_LAUNCHER_BIN).unwrap());
        let m2 = fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(m1, m2);
        assert!(sync_unit_files(&dir, &[app], DEFAULT_LAUNCHER_BIN).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn orphan_unit_ids_finds_and_removes_units_without_live_app() {
        let dir = std::env::temp_dir().join(format!("nac_unit_orphan_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let live = sample_app(AppKind::Top);
        write_unit_file(&dir, &live, DEFAULT_LAUNCHER_BIN).unwrap();
        fs::write(dir.join("nac-app-removed-app.service"), b"[Unit]\n").unwrap();
        fs::write(dir.join("other.service"), b"[Unit]\n").unwrap();

        let orphans = orphan_unit_ids(&dir, &[live]);
        assert_eq!(orphans, vec![AppId::parse("removed-app").unwrap()]);
        remove_unit_file(&dir, &orphans[0]);
        assert!(!dir.join("nac-app-removed-app.service").exists());
        assert!(dir.join("nac-app-van-diesel.service").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_unit_files_records_unwriteable_unit_file() {
        let dir = std::env::temp_dir().join(format!("nac_unit_unwritable_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let app = sample_app(AppKind::Top);
        // A directory at the target unit path makes atomic rename fail on both Unix and Windows.
        fs::create_dir_all(dir.join(unit_name(&app.id))).unwrap();

        let errs = sync_unit_files(&dir, std::slice::from_ref(&app), DEFAULT_LAUNCHER_BIN);
        assert!(errs.contains(&app.id));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn confirm_launcher_update_skips_when_setup_lock_held_and_cleans_when_free() {
        let root = std::env::temp_dir().join(format!("nac_confirm_upd_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let ldir = root.join("launcher");
        let lock_path = root.join("setup.lock");
        fs::create_dir_all(ldir.join(".glibc.old")).unwrap();
        fs::write(ldir.join("nac-launcher"), b"v2").unwrap();
        fs::write(ldir.join(".nac-launcher.prev"), b"v1").unwrap();
        fs::write(ldir.join(".glibc.old/lib"), b"glibc-v1").unwrap();

        // While setup holds the lock, confirmation must do nothing.
        let held = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        held.try_lock().unwrap();
        assert!(!try_confirm_launcher_update(&ldir, &lock_path));
        assert!(ldir.join(".nac-launcher.prev").is_file());
        assert!(ldir.join(".glibc.old").is_dir());
        drop(held);

        // Once the lock is free, confirmation deletes both backups.
        assert!(try_confirm_launcher_update(&ldir, &lock_path));
        assert!(!ldir.join(".nac-launcher.prev").exists());
        assert!(!ldir.join(".glibc.old").exists());
        assert_eq!(fs::read(ldir.join("nac-launcher")).unwrap(), b"v2");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn safe_mode_rollback_skips_when_setup_lock_held_and_restores_prev_and_glibc() {
        let root = std::env::temp_dir().join(format!("nac_safe_rb_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let ldir = root.join("launcher");
        let lock_path = root.join("setup.lock");
        fs::create_dir_all(ldir.join("glibc")).unwrap();
        fs::create_dir_all(ldir.join(".glibc.old")).unwrap();
        fs::write(ldir.join("nac-launcher"), b"v2-broken").unwrap();
        fs::write(ldir.join(".nac-launcher.prev"), b"v1-good").unwrap();
        fs::write(ldir.join("glibc/lib"), b"glibc-v2").unwrap();
        fs::write(ldir.join(".glibc.old/lib"), b"glibc-v1").unwrap();

        // While setup holds the lock, safe-mode rollback must do nothing.
        let held = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        held.try_lock().unwrap();
        assert!(!try_rollback_launcher_update_on_safe_mode(&ldir, &lock_path));
        assert_eq!(fs::read(ldir.join("nac-launcher")).unwrap(), b"v2-broken");
        drop(held);

        // Once the lock is free, rollback restores both previous launcher and previous glibc.
        assert!(try_rollback_launcher_update_on_safe_mode(&ldir, &lock_path));
        assert_eq!(fs::read(ldir.join("nac-launcher")).unwrap(), b"v1-good");
        assert_eq!(fs::read(ldir.join("glibc/lib")).unwrap(), b"glibc-v1");
        assert!(!ldir.join(".nac-launcher.prev").exists());
        assert!(!ldir.join(".glibc.old").exists());

        let _ = fs::remove_dir_all(&root);
    }
}
