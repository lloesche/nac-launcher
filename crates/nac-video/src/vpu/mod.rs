//! Safe i.MX6 `libvpu.so.4` H.264 decoder implementing [`VideoDecoder`].
//!
//! Copy-only v1 design: owns the single `libvpu.so.4` instance on the playback/decode thread,
//! enforces a 1 s monotonic hang timeout with `vpu_DecUpdateBitstreamBuffer(0)` + `vpu_SWReset(0)`,
//! copies decoded NV12 frames into ordinary [`Nv12Frame`] buffers, and clears the display flag
//! immediately on the same thread. All `unsafe` FFI is confined to [`ffi`], and [`chip`] sees to it
//! that there is one decoder at a time and that the process doesn't end during a decode.
//!
//! The decoder isn't drained at the end of a film: the last few pictures, which it holds back
//! because of B-frames, aren't shown.

pub mod chip;
pub mod ffi;

use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use nac_draw::{Nv12ColorSpace, Nv12Frame};

use crate::decoder::{DecodedFrame, DecoderError, VideoDecoder};
use crate::demux::annexb_sps;
use chip::Claim;
use ffi::{
    BS_MODE_PIC_END, DecBufInfo, DecHandle, DecInitialInfo, DecOpenParam, DecOutputInfo, DecParam,
    FrameBuffer, PS_SLICE_SAVE_SIZE, RETCODE_FRAME_NOT_COMPLETE, RETCODE_SUCCESS, STD_AVC,
    VpuMemDesc, VpuOps,
};

/// Sentinel checked by `release/bundle.sh` so the opt-in VPU decoder never ships accidentally
/// before real-car verification passes.
#[used]
static VPU_DECODER_SENTINEL: &[u8] = b"NAC_VPU_DECODER_DO_NOT_SHIP";

/// Default monotonic wall-clock timeout waiting for one hardware frame decode (1 s).
pub const DEFAULT_HANG_TIMEOUT: Duration = Duration::from_secs(1);
/// Default bitstream ring buffer size (512 KiB, 1024-byte aligned).
const BITSTREAM_BUF_SIZE: i32 = 512 * 1024;
/// Extra framebuffers allocated above `minFrameBufferCount` (matching the head unit's player).
const EXTRA_FRAME_BUFFERS: usize = 6;
/// Upper bound on registered framebuffers. Together with [`MAX_PIC_W`] and [`MAX_PIC_H`] it limits
/// the DMA memory that a broken or unexpected SPS can ask for (about 20 MiB).
const MAX_FRAME_BUFFERS: usize = 32;
/// Maximum consecutive failed frames before declaring the stream unplayable.
const MAX_CONSECUTIVE_ERRORS: u32 = 16;
/// Target touchscreen canvas dimensions for aspect-preserving destination rectangles.
const TARGET_W: u32 = 800;
const TARGET_H: u32 = 424;
/// Largest coded picture taken: the one asked of the server (the target size) in whole macroblocks
/// of 16 pixels, and one macroblock more.
const MAX_PIC_W: u32 = align_up(TARGET_W, 16) + 16;
const MAX_PIC_H: u32 = align_up(TARGET_H, 16) + 16;

/// Returns `true` if `dev_path` exists and any process other than `self_pid` has an open fd to it.
///
/// If `dev_path` does not exist (such as on an emulated unit without `/dev/mxc_vpu`), returns
/// `false` so software-VPU testing proceeds normally. If `proc_root` can't be read, nobody knows, and
/// the device counts as busy.
pub fn is_mxc_vpu_busy_in(dev_path: &Path, proc_root: &Path, self_pid: u32) -> bool {
    if !dev_path.exists() {
        return false;
    }
    let Ok(entries) = fs::read_dir(proc_root) else {
        return true;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        let fd_dir = entry.path().join("fd");
        let Ok(fds) = fs::read_dir(fd_dir) else {
            continue;
        };
        for fd in fds.flatten() {
            if let Ok(target) = fs::read_link(fd.path())
                && target == dev_path
            {
                return true;
            }
        }
    }
    false
}

/// Hardware H.264 decoder backed by `libvpu.so.4` (or a mock [`VpuOps`] in host tests).
pub struct VpuDecoder<O: VpuOps> {
    ops: O,
    hang_timeout: Duration,
    vpu_init_ok: bool,
    handle: DecHandle,
    bs: VpuMemDesc,
    ps: VpuMemDesc,
    sl: VpuMemDesc,
    yuv: Vec<VpuMemDesc>,
    mv: Vec<VpuMemDesc>,
    slot_pts: Vec<Option<u64>>,
    stride: u32,
    coded_h: u32,
    init_crop: (u32, u32, u32, u32),
    /// The stream's format, which the framebuffers are made for; `None` until they are registered.
    sps: Option<Vec<u8>>,
    /// A decode didn't end properly, so there is no further one.
    poisoned: bool,
    /// The library needs a reset before anything else, and may be holding its lock.
    needs_reset: bool,
    awaiting_keyframe: bool,
    consecutive_errors: u32,
    /// Last, so that the chip is free only when all else is gone.
    claim: Claim,
}

/// Opens the platform `libvpu.so.4` hardware H.264 decoder behind [`VideoDecoder`]. If another one in
/// this process is still closing, waits for it, but not once `stop` is set.
///
/// On non-Linux-glibc targets (e.g. host unit tests or musl builds), returns
/// [`DecoderError::Unavailable`] without touching any C library.
pub fn open(stop: &AtomicBool) -> Result<Box<dyn VideoDecoder>, DecoderError> {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        let claim = chip::claim(stop)?;
        let lib = ffi::LibVpu::load().map_err(DecoderError::Unavailable)?;
        Ok(Box::new(VpuDecoder::with_ops(lib, claim, DEFAULT_HANG_TIMEOUT)?))
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    {
        let _ = stop;
        Err(DecoderError::Unavailable("libvpu.so.4 is only available on Linux glibc builds".into()))
    }
}

impl<O: VpuOps> VpuDecoder<O> {
    /// Creates a [`VpuDecoder`] over `ops`, checking device occupancy, blocking termination
    /// signals on the decode thread, calling `vpu_Init`, allocating bitstream/PS/slice buffers,
    /// and calling `vpu_DecOpen`.
    pub fn with_ops(ops: O, claim: Claim, hang_timeout: Duration) -> Result<Self, DecoderError> {
        // Touch sentinel so it is retained when the `vpu` feature is enabled.
        std::hint::black_box(VPU_DECODER_SENTINEL[0]);

        if ops.is_device_busy() {
            return Err(DecoderError::Busy("video hardware is in use by another process".into()));
        }
        ops.block_term_signals();

        let mut dec = Self {
            ops,
            hang_timeout,
            vpu_init_ok: false,
            handle: DecHandle::NULL,
            bs: VpuMemDesc::default(),
            ps: VpuMemDesc::default(),
            sl: VpuMemDesc::default(),
            yuv: Vec::new(),
            mv: Vec::new(),
            slot_pts: Vec::new(),
            stride: 0,
            coded_h: 0,
            init_crop: (0, 0, 0, 0),
            sps: None,
            poisoned: false,
            needs_reset: false,
            awaiting_keyframe: true,
            consecutive_errors: 0,
            claim,
        };
        // After `dec`, so that it is over before a failure drops `dec`, which makes calls itself.
        let _call = dec.claim.start_call()?;

        let rc = dec.ops.vpu_init();
        if rc != RETCODE_SUCCESS {
            return Err(DecoderError::Unavailable(format!("vpu_Init failed ({rc})")));
        }
        dec.vpu_init_ok = true;

        dec.bs = dec.alloc_dma(BITSTREAM_BUF_SIZE, true)?;
        dec.ps = dec.alloc_dma(PS_SLICE_SAVE_SIZE, false)?;
        dec.sl = dec.alloc_dma(PS_SLICE_SAVE_SIZE, false)?;

        let param = DecOpenParam {
            bitstream_format: STD_AVC,
            bitstream_buffer: dec.bs.phy_addr,
            bitstream_buffer_size: dec.bs.size,
            reorder_enable: 1,
            chroma_interleave: 1,
            pic_width: 800,
            pic_height: 432,
            ps_save_buffer: dec.ps.phy_addr,
            ps_save_buffer_size: dec.ps.size,
            map_type: 0,
            tiled2_linear_enable: 0,
            bitstream_mode: BS_MODE_PIC_END,
            jpg_line_buffer_mode: 0,
            ..DecOpenParam::default()
        };
        dec.handle = dec
            .ops
            .dec_open(&param)
            .map_err(|rc| DecoderError::Unavailable(format!("vpu_DecOpen failed ({rc})")))?;

        Ok(dec)
    }

    fn alloc_dma(&self, size: i32, map_virt: bool) -> Result<VpuMemDesc, DecoderError> {
        let mut desc = VpuMemDesc { size, ..VpuMemDesc::default() };
        let rc = self.ops.io_get_phy_mem(&mut desc);
        if rc != RETCODE_SUCCESS || desc.phy_addr == 0 {
            return Err(DecoderError::Decode(format!("IOGetPhyMem({size}) failed ({rc})")));
        }
        if map_virt {
            // `IOGetVirtMem` returns the mapped address (which may be negative as `i32` on 32-bit
            // ARM) or `-1` on failure.
            let vrc = self.ops.io_get_virt_mem(&mut desc);
            if vrc == -1 || desc.virt_uaddr == 0 {
                let _ = self.ops.io_free_phy_mem(&mut desc);
                return Err(DecoderError::Decode(format!("IOGetVirtMem({size}) failed ({vrc})")));
            }
        }
        Ok(desc)
    }

    fn free_dma(&self, desc: &mut VpuMemDesc) {
        if desc.virt_uaddr != 0 {
            let _ = self.ops.io_free_virt_mem(desc);
            desc.virt_uaddr = 0;
        }
        if desc.phy_addr != 0 {
            let _ = self.ops.io_free_phy_mem(desc);
            desc.phy_addr = 0;
        }
    }

    /// Returns `false`, with nothing fed, if `data` is larger than the free space.
    fn feed_bitstream(&self, data: &[u8]) -> Result<bool, DecoderError> {
        let bs_cap = self.bs.size.max(0) as usize;
        let (_rd, wr, space) = self.ops.dec_get_bitstream_buffer(self.handle).map_err(|rc| {
            DecoderError::Decode(format!("vpu_DecGetBitstreamBuffer failed ({rc})"))
        })?;
        if data.len() > bs_cap.min(space as usize) {
            return Ok(false);
        }
        if wr < self.bs.phy_addr {
            return Err(DecoderError::Decode("invalid bitstream write pointer".into()));
        }
        let off = (wr - self.bs.phy_addr) as usize;
        if off > bs_cap {
            return Err(DecoderError::Decode("bitstream write offset out of bounds".into()));
        }
        let first = (bs_cap - off).min(data.len());
        if first > 0 && !self.ops.write_dma(&self.bs, off, &data[..first]) {
            return Err(DecoderError::Decode("bitstream DMA write failed".into()));
        }
        if first < data.len() && !self.ops.write_dma(&self.bs, 0, &data[first..]) {
            return Err(DecoderError::Decode("bitstream DMA wrap write failed".into()));
        }
        let rc = self.ops.dec_update_bitstream_buffer(self.handle, data.len() as i32);
        if rc != RETCODE_SUCCESS {
            return Err(DecoderError::Decode(format!(
                "vpu_DecUpdateBitstreamBuffer failed ({rc})"
            )));
        }
        Ok(true)
    }

    fn init_sequence(&mut self) -> Result<(), DecoderError> {
        // Without it, the library can wait forever in `vpu_DecGetInitialInfo`, holding its lock.
        let rc = self.ops.dec_set_esc_seq_init(self.handle, 1);
        if rc != RETCODE_SUCCESS {
            return Err(DecoderError::Decode(format!("vpu_DecSetEscSeqInit failed ({rc})")));
        }
        let mut info = DecInitialInfo::default();
        let rc = self.ops.dec_get_initial_info(self.handle, &mut info);
        let _ = self.ops.dec_set_esc_seq_init(self.handle, 0);
        if rc != RETCODE_SUCCESS {
            return Err(DecoderError::Decode(format!("vpu_DecGetInitialInfo failed ({rc})")));
        }
        if info.interlace != 0 {
            return Err(DecoderError::Unsupported("interlaced H.264 is not supported".into()));
        }
        if info.pic_width < 64 || info.pic_height < 64 || info.min_frame_buffer_count < 1 {
            return Err(DecoderError::Unsupported(format!(
                "invalid stream geometry {}x{} min_fb={}",
                info.pic_width, info.pic_height, info.min_frame_buffer_count
            )));
        }
        if info.pic_width as u32 > MAX_PIC_W || info.pic_height as u32 > MAX_PIC_H {
            return Err(DecoderError::Unsupported(format!(
                "{}x{} is larger than {MAX_PIC_W}x{MAX_PIC_H}",
                info.pic_width, info.pic_height
            )));
        }

        let stride = align_up(info.pic_width as u32, 16);
        let coded_h = align_up(info.pic_height as u32, 16);
        let n_fb =
            ((info.min_frame_buffer_count as usize) + EXTRA_FRAME_BUFFERS).min(MAX_FRAME_BUFFERS);
        let y_bytes = stride * coded_h;
        let yuv_bytes = y_bytes * 3 / 2;
        let mv_bytes = y_bytes / 4;

        let mut fbs = Vec::with_capacity(n_fb);
        for i in 0..n_fb {
            let yuv = self.alloc_dma(yuv_bytes as i32, true)?;
            let yuv_phy = yuv.phy_addr;
            self.yuv.push(yuv);
            let mv = self.alloc_dma(mv_bytes as i32, false)?;
            let mv_phy = mv.phy_addr;
            self.mv.push(mv);
            fbs.push(FrameBuffer {
                stride_y: stride as i32,
                stride_c: stride as i32,
                my_index: i as i32,
                buf_y: yuv_phy,
                buf_cb: yuv_phy.wrapping_add(y_bytes),
                buf_cr: 0,
                buf_mv_col: mv_phy,
            });
        }

        let mut buf_info = DecBufInfo {
            slice_save_buffer: self.sl.phy_addr,
            slice_save_buffer_size: self.sl.size,
            ..DecBufInfo::default()
        };
        let reg_rc =
            self.ops.dec_register_frame_buffer(self.handle, &mut fbs, stride as i32, &mut buf_info);
        if reg_rc != RETCODE_SUCCESS {
            return Err(DecoderError::Decode(format!(
                "vpu_DecRegisterFrameBuffer failed ({reg_rc})"
            )));
        }
        for i in 0..n_fb {
            let crc = self.ops.dec_clr_disp_flag(self.handle, i as i32);
            if crc != RETCODE_SUCCESS {
                return Err(DecoderError::Decode(format!(
                    "vpu_DecClrDispFlag({i}) failed ({crc})"
                )));
            }
        }

        self.stride = stride;
        self.coded_h = coded_h;
        self.init_crop = resolve_crop(
            info.pic_crop_rect,
            info.pic_width as u32,
            info.pic_height as u32,
            stride,
            coded_h,
        );
        self.slot_pts = vec![None; n_fb];
        Ok(())
    }

    /// Resets the chip, which also gives the library's lock back. Returns `false` if that failed.
    fn reset_chip(&mut self) -> bool {
        let _ = self.ops.dec_update_bitstream_buffer(self.handle, 0);
        self.needs_reset = self.ops.sw_reset(self.handle, 0) != RETCODE_SUCCESS;
        !self.needs_reset
    }

    /// Ends a decode that `vpu_DecGetOutputInfo` didn't end. The decoder can only be closed then.
    fn abort_decode(&mut self, why: String) -> DecoderError {
        self.poisoned = true;
        let and = if self.reset_chip() { "" } else { ", and vpu_SWReset failed" };
        DecoderError::Decode(format!("{why}{and}"))
    }

    /// Closes the library's instance, with a second try. Only a decode of our own that is still
    /// running calls for a reset: after any other error it could hit another process's decode.
    fn close(&mut self) -> bool {
        for _ in 0..2 {
            if self.needs_reset && !self.reset_chip() {
                return false;
            }
            match self.ops.dec_close(self.handle) {
                RETCODE_SUCCESS => return true,
                RETCODE_FRAME_NOT_COMPLETE => self.needs_reset = true,
                _ => {}
            }
        }
        false
    }

    /// Goes on at the next key frame after a picture that can't be decoded, unless that happens too
    /// often in a row.
    fn skip_to_keyframe(&mut self, why: &str) -> Result<(), DecoderError> {
        self.awaiting_keyframe = true;
        self.consecutive_errors += 1;
        if self.consecutive_errors >= MAX_CONSECUTIVE_ERRORS {
            return Err(DecoderError::Decode(format!(
                "{why} ({} consecutive errors)",
                self.consecutive_errors
            )));
        }
        Ok(())
    }

    fn decode_one_frame(
        &mut self,
        pts_us: Option<u64>,
    ) -> Result<Option<DecodedFrame>, DecoderError> {
        let param = DecParam::default();
        let rc = self.ops.dec_start_one_frame(self.handle, &param);
        if rc != RETCODE_SUCCESS {
            return Err(DecoderError::Decode(format!("vpu_DecStartOneFrame failed ({rc})")));
        }

        // Strict monotonic wall-clock hang guard inside the global VPU lock window:
        // do nothing but wait; on timeout, run Update(0) + SWReset(0) and NEVER call GetOutputInfo.
        let started = Instant::now();
        while self.ops.is_busy() != 0 {
            if started.elapsed() >= self.hang_timeout {
                return Err(self.abort_decode("VPU decode timed out".into()));
            }
            let _ = self.ops.wait_for_int(200);
        }

        let mut out = DecOutputInfo::default();
        let orc = self.ops.dec_get_output_info(self.handle, &mut out);
        if orc != RETCODE_SUCCESS {
            return Err(self.abort_decode(format!("vpu_DecGetOutputInfo failed ({orc})")));
        }

        if (out.decoding_success & 1) == 0 {
            if out.index_frame_display >= 0 {
                let _ = self.ops.dec_clr_disp_flag(self.handle, out.index_frame_display);
            }
            if (out.decoding_success & 0x10) != 0 {
                return Ok(None);
            }
            self.skip_to_keyframe(&format!("VPU decoding_success=0x{:x}", out.decoding_success))?;
            return Ok(None);
        }
        self.consecutive_errors = 0;

        if out.index_frame_decoded >= 0
            && let Some(slot) = self.slot_pts.get_mut(out.index_frame_decoded as usize)
        {
            *slot = pts_us;
        }

        let disp = out.index_frame_display;
        if disp < 0 {
            return Ok(None);
        }
        let disp_idx = disp as usize;
        let Some(yuv_desc) = self.yuv.get(disp_idx) else {
            return Err(DecoderError::Decode(format!("display index {disp} out of range")));
        };

        let frame_res = if out.num_of_err_mbs > 0 {
            Ok(None)
        } else {
            let y_len = (self.stride as usize) * (self.coded_h as usize);
            let y = self.ops.read_dma(yuv_desc, 0, y_len);
            let uv = self.ops.read_dma(yuv_desc, y_len, y_len / 2);
            if let (Some(y), Some(uv)) = (y, uv) {
                let pic_w =
                    if out.dec_pic_width > 0 { out.dec_pic_width as u32 } else { self.stride };
                let pic_h =
                    if out.dec_pic_height > 0 { out.dec_pic_height as u32 } else { self.coded_h };
                let crop = if out.dec_pic_crop[2] > out.dec_pic_crop[0]
                    && out.dec_pic_crop[3] > out.dec_pic_crop[1]
                {
                    resolve_crop(out.dec_pic_crop, pic_w, pic_h, self.stride, self.coded_h)
                } else {
                    self.init_crop
                };
                let dest = Nv12Frame::fit_dest(crop.2, crop.3, TARGET_W, TARGET_H);
                let out_pts = self.slot_pts.get(disp_idx).copied().flatten().or(pts_us);
                Ok(Some(DecodedFrame {
                    pts_us: out_pts,
                    frame: Nv12Frame {
                        id: 0,
                        y,
                        uv,
                        stride: self.stride,
                        coded_height: self.coded_h,
                        crop,
                        dest,
                        color_space: Nv12ColorSpace::from_vui(None, crop.3),
                    },
                }))
            } else {
                Err(DecoderError::Decode("framebuffer DMA read failed".into()))
            }
        };

        // Always clear the display flag between decodes so the framebuffer slot never leaks.
        let crc = self.ops.dec_clr_disp_flag(self.handle, disp);
        if crc != RETCODE_SUCCESS {
            return Err(DecoderError::Decode(format!("vpu_DecClrDispFlag({disp}) failed ({crc})")));
        }

        frame_res
    }
}

impl<O: VpuOps> VideoDecoder for VpuDecoder<O> {
    fn decode(
        &mut self,
        access_unit: &[u8],
        pts_us: Option<u64>,
        is_keyframe: bool,
    ) -> Result<Vec<DecodedFrame>, DecoderError> {
        if self.poisoned {
            return Err(DecoderError::Decode("VPU decoder is poisoned after timeout".into()));
        }
        if access_unit.is_empty() {
            return Ok(Vec::new());
        }

        let sps = annexb_sps(access_unit);
        if let Some(known) = &self.sps {
            if sps.is_some_and(|sps| sps != known) {
                return Err(DecoderError::Unsupported("the stream changed its format".into()));
            }
            if self.awaiting_keyframe && !is_keyframe {
                return Ok(Vec::new());
            }
        } else if sps.is_none() {
            return Ok(Vec::new());
        }

        let _call = self.claim.start_call()?;
        if !self.feed_bitstream(access_unit)? {
            self.skip_to_keyframe("access unit larger than the bitstream buffer's free space")?;
            return Ok(Vec::new());
        }
        if self.sps.is_none() {
            self.init_sequence()?;
            self.sps = sps.map(<[u8]>::to_vec);
        }
        self.awaiting_keyframe = false;
        Ok(self.decode_one_frame(pts_us)?.into_iter().collect())
    }

    fn reset(&mut self) {
        self.slot_pts.fill(None);
        self.awaiting_keyframe = true;
        if self.sps.is_some()
            && !self.poisoned
            && let Ok(_call) = self.claim.start_call()
        {
            let _ = self.ops.dec_bit_buffer_flush(self.handle);
        }
    }
}

impl<O: VpuOps> Drop for VpuDecoder<O> {
    fn drop(&mut self) {
        // Refused at the end of the process, which frees everything by itself.
        let Ok(_call) = self.claim.start_call() else { return };

        // Free DMA buffers ONLY after `vpu_DecClose` succeeds (or if `vpu_DecOpen` never succeeded):
        // the chip may still be writing to them, and another decoder would only hang.
        if !self.handle.is_null() && !self.close() {
            self.claim.keep();
        } else {
            let mut yuv = std::mem::take(&mut self.yuv);
            for d in &mut yuv {
                self.free_dma(d);
            }
            let mut mv = std::mem::take(&mut self.mv);
            for d in &mut mv {
                self.free_dma(d);
            }
            let mut bs = std::mem::take(&mut self.bs);
            self.free_dma(&mut bs);
            let mut ps = std::mem::take(&mut self.ps);
            self.free_dma(&mut ps);
            let mut sl = std::mem::take(&mut self.sl);
            self.free_dma(&mut sl);
        }

        if self.vpu_init_ok {
            self.ops.vpu_uninit();
            self.vpu_init_ok = false;
        }
    }
}

const fn align_up(v: u32, align: u32) -> u32 {
    (v + align - 1) & !(align - 1)
}

fn resolve_crop(
    rect: [u32; 4],
    pic_w: u32,
    pic_h: u32,
    stride: u32,
    coded_h: u32,
) -> (u32, u32, u32, u32) {
    let [left, top, right, bottom] = rect;
    if right > left && right <= stride && bottom > top && bottom <= coded_h {
        (left, top, right - left, bottom - top)
    } else {
        (0, 0, pic_w.min(stride).max(1), pic_h.min(coded_h).max(1))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, MutexGuard};

    use super::*;
    use chip::Chip;

    #[derive(Default)]
    struct MockState {
        calls: Vec<String>,
        device_busy: bool,
        init_rc: i32,
        dec_open_rc: i32,
        close_rc: i32,
        esc_seq_rc: i32,
        out_info_rc: i32,
        reset_rc: i32,
        /// The number of this call that returns a code fails, once.
        fail_call: Option<usize>,
        hang_forever: bool,
        busy_polls_before_done: usize,
        err_mbs: i32,
        crop_rect: [u32; 4],
        pic_w: i32,
        pic_h: i32,
        /// Sequence of `(index_frame_decoded, index_frame_display)` emitted per StartOneFrame.
        frame_plan: Vec<(i32, i32)>,
        frame_step: usize,
        next_phy: u32,
        dma: HashMap<u32, Vec<u8>>,
        bs_phy: u32,
        bs_size: u32,
        bs_wr: u32,
        in_decode: bool,
        esc_seq: i32,
        open: bool,
        freed_before_close: bool,
        clr_during_busy: bool,
        get_out_after_reset: bool,
        was_reset: bool,
    }

    impl MockState {
        /// Logs a call and returns its code: `rc`, or a failure if this is the one that is to fail.
        fn call(&mut self, name: impl Into<String>, rc: i32) -> i32 {
            self.calls.push(name.into());
            match &mut self.fail_call {
                Some(0) => {
                    self.fail_call = None;
                    -1
                }
                Some(n) => {
                    *n -= 1;
                    rc
                }
                None => rc,
            }
        }

        fn count(&self, name: &str) -> usize {
            self.calls.iter().filter(|c| *c == name).count()
        }
    }

    #[derive(Clone)]
    struct MockVpu(Arc<Mutex<MockState>>);

    impl MockVpu {
        fn new() -> Self {
            Self(Arc::new(Mutex::new(MockState {
                pic_w: 800,
                pic_h: 432,
                crop_rect: [0, 0, 800, 424],
                next_phy: 0x1000_0000,
                ..MockState::default()
            })))
        }

        fn state(&self) -> MutexGuard<'_, MockState> {
            self.0.lock().unwrap()
        }

        fn open(&self) -> Result<VpuDecoder<Self>, DecoderError> {
            self.open_on(Box::leak(Box::default()))
        }

        fn open_on(&self, chip: &'static Chip) -> Result<VpuDecoder<Self>, DecoderError> {
            let claim = chip.claim(&AtomicBool::new(false), Duration::ZERO)?;
            VpuDecoder::with_ops(self.clone(), claim, Duration::from_millis(40))
        }
    }

    impl VpuOps for MockVpu {
        fn is_device_busy(&self) -> bool {
            let mut s = self.0.lock().unwrap();
            s.calls.push("is_device_busy".into());
            s.device_busy
        }

        fn block_term_signals(&self) {
            self.0.lock().unwrap().calls.push("block_term_signals".into());
        }

        fn vpu_init(&self) -> i32 {
            let mut s = self.0.lock().unwrap();
            let rc = s.init_rc;
            s.call("vpu_Init", rc)
        }

        fn vpu_uninit(&self) {
            self.0.lock().unwrap().calls.push("vpu_UnInit".into());
        }

        fn io_get_phy_mem(&self, desc: &mut VpuMemDesc) -> i32 {
            let mut s = self.0.lock().unwrap();
            if s.call(format!("IOGetPhyMem({})", desc.size), 0) != 0 {
                return -1;
            }
            let phy = s.next_phy;
            s.next_phy += (desc.size as u32 + 0xfff) & !0xfff;
            desc.phy_addr = phy;
            s.dma.insert(phy, vec![0u8; desc.size as usize]);
            0
        }

        fn io_get_virt_mem(&self, desc: &mut VpuMemDesc) -> i32 {
            let mut s = self.0.lock().unwrap();
            if s.call(format!("IOGetVirtMem({})", desc.size), 0) != 0 {
                return -1;
            }
            desc.virt_uaddr = desc.phy_addr;
            0
        }

        fn io_free_virt_mem(&self, desc: &mut VpuMemDesc) -> i32 {
            let mut s = self.0.lock().unwrap();
            if s.open {
                s.freed_before_close = true;
            }
            s.calls.push("IOFreeVirtMem".into());
            desc.virt_uaddr = 0;
            0
        }

        fn io_free_phy_mem(&self, desc: &mut VpuMemDesc) -> i32 {
            let mut s = self.0.lock().unwrap();
            if s.open {
                s.freed_before_close = true;
            }
            s.calls.push("IOFreePhyMem".into());
            s.dma.remove(&desc.phy_addr);
            desc.phy_addr = 0;
            0
        }

        fn dec_open(&self, param: &DecOpenParam) -> Result<DecHandle, i32> {
            let mut s = self.0.lock().unwrap();
            let rc = s.dec_open_rc;
            let rc = s.call("vpu_DecOpen", rc);
            assert_eq!(param.bitstream_format, STD_AVC);
            assert_eq!(param.bitstream_mode, BS_MODE_PIC_END);
            assert_eq!(param.chroma_interleave, 1);
            assert_ne!(param.ps_save_buffer, 0);
            assert_eq!(param.ps_save_buffer_size, PS_SLICE_SAVE_SIZE);
            if rc != 0 {
                return Err(rc);
            }
            s.open = true;
            s.bs_phy = param.bitstream_buffer;
            s.bs_size = param.bitstream_buffer_size as u32;
            s.bs_wr = s.bs_phy;
            Ok(DecHandle(0x1234))
        }

        fn dec_close(&self, _handle: DecHandle) -> i32 {
            let mut s = self.0.lock().unwrap();
            let rc = s.close_rc;
            let rc = s.call("vpu_DecClose", rc);
            s.open &= rc != 0;
            rc
        }

        fn dec_set_esc_seq_init(&self, _handle: DecHandle, escape: i32) -> i32 {
            let mut s = self.0.lock().unwrap();
            let rc = s.esc_seq_rc;
            let rc = s.call(format!("vpu_DecSetEscSeqInit({escape})"), rc);
            if rc == 0 {
                s.esc_seq = escape;
            }
            rc
        }

        fn dec_get_initial_info(&self, _handle: DecHandle, info: &mut DecInitialInfo) -> i32 {
            let mut s = self.0.lock().unwrap();
            assert_eq!(s.esc_seq, 1, "GetInitialInfo must be bracketed with SetEscSeqInit(1)");
            if s.call("vpu_DecGetInitialInfo", 0) != 0 {
                return -1;
            }
            info.pic_width = s.pic_w;
            info.pic_height = s.pic_h;
            info.pic_crop_rect = s.crop_rect;
            info.min_frame_buffer_count = 3;
            info.interlace = 0;
            0
        }

        fn dec_register_frame_buffer(
            &self,
            _handle: DecHandle,
            fbs: &mut [FrameBuffer],
            stride: i32,
            buf_info: &mut DecBufInfo,
        ) -> i32 {
            let mut s = self.0.lock().unwrap();
            assert_eq!(fbs.len(), 3 + EXTRA_FRAME_BUFFERS);
            assert_eq!(stride % 8, 0);
            assert_ne!(buf_info.slice_save_buffer, 0);
            assert_eq!(buf_info.slice_save_buffer_size, PS_SLICE_SAVE_SIZE);
            for (i, fb) in fbs.iter().enumerate() {
                assert_eq!(fb.my_index, i as i32);
                assert_ne!(fb.buf_y, 0);
                assert_ne!(fb.buf_cb, 0);
                assert_ne!(fb.buf_mv_col, 0);
                // Paint slot index into first Y byte so tests can verify exact frame content.
                if let Some(buf) = s.dma.get_mut(&fb.buf_y) {
                    buf[0] = (i as u8) + 10;
                }
            }
            s.call(format!("vpu_DecRegisterFrameBuffer({})", fbs.len()), 0)
        }

        fn dec_get_bitstream_buffer(&self, _handle: DecHandle) -> Result<(u32, u32, u32), i32> {
            let mut s = self.0.lock().unwrap();
            match s.call("vpu_DecGetBitstreamBuffer", 0) {
                0 => Ok((s.bs_phy, s.bs_wr, s.bs_size - 2049)),
                rc => Err(rc),
            }
        }

        fn dec_update_bitstream_buffer(&self, _handle: DecHandle, size: i32) -> i32 {
            let mut s = self.0.lock().unwrap();
            if s.call(format!("vpu_DecUpdateBitstreamBuffer({size})"), 0) != 0 {
                return -1;
            }
            if size > 0 {
                let off = (s.bs_wr - s.bs_phy + size as u32) % s.bs_size;
                s.bs_wr = s.bs_phy + off;
            }
            0
        }

        fn dec_start_one_frame(&self, _handle: DecHandle, _param: &DecParam) -> i32 {
            let mut s = self.0.lock().unwrap();
            let rc = s.call("vpu_DecStartOneFrame", 0);
            s.in_decode = rc == 0;
            rc
        }

        fn wait_for_int(&self, _timeout_ms: i32) -> i32 {
            std::thread::sleep(Duration::from_millis(5));
            0
        }

        fn is_busy(&self) -> i32 {
            let mut s = self.0.lock().unwrap();
            if s.hang_forever {
                return 1;
            }
            if s.busy_polls_before_done > 0 {
                s.busy_polls_before_done -= 1;
                return 1;
            }
            0
        }

        fn dec_get_output_info(&self, _handle: DecHandle, info: &mut DecOutputInfo) -> i32 {
            let mut s = self.0.lock().unwrap();
            if s.was_reset {
                s.get_out_after_reset = true;
            }
            let rc = s.out_info_rc;
            let rc = s.call("vpu_DecGetOutputInfo", rc);
            if rc != 0 {
                return rc;
            }
            s.in_decode = false;
            let (dec_i, disp_i) = s
                .frame_plan
                .get(s.frame_step)
                .copied()
                .unwrap_or((s.frame_step as i32 % 4, s.frame_step as i32 % 4));
            s.frame_step += 1;
            info.index_frame_decoded = dec_i;
            info.index_frame_display = disp_i;
            info.decoding_success = 1;
            info.num_of_err_mbs = s.err_mbs;
            info.dec_pic_width = s.pic_w;
            info.dec_pic_height = s.pic_h;
            info.dec_pic_crop = s.crop_rect;
            0
        }

        fn dec_clr_disp_flag(&self, _handle: DecHandle, index: i32) -> i32 {
            let mut s = self.0.lock().unwrap();
            if s.in_decode {
                s.clr_during_busy = true;
            }
            s.call(format!("vpu_DecClrDispFlag({index})"), 0)
        }

        fn dec_bit_buffer_flush(&self, _handle: DecHandle) -> i32 {
            let mut s = self.0.lock().unwrap();
            s.calls.push("vpu_DecBitBufferFlush".into());
            0
        }

        fn sw_reset(&self, _handle: DecHandle, index: i32) -> i32 {
            let mut s = self.0.lock().unwrap();
            s.was_reset = true;
            let rc = s.reset_rc;
            let rc = s.call(format!("vpu_SWReset({index})"), rc);
            s.in_decode &= rc != 0;
            rc
        }

        fn write_dma(&self, desc: &VpuMemDesc, offset: usize, src: &[u8]) -> bool {
            let mut s = self.0.lock().unwrap();
            let Some(buf) = s.dma.get_mut(&desc.phy_addr) else { return false };
            buf[offset..offset + src.len()].copy_from_slice(src);
            true
        }

        fn read_dma(&self, desc: &VpuMemDesc, offset: usize, len: usize) -> Option<Arc<[u8]>> {
            let s = self.0.lock().unwrap();
            Some(Arc::from(s.dma.get(&desc.phy_addr)?.get(offset..offset + len)?))
        }
    }

    const FAKE_IDR_AU: &[u8] = &[
        0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e, // SPS
        0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80, // PPS
        0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21, // IDR
    ];

    #[test]
    fn full_lifecycle_call_order_bframe_pts_and_teardown() {
        let mock = MockVpu::new();
        // Frame 0 decodes into slot 0 (no display yet), frame 1 decodes into slot 1 & displays slot 0.
        mock.0.lock().unwrap().frame_plan = vec![(0, -1), (1, 0)];
        mock.0.lock().unwrap().pic_w = 768;
        mock.0.lock().unwrap().pic_h = 432;
        mock.0.lock().unwrap().crop_rect = [0, 0, 754, 424];

        {
            let mut dec = mock.open().unwrap();
            let f0 = dec.decode(FAKE_IDR_AU, Some(100_000), true).unwrap();
            assert!(f0.is_empty(), "reorder delay holds first frame");
            let f1 = dec.decode(&[0, 0, 0, 1, 0x41, 0x9a], Some(140_000), false).unwrap();
            assert_eq!(f1.len(), 1);
            assert_eq!(f1[0].pts_us, Some(100_000), "slot 0 must carry frame 0's PTS");
            assert_eq!(f1[0].frame.y[0], 10, "slot 0 Y byte must match DMA buffer");
            assert_eq!(f1[0].frame.crop, (0, 0, 754, 424));
            assert_eq!(f1[0].frame.dest, (23, 0, 754, 424));

            dec.reset();
        }

        let s = mock.0.lock().unwrap();
        assert!(!s.freed_before_close, "DMA buffers must not be freed before vpu_DecClose");
        assert!(!s.clr_during_busy, "ClrDispFlag must never be called while busy");
        assert!(s.dma.is_empty(), "all DMA allocations must be freed on Drop");
        assert!(s.calls.contains(&"vpu_DecSetEscSeqInit(1)".into()));
        assert!(s.calls.contains(&"vpu_DecSetEscSeqInit(0)".into()));
        assert!(s.calls.contains(&"vpu_DecBitBufferFlush".into()));
        assert_eq!(s.calls.last().map(String::as_str), Some("vpu_UnInit"));
    }

    #[test]
    fn busy_device_refuses_before_vpu_init() {
        let mock = MockVpu::new();
        mock.0.lock().unwrap().device_busy = true;
        let err = mock.open().err().unwrap();
        assert!(matches!(err, DecoderError::Busy(_)));
        let s = mock.0.lock().unwrap();
        assert!(!s.calls.contains(&"vpu_Init".into()), "must not call vpu_Init when device busy");
    }

    #[test]
    fn hang_timeout_runs_update_zero_and_sw_reset_without_get_output_info() {
        let mock = MockVpu::new();
        mock.0.lock().unwrap().hang_forever = true;
        let mut dec = mock.open().unwrap();
        let err = dec.decode(FAKE_IDR_AU, Some(0), true).unwrap_err();
        assert!(matches!(err, DecoderError::Decode(_)));
        let s = mock.0.lock().unwrap();
        assert!(s.was_reset, "hang must invoke vpu_SWReset");
        assert!(!s.get_out_after_reset, "must NEVER call GetOutputInfo after SWReset");
        assert!(s.calls.contains(&"vpu_DecUpdateBitstreamBuffer(0)".into()));
        assert!(s.calls.contains(&"vpu_SWReset(0)".into()));
    }

    #[test]
    fn a_failed_output_query_resets_the_chip_and_ends_the_decoder() {
        let mock = MockVpu::new();
        mock.state().out_info_rc = -1;
        let mut dec = mock.open().unwrap();
        assert!(dec.decode(FAKE_IDR_AU, Some(0), true).is_err());
        assert!(!mock.state().in_decode, "the library's lock is still held");
        assert_eq!(mock.state().count("vpu_DecUpdateBitstreamBuffer(0)"), 1);

        assert!(dec.decode(FAKE_IDR_AU, Some(0), true).is_err());
        drop(dec);
        let s = mock.state();
        assert_eq!(s.count("vpu_DecStartOneFrame"), 1, "decoded after the reset");
        assert!(s.dma.is_empty());
    }

    #[test]
    fn a_failed_reset_is_reported_and_tried_again_before_the_close() {
        let mock = MockVpu::new();
        mock.state().hang_forever = true;
        mock.state().reset_rc = -1;
        let chip: &Chip = Box::leak(Box::default());
        let mut dec = mock.open_on(chip).unwrap();
        let err = dec.decode(FAKE_IDR_AU, Some(0), true).unwrap_err();
        assert!(err.to_string().contains("vpu_SWReset failed"), "{err}");
        drop(dec);
        let s = mock.state();
        assert_eq!(s.count("vpu_SWReset(0)"), 2);
        assert_eq!(s.count("vpu_DecClose"), 0, "would wait for the lock that is still held");
        assert!(!s.dma.is_empty());
        drop(s);
        assert!(mock.open_on(chip).is_err());
    }

    #[test]
    fn a_decoder_that_does_not_close_keeps_its_memory_and_the_chip() {
        let mock = MockVpu::new();
        mock.state().close_rc = RETCODE_FRAME_NOT_COMPLETE;
        let chip: &Chip = Box::leak(Box::default());
        drop(mock.open_on(chip).unwrap());
        {
            let s = mock.state();
            assert_eq!(s.count("vpu_DecClose"), 2);
            assert_eq!(s.count("vpu_SWReset(0)"), 1);
            assert_eq!(s.count("IOFreePhyMem"), 0, "must not free DMA if DecClose fails");
            assert_eq!(s.count("vpu_UnInit"), 1);
        }
        assert!(mock.open_on(chip).is_err(), "opened again in the same process");
    }

    #[test]
    fn a_close_that_waits_for_another_process_does_not_reset_its_decode() {
        let mock = MockVpu::new();
        mock.state().close_rc = -17; // RETCODE_FAILURE_TIMEOUT: the lock wasn't free.
        let chip: &Chip = Box::leak(Box::default());
        drop(mock.open_on(chip).unwrap());
        let s = mock.state();
        assert_eq!(s.count("vpu_DecClose"), 2);
        assert_eq!(s.count("vpu_SWReset(0)"), 0);
    }

    /// Lets each call of the library fail in turn, from `vpu_Init` to the first picture.
    #[test]
    fn a_failure_at_any_step_frees_everything() {
        for step in 0.. {
            let mock = MockVpu::new();
            mock.state().fail_call = Some(step);
            let chip: &Chip = Box::leak(Box::default());
            let result = mock
                .open_on(chip)
                .and_then(|mut dec| dec.decode(FAKE_IDR_AU, Some(0), true).map(|_| ()));
            let s = mock.state();
            let failed = s.calls.clone();
            assert!(s.dma.is_empty() && !s.open && !s.in_decode, "step {step}: {failed:?}");
            let inited = usize::from(step > 0);
            assert_eq!(s.count("vpu_UnInit"), inited, "step {step}: {failed:?}");
            drop(s);
            assert!(mock.open_on(chip).is_ok(), "step {step}: the chip isn't free");
            if result.is_ok() && failed.iter().filter(|c| *c == "vpu_DecClose").count() == 2 {
                // All steps of opening and decoding went well: it was the close that failed.
                return;
            }
        }
    }

    #[test]
    fn without_the_escape_mode_the_headers_are_not_read() {
        let mock = MockVpu::new();
        mock.state().esc_seq_rc = -1;
        let mut dec = mock.open().unwrap();
        assert!(dec.decode(FAKE_IDR_AU, Some(0), true).is_err());
        assert_eq!(mock.state().count("vpu_DecGetInitialInfo"), 0);
    }

    #[test]
    fn a_picture_larger_than_asked_for_is_refused_before_allocating() {
        for (w, h) in [(1920, 1088), (832, 432), (800, 464)] {
            let mock = MockVpu::new();
            (mock.state().pic_w, mock.state().pic_h) = (w, h);
            let mut dec = mock.open().unwrap();
            let before = mock.state().dma.len();
            let err = dec.decode(FAKE_IDR_AU, Some(0), true).unwrap_err();
            assert!(matches!(err, DecoderError::Unsupported(_)), "{err}");
            assert_eq!(mock.state().dma.len(), before);
        }
    }

    #[test]
    fn another_sps_is_an_error_but_the_same_one_is_not() {
        let mock = MockVpu::new();
        let mut dec = mock.open().unwrap();
        dec.decode(FAKE_IDR_AU, Some(0), true).unwrap();
        // The same SPS with a short start code.
        dec.decode(&FAKE_IDR_AU[1..], Some(40_000), true).unwrap();
        let mut other = FAKE_IDR_AU.to_vec();
        other[7] = 0x1f;
        let err = dec.decode(&other, Some(80_000), true).unwrap_err();
        assert!(matches!(err, DecoderError::Unsupported(_)), "{err}");
        assert_eq!(mock.state().count("vpu_DecStartOneFrame"), 2);
    }

    #[test]
    fn an_access_unit_that_does_not_fit_is_dropped_up_to_the_next_keyframe() {
        let mock = MockVpu::new();
        let mut dec = mock.open().unwrap();
        let p_frame = [0, 0, 0, 1, 0x41, 0x9a];
        let mut too_large = p_frame.to_vec();
        too_large.resize(BITSTREAM_BUF_SIZE as usize - 2048, 0xaa);

        assert_eq!(dec.decode(FAKE_IDR_AU, Some(0), true).unwrap().len(), 1);
        assert!(dec.decode(&too_large, Some(40_000), false).unwrap().is_empty());
        assert!(dec.decode(&p_frame, Some(80_000), false).unwrap().is_empty());
        assert_eq!(mock.state().count("vpu_DecStartOneFrame"), 1);
        assert_eq!(dec.decode(FAKE_IDR_AU, Some(120_000), true).unwrap().len(), 1);
    }

    #[test]
    fn damaged_frame_is_skipped_and_still_clears_display_flag() {
        let mock = MockVpu::new();
        mock.0.lock().unwrap().err_mbs = 5;
        let mut dec = mock.open().unwrap();
        let frames = dec.decode(FAKE_IDR_AU, Some(0), true).unwrap();
        assert!(frames.is_empty(), "damaged frame with numOfErrMBs > 0 must be skipped");
        let s = mock.0.lock().unwrap();
        let clr_count = s.calls.iter().filter(|c| *c == "vpu_DecClrDispFlag(0)").count();
        assert_eq!(clr_count, 2, "slot 0 must be cleared both at register and after skipped frame");
    }

    #[test]
    fn missing_mxc_vpu_device_is_not_busy() {
        assert!(!is_mxc_vpu_busy_in(
            Path::new("/nonexistent/mxc_vpu_for_test"),
            Path::new("/nonexistent/proc"),
            1
        ));
    }

    /// A link that an account without special rights can also make on Windows.
    fn link(target: &Path, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        assert!(
            std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                // `mklink` takes a path's forward slashes for options.
                .args([link, target].map(|path| path.components().collect::<std::path::PathBuf>()))
                .output()
                .unwrap()
                .status
                .success()
        );
    }

    #[test]
    fn another_process_with_the_device_open_makes_it_busy() {
        let root = std::env::temp_dir().join(format!("nac-video-proc-{}", std::process::id()));
        let (dev, proc) = (root.join("mxc_vpu"), root.join("proc"));
        for dir in ["mxc_vpu", "other", "proc/self", "proc/10/fd", "proc/20/fd"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        link(&dev, &proc.join("10/fd/3"));
        link(&root.join("other"), &proc.join("20/fd/3"));
        assert!(!is_mxc_vpu_busy_in(&dev, &proc, 10), "only this process has it open");
        assert!(is_mxc_vpu_busy_in(&dev, &root.join("missing"), 10), "nobody knows");

        link(&dev, &proc.join("20/fd/4"));
        assert!(is_mxc_vpu_busy_in(&dev, &proc, 10));
        fs::remove_dir_all(root).unwrap();
    }
}
