//! HTTP stream worker fetching whole HLS segments, serving `/:/timeline` and `/ping`,
//! handling in-session seeks, mid-film 401 refresh, and rate-limited `SessionGone` restarts.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use super::playback::{SharedControl, TokenRefresher, WorkerTiming};
use super::queue::{FETCH_LOW_WATER_BYTES, StreamQueue};
use super::state::{PlaybackError, SessionError};
use super::stream::{MediaPlaylist, PlayItem, PlexStream, StreamError, TimelineState};

struct OutageTracker {
    accumulated: Duration,
    last_tick: Option<Instant>,
}

impl OutageTracker {
    fn new() -> Self {
        Self { accumulated: Duration::ZERO, last_tick: None }
    }

    /// Resets ONLY when a segment actually arrives (never on playlist success).
    fn on_segment_ok(&mut self) {
        self.accumulated = Duration::ZERO;
        self.last_tick = None;
    }

    /// Advances outage duration only when not `user_paused`; returns remaining budget.
    fn on_error(&mut self, user_paused: bool, limit: Duration) -> Duration {
        let now = Instant::now();
        if !user_paused && let Some(prev) = self.last_tick {
            self.accumulated = self.accumulated.saturating_add(now.duration_since(prev));
        }
        self.last_tick = Some(now);
        limit.saturating_sub(self.accumulated)
    }
}

fn try_refresh_on_401(
    stream: &mut PlexStream,
    control: &SharedControl,
    refresh_token: &Option<TokenRefresher>,
    refreshed_once: &mut bool,
    media_url: &mut Option<String>,
    playlist: &mut Option<MediaPlaylist>,
) -> bool {
    if *refreshed_once {
        return false;
    }
    *refreshed_once = true;
    if let Some(cb) = refresh_token
        && let Some(route) = cb(&control.stop)
    {
        if stream.set_route(route.base_url, route.token) {
            *media_url = None;
            *playlist = None;
        }
        return true;
    }
    false
}

pub(crate) fn run_stream_worker(
    mut stream: PlexStream,
    item: PlayItem,
    mut current_offset_ms: u64,
    timing: WorkerTiming,
    refresh_token: Option<TokenRefresher>,
    queue: Arc<StreamQueue>,
    control: Arc<SharedControl>,
) {
    let mut media_url: Option<String> = None;
    let mut playlist: Option<MediaPlaylist> = None;
    let mut next_seg = 0usize;
    let mut fetched_all = false;
    let mut last_timeline = Instant::now();
    let mut last_ping = Instant::now();
    let mut outage = OutageTracker::new();
    let mut retry_delay = timing.retry_base;
    let mut last_new_seg = Instant::now();
    let mut refreshed_401 = false;
    let mut was_user_paused = false;
    let mut restart_seq = 0u64;

    while !control.stop.load(Ordering::Acquire) {
        let now_user_paused = control.user_paused.load(Ordering::Acquire);
        if was_user_paused && !now_user_paused {
            last_new_seg = Instant::now();
        }
        was_user_paused = now_user_paused;

        // 1. Check for an in-session seek request first (drop lock BEFORE network I/O!).
        let pending_seek = control.seek_request.lock().unwrap().take();
        if let Some((new_offset, new_plex_sess)) = pending_seek {
            let _ = stream.stop_transcode(Duration::from_millis(800));
            stream.set_session_id(new_plex_sess);
            if !control.stop.load(Ordering::Acquire) {
                control.req_cancel.store(false, Ordering::Release);
            }
            current_offset_ms = new_offset;
            media_url = None;
            playlist = None;
            next_seg = 0;
            fetched_all = false;
            outage.on_segment_ok();
            retry_delay = timing.retry_base;
            last_new_seg = Instant::now();
            queue.clear();
        }

        // 2. Serve 20 s timeline and 30 s ping (never blocked by queue).
        maybe_send_timeline_or_ping(
            &stream,
            &item,
            &control,
            timing,
            &mut last_timeline,
            &mut last_ping,
        );

        // 3. Start (or restart after seek / dropped session) with retry logic identical to segments.
        if media_url.is_none() {
            match stream.start(&item, current_offset_ms) {
                Ok(u) => {
                    media_url = Some(u);
                    retry_delay = timing.retry_base;
                }
                Err(StreamError::Cancelled) => {
                    if control.seek_request.lock().unwrap().is_some() {
                        continue;
                    }
                    break;
                }
                Err(StreamError::Unauthorized) => {
                    if try_refresh_on_401(
                        &mut stream,
                        &control,
                        &refresh_token,
                        &mut refreshed_401,
                        &mut media_url,
                        &mut playlist,
                    ) {
                        continue;
                    }
                    control.set_error(SessionError::Unauthorized);
                    break;
                }
                Err(StreamError::Refused(m)) => {
                    control.set_error(SessionError::Fatal(PlaybackError::ServerRefused, m));
                    break;
                }
                Err(err) => {
                    if !backoff_or_fail(&control, &mut outage, &mut retry_delay, timing, err) {
                        break;
                    }
                    continue;
                }
            }
        }

        if fetched_all {
            let wait = next_housekeeping_wait(timing, last_timeline, last_ping);
            control.wait_interruptible(wait);
            continue;
        }

        // 4. Only start the next fetch when queued bytes < 3 MiB (push never blocks).
        let wait = next_housekeeping_wait(timing, last_timeline, last_ping);
        if !queue.wait_below(FETCH_LOW_WATER_BYTES, wait, &control.stop) {
            continue;
        }

        // 5. Fetch media playlist ONLY initially or when its end is reached without ENDLIST.
        let need_playlist = match playlist.as_ref() {
            None => true,
            Some(pl) => next_seg >= pl.segments.len() && !pl.end_list,
        };
        if need_playlist {
            let url = media_url.as_deref().unwrap();
            match stream.fetch_media_playlist(url) {
                Ok(pl) => {
                    if pl.segments.len() > next_seg {
                        last_new_seg = Instant::now();
                    }
                    playlist = Some(pl);
                }
                Err(StreamError::Cancelled) => {
                    if control.seek_request.lock().unwrap().is_some() {
                        continue;
                    }
                    break;
                }
                Err(StreamError::SessionGone) => {
                    if control.seek_request.lock().unwrap().is_some() {
                        continue;
                    }
                    // Rate-limited restart bounded by the 60 s outage budget (never spin on 404/410).
                    if !backoff_or_fail(
                        &control,
                        &mut outage,
                        &mut retry_delay,
                        timing,
                        StreamError::SessionGone,
                    ) {
                        break;
                    }
                    if control.seek_request.lock().unwrap().is_some() {
                        continue;
                    }
                    restart_session(
                        &mut stream,
                        &queue,
                        &control,
                        &mut restart_seq,
                        &mut current_offset_ms,
                        &mut media_url,
                        &mut playlist,
                        &mut next_seg,
                        &mut last_new_seg,
                    );
                    continue;
                }
                Err(StreamError::Unauthorized) => {
                    if try_refresh_on_401(
                        &mut stream,
                        &control,
                        &refresh_token,
                        &mut refreshed_401,
                        &mut media_url,
                        &mut playlist,
                    ) {
                        continue;
                    }
                    control.set_error(SessionError::Unauthorized);
                    break;
                }
                Err(StreamError::Playlist(m)) => {
                    control.set_error(SessionError::Fatal(PlaybackError::ServerRefused, m));
                    break;
                }
                Err(err) => {
                    if !backoff_or_fail(&control, &mut outage, &mut retry_delay, timing, err) {
                        break;
                    }
                    continue;
                }
            }
        }

        let Some(pl) = playlist.as_ref() else { continue };
        if next_seg < pl.segments.len() {
            let seg_uri = pl.segments[next_seg].uri.clone();
            match stream.fetch_segment_bytes(&seg_uri) {
                Ok(bytes) => {
                    outage.on_segment_ok();
                    retry_delay = timing.retry_base;
                    queue.push_segment(bytes);
                    next_seg += 1;
                }
                Err(StreamError::Cancelled) => {
                    if control.seek_request.lock().unwrap().is_some() {
                        continue;
                    }
                    break;
                }
                Err(StreamError::SessionGone) => {
                    if control.seek_request.lock().unwrap().is_some() {
                        continue;
                    }
                    if !backoff_or_fail(
                        &control,
                        &mut outage,
                        &mut retry_delay,
                        timing,
                        StreamError::SessionGone,
                    ) {
                        break;
                    }
                    if control.seek_request.lock().unwrap().is_some() {
                        continue;
                    }
                    restart_session(
                        &mut stream,
                        &queue,
                        &control,
                        &mut restart_seq,
                        &mut current_offset_ms,
                        &mut media_url,
                        &mut playlist,
                        &mut next_seg,
                        &mut last_new_seg,
                    );
                }
                Err(StreamError::Unauthorized) => {
                    if try_refresh_on_401(
                        &mut stream,
                        &control,
                        &refresh_token,
                        &mut refreshed_401,
                        &mut media_url,
                        &mut playlist,
                    ) {
                        continue;
                    }
                    control.set_error(SessionError::Unauthorized);
                    break;
                }
                Err(err) => {
                    if !backoff_or_fail(&control, &mut outage, &mut retry_delay, timing, err) {
                        break;
                    }
                }
            }
        } else if pl.end_list {
            fetched_all = true;
            queue.set_eof();
        } else if last_new_seg.elapsed() >= timing.stagnation_limit {
            control.set_error(SessionError::Fatal(
                PlaybackError::Connection,
                "playlist stopped advancing".into(),
            ));
            break;
        } else {
            control.wait_retry(timing.playlist_poll);
        }
    }

    queue.set_eof();
    send_final_stop(&stream, &item, &control);
}

#[allow(clippy::too_many_arguments)]
fn restart_session(
    stream: &mut PlexStream,
    queue: &StreamQueue,
    control: &SharedControl,
    restart_seq: &mut u64,
    current_offset_ms: &mut u64,
    media_url: &mut Option<String>,
    playlist: &mut Option<MediaPlaylist>,
    next_seg: &mut usize,
    last_new_seg: &mut Instant,
) {
    queue.clear();
    *current_offset_ms = control.request_restart();
    *restart_seq += 1;
    stream.set_session_id(format!("drivein-re-{}-{}", std::process::id(), *restart_seq));
    *media_url = None;
    *playlist = None;
    *next_seg = 0;
    *last_new_seg = Instant::now();
}

fn backoff_or_fail(
    control: &SharedControl,
    outage: &mut OutageTracker,
    retry_delay: &mut Duration,
    timing: WorkerTiming,
    err: StreamError,
) -> bool {
    let rem = outage.on_error(control.user_paused.load(Ordering::Acquire), timing.outage_limit);
    if rem.is_zero() {
        control.set_error(SessionError::Fatal(PlaybackError::Connection, err.to_string()));
        return false;
    }
    control.wait_retry((*retry_delay).min(rem));
    *retry_delay = (*retry_delay * 2).min(timing.retry_cap);
    !control.stop.load(Ordering::Acquire)
}

fn next_housekeeping_wait(
    timing: WorkerTiming,
    last_timeline: Instant,
    last_ping: Instant,
) -> Duration {
    let tl_rem = timing.timeline_interval.saturating_sub(last_timeline.elapsed());
    let ping_rem = timing.ping_interval.saturating_sub(last_ping.elapsed());
    tl_rem.min(ping_rem).clamp(Duration::from_millis(20), Duration::from_millis(500))
}

fn maybe_send_timeline_or_ping(
    stream: &PlexStream,
    item: &PlayItem,
    control: &SharedControl,
    timing: WorkerTiming,
    last_timeline: &mut Instant,
    last_ping: &mut Instant,
) {
    let now = Instant::now();
    let dirty = control.timeline_dirty.swap(false, Ordering::AcqRel);
    let tl_state = *control.timeline_state.lock().unwrap();
    if dirty || now.duration_since(*last_timeline) >= timing.timeline_interval {
        let pos = control.position_ms.load(Ordering::Acquire);
        let _ = stream.report_timeline(item, tl_state, pos, Duration::from_secs(5), true);
        *last_timeline = now;
    }
    if tl_state == TimelineState::Paused && now.duration_since(*last_ping) >= timing.ping_interval {
        let _ = stream.ping();
        *last_ping = now;
    }
}

/// Sends final `POST /:/timeline` + `/stop` under ONE absolute teardown deadline with zero sleeps.
fn send_final_stop(stream: &PlexStream, item: &PlayItem, control: &SharedControl) {
    let deadline = control.teardown_deadline();
    let pos = control.position_ms.load(Ordering::Acquire);
    let tl_budget =
        deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(1200));
    let _ = stream.report_timeline(item, TimelineState::Stopped, pos, tl_budget, false);
    let stop_budget = deadline.saturating_duration_since(Instant::now());
    let _ = stream.stop_transcode(stop_budget);
}
