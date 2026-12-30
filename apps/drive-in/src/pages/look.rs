//! Colours, and the parts that look the same on all pages.

use std::borrow::Cow;

use nac_app::{Align, Canvas, Color, Point, Shape, TextStyle};

use super::geometry::{HEIGHT, MIDDLE, Rect};
use super::gesture::Gesture;
use super::icons::Icon;
use super::load::Gap;
use super::pictures::Picture;
use crate::plex::Failure;

// The launcher's palette.
pub const BACKGROUND: Color = Color::rgb(0x101827);
pub const BAR: Color = Color::rgb(0x192b42);
pub const PRIMARY: Color = Color::rgb(0xf4faff);
pub const SECONDARY: Color = Color::rgb(0xadc4db);
pub const MUTED: Color = Color::rgb(0x63748a);
pub const RULE: Color = Color::rgb(0x38536e);
pub const ACCENT: Color = Color::rgb(0x69dcff);

/// For a server that has nothing to pin.
pub const NO_LIBRARY: (&str, &str) = ("No films or series", "This server has no library with any.");

const COVER_CORNER: f32 = 5.0;
const PROGRESS_HEIGHT: f32 = 4.0;

/// Text that stands on its point.
pub const fn label(size: f32, color: Color) -> TextStyle {
    TextStyle::new(size, color).on_baseline()
}

pub const fn centred(size: f32, color: Color) -> TextStyle {
    label(size, color).align(Align::Center)
}

pub fn fill(canvas: &mut Canvas, rect: Rect, color: Color) {
    canvas.fill(Shape::rectangle(rect.at(), rect.size(), 0.0), color);
}

/// Draws a text that comes from the server, shortened if it is wider than `width`.
pub fn title(canvas: &mut Canvas, text: &str, at: Point, width: f32, style: &TextStyle) {
    canvas.text(&shortened(text, width, style), at, style);
}

/// Looks only at as many characters as fit, however long the text is.
fn shortened<'a>(text: &'a str, width: f32, style: &TextStyle) -> Cow<'a, str> {
    let room = width - style.width("…");
    let (mut used, mut fitting) = (0.0, 0);
    let mut buffer = [0; 4];
    for (start, letter) in text.char_indices() {
        used += style.width(letter.encode_utf8(&mut buffer));
        if used > width {
            return Cow::Owned(format!("{}…", text[..fitting].trim_end()));
        }
        if used <= room {
            fitting = start + letter.len_utf8();
        }
    }
    Cow::Borrowed(text)
}

/// "1 season", "3 seasons".
pub fn seasons(count: usize) -> String {
    format!("{count} season{}", if count == 1 { "" } else { "s" })
}

pub fn button(canvas: &mut Canvas, rect: Rect, text: &str, enabled: bool) {
    let (back, front) = if enabled { (ACCENT, BACKGROUND) } else { (BAR, MUTED) };
    canvas.fill(Shape::rectangle(rect.at(), rect.size(), 6.0), back);
    let (x, y) = rect.centre();
    canvas.text(text, (x, y + 8.0), &centred(23.0, front));
}

pub fn tick(canvas: &mut Canvas, (x, y): Point) {
    canvas.stroke(
        Shape::line(&[(x - 7.0, y), (x - 2.0, y + 5.0), (x + 7.0, y - 5.0)]),
        2.5,
        ACCENT,
    );
}

/// Points to the right: there is more.
pub fn chevron(canvas: &mut Canvas, (x, y): Point, color: Color) {
    canvas.stroke(Shape::line(&[(x - 4.0, y - 7.0), (x + 4.0, y), (x - 4.0, y + 7.0)]), 2.0, color);
}

/// A cover or still with rounded corners, or its place while there is none.
pub fn picture(canvas: &mut Canvas, rect: Rect, picture: Picture<'_>) {
    match picture {
        Picture::Ready(image) => {
            canvas.image(image, rect.at(), rect.size());
            round_off(canvas, rect);
        }
        Picture::Loading => place(canvas, rect),
        Picture::Missing => {
            place(canvas, rect);
            Icon::Picture.draw(canvas, rect.centre(), MUTED);
        }
    }
}

fn place(canvas: &mut Canvas, rect: Rect) {
    canvas.fill(Shape::rectangle(rect.at(), rect.size(), COVER_CORNER), BAR);
}

/// The canvas can't cut a picture to a shape, so the background is painted over its corners.
fn round_off(canvas: &mut Canvas, rect: Rect) {
    const R: f32 = COVER_CORNER;
    /// Along a quarter of a circle: 0, 30, 60 and 90 degrees.
    const ARC: [Point; 4] = [(1.0, 0.0), (0.866, 0.5), (0.5, 0.866), (0.0, 1.0)];
    for (corner, right, down) in [
        (rect.at(), 1.0, 1.0),
        ((rect.right(), rect.y), -1.0, 1.0),
        ((rect.x, rect.bottom()), 1.0, -1.0),
        ((rect.right(), rect.bottom()), -1.0, -1.0),
    ] {
        let mut points = [corner; 5];
        for (point, (cos, sin)) in points[1..].iter_mut().zip(ARC) {
            *point = (corner.0 + right * R * (1.0 - cos), corner.1 + down * R * (1.0 - sin));
        }
        canvas.fill(Shape::polygon(&points), BACKGROUND);
    }
}

/// How far it was watched, at the lower edge of its picture.
pub fn progress(canvas: &mut Canvas, picture: Rect, percent: u8) {
    let y = picture.bottom() - PROGRESS_HEIGHT;
    let done = picture.width * f32::from(percent.min(100)) / 100.0;
    fill(canvas, Rect::new(picture.x, y, picture.width, PROGRESS_HEIGHT), RULE);
    fill(canvas, Rect::new(picture.x, y, done, PROGRESS_HEIGHT), ACCENT);
}

/// What stands in the middle of a page that has nothing to show. `x` is the middle.
pub fn gap(canvas: &mut Canvas, x: f32, gap: Gap, empty: (&str, &str)) {
    let (headline, detail) = match gap {
        Gap::Loading => {
            canvas.text("Loading…", (x, 233.0), &centred(25.0, SECONDARY));
            return;
        }
        Gap::Empty => empty,
        Gap::Failed(why) => {
            Icon::NoConnection.draw(canvas, (x, 164.0), SECONDARY);
            failure(why)
        }
    };
    canvas.text(headline, (x, 233.0), &centred(31.0, PRIMARY));
    canvas.text(detail, (x, 269.0), &centred(21.0, SECONDARY));
    button(canvas, retry_button(x), "Try again", true);
}

fn failure(why: Failure) -> (&'static str, &'static str) {
    match why {
        Failure::Offline => ("No connection", "There is no internet connection at the moment."),
        Failure::ServerUnreachable => ("Server not reachable", "Is the media server switched on?"),
        Failure::Unexpected => ("That didn't work", "The media server sent something unexpected."),
    }
}

/// Whether "Try again" was tapped on a page with [`gap`].
pub fn retry_tapped(x: f32, gap: Gap, gesture: Gesture) -> bool {
    gap != Gap::Loading && matches!(gesture, Gesture::Tap(at) if retry_button(x).contains(at))
}

const fn retry_button(x: f32) -> Rect {
    Rect::new(x - 81.0, 300.0, 162.0, 58.0)
}

/// A short message over the lower part of any page.
pub fn notice(canvas: &mut Canvas, text: &str) {
    const BOX: Rect = Rect::new(MIDDLE - 180.0, HEIGHT - 86.0, 360.0, 60.0);
    let shape = Shape::rectangle(BOX.at(), BOX.size(), 8.0);
    canvas.fill(shape, BAR);
    canvas.stroke(shape, 2.0, ACCENT);
    let (x, y) = BOX.centre();
    canvas.text(text, (x, y + 8.0), &centred(23.0, PRIMARY));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_titles_are_shortened_to_their_room() {
        let style = label(18.0, PRIMARY);
        assert_eq!(shortened("Corsa 74", 97.0, &style), "Corsa 74");
        for text in
            ["A very long title that goes on", "Ünïcödé títlès, tóo, añd móre", "WWWWWWWWWWWWWW"]
        {
            let short = shortened(text, 97.0, &style);
            assert!(short.ends_with('…') && !short.ends_with(" …"), "{short}");
            assert!(style.width(&short) <= 97.0, "{short}");
        }
    }

    #[test]
    fn a_text_that_just_fits_is_left_alone() {
        let style = label(18.0, PRIMARY);
        let text = "Exactly this";
        assert_eq!(shortened(text, style.width(text) + 0.01, &style), text);
    }
}
