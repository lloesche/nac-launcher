//! TLS configuration using `rustls` + `ring` + bundled `webpki-roots` and wall-clock validation.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustls::pki_types::UnixTime;
use rustls::time_provider::TimeProvider;
use rustls::{ClientConfig, RootCertStore};

use crate::Error;

/// Earliest plausible wall-clock timestamp (`2026-01-01T00:00:00Z`).
///
/// The head unit boots with an unset clock until BSI or GNSS synchronizes it. Any wall time
/// earlier than this floor is reported as [`Error::ClockNotSet`] instead of failing mysteriously
/// or weakening certificate verification.
pub const MIN_VALID_UNIX_SECS: u64 = 1_767_225_600;

/// Wall-clock source for TLS certificate validity checks (injectable for deterministic tests).
pub trait Clock: Send + Sync + std::fmt::Debug {
    fn now(&self) -> SystemTime;
}

/// Real system wall clock backed by [`SystemTime::now`].
#[derive(Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

#[derive(Debug)]
struct ClockTimeProvider {
    clock: Arc<dyn Clock>,
}

impl TimeProvider for ClockTimeProvider {
    fn current_time(&self) -> Option<UnixTime> {
        let secs = self.clock.now().duration_since(UNIX_EPOCH).ok()?.as_secs();
        Some(UnixTime::since_unix_epoch(Duration::from_secs(secs)))
    }
}

/// Returns [`Error::ClockNotSet`] if `clock` is before [`MIN_VALID_UNIX_SECS`].
pub(crate) fn check_clock(clock: &dyn Clock) -> Result<(), Error> {
    let secs = clock.now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    if secs < MIN_VALID_UNIX_SECS {
        return Err(Error::ClockNotSet { unix_secs: secs });
    }
    Ok(())
}

/// Builds the default Mozilla root store from `webpki-roots` (no external CA files on disk).
pub(crate) fn default_root_store() -> RootCertStore {
    let mut store = RootCertStore::empty();
    store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    store
}

/// Builds a `rustls` client configuration backed by `ring` and `clock`.
pub(crate) fn build_client_config(
    roots: RootCertStore,
    clock: Arc<dyn Clock>,
) -> Result<Arc<ClientConfig>, Error> {
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = ClientConfig::builder_with_details(provider, Arc::new(ClockTimeProvider { clock }))
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Tls(e.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}
