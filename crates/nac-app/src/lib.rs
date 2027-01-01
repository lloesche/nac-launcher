//! App library for the Continental NAC head unit.
//!
//! Provides the single-threaded event loop, `SensorFramework` car signal table, [`ensure`] for
//! switch tasks, [`dashboard`] for top-screen dashboards, and [`runtime`] helpers for the
//! launcher.

#[cfg(any(test, all(target_arch = "arm", target_os = "linux", target_env = "gnu")))]
mod accel;
mod car;
mod dashboard;
#[cfg_attr(not(unix), allow(dead_code))]
mod ensure;
mod handover;
mod ignition;
#[cfg_attr(not(unix), allow(dead_code))]
mod navigation;
mod process;
#[cfg_attr(not(unix), allow(dead_code))]
mod sensor;
mod shutdown;
pub mod signal;
mod store;
#[cfg(unix)]
mod sys;
mod systemd;
#[cfg(any(test, unix))]
mod top;
mod wayland;
mod window;

pub use car::Car;
#[cfg(not(target_arch = "arm"))]
pub use dashboard::assert_pictures;
pub use dashboard::{Dashboard, dashboard, number};
pub use ensure::ensure;
pub use nac_draw::{
    Align, BadImage, Canvas, Color, Image, Nv12ColorSpace, Nv12Frame, Point, Shape, Size,
    SubmitTiming, TextStyle,
};
pub use process::catch_panic;
pub use signal::{Gear, Position, Signal, StopStart, Switch};
pub use store::Store;
pub use window::{
    SoundNotice, TopNotice, Touch, Window, WindowAction, WindowApp, gles_window, window,
};

/// Low-level unit runtime helpers used by `nac-launcher` (not needed by regular apps).
pub mod runtime {
    use std::time::Duration;

    pub use crate::ensure::release_all_buttons;
    pub use crate::ignition::Ignition;
    pub use crate::navigation::MapView;
    pub use crate::process::{APP_ID_ENV, log};
    pub use crate::shutdown::Shutdown;
    pub use crate::store::{SETTINGS_DIR, write_atomic};
    pub use crate::systemd::Systemd;

    /// Window handover protocol and server/client used by `nac-launcher` and `nac_app::window`.
    pub mod handover {
        pub use crate::handover::*;
    }

    /// Minimal self-healing Wayland `wl_shm` + `wl_ivi` client shared by `nac-launcher` and apps.
    pub mod wayland {
        pub use crate::wayland::*;
    }

    /// Standard reconnect backoff schedule (1, 2, 4, then every 10 s).
    pub const RECONNECT_BACKOFFS: [Duration; 4] = [
        Duration::from_secs(1),
        Duration::from_secs(2),
        Duration::from_secs(4),
        Duration::from_secs(10),
    ];

    /// Returns the process's current Unix user id.
    #[cfg(unix)]
    pub fn current_uid() -> u32 {
        crate::sys::current_uid()
    }

    /// Polls `(fd, wants_write)` entries with `timeout`.
    #[cfg(unix)]
    pub fn poll(fds: &[(std::os::unix::io::RawFd, bool)], timeout: Duration) {
        let mut pfds: Vec<crate::sys::PollFd> = fds
            .iter()
            .map(|&(fd, want_w)| crate::sys::PollFd {
                fd,
                events: if want_w {
                    crate::sys::POLLIN | crate::sys::POLLOUT
                } else {
                    crate::sys::POLLIN
                },
                revents: 0,
            })
            .collect();
        crate::sys::poll_fds(&mut pfds, timeout);
    }
}

/// Operational health reported to systemd (`STATUS=`) and the launcher.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Health {
    /// Everything required is working.
    Ok,
    /// A service or signal is missing or degraded; the app keeps running and recovers on its own.
    Degraded(String),
}
