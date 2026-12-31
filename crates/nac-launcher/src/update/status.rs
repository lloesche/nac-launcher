//! RAM-only progress, cached manifest, and lock files under `/run/nac-launcher/`.
//!
//! All files live in tmpfs (never on eMMC) and are replaced atomically via temp file + rename so
//! the launcher never observes a half-written status or manifest.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use nac_app::runtime::write_atomic;
use nac_apps::{AppId, read_bounded};
use serde::{Deserialize, Serialize};

use crate::update::manifest::{MAX_MANIFEST_BYTES, UpdateManifest, validate_manifest};

/// Status file written by `nac-update@.service` and polled by `nac-launcher`.
pub const UPDATE_STATUS_FILE: &str = "update-status.toml";

/// Verified manifest cached for the current boot after a successful check.
pub const UPDATE_MANIFEST_FILE: &str = "update-manifest.toml";

/// Lock file held exclusively by `nac-update@.service` while an operation runs.
pub const UPDATE_LOCK_FILE: &str = "update.lock";

/// Maximum byte size accepted when reading `update-status.toml`.
const MAX_STATUS_BYTES: usize = 4 * 1024;

/// Which update operation the worker is running or last finished.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "lowercase")]
pub enum UpdateOp {
    Check,
    Launcher,
    App(AppId),
    Revert(AppId),
}

/// Phase reported by the worker inside [`UpdateStatus`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdatePhase {
    Checking,
    Downloading,
    Verifying,
    Installing,
    Reverting,
    Done,
    Error,
}

impl UpdatePhase {
    /// Returns `true` when the operation has reached a terminal state (`Done` or `Error`).
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Error)
    }
}

/// Snapshot persisted atomically to `/run/nac-launcher/update-status.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateStatus {
    pub op: UpdateOp,
    pub phase: UpdatePhase,
    #[serde(default)]
    pub percent: Option<u8>,
    #[serde(default)]
    pub message: String,
}

/// Path to `update-status.toml` inside `runtime_dir`.
pub fn status_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join(UPDATE_STATUS_FILE)
}

/// Path to `update-manifest.toml` inside `runtime_dir`.
pub fn manifest_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join(UPDATE_MANIFEST_FILE)
}

/// Path to `update.lock` inside `runtime_dir`.
pub fn lock_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join(UPDATE_LOCK_FILE)
}

/// Atomically writes `status` to `<runtime_dir>/update-status.toml`.
pub fn write_status(runtime_dir: &Path, status: &UpdateStatus) -> io::Result<()> {
    let text = toml::to_string(status)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    write_atomic(&status_path(runtime_dir), text.as_bytes(), false)
}

/// Deletes `<runtime_dir>/update-status.toml` before starting a new update job so stale terminal
/// status from a previous run cannot be mistaken for completion of the new job.
pub fn remove_status(runtime_dir: &Path) {
    let _ = fs::remove_file(status_path(runtime_dir));
}

/// Reads `<runtime_dir>/update-status.toml`, returning `None` if missing, oversized, or corrupt.
pub fn read_status(runtime_dir: &Path) -> Option<UpdateStatus> {
    let text = read_bounded_utf8(&status_path(runtime_dir), MAX_STATUS_BYTES)?;
    toml::from_str(&text).ok()
}

/// Atomically caches a signature-verified manifest in `<runtime_dir>/update-manifest.toml`.
pub fn write_cached_manifest(runtime_dir: &Path, manifest: &UpdateManifest) -> io::Result<()> {
    let text = toml::to_string(manifest)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    write_atomic(&manifest_path(runtime_dir), text.as_bytes(), false)
}

/// Loads and re-validates `<runtime_dir>/update-manifest.toml`, returning `None` if missing or invalid.
pub fn read_cached_manifest(runtime_dir: &Path) -> Option<UpdateManifest> {
    let text = read_bounded_utf8(&manifest_path(runtime_dir), MAX_MANIFEST_BYTES)?;
    let manifest: UpdateManifest = toml::from_str(&text).ok()?;
    validate_manifest(&manifest).ok()?;
    Some(manifest)
}

fn read_bounded_utf8(path: &Path, max_bytes: usize) -> Option<String> {
    let bytes = read_bounded(path, max_bytes as u64).ok()?;
    String::from_utf8(bytes).ok()
}

/// Exclusive non-blocking lock held by the update worker to serialize all operations and ignore
/// double-taps.
pub struct UpdateLock {
    _file: File,
}

impl UpdateLock {
    /// Tries to acquire the exclusive update lock without blocking.
    ///
    /// Returns `Ok(Some(lock))` if acquired, `Ok(None)` if another worker already holds it.
    pub fn try_acquire(runtime_dir: &Path) -> io::Result<Option<Self>> {
        fs::create_dir_all(runtime_dir)?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(lock_path(runtime_dir))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(err)) => Err(err),
        }
    }

    /// Acquires the exclusive lock, retrying briefly if a short shared-lock liveness probe is in
    /// progress, while still returning `Ok(None)` promptly when another worker holds the lock.
    pub fn try_acquire_worker(runtime_dir: &Path) -> io::Result<Option<Self>> {
        for attempt in 0..4 {
            if let Some(lock) = Self::try_acquire(runtime_dir)? {
                return Ok(Some(lock));
            }
            if attempt < 3 {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        Ok(None)
    }

    /// Non-destructively probes whether a worker currently holds the exclusive update lock using
    /// a shared lock (never takes exclusive ownership).
    pub fn is_held(runtime_dir: &Path) -> bool {
        let Ok(file) = OpenOptions::new().read(true).open(lock_path(runtime_dir)) else {
            return false;
        };
        matches!(file.try_lock_shared(), Err(fs::TryLockError::WouldBlock))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static DIR_SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_runtime(label: &str) -> PathBuf {
        let id = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir()
            .join(format!("nac-update-status-{label}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn status_round_trips_removes_and_corrupt_file_returns_none() {
        let dir = temp_runtime("roundtrip");
        let status = UpdateStatus {
            op: UpdateOp::App(AppId::parse("van-diesel").unwrap()),
            phase: UpdatePhase::Downloading,
            percent: Some(40),
            message: String::new(),
        };
        write_status(&dir, &status).unwrap();
        assert_eq!(read_status(&dir), Some(status));

        remove_status(&dir);
        assert_eq!(read_status(&dir), None);

        fs::write(status_path(&dir), b"not valid toml ====").unwrap();
        assert_eq!(read_status(&dir), None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lock_prevents_concurrent_runs_and_releases_on_drop() {
        let dir = temp_runtime("lock");
        assert!(!UpdateLock::is_held(&dir));
        let first = UpdateLock::try_acquire(&dir).unwrap();
        assert!(first.is_some());
        assert!(UpdateLock::is_held(&dir));
        assert!(UpdateLock::try_acquire(&dir).unwrap().is_none());

        drop(first);
        assert!(!UpdateLock::is_held(&dir));
        assert!(UpdateLock::try_acquire(&dir).unwrap().is_some());

        let _ = fs::remove_dir_all(&dir);
    }
}
