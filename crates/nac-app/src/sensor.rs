//! `SensorFramework` D-Bus protocol helpers and reconnecting session state machine.

use std::io::{Read, Write};
use std::time::{Duration, Instant};

use nac_dbus::{Body, Connection, Error as DbusError, Event, Method, Mode, Reply, Serial};

use crate::car::{Car, ValueSource};
use crate::process::log;
use crate::signal::{IGNITION_ID, Switch};

const SENSOR_DEST: &str = "com.contiautomotive.sensor";
const SENSOR_CONN_PATH: &str = "/com/contiautomotive/sensor";
const SENSOR_CONN_IFACE: &str = "com.contiautomotive.sensor.ISensorConnection";
const SENSOR_SRV_PATH: &str = "/com/contiautomotive/sensorserver";
const SENSOR_SRV_IFACE: &str = "com.contiautomotive.sensor.ISensorServer";

const CALL_TIMEOUT: Duration = Duration::from_secs(3);
const RECONNECT_BACKOFF_SECS: &[u64] = &[1, 2, 4, 10];
const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// How often the ignition is read again while it is on. A change is pushed, but the service can lose
/// a push while the unit goes to sleep or wakes up; without this, we would keep the old state for good.
const IGNITION_CHECK_INTERVAL: Duration = Duration::from_secs(10);

fn sensor_method(member: &str) -> Method<'_> {
    Method { destination: "", path: SENSOR_SRV_PATH, interface: SENSOR_SRV_IFACE, member }
}

/// One of the signals that `SensorFramework` sends: `(iiay)`, which is its number, the time of the
/// value in milliseconds, and the value. The time is 0 until the car drives, and we have our own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawSignal {
    pub id: i32,
    pub data: Vec<u8>,
}

/// Completion event for an in-flight `setSignals` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ButtonAck {
    pub pressed: bool,
    pub ok: bool,
}

pub(crate) fn encode_signal_ids(ids: &[i32]) -> Result<Body, DbusError> {
    let mut body = Body::new();
    body.array("i", |a| {
        for &id in ids {
            a.int32(id);
        }
        Ok(())
    })?;
    Ok(body)
}

pub(crate) fn encode_set_signals(signals: &[(i32, i32, &[u8])]) -> Result<Body, DbusError> {
    let mut body = Body::new();
    body.array("(iiay)", |a| {
        for &(id, time, data) in signals {
            a.structure(|s| {
                s.int32(id).int32(time).byte_array(data)?;
                Ok(())
            })?;
        }
        Ok(())
    })?;
    Ok(body)
}

pub(crate) fn decode_signal_list(
    reader: &mut nac_dbus::Reader<'_>,
) -> Result<Vec<RawSignal>, DbusError> {
    let mut arr = reader.array(8)?;
    let mut out = Vec::new();
    while !arr.is_empty() {
        arr.structure(|s| {
            let id = s.int32()?;
            let _time = s.int32()?;
            let data = s.byte_array()?.to_vec();
            out.push(RawSignal { id, data });
            Ok(())
        })?;
    }
    Ok(out)
}

pub(crate) fn parse_sock_address(reply: &Reply) -> Result<String, DbusError> {
    let mut r = reply.body.reader("s")?;
    let addr = r.string()?;
    let without_prefix = addr.strip_prefix("unix:path=").unwrap_or(addr);
    let path = without_prefix.split(',').next().unwrap_or("");
    if path.is_empty() {
        return Err(DbusError::Protocol("empty SensorFramework socket path"));
    }
    Ok(path.to_owned())
}

enum Stage<S> {
    Disconnected {
        retry_at: Instant,
    },
    GettingAddress {
        sys: Connection<S>,
        pending: Option<Serial>,
    },
    Peer {
        peer: Connection<S>,
        register_serial: Option<Serial>,
        pending_read: Option<Serial>,
        pending_set: Option<(Serial, bool)>,
    },
}

/// Non-blocking `SensorFramework` client state machine generic over stream `S`.
pub(crate) struct SensorSession<S> {
    stage: Stage<S>,
    subscribed: Vec<i32>,
    /// Newly requested IDs waiting to be registered on an already-connected peer.
    pending_subscribe: Vec<i32>,
    /// Subscribed signal IDs whose first `newSignalNotification` after `registerFor` is still due.
    /// `SensorFramework` pushes its cached value on subscribe, so the first notification per ID
    /// counts as a [`ValueSource::Read`], and later ones as [`ValueSource::Push`].
    first_push_due: Vec<i32>,
    reconnect_attempt: usize,
    last_poll_read: Option<Instant>,
}

impl<S: Read + Write> SensorSession<S> {
    /// Creates a new session that subscribes to `subscribed` once connected (pass `&[]` when
    /// only writing buttons, e.g. in `release_all_buttons`).
    pub(crate) fn new(now: Instant, subscribed: &[i32]) -> Self {
        Self {
            stage: Stage::Disconnected { retry_at: now },
            subscribed: subscribed.to_vec(),
            pending_subscribe: Vec::new(),
            first_push_due: Vec::new(),
            reconnect_attempt: 0,
            last_poll_read: None,
        }
    }

    /// Adds new `SensorFramework` signal IDs lazily on first use, registering them on an active
    /// peer connection or on the next connect.
    #[allow(dead_code)]
    pub(crate) fn subscribe(&mut self, ids: &[i32]) {
        for &id in ids {
            if !self.subscribed.contains(&id) {
                self.subscribed.push(id);
                if matches!(self.stage, Stage::Peer { .. }) && !self.pending_subscribe.contains(&id)
                {
                    self.pending_subscribe.push(id);
                }
            }
        }
    }

    /// Transitions to `Disconnected` with exponential backoff and returns any in-flight button
    /// call as a failed [`ButtonAck`] so no disconnect path can ever drop it.
    fn disconnect(&mut self, car: &mut Car, now: Instant) -> Option<ButtonAck> {
        let failed_set = match &mut self.stage {
            Stage::Peer { pending_set, .. } => {
                pending_set.take().map(|(_, pressed)| ButtonAck { pressed, ok: false })
            }
            _ => None,
        };
        car.on_disconnected();
        let idx = self.reconnect_attempt.min(RECONNECT_BACKOFF_SECS.len() - 1);
        let delay = Duration::from_secs(RECONNECT_BACKOFF_SECS[idx]);
        self.reconnect_attempt = self.reconnect_attempt.saturating_add(1);
        self.pending_subscribe.clear();
        self.first_push_due.clear();
        self.last_poll_read = None;
        self.stage = Stage::Disconnected { retry_at: now + delay };
        failed_set
    }

    /// Drives the active connection, handles reconnects, drains all received events, and feeds
    /// decoded signals into `car`. Returns `Some(ButtonAck)` when a `setSignals` call completes
    /// or fails.
    pub(crate) fn step<F>(
        &mut self,
        now: Instant,
        car: &mut Car,
        open_stream: &mut F,
    ) -> Option<ButtonAck>
    where
        F: FnMut(&str, Mode, Instant) -> Result<Connection<S>, DbusError>,
    {
        match &mut self.stage {
            Stage::Disconnected { retry_at } => {
                if now >= *retry_at {
                    match open_stream(nac_dbus::SYSTEM_BUS_PATH, Mode::Bus, now + CALL_TIMEOUT) {
                        Ok(sys) => self.stage = Stage::GettingAddress { sys, pending: None },
                        Err(err) => {
                            log(format_args!("system bus connect failed: {err}"));
                            return self.disconnect(car, now);
                        }
                    }
                }
                None
            }
            Stage::GettingAddress { sys, pending } => {
                if let Err(err) = sys.drive(now) {
                    log(format_args!("system bus error while locating sensor service: {err}"));
                    return self.disconnect(car, now);
                }
                while let Some(ev) = sys.pop_event() {
                    match ev {
                        Event::Ready => {
                            let method = Method {
                                destination: SENSOR_DEST,
                                path: SENSOR_CONN_PATH,
                                interface: SENSOR_CONN_IFACE,
                                member: "getSockAddress",
                            };
                            match sys.call(method, &Body::new(), now + CALL_TIMEOUT) {
                                Ok(ser) => *pending = Some(ser),
                                Err(err) => {
                                    log(format_args!("getSockAddress call failed: {err}"));
                                    return self.disconnect(car, now);
                                }
                            }
                        }
                        Event::Reply { serial, result } if Some(serial) == *pending => {
                            match result.and_then(|r| parse_sock_address(&r)) {
                                Ok(path) => {
                                    match open_stream(&path, Mode::Peer, now + CALL_TIMEOUT) {
                                        Ok(peer) => {
                                            self.stage = Stage::Peer {
                                                peer,
                                                register_serial: None,
                                                pending_read: None,
                                                pending_set: None,
                                            };
                                            return None;
                                        }
                                        Err(err) => {
                                            log(format_args!(
                                                "sensor peer connect failed ({path}): {err}"
                                            ));
                                        }
                                    }
                                }
                                Err(err) => log(format_args!("getSockAddress failed: {err}")),
                            }
                            return self.disconnect(car, now);
                        }
                        _ => {}
                    }
                }
                None
            }
            Stage::Peer { peer, register_serial, pending_read, pending_set } => {
                if let Err(err) = peer.drive(now) {
                    log(format_args!("sensor peer disconnected: {err}"));
                    return self.disconnect(car, now);
                }
                let mut ack = None;
                while let Some(ev) = peer.pop_event() {
                    match ev {
                        Event::Ready => {
                            if self.subscribed.is_empty() {
                                self.reconnect_attempt = 0;
                                car.on_connected(now);
                                continue;
                            }
                            let Ok(ids_body) = encode_signal_ids(&self.subscribed) else {
                                return self.disconnect(car, now);
                            };
                            match (
                                peer.call(
                                    sensor_method("registerFor"),
                                    &ids_body,
                                    now + CALL_TIMEOUT,
                                ),
                                peer.call(
                                    sensor_method("getSignals"),
                                    &ids_body,
                                    now + CALL_TIMEOUT,
                                ),
                            ) {
                                (Ok(r), Ok(g)) => {
                                    *register_serial = Some(r);
                                    *pending_read = Some(g);
                                    self.pending_subscribe.clear();
                                    self.first_push_due = self.subscribed.clone();
                                    self.last_poll_read = Some(now);
                                }
                                _ => return self.disconnect(car, now),
                            }
                        }
                        Event::Reply { serial, result } if Some(serial) == *register_serial => {
                            *register_serial = None;
                            if let Err(err) = result {
                                log(format_args!("registerFor failed: {err}"));
                                return self.disconnect(car, now);
                            }
                            if !car.is_connected() {
                                car.on_connected(now);
                            }
                        }
                        Event::Reply { serial, result } if Some(serial) == *pending_read => {
                            *pending_read = None;
                            match result {
                                Ok(reply) => {
                                    if let Ok(mut r) = reply.body.reader("a(iiay)")
                                        && let Ok(list) = decode_signal_list(&mut r)
                                    {
                                        self.reconnect_attempt = 0;
                                        for item in list {
                                            car.apply_signal(
                                                item.id,
                                                &item.data,
                                                ValueSource::Read,
                                                now,
                                            );
                                        }
                                    } else {
                                        log(format_args!("malformed getSignals reply"));
                                    }
                                }
                                Err(err) => {
                                    log(format_args!("getSignals failed: {err}"));
                                    if matches!(
                                        err,
                                        DbusError::Timeout
                                            | DbusError::Disconnected
                                            | DbusError::Io(_)
                                    ) {
                                        return self.disconnect(car, now);
                                    }
                                }
                            }
                        }
                        Event::Reply { serial, result }
                            if pending_set.is_some_and(|(s, _)| s == serial) =>
                        {
                            if let Some((_, pressed)) = pending_set.take() {
                                ack = Some(ButtonAck { pressed, ok: result.is_ok() });
                            }
                        }
                        Event::Signal(sig) if sig.member == "newSignalNotification" => {
                            apply_notification(&sig, &mut self.first_push_due, car, now);
                        }
                        _ => {}
                    }
                }
                self.maybe_flush_pending_subscriptions(now);
                self.maybe_poll_reads(car, now);
                ack
            }
        }
    }

    fn maybe_flush_pending_subscriptions(&mut self, now: Instant) {
        if self.pending_subscribe.is_empty() {
            return;
        }
        let Stage::Peer { peer, register_serial, pending_read, .. } = &mut self.stage else {
            return;
        };
        if !peer.is_ready() || register_serial.is_some() {
            return;
        }
        let ids = std::mem::take(&mut self.pending_subscribe);
        let Ok(body) = encode_signal_ids(&ids) else {
            return;
        };
        if let Ok(r) = peer.call(sensor_method("registerFor"), &body, now + CALL_TIMEOUT) {
            *register_serial = Some(r);
            for &id in &ids {
                if !self.first_push_due.contains(&id) {
                    self.first_push_due.push(id);
                }
            }
            if pending_read.is_none()
                && let Ok(g) = peer.call(sensor_method("getSignals"), &body, now + CALL_TIMEOUT)
            {
                *pending_read = Some(g);
            }
        } else {
            self.pending_subscribe = ids;
        }
    }

    /// Returns when the next periodic or 5-second fallback `getSignals` read is due, or `None`
    /// while a read is already in flight or nothing needs polling.
    fn next_read_at(&self, car: &Car) -> Option<Instant> {
        let Stage::Peer { pending_read: None, .. } = &self.stage else {
            return None;
        };
        if !car.is_connected() || self.subscribed.is_empty() {
            return None;
        }
        // Every read contains the ignition, so the last one is also the ignition's last one.
        let Some(last) = self.last_poll_read else {
            return Some(Instant::now());
        };
        let retry = last + POLL_INTERVAL;
        if !car.is_ignition_on() {
            return Some(retry);
        }
        let others = self
            .subscribed
            .iter()
            .filter(|&&id| id != IGNITION_ID)
            .filter_map(|&id| car.next_poll_read_at(id))
            .min();
        let check =
            last + if car.wants_fast_poll() { POLL_INTERVAL } else { IGNITION_CHECK_INTERVAL };
        Some(others.map_or(check, |due| due.max(retry).min(check)))
    }

    fn maybe_poll_reads(&mut self, car: &Car, now: Instant) {
        let Some(due) = self.next_read_at(car) else {
            return;
        };
        if now < due {
            return;
        }
        let fast = car.wants_fast_poll();
        let ids: Vec<i32> = self
            .subscribed
            .iter()
            .copied()
            .filter(|&id| {
                fast || id == IGNITION_ID
                    || car.is_ignition_unknown()
                    || car.next_poll_read_at(id).is_some_and(|t| now >= t)
            })
            .collect();
        let Stage::Peer { peer, pending_read, .. } = &mut self.stage else {
            return;
        };
        // Counts even if the call can't be sent, so that a failure is retried a second later
        // instead of at once.
        self.last_poll_read = Some(now);
        if let Ok(body) = encode_signal_ids(&ids)
            && let Ok(ser) = peer.call(sensor_method("getSignals"), &body, now + CALL_TIMEOUT)
        {
            *pending_read = Some(ser);
        }
    }

    /// Sends a single switch button state (`1` = pressed, `0` = released) via `setSignals`.
    pub(crate) fn send_button(&mut self, switch: Switch, pressed: bool, now: Instant) -> bool {
        let val = u8::from(pressed);
        self.send_signals(&[(switch.button_signal_id(), 0, &[val])], pressed, now)
    }

    /// Sends release (`0`) for all switches in [`Switch::ALL`].
    pub(crate) fn send_release_all(&mut self, now: Instant) -> bool {
        let pairs: Vec<(i32, i32, &[u8])> =
            Switch::ALL.iter().map(|s| (s.button_signal_id(), 0, &[0u8][..])).collect();
        self.send_signals(&pairs, false, now)
    }

    fn send_signals(&mut self, pairs: &[(i32, i32, &[u8])], pressed: bool, now: Instant) -> bool {
        let Stage::Peer { peer, pending_set, .. } = &mut self.stage else {
            return false;
        };
        if !peer.is_ready() {
            return false;
        }
        let Ok(body) = encode_set_signals(pairs) else {
            return false;
        };
        match peer.call(sensor_method("setSignals"), &body, now + CALL_TIMEOUT) {
            Ok(ser) => {
                *pending_set = Some((ser, pressed));
                true
            }
            Err(_) => false,
        }
    }

    /// Returns `true` when the peer connection is ready to accept `setSignals` calls.
    pub(crate) fn is_peer_ready(&self) -> bool {
        matches!(&self.stage, Stage::Peer { peer, .. } if peer.is_ready())
    }

    /// Returns the earliest deadline needed by the active connection, signal reads, or reconnect.
    pub(crate) fn next_deadline(&self, car: &Car) -> Option<Instant> {
        let mut dl = match &self.stage {
            Stage::Disconnected { retry_at } => Some(*retry_at),
            Stage::GettingAddress { sys, .. } => sys.next_deadline(),
            Stage::Peer { peer, .. } => peer.next_deadline(),
        };
        if let Some(read_at) = self.next_read_at(car) {
            dl = Some(match dl {
                Some(cur) => cur.min(read_at),
                None => read_at,
            });
        }
        dl
    }

    #[cfg(unix)]
    pub(crate) fn poll_fd(&self) -> Option<(std::os::unix::io::RawFd, bool)>
    where
        S: std::os::unix::io::AsRawFd,
    {
        match &self.stage {
            Stage::Disconnected { .. } => None,
            Stage::GettingAddress { sys, .. } => {
                Some((sys.stream().as_raw_fd(), sys.wants_write()))
            }
            Stage::Peer { peer, .. } => Some((peer.stream().as_raw_fd(), peer.wants_write())),
        }
    }

    /// Waits until `until`, this session's next internal deadline, socket activity, or shutdown
    /// wakeup (`poll` ignores negative file descriptors).
    #[cfg(unix)]
    pub(crate) fn poll_with_shutdown(
        &self,
        car: &Car,
        shutdown: &crate::shutdown::Shutdown,
        until: Instant,
    ) where
        S: std::os::unix::io::AsRawFd,
    {
        use crate::sys::{POLLIN, POLLOUT, PollFd, poll_fds};

        let now = Instant::now();
        let mut max_wait = until.saturating_duration_since(now);
        if let Some(dl) = self.next_deadline(car) {
            max_wait = max_wait.min(dl.saturating_duration_since(now));
        }

        let (sfd, sevents) = match self.poll_fd() {
            Some((fd, wants_write)) => (fd, if wants_write { POLLIN | POLLOUT } else { POLLIN }),
            None => (-1, 0),
        };
        let wfd = shutdown.wake_fd().unwrap_or(-1);
        let mut fds = [
            PollFd { fd: sfd, events: sevents, revents: 0 },
            PollFd { fd: wfd, events: POLLIN, revents: 0 },
        ];
        if sfd >= 0 || wfd >= 0 {
            poll_fds(&mut fds, max_wait);
            shutdown.drain_wake();
        } else if !max_wait.is_zero() {
            std::thread::sleep(max_wait);
        }
    }
}

fn apply_notification(
    sig: &nac_dbus::Signal,
    first_push_due: &mut Vec<i32>,
    car: &mut Car,
    now: Instant,
) {
    if let Ok(mut r) = sig.body.reader("a(iiay)")
        && let Ok(list) = decode_signal_list(&mut r)
    {
        for item in list {
            let source = if let Some(pos) = first_push_due.iter().position(|&id| id == item.id) {
                first_push_due.swap_remove(pos);
                ValueSource::Read
            } else {
                ValueSource::Push
            };
            car.apply_signal(item.id, &item.data, source, now);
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

    use crate::signal::{IGNITION, IGNITION_ID, STOP_START, STOP_START_ID, StopStart};

    #[derive(Default)]
    struct SharedBuf {
        rx: VecDeque<u8>,
        tx: Vec<u8>,
        closed: bool,
    }

    #[derive(Clone)]
    struct MemStream(Rc<RefCell<SharedBuf>>);

    impl MemStream {
        fn new() -> Self {
            Self(Rc::new(RefCell::new(SharedBuf::default())))
        }
        fn push_rx(&self, data: &[u8]) {
            self.0.borrow_mut().rx.extend(data);
        }
        fn take_tx(&self) -> Vec<u8> {
            std::mem::take(&mut self.0.borrow_mut().tx)
        }
        fn close(&self) {
            self.0.borrow_mut().closed = true;
        }
    }

    impl Read for MemStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let mut b = self.0.borrow_mut();
            if b.rx.is_empty() {
                if b.closed {
                    return Ok(0);
                }
                return Err(io::Error::from(io::ErrorKind::WouldBlock));
            }
            let n = buf.len().min(b.rx.len());
            for slot in &mut buf[..n] {
                *slot = b.rx.pop_front().unwrap();
            }
            Ok(n)
        }
    }

    impl Write for MemStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().tx.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn wire_reply(
        kind: u8,
        serial: u32,
        reply_to: u32,
        err_name: Option<&str>,
        body: &Body,
    ) -> Vec<u8> {
        let mut fields = Body::new();
        fields
            .structure(|s| {
                s.byte(5);
                s.variant("u", |v| {
                    v.uint32(reply_to);
                    Ok(())
                })?;
                Ok(())
            })
            .unwrap();
        if let Some(name) = err_name {
            fields
                .structure(|s| {
                    s.byte(4);
                    s.variant("s", |v| {
                        v.string(name)?;
                        Ok(())
                    })?;
                    Ok(())
                })
                .unwrap();
        }
        if !body.signature().is_empty() {
            fields
                .structure(|s| {
                    s.byte(8);
                    s.variant("g", |v| {
                        v.dbus_signature(body.signature())?;
                        Ok(())
                    })?;
                    Ok(())
                })
                .unwrap();
        }
        let hdr_end = (16 + fields.bytes().len()).next_multiple_of(8);
        let mut out = vec![b'l', kind, 0, 1];
        out.extend_from_slice(&(body.bytes().len() as u32).to_le_bytes());
        out.extend_from_slice(&serial.to_le_bytes());
        out.extend_from_slice(&(fields.bytes().len() as u32).to_le_bytes());
        out.extend_from_slice(fields.bytes());
        out.resize(hdr_end, 0);
        out.extend_from_slice(body.bytes());
        out
    }

    fn wire_signal(serial: u32, body: &Body) -> Vec<u8> {
        let mut fields = Body::new();
        for (code, sig, val) in [
            (1u8, "o", SENSOR_SRV_PATH),
            (2u8, "s", SENSOR_SRV_IFACE),
            (3u8, "s", "newSignalNotification"),
        ] {
            fields
                .structure(|s| {
                    s.byte(code);
                    s.variant(sig, |v| {
                        if sig == "o" {
                            v.object_path(val)?;
                        } else {
                            v.string(val)?;
                        }
                        Ok(())
                    })?;
                    Ok(())
                })
                .unwrap();
        }
        fields
            .structure(|s| {
                s.byte(8);
                s.variant("g", |v| {
                    v.dbus_signature(body.signature())?;
                    Ok(())
                })?;
                Ok(())
            })
            .unwrap();
        let hdr_end = (16 + fields.bytes().len()).next_multiple_of(8);
        let mut out = vec![b'l', 4, 0, 1];
        out.extend_from_slice(&(body.bytes().len() as u32).to_le_bytes());
        out.extend_from_slice(&serial.to_le_bytes());
        out.extend_from_slice(&(fields.bytes().len() as u32).to_le_bytes());
        out.extend_from_slice(fields.bytes());
        out.resize(hdr_end, 0);
        out.extend_from_slice(body.bytes());
        out
    }

    fn connect_peer(
        t0: Instant,
        session: &mut SensorSession<MemStream>,
        car: &mut Car,
    ) -> (MemStream, MemStream) {
        let sys = MemStream::new();
        let peer = MemStream::new();
        let mut open = |path: &str, mode: Mode, dl: Instant| {
            if path == nac_dbus::SYSTEM_BUS_PATH {
                Ok(Connection::new(sys.clone(), mode, 0, dl))
            } else {
                Ok(Connection::new(peer.clone(), mode, 0, dl))
            }
        };
        session.step(t0, car, &mut open);
        sys.push_rx(b"OK 1\r\n");
        session.step(t0, car, &mut open);
        let mut hello_rep = Body::new();
        hello_rep.string(":1.42").unwrap();
        sys.push_rx(&wire_reply(2, 10, 1, None, &hello_rep));
        session.step(t0, car, &mut open);
        let mut addr_rep = Body::new();
        addr_rep.string("unix:path=/tmp/ovip-SensorServer7,guid=abc").unwrap();
        sys.push_rx(&wire_reply(2, 11, 2, None, &addr_rep));
        session.step(t0, car, &mut open);
        peer.push_rx(b"OK 2\r\n");
        session.step(t0, car, &mut open);
        (sys, peer)
    }

    #[test]
    fn full_session_lifecycle_connects_pushes_sets_and_reconnects_with_backoff() {
        let t0 = Instant::now();
        let mut car = Car::new();
        let mut session = SensorSession::new(t0, &[IGNITION_ID, STOP_START_ID]);
        let (_sys, peer) = connect_peer(t0, &mut session, &mut car);
        let mut dummy_open = |_p: &str, _m: Mode, _d: Instant| {
            Err::<Connection<MemStream>, _>(DbusError::Disconnected)
        };

        assert!(session.is_peer_ready());
        assert!(!peer.take_tx().is_empty());

        peer.push_rx(&wire_reply(2, 20, 1, None, &Body::new()));
        let init_list =
            encode_set_signals(&[(IGNITION_ID, 0, &[1]), (STOP_START_ID, 0, &[0])]).unwrap();
        peer.push_rx(&wire_reply(2, 21, 2, None, &init_list));
        session.step(t0, &mut car, &mut dummy_open);
        assert!(car.is_connected());
        assert_eq!(car.get(IGNITION), Some(true));
        assert_eq!(car.get(STOP_START), None);

        // First notification after registerFor is SensorFramework's cached value -> Read (still
        // unknown at +50 ms).
        let cached_list = encode_set_signals(&[(STOP_START_ID, 0, &[1])]).unwrap();
        peer.push_rx(&wire_signal(22, &cached_list));
        session.step(t0 + Duration::from_millis(50), &mut car, &mut dummy_open);
        assert_eq!(car.get(STOP_START), None);

        // Second notification for STOP_START is a real change -> Push (known immediately).
        let push_list = encode_set_signals(&[(STOP_START_ID, 0, &[1])]).unwrap();
        peer.push_rx(&wire_signal(23, &push_list));
        session.step(t0 + Duration::from_millis(55), &mut car, &mut dummy_open);
        assert_eq!(car.get(STOP_START), Some(StopStart::Off));

        assert!(session.send_button(Switch::StopStart, true, t0 + Duration::from_millis(60)));
        peer.push_rx(&wire_reply(2, 24, 3, None, &Body::new()));
        assert_eq!(
            session.step(t0 + Duration::from_millis(70), &mut car, &mut dummy_open),
            Some(ButtonAck { pressed: true, ok: true })
        );

        assert!(session.send_button(Switch::StopStart, false, t0 + Duration::from_millis(210)));
        peer.close();
        assert_eq!(
            session.step(t0 + Duration::from_millis(220), &mut car, &mut dummy_open),
            Some(ButtonAck { pressed: false, ok: false })
        );
        assert!(!car.is_connected());
        assert_eq!(session.next_deadline(&car), Some(t0 + Duration::from_millis(1220)));
    }

    #[test]
    fn next_deadline_does_not_return_past_while_read_is_pending() {
        let t0 = Instant::now();
        let mut car = Car::new();
        let mut session = SensorSession::new(t0, &[IGNITION_ID]);
        let (_sys, peer) = connect_peer(t0, &mut session, &mut car);
        let mut dummy_open = |_p: &str, _m: Mode, _d: Instant| {
            Err::<Connection<MemStream>, _>(DbusError::Disconnected)
        };

        // registerFor (serial 1) succeeds, while initial getSignals (serial 2) is still pending.
        peer.push_rx(&wire_reply(2, 20, 1, None, &Body::new()));
        session.step(t0, &mut car, &mut dummy_open);
        assert!(car.is_connected());
        assert!(car.is_ignition_unknown());

        // Even 1.5 s later (past POLL_INTERVAL = 1 s), while getSignals is still pending,
        // next_deadline must point to the in-flight call's 3 s timeout, NOT a past retry time.
        let t_mid = t0 + Duration::from_millis(1500);
        session.step(t_mid, &mut car, &mut dummy_open);
        let dl = session.next_deadline(&car).unwrap();
        assert!(dl > t_mid, "expected future call timeout, got {dl:?} <= {t_mid:?}");
        assert_eq!(dl, t0 + CALL_TIMEOUT);
    }

    #[test]
    fn a_value_with_a_time_counts_like_one_without() {
        let t0 = Instant::now();
        let mut car = Car::new();
        car.on_connected(t0);
        for (time, value) in [(0, 1), (89_182, 0), (91_486, 1)] {
            let body = encode_set_signals(&[(IGNITION_ID, time, &[value])]).unwrap();
            let list = decode_signal_list(&mut body.reader("a(iiay)").unwrap()).unwrap();
            car.apply_signal(list[0].id, &list[0].data, ValueSource::Push, t0);
            assert_eq!(car.is_ignition_on(), value == 1);
        }
    }

    #[test]
    fn an_ignition_change_whose_push_was_lost_is_found_by_reading() {
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        let mut car = Car::new();
        let mut session = SensorSession::new(t0, &[IGNITION_ID]);
        let (_sys, peer) = connect_peer(t0, &mut session, &mut car);
        let mut dummy_open = |_p: &str, _m: Mode, _d: Instant| {
            Err::<Connection<MemStream>, _>(DbusError::Disconnected)
        };
        let ignition = |value| encode_set_signals(&[(IGNITION_ID, 0, &[value])]).unwrap();

        // registerFor (serial 1) and the first getSignals (serial 2): the ignition is on.
        peer.push_rx(&wire_reply(2, 20, 1, None, &Body::new()));
        peer.push_rx(&wire_reply(2, 21, 2, None, &ignition(1)));
        session.step(t0, &mut car, &mut dummy_open);
        assert!(car.is_ignition_on());

        // It goes off, and nobody tells us. The next look (serial 3) is ten seconds later.
        assert_eq!(session.next_read_at(&car), Some(at(10)));
        session.step(at(10), &mut car, &mut dummy_open);
        peer.push_rx(&wire_reply(2, 22, 3, None, &ignition(0)));
        session.step(at(10), &mut car, &mut dummy_open);
        assert!(car.is_ignition_off());

        // It goes on again, and that is lost, too: a second later we know (serial 4).
        assert_eq!(session.next_read_at(&car), Some(at(11)));
        session.step(at(11), &mut car, &mut dummy_open);
        peer.push_rx(&wire_reply(2, 23, 4, None, &ignition(1)));
        session.step(at(11), &mut car, &mut dummy_open);
        assert!(car.is_ignition_on());
    }

    #[test]
    fn failed_register_for_disconnects_and_backs_off() {
        let t0 = Instant::now();
        let mut car = Car::new();
        let mut session = SensorSession::new(t0, &[IGNITION_ID, STOP_START_ID]);
        let (_sys, peer) = connect_peer(t0, &mut session, &mut car);
        let mut dummy_open = |_p: &str, _m: Mode, _d: Instant| {
            Err::<Connection<MemStream>, _>(DbusError::Disconnected)
        };

        // Service returns ERROR for registerFor (serial 1).
        peer.push_rx(&wire_reply(3, 20, 1, Some("org.example.Fail"), &Body::new()));
        session.step(t0, &mut car, &mut dummy_open);
        assert!(!car.is_connected());
        assert_eq!(session.next_deadline(&car), Some(t0 + Duration::from_secs(1)));
    }

    #[test]
    fn failed_initial_get_signals_retries_after_one_second_until_ignition_known() {
        let t0 = Instant::now();
        let mut car = Car::new();
        let mut session = SensorSession::new(t0, &[IGNITION_ID, STOP_START_ID]);
        let (_sys, peer) = connect_peer(t0, &mut session, &mut car);
        let mut dummy_open = |_p: &str, _m: Mode, _d: Instant| {
            Err::<Connection<MemStream>, _>(DbusError::Disconnected)
        };
        // Flush initial registerFor + getSignals before testing the retry rate-limit.
        session.step(t0, &mut car, &mut dummy_open);
        peer.take_tx();

        // registerFor (serial 1) succeeds, initial getSignals (serial 2) fails with ERROR.
        peer.push_rx(&wire_reply(2, 20, 1, None, &Body::new()));
        peer.push_rx(&wire_reply(3, 21, 2, Some("org.example.Busy"), &Body::new()));
        session.step(t0, &mut car, &mut dummy_open);
        assert!(car.is_connected());
        assert!(car.is_ignition_unknown());
        // Before 1 s has elapsed, no retry is sent.
        session.step(t0 + Duration::from_millis(500), &mut car, &mut dummy_open);
        assert!(peer.take_tx().is_empty());

        // At +1 s, SensorSession automatically re-issues getSignals (serial 3).
        session.step(t0 + Duration::from_secs(1), &mut car, &mut dummy_open);
        session.step(t0 + Duration::from_secs(1), &mut car, &mut dummy_open);
        assert!(!peer.take_tx().is_empty());
        let ok_list = encode_set_signals(&[(IGNITION_ID, 0, &[1])]).unwrap();
        peer.push_rx(&wire_reply(2, 22, 3, None, &ok_list));
        session.step(t0 + Duration::from_secs(1), &mut car, &mut dummy_open);
        assert_eq!(car.get(IGNITION), Some(true));
    }

    #[test]
    fn silent_handshake_times_out_and_backs_off() {
        let t0 = Instant::now();
        let mut car = Car::new();
        let mut session = SensorSession::new(t0, &[IGNITION_ID]);
        let sys = MemStream::new();
        let mut open =
            |_p: &str, mode: Mode, dl: Instant| Ok(Connection::new(sys.clone(), mode, 0, dl));

        session.step(t0, &mut car, &mut open);
        // Peer stays completely silent past CALL_TIMEOUT (3 s).
        session.step(t0 + CALL_TIMEOUT, &mut car, &mut open);
        assert!(!car.is_connected());
        assert_eq!(session.next_deadline(&car), Some(t0 + CALL_TIMEOUT + Duration::from_secs(1)));
    }

    #[test]
    fn session_backs_off_1_2_4_10_10_seconds_when_bus_is_unavailable() {
        let t0 = Instant::now();
        let mut car = Car::new();
        let mut session: SensorSession<MemStream> = SensorSession::new(t0, &[IGNITION_ID]);
        let mut fail_open = |_path: &str, _mode: Mode, _dl: Instant| Err(DbusError::Disconnected);

        let mut now = t0;
        for expected_secs in [1u64, 2, 4, 10, 10] {
            session.step(now, &mut car, &mut fail_open);
            assert_eq!(session.next_deadline(&car), Some(now + Duration::from_secs(expected_secs)));
            now += Duration::from_secs(expected_secs);
        }
    }

    #[test]
    fn lazy_subscribe_registers_new_signals_on_live_peer_with_read_first_push_rule() {
        use crate::signal::{SPEED_KMH, SPEED_KMH_ID};

        let t0 = Instant::now();
        let mut car = Car::new();
        let mut session = SensorSession::new(t0, &[IGNITION_ID]);
        let (_sys, peer) = connect_peer(t0, &mut session, &mut car);
        let mut dummy_open = |_p: &str, _m: Mode, _d: Instant| {
            Err::<Connection<MemStream>, _>(DbusError::Disconnected)
        };

        // Complete initial registerFor (1) and getSignals (2) with IGNITION = 1.
        peer.push_rx(&wire_reply(2, 20, 1, None, &Body::new()));
        let init = encode_set_signals(&[(IGNITION_ID, 0, &[1])]).unwrap();
        peer.push_rx(&wire_reply(2, 21, 2, None, &init));
        session.step(t0, &mut car, &mut dummy_open);
        peer.take_tx();
        assert_eq!(car.get(IGNITION), Some(true));

        // Lazily subscribe to SPEED_KMH (+ companion SPEED_VALID) on the live peer.
        use crate::signal::SPEED_VALID_ID;
        session.subscribe(&[SPEED_KMH_ID, SPEED_VALID_ID]);
        session.step(t0 + Duration::from_millis(10), &mut car, &mut dummy_open);
        session.step(t0 + Duration::from_millis(10), &mut car, &mut dummy_open);
        assert!(!peer.take_tx().is_empty(), "expected registerFor/getSignals for lazy signal");

        // Reply to lazy registerFor (3) and getSignals (4).
        peer.push_rx(&wire_reply(2, 22, 3, None, &Body::new()));
        let cached =
            encode_set_signals(&[(SPEED_KMH_ID, 0, &[0x13, 0x88]), (SPEED_VALID_ID, 0, &[1])])
                .unwrap();
        peer.push_rx(&wire_reply(2, 23, 4, None, &cached));
        // First notification after registerFor is cached -> Read (unknown before 5 s).
        peer.push_rx(&wire_signal(24, &cached));
        session.step(t0 + Duration::from_millis(20), &mut car, &mut dummy_open);
        assert_eq!(car.get(SPEED_KMH), None);

        // Second notification is a real change -> Push (known immediately as 50.00 km/h).
        peer.push_rx(&wire_signal(25, &cached));
        session.step(t0 + Duration::from_millis(30), &mut car, &mut dummy_open);
        assert_eq!(car.get(SPEED_KMH), Some(50.0));

        // Lazily subscribing >5 s after connect + ignition on must NOT reset connected_since, so
        // its initial cached Read is accepted immediately without another 5 s wait.
        use crate::signal::{RANGE_INHIBIT_ID, RANGE_KM, RANGE_KM_ID};
        let t_late = t0 + Duration::from_secs(10);
        session.subscribe(&[RANGE_KM_ID, RANGE_INHIBIT_ID]);
        session.step(t_late, &mut car, &mut dummy_open);
        session.step(t_late, &mut car, &mut dummy_open);
        peer.take_tx();
        peer.push_rx(&wire_reply(2, 26, 5, None, &Body::new()));
        let range_list =
            encode_set_signals(&[(RANGE_KM_ID, 0, &[0x02, 0x1c]), (RANGE_INHIBIT_ID, 0, &[0])])
                .unwrap();
        peer.push_rx(&wire_reply(2, 27, 6, None, &range_list));
        session.step(t_late, &mut car, &mut dummy_open);
        assert_eq!(car.get(RANGE_KM), Some(540.0));
    }

    #[test]
    fn get_signals_timeout_clears_values_to_unknown_and_reconnects() {
        use crate::signal::{SPEED_KMH, SPEED_KMH_ID, SPEED_VALID_ID};

        let t0 = Instant::now();
        let mut car = Car::new();
        let mut session = SensorSession::new(t0, &[IGNITION_ID, SPEED_KMH_ID, SPEED_VALID_ID]);
        let (_sys, peer) = connect_peer(t0, &mut session, &mut car);
        let mut dummy_open = |_p: &str, _m: Mode, _d: Instant| {
            Err::<Connection<MemStream>, _>(DbusError::Disconnected)
        };

        // Initial registerFor (1) + getSignals (2) succeed with IGNITION=1, SPEED=0, VALID=1.
        peer.push_rx(&wire_reply(2, 20, 1, None, &Body::new()));
        let init = encode_set_signals(&[
            (IGNITION_ID, 0, &[1]),
            (SPEED_KMH_ID, 0, &[0x00, 0x00]),
            (SPEED_VALID_ID, 0, &[1]),
        ])
        .unwrap();
        peer.push_rx(&wire_reply(2, 21, 2, None, &init));
        session.step(t0, &mut car, &mut dummy_open);
        // Push SPEED_KMH and SPEED_VALID so values are immediately known before 5 s.
        peer.push_rx(&wire_signal(22, &init));
        peer.push_rx(&wire_signal(23, &init));
        session.step(t0 + Duration::from_millis(20), &mut car, &mut dummy_open);
        peer.take_tx();
        assert_eq!(car.get(SPEED_KMH), Some(0.0));

        // Enable fast poll (1 s) and let the peer keep its socket open without answering.
        car.set_fast_poll(true);
        let t_poll = t0 + Duration::from_secs(2);
        session.step(t_poll, &mut car, &mut dummy_open);
        session.step(t_poll, &mut car, &mut dummy_open);
        assert!(!peer.take_tx().is_empty(), "expected periodic getSignals poll at 1 s");

        // Advance past CALL_TIMEOUT (3 s): timeout MUST disconnect and clear all values to None.
        let t_timeout = t_poll + CALL_TIMEOUT + Duration::from_millis(10);
        session.step(t_timeout, &mut car, &mut dummy_open);
        assert!(!car.is_connected());
        assert_eq!(car.get(IGNITION), None);
        assert_eq!(car.get(SPEED_KMH), None);
        assert!(session.next_deadline(&car).is_some(), "expected reconnect timer scheduled");
    }

    #[test]
    fn get_signals_timeout_after_register_keeps_increasing_backoff() {
        let mut now = Instant::now();
        let mut car = Car::new();
        let mut session = SensorSession::new(now, &[IGNITION_ID]);
        let mut dummy_open = |_p: &str, _m: Mode, _d: Instant| {
            Err::<Connection<MemStream>, _>(DbusError::Disconnected)
        };

        let mut delays = Vec::new();
        for _ in 0..3 {
            let (_sys, peer) = connect_peer(now, &mut session, &mut car);
            // Service always answers registerFor (1), never answers getSignals (2).
            peer.push_rx(&wire_reply(2, 20, 1, None, &Body::new()));
            session.step(now, &mut car, &mut dummy_open);
            assert!(car.is_connected());

            now += CALL_TIMEOUT + Duration::from_millis(10);
            session.step(now, &mut car, &mut dummy_open);
            assert!(!car.is_connected());
            let next = session.next_deadline(&car).expect("reconnect timer must be scheduled");
            delays.push(next.saturating_duration_since(now));
            now = next;
        }

        assert_eq!(
            delays,
            vec![Duration::from_secs(1), Duration::from_secs(2), Duration::from_secs(4)],
            "backoff must grow when getSignals keeps timing out after registerFor"
        );
    }

    #[test]
    fn parse_sock_address_strips_unix_prefix_and_guid_params() {
        let mut b = Body::new();
        b.string("unix:path=/tmp/ovip-SensorServer32,guid=deadbeef").unwrap();
        let rep = Reply { body: b };
        assert_eq!(parse_sock_address(&rep).unwrap(), "/tmp/ovip-SensorServer32");

        let mut empty = Body::new();
        empty.string("unix:path=").unwrap();
        assert!(parse_sock_address(&Reply { body: empty }).is_err());
    }
}
