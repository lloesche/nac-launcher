//! The list of the two pages with settings: a heading, rows, and room for a button below.

use nac_app::{Align, Canvas, Shape};

use super::geometry::{HEIGHT, MIDDLE, Rect, WIDTH};
use super::icons::Icon;
use super::list::{Layout, List};
use super::look::{self, ACCENT, BACKGROUND, BAR, PRIMARY, RULE, SECONDARY};
use super::scroll::Scroll;

pub const HEADER_HEIGHT: f32 = 66.0;
pub const ROW_HEIGHT: f32 = 72.0;
const PLACE: Rect = Rect::new(0.0, HEADER_HEIGHT, WIDTH, 4.0 * ROW_HEIGHT);

pub static ROWS: Layout =
    Layout { place: PLACE, pitch: ROW_HEIGHT, columns: 1, end: 0.0, middle: MIDDLE };

const ICON_X: f32 = 50.0;
const TITLE_X: f32 = 94.0;
const TITLE_BASELINE: f32 = 45.0;
const SEPARATOR: (f32, f32) = (28.0, 744.0);
const TRACK: Rect = Rect::new(789.0, PLACE.y + 5.0, 5.0, PLACE.height - 10.0);

/// The heading of a page, with a short text at its right end. The arrow back stands before it.
pub fn header(canvas: &mut Canvas, title: &str, detail: &str) {
    look::fill(canvas, Rect::new(0.0, 0.0, WIDTH, HEADER_HEIGHT), BAR);
    look::fill(canvas, Rect::new(0.0, HEADER_HEIGHT - 1.0, WIDTH, 1.0), RULE);
    look::title(canvas, title, (80.0, 45.0), 560.0, &look::label(29.0, PRIMARY));
    let style = look::label(21.0, SECONDARY).align(Align::Right);
    canvas.text(detail, (770.0, 44.0), &style);
}

/// Draws the whole page but for the button. `row` gets an entry and the upper edge of its row.
pub fn draw<T>(
    canvas: &mut Canvas,
    title: &str,
    list: &List<T>,
    empty: (&str, &str),
    row: impl Fn(&mut Canvas, &T, f32),
) {
    for index in list.visible() {
        let y = list.y(index);
        row(canvas, &list.items()[index], y);
        let (x, width) = SEPARATOR;
        look::fill(canvas, Rect::new(x, y + ROW_HEIGHT - 1.0, width, 1.0), RULE);
    }
    let below = Rect::new(0.0, PLACE.bottom(), WIDTH, HEIGHT - PLACE.bottom());
    look::fill(canvas, below, BACKGROUND);
    header(canvas, title, "");
    if list.scroll().limit() > 0.0 {
        scroll_bar(canvas, list.scroll());
    }
    list.draw_gap(canvas, empty);
}

/// The icon and the title at the left of a row.
pub fn name(canvas: &mut Canvas, y: f32, icon: Icon, title: &str, width: f32, enabled: bool) {
    icon.draw(canvas, (ICON_X, y + ROW_HEIGHT / 2.0), SECONDARY);
    let color = if enabled { PRIMARY } else { look::MUTED };
    look::title(canvas, title, (TITLE_X, y + TITLE_BASELINE), width, &look::label(25.0, color));
}

/// Four whole rows fit exactly, so without the bar nobody would look for a fifth.
fn scroll_bar(canvas: &mut Canvas, scroll: &Scroll) {
    let thumb = (TRACK.height * PLACE.height / (PLACE.height + scroll.limit())).max(24.0);
    let y = TRACK.y + (TRACK.height - thumb) * scroll.offset() / scroll.limit();
    let corner = TRACK.width / 2.0;
    canvas.fill(Shape::rectangle(TRACK.at(), TRACK.size(), corner), RULE);
    canvas.fill(Shape::rectangle((TRACK.x, y), (TRACK.width, thumb), corner), ACCENT);
}
