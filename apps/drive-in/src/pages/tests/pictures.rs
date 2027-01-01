//! The main states of all pages, compared with the pictures in `tests/pages`.

use std::path::Path;
#[cfg(not(feature = "video-playback"))]
use std::time::Duration;

use nac_app::{Touch, WindowApp};
use nac_draw::assert_picture;

use super::{Unit, linked, server};
use crate::plex::{Event, Failure, Item, Request, Shelf};

fn check(unit: &Unit, name: &str) {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/pages");
    assert_picture(&unit.picture(), folder.join(name));
}

const LIBRARY_TAB: (i32, i32) = (518, 25);

fn library(answer: impl Fn(&Request) -> Vec<Event>) -> Unit {
    let mut unit = Unit::at_home();
    unit.tap(35, 100);
    unit.settle_with(&answer);
    unit.tap(LIBRARY_TAB.0, LIBRARY_TAB.1);
    unit.settle_with(answer);
    unit
}

#[test]
fn link() {
    let mut unit = Unit::new();
    unit.step();
    check(&unit, "link-loading");
    unit.settle();
    check(&unit, "link");
    unit.event(Event::CodeExpired);
    unit.take_in();
    check(&unit, "link-expired");
}

#[test]
fn link_offline() {
    let mut unit = Unit::new();
    unit.step();
    unit.fail(Request::NewCode, Failure::Offline);
    check(&unit, "link-offline");
}

#[test]
fn servers_and_libraries() {
    let mut unit = Unit::new();
    unit.settle();
    unit.event(Event::Linked);
    unit.settle();
    check(&unit, "servers");
    unit.tap(300, 100);
    unit.settle_with(|request| match request {
        Request::Libraries => vec![Event::Libraries(server::libraries(6))],
        other => server::answer(other),
    });
    check(&unit, "pins-none");
    unit.tap(724, 100);
    unit.tap(724, 172);
    unit.drag((300, 300), (300, 260));
    check(&unit, "pins");
}

#[test]
fn no_server() {
    let mut unit = Unit::new();
    unit.settle();
    unit.event(Event::Linked);
    unit.settle_with(|_| vec![Event::Servers(Vec::new())]);
    check(&unit, "servers-empty");
}

#[test]
fn recommended() {
    let mut unit = Unit::at_home();
    check(&unit, "recommended");
    unit.drag((600, 150), (400, 150));
    unit.drag((600, 300), (600, 220));
    unit.settle();
    check(&unit, "recommended-scrolled");
}

#[test]
fn all_covers() {
    let mut unit = library(server::answer);
    check(&unit, "library");
    unit.tap(771, 150);
    check(&unit, "library-letters");
    unit.tap(696, 160);
    unit.settle();
    check(&unit, "library-end");
}

#[test]
fn covers_that_are_not_there() {
    let unit = library(|request| match request {
        Request::Items { library } => {
            let mut items = server::series();
            items[3].picture = None;
            items[4].picture = Some("missing".into());
            vec![Event::Items { library: library.clone(), items }]
        }
        Request::Pictures(ids) => ids.iter().skip(3).cloned().map(server::picture).collect(),
        other => server::answer(other),
    });
    check(&unit, "library-placeholders");
}

#[test]
fn library_without_server_or_content() {
    let mut unit = Unit::at_home();
    unit.tap(LIBRARY_TAB.0, LIBRARY_TAB.1);
    unit.step();
    check(&unit, "library-loading");
    let request = Request::Items { library: "films".into() };
    unit.fail(request, Failure::ServerUnreachable);
    check(&unit, "library-unreachable");
    unit.event(Event::Items { library: "films".into(), items: Vec::new() });
    unit.take_in();
    check(&unit, "library-empty");
}

#[test]
fn series() {
    let mut unit = Unit::at_home();
    unit.tap(130, 150);
    unit.settle();
    check(&unit, "series");
    unit.tap(500, 200);
    #[cfg(not(feature = "video-playback"))]
    {
        check(&unit, "notice");
        unit.steps(Duration::from_secs(3));
    }
    #[cfg(feature = "video-playback")]
    {
        assert_eq!(
            unit.app.playback.screen(),
            Some(crate::pages::playback::PlaybackScreen::Error {
                error: crate::player::state::PlaybackError::Connection,
            })
        );
        unit.tap(36, 36);
        assert!(!unit.app.playback.is_active());
    }
    unit.tap(100, 100);
    unit.step();
    check(&unit, "series-loading");
}

#[test]
fn a_single_season() {
    let mut unit = Unit::with(linked(&["series"]));
    unit.settle_with(|request| match request {
        Request::Shelves { library } => {
            let title = "Amber Relay – Season 1".into();
            let season = Item { title, ..server::seasons().remove(1) };
            let shelf = Shelf { title: "Recently added".into(), items: vec![season] };
            vec![Event::Shelves { library: library.clone(), shelves: vec![shelf] }]
        }
        other => server::answer(other),
    });
    unit.tap(130, 150);
    unit.settle();
    check(&unit, "single-season");
}

#[test]
fn what_does_not_fit_is_shortened() {
    let mut unit = Unit::with(linked(&["films", "series"]));
    let title = "The Extraordinarily Long and Winding Title of a Series that Never Ends";
    unit.settle_with(|request| match request {
        Request::Shelves { library } => {
            let mut item: Item = server::series().remove(0);
            item.title = title.into();
            let shelf = Shelf { title: title.repeat(2), items: vec![item] };
            vec![Event::Shelves { library: library.clone(), shelves: vec![shelf] }]
        }
        other => server::answer(other),
    });
    unit.tap(130, 150);
    unit.settle();
    check(&unit, "series-long-title");
    // Held in the middle of a drag: nothing on the page depends on the finger being lifted.
    unit.app.touch(Touch::Down { x: 500, y: 300 });
    unit.app.touch(Touch::Move { x: 500, y: 270 });
    unit.settle();
    check(&unit, "series-scrolled");
}

#[test]
fn player_screens() {
    use crate::pages::playback::{PlaybackInfo, PlaybackScreen, TopStatus};
    use crate::pages::playback_draw;
    use crate::player::state::PlaybackError;
    use nac_draw::{Color, Picture, Shape};

    let info = PlaybackInfo {
        title: "Amber Relay".into(),
        subtitle: Some("S2 E2 · The Last Frequency".into()),
        duration_ms: 46 * 60 * 1_000,
    };
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/pages");

    let on_top = |status| PlaybackScreen::OnTop {
        status,
        frame: 0,
        pos_ms: 18 * 60 * 1_000 + 24 * 1_000,
        duration_ms: info.duration_ms,
    };
    let cases: [(&str, PlaybackScreen, bool); 12] = [
        (
            "player-controls",
            PlaybackScreen::Controls {
                paused: false,
                loading: false,
                frame: 0,
                pos_ms: 18 * 60 * 1_000 + 24 * 1_000,
                duration_ms: info.duration_ms,
                moving: false,
            },
            true,
        ),
        (
            "player-paused",
            PlaybackScreen::Controls {
                paused: true,
                loading: false,
                frame: 0,
                pos_ms: 18 * 60 * 1_000 + 24 * 1_000,
                duration_ms: info.duration_ms,
                moving: false,
            },
            true,
        ),
        (
            "player-moving",
            PlaybackScreen::Controls {
                paused: false,
                loading: false,
                frame: 0,
                pos_ms: 18 * 60 * 1_000 + 24 * 1_000,
                duration_ms: info.duration_ms,
                moving: true,
            },
            true,
        ),
        ("player-on-top-playing", on_top(TopStatus::Playing), false),
        ("player-on-top-paused", on_top(TopStatus::Paused), false),
        ("player-on-top-loading", on_top(TopStatus::Loading), false),
        (
            "player-on-top-phone-call",
            PlaybackScreen::PhoneCall {
                pos_ms: 18 * 60 * 1_000 + 24 * 1_000,
                duration_ms: info.duration_ms,
                on_black: true,
            },
            false,
        ),
        ("player-loading", PlaybackScreen::Loading { frame: 0 }, false),
        ("player-buffering", PlaybackScreen::Buffering { frame: 2 }, true),
        (
            "player-phone-call",
            PlaybackScreen::PhoneCall {
                pos_ms: 18 * 60 * 1_000 + 24 * 1_000,
                duration_ms: info.duration_ms,
                on_black: false,
            },
            true,
        ),
        (
            "player-resume",
            PlaybackScreen::Resume {
                pos_ms: 18 * 60 * 1_000 + 24 * 1_000,
                duration_ms: info.duration_ms,
                on_black: false,
            },
            true,
        ),
        ("player-error", PlaybackScreen::Error { error: PlaybackError::Connection }, false),
    ];

    for (name, screen, with_backdrop) in cases {
        let mut pic = Picture::new();
        pic.record(800, 424, |canvas| {
            if with_backdrop {
                // Synthetic warm-sunset video backdrop so fade/veil overlays are visually verifiable.
                canvas
                    .fill(Shape::rectangle((0.0, 0.0), (800.0, 424.0), 0.0), Color::rgb(0x3a2638));
                canvas.fill(
                    Shape::rectangle((0.0, 140.0), (800.0, 140.0), 0.0),
                    Color::rgb(0x9a5448),
                );
                canvas.fill(Shape::circle((400.0, 150.0), 75.0), Color::rgb(0xd8a866));
            }
            playback_draw::draw(canvas, &info, &screen);
        });
        assert_picture(&pic, folder.join(name));
    }
}
