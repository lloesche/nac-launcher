//! Asks the server for what the page needs: once, again after a failure, and never forever.

use std::time::Duration;

use crate::plex::Request;

/// After a failure, the same is tried again by itself.
const PAUSE: Duration = Duration::from_secs(10);
/// The connection has shorter limits of its own; this one only makes sure that no page waits
/// forever if an answer is lost.
const PATIENCE: Duration = Duration::from_secs(120);

/// The one request whose answer is waited for.
#[derive(Default)]
pub struct Asking {
    asked: Option<Request>,
    waited: Duration,
    pause: Duration,
}

/// What to do now.
#[derive(Debug, PartialEq, Eq)]
pub enum Next {
    Nothing,
    Send(Request),
    /// There was no answer at all.
    GiveUp,
}

impl Asking {
    /// `need` is what is missing now, the same at each step until it has come.
    pub fn step(&mut self, need: Option<Request>, elapsed: Duration) -> Next {
        self.pause = self.pause.saturating_sub(elapsed);
        if !self.pause.is_zero() {
            return Next::Nothing;
        }
        if need != self.asked {
            self.waited = Duration::ZERO;
            self.asked.clone_from(&need);
            return need.map_or(Next::Nothing, Next::Send);
        }
        if need.is_some() {
            self.waited += elapsed;
            if self.waited >= PATIENCE {
                self.failed();
                return Next::GiveUp;
            }
        }
        Next::Nothing
    }

    pub fn is_waiting_for(&self, request: &Request) -> bool {
        self.asked.as_ref() == Some(request)
    }

    pub fn failed(&mut self) {
        self.asked = None;
        self.pause = PAUSE;
    }

    /// The user did something: no reason to wait any longer before trying again.
    pub fn hurry(&mut self) {
        self.pause = Duration::ZERO;
    }

    /// Asks again, even if an answer is still to come.
    pub fn restart(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STEP: Duration = Duration::from_secs(1);

    #[test]
    fn asks_once_and_again_after_a_pause() {
        let mut asking = Asking::default();
        let need = Some(Request::Servers);
        assert_eq!(asking.step(need.clone(), STEP), Next::Send(Request::Servers));
        assert_eq!(asking.step(need.clone(), STEP), Next::Nothing);
        asking.failed();
        for _ in 0..9 {
            assert_eq!(asking.step(need.clone(), STEP), Next::Nothing);
        }
        assert_eq!(asking.step(need.clone(), STEP), Next::Send(Request::Servers));
        asking.failed();
        asking.hurry();
        assert_eq!(asking.step(need, STEP), Next::Send(Request::Servers));
    }

    #[test]
    fn gives_up_when_no_answer_ever_comes() {
        let mut asking = Asking::default();
        let need = Some(Request::Libraries);
        asking.step(need.clone(), STEP);
        let steps = (0..500).find(|_| asking.step(need.clone(), STEP) == Next::GiveUp);
        assert_eq!(steps, Some(119));
    }

    #[test]
    fn what_was_replaced_is_asked_for_again() {
        let mut asking = Asking::default();
        let items = |library: &str| Request::Items { library: library.into() };
        for library in ["1", "2", "1"] {
            assert_eq!(asking.step(Some(items(library)), STEP), Next::Send(items(library)));
        }
        assert_eq!(asking.step(None, STEP), Next::Nothing);
        assert_eq!(asking.step(Some(items("1")), STEP), Next::Send(items("1")));
    }
}
