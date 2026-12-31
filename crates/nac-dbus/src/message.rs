//! D-Bus message header framing and decoding.

use crate::wire::{Body, Reader, validate_object_path, validate_signature};
use crate::{Error, MAX_MESSAGE_BYTES, Serial};

pub(crate) const METHOD_CALL: u8 = 1;
pub(crate) const METHOD_RETURN: u8 = 2;
pub(crate) const ERROR: u8 = 3;
pub(crate) const SIGNAL: u8 = 4;

/// D-Bus header flag: do not auto-start a service that is not already running.
pub(crate) const NO_AUTO_START: u8 = 0x02;

/// Fixed header prefix: endianness, type, flags, version, body_len, serial, fields_len.
pub(crate) const FIXED_LEN: usize = 16;

mod field {
    pub const PATH: u8 = 1;
    pub const INTERFACE: u8 = 2;
    pub const MEMBER: u8 = 3;
    pub const ERROR_NAME: u8 = 4;
    pub const REPLY_SERIAL: u8 = 5;
    pub const DESTINATION: u8 = 6;
    pub const SENDER: u8 = 7;
    pub const SIGNATURE: u8 = 8;
    pub const UNIX_FDS: u8 = 9;
}

/// Decoded D-Bus message.
#[derive(Debug)]
pub(crate) struct RawMessage {
    pub kind: u8,
    pub serial: Serial,
    pub reply_to: Option<u32>,
    pub path: Option<String>,
    pub interface: Option<String>,
    pub member: Option<String>,
    pub error_name: Option<String>,
    pub sender: Option<String>,
    pub body: Body,
}

/// Outgoing message header fields for [`encode_message`].
pub(crate) struct Header<'a> {
    pub kind: u8,
    pub flags: u8,
    pub serial: Serial,
    pub path: Option<&'a str>,
    pub interface: Option<&'a str>,
    pub member: Option<&'a str>,
    pub error_name: Option<&'a str>,
    pub reply_to: Option<Serial>,
    pub destination: Option<&'a str>,
}

impl<'a> Header<'a> {
    pub(crate) fn new(kind: u8, serial: Serial) -> Self {
        Self {
            kind,
            flags: 0,
            serial,
            path: None,
            interface: None,
            member: None,
            error_name: None,
            reply_to: None,
            destination: None,
        }
    }
}

/// Returns the total byte length of the message at the front of `buf`, or `Ok(None)` if fewer
/// than [`FIXED_LEN`] bytes are available.
pub(crate) fn message_len(buf: &[u8]) -> Result<Option<usize>, Error> {
    let Some(fixed) = buf.get(..FIXED_LEN) else {
        return Ok(None);
    };
    if fixed[0] != b'l' {
        return Err(Error::Protocol("unsupported byte order"));
    }
    if fixed[3] != 1 {
        return Err(Error::Protocol("unsupported protocol version"));
    }
    if !matches!(fixed[1], METHOD_CALL | METHOD_RETURN | ERROR | SIGNAL) {
        return Err(Error::Protocol("unknown message type"));
    }
    let body_len = u32::from_le_bytes([fixed[4], fixed[5], fixed[6], fixed[7]]) as usize;
    let serial = u32::from_le_bytes([fixed[8], fixed[9], fixed[10], fixed[11]]);
    let fields_len = u32::from_le_bytes([fixed[12], fixed[13], fixed[14], fixed[15]]) as usize;
    if serial == 0 {
        return Err(Error::Protocol("message serial is zero"));
    }
    if body_len > MAX_MESSAGE_BYTES || fields_len > MAX_MESSAGE_BYTES {
        return Err(Error::Protocol("message exceeds maximum size"));
    }
    let hdr_unaligned =
        FIXED_LEN.checked_add(fields_len).ok_or(Error::Protocol("header length overflow"))?;
    let hdr_end = hdr_unaligned
        .checked_next_multiple_of(8)
        .ok_or(Error::Protocol("header align overflow"))?;
    let total = hdr_end.checked_add(body_len).ok_or(Error::Protocol("message length overflow"))?;
    if total > MAX_MESSAGE_BYTES {
        return Err(Error::Protocol("message exceeds maximum size"));
    }
    Ok(Some(total))
}

/// Parses one complete D-Bus message whose length was already validated by [`message_len`].
pub(crate) fn parse_message(bytes: &[u8]) -> Result<RawMessage, Error> {
    let Some(total) = message_len(bytes)? else {
        return Err(Error::Protocol("truncated header"));
    };
    if bytes.len() != total {
        return Err(Error::Protocol("message length mismatch"));
    }
    let kind = bytes[1];
    let serial = Serial(u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]));
    let fields_len = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]) as usize;
    let fields_end = FIXED_LEN + fields_len;
    let hdr_end = fields_end.next_multiple_of(8);

    let mut reply_to = None;
    let mut path = None;
    let mut interface = None;
    let mut member = None;
    let mut error_name = None;
    let mut sender = None;
    let mut signature = String::new();

    let mut fields = Reader::new(&bytes[FIXED_LEN..fields_end]);
    while !fields.is_empty() {
        fields.structure(|r| {
            let code = r.byte()?;
            r.variant(|vsig, vr| match (code, vsig) {
                (field::PATH, "o") => {
                    path = Some(vr.object_path()?.to_owned());
                    Ok(())
                }
                (field::INTERFACE, "s") => {
                    interface = Some(vr.string()?.to_owned());
                    Ok(())
                }
                (field::MEMBER, "s") => {
                    member = Some(vr.string()?.to_owned());
                    Ok(())
                }
                (field::ERROR_NAME, "s") => {
                    error_name = Some(vr.string()?.to_owned());
                    Ok(())
                }
                (field::REPLY_SERIAL, "u") => {
                    let s = vr.uint32()?;
                    if s == 0 {
                        return Err(Error::Protocol("reply serial is zero"));
                    }
                    reply_to = Some(s);
                    Ok(())
                }
                (field::DESTINATION, "s") => {
                    let _ = vr.string()?;
                    Ok(())
                }
                (field::SENDER, "s") => {
                    sender = Some(vr.string()?.to_owned());
                    Ok(())
                }
                (field::SIGNATURE, "g") => {
                    signature = vr.dbus_signature()?.to_owned();
                    Ok(())
                }
                (field::UNIX_FDS, "u") => {
                    let _ = vr.uint32()?;
                    Ok(())
                }
                (0, _) => Err(Error::Protocol("invalid header field code 0")),
                (1..=9, _) => Err(Error::Protocol("header field signature mismatch")),
                // Unknown future header fields (>= 10) are ignored if scalar.
                (_, "s") => {
                    let _ = vr.string()?;
                    Ok(())
                }
                (_, "o") => {
                    let _ = vr.object_path()?;
                    Ok(())
                }
                (_, "g") => {
                    let _ = vr.dbus_signature()?;
                    Ok(())
                }
                (_, "u") => {
                    let _ = vr.uint32()?;
                    Ok(())
                }
                (_, "y") => {
                    let _ = vr.byte()?;
                    Ok(())
                }
                _ => Err(Error::Protocol("unsupported unknown header field type")),
            })
        })?;
    }

    Ok(RawMessage {
        kind,
        serial,
        reply_to,
        path,
        interface,
        member,
        error_name,
        sender,
        body: Body::from_wire(signature, bytes[hdr_end..].to_vec()),
    })
}

/// Encodes any outgoing D-Bus message (call, return, error, or signal).
pub(crate) fn encode_message(hdr: &Header<'_>, body: &Body) -> Result<Vec<u8>, Error> {
    if hdr.serial.0 == 0 {
        return Err(Error::Protocol("serial must be non-zero"));
    }
    let mut fields = Body::new();
    if let Some(path) = hdr.path {
        validate_object_path(path)?;
        push_header(&mut fields, field::PATH, "o", |v| {
            v.object_path(path)?;
            Ok(())
        })?;
    }
    if let Some(iface) = hdr.interface
        && !iface.is_empty()
    {
        push_header(&mut fields, field::INTERFACE, "s", |v| {
            v.string(iface)?;
            Ok(())
        })?;
    }
    if let Some(member) = hdr.member {
        if member.is_empty() {
            return Err(Error::Protocol("empty member name"));
        }
        push_header(&mut fields, field::MEMBER, "s", |v| {
            v.string(member)?;
            Ok(())
        })?;
    }
    if let Some(error_name) = hdr.error_name {
        if error_name.is_empty() {
            return Err(Error::Protocol("empty error name"));
        }
        push_header(&mut fields, field::ERROR_NAME, "s", |v| {
            v.string(error_name)?;
            Ok(())
        })?;
    }
    if let Some(reply_to) = hdr.reply_to {
        push_header(&mut fields, field::REPLY_SERIAL, "u", |v| {
            v.uint32(reply_to.0);
            Ok(())
        })?;
    }
    if let Some(dest) = hdr.destination
        && !dest.is_empty()
    {
        push_header(&mut fields, field::DESTINATION, "s", |v| {
            v.string(dest)?;
            Ok(())
        })?;
    }
    if !body.signature().is_empty() {
        validate_signature(body.signature())?;
        push_header(&mut fields, field::SIGNATURE, "g", |v| {
            v.dbus_signature(body.signature())?;
            Ok(())
        })?;
    }

    let hdr_end = (FIXED_LEN + fields.bytes().len()).next_multiple_of(8);
    let total =
        hdr_end.checked_add(body.bytes().len()).ok_or(Error::Protocol("message too large"))?;
    if total > MAX_MESSAGE_BYTES {
        return Err(Error::Protocol("message exceeds maximum size"));
    }
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&[b'l', hdr.kind, hdr.flags, 1]);
    out.extend_from_slice(&(body.bytes().len() as u32).to_le_bytes());
    out.extend_from_slice(&hdr.serial.0.to_le_bytes());
    out.extend_from_slice(&(fields.bytes().len() as u32).to_le_bytes());
    out.extend_from_slice(fields.bytes());
    out.resize(hdr_end, 0);
    out.extend_from_slice(body.bytes());
    Ok(out)
}

fn push_header(
    fields: &mut Body,
    code: u8,
    sig: &str,
    write_val: impl FnOnce(&mut Body) -> Result<(), Error>,
) -> Result<(), Error> {
    fields.structure(|s| {
        s.byte(code);
        s.variant(sig, write_val)?;
        Ok(())
    })?;
    Ok(())
}
