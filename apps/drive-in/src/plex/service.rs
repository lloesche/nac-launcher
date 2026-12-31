//! The threads behind [`Service`]: one for the account, two for lists and two for pictures. While
//! the way to a server is searched, up to four more try its addresses.

use std::hash::{BuildHasher, RandomState};
use std::io;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use nac_app::runtime::log;

use super::account::Account;
use super::api::Api;
use super::desk::{Change, Desk, News, Pauses};
use super::route::DirectNames;
use super::{Event, Failure, Request, Saved, SavedServer, lists, pictures};

const ACCOUNT: &str = "https://plex.tv";
/// For one address, to connect and to agree on the encryption.
const CONNECT_TIME: Duration = Duration::from_secs(5);
/// Longer silence means that the connection is gone, such as after a change of networks.
const SILENCE: Duration = Duration::from_secs(10);
/// Between two questions whether the code was entered.
const CODE_PAUSE: Duration = Duration::from_secs(2);
/// After a failed search for the server, or a picture that failed to load.
const PAUSES: Pauses = Pauses {
    first: &[
        Duration::from_secs(2),
        Duration::from_secs(5),
        Duration::from_secs(10),
        Duration::from_secs(20),
        Duration::from_secs(40),
    ],
    then: Duration::from_secs(60),
};
const LIST_THREADS: usize = 2;
const PICTURE_THREADS: usize = 2;

/// Asks the account and the server in threads of its own, which end soon after it is dropped.
///
/// It looks for a lost server by itself, unless [`rest`](Self::rest) was called.
/// [`Event::Connected`] follows each [`Request::Connect`],
/// even after [`Event::Failed`], and each list that failed for want of a connection. Of several
/// lists of the same kind only the newest is sure to come.
pub struct Service {
    saved: Saved,
    desk: Arc<Desk>,
    news: mpsc::Receiver<News>,
    http_config: nac_http::Config,
    running: bool,
}

/// What the service talks to; tests use their own.
pub(super) struct Backend {
    /// The address of the account's service.
    pub account: String,
    pub http: nac_http::Config,
    pub code_pause: Duration,
    pub pauses: Pauses,
}

impl Default for Backend {
    fn default() -> Self {
        Self {
            account: ACCOUNT.into(),
            http: nac_http::Config {
                connect_timeout: CONNECT_TIME,
                idle_timeout: SILENCE,
                ..Default::default()
            },
            code_pause: CODE_PAUSE,
            pauses: PAUSES,
        }
    }
}

impl Service {
    pub fn start(saved: Saved) -> Self {
        Self::with_backend(saved, Backend::default())
    }

    pub(super) fn with_backend(mut saved: Saved, backend: Backend) -> Self {
        if saved.client_id.is_empty() {
            saved.client_id = random_id();
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (send_news, news) = mpsc::channel();
        let desk = Arc::new(Desk::new(send_news, backend.pauses, Arc::clone(&stop)));

        let mut http_config = backend.http.clone();
        http_config.resolver = Arc::new(DirectNames { others: http_config.resolver });
        let started = start_threads(&saved, http_config.clone(), backend, &desk, stop);
        if let Err(error) = &started {
            log(format_args!("drive-in: can't start the threads: {error}"));
            desk.stop();
        }
        Self { saved, desk, news, http_config, running: started.is_ok() }
    }

    /// Never waits.
    pub fn send(&self, request: Request) {
        if self.running {
            self.desk.put(request);
        } else {
            self.desk.tell(Event::Failed { request, why: Failure::Unexpected });
        }
    }

    /// Nobody looks at the pages: stops looking for a lost server until the next list or
    /// [`Request::Connect`]. Never waits.
    pub fn rest(&self) {
        self.desk.pause_search();
    }

    /// The next event that has arrived. Never waits.
    pub fn next_event(&mut self) -> Option<Event> {
        let news = self.news.try_recv().ok()?;
        match news.change {
            Some(Change::Linked { token }) => {
                self.saved.account_token = Some(token);
                self.saved.server = None;
            }
            Some(Change::Unlinked) => {
                self.saved.account_token = None;
                self.saved.server = None;
            }
            None => {}
        }
        Some(news.event)
    }

    /// What to keep. The app stores it whenever it changed.
    pub fn saved(&self) -> &Saved {
        &self.saved
    }

    /// The user's choice. A library belongs to its server, so they only change together.
    pub fn pin(&mut self, server: SavedServer, libraries: Vec<String>) {
        self.saved.server = Some(server);
        self.saved.pinned = libraries;
    }

    /// Returns the currently connected server's playback target, HTTP config, and a route
    /// refresher wired through the desk (the same renewal path lists use on 401).
    pub fn play_target(&self) -> Option<PlayTarget> {
        let route = self.desk.current_route()?;
        let desk = Arc::clone(&self.desk);
        let old = Arc::clone(&route);
        let refresh: crate::player::playback::TokenRefresher = Arc::new(move |cancel| {
            desk.renew_route(&old, std::time::Duration::from_secs(5), cancel).map(|r| {
                crate::player::playback::RenewedRoute {
                    base_url: r.base.clone(),
                    token: r.token.clone(),
                }
            })
        });
        Some(PlayTarget {
            target: crate::player::stream::PlexTarget {
                base_url: route.base.clone(),
                token: route.token.clone(),
                client_id: self.saved.client_id.clone(),
            },
            http: self.http_config.clone(),
            refresh: Some(refresh),
        })
    }
}

/// Everything the player needs to talk to the currently connected Plex server.
#[derive(Clone)]
pub struct PlayTarget {
    pub target: crate::player::stream::PlexTarget,
    pub http: nac_http::Config,
    pub refresh: Option<crate::player::playback::TokenRefresher>,
}

impl Drop for Service {
    /// Doesn't wait for the threads: that could hold up the pages.
    fn drop(&mut self) {
        self.desk.stop();
    }
}

fn start_threads(
    saved: &Saved,
    http: nac_http::Config,
    backend: Backend,
    desk: &Arc<Desk>,
    stop: Arc<AtomicBool>,
) -> io::Result<()> {
    let api = Api::new(http, backend.account, saved.client_id.clone(), stop);
    let api = Arc::new(api.map_err(io::Error::other)?);

    let token = saved.account_token.clone();
    let account = Account::new(Arc::clone(&api), Arc::clone(desk), backend.code_pause, token);
    spawn("account", move || account.run())?;
    for (name, count, run) in [
        ("lists", LIST_THREADS, lists::run as fn(&Api, &Desk)),
        ("pictures", PICTURE_THREADS, pictures::run),
    ] {
        for _ in 0..count {
            let (api, desk) = (Arc::clone(&api), Arc::clone(desk));
            spawn(name, move || run(&api, &desk))?;
        }
    }
    Ok(())
}

fn spawn(name: &str, run: impl FnOnce() + Send + 'static) -> io::Result<()> {
    thread::Builder::new().name(name.into()).spawn(run).map(drop)
}

/// 128 bits from the keys of the standard library's hash maps, which the system draws at random.
/// The id only has to be unique, not secret.
fn random_id() -> String {
    let part = || RandomState::new().hash_one(());
    format!("{:016x}{:016x}", part(), part())
}
