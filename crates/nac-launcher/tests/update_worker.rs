//! End-to-end tests for the RAM-only HTTPS update worker against an in-process TLS 1.3 server.
//!
//! Covers every `#4694` failure mode: happy path, wrong unit clock,
//! hanging DNS, no network, slow network, mid-byte disconnect, captive portal (302 & 200 HTML),
//! redirect to a host without a valid certificate, oversized package, SHA-256 mismatch, cancellation mid-download, and
//! double-tap locking.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nac_apps::AppId;
use nac_apps::nacb::encode_map;
use nac_http::{Clock, Config as HttpConfig, RedirectPolicy, Resolver};
use nac_launcher::update::channel::Channel;
use nac_launcher::update::installer::{ServiceControl, SetupResult, UnitInstaller};
use nac_launcher::update::manifest::{
    AppPackage, LauncherPackage, RELEASE_DOWNLOAD_BASE, UpdateManifest, verify_sha256,
};
use nac_launcher::update::status::{
    UpdateLock, UpdateOp, UpdatePhase, read_cached_manifest, read_cached_manifests, read_status,
};
use nac_launcher::update::worker::{PackageInstaller, WorkerConfig, WorkerOutcome, run_worker};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, KeyPair, SanType,
};
use ring::digest::{SHA256, digest};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{RootCertStore, ServerConfig, ServerConnection, StreamOwned};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_runtime(label: &str) -> PathBuf {
    let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("nac-upd-worker-{label}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[derive(Debug)]
struct FixedClock(u64);

impl Clock for FixedClock {
    fn now(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(self.0)
    }
}

#[derive(Debug)]
struct StaticResolver(SocketAddr);

impl Resolver for StaticResolver {
    fn resolve(&self, _host: &str, _port: u16) -> io::Result<Vec<SocketAddr>> {
        Ok(vec![self.0])
    }
}

#[derive(Debug)]
struct HangingResolver(Arc<AtomicBool>);

impl Resolver for HangingResolver {
    fn resolve(&self, _host: &str, _port: u16) -> io::Result<Vec<SocketAddr>> {
        while !self.0.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(20));
        }
        Err(io::Error::new(io::ErrorKind::TimedOut, "released"))
    }
}

#[derive(Debug)]
struct FailingResolver;

impl Resolver for FailingResolver {
    fn resolve(&self, _host: &str, _port: u16) -> io::Result<Vec<SocketAddr>> {
        Err(io::Error::new(io::ErrorKind::NotFound, "offline"))
    }
}

struct TestPki {
    roots: RootCertStore,
    server_cfg: Arc<ServerConfig>,
}

fn make_pki(hosts: &[&str]) -> TestPki {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::default();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "nac-update-test-ca");
    ca_params.distinguished_name = dn;
    ca_params.not_before = rcgen::date_time_ymd(2020, 1, 1);
    ca_params.not_after = rcgen::date_time_ymd(2040, 1, 1);
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();

    let srv_key = KeyPair::generate().unwrap();
    let mut srv_params = CertificateParams::default();
    for &h in hosts {
        srv_params.subject_alt_names.push(SanType::DnsName(h.to_owned().try_into().unwrap()));
    }
    srv_params.not_before = rcgen::date_time_ymd(2024, 1, 1);
    srv_params.not_after = rcgen::date_time_ymd(2035, 1, 1);
    let srv_cert = srv_params.signed_by(&srv_key, &ca_cert, &ca_key).unwrap();

    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(ca_cert.der().to_vec())).unwrap();

    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let server_cfg = Arc::new(
        ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(srv_cert.der().to_vec())],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(srv_key.serialize_der())),
            )
            .unwrap(),
    );

    TestPki { roots, server_cfg }
}

enum Reply {
    Ok(Vec<u8>),
    NotFound,
    Html(Vec<u8>),
    Redirect(String),
    TruncateAfter { announced: usize, send: Vec<u8> },
    Oversize { send: Vec<u8> },
    StallAfter { announced: usize, prefix: Vec<u8>, release: Arc<AtomicBool> },
    CancelMidStream { announced: usize, prefix: Vec<u8>, cancel: Arc<AtomicBool> },
}

struct MockServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn start(
        server_cfg: Arc<ServerConfig>,
        routes: Arc<dyn Fn(&str) -> Reply + Send + Sync>,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            let mut workers = Vec::new();
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((tcp, _)) => {
                        let _ = tcp.set_nonblocking(false);
                        let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = tcp.set_write_timeout(Some(Duration::from_secs(5)));
                        let cfg = Arc::clone(&server_cfg);
                        let routes = Arc::clone(&routes);
                        workers.push(thread::spawn(move || {
                            let conn = ServerConnection::new(cfg).unwrap();
                            let mut tls = StreamOwned::new(conn, tcp);
                            let mut req_buf = [0u8; 4096];
                            let n = match tls.read(&mut req_buf) {
                                Ok(n) if n > 0 => n,
                                _ => return,
                            };
                            let first_line = std::str::from_utf8(&req_buf[..n])
                                .unwrap_or("")
                                .lines()
                                .next()
                                .unwrap_or("");
                            let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                            match routes(path) {
                                Reply::Ok(body) => {
                                    let head = format!(
                                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                        body.len()
                                    );
                                    let _ = tls.write_all(head.as_bytes());
                                    let _ = tls.write_all(&body);
                                    let _ = tls.flush();
                                }
                                Reply::NotFound => {
                                    let head = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                                    let _ = tls.write_all(head.as_bytes());
                                    let _ = tls.flush();
                                }
                                Reply::Html(body) => {
                                    let head = format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                        body.len()
                                    );
                                    let _ = tls.write_all(head.as_bytes());
                                    let _ = tls.write_all(&body);
                                    let _ = tls.flush();
                                }
                                Reply::Redirect(loc) => {
                                    let head = format!(
                                        "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                    );
                                    let _ = tls.write_all(head.as_bytes());
                                    let _ = tls.flush();
                                }
                                Reply::TruncateAfter { announced, send } => {
                                    let head = format!(
                                        "HTTP/1.1 200 OK\r\nContent-Length: {announced}\r\nConnection: close\r\n\r\n"
                                    );
                                    let _ = tls.write_all(head.as_bytes());
                                    let _ = tls.write_all(&send);
                                    let _ = tls.flush();
                                }
                                Reply::Oversize { send } => {
                                    let head = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n";
                                    let _ = tls.write_all(head.as_bytes());
                                    let _ = tls.write_all(&send);
                                    let _ = tls.flush();
                                }
                                Reply::StallAfter { announced, prefix, release } => {
                                    let head = format!(
                                        "HTTP/1.1 200 OK\r\nContent-Length: {announced}\r\nConnection: close\r\n\r\n"
                                    );
                                    let _ = tls.write_all(head.as_bytes());
                                    let _ = tls.write_all(&prefix);
                                    let _ = tls.flush();
                                    while !release.load(Ordering::Relaxed) {
                                        thread::sleep(Duration::from_millis(20));
                                    }
                                }
                                Reply::CancelMidStream { announced, prefix, cancel } => {
                                    let head = format!(
                                        "HTTP/1.1 200 OK\r\nContent-Length: {announced}\r\nConnection: close\r\n\r\n"
                                    );
                                    let _ = tls.write_all(head.as_bytes());
                                    let _ = tls.write_all(&prefix);
                                    let _ = tls.flush();
                                    thread::sleep(Duration::from_millis(50));
                                    cancel.store(true, Ordering::Relaxed);
                                    thread::sleep(Duration::from_millis(200));
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
            for w in workers {
                let _ = w.join();
            }
        });

        Self { addr, stop, handle: Some(handle) }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct RecordingInstaller {
    app_calls: Arc<AtomicUsize>,
    last_bytes: Vec<u8>,
}

impl RecordingInstaller {
    fn new() -> Self {
        Self { app_calls: Arc::new(AtomicUsize::new(0)), last_bytes: Vec::new() }
    }
}

impl PackageInstaller for RecordingInstaller {
    fn install_launcher(
        &mut self,
        pkg: &LauncherPackage,
        nacb_bytes: Vec<u8>,
    ) -> Result<String, String> {
        self.app_calls.fetch_add(1, Ordering::Relaxed);
        self.last_bytes = nacb_bytes.to_vec();
        Ok(format!("Updated to {}", pkg.version))
    }

    fn install_app(&mut self, pkg: &AppPackage, nacb_bytes: &[u8]) -> Result<String, String> {
        self.app_calls.fetch_add(1, Ordering::Relaxed);
        self.last_bytes = nacb_bytes.to_vec();
        Ok(format!("Updated to {}", pkg.version))
    }

    fn revert_app(&mut self, id: &AppId) -> Result<String, String> {
        Ok(format!("Reverted {id}"))
    }
}

fn update(id: &AppId) -> UpdateOp {
    UpdateOp::App { id: id.clone(), channel: Channel::Stable }
}

fn encode_nacb(entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
    let map: std::collections::BTreeMap<String, (u32, Vec<u8>)> =
        entries.iter().map(|&(p, m, d)| (p.to_owned(), (m, d.to_vec()))).collect();
    encode_map(&map).expect("valid nacb entries")
}

fn sha256_hex(bytes: &[u8]) -> String {
    let d = digest(&SHA256, bytes);
    let mut s = String::with_capacity(64);
    for b in d.as_ref() {
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn build_manifest(app_bytes: &[u8], launcher_bytes: &[u8]) -> Vec<u8> {
    format!(
        "release = \"v0.2.0\"\n\n\
         [launcher]\nversion = \"0.2.0\"\nfile = \"nac-launcher-0.2.0.nacb\"\n\
         sha256 = \"{}\"\n\n\
         [[apps]]\nid = \"van-diesel\"\nname = \"Van Diesel\"\nversion = \"0.2.0\"\n\
         file = \"van-diesel-0.2.0.nacb\"\nsha256 = \"{}\"\n",
        sha256_hex(launcher_bytes),
        sha256_hex(app_bytes),
    )
    .into_bytes()
}

fn worker_cfg(
    runtime_dir: PathBuf,
    addr: SocketAddr,
    roots: RootCertStore,
    unix_secs: u64,
) -> WorkerConfig {
    WorkerConfig {
        apps_dir: runtime_dir.join("apps"),
        runtime_dir,
        manifest_base: format!("https://nacapps.opensourcery.eu:{}", addr.port()),
        release_download_base: format!("https://github.com:{}/releases/download", addr.port()),
        launcher_version: nac_apps::AppVersion::parse("0.1.0").unwrap(),
        http: HttpConfig {
            dns_timeout: Duration::from_secs(2),
            connect_timeout: Duration::from_secs(2),
            idle_timeout: Duration::from_millis(400),
            total_timeout: Duration::from_secs(5),
            redirect_policy: RedirectPolicy::AllowAnyHttps,
            resolver: Arc::new(StaticResolver(addr)),
            clock: Arc::new(FixedClock(unix_secs)),
            root_store: Some(roots),
            ..HttpConfig::default()
        },
    }
}

#[test]
fn check_and_app_update_happy_path_over_tls_with_redirect() {
    let pki = make_pki(&["nacapps.opensourcery.eu", "github.com", "objects.githubusercontent.com"]);
    let app_pkg = vec![0xABu8; 64 * 1024];
    let launcher_pkg = vec![0xCDu8; 32 * 1024];
    let manifest_doc = build_manifest(&app_pkg, &launcher_pkg);

    let mut table: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    table.insert("/stable.toml".to_owned(), manifest_doc);
    table.insert("/cdn/van-diesel-0.2.0.nacb".to_owned(), app_pkg.clone());
    let table = Arc::new(table);

    let port_holder = Arc::new(AtomicU64::new(0));
    let port_ref = Arc::clone(&port_holder);
    let server = MockServer::start(
        pki.server_cfg,
        Arc::new(move |path| {
            if path == "/releases/download/v0.2.0/van-diesel-0.2.0.nacb" {
                let port = port_ref.load(Ordering::Relaxed);
                return Reply::Redirect(format!(
                    "https://objects.githubusercontent.com:{port}/cdn/van-diesel-0.2.0.nacb"
                ));
            }
            table.get(path).cloned().map_or(Reply::NotFound, Reply::Ok)
        }),
    );
    port_holder.store(server.addr.port() as u64, Ordering::Relaxed);

    let dir = temp_runtime("happy");
    let cfg = worker_cfg(dir.clone(), server.addr, pki.roots, 1_780_000_000);
    let cancel = Arc::new(AtomicBool::new(false));
    let mut installer = RecordingInstaller::new();

    assert_eq!(
        run_worker(&cfg, UpdateOp::Check, Arc::clone(&cancel), &mut installer),
        WorkerOutcome::Done(String::new())
    );
    assert!(read_cached_manifest(&dir, Channel::Stable).is_some());

    let id = AppId::parse("van-diesel").unwrap();
    assert_eq!(
        run_worker(&cfg, update(&id), cancel, &mut installer),
        WorkerOutcome::Done("Updated to 0.2.0".to_owned())
    );
    assert_eq!(installer.app_calls.load(Ordering::Relaxed), 1);
    assert_eq!(installer.last_bytes, app_pkg);
    assert_eq!(read_status(&dir).unwrap().phase, UpdatePhase::Done);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rejects_wrong_clock_without_disabling_cert_checks() {
    let pki = make_pki(&["nacapps.opensourcery.eu", "github.com"]);
    let manifest_doc = build_manifest(b"app", b"launcher");
    let server =
        MockServer::start(pki.server_cfg, Arc::new(move |_| Reply::Ok(manifest_doc.clone())));
    let dir = temp_runtime("clock");
    // 2015-01-01 (unit wall clock not yet set).
    let cfg = worker_cfg(dir.clone(), server.addr, pki.roots, 1_420_070_400);
    let mut installer = RecordingInstaller::new();

    let res = run_worker(&cfg, UpdateOp::Check, Arc::new(AtomicBool::new(false)), &mut installer);
    assert_eq!(res, WorkerOutcome::Failed("Car clock not set yet".to_owned()));
    assert!(read_cached_manifest(&dir, Channel::Stable).is_none());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn handles_hanging_dns_and_offline_network() {
    let pki = make_pki(&["github.com"]);
    let dir = temp_runtime("dns");
    let release = Arc::new(AtomicBool::new(false));
    let mut cfg =
        worker_cfg(dir.clone(), "127.0.0.1:1".parse().unwrap(), pki.roots.clone(), 1_780_000_000);
    cfg.http.dns_timeout = Duration::from_millis(150);
    cfg.http.resolver = Arc::new(HangingResolver(Arc::clone(&release)));

    let mut installer = RecordingInstaller::new();
    let res = run_worker(&cfg, UpdateOp::Check, Arc::new(AtomicBool::new(false)), &mut installer);
    release.store(true, Ordering::Relaxed);
    assert_eq!(res, WorkerOutcome::Failed("Server not found".to_owned()));

    cfg.http.resolver = Arc::new(FailingResolver);
    let res2 = run_worker(&cfg, UpdateOp::Check, Arc::new(AtomicBool::new(false)), &mut installer);
    assert_eq!(res2, WorkerOutcome::Failed("No internet".to_owned()));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn blocks_captive_portal_redirect_and_html_and_evil_https_redirect() {
    let pki = make_pki(&["nacapps.opensourcery.eu", "github.com"]);

    let server = MockServer::start(
        pki.server_cfg,
        Arc::new(|path| match path {
            "/portal-302/stable.toml" => Reply::Redirect("http://portal.local/login".to_owned()),
            "/portal-html/stable.toml" => {
                Reply::Html(b"<html><body>Sign in to Wi-Fi</body></html>".to_vec())
            }
            "/evil-https/stable.toml" => {
                Reply::Redirect("https://evil.example/update.toml".to_owned())
            }
            _ => Reply::Ok(Vec::new()),
        }),
    );

    let dir = temp_runtime("portal");
    let mut cfg = worker_cfg(dir.clone(), server.addr, pki.roots, 1_780_000_000);
    let mut installer = RecordingInstaller::new();

    cfg.manifest_base =
        format!("https://nacapps.opensourcery.eu:{}/portal-302", server.addr.port());
    let r1 = run_worker(&cfg, UpdateOp::Check, Arc::new(AtomicBool::new(false)), &mut installer);
    assert!(matches!(r1, WorkerOutcome::Failed(_)), "{r1:?}");

    cfg.manifest_base =
        format!("https://nacapps.opensourcery.eu:{}/portal-html", server.addr.port());
    let r2 = run_worker(&cfg, UpdateOp::Check, Arc::new(AtomicBool::new(false)), &mut installer);
    assert_eq!(r2, WorkerOutcome::Failed("Invalid update list".to_owned()));

    cfg.manifest_base =
        format!("https://nacapps.opensourcery.eu:{}/evil-https", server.addr.port());
    let r3 = run_worker(&cfg, UpdateOp::Check, Arc::new(AtomicBool::new(false)), &mut installer);
    assert_eq!(r3, WorkerOutcome::Failed("No secure connection".to_owned()));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rejects_mid_byte_disconnect_oversized_package_bad_sha256_slow_stall_and_cancel() {
    let pki = make_pki(&["nacapps.opensourcery.eu", "github.com"]);
    let good_pkg = vec![0x77u8; 16 * 1024];
    let manifest_doc = build_manifest(&good_pkg, b"launcher");

    let mode = Arc::new(AtomicUsize::new(0));
    let stall_release = Arc::new(AtomicBool::new(false));
    let cancel_flag = Arc::new(AtomicBool::new(false));

    let mode_ref = Arc::clone(&mode);
    let stall_ref = Arc::clone(&stall_release);
    let cancel_ref = Arc::clone(&cancel_flag);
    let pkg_ref = good_pkg.clone();
    let manifest_ref = manifest_doc.clone();

    let server = MockServer::start(
        pki.server_cfg,
        Arc::new(move |path| {
            if path.ends_with(".toml") {
                return Reply::Ok(manifest_ref.clone());
            }
            match mode_ref.load(Ordering::Relaxed) {
                // 0: Mid-byte disconnect (50 %)
                0 => Reply::TruncateAfter {
                    announced: pkg_ref.len(),
                    send: pkg_ref[..pkg_ref.len() / 2].to_vec(),
                },
                // 1: Oversized package (limit + 1 without Content-Length)
                1 => {
                    let mut extra = pkg_ref.clone();
                    extra.push(0x99);
                    Reply::Oversize { send: extra }
                }
                // 2: 1 bit flipped -> SHA-256 mismatch
                2 => {
                    let mut bad = pkg_ref.clone();
                    bad[0] ^= 0x01;
                    Reply::Ok(bad)
                }
                // 5: The release was replaced after the check
                5 => Reply::NotFound,
                // 3: Slow network stall past idle_timeout
                3 => Reply::StallAfter {
                    announced: pkg_ref.len(),
                    prefix: pkg_ref[..1024].to_vec(),
                    release: Arc::clone(&stall_ref),
                },
                // 4: Cancelled mid-download
                _ => Reply::CancelMidStream {
                    announced: pkg_ref.len(),
                    prefix: pkg_ref[..1024].to_vec(),
                    cancel: Arc::clone(&cancel_ref),
                },
            }
        }),
    );

    let dir = temp_runtime("pkg-fails");
    let mut cfg = worker_cfg(dir.clone(), server.addr, pki.roots, 1_780_000_000);
    let mut installer = RecordingInstaller::new();
    let id = AppId::parse("van-diesel").unwrap();
    cfg.http.max_body_bytes = good_pkg.len() as u64;

    // First cache the valid manifest.
    assert_eq!(
        run_worker(&cfg, UpdateOp::Check, Arc::new(AtomicBool::new(false)), &mut installer),
        WorkerOutcome::Done(String::new())
    );

    // 0: Mid-byte disconnect.
    mode.store(0, Ordering::Relaxed);
    assert_eq!(
        run_worker(&cfg, update(&id), Arc::new(AtomicBool::new(false)), &mut installer),
        WorkerOutcome::Failed("Download interrupted".to_owned())
    );

    // 1: Oversized package.
    mode.store(1, Ordering::Relaxed);
    assert_eq!(
        run_worker(&cfg, update(&id), Arc::new(AtomicBool::new(false)), &mut installer),
        WorkerOutcome::Failed("Download too large".to_owned())
    );

    // 2: SHA-256 mismatch.
    mode.store(2, Ordering::Relaxed);
    assert_eq!(
        run_worker(&cfg, update(&id), Arc::new(AtomicBool::new(false)), &mut installer),
        WorkerOutcome::Failed("Wrong checksum".to_owned())
    );

    // 3: Slow network timeout.
    mode.store(3, Ordering::Relaxed);
    assert_eq!(
        run_worker(&cfg, update(&id), Arc::new(AtomicBool::new(false)), &mut installer),
        WorkerOutcome::Failed("Download timed out".to_owned())
    );
    stall_release.store(true, Ordering::Relaxed);

    // 4: Cancellation mid-download.
    mode.store(4, Ordering::Relaxed);
    cancel_flag.store(false, Ordering::Relaxed);
    assert_eq!(
        run_worker(&cfg, update(&id), Arc::clone(&cancel_flag), &mut installer),
        WorkerOutcome::Failed("Update cancelled".to_owned())
    );

    // 5: The package of the last check is gone.
    mode.store(5, Ordering::Relaxed);
    assert_eq!(
        run_worker(&cfg, update(&id), Arc::new(AtomicBool::new(false)), &mut installer),
        WorkerOutcome::Failed("Check for updates again".to_owned())
    );

    // Installer was NEVER invoked for any failed download.
    assert_eq!(installer.app_calls.load(Ordering::Relaxed), 0);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn double_tap_returns_already_running_without_clobbering_status() {
    let dir = temp_runtime("double-tap");
    let _held = UpdateLock::try_acquire(&dir).unwrap().unwrap();

    let pki = make_pki(&["github.com"]);
    let cfg = worker_cfg(dir.clone(), "127.0.0.1:1".parse().unwrap(), pki.roots, 1_780_000_000);
    let mut installer = RecordingInstaller::new();

    assert_eq!(
        run_worker(&cfg, UpdateOp::Check, Arc::new(AtomicBool::new(false)), &mut installer),
        WorkerOutcome::AlreadyRunning
    );
    assert!(read_status(&dir).is_none());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn end_to_end_check_install_and_offline_revert_on_real_apps_dir() {
    #[derive(Default)]
    struct FakeServices {
        running: bool,
    }
    impl ServiceControl for FakeServices {
        fn is_starting_or_running(&mut self, _unit: &str) -> Result<bool, String> {
            Ok(self.running)
        }
        fn stop(&mut self, _unit: &str) -> Result<(), String> {
            self.running = false;
            Ok(())
        }
        fn start(&mut self, _unit: &str) {
            self.running = true;
        }
        fn daemon_reload(&mut self) {}
        fn run_install_launcher(
            &mut self,
            _setup_path: &std::path::Path,
            _nacb_bytes: Vec<u8>,
        ) -> Result<SetupResult, String> {
            Ok(SetupResult::Exited {
                exit_ok: true,
                stdout: "DETACHED\nDONE ok wm=0 Launcher updated.\n".to_owned(),
            })
        }
    }

    let root = temp_runtime("e2e-fs");
    let runtime_dir = root.join("run");
    let apps_dir = root.join("apps");
    let systemd_dir = root.join("systemd");
    let v1_dir = apps_dir.join("van-diesel-0.1.0.app");
    fs::create_dir_all(&runtime_dir).unwrap();
    fs::create_dir_all(&v1_dir).unwrap();
    fs::write(
        v1_dir.join("app.toml"),
        "id = \"van-diesel\"\nversion = \"0.1.0\"\nname = \"Van Diesel\"\nprogram = \"van-diesel\"\nkind = \"top\"\n",
    )
    .unwrap();
    fs::write(v1_dir.join("van-diesel"), b"v1-bin").unwrap();
    fs::write(v1_dir.join(".bundled"), b"van-diesel\n").unwrap();

    let v2_nacb = encode_nacb(&[
        (
            "app.toml",
            0o644,
            b"id = \"van-diesel\"\nversion = \"0.2.0\"\nname = \"Van Diesel\"\nprogram = \"van-diesel\"\nkind = \"top\"\n",
        ),
        ("van-diesel", 0o755, b"v2-bin"),
        (".bundled", 0o644, b"van-diesel\n"),
    ]);

    let pki = make_pki(&["nacapps.opensourcery.eu", "github.com"]);
    let manifest_doc = build_manifest(&v2_nacb, b"launcher");
    let m_ref = manifest_doc.clone();
    let p_ref = v2_nacb.clone();
    let server = MockServer::start(
        pki.server_cfg,
        Arc::new(move |path| {
            if path.ends_with(".toml") {
                Reply::Ok(m_ref.clone())
            } else {
                Reply::Ok(p_ref.clone())
            }
        }),
    );

    let mut cfg = worker_cfg(runtime_dir.clone(), server.addr, pki.roots, 1_780_000_000);
    cfg.apps_dir = apps_dir.clone();
    let id = AppId::parse("van-diesel").unwrap();
    let mut installer = UnitInstaller {
        apps_dir: apps_dir.clone(),
        systemd_dir,
        runtime_dir: runtime_dir.clone(),
        launcher_bin: "/mnt/mmc_ovip_rw/launcher/nac-launcher".to_owned(),
        services: FakeServices { running: true },
    };

    // 1. Check for updates.
    assert_eq!(
        run_worker(&cfg, UpdateOp::Check, Arc::new(AtomicBool::new(false)), &mut installer),
        WorkerOutcome::Done(String::new())
    );
    // 2. Update van-diesel 0.1.0 -> 0.2.0.
    assert_eq!(
        run_worker(&cfg, update(&id), Arc::new(AtomicBool::new(false)), &mut installer,),
        WorkerOutcome::Done("Updated to 0.2.0".to_owned())
    );
    let scan = nac_apps::scan_apps(&apps_dir, &mut |_| {});
    assert_eq!(scan.apps.len(), 1);
    assert_eq!(scan.apps[0].version.to_string(), "0.2.0");
    assert_eq!(nac_apps::find_backup(&apps_dir, &id).unwrap().version.to_string(), "0.1.0");

    // 2b. Running the same update again is refused by the worker itself (already up to date).
    assert_eq!(
        run_worker(&cfg, update(&id), Arc::new(AtomicBool::new(false)), &mut installer,),
        WorkerOutcome::Failed("Already up to date".to_owned())
    );

    // 3. Offline revert back to 0.1.0 (with server dropped!).
    drop(server);
    assert_eq!(
        run_worker(
            &cfg,
            UpdateOp::Revert(id.clone()),
            Arc::new(AtomicBool::new(false)),
            &mut installer,
        ),
        WorkerOutcome::Done("Reverted to 0.1.0".to_owned())
    );
    let scan2 = nac_apps::scan_apps(&apps_dir, &mut |_| {});
    assert_eq!(scan2.apps[0].version.to_string(), "0.1.0");
    assert_eq!(nac_apps::find_backup(&apps_dir, &id).unwrap().version.to_string(), "0.2.0");

    // 4. Removing .bundled makes the app unmanaged: worker refuses both update and revert.
    fs::remove_file(scan2.apps[0].dir.join(".bundled")).unwrap();
    assert_eq!(
        run_worker(&cfg, update(&id), Arc::new(AtomicBool::new(false)), &mut installer,),
        WorkerOutcome::Failed("App not managed here".to_owned())
    );
    assert_eq!(
        run_worker(&cfg, UpdateOp::Revert(id), Arc::new(AtomicBool::new(false)), &mut installer),
        WorkerOutcome::Failed("App not managed here".to_owned())
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn check_treats_a_missing_manifest_as_nothing_published_yet() {
    let pki = make_pki(&["nacapps.opensourcery.eu"]);
    let server = MockServer::start(pki.server_cfg, Arc::new(|_| Reply::NotFound));

    let dir = temp_runtime("manifest-404");
    let cfg = worker_cfg(dir.clone(), server.addr, pki.roots, 1_780_000_000);
    let mut installer = RecordingInstaller::new();

    assert_eq!(
        run_worker(&cfg, UpdateOp::Check, Arc::new(AtomicBool::new(false)), &mut installer),
        WorkerOutcome::Done(String::new())
    );
    assert!(read_cached_manifest(&dir, Channel::Stable).is_none());
    let _ = fs::remove_dir_all(&dir);
}

/// A manifest whose launcher and app have `version`.
fn manifest_of(version: &str, package: &[u8]) -> Vec<u8> {
    String::from_utf8(build_manifest(package, package)).unwrap().replace("0.2.0", version).into()
}

#[test]
fn a_check_asks_for_both_channels_and_one_failure_leaves_the_other() {
    let pki = make_pki(&["nacapps.opensourcery.eu", "github.com"]);
    let stable_status = Arc::new(AtomicUsize::new(200));
    let status = Arc::clone(&stable_status);
    let server = MockServer::start(
        pki.server_cfg,
        Arc::new(move |path| match (path, status.load(Ordering::Relaxed)) {
            ("/development.toml", _) => Reply::Ok(manifest_of("0.2.0.57", b"dev")),
            ("/stable.toml", 200) => Reply::Ok(manifest_of("0.2.0", b"stable")),
            ("/stable.toml", 404) => Reply::NotFound,
            _ => Reply::Html(b"<html>Sign in</html>".to_vec()),
        }),
    );
    let dir = temp_runtime("channels");
    let cfg = worker_cfg(dir.clone(), server.addr, pki.roots, 1_780_000_000);
    let run = |op| run_worker(&cfg, op, Arc::default(), &mut RecordingInstaller::new());
    let cached =
        |channel| read_cached_manifests(&dir).get(&channel).map(|m| m.launcher.version.to_string());

    // A channel that can't be had any more shows nothing old, and the other one stays.
    for (status, outcome) in [
        (404, WorkerOutcome::Done(String::new())),
        (0, WorkerOutcome::Failed("Invalid update list".to_owned())),
    ] {
        stable_status.store(200, Ordering::Relaxed);
        assert_eq!(run(UpdateOp::Check), WorkerOutcome::Done(String::new()));
        assert_eq!(cached(Channel::Stable).as_deref(), Some("0.2.0"));
        stable_status.store(status, Ordering::Relaxed);
        assert_eq!(run(UpdateOp::Check), outcome);
        assert_eq!(cached(Channel::Stable), None);
        assert_eq!(cached(Channel::Development).as_deref(), Some("0.2.0.57"));
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn an_update_takes_the_version_of_its_channel_also_an_older_one() {
    let pki = make_pki(&["nacapps.opensourcery.eu", "github.com"]);
    let server = MockServer::start(
        pki.server_cfg,
        Arc::new(|path| match path {
            "/development.toml" => Reply::Ok(manifest_of("0.2.0.57", b"dev")),
            "/stable.toml" => Reply::Ok(manifest_of("0.2.0", b"stable")),
            _ if path.ends_with("-0.2.0.57.nacb") => Reply::Ok(b"dev".to_vec()),
            _ if path.ends_with("-0.2.0.nacb") => Reply::Ok(b"stable".to_vec()),
            _ => Reply::NotFound,
        }),
    );
    let dir = temp_runtime("way-back");
    let mut cfg = worker_cfg(dir.clone(), server.addr, pki.roots, 1_780_000_000);
    cfg.launcher_version = nac_apps::AppVersion::parse("0.2.0.57").unwrap();
    let live = cfg.apps_dir.join("van-diesel-0.2.0.57.app");
    fs::create_dir_all(&live).unwrap();
    fs::write(
        live.join("app.toml"),
        "id = \"van-diesel\"\nversion = \"0.2.0.57\"\nname = \"Van Diesel\"\nprogram = \"v\"\nkind = \"top\"\n",
    )
    .unwrap();
    fs::write(live.join(".bundled"), "van-diesel\n").unwrap();

    let id = AppId::parse("van-diesel").unwrap();
    let mut installer = RecordingInstaller::new();
    let mut run = |op| run_worker(&cfg, op, Arc::default(), &mut installer);
    run(UpdateOp::Check);
    let same = WorkerOutcome::Failed("Already up to date".to_owned());
    let older = WorkerOutcome::Done("Updated to 0.2.0".to_owned());
    assert_eq!(run(UpdateOp::Launcher(Channel::Development)), same);
    assert_eq!(run(UpdateOp::Launcher(Channel::Stable)), older);
    assert_eq!(run(UpdateOp::App { id: id.clone(), channel: Channel::Development }), same);
    assert_eq!(run(update(&id)), older);
    assert_eq!(installer.last_bytes, b"stable");
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(not(target_arch = "arm"))]
#[test]
fn launcher_reads_the_release_packers_manifest_and_packages() {
    let root = temp_runtime("packer-manifest-contract");
    let bundle = root.join("bundle");
    fs::create_dir_all(bundle.join("launcher/glibc")).unwrap();
    fs::create_dir_all(bundle.join("apps/demo")).unwrap();
    fs::write(bundle.join("launcher/nac-launcher"), b"launcher").unwrap();
    fs::write(bundle.join("launcher/glibc/ld-linux.so.3"), b"ld").unwrap();
    fs::write(
        bundle.join("apps/demo/app.toml"),
        "id = \"demo\"\nversion = \"0.2.0.57\"\nname = \"Demo\"\nprogram = \"demo\"\nkind = \"task\"\n",
    )
    .unwrap();
    fs::write(bundle.join("apps/demo/demo"), b"demo").unwrap();
    let setup = root.join("nac-launcher-setup");
    fs::write(&setup, b"setup").unwrap();
    let out = root.join("out");

    nac_launcher_setup::packages::build_release_packages(
        "0.2.0.57", "latest", &bundle, &setup, &out,
    )
    .unwrap();
    let manifest = UpdateManifest::parse(&fs::read(out.join("update.toml")).unwrap()).unwrap();
    assert_eq!(
        manifest.package_url_with_base(RELEASE_DOWNLOAD_BASE, &manifest.apps[0].file),
        format!("{RELEASE_DOWNLOAD_BASE}/latest/demo-0.2.0.57.nacb")
    );
    for (file, sha256) in [
        (&manifest.launcher.file, &manifest.launcher.sha256),
        (&manifest.apps[0].file, &manifest.apps[0].sha256),
    ] {
        assert!(verify_sha256(&fs::read(out.join(file)).unwrap(), sha256), "{file}");
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn launcher_self_update_downloads_verifies_and_refuses_already_up_to_date() {
    let pki = make_pki(&["nacapps.opensourcery.eu", "github.com"]);
    let launcher_pkg = b"verified-launcher-nacb-payload".to_vec();
    let manifest_doc = build_manifest(b"app-pkg", &launcher_pkg);

    let m_ref = manifest_doc.clone();
    let l_ref = launcher_pkg.clone();
    let server = MockServer::start(
        pki.server_cfg,
        Arc::new(move |path| {
            if path.ends_with("stable.toml") {
                Reply::Ok(m_ref.clone())
            } else if path.ends_with("nac-launcher-0.2.0.nacb") {
                Reply::Ok(l_ref.clone())
            } else {
                Reply::NotFound
            }
        }),
    );

    let dir = temp_runtime("launcher-self-update");
    let mut cfg = worker_cfg(dir.clone(), server.addr, pki.roots, 1_780_000_000);
    let mut installer = RecordingInstaller::new();

    assert_eq!(
        run_worker(&cfg, UpdateOp::Check, Arc::new(AtomicBool::new(false)), &mut installer),
        WorkerOutcome::Done(String::new())
    );
    assert_eq!(
        run_worker(
            &cfg,
            UpdateOp::Launcher(Channel::Stable),
            Arc::new(AtomicBool::new(false)),
            &mut installer
        ),
        WorkerOutcome::Done("Updated to 0.2.0".to_owned())
    );
    assert_eq!(installer.last_bytes, launcher_pkg);

    // Already on 0.2.0 -> refused before downloading.
    cfg.launcher_version = nac_apps::AppVersion::parse("0.2.0").unwrap();
    assert_eq!(
        run_worker(
            &cfg,
            UpdateOp::Launcher(Channel::Stable),
            Arc::new(AtomicBool::new(false)),
            &mut installer
        ),
        WorkerOutcome::Failed("Already up to date".to_owned())
    );

    let _ = fs::remove_dir_all(&dir);
}
