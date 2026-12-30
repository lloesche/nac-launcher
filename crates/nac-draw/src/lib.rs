//! 2D drawing canvas, CPU (`tiny-skia`) and OpenGL ES 2.0 (`femtovg`) renderers, golden-picture
//! tests (`assert_pictures`), and top-screen output for `nac-launcher` and its dashboards.
//!
//! Public types match `docs/api.md` ("Drawing"): lengths are pixels, angles are degrees clockwise
//! from three o'clock, canvases start black, and non-finite or oversized numbers draw nothing.

mod canvas;
#[cfg(feature = "cpu")]
mod cpu;
mod font;
#[cfg(feature = "gles2")]
#[cfg_attr(
    not(any(all(test, windows), all(target_os = "linux", feature = "top-screen"))),
    allow(dead_code)
)]
mod gles2;
mod image;
mod shape;
#[cfg(feature = "cpu")]
mod testing;
pub mod top_screen;
mod types;
#[cfg(all(target_os = "linux", feature = "top-screen"))]
mod window_manager;

pub use crate::canvas::{Canvas, Picture};
#[cfg(feature = "cpu")]
pub use crate::cpu::CpuRenderer;
pub use crate::image::{Frame, Image};
pub use crate::shape::Shape;
#[cfg(feature = "cpu")]
pub use crate::testing::{assert_picture, assert_pictures};
pub use crate::types::{Align, BadImage, Color, DrawError, Point, Size, TextStyle};
