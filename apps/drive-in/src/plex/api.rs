//! Every call to the account and the server: adds who we are and the token, limits time and size,
//! and sorts what can go wrong.
//!
//! Nothing here, nor an error from here, may show a token, so no type that holds one has `Debug`.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use nac_http::{Client, Config, Error, Method, Request};
use serde_json::Value;

use super::Failure;
use super::entries::{container, name};
use super::route::Route;

/// The name the account lists the unit under.
pub const PRODUCT: &str = "Drive-in for Plex";
/// From this version of the server's interface on, `includeFields` means "only these".
const INTERFACE_VERSION: &str = "1.0.0";

const ACCOUNT_TIME: Duration = Duration::from_secs(10);
const LIST_TIME: Duration = Duration::from_secs(20);
const PICTURE_TIME: Duration = Duration::from_secs(15);
/// For one address, from the lookup to the answer.
const IDENTITY_TIME: Duration = Duration::from_secs(3);

const MAX_LIST_BYTES: u64 = 4 * 1024 * 1024;
const MAX_PICTURE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_IDENTITY_BYTES: u64 = 64 * 1024;

/// Why a call brought nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trouble {
    /// No connection, or no answer in time.
    Lost,
    /// The token isn't accepted.
    Denied,
    /// Any other status that isn't a success.
    Status(u16),
    /// An answer that can't be read.
    Garbled,
    /// The service is ending, or nobody needs the answer any more.
    Stopped,
}

impl From<Trouble> for Failure {
    fn from(trouble: Trouble) -> Self {
        match trouble {
            Trouble::Lost | Trouble::Stopped => Self::Offline,
            Trouble::Denied | Trouble::Status(_) | Trouble::Garbled => Self::Unexpected,
        }
    }
}

impl From<Error> for Trouble {
    fn from(error: Error) -> Self {
        match error {
            Error::Cancelled => Self::Stopped,
            // A wrong certificate is what the login page of a public Wi-Fi looks like.
            Error::ClockNotSet { .. }
            | Error::DnsTimeout { .. }
            | Error::DnsFailed { .. }
            | Error::ConnectTimeout { .. }
            | Error::Tls(_)
            | Error::Io(_) => Self::Lost,
            Error::InvalidUrl(_)
            | Error::Protocol(_)
            | Error::ResponseTooLarge { .. }
            | Error::RedirectBlocked { .. }
            | Error::TooManyRedirects { .. } => Self::Garbled,
        }
    }
}

/// Which part of a long list to send.
#[derive(Clone, Copy)]
pub struct Page {
    pub start: usize,
    pub size: usize,
}

pub struct Api {
    client: Client,
    account: String,
    client_id: String,
    stop: Arc<AtomicBool>,
}

impl Api {
    /// `account` is the address of the account's service; `stop` ends every call under way.
    pub fn new(
        config: Config,
        account: String,
        client_id: String,
        stop: Arc<AtomicBool>,
    ) -> Result<Self, Error> {
        Ok(Self { client: Client::new(config)?, account, client_id, stop })
    }

    /// Asks the account for a new code.
    pub fn new_pin(&self) -> Result<Value, Trouble> {
        let url = format!("{}/api/v2/pins", self.account);
        self.json(Request::new(Method::Post, url).total_timeout(ACCOUNT_TIME), None)
    }

    pub fn pin(&self, id: &str) -> Result<Value, Trouble> {
        let url = format!("{}/api/v2/pins/{}", self.account, encoded(id));
        self.json(Request::get(url).total_timeout(ACCOUNT_TIME), None)
    }

    /// The servers of the account, with their addresses.
    pub fn resources(&self, account_token: &str) -> Result<Value, Trouble> {
        let url = format!(
            "{}/api/v2/resources?includeHttps=1&includeRelay=0&includeIPv6=0",
            self.account
        );
        self.json(Request::get(url).total_timeout(ACCOUNT_TIME), Some(account_token))
    }

    /// A list from the server, whole or a page of it. `path` includes the query.
    pub fn list(&self, route: &Route, path: &str, page: Option<Page>) -> Result<Value, Trouble> {
        let mut request = Request::get(format!("{}{path}", route.base))
            .total_timeout(LIST_TIME)
            .max_body_bytes(MAX_LIST_BYTES)
            .header("X-Plex-Pms-Api-Version", INTERFACE_VERSION);
        if let Some(page) = page {
            request = request
                .header("X-Plex-Container-Start", page.start.to_string())
                .header("X-Plex-Container-Size", page.size.to_string());
        }
        self.json(request, Some(&route.token))
    }

    pub fn picture(&self, route: &Route, path: &str) -> Result<Vec<u8>, Trouble> {
        let request = Request::get(format!("{}{path}", route.base))
            .total_timeout(PICTURE_TIME)
            .max_body_bytes(MAX_PICTURE_BYTES);
        self.bytes(request, Some(&route.token))
    }

    /// Which server answers at `base`. Says nothing about us: it may be the wrong one.
    pub fn identity(&self, base: &str, cancel: Arc<AtomicBool>) -> Result<String, Trouble> {
        let request = Request::get(format!("{base}/identity"))
            .header("Accept", "application/json")
            .total_timeout(IDENTITY_TIME)
            .max_body_bytes(MAX_IDENTITY_BYTES)
            .cancel(cancel);
        let answer = parsed(&self.send(request)?)?;
        container(&answer).and_then(|c| name(c, "machineIdentifier")).ok_or(Trouble::Garbled)
    }

    fn json(&self, request: Request, token: Option<&str>) -> Result<Value, Trouble> {
        parsed(&self.bytes(request.header("Accept", "application/json"), token)?)
    }

    fn bytes(&self, request: Request, token: Option<&str>) -> Result<Vec<u8>, Trouble> {
        let request =
            with_plex_headers(request, &self.client_id, token).cancel(Arc::clone(&self.stop));
        self.send(request)
    }

    fn send(&self, request: Request) -> Result<Vec<u8>, Trouble> {
        let response = self.client.send(request)?;
        match response.status() {
            200..=299 => Ok(response.into_bytes()?),
            401 => Err(Trouble::Denied),
            status => Err(Trouble::Status(status)),
        }
    }
}

/// Adds the standard Plex client identity headers (`X-Plex-Client-Identifier`, `X-Plex-Product`,
/// `X-Plex-Version`, `X-Plex-Platform`, `X-Plex-Device`, `X-Plex-Device-Name`, and optional
/// `X-Plex-Token`) shared by browsing and playback requests.
pub fn with_plex_headers(mut request: Request, client_id: &str, token: Option<&str>) -> Request {
    request = request
        .header("X-Plex-Client-Identifier", client_id)
        .header("X-Plex-Product", PRODUCT)
        .header("X-Plex-Version", app_version())
        .header("X-Plex-Platform", "Linux")
        .header("X-Plex-Device", "Head unit")
        .header("X-Plex-Device-Name", PRODUCT);
    if let Some(token) = token {
        request = request.header("X-Plex-Token", token);
    }
    request
}

/// Reads `version = "..."` from `apps/drive-in/app.toml` (the crate's own `Cargo.toml` stays at
/// `0.0.0` so unchanged apps keep identical binary hashes across workspace releases).
pub fn app_version() -> &'static str {
    const MANIFEST: &str = include_str!("../../app.toml");
    MANIFEST
        .lines()
        .find_map(|line| {
            let rest = line.trim().strip_prefix("version")?.trim().strip_prefix('=')?.trim();
            rest.strip_prefix('"')?.strip_suffix('"')
        })
        .unwrap_or("0.1.0")
}

fn parsed(body: &[u8]) -> Result<Value, Trouble> {
    serde_json::from_slice(body).map_err(|_| Trouble::Garbled)
}

/// `text` as one part of a path or as the value of a parameter.
pub fn encoded(text: &str) -> String {
    use std::fmt::Write;

    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

#[cfg(test)]
mod version_tests {
    use super::app_version;

    #[test]
    fn plex_version_comes_from_app_toml_not_zero() {
        assert_ne!(app_version(), "0.0.0");
        assert!(!app_version().is_empty());
    }
}
