//! Where things are: rectangles, and rows of equal parts that scroll.

use std::ops::Range;

use nac_app::{Point, Size};

/// The window.
pub const WIDTH: f32 = 800.0;
pub const HEIGHT: f32 = 425.0;
pub const MIDDLE: f32 = WIDTH / 2.0;

/// The unit paints its own back arrow here and takes the touches on it. Nothing of ours may be here.
pub const UNIT_BACK: Rect = Rect::new(0.0, 365.0, 80.0, 60.0);

/// The least that must be seen of a cut off part before it can be tapped.
const TAPPABLE: f32 = 48.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self { x, y, width, height }
    }

    pub const fn at(&self) -> Point {
        (self.x, self.y)
    }

    pub const fn size(&self) -> Size {
        (self.width, self.height)
    }

    pub const fn right(&self) -> f32 {
        self.x + self.width
    }

    pub const fn bottom(&self) -> f32 {
        self.y + self.height
    }

    pub const fn centre(&self) -> Point {
        (self.x + self.width / 2.0, self.y + self.height / 2.0)
    }

    pub fn contains(&self, (x, y): Point) -> bool {
        (self.x..self.right()).contains(&x) && (self.y..self.bottom()).contains(&y)
    }
}

/// Equal parts one after the other, down or across, seen through an opening. This is all that is
/// needed to draw only what is visible, and to find what was tapped.
#[derive(Clone, Copy, Debug)]
pub struct Strip {
    /// Where the first part starts while nothing is scrolled.
    pub first: f32,
    /// From one part to the next.
    pub pitch: f32,
    /// The opening.
    pub from: f32,
    pub to: f32,
}

impl Strip {
    /// How far `count` parts can be scrolled.
    pub fn limit(&self, count: usize) -> f32 {
        (self.first + count as f32 * self.pitch - self.to).max(0.0)
    }

    /// Where a part starts on the screen.
    pub fn position(&self, index: usize, offset: f32) -> f32 {
        self.first + index as f32 * self.pitch - offset
    }

    /// The parts of which something can be seen.
    pub fn visible(&self, offset: f32, count: usize) -> Range<usize> {
        // Negative numbers become 0.
        let part = |screen: f32| (screen - self.first + offset) / self.pitch;
        let end = (part(self.to).ceil() as usize).min(count);
        (part(self.from).floor() as usize).min(end)..end
    }

    /// The part at a place on the screen, if enough of it can be seen.
    pub fn tapped(&self, place: f32, offset: f32, count: usize) -> Option<usize> {
        let distance = place - self.first + offset;
        if !(self.from..self.to).contains(&place) || distance < 0.0 {
            return None;
        }
        let index = (distance / self.pitch) as usize;
        let start = self.position(index, offset);
        let seen = (start + self.pitch).min(self.to) - start.max(self.from);
        (index < count && seen >= TAPPABLE.min(self.pitch)).then_some(index)
    }
}

/// As many parts again after `range`, as far as there are any.
pub fn page_after(range: &Range<usize>, count: usize) -> Range<usize> {
    range.end..(range.end + range.len()).min(count)
}

/// As many parts again before `range`, as far as there are any.
pub fn page_before(range: &Range<usize>) -> Range<usize> {
    range.start.saturating_sub(range.len())..range.start
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROWS: Strip = Strip { first: 66.0, pitch: 72.0, from: 66.0, to: 354.0 };

    #[test]
    fn only_what_is_seen_is_visible() {
        assert_eq!(ROWS.visible(0.0, 5000), 0..4);
        assert_eq!(ROWS.visible(1.0, 5000), 0..5);
        assert_eq!(ROWS.visible(72.0, 5000), 1..5);
        assert_eq!(ROWS.visible(ROWS.limit(5000), 5000), 4996..5000);
        assert_eq!(ROWS.visible(0.0, 2), 0..2);
        assert_eq!(ROWS.visible(0.0, 0), 0..0);
        assert_eq!(ROWS.visible(9999.0, 3), 3..3);
    }

    #[test]
    fn short_lists_do_not_scroll() {
        assert_eq!(ROWS.limit(0), 0.0);
        assert_eq!(ROWS.limit(4), 0.0);
        assert_eq!(ROWS.limit(6), 144.0);
    }

    #[test]
    fn a_part_that_is_mostly_hidden_cannot_be_tapped() {
        assert_eq!(ROWS.tapped(70.0, 0.0, 4), Some(0));
        assert_eq!(ROWS.tapped(70.0, 24.0, 6), Some(0));
        assert_eq!(ROWS.tapped(70.0, 25.0, 6), None);
        assert_eq!(ROWS.tapped(65.0, 30.0, 6), None, "above the opening");
        assert_eq!(ROWS.tapped(300.0, 0.0, 2), None, "below the last one");
    }

    #[test]
    fn neighbouring_pages_end_with_the_list() {
        assert_eq!(page_after(&(0..18), 5000), 18..36);
        assert_eq!(page_after(&(0..18), 20), 18..20);
        assert_eq!(page_before(&(6..24)), 0..6);
        assert_eq!(page_before(&(36..54)), 18..36);
    }
}
