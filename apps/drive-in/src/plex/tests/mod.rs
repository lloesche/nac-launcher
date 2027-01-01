//! The whole [`Service`] against a small account and servers of our own.

mod fake;

use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::desk::Pauses;
use super::service::Backend;
use super::*;
use fake::{Answer, Call, Fake, HANG_UP, Names, Tls};

const ACCOUNT_TOKEN: &str = "secret-of-the-account";
const SERVER_TOKEN: &str = "secret-of-the-server";
const SERVER: &str = "server-1";
/// More than any test should need, even on a busy computer.
const PATIENCE: Duration = Duration::from_secs(20);

const CODE_PAUSE: Duration = Duration::from_millis(20);
const PAUSES: Pauses = Pauses { first: &[], then: Duration::from_millis(50) };

fn ok(body: &Value) -> Answer {
    (200, body.to_string().into_bytes())
}

fn missing() -> Answer {
    (404, Vec::new())
}

fn identity(server: &str) -> Answer {
    ok(&json!({"MediaContainer": {"machineIdentifier": server}}))
}

fn backend(tls: &Tls, account: &Fake) -> Backend {
    Backend {
        account: format!("https://account.test:{}", account.port),
        http: nac_http::Config {
            resolver: Arc::new(Names),
            idle_timeout: Duration::from_secs(2),
            ..nac_http::Config::default()
        }
        .with_root_store(tls.roots.clone()),
        code_pause: CODE_PAUSE,
        pauses: PAUSES,
    }
}

fn linked() -> Saved {
    Saved { account_token: Some(ACCOUNT_TOKEN.into()), ..Saved::default() }
}

fn address(port: u16, local: bool) -> Value {
    json!({"uri": format!("https://127-0-0-1.0123abcd.plex.direct:{port}"), "local": local})
}

fn resources(connections: &[Value]) -> Value {
    json!([{
        "provides": "server", "clientIdentifier": SERVER, "name": "Home", "owned": true,
        "presence": true, "accessToken": SERVER_TOKEN, "connections": connections
    }])
}

/// An account with one server.
fn account(tls: &Tls, connections: Vec<Value>) -> Fake {
    Fake::start(tls, move |call| match call.path() {
        "/api/v2/resources" => ok(&resources(&connections)),
        _ => missing(),
    })
}

/// A server that answers `more` besides its identity.
fn server(tls: &Tls, more: impl Fn(&Call) -> Answer + Send + Sync + 'static) -> Fake {
    Fake::start(tls, move |call| match call.path() {
        "/identity" => identity(SERVER),
        _ => more(call),
    })
}

fn no_libraries(call: &Call) -> Answer {
    match call.path() {
        "/library/sections" => ok(&json!({"MediaContainer": {"size": 0}})),
        _ => missing(),
    }
}

/// The next event; fails the test if none comes.
fn next(service: &mut Service) -> Event {
    let start = Instant::now();
    loop {
        if let Some(event) = service.next_event() {
            return event;
        }
        assert!(start.elapsed() < PATIENCE, "no event");
        thread::sleep(Duration::from_millis(2));
    }
}

fn connect(service: &mut Service) {
    service.send(Request::Connect { server: SERVER.into() });
    assert_eq!(next(service), Event::Connected { server: SERVER.into() });
}

fn connected(tls: &Tls, account: &Fake) -> Service {
    let mut service = Service::with_backend(linked(), backend(tls, account));
    connect(&mut service);
    service
}

/// A grey baseline JPEG: every block is one zero for "no difference in brightness" and one for
/// "nothing else".
pub fn jpeg(width: u16, height: u16) -> Vec<u8> {
    let [w1, w2] = width.to_be_bytes();
    let [h1, h2] = height.to_be_bytes();
    let mut file = vec![0xFF, 0xD8, 0xFF, 0xDB, 0, 67, 0];
    file.extend([1; 64]);
    file.extend([0xFF, 0xC0, 0, 11, 8, h1, h2, w1, w2, 1, 1, 0x11, 0]);
    for table in [0x00, 0x10] {
        file.extend([0xFF, 0xC4, 0, 20, table, 1]);
        file.extend([0; 16]);
    }
    file.extend([0xFF, 0xDA, 0, 8, 1, 1, 0, 0, 63, 0]);
    let blocks = usize::from(width).div_ceil(8) * usize::from(height).div_ceil(8);
    file.extend(vec![0; blocks / 4]);
    file.push(0xFF >> (blocks % 4 * 2));
    if file.ends_with(&[0xFF]) {
        file.push(0);
    }
    file.extend([0xFF, 0xD9]);
    file
}

#[test]
fn the_code_is_entered() {
    let tls = Tls::new();
    let asked = AtomicUsize::new(0);
    let account = Fake::start(&tls, move |call| match (call.method.as_str(), call.path()) {
        ("POST", "/api/v2/pins") => {
            (201, json!({"id": 42, "code": "AB12", "expiresIn": 900}).to_string().into_bytes())
        }
        // The first answers: not yet, a fault, and an answer that makes no sense.
        ("GET", "/api/v2/pins/42") => match asked.fetch_add(1, Ordering::Relaxed) {
            0 => ok(&json!({"id": 42, "authToken": null})),
            1 => (503, Vec::new()),
            2 => (200, b"<html>".to_vec()),
            _ => ok(&json!({"id": 42, "authToken": ACCOUNT_TOKEN})),
        },
        ("GET", "/api/v2/resources") => ok(&resources(&[])),
        _ => missing(),
    });
    let mut service = Service::with_backend(Saved::default(), backend(&tls, &account));
    let id = service.saved().client_id.clone();
    assert_eq!(id.len(), 32);

    service.send(Request::NewCode);
    assert_eq!(next(&mut service), Event::Code { code: "AB12".into() });
    assert_eq!(next(&mut service), Event::Linked);
    assert_eq!(service.saved().account_token.as_deref(), Some(ACCOUNT_TOKEN));

    service.send(Request::Servers);
    let home = Server { id: SERVER.into(), name: "Home".into(), owned: true, online: true };
    assert_eq!(next(&mut service), Event::Servers(vec![home]));

    for call in account.calls() {
        assert_eq!(call.header("X-Plex-Client-Identifier"), Some(id.as_str()));
        assert_eq!(call.header("X-Plex-Product"), Some("Drive-in for Plex"));
        assert!(!call.target.contains("strong") && !call.target.contains("secret"));
    }
}

#[test]
fn the_code_expires() {
    let tls = Tls::new();
    for (lasts, later) in [(0, ok(&json!({"authToken": null}))), (900, missing())] {
        let account = Fake::start(&tls, move |call| match call.method.as_str() {
            "POST" => ok(&json!({"id": "7", "code": "AB12", "expiresIn": lasts})),
            _ => later.clone(),
        });
        let mut service = Service::with_backend(Saved::default(), backend(&tls, &account));
        service.send(Request::NewCode);
        assert_eq!(next(&mut service), Event::Code { code: "AB12".into() });
        assert_eq!(next(&mut service), Event::CodeExpired);
        assert_eq!(service.saved().account_token, None);
    }
}

#[test]
fn only_a_401_of_the_account_unlinks() {
    let tls = Tls::new();
    let status = Arc::new(AtomicUsize::new(500));
    let answered = Arc::clone(&status);
    let account = Fake::start(&tls, move |_| (answered.load(Ordering::Relaxed) as u16, Vec::new()));
    let mut service = Service::with_backend(linked(), backend(&tls, &account));

    let failed = |why| Event::Failed { request: Request::Servers, why };
    service.send(Request::Servers);
    assert_eq!(next(&mut service), failed(Failure::Unexpected));
    account.set_down(true);
    service.send(Request::Servers);
    assert_eq!(next(&mut service), failed(Failure::Offline));
    assert!(service.saved().account_token.is_some());

    account.set_down(false);
    status.store(401, Ordering::Relaxed);
    service.send(Request::Servers);
    assert_eq!(next(&mut service), Event::Unlinked);
    assert!(service.saved().account_token.is_none());
}

#[test]
fn an_address_that_hangs_and_a_wrong_server_dont_matter() {
    let tls = Tls::new();
    let hanging = TcpListener::bind("127.0.0.1:0").unwrap();
    let other = Fake::start(&tls, |_| identity("another server"));
    let right = server(&tls, no_libraries);
    let account = account(
        &tls,
        vec![
            address(hanging.local_addr().unwrap().port(), true),
            address(other.port, true),
            address(right.port, false),
        ],
    );

    let start = Instant::now();
    let mut service = connected(&tls, &account);
    assert!(start.elapsed() < Duration::from_secs(2), "waited for the address that hangs");
    assert!(service.saved().server.is_none(), "that is for the pages to decide");

    service.send(Request::Libraries);
    assert_eq!(next(&mut service), Event::Libraries(vec![]));

    // Each token went to its own host only, and never into an address.
    let token = |call: &Call| call.header("X-Plex-Token").map(str::to_owned);
    assert!(account.calls().iter().all(|c| token(c).as_deref() == Some(ACCOUNT_TOKEN)));
    assert!(other.calls().iter().all(|c| token(c).is_none()));
    assert_eq!(token(&right.calls_to("/library/sections")[0]).as_deref(), Some(SERVER_TOKEN));
    for call in account.calls().iter().chain(&right.calls()) {
        assert!(!call.target.contains("secret"));
    }
}

#[test]
fn a_local_address_wins_if_it_is_about_as_fast() {
    let tls = Tls::new();
    let public = server(&tls, no_libraries);
    let local = Fake::start(&tls, |call| {
        if call.path() == "/identity" {
            thread::sleep(Duration::from_millis(40));
            identity(SERVER)
        } else {
            no_libraries(call)
        }
    });
    let account = account(&tls, vec![address(public.port, false), address(local.port, true)]);
    let mut service = connected(&tls, &account);
    service.send(Request::Libraries);
    next(&mut service);
    assert_eq!(local.calls_to("/library/sections").len(), 1);
}

#[test]
fn a_server_without_a_way_is_unreachable_until_it_answers() {
    let tls = Tls::new();
    let server = server(&tls, no_libraries);
    server.set_down(true);
    let account = account(&tls, vec![address(server.port, true)]);
    let mut service = Service::with_backend(linked(), backend(&tls, &account));

    let request = Request::Connect { server: SERVER.into() };
    service.send(request.clone());
    let why = Failure::ServerUnreachable;
    assert_eq!(next(&mut service), Event::Failed { request, why });
    server.set_down(false);
    assert_eq!(next(&mut service), Event::Connected { server: SERVER.into() });
}

#[test]
fn a_list_in_two_pages_with_broken_entries() {
    let tls = Tls::new();
    let server = server(&tls, |call| match call.path() {
        "/library/sections" => ok(&json!({"MediaContainer": {"Directory": [
            {"key": "1", "type": "movie", "title": "Films"},
            {"key": "2", "type": "artist", "title": "Music"},
            {"type": "show", "title": "No key"},
            {"key": 3, "type": "show", "title": "Series"}
        ]}})),
        "/library/sections/1/all" => {
            let number = |name| call.header(name).unwrap().parse::<usize>().unwrap();
            let start = number("X-Plex-Container-Start");
            let end = (start + number("X-Plex-Container-Size")).min(400);
            let film = |n| match n {
                5 => json!("broken"),
                350 => json!({"type": "movie", "title": 3}),
                n => json!({"type": "movie", "ratingKey": n.to_string(), "title": format!("F{n}")}),
            };
            let films: Vec<Value> = (start..end).map(film).collect();
            ok(&json!({"MediaContainer": {"totalSize": 400, "Metadata": films}}))
        }
        _ => missing(),
    });
    let account = account(&tls, vec![address(server.port, true)]);
    let mut service = connected(&tls, &account);

    service.send(Request::Libraries);
    let library =
        |key: &str, title: &str, kind| Library { key: key.into(), title: title.into(), kind };
    let libraries = vec![
        library("1", "Films", LibraryKind::Films),
        library("3", "Series", LibraryKind::Series),
    ];
    assert_eq!(next(&mut service), Event::Libraries(libraries));

    service.send(Request::Items { library: "1".into() });
    let Event::Items { library, items } = next(&mut service) else { panic!("not the films") };
    assert_eq!(library, "1");
    assert_eq!(items.len(), 398);
    assert_eq!((items[0].key.as_str(), items[397].key.as_str()), ("0", "399"));
    assert_eq!(server.calls_to("/library/sections/1/all").len(), 2);

    let request = Request::Seasons { series: "9".into() };
    service.send(request.clone());
    assert_eq!(next(&mut service), Event::Failed { request, why: Failure::Unexpected });
}

#[test]
fn shelves_seasons_and_episodes() {
    let tls = Tls::new();
    let server = server(&tls, |call| match call.path() {
        "/hubs/sections/2" => ok(&json!({"MediaContainer": {"Hub": [
            {"title": "Empty"},
            {"title": "New", "Metadata": [{"type": "show", "ratingKey": "9", "title": "Lost"}]}
        ]}})),
        "/library/metadata/9/children" => ok(&json!({"MediaContainer": {"Metadata": [
            {"type": "season", "ratingKey": "10", "title": "Season 1", "index": 1, "leafCount": 2}
        ]}})),
        "/library/metadata/10/children" => ok(&json!({"MediaContainer": {"Metadata": [
            {"type": "episode", "ratingKey": "11", "title": "Pilot", "index": 1}
        ]}})),
        _ => missing(),
    });
    let account = account(&tls, vec![address(server.port, true)]);
    let mut service = connected(&tls, &account);

    service.send(Request::Shelves { library: "2".into() });
    let Event::Shelves { shelves, .. } = next(&mut service) else { panic!("no shelves") };
    assert_eq!(shelves.len(), 1);
    assert_eq!((shelves[0].title.as_str(), shelves[0].items[0].kind), ("New", ItemKind::Series));
    let call = server.calls_to("/hubs/sections/2").remove(0);
    let fields = call.target.split('&').find_map(|part| part.strip_prefix("includeFields="));
    let fields: Vec<_> = fields.unwrap().split(',').collect();
    for cover in ["thumb", "parentThumb", "grandparentThumb"] {
        assert!(fields.contains(&cover), "the server leaves out {cover}");
    }

    service.send(Request::Seasons { series: "9".into() });
    let Event::Seasons { seasons, .. } = next(&mut service) else { panic!("no seasons") };
    assert_eq!((seasons[0].number, seasons[0].unwatched), (Some(1), 2));

    service.send(Request::Episodes { season: "10".into() });
    let Event::Episodes { episodes, .. } = next(&mut service) else { panic!("no episodes") };
    assert_eq!(episodes[0].kind, ItemKind::Episode);
}

#[test]
fn pictures_come_once_two_at_a_time_and_from_memory_after() {
    let tls = Tls::new();
    let (loading, most) = (AtomicUsize::new(0), Arc::new(AtomicUsize::new(0)));
    let (busy, cut) = (AtomicBool::new(false), AtomicBool::new(false));
    let seen = Arc::clone(&most);
    let server = server(&tls, move |call| {
        assert_eq!(call.path(), "/photo/:/transcode");
        assert!(call.target.contains("width=16&height=16&"));
        seen.fetch_max(loading.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
        // The first request waits for a second one, and all leave a third one time to come.
        let start = Instant::now();
        while seen.load(Ordering::SeqCst) < 2 && start.elapsed() < PATIENCE / 2 {
            thread::sleep(Duration::from_millis(2));
        }
        thread::sleep(Duration::from_millis(30));
        loading.fetch_sub(1, Ordering::SeqCst);
        match call.target.rsplit_once("url=").unwrap().1 {
            "%2Fnone" => missing(),
            "%2Fbusy" if !busy.swap(true, Ordering::Relaxed) => (503, Vec::new()),
            "%2Fcut" if !cut.swap(true, Ordering::Relaxed) => HANG_UP,
            "%2Fdamaged" => (200, b"no picture".to_vec()),
            _ => (200, jpeg(16, 24)),
        }
    });
    let account = account(&tls, vec![address(server.port, true)]);
    let mut service = connected(&tls, &account);

    let id = |path: &str| PictureId { path: path.into(), width: 16, height: 16 };
    let ids = ["/a", "/none", "/busy", "/cut", "/damaged", "/b", "/c"].map(id).to_vec();
    service.send(Request::Pictures(ids.clone()));
    for _ in &ids {
        let Event::Picture { id, image } = next(&mut service) else { panic!("not a picture") };
        assert_eq!(image.is_none(), id.path == "/none" || id.path == "/damaged", "{id:?}");
        assert!(image.is_none_or(|image| image.size() == (16, 16)));
    }
    assert_eq!(most.load(Ordering::SeqCst), 2);

    let before = server.calls().len();
    service.send(Request::Pictures(vec![id("/b")]));
    assert!(matches!(service.next_event(), Some(Event::Picture { image: Some(_), .. })));
    assert_eq!(server.calls().len(), before);
}

#[test]
fn a_lost_server_is_found_at_its_new_address() {
    let tls = Tls::new();
    let (first, second) = (server(&tls, no_libraries), server(&tls, no_libraries));
    let port = Arc::new(Mutex::new(first.port));
    let current = Arc::clone(&port);
    let account =
        Fake::start(&tls, move |_| ok(&resources(&[address(*current.lock().unwrap(), true)])));
    let mut service = connected(&tls, &account);

    first.set_down(true);
    *port.lock().unwrap() = second.port;
    service.send(Request::Libraries);
    assert_eq!(next(&mut service), Event::Libraries(vec![]));
    assert_eq!(second.calls_to("/library/sections").len(), 1);
}

#[test]
fn a_connection_that_is_lost_comes_back_by_itself() {
    let tls = Tls::new();
    let server = server(&tls, no_libraries);
    let account = account(&tls, vec![address(server.port, true)]);
    let mut service = connected(&tls, &account);

    server.set_down(true);
    account.set_down(true);
    service.send(Request::Libraries);
    let failed = Event::Failed { request: Request::Libraries, why: Failure::Offline };
    assert_eq!(next(&mut service), failed);

    server.set_down(false);
    assert_eq!(next(&mut service), Event::Connected { server: SERVER.into() });
    service.send(Request::Libraries);
    assert_eq!(next(&mut service), Event::Libraries(vec![]));
}

#[test]
fn a_new_token_is_fetched_when_the_server_wants_one() {
    let tls = Tls::new();
    let renewed = Arc::new(AtomicBool::new(false));
    let server = server(&tls, |call| match call.header("X-Plex-Token") {
        Some("new") => no_libraries(call),
        _ => (401, Vec::new()),
    });
    let (port, now) = (server.port, Arc::clone(&renewed));
    let account = Fake::start(&tls, move |_| {
        let mut servers = resources(&[address(port, true)]);
        if now.load(Ordering::Relaxed) {
            servers[0]["accessToken"] = "new".into();
        }
        ok(&servers)
    });
    let mut service = connected(&tls, &account);

    renewed.store(true, Ordering::Relaxed);
    service.send(Request::Libraries);
    assert_eq!(next(&mut service), Event::Libraries(vec![]));
}

/// Holds answers back until the test lets them go.
#[derive(Clone, Default)]
struct Gate(Arc<AtomicBool>);

impl Gate {
    fn open(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    fn pass(&self) {
        let start = Instant::now();
        while !self.0.load(Ordering::Relaxed) && start.elapsed() < PATIENCE {
            thread::sleep(Duration::from_millis(2));
        }
    }
}

fn wait_until(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < PATIENCE, "never {what}");
        thread::sleep(Duration::from_millis(2));
    }
}

/// The first of two pages.
fn first_page() -> Answer {
    let films: Vec<Value> = (0..300)
        .map(|n| json!({"type": "movie", "ratingKey": n, "title": "Of the first server"}))
        .collect();
    ok(&json!({"MediaContainer": {"totalSize": 600, "Metadata": films}}))
}

#[test]
fn a_list_of_the_server_before_never_goes_on_at_the_new_one() {
    let films = Request::Items { library: "1".into() };
    let path = "/library/sections/1/all";
    for held_back in [first_page(), HANG_UP] {
        let tls = Tls::new();
        let gate = Gate::default();
        let held = gate.clone();
        let old = server(&tls, move |_| {
            held.pass();
            held_back.clone()
        });
        let new = Fake::start(&tls, |call| match call.path() {
            "/identity" => identity("server-2"),
            _ => ok(&json!({"MediaContainer": {"Metadata": [
                {"type": "movie", "ratingKey": "1", "title": "Of the second server"}
            ]}})),
        });
        let mut servers = resources(&[address(old.port, true)]);
        let mut second = resources(&[address(new.port, true)])[0].take();
        second["clientIdentifier"] = "server-2".into();
        servers.as_array_mut().unwrap().push(second);
        let account = Fake::start(&tls, move |_| ok(&servers));
        let mut service = connected(&tls, &account);

        service.send(films.clone());
        wait_until("asked for the films", || !old.calls_to(path).is_empty());
        service.send(Request::Connect { server: "server-2".into() });
        assert_eq!(next(&mut service), Event::Connected { server: "server-2".into() });
        gate.open();
        thread::sleep(Duration::from_millis(200));
        assert_eq!(service.next_event(), None);
        assert!(new.calls_to(path).is_empty());

        service.send(films.clone());
        let Event::Items { items, .. } = next(&mut service) else { panic!("not the films") };
        assert_eq!(items[0].title, "Of the second server");
    }
}

#[test]
fn a_newer_request_replaces_one_that_waits_and_ends_one_between_two_pages() {
    let tls = Tls::new();
    let gate = Gate::default();
    let held = gate.clone();
    let server = server(&tls, move |call| {
        held.pass();
        match call.path() {
            "/library/sections/1/all" => first_page(),
            _ => ok(&json!({"MediaContainer": {}})),
        }
    });
    let account = account(&tls, vec![address(server.port, true)]);
    let mut service = connected(&tls, &account);

    // These two keep both threads busy.
    service.send(Request::Items { library: "1".into() });
    service.send(Request::Shelves { library: "1".into() });
    wait_until("busy", || server.calls().len() == 3);
    service.send(Request::Seasons { series: "8".into() });
    service.send(Request::Seasons { series: "9".into() });
    service.send(Request::Items { library: "2".into() });
    gate.open();

    let mut events: Vec<Event> = (0..3).map(|_| next(&mut service)).collect();
    events.sort_by_key(|event| format!("{event:?}"));
    let expected = [
        Event::Items { library: "2".into(), items: vec![] },
        Event::Seasons { series: "9".into(), seasons: vec![] },
        Event::Shelves { library: "1".into(), shelves: vec![] },
    ];
    assert_eq!(events, expected);
    thread::sleep(Duration::from_millis(100));
    assert_eq!(service.next_event(), None);
    assert_eq!(server.calls_to("/library/sections/1/all").len(), 1);
    assert!(server.calls_to("/library/metadata/8/children").is_empty());
}

#[test]
fn a_list_that_is_asked_for_again_while_it_loads_is_finished() {
    let tls = Tls::new();
    let gate = Gate::default();
    let held = gate.clone();
    let server = server(&tls, move |call| {
        held.pass();
        match call.header("X-Plex-Container-Start") {
            Some("0") => first_page(),
            _ => ok(&json!({"MediaContainer": {"totalSize": 301, "Metadata": [
                {"type": "movie", "ratingKey": "300", "title": "The last one"}
            ]}})),
        }
    });
    let account = account(&tls, vec![address(server.port, true)]);
    let mut service = connected(&tls, &account);
    let (films, path) = (Request::Items { library: "1".into() }, "/library/sections/1/all");

    service.send(films.clone());
    wait_until("asked for the films", || !server.calls_to(path).is_empty());
    service.send(films.clone());
    gate.open();
    let Event::Items { items, .. } = next(&mut service) else { panic!("not the films") };
    assert_eq!(items.len(), 301);
    thread::sleep(Duration::from_millis(100));
    assert_eq!(service.next_event(), None);
    assert_eq!(server.calls_to(path).len(), 2, "one for each page");

    service.send(films);
    assert!(matches!(next(&mut service), Event::Items { .. }), "later it is loaded anew");
    assert_eq!(server.calls_to(path).len(), 4);
}

#[test]
fn an_outage_of_the_account_during_a_search_ends_with_a_connection() {
    let tls = Tls::new();
    let server = server(&tls, no_libraries);
    let port = server.port;
    let outage = Arc::new(AtomicBool::new(false));
    let now = Arc::clone(&outage);
    let account = Fake::start(&tls, move |_| {
        if now.load(Ordering::Relaxed) {
            (503, Vec::new())
        } else {
            ok(&resources(&[address(port, true)]))
        }
    });
    let mut service = connected(&tls, &account);

    outage.store(true, Ordering::Relaxed);
    server.set_down(true);
    service.send(Request::Libraries);
    let failed = Event::Failed { request: Request::Libraries, why: Failure::Unexpected };
    assert_eq!(next(&mut service), failed);
    server.set_down(false);
    assert_eq!(next(&mut service), Event::Connected { server: SERVER.into() });
}

#[test]
fn a_list_that_breaks_off_fails_and_then_a_connection_is_reported() {
    let tls = Tls::new();
    let server = server(&tls, |_| HANG_UP);
    let account = account(&tls, vec![address(server.port, true)]);
    let mut service = connected(&tls, &account);

    service.send(Request::Libraries);
    let failed = Event::Failed { request: Request::Libraries, why: Failure::Offline };
    assert_eq!(next(&mut service), failed);
    assert_eq!(next(&mut service), Event::Connected { server: SERVER.into() });
}

#[test]
fn a_server_that_refuses_every_token_doesnt_bother_the_account() {
    let tls = Tls::new();
    let server = server(&tls, |_| (401, Vec::new()));
    let account = account(&tls, vec![address(server.port, true)]);
    let mut service = connected(&tls, &account);

    let id = PictureId { path: "/a".into(), width: 16, height: 16 };
    service.send(Request::Pictures(vec![id]));
    for _ in 0..5 {
        service.send(Request::Libraries);
        let failed = Event::Failed { request: Request::Libraries, why: Failure::Unexpected };
        assert_eq!(next(&mut service), failed);
    }
    wait_until("asked for the picture again", || server.calls_to("/photo/:/transcode").len() > 4);
    assert_eq!(service.next_event(), None);
    // Once to connect, once for a new token.
    assert_eq!(account.calls().len(), 2);
}

#[test]
fn dropping_the_service_ends_its_threads_during_a_call() {
    let tls = Tls::new();
    let server = server(&tls, |_| {
        thread::sleep(Duration::from_secs(5));
        missing()
    });
    let account = account(&tls, vec![address(server.port, true)]);
    let backend = backend(&tls, &account);
    // The threads share the HTTPS client, and only the client holds this.
    let in_use = Arc::downgrade(&backend.http.resolver);
    let mut service = Service::with_backend(linked(), backend);
    connect(&mut service);
    service.send(Request::Libraries);
    while server.calls_to("/library/sections").is_empty() {
        thread::sleep(Duration::from_millis(5));
    }

    let start = Instant::now();
    drop(service);
    assert!(start.elapsed() < Duration::from_millis(100));
    while in_use.strong_count() > 0 {
        assert!(start.elapsed() < Duration::from_secs(2), "the threads are still there");
        thread::sleep(Duration::from_millis(5));
    }
}
