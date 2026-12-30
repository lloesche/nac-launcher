//! Something from the server that a page shows: not there yet, there, or failed.

use crate::plex::Failure;

/// A list that is loaded.
///
/// Once there, it is shown until a newer one comes: being asked for again, or failing then, doesn't
/// take it away.
#[derive(Debug)]
pub struct Load<T> {
    items: Option<Vec<T>>,
    fresh: bool,
    failure: Option<Failure>,
}

/// What a page shows instead of the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gap {
    Loading,
    Empty,
    Failed(Failure),
}

impl<T> Default for Load<T> {
    fn default() -> Self {
        Self { items: None, fresh: false, failure: None }
    }
}

impl<T> Load<T> {
    pub fn ready(items: Vec<T>) -> Self {
        Self { items: Some(items), fresh: true, failure: None }
    }

    /// Whether it has to be asked for. A failed one still has to: that is how it recovers by itself.
    pub fn wanted(&self) -> bool {
        !self.fresh
    }

    pub fn items(&self) -> &[T] {
        self.items.as_deref().unwrap_or_default()
    }

    /// What to show instead of the list, or `None` if there is one.
    pub fn gap(&self) -> Option<Gap> {
        match (&self.items, self.failure) {
            (Some(items), _) if items.is_empty() => Some(Gap::Empty),
            (Some(_), _) => None,
            (None, Some(why)) => Some(Gap::Failed(why)),
            (None, None) => Some(Gap::Loading),
        }
    }

    pub fn set(&mut self, items: Vec<T>) {
        *self = Self::ready(items);
    }

    pub fn fail(&mut self, why: Failure) {
        self.failure = Some(why);
    }

    /// The user wants it to be tried again.
    pub fn retry(&mut self) {
        if self.gap().is_some() {
            *self = Self::default();
        }
    }

    /// It may have changed meanwhile, so it is asked for again.
    pub fn outdate(&mut self) {
        self.fresh = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_stays_while_it_is_renewed() {
        let mut load = Load::ready(vec![1, 2]);
        load.outdate();
        assert!(load.wanted());
        load.fail(Failure::Offline);
        assert_eq!((load.items(), load.gap()), (&[1, 2][..], None));
        load.set(Vec::new());
        assert_eq!(load.gap(), Some(Gap::Empty));
        assert!(!load.wanted());
    }

    #[test]
    fn a_failed_one_is_still_wanted() {
        let mut load = Load::<u8>::default();
        assert_eq!(load.gap(), Some(Gap::Loading));
        load.fail(Failure::Offline);
        assert_eq!(load.gap(), Some(Gap::Failed(Failure::Offline)));
        assert!(load.wanted());
        load.retry();
        assert_eq!(load.gap(), Some(Gap::Loading));
    }
}
