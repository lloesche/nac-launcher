//! Crash-safe, rate-limited TOML document store backed by a dedicated background writer thread.
//!
//! Writes go to a temporary file beside the target, are flushed (`sync_all`), renamed over the
//! target, and the parent directory is flushed on Unix. Changes are written at once, at most once
//! a minute (including retries after write failures), skipped when nothing changed, and tried one
//! last time when the store is dropped (bounded to one second so a stalled disk cannot wedge
//! shutdown).

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde::de::DeserializeOwned;

/// Persistent settings directory on the unit (`/mnt/mmc_ovip_rw/settings`).
pub const SETTINGS_DIR: &str = "/mnt/mmc_ovip_rw/settings";

/// Minimum interval between consecutive background disk writes (1 minute).
const WRITE_COOLDOWN: Duration = Duration::from_secs(60);

/// Maximum time [`Store::drop`] waits for the background writer thread to flush and exit.
const DROP_WAIT_LIMIT: Duration = Duration::from_millis(400);

struct Shared {
    pending: Option<Vec<u8>>,
    last_written: Option<Vec<u8>>,
    last_attempt: Option<Instant>,
    failed: bool,
    closing: bool,
    done: bool,
}

/// Persistent single-document TOML store.
pub struct Store<T> {
    value: T,
    shared: Option<Arc<(Mutex<Shared>, Condvar)>>,
    worker: Option<JoinHandle<()>>,
}

impl<T: Serialize + DeserializeOwned + Default> Store<T> {
    /// Opens the app's persistent TOML document at `/mnt/mmc_ovip_rw/settings/<id>.toml`.
    ///
    /// The app's `id` comes from `NAC_APP_ID` (set by the launcher). When `NAC_APP_ID` is unset or
    /// invalid (for example when running a binary by hand), logs that and keeps settings in memory
    /// only. Missing, unreadable, or corrupt files are logged and fall back to `T::default()`.
    pub fn open() -> Self {
        let app_id = crate::process::detect_app_id();
        Self::open_for_id(app_id.as_deref(), Path::new(SETTINGS_DIR), WRITE_COOLDOWN)
    }

    fn open_for_id(app_id: Option<&str>, settings_dir: &Path, cooldown: Duration) -> Self {
        match store_path_for(app_id, settings_dir) {
            Some(path) => Self::open_at(path, cooldown),
            None => {
                crate::process::log(format_args!(
                    "nac-app: {} not set; keeping settings in memory only",
                    crate::process::APP_ID_ENV
                ));
                Self::in_memory(T::default())
            }
        }
    }

    /// Opens a persistent TOML document at `path` with the default 60-second write cooldown.
    ///
    /// Missing, unreadable, or corrupt files are logged and fall back to `T::default()`.
    pub fn open_path(path: PathBuf) -> Self {
        Self::open_at(path, WRITE_COOLDOWN)
    }

    /// Creates an in-memory store for tests: nothing is read from or written to disk.
    pub fn in_memory(value: T) -> Self {
        Self { value, shared: None, worker: None }
    }

    /// Opens a store at an explicit path with a configurable write cooldown (for tests).
    pub(crate) fn open_at(path: PathBuf, cooldown: Duration) -> Self {
        let value = load_toml(&path).unwrap_or_default();
        let initial_bytes = toml::to_string_pretty(&value).ok().map(String::into_bytes);
        let shared = Arc::new((
            Mutex::new(Shared {
                pending: None,
                last_written: initial_bytes,
                last_attempt: None,
                failed: false,
                closing: false,
                done: false,
            }),
            Condvar::new(),
        ));
        let worker_path = path;
        let worker_shared = Arc::clone(&shared);
        let worker = match thread::Builder::new()
            .name("nac-store".into())
            .spawn(move || writer_loop(&worker_path, &worker_shared, cooldown))
        {
            Ok(h) => Some(h),
            Err(err) => {
                crate::process::log(format_args!(
                    "nac-app: store worker thread spawn failed: {err}"
                ));
                if let Ok(mut s) = shared.0.lock() {
                    s.failed = true;
                    s.done = true;
                }
                None
            }
        };
        Self { value, shared: Some(shared), worker }
    }

    /// Returns the current in-memory document.
    pub fn get(&self) -> &T {
        &self.value
    }

    /// Modifies the document and queues a background atomic write.
    ///
    /// Always queues the serialized snapshot; the worker compares against `last_written` right
    /// before writing so a `change(B)` followed by `change(A)` while `B` is in flight never loses
    /// `A`.
    pub fn change(&mut self, edit: impl FnOnce(&mut T)) {
        edit(&mut self.value);
        let Some(shared) = &self.shared else {
            return;
        };
        let bytes = match toml::to_string_pretty(&self.value) {
            Ok(s) => s.into_bytes(),
            Err(err) => {
                crate::process::log(format_args!("nac-app: store serialize failed: {err}"));
                let (lock, _) = &**shared;
                if let Ok(mut state) = lock.lock() {
                    state.failed = true;
                }
                return;
            }
        };
        let (lock, cvar) = &**shared;
        if let Ok(mut state) = lock.lock() {
            state.pending = Some(bytes);
            cvar.notify_one();
        }
    }

    /// Returns `true` if the most recent disk write failed (e.g. eMMC full or read-only).
    pub fn failed(&self) -> bool {
        let Some(shared) = &self.shared else {
            return false;
        };
        let (lock, _) = &**shared;
        lock.lock().map(|s| s.failed).unwrap_or(false)
    }
}

impl<T> Drop for Store<T> {
    fn drop(&mut self) {
        let finished = if let Some(shared) = &self.shared {
            let (lock, cvar) = &**shared;
            if let Ok(mut state) = lock.lock() {
                state.closing = true;
                cvar.notify_all();
                let (guard, _) = cvar
                    .wait_timeout_while(state, DROP_WAIT_LIMIT, |s| !s.done)
                    .unwrap_or_else(|e| e.into_inner());
                guard.done
            } else {
                false
            }
        } else {
            true
        };
        if finished && let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// Resolves the settings file path for an app from its validated `app_id`, returning `None` when
/// no valid `id` is available.
pub(crate) fn store_path_for(app_id: Option<&str>, settings_dir: &Path) -> Option<PathBuf> {
    let id = app_id.filter(|s| crate::process::validate_app_id(s).is_ok())?;
    Some(settings_dir.join(format!("{id}.toml")))
}

fn load_toml<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return None,
        Err(err) => {
            crate::process::log(format_args!(
                "nac-app: cannot read store {}: {err}",
                path.display()
            ));
            return None;
        }
    };
    match parse(&text) {
        Ok(val) => Some(val),
        Err(why) => {
            crate::process::log(format_args!("nac-app: corrupt store {}: {why}", path.display()));
            None
        }
    }
}

/// The error is for the log. It leaves out the damaged line, which `toml` would quote: that can hold
/// a token.
fn parse<T: DeserializeOwned>(text: &str) -> Result<T, String> {
    toml::from_str(text).map_err(|err| err.message().to_owned())
}

fn writer_loop(path: &Path, shared: &(Mutex<Shared>, Condvar), cooldown: Duration) {
    let (lock, cvar) = shared;
    loop {
        let (bytes, was_closing) = {
            let mut state = match lock.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            loop {
                if state.pending.is_some() {
                    if !state.closing
                        && let Some(last) = state.last_attempt
                    {
                        let elapsed = last.elapsed();
                        if elapsed < cooldown {
                            let wait = cooldown - elapsed;
                            state = match cvar.wait_timeout(state, wait) {
                                Ok((g, _)) => g,
                                Err(_) => return,
                            };
                            continue;
                        }
                    }
                    let Some(bytes) = state.pending.take() else {
                        continue;
                    };
                    if state.last_written.as_deref() == Some(bytes.as_slice()) {
                        state.failed = false;
                        if state.closing {
                            state.done = true;
                            cvar.notify_all();
                            return;
                        }
                        continue;
                    }
                    break (bytes, state.closing);
                }
                if state.closing {
                    state.done = true;
                    cvar.notify_all();
                    return;
                }
                state = match cvar.wait(state) {
                    Ok(g) => g,
                    Err(_) => return,
                };
            }
        };

        let result = write_atomic(path, &bytes, true);
        let now = Instant::now();

        let mut state = match lock.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        state.last_attempt = Some(now);
        match result {
            Ok(()) => {
                state.last_written = Some(bytes);
                state.failed = false;
            }
            Err(err) => {
                crate::process::log(format_args!(
                    "nac-app: store write failed ({}): {err}",
                    path.display()
                ));
                state.failed = true;
                if state.pending.is_none() && !was_closing {
                    state.pending = Some(bytes);
                }
            }
        }
        if was_closing && state.pending.is_none() {
            state.done = true;
            cvar.notify_all();
            return;
        }
    }
}

/// Atomically replaces `path` via `<path>.tmp` + rename. When `sync` is `true` (eMMC storage),
/// creates the temporary file with mode `0600` on Unix (removing any leftover temporary file
/// first), flushes the file and parent directory so a power cut leaves either the old or the new
/// version.
pub fn write_atomic(path: &Path, data: &[u8], sync: bool) -> io::Result<()> {
    let parent =
        path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp_path = PathBuf::from(tmp);

    let _ = fs::remove_file(&tmp_path);

    let write_res = (|| -> io::Result<()> {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if sync {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(data)?;
        if sync {
            file.sync_all()?;
        }
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    #[cfg(unix)]
    if sync {
        fs::File::open(parent)?.sync_all()?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
    struct Config {
        enabled: bool,
        count: u32,
    }

    #[test]
    fn in_memory_store_changes_without_disk_io() {
        let mut store = Store::in_memory(Config { enabled: false, count: 1 });
        store.change(|c| {
            c.enabled = true;
            c.count = 42;
        });
        assert_eq!(store.get(), &Config { enabled: true, count: 42 });
        assert!(!store.failed());
    }

    #[test]
    fn unchanged_edit_does_not_write_to_disk() {
        let dir = std::env::temp_dir().join(format!("nac_lstore_noop_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("state.toml");
        {
            let mut store = Store::<Config>::open_at(path.clone(), Duration::from_millis(10));
            store.change(|c| c.count = 0);
        }
        assert!(!path.exists());
    }

    #[test]
    fn reverting_change_while_first_write_is_in_flight_is_not_lost() {
        let dir = std::env::temp_dir().join(format!("nac_lstore_race_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("state.toml");

        {
            let mut store = Store::<Config>::open_at(path.clone(), Duration::from_millis(10));
            // Write B (1) and confirm it actually hits disk first.
            store.change(|c| c.count = 1);
            let first = Config { enabled: false, count: 1 };
            assert!(within_ten_seconds(|| load_toml::<Config>(&path).as_ref() == Some(&first)));

            // Now revert back to A (0, equal to initial default): worker must write A too.
            store.change(|c| c.count = 0);
        }
        assert_eq!(load_toml::<Config>(&path), Some(Config { enabled: false, count: 0 }));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn store_path_uses_settings_dir_by_app_id_and_stays_in_memory_when_unset() {
        let settings = Path::new("/mnt/mmc_ovip_rw/settings");
        assert_eq!(
            store_path_for(Some("van-diesel"), settings),
            Some(PathBuf::from("/mnt/mmc_ovip_rw/settings/van-diesel.toml"))
        );
        assert_eq!(store_path_for(None, settings), None);
        assert_eq!(store_path_for(Some("../escape"), settings), None);

        let dir = std::env::temp_dir().join(format!("nac_lstore_noid_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        {
            let mut store = Store::<Config>::open_for_id(None, &dir, Duration::from_millis(10));
            store.change(|c| c.count = 9);
            assert_eq!(store.get().count, 9);
            assert!(!store.failed());
        }
        assert!(!dir.exists());
    }

    #[test]
    fn unknown_keys_are_ignored_and_missing_keys_use_defaults() {
        #[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(default)]
        struct OldConfig {
            enabled: bool,
            count: u32,
        }

        let dir = std::env::temp_dir().join(format!("nac_lstore_compat_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("van-diesel.toml");
        // Newer version wrote an extra field and omitted `enabled` (using its default).
        fs::write(&path, "count = 7\nfuture_setting = \"sport\"\n").unwrap();

        let store = Store::<OldConfig>::open_at(path.clone(), Duration::from_secs(60));
        assert_eq!(store.get(), &OldConfig { enabled: false, count: 7 });
        drop(store);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_error_about_a_damaged_file_does_not_quote_it() {
        for damaged in ["token = \"s3cret", "token = s3cret", "token s3cret", "= \"s3cret\""] {
            let error = parse::<Config>(damaged).unwrap_err();
            assert!(!error.is_empty() && !error.contains("s3cret"), "{error}");
        }
    }

    /// Waits for the writer thread, which can take its time on a busy PC.
    fn within_ten_seconds(mut done: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
        true
    }

    #[test]
    fn failed_write_is_retried_once_storage_becomes_writable() {
        let dir = std::env::temp_dir().join(format!("nac_lstore_retry_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.toml");
        let blocker = dir.join("state.toml.tmp");
        fs::create_dir_all(&blocker).unwrap();

        let mut store = Store::<Config>::open_at(path.clone(), Duration::from_millis(30));
        store.change(|c| c.count = 5);
        assert!(within_ten_seconds(|| store.failed()));

        fs::remove_dir(&blocker).unwrap();
        assert!(within_ten_seconds(|| !store.failed() && path.exists()));
        drop(store);

        let reloaded = Store::<Config>::open_at(path.clone(), Duration::from_secs(60));
        assert_eq!(reloaded.get(), &Config { enabled: false, count: 5 });
        drop(reloaded);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn synced_settings_file_is_created_with_0600_mode_and_clears_leftover_tmp() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!("nac_lstore_mode_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("secret.toml");
        let tmp = dir.join("secret.toml.tmp");
        fs::write(&tmp, b"stale").unwrap();
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644)).unwrap();

        write_atomic(&path, b"token = \"abc\"\n", true).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(!tmp.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
