//! Pure MPEG-TS demuxer for H.264 (`0x1B`) and AAC ADTS (`0x0F`) elementary streams.
//!
//! Handles PAT (`PID 0x0000`), PMT discovery, PES packet reassembly (capped at 512 KiB per
//! access unit), 90 kHz 33-bit PTS unwrapping, H.264 IDR keyframe detection, arbitrary chunk
//! splits, and sync-byte (`0x47`) resynchronization.

use crate::decoder::h264_has_idr;

/// MPEG-TS fixed packet size in bytes.
pub const TS_PACKET_SIZE: usize = 188;
const TS_SYNC_BYTE: u8 = 0x47;
const STREAM_TYPE_H264: u8 = 0x1B;
const STREAM_TYPE_AAC_ADTS: u8 = 0x0F;
const PTS_WRAP_TICKS: u64 = 1u64 << 33;
/// Cap individual PES buffers to 512 KiB so corrupt streams cannot exhaust RAM.
const MAX_PES_BYTES: usize = 512 * 1024;

/// Elementary stream kind extracted from MPEG-TS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamKind {
    VideoH264,
    AudioAac,
}

/// Reassembled PES elementary stream access unit with unwrapped microsecond timestamps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ElementaryPacket {
    pub kind: StreamKind,
    /// Presentation timestamp in microseconds (unwrapped across 33-bit 90 kHz rollovers).
    pub pts_us: Option<u64>,
    /// `true` when `kind == StreamKind::VideoH264` and the payload contains an IDR slice.
    pub is_keyframe: bool,
    /// Elementary stream bytes (H.264 Annex-B NALUs or AAC ADTS frames).
    pub data: Vec<u8>,
}

#[derive(Default)]
struct PesAssembler {
    active: bool,
    pts_us: Option<u64>,
    buf: Vec<u8>,
}

impl PesAssembler {
    fn flush(&mut self, kind: StreamKind, out: &mut Vec<ElementaryPacket>) {
        if self.active && !self.buf.is_empty() {
            let data = std::mem::take(&mut self.buf);
            let is_keyframe = kind == StreamKind::VideoH264 && h264_has_idr(&data);
            out.push(ElementaryPacket { kind, pts_us: self.pts_us, is_keyframe, data });
        }
        self.active = false;
        self.pts_us = None;
        self.buf.clear();
    }
}

#[derive(Default)]
struct PtsUnwrapper {
    last_raw: Option<u64>,
    epoch: u64,
}

impl PtsUnwrapper {
    fn unwrap_us(&mut self, raw_90khz: u64) -> u64 {
        let raw = raw_90khz & (PTS_WRAP_TICKS - 1);
        if let Some(prev) = self.last_raw {
            let half = PTS_WRAP_TICKS / 2;
            if raw + half < prev {
                self.epoch = self.epoch.saturating_add(PTS_WRAP_TICKS);
            }
        }
        self.last_raw = Some(raw);
        let ticks = self.epoch + raw;
        // Convert 90 kHz ticks to microseconds without u64 overflow (`ticks * 100 / 9`).
        (ticks / 90) * 1000 + ((ticks % 90) * 1000) / 90
    }
}

/// Streaming MPEG-TS demuxer supporting incremental byte feeds.
#[derive(Default)]
pub struct TsDemuxer {
    stash: Vec<u8>,
    pmt_pid: Option<u16>,
    video_pid: Option<u16>,
    audio_pid: Option<u16>,
    video_pes: PesAssembler,
    audio_pes: PesAssembler,
    video_pts: PtsUnwrapper,
    audio_pts: PtsUnwrapper,
}

impl TsDemuxer {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub fn video_pid(&self) -> Option<u16> {
        self.video_pid
    }

    #[cfg(test)]
    pub fn audio_pid(&self) -> Option<u16> {
        self.audio_pid
    }

    /// Feeds arbitrary bytes of an MPEG-TS stream and appends any completed PES packets to `out`.
    pub fn push(&mut self, bytes: &[u8], out: &mut Vec<ElementaryPacket>) {
        self.stash.extend_from_slice(bytes);
        let mut off = 0usize;

        while off + TS_PACKET_SIZE <= self.stash.len() {
            if self.stash[off] != TS_SYNC_BYTE {
                off += 1;
                continue;
            }
            if off + TS_PACKET_SIZE < self.stash.len()
                && self.stash[off + TS_PACKET_SIZE] != TS_SYNC_BYTE
            {
                off += 1;
                continue;
            }
            let mut pkt = [0u8; TS_PACKET_SIZE];
            pkt.copy_from_slice(&self.stash[off..off + TS_PACKET_SIZE]);
            self.process_packet(&pkt, out);
            off += TS_PACKET_SIZE;
        }

        if off > 0 {
            self.stash.drain(..off);
        }
    }

    /// Flushes any in-progress PES packets at end-of-stream.
    pub fn finish(&mut self, out: &mut Vec<ElementaryPacket>) {
        self.video_pes.flush(StreamKind::VideoH264, out);
        self.audio_pes.flush(StreamKind::AudioAac, out);
    }

    fn process_packet(&mut self, pkt: &[u8; TS_PACKET_SIZE], out: &mut Vec<ElementaryPacket>) {
        let tei = (pkt[1] & 0x80) != 0;
        if tei {
            return;
        }
        let pusi = (pkt[1] & 0x40) != 0;
        let pid = (((pkt[1] & 0x1F) as u16) << 8) | (pkt[2] as u16);
        let afc = (pkt[3] >> 4) & 0x03;

        if (afc & 0x01) == 0 {
            return;
        }
        let mut pos = 4usize;
        if (afc & 0x02) != 0 {
            if pos >= TS_PACKET_SIZE {
                return;
            }
            let af_len = pkt[pos] as usize;
            pos = pos.saturating_add(1 + af_len);
            if pos >= TS_PACKET_SIZE {
                return;
            }
        }
        let payload = &pkt[pos..];

        if pid == 0x0000 {
            self.parse_pat(payload, pusi);
        } else if Some(pid) == self.pmt_pid {
            self.parse_pmt(payload, pusi);
        } else if Some(pid) == self.video_pid {
            Self::feed_pes(
                StreamKind::VideoH264,
                &mut self.video_pes,
                &mut self.video_pts,
                payload,
                pusi,
                out,
            );
        } else if Some(pid) == self.audio_pid {
            Self::feed_pes(
                StreamKind::AudioAac,
                &mut self.audio_pes,
                &mut self.audio_pts,
                payload,
                pusi,
                out,
            );
        }
    }

    fn parse_pat(&mut self, payload: &[u8], pusi: bool) {
        if !pusi || payload.is_empty() {
            return;
        }
        let pointer = payload[0] as usize;
        let Some(sec) = payload.get(1 + pointer..) else {
            return;
        };
        if sec.len() < 12 || sec[0] != 0x00 {
            return;
        }
        let section_len = (((sec[1] & 0x0F) as usize) << 8) | (sec[2] as usize);
        let end = (3 + section_len).min(sec.len()).saturating_sub(4);
        let mut i = 8usize;
        while i + 4 <= end {
            let prog_num = u16::from_be_bytes([sec[i], sec[i + 1]]);
            let pid = (((sec[i + 2] & 0x1F) as u16) << 8) | (sec[i + 3] as u16);
            if prog_num != 0 {
                self.pmt_pid = Some(pid);
                break;
            }
            i += 4;
        }
    }

    fn parse_pmt(&mut self, payload: &[u8], pusi: bool) {
        if !pusi || payload.is_empty() {
            return;
        }
        let pointer = payload[0] as usize;
        let Some(sec) = payload.get(1 + pointer..) else {
            return;
        };
        if sec.len() < 12 || sec[0] != 0x02 {
            return;
        }
        let section_len = (((sec[1] & 0x0F) as usize) << 8) | (sec[2] as usize);
        let end = (3 + section_len).min(sec.len()).saturating_sub(4);
        let prog_info_len = (((sec[10] & 0x0F) as usize) << 8) | (sec[11] as usize);
        let mut i = 12 + prog_info_len;
        while i + 5 <= end {
            let stream_type = sec[i];
            let es_pid = (((sec[i + 1] & 0x1F) as u16) << 8) | (sec[i + 2] as u16);
            let es_info_len = (((sec[i + 3] & 0x0F) as usize) << 8) | (sec[i + 4] as usize);
            match stream_type {
                STREAM_TYPE_H264 if self.video_pid.is_none() => self.video_pid = Some(es_pid),
                STREAM_TYPE_AAC_ADTS if self.audio_pid.is_none() => self.audio_pid = Some(es_pid),
                _ => {}
            }
            i = i.saturating_add(5 + es_info_len);
        }
    }

    fn feed_pes(
        kind: StreamKind,
        pes: &mut PesAssembler,
        pts_unwrapper: &mut PtsUnwrapper,
        payload: &[u8],
        pusi: bool,
        out: &mut Vec<ElementaryPacket>,
    ) {
        if pusi {
            pes.flush(kind, out);
            if payload.len() < 9 || payload[0] != 0 || payload[1] != 0 || payload[2] != 1 {
                return;
            }
            let flags = payload[7];
            let hdr_len = payload[8] as usize;
            let body_start = 9 + hdr_len;
            if body_start > payload.len() {
                return;
            }
            let mut pts_us = None;
            let pts_dts_flags = (flags >> 6) & 0x03;
            if (pts_dts_flags == 2 || pts_dts_flags == 3)
                && payload.len() >= 14
                && let Some(raw_pts) = parse_pes_timestamp(&payload[9..14])
            {
                pts_us = Some(pts_unwrapper.unwrap_us(raw_pts));
            }
            pes.active = true;
            pes.pts_us = pts_us;
            let body = &payload[body_start..];
            if body.len() <= MAX_PES_BYTES {
                pes.buf.extend_from_slice(body);
            }
        } else if pes.active && pes.buf.len().saturating_add(payload.len()) <= MAX_PES_BYTES {
            pes.buf.extend_from_slice(payload);
        }
    }
}

fn parse_pes_timestamp(b: &[u8]) -> Option<u64> {
    if b.len() < 5 {
        return None;
    }
    let p32_30 = ((b[0] as u64) >> 1) & 0x07;
    let p29_22 = b[1] as u64;
    let p21_15 = ((b[2] as u64) >> 1) & 0x7F;
    let p14_7 = b[3] as u64;
    let p6_0 = ((b[4] as u64) >> 1) & 0x7F;
    Some((p32_30 << 30) | (p29_22 << 22) | (p21_15 << 15) | (p14_7 << 7) | p6_0)
}

/// The first H.264 SPS NAL unit (type 7) in `annex_b`, without its start code and the zeros that may
/// follow it, so that two of them can be compared.
#[cfg(feature = "vpu")]
pub(crate) fn annexb_sps(annex_b: &[u8]) -> Option<&[u8]> {
    let (_, nal) = scan_annexb_nals(annex_b).find(|(nal_type, _)| *nal_type == 7)?;
    let start = nal.iter().position(|b| *b != 0)? + 1;
    let end = nal.iter().rposition(|b| *b != 0)? + 1;
    nal.get(start..end)
}

/// Extracts all H.264 SPS (type 7) and PPS (type 8) NAL units (with their start codes) from
/// `annex_b`, returning `Some(bytes)` only when at least one SPS is present.
pub fn extract_annexb_sps_pps(annex_b: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut has_sps = false;
    for (nal_type, slice) in scan_annexb_nals(annex_b) {
        if nal_type == 7 || nal_type == 8 {
            if nal_type == 7 {
                has_sps = true;
            }
            out.extend_from_slice(slice);
        }
    }
    has_sps.then_some(out)
}

fn scan_annexb_nals(data: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
        let mut i = from;
        while i + 3 <= data.len() {
            if data[i] == 0 && data[i + 1] == 0 {
                if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                    return Some((i, 4));
                }
                if data[i + 2] == 1 {
                    return Some((i, 3));
                }
            }
            i += 1;
        }
        None
    }

    let mut next_sc = find_start_code(data, 0);
    std::iter::from_fn(move || {
        while let Some((pos, sc)) = next_sc {
            let after = find_start_code(data, pos + sc);
            next_sc = after;
            let end = after.map_or(data.len(), |(p, _)| p);
            if let Some(&nal_hdr) = data.get(pos + sc) {
                return Some((nal_hdr & 0x1f, &data[pos..end]));
            }
        }
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_ts_packet(pid: u16, pusi: bool, payload: &[u8]) -> [u8; TS_PACKET_SIZE] {
        let mut pkt = [0xFFu8; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = (if pusi { 0x40 } else { 0 }) | ((pid >> 8) as u8 & 0x1F);
        pkt[2] = (pid & 0xFF) as u8;
        let max_pay = TS_PACKET_SIZE - 4;
        if payload.len() >= max_pay {
            pkt[3] = 0x10;
            pkt[4..].copy_from_slice(&payload[..max_pay]);
        } else {
            let pad = max_pay - payload.len();
            if pad == 1 {
                pkt[3] = 0x30;
                pkt[4] = 0;
                pkt[5..5 + payload.len()].copy_from_slice(payload);
            } else {
                pkt[3] = 0x30;
                pkt[4] = (pad - 1) as u8;
                pkt[5] = 0;
                for b in &mut pkt[6..4 + pad] {
                    *b = 0xFF;
                }
                pkt[4 + pad..4 + pad + payload.len()].copy_from_slice(payload);
            }
        }
        pkt
    }

    fn encode_pts(ticks: u64) -> [u8; 5] {
        [
            0x21 | (((ticks >> 30) as u8 & 0x07) << 1),
            ((ticks >> 22) & 0xFF) as u8,
            0x01 | (((ticks >> 15) as u8 & 0x7F) << 1),
            ((ticks >> 7) & 0xFF) as u8,
            0x01 | ((ticks as u8 & 0x7F) << 1),
        ]
    }

    #[test]
    fn demuxes_pat_pmt_video_keyframe_and_audio_across_chunk_splits() {
        let pat_sec: [u8; 17] = [
            0x00, 0x00, 0xB0, 0x0D, 0x00, 0x01, 0xC1, 0x00, 0x00, 0x00, 0x01, 0xE1, 0x00, 0x00,
            0x00, 0x00, 0x00,
        ];
        let pmt_sec: [u8; 27] = [
            0x00,
            0x02,
            0xB0,
            0x17,
            0x00,
            0x01,
            0xC1,
            0x00,
            0x00,
            0xE1,
            0x01,
            0xF0,
            0x00,
            STREAM_TYPE_H264,
            0xE1,
            0x01,
            0xF0,
            0x00,
            STREAM_TYPE_AAC_ADTS,
            0xE1,
            0x02,
            0xF0,
            0x00,
            0x00,
            0x00,
            0x00,
            0x00,
        ];

        let mut vpes = vec![0x00, 0x00, 0x01, 0xE0, 0x00, 0x00, 0x80, 0x80, 0x05];
        vpes.extend_from_slice(&encode_pts(90_000));
        vpes.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x65, 0xAA, 0xBB]);

        let mut apes = vec![0x00, 0x00, 0x01, 0xC0, 0x00, 0x00, 0x80, 0x80, 0x05];
        apes.extend_from_slice(&encode_pts(180_000));
        apes.extend_from_slice(&[0xFF, 0xF1, 0x50, 0x80, 0x02, 0x1F, 0xFC]);

        let mut stream = Vec::new();
        stream.extend_from_slice(&[0x12, 0x34, 0x47, 0x99]);
        stream.extend_from_slice(&make_ts_packet(0x0000, true, &pat_sec));
        stream.extend_from_slice(&make_ts_packet(0x0100, true, &pmt_sec));
        stream.extend_from_slice(&make_ts_packet(0x0101, true, &vpes));
        stream.extend_from_slice(&make_ts_packet(0x0102, true, &apes));

        let mut demux = TsDemuxer::new();
        let mut out = Vec::new();
        for chunk in stream.chunks(13) {
            demux.push(chunk, &mut out);
        }
        demux.finish(&mut out);

        assert_eq!(demux.video_pid(), Some(0x0101));
        assert_eq!(demux.audio_pid(), Some(0x0102));
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].kind, StreamKind::VideoH264);
        assert_eq!(out[0].pts_us, Some(1_000_000));
        assert!(out[0].is_keyframe);
        assert_eq!(out[0].data, vec![0x00, 0x00, 0x00, 0x01, 0x65, 0xAA, 0xBB]);
        assert_eq!(out[1].kind, StreamKind::AudioAac);
        assert_eq!(out[1].pts_us, Some(2_000_000));
        assert!(!out[1].is_keyframe);
    }

    #[test]
    fn pts_unwrapper_handles_33bit_rollover_monotonically() {
        let mut u = PtsUnwrapper::default();
        let near_max = PTS_WRAP_TICKS - 90_000;
        let t1 = u.unwrap_us(near_max);
        let t2 = u.unwrap_us(90_000);
        assert_eq!(t2 - t1, 2_000_000);
    }

    #[test]
    fn annexb_sps_pps_extraction_handles_3_and_4_byte_start_codes() {
        let idr_only = [0x00, 0x00, 0x00, 0x01, 0x65, 0xaa, 0xbb];
        assert!(extract_annexb_sps_pps(&idr_only).is_none());

        let with_params = [
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x1f, // SPS (4-byte SC)
            0x00, 0x00, 0x01, 0x68, 0xee, 0x3c, // PPS (3-byte SC)
            0x00, 0x00, 0x00, 0x01, 0x65, 0x88, // IDR
        ];
        let extracted = extract_annexb_sps_pps(&with_params).expect("SPS+PPS");
        assert_eq!(
            extracted,
            vec![
                0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x1f, 0x00, 0x00, 0x01, 0x68, 0xee, 0x3c
            ]
        );
    }
}
