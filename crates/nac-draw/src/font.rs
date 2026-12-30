//! Embedded SIL OFL fonts (`Questrial-Regular.ttf` for texts and `Dash540.ttf` for readouts),
//! text width measurement, and shared glyph outlining.
//!
//! All ASCII digits (`0..=9`) use uniform tabular advance width so numeric readouts never jitter
//! horizontally as values change. Outlining glyphs directly into [`PathVerb`] ensures every
//! renderer draws identical text.

use std::sync::OnceLock;

use ttf_parser::{Face, GlyphId, OutlineBuilder};

use crate::shape::PathVerb;
use crate::types::{Align, FontFace, Point, TextStyle, usable};

const QUESTRIAL_BYTES: &[u8] = include_bytes!("../assets/Questrial-Regular.ttf");
const DASH540_BYTES: &[u8] = include_bytes!("../assets/Dash540.ttf");

struct ParsedFont {
    face: Face<'static>,
    units_per_em: f32,
    cap_height: f32,
    /// Uniform advance width in font units for all ASCII digits `'0'..='9'`.
    digit_advance: u16,
}

static QUESTRIAL: OnceLock<ParsedFont> = OnceLock::new();
static DASH540: OnceLock<ParsedFont> = OnceLock::new();

fn parse_embedded(bytes: &'static [u8], name: &str) -> ParsedFont {
    // Compile-time embedded TTF verified by tests; cannot fail at run time.
    let face = Face::parse(bytes, 0).unwrap_or_else(|e| panic!("embedded {name} invalid: {e}"));
    let units_per_em = f32::from(face.units_per_em());
    assert!(units_per_em > 0.0, "embedded {name} must have positive units_per_em");
    let cap_height =
        face.capital_height().map(f32::from).unwrap_or_else(|| f32::from(face.ascender()) * 0.72);
    let mut digit_advance = 0u16;
    for ch in '0'..='9' {
        if let Some(gid) = face.glyph_index(ch)
            && let Some(adv) = face.glyph_hor_advance(gid)
        {
            digit_advance = digit_advance.max(adv);
        }
    }
    ParsedFont { face, units_per_em, cap_height, digit_advance }
}

fn embedded_font(which: FontFace) -> &'static ParsedFont {
    match which {
        FontFace::Text => QUESTRIAL.get_or_init(|| parse_embedded(QUESTRIAL_BYTES, "Questrial")),
        FontFace::Readout => DASH540.get_or_init(|| parse_embedded(DASH540_BYTES, "Dash540")),
    }
}

/// Iterates over each glyph in `text`, passing `(glyph_id, glyph_x_offset)` in pixels and
/// returning the total horizontal advance width.
fn layout_glyphs(
    font: &ParsedFont,
    text: &str,
    scale: f32,
    mut on_glyph: impl FnMut(GlyphId, f32),
) -> f32 {
    let mut pen_x = 0.0f32;
    for ch in text.chars() {
        let gid = font.face.glyph_index(ch).unwrap_or(GlyphId(0));
        let natural_adv = font.face.glyph_hor_advance(gid).map(f32::from).unwrap_or(0.0);
        let (cell_adv, x_offset) = if ch.is_ascii_digit() && font.digit_advance > 0 {
            let cell = f32::from(font.digit_advance);
            // Centre narrower digits (e.g. '1') within the uniform tabular digit cell.
            (cell, (cell - natural_adv) * 0.5 * scale)
        } else {
            (natural_adv, 0.0)
        };
        on_glyph(gid, pen_x + x_offset);
        pen_x += cell_adv * scale;
    }
    pen_x
}

/// Measures the horizontal advance width of `text` at `size` pixels.
pub(crate) fn measure_width(which: FontFace, text: &str, size: f32) -> f32 {
    if text.is_empty() || !usable(size) || size <= 0.0 {
        return 0.0;
    }
    let font = embedded_font(which);
    layout_glyphs(font, text, size / font.units_per_em, |_, _| {})
}

/// Emits [`PathVerb`]s for a validated text command positioned at `at` according to `style`.
pub(crate) fn emit_text(text: &str, at: Point, style: TextStyle, mut emit: impl FnMut(PathVerb)) {
    let font = embedded_font(style.face);
    let scale = style.size / font.units_per_em;
    let start_x = match style.align {
        Align::Left => at.0,
        Align::Center => at.0 - layout_glyphs(font, text, scale, |_, _| {}) * 0.5,
        Align::Right => at.0 - layout_glyphs(font, text, scale, |_, _| {}),
    };
    let baseline_y = if style.baseline { at.1 } else { at.1 + font.cap_height * scale * 0.5 };

    layout_glyphs(font, text, scale, |gid, gx| {
        let mut sink = GlyphSink { emit: &mut emit, ox: start_x + gx, oy: baseline_y, scale };
        font.face.outline_glyph(gid, &mut sink);
    });
}

struct GlyphSink<'a, F: FnMut(PathVerb)> {
    emit: &'a mut F,
    ox: f32,
    oy: f32,
    scale: f32,
}

impl<F: FnMut(PathVerb)> OutlineBuilder for GlyphSink<'_, F> {
    fn move_to(&mut self, x: f32, y: f32) {
        (self.emit)(PathVerb::MoveTo(self.ox + x * self.scale, self.oy - y * self.scale));
    }

    fn line_to(&mut self, x: f32, y: f32) {
        (self.emit)(PathVerb::LineTo(self.ox + x * self.scale, self.oy - y * self.scale));
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        (self.emit)(PathVerb::QuadTo(
            self.ox + x1 * self.scale,
            self.oy - y1 * self.scale,
            self.ox + x * self.scale,
            self.oy - y * self.scale,
        ));
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        (self.emit)(PathVerb::CubicTo(
            self.ox + x1 * self.scale,
            self.oy - y1 * self.scale,
            self.ox + x2 * self.scale,
            self.oy - y2 * self.scale,
            self.ox + x * self.scale,
            self.oy - y * self.scale,
        ));
    }

    fn close(&mut self) {
        (self.emit)(PathVerb::Close);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_embedded_fonts_contain_every_required_glyph() {
        let required = [
            '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', '-', '.', 'D', '\u{2013}',
            '\u{00b0}', '\u{00d7}', '/', '%',
        ];
        for (name, which) in [("Questrial", FontFace::Text), ("Dash540", FontFace::Readout)] {
            let font = embedded_font(which);
            for ch in required {
                assert!(
                    font.face.glyph_index(ch).is_some(),
                    "{name} is missing glyph '{ch}' (U+{:04X})",
                    ch as u32
                );
            }
        }
    }
}
