//! 2D drawing canvas, CPU (`tiny-skia`) renderer, embedded SIL OFL font, and golden-picture tests
//! (`assert_pictures`) for `nac-launcher` and its dashboards.
//!
//! Public types match `docs/api.md` ("Drawing"): lengths are pixels, angles are degrees clockwise
//! from three o'clock, canvases start black, and non-finite or oversized numbers draw nothing.

mod canvas;
mod cpu;
mod font;
mod image;
mod shape;
mod testing;
mod types;

pub use crate::canvas::{Canvas, Picture};
pub use crate::cpu::CpuRenderer;
pub use crate::image::{Frame, Image};
pub use crate::shape::Shape;
pub use crate::testing::assert_pictures;
pub use crate::types::{Align, BadImage, Color, DrawError, Point, Size, TextStyle};
