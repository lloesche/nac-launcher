//! Strict HTTPS URL parser and redirect resolver.

use crate::Error;
use crate::pool::OriginKey;

const HTTPS_DEFAULT_PORT: u16 = 443;

/// Parsed HTTPS URL with validated host, port, and request target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Url {
    pub host: String,
    pub port: u16,
    pub path_and_query: String,
}

impl Url {
    /// Parses an absolute `https://` URL. Rejects non-HTTPS schemes, embedded userinfo, control
    /// characters, whitespace, fragments (stripped), and empty hosts.
    pub fn parse(raw: &str) -> Result<Self, Error> {
        if raw.is_empty() || raw.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err(Error::InvalidUrl("URL is empty or contains control characters"));
        }
        let no_frag = raw.split('#').next().unwrap_or(raw);
        let rest =
            strip_https_prefix(no_frag).ok_or(Error::InvalidUrl("URL must start with https://"))?;

        let (authority, path_and_query) = match rest.find(['/', '?']) {
            Some(idx) => {
                let tail = &rest[idx..];
                let pq = if tail.starts_with('?') { format!("/{tail}") } else { tail.to_owned() };
                (&rest[..idx], pq)
            }
            None => (rest, "/".to_owned()),
        };

        if authority.is_empty() || authority.contains('@') {
            return Err(Error::InvalidUrl("URL authority is empty or contains userinfo"));
        }

        let (host, port) = parse_authority(authority)?;
        Ok(Self { host, port, path_and_query })
    }

    /// Resolves an HTTP `Location` header value relative to this HTTPS URL.
    pub fn resolve_redirect(&self, location: &str) -> Result<Self, Error> {
        let loc = location.trim();
        if loc.is_empty() || loc.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err(Error::InvalidUrl("redirect Location is empty or invalid"));
        }
        if strip_https_prefix(loc).is_some() {
            return Self::parse(loc);
        }
        if let Some(rest) = loc.strip_prefix("//") {
            return Self::parse(&format!("https://{rest}"));
        }
        // Reject any other explicit scheme (e.g. `http://`, `ftp://`).
        if let Some(colon) = loc.find(':')
            && loc[..colon]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
            && loc.get(colon..colon + 3) == Some("://")
        {
            return Err(Error::InvalidUrl("redirect must use https://"));
        }

        let no_frag = loc.split('#').next().unwrap_or(loc);
        let pq = if no_frag.starts_with('/') {
            no_frag.to_owned()
        } else if no_frag.starts_with('?') {
            let base_path = self.path_and_query.split('?').next().unwrap_or("/");
            format!("{base_path}{no_frag}")
        } else {
            let base_path = self.path_and_query.split('?').next().unwrap_or("/");
            let dir = match base_path.rfind('/') {
                Some(i) => &base_path[..=i],
                None => "/",
            };
            format!("{dir}{no_frag}")
        };
        Ok(Self { host: self.host.clone(), port: self.port, path_and_query: pq })
    }

    /// Formats the `Host` header value, omitting the default port `443`.
    pub fn host_header(&self) -> String {
        let formatted_host =
            if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        if self.port == HTTPS_DEFAULT_PORT {
            formatted_host
        } else {
            format!("{formatted_host}:{}", self.port)
        }
    }

    /// Returns `true` when this URL's host equals `other` case-insensitively.
    pub fn same_host(&self, other: &str) -> bool {
        self.host.eq_ignore_ascii_case(other)
    }

    /// Returns `true` when host (case-insensitive) and port both match `other`.
    pub(crate) fn same_origin(&self, other: &Self) -> bool {
        self.same_host(&other.host) && self.port == other.port
    }

    /// Builds the keep-alive pool key for this URL's origin.
    pub(crate) fn origin_key(&self) -> OriginKey {
        OriginKey { host: self.host.clone(), port: self.port }
    }
}

/// UTF-8-safe, ASCII case-insensitive `"https://"` prefix strip.
fn strip_https_prefix(s: &str) -> Option<&str> {
    let head = s.get(..8)?;
    head.eq_ignore_ascii_case("https://").then(|| &s[8..])
}

fn parse_authority(authority: &str) -> Result<(String, u16), Error> {
    if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']').ok_or(Error::InvalidUrl("unclosed IPv6 bracket"))?;
        let host = &rest[..end];
        if host.is_empty() {
            return Err(Error::InvalidUrl("empty IPv6 host"));
        }
        let after = &rest[end + 1..];
        let port = if after.is_empty() {
            HTTPS_DEFAULT_PORT
        } else if let Some(p) = after.strip_prefix(':') {
            parse_port(p)?
        } else {
            return Err(Error::InvalidUrl("unexpected characters after IPv6 host"));
        };
        return Ok((host.to_ascii_lowercase(), port));
    }

    match authority.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => {
            if h.is_empty() {
                return Err(Error::InvalidUrl("empty host"));
            }
            Ok((h.to_ascii_lowercase(), parse_port(p)?))
        }
        Some(_) => Err(Error::InvalidUrl("IPv6 host must be enclosed in brackets")),
        None => Ok((authority.to_ascii_lowercase(), HTTPS_DEFAULT_PORT)),
    }
}

fn parse_port(raw: &str) -> Result<u16, Error> {
    let port: u16 = raw.parse().map_err(|_| Error::InvalidUrl("invalid port number"))?;
    if port == 0 {
        return Err(Error::InvalidUrl("port 0 is not allowed"));
    }
    Ok(port)
}
