//! "Recommended": the server's shelves, one below the other, each scrolling sideways.

use std::ops::Range;
use std::time::Duration;

use nac_app::{Canvas, Point, Size};

use super::geometry::{HEIGHT, Rect, Strip, WIDTH, page_after, page_before};
use super::gesture::{Axis, Gesture};
use super::home::{CONTENT_MIDDLE, RAIL_WIDTH, TABS_HEIGHT};
use super::list::{Layout, List};
use super::look::{self, PRIMARY, SECONDARY};
use super::pictures::{Pictures, Wanted};
use super::scroll::Scroll;
use super::view::Go;
use crate::plex::{Item, Shelf};

static SHELVES: Layout = Layout {
    place: Rect::new(RAIL_WIDTH, TABS_HEIGHT, WIDTH - RAIL_WIDTH, HEIGHT - TABS_HEIGHT),
    pitch: 185.0,
    columns: 1,
    end: 0.0,
    middle: CONTENT_MIDDLE,
};
const TILES: Strip = Strip { first: 82.0, pitch: 111.0, from: RAIL_WIDTH, to: WIDTH };
/// The tiles inside their shelf.
const TILE_Y: Range<f32> = 37.0..185.0;
const HEADING: (f32, f32) = (92.0, 27.0);
const HEADING_WIDTH: f32 = 640.0;
const MORE: (f32, f32) = (769.0, 19.0);
const COVER_X: f32 = 10.0;
const COVER_Y: f32 = 38.0;
const COVER: Size = (78.0, 117.0);
const TITLE_BASELINE: f32 = 176.0;
const TITLE_WIDTH: f32 = 99.0;

pub struct Shelves {
    pub shelves: List<Shelf>,
    /// One for each shelf.
    across: Vec<Scroll>,
}

impl Shelves {
    pub fn new() -> Self {
        Self { shelves: List::new(&SHELVES), across: Vec::new() }
    }

    pub fn set(&mut self, mut shelves: Vec<Shelf>) {
        shelves.retain(|shelf| !shelf.items.is_empty());
        self.across.resize_with(shelves.len(), Scroll::default);
        for (scroll, shelf) in self.across.iter_mut().zip(&shelves) {
            scroll.set_limit(TILES.limit(shelf.items.len()));
        }
        self.shelves.set(shelves);
    }

    pub fn gesture(&mut self, gesture: Gesture) -> Option<Go> {
        if let Gesture::Drag { start, by, axis: Axis::Across } = gesture {
            let shelf = self.shelves.row_at(start)?;
            self.across[shelf].drag(by.0);
            return None;
        }
        if matches!(gesture, Gesture::Drop { .. } | Gesture::Cancel) {
            self.across.iter_mut().for_each(Scroll::release);
        }
        let shelf = self.shelves.gesture(gesture)?;
        let Gesture::Tap(at) = gesture else { return None };
        self.tapped(shelf, at).cloned().map(Go::Open)
    }

    fn tapped(&self, shelf: usize, (x, y): Point) -> Option<&Item> {
        let items = &self.shelves.items()[shelf].items;
        let tile = TILES.tapped(x, self.across[shelf].offset(), items.len())?;
        TILE_Y.contains(&(y - self.shelves.y(shelf))).then(|| &items[tile])
    }

    pub fn catch(&mut self, at: Point) -> bool {
        let across = self.shelves.row_at(at).is_some_and(|shelf| self.across[shelf].stop());
        self.shelves.catch(at) || across
    }

    /// Returns whether anything moved.
    pub fn step(&mut self, elapsed: Duration) -> bool {
        let down = self.shelves.step(elapsed);
        self.across.iter_mut().fold(down, |moved, scroll| scroll.step(elapsed) | moved)
    }

    fn visible_on(&self, shelf: usize) -> Range<usize> {
        let count = self.shelves.items()[shelf].items.len();
        TILES.visible(self.across[shelf].offset(), count)
    }

    /// All that is seen first, then further along these shelves, then the shelves below.
    pub fn pictures(&self) -> Wanted {
        let shelves = self.shelves.items();
        let visible = self.shelves.visible();
        let mut wanted = Wanted::default();
        for shelf in visible.clone() {
            wanted.load(&shelves[shelf].items[self.visible_on(shelf)], COVER);
        }
        for shelf in visible.clone() {
            let (items, seen) = (&shelves[shelf].items, self.visible_on(shelf));
            wanted.load(&items[page_after(&seen, items.len())], COVER);
            wanted.keep(&items[page_before(&seen)], COVER);
        }
        for shelf in page_after(&visible, shelves.len()) {
            wanted.load(&shelves[shelf].items[self.visible_on(shelf)], COVER);
        }
        for shelf in page_before(&visible) {
            wanted.keep(&shelves[shelf].items[self.visible_on(shelf)], COVER);
        }
        wanted
    }

    pub fn draw(&self, canvas: &mut Canvas, pictures: &Pictures) {
        for index in self.shelves.visible() {
            self.draw_shelf(canvas, pictures, index);
        }
        let empty = ("Nothing recommended yet", "Everything else is under Library.");
        self.shelves.draw_gap(canvas, empty);
    }

    fn draw_shelf(&self, canvas: &mut Canvas, pictures: &Pictures, index: usize) {
        let (shelf, scroll) = (&self.shelves.items()[index], &self.across[index]);
        let y = self.shelves.y(index);
        let heading = look::label(23.0, PRIMARY);
        look::title(canvas, &shelf.title, (HEADING.0, y + HEADING.1), HEADING_WIDTH, &heading);
        if scroll.offset() < scroll.limit() {
            look::chevron(canvas, (MORE.0, y + MORE.1), SECONDARY);
        }
        for tile in self.visible_on(index) {
            let item = &shelf.items[tile];
            let x = TILES.position(tile, scroll.offset()) + COVER_X;
            let cover = Rect::new(x, y + COVER_Y, COVER.0, COVER.1);
            look::picture(canvas, cover, pictures.get(item, COVER));
            if let Some(percent) = item.percent {
                look::progress(canvas, cover, percent);
            }
            let style = look::label(18.0, PRIMARY);
            look::title(canvas, &item.title, (x, y + TITLE_BASELINE), TITLE_WIDTH, &style);
        }
    }
}
