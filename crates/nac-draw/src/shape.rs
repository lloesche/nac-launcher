//! Plain `Copy` [`Shape`] values and shared path verb decomposition.
//!
//! All coordinates and sizes are validated once in [`crate::Canvas`] before recording, so verb
//! emission here deals only with clean, bounded geometry.

use std::f32::consts::FRAC_PI_2;

use crate::types::{Point, Size};

/// A plain geometric shape value, cheap to construct for every frame without heap allocation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shape<'a> {
    pub(crate) kind: ShapeKind<&'a [Point]>,
}

/// Geometry shared between borrowed [`Shape`] inputs (`P = &[Point]`) and recorded [`crate::Canvas`]
/// commands (`P = (usize, usize)` indexing the canvas point arena).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ShapeKind<P> {
    Circle { centre: Point, radius: f32 },
    Arc { centre: Point, radius: f32, from_deg: f32, sweep_deg: f32 },
    Rectangle { at: Point, size: Size, corner: f32 },
    Line(P),
    Polygon(P),
}

impl<'a> Shape<'a> {
    /// A circle centred at `centre` with `radius` pixels.
    pub const fn circle(centre: Point, radius: f32) -> Self {
        Self { kind: ShapeKind::Circle { centre, radius } }
    }

    /// A circular arc centred at `centre` with `radius` pixels.
    ///
    /// Angles are in degrees, clockwise from three o'clock (`0°` = `+X`, `90°` = `+Y`).
    /// Filled with [`crate::Canvas::fill`], it is a pie wedge from `centre`; stroked with
    /// [`crate::Canvas::stroke`], it is an open arc with round ends.
    pub const fn arc(centre: Point, radius: f32, from: f32, sweep: f32) -> Self {
        Self { kind: ShapeKind::Arc { centre, radius, from_deg: from, sweep_deg: sweep } }
    }

    /// A rectangle with top-left corner `at`, extent `size`, and corner radius `corner`.
    pub const fn rectangle(at: Point, size: Size, corner: f32) -> Self {
        Self { kind: ShapeKind::Rectangle { at, size, corner } }
    }

    /// An open polyline connecting `points`.
    pub const fn line(points: &'a [Point]) -> Self {
        Self { kind: ShapeKind::Line(points) }
    }

    /// A closed polygon connecting `points`.
    pub const fn polygon(points: &'a [Point]) -> Self {
        Self { kind: ShapeKind::Polygon(points) }
    }
}

/// Low-level path verb emitted identically to every renderer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum PathVerb {
    MoveTo(f32, f32),
    LineTo(f32, f32),
    QuadTo(f32, f32, f32, f32),
    CubicTo(f32, f32, f32, f32, f32, f32),
    Close,
}

/// Emits [`PathVerb`]s for a validated recorded shape into `emit`.
///
/// When `filled` is `true`, an arc emits a pie wedge starting at `centre` and closing back to it.
pub(crate) fn emit_shape(
    shape: ShapeKind<(usize, usize)>,
    points: &[Point],
    filled: bool,
    mut emit: impl FnMut(PathVerb),
) {
    match shape {
        ShapeKind::Circle { centre: (cx, cy), radius } => {
            emit_arc_verbs(cx, cy, radius, 0.0, 360.0, false, &mut emit);
            emit(PathVerb::Close);
        }
        ShapeKind::Arc { centre: (cx, cy), radius, from_deg, sweep_deg } => {
            emit_arc_verbs(cx, cy, radius, from_deg, sweep_deg, filled, &mut emit);
        }
        ShapeKind::Rectangle { at: (x, y), size: (w, h), corner } => {
            let r = corner.clamp(0.0, (w * 0.5).min(h * 0.5));
            let x1 = x + w;
            let y1 = y + h;
            if r <= 0.0 {
                emit(PathVerb::MoveTo(x, y));
                emit(PathVerb::LineTo(x1, y));
                emit(PathVerb::LineTo(x1, y1));
                emit(PathVerb::LineTo(x, y1));
                emit(PathVerb::Close);
            } else {
                // Standard cubic approximation factor for a 90-degree circular arc: 4/3 * tan(pi/8).
                const KAPPA: f32 = 0.552_284_8;
                let k = r * KAPPA;
                emit(PathVerb::MoveTo(x + r, y));
                emit(PathVerb::LineTo(x1 - r, y));
                emit(PathVerb::CubicTo(x1 - r + k, y, x1, y + r - k, x1, y + r));
                emit(PathVerb::LineTo(x1, y1 - r));
                emit(PathVerb::CubicTo(x1, y1 - r + k, x1 - r + k, y1, x1 - r, y1));
                emit(PathVerb::LineTo(x + r, y1));
                emit(PathVerb::CubicTo(x + r - k, y1, x, y1 - r + k, x, y1 - r));
                emit(PathVerb::LineTo(x, y + r));
                emit(PathVerb::CubicTo(x, y + r - k, x + r - k, y, x + r, y));
                emit(PathVerb::Close);
            }
        }
        ShapeKind::Line((start, len)) => {
            emit_polyline(&points[start..start + len], false, &mut emit);
        }
        ShapeKind::Polygon((start, len)) => {
            emit_polyline(&points[start..start + len], true, &mut emit);
        }
    }
}

fn emit_polyline(pts: &[Point], close: bool, emit: &mut impl FnMut(PathVerb)) {
    let Some((&(x0, y0), rest)) = pts.split_first() else {
        return;
    };
    emit(PathVerb::MoveTo(x0, y0));
    for &(x, y) in rest {
        emit(PathVerb::LineTo(x, y));
    }
    if close {
        emit(PathVerb::Close);
    }
}

fn emit_arc_verbs(
    cx: f32,
    cy: f32,
    radius: f32,
    from_deg: f32,
    sweep_deg: f32,
    pie: bool,
    emit: &mut impl FnMut(PathVerb),
) {
    let start_rad = from_deg.to_radians();
    let sweep_rad = sweep_deg.clamp(-360.0, 360.0).to_radians();
    let segments = ((sweep_rad.abs() / FRAC_PI_2).ceil() as usize).clamp(1, 4);
    let step = sweep_rad / segments as f32;
    let alpha = (4.0 / 3.0) * (step * 0.25).tan();

    let sx = cx + radius * start_rad.cos();
    let sy = cy + radius * start_rad.sin();
    if pie {
        emit(PathVerb::MoveTo(cx, cy));
        emit(PathVerb::LineTo(sx, sy));
    } else {
        emit(PathVerb::MoveTo(sx, sy));
    }

    let mut a0 = start_rad;
    for _ in 0..segments {
        let a1 = a0 + step;
        let (s0, c0) = a0.sin_cos();
        let (s1, c1) = a1.sin_cos();

        let x0 = cx + radius * c0;
        let y0 = cy + radius * s0;
        let x1 = cx + radius * c1;
        let y1 = cy + radius * s1;

        let c1x = x0 - alpha * radius * s0;
        let c1y = y0 + alpha * radius * c0;
        let c2x = x1 + alpha * radius * s1;
        let c2y = y1 - alpha * radius * c1;

        emit(PathVerb::CubicTo(c1x, c1y, c2x, c2y, x1, y1));
        a0 = a1;
    }

    if pie {
        emit(PathVerb::Close);
    }
}
