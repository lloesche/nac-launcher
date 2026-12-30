//! CPU renderer backed by `tiny-skia`.
//!
//! Used for the launcher's static page (rendered straight into a Wayland `wl_shm` `ARGB8888`
//! buffer) and for generating PNG pictures and running visual tests on the PC.

use std::collections::HashMap;

use tiny_skia::{
    FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, PixmapMut, PixmapPaint, PixmapRef,
    Stroke, Transform,
};

use crate::canvas::{Canvas, Command, Picture};
use crate::font;
use crate::image::{Frame, Image};
use crate::shape::{self, PathVerb};
use crate::types::{Color, DrawError, Point, Size};

/// Software 2D renderer powered by `tiny-skia`.
#[derive(Debug)]
pub struct CpuRenderer {
    stills: HashMap<(usize, u32, u32), Pixmap>,
}

impl Default for CpuRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl CpuRenderer {
    /// Creates a new CPU renderer.
    pub fn new() -> Self {
        Self { stills: HashMap::new() }
    }

    /// Renders a recorded [`Picture`] into an opaque RGBA8 [`Frame`].
    pub fn render(&mut self, picture: &Picture) -> Result<Frame, DrawError> {
        let (width, height) = picture.size();
        let mut pixmap =
            Pixmap::new(width, height).ok_or(DrawError::InvalidSize { width, height })?;
        pixmap.fill(tiny_skia::Color::BLACK);
        render_into(&mut self.stills, picture.canvas(), &mut pixmap.as_mut())?;
        Frame::new(width, height, pixmap.take())
    }

    /// Renders a recorded [`Picture`] straight into a Wayland `wl_shm` `ARGB8888` buffer
    /// (swapping R and B channels in place without an intermediate allocation).
    ///
    /// On little-endian hosts (x86_64 and ARMv7), `ARGB8888` pixels are stored in `[B, G, R, A]`
    /// byte order.
    pub fn render_argb8888(&mut self, picture: &Picture, dst: &mut [u8]) -> Result<(), DrawError> {
        let (width, height) = picture.size();
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or(DrawError::InvalidSize { width, height })?;
        if dst.len() != expected {
            return Err(DrawError::BufferLength { expected, actual: dst.len() });
        }

        {
            let mut pixmap = PixmapMut::from_bytes(dst, width, height)
                .ok_or(DrawError::InvalidSize { width, height })?;
            pixmap.fill(tiny_skia::Color::BLACK);
            render_into(&mut self.stills, picture.canvas(), &mut pixmap)?;
        }
        for px in dst.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }
        Ok(())
    }
}

fn render_into(
    stills: &mut HashMap<(usize, u32, u32), Pixmap>,
    canvas: &Canvas,
    pixmap: &mut PixmapMut<'_>,
) -> Result<(), DrawError> {
    let (width, height) = canvas.pixel_size();
    let mut transforms = vec![Transform::identity()];

    for cmd in canvas.commands() {
        let current = transforms.last().copied().unwrap_or_else(Transform::identity);
        match *cmd {
            Command::PushTransform { dx, dy, degrees } => {
                let local = Transform::from_rotate(degrees).post_translate(dx, dy);
                transforms.push(current.pre_concat(local));
            }
            Command::PopTransform => {
                if transforms.len() > 1 {
                    transforms.pop();
                }
            }
            Command::Fill { shape: stored, color } => {
                let mut pb = PathBuilder::new();
                shape::emit_shape(stored, canvas.points(), true, |v| push_verb(&mut pb, v));
                if let Some(sk_path) = pb.finish() {
                    pixmap.fill_path(
                        &sk_path,
                        &solid_paint(color),
                        FillRule::Winding,
                        current,
                        None,
                    );
                }
            }
            Command::Stroke { shape: stored, width: stroke_w, color } => {
                let mut pb = PathBuilder::new();
                shape::emit_shape(stored, canvas.points(), false, |v| push_verb(&mut pb, v));
                if let Some(sk_path) = pb.finish() {
                    let stroke = Stroke {
                        width: stroke_w,
                        line_cap: LineCap::Round,
                        line_join: LineJoin::Round,
                        ..Stroke::default()
                    };
                    pixmap.stroke_path(&sk_path, &solid_paint(color), &stroke, current, None);
                }
            }
            Command::Text { text_start, text_len, at, style } => {
                let text = canvas.text_slice(text_start, text_len);
                let mut pb = PathBuilder::new();
                font::emit_text(text, at, style, |v| push_verb(&mut pb, v));
                if let Some(sk_path) = pb.finish() {
                    pixmap.fill_path(
                        &sk_path,
                        &solid_paint(style.color),
                        FillRule::Winding,
                        current,
                        None,
                    );
                }
            }
            Command::Image { ref image, at, size } => {
                draw_image(pixmap, image, at, size, current);
            }
            Command::Still(still_fn) => {
                let cached = ensure_still(stills, still_fn.key(), width, height, still_fn.0)?;
                // `still` covers the whole canvas regardless of the active `place` transform.
                pixmap.draw_pixmap(
                    0,
                    0,
                    cached.as_ref(),
                    &PixmapPaint::default(),
                    Transform::identity(),
                    None,
                );
            }
        }
    }

    Ok(())
}

fn ensure_still(
    stills: &mut HashMap<(usize, u32, u32), Pixmap>,
    key: usize,
    width: u32,
    height: u32,
    draw: fn(&mut Canvas),
) -> Result<&Pixmap, DrawError> {
    let cache_key = (key, width, height);
    if !stills.contains_key(&cache_key) {
        // Drop cached stills from other canvas sizes; the number of `fn`s at one size is bounded
        // by the program itself.
        stills.retain(|&(_, w, h), _| w == width && h == height);
        let mut sub = Canvas::new(width, height);
        draw(&mut sub);
        let mut pixmap =
            Pixmap::new(width, height).ok_or(DrawError::InvalidSize { width, height })?;
        render_into(stills, &sub, &mut pixmap.as_mut())?;
        stills.insert(cache_key, pixmap);
    }
    Ok(&stills[&cache_key])
}

fn solid_paint(c: Color) -> Paint<'static> {
    let mut paint = Paint { anti_alias: true, ..Paint::default() };
    paint.set_color(tiny_skia::Color::from_rgba8(c.r, c.g, c.b, c.a));
    paint
}

fn push_verb(pb: &mut PathBuilder, verb: PathVerb) {
    match verb {
        PathVerb::MoveTo(x, y) => pb.move_to(x, y),
        PathVerb::LineTo(x, y) => pb.line_to(x, y),
        PathVerb::QuadTo(cx, cy, x, y) => pb.quad_to(cx, cy, x, y),
        PathVerb::CubicTo(c1x, c1y, c2x, c2y, x, y) => pb.cubic_to(c1x, c1y, c2x, c2y, x, y),
        PathVerb::Close => pb.close(),
    }
}

fn draw_image(
    dst_pixmap: &mut PixmapMut<'_>,
    image: &Image,
    at: Point,
    size: Size,
    current: Transform,
) {
    let (width, height) = image.size();
    let Some(src_pixmap) = PixmapRef::from_bytes(image.premul_rgba(), width, height) else {
        return;
    };
    let sx = size.0 / width as f32;
    let sy = size.1 / height as f32;
    let local = Transform::from_scale(sx, sy).post_translate(at.0, at.1);
    let paint =
        PixmapPaint { quality: tiny_skia::FilterQuality::Bilinear, ..PixmapPaint::default() };
    dst_pixmap.draw_pixmap(0, 0, src_pixmap, &paint, current.pre_concat(local), None);
}
