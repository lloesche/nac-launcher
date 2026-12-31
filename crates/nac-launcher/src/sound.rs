//! Pure GENIVI `AudioManager` state machine (`SRC_INTERNET_STEREO` -> `SINK_MAIN_INTERN`)
//! owned by `nac-launcher`.
//!
//! Apps request sound over `/run/nac-launcher/window.sock` (`SOUND ON` / `SOUND OFF`) and receive
//! `SOUND PLAYING`, `SOUND PAUSED`, or `SOUND LOST`. The launcher queues for
//! `com.contiautomotive.internet` on the system D-Bus, follows `NameAcquired` and `NameLost`,
//! answers `GetSources` and `AsyncSetSourceState`, addresses `AudioManager` only by its current
//! unique bus name (with `NO_AUTO_START`), and keeps at most one D-Bus call in flight at a time.
//!
//! The list from `GetListMainConnections` is the single source of truth:
//! - `CS_CONNECTED` (2) -> `SOUND PLAYING`
//! - `CS_SUSPENDED` (5) -> `SOUND PAUSED` (app stays `wanted`, no disconnect)
//! - absent (or disconnecting/disconnected) -> `SOUND LOST` (nobody wants it anymore)
//! - source 54 present when nobody wants it -> `Disconnect(conn_id)` (with growing pauses after
//!   the first round)
//! - wanted and source 54 absent -> `Connect(54, 1)`
//! - otherwise -> idle.

use std::time::{Duration, Instant};

use nac_app::runtime::handover::SoundNotice;
use nac_dbus::{Body, MethodCall};

/// GENIVI `AudioManager` D-Bus well-known service name.
pub const AM_DEST: &str = "com.contiautomotive.Multimedia.AudioManager";
/// GENIVI `AudioManager` D-Bus object path.
pub const AM_PATH: &str = "/com/contiautomotive/Multimedia/AudioManager";
/// GENIVI `AudioManager` command interface.
pub const AM_CMD_IFACE: &str = "org.genivi.audiomanager.CommandInterface";

/// System D-Bus name owned by the launcher for the internet audio source.
pub const SRC_BUS_NAME: &str = "com.contiautomotive.internet";
/// D-Bus object path for `IAudioSource`.
pub const SRC_PATH: &str = "/com/contiautomotive/internet";
/// GENIVI `IAudioSource` interface answered by the launcher.
pub const SRC_IFACE: &str = "org.genivi.audiomanager.IAudioSource";

/// GENIVI `AudioManager` source ID for the internet stereo stream.
pub const SRC_INTERNET_STEREO: u16 = 54;
/// GENIVI `AudioManager` main internal amplifier sink ID.
pub const SINK_MAIN_INTERN: u16 = 1;

/// GENIVI `am_Availability_e` values for `SourceAvailabilityStatus`.
pub const A_AVAILABLE: i32 = 1;
pub const A_UNAVAILABLE: i32 = 2;

/// GENIVI `am_ConnectionState_e` values reported by `GetListMainConnections`.
pub const CS_CONNECTING: i16 = 1;
pub const CS_CONNECTED: i16 = 2;
pub const CS_DISCONNECTING: i16 = 3;
pub const CS_SUSPENDED: i16 = 5;

/// Maximum time an app waits for sound to be granted before receiving `SOUND LOST`.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// Growing backoff intervals between cleanup/reconcile rounds after the first.
const CLEANUP_BACKOFFS: &[Duration] = &[
    Duration::from_millis(100),
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
];

/// One active `AudioManager` main connection reported by `GetListMainConnections`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MainConnection {
    pub id: u16,
    pub source_id: u16,
    pub sink_id: u16,
    pub delay: i16,
    pub state: i16,
}

/// Encodes `org.genivi.audiomanager.IAudioSource.SourceAvailabilityStatus` body: `((ss(ii)))`
/// = `(sourceID, sourceAddress, (availability, reason))`.
pub fn encode_source_availability(status: i32) -> Body {
    let mut body = Body::new();
    let _ = body.structure(|s| {
        s.string("internet")?.string("internet")?.structure(|av| {
            av.int32(status).int32(0);
            Ok(())
        })?;
        Ok(())
    });
    body
}

/// Immediate pure answer to an incoming `org.genivi.audiomanager.IAudioSource` method call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceCallResponse {
    /// Reply with `METHOD_RETURN`, optionally emit an ack signal, and optionally re-read
    /// `GetListMainConnections`.
    Reply { reply: Body, ack_signal: Option<(&'static str, Body)>, recheck: bool },
    /// Reply with a D-Bus `ERROR` so `AudioManager` fails immediately instead of waiting on a
    /// missing ack.
    Error { error_name: &'static str, message: &'static str },
}

/// Answers `GetSources`, `AsyncSetSourceState`, and `SetSourceSoundProperties` on
/// `org.genivi.audiomanager.IAudioSource`.
pub fn source_call_response(call: &MethodCall) -> SourceCallResponse {
    match call.member.as_str() {
        "GetSources" => {
            let mut reply = Body::new();
            let _ = reply.array("(ss(ii))", |a| {
                a.structure(|s| {
                    s.string("internet")?.string("internet")?.structure(|av| {
                        av.int32(A_AVAILABLE).int32(0);
                        Ok(())
                    })?;
                    Ok(())
                })?;
                Ok(())
            });
            reply.int32(0); // E_OK
            SourceCallResponse::Reply { reply, ack_signal: None, recheck: false }
        }
        "AsyncSetSourceState" => {
            let parsed = call.body.reader("usi").ok().and_then(|mut r| {
                let h = r.uint32().ok()?;
                let _src = r.string().ok()?;
                let _st = r.int32().ok()?;
                Some(h)
            });
            let Some(handle) = parsed else {
                return SourceCallResponse::Error {
                    error_name: "org.freedesktop.DBus.Error.InvalidArgs",
                    message: "expected AsyncSetSourceState(usi)",
                };
            };
            let mut reply = Body::new();
            reply.int32(0); // E_OK
            let mut ack = Body::new();
            ack.uint32(handle).int32(0); // E_OK
            SourceCallResponse::Reply {
                reply,
                ack_signal: Some(("AckSetSourceState", ack)),
                recheck: true,
            }
        }
        "SetSourceSoundProperties" => {
            let mut reply = Body::new();
            reply.int32(0); // E_OK
            SourceCallResponse::Reply { reply, ack_signal: None, recheck: false }
        }
        _ => SourceCallResponse::Error {
            error_name: "org.freedesktop.DBus.Error.UnknownMethod",
            message: "unknown IAudioSource method",
        },
    }
}

/// Parses `AudioManager.GetListMainConnections` reply body (`na(qqqnn)`).
///
/// Returns `None` if the wire format is invalid or AudioManager returned a non-zero error code.
pub fn parse_main_connections(body: &Body) -> Option<Vec<MainConnection>> {
    let mut r = body.reader("na(qqqnn)").ok()?;
    let err = r.int16().ok()?;
    if err != 0 {
        return None;
    }
    let mut arr = r.array(8).ok()?;
    let mut out = Vec::new();
    while !arr.is_empty() {
        let conn = arr
            .structure(|sr| {
                Ok(MainConnection {
                    id: sr.uint16()?,
                    source_id: sr.uint16()?,
                    sink_id: sr.uint16()?,
                    delay: sr.int16()?,
                    state: sr.int16()?,
                })
            })
            .ok()?;
        out.push(conn);
    }
    Some(out)
}

/// Side effect emitted by [`SoundManager`] for `BusClient` and `HandoverServer` to execute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SoundAction {
    /// Emit `SourceAvailabilityStatus("internet", status, 0)` on `SRC_PATH`.
    EmitAvailability(i32),
    /// Call `AudioManager.Connect(SRC_INTERNET_STEREO, SINK_MAIN_INTERN)` on unique bus name `dest`.
    Connect { dest: String },
    /// Call `AudioManager.Disconnect(conn_id)` on unique bus name `dest`.
    Disconnect { dest: String, conn_id: u16 },
    /// Call `AudioManager.GetListMainConnections()` on unique bus name `dest`.
    QueryConnections { dest: String },
    /// Send `SOUND PLAYING`, `SOUND PAUSED`, or `SOUND LOST` to handover peer `peer`.
    ReplyPeer { peer: u64, notice: SoundNotice },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GrantState {
    /// `SOUND ON` received, `Connect(54, 1)` not yet issued.
    NotAsked,
    /// `Connect(54, 1)` already issued (or an existing `CS_CONNECTING` was observed); if source 54
    /// disappears now, the user or another source took it away -> `SOUND LOST` (never reconnect).
    Asked,
    Playing,
    Paused,
}

impl GrantState {
    fn is_waiting(self) -> bool {
        matches!(self, Self::NotAsked | Self::Asked)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Wanted {
    peer: u64,
    until: Instant,
    grant: GrantState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InFlight {
    Query,
    Connect,
    Disconnect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueryAt {
    Now,
    At(Instant),
}

/// Pure, I/O-free AudioManager coordinator owned by `nac-launcher`.
#[derive(Debug)]
pub struct SoundManager {
    booted: bool,
    owns_name: bool,
    am_owner: Option<String>,
    wanted: Option<Wanted>,
    in_flight: Option<InFlight>,
    next_query: Option<QueryAt>,
    retry_round: usize,
}

impl Default for SoundManager {
    fn default() -> Self {
        Self::new()
    }
}

impl SoundManager {
    pub fn new() -> Self {
        Self {
            booted: false,
            owns_name: false,
            am_owner: None,
            wanted: None,
            in_flight: None,
            next_query: None,
            retry_round: 0,
        }
    }

    /// Returns `true` while a sound D-Bus call to AudioManager is currently in flight.
    pub fn has_in_flight(&self) -> bool {
        self.in_flight.is_some()
    }

    /// Returns `true` once the unit has booted and AudioManager calls are permitted.
    pub fn is_booted(&self) -> bool {
        self.booted
    }

    /// Returns the currently tracked AudioManager unique bus name, if any.
    pub fn am_owner(&self) -> Option<&str> {
        self.am_owner.as_deref()
    }

    fn can_talk(&self) -> bool {
        self.booted && self.owns_name && self.am_owner.is_some()
    }

    /// Returns the next monotonic deadline at which [`Self::tick`] needs to run, if any.
    pub fn next_deadline(&self) -> Option<Instant> {
        if !self.can_talk() {
            return None;
        }
        let query = match self.next_query {
            Some(QueryAt::At(t)) => Some(t),
            _ => None,
        };
        let wait = self.wanted.and_then(|w| w.grant.is_waiting().then_some(w.until));
        match (query, wait) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn schedule_retry(&mut self, now: Instant) {
        let idx = self.retry_round.min(CLEANUP_BACKOFFS.len() - 1);
        self.next_query = Some(QueryAt::At(now + CLEANUP_BACKOFFS[idx]));
        self.retry_round = self.retry_round.saturating_add(1);
    }

    fn step_sync(&mut self) -> Vec<SoundAction> {
        if !self.can_talk() || self.in_flight.is_some() || self.next_query != Some(QueryAt::Now) {
            return Vec::new();
        }
        let Some(dest) = self.am_owner.clone() else {
            return Vec::new();
        };
        self.next_query = None;
        self.in_flight = Some(InFlight::Query);
        vec![SoundAction::QueryConnections { dest }]
    }

    fn lose_wanted(&mut self) -> Vec<SoundAction> {
        self.wanted
            .take()
            .map(|w| SoundAction::ReplyPeer { peer: w.peer, notice: SoundNotice::Lost })
            .into_iter()
            .collect()
    }

    /// Marks the unit as booted so AudioManager reconciliation and sound grants may proceed.
    pub fn on_booted(&mut self) -> Vec<SoundAction> {
        if self.booted {
            return Vec::new();
        }
        self.booted = true;
        if self.owns_name && self.am_owner.is_some() {
            self.next_query = Some(QueryAt::Now);
            self.retry_round = 0;
            self.step_sync()
        } else {
            Vec::new()
        }
    }

    /// Handles `org.freedesktop.DBus.NameAcquired("com.contiautomotive.internet")`.
    pub fn on_name_acquired(&mut self) -> Vec<SoundAction> {
        self.owns_name = true;
        self.next_query = Some(QueryAt::Now);
        self.retry_round = 0;
        self.step_sync()
    }

    /// Handles `org.freedesktop.DBus.NameLost("com.contiautomotive.internet")`.
    pub fn on_name_lost(&mut self) -> Vec<SoundAction> {
        self.owns_name = false;
        self.in_flight = None;
        self.next_query = None;
        self.retry_round = 0;
        self.lose_wanted()
    }

    /// Handles `GetNameOwner` or `NameOwnerChanged` for AudioManager.
    ///
    /// Passing `None` or `Some("")` records that AudioManager has no owner; the machine stays
    /// completely idle (no polling) until a new owner appears.
    pub fn on_audio_manager_owner(&mut self, owner: Option<&str>) -> Vec<SoundAction> {
        let next = owner.filter(|s| !s.is_empty()).map(str::to_owned);
        if self.am_owner == next {
            return Vec::new();
        }
        self.am_owner = next;
        self.in_flight = None;
        self.retry_round = 0;
        let mut acts = self.lose_wanted();
        if self.am_owner.is_some() {
            self.next_query = Some(QueryAt::Now);
            acts.extend(self.step_sync());
        } else {
            self.next_query = None;
        }
        acts
    }

    /// Handles system D-Bus disconnect: forgets ownership, AudioManager unique name, and in-flight
    /// calls, returning any peer that should receive `SOUND LOST`.
    pub fn on_bus_lost(&mut self) -> Option<u64> {
        self.owns_name = false;
        self.am_owner = None;
        self.in_flight = None;
        self.next_query = None;
        self.retry_round = 0;
        self.wanted.take().map(|w| w.peer)
    }

    /// Handles `SOUND ON` from handover peer `peer`.
    pub fn on_sound_on(&mut self, peer: u64, now: Instant) -> Vec<SoundAction> {
        if !self.can_talk() {
            return vec![SoundAction::ReplyPeer { peer, notice: SoundNotice::Lost }];
        }
        let mut acts = Vec::new();
        if let Some(w) = self.wanted {
            if w.peer == peer {
                return match w.grant {
                    GrantState::NotAsked | GrantState::Asked => Vec::new(),
                    GrantState::Playing => {
                        vec![SoundAction::ReplyPeer { peer, notice: SoundNotice::Playing }]
                    }
                    GrantState::Paused => {
                        vec![SoundAction::ReplyPeer { peer, notice: SoundNotice::Paused }]
                    }
                };
            }
            // Newest wins: notify the previous holder with SOUND LOST and transfer `wanted` to
            // the newcomer while keeping the AudioManager connection intact.
            acts.push(SoundAction::ReplyPeer { peer: w.peer, notice: SoundNotice::Lost });
        }
        self.wanted =
            Some(Wanted { peer, until: now + CONNECT_TIMEOUT, grant: GrantState::NotAsked });
        self.next_query = Some(QueryAt::Now);
        self.retry_round = 0;
        acts.extend(self.step_sync());
        acts
    }

    /// Handles `SOUND OFF` or socket EOF (`kill -9` / crash) from handover peer `peer`.
    pub fn on_sound_off_or_disconnect(&mut self, peer: u64) -> Vec<SoundAction> {
        if !self.wanted.is_some_and(|w| w.peer == peer) {
            return Vec::new();
        }
        self.wanted = None;
        self.next_query = Some(QueryAt::Now);
        self.retry_round = 0;
        if !self.can_talk() {
            return Vec::new();
        }
        self.step_sync()
    }

    /// Handles the reply to `AudioManager.GetListMainConnections()`.
    ///
    /// The returned list is the single source of truth for whether source 54 is playing
    /// (`CS_CONNECTED`), paused (`CS_SUSPENDED`), or lost (absent / disconnecting).
    pub fn on_query_reply(
        &mut self,
        result: Result<&[MainConnection], ()>,
        now: Instant,
    ) -> Vec<SoundAction> {
        if self.in_flight != Some(InFlight::Query) || !self.can_talk() {
            return Vec::new();
        }
        self.in_flight = None;
        let Some(dest) = self.am_owner.clone() else {
            return Vec::new();
        };

        let Ok(conns) = result else {
            self.schedule_retry(now);
            return Vec::new();
        };

        let src54 = conns.iter().find(|c| c.source_id == SRC_INTERNET_STEREO);
        match (self.wanted.as_mut(), src54) {
            (None, Some(c)) if c.state == CS_DISCONNECTING => {
                // Already disconnecting inside AudioManager: wait for RemovedMainConnection or
                // re-check after a short pause rather than spamming Disconnect.
                self.schedule_retry(now);
                Vec::new()
            }
            (None, Some(c)) => {
                self.in_flight = Some(InFlight::Disconnect);
                vec![SoundAction::Disconnect { dest, conn_id: c.id }]
            }
            (None, None) => {
                self.retry_round = 0;
                self.next_query = None;
                Vec::new()
            }
            (Some(w), Some(c)) => match c.state {
                CS_CONNECTED => {
                    self.retry_round = 0;
                    self.next_query = None;
                    if w.grant != GrantState::Playing {
                        w.grant = GrantState::Playing;
                        vec![SoundAction::ReplyPeer { peer: w.peer, notice: SoundNotice::Playing }]
                    } else {
                        Vec::new()
                    }
                }
                CS_SUSPENDED => {
                    self.retry_round = 0;
                    self.next_query = None;
                    if w.grant != GrantState::Paused {
                        w.grant = GrantState::Paused;
                        vec![SoundAction::ReplyPeer { peer: w.peer, notice: SoundNotice::Paused }]
                    } else {
                        Vec::new()
                    }
                }
                CS_CONNECTING => {
                    if w.grant == GrantState::NotAsked {
                        w.grant = GrantState::Asked;
                    }
                    // Still transitioning inside AudioManager: re-check after a short pause (or
                    // immediately if MainConnectionStateChanged arrives first).
                    if w.grant.is_waiting() && now >= w.until {
                        let peer = w.peer;
                        self.wanted = None;
                        self.next_query = Some(QueryAt::Now);
                        self.retry_round = 0;
                        let mut acts =
                            vec![SoundAction::ReplyPeer { peer, notice: SoundNotice::Lost }];
                        acts.extend(self.step_sync());
                        acts
                    } else {
                        self.schedule_retry(now);
                        Vec::new()
                    }
                }
                _ => {
                    // CS_DISCONNECTING / CS_DISCONNECTED: if a newcomer has not asked yet (e.g.
                    // quick stop/start or app switch while the old connection is tearing down),
                    // wait for 54 to vanish and then connect; otherwise the active grant is lost.
                    if w.grant == GrantState::NotAsked {
                        if now >= w.until {
                            let peer = w.peer;
                            self.wanted = None;
                            self.retry_round = 0;
                            self.next_query = None;
                            vec![SoundAction::ReplyPeer { peer, notice: SoundNotice::Lost }]
                        } else {
                            self.schedule_retry(now);
                            Vec::new()
                        }
                    } else {
                        let peer = w.peer;
                        self.wanted = None;
                        self.retry_round = 0;
                        self.next_query = None;
                        vec![SoundAction::ReplyPeer { peer, notice: SoundNotice::Lost }]
                    }
                }
            },
            (Some(w), None) => match w.grant {
                // Source 54 is absent after Connect was already issued (or while playing/paused):
                // AudioManager removed it (e.g. user picked the radio). Never reconnect.
                GrantState::Asked | GrantState::Playing | GrantState::Paused => {
                    let peer = w.peer;
                    self.wanted = None;
                    self.retry_round = 0;
                    self.next_query = None;
                    vec![SoundAction::ReplyPeer { peer, notice: SoundNotice::Lost }]
                }
                GrantState::NotAsked => {
                    if now >= w.until {
                        let peer = w.peer;
                        self.wanted = None;
                        self.retry_round = 0;
                        self.next_query = None;
                        vec![SoundAction::ReplyPeer { peer, notice: SoundNotice::Lost }]
                    } else {
                        w.grant = GrantState::Asked;
                        self.in_flight = Some(InFlight::Connect);
                        vec![SoundAction::Connect { dest }]
                    }
                }
            },
        }
    }

    /// Handles the reply to `AudioManager.Connect(54, 1)` by immediately reading the connection
    /// list to observe the real state (`CS_CONNECTED` vs `CS_SUSPENDED` vs absent).
    pub fn on_connect_reply(&mut self, ok: bool, now: Instant) -> Vec<SoundAction> {
        if self.in_flight != Some(InFlight::Connect) || !self.can_talk() {
            return Vec::new();
        }
        self.in_flight = None;
        let mut acts = Vec::new();
        if ok {
            if let Some(w) = self.wanted.as_mut()
                && w.grant == GrantState::NotAsked
            {
                w.grant = GrantState::Asked;
            }
            self.next_query = Some(QueryAt::Now);
            acts.extend(self.step_sync());
        } else {
            if let Some(w) = self.wanted
                && w.grant == GrantState::Asked
            {
                self.wanted = None;
                acts.push(SoundAction::ReplyPeer { peer: w.peer, notice: SoundNotice::Lost });
            }
            self.schedule_retry(now);
        }
        acts
    }

    /// Handles the reply to `AudioManager.Disconnect(conn_id)`.
    pub fn on_disconnect_reply(&mut self, ok: bool, now: Instant) -> Vec<SoundAction> {
        if self.in_flight != Some(InFlight::Disconnect) || !self.can_talk() {
            return Vec::new();
        }
        self.in_flight = None;
        if ok && self.retry_round == 0 {
            self.retry_round = 1;
            self.next_query = Some(QueryAt::Now);
            self.step_sync()
        } else {
            self.schedule_retry(now);
            Vec::new()
        }
    }

    /// Triggers a fresh `GetListMainConnections` read after an AudioManager signal or callback
    /// (`AsyncSetSourceState`, `MainConnectionStateChanged`, or `RemovedMainConnection`).
    pub fn on_audio_manager_event(&mut self) -> Vec<SoundAction> {
        if !self.can_talk() {
            return Vec::new();
        }
        if self.wanted.is_none() && matches!(self.next_query, Some(QueryAt::At(_))) {
            return Vec::new();
        }
        self.next_query = Some(QueryAt::Now);
        self.step_sync()
    }

    /// Enforces waiting deadlines and cleanup retry pauses.
    pub fn tick(&mut self, now: Instant) -> Vec<SoundAction> {
        if !self.can_talk() {
            return Vec::new();
        }
        let mut acts = Vec::new();
        if let Some(w) = self.wanted
            && w.grant.is_waiting()
            && now >= w.until
        {
            self.wanted = None;
            self.next_query = Some(QueryAt::Now);
            self.retry_round = 0;
            acts.push(SoundAction::ReplyPeer { peer: w.peer, notice: SoundNotice::Lost });
        }
        if matches!(self.next_query, Some(QueryAt::At(t)) if now >= t) {
            self.next_query = Some(QueryAt::Now);
        }
        acts.extend(self.step_sync());
        acts
    }

    /// Best-effort cleanup when the launcher itself is shutting down.
    ///
    /// Clears `wanted` and immediately queries `GetListMainConnections` (even if `Connect` was in
    /// flight) so that if time allows before exit, source 54 is disconnected; otherwise the next
    /// launcher start cleans up any remainder.
    pub fn on_shutdown(&mut self) -> Vec<SoundAction> {
        self.wanted = None;
        self.next_query = None;
        self.retry_round = 0;
        if !self.can_talk() {
            return Vec::new();
        }
        let Some(dest) = self.am_owner.clone() else {
            return Vec::new();
        };
        self.in_flight = Some(InFlight::Query);
        vec![SoundAction::EmitAvailability(A_UNAVAILABLE), SoundAction::QueryConnections { dest }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRC_RADIO: u16 = 1;

    /// In-memory GENIVI AudioManager stand-in where the radio (`SRC_RADIO = 1`) really leaves when
    /// source 54 connects and returns when source 54 disconnects.
    struct FakeAudioManager {
        owner: String,
        next_cid: u16,
        conns: Vec<MainConnection>,
        /// State assigned to source 54 on `Connect(54, 1)` (defaults to `CS_CONNECTED`).
        connect_state: i16,
        /// If true, `Disconnect` replies OK without removing source 54 (stubborn AM test).
        stubborn_disconnect: bool,
        /// Count of `Disconnect` calls received.
        disconnect_calls: usize,
        /// Destinations observed on every call.
        seen_dests: Vec<String>,
    }

    impl FakeAudioManager {
        fn new(owner: &str) -> Self {
            Self {
                owner: owner.to_owned(),
                next_cid: 2,
                conns: vec![MainConnection {
                    id: 1,
                    source_id: SRC_RADIO,
                    sink_id: SINK_MAIN_INTERN,
                    delay: 0,
                    state: CS_CONNECTED,
                }],
                connect_state: CS_CONNECTED,
                stubborn_disconnect: false,
                disconnect_calls: 0,
                seen_dests: Vec::new(),
            }
        }

        fn has_source(&self, src: u16) -> bool {
            self.conns.iter().any(|c| c.source_id == src)
        }

        fn restore_radio_if_no_primary(&mut self) {
            if !self.has_source(SRC_INTERNET_STEREO) && !self.has_source(SRC_RADIO) {
                let id = self.next_cid;
                self.next_cid += 1;
                self.conns.push(MainConnection {
                    id,
                    source_id: SRC_RADIO,
                    sink_id: SINK_MAIN_INTERN,
                    delay: 0,
                    state: CS_CONNECTED,
                });
            }
        }

        fn connect_src54(&mut self) -> u16 {
            self.conns.retain(|c| c.source_id != SRC_RADIO && c.source_id != SRC_INTERNET_STEREO);
            let id = self.next_cid;
            self.next_cid += 1;
            self.conns.push(MainConnection {
                id,
                source_id: SRC_INTERNET_STEREO,
                sink_id: SINK_MAIN_INTERN,
                delay: 0,
                state: self.connect_state,
            });
            id
        }

        fn set_src54_state(&mut self, state: i16) {
            for c in &mut self.conns {
                if c.source_id == SRC_INTERNET_STEREO {
                    c.state = state;
                }
            }
        }

        fn disconnect(&mut self, cid: u16) -> bool {
            self.disconnect_calls += 1;
            if self.stubborn_disconnect {
                return true;
            }
            let existed = self.conns.iter().any(|c| c.id == cid);
            self.conns.retain(|c| c.id != cid);
            self.restore_radio_if_no_primary();
            existed
        }

        fn switch_to_radio(&mut self) {
            self.conns.retain(|c| c.source_id != SRC_INTERNET_STEREO);
            self.restore_radio_if_no_primary();
        }
    }

    fn drive(
        sm: &mut SoundManager,
        am: &mut FakeAudioManager,
        initial: Vec<SoundAction>,
        now: Instant,
    ) -> Vec<(u64, SoundNotice)> {
        let mut replies = Vec::new();
        let mut queue: std::collections::VecDeque<SoundAction> = initial.into();
        for _ in 0..32 {
            let Some(act) = queue.pop_front() else {
                break;
            };
            match act {
                SoundAction::EmitAvailability(_) => {}
                SoundAction::ReplyPeer { peer, notice } => replies.push((peer, notice)),
                SoundAction::QueryConnections { dest } => {
                    am.seen_dests.push(dest.clone());
                    let res = if dest == am.owner { Ok(am.conns.as_slice()) } else { Err(()) };
                    queue.extend(sm.on_query_reply(res, now));
                }
                SoundAction::Connect { dest } => {
                    am.seen_dests.push(dest.clone());
                    let ok = if dest == am.owner {
                        am.connect_src54();
                        true
                    } else {
                        false
                    };
                    queue.extend(sm.on_connect_reply(ok, now));
                }
                SoundAction::Disconnect { dest, conn_id } => {
                    am.seen_dests.push(dest.clone());
                    let ok = if dest == am.owner { am.disconnect(conn_id) } else { false };
                    queue.extend(sm.on_disconnect_reply(ok, now));
                }
            }
        }
        replies
    }

    fn ready_pair(now: Instant) -> (SoundManager, FakeAudioManager) {
        let mut sm = SoundManager::new();
        let mut am = FakeAudioManager::new(":1.25");
        assert!(sm.on_booted().is_empty());
        assert!(sm.on_name_acquired().is_empty());
        let a = sm.on_audio_manager_owner(Some(":1.25"));
        assert!(drive(&mut sm, &mut am, a, now).is_empty());
        assert!(am.has_source(SRC_RADIO));
        assert!(!am.has_source(SRC_INTERNET_STEREO));
        (sm, am)
    }

    #[test]
    fn source_call_response_matches_firmware_iaudiosource_wire_signatures() {
        use nac_dbus::Serial;

        let get_call = MethodCall {
            serial: Serial(1),
            sender: Some(":1.25".into()),
            path: SRC_PATH.into(),
            interface: Some(SRC_IFACE.into()),
            member: "GetSources".into(),
            body: Body::new(),
        };
        let get_resp = source_call_response(&get_call);
        let SourceCallResponse::Reply { reply, ack_signal, recheck } = get_resp else {
            panic!("expected Reply for GetSources");
        };
        assert!(!recheck);
        assert!(ack_signal.is_none());
        assert_eq!(reply.signature(), "a(ss(ii))i");
        let mut r = reply.reader("a(ss(ii))i").unwrap();
        let mut arr = r.array(8).unwrap();
        arr.structure(|s| {
            assert_eq!(s.string()?, "internet");
            assert_eq!(s.string()?, "internet");
            s.structure(|av| {
                assert_eq!(av.int32()?, A_AVAILABLE);
                assert_eq!(av.int32()?, 0);
                Ok(())
            })
        })
        .unwrap();
        assert!(arr.is_empty());
        assert_eq!(r.int32().unwrap(), 0);

        let avail = encode_source_availability(A_AVAILABLE);
        assert_eq!(avail.signature(), "(ss(ii))");
        let mut avr = avail.reader("(ss(ii))").unwrap();
        avr.structure(|s| {
            assert_eq!(s.string()?, "internet");
            assert_eq!(s.string()?, "internet");
            s.structure(|av| {
                assert_eq!(av.int32()?, A_AVAILABLE);
                assert_eq!(av.int32()?, 0);
                Ok(())
            })
        })
        .unwrap();

        let mut set_body = Body::new();
        set_body.uint32(77).string("internet").unwrap().int32(1);
        let set_call = MethodCall {
            serial: Serial(2),
            sender: Some(":1.25".into()),
            path: SRC_PATH.into(),
            interface: Some(SRC_IFACE.into()),
            member: "AsyncSetSourceState".into(),
            body: set_body,
        };
        let SourceCallResponse::Reply { reply, ack_signal, recheck } =
            source_call_response(&set_call)
        else {
            panic!("expected Reply for AsyncSetSourceState");
        };
        assert!(recheck);
        assert_eq!(reply.signature(), "i");
        assert_eq!(reply.reader("i").unwrap().int32().unwrap(), 0);
        let (ack_name, ack) = ack_signal.expect("AckSetSourceState signal");
        assert_eq!(ack_name, "AckSetSourceState");
        assert_eq!(ack.signature(), "ui");
        let mut ar = ack.reader("ui").unwrap();
        assert_eq!(ar.uint32().unwrap(), 77);
        assert_eq!(ar.int32().unwrap(), 0);

        // Wrong signature and unknown member return a D-Bus error (never a success without ack).
        let mut bad_body = Body::new();
        bad_body.uint16(77).string("internet").unwrap().int32(1);
        let bad_call = MethodCall {
            serial: Serial(3),
            sender: Some(":1.25".into()),
            path: SRC_PATH.into(),
            interface: Some(SRC_IFACE.into()),
            member: "AsyncSetSourceState".into(),
            body: bad_body,
        };
        assert!(matches!(
            source_call_response(&bad_call),
            SourceCallResponse::Error { error_name: "org.freedesktop.DBus.Error.InvalidArgs", .. }
        ));

        let unknown_call = MethodCall {
            serial: Serial(4),
            sender: Some(":1.25".into()),
            path: SRC_PATH.into(),
            interface: Some(SRC_IFACE.into()),
            member: "AsyncSetSourceVolume".into(),
            body: Body::new(),
        };
        assert!(matches!(
            source_call_response(&unknown_call),
            SourceCallResponse::Error {
                error_name: "org.freedesktop.DBus.Error.UnknownMethod",
                ..
            }
        ));
    }

    #[test]
    fn normal_play_replaces_radio_and_off_restores_radio() {
        let t0 = Instant::now();
        let (mut sm, mut am) = ready_pair(t0);

        let a = sm.on_sound_on(1, t0);
        assert_eq!(drive(&mut sm, &mut am, a, t0), vec![(1, SoundNotice::Playing)]);
        assert!(am.has_source(SRC_INTERNET_STEREO));
        assert!(!am.has_source(SRC_RADIO));

        let a = sm.on_sound_off_or_disconnect(1);
        assert!(drive(&mut sm, &mut am, a, t0).is_empty());
        assert!(!am.has_source(SRC_INTERNET_STEREO));
        assert!(am.has_source(SRC_RADIO));
        assert_eq!(sm.next_deadline(), None);
    }

    #[test]
    fn point1_stubborn_disconnect_pauses_in_every_round_after_first() {
        let t0 = Instant::now();
        let (mut sm, mut am) = ready_pair(t0);
        am.connect_src54();
        am.stubborn_disconnect = true;

        let a = sm.on_name_acquired();
        drive(&mut sm, &mut am, a, t0);
        assert_eq!(am.disconnect_calls, 2);
        let dl1 = sm.next_deadline().expect("must pause after first round");
        assert_eq!(dl1, t0 + CLEANUP_BACKOFFS[1]);

        assert!(sm.tick(t0 + Duration::from_millis(50)).is_empty());

        let a = sm.tick(dl1);
        drive(&mut sm, &mut am, a, dl1);
        assert_eq!(am.disconnect_calls, 3);
        let dl2 = sm.next_deadline().expect("must pause with growing backoff");
        assert_eq!(dl2, dl1 + CLEANUP_BACKOFFS[2]);

        am.stubborn_disconnect = false;
        let a = sm.tick(dl2);
        drive(&mut sm, &mut am, a, dl2);
        assert!(!am.has_source(SRC_INTERNET_STEREO));
        assert!(am.has_source(SRC_RADIO));
        // Confirmation query runs after the round's pause and returns to idle.
        let dl3 = sm.next_deadline().expect("confirmation query scheduled after pause");
        let a = sm.tick(dl3);
        drive(&mut sm, &mut am, a, dl3);
        assert_eq!(sm.next_deadline(), None);
    }

    #[test]
    fn point2_calls_use_unique_owner_and_restart_never_sends_stale_cid() {
        let t0 = Instant::now();
        let (mut sm, mut am) = ready_pair(t0);

        let a = sm.on_sound_on(1, t0);
        assert_eq!(drive(&mut sm, &mut am, a, t0), vec![(1, SoundNotice::Playing)]);
        assert!(am.seen_dests.iter().all(|d| d == ":1.25"));

        let mut am2 = FakeAudioManager::new(":1.88");
        let a = sm.on_audio_manager_owner(Some(":1.88"));
        assert_eq!(drive(&mut sm, &mut am2, a, t0), vec![(1, SoundNotice::Lost)]);
        assert!(am2.seen_dests.iter().all(|d| d == ":1.88"));
        assert_eq!(am2.disconnect_calls, 0);
        assert!(am2.has_source(SRC_RADIO));
    }

    #[test]
    fn point3_nothing_before_boot_and_idle_without_owner() {
        let t0 = Instant::now();
        let mut sm = SoundManager::new();
        assert!(sm.on_name_acquired().is_empty());
        assert!(sm.on_audio_manager_owner(Some(":1.25")).is_empty());
        assert_eq!(sm.next_deadline(), None);
        assert_eq!(
            sm.on_sound_on(1, t0),
            vec![SoundAction::ReplyPeer { peer: 1, notice: SoundNotice::Lost }]
        );

        assert!(sm.on_audio_manager_owner(None).is_empty());
        assert!(sm.on_booted().is_empty());
        assert_eq!(sm.next_deadline(), None);
        assert!(sm.tick(t0 + Duration::from_secs(60)).is_empty());
    }

    #[test]
    fn point4_name_acquired_and_name_lost_govern_ownership() {
        let t0 = Instant::now();
        let (mut sm, mut am) = ready_pair(t0);
        let a = sm.on_sound_on(1, t0);
        assert_eq!(drive(&mut sm, &mut am, a, t0), vec![(1, SoundNotice::Playing)]);

        let acts = sm.on_name_lost();
        assert_eq!(acts, vec![SoundAction::ReplyPeer { peer: 1, notice: SoundNotice::Lost }]);
        assert_eq!(
            sm.on_sound_on(2, t0),
            vec![SoundAction::ReplyPeer { peer: 2, notice: SoundNotice::Lost }]
        );

        let acts = sm.on_name_acquired();
        drive(&mut sm, &mut am, acts, t0);
        assert!(!am.has_source(SRC_INTERNET_STEREO));
        assert!(am.has_source(SRC_RADIO));
    }

    #[test]
    fn point5_suspended_during_call_pauses_resumes_and_disconnects_on_off() {
        let t0 = Instant::now();
        let (mut sm, mut am) = ready_pair(t0);
        let a = sm.on_sound_on(1, t0);
        assert_eq!(drive(&mut sm, &mut am, a, t0), vec![(1, SoundNotice::Playing)]);

        // Phone call suspends source 54: list shows CS_SUSPENDED -> SOUND PAUSED, no disconnect.
        am.set_src54_state(CS_SUSPENDED);
        let a = sm.on_audio_manager_event();
        assert_eq!(drive(&mut sm, &mut am, a, t0), vec![(1, SoundNotice::Paused)]);
        assert!(am.has_source(SRC_INTERNET_STEREO));

        // Call ends: list shows CS_CONNECTED -> SOUND PLAYING.
        am.set_src54_state(CS_CONNECTED);
        let a = sm.on_audio_manager_event();
        assert_eq!(drive(&mut sm, &mut am, a, t0), vec![(1, SoundNotice::Playing)]);

        // Second call pauses again, and app exits while paused -> disconnect restores radio!
        am.set_src54_state(CS_SUSPENDED);
        let a = sm.on_audio_manager_event();
        assert_eq!(drive(&mut sm, &mut am, a, t0), vec![(1, SoundNotice::Paused)]);
        let a = sm.on_sound_off_or_disconnect(1);
        drive(&mut sm, &mut am, a, t0);
        assert!(!am.has_source(SRC_INTERNET_STEREO));
        assert!(am.has_source(SRC_RADIO));
    }

    #[test]
    fn point5_suspended_while_connecting_means_granted_but_paused() {
        let t0 = Instant::now();
        let (mut sm, mut am) = ready_pair(t0);
        am.connect_state = CS_SUSPENDED;

        let a = sm.on_sound_on(1, t0);
        assert_eq!(drive(&mut sm, &mut am, a, t0), vec![(1, SoundNotice::Paused)]);
        assert!(am.has_source(SRC_INTERNET_STEREO));

        // Once AudioManager moves it to CS_CONNECTED, peer receives SOUND PLAYING.
        am.set_src54_state(CS_CONNECTED);
        let a = sm.on_audio_manager_event();
        assert_eq!(drive(&mut sm, &mut am, a, t0), vec![(1, SoundNotice::Playing)]);
    }

    #[test]
    fn radio_preemption_reports_lost_and_clears_wanted() {
        let t0 = Instant::now();
        let (mut sm, mut am) = ready_pair(t0);
        let a = sm.on_sound_on(1, t0);
        assert_eq!(drive(&mut sm, &mut am, a, t0), vec![(1, SoundNotice::Playing)]);

        am.switch_to_radio();
        let a = sm.on_audio_manager_event();
        assert_eq!(drive(&mut sm, &mut am, a, t0), vec![(1, SoundNotice::Lost)]);
        assert!(am.has_source(SRC_RADIO));
    }

    #[test]
    fn point6_shutdown_while_connecting_disconnects_if_time_allows() {
        let t0 = Instant::now();
        let (mut sm, mut am) = ready_pair(t0);

        let _ = sm.on_sound_on(1, t0);
        let _ = sm.on_query_reply(Ok(&am.conns), t0);
        am.connect_src54();

        let a = sm.on_shutdown();
        drive(&mut sm, &mut am, a, t0);
        assert!(!am.has_source(SRC_INTERNET_STEREO));
        assert!(am.has_source(SRC_RADIO));
    }

    #[test]
    fn newest_wins_hands_sound_to_second_app_without_disconnecting_audiomanager() {
        let t0 = Instant::now();
        let (mut sm, mut am) = ready_pair(t0);

        let a = sm.on_sound_on(1, t0);
        assert_eq!(drive(&mut sm, &mut am, a, t0), vec![(1, SoundNotice::Playing)]);
        assert!(am.has_source(SRC_INTERNET_STEREO));
        assert_eq!(am.disconnect_calls, 0);

        // Second app requests SOUND ON: first gets SOUND LOST before second gets SOUND PLAYING,
        // and AudioManager is never disconnected.
        let a = sm.on_sound_on(2, t0);
        assert_eq!(
            drive(&mut sm, &mut am, a, t0),
            vec![(1, SoundNotice::Lost), (2, SoundNotice::Playing)]
        );
        assert!(am.has_source(SRC_INTERNET_STEREO));
        assert_eq!(am.disconnect_calls, 0);

        // Late SOUND OFF from the displaced first app does not disturb the second app.
        assert!(sm.on_sound_off_or_disconnect(1).is_empty());
        assert!(am.has_source(SRC_INTERNET_STEREO));

        // When the second app releases sound, source 54 disconnects and the radio returns.
        let a = sm.on_sound_off_or_disconnect(2);
        drive(&mut sm, &mut am, a, t0);
        assert!(!am.has_source(SRC_INTERNET_STEREO));
        assert!(am.has_source(SRC_RADIO));
    }

    #[test]
    fn first_app_dying_mid_handoff_does_not_hold_up_or_disconnect_second_app() {
        let t0 = Instant::now();
        let (mut sm, mut am) = ready_pair(t0);

        let a = sm.on_sound_on(1, t0);
        assert_eq!(drive(&mut sm, &mut am, a, t0), vec![(1, SoundNotice::Playing)]);

        // Peer 2 requests sound: peer 1 immediately receives SOUND LOST and a Query is in flight.
        let acts = sm.on_sound_on(2, t0);
        assert_eq!(
            acts,
            vec![
                SoundAction::ReplyPeer { peer: 1, notice: SoundNotice::Lost },
                SoundAction::QueryConnections { dest: ":1.25".into() },
            ]
        );

        // Peer 1 dies (EOF) before the Query reply returns: must be a no-op and never disconnect.
        assert!(sm.on_sound_off_or_disconnect(1).is_empty());
        assert_eq!(am.disconnect_calls, 0);

        // Query completes: peer 2 receives SOUND PLAYING with source 54 still intact.
        let a = sm.on_query_reply(Ok(&am.conns), t0);
        assert_eq!(drive(&mut sm, &mut am, a, t0), vec![(2, SoundNotice::Playing)]);
        assert!(am.has_source(SRC_INTERNET_STEREO));
        assert_eq!(am.disconnect_calls, 0);

        // Peer 3 dying mid-connect when nobody else wants sound still cleans up and restores radio.
        let a = sm.on_sound_off_or_disconnect(2);
        drive(&mut sm, &mut am, a, t0);
        let _ = sm.on_sound_on(3, t0);
        let _ = sm.on_query_reply(Ok(&am.conns), t0);
        assert!(sm.on_sound_off_or_disconnect(3).is_empty());
        am.connect_src54();
        let a = sm.on_connect_reply(true, t0);
        drive(&mut sm, &mut am, a, t0);
        assert!(!am.has_source(SRC_INTERNET_STEREO));
        assert!(am.has_source(SRC_RADIO));
    }

    #[test]
    fn disconnecting_state_waits_without_spamming_disconnect_and_keeps_source_available() {
        let t0 = Instant::now();
        let mut sm = SoundManager::new();
        let mut am = FakeAudioManager::new(":1.25");
        assert!(sm.on_booted().is_empty());
        assert!(sm.on_name_acquired().is_empty());
        let a = sm.on_audio_manager_owner(Some(":1.25"));
        drive(&mut sm, &mut am, a, t0);

        let a = sm.on_sound_on(1, t0);
        assert_eq!(drive(&mut sm, &mut am, a, t0), vec![(1, SoundNotice::Playing)]);

        // SOUND OFF must not emit A_UNAVAILABLE (keeps source 54 ready for the next SOUND ON).
        let a = sm.on_sound_off_or_disconnect(1);
        assert!(!a.iter().any(|act| matches!(act, SoundAction::EmitAvailability(_))));
        assert_eq!(a, vec![SoundAction::QueryConnections { dest: ":1.25".into() }]);

        // While AudioManager reports CS_DISCONNECTING, wait for retry instead of calling Disconnect again.
        let disconnecting = [MainConnection {
            id: 3,
            source_id: SRC_INTERNET_STEREO,
            sink_id: SINK_MAIN_INTERN,
            delay: 0,
            state: CS_DISCONNECTING,
        }];
        assert!(sm.on_query_reply(Ok(&disconnecting), t0).is_empty());
        assert!(sm.next_deadline().is_some());
    }

    #[test]
    fn removed_while_asked_sends_lost_with_exactly_one_connect() {
        let t0 = Instant::now();
        let (mut sm, am) = ready_pair(t0);

        // SOUND ON -> Query -> Connect(54, 1) issued once.
        let a = sm.on_sound_on(1, t0);
        assert_eq!(a, vec![SoundAction::QueryConnections { dest: ":1.25".into() }]);
        let a = sm.on_query_reply(Ok(&am.conns), t0);
        assert_eq!(a, vec![SoundAction::Connect { dest: ":1.25".into() }]);

        // Connect succeeds, but before source 54 reaches CS_CONNECTED the user switches back to
        // radio so source 54 is absent from GetListMainConnections. Must send LOST and NEVER
        // issue a second Connect.
        let a = sm.on_connect_reply(true, t0);
        assert_eq!(a, vec![SoundAction::QueryConnections { dest: ":1.25".into() }]);
        let a = sm.on_query_reply(Ok(&am.conns), t0);
        assert_eq!(a, vec![SoundAction::ReplyPeer { peer: 1, notice: SoundNotice::Lost }]);
        assert!(sm.next_deadline().is_none());
    }

    #[test]
    fn connecting_for_a_while_waits_then_plays_and_times_out_cleanly() {
        let t0 = Instant::now();
        let (mut sm, am) = ready_pair(t0);

        // 1. Stays in CS_CONNECTING across two polls, then reaches CS_CONNECTED -> PLAYING.
        let _ = sm.on_sound_on(1, t0);
        let _ = sm.on_query_reply(Ok(&am.conns), t0);
        let _ = sm.on_connect_reply(true, t0);
        let connecting = [MainConnection {
            id: 3,
            source_id: SRC_INTERNET_STEREO,
            sink_id: SINK_MAIN_INTERN,
            delay: -1,
            state: CS_CONNECTING,
        }];
        assert!(sm.on_query_reply(Ok(&connecting), t0).is_empty());
        let t1 = sm.next_deadline().expect("retry scheduled");
        let a = sm.tick(t1);
        assert_eq!(a, vec![SoundAction::QueryConnections { dest: ":1.25".into() }]);
        let connected = [MainConnection {
            id: 3,
            source_id: SRC_INTERNET_STEREO,
            sink_id: SINK_MAIN_INTERN,
            delay: 0,
            state: CS_CONNECTED,
        }];
        assert_eq!(
            sm.on_query_reply(Ok(&connected), t1),
            vec![SoundAction::ReplyPeer { peer: 1, notice: SoundNotice::Playing }]
        );

        // 2. Stuck in CS_CONNECTING past CONNECT_TIMEOUT -> LOST and cleanup Disconnect.
        let _ = sm.on_sound_off_or_disconnect(1);
        let _ = sm.on_query_reply(Ok(&am.conns), t1);
        let _ = sm.on_sound_on(2, t1);
        let _ = sm.on_query_reply(Ok(&am.conns), t1);
        let _ = sm.on_connect_reply(true, t1);
        assert!(sm.on_query_reply(Ok(&connecting), t1).is_empty());
        let t_expire = t1 + CONNECT_TIMEOUT;
        let a = sm.tick(t_expire);
        assert_eq!(
            a,
            vec![
                SoundAction::ReplyPeer { peer: 2, notice: SoundNotice::Lost },
                SoundAction::QueryConnections { dest: ":1.25".into() },
            ]
        );
        let a = sm.on_query_reply(Ok(&connecting), t_expire);
        assert_eq!(a, vec![SoundAction::Disconnect { dest: ":1.25".into(), conn_id: 3 }]);
    }

    #[test]
    fn connect_refused_sends_lost_and_does_not_reconnect() {
        let t0 = Instant::now();
        let (mut sm, am) = ready_pair(t0);

        let _ = sm.on_sound_on(1, t0);
        let a = sm.on_query_reply(Ok(&am.conns), t0);
        assert_eq!(a, vec![SoundAction::Connect { dest: ":1.25".into() }]);

        // AudioManager refuses Connect: peer receives LOST, and subsequent retry query does not
        // issue another Connect.
        let a = sm.on_connect_reply(false, t0);
        assert_eq!(a, vec![SoundAction::ReplyPeer { peer: 1, notice: SoundNotice::Lost }]);
        let t1 = sm.next_deadline().expect("reconcile retry scheduled");
        let a = sm.tick(t1);
        assert_eq!(a, vec![SoundAction::QueryConnections { dest: ":1.25".into() }]);
        assert!(sm.on_query_reply(Ok(&am.conns), t1).is_empty());
    }

    #[test]
    fn sound_on_while_disconnecting_waits_and_connects_once_gone() {
        let t0 = Instant::now();
        let (mut sm, mut am) = ready_pair(t0);

        let a = sm.on_sound_on(1, t0);
        assert_eq!(a, vec![SoundAction::QueryConnections { dest: ":1.25".into() }]);

        // Old source 54 is still CS_DISCONNECTING: NotAsked waits instead of getting false LOST.
        let disconnecting = [MainConnection {
            id: 3,
            source_id: SRC_INTERNET_STEREO,
            sink_id: SINK_MAIN_INTERN,
            delay: 0,
            state: CS_DISCONNECTING,
        }];
        assert!(sm.on_query_reply(Ok(&disconnecting), t0).is_empty());
        let t1 = sm.next_deadline().expect("retry scheduled while disconnecting");
        let a = sm.tick(t1);
        assert_eq!(a, vec![SoundAction::QueryConnections { dest: ":1.25".into() }]);

        // Once 54 is gone, peer 1 issues Connect and reaches PLAYING.
        let a = sm.on_query_reply(Ok(&am.conns), t1);
        assert_eq!(drive(&mut sm, &mut am, a, t1), vec![(1, SoundNotice::Playing)]);
        assert!(am.has_source(SRC_INTERNET_STEREO));
    }

    #[test]
    fn newcomer_during_in_flight_connect_handles_failure_and_success_cleanly() {
        let t0 = Instant::now();

        // Half 1: A's Connect fails after B sent SOUND ON -> B stays NotAsked and connects after
        // the retry pause.
        let (mut sm, mut am) = ready_pair(t0);
        let _ = sm.on_sound_on(1, t0);
        assert_eq!(
            sm.on_query_reply(Ok(&am.conns), t0),
            vec![SoundAction::Connect { dest: ":1.25".into() }]
        );
        assert_eq!(
            sm.on_sound_on(2, t0),
            vec![SoundAction::ReplyPeer { peer: 1, notice: SoundNotice::Lost }]
        );
        assert!(sm.on_connect_reply(false, t0).is_empty());
        let t1 = sm.next_deadline().expect("retry scheduled for B");
        let a = sm.tick(t1);
        assert_eq!(drive(&mut sm, &mut am, a, t1), vec![(2, SoundNotice::Playing)]);
        assert!(am.has_source(SRC_INTERNET_STEREO));

        // Half 2: A's Connect succeeds after B sent SOUND ON -> B becomes Asked; if the user picks
        // radio before our query, B gets LOST without a second Connect.
        let (mut sm, am) = ready_pair(t0);
        let _ = sm.on_sound_on(1, t0);
        assert_eq!(
            sm.on_query_reply(Ok(&am.conns), t0),
            vec![SoundAction::Connect { dest: ":1.25".into() }]
        );
        assert_eq!(
            sm.on_sound_on(2, t0),
            vec![SoundAction::ReplyPeer { peer: 1, notice: SoundNotice::Lost }]
        );
        assert_eq!(
            sm.on_connect_reply(true, t0),
            vec![SoundAction::QueryConnections { dest: ":1.25".into() }]
        );
        assert_eq!(
            sm.on_query_reply(Ok(&am.conns), t0),
            vec![SoundAction::ReplyPeer { peer: 2, notice: SoundNotice::Lost }]
        );
        assert!(sm.next_deadline().is_none());
    }

    #[test]
    fn am_event_keeps_pending_cleanup_pause_when_nobody_wants_sound() {
        let t0 = Instant::now();
        let (mut sm, mut am) = ready_pair(t0);
        am.connect_src54();
        am.stubborn_disconnect = true;

        let a = sm.on_name_acquired();
        drive(&mut sm, &mut am, a, t0);
        let dl = sm.next_deadline().expect("cleanup pause scheduled");

        // An AudioManager signal arriving during the cleanup pause must not skip the pause.
        assert!(sm.on_audio_manager_event().is_empty());
        assert_eq!(sm.next_deadline(), Some(dl));
    }

    #[test]
    fn source_54_appearing_after_failed_connect_is_disconnected() {
        let t0 = Instant::now();
        let (mut sm, mut am) = ready_pair(t0);

        let _ = sm.on_sound_on(1, t0);
        assert_eq!(
            sm.on_query_reply(Ok(&am.conns), t0),
            vec![SoundAction::Connect { dest: ":1.25".into() }]
        );
        // Connect reply reports failure (or times out), but AudioManager still created source 54.
        am.connect_src54();
        assert_eq!(
            sm.on_connect_reply(false, t0),
            vec![SoundAction::ReplyPeer { peer: 1, notice: SoundNotice::Lost }]
        );
        let t1 = sm.next_deadline().expect("reconcile query scheduled");
        let a = sm.tick(t1);
        drive(&mut sm, &mut am, a, t1);
        assert!(!am.has_source(SRC_INTERNET_STEREO));
        assert!(am.has_source(SRC_RADIO));
    }
}
