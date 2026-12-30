//! Layout, cropped leaf artwork, and vector rendering for Light Foot (768×400 full and 384×400
//! half).

use std::sync::OnceLock;

use nac_app::{Align, Canvas, Car, Color, Image, Point, Shape, Size, TextStyle, number, signal};

use crate::meter::{Band, CoastHint, EcoMeter, coast_hint, segments_lit};

const BG: Color = Color::rgb(0x101827);
const PRIMARY: Color = Color::rgb(0xf4faff);
const SECONDARY: Color = Color::rgb(0xadc4db);
const RULE: Color = Color::rgb(0x38536e);
const ARC_TRACK: Color = Color::rgb(0x2a4456);
const MINT: Color = Color::rgb(0x72efbd);
const BLUE: Color = Color::rgb(0x69dcff);
const AMBER: Color = Color::rgb(0xffb46f);

/// Palette colour per [`Band`] (`[Firm, Steady, Gentle]`), indexed by `band as usize`.
const BAND_COLORS: [Color; 3] = [AMBER, BLUE, MINT];

const SEGMENT_COUNT: usize = 10;
const ARC_START_DEG: f32 = 144.0;
const ARC_SWEEP_DEG: f32 = 18.0;
const ARC_STEP_DEG: f32 = 26.0;
const COAST_STROKE_WIDTH: f32 = 4.0;
const FULL_WIDTH_THRESHOLD: f32 = 576.0;

struct LeafAssets {
    /// Cropped leaf images per [`Band`] (`[Firm, Steady, Gentle]`).
    full: [Image; 3],
    half: [Image; 3],
}

static LEAVES: OnceLock<LeafAssets> = OnceLock::new();

fn decode(bytes: &'static [u8], name: &str) -> Image {
    Image::from_png(bytes).unwrap_or_else(|e| panic!("embedded asset {name} is invalid: {e}"))
}

macro_rules! load_leaves {
    ($dir:literal) => {
        [
            decode(
                include_bytes!(concat!("../assets/", $dir, "/leaf-amber.png")),
                concat!($dir, "/leaf-amber.png"),
            ),
            decode(
                include_bytes!(concat!("../assets/", $dir, "/leaf-blue.png")),
                concat!($dir, "/leaf-blue.png"),
            ),
            decode(
                include_bytes!(concat!("../assets/", $dir, "/leaf-mint.png")),
                concat!($dir, "/leaf-mint.png"),
            ),
        ]
    };
}

fn leaves() -> &'static LeafAssets {
    LEAVES.get_or_init(|| LeafAssets { full: load_leaves!("full"), half: load_leaves!("half") })
}

struct StaticLabel {
    text: &'static str,
    at: Point,
    px: f32,
}

struct TextSlot {
    at: Point,
    px: f32,
}

struct Layout {
    pivot: Point,
    arc_radius: f32,
    arc_width: f32,
    leaf_at: Point,
    leaf_size: Size,
    coast_at: Point,
    adjective: TextSlot,
    gauge_unknown: TextSlot,
    now: TextSlot,
    trip: TextSlot,
    range: TextSlot,
    trip_score: TextSlot,
    coast_text: TextSlot,
    coast_unknown: TextSlot,
    rules: &'static [(Point, Size)],
    labels: &'static [StaticLabel],
}

const FULL_LAYOUT: Layout = Layout {
    pivot: (181.0, 173.0),
    arc_radius: 136.0,
    arc_width: 13.0,
    leaf_at: (122.0, 118.0),
    leaf_size: (116.0, 111.0),
    coast_at: (299.0, 350.0),
    adjective: TextSlot { at: (181.0, 291.32), px: 41.0 },
    gauge_unknown: TextSlot { at: (181.0, 187.0), px: 52.0 },
    now: TextSlot { at: (457.0, 119.0), px: 52.0 },
    trip: TextSlot { at: (661.0, 119.0), px: 52.0 },
    range: TextSlot { at: (457.0, 271.0), px: 52.0 },
    trip_score: TextSlot { at: (661.0, 271.0), px: 52.0 },
    coast_text: TextSlot { at: (405.0, 370.0), px: 29.0 },
    coast_unknown: TextSlot { at: (384.0, 370.0), px: 29.0 },
    rules: &[
        ((351.0, 36.0), (1.0, 260.0)),
        ((367.0, 170.0), (380.0, 1.0)),
        ((559.0, 42.0), (1.0, 110.0)),
        ((559.0, 190.0), (1.0, 102.0)),
        ((20.0, 320.0), (728.0, 1.0)),
    ],
    labels: &[
        StaticLabel { text: "Now", at: (457.0, 62.0), px: 23.0 },
        StaticLabel { text: "L/100 km", at: (457.0, 149.0), px: 20.0 },
        StaticLabel { text: "Trip", at: (661.0, 62.0), px: 23.0 },
        StaticLabel { text: "L/100 km", at: (661.0, 149.0), px: 20.0 },
        StaticLabel { text: "Range", at: (457.0, 214.0), px: 23.0 },
        StaticLabel { text: "km", at: (457.0, 301.0), px: 20.0 },
        StaticLabel { text: "Trip score", at: (661.0, 214.0), px: 23.0 },
        StaticLabel { text: "/100", at: (661.0, 301.0), px: 20.0 },
    ],
};

const HALF_LAYOUT: Layout = Layout {
    pivot: (98.0, 102.0),
    arc_radius: 76.0,
    arc_width: 8.0,
    leaf_at: (65.0, 71.0),
    leaf_size: (65.0, 62.0),
    coast_at: (107.0, 355.0),
    adjective: TextSlot { at: (98.0, 168.12), px: 26.0 },
    gauge_unknown: TextSlot { at: (98.0, 116.0), px: 52.0 },
    now: TextSlot { at: (96.0, 277.0), px: 52.0 },
    trip: TextSlot { at: (288.0, 277.0), px: 52.0 },
    range: TextSlot { at: (259.0, 161.0), px: 37.0 },
    trip_score: TextSlot { at: (259.0, 86.0), px: 37.0 },
    coast_text: TextSlot { at: (213.0, 375.0), px: 29.0 },
    coast_unknown: TextSlot { at: (192.0, 375.0), px: 29.0 },
    rules: &[
        ((16.0, 190.0), (352.0, 1.0)),
        ((192.0, 202.0), (1.0, 115.0)),
        ((16.0, 333.0), (352.0, 1.0)),
    ],
    labels: &[
        StaticLabel { text: "Trip score", at: (282.0, 44.0), px: 21.0 },
        StaticLabel { text: "/100", at: (340.0, 84.0), px: 19.0 },
        StaticLabel { text: "Range", at: (282.0, 119.0), px: 21.0 },
        StaticLabel { text: "km", at: (340.0, 159.0), px: 19.0 },
        StaticLabel { text: "Now", at: (96.0, 223.0), px: 21.0 },
        StaticLabel { text: "L/100 km", at: (96.0, 309.0), px: 20.0 },
        StaticLabel { text: "Trip", at: (288.0, 223.0), px: 21.0 },
        StaticLabel { text: "L/100 km", at: (288.0, 309.0), px: 20.0 },
    ],
};

fn view_for(canvas: &Canvas) -> (&'static Layout, &'static [Image; 3]) {
    let all = leaves();
    if canvas.size().0 >= FULL_WIDTH_THRESHOLD {
        (&FULL_LAYOUT, &all.full)
    } else {
        (&HALF_LAYOUT, &all.half)
    }
}

fn draw_arc_segments(canvas: &mut Canvas, layout: &Layout, count: usize, color: Color) {
    for i in 0..count {
        let from = ARC_START_DEG + i as f32 * ARC_STEP_DEG;
        canvas.stroke(
            Shape::arc(layout.pivot, layout.arc_radius, from, ARC_SWEEP_DEG),
            layout.arc_width,
            color,
        );
    }
}

fn draw_coast_symbol(canvas: &mut Canvas, at: Point) {
    let (x, y) = at;
    let first = [(x, y), (x + 10.0, y + 11.0), (x, y + 22.0)];
    let second = [(x + 15.0, y), (x + 25.0, y + 11.0), (x + 15.0, y + 22.0)];
    canvas.stroke(Shape::line(&first), COAST_STROKE_WIDTH, MINT);
    canvas.stroke(Shape::line(&second), COAST_STROKE_WIDTH, MINT);
}

fn draw_centered_text(canvas: &mut Canvas, text: &str, at: Point, style: TextStyle) {
    canvas.text(text, at, &style.align(Align::Center).on_baseline());
}

/// Static background, arc track, divider rules, and fixed labels cached once per canvas size.
fn draw_still(canvas: &mut Canvas) {
    let (layout, _) = view_for(canvas);
    canvas.fill(Shape::rectangle((0.0, 0.0), canvas.size(), 0.0), BG);
    draw_arc_segments(canvas, layout, SEGMENT_COUNT, ARC_TRACK);
    for &(at, size) in layout.rules {
        canvas.fill(Shape::rectangle(at, size, 0.0), RULE);
    }
    for label in layout.labels {
        draw_centered_text(canvas, label.text, label.at, TextStyle::new(label.px, SECONDARY));
    }
}

fn draw_readout(canvas: &mut Canvas, slot: &TextSlot, value: Option<f32>, decimals: usize) {
    let text = number(value, decimals);
    let color = if value.is_some() { PRIMARY } else { SECONDARY };
    draw_centered_text(canvas, &text, slot.at, TextStyle::readout(slot.px, color));
}

/// Renders the entire Light Foot dashboard onto `canvas`.
pub(crate) fn render(meter: &EcoMeter, car: &Car, canvas: &mut Canvas) {
    canvas.still(draw_still);

    let (layout, view_leaves) = view_for(canvas);

    if let Some(gentleness) = meter.gentleness_now() {
        let band = Band::from_gentleness(gentleness);
        let idx = band as usize;
        draw_arc_segments(canvas, layout, segments_lit(gentleness), BAND_COLORS[idx]);
        canvas.image(&view_leaves[idx], layout.leaf_at, layout.leaf_size);
        draw_centered_text(
            canvas,
            band.label(),
            layout.adjective.at,
            TextStyle::new(layout.adjective.px, BAND_COLORS[idx]),
        );
    } else {
        draw_centered_text(
            canvas,
            "--",
            layout.gauge_unknown.at,
            TextStyle::readout(layout.gauge_unknown.px, SECONDARY),
        );
    }

    draw_readout(canvas, &layout.now, car.get(signal::CONSUMPTION_L_PER_100KM), 1);
    draw_readout(canvas, &layout.trip, car.get(signal::TRIP_CONSUMPTION_L_PER_100KM), 1);
    draw_readout(canvas, &layout.range, car.get(signal::RANGE_KM), 0);
    draw_readout(canvas, &layout.trip_score, meter.trip_score(), 0);

    match coast_hint(car) {
        CoastHint::Active => {
            draw_coast_symbol(canvas, layout.coast_at);
            draw_centered_text(
                canvas,
                "Coasting",
                layout.coast_text.at,
                TextStyle::new(layout.coast_text.px, MINT),
            );
        }
        CoastHint::Unknown => {
            draw_centered_text(
                canvas,
                "--",
                layout.coast_unknown.at,
                TextStyle::new(layout.coast_unknown.px, SECONDARY),
            );
        }
        CoastHint::Inactive => {}
    }
}
