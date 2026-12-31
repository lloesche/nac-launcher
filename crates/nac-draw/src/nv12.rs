//! NV12 video frame description, validation, ITU-T H.264 VUI colorimetry selection, and pure-Rust
//! reference conversion for GPU presentation tests.

use std::sync::Arc;

use crate::image::Frame;

/// YUV -> RGB colorimetry matrix for NV12 video frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nv12ColorSpace {
    /// ITU-R BT.601 limited-range (SD / < 720 lines default).
    Bt601,
    /// ITU-R BT.709 limited-range (HD / VUI `matrix_coefficients == 1`).
    Bt709,
}

impl Nv12ColorSpace {
    /// Resolves colorimetry from H.264 VUI `matrix_coefficients` (ITU-T H.264 Table E-5):
    /// - `Some(1)` -> [`Nv12ColorSpace::Bt709`]
    /// - `Some(5)` or `Some(6)` -> [`Nv12ColorSpace::Bt601`]
    /// - missing / unspecified (`None` or `Some(2)`): BT.601 below 720 lines, BT.709 at >= 720.
    pub const fn from_vui(matrix_coefficients: Option<u8>, visible_height: u32) -> Self {
        match matrix_coefficients {
            Some(1) => Self::Bt709,
            Some(5 | 6) => Self::Bt601,
            _ => {
                if visible_height >= 720 {
                    Self::Bt709
                } else {
                    Self::Bt601
                }
            }
        }
    }

    /// Column-major 3×3 limited-range YUV -> RGB matrix matching the GLES2 NV12 fragment shader.
    ///
    /// Expects `y = (Y_norm - 16/255)`, `u = U_norm - 0.5`, `v = V_norm - 0.5`.
    pub const fn yuv_to_rgb_mat3(self) -> [f32; 9] {
        match self {
            Self::Bt601 => [
                1.164_383_6,
                1.164_383_6,
                1.164_383_6, // col 0 (Y)
                0.0,
                -0.391_762_3,
                2.017_232_2, // col 1 (U)
                1.596_026_8,
                -0.812_967_6,
                0.0, // col 2 (V)
            ],
            Self::Bt709 => [
                1.164_383_6,
                1.164_383_6,
                1.164_383_6, // col 0 (Y)
                0.0,
                -0.213_248_6,
                2.112_401_8, // col 1 (U)
                1.792_741_1,
                -0.532_909_3,
                0.0, // col 2 (V)
            ],
        }
    }
}

/// One NV12 video frame (Y luma plane + interleaved UV chroma plane) ready for GPU texture upload.
#[derive(Clone, Debug)]
pub struct Nv12Frame {
    /// Monotonic frame sequence number used to detect when a new video frame arrived.
    pub id: u64,
    /// Luma plane bytes (`stride * coded_height`, row-major 8-bit Y).
    pub y: Arc<[u8]>,
    /// Interleaved chroma plane bytes (`stride * (coded_height / 2)`, U then V bytes).
    pub uv: Arc<[u8]>,
    /// Macroblock-aligned luma stride in bytes (also UV row stride in bytes).
    pub stride: u32,
    /// Macroblock-aligned coded height in pixels.
    pub coded_height: u32,
    /// Visible crop rectangle `(left, top, width, height)` inside `(stride, coded_height)`.
    pub crop: (u32, u32, u32, u32),
    /// Destination rectangle `(x, y, width, height)` on the target surface (aspect-preserving).
    pub dest: (u32, u32, u32, u32),
    /// Colorimetry matrix (BT.601 or BT.709) from the stream's VUI.
    pub color_space: Nv12ColorSpace,
}

impl Nv12Frame {
    /// Validates plane sizes, alignment, crop bounds (`crop_x + crop_w <= stride` and
    /// `crop_y + crop_h <= coded_height`), and GPU texture dimension limits.
    pub fn validate(&self, max_tex_dim: u32) -> Result<(), &'static str> {
        let (cx, cy, cw, ch) = self.crop;
        let (dx, dy, dw, dh) = self.dest;
        if self.stride == 0
            || self.coded_height == 0
            || !self.stride.is_multiple_of(2)
            || !self.coded_height.is_multiple_of(2)
        {
            return Err("NV12 stride and coded_height must be non-zero even numbers");
        }
        if self.stride > max_tex_dim || self.coded_height > max_tex_dim {
            return Err("NV12 dimensions exceed GPU max texture size");
        }
        if cw == 0 || ch == 0 {
            return Err("NV12 crop dimensions must be non-zero");
        }
        if dw == 0 || dh == 0 || dx.checked_add(dw).is_none() || dy.checked_add(dh).is_none() {
            return Err("NV12 dest rectangle is empty or overflows u32");
        }
        if cx.checked_add(cw).is_none_or(|end| end > self.stride) {
            return Err("NV12 crop_x + crop_w exceeds stride");
        }
        if cy.checked_add(ch).is_none_or(|end| end > self.coded_height) {
            return Err("NV12 crop_y + crop_h exceeds coded_height");
        }
        let y_need = (self.stride as usize)
            .checked_mul(self.coded_height as usize)
            .ok_or("NV12 Y plane size overflow")?;
        let uv_need = (self.stride as usize)
            .checked_mul((self.coded_height / 2) as usize)
            .ok_or("NV12 UV plane size overflow")?;
        if self.y.len() < y_need || self.uv.len() < uv_need {
            return Err("NV12 plane buffer shorter than stride * height");
        }
        Ok(())
    }

    /// Computes an aspect-preserving destination rectangle `(x, y, width, height)` centered inside
    /// `target_w x target_h` on black.
    pub const fn fit_dest(
        crop_w: u32,
        crop_h: u32,
        target_w: u32,
        target_h: u32,
    ) -> (u32, u32, u32, u32) {
        let vw = if crop_w > 0 { crop_w as u64 } else { 1 };
        let vh = if crop_h > 0 { crop_h as u64 } else { 1 };
        let tw = if target_w > 0 { target_w as u64 } else { 1 };
        let th = if target_h > 0 { target_h as u64 } else { 1 };

        let (dw, dh) = if vw * th >= vh * tw {
            let h = (tw * vh + vw / 2) / vw;
            let h = if h < 1 {
                1
            } else if h > th {
                th
            } else {
                h
            };
            (tw, h)
        } else {
            let w = (th * vw + vh / 2) / vh;
            let w = if w < 1 {
                1
            } else if w > tw {
                tw
            } else {
                w
            };
            (w, th)
        };
        (((tw - dw) / 2) as u32, ((th - dh) / 2) as u32, dw as u32, dh as u32)
    }

    /// Reference 1:1 software conversion of the visible crop region to RGBA8 using the exact same
    /// limited-range matrix, UV byte order (`U` even, `V` odd), crop, and stride as the GLES2
    /// shader. Used by unit tests and on-unit reference checks.
    pub fn to_reference_rgba(&self) -> Result<Frame, &'static str> {
        self.validate(u32::MAX)?;
        let (cx, cy, cw, ch) = self.crop;
        let stride = self.stride as usize;
        let m = self.color_space.yuv_to_rgb_mat3();
        let mut pixels = vec![0u8; (cw as usize) * (ch as usize) * 4];

        for row in 0..ch {
            let y_row = (cy + row) as usize;
            let uv_row = y_row / 2;
            for col in 0..cw {
                let x = (cx + col) as usize;
                let y_raw = self.y[y_row * stride + x] as f32 / 255.0;
                let uv_off = uv_row * stride + (x / 2) * 2;
                let u_raw = self.uv[uv_off] as f32 / 255.0;
                let v_raw = self.uv[uv_off + 1] as f32 / 255.0;

                let y = y_raw - (16.0 / 255.0);
                let u = u_raw - 0.5;
                let v = v_raw - 0.5;

                // Column-major matrix multiplication: m * vec3(y, u, v).
                let r = (m[0] * y + m[3] * u + m[6] * v).clamp(0.0, 1.0);
                let g = (m[1] * y + m[4] * u + m[7] * v).clamp(0.0, 1.0);
                let b = (m[2] * y + m[5] * u + m[8] * v).clamp(0.0, 1.0);

                let dst = ((row * cw + col) as usize) * 4;
                pixels[dst] = (r * 255.0).round() as u8;
                pixels[dst + 1] = (g * 255.0).round() as u8;
                pixels[dst + 2] = (b * 255.0).round() as u8;
                pixels[dst + 3] = 255;
            }
        }
        Frame::new(cw, ch, pixels).map_err(|_| "failed to construct reference Frame")
    }
}

/// Per-frame CPU-side handover timings in microseconds (texture upload + draw/swap submission).
///
/// Measures the time spent handing the frame over on the worker thread, not asynchronous GPU
/// execution time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SubmitTiming {
    pub upload_us: u64,
    pub submit_us: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_solid_nv12(
        stride: u32,
        coded_h: u32,
        crop: (u32, u32, u32, u32),
        y_val: u8,
        u_val: u8,
        v_val: u8,
        color_space: Nv12ColorSpace,
    ) -> Nv12Frame {
        let mut y = vec![0x10u8; (stride * coded_h) as usize];
        let mut uv = vec![0x80u8; (stride * (coded_h / 2)) as usize];
        let (cx, cy, cw, ch) = crop;
        for row in cy..(cy + ch) {
            for col in cx..(cx + cw) {
                y[(row * stride + col) as usize] = y_val;
            }
        }
        for row in (cy / 2)..(cy + ch).div_ceil(2) {
            for pair in (cx / 2)..(cx + cw).div_ceil(2) {
                let off = (row * stride + pair * 2) as usize;
                uv[off] = u_val;
                uv[off + 1] = v_val;
            }
        }
        Nv12Frame {
            id: 1,
            y: Arc::from(y),
            uv: Arc::from(uv),
            stride,
            coded_height: coded_h,
            crop,
            dest: (0, 0, cw, ch),
            color_space,
        }
    }

    #[test]
    fn vui_color_space_honours_explicit_matrix_and_height_fallback() {
        assert_eq!(Nv12ColorSpace::from_vui(Some(1), 424), Nv12ColorSpace::Bt709);
        assert_eq!(Nv12ColorSpace::from_vui(Some(5), 720), Nv12ColorSpace::Bt601);
        assert_eq!(Nv12ColorSpace::from_vui(Some(6), 1080), Nv12ColorSpace::Bt601);
        assert_eq!(Nv12ColorSpace::from_vui(None, 424), Nv12ColorSpace::Bt601);
        assert_eq!(Nv12ColorSpace::from_vui(Some(2), 719), Nv12ColorSpace::Bt601);
        assert_eq!(Nv12ColorSpace::from_vui(None, 720), Nv12ColorSpace::Bt709);
        assert_eq!(Nv12ColorSpace::from_vui(Some(2), 1080), Nv12ColorSpace::Bt709);
    }

    #[test]
    fn fit_dest_pillarboxes_754x424_into_800x425() {
        assert_eq!(Nv12Frame::fit_dest(754, 424, 800, 425), (22, 0, 756, 425));
        assert_eq!(Nv12Frame::fit_dest(800, 424, 800, 425), (0, 0, 800, 424));
    }

    #[test]
    fn validate_rejects_damaged_crop_stride_and_truncated_planes() {
        let mut f = make_solid_nv12(32, 16, (0, 0, 16, 16), 235, 128, 128, Nv12ColorSpace::Bt601);
        assert!(f.validate(2048).is_ok());

        // crop_x + crop_w > stride must fail.
        f.crop = (20, 0, 16, 16);
        assert!(f.validate(2048).is_err());

        // crop_y + crop_h > coded_height must fail.
        f.crop = (0, 8, 16, 10);
        assert!(f.validate(2048).is_err());

        // Overflowing or empty dest rectangle must fail.
        f.crop = (0, 0, 16, 16);
        f.dest = (u32::MAX, 0, 16, 16);
        assert!(f.validate(2048).is_err());
        f.dest = (0, 0, 0, 16);
        assert!(f.validate(2048).is_err());

        // Truncated UV plane must fail.
        f.dest = (0, 0, 16, 16);
        f.uv = Arc::from(vec![128u8; 4]);
        assert!(f.validate(2048).is_err());
    }

    #[test]
    fn reference_nv12_verifies_colors_uv_order_crop_and_stride() {
        // BT.601 limited-range pure red: Y=81, U=90, V=240 (checks U/V byte order!).
        let red_601 = make_solid_nv12(48, 32, (6, 4, 20, 12), 81, 90, 240, Nv12ColorSpace::Bt601);
        let rgba = red_601.to_reference_rgba().unwrap();
        assert_eq!(rgba.size(), (20, 12));
        let px = &rgba.pixels()[0..4];
        assert!(px[0] >= 250, "red channel too low: {px:?}");
        assert!(px[1] <= 5, "green channel too high: {px:?}");
        assert!(px[2] <= 5, "blue channel too high: {px:?}");
        assert_eq!(px[3], 255);

        // BT.601 pure blue: Y=41, U=240, V=110 (swapped UV would turn this red!).
        let blue_601 = make_solid_nv12(48, 32, (2, 2, 16, 16), 41, 240, 110, Nv12ColorSpace::Bt601);
        let rgba_b = blue_601.to_reference_rgba().unwrap();
        let pb = &rgba_b.pixels()[0..4];
        assert!(pb[0] <= 5, "blue R too high: {pb:?}");
        assert!(pb[1] <= 5, "blue G too high: {pb:?}");
        assert!(pb[2] >= 250, "blue B too low: {pb:?}");

        // BT.709 pure green: Y=173, U=42, V=26.
        let green_709 = make_solid_nv12(64, 32, (4, 2, 24, 14), 173, 42, 26, Nv12ColorSpace::Bt709);
        let rgba_g = green_709.to_reference_rgba().unwrap();
        let pg = &rgba_g.pixels()[0..4];
        assert!(pg[0] <= 5, "green R too high: {pg:?}");
        assert!(pg[1] >= 250, "green G too low: {pg:?}");
        assert!(pg[2] <= 5, "green B too high: {pg:?}");
    }
}
