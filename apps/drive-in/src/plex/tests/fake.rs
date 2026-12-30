//! A small account service and media servers over TLS on this computer.

use std::io::{self, BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use nac_http::Resolver;
use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{RootCertStore, ServerConfig, ServerConnection, StreamOwned};

/// Trusted by the service under test; one certificate for the account and all servers.
pub struct Tls {
    pub roots: RootCertStore,
    config: Arc<ServerConfig>,
}

impl Tls {
    pub fn new() -> Self {
        let ca_key = KeyPair::generate().unwrap();
        let mut ca = CertificateParams::default();
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = ca.self_signed(&ca_key).unwrap();

        let key = KeyPair::generate().unwrap();
        let names = ["account.test".into(), "*.0123abcd.plex.direct".into()];
        let certificate =
            CertificateParams::new(names).unwrap().signed_by(&key, &ca, &ca_key).unwrap();

        let mut roots = RootCertStore::empty();
        roots.add(ca.der().clone()).unwrap();
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![certificate.der().clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
            )
            .unwrap();
        Self { roots, config: Arc::new(config) }
    }
}

/// Knows only the account's name. The servers' names must be understood without it.
#[derive(Debug)]
pub struct Names;

impl Resolver for Names {
    fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        if host == "account.test" {
            Ok(vec![(Ipv4Addr::LOCALHOST, port).into()])
        } else {
            Err(io::Error::other("the router drops this answer"))
        }
    }
}

/// A request that has arrived.
#[derive(Clone)]
pub struct Call {
    pub method: String,
    pub target: String,
    headers: Vec<(String, String)>,
}

impl Call {
    pub fn header(&self, name: &str) -> Option<&str> {
        let found = self.headers.iter().find(|(key, _)| key.eq_ignore_ascii_case(name));
        found.map(|(_, value)| value.as_str())
    }

    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap()
    }
}

pub type Answer = (u16, Vec<u8>);

/// Closes the connection instead of answering.
pub const HANG_UP: Answer = (0, Vec::new());

pub struct Fake {
    pub port: u16,
    shared: Arc<Shared>,
}

struct Shared {
    answer: Box<dyn Fn(&Call) -> Answer + Send + Sync>,
    calls: Mutex<Vec<Call>>,
    down: AtomicBool,
    ended: AtomicBool,
}

impl Fake {
    pub fn start(tls: &Tls, answer: impl Fn(&Call) -> Answer + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let shared = Arc::new(Shared {
            answer: Box::new(answer),
            calls: Mutex::default(),
            down: AtomicBool::new(false),
            ended: AtomicBool::new(false),
        });
        let (config, accepting) = (Arc::clone(&tls.config), Arc::clone(&shared));
        thread::spawn(move || {
            for stream in listener.incoming() {
                if accepting.ended.load(Ordering::Relaxed) {
                    return;
                }
                let (config, shared) = (Arc::clone(&config), Arc::clone(&accepting));
                thread::spawn(move || serve(stream?, config, &shared));
            }
        });
        Self { port, shared }
    }

    /// While it is down, it closes every connection.
    pub fn set_down(&self, down: bool) {
        self.shared.down.store(down, Ordering::Relaxed);
    }

    pub fn calls(&self) -> Vec<Call> {
        self.shared.calls.lock().unwrap().clone()
    }

    pub fn calls_to(&self, path: &str) -> Vec<Call> {
        self.calls().into_iter().filter(|call| call.path() == path).collect()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.shared.ended.store(true, Ordering::Relaxed);
        // Wakes the thread that accepts.
        let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port));
    }
}

fn serve(stream: TcpStream, config: Arc<ServerConfig>, shared: &Shared) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(20)))?;
    let connection = ServerConnection::new(config).map_err(io::Error::other)?;
    let mut stream = BufReader::new(StreamOwned::new(connection, stream));
    while !shared.down.load(Ordering::Relaxed) {
        let call = read_call(&mut stream)?;
        if shared.down.load(Ordering::Relaxed) {
            break;
        }
        shared.calls.lock().unwrap().push(call.clone());
        let (status, body) = (shared.answer)(&call);
        if status == HANG_UP.0 {
            break;
        }
        let out = stream.get_mut();
        write!(out, "HTTP/1.1 {status} Status\r\nContent-Length: {}\r\n\r\n", body.len())?;
        out.write_all(&body)?;
        out.flush()?;
    }
    Ok(())
}

fn read_call(stream: &mut impl BufRead) -> io::Result<Call> {
    let mut line = String::new();
    stream.read_line(&mut line)?;
    let mut first = line.split(' ').map(str::to_owned);
    let (Some(method), Some(target)) = (first.next(), first.next()) else {
        return Err(io::ErrorKind::UnexpectedEof.into());
    };
    let mut headers = Vec::new();
    loop {
        line.clear();
        stream.read_line(&mut line)?;
        let Some((name, value)) = line.trim_end().split_once(": ") else {
            return Ok(Call { method, target, headers });
        };
        headers.push((name.to_owned(), value.to_owned()));
    }
}
