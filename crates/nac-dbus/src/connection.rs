//! Non-blocking D-Bus connection state machine over an arbitrary byte stream.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::time::Instant;

use crate::message::{
    ERROR, Header, METHOD_CALL, METHOD_RETURN, NO_AUTO_START, RawMessage, SIGNAL, encode_message,
    message_len, parse_message,
};
use crate::wire::Body;
use crate::{
    Error, Event, MAX_EVENTS, MAX_MESSAGE_BYTES, MAX_PENDING_CALLS, MAX_TX_BYTES, Method,
    MethodCall, Mode, Reply, Serial, Signal,
};

const MAX_AUTH_LINE: usize = 1024;
const MAX_RX_BYTES: usize = MAX_MESSAGE_BYTES + 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Auth,
    Hello(Serial),
    Ready,
}

#[derive(Debug, Clone, Copy)]
struct PendingCall {
    serial: Serial,
    deadline: Instant,
}

/// Non-blocking D-Bus connection state machine driven from a single `poll` loop.
///
/// The underlying stream `S` must be non-blocking (returning `WouldBlock` when no data can be
/// read or written). Call [`Connection::drive`] whenever the stream becomes readable or writable,
/// or when [`Connection::next_deadline`] is reached, and drain [`Connection::pop_event`].
pub struct Connection<S> {
    stream: S,
    mode: Mode,
    phase: Phase,
    handshake_deadline: Instant,
    next_serial: u32,
    tx: VecDeque<u8>,
    rx: Vec<u8>,
    rx_head: usize,
    eof: bool,
    pending: Vec<PendingCall>,
    events: VecDeque<Event>,
}

impl<S: Read + Write> Connection<S> {
    /// Creates a new connection over `stream` and queues the SASL `EXTERNAL` handshake for `uid`.
    pub fn new(stream: S, mode: Mode, uid: u32, handshake_deadline: Instant) -> Self {
        let mut tx = VecDeque::new();
        let uid_str = uid.to_string();
        let mut auth = String::with_capacity(24 + uid_str.len() * 2);
        auth.push_str("\0AUTH EXTERNAL ");
        for b in uid_str.as_bytes() {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            auth.push(HEX[(b >> 4) as usize] as char);
            auth.push(HEX[(b & 0x0f) as usize] as char);
        }
        auth.push_str("\r\n");
        tx.extend(auth.as_bytes());
        Self {
            stream,
            mode,
            phase: Phase::Auth,
            handshake_deadline,
            next_serial: 1,
            tx,
            rx: Vec::new(),
            rx_head: 0,
            eof: false,
            pending: Vec::new(),
            events: VecDeque::new(),
        }
    }

    /// Returns `true` once authentication (and `Hello` for [`Mode::Bus`]) has succeeded.
    pub fn is_ready(&self) -> bool {
        self.phase == Phase::Ready
    }

    /// Returns `true` if there are outbound bytes waiting to be written to the stream.
    pub fn wants_write(&self) -> bool {
        !self.tx.is_empty()
    }

    /// Returns the earliest deadline (handshake or pending call) that requires calling
    /// [`Connection::drive`].
    pub fn next_deadline(&self) -> Option<Instant> {
        let mut earliest = (self.phase != Phase::Ready).then_some(self.handshake_deadline);
        for call in &self.pending {
            earliest = Some(match earliest {
                Some(cur) => cur.min(call.deadline),
                None => call.deadline,
            });
        }
        earliest
    }

    /// Advances I/O, framing, handshake state, and call deadlines at monotonic time `now`.
    ///
    /// Applies backpressure when the event queue is full instead of dropping the connection;
    /// returns an error if the connection is broken, timed out during handshake, received
    /// malformed data, or closed after all buffered messages were parsed.
    pub fn drive(&mut self, now: Instant) -> Result<(), Error> {
        self.flush_tx()?;
        self.read_rx()?;
        self.process_rx()?;
        self.flush_tx()?;
        self.expire_deadlines(now)?;
        if self.eof && self.events.is_empty() {
            return Err(Error::Disconnected);
        }
        Ok(())
    }

    /// Pops the next decoded [`Event`], if any.
    pub fn pop_event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    /// Queues an outgoing method call with a monotonic `deadline`.
    pub fn call(
        &mut self,
        method: Method<'_>,
        body: &Body,
        deadline: Instant,
    ) -> Result<Serial, Error> {
        self.call_with_flags(method, body, 0, deadline)
    }

    /// Queues an outgoing method call with `NO_AUTO_START` set so the bus daemon will not
    /// D-Bus-activate an unstarted service.
    pub fn call_no_auto_start(
        &mut self,
        method: Method<'_>,
        body: &Body,
        deadline: Instant,
    ) -> Result<Serial, Error> {
        self.call_with_flags(method, body, NO_AUTO_START, deadline)
    }

    fn call_with_flags(
        &mut self,
        method: Method<'_>,
        body: &Body,
        flags: u8,
        deadline: Instant,
    ) -> Result<Serial, Error> {
        if self.phase != Phase::Ready {
            return Err(Error::Protocol("connection is not ready"));
        }
        if self.pending.len() >= MAX_PENDING_CALLS {
            return Err(Error::QueueFull);
        }
        let serial = self.alloc_serial();
        let bytes = encode_message(
            &Header {
                flags,
                path: Some(method.path),
                interface: Some(method.interface),
                member: Some(method.member),
                destination: Some(method.destination),
                ..Header::new(METHOD_CALL, serial)
            },
            body,
        )?;
        self.enqueue_tx(&bytes)?;
        self.pending.push(PendingCall { serial, deadline });
        Ok(serial)
    }

    /// Sends a `METHOD_RETURN` reply to an incoming [`MethodCall`].
    pub fn reply(&mut self, to: &MethodCall, body: &Body) -> Result<(), Error> {
        if self.phase != Phase::Ready {
            return Err(Error::Protocol("connection is not ready"));
        }
        let serial = self.alloc_serial();
        let bytes = encode_message(
            &Header {
                reply_to: Some(to.serial),
                destination: to.sender.as_deref(),
                ..Header::new(METHOD_RETURN, serial)
            },
            body,
        )?;
        self.enqueue_tx(&bytes)
    }

    /// Sends a D-Bus `ERROR` reply to an incoming [`MethodCall`].
    pub fn reply_error(
        &mut self,
        to: &MethodCall,
        error_name: &str,
        message: &str,
    ) -> Result<(), Error> {
        if self.phase != Phase::Ready {
            return Err(Error::Protocol("connection is not ready"));
        }
        let serial = self.alloc_serial();
        let mut body = Body::new();
        body.string(message)?;
        let bytes = encode_message(
            &Header {
                error_name: Some(error_name),
                reply_to: Some(to.serial),
                destination: to.sender.as_deref(),
                ..Header::new(ERROR, serial)
            },
            &body,
        )?;
        self.enqueue_tx(&bytes)
    }

    /// Emits a D-Bus `SIGNAL` from an object hosted on this connection.
    pub fn emit(
        &mut self,
        path: &str,
        interface: &str,
        member: &str,
        body: &Body,
    ) -> Result<(), Error> {
        if self.phase != Phase::Ready {
            return Err(Error::Protocol("connection is not ready"));
        }
        let serial = self.alloc_serial();
        let bytes = encode_message(
            &Header {
                path: Some(path),
                interface: Some(interface),
                member: Some(member),
                ..Header::new(SIGNAL, serial)
            },
            body,
        )?;
        self.enqueue_tx(&bytes)
    }

    /// Borrows the underlying stream.
    pub fn stream(&self) -> &S {
        &self.stream
    }

    /// Mutably borrows the underlying stream (useful for in-memory test transports).
    pub fn stream_mut(&mut self) -> &mut S {
        &mut self.stream
    }

    fn rx_unread(&self) -> &[u8] {
        &self.rx[self.rx_head..]
    }

    fn advance_rx(&mut self, n: usize) {
        self.rx_head += n;
        if self.rx_head == self.rx.len() {
            self.rx.clear();
            self.rx_head = 0;
        } else if self.rx_head >= 64 * 1024 && self.rx_head * 2 >= self.rx.len() {
            self.rx.drain(..self.rx_head);
            self.rx_head = 0;
        }
    }

    fn alloc_serial(&mut self) -> Serial {
        let s = self.next_serial;
        self.next_serial = self.next_serial.wrapping_add(1).max(1);
        Serial(s)
    }

    fn enqueue_tx(&mut self, bytes: &[u8]) -> Result<(), Error> {
        if self.tx.len().saturating_add(bytes.len()) > MAX_TX_BYTES {
            return Err(Error::QueueFull);
        }
        self.tx.extend(bytes);
        Ok(())
    }

    fn flush_tx(&mut self) -> Result<(), Error> {
        while !self.tx.is_empty() {
            let (head, _) = self.tx.as_slices();
            match self.stream.write(head) {
                Ok(0) => return Err(Error::Disconnected),
                Ok(n) => {
                    self.tx.drain(..n);
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err.into()),
            }
        }
        Ok(())
    }

    fn read_rx(&mut self) -> Result<(), Error> {
        if self.eof || self.events.len() >= MAX_EVENTS {
            return Ok(());
        }
        let mut chunk = [0u8; 4096];
        loop {
            let cap = if self.phase == Phase::Auth { MAX_AUTH_LINE } else { MAX_RX_BYTES };
            let unread = self.rx.len() - self.rx_head;
            if unread >= cap {
                break;
            }
            let max_read = chunk.len().min(cap - unread);
            match self.stream.read(&mut chunk[..max_read]) {
                Ok(0) => {
                    self.eof = true;
                    break;
                }
                Ok(n) => self.rx.extend_from_slice(&chunk[..n]),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err.into()),
            }
        }
        Ok(())
    }

    fn process_rx(&mut self) -> Result<(), Error> {
        if self.phase == Phase::Auth {
            let Some(pos) = self.rx_unread().windows(2).position(|w| w == b"\r\n") else {
                if self.rx_unread().len() >= MAX_AUTH_LINE {
                    return Err(Error::Protocol("SASL auth line too long"));
                }
                return Ok(());
            };
            let ok = self.rx_unread()[..pos].starts_with(b"OK ");
            self.advance_rx(pos + 2);
            if !ok {
                return Err(Error::Protocol("SASL authentication rejected"));
            }
            self.enqueue_tx(b"BEGIN\r\n")?;
            match self.mode {
                Mode::Peer => {
                    self.phase = Phase::Ready;
                    self.events.push_back(Event::Ready);
                }
                Mode::Bus => {
                    let serial = self.alloc_serial();
                    let bytes = encode_message(
                        &Header {
                            path: Some("/org/freedesktop/DBus"),
                            interface: Some("org.freedesktop.DBus"),
                            member: Some("Hello"),
                            destination: Some("org.freedesktop.DBus"),
                            ..Header::new(METHOD_CALL, serial)
                        },
                        &Body::new(),
                    )?;
                    self.enqueue_tx(&bytes)?;
                    self.phase = Phase::Hello(serial);
                }
            }
        }

        while self.events.len() < MAX_EVENTS {
            let Some(len) = message_len(self.rx_unread())? else {
                break;
            };
            if self.rx_unread().len() < len {
                break;
            }
            let raw = parse_message(&self.rx_unread()[..len])?;
            self.advance_rx(len);
            self.dispatch(raw)?;
        }
        Ok(())
    }

    fn dispatch(&mut self, raw: RawMessage) -> Result<(), Error> {
        if let Phase::Hello(hello_serial) = self.phase {
            if raw.reply_to == Some(hello_serial.0) {
                match raw.kind {
                    METHOD_RETURN => {
                        self.phase = Phase::Ready;
                        self.events.push_back(Event::Ready);
                        return Ok(());
                    }
                    ERROR => return Err(service_error(&raw)),
                    _ => return Err(Error::Protocol("unexpected reply to Hello")),
                }
            }
            // Ignore any early signals before Hello completes.
            return Ok(());
        }

        match raw.kind {
            METHOD_RETURN | ERROR => {
                let Some(reply_to) = raw.reply_to else {
                    return Err(Error::Protocol("reply missing reply_serial"));
                };
                let serial = Serial(reply_to);
                let Some(idx) = self.pending.iter().position(|p| p.serial == serial) else {
                    // Late reply to a call that already timed out: drop silently.
                    return Ok(());
                };
                self.pending.swap_remove(idx);
                let result = if raw.kind == METHOD_RETURN {
                    Ok(Reply { body: raw.body })
                } else {
                    Err(service_error(&raw))
                };
                self.events.push_back(Event::Reply { serial, result });
                Ok(())
            }
            SIGNAL => {
                let path = raw.path.ok_or(Error::Protocol("signal missing path"))?;
                let interface = raw.interface.ok_or(Error::Protocol("signal missing interface"))?;
                let member = raw.member.ok_or(Error::Protocol("signal missing member"))?;
                self.events.push_back(Event::Signal(Signal {
                    path,
                    interface,
                    member,
                    sender: raw.sender,
                    body: raw.body,
                }));
                Ok(())
            }
            METHOD_CALL => {
                let path = raw.path.ok_or(Error::Protocol("method call missing path"))?;
                let member = raw.member.ok_or(Error::Protocol("method call missing member"))?;
                self.events.push_back(Event::Call(MethodCall {
                    serial: raw.serial,
                    path,
                    interface: raw.interface,
                    member,
                    sender: raw.sender,
                    body: raw.body,
                }));
                Ok(())
            }
            _ => Err(Error::Protocol("unknown message type")),
        }
    }

    fn expire_deadlines(&mut self, now: Instant) -> Result<(), Error> {
        if self.phase != Phase::Ready && now >= self.handshake_deadline {
            return Err(Error::Timeout);
        }
        let mut i = 0;
        while i < self.pending.len() {
            if now >= self.pending[i].deadline {
                let call = self.pending.swap_remove(i);
                self.events
                    .push_back(Event::Reply { serial: call.serial, result: Err(Error::Timeout) });
            } else {
                i += 1;
            }
        }
        Ok(())
    }
}

fn service_error(raw: &RawMessage) -> Error {
    let name = raw.error_name.clone().unwrap_or_else(|| "org.freedesktop.DBus.Error".to_owned());
    let message =
        raw.body.reader("s").ok().and_then(|mut r| r.string().ok().map(ToOwned::to_owned));
    Error::Service { name, message }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct MemoryStream {
        rx: VecDeque<u8>,
        tx: Vec<u8>,
        max_write: usize,
        closed: bool,
    }

    impl MemoryStream {
        fn new() -> Self {
            Self { rx: VecDeque::new(), tx: Vec::new(), max_write: usize::MAX, closed: false }
        }

        fn push_rx(&mut self, data: &[u8]) {
            self.rx.extend(data);
        }

        fn take_tx(&mut self) -> Vec<u8> {
            std::mem::take(&mut self.tx)
        }
    }

    impl Read for MemoryStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.rx.is_empty() {
                if self.closed {
                    return Ok(0);
                }
                return Err(io::Error::from(io::ErrorKind::WouldBlock));
            }
            let n = buf.len().min(self.rx.len());
            for slot in &mut buf[..n] {
                *slot = self.rx.pop_front().unwrap();
            }
            Ok(n)
        }
    }

    impl Write for MemoryStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.max_write == 0 {
                return Err(io::Error::from(io::ErrorKind::WouldBlock));
            }
            let n = buf.len().min(self.max_write);
            self.tx.extend_from_slice(&buf[..n]);
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn peer_handshake_skips_hello_and_roundtrips_sensor_signals() {
        let t0 = Instant::now();
        let mut conn =
            Connection::new(MemoryStream::new(), Mode::Peer, 0, t0 + Duration::from_secs(2));
        conn.drive(t0).unwrap();
        assert_eq!(conn.stream_mut().take_tx(), b"\0AUTH EXTERNAL 30\r\n");
        assert!(!conn.is_ready());

        conn.stream_mut().push_rx(b"OK 1234\r\n");
        conn.drive(t0).unwrap();
        assert!(conn.is_ready());
        assert_eq!(conn.stream_mut().take_tx(), b"BEGIN\r\n");
        assert!(matches!(conn.pop_event(), Some(Event::Ready)));

        let mut body = Body::new();
        body.array("i", |a| {
            a.int32(521);
            Ok(())
        })
        .unwrap();
        assert_eq!(body.signature(), "ai");

        let method = Method {
            destination: "",
            path: "/com/contiautomotive/sensorserver",
            interface: "com.contiautomotive.sensor.ISensorServer",
            member: "getSignals",
        };
        let serial = conn.call(method, &body, t0 + Duration::from_secs(5)).unwrap();
        conn.drive(t0).unwrap();
        let wire = conn.stream_mut().take_tx();
        let parsed = parse_message(&wire).unwrap();
        assert_eq!(parsed.kind, METHOD_CALL);
        assert_eq!(u32::from_le_bytes([wire[8], wire[9], wire[10], wire[11]]), serial.0);
        assert_eq!(parsed.body.signature(), "ai");

        let mut reply_body = Body::new();
        reply_body
            .array("(iiay)", |a| {
                a.structure(|s| {
                    s.int32(521).int32(0).byte_array(&[1])?;
                    Ok(())
                })?;
                Ok(())
            })
            .unwrap();
        let reply_wire = encode_message(
            &Header { reply_to: Some(serial), ..Header::new(METHOD_RETURN, Serial(10)) },
            &reply_body,
        )
        .unwrap();
        for chunk in reply_wire.chunks(3) {
            conn.stream_mut().push_rx(chunk);
            conn.drive(t0).unwrap();
        }
        let Some(Event::Reply { serial: rser, result: Ok(rep) }) = conn.pop_event() else {
            panic!("expected reply");
        };
        assert_eq!(rser, serial);
        assert!(rep.body.reader("ai").is_err());
        let mut r = rep.body.reader("a(iiay)").unwrap();
        let mut arr = r.array(8).unwrap();
        let mut items = Vec::new();
        while !arr.is_empty() {
            arr.structure(|s| {
                items.push((s.int32()?, s.int32()?, s.byte_array()?.to_vec()));
                Ok(())
            })
            .unwrap();
        }
        assert_eq!(items, vec![(521, 0, vec![1])]);
    }

    #[test]
    fn nested_array_of_variants_and_variant_of_struct_array_align_relative_to_body() {
        let mut b = Body::new();
        // Start with a single byte so offset is non-8-aligned before containers.
        b.byte(7);
        b.array("v", |a| {
            a.variant("(ii)", |v| {
                v.structure(|s| {
                    s.int32(0x1122_3344).int32(0x5566_7788);
                    Ok(())
                })?;
                Ok(())
            })?;
            a.variant("a(ii)", |v| {
                v.array("(ii)", |inner| {
                    inner.structure(|s| {
                        s.int32(11).int32(22);
                        Ok(())
                    })?;
                    Ok(())
                })?;
                Ok(())
            })?;
            Ok(())
        })
        .unwrap();
        assert_eq!(b.signature(), "yav");

        let mut r = b.reader("yav").unwrap();
        assert_eq!(r.byte().unwrap(), 7);
        let mut arr = r.array(1).unwrap();
        arr.variant(|sig, vr| {
            assert_eq!(sig, "(ii)");
            vr.structure(|s| {
                assert_eq!(s.int32()?, 0x1122_3344);
                assert_eq!(s.int32()?, 0x5566_7788);
                Ok(())
            })
        })
        .unwrap();
        arr.variant(|sig, vr| {
            assert_eq!(sig, "a(ii)");
            let mut inner = vr.array(8)?;
            inner.structure(|s| {
                assert_eq!(s.int32()?, 11);
                assert_eq!(s.int32()?, 22);
                Ok(())
            })?;
            assert!(inner.is_empty());
            Ok(())
        })
        .unwrap();
        assert!(arr.is_empty());
    }

    #[test]
    fn signal_burst_above_max_events_applies_backpressure_without_disconnecting() {
        let t0 = Instant::now();
        let mut conn =
            Connection::new(MemoryStream::new(), Mode::Peer, 0, t0 + Duration::from_secs(2));
        conn.stream_mut().push_rx(b"OK 1\r\n");
        conn.drive(t0).unwrap();
        conn.pop_event();

        let sig_wire = encode_message(
            &Header {
                path: Some("/a"),
                interface: Some("b.c"),
                member: Some("Tick"),
                ..Header::new(SIGNAL, Serial(1))
            },
            &Body::new(),
        )
        .unwrap();
        for _ in 0..(MAX_EVENTS + 40) {
            conn.stream_mut().push_rx(&sig_wire);
        }
        // First drive fills up to MAX_EVENTS without error.
        conn.drive(t0).unwrap();
        let mut count = 0;
        while conn.pop_event().is_some() {
            count += 1;
        }
        assert_eq!(count, MAX_EVENTS);

        // Next drive drains the remaining 40 signals.
        conn.drive(t0).unwrap();
        while conn.pop_event().is_some() {
            count += 1;
        }
        assert_eq!(count, MAX_EVENTS + 40);
    }

    #[test]
    fn reply_followed_by_immediate_eof_is_still_delivered_before_disconnect() {
        let t0 = Instant::now();
        let mut conn =
            Connection::new(MemoryStream::new(), Mode::Peer, 0, t0 + Duration::from_secs(2));
        conn.stream_mut().push_rx(b"OK 1\r\n");
        conn.drive(t0).unwrap();
        conn.pop_event();

        let method = Method { destination: "", path: "/a", interface: "b.c", member: "Ping" };
        let serial = conn.call(method, &Body::new(), t0 + Duration::from_secs(5)).unwrap();
        let reply_wire = encode_message(
            &Header { reply_to: Some(serial), ..Header::new(METHOD_RETURN, Serial(2)) },
            &Body::new(),
        )
        .unwrap();
        conn.stream_mut().push_rx(&reply_wire);
        conn.stream_mut().closed = true;

        // First drive delivers the reply cleanly.
        conn.drive(t0).unwrap();
        assert!(
            matches!(conn.pop_event(), Some(Event::Reply { serial: s, result: Ok(_) }) if s == serial)
        );
        // Next drive reports Disconnected now that events are empty.
        assert!(matches!(conn.drive(t0), Err(Error::Disconnected)));
    }

    #[test]
    fn bus_handshake_sends_hello_and_times_out_if_silent() {
        let t0 = Instant::now();
        let mut conn =
            Connection::new(MemoryStream::new(), Mode::Bus, 0, t0 + Duration::from_secs(2));
        conn.drive(t0).unwrap();
        conn.stream_mut().take_tx();
        conn.stream_mut().push_rx(b"OK abc\r\n");
        conn.drive(t0).unwrap();
        assert!(!conn.is_ready());
        let sent = conn.stream_mut().take_tx();
        assert!(sent.starts_with(b"BEGIN\r\n"));
        let hello = parse_message(&sent[7..]).unwrap();
        assert_eq!(hello.member.as_deref(), Some("Hello"));

        let err = conn.drive(t0 + Duration::from_secs(2)).unwrap_err();
        assert!(matches!(err, Error::Timeout));
    }

    #[test]
    fn incoming_method_call_delivers_event_and_sends_reply_error_and_signal() {
        let t0 = Instant::now();
        let mut conn =
            Connection::new(MemoryStream::new(), Mode::Peer, 0, t0 + Duration::from_secs(2));
        conn.stream_mut().push_rx(b"OK 1\r\n");
        conn.drive(t0).unwrap();
        conn.stream_mut().take_tx();
        conn.pop_event();

        let call_wire = encode_message(
            &Header {
                path: Some("/Browser"),
                interface: Some("conn.brw.IBrowser"),
                member: Some("getState"),
                ..Header::new(METHOD_CALL, Serial(9))
            },
            &Body::new(),
        )
        .unwrap();
        conn.stream_mut().push_rx(&call_wire);
        conn.drive(t0).unwrap();

        let Some(Event::Call(call)) = conn.pop_event() else {
            panic!("expected incoming MethodCall");
        };
        assert_eq!(call.serial, Serial(9));
        assert_eq!(call.member, "getState");

        let mut rep = Body::new();
        rep.int32(1);
        conn.reply(&call, &rep).unwrap();
        conn.emit("/Browser", "conn.brw.IBrowser", "onReady", &Body::new()).unwrap();
        conn.drive(t0).unwrap();

        let out = conn.stream_mut().take_tx();
        let m1_len = message_len(&out).unwrap().unwrap();
        let m1 = parse_message(&out[..m1_len]).unwrap();
        assert_eq!(m1.kind, METHOD_RETURN);
        assert_eq!(m1.reply_to, Some(9));

        let m2 = parse_message(&out[m1_len..]).unwrap();
        assert_eq!(m2.kind, SIGNAL);
        assert_eq!(m2.member.as_deref(), Some("onReady"));
    }

    #[test]
    fn call_deadline_expires_and_late_reply_is_dropped() {
        let t0 = Instant::now();
        let mut conn =
            Connection::new(MemoryStream::new(), Mode::Peer, 0, t0 + Duration::from_secs(2));
        conn.stream_mut().push_rx(b"OK 1\r\n");
        conn.drive(t0).unwrap();
        conn.pop_event();

        let method = Method { destination: "a.b", path: "/c", interface: "d.e", member: "Ping" };
        let serial = conn.call(method, &Body::new(), t0 + Duration::from_secs(3)).unwrap();
        assert_eq!(conn.next_deadline(), Some(t0 + Duration::from_secs(3)));

        conn.drive(t0 + Duration::from_secs(3)).unwrap();
        assert!(matches!(
            conn.pop_event(),
            Some(Event::Reply { serial: s, result: Err(Error::Timeout) }) if s == serial
        ));

        let reply_wire = encode_message(
            &Header { reply_to: Some(serial), ..Header::new(METHOD_RETURN, Serial(2)) },
            &Body::new(),
        )
        .unwrap();
        conn.stream_mut().push_rx(&reply_wire);
        conn.drive(t0 + Duration::from_secs(4)).unwrap();
        assert!(conn.pop_event().is_none());
    }

    #[test]
    fn full_tx_queue_fails_instead_of_growing_unboundedly() {
        let t0 = Instant::now();
        let mut stream = MemoryStream::new();
        stream.max_write = 0;
        stream.push_rx(b"OK 1\r\n");
        let mut conn = Connection::new(stream, Mode::Peer, 0, t0 + Duration::from_secs(5));
        conn.drive(t0).unwrap();
        assert!(conn.is_ready());

        let mut big = Body::new();
        big.byte_array(&vec![0x55; 200_000]).unwrap();
        let m = Method { destination: "", path: "/a", interface: "b.c", member: "D" };
        let mut hit_limit = false;
        for _ in 0..10 {
            if matches!(conn.call(m, &big, t0 + Duration::from_secs(10)), Err(Error::QueueFull)) {
                hit_limit = true;
                break;
            }
        }
        assert!(hit_limit);
    }

    #[test]
    fn malformed_messages_and_excessive_nesting_return_errors_never_panic() {
        let t0 = Instant::now();
        let mut conn =
            Connection::new(MemoryStream::new(), Mode::Peer, 0, t0 + Duration::from_secs(2));
        conn.stream_mut().push_rx(b"OK 1\r\n");
        conn.drive(t0).unwrap();

        let mut bad = [0u8; 16];
        bad[0] = b'l';
        bad[1] = METHOD_RETURN;
        bad[3] = 1;
        bad[4..8].copy_from_slice(&(u32::MAX).to_le_bytes());
        bad[8..12].copy_from_slice(&1u32.to_le_bytes());
        conn.stream_mut().push_rx(&bad);
        assert!(matches!(conn.drive(t0), Err(Error::Protocol(_))));

        fn nest(b: &mut Body, depth: usize) -> Result<(), Error> {
            if depth == 0 {
                b.byte(1);
                return Ok(());
            }
            b.structure(|inner| nest(inner, depth - 1))?;
            Ok(())
        }
        let mut b = Body::new();
        assert!(matches!(nest(&mut b, 20), Err(Error::Protocol(_))));
    }

    #[test]
    fn mutated_valid_message_wrong_header_types_oversized_array_and_deep_reader_never_panic() {
        let mut b = Body::new();
        b.array("(iiay)", |a| {
            a.structure(|s| {
                s.int32(521).int32(0).byte_array(&[1, 2])?;
                Ok(())
            })?;
            Ok(())
        })
        .unwrap();
        let valid = encode_message(
            &Header {
                path: Some("/com/contiautomotive/sensorserver"),
                interface: Some("com.contiautomotive.sensor.ISensorServer"),
                member: Some("newSignalNotification"),
                ..Header::new(SIGNAL, Serial(1))
            },
            &b,
        )
        .unwrap();

        // Flip every byte in turn (same length): parse + read must never panic.
        for i in 0..valid.len() {
            for xor in [0x01u8, 0xff] {
                let mut mutated = valid.clone();
                mutated[i] ^= xor;
                if let Ok(msg) = parse_message(&mutated)
                    && let Ok(mut r) = msg.body.reader("a(iiay)")
                    && let Ok(mut arr) = r.array(8)
                {
                    while !arr.is_empty() {
                        if arr
                            .structure(|s| {
                                let _ = s.int32()?;
                                let _ = s.int32()?;
                                let _ = s.byte_array()?;
                                Ok(())
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        }

        // Wrong header field type: PATH (1) with signature "s" instead of "o", and code 0.
        for (bad_code, bad_sig) in [(1u8, "s"), (5u8, "s"), (0u8, "s")] {
            let mut fields = Body::new();
            fields
                .structure(|s| {
                    s.byte(bad_code);
                    s.variant(bad_sig, |v| {
                        v.string("/a")?;
                        Ok(())
                    })?;
                    Ok(())
                })
                .unwrap();
            let hdr_end = (16 + fields.bytes().len()).next_multiple_of(8);
            let mut raw = vec![b'l', SIGNAL, 0, 1];
            raw.extend_from_slice(&0u32.to_le_bytes());
            raw.extend_from_slice(&1u32.to_le_bytes());
            raw.extend_from_slice(&(fields.bytes().len() as u32).to_le_bytes());
            raw.extend_from_slice(fields.bytes());
            raw.resize(hdr_end, 0);
            assert!(matches!(parse_message(&raw), Err(Error::Protocol(_))));
        }

        // Array claiming length larger than the body must error.
        let mut bad_arr = 9999u32.to_le_bytes().to_vec();
        bad_arr.extend_from_slice(&[1, 2, 3, 4]);
        let body = Body::from_wire("ai".into(), bad_arr);
        assert!(matches!(body.reader("ai").unwrap().array(4), Err(Error::Protocol(_))));

        // Nesting too deep when reading must error.
        fn read_nested(r: &mut crate::Reader<'_>, depth: usize) -> Result<(), Error> {
            if depth == 0 {
                return Ok(());
            }
            r.structure(|inner| read_nested(inner, depth - 1))
        }
        let zeros = Body::from_wire("(i)".into(), vec![0u8; 64]);
        assert!(matches!(
            read_nested(&mut zeros.reader("(i)").unwrap(), 20),
            Err(Error::Protocol(_))
        ));
    }

    #[test]
    fn wire_types_roundtrip_and_invalid_inputs_are_rejected() {
        let mut b = Body::new();
        b.byte(0xab)
            .int32(-42)
            .uint32(0xdead_beef)
            .string("hello")
            .unwrap()
            .object_path("/Browser/IWebPageWindow1")
            .unwrap()
            .dbus_signature("a(iiay)")
            .unwrap()
            .byte_array(&[1, 2, 3])
            .unwrap()
            .variant("s", |v| {
                v.string("var")?;
                Ok(())
            })
            .unwrap();
        assert_eq!(b.signature(), "yiusogayv");

        let mut r = b.reader("yiusogayv").unwrap();
        assert_eq!(r.byte().unwrap(), 0xab);
        assert_eq!(r.int32().unwrap(), -42);
        assert_eq!(r.uint32().unwrap(), 0xdead_beef);
        assert_eq!(r.string().unwrap(), "hello");
        assert_eq!(r.object_path().unwrap(), "/Browser/IWebPageWindow1");
        assert_eq!(r.dbus_signature().unwrap(), "a(iiay)");
        assert_eq!(r.byte_array().unwrap(), &[1, 2, 3]);
        r.variant(|sig, vr| {
            assert_eq!(sig, "s");
            assert_eq!(vr.string()?, "var");
            Ok(())
        })
        .unwrap();
        assert!(r.is_empty());

        assert!(Body::new().object_path("no_leading_slash").is_err());
        assert!(Body::new().object_path("/trailing/").is_err());
        assert!(Body::new().string("bad\0str").is_err());

        let wire = encode_message(
            &Header {
                path: Some("/c"),
                interface: Some("d.e"),
                member: Some("F"),
                destination: Some("a.b"),
                ..Header::new(METHOD_CALL, Serial(1))
            },
            &b,
        )
        .unwrap();
        for len in 0..wire.len() {
            let _ = parse_message(&wire[..len]);
        }
    }

    #[test]
    fn sasl_rejection_and_oversized_auth_line_fail_cleanly() {
        let t0 = Instant::now();
        let mut conn =
            Connection::new(MemoryStream::new(), Mode::Peer, 0, t0 + Duration::from_secs(2));
        conn.stream_mut().push_rx(b"REJECTED EXTERNAL\r\n");
        assert!(matches!(conn.drive(t0), Err(Error::Protocol(_))));

        let mut conn2 =
            Connection::new(MemoryStream::new(), Mode::Peer, 0, t0 + Duration::from_secs(2));
        conn2.stream_mut().push_rx(&vec![b'A'; 2048]);
        assert!(matches!(conn2.drive(t0), Err(Error::Protocol(_))));
    }

    #[test]
    fn pending_calls_limit_returns_queue_full() {
        let t0 = Instant::now();
        let mut conn =
            Connection::new(MemoryStream::new(), Mode::Peer, 0, t0 + Duration::from_secs(2));
        conn.stream_mut().push_rx(b"OK 1\r\n");
        conn.drive(t0).unwrap();
        let m = Method { destination: "", path: "/a", interface: "b.c", member: "D" };
        for _ in 0..MAX_PENDING_CALLS {
            conn.call(m, &Body::new(), t0 + Duration::from_secs(10)).unwrap();
        }
        assert!(matches!(
            conn.call(m, &Body::new(), t0 + Duration::from_secs(10)),
            Err(Error::QueueFull)
        ));
    }

    #[test]
    fn call_no_auto_start_sets_header_flag_bit() {
        let t0 = Instant::now();
        let mut conn =
            Connection::new(MemoryStream::new(), Mode::Peer, 0, t0 + Duration::from_secs(2));
        conn.drive(t0).unwrap();
        conn.stream_mut().take_tx();
        conn.stream_mut().push_rx(b"OK 0123\r\n");
        conn.drive(t0).unwrap();
        assert!(matches!(conn.pop_event(), Some(Event::Ready)));
        conn.stream_mut().take_tx();

        let m = Method {
            destination: ":1.25",
            path: "/com/contiautomotive/Multimedia/AudioManager",
            interface: "org.genivi.audiomanager.CommandInterface",
            member: "GetListMainConnections",
        };
        conn.call(m, &Body::new(), t0 + Duration::from_secs(1)).unwrap();
        conn.drive(t0).unwrap();
        let normal = conn.stream_mut().take_tx();
        assert_eq!(normal[2], 0x00, "regular call must not set NO_AUTO_START");

        conn.call_no_auto_start(m, &Body::new(), t0 + Duration::from_secs(1)).unwrap();
        conn.drive(t0).unwrap();
        let no_auto = conn.stream_mut().take_tx();
        assert_eq!(no_auto[2], NO_AUTO_START, "call_no_auto_start must set flag 0x02");
    }
}
