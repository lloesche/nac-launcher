//! Media player core for Drive-in: unified [`Player`] controller owning the state machine,
//! active [`playback::PlaybackSession`], one derived picture, A/V sync pacing, and
//! background-stopping sessions.

pub mod av_sync;
#[cfg(feature = "test-decoder")]
pub mod pattern;
pub mod playback;
mod queue;
pub mod state;
pub mod stream;
mod stream_worker;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use nac_app::SoundNotice;
use nac_draw::Nv12Frame;
use nac_http::{Client, Config};
use nac_video::decoder::VideoDecoder;

use av_sync::SyncDecision;
use playback::{AudioSink, PlaybackSession, StoppingSession, TokenRefresher, WorkerTiming};
use state::{
    PlayerEffect, PlayerEvent, PlayerMachine, PlayerState, SafetyGate, SessionError, SessionStatus,
};
use stream::{PlayItem, PlexStream, PlexTarget};

static NEXT_PLEX_SESSION: AtomicU64 = AtomicU64::new(1);
/// Process-wide monotonically increasing video frame ID counter owned by `Player` so no decoder
/// can ever reuse an ID still cached by the GPU renderer.
static NEXT_VIDEO_FRAME_ID: AtomicU64 = AtomicU64::new(1);

fn unique_plex_session_id() -> String {
    let n = NEXT_PLEX_SESSION.fetch_add(1, Ordering::Relaxed);
    format!("drivein-{}-{n}", std::process::id())
}

/// Sink builder used by [`Player`] so production opens [`nac_video::audio::PulseOutput`] and
/// tests can inject a real-time draining sink.
pub type SinkFactory = Arc<
    dyn Fn(u32, &AtomicBool) -> Result<Box<dyn AudioSink>, nac_video::audio::AudioError>
        + Send
        + Sync,
>;

/// Video decoder builder used by [`Player`].
pub type DecoderFactory = Arc<dyn Fn() -> Option<Box<dyn VideoDecoder>> + Send + Sync>;

impl AudioSink for Box<dyn AudioSink> {
    fn cork(&mut self, paused: bool) -> Result<(), nac_video::audio::AudioError> {
        (**self).cork(paused)
    }
    fn flush(&mut self) -> Result<(), nac_video::audio::AudioError> {
        (**self).flush()
    }
    fn writable_bytes(&self) -> Result<usize, nac_video::audio::AudioError> {
        (**self).writable_bytes()
    }
    fn write_pcm(
        &mut self,
        samples: &[i16],
        pts_us: Option<u64>,
    ) -> Result<(), nac_video::audio::AudioError> {
        (**self).write_pcm(samples, pts_us)
    }
    fn clock_sample(&self) -> Option<nac_video::audio::AudioClockSample> {
        (**self).clock_sample()
    }
}

/// One controller owning the state machine, active session, one derived picture, and stopping
/// sessions.
pub struct Player {
    machine: PlayerMachine,
    current: Option<PlaybackSession>,
    stopping: Vec<StoppingSession>,
    http_config: Config,
    timing: WorkerTiming,
    sink_factory: SinkFactory,
    decoder_factory: DecoderFactory,
    target: Option<PlexTarget>,
    item: Option<PlayItem>,
    refresh_token: Option<TokenRefresher>,
    /// Single retained picture; what is actually shown is derived on every step from
    /// `(state, gate.safe, picture_visible)`.
    current_frame: Option<Nv12Frame>,
    displayed_pts_us: Option<u64>,
    picture_visible: bool,
    pending_sound_request: Option<bool>,
    back_to_link: bool,
}

impl Player {
    /// Creates a production player using PulseAudio (`PulseOutput`) and default timings.
    pub fn new(http_config: Config) -> Self {
        let sink_factory: SinkFactory = Arc::new(|rate, stop| {
            nac_video::audio::PulseOutput::open(rate, stop)
                .map(|s| Box::new(s) as Box<dyn AudioSink>)
        });
        let decoder_factory: DecoderFactory = Arc::new(|| {
            #[cfg(feature = "test-decoder")]
            {
                Some(Box::new(pattern::PatternDecoder::new()) as Box<dyn VideoDecoder>)
            }
            #[cfg(not(feature = "test-decoder"))]
            {
                None
            }
        });
        Self::with_factories(http_config, WorkerTiming::default(), sink_factory, decoder_factory)
    }

    pub fn with_factories(
        http_config: Config,
        timing: WorkerTiming,
        sink_factory: SinkFactory,
        decoder_factory: DecoderFactory,
    ) -> Self {
        Self {
            machine: PlayerMachine::new(),
            current: None,
            stopping: Vec::new(),
            http_config,
            timing,
            sink_factory,
            decoder_factory,
            target: None,
            item: None,
            refresh_token: None,
            current_frame: None,
            displayed_pts_us: None,
            picture_visible: false,
            pending_sound_request: None,
            back_to_link: false,
        }
    }

    pub fn state(&self) -> &PlayerState {
        self.machine.state()
    }

    pub fn position_ms(&self) -> u64 {
        self.machine.position_ms()
    }

    /// Derived picture to present right now:
    /// unsafe gate -> `None`; not visible -> `None`; `Idle` -> `None`; else `current_frame`.
    pub fn current_video_frame(&self) -> Option<&Nv12Frame> {
        if !self.machine.gate().safe
            || !self.picture_visible
            || matches!(self.machine.state(), PlayerState::Idle)
        {
            return None;
        }
        self.current_frame.as_ref()
    }

    pub fn displayed_pts_us(&self) -> Option<u64> {
        self.current_video_frame().and(self.displayed_pts_us)
    }

    pub fn clock_sample(&self) -> Option<nac_video::audio::AudioClockSample> {
        self.current.as_ref().and_then(PlaybackSession::clock_sample)
    }

    pub fn audio_clock_us(&self) -> Option<u64> {
        let running = matches!(self.machine.state(), PlayerState::Active(a) if a.runs());
        self.clock_sample().map(|s| s.extrapolated_us(Instant::now(), running))
    }

    pub fn take_sound_request(&mut self) -> Option<bool> {
        self.pending_sound_request.take()
    }

    pub fn take_back_to_link(&mut self) -> bool {
        std::mem::take(&mut self.back_to_link)
    }

    pub fn start(
        &mut self,
        target: PlexTarget,
        item: PlayItem,
        offset_ms: u64,
        refresh_token: Option<TokenRefresher>,
    ) {
        let key = item.key.clone();
        self.target = Some(target);
        self.item = Some(item);
        self.refresh_token = refresh_token;
        let fx = self.machine.handle(PlayerEvent::Start { item_key: key, offset_ms });
        self.apply_effects(fx, Instant::now() + Duration::from_millis(2500));
        self.sync_decode_video();
    }

    pub fn seek(&mut self, offset_ms: u64) {
        let clamped = match self.item.as_ref() {
            Some(item) if item.duration_ms > 0 => {
                offset_ms.min(item.duration_ms.saturating_sub(1000))
            }
            _ => offset_ms,
        };
        let fx = self.machine.handle(PlayerEvent::Seek { offset_ms: clamped });
        self.apply_effects(fx, Instant::now() + Duration::from_millis(2500));
        self.sync_decode_video();
    }

    pub fn pause(&mut self) {
        let fx = self.machine.handle(PlayerEvent::UserPause);
        self.apply_effects(fx, Instant::now() + Duration::from_millis(2500));
    }

    pub fn resume(&mut self) {
        let ev = match self.machine.state() {
            PlayerState::Active(_) => PlayerEvent::UserResume,
            PlayerState::Stopped { .. } => PlayerEvent::Resume,
            PlayerState::Idle => return,
        };
        let fx = self.machine.handle(ev);
        self.apply_effects(fx, Instant::now() + Duration::from_millis(2500));
        self.sync_decode_video();
    }

    pub fn stop(&mut self) {
        let fx = self.machine.handle(PlayerEvent::UserStop);
        self.apply_effects(fx, Instant::now() + Duration::from_millis(2500));
        self.sync_decode_video();
    }

    pub fn on_sound(&mut self, notice: SoundNotice) {
        let fx = self.machine.handle(PlayerEvent::Sound(notice));
        self.apply_effects(fx, Instant::now() + Duration::from_millis(2500));
        self.sync_decode_video();
    }

    pub fn on_safety(&mut self, gate: SafetyGate) {
        let fx = self.machine.handle(PlayerEvent::Safety(gate));
        self.apply_effects(fx, Instant::now() + Duration::from_millis(2500));
        self.sync_decode_video();
    }

    /// Single visibility input (`Window::Open` = `true`, `Covered` / `Closed` = `false`).
    /// Decoding depends ONLY on visibility (and safety + Active), NOT on `runs()`.
    /// On uncovering while the film is actively running, drops any pre-cover picture so an old
    /// frame is never shown while waiting for the next keyframe.
    pub fn on_picture_visible(&mut self, visible: bool) {
        let uncovered = !self.picture_visible && visible;
        self.picture_visible = visible;
        if uncovered && matches!(self.machine.state(), PlayerState::Active(a) if a.runs()) {
            self.current_frame = None;
            self.displayed_pts_us = None;
        }
        self.sync_decode_video();
    }

    /// Polls the active session's [`SessionStatus`], syncs `user_paused` and `decode_video`,
    /// paces decoded video frames against the audio clock, and reaps finished background stops.
    pub fn step(&mut self) {
        self.stopping.retain_mut(|st| !st.poll_reap());
        let user_paused = matches!(self.machine.state(), PlayerState::Active(a) if a.user_paused);
        if let Some(s) = self.current.as_ref() {
            s.set_user_paused(user_paused);
        }
        if let Some(status) = self.current.as_ref().map(PlaybackSession::status) {
            let fx = self.machine.handle(PlayerEvent::Session(status));
            self.apply_effects(fx, Instant::now() + Duration::from_millis(2500));
        }
        self.sync_decode_video();
        self.pace_video_frame();
    }

    pub fn shutdown(&mut self, deadline: Instant) {
        let fx = self.machine.handle(PlayerEvent::AppStopping);
        self.apply_effects(fx, deadline);
        if let Some(s) = self.current.take() {
            self.stopping.push(s.begin_stop(deadline));
        }
        for st in self.stopping.drain(..) {
            st.join_until(deadline);
        }
    }

    fn want_decode_video(&self) -> bool {
        matches!(self.machine.state(), PlayerState::Active(_))
            && self.picture_visible
            && self.machine.gate().safe
    }

    fn sync_decode_video(&self) {
        let want = self.want_decode_video();
        if let Some(s) = self.current.as_ref() {
            s.set_decode_video(want);
        }
    }

    fn pace_video_frame(&mut self) {
        if !self.picture_visible || !self.machine.gate().safe {
            return;
        }
        let Some(session) = self.current.as_ref() else {
            return;
        };
        let running = matches!(self.machine.state(), PlayerState::Active(a) if a.runs());
        let audio_us = session.clock_sample().map(|c| c.extrapolated_us(Instant::now(), running));

        while let Some((vpts, qlen)) = session.peek_frame_meta() {
            let decision =
                if running { av_sync::decide(vpts, audio_us, qlen) } else { SyncDecision::Show };
            match decision {
                SyncDecision::Wait => break,
                SyncDecision::Drop => {
                    let _ = session.pop_frame();
                }
                SyncDecision::Show => {
                    if let Some(mut decoded) = session.pop_frame() {
                        decoded.frame.id = NEXT_VIDEO_FRAME_ID.fetch_add(1, Ordering::Relaxed);
                        self.displayed_pts_us = decoded.pts_us;
                        self.current_frame = Some(decoded.frame);
                    }
                    break;
                }
            }
        }
    }

    fn apply_effects(&mut self, effects: Vec<PlayerEffect>, stop_deadline: Instant) {
        for fx in effects {
            match fx {
                PlayerEffect::DropPicture => {
                    self.current_frame = None;
                    self.displayed_pts_us = None;
                }
                PlayerEffect::SoundOn => self.pending_sound_request = Some(true),
                PlayerEffect::SoundOff => self.pending_sound_request = Some(false),
                PlayerEffect::CorkAudio(paused) => {
                    let user_paused = matches!(
                        self.machine.state(),
                        PlayerState::Active(a) if a.user_paused
                    );
                    if let Some(s) = self.current.as_ref() {
                        s.set_corked(paused, user_paused);
                    }
                }
                PlayerEffect::SpawnSession { offset_ms } => {
                    if let (Some(target), Some(item)) = (self.target.clone(), self.item.clone()) {
                        let start_res = Client::new(self.http_config.clone())
                            .map_err(|e| format!("HTTP client init failed: {e}"))
                            .and_then(|client| {
                                let req_cancel = Arc::new(AtomicBool::new(false));
                                let plex = PlexStream::new(
                                    client,
                                    target,
                                    unique_plex_session_id(),
                                    Arc::clone(&req_cancel),
                                );
                                let factory = Arc::clone(&self.sink_factory);
                                let decoder = (self.decoder_factory)();
                                let initial_decode_video = self.want_decode_video();
                                PlaybackSession::start_with_sink(
                                    plex,
                                    item,
                                    offset_ms,
                                    req_cancel,
                                    self.timing,
                                    self.refresh_token.clone(),
                                    initial_decode_video,
                                    decoder,
                                    move |rate, stop| factory(rate, stop),
                                )
                            });
                        match start_res {
                            Ok(session) => self.current = Some(session),
                            Err(msg) => {
                                let fx2 =
                                    self.machine.handle(PlayerEvent::Session(SessionStatus {
                                        error: Some(SessionError::Fatal(msg)),
                                        ..Default::default()
                                    }));
                                self.apply_effects(fx2, stop_deadline);
                            }
                        }
                    }
                }
                PlayerEffect::SeekSession { offset_ms } => {
                    if let Some(s) = self.current.as_ref() {
                        s.seek(offset_ms, unique_plex_session_id());
                    }
                }
                PlayerEffect::StopSession => {
                    if let Some(s) = self.current.take() {
                        self.stopping.push(s.begin_stop(stop_deadline));
                    }
                }
                PlayerEffect::BackToLink => self.back_to_link = true,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use std::thread;

    use nac_draw::Nv12ColorSpace;
    use nac_video::decoder::{DecodedFrame, DecoderError};

    use super::playback::tests::{
        RealTimeSink, ServerOpts, TONE_48K_TS, fast_timing, sample_item, spawn_server,
    };
    use super::*;

    /// Builds a synthetic MPEG-TS containing BOTH real 48 kHz AAC (`TONE_48K_TS`) AND sequential
    /// H.264 access units (1 keyframe + P-frames every 40 ms) tagged with a 4-byte sequence ID so
    /// [`StrictCheckingDecoder`] fails immediately if any picture is dropped or out of order.
    fn make_av_ts(num_video_frames: u32) -> Vec<u8> {
        let mut out = Vec::new();
        // PAT (PID 0x0000) -> PMT 0x0100
        let pat: [u8; 17] = [
            0x00, 0x00, 0xB0, 0x0D, 0x00, 0x01, 0xC1, 0x00, 0x00, 0x00, 0x01, 0xE1, 0x00, 0, 0, 0,
            0,
        ];
        // PMT (PID 0x0100): H.264 on 0x0101, AAC on 0x0102
        let pmt: [u8; 27] = [
            0x00, 0x02, 0xB0, 0x17, 0x00, 0x01, 0xC1, 0x00, 0x00, 0xE1, 0x01, 0xF0, 0x00, 0x1B,
            0xE1, 0x01, 0xF0, 0x00, 0x0F, 0xE1, 0x02, 0xF0, 0x00, 0, 0, 0, 0,
        ];
        out.extend_from_slice(&ts_pkt(0x0000, true, &pat));
        out.extend_from_slice(&ts_pkt(0x0100, true, &pmt));

        // Extract raw AAC PES payloads from TONE_48K_TS so audio is 100% real AAC.
        let mut src_demux = nac_video::demux::TsDemuxer::new();
        let mut src_pkts = Vec::new();
        src_demux.push(TONE_48K_TS, &mut src_pkts);
        src_demux.finish(&mut src_pkts);
        let aac_pkts: Vec<_> = src_pkts
            .into_iter()
            .filter(|p| p.kind == nac_video::demux::StreamKind::AudioAac)
            .collect();

        // Interleave video frames (40 ms apart starting at 1.4 s to match TONE_48K_TS) and AAC.
        let mut aac_idx = 0usize;
        for seq in 0..num_video_frames {
            let pts_90k = 126_000 + (seq as u64) * 3_600; // 1.4 s + seq * 40 ms
            let mut vpes = vec![0x00, 0x00, 0x01, 0xE0, 0x00, 0x00, 0x80, 0x80, 0x05];
            vpes.extend_from_slice(&encode_pts(pts_90k));
            let nal = if seq % 12 == 0 { 0x65 } else { 0x41 }; // IDR every 12 frames (480 ms)
            vpes.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, nal]);
            vpes.extend_from_slice(&seq.to_be_bytes());
            out.extend_from_slice(&ts_pkt(0x0101, true, &vpes));

            if aac_idx < aac_pkts.len() {
                let ap = &aac_pkts[aac_idx];
                aac_idx += 1;
                let apts = ap.pts_us.unwrap_or(1_400_000) * 90 / 1000;
                let mut apes = vec![0x00, 0x00, 0x01, 0xC0, 0x00, 0x00, 0x80, 0x80, 0x05];
                apes.extend_from_slice(&encode_pts(apts));
                apes.extend_from_slice(&ap.data);
                for (ci, chunk) in apes.chunks(184).enumerate() {
                    out.extend_from_slice(&ts_pkt(0x0102, ci == 0, chunk));
                }
            }
        }
        // Append any remaining AAC packets.
        while aac_idx < aac_pkts.len() {
            let ap = &aac_pkts[aac_idx];
            aac_idx += 1;
            let apts = ap.pts_us.unwrap_or(1_400_000) * 90 / 1000;
            let mut apes = vec![0x00, 0x00, 0x01, 0xC0, 0x00, 0x00, 0x80, 0x80, 0x05];
            apes.extend_from_slice(&encode_pts(apts));
            apes.extend_from_slice(&ap.data);
            for (ci, chunk) in apes.chunks(184).enumerate() {
                out.extend_from_slice(&ts_pkt(0x0102, ci == 0, chunk));
            }
        }
        out
    }

    fn ts_pkt(pid: u16, pusi: bool, payload: &[u8]) -> [u8; 188] {
        let mut pkt = [0xFFu8; 188];
        pkt[0] = 0x47;
        pkt[1] = (if pusi { 0x40 } else { 0 }) | ((pid >> 8) as u8 & 0x1F);
        pkt[2] = (pid & 0xFF) as u8;
        let max_pay = 184;
        if payload.len() >= max_pay {
            pkt[3] = 0x10;
            pkt[4..].copy_from_slice(&payload[..max_pay]);
        } else {
            let pad = max_pay - payload.len();
            pkt[3] = 0x30;
            if pad == 1 {
                pkt[4] = 0;
                pkt[5..5 + payload.len()].copy_from_slice(payload);
            } else {
                pkt[4] = (pad - 1) as u8;
                pkt[5] = 0;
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

    /// Strict test decoder that verifies EVERY non-keyframe picture arrives in exact sequential
    /// order (fails on any gap!), simulates decode cost, and counts decoded pictures.
    struct StrictCheckingDecoder {
        expected_seq: Option<u32>,
        decoded_count: Arc<AtomicUsize>,
        decode_delay: Duration,
    }

    impl VideoDecoder for StrictCheckingDecoder {
        fn decode(
            &mut self,
            au: &[u8],
            pts_us: Option<u64>,
            is_keyframe: bool,
        ) -> Result<Vec<DecodedFrame>, DecoderError> {
            if au.len() < 9 {
                return Ok(Vec::new());
            }
            let seq = u32::from_be_bytes(au[5..9].try_into().unwrap());
            if let Some(exp) = self.expected_seq {
                if !is_keyframe && seq != exp {
                    return Err(DecoderError::Decode(format!(
                        "missing/out-of-order video frame: expected seq {exp}, got {seq}"
                    )));
                }
            } else if !is_keyframe {
                return Ok(Vec::new());
            }
            self.expected_seq = Some(seq + 1);
            if !self.decode_delay.is_zero() {
                thread::sleep(self.decode_delay);
            }
            let id = self.decoded_count.fetch_add(1, Ordering::Relaxed) as u64 + 1;
            let frame = Nv12Frame {
                id,
                y: Arc::from(vec![16u8; 16 * 16]),
                uv: Arc::from(vec![128u8; 16 * 8]),
                stride: 16,
                coded_height: 16,
                crop: (0, 0, 16, 16),
                dest: (0, 0, 16, 16),
                color_space: Nv12ColorSpace::Bt709,
            };
            Ok(vec![DecodedFrame { pts_us, frame }])
        }

        fn reset(&mut self) {
            self.expected_seq = None;
        }
    }

    #[test]
    fn strict_decoder_receives_every_frame_in_order_within_100ms_sync_and_blanks_real_picture() {
        let av_ts = make_av_ts(12); // 12 video frames @ 25 fps (480 ms) + real 500 ms AAC
        let srv = spawn_server(ServerOpts { segments: vec![av_ts], ..Default::default() });
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let fail = Arc::new(AtomicBool::new(false));
        let decoded_count = Arc::new(AtomicUsize::new(0));
        let dc_bg = Arc::clone(&decoded_count);

        let sink_factory: SinkFactory = Arc::new(move |rate, _| {
            // Real 1x audio clock speed so A/V sync delta is measured accurately in real time!
            Ok(Box::new(RealTimeSink::with_speed(
                rate,
                Arc::clone(&recorded),
                Arc::clone(&fail),
                1,
            )))
        });
        let dec_factory: DecoderFactory = Arc::new(move || {
            Some(Box::new(StrictCheckingDecoder {
                expected_seq: None,
                decoded_count: Arc::clone(&dc_bg),
                decode_delay: Duration::from_millis(2),
            }))
        });

        let mut timing = fast_timing();
        timing.eof_drain = Duration::from_millis(350);
        let mut player = Player::with_factories(
            Config::default().with_root_store(srv.roots.clone()),
            timing,
            sink_factory,
            dec_factory,
        );
        player.on_safety(SafetyGate { safe: true, reason: None });
        player.on_picture_visible(true);
        player.start(
            PlexTarget {
                base_url: srv.base_url.clone(),
                token: "tok".into(),
                client_id: "cid".into(),
            },
            sample_item(),
            0,
            None,
        );

        let mut shown_frames = 0usize;
        let mut last_id = None;
        let mut max_sync_delta_ms = 0i64;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            player.step();
            if let Some(true) = player.take_sound_request() {
                player.on_sound(SoundNotice::Playing);
            }
            if let Some(f) = player.current_video_frame()
                && last_id != Some(f.id)
            {
                last_id = Some(f.id);
                shown_frames += 1;
                if let (Some(v), Some(a)) = (player.displayed_pts_us(), player.audio_clock_us()) {
                    let delta = ((v as i64) - (a as i64)).abs() / 1000;
                    max_sync_delta_ms = max_sync_delta_ms.max(delta);
                }
            }
            if matches!(player.state(), PlayerState::Idle) {
                break;
            }
            if let PlayerState::Stopped { error: Some(e) } = player.state() {
                panic!("strict decoder or playback failed: {e}");
            }
            thread::sleep(Duration::from_millis(5));
        }

        assert_eq!(
            decoded_count.load(Ordering::Relaxed),
            12,
            "EVERY compressed video frame must reach decoder"
        );
        assert!(shown_frames >= 8, "expected >= 8 distinct pictures shown, got {shown_frames}");
        assert!(
            max_sync_delta_ms <= 100,
            "A/V sync delta {max_sync_delta_ms} ms exceeded 100 ms limit"
        );
        assert!(matches!(player.state(), PlayerState::Idle));

        player.shutdown(Instant::now() + Duration::from_secs(2));
        srv.done.store(true, Ordering::Release);
        srv.handle.join().unwrap();
    }

    #[test]
    fn radio_cover_then_lost_keeps_still_and_brake_blanks_real_picture() {
        let av_ts = make_av_ts(12);
        let srv = spawn_server(ServerOpts { segments: vec![av_ts; 4], ..Default::default() });
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let fail = Arc::new(AtomicBool::new(false));
        let decoded_count = Arc::new(AtomicUsize::new(0));
        let dc_bg = Arc::clone(&decoded_count);

        let sink_factory: SinkFactory = Arc::new(move |rate, _| {
            Ok(Box::new(RealTimeSink::with_speed(
                rate,
                Arc::clone(&recorded),
                Arc::clone(&fail),
                1,
            )))
        });
        let dec_factory: DecoderFactory = Arc::new(move || {
            Some(Box::new(StrictCheckingDecoder {
                expected_seq: None,
                decoded_count: Arc::clone(&dc_bg),
                decode_delay: Duration::ZERO,
            }))
        });

        let mut timing = fast_timing();
        timing.eof_drain = Duration::from_millis(350);
        let mut player = Player::with_factories(
            Config::default().with_root_store(srv.roots.clone()),
            timing,
            sink_factory,
            dec_factory,
        );
        player.on_safety(SafetyGate { safe: true, reason: None });
        player.on_picture_visible(true);
        player.start(
            PlexTarget {
                base_url: srv.base_url.clone(),
                token: "tok".into(),
                client_id: "cid".into(),
            },
            sample_item(),
            0,
            None,
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && player.current_video_frame().is_none() {
            player.step();
            if let Some(true) = player.take_sound_request() {
                player.on_sound(SoundNotice::Playing);
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(player.current_video_frame().is_some(), "must have a REAL picture before testing!");

        // Usual radio case: radio page covers the film FIRST, then SOUND LOST arrives.
        player.on_picture_visible(false);
        assert!(player.current_video_frame().is_none(), "hidden while covered");
        player.on_sound(SoundNotice::Lost);
        // User returns to Drive-in: still picture MUST return behind Resume!
        player.on_picture_visible(true);
        assert!(
            player.current_video_frame().is_some(),
            "still must return after radio cover + LOST"
        );

        // Brake release blanks the REAL picture immediately (0 ms).
        player.on_safety(SafetyGate { safe: false, reason: Some("parking brake released") });
        assert!(player.current_video_frame().is_none(), "brake release must blank immediately");

        player.shutdown(Instant::now() + Duration::from_secs(2));
        srv.done.store(true, Ordering::Release);
        srv.handle.join().unwrap();
    }

    /// Builds an A/V MPEG-TS segment with `video_frames` H.264 AUs (IDR every `gop` frames,
    /// each AU `au_bytes` bytes with a 4-byte sequence tag) interleaved with real 48 kHz AAC.
    fn make_av_ts_with_opts(
        video_frames: usize,
        gop: usize,
        au_bytes: usize,
        pts_offset_us: u64,
    ) -> Vec<u8> {
        let mut aac_demux = nac_video::demux::TsDemuxer::new();
        let mut aac_pkts = Vec::new();
        aac_demux.push(TONE_48K_TS, &mut aac_pkts);
        aac_demux.finish(&mut aac_pkts);

        let mut out = Vec::new();
        out.extend_from_slice(&ts_pkt(
            0x0000,
            true,
            &[
                0x00, 0x00, 0xB0, 0x0D, 0x00, 0x01, 0xC1, 0x00, 0x00, 0x00, 0x01, 0xF0, 0x00, 0, 0,
                0, 0,
            ],
        ));
        out.extend_from_slice(&ts_pkt(
            0x1000,
            true,
            &[
                0x00, 0x02, 0xB0, 0x17, 0x00, 0x01, 0xC1, 0x00, 0x00, 0xE1, 0x01, 0xF0, 0x00, 0x1B,
                0xE1, 0x01, 0xF0, 0x00, 0x0F, 0xE1, 0x02, 0xF0, 0x00, 0, 0, 0, 0,
            ],
        ));

        let mut aac_idx = 0usize;
        let payload_len = au_bytes.max(10);
        for f in 0..video_frames {
            let vpts_us = pts_offset_us + 1_400_000 + (f as u64) * 40_000;
            let vpts = vpts_us * 90 / 1000;
            let is_idr = f % gop.max(1) == 0;
            let nal_hdr = if is_idr { 0x65u8 } else { 0x41u8 };
            let mut au = vec![0xAAu8; payload_len];
            au[0..5].copy_from_slice(&[0x00, 0x00, 0x00, 0x01, nal_hdr]);
            au[5..9].copy_from_slice(&(f as u32).to_be_bytes());
            let mut pes = vec![0x00, 0x00, 0x01, 0xE0, 0x00, 0x00, 0x80, 0x80, 0x05];
            pes.extend_from_slice(&encode_pts(vpts));
            pes.extend_from_slice(&au);
            for (ci, chunk) in pes.chunks(184).enumerate() {
                out.extend_from_slice(&ts_pkt(0x0101, ci == 0, chunk));
            }
            while aac_idx < aac_pkts.len() {
                let ap = &aac_pkts[aac_idx];
                let apts_us = pts_offset_us + ap.pts_us.unwrap_or(1_400_000);
                if apts_us <= vpts_us {
                    aac_idx += 1;
                    let apts = apts_us * 90 / 1000;
                    let mut apes = vec![0x00, 0x00, 0x01, 0xC0, 0x00, 0x00, 0x80, 0x80, 0x05];
                    apes.extend_from_slice(&encode_pts(apts));
                    apes.extend_from_slice(&ap.data);
                    for (ci, chunk) in apes.chunks(184).enumerate() {
                        out.extend_from_slice(&ts_pkt(0x0102, ci == 0, chunk));
                    }
                } else {
                    break;
                }
            }
        }
        while aac_idx < aac_pkts.len() {
            let ap = &aac_pkts[aac_idx];
            aac_idx += 1;
            let apts = (pts_offset_us + ap.pts_us.unwrap_or(1_400_000)) * 90 / 1000;
            let mut apes = vec![0x00, 0x00, 0x01, 0xC0, 0x00, 0x00, 0x80, 0x80, 0x05];
            apes.extend_from_slice(&encode_pts(apts));
            apes.extend_from_slice(&ap.data);
            for (ci, chunk) in apes.chunks(184).enumerate() {
                out.extend_from_slice(&ts_pkt(0x0102, ci == 0, chunk));
            }
        }
        out
    }

    #[test]
    fn slow_60ms_decoder_keeps_audio_gapless_and_advances_picture_at_lower_rate() {
        // 3 segments × 0.5 s = 1.5 s of A/V with IDR every 12 frames (0.48 s), decoded at 60 ms/pic.
        let segs: Vec<Vec<u8>> =
            (0..3).map(|i| make_av_ts_with_opts(12, 12, 64, (i as u64) * 500_000)).collect();
        let srv = spawn_server(ServerOpts { segments: segs, ..Default::default() });
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let fail = Arc::new(AtomicBool::new(false));
        let underruns = Arc::new(AtomicUsize::new(0));
        let ur_bg = Arc::clone(&underruns);
        let decoded_count = Arc::new(AtomicUsize::new(0));
        let dc_bg = Arc::clone(&decoded_count);

        let sink_factory: SinkFactory = Arc::new(move |rate, _| {
            Ok(Box::new(RealTimeSink::with_speed_and_underruns(
                rate,
                Arc::clone(&recorded),
                Arc::clone(&fail),
                1,
                Arc::clone(&ur_bg),
            )))
        });
        let dec_factory: DecoderFactory = Arc::new(move || {
            Some(Box::new(StrictCheckingDecoder {
                expected_seq: None,
                decoded_count: Arc::clone(&dc_bg),
                decode_delay: Duration::from_millis(60),
            }))
        });

        let mut timing = fast_timing();
        timing.eof_drain = Duration::from_millis(350);
        let mut player = Player::with_factories(
            Config::default().with_root_store(srv.roots.clone()),
            timing,
            sink_factory,
            dec_factory,
        );
        player.on_safety(SafetyGate { safe: true, reason: None });
        player.on_picture_visible(true);
        player.start(
            PlexTarget {
                base_url: srv.base_url.clone(),
                token: "tok".into(),
                client_id: "cid".into(),
            },
            sample_item(),
            0,
            None,
        );

        let mut shown = 0usize;
        let mut last_id = None;
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            player.step();
            if let Some(true) = player.take_sound_request() {
                player.on_sound(SoundNotice::Playing);
            }
            if let Some(f) = player.current_video_frame()
                && last_id != Some(f.id)
            {
                last_id = Some(f.id);
                shown += 1;
            }
            if matches!(player.state(), PlayerState::Idle) {
                break;
            }
            if let PlayerState::Stopped { error: Some(e) } = player.state() {
                panic!("slow decoder playback failed: {e}");
            }
            thread::sleep(Duration::from_millis(5));
        }

        assert!(matches!(player.state(), PlayerState::Idle), "film must reach EOF cleanly");
        assert_eq!(
            underruns.load(Ordering::Relaxed),
            0,
            "60 ms video decode must NOT cause audio underruns"
        );
        assert!(shown >= 3, "picture must keep advancing at lower rate, got {shown}");

        player.shutdown(Instant::now() + Duration::from_secs(2));
        srv.done.store(true, Ordering::Release);
        srv.handle.join().unwrap();
    }

    #[test]
    fn no_decoder_plays_60s_of_audio_without_stalling() {
        // 120 × 0.5 s = 60 s of A/V TS with NO decoder: must never stall after ~2.5 s.
        let av_seg = make_av_ts(12);
        let srv = spawn_server(ServerOpts { segments: vec![av_seg; 120], ..Default::default() });
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let rec_check = Arc::clone(&recorded);
        let fail = Arc::new(AtomicBool::new(false));

        let sink_factory: SinkFactory = Arc::new(move |rate, _| {
            Ok(Box::new(RealTimeSink::with_speed(
                rate,
                Arc::clone(&recorded),
                Arc::clone(&fail),
                120,
            )))
        });
        let dec_factory: DecoderFactory = Arc::new(|| None);

        let mut timing = fast_timing();
        timing.eof_drain = Duration::from_millis(350);
        let mut player = Player::with_factories(
            Config::default().with_root_store(srv.roots.clone()),
            timing,
            sink_factory,
            dec_factory,
        );
        player.on_safety(SafetyGate { safe: true, reason: None });
        player.on_picture_visible(true);
        player.start(
            PlexTarget {
                base_url: srv.base_url.clone(),
                token: "tok".into(),
                client_id: "cid".into(),
            },
            sample_item(),
            0,
            None,
        );

        let deadline = Instant::now() + Duration::from_secs(12);
        while Instant::now() < deadline {
            player.step();
            if let Some(true) = player.take_sound_request() {
                player.on_sound(SoundNotice::Playing);
            }
            if matches!(player.state(), PlayerState::Idle) {
                break;
            }
            if let PlayerState::Stopped { error: Some(e) } = player.state() {
                panic!("audio-only 60s playback failed: {e}");
            }
            thread::sleep(Duration::from_millis(5));
        }

        assert!(matches!(player.state(), PlayerState::Idle), "60s audio must finish without stall");
        // 60 s @ 48 kHz stereo = ~5.76M i16 samples; assert at least 5M samples written.
        assert!(
            rec_check.lock().unwrap().len() >= 5_000_000,
            "expected ~60s of stereo PCM, got {} samples",
            rec_check.lock().unwrap().len()
        );

        player.shutdown(Instant::now() + Duration::from_secs(2));
        srv.done.store(true, Ordering::Release);
        srv.handle.join().unwrap();
    }

    #[test]
    fn full_compressed_video_queue_skips_to_keyframe_without_stalling_sound() {
        // 160 video frames in one segment (> 128 packet cap) with IDR every 20 frames;
        // StrictCheckingDecoder fails if any non-keyframe gap is ever fed to it.
        let big_seg = make_av_ts_with_opts(160, 20, 64, 0);
        let srv = spawn_server(ServerOpts { segments: vec![big_seg], ..Default::default() });
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let rec_check = Arc::clone(&recorded);
        let fail = Arc::new(AtomicBool::new(false));
        let decoded_count = Arc::new(AtomicUsize::new(0));
        let dc_bg = Arc::clone(&decoded_count);

        let sink_factory: SinkFactory = Arc::new(move |rate, _| {
            Ok(Box::new(RealTimeSink::with_speed(
                rate,
                Arc::clone(&recorded),
                Arc::clone(&fail),
                20,
            )))
        });
        let dec_factory: DecoderFactory = Arc::new(move || {
            Some(Box::new(StrictCheckingDecoder {
                expected_seq: None,
                decoded_count: Arc::clone(&dc_bg),
                decode_delay: Duration::from_millis(5),
            }))
        });

        let mut timing = fast_timing();
        timing.eof_drain = Duration::from_millis(350);
        let mut player = Player::with_factories(
            Config::default().with_root_store(srv.roots.clone()),
            timing,
            sink_factory,
            dec_factory,
        );
        player.on_safety(SafetyGate { safe: true, reason: None });
        player.on_picture_visible(true);
        player.start(
            PlexTarget {
                base_url: srv.base_url.clone(),
                token: "tok".into(),
                client_id: "cid".into(),
            },
            sample_item(),
            0,
            None,
        );

        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            player.step();
            if let Some(true) = player.take_sound_request() {
                player.on_sound(SoundNotice::Playing);
            }
            if matches!(player.state(), PlayerState::Idle) {
                break;
            }
            if let PlayerState::Stopped { error: Some(e) } = player.state() {
                panic!("full video queue must skip cleanly to IDR without decoder error: {e}");
            }
            thread::sleep(Duration::from_millis(5));
        }

        assert!(matches!(player.state(), PlayerState::Idle));
        assert!(rec_check.lock().unwrap().len() >= 40_000);
        assert!(decoded_count.load(Ordering::Relaxed) >= 1);

        player.shutdown(Instant::now() + Duration::from_secs(2));
        srv.done.store(true, Ordering::Release);
        srv.handle.join().unwrap();
    }

    #[test]
    fn repeated_404_through_player_step_respects_retry_backoff() {
        let srv = spawn_server(ServerOpts { always_404_playlist: true, ..Default::default() });
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let fail = Arc::new(AtomicBool::new(false));
        let mut timing = fast_timing();
        timing.retry_base = Duration::from_millis(120);
        timing.retry_cap = Duration::from_millis(240);
        timing.outage_limit = Duration::from_millis(600);

        let sink_factory: SinkFactory = Arc::new(move |rate, _| {
            Ok(Box::new(RealTimeSink::new(rate, Arc::clone(&recorded), Arc::clone(&fail))))
        });
        let dec_factory: DecoderFactory = Arc::new(|| None);

        let mut player = Player::with_factories(
            Config::default().with_root_store(srv.roots.clone()),
            timing,
            sink_factory,
            dec_factory,
        );
        player.on_safety(SafetyGate { safe: true, reason: None });
        player.on_picture_visible(true);
        player.start(
            PlexTarget {
                base_url: srv.base_url.clone(),
                token: "tok".into(),
                client_id: "cid".into(),
            },
            sample_item(),
            0,
            None,
        );

        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            // Calling step() every 33 ms must NOT wake retry waits early!
            player.step();
            if matches!(player.state(), PlayerState::Stopped { error: Some(_) }) {
                break;
            }
            thread::sleep(Duration::from_millis(33));
        }

        assert!(matches!(player.state(), PlayerState::Stopped { error: Some(_) }));
        let hits = srv.playlist_hits.load(Ordering::Relaxed);
        assert!(
            hits <= 6,
            "Player::step() woke 404 retry backoff early: expected <= 6 hits in 600 ms, got {hits}"
        );

        player.shutdown(Instant::now() + Duration::from_secs(2));
        srv.done.store(true, Ordering::Release);
        srv.handle.join().unwrap();
    }

    #[test]
    fn uncovering_running_film_never_shows_picture_older_than_uncover() {
        let segs: Vec<Vec<u8>> =
            (0..6).map(|i| make_av_ts_with_opts(12, 12, 64, (i as u64) * 500_000)).collect();
        let srv = spawn_server(ServerOpts { segments: segs, ..Default::default() });
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let fail = Arc::new(AtomicBool::new(false));
        let decoded_count = Arc::new(AtomicUsize::new(0));
        let dc_bg = Arc::clone(&decoded_count);

        let sink_factory: SinkFactory = Arc::new(move |rate, _| {
            Ok(Box::new(RealTimeSink::with_speed(
                rate,
                Arc::clone(&recorded),
                Arc::clone(&fail),
                1,
            )))
        });
        let dec_factory: DecoderFactory = Arc::new(move || {
            Some(Box::new(StrictCheckingDecoder {
                expected_seq: None,
                decoded_count: Arc::clone(&dc_bg),
                decode_delay: Duration::ZERO,
            }))
        });

        let mut timing = fast_timing();
        timing.eof_drain = Duration::from_millis(350);
        let mut player = Player::with_factories(
            Config::default().with_root_store(srv.roots.clone()),
            timing,
            sink_factory,
            dec_factory,
        );
        player.on_safety(SafetyGate { safe: true, reason: None });
        player.on_picture_visible(true);
        player.start(
            PlexTarget {
                base_url: srv.base_url.clone(),
                token: "tok".into(),
                client_id: "cid".into(),
            },
            sample_item(),
            0,
            None,
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && player.current_video_frame().is_none() {
            player.step();
            if let Some(true) = player.take_sound_request() {
                player.on_sound(SoundNotice::Playing);
            }
            thread::sleep(Duration::from_millis(5));
        }
        let pre_cover_pts = player.displayed_pts_us().expect("pre-cover pts");

        // Cover while film keeps running for ~350 ms.
        player.on_picture_visible(false);
        let cover_end = Instant::now() + Duration::from_millis(350);
        while Instant::now() < cover_end {
            player.step();
            thread::sleep(Duration::from_millis(10));
        }

        // Uncover: must NOT show the pre-cover picture immediately!
        player.on_picture_visible(true);
        assert!(
            player.current_video_frame().is_none(),
            "uncovering a running film must drop the old pre-cover picture"
        );

        // Next picture that appears MUST be strictly newer than pre_cover_pts.
        let wait_new = Instant::now() + Duration::from_secs(4);
        while Instant::now() < wait_new && player.current_video_frame().is_none() {
            player.step();
            thread::sleep(Duration::from_millis(5));
        }
        let post_uncover_pts = player.displayed_pts_us().expect("post-uncover pts");
        assert!(
            post_uncover_pts > pre_cover_pts,
            "post-uncover picture ({post_uncover_pts}) must be newer than pre-cover ({pre_cover_pts})"
        );

        player.shutdown(Instant::now() + Duration::from_secs(2));
        srv.done.store(true, Ordering::Release);
        srv.handle.join().unwrap();
    }
}
