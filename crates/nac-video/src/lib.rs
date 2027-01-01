//! Minimal media primitives for video playback: MPEG-TS demuxer, AAC + PulseAudio output/clock,
//! and the [`decoder::VideoDecoder`] trait.

pub mod audio;
pub mod decoder;
pub mod demux;
#[cfg(feature = "vpu")]
pub mod vpu;
