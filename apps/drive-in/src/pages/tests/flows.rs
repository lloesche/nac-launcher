//! From page to page, and what is asked for on the way.

use std::time::Duration;

use nac_app::{Touch, Window, WindowAction, WindowApp};

use super::super::{Backend, Page};
use super::{Unit, linked, server};
use crate::plex::{Event, Failure, Item, ItemKind, PictureId, Request, Saved, Shelf};

fn items(library: &str) -> Request {
    Request::Items { library: library.into() }
}

fn shelves(library: &str) -> Request {
    Request::Shelves { library: library.into() }
}

fn connect(server: &str) -> Request {
    Request::Connect { server: server.into() }
}

/// The paths of the pictures that were asked for last.
fn pictures(sent: &[Request]) -> Vec<String> {
    let ids = sent.iter().rev().find_map(|request| match request {
        Request::Pictures(ids) => Some(ids),
        _ => None,
    });
    let path = |id: &PictureId| id.path.clone();
    ids.expect("pictures were asked for").iter().map(path).collect()
}

fn numbers(range: std::ops::Range<usize>) -> Vec<String> {
    range.map(|number| number.to_string()).collect()
}

/// On the tab with 5000 films, without any picture yet.
fn many_films() -> Unit {
    let mut unit = Unit::at_home();
    unit.tap(518, 25);
    unit.step();
    unit.event(Event::Items { library: "films".into(), items: server::films(5000) });
    unit.sent();
    unit.step();
    unit
}

#[test]
fn from_the_code_to_the_shelves() {
    let mut unit = Unit::new();
    unit.settle();
    assert!(matches!(unit.app.top, Page::Link(_)));
    unit.event(Event::Linked);
    unit.settle();
    assert!(matches!(unit.app.top, Page::Servers(_)));

    unit.tap(300, 240);
    assert!(matches!(unit.app.top, Page::Servers(_)), "this one is offline");
    unit.tap(300, 170);
    unit.step();
    assert!(matches!(unit.app.top, Page::Pins(_)));
    assert_eq!(unit.sent(), [connect("studio")], "the libraries have to wait for the connection");
    unit.event(Event::Connected { server: "studio".into() });
    unit.settle();

    unit.tap(690, 390);
    assert!(matches!(unit.app.top, Page::Pins(_)), "nothing is pinned yet");
    unit.tap(724, 170);
    unit.tap(724, 100);
    unit.tap(628, 100);
    unit.tap(690, 390);
    assert!(matches!(unit.app.top, Page::Home(_)));
    unit.step();
    assert_eq!(unit.sent(), [shelves("series")], "the libraries are known already");
    let stored = unit.app.store.get();
    assert_eq!(stored.pinned, ["series"]);
    assert_eq!(stored.server.as_ref().unwrap().id, "studio");
    assert!(stored.account_token.is_some());
}

#[test]
fn a_single_server_is_not_a_choice() {
    let mut unit = Unit::with(Saved { server: None, ..linked(&[]) });
    unit.step();
    assert_eq!(unit.sent(), [Request::Servers]);
    unit.event(Event::Servers(vec![server::server("attic", "Attic", true, true)]));
    unit.step();
    assert!(matches!(unit.app.top, Page::Pins(_)));
    assert_eq!(unit.sent(), [connect("attic")]);
    assert_eq!(unit.app.back(), WindowAction::Close);
}

#[test]
fn a_known_unit_starts_on_the_main_page() {
    let mut unit = Unit::with(linked(&["series"]));
    unit.step();
    assert_eq!(unit.sent(), [connect("living-room")]);
    unit.event(Event::Connected { server: "living-room".into() });
    unit.step();
    assert_eq!(unit.sent(), [Request::Libraries]);
    unit.event(Event::Libraries(server::libraries(2)));
    unit.step();
    assert_eq!(unit.sent(), [shelves("series")]);
}

#[test]
fn an_expired_code_is_renewed_by_the_button_or_the_next_opening() {
    let mut unit = Unit::new();
    unit.settle();
    unit.event(Event::CodeExpired);
    unit.take_in();
    unit.steps(Duration::from_secs(30));
    assert_eq!(unit.sent(), []);
    unit.tap(400, 305);
    unit.step();
    assert_eq!(unit.sent(), [Request::NewCode]);

    unit.settle();
    unit.window = Window::Closed;
    unit.step();
    unit.event(Event::CodeExpired);
    unit.step();
    assert_eq!(unit.sent(), [], "nobody would see it");
    unit.window = Window::Open;
    unit.step();
    assert_eq!(unit.sent(), [Request::NewCode]);
}

#[test]
fn back_leads_one_page_back_and_closes_the_window_at_last() {
    let mut unit = Unit::at_home();
    unit.tap(35, 333);
    assert!(matches!(unit.app.top, Page::Servers(_)));
    unit.settle();
    unit.tap(300, 100);
    assert!(matches!(unit.app.top, Page::Pins(_)));
    assert_eq!(unit.app.back(), WindowAction::Keep);
    assert!(matches!(unit.app.top, Page::Servers(_)));
    assert_eq!(unit.app.back(), WindowAction::Keep);
    assert!(matches!(unit.app.top, Page::Home(_)));
    unit.tap(130, 150);
    assert!(matches!(unit.app.top, Page::Series(_)));
    assert_eq!(unit.app.back(), WindowAction::Keep);
    assert_eq!(unit.app.back(), WindowAction::Close);
    unit.window = Window::Closed;
    unit.step();
    unit.window = Window::Open;
    assert_eq!(unit.step(), WindowAction::Keep);
    assert!(matches!(unit.app.top, Page::Home(_)));
}

#[test]
fn the_arrow_leads_back_and_from_the_first_page_to_the_launcher() {
    let mut unit = Unit::at_home();
    unit.tap(35, 333);
    unit.settle();
    unit.tap(300, 100);
    unit.tap(71, 65);
    assert!(matches!(unit.app.top, Page::Servers(_)));
    unit.tap(10, 10);
    assert!(matches!(unit.app.top, Page::Home(_)));
    unit.tap(130, 150);
    unit.settle();
    unit.tap(35, 30);
    assert!(matches!(unit.app.top, Page::Home(_)));
    assert_eq!(unit.step(), WindowAction::Keep);

    for saved in [Saved::default(), linked(&[])] {
        let mut unit = Unit::with(saved);
        unit.settle();
        assert_eq!(unit.step(), WindowAction::Keep);
        unit.tap(35, 30);
        assert_eq!(unit.step(), WindowAction::Close);
        assert_eq!(unit.step(), WindowAction::Keep, "only once");
    }
}

#[test]
fn all_apps_closes_the_window_from_the_main_page() {
    let mut unit = Unit::at_home();
    unit.tap(35, 30);
    assert_eq!(unit.step(), WindowAction::Keep, "a library, not an arrow");
    unit.tap(35, 269);
    assert_eq!(unit.step(), WindowAction::Close);
    unit.window = Window::Closed;
    unit.step();
    unit.window = Window::Open;
    assert_eq!(unit.step(), WindowAction::Keep);
    assert!(matches!(unit.app.top, Page::Home(_)));
}

#[test]
fn another_server_takes_the_place_of_the_old_one_once_libraries_are_pinned() {
    let mut unit = Unit::at_home();
    unit.tap(35, 333);
    unit.settle();
    unit.tap(300, 170);
    unit.step();
    assert_eq!(unit.sent(), [connect("studio")]);
    // The answer of the server before this one, too late.
    unit.event(Event::Libraries(server::libraries(6)));
    unit.take_in();
    assert_eq!(unit.sent(), []);

    unit.event(Event::Connected { server: "studio".into() });
    unit.step();
    assert_eq!(unit.sent(), [Request::Libraries]);
    unit.event(Event::Libraries(server::libraries(2)));
    unit.step();
    unit.tap(690, 390);
    assert!(matches!(unit.app.top, Page::Pins(_)), "those of the other server don't count");
    unit.tap(724, 170);
    unit.step();
    assert!(*unit.app.store.get() == linked(&["films", "series"]), "not done yet");
    unit.tap(690, 390);
    unit.step();
    let stored = unit.app.store.get();
    assert_eq!(stored.server.as_ref().unwrap().id, "studio");
    assert_eq!(stored.pinned, ["series"]);
    assert_eq!(unit.app.back(), WindowAction::Close, "the old main page is gone");
}

#[test]
fn a_server_chosen_by_mistake_changes_nothing() {
    let mut unit = Unit::at_home();
    unit.tap(35, 333);
    unit.settle();
    unit.tap(300, 170);
    unit.step();
    unit.fail(connect("studio"), Failure::ServerUnreachable);
    unit.sent();
    unit.app.back();
    unit.app.back();
    assert!(matches!(unit.app.top, Page::Home(_)));
    unit.step();
    assert_eq!(unit.sent(), [connect("living-room")], "at once, without the pause of the other");
    unit.event(Event::Connected { server: "studio".into() });
    unit.step();
    assert_eq!(unit.sent(), [], "too late");
    unit.event(Event::Connected { server: "living-room".into() });
    unit.settle();
    assert!(*unit.app.store.get() == linked(&["films", "series"]));
    assert!(unit.app.pictures.count() > 0);
}

#[test]
fn a_server_chosen_by_mistake_changes_nothing_even_if_it_is_reached() {
    let old = linked(&["films", "series"]);
    let mut unit = Unit::at_home();
    unit.tap(35, 333);
    unit.settle();
    unit.tap(300, 170);
    unit.step();
    unit.event(Event::Connected { server: "studio".into() });
    unit.step();
    assert!(*unit.app.store.get() == old);
    unit.app.back();
    // None of these is pinned, but they aren't those of the main page.
    unit.event(Event::Libraries(Vec::new()));
    unit.step();
    assert!(matches!(unit.app.top, Page::Servers(_)));
    unit.app.back();
    assert!(matches!(unit.app.top, Page::Home(_)));
    unit.sent();
    unit.step();
    assert_eq!(unit.sent(), [connect("living-room")]);
    unit.event(Event::Connected { server: "living-room".into() });
    unit.settle();
    assert!(*unit.app.store.get() == old);
    unit.tap(35, 100);
    unit.step();
    assert_eq!(unit.sent(), [shelves("series")], "both libraries are still there");
}

#[test]
fn pinned_libraries_that_are_gone_are_chosen_anew() {
    let mut unit = Unit::with(linked(&["gone"]));
    unit.settle();
    assert!(matches!(unit.app.top, Page::Pins(_)));
    unit.tap(690, 390);
    assert!(matches!(unit.app.top, Page::Pins(_)), "nothing that can be seen is pinned");
    assert_eq!(unit.app.back(), WindowAction::Keep);
    unit.settle();
    assert!(matches!(unit.app.top, Page::Servers(_)), "another server may have some");
}

#[test]
fn an_unlinked_unit_asks_for_a_new_code() {
    let mut unit = Unit::at_home();
    unit.tap(130, 150);
    unit.event(Event::Unlinked);
    unit.step();
    assert!(matches!(unit.app.top, Page::Link(_)));
    assert_eq!(unit.sent().last(), Some(&Request::NewCode));
    unit.settle();
    unit.event(Event::Linked);
    unit.settle();
    assert!(matches!(unit.app.top, Page::Servers(_)), "it may be another account");
    unit.tap(300, 100);
    unit.step();
    assert_eq!(unit.sent(), [connect("living-room")]);
    unit.event(Event::Connected { server: "living-room".into() });
    unit.settle();
    unit.tap(690, 390);
    assert_eq!(unit.app.backend.saved().pinned, ["films", "series"], "the same server as before");
    unit.settle();
    assert!(unit.app.pictures.count() > 0, "those that were there before were asked for anew");
}

#[test]
fn a_failed_page_tries_again_by_itself_and_by_the_button() {
    let mut unit = Unit::at_home();
    unit.tap(518, 25);
    unit.step();
    unit.fail(items("films"), Failure::ServerUnreachable);
    unit.sent();
    unit.steps(Duration::from_secs(9));
    assert_eq!(unit.sent(), []);
    unit.steps(Duration::from_secs(2));
    assert_eq!(unit.sent(), [items("films")]);
    unit.fail(items("films"), Failure::Offline);
    unit.tap(436, 330);
    unit.step();
    assert_eq!(unit.sent(), [items("films")]);
}

#[test]
fn a_server_that_is_found_later_is_asked_at_once() {
    let mut unit = Unit::with(linked(&["films"]));
    unit.step();
    unit.fail(connect("living-room"), Failure::Offline);
    unit.sent();
    unit.event(Event::Connected { server: "living-room".into() });
    unit.step();
    assert_eq!(unit.sent(), [Request::Libraries]);

    unit.fail(Request::Libraries, Failure::ServerUnreachable);
    unit.event(Event::Connected { server: "living-room".into() });
    unit.step();
    assert_eq!(unit.sent(), [Request::Libraries]);
    assert!(matches!(unit.app.top, Page::Home(_)));
}

#[test]
fn an_answer_that_never_comes_counts_as_a_failure() {
    let mut unit = Unit::with(linked(&["films"]));
    unit.steps(Duration::from_secs(119));
    assert_eq!(unit.sent(), [connect("living-room")]);
    unit.steps(Duration::from_secs(12));
    assert_eq!(unit.sent(), [connect("living-room")]);
}

#[test]
fn a_failure_that_concerns_nobody_any_more_is_ignored() {
    let mut unit = Unit::at_home();
    unit.fail(items("films"), Failure::Offline);
    unit.steps(Duration::from_secs(20));
    assert_eq!(unit.sent(), []);
}

#[test]
fn answers_for_pages_that_are_gone_are_dropped() {
    let mut unit = Unit::at_home();
    unit.tap(130, 150);
    unit.step();
    assert_eq!(unit.app.back(), WindowAction::Keep);
    let before = unit.picture();
    let late = [
        Event::Seasons { series: "Amber Relay".into(), seasons: server::seasons() },
        Event::Episodes { season: "season 2".into(), episodes: server::episodes() },
        Event::Code { code: "H7K4".into() },
        Event::CodeExpired,
        Event::Linked,
        Event::Servers(vec![server::server("attic", "Attic", true, true)]),
        Event::Connected { server: "attic".into() },
        Event::Items { library: "gone".into(), items: server::films(5) },
        Event::Shelves { library: "gone".into(), shelves: Vec::new() },
    ];
    late.into_iter().for_each(|event| unit.event(event));
    unit.settle();
    assert!(unit.picture() == before);
}

#[test]
fn episodes_of_the_season_before_come_too_late() {
    let mut unit = Unit::at_home();
    unit.tap(130, 150);
    unit.settle();
    unit.tap(100, 100);
    unit.tap(100, 170);
    unit.step();
    assert_eq!(unit.sent().last(), Some(&Request::Episodes { season: "season 1".into() }));
    let loading = unit.picture();
    unit.event(Event::Episodes { season: "season 0".into(), episodes: server::episodes() });
    unit.take_in();
    assert!(unit.picture() == loading);
}

#[test]
fn a_library_that_was_left_too_early_is_asked_for_again() {
    let mut unit = Unit::at_home();
    unit.tap(518, 25);
    unit.step();
    unit.tap(35, 100);
    unit.step();
    unit.tap(35, 35);
    unit.step();
    let sent = unit.sent();
    let asked: Vec<_> = sent.iter().filter(|r| matches!(r, Request::Items { .. })).collect();
    assert_eq!(asked, [&items("films"), &items("series"), &items("films")]);
}

#[test]
fn a_single_season_opens_without_its_series() {
    let mut unit = Unit::with(linked(&["series"]));
    let title = "Amber Relay – Season 1".into();
    let season = Item { title, ..server::seasons().remove(1) };
    assert_eq!(season.kind, ItemKind::Season);
    unit.settle_with(|request| match request {
        Request::Shelves { library } => {
            let shelf = Shelf { title: "New".into(), items: vec![season.clone()] };
            vec![Event::Shelves { library: library.clone(), shelves: vec![shelf] }]
        }
        other => server::answer(other),
    });
    unit.tap(130, 150);
    unit.step();
    assert_eq!(unit.sent(), [Request::Episodes { season: "season 1".into() }]);
}

#[cfg(not(feature = "video-playback"))]
#[test]
fn a_film_only_says_that_it_cannot_be_played() {
    let mut unit = many_films();
    let before = unit.picture();
    unit.tap(130, 120);
    assert!(unit.picture() != before);
    assert!(matches!(unit.app.top, Page::Home(_)));
    unit.steps(Duration::from_secs(3));
    assert!(unit.picture() == before);
}

#[cfg(feature = "video-playback")]
#[test]
fn a_film_without_a_route_opens_connection_error() {
    let mut unit = many_films();
    unit.tap(130, 120);
    assert_eq!(
        unit.app.playback.screen(),
        Some(super::super::playback::PlaybackScreen::Error {
            error: crate::player::state::PlaybackError::Connection,
        })
    );
    unit.tap(36, 36);
    assert!(!unit.app.playback.is_active());
}

#[test]
fn asks_for_the_visible_covers_first_and_then_for_the_next_page() {
    let mut unit = many_films();
    assert_eq!(pictures(&unit.sent()), numbers(0..36), "three rows are seen, the third in part");
    unit.steps(Duration::from_secs(1));
    assert_eq!(unit.sent(), [], "nothing new without a change");
    unit.drag((400, 400), (400, 218));
    assert_eq!(pictures(&unit.sent()), numbers(6..42));
}

#[test]
fn shelves_ask_for_what_is_seen_and_what_is_to_the_right_of_it() {
    let mut unit = Unit::with(linked(&["films"]));
    let shelf = |first: usize| {
        let items = server::films(100)[first..first + 40].to_vec();
        Shelf { title: "Films".into(), items }
    };
    let three = [shelf(0), shelf(40), shelf(60)];
    unit.settle_with(|request| match request {
        Request::Shelves { library } => {
            vec![Event::Shelves { library: library.clone(), shelves: three.to_vec() }]
        }
        Request::Pictures(_) => Vec::new(),
        other => server::answer(other),
    });
    unit.drag((600, 150), (600 - 111, 150));
    let asked = pictures(&unit.sent());
    assert_eq!(asked[..8], numbers(0..8)[..]);
    assert_eq!(asked[8..15], numbers(40..47)[..]);
    // The upper edge of the third shelf can be seen, too.
    assert_eq!(asked[15..22], numbers(60..67)[..]);
    assert_eq!(asked[22..30], numbers(8..16)[..]);
}

#[test]
fn far_away_covers_are_dropped() {
    let mut unit = many_films();
    for page in 0..20 {
        unit.settle();
        assert!(unit.app.pictures.count() <= 3 * 24, "{}", unit.app.pictures.count());
        unit.drag((400, 410), (400, 60));
        assert!(page == 0 || unit.app.pictures.count() > 0);
    }
}

#[test]
fn a_letter_scrolls_to_its_first_title() {
    let mut unit = many_films();
    unit.tap(771, 150);
    unit.tap(696, 340);
    unit.sent();
    unit.step();
    // K is the eleventh letter; its first film is in a row that begins a little before.
    let first = server::films(5000).iter().position(|film| film.letter == 'K').unwrap();
    assert_eq!(pictures(&unit.sent())[0], (first / 6 * 6).to_string());
}

#[test]
fn the_last_row_is_the_end() {
    let mut unit = many_films();
    unit.tap(771, 420);
    unit.tap(696, 410);
    for _ in 0..20 {
        unit.drag((400, 410), (400, 60));
    }
    unit.step();
    assert_eq!(pictures(&unit.sent()).last().unwrap(), "4999");
    unit.sent();
    unit.drag((400, 410), (400, 60));
    assert_eq!(unit.sent(), []);
}

#[test]
fn a_fast_finger_lets_the_covers_glide_until_the_next_touch() {
    let mut unit = many_films();
    unit.app.touch(Touch::Down { x: 400, y: 400 });
    for y in [360, 320, 280] {
        unit.app.touch(Touch::Move { x: 400, y });
        unit.step();
    }
    unit.app.touch(Touch::Up { x: 400, y: 280 });
    let lifted = unit.picture();
    unit.step();
    assert!(unit.picture() != lifted);
    unit.tap(400, 200);
    let stopped = unit.picture();
    unit.step();
    assert!(unit.picture() == stopped, "stopped, and the tap opened nothing");
}

#[test]
fn covers_are_asked_for_while_the_list_glides() {
    let mut unit = many_films();
    unit.app.touch(Touch::Down { x: 400, y: 400 });
    for y in [300, 200, 100] {
        unit.app.touch(Touch::Move { x: 400, y });
        unit.step();
    }
    unit.app.touch(Touch::Up { x: 400, y: 100 });
    unit.step();
    unit.sent();
    unit.steps(Duration::from_secs(5));
    let asked = pictures(&unit.sent());
    unit.app.view_changed = true;
    unit.step();
    assert_eq!(unit.sent(), [], "the last ones are those that are seen at the end");
    assert_ne!(asked[0], "0");
}

#[test]
fn pictures_are_only_worked_out_after_a_change() {
    let mut unit = Unit::at_home();
    // While it is covered, the pages move on but ask for nothing, so the mark stays.
    unit.window = Window::Covered;
    unit.steps(Duration::from_secs(1));
    assert!(!unit.app.view_changed);
    unit.event(Event::CodeExpired);
    unit.step();
    assert!(unit.app.view_changed);
}

#[test]
fn a_gliding_list_does_not_swallow_taps_beside_it() {
    let mut unit = many_films();
    let glide = |unit: &mut Unit| {
        unit.app.touch(Touch::Down { x: 400, y: 400 });
        for y in [360, 320, 280] {
            unit.app.touch(Touch::Move { x: 400, y });
            unit.step();
        }
        unit.app.touch(Touch::Up { x: 400, y: 280 });
        unit.step();
    };
    let start = unit.picture();
    glide(&mut unit);
    assert!(unit.picture() != start);
    unit.tap(771, 30);
    unit.tap(696, 100);
    unit.step();
    assert!(unit.picture() == start, "the letter A was tapped");
    glide(&mut unit);
    unit.tap(35, 333);
    assert!(matches!(unit.app.top, Page::Servers(_)), "the settings");
}

#[test]
fn a_covered_window_listens_but_does_not_ask() {
    let mut unit = Unit::at_home();
    unit.tap(518, 25);
    unit.window = Window::Covered;
    unit.steps(Duration::from_secs(1));
    assert_eq!(unit.sent(), []);
    unit.window = Window::Open;
    unit.step();
    assert_eq!(unit.sent(), [items("films")]);
    unit.window = Window::Covered;
    unit.event(Event::Items { library: "films".into(), items: server::films(5) });
    unit.steps(Duration::from_secs(1));
    assert_eq!(unit.sent(), []);
    unit.window = Window::Open;
    unit.step();
    assert_eq!(pictures(&unit.sent()), numbers(0..5), "the list has arrived meanwhile");
}

#[test]
fn a_closed_window_does_nothing_and_keeps_no_pictures() {
    let mut unit = many_films();
    unit.settle();
    unit.drag((400, 400), (400, 200));
    unit.window = Window::Closed;
    unit.step();
    assert_eq!(unit.app.pictures.count(), 0);
    assert_eq!(unit.sent().last(), Some(&Request::Pictures(Vec::new())));
    assert!(unit.line.borrow().rests, "no search for a server that nobody waits for");
    unit.steps(Duration::from_secs(60));
    assert_eq!(unit.sent(), []);
}

#[test]
fn a_link_made_while_the_window_is_closed_is_kept() {
    let mut unit = Unit::new();
    unit.settle();
    unit.window = Window::Closed;
    unit.step();
    unit.event(Event::Linked);
    unit.step();
    assert!(unit.app.store.get().account_token.is_some());
    assert_eq!(unit.sent(), []);
    unit.window = Window::Open;
    unit.step();
    assert_eq!(unit.sent(), [Request::Servers]);
}

#[test]
fn an_opened_window_shows_what_it_had_and_renews_it() {
    let mut unit = Unit::at_home();
    let before = unit.picture();
    unit.window = Window::Closed;
    unit.step();
    unit.window = Window::Open;
    unit.step();
    let sent = unit.sent();
    assert!(sent.contains(&Request::Libraries) && !pictures(&sent).is_empty());
    sent.iter().flat_map(server::answer).for_each(|event| unit.event(event));
    unit.take_in();
    assert_eq!(unit.sent(), [shelves("films")]);
    assert!(unit.picture() != before, "other images, but no message in their place");
    unit.fail(shelves("films"), Failure::Offline);
    assert!(matches!(unit.app.top, Page::Home(_)));
    assert!(unit.app.pictures.count() > 0);
}

#[test]
fn a_page_full_of_pictures_is_taken_in_at_once_but_a_flood_is_not() {
    let mut unit = many_films();
    let sent = unit.sent();
    sent.iter().flat_map(server::answer).for_each(|event| unit.event(event));
    unit.step();
    assert_eq!(unit.app.pictures.count(), 36);
    (0..1000).for_each(|_| unit.event(Event::CodeExpired));
    unit.step();
    assert!(unit.line.borrow().events.len() > 900);
}
