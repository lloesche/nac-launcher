//! The covers and stills in memory: those that are seen, and those that will be soon.

use std::collections::HashMap;

use nac_app::{Image, Size};

use crate::plex::{Item, PictureId, Request};

/// What a page would like to have.
#[derive(Default)]
pub struct Wanted {
    /// To be loaded, the most important ones first.
    load: Vec<PictureId>,
    /// Near enough to be kept if they are there.
    keep: Vec<PictureId>,
}

impl Wanted {
    pub fn load<'a>(&mut self, items: impl IntoIterator<Item = &'a Item>, size: Size) {
        self.load.extend(items.into_iter().filter_map(|item| id(item, size)));
    }

    pub fn keep<'a>(&mut self, items: impl IntoIterator<Item = &'a Item>, size: Size) {
        self.keep.extend(items.into_iter().filter_map(|item| id(item, size)));
    }

    /// The same, for a page that is behind the one on show: it may come back.
    pub fn behind(mut self) -> Self {
        self.keep.append(&mut self.load);
        self
    }

    pub fn append(&mut self, mut other: Self) {
        self.load.append(&mut other.load);
        self.keep.append(&mut other.keep);
    }
}

fn id(item: &Item, (width, height): Size) -> Option<PictureId> {
    let path = item.picture.clone()?;
    Some(PictureId { path, width: width as u16, height: height as u16 })
}

/// How a picture stands.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Picture<'a> {
    Loading,
    /// There is none, or it can't be read.
    Missing,
    Ready(&'a Image),
}

#[derive(Default)]
pub struct Pictures {
    /// `None`: the server has no such picture.
    loaded: HashMap<PictureId, Option<Image>>,
    /// Asked for and not there yet.
    pending: Vec<PictureId>,
    /// Those to be asked for, if they aren't the same as `pending`.
    missing: Vec<PictureId>,
}

impl Pictures {
    pub fn get(&self, item: &Item, size: Size) -> Picture<'_> {
        let Some(id) = id(item, size) else {
            return Picture::Missing;
        };
        match self.loaded.get(&id) {
            None => Picture::Loading,
            Some(None) => Picture::Missing,
            Some(Some(image)) => Picture::Ready(image),
        }
    }

    /// Takes over what the page wants now, and drops what is far away from that.
    pub fn want(&mut self, wanted: Wanted) {
        self.loaded.retain(|id, _| wanted.load.contains(id) || wanted.keep.contains(id));
        self.missing.clear();
        for id in wanted.load {
            // The same film can be on two shelves.
            if !self.loaded.contains_key(&id) && !self.missing.contains(&id) {
                self.missing.push(id);
            }
        }
    }

    /// What has to be sent, if anything changed since the last request.
    pub fn request(&mut self) -> Option<Request> {
        (self.missing != self.pending).then(|| {
            self.pending.clone_from(&self.missing);
            Request::Pictures(self.pending.clone())
        })
    }

    /// A picture that came too late, for a place that is long gone, isn't kept.
    pub fn arrived(&mut self, id: PictureId, image: Option<Image>) {
        self.pending.retain(|pending| *pending != id);
        if let Some(at) = self.missing.iter().position(|missing| *missing == id) {
            self.missing.remove(at);
            self.loaded.insert(id, image);
        }
    }

    /// Keeps nothing. The request that says so follows, if something was still to come.
    pub fn clear(&mut self) {
        self.loaded.clear();
        self.missing.clear();
    }

    #[cfg(test)]
    pub fn count(&self) -> usize {
        self.loaded.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: Size = (88.0, 132.0);

    fn items(range: std::ops::Range<usize>) -> Vec<Item> {
        range.map(|n| Item { picture: Some(n.to_string()), ..Item::default() }).collect()
    }

    fn wanted(load: &[Item], keep: &[Item]) -> Wanted {
        let mut wanted = Wanted::default();
        wanted.load(load, SIZE);
        wanted.keep(keep, SIZE);
        wanted
    }

    fn asked(pictures: &mut Pictures) -> Option<Vec<String>> {
        match pictures.request()? {
            Request::Pictures(ids) => Some(ids.into_iter().map(|id| id.path).collect()),
            other => panic!("{other:?}"),
        }
    }

    fn arrive(pictures: &mut Pictures, path: &str) {
        let image = Image::from_rgb(1, 1, &[1, 2, 3]).unwrap();
        pictures.arrived(PictureId { path: path.into(), width: 88, height: 132 }, Some(image));
    }

    #[test]
    fn asks_only_for_changes_and_only_for_what_is_missing() {
        let mut pictures = Pictures::default();
        pictures.want(wanted(&items(0..3), &[]));
        assert_eq!(asked(&mut pictures).unwrap(), ["0", "1", "2"]);
        assert_eq!(asked(&mut pictures), None);
        arrive(&mut pictures, "1");
        pictures.want(wanted(&items(0..3), &[]));
        assert_eq!(asked(&mut pictures), None);
        pictures.want(wanted(&items(1..4), &[]));
        assert_eq!(asked(&mut pictures).unwrap(), ["2", "3"]);
    }

    #[test]
    fn drops_what_is_far_away_and_what_comes_too_late() {
        let mut pictures = Pictures::default();
        pictures.want(wanted(&items(0..2), &[]));
        pictures.request();
        arrive(&mut pictures, "0");
        arrive(&mut pictures, "1");
        pictures.want(wanted(&items(5..6), &items(1..2)));
        assert_eq!(pictures.count(), 1);
        arrive(&mut pictures, "0");
        assert_eq!(pictures.count(), 1);
    }

    #[test]
    fn takes_back_what_is_not_needed_any_more() {
        let mut pictures = Pictures::default();
        pictures.want(wanted(&items(0..1), &[]));
        pictures.request();
        pictures.clear();
        assert_eq!(asked(&mut pictures).unwrap(), Vec::<String>::new());
        assert_eq!(asked(&mut pictures), None);
    }

    #[test]
    fn a_picture_on_two_shelves_is_loaded_once() {
        let mut pictures = Pictures::default();
        let twice = [items(0..1), items(0..1)].concat();
        pictures.want(wanted(&twice, &[]));
        assert_eq!(asked(&mut pictures).unwrap(), ["0"]);
    }
}
