//! Decoded PNG images ([`Image`]) and rendered pixel buffers ([`Frame`]).

use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::types::{BadImage, DrawError};

/// Maximum total pixel count allowed for a decoded PNG (~4 MB RGBA8) so a crafted header cannot
/// exhaust the unit's RAM before decoding even starts.
const MAX_IMAGE_PIXELS: u64 = 1_000_000;
/// Maximum bytes the PNG decoder may allocate for metadata and frame buffers (8 MiB).
const MAX_PNG_DECODER_BYTES: usize = 8 * 1024 * 1024;

static NEXT_IMAGE_ID: AtomicU64 = AtomicU64::new(1);

/// A picture decoded once from PNG (stored premultiplied RGBA8) and cheap to clone.
///
/// Cloning shares the decoded pixel buffer and preserves its internal identity.
#[derive(Clone, Debug)]
pub struct Image {
    id: u64,
    width: u32,
    height: u32,
    premul_rgba: Arc<Vec<u8>>,
}

impl PartialEq for Image {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for Image {}

impl Image {
    /// Decodes a PNG image from raw bytes into premultiplied RGBA8 pixels.
    ///
    /// Ignores ICC profile and text chunks, bounds decoder memory, and rejects zero-sized or
    /// oversized images (> 1,000,000 pixels) from the header before allocating pixel memory.
    pub fn from_png(png: &[u8]) -> Result<Self, BadImage> {
        let limits = png::Limits { bytes: MAX_PNG_DECODER_BYTES };
        let mut decoder = png::Decoder::new_with_limits(Cursor::new(png), limits);
        decoder.set_ignore_text_chunk(true);
        decoder.set_ignore_iccp_chunk(true);
        decoder.set_transformations(
            png::Transformations::EXPAND
                | png::Transformations::STRIP_16
                | png::Transformations::ALPHA,
        );
        let mut reader = decoder.read_info().map_err(|e| BadImage(e.to_string()))?;

        let info = reader.info();
        let pixel_count = u64::from(info.width) * u64::from(info.height);
        if pixel_count == 0 || pixel_count > MAX_IMAGE_PIXELS {
            return Err(BadImage(format!(
                "dimensions {}x{} exceed 1,000,000 pixel limit",
                info.width, info.height
            )));
        }

        let buf_len = reader
            .output_buffer_size()
            .ok_or_else(|| BadImage("image buffer size overflow".into()))?;
        let mut raw = vec![0u8; buf_len];
        let out_info = reader.next_frame(&mut raw).map_err(|e| BadImage(e.to_string()))?;
        let used = out_info.buffer_size();
        let pixels = (out_info.width as usize) * (out_info.height as usize);

        // `Transformations::EXPAND | ALPHA` guarantees either Rgba or GrayscaleAlpha.
        let mut rgba = match out_info.color_type {
            png::ColorType::Rgba => {
                raw.truncate(used);
                raw
            }
            png::ColorType::GrayscaleAlpha => {
                let mut out = Vec::with_capacity(pixels * 4);
                for px in raw[..used].as_chunks::<2>().0 {
                    out.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
                }
                out
            }
            other => {
                return Err(BadImage(format!("unexpected PNG colour type {other:?}")));
            }
        };

        let expected = pixels * 4;
        if rgba.len() != expected {
            return Err(BadImage(format!(
                "decoded buffer length {} does not match expected {expected}",
                rgba.len()
            )));
        }

        // Premultiply once at decode time so renderers never re-premultiply on every frame.
        for px in rgba.as_chunks_mut::<4>().0 {
            let a = u16::from(px[3]);
            if a < 255 {
                px[0] = ((u16::from(px[0]) * a + 127) / 255) as u8;
                px[1] = ((u16::from(px[1]) * a + 127) / 255) as u8;
                px[2] = ((u16::from(px[2]) * a + 127) / 255) as u8;
            }
        }

        Ok(Self {
            id: NEXT_IMAGE_ID.fetch_add(1, Ordering::Relaxed),
            width: out_info.width,
            height: out_info.height,
            premul_rgba: Arc::new(rgba),
        })
    }

    /// A picture from opaque RGB8 pixels, tightly packed (`width * height * 3` bytes), for an app
    /// that decodes a format of its own.
    pub fn from_rgb(width: u32, height: u32, rgb: &[u8]) -> Result<Self, BadImage> {
        let pixels = u64::from(width) * u64::from(height);
        if pixels == 0 || pixels > MAX_IMAGE_PIXELS || rgb.len() as u64 != pixels * 3 {
            return Err(BadImage(format!("{} bytes don't make {width}x{height}", rgb.len())));
        }
        let rgba = rgb.as_chunks::<3>().0.iter().flat_map(|&[r, g, b]| [r, g, b, 255]).collect();
        Ok(Self {
            id: NEXT_IMAGE_ID.fetch_add(1, Ordering::Relaxed),
            width,
            height,
            premul_rgba: Arc::new(rgba),
        })
    }

    /// Natural pixel dimensions `(width, height)` of the decoded image.
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    #[cfg(feature = "gles2")]
    #[cfg_attr(
        not(any(all(test, windows), all(target_os = "linux", feature = "top-screen"))),
        allow(dead_code)
    )]
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn premul_rgba(&self) -> &[u8] {
        &self.premul_rgba
    }
}

/// A rendered picture in premultiplied RGBA8 format.
#[derive(Clone, Debug)]
pub struct Frame {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

impl Frame {
    pub(crate) fn new(width: u32, height: u32, pixels: Vec<u8>) -> Result<Self, DrawError> {
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or(DrawError::InvalidSize { width, height })?;
        if pixels.len() != expected {
            return Err(DrawError::BufferLength { expected, actual: pixels.len() });
        }
        Ok(Self { width, height, pixels })
    }

    /// Picture dimensions `(width, height)` in pixels.
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Premultiplied RGBA8 pixels, tightly packed (`width * height * 4` bytes).
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    /// Encodes the opaque picture as an 8-bit RGBA PNG.
    pub fn encode_png(&self) -> Result<Vec<u8>, DrawError> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, self.width, self.height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer =
                encoder.write_header().map_err(|e| DrawError::PngEncode(e.to_string()))?;
            writer
                .write_image_data(&self.pixels)
                .map_err(|e| DrawError::PngEncode(e.to_string()))?;
        }
        Ok(out)
    }
}
