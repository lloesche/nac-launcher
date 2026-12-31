//! Little-endian D-Bus body marshalling ([`Body`]) and bounds-checked unmarshalling ([`Reader`]).
//!
//! Only the wire types used by `SensorFramework`, systemd's manager, and the browser portal are
//! implemented: `b`, `y`, `q`, `i`, `u`, `x`, `t`, `s`, `o`, `g`, `a...`, `(...)`, and `v`.

use crate::{Error, MAX_MESSAGE_BYTES, MAX_NESTING};

/// D-Bus message body holding its wire signature and little-endian bytes together.
///
/// Used for both building outgoing messages and reading incoming ones via [`Body::reader`].
/// Nested containers ([`Body::array`], [`Body::structure`], [`Body::variant`]) write directly
/// into the body buffer (preserving alignment relative to byte 0 of the message body) and share
/// the same depth and size limits.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Body {
    signature: String,
    bytes: Vec<u8>,
    depth: u8,
}

impl Body {
    /// Creates an empty body with signature `""`.
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn from_wire(signature: String, bytes: Vec<u8>) -> Self {
        Self { signature, bytes, depth: 0 }
    }

    /// Returns the D-Bus type signature.
    pub fn signature(&self) -> &str {
        &self.signature
    }

    /// Returns the encoded little-endian wire bytes.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns a [`Reader`] over the body after verifying that its wire signature matches
    /// `expected_signature`.
    pub fn reader(&self, expected_signature: &str) -> Result<Reader<'_>, Error> {
        if self.signature != expected_signature {
            return Err(Error::Protocol("body signature mismatch"));
        }
        Ok(Reader::new(&self.bytes))
    }

    fn align(&mut self, to: usize) {
        let next = self.bytes.len().next_multiple_of(to);
        self.bytes.resize(next, 0);
    }

    fn check_len(&self, extra: usize) -> Result<(), Error> {
        if self.bytes.len().saturating_add(extra) > MAX_MESSAGE_BYTES {
            return Err(Error::Protocol("body exceeds maximum message size"));
        }
        Ok(())
    }

    fn next_depth(&self) -> Result<u8, Error> {
        let next = self.depth.checked_add(1).ok_or(Error::Protocol("nesting too deep"))?;
        if next > MAX_NESTING {
            return Err(Error::Protocol("nesting too deep"));
        }
        Ok(next)
    }

    /// Appends a D-Bus byte (`y`).
    pub fn byte(&mut self, value: u8) -> &mut Self {
        self.bytes.push(value);
        self.signature.push('y');
        self
    }

    /// Appends a D-Bus boolean (`b`).
    pub fn bool(&mut self, value: bool) -> &mut Self {
        self.align(4);
        self.bytes.extend_from_slice(&u32::from(value).to_le_bytes());
        self.signature.push('b');
        self
    }

    /// Appends a D-Bus signed 16-bit integer (`n`).
    pub fn int16(&mut self, value: i16) -> &mut Self {
        self.align(2);
        self.bytes.extend_from_slice(&value.to_le_bytes());
        self.signature.push('n');
        self
    }

    /// Appends a D-Bus unsigned 16-bit integer (`q`).
    pub fn uint16(&mut self, value: u16) -> &mut Self {
        self.align(2);
        self.bytes.extend_from_slice(&value.to_le_bytes());
        self.signature.push('q');
        self
    }

    /// Appends a D-Bus signed 32-bit integer (`i`).
    pub fn int32(&mut self, value: i32) -> &mut Self {
        self.align(4);
        self.bytes.extend_from_slice(&value.to_le_bytes());
        self.signature.push('i');
        self
    }

    /// Appends a D-Bus unsigned 32-bit integer (`u`).
    pub fn uint32(&mut self, value: u32) -> &mut Self {
        self.align(4);
        self.bytes.extend_from_slice(&value.to_le_bytes());
        self.signature.push('u');
        self
    }

    /// Appends a D-Bus signed 64-bit integer (`x`).
    pub fn int64(&mut self, value: i64) -> &mut Self {
        self.align(8);
        self.bytes.extend_from_slice(&value.to_le_bytes());
        self.signature.push('x');
        self
    }

    /// Appends a D-Bus unsigned 64-bit integer (`t`).
    pub fn uint64(&mut self, value: u64) -> &mut Self {
        self.align(8);
        self.bytes.extend_from_slice(&value.to_le_bytes());
        self.signature.push('t');
        self
    }

    /// Appends a D-Bus UTF-8 string (`s`). Rejects interior NUL bytes.
    pub fn string(&mut self, value: &str) -> Result<&mut Self, Error> {
        if value.as_bytes().contains(&0) {
            return Err(Error::Protocol("string contains NUL byte"));
        }
        self.check_len(value.len().saturating_add(8))?;
        let len = u32::try_from(value.len()).map_err(|_| Error::Protocol("string too long"))?;
        self.align(4);
        self.bytes.extend_from_slice(&len.to_le_bytes());
        self.bytes.extend_from_slice(value.as_bytes());
        self.bytes.push(0);
        self.signature.push('s');
        Ok(self)
    }

    /// Appends a D-Bus object path (`o`).
    pub fn object_path(&mut self, value: &str) -> Result<&mut Self, Error> {
        validate_object_path(value)?;
        self.check_len(value.len().saturating_add(8))?;
        let len =
            u32::try_from(value.len()).map_err(|_| Error::Protocol("object path too long"))?;
        self.align(4);
        self.bytes.extend_from_slice(&len.to_le_bytes());
        self.bytes.extend_from_slice(value.as_bytes());
        self.bytes.push(0);
        self.signature.push('o');
        Ok(self)
    }

    /// Appends a D-Bus type signature (`g`).
    pub fn dbus_signature(&mut self, value: &str) -> Result<&mut Self, Error> {
        validate_signature(value)?;
        let len = u8::try_from(value.len()).map_err(|_| Error::Protocol("signature too long"))?;
        self.check_len(value.len().saturating_add(2))?;
        self.bytes.push(len);
        self.bytes.extend_from_slice(value.as_bytes());
        self.bytes.push(0);
        self.signature.push('g');
        Ok(self)
    }

    /// Appends a byte array (`ay`).
    pub fn byte_array(&mut self, value: &[u8]) -> Result<&mut Self, Error> {
        self.check_len(value.len().saturating_add(8))?;
        let len = u32::try_from(value.len()).map_err(|_| Error::Protocol("byte array too long"))?;
        self.align(4);
        self.bytes.extend_from_slice(&len.to_le_bytes());
        self.bytes.extend_from_slice(value);
        self.signature.push_str("ay");
        Ok(self)
    }

    /// Runs `build` inside a nested container, managing depth, signature scoping, and rollback on
    /// error. `prepare` returns state passed to `finish` along with the inner signature.
    fn nested<S>(
        &mut self,
        extra_len: usize,
        prepare: impl FnOnce(&mut Body) -> S,
        build: impl FnOnce(&mut Body) -> Result<(), Error>,
        finish: impl FnOnce(&mut Body, S, String) -> Result<(), Error>,
    ) -> Result<&mut Self, Error> {
        let next_depth = self.next_depth()?;
        self.check_len(extra_len)?;

        let saved_bytes = self.bytes.len();
        let saved_sig = self.signature.len();
        let prev_depth = self.depth;

        let state = prepare(self);
        let outer_sig = std::mem::take(&mut self.signature);
        self.depth = next_depth;
        let res = build(self);
        self.depth = prev_depth;
        let inner_sig = std::mem::replace(&mut self.signature, outer_sig);

        let check = res.and_then(|()| finish(self, state, inner_sig));
        if let Err(err) = check {
            self.bytes.truncate(saved_bytes);
            self.signature.truncate(saved_sig);
            return Err(err);
        }
        Ok(self)
    }

    /// Appends an array (`a<elem_sig>`). Every item written by `build` must match `elem_sig`.
    pub fn array(
        &mut self,
        elem_sig: &str,
        build: impl FnOnce(&mut Body) -> Result<(), Error>,
    ) -> Result<&mut Self, Error> {
        let elem_align = single_type_alignment(elem_sig)?;
        self.nested(
            12,
            |b| {
                b.align(4);
                let len_pos = b.bytes.len();
                b.bytes.extend_from_slice(&0u32.to_le_bytes());
                b.align(elem_align);
                let elem_start = b.bytes.len();
                (len_pos, elem_start)
            },
            build,
            |b, (len_pos, elem_start), inner_sig| {
                if !is_repeated_signature(&inner_sig, elem_sig) {
                    return Err(Error::Protocol("array elements do not match element signature"));
                }
                let byte_len = b.bytes.len() - elem_start;
                if byte_len > MAX_MESSAGE_BYTES {
                    return Err(Error::Protocol("array exceeds maximum message size"));
                }
                let len_u32 =
                    u32::try_from(byte_len).map_err(|_| Error::Protocol("array too long"))?;
                b.bytes[len_pos..len_pos + 4].copy_from_slice(&len_u32.to_le_bytes());
                b.signature.push('a');
                b.signature.push_str(elem_sig);
                Ok(())
            },
        )
    }

    /// Appends a struct (`(...)`). Empty structs are rejected per the D-Bus specification.
    pub fn structure(
        &mut self,
        build: impl FnOnce(&mut Body) -> Result<(), Error>,
    ) -> Result<&mut Self, Error> {
        self.nested(
            8,
            |b| b.align(8),
            build,
            |b, _, inner_sig| {
                if inner_sig.is_empty() {
                    return Err(Error::Protocol("empty struct"));
                }
                b.check_len(0)?;
                b.signature.push('(');
                b.signature.push_str(&inner_sig);
                b.signature.push(')');
                Ok(())
            },
        )
    }

    /// Appends a dict entry (`{kv}`) inside an array (`a{kv}`).
    pub fn dict_entry(
        &mut self,
        build: impl FnOnce(&mut Body) -> Result<(), Error>,
    ) -> Result<&mut Self, Error> {
        self.nested(
            8,
            |b| b.align(8),
            build,
            |b, _, inner_sig| {
                let sig = format!("{{{inner_sig}}}");
                validate_signature(&sig)?;
                b.check_len(0)?;
                b.signature.push_str(&sig);
                Ok(())
            },
        )
    }

    /// Appends a variant (`v`) with declared single-type signature `sig`.
    pub fn variant(
        &mut self,
        sig: &str,
        build: impl FnOnce(&mut Body) -> Result<(), Error>,
    ) -> Result<&mut Self, Error> {
        let val_align = single_type_alignment(sig)?;
        let sig_len = u8::try_from(sig.len()).map_err(|_| Error::Protocol("signature too long"))?;
        self.nested(
            sig.len().saturating_add(10),
            |b| {
                b.bytes.push(sig_len);
                b.bytes.extend_from_slice(sig.as_bytes());
                b.bytes.push(0);
                b.align(val_align);
            },
            build,
            |b, _, inner_sig| {
                if inner_sig != sig {
                    return Err(Error::Protocol("variant value does not match declared signature"));
                }
                b.check_len(0)?;
                b.signature.push('v');
                Ok(())
            },
        )
    }
}

/// Bounds- and alignment-checked reader over a D-Bus message body.
///
/// Created only after verifying the message's wire signature via [`Body::reader`].
/// `bytes` always starts at byte 0 of the message body (so `pos` is always body-relative for
/// alignment), while `end` bounds the current slice (e.g. an array's byte range).
#[derive(Debug)]
pub struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
    end: usize,
    depth: u8,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0, end: bytes.len(), depth: 0 }
    }

    /// Returns `true` when all bytes in this reader have been consumed.
    pub fn is_empty(&self) -> bool {
        self.pos >= self.end
    }

    fn next_depth(&self) -> Result<u8, Error> {
        let next = self.depth.checked_add(1).ok_or(Error::Protocol("nesting too deep"))?;
        if next > MAX_NESTING {
            return Err(Error::Protocol("nesting too deep"));
        }
        Ok(next)
    }

    fn align(&mut self, to: usize) -> Result<(), Error> {
        let next =
            self.pos.checked_next_multiple_of(to).ok_or(Error::Protocol("alignment overflow"))?;
        if next > self.end {
            return Err(Error::Protocol("truncated padding"));
        }
        self.pos = next;
        Ok(())
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], Error> {
        let stop = self.pos.checked_add(len).ok_or(Error::Protocol("length overflow"))?;
        if stop > self.end {
            return Err(Error::Protocol("truncated body"));
        }
        let slice = self.bytes.get(self.pos..stop).ok_or(Error::Protocol("truncated body"))?;
        self.pos = stop;
        Ok(slice)
    }

    /// Reads a D-Bus byte (`y`).
    pub fn byte(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }

    /// Reads a D-Bus boolean (`b`).
    pub fn bool(&mut self) -> Result<bool, Error> {
        match self.uint32()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Error::Protocol("invalid boolean value")),
        }
    }

    /// Reads a D-Bus signed 16-bit integer (`n`).
    pub fn int16(&mut self) -> Result<i16, Error> {
        self.align(2)?;
        let raw = self.take(2)?;
        Ok(i16::from_le_bytes([raw[0], raw[1]]))
    }

    /// Reads a D-Bus unsigned 16-bit integer (`q`).
    pub fn uint16(&mut self) -> Result<u16, Error> {
        self.align(2)?;
        let raw = self.take(2)?;
        Ok(u16::from_le_bytes([raw[0], raw[1]]))
    }

    /// Reads a D-Bus signed 32-bit integer (`i`).
    pub fn int32(&mut self) -> Result<i32, Error> {
        Ok(self.uint32()? as i32)
    }

    /// Reads a D-Bus unsigned 32-bit integer (`u`).
    pub fn uint32(&mut self) -> Result<u32, Error> {
        self.align(4)?;
        let raw = self.take(4)?;
        Ok(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
    }

    /// Skips one complete D-Bus value matching single-type signature `sig`.
    ///
    /// Useful when scanning `a{sv}` property maps (such as systemd's `Properties.GetAll`) where
    /// only a handful of keys are inspected.
    pub fn skip_value(&mut self, sig: &str) -> Result<(), Error> {
        let bytes = sig.as_bytes();
        let end = parse_single_type(bytes, 0, self.depth)?;
        if end != bytes.len() {
            return Err(Error::Protocol("skip_value expects a single complete type"));
        }
        self.skip_single_type(bytes, 0)?;
        Ok(())
    }

    fn skip_single_type(&mut self, bytes: &[u8], start: usize) -> Result<usize, Error> {
        let b = *bytes.get(start).ok_or(Error::Protocol("incomplete signature"))?;
        match b {
            b'y' => {
                let _ = self.byte()?;
                Ok(start + 1)
            }
            b'n' | b'q' => {
                self.align(2)?;
                let _ = self.take(2)?;
                Ok(start + 1)
            }
            b'b' => {
                let _ = self.bool()?;
                Ok(start + 1)
            }
            b'i' | b'u' | b'h' => {
                let _ = self.uint32()?;
                Ok(start + 1)
            }
            b'x' | b't' | b'd' => {
                self.align(8)?;
                let _ = self.take(8)?;
                Ok(start + 1)
            }
            b's' => {
                let _ = self.string()?;
                Ok(start + 1)
            }
            b'o' => {
                let _ = self.object_path()?;
                Ok(start + 1)
            }
            b'g' => {
                let _ = self.dbus_signature()?;
                Ok(start + 1)
            }
            b'v' => {
                self.variant(|vsig, vr| vr.skip_value(vsig))?;
                Ok(start + 1)
            }
            b'a' => {
                let elem_end = parse_single_type(bytes, start + 1, self.depth)?;
                let elem_sig = std::str::from_utf8(&bytes[start + 1..elem_end])
                    .map_err(|_| Error::Protocol("invalid signature"))?;
                let elem_align = single_type_alignment(elem_sig)?;
                let _ = self.array(elem_align)?;
                Ok(elem_end)
            }
            b'(' => {
                let close = parse_single_type(bytes, start, self.depth)?;
                self.structure(|r| {
                    let mut i = start + 1;
                    while i < close - 1 {
                        i = r.skip_single_type(bytes, i)?;
                    }
                    Ok(())
                })?;
                Ok(close)
            }
            b'{' => {
                let close = parse_single_type(bytes, start, self.depth)?;
                self.structure(|r| {
                    let mid = r.skip_single_type(bytes, start + 1)?;
                    let _ = r.skip_single_type(bytes, mid)?;
                    Ok(())
                })?;
                Ok(close)
            }
            _ => Err(Error::Protocol("unknown type code")),
        }
    }

    /// Reads a D-Bus UTF-8 string (`s`), verifying NUL termination and rejecting interior NULs.
    pub fn string(&mut self) -> Result<&'a str, Error> {
        let len = self.uint32()? as usize;
        let raw = self.take(len)?;
        let nul = self.byte()?;
        if nul != 0 {
            return Err(Error::Protocol("string missing NUL terminator"));
        }
        if raw.contains(&0) {
            return Err(Error::Protocol("string contains interior NUL"));
        }
        std::str::from_utf8(raw).map_err(|_| Error::Protocol("invalid UTF-8 string"))
    }

    /// Reads a D-Bus object path (`o`).
    pub fn object_path(&mut self) -> Result<&'a str, Error> {
        let path = self.string()?;
        validate_object_path(path)?;
        Ok(path)
    }

    /// Reads a D-Bus type signature (`g`).
    pub fn dbus_signature(&mut self) -> Result<&'a str, Error> {
        let len = self.byte()? as usize;
        let raw = self.take(len)?;
        let nul = self.byte()?;
        if nul != 0 {
            return Err(Error::Protocol("signature missing NUL terminator"));
        }
        let sig =
            std::str::from_utf8(raw).map_err(|_| Error::Protocol("invalid UTF-8 signature"))?;
        validate_signature(sig)?;
        Ok(sig)
    }

    /// Reads a byte array (`ay`).
    pub fn byte_array(&mut self) -> Result<&'a [u8], Error> {
        let len = self.uint32()? as usize;
        self.take(len)
    }

    /// Reads an array whose elements have alignment `elem_align` (1, 2, 4, or 8) and returns a
    /// sub-reader bounded to the array's bytes while preserving body-relative alignment.
    pub fn array(&mut self, elem_align: usize) -> Result<Reader<'a>, Error> {
        if !matches!(elem_align, 1 | 2 | 4 | 8) {
            return Err(Error::Protocol("invalid element alignment"));
        }
        let next_depth = self.next_depth()?;
        let len = self.uint32()? as usize;
        self.align(elem_align)?;
        let start = self.pos;
        let stop = start.checked_add(len).ok_or(Error::Protocol("length overflow"))?;
        if stop > self.end {
            return Err(Error::Protocol("truncated array"));
        }
        self.pos = stop;
        Ok(Reader { bytes: self.bytes, pos: start, end: stop, depth: next_depth })
    }

    /// Aligns to an 8-byte struct boundary and reads the struct's fields with `parse`.
    pub fn structure<T>(
        &mut self,
        parse: impl FnOnce(&mut Reader<'a>) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let next_depth = self.next_depth()?;
        self.align(8)?;
        let prev_depth = self.depth;
        self.depth = next_depth;
        let result = parse(self);
        self.depth = prev_depth;
        result
    }

    /// Reads a variant's signature (`g`), aligns to its value's boundary, and runs `parse` with
    /// `(signature, reader)`.
    pub fn variant<T>(
        &mut self,
        parse: impl FnOnce(&'a str, &mut Reader<'a>) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let next_depth = self.next_depth()?;
        let sig = self.dbus_signature()?;
        let val_align = single_type_alignment(sig)?;
        self.align(val_align)?;
        let prev_depth = self.depth;
        self.depth = next_depth;
        let result = parse(sig, self);
        self.depth = prev_depth;
        result
    }
}

/// Validates a D-Bus object path (`/` or `/seg1/seg2`, ASCII alnum + `_`).
pub(crate) fn validate_object_path(path: &str) -> Result<(), Error> {
    if !path.starts_with('/') {
        return Err(Error::Protocol("object path must start with '/'"));
    }
    if path == "/" {
        return Ok(());
    }
    if path.ends_with('/') {
        return Err(Error::Protocol("object path must not end with '/'"));
    }
    for segment in path[1..].split('/') {
        if segment.is_empty() || !segment.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return Err(Error::Protocol("invalid object path segment"));
        }
    }
    Ok(())
}

/// Validates a D-Bus signature string (length <= 255, balanced containers, valid type codes,
/// bounded nesting).
pub(crate) fn validate_signature(sig: &str) -> Result<(), Error> {
    if sig.len() > 255 {
        return Err(Error::Protocol("signature exceeds 255 bytes"));
    }
    let bytes = sig.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        i = parse_single_type(bytes, i, 0)?;
    }
    Ok(())
}

/// Validates that `sig` is exactly one complete D-Bus type and returns its wire alignment.
pub(crate) fn single_type_alignment(sig: &str) -> Result<usize, Error> {
    let bytes = sig.as_bytes();
    if bytes.is_empty() {
        return Err(Error::Protocol("empty type signature"));
    }
    let end = parse_single_type(bytes, 0, 0)?;
    if end != bytes.len() {
        return Err(Error::Protocol("expected a single complete type"));
    }
    Ok(match bytes[0] {
        b'y' | b'g' | b'v' => 1,
        b'n' | b'q' => 2,
        b'b' | b'i' | b'u' | b's' | b'o' | b'a' | b'h' => 4,
        b'x' | b't' | b'd' | b'(' | b'{' => 8,
        _ => return Err(Error::Protocol("unknown type code")),
    })
}

fn parse_single_type(bytes: &[u8], start: usize, depth: u8) -> Result<usize, Error> {
    if depth > MAX_NESTING {
        return Err(Error::Protocol("signature nesting too deep"));
    }
    let b = *bytes.get(start).ok_or(Error::Protocol("incomplete type signature"))?;
    match b {
        b'y' | b'b' | b'n' | b'q' | b'i' | b'u' | b'x' | b't' | b'd' | b's' | b'o' | b'g'
        | b'v' | b'h' => Ok(start + 1),
        b'a' => parse_single_type(bytes, start + 1, depth + 1),
        b'(' => {
            let mut i = start + 1;
            let mut count = 0usize;
            while let Some(&ch) = bytes.get(i) {
                if ch == b')' {
                    if count == 0 {
                        return Err(Error::Protocol("empty struct in signature"));
                    }
                    return Ok(i + 1);
                }
                i = parse_single_type(bytes, i, depth + 1)?;
                count += 1;
            }
            Err(Error::Protocol("unclosed struct in signature"))
        }
        b'{' => {
            let key = *bytes.get(start + 1).ok_or(Error::Protocol("incomplete dict entry"))?;
            if !matches!(
                key,
                b'y' | b'b' | b'n' | b'q' | b'i' | b'u' | b'x' | b't' | b'd' | b's' | b'o' | b'g'
            ) {
                return Err(Error::Protocol("dict key must be a basic type"));
            }
            let after_val = parse_single_type(bytes, start + 2, depth + 1)?;
            if bytes.get(after_val) != Some(&b'}') {
                return Err(Error::Protocol("unclosed dict entry in signature"));
            }
            Ok(after_val + 1)
        }
        _ => Err(Error::Protocol("unknown type code in signature")),
    }
}

fn is_repeated_signature(actual: &str, elem: &str) -> bool {
    if elem.is_empty() {
        return false;
    }
    if actual.is_empty() {
        return true;
    }
    let mut rest = actual;
    while let Some(next) = rest.strip_prefix(elem) {
        rest = next;
    }
    rest.is_empty()
}
