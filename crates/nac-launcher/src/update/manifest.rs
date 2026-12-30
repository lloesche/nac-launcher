//! Signed update manifest (`update.toml`) parsing and validation.
//!
//! A release manifest is a single UTF-8 file whose first line carries the detached Ed25519
//! signature over the exact bytes that follow the first `\n`:
//!
//! ```text
//! # ed25519: <128 lowercase hex chars>
//! schema = 1
//! release = "0.2.0"
//! ...
//! ```
//!
//! Verification strictly precedes TOML parsing: an untrusted or corrupted file is rejected before
//! the parser touches a single byte.

use std::collections::BTreeSet;

use nac_apps::{AppId, AppVersion};
use serde::{Deserialize, Serialize};

use crate::update::is_release_key_configured;

/// Fixed HTTPS endpoint for the newest tagged release's signed manifest (no redirects allowed).
pub const MANIFEST_URL: &str = "https://nacapps.opensourcery.eu/update.toml";

/// Fixed HTTPS base URL from which package files are fetched (`<base>/v<release>/<file>`).
pub const RELEASE_DOWNLOAD_BASE: &str =
    "https://github.com/lloesche/nac-launcher/releases/download";

/// Hosts permitted during HTTPS redirects from GitHub Releases.
pub const ALLOWED_REDIRECT_HOSTS: &[&str] =
    &["github.com", "objects.githubusercontent.com", "release-assets.githubusercontent.com"];

/// Hard upper bound on a downloaded `update.toml` file (64 KiB).
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024;

/// Hard upper bound on any single `.nacb` package downloaded into RAM (32 MiB).
pub const MAX_PACKAGE_BYTES: u64 = 32 * 1024 * 1024;

/// Current manifest schema version.
pub const MANIFEST_SCHEMA: u32 = 1;

/// Header prefix for line 1 of a signed `update.toml`.
pub const SIG_HEADER_PREFIX: &str = "# ed25519: ";

/// Returns `true` iff the SHA-256 digest of `bytes` matches `expected_hex` (64 lowercase hex).
pub fn verify_sha256(bytes: &[u8], expected_hex: &str) -> bool {
    let Some(expected) = decode_hex_fixed::<32>(expected_hex) else {
        return false;
    };
    let actual = ring::digest::digest(&ring::digest::SHA256, bytes);
    actual.as_ref() == expected.as_slice()
}

/// Errors returned while verifying or validating `update.toml`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManifestError {
    /// Compiled-in public key is all zeroes (unconfigured build).
    UnconfiguredKey,
    /// Downloaded manifest exceeds [`MAX_MANIFEST_BYTES`].
    TooLarge,
    /// First line is missing or does not match `# ed25519: <128 hex>\n`.
    MissingSignature,
    /// Ed25519 verification failed against the compiled-in public key.
    BadSignature,
    /// Signed payload is not valid UTF-8 or TOML.
    InvalidToml(String),
    /// Manifest schema version is unsupported.
    UnsupportedSchema(u32),
    /// Manifest `release` is older than the running launcher (freeze/replay protection).
    OlderRelease,
    /// A manifest field failed validation (non-release version, bad filename, size, hash, dup id).
    InvalidField(String),
}

impl ManifestError {
    /// Short, single-sentence message suitable for the App info footer.
    pub fn user_message(&self) -> &'static str {
        match self {
            Self::UnconfiguredKey => "Updates are not configured in this build.",
            Self::TooLarge => "Update file is larger than allowed.",
            Self::MissingSignature | Self::BadSignature => {
                "Update signature check failed; nothing was changed."
            }
            Self::UnsupportedSchema(_) => {
                "Update format is newer than this launcher; update from a PC."
            }
            Self::OlderRelease => "Update file is older than this launcher.",
            Self::InvalidToml(_) | Self::InvalidField(_) => {
                "Update file is invalid; nothing was changed."
            }
        }
    }
}

/// Verified, validated update manifest for one tagged release.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateManifest {
    pub schema: u32,
    pub release: AppVersion,
    pub launcher: LauncherPackage,
    #[serde(default)]
    pub apps: Vec<AppPackage>,
}

/// Launcher package entry in `update.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LauncherPackage {
    pub version: AppVersion,
    pub file: String,
    pub size: u64,
    pub sha256: String,
}

/// Single bundled app entry in `update.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppPackage {
    pub id: AppId,
    pub name: String,
    pub version: AppVersion,
    pub file: String,
    pub size: u64,
    pub sha256: String,
    pub min_launcher_version: AppVersion,
}

impl UpdateManifest {
    /// Constructs the download URL for `file` against `base`.
    pub fn package_url_with_base(&self, base: &str, file: &str) -> String {
        let base = base.trim_end_matches('/');
        format!("{base}/v{}/{file}", self.release)
    }

    /// Finds an app entry by id.
    pub fn app(&self, id: &AppId) -> Option<&AppPackage> {
        self.apps.iter().find(|a| &a.id == id)
    }
}

/// Verifies the Ed25519 signature over `raw` BEFORE parsing TOML, then validates all fields and
/// rejects any manifest whose `release` is older than `min_release`.
pub fn verify_and_parse(
    raw: &[u8],
    public_key: &[u8; 32],
    min_release: AppVersion,
) -> Result<UpdateManifest, ManifestError> {
    if !is_release_key_configured(public_key) {
        return Err(ManifestError::UnconfiguredKey);
    }
    if raw.len() > MAX_MANIFEST_BYTES {
        return Err(ManifestError::TooLarge);
    }

    let Some(nl) = raw.iter().position(|&b| b == b'\n') else {
        return Err(ManifestError::MissingSignature);
    };
    let header = std::str::from_utf8(&raw[..nl]).map_err(|_| ManifestError::MissingSignature)?;
    let sig_hex = header.strip_prefix(SIG_HEADER_PREFIX).ok_or(ManifestError::MissingSignature)?;
    let sig = decode_hex_fixed::<64>(sig_hex).ok_or(ManifestError::MissingSignature)?;
    let payload = &raw[nl + 1..];

    // Security invariant: Ed25519 signature check runs before UTF-8/TOML parsing.
    let key = ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, public_key);
    if key.verify(payload, &sig).is_err() {
        return Err(ManifestError::BadSignature);
    }

    let payload_str = std::str::from_utf8(payload)
        .map_err(|e| ManifestError::InvalidToml(format!("non-UTF-8 payload: {e}")))?;
    let manifest: UpdateManifest =
        toml::from_str(payload_str).map_err(|e| ManifestError::InvalidToml(e.to_string()))?;

    validate_manifest(&manifest)?;
    if manifest.release < min_release {
        return Err(ManifestError::OlderRelease);
    }
    Ok(manifest)
}

/// Validates an already-parsed manifest (also used when reloading the cached manifest from `/run`).
pub fn validate_manifest(m: &UpdateManifest) -> Result<(), ManifestError> {
    if m.schema != MANIFEST_SCHEMA {
        return Err(ManifestError::UnsupportedSchema(m.schema));
    }
    if m.release.dev.is_some() {
        return Err(ManifestError::InvalidField(format!(
            "release version {} must be a tagged release",
            m.release
        )));
    }
    validate_package(
        "launcher",
        m.launcher.version,
        &m.launcher.file,
        m.launcher.size,
        &m.launcher.sha256,
    )?;

    let mut seen_ids = BTreeSet::new();
    let mut seen_files = BTreeSet::new();
    seen_files.insert(m.launcher.file.as_str());

    for app in &m.apps {
        if !seen_ids.insert(&app.id) {
            return Err(ManifestError::InvalidField(format!("duplicate app id '{}'", app.id)));
        }
        let name = app.name.trim();
        if name.is_empty() || name.len() > 64 || name.chars().any(char::is_control) {
            return Err(ManifestError::InvalidField(format!(
                "invalid display name for app '{}'",
                app.id
            )));
        }
        if app.min_launcher_version.dev.is_some() {
            return Err(ManifestError::InvalidField(format!(
                "min_launcher_version for '{}' must be a release version",
                app.id
            )));
        }
        validate_package(&app.id, app.version, &app.file, app.size, &app.sha256)?;
        if !seen_files.insert(app.file.as_str()) {
            return Err(ManifestError::InvalidField(format!(
                "duplicate package filename '{}'",
                app.file
            )));
        }
    }

    Ok(())
}

fn validate_package(
    label: impl std::fmt::Display,
    version: AppVersion,
    file: &str,
    size: u64,
    sha256: &str,
) -> Result<(), ManifestError> {
    if version.dev.is_some() {
        return Err(ManifestError::InvalidField(format!(
            "{label}: version {version} must be a tagged release"
        )));
    }
    if !is_safe_package_filename(file) {
        return Err(ManifestError::InvalidField(format!(
            "{label}: unsafe package filename {file:?}"
        )));
    }
    if size == 0 || size > MAX_PACKAGE_BYTES {
        return Err(ManifestError::InvalidField(format!(
            "{label}: size {size} out of bounds (1..={MAX_PACKAGE_BYTES})"
        )));
    }
    if decode_hex_fixed::<32>(sha256).is_none() {
        return Err(ManifestError::InvalidField(format!(
            "{label}: sha256 must be 64 lowercase hex characters"
        )));
    }
    Ok(())
}

/// Validates a package filename so it can safely be appended to [`RELEASE_DOWNLOAD_BASE`].
pub fn is_safe_package_filename(file: &str) -> bool {
    !file.is_empty()
        && file.len() <= 128
        && !file.starts_with('.')
        && !file.contains("..")
        && file.ends_with(".nacb")
        && file
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
}

/// Decodes an exact-length lowercase hex string into `[u8; N]`.
pub fn decode_hex_fixed<const N: usize>(hex: &str) -> Option<[u8; N]> {
    if hex.len() != N * 2 {
        return None;
    }
    let bytes = hex.as_bytes();
    let mut out = [0u8; N];
    for i in 0..N {
        let hi = hex_nibble(bytes[i * 2])?;
        let lo = hex_nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{Ed25519KeyPair, KeyPair};

    fn sign_doc(seed: &[u8; 32], payload: &str) -> ([u8; 32], String) {
        let kp = Ed25519KeyPair::from_seed_unchecked(seed).unwrap();
        let pub_key: [u8; 32] = kp.public_key().as_ref().try_into().unwrap();
        let sig = kp.sign(payload.as_bytes());
        let mut out = String::from(SIG_HEADER_PREFIX);
        for b in sig.as_ref() {
            use std::fmt::Write as _;
            let _ = write!(out, "{b:02x}");
        }
        out.push('\n');
        out.push_str(payload);
        (pub_key, out)
    }

    fn ver(s: &str) -> AppVersion {
        AppVersion::parse(s).unwrap()
    }

    fn sample_payload() -> &'static str {
        concat!(
            "schema = 1\n",
            "release = \"0.2.0\"\n\n",
            "[launcher]\n",
            "version = \"0.2.0\"\n",
            "file = \"nac-launcher-0.2.0.nacb\"\n",
            "size = 1048576\n",
            "sha256 = \"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\"\n\n",
            "[[apps]]\n",
            "id = \"van-diesel\"\n",
            "name = \"Van Diesel\"\n",
            "version = \"0.2.0\"\n",
            "file = \"van-diesel-0.2.0.nacb\"\n",
            "size = 524288\n",
            "sha256 = \"fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210\"\n",
            "min_launcher_version = \"0.1.0\"\n",
        )
    }

    #[test]
    fn verifies_signed_manifest_and_rejects_older_release_and_tampering() {
        let (pub_key, doc) = sign_doc(&[0x5Au8; 32], sample_payload());
        let m = verify_and_parse(doc.as_bytes(), &pub_key, ver("0.1.0")).unwrap();
        assert_eq!(m.release, ver("0.2.0"));
        assert_eq!(
            m.package_url_with_base(RELEASE_DOWNLOAD_BASE, &m.launcher.file),
            "https://github.com/lloesche/nac-launcher/releases/download/v0.2.0/nac-launcher-0.2.0.nacb"
        );
        assert_eq!(m.apps[0].id.to_string(), "van-diesel");

        // Replay of an older release than the running launcher is rejected.
        assert_eq!(
            verify_and_parse(doc.as_bytes(), &pub_key, ver("0.3.0")),
            Err(ManifestError::OlderRelease)
        );

        // 1-bit flip in payload is rejected before TOML parsing.
        let mut tampered = doc.into_bytes();
        let last = tampered.len() - 2;
        tampered[last] ^= 0x01;
        assert_eq!(
            verify_and_parse(&tampered, &pub_key, ver("0.1.0")),
            Err(ManifestError::BadSignature)
        );

        // Unconfigured key fails closed.
        assert_eq!(
            verify_and_parse(&tampered, &[0u8; 32], ver("0.1.0")),
            Err(ManifestError::UnconfiguredKey)
        );

        let sha_empty = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        assert!(verify_sha256(b"", sha_empty));
        assert!(!verify_sha256(b"x", sha_empty));
    }

    #[test]
    fn rejects_captive_portal_html_oversized_prerelease_and_duplicates() {
        let (pub_key, _) = sign_doc(&[0x33; 32], "schema = 1\n");
        let html = b"<html><body>Please sign in to Wi-Fi</body></html>";
        assert_eq!(
            verify_and_parse(html, &pub_key, ver("0.1.0")),
            Err(ManifestError::MissingSignature)
        );
        let huge = vec![b'a'; MAX_MANIFEST_BYTES + 1];
        assert_eq!(verify_and_parse(&huge, &pub_key, ver("0.1.0")), Err(ManifestError::TooLarge));

        for bad_file in [
            "../evil.nacb",
            "dir/app.nacb",
            "app.tar.gz",
            ".hidden.nacb",
            "UPPER.nacb",
            "https://evil.example/a.nacb",
        ] {
            assert!(!is_safe_package_filename(bad_file), "expected unsafe: {bad_file}");
        }

        let pre = sample_payload().replace("release = \"0.2.0\"", "release = \"0.2.0-dev.5\"");
        let (k1, doc1) = sign_doc(&[0x34; 32], &pre);
        assert!(matches!(
            verify_and_parse(doc1.as_bytes(), &k1, ver("0.1.0")),
            Err(ManifestError::InvalidField(_))
        ));

        let big = sample_payload().replace("size = 524288", "size = 67108864");
        let (k2, doc2) = sign_doc(&[0x35; 32], &big);
        assert!(matches!(
            verify_and_parse(doc2.as_bytes(), &k2, ver("0.1.0")),
            Err(ManifestError::InvalidField(_))
        ));

        let dup = format!(
            "{}\n[[apps]]\nid = \"van-diesel\"\nname = \"Dup\"\nversion = \"0.2.0\"\n\
             file = \"dup-0.2.0.nacb\"\nsize = 100\n\
             sha256 = \"fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210\"\n\
             min_launcher_version = \"0.1.0\"\n",
            sample_payload()
        );
        let (k3, doc3) = sign_doc(&[0x36; 32], &dup);
        assert!(matches!(
            verify_and_parse(doc3.as_bytes(), &k3, ver("0.1.0")),
            Err(ManifestError::InvalidField(_))
        ));
    }
}
