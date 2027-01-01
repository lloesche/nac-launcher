//! Loads the lists of films and series.

use serde_json::Value;

use super::api::{Api, Page, Trouble, encoded};
use super::desk::{Desk, ListMiss, ListTask};
use super::entries::{container, item, library, list, number, shelf};
use super::route::Route;
use super::{Event, Item, Request};

/// Entries in one answer: few round trips, and an answer that still fits into little memory.
const PAGE: usize = 300;
/// Nobody scrolls further; it also ends the paging of a server that counts wrong.
const MAX_ENTRIES: usize = 20_000;
const ITEMS_ON_A_SHELF: usize = 20;

/// All that [`item`] and [`shelf`] read, so that the server leaves out the rest, such as the plot.
const FIELDS: &str = "includeFields=type,ratingKey,title,titleSort,year,index,childCount,leafCount,\
    viewedLeafCount,viewCount,viewOffset,duration,thumb,parentTitle,parentThumb,\
    grandparentTitle,grandparentThumb,hubIdentifier&excludeElements=Media,Part,Image,Actor,\
    Collection,Country,Director,Genre,Guid,Label,Mood,Producer,Rating,Role,Similar,Style,Writer";

pub fn run(api: &Api, desk: &Desk) {
    while let Some(task) = desk.list_task() {
        let result = load(api, desk, &task);
        desk.list_done(task, result);
    }
}

/// A connection that breaks is found again once, in case the unit has changed networks.
fn load(api: &Api, desk: &Desk, task: &ListTask) -> Result<Event, ListMiss> {
    let mut tries = 0;
    loop {
        let route = desk.route(task)?;
        tries += 1;
        let trouble = match fetch(api, &route, &task.request, &|| desk.is_wanted(task)) {
            Ok(event) => return Ok(event),
            Err(trouble) => trouble,
        };
        let miss = match trouble {
            Trouble::Stopped => return Err(ListMiss::Unwanted),
            Trouble::Status(_) | Trouble::Garbled => {
                return Err(ListMiss::BadAnswer(trouble.into()));
            }
            Trouble::Lost => ListMiss::NoConnection(trouble.into()),
            Trouble::Denied => ListMiss::BadAnswer(trouble.into()),
        };
        let last = tries == 2;
        if !desk.lost(&route, trouble, last) || last {
            return Err(miss);
        }
    }
}

/// Stops between two calls when the list `is_wanted` no longer.
fn fetch(
    api: &Api,
    route: &Route,
    request: &Request,
    is_wanted: &dyn Fn() -> bool,
) -> Result<Event, Trouble> {
    let all = |path: &str| all(api, route, path, is_wanted);
    let children =
        |parent: &str| all(&format!("/library/metadata/{}/children?{FIELDS}", encoded(parent)));
    Ok(match request {
        Request::Libraries => {
            let answer = api.list(route, "/library/sections", None)?;
            let libraries = list(opened(&answer)?, "Directory").iter().filter_map(library);
            Event::Libraries(libraries.collect())
        }
        Request::Items { library } => {
            let path =
                format!("/library/sections/{}/all?sort=titleSort&{FIELDS}", encoded(library));
            Event::Items { library: library.clone(), items: all(&path)? }
        }
        Request::Shelves { library } => {
            let id = encoded(library);
            let path = format!("/hubs/sections/{id}?count={ITEMS_ON_A_SHELF}&{FIELDS}");
            let answer = api.list(route, &path, None)?;
            let shelves = list(opened(&answer)?, "Hub").iter().filter_map(shelf).collect();
            Event::Shelves { library: library.clone(), shelves }
        }
        Request::Seasons { series } => {
            Event::Seasons { series: series.clone(), seasons: children(series)? }
        }
        Request::Episodes { season } => {
            Event::Episodes { season: season.clone(), episodes: children(season)? }
        }
        Request::NewCode | Request::Servers | Request::Connect { .. } | Request::Pictures(_) => {
            unreachable!("the desk hands these to other threads")
        }
    })
}

/// A whole list, page by page.
fn all(
    api: &Api,
    route: &Route,
    path: &str,
    is_wanted: &dyn Fn() -> bool,
) -> Result<Vec<Item>, Trouble> {
    let mut items = Vec::new();
    let mut start = 0;
    while start < MAX_ENTRIES {
        let answer = api.list(route, path, Some(Page { start, size: PAGE }))?;
        let container = opened(&answer)?;
        let entries = list(container, "Metadata");
        items.extend(entries.iter().filter_map(item));
        start += entries.len();

        let complete = match number(container, "totalSize") {
            Some(total) => start as u64 >= total,
            // Fewer: that was the last page. More: this server doesn't page.
            None => entries.len() != PAGE,
        };
        if complete || entries.is_empty() {
            break;
        }
        if !is_wanted() {
            return Err(Trouble::Stopped);
        }
    }
    Ok(items)
}

fn opened(answer: &Value) -> Result<&Value, Trouble> {
    container(answer).ok_or(Trouble::Garbled)
}
