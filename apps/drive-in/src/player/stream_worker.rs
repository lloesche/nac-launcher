//! HTTP stream worker fetching whole HLS segments, serving `/:/timeline` and `/ping`,
//! handling in-session seeks, mid-film 401 refresh, and rate-limited `SessionGone` restarts.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use super::playback::{SharedControl, TokenRefresher, WorkerTiming};
use super::queue::{FETCH_LOW_WATER_BYTES, StreamQueue};
use super::state::{PlaybackError, SessionError};
use super::stream::{MediaPlaylist, PlayItem, PlexStream, StreamError, TimelineState};

/// Limits how long the film goes on trying while nothing new arrives, and how often it tries.
struct OutageTracker {
    accumulated: Duration,
    last_error: Option<Instant>,
    retry_delay: Duration,
    /// The last segment that the server said it doesn't have. A new session starts a little before
    /// it, so segments that arrive again don't show that the film gets any further.
    gone_seg: Option<usize>,
}

impl OutageTracker {
    fn new(retry_base: Duration) -> Self {
        Self {
            accumulated: Duration::ZERO,
            last_error: None,
            retry_delay: retry_base,
            gone_seg: None,
        }
    }

    /// Ends the outage once the film gets further (never on playlist success). Before that, only
    /// stops the clock until the next error.
    fn on_segment_ok(&mut self, seg: usize, retry_base: Duration) {
        if self.gone_seg.is_none_or(|gone| seg >= gone) {
            *self = Self::new(retry_base);
        } else if let Some(prev) = self.last_error.take() {
            self.accumulated += prev.elapsed();
        }
    }

    /// Counts the time since the last error and returns the remaining budget. While `user_paused`,
    /// the film waits for the network without a limit, but not for a server that answers "gone".
    fn on_error(
        &mut self,
        err: &StreamError,
        next_seg: Option<usize>,
        user_paused: bool,
        limit: Duration,
    ) -> Duration {
        let now = Instant::now();
        let gone = *err == StreamError::SessionGone;
        if gone {
            self.gone_seg = self.gone_seg.max(next_seg);
        }
        if let Some(prev) = self.last_error
            && (gone || !user_paused)
        {
            self.accumulated += now.duration_since(prev);
        }
        self.last_error = Some(now);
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
    // The segment to fetch next, which starts at `current_offset_ms`. `None` until the playlist shows
    // which one holds the offset asked for.
    let mut next_seg: Option<usize> = None;
    let mut fetched_all = false;
    let mut last_timeline = Instant::now();
    let mut last_ping = Instant::now();
    let mut outage = OutageTracker::new(timing.retry_base);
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
            next_seg = None;
            fetched_all = false;
            outage = OutageTracker::new(timing.retry_base);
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
                Ok(u) => media_url = Some(u),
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
                    if !backoff_or_fail(&control, &mut outage, next_seg, timing, err) {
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
            Some(pl) => next_seg.is_some_and(|n| n >= pl.segments.len()) && !pl.end_list,
        };
        if need_playlist {
            let url = media_url.as_deref().unwrap();
            match stream.fetch_media_playlist(url) {
                Ok(pl) => {
                    let next = *next_seg.get_or_insert_with(|| {
                        let (n, start_ms) = pl.segment_at(current_offset_ms);
                        current_offset_ms = start_ms;
                        n
                    });
                    if pl.segments.len() > next {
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
                        next_seg,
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
                    if !backoff_or_fail(&control, &mut outage, next_seg, timing, err) {
                        break;
                    }
                    continue;
                }
            }
        }

        let (Some(pl), Some(next)) = (playlist.as_ref(), next_seg) else { continue };
        if next < pl.segments.len() {
            let segment = &pl.segments[next];
            match stream.fetch_segment_bytes(&segment.uri) {
                Ok(bytes) => {
                    // Locked until it is queued, so that after a jump the queue never gets a segment
                    // from before it: the position would start there.
                    let seek_request = control.seek_request.lock().unwrap();
                    if seek_request.is_some() {
                        continue;
                    }
                    queue.push_segment(current_offset_ms, bytes);
                    drop(seek_request);
                    outage.on_segment_ok(next, timing.retry_base);
                    current_offset_ms += segment.duration_ms;
                    next_seg = Some(next + 1);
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
                        next_seg,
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
                    if !backoff_or_fail(&control, &mut outage, next_seg, timing, err) {
                        break;
                    }
                }
            }
        } else if pl.end_list {
            // Locked as above: a jump empties the queue, which wakes this thread, but doesn't end the
            // film.
            let seek_request = control.seek_request.lock().unwrap();
            if seek_request.is_none() {
                fetched_all = true;
                queue.set_eof();
            }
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
    next_seg: &mut Option<usize>,
    last_new_seg: &mut Instant,
) {
    queue.clear();
    *current_offset_ms = control.request_restart();
    *restart_seq += 1;
    stream.set_session_id(format!("drivein-re-{}-{}", std::process::id(), *restart_seq));
    *media_url = None;
    *playlist = None;
    *next_seg = None;
    *last_new_seg = Instant::now();
}

fn backoff_or_fail(
    control: &SharedControl,
    outage: &mut OutageTracker,
    next_seg: Option<usize>,
    timing: WorkerTiming,
    err: StreamError,
) -> bool {
    let user_paused = control.user_paused.load(Ordering::Acquire);
    let rem = outage.on_error(&err, next_seg, user_paused, timing.outage_limit);
    if rem.is_zero() {
        control.set_error(SessionError::Fatal(PlaybackError::Connection, err.to_string()));
        return false;
    }
    control.wait_retry(outage.retry_delay.min(rem));
    outage.retry_delay = (outage.retry_delay * 2).min(timing.retry_cap);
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
