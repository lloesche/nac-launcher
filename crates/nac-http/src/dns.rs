//! Bounded-timeout, concurrency-capped blocking worker helper and IPv4-first DNS resolution.

use std::io;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crate::Error;

/// Maximum poll slice while waiting on a background worker thread so cancellation reacts promptly.
const CANCEL_POLL_STEP: Duration = Duration::from_millis(50);
/// Upper bound on simultaneous in-flight blocking worker threads per category (DNS / connect).
pub(crate) const MAX_CONCURRENT_WORKERS: usize = 4;

static ACTIVE_LOOKUPS: AtomicUsize = AtomicUsize::new(0);

/// Failure reason from [`run_bounded`].
pub(crate) enum BoundedRunErr {
    Cancelled,
    TimedOut,
    SpawnFailed(io::Error),
    Disconnected,
}

struct SlotGuard(&'static AtomicUsize);

impl SlotGuard {
    fn try_acquire(counter: &'static AtomicUsize, max: usize) -> Option<Self> {
        let mut cur = counter.load(Ordering::Acquire);
        loop {
            if cur >= max {
                return None;
            }
            match counter.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return Some(Self(counter)),
                Err(next) => cur = next,
            }
        }
    }
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

/// Runs a blocking closure on a short-lived worker thread bounded by `max_concurrent`, `deadline`,
/// and cooperative `cancel`.
pub(crate) fn run_bounded<T: Send + 'static>(
    counter: &'static AtomicUsize,
    max_concurrent: usize,
    thread_name: &'static str,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, BoundedRunErr> {
    let slot = loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(BoundedRunErr::Cancelled);
        }
        if let Some(s) = SlotGuard::try_acquire(counter, max_concurrent) {
            break s;
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(BoundedRunErr::TimedOut);
        }
        thread::sleep(deadline.saturating_duration_since(now).min(CANCEL_POLL_STEP));
    };

    let (tx, rx) = mpsc::channel();
    let spawn_res = thread::Builder::new().name(thread_name.into()).spawn(move || {
        let _slot = slot;
        let res = work();
        let _ = tx.send(res);
    });
    if let Err(err) = spawn_res {
        return Err(BoundedRunErr::SpawnFailed(err));
    }

    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(BoundedRunErr::Cancelled);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(BoundedRunErr::TimedOut);
        }
        let slice = deadline.saturating_duration_since(now).min(CANCEL_POLL_STEP);
        match rx.recv_timeout(slice) {
            Ok(val) => return Ok(val),
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(BoundedRunErr::Disconnected),
        }
    }
}

/// Hostname resolver abstraction (defaults to the OS resolver; injectable for tests).
pub trait Resolver: Send + Sync + std::fmt::Debug {
    fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>>;
}

/// Standard OS resolver using [`ToSocketAddrs`].
#[derive(Debug, Default)]
pub struct SystemResolver;

impl Resolver for SystemResolver {
    fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        let addrs: Vec<SocketAddr> = (host, port).to_socket_addrs()?.collect();
        if addrs.is_empty() {
            return Err(io::Error::new(io::ErrorKind::AddrNotAvailable, "no addresses returned"));
        }
        Ok(addrs)
    }
}

/// Resolves `(host, port)` with a strict monotonic deadline, concurrency cap, and cancellation
/// check. Returns IPv4 addresses ahead of IPv6 so blocked IPv6 on the unit never wastes the
/// connect budget.
pub(crate) fn resolve_with_timeout(
    resolver: &Arc<dyn Resolver>,
    host: &str,
    port: u16,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<SocketAddr>, Error> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }

    let resolver = Arc::clone(resolver);
    let host_owned = host.to_owned();
    let res = run_bounded(
        &ACTIVE_LOOKUPS,
        MAX_CONCURRENT_WORKERS,
        "nac-http-dns",
        deadline,
        cancel,
        move || resolver.resolve(&host_owned, port),
    );

    match res {
        Ok(Ok(mut addrs)) if !addrs.is_empty() => {
            addrs.sort_by_key(|a| a.is_ipv6());
            Ok(addrs)
        }
        Ok(Ok(_)) => {
            Err(Error::DnsFailed { host: host.to_owned(), message: "no addresses returned".into() })
        }
        Ok(Err(err)) => Err(Error::DnsFailed { host: host.to_owned(), message: err.to_string() }),
        Err(BoundedRunErr::Cancelled) => Err(Error::Cancelled),
        Err(BoundedRunErr::TimedOut) => Err(Error::DnsTimeout { host: host.to_owned() }),
        Err(BoundedRunErr::SpawnFailed(err)) => {
            Err(Error::DnsFailed { host: host.to_owned(), message: err.to_string() })
        }
        Err(BoundedRunErr::Disconnected) => Err(Error::DnsFailed {
            host: host.to_owned(),
            message: "resolver thread exited unexpectedly".into(),
        }),
    }
}
