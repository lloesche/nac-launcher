//! Streaming `NACB` archive encoder/unpacker, bundled-app management over [`nac_apps`], and atomic
//! swap for `/mnt/mmc_ovip_rw/launcher/glibc/`.
//!
//! Archive format (little-endian, deterministic, zero external dependencies):
//! - 8-byte header: `b"NACB\x01\x00\x00\x00"`
//! - Repeated entries until EOF:
//!   - `path_len: u16`
//!   - `mode: u32` (Unix permission bits, e.g. `0o755` or `0o644`)
//!   - `data_len: u64`
//!   - `path: [u8; path_len]` (UTF-8 relative path)
//!   - `data: [u8; data_len]`

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::sysfiles::fsync_dir;

/// Archive header magic + format version 1.
pub const BUNDLE_MAGIC: &[u8; 8] = b"NACB\x01\x00\x00\x00";

/// Marker file placed inside every bundled app directory, holding `<app-id>\n` so copied
/// third-party folders are never mistaken for bundled apps and power-interrupted deletions keep
/// the marker until the very end.
pub const BUNDLED_MARKER: &str = ".bundled";

/// Minimum extra headroom required on `/mnt/mmc_ovip_rw` beyond the bundle's own size.
pub const MIN_SPACE_HEADROOM: u64 = 16 * 1024 * 1024;

/// Bounded wait for `nac_apps::AppsLock` when removing bundled app folders.
const APPS_LOCK_WAIT: Duration = Duration::from_secs(5);

/// Summary of what was unpacked into the staging directory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StagedBundle {
    pub has_glibc: bool,
    pub app_ids: BTreeSet<String>,
}

/// Returns `true` if `bytes` is a 32-bit little-endian ARM ELF executable/shared object.
pub fn is_arm32_elf(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x7fELF\x01\x01") && bytes.get(18..20) == Some(&[40, 0])
}

/// Validates a relative bundle path, returning `Ok(Some(app_id))` for files inside `apps/<id>/`,
/// `Ok(None)` for files inside `launcher/`, or `Err` for any invalid or escaping path.
pub fn validate_rel_path(rel: &str) -> Result<Option<&str>, String> {
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\\') || rel.contains('\0') {
        return Err(format!("invalid bundle path: {rel:?}"));
    }
    let mut parts = rel.split('/');
    let Some(first) = parts.next() else {
        return Err("empty bundle path".to_owned());
    };
    for part in rel.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(format!("invalid bundle path component in {rel:?}"));
        }
    }
    match first {
        "launcher" => {
            if rel == "launcher/nac-launcher"
                || rel.strip_prefix("launcher/glibc/").is_some_and(|rest| !rest.is_empty())
            {
                Ok(None)
            } else {
                Err(format!("unexpected launcher path in bundle: {rel:?}"))
            }
        }
        "apps" => {
            let Some(app_id) = parts.next() else {
                return Err(format!("incomplete app path: {rel:?}"));
            };
            if parts.next().is_none() {
                return Err(format!("app entry must be inside apps/<id>/: {rel:?}"));
            }
            nac_apps::validate_app_id(app_id)
                .map_err(|err| format!("invalid app id in bundle {app_id:?}: {err}"))?;
            Ok(Some(app_id))
        }
        _ => Err(format!("unexpected top-level bundle folder in {rel:?}")),
    }
}

/// Returns `Some(id)` iff `dir/.bundled` exists, holds a valid app id, and (when `app.toml` is
/// still present) matches `app.toml`'s `id`. If `app.toml` was already removed during an
/// interrupted deletion, `.bundled` alone still identifies the folder until it is deleted last.
pub fn bundled_app_id(dir: &Path) -> Option<String> {
    let raw = fs::read_to_string(dir.join(BUNDLED_MARKER)).ok()?;
    let id = raw.trim();
    nac_apps::validate_app_id(id).ok()?;
    if dir.join("app.toml").exists() {
        let manifest = nac_apps::load_manifest(dir.to_path_buf()).ok()?;
        if manifest.id.to_string() != id {
            return None;
        }
    }
    Some(id.to_owned())
}

/// Deterministically packs `<root>/{launcher/..., apps/<id>/...}` into a `NACB` archive,
/// validating every path, ARM32 ELF binary, and `app.toml` via [`nac_apps::load_manifest`], and
/// inserting `apps/<id>/.bundled` containing `<id>\n`. Calls `on_path` for every visited file/dir.
pub fn pack_bundle_dir(root: &Path, on_path: &mut dyn FnMut(&Path)) -> Result<Vec<u8>, String> {
    if !root.is_dir() {
        return Err(format!("{}: not a directory", root.display()));
    }
    let launcher_bin = root.join("launcher/nac-launcher");
    let launcher_bytes = fs::read(&launcher_bin)
        .map_err(|err| format!("missing {}: {err}", launcher_bin.display()))?;
    if !is_arm32_elf(&launcher_bytes) {
        return Err(format!("{}: not a 32-bit ARM ELF program", launcher_bin.display()));
    }

    let mut files: BTreeMap<String, (u32, Vec<u8>)> = BTreeMap::new();
    let mut app_programs: BTreeMap<String, String> = BTreeMap::new();
    let mut app_ids: Vec<String> = Vec::new();

    if let Ok(entries) = fs::read_dir(root.join("apps")) {
        for entry in entries.flatten() {
            let ty = entry
                .file_type()
                .map_err(|err| format!("stat {}: {err}", entry.path().display()))?;
            if !ty.is_dir() {
                return Err(format!(
                    "unexpected non-directory in apps/: {}",
                    entry.path().display()
                ));
            }
            let id = entry.file_name().to_string_lossy().into_owned();
            nac_apps::validate_app_id(&id)
                .map_err(|err| format!("invalid app id {id:?}: {err}"))?;
            let manifest = nac_apps::load_manifest(entry.path())?;
            if manifest.id.to_string() != id {
                return Err(format!(
                    "app folder {id:?} does not match id {:?} in app.toml",
                    manifest.id.to_string()
                ));
            }
            let prog_path = manifest.program_path();
            let prog_bytes = fs::read(&prog_path)
                .map_err(|err| format!("missing app binary {}: {err}", prog_path.display()))?;
            if !is_arm32_elf(&prog_bytes) {
                return Err(format!("{}: not a 32-bit ARM ELF program", prog_path.display()));
            }
            app_programs.insert(id.clone(), manifest.program);
            app_ids.push(id);
        }
    }

    let ld_path = root.join("launcher/glibc/ld-linux.so.3");
    if ld_path.exists() {
        let ld_bytes =
            fs::read(&ld_path).map_err(|err| format!("read {}: {err}", ld_path.display()))?;
        if !is_arm32_elf(&ld_bytes) {
            return Err(format!("{}: not a 32-bit ARM ELF loader", ld_path.display()));
        }
    }

    walk_bundle(root, Path::new(""), &app_programs, on_path, &mut files)?;

    for id in app_ids {
        files
            .insert(format!("apps/{id}/{BUNDLED_MARKER}"), (0o644, format!("{id}\n").into_bytes()));
    }

    encode_map(&files)
}

fn walk_bundle(
    root: &Path,
    rel: &Path,
    app_programs: &BTreeMap<String, String>,
    on_path: &mut dyn FnMut(&Path),
    out: &mut BTreeMap<String, (u32, Vec<u8>)>,
) -> Result<(), String> {
    let dir = if rel.as_os_str().is_empty() { root.to_path_buf() } else { root.join(rel) };
    let mut entries: Vec<_> = fs::read_dir(&dir)
        .map_err(|err| format!("read {}: {err}", dir.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| format!("read {}: {err}", dir.display()))?;
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let path = entry.path();
        on_path(&path);
        let child_rel = rel.join(entry.file_name());
        let ty = entry.file_type().map_err(|err| format!("stat {}: {err}", path.display()))?;
        if ty.is_dir() {
            walk_bundle(root, &child_rel, app_programs, on_path, out)?;
        } else if ty.is_file() {
            let key = child_rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            validate_rel_path(&key)?;
            let data = fs::read(&path).map_err(|err| format!("read {}: {err}", path.display()))?;
            let mode = entry_mode(&key, app_programs);
            out.insert(key, (mode, data));
        } else {
            return Err(format!("unsupported entry type in bundle: {}", path.display()));
        }
    }
    Ok(())
}

fn entry_mode(rel: &str, app_programs: &BTreeMap<String, String>) -> u32 {
    if rel == "launcher/nac-launcher" || rel == "launcher/glibc/ld-linux.so.3" {
        return 0o755;
    }
    if let Some(rest) = rel.strip_prefix("apps/")
        && let Some((id, file)) = rest.split_once('/')
        && app_programs.get(id).is_some_and(|p| p == file)
    {
        return 0o755;
    }
    0o644
}

/// Encodes `(rel_path, mode, bytes)` entries into the `NACB` archive format, automatically
/// inserting `apps/<id>/.bundled` containing `<id>\n` for every bundled app.
pub fn encode_bundle(entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
    let mut map: BTreeMap<String, (u32, Vec<u8>)> = BTreeMap::new();
    let mut app_ids = BTreeSet::new();
    for &(path, mode, data) in entries {
        if let Ok(Some(id)) = validate_rel_path(path) {
            app_ids.insert(id.to_owned());
        }
        map.insert(path.to_owned(), (mode, data.to_vec()));
    }
    for id in app_ids {
        map.entry(format!("apps/{id}/{BUNDLED_MARKER}"))
            .or_insert_with(|| (0o644, format!("{id}\n").into_bytes()));
    }
    encode_map(&map).expect("valid bundle entries")
}

fn encode_map(files: &BTreeMap<String, (u32, Vec<u8>)>) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    out.extend_from_slice(BUNDLE_MAGIC);
    for (rel, (mode, data)) in files {
        if rel.len() > u16::MAX as usize {
            return Err(format!("bundle path too long: {rel}"));
        }
        out.extend_from_slice(&(rel.len() as u16).to_le_bytes());
        out.extend_from_slice(&mode.to_le_bytes());
        out.extend_from_slice(&(data.len() as u64).to_le_bytes());
        out.extend_from_slice(rel.as_bytes());
        out.extend_from_slice(data);
    }
    Ok(out)
}

/// Streams a `NACB` bundle of exact length `expected_len` from `input` into `stage_dir`, setting
/// explicit Unix permissions before `sync_all()` on every file.
pub fn unpack_stream<R: Read>(
    input: &mut R,
    expected_len: usize,
    stage_dir: &Path,
) -> Result<StagedBundle, String> {
    if expected_len < BUNDLE_MAGIC.len() {
        return Err("The bundle is empty or too short.".to_owned());
    }
    let mut counted = ExactReader { inner: input, read: 0, limit: expected_len };
    let mut magic = [0u8; 8];
    counted.read_exact_checked(&mut magic)?;
    if &magic != BUNDLE_MAGIC {
        return Err("Invalid bundle header.".to_owned());
    }

    let mut seen = BTreeSet::new();
    let mut staged = StagedBundle::default();
    let mut has_launcher = false;
    let mut buf = [0u8; 32 * 1024];

    while counted.read < expected_len {
        let mut hdr = [0u8; 14];
        counted.read_exact_checked(&mut hdr)?;
        let path_len = u16::from_le_bytes([hdr[0], hdr[1]]) as usize;
        let mode = u32::from_le_bytes([hdr[2], hdr[3], hdr[4], hdr[5]]);
        let data_len = u64::from_le_bytes([
            hdr[6], hdr[7], hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13],
        ]);

        if path_len == 0 || path_len > 512 {
            return Err("Invalid path length in bundle.".to_owned());
        }
        let mut path_bytes = vec![0u8; path_len];
        counted.read_exact_checked(&mut path_bytes)?;
        let rel =
            String::from_utf8(path_bytes).map_err(|_| "Non-UTF-8 path in bundle.".to_owned())?;

        let app_id = validate_rel_path(&rel)?;
        if !seen.insert(rel.clone()) {
            return Err(format!("Duplicate entry in bundle: {rel}"));
        }
        if rel == "launcher/nac-launcher" {
            has_launcher = true;
        } else if rel.starts_with("launcher/glibc/") {
            staged.has_glibc = true;
        }
        if let Some(id) = app_id {
            staged.app_ids.insert(id.to_owned());
        }

        let remaining_in_stream = (expected_len - counted.read) as u64;
        if data_len > remaining_in_stream {
            return Err(format!(
                "Bundle entry {rel} claims {data_len} bytes but only {remaining_in_stream} remain."
            ));
        }

        let dest = stage_dir.join(&rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                classify_storage_err("Could not create staging folder on storage", &err)
            })?;
        }
        write_staged_file(&dest, mode, data_len, &mut counted, &mut buf)?;
    }

    // Ensure no trailing bytes remain on the stream.
    let mut extra = [0u8; 1];
    loop {
        match input.read(&mut extra) {
            Ok(0) => break,
            Ok(_) => return Err(format!("Upload exceeded expected size ({expected_len} bytes).")),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(format!("Upload was interrupted [{err}].")),
        }
    }

    if !has_launcher {
        return Err("Bundle is missing launcher/nac-launcher.".to_owned());
    }
    for id in &staged.app_ids {
        let app_dir = stage_dir.join("apps").join(id);
        let manifest = nac_apps::load_manifest(app_dir.clone())
            .map_err(|err| format!("Bundle app '{id}' has invalid app.toml [{err}]."))?;
        if manifest.id.to_string() != *id {
            return Err(format!("Bundle app '{id}' manifest id mismatch ({}).", manifest.id));
        }
        if !manifest.program_path().is_file() {
            return Err(format!("Bundle app '{id}' is missing program {:?}.", manifest.program));
        }
        if bundled_app_id(&app_dir).as_deref() != Some(id.as_str()) {
            return Err(format!("Bundle app '{id}' is missing a valid {BUNDLED_MARKER} marker."));
        }
    }
    fsync_dir_recursive(stage_dir);
    Ok(staged)
}

fn write_stream_to<R: Read, W: Write>(
    dest: &mut W,
    data_len: u64,
    reader: &mut ExactReader<'_, R>,
    buf: &mut [u8],
) -> Result<(), String> {
    let mut remaining = data_len;
    while remaining > 0 {
        let want = remaining.min(buf.len() as u64) as usize;
        let n = reader.read_some(&mut buf[..want])?;
        if n == 0 {
            return Err(format!(
                "Upload was interrupted (received {} of {} bytes).",
                reader.read, reader.limit
            ));
        }
        dest.write_all(&buf[..n])
            .map_err(|err| classify_storage_err("Could not write staged file to storage", &err))?;
        remaining -= n as u64;
    }
    Ok(())
}

#[cfg_attr(not(unix), allow(unused_variables))]
fn write_staged_file<R: Read>(
    dest: &Path,
    mode: u32,
    data_len: u64,
    reader: &mut ExactReader<'_, R>,
    buf: &mut [u8],
) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(dest)
        .map_err(|err| classify_storage_err("Could not create staged file on storage", &err))?;

    write_stream_to(&mut file, data_len, reader, buf)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(mode & 0o777))
            .map_err(|err| format!("Could not set permissions on {} [{err}].", dest.display()))?;
    }
    file.sync_all()
        .map_err(|err| classify_storage_err("Could not flush staged file to storage", &err))?;
    Ok(())
}

struct ExactReader<'a, R: Read> {
    inner: &'a mut R,
    read: usize,
    limit: usize,
}

impl<R: Read> ExactReader<'_, R> {
    fn read_some(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        let room = self.limit.saturating_sub(self.read);
        if room == 0 {
            return Ok(0);
        }
        let max = buf.len().min(room);
        loop {
            match self.inner.read(&mut buf[..max]) {
                Ok(n) => {
                    self.read += n;
                    return Ok(n);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::TimedOut => {
                    return Err("Upload timed out on the unit.".to_owned());
                }
                Err(err) => return Err(format!("Upload was interrupted [{err}].")),
            }
        }
    }

    fn read_exact_checked(&mut self, mut buf: &mut [u8]) -> Result<(), String> {
        while !buf.is_empty() {
            let n = self.read_some(buf)?;
            if n == 0 {
                return Err(format!(
                    "Upload was interrupted (received {} of {} bytes).",
                    self.read, self.limit
                ));
            }
            buf = &mut buf[n..];
        }
        Ok(())
    }
}

pub fn classify_storage_err(context: &str, err: &io::Error) -> String {
    if err.kind() == io::ErrorKind::StorageFull || err.raw_os_error() == Some(28) {
        "The unit's storage is full; free space on the eMMC and try again.".to_owned()
    } else {
        format!("{context} [{err}].")
    }
}

/// Returns `true` if `a` and `b` have the exact same set of files, Unix modes, and file contents.
pub fn dirs_equal(a: &Path, b: &Path) -> io::Result<bool> {
    let mut a_files = Vec::new();
    let mut b_files = Vec::new();
    collect_files(a, Path::new(""), &mut a_files)?;
    collect_files(b, Path::new(""), &mut b_files)?;
    a_files.sort();
    b_files.sort();
    if a_files != b_files {
        return Ok(false);
    }
    for rel in &a_files {
        let pa = a.join(rel);
        let pb = b.join(rel);
        let ma = fs::metadata(&pa)?;
        let mb = fs::metadata(&pb)?;
        if ma.len() != mb.len() {
            return Ok(false);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if (ma.permissions().mode() & 0o777) != (mb.permissions().mode() & 0o777) {
                return Ok(false);
            }
        }
        if fs::read(&pa)? != fs::read(&pb)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn collect_files(root: &Path, rel: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    let dir = if rel.as_os_str().is_empty() { root.to_path_buf() } else { root.join(rel) };
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let child_rel = rel.join(name);
        let ty = entry.file_type()?;
        if ty.is_dir() {
            collect_files(root, &child_rel, out)?;
        } else if ty.is_file() {
            out.push(child_rel);
        }
    }
    Ok(())
}

/// Installs one staged bundled app into `apps_dir` using [`nac_apps::install_staged`], skipping
/// unchanged live apps and leaving any colliding user-installed app untouched with a warning.
pub fn install_bundled_app(
    apps_dir: &Path,
    stage_app: &Path,
    expected_id: &str,
) -> Result<Option<String>, String> {
    let manifest = nac_apps::load_manifest(stage_app.to_path_buf())?;
    if manifest.id.to_string() != expected_id {
        return Err(format!("App '{expected_id}' manifest id mismatch ({}).", manifest.id));
    }

    let scan = nac_apps::scan_apps(apps_dir, &mut |_| {});
    if let Some(existing) = scan.apps.iter().find(|a| a.id == manifest.id) {
        if bundled_app_id(&existing.dir).as_deref() != Some(expected_id) {
            return Ok(Some(format!(
                "App folder '{expected_id}' was not installed by this installer and was left \
                 untouched."
            )));
        }
        if dirs_equal(stage_app, &existing.dir).unwrap_or(false) {
            let _ = fs::remove_dir_all(stage_app);
            return Ok(None);
        }
    }

    let stg_dir =
        apps_dir.join(format!("{}-{}-{}.stg", manifest.id, manifest.version, std::process::id()));
    {
        let _lock = nac_apps::AppsLock::try_acquire_for(apps_dir, APPS_LOCK_WAIT)
            .map_err(|err| format!("Could not lock apps folder [{err}]."))?
            .ok_or_else(|| "Another operation is running on the apps folder.".to_owned())?;
        if let Ok(entries) = fs::read_dir(apps_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(s) = name.to_str() else { continue };
                if nac_apps::is_slot_folder_name(s) && s.ends_with(".stg") {
                    let p = entry.path();
                    if p.is_dir() && bundled_app_id(&p).as_deref() == Some(expected_id) {
                        let _ = remove_bundled_dir(&p);
                    }
                }
            }
        }
        fs::rename(stage_app, &stg_dir).map_err(|err| {
            format!("Could not stage app '{expected_id}' into apps folder [{err}].")
        })?;
        fsync_dir(apps_dir);
    }

    if let Err(err) = nac_apps::install_staged(apps_dir, &stg_dir, &mut |_| {}) {
        let _ = remove_bundled_dir(&stg_dir);
        return Err(format!("Could not install app '{expected_id}' [{err}]."));
    }
    Ok(None)
}

/// Removes a bundled directory so that `.bundled` is deleted LAST. If power is cut halfway
/// through deletion, `.bundled` remains and the next run still recognises the folder as ours.
pub fn remove_bundled_dir(dir: &Path) -> io::Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    let map_path =
        |p: &Path, err: io::Error| io::Error::new(err.kind(), format!("{}: {err}", p.display()));
    for entry in fs::read_dir(dir).map_err(|e| map_path(dir, e))? {
        let entry = entry.map_err(|e| map_path(dir, e))?;
        if entry.file_name() == BUNDLED_MARKER {
            continue;
        }
        let path = entry.path();
        if entry.file_type().map_err(|e| map_path(&path, e))?.is_dir() {
            fs::remove_dir_all(&path).map_err(|e| map_path(&path, e))?;
        } else {
            fs::remove_file(&path).map_err(|e| map_path(&path, e))?;
        }
    }
    fsync_dir(dir);
    let marker = dir.join(BUNDLED_MARKER);
    if marker.exists() {
        fs::remove_file(&marker).map_err(|e| map_path(&marker, e))?;
        fsync_dir(dir);
    }
    fs::remove_dir(dir).map_err(|e| map_path(dir, e))?;
    if let Some(parent) = dir.parent() {
        fsync_dir(parent);
    }
    Ok(())
}

/// Atomically replaces `launcher/glibc` with `stage` via `.glibc.old`, skipping the swap when
/// `live` is readable and already has identical contents.
pub fn swap_dir_atomic(stage: &Path, live: &Path, backup: &Path) -> io::Result<bool> {
    let parent = live
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no parent"))?;
    if live.is_dir() && dirs_equal(stage, live).unwrap_or(false) {
        let _ = fs::remove_dir_all(stage);
        return Ok(false);
    }
    if backup.exists() {
        fs::remove_dir_all(backup)?;
        fsync_dir(parent);
    }
    if live.exists() {
        fs::rename(live, backup)?;
        fsync_dir(parent);
    }
    if let Err(err) = fs::rename(stage, live) {
        if backup.exists() && !live.exists() {
            let _ = fs::rename(backup, live);
            fsync_dir(parent);
        }
        return Err(err);
    }
    fsync_dir(parent);
    if backup.exists() {
        fs::remove_dir_all(backup)?;
        fsync_dir(parent);
    }
    Ok(true)
}

/// Returns `true` if `launcher/.glibc.old` exists without `launcher/glibc`.
pub fn has_interrupted_glibc_swap(launcher_dir: &Path) -> bool {
    launcher_dir.join(".glibc.old").is_dir() && !launcher_dir.join("glibc").exists()
}

/// Recovers an interrupted `glibc` swap or removes a stray `.glibc.old` backup.
pub fn recover_interrupted_glibc(launcher_dir: &Path) {
    nac_apps::recover_interrupted_glibc(launcher_dir);
}

/// Removes bundled app folders (`.app`, `.bak`, and `.stg`) in `apps_dir` whose `.bundled` marker
/// identifies them as ours (all of them when `keep` is `None`, or only those not in `keep` when
/// `Some`), stopping each app's systemd unit first and deleting `.bundled` last.
///
/// If an app id also has an unmarked (user-owned) folder in `apps_dir`, only our marked folders
/// are removed — the app service is not stopped and its settings file is kept.
///
/// When `settings_dir` is `Some`, removes `/mnt/mmc_ovip_rw/settings/<id>.toml` for every removed
/// bundled app that has no unmarked user folder, leaving third-party settings untouched.
pub fn remove_bundled_apps(
    apps_dir: &Path,
    settings_dir: Option<&Path>,
    keep: Option<&BTreeSet<String>>,
    stop_app: &mut dyn FnMut(&str),
) -> io::Result<()> {
    remove_bundled_apps_with_wait(apps_dir, settings_dir, keep, APPS_LOCK_WAIT, stop_app)
}

fn remove_bundled_apps_with_wait(
    apps_dir: &Path,
    settings_dir: Option<&Path>,
    keep: Option<&BTreeSet<String>>,
    lock_wait: Duration,
    stop_app: &mut dyn FnMut(&str),
) -> io::Result<()> {
    let _lock = if apps_dir.is_dir() {
        match nac_apps::AppsLock::try_acquire_for(apps_dir, lock_wait)? {
            Some(lock) => Some(lock),
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "apps directory is locked by another operation",
                ));
            }
        }
    } else {
        None
    };

    let entries = match fs::read_dir(apps_dir) {
        Ok(e) => Some(e),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };

    let mut unmarked_ids = BTreeSet::new();
    let mut marked_dirs: Vec<(String, PathBuf)> = Vec::new();

    if let Some(entries) = entries {
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else { continue };
            if !nac_apps::is_slot_folder_name(name_str) {
                continue;
            }
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            if let Some(id) = bundled_app_id(&dir) {
                marked_dirs.push((id, dir));
            } else if let Ok(manifest) = nac_apps::load_manifest(dir) {
                unmarked_ids.insert(manifest.id.to_string());
            }
        }
    }

    let mut stopped = BTreeSet::new();
    let mut removed_ids = BTreeSet::new();

    for (id, dir) in marked_dirs {
        if keep.is_some_and(|set| set.contains(&id)) {
            continue;
        }
        let user_owns_id = unmarked_ids.contains(&id);
        if !user_owns_id && stopped.insert(id.clone()) {
            stop_app(&id);
        }
        remove_bundled_dir(&dir)?;
        if !user_owns_id {
            removed_ids.insert(id);
        }
    }

    if let Some(settings) = settings_dir {
        let mut changed = false;
        for id in &removed_ids {
            match fs::remove_file(settings.join(format!("{id}.toml"))) {
                Ok(()) => changed = true,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        if changed {
            fsync_dir(settings);
        }
    }

    Ok(())
}

/// Stops and removes all bundled apps (`.app`, `.bak`, `.stg`) and removes `launcher_dir`.
///
/// When `settings_dir` is `Some` (only on `uninstall`), also removes bundled app settings and
/// `settings/launcher.toml`, leaving third-party apps and settings untouched.
pub fn remove_bundled_files(
    emmc_dir: &Path,
    launcher_dir: &Path,
    apps_dir: &Path,
    settings_dir: Option<&Path>,
    stop_app: &mut dyn FnMut(&str),
) -> io::Result<()> {
    remove_bundled_apps(apps_dir, settings_dir, None, stop_app)?;
    if let Some(settings) = settings_dir {
        let launcher_toml = settings.join("launcher.toml");
        match fs::remove_file(&launcher_toml) {
            Ok(()) => fsync_dir(settings),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(io::Error::new(
                    err.kind(),
                    format!("{}: {err}", launcher_toml.display()),
                ));
            }
        }
    }
    if launcher_dir.exists() {
        fs::remove_dir_all(launcher_dir).map_err(|err| {
            io::Error::new(err.kind(), format!("{}: {err}", launcher_dir.display()))
        })?;
        fsync_dir(emmc_dir);
    }
    Ok(())
}

fn fsync_dir_recursive(dir: &Path) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                fsync_dir_recursive(&entry.path());
            }
        }
    }
    fsync_dir(dir);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_ID: AtomicU64 = AtomicU64::new(1);

    fn temp_dir(label: &str) -> PathBuf {
        let id = TEST_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir()
            .join(format!("nac-bundle-test-{label}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn raw_archive(entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(BUNDLE_MAGIC);
        for &(path, mode, data) in entries {
            out.extend_from_slice(&(path.len() as u16).to_le_bytes());
            out.extend_from_slice(&mode.to_le_bytes());
            out.extend_from_slice(&(data.len() as u64).to_le_bytes());
            out.extend_from_slice(path.as_bytes());
            out.extend_from_slice(data);
        }
        out
    }

    #[test]
    fn rejects_escaping_and_invalid_paths() {
        for bad in [
            "",
            "/etc/passwd",
            "../etc/passwd",
            "launcher/../etc/passwd",
            "apps/demo/../../etc/passwd",
            "launcher\\nac-launcher",
            "launcher/unexpected",
            "launcher/glibc",
            "other/file",
            "apps/BAD_ID/bin",
            "apps/launcher/bin",
            "apps/.hidden/bin",
            "apps/only-id",
            "launcher",
        ] {
            assert!(validate_rel_path(bad).is_err(), "expected error for {bad:?}");
        }
        assert_eq!(validate_rel_path("launcher/nac-launcher").unwrap(), None);
        assert_eq!(validate_rel_path("launcher/glibc/ld-linux.so.3").unwrap(), None);
        assert_eq!(validate_rel_path("apps/van-diesel/app.toml").unwrap(), Some("van-diesel"));
    }

    #[test]
    fn unpack_stream_rejects_app_missing_manifest_or_program() {
        let dir = temp_dir("bad-app");
        let missing_toml = encode_bundle(&[
            ("launcher/nac-launcher", 0o755, b"bin"),
            ("apps/demo/demo", 0o755, b"bin"),
        ]);
        let err = unpack_stream(&mut &missing_toml[..], missing_toml.len(), &dir).unwrap_err();
        assert!(err.contains("app.toml"), "{err}");

        let missing_prog = encode_bundle(&[
            ("launcher/nac-launcher", 0o755, b"bin"),
            (
                "apps/demo/app.toml",
                0o644,
                b"id = \"demo\"\nversion = \"0.1.0\"\nname = \"Demo\"\nprogram = \"demo\"\nkind = \"task\"\n",
            ),
        ]);
        let dir2 = temp_dir("bad-app-prog");
        let err2 = unpack_stream(&mut &missing_prog[..], missing_prog.len(), &dir2).unwrap_err();
        assert!(err2.contains("missing program"), "{err2}");

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dir2);
    }

    #[test]
    fn rejects_duplicate_entry_wrong_length_and_trailing_bytes() {
        let dir = temp_dir("invalid");

        // Duplicate entry.
        let dup = raw_archive(&[
            ("launcher/nac-launcher", 0o755, b"a"),
            ("launcher/nac-launcher", 0o755, b"b"),
        ]);
        let err = unpack_stream(&mut &dup[..], dup.len(), &dir).unwrap_err();
        assert!(err.contains("Duplicate"), "{err}");

        // Truncated stream (wrong length).
        let ok = encode_bundle(&[("launcher/nac-launcher", 0o755, b"hello")]);
        let err = unpack_stream(&mut &ok[..ok.len() - 2], ok.len(), &dir).unwrap_err();
        assert!(err.contains("interrupted"), "{err}");

        // Trailing bytes past expected length.
        let mut extra = ok.clone();
        extra.push(0x42);
        let err = unpack_stream(&mut &extra[..], ok.len(), &dir).unwrap_err();
        assert!(err.contains("exceeded expected size"), "{err}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn swap_dir_atomic_skips_unchanged_and_recovers_failed_rename() {
        let dir = temp_dir("swap");
        let live = dir.join("live");
        let stage = dir.join("stage");
        let backup = dir.join(".live.old");

        fs::create_dir_all(&live).unwrap();
        fs::write(live.join("a"), b"same").unwrap();
        fs::create_dir_all(&stage).unwrap();
        fs::write(stage.join("a"), b"same").unwrap();

        assert!(!swap_dir_atomic(&stage, &live, &backup).unwrap());
        assert!(!stage.exists());
        assert!(!backup.exists());
        assert_eq!(fs::read(live.join("a")).unwrap(), b"same");

        let missing_stage = dir.join("missing");
        assert!(swap_dir_atomic(&missing_stage, &live, &backup).is_err());
        assert!(live.is_dir(), "backup must be restored to live when stage rename fails");
        assert_eq!(fs::read(live.join("a")).unwrap(), b"same");
        assert!(!backup.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bundled_marker_checks_manifest_id_and_removes_all_three_slots_and_settings() {
        let dir = temp_dir("marker");
        let apps = dir.join("apps");
        let settings = dir.join("settings");
        fs::create_dir_all(&apps).unwrap();
        fs::create_dir_all(&settings).unwrap();

        // User copied `start-stop-stopper` into `my-fork-0.1.0.app` and changed app.toml id.
        let fork = apps.join("my-fork-0.1.0.app");
        fs::create_dir_all(&fork).unwrap();
        fs::write(
            fork.join("app.toml"),
            "id = \"my-fork\"\nversion = \"0.1.0\"\nname = \"Fork\"\nprogram = \"f\"\nkind = \"task\"\n",
        )
        .unwrap();
        fs::write(fork.join(BUNDLED_MARKER), b"start-stop-stopper\n").unwrap();
        assert_eq!(bundled_app_id(&fork), None);

        // Bundled app in all three forms (.app, .bak, .stg), with .stg missing app.toml (interrupted).
        for folder in [
            "start-stop-stopper-0.2.0.app",
            "start-stop-stopper-0.1.0.bak",
            "start-stop-stopper-0.3.0.stg",
        ] {
            let p = apps.join(folder);
            fs::create_dir_all(&p).unwrap();
            if !folder.ends_with(".stg") {
                fs::write(
                    p.join("app.toml"),
                    "id = \"start-stop-stopper\"\nversion = \"0.1.0\"\nname = \"Stop\"\nprogram = \"s\"\nkind = \"task\"\n",
                )
                .unwrap();
            }
            fs::write(p.join(BUNDLED_MARKER), b"start-stop-stopper\n").unwrap();
        }
        fs::write(settings.join("start-stop-stopper.toml"), b"on = true\n").unwrap();
        fs::write(settings.join("launcher.toml"), b"safe = false\n").unwrap();
        fs::write(settings.join("my-fork.toml"), b"keep = true\n").unwrap();

        let mut stopped = Vec::new();
        remove_bundled_files(&dir, &dir.join("launcher"), &apps, Some(&settings), &mut |id| {
            stopped.push(id.to_owned())
        })
        .unwrap();

        assert_eq!(stopped, vec!["start-stop-stopper"]);
        assert!(!apps.join("start-stop-stopper-0.2.0.app").exists());
        assert!(!apps.join("start-stop-stopper-0.1.0.bak").exists());
        assert!(!apps.join("start-stop-stopper-0.3.0.stg").exists());
        assert!(!settings.join("start-stop-stopper.toml").exists());
        assert!(!settings.join("launcher.toml").exists());
        assert!(fork.is_dir(), "copied user app must stay");
        assert!(settings.join("my-fork.toml").is_file(), "user settings must stay");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unmarked_app_with_marked_bak_keeps_user_app_settings_and_does_not_stop() {
        let dir = temp_dir("owner-override");
        let apps = dir.join("apps");
        let settings = dir.join("settings");
        fs::create_dir_all(&apps).unwrap();
        fs::create_dir_all(&settings).unwrap();

        // Owner installed their own unmarked 0.2.0.app alongside our marked 0.1.0.bak.
        let user_app = apps.join("start-stop-stopper-0.2.0.app");
        fs::create_dir_all(&user_app).unwrap();
        fs::write(
            user_app.join("app.toml"),
            "id = \"start-stop-stopper\"\nversion = \"0.2.0\"\nname = \"Mine\"\nprogram = \"s\"\nkind = \"task\"\n",
        )
        .unwrap();

        let our_bak = apps.join("start-stop-stopper-0.1.0.bak");
        fs::create_dir_all(&our_bak).unwrap();
        fs::write(
            our_bak.join("app.toml"),
            "id = \"start-stop-stopper\"\nversion = \"0.1.0\"\nname = \"Bundled\"\nprogram = \"s\"\nkind = \"task\"\n",
        )
        .unwrap();
        fs::write(our_bak.join(BUNDLED_MARKER), b"start-stop-stopper\n").unwrap();

        let settings_file = settings.join("start-stop-stopper.toml");
        fs::write(&settings_file, b"custom = true\n").unwrap();

        let mut stopped = Vec::new();
        remove_bundled_files(&dir, &dir.join("launcher"), &apps, Some(&settings), &mut |id| {
            stopped.push(id.to_owned())
        })
        .unwrap();

        assert!(!our_bak.exists(), "our marked .bak must be removed");
        assert!(user_app.is_dir(), "owner's unmarked .app must stay");
        assert!(settings_file.is_file(), "owner's settings file must stay");
        assert!(stopped.is_empty(), "must not stop owner's live app service: {stopped:?}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn apps_lock_held_by_another_process_refuses_removal() {
        let dir = temp_dir("locked");
        let apps = dir.join("apps");
        let app = apps.join("start-stop-stopper-0.1.0.app");
        fs::create_dir_all(&app).unwrap();
        fs::write(app.join(BUNDLED_MARKER), b"start-stop-stopper\n").unwrap();

        let _lock = nac_apps::AppsLock::try_acquire(&apps).unwrap().unwrap();
        let err = remove_bundled_apps_with_wait(
            &apps,
            None,
            None,
            Duration::from_millis(50),
            &mut |_| {},
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        assert!(app.is_dir(), "locked folder must not be deleted");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn full_emmc_while_unpacking_reports_storage_full() {
        struct FullWriter;
        impl Write for FullWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::from(io::ErrorKind::StorageFull))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let payload = b"0123456789abcdef";
        let mut slice = &payload[..];
        let mut reader = ExactReader { inner: &mut slice, read: 0, limit: payload.len() };
        let mut buf = [0u8; 64];
        let err = write_stream_to(&mut FullWriter, payload.len() as u64, &mut reader, &mut buf)
            .unwrap_err();
        assert!(err.contains("storage is full"), "{err}");
    }
}
