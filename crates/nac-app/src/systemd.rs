//! systemd `sd_notify` datagram client with watchdog rate-limiting.

use std::time::{Duration, Instant};

/// Minimum interval between consecutive `WATCHDOG=1` pings.
pub const WATCHDOG_INTERVAL: Duration = Duration::from_secs(2);

/// Sends `READY=1`, `WATCHDOG=1`, `STATUS=...`, and `STOPPING=1` to systemd over `NOTIFY_SOCKET`.
pub struct Systemd {
    #[cfg(unix)]
    socket: Option<(std::os::unix::net::UnixDatagram, String)>,
    #[cfg(test)]
    recorded: Option<Vec<String>>,
    last_watchdog: Option<Instant>,
    last_status: Option<String>,
}

impl Systemd {
    /// Connects to `NOTIFY_SOCKET` if present in the environment; otherwise acts as a no-op.
    pub fn from_env() -> Self {
        #[cfg(unix)]
        let socket =
            std::env::var("NOTIFY_SOCKET").ok().filter(|a| !a.is_empty()).and_then(|addr| {
                let sock = std::os::unix::net::UnixDatagram::unbound().ok()?;
                let _ = sock.set_nonblocking(true);
                Some((sock, addr))
            });
        Self {
            #[cfg(unix)]
            socket,
            #[cfg(test)]
            recorded: None,
            last_watchdog: None,
            last_status: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self {
            #[cfg(unix)]
            socket: None,
            recorded: Some(Vec::new()),
            last_watchdog: None,
            last_status: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn recorded(&self) -> &[String] {
        self.recorded.as_deref().unwrap_or(&[])
    }

    /// Sends `READY=1`.
    pub fn ready(&mut self) {
        self.send("READY=1");
    }

    /// Sends `WATCHDOG=1` at most once every [`WATCHDOG_INTERVAL`] (2 seconds).
    pub fn watchdog(&mut self, now: Instant) {
        if let Some(last) = self.last_watchdog
            && now.saturating_duration_since(last) < WATCHDOG_INTERVAL
        {
            return;
        }
        self.last_watchdog = Some(now);
        self.send("WATCHDOG=1");
    }

    /// Sends `STATUS=<text>` when the status text changes. Newlines are stripped so the message
    /// stays one systemd key-value line.
    pub fn status(&mut self, text: &str) {
        let clean = text.replace(['\r', '\n'], " ");
        if self.last_status.as_deref() == Some(clean.as_str()) {
            return;
        }
        self.send(&format!("STATUS={clean}"));
        self.last_status = Some(clean);
    }

    /// Sends `STOPPING=1`.
    pub fn stopping(&mut self) {
        self.send("STOPPING=1");
    }

    fn send(&mut self, msg: &str) {
        #[cfg(test)]
        if let Some(log) = &mut self.recorded {
            log.push(msg.to_owned());
            return;
        }
        #[cfg(unix)]
        if let Some((sock, addr)) = &self.socket {
            if let Some(abstract_name) = addr.strip_prefix('@') {
                #[cfg(target_os = "linux")]
                {
                    use std::os::linux::net::SocketAddrExt;
                    use std::os::unix::net::SocketAddr;
                    if let Ok(sa) = SocketAddr::from_abstract_name(abstract_name.as_bytes()) {
                        let _ = sock.send_to_addr(msg.as_bytes(), &sa);
                    }
                }
                #[cfg(not(target_os = "linux"))]
                let _ = abstract_name;
            } else {
                let _ = sock.send_to(msg.as_bytes(), addr);
            }
        }
        #[cfg(not(unix))]
        let _ = msg;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watchdog_is_rate_limited_to_two_seconds_and_status_deduplicates() {
        let mut sd = Systemd {
            #[cfg(unix)]
            socket: None,
            recorded: Some(Vec::new()),
            last_watchdog: None,
            last_status: None,
        };
        let t0 = Instant::now();
        sd.ready();
        sd.watchdog(t0);
        sd.watchdog(t0 + Duration::from_secs(1));
        sd.watchdog(t0 + Duration::from_secs(2));
        sd.status("Off");
        sd.status("Off");
        sd.status("Line1\nLine2");
        sd.stopping();

        assert_eq!(
            sd.recorded.unwrap(),
            vec![
                "READY=1",
                "WATCHDOG=1",
                "WATCHDOG=1",
                "STATUS=Off",
                "STATUS=Line1 Line2",
                "STOPPING=1",
            ]
        );
    }
}
