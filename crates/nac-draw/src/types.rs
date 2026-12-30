//! Core geometry, colour, text style, and error types matching `docs/api.md`.

use thiserror::Error;

use crate::font;

/// Maximum magnitude accepted for any coordinate, length, width, or angle on a [`crate::Canvas`].
///
/// Rejects `NaN`, infinities, and huge finite values (e.g. `2e7`) that would cause vector
/// tessellators to allocate billions of segments.
pub(crate) const MAX_COORD: f32 = 10_000.0;

/// Returns `true` when `x` is finite and within `[-10_000.0, 10_000.0]`.
#[inline]
pub(crate) fn usable(x: f32) -> bool {
    x.abs() <= MAX_COORD
}

/// Returns `true` when every value in `vals` is [`usable`].
#[inline]
pub(crate) fn all_usable(vals: &[f32]) -> bool {
    vals.iter().all(|&x| usable(x))
}

/// A 2D point `(x, y)` in logical pixels.
pub type Point = (f32, f32);

/// A 2D extent `(width, height)` in logical pixels.
pub type Size = (f32, f32);

/// Straight (non-premultiplied) sRGB colour with 8-bit alpha.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Color {
    pub(crate) r: u8,
    pub(crate) g: u8,
    pub(crate) b: u8,
    pub(crate) a: u8,
}

impl Color {
    /// Creates an opaque colour from a `0xRRGGBB` hex value.
    pub const fn rgb(hex: u32) -> Self {
        Self {
            r: ((hex >> 16) & 0xff) as u8,
            g: ((hex >> 8) & 0xff) as u8,
            b: (hex & 0xff) as u8,
            a: 255,
        }
    }

    /// Returns a copy of this colour with opacity `alpha` in `0.0..=1.0`.
    ///
    /// Non-finite values yield fully transparent (`0`).
    pub const fn alpha(self, alpha: f32) -> Self {
        let clamped = if !alpha.is_finite() || alpha <= 0.0 {
            0.0
        } else if alpha >= 1.0 {
            1.0
        } else {
            alpha
        };
        Self { a: (clamped * 255.0 + 0.5) as u8, ..self }
    }
}

/// Horizontal text alignment relative to the anchor point.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Align {
    /// Text starts at `x`.
    #[default]
    Left,
    /// Text is centred on `x`.
    Center,
    /// Text ends at `x`.
    Right,
}

/// Which embedded typeface a [`TextStyle`] uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum FontFace {
    /// Regular UI/label typeface (`Questrial-Regular.ttf`).
    #[default]
    Text,
    /// Heavy readout typeface for big dashboard values (`Dash540.ttf`).
    Readout,
}

/// Style parameters for [`crate::Canvas::text`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextStyle {
    pub(crate) size: f32,
    pub(crate) color: Color,
    pub(crate) align: Align,
    /// When `true`, `at.1` is the alphabetic baseline; otherwise text is vertically centred on `at.1`.
    pub(crate) baseline: bool,
    /// Selected embedded font.
    pub(crate) face: FontFace,
}

impl TextStyle {
    /// Text in the label font (`Questrial`), starting at its point and centred vertically.
    pub const fn new(size: f32, color: Color) -> Self {
        Self { size, color, align: Align::Left, baseline: false, face: FontFace::Text }
    }

    /// Big readout values in the numbers font (`Dash540`), starting at its point and centred
    /// vertically.
    pub const fn readout(size: f32, color: Color) -> Self {
        Self { size, color, align: Align::Left, baseline: false, face: FontFace::Readout }
    }

    /// Sets horizontal alignment.
    pub const fn align(mut self, align: Align) -> Self {
        self.align = align;
        self
    }

    /// Places `at.1` on the alphabetic baseline: for texts of different sizes side by side.
    pub const fn on_baseline(mut self) -> Self {
        self.baseline = true;
        self
    }

    /// Returns the horizontal advance width of `text` in pixels using this style's embedded font.
    pub fn width(&self, text: &str) -> f32 {
        font::measure_width(self.face, text, self.size)
    }
}

/// Error returned when decoding an invalid or oversized PNG image.
#[derive(Debug, Error)]
#[error("invalid PNG image: {0}")]
pub struct BadImage(pub(crate) String);

/// Errors returned by rendering and PNG encoding operations.
#[derive(Clone, Debug, Error)]
pub enum DrawError {
    /// Invalid surface dimensions (zero, too large, or overflow).
    #[error("invalid dimensions {width}x{height}")]
    InvalidSize {
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
    },
    /// Pixel buffer length did not match the expected byte count.
    #[error("buffer length {actual} does not match expected {expected} bytes")]
    BufferLength {
        /// Expected byte length.
        expected: usize,
        /// Actual byte length.
        actual: usize,
    },
    /// Failed to encode a PNG image.
    #[error("PNG encode failed: {0}")]
    PngEncode(String),
    /// Backend renderer failure.
    #[cfg(feature = "gles2")]
    #[error("renderer error: {0}")]
    Renderer(String),
}
