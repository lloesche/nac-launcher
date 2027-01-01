//! Host-side release package builder: packs per-app and launcher `NACB` v1 packages via
//! [`nac_apps::nacb::encode_map`], verifies every package by unpacking it with
//! [`nac_apps::nacb::unpack_stream`], enforces version/size/immutability guardrails against the
//! previous tagged release, and writes `update.toml` with the SHA-256 of each package.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use nac_apps::nacb::{BUNDLED_MARKER, encode_map, is_arm32_elf, unpack_stream};
use nac_apps::{AppVersion, load_manifest, validate_app_id};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::bundle::walk_dir_sorted;

/// Maximum allowed `.nacb` package size (matches the launcher's download limit).
pub const MAX_PACKAGE_BYTES: usize = 32 * 1024 * 1024;

/// Default `min_launcher_version` when an app's `app.toml` does not specify one.
const DEFAULT_MIN_LAUNCHER: &str = "0.1.0";

/// Top-level entries allowed in a launcher update package.
const LAUNCHER_PKG_TOPS: &[&str] = &["launcher", "nac-launcher-setup"];

#[derive(Deserialize)]
struct PrevManifest {
    release: String,
    #[serde(default)]
    apps: Vec<PrevApp>,
}

#[derive(Deserialize)]
struct PrevApp {
    id: String,
    version: String,
    sha256: String,
}

#[derive(Deserialize)]
struct AppExtra {
    #[serde(default)]
    min_launcher_version: Option<String>,
}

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
    min_launcher_version: String,
}

/// Builds `nac-launcher-<ver>.nacb`, `<app-id>-<ver>.nacb`, and `update.toml` into `out_dir`,
/// enforcing all release guardrails and unpacking every generated `.nacb` with
/// [`nac_apps::nacb::unpack_stream`] to verify wire-format validity.
///
/// `release_tag` is the release that the packages are published in, for their download addresses.
pub fn build_release_packages(
    release_version: &str,
    release_tag: &str,
    bundle_dir: &Path,
    setup_bin: &Path,
    out_dir: &Path,
    prev_dir: Option<&Path>,
) -> Result<(), String> {
    build_release_packages_with_limit(
        release_version,
        release_tag,
        bundle_dir,
        setup_bin,
        out_dir,
        prev_dir,
        MAX_PACKAGE_BYTES,
    )
}

fn build_release_packages_with_limit(
    release_version: &str,
    release_tag: &str,
    bundle_dir: &Path,
    setup_bin: &Path,
    out_dir: &Path,
    prev_dir: Option<&Path>,
    max_pkg_bytes: usize,
) -> Result<(), String> {
    let rel_ver = parse_strict_release_version(release_version)?;
    fs::create_dir_all(out_dir).map_err(|err| format!("create {}: {err}", out_dir.display()))?;

    let prev = load_prev_manifest(prev_dir)?;
    if let Some(ref prev_m) = prev {
        let prev_rel = parse_strict_release_version(prev_m.release.trim_start_matches('v'))?;
        if rel_ver <= prev_rel {
            return Err(format!(
                "release version {release_version} must be strictly newer than previous release {}",
                prev_m.release
            ));
        }
    }
    let prev_apps: BTreeMap<String, PrevApp> =
        prev.map(|m| m.apps.into_iter().map(|a| (a.id.clone(), a)).collect()).unwrap_or_default();

    let launcher =
        build_launcher_package(bundle_dir, setup_bin, release_version, out_dir, max_pkg_bytes)?;
    let apps = build_app_packages(bundle_dir, out_dir, &prev_apps, max_pkg_bytes)?;

    let manifest =
        toml::to_string(&Manifest { release: release_tag, launcher: &launcher, apps: &apps })
            .map_err(|err| format!("serialize update.toml: {err}"))?;
    let path = out_dir.join("update.toml");
    fs::write(&path, manifest).map_err(|err| format!("write {}: {err}", path.display()))?;

    Ok(())
}

fn parse_strict_release_version(raw: &str) -> Result<AppVersion, String> {
    let v = AppVersion::parse(raw).map_err(|err| format!("invalid version {raw:?}: {err}"))?;
    if v.dev.is_some() {
        return Err(format!("expected MAJOR.MINOR.PATCH version without -dev suffix, got {raw:?}"));
    }
    Ok(v)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn load_prev_manifest(prev_dir: Option<&Path>) -> Result<Option<PrevManifest>, String> {
    let Some(dir) = prev_dir else {
        return Ok(None);
    };
    let path = dir.join("update.toml");
    if !path.is_file() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&path).map_err(|err| format!("read {}: {err}", path.display()))?;
    let parsed: PrevManifest =
        toml::from_str(&raw).map_err(|err| format!("parse {}: {err}", path.display()))?;
    Ok(Some(parsed))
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
    if !is_arm32_elf(&setup_bytes) {
        return Err(format!("{}: not a 32-bit ARM ELF binary", setup_bin.display()));
    }

    let launcher_bin = bundle_dir.join("launcher/nac-launcher");
    let launcher_bytes =
        fs::read(&launcher_bin).map_err(|err| format!("read {}: {err}", launcher_bin.display()))?;
    if !is_arm32_elf(&launcher_bytes) {
        return Err(format!("{}: not a 32-bit ARM ELF binary", launcher_bin.display()));
    }

    let mut entries: BTreeMap<String, (u32, Vec<u8>)> = BTreeMap::new();
    entries.insert("nac-launcher-setup".to_owned(), (0o755, setup_bytes));
    entries.insert("launcher/nac-launcher".to_owned(), (0o755, launcher_bytes));

    let glibc_dir = bundle_dir.join("launcher/glibc");
    if glibc_dir.is_dir() {
        let ld_path = glibc_dir.join("ld-linux.so.3");
        if ld_path.exists() {
            let ld_bytes =
                fs::read(&ld_path).map_err(|err| format!("read {}: {err}", ld_path.display()))?;
            if !is_arm32_elf(&ld_bytes) {
                return Err(format!("{}: not a 32-bit ARM ELF loader", ld_path.display()));
            }
        }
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

    verify_unpack(&blob, Some(LAUNCHER_PKG_TOPS), &[])?;

    let file = format!("nac-launcher-{version}.nacb");
    let dest = out_dir.join(&file);
    fs::write(&dest, &blob).map_err(|err| format!("write {}: {err}", dest.display()))?;
    Ok(BuiltLauncher { version: version.to_owned(), file, sha256: sha256_hex(&blob) })
}

fn build_app_packages(
    bundle_dir: &Path,
    out_dir: &Path,
    prev_apps: &BTreeMap<String, PrevApp>,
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
        let folder_name = app_dir
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| format!("non-UTF-8 app folder: {}", app_dir.display()))?;
        validate_app_id(folder_name)
            .map_err(|err| format!("invalid app id {folder_name:?}: {err}"))?;
        let manifest = load_manifest(app_dir.clone())?;
        let app_id = manifest.id.to_string();
        if app_id != folder_name {
            return Err(format!("app folder {folder_name:?} does not match id {app_id:?}"));
        }
        let version_str = manifest.version.to_string();
        let ver = parse_strict_release_version(&version_str)?;

        let toml_raw = fs::read_to_string(app_dir.join("app.toml"))
            .map_err(|err| format!("read {}/app.toml: {err}", app_dir.display()))?;
        let extra: AppExtra = toml::from_str(&toml_raw)
            .map_err(|err| format!("parse {}/app.toml: {err}", app_dir.display()))?;
        let min_launcher =
            extra.min_launcher_version.unwrap_or_else(|| DEFAULT_MIN_LAUNCHER.to_owned());
        parse_strict_release_version(&min_launcher)?;

        let prog_path = manifest.program_path();
        let prog_bytes =
            fs::read(&prog_path).map_err(|err| format!("read {}: {err}", prog_path.display()))?;
        if !is_arm32_elf(&prog_bytes) {
            return Err(format!("{}: not a 32-bit ARM ELF binary", prog_path.display()));
        }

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

        verify_unpack(&blob, None, &[])?;

        let sha256 = sha256_hex(&blob);
        if let Some(prev) = prev_apps.get(&app_id) {
            let prev_ver = parse_strict_release_version(&prev.version)?;
            if ver < prev_ver {
                return Err(format!(
                    "app '{app_id}' version decreased: {} -> {version_str}",
                    prev.version
                ));
            }
            if ver == prev_ver && sha256 != prev.sha256 {
                return Err(format!(
                    "app '{app_id}' changed without bumping version in app.toml (still \
                     {version_str}; expected sha256 {}, got {sha256})",
                    prev.sha256
                ));
            }
        }

        let file = format!("{app_id}-{version_str}.nacb");
        let dest = out_dir.join(&file);
        fs::write(&dest, &blob).map_err(|err| format!("write {}: {err}", dest.display()))?;
        results.push(BuiltApp {
            id: app_id,
            name: manifest.name,
            version: version_str,
            file,
            sha256,
            min_launcher_version: min_launcher,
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

fn verify_unpack(
    blob: &[u8],
    allowed_tops: Option<&[&str]>,
    skip_files: &[&str],
) -> Result<(), String> {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = std::env::temp_dir().join(format!("nac-pkg-verify-{}-{id}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).map_err(|err| format!("create verify dir: {err}"))?;
    let mut slice = blob;
    let res = unpack_stream(&mut slice, blob.len(), &tmp, allowed_tops, skip_files);
    let _ = fs::remove_dir_all(&tmp);
    res.map(|_| ()).map_err(|err| format!("self-check unpack failed: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_arm32_elf(tag: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; 64];
        buf[0..6].copy_from_slice(b"\x7fELF\x01\x01");
        buf[18..20].copy_from_slice(&[40, 0]);
        buf.extend_from_slice(tag);
        buf
    }

    fn temp_dir(label: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir()
            .join(format!("nac-packages-test-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn seed_bundle(root: &Path, app_ver: &str, app_tag: &[u8]) -> PathBuf {
        let bundle = root.join("bundle");
        fs::create_dir_all(bundle.join("launcher/glibc")).unwrap();
        fs::create_dir_all(bundle.join("apps/demo")).unwrap();
        fs::write(bundle.join("launcher/nac-launcher"), fake_arm32_elf(b"launcher")).unwrap();
        fs::write(bundle.join("launcher/glibc/ld-linux.so.3"), fake_arm32_elf(b"ld")).unwrap();
        fs::write(
            bundle.join("apps/demo/app.toml"),
            format!(
                "id = \"demo\"\nversion = \"{app_ver}\"\nname = \"Demo\"\nprogram = \"demo\"\n\
                 kind = \"task\"\n"
            ),
        )
        .unwrap();
        fs::write(bundle.join("apps/demo/demo"), fake_arm32_elf(app_tag)).unwrap();
        let setup = root.join("nac-launcher-setup");
        fs::write(&setup, fake_arm32_elf(b"setup")).unwrap();
        bundle
    }

    #[test]
    fn packs_unpacks_and_enforces_version_and_hash_guardrails() {
        let root = temp_dir("guardrails");
        let bundle = seed_bundle(&root, "0.2.0", b"app-v1");
        let setup = root.join("nac-launcher-setup");
        let out1 = root.join("out1");

        build_release_packages("0.2.0", "v0.2.0", &bundle, &setup, &out1, None).unwrap();
        assert!(out1.join("nac-launcher-0.2.0.nacb").is_file());
        assert!(out1.join("demo-0.2.0.nacb").is_file());
        assert!(out1.join("update.toml").is_file());

        // 1. Same or older release tag is refused.
        let out_old = root.join("out_old");
        let err = build_release_packages("0.2.0", "v0.2.0", &bundle, &setup, &out_old, Some(&out1))
            .unwrap_err();
        assert!(err.contains("strictly newer"), "{err}");

        // 2. Newer release with unchanged app keeps identical hash and succeeds.
        let out2 = root.join("out2");
        build_release_packages("0.3.0", "v0.3.0", &bundle, &setup, &out2, Some(&out1)).unwrap();
        assert_eq!(
            fs::read(out1.join("demo-0.2.0.nacb")).unwrap(),
            fs::read(out2.join("demo-0.2.0.nacb")).unwrap()
        );

        // 3. Changed app binary without bumping app.toml version is refused.
        fs::write(bundle.join("apps/demo/demo"), fake_arm32_elf(b"app-v2-unbumped")).unwrap();
        let out3 = root.join("out3");
        let err = build_release_packages("0.3.0", "v0.3.0", &bundle, &setup, &out3, Some(&out1))
            .unwrap_err();
        assert!(err.contains("changed without bumping version"), "{err}");

        // 4. App version regression is refused.
        fs::write(
            bundle.join("apps/demo/app.toml"),
            "id = \"demo\"\nversion = \"0.1.0\"\nname = \"Demo\"\nprogram = \"demo\"\n\
             kind = \"task\"\n",
        )
        .unwrap();
        let out4 = root.join("out4");
        let err = build_release_packages("0.3.0", "v0.3.0", &bundle, &setup, &out4, Some(&out1))
            .unwrap_err();
        assert!(err.contains("version decreased"), "{err}");

        // 5. The package size limit is enforced.
        let out5 = root.join("out5");
        let err =
            build_release_packages_with_limit("0.3.0", "v0.3.0", &bundle, &setup, &out5, None, 100)
                .unwrap_err();
        assert!(err.contains("exceeding limit"), "{err}");
        let _ = fs::remove_dir_all(&root);
    }
}
