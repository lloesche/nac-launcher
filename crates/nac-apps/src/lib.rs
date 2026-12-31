//! On-unit app folder layout, manifest parsing (`app.toml`), locking, tidying, update, and revert.
//!
//! Apps live in `/mnt/mmc_ovip_rw/apps/` in folders whose names mean nothing except their ending:
//! - `.app`: live version (the only kind the launcher shows and runs),
//! - `.bak`: previous version (at most one per `id`, kept for revert),
//! - `.stg`: staging folder being put in place (never run and never deleted by the launcher).
//!
//! Folder names and `program` names must use only `[A-Za-z0-9._+-]` so they are safe in systemd
//! unit files without quoting or specifier expansion. The app's `id` and `version` live inside
//! `app.toml`. All folder movers share one lock file (`.lock` inside the apps directory); if the
//! launcher cannot acquire the lock at startup, it scans read-only without tidying.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

pub mod nacb;

/// Maximum length of an app identifier.
pub const MAX_APP_ID_LEN: usize = 64;

/// Maximum length of an app version string.
pub const MAX_VERSION_LEN: usize = 64;

/// Maximum byte size of an app's `app.toml` file.
pub const MAX_MANIFEST_BYTES: u64 = 16 * 1024;

/// Reserved app identifier used for the launcher's own settings file (`settings/launcher.toml`).
pub const RESERVED_APP_ID: &str = "launcher";

/// Advisory lock file shared by every component that moves app folders.
const LOCK_FILE_NAME: &str = ".lock";

/// Bounded wait when acquiring [`AppsLock`] for an update or revert.
const LOCK_WAIT: Duration = Duration::from_secs(5);

/// Poll interval while waiting for [`AppsLock`].
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Returns `true` if `name` is a single safe filename containing only `[A-Za-z0-9._+-]` (and not
/// `.` or `..`), so it can be embedded directly in systemd unit files without quoting or `%`
/// specifier expansion.
pub fn is_safe_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
}

/// Validates an app identifier (`a-z`, `0-9`, `-`; non-empty, not starting with `-`, at most
/// [`MAX_APP_ID_LEN`] bytes, and not `"launcher"`).
pub fn validate_app_id(raw: &str) -> Result<(), &'static str> {
    if raw.is_empty() {
        return Err("app id is empty");
    }
    if raw.len() > MAX_APP_ID_LEN {
        return Err("app id is too long");
    }
    if raw.starts_with('-') {
        return Err("app id must not start with '-'");
    }
    if !raw.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
        return Err("app id must contain only lowercase ASCII letters, digits, and '-'");
    }
    if raw == RESERVED_APP_ID {
        return Err("app id 'launcher' is reserved");
    }
    Ok(())
}

/// Validated app identifier (`a-z`, `0-9`, `-`; non-empty, not starting with `-`, not `launcher`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AppId(String);

impl AppId {
    /// Parses and validates an app identifier.
    pub fn parse(raw: &str) -> Result<Self, &'static str> {
        validate_app_id(raw)?;
        Ok(Self(raw.to_owned()))
    }
}

impl fmt::Display for AppId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for AppId {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<AppId> for String {
    fn from(id: AppId) -> Self {
        id.0
    }
}

/// Semantic version: `MAJOR.MINOR.PATCH` or `MAJOR.MINOR.PATCH-dev.<N>`.
///
/// Dev builds strictly increase with `N` and sort below the corresponding release
/// (`0.2.0-dev.9 < 0.2.0-dev.10 < 0.2.0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AppVersion {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub dev: Option<u64>,
}

impl AppVersion {
    /// Parses and validates `MAJOR.MINOR.PATCH` or `MAJOR.MINOR.PATCH-dev.<N>`.
    pub fn parse(raw: &str) -> Result<Self, &'static str> {
        if raw.is_empty() {
            return Err("version is empty");
        }
        if raw.len() > MAX_VERSION_LEN {
            return Err("version is too long");
        }
        let (core, dev) = match raw.split_once('-') {
            Some((c, rest)) => {
                let num =
                    rest.strip_prefix("dev.").ok_or("version suffix must be '-dev.<number>'")?;
                (c, Some(parse_numeric_part(num)?))
            }
            None => (raw, None),
        };
        let mut nums = core.split('.');
        let major = parse_numeric_part(nums.next().ok_or("version missing major")?)?;
        let minor = parse_numeric_part(nums.next().ok_or("version missing minor")?)?;
        let patch = parse_numeric_part(nums.next().ok_or("version missing patch")?)?;
        if nums.next().is_some() {
            return Err("version core must have exactly three parts");
        }
        Ok(Self { major, minor, patch, dev })
    }
}

fn parse_numeric_part(part: &str) -> Result<u64, &'static str> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return Err("version number must contain only ASCII digits");
    }
    if part.len() > 1 && part.starts_with('0') {
        return Err("version number must not have leading zeros");
    }
    part.parse::<u64>().map_err(|_| "version number overflow")
}

impl Ord for AppVersion {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.dev, other.dev) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => a.cmp(&b),
            })
    }
}

impl PartialOrd for AppVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for AppVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if let Some(n) = self.dev {
            write!(f, "-dev.{n}")?;
        }
        Ok(())
    }
}

impl TryFrom<String> for AppVersion {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<AppVersion> for String {
    fn from(v: AppVersion) -> Self {
        v.to_string()
    }
}

/// Role of an app folder in `/mnt/mmc_ovip_rw/apps/`, decided solely by its ending.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotKind {
    App,
    Bak,
    Stg,
}

impl SlotKind {
    const fn suffix(self) -> &'static str {
        match self {
            Self::App => ".app",
            Self::Bak => ".bak",
            Self::Stg => ".stg",
        }
    }
}

/// Returns `true` if `name` is a valid app slot folder name (matching `[A-Za-z0-9._+-]` and
/// ending with `.app`, `.bak`, or `.stg`).
pub fn is_slot_folder_name(name: &str) -> bool {
    classify_folder_name(name).is_some()
}

/// Classifies an app folder name by its ending (`.app`, `.bak`, or `.stg`), rejecting names
/// outside `[A-Za-z0-9._+-]`.
fn classify_folder_name(name: &str) -> Option<SlotKind> {
    if !is_safe_name(name) {
        return None;
    }
    if name.strip_suffix(".app").is_some_and(|s| !s.is_empty()) {
        Some(SlotKind::App)
    } else if name.strip_suffix(".bak").is_some_and(|s| !s.is_empty()) {
        Some(SlotKind::Bak)
    } else if name.strip_suffix(".stg").is_some_and(|s| !s.is_empty()) {
        Some(SlotKind::Stg)
    } else {
        None
    }
}

/// Kind of app, determining its systemd unit template and exclusivity rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AppKind {
    /// Runs once to perform an action and exits; systemd runs `--release` afterwards.
    Task,
    /// Long-running dashboard on the top screen; at most one runs at a time.
    Top,
    /// Long-running app with a window on the touchscreen; lives on while its window is closed.
    Window,
}

/// Validated metadata for an installed app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppManifest {
    pub id: AppId,
    pub version: AppVersion,
    pub name: String,
    pub icon: Option<String>,
    pub program: String,
    pub kind: AppKind,
    pub on_boot: bool,
    pub on_ignition: bool,
    pub dir: PathBuf,
}

impl AppManifest {
    /// Returns the full path to the app's executable inside its folder.
    pub fn program_path(&self) -> PathBuf {
        self.dir.join(&self.program)
    }

    /// Returns the full path to the app's icon file, if configured.
    pub fn icon_path(&self) -> Option<PathBuf> {
        self.icon.as_deref().map(|name| self.dir.join(name))
    }
}

#[derive(Deserialize)]
struct RawManifest {
    id: AppId,
    version: AppVersion,
    name: String,
    #[serde(default)]
    icon: Option<String>,
    program: String,
    kind: AppKind,
    #[serde(default)]
    on_boot: bool,
    #[serde(default)]
    on_ignition: bool,
}

fn parse_manifest(dir: PathBuf, content: &str) -> Result<AppManifest, String> {
    let raw: RawManifest = toml::from_str(content).map_err(|e| format!("invalid app.toml: {e}"))?;
    let name = raw.name.trim().to_owned();
    if name.is_empty() {
        return Err("app name is empty".to_owned());
    }
    if !is_safe_name(&raw.program) {
        return Err("program must contain only [A-Za-z0-9._+-]".to_owned());
    }
    let icon = match raw.icon {
        Some(ref s) if !s.is_empty() => {
            if !is_safe_name(s) {
                return Err("icon must contain only [A-Za-z0-9._+-]".to_owned());
            }
            Some(s.clone())
        }
        _ => None,
    };
    Ok(AppManifest {
        id: raw.id,
        version: raw.version,
        name,
        icon,
        program: raw.program,
        kind: raw.kind,
        on_boot: raw.on_boot,
        on_ignition: raw.on_ignition,
        dir,
    })
}

/// Reads at most `max_bytes` from `path`.
pub fn read_bounded(path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
    let file = File::open(path).map_err(|e| format!("open failed: {e}"))?;
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read failed: {e}"))?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!("file size exceeds limit {max_bytes}"));
    }
    Ok(bytes)
}

/// Reads and parses `app.toml` inside `dir`, enforcing [`MAX_MANIFEST_BYTES`].
pub fn load_manifest(dir: PathBuf) -> Result<AppManifest, String> {
    let manifest_path = dir.join("app.toml");
    let bytes = read_bounded(&manifest_path, MAX_MANIFEST_BYTES)?;
    let text = std::str::from_utf8(&bytes).map_err(|e| format!("invalid UTF-8: {e}"))?;
    parse_manifest(dir, text)
}

/// Exclusive lock on `<apps_dir>/.lock` shared by every component that moves or removes app
/// folders (`nac-launcher`, `nac-launcher-setup`, `nac-launcher --update`).
pub struct AppsLock {
    _file: File,
}

impl AppsLock {
    /// Tries to acquire the apps lock without blocking.
    ///
    /// Returns `Ok(Some(lock))` when acquired, `Ok(None)` when another process holds the lock, or
    /// `Err` if the lock file cannot be opened (e.g. read-only eMMC or missing directory).
    pub fn try_acquire(apps_dir: &Path) -> io::Result<Option<Self>> {
        let file = open_lock_file(apps_dir)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(err)) => Err(err),
        }
    }

    /// Tries to acquire the apps lock, polling briefly up to `timeout` before returning `Ok(None)`.
    pub fn try_acquire_for(apps_dir: &Path, timeout: Duration) -> io::Result<Option<Self>> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(lock) = Self::try_acquire(apps_dir)? {
                return Ok(Some(lock));
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            thread::sleep(LOCK_POLL_INTERVAL.min(deadline - now));
        }
    }
}

fn open_lock_file(apps_dir: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(apps_dir.join(LOCK_FILE_NAME))
}

/// Outcome of [`scan_apps`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scan {
    /// Winning live `.app` manifests, sorted by [`AppId`].
    pub apps: Vec<AppManifest>,
    /// Highest `.bak` version for each live app that has a backup folder.
    pub backups: BTreeMap<AppId, AppVersion>,
    /// `true` only when the apps lock was acquired, the directory was read without errors, and no
    /// folder was skipped. Callers must not treat missing apps as orphans when `complete` is
    /// `false`.
    pub complete: bool,
}

/// Outcome of [`scan_apps_readonly`]: live `.app` manifests and `.bak` versions from one scan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadOnlyScan {
    pub apps: Vec<AppManifest>,
    pub backups: BTreeMap<AppId, AppVersion>,
}

/// Internal filesystem mutation seam so unit tests can simulate real power cuts and delete
/// failures in the middle of [`install_staged`], [`revert_app`], and [`remove_app_dir`].
trait FsOps {
    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()>;
    fn remove_file(&mut self, path: &Path) -> io::Result<()>;
    fn remove_dir_all(&mut self, path: &Path) -> io::Result<()>;
    fn remove_dir(&mut self, path: &Path) -> io::Result<()>;
    fn fsync_dir(&mut self, dir: &Path);
}

struct RealFs;

impl FsOps for RealFs {
    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }
    fn remove_file(&mut self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }
    fn remove_dir_all(&mut self, path: &Path) -> io::Result<()> {
        fs::remove_dir_all(path)
    }
    fn remove_dir(&mut self, path: &Path) -> io::Result<()> {
        fs::remove_dir(path)
    }
    fn fsync_dir(&mut self, dir: &Path) {
        fsync_dir(dir);
    }
}

fn trailing_number(stem: &str) -> u64 {
    let Some((_, tail)) = stem.rsplit_once('-') else {
        return 0;
    };
    if tail.is_empty() || !tail.bytes().all(|b| b.is_ascii_digit()) {
        return 0;
    }
    tail.parse::<u64>().unwrap_or(0)
}

fn strip_slot_suffix(name: &str) -> &str {
    name.strip_suffix(".app")
        .or_else(|| name.strip_suffix(".bak"))
        .or_else(|| name.strip_suffix(".stg"))
        .unwrap_or(name)
}

struct Candidate {
    manifest: AppManifest,
    stem: String,
    suffix_num: u64,
}

impl Candidate {
    fn cmp_desc(&self, other: &Self) -> Ordering {
        other
            .manifest
            .version
            .cmp(&self.manifest.version)
            .then_with(|| other.suffix_num.cmp(&self.suffix_num))
            .then_with(|| other.stem.cmp(&self.stem))
    }
}

struct DiscoveredSlots {
    apps: BTreeMap<AppId, Vec<Candidate>>,
    baks: BTreeMap<AppId, Vec<Candidate>>,
    complete: bool,
}

fn read_slots(apps_dir: &Path, log: &mut dyn FnMut(fmt::Arguments<'_>)) -> Option<DiscoveredSlots> {
    let entries = match fs::read_dir(apps_dir) {
        Ok(e) => e,
        Err(err) => {
            log(format_args!("cannot read apps directory {}: {err}", apps_dir.display()));
            return None;
        }
    };

    let mut apps_by_id: BTreeMap<AppId, Vec<Candidate>> = BTreeMap::new();
    let mut baks_by_id: BTreeMap<AppId, Vec<Candidate>> = BTreeMap::new();
    let mut complete = true;

    for entry_res in entries {
        let entry = match entry_res {
            Ok(e) => e,
            Err(err) => {
                complete = false;
                log(format_args!("error reading apps directory {}: {err}", apps_dir.display()));
                continue;
            }
        };
        let ft = match entry.file_type() {
            Ok(ft) => ft,
            Err(err) => {
                complete = false;
                log(format_args!("cannot inspect {}: {err}", entry.path().display()));
                continue;
            }
        };
        if !ft.is_dir() {
            if entry.file_name() != LOCK_FILE_NAME {
                complete = false;
            }
            continue;
        }
        let Some(folder_name) = entry.file_name().to_str().map(str::to_owned) else {
            complete = false;
            continue;
        };
        let (is_bak, stem) = match classify_folder_name(&folder_name) {
            Some(SlotKind::Stg) => continue,
            Some(SlotKind::App) => (false, strip_slot_suffix(&folder_name).to_owned()),
            Some(SlotKind::Bak) => (true, strip_slot_suffix(&folder_name).to_owned()),
            None => {
                complete = false;
                log(format_args!(
                    "skipping folder {folder_name:?}: must match [A-Za-z0-9._+-] and end with .app, .bak, or .stg"
                ));
                continue;
            }
        };

        let path = entry.path();
        let manifest_path = path.join("app.toml");
        let manifest = match load_manifest(path) {
            Ok(m) => m,
            Err(err) => {
                complete = false;
                log(format_args!("skipping {}: {err}", manifest_path.display()));
                continue;
            }
        };

        let id = manifest.id.clone();
        let suffix_num = trailing_number(&stem);
        let cand = Candidate { manifest, stem, suffix_num };
        let bucket = if is_bak { &mut baks_by_id } else { &mut apps_by_id };
        bucket.entry(id).or_default().push(cand);
    }

    Some(DiscoveredSlots { apps: apps_by_id, baks: baks_by_id, complete })
}

/// Removes an app directory while deleting `app.toml` last so an interrupted deletion still leaves
/// the folder recognizable by `id` and `version` on the next startup.
fn remove_app_dir_with(ops: &mut dyn FsOps, dir: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    for entry in entries {
        let entry = entry?;
        if entry.file_name() == "app.toml" {
            continue;
        }
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_dir() {
            ops.remove_dir_all(&path)?;
        } else {
            ops.remove_file(&path)?;
        }
    }
    match ops.remove_file(&dir.join("app.toml")) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    ops.remove_dir(dir)
}

/// Picks a free folder path in `apps_dir` with `slot`'s ending, choosing a trailing `-<N>` number
/// strictly higher than every existing folder of the same `(id, version)` regardless of its folder
/// name (ignoring `exclude_name`, the folder being renamed).
fn next_slot_path(
    apps_dir: &Path,
    id: &AppId,
    version: &AppVersion,
    slot: SlotKind,
    exclude_name: Option<&str>,
) -> Result<PathBuf, String> {
    const MAX_ATTEMPTS: u64 = 1000;
    let base_stem = format!("{id}-{version}");
    let suffix = slot.suffix();

    let mut highest: Option<u64> = None;
    if let Ok(entries) = fs::read_dir(apps_dir) {
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if exclude_name == Some(name.as_str()) {
                continue;
            }
            let entry_stem = strip_slot_suffix(&name);
            let name_matches = entry_stem == base_stem
                || entry_stem
                    .strip_prefix(&base_stem)
                    .and_then(|r| r.strip_prefix('-'))
                    .is_some_and(|rest| {
                        !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
                    });
            let manifest_matches = !name_matches
                && entry.file_type().is_ok_and(|ft| ft.is_dir())
                && classify_folder_name(&name).is_some()
                && load_manifest(entry.path()).is_ok_and(|m| &m.id == id && &m.version == version);
            if name_matches || manifest_matches {
                let n = trailing_number(entry_stem).max(1);
                highest = Some(highest.map_or(n, |cur| cur.max(n)));
            }
        }
    }

    let check_free = |candidate: &Path| -> Result<bool, String> {
        match fs::symlink_metadata(candidate) {
            Ok(_) => Ok(false),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(err) => Err(format!("cannot inspect {}: {err}", candidate.display())),
        }
    };

    if highest.is_none() {
        let base = apps_dir.join(format!("{base_stem}{suffix}"));
        if check_free(&base)? {
            return Ok(base);
        }
    }

    let start = highest.unwrap_or(1).saturating_add(1).max(2);
    for offset in 0..MAX_ATTEMPTS {
        let n = start.saturating_add(offset);
        let candidate = apps_dir.join(format!("{base_stem}-{n}{suffix}"));
        if check_free(&candidate)? {
            return Ok(candidate);
        }
    }
    Err(format!("no free {suffix} folder name available for {base_stem}"))
}

/// Shared backup-settling rule used by both [`scan_apps`] and [`install_staged`] once a winning
/// `.app` is live.
///
/// - When `losers` is empty: keeps the best `.bak` (if any) and deletes any older `.bak`.
/// - When `losers` is non-empty: deletes every preexisting `.bak` first (`app.toml` last). If any
///   deletion fails, stops without renaming so the last good version is never lost; the next scan
///   will finish tidying. Otherwise renames `losers[0]` to `.bak` and deletes any further losers.
fn settle(
    ops: &mut dyn FsOps,
    apps_dir: &Path,
    mut losers: Vec<Candidate>,
    mut baks: Vec<Candidate>,
    log: &mut dyn FnMut(fmt::Arguments<'_>),
) -> bool {
    let mut mutated = false;
    losers.sort_by(Candidate::cmp_desc);
    baks.sort_by(Candidate::cmp_desc);

    if losers.is_empty() {
        if baks.len() > 1 {
            for old_bak in baks.drain(1..) {
                match remove_app_dir_with(ops, &old_bak.manifest.dir) {
                    Ok(()) => mutated = true,
                    Err(err) => log(format_args!(
                        "could not remove old backup {}: {err}",
                        old_bak.manifest.dir.display()
                    )),
                }
            }
            if mutated {
                ops.fsync_dir(apps_dir);
            }
        }
        return mutated;
    }

    for old_bak in baks {
        match remove_app_dir_with(ops, &old_bak.manifest.dir) {
            Ok(()) => mutated = true,
            Err(err) => {
                log(format_args!(
                    "could not remove old backup {}: {err}; leaving previous .app for next scan",
                    old_bak.manifest.dir.display()
                ));
                if mutated {
                    ops.fsync_dir(apps_dir);
                }
                return mutated;
            }
        }
    }
    if mutated {
        ops.fsync_dir(apps_dir);
    }

    let mut losers_iter = losers.into_iter();
    if let Some(keep_bak) = losers_iter.next() {
        let exclude = keep_bak.manifest.dir.file_name().and_then(|n| n.to_str());
        match next_slot_path(
            apps_dir,
            &keep_bak.manifest.id,
            &keep_bak.manifest.version,
            SlotKind::Bak,
            exclude,
        ) {
            Ok(dst) => match ops.rename(&keep_bak.manifest.dir, &dst) {
                Ok(()) => mutated = true,
                Err(err) => log(format_args!(
                    "could not move duplicate {} to {}: {err}",
                    keep_bak.manifest.dir.display(),
                    dst.display()
                )),
            },
            Err(err) => log(format_args!(
                "could not pick backup path for {}: {err}",
                keep_bak.manifest.dir.display()
            )),
        }
    }
    for extra in losers_iter {
        match remove_app_dir_with(ops, &extra.manifest.dir) {
            Ok(()) => mutated = true,
            Err(err) => log(format_args!(
                "could not remove extra duplicate {}: {err}",
                extra.manifest.dir.display()
            )),
        }
    }
    if mutated {
        ops.fsync_dir(apps_dir);
    }
    mutated
}

/// Scans `apps_dir` for live `.app` folders, tidies up interrupted updates or reverts when the
/// apps lock can be acquired, and returns [`Scan`] with the winning live [`AppManifest`] for each
/// `id` (sorted by [`AppId`]) and whether the scan was complete.
pub fn scan_apps(apps_dir: &Path, log: &mut dyn FnMut(fmt::Arguments<'_>)) -> Scan {
    scan_apps_with(&mut RealFs, apps_dir, log)
}

fn scan_apps_with(
    ops: &mut dyn FsOps,
    apps_dir: &Path,
    log: &mut dyn FnMut(fmt::Arguments<'_>),
) -> Scan {
    let lock = match AppsLock::try_acquire(apps_dir) {
        Ok(Some(lock)) => Some(lock),
        Ok(None) => {
            log(format_args!(
                "apps folder {} is locked by another operation; scanning read-only",
                apps_dir.display()
            ));
            None
        }
        Err(err) => {
            log(format_args!(
                "could not lock apps folder {}: {err}; scanning read-only",
                apps_dir.display()
            ));
            None
        }
    };

    let Some(DiscoveredSlots { apps: mut apps_by_id, baks: mut baks_by_id, complete: read_ok }) =
        read_slots(apps_dir, log)
    else {
        return Scan { apps: Vec::new(), backups: BTreeMap::new(), complete: false };
    };

    let can_tidy = lock.is_some();
    let mut live = Vec::with_capacity(apps_by_id.len());
    let mut backups = BTreeMap::new();

    for (id, cands) in &mut apps_by_id {
        cands.sort_by(Candidate::cmp_desc);
        let mut iter = cands.drain(..);
        let Some(winner) = iter.next() else {
            continue;
        };
        let losers: Vec<Candidate> = iter.collect();
        let mut baks = baks_by_id.remove(id).unwrap_or_default();
        baks.sort_by(Candidate::cmp_desc);
        let bak_ver = if can_tidy && !losers.is_empty() {
            let demoted_ver = losers[0].manifest.version;
            settle(ops, apps_dir, losers, baks, log);
            Some(demoted_ver)
        } else {
            let existing = baks.first().map(|c| c.manifest.version);
            if can_tidy {
                settle(ops, apps_dir, losers, baks, log);
            }
            existing
        };
        if let Some(ver) = bak_ver {
            backups.insert(id.clone(), ver);
        }
        live.push(winner.manifest);
    }

    for (id, baks) in &baks_by_id {
        if !apps_by_id.contains_key(id) && !baks.is_empty() {
            log(format_args!("ignoring backup for {id} with no live .app folder"));
        }
    }

    drop(lock);
    Scan { apps: live, backups, complete: can_tidy && read_ok }
}

/// Scans `apps_dir` read-only without acquiring [`AppsLock`] or modifying any folders, returning
/// `None` if `apps_dir` cannot be read so callers can preserve existing UI state on failure.
pub fn scan_apps_readonly(
    apps_dir: &Path,
    log: &mut dyn FnMut(fmt::Arguments<'_>),
) -> Option<ReadOnlyScan> {
    let mut slots = read_slots(apps_dir, log)?;
    let mut live = Vec::with_capacity(slots.apps.len());
    let mut backups = BTreeMap::new();
    for (id, cands) in &mut slots.apps {
        cands.sort_by(Candidate::cmp_desc);
        if let Some(winner) = cands.drain(..).next() {
            if let Some(mut baks) = slots.baks.remove(id) {
                baks.sort_by(Candidate::cmp_desc);
                if let Some(bak) = baks.first() {
                    backups.insert(id.clone(), bak.manifest.version);
                }
            }
            live.push(winner.manifest);
        }
    }
    Some(ReadOnlyScan { apps: live, backups })
}

/// Returns the backup [`AppManifest`] for `id` in `apps_dir`, if a `.bak` folder exists.
pub fn find_backup(apps_dir: &Path, id: &AppId) -> Option<AppManifest> {
    let mut noop = |_: fmt::Arguments<'_>| {};
    let mut slots = read_slots(apps_dir, &mut noop)?;
    let mut baks = slots.baks.remove(id)?;
    baks.sort_by(Candidate::cmp_desc);
    baks.into_iter().next().map(|c| c.manifest)
}

/// Validates a staged `.stg` folder, flushes its contents to storage, and installs it atomically
/// without leaving the app absent.
///
/// Validates `staged_dir` (real directory directly inside `apps_dir`, `.stg` ending, valid
/// `app.toml`, existing `program` file) before acquiring [`AppsLock`] or touching any live folder.
/// Once `.stg` has been renamed to `.app`, the new version is live: any follow-up backup-settling
/// error is logged via `log` and left for the next scan rather than returning `Err`.
pub fn install_staged(
    apps_dir: &Path,
    staged_dir: &Path,
    log: &mut dyn FnMut(fmt::Arguments<'_>),
) -> Result<AppManifest, String> {
    install_staged_with(&mut RealFs, apps_dir, staged_dir, LOCK_WAIT, log)
}

fn install_staged_with(
    ops: &mut dyn FsOps,
    apps_dir: &Path,
    staged_dir: &Path,
    lock_wait: Duration,
    log: &mut dyn FnMut(fmt::Arguments<'_>),
) -> Result<AppManifest, String> {
    if staged_dir.parent() != Some(apps_dir) {
        return Err(format!(
            "staged folder {} must live directly inside {}",
            staged_dir.display(),
            apps_dir.display()
        ));
    }
    let meta = fs::symlink_metadata(staged_dir)
        .map_err(|err| format!("cannot inspect staged folder {}: {err}", staged_dir.display()))?;
    if !meta.file_type().is_dir() {
        return Err(format!("staged folder {} must be a real directory", staged_dir.display()));
    }
    let staged_name = staged_dir
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("invalid staged folder path {}", staged_dir.display()))?;
    if classify_folder_name(staged_name) != Some(SlotKind::Stg) {
        return Err(format!("staged folder {staged_name:?} must be a valid .stg folder"));
    }
    let mut manifest = load_manifest(staged_dir.to_path_buf())?;
    if !manifest.program_path().is_file() {
        return Err(format!(
            "staged app {} is missing program {:?}",
            manifest.id, manifest.program
        ));
    }

    let _lock = AppsLock::try_acquire_for(apps_dir, lock_wait)
        .map_err(|err| format!("could not lock {}: {err}", apps_dir.display()))?
        .ok_or_else(|| "another operation is running".to_owned())?;

    let mut noop = |_: fmt::Arguments<'_>| {};
    let mut slots = read_slots(apps_dir, &mut noop)
        .ok_or_else(|| format!("cannot read apps directory {}", apps_dir.display()))?;
    let old_live = slots.apps.remove(&manifest.id).unwrap_or_default();
    let old_baks = slots.baks.remove(&manifest.id).unwrap_or_default();

    fsync_tree(staged_dir)
        .map_err(|err| format!("flush staged folder {} failed: {err}", staged_dir.display()))?;

    let new_app_path = next_slot_path(
        apps_dir,
        &manifest.id,
        &manifest.version,
        SlotKind::App,
        Some(staged_name),
    )?;
    ops.rename(staged_dir, &new_app_path).map_err(|err| {
        format!("rename {} -> {} failed: {err}", staged_dir.display(), new_app_path.display())
    })?;
    ops.fsync_dir(apps_dir);

    // The new version is now live; settle backup folders using the exact same rule as `scan_apps`.
    settle(ops, apps_dir, old_live, old_baks, log);

    manifest.dir = new_app_path;
    Ok(manifest)
}

/// Swaps `id`'s `.bak` and `.app` folders on disk without ever leaving the app absent.
///
/// The caller must stop `nac-app-<id>.service` before calling this function.
pub fn revert_app(apps_dir: &Path, id: &AppId) -> Result<AppManifest, String> {
    revert_app_with(&mut RealFs, apps_dir, id, LOCK_WAIT)
}

fn revert_app_with(
    ops: &mut dyn FsOps,
    apps_dir: &Path,
    id: &AppId,
    lock_wait: Duration,
) -> Result<AppManifest, String> {
    let _lock = AppsLock::try_acquire_for(apps_dir, lock_wait)
        .map_err(|err| format!("could not lock {}: {err}", apps_dir.display()))?
        .ok_or_else(|| "another operation is running".to_owned())?;

    let mut noop = |_: fmt::Arguments<'_>| {};
    let Some(mut slots) = read_slots(apps_dir, &mut noop) else {
        return Err(format!("cannot read apps directory {}", apps_dir.display()));
    };
    let mut live_list =
        slots.apps.remove(id).ok_or_else(|| format!("no live .app found for {id}"))?;
    let mut bak_list =
        slots.baks.remove(id).ok_or_else(|| format!("no .bak backup found for {id}"))?;
    live_list.sort_by(Candidate::cmp_desc);
    bak_list.sort_by(Candidate::cmp_desc);

    let live =
        live_list.into_iter().next().ok_or_else(|| format!("no live .app found for {id}"))?;
    let mut bak =
        bak_list.into_iter().next().ok_or_else(|| format!("no .bak backup found for {id}"))?;

    let bak_name = bak.manifest.dir.file_name().and_then(|n| n.to_str()).map(str::to_owned);
    let new_live_path = next_slot_path(
        apps_dir,
        &bak.manifest.id,
        &bak.manifest.version,
        SlotKind::App,
        bak_name.as_deref(),
    )?;
    ops.rename(&bak.manifest.dir, &new_live_path).map_err(|err| {
        format!(
            "rename {} -> {} failed: {err}",
            bak.manifest.dir.display(),
            new_live_path.display()
        )
    })?;
    ops.fsync_dir(apps_dir);

    let live_name = live.manifest.dir.file_name().and_then(|n| n.to_str()).map(str::to_owned);
    let new_bak_path = match next_slot_path(
        apps_dir,
        &live.manifest.id,
        &live.manifest.version,
        SlotKind::Bak,
        live_name.as_deref(),
    ) {
        Ok(p) => p,
        Err(err) => {
            let _ = ops.rename(&new_live_path, &bak.manifest.dir);
            ops.fsync_dir(apps_dir);
            return Err(err);
        }
    };
    if let Err(err) = ops.rename(&live.manifest.dir, &new_bak_path) {
        let _ = ops.rename(&new_live_path, &bak.manifest.dir);
        ops.fsync_dir(apps_dir);
        return Err(format!(
            "rename {} -> {} failed: {err}",
            live.manifest.dir.display(),
            new_bak_path.display()
        ));
    }
    ops.fsync_dir(apps_dir);

    bak.manifest.dir = new_live_path;
    Ok(bak.manifest)
}

/// Recursively flushes every regular file and subdirectory in `dir` to storage before promoting a
/// staged `.stg` folder to `.app`.
fn fsync_tree(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        let path = entry.path();
        if ft.is_dir() {
            fsync_tree(&path)?;
        } else if ft.is_file() {
            #[cfg(unix)]
            File::open(&path)?.sync_all()?;
            #[cfg(not(unix))]
            OpenOptions::new().write(true).open(&path)?.sync_all()?;
        }
    }
    fsync_dir(dir);
    Ok(())
}

/// Recovers an interrupted `launcher/glibc` directory swap left by a power cut, or removes a
/// stray `.glibc.old` backup when `glibc` is already present and no launcher update is pending
/// confirmation (`.nac-launcher.prev` absent).
pub fn recover_interrupted_glibc(launcher_dir: &Path) {
    let live = launcher_dir.join("glibc");
    let backup = launcher_dir.join(".glibc.old");
    if !backup.is_dir() {
        return;
    }
    if !live.exists() {
        let _ = fs::rename(&backup, &live);
        fsync_dir(launcher_dir);
    } else if !launcher_dir.join(".nac-launcher.prev").exists() {
        let _ = fs::remove_dir_all(&backup);
        fsync_dir(launcher_dir);
    }
}

/// Confirms a pending launcher update by deleting `.nac-launcher.prev` and `.glibc.old` and
/// flushing `launcher_dir`.
pub fn confirm_launcher_update(launcher_dir: &Path) {
    let prev = launcher_dir.join(".nac-launcher.prev");
    if prev.exists() {
        let _ = fs::remove_file(&prev);
    }
    let glibc_old = launcher_dir.join(".glibc.old");
    if glibc_old.exists() {
        let _ = fs::remove_dir_all(&glibc_old);
    }
    fsync_dir(launcher_dir);
}

/// Restores `.nac-launcher.prev` -> `nac-launcher` and (if present) `.glibc.old` -> `glibc`.
///
/// Returns `Ok(true)` if `.nac-launcher.prev` was restored, or `Ok(false)` if no previous binary
/// existed.
pub fn rollback_launcher_update(launcher_dir: &Path) -> io::Result<bool> {
    let prev = launcher_dir.join(".nac-launcher.prev");
    if !prev.is_file() {
        return Ok(false);
    }
    let glibc_old = launcher_dir.join(".glibc.old");
    if glibc_old.is_dir() {
        let live_glibc = launcher_dir.join("glibc");
        let stale_glibc = launcher_dir.join(".glibc.bad");
        if stale_glibc.exists() {
            let _ = fs::remove_dir_all(&stale_glibc);
        }
        if live_glibc.exists() {
            fs::rename(&live_glibc, &stale_glibc)?;
            fsync_dir(launcher_dir);
        }
        if let Err(err) = fs::rename(&glibc_old, &live_glibc) {
            if stale_glibc.exists() && !live_glibc.exists() {
                let _ = fs::rename(&stale_glibc, &live_glibc);
                fsync_dir(launcher_dir);
            }
            return Err(err);
        }
        fsync_dir(launcher_dir);
        if stale_glibc.exists() {
            let _ = fs::remove_dir_all(&stale_glibc);
            fsync_dir(launcher_dir);
        }
    }
    fs::rename(&prev, launcher_dir.join("nac-launcher"))?;
    fsync_dir(launcher_dir);
    Ok(true)
}

/// Flushes directory metadata to storage on Unix (best-effort no-op on other platforms).
pub fn fsync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

    fn temp_apps_dir(label: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, AtomicOrdering::Relaxed);
        let dir = std::env::temp_dir().join(format!("nac_apps_{label}_{}_{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_app_folder(apps_dir: &Path, folder: &str, id: &str, version: &str) -> PathBuf {
        let dir = apps_dir.join(folder);
        fs::create_dir_all(&dir).unwrap();
        let toml = format!(
            "id = \"{id}\"\nversion = \"{version}\"\nname = \"App {id} {version}\"\n\
             program = \"{id}\"\nkind = \"top\"\n"
        );
        fs::write(dir.join("app.toml"), toml).unwrap();
        fs::write(dir.join(id), b"bin").unwrap();
        dir
    }

    fn scan(apps_dir: &Path) -> (Scan, Vec<String>) {
        let mut logs = Vec::new();
        let res = scan_apps(apps_dir, &mut |args| logs.push(args.to_string()));
        (res, logs)
    }

    /// Fault-injecting `FsOps` that fails on a chosen operation (simulating power cuts or I/O
    /// errors in the middle of the real functions) and records deleted file names.
    struct FaultFs {
        fail_rename_at: Option<usize>,
        fail_remove_at: Option<usize>,
        renames: usize,
        removes: usize,
        deleted_names: Vec<String>,
    }

    impl FaultFs {
        fn new() -> Self {
            Self {
                fail_rename_at: None,
                fail_remove_at: None,
                renames: 0,
                removes: 0,
                deleted_names: Vec::new(),
            }
        }
    }

    impl FsOps for FaultFs {
        fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
            self.renames += 1;
            if self.fail_rename_at == Some(self.renames) {
                return Err(io::Error::other("injected rename failure"));
            }
            fs::rename(from, to)
        }
        fn remove_file(&mut self, path: &Path) -> io::Result<()> {
            self.removes += 1;
            if self.fail_remove_at == Some(self.removes) {
                return Err(io::Error::other("injected remove failure"));
            }
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                self.deleted_names.push(name.to_owned());
            }
            fs::remove_file(path)
        }
        fn remove_dir_all(&mut self, path: &Path) -> io::Result<()> {
            self.removes += 1;
            if self.fail_remove_at == Some(self.removes) {
                return Err(io::Error::other("injected remove_dir_all failure"));
            }
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                self.deleted_names.push(name.to_owned());
            }
            fs::remove_dir_all(path)
        }
        fn remove_dir(&mut self, path: &Path) -> io::Result<()> {
            fs::remove_dir(path)
        }
        fn fsync_dir(&mut self, dir: &Path) {
            fsync_dir(dir);
        }
    }

    #[test]
    fn app_id_rejects_invalid_and_reserved_launcher() {
        assert!(AppId::parse("van-diesel").is_ok());
        assert!(AppId::parse("app01").is_ok());
        assert!(AppId::parse("launcher").is_err());
        assert!(AppId::parse("").is_err());
        assert!(AppId::parse("-leading").is_err());
        assert!(AppId::parse("Upper").is_err());
        assert!(AppId::parse("a/b").is_err());
        assert!(AppId::parse("a_b").is_err());
    }

    #[test]
    fn app_version_supports_semver_and_dev_number_only() {
        let v = |s| AppVersion::parse(s).unwrap();
        assert!(v("0.1.0") < v("0.2.0-dev.9"));
        assert!(v("0.2.0-dev.9") < v("0.2.0-dev.10"));
        assert!(v("0.2.0-dev.57") < v("0.2.0-dev.58"));
        assert!(v("0.2.0-dev.58") < v("0.2.0"));
        assert!(v("0.2.0") < v("0.10.0"));
        assert!(v("0.10.0") < v("1.0.0"));
        assert_eq!(v("0.2.0-dev.57").to_string(), "0.2.0-dev.57");

        assert!(AppVersion::parse("").is_err());
        assert!(AppVersion::parse("0.2").is_err());
        assert!(AppVersion::parse("0.2.0.1").is_err());
        assert!(AppVersion::parse("01.2.0").is_err());
        assert!(AppVersion::parse("0.2.0-alpha.1").is_err());
        assert!(AppVersion::parse("0.2.0-dev.").is_err());
        assert!(AppVersion::parse("0.2.0-dev.01").is_err());
    }

    #[test]
    fn unsafe_folder_and_program_names_are_rejected_and_mark_scan_incomplete() {
        let dir = temp_apps_dir("unsafe_names");
        write_app_folder(&dir, "Van Diesel.app", "van-diesel", "0.2.0");
        write_app_folder(&dir, "bad%name.app", "bad-pct", "0.2.0");
        write_app_folder(&dir, "good-0.2.0.app", "good-app", "0.2.0");

        let (res, logs) = scan(&dir);
        assert!(!res.complete);
        assert_eq!(res.apps.len(), 1);
        assert_eq!(res.apps[0].id, AppId::parse("good-app").unwrap());
        assert!(logs.iter().any(|l| l.contains("Van Diesel.app")));
        assert!(logs.iter().any(|l| l.contains("bad%name.app")));

        let bad_prog = "id = \"x\"\nversion = \"0.1.0\"\nname = \"X\"\nprogram = \"my app%1\"\nkind = \"task\"\n";
        assert!(parse_manifest(PathBuf::from("/apps/x.app"), bad_prog).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unreadable_apps_dir_returns_empty_and_incomplete() {
        let dir = temp_apps_dir("unreadable");
        let not_a_dir = dir.join("not-a-dir");
        fs::write(&not_a_dir, b"file").unwrap();
        let (res, logs) = scan(&not_a_dir);
        assert!(res.apps.is_empty());
        assert!(!res.complete);
        assert!(!logs.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_staged_refuses_bad_packages_external_paths_and_busy_lock() {
        let dir = temp_apps_dir("refusals");
        let outside = temp_apps_dir("outside");
        write_app_folder(&dir, "van-diesel-0.2.0.app", "van-diesel", "0.2.0");
        let mut noop = |_: fmt::Arguments<'_>| {};

        // External staged folder refused.
        let ext_stg = write_app_folder(&outside, "van-diesel-0.3.0.stg", "van-diesel", "0.3.0");
        assert!(install_staged(&dir, &ext_stg, &mut noop).is_err());

        // Reserved id = "launcher" refused.
        let bad_id = dir.join("bad-0.3.0.stg");
        fs::create_dir_all(&bad_id).unwrap();
        fs::write(
            bad_id.join("app.toml"),
            "id = \"launcher\"\nversion = \"0.3.0\"\nname = \"Bad\"\nprogram = \"x\"\nkind = \"top\"\n",
        )
        .unwrap();
        fs::write(bad_id.join("x"), b"bin").unwrap();
        assert!(install_staged(&dir, &bad_id, &mut noop).is_err());

        // Bad version refused.
        let bad_ver = dir.join("badver.stg");
        fs::create_dir_all(&bad_ver).unwrap();
        fs::write(
            bad_ver.join("app.toml"),
            "id = \"van-diesel\"\nversion = \"not-a-ver\"\nname = \"Bad\"\nprogram = \"van-diesel\"\nkind = \"top\"\n",
        )
        .unwrap();
        fs::write(bad_ver.join("van-diesel"), b"bin").unwrap();
        assert!(install_staged(&dir, &bad_ver, &mut noop).is_err());

        // Missing program binary refused.
        let no_bin = dir.join("nobin.stg");
        fs::create_dir_all(&no_bin).unwrap();
        fs::write(
            no_bin.join("app.toml"),
            "id = \"van-diesel\"\nversion = \"0.3.0\"\nname = \"NoBin\"\nprogram = \"van-diesel\"\nkind = \"top\"\n",
        )
        .unwrap();
        assert!(install_staged(&dir, &no_bin, &mut noop).is_err());

        // Busy lock returns "another operation is running" after bounded wait.
        let good_stg = write_app_folder(&dir, "van-diesel-0.3.0.stg", "van-diesel", "0.3.0");
        let _lock = AppsLock::try_acquire(&dir).unwrap().unwrap();
        let err =
            install_staged_with(&mut RealFs, &dir, &good_stg, Duration::from_millis(60), &mut noop)
                .unwrap_err();
        assert!(err.contains("another operation is running"), "got: {err}");
        assert!(dir.join("van-diesel-0.2.0.app").is_dir());

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn install_staged_cuts_after_revert_and_delete_failure_preserve_last_good_version() {
        let dir = temp_apps_dir("cut_after_revert");
        let id = AppId::parse("van-diesel").unwrap();
        // Start with 0.2.0 live and 0.1.0 bak, then revert -> 0.1.0 live, 0.2.0 bak (bad).
        write_app_folder(&dir, "van-diesel-0.2.0.app", "van-diesel", "0.2.0");
        write_app_folder(&dir, "van-diesel-0.1.0.bak", "van-diesel", "0.1.0");
        revert_app(&dir, &id).unwrap();

        // Install 0.3.0, injecting a deletion failure on the preexisting 0.2.0.bak!
        // Because `.stg -> .app` already ran, install_staged returns Ok (0.3.0 live), logs the
        // leftover, and does NOT rename 0.1.0.app until 0.2.0.bak is gone.
        let stg = write_app_folder(&dir, "van-diesel-0.3.0.stg", "van-diesel", "0.3.0");
        let mut fault = FaultFs::new();
        fault.fail_remove_at = Some(1);
        let mut logs = Vec::new();
        let installed =
            install_staged_with(&mut fault, &dir, &stg, Duration::from_secs(1), &mut |a| {
                logs.push(a.to_string())
            })
            .unwrap();
        assert_eq!(installed.version, AppVersion::parse("0.3.0").unwrap());
        assert!(dir.join("van-diesel-0.3.0.app").is_dir());
        assert!(dir.join("van-diesel-0.1.0.app").is_dir());
        assert!(dir.join("van-diesel-0.2.0.bak").is_dir());
        assert!(logs.iter().any(|l| l.contains("could not remove old backup")));

        // Next startup scan finishes tidying: deletes bad 0.2.0.bak and keeps good 0.1.0.bak!
        let (res, _) = scan(&dir);
        assert!(res.complete);
        assert_eq!(res.apps.len(), 1);
        assert_eq!(res.apps[0].version, AppVersion::parse("0.3.0").unwrap());
        assert!(dir.join("van-diesel-0.1.0.bak").is_dir());
        assert!(!dir.join("van-diesel-0.2.0.bak").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_staged_cut_before_moving_old_app_to_bak_recovers_on_next_scan() {
        let dir = temp_apps_dir("cut_rename2");
        let id = AppId::parse("van-diesel").unwrap();
        write_app_folder(&dir, "van-diesel-0.2.0.app", "van-diesel", "0.2.0");
        write_app_folder(&dir, "van-diesel-0.1.0.bak", "van-diesel", "0.1.0");
        let stg = write_app_folder(&dir, "van-diesel-0.3.0.stg", "van-diesel", "0.3.0");

        // Fail rename #2 (0.2.0.app -> 0.2.0.bak) after 0.3.0.app is live and 0.1.0.bak deleted.
        let mut fault = FaultFs::new();
        fault.fail_rename_at = Some(2);
        let mut logs = Vec::new();
        let installed =
            install_staged_with(&mut fault, &dir, &stg, Duration::from_secs(1), &mut |a| {
                logs.push(a.to_string())
            })
            .unwrap();
        assert_eq!(installed.version, AppVersion::parse("0.3.0").unwrap());
        assert!(!dir.join("van-diesel-0.1.0.bak").exists());
        assert!(dir.join("van-diesel-0.2.0.app").is_dir());
        assert!(!logs.is_empty());

        // Next scan moves 0.2.0.app -> 0.2.0.bak cleanly.
        let (res, _) = scan(&dir);
        assert!(res.complete);
        assert_eq!(res.apps[0].version, AppVersion::parse("0.3.0").unwrap());
        assert_eq!(find_backup(&dir, &id).unwrap().version, AppVersion::parse("0.2.0").unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_staged_with_no_live_app_keeps_preexisting_bak() {
        let dir = temp_apps_dir("no_losers_keep_bak");
        let id = AppId::parse("van-diesel").unwrap();
        write_app_folder(&dir, "van-diesel-0.1.0.bak", "van-diesel", "0.1.0");
        let stg = write_app_folder(&dir, "van-diesel-0.2.0.stg", "van-diesel", "0.2.0");
        let mut noop = |_: fmt::Arguments<'_>| {};

        let installed = install_staged(&dir, &stg, &mut noop).unwrap();
        assert_eq!(installed.version, AppVersion::parse("0.2.0").unwrap());
        assert_eq!(find_backup(&dir, &id).unwrap().version, AppVersion::parse("0.1.0").unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn revert_app_cut_on_second_rename_and_full_roundtrip() {
        let dir = temp_apps_dir("revert_cut");
        let id = AppId::parse("van-diesel").unwrap();
        write_app_folder(&dir, "van-diesel-0.2.0.app", "van-diesel", "0.2.0");
        write_app_folder(&dir, "van-diesel-0.1.0.bak", "van-diesel", "0.1.0");

        // Fail rename #2 in real revert_app -> rolls back cleanly to 0.2.0 live + 0.1.0 bak.
        let mut fault = FaultFs::new();
        fault.fail_rename_at = Some(2);
        assert!(revert_app_with(&mut fault, &dir, &id, Duration::from_secs(1)).is_err());
        assert!(dir.join("van-diesel-0.2.0.app").is_dir());
        assert!(dir.join("van-diesel-0.1.0.bak").is_dir());

        // Real revert succeeds (0.2.0 -> 0.1.0), and second revert goes forward again (0.1.0 -> 0.2.0).
        let rev = revert_app(&dir, &id).unwrap();
        assert_eq!(rev.version, AppVersion::parse("0.1.0").unwrap());
        let fwd = revert_app(&dir, &id).unwrap();
        assert_eq!(fwd.version, AppVersion::parse("0.2.0").unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn locked_apps_dir_scans_read_only_and_marks_incomplete() {
        let dir = temp_apps_dir("locked_scan");
        write_app_folder(&dir, "van-diesel-0.3.0.app", "van-diesel", "0.3.0");
        write_app_folder(&dir, "van-diesel-0.2.0.app", "van-diesel", "0.2.0");

        let _lock = AppsLock::try_acquire(&dir).unwrap().unwrap();
        let (res, logs) = scan(&dir);
        assert!(!res.complete);
        assert_eq!(res.apps.len(), 1);
        assert_eq!(res.apps[0].version, AppVersion::parse("0.3.0").unwrap());
        assert!(dir.join("van-diesel-0.2.0.app").is_dir());
        assert!(logs.iter().any(|l| l.contains("read-only")));

        drop(_lock);
        let (res2, _) = scan(&dir);
        assert!(res2.complete);
        assert!(!dir.join("van-diesel-0.2.0.app").exists());
        assert!(dir.join("van-diesel-0.2.0.bak").is_dir());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_app_dir_deletes_app_toml_strictly_last() {
        let dir = temp_apps_dir("remove_order");
        let app_dir = write_app_folder(&dir, "van-diesel-0.1.0.bak", "van-diesel", "0.1.0");
        fs::write(app_dir.join("zzz-extra"), b"data").unwrap();
        fs::create_dir_all(app_dir.join("sub")).unwrap();
        fs::write(app_dir.join("sub").join("nested"), b"nested").unwrap();

        let mut fault = FaultFs::new();
        remove_app_dir_with(&mut fault, &app_dir).unwrap();
        assert!(!app_dir.exists());
        assert_eq!(fault.deleted_names.last().map(String::as_str), Some("app.toml"));
        assert!(fault.deleted_names.len() >= 4);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn next_slot_path_checks_all_folders_of_same_id_and_version_regardless_of_name() {
        let dir = temp_apps_dir("arbitrary_slot");
        let id = AppId::parse("van-diesel").unwrap();
        let ver = AppVersion::parse("0.2.0").unwrap();
        write_app_folder(&dir, "custom-name-7.app", "van-diesel", "0.2.0");

        let next = next_slot_path(&dir, &id, &ver, SlotKind::App, None).unwrap();
        let stem = strip_slot_suffix(next.file_name().unwrap().to_str().unwrap());
        assert_eq!(trailing_number(stem), 8);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recover_interrupted_glibc_restores_backup_or_cleans_stray_old() {
        let dir = temp_apps_dir("glibc_recover");
        let live = dir.join("glibc");
        let old = dir.join(".glibc.old");

        // Power cut left `.glibc.old` without `glibc` -> restored to `glibc`.
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("ld-linux.so.3"), b"ld").unwrap();
        recover_interrupted_glibc(&dir);
        assert!(live.join("ld-linux.so.3").is_file());
        assert!(!old.exists());

        // Stray `.glibc.old` when `glibc` already exists -> `.glibc.old` removed.
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("old"), b"old").unwrap();
        recover_interrupted_glibc(&dir);
        assert!(live.join("ld-linux.so.3").is_file());
        assert!(!old.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
