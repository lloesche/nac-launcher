//! Video decoder trait and H.264 Annex-B keyframe inspection.

use std::fmt;

use nac_draw::Nv12Frame;

/// Errors returned by a [`VideoDecoder`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecoderError {
    Decode(String),
    Unsupported(String),
    /// Video hardware is already held by another process (e.g. CarPlay or unit media player).
    Busy(String),
    /// Hardware decoder library is missing or failed to initialize.
    Unavailable(String),
}

impl fmt::Display for DecoderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Decode(msg) => write!(f, "video decode failed: {msg}"),
            Self::Unsupported(msg) => write!(f, "video stream unsupported: {msg}"),
            Self::Busy(msg) => write!(f, "video hardware busy: {msg}"),
            Self::Unavailable(msg) => write!(f, "video decoder unavailable: {msg}"),
        }
    }
}

impl std::error::Error for DecoderError {}

/// One decoded video frame paired with its presentation timestamp in microseconds.
#[derive(Clone, Debug)]
pub struct DecodedFrame {
    pub pts_us: Option<u64>,
    pub frame: Nv12Frame,
}

/// Pluggable H.264 decoder producing NV12 frames.
pub trait VideoDecoder: Send {
    /// Feeds one H.264 Annex-B access unit and returns zero or more decoded frames.
    ///
    /// The caller sees to it that every keyframe (`is_keyframe == true`) comes with the stream's
    /// parameter sets (SPS/PPS).
    fn decode(
        &mut self,
        access_unit: &[u8],
        pts_us: Option<u64>,
        is_keyframe: bool,
    ) -> Result<Vec<DecodedFrame>, DecoderError>;

    /// Drops buffered reference/reorder state after a seek or stream discontinuity.
    fn reset(&mut self);
}

/// Returns `true` if `annex_b` contains an H.264 IDR slice NAL unit (type 5).
pub fn h264_has_idr(annex_b: &[u8]) -> bool {
    let mut i = 0usize;
    let len = annex_b.len();
    while i + 3 < len {
        let sc_len = if annex_b[i] == 0 && annex_b[i + 1] == 0 && annex_b[i + 2] == 1 {
            3
        } else if i + 4 < len
            && annex_b[i] == 0
            && annex_b[i + 1] == 0
            && annex_b[i + 2] == 0
            && annex_b[i + 3] == 1
        {
            4
        } else {
            i += 1;
            continue;
        };
        let nal_idx = i + sc_len;
        if nal_idx < len {
            let nal_type = annex_b[nal_idx] & 0x1F;
            if nal_type == 5 {
                return true;
            }
        }
        i = nal_idx + 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_idr_with_three_and_four_byte_start_codes() {
        assert!(h264_has_idr(&[0, 0, 0, 1, 0x67, 0x42, 0, 0, 1, 0x65, 0x88]));
        assert!(h264_has_idr(&[0, 0, 0, 1, 0x25, 0xAA]));
        assert!(!h264_has_idr(&[0, 0, 0, 1, 0x41, 0x9A, 0, 0, 1, 0x06, 0x05]));
        assert!(!h264_has_idr(&[]));
    }
}
