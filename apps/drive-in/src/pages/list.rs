//! A list on a page: what was loaded, how far it is scrolled, and where it lies.

use std::ops::Range;
use std::time::Duration;

use nac_app::{Canvas, Point, Size};

use super::geometry::{Rect, Strip, page_after, page_before};
use super::gesture::Gesture;
use super::load::{Gap, Load};
use super::look;
use super::pictures::Wanted;
use super::scroll::Scroll;
use crate::plex::{Failure, Item};

/// Where a list lies on its page.
pub struct Layout {
    /// The opening through which it is seen, and in which it takes touches.
    pub place: Rect,
    /// From one row to the next.
    pub pitch: f32,
    /// How many items stand side by side.
    pub columns: usize,
    /// Free space below the last row.
    pub end: f32,
    /// The middle of what is written on the page while there is no list.
    pub middle: f32,
}

impl Layout {
    fn strip(&self) -> Strip {
        let Rect { y, .. } = self.place;
        Strip { first: y, pitch: self.pitch, from: y, to: self.place.bottom() }
    }
}

/// It scrolls up and down. An index is always that of an item, also if several share a row.
pub struct List<T> {
    layout: &'static Layout,
    load: Load<T>,
    scroll: Scroll,
}

impl<T> List<T> {
    pub fn new(layout: &'static Layout) -> Self {
        Self { layout, load: Load::default(), scroll: Scroll::default() }
    }

    // What was loaded.

    pub fn wanted(&self) -> bool {
        self.load.wanted()
    }

    pub fn items(&self) -> &[T] {
        self.load.items()
    }

    pub fn gap(&self) -> Option<Gap> {
        self.load.gap()
    }

    /// Stays where it is scrolled to, as far as that is possible.
    pub fn set(&mut self, items: Vec<T>) {
        self.load.set(items);
        let limit = self.layout.strip().limit(self.rows());
        self.scroll.set_limit(if limit > 0.0 { limit + self.layout.end } else { 0.0 });
    }

    pub fn fail(&mut self, why: Failure) {
        self.load.fail(why);
    }

    pub fn outdate(&mut self) {
        self.load.outdate();
    }

    // Where it is.

    fn rows(&self) -> usize {
        self.items().len().div_ceil(self.layout.columns)
    }

    pub fn scroll(&self) -> &Scroll {
        &self.scroll
    }

    /// The upper edge of the row with this item.
    pub fn y(&self, index: usize) -> f32 {
        self.layout.strip().position(index / self.layout.columns, self.scroll.offset())
    }

    /// The items of which something can be seen.
    pub fn visible(&self) -> Range<usize> {
        let rows = self.layout.strip().visible(self.scroll.offset(), self.rows());
        let columns = self.layout.columns;
        rows.start * columns..(rows.end * columns).min(self.items().len())
    }

    /// The first item of the uppermost row that is seen for the most part.
    pub fn top(&self) -> Option<&T> {
        let row = (self.scroll.offset() / self.layout.pitch).round() as usize;
        self.items().get(row * self.layout.columns)
    }

    /// The first item of the row there.
    pub fn row_at(&self, at: Point) -> Option<usize> {
        let in_place = self.layout.place.contains(at);
        let row = self.layout.strip().tapped(at.1, self.scroll.offset(), self.rows());
        Some(row.filter(|_| in_place)? * self.layout.columns)
    }

    /// Scrolls the row with this item to the top.
    pub fn jump(&mut self, index: usize) {
        self.scroll.jump((index / self.layout.columns) as f32 * self.layout.pitch);
    }

    // How it moves.

    /// Returns the first item of the row that was tapped. "Try again" and scrolling are done here.
    pub fn gesture(&mut self, gesture: Gesture) -> Option<usize> {
        if let Some(gap) = self.gap() {
            if look::retry_tapped(self.layout.middle, gap, gesture) {
                self.load.retry();
            }
            return None;
        }
        match gesture {
            Gesture::Tap(at) => return self.row_at(at),
            Gesture::Drag { start, by, .. } if self.layout.place.contains(start) => {
                self.scroll.drag(by.1);
            }
            Gesture::Drag { .. } => {}
            Gesture::Drop { .. } | Gesture::Cancel => self.scroll.release(),
        }
        None
    }

    /// A finger came down there. Returns whether it stopped the list.
    pub fn catch(&mut self, at: Point) -> bool {
        self.layout.place.contains(at) && self.scroll.stop()
    }

    /// Returns whether it moved.
    pub fn step(&mut self, elapsed: Duration) -> bool {
        self.scroll.step(elapsed)
    }

    /// Says why there is no list, if there is none; `empty` is for one without items.
    pub fn draw_gap(&self, canvas: &mut Canvas, empty: (&str, &str)) {
        if let Some(gap) = self.gap() {
            look::gap(canvas, self.layout.middle, gap, empty);
        }
    }
}

impl List<Item> {
    /// What is seen first, then one page further; the page before is kept.
    pub fn pictures(&self, size: Size) -> Wanted {
        let (items, visible) = (self.items(), self.visible());
        let mut wanted = Wanted::default();
        wanted.load(&items[visible.clone()], size);
        wanted.load(&items[page_after(&visible, items.len())], size);
        wanted.keep(&items[page_before(&visible)], size);
        wanted
    }
}

#[cfg(test)]
mod tests {
    use super::super::gesture::Axis;
    use super::*;

    static LAYOUT: Layout = Layout {
        place: Rect::new(100.0, 50.0, 300.0, 200.0),
        pitch: 100.0,
        columns: 3,
        end: 7.0,
        middle: 250.0,
    };

    fn list(count: usize) -> List<usize> {
        let mut list = List::new(&LAYOUT);
        list.set((0..count).collect());
        list
    }

    fn drag(list: &mut List<usize>, start: Point, by: f32) {
        list.gesture(Gesture::Drag { start, by: (0.0, by), axis: Axis::Down });
        list.gesture(Gesture::Drop { at: start });
    }

    #[test]
    fn counts_items_and_not_rows() {
        let mut list = list(10);
        assert_eq!(list.visible(), 0..6);
        assert_eq!(list.gesture(Gesture::Tap((150.0, 160.0))), Some(3));
        drag(&mut list, (150.0, 100.0), -1000.0);
        assert_eq!(list.visible(), 6..10);
        assert_eq!(list.scroll().offset(), 207.0, "with the space at the end");
        assert_eq!(list.top(), Some(&6));
        list.jump(5);
        assert_eq!((list.top(), list.y(5)), (Some(&3), 50.0));
    }

    #[test]
    fn only_its_own_place_is_touched() {
        let mut list = list(100);
        drag(&mut list, (50.0, 100.0), -100.0);
        assert_eq!(list.scroll().offset(), 0.0);
        assert_eq!(list.gesture(Gesture::Tap((50.0, 100.0))), None);

        let start = (150.0, 100.0);
        list.gesture(Gesture::Drag { start, by: (0.0, -50.0), axis: Axis::Down });
        list.step(Duration::from_millis(33));
        list.gesture(Gesture::Cancel);
        assert!(!list.catch((50.0, 100.0)));
        assert!(list.catch(start));
        assert!(!list.catch(start), "it stands still already");
    }
}
