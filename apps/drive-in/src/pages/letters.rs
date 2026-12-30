//! The letters at the right edge of a library: a group first, then the letter.

use std::ops::Range;

use nac_app::{Canvas, Color, Point, Shape};

use super::geometry::{HEIGHT, Rect, WIDTH};
use super::gesture::Gesture;
use super::look::{self, ACCENT, BAR, MUTED, PRIMARY, SECONDARY};
use crate::plex::Item;

/// `#` stands for everything that doesn't begin with a letter.
const LETTERS: &[u8; 27] = b"#ABCDEFGHIJKLMNOPQRSTUVWXYZ";
const GROUPS: [Range<usize>; 7] = [0..4, 4..8, 8..12, 12..16, 16..20, 20..24, 24..27];

/// Where the letters begin and the covers end.
pub const BAR_X: f32 = 743.0;
const BAR_CENTRE: f32 = 771.0;
const GROUP_HEIGHT: f32 = 60.0;
const GROUP_BASELINE: f32 = 37.0;
const DRAWER_WIDTH: f32 = 94.0;
const LETTER_HEIGHT: f32 = 64.0;
const LETTER_BASELINE: f32 = 42.0;

/// Where each letter begins, and the group that is open.
#[derive(Default)]
pub struct Letters {
    first: [Option<usize>; LETTERS.len()],
    open: Option<usize>,
}

/// What a gesture meant for the letters.
#[derive(Debug, PartialEq, Eq)]
pub enum Answer {
    /// Nothing: it is for the covers.
    NotMine,
    Done,
    /// To the item with this number.
    Jump(usize),
}

impl Letters {
    pub fn new(items: &[Item]) -> Self {
        let mut first = [None; LETTERS.len()];
        for (number, item) in items.iter().enumerate() {
            if let Some(letter) = position(item.letter) {
                first[letter].get_or_insert(number);
            }
        }
        Self { first, open: None }
    }

    /// While a group is open, all touches belong to it.
    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    pub fn gesture(&mut self, gesture: Gesture) -> Answer {
        match gesture {
            Gesture::Tap(at) if at.0 >= BAR_X => {
                let group = group_at(at.1);
                self.open = (self.open != Some(group)).then_some(group);
                Answer::Done
            }
            Gesture::Tap(at) => match self.open {
                None => Answer::NotMine,
                Some(group) if drawer(group).contains(at) => self.choose(at),
                Some(_) => {
                    self.open = None;
                    Answer::Done
                }
            },
            // From the group straight onto the letter, without lifting the finger.
            Gesture::Drag { start, .. } if start.0 >= BAR_X => {
                self.open = Some(group_at(start.1));
                Answer::Done
            }
            Gesture::Drop { at } if self.is_open() => self.choose(at),
            Gesture::Drag { .. } if self.is_open() => Answer::Done,
            Gesture::Drag { .. } | Gesture::Drop { .. } | Gesture::Cancel => Answer::NotMine,
        }
    }

    /// Jumps to the letter there, if there is one and anything begins with it.
    fn choose(&mut self, at: Point) -> Answer {
        let Some(group) = self.open.filter(|&group| drawer(group).contains(at)) else {
            return Answer::Done;
        };
        let letter = GROUPS[group].start + ((at.1 - drawer(group).y) / LETTER_HEIGHT) as usize;
        let Some(item) = self.first.get(letter).copied().flatten() else {
            return Answer::Done;
        };
        self.open = None;
        Answer::Jump(item)
    }

    /// `current` is the letter at the top of the page.
    pub fn draw(&self, canvas: &mut Canvas, current: Option<char>) {
        if self.is_open() {
            look::fill(canvas, Rect::new(0.0, 0.0, BAR_X, HEIGHT), Color::rgb(0).alpha(0.67));
        }
        look::fill(canvas, Rect::new(BAR_X, 0.0, WIDTH - BAR_X, HEIGHT), BAR);
        let current = current.and_then(position);
        let marked = self.open.or_else(|| {
            current.and_then(|letter| GROUPS.iter().position(|group| group.contains(&letter)))
        });
        for (number, group) in GROUPS.iter().enumerate() {
            let color = if marked == Some(number) { ACCENT } else { SECONDARY };
            let text = format!("{}–{}", letter(group.start), letter(group.end - 1));
            let at = (BAR_CENTRE, number as f32 * GROUP_HEIGHT + GROUP_BASELINE);
            canvas.text(&text, at, &look::centred(19.0, color));
        }
        if let Some(group) = self.open {
            self.draw_drawer(canvas, group);
        }
    }

    fn draw_drawer(&self, canvas: &mut Canvas, group: usize) {
        let drawer = drawer(group);
        canvas.fill(Shape::rectangle(drawer.at(), drawer.size(), 5.0), BAR);
        for (row, index) in GROUPS[group].clone().enumerate() {
            let color = if self.first[index].is_some() { PRIMARY } else { MUTED };
            let at = (drawer.centre().0, drawer.y + row as f32 * LETTER_HEIGHT + LETTER_BASELINE);
            let mut buffer = [0; 4];
            canvas.text(letter(index).encode_utf8(&mut buffer), at, &look::centred(28.0, color));
        }
    }
}

fn letter(index: usize) -> char {
    char::from(LETTERS[index])
}

fn position(letter: char) -> Option<usize> {
    LETTERS.iter().position(|&known| char::from(known) == letter)
}

fn group_at(y: f32) -> usize {
    // The last group reaches down to the edge.
    ((y / GROUP_HEIGHT) as usize).min(GROUPS.len() - 1)
}

/// Beside its group, but always whole on the page.
fn drawer(group: usize) -> Rect {
    let height = GROUPS[group].len() as f32 * LETTER_HEIGHT;
    let y = (group as f32 * GROUP_HEIGHT).min(HEIGHT - height);
    Rect::new(BAR_X - DRAWER_WIDTH, y, DRAWER_WIDTH, height)
}

#[cfg(test)]
mod tests {
    use super::super::gesture::Axis;
    use super::*;

    /// Two titles for each of these letters.
    fn letters(present: &str) -> Letters {
        let twice = present.chars().flat_map(|letter| [letter, letter]);
        let items: Vec<_> = twice.map(|letter| Item { letter, ..Item::default() }).collect();
        Letters::new(&items)
    }

    #[test]
    fn a_group_then_a_letter() {
        let mut letters = letters("#ABDZ");
        assert_eq!(letters.gesture(Gesture::Tap((770.0, 30.0))), Answer::Done);
        assert!(letters.is_open());
        assert_eq!(letters.gesture(Gesture::Tap((700.0, 140.0))), Answer::Jump(4), "B");
        assert!(!letters.is_open());
        letters.gesture(Gesture::Tap((770.0, 420.0)));
        assert_eq!(letters.gesture(Gesture::Tap((700.0, 420.0))), Answer::Jump(8), "Z");
    }

    #[test]
    fn a_letter_without_titles_does_nothing() {
        let mut letters = letters("AB");
        letters.gesture(Gesture::Tap((770.0, 30.0)));
        assert_eq!(letters.gesture(Gesture::Tap((700.0, 10.0))), Answer::Done);
        assert!(letters.is_open());
    }

    #[test]
    fn slides_from_the_group_onto_the_letter() {
        let mut letters = letters("AEF");
        let drag = Gesture::Drag { start: (770.0, 90.0), by: (-10.0, 0.0), axis: Axis::Across };
        assert_eq!(letters.gesture(drag), Answer::Done);
        assert_eq!(letters.gesture(Gesture::Drop { at: (700.0, 60.0 + 70.0) }), Answer::Jump(2));
    }

    #[test]
    fn a_tap_beside_it_only_closes_the_group() {
        let mut letters = letters("A");
        assert_eq!(letters.gesture(Gesture::Tap((300.0, 100.0))), Answer::NotMine);
        letters.gesture(Gesture::Tap((770.0, 30.0)));
        assert_eq!(letters.gesture(Gesture::Tap((300.0, 100.0))), Answer::Done);
        assert!(!letters.is_open());
        assert_eq!(letters.gesture(Gesture::Tap((300.0, 100.0))), Answer::NotMine);
    }

    #[test]
    fn letters_of_other_alphabets_are_no_problem() {
        let letters = letters("AЖ");
        assert_eq!(letters.first.iter().flatten().count(), 1);
    }
}
