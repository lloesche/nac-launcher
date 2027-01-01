//! Pure state machine, hit-testing, and host wrapper for Drive-in's playback controls page.
//!
//! Kept independent of [`nac_app::Canvas`] drawing so every touch target, auto-hide rule,
//! finger-down target lock, seek drag, and self-pause transition is tested deterministically.

use std::time::Duration;

use nac_app::{Point, Touch};

use super::geometry::{Rect, UNIT_BACK};
use super::gesture::{Finger, Gesture};
use crate::player::state::{ActiveLabel, PlaybackError, PlayerState};

/// App back arrow (`[0, 0, 72, 70]`).
pub const BACK_BUTTON: Rect = Rect::new(0.0, 0.0, 72.0, 70.0);
/// Seek bar touch box (`[90, 268, 620, 56]`).
pub const SEEK_BOX: Rect = Rect::new(90.0, 268.0, 620.0, 56.0);
/// Visual seek track X range (`x = 106..692`).
pub const TRACK_LEFT: f32 = 106.0;
pub const TRACK_RIGHT: f32 = 692.0;
/// Centered Play/Pause touch target (`[362, 327, 76, 76]`).
pub const PLAY_PAUSE_BUTTON: Rect = Rect::new(362.0, 327.0, 76.0, 76.0);
/// Centered Resume button (`[307, 183, 186, 58]`).
pub const RESUME_BUTTON: Rect = Rect::new(307.0, 183.0, 186.0, 58.0);
/// Centered Try again button (`[307, 252, 186, 58]`).
pub const RETRY_BUTTON: Rect = Rect::new(307.0, 252.0, 186.0, 58.0);

/// Inactivity timeout before controls auto-hide during active playback.
pub const AUTO_HIDE_DELAY: Duration = Duration::from_secs(4);
/// Spinner step interval (8 frames, 1.2 s per revolution).
pub const SPINNER_STEP: Duration = Duration::from_millis(150);

/// Static metadata shown in the playback page header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaybackInfo {
    pub title: String,
    pub subtitle: Option<String>,
    pub duration_ms: u64,
}

/// Per-tick snapshot of the underlying player and car safety gate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaybackSnapshot {
    pub safe: bool,
    pub state: PlayerState,
    pub position_ms: u64,
    pub has_picture: bool,
}

/// Exact visual screen to draw for the playback controls page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackScreen {
    ParkedOnly,
    Playing,
    Controls { paused: bool, loading: bool, frame: usize, pos_ms: u64, duration_ms: u64 },
    Loading { frame: usize },
    Buffering { frame: usize },
    PhoneCall { pos_ms: u64, duration_ms: u64 },
    Resume { pos_ms: u64, duration_ms: u64, on_black: bool },
    Error { error: PlaybackError },
}

/// Commands emitted by [`PlaybackUi`] for the host (`DriveIn`) to execute on [`Player`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackCommand {
    Back,
    Pause,
    Resume,
    Seek(u64),
    Retry,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TouchTarget {
    Back,
    PlayPause,
    Resume,
    Retry,
    Picture,
    Scrub,
}

/// Pure playback controls UI state machine.
pub struct PlaybackUi {
    info: PlaybackInfo,
    controls_visible: bool,
    hide_in: Duration,
    anim_elapsed: Duration,
    finger: Finger,
    finger_down: bool,
    down_target: Option<TouchTarget>,
    scrub_ms: Option<u64>,
    last_snapshot: PlaybackSnapshot,
}

impl PlaybackUi {
    pub fn new(info: PlaybackInfo, initial_pos_ms: u64, safe: bool) -> Self {
        Self {
            info,
            controls_visible: true,
            hide_in: AUTO_HIDE_DELAY,
            anim_elapsed: Duration::ZERO,
            finger: Finger::default(),
            finger_down: false,
            down_target: None,
            scrub_ms: None,
            last_snapshot: PlaybackSnapshot {
                safe,
                state: PlayerState::Idle,
                position_ms: initial_pos_ms,
                has_picture: false,
            },
        }
    }

    pub fn info(&self) -> &PlaybackInfo {
        &self.info
    }

    /// Advances timers and synchronizes with the latest [`PlaybackSnapshot`].
    pub fn step(&mut self, elapsed: Duration, snapshot: PlaybackSnapshot) {
        let prev_was_running =
            matches!(self.last_snapshot.state, PlayerState::Active(a) if a.runs());

        if !snapshot.safe {
            self.cancel_touch();
        }

        self.anim_elapsed = self.anim_elapsed.saturating_add(elapsed);

        let now_running =
            snapshot.safe && matches!(snapshot.state, PlayerState::Active(a) if a.runs());
        if now_running && !prev_was_running {
            self.hide_in = AUTO_HIDE_DELAY;
        }

        // Never auto-hide while a finger is down (tap or drag).
        if now_running && self.controls_visible && !self.finger_down {
            self.hide_in = self.hide_in.saturating_sub(elapsed);
            if self.hide_in.is_zero() {
                self.controls_visible = false;
            }
        } else if !now_running {
            self.hide_in = AUTO_HIDE_DELAY;
        }

        self.last_snapshot = snapshot;

        // A drag is never cut off by loading/buffering; only cancel if playback left Active or
        // entered a phone call / unsafe state.
        if self.scrub_ms.is_some() && !matches!(self.screen(), PlaybackScreen::Controls { .. }) {
            self.cancel_touch();
        }
    }

    /// Cancels any active touch/scrub (e.g. when the window becomes covered or closed).
    pub fn cancel_touch(&mut self) {
        self.finger = Finger::default();
        self.finger_down = false;
        self.down_target = None;
        self.scrub_ms = None;
    }

    /// Processes a touchscreen event and returns any resulting [`PlaybackCommand`].
    pub fn touch(&mut self, touch: Touch) -> Option<PlaybackCommand> {
        let screen = self.screen();
        match touch {
            Touch::Down { x, y } => {
                let pt = (x as f32, y as f32);
                if UNIT_BACK.contains(pt) {
                    self.cancel_touch();
                    return None;
                }
                self.finger_down = true;
                let target = target_at(screen, pt, self.info.duration_ms > 0);
                self.down_target = target;
                if target == Some(TouchTarget::Scrub) {
                    self.scrub_ms = Some(x_to_ms(pt.0, self.info.duration_ms));
                    self.hide_in = AUTO_HIDE_DELAY;
                    return None;
                }
                let _ = self.finger.feed(touch, false);
                None
            }
            Touch::Move { x, .. } => {
                if self.down_target == Some(TouchTarget::Scrub) {
                    self.scrub_ms = Some(x_to_ms(x as f32, self.info.duration_ms));
                    self.hide_in = AUTO_HIDE_DELAY;
                    return None;
                }
                let _ = self.finger.feed(touch, false);
                None
            }
            Touch::Cancel => {
                self.cancel_touch();
                None
            }
            Touch::Up { .. } => {
                self.finger_down = false;
                let target = self.down_target.take();
                if target == Some(TouchTarget::Scrub) {
                    let pos_ms = self.scrub_ms.take()?;
                    self.hide_in = AUTO_HIDE_DELAY;
                    if !matches!(screen, PlaybackScreen::Controls { .. }) {
                        return None;
                    }
                    let clamped = pos_ms.min(self.info.duration_ms.saturating_sub(1_000));
                    return Some(PlaybackCommand::Seek(clamped));
                }
                let gesture = self.finger.feed(touch, false);
                if !matches!(gesture, Some(Gesture::Tap(_))) {
                    return None;
                }
                let target = target?;
                if !offers_target(screen, target) {
                    return None;
                }
                self.apply_target(screen, target)
            }
        }
    }

    fn apply_target(
        &mut self,
        screen: PlaybackScreen,
        target: TouchTarget,
    ) -> Option<PlaybackCommand> {
        match target {
            TouchTarget::Back => Some(PlaybackCommand::Back),
            TouchTarget::Resume => {
                self.controls_visible = true;
                self.hide_in = AUTO_HIDE_DELAY;
                Some(PlaybackCommand::Resume)
            }
            TouchTarget::Retry => {
                self.controls_visible = true;
                self.hide_in = AUTO_HIDE_DELAY;
                Some(PlaybackCommand::Retry)
            }
            TouchTarget::PlayPause => {
                self.hide_in = AUTO_HIDE_DELAY;
                if matches!(screen, PlaybackScreen::Controls { paused: true, .. }) {
                    Some(PlaybackCommand::Resume)
                } else {
                    Some(PlaybackCommand::Pause)
                }
            }
            TouchTarget::Picture => {
                if matches!(screen, PlaybackScreen::Playing) {
                    self.controls_visible = true;
                    self.hide_in = AUTO_HIDE_DELAY;
                } else if matches!(
                    screen,
                    PlaybackScreen::Controls { paused: false, loading: false, .. }
                ) {
                    self.controls_visible = false;
                }
                None
            }
            TouchTarget::Scrub => None,
        }
    }

    /// Computes the exact screen to render from the current state and snapshot.
    pub fn screen(&self) -> PlaybackScreen {
        let s = &self.last_snapshot;
        if !s.safe {
            return PlaybackScreen::ParkedOnly;
        }
        let duration_ms = self.info.duration_ms;
        let display_pos_ms = self.scrub_ms.unwrap_or(s.position_ms);
        let frame = ((self.anim_elapsed.as_millis() / SPINNER_STEP.as_millis()) % 8) as usize;

        match &s.state {
            PlayerState::Idle => PlaybackScreen::Loading { frame },
            PlayerState::Stopped { error: Some(error) } => PlaybackScreen::Error { error: *error },
            PlayerState::Stopped { error: None } => PlaybackScreen::Resume {
                pos_ms: display_pos_ms,
                duration_ms,
                on_black: !s.has_picture,
            },
            PlayerState::Active(a) => match a.label() {
                ActiveLabel::Paused => PlaybackScreen::Controls {
                    paused: true,
                    loading: false,
                    frame,
                    pos_ms: display_pos_ms,
                    duration_ms,
                },
                ActiveLabel::Call => {
                    PlaybackScreen::PhoneCall { pos_ms: display_pos_ms, duration_ms }
                }
                ActiveLabel::Starting => PlaybackScreen::Loading { frame },
                ActiveLabel::Loading => {
                    if !s.has_picture {
                        PlaybackScreen::Loading { frame }
                    } else if self.controls_visible || self.scrub_ms.is_some() {
                        PlaybackScreen::Controls {
                            paused: false,
                            loading: true,
                            frame,
                            pos_ms: display_pos_ms,
                            duration_ms,
                        }
                    } else {
                        PlaybackScreen::Buffering { frame }
                    }
                }
                ActiveLabel::Playing => {
                    if self.controls_visible || self.scrub_ms.is_some() {
                        PlaybackScreen::Controls {
                            paused: false,
                            loading: false,
                            frame,
                            pos_ms: display_pos_ms,
                            duration_ms,
                        }
                    } else {
                        PlaybackScreen::Playing
                    }
                }
            },
        }
    }
}

fn target_at(screen: PlaybackScreen, pt: Point, can_seek: bool) -> Option<TouchTarget> {
    match screen {
        PlaybackScreen::Playing => Some(TouchTarget::Picture),
        PlaybackScreen::ParkedOnly
        | PlaybackScreen::Loading { .. }
        | PlaybackScreen::Buffering { .. }
        | PlaybackScreen::PhoneCall { .. } => BACK_BUTTON.contains(pt).then_some(TouchTarget::Back),
        PlaybackScreen::Resume { .. } => {
            if BACK_BUTTON.contains(pt) {
                Some(TouchTarget::Back)
            } else if RESUME_BUTTON.contains(pt) {
                Some(TouchTarget::Resume)
            } else {
                None
            }
        }
        PlaybackScreen::Error { .. } => {
            if BACK_BUTTON.contains(pt) {
                Some(TouchTarget::Back)
            } else if RETRY_BUTTON.contains(pt) {
                Some(TouchTarget::Retry)
            } else {
                None
            }
        }
        PlaybackScreen::Controls { paused, loading, .. } => {
            if BACK_BUTTON.contains(pt) {
                Some(TouchTarget::Back)
            } else if can_seek && SEEK_BOX.contains(pt) {
                Some(TouchTarget::Scrub)
            } else if !loading && PLAY_PAUSE_BUTTON.contains(pt) {
                Some(TouchTarget::PlayPause)
            } else if !paused && !loading {
                Some(TouchTarget::Picture)
            } else {
                None
            }
        }
    }
}

fn offers_target(screen: PlaybackScreen, target: TouchTarget) -> bool {
    match (screen, target) {
        // A Back arrow that was visible and hit at Down always counts at Up, even if the screen
        // transitioned back to `Playing` while the finger was down.
        (_, TouchTarget::Back) => true,
        (PlaybackScreen::Resume { .. }, TouchTarget::Resume) => true,
        (PlaybackScreen::Error { .. }, TouchTarget::Retry) => true,
        (PlaybackScreen::Controls { loading: false, .. }, TouchTarget::PlayPause) => true,
        (PlaybackScreen::Playing, TouchTarget::Picture)
        | (PlaybackScreen::Controls { paused: false, loading: false, .. }, TouchTarget::Picture) => {
            true
        }
        (PlaybackScreen::Controls { .. }, TouchTarget::Scrub) => true,
        _ => false,
    }
}

/// Converts a screen X coordinate along the seek track into a clamped timestamp in ms.
pub fn x_to_ms(x: f32, duration_ms: u64) -> u64 {
    if duration_ms == 0 {
        return 0;
    }
    let frac = ((x - TRACK_LEFT) / (TRACK_RIGHT - TRACK_LEFT)).clamp(0.0, 1.0);
    (frac as f64 * duration_ms as f64).round() as u64
}

/// Self-contained playback host shared by `DriveIn` and the live touchscreen probe.
///
/// Owns the [`crate::player::Player`], active [`PlaybackUi`], and latest [`SafetyGate`].
#[cfg(feature = "video-playback")]
#[derive(Default)]
pub struct PlaybackHost {
    player: Option<crate::player::Player>,
    ui: Option<PlaybackUi>,
    last_gate: crate::player::state::SafetyGate,
    /// Item awaiting a server route when opened while disconnected (`connection-error` screen).
    pending_open: Option<(crate::player::stream::PlayItem, PlaybackInfo, u64)>,
}

#[cfg(feature = "video-playback")]
impl PlaybackHost {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_active(&self) -> bool {
        self.ui.is_some()
    }

    pub fn open(
        &mut self,
        http_cfg: nac_http::Config,
        target: crate::player::stream::PlexTarget,
        item: crate::player::stream::PlayItem,
        info: PlaybackInfo,
        offset_ms: u64,
        refresh_token: Option<crate::player::playback::TokenRefresher>,
    ) {
        self.pending_open = None;
        let player = self.player.get_or_insert_with(|| crate::player::Player::new(http_cfg));
        player.on_safety(self.last_gate);
        player.on_picture_visible(true);
        player.start(target, item, offset_ms, refresh_token);
        self.ui = Some(PlaybackUi::new(info, offset_ms, self.last_gate.safe));
    }

    pub fn refresh_target(
        &mut self,
        target: crate::player::stream::PlexTarget,
        refresh_token: Option<crate::player::playback::TokenRefresher>,
    ) {
        if let Some(player) = &mut self.player {
            player.update_target(target, refresh_token);
        }
    }

    pub fn exit(&mut self) {
        if let Some(player) = &mut self.player {
            player.stop();
        }
        self.ui = None;
        self.pending_open = None;
    }

    pub fn cancel_touch(&mut self) {
        if let Some(ui) = &mut self.ui {
            ui.cancel_touch();
        }
    }

    /// Advances playback and returns `true` when playback ended and returned to the library.
    pub fn update(
        &mut self,
        car: &nac_app::Car,
        window: nac_app::Window,
        elapsed: Duration,
    ) -> bool {
        let gate = crate::player::state::SafetyGate::read(car);
        self.last_gate = gate;
        let Some(player) = &mut self.player else {
            return false;
        };
        player.on_safety(gate);
        player.on_picture_visible(window == nac_app::Window::Open && self.ui.is_some());
        player.step();
        let Some(ui) = &mut self.ui else {
            return false;
        };
        if window != nac_app::Window::Open {
            ui.cancel_touch();
        }
        let snap = PlaybackSnapshot {
            safe: gate.safe,
            state: player.state().clone(),
            position_ms: player.position_ms(),
            has_picture: player.current_video_frame().is_some(),
        };
        if matches!(snap.state, PlayerState::Idle) {
            self.ui = None;
            return true;
        }
        ui.step(elapsed, snap);
        false
    }

    /// Processes a touch when playback is active. For [`PlaybackCommand::Resume`] and
    /// [`PlaybackCommand::Retry`], the caller may refresh the server target via
    /// [`Self::refresh_target`] before calling [`Self::resume`].
    pub fn touch(&mut self, touch: Touch) -> Option<PlaybackCommand> {
        let cmd = self.ui.as_mut()?.touch(touch)?;
        match cmd {
            PlaybackCommand::Back => self.exit(),
            PlaybackCommand::Pause => {
                if let Some(p) = &mut self.player {
                    p.pause();
                }
            }
            PlaybackCommand::Seek(ms) => {
                if let Some(p) = &mut self.player {
                    p.seek(ms);
                }
            }
            PlaybackCommand::Resume | PlaybackCommand::Retry => {}
        }
        Some(cmd)
    }

    pub(super) fn open_item<B: super::Backend>(
        &mut self,
        backend: &B,
        item: &crate::plex::Item,
    ) -> bool {
        let subtitle = match item.kind {
            crate::plex::ItemKind::Film => item.number.map(|y| y.to_string()),
            crate::plex::ItemKind::Episode => item.number.map(|e| format!("Episode {e}")),
            _ => None,
        };
        let info =
            PlaybackInfo { title: item.title.clone(), subtitle, duration_ms: item.duration_ms };
        let play_item = crate::player::stream::PlayItem {
            rating_key: item.key.clone(),
            key: format!("/library/metadata/{}", item.key),
            duration_ms: item.duration_ms,
        };
        if let Some(pt) = backend.play_target() {
            self.open(pt.http, pt.target, play_item, info, item.view_offset_ms, pt.refresh);
        } else {
            // No server route yet: open directly on `connection-error` so the user can retry.
            let mut ui = PlaybackUi::new(info.clone(), item.view_offset_ms, true);
            ui.step(
                Duration::ZERO,
                PlaybackSnapshot {
                    safe: true,
                    state: PlayerState::Stopped { error: Some(PlaybackError::Connection) },
                    position_ms: item.view_offset_ms,
                    has_picture: false,
                },
            );
            self.pending_open = Some((play_item, info, item.view_offset_ms));
            self.ui = Some(ui);
        }
        true
    }

    pub(super) fn handle_touch<B: super::Backend>(&mut self, backend: &B, touch: Touch) -> bool {
        let Some(cmd) = self.touch(touch) else {
            return false;
        };
        if matches!(cmd, PlaybackCommand::Resume | PlaybackCommand::Retry) {
            if let Some(pt) = backend.play_target() {
                if let Some((play_item, info, offset_ms)) = self.pending_open.take() {
                    self.open(pt.http, pt.target, play_item, info, offset_ms, pt.refresh);
                } else {
                    self.refresh_target(pt.target, pt.refresh);
                    self.resume();
                }
            } else if self.pending_open.is_none() {
                self.resume();
            }
        }
        cmd == PlaybackCommand::Back
    }

    pub fn resume(&mut self) {
        if let Some(p) = &mut self.player {
            p.resume();
        }
    }

    pub fn draw(&self, canvas: &mut nac_app::Canvas) -> bool {
        let Some(ui) = &self.ui else {
            return false;
        };
        super::playback_draw::draw(canvas, ui.info(), &ui.screen());
        true
    }

    pub fn video_frame(&self) -> Option<nac_draw::Nv12Frame> {
        self.ui.as_ref()?;
        self.player.as_ref()?.current_video_frame().cloned()
    }

    pub fn sound(&mut self, notice: nac_app::SoundNotice) {
        if let Some(player) = &mut self.player {
            player.on_sound(notice);
        }
    }

    pub fn take_sound_request(&mut self) -> Option<bool> {
        self.player.as_mut()?.take_sound_request()
    }

    pub fn metrics(&self) -> Option<crate::player::PlaybackMetrics> {
        self.player.as_ref().map(crate::player::Player::metrics)
    }

    pub fn on_stop(&mut self) {
        if let Some(player) = &mut self.player {
            player.shutdown(std::time::Instant::now() + Duration::from_millis(2500));
        }
    }

    pub fn screen(&self) -> Option<PlaybackScreen> {
        self.ui.as_ref().map(PlaybackUi::screen)
    }

    #[cfg(all(test, feature = "test-decoder"))]
    pub(crate) fn set_player(&mut self, player: crate::player::Player) {
        self.player = Some(player);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player::state::{ActiveState, SoundStatus};

    fn info(duration_ms: u64) -> PlaybackInfo {
        PlaybackInfo {
            title: "Amber Relay".into(),
            subtitle: Some("S2 E2 · The Last Frequency".into()),
            duration_ms,
        }
    }

    fn running_snap(pos_ms: u64) -> PlaybackSnapshot {
        PlaybackSnapshot {
            safe: true,
            state: PlayerState::Active(ActiveState {
                audio_ready: true,
                buffered: true,
                user_paused: false,
                sound: SoundStatus::Playing,
            }),
            position_ms: pos_ms,
            has_picture: true,
        }
    }

    fn tap(ui: &mut PlaybackUi, x: i32, y: i32) -> Option<PlaybackCommand> {
        assert_eq!(ui.touch(Touch::Down { x, y }), None);
        ui.touch(Touch::Up { x, y })
    }

    #[test]
    fn start_shows_controls_and_auto_hides_after_four_seconds() {
        let mut ui = PlaybackUi::new(info(600_000), 10_000, true);
        ui.step(Duration::from_millis(33), running_snap(10_000));
        assert!(matches!(
            ui.screen(),
            PlaybackScreen::Controls { paused: false, loading: false, .. }
        ));
        ui.step(Duration::from_secs(3), running_snap(13_000));
        assert!(matches!(
            ui.screen(),
            PlaybackScreen::Controls { paused: false, loading: false, .. }
        ));
        ui.step(Duration::from_secs(1), running_snap(14_000));
        assert_eq!(ui.screen(), PlaybackScreen::Playing);
    }

    #[test]
    fn sound_asked_shows_loading_never_pause_button() {
        let mut ui = PlaybackUi::new(info(600_000), 0, true);
        ui.step(
            Duration::from_millis(33),
            PlaybackSnapshot {
                safe: true,
                state: PlayerState::Active(ActiveState {
                    audio_ready: true,
                    buffered: true,
                    user_paused: false,
                    sound: SoundStatus::Asked,
                }),
                position_ms: 0,
                has_picture: false,
            },
        );
        // Before any picture has arrived, `Asked` shows the full Loading screen (never controls
        // over black or a pause button).
        assert!(matches!(ui.screen(), PlaybackScreen::Loading { .. }));
        // Tapping Play/Pause while loading must do nothing.
        assert_eq!(tap(&mut ui, 400, 365), None);
        // Back still works while waiting for SOUND ON.
        assert_eq!(tap(&mut ui, 36, 35), Some(PlaybackCommand::Back));
    }

    #[test]
    fn finger_down_locks_target_and_pauses_auto_hide() {
        // Case A: finger down on film -> radio takes over -> finger up must NOT hit Resume.
        let mut ui = PlaybackUi::new(info(600_000), 30_000, true);
        ui.step(Duration::from_millis(33), running_snap(30_000));
        ui.step(Duration::from_secs(5), running_snap(35_000));
        assert_eq!(ui.screen(), PlaybackScreen::Playing);
        assert_eq!(ui.touch(Touch::Down { x: 400, y: 210 }), None);
        ui.step(
            Duration::from_millis(33),
            PlaybackSnapshot {
                safe: true,
                state: PlayerState::Stopped { error: None },
                position_ms: 35_000,
                has_picture: true,
            },
        );
        assert!(matches!(ui.screen(), PlaybackScreen::Resume { on_black: false, .. }));
        assert_eq!(ui.touch(Touch::Up { x: 400, y: 210 }), None);

        // Case B: finger down on Back -> 4 s pass -> controls stay visible -> Up still fires Back.
        let mut ui2 = PlaybackUi::new(info(600_000), 10_000, true);
        ui2.step(Duration::from_millis(33), running_snap(10_000));
        assert_eq!(ui2.touch(Touch::Down { x: 36, y: 35 }), None);
        ui2.step(Duration::from_secs(6), running_snap(16_000));
        assert!(matches!(ui2.screen(), PlaybackScreen::Controls { .. }));
        assert_eq!(ui2.touch(Touch::Up { x: 36, y: 35 }), Some(PlaybackCommand::Back));
    }

    #[test]
    fn tap_playing_reveals_controls_and_tap_background_hides() {
        let mut ui = PlaybackUi::new(info(600_000), 10_000, true);
        ui.step(Duration::from_millis(33), running_snap(10_000));
        ui.step(Duration::from_secs(5), running_snap(15_000));
        assert_eq!(ui.screen(), PlaybackScreen::Playing);

        assert_eq!(tap(&mut ui, 400, 150), None);
        assert!(matches!(ui.screen(), PlaybackScreen::Controls { paused: false, .. }));

        assert_eq!(tap(&mut ui, 400, 150), None);
        assert_eq!(ui.screen(), PlaybackScreen::Playing);
    }

    #[test]
    fn unit_back_corner_is_always_ignored() {
        let mut ui = PlaybackUi::new(info(600_000), 10_000, true);
        ui.step(Duration::from_millis(33), running_snap(10_000));
        ui.step(Duration::from_secs(5), running_snap(15_000));
        assert_eq!(tap(&mut ui, 40, 400), None);
        assert_eq!(ui.screen(), PlaybackScreen::Playing);
    }

    #[test]
    fn pause_never_auto_hides_and_resumes_on_play_tap() {
        let mut ui = PlaybackUi::new(info(600_000), 10_000, true);
        ui.step(Duration::from_millis(33), running_snap(10_000));
        assert_eq!(tap(&mut ui, 400, 365), Some(PlaybackCommand::Pause));

        let paused_snap = PlaybackSnapshot {
            safe: true,
            state: PlayerState::Active(ActiveState {
                audio_ready: true,
                buffered: true,
                user_paused: true,
                sound: SoundStatus::Playing,
            }),
            position_ms: 10_000,
            has_picture: true,
        };
        ui.step(Duration::from_secs(30), paused_snap);
        assert!(matches!(ui.screen(), PlaybackScreen::Controls { paused: true, .. }));
        assert_eq!(tap(&mut ui, 400, 365), Some(PlaybackCommand::Resume));
    }

    #[test]
    fn seek_keeps_timeline_with_spinner_and_drag_is_never_cut_off_by_loading() {
        let mut ui = PlaybackUi::new(info(600_000), 60_000, true);
        ui.step(Duration::from_millis(33), running_snap(60_000));

        // Start dragging seek bar; buffering arrives mid-drag -> drag MUST NOT be cancelled.
        assert_eq!(ui.touch(Touch::Down { x: 200, y: 296 }), None);
        assert_eq!(ui.touch(Touch::Move { x: 399, y: 296 }), None);
        let buffering_snap = PlaybackSnapshot {
            safe: true,
            state: PlayerState::Active(ActiveState {
                audio_ready: true,
                buffered: false,
                user_paused: false,
                sound: SoundStatus::Playing,
            }),
            position_ms: 60_000,
            has_picture: true,
        };
        ui.step(Duration::from_millis(150), buffering_snap.clone());
        assert!(matches!(
            ui.screen(),
            PlaybackScreen::Controls {
                paused: false,
                loading: true,
                pos_ms: 295_000..=305_000,
                ..
            }
        ));
        let cmd = ui.touch(Touch::Up { x: 399, y: 296 });
        let Some(PlaybackCommand::Seek(target)) = cmd else {
            panic!("expected Seek after drag through buffering, got {cmd:?}");
        };
        assert!((295_000..=305_000).contains(&target));

        // While loading at the new target, controls stay with `loading: true` and thumb at target.
        ui.step(
            Duration::from_millis(150),
            PlaybackSnapshot { position_ms: target, ..buffering_snap },
        );
        assert!(matches!(
            ui.screen(),
            PlaybackScreen::Controls { paused: false, loading: true, pos_ms, .. } if pos_ms == target
        ));
    }

    #[test]
    fn buffering_without_visible_controls_shows_full_buffering_screen() {
        let mut ui = PlaybackUi::new(info(600_000), 10_000, true);
        ui.step(Duration::from_millis(33), running_snap(10_000));
        ui.step(Duration::from_secs(5), running_snap(15_000));
        assert_eq!(ui.screen(), PlaybackScreen::Playing);

        ui.step(
            Duration::from_millis(150),
            PlaybackSnapshot {
                safe: true,
                state: PlayerState::Active(ActiveState {
                    audio_ready: true,
                    buffered: false,
                    user_paused: false,
                    sound: SoundStatus::Playing,
                }),
                position_ms: 15_000,
                has_picture: true,
            },
        );
        assert!(matches!(ui.screen(), PlaybackScreen::Buffering { .. }));
    }

    #[test]
    fn unknown_duration_disables_seeking() {
        let mut ui = PlaybackUi::new(info(0), 10_000, true);
        ui.step(Duration::from_millis(33), running_snap(10_000));
        assert_eq!(tap(&mut ui, 400, 296), None);
    }

    #[test]
    fn brake_release_shows_parked_only_and_reengage_shows_resume_on_black() {
        let mut ui = PlaybackUi::new(info(600_000), 45_000, true);
        ui.step(Duration::from_millis(33), running_snap(45_000));
        ui.step(
            Duration::from_millis(33),
            PlaybackSnapshot {
                safe: false,
                state: PlayerState::Stopped { error: None },
                position_ms: 45_000,
                has_picture: false,
            },
        );
        assert_eq!(ui.screen(), PlaybackScreen::ParkedOnly);
        assert_eq!(tap(&mut ui, 36, 35), Some(PlaybackCommand::Back));

        ui.step(
            Duration::from_millis(33),
            PlaybackSnapshot {
                safe: true,
                state: PlayerState::Stopped { error: None },
                position_ms: 45_000,
                has_picture: false,
            },
        );
        assert_eq!(
            ui.screen(),
            PlaybackScreen::Resume { pos_ms: 45_000, duration_ms: 600_000, on_black: true }
        );
        assert_eq!(tap(&mut ui, 400, 212), Some(PlaybackCommand::Resume));
    }

    #[test]
    fn radio_lost_keeps_still_on_resume_without_draggable_thumb() {
        let mut ui = PlaybackUi::new(info(600_000), 90_000, true);
        ui.step(Duration::from_millis(33), running_snap(90_000));
        ui.step(
            Duration::from_millis(33),
            PlaybackSnapshot {
                safe: true,
                state: PlayerState::Stopped { error: None },
                position_ms: 90_000,
                has_picture: true,
            },
        );
        assert_eq!(
            ui.screen(),
            PlaybackScreen::Resume { pos_ms: 90_000, duration_ms: 600_000, on_black: false }
        );
        assert_eq!(tap(&mut ui, 400, 296), None);
        assert_eq!(tap(&mut ui, 400, 212), Some(PlaybackCommand::Resume));
    }

    #[test]
    fn phone_call_has_only_back_and_user_paused_stays_on_paused_screen() {
        let mut ui = PlaybackUi::new(info(600_000), 30_000, true);
        ui.step(Duration::from_millis(33), running_snap(30_000));
        ui.step(
            Duration::from_millis(33),
            PlaybackSnapshot {
                safe: true,
                state: PlayerState::Active(ActiveState {
                    audio_ready: true,
                    buffered: true,
                    user_paused: false,
                    sound: SoundStatus::Paused,
                }),
                position_ms: 30_000,
                has_picture: true,
            },
        );
        assert_eq!(ui.screen(), PlaybackScreen::PhoneCall { pos_ms: 30_000, duration_ms: 600_000 });
        assert_eq!(tap(&mut ui, 400, 365), None);
        assert_eq!(tap(&mut ui, 36, 35), Some(PlaybackCommand::Back));

        ui.step(
            Duration::from_millis(33),
            PlaybackSnapshot {
                safe: true,
                state: PlayerState::Active(ActiveState {
                    audio_ready: true,
                    buffered: true,
                    user_paused: true,
                    sound: SoundStatus::Paused,
                }),
                position_ms: 30_000,
                has_picture: true,
            },
        );
        assert!(matches!(ui.screen(), PlaybackScreen::Controls { paused: true, .. }));
    }

    #[test]
    fn error_screen_uses_typed_error_retry_and_back() {
        let mut ui = PlaybackUi::new(info(600_000), 10_000, true);
        ui.step(
            Duration::from_millis(150),
            PlaybackSnapshot {
                safe: true,
                state: PlayerState::Stopped { error: Some(PlaybackError::Connection) },
                position_ms: 10_000,
                has_picture: false,
            },
        );
        assert_eq!(ui.screen(), PlaybackScreen::Error { error: PlaybackError::Connection });
        assert_eq!(tap(&mut ui, 400, 280), Some(PlaybackCommand::Retry));
        assert_eq!(tap(&mut ui, 36, 35), Some(PlaybackCommand::Back));
    }

    #[test]
    fn start_while_unsafe_then_brake_engaged_lands_on_resume_on_black() {
        use crate::player::state::{PlayerEvent, PlayerMachine, SafetyGate};

        let mut machine = PlayerMachine::new();
        machine.handle(PlayerEvent::Safety(SafetyGate {
            safe: false,
            reason: Some("parking brake released"),
        }));
        machine.handle(PlayerEvent::Start { item_key: "/film/1".into(), offset_ms: 15_000 });

        let mut ui = PlaybackUi::new(info(600_000), 15_000, false);
        ui.step(
            Duration::from_millis(33),
            PlaybackSnapshot {
                safe: false,
                state: machine.state().clone(),
                position_ms: machine.position_ms(),
                has_picture: false,
            },
        );
        assert_eq!(ui.screen(), PlaybackScreen::ParkedOnly);

        machine.handle(PlayerEvent::Safety(SafetyGate { safe: true, reason: None }));
        ui.step(
            Duration::from_millis(33),
            PlaybackSnapshot {
                safe: true,
                state: machine.state().clone(),
                position_ms: machine.position_ms(),
                has_picture: false,
            },
        );
        assert_eq!(
            ui.screen(),
            PlaybackScreen::Resume { pos_ms: 15_000, duration_ms: 600_000, on_black: true }
        );
    }

    #[test]
    fn phone_call_mid_scrub_cancels_scrub_without_emitting_seek() {
        let mut ui = PlaybackUi::new(info(600_000), 30_000, true);
        ui.step(Duration::from_millis(33), running_snap(30_000));
        assert_eq!(ui.touch(Touch::Down { x: 300, y: 296 }), None);
        assert_eq!(ui.touch(Touch::Move { x: 450, y: 296 }), None);
        ui.step(
            Duration::from_millis(33),
            PlaybackSnapshot {
                safe: true,
                state: PlayerState::Active(ActiveState {
                    audio_ready: true,
                    buffered: true,
                    user_paused: false,
                    sound: SoundStatus::Paused,
                }),
                position_ms: 30_000,
                has_picture: true,
            },
        );
        assert!(matches!(ui.screen(), PlaybackScreen::PhoneCall { .. }));
        assert_eq!(ui.touch(Touch::Up { x: 450, y: 296 }), None);
    }

    #[test]
    fn back_hit_at_down_counts_even_if_screen_becomes_playing_before_up() {
        let mut ui = PlaybackUi::new(info(600_000), 30_000, true);
        ui.step(Duration::from_millis(33), running_snap(30_000));
        // Auto-hide controls so Playing has no Back arrow.
        ui.step(AUTO_HIDE_DELAY, running_snap(34_000));
        assert_eq!(ui.screen(), PlaybackScreen::Playing);
        // Phone call appears (shows Back); finger goes down on Back.
        ui.step(
            Duration::from_millis(33),
            PlaybackSnapshot {
                safe: true,
                state: PlayerState::Active(ActiveState {
                    audio_ready: true,
                    buffered: true,
                    user_paused: false,
                    sound: SoundStatus::Paused,
                }),
                position_ms: 34_000,
                has_picture: true,
            },
        );
        assert!(matches!(ui.screen(), PlaybackScreen::PhoneCall { .. }));
        assert_eq!(ui.touch(Touch::Down { x: 36, y: 36 }), None);
        // Call ends -> back to Playing (controls hidden) before finger lifts.
        ui.step(Duration::from_millis(33), running_snap(34_000));
        assert_eq!(ui.screen(), PlaybackScreen::Playing);
        assert_eq!(ui.touch(Touch::Up { x: 36, y: 36 }), Some(PlaybackCommand::Back));
    }

    #[test]
    fn start_loading_without_picture_shows_full_loading_not_controls() {
        let mut ui = PlaybackUi::new(info(600_000), 0, true);
        // Sound granted, still buffering before first video frame arrives.
        ui.step(
            Duration::from_millis(33),
            PlaybackSnapshot {
                safe: true,
                state: PlayerState::Active(ActiveState {
                    audio_ready: false,
                    buffered: false,
                    user_paused: false,
                    sound: SoundStatus::Playing,
                }),
                position_ms: 0,
                has_picture: false,
            },
        );
        assert!(matches!(ui.screen(), PlaybackScreen::Loading { .. }));
    }
}
