//! Zero-dependency `NACB` v1 package encoder and unpacker shared by on-car updates and tests.
//!
//! Wire format (little-endian, deterministic, identical to `nac-launcher-setup`):
//! - 8-byte header: `b"NACB\x01\x00\x00\x00"`
//! - Repeated entries until EOF:
//!   - `path_len: u16`
//!   - `mode: u32` (Unix permission bits, e.g. `0o755` or `0o644`)
//!   - `data_len: u64`
//!   - `path: [u8; path_len]` (UTF-8 relative path)
//!   - `data: [u8; data_len]`

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;

use nac_apps::{AppId, AppVersion, read_bounded};

/// Archive header magic + format version 1.
pub const BUNDLE_MAGIC: &[u8; 8] = b"NACB\x01\x00\x00\x00";

/// Marker file inside every bundled app folder containing `<id>\n`.
pub const BUNDLED_MARKER: &str = ".bundled";

/// Minimum size of a 32-bit ELF header (`Elf32_Ehdr`).
const ELF32_HEADER_LEN: usize = 52;

/// Maximum byte size accepted when reading `.bundled`.
const MAX_BUNDLED_MARKER_BYTES: u64 = 128;

/// Returns `true` if `bytes` begins with a valid 32-bit little-endian ARM ELF header.
pub fn is_arm32_elf(bytes: &[u8]) -> bool {
    bytes.len() >= ELF32_HEADER_LEN
        && bytes.starts_with(b"\x7fELF\x01\x01")
        && bytes[18..20] == [40, 0]
}

/// Returns `true` iff `dir/.bundled` exists, fits within [`MAX_BUNDLED_MARKER_BYTES`], and
/// contains `id` (trimmed).
pub fn is_bundled_app(dir: &Path, id: &AppId) -> bool {
    let expected = id.to_string();
    read_bounded(&dir.join(BUNDLED_MARKER), MAX_BUNDLED_MARKER_BYTES)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .is_some_and(|s| s.trim() == expected)
}

/// Parsed entry slice borrowed from an in-RAM `NACB` buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NacbEntry<'a> {
    pub path: &'a str,
    pub mode: u32,
    pub data: &'a [u8],
}

/// Parses and validates all entries of an in-RAM `NACB` v1 package without writing to disk.
pub fn parse_nacb(bytes: &[u8]) -> Result<Vec<NacbEntry<'_>>, String> {
    if bytes.len() < BUNDLE_MAGIC.len() || &bytes[..8] != BUNDLE_MAGIC {
        return Err("Invalid package header.".to_owned());
    }
    let mut pos = 8usize;
    let mut seen = BTreeSet::new();
    let mut entries = Vec::new();

    while pos < bytes.len() {
        let hdr = bytes.get(pos..pos + 14).ok_or_else(|| "Truncated package header.".to_owned())?;
        pos += 14;
        let path_len = u16::from_le_bytes([hdr[0], hdr[1]]) as usize;
        let mode = u32::from_le_bytes([hdr[2], hdr[3], hdr[4], hdr[5]]);
        let data_len_u64 = u64::from_le_bytes([
            hdr[6], hdr[7], hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13],
        ]);
        if path_len == 0 || path_len > 512 {
            return Err("Invalid path length in package.".to_owned());
        }
        let path_bytes =
            bytes.get(pos..pos + path_len).ok_or_else(|| "Truncated package path.".to_owned())?;
        pos += path_len;
        let path =
            std::str::from_utf8(path_bytes).map_err(|_| "Non-UTF-8 path in package.".to_owned())?;
        validate_entry_path(path)?;
        if !seen.insert(path) {
            return Err(format!("Duplicate entry in package: {path}"));
        }
        let data_len =
            usize::try_from(data_len_u64).map_err(|_| "Package entry too large.".to_owned())?;
        let end = pos.checked_add(data_len).ok_or_else(|| "Package length overflow.".to_owned())?;
        let data = bytes.get(pos..end).ok_or_else(|| "Truncated package data.".to_owned())?;
        pos = end;
        entries.push(NacbEntry { path, mode, data });
    }

    if entries.is_empty() {
        return Err("Package is empty.".to_owned());
    }
    Ok(entries)
}

/// Unpacks a verified per-app `NACB` package into `stage_dir`, setting Unix permissions before
/// `sync_all()` on every file and flushing every directory.
///
/// Any failure cleans up `stage_dir` so half-unpacked `.stg` folders are never leaked on eMMC.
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
    let entries = parse_nacb(nacb_bytes)?;
    let prefix = format!("apps/{expected_id}/");

    if stage_dir.exists() {
        fs::remove_dir_all(stage_dir)
            .map_err(|e| format!("Could not clean staging folder [{e}]."))?;
    }
    fs::create_dir_all(stage_dir).map_err(|e| format!("Could not create staging folder [{e}]."))?;

    let mut seen_rel = BTreeSet::new();
    for entry in entries {
        let rel = entry.path.strip_prefix(&prefix).unwrap_or(entry.path);
        if rel.starts_with("apps/") || rel.starts_with("launcher/") {
            return Err(format!("Unexpected path in app package: {}", entry.path));
        }
        validate_entry_path(rel)?;
        if !seen_rel.insert(rel) {
            return Err(format!("Duplicate relative path in app package: {rel}"));
        }
        let dest = stage_dir.join(rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Could not create staging subfolder [{e}]."))?;
        }
        write_file_synced(&dest, entry.mode, entry.data)?;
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
        let mut hdr = [0u8; ELF32_HEADER_LEN];
        let mut f =
            File::open(&prog_path).map_err(|e| format!("Could not open app binary [{e}]."))?;
        if f.read_exact(&mut hdr).is_err() || !is_arm32_elf(&hdr) {
            return Err("App binary is not a 32-bit ARM ELF executable.".to_owned());
        }
    }

    fsync_dir_recursive(stage_dir);
    Ok(())
}

/// Validates a relative path inside a `NACB` archive (no leading `/`, no `\`, no `..`, no NUL).
pub fn validate_entry_path(rel: &str) -> Result<(), String> {
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\\') || rel.contains('\0') {
        return Err(format!("Invalid package path: {rel:?}"));
    }
    for part in rel.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(format!("Invalid package path component in {rel:?}"));
        }
    }
    Ok(())
}

#[cfg_attr(not(unix), allow(unused_variables))]
fn write_file_synced(dest: &Path, mode: u32, data: &[u8]) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(dest)
        .map_err(|e| classify_storage_err("Could not create staged file", &e))?;
    file.write_all(data).map_err(|e| classify_storage_err("Could not write staged file", &e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(mode & 0o777))
            .map_err(|e| format!("Could not set permissions on {} [{e}].", dest.display()))?;
    }
    file.sync_all().map_err(|e| classify_storage_err("Could not flush staged file", &e))?;
    Ok(())
}

fn classify_storage_err(context: &str, err: &io::Error) -> String {
    if err.kind() == io::ErrorKind::StorageFull || err.raw_os_error() == Some(28) {
        "Not enough free space on storage.".to_owned()
    } else {
        format!("{context} [{err}].")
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
    if let Ok(f) = File::open(dir) {
        let _ = f.sync_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn encode_nacb(entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
        let mut map: BTreeMap<&str, (u32, &[u8])> = BTreeMap::new();
        for &(path, mode, data) in entries {
            map.insert(path, (mode, data));
        }
        let mut out = Vec::new();
        out.extend_from_slice(BUNDLE_MAGIC);
        for (path, (mode, data)) in map {
            out.extend_from_slice(&(path.len() as u16).to_le_bytes());
            out.extend_from_slice(&mode.to_le_bytes());
            out.extend_from_slice(&(data.len() as u64).to_le_bytes());
            out.extend_from_slice(path.as_bytes());
            out.extend_from_slice(data);
        }
        out
    }

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("nac-nacb-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fake_arm_elf() -> Vec<u8> {
        let mut b = vec![0u8; 64];
        b[..6].copy_from_slice(b"\x7fELF\x01\x01");
        b[18] = 40;
        b[19] = 0;
        b
    }

    #[test]
    fn encodes_and_unpacks_app_package_with_validation() {
        let id = AppId::parse("van-diesel").unwrap();
        let ver = AppVersion::parse("0.2.0").unwrap();
        let toml = b"id = \"van-diesel\"\nversion = \"0.2.0\"\nname = \"Van Diesel\"\nprogram = \"van-diesel\"\nkind = \"top\"\n";
        let elf = fake_arm_elf();
        let pkg = encode_nacb(&[
            ("app.toml", 0o644, toml),
            ("van-diesel", 0o755, &elf),
            (".bundled", 0o644, b"van-diesel\n"),
        ]);

        let dir = temp_dir("ok");
        let stg = dir.join("van-diesel-0.2.0.stg");
        unpack_app_package(&pkg, &stg, &id, &ver, true).unwrap();
        assert!(is_bundled_app(&stg, &id));
        assert_eq!(nac_apps::load_manifest(stg.clone()).unwrap().version, ver);

        // Version mismatch between app.toml and signed manifest is rejected.
        let wrong_ver = AppVersion::parse("0.3.0").unwrap();
        let err = unpack_app_package(&pkg, &stg, &id, &wrong_ver, true).unwrap_err();
        assert!(err.contains("signed version"), "{err}");
        assert!(!stg.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleans_up_stage_dir_on_failure_and_rejects_duplicate_stripped_paths() {
        assert!(validate_entry_path("../etc/passwd").is_err());
        assert!(validate_entry_path("/etc/passwd").is_err());
        assert!(validate_entry_path("a\\b").is_err());

        let id = AppId::parse("van-diesel").unwrap();
        let ver = AppVersion::parse("0.2.0").unwrap();
        let toml = b"id = \"van-diesel\"\nversion = \"0.2.0\"\nname = \"Van Diesel\"\nprogram = \"van-diesel\"\nkind = \"top\"\n";
        let bad_pkg = encode_nacb(&[
            ("app.toml", 0o644, toml),
            ("van-diesel", 0o755, b"not-an-elf"),
            (".bundled", 0o644, b"van-diesel\n"),
        ]);

        let dir = temp_dir("bad-elf");
        let stg = dir.join("van-diesel-0.2.0.stg");
        let err = unpack_app_package(&bad_pkg, &stg, &id, &ver, true).unwrap_err();
        assert!(err.contains("ARM ELF"), "{err}");
        assert!(!stg.exists(), "failed unpack must remove stage_dir");

        // Archive containing both `apps/van-diesel/app.toml` and `app.toml` is rejected.
        let dup_pkg = encode_nacb(&[
            ("app.toml", 0o644, toml),
            ("apps/van-diesel/app.toml", 0o644, toml),
            ("van-diesel", 0o755, &fake_arm_elf()),
            (".bundled", 0o644, b"van-diesel\n"),
        ]);
        let err2 = unpack_app_package(&dup_pkg, &stg, &id, &ver, true).unwrap_err();
        assert!(err2.contains("Duplicate"), "{err2}");
        assert!(!stg.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn storage_full_error_maps_to_clear_sentence() {
        let enospc = io::Error::from_raw_os_error(28);
        assert_eq!(
            classify_storage_err("Could not write staged file", &enospc),
            "Not enough free space on storage."
        );
        let full = io::Error::new(io::ErrorKind::StorageFull, "disk full");
        assert_eq!(
            classify_storage_err("Could not flush staged file", &full),
            "Not enough free space on storage."
        );
    }
}
