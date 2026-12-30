//! Display-list [`Canvas`] recorded by apps and replayed by a renderer.
//!
//! Buffers (`commands`, `points`, `text_buf`) are reused across frames so drawing performs zero
//! heap allocations once warmed up. All numeric inputs are validated once here via [`usable`] so
//! `Canvas` never stores non-finite or huge values and derives [`PartialEq`] cleanly.

use crate::image::Image;
use crate::shape::{Shape, ShapeKind};
use crate::types::{Color, Point, Size, TextStyle, all_usable, usable};

/// Wrapper around `fn(&mut Canvas)` that compares by function pointer address.
#[derive(Clone, Copy)]
pub(crate) struct StillFn(pub(crate) fn(&mut Canvas));

impl StillFn {
    pub(crate) fn key(self) -> usize {
        self.0 as usize
    }
}

impl PartialEq for StillFn {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl std::fmt::Debug for StillFn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "StillFn({:#x})", self.key())
    }
}

/// Recorded drawing operation replayed by a renderer.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Command {
    PushTransform { dx: f32, dy: f32, degrees: f32 },
    PopTransform,
    Fill { shape: ShapeKind<(usize, usize)>, color: Color },
    Stroke { shape: ShapeKind<(usize, usize)>, width: f32, color: Color },
    Text { text_start: usize, text_len: usize, at: Point, style: TextStyle },
    Image { image: Image, at: Point, size: Size },
    Still(StillFn),
}

/// Records 2D drawing commands for a picture of a given size.
///
/// The canvas starts black (`#000000`). Non-finite or oversized coordinates, sizes, widths, or
/// angles draw nothing and never panic.
#[derive(Clone, Debug, PartialEq)]
pub struct Canvas {
    width: u32,
    height: u32,
    commands: Vec<Command>,
    points: Vec<Point>,
    text_buf: String,
}

impl Canvas {
    pub(crate) fn new(width: u32, height: u32) -> Self {
        Self { width, height, commands: Vec::new(), points: Vec::new(), text_buf: String::new() }
    }

    pub(crate) fn reset(&mut self, width: u32, height: u32) {
        self.width = width;
        self.height = height;
        self.commands.clear();
        self.points.clear();
        self.text_buf.clear();
    }

    /// Logical size `(width, height)` of this canvas in pixels.
    pub fn size(&self) -> Size {
        (self.width as f32, self.height as f32)
    }

    pub(crate) fn pixel_size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Fills `shape` with `color`.
    pub fn fill(&mut self, shape: Shape<'_>, color: Color) {
        if color.a == 0 {
            return;
        }
        if let Some(stored) = self.store_shape(shape) {
            self.commands.push(Command::Fill { shape: stored, color });
        }
    }

    /// Strokes `shape` with `width` pixels and `color`. Lines and arcs have round ends.
    pub fn stroke(&mut self, shape: Shape<'_>, width: f32, color: Color) {
        if color.a == 0 || !usable(width) || width <= 0.0 {
            return;
        }
        if let Some(stored) = self.store_shape(shape) {
            self.commands.push(Command::Stroke { shape: stored, width, color });
        }
    }

    /// Draws a single line of text at `at` using `style` and the embedded font.
    pub fn text(&mut self, text: &str, at: Point, style: &TextStyle) {
        if text.is_empty()
            || style.color.a == 0
            || !all_usable(&[at.0, at.1, style.size])
            || style.size <= 0.0
        {
            return;
        }
        let text_start = self.text_buf.len();
        self.text_buf.push_str(text);
        let text_len = self.text_buf.len() - text_start;
        self.commands.push(Command::Text { text_start, text_len, at, style: *style });
    }

    /// Draws `image` with its top-left corner at `at` scaled to `size`.
    pub fn image(&mut self, image: &Image, at: Point, size: Size) {
        if !all_usable(&[at.0, at.1, size.0, size.1]) || size.0 <= 0.0 || size.1 <= 0.0 {
            return;
        }
        self.commands.push(Command::Image { image: image.clone(), at, size });
    }

    /// Draws with the origin at `at`, turned clockwise by `degrees` (needles, tiles).
    ///
    /// Angles only need to be finite and are normalized modulo 360° so continuously rotating
    /// indicators never overflow. The transform is always popped when `draw` returns.
    pub fn place(&mut self, at: Point, degrees: f32, draw: impl FnOnce(&mut Canvas)) {
        if !all_usable(&[at.0, at.1]) || !degrees.is_finite() {
            return;
        }
        self.commands.push(Command::PushTransform {
            dx: at.0,
            dy: at.1,
            degrees: degrees.rem_euclid(360.0),
        });
        draw(self);
        self.commands.push(Command::PopTransform);
    }

    /// Draws a static layer that never changes.
    ///
    /// Drawn once per canvas size and cached. Covers the whole canvas, wherever it is called.
    pub fn still(&mut self, draw: fn(&mut Canvas)) {
        self.commands.push(Command::Still(StillFn(draw)));
    }

    /// Validates `shape` once (rejecting non-finite, huge, or degenerate values) and stores points.
    fn store_shape(&mut self, shape: Shape<'_>) -> Option<ShapeKind<(usize, usize)>> {
        match shape.kind {
            ShapeKind::Circle { centre: (cx, cy), radius } => (all_usable(&[cx, cy, radius])
                && radius > 0.0)
                .then_some(ShapeKind::Circle { centre: (cx, cy), radius }),
            ShapeKind::Arc { centre: (cx, cy), radius, from_deg, sweep_deg } => {
                (all_usable(&[cx, cy, radius])
                    && from_deg.is_finite()
                    && sweep_deg.is_finite()
                    && radius > 0.0
                    && sweep_deg.abs() >= 1e-4)
                    .then_some(ShapeKind::Arc {
                        centre: (cx, cy),
                        radius,
                        from_deg: from_deg.rem_euclid(360.0),
                        sweep_deg: sweep_deg.clamp(-360.0, 360.0),
                    })
            }
            ShapeKind::Rectangle { at: (x, y), size: (w, h), corner } => {
                (all_usable(&[x, y, w, h, corner]) && w > 0.0 && h > 0.0)
                    .then_some(ShapeKind::Rectangle { at: (x, y), size: (w, h), corner })
            }
            ShapeKind::Line(pts) => self.store_points(pts).map(ShapeKind::Line),
            ShapeKind::Polygon(pts) => self.store_points(pts).map(ShapeKind::Polygon),
        }
    }

    fn store_points(&mut self, pts: &[Point]) -> Option<(usize, usize)> {
        if pts.len() >= 2 && pts.iter().all(|&(x, y)| usable(x) && usable(y)) {
            let start = self.points.len();
            self.points.extend_from_slice(pts);
            Some((start, pts.len()))
        } else {
            None
        }
    }

    pub(crate) fn commands(&self) -> &[Command] {
        &self.commands
    }

    pub(crate) fn points(&self) -> &[Point] {
        &self.points
    }

    pub(crate) fn text_slice(&self, start: usize, len: usize) -> &str {
        &self.text_buf[start..start + len]
    }
}

/// A recorded picture that can be compared for equality and handed to a renderer or drawing
/// thread while reusing its internal command buffers across frames.
#[derive(Clone, Debug, PartialEq)]
pub struct Picture {
    canvas: Canvas,
}

impl Default for Picture {
    fn default() -> Self {
        Self::new()
    }
}

impl Picture {
    /// Creates an empty reusable picture buffer.
    pub fn new() -> Self {
        Self { canvas: Canvas::new(0, 0) }
    }

    /// Clears previous commands and records a new `width × height` picture using `draw`.
    pub fn record(&mut self, width: u32, height: u32, draw: impl FnOnce(&mut Canvas)) {
        self.canvas.reset(width, height);
        draw(&mut self.canvas);
    }

    /// Pixel dimensions `(width, height)` of the recorded picture.
    pub fn size(&self) -> (u32, u32) {
        self.canvas.pixel_size()
    }

    pub(crate) fn canvas(&self) -> &Canvas {
        &self.canvas
    }
}
