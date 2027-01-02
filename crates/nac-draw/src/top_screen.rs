//! Top-screen (12" instrument cluster LVDS2) state machine and dedicated worker thread.
//!
//! Contains **zero `unsafe` code**. All FFI to `libWindowManagerLib.so`, EGL, and OpenGL ES 2.0
//! lives behind [`TopBackend`] in `window_manager.rs`.
//!
//! Because `WindowManagerService` calls can block for up to 6 seconds when the service is slow or
//! restarting, a dedicated thread owns the backend while the caller's main loop only hands over
//! the wanted [`TopView`] and newest recorded [`Canvas`] and never blocks. If the worker thread
//! stops making progress (e.g. for 10 seconds), [`TopScreen::is_stuck`] returns `true` so the
//! main loop stops answering systemd's watchdog.

use std::io::Write as _;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use thiserror::Error;

use crate::canvas::Canvas;
use crate::nv12::{Nv12Frame, SubmitTiming};
use crate::types::DrawError;

/// Raw multi-touch event delivered by a touchscreen backend (Wayland `wl_touch`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScreenTouch {
    Down { id: i32, x: f32, y: f32 },
    Motion { id: i32, x: f32, y: f32 },
    Up { id: i32 },
    Cancel,
}

/// Physical pixel dimensions of `/dev/fb2` on the unit.
#[cfg(all(target_os = "linux", feature = "top-screen"))]
pub(crate) const TOP_SURFACE_SIZE: (u32, u32) = (800, 480);

/// Maximum number of backend reopenings allowed for one worker.
///
/// Each EGL/window-manager reopen leaks ~15 MB inside the unit's window-manager library; after
/// `MAX_REOPENS` reopenings the worker logs and exits so its heartbeat stops and systemd restarts
/// the process with fresh memory.
const MAX_REOPENS: u32 = 10;

/// How long dropping a screen waits for its worker to give it back, unless a deadline was set.
const DROP_TIMEOUT: Duration = Duration::from_secs(2);

/// Timing parameters for the top-screen worker thread (overridden in fast unit tests).
#[derive(Clone, Copy)]
#[cfg_attr(not(any(test, all(target_os = "linux", feature = "top-screen"))), allow(dead_code))]
pub(crate) struct WorkerTimings {
    poll_interval: Duration,
    permission_timeout: Duration,
    reopen_backoff_min: Duration,
    reopen_backoff_max: Duration,
    apply_backoff_min: Duration,
    apply_backoff_max: Duration,
    /// After this time, an unchanged picture is presented again, in case somebody else has drawn
    /// over it. `None` where a compositor keeps the pictures apart.
    repeat_after: Option<Duration>,
}

#[cfg_attr(not(any(test, all(target_os = "linux", feature = "top-screen"))), allow(dead_code))]
impl WorkerTimings {
    const DEFAULT: Self = Self {
        poll_interval: Duration::from_millis(50),
        permission_timeout: Duration::from_secs(5),
        reopen_backoff_min: Duration::from_secs(1),
        reopen_backoff_max: Duration::from_secs(30),
        apply_backoff_min: Duration::from_millis(100),
        apply_backoff_max: Duration::from_secs(2),
        repeat_after: Some(Duration::from_secs(1)),
    };
}

/// Logical view requested by the instrument cluster (CAN `0x2D7`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopView {
    /// Cluster does not show the app (no video, turn-by-turn pop-up, or unknown mode).
    Hidden,
    /// Full cluster navigation view (`768×400`).
    Full,
    /// Half / personal-view navigation pane (`384×400`).
    Half,
}

impl TopView {
    /// Logical canvas pixel dimensions `(width, height)` for this view, or `None` when
    /// [`TopView::Hidden`].
    pub const fn size(self) -> Option<(u32, u32)> {
        match self {
            Self::Hidden => None,
            Self::Full => Some((768, 400)),
            Self::Half => Some((384, 400)),
        }
    }

    /// Decodes the 2-bit display mode field from CAN `0x2D7` (`0` = NoVideo, `1` = FullScreen,
    /// `2` = PopUp, `3` = Window).
    ///
    /// Both `NoVideo` (`0`) and `PopUp` (`2`) map to [`TopView::Hidden`] so that the unit's
    /// navigation can display its turn-by-turn pop-up unobstructed. Anything other than full or
    /// half also maps to `Hidden`.
    pub const fn from_can_mode(mode: u8) -> Self {
        match mode {
            1 => Self::Full,
            3 => Self::Half,
            _ => Self::Hidden,
        }
    }
}

/// Internal errors returned by top-screen backend operations.
#[derive(Clone, Debug, Error)]
#[cfg_attr(not(all(target_os = "linux", feature = "top-screen")), allow(dead_code))]
pub(crate) enum TopScreenError {
    /// Another top-screen session is already active in this process.
    #[error("top screen is already open in this process")]
    AlreadyOpen,
    /// A required unit shared library could not be opened with `dlopen`.
    #[error("failed to load library '{name}': {detail}")]
    Library { name: &'static str, detail: String },
    /// A required C symbol was not found in a loaded unit library.
    #[error("missing symbol '{symbol}' in '{library}'")]
    Symbol { library: &'static str, symbol: &'static str },
    /// A `WindowManagerService` client call failed.
    #[error("window manager call '{call}' failed (code {code})")]
    WindowManager { call: &'static str, code: i32 },
    /// Rendering permission was withdrawn between rendering and swap.
    #[error("rendering permission withdrawn before swap")]
    PermissionLost,
    /// Previous frame callback has not fired yet (e.g. window covered); not an error.
    #[error("waiting for compositor frame callback")]
    FrameBusy,
    /// Backend cannot re-initialize in the same process after teardown; exit cleanly for restart.
    #[error("graphics backend cannot re-initialize after teardown")]
    CannotReinit,
    /// An EGL call failed.
    #[error("EGL call '{call}' failed (error 0x{error:04x})")]
    Egl { call: &'static str, error: i32 },
    /// Renderer error while drawing a frame.
    #[error(transparent)]
    Draw(#[from] DrawError),
}

impl TopScreenError {
    fn is_unrecoverable(&self) -> bool {
        matches!(self, Self::Library { .. } | Self::Symbol { .. })
    }
}

/// Borrowed frame handed to [`TopBackend::present`] (optional NV12 video + UI canvas).
#[cfg_attr(not(all(target_os = "linux", feature = "top-screen")), allow(dead_code))]
pub(crate) struct ScreenFrame<'a> {
    pub(crate) video: Option<&'a Nv12Frame>,
    pub(crate) canvas: &'a Canvas,
}

/// Owned frame buffered between the main loop and the screen worker thread.
struct PendingFrame {
    video: Option<Nv12Frame>,
    canvas: Canvas,
}

/// Abstraction over a unit graphics backend (window manager with EGL for the top screen, or
/// Wayland with EGL for the touchscreen) so the state machine and worker thread are tested on the
/// PC without hardware.
///
/// The backend is constructed, used, and dropped exclusively on the worker thread (required by
/// EGL/GLES2), so it does not need to be `Send`.
pub(crate) trait TopBackend: 'static {
    /// Returns `(rendering_allowed, event_epoch)` where `event_epoch` increments on every
    /// `RenderingAllowed` notification from the window manager.
    fn rendering_state(&self) -> (bool, u64);

    /// Applies `view` (`Hidden`, `Full`, or `Half`) to the window manager or compositor.
    fn apply_view(&mut self, view: TopView) -> Result<(), TopScreenError>;

    /// Renders `frame` (optional NV12 video + UI canvas) and swaps the framebuffer, returning
    /// CPU-side handover timings (`upload_us`, `submit_us`).
    fn present(&mut self, frame: &ScreenFrame<'_>) -> Result<SubmitTiming, TopScreenError>;

    /// Draws black over the last picture, if the screen goes on showing it after
    /// [`TopView::Hidden`] until somebody else draws there. Called once before hiding.
    fn blank(&mut self) -> Result<(), TopScreenError> {
        Ok(())
    }

    /// Non-blocking poll/drain of backend input events (e.g. Wayland `wl_touch`). Returning `Err`
    /// triggers a session drop and reopen.
    fn poll_events(&mut self, _touches: &mut Vec<ScreenTouch>) -> Result<(), TopScreenError> {
        Ok(())
    }
}

/// Shared state between the non-blocking main loop and the screen worker thread.
struct Shared {
    wanted: TopView,
    /// Pixel dimensions of [`TopView::Full`] for this screen (`768×400` top, `800×425` touch).
    full_size: (u32, u32),
    /// Latest recorded picture + optional video frame handed over by the main loop.
    pending: Option<PendingFrame>,
    /// Spare canvas recycled by the worker so the main loop never allocates once warmed up.
    spare: Canvas,
    /// Incremented whenever the caller withdraws video (even while covered) so the worker drops
    /// any waiting video frame immediately and never flashes an old picture when uncovered.
    video_clear_gen: u64,
    /// Updated by the worker thread when `wanted != Hidden && applied == Some(wanted) && allowed`.
    can_draw: bool,
    /// The worker has a backend session: the channel and the graphics context are ready.
    session_open: bool,
    /// How often the backend was opened.
    openings: u32,
    /// How often the backend took a new view, or was closed after an error.
    view_changes: u32,
    /// `true` once the worker has confirmed `TopView::Hidden` is applied (or no session is open).
    hidden_done: bool,
    /// Pending touch events drained by the main loop (used by [`TouchScreen`]).
    touches: Vec<ScreenTouch>,
    /// Most recent frame handover timing (used by [`TouchScreen`]).
    last_timing: Option<SubmitTiming>,
    /// Monotonic timestamp of the worker thread's last progress tick.
    last_heartbeat: Instant,
    /// Degraded status (e.g. missing library, WM restarting, permission timeout, swap retry).
    degraded: Option<String>,
    /// Set by `Drop` to stop the worker thread.
    shutdown: bool,
    /// Set by the worker thread when it exits so `Drop` can bound its wait.
    stopped: bool,
}

impl Shared {
    fn view_size(&self, view: TopView) -> Option<(u32, u32)> {
        match view {
            TopView::Hidden => None,
            TopView::Full => Some(self.full_size),
            TopView::Half => view.size(),
        }
    }
}

/// Shared non-blocking handle to the screen worker thread, wrapped thinly by [`TopScreen`] and
/// [`TouchScreen`].
struct ScreenWorker {
    shared: Arc<(Mutex<Shared>, Condvar)>,
    record_buf: Canvas,
    worker: Option<JoinHandle<()>>,
    drop_deadline: Option<Instant>,
}

impl ScreenWorker {
    #[cfg_attr(not(any(test, all(target_os = "linux", feature = "top-screen"))), allow(dead_code))]
    fn start<B, F>(
        thread_name: &str,
        full_size: (u32, u32),
        open_backend: F,
        timings: WorkerTimings,
    ) -> Self
    where
        B: TopBackend,
        F: Fn() -> Result<B, TopScreenError> + Send + 'static,
    {
        let shared = Arc::new((
            Mutex::new(Shared {
                wanted: TopView::Hidden,
                full_size,
                pending: None,
                spare: Canvas::new(0, 0),
                video_clear_gen: 0,
                can_draw: false,
                session_open: false,
                openings: 0,
                view_changes: 0,
                hidden_done: true,
                touches: Vec::new(),
                last_timing: None,
                last_heartbeat: Instant::now(),
                degraded: None,
                shutdown: false,
                stopped: false,
            }),
            Condvar::new(),
        ));

        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name(thread_name.into())
            .spawn(move || worker_loop(worker_shared, open_backend, timings))
            .ok();

        let screen = Self { shared, record_buf: Canvas::new(0, 0), worker, drop_deadline: None };
        if screen.worker.is_none() {
            // No thread could be started: nobody else would ever say that it has stopped.
            screen.lock_shared().stopped = true;
        }
        screen
    }

    fn lock_shared(&self) -> MutexGuard<'_, Shared> {
        self.shared.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_view(&self, view: TopView) {
        let mut s = self.lock_shared();
        if s.wanted != view {
            s.wanted = view;
            if view == TopView::Hidden {
                s.can_draw = false;
                if let Some(old) = s.pending.take() {
                    s.spare = old.canvas;
                }
            } else {
                s.hidden_done = false;
            }
            self.shared.1.notify_one();
        }
    }

    fn canvas_size(&self) -> Option<(u32, u32)> {
        let s = self.lock_shared();
        if s.can_draw { s.view_size(s.wanted) } else { None }
    }

    fn draw_frame(&mut self, video: Option<Nv12Frame>, f: impl FnOnce(&mut Canvas)) -> bool {
        let Some((w, h)) = self.canvas_size() else {
            return false;
        };
        self.record_buf.reset(w, h);
        f(&mut self.record_buf);

        let mut s = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        if s.wanted == TopView::Hidden {
            return false;
        }
        let recycled = s
            .pending
            .take()
            .map(|p| p.canvas)
            .unwrap_or_else(|| std::mem::replace(&mut s.spare, Canvas::new(0, 0)));
        let canvas = std::mem::replace(&mut self.record_buf, recycled);
        s.pending = Some(PendingFrame { video, canvas });
        self.shared.1.notify_one();
        true
    }

    fn clear_video(&self) {
        let mut s = self.lock_shared();
        s.video_clear_gen = s.video_clear_gen.wrapping_add(1);
        if let Some(ref mut p) = s.pending {
            p.video = None;
        }
        self.shared.1.notify_one();
    }

    fn is_hidden(&self) -> bool {
        let s = self.lock_shared();
        s.wanted == TopView::Hidden && s.hidden_done
    }

    /// Returns `true` if the worker thread has made no progress for longer than `limit` (e.g.
    /// blocked inside a hung window-manager or compositor call).
    fn is_stuck(&self, limit: Duration) -> bool {
        self.lock_shared().last_heartbeat.elapsed() > limit
    }

    fn is_stopped(&self) -> bool {
        self.lock_shared().stopped
    }

    fn health(&self) -> Option<String> {
        self.lock_shared().degraded.clone()
    }

    /// Asks the worker to hide the picture, give the screen back and end. Never blocks.
    fn begin_stop(&self) {
        let mut s = self.lock_shared();
        s.shutdown = true;
        s.wanted = TopView::Hidden;
        s.can_draw = false;
        self.shared.1.notify_all();
    }
}

impl Drop for ScreenWorker {
    fn drop(&mut self) {
        let Some(handle) = self.worker.take() else {
            return;
        };
        let begun_before = self.lock_shared().shutdown;
        self.begin_stop();
        let deadline = self.drop_deadline.unwrap_or_else(|| Instant::now() + DROP_TIMEOUT);
        let patience = deadline.saturating_duration_since(Instant::now());
        let stopped = {
            let (s, _) = self
                .shared
                .1
                .wait_timeout_while(self.lock_shared(), patience, |s| !s.stopped)
                .unwrap_or_else(|e| e.into_inner());
            s.stopped
        };
        // After `stopped`, the thread still runs the graphics library's own cleanup, which could
        // hang. A loop that called `begin_stop` must not wait, so the thread is left alone. At the
        // end of a program, which sets a deadline or just drops the screen, it is joined: its
        // cleanup must not run into that of the process.
        let program_ends = self.drop_deadline.is_some() || !begun_before;
        if stopped && program_ends {
            join_until(handle, deadline);
        }
    }
}

/// Waits for the thread's end, its cleanup included, until `deadline` at most.
fn join_until(handle: JoinHandle<()>, deadline: Instant) {
    let (ended, end) = mpsc::channel();
    let joiner = thread::Builder::new().name("screen-join".into()).spawn(move || {
        let _ = handle.join();
        let _ = ended.send(());
    });
    if joiner.is_ok() {
        let _ = end.recv_timeout(deadline.saturating_duration_since(Instant::now()));
    }
}

/// Non-blocking handle to the top-screen worker thread.
///
/// The worker thread owns the window manager connection, EGL context, and GLES2 renderer.
/// None of the methods on `TopScreen` block on window manager or GPU calls. Only `Drop` waits for
/// the worker to give the screen back: for 2 seconds at most, or until the deadline of
/// [`TopScreen::set_drop_deadline`]. A loop that must not wait calls [`TopScreen::begin_stop`] and
/// drops the screen once it [`is_stopped`](TopScreen::is_stopped).
pub struct TopScreen {
    worker: ScreenWorker,
}

impl TopScreen {
    /// Starts the real unit top-screen worker thread (EGL on display 2 + `WMDM` channel).
    #[cfg(all(target_os = "linux", feature = "top-screen"))]
    pub fn start() -> Self {
        Self::start_with(crate::window_manager::UnitTopBackend::open, WorkerTimings::DEFAULT)
    }

    #[cfg_attr(not(any(test, all(target_os = "linux", feature = "top-screen"))), allow(dead_code))]
    pub(crate) fn start_with<B, F>(open_backend: F, timings: WorkerTimings) -> Self
    where
        B: TopBackend,
        F: Fn() -> Result<B, TopScreenError> + Send + 'static,
    {
        Self { worker: ScreenWorker::start("top-screen", (768, 400), open_backend, timings) }
    }

    /// Sets the view wanted by the instrument cluster (CAN `0x2D7`). Never blocks.
    pub fn set_view(&self, view: TopView) {
        self.worker.set_view(view);
    }

    /// Logical canvas pixel dimensions `(width, height)` when the screen is drawable, or `None`
    /// when hidden or waiting for window-manager permission.
    pub fn canvas_size(&self) -> Option<(u32, u32)> {
        self.worker.canvas_size()
    }

    /// Records a picture into a reusable [`Canvas`] and hands it to the worker thread via buffer
    /// swap (zero allocations once warmed up). Never blocks on rendering or the window manager.
    pub fn draw(&mut self, f: impl FnOnce(&mut Canvas)) -> bool {
        self.worker.draw_frame(None, f)
    }

    /// Hands a video frame to the worker thread, which shows it alone, on black, as large as the
    /// view allows and centred (the frame's own `dest` doesn't count). Never blocks. Returns
    /// `true` if handed over.
    ///
    /// Showing the same frame again costs next to nothing, so a caller simply repeats it at every
    /// step: a paused picture then comes back by itself after a pop-up, a change of the view, or a
    /// late frame of the navigation.
    pub fn draw_video(&mut self, mut frame: Nv12Frame) -> bool {
        let Some((width, height)) = self.canvas_size() else {
            return false;
        };
        let (_, _, crop_w, crop_h) = frame.crop;
        frame.dest = Nv12Frame::fit_dest(crop_w, crop_h, width, height);
        self.worker.draw_frame(Some(frame), |_| {})
    }

    /// Returns `true` once a picture handed over now is shown, or would be if the view weren't
    /// [`TopView::Hidden`]. Opening the screen takes the unit several seconds.
    pub fn is_ready(&self) -> bool {
        let s = self.worker.lock_shared();
        s.session_open && (s.can_draw || s.wanted == TopView::Hidden)
    }

    /// How often the screen was opened so far, again after an error included. Each time costs
    /// about 14 MB that the unit's libraries never give back.
    pub fn openings(&self) -> u32 {
        self.worker.lock_shared().openings
    }

    /// Counts up whenever the window manager lets us draw in a new view or has hidden us, and
    /// whenever the screen was closed after an error: each time, somebody else's right to draw there
    /// may have changed. 0 until the first of these. A view that is refused doesn't count.
    pub fn view_changes(&self) -> u32 {
        self.worker.lock_shared().view_changes
    }

    /// Takes the picture away and begins to give the screen back, without waiting for it. Final:
    /// for a new picture, start a new `TopScreen` once this one [`is_stopped`](Self::is_stopped).
    pub fn begin_stop(&mut self) {
        self.worker.begin_stop();
    }

    /// Returns `true` once the worker thread has given the screen back, or gave up by itself.
    /// Dropping the `TopScreen` doesn't wait any more then.
    pub fn is_stopped(&self) -> bool {
        self.worker.is_stopped()
    }

    /// Dropping the screen waits for the worker until `deadline` at most, instead of 2 seconds.
    pub fn set_drop_deadline(&mut self, deadline: Instant) {
        self.worker.drop_deadline = Some(deadline);
    }

    /// Returns `true` if the worker thread has made no progress for longer than `limit`.
    pub fn is_stuck(&self, limit: Duration) -> bool {
        self.worker.is_stuck(limit)
    }

    /// Returns a human-readable degraded reason, or `None` when healthy.
    pub fn health(&self) -> Option<String> {
        self.worker.health()
    }
}

/// Non-blocking handle to the GLES2 touchscreen worker thread (thin wrapper over the shared
/// screen worker, backed by Wayland + EGL on the unit).
///
/// Never blocks the caller's main loop on `dlopen`, `wl_display_roundtrip`, shader compilation,
/// NV12 texture upload, or `eglSwapBuffers`.
pub struct TouchScreen {
    worker: ScreenWorker,
}

impl TouchScreen {
    /// Starts the real unit GLES2 touchscreen worker thread (`wl_ivi` + `wl_egl_window`).
    #[cfg(all(target_os = "linux", feature = "top-screen"))]
    pub fn start(surface_name: impl Into<String>, width: i32, height: i32) -> Self {
        let name = surface_name.into();
        let timings = WorkerTimings {
            poll_interval: Duration::from_millis(16),
            repeat_after: None,
            ..WorkerTimings::DEFAULT
        };
        Self::start_with(
            (width.max(1) as u32, height.max(1) as u32),
            move || crate::wayland_egl::WaylandEglBackend::open(&name, width, height),
            timings,
        )
    }

    #[cfg_attr(not(any(test, all(target_os = "linux", feature = "top-screen"))), allow(dead_code))]
    pub(crate) fn start_with<B, F>(
        size: (u32, u32),
        open_backend: F,
        timings: WorkerTimings,
    ) -> Self
    where
        B: TopBackend,
        F: Fn() -> Result<B, TopScreenError> + Send + 'static,
    {
        Self { worker: ScreenWorker::start("touch-screen", size, open_backend, timings) }
    }

    /// Opens (`true`) or closes (`false`) the touchscreen Wayland/EGL surface. Never blocks.
    pub fn set_open(&self, open: bool) {
        self.worker.set_view(if open { TopView::Full } else { TopView::Hidden });
    }

    /// Returns `true` once the worker has finished hiding/destroying the touchscreen surface.
    pub fn is_hidden(&self) -> bool {
        self.worker.is_hidden()
    }

    /// Returns `true` when the touchscreen surface is currently open and ready to accept frames.
    pub fn can_draw(&self) -> bool {
        self.worker.canvas_size().is_some()
    }

    /// Records the UI overlay and optional NV12 video frame and hands them to the worker thread
    /// without blocking. Returns `true` if handed over.
    pub fn draw(&mut self, video: Option<Nv12Frame>, f: impl FnOnce(&mut Canvas)) -> bool {
        self.worker.draw_frame(video, f)
    }

    /// Hands an already-recorded [`crate::Picture`] and optional NV12 video frame to the worker
    /// thread without blocking. Returns `true` if handed over.
    pub fn present_picture(&mut self, video: Option<Nv12Frame>, picture: &crate::Picture) -> bool {
        self.draw(video, |dst| *dst = picture.canvas().clone())
    }

    /// Withdraws any pending or waiting video frame immediately (even while covered) so an old
    /// video frame can never be shown when uncovered.
    pub fn clear_video(&self) {
        self.worker.clear_video();
    }

    /// Drains any raw touch events received by the worker since the last call.
    pub fn take_touches(&self) -> Vec<ScreenTouch> {
        std::mem::take(&mut self.worker.lock_shared().touches)
    }

    /// Returns the most recent CPU-side handover timing, if a frame was presented since last call.
    pub fn take_timing(&self) -> Option<SubmitTiming> {
        self.worker.lock_shared().last_timing.take()
    }

    /// Returns `true` if the worker thread has made no progress for longer than `limit` (only
    /// detected while the worker is inside a blocking backend call).
    pub fn is_stuck(&self, limit: Duration) -> bool {
        self.worker.is_stuck(limit)
    }

    /// Returns `true` if the worker thread has exited permanently.
    pub fn is_stopped(&self) -> bool {
        self.worker.is_stopped()
    }

    /// Dropping the screen waits for the worker until `deadline` at most, instead of 2 seconds.
    pub fn set_drop_deadline(&mut self, deadline: Instant) {
        self.worker.drop_deadline = Some(deadline);
    }

    /// Returns a human-readable degraded status, or `None` when healthy.
    pub fn health(&self) -> Option<String> {
        self.worker.health()
    }
}

#[cfg_attr(not(any(test, all(target_os = "linux", feature = "top-screen"))), allow(dead_code))]
struct WorkerStoppedGuard(Arc<(Mutex<Shared>, Condvar)>);

impl Drop for WorkerStoppedGuard {
    fn drop(&mut self) {
        let mut s = self.0.0.lock().unwrap_or_else(|e| e.into_inner());
        s.stopped = true;
        self.0.1.notify_all();
    }
}

/// Active backend session owned by the worker thread; replaced as a whole on reopening.
#[cfg_attr(not(any(test, all(target_os = "linux", feature = "top-screen"))), allow(dead_code))]
struct Session<B: TopBackend> {
    backend: B,
    applied: Option<TopView>,
    /// The applied view doesn't count as a change yet: nobody has allowed us to draw in it.
    change_uncounted: bool,
    last_epoch: Option<u64>,
    disallowed_since: Option<Instant>,
    apply_retry_after: Instant,
    apply_backoff: Duration,
    present_errors: u32,
    /// A picture was presented since the screen was last hidden.
    picture_up: bool,
}

#[cfg_attr(not(any(test, all(target_os = "linux", feature = "top-screen"))), allow(dead_code))]
impl<B: TopBackend> Session<B> {
    fn new(backend: B, apply_backoff_min: Duration) -> Self {
        Self {
            backend,
            applied: None,
            change_uncounted: false,
            last_epoch: None,
            disallowed_since: None,
            apply_retry_after: Instant::now(),
            apply_backoff: apply_backoff_min,
            present_errors: 0,
            picture_up: false,
        }
    }

    fn apply_view(&mut self, view: TopView) -> Result<(), TopScreenError> {
        if view == TopView::Hidden && std::mem::take(&mut self.picture_up) {
            // Without permission somebody else draws there already. Hiding matters more than the
            // black frame, so it isn't tried again either.
            let _ = self.backend.blank();
        }
        self.backend.apply_view(view)
    }

    fn reset_apply_backoff(&mut self, apply_backoff_min: Duration) {
        self.apply_retry_after = Instant::now();
        self.apply_backoff = apply_backoff_min;
    }
}

/// Worker thread state machine: owns the backend [`Session`], keeps `wanted` and `applied` apart,
/// forgets stale pictures whenever the screen is hidden or the epoch advances, publishes state in
/// one place per round, and never holds the `Shared` lock while calling or dropping the backend.
#[cfg_attr(not(any(test, all(target_os = "linux", feature = "top-screen"))), allow(dead_code))]
fn worker_loop<B, F>(shared: Arc<(Mutex<Shared>, Condvar)>, open_backend: F, timings: WorkerTimings)
where
    B: TopBackend,
    F: Fn() -> Result<B, TopScreenError>,
{
    let _stopped_guard = WorkerStoppedGuard(Arc::clone(&shared));
    let (lock, cvar) = &*shared;
    let mut session: Option<Session<B>> = None;
    let mut latest_canvas: Option<Canvas> = None;
    let mut latest_video: Option<Nv12Frame> = None;
    let mut shown_canvas: Option<Canvas> = None;
    let mut shown_video_id: Option<u64> = None;
    let mut shown_at = Instant::now();
    let mut last_video_clear_gen: u64 = 0;
    let mut touch_buf: Vec<ScreenTouch> = Vec::new();
    let mut last_timing: Option<SubmitTiming> = None;
    let mut last_wanted = TopView::Hidden;
    let mut degraded: Option<String> = None;
    let mut unrecoverable_degraded = false;
    let mut open_retry_after = Instant::now();
    let mut open_backoff = timings.reopen_backoff_min;
    let mut reopens: u32 = 0;
    let mut view_changes: u32 = 0;

    let recycle = |buf: Option<Canvas>| {
        if let Some(b) = buf {
            lock.lock().unwrap_or_else(|e| e.into_inner()).spare = b;
        }
    };
    let forget_pictures = |latest: &mut Option<Canvas>,
                           latest_vid: &mut Option<Nv12Frame>,
                           shown: &mut Option<Canvas>,
                           shown_vid: &mut Option<u64>| {
        recycle(latest.take().or_else(|| shown.take()));
        *shown = None;
        *latest_vid = None;
        *shown_vid = None;
    };

    loop {
        // 1. Pull latest wanted view, video-clear generation & pending picture.
        let (wanted, wanted_size, shutdown) = {
            let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
            s.last_heartbeat = Instant::now();
            if s.video_clear_gen != last_video_clear_gen {
                last_video_clear_gen = s.video_clear_gen;
                // Drop any unsent video frame, but keep `shown_video_id` as what is currently on
                // screen so a subsequent `draw(None, same_canvas)` still presents a blank frame!
                latest_video = None;
            }
            if let Some(new_frame) = s.pending.take() {
                if let Some(old_latest) = latest_canvas.replace(new_frame.canvas) {
                    s.spare = old_latest;
                }
                latest_video = new_frame.video;
            }
            (s.wanted, s.view_size(s.wanted), s.shutdown)
        };

        if shutdown {
            if let Some(mut sess) = session.take() {
                if sess.applied != Some(TopView::Hidden) {
                    let _ = sess.apply_view(TopView::Hidden);
                }
                drop(sess);
            }
            return;
        }

        // A new wish never waits for an old apply_view backoff pause.
        if wanted != last_wanted {
            last_wanted = wanted;
            if let Some(ref mut sess) = session {
                sess.reset_apply_backoff(timings.apply_backoff_min);
            }
        }

        // 2. Open backend session if needed.
        if session.is_none() && !unrecoverable_degraded && Instant::now() >= open_retry_after {
            match open_backend() {
                Ok(b) => {
                    session = Some(Session::new(b, timings.apply_backoff_min));
                    if wanted == TopView::Hidden {
                        degraded = None;
                    }
                    lock.lock().unwrap_or_else(|e| e.into_inner()).openings += 1;
                    // Opening takes seconds. The wish may be another one by now, or the end.
                    continue;
                }
                Err(TopScreenError::CannotReinit) => {
                    let _ = writeln!(
                        std::io::stderr(),
                        "nac-draw: graphics backend cannot re-initialize; stopping worker for restart"
                    );
                    let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
                    s.can_draw = false;
                    s.degraded = Some(TopScreenError::CannotReinit.to_string());
                    return;
                }
                Err(err) => {
                    degraded = Some(err.to_string());
                    if err.is_unrecoverable() {
                        unrecoverable_degraded = true;
                    } else {
                        open_retry_after = Instant::now() + open_backoff;
                        open_backoff = (open_backoff * 2).min(timings.reopen_backoff_max);
                    }
                }
            }
        }

        // 3. Step active session: poll events, reconcile view, monitor permission, and present.
        let mut can_draw = false;
        let mut need_reopen = false;

        if let Some(ref mut sess) = session {
            if let Err(err) = sess.backend.poll_events(&mut touch_buf) {
                degraded = Some(err.to_string());
                need_reopen = true;
            }

            if !need_reopen
                && sess.applied != Some(wanted)
                && Instant::now() >= sess.apply_retry_after
            {
                match sess.apply_view(wanted) {
                    Ok(()) => {
                        sess.applied = Some(wanted);
                        sess.change_uncounted = true;
                        sess.disallowed_since = None;
                        sess.reset_apply_backoff(timings.apply_backoff_min);
                        forget_pictures(
                            &mut latest_canvas,
                            &mut latest_video,
                            &mut shown_canvas,
                            &mut shown_video_id,
                        );
                        // For a visible view, only a successful `present` clears `degraded` so
                        // health never flaps while permission is still missing.
                        if wanted == TopView::Hidden {
                            degraded = None;
                        }
                    }
                    Err(err) => {
                        sess.applied = None;
                        sess.disallowed_since = None;
                        forget_pictures(
                            &mut latest_canvas,
                            &mut latest_video,
                            &mut shown_canvas,
                            &mut shown_video_id,
                        );
                        degraded = Some(err.to_string());
                        sess.apply_retry_after = Instant::now() + sess.apply_backoff;
                        sess.apply_backoff =
                            (sess.apply_backoff * 2).min(timings.apply_backoff_max);
                    }
                }
            }

            if !need_reopen && sess.applied == Some(wanted) {
                let (allowed, epoch) = sess.backend.rendering_state();
                if sess.last_epoch != Some(epoch) {
                    sess.last_epoch = Some(epoch);
                    forget_pictures(
                        &mut latest_canvas,
                        &mut latest_video,
                        &mut shown_canvas,
                        &mut shown_video_id,
                    );
                }

                // A refused view is applied again and again, which changes nothing for others.
                if (allowed || wanted == TopView::Hidden)
                    && std::mem::take(&mut sess.change_uncounted)
                {
                    view_changes = view_changes.saturating_add(1);
                }

                if wanted != TopView::Hidden && !allowed {
                    let since = *sess.disallowed_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= timings.permission_timeout {
                        sess.applied = None;
                        sess.disallowed_since = None;
                        sess.reset_apply_backoff(timings.apply_backoff_min);
                        degraded =
                            Some("window manager has not granted rendering permission".into());
                    }
                } else {
                    sess.disallowed_since = None;
                }

                can_draw = wanted != TopView::Hidden && sess.applied == Some(wanted) && allowed;
                if !can_draw {
                    forget_pictures(
                        &mut latest_canvas,
                        &mut latest_video,
                        &mut shown_canvas,
                        &mut shown_video_id,
                    );
                } else if let Some(ref canvas) = latest_canvas
                    && wanted_size == Some(canvas.pixel_size())
                {
                    let cur_vid_id = latest_video.as_ref().map(|v| v.id);
                    let unchanged =
                        shown_canvas.as_ref() == Some(canvas) && shown_video_id == cur_vid_id;
                    // The navigation can draw one more map after it was told to stop. The apps
                    // hand their picture over at every step, so it is here when its time comes.
                    let repeat = timings.repeat_after.is_some_and(|t| shown_at.elapsed() >= t);
                    if unchanged && !repeat {
                        recycle(latest_canvas.take());
                        latest_video = None;
                    } else {
                        let frame = ScreenFrame { video: latest_video.as_ref(), canvas };
                        match sess.backend.present(&frame) {
                            Ok(timing) => {
                                sess.present_errors = 0;
                                sess.picture_up = true;
                                open_backoff = timings.reopen_backoff_min;
                                degraded = None;
                                last_timing = Some(timing);
                                shown_video_id = cur_vid_id;
                                shown_at = Instant::now();
                                latest_video = None;
                                let presented = latest_canvas.take();
                                recycle(std::mem::replace(&mut shown_canvas, presented));
                            }
                            Err(TopScreenError::FrameBusy) => {
                                // Compositor frame callback not yet fired (e.g. window covered);
                                // keep latest frame pending without counting as an error.
                            }
                            Err(TopScreenError::PermissionLost) => {
                                forget_pictures(
                                    &mut latest_canvas,
                                    &mut latest_video,
                                    &mut shown_canvas,
                                    &mut shown_video_id,
                                );
                                can_draw = false;
                            }
                            Err(err) => {
                                sess.present_errors = sess.present_errors.saturating_add(1);
                                degraded = Some(err.to_string());
                                if sess.present_errors >= 3 {
                                    need_reopen = true;
                                }
                            }
                        }
                    }
                }
            }
        }

        // 4. Publish `can_draw`, `hidden_done`, `degraded`, touches, timing, and heartbeat in ONE
        //    place per round, BEFORE any blocking backend drop so the main loop never waits!
        let hidden_done = wanted == TopView::Hidden
            && session.as_ref().is_none_or(|sess| sess.applied == Some(TopView::Hidden));
        {
            let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
            s.can_draw = can_draw && !need_reopen;
            s.view_changes = view_changes;
            s.session_open = session.is_some() && !need_reopen;
            s.hidden_done = hidden_done && s.wanted == TopView::Hidden;
            s.degraded = degraded.clone();
            if !touch_buf.is_empty() {
                s.touches.append(&mut touch_buf);
            }
            if let Some(t) = last_timing.take() {
                s.last_timing = Some(t);
            }
            s.last_heartbeat = Instant::now();
        }

        if need_reopen {
            forget_pictures(
                &mut latest_canvas,
                &mut latest_video,
                &mut shown_canvas,
                &mut shown_video_id,
            );
            drop(session.take());
            view_changes = view_changes.saturating_add(1);
            if reopens >= MAX_REOPENS {
                // Not `eprintln!`, which panics while the journal restarts.
                let _ = writeln!(
                    std::io::stderr(),
                    "nac-draw: screen reopened {MAX_REOPENS} times; stopping worker for restart"
                );
                return;
            }
            reopens += 1;
            open_retry_after = Instant::now() + open_backoff;
            open_backoff = (open_backoff * 2).min(timings.reopen_backoff_max);
        }

        // 5. Wait briefly for the next frame, view change, or poll interval.
        let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
        s.last_heartbeat = Instant::now();
        if !s.shutdown && s.pending.is_none() && s.wanted == wanted {
            let _ = cvar.wait_timeout(s, timings.poll_interval);
        }
    }
}

/// On-unit helper for comparing `CpuRenderer` against `GlesRenderer` directly on the live EGL
/// context (used by `examples/top_dashboard.rs --compare-dir`).
#[cfg(all(target_os = "linux", feature = "cpu", feature = "top-screen"))]
#[doc(hidden)]
pub fn compare_cpu_and_gles_on_unit(
    width: u32,
    height: u32,
    draw: impl Fn(&mut Canvas),
) -> Result<(crate::Frame, crate::Frame), String> {
    let mut cpu = crate::CpuRenderer::new();
    let mut pic = crate::Picture::new();
    pic.record(width, height, &draw);
    let cpu_frame = cpu.render(&pic).map_err(|e| e.to_string())?;
    let mut backend = crate::window_manager::UnitTopBackend::open().map_err(|e| e.to_string())?;
    let gles_frame = backend.render_and_readback(pic.canvas()).map_err(|e| e.to_string())?;
    drop(backend);
    Ok((cpu_frame, gles_frame))
}

/// On-unit helper for comparing a GLES2-rendered NV12 frame against the pure-Rust reference
/// conversion on the live touchscreen EGL context.
#[cfg(all(target_os = "linux", feature = "cpu", feature = "top-screen"))]
#[doc(hidden)]
pub fn compare_nv12_on_unit(
    surface_name: &str,
    width: i32,
    height: i32,
    frame: &Nv12Frame,
) -> Result<(crate::Frame, crate::Frame), String> {
    let ref_frame = frame.to_reference_rgba().map_err(str::to_owned)?;
    let mut backend = crate::wayland_egl::WaylandEglBackend::open(surface_name, width, height)
        .map_err(|e| e.to_string())?;
    let empty = Canvas::new(width.max(1) as u32, height.max(1) as u32);
    let gles_frame = backend.render_nv12_and_readback(frame, &empty).map_err(|e| e.to_string())?;
    drop(backend);
    Ok((ref_frame, gles_frame))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{
        MAX_REOPENS, ScreenFrame, ScreenTouch, TopBackend, TopScreen, TopScreenError, TopView,
        TouchScreen, WorkerTimings,
    };
    use crate::{Color, Nv12Frame, Shape, SubmitTiming};

    const WHITE: Color = Color::rgb(0xff_ff_ff);

    /// `(x, y, width, height)`.
    type Rect = (u32, u32, u32, u32);

    struct MockControl {
        allowed: AtomicBool,
        epoch: AtomicU64,
        apply_fail_count: AtomicUsize,
        present_fail_count: AtomicUsize,
        permission_lost_count: AtomicUsize,
        apply_delay_ms: AtomicU64,
        drop_delay_ms: AtomicU64,
        drop_started: AtomicBool,
        grant_on_apply: AtomicBool,
        present_calls: AtomicUsize,
        open_calls: AtomicUsize,
        applied_views: Mutex<Vec<TopView>>,
        open_delay_ms: AtomicU64,
        /// How long the thread's own cleanup takes after the worker has ended.
        thread_cleanup_ms: AtomicU64,
        /// The screen shows a picture of ours, as it goes on doing after it was hidden.
        picture_up: AtomicBool,
        blanks: AtomicUsize,
        /// Id and destination of each video frame presented.
        videos: Mutex<Vec<(u64, Rect)>>,
    }

    impl MockControl {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                allowed: AtomicBool::new(true),
                epoch: AtomicU64::new(1),
                apply_fail_count: AtomicUsize::new(0),
                present_fail_count: AtomicUsize::new(0),
                permission_lost_count: AtomicUsize::new(0),
                apply_delay_ms: AtomicU64::new(0),
                drop_delay_ms: AtomicU64::new(0),
                drop_started: AtomicBool::new(false),
                grant_on_apply: AtomicBool::new(false),
                present_calls: AtomicUsize::new(0),
                open_calls: AtomicUsize::new(0),
                applied_views: Mutex::new(Vec::new()),
                open_delay_ms: AtomicU64::new(0),
                thread_cleanup_ms: AtomicU64::new(0),
                picture_up: AtomicBool::new(false),
                blanks: AtomicUsize::new(0),
                videos: Mutex::new(Vec::new()),
            })
        }

        fn set_allowed(&self, allowed: bool) {
            self.allowed.store(allowed, Ordering::Release);
            self.epoch.fetch_add(1, Ordering::Release);
        }
    }

    struct MockBackend {
        ctl: Arc<MockControl>,
    }

    impl Drop for MockBackend {
        fn drop(&mut self) {
            let delay = self.ctl.drop_delay_ms.load(Ordering::Acquire);
            if delay > 0 {
                self.ctl.drop_started.store(true, Ordering::Release);
                thread::sleep(Duration::from_millis(delay));
            }
        }
    }

    impl TopBackend for MockBackend {
        fn rendering_state(&self) -> (bool, u64) {
            (self.ctl.allowed.load(Ordering::Acquire), self.ctl.epoch.load(Ordering::Acquire))
        }

        fn apply_view(&mut self, view: TopView) -> Result<(), TopScreenError> {
            let delay = self.ctl.apply_delay_ms.load(Ordering::Acquire);
            if delay > 0 {
                thread::sleep(Duration::from_millis(delay));
            }
            if self
                .ctl
                .apply_fail_count
                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
                .is_ok()
            {
                return Err(TopScreenError::WindowManager { call: "WM_SetVisibility", code: 0 });
            }
            self.ctl.applied_views.lock().unwrap().push(view);
            if view != TopView::Hidden && self.ctl.grant_on_apply.load(Ordering::Acquire) {
                self.ctl.set_allowed(true);
            }
            Ok(())
        }

        fn present(&mut self, frame: &ScreenFrame<'_>) -> Result<SubmitTiming, TopScreenError> {
            if self
                .ctl
                .permission_lost_count
                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
                .is_ok()
            {
                return Err(TopScreenError::PermissionLost);
            }
            if self
                .ctl
                .present_fail_count
                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
                .is_ok()
            {
                return Err(TopScreenError::Egl { call: "eglSwapBuffers", error: 0x300e });
            }
            if let Some(video) = frame.video {
                self.ctl.videos.lock().unwrap().push((video.id, video.dest));
            }
            self.ctl.present_calls.fetch_add(1, Ordering::AcqRel);
            self.ctl.picture_up.store(true, Ordering::Release);
            Ok(SubmitTiming::default())
        }

        fn blank(&mut self) -> Result<(), TopScreenError> {
            let hidden = self.ctl.applied_views.lock().unwrap().last() == Some(&TopView::Hidden);
            assert!(!hidden, "black must be drawn before hiding");
            self.ctl.blanks.fetch_add(1, Ordering::AcqRel);
            self.ctl.picture_up.store(false, Ordering::Release);
            Ok(())
        }
    }

    /// Runs when its thread ends, as the graphics library's own cleanup does.
    struct ThreadCleanup(Cell<u64>);

    impl Drop for ThreadCleanup {
        fn drop(&mut self) {
            thread::sleep(Duration::from_millis(self.0.get()));
        }
    }

    thread_local! {
        static THREAD_CLEANUP: ThreadCleanup = const { ThreadCleanup(Cell::new(0)) };
    }

    /// How long a test waits for the worker: far longer than it needs, as a busy PC can be slow.
    const PATIENCE: Duration = Duration::from_secs(20);

    fn wait_until(timeout: Duration, cond: impl Fn() -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if cond() {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        false
    }

    #[test]
    fn top_view_decodes_can_0x2d7_with_popup_as_hidden() {
        assert_eq!(TopView::from_can_mode(0), TopView::Hidden);
        assert_eq!(TopView::from_can_mode(1), TopView::Full);
        assert_eq!(TopView::from_can_mode(2), TopView::Hidden);
        assert_eq!(TopView::from_can_mode(3), TopView::Half);
        assert_eq!(TopView::from_can_mode(4), TopView::Hidden);
        assert_eq!(TopView::Full.size(), Some((768, 400)));
        assert_eq!(TopView::Half.size(), Some((384, 400)));
        assert_eq!(TopView::Hidden.size(), None);
    }

    #[test]
    fn refused_view_retries_without_reopening_and_new_wish_resets_backoff() {
        let ctl = MockControl::new();
        ctl.apply_fail_count.store(4, Ordering::Release);

        let ctl2 = Arc::clone(&ctl);
        let mut screen = TopScreen::start_with(
            move || {
                ctl2.open_calls.fetch_add(1, Ordering::AcqRel);
                Ok(MockBackend { ctl: Arc::clone(&ctl2) })
            },
            WorkerTimings::DEFAULT,
        );

        screen.set_view(TopView::Full);
        assert!(wait_until(Duration::from_secs(5), || screen.canvas_size() == Some((768, 400))));
        assert_eq!(ctl.open_calls.load(Ordering::Acquire), 1);

        // Requesting Hidden stops drawing immediately even before worker finishes applying.
        ctl.apply_fail_count.store(1, Ordering::Release);
        screen.set_view(TopView::Hidden);
        assert_eq!(screen.canvas_size(), None);
        assert!(!screen.draw(|c| c.fill(Shape::circle((10.0, 10.0), 5.0), WHITE)));

        assert!(wait_until(PATIENCE, || {
            ctl.applied_views.lock().unwrap().last() == Some(&TopView::Hidden)
        }));
        assert_eq!(ctl.open_calls.load(Ordering::Acquire), 1);
    }

    #[test]
    fn hidden_or_epoch_change_forgets_old_picture_never_replaying_stale_data() {
        let ctl = MockControl::new();
        let ctl2 = Arc::clone(&ctl);
        let mut screen = TopScreen::start_with(
            move || Ok(MockBackend { ctl: Arc::clone(&ctl2) }),
            WorkerTimings::DEFAULT,
        );

        screen.set_view(TopView::Full);
        assert!(wait_until(PATIENCE, || screen.canvas_size().is_some()));

        assert!(screen.draw(|c| c.fill(Shape::circle((100.0, 100.0), 40.0), WHITE)));
        assert!(wait_until(PATIENCE, || { ctl.present_calls.load(Ordering::Acquire) == 1 }));

        assert!(screen.draw(|c| c.fill(Shape::circle((100.0, 100.0), 40.0), WHITE)));
        thread::sleep(Duration::from_millis(120));
        assert_eq!(ctl.present_calls.load(Ordering::Acquire), 1);

        ctl.set_allowed(false);
        assert!(wait_until(PATIENCE, || screen.canvas_size().is_none()));
        ctl.set_allowed(true);
        assert!(wait_until(PATIENCE, || screen.canvas_size().is_some()));
        thread::sleep(Duration::from_millis(120));
        assert_eq!(ctl.present_calls.load(Ordering::Acquire), 1);

        assert!(screen.draw(|c| c.fill(Shape::circle((100.0, 100.0), 40.0), WHITE)));
        assert!(wait_until(PATIENCE, || { ctl.present_calls.load(Ordering::Acquire) == 2 }));
    }

    #[test]
    fn lost_permission_stays_degraded_across_timeouts_until_present_succeeds() {
        let ctl = MockControl::new();
        ctl.allowed.store(false, Ordering::Release);
        let ctl2 = Arc::clone(&ctl);
        let mut screen = TopScreen::start_with(
            move || Ok(MockBackend { ctl: Arc::clone(&ctl2) }),
            WorkerTimings {
                permission_timeout: Duration::from_millis(100),
                ..WorkerTimings::DEFAULT
            },
        );

        screen.set_view(TopView::Full);
        // Wait until the first permission timeout triggers degraded health.
        assert!(wait_until(PATIENCE, || screen.health().is_some()));

        // While permission stays away across several timeouts, `health()` must stay `Some(...)`
        // continuously without flapping back to `None` after re-applying Full!
        assert!(wait_until(PATIENCE, || {
            assert!(
                screen.health().is_some(),
                "health() flapped to None while permission was still missing"
            );
            ctl.applied_views.lock().unwrap().iter().filter(|&&v| v == TopView::Full).count() >= 3
        }));

        // Once permission returns and a picture is presented, `health()` clears to `None`.
        ctl.grant_on_apply.store(true, Ordering::Release);
        assert!(wait_until(PATIENCE, || screen.canvas_size().is_some()));
        assert!(screen.draw(|c| c.fill(Shape::circle((50.0, 50.0), 20.0), WHITE)));
        assert!(wait_until(PATIENCE, || {
            ctl.present_calls.load(Ordering::Acquire) == 1 && screen.health().is_none()
        }));
    }

    #[test]
    fn permission_lost_mid_frame_does_not_reopen_or_mark_shown() {
        let ctl = MockControl::new();
        // Return PermissionLost 4 times (> 3): must NOT trigger backend reopen.
        ctl.permission_lost_count.store(4, Ordering::Release);
        let ctl2 = Arc::clone(&ctl);
        let mut screen = TopScreen::start_with(
            move || {
                ctl2.open_calls.fetch_add(1, Ordering::AcqRel);
                Ok(MockBackend { ctl: Arc::clone(&ctl2) })
            },
            WorkerTimings::DEFAULT,
        );

        screen.set_view(TopView::Full);
        assert!(wait_until(PATIENCE, || screen.canvas_size().is_some()));

        for _ in 0..4 {
            assert!(wait_until(PATIENCE, || screen.canvas_size().is_some()));
            assert!(screen.draw(|c| c.fill(Shape::circle((50.0, 50.0), 20.0), WHITE)));
            thread::sleep(Duration::from_millis(70));
        }
        assert_eq!(ctl.open_calls.load(Ordering::Acquire), 1);
        assert_eq!(ctl.present_calls.load(Ordering::Acquire), 0);

        // Next draw succeeds and presents even though it's the exact same picture.
        assert!(wait_until(PATIENCE, || screen.canvas_size().is_some()));
        assert!(screen.draw(|c| c.fill(Shape::circle((50.0, 50.0), 20.0), WHITE)));
        assert!(wait_until(PATIENCE, || { ctl.present_calls.load(Ordering::Acquire) == 1 }));
        assert_eq!(ctl.open_calls.load(Ordering::Acquire), 1);
    }

    #[test]
    fn failed_swap_reopens_backend_without_blocking_main_loop_during_slow_drop() {
        let ctl = MockControl::new();
        ctl.present_fail_count.store(3, Ordering::Release);
        ctl.drop_delay_ms.store(350, Ordering::Release);
        let ctl2 = Arc::clone(&ctl);
        let mut screen = TopScreen::start_with(
            move || {
                ctl2.open_calls.fetch_add(1, Ordering::AcqRel);
                Ok(MockBackend { ctl: Arc::clone(&ctl2) })
            },
            WorkerTimings::DEFAULT,
        );

        screen.set_view(TopView::Full);
        assert!(wait_until(PATIENCE, || screen.canvas_size().is_some()));

        assert!(screen.draw(|c| c.fill(Shape::circle((50.0, 50.0), 20.0), WHITE)));
        // Wait until `MockBackend::drop` has ACTUALLY started sleeping!
        assert!(wait_until(PATIENCE, || ctl.drop_started.load(Ordering::Acquire)));

        // Main loop calls MUST return immediately while backend `Drop` is sleeping 350 ms!
        let t0 = Instant::now();
        let _ = screen.is_stuck(Duration::from_secs(10));
        screen.set_view(TopView::Half);
        screen.set_view(TopView::Full);
        let _ = screen.draw(|c| c.fill(Shape::circle((20.0, 20.0), 10.0), WHITE));
        assert!(
            t0.elapsed() < Duration::from_millis(300),
            "main loop blocked for {:?} during backend Drop",
            t0.elapsed()
        );

        ctl.drop_delay_ms.store(0, Ordering::Release);
        assert!(wait_until(PATIENCE, || {
            ctl.open_calls.load(Ordering::Acquire) >= 2 && screen.canvas_size().is_some()
        }));
    }

    #[test]
    fn hung_or_late_window_manager_marks_stuck_without_blocking_main_loop_then_recovers() {
        let ctl = MockControl::new();
        ctl.apply_delay_ms.store(350, Ordering::Release);
        let ctl2 = Arc::clone(&ctl);
        let screen = TopScreen::start_with(
            move || Ok(MockBackend { ctl: Arc::clone(&ctl2) }),
            WorkerTimings::DEFAULT,
        );

        let t0 = Instant::now();
        screen.set_view(TopView::Full);
        assert!(t0.elapsed() < Duration::from_millis(300), "set_view must never block");

        assert!(wait_until(PATIENCE, || screen.is_stuck(Duration::from_millis(100))));

        ctl.apply_delay_ms.store(0, Ordering::Release);
        assert!(wait_until(PATIENCE, || {
            !screen.is_stuck(Duration::from_millis(100)) && screen.canvas_size().is_some()
        }));
    }

    #[test]
    fn unrecoverable_dlopen_error_reports_degraded_and_keeps_heartbeat_alive() {
        let screen = TopScreen::start_with::<MockBackend, _>(
            || {
                Err(TopScreenError::Library {
                    name: "libWindowManagerLib.so",
                    detail: "not found".into(),
                })
            },
            WorkerTimings::DEFAULT,
        );
        assert!(wait_until(PATIENCE, || screen.health().is_some()));
        assert_eq!(screen.canvas_size(), None);
        thread::sleep(Duration::from_millis(150));
        assert!(wait_until(PATIENCE, || !screen.is_stuck(Duration::from_millis(120))));
    }

    #[test]
    fn drop_returns_promptly_when_worker_is_hung_in_window_manager() {
        let ctl = MockControl::new();
        ctl.apply_delay_ms.store(30_000, Ordering::Release);
        let ctl2 = Arc::clone(&ctl);
        let screen = TopScreen::start_with(
            move || Ok(MockBackend { ctl: Arc::clone(&ctl2) }),
            WorkerTimings::DEFAULT,
        );

        screen.set_view(TopView::Full);
        assert!(wait_until(PATIENCE, || screen.is_stuck(Duration::from_millis(80))));

        let t0 = Instant::now();
        drop(screen);
        assert!(
            t0.elapsed() < Duration::from_secs(4),
            "Drop hung for {:?} on stuck worker",
            t0.elapsed()
        );
    }

    fn start_mock(ctl: &Arc<MockControl>) -> TopScreen {
        start_mock_repeating(ctl, None)
    }

    fn start_mock_repeating(ctl: &Arc<MockControl>, repeat_after: Option<Duration>) -> TopScreen {
        let ctl = Arc::clone(ctl);
        TopScreen::start_with(
            move || {
                ctl.open_calls.fetch_add(1, Ordering::AcqRel);
                THREAD_CLEANUP.with(|c| c.0.set(ctl.thread_cleanup_ms.load(Ordering::Acquire)));
                thread::sleep(Duration::from_millis(ctl.open_delay_ms.load(Ordering::Acquire)));
                Ok(MockBackend { ctl: Arc::clone(&ctl) })
            },
            WorkerTimings { repeat_after, ..WorkerTimings::DEFAULT },
        )
    }

    /// An 800x424 film picture placed for the touchscreen.
    fn film(id: u64) -> Nv12Frame {
        Nv12Frame {
            id,
            y: Arc::from(vec![16u8; 800 * 432]),
            uv: Arc::from(vec![128u8; 800 * 216]),
            stride: 800,
            coded_height: 432,
            crop: (0, 0, 800, 424),
            dest: (0, 0, 800, 424),
            color_space: crate::Nv12ColorSpace::Bt601,
        }
    }

    #[test]
    fn view_changes_count_each_view_taken_and_each_closing_after_an_error() {
        let ctl = MockControl::new();
        ctl.apply_delay_ms.store(50, Ordering::Release);
        ctl.apply_fail_count.store(1, Ordering::Release);
        let mut screen = start_mock(&ctl);
        screen.set_view(TopView::Full);
        assert_eq!(screen.view_changes(), 0, "refused or not taken yet");
        assert!(wait_until(PATIENCE, || screen.canvas_size().is_some()));
        let first = screen.view_changes();
        assert_eq!(first as usize, ctl.applied_views.lock().unwrap().len());

        screen.set_view(TopView::Hidden);
        assert!(wait_until(PATIENCE, || screen.view_changes() == first + 1));
        screen.set_view(TopView::Half);
        assert!(wait_until(PATIENCE, || screen.canvas_size().is_some()));
        assert_eq!(screen.view_changes(), first + 2);

        // Three failures in a row close the screen, which is a change of its own.
        ctl.present_fail_count.store(3, Ordering::Release);
        assert!(wait_until(PATIENCE, || screen.canvas_size().is_some()));
        assert!(screen.draw(|c| c.fill(Shape::circle((50.0, 50.0), 20.0), WHITE)));
        assert!(wait_until(PATIENCE, || ctl.open_calls.load(Ordering::Acquire) == 2));
        assert!(wait_until(PATIENCE, || screen.canvas_size().is_some()));
        assert_eq!(screen.view_changes(), first + 4);
    }

    #[test]
    fn view_changes_count_a_refused_view_only_once_it_is_allowed() {
        let ctl = MockControl::new();
        ctl.allowed.store(false, Ordering::Release);
        let ctl2 = Arc::clone(&ctl);
        let screen = TopScreen::start_with(
            move || Ok(MockBackend { ctl: Arc::clone(&ctl2) }),
            WorkerTimings {
                permission_timeout: Duration::from_millis(100),
                ..WorkerTimings::DEFAULT
            },
        );
        let full_times =
            || ctl.applied_views.lock().unwrap().iter().filter(|&&v| v == TopView::Full).count();
        assert!(wait_until(PATIENCE, || screen.view_changes() == 1), "hidden needs no permission");

        screen.set_view(TopView::Full);
        assert!(wait_until(PATIENCE, || {
            assert_eq!(screen.view_changes(), 1);
            full_times() >= 4
        }));

        ctl.set_allowed(true);
        assert!(wait_until(PATIENCE, || screen.canvas_size().is_some()));
        assert_eq!(screen.view_changes(), 2);
        thread::sleep(Duration::from_millis(250));
        assert_eq!(screen.view_changes(), 2);

        // From one visible view to the other, with the permission all along.
        screen.set_view(TopView::Half);
        assert!(wait_until(PATIENCE, || screen.view_changes() == 3));
    }

    #[test]
    fn video_fits_both_views_and_a_paused_picture_comes_back_by_itself() {
        let ctl = MockControl::new();
        let mut screen = start_mock(&ctl);
        let videos = || ctl.videos.lock().unwrap().clone();
        let full = (1, (6, 0, 755, 400));
        let half = (1, (0, 98, 384, 204));

        // The same paused frame all the time, as an app hands it over at every step.
        let mut show_until = |view: TopView, expected: &[_]| {
            screen.set_view(view);
            let start = Instant::now();
            while videos() != expected && start.elapsed() < PATIENCE {
                let _ = screen.draw_video(film(1));
                thread::sleep(Duration::from_millis(5));
            }
            // Repeating it doesn't draw it again.
            for _ in 0..10 {
                let _ = screen.draw_video(film(1));
                thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(videos(), expected, "{view:?}");
        };
        show_until(TopView::Full, &[full]);
        show_until(TopView::Half, &[full, half]);
        show_until(TopView::Hidden, &[full, half]);
        show_until(TopView::Full, &[full, half, full]);
        assert_eq!(ctl.open_calls.load(Ordering::Acquire), 1);
    }

    #[test]
    fn an_unchanged_picture_is_presented_again_after_a_while() {
        const AGAIN: Duration = Duration::from_millis(200);
        let dashboard = |screen: &mut TopScreen| {
            screen.draw(|c| c.fill(Shape::circle((50.0, 50.0), 20.0), WHITE));
        };
        let paused_film = |screen: &mut TopScreen| {
            screen.draw_video(film(1));
        };
        for hand_over in [&dashboard as &dyn Fn(&mut TopScreen), &paused_film] {
            let ctl = MockControl::new();
            let mut screen = start_mock_repeating(&ctl, Some(AGAIN));
            let presented = || ctl.present_calls.load(Ordering::Acquire);
            screen.set_view(TopView::Full);

            // The same picture all the time, as an app hands it over at every step.
            let start = Instant::now();
            while presented() < 3 && start.elapsed() < PATIENCE {
                hand_over(&mut screen);
                thread::sleep(Duration::from_millis(5));
            }
            assert!(presented() >= 3);
            assert!(start.elapsed() >= 2 * AGAIN, "not at every step");
        }
    }

    #[test]
    fn hiding_leaves_one_black_frame_behind_instead_of_the_last_picture() {
        let ctl = MockControl::new();
        let mut screen = start_mock(&ctl);
        let hidden_times =
            || ctl.applied_views.lock().unwrap().iter().filter(|&&v| v == TopView::Hidden).count();
        // The worker hides the screen once when it has opened it. Nothing is up yet.
        assert!(wait_until(PATIENCE, || hidden_times() == 1));
        assert_eq!(ctl.blanks.load(Ordering::Acquire), 0);

        // Twice by the view, as for a pop-up, then by the end.
        for round in 1..=3 {
            screen.set_view(TopView::Full);
            assert!(wait_until(PATIENCE, || screen.canvas_size().is_some()));
            // A dashboard's picture, and a film's.
            if round == 1 {
                assert!(screen.draw(|c| c.fill(Shape::circle((50.0, 50.0), 20.0), WHITE)));
            } else {
                assert!(screen.draw_video(film(round)));
            }
            assert!(wait_until(PATIENCE, || ctl.picture_up.load(Ordering::Acquire)));
            if round < 3 {
                screen.set_view(TopView::Hidden);
            } else {
                screen.begin_stop();
            }
            assert!(wait_until(PATIENCE, || hidden_times() == 1 + round as usize));
            assert!(!ctl.picture_up.load(Ordering::Acquire), "round {round}");
            assert_eq!(ctl.blanks.load(Ordering::Acquire), round as usize);
        }
    }

    #[test]
    fn is_ready_only_once_the_slow_opening_is_over_and_a_picture_would_be_shown() {
        let ctl = MockControl::new();
        ctl.open_delay_ms.store(1_000, Ordering::Release);
        ctl.allowed.store(false, Ordering::Release);
        let screen = start_mock(&ctl);
        assert!(!screen.is_ready(), "still opening");
        assert!(wait_until(PATIENCE, || screen.is_ready()));
        assert_eq!(screen.canvas_size(), None, "hidden");
        assert_eq!(screen.openings(), 1);

        // In a visible view, the window manager has to allow it, too.
        screen.set_view(TopView::Full);
        assert!(!screen.is_ready());
        assert!(wait_until(PATIENCE, || {
            ctl.applied_views.lock().unwrap().last() == Some(&TopView::Full)
        }));
        thread::sleep(Duration::from_millis(120));
        assert!(!screen.is_ready());
        ctl.set_allowed(true);
        assert!(wait_until(PATIENCE, || screen.is_ready()));
        assert!(screen.canvas_size().is_some());
    }

    #[test]
    fn a_stop_during_the_slow_opening_never_shows_the_old_view() {
        let ctl = MockControl::new();
        let ctl2 = Arc::clone(&ctl);
        // The first attempt fails, so that the second one begins with the wish for a visible view.
        let mut screen = TopScreen::start_with(
            move || {
                if ctl2.open_calls.fetch_add(1, Ordering::AcqRel) == 0 {
                    return Err(TopScreenError::AlreadyOpen);
                }
                thread::sleep(Duration::from_millis(500));
                Ok(MockBackend { ctl: Arc::clone(&ctl2) })
            },
            WorkerTimings::DEFAULT,
        );
        screen.set_view(TopView::Full);
        assert!(wait_until(PATIENCE, || ctl.open_calls.load(Ordering::Acquire) == 2));
        screen.begin_stop();
        assert!(wait_until(PATIENCE, || screen.is_stopped()));
        assert_eq!(*ctl.applied_views.lock().unwrap(), [TopView::Hidden]);
    }

    #[test]
    fn a_stopped_screen_is_dropped_without_waiting_for_its_threads_cleanup() {
        let ctl = MockControl::new();
        ctl.thread_cleanup_ms.store(1_000, Ordering::Release);
        let mut screen = start_mock(&ctl);
        assert!(wait_until(PATIENCE, || screen.is_ready()));
        screen.begin_stop();
        assert!(wait_until(PATIENCE, || screen.is_stopped()));
        let t0 = Instant::now();
        drop(screen);
        assert!(t0.elapsed() < Duration::from_millis(500), "waited for the thread's cleanup");
    }

    #[test]
    fn at_the_programs_end_the_threads_cleanup_is_waited_for_until_the_deadline() {
        let drop_time = |cleanup_ms: u64, patience: Duration| {
            let ctl = MockControl::new();
            ctl.thread_cleanup_ms.store(cleanup_ms, Ordering::Release);
            let mut screen = start_mock(&ctl);
            assert!(wait_until(PATIENCE, || screen.is_ready()));
            screen.begin_stop();
            screen.set_drop_deadline(Instant::now() + patience);
            let t0 = Instant::now();
            drop(screen);
            t0.elapsed()
        };
        assert!(drop_time(500, PATIENCE) >= Duration::from_millis(500), "left alone");
        assert!(drop_time(10_000, Duration::from_millis(300)) < Duration::from_secs(5));
    }

    #[test]
    fn begin_stop_hides_the_picture_and_never_waits_for_a_slow_window_manager() {
        let ctl = MockControl::new();
        let mut screen = start_mock(&ctl);
        screen.set_view(TopView::Full);
        assert!(wait_until(PATIENCE, || screen.canvas_size().is_some()));
        assert!(!screen.is_stopped());

        ctl.apply_delay_ms.store(1_500, Ordering::Release);
        let t0 = Instant::now();
        screen.begin_stop();
        assert!(!screen.draw_video(film(1)), "no picture after the stop has begun");
        assert!(!screen.is_stopped(), "still hiding the picture");
        assert!(t0.elapsed() < Duration::from_millis(1_000), "begin_stop waited");

        assert!(wait_until(PATIENCE, || screen.is_stopped()));
        assert_eq!(ctl.applied_views.lock().unwrap().last(), Some(&TopView::Hidden));
    }

    #[test]
    fn drop_waits_for_a_hung_worker_only_until_the_deadline() {
        let ctl = MockControl::new();
        ctl.apply_delay_ms.store(30_000, Ordering::Release);
        let mut screen = start_mock(&ctl);
        screen.set_view(TopView::Full);
        assert!(wait_until(PATIENCE, || screen.is_stuck(Duration::from_millis(80))));

        let t0 = Instant::now();
        screen.set_drop_deadline(t0 + Duration::from_millis(100));
        drop(screen);
        let waited = t0.elapsed();
        assert!(waited >= Duration::from_millis(100), "gave up too early: {waited:?}");
        assert!(waited < Duration::from_millis(1500), "waited past the deadline: {waited:?}");
    }

    #[test]
    fn reopen_cap_stops_worker_after_ten_reopens_so_is_stuck_fires() {
        let ctl = MockControl::new();
        ctl.present_fail_count.store(usize::MAX, Ordering::Release);
        let ctl2 = Arc::clone(&ctl);
        let timings = WorkerTimings {
            poll_interval: Duration::from_millis(5),
            permission_timeout: Duration::from_secs(5),
            reopen_backoff_min: Duration::from_millis(1),
            reopen_backoff_max: Duration::from_millis(2),
            apply_backoff_min: Duration::from_millis(1),
            apply_backoff_max: Duration::from_millis(2),
            repeat_after: None,
        };
        let mut screen = TopScreen::start_with(
            move || {
                ctl2.open_calls.fetch_add(1, Ordering::AcqRel);
                Ok(MockBackend { ctl: Arc::clone(&ctl2) })
            },
            timings,
        );

        screen.set_view(TopView::Full);
        // Feed frames until the worker hits `MAX_REOPENS` and exits.
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            let _ = screen.draw(|c| c.fill(Shape::circle((50.0, 50.0), 20.0), WHITE));
            if screen.is_stuck(Duration::from_millis(80)) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }

        // 1 initial open + MAX_REOPENS (10) reopenings = 11 total opens, then worker stops.
        assert_eq!(ctl.open_calls.load(Ordering::Acquire), (MAX_REOPENS + 1) as usize);
        assert!(screen.is_stuck(Duration::from_millis(80)));
    }

    #[test]
    fn touchscreen_compositor_restart_drops_session_reopens_and_never_replays_stale_frame() {
        struct FakeWlState {
            open_calls: AtomicUsize,
            poll_fail_once: AtomicBool,
            presented_ids: Mutex<Vec<Option<u64>>>,
            reinit_refused: AtomicBool,
        }
        struct FakeWl {
            st: Arc<FakeWlState>,
            open: bool,
            epoch: u64,
        }
        impl TopBackend for FakeWl {
            fn rendering_state(&self) -> (bool, u64) {
                (self.open, self.epoch)
            }
            fn apply_view(&mut self, view: TopView) -> Result<(), TopScreenError> {
                self.open = view != TopView::Hidden;
                self.epoch += 1;
                Ok(())
            }
            fn present(&mut self, frame: &ScreenFrame<'_>) -> Result<SubmitTiming, TopScreenError> {
                self.st.presented_ids.lock().unwrap().push(frame.video.map(|v| v.id));
                Ok(SubmitTiming { upload_us: 100, submit_us: 200 })
            }
            fn poll_events(
                &mut self,
                _touches: &mut Vec<ScreenTouch>,
            ) -> Result<(), TopScreenError> {
                if self.st.poll_fail_once.swap(false, Ordering::AcqRel) {
                    return Err(TopScreenError::Egl { call: "wl_display_read_events", error: -1 });
                }
                Ok(())
            }
        }

        let st = Arc::new(FakeWlState {
            open_calls: AtomicUsize::new(0),
            poll_fail_once: AtomicBool::new(false),
            presented_ids: Mutex::new(Vec::new()),
            reinit_refused: AtomicBool::new(false),
        });
        let st2 = Arc::clone(&st);
        let timings = WorkerTimings {
            poll_interval: Duration::from_millis(5),
            permission_timeout: Duration::from_secs(5),
            reopen_backoff_min: Duration::from_millis(10),
            reopen_backoff_max: Duration::from_millis(20),
            apply_backoff_min: Duration::from_millis(5),
            apply_backoff_max: Duration::from_millis(10),
            repeat_after: None,
        };
        let mut ts = TouchScreen::start_with(
            (800, 425),
            move || {
                let n = st2.open_calls.fetch_add(1, Ordering::AcqRel);
                if n > 0 && st2.reinit_refused.load(Ordering::Acquire) {
                    return Err(TopScreenError::CannotReinit);
                }
                Ok(FakeWl { st: Arc::clone(&st2), open: false, epoch: 1 })
            },
            timings,
        );

        ts.set_open(true);
        assert!(wait_until(PATIENCE, || ts.can_draw()));
        let mk_vid = |id: u64| Nv12Frame {
            id,
            y: Arc::from(vec![16u8; 32 * 16]),
            uv: Arc::from(vec![128u8; 32 * 8]),
            stride: 32,
            coded_height: 16,
            crop: (0, 0, 16, 16),
            dest: (0, 0, 16, 16),
            color_space: crate::Nv12ColorSpace::Bt601,
        };
        assert!(ts.draw(Some(mk_vid(1)), |_| {}));
        // The worker hands the timing over only at the end of its round.
        let timing = SubmitTiming { upload_us: 100, submit_us: 200 };
        assert!(wait_until(PATIENCE, || ts.take_timing() == Some(timing)));
        assert_eq!(*st.presented_ids.lock().unwrap(), vec![Some(1)]);

        // Simulate compositor restart: poll_events fails -> session dropped & reopened.
        st.poll_fail_once.store(true, Ordering::Release);
        assert!(wait_until(PATIENCE, || {
            st.open_calls.load(Ordering::Acquire) >= 2 && ts.can_draw()
        }));
        // Stale frame #1 must NOT have been replayed after reopen.
        thread::sleep(Duration::from_millis(30));
        assert_eq!(*st.presented_ids.lock().unwrap(), vec![Some(1)]);

        // Fresh frame #2 presents cleanly.
        assert!(ts.draw(Some(mk_vid(2)), |_| {}));
        assert!(
            wait_until(PATIENCE, || *st.presented_ids.lock().unwrap() == vec![Some(1), Some(2)])
        );

        // Now simulate Vivante refusing second init after compositor restart -> worker stops cleanly.
        st.reinit_refused.store(true, Ordering::Release);
        st.poll_fail_once.store(true, Ordering::Release);
        assert!(wait_until(PATIENCE, || ts.is_stopped()));
    }

    #[test]
    fn touchscreen_compositor_frozen_marks_stuck_without_blocking_main_loop() {
        let ctl = MockControl::new();
        ctl.apply_delay_ms.store(300, Ordering::Release);
        let ctl2 = Arc::clone(&ctl);
        let ts = TouchScreen::start_with(
            (800, 425),
            move || Ok(MockBackend { ctl: Arc::clone(&ctl2) }),
            WorkerTimings::DEFAULT,
        );

        let t0 = Instant::now();
        ts.set_open(true);
        assert!(t0.elapsed() < Duration::from_millis(100), "set_open must never block");
        assert!(wait_until(PATIENCE, || ts.is_stuck(Duration::from_millis(80))));

        ctl.apply_delay_ms.store(0, Ordering::Release);
        assert!(wait_until(PATIENCE, || !ts.is_stuck(Duration::from_millis(80)) && ts.can_draw()));

        // Hiding does not report `is_hidden()` until `apply_view(Hidden)` completes.
        ctl.apply_delay_ms.store(150, Ordering::Release);
        ts.set_open(false);
        assert!(!ts.is_hidden(), "must not report hidden before apply_view(Hidden) finishes");
        ctl.apply_delay_ms.store(0, Ordering::Release);
        assert!(wait_until(PATIENCE, || ts.is_hidden()));
    }

    #[test]
    fn touchscreen_clear_video_still_presents_blank_frame() {
        struct BlankBackend {
            presented: Arc<Mutex<Vec<Option<u64>>>>,
            open: bool,
        }
        impl TopBackend for BlankBackend {
            fn rendering_state(&self) -> (bool, u64) {
                (self.open, 1)
            }
            fn apply_view(&mut self, view: TopView) -> Result<(), TopScreenError> {
                self.open = view != TopView::Hidden;
                Ok(())
            }
            fn present(&mut self, frame: &ScreenFrame<'_>) -> Result<SubmitTiming, TopScreenError> {
                self.presented.lock().unwrap().push(frame.video.map(|v| v.id));
                Ok(SubmitTiming::default())
            }
            fn poll_events(&mut self, _: &mut Vec<ScreenTouch>) -> Result<(), TopScreenError> {
                Ok(())
            }
        }

        let presented = Arc::new(Mutex::new(Vec::new()));
        let p2 = Arc::clone(&presented);
        let mut ts = TouchScreen::start_with(
            (800, 424),
            move || Ok(BlankBackend { presented: Arc::clone(&p2), open: false }),
            WorkerTimings::DEFAULT,
        );
        ts.set_open(true);
        assert!(wait_until(PATIENCE, || ts.can_draw()));

        let vid = Nv12Frame {
            id: 1,
            y: Arc::from(vec![16u8; 256]),
            uv: Arc::from(vec![128u8; 128]),
            stride: 16,
            coded_height: 16,
            crop: (0, 0, 16, 16),
            dest: (0, 0, 16, 16),
            color_space: crate::Nv12ColorSpace::Bt601,
        };
        assert!(ts.draw(Some(vid), |_| {}));
        assert!(wait_until(PATIENCE, || *presented.lock().unwrap() == vec![Some(1)]));

        // Withdraw video (e.g. the window is covered): `clear_video()` followed by
        // `draw(None, same_empty_canvas)` MUST still call `present(video = None)` to blank!
        ts.clear_video();
        assert!(ts.draw(None, |_| {}));
        assert!(wait_until(PATIENCE, || *presented.lock().unwrap() == vec![Some(1), None]));
    }
}
