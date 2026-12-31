//! Test-only NV12 pattern decoder (`#[cfg(feature = "test-decoder")]`).
//!
//! Draws the frame's PTS (in big readable digits + moving bar) and 4 distinct coloured edges into
//! an `800x424` NV12 frame so sync, seeking, uncover-on-keyframe, and brake blanking can be
//! verified on the emulated head unit without the i.MX6 VPU. Never built into release bundles.

use std::sync::Arc;

use nac_draw::{Nv12ColorSpace, Nv12Frame};
use nac_video::decoder::{DecodedFrame, DecoderError, VideoDecoder};

/// Sentinel embedded in test-decoder builds so `release/bundle.sh` fails if it ever leaks into a
/// release bundle.
#[used]
static TEST_DECODER_MARKER: &[u8] = b"NAC_TEST_PATTERN_DECODER_DO_NOT_SHIP";

const WIDTH: u32 = 800;
const HEIGHT: u32 = 424;

/// Test decoder producing `800x424` NV12 pattern frames stamped with each access unit's PTS.
///
/// Tracks `awaiting_keyframe` internally: after creation or [`VideoDecoder::reset`], non-IDR
/// access units are skipped until an IDR keyframe arrives.
pub struct PatternDecoder {
    awaiting_keyframe: bool,
}

impl PatternDecoder {
    pub fn new() -> Self {
        Self { awaiting_keyframe: true }
    }
}

impl Default for PatternDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoDecoder for PatternDecoder {
    fn decode(
        &mut self,
        access_unit: &[u8],
        pts_us: Option<u64>,
        is_keyframe: bool,
    ) -> Result<Vec<DecodedFrame>, DecoderError> {
        if access_unit.is_empty() {
            return Ok(Vec::new());
        }
        if self.awaiting_keyframe {
            if !is_keyframe {
                return Ok(Vec::new());
            }
            self.awaiting_keyframe = false;
        }
        // Frame IDs are assigned by `Player` when presenting.
        let frame = render_pattern_nv12(0, pts_us.unwrap_or(0));
        Ok(vec![DecodedFrame { pts_us, frame }])
    }

    fn reset(&mut self) {
        self.awaiting_keyframe = true;
    }
}

/// Renders an `800x424` BT.709 NV12 frame with 4 distinct coloured edges, a moving time bar, and
/// large `MM:SS.t` digits showing `pts_us`.
pub fn render_pattern_nv12(id: u64, pts_us: u64) -> Nv12Frame {
    let w = WIDTH as usize;
    let h = HEIGHT as usize;
    let mut y = vec![24u8; w * h];
    let mut uv = vec![128u8; w * (h / 2)];

    // 4 distinct 4-pixel edges (top=red, bottom=green, left=blue, right=yellow) in BT.709 YUV.
    fill_rect(&mut y, &mut uv, w, h, 0, 0, w, 4, (76, 84, 255));
    fill_rect(&mut y, &mut uv, w, h, 0, h - 4, w, 4, (150, 43, 21));
    fill_rect(&mut y, &mut uv, w, h, 0, 4, 4, h - 8, (29, 255, 107));
    fill_rect(&mut y, &mut uv, w, h, w - 4, 4, 4, h - 8, (226, 0, 149));

    // Moving bright bar whose X position encodes `(pts_us / 10_000) % 700` (10 ms per pixel).
    let bar_x = 40 + ((pts_us / 10_000) % 700) as usize;
    fill_rect(&mut y, &mut uv, w, h, bar_x, 300, 16, 80, (235, 128, 128));

    // Large 7-segment digits for `MM:SS.t` centered near the top half.
    let total_tenths = pts_us / 100_000;
    let tenths = (total_tenths % 10) as u8;
    let secs = ((total_tenths / 10) % 60) as u8;
    let mins = ((total_tenths / 600) % 100) as u8;
    let glyphs: [u8; 7] = [
        mins / 10,
        mins % 10,
        10, // ':'
        secs / 10,
        secs % 10,
        11, // '.'
        tenths,
    ];
    let mut gx = 120usize;
    for g in glyphs {
        draw_glyph(&mut y, &mut uv, w, h, gx, 100, g);
        gx += if g >= 10 { 36 } else { 84 };
    }

    Nv12Frame {
        id,
        y: Arc::from(y),
        uv: Arc::from(uv),
        stride: WIDTH,
        coded_height: HEIGHT,
        crop: (0, 0, WIDTH, HEIGHT),
        dest: (0, 0, WIDTH, HEIGHT),
        color_space: Nv12ColorSpace::Bt709,
    }
}

#[allow(clippy::too_many_arguments)]
fn fill_rect(
    y: &mut [u8],
    uv: &mut [u8],
    w: usize,
    h: usize,
    x0: usize,
    y0: usize,
    rw: usize,
    rh: usize,
    (yv, u, v): (u8, u8, u8),
) {
    let x1 = (x0 + rw).min(w);
    let y1 = (y0 + rh).min(h);
    for row in y0..y1 {
        let base = row * w;
        y[base + x0..base + x1].fill(yv);
        if row % 2 == 0 {
            let uv_base = (row / 2) * w;
            let ux0 = x0 & !1;
            let ux1 = (x1 + 1).min(w) & !1;
            for col in (ux0..ux1).step_by(2) {
                uv[uv_base + col] = u;
                uv[uv_base + col + 1] = v;
            }
        }
    }
}

fn draw_glyph(y: &mut [u8], uv: &mut [u8], w: usize, h: usize, x: usize, gy: usize, g: u8) {
    let white = (235, 128, 128);
    if g == 10 {
        fill_rect(y, uv, w, h, x + 8, gy + 28, 12, 12, white);
        fill_rect(y, uv, w, h, x + 8, gy + 72, 12, 12, white);
        return;
    }
    if g == 11 {
        fill_rect(y, uv, w, h, x + 8, gy + 96, 12, 12, white);
        return;
    }
    // 7-segment bitmask: bit0=top, 1=top-right, 2=bot-right, 3=bot, 4=bot-left, 5=top-left, 6=mid
    const MASK: [u8; 10] = [0x3F, 0x06, 0x5B, 0x4F, 0x66, 0x6D, 0x7D, 0x07, 0x7F, 0x6F];
    let m = MASK.get(g as usize).copied().unwrap_or(0);
    let t = 12;
    let sw = 60;
    let sh = 50;
    if (m & 0x01) != 0 {
        fill_rect(y, uv, w, h, x, gy, sw, t, white);
    }
    if (m & 0x02) != 0 {
        fill_rect(y, uv, w, h, x + sw - t, gy, t, sh, white);
    }
    if (m & 0x04) != 0 {
        fill_rect(y, uv, w, h, x + sw - t, gy + sh, t, sh + t, white);
    }
    if (m & 0x08) != 0 {
        fill_rect(y, uv, w, h, x, gy + 2 * sh, sw, t, white);
    }
    if (m & 0x10) != 0 {
        fill_rect(y, uv, w, h, x, gy + sh, t, sh + t, white);
    }
    if (m & 0x20) != 0 {
        fill_rect(y, uv, w, h, x, gy, t, sh, white);
    }
    if (m & 0x40) != 0 {
        fill_rect(y, uv, w, h, x, gy + sh - t / 2, sw, t, white);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pattern_decoder_waits_for_keyframe_after_start_and_reset() {
        let mut dec = PatternDecoder::new();
        assert!(dec.decode(&[0, 0, 0, 1, 0x41], Some(100_000), false).unwrap().is_empty());
        let f1 = dec.decode(&[0, 0, 0, 1, 0x65], Some(200_000), true).unwrap();
        assert_eq!(f1.len(), 1);
        assert_eq!(f1[0].pts_us, Some(200_000));
        // Subsequent non-IDR decodes normally.
        let f2 = dec.decode(&[0, 0, 0, 1, 0x41], Some(240_000), false).unwrap();
        assert_eq!(f2.len(), 1);
        // After reset (e.g. uncover), waits for next IDR again.
        dec.reset();
        assert!(dec.decode(&[0, 0, 0, 1, 0x41], Some(280_000), false).unwrap().is_empty());
        assert_eq!(dec.decode(&[0, 0, 0, 1, 0x65], Some(320_000), true).unwrap().len(), 1);
    }
}
