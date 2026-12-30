//! How far a list is scrolled: it follows the finger and glides on when let go.

use std::time::Duration;

/// Slower than this, in pixels a second, a list stands still.
const STILL: f32 = 40.0;
/// The part of its speed that a gliding list loses in a second, as the exponent of e.
const BRAKING: f32 = 3.0;

#[derive(Clone, Debug, Default)]
pub struct Scroll {
    offset: f32,
    limit: f32,
    speed: f32,
    /// How far the finger dragged since the last step, while it holds the list.
    held: Option<f32>,
}

impl Scroll {
    /// In whole pixels, so that pictures and texts stay sharp.
    pub fn offset(&self) -> f32 {
        self.offset.round()
    }

    pub fn limit(&self) -> f32 {
        self.limit
    }

    /// To be called when the content changed. Stays where it is, as far as that is possible.
    pub fn set_limit(&mut self, limit: f32) {
        self.limit = limit.max(0.0);
        self.offset = self.offset.clamp(0.0, self.limit);
    }

    /// The finger moved by `by`, and the content with it.
    pub fn drag(&mut self, by: f32) {
        self.offset = (self.offset - by).clamp(0.0, self.limit);
        *self.held.get_or_insert(0.0) -= by;
    }

    /// The finger was lifted: glides on if it was fast.
    pub fn release(&mut self) {
        if self.held.take().is_none() || self.speed.abs() < STILL {
            self.speed = 0.0;
        }
    }

    /// Stops gliding. Returns whether it did glide.
    pub fn stop(&mut self) -> bool {
        self.held = None;
        std::mem::take(&mut self.speed) != 0.0
    }

    pub fn jump(&mut self, offset: f32) {
        self.stop();
        self.offset = offset.clamp(0.0, self.limit);
    }

    /// Returns whether it glided on.
    pub fn step(&mut self, elapsed: Duration) -> bool {
        let before = self.offset;
        let seconds = elapsed.as_secs_f32();
        if seconds <= 0.0 {
            return false;
        }
        if let Some(moved) = &mut self.held {
            // Half of the old speed smooths out touches that arrive unevenly.
            self.speed = (self.speed + std::mem::take(moved) / seconds) / 2.0;
        } else if self.speed != 0.0 {
            let wanted = self.offset + self.speed * seconds;
            self.offset = wanted.clamp(0.0, self.limit);
            self.speed *= (-BRAKING * seconds).exp();
            if self.offset != wanted || self.speed.abs() < STILL {
                self.speed = 0.0;
            }
        }
        self.offset != before
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STEP: Duration = Duration::from_millis(33);

    fn list() -> Scroll {
        let mut scroll = Scroll::default();
        scroll.set_limit(1000.0);
        scroll
    }

    #[test]
    fn stays_within_its_limits() {
        let mut scroll = list();
        scroll.drag(50.0);
        assert_eq!(scroll.offset(), 0.0);
        scroll.drag(-5000.0);
        assert_eq!(scroll.offset(), 1000.0);
        scroll.set_limit(300.0);
        assert_eq!(scroll.offset(), 300.0);
        scroll.set_limit(-5.0);
        assert_eq!(scroll.offset(), 0.0);
    }

    #[test]
    fn glides_on_and_comes_to_rest() {
        let mut scroll = list();
        for _ in 0..4 {
            scroll.drag(-10.0);
            assert!(!scroll.step(STEP), "the finger moved it");
        }
        scroll.release();
        assert!(scroll.step(STEP));
        assert!(scroll.offset() > 40.0);
        for _ in 0..200 {
            scroll.step(STEP);
        }
        assert!(!scroll.step(STEP));
        assert!(scroll.offset() < 1000.0);
        assert!(!scroll.stop(), "stands still by now");
    }

    #[test]
    fn a_finger_that_rested_before_it_was_lifted_does_not_throw() {
        let mut scroll = list();
        scroll.drag(-100.0);
        for _ in 0..12 {
            scroll.step(STEP);
        }
        scroll.release();
        scroll.step(STEP);
        assert_eq!(scroll.offset(), 100.0);
    }

    #[test]
    fn stops_under_the_finger_and_at_the_end() {
        let mut scroll = list();
        scroll.drag(-300.0);
        scroll.step(STEP);
        scroll.release();
        assert!(scroll.stop());
        scroll.drag(-600.0);
        scroll.step(STEP);
        scroll.release();
        scroll.step(STEP);
        assert_eq!(scroll.offset(), 1000.0);
        assert!(!scroll.stop());
    }

    #[test]
    fn a_step_without_time_changes_nothing() {
        let mut scroll = list();
        scroll.drag(-10.0);
        scroll.step(Duration::ZERO);
        scroll.release();
        assert_eq!(scroll.offset(), 10.0);
    }
}
