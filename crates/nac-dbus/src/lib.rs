//! Non-blocking D-Bus wire protocol client for a single `poll` loop.
//!
//! Supports both the system message bus (`Mode::Bus`, sending `Hello`) and private peer-to-peer
//! D-Bus sockets such as `SensorFramework` (`Mode::Peer`, no `Hello`). All incoming bytes are
//! bounds- and type-checked against strict message, nesting and queue limits so a misbehaving peer
//! produces an error rather than a panic or unbounded memory growth.

mod connection;
mod message;
#[cfg(unix)]
mod unix;
mod wire;

use std::fmt;
use std::io;

pub use connection::Connection;
#[cfg(unix)]
pub use unix::connect_unix_stream;
pub use wire::{Body, Reader};

/// Standard path of the unit's system D-Bus socket.
pub const SYSTEM_BUS_PATH: &str = "/run/dbus/system_bus_socket";

/// Maximum total size of a single D-Bus message (header + body) in bytes.
pub const MAX_MESSAGE_BYTES: usize = 1 << 20;

/// Maximum container nesting depth (arrays, structs, variants).
pub const MAX_NESTING: u8 = 16;

/// Maximum queued outbound bytes before writes fail with [`Error::QueueFull`].
pub const MAX_TX_BYTES: usize = 1 << 20;

/// Maximum number of concurrent in-flight method calls.
pub const MAX_PENDING_CALLS: usize = 64;

/// Maximum number of unread decoded events buffered per connection.
pub const MAX_EVENTS: usize = 256;

/// Connection mode: message bus or private peer-to-peer socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// System or session message bus; sends `org.freedesktop.DBus.Hello` after SASL auth.
    Bus,
    /// Private peer-to-peer connection such as `SensorFramework`; skips `Hello`.
    Peer,
}

/// D-Bus message serial number (always non-zero on the wire).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Serial(pub u32);

/// Target of an outgoing D-Bus method call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Method<'a> {
    /// Bus name of the destination service, or empty for [`Mode::Peer`] connections.
    pub destination: &'a str,
    /// Object path (e.g. `"/com/contiautomotive/sensor"`).
    pub path: &'a str,
    /// Interface name (e.g. `"com.contiautomotive.sensor.ISensorConnection"`).
    pub interface: &'a str,
    /// Method name (e.g. `"getSockAddress"`).
    pub member: &'a str,
}

/// Errors produced by D-Bus encoding, decoding, framing, or transport I/O.
#[derive(Debug)]
pub enum Error {
    /// Underlying stream I/O error (never `WouldBlock` or `Interrupted`).
    Io(io::Error),
    /// A handshake or method call exceeded its monotonic deadline.
    Timeout,
    /// Invalid wire data, unexpected signature, or exceeded message/nesting limit.
    Protocol(&'static str),
    /// The remote peer returned a D-Bus `ERROR` message.
    Service { name: String, message: Option<String> },
    /// An internal outbound or pending-call queue is full; reopen the connection.
    QueueFull,
    /// The peer closed the connection.
    Disconnected,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Timeout => f.write_str("D-Bus call timed out"),
            Self::Protocol(msg) => write!(f, "D-Bus protocol error: {msg}"),
            Self::Service { name, message: Some(msg) } => write!(f, "{name}: {msg}"),
            Self::Service { name, message: None } => f.write_str(name),
            Self::QueueFull => f.write_str("D-Bus queue full"),
            Self::Disconnected => f.write_str("D-Bus peer disconnected"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Successful reply to an outgoing method call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub body: Body,
}

/// Incoming D-Bus signal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signal {
    pub path: String,
    pub interface: String,
    pub member: String,
    pub sender: Option<String>,
    pub body: Body,
}

/// Incoming D-Bus method call addressed to an object hosted on this connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodCall {
    pub serial: Serial,
    pub path: String,
    pub interface: Option<String>,
    pub member: String,
    pub sender: Option<String>,
    pub body: Body,
}

/// Events produced by [`Connection::pop_event`].
#[derive(Debug)]
pub enum Event {
    /// SASL authentication (and `Hello` for [`Mode::Bus`]) has completed.
    Ready,
    /// A pending method call completed, returned a service error, or timed out.
    Reply { serial: Serial, result: Result<Reply, Error> },
    /// An incoming signal arrived.
    Signal(Signal),
    /// An incoming method call arrived.
    Call(MethodCall),
}
