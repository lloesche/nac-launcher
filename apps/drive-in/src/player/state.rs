//! Pure player state machine and fail-closed safety gate.
//!
//! Active playback is one state [`PlayerState::Active`] with four independent facts
//! (`user_paused`, `audio_ready`, `buffered`, `sound`). Video decoding follows visibility alone
//! (not `runs()`), so pause, call, loading, and seek never force a 2-4 s keyframe stall.
//! Picture display is derived purely from `(state, gate.safe, picture_visible)` in [`super::Player`].

use nac_app::{Car, SoundNotice, signal};

/// Fail-closed snapshot of the car's safety signals (`IGNITION`, `SPEED_KMH`, `PARKING_BRAKE`).
///
/// The app keeps no grace timer of its own: `nac_app::Car` decides when a signal is `None`,
/// and any `None` or unsafe value yields `safe = false` immediately (0 ms).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SafetyGate {
    pub safe: bool,
    pub reason: Option<&'static str>,
}

impl SafetyGate {
    pub fn read(car: &Car) -> Self {
        match car.get(signal::IGNITION) {
            Some(true) => {}
            Some(false) => return Self { safe: false, reason: Some("ignition is off") },
            None => return Self { safe: false, reason: Some("ignition state unknown") },
        }
        match car.get(signal::SPEED_KMH) {
            Some(v) if v <= 0.5 => {}
            Some(_) => return Self { safe: false, reason: Some("vehicle is moving") },
            None => return Self { safe: false, reason: Some("vehicle speed unknown") },
        }
        match car.get(signal::PARKING_BRAKE) {
            Some(true) => Self { safe: true, reason: None },
            Some(false) => Self { safe: false, reason: Some("parking brake released") },
            None => Self { safe: false, reason: Some("parking brake state unknown") },
        }
    }
}

/// User-facing failure category for [`PlayerState::Stopped`].
///
/// Internal details (PulseAudio, HTTP, or decoder diagnostics) are logged separately and never
/// shown directly on the head-unit screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackError {
    Connection,
    ServerRefused,
    Audio,
    VideoBusy,
    Other,
}

impl PlaybackError {
    pub const fn user_message(self) -> &'static str {
        match self {
            Self::Connection => "Connection lost.",
            Self::ServerRefused => "The server couldn't play this film on this device.",
            Self::Audio => "Couldn't switch sound to this film.",
            Self::VideoBusy => "Video is in use by another source.",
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
    Paused,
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

    /// True iff audio and picture should actively run right now.
    pub const fn runs(&self) -> bool {
        !self.user_paused
            && self.audio_ready
            && self.buffered
            && matches!(self.sound, SoundStatus::Playing)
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
/// Whether `"Resume"` can be tapped and whether a still picture is shown follow from
/// [`SafetyGate::safe`] and visibility, not from separate fields on this enum.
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
    Safety(SafetyGate),
    /// Graceful process shutdown (`SIGTERM` / another app took touchscreen / Stop button).
    AppStopping,
}

/// Side effects emitted by [`PlayerMachine::handle`] in exact execution order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlayerEffect {
    /// Drops the retained picture (on unsafe gate, different film, user stop, EOF, 401, SIGTERM).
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

/// Pure state machine coordinating sound ownership, safety gate, and workers.
#[derive(Debug)]
pub struct PlayerMachine {
    state: PlayerState,
    gate: SafetyGate,
    current_item_key: Option<String>,
    position_ms: u64,
}

impl PlayerMachine {
    pub fn new() -> Self {
        Self {
            state: PlayerState::Idle,
            gate: SafetyGate::default(),
            current_item_key: None,
            position_ms: 0,
        }
    }

    pub fn state(&self) -> &PlayerState {
        &self.state
    }

    pub fn gate(&self) -> SafetyGate {
        self.gate
    }

    pub fn position_ms(&self) -> u64 {
        self.position_ms
    }

    /// Applies `event` and returns the ordered side effects for the caller to execute.
    pub fn handle(&mut self, event: PlayerEvent) -> Vec<PlayerEffect> {
        let mut out = Vec::new();
        match event {
            PlayerEvent::Start { item_key, offset_ms } => {
                let different_film = self.current_item_key.as_deref() != Some(item_key.as_str());
                if different_film {
                    out.push(PlayerEffect::DropPicture);
                }
                if !self.gate.safe {
                    if !different_film {
                        out.push(PlayerEffect::DropPicture);
                    }
                    self.current_item_key = Some(item_key);
                    self.position_ms = offset_ms;
                    self.state = PlayerState::Stopped { error: None };
                    return out;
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
                if matches!(self.state, PlayerState::Stopped { .. }) && self.gate.safe {
                    self.state = PlayerState::Active(ActiveState::new());
                    out.push(PlayerEffect::SpawnSession { offset_ms: self.position_ms });
                }
            }
            PlayerEvent::UserPause => {
                self.update_active(|a| a.user_paused = true, &mut out);
            }
            PlayerEvent::UserResume => {
                self.update_active(|a| a.user_paused = false, &mut out);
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
                    if let PlayerState::Active(prev) = self.state
                        && prev.sound != SoundStatus::NotAsked
                    {
                        self.tear_down_active(prev, &mut out);
                        // Keep the last picture (do NOT emit DropPicture).
                        self.state = PlayerState::Stopped { error: None };
                    }
                }
            },
            PlayerEvent::Safety(gate) => {
                self.gate = gate;
                if !gate.safe {
                    out.push(PlayerEffect::DropPicture);
                    if let PlayerState::Active(prev) = self.state {
                        self.tear_down_active(prev, &mut out);
                        self.state = PlayerState::Stopped { error: None };
                    }
                }
            }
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

    fn safe_gate() -> SafetyGate {
        SafetyGate { safe: true, reason: None }
    }

    fn unsafe_gate() -> SafetyGate {
        SafetyGate { safe: false, reason: Some("parking brake released") }
    }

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
        m.handle(PlayerEvent::Safety(safe_gate()));
        m.handle(PlayerEvent::Start { item_key: "/film/1".into(), offset_ms: 10_000 });
        m.handle(PlayerEvent::Session(ready_status(true)));
        m.handle(PlayerEvent::Sound(SoundNotice::Playing));
        assert!(matches!(m.state(), PlayerState::Active(a) if a.runs()));
        m
    }

    #[test]
    fn safety_gate_read_uses_car_signals_fail_closed() {
        let make_ok = || {
            Car::unknown()
                .with(signal::IGNITION, true)
                .with(signal::SPEED_KMH, 0.0)
                .with(signal::PARKING_BRAKE, true)
        };
        assert!(SafetyGate::read(&make_ok()).safe);
        assert!(!SafetyGate::read(&Car::unknown()).safe);
        assert!(!SafetyGate::read(&make_ok().with(signal::IGNITION, false)).safe);
        assert!(!SafetyGate::read(&make_ok().with(signal::SPEED_KMH, 1.0)).safe);
        assert!(!SafetyGate::read(&make_ok().with(signal::PARKING_BRAKE, false)).safe);
        let no_brake = Car::unknown().with(signal::IGNITION, true).with(signal::SPEED_KMH, 0.0);
        assert!(!SafetyGate::read(&no_brake).safe);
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
        }
    }

    #[test]
    fn sound_playing_and_lost_ignored_before_asking() {
        let mut m = PlayerMachine::new();
        m.handle(PlayerEvent::Safety(safe_gate()));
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
    fn radio_keeps_picture_while_brake_and_different_film_drop_it() {
        let mut m = playing_machine();
        let fx_lost = m.handle(PlayerEvent::Sound(SoundNotice::Lost));
        assert!(!fx_lost.contains(&PlayerEffect::DropPicture));
        assert_eq!(*m.state(), PlayerState::Stopped { error: None });

        let fx_brake = m.handle(PlayerEvent::Safety(unsafe_gate()));
        assert!(fx_brake.contains(&PlayerEffect::DropPicture));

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
