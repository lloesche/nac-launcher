//! Pure player state machine.
//!
//! Active playback is one state [`PlayerState::Active`] with four independent facts
//! (`user_paused`, `audio_ready`, `buffered`, `sound`). Video decoding follows visibility alone
//! (not `runs()`), so pause, call, loading, and seek never force a 2-4 s keyframe stall.
//! Picture display is derived purely from `(state, picture_visible)` in [`super::Player`].
//!
//! Without its sound, a film goes on only on the top screen. On the touchscreen it stops until the
//! user resumes it.

use nac_app::SoundNotice;

/// User-facing failure category for [`PlayerState::Stopped`].
///
/// Internal details (PulseAudio, HTTP, or decoder diagnostics) are logged separately and never
/// shown directly on the head-unit screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackError {
    Connection,
    ServerRefused,
    Audio,
    Other,
}

impl PlaybackError {
    pub const fn user_message(self) -> &'static str {
        match self {
            Self::Connection => "Connection lost.",
            Self::ServerRefused => "The server couldn't play this film on this device.",
            Self::Audio => "Couldn't switch sound to this film.",
            Self::Other => "Couldn't play this film.",
        }
    }
}

impl std::fmt::Display for PlaybackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.user_message())
    }
}

/// Terminal error reported by the active [`super::playback::PlaybackSession`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionError {
    /// Server rejected the token (even after a one-time refresh).
    Unauthorized,
    /// Unrecoverable network, playlist, audio, or decoder failure (category + log detail).
    Fatal(PlaybackError, String),
}

/// Point-in-time snapshot polled from the active [`super::playback::PlaybackSession`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionStatus {
    pub audio_ready: bool,
    pub buffered: bool,
    pub position_ms: u64,
    pub ended: bool,
    pub error: Option<SessionError>,
}

/// Ownership state of `SRC_INTERNET_STEREO` with `nac-launcher`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SoundStatus {
    NotAsked,
    Asked,
    Playing,
    /// A phone call has it for now.
    Paused,
    /// Another source took it. Only the user's wish to play asks for it again.
    Lost,
}

/// Independent facts governing an active playback session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActiveState {
    pub user_paused: bool,
    pub audio_ready: bool,
    pub buffered: bool,
    pub sound: SoundStatus,
}

impl ActiveState {
    pub const fn new() -> Self {
        Self {
            user_paused: false,
            audio_ready: false,
            buffered: false,
            sound: SoundStatus::NotAsked,
        }
    }

    /// True iff audio and picture should actively run right now. A film without its sound runs, too:
    /// its sound stream is its clock, and is silent then.
    pub const fn runs(&self) -> bool {
        !self.user_paused
            && self.audio_ready
            && self.buffered
            && matches!(self.sound, SoundStatus::Playing | SoundStatus::Lost)
    }

    /// User-visible status derived from the four independent facts.
    pub const fn label(&self) -> ActiveLabel {
        if self.runs() {
            ActiveLabel::Playing
        } else if self.user_paused {
            ActiveLabel::Paused
        } else if matches!(self.sound, SoundStatus::Paused) {
            ActiveLabel::Call
        } else if !self.audio_ready {
            ActiveLabel::Starting
        } else {
            ActiveLabel::Loading
        }
    }
}

impl Default for ActiveState {
    fn default() -> Self {
        Self::new()
    }
}

/// Display status for [`PlayerState::Active`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActiveLabel {
    Starting,
    Loading,
    Playing,
    Paused,
    Call,
}

/// Top-level player state.
///
/// Whether a still picture is shown follows from visibility, not from a separate field on this enum.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlayerState {
    Idle,
    Active(ActiveState),
    Stopped { error: Option<PlaybackError> },
}

/// Events fed into [`PlayerMachine::handle`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlayerEvent {
    Start {
        item_key: String,
        offset_ms: u64,
    },
    Seek {
        offset_ms: u64,
    },
    Resume,
    UserPause,
    UserResume,
    UserStop,
    /// Snapshot polled from the current session on each step.
    Session(SessionStatus),
    Sound(SoundNotice),
    /// Whether the picture is on the top screen.
    OnTopScreen(bool),
    /// A dashboard took the top screen from the film.
    ScreenLost,
    /// Graceful process shutdown (`SIGTERM` / another app took touchscreen / Stop button).
    AppStopping,
}

/// Side effects emitted by [`PlayerMachine::handle`] in exact execution order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlayerEffect {
    /// Drops the retained picture (on a different film, user stop, EOF, 401, SIGTERM).
    DropPicture,
    SoundOn,
    SoundOff,
    CorkAudio(bool),
    SpawnSession {
        offset_ms: u64,
    },
    SeekSession {
        offset_ms: u64,
    },
    StopSession,
}

/// Pure state machine coordinating sound ownership and workers.
#[derive(Debug)]
pub struct PlayerMachine {
    state: PlayerState,
    current_item_key: Option<String>,
    position_ms: u64,
    on_top_screen: bool,
}

impl PlayerMachine {
    pub fn new() -> Self {
        Self {
            state: PlayerState::Idle,
            current_item_key: None,
            position_ms: 0,
            on_top_screen: false,
        }
    }

    pub fn state(&self) -> &PlayerState {
        &self.state
    }

    pub fn position_ms(&self) -> u64 {
        self.position_ms
    }

    /// Applies `event` and returns the ordered side effects for the caller to execute.
    pub fn handle(&mut self, event: PlayerEvent) -> Vec<PlayerEffect> {
        let mut out = Vec::new();
        match event {
            PlayerEvent::Start { item_key, offset_ms } => {
                if self.current_item_key.as_deref() != Some(item_key.as_str()) {
                    out.push(PlayerEffect::DropPicture);
                }
                if let PlayerState::Active(prev) = self.state {
                    self.tear_down_active(prev, &mut out);
                }
                self.current_item_key = Some(item_key);
                self.position_ms = offset_ms;
                self.state = PlayerState::Active(ActiveState::new());
                out.push(PlayerEffect::SpawnSession { offset_ms });
            }
            PlayerEvent::Seek { offset_ms } => {
                if matches!(self.state, PlayerState::Active(_)) {
                    self.position_ms = offset_ms;
                    self.update_active(|a| a.buffered = false, &mut out);
                    out.push(PlayerEffect::SeekSession { offset_ms });
                }
            }
            PlayerEvent::Resume => {
                if matches!(self.state, PlayerState::Stopped { .. }) {
                    self.state = PlayerState::Active(ActiveState::new());
                    out.push(PlayerEffect::SpawnSession { offset_ms: self.position_ms });
                }
            }
            PlayerEvent::UserPause => {
                self.update_active(|a| a.user_paused = true, &mut out);
            }
            PlayerEvent::UserResume => {
                self.update_active(
                    |a| {
                        a.user_paused = false;
                        if a.sound == SoundStatus::Lost {
                            a.sound = SoundStatus::NotAsked;
                        }
                    },
                    &mut out,
                );
            }
            PlayerEvent::UserStop => {
                out.push(PlayerEffect::DropPicture);
                if let PlayerState::Active(prev) = self.state {
                    self.tear_down_active(prev, &mut out);
                }
                self.state = PlayerState::Idle;
            }
            PlayerEvent::Session(status) => {
                let PlayerState::Active(prev) = self.state else {
                    return out;
                };
                self.position_ms = status.position_ms;
                if let Some(err) = status.error {
                    let kind = match err {
                        SessionError::Unauthorized => {
                            nac_app::runtime::log(format_args!(
                                "drive-in: playback unauthorized after token refresh"
                            ));
                            PlaybackError::ServerRefused
                        }
                        SessionError::Fatal(kind, detail) => {
                            nac_app::runtime::log(format_args!(
                                "drive-in: playback failed ({kind:?}): {detail}"
                            ));
                            kind
                        }
                    };
                    self.tear_down_active(prev, &mut out);
                    self.state = PlayerState::Stopped { error: Some(kind) };
                    return out;
                }
                if status.ended {
                    out.push(PlayerEffect::DropPicture);
                    self.tear_down_active(prev, &mut out);
                    self.state = PlayerState::Idle;
                    return out;
                }
                self.update_active(
                    |a| {
                        a.audio_ready = status.audio_ready;
                        a.buffered = status.buffered;
                    },
                    &mut out,
                );
            }
            PlayerEvent::Sound(notice) => match notice {
                SoundNotice::Playing => {
                    self.update_active(
                        |a| {
                            if a.sound != SoundStatus::NotAsked {
                                a.sound = SoundStatus::Playing;
                            }
                        },
                        &mut out,
                    );
                }
                SoundNotice::Paused => {
                    self.update_active(
                        |a| {
                            if a.sound != SoundStatus::NotAsked {
                                a.sound = SoundStatus::Paused;
                            }
                        },
                        &mut out,
                    );
                }
                SoundNotice::Lost => {
                    self.update_active(
                        |a| {
                            if a.sound != SoundStatus::NotAsked {
                                a.sound = SoundStatus::Lost;
                            }
                        },
                        &mut out,
                    );
                    self.stop_if_silent_on_touchscreen(&mut out);
                }
            },
            PlayerEvent::OnTopScreen(on_top) => {
                self.on_top_screen = on_top;
                self.stop_if_silent_on_touchscreen(&mut out);
            }
            PlayerEvent::ScreenLost => self.stop_resumable(&mut out),
            PlayerEvent::AppStopping => {
                out.push(PlayerEffect::DropPicture);
                if let PlayerState::Active(prev) = self.state {
                    self.tear_down_active(prev, &mut out);
                }
                self.state = PlayerState::Idle;
            }
        }
        out
    }

    fn update_active(
        &mut self,
        mutate: impl FnOnce(&mut ActiveState),
        out: &mut Vec<PlayerEffect>,
    ) {
        let PlayerState::Active(ref mut active) = self.state else {
            return;
        };
        let was_running = active.runs();
        mutate(active);

        if active.audio_ready && !active.user_paused && active.sound == SoundStatus::NotAsked {
            active.sound = SoundStatus::Asked;
            out.push(PlayerEffect::SoundOn);
        }

        let is_running = active.runs();
        if was_running != is_running {
            out.push(PlayerEffect::CorkAudio(!is_running));
        }
    }

    fn stop_if_silent_on_touchscreen(&mut self, out: &mut Vec<PlayerEffect>) {
        if !self.on_top_screen
            && matches!(self.state, PlayerState::Active(a) if a.sound == SoundStatus::Lost)
        {
            self.stop_resumable(out);
        }
    }

    /// Ends the session until the user resumes. The last picture stays (no `DropPicture`).
    fn stop_resumable(&mut self, out: &mut Vec<PlayerEffect>) {
        if let PlayerState::Active(prev) = self.state {
            self.tear_down_active(prev, out);
            self.state = PlayerState::Stopped { error: None };
        }
    }

    fn tear_down_active(&self, prev: ActiveState, out: &mut Vec<PlayerEffect>) {
        if prev.runs() {
            out.push(PlayerEffect::CorkAudio(true));
        }
        if prev.sound != SoundStatus::NotAsked {
            out.push(PlayerEffect::SoundOff);
        }
        out.push(PlayerEffect::StopSession);
    }
}

impl Default for PlayerMachine {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready_status(buffered: bool) -> SessionStatus {
        SessionStatus {
            audio_ready: true,
            buffered,
            position_ms: 10_000,
            ended: false,
            error: None,
        }
    }

    fn playing_machine() -> PlayerMachine {
        let mut m = PlayerMachine::new();
        m.handle(PlayerEvent::Start { item_key: "/film/1".into(), offset_ms: 10_000 });
        m.handle(PlayerEvent::Session(ready_status(true)));
        m.handle(PlayerEvent::Sound(SoundNotice::Playing));
        assert!(matches!(m.state(), PlayerState::Active(a) if a.runs()));
        m
    }

    #[test]
    fn all_16_combinations_of_active_facts() {
        for bits in 0u8..16 {
            let user_paused = (bits & 1) != 0;
            let audio_ready = (bits & 2) != 0;
            let buffered = (bits & 4) != 0;
            let sound_playing = (bits & 8) != 0;
            let a = ActiveState {
                user_paused,
                audio_ready,
                buffered,
                sound: if sound_playing { SoundStatus::Playing } else { SoundStatus::Paused },
            };
            assert_eq!(a.runs(), !user_paused && audio_ready && buffered && sound_playing);
            let silent = ActiveState { sound: SoundStatus::Lost, ..a };
            assert_eq!(silent.runs(), !user_paused && audio_ready && buffered);
        }
    }

    #[test]
    fn without_its_sound_a_film_goes_on_only_on_the_top_screen() {
        let stops = |fx: &[PlayerEffect]| {
            fx.contains(&PlayerEffect::StopSession) && !fx.contains(&PlayerEffect::DropPicture)
        };

        // On the touchscreen it stops, and keeps its picture.
        let mut m = playing_machine();
        assert!(stops(&m.handle(PlayerEvent::Sound(SoundNotice::Lost))));
        assert_eq!(*m.state(), PlayerState::Stopped { error: None });

        // On the top screen nothing stops, nothing is corked, and nothing is asked for.
        let mut m = playing_machine();
        assert_eq!(m.handle(PlayerEvent::OnTopScreen(true)), []);
        assert_eq!(m.handle(PlayerEvent::Sound(SoundNotice::Lost)), []);
        assert!(matches!(m.state(), PlayerState::Active(a) if a.runs()));
        assert_eq!(m.handle(PlayerEvent::Session(ready_status(true))), []);
        // Back on the touchscreen, the user decides about the sound.
        assert!(stops(&m.handle(PlayerEvent::OnTopScreen(false))));
        assert_eq!(*m.state(), PlayerState::Stopped { error: None });

        // With its sound, it just moves.
        let mut m = playing_machine();
        m.handle(PlayerEvent::OnTopScreen(true));
        assert_eq!(m.handle(PlayerEvent::OnTopScreen(false)), []);
        assert!(matches!(m.state(), PlayerState::Active(a) if a.runs()));
    }

    #[test]
    fn pause_and_play_asks_for_a_lost_sound_again() {
        let mut m = playing_machine();
        m.handle(PlayerEvent::OnTopScreen(true));
        m.handle(PlayerEvent::Sound(SoundNotice::Lost));
        assert_eq!(m.handle(PlayerEvent::UserPause), [PlayerEffect::CorkAudio(true)]);
        assert_eq!(m.handle(PlayerEvent::UserResume), [PlayerEffect::SoundOn]);
        assert_eq!(
            m.handle(PlayerEvent::Sound(SoundNotice::Playing)),
            [PlayerEffect::CorkAudio(false)]
        );

        // Refused: it goes on without.
        m.handle(PlayerEvent::UserPause);
        m.handle(PlayerEvent::Sound(SoundNotice::Lost));
        m.handle(PlayerEvent::UserResume);
        let refused = m.handle(PlayerEvent::Sound(SoundNotice::Lost));
        assert_eq!(refused, [PlayerEffect::CorkAudio(false)]);
    }

    #[test]
    fn losing_the_screen_stops_the_film_but_keeps_its_picture() {
        let mut m = playing_machine();
        m.handle(PlayerEvent::OnTopScreen(true));
        assert_eq!(
            m.handle(PlayerEvent::ScreenLost),
            [PlayerEffect::CorkAudio(true), PlayerEffect::SoundOff, PlayerEffect::StopSession]
        );
        assert_eq!(*m.state(), PlayerState::Stopped { error: None });
    }

    #[test]
    fn sound_playing_and_lost_ignored_before_asking() {
        let mut m = PlayerMachine::new();
        m.handle(PlayerEvent::Start { item_key: "/film/1".into(), offset_ms: 0 });
        assert!(m.handle(PlayerEvent::Sound(SoundNotice::Playing)).is_empty());
        assert!(m.handle(PlayerEvent::Sound(SoundNotice::Lost)).is_empty());
    }

    #[test]
    fn call_during_buffering_and_user_pause_during_call() {
        let mut m = playing_machine();
        m.handle(PlayerEvent::Session(ready_status(false)));
        m.handle(PlayerEvent::Sound(SoundNotice::Paused));
        let fx = m.handle(PlayerEvent::Session(ready_status(true)));
        assert!(!fx.contains(&PlayerEffect::CorkAudio(false)));
        let fx2 = m.handle(PlayerEvent::Sound(SoundNotice::Playing));
        assert!(fx2.contains(&PlayerEffect::CorkAudio(false)));

        // User pause during call keeps paused when call ends.
        m.handle(PlayerEvent::Sound(SoundNotice::Paused));
        m.handle(PlayerEvent::UserPause);
        assert!(
            !m.handle(PlayerEvent::Sound(SoundNotice::Playing))
                .contains(&PlayerEffect::CorkAudio(false))
        );
        assert!(m.handle(PlayerEvent::UserResume).contains(&PlayerEffect::CorkAudio(false)));
    }

    #[test]
    fn radio_keeps_picture_while_different_film_drops_it() {
        let mut m = playing_machine();
        let fx_lost = m.handle(PlayerEvent::Sound(SoundNotice::Lost));
        assert!(!fx_lost.contains(&PlayerEffect::DropPicture));
        assert_eq!(*m.state(), PlayerState::Stopped { error: None });

        let mut m2 = playing_machine();
        let fx_new = m2.handle(PlayerEvent::Start { item_key: "/film/2".into(), offset_ms: 0 });
        assert!(fx_new.contains(&PlayerEffect::DropPicture));
    }

    #[test]
    fn seek_stays_in_session_without_sound_off() {
        let mut m = playing_machine();
        let fx = m.handle(PlayerEvent::Seek { offset_ms: 60_000 });
        assert!(fx.contains(&PlayerEffect::CorkAudio(true)));
        assert!(fx.contains(&PlayerEffect::SeekSession { offset_ms: 60_000 }));
        assert!(!fx.contains(&PlayerEffect::SoundOff));
    }

    #[test]
    fn app_stopping_follows_drop_sound_off_stop_order() {
        let mut m = playing_machine();
        let fx = m.handle(PlayerEvent::AppStopping);
        let p_drop = fx.iter().position(|e| *e == PlayerEffect::DropPicture).unwrap();
        let p_off = fx.iter().position(|e| *e == PlayerEffect::SoundOff).unwrap();
        let p_stop = fx.iter().position(|e| *e == PlayerEffect::StopSession).unwrap();
        assert!(p_drop < p_off && p_off < p_stop);
    }
}
