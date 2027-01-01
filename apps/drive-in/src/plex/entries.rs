//! Reads the entries of the answers. An entry that lacks what we need is left out, and a field of
//! an unusual type counts as missing, so that one bad entry never spoils a list.

use serde_json::Value;

use super::{Item, ItemKind, Library, LibraryKind, Shelf};

/// What wraps every answer of the server.
pub fn container(answer: &Value) -> Option<&Value> {
    answer.get("MediaContainer").filter(|c| c.is_object())
}

pub fn list<'a>(entry: &'a Value, field: &str) -> &'a [Value] {
    entry.get(field).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

pub fn text<'a>(entry: &'a Value, field: &str) -> Option<&'a str> {
    entry.get(field)?.as_str().map(str::trim).filter(|text| !text.is_empty())
}

/// An identifier: some answers have it as a number, others as text.
pub fn name(entry: &Value, field: &str) -> Option<String> {
    match entry.get(field)? {
        Value::Number(number) => Some(number.to_string()),
        _ => text(entry, field).map(str::to_owned),
    }
}

pub fn number(entry: &Value, field: &str) -> Option<u64> {
    match entry.get(field)? {
        Value::String(text) => text.trim().parse().ok(),
        value => value.as_u64(),
    }
}

pub fn flag(entry: &Value, field: &str) -> bool {
    match entry.get(field) {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => text == "1" || text == "true",
        Some(value) => value.as_u64() == Some(1),
        None => false,
    }
}

/// `None` for anything but films and series.
pub fn library(entry: &Value) -> Option<Library> {
    let kind = match text(entry, "type")? {
        "movie" => LibraryKind::Films,
        "show" => LibraryKind::Series,
        _ => return None,
    };
    Some(Library { key: name(entry, "key")?, title: text(entry, "title")?.to_owned(), kind })
}

/// `None` if nothing on the shelf is a film or belongs to a series.
pub fn shelf(entry: &Value) -> Option<Shelf> {
    let title = text(entry, "title")?.to_owned();
    let items: Vec<Item> = list(entry, "Metadata").iter().filter_map(shelved_item).collect();
    (!items.is_empty()).then_some(Shelf { title, items })
}

/// Among others, "Episode 3" and its wide still say little: here an entry has the name and the
/// cover of its series.
fn shelved_item(entry: &Value) -> Option<Item> {
    let mut item = item(entry)?;
    let (series, cover) = match item.kind {
        ItemKind::Film | ItemKind::Series => return Some(item),
        ItemKind::Season => ("parentTitle", "parentThumb"),
        ItemKind::Episode => ("grandparentTitle", "grandparentThumb"),
    };
    if let Some(series) = text(entry, series) {
        item.title = format!("{series} – {}", item.title);
        item.letter = letter(series);
    }
    if let Some(cover) = text(entry, cover) {
        item.picture = Some(cover.to_owned());
    }
    Some(item)
}

pub fn item(entry: &Value) -> Option<Item> {
    let kind = match text(entry, "type")? {
        "movie" => ItemKind::Film,
        "show" => ItemKind::Series,
        "season" => ItemKind::Season,
        "episode" => ItemKind::Episode,
        _ => return None,
    };
    let title = text(entry, "title")?;
    let number_of = |field| number(entry, field).and_then(|n| u32::try_from(n).ok());
    let watched_whole = matches!(kind, ItemKind::Film | ItemKind::Episode);
    let duration = number(entry, "duration").filter(|&ms| ms > 0);

    Some(Item {
        key: name(entry, "ratingKey")?,
        kind,
        title: title.to_owned(),
        letter: letter(text(entry, "titleSort").unwrap_or(title)),
        number: match kind {
            ItemKind::Film => number_of("year"),
            ItemKind::Series => None,
            ItemKind::Season | ItemKind::Episode => number_of("index"),
        },
        seasons: if kind == ItemKind::Series { number_of("childCount") } else { None },
        unwatched: if watched_whole {
            u32::from(number_of("viewCount").unwrap_or(0) == 0)
        } else {
            let all = number_of("leafCount").unwrap_or(0);
            all.saturating_sub(number_of("viewedLeafCount").unwrap_or(0))
        },
        minutes: duration
            .filter(|_| watched_whole)
            .and_then(|ms| u32::try_from(ms.div_ceil(60_000)).ok()),
        duration_ms: duration.filter(|_| watched_whole).unwrap_or(0),
        view_offset_ms: duration
            .filter(|_| watched_whole)
            .and_then(|ms| number(entry, "viewOffset").filter(|&at| at > 0 && at < ms))
            .unwrap_or(0),
        percent: duration.filter(|_| watched_whole).and_then(|ms| {
            let at = number(entry, "viewOffset").filter(|&at| at > 0)?;
            u8::try_from(at.min(ms).saturating_mul(100) / ms).ok()
        }),
        picture: text(entry, "thumb").map(str::to_owned),
    })
}

/// The server sorts letters with accents among the plain ones, so they count as those.
fn letter(title: &str) -> char {
    let Some(first) = title.chars().next().and_then(|c| c.to_uppercase().next()) else {
        return '#';
    };
    match first {
        'À'..='Æ' | 'Ā' | 'Ă' | 'Ą' => 'A',
        'Ç' | 'Ć' | 'Č' => 'C',
        'Ď' | 'Đ' => 'D',
        'È'..='Ë' | 'Ē' | 'Ė' | 'Ę' | 'Ě' => 'E',
        'Ğ' => 'G',
        'Ì'..='Ï' | 'Ī' | 'İ' => 'I',
        'Ł' => 'L',
        'Ñ' | 'Ń' | 'Ň' => 'N',
        'Ò'..='Ö' | 'Ø' | 'Ō' | 'Ő' | 'Œ' => 'O',
        'Ř' => 'R',
        'Ś' | 'Ş' | 'Š' | 'Ș' => 'S',
        'Ţ' | 'Ť' | 'Ț' => 'T',
        'Ù'..='Ü' | 'Ū' | 'Ů' | 'Ű' => 'U',
        'Ý' | 'Ÿ' => 'Y',
        'Ź' | 'Ż' | 'Ž' => 'Z',
        letter if letter.is_alphabetic() => letter,
        _ => '#',
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_film_that_was_begun() {
        let film = item(&json!({
            "type": "movie", "ratingKey": "7", "title": "The Älteste", "titleSort": "Älteste",
            "year": 1999, "duration": 6_000_000, "viewOffset": "1500000", "thumb": "/t/7"
        }))
        .unwrap();
        assert_eq!(film.letter, 'A');
        assert_eq!(film.number, Some(1999));
        assert_eq!(film.minutes, Some(100));
        assert_eq!(film.percent, Some(25));
        assert_eq!(film.unwatched, 1);
        assert_eq!(film.picture.as_deref(), Some("/t/7"));
    }

    #[test]
    fn a_series_counts_what_is_left() {
        let series = item(&json!({
            "type": "show", "ratingKey": 9, "title": "24", "childCount": 3,
            "leafCount": 30, "viewedLeafCount": 12, "duration": 2_700_000
        }))
        .unwrap();
        assert_eq!(series.key, "9");
        assert_eq!(series.letter, '#');
        assert_eq!((series.seasons, series.unwatched, series.minutes), (Some(3), 18, None));
    }

    #[test]
    fn odd_fields_count_as_missing() {
        let episode = item(&json!({
            "type": "episode", "ratingKey": "1", "title": "Pilot", "index": -1,
            "duration": 0, "viewOffset": 50, "viewCount": [], "thumb": {}
        }))
        .unwrap();
        assert_eq!((episode.number, episode.minutes, episode.percent), (None, None, None));
        assert_eq!((episode.unwatched, episode.picture), (1, None));

        for broken in [
            json!(null),
            json!([]),
            json!({"type": "movie", "title": "No key"}),
            json!({"type": "movie", "ratingKey": "1"}),
            json!({"type": "clip", "ratingKey": "1", "title": "Trailer"}),
        ] {
            assert_eq!(item(&broken), None, "{broken}");
        }
    }

    #[test]
    fn a_shelf_names_the_series_of_an_episode() {
        let shelf = shelf(&json!({"title": "Continue Watching", "Metadata": [
            {"type": "episode", "ratingKey": "1", "title": "Pilot", "grandparentTitle": "Lost"},
            {"type": "clip", "ratingKey": "2", "title": "Trailer"}
        ]}))
        .unwrap();
        assert_eq!(shelf.items.len(), 1);
        assert_eq!(shelf.items[0].title, "Lost – Pilot");
        assert_eq!(shelf.items[0].letter, 'L');
    }

    #[test]
    fn only_on_a_shelf_episodes_and_seasons_have_the_cover_of_their_series() {
        let episode = json!({
            "type": "episode", "ratingKey": "1", "title": "Pilot", "thumb": "/still",
            "parentThumb": "/season", "grandparentThumb": "/series"
        });
        let season = json!({
            "type": "season", "ratingKey": "2", "title": "Season 1", "thumb": "/season",
            "parentThumb": "/series"
        });
        for (entry, own) in [(episode, "/still"), (season, "/season")] {
            assert_eq!(shelved_item(&entry).unwrap().picture.as_deref(), Some("/series"));
            assert_eq!(item(&entry).unwrap().picture.as_deref(), Some(own));
        }
    }

    #[test]
    fn without_a_cover_of_the_series_an_entry_keeps_its_own() {
        for kind in ["episode", "season"] {
            let entry = json!({"type": kind, "ratingKey": "1", "title": "One", "thumb": "/own"});
            assert_eq!(shelved_item(&entry).unwrap().picture.as_deref(), Some("/own"));
        }
    }
}
