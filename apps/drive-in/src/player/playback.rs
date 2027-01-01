//! Playback worker and [`PlaybackSession`] handle.
//!
//! Demuxes incoming segments in `<= 64 KiB` slices via a single [`DemuxCursor`], queues every
//! compressed H.264 access unit in order (`pending_video`, bounded) and decoded PCM (`< 300 ms`),
//! ALWAYS writes audio first so slow video decoding never starves sound, and decodes compressed
//! video in order into a 3-frame queue guarded by the same lock as `decode_video`. If video falls
//! far behind the audio clock, skips directly to the next keyframe rather than dropping P-frames.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use nac_video::audio::{AacDecoder, AudioClockSample, AudioError, PcmFrame, PulseOutput};
use nac_video::decoder::{DecodedFrame, DecoderError, VideoDecoder};
use nac_video::demux::{ElementaryPacket, StreamKind, TsDemuxer};

use super::queue::{PopResult, StreamQueue};
use super::state::{PlaybackError, SessionError, SessionStatus};
use super::stream::{PING_INTERVAL, PlayItem, PlexStream, TIMELINE_INTERVAL, TimelineState};
use super::stream_worker::run_stream_worker;

/// Target pre-buffer: ~4 s at 1.2 Mbit/s video + 128 kbit/s audio (640 KiB, or EOF if shorter).
const DEFAULT_PREBUF_BYTES: usize = 640 * 1024;
/// Maximum demux slice fed to `TsDemuxer` at one time (64 KiB).
const DEMUX_CHUNK_BYTES: usize = 64 * 1024;
/// Target decoded PCM lookahead (~300 ms) before pausing demux.
const MAX_PCM_AHEAD_MS: u64 = 300;
/// Hard cap on decoded NV12 frames waiting for presentation (3 frames ≈ 1.6 MiB).
const MAX_VIDEO_FRAMES: usize = 3;
/// Hard cap on queued compressed H.264 bytes (4 MiB; no packet-count cap so near-black 50 fps
/// scenes never overflow on count alone).
const MAX_COMPRESSED_VIDEO_BYTES: usize = 4 * 1024 * 1024;
/// Minimum accounted size per queued compressed packet so even empty packets respect the 4 MiB cap.
const MIN_COMPRESSED_PKT_ACCOUNT_BYTES: usize = 64;
/// Maximum TS bytes read while trying to decode a paused-seek preview frame (2 MiB).
const MAX_SEEK_PREVIEW_BYTES: usize = 2 * 1024 * 1024;
/// Maximum decoded stereo PCM samples buffered during a paused-seek preview (~4 s @ 48 kHz = 768 KiB)
/// so an audio-only stream cannot decode tens of megabytes of PCM while paused.
const MAX_SEEK_PREVIEW_PCM_SAMPLES: usize = 48_000 * 2 * 4;
/// If compressed video is more than 250 ms behind audio and a newer IDR is queued, jump to it.
const VIDEO_KEYFRAME_SKIP_LAG_US: i64 = -250_000;
/// Maximum demuxed TS bytes without a decoded AAC frame (start or mid-film) before failing.
const MAX_NO_AUDIO_BYTES: usize = 512 * 1024;
/// Maximum time to wait for buffered audio to drain out of PulseAudio at EOF (2 s safety cap).
const DEFAULT_EOF_DRAIN: Duration = Duration::from_secs(2);
/// Default network outage budget before failing playback (60 s).
const DEFAULT_OUTAGE_LIMIT: Duration = Duration::from_secs(60);
/// Default live-playlist stagnation timeout (60 s).
const DEFAULT_STAGNATION_LIMIT: Duration = Duration::from_secs(60);
/// Maximum time an uncorked sink may remain non-writable before declaring it stalled.
const DEFAULT_SINK_STALL_LIMIT: Duration = Duration::from_secs(3);
/// Maximum time to wait for `nac-launcher` to answer `SOUND ON` before failing cleanly.
const DEFAULT_SOUND_ASK_TIMEOUT: Duration = Duration::from_secs(10);

/// Fresh server address and token returned by [`TokenRefresher`] on a mid-film HTTP 401. Not
/// `Debug`, so that the token can't get into a log.
#[derive(Clone, PartialEq, Eq)]
pub struct RenewedRoute {
    pub base_url: String,
    pub token: String,
}

/// Optional callback invoked once on a mid-film HTTP 401 to obtain a fresh server route.
/// Receives the session stop flag so teardown is never blocked waiting for renewal.
pub type TokenRefresher = Arc<dyn Fn(&AtomicBool) -> Option<RenewedRoute> + Send + Sync>;

/// Configurable timings (production defaults in [`WorkerTiming::default`]; shortened in tests).
#[derive(Clone, Copy, Debug)]
pub struct WorkerTiming {
    pub prebuf_bytes: usize,
    pub timeline_interval: Duration,
    pub ping_interval: Duration,
    pub outage_limit: Duration,
    pub stagnation_limit: Duration,
    pub sink_stall_limit: Duration,
    pub sound_ask_timeout: Duration,
    pub eof_drain: Duration,
    pub retry_base: Duration,
    pub retry_cap: Duration,
    pub playlist_poll: Duration,
}

impl Default for WorkerTiming {
    fn default() -> Self {
        Self {
            prebuf_bytes: DEFAULT_PREBUF_BYTES,
            timeline_interval: TIMELINE_INTERVAL,
            ping_interval: PING_INTERVAL,
            outage_limit: DEFAULT_OUTAGE_LIMIT,
            stagnation_limit: DEFAULT_STAGNATION_LIMIT,
            sink_stall_limit: DEFAULT_SINK_STALL_LIMIT,
            sound_ask_timeout: DEFAULT_SOUND_ASK_TIMEOUT,
            eof_drain: DEFAULT_EOF_DRAIN,
            retry_base: Duration::from_millis(500),
            retry_cap: Duration::from_secs(5),
            playlist_poll: Duration::from_millis(500),
        }
    }
}

/// Sink abstraction so unit tests can exercise the full 2-thread HLS -> demux -> AAC pipeline
/// with a real-time draining sink, while the head unit uses [`PulseOutput`].
pub trait AudioSink: Send + 'static {
    fn cork(&mut self, paused: bool) -> Result<(), AudioError>;
    fn flush(&mut self) -> Result<(), AudioError>;
    fn writable_bytes(&self) -> Result<usize, AudioError>;
    fn write_pcm(&mut self, samples: &[i16], pts_us: Option<u64>) -> Result<(), AudioError>;
    fn clock_sample(&self) -> Option<AudioClockSample>;
    fn buffered_duration(&self) -> Duration {
        Duration::ZERO
    }
}

impl AudioSink for PulseOutput {
    fn cork(&mut self, paused: bool) -> Result<(), AudioError> {
        PulseOutput::cork(self, paused)
    }
    fn flush(&mut self) -> Result<(), AudioError> {
        PulseOutput::flush(self)
    }
    fn writable_bytes(&self) -> Result<usize, AudioError> {
        PulseOutput::writable_bytes(self)
    }
    fn write_pcm(&mut self, samples: &[i16], pts_us: Option<u64>) -> Result<(), AudioError> {
        PulseOutput::write_pcm(self, samples, pts_us)
    }
    fn clock_sample(&self) -> Option<AudioClockSample> {
        PulseOutput::clock_sample(self)
    }
    fn buffered_duration(&self) -> Duration {
        PulseOutput::buffered_duration(self)
    }
}

/// `decode_video` flag and 3-frame queue protected by ONE lock so toggling visibility never
/// races with a worker push or leaves an old frame queued after uncover.
pub(crate) struct VideoOutput {
    pub(crate) decode_video: bool,
    pub(crate) frames: VecDeque<DecodedFrame>,
}

/// Atomic stream-discontinuity handoff (seek or 404/410 session restart) kept under one lock
/// so the playback worker can never race a stale position update against a new seek.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ResetState {
    pub(crate) epoch: u64,
    pub(crate) wants_preview: bool,
}

pub(crate) struct SharedControl {
    pub(crate) stop: Arc<AtomicBool>,
    pub(crate) req_cancel: Arc<AtomicBool>,
    pub(crate) stop_deadline: Mutex<Option<Instant>>,
    pub(crate) corked: AtomicBool,
    pub(crate) user_paused: AtomicBool,
    /// The film's sound is gone: what is written to the sink is silence, so that the film keeps its
    /// clock and can't be heard over the source that took the sound.
    pub(crate) silent: AtomicBool,
    pub(crate) audio_ready: AtomicBool,
    pub(crate) has_local_data: AtomicBool,
    pub(crate) ended: AtomicBool,
    pub(crate) error: Mutex<Option<SessionError>>,
    pub(crate) position_ms: AtomicU64,
    pub(crate) audio_clock: Mutex<Option<AudioClockSample>>,
    pub(crate) video: Mutex<VideoOutput>,
    pub(crate) seek_request: Mutex<Option<(u64, String)>>,
    pub(crate) reset: Mutex<ResetState>,
    #[cfg(test)]
    pub(crate) preview_pcm_peak: std::sync::atomic::AtomicUsize,
    pub(crate) timeline_state: Mutex<TimelineState>,
    pub(crate) timeline_dirty: AtomicBool,
    pub(crate) wake: (Mutex<()>, Condvar),
}

impl SharedControl {
    pub(crate) fn request_seek(&self, offset_ms: u64) {
        {
            let mut r = self.reset.lock().unwrap();
            r.epoch += 1;
            r.wants_preview = true;
            self.position_ms.store(offset_ms, Ordering::Release);
        }
        self.wake_workers();
    }

    pub(crate) fn request_restart(&self) -> u64 {
        let offset_ms = {
            let mut r = self.reset.lock().unwrap();
            let pos = self.position_ms.load(Ordering::Acquire);
            r.epoch += 1;
            r.wants_preview = false;
            pos
        };
        self.wake_workers();
        offset_ms
    }

    pub(crate) fn reset_epoch(&self) -> u64 {
        self.reset.lock().unwrap().epoch
    }

    pub(crate) fn snapshot_reset(&self) -> ResetState {
        *self.reset.lock().unwrap()
    }

    /// Updates `audio_clock` and `position_ms` ONLY if `reset.epoch == seen_epoch` under the
    /// same lock as `request_seek` / `request_restart`, preventing any stale position overwrite.
    pub(crate) fn publish_clock_if_epoch(
        &self,
        seen_epoch: u64,
        sample: AudioClockSample,
        pos_ms: u64,
    ) {
        let r = self.reset.lock().unwrap();
        if r.epoch == seen_epoch {
            *self.audio_clock.lock().unwrap() = Some(sample);
            self.position_ms.store(pos_ms, Ordering::Release);
        }
    }

    pub(crate) fn set_error(&self, err: SessionError) {
        let mut g = self.error.lock().unwrap();
        if g.is_none() {
            *g = Some(err);
        }
    }

    pub(crate) fn wake_workers(&self) {
        let _g = self.wake.0.lock().unwrap();
        self.wake.1.notify_all();
    }

    pub(crate) fn wait_interruptible(&self, duration: Duration) {
        if duration.is_zero() || self.stop.load(Ordering::Acquire) {
            return;
        }
        let g = self.wake.0.lock().unwrap();
        if !self.stop.load(Ordering::Acquire) {
            let _ = self.wake.1.wait_timeout(g, duration);
        }
    }

    /// Waits until `duration` has elapsed, waking early ONLY on stop or a pending seek so
    /// unrelated wakes (e.g. pause or visibility changes) cannot cut retry backoffs short.
    pub(crate) fn wait_retry(&self, duration: Duration) {
        let deadline = Instant::now() + duration;
        let mut g = self.wake.0.lock().unwrap();
        loop {
            if self.stop.load(Ordering::Acquire) || self.seek_request.lock().unwrap().is_some() {
                return;
            }
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return;
            };
            if rem.is_zero() {
                return;
            }
            let (ng, _) = self.wake.1.wait_timeout(g, rem).unwrap();
            g = ng;
        }
    }

    pub(crate) fn teardown_deadline(&self) -> Instant {
        self.stop_deadline
            .lock()
            .unwrap()
            .unwrap_or_else(|| Instant::now() + Duration::from_millis(2500))
    }
}

/// Non-blocking handle for a session that is tearing down in the background.
pub struct StoppingSession {
    playback: Option<JoinHandle<()>>,
    stream: Option<JoinHandle<()>>,
}

impl StoppingSession {
    pub fn poll_reap(&mut self) -> bool {
        if self.playback.as_ref().is_some_and(JoinHandle::is_finished)
            && let Some(h) = self.playback.take()
        {
            let _ = h.join();
        }
        if self.stream.as_ref().is_some_and(JoinHandle::is_finished)
            && let Some(h) = self.stream.take()
        {
            let _ = h.join();
        }
        self.playback.is_none() && self.stream.is_none()
    }

    /// Waits for both threads up to `deadline`, then leaves any stuck thread behind.
    pub fn join_until(mut self, deadline: Instant) {
        while Instant::now() < deadline {
            if self.poll_reap() {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = self.poll_reap();
    }
}

/// Active two-thread playback session exposing a single polled [`SessionStatus`].
pub struct PlaybackSession {
    control: Arc<SharedControl>,
    queue: Arc<StreamQueue>,
    stream_thread: Option<JoinHandle<()>>,
    playback_thread: Option<JoinHandle<()>>,
}

impl PlaybackSession {
    /// Starts a playback session, returning an error if either worker thread fails to spawn.
    #[allow(clippy::too_many_arguments)]
    pub fn start_with_sink<S, F, D>(
        stream: PlexStream,
        item: PlayItem,
        offset_ms: u64,
        req_cancel: Arc<AtomicBool>,
        timing: WorkerTiming,
        refresh_token: Option<TokenRefresher>,
        initial_decode_video: bool,
        open_decoder: D,
        open_sink: F,
    ) -> Result<Self, String>
    where
        S: AudioSink,
        F: FnOnce(u32, &AtomicBool) -> Result<S, AudioError> + Send + 'static,
        D: Fn(&AtomicBool) -> Result<Option<Box<dyn VideoDecoder>>, DecoderError> + Send + 'static,
    {
        let queue = Arc::new(StreamQueue::new(timing.prebuf_bytes));
        let control = Arc::new(SharedControl {
            stop: Arc::new(AtomicBool::new(false)),
            req_cancel,
            stop_deadline: Mutex::new(None),
            corked: AtomicBool::new(true),
            user_paused: AtomicBool::new(false),
            silent: AtomicBool::new(false),
            audio_ready: AtomicBool::new(false),
            has_local_data: AtomicBool::new(false),
            ended: AtomicBool::new(false),
            error: Mutex::new(None),
            position_ms: AtomicU64::new(offset_ms),
            audio_clock: Mutex::new(None),
            video: Mutex::new(VideoOutput {
                decode_video: initial_decode_video,
                frames: VecDeque::with_capacity(MAX_VIDEO_FRAMES),
            }),
            seek_request: Mutex::new(None),
            reset: Mutex::new(ResetState { epoch: 0, wants_preview: false }),
            #[cfg(test)]
            preview_pcm_peak: std::sync::atomic::AtomicUsize::new(0),
            timeline_state: Mutex::new(TimelineState::Buffering),
            timeline_dirty: AtomicBool::new(false),
            wake: (Mutex::new(()), Condvar::new()),
        });

        let q1 = Arc::clone(&queue);
        let c1 = Arc::clone(&control);
        let stream_thread = thread::Builder::new()
            .name("player-stream".into())
            .spawn(move || {
                run_stream_worker(stream, item, offset_ms, timing, refresh_token, q1, c1)
            })
            .map_err(|e| format!("spawn player-stream failed: {e}"))?;

        let q2 = Arc::clone(&queue);
        let c2 = Arc::clone(&control);
        let playback_thread = match thread::Builder::new()
            .name("player-playback".into())
            .spawn(move || run_playback_worker(timing, q2, c2, open_decoder, open_sink))
        {
            Ok(h) => h,
            Err(e) => {
                control.stop.store(true, Ordering::Release);
                control.req_cancel.store(true, Ordering::Release);
                queue.clear();
                control.wake_workers();
                let _ = stream_thread.join();
                return Err(format!("spawn player-playback failed: {e}"));
            }
        };

        Ok(Self {
            control,
            queue,
            stream_thread: Some(stream_thread),
            playback_thread: Some(playback_thread),
        })
    }

    /// Returns a consistent snapshot of the session's state, including unexpected worker exit.
    pub fn status(&self) -> SessionStatus {
        let seeking = self.control.seek_request.lock().unwrap().is_some();
        let has_local = self.control.has_local_data.load(Ordering::Acquire);
        let ended = self.control.ended.load(Ordering::Acquire);
        let mut error = self.control.error.lock().unwrap().clone();
        if error.is_none() && !ended && !self.control.stop.load(Ordering::Acquire) {
            let playback_dead = self.playback_thread.as_ref().is_some_and(JoinHandle::is_finished);
            let stream_dead = self.stream_thread.as_ref().is_some_and(JoinHandle::is_finished);
            if playback_dead || (stream_dead && !self.queue.is_eof()) {
                error = Some(SessionError::Fatal(
                    PlaybackError::Other,
                    "playback worker exited unexpectedly".into(),
                ));
            }
        }
        SessionStatus {
            audio_ready: self.control.audio_ready.load(Ordering::Acquire),
            buffered: !seeking && self.queue.is_buffered(has_local),
            position_ms: self.control.position_ms.load(Ordering::Acquire),
            ended,
            error,
        }
    }

    pub fn set_corked(&self, paused: bool, user_paused: bool) {
        self.control.corked.store(paused, Ordering::Release);
        self.control.user_paused.store(user_paused, Ordering::Release);
        let next_tl = if paused { TimelineState::Paused } else { TimelineState::Playing };
        let mut g = self.control.timeline_state.lock().unwrap();
        if *g != next_tl {
            *g = next_tl;
            self.control.timeline_dirty.store(true, Ordering::Release);
        }
        self.control.wake_workers();
        self.queue.wake_all();
    }

    pub fn set_user_paused(&self, user_paused: bool) {
        self.control.user_paused.store(user_paused, Ordering::Release);
    }

    /// Whether the film goes on without its sound.
    pub fn set_silent(&self, silent: bool) {
        self.control.silent.store(silent, Ordering::Release);
    }

    /// Toggles video decoding atomically with clearing the 3-frame output queue (both on disable
    /// and on re-enable so an old queued picture can never appear after uncover). Only wakes
    /// workers on an actual state change.
    pub fn set_decode_video(&self, enabled: bool) {
        let changed = {
            let mut v = self.control.video.lock().unwrap();
            if v.decode_video != enabled {
                v.decode_video = enabled;
                v.frames.clear();
                true
            } else {
                false
            }
        };
        if changed {
            self.control.wake_workers();
        }
    }

    pub fn peek_frame_meta(&self) -> Option<(Option<u64>, usize)> {
        let v = self.control.video.lock().unwrap();
        v.frames.front().map(|f| (f.pts_us, v.frames.len()))
    }

    pub fn pop_frame(&self) -> Option<DecodedFrame> {
        let f = self.control.video.lock().unwrap().frames.pop_front();
        if f.is_some() {
            self.control.wake_workers();
        }
        f
    }

    pub fn seek(&self, offset_ms: u64, new_plex_session: String) {
        *self.control.seek_request.lock().unwrap() = Some((offset_ms, new_plex_session));
        self.control.req_cancel.store(true, Ordering::Release);
        self.control.video.lock().unwrap().frames.clear();
        self.queue.clear();
        self.control.has_local_data.store(false, Ordering::Release);
        self.control.request_seek(offset_ms);
    }

    pub fn clock_sample(&self) -> Option<AudioClockSample> {
        *self.control.audio_clock.lock().unwrap()
    }

    pub fn begin_stop(mut self, deadline: Instant) -> StoppingSession {
        self.signal_stop(deadline);
        StoppingSession { playback: self.playback_thread.take(), stream: self.stream_thread.take() }
    }

    #[cfg(test)]
    pub fn stop_and_join(self, deadline: Instant) {
        self.begin_stop(deadline).join_until(deadline);
    }

    fn signal_stop(&self, deadline: Instant) {
        *self.control.stop_deadline.lock().unwrap() = Some(deadline);
        self.control.stop.store(true, Ordering::Release);
        self.control.req_cancel.store(true, Ordering::Release);
        self.control.video.lock().unwrap().frames.clear();
        self.queue.clear();
        self.control.wake_workers();
    }

    #[cfg(test)]
    pub fn peak_queue_bytes(&self) -> usize {
        self.queue.peak_bytes()
    }

    #[cfg(test)]
    pub fn preview_pcm_peak(&self) -> usize {
        self.control.preview_pcm_peak.load(Ordering::Acquire)
    }
}

impl Drop for PlaybackSession {
    fn drop(&mut self) {
        let dl = Instant::now() + Duration::from_millis(2500);
        self.signal_stop(dl);
        let st = StoppingSession {
            playback: self.playback_thread.take(),
            stream: self.stream_thread.take(),
        };
        st.join_until(dl);
    }
}

/// Bounded compressed H.264 access-unit queue enforcing `MAX_COMPRESSED_VIDEO_BYTES` with
/// keyframe-clean overflow recovery.
struct CompressedVideoQueue {
    packets: VecDeque<ElementaryPacket>,
    bytes: usize,
    needs_reset: bool,
}

impl CompressedVideoQueue {
    fn new() -> Self {
        Self { packets: VecDeque::new(), bytes: 0, needs_reset: false }
    }

    fn pkt_account_bytes(pkt: &ElementaryPacket) -> usize {
        pkt.data.len().max(MIN_COMPRESSED_PKT_ACCOUNT_BYTES)
    }

    fn is_empty(&self) -> bool {
        self.packets.is_empty()
    }

    fn front(&self) -> Option<&ElementaryPacket> {
        self.packets.front()
    }

    fn clear(&mut self) {
        self.packets.clear();
        self.bytes = 0;
    }

    fn pop(&mut self) -> Option<ElementaryPacket> {
        let pkt = self.packets.pop_front()?;
        self.bytes = self.bytes.saturating_sub(Self::pkt_account_bytes(&pkt));
        Some(pkt)
    }

    fn drain_prefix(&mut self, count: usize) {
        for pkt in self.packets.drain(..count) {
            self.bytes = self.bytes.saturating_sub(Self::pkt_account_bytes(&pkt));
        }
    }

    fn push(&mut self, pkt: ElementaryPacket) {
        // If we previously overflowed and dropped a GOP, discard non-keyframes until a fresh IDR.
        if self.needs_reset && self.packets.is_empty() && !pkt.is_keyframe {
            return;
        }
        let acct = Self::pkt_account_bytes(&pkt);
        if self.bytes.saturating_add(acct) > MAX_COMPRESSED_VIDEO_BYTES {
            // Skip cleanly to the newest queued keyframe (or drop the whole queue to await one),
            // never silently dropping a single P-frame out of order.
            if pkt.is_keyframe {
                self.clear();
                self.needs_reset = true;
            } else if let Some(kf_idx) = self
                .packets
                .iter()
                .enumerate()
                .skip(1)
                .rev()
                .find_map(|(i, p)| p.is_keyframe.then_some(i))
            {
                self.drain_prefix(kf_idx);
                self.needs_reset = true;
                if self.bytes.saturating_add(acct) > MAX_COMPRESSED_VIDEO_BYTES {
                    self.clear();
                    return;
                }
            } else {
                self.clear();
                self.needs_reset = true;
                return;
            }
        }
        self.bytes = self.bytes.saturating_add(acct);
        self.packets.push_back(pkt);
    }

    /// If the front packet is > 250 ms behind `audio_us` and a newer IDR is queued, skips to it.
    fn skip_late_to_keyframe(&mut self, audio_us: u64) -> bool {
        let Some(front_pts) = self.front().and_then(|p| p.pts_us) else {
            return false;
        };
        if (front_pts as i64) - (audio_us as i64) >= VIDEO_KEYFRAME_SKIP_LAG_US {
            return false;
        }
        let Some(kf_idx) = self.packets.iter().enumerate().skip(1).find_map(|(i, p)| {
            (p.is_keyframe && p.pts_us.is_some_and(|t| t >= front_pts)).then_some(i)
        }) else {
            return false;
        };
        self.drain_prefix(kf_idx);
        true
    }
}

/// Single demux/audio/compressed-video reader feeding `<= 64 KiB` slices without dropping video.
struct DemuxCursor {
    /// The time in the film at which the first segment taken from the queue starts.
    start_ms: Option<u64>,
    demux: TsDemuxer,
    aac: AacDecoder,
    packets: Vec<ElementaryPacket>,
    current_seg: Vec<u8>,
    current_off: usize,
    pending_pcm: VecDeque<PcmFrame>,
    pending_pcm_samples: usize,
    /// The stream's parameter sets, put in front of each keyframe that comes without them, so that a
    /// decoder can start at any keyframe.
    last_sps_pps: Vec<u8>,
    video: CompressedVideoQueue,
    bytes_since_last_audio: usize,
    reached_eof: bool,
}

impl DemuxCursor {
    fn new() -> Self {
        Self {
            start_ms: None,
            demux: TsDemuxer::new(),
            aac: AacDecoder::new(),
            packets: Vec::new(),
            current_seg: Vec::new(),
            current_off: 0,
            pending_pcm: VecDeque::new(),
            pending_pcm_samples: 0,
            last_sps_pps: Vec::new(),
            video: CompressedVideoQueue::new(),
            bytes_since_last_audio: 0,
            reached_eof: false,
        }
    }

    fn has_local_data(&self) -> bool {
        !self.pending_pcm.is_empty() || self.current_off < self.current_seg.len()
    }

    /// Demuxes at most one 64 KiB slice into `pending_pcm` and `video`.
    /// Returns `Ok(Some(bytes))` when a slice (or EOF finish, `0` bytes) was processed, or
    /// `Ok(None)` when the queue is empty/stopped/already at EOF.
    fn next_slice(
        &mut self,
        queue: &StreamQueue,
        control: &SharedControl,
    ) -> Result<Option<usize>, String> {
        if self.reached_eof {
            return Ok(None);
        }
        if self.current_off >= self.current_seg.len() {
            match queue.pop(Duration::from_millis(20), &control.stop) {
                PopResult::Stopped => return Ok(None),
                PopResult::Empty => {
                    if self.pending_pcm.is_empty() {
                        control.has_local_data.store(false, Ordering::Release);
                        queue.mark_starved_if_empty();
                    }
                    return Ok(None);
                }
                PopResult::Segment { start_ms, bytes } => {
                    self.start_ms.get_or_insert(start_ms);
                    self.current_seg = bytes;
                    self.current_off = 0;
                    control.has_local_data.store(true, Ordering::Release);
                }
                PopResult::Eof => {
                    self.reached_eof = true;
                    self.packets.clear();
                    self.demux.finish(&mut self.packets);
                    self.route_packets()?;
                    return Ok(Some(0));
                }
            }
        }
        let end = (self.current_off + DEMUX_CHUNK_BYTES).min(self.current_seg.len());
        let slice = &self.current_seg[self.current_off..end];
        let n = slice.len();
        self.current_off = end;
        self.bytes_since_last_audio += n;
        self.packets.clear();
        self.demux.push(slice, &mut self.packets);
        self.route_packets()?;
        if self.bytes_since_last_audio >= MAX_NO_AUDIO_BYTES {
            return Err("no decodable audio stream".into());
        }
        Ok(Some(n))
    }

    fn route_packets(&mut self) -> Result<(), String> {
        let mut pkts = std::mem::take(&mut self.packets);
        let mut tmp_pcm = Vec::new();
        let res = (|| {
            for pkt in pkts.drain(..) {
                match pkt.kind {
                    StreamKind::AudioAac => {
                        tmp_pcm.clear();
                        self.aac
                            .decode_adts(&pkt.data, pkt.pts_us, &mut tmp_pcm)
                            .map_err(|e| e.to_string())?;
                        for f in tmp_pcm.drain(..) {
                            self.pending_pcm_samples += f.samples.len();
                            self.bytes_since_last_audio = 0;
                            self.pending_pcm.push_back(f);
                        }
                    }
                    StreamKind::VideoH264 => {
                        let mut pkt = pkt;
                        if let Some(params) = nac_video::demux::extract_annexb_sps_pps(&pkt.data) {
                            self.last_sps_pps = params;
                        } else if pkt.is_keyframe {
                            pkt.data.splice(0..0, self.last_sps_pps.iter().copied());
                        }
                        self.video.push(pkt);
                    }
                }
            }
            Ok(())
        })();
        self.packets = pkts;
        res
    }
}

fn map_decoder_error(err: DecoderError) -> SessionError {
    SessionError::Fatal(PlaybackError::Other, err.to_string())
}

fn run_playback_worker<S, F, D>(
    timing: WorkerTiming,
    queue: Arc<StreamQueue>,
    control: Arc<SharedControl>,
    open_decoder: D,
    open_sink: F,
) where
    S: AudioSink,
    F: FnOnce(u32, &AtomicBool) -> Result<S, AudioError>,
    D: Fn(&AtomicBool) -> Result<Option<Box<dyn VideoDecoder>>, DecoderError>,
{
    let mut cur = DemuxCursor::new();
    let mut seen_reset_epoch = control.reset_epoch();

    // 1. Pre-buffer and decode the first AAC frame to open PulseAudio at its exact sample rate.
    let sample_rate = loop {
        if control.stop.load(Ordering::Acquire) {
            return;
        }
        if let Some(first) = cur.pending_pcm.front() {
            break first.sample_rate;
        }
        if !queue.is_buffered(false) {
            control.wait_interruptible(Duration::from_millis(20));
            continue;
        }
        // Snapshot `reset.epoch` right before popping the first segment so a 404/410 restart
        // during initial startup does not cause step 2 to discard segment 0 of the new stream.
        let reset_epoch = control.reset_epoch();
        if !cur.has_local_data() && reset_epoch != seen_reset_epoch {
            seen_reset_epoch = reset_epoch;
            cur = DemuxCursor::new();
        }
        match cur.next_slice(&queue, &control) {
            Ok(Some(_)) => {}
            Ok(None) if cur.reached_eof => {
                if let Some(first) = cur.pending_pcm.front() {
                    break first.sample_rate;
                }
                control.set_error(SessionError::Fatal(
                    PlaybackError::ServerRefused,
                    "no decodable audio stream".into(),
                ));
                return;
            }
            Ok(None) => continue,
            Err(m) => {
                control.set_error(SessionError::Fatal(PlaybackError::Other, m));
                return;
            }
        }
    };

    let mut sink = match open_sink(sample_rate, &control.stop) {
        Ok(s) => s,
        Err(AudioError::Cancelled) => return,
        Err(err) => {
            control.set_error(SessionError::Fatal(PlaybackError::Audio, err.to_string()));
            return;
        }
    };

    control.has_local_data.store(true, Ordering::Release);
    control.audio_ready.store(true, Ordering::Release);

    let max_pcm_ahead_samples = ((sample_rate as u64) * 2 * MAX_PCM_AHEAD_MS / 1000) as usize;
    let mut last_corked = true;
    // Opened with the first picture to decode, so that the chip isn't taken while the film loads.
    let mut decoder: Option<Box<dyn VideoDecoder>> = None;
    let mut seek_preview_needed = false;
    let mut seek_preview_bytes: usize = 0;
    let mut first_pts_us: Option<u64> = None;
    let mut last_audio_progress = Instant::now();

    'playing: while !control.stop.load(Ordering::Acquire) {
        // 2. Handle in-session seek or 404/410 session restart: drop any in-flight segment,
        //    flush PulseAudio, reset demux/decoder, and re-anchor timestamps atomically.
        let reset = control.snapshot_reset();
        if reset.epoch != seen_reset_epoch {
            seen_reset_epoch = reset.epoch;
            let _ = sink.flush();
            *control.audio_clock.lock().unwrap() = None;
            control.video.lock().unwrap().frames.clear();
            if let Some(d) = decoder.as_mut() {
                d.reset();
            }
            cur = DemuxCursor::new();
            first_pts_us = None;
            control.has_local_data.store(false, Ordering::Release);
            seek_preview_needed = reset.wants_preview;
            seek_preview_bytes = 0;
            last_audio_progress = Instant::now();
        }

        // 3. When the picture is on no screen any more, close the decoder immediately so
        //    CarPlay and unit media have the video chip to themselves.
        let decode_video = control.video.lock().unwrap().decode_video;
        if !decode_video {
            decoder = None;
            cur.video.clear();
            cur.video.needs_reset = false;
        }

        // 4. ONE single place owns sink.cork(...).
        let want_corked = control.corked.load(Ordering::Acquire);
        if want_corked != last_corked {
            if let Err(err) = sink.cork(want_corked) {
                control.set_error(SessionError::Fatal(PlaybackError::Audio, err.to_string()));
                break 'playing;
            }
            last_corked = want_corked;
            last_audio_progress = Instant::now();
        }

        if want_corked {
            // If paused right after a seek, keep feeding video packets until the decoder actually
            // outputs a preview frame (bounded by both TS bytes and buffered PCM so an audio-only
            // stream never reads or decodes the whole film into RAM).
            if seek_preview_needed && decode_video && (!cur.video.is_empty() || !cur.reached_eof) {
                if cur.video.is_empty() && !cur.reached_eof {
                    if seek_preview_bytes >= MAX_SEEK_PREVIEW_BYTES
                        || cur.pending_pcm_samples >= MAX_SEEK_PREVIEW_PCM_SAMPLES
                    {
                        seek_preview_needed = false;
                        continue;
                    }
                    match cur.next_slice(&queue, &control) {
                        Ok(Some(n)) => {
                            seek_preview_bytes = seek_preview_bytes.saturating_add(n);
                            #[cfg(test)]
                            control
                                .preview_pcm_peak
                                .fetch_max(cur.pending_pcm_samples, Ordering::AcqRel);
                        }
                        Ok(None) => {
                            control.wait_interruptible(Duration::from_millis(15));
                            continue;
                        }
                        Err(m) => {
                            control.set_error(SessionError::Fatal(PlaybackError::Other, m));
                            break 'playing;
                        }
                    }
                }
                match decode_one_video_packet(&mut cur, &mut decoder, &open_decoder, &control, None)
                {
                    Ok(out) if out.produced_frame => seek_preview_needed = false,
                    Ok(out) if out.did_work => {}
                    Ok(_) => control.wait_interruptible(Duration::from_millis(15)),
                    Err(err) => {
                        control.set_error(map_decoder_error(err));
                        break 'playing;
                    }
                }
            } else {
                control.wait_interruptible(Duration::from_millis(20));
            }
            continue;
        }

        // 5. Fill PulseAudio with decoded PCM until its buffer is full (refilling from demux as
        //    needed) BEFORE decoding video so a slow video decoder never causes audio underruns.
        let mut did_work = false;
        loop {
            if control.stop.load(Ordering::Acquire)
                || control.corked.load(Ordering::Acquire)
                || control.reset_epoch() != seen_reset_epoch
            {
                break;
            }
            if cur.pending_pcm_samples < max_pcm_ahead_samples && !cur.reached_eof {
                match cur.next_slice(&queue, &control) {
                    Ok(Some(_)) => did_work = true,
                    Ok(None) => {}
                    Err(m) => {
                        control.set_error(SessionError::Fatal(PlaybackError::Other, m));
                        break 'playing;
                    }
                }
            }
            let Some(front) = cur.pending_pcm.front() else {
                last_audio_progress = Instant::now();
                break;
            };
            let need_bytes = front.samples.len() * 2;
            match sink.writable_bytes() {
                Ok(avail) if avail >= need_bytes => {
                    let mut frame = cur.pending_pcm.pop_front().unwrap();
                    cur.pending_pcm_samples =
                        cur.pending_pcm_samples.saturating_sub(frame.samples.len());
                    if first_pts_us.is_none() {
                        first_pts_us = frame.pts_us;
                    }
                    if control.silent.load(Ordering::Acquire) {
                        frame.samples.fill(0);
                    }
                    if let Err(err) = sink.write_pcm(&frame.samples, frame.pts_us) {
                        control
                            .set_error(SessionError::Fatal(PlaybackError::Audio, err.to_string()));
                        break 'playing;
                    }
                    if let Some(sample) = sink.clock_sample() {
                        let base = first_pts_us.unwrap_or(0);
                        let rel_ms = sample.pts_us.saturating_sub(base) / 1000;
                        control.publish_clock_if_epoch(
                            seen_reset_epoch,
                            sample,
                            cur.start_ms.unwrap_or(0).saturating_add(rel_ms),
                        );
                    }
                    control.has_local_data.store(cur.has_local_data(), Ordering::Release);
                    last_audio_progress = Instant::now();
                    did_work = true;
                }
                Ok(_) => {
                    // PulseAudio buffer is full; check stall even when video is waiting/decoding.
                    if last_audio_progress.elapsed() >= timing.sink_stall_limit {
                        control.set_error(SessionError::Fatal(
                            PlaybackError::Audio,
                            "PulseAudio sink stalled".into(),
                        ));
                        break 'playing;
                    }
                    break;
                }
                Err(err) => {
                    control.set_error(SessionError::Fatal(PlaybackError::Audio, err.to_string()));
                    break 'playing;
                }
            }
        }

        // 6. Decode ONE compressed video packet in order whenever there is room in the 3-frame queue.
        if decode_video && !cur.video.is_empty() {
            let audio_us = control
                .audio_clock
                .lock()
                .unwrap()
                .map(|c| c.extrapolated_us(Instant::now(), true));
            match decode_one_video_packet(&mut cur, &mut decoder, &open_decoder, &control, audio_us)
            {
                Ok(out) => {
                    if out.produced_frame {
                        seek_preview_needed = false;
                    }
                    did_work |= out.did_work;
                }
                Err(err) => {
                    control.set_error(map_decoder_error(err));
                    break 'playing;
                }
            }
        }

        // 7. EOF drain: wait until PulseAudio has played all buffered audio (bounded by
        //    `timing.eof_drain`) while continuing to decode any trailing video frames, never
        //    ending if paused, seeked, or restarted during the drain.
        if cur.reached_eof && cur.pending_pcm.is_empty() {
            let drain_cap = Instant::now() + timing.eof_drain;
            while Instant::now() < drain_cap
                && !sink.buffered_duration().is_zero()
                && !control.stop.load(Ordering::Acquire)
                && !control.corked.load(Ordering::Acquire)
                && control.reset_epoch() == seen_reset_epoch
            {
                let mut did_v = false;
                let drain_video = control.video.lock().unwrap().decode_video;
                if drain_video && !cur.video.is_empty() {
                    let audio_us = control
                        .audio_clock
                        .lock()
                        .unwrap()
                        .map(|c| c.extrapolated_us(Instant::now(), true));
                    match decode_one_video_packet(
                        &mut cur,
                        &mut decoder,
                        &open_decoder,
                        &control,
                        audio_us,
                    ) {
                        Ok(out) => did_v = out.did_work,
                        Err(err) => {
                            control.set_error(map_decoder_error(err));
                            break 'playing;
                        }
                    }
                }
                if !did_v {
                    control.wait_interruptible(Duration::from_millis(10));
                }
            }
            if !control.stop.load(Ordering::Acquire)
                && !control.corked.load(Ordering::Acquire)
                && control.reset_epoch() == seen_reset_epoch
            {
                control.ended.store(true, Ordering::Release);
                break 'playing;
            }
        } else if !did_work {
            control.wait_interruptible(Duration::from_millis(5));
        }
    }

    // The chip first: CarPlay may be waiting for it, and closing the sound can take a while.
    drop(decoder);
    drop(sink);
}

#[derive(Clone, Copy, Debug)]
struct DecodeOutcome {
    did_work: bool,
    produced_frame: bool,
}

/// Decodes at most ONE compressed video access unit in strict order when the 3-frame queue has
/// room. If the front packet is > 250 ms late behind `audio_us` and a newer IDR keyframe is
/// already queued, skips cleanly to that keyframe and resets the decoder. Opens the decoder if there
/// is none yet.
fn decode_one_video_packet(
    cur: &mut DemuxCursor,
    decoder: &mut Option<Box<dyn VideoDecoder>>,
    open_decoder: impl Fn(&AtomicBool) -> Result<Option<Box<dyn VideoDecoder>>, DecoderError>,
    control: &SharedControl,
    audio_us: Option<u64>,
) -> Result<DecodeOutcome, DecoderError> {
    {
        let v = control.video.lock().unwrap();
        if !v.decode_video || v.frames.len() >= MAX_VIDEO_FRAMES || cur.video.is_empty() {
            return Ok(DecodeOutcome { did_work: false, produced_frame: false });
        }
    }

    if decoder.is_none() {
        *decoder = open_decoder(&control.stop)?;
    }
    let Some(decoder) = decoder else {
        // This build has no decoder.
        cur.video.clear();
        return Ok(DecodeOutcome { did_work: true, produced_frame: false });
    };

    if cur.video.needs_reset {
        cur.video.needs_reset = false;
        decoder.reset();
    }

    // If too far behind audio, skip only to a queued keyframe (never break P-frame dependencies).
    if let Some(apts) = audio_us
        && cur.video.skip_late_to_keyframe(apts)
    {
        decoder.reset();
    }

    let Some(pkt) = cur.video.pop() else {
        return Ok(DecodeOutcome { did_work: false, produced_frame: false });
    };
    let frames = decoder.decode(&pkt.data, pkt.pts_us, pkt.is_keyframe)?;
    if frames.is_empty() {
        return Ok(DecodeOutcome { did_work: true, produced_frame: false });
    }

    // Check `decode_video` under the SAME lock as the push so uncover never shows an old frame.
    let mut produced_frame = false;
    let mut v = control.video.lock().unwrap();
    if v.decode_video {
        for f in frames {
            if v.frames.len() < MAX_VIDEO_FRAMES {
                v.frames.push_back(f);
                produced_frame = true;
            }
        }
    }
    Ok(DecodeOutcome { did_work: true, produced_frame })
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    use nac_http::{Client, Config};
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use rustls::{RootCertStore, ServerConfig, ServerConnection, StreamOwned};

    use super::*;
    use crate::player::queue::FETCH_LOW_WATER_BYTES;
    use crate::player::stream::PlexTarget;

    pub(crate) const TONE_48K_TS: &[u8] = include_bytes!("testdata/tone_48k.ts");
    /// How long a test waits for what must happen. Long, because a loaded machine is slow; it costs
    /// nothing when the test passes.
    pub(crate) const PATIENCE: Duration = Duration::from_secs(30);
    const TONE_44K1_TS: &[u8] = include_bytes!("testdata/tone_44k1.ts");

    pub(crate) struct RealTimeSink {
        sample_rate: u32,
        capacity: usize,
        buffered: usize,
        corked: bool,
        last_drain: Instant,
        written_us: u64,
        clock_anchor: Option<(u64, u64)>,
        last_written_pts: Option<u64>,
        frames_played: u64,
        recorded: Arc<Mutex<Vec<i16>>>,
        fail_flag: Arc<AtomicBool>,
        underruns: Arc<AtomicUsize>,
        speed_mult: u64,
        hold_end: Arc<AtomicBool>,
    }

    impl RealTimeSink {
        pub(crate) fn new(
            sample_rate: u32,
            recorded: Arc<Mutex<Vec<i16>>>,
            fail_flag: Arc<AtomicBool>,
        ) -> Self {
            Self::with_speed(sample_rate, recorded, fail_flag, 10)
        }

        pub(crate) fn with_speed(
            sample_rate: u32,
            recorded: Arc<Mutex<Vec<i16>>>,
            fail_flag: Arc<AtomicBool>,
            speed_mult: u64,
        ) -> Self {
            Self::with_speed_and_underruns(
                sample_rate,
                recorded,
                fail_flag,
                speed_mult,
                Arc::new(AtomicUsize::new(0)),
            )
        }

        pub(crate) fn with_speed_and_underruns(
            sample_rate: u32,
            recorded: Arc<Mutex<Vec<i16>>>,
            fail_flag: Arc<AtomicBool>,
            speed_mult: u64,
            underruns: Arc<AtomicUsize>,
        ) -> Self {
            Self {
                sample_rate,
                capacity: 64 * 1024,
                buffered: 0,
                corked: true,
                last_drain: Instant::now(),
                written_us: 0,
                clock_anchor: None,
                last_written_pts: None,
                frames_played: 0,
                recorded,
                fail_flag,
                underruns,
                speed_mult,
                hold_end: Arc::default(),
            }
        }

        /// While `hold` is set, pretends that there is still sound to play, so that the film doesn't
        /// end before the test has seen all it waits for.
        pub(crate) fn hold_end(mut self, hold: &Arc<AtomicBool>) -> Self {
            self.hold_end = Arc::clone(hold);
            self
        }

        /// Seconds of sound that the sink takes ahead.
        pub(crate) fn with_capacity_secs(mut self, secs: usize) -> Self {
            self.capacity = self.sample_rate as usize * 4 * secs;
            self
        }

        fn drain_now(&mut self) {
            let now = Instant::now();
            if !self.corked {
                let elapsed_us = now.duration_since(self.last_drain).as_micros() as u64;
                let bytes = (elapsed_us * (self.sample_rate as u64) * 4 * self.speed_mult
                    / 1_000_000) as usize;
                if self.buffered > 0 && bytes > self.buffered {
                    self.underruns.fetch_add(1, Ordering::Relaxed);
                }
                let drained = bytes.min(self.buffered);
                self.buffered -= drained;
                self.frames_played += (drained / 4) as u64;
            }
            self.last_drain = now;
        }

        fn effective_buffered(&self) -> usize {
            if self.corked {
                return self.buffered;
            }
            let elapsed_us = self.last_drain.elapsed().as_micros() as u64;
            let bytes =
                (elapsed_us * (self.sample_rate as u64) * 4 * self.speed_mult / 1_000_000) as usize;
            self.buffered.saturating_sub(bytes)
        }

        fn raw_pa_us(&self) -> u64 {
            self.frames_played.saturating_mul(1_000_000) / (self.sample_rate.max(1) as u64)
        }
    }

    impl AudioSink for RealTimeSink {
        fn cork(&mut self, paused: bool) -> Result<(), AudioError> {
            if self.fail_flag.load(Ordering::Acquire) {
                return Err(AudioError::Pulse("PulseAudio restarted".into()));
            }
            self.drain_now();
            self.corked = paused;
            Ok(())
        }
        fn flush(&mut self) -> Result<(), AudioError> {
            self.drain_now();
            self.buffered = 0;
            self.written_us = self.raw_pa_us();
            self.clock_anchor = None;
            self.last_written_pts = None;
            Ok(())
        }
        fn writable_bytes(&self) -> Result<usize, AudioError> {
            if self.fail_flag.load(Ordering::Acquire) {
                return Err(AudioError::Pulse("PulseAudio disconnected".into()));
            }
            if self.corked {
                return Ok(0);
            }
            Ok(self.capacity.saturating_sub(self.effective_buffered()))
        }
        fn write_pcm(&mut self, samples: &[i16], pts_us: Option<u64>) -> Result<(), AudioError> {
            if self.fail_flag.load(Ordering::Acquire) {
                return Err(AudioError::Pulse("PulseAudio disconnected".into()));
            }
            self.drain_now();
            let frame_us = ((samples.len() / 2) as u64).saturating_mul(1_000_000)
                / (self.sample_rate.max(1) as u64);
            if let Some(p) = pts_us {
                let jumped = self.last_written_pts.is_none_or(|prev| p.abs_diff(prev) > 200_000);
                if jumped || self.clock_anchor.is_none() {
                    self.clock_anchor = Some((p, self.written_us));
                }
                self.last_written_pts = Some(p.saturating_add(frame_us));
            }
            self.buffered = self.buffered.saturating_add(samples.len() * 2);
            self.written_us = self.written_us.saturating_add(frame_us);
            self.recorded.lock().unwrap().extend_from_slice(samples);
            Ok(())
        }
        fn clock_sample(&self) -> Option<AudioClockSample> {
            let (ap, aw) = self.clock_anchor?;
            let pts_us = ap.saturating_add(self.raw_pa_us().saturating_sub(aw));
            Some(AudioClockSample { pts_us, at: Instant::now() })
        }
        fn buffered_duration(&self) -> Duration {
            if self.hold_end.load(Ordering::Acquire) {
                return Duration::from_secs(1);
            }
            if self.corked {
                return Duration::ZERO;
            }
            let rem_bytes = self.effective_buffered();
            let denom = (self.sample_rate.max(1) as u64) * 4 * self.speed_mult.max(1);
            Duration::from_micros((rem_bytes as u64).saturating_mul(1_000_000) / denom)
        }
    }

    pub(crate) fn reference_pcm(ts: &[u8]) -> Vec<i16> {
        let mut demux = TsDemuxer::new();
        let mut pkts = Vec::new();
        demux.push(ts, &mut pkts);
        demux.finish(&mut pkts);
        let mut aac = AacDecoder::new();
        let mut frames = Vec::new();
        let mut out = Vec::new();
        for p in &pkts {
            if p.kind == StreamKind::AudioAac {
                frames.clear();
                aac.decode_adts(&p.data, p.pts_us, &mut frames).unwrap();
                for f in &frames {
                    out.extend_from_slice(&f.samples);
                }
            }
        }
        out
    }

    fn make_tls() -> (RootCertStore, Arc<ServerConfig>) {
        let ca_key = KeyPair::generate().unwrap();
        let mut ca = CertificateParams::default();
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = ca.self_signed(&ca_key).unwrap();
        let key = KeyPair::generate().unwrap();
        let cert = CertificateParams::new(vec!["127.0.0.1".into()])
            .unwrap()
            .signed_by(&key, &ca, &ca_key)
            .unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(ca.der().clone()).unwrap();
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let cfg = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
            )
            .unwrap();
        (roots, Arc::new(cfg))
    }

    pub(crate) struct ServerOpts {
        pub(crate) segments: Vec<Vec<u8>>,
        pub(crate) fail_segment_hits: usize,
        pub(crate) always_fail_segments: bool,
        pub(crate) always_404_playlist: bool,
        pub(crate) hang_on_stop: bool,
        pub(crate) require_token: Option<String>,
        pub(crate) fail_after_seg: Option<(usize, usize)>,
        pub(crate) fail_second_segment_404: bool,
        pub(crate) restart_segments: Option<Vec<Vec<u8>>>,
        /// A segment that is always refused, and the HTTP status.
        pub(crate) segment_status: Option<(usize, u16)>,
    }

    impl Default for ServerOpts {
        fn default() -> Self {
            Self {
                segments: vec![TONE_48K_TS.to_vec()],
                fail_segment_hits: 0,
                always_fail_segments: false,
                always_404_playlist: false,
                hang_on_stop: false,
                require_token: None,
                fail_after_seg: None,
                fail_second_segment_404: false,
                restart_segments: None,
                segment_status: None,
            }
        }
    }

    pub(crate) struct TestServer {
        pub(crate) base_url: String,
        pub(crate) roots: RootCertStore,
        pub(crate) done: Arc<AtomicBool>,
        pub(crate) pings: Arc<AtomicUsize>,
        pub(crate) stops: Arc<AtomicUsize>,
        pub(crate) playlist_hits: Arc<AtomicUsize>,
        /// The numbers of the segments asked for, in order.
        pub(crate) segments_asked: Arc<Mutex<Vec<usize>>>,
        /// The times in the film, in seconds, at which conversions were started, in order.
        pub(crate) starts: Arc<Mutex<Vec<u64>>>,
        pub(crate) handle: JoinHandle<()>,
    }

    pub(crate) fn spawn_server(opts: ServerOpts) -> TestServer {
        let (roots, tls_cfg) = make_tls();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let done_bg = Arc::clone(&done);
        let pings = Arc::new(AtomicUsize::new(0));
        let pings_bg = Arc::clone(&pings);
        let stops = Arc::new(AtomicUsize::new(0));
        let stops_bg = Arc::clone(&stops);
        let playlist_hits = Arc::new(AtomicUsize::new(0));
        let pl_bg = Arc::clone(&playlist_hits);
        let segments_asked = Arc::new(Mutex::new(Vec::new()));
        let asked_bg = Arc::clone(&segments_asked);
        let starts = Arc::new(Mutex::new(Vec::new()));
        let starts_bg = Arc::clone(&starts);
        let mid_drops = Arc::new(AtomicUsize::new(0));
        let restarted = Arc::new(AtomicBool::new(false));

        let handle = thread::spawn(move || {
            while !done_bg.load(Ordering::Acquire) {
                let Ok((tcp, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let _ = tcp.set_nonblocking(false);
                let _ = tcp.set_read_timeout(Some(Duration::from_secs(2)));
                let Ok(conn) = ServerConnection::new(Arc::clone(&tls_cfg)) else { continue };
                let mut sock = StreamOwned::new(conn, tcp);
                let mut buf = [0u8; 4096];
                let Ok(n) = sock.read(&mut buf) else { continue };
                let req = String::from_utf8_lossy(&buf[..n]);
                let path =
                    req.lines().next().unwrap_or("").split_whitespace().nth(1).unwrap_or("/");

                if let Some(ref want_tok) = opts.require_token
                    && !path.contains("/stop")
                    && !req.contains(&format!("X-Plex-Token: {want_tok}"))
                {
                    let _ = sock.write_all(
                        b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    let _ = sock.flush();
                    continue;
                }
                // A real server finds no profile for the platform "Linux".
                if (path.contains("/decision?") || path.contains("/start.m3u8?"))
                    && !req.contains("X-Plex-Client-Profile-Name: Generic\r\n")
                {
                    let _ = sock.write_all(
                        b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    let _ = sock.flush();
                    continue;
                }
                if path.contains("/ping") {
                    pings_bg.fetch_add(1, Ordering::Relaxed);
                }
                if path.contains("/stop") {
                    stops_bg.fetch_add(1, Ordering::Relaxed);
                    if opts.hang_on_stop {
                        thread::sleep(Duration::from_secs(5));
                        continue;
                    }
                }
                if path.ends_with("/index.m3u8") && opts.always_404_playlist {
                    pl_bg.fetch_add(1, Ordering::Relaxed);
                    let _ = sock.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    let _ = sock.flush();
                    continue;
                }
                if path.ends_with(".ts") {
                    let idx: usize = path
                        .rsplit('/')
                        .next()
                        .and_then(|s| s.strip_suffix(".ts"))
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    let hit = {
                        let mut asked = asked_bg.lock().unwrap();
                        asked.push(idx);
                        asked.len() - 1
                    };
                    if let Some((refused, status)) = opts.segment_status
                        && idx == refused
                    {
                        let _ = sock.write_all(
                            format!(
                                "HTTP/1.1 {status} No\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            )
                            .as_bytes(),
                        );
                        let _ = sock.flush();
                        continue;
                    }
                    if opts.fail_second_segment_404
                        && hit == 1
                        && !restarted.swap(true, Ordering::AcqRel)
                    {
                        let _ = sock.write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                        let _ = sock.flush();
                        continue;
                    }
                    if opts.always_fail_segments || hit < opts.fail_segment_hits {
                        let segs = if restarted.load(Ordering::Acquire) {
                            opts.restart_segments.as_ref().unwrap_or(&opts.segments)
                        } else {
                            &opts.segments
                        };
                        let data = &segs[idx % segs.len()];
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            data.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes());
                        let _ = sock.write_all(&data[..data.len() / 2]);
                        let _ = sock.flush();
                        continue;
                    }
                    if let Some((after_idx, drop_count)) = opts.fail_after_seg
                        && idx >= after_idx
                        && mid_drops.fetch_add(1, Ordering::Relaxed) < drop_count
                    {
                        continue;
                    }
                    let segs = if restarted.load(Ordering::Acquire) {
                        opts.restart_segments.as_ref().unwrap_or(&opts.segments)
                    } else {
                        &opts.segments
                    };
                    let data = &segs[idx % segs.len()];
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        data.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes());
                    let _ = sock.write_all(data);
                    let _ = sock.flush();
                    continue;
                }
                let body: Vec<u8> = if path.starts_with("/video/:/transcode/universal/decision") {
                    br#"{"MediaContainer":{"generalDecisionCode":1000}}"#.to_vec()
                } else if path.starts_with("/video/:/transcode/universal/start.m3u8") {
                    let offset = path.split("&offset=").nth(1).and_then(|s| s.split('&').next());
                    starts_bg.lock().unwrap().push(offset.unwrap().parse().unwrap());
                    b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1328000\nbase/index.m3u8\n".to_vec()
                } else if path.ends_with("/index.m3u8") {
                    pl_bg.fetch_add(1, Ordering::Relaxed);
                    let seg_count = if restarted.load(Ordering::Acquire) {
                        opts.restart_segments.as_ref().map_or(opts.segments.len(), Vec::len)
                    } else {
                        opts.segments.len()
                    };
                    let mut m = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:1\n");
                    for i in 0..seg_count {
                        m.push_str(&format!("#EXTINF:0.5,\n{i:05}.ts\n"));
                    }
                    m.push_str("#EXT-X-ENDLIST\n");
                    m.into_bytes()
                } else {
                    Vec::new()
                };
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(hdr.as_bytes());
                let _ = sock.write_all(&body);
                let _ = sock.flush();
            }
        });

        TestServer {
            base_url: format!("https://127.0.0.1:{port}"),
            roots,
            done,
            pings,
            stops,
            playlist_hits,
            segments_asked,
            starts,
            handle,
        }
    }

    pub(crate) fn make_plex(
        base_url: String,
        roots: RootCertStore,
        token: &str,
        cancel: Arc<AtomicBool>,
    ) -> PlexStream {
        let client = Client::new(Config::default().with_root_store(roots)).unwrap();
        PlexStream::new(
            client,
            PlexTarget { base_url, token: token.into(), client_id: "cid".into() },
            "sess-t".into(),
            cancel,
        )
    }

    /// Short intervals, but limits that no test reaches by accident; one that is about a limit sets
    /// its own.
    pub(crate) fn fast_timing() -> WorkerTiming {
        WorkerTiming {
            prebuf_bytes: 1024,
            timeline_interval: Duration::from_millis(200),
            ping_interval: Duration::from_millis(80),
            outage_limit: PATIENCE,
            stagnation_limit: PATIENCE,
            sink_stall_limit: PATIENCE,
            sound_ask_timeout: PATIENCE,
            eof_drain: PATIENCE,
            retry_base: Duration::from_millis(25),
            retry_cap: Duration::from_millis(80),
            playlist_poll: Duration::from_millis(25),
        }
    }

    pub(crate) fn sample_item() -> PlayItem {
        PlayItem { rating_key: "1".into(), key: "/library/metadata/1".into(), duration_ms: 10_000 }
    }

    /// A transport stream packet without content.
    fn null_packet() -> Vec<u8> {
        [&[0x47, 0x1F, 0xFF, 0x10][..], &[0xFF; 184]].concat()
    }

    /// The tone four times, filled up to 1.3 MB: three of these in the queue stop the downloads. The
    /// player gives up after 512 KiB without sound.
    fn big_segment() -> Vec<u8> {
        let padding = null_packet().repeat((325_000 - TONE_48K_TS.len()) / 188);
        [TONE_48K_TS, &padding].concat().repeat(4)
    }

    /// A session without pictures that starts at `offset_ms`.
    fn start_session(
        srv: &TestServer,
        offset_ms: u64,
        timing: WorkerTiming,
        open_sink: impl FnOnce(u32) -> RealTimeSink + Send + 'static,
    ) -> PlaybackSession {
        let cancel = Arc::new(AtomicBool::new(false));
        let plex = make_plex(srv.base_url.clone(), srv.roots.clone(), "tok", Arc::clone(&cancel));
        PlaybackSession::start_with_sink(
            plex,
            sample_item(),
            offset_ms,
            cancel,
            timing,
            None,
            false,
            |_| Ok(None),
            move |rate, _| Ok(open_sink(rate)),
        )
        .unwrap()
    }

    /// A sink that takes sound but never plays it, so that the position stays where the film starts.
    fn frozen_sink(rate: u32) -> RealTimeSink {
        RealTimeSink::with_speed(rate, Arc::default(), Arc::default(), 0)
    }

    /// Lets the film play until its position is no longer the one `asked` for, and returns it.
    fn position_once_playing(session: &PlaybackSession, asked: u64) -> u64 {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let st = session.status();
            assert!(st.error.is_none(), "{:?}", st.error);
            if st.audio_ready {
                session.set_corked(false, false);
            }
            assert!(!st.ended, "the film ended");
            if st.position_ms != asked {
                return st.position_ms;
            }
            assert!(Instant::now() < deadline, "the film never started");
            thread::sleep(Duration::from_millis(2));
        }
    }

    // In these tests the segments are half a second long, so the third one holds 1.2 s and starts at
    // 1 s.

    #[test]
    fn a_film_resumed_in_the_middle_starts_with_the_right_segment_and_time() {
        let srv = spawn_server(ServerOpts {
            segments: vec![TONE_48K_TS.to_vec(); 6],
            ..Default::default()
        });
        let session = start_session(&srv, 1_200, fast_timing(), frozen_sink);

        assert_eq!(position_once_playing(&session, 1_200), 1_000);
        assert_eq!(srv.segments_asked.lock().unwrap()[0], 2);

        drop(session);
        srv.done.store(true, Ordering::Release);
        srv.handle.join().unwrap();
    }

    #[test]
    fn a_jump_continues_with_the_right_segment_and_time() {
        let srv = spawn_server(ServerOpts {
            segments: vec![TONE_48K_TS.to_vec(); 6],
            ..Default::default()
        });
        let session = start_session(&srv, 2_700, fast_timing(), frozen_sink);
        assert_eq!(position_once_playing(&session, 2_700), 2_500);
        assert_eq!(*srv.segments_asked.lock().unwrap(), [5]);

        session.seek(1_200, "sess-2".into());
        assert_eq!(position_once_playing(&session, 1_200), 1_000);
        assert_eq!(srv.segments_asked.lock().unwrap()[1], 2);
        assert_eq!(*srv.starts.lock().unwrap(), [2, 1]);

        drop(session);
        srv.done.store(true, Ordering::Release);
        srv.handle.join().unwrap();
    }

    #[test]
    fn a_jump_before_the_first_sound_continues_with_the_right_time() {
        // The film starts with a segment without sound, and the next one never comes.
        let mut segments = vec![TONE_48K_TS.to_vec(); 6];
        segments[0] = null_packet().repeat(16);
        let srv = spawn_server(ServerOpts {
            segments,
            segment_status: Some((1, 404)),
            ..Default::default()
        });
        let session = start_session(&srv, 0, fast_timing(), frozen_sink);
        let deadline = Instant::now() + PATIENCE;
        while srv.segments_asked.lock().unwrap().len() < 4 {
            assert!(Instant::now() < deadline, "the film never started");
            thread::sleep(Duration::from_millis(2));
        }

        session.seek(1_200, "sess-2".into());
        assert_eq!(position_once_playing(&session, 1_200), 1_000);

        drop(session);
        srv.done.store(true, Ordering::Release);
        srv.handle.join().unwrap();
    }

    #[test]
    fn a_jump_while_the_whole_rest_of_the_film_is_queued_doesnt_end_it() {
        let srv =
            spawn_server(ServerOpts { segments: vec![big_segment(); 4], ..Default::default() });
        let session = start_session(&srv, 0, fast_timing(), frozen_sink);
        // Paused, the player holds the first segment. The queue is full with the other three, so the
        // end of the film isn't marked yet.
        let stop = AtomicBool::new(false);
        let deadline = Instant::now() + PATIENCE;
        while srv.segments_asked.lock().unwrap().len() < 4
            || session.queue.wait_below(FETCH_LOW_WATER_BYTES, Duration::ZERO, &stop)
        {
            assert!(Instant::now() < deadline, "the film never loaded");
            thread::sleep(Duration::from_millis(2));
        }
        thread::sleep(Duration::from_millis(50));

        session.seek(1_200, "sess-2".into());
        assert_eq!(position_once_playing(&session, 1_200), 1_000);

        drop(session);
        srv.done.store(true, Ordering::Release);
        srv.handle.join().unwrap();
    }

    #[test]
    fn a_segment_that_is_always_missing_ends_the_film_within_the_outage_budget() {
        // While paused also when a new session starts with that very segment.
        for (offset_ms, user_paused) in [(0, false), (0, true), (1_000, true)] {
            let srv = spawn_server(ServerOpts {
                segments: vec![TONE_48K_TS.to_vec(); 3],
                segment_status: Some((2, 404)),
                ..Default::default()
            });
            let timing = WorkerTiming {
                outage_limit: Duration::from_millis(800),
                retry_base: Duration::from_millis(5),
                retry_cap: Duration::from_millis(400),
                ..fast_timing()
            };
            let session = start_session(&srv, offset_ms, timing, frozen_sink);
            session.set_user_paused(user_paused);

            let deadline = Instant::now() + PATIENCE;
            while Instant::now() < deadline && session.status().error.is_none() {
                thread::sleep(Duration::from_millis(15));
            }
            let error = session.status().error;
            assert!(
                matches!(error, Some(SessionError::Fatal(PlaybackError::Connection, _))),
                "{error:?}"
            );
            // The waits double from 5 ms on, so 800 ms are over after 9 tries.
            let asked = srv.segments_asked.lock().unwrap().clone();
            let tries = asked.iter().filter(|&&n| n == 2).count();
            assert!((2..=9).contains(&tries), "{asked:?}");

            drop(session);
            srv.done.store(true, Ordering::Release);
            srv.handle.join().unwrap();
        }
    }

    #[test]
    fn real_aac_matches_reference_pcm_after_retry_and_pause_resume() {
        let expected = reference_pcm(TONE_48K_TS);
        let srv = spawn_server(ServerOpts {
            segments: vec![TONE_48K_TS.to_vec()],
            fail_segment_hits: 2,
            ..Default::default()
        });
        let cancel = Arc::new(AtomicBool::new(false));
        let plex = make_plex(srv.base_url.clone(), srv.roots.clone(), "tok", Arc::clone(&cancel));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let rec_bg = Arc::clone(&recorded);
        let fail = Arc::new(AtomicBool::new(false));

        let session = PlaybackSession::start_with_sink(
            plex,
            sample_item(),
            0,
            cancel,
            fast_timing(),
            None,
            false,
            |_| Ok(None),
            move |rate, _| {
                assert_eq!(rate, 48_000);
                Ok(RealTimeSink::new(rate, rec_bg, fail))
            },
        )
        .unwrap();

        let mut uncorked = false;
        let mut paused_once = false;
        let deadline = Instant::now() + PATIENCE;
        while Instant::now() < deadline {
            let st = session.status();
            assert!(st.error.is_none(), "unexpected error: {:?}", st.error);
            if st.audio_ready && !uncorked {
                uncorked = true;
                session.set_corked(false, false);
            }
            if !paused_once && recorded.lock().unwrap().len() > expected.len() / 3 {
                paused_once = true;
                session.set_corked(true, true);
                thread::sleep(Duration::from_millis(120));
                session.set_corked(false, false);
            }
            if st.ended {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        assert!(session.status().ended);
        assert!(paused_once);
        assert_eq!(*recorded.lock().unwrap(), expected);
        assert_eq!(srv.playlist_hits.load(Ordering::Relaxed), 1);

        session.stop_and_join(Instant::now() + Duration::from_secs(2));
        assert!(srv.stops.load(Ordering::Relaxed) >= 1);
        srv.done.store(true, Ordering::Release);
        srv.handle.join().unwrap();
    }

    #[test]
    fn repeated_404_playlist_is_rate_limited_and_fails_within_outage_budget() {
        let srv = spawn_server(ServerOpts { always_404_playlist: true, ..Default::default() });
        let cancel = Arc::new(AtomicBool::new(false));
        let plex = make_plex(srv.base_url.clone(), srv.roots.clone(), "tok", Arc::clone(&cancel));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let fail = Arc::new(AtomicBool::new(false));

        let session = PlaybackSession::start_with_sink(
            plex,
            sample_item(),
            0,
            cancel,
            WorkerTiming { outage_limit: Duration::from_millis(400), ..fast_timing() },
            None,
            false,
            |_| Ok(None),
            move |rate, _| Ok(RealTimeSink::new(rate, recorded, fail)),
        )
        .unwrap();

        let deadline = Instant::now() + PATIENCE;
        while Instant::now() < deadline && session.status().error.is_none() {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(matches!(session.status().error, Some(SessionError::Fatal(_, _))));
        assert!(
            srv.playlist_hits.load(Ordering::Relaxed) < 20,
            "404 restart must be rate-limited, not a tight loop"
        );
        session.stop_and_join(Instant::now() + Duration::from_secs(2));
        srv.done.store(true, Ordering::Release);
        srv.handle.join().unwrap();
    }

    #[test]
    fn large_over_1mib_segments_during_pause_still_send_pings_and_stay_under_15mib() {
        let srv =
            spawn_server(ServerOpts { segments: vec![big_segment(); 6], ..Default::default() });
        let cancel = Arc::new(AtomicBool::new(false));
        let plex = make_plex(srv.base_url.clone(), srv.roots.clone(), "tok", Arc::clone(&cancel));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let fail = Arc::new(AtomicBool::new(false));

        let session = PlaybackSession::start_with_sink(
            plex,
            sample_item(),
            0,
            cancel,
            fast_timing(),
            None,
            false,
            |_| Ok(None),
            move |rate, _| Ok(RealTimeSink::new(rate, recorded, fail)),
        )
        .unwrap();

        let deadline = Instant::now() + PATIENCE;
        while Instant::now() < deadline {
            if session.status().audio_ready {
                session.set_corked(true, true);
                if srv.pings.load(Ordering::Relaxed) >= 3 {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(srv.pings.load(Ordering::Relaxed) >= 3);
        assert!(session.peak_queue_bytes() <= 7 * 1024 * 1024);
        session.stop_and_join(Instant::now() + Duration::from_secs(2));
        srv.done.store(true, Ordering::Release);
        srv.handle.join().unwrap();
    }

    #[test]
    fn opens_sink_at_44100_hz_and_stops_within_3s_on_hanging_server() {
        let srv = spawn_server(ServerOpts {
            segments: vec![TONE_44K1_TS.to_vec()],
            hang_on_stop: true,
            ..Default::default()
        });
        let cancel = Arc::new(AtomicBool::new(false));
        let plex = make_plex(srv.base_url.clone(), srv.roots.clone(), "tok", Arc::clone(&cancel));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let fail = Arc::new(AtomicBool::new(false));
        let seen_rate = Arc::new(AtomicUsize::new(0));
        let sr_bg = Arc::clone(&seen_rate);

        let session = PlaybackSession::start_with_sink(
            plex,
            sample_item(),
            0,
            cancel,
            fast_timing(),
            None,
            false,
            |_| Ok(None),
            move |rate, _| {
                sr_bg.store(rate as usize, Ordering::Relaxed);
                Ok(RealTimeSink::new(rate, recorded, fail))
            },
        )
        .unwrap();

        let deadline = Instant::now() + PATIENCE;
        while Instant::now() < deadline && !session.status().audio_ready {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(seen_rate.load(Ordering::Relaxed), 44_100);
        let t0 = Instant::now();
        session.stop_and_join(Instant::now() + Duration::from_millis(2500));
        assert!(t0.elapsed() < Duration::from_secs(3));
        srv.done.store(true, Ordering::Release);
        srv.handle.join().unwrap();
    }
}
