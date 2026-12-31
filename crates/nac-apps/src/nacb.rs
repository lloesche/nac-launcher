//! Deterministic, zero-dependency `NACB` v1 package encoder, in-RAM parser, and streaming
//! unpacker shared by `nac-launcher`, `nac-launcher-setup`, and `nac-launcher-install`.
//!
//! Wire format (little-endian):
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
use std::path::Path;

use crate::{AppId, fsync_dir, read_bounded, validate_app_id};

/// Maximum byte size accepted when reading `.bundled`.
const MAX_BUNDLED_MARKER_BYTES: u64 = 128;

/// Returns `true` iff `dir/.bundled` exists, fits within [`MAX_BUNDLED_MARKER_BYTES`], and
/// contains `id` (trimmed).
pub fn is_bundled_app(dir: &Path, id: &AppId) -> bool {
    let expected = id.to_string();
    read_bounded(&dir.join(BUNDLED_MARKER), MAX_BUNDLED_MARKER_BYTES)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .is_some_and(|s| s.trim() == expected)
}

/// Archive header magic + format version 1.
pub const BUNDLE_MAGIC: &[u8; 8] = b"NACB\x01\x00\x00\x00";

/// Marker file placed inside every bundled app directory, holding `<app-id>\n` so copied
/// third-party folders are never mistaken for bundled apps and power-interrupted deletions keep
/// the marker until the very end.
pub const BUNDLED_MARKER: &str = ".bundled";

/// Minimum size of a 32-bit ELF header (`Elf32_Ehdr`).
const ELF32_HEADER_LEN: usize = 52;

/// Maximum UTF-8 byte length of an entry path inside a `NACB` package.
const MAX_PATH_LEN: usize = 512;

/// Returns `true` if `bytes` begins with a valid 32-bit little-endian ARM ELF header.
pub fn is_arm32_elf(bytes: &[u8]) -> bool {
    bytes.len() >= ELF32_HEADER_LEN
        && bytes.starts_with(b"\x7fELF\x01\x01")
        && bytes[18..20] == [40, 0]
}

/// Formats a storage I/O error, turning `StorageFull` / `ENOSPC` into a plain user message.
pub fn classify_storage_err(context: &str, err: &io::Error) -> String {
    if err.kind() == io::ErrorKind::StorageFull || err.raw_os_error() == Some(28) {
        "The unit's storage is full; free space on the eMMC and try again.".to_owned()
    } else {
        format!("{context} [{err}].")
    }
}

/// Validates a relative path inside a `NACB` package.
///
/// - Rejects empty paths, leading `/`, backslashes, NUL bytes, and empty/`.`/`..` components.
/// - When `allowed_tops` is `None` (flat per-app package), any safe relative path is allowed.
/// - When `allowed_tops` is `Some(tops)` (launcher package or full installer bundle), the first
///   path component must appear in `tops`, with extra structure checks for `"launcher"`
///   (`launcher/nac-launcher` or `launcher/glibc/...`), `"apps"` (`apps/<valid-id>/<file>`), and
///   exact top-level files such as `"nac-launcher-setup"`.
pub fn validate_entry_path(rel: &str, allowed_tops: Option<&[&str]>) -> Result<(), String> {
    if rel.is_empty()
        || rel.len() > MAX_PATH_LEN
        || rel.starts_with('/')
        || rel.contains('\\')
        || rel.contains('\0')
    {
        return Err(format!("invalid bundle path: {rel:?}"));
    }
    for part in rel.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(format!("invalid bundle path component in {rel:?}"));
        }
    }

    let Some(tops) = allowed_tops else {
        return Ok(());
    };

    let mut parts = rel.split('/');
    let first = parts.next().unwrap_or("");
    if !tops.contains(&first) {
        return Err(format!("unexpected top-level bundle folder in {rel:?}"));
    }
    match first {
        "launcher" => {
            if rel == "launcher/nac-launcher"
                || rel.strip_prefix("launcher/glibc/").is_some_and(|rest| !rest.is_empty())
            {
                Ok(())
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
            validate_app_id(app_id)
                .map_err(|err| format!("invalid app id in bundle {app_id:?}: {err}"))?;
            Ok(())
        }
        _ => {
            if parts.next().is_some() {
                return Err(format!("unexpected nested path in bundle: {rel:?}"));
            }
            Ok(())
        }
    }
}

/// Deterministically encodes a sorted map of `(rel_path -> (mode, data))` into `NACB` v1 bytes.
pub fn encode_map(files: &BTreeMap<String, (u32, Vec<u8>)>) -> Result<Vec<u8>, String> {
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

struct EntryHeader {
    rel: String,
    mode: u32,
    data_len: u64,
}

fn read_entry_header<R: Read>(
    counted: &mut ExactReader<'_, R>,
    expected_len: usize,
    allowed_tops: Option<&[&str]>,
    seen: &mut BTreeSet<String>,
) -> Result<EntryHeader, String> {
    let mut hdr = [0u8; 14];
    counted.read_exact_checked(&mut hdr)?;
    let path_len = u16::from_le_bytes([hdr[0], hdr[1]]) as usize;
    let mode = u32::from_le_bytes([hdr[2], hdr[3], hdr[4], hdr[5]]);
    let data_len =
        u64::from_le_bytes([hdr[6], hdr[7], hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13]]);

    if path_len == 0 || path_len > MAX_PATH_LEN {
        return Err("Invalid path length in bundle.".to_owned());
    }
    let mut path_bytes = vec![0u8; path_len];
    counted.read_exact_checked(&mut path_bytes)?;
    let rel = String::from_utf8(path_bytes).map_err(|_| "Non-UTF-8 path in bundle.".to_owned())?;

    validate_entry_path(&rel, allowed_tops)?;
    if !seen.insert(rel.clone()) {
        return Err(format!("Duplicate entry in bundle: {rel}"));
    }

    let remaining_in_stream = (expected_len - counted.read) as u64;
    if data_len > remaining_in_stream {
        return Err(format!(
            "Bundle entry {rel} claims {data_len} bytes but only {remaining_in_stream} remain."
        ));
    }
    Ok(EntryHeader { rel, mode, data_len })
}

/// Scans an in-RAM `NACB` v1 package, validates its header and entry structure, and returns the
/// raw bytes of the entry matching `target` (e.g. `"nac-launcher-setup"`), or `Ok(None)` if
/// absent.
pub fn extract_entry(bytes: &[u8], target: &str) -> Result<Option<Vec<u8>>, String> {
    if bytes.len() < BUNDLE_MAGIC.len() || &bytes[..8] != BUNDLE_MAGIC {
        return Err("Invalid bundle header.".to_owned());
    }
    let mut cursor = &bytes[8..];
    let mut counted = ExactReader { inner: &mut cursor, read: 8, limit: bytes.len() };
    let mut seen = BTreeSet::new();
    let mut found = None;
    let mut scratch = [0u8; 32 * 1024];
    while counted.read < bytes.len() {
        let entry = read_entry_header(&mut counted, bytes.len(), None, &mut seen)?;
        if entry.rel == target {
            let len = usize::try_from(entry.data_len)
                .map_err(|_| "Bundle entry too large.".to_owned())?;
            let mut data = vec![0u8; len];
            counted.read_exact_checked(&mut data)?;
            found = Some(data);
        } else {
            write_stream_to(&mut io::sink(), entry.data_len, &mut counted, &mut scratch)?;
        }
    }
    Ok(found)
}

/// Streams a `NACB` v1 package of exact length `expected_len` from `input` into `dest_dir`,
/// validating every entry path against `allowed_tops`, skipping writes for paths listed in
/// `skip_files` (while still consuming their exact bytes), setting explicit Unix permissions
/// before `sync_all()`, and flushing all created directories.
///
/// Returns the set of all relative paths written to `dest_dir`.
pub fn unpack_stream<R: Read>(
    input: &mut R,
    expected_len: usize,
    dest_dir: &Path,
    allowed_tops: Option<&[&str]>,
    skip_files: &[&str],
) -> Result<BTreeSet<String>, String> {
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
    let mut written = BTreeSet::new();
    let mut buf = [0u8; 32 * 1024];

    while counted.read < expected_len {
        let entry = read_entry_header(&mut counted, expected_len, allowed_tops, &mut seen)?;

        if skip_files.contains(&entry.rel.as_str()) {
            write_stream_to(&mut io::sink(), entry.data_len, &mut counted, &mut buf)?;
            continue;
        }

        let dest = dest_dir.join(&entry.rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                classify_storage_err("Could not create staging folder on storage", &err)
            })?;
        }
        write_staged_file(&dest, entry.mode, entry.data_len, &mut counted, &mut buf)?;
        written.insert(entry.rel);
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

    fsync_dir_recursive(dest_dir);
    Ok(written)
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
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_dir(label: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("nac-apps-nacb-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn validate_entry_path_enforces_allowed_top_folders() {
        // Flat app package (allowed_tops = None)
        assert!(validate_entry_path("app.toml", None).is_ok());
        assert!(validate_entry_path("sub/icon.png", None).is_ok());
        assert!(validate_entry_path("../escape", None).is_err());

        // Launcher-only package (rejects apps/)
        let launcher_tops = Some(&["launcher", "nac-launcher-setup"][..]);
        assert!(validate_entry_path("launcher/nac-launcher", launcher_tops).is_ok());
        assert!(validate_entry_path("launcher/glibc/ld-linux.so.3", launcher_tops).is_ok());
        assert!(validate_entry_path("nac-launcher-setup", launcher_tops).is_ok());
        assert!(validate_entry_path("nac-launcher-setup/sub", launcher_tops).is_err());
        assert!(validate_entry_path("apps/demo/app.toml", launcher_tops).is_err());
        assert!(validate_entry_path("launcher/unexpected", launcher_tops).is_err());

        // Full bundle
        let full_tops = Some(&["launcher", "apps"][..]);
        assert!(validate_entry_path("apps/van-diesel/app.toml", full_tops).is_ok());
        assert!(validate_entry_path("apps/launcher/bin", full_tops).is_err());
    }

    #[test]
    fn unpack_stream_skips_listed_files() {
        let dir = temp_dir("skip");
        let mut map = BTreeMap::new();
        map.insert("nac-launcher-setup".to_owned(), (0o755, b"setup-bytes".to_vec()));
        map.insert("launcher/nac-launcher".to_owned(), (0o755, b"launcher-bytes".to_vec()));
        let archive = encode_map(&map).unwrap();

        let tops = Some(&["launcher", "nac-launcher-setup"][..]);
        let written =
            unpack_stream(&mut &archive[..], archive.len(), &dir, tops, &["nac-launcher-setup"])
                .unwrap();
        assert_eq!(written.len(), 1);
        assert!(written.contains("launcher/nac-launcher"));
        assert!(!dir.join("nac-launcher-setup").exists());
        assert_eq!(fs::read(dir.join("launcher/nac-launcher")).unwrap(), b"launcher-bytes");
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

    #[test]
    fn extract_entry_validates_and_extracts_target_in_ram() {
        let mut map = BTreeMap::new();
        map.insert("nac-launcher-setup".to_owned(), (0o755, b"setup-bytes".to_vec()));
        map.insert("launcher/nac-launcher".to_owned(), (0o755, b"launcher-bytes".to_vec()));
        let archive = encode_map(&map).unwrap();

        assert_eq!(
            extract_entry(&archive, "nac-launcher-setup").unwrap().as_deref(),
            Some(&b"setup-bytes"[..])
        );
        assert_eq!(extract_entry(&archive, "missing").unwrap(), None);

        // Bad magic, truncated payload, and duplicate/escaping entries are rejected.
        assert!(extract_entry(b"BADMAGIC", "nac-launcher-setup").is_err());
        assert!(extract_entry(&archive[..archive.len() - 3], "nac-launcher-setup").is_err());

        let mut dup = archive.clone();
        dup.extend_from_slice(&archive[8..]);
        assert!(extract_entry(&dup, "nac-launcher-setup").is_err());

        let mut bad_path = Vec::from(&BUNDLE_MAGIC[..]);
        bad_path.extend_from_slice(&(6u16).to_le_bytes());
        bad_path.extend_from_slice(&0o644u32.to_le_bytes());
        bad_path.extend_from_slice(&1u64.to_le_bytes());
        bad_path.extend_from_slice(b"../bad");
        bad_path.push(b'x');
        assert!(extract_entry(&bad_path, "../bad").is_err());
    }
}
