//! AAC-LC ADTS decoder (`symphonia`) and thin `libpulse` playback stream + master clock.
//!
//! `AudioManager` ownership lives in `nac-launcher` (`SOUND ON` / `SOUND OFF`). This module only
//! decodes AAC into interleaved stereo `i16` PCM and talks to PulseAudio with client property
//! `application.process.binary=internet` and `PA_STREAM_START_CORKED` so the launcher's
//! `AudioManager` connection routes our stream without letting audio leak before `SOUND PLAYING`.

use std::fmt;
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
use std::sync::atomic::AtomicBool;

use symphonia_codec_aac::AacDecoder as SymphoniaAac;
use symphonia_core::audio::{Channels, SampleBuffer};
use symphonia_core::codecs::{CODEC_TYPE_AAC, CodecParameters, Decoder, DecoderOptions};
use symphonia_core::formats::Packet;

/// Sample rate lookup table for ADTS `sampling_frequency_index` (ISO/IEC 14496-3).
const ADTS_SAMPLE_RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

/// Decoded interleaved stereo PCM frame.
#[derive(Clone, Debug)]
pub struct PcmFrame {
    pub sample_rate: u32,
    pub channels: u16,
    pub pts_us: Option<u64>,
    pub samples: Vec<i16>,
}

/// Snapshot of the audio master clock: `pts_us` at monotonic instant `at`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioClockSample {
    pub pts_us: u64,
    pub at: std::time::Instant,
}

impl AudioClockSample {
    /// Interpolates the current audio PTS at `now` when `running` is true, bounded to 250 ms
    /// so a brief audio-thread stall cannot run the clock arbitrarily ahead and then jump back.
    pub fn extrapolated_us(self, now: std::time::Instant, running: bool) -> u64 {
        if !running {
            return self.pts_us;
        }
        let dt_us = (now.saturating_duration_since(self.at).as_micros() as u64).min(250_000);
        self.pts_us.saturating_add(dt_us)
    }
}

/// Errors returned by [`AacDecoder`] and [`PulseOutput`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioError {
    Init(String),
    Unavailable(String),
    Pulse(String),
    Cancelled,
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Init(msg) => write!(f, "AAC init failed: {msg}"),
            Self::Unavailable(msg) => write!(f, "PulseAudio unavailable: {msg}"),
            Self::Pulse(msg) => write!(f, "PulseAudio error: {msg}"),
            Self::Cancelled => f.write_str("audio open cancelled"),
        }
    }
}

impl std::error::Error for AudioError {}

/// Streaming ADTS-framed AAC-LC decoder.
pub struct AacDecoder {
    inner: Option<SymphoniaAac>,
    sample_rate: u32,
    channels: u16,
    stash: Vec<u8>,
    frames_decoded: u64,
}

impl Default for AacDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl AacDecoder {
    pub fn new() -> Self {
        Self { inner: None, sample_rate: 48_000, channels: 2, stash: Vec::new(), frames_decoded: 0 }
    }

    pub fn frames_decoded(&self) -> u64 {
        self.frames_decoded
    }

    /// Feeds raw ADTS bytes (from one or more MPEG-TS PES packets) and appends decoded stereo
    /// `i16` PCM frames to `out`.
    pub fn decode_adts(
        &mut self,
        adts_bytes: &[u8],
        base_pts_us: Option<u64>,
        out: &mut Vec<PcmFrame>,
    ) -> Result<(), AudioError> {
        self.stash.extend_from_slice(adts_bytes);
        let mut off = 0usize;
        let mut frame_index = 0u64;

        while off + 7 <= self.stash.len() {
            if self.stash[off] != 0xFF || (self.stash[off + 1] & 0xF0) != 0xF0 {
                off += 1;
                continue;
            }
            let protection_absent = (self.stash[off + 1] & 0x01) != 0;
            let hdr_len = if protection_absent { 7usize } else { 9usize };
            let frame_len = (((self.stash[off + 3] & 0x03) as usize) << 11)
                | ((self.stash[off + 4] as usize) << 3)
                | (((self.stash[off + 5] & 0xE0) as usize) >> 5);
            if frame_len < hdr_len || frame_len > 8192 {
                off += 1;
                continue;
            }
            if off + frame_len > self.stash.len() {
                break;
            }

            let sr_idx = ((self.stash[off + 2] >> 2) & 0x0F) as usize;
            let ch_cfg = (((self.stash[off + 2] & 0x01) << 2) | (self.stash[off + 3] >> 6)) as u16;
            let sr = ADTS_SAMPLE_RATES.get(sr_idx).copied().unwrap_or(48_000);
            let ch = if ch_cfg == 0 { 2 } else { ch_cfg };

            if self.inner.is_none() || self.sample_rate != sr || self.channels != ch {
                self.init_decoder(sr, ch)?;
            }

            let raw_aac = &self.stash[off + hdr_len..off + frame_len];
            let pkt = Packet::new_from_slice(0, 0, 0, raw_aac);
            if let Some(dec) = self.inner.as_mut()
                && let Ok(decoded) = dec.decode(&pkt)
            {
                let spec = *decoded.spec();
                let frames = decoded.frames();
                if frames > 0 {
                    let mut sbuf = SampleBuffer::<i16>::new(frames as u64, spec);
                    sbuf.copy_interleaved_ref(decoded);
                    let samples = to_stereo_i16(sbuf.samples(), spec.channels.count());
                    let pts_us = base_pts_us.map(|b| {
                        b.saturating_add(
                            frame_index.saturating_mul(frames as u64).saturating_mul(1_000_000)
                                / (sr.max(1) as u64),
                        )
                    });
                    out.push(PcmFrame { sample_rate: sr, channels: 2, pts_us, samples });
                    self.frames_decoded += 1;
                    frame_index += 1;
                }
            }

            off += frame_len;
        }

        if off > 0 {
            self.stash.drain(..off);
        }
        Ok(())
    }

    fn init_decoder(&mut self, sample_rate: u32, channels: u16) -> Result<(), AudioError> {
        let ch_mask = match channels {
            1 => Channels::FRONT_CENTRE,
            _ => Channels::FRONT_LEFT | Channels::FRONT_RIGHT,
        };
        let mut params = CodecParameters::new();
        params.for_codec(CODEC_TYPE_AAC).with_sample_rate(sample_rate).with_channels(ch_mask);
        let dec = SymphoniaAac::try_new(&params, &DecoderOptions::default())
            .map_err(|e| AudioError::Init(e.to_string()))?;
        self.inner = Some(dec);
        self.sample_rate = sample_rate;
        self.channels = channels;
        Ok(())
    }
}

fn to_stereo_i16(src: &[i16], src_channels: usize) -> Vec<i16> {
    match src_channels {
        2 => src.to_vec(),
        1 => {
            let mut out = Vec::with_capacity(src.len() * 2);
            for &s in src {
                out.push(s);
                out.push(s);
            }
            out
        }
        n if n > 2 => {
            let mut out = Vec::with_capacity((src.len() / n) * 2);
            for frame in src.chunks_exact(n) {
                out.push(frame[0]);
                out.push(frame[1]);
            }
            out
        }
        _ => Vec::new(),
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod pulse {
    use std::ffi::{CStr, c_char, c_int, c_void};
    use std::ptr;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use super::{AudioClockSample, AudioError};

    const PA_SAMPLE_S16LE: c_int = 3;
    const PA_STREAM_START_CORKED: u32 = 0x0001;
    const PA_STREAM_INTERPOLATE_TIMING: u32 = 0x0002;
    const PA_STREAM_AUTO_TIMING_UPDATE: u32 = 0x0008;
    const PA_SEEK_RELATIVE: c_int = 0;

    /// Hard cap on PulseAudio server-side buffer (128 KiB ≈ 0.67 s @ 48 kHz stereo S16LE).
    const PA_MAX_BUFFER_BYTES: u32 = 128 * 1024;

    #[repr(C)]
    struct PaSampleSpec {
        format: c_int,
        rate: u32,
        channels: u8,
    }

    #[repr(C)]
    struct PaBufferAttr {
        maxlength: u32,
        tlength: u32,
        prebuf: u32,
        minreq: u32,
        fragsize: u32,
    }

    type PaThreadedMainloopNew = unsafe extern "C" fn() -> *mut c_void;
    type PaThreadedMainloopStart = unsafe extern "C" fn(*mut c_void) -> c_int;
    type PaThreadedMainloopStop = unsafe extern "C" fn(*mut c_void);
    type PaThreadedMainloopFree = unsafe extern "C" fn(*mut c_void);
    type PaThreadedMainloopLock = unsafe extern "C" fn(*mut c_void);
    type PaThreadedMainloopUnlock = unsafe extern "C" fn(*mut c_void);
    type PaThreadedMainloopGetApi = unsafe extern "C" fn(*mut c_void) -> *mut c_void;

    type PaProplistNew = unsafe extern "C" fn() -> *mut c_void;
    type PaProplistSets = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int;
    type PaProplistFree = unsafe extern "C" fn(*mut c_void);

    type PaContextNewWithProplist =
        unsafe extern "C" fn(*mut c_void, *const c_char, *const c_void) -> *mut c_void;
    type PaContextConnect =
        unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *const c_void) -> c_int;
    type PaContextGetState = unsafe extern "C" fn(*mut c_void) -> c_int;
    type PaContextDisconnect = unsafe extern "C" fn(*mut c_void);
    type PaContextUnref = unsafe extern "C" fn(*mut c_void);

    type PaStreamNew = unsafe extern "C" fn(
        *mut c_void,
        *const c_char,
        *const PaSampleSpec,
        *const c_void,
    ) -> *mut c_void;
    type PaStreamConnectPlayback = unsafe extern "C" fn(
        *mut c_void,
        *const c_char,
        *const c_void,
        u32,
        *const c_void,
        *mut c_void,
    ) -> c_int;
    type PaStreamGetState = unsafe extern "C" fn(*mut c_void) -> c_int;
    type PaStreamWritableSize = unsafe extern "C" fn(*mut c_void) -> usize;
    type PaStreamWrite =
        unsafe extern "C" fn(*mut c_void, *const c_void, usize, *const c_void, i64, c_int) -> c_int;
    type PaStreamCork =
        unsafe extern "C" fn(*mut c_void, c_int, *const c_void, *mut c_void) -> *mut c_void;
    type PaStreamFlush =
        unsafe extern "C" fn(*mut c_void, *const c_void, *mut c_void) -> *mut c_void;
    type PaStreamGetTime = unsafe extern "C" fn(*mut c_void, *mut u64) -> c_int;
    type PaStreamDisconnect = unsafe extern "C" fn(*mut c_void) -> c_int;
    type PaStreamUnref = unsafe extern "C" fn(*mut c_void);
    type PaOperationUnref = unsafe extern "C" fn(*mut c_void);

    struct PulseLib {
        _handle: *mut c_void,
        ml_new: PaThreadedMainloopNew,
        ml_start: PaThreadedMainloopStart,
        ml_stop: PaThreadedMainloopStop,
        ml_free: PaThreadedMainloopFree,
        ml_lock: PaThreadedMainloopLock,
        ml_unlock: PaThreadedMainloopUnlock,
        ml_get_api: PaThreadedMainloopGetApi,
        pl_new: PaProplistNew,
        pl_sets: PaProplistSets,
        pl_free: PaProplistFree,
        ctx_new_with_proplist: PaContextNewWithProplist,
        ctx_connect: PaContextConnect,
        ctx_get_state: PaContextGetState,
        ctx_disconnect: PaContextDisconnect,
        ctx_unref: PaContextUnref,
        st_new: PaStreamNew,
        st_connect_playback: PaStreamConnectPlayback,
        st_get_state: PaStreamGetState,
        st_writable_size: PaStreamWritableSize,
        st_write: PaStreamWrite,
        st_cork: PaStreamCork,
        st_flush: PaStreamFlush,
        st_get_time: PaStreamGetTime,
        st_disconnect: PaStreamDisconnect,
        st_unref: PaStreamUnref,
        op_unref: PaOperationUnref,
    }

    // SAFETY: `PulseLib` only holds immutable function pointers loaded once for process lifetime.
    unsafe impl Send for PulseLib {}
    // SAFETY: `PulseLib` only holds immutable function pointers loaded once for process lifetime.
    unsafe impl Sync for PulseLib {}

    static PULSE_LIB: OnceLock<Result<PulseLib, AudioError>> = OnceLock::new();

    unsafe fn load_sym<T: Copy>(handle: *mut c_void, name: &CStr) -> Result<T, AudioError> {
        // SAFETY: `handle` is a live `dlopen` handle and `name` is NUL-terminated.
        let p = unsafe { libc::dlsym(handle, name.as_ptr()) };
        if p.is_null() {
            return Err(AudioError::Unavailable(format!(
                "missing symbol {} in libpulse.so.0",
                name.to_string_lossy()
            )));
        }
        // SAFETY: caller ensures `T` matches the C function signature of `name`.
        Ok(unsafe { std::mem::transmute_copy(&p) })
    }

    fn pulse_lib() -> Result<&'static PulseLib, AudioError> {
        PULSE_LIB
            .get_or_init(|| {
                // SAFETY: `dlopen` with NUL-terminated path; loaded once and never `dlclose`d.
                let handle = unsafe {
                    let h = libc::dlopen(
                        c"/usr/lib/libpulse.so.0".as_ptr(),
                        libc::RTLD_NOW | libc::RTLD_LOCAL,
                    );
                    if h.is_null() {
                        libc::dlopen(c"libpulse.so.0".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL)
                    } else {
                        h
                    }
                };
                if handle.is_null() {
                    return Err(AudioError::Unavailable("cannot open libpulse.so.0".into()));
                }
                // SAFETY: symbol names match PulseAudio `libpulse.so.0`.
                unsafe {
                    Ok(PulseLib {
                        _handle: handle,
                        ml_new: load_sym(handle, c"pa_threaded_mainloop_new")?,
                        ml_start: load_sym(handle, c"pa_threaded_mainloop_start")?,
                        ml_stop: load_sym(handle, c"pa_threaded_mainloop_stop")?,
                        ml_free: load_sym(handle, c"pa_threaded_mainloop_free")?,
                        ml_lock: load_sym(handle, c"pa_threaded_mainloop_lock")?,
                        ml_unlock: load_sym(handle, c"pa_threaded_mainloop_unlock")?,
                        ml_get_api: load_sym(handle, c"pa_threaded_mainloop_get_api")?,
                        pl_new: load_sym(handle, c"pa_proplist_new")?,
                        pl_sets: load_sym(handle, c"pa_proplist_sets")?,
                        pl_free: load_sym(handle, c"pa_proplist_free")?,
                        ctx_new_with_proplist: load_sym(handle, c"pa_context_new_with_proplist")?,
                        ctx_connect: load_sym(handle, c"pa_context_connect")?,
                        ctx_get_state: load_sym(handle, c"pa_context_get_state")?,
                        ctx_disconnect: load_sym(handle, c"pa_context_disconnect")?,
                        ctx_unref: load_sym(handle, c"pa_context_unref")?,
                        st_new: load_sym(handle, c"pa_stream_new")?,
                        st_connect_playback: load_sym(handle, c"pa_stream_connect_playback")?,
                        st_get_state: load_sym(handle, c"pa_stream_get_state")?,
                        st_writable_size: load_sym(handle, c"pa_stream_writable_size")?,
                        st_write: load_sym(handle, c"pa_stream_write")?,
                        st_cork: load_sym(handle, c"pa_stream_cork")?,
                        st_flush: load_sym(handle, c"pa_stream_flush")?,
                        st_get_time: load_sym(handle, c"pa_stream_get_time")?,
                        st_disconnect: load_sym(handle, c"pa_stream_disconnect")?,
                        st_unref: load_sym(handle, c"pa_stream_unref")?,
                        op_unref: load_sym(handle, c"pa_operation_unref")?,
                    })
                }
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    /// Corked PulseAudio playback stream with client property `application.process.binary=internet`.
    pub struct PulseOutput {
        lib: &'static PulseLib,
        ml: *mut c_void,
        ml_started: bool,
        ctx: *mut c_void,
        ctx_connected: bool,
        stream: *mut c_void,
        stream_connected: bool,
        sample_rate: u32,
        /// Microsecond base captured on `flush()` so frame-based accounting starts fresh.
        written_base_us: u64,
        /// Exact stereo frames written since `written_base_us` (avoids 44.1 kHz truncation drift).
        written_frames: u64,
        /// `(pts_us, written_us_at_anchor)` updated on first PTS and on PTS jumps (> 200 ms).
        clock_anchor: Option<(u64, u64)>,
        last_written_pts_us: Option<u64>,
    }

    // SAFETY: `PulseOutput` is owned by a single playback worker thread and locks PulseAudio's
    // threaded mainloop around every C call.
    unsafe impl Send for PulseOutput {}

    impl PulseOutput {
        /// Opens a PulseAudio playback stream corked (`PA_STREAM_START_CORKED`) with client
        /// property `application.process.binary=internet`.
        pub fn open(sample_rate: u32, stop: &AtomicBool) -> Result<Self, AudioError> {
            let lib = pulse_lib()?;
            let mut this = Self {
                lib,
                ml: ptr::null_mut(),
                ml_started: false,
                ctx: ptr::null_mut(),
                ctx_connected: false,
                stream: ptr::null_mut(),
                stream_connected: false,
                sample_rate: sample_rate.max(1),
                written_base_us: 0,
                written_frames: 0,
                clock_anchor: None,
                last_written_pts_us: None,
            };

            // SAFETY: PulseAudio C API lifecycle guarded by lock/unlock and unwound on Drop.
            unsafe {
                this.ml = (this.lib.ml_new)();
                if this.ml.is_null() {
                    return Err(AudioError::Pulse("pa_threaded_mainloop_new failed".into()));
                }
                let api = (this.lib.ml_get_api)(this.ml);
                let proplist = (this.lib.pl_new)();
                if proplist.is_null() {
                    return Err(AudioError::Pulse("pa_proplist_new failed".into()));
                }
                let _ = (this.lib.pl_sets)(
                    proplist,
                    c"application.process.binary".as_ptr(),
                    c"internet".as_ptr(),
                );
                let _ = (this.lib.pl_sets)(
                    proplist,
                    c"application.name".as_ptr(),
                    c"drive-in".as_ptr(),
                );
                this.ctx = (this.lib.ctx_new_with_proplist)(api, c"drive-in".as_ptr(), proplist);
                (this.lib.pl_free)(proplist);
                if this.ctx.is_null() {
                    return Err(AudioError::Pulse("pa_context_new_with_proplist failed".into()));
                }
                let server = if std::env::var_os("PULSE_SERVER").is_some() {
                    ptr::null()
                } else {
                    c"/var/run/pulse/native".as_ptr()
                };
                if (this.lib.ctx_connect)(this.ctx, server, 0, ptr::null()) < 0 {
                    return Err(AudioError::Pulse("pa_context_connect failed".into()));
                }
                this.ctx_connected = true;
                if (this.lib.ml_start)(this.ml) < 0 {
                    return Err(AudioError::Pulse("pa_threaded_mainloop_start failed".into()));
                }
                this.ml_started = true;

                let deadline = Instant::now() + Duration::from_secs(3);
                let mut ready = false;
                while Instant::now() < deadline {
                    if stop.load(Ordering::Acquire) {
                        return Err(AudioError::Cancelled);
                    }
                    (this.lib.ml_lock)(this.ml);
                    let st = (this.lib.ctx_get_state)(this.ctx);
                    (this.lib.ml_unlock)(this.ml);
                    if st == 4 {
                        ready = true;
                        break;
                    }
                    if st >= 5 {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                if !ready {
                    return Err(AudioError::Pulse(
                        "PulseAudio context did not become ready".into(),
                    ));
                }

                let spec = PaSampleSpec { format: PA_SAMPLE_S16LE, rate: sample_rate, channels: 2 };
                let attr = PaBufferAttr {
                    maxlength: PA_MAX_BUFFER_BYTES,
                    tlength: PA_MAX_BUFFER_BYTES / 2,
                    prebuf: 8 * 1024,
                    minreq: 4 * 1024,
                    fragsize: u32::MAX,
                };
                (this.lib.ml_lock)(this.ml);
                this.stream = (this.lib.st_new)(this.ctx, c"internet".as_ptr(), &spec, ptr::null());
                let rc = if this.stream.is_null() {
                    -1
                } else {
                    let flags = PA_STREAM_START_CORKED
                        | PA_STREAM_INTERPOLATE_TIMING
                        | PA_STREAM_AUTO_TIMING_UPDATE;
                    (this.lib.st_connect_playback)(
                        this.stream,
                        ptr::null(),
                        (&raw const attr).cast::<c_void>(),
                        flags,
                        ptr::null(),
                        ptr::null_mut(),
                    )
                };
                (this.lib.ml_unlock)(this.ml);
                if this.stream.is_null() {
                    return Err(AudioError::Pulse("pa_stream_new failed".into()));
                }
                if rc < 0 {
                    return Err(AudioError::Pulse("pa_stream_connect_playback failed".into()));
                }
                this.stream_connected = true;

                let deadline = Instant::now() + Duration::from_secs(3);
                let mut st_ready = false;
                while Instant::now() < deadline {
                    if stop.load(Ordering::Acquire) {
                        return Err(AudioError::Cancelled);
                    }
                    (this.lib.ml_lock)(this.ml);
                    let st = (this.lib.st_get_state)(this.stream);
                    (this.lib.ml_unlock)(this.ml);
                    if st == 2 {
                        st_ready = true;
                        break;
                    }
                    if st >= 3 {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                if !st_ready {
                    return Err(AudioError::Pulse("PulseAudio stream did not become ready".into()));
                }
                Ok(this)
            }
        }

        /// Corks (`true`) or uncorks (`false`) the PulseAudio playback stream.
        pub fn cork(&mut self, paused: bool) -> Result<(), AudioError> {
            // SAFETY: stream is valid and mainloop is locked.
            unsafe {
                (self.lib.ml_lock)(self.ml);
                let op = (self.lib.st_cork)(
                    self.stream,
                    if paused { 1 } else { 0 },
                    ptr::null(),
                    ptr::null_mut(),
                );
                if !op.is_null() {
                    (self.lib.op_unref)(op);
                }
                (self.lib.ml_unlock)(self.ml);
                if op.is_null() {
                    return Err(AudioError::Pulse("pa_stream_cork failed".into()));
                }
            }
            Ok(())
        }

        /// Bytes currently writable without exceeding PulseAudio's target buffer.
        /// Returns an error if the PulseAudio context or stream has failed or disconnected.
        pub fn writable_bytes(&self) -> Result<usize, AudioError> {
            // SAFETY: stream and context are valid and mainloop is locked.
            unsafe {
                (self.lib.ml_lock)(self.ml);
                let ctx_st = (self.lib.ctx_get_state)(self.ctx);
                let st_st = (self.lib.st_get_state)(self.stream);
                let n = if ctx_st == 4 && st_st == 2 {
                    (self.lib.st_writable_size)(self.stream)
                } else {
                    usize::MAX
                };
                (self.lib.ml_unlock)(self.ml);
                if ctx_st != 4 || st_st != 2 || n == usize::MAX {
                    Err(AudioError::Pulse(format!(
                        "PulseAudio stream unavailable (ctx={ctx_st}, stream={st_st})"
                    )))
                } else {
                    Ok(n)
                }
            }
        }

        fn written_us(&self) -> u64 {
            let delta = (u128::from(self.written_frames).saturating_mul(1_000_000)
                / u128::from(self.sample_rate)) as u64;
            self.written_base_us.saturating_add(delta)
        }

        /// Drops buffered audio inside PulseAudio (used on seek so stale audio does not play out)
        /// and resets the PTS anchor to the current stream position.
        pub fn flush(&mut self) -> Result<(), AudioError> {
            let pa_now = self.raw_stream_time_us().unwrap_or_else(|| self.written_us());
            self.written_base_us = pa_now;
            self.written_frames = 0;
            self.clock_anchor = None;
            self.last_written_pts_us = None;
            // SAFETY: stream is valid and mainloop is locked.
            unsafe {
                (self.lib.ml_lock)(self.ml);
                let op = (self.lib.st_flush)(self.stream, ptr::null(), ptr::null_mut());
                if !op.is_null() {
                    (self.lib.op_unref)(op);
                }
                (self.lib.ml_unlock)(self.ml);
                if op.is_null() {
                    return Err(AudioError::Pulse("pa_stream_flush failed".into()));
                }
            }
            Ok(())
        }

        /// Writes interleaved stereo `i16` PCM, anchoring to `written_us` on the first PTS and
        /// whenever `pts_us` jumps by more than 200 ms so queued audio ahead of the jump is
        /// accounted for accurately.
        pub fn write_pcm(
            &mut self,
            samples: &[i16],
            pts_us: Option<u64>,
        ) -> Result<(), AudioError> {
            let frames = (samples.len() / 2) as u64;
            let frame_us = frames.saturating_mul(1_000_000) / u64::from(self.sample_rate);
            if let Some(p) = pts_us {
                let jumped = match self.last_written_pts_us {
                    None => true,
                    Some(prev) => p.abs_diff(prev) > 200_000,
                };
                if jumped || self.clock_anchor.is_none() {
                    self.clock_anchor = Some((p, self.written_us()));
                }
                self.last_written_pts_us = Some(p.saturating_add(frame_us));
            }
            if samples.is_empty() {
                return Ok(());
            }
            let bytes = samples.len() * 2;
            // SAFETY: PulseAudio copies `bytes` synchronously when free_cb is NULL.
            let rc = unsafe {
                (self.lib.ml_lock)(self.ml);
                let r = (self.lib.st_write)(
                    self.stream,
                    samples.as_ptr().cast::<c_void>(),
                    bytes,
                    ptr::null(),
                    0,
                    PA_SEEK_RELATIVE,
                );
                (self.lib.ml_unlock)(self.ml);
                r
            };
            if rc < 0 {
                Err(AudioError::Pulse(format!("pa_stream_write failed: {rc}")))
            } else {
                self.written_frames = self.written_frames.saturating_add(frames);
                Ok(())
            }
        }

        fn raw_stream_time_us(&self) -> Option<u64> {
            let mut t = 0u64;
            // SAFETY: `t` is valid stack storage and mainloop is locked.
            let rc = unsafe {
                (self.lib.ml_lock)(self.ml);
                let r = (self.lib.st_get_time)(self.stream, &mut t);
                (self.lib.ml_unlock)(self.ml);
                r
            };
            (rc == 0).then_some(t)
        }

        /// Returns the current audio playback PTS together with the monotonic instant it was read.
        pub fn clock_sample(&self) -> Option<AudioClockSample> {
            let (anchor_pts, anchor_written) = self.clock_anchor?;
            let pa_now = self.raw_stream_time_us()?;
            let pts_us = anchor_pts.saturating_add(pa_now.saturating_sub(anchor_written));
            Some(AudioClockSample { pts_us, at: Instant::now() })
        }

        /// Returns the remaining unplayed audio duration currently buffered in PulseAudio.
        pub fn buffered_duration(&self) -> std::time::Duration {
            let Some(pa_now) = self.raw_stream_time_us() else {
                return std::time::Duration::ZERO;
            };
            std::time::Duration::from_micros(self.written_us().saturating_sub(pa_now))
        }
    }

    impl Drop for PulseOutput {
        fn drop(&mut self) {
            // SAFETY: unwinds only the resources that were successfully created.
            unsafe {
                if !self.stream.is_null() {
                    if self.ml_started {
                        (self.lib.ml_lock)(self.ml);
                    }
                    if self.stream_connected {
                        let _ = (self.lib.st_disconnect)(self.stream);
                    }
                    (self.lib.st_unref)(self.stream);
                    if self.ml_started {
                        (self.lib.ml_unlock)(self.ml);
                    }
                }
                if self.ml_started {
                    (self.lib.ml_stop)(self.ml);
                }
                if !self.ctx.is_null() {
                    if self.ctx_connected {
                        (self.lib.ctx_disconnect)(self.ctx);
                    }
                    (self.lib.ctx_unref)(self.ctx);
                }
                if !self.ml.is_null() {
                    (self.lib.ml_free)(self.ml);
                }
            }
        }
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub use pulse::PulseOutput;

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub struct PulseOutput;

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
impl PulseOutput {
    pub fn open(_sample_rate: u32, _stop: &AtomicBool) -> Result<Self, AudioError> {
        Err(AudioError::Unavailable("PulseAudio is only available on Linux glibc builds".into()))
    }

    pub fn cork(&mut self, _paused: bool) -> Result<(), AudioError> {
        Ok(())
    }

    pub fn flush(&mut self) -> Result<(), AudioError> {
        Ok(())
    }

    pub fn writable_bytes(&self) -> Result<usize, AudioError> {
        Err(AudioError::Unavailable("PulseAudio is only available on Linux glibc builds".into()))
    }

    pub fn write_pcm(&mut self, _samples: &[i16], _pts_us: Option<u64>) -> Result<(), AudioError> {
        Ok(())
    }

    pub fn clock_sample(&self) -> Option<AudioClockSample> {
        None
    }

    pub fn buffered_duration(&self) -> std::time::Duration {
        std::time::Duration::ZERO
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_normalization_duplicates_mono_and_keeps_stereo() {
        assert_eq!(to_stereo_i16(&[10, -20], 1), vec![10, 10, -20, -20]);
        assert_eq!(to_stereo_i16(&[10, 20, 30, 40], 2), vec![10, 20, 30, 40]);
        assert_eq!(to_stereo_i16(&[1, 2, 3, 4, 5, 6], 3), vec![1, 2, 4, 5]);
    }

    #[test]
    fn decoder_ignores_leading_garbage_without_panicking() {
        let mut dec = AacDecoder::new();
        let mut out = Vec::new();
        assert!(
            dec.decode_adts(&[0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77], None, &mut out)
                .is_ok()
        );
        assert!(out.is_empty());
    }
}
