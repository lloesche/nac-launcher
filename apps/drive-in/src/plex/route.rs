//! The way to a server: its addresses, and which of them answers first.

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use nac_http::Resolver;
use serde_json::Value;

use super::Server;
use super::api::Api;
use super::entries::{flag, list, name, text};

/// How many addresses are tried at the same time; the HTTPS client opens no more at once.
const RUNNERS: usize = 4;
/// For all addresses together.
const RACE_TIME: Duration = Duration::from_secs(6);
/// How much later than the first a local address may answer and still win.
const LOCAL_BONUS: Duration = Duration::from_millis(150);
/// How often the race looks whether it is still wanted.
const LOOK_UP: Duration = Duration::from_millis(50);

/// A way to a server that has answered.
pub struct Route {
    pub base: String,
    pub token: String,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Address {
    pub base: String,
    pub local: bool,
}

/// A server as the account describes it.
pub struct Resource {
    pub id: String,
    pub name: String,
    pub token: String,
    owned: bool,
    online: bool,
    pub addresses: Vec<Address>,
}

impl Resource {
    /// All servers in the account's answer; `None` if it isn't a list.
    pub fn all(answer: &Value) -> Option<Vec<Self>> {
        let mut servers: Vec<Self> = answer.as_array()?.iter().filter_map(Self::read).collect();
        servers.sort_by_key(|server| !server.owned);
        Some(servers)
    }

    fn read(entry: &Value) -> Option<Self> {
        if !text(entry, "provides")?.split(',').any(|what| what.trim() == "server") {
            return None;
        }
        let id = name(entry, "clientIdentifier")?;
        Some(Self {
            name: text(entry, "name").unwrap_or(&id).to_owned(),
            token: text(entry, "accessToken")?.to_owned(),
            owned: flag(entry, "owned"),
            online: flag(entry, "presence"),
            addresses: addresses(list(entry, "connections")),
            id,
        })
    }

    pub fn server(&self) -> Server {
        Server {
            id: self.id.clone(),
            name: self.name.clone(),
            owned: self.owned,
            online: self.online,
        }
    }
}

/// The direct, encrypted addresses: local and public ones in turn. A server often lists local
/// addresses that lead nowhere; they mustn't take all the runners.
fn addresses(connections: &[Value]) -> Vec<Address> {
    let (local, public): (Vec<Address>, Vec<Address>) = connections
        .iter()
        .filter(|connection| !flag(connection, "relay"))
        .filter_map(|connection| {
            let uri = text(connection, "uri").filter(|uri| uri.starts_with("https://"))?;
            let base = uri.trim_end_matches('/').to_owned();
            Some(Address { base, local: flag(connection, "local") })
        })
        .partition(|address| address.local);

    let mut mixed: Vec<Address> = Vec::with_capacity(local.len() + public.len());
    let (mut local, mut public) = (local.into_iter(), public.into_iter());
    loop {
        let pair = [local.next(), public.next()];
        if pair.iter().all(Option::is_none) {
            return mixed;
        }
        for address in pair.into_iter().flatten() {
            if !mixed.contains(&address) {
                mixed.push(address);
            }
        }
    }
}

/// Tries all `addresses` at the same time and returns the first where `server` answers, a local
/// one if it isn't much slower. Ends within [`RACE_TIME`], or as soon as `give_up` says so.
pub fn race<'a>(
    api: &Api,
    server: &str,
    addresses: &'a [Address],
    give_up: impl Fn() -> bool,
) -> Option<&'a Address> {
    let next = AtomicUsize::new(0);
    let over = Arc::new(AtomicBool::new(false));
    let (finish, finished) = mpsc::channel();

    thread::scope(|scope| {
        for _ in 0..addresses.len().min(RUNNERS) {
            let (next, over, finish) = (&next, &over, finish.clone());
            let run = move || {
                while !over.load(Ordering::Relaxed)
                    && let Some(address) = addresses.get(next.fetch_add(1, Ordering::Relaxed))
                {
                    if api.identity(&address.base, Arc::clone(over)).is_ok_and(|id| id == server) {
                        let _ = finish.send(address);
                    }
                }
            };
            if thread::Builder::new().name("race".into()).spawn_scoped(scope, run).is_err() {
                break;
            }
        }
        drop(finish);
        let winner = winner(&finished, addresses.iter().any(|a| a.local), give_up);
        over.store(true, Ordering::Relaxed);
        winner
    })
}

fn winner<'a>(
    finished: &mpsc::Receiver<&'a Address>,
    any_local: bool,
    give_up: impl Fn() -> bool,
) -> Option<&'a Address> {
    let mut end = Instant::now() + RACE_TIME;
    let mut first: Option<&Address> = None;
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() || give_up() {
            return first;
        }
        match finished.recv_timeout(left.min(LOOK_UP)) {
            Ok(address) if address.local || !any_local => return Some(address),
            Ok(address) => {
                if first.is_none() {
                    first = Some(address);
                    end = end.min(Instant::now() + LOCAL_BONUS);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return first,
        }
    }
}

/// Reads the address out of names such as `192-168-1-2.<id>.plex.direct`. Many routers drop DNS
/// answers that point into the local network. The certificate is still checked against the name.
#[derive(Debug)]
pub struct DirectNames {
    /// For all other names.
    pub others: Arc<dyn Resolver>,
}

impl Resolver for DirectNames {
    fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        match address_in(host) {
            Some(ip) => Ok(vec![SocketAddr::from((ip, port))]),
            None => self.others.resolve(host, port),
        }
    }
}

fn address_in(host: &str) -> Option<Ipv4Addr> {
    let (first, rest) = host.split_once('.')?;
    let (_id, domain) = rest.split_once('.')?;
    if !domain.eq_ignore_ascii_case("plex.direct") {
        return None;
    }
    first.replace('-', ".").parse().ok()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_direct_name_contains_its_address() {
        let ip = Some(Ipv4Addr::new(192, 168, 1, 2));
        assert_eq!(address_in("192-168-1-2.0123abcd.plex.direct"), ip);
        assert_eq!(address_in("192-168-1-2.0123abcd.PLEX.direct"), ip);
        for other in [
            "192-168-1-2.plex.direct",
            "192-168-1-2.0123abcd.example.com",
            "192-168-1.0123abcd.plex.direct",
            "192-168-1-256.0123abcd.plex.direct",
            "plex.tv",
        ] {
            assert_eq!(address_in(other), None, "{other}");
        }
    }

    #[test]
    fn only_servers_with_direct_encrypted_addresses_in_turn() {
        let servers = Resource::all(&json!([
            {"provides": "player", "clientIdentifier": "tv", "accessToken": "t"},
            "nonsense",
            {"provides": "server", "clientIdentifier": "no-token"},
            {"provides": "server", "clientIdentifier": "b", "accessToken": "t", "name": "Shared",
             "owned": false, "connections": null},
            {"provides": "client,server", "clientIdentifier": "a", "accessToken": "t",
             "name": "Mine", "owned": true, "presence": 1, "connections": [
                {"uri": "https://l1", "local": true},
                {"uri": "https://l2/", "local": true},
                {"uri": "http://plain", "local": true},
                {"uri": "https://relay", "local": false, "relay": true},
                {"uri": "https://p1", "local": false},
                {"uri": "https://p1", "local": false},
                {"address": "no uri"}
            ]}
        ]))
        .unwrap();
        let names: Vec<_> = servers.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["Mine", "Shared"]);
        assert!(servers[0].server().online && !servers[1].server().online);
        let bases: Vec<_> = servers[0].addresses.iter().map(|a| a.base.as_str()).collect();
        assert_eq!(bases, ["https://l1", "https://p1", "https://l2"]);
        assert!(Resource::all(&json!({"errors": []})).is_none());
    }
}
