//! Integration tests for `nac-http` against an in-process TLS 1.3 server covering every required
//! failure mode: hanging DNS, slow answer, truncation at every byte, oversized response,
//! cross-host redirect blocking, wrong clock, keep-alive reuse, and cancellation.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nac_http::{Client, Clock, Config, Error, Method, RedirectPolicy, Request, Resolver};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, KeyPair, SanType,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{RootCertStore, ServerConfig, ServerConnection, StreamOwned};

/// How long a step may take that should be done at once: a busy PC can be slow.
const PATIENCE: Duration = Duration::from_secs(30);
/// A time limit that must not be what ends the request in this test.
const NEVER: Duration = Duration::from_secs(120);

#[derive(Debug)]
struct FixedClock(u64);

impl Clock for FixedClock {
    fn now(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(self.0)
    }
}

#[derive(Debug)]
struct StaticResolver {
    target: SocketAddr,
}

impl Resolver for StaticResolver {
    fn resolve(&self, _host: &str, _port: u16) -> io::Result<Vec<SocketAddr>> {
        Ok(vec![self.target])
    }
}

#[derive(Debug)]
struct HangingResolver {
    release: Arc<AtomicBool>,
}

impl Resolver for HangingResolver {
    fn resolve(&self, _host: &str, _port: u16) -> io::Result<Vec<SocketAddr>> {
        while !self.release.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(20));
        }
        Err(io::Error::new(io::ErrorKind::TimedOut, "released"))
    }
}

struct TestPki {
    roots: RootCertStore,
    server_cfg: Arc<ServerConfig>,
}

fn make_pki(hosts: &[&str], not_before_year: i32, not_after_year: i32) -> TestPki {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::default();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "nac-http-test-ca");
    ca_params.distinguished_name = dn;
    ca_params.not_before = rcgen::date_time_ymd(2020, 1, 1);
    ca_params.not_after = rcgen::date_time_ymd(2040, 1, 1);
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();

    let srv_key = KeyPair::generate().unwrap();
    let mut srv_params = CertificateParams::default();
    for &h in hosts {
        srv_params.subject_alt_names.push(SanType::DnsName(h.to_owned().try_into().unwrap()));
    }
    srv_params.not_before = rcgen::date_time_ymd(not_before_year, 1, 1);
    srv_params.not_after = rcgen::date_time_ymd(not_after_year, 1, 1);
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

fn accept_with_timeout(listener: &TcpListener) -> Option<std::net::TcpStream> {
    listener.set_nonblocking(true).ok()?;
    let deadline = Instant::now() + PATIENCE;
    while Instant::now() < deadline {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                return Some(stream);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return None,
        }
    }
    None
}

fn read_http_request<R: Read>(stream: &mut R) -> io::Result<String> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        let n = stream.read(&mut byte)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof"));
        }
        buf.push(byte[0]);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[test]
fn hanging_dns_lookup_times_out() {
    let release = Arc::new(AtomicBool::new(false));
    let cfg = Config {
        dns_timeout: Duration::from_millis(120),
        total_timeout: NEVER,
        resolver: Arc::new(HangingResolver { release: Arc::clone(&release) }),
        clock: Arc::new(FixedClock(1_798_646_400)),
        ..Config::default()
    };
    let client = Client::new(cfg).unwrap();
    let t0 = Instant::now();
    let err = client.send(Request::get("https://hang.test/")).err().expect("must fail");
    let elapsed = t0.elapsed();
    release.store(true, Ordering::Relaxed);
    assert!(matches!(err, Error::DnsTimeout { ref host } if host == "hang.test"), "got {err:?}");
    assert!(elapsed < PATIENCE, "DNS timeout took too long: {elapsed:?}");
}

#[test]
fn slow_answer_times_out() {
    let pki = make_pki(&["slow.test"], 2025, 2030);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_cfg = Arc::clone(&pki.server_cfg);
    let done = Arc::new(AtomicBool::new(false));
    let srv_done = Arc::clone(&done);

    let srv = thread::spawn(move || {
        if let Some(stream) = accept_with_timeout(&listener) {
            let conn = ServerConnection::new(srv_cfg).unwrap();
            let mut tls = StreamOwned::new(conn, stream);
            let _ = read_http_request(&mut tls);
            let _ = tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nhello");
            let _ = tls.flush();
            while !srv_done.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(20));
            }
        }
    });

    let cfg = Config {
        idle_timeout: Duration::from_millis(150),
        total_timeout: NEVER,
        resolver: Arc::new(StaticResolver { target: addr }),
        clock: Arc::new(FixedClock(1_798_646_400)),
        ..Config::default()
    }
    .with_root_store(pki.roots);
    let client = Client::new(cfg).unwrap();

    let t0 = Instant::now();
    let resp = client.send(Request::get(format!("https://slow.test:{}/", addr.port()))).unwrap();
    let err = resp.into_bytes().expect_err("stalled body must time out");
    done.store(true, Ordering::Relaxed);
    let _ = srv.join();

    assert!(
        matches!(err, Error::Io(ref e) if e.kind() == io::ErrorKind::TimedOut),
        "expected timeout, got {err:?}"
    );
    assert!(t0.elapsed() < PATIENCE);
}

#[test]
fn broken_off_at_any_byte_never_succeeds() {
    let pki = make_pki(&["cut.test"], 2025, 2030);
    let responses: &[&[u8]] = &[
        b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\nhello world",
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n",
    ];

    for &full in responses {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_cfg = Arc::clone(&pki.server_cfg);
        let full_vec = full.to_vec();
        let count = full_vec.len() + 1;

        let srv = thread::spawn(move || {
            for cut in 0..count {
                if let Some(stream) = accept_with_timeout(&listener) {
                    let conn = ServerConnection::new(Arc::clone(&srv_cfg)).unwrap();
                    let mut tls = StreamOwned::new(conn, stream);
                    let _ = read_http_request(&mut tls);
                    let _ = tls.write_all(&full_vec[..cut]);
                    let _ = tls.flush();
                }
            }
        });

        let cfg = Config {
            idle_timeout: NEVER,
            total_timeout: NEVER,
            resolver: Arc::new(StaticResolver { target: addr }),
            clock: Arc::new(FixedClock(1_798_646_400)),
            ..Config::default()
        }
        .with_root_store(pki.roots.clone());
        let client = Client::new(cfg).unwrap();

        for cut in 0..=full.len() {
            let res = client
                .send(Request::get(format!("https://cut.test:{}/", addr.port())))
                .and_then(|r| r.into_bytes());
            if cut < full.len() {
                assert!(
                    res.is_err(),
                    "truncated at byte {cut}/{} unexpectedly succeeded",
                    full.len()
                );
            } else {
                assert_eq!(res.unwrap(), b"hello world");
            }
        }
        let _ = srv.join();
    }
}

#[test]
fn response_too_large_rejected_for_content_length_and_chunked() {
    let pki = make_pki(&["big.test"], 2025, 2030);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_cfg = Arc::clone(&pki.server_cfg);

    let srv = thread::spawn(move || {
        for i in 0..2 {
            if let Some(stream) = accept_with_timeout(&listener) {
                let conn = ServerConnection::new(Arc::clone(&srv_cfg)).unwrap();
                let mut tls = StreamOwned::new(conn, stream);
                let _ = read_http_request(&mut tls);
                if i == 0 {
                    let _ = tls.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n",
                    );
                } else {
                    let _ = tls.write_all(
                        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n14\r\n01234567890123456789\r\n0\r\n\r\n",
                    );
                }
                let _ = tls.flush();
            }
        }
    });

    let cfg = Config {
        max_body_bytes: 16,
        resolver: Arc::new(StaticResolver { target: addr }),
        clock: Arc::new(FixedClock(1_798_646_400)),
        ..Config::default()
    }
    .with_root_store(pki.roots);
    let client = Client::new(cfg).unwrap();

    // 1. Declared Content-Length > limit
    let err1 = client
        .send(Request::get(format!("https://big.test:{}/cl", addr.port())))
        .err()
        .expect("Content-Length > 16 must fail");
    assert!(matches!(err1, Error::ResponseTooLarge { limit: 16 }), "got {err1:?}");

    // 2. Chunked streaming body > limit
    let resp2 =
        client.send(Request::get(format!("https://big.test:{}/chunk", addr.port()))).unwrap();
    let err2 = resp2.into_bytes().expect_err("chunked > 16 must fail");
    assert!(matches!(err2, Error::ResponseTooLarge { limit: 16 }), "got {err2:?}");

    let _ = srv.join();
}

#[test]
fn redirect_to_another_host_blocked_and_allowed_when_listed() {
    let pki = make_pki(&["origin.test", "allowed.test", "evil.test"], 2025, 2030);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let port = addr.port();
    let srv_cfg = Arc::clone(&pki.server_cfg);
    let saw_token_on_target = Arc::new(AtomicBool::new(false));
    let saw_flag = Arc::clone(&saw_token_on_target);

    let srv = thread::spawn(move || {
        for _ in 0..4 {
            if let Some(stream) = accept_with_timeout(&listener) {
                let conn = ServerConnection::new(Arc::clone(&srv_cfg)).unwrap();
                let mut tls = StreamOwned::new(conn, stream);
                let req = read_http_request(&mut tls).unwrap_or_default();
                let resp = if req.starts_with("GET /to-evil ") {
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: https://evil.test:{port}/p\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                } else if req.starts_with("GET /to-http ") {
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://allowed.test:{port}/p\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                } else if req.starts_with("GET /to-allowed ") {
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: https://allowed.test:{port}/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                } else {
                    if req.to_ascii_lowercase().contains("x-plex-token") {
                        saw_flag.store(true, Ordering::Relaxed);
                    }
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK".to_owned()
                };
                let _ = tls.write_all(resp.as_bytes());
                let _ = tls.flush();
            }
        }
    });

    let cfg = Config {
        redirect_policy: RedirectPolicy::AllowHosts(vec!["allowed.test".into()]),
        resolver: Arc::new(StaticResolver { target: addr }),
        clock: Arc::new(FixedClock(1_798_646_400)),
        ..Config::default()
    }
    .with_root_store(pki.roots);
    let client = Client::new(cfg).unwrap();

    // 1. Disallowed host blocked
    let err = client
        .send(Request::get(format!("https://origin.test:{port}/to-evil")))
        .err()
        .expect("evil redirect must be blocked");
    assert!(
        matches!(err, Error::RedirectBlocked { ref host } if host == "evil.test"),
        "got {err:?}"
    );

    // 2. HTTPS -> HTTP downgrade blocked even for allowed host
    let err = client
        .send(Request::get(format!("https://origin.test:{port}/to-http")))
        .err()
        .expect("http downgrade must be blocked");
    assert!(matches!(err, Error::InvalidUrl(_)), "got {err:?}");

    // 3. Allowed host followed; only Accept/User-Agent/Range cross origins (tokens dropped)
    let resp = client
        .send(
            Request::get(format!("https://origin.test:{port}/to-allowed"))
                .header("X-Plex-Token", "secret-never-forward")
                .header("Accept", "application/json"),
        )
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.into_bytes().unwrap(), b"OK");
    assert!(!saw_token_on_target.load(Ordering::Relaxed), "sensitive header leaked across hosts");

    let _ = srv.join();
}

#[test]
fn wrong_clock_fails_without_disabling_cert_checks() {
    // 1. Unset unit wall clock (2015) -> ClockNotSet before dialing
    let pki = make_pki(&["clock.test"], 2030, 2035);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let unset_cfg = Config {
        resolver: Arc::new(StaticResolver { target: addr }),
        clock: Arc::new(FixedClock(1_420_070_400)), // 2015-01-01
        ..Config::default()
    }
    .with_root_store(pki.roots.clone());
    let unset_client = Client::new(unset_cfg).unwrap();
    let err = unset_client
        .send(Request::get(format!("https://clock.test:{}/", addr.port())))
        .err()
        .expect("unset clock must fail");
    assert!(matches!(err, Error::ClockNotSet { .. }), "got {err:?}");

    // 2. Synced 2026 clock against a cert not valid until 2030 -> TLS NotValidYet
    let srv_cfg = Arc::clone(&pki.server_cfg);
    let srv = thread::spawn(move || {
        if let Some(stream) = accept_with_timeout(&listener) {
            let conn = ServerConnection::new(srv_cfg).unwrap();
            let mut tls = StreamOwned::new(conn, stream);
            let _ = read_http_request(&mut tls);
        }
    });

    let cfg_2026 = Config {
        resolver: Arc::new(StaticResolver { target: addr }),
        clock: Arc::new(FixedClock(1_798_646_400)), // 2026-12-30
        ..Config::default()
    }
    .with_root_store(pki.roots);
    let client_2026 = Client::new(cfg_2026).unwrap();
    let err = client_2026
        .send(Request::get(format!("https://clock.test:{}/", addr.port())))
        .err()
        .expect("future cert must be rejected by rustls");
    assert!(
        matches!(err, Error::Tls(ref msg) if msg.contains("not valid yet")),
        "expected not-valid-yet TLS error, got {err:?}"
    );
    let _ = srv.join();
}

#[test]
fn keep_alive_reuses_single_tls_connection_and_recovers_from_stale_close() {
    let pki = make_pki(&["pool.test"], 2025, 2030);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_cfg = Arc::clone(&pki.server_cfg);
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepts_srv = Arc::clone(&accepts);

    let srv = thread::spawn(move || {
        // Connection 1 serves 2 keep-alive requests, then closes.
        if let Some(stream) = accept_with_timeout(&listener) {
            accepts_srv.fetch_add(1, Ordering::Relaxed);
            let conn = ServerConnection::new(Arc::clone(&srv_cfg)).unwrap();
            let mut tls = StreamOwned::new(conn, stream);
            for body in [b"one".as_slice(), b"two".as_slice()] {
                let _ = read_http_request(&mut tls).unwrap();
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
                    body.len()
                );
                tls.write_all(hdr.as_bytes()).unwrap();
                tls.write_all(body).unwrap();
                tls.flush().unwrap();
            }
            // Drop closes conn 1 while client still thinks it is pooled.
        }
        // Connection 2 serves the 3rd request after stale retry.
        if let Some(stream) = accept_with_timeout(&listener) {
            accepts_srv.fetch_add(1, Ordering::Relaxed);
            let conn = ServerConnection::new(Arc::clone(&srv_cfg)).unwrap();
            let mut tls = StreamOwned::new(conn, stream);
            let _ = read_http_request(&mut tls).unwrap();
            tls.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nthree",
            )
            .unwrap();
            tls.flush().unwrap();
        }
    });

    let cfg = Config {
        resolver: Arc::new(StaticResolver { target: addr }),
        clock: Arc::new(FixedClock(1_798_646_400)),
        ..Config::default()
    }
    .with_root_store(pki.roots);
    let client = Client::new(cfg).unwrap();
    let url = format!("https://pool.test:{}/", addr.port());

    assert_eq!(client.send(Request::get(&url)).unwrap().into_bytes().unwrap(), b"one");
    assert_eq!(client.send(Request::get(&url)).unwrap().into_bytes().unwrap(), b"two");
    assert_eq!(accepts.load(Ordering::Relaxed), 1, "second request must reuse keep-alive conn");

    // Wait briefly so server drops conn 1, then verify 3rd request transparently redials.
    thread::sleep(Duration::from_millis(50));
    assert_eq!(
        client.send(Request::new(Method::Get, &url)).unwrap().into_bytes().unwrap(),
        b"three"
    );
    assert_eq!(accepts.load(Ordering::Relaxed), 2);
    let _ = srv.join();
}

#[test]
fn cancellation_aborts_in_flight_request() {
    let pki = make_pki(&["cancel.test"], 2025, 2030);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_cfg = Arc::clone(&pki.server_cfg);
    let stop = Arc::new(AtomicBool::new(false));
    let srv_stop = Arc::clone(&stop);
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_srv = Arc::clone(&cancel);

    let srv = thread::spawn(move || {
        if let Some(stream) = accept_with_timeout(&listener) {
            let conn = ServerConnection::new(srv_cfg).unwrap();
            let mut tls = StreamOwned::new(conn, stream);
            let _ = read_http_request(&mut tls);
            cancel_srv.store(true, Ordering::Relaxed);
            while !srv_stop.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(20));
            }
        }
    });

    let cfg = Config {
        idle_timeout: NEVER,
        total_timeout: NEVER,
        resolver: Arc::new(StaticResolver { target: addr }),
        clock: Arc::new(FixedClock(1_798_646_400)),
        ..Config::default()
    }
    .with_root_store(pki.roots);
    let client = Client::new(cfg).unwrap();

    let t0 = Instant::now();
    let err = client
        .send(Request::get(format!("https://cancel.test:{}/", addr.port())).cancel(cancel))
        .err()
        .expect("cancelled request must fail");
    stop.store(true, Ordering::Relaxed);
    let _ = srv.join();

    assert!(matches!(err, Error::Cancelled), "got {err:?}");
    assert!(t0.elapsed() < PATIENCE);
}

#[test]
fn chunked_trailers_and_interim_1xx_preserve_keep_alive() {
    let pki = make_pki(&["framing.test"], 2025, 2030);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_cfg = Arc::clone(&pki.server_cfg);
    let accepts = Arc::new(AtomicUsize::new(0));
    let srv_accepts = Arc::clone(&accepts);

    let srv = thread::spawn(move || {
        if let Some(stream) = accept_with_timeout(&listener) {
            srv_accepts.fetch_add(1, Ordering::Relaxed);
            let conn = ServerConnection::new(srv_cfg).unwrap();
            let mut tls = StreamOwned::new(conn, stream);

            // Request 1: 100 Continue followed by chunked body with a trailer
            let _ = read_http_request(&mut tls).unwrap();
            tls.write_all(
                b"HTTP/1.1 100 Continue\r\n\r\n\
                  HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                  5\r\nhello\r\n0\r\nX-Trailer: done\r\n\r\n",
            )
            .unwrap();
            tls.flush().unwrap();

            // Request 2 on the same keep-alive socket
            let _ = read_http_request(&mut tls).unwrap();
            tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nnext")
                .unwrap();
            tls.flush().unwrap();
        }
    });

    let cfg = Config {
        resolver: Arc::new(StaticResolver { target: addr }),
        clock: Arc::new(FixedClock(1_798_646_400)),
        ..Config::default()
    }
    .with_root_store(pki.roots);
    let client = Client::new(cfg).unwrap();
    let url = format!("https://framing.test:{}/", addr.port());

    let r1 = client.send(Request::get(&url)).unwrap();
    assert_eq!(r1.status(), 200);
    assert_eq!(r1.into_bytes().unwrap(), b"hello");

    let r2 = client.send(Request::get(&url)).unwrap();
    assert_eq!(r2.status(), 200);
    assert_eq!(r2.into_bytes().unwrap(), b"next");
    assert_eq!(accepts.load(Ordering::Relaxed), 1);
    let _ = srv.join();
}

#[test]
fn pooled_post_and_timeout_are_not_retried_and_303_strips_body_headers() {
    let pki = make_pki(&["retry.test"], 2025, 2030);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_cfg = Arc::clone(&pki.server_cfg);
    let accepts = Arc::new(AtomicUsize::new(0));
    let srv_accepts = Arc::clone(&accepts);
    let saw_bad_get_headers = Arc::new(AtomicBool::new(false));
    let srv_bad_hdr = Arc::clone(&saw_bad_get_headers);
    let port = addr.port();

    let srv = thread::spawn(move || {
        // Conn 1: serve GET (primes pool), then close before replying to POST -> POST must not redial
        if let Some(stream) = accept_with_timeout(&listener) {
            srv_accepts.fetch_add(1, Ordering::Relaxed);
            let conn = ServerConnection::new(Arc::clone(&srv_cfg)).unwrap();
            let mut tls = StreamOwned::new(conn, stream);
            let _ = read_http_request(&mut tls).unwrap();
            tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").unwrap();
            tls.flush().unwrap();
            let _ = read_http_request(&mut tls);
            // Drop socket without answering POST.
        }
        // Conn 2: 303 redirect from POST -> GET
        if let Some(stream) = accept_with_timeout(&listener) {
            srv_accepts.fetch_add(1, Ordering::Relaxed);
            let conn = ServerConnection::new(Arc::clone(&srv_cfg)).unwrap();
            let mut tls = StreamOwned::new(conn, stream);
            let _ = read_http_request(&mut tls).unwrap();
            let mut req_body = [0u8; 2];
            let _ = tls.read_exact(&mut req_body);
            let resp = format!(
                "HTTP/1.1 303 See Other\r\nLocation: https://retry.test:{port}/after\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            tls.write_all(resp.as_bytes()).unwrap();
            tls.flush().unwrap();
        }
        // Conn 3: final GET after 303 must not carry Content-Type or Content-Length
        if let Some(stream) = accept_with_timeout(&listener) {
            srv_accepts.fetch_add(1, Ordering::Relaxed);
            let conn = ServerConnection::new(srv_cfg).unwrap();
            let mut tls = StreamOwned::new(conn, stream);
            let req = read_http_request(&mut tls).unwrap();
            let lower = req.to_ascii_lowercase();
            if !req.starts_with("GET /after ")
                || lower.contains("content-type:")
                || lower.contains("content-length:")
            {
                srv_bad_hdr.store(true, Ordering::Relaxed);
            }
            tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndone")
                .unwrap();
            tls.flush().unwrap();
        }
    });

    let cfg = Config {
        redirect_policy: RedirectPolicy::AllowHosts(Vec::new()),
        resolver: Arc::new(StaticResolver { target: addr }),
        clock: Arc::new(FixedClock(1_798_646_400)),
        ..Config::default()
    }
    .with_root_store(pki.roots);
    let client = Client::new(cfg).unwrap();
    let url = format!("https://retry.test:{port}/submit");

    // Prime pool with GET
    assert_eq!(client.send(Request::get(&url)).unwrap().into_bytes().unwrap(), b"ok");
    // POST on closed pooled connection must fail rather than retrying
    let err = client.send(Request::new(Method::Post, &url).body(b"hi".to_vec())).err().unwrap();
    assert!(matches!(err, Error::Io(_)), "got {err:?}");
    assert_eq!(accepts.load(Ordering::Relaxed), 1, "POST must not silently redial");

    // 303 See Other from POST -> GET strips Content-Type and Content-Length
    let r = client
        .send(
            Request::new(Method::Post, &url)
                .header("Content-Type", "application/json")
                .body(b"{}".to_vec()),
        )
        .unwrap();
    assert_eq!(r.into_bytes().unwrap(), b"done");
    assert!(!saw_bad_get_headers.load(Ordering::Relaxed), "303 leaked body headers onto GET");
    let _ = srv.join();
}

#[test]
fn pooled_timeout_is_not_retried_and_evicts_host() {
    let pki = make_pki(&["pooltimeout.test"], 2025, 2030);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_cfg = Arc::clone(&pki.server_cfg);
    let accepts = Arc::new(AtomicUsize::new(0));
    let srv_accepts = Arc::clone(&accepts);
    let stop = Arc::new(AtomicBool::new(false));
    let srv_stop = Arc::clone(&stop);

    let srv = thread::spawn(move || {
        if let Some(stream) = accept_with_timeout(&listener) {
            srv_accepts.fetch_add(1, Ordering::Relaxed);
            let conn = ServerConnection::new(srv_cfg).unwrap();
            let mut tls = StreamOwned::new(conn, stream);
            // 1st request succeeds and primes pool
            let _ = read_http_request(&mut tls).unwrap();
            tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").unwrap();
            tls.flush().unwrap();
            // 2nd request stalls past idle_timeout -> must NOT redial
            let _ = read_http_request(&mut tls);
            while !srv_stop.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(20));
            }
        }
    });

    let cfg = Config {
        idle_timeout: Duration::from_secs(1),
        total_timeout: NEVER,
        resolver: Arc::new(StaticResolver { target: addr }),
        clock: Arc::new(FixedClock(1_798_646_400)),
        ..Config::default()
    }
    .with_root_store(pki.roots);
    let client = Client::new(cfg).unwrap();
    let url = format!("https://pooltimeout.test:{}/", addr.port());

    assert_eq!(client.send(Request::get(&url)).unwrap().into_bytes().unwrap(), b"ok");
    let err = client.send(Request::get(&url)).err().expect("stalled pooled GET must time out");
    stop.store(true, Ordering::Relaxed);
    let _ = srv.join();

    assert!(
        matches!(err, Error::Io(ref e) if e.kind() == io::ErrorKind::TimedOut),
        "expected TimedOut, got {err:?}"
    );
    assert_eq!(accepts.load(Ordering::Relaxed), 1, "timed-out pooled GET must not silently redial");
}

#[test]
fn non_ascii_in_url_and_redirect_location_never_panics() {
    let pki = make_pki(&["utf8.test"], 2025, 2030);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_cfg = Arc::clone(&pki.server_cfg);

    let srv = thread::spawn(move || {
        for _ in 0..3 {
            if let Some(stream) = accept_with_timeout(&listener) {
                let conn = ServerConnection::new(Arc::clone(&srv_cfg)).unwrap();
                let mut tls = StreamOwned::new(conn, stream);
                let req = read_http_request(&mut tls).unwrap();
                let resp = if req.starts_with("GET /start ") {
                    "HTTP/1.1 302 Found\r\nLocation: /Medien\u{00fc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                };
                let _ = tls.write_all(resp.as_bytes());
                let _ = tls.flush();
            }
        }
    });

    // Direct non-ASCII URL with multibyte char crossing byte 8 must not panic.
    assert!(matches!(nac_http::Url::parse("/Medien\u{00fc}"), Err(Error::InvalidUrl(_))));
    assert!(matches!(nac_http::Url::parse("htt\u{00fc}://x"), Err(Error::InvalidUrl(_))));

    // Redirect with Location: /Medienü under Deny must return RedirectBlocked (never panic).
    let cfg_deny = Config {
        redirect_policy: RedirectPolicy::Deny,
        resolver: Arc::new(StaticResolver { target: addr }),
        clock: Arc::new(FixedClock(1_798_646_400)),
        ..Config::default()
    }
    .with_root_store(pki.roots.clone());
    let err = Client::new(cfg_deny)
        .unwrap()
        .send(Request::get(format!("https://utf8.test:{}/start", addr.port())))
        .err()
        .unwrap();
    assert!(matches!(err, Error::RedirectBlocked { .. }), "got {err:?}");

    // Same redirect under AllowAnyHttps follows cleanly.
    let cfg_allow = Config {
        redirect_policy: RedirectPolicy::AllowAnyHttps,
        resolver: Arc::new(StaticResolver { target: addr }),
        clock: Arc::new(FixedClock(1_798_646_400)),
        ..Config::default()
    }
    .with_root_store(pki.roots);
    let resp = Client::new(cfg_allow)
        .unwrap()
        .send(Request::get(format!("https://utf8.test:{}/start", addr.port())))
        .unwrap();
    assert_eq!(resp.into_bytes().unwrap(), b"ok");
    let _ = srv.join();
}

#[test]
fn slow_drip_one_byte_at_a_time_hits_deadline_in_handshake_and_body() {
    // 1. Slow-drip 1 byte at a time during TLS handshake
    let pki = make_pki(&["drip.test"], 2025, 2030);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let srv_stop = Arc::clone(&stop);

    let srv_hs = thread::spawn(move || {
        if let Some(mut stream) = accept_with_timeout(&listener) {
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf);
            // Drip a TLS record header 1 byte every 35 ms -> must hit connect/total deadline.
            let fake_tls = [0x16u8, 0x03, 0x03, 0x00, 0x40, 0x02, 0x00, 0x00, 0x3c];
            for &b in fake_tls.iter().cycle() {
                if srv_stop.load(Ordering::Relaxed) || stream.write_all(&[b]).is_err() {
                    break;
                }
                let _ = stream.flush();
                thread::sleep(Duration::from_millis(35));
            }
        }
    });

    let cfg_hs = Config {
        connect_timeout: Duration::from_millis(250),
        idle_timeout: NEVER,
        total_timeout: Duration::from_millis(300),
        resolver: Arc::new(StaticResolver { target: addr }),
        clock: Arc::new(FixedClock(1_798_646_400)),
        ..Config::default()
    }
    .with_root_store(pki.roots.clone());
    let t0 = Instant::now();
    let err = Client::new(cfg_hs)
        .unwrap()
        .send(Request::get(format!("https://drip.test:{}/", addr.port())))
        .err()
        .expect("slow-drip handshake must time out");
    stop.store(true, Ordering::Relaxed);
    let _ = srv_hs.join();
    assert!(matches!(err, Error::ConnectTimeout { .. }), "got {err:?}");
    assert!(t0.elapsed() < PATIENCE);

    // 2. Slow-drip 1 byte at a time during response body -> must hit total_timeout
    let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let srv_cfg = Arc::clone(&pki.server_cfg);
    let stop2 = Arc::new(AtomicBool::new(false));
    let srv_stop2 = Arc::clone(&stop2);

    let srv_body = thread::spawn(move || {
        if let Some(stream) = accept_with_timeout(&listener2) {
            let conn = ServerConnection::new(srv_cfg).unwrap();
            let mut tls = StreamOwned::new(conn, stream);
            let _ = read_http_request(&mut tls);
            let _ = tls
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\nConnection: close\r\n\r\n");
            let _ = tls.flush();
            for _ in 0..500 {
                if srv_stop2.load(Ordering::Relaxed) || tls.write_all(b"x").is_err() {
                    break;
                }
                let _ = tls.flush();
                thread::sleep(Duration::from_millis(25));
            }
        }
    });

    let cfg_body = Config {
        idle_timeout: NEVER,
        // Connecting has to fit in, too.
        total_timeout: Duration::from_secs(3),
        resolver: Arc::new(StaticResolver { target: addr2 }),
        clock: Arc::new(FixedClock(1_798_646_400)),
        ..Config::default()
    }
    .with_root_store(pki.roots);
    let t1 = Instant::now();
    let resp = Client::new(cfg_body)
        .unwrap()
        .send(Request::get(format!("https://drip.test:{}/", addr2.port())))
        .unwrap();
    let err = resp.into_bytes().expect_err("slow-drip body must hit total_timeout");
    stop2.store(true, Ordering::Relaxed);
    let _ = srv_body.join();
    assert!(
        matches!(err, Error::Io(ref e) if e.kind() == io::ErrorKind::TimedOut),
        "expected TimedOut, got {err:?}"
    );
    assert!(t1.elapsed() < PATIENCE);
}

#[test]
fn pool_health_check_drops_dirty_socket_before_post_and_body_error_is_sticky() {
    let pki = make_pki(&["health.test"], 2025, 2030);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_cfg = Arc::clone(&pki.server_cfg);
    let accepts = Arc::new(AtomicUsize::new(0));
    let srv_accepts = Arc::clone(&accepts);

    let srv = thread::spawn(move || {
        // Conn 1: serve GET, then push unsolicited bytes onto idle socket -> pool peek drops it!
        if let Some(stream) = accept_with_timeout(&listener) {
            srv_accepts.fetch_add(1, Ordering::Relaxed);
            let conn = ServerConnection::new(Arc::clone(&srv_cfg)).unwrap();
            let mut tls = StreamOwned::new(conn, stream);
            let _ = read_http_request(&mut tls).unwrap();
            tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").unwrap();
            tls.flush().unwrap();
            thread::sleep(Duration::from_millis(20));
            let _ = tls.write_all(b"GARBAGE");
            let _ = tls.flush();
            thread::sleep(Duration::from_millis(100));
        }
        // Conn 2: fresh connection serves POST cleanly, with truncated body for sticky-error test.
        if let Some(stream) = accept_with_timeout(&listener) {
            srv_accepts.fetch_add(1, Ordering::Relaxed);
            let conn = ServerConnection::new(srv_cfg).unwrap();
            let mut tls = StreamOwned::new(conn, stream);
            let _ = read_http_request(&mut tls).unwrap();
            let mut req_body = [0u8; 2];
            let _ = tls.read_exact(&mut req_body);
            tls.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\nConnection: close\r\n\r\npart",
            )
            .unwrap();
            tls.flush().unwrap();
        }
    });

    let cfg = Config {
        resolver: Arc::new(StaticResolver { target: addr }),
        clock: Arc::new(FixedClock(1_798_646_400)),
        ..Config::default()
    }
    .with_root_store(pki.roots);
    let client = Client::new(cfg).unwrap();
    let url = format!("https://health.test:{}/", addr.port());

    assert_eq!(client.send(Request::get(&url)).unwrap().into_bytes().unwrap(), b"ok");
    thread::sleep(Duration::from_millis(50));

    // POST must see unhealthy pooled socket via non-blocking peek, drop it, and dial Conn 2.
    let mut resp = client.send(Request::new(Method::Post, &url).body(b"go".to_vec())).unwrap();
    assert_eq!(accepts.load(Ordering::Relaxed), 2);
    let mut buf = [0u8; 32];
    let n1 = resp.read(&mut buf).unwrap();
    assert_eq!(&buf[..n1], b"part");
    // Next read hits truncated EOF -> error; any further read MUST remain Err (never Ok(0)).
    assert!(resp.read(&mut buf).is_err());
    assert!(resp.read(&mut buf).is_err(), "reading after error must stay failed");
    let _ = srv.join();
}

#[test]
fn wrong_hostname_and_unknown_ca_fail_with_tls_error() {
    let pki = make_pki(&["real.test"], 2025, 2030);
    let other_pki = make_pki(&["real.test"], 2025, 2030);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_cfg = Arc::clone(&pki.server_cfg);

    let srv = thread::spawn(move || {
        for _ in 0..2 {
            if let Some(stream) = accept_with_timeout(&listener) {
                let conn = ServerConnection::new(Arc::clone(&srv_cfg)).unwrap();
                let mut tls = StreamOwned::new(conn, stream);
                let _ = read_http_request(&mut tls);
            }
        }
    });

    // 1. Wrong hostname against trusted CA
    let cfg_wrong_host = Config {
        resolver: Arc::new(StaticResolver { target: addr }),
        clock: Arc::new(FixedClock(1_798_646_400)),
        ..Config::default()
    }
    .with_root_store(pki.roots);
    let err = Client::new(cfg_wrong_host)
        .unwrap()
        .send(Request::get(format!("https://wrong.test:{}/", addr.port())))
        .err()
        .unwrap();
    assert!(matches!(err, Error::Tls(_)), "expected TLS hostname error, got {err:?}");

    // 2. Right hostname against unknown CA
    let cfg_unknown_ca = Config {
        resolver: Arc::new(StaticResolver { target: addr }),
        clock: Arc::new(FixedClock(1_798_646_400)),
        ..Config::default()
    }
    .with_root_store(other_pki.roots);
    let err = Client::new(cfg_unknown_ca)
        .unwrap()
        .send(Request::get(format!("https://real.test:{}/", addr.port())))
        .err()
        .unwrap();
    assert!(matches!(err, Error::Tls(_)), "expected TLS unknown-CA error, got {err:?}");
    let _ = srv.join();
}

#[test]
fn malformed_wire_headers_bad_chunk_size_and_too_many_redirects_fail() {
    let pki = make_pki(&["badwire.test"], 2025, 2030);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_cfg = Arc::clone(&pki.server_cfg);
    let port = addr.port();

    let srv = thread::spawn(move || {
        // 1. Unterminated headers (> 64 KiB)
        if let Some(stream) = accept_with_timeout(&listener) {
            let conn = ServerConnection::new(Arc::clone(&srv_cfg)).unwrap();
            let mut tls = StreamOwned::new(conn, stream);
            let _ = read_http_request(&mut tls);
            let _ = tls.write_all(b"HTTP/1.1 200 OK\r\nX-Pad: ");
            let pad = vec![b'a'; 70 * 1024];
            let _ = tls.write_all(&pad);
            let _ = tls.flush();
        }
        // 2. Signed "+5" Content-Length rejected
        if let Some(stream) = accept_with_timeout(&listener) {
            let conn = ServerConnection::new(Arc::clone(&srv_cfg)).unwrap();
            let mut tls = StreamOwned::new(conn, stream);
            let _ = read_http_request(&mut tls);
            let _ = tls.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: +5\r\nConnection: close\r\n\r\nhello",
            );
            let _ = tls.flush();
        }
        // 3. Bad chunk size
        if let Some(stream) = accept_with_timeout(&listener) {
            let conn = ServerConnection::new(Arc::clone(&srv_cfg)).unwrap();
            let mut tls = StreamOwned::new(conn, stream);
            let _ = read_http_request(&mut tls);
            let _ = tls.write_all(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\nZZZZ\r\n",
            );
            let _ = tls.flush();
        }
        // 4. Redirect loop (6 hops > MAX_REDIRECTS = 5)
        for _ in 0..6 {
            if let Some(stream) = accept_with_timeout(&listener) {
                let conn = ServerConnection::new(Arc::clone(&srv_cfg)).unwrap();
                let mut tls = StreamOwned::new(conn, stream);
                let _ = read_http_request(&mut tls);
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: https://badwire.test:{port}/loop\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = tls.write_all(resp.as_bytes());
                let _ = tls.flush();
            }
        }
    });

    let cfg = Config {
        redirect_policy: RedirectPolicy::AllowAnyHttps,
        resolver: Arc::new(StaticResolver { target: addr }),
        clock: Arc::new(FixedClock(1_798_646_400)),
        ..Config::default()
    }
    .with_root_store(pki.roots);
    let client = Client::new(cfg).unwrap();
    let url = format!("https://badwire.test:{port}/");

    assert!(matches!(client.send(Request::get(&url)), Err(Error::Protocol(_))));
    assert!(matches!(client.send(Request::get(&url)), Err(Error::Protocol(_))));
    let bad_chunk_resp = client.send(Request::get(&url)).unwrap();
    assert!(matches!(bad_chunk_resp.into_bytes(), Err(Error::Protocol(_))));
    assert!(matches!(client.send(Request::get(&url)), Err(Error::TooManyRedirects { .. })));
    let _ = srv.join();
}

#[test]
fn cancellation_aborts_streaming_body_and_debug_redacts_headers() {
    let req = Request::get("https://example.test/").header("X-Plex-Token", "super-secret-value");
    let dbg = format!("{req:?}");
    assert!(!dbg.contains("super-secret-value"), "Debug leaked header value: {dbg}");
    assert!(dbg.contains("X-Plex-Token"));

    let pki = make_pki(&["cancelbody.test"], 2025, 2030);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_cfg = Arc::clone(&pki.server_cfg);
    let stop = Arc::new(AtomicBool::new(false));
    let srv_stop = Arc::clone(&stop);

    let srv = thread::spawn(move || {
        if let Some(stream) = accept_with_timeout(&listener) {
            let conn = ServerConnection::new(srv_cfg).unwrap();
            let mut tls = StreamOwned::new(conn, stream);
            let _ = read_http_request(&mut tls);
            let _ = tls.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\nConnection: close\r\n\r\nfirst",
            );
            let _ = tls.flush();
            while !srv_stop.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(20));
            }
        }
    });

    let cfg = Config {
        idle_timeout: NEVER,
        total_timeout: NEVER,
        resolver: Arc::new(StaticResolver { target: addr }),
        clock: Arc::new(FixedClock(1_798_646_400)),
        ..Config::default()
    }
    .with_root_store(pki.roots);
    let client = Client::new(cfg).unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let resp = client
        .send(
            Request::get(format!("https://cancelbody.test:{}/", addr.port()))
                .cancel(Arc::clone(&cancel)),
        )
        .unwrap();
    let trigger_flag = Arc::clone(&cancel);
    let t0 = Instant::now();
    let trigger = thread::spawn(move || {
        thread::sleep(Duration::from_millis(80));
        trigger_flag.store(true, Ordering::Relaxed);
    });
    let err = resp.into_bytes().expect_err("cancelled body read must fail");
    stop.store(true, Ordering::Relaxed);
    let _ = trigger.join();
    let _ = srv.join();
    assert!(matches!(err, Error::Cancelled), "got {err:?}");
    assert!(t0.elapsed() < PATIENCE);
}

#[test]
fn leftover_plaintext_inside_rustls_is_evicted_before_reuse() {
    let pki = make_pki(&["leftover.test"], 2025, 2030);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_cfg = Arc::clone(&pki.server_cfg);
    let accepts = Arc::new(AtomicUsize::new(0));
    let srv_accepts = Arc::clone(&accepts);

    let srv = thread::spawn(move || {
        // Conn 1: sends 3000-byte Content-Length body PLUS 100 extra bytes in the SAME TLS write.
        if let Some(stream) = accept_with_timeout(&listener) {
            srv_accepts.fetch_add(1, Ordering::Relaxed);
            let conn = ServerConnection::new(Arc::clone(&srv_cfg)).unwrap();
            let mut tls = StreamOwned::new(conn, stream);
            let _ = read_http_request(&mut tls).unwrap();
            let mut payload = Vec::with_capacity(3200);
            payload.extend_from_slice(
                b"HTTP/1.1 200 OK\r\nContent-Length: 3000\r\nConnection: keep-alive\r\n\r\n",
            );
            payload.extend(std::iter::repeat_n(b'A', 3000));
            payload.extend(std::iter::repeat_n(b'Z', 100));
            tls.write_all(&payload).unwrap();
            tls.flush().unwrap();
            thread::sleep(Duration::from_millis(150));
        }
        // Conn 2: fresh connection serves the clean second answer.
        if let Some(stream) = accept_with_timeout(&listener) {
            srv_accepts.fetch_add(1, Ordering::Relaxed);
            let conn = ServerConnection::new(srv_cfg).unwrap();
            let mut tls = StreamOwned::new(conn, stream);
            let _ = read_http_request(&mut tls).unwrap();
            tls.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nclean",
            )
            .unwrap();
            tls.flush().unwrap();
        }
    });

    let cfg = Config {
        resolver: Arc::new(StaticResolver { target: addr }),
        clock: Arc::new(FixedClock(1_798_646_400)),
        ..Config::default()
    }
    .with_root_store(pki.roots);
    let client = Client::new(cfg).unwrap();
    let url = format!("https://leftover.test:{}/", addr.port());

    let b1 = client.send(Request::get(&url)).unwrap().into_bytes().unwrap();
    assert_eq!(b1.len(), 3000);
    assert!(b1.iter().all(|&b| b == b'A'));

    let b2 = client.send(Request::get(&url)).unwrap().into_bytes().unwrap();
    assert_eq!(b2, b"clean");
    assert_eq!(accepts.load(Ordering::Relaxed), 2, "dirty TLS conn must not be reused");
    let _ = srv.join();
}

#[test]
fn empty_chunk_line_extension_only_chunk_and_colonless_trailer_fail() {
    let pki = make_pki(&["chunkstrict.test"], 2025, 2030);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_cfg = Arc::clone(&pki.server_cfg);

    let srv = thread::spawn(move || {
        let cases: [&[u8]; 3] = [
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n;x\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n0\r\nnot-a-header\r\n\r\n",
        ];
        for body in cases {
            if let Some(stream) = accept_with_timeout(&listener) {
                let conn = ServerConnection::new(Arc::clone(&srv_cfg)).unwrap();
                let mut tls = StreamOwned::new(conn, stream);
                let _ = read_http_request(&mut tls);
                let _ = tls.write_all(body);
                let _ = tls.flush();
            }
        }
    });

    let cfg = Config {
        resolver: Arc::new(StaticResolver { target: addr }),
        clock: Arc::new(FixedClock(1_798_646_400)),
        ..Config::default()
    }
    .with_root_store(pki.roots);
    let client = Client::new(cfg).unwrap();
    let url = format!("https://chunkstrict.test:{}/", addr.port());

    for case in ["empty-line", "extension-only", "colonless-trailer"] {
        let resp = client.send(Request::get(&url)).unwrap();
        let err = resp.into_bytes().expect_err(case);
        assert!(matches!(err, Error::Protocol(_)), "{case}: got {err:?}");
    }
    let _ = srv.join();
}

#[test]
fn duration_max_bodyless_post_query_redaction_cross_origin_body_and_non_utf8_header() {
    let req = Request::get("https://plex.test/library?X-Plex-Token=secret-query-tok")
        .header("Authorization", "Bearer secret-hdr");
    let dbg = format!("{req:?}");
    assert!(!dbg.contains("secret-query-tok"), "Debug leaked query token: {dbg}");
    assert!(!dbg.contains("secret-hdr"), "Debug leaked header token: {dbg}");
    assert!(dbg.contains("?<redacted>"));

    let pki = make_pki(&["misc.test", "other.test"], 2025, 2030);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_cfg = Arc::clone(&pki.server_cfg);
    let saw_cl0 = Arc::new(AtomicBool::new(false));
    let srv_cl0 = Arc::clone(&saw_cl0);
    let port = addr.port();

    let srv = thread::spawn(move || {
        // 1. Bodyless POST -> must include Content-Length: 0; response carries non-UTF-8 header.
        if let Some(stream) = accept_with_timeout(&listener) {
            let conn = ServerConnection::new(Arc::clone(&srv_cfg)).unwrap();
            let mut tls = StreamOwned::new(conn, stream);
            let req = read_http_request(&mut tls).unwrap();
            if req.to_ascii_lowercase().contains("content-length: 0\r\n") {
                srv_cl0.store(true, Ordering::Relaxed);
            }
            let resp = b"HTTP/1.1 200 OK\r\nX-Binary: \xff\xfe\r\nX-Ok: yes\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
            tls.write_all(resp).unwrap();
            tls.flush().unwrap();
        }
        // 2. 307 redirect to another origin with a POST body -> must be blocked.
        if let Some(stream) = accept_with_timeout(&listener) {
            let conn = ServerConnection::new(srv_cfg).unwrap();
            let mut tls = StreamOwned::new(conn, stream);
            let _ = read_http_request(&mut tls).unwrap();
            let mut b = [0u8; 4];
            let _ = tls.read_exact(&mut b);
            let resp = format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: https://other.test:{port}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            tls.write_all(resp.as_bytes()).unwrap();
            tls.flush().unwrap();
        }
    });

    let cfg = Config {
        redirect_policy: RedirectPolicy::AllowAnyHttps,
        idle_timeout: Duration::MAX,
        total_timeout: Duration::MAX,
        resolver: Arc::new(StaticResolver { target: addr }),
        clock: Arc::new(FixedClock(1_798_646_400)),
        ..Config::default()
    }
    .with_root_store(pki.roots);
    let client = Client::new(cfg).unwrap();
    let url = format!("https://misc.test:{port}/");

    let resp = client.send(Request::new(Method::Post, &url)).unwrap();
    assert!(saw_cl0.load(Ordering::Relaxed), "bodyless POST must send Content-Length: 0");
    assert_eq!(resp.header("X-Ok"), Some("yes"));
    assert_eq!(resp.header("X-Binary"), None);
    assert_eq!(resp.header_bytes("X-Binary"), Some(&[0xff, 0xfe][..]));
    assert_eq!(resp.into_bytes().unwrap(), b"ok");

    let err = client
        .send(Request::new(Method::Post, &url).body(b"data".to_vec()))
        .err()
        .expect("cross-origin body resend must be blocked");
    assert!(matches!(err, Error::RedirectBlocked { .. }), "got {err:?}");
    let _ = srv.join();
}
