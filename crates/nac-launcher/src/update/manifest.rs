//! The update manifest of a release: its packages and their SHA-256 checksums.
//!
//! A release carries it as `update.toml`. The project's site has a copy for each release channel.

use std::fmt::Write as _;

use nac_apps::{AppId, AppVersion};
use serde::{Deserialize, Serialize};

/// Where the manifests of the release channels are (`<base>/<channel>.toml`).
pub const MANIFEST_BASE: &str = "https://nacapps.opensourcery.eu";

/// Base URL of the package files (`<base>/<release>/<file>`).
pub const RELEASE_DOWNLOAD_BASE: &str =
    "https://github.com/lloesche/nac-launcher/releases/download";

/// Hard upper bound on any download, because downloads are kept in RAM (32 MiB).
pub const MAX_DOWNLOAD_BYTES: u64 = 32 * 1024 * 1024;

/// Returns `true` iff the SHA-256 digest of `bytes` is `expected_hex` (64 lowercase hex).
pub fn verify_sha256(bytes: &[u8], expected_hex: &str) -> bool {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let mut hex = String::with_capacity(64);
    for b in digest.as_ref() {
        let _ = write!(hex, "{b:02x}");
    }
    hex == expected_hex
}

/// Update manifest of one release.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateManifest {
    /// Tag of the release that the packages are in (`v0.2.0`, or `latest` for builds from `main`).
    pub release: String,
    pub launcher: LauncherPackage,
    #[serde(default)]
    pub apps: Vec<AppPackage>,
}

/// Launcher package entry in `update.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LauncherPackage {
    pub version: AppVersion,
    pub file: String,
    pub sha256: String,
}

/// Single bundled app entry in `update.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppPackage {
    pub id: AppId,
    pub name: String,
    pub version: AppVersion,
    pub file: String,
    pub sha256: String,
}

impl UpdateManifest {
    /// Parses `update.toml`, returning `None` if `raw` is anything else.
    pub fn parse(raw: &[u8]) -> Option<Self> {
        toml::from_str(std::str::from_utf8(raw).ok()?).ok()
    }

    /// Constructs the download URL for `file` against `base`.
    pub fn package_url_with_base(&self, base: &str, file: &str) -> String {
        let base = base.trim_end_matches('/');
        format!("{base}/{}/{file}", self.release)
    }

    /// Finds an app entry by id.
    pub fn app(&self, id: &AppId) -> Option<&AppPackage> {
        self.apps.iter().find(|a| &a.id == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_manifest_and_refuses_captive_portal_html() {
        let raw = concat!(
            "release = \"v0.2.0\"\n\n",
            "[launcher]\n",
            "version = \"0.2.0\"\n",
            "file = \"nac-launcher-0.2.0.nacb\"\n",
            "sha256 = \"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\"\n\n",
            "[[apps]]\n",
            "id = \"van-diesel\"\n",
            "name = \"Van Diesel\"\n",
            "version = \"0.2.0\"\n",
            "file = \"van-diesel-0.2.0.nacb\"\n",
            "sha256 = \"fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210\"\n",
        );
        let m = UpdateManifest::parse(raw.as_bytes()).unwrap();
        assert_eq!(
            m.package_url_with_base(RELEASE_DOWNLOAD_BASE, &m.launcher.file),
            "https://github.com/lloesche/nac-launcher/releases/download/v0.2.0/nac-launcher-0.2.0.nacb"
        );
        assert_eq!(m.apps[0].id.to_string(), "van-diesel");

        let html = b"<html><body>Please sign in to Wi-Fi</body></html>";
        assert_eq!(UpdateManifest::parse(html), None);
    }

    #[test]
    fn sha256_matches_only_the_same_bytes() {
        let sha_empty = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        assert!(verify_sha256(b"", sha_empty));
        assert!(!verify_sha256(b"x", sha_empty));
    }
}
