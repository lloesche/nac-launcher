//! What the pages and the threads have in common: the requests that wait, the search for a way to
//! the server, and the pictures. One lock, held only to look or to note something down, never
//! during a call.
//!
//! Work begun for one server must never go on at another: both may have a library "1". So every
//! task remembers the turn it belongs to, and each choice of a server begins a new turn.

use std::collections::HashMap;
use std::mem::{Discriminant, discriminant, take};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use nac_app::runtime::log;

use super::api::Trouble;
use super::pictures::Pictures;
use super::route::Route;
use super::{Event, Failure, Image, PictureId, Request};

/// How long a list waits for a way to the server before it is reported as failed.
const ROUTE_TIME: Duration = Duration::from_secs(10);
/// How often the account is asked for a new token at most, should the server accept none.
const RENEWAL_TIME: Duration = Duration::from_secs(60);

/// How long to wait before trying again.
#[derive(Clone, Copy)]
pub struct Pauses {
    /// After the first failures, one for each.
    pub first: &'static [Duration],
    /// After all others.
    pub then: Duration,
}

impl Pauses {
    pub fn after(self, failures: usize) -> Duration {
        self.first.get(failures.saturating_sub(1)).copied().unwrap_or(self.then)
    }
}

/// Something for the pages, and what it changes in [`Saved`](super::Saved).
pub struct News {
    pub event: Event,
    pub change: Option<Change>,
}

/// What changes in [`Saved`](super::Saved).
pub enum Change {
    Linked { token: String },
    Unlinked,
}

/// Work for the thread that talks to the account.
pub enum AccountTask {
    Answer(Request),
    /// It is time to ask whether the code was entered.
    AskForLink,
    Search(SearchTask),
}

pub struct SearchTask {
    pub server: String,
    /// The server didn't accept the token: ask the account for a new one first.
    pub renew: bool,
    turn: u64,
}

pub struct ListTask {
    pub request: Request,
    turn: u64,
    /// Which request of its kind this is.
    number: u64,
}

pub struct PictureTask {
    pub id: PictureId,
    pub route: Arc<Route>,
    turn: u64,
}

/// Why there is no list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListMiss {
    /// The pages want something else by now.
    Unwanted,
    /// For want of a connection: worth asking again when there is one.
    NoConnection(Failure),
    /// The server's answer is of no use.
    BadAnswer(Failure),
}

pub struct Desk {
    state: Mutex<State>,
    changed: Condvar,
    news: Sender<News>,
    pauses: Pauses,
    stop: Arc<AtomicBool>,
}

#[derive(Default)]
struct State {
    /// Not begun yet: at most one of each kind, the oldest first.
    requests: Vec<Request>,
    /// The newest list of each kind that the pages wait for, begun or not.
    awaited: HashMap<Discriminant<Request>, Awaited>,
    /// How many lists were asked for.
    lists: u64,
    pictures: Pictures,
    /// Raised with each other server or account.
    turn: u64,
    /// The server the pages chose.
    server: Option<String>,
    route: Option<Arc<Route>>,
    search: Search,
}

/// A list from the request to its result.
struct Awaited {
    request: Request,
    /// Different for each, also if the same list is asked for later.
    number: u64,
}

/// The search for a way to the server. It goes on until there is one or nobody waits for it.
#[derive(Default)]
struct Search {
    /// When to begin; `None` while it runs and while it isn't needed.
    due: Option<Instant>,
    /// The pages are closed: none begins until they want something again.
    paused: bool,
    /// How many have failed in a row, and when and why the last one did.
    failures: usize,
    failed: Option<(Instant, Failure)>,
    /// There was a connection since the pages asked for one.
    reached: bool,
    /// The pages know that there is no connection, so they want to hear when there is one.
    reported: bool,
    /// The server didn't accept the token.
    renew: bool,
    renewed: Option<Instant>,
}

impl Search {
    fn begins(&self) -> Option<Instant> {
        self.due.filter(|_| !self.paused)
    }
}

/// What a look at the state has brought.
enum Look<T> {
    Ready(T),
    /// Look again after a change, or at this time.
    Again(Option<Instant>),
}

impl State {
    fn take(&mut self, wanted: fn(&Request) -> bool) -> Option<Request> {
        let at = self.requests.iter().position(wanted)?;
        Some(self.requests.remove(at))
    }

    /// Forgets everything about the server before.
    fn turn_to(&mut self, server: Option<String>) {
        self.turn += 1;
        self.requests.retain(is_account);
        self.awaited.clear();
        self.pictures = Pictures::default();
        self.server = server;
        self.route = None;
        self.search = Search::default();
    }

    /// Replaces a request of the same kind that waits.
    fn queue(&mut self, request: Request) {
        self.requests.retain(|waiting| discriminant(waiting) != discriminant(&request));
        self.requests.push(request);
    }

    /// A list that is on its way already isn't begun anew: a long one would never be finished if
    /// the pages lose patience and ask again. A different one ends it.
    fn queue_list(&mut self, request: Request) {
        let kind = discriminant(&request);
        if self.awaited.get(&kind).is_some_and(|awaited| awaited.request == request) {
            return;
        }
        self.lists += 1;
        self.awaited.insert(kind, Awaited { request: request.clone(), number: self.lists });
        self.queue(request);
    }

    /// Whether the pages still wait for this list and not for a newer one of its kind.
    fn wants(&self, task: &ListTask) -> bool {
        let awaited = self.awaited.get(&discriminant(&task.request));
        awaited.is_some_and(|awaited| awaited.number == task.number)
    }
}

/// The others in [`State::requests`] are for lists.
fn is_account(request: &Request) -> bool {
    matches!(request, Request::NewCode | Request::Servers)
}

impl Desk {
    /// `stop` ends the calls under way, too.
    pub fn new(news: Sender<News>, pauses: Pauses, stop: Arc<AtomicBool>) -> Self {
        Self { state: Mutex::default(), changed: Condvar::new(), news, pauses, stop }
    }

    // For the pages.

    pub fn put(&self, request: Request) {
        let mut state = self.lock();
        match request {
            Request::Pictures(ids) => {
                for (id, image) in state.pictures.want(ids) {
                    self.tell(Event::Picture { id, image: Some(image) });
                }
            }
            Request::Connect { server } => {
                if state.server.as_ref() != Some(&server) {
                    state.turn_to(Some(server));
                }
                let search = &mut state.search;
                search.due = Some(Instant::now());
                search.paused = false;
                search.failures = 0;
                search.reached = false;
                search.reported = true;
            }
            other if is_account(&other) => state.queue(other),
            list => {
                state.search.paused = false;
                state.queue_list(list);
            }
        }
        self.changed.notify_all();
    }

    /// Begins no search until the next list or [`Request::Connect`]. One that runs is finished.
    pub fn pause_search(&self) {
        self.lock().search.paused = true;
    }

    /// Ends all waits and calls.
    pub fn stop(&self) {
        // Under the lock, or a thread that is about to wait would miss it.
        let _state = self.lock();
        self.stop.store(true, Ordering::Relaxed);
        self.changed.notify_all();
    }

    pub fn tell(&self, event: Event) {
        self.send(event, None);
    }

    fn send(&self, event: Event, change: Option<Change>) {
        // Nobody listens any more while the service is ending.
        let _ = self.news.send(News { event, change });
    }

    // For the thread that talks to the account. `None` means that the service is ending.

    pub fn account_task(&self, ask_for_link: Option<Instant>) -> Option<AccountTask> {
        self.wait(|state, now| {
            let is_due = |at: Option<Instant>| at.is_some_and(|at| at <= now);
            if let Some(request) = state.take(is_account) {
                return Look::Ready(AccountTask::Answer(request));
            }
            if is_due(ask_for_link) {
                return Look::Ready(AccountTask::AskForLink);
            }
            let search = &mut state.search;
            if is_due(search.begins())
                && let Some(server) = state.server.clone()
            {
                search.due = None;
                let renew = take(&mut search.renew);
                if renew {
                    search.renewed = Some(now);
                }
                return Look::Ready(AccountTask::Search(SearchTask {
                    server,
                    renew,
                    turn: state.turn,
                }));
            }
            Look::Again(ask_for_link.into_iter().chain(search.begins()).min())
        })
    }

    /// Whether to leave the search for now, because something else comes first.
    pub fn search_must_yield(&self, task: &SearchTask) -> bool {
        let state = self.lock();
        self.stop.load(Ordering::Relaxed)
            || state.turn != task.turn
            || state.requests.iter().any(is_account)
    }

    /// The search has yielded and goes on after what came first.
    pub fn search_later(&self, task: &SearchTask) {
        let mut state = self.lock();
        if state.turn == task.turn {
            state.search.due = Some(Instant::now());
        }
    }

    pub fn found(&self, task: SearchTask, route: Route) {
        let mut state = self.lock();
        if state.turn != task.turn {
            return;
        }
        state.route = Some(Arc::new(route));
        let search = &mut state.search;
        // The token may have been refused during the search.
        if !search.renew {
            search.due = None;
        }
        search.failures = 0;
        search.reached = true;
        if take(&mut search.reported) {
            self.tell(Event::Connected { server: task.server });
        }
        log(format_args!("drive-in: connected to the server"));
        self.changed.notify_all();
    }

    pub fn not_found(&self, task: SearchTask, why: Failure) {
        let mut state = self.lock();
        if state.turn != task.turn {
            return;
        }
        let search = &mut state.search;
        let now = Instant::now();
        search.failures += 1;
        search.failed = Some((now, why));
        search.due = Some(now + self.pauses.after(search.failures));
        if search.failures == 1 {
            if search.reached {
                log(format_args!("drive-in: connection to the server lost"));
            } else {
                let request = Request::Connect { server: task.server };
                self.tell(Event::Failed { request, why });
            }
        }
        self.changed.notify_all();
    }

    /// No server is chosen any more.
    pub fn account_changed(&self, event: Event, change: Change) {
        self.lock().turn_to(None);
        self.send(event, Some(change));
        self.changed.notify_all();
    }

    // For the threads that talk to the server.

    pub fn list_task(&self) -> Option<ListTask> {
        self.wait(|state, _| match state.take(|request| !is_account(request)) {
            Some(request) => {
                // The one that waits is always the newest of its kind.
                let awaited = state.awaited.get(&discriminant(&request));
                let number = awaited.map_or(0, |awaited| awaited.number);
                Look::Ready(ListTask { request, turn: state.turn, number })
            }
            None => Look::Again(None),
        })
    }

    pub fn is_wanted(&self, task: &ListTask) -> bool {
        self.lock().wants(task)
    }

    /// The way to the server; if there is none, begins a search at once and waits a while for it.
    pub fn route(&self, task: &ListTask) -> Result<Arc<Route>, ListMiss> {
        let begun = Instant::now();
        let found = self.wait(|state, now| {
            if !state.wants(task) {
                return Look::Ready(Err(ListMiss::Unwanted));
            }
            if let Some(route) = &state.route {
                return Look::Ready(Ok(Arc::clone(route)));
            }
            let no_connection = |why| Look::Ready(Err(ListMiss::NoConnection(why)));
            if state.server.is_none() {
                return no_connection(Failure::ServerUnreachable);
            }
            if let Some((at, why)) = state.search.failed
                && at >= begun
            {
                return no_connection(why);
            }
            if now >= begun + ROUTE_TIME {
                return no_connection(Failure::Offline);
            }
            if state.search.due.is_some_and(|due| due > now) {
                state.search.due = Some(now);
                self.changed.notify_all();
            }
            Look::Again(Some(begun + ROUTE_TIME))
        });
        found.unwrap_or(Err(ListMiss::Unwanted))
    }

    /// `route` brought `trouble`. Returns whether another one may do better: then a search begins,
    /// unless it has already. If the caller gives up now, it begins after a pause: the pages ask
    /// again as soon as it ends, and a server that breaks off at each request would keep us busy.
    pub fn lost(&self, route: &Arc<Route>, trouble: Trouble, gives_up: bool) -> bool {
        let mut state = self.lock();
        if !state.route.as_ref().is_some_and(|current| Arc::ptr_eq(current, route)) {
            return true;
        }
        let denied = trouble == Trouble::Denied;
        let search = &mut state.search;
        if denied && search.renewed.is_some_and(|at| at.elapsed() < RENEWAL_TIME) {
            return false;
        }
        search.renew |= denied;
        let pause = if gives_up { self.pauses.after(1) } else { Duration::ZERO };
        search.due = Some(Instant::now() + pause);
        state.route = None;
        self.changed.notify_all();
        true
    }

    /// Hands a list to the pages, unless they have turned to another server.
    pub fn list_done(&self, task: ListTask, result: Result<Event, ListMiss>) {
        let mut state = self.lock();
        if state.turn != task.turn {
            return;
        }
        let wanted = state.wants(&task);
        if wanted {
            state.awaited.remove(&discriminant(&task.request));
        }
        let miss = match result {
            Ok(event) => return self.tell(event),
            Err(miss) => miss,
        };
        // A newer request of its kind brings its own result.
        if !wanted {
            return;
        }
        let request = task.request;
        match miss {
            ListMiss::Unwanted => {}
            ListMiss::BadAnswer(why) => self.tell(Event::Failed { request, why }),
            ListMiss::NoConnection(why) => {
                self.tell(Event::Failed { request, why });
                match (&state.route, state.server.clone()) {
                    // Found again in the meantime.
                    (Some(_), Some(server)) => self.tell(Event::Connected { server }),
                    _ => state.search.reported = true,
                }
            }
        }
    }

    /// The next picture, once there is a way to the server.
    pub fn picture_task(&self) -> Option<PictureTask> {
        self.wait(|state, now| {
            let Some(route) = state.route.clone() else { return Look::Again(None) };
            match state.pictures.next(now) {
                Some(id) => Look::Ready(PictureTask { id, route, turn: state.turn }),
                None => Look::Again(state.pictures.next_due()),
            }
        })
    }

    pub fn picture_done(&self, task: PictureTask, result: Result<Option<Image>, Trouble>) {
        let mut state = self.lock();
        if state.turn != task.turn {
            return;
        }
        match result {
            Ok(image) => {
                state.pictures.loaded(&task.id, image.as_ref());
                self.tell(Event::Picture { id: task.id, image });
            }
            Err(_) => state.pictures.failed(&task.id, Instant::now(), self.pauses),
        }
        self.changed.notify_all();
    }

    /// Returns the currently active server route, if connected.
    pub fn current_route(&self) -> Option<Arc<Route>> {
        self.lock().route.clone()
    }

    /// Reports a 401 on `old` to trigger server-token renewal through the account thread (the
    /// same path lists use), wakes any rested search, and waits up to `timeout` (or until
    /// `cancel` / service stop) for a fresh route.
    pub fn renew_route(
        &self,
        old: &Arc<Route>,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Option<Arc<Route>> {
        if !self.lost(old, Trouble::Denied, false) {
            return None;
        }
        let deadline = Instant::now() + timeout;
        let mut state = self.lock();
        state.search.paused = false;
        self.changed.notify_all();
        loop {
            if self.stop.load(Ordering::Relaxed) || cancel.load(Ordering::Acquire) {
                return None;
            }
            if let Some(cur) = state.route.as_ref()
                && !Arc::ptr_eq(cur, old)
            {
                return Some(Arc::clone(cur));
            }
            let rem = deadline.checked_duration_since(Instant::now())?;
            if rem.is_zero() {
                return None;
            }
            let wait = rem.min(Duration::from_millis(50));
            let (next, _) = self.changed.wait_timeout(state, wait).unwrap();
            state = next;
        }
    }

    /// Waits until `look` finds something; `None` if the service ends.
    fn wait<T>(&self, mut look: impl FnMut(&mut State, Instant) -> Look<T>) -> Option<T> {
        let mut state = self.lock();
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return None;
            }
            let now = Instant::now();
            state = match look(&mut state, now) {
                Look::Ready(found) => return Some(found),
                Look::Again(None) => self.changed.wait(state).unwrap_or_else(|e| e.into_inner()),
                Look::Again(Some(at)) => {
                    let left = at.saturating_duration_since(now);
                    self.changed.wait_timeout(state, left).unwrap_or_else(|e| e.into_inner()).0
                }
            };
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    const PAUSE: Duration = Duration::from_millis(10);

    fn desk() -> (Desk, mpsc::Receiver<News>) {
        let (send, news) = mpsc::channel();
        let pauses = Pauses { first: &[], then: PAUSE };
        (Desk::new(send, pauses, Arc::default()), news)
    }

    #[test]
    fn renew_route_wakes_rested_search_and_returns_new_address_and_token() {
        let (desk, _news) = desk();
        let desk = Arc::new(desk);
        desk.put(Request::Connect { server: "home".into() });
        let initial = search(&desk).expect("initial search");
        desk.found(
            initial,
            Route { base: "https://old.example:32400".into(), token: "old-tok".into() },
        );
        let old = desk.current_route().expect("route connected");

        // Window closed -> search is paused by pause_search().
        desk.pause_search();

        let desk_bg = Arc::clone(&desk);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let old_bg = Arc::clone(&old);
        let waiter = std::thread::spawn(move || {
            desk_bg.renew_route(&old_bg, Duration::from_secs(2), &cancel_bg)
        });

        // Account thread must be woken to search despite pause_search().
        let renewal = search(&desk).expect("woken renewal search");
        assert!(renewal.renew, "401 renewal must request fresh server credentials");
        desk.found(
            renewal,
            Route { base: "https://new.example:32400".into(), token: "new-tok".into() },
        );

        let renewed = waiter.join().unwrap().expect("renew_route must return fresh route");
        assert_eq!(renewed.base, "https://new.example:32400");
        assert_eq!(renewed.token, "new-tok");
    }

    #[test]
    fn renew_route_stops_promptly_when_cancelled() {
        let (desk, _news) = desk();
        let desk = Arc::new(desk);
        desk.put(Request::Connect { server: "home".into() });
        let initial = search(&desk).expect("initial search");
        desk.found(
            initial,
            Route { base: "https://old.example:32400".into(), token: "old-tok".into() },
        );
        let old = desk.current_route().expect("route connected");

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            cancel_bg.store(true, Ordering::Release);
        });

        let started = Instant::now();
        let res = desk.renew_route(&old, Duration::from_secs(5), &cancel);
        assert!(res.is_none(), "cancelled renew_route must return None");
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "cancelled renew_route must exit promptly, took {:?}",
            started.elapsed()
        );
    }

    /// The search that begins within ten pauses.
    fn search(desk: &Desk) -> Option<SearchTask> {
        match desk.account_task(Some(Instant::now() + 10 * PAUSE)) {
            Some(AccountTask::Search(task)) => Some(task),
            _ => None,
        }
    }

    #[test]
    fn a_search_rests_until_the_pages_want_something_again() {
        let connect = Request::Connect { server: "1".into() };
        for wish in [Request::Libraries, connect.clone()] {
            let (desk, _news) = desk();
            desk.put(connect.clone());
            let first = search(&desk).unwrap();
            desk.not_found(first, Failure::Offline);
            let second = search(&desk).expect("it goes on by itself");

            desk.pause_search();
            desk.not_found(second, Failure::Offline);
            assert!(search(&desk).is_none());
            desk.put(Request::Pictures(Vec::new()));
            assert!(search(&desk).is_none());
            desk.put(wish);
            assert!(search(&desk).is_some());
        }
    }

    #[test]
    fn the_last_pause_repeats() {
        const ONE: Duration = Duration::from_secs(1);
        const TWO: Duration = Duration::from_secs(2);
        let pauses = Pauses { first: &[ONE], then: TWO };
        assert_eq!([1, 2, 3].map(|failures| pauses.after(failures)), [ONE, TWO, TWO]);
    }
}
