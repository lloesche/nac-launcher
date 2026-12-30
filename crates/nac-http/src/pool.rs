//! Bounded-deadline TCP socket wrapper (placed below `rustls`) and keep-alive connection pool.

use std::fmt;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustls::{ClientConnection, StreamOwned};

/// Maximum number of idle keep-alive connections retained in the pool.
const MAX_POOLED: usize = 4;
/// Idle connections older than this are dropped before reuse.
const IDLE_TTL: Duration = Duration::from_secs(60);
/// Maximum per-syscall timeout slice so cancellation and deadlines react promptly even under
/// 1-byte-at-a-time slow-drip peers.
const IO_POLL_SLICE: Duration = Duration::from_millis(200);
/// Upper fallback when `Instant::checked_add` overflows (e.g. `Duration::MAX`).
const MAX_DEADLINE_SPAN: Duration = Duration::from_secs(365 * 86_400);

/// Computes `now + dur` without panicking on overflow (such as `Duration::MAX`).
pub(crate) fn deadline_after(now: Instant, dur: Duration) -> Instant {
    now.checked_add(dur).unwrap_or_else(|| now + MAX_DEADLINE_SPAN)
}

/// Sentinel error payload attached to `io::Error` when cooperative cancellation fires inside
/// [`BoundedSocket`].
#[derive(Debug)]
pub(crate) struct CancelledIo;

impl fmt::Display for CancelledIo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("request cancelled")
    }
}

impl std::error::Error for CancelledIo {}

/// TCP socket enforcing a total monotonic deadline, an idle per-operation timeout, and cooperative
/// cancellation on every individual `read` and `write` call beneath `rustls`.
pub(crate) struct BoundedSocket {
    tcp: TcpStream,
    deadline: Instant,
    idle: Duration,
    cancel: Option<Arc<AtomicBool>>,
}

impl BoundedSocket {
    pub(crate) fn new(
        tcp: TcpStream,
        deadline: Instant,
        idle: Duration,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Self {
        Self { tcp, deadline, idle, cancel }
    }

    pub(crate) fn set_limits(
        &mut self,
        deadline: Instant,
        idle: Duration,
        cancel: Option<Arc<AtomicBool>>,
    ) {
        self.deadline = deadline;
        self.idle = idle;
        self.cancel = cancel;
    }

    pub(crate) fn clear_cancel(&mut self) {
        self.cancel = None;
    }

    /// Probes an idle pooled socket with a non-blocking 1-byte peek:
    /// - `WouldBlock` means the peer has sent nothing and the socket is still open (healthy).
    /// - `Ok(0)` (closed), `Ok(_)` (unexpected leftover bytes), or any error means unhealthy.
    pub(crate) fn is_healthy(&self) -> bool {
        if self.tcp.set_nonblocking(true).is_err() {
            return false;
        }
        let mut byte = [0u8; 1];
        let healthy = matches!(
            self.tcp.peek(&mut byte),
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock
        );
        if self.tcp.set_nonblocking(false).is_err() {
            return false;
        }
        healthy
    }

    fn run_bounded<T>(
        &mut self,
        is_write: bool,
        timeout_msg: &'static str,
        mut op: impl FnMut(&mut TcpStream) -> io::Result<T>,
    ) -> io::Result<T> {
        let effective = self.deadline.min(deadline_after(Instant::now(), self.idle));
        loop {
            if self.cancel.as_deref().is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(io::Error::other(CancelledIo));
            }
            let now = Instant::now();
            if now >= effective {
                return Err(io::Error::new(io::ErrorKind::TimedOut, timeout_msg));
            }
            let slice = effective
                .saturating_duration_since(now)
                .min(IO_POLL_SLICE)
                .max(Duration::from_millis(1));
            if is_write {
                self.tcp.set_write_timeout(Some(slice))?;
            } else {
                self.tcp.set_read_timeout(Some(slice))?;
            }
            match op(&mut self.tcp) {
                Ok(v) => return Ok(v),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
    }
}

impl Read for BoundedSocket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.run_bounded(false, "timed out waiting for data", |tcp| tcp.read(buf))
    }
}

impl Write for BoundedSocket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.run_bounded(true, "timed out writing data", |tcp| tcp.write(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.run_bounded(true, "timed out flushing data", |tcp| tcp.flush())
    }
}

/// Connected HTTPS stream with per-syscall deadline and cancellation enforcement below TLS.
pub(crate) type TlsStream = StreamOwned<ClientConnection, BoundedSocket>;

/// Checks both `rustls`'s buffered plaintext/close_notify state AND the underlying TCP socket.
/// Only `WouldBlock` on both layers means the connection is clean and open for reuse.
fn is_stream_healthy(stream: &mut TlsStream) -> bool {
    let mut byte = [0u8; 1];
    let tls_clean = matches!(
        stream.conn.reader().read(&mut byte),
        Err(ref e) if e.kind() == io::ErrorKind::WouldBlock
    );
    tls_clean && stream.get_ref().is_healthy()
}

/// Pool key identifying one HTTPS origin.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct OriginKey {
    pub host: String,
    pub port: u16,
}

struct Entry {
    key: OriginKey,
    stream: TlsStream,
    idle_since: Instant,
}

/// Thread-safe, bounded pool of idle keep-alive HTTPS connections.
pub(crate) struct Pool {
    entries: Mutex<Vec<Entry>>,
}

impl Pool {
    pub(crate) fn new() -> Self {
        Self { entries: Mutex::new(Vec::new()) }
    }

    pub(crate) fn take(&self, key: &OriginKey, now: Instant) -> Option<TlsStream> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|e| now.saturating_duration_since(e.idle_since) < IDLE_TTL);
        while let Some(pos) = entries.iter().rposition(|e| &e.key == key) {
            let mut entry = entries.remove(pos);
            if is_stream_healthy(&mut entry.stream) {
                return Some(entry.stream);
            }
        }
        None
    }

    pub(crate) fn put(&self, key: OriginKey, mut stream: TlsStream, now: Instant) {
        stream.get_mut().clear_cancel();
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|e| now.saturating_duration_since(e.idle_since) < IDLE_TTL);
        if entries.len() >= MAX_POOLED {
            entries.remove(0);
        }
        entries.push(Entry { key, stream, idle_since: now });
    }

    pub(crate) fn evict_host(&self, host: &str) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|e| !e.key.host.eq_ignore_ascii_case(host));
    }
}
