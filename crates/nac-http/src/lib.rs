//! Minimal blocking HTTPS/1.1 keep-alive client over `rustls` + `ring` + bundled `webpki-roots`.
//!
//! Designed for worker threads on the head unit:
//! - Every phase (DNS, TCP connect, first-use OS RNG readiness on Linux 3.10, TLS handshake, idle
//!   read/write, and total request) is bounded by a monotonic deadline and supports cooperative
//!   cancellation via [`AtomicBool`], enforced below `rustls` on every socket read and write.
//! - Uses `webpki-roots` compiled into the binary (no external CA files on disk) and fails with
//!   [`Error::ClockNotSet`] if the unit's wall clock has not been synchronized yet, never
//!   weakening certificate verification.
//! - Enforces a hard response-size cap while streaming and blocks cross-host redirects unless
//!   explicitly permitted by [`RedirectPolicy`].

mod dns;
mod pool;
mod tls;
mod url;
mod wire;

use std::fmt;
use std::io::{self, Read};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use thiserror::Error;

pub use dns::{Resolver, SystemResolver};
pub use tls::{Clock, MIN_VALID_UNIX_SECS, SystemClock};
pub use url::Url;
pub use wire::Method;

use dns::{BoundedRunErr, MAX_CONCURRENT_WORKERS, run_bounded};
use pool::{BoundedSocket, Pool, TlsStream, deadline_after};
use wire::{BodyFraming, BodyReader, map_io_error, read_response_head, write_request};

/// Default maximum redirect hops when redirects are allowed.
const MAX_REDIRECTS: usize = 5;
/// Default DNS resolution timeout.
const DEFAULT_DNS_TIMEOUT: Duration = Duration::from_secs(5);
/// Default TCP connect + TLS handshake timeout.
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Default idle read/write timeout per I/O operation.
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(15);
/// Default overall request deadline (60 s — suitable for API calls and media segments; callers
/// downloading large payloads such as a 32 MiB update over mobile data should set a larger
/// [`Config::total_timeout`] or [`Request::total_timeout`]).
const DEFAULT_TOTAL_TIMEOUT: Duration = Duration::from_secs(60);
/// Default maximum response body size (4 MiB).
const DEFAULT_MAX_BODY_BYTES: u64 = 4 * 1024 * 1024;

static ACTIVE_CONNECTS: AtomicUsize = AtomicUsize::new(0);
static ACTIVE_RNG_INIT: AtomicUsize = AtomicUsize::new(0);
static RNG_READY: AtomicBool = AtomicBool::new(false);

/// All errors returned by [`Client::send`] and [`Response::into_bytes`].
#[derive(Debug, Error)]
pub enum Error {
    #[error("invalid URL: {0}")]
    InvalidUrl(&'static str),
    #[error("unit wall clock is not synchronized (unix time {unix_secs})")]
    ClockNotSet { unix_secs: u64 },
    #[error("DNS lookup for {host} timed out")]
    DnsTimeout { host: String },
    #[error("DNS lookup for {host} failed: {message}")]
    DnsFailed { host: String, message: String },
    #[error("connect to {host}:{port} timed out")]
    ConnectTimeout { host: String, port: u16 },
    #[error("TLS error: {0}")]
    Tls(String),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("HTTP protocol error: {0}")]
    Protocol(&'static str),
    #[error("response body exceeds limit of {limit} bytes")]
    ResponseTooLarge { limit: u64 },
    #[error("redirect to host {host} is not allowed")]
    RedirectBlocked { host: String },
    #[error("exceeded maximum redirect limit ({limit})")]
    TooManyRedirects { limit: usize },
    #[error("request cancelled")]
    Cancelled,
}

/// Controls whether HTTP redirects (`301`, `302`, `303`, `307`, `308`) are followed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum RedirectPolicy {
    /// Reject all redirects with [`Error::RedirectBlocked`].
    #[default]
    Deny,
    /// Follow HTTPS redirects only to the original request host or one of the listed hosts
    /// (ASCII case-insensitive).
    AllowHosts(Vec<String>),
    /// Follow redirects to any HTTPS host (intended for downloads compared with a checksum, whose CDN
    /// host may change).
    AllowAnyHttps,
}

/// Configuration for a [`Client`].
#[derive(Clone, Debug)]
pub struct Config {
    pub dns_timeout: Duration,
    pub connect_timeout: Duration,
    pub idle_timeout: Duration,
    /// Overall request deadline. Defaults to 60 s, which is too short for large downloads (such as
    /// a 32 MiB update over a slow mobile connection); override this per client or per request for
    /// bulk downloads.
    pub total_timeout: Duration,
    pub max_body_bytes: u64,
    pub redirect_policy: RedirectPolicy,
    pub resolver: Arc<dyn Resolver>,
    pub clock: Arc<dyn Clock>,
    /// Custom TLS root store for tests; `None` uses the compiled-in `webpki-roots`.
    pub root_store: Option<RootCertStore>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            dns_timeout: DEFAULT_DNS_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            total_timeout: DEFAULT_TOTAL_TIMEOUT,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            redirect_policy: RedirectPolicy::Deny,
            resolver: Arc::new(SystemResolver),
            clock: Arc::new(SystemClock),
            root_store: None,
        }
    }
}

impl Config {
    /// Replaces the compiled-in `webpki-roots` with `store` (intended for local test CAs).
    pub fn with_root_store(mut self, store: RootCertStore) -> Self {
        self.root_store = Some(store);
        self
    }

    /// Replaces the compiled-in `webpki-roots` with a single DER-encoded CA certificate (intended
    /// for local test CAs).
    pub fn with_der_root_cert(mut self, cert_der: Vec<u8>) -> Result<Self, Error> {
        let mut store = RootCertStore::empty();
        store
            .add(rustls::pki_types::CertificateDer::from(cert_der))
            .map_err(|err| Error::Tls(err.to_string()))?;
        self.root_store = Some(store);
        Ok(self)
    }
}

/// Outgoing HTTPS/1.1 request.
///
/// [`fmt::Debug`] redacts all header values and the URL query string so tokens and credentials
/// never appear in logs.
pub struct Request {
    pub method: Method,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub max_body_bytes: Option<u64>,
    pub total_timeout: Option<Duration>,
    pub cancel: Option<Arc<AtomicBool>>,
}

impl fmt::Debug for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers: Vec<(&str, &str)> =
            self.headers.iter().map(|(k, _)| (k.as_str(), "<redacted>")).collect();
        let safe_url = match self.url.split_once('?') {
            Some((base, _)) => format!("{base}?<redacted>"),
            None => self.url.clone(),
        };
        f.debug_struct("Request")
            .field("method", &self.method)
            .field("url", &safe_url)
            .field("headers", &redacted_headers)
            .field("body_len", &self.body.as_ref().map(Vec::len))
            .field("max_body_bytes", &self.max_body_bytes)
            .field("total_timeout", &self.total_timeout)
            .finish()
    }
}

impl Request {
    /// Creates a request with `method` and `url`.
    pub fn new(method: Method, url: impl Into<String>) -> Self {
        Self {
            method,
            url: url.into(),
            headers: Vec::new(),
            body: None,
            max_body_bytes: None,
            total_timeout: None,
            cancel: None,
        }
    }

    /// Shorthand for `Request::new(Method::Get, url)`.
    pub fn get(url: impl Into<String>) -> Self {
        Self::new(Method::Get, url)
    }

    /// Appends a request header.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Sets the request body payload.
    pub fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = Some(body.into());
        self
    }

    /// Overrides the client's response-body byte limit for this request.
    pub fn max_body_bytes(mut self, limit: u64) -> Self {
        self.max_body_bytes = Some(limit);
        self
    }

    /// Overrides the client's overall request deadline for this request.
    pub fn total_timeout(mut self, timeout: Duration) -> Self {
        self.total_timeout = Some(timeout);
        self
    }

    /// Attaches a cooperative cancellation flag checked before and during network I/O.
    pub fn cancel(mut self, flag: Arc<AtomicBool>) -> Self {
        self.cancel = Some(flag);
        self
    }
}

/// Streaming HTTPS response returned by [`Client::send`].
pub struct Response {
    status: u16,
    headers: Vec<(String, Vec<u8>)>,
    body: BodyReader,
}

impl Response {
    /// HTTP status code (e.g. `200`, `401`, `404`).
    pub fn status(&self) -> u16 {
        self.status
    }

    /// All response headers in wire order with raw value bytes.
    pub fn headers(&self) -> &[(String, Vec<u8>)] {
        &self.headers
    }

    /// Returns the first raw value bytes for `name` (ASCII case-insensitive).
    pub fn header_bytes(&self, name: &str) -> Option<&[u8]> {
        find_header_bytes(&self.headers, name)
    }

    /// Returns the first UTF-8 value for `name` (ASCII case-insensitive), or `None` if absent or
    /// not valid UTF-8.
    pub fn header(&self, name: &str) -> Option<&str> {
        find_header_bytes(&self.headers, name).and_then(|v| std::str::from_utf8(v).ok())
    }

    /// Reads the entire response body into memory, enforcing the configured byte limit and
    /// deadlines. Returns the underlying transport to the keep-alive pool when complete.
    pub fn into_bytes(mut self) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            let n = self.body.read_checked(&mut chunk)?;
            if n == 0 {
                return Ok(out);
            }
            out.extend_from_slice(&chunk[..n]);
        }
    }
}

impl Read for Response {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.body.read(buf)
    }
}

/// Reusable blocking HTTPS/1.1 keep-alive client.
pub struct Client {
    cfg: Config,
    tls: Arc<ClientConfig>,
    pool: Arc<Pool>,
}

impl Client {
    /// Builds a new client from `cfg`.
    pub fn new(mut cfg: Config) -> Result<Self, Error> {
        let roots = cfg.root_store.take().unwrap_or_else(tls::default_root_store);
        let tls = tls::build_client_config(roots, Arc::clone(&cfg.clock))?;
        Ok(Self { cfg, tls, pool: Arc::new(Pool::new()) })
    }

    /// Sends `req`, following permitted HTTPS redirects and reusing idle keep-alive connections.
    pub fn send(&self, req: Request) -> Result<Response, Error> {
        let mut url = Url::parse(&req.url)?;
        let mut method = req.method;
        let mut headers = req.headers;
        let mut body = req.body;
        let max_body = req.max_body_bytes.unwrap_or(self.cfg.max_body_bytes);
        let deadline =
            deadline_after(Instant::now(), req.total_timeout.unwrap_or(self.cfg.total_timeout));
        let origin_host = url.host.clone();

        for hop in 0..=MAX_REDIRECTS {
            if req.cancel.as_deref().is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(Error::Cancelled);
            }
            tls::check_clock(self.cfg.clock.as_ref())?;

            let (stream, mut head) = self.send_once(
                method,
                &url,
                &headers,
                body.as_deref(),
                deadline,
                req.cancel.clone(),
            )?;

            if is_redirect(head.status) {
                let Some(loc_bytes) = find_header_bytes(&head.headers, "location") else {
                    return Err(Error::Protocol("redirect response missing Location header"));
                };
                let loc = std::str::from_utf8(loc_bytes)
                    .map_err(|_| Error::Protocol("redirect Location is not valid UTF-8"))?;
                if hop == MAX_REDIRECTS {
                    return Err(Error::TooManyRedirects { limit: MAX_REDIRECTS });
                }
                let next_url = url.resolve_redirect(loc)?;
                if !self.redirect_allowed(&origin_host, &next_url) {
                    return Err(Error::RedirectBlocked { host: next_url.host });
                }
                let same_origin = next_url.same_origin(&url);
                if head.status == 303 {
                    method = Method::Get;
                    body = None;
                    strip_body_headers(&mut headers);
                } else if !same_origin && body.is_some() {
                    // Never re-send a request body to another origin.
                    return Err(Error::RedirectBlocked { host: next_url.host });
                }
                if !same_origin {
                    keep_safe_cross_origin_headers(&mut headers);
                }
                drop(stream);
                url = next_url;
                continue;
            }

            if let BodyFraming::ContentLength(len) = head.framing
                && len > max_body
            {
                return Err(Error::ResponseTooLarge { limit: max_body });
            }

            let reader = BodyReader::new(
                stream,
                Arc::clone(&self.pool),
                url.origin_key(),
                &mut head,
                max_body,
            );
            return Ok(Response { status: head.status, headers: head.headers, body: reader });
        }

        Err(Error::TooManyRedirects { limit: MAX_REDIRECTS })
    }

    fn send_once(
        &self,
        method: Method,
        url: &Url,
        headers: &[(String, String)],
        body: Option<&[u8]>,
        deadline: Instant,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<(TlsStream, wire::ResponseHead), Error> {
        let res = self.send_once_inner(method, url, headers, body, deadline, cancel);
        if let Err(ref err) = res
            && is_timeout(err)
        {
            self.pool.evict_host(&url.host);
        }
        res
    }

    fn send_once_inner(
        &self,
        method: Method,
        url: &Url,
        headers: &[(String, String)],
        body: Option<&[u8]>,
        deadline: Instant,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<(TlsStream, wire::ResponseHead), Error> {
        let key = url.origin_key();

        // Try one healthy pooled keep-alive connection; redial once only for idempotent methods if
        // the peer closed or reset the socket concurrently (never on POST or timeout).
        if let Some(mut pooled) = self.pool.take(&key, Instant::now()) {
            pooled.get_mut().set_limits(deadline, self.cfg.idle_timeout, cancel.clone());
            let attempt = write_request(&mut pooled, method, url, headers, body)
                .and_then(|()| read_response_head(&mut pooled));
            match attempt {
                Ok(head) => return Ok((pooled, head)),
                Err(Error::Io(ref e)) if is_idempotent(method) && is_stale_conn_error(e) => {}
                Err(other) => return Err(other),
            }
        }

        let mut stream = self.connect(url, deadline, cancel.clone())?;
        stream.get_mut().set_limits(deadline, self.cfg.idle_timeout, cancel);
        write_request(&mut stream, method, url, headers, body)?;
        let head = read_response_head(&mut stream)?;
        Ok((stream, head))
    }

    fn connect(
        &self,
        url: &Url,
        deadline: Instant,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<TlsStream, Error> {
        // On Linux 3.10 (no getrandom(2)), `getrandom` polls `/dev/random` without a timeout on
        // first use; run that one-time initialization under the connect deadline and cancel flag.
        self.ensure_rng_ready(url, deadline, cancel.as_deref())?;

        let dns_deadline = deadline.min(deadline_after(Instant::now(), self.cfg.dns_timeout));
        let addrs = dns::resolve_with_timeout(
            &self.cfg.resolver,
            &url.host,
            url.port,
            dns_deadline,
            cancel.as_deref(),
        )?;

        let mut last_err: Option<io::Error> = None;
        let mut connected: Option<TcpStream> = None;
        for addr in addrs {
            let now = Instant::now();
            if now >= deadline {
                return Err(Error::ConnectTimeout { host: url.host.clone(), port: url.port });
            }
            let timeout = deadline.saturating_duration_since(now).min(self.cfg.connect_timeout);
            match connect_tcp_cancellable(addr, timeout, deadline, cancel.as_deref()) {
                Ok(stream) => {
                    let _ = stream.set_nodelay(true);
                    connected = Some(stream);
                    break;
                }
                Err(ConnectAttemptErr::Cancelled) => return Err(Error::Cancelled),
                Err(ConnectAttemptErr::TimedOut) => {
                    last_err = Some(io::Error::new(io::ErrorKind::TimedOut, "connect timed out"));
                }
                Err(ConnectAttemptErr::Io(err)) => last_err = Some(err),
            }
        }

        let tcp = match connected {
            Some(s) => s,
            None => match last_err {
                Some(e) if e.kind() == io::ErrorKind::TimedOut => {
                    return Err(Error::ConnectTimeout { host: url.host.clone(), port: url.port });
                }
                Some(e) => return Err(Error::Io(e)),
                None => {
                    return Err(Error::ConnectTimeout { host: url.host.clone(), port: url.port });
                }
            },
        };

        let sni = ServerName::try_from(url.host.clone())
            .map_err(|_| Error::InvalidUrl("host is not a valid TLS server name"))?;
        let conn = ClientConnection::new(Arc::clone(&self.tls), sni)
            .map_err(|e| Error::Tls(e.to_string()))?;
        let hs_deadline = deadline.min(deadline_after(Instant::now(), self.cfg.connect_timeout));
        let bounded = BoundedSocket::new(tcp, hs_deadline, self.cfg.connect_timeout, cancel);
        let mut tls_stream = StreamOwned::new(conn, bounded);

        // Drive the TLS handshake through `BoundedSocket` so slow-drip handshakes respect both
        // the connect/total deadline and cooperative cancellation on every single read/write.
        while tls_stream.conn.is_handshaking() {
            if let Err(err) = tls_stream.conn.complete_io(&mut tls_stream.sock) {
                return match map_io_error(err) {
                    Error::Io(ref e) if e.kind() == io::ErrorKind::TimedOut => {
                        Err(Error::ConnectTimeout { host: url.host.clone(), port: url.port })
                    }
                    other => Err(other),
                };
            }
        }

        Ok(tls_stream)
    }

    fn ensure_rng_ready(
        &self,
        url: &Url,
        deadline: Instant,
        cancel: Option<&AtomicBool>,
    ) -> Result<(), Error> {
        if RNG_READY.load(Ordering::Acquire) {
            return Ok(());
        }
        let tls = Arc::clone(&self.tls);
        let rng_deadline = deadline.min(deadline_after(Instant::now(), self.cfg.connect_timeout));
        match run_bounded(&ACTIVE_RNG_INIT, 1, "nac-http-rng", rng_deadline, cancel, move || {
            let mut b = [0u8; 1];
            tls.crypto_provider().secure_random.fill(&mut b)
        }) {
            Ok(Ok(())) => {
                RNG_READY.store(true, Ordering::Release);
                Ok(())
            }
            Ok(Err(_)) => Err(Error::Tls("OS random generator unavailable".into())),
            Err(BoundedRunErr::Cancelled) => Err(Error::Cancelled),
            Err(BoundedRunErr::TimedOut) => {
                Err(Error::ConnectTimeout { host: url.host.clone(), port: url.port })
            }
            Err(BoundedRunErr::SpawnFailed(e)) => Err(Error::Io(e)),
            Err(BoundedRunErr::Disconnected) => {
                Err(Error::Tls("RNG initialization thread exited unexpectedly".into()))
            }
        }
    }

    fn redirect_allowed(&self, origin_host: &str, next: &Url) -> bool {
        match &self.cfg.redirect_policy {
            RedirectPolicy::Deny => false,
            RedirectPolicy::AllowHosts(allowed) => {
                next.same_host(origin_host) || allowed.iter().any(|h| next.same_host(h))
            }
            RedirectPolicy::AllowAnyHttps => true,
        }
    }
}

enum ConnectAttemptErr {
    Cancelled,
    TimedOut,
    Io(io::Error),
}

fn connect_tcp_cancellable(
    addr: SocketAddr,
    timeout: Duration,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> Result<TcpStream, ConnectAttemptErr> {
    let attempt_deadline = deadline.min(deadline_after(Instant::now(), timeout));
    match run_bounded(
        &ACTIVE_CONNECTS,
        MAX_CONCURRENT_WORKERS,
        "nac-http-conn",
        attempt_deadline,
        cancel,
        move || TcpStream::connect_timeout(&addr, timeout),
    ) {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(e)) if e.kind() == io::ErrorKind::TimedOut => Err(ConnectAttemptErr::TimedOut),
        Ok(Err(e)) => Err(ConnectAttemptErr::Io(e)),
        Err(BoundedRunErr::Cancelled) => Err(ConnectAttemptErr::Cancelled),
        Err(BoundedRunErr::TimedOut) => Err(ConnectAttemptErr::TimedOut),
        Err(BoundedRunErr::SpawnFailed(e)) => Err(ConnectAttemptErr::Io(e)),
        Err(BoundedRunErr::Disconnected) => {
            Err(ConnectAttemptErr::Io(io::Error::other("connect thread exited")))
        }
    }
}

fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

fn is_idempotent(method: Method) -> bool {
    matches!(method, Method::Get | Method::Delete)
}

fn is_stale_conn_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
    )
}

fn is_timeout(err: &Error) -> bool {
    match err {
        Error::DnsTimeout { .. } | Error::ConnectTimeout { .. } => true,
        Error::Io(e) => e.kind() == io::ErrorKind::TimedOut,
        _ => false,
    }
}

fn find_header_bytes<'a>(headers: &'a [(String, Vec<u8>)], name: &str) -> Option<&'a [u8]> {
    headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_slice())
}

fn keep_safe_cross_origin_headers(headers: &mut Vec<(String, String)>) {
    headers.retain(|(k, _)| {
        k.eq_ignore_ascii_case("accept")
            || k.eq_ignore_ascii_case("user-agent")
            || k.eq_ignore_ascii_case("range")
    });
}

fn strip_body_headers(headers: &mut Vec<(String, String)>) {
    headers.retain(|(k, _)| {
        !k.eq_ignore_ascii_case("content-length") && !k.eq_ignore_ascii_case("content-type")
    });
}
