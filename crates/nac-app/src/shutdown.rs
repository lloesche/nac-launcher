//! Shutdown detection: `SIGTERM` and `/run/prohibit_service_start`.

use std::path::{Path, PathBuf};

/// Standard file created by `NodeStateManager` when the unit begins shutting down.
pub const PROHIBIT_SERVICE_START: &str = "/run/prohibit_service_start";

/// Detects unit shutdown via `SIGTERM` or the presence of `/run/prohibit_service_start`.
pub struct Shutdown {
    prohibit_path: PathBuf,
    #[cfg(unix)]
    wake_read_fd: Option<std::os::unix::io::RawFd>,
}

impl Shutdown {
    /// Installs the `SIGTERM` handler (on Unix) and monitors `/run/prohibit_service_start`.
    pub fn install() -> Self {
        Self::with_path(PathBuf::from(PROHIBIT_SERVICE_START))
    }

    /// Creates a shutdown detector checking a custom marker file path (useful in tests).
    pub fn with_path(prohibit_path: PathBuf) -> Self {
        #[cfg(unix)]
        let wake_read_fd = crate::sys::install_sigterm();
        Self {
            prohibit_path,
            #[cfg(unix)]
            wake_read_fd,
        }
    }

    /// Returns `true` if `SIGTERM` was received or the shutdown marker file exists.
    pub fn is_requested(&self) -> bool {
        self.sigterm_received() || self.prohibit_exists()
    }

    /// Returns `true` if `/run/prohibit_service_start` (unit shutdown marker) exists.
    pub fn prohibit_exists(&self) -> bool {
        Path::new(&self.prohibit_path).exists()
    }

    /// Returns `true` if `SIGTERM` has been delivered to this process.
    pub fn sigterm_received(&self) -> bool {
        #[cfg(unix)]
        {
            crate::sys::sigterm_received()
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    /// Returns a readable file descriptor that becomes ready when `SIGTERM` arrives, so a `poll`
    /// loop wakes immediately without waiting for its timeout.
    #[cfg(unix)]
    pub fn wake_fd(&self) -> Option<std::os::unix::io::RawFd> {
        self.wake_read_fd
    }

    /// Drains any pending wakeup bytes from [`Shutdown::wake_fd`] so subsequent `poll` rounds
    /// do not busy-spin.
    #[cfg(unix)]
    pub fn drain_wake(&self) {
        if let Some(fd) = self.wake_read_fd {
            crate::sys::drain_fd(fd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prohibit_service_start_triggers_shutdown() {
        let dir = std::env::temp_dir().join(format!("nac_app_shutdown_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let marker = dir.join("prohibit_service_start");
        let _ = std::fs::remove_file(&marker);

        let shutdown = Shutdown::with_path(marker.clone());
        assert!(!shutdown.is_requested());

        std::fs::write(&marker, b"").unwrap();
        assert!(shutdown.is_requested());

        let _ = std::fs::remove_file(&marker);
        let _ = std::fs::remove_dir(&dir);
    }
}
