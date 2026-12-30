//! Turns touches into taps and drags, the same way for all pages.

use nac_app::{Point, Touch};

use super::geometry::UNIT_BACK;

/// A finger that moved this far drags; it no longer taps.
const DRAG_FROM: f32 = 8.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    Across,
    Down,
}

/// What the finger does. `start` is where it came down: that decides what is dragged.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Gesture {
    Tap(Point),
    /// The finger moved on by `by`. The axis is the one it set out along, and stays.
    Drag {
        start: Point,
        by: Point,
        axis: Axis,
    },
    /// The finger was lifted after a drag.
    Drop {
        at: Point,
    },
    /// The drag was ended by something else than the finger: another page of the unit.
    Cancel,
}

#[derive(Default)]
pub struct Finger {
    down: Option<Down>,
}

struct Down {
    start: Point,
    last: Point,
    axis: Option<Axis>,
    /// The finger only stopped a list that was still moving.
    caught: bool,
}

impl Finger {
    /// `caught`: the finger that comes down now stops a moving list, so it doesn't tap.
    pub fn feed(&mut self, touch: Touch, caught: bool) -> Option<Gesture> {
        match touch {
            Touch::Down { x, y } => {
                let at = (x as f32, y as f32);
                self.down = (!UNIT_BACK.contains(at)).then_some(Down {
                    start: at,
                    last: at,
                    axis: None,
                    caught,
                });
                None
            }
            Touch::Move { x, y } => self.down.as_mut()?.moved((x as f32, y as f32)),
            Touch::Up { x, y } => {
                let down = self.down.take()?;
                let at = (x as f32, y as f32);
                match down.axis {
                    Some(_) => Some(Gesture::Drop { at }),
                    None => (!down.caught).then_some(Gesture::Tap(down.start)),
                }
            }
            Touch::Cancel => self.down.take()?.axis.map(|_| Gesture::Cancel),
        }
    }
}

impl Down {
    fn moved(&mut self, at: Point) -> Option<Gesture> {
        let far = ((at.0 - self.start.0).abs(), (at.1 - self.start.1).abs());
        if self.axis.is_none() && far.0.max(far.1) >= DRAG_FROM {
            self.axis = Some(if far.0 > far.1 { Axis::Across } else { Axis::Down });
        }
        let axis = self.axis?;
        let by = (at.0 - self.last.0, at.1 - self.last.1);
        self.last = at;
        Some(Gesture::Drag { start: self.start, by, axis })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(touches: &[Touch]) -> Vec<Gesture> {
        let mut finger = Finger::default();
        touches.iter().filter_map(|&touch| finger.feed(touch, false)).collect()
    }

    #[test]
    fn a_shaky_finger_still_taps() {
        let seen = feed(&[
            Touch::Down { x: 100, y: 100 },
            Touch::Move { x: 107, y: 93 },
            Touch::Up { x: 107, y: 93 },
        ]);
        assert_eq!(seen, [Gesture::Tap((100.0, 100.0))]);
    }

    #[test]
    fn a_drag_keeps_its_axis_and_never_taps() {
        let seen = feed(&[
            Touch::Down { x: 100, y: 100 },
            Touch::Move { x: 110, y: 101 },
            Touch::Move { x: 110, y: 200 },
            Touch::Up { x: 100, y: 100 },
        ]);
        let start = (100.0, 100.0);
        assert_eq!(
            seen,
            [
                Gesture::Drag { start, by: (10.0, 1.0), axis: Axis::Across },
                Gesture::Drag { start, by: (0.0, 99.0), axis: Axis::Across },
                Gesture::Drop { at: start },
            ]
        );
    }

    #[test]
    fn a_cancelled_finger_does_nothing_more() {
        let down = Touch::Down { x: 100, y: 100 };
        let far = Touch::Move { x: 100, y: 150 };
        assert_eq!(feed(&[down, Touch::Cancel, Touch::Up { x: 100, y: 100 }]), []);
        assert_eq!(feed(&[down, far, Touch::Cancel]).last(), Some(&Gesture::Cancel));
    }

    #[test]
    fn the_units_back_arrow_is_not_ours() {
        assert_eq!(feed(&[Touch::Down { x: 40, y: 390 }, Touch::Up { x: 40, y: 390 }]), []);
    }

    #[test]
    fn stopping_a_moving_list_is_not_a_tap() {
        let mut finger = Finger::default();
        finger.feed(Touch::Down { x: 100, y: 100 }, true);
        assert_eq!(finger.feed(Touch::Up { x: 100, y: 100 }, false), None);
    }
}
