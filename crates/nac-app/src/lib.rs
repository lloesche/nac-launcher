//! App library for the Continental NAC head unit.
//!
//! Provides the single-threaded event loop, `SensorFramework` car signal table, [`ensure`] for
//! switch tasks, and [`runtime`] helpers for the launcher.

mod car;
#[cfg_attr(not(unix), allow(dead_code))]
mod ensure;
mod ignition;
mod process;
#[cfg_attr(not(unix), allow(dead_code))]
mod sensor;
mod shutdown;
pub mod signal;
#[cfg(unix)]
mod sys;
mod systemd;

pub use car::Car;
pub use ensure::ensure;
pub use signal::{Position, Signal, StopStart, Switch};

/// Low-level unit runtime helpers used by `nac-launcher` (not needed by regular apps).
pub mod runtime {
    pub use crate::ensure::release_all_buttons;
    pub use crate::ignition::Ignition;
    pub use crate::shutdown::Shutdown;
    pub use crate::systemd::Systemd;
}

/// Operational health reported to systemd (`STATUS=`) and the launcher.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Health {
    /// Everything required is working.
    Ok,
    /// A service or signal is missing or degraded; the app keeps running and recovers on its own.
    Degraded(String),
}
