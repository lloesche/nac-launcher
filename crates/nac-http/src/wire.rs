//! HTTP/1.1 wire framing: request serialization, `httparse`-backed response head and chunk-size
//! parsing, and streaming body decoding with sticky error state.

use std::io::{self, Read, Write};
use std::sync::Arc;
use std::time::Instant;

use crate::Error;
use crate::pool::{CancelledIo, OriginKey, Pool, TlsStream};
use crate::url::Url;

/// Maximum accepted response header block size (status line + all headers).
pub(crate) const MAX_HEADER_BYTES: usize = 64 * 1024;
/// Maximum number of response headers accepted.
pub(crate) const MAX_HEADERS: usize = 128;
/// Maximum length of a single chunk-size header or trailer line in chunked transfer encoding.
const MAX_CHUNK_LINE: usize = 1024;
/// Maximum number of trailing header lines accepted after the final zero-length chunk.
const MAX_TRAILERS: usize = 32;
/// Maximum number of consecutive `1xx` informational responses skipped before a final head.
const MAX_INFO_RESPONSES: usize = 8;
/// Read buffer chunk size when scanning chunked framing lines.
const BODY_FILL_BYTES: usize = 4096;

/// HTTP request method.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Delete,
}

impl Method {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Delete => "DELETE",
        }
    }
}

/// How the response body is framed on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BodyFraming {
    Empty,
    ContentLength(u64),
    Chunked,
    UntilEof,
}

/// Parsed HTTP response head. Header values are kept as raw bytes so non-UTF-8 bytes in unread
/// headers do not reject an otherwise valid response.
pub(crate) struct ResponseHead {
    pub status: u16,
    pub headers: Vec<(String, Vec<u8>)>,
    pub framing: BodyFraming,
    pub keep_alive: bool,
    pub leftover: Vec<u8>,
}

/// Unwraps cancellation and `rustls::Error` from an `io::Error` returned by [`TlsStream`].
pub(crate) fn map_io_error(err: io::Error) -> Error {
    if let Some(inner) = err.get_ref() {
        if inner.is::<CancelledIo>() {
            return Error::Cancelled;
        }
        if inner.is::<rustls::Error>() {
            return Error::Tls(inner.to_string());
        }
    }
    Error::Io(err)
}

/// Validates headers and writes an HTTP/1.1 request to `stream`.
pub(crate) fn write_request(
    stream: &mut TlsStream,
    method: Method,
    url: &Url,
    headers: &[(String, String)],
    body: Option<&[u8]>,
) -> Result<(), Error> {
    let mut buf = Vec::with_capacity(256 + headers.len() * 48);
    let _ = write!(buf, "{} {} HTTP/1.1\r\n", method.as_str(), url.path_and_query);
    let _ = write!(buf, "Host: {}\r\n", url.host_header());

    let mut has_conn = false;
    for (name, value) in headers {
        validate_header(name, value)?;
        if name.eq_ignore_ascii_case("host") || name.eq_ignore_ascii_case("content-length") {
            continue;
        }
        if name.eq_ignore_ascii_case("connection") {
            has_conn = true;
        }
        let _ = write!(buf, "{name}: {value}\r\n");
    }
    if !has_conn {
        buf.extend_from_slice(b"Connection: keep-alive\r\n");
    }
    if let Some(payload) = body {
        let _ = write!(buf, "Content-Length: {}\r\n", payload.len());
    } else if method == Method::Post {
        buf.extend_from_slice(b"Content-Length: 0\r\n");
    }
    buf.extend_from_slice(b"\r\n");

    stream.write_all(&buf).map_err(map_io_error)?;
    if let Some(payload) = body
        && !payload.is_empty()
    {
        stream.write_all(payload).map_err(map_io_error)?;
    }
    stream.flush().map_err(map_io_error)?;
    Ok(())
}

fn validate_header(name: &str, value: &str) -> Result<(), Error> {
    if name.is_empty()
        || name.bytes().any(|b| b <= 0x20 || b >= 0x7f || matches!(b, b':' | b'\r' | b'\n'))
    {
        return Err(Error::Protocol("invalid request header name"));
    }
    if value.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0)) {
        return Err(Error::Protocol("invalid request header value"));
    }
    Ok(())
}

fn trim_ascii_ows(bytes: &[u8]) -> &[u8] {
    let start = bytes.iter().position(|b| !matches!(b, b' ' | b'\t')).unwrap_or(bytes.len());
    let end = bytes.iter().rposition(|b| !matches!(b, b' ' | b'\t')).map_or(start, |i| i + 1);
    &bytes[start..end]
}

/// Reads and parses the HTTP/1.1 response status line and headers via `httparse`, transparently
/// skipping `1xx` interim responses (other than `101 Switching Protocols`).
pub(crate) fn read_response_head(stream: &mut TlsStream) -> Result<ResponseHead, Error> {
    let mut raw = Vec::with_capacity(1024);
    for _ in 0..=MAX_INFO_RESPONSES {
        let head = read_one_response_head(stream, &mut raw)?;
        if matches!(head.status, 100..=199) && head.status != 101 {
            raw = head.leftover;
            continue;
        }
        return Ok(head);
    }
    Err(Error::Protocol("too many 1xx informational responses"))
}

fn read_one_response_head(
    stream: &mut TlsStream,
    raw: &mut Vec<u8>,
) -> Result<ResponseHead, Error> {
    let mut chunk = [0u8; 2048];
    loop {
        let mut parsed_headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
        let mut resp = httparse::Response::new(&mut parsed_headers);
        match resp.parse(raw) {
            Ok(httparse::Status::Complete(header_len)) => {
                if header_len > MAX_HEADER_BYTES {
                    return Err(Error::Protocol("response headers exceed 64 KiB limit"));
                }
                let is_http_10 = match resp.version {
                    Some(0) => true,
                    Some(1) => false,
                    _ => return Err(Error::Protocol("unsupported HTTP version")),
                };
                let status = resp.code.ok_or(Error::Protocol("missing HTTP status code"))?;
                let mut headers = Vec::with_capacity(resp.headers.len());
                let mut content_length: Option<u64> = None;
                let mut te_codings: Vec<String> = Vec::new();
                let mut conn_close = false;
                let mut conn_keep_alive = false;

                for hdr in resp.headers.iter() {
                    let name = hdr.name;
                    let raw_val = trim_ascii_ows(hdr.value);
                    if name.eq_ignore_ascii_case("content-length") {
                        let val = std::str::from_utf8(raw_val)
                            .map_err(|_| Error::Protocol("invalid Content-Length header"))?;
                        if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                            return Err(Error::Protocol("invalid Content-Length header"));
                        }
                        let parsed: u64 = val
                            .parse()
                            .map_err(|_| Error::Protocol("invalid Content-Length header"))?;
                        if let Some(prev) = content_length
                            && prev != parsed
                        {
                            return Err(Error::Protocol("conflicting Content-Length headers"));
                        }
                        content_length = Some(parsed);
                    } else if name.eq_ignore_ascii_case("transfer-encoding") {
                        let val = std::str::from_utf8(raw_val)
                            .map_err(|_| Error::Protocol("invalid Transfer-Encoding header"))?;
                        for token in val.split(',').map(str::trim).filter(|t| !t.is_empty()) {
                            te_codings.push(token.to_ascii_lowercase());
                        }
                    } else if name.eq_ignore_ascii_case("connection")
                        && let Ok(val) = std::str::from_utf8(raw_val)
                    {
                        for token in val.split(',').map(|t| t.trim().to_ascii_lowercase()) {
                            if token == "close" {
                                conn_close = true;
                            } else if token == "keep-alive" {
                                conn_keep_alive = true;
                            }
                        }
                    }
                    headers.push((name.to_owned(), raw_val.to_vec()));
                }

                let is_chunked = if te_codings.is_empty() {
                    false
                } else if te_codings.len() == 1 && te_codings[0] == "chunked" {
                    true
                } else {
                    return Err(Error::Protocol("unsupported Transfer-Encoding"));
                };

                let no_body = matches!(status, 100..=199 | 204 | 304);
                let framing = if no_body {
                    BodyFraming::Empty
                } else if is_chunked {
                    BodyFraming::Chunked
                } else if let Some(len) = content_length {
                    BodyFraming::ContentLength(len)
                } else {
                    BodyFraming::UntilEof
                };

                let keep_alive = !conn_close
                    && status != 101
                    && framing != BodyFraming::UntilEof
                    && !(is_chunked && content_length.is_some())
                    && (!is_http_10 || conn_keep_alive);

                let leftover = raw[header_len..].to_vec();
                return Ok(ResponseHead { status, headers, framing, keep_alive, leftover });
            }
            Ok(httparse::Status::Partial) => {
                if raw.len() >= MAX_HEADER_BYTES {
                    return Err(Error::Protocol("response headers exceed 64 KiB limit"));
                }
            }
            Err(httparse::Error::TooManyHeaders) => {
                return Err(Error::Protocol("too many response headers"));
            }
            Err(_) => {
                return Err(Error::Protocol("malformed HTTP response head"));
            }
        }

        let n = stream.read(&mut chunk).map_err(map_io_error)?;
        if n == 0 {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed before end of response headers",
            )));
        }
        raw.extend_from_slice(&chunk[..n]);
    }
}

/// Streaming HTTP response body reader with hard byte cap, sticky error state, and automatic
/// keep-alive return to the connection pool when drained cleanly.
pub(crate) struct BodyReader {
    stream: Option<TlsStream>,
    pool: Arc<Pool>,
    origin: OriginKey,
    keep_alive: bool,
    buf: Vec<u8>,
    pos: usize,
    state: DecodeState,
    bytes_read: u64,
    max_bytes: u64,
}

enum DecodeState {
    Done,
    Failed,
    ContentLength(u64),
    Chunked { chunk_remaining: u64, need_crlf: bool },
    UntilEof,
}

impl BodyReader {
    pub(crate) fn new(
        stream: TlsStream,
        pool: Arc<Pool>,
        origin: OriginKey,
        head: &mut ResponseHead,
        max_bytes: u64,
    ) -> Self {
        let state = match head.framing {
            BodyFraming::Empty | BodyFraming::ContentLength(0) => DecodeState::Done,
            BodyFraming::ContentLength(n) => DecodeState::ContentLength(n),
            BodyFraming::Chunked => DecodeState::Chunked { chunk_remaining: 0, need_crlf: false },
            BodyFraming::UntilEof => DecodeState::UntilEof,
        };
        let mut reader = Self {
            stream: Some(stream),
            pool,
            origin,
            keep_alive: head.keep_alive,
            buf: std::mem::take(&mut head.leftover),
            pos: 0,
            state,
            bytes_read: 0,
            max_bytes,
        };
        if matches!(reader.state, DecodeState::Done) {
            reader.return_to_pool();
        }
        reader
    }

    fn fail(&mut self) {
        self.stream = None;
        self.buf.clear();
        self.pos = 0;
        self.state = DecodeState::Failed;
    }

    pub(crate) fn read_checked(&mut self, out: &mut [u8]) -> Result<usize, Error> {
        if matches!(self.state, DecodeState::Failed) {
            return Err(Error::Io(io::Error::other("response body stream previously failed")));
        }
        if out.is_empty() || matches!(self.state, DecodeState::Done) {
            return Ok(0);
        }

        let res = self.read_inner(out);
        match res {
            Ok(n) => {
                self.bytes_read = self.bytes_read.saturating_add(n as u64);
                if self.bytes_read > self.max_bytes {
                    self.fail();
                    return Err(Error::ResponseTooLarge { limit: self.max_bytes });
                }
                Ok(n)
            }
            Err(err) => {
                if matches!(err, Error::Io(ref e) if e.kind() == io::ErrorKind::TimedOut) {
                    self.pool.evict_host(&self.origin.host);
                }
                self.fail();
                Err(err)
            }
        }
    }

    fn read_inner(&mut self, out: &mut [u8]) -> Result<usize, Error> {
        match self.state {
            DecodeState::Done | DecodeState::Failed => Ok(0),
            DecodeState::ContentLength(rem) => {
                let want = rem.min(out.len() as u64) as usize;
                let got = self.read_raw(&mut out[..want])?;
                if got == 0 {
                    return Err(Error::Io(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated Content-Length response body",
                    )));
                }
                let next_rem = rem - got as u64;
                if next_rem == 0 {
                    self.state = DecodeState::Done;
                    self.return_to_pool();
                } else {
                    self.state = DecodeState::ContentLength(next_rem);
                }
                Ok(got)
            }
            DecodeState::UntilEof => {
                let got = self.read_raw(out)?;
                if got == 0 {
                    self.state = DecodeState::Done;
                }
                Ok(got)
            }
            DecodeState::Chunked { .. } => self.read_chunked(out),
        }
    }

    fn read_chunked(&mut self, out: &mut [u8]) -> Result<usize, Error> {
        loop {
            let (chunk_rem, need_crlf) = match self.state {
                DecodeState::Chunked { chunk_remaining, need_crlf } => (chunk_remaining, need_crlf),
                _ => return Ok(0),
            };
            if need_crlf {
                let crlf = self.read_line_crlf()?;
                if !crlf.is_empty() {
                    return Err(Error::Protocol("missing CRLF after chunk payload"));
                }
                self.state = DecodeState::Chunked { chunk_remaining: 0, need_crlf: false };
                continue;
            }
            if chunk_rem == 0 {
                let size = self.read_chunk_size()?;
                if size == 0 {
                    for _ in 0..=MAX_TRAILERS {
                        let trailer = self.read_line_crlf()?;
                        if trailer.is_empty() {
                            self.state = DecodeState::Done;
                            self.return_to_pool();
                            return Ok(0);
                        }
                        // RFC 9112 §7.1.2: every trailer line must be a valid `name: value` field.
                        let Some(colon) = trailer.iter().position(|&b| b == b':') else {
                            return Err(Error::Protocol("malformed chunked trailer"));
                        };
                        if colon == 0 || trailer[..colon].iter().any(|&b| b <= 0x20 || b >= 0x7f) {
                            return Err(Error::Protocol("malformed chunked trailer"));
                        }
                    }
                    return Err(Error::Protocol("too many chunked trailer headers"));
                }
                if self.bytes_read.saturating_add(size) > self.max_bytes {
                    return Err(Error::ResponseTooLarge { limit: self.max_bytes });
                }
                self.state = DecodeState::Chunked { chunk_remaining: size, need_crlf: false };
                continue;
            }

            let want = chunk_rem.min(out.len() as u64) as usize;
            let got = self.read_raw(&mut out[..want])?;
            if got == 0 {
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated chunked response body",
                )));
            }
            let next_rem = chunk_rem - got as u64;
            self.state =
                DecodeState::Chunked { chunk_remaining: next_rem, need_crlf: next_rem == 0 };
            return Ok(got);
        }
    }

    fn read_chunk_size(&mut self) -> Result<u64, Error> {
        loop {
            let avail = &self.buf[self.pos..];
            // `httparse::parse_chunk_size` treats `"\r\n"` and `";x\r\n"` as size 0; require a
            // leading ASCII hex digit so an empty/extension-only line never terminates a body.
            if let Some(&first) = avail.first()
                && !first.is_ascii_hexdigit()
            {
                return Err(Error::Protocol("invalid chunk size"));
            }
            match httparse::parse_chunk_size(avail) {
                Ok(httparse::Status::Complete((consumed, size))) => {
                    self.pos += consumed;
                    if self.pos == self.buf.len() {
                        self.buf.clear();
                        self.pos = 0;
                    }
                    return Ok(size);
                }
                Ok(httparse::Status::Partial) => {
                    if self.buf.len() - self.pos > MAX_CHUNK_LINE {
                        return Err(Error::Protocol("chunk header line too long"));
                    }
                    if self.fill_more()? == 0 {
                        return Err(Error::Io(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "unexpected EOF in chunk size",
                        )));
                    }
                }
                Err(_) => return Err(Error::Protocol("invalid chunk size")),
            }
        }
    }

    fn read_line_crlf(&mut self) -> Result<Vec<u8>, Error> {
        let mut line = Vec::new();
        loop {
            if self.pos == self.buf.len() && self.fill_more()? == 0 {
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF in chunked framing",
                )));
            }
            let avail = &self.buf[self.pos..];
            if let Some(lf) = avail.iter().position(|&b| b == b'\n') {
                line.extend_from_slice(&avail[..=lf]);
                self.pos += lf + 1;
                if self.pos == self.buf.len() {
                    self.buf.clear();
                    self.pos = 0;
                }
                if line.len() > MAX_CHUNK_LINE + 2 {
                    return Err(Error::Protocol("chunk header line too long"));
                }
                if line.len() < 2 || &line[line.len() - 2..] != b"\r\n" {
                    return Err(Error::Protocol("malformed CRLF in chunked framing"));
                }
                line.truncate(line.len() - 2);
                return Ok(line);
            }
            line.extend_from_slice(avail);
            self.buf.clear();
            self.pos = 0;
            if line.len() > MAX_CHUNK_LINE {
                return Err(Error::Protocol("chunk header line too long"));
            }
        }
    }

    fn fill_more(&mut self) -> Result<usize, Error> {
        if self.pos > 0 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        let Some(stream) = self.stream.as_mut() else {
            return Ok(0);
        };
        let mut tmp = [0u8; BODY_FILL_BYTES];
        let n = stream.read(&mut tmp).map_err(map_io_error)?;
        self.buf.extend_from_slice(&tmp[..n]);
        Ok(n)
    }

    fn read_raw(&mut self, out: &mut [u8]) -> Result<usize, Error> {
        if self.pos < self.buf.len() {
            let avail = &self.buf[self.pos..];
            let take = avail.len().min(out.len());
            out[..take].copy_from_slice(&avail[..take]);
            self.pos += take;
            if self.pos == self.buf.len() {
                self.buf.clear();
                self.pos = 0;
            }
            return Ok(take);
        }
        let Some(stream) = self.stream.as_mut() else {
            return Ok(0);
        };
        stream.read(out).map_err(map_io_error)
    }

    fn return_to_pool(&mut self) {
        if self.keep_alive
            && self.pos == self.buf.len()
            && let Some(stream) = self.stream.take()
        {
            self.pool.put(self.origin.clone(), stream, Instant::now());
        }
    }
}

impl Read for BodyReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read_checked(buf).map_err(|err| match err {
            Error::Io(io_err) => io_err,
            other => io::Error::other(other),
        })
    }
}
