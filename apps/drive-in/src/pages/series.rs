//! A series: its seasons on the left, the episodes of one of them on the right.

use std::time::Duration;

use nac_app::{Canvas, Point, Size};

use super::geometry::{HEIGHT, MIDDLE, Rect, UNIT_BACK, WIDTH};
use super::gesture::Gesture;
use super::list::{Layout, List};
use super::look::{self, ACCENT, BACKGROUND, PRIMARY, RULE, SECONDARY};
use super::pictures::{Pictures, Wanted};
use super::rows::{self, HEADER_HEIGHT, ROW_HEIGHT};
use super::view::{Go, View};
use crate::plex::{Failure, Item, Request};

const EMPTY: (&str, &str) = ("No episodes", "There is nothing in here yet.");

const SEASONS_WIDTH: f32 = 205.0;
/// Ends above the unit's back arrow. Without seasons there is nothing on the right either, so that
/// is said in the middle of the page.
static SEASONS: Layout = Layout {
    place: Rect::new(0.0, HEADER_HEIGHT, SEASONS_WIDTH, UNIT_BACK.y - HEADER_HEIGHT),
    pitch: ROW_HEIGHT,
    columns: 1,
    end: 0.0,
    middle: MIDDLE,
};
const SEASON_X: f32 = 31.0;
const SEASON_WIDTH: f32 = 162.0;
const SEASON_BASELINE: f32 = 45.0;

const DIVIDER: Rect = Rect::new(SEASONS_WIDTH, HEADER_HEIGHT, 1.0, HEIGHT - HEADER_HEIGHT);

const EPISODES_PLACE: Rect =
    Rect::new(DIVIDER.right(), HEADER_HEIGHT, WIDTH - DIVIDER.right(), HEIGHT - HEADER_HEIGHT);
static EPISODES: Layout = Layout {
    place: EPISODES_PLACE,
    pitch: 89.0,
    columns: 1,
    end: 0.0,
    middle: EPISODES_PLACE.centre().0,
};
const STILL: Size = (128.0, 68.0);
const STILL_X: f32 = 225.0;
const STILL_Y: f32 = 10.0;
const TEXT_X: f32 = 373.0;
const TEXT_WIDTH: f32 = 340.0;
const TITLE_BASELINE: f32 = 36.0;
const MINUTES_BASELINE: f32 = 65.0;
const TICK_X: f32 = 750.0;
const SEPARATOR_WIDTH: f32 = 552.0;

pub struct Series {
    /// `None` if the page was opened for a single season: then there is nothing to ask for.
    key: Option<String>,
    title: String,
    seasons: List<Item>,
    /// The key of the chosen season.
    season: Option<String>,
    episodes: List<Item>,
}

impl Series {
    pub fn new(series: Item) -> Self {
        Self {
            key: Some(series.key),
            title: series.title,
            seasons: List::new(&SEASONS),
            season: None,
            episodes: List::new(&EPISODES),
        }
    }

    /// Only the season that was tapped: the shelf names its series in the title, but not the key.
    pub fn of_season(mut season: Item) -> Self {
        let mut page = Self::new(season.clone());
        page.key = None;
        match season.number {
            Some(0) => season.title = "Specials".into(),
            Some(number) => season.title = format!("Season {number}"),
            None => {}
        }
        page.show_seasons(vec![season]);
        page
    }

    pub fn set_seasons(&mut self, series: &str, seasons: Vec<Item>) {
        if self.key.as_deref() == Some(series) {
            self.show_seasons(seasons);
        }
    }

    fn show_seasons(&mut self, seasons: Vec<Item>) {
        let chosen = seasons.iter().find(|season| Some(&season.key) == self.season.as_ref());
        let season = chosen.or_else(|| first_to_watch(&seasons)).map(|season| season.key.clone());
        self.seasons.set(seasons);
        self.choose(season);
    }

    fn choose(&mut self, season: Option<String>) {
        if self.season != season {
            self.season = season;
            self.episodes = List::new(&EPISODES);
        }
    }

    /// Episodes of a season that is no longer the chosen one come too late.
    pub fn set_episodes(&mut self, season: &str, episodes: Vec<Item>) {
        if self.season.as_deref() == Some(season) {
            self.episodes.set(episodes);
        }
    }

    fn draw_seasons(&self, canvas: &mut Canvas) {
        for index in self.seasons.visible() {
            let (season, y) = (&self.seasons.items()[index], self.seasons.y(index));
            let selected = Some(&season.key) == self.season.as_ref();
            if selected {
                let row = Rect::new(0.0, y, SEASONS_WIDTH, SEASONS.pitch);
                look::fill(canvas, row, ACCENT.alpha(0.12));
                look::fill(canvas, Rect { width: 4.0, ..row }, ACCENT);
            }
            let style = look::label(23.0, if selected { ACCENT } else { PRIMARY });
            let at = (SEASON_X, y + SEASON_BASELINE);
            look::title(canvas, &season.title, at, SEASON_WIDTH, &style);
        }
        let end = SEASONS.place.bottom();
        look::fill(canvas, Rect::new(0.0, end, SEASONS_WIDTH, HEIGHT - end), BACKGROUND);
        look::fill(canvas, DIVIDER, RULE);
    }
}

/// They are no season of their own; the server gives them the number 0.
fn is_specials(season: &Item) -> bool {
    season.number == Some(0)
}

/// Where someone who goes on watching would look; the specials come last.
fn first_to_watch(seasons: &[Item]) -> Option<&Item> {
    let regular = || seasons.iter().filter(|season| !is_specials(season));
    regular().find(|season| season.unwatched > 0).or_else(|| regular().next()).or(seasons.first())
}

fn draw_episode(canvas: &mut Canvas, pictures: &Pictures, episode: &Item, y: f32) {
    let still = Rect::new(STILL_X, y + STILL_Y, STILL.0, STILL.1);
    look::picture(canvas, still, pictures.get(episode, STILL));
    if let Some(percent) = episode.percent {
        look::progress(canvas, still, percent);
    }
    let style = look::label(23.0, PRIMARY);
    let at = (TEXT_X, y + TITLE_BASELINE);
    match episode.number {
        Some(number) => {
            look::title(canvas, &format!("{number}. {}", episode.title), at, TEXT_WIDTH, &style);
        }
        None => look::title(canvas, &episode.title, at, TEXT_WIDTH, &style),
    }
    if let Some(minutes) = episode.minutes {
        let at = (TEXT_X, y + MINUTES_BASELINE);
        canvas.text(&format!("{minutes} min"), at, &look::label(19.0, SECONDARY));
    }
    if episode.unwatched == 0 {
        look::tick(canvas, (TICK_X, y + EPISODES.pitch / 2.0));
    }
    look::fill(canvas, Rect::new(STILL_X, y + EPISODES.pitch - 1.0, SEPARATOR_WIDTH, 1.0), RULE);
}

impl View for Series {
    fn needs(&self) -> Option<Request> {
        if self.seasons.wanted() {
            return self.key.clone().map(|series| Request::Seasons { series });
        }
        let season = self.season.clone().filter(|_| self.episodes.wanted())?;
        Some(Request::Episodes { season })
    }

    fn fail(&mut self, why: Failure) {
        self.seasons.fail(why);
        self.episodes.fail(why);
    }

    fn outdate(&mut self) {
        if self.key.is_some() {
            self.seasons.outdate();
        }
        self.episodes.outdate();
    }

    fn gesture(&mut self, gesture: Gesture) -> Option<Go> {
        let season = self.seasons.gesture(gesture);
        if self.seasons.gap().is_some() {
            return None;
        }
        if let Some(index) = season {
            self.choose(Some(self.seasons.items()[index].key.clone()));
            return None;
        }
        let episode = self.episodes.gesture(gesture)?;
        Some(Go::Open(self.episodes.items()[episode].clone()))
    }

    fn catch(&mut self, at: Point) -> bool {
        self.seasons.catch(at) || self.episodes.catch(at)
    }

    fn step(&mut self, elapsed: Duration) -> bool {
        self.seasons.step(elapsed) | self.episodes.step(elapsed)
    }

    fn pictures(&self) -> Wanted {
        self.episodes.pictures(STILL)
    }

    fn draw(&self, canvas: &mut Canvas, pictures: &Pictures) {
        let mut detail = String::new();
        self.seasons.draw_gap(canvas, EMPTY);
        if self.seasons.gap().is_none() {
            for index in self.episodes.visible() {
                let episode = &self.episodes.items()[index];
                draw_episode(canvas, pictures, episode, self.episodes.y(index));
            }
            self.episodes.draw_gap(canvas, EMPTY);
            self.draw_seasons(canvas);
            if self.key.is_some() {
                let regular = self.seasons.items().iter().filter(|season| !is_specials(season));
                detail = look::seasons(regular.count());
            }
        }
        rows::header(canvas, &self.title, &detail);
    }
}
