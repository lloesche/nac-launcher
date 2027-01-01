//! Isolated RAM-only HTTPS update worker (`nac-launcher --update ...`).
//!
//! Runs inside `nac-update@.service`, acquires `/run/nac-launcher/update.lock` so double-taps are
//! ignored, downloads manifests and `.nacb` packages over HTTPS into RAM with a fixed size cap,
//! compares each package's SHA-256 with the manifest before it is installed, and reports progress
//! atomically to `/run/nac-launcher/update-status.toml`.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nac_apps::nacb::is_bundled_app;
use nac_apps::{AppId, AppVersion};
use nac_http::{Client, Config as HttpConfig, Error as HttpError, RedirectPolicy, Request};

use crate::notice;
use crate::units::RUNTIME_DIR;
use crate::update::channel::Channel;
use crate::update::installer::APPS_DIR;
use crate::update::manifest::{
    AppPackage, LauncherPackage, MANIFEST_BASE, MAX_DOWNLOAD_BYTES, RELEASE_DOWNLOAD_BASE,
    UpdateManifest, verify_sha256,
};
use crate::update::running_launcher_version;
use crate::update::status::{
    UpdateLock, UpdateOp, UpdatePhase, UpdateStatus, read_cached_manifest, write_cached_manifest,
    write_status,
};

/// Overall deadline for downloading a 32 MiB package over a slow mobile connection (15 minutes).
const PACKAGE_TOTAL_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Overall deadline for fetching the manifest (60 seconds).
const MANIFEST_TOTAL_TIMEOUT: Duration = Duration::from_secs(60);

/// Minimum percentage step between `update-status.toml` rewrites during a download.
const PROGRESS_STEP_PCT: u8 = 5;

/// Configuration for [`run_worker`], overridable in tests.
#[derive(Clone, Debug)]
pub struct WorkerConfig {
    pub runtime_dir: PathBuf,
    pub apps_dir: PathBuf,
    /// Where the manifests are (`<base>/<channel>.toml`).
    pub manifest_base: String,
    pub release_download_base: String,
    pub launcher_version: AppVersion,
    pub http: HttpConfig,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            runtime_dir: PathBuf::from(RUNTIME_DIR),
            apps_dir: PathBuf::from(APPS_DIR),
            manifest_base: MANIFEST_BASE.to_owned(),
            release_download_base: RELEASE_DOWNLOAD_BASE.to_owned(),
            launcher_version: running_launcher_version(),
            http: default_http_config(),
        }
    }
}

/// Default `nac-http` configuration for on-car updates: redirects to any HTTPS host (GitHub
/// serves release files from another one), 32 MiB cap, and 15-minute bulk download ceiling.
pub fn default_http_config() -> HttpConfig {
    HttpConfig {
        redirect_policy: RedirectPolicy::AllowAnyHttps,
        max_body_bytes: MAX_DOWNLOAD_BYTES,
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
        UpdateOp::Launcher(channel) => {
            run_launcher_update(cfg, channel, &cancel, &mut reporter, installer)
        }
        UpdateOp::App { ref id, channel } => {
            run_app_update(cfg, id, channel, &cancel, &mut reporter, installer)
        }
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

/// Fetches the manifests of all channels. One that can't be had doesn't hold up the others: its
/// channel is left without a manifest, and the first failure is the result of the check. That
/// nothing has been published in a channel yet is no failure.
fn run_check(
    cfg: &WorkerConfig,
    cancel: &Arc<AtomicBool>,
    reporter: &mut StatusReporter<'_>,
) -> Result<String, String> {
    reporter.report(UpdatePhase::Checking, None, "");
    let client = Client::new(cfg.http.clone()).map_err(describe_http_error)?;
    let mut failure = None;
    for channel in Channel::ALL {
        let manifest = fetch_manifest(cfg, &client, channel, cancel).unwrap_or_else(|err| {
            failure.get_or_insert(err);
            None
        });
        if write_cached_manifest(&cfg.runtime_dir, channel, manifest.as_ref()).is_err() {
            failure.get_or_insert_with(|| notice::UPDATES_NOT_SAVED.to_owned());
        }
    }
    failure.map_or(Ok(String::new()), Err)
}

/// Returns `None` if nothing has been published in `channel` yet.
fn fetch_manifest(
    cfg: &WorkerConfig,
    client: &Client,
    channel: Channel,
    cancel: &Arc<AtomicBool>,
) -> Result<Option<UpdateManifest>, String> {
    let url = format!("{}/{channel}.toml", cfg.manifest_base.trim_end_matches('/'));
    let req = Request::get(&url).total_timeout(MANIFEST_TOTAL_TIMEOUT).cancel(Arc::clone(cancel));
    let resp = client.send(req).map_err(describe_http_error)?;
    match resp.status() {
        200 => {}
        404 => return Ok(None),
        status => return Err(notice::server_error(status)),
    }
    let bytes = resp.into_bytes().map_err(describe_http_error)?;
    UpdateManifest::parse(&bytes).map(Some).ok_or_else(|| notice::INVALID_UPDATE_LIST.to_owned())
}

fn run_launcher_update(
    cfg: &WorkerConfig,
    channel: Channel,
    cancel: &Arc<AtomicBool>,
    reporter: &mut StatusReporter<'_>,
    installer: &mut dyn PackageInstaller,
) -> Result<String, String> {
    let manifest = read_cached_manifest(&cfg.runtime_dir, channel)
        .ok_or_else(|| notice::CHECK_FIRST.to_owned())?;
    let pkg = &manifest.launcher;
    if pkg.version == cfg.launcher_version {
        return Err(notice::UP_TO_DATE.to_owned());
    }

    let url = manifest.package_url_with_base(&cfg.release_download_base, &pkg.file);
    let bytes = download_verified_package(&cfg.http, &url, &pkg.sha256, cancel, reporter)?;
    if cancel.load(Ordering::Relaxed) {
        return Err(notice::UPDATE_CANCELLED.to_owned());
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
            return Err(notice::NOT_MANAGED.to_owned());
        }
        if target == live.version {
            return Err(notice::UP_TO_DATE.to_owned());
        }
    }
    Ok(())
}

fn run_app_update(
    cfg: &WorkerConfig,
    id: &AppId,
    channel: Channel,
    cancel: &Arc<AtomicBool>,
    reporter: &mut StatusReporter<'_>,
    installer: &mut dyn PackageInstaller,
) -> Result<String, String> {
    let manifest = read_cached_manifest(&cfg.runtime_dir, channel)
        .ok_or_else(|| notice::CHECK_FIRST.to_owned())?;
    let pkg = manifest.app(id).ok_or_else(|| notice::NOT_IN_LIST.to_owned())?;

    // Check before spending mobile data, and re-check right before the exchange below.
    verify_live_app_for_update(&cfg.apps_dir, id, pkg.version)?;

    let url = manifest.package_url_with_base(&cfg.release_download_base, &pkg.file);
    let bytes = download_verified_package(&cfg.http, &url, &pkg.sha256, cancel, reporter)?;
    if cancel.load(Ordering::Relaxed) {
        return Err(notice::UPDATE_CANCELLED.to_owned());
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
        .ok_or_else(|| notice::APPS_UNREADABLE.to_owned())?;
    let live = scan
        .apps
        .into_iter()
        .find(|a| &a.id == id)
        .ok_or_else(|| notice::NOT_INSTALLED.to_owned())?;
    if !is_bundled_app(&live.dir, id) {
        return Err(notice::NOT_MANAGED.to_owned());
    }
    reporter.report(UpdatePhase::Reverting, None, "");
    installer.revert_app(id)
}

/// Streams a package into RAM, capped at `http_cfg.max_body_bytes`, and compares its SHA-256.
fn download_verified_package(
    http_cfg: &HttpConfig,
    url: &str,
    expected_sha256: &str,
    cancel: &Arc<AtomicBool>,
    reporter: &mut StatusReporter<'_>,
) -> Result<Vec<u8>, String> {
    reporter.report(UpdatePhase::Downloading, Some(0), "");
    let client = Client::new(http_cfg.clone()).map_err(describe_http_error)?;
    let req = Request::get(url).total_timeout(http_cfg.total_timeout).cancel(Arc::clone(cancel));
    let mut resp = client.send(req).map_err(describe_http_error)?;
    match resp.status() {
        200 => {}
        // The release has been replaced since the check, as `latest` is after every change.
        404 => return Err(notice::CHECK_AGAIN.to_owned()),
        status => return Err(notice::server_error(status)),
    }

    let total = resp.header("content-length").and_then(|v| v.parse::<u64>().ok());
    let mut out = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    let mut last_pct: u8 = 0;

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(notice::UPDATE_CANCELLED.to_owned());
        }
        match resp.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                out.extend_from_slice(&buf[..n]);
                let Some(pct) = total.and_then(|t| (out.len() as u64 * 100).checked_div(t)) else {
                    continue;
                };
                let pct = pct.min(100) as u8;
                if pct >= last_pct.saturating_add(PROGRESS_STEP_PCT) {
                    last_pct = pct;
                    reporter.report(UpdatePhase::Downloading, Some(pct), "");
                }
            }
            Err(err) => return Err(classify_stream_io_error(&err, cancel)),
        }
    }

    reporter.report(UpdatePhase::Verifying, None, "");
    if !verify_sha256(&out, expected_sha256) {
        return Err(notice::WRONG_CHECKSUM.to_owned());
    }

    Ok(out)
}

fn classify_stream_io_error(err: &io::Error, cancel: &AtomicBool) -> String {
    if cancel.load(Ordering::Relaxed) {
        return notice::UPDATE_CANCELLED.to_owned();
    }
    let text = err.to_string();
    if text.contains("exceeds limit") {
        return notice::DOWNLOAD_TOO_LARGE.to_owned();
    }
    if err.kind() == io::ErrorKind::TimedOut {
        return notice::DOWNLOAD_TIMED_OUT.to_owned();
    }
    notice::DOWNLOAD_INTERRUPTED.to_owned()
}

/// Parses the argument following `--update`, an [`UpdateOp::instance`].
pub fn parse_update_args(args: &[String]) -> Result<UpdateOp, String> {
    let op = match args {
        [instance] => UpdateOp::from_instance(instance),
        _ => None,
    };
    op.ok_or_else(|| {
        "usage: nac-launcher --update <check | launcher-<channel> | app-<channel>-<id> | \
         revert-<id>>, with the channels `stable` and `development`"
            .to_owned()
    })
}

/// Maps a [`nac_http::Error`] to a few plain words for the App info footer.
pub fn describe_http_error(err: HttpError) -> String {
    match err {
        HttpError::ClockNotSet { .. } => notice::CLOCK_NOT_SET.to_owned(),
        HttpError::DnsTimeout { .. } => notice::SERVER_NOT_FOUND.to_owned(),
        HttpError::DnsFailed { .. } => notice::NO_INTERNET.to_owned(),
        HttpError::ConnectTimeout { .. } => notice::SERVER_NOT_REACHED.to_owned(),
        HttpError::RedirectBlocked { .. } => notice::WIFI_SIGN_IN.to_owned(),
        HttpError::TooManyRedirects { .. } => notice::UNEXPECTED_REDIRECT.to_owned(),
        HttpError::ResponseTooLarge { .. } => notice::DOWNLOAD_TOO_LARGE.to_owned(),
        HttpError::Tls(_) => notice::NO_SECURE_CONNECTION.to_owned(),
        HttpError::Cancelled => notice::UPDATE_CANCELLED.to_owned(),
        HttpError::Io(ref e) if e.kind() == io::ErrorKind::TimedOut => {
            notice::DOWNLOAD_TIMED_OUT.to_owned()
        }
        HttpError::Io(ref e)
            if matches!(
                e.kind(),
                io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::HostUnreachable
                    | io::ErrorKind::NetworkUnreachable
            ) =>
        {
            notice::NO_INTERNET.to_owned()
        }
        HttpError::Io(_) => notice::DOWNLOAD_INTERRUPTED.to_owned(),
        HttpError::Protocol(_) | HttpError::InvalidUrl(_) => notice::UNEXPECTED_REPLY.to_owned(),
    }
}
