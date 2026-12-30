//! App discovery, manifest parsing (`app.toml`), and icon pre-decode validation.
//!
//! Each installed app lives in `/mnt/mmc_ovip_rw/apps/<id>/` with an `app.toml`. Folder names are
//! validated (`a-z`, `0-9`, `-`), unknown TOML keys are ignored so newer apps run on older
//! launchers, and broken manifests are logged and skipped rather than failing the launcher.

use std::fmt;
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Maximum length of an app identifier (directory name).
pub const MAX_APP_ID_LEN: usize = 64;

/// Maximum byte size of an app's `app.toml` file.
pub const MAX_MANIFEST_BYTES: u64 = 16 * 1024;

/// Maximum byte size of an app's `icon.png` file before decoding.
pub const MAX_ICON_BYTES: u64 = 256 * 1024;

/// Maximum width or height (in pixels) of an app's `icon.png` before full decoding.
pub const MAX_ICON_DIMENSION: u32 = 512;

/// Validated app identifier (`a-z`, `0-9`, `-`; non-empty, not starting with `-`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AppId(String);

impl AppId {
    /// Parses and validates an app identifier.
    pub fn parse(raw: &str) -> Result<Self, &'static str> {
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

/// Kind of app, determining its systemd unit template and exclusivity rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AppKind {
    /// Runs once to perform an action and exits; systemd runs `--release` afterwards.
    Task,
    /// Long-running dashboard on the top screen; at most one runs at a time.
    Top,
}

/// Validated metadata for an installed app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppManifest {
    pub id: AppId,
    pub name: String,
    pub icon: Option<String>,
    pub program: String,
    pub kind: AppKind,
    pub on_boot: bool,
    pub on_ignition: bool,
    pub dir: PathBuf,
}

impl AppManifest {
    /// Returns `true` if the app supports autostart (either on boot or on ignition).
    pub fn can_autostart(&self) -> bool {
        self.on_boot || self.on_ignition
    }

    /// Returns the full path to the app's executable inside its folder.
    pub fn program_path(&self) -> PathBuf {
        self.dir.join(&self.program)
    }

    /// Returns the full path to the app's icon file, if configured.
    pub fn icon_path(&self) -> Option<PathBuf> {
        self.icon.as_deref().map(|name| self.dir.join(name))
    }
}

/// Raw TOML schema for `app.toml`. Unknown keys are ignored by default in `serde`.
#[derive(Deserialize)]
struct RawManifest {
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

/// Validates that a manifest filename stays inside the app folder (single plain filename).
fn is_plain_filename(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
        && !name.bytes().any(|b| b.is_ascii_control())
}

/// Parses an `app.toml` string for an app at `dir` with validated `id`.
pub fn parse_manifest(id: AppId, dir: PathBuf, content: &str) -> Result<AppManifest, String> {
    let raw: RawManifest = toml::from_str(content).map_err(|e| format!("invalid app.toml: {e}"))?;
    let name = raw.name.trim().to_owned();
    if name.is_empty() {
        return Err("app name is empty".to_owned());
    }
    if !is_plain_filename(&raw.program) {
        return Err("program must be a plain filename in the app folder".to_owned());
    }
    let icon = match raw.icon {
        Some(ref s) if !s.is_empty() => {
            if !is_plain_filename(s) {
                return Err("icon must be a plain filename in the app folder".to_owned());
            }
            Some(s.clone())
        }
        _ => None,
    };
    Ok(AppManifest {
        id,
        name,
        icon,
        program: raw.program,
        kind: raw.kind,
        on_boot: raw.on_boot,
        on_ignition: raw.on_ignition,
        dir,
    })
}

/// Scans `apps_dir` for valid app folders, sorted by [`AppId`].
///
/// A missing or unreadable directory returns an empty list rather than failing. Folders with
/// invalid names or broken `app.toml` files are logged to stderr and skipped.
pub fn scan_apps(apps_dir: &Path) -> Vec<AppManifest> {
    let entries = match fs::read_dir(apps_dir) {
        Ok(e) => e,
        Err(err) => {
            nac_app::runtime::log(format_args!(
                "nac-launcher: cannot read apps directory {}: {err}",
                apps_dir.display()
            ));
            return Vec::new();
        }
    };

    let mut apps = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(raw_id) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let id = match AppId::parse(&raw_id) {
            Ok(id) => id,
            Err(reason) => {
                nac_app::runtime::log(format_args!(
                    "nac-launcher: skipping folder {raw_id:?}: {reason}"
                ));
                continue;
            }
        };
        let manifest_path = path.join("app.toml");
        match read_bounded(&manifest_path, MAX_MANIFEST_BYTES) {
            Ok(bytes) => match std::str::from_utf8(&bytes) {
                Ok(text) => match parse_manifest(id, path, text) {
                    Ok(manifest) => apps.push(manifest),
                    Err(err) => {
                        nac_app::runtime::log(format_args!(
                            "nac-launcher: skipping {}: {err}",
                            manifest_path.display()
                        ));
                    }
                },
                Err(err) => {
                    nac_app::runtime::log(format_args!(
                        "nac-launcher: skipping {} (invalid UTF-8): {err}",
                        manifest_path.display()
                    ));
                }
            },
            Err(err) => {
                nac_app::runtime::log(format_args!(
                    "nac-launcher: skipping {}: {err}",
                    manifest_path.display()
                ));
            }
        }
    }

    apps.sort_by(|a, b| a.id.cmp(&b.id));
    apps
}

/// Reads an icon file and validates its byte size and PNG IHDR dimensions before full decoding.
///
/// Checking the 24-byte PNG header before handing bytes to a PNG decoder prevents a small
/// compressed decompression bomb (e.g. 20000×20000) from exhausting RAM on the head unit.
pub fn load_checked_icon_png(path: &Path) -> Result<Vec<u8>, String> {
    let bytes = read_bounded(path, MAX_ICON_BYTES)?;
    validate_png_dimensions(&bytes)?;
    Ok(bytes)
}

/// Checks the PNG signature and IHDR width/height against [`MAX_ICON_DIMENSION`].
pub fn validate_png_dimensions(bytes: &[u8]) -> Result<(u32, u32), String> {
    const PNG_SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if bytes.len() < 24 || bytes[..8] != PNG_SIG || &bytes[12..16] != b"IHDR" {
        return Err("not a valid PNG header".to_owned());
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    if width == 0 || height == 0 {
        return Err("PNG has zero dimension".to_owned());
    }
    if width > MAX_ICON_DIMENSION || height > MAX_ICON_DIMENSION {
        return Err(format!(
            "PNG dimensions {width}x{height} exceed {MAX_ICON_DIMENSION}x{MAX_ICON_DIMENSION}"
        ));
    }
    Ok((width, height))
}

fn read_bounded(path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_id_rejects_invalid_names() {
        assert!(AppId::parse("van-diesel").is_ok());
        assert!(AppId::parse("app01").is_ok());
        assert!(AppId::parse("").is_err());
        assert!(AppId::parse("-leading").is_err());
        assert!(AppId::parse("Upper").is_err());
        assert!(AppId::parse("a/b").is_err());
        assert!(AppId::parse("a_b").is_err());
    }

    #[test]
    fn manifest_ignores_unknown_keys_and_rejects_path_traversal() {
        let id = AppId::parse("start-stop-stopper").unwrap();
        let toml = r#"
name = "Start/Stop Stopper"
icon = "icon.png"
program = "start-stop-stopper"
kind = "task"
on_boot = false
on_ignition = true
future_field = "ignored"
"#;
        let m =
            parse_manifest(id.clone(), PathBuf::from("/apps/start-stop-stopper"), toml).unwrap();
        assert_eq!(m.name, "Start/Stop Stopper");
        assert_eq!(m.kind, AppKind::Task);
        assert!(m.can_autostart());

        let bad_prog = r#"
name = "Bad"
program = "../escape"
kind = "task"
"#;
        assert!(parse_manifest(id, PathBuf::from("/apps/bad"), bad_prog).is_err());
    }

    #[test]
    fn png_dimension_guard_rejects_oversized_icons() {
        let mut hdr = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        hdr.extend_from_slice(&13u32.to_be_bytes());
        hdr.extend_from_slice(b"IHDR");
        hdr.extend_from_slice(&96u32.to_be_bytes());
        hdr.extend_from_slice(&96u32.to_be_bytes());
        assert_eq!(validate_png_dimensions(&hdr), Ok((96, 96)));

        hdr[16..20].copy_from_slice(&4096u32.to_be_bytes());
        assert!(validate_png_dimensions(&hdr).is_err());
    }
}
