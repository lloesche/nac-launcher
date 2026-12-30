//! "Library": all covers of a library, with the letters beside them.

use std::time::Duration;

use nac_app::{Canvas, Point, Shape, Size};

use super::geometry::{HEIGHT, Rect, Strip};
use super::gesture::Gesture;
use super::home::{CONTENT_MIDDLE, RAIL_WIDTH, TABS_HEIGHT};
use super::letters::{self, Answer, Letters};
use super::list::{Layout, List};
use super::look::{self, BACKGROUND, PRIMARY, SECONDARY};
use super::pictures::{Pictures, Wanted};
use super::view::Go;
use crate::plex::{Item, ItemKind};

const COLUMNS: Strip = Strip { first: 82.0, pitch: 109.0, from: 82.0, to: 736.0 };
static ROWS: Layout = Layout {
    place: Rect::new(RAIL_WIDTH, TABS_HEIGHT, letters::BAR_X - RAIL_WIDTH, HEIGHT - TABS_HEIGHT),
    pitch: 182.0,
    columns: 6,
    end: 9.0,
    middle: CONTENT_MIDDLE,
};
/// The cover inside its tile.
const COVER_AT: (f32, f32) = (9.0, 10.0);
const COVER: Size = (88.0, 132.0);
const TITLE_BASELINE: f32 = 161.0;
const DETAIL_BASELINE: f32 = 178.0;
const TEXT_WIDTH: f32 = 97.0;
const BADGE: Size = (27.0, 22.0);
const BADGE_INSET: f32 = 4.0;

pub struct Grid {
    pub items: List<Item>,
    letters: Letters,
}

impl Grid {
    pub fn new() -> Self {
        Self { items: List::new(&ROWS), letters: Letters::default() }
    }

    pub fn set(&mut self, items: Vec<Item>) {
        self.letters = Letters::new(&items);
        self.items.set(items);
    }

    /// While a group of letters is open, all touches on the page are for it.
    pub fn takes_all(&self) -> bool {
        self.letters.is_open()
    }

    pub fn gesture(&mut self, gesture: Gesture) -> Option<Go> {
        if self.items.gap().is_none() {
            match self.letters.gesture(gesture) {
                Answer::NotMine => {}
                Answer::Done => return None,
                Answer::Jump(index) => {
                    self.items.jump(index);
                    return None;
                }
            }
        }
        let first = self.items.gesture(gesture)?;
        let Gesture::Tap((x, _)) = gesture else { return None };
        let column = COLUMNS.tapped(x, 0.0, ROWS.columns)?;
        self.items.items().get(first + column).cloned().map(Go::Open)
    }

    pub fn catch(&mut self, at: Point) -> bool {
        !self.takes_all() && self.items.catch(at)
    }

    /// Returns whether it moved.
    pub fn step(&mut self, elapsed: Duration) -> bool {
        self.items.step(elapsed)
    }

    pub fn pictures(&self) -> Wanted {
        self.items.pictures(COVER)
    }

    pub fn draw(&self, canvas: &mut Canvas, pictures: &Pictures) {
        for index in self.items.visible() {
            let x = COLUMNS.position(index % ROWS.columns, 0.0);
            draw_tile(canvas, pictures, &self.items.items()[index], (x, self.items.y(index)));
        }
        self.items.draw_gap(canvas, ("Nothing here yet", "This library is empty."));
    }

    /// Drawn last, because an open group covers everything else on the page.
    pub fn draw_letters(&self, canvas: &mut Canvas) {
        if self.items.gap().is_none() {
            self.letters.draw(canvas, self.items.top().map(|item| item.letter));
        }
    }
}

fn draw_tile(canvas: &mut Canvas, pictures: &Pictures, item: &Item, (x, y): (f32, f32)) {
    let cover = Rect::new(x + COVER_AT.0, y + COVER_AT.1, COVER.0, COVER.1);
    look::picture(canvas, cover, pictures.get(item, COVER));
    draw_badge(canvas, item, cover);
    let style = look::label(18.0, PRIMARY);
    look::title(canvas, &item.title, (cover.x, y + TITLE_BASELINE), TEXT_WIDTH, &style);
    let detail = match item.kind {
        ItemKind::Series => item.seasons.map(|count| look::seasons(count as usize)),
        _ => item.number.map(|year| year.to_string()),
    };
    if let Some(detail) = detail {
        canvas.text(&detail, (cover.x, y + DETAIL_BASELINE), &look::label(16.0, SECONDARY));
    }
}

/// How many episodes are left, or a tick for what was watched. A film that wasn't has no badge.
fn draw_badge(canvas: &mut Canvas, item: &Item, cover: Rect) {
    let count = match (item.unwatched, item.kind) {
        (0, _) => None,
        (_, ItemKind::Film) => return,
        (count, _) => Some(count.to_string()),
    };
    let style = look::centred(16.0, PRIMARY);
    let width = count.as_ref().map_or(0.0, |count| style.width(count) + 10.0).max(BADGE.0);
    let at = (cover.right() - BADGE_INSET - width, cover.y + BADGE_INSET);
    canvas.fill(Shape::rectangle(at, (width, BADGE.1), 4.0), BACKGROUND.alpha(0.87));
    let middle = at.0 + width / 2.0;
    match count {
        Some(count) => canvas.text(&count, (middle, at.1 + 17.0), &style),
        None => look::tick(canvas, (middle, at.1 + BADGE.1 / 2.0)),
    }
}
