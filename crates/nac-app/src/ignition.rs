//! Ignition state client for `nac-launcher`, backed by [`SensorSession`]. It also knows the
//! instrument cluster's view, for the navigation's map after the end of an app.
//!
//! The ignition is signal `334` (`IGNITION`, `ETAT_PRINCIP_SEV`). Both contact (`1`) and
//! cranking/starting (`2`) report `Some(true)`; a pushed `0` or a sustained `0` for 5 seconds
//! after connecting reports `Some(false)`; unknown or disconnected states report `None`.

use std::io::{Read, Write};
use std::time::Instant;

#[cfg(unix)]
use std::os::unix::{io::RawFd, net::UnixStream};
#[cfg(unix)]
use std::path::Path;

use nac_dbus::{Connection, Error as DbusError, Mode};

use crate::car::Car;
use crate::navigation::MapView;
use crate::sensor::SensorSession;
use crate::signal::{CLUSTER_DISPLAY_MODE_ID, IGNITION, IGNITION_ID};
#[cfg(unix)]
use crate::sys::current_uid;

/// Generic inner state machine shared by [`Ignition`] and host unit tests.
#[cfg_attr(not(unix), allow(dead_code))]
struct IgnitionCore<S> {
    car: Car,
    session: SensorSession<S>,
}

#[cfg_attr(not(unix), allow(dead_code))]
impl<S: Read + Write> IgnitionCore<S> {
    fn new(now: Instant) -> Self {
        let session = SensorSession::new(now, &[IGNITION_ID, CLUSTER_DISPLAY_MODE_ID]);
        Self { car: Car::new(), session }
    }

    fn step<F>(&mut self, now: Instant, open: &mut F)
    where
        F: FnMut(&str, Mode, Instant) -> Result<Connection<S>, DbusError>,
    {
        let _ = self.session.step(now, &mut self.car, open);
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.session.next_deadline(&self.car)
    }

    fn state(&self) -> Option<bool> {
        self.car.get(IGNITION)
    }

    fn map_view(&self) -> Option<MapView> {
        MapView::of(&self.car)
    }
}

/// Non-blocking ignition watcher for a single `poll` loop.
pub struct Ignition {
    #[cfg(unix)]
    uid: u32,
    #[cfg(unix)]
    inner: IgnitionCore<UnixStream>,
}

impl Ignition {
    /// Creates a new ignition watcher that will connect on the first [`Ignition::step`].
    #[must_use]
    pub fn new(now: Instant) -> Self {
        #[cfg(not(unix))]
        let _ = now;
        Self {
            #[cfg(unix)]
            uid: current_uid(),
            #[cfg(unix)]
            inner: IgnitionCore::new(now),
        }
    }

    /// Advances I/O, reconnects, and signal processing at monotonic time `now`.
    pub fn step(&mut self, now: Instant) {
        #[cfg(unix)]
        {
            let uid = self.uid;
            let mut open = |path: &str, mode: Mode, deadline: Instant| {
                Connection::connect_unix(Path::new(path), mode, uid, deadline)
            };
            self.inner.step(now, &mut open);
        }
        #[cfg(not(unix))]
        let _ = now;
    }

    /// Returns `(fd, wants_write)` for `poll(2)` when a D-Bus socket is open.
    #[cfg(unix)]
    #[must_use]
    pub fn poll_fd(&self) -> Option<(RawFd, bool)> {
        self.inner.session.poll_fd()
    }

    /// Returns the earliest deadline at which [`Ignition::step`] should be called again.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        #[cfg(unix)]
        {
            self.inner.next_deadline()
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    /// Current ignition state: `Some(true)` when on or starting, `Some(false)` when off, or
    /// `None` when unknown or disconnected from the sensor service.
    #[must_use]
    pub fn state(&self) -> Option<bool> {
        #[cfg(unix)]
        {
            self.inner.state()
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    /// The instrument cluster's present view, or `None` if it shows nothing of the unit, or that is
    /// unknown.
    #[must_use]
    pub fn map_view(&self) -> Option<MapView> {
        #[cfg(unix)]
        {
            self.inner.map_view()
        }
        #[cfg(not(unix))]
        {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::io;
    use std::rc::Rc;
    use std::time::Duration;

    use nac_dbus::Body;

    use crate::sensor::encode_set_signals;

    #[derive(Clone)]
    struct MemStream {
        rx: Rc<RefCell<VecDeque<u8>>>,
        closed: Rc<RefCell<bool>>,
    }

    impl MemStream {
        fn new() -> Self {
            Self {
                rx: Rc::new(RefCell::new(VecDeque::new())),
                closed: Rc::new(RefCell::new(false)),
            }
        }
        fn push_rx(&self, data: &[u8]) {
            self.rx.borrow_mut().extend(data);
        }
        fn close(&self) {
            *self.closed.borrow_mut() = true;
        }
    }

    impl Read for MemStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let mut rx = self.rx.borrow_mut();
            if rx.is_empty() {
                if *self.closed.borrow() {
                    return Ok(0);
                }
                return Err(io::Error::from(io::ErrorKind::WouldBlock));
            }
            let n = buf.len().min(rx.len());
            for slot in &mut buf[..n] {
                *slot = rx.pop_front().unwrap();
            }
            Ok(n)
        }
    }

    impl Write for MemStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn wire_reply(serial: u32, reply_to: u32, body: &Body) -> Vec<u8> {
        let mut fields = Body::new();
        let _ = fields.structure(|s| {
            s.byte(5).variant("u", |v| {
                v.uint32(reply_to);
                Ok(())
            })?;
            Ok(())
        });
        if !body.signature().is_empty() {
            let _ = fields.structure(|s| {
                s.byte(8).variant("g", |v| {
                    v.dbus_signature(body.signature())?;
                    Ok(())
                })?;
                Ok(())
            });
        }
        let mut out = Vec::new();
        out.extend_from_slice(&[b'l', 2, 0, 1]);
        out.extend_from_slice(&(body.bytes().len() as u32).to_le_bytes());
        out.extend_from_slice(&serial.to_le_bytes());
        out.extend_from_slice(&(fields.bytes().len() as u32).to_le_bytes());
        out.extend_from_slice(fields.bytes());
        while !out.len().is_multiple_of(8) {
            out.push(0);
        }
        out.extend_from_slice(body.bytes());
        out
    }

    fn wire_signal(serial: u32, body: &Body) -> Vec<u8> {
        let mut fields = Body::new();
        let _ = fields.structure(|s| {
            s.byte(1).variant("o", |v| {
                v.object_path("/com/contiautomotive/sensorserver")?;
                Ok(())
            })?;
            Ok(())
        });
        let _ = fields.structure(|s| {
            s.byte(2).variant("s", |v| {
                v.string("com.contiautomotive.sensor.ISensorServer")?;
                Ok(())
            })?;
            Ok(())
        });
        let _ = fields.structure(|s| {
            s.byte(3).variant("s", |v| {
                v.string("newSignalNotification")?;
                Ok(())
            })?;
            Ok(())
        });
        let _ = fields.structure(|s| {
            s.byte(8).variant("g", |v| {
                v.dbus_signature(body.signature())?;
                Ok(())
            })?;
            Ok(())
        });
        let mut out = Vec::new();
        out.extend_from_slice(&[b'l', 4, 0, 1]);
        out.extend_from_slice(&(body.bytes().len() as u32).to_le_bytes());
        out.extend_from_slice(&serial.to_le_bytes());
        out.extend_from_slice(&(fields.bytes().len() as u32).to_le_bytes());
        out.extend_from_slice(fields.bytes());
        while !out.len().is_multiple_of(8) {
            out.push(0);
        }
        out.extend_from_slice(body.bytes());
        out
    }

    #[test]
    fn ignition_drives_sensor_session_for_starting_off_and_disconnect() {
        let t0 = Instant::now();
        let mut ig: IgnitionCore<MemStream> = IgnitionCore::new(t0);
        assert_eq!(ig.state(), None);
        assert_eq!(ig.next_deadline(), Some(t0));

        let sys = MemStream::new();
        let peer = MemStream::new();
        let mut open = |_p: &str, mode: Mode, dl: Instant| {
            let s = if mode == Mode::Bus { sys.clone() } else { peer.clone() };
            Ok(Connection::new(s, mode, 0, dl))
        };

        // Connect system bus -> Hello -> getSockAddress -> peer Ready.
        ig.step(t0, &mut open);
        sys.push_rx(b"OK 1\r\n");
        let mut hello = Body::new();
        hello.string(":1.1").unwrap();
        sys.push_rx(&wire_reply(10, 1, &hello));
        ig.step(t0, &mut open);
        let mut addr = Body::new();
        addr.string("unix:path=/tmp/mock-sensor").unwrap();
        sys.push_rx(&wire_reply(11, 2, &addr));
        ig.step(t0, &mut open);
        peer.push_rx(b"OK 2\r\n");
        ig.step(t0, &mut open);

        // registerFor (1) succeeds, initial getSignals (2) returns 0 -> still unknown.
        peer.push_rx(&wire_reply(20, 1, &Body::new()));
        let zero = encode_set_signals(&[(IGNITION_ID, 0, &[0])]).unwrap();
        peer.push_rx(&wire_reply(21, 2, &zero));
        ig.step(t0, &mut open);
        assert_eq!(ig.state(), None);
        assert_eq!(ig.next_deadline(), Some(t0 + Duration::from_secs(1)));

        // First cached notification with 2 (starting) -> Some(true) at once.
        let crank = encode_set_signals(&[(IGNITION_ID, 0, &[2])]).unwrap();
        peer.push_rx(&wire_signal(22, &crank));
        ig.step(t0 + Duration::from_millis(50), &mut open);
        assert_eq!(ig.state(), Some(true));

        // Second notification with 0 (change to off) -> Some(false) immediately.
        peer.push_rx(&wire_signal(23, &zero));
        ig.step(t0 + Duration::from_millis(100), &mut open);
        assert_eq!(ig.state(), Some(false));

        // Peer disconnects -> state resets to None and schedules 1 s reconnect.
        peer.close();
        ig.step(t0 + Duration::from_millis(200), &mut open);
        assert_eq!(ig.state(), None);
        assert_eq!(ig.next_deadline(), Some(t0 + Duration::from_millis(1200)));
    }
}
