//! Loads pictures in the size they are shown in, and keeps those shown last.

use std::collections::VecDeque;
use std::mem::take;
use std::time::Instant;

use nac_app::catch_panic;
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

use super::api::{Api, Trouble, encoded};
use super::desk::{Desk, Pauses};
use super::route::Route;
use super::{Image, PictureId};

const CACHE_BYTES: usize = 16 * 1024 * 1024;
/// More than any picture that covers the screen, less than would strain the memory.
const MAX_PIXELS: usize = 1_000_000;

pub fn run(api: &Api, desk: &Desk) {
    while let Some(task) = desk.picture_task() {
        let result = load(api, &task.route, &task.id);
        if let Err(trouble @ (Trouble::Lost | Trouble::Denied)) = result {
            desk.lost(&task.route, trouble, false);
        }
        desk.picture_done(task, result);
    }
}

/// `None` if the server has no picture or it can't be read, an error if asking again may help.
fn load(api: &Api, route: &Route, id: &PictureId) -> Result<Option<Image>, Trouble> {
    if id.path.is_empty() || id.width == 0 || id.height == 0 {
        return Ok(None);
    }
    // `minSize` fills the whole size and lets the picture stick out on two sides.
    let path = format!(
        "/photo/:/transcode?width={}&height={}&minSize=1&upscale=1&format=jpg&quality=85&url={}",
        id.width,
        id.height,
        encoded(&id.path)
    );
    match api.picture(route, &path) {
        // A damaged file must not end the app, even if the decoder trips over it.
        Ok(jpeg) => Ok(catch_panic(|| decode(&jpeg, id.width, id.height)).flatten()),
        Err(Trouble::Status(404) | Trouble::Garbled) => Ok(None),
        Err(trouble) => Err(trouble),
    }
}

/// Decodes the picture and cuts off what sticks out of the size, the same on both sides.
fn decode(jpeg: &[u8], width: u16, height: u16) -> Option<Image> {
    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(jpeg), options);
    decoder.decode_headers().ok()?;
    let (full_width, full_height) = decoder.dimensions()?;
    if full_width.checked_mul(full_height)? > MAX_PIXELS {
        return None;
    }
    let rgb = decoder.decode().ok()?;

    let width = full_width.min(width.into());
    let height = full_height.min(height.into());
    let (left, top) = ((full_width - width) / 2, (full_height - height) / 2);
    let cut: Vec<u8> = rgb
        .chunks_exact(full_width * 3)
        .skip(top)
        .take(height)
        .flat_map(|row| &row[left * 3..(left + width) * 3])
        .copied()
        .collect();
    Image::from_rgb(u32::try_from(width).ok()?, u32::try_from(height).ok()?, &cut).ok()
}

/// Which pictures to load, in which order, and those that were loaded before.
#[derive(Default)]
pub struct Pictures {
    waiting: VecDeque<Job>,
    loading: Vec<Job>,
    cache: Cache,
}

struct Job {
    id: PictureId,
    failures: usize,
    /// Not to be tried before.
    due: Option<Instant>,
    wanted: bool,
}

impl Pictures {
    /// Replaces the list of wanted pictures. Returns those that are there already.
    pub fn want(&mut self, ids: Vec<PictureId>) -> Vec<(PictureId, Image)> {
        for job in &mut self.loading {
            job.wanted = ids.contains(&job.id);
        }
        let mut before = take(&mut self.waiting);
        let mut there = Vec::new();
        for id in ids {
            if let Some(image) = self.cache.get(&id) {
                there.push((id, image));
            } else if !self.loading.iter().chain(&self.waiting).any(|job| job.id == id) {
                // One that has failed keeps its pause, however often it is asked for.
                let known = before.iter().position(|job| job.id == id);
                let job = known.and_then(|at| before.remove(at));
                self.waiting.push_back(job.unwrap_or(Job {
                    id,
                    failures: 0,
                    due: None,
                    wanted: true,
                }));
            }
        }
        there
    }

    /// The next one to load; [`loaded`](Self::loaded) or [`failed`](Self::failed) must follow.
    pub fn next(&mut self, now: Instant) -> Option<PictureId> {
        let at = self.waiting.iter().position(|job| job.due.is_none_or(|due| due <= now))?;
        let job = self.waiting.remove(at)?;
        let id = job.id.clone();
        self.loading.push(job);
        Some(id)
    }

    /// When a pause ends, if all that wait have one.
    pub fn next_due(&self) -> Option<Instant> {
        self.waiting.iter().filter_map(|job| job.due).min()
    }

    pub fn loaded(&mut self, id: &PictureId, image: Option<&Image>) {
        self.take_loading(id);
        if let Some(image) = image {
            self.cache.put(id.clone(), image.clone());
        }
    }

    /// If it is still wanted, it is tried again after a pause.
    pub fn failed(&mut self, id: &PictureId, now: Instant, pauses: Pauses) {
        if let Some(mut job) = self.take_loading(id)
            && job.wanted
        {
            job.failures += 1;
            job.due = Some(now + pauses.after(job.failures));
            self.waiting.push_front(job);
        }
    }

    fn take_loading(&mut self, id: &PictureId) -> Option<Job> {
        let at = self.loading.iter().position(|job| job.id == *id)?;
        Some(self.loading.swap_remove(at))
    }
}

/// The pictures used last, the oldest first.
#[derive(Default)]
struct Cache {
    entries: VecDeque<(PictureId, Image)>,
    bytes: usize,
}

impl Cache {
    fn get(&mut self, id: &PictureId) -> Option<Image> {
        let at = self.entries.iter().position(|(cached, _)| cached == id)?;
        let entry = self.entries.remove(at)?;
        let image = entry.1.clone();
        self.entries.push_back(entry);
        Some(image)
    }

    fn put(&mut self, id: PictureId, image: Image) {
        self.bytes += bytes(&image);
        self.entries.push_back((id, image));
        while self.bytes > CACHE_BYTES
            && let Some((_, oldest)) = self.entries.pop_front()
        {
            self.bytes -= bytes(&oldest);
        }
    }
}

/// An [`Image`] holds four bytes for each pixel.
fn bytes(image: &Image) -> usize {
    let (width, height) = image.size();
    width as usize * height as usize * 4
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::plex::tests::jpeg;

    fn id(path: &str) -> PictureId {
        PictureId { path: path.into(), width: 200, height: 300 }
    }

    fn image(width: u32, height: u32) -> Image {
        Image::from_rgb(width, height, &vec![0; (width * height * 3) as usize]).unwrap()
    }

    #[test]
    fn a_picture_is_cut_to_the_size() {
        assert_eq!(decode(&jpeg(24, 16), 16, 16).unwrap().size(), (16, 16));
        assert_eq!(decode(&jpeg(16, 24), 16, 16).unwrap().size(), (16, 16));
        assert_eq!(decode(&jpeg(16, 16), 16, 16).unwrap().size(), (16, 16));
        assert!(decode(b"<html>", 16, 16).is_none());
        assert!(decode(&jpeg(4096, 4096), 16, 16).is_none());
    }

    #[test]
    fn a_new_list_replaces_the_one_before() {
        let mut pictures = Pictures::default();
        let now = Instant::now();
        assert!(pictures.want(vec![id("a"), id("b"), id("b"), id("c")]).is_empty());
        assert_eq!(pictures.next(now), Some(id("a")));
        pictures.want(vec![id("d"), id("a"), id("b")]);
        assert_eq!(pictures.next(now), Some(id("d")));
        assert_eq!(pictures.next(now), Some(id("b")));
        assert_eq!(pictures.next(now), None);

        let image = image(200, 300);
        pictures.loaded(&id("a"), Some(&image));
        assert_eq!(pictures.want(vec![id("a")]), [(id("a"), image)]);
    }

    #[test]
    fn a_failed_picture_waits_longer_each_time_while_it_is_wanted() {
        const PAUSES: Pauses =
            Pauses { first: &[Duration::from_secs(1)], then: Duration::from_secs(9) };
        let mut pictures = Pictures::default();
        let mut now = Instant::now();
        pictures.want(vec![id("a"), id("b")]);
        for pause in [1, 9, 9] {
            assert_eq!(pictures.next(now), Some(id("a")));
            pictures.failed(&id("a"), now, PAUSES);
            // To ask again doesn't end the pause.
            pictures.want(vec![id("a")]);
            assert_eq!(pictures.next(now), None);
            now += Duration::from_secs(pause);
            assert_eq!(pictures.next_due(), Some(now));
        }

        assert_eq!(pictures.next(now), Some(id("a")));
        pictures.want(vec![]);
        pictures.failed(&id("a"), now, PAUSES);
        assert_eq!(pictures.next_due(), None);
    }

    #[test]
    fn the_cache_drops_what_was_not_used_for_longest() {
        let mut cache = Cache::default();
        let one_mib = image(512, 512);
        for n in 0..16 {
            cache.put(id(&n.to_string()), one_mib.clone());
        }
        assert!(cache.get(&id("0")).is_some());
        cache.put(id("16"), one_mib);
        assert!(cache.get(&id("0")).is_some());
        assert!(cache.get(&id("1")).is_none());
        assert_eq!((cache.entries.len(), cache.bytes), (16, CACHE_BYTES));
    }
}
