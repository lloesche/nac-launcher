//! A media server with made-up films and series.

use nac_app::Image;

use crate::plex::{Event, Item, ItemKind, Library, LibraryKind, PictureId, Request, Server, Shelf};

const SERIES: [(&str, u32, u32); 18] = [
    ("Amber Relay", 3, 3),
    ("Black Orbit", 1, 0),
    ("Corsa 74", 4, 7),
    ("Drift Alpine", 2, 12),
    ("Echo Below", 1, 0),
    ("Felix at Six", 6, 1),
    ("Glass Garden Stories", 2, 0),
    ("Highline 9", 1, 4),
    ("Ivory Dunes", 3, 6),
    ("Jetty North", 7, 0),
    ("Kelp Songs", 2, 2),
    ("Last Signal", 1, 128),
    ("Mist over Marrow", 1, 0),
    ("Nine Lanterns", 2, 5),
    ("Paper Harbour", 3, 9),
    ("Quiet Engines", 1, 0),
    ("Tin Meridian", 4, 31),
    ("Yellow Weather", 2, 8),
];

pub fn answer(request: &Request) -> Vec<Event> {
    match request.clone() {
        Request::NewCode => vec![Event::Code { code: "H7K4".into() }],
        Request::Servers => vec![Event::Servers(servers())],
        Request::Connect { server } => vec![Event::Connected { server }],
        Request::Libraries => vec![Event::Libraries(libraries(2))],
        Request::Items { library } => vec![Event::Items { items: series(), library }],
        Request::Shelves { library } => vec![Event::Shelves { shelves: shelves(), library }],
        Request::Seasons { series } => vec![Event::Seasons { seasons: seasons(), series }],
        Request::Episodes { season } => vec![Event::Episodes { episodes: episodes(), season }],
        Request::Pictures(ids) => ids.into_iter().map(picture).collect(),
    }
}

pub fn server(id: &str, name: &str, owned: bool, online: bool) -> Server {
    Server { id: id.into(), name: name.into(), owned, online }
}

pub fn servers() -> Vec<Server> {
    vec![
        server("living-room", "Living room", true, true),
        server("studio", "Studio", false, true),
        server("archive", "Archive", true, false),
    ]
}

pub fn libraries(count: usize) -> Vec<Library> {
    let all = [
        ("films", "Films", LibraryKind::Films),
        ("series", "Series", LibraryKind::Series),
        ("children", "Films for children", LibraryKind::Films),
        ("documentaries", "Documentaries", LibraryKind::Series),
        ("concerts", "Concerts", LibraryKind::Films),
        ("short", "Short films", LibraryKind::Films),
    ];
    let library = |&(key, title, kind): &(&str, &str, _)| Library {
        key: key.into(),
        title: title.into(),
        kind,
    };
    all.iter().take(count).map(library).collect()
}

pub fn series() -> Vec<Item> {
    let item = |&(title, seasons, unwatched): &(&str, u32, u32)| Item {
        key: title.into(),
        kind: ItemKind::Series,
        title: title.into(),
        letter: title.chars().next().unwrap(),
        seasons: Some(seasons),
        unwatched,
        picture: Some(title.into()),
        ..Item::default()
    };
    SERIES.iter().map(item).collect()
}

/// As many films as wanted, evenly spread over the alphabet.
pub fn films(count: usize) -> Vec<Item> {
    let film = |number: usize| {
        let letter = char::from(b'A' + (number * 26 / count) as u8);
        Item {
            key: number.to_string(),
            title: format!("{letter} film {number}"),
            letter,
            number: Some(1950 + number as u32 % 70),
            unwatched: number as u32 % 2,
            picture: Some(number.to_string()),
            ..Item::default()
        }
    };
    (0..count).map(film).collect()
}

fn shelves() -> Vec<Shelf> {
    let started = [40, 64, 15, 54, 80, 48, 33, 71];
    let watching = [0, 4, 8, 2, 11, 7, 10, 3].map(|index| series()[index].clone());
    let watching = watching.into_iter().zip(started);
    let watching = watching.map(|(item, percent)| Item { percent: Some(percent), ..item });
    let shelf = |title: &str, items| Shelf { title: title.into(), items };
    vec![
        shelf("Continue watching", watching.collect()),
        shelf("Recently added", series()[5..].to_vec()),
        shelf("Nothing on this one", Vec::new()),
        shelf("Films for tonight", films(3)),
    ]
}

pub fn seasons() -> Vec<Item> {
    let season = |(number, title, unwatched): (u32, &str, u32)| Item {
        key: format!("season {number}"),
        kind: ItemKind::Season,
        title: title.into(),
        number: Some(number),
        unwatched,
        ..Item::default()
    };
    [(0, "Specials", 2), (1, "Season 1", 0), (2, "Season 2", 5), (3, "Season 3", 6)]
        .map(season)
        .to_vec()
}

pub fn episodes() -> Vec<Item> {
    let episode = |(number, title, minutes, unwatched, percent): (u32, &str, u32, u32, _)| Item {
        key: format!("episode {number}"),
        kind: ItemKind::Episode,
        title: title.into(),
        number: Some(number),
        unwatched,
        minutes: Some(minutes),
        percent,
        picture: Some(format!("still {number}")),
        ..Item::default()
    };
    [
        (1, "White Noise", 43, 0, None),
        (2, "The Last Frequency", 46, 1, Some(40)),
        (3, "Through the Pines and Down the Long Valley", 39, 1, None),
        (4, "Return Channel", 42, 1, None),
        (5, "Carrier", 44, 1, None),
        (6, "Ground Wave", 51, 1, None),
    ]
    .map(episode)
    .to_vec()
}

/// A plain landscape in colours that depend on the path; none for paths that say so.
pub fn picture(id: PictureId) -> Event {
    let seed = id.path.bytes().fold(7u32, |sum, byte| sum.wrapping_mul(31) + u32::from(byte));
    let sky = [90 + (seed % 120) as u8, 60 + (seed / 7 % 110) as u8, 90 + (seed / 49 % 130) as u8];
    let (width, height) = (u32::from(id.width), u32::from(id.height));
    let mut rgb = Vec::new();
    for y in 0..height {
        for x in 0..width {
            let hill = height * 2 / 3 + (x + seed % 50) % 40 / 3;
            rgb.extend(if y > hill { sky.map(|value| value / 3) } else { sky });
        }
    }
    let image = (id.path != "missing").then(|| Image::from_rgb(width, height, &rgb).unwrap());
    Event::Picture { id, image }
}
