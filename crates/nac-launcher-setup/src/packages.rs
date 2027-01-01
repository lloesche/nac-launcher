//! Host-side release package builder: packs per-app and launcher `NACB` v1 packages via
//! [`nac_apps::nacb::encode_map`] and writes `update.toml` with the SHA-256 of each package.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use nac_apps::load_manifest;
use nac_apps::nacb::{BUNDLED_MARKER, encode_map};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::bundle::walk_dir_sorted;

/// Maximum allowed `.nacb` package size (matches the launcher's download limit).
pub const MAX_PACKAGE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Serialize)]
struct Manifest<'a> {
    release: &'a str,
    launcher: &'a BuiltLauncher,
    apps: &'a [BuiltApp],
}

#[derive(Serialize)]
struct BuiltLauncher {
    version: String,
    file: String,
    sha256: String,
}

#[derive(Serialize)]
struct BuiltApp {
    id: String,
    name: String,
    version: String,
    file: String,
    sha256: String,
}

/// Builds `nac-launcher-<ver>.nacb`, `<app-id>-<ver>.nacb`, and `update.toml` into `out_dir`.
///
/// `release_tag` is the release that the packages are published in, for their download addresses.
pub fn build_release_packages(
    release_version: &str,
    release_tag: &str,
    bundle_dir: &Path,
    setup_bin: &Path,
    out_dir: &Path,
) -> Result<(), String> {
    build_release_packages_with_limit(
        release_version,
        release_tag,
        bundle_dir,
        setup_bin,
        out_dir,
        MAX_PACKAGE_BYTES,
    )
}

fn build_release_packages_with_limit(
    release_version: &str,
    release_tag: &str,
    bundle_dir: &Path,
    setup_bin: &Path,
    out_dir: &Path,
    max_pkg_bytes: usize,
) -> Result<(), String> {
    fs::create_dir_all(out_dir).map_err(|err| format!("create {}: {err}", out_dir.display()))?;

    let launcher =
        build_launcher_package(bundle_dir, setup_bin, release_version, out_dir, max_pkg_bytes)?;
    let apps = build_app_packages(bundle_dir, out_dir, max_pkg_bytes)?;

    let manifest =
        toml::to_string(&Manifest { release: release_tag, launcher: &launcher, apps: &apps })
            .map_err(|err| format!("serialize update.toml: {err}"))?;
    let path = out_dir.join("update.toml");
    fs::write(&path, manifest).map_err(|err| format!("write {}: {err}", path.display()))?;

    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn build_launcher_package(
    bundle_dir: &Path,
    setup_bin: &Path,
    version: &str,
    out_dir: &Path,
    max_pkg_bytes: usize,
) -> Result<BuiltLauncher, String> {
    let setup_bytes =
        fs::read(setup_bin).map_err(|err| format!("read {}: {err}", setup_bin.display()))?;
    let launcher_bin = bundle_dir.join("launcher/nac-launcher");
    let launcher_bytes =
        fs::read(&launcher_bin).map_err(|err| format!("read {}: {err}", launcher_bin.display()))?;

    let mut entries: BTreeMap<String, (u32, Vec<u8>)> = BTreeMap::new();
    entries.insert("nac-launcher-setup".to_owned(), (0o755, setup_bytes));
    entries.insert("launcher/nac-launcher".to_owned(), (0o755, launcher_bytes));

    let glibc_dir = bundle_dir.join("launcher/glibc");
    if glibc_dir.is_dir() {
        walk_dir(&glibc_dir, "launcher/glibc", &mut entries, &|key| {
            if key == "launcher/glibc/ld-linux.so.3" { 0o755 } else { 0o644 }
        })?;
    }

    let blob = encode_map(&entries)?;
    if blob.len() > max_pkg_bytes {
        return Err(format!(
            "launcher package is {} bytes, exceeding limit of {max_pkg_bytes} bytes",
            blob.len()
        ));
    }

    let file = format!("nac-launcher-{version}.nacb");
    let dest = out_dir.join(&file);
    fs::write(&dest, &blob).map_err(|err| format!("write {}: {err}", dest.display()))?;
    Ok(BuiltLauncher { version: version.to_owned(), file, sha256: sha256_hex(&blob) })
}

fn build_app_packages(
    bundle_dir: &Path,
    out_dir: &Path,
    max_pkg_bytes: usize,
) -> Result<Vec<BuiltApp>, String> {
    let apps_root = bundle_dir.join("apps");
    if !apps_root.is_dir() {
        return Ok(Vec::new());
    }

    let mut dirs: Vec<PathBuf> = Vec::new();
    for entry in
        fs::read_dir(&apps_root).map_err(|err| format!("read {}: {err}", apps_root.display()))?
    {
        let entry = entry.map_err(|err| format!("read {}: {err}", apps_root.display()))?;
        let ty =
            entry.file_type().map_err(|err| format!("stat {}: {err}", entry.path().display()))?;
        if !ty.is_dir() {
            return Err(format!("unexpected non-directory in apps/: {}", entry.path().display()));
        }
        dirs.push(entry.path());
    }
    dirs.sort();

    let mut results = Vec::new();
    for app_dir in dirs {
        let manifest = load_manifest(app_dir.clone())?;
        let app_id = manifest.id.to_string();
        let version_str = manifest.version.to_string();
        let program = manifest.program.clone();
        let mut entries: BTreeMap<String, (u32, Vec<u8>)> = BTreeMap::new();
        walk_dir(&app_dir, "", &mut entries, &|key| if key == program { 0o755 } else { 0o644 })?;
        entries.insert(BUNDLED_MARKER.to_owned(), (0o644, format!("{app_id}\n").into_bytes()));

        let blob = encode_map(&entries)?;
        if blob.len() > max_pkg_bytes {
            return Err(format!(
                "app package '{app_id}' is {} bytes, exceeding limit of {max_pkg_bytes} bytes",
                blob.len()
            ));
        }

        let sha256 = sha256_hex(&blob);
        let file = format!("{app_id}-{version_str}.nacb");
        let dest = out_dir.join(&file);
        fs::write(&dest, &blob).map_err(|err| format!("write {}: {err}", dest.display()))?;
        results.push(BuiltApp {
            id: app_id,
            name: manifest.name,
            version: version_str,
            file,
            sha256,
        });
    }
    Ok(results)
}

fn walk_dir(
    root: &Path,
    prefix: &str,
    out: &mut BTreeMap<String, (u32, Vec<u8>)>,
    mode_fn: &dyn Fn(&str) -> u32,
) -> Result<(), String> {
    walk_dir_sorted(root, &mut |path, child_rel, is_dir| {
        if is_dir {
            return Ok(());
        }
        let rel_str = child_rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        let key = if prefix.is_empty() { rel_str } else { format!("{prefix}/{rel_str}") };
        let data = fs::read(path).map_err(|err| format!("read {}: {err}", path.display()))?;
        out.insert(key.clone(), (mode_fn(&key), data));
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir()
            .join(format!("nac-packages-test-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn packs_launcher_and_apps_up_to_the_size_limit() {
        let root = temp_dir("pack");
        let bundle = root.join("bundle");
        fs::create_dir_all(bundle.join("launcher/glibc")).unwrap();
        fs::create_dir_all(bundle.join("apps/demo")).unwrap();
        fs::write(bundle.join("launcher/nac-launcher"), b"launcher").unwrap();
        fs::write(bundle.join("launcher/glibc/ld-linux.so.3"), b"ld").unwrap();
        fs::write(
            bundle.join("apps/demo/app.toml"),
            "id = \"demo\"\nversion = \"0.2.0\"\nname = \"Demo\"\nprogram = \"demo\"\n\
             kind = \"task\"\n",
        )
        .unwrap();
        fs::write(bundle.join("apps/demo/demo"), b"app").unwrap();
        let setup = root.join("nac-launcher-setup");
        fs::write(&setup, b"setup").unwrap();

        let out = root.join("out");
        build_release_packages("0.2.0", "v0.2.0", &bundle, &setup, &out).unwrap();
        assert!(out.join("nac-launcher-0.2.0.nacb").is_file());
        assert!(out.join("demo-0.2.0.nacb").is_file());
        assert!(out.join("update.toml").is_file());

        let err = build_release_packages_with_limit("0.2.0", "v0.2.0", &bundle, &setup, &out, 100)
            .unwrap_err();
        assert!(err.contains("exceeding limit"), "{err}");
        let _ = fs::remove_dir_all(&root);
    }
}
