//! Atomic system-partition updates (`99-launcher.conf` and `/etc/windowmanager.conf`).
//!
//! 1. [`read`] loads both files from the system partition.
//! 2. [`wanted`] computes the complete target contents (`Installed` or `Original`) purely in memory.
//! 3. [`apply`] compares `from` and `to` (plus any leftover temporary files): if equal, `/` is not
//!    remounted (except to finish restoring read-only mode after an interrupted run). Otherwise,
//!    one writable phase stages and flushes all temporary files first, then renames them into
//!    place and restores read-only mode.
//!
//! A rollback is simply [`apply`] called with `(now, wanted(&now, Target::Original).0)`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;

use crate::{MountMode, Paths, UnitOps};

/// Exact systemd drop-in specified in `docs/design.md`.
pub const DROPIN_CONTENT: &[u8] = b"\
[Unit]
Requires=emmc-mount-rw.service
After=emmc-mount-rw.service

[Service]
ExecStart=
ExecStart=/mnt/mmc_ovip_rw/launcher/nac-launcher
Environment=LD_PRELOAD= XDG_RUNTIME_DIR=/tmp
NotifyAccess=main
WatchdogSec=30
LimitCORE=1
TimeoutAbortSec=2
StartLimitInterval=600
StartLimitBurst=8
";

/// Desired state of the system partition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Installed,
    Original,
}

/// Complete contents of the two system-partition files managed by the installer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemFiles {
    pub dropin: Option<Vec<u8>>,
    pub window_manager: Option<Vec<u8>>,
}

/// Classification of `/etc/windowmanager.conf` with byte offsets of the `NAV` and `WMDM` digits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WmKind {
    Stock { nav_pos: usize, wmdm_pos: usize },
    Swapped { nav_pos: usize, wmdm_pos: usize },
    Unexpected,
}

/// Reads the current system-partition files without modifying anything.
pub fn read(paths: &Paths) -> io::Result<SystemFiles> {
    let dropin = read_optional(&paths.dropin())?;
    let window_manager = read_optional(&paths.wm_conf())?;
    Ok(SystemFiles { dropin, window_manager })
}

fn read_optional(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Short label describing `/etc/windowmanager.conf` for `status`.
pub fn wm_label(bytes: Option<&[u8]>) -> &'static str {
    match bytes {
        None => "missing",
        Some(b) => match classify_wm(b) {
            WmKind::Stock { .. } => "stock",
            WmKind::Swapped { .. } => "swapped",
            WmKind::Unexpected => "unexpected",
        },
    }
}

/// Purely computes the desired [`SystemFiles`] for `target` and an optional warning if
/// `/etc/windowmanager.conf` has an unexpected format and must be left untouched.
pub fn wanted(current: &SystemFiles, target: Target) -> (SystemFiles, Option<String>) {
    let dropin = match target {
        Target::Installed => Some(DROPIN_CONTENT.to_vec()),
        Target::Original => None,
    };

    let (window_manager, warning) = match &current.window_manager {
        None => (None, None),
        Some(bytes) => match (target, classify_wm(bytes)) {
            (Target::Installed, WmKind::Stock { nav_pos, wmdm_pos })
            | (Target::Original, WmKind::Swapped { nav_pos, wmdm_pos }) => {
                let mut swapped = bytes.clone();
                swapped.swap(nav_pos, wmdm_pos);
                (Some(swapped), None)
            }
            (Target::Installed, WmKind::Swapped { .. })
            | (Target::Original, WmKind::Stock { .. }) => (Some(bytes.clone()), None),
            (_, WmKind::Unexpected) => (
                Some(bytes.clone()),
                Some(
                    "/etc/windowmanager.conf was modified or has an unexpected format and was \
                     left untouched"
                        .to_owned(),
                ),
            ),
        },
    };

    (SystemFiles { dropin, window_manager }, warning)
}

/// Returns `true` if `/` was originally read-only (marker present) and is still not read-only.
pub fn is_still_writable<O: UnitOps>(paths: &Paths, ops: &O) -> bool {
    paths.ro_marker().exists() && !matches!(ops.root_mount(), Ok(MountMode::Ro))
}

/// Applies the difference between `from` and `to` (and cleans any leftover temporary files) in a
/// single writable phase.
///
/// Writes and flushes all temporary files first (so a full disk fails before anything changes),
/// then renames/removes in safe order (drop-in in last, out first), and always attempts to put `/`
/// back to read-only. Failing to remount read-only does not return an error; callers query
/// [`is_still_writable`] once at the end.
pub fn apply<O: UnitOps>(
    paths: &Paths,
    ops: &mut O,
    from: &SystemFiles,
    to: &SystemFiles,
) -> Result<(), String> {
    let dropin_diff = from.dropin != to.dropin;
    let wm_diff = from.window_manager != to.window_manager;
    let has_leftovers = paths.wm_tmp().exists() || paths.dropin_tmp().exists();

    let real_mode =
        ops.root_mount().map_err(|err| format!("Could not check root mount state [{err}]"))?;
    let had_marker = paths.ro_marker().exists();
    let was_ro = real_mode == MountMode::Ro || had_marker;

    if !dropin_diff && !wm_diff && !has_leftovers {
        if was_ro && real_mode != MountMode::Ro {
            restore_ro(paths, ops);
        }
        return Ok(());
    }

    if ops.is_shutting_down() {
        return Err("The unit is shutting down; try again after the next start.".to_owned());
    }

    if was_ro {
        fs::write(paths.ro_marker(), b"1\n")
            .map_err(|err| format!("Could not record read-only state before remounting [{err}]"))?;
        if real_mode != MountMode::Rw
            && let Err(err) = ops.remount(MountMode::Rw)
        {
            if !had_marker {
                let _ = fs::remove_file(paths.ro_marker());
            }
            return Err(format!("Could not make the system partition writable [{err}]"));
        }
    }

    let result = apply_writable(paths, dropin_diff, wm_diff, to);

    if was_ro {
        restore_ro(paths, ops);
    }

    result
}

fn apply_writable(
    paths: &Paths,
    dropin_diff: bool,
    wm_diff: bool,
    to: &SystemFiles,
) -> Result<(), String> {
    let wm_tmp = paths.wm_tmp();
    let dropin_tmp = paths.dropin_tmp();

    // Remove any leftover fixed-name temporary files from an earlier power cut.
    let _ = fs::remove_file(&wm_tmp);
    let _ = fs::remove_file(&dropin_tmp);

    // Phase 1: stage and flush every file to be written before mutating any destination.
    let mut created_dropin_dir = false;
    let stage_res: Result<(), String> = (|| {
        if wm_diff && let Some(bytes) = &to.window_manager {
            stage_file(&wm_tmp, &paths.wm_conf(), bytes, None)
                .map_err(|err| format!("Could not update /etc/windowmanager.conf [{err}]"))?;
        }
        if dropin_diff && let Some(bytes) = &to.dropin {
            let dir = paths.dropin_dir();
            if !dir.exists() {
                fs::create_dir_all(&dir).map_err(|err| {
                    format!("Could not create the launcher configuration folder [{err}]")
                })?;
                created_dropin_dir = true;
            }
            stage_file(&dropin_tmp, &paths.dropin(), bytes, Some(0o644)).map_err(|err| {
                format!("Could not write the launcher start configuration [{err}]")
            })?;
        }
        Ok(())
    })();

    if let Err(err) = stage_res {
        let _ = fs::remove_file(&wm_tmp);
        let _ = fs::remove_file(&dropin_tmp);
        if created_dropin_dir {
            let _ = fs::remove_dir(paths.dropin_dir());
        }
        return Err(err);
    }

    // Phase 2: commit atomically — drop-in out first on removal, in last on installation.
    let commit_res: Result<(), String> = (|| {
        if dropin_diff && to.dropin.is_none() {
            remove_dropin(paths)?;
            if wm_diff && to.window_manager.is_some() {
                commit_staged(&wm_tmp, &paths.wm_conf(), "/etc/windowmanager.conf")?;
            }
        } else {
            if wm_diff && to.window_manager.is_some() {
                commit_staged(&wm_tmp, &paths.wm_conf(), "/etc/windowmanager.conf")?;
            }
            if dropin_diff && to.dropin.is_some() {
                commit_staged(&dropin_tmp, &paths.dropin(), "the launcher start configuration")?;
                if created_dropin_dir && let Some(parent) = paths.dropin_dir().parent() {
                    fsync_dir(parent);
                }
            }
        }
        Ok(())
    })();

    if commit_res.is_err() {
        let _ = fs::remove_file(&wm_tmp);
        let _ = fs::remove_file(&dropin_tmp);
    }
    commit_res
}

/// Writes non-empty `content` to `tmp`, sets permissions (`Some(mode)` or preserving `dest`'s
/// existing permissions when `None`) BEFORE `sync_all()`, and flushes to disk.
#[cfg_attr(not(unix), allow(unused_variables))]
fn stage_file(tmp: &Path, dest: &Path, content: &[u8], mode: Option<u32>) -> io::Result<()> {
    if content.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "refusing to write an empty file"));
    }
    let existing_perms = match mode {
        None => Some(fs::metadata(dest)?.permissions()),
        Some(_) => None,
    };
    let mut file = OpenOptions::new().write(true).create(true).truncate(true).open(tmp)?;
    file.write_all(content)?;
    if let Some(perms) = existing_perms {
        file.set_permissions(perms)?;
    }
    #[cfg(unix)]
    if let Some(bits) = mode {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(bits))?;
    }
    file.sync_all()
}

fn commit_staged(tmp: &Path, dest: &Path, label: &str) -> Result<(), String> {
    fs::rename(tmp, dest).map_err(|err| format!("Could not commit {label} [{err}]"))?;
    if let Some(parent) = dest.parent() {
        fsync_dir(parent);
    }
    Ok(())
}

fn remove_dropin(paths: &Paths) -> Result<(), String> {
    let dropin = paths.dropin();
    match fs::remove_file(&dropin) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(format!("Could not remove the launcher start configuration [{err}]"));
        }
    }
    let dir = paths.dropin_dir();
    if fs::remove_dir(&dir).is_ok() {
        if let Some(parent) = dir.parent() {
            fsync_dir(parent);
        }
    } else if dir.exists() {
        fsync_dir(&dir);
    }
    Ok(())
}

/// Classifies `/etc/windowmanager.conf` and locates the exact byte offsets of `NAV` and `WMDM`
/// priority digits (`field 4`).
fn classify_wm(bytes: &[u8]) -> WmKind {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return WmKind::Unexpected;
    };
    let mut nav: Option<(&str, usize)> = None;
    let mut rvc: Option<&str> = None;
    let mut wmdm: Option<(&str, usize)> = None;
    let mut wms_count = 0usize;
    let mut line_offset = 0usize;

    for segment in text.split_inclusive('\n') {
        let trimmed = segment.trim();
        if !trimmed.is_empty() && !trimmed.starts_with('#') {
            let fields = split_fields_with_offsets(segment);
            match fields.first().map(|&(tok, _)| tok) {
                Some("NAV") if fields.len() >= 4 && nav.is_none() => {
                    nav = Some((fields[3].0, line_offset + fields[3].1));
                }
                Some("RVC") if fields.len() >= 4 && rvc.is_none() => {
                    rvc = Some(fields[3].0);
                }
                Some("WMDM") if fields.len() >= 4 && wmdm.is_none() => {
                    wmdm = Some((fields[3].0, line_offset + fields[3].1));
                }
                Some("WindowManagerService") if fields.len() == 3 && wms_count == 0 => {
                    wms_count += 1;
                }
                _ => return WmKind::Unexpected,
            }
        }
        line_offset += segment.len();
    }

    match (nav, rvc, wmdm) {
        (Some(("2", nav_pos)), Some("1"), Some(("3", wmdm_pos))) => {
            WmKind::Stock { nav_pos, wmdm_pos }
        }
        (Some(("3", nav_pos)), Some("1"), Some(("2", wmdm_pos))) => {
            WmKind::Swapped { nav_pos, wmdm_pos }
        }
        _ => WmKind::Unexpected,
    }
}

fn split_fields_with_offsets(line: &str) -> Vec<(&str, usize)> {
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if start < i {
            out.push((&line[start..i], start));
        }
    }
    out
}

/// Flushes directory metadata to storage (best-effort on filesystems that don't support dir fsync).
pub fn fsync_dir(dir: &Path) {
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
}

/// Retries remounting `/` read-only up to 5 times, deciding from the real mount state every time.
fn restore_ro<O: UnitOps>(paths: &Paths, ops: &mut O) {
    for attempt in 0..5 {
        if attempt > 0 {
            ops.sleep(Duration::from_secs(1));
        }
        let _ = ops.remount(MountMode::Ro);
        if matches!(ops.root_mount(), Ok(MountMode::Ro)) {
            let _ = fs::remove_file(paths.ro_marker());
            return;
        }
    }
}
