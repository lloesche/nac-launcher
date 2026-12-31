//! Isolated RAM-only HTTPS update worker (`nac-launcher --update ...`).
//!
//! Runs inside `nac-update@.service`, acquires `/run/nac-launcher/update.lock` so double-taps are
//! ignored, downloads manifests and `.nacb` packages strictly into RAM with fixed size caps,
//! enforces TLS → Ed25519 signature → schema/filename/release-floor → live-app ownership/version
//! → size & SHA-256 verification order, and reports progress atomically to
//! `/run/nac-launcher/update-status.toml`.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nac_apps::nacb::is_bundled_app;
use nac_apps::{AppId, AppVersion};
use nac_http::{Client, Config as HttpConfig, Error as HttpError, RedirectPolicy, Request};

use crate::units::RUNTIME_DIR;
use crate::update::RELEASE_PUBLIC_KEY;
use crate::update::installer::APPS_DIR;
use crate::update::manifest::{
    ALLOWED_REDIRECT_HOSTS, AppPackage, LauncherPackage, MANIFEST_URL, MAX_MANIFEST_BYTES,
    MAX_PACKAGE_BYTES, RELEASE_DOWNLOAD_BASE, verify_and_parse, verify_sha256,
};
use crate::update::status::{
    UpdateLock, UpdateOp, UpdatePhase, UpdateStatus, read_cached_manifest, write_cached_manifest,
    write_status,
};

/// Overall deadline for downloading a 32 MiB package over a slow mobile connection (15 minutes).
const PACKAGE_TOTAL_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Overall deadline for fetching the 64 KiB signed manifest (60 seconds).
const MANIFEST_TOTAL_TIMEOUT: Duration = Duration::from_secs(60);

/// Minimum percentage step between `update-status.toml` rewrites during a download.
const PROGRESS_STEP_PCT: u8 = 5;

/// Configuration for [`run_worker`], overridable in tests.
#[derive(Clone, Debug)]
pub struct WorkerConfig {
    pub runtime_dir: PathBuf,
    pub apps_dir: PathBuf,
    pub manifest_url: String,
    pub release_download_base: String,
    pub public_key: [u8; 32],
    pub launcher_version: AppVersion,
    pub http: HttpConfig,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        let launcher_version =
            AppVersion::parse(env!("CARGO_PKG_VERSION").split('+').next().unwrap_or("0.1.0"))
                .unwrap_or(AppVersion { major: 0, minor: 1, patch: 0, dev: None });
        Self {
            runtime_dir: PathBuf::from(RUNTIME_DIR),
            apps_dir: PathBuf::from(APPS_DIR),
            manifest_url: MANIFEST_URL.to_owned(),
            release_download_base: RELEASE_DOWNLOAD_BASE.to_owned(),
            public_key: RELEASE_PUBLIC_KEY,
            launcher_version,
            http: default_http_config(),
        }
    }
}

/// Default `nac-http` configuration for on-car updates: HTTPS-only GitHub Releases redirect
/// allowlist, 32 MiB cap, and 15-minute bulk download ceiling.
pub fn default_http_config() -> HttpConfig {
    HttpConfig {
        redirect_policy: RedirectPolicy::AllowHosts(
            ALLOWED_REDIRECT_HOSTS.iter().map(|&h| h.to_owned()).collect(),
        ),
        max_body_bytes: MAX_PACKAGE_BYTES,
        total_timeout: PACKAGE_TOTAL_TIMEOUT,
        ..HttpConfig::default()
    }
}

/// Boundary for applying a verified package or offline revert once checks have succeeded.
pub trait PackageInstaller {
    /// Installs or updates the launcher itself from verified `nac-launcher-<ver>.nacb` bytes.
    fn install_launcher(
        &mut self,
        pkg: &LauncherPackage,
        nacb_bytes: Vec<u8>,
    ) -> Result<String, String>;

    /// Installs or updates a single bundled app from verified `.nacb` bytes in RAM.
    fn install_app(&mut self, pkg: &AppPackage, nacb_bytes: &[u8]) -> Result<String, String>;

    /// Performs an offline `.bak` ↔ `.app` revert for `id`.
    fn revert_app(&mut self, id: &AppId) -> Result<String, String>;
}

/// Result of one [`run_worker`] invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkerOutcome {
    /// Another worker already holds `update.lock`; nothing was touched.
    AlreadyRunning,
    /// Operation completed and `update-status.toml` was updated with `Done`.
    Done(String),
    /// Operation failed and `update-status.toml` was updated with `Error`.
    Failed(String),
}

/// Runs one update operation end to end, holding `update.lock` for its entire lifetime.
pub fn run_worker(
    cfg: &WorkerConfig,
    op: UpdateOp,
    cancel: Arc<AtomicBool>,
    installer: &mut dyn PackageInstaller,
) -> WorkerOutcome {
    let _lock = match UpdateLock::try_acquire_worker(&cfg.runtime_dir) {
        Ok(Some(lock)) => lock,
        Ok(None) => return WorkerOutcome::AlreadyRunning,
        Err(err) => {
            return WorkerOutcome::Failed(format!("Could not lock update state [{err}]."));
        }
    };

    let mut reporter = StatusReporter { runtime_dir: &cfg.runtime_dir, op: op.clone() };

    let res = match op {
        UpdateOp::Check => run_check(cfg, &cancel, &mut reporter),
        UpdateOp::Launcher => run_launcher_update(cfg, &cancel, &mut reporter, installer),
        UpdateOp::App(ref id) => run_app_update(cfg, id, &cancel, &mut reporter, installer),
        UpdateOp::Revert(ref id) => run_revert(cfg, id, &mut reporter, installer),
    };

    match res {
        Ok(msg) => {
            reporter.report(UpdatePhase::Done, None, &msg);
            WorkerOutcome::Done(msg)
        }
        Err(msg) => {
            reporter.report(UpdatePhase::Error, None, &msg);
            WorkerOutcome::Failed(msg)
        }
    }
}

struct StatusReporter<'a> {
    runtime_dir: &'a Path,
    op: UpdateOp,
}

impl StatusReporter<'_> {
    fn report(&mut self, phase: UpdatePhase, percent: Option<u8>, message: &str) {
        let status =
            UpdateStatus { op: self.op.clone(), phase, percent, message: message.to_owned() };
        let _ = write_status(self.runtime_dir, &status);
    }
}

fn run_check(
    cfg: &WorkerConfig,
    cancel: &Arc<AtomicBool>,
    reporter: &mut StatusReporter<'_>,
) -> Result<String, String> {
    reporter.report(UpdatePhase::Checking, None, "");
    // Manifest lives at a single fixed address: zero redirects allowed.
    let manifest_http = HttpConfig { redirect_policy: RedirectPolicy::Deny, ..cfg.http.clone() };
    let client = Client::new(manifest_http).map_err(describe_http_error)?;
    let req = Request::get(&cfg.manifest_url)
        .max_body_bytes(MAX_MANIFEST_BYTES as u64)
        .total_timeout(MANIFEST_TOTAL_TIMEOUT)
        .cancel(Arc::clone(cancel));
    let resp = client.send(req).map_err(describe_http_error)?;
    if resp.status() == 404 {
        return Ok("No updates published yet.".to_owned());
    }
    if resp.status() != 200 {
        return Err(format!("Update server returned status {}.", resp.status()));
    }
    let bytes = resp.into_bytes().map_err(describe_http_error)?;

    reporter.report(UpdatePhase::Verifying, None, "");
    let manifest = verify_and_parse(&bytes, &cfg.public_key, cfg.launcher_version)
        .map_err(|e| e.user_message().to_owned())?;
    write_cached_manifest(&cfg.runtime_dir, &manifest)
        .map_err(|_| "Could not store update information in RAM.".to_owned())?;
    Ok(String::new())
}

fn run_launcher_update(
    cfg: &WorkerConfig,
    cancel: &Arc<AtomicBool>,
    reporter: &mut StatusReporter<'_>,
    installer: &mut dyn PackageInstaller,
) -> Result<String, String> {
    let manifest = read_cached_manifest(&cfg.runtime_dir)
        .ok_or_else(|| "Check for updates first.".to_owned())?;
    let pkg = &manifest.launcher;
    if pkg.version <= cfg.launcher_version {
        return Err("Launcher is already up to date.".to_owned());
    }

    let url = manifest.package_url_with_base(&cfg.release_download_base, &pkg.file);
    let bytes =
        download_verified_package(&cfg.http, &url, pkg.size, &pkg.sha256, cancel, reporter)?;
    if cancel.load(Ordering::Relaxed) {
        return Err("Update cancelled.".to_owned());
    }

    reporter.report(UpdatePhase::Installing, None, "");
    installer.install_launcher(pkg, bytes)
}

fn verify_live_app_for_update(
    apps_dir: &Path,
    id: &AppId,
    target: AppVersion,
) -> Result<(), String> {
    if let Some(scan) = nac_apps::scan_apps_readonly(apps_dir, &mut |_| {})
        && let Some(live) = scan.apps.into_iter().find(|a| &a.id == id)
    {
        if !is_bundled_app(&live.dir, id) {
            return Err("App is not managed by this launcher.".to_owned());
        }
        if target <= live.version {
            return Err("App is already up to date.".to_owned());
        }
    }
    Ok(())
}

fn run_app_update(
    cfg: &WorkerConfig,
    id: &AppId,
    cancel: &Arc<AtomicBool>,
    reporter: &mut StatusReporter<'_>,
    installer: &mut dyn PackageInstaller,
) -> Result<String, String> {
    let manifest = read_cached_manifest(&cfg.runtime_dir)
        .ok_or_else(|| "Check for updates first.".to_owned())?;
    let pkg = manifest.app(id).ok_or_else(|| format!("App '{id}' is not in the update list."))?;
    if cfg.launcher_version < pkg.min_launcher_version {
        return Err(format!("Update the launcher to {} first.", pkg.min_launcher_version));
    }

    // Check before spending mobile data, and re-check right before the exchange below.
    verify_live_app_for_update(&cfg.apps_dir, id, pkg.version)?;

    let url = manifest.package_url_with_base(&cfg.release_download_base, &pkg.file);
    let bytes =
        download_verified_package(&cfg.http, &url, pkg.size, &pkg.sha256, cancel, reporter)?;
    if cancel.load(Ordering::Relaxed) {
        return Err("Update cancelled.".to_owned());
    }

    // Re-check live app ownership and version right before touching eMMC.
    verify_live_app_for_update(&cfg.apps_dir, id, pkg.version)?;

    reporter.report(UpdatePhase::Installing, None, "");
    installer.install_app(pkg, &bytes)
}

fn run_revert(
    cfg: &WorkerConfig,
    id: &AppId,
    reporter: &mut StatusReporter<'_>,
    installer: &mut dyn PackageInstaller,
) -> Result<String, String> {
    let scan = nac_apps::scan_apps_readonly(&cfg.apps_dir, &mut |_| {})
        .ok_or_else(|| "Could not read installed apps.".to_owned())?;
    let live = scan
        .apps
        .into_iter()
        .find(|a| &a.id == id)
        .ok_or_else(|| format!("App '{id}' is not installed."))?;
    if !is_bundled_app(&live.dir, id) {
        return Err("App is not managed by this launcher.".to_owned());
    }
    reporter.report(UpdatePhase::Reverting, None, "");
    installer.revert_app(id)
}

/// Streams a package into RAM with a hard byte cap of `expected_size.min(MAX_PACKAGE_BYTES)`,
/// rejecting truncated, oversized, or checksum-mismatched payloads.
fn download_verified_package(
    http_cfg: &HttpConfig,
    url: &str,
    expected_size: u64,
    expected_sha256: &str,
    cancel: &Arc<AtomicBool>,
    reporter: &mut StatusReporter<'_>,
) -> Result<Vec<u8>, String> {
    if expected_size == 0 || expected_size > MAX_PACKAGE_BYTES {
        return Err("Download larger than expected.".to_owned());
    }
    let expected_usize =
        usize::try_from(expected_size).map_err(|_| "Download larger than expected.".to_owned())?;

    reporter.report(UpdatePhase::Downloading, Some(0), "");
    let client = Client::new(http_cfg.clone()).map_err(describe_http_error)?;
    let req = Request::get(url)
        .max_body_bytes(expected_size)
        .total_timeout(http_cfg.total_timeout)
        .cancel(Arc::clone(cancel));
    let mut resp = client.send(req).map_err(describe_http_error)?;
    if resp.status() != 200 {
        return Err(format!("Update server returned status {}.", resp.status()));
    }

    let mut out = Vec::with_capacity(expected_usize.min(256 * 1024));
    let mut buf = [0u8; 16 * 1024];
    let mut last_pct: u8 = 0;

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("Update cancelled.".to_owned());
        }
        match resp.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if out.len().saturating_add(n) > expected_usize {
                    return Err("Download larger than expected.".to_owned());
                }
                out.extend_from_slice(&buf[..n]);
                let pct = ((out.len() as u64 * 100) / expected_size).min(100) as u8;
                if pct >= last_pct.saturating_add(PROGRESS_STEP_PCT) {
                    last_pct = pct;
                    reporter.report(UpdatePhase::Downloading, Some(pct), "");
                }
            }
            Err(err) => return Err(classify_stream_io_error(&err, cancel)),
        }
    }

    if out.len() != expected_usize {
        return Err("Download interrupted.".to_owned());
    }

    reporter.report(UpdatePhase::Verifying, None, "");
    if !verify_sha256(&out, expected_sha256) {
        return Err("Download checksum mismatch; nothing was changed.".to_owned());
    }

    Ok(out)
}

fn classify_stream_io_error(err: &io::Error, cancel: &AtomicBool) -> String {
    if cancel.load(Ordering::Relaxed) {
        return "Update cancelled.".to_owned();
    }
    let text = err.to_string();
    if text.contains("exceeds limit") {
        return "Download larger than expected.".to_owned();
    }
    if err.kind() == io::ErrorKind::TimedOut {
        return "Download timed out.".to_owned();
    }
    "Download interrupted.".to_owned()
}

/// Parses arguments following `--update` (`check`, `launcher`, `app <id>`, `revert <id>`, or the
/// systemd template-instance forms `app-<id>` and `revert-<id>`).
pub fn parse_update_args(args: &[String]) -> Result<UpdateOp, String> {
    match args {
        [cmd] if cmd == "check" => Ok(UpdateOp::Check),
        [cmd] if cmd == "launcher" => Ok(UpdateOp::Launcher),
        [cmd] if cmd.starts_with("app-") => {
            AppId::parse(&cmd[4..]).map(UpdateOp::App).map_err(|e| format!("invalid app id: {e}"))
        }
        [cmd] if cmd.starts_with("revert-") => AppId::parse(&cmd[7..])
            .map(UpdateOp::Revert)
            .map_err(|e| format!("invalid app id: {e}")),
        [cmd, raw_id] if cmd == "app" => {
            AppId::parse(raw_id).map(UpdateOp::App).map_err(|e| format!("invalid app id: {e}"))
        }
        [cmd, raw_id] if cmd == "revert" => {
            AppId::parse(raw_id).map(UpdateOp::Revert).map_err(|e| format!("invalid app id: {e}"))
        }
        _ => {
            Err("usage: nac-launcher --update <check | launcher | app <id> | revert <id>>"
                .to_owned())
        }
    }
}

/// Maps a [`nac_http::Error`] to a single plain sentence for the App info footer.
pub fn describe_http_error(err: HttpError) -> String {
    match err {
        HttpError::ClockNotSet { .. } => {
            "Car clock is not set yet; try again in a moment.".to_owned()
        }
        HttpError::DnsTimeout { .. } => "Could not look up update server.".to_owned(),
        HttpError::DnsFailed { .. } => "No internet connection.".to_owned(),
        HttpError::ConnectTimeout { .. } => "Could not reach update server.".to_owned(),
        HttpError::RedirectBlocked { .. } => {
            "Wi-Fi network requires sign-in or redirected unexpectedly.".to_owned()
        }
        HttpError::TooManyRedirects { .. } => "Unexpected redirect from update server.".to_owned(),
        HttpError::ResponseTooLarge { .. } => "Download larger than expected.".to_owned(),
        HttpError::Tls(_) => "Secure connection to update server failed.".to_owned(),
        HttpError::Cancelled => "Update cancelled.".to_owned(),
        HttpError::Io(ref e) if e.kind() == io::ErrorKind::TimedOut => {
            "Download timed out.".to_owned()
        }
        HttpError::Io(ref e)
            if matches!(
                e.kind(),
                io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::HostUnreachable
                    | io::ErrorKind::NetworkUnreachable
            ) =>
        {
            "No internet connection.".to_owned()
        }
        HttpError::Io(_) => "Download interrupted.".to_owned(),
        HttpError::Protocol(_) | HttpError::InvalidUrl(_) => {
            "Unexpected reply from update server.".to_owned()
        }
    }
}
