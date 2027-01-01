//! System D-Bus client for systemd unit control, NodeStateManager, and portal hosting.
//!
//! Systemd `GetAll` property decoding lives in [`parse_unit_properties`] and
//! [`parse_service_properties`]. Portal replies are delegated to [`crate::portal::portal_response`].

#[cfg(any(unix, test))]
use std::collections::{HashMap, VecDeque};
#[cfg(any(unix, test))]
use std::io::{Read, Write};
#[cfg(any(unix, test))]
use std::time::{Duration, Instant};

#[cfg(any(unix, test))]
use nac_app::runtime::handover::SoundNotice;
use nac_dbus::{Body, Error};
#[cfg(any(unix, test))]
use nac_dbus::{Connection, Method, MethodCall, Reply, Serial, Signal};

#[cfg(any(unix, test))]
use crate::sound::{
    AM_CMD_IFACE, AM_DEST, AM_PATH, SINK_MAIN_INTERN, SRC_BUS_NAME, SRC_IFACE, SRC_INTERNET_STEREO,
    SRC_PATH, SoundAction, SoundManager, SourceCallResponse, encode_source_availability,
    parse_main_connections, source_call_response,
};
use crate::units::{ActiveState, UnitSnapshot};

#[cfg(any(unix, test))]
const SOUND_CALL_TIMEOUT: Duration = Duration::from_secs(3);

#[cfg(any(unix, test))]
const AM_OWNER_RETRY_BACKOFFS: &[Duration] = &[
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
];

#[cfg(any(unix, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SoundOp {
    RequestName,
    GetNameOwner,
    Connect,
    Disconnect,
    QueryConnections,
}

/// Platform-independent D-Bus wiring for [`SoundManager`] over any `nac_dbus::Connection<S>`.
///
/// Kept outside `#[cfg(unix)]` so the real D-Bus framing (`NO_AUTO_START`, unique destination
/// names, queued `RequestName`, `NameAcquired`/`NameLost`, `GetNameOwner`, `NameOwnerChanged`,
/// `IAudioSource`, and `RemovedMainConnection`) is tested against an in-memory bus on every host.
#[cfg(any(unix, test))]
pub(crate) struct SoundWiring {
    sound: SoundManager,
    pending: HashMap<Serial, SoundOp>,
    replies: VecDeque<(u64, SoundNotice)>,
    am_owner_retry: Option<Instant>,
    am_owner_retry_round: usize,
}

#[cfg(any(unix, test))]
impl SoundWiring {
    pub(crate) fn new() -> Self {
        Self {
            sound: SoundManager::new(),
            pending: HashMap::new(),
            replies: VecDeque::new(),
            am_owner_retry: None,
            am_owner_retry_round: 0,
        }
    }

    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        match (self.sound.next_deadline(), self.am_owner_retry) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    pub(crate) fn has_in_flight(&self) -> bool {
        self.sound.has_in_flight()
    }

    pub(crate) fn pop_reply(&mut self) -> Option<(u64, SoundNotice)> {
        self.replies.pop_front()
    }

    pub(crate) fn on_bus_lost(&mut self) {
        self.pending.clear();
        self.am_owner_retry = None;
        self.am_owner_retry_round = 0;
        if let Some(peer) = self.sound.on_bus_lost() {
            self.replies.push_back((peer, SoundNotice::Lost));
        }
    }

    /// Queues `RequestName("com.contiautomotive.internet", 0)` (queuing enabled, never
    /// `DO_NOT_QUEUE`), subscribes to AudioManager signals, and queries `GetNameOwner` if the
    /// unit is already booted.
    pub(crate) fn on_bus_ready<S: Read + Write>(&mut self, conn: &mut Connection<S>, now: Instant) {
        let mut src_req = Body::new();
        if src_req.string(SRC_BUS_NAME).is_ok() {
            src_req.uint32(0); // Queue for the name; follow NameAcquired / NameLost only.
            let m = Method {
                destination: "org.freedesktop.DBus",
                path: "/org/freedesktop/DBus",
                interface: "org.freedesktop.DBus",
                member: "RequestName",
            };
            if let Ok(serial) = conn.call(m, &src_req, now + SOUND_CALL_TIMEOUT) {
                self.pending.insert(serial, SoundOp::RequestName);
            }
        }
        for match_rule in [
            "type='signal',interface='org.genivi.audiomanager.CommandInterface'",
            "type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0='com.contiautomotive.Multimedia.AudioManager'",
        ] {
            let mut rule = Body::new();
            if rule.string(match_rule).is_ok() {
                let m = Method {
                    destination: "org.freedesktop.DBus",
                    path: "/org/freedesktop/DBus",
                    interface: "org.freedesktop.DBus",
                    member: "AddMatch",
                };
                let _ = conn.call(m, &rule, now + SOUND_CALL_TIMEOUT);
            }
        }
        if self.sound.is_booted() && self.sound.am_owner().is_none() {
            self.query_am_owner(conn, now);
        }
    }

    pub(crate) fn set_booted<S: Read + Write>(
        &mut self,
        conn: Option<&mut Connection<S>>,
        booted: bool,
        now: Instant,
    ) {
        if !booted || self.sound.is_booted() {
            return;
        }
        let acts = self.sound.on_booted();
        if let Some(c) = conn {
            if c.is_ready() {
                if self.sound.am_owner().is_none() {
                    self.query_am_owner(c, now);
                }
                self.apply(Some(c), acts, now);
            } else {
                self.apply::<S>(None, acts, now);
            }
        } else {
            self.apply::<S>(None, acts, now);
        }
    }

    pub(crate) fn sound_on<S: Read + Write>(
        &mut self,
        conn: Option<&mut Connection<S>>,
        peer: u64,
        now: Instant,
    ) {
        let acts = self.sound.on_sound_on(peer, now);
        self.apply(conn, acts, now);
    }

    pub(crate) fn sound_off_or_disconnect<S: Read + Write>(
        &mut self,
        conn: Option<&mut Connection<S>>,
        peer: u64,
        now: Instant,
    ) {
        let acts = self.sound.on_sound_off_or_disconnect(peer);
        self.apply(conn, acts, now);
    }

    pub(crate) fn sound_shutdown<S: Read + Write>(
        &mut self,
        conn: Option<&mut Connection<S>>,
        now: Instant,
    ) {
        let acts = self.sound.on_shutdown();
        self.apply(conn, acts, now);
    }

    pub(crate) fn tick<S: Read + Write>(
        &mut self,
        mut conn: Option<&mut Connection<S>>,
        now: Instant,
    ) {
        if self.am_owner_retry.is_some_and(|t| now >= t) {
            self.am_owner_retry = None;
            if let Some(c) = conn.as_deref_mut().filter(|c| c.is_ready())
                && self.sound.is_booted()
                && self.sound.am_owner().is_none()
            {
                self.query_am_owner(c, now);
            }
        }
        let acts = self.sound.tick(now);
        self.apply(conn, acts, now);
    }

    /// Handles incoming `IAudioSource` method calls (`GetSources` / `AsyncSetSourceState`).
    pub(crate) fn handle_call<S: Read + Write>(
        &mut self,
        conn: &mut Connection<S>,
        call: &MethodCall,
        now: Instant,
    ) -> bool {
        if call.interface.as_deref() != Some(SRC_IFACE) && call.path != SRC_PATH {
            return false;
        }
        match source_call_response(call) {
            SourceCallResponse::Reply { reply, ack_signal, recheck } => {
                let _ = conn.reply(call, &reply);
                if let Some((sig_name, ref ack)) = ack_signal {
                    let _ = conn.emit(SRC_PATH, SRC_IFACE, sig_name, ack);
                }
                if recheck {
                    let acts = self.sound.on_audio_manager_event();
                    self.apply(Some(conn), acts, now);
                }
            }
            SourceCallResponse::Error { error_name, message } => {
                nac_app::runtime::log(format_args!(
                    "nac-launcher: rejecting IAudioSource.{} (sig={:?}): {}",
                    call.member,
                    call.body.signature(),
                    error_name
                ));
                let _ = conn.reply_error(call, error_name, message);
            }
        }
        true
    }

    /// Handles sound-related D-Bus signals (`NameAcquired`, `NameLost`, `NameOwnerChanged`,
    /// `RemovedMainConnection`). Returns `true` if the signal was consumed.
    pub(crate) fn handle_signal<S: Read + Write>(
        &mut self,
        conn: &mut Connection<S>,
        sig: &Signal,
        now: Instant,
    ) -> bool {
        if sig.interface == AM_CMD_IFACE
            && matches!(sig.member.as_str(), "RemovedMainConnection" | "MainConnectionStateChanged")
        {
            let acts = self.sound.on_audio_manager_event();
            self.apply(Some(conn), acts, now);
            return true;
        }
        if sig.interface == "org.freedesktop.DBus" {
            match sig.member.as_str() {
                "NameOwnerChanged" => {
                    if let Ok(mut r) = sig.body.reader("sss")
                        && let (Ok(name), Ok(_old), Ok(new_owner)) =
                            (r.string(), r.string(), r.string())
                        && name == AM_DEST
                    {
                        self.pending.retain(|_, op| {
                            !matches!(
                                op,
                                SoundOp::Connect | SoundOp::Disconnect | SoundOp::QueryConnections
                            )
                        });
                        self.am_owner_retry = None;
                        self.am_owner_retry_round = 0;
                        let acts = self.sound.on_audio_manager_owner(Some(new_owner));
                        self.apply(Some(conn), acts, now);
                        return true;
                    }
                }
                "NameAcquired" => {
                    if let Ok(mut r) = sig.body.reader("s")
                        && let Ok(name) = r.string()
                        && name == SRC_BUS_NAME
                    {
                        let acts = self.sound.on_name_acquired();
                        self.apply(Some(conn), acts, now);
                        return true;
                    }
                }
                "NameLost" => {
                    if let Ok(mut r) = sig.body.reader("s")
                        && let Ok(name) = r.string()
                        && name == SRC_BUS_NAME
                    {
                        let acts = self.sound.on_name_lost();
                        self.apply(Some(conn), acts, now);
                        return true;
                    }
                }
                _ => {}
            }
        }
        false
    }

    /// Handles a reply to a sound D-Bus call. Returns `true` if `serial` belonged to sound.
    pub(crate) fn handle_reply<S: Read + Write>(
        &mut self,
        conn: &mut Connection<S>,
        serial: Serial,
        result: Result<Reply, Error>,
        now: Instant,
    ) -> bool {
        let Some(op) = self.pending.remove(&serial) else {
            return false;
        };
        match op {
            SoundOp::RequestName => {
                // Ownership is governed strictly by NameAcquired / NameLost signals.
            }
            SoundOp::GetNameOwner => match result {
                Ok(rep) => {
                    self.am_owner_retry = None;
                    self.am_owner_retry_round = 0;
                    let owner = rep
                        .body
                        .reader("s")
                        .ok()
                        .and_then(|mut r| r.string().ok().map(str::to_owned));
                    let acts = self.sound.on_audio_manager_owner(owner.as_deref());
                    self.apply(Some(conn), acts, now);
                }
                Err(Error::Service { ref name, .. })
                    if name == "org.freedesktop.DBus.Error.NameHasNoOwner" =>
                {
                    self.am_owner_retry = None;
                    self.am_owner_retry_round = 0;
                    let acts = self.sound.on_audio_manager_owner(None);
                    self.apply(Some(conn), acts, now);
                }
                Err(_) => {
                    self.schedule_am_owner_retry(now);
                }
            },
            SoundOp::Connect => {
                let ok = result
                    .ok()
                    .and_then(|rep| rep.body.reader("nq").ok().and_then(|mut r| r.int16().ok()))
                    .is_some_and(|err| err == 0);
                let acts = self.sound.on_connect_reply(ok, now);
                self.apply(Some(conn), acts, now);
            }
            SoundOp::Disconnect => {
                let ok = result
                    .ok()
                    .and_then(|rep| rep.body.reader("n").ok().and_then(|mut r| r.int16().ok()))
                    .is_some_and(|err| err == 0);
                let acts = self.sound.on_disconnect_reply(ok, now);
                self.apply(Some(conn), acts, now);
            }
            SoundOp::QueryConnections => {
                let parsed = result.ok().and_then(|rep| parse_main_connections(&rep.body));
                let acts = self.sound.on_query_reply(parsed.as_deref().ok_or(()), now);
                self.apply(Some(conn), acts, now);
            }
        }
        true
    }

    fn schedule_am_owner_retry(&mut self, now: Instant) {
        let idx = self.am_owner_retry_round.min(AM_OWNER_RETRY_BACKOFFS.len() - 1);
        self.am_owner_retry = Some(now + AM_OWNER_RETRY_BACKOFFS[idx]);
        self.am_owner_retry_round = self.am_owner_retry_round.saturating_add(1);
    }

    fn query_am_owner<S: Read + Write>(&mut self, conn: &mut Connection<S>, now: Instant) {
        if self.pending.values().any(|op| *op == SoundOp::GetNameOwner) {
            return;
        }
        let mut body = Body::new();
        let sent = if body.string(AM_DEST).is_ok() {
            let m = Method {
                destination: "org.freedesktop.DBus",
                path: "/org/freedesktop/DBus",
                interface: "org.freedesktop.DBus",
                member: "GetNameOwner",
            };
            conn.call(m, &body, now + SOUND_CALL_TIMEOUT).ok()
        } else {
            None
        };
        if let Some(serial) = sent {
            self.pending.insert(serial, SoundOp::GetNameOwner);
        } else {
            self.schedule_am_owner_retry(now);
        }
    }

    fn apply<S: Read + Write>(
        &mut self,
        mut conn: Option<&mut Connection<S>>,
        initial: Vec<SoundAction>,
        now: Instant,
    ) {
        let mut queue: VecDeque<SoundAction> = initial.into();
        while let Some(act) = queue.pop_front() {
            match act {
                SoundAction::EmitAvailability(status) => {
                    if let Some(c) = conn.as_deref_mut().filter(|c| c.is_ready()) {
                        let body = encode_source_availability(status);
                        let _ = c.emit(SRC_PATH, SRC_IFACE, "SourceAvailabilityStatus", &body);
                    }
                }
                SoundAction::Connect { dest } => {
                    let mut body = Body::new();
                    body.uint16(SRC_INTERNET_STEREO).uint16(SINK_MAIN_INTERN);
                    let m = Method {
                        destination: &dest,
                        path: AM_PATH,
                        interface: AM_CMD_IFACE,
                        member: "Connect",
                    };
                    if let Some(serial) = conn
                        .as_deref_mut()
                        .filter(|c| c.is_ready())
                        .and_then(|c| c.call_no_auto_start(m, &body, now + SOUND_CALL_TIMEOUT).ok())
                    {
                        self.pending.insert(serial, SoundOp::Connect);
                    } else {
                        queue.extend(self.sound.on_connect_reply(false, now));
                    }
                }
                SoundAction::Disconnect { dest, conn_id } => {
                    let mut body = Body::new();
                    body.uint16(conn_id);
                    let m = Method {
                        destination: &dest,
                        path: AM_PATH,
                        interface: AM_CMD_IFACE,
                        member: "Disconnect",
                    };
                    if let Some(serial) = conn
                        .as_deref_mut()
                        .filter(|c| c.is_ready())
                        .and_then(|c| c.call_no_auto_start(m, &body, now + SOUND_CALL_TIMEOUT).ok())
                    {
                        self.pending.insert(serial, SoundOp::Disconnect);
                    } else {
                        queue.extend(self.sound.on_disconnect_reply(false, now));
                    }
                }
                SoundAction::QueryConnections { dest } => {
                    let m = Method {
                        destination: &dest,
                        path: AM_PATH,
                        interface: AM_CMD_IFACE,
                        member: "GetListMainConnections",
                    };
                    if let Some(serial) =
                        conn.as_deref_mut().filter(|c| c.is_ready()).and_then(|c| {
                            c.call_no_auto_start(m, &Body::new(), now + SOUND_CALL_TIMEOUT).ok()
                        })
                    {
                        self.pending.insert(serial, SoundOp::QueryConnections);
                    } else {
                        queue.extend(self.sound.on_query_reply(Err(()), now));
                    }
                }
                SoundAction::ReplyPeer { peer, notice } => {
                    self.replies.push_back((peer, notice));
                }
            }
        }
    }
}

/// Parses `org.freedesktop.DBus.Properties.GetAll("org.freedesktop.systemd1.Unit")` (`a{sv}`)
/// into `snap`.
pub fn parse_unit_properties(body: &Body, snap: &mut UnitSnapshot) -> Result<(), Error> {
    let mut r = body.reader("a{sv}")?;
    let mut arr = r.array(8)?;
    while !arr.is_empty() {
        arr.structure(|entry| {
            let key = entry.string()?;
            entry.variant(|sig, vr| match (key, sig) {
                ("ActiveState", "s") => {
                    snap.active_state = ActiveState::parse(vr.string()?);
                    Ok(())
                }
                ("Job", "(uo)") => vr.structure(|j| {
                    let job_id = j.uint32()?;
                    let _path = j.object_path()?;
                    snap.has_job = job_id != 0;
                    Ok(())
                }),
                _ => vr.skip_value(sig),
            })
        })?;
    }
    Ok(())
}

/// Parses `org.freedesktop.DBus.Properties.GetAll("org.freedesktop.systemd1.Service")` (`a{sv}`)
/// into `snap`.
pub fn parse_service_properties(body: &Body, snap: &mut UnitSnapshot) -> Result<(), Error> {
    let mut r = body.reader("a{sv}")?;
    let mut arr = r.array(8)?;
    while !arr.is_empty() {
        arr.structure(|entry| {
            let key = entry.string()?;
            entry.variant(|sig, vr| match (key, sig) {
                ("Result", "s") => {
                    snap.result = vr.string()?.to_owned();
                    Ok(())
                }
                ("StatusText", "s") => {
                    snap.status_text = vr.string()?.to_owned();
                    Ok(())
                }
                ("MainPID", "u") => {
                    snap.main_pid = vr.uint32()?;
                    Ok(())
                }
                _ => vr.skip_value(sig),
            })
        })?;
    }
    Ok(())
}

/// Unix system D-Bus client hosting the portal and driving systemd + NodeStateManager.
#[cfg(unix)]
pub mod unix {
    use std::collections::{BTreeMap, HashMap, VecDeque};
    use std::os::unix::io::{AsRawFd, RawFd};
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::time::{Duration, Instant};

    use nac_app::runtime::handover::SoundNotice;
    use nac_app::runtime::{MapView, RECONNECT_BACKOFFS, current_uid, log};
    use nac_dbus::{Body, Connection, Error, Event, Method, Mode, SYSTEM_BUS_PATH, Serial};

    use super::{SoundWiring, parse_service_properties, parse_unit_properties};
    use crate::firewall::FIREWALL_UNIT_NAME;
    use crate::launcher::Event as LauncherEvent;
    use crate::manifest::{AppId, AppManifest};
    use crate::portal::{PORTAL_BUS_NAME, portal_response};
    use crate::units::{UnitSnapshot, clear_result, parse_statm_rss_bytes, unit_name};
    use crate::update::status::UpdateOp;
    use crate::update::update_unit_instance;

    const CALL_TIMEOUT: Duration = Duration::from_secs(3);
    const RELOAD_TIMEOUT: Duration = Duration::from_secs(30);
    const DBUS_NAME_FLAG_DO_NOT_QUEUE: u32 = 4;
    const DBUS_REQUEST_NAME_REPLY_EXISTS: u32 = 3;

    const SYSTEMD_DEST: &str = "org.freedesktop.systemd1";
    const SYSTEMD_PATH: &str = "/org/freedesktop/systemd1";
    const SYSTEMD_MGR: &str = "org.freedesktop.systemd1.Manager";
    const DBUS_PROPS: &str = "org.freedesktop.DBus.Properties";

    /// Outcome of initiating an app start chain on the system bus.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum StartDispatch {
        /// Start chain queued on the bus; wait for `StartAccepted` or `StartFailed`.
        Started,
        /// Transient bus error (not ready / socket closed); keep the item queued.
        TransientFail,
        /// Permanent local failure (e.g. unit file could not be written); count as refused.
        Refused,
    }

    impl StartDispatch {
        /// Returns `Some(refused)` when the start chain could not be queued, or `None` when it is
        /// now in flight.
        pub fn failed_refused(self) -> Option<bool> {
            match self {
                Self::Started => None,
                Self::TransientFail => Some(false),
                Self::Refused => Some(true),
            }
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum StartTarget {
        App(AppId),
        Firewall,
        Update(String),
    }

    impl StartTarget {
        fn unit_name(&self) -> String {
            match self {
                Self::App(id) => unit_name(id),
                Self::Firewall => FIREWALL_UNIT_NAME.to_owned(),
                Self::Update(unit) => unit.clone(),
            }
        }

        fn into_failed_event(self, refused: bool) -> LauncherEvent {
            match self {
                Self::App(id) => LauncherEvent::StartFailed { id, refused },
                Self::Firewall => LauncherEvent::OutgoingFailed { refused },
                Self::Update(_) => LauncherEvent::UpdateStartFailed,
            }
        }
    }

    #[derive(Debug)]
    enum PendingOp {
        RequestName,
        AddMatch,
        Reload,
        NodeState,
        TellNavigation,
        StartResetFailed(StartTarget),
        StartUnit(StartTarget),
        StopUnit,
        StopOrphan(AppId),
        PollGetUnit(AppId),
        PollUnitProps { id: AppId, path: String },
        PollServiceProps { id: AppId, snap: UnitSnapshot },
    }

    impl PendingOp {
        fn start_target(&self) -> Option<&StartTarget> {
            match self {
                Self::StartResetFailed(t) | Self::StartUnit(t) => Some(t),
                _ => None,
            }
        }

        fn start_app_id(&self) -> Option<&AppId> {
            match self.start_target() {
                Some(StartTarget::App(id)) => Some(id),
                _ => None,
            }
        }

        fn poll_app_id(&self) -> Option<&AppId> {
            match self {
                Self::PollGetUnit(id)
                | Self::PollUnitProps { id, .. }
                | Self::PollServiceProps { id, .. } => Some(id),
                _ => None,
            }
        }
    }

    /// Non-blocking system D-Bus client with automatic reconnect.
    pub struct BusClient {
        conn: Option<Connection<UnixStream>>,
        pending: HashMap<Serial, PendingOp>,
        events: VecDeque<LauncherEvent>,
        stopped_orphans: VecDeque<AppId>,
        sound: SoundWiring,
        name_owned: bool,
        name_taken: bool,
        visible: bool,
        retry_idx: usize,
        next_retry: Option<Instant>,
    }

    impl BusClient {
        /// Connects to the system bus and queues `RequestName("conn.brw.Browser1000000")`.
        pub fn connect_now(now: Instant) -> Self {
            let mut client = Self {
                conn: None,
                pending: HashMap::new(),
                events: VecDeque::new(),
                stopped_orphans: VecDeque::new(),
                sound: SoundWiring::new(),
                name_owned: false,
                name_taken: false,
                visible: false,
                retry_idx: 0,
                next_retry: None,
            };
            client.try_connect(now);
            client
        }

        /// Returns `(fd, wants_write)` for `poll`, if connected.
        pub fn poll_fd(&self) -> Option<(RawFd, bool)> {
            self.conn.as_ref().map(|c| (c.stream().as_raw_fd(), c.wants_write()))
        }

        /// Returns `true` once `conn.brw.Browser1000000` has been claimed on the bus.
        pub fn is_name_owned(&self) -> bool {
            self.name_owned
        }

        /// Returns `true` if another launcher already owns `conn.brw.Browser1000000`.
        pub fn is_name_taken(&self) -> bool {
            self.name_taken
        }

        /// Returns `true` if the bus connection has completed `Hello`.
        pub fn is_ready(&self) -> bool {
            self.conn.as_ref().is_some_and(Connection::is_ready)
        }

        /// Issues `org.freedesktop.systemd1.Manager.Reload` and reports the outcome via
        /// [`LauncherEvent::ReloadDone`].
        pub fn reload_systemd(&mut self, now: Instant) {
            if self.pending.values().any(|op| matches!(op, PendingOp::Reload)) {
                return;
            }
            let m = Method {
                destination: SYSTEMD_DEST,
                path: SYSTEMD_PATH,
                interface: SYSTEMD_MGR,
                member: "Reload",
            };
            if !self.call_op(m, &Body::new(), now + RELOAD_TIMEOUT, PendingOp::Reload) {
                self.events.push_back(LauncherEvent::ReloadDone(false));
            }
        }

        /// Returns the next monotonic deadline (handshake, call timeout, sound timer, or reconnect).
        pub fn next_deadline(&self) -> Option<Instant> {
            let bus_dl = self.conn.as_ref().and_then(Connection::next_deadline).or(self.next_retry);
            match (bus_dl, self.sound.next_deadline()) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            }
        }

        /// Marks the unit as booted so AudioManager reconciliation and sound grants may proceed.
        pub fn set_sound_booted(&mut self, booted: bool, now: Instant) {
            self.sound.set_booted(self.conn.as_mut(), booted, now);
        }

        /// Returns `true` while a sound D-Bus call to AudioManager is in flight.
        pub fn has_sound_in_flight(&self) -> bool {
            self.sound.has_in_flight()
        }

        /// Handles `SOUND ON` from handover peer `peer`.
        pub fn sound_on(&mut self, peer: u64, now: Instant) {
            self.sound.sound_on(self.conn.as_mut(), peer, now);
        }

        /// Handles `SOUND OFF` or socket EOF from handover peer `peer`.
        pub fn sound_off_or_disconnect(&mut self, peer: u64, now: Instant) {
            self.sound.sound_off_or_disconnect(self.conn.as_mut(), peer, now);
        }

        /// Disconnects `SRC_INTERNET_STEREO` on clean launcher shutdown.
        pub fn sound_shutdown(&mut self, now: Instant) {
            self.sound.sound_shutdown(self.conn.as_mut(), now);
        }

        /// Pops the next `(peer, notice)` sound reply to forward over `window.sock`.
        pub fn pop_sound_reply(&mut self) -> Option<(u64, SoundNotice)> {
            self.sound.pop_reply()
        }

        /// Drives socket I/O, answers portal calls immediately, queues [`LauncherEvent`]s, and
        /// flushes outbound replies. Call [`Self::pop_event`] in a loop and execute each event's
        /// actions before popping the next so `start_app`/`stop_app` can drop stale buffered polls.
        pub fn drive(&mut self, now: Instant) {
            let Some(conn) = self.conn.as_mut() else {
                if self.next_retry.is_none_or(|t| now >= t) {
                    self.try_connect(now);
                }
                return;
            };

            if let Err(err) = conn.drive(now) {
                log(format_args!("nac-launcher: system bus error: {err}"));
                self.disconnect(now);
                return;
            }

            for _ in 0..64 {
                let Some(ev) = self.conn.as_mut().and_then(Connection::pop_event) else {
                    break;
                };
                self.handle_dbus_event(ev, now);
                if self.conn.is_none() {
                    break;
                }
            }

            self.sound.tick(self.conn.as_mut(), now);

            // Flush any portal replies or follow-up calls queued during event handling immediately.
            if let Some(conn) = self.conn.as_mut()
                && conn.wants_write()
                && let Err(err) = conn.drive(now)
            {
                log(format_args!("nac-launcher: system bus flush error: {err}"));
                self.disconnect(now);
            }
        }

        /// Pops the next queued [`LauncherEvent`], if any.
        pub fn pop_event(&mut self) -> Option<LauncherEvent> {
            self.events.pop_front()
        }

        /// Pops the next orphan unit id whose `StopUnit` was accepted (or already absent), so the
        /// caller can safely delete its unit file.
        pub fn pop_stopped_orphan(&mut self) -> Option<AppId> {
            self.stopped_orphans.pop_front()
        }

        /// Stops an orphan `nac-app-<id>.service` unit; once accepted, `id` is returned from
        /// [`Self::pop_stopped_orphan`].
        pub fn stop_orphan(&mut self, id: &AppId, now: Instant) -> bool {
            let mut body = Body::new();
            if body.string(&unit_name(id)).is_err() || body.string("replace").is_err() {
                return false;
            }
            let m = Method {
                destination: SYSTEMD_DEST,
                path: SYSTEMD_PATH,
                interface: SYSTEMD_MGR,
                member: "StopUnit",
            };
            self.call_op(m, &body, now + CALL_TIMEOUT, PendingOp::StopOrphan(id.clone()))
        }

        /// Queries `NodeStateManager.GetNodeState` (deduplicated if one is already in flight).
        pub fn query_node_state(&mut self, now: Instant) {
            if self.pending.values().any(|op| matches!(op, PendingOp::NodeState)) {
                return;
            }
            let m = Method {
                destination: "org.genivi.NodeStateManager",
                path: "/org/genivi/NodeStateManager/Consumer",
                interface: "org.genivi.NodeStateManager.Consumer",
                member: "GetNodeState",
            };
            let _ = self.call_op(m, &Body::new(), now + CALL_TIMEOUT, PendingOp::NodeState);
        }

        /// Tells the unit's navigation the cluster's view, so that it asks for the top screen again.
        pub fn tell_navigation(&mut self, view: MapView, now: Instant) {
            let Some(conn) = self.conn.as_mut().filter(|c| c.is_ready()) else {
                return;
            };
            // A navigation that doesn't run has no map to bring back, and isn't started for it.
            let call = view.call().and_then(|(method, body)| {
                conn.call_no_auto_start(method, &body, now + CALL_TIMEOUT)
            });
            if let Ok(serial) = call {
                self.pending.insert(serial, PendingOp::TellNavigation);
            }
        }

        /// Starts an app as one operation: drops any in-flight or buffered poll for `id`,
        /// clears `<id>.result`, resets failed state, and calls `StartUnit`.
        ///
        /// Unit files are written and reloaded on startup (and after updates/reverts), so starting
        /// an app never writes files or triggers `Reload`.
        pub fn start_app(&mut self, id: &AppId, runtime_dir: &Path, now: Instant) -> StartDispatch {
            // Drop stale in-flight and already-buffered polls for this app so an older Inactive
            // reply cannot overwrite the optimistic Activating state.
            self.drop_unit_polls(id);

            clear_result(runtime_dir, id);
            self.begin_start_chain(StartTarget::App(id.clone()), now)
        }

        /// Starts `nac-firewall.service` using the same non-blocking reset/start chain as apps.
        pub fn start_firewall(&mut self, now: Instant) -> StartDispatch {
            if self.pending.values().any(|op| op.start_target() == Some(&StartTarget::Firewall)) {
                return StartDispatch::Started;
            }
            self.begin_start_chain(StartTarget::Firewall, now)
        }

        /// Starts `nac-update@<instance>.service` for one update or revert operation.
        pub fn start_update(&mut self, op: &UpdateOp, now: Instant) -> StartDispatch {
            let unit = update_unit_instance(op);
            if self
                .pending
                .values()
                .any(|p| matches!(p.start_target(), Some(StartTarget::Update(_))))
            {
                return StartDispatch::Started;
            }
            self.begin_start_chain(StartTarget::Update(unit), now)
        }

        fn begin_start_chain(&mut self, target: StartTarget, now: Instant) -> StartDispatch {
            let mut body = Body::new();
            if body.string(&target.unit_name()).is_err() {
                return StartDispatch::Refused;
            }
            let m = Method {
                destination: SYSTEMD_DEST,
                path: SYSTEMD_PATH,
                interface: SYSTEMD_MGR,
                member: "ResetFailedUnit",
            };
            if self.call_op(m, &body, now + CALL_TIMEOUT, PendingOp::StartResetFailed(target)) {
                StartDispatch::Started
            } else {
                StartDispatch::TransientFail
            }
        }

        /// Stops `nac-app-<id>.service`, cancelling any pending start chain and stale polls for
        /// `id`.
        pub fn stop_app(&mut self, id: &AppId, now: Instant) {
            self.pending.retain(|_, op| op.start_app_id() != Some(id));
            self.drop_unit_polls(id);
            let mut body = Body::new();
            if body.string(&unit_name(id)).is_err() || body.string("replace").is_err() {
                return;
            }
            let m = Method {
                destination: SYSTEMD_DEST,
                path: SYSTEMD_PATH,
                interface: SYSTEMD_MGR,
                member: "StopUnit",
            };
            let _ = self.call_op(m, &body, now + CALL_TIMEOUT, PendingOp::StopUnit);
        }

        fn drop_unit_polls(&mut self, id: &AppId) {
            self.pending.retain(|_, op| op.poll_app_id() != Some(id));
            self.events.retain(|ev| !matches!(ev, LauncherEvent::Unit(uid, _) if uid == id));
        }

        /// Polls systemd for every app in `apps` that has neither a poll nor a start chain in
        /// flight.
        pub fn poll_units(&mut self, apps: &[AppManifest], now: Instant) {
            for app in apps {
                if self.pending.values().any(|op| {
                    op.poll_app_id() == Some(&app.id) || op.start_app_id() == Some(&app.id)
                }) {
                    continue;
                }
                let mut body = Body::new();
                if body.string(&unit_name(&app.id)).is_err() {
                    continue;
                }
                let m = Method {
                    destination: SYSTEMD_DEST,
                    path: SYSTEMD_PATH,
                    interface: SYSTEMD_MGR,
                    member: "GetUnit",
                };
                if !self.call_op(
                    m,
                    &body,
                    now + CALL_TIMEOUT,
                    PendingOp::PollGetUnit(app.id.clone()),
                ) {
                    break;
                }
            }
        }

        fn call_op(
            &mut self,
            method: Method<'_>,
            body: &Body,
            deadline: Instant,
            op: PendingOp,
        ) -> bool {
            let Some(conn) = self.conn.as_mut().filter(|c| c.is_ready()) else {
                return false;
            };
            match conn.call(method, body, deadline) {
                Ok(serial) => {
                    self.pending.insert(serial, op);
                    true
                }
                Err(_) => false,
            }
        }

        fn handle_dbus_event(&mut self, ev: Event, now: Instant) {
            match ev {
                Event::Ready => {
                    self.on_bus_ready_setup(now);
                    self.events.push_back(LauncherEvent::BusReady(true));
                }
                Event::Call(call) => {
                    let handled_sound =
                        self.conn.as_mut().is_some_and(|c| self.sound.handle_call(c, &call, now));
                    if !handled_sound {
                        let resp = portal_response(&call, &mut self.visible);
                        if let Some(vis) = resp.visibility_changed {
                            self.events.push_back(LauncherEvent::Visible(vis));
                        }
                        if let Some(conn) = self.conn.as_mut() {
                            let _ = conn.reply(&call, &resp.reply);
                            for sig in resp.signals {
                                let _ = conn.emit(sig.path, sig.interface, sig.member, &sig.body);
                            }
                        }
                    }
                }
                Event::Signal(sig) => {
                    if sig.interface == "com.ovip.brw.AlDbusPluginServer" {
                        match sig.member.as_str() {
                            "sgnHmiWebBrowserShow" => {
                                self.visible = true;
                                self.events.push_back(LauncherEvent::Visible(true));
                            }
                            "sgnHmiWebBrowserHide" => {
                                self.visible = false;
                                self.events.push_back(LauncherEvent::Visible(false));
                            }
                            "sgnShutDown" => self.events.push_back(LauncherEvent::Shutdown),
                            _ => {}
                        }
                    } else if let Some(conn) = self.conn.as_mut() {
                        let _ = self.sound.handle_signal(conn, &sig, now);
                    }
                }
                Event::Reply { serial, result } => {
                    if let Some(op) = self.pending.remove(&serial) {
                        self.handle_reply(op, result, now);
                    } else if let Some(conn) = self.conn.as_mut() {
                        let _ = self.sound.handle_reply(conn, serial, result, now);
                    }
                }
            }
        }

        fn handle_reply(
            &mut self,
            op: PendingOp,
            result: Result<nac_dbus::Reply, Error>,
            now: Instant,
        ) {
            match op {
                PendingOp::RequestName => match result {
                    Ok(rep) => {
                        if let Ok(mut r) = rep.body.reader("u")
                            && let Ok(code) = r.uint32()
                        {
                            if code == DBUS_REQUEST_NAME_REPLY_EXISTS {
                                self.name_taken = true;
                            } else {
                                self.name_owned = true;
                            }
                        }
                    }
                    Err(err) => log(format_args!("nac-launcher: RequestName failed: {err}")),
                },
                PendingOp::AddMatch | PendingOp::StopUnit => {}
                PendingOp::StopOrphan(id) => match result {
                    Ok(_) => self.stopped_orphans.push_back(id),
                    Err(Error::Service { ref name, .. })
                        if name == "org.freedesktop.systemd1.NoSuchUnit" =>
                    {
                        self.stopped_orphans.push_back(id);
                    }
                    Err(err) => {
                        log(format_args!("nac-launcher: StopUnit for orphan {id} failed: {err}"));
                    }
                },
                PendingOp::Reload => match result {
                    Ok(_) => self.events.push_back(LauncherEvent::ReloadDone(true)),
                    Err(err) => {
                        log(format_args!("nac-launcher: systemd Reload failed: {err}"));
                        self.events.push_back(LauncherEvent::ReloadDone(false));
                    }
                },
                PendingOp::NodeState => {
                    if let Ok(rep) = result {
                        let val = rep
                            .body
                            .reader("ii")
                            .and_then(|mut r| r.int32())
                            .or_else(|_| rep.body.reader("i").and_then(|mut r| r.int32()));
                        if let Ok(state) = val {
                            self.events.push_back(LauncherEvent::NodeState(state));
                        }
                    }
                }
                PendingOp::TellNavigation => {
                    if let Err(err) = result {
                        log(format_args!("nac-launcher: the navigation's map isn't back: {err}"));
                    }
                }
                PendingOp::StartResetFailed(target) => {
                    // ResetFailedUnit on an unknown unit is not an error; proceed to StartUnit.
                    self.step_start_unit(target, now);
                }
                PendingOp::StartUnit(target) => match result {
                    Ok(_) => {
                        if let StartTarget::App(id) = target {
                            self.events.push_back(LauncherEvent::StartAccepted(id));
                        }
                    }
                    Err(err) => {
                        let refused = matches!(err, Error::Service { .. });
                        log(format_args!(
                            "nac-launcher: StartUnit({}) failed: {err}",
                            target.unit_name()
                        ));
                        self.push_start_failed(target, refused);
                    }
                },
                PendingOp::PollGetUnit(id) => match result {
                    Ok(rep) => {
                        if let Ok(mut r) = rep.body.reader("o")
                            && let Ok(path) = r.object_path().map(str::to_owned)
                        {
                            let mut body = Body::new();
                            if body.string("org.freedesktop.systemd1.Unit").is_ok() {
                                let m = Method {
                                    destination: SYSTEMD_DEST,
                                    path: &path,
                                    interface: DBUS_PROPS,
                                    member: "GetAll",
                                };
                                let _ = self.call_op(
                                    m,
                                    &body,
                                    now + CALL_TIMEOUT,
                                    PendingOp::PollUnitProps { id, path: path.clone() },
                                );
                            }
                        }
                    }
                    Err(Error::Service { ref name, .. })
                        if name == "org.freedesktop.systemd1.NoSuchUnit" =>
                    {
                        self.events.push_back(LauncherEvent::Unit(id, UnitSnapshot::default()));
                    }
                    Err(_) => {}
                },
                PendingOp::PollUnitProps { id, path } => {
                    if let Ok(rep) = result {
                        let mut snap = UnitSnapshot::default();
                        if parse_unit_properties(&rep.body, &mut snap).is_ok() {
                            let mut body = Body::new();
                            if body.string("org.freedesktop.systemd1.Service").is_ok() {
                                let m = Method {
                                    destination: SYSTEMD_DEST,
                                    path: &path,
                                    interface: DBUS_PROPS,
                                    member: "GetAll",
                                };
                                let _ = self.call_op(
                                    m,
                                    &body,
                                    now + CALL_TIMEOUT,
                                    PendingOp::PollServiceProps { id, snap },
                                );
                            }
                        }
                    }
                }
                PendingOp::PollServiceProps { id, mut snap } => {
                    if let Ok(rep) = result {
                        let _ = parse_service_properties(&rep.body, &mut snap);
                        if snap.main_pid != 0 {
                            snap.rss_bytes = read_pid_rss_bytes(snap.main_pid);
                        }
                        self.events.push_back(LauncherEvent::Unit(id, snap));
                    }
                }
            }
        }

        fn on_bus_ready_setup(&mut self, now: Instant) {
            let mut req = Body::new();
            if req.string(PORTAL_BUS_NAME).is_ok() {
                req.uint32(DBUS_NAME_FLAG_DO_NOT_QUEUE);
                let m = Method {
                    destination: "org.freedesktop.DBus",
                    path: "/org/freedesktop/DBus",
                    interface: "org.freedesktop.DBus",
                    member: "RequestName",
                };
                let _ = self.call_op(m, &req, now + CALL_TIMEOUT, PendingOp::RequestName);
            }
            let mut rule = Body::new();
            if rule.string("type='signal',interface='com.ovip.brw.AlDbusPluginServer'").is_ok() {
                let m = Method {
                    destination: "org.freedesktop.DBus",
                    path: "/org/freedesktop/DBus",
                    interface: "org.freedesktop.DBus",
                    member: "AddMatch",
                };
                let _ = self.call_op(m, &rule, now + CALL_TIMEOUT, PendingOp::AddMatch);
            }
            if let Some(conn) = self.conn.as_mut() {
                self.sound.on_bus_ready(conn, now);
            }
        }

        fn push_start_failed(&mut self, target: StartTarget, refused: bool) {
            self.events.push_back(target.into_failed_event(refused));
        }

        fn step_start_unit(&mut self, target: StartTarget, now: Instant) {
            let mut body = Body::new();
            if body.string(&target.unit_name()).is_err() || body.string("replace").is_err() {
                self.push_start_failed(target, true);
                return;
            }
            let m = Method {
                destination: SYSTEMD_DEST,
                path: SYSTEMD_PATH,
                interface: SYSTEMD_MGR,
                member: "StartUnit",
            };
            if !self.call_op(m, &body, now + CALL_TIMEOUT, PendingOp::StartUnit(target.clone())) {
                self.push_start_failed(target, false);
            }
        }

        fn try_connect(&mut self, now: Instant) {
            match Connection::connect_unix(
                Path::new(SYSTEM_BUS_PATH),
                Mode::Bus,
                current_uid(),
                now + CALL_TIMEOUT,
            ) {
                Ok(conn) => {
                    self.conn = Some(conn);
                    self.pending.clear();
                    self.name_owned = false;
                    self.retry_idx = 0;
                    self.next_retry = None;
                }
                Err(_) => {
                    let delay =
                        RECONNECT_BACKOFFS[self.retry_idx.min(RECONNECT_BACKOFFS.len() - 1)];
                    self.retry_idx = self.retry_idx.saturating_add(1);
                    self.next_retry = Some(now + delay);
                }
            }
        }

        fn disconnect(&mut self, now: Instant) {
            self.conn = None;
            self.name_owned = false;
            let delay = RECONNECT_BACKOFFS[self.retry_idx.min(RECONNECT_BACKOFFS.len() - 1)];
            self.retry_idx = self.retry_idx.saturating_add(1);
            self.next_retry = Some(now + delay);
            self.events.push_back(LauncherEvent::BusReady(false));
            self.sound.on_bus_lost();
            for (_, op) in self.pending.drain() {
                if let Some(target) = op.start_target().cloned() {
                    self.events.push_back(target.into_failed_event(false));
                }
            }
        }
    }

    fn read_pid_rss_bytes(pid: u32) -> Option<u64> {
        let statm = std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
        parse_statm_rss_bytes(&statm, 4096)
    }

    /// Reads all `/run/nac-launcher/<id>.result` files for `apps`.
    pub fn read_all_results(runtime_dir: &Path, apps: &[AppManifest]) -> BTreeMap<AppId, String> {
        let mut map = BTreeMap::new();
        for app in apps {
            if let Some(text) = crate::units::read_result(runtime_dir, &app.id) {
                map.insert(app.id.clone(), text);
            }
        }
        map
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn systemd_unit_and_service_get_all_properties_decode_and_skip_unknown_keys() {
        let mut unit_body = Body::new();
        unit_body
            .array("{sv}", |a| {
                a.dict_entry(|e| {
                    e.string("ActiveState")?;
                    e.variant("s", |v| {
                        v.string("inactive")?;
                        Ok(())
                    })?;
                    Ok(())
                })?;
                a.dict_entry(|e| {
                    e.string("Job")?;
                    e.variant("(uo)", |v| {
                        v.structure(|j| {
                            j.uint32(42).object_path("/org/freedesktop/systemd1/job/42")?;
                            Ok(())
                        })?;
                        Ok(())
                    })?;
                    Ok(())
                })?;
                a.dict_entry(|e| {
                    e.string("IgnoredFutureProp")?;
                    e.variant("au", |v| {
                        v.array("u", |u| {
                            u.uint32(1).uint32(2);
                            Ok(())
                        })?;
                        Ok(())
                    })?;
                    Ok(())
                })?;
                Ok(())
            })
            .unwrap();

        let mut snap = UnitSnapshot::default();
        parse_unit_properties(&unit_body, &mut snap).unwrap();
        assert_eq!(snap.active_state, ActiveState::Inactive);
        assert!(snap.has_job);
        assert!(snap.is_starting_or_running());

        let mut svc_body = Body::new();
        svc_body
            .array("{sv}", |a| {
                a.dict_entry(|e| {
                    e.string("Result")?;
                    e.variant("s", |v| {
                        v.string("start-limit")?;
                        Ok(())
                    })?;
                    Ok(())
                })?;
                a.dict_entry(|e| {
                    e.string("StatusText")?;
                    e.variant("s", |v| {
                        v.string("Running. Choose Navigation on the display to see it")?;
                        Ok(())
                    })?;
                    Ok(())
                })?;
                a.dict_entry(|e| {
                    e.string("MainPID")?;
                    e.variant("u", |v| {
                        v.uint32(1234);
                        Ok(())
                    })?;
                    Ok(())
                })?;
                Ok(())
            })
            .unwrap();
        parse_service_properties(&svc_body, &mut snap).unwrap();
        assert_eq!(snap.result, "start-limit");
        assert_eq!(snap.main_pid, 1234);
        assert!(snap.status_text.contains("Navigation"));
    }

    #[test]
    fn sound_wiring_over_in_memory_bus_verifies_queue_unique_dest_no_auto_start_and_pause() {
        use nac_dbus::{Event, Mode};
        use std::io::{self, Read, Write};

        #[derive(Default)]
        struct MemStream {
            rx: VecDeque<u8>,
            tx: Vec<u8>,
        }
        impl Read for MemStream {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.rx.is_empty() {
                    return Err(io::Error::new(io::ErrorKind::WouldBlock, "empty"));
                }
                let mut n = 0;
                while n < buf.len() {
                    let Some(b) = self.rx.pop_front() else {
                        break;
                    };
                    buf[n] = b;
                    n += 1;
                }
                Ok(n)
            }
        }
        impl Write for MemStream {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.tx.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        // Minimal wire encoder for broker -> client replies/signals/calls in this test.
        fn encode_raw(
            kind: u8,
            serial: u32,
            reply_to: Option<u32>,
            path: Option<&str>,
            iface: Option<&str>,
            member: Option<&str>,
            body: &Body,
        ) -> Vec<u8> {
            let mut fields = Body::new();
            let push = |f: &mut Body, code: u8, sig: &str, w: &dyn Fn(&mut Body)| {
                f.structure(|s| {
                    s.byte(code);
                    s.variant(sig, |v| {
                        w(v);
                        Ok(())
                    })?;
                    Ok(())
                })
                .unwrap();
            };
            if let Some(p) = path {
                push(&mut fields, 1, "o", &|v| {
                    v.object_path(p).unwrap();
                });
            }
            if let Some(i) = iface {
                push(&mut fields, 2, "s", &|v| {
                    v.string(i).unwrap();
                });
            }
            if let Some(m) = member {
                push(&mut fields, 3, "s", &|v| {
                    v.string(m).unwrap();
                });
            }
            if let Some(r) = reply_to {
                push(&mut fields, 5, "u", &|v| {
                    v.uint32(r);
                });
            }
            if !body.signature().is_empty() {
                push(&mut fields, 8, "g", &|v| {
                    v.dbus_signature(body.signature()).unwrap();
                });
            }
            let hdr_end = (16 + fields.bytes().len()).next_multiple_of(8);
            let mut out = Vec::with_capacity(hdr_end + body.bytes().len());
            out.extend_from_slice(&[b'l', kind, 0, 1]);
            out.extend_from_slice(&(body.bytes().len() as u32).to_le_bytes());
            out.extend_from_slice(&serial.to_le_bytes());
            out.extend_from_slice(&(fields.bytes().len() as u32).to_le_bytes());
            out.extend_from_slice(fields.bytes());
            out.resize(hdr_end, 0);
            out.extend_from_slice(body.bytes());
            out
        }

        struct DecodedMsg {
            kind: u8,
            flags: u8,
            serial: u32,
            dest: Option<String>,
            member: Option<String>,
            error_name: Option<String>,
            raw_body: Vec<u8>,
        }

        // Decodes all queued D-Bus messages from `tx`.
        fn decode_tx(tx: &mut Vec<u8>) -> Vec<DecodedMsg> {
            fn align8(x: usize) -> usize {
                (x + 7) & !7
            }
            fn align4(x: usize) -> usize {
                (x + 3) & !3
            }
            fn read_str(buf: &[u8], pos: &mut usize) -> String {
                *pos = align4(*pos);
                let len = u32::from_le_bytes(buf[*pos..*pos + 4].try_into().unwrap()) as usize;
                *pos += 4;
                let s = std::str::from_utf8(&buf[*pos..*pos + len]).unwrap().to_owned();
                *pos += len + 1;
                s
            }
            let mut out = Vec::new();
            let mut off = 0;
            while off + 16 <= tx.len() {
                let kind = tx[off + 1];
                let flags = tx[off + 2];
                let body_len =
                    u32::from_le_bytes(tx[off + 4..off + 8].try_into().unwrap()) as usize;
                let serial = u32::from_le_bytes(tx[off + 8..off + 12].try_into().unwrap());
                let fields_len =
                    u32::from_le_bytes(tx[off + 12..off + 16].try_into().unwrap()) as usize;
                let hdr_end = align8(16 + fields_len);
                let total = hdr_end + body_len;
                assert!(off + total <= tx.len());
                let fbuf = &tx[off + 16..off + 16 + fields_len];
                let (mut dest, mut member, mut error_name) = (None, None, None);
                let mut pos = 0;
                while pos < fbuf.len() {
                    pos = align8(pos);
                    if pos >= fbuf.len() {
                        break;
                    }
                    let code = fbuf[pos];
                    pos += 1;
                    let sig_len = fbuf[pos] as usize;
                    pos += 1;
                    let vsig = std::str::from_utf8(&fbuf[pos..pos + sig_len]).unwrap();
                    pos += sig_len + 1;
                    match (code, vsig) {
                        (3, "s") => member = Some(read_str(fbuf, &mut pos)),
                        (4, "s") => error_name = Some(read_str(fbuf, &mut pos)),
                        (6, "s") => dest = Some(read_str(fbuf, &mut pos)),
                        (_, "s" | "o") => {
                            let _ = read_str(fbuf, &mut pos);
                        }
                        (_, "g") => {
                            let n = fbuf[pos] as usize;
                            pos += 1 + n + 1;
                        }
                        (_, "u") => {
                            pos = align4(pos) + 4;
                        }
                        _ => panic!("unexpected field ({code}, {vsig})"),
                    }
                }
                let raw_body = tx[off + hdr_end..off + total].to_vec();
                out.push(DecodedMsg { kind, flags, serial, dest, member, error_name, raw_body });
                off += total;
            }
            tx.clear();
            out
        }

        let t0 = Instant::now();
        let mut conn =
            Connection::new(MemStream::default(), Mode::Bus, 0, t0 + Duration::from_secs(5));
        let mut wiring = SoundWiring::new();

        // Complete SASL + Hello handshake.
        conn.drive(t0).unwrap();
        conn.stream_mut().tx.clear();
        conn.stream_mut().rx.extend(b"OK 0123\r\n");
        conn.drive(t0).unwrap();
        let hello_msgs = decode_tx(&mut conn.stream_mut().tx[b"BEGIN\r\n".len()..].to_vec());
        conn.stream_mut().tx.clear();
        let hello_serial = hello_msgs[0].serial;
        let mut hello_rep = Body::new();
        hello_rep.string(":1.99").unwrap();
        conn.stream_mut().rx.extend(encode_raw(
            2,
            1,
            Some(hello_serial),
            None,
            None,
            None,
            &hello_rep,
        ));
        conn.drive(t0).unwrap();
        assert!(matches!(conn.pop_event(), Some(Event::Ready)));

        // 1. on_bus_ready queues RequestName(SRC_BUS_NAME, flags=0) and does NOT query AudioManager before boot.
        wiring.on_bus_ready(&mut conn, t0);
        conn.drive(t0).unwrap();
        let msgs = decode_tx(&mut conn.stream_mut().tx);
        let req =
            msgs.iter().find(|m| m.member.as_deref() == Some("RequestName")).expect("RequestName");
        let name_len = u32::from_le_bytes(req.raw_body[0..4].try_into().unwrap()) as usize;
        assert_eq!(&req.raw_body[4..4 + name_len], SRC_BUS_NAME.as_bytes());
        let flags_off = (4 + name_len + 1 + 3) & !3;
        let req_flags =
            u32::from_le_bytes(req.raw_body[flags_off..flags_off + 4].try_into().unwrap());
        assert_eq!(req_flags, 0, "must queue for com.contiautomotive.internet");
        assert!(
            !msgs.iter().any(|m| m.member.as_deref() == Some("GetNameOwner")),
            "must not query AudioManager before boot"
        );

        // 2. NameAcquired activates ownership even without a RequestName reply; still nothing before boot.
        let mut acq = Body::new();
        acq.string(SRC_BUS_NAME).unwrap();
        conn.stream_mut().rx.extend(encode_raw(
            4,
            2,
            None,
            Some("/org/freedesktop/DBus"),
            Some("org.freedesktop.DBus"),
            Some("NameAcquired"),
            &acq,
        ));
        conn.drive(t0).unwrap();
        if let Some(Event::Signal(sig)) = conn.pop_event() {
            assert!(wiring.handle_signal(&mut conn, &sig, t0));
        }
        conn.drive(t0).unwrap();
        assert!(decode_tx(&mut conn.stream_mut().tx).is_empty());

        // 3. Boot completes -> GetNameOwner(AM_DEST). Simulate first GetNameOwner timing out:
        //    must schedule a retry instead of giving up permanently until AM restarts.
        wiring.set_booted(Some(&mut conn), true, t0);
        conn.drive(t0).unwrap();
        let msgs = decode_tx(&mut conn.stream_mut().tx);
        let gno1 = msgs
            .iter()
            .find(|m| m.member.as_deref() == Some("GetNameOwner"))
            .expect("first GetNameOwner");
        let t_timeout = t0 + SOUND_CALL_TIMEOUT + Duration::from_millis(1);
        conn.drive(t_timeout).unwrap();
        while let Some(ev) = conn.pop_event() {
            if let Event::Reply { serial, result } = ev
                && serial == Serial(gno1.serial)
            {
                assert!(matches!(result, Err(Error::Timeout)));
                assert!(wiring.handle_reply(&mut conn, serial, result, t_timeout));
            }
        }
        let retry_at = wiring.next_deadline().expect("GetNameOwner retry deadline");
        wiring.tick(Some(&mut conn), retry_at);
        conn.drive(retry_at).unwrap();
        let msgs = decode_tx(&mut conn.stream_mut().tx);
        let gno = msgs
            .iter()
            .find(|m| m.member.as_deref() == Some("GetNameOwner"))
            .expect("retried GetNameOwner");
        let mut owner_rep = Body::new();
        owner_rep.string(":1.25").unwrap();
        conn.stream_mut().rx.extend(encode_raw(
            2,
            3,
            Some(gno.serial),
            None,
            None,
            None,
            &owner_rep,
        ));
        conn.drive(retry_at).unwrap();
        if let Some(Event::Reply { serial, result }) = conn.pop_event() {
            assert!(wiring.handle_reply(&mut conn, serial, result, retry_at));
        }
        conn.drive(retry_at).unwrap();
        let t0 = retry_at;
        let msgs = decode_tx(&mut conn.stream_mut().tx);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].flags, 0x02, "NO_AUTO_START must be set on AudioManager calls");
        assert_eq!(msgs[0].dest.as_deref(), Some(":1.25"), "must address unique name");
        assert_eq!(msgs[0].member.as_deref(), Some("GetListMainConnections"));

        // Reply with only radio (src 1, state 2) -> idle.
        let mut list_body = Body::new();
        list_body.int16(0);
        list_body
            .array("(qqqnn)", |a| {
                a.structure(|s| {
                    s.uint16(1).uint16(1).uint16(1).int16(0).int16(2);
                    Ok(())
                })?;
                Ok(())
            })
            .unwrap();
        conn.stream_mut().rx.extend(encode_raw(
            2,
            4,
            Some(msgs[0].serial),
            None,
            None,
            None,
            &list_body,
        ));
        conn.drive(t0).unwrap();
        if let Some(Event::Reply { serial, result }) = conn.pop_event() {
            assert!(wiring.handle_reply(&mut conn, serial, result, t0));
        }

        // 4. SOUND ON -> Query -> Connect(54, 1) to `:1.25` with NO_AUTO_START -> Query sees state=5
        //    (CS_SUSPENDED) -> peer gets SoundNotice::Paused.
        wiring.sound_on(Some(&mut conn), 7, t0);
        assert!(wiring.has_in_flight());
        assert!(wiring.next_deadline().is_some());
        conn.drive(t0).unwrap();
        let q1 = decode_tx(&mut conn.stream_mut().tx);
        assert_eq!(q1[0].flags, 0x02);
        assert_eq!(q1[0].dest.as_deref(), Some(":1.25"));
        conn.stream_mut().rx.extend(encode_raw(
            2,
            5,
            Some(q1[0].serial),
            None,
            None,
            None,
            &list_body,
        ));
        conn.drive(t0).unwrap();
        if let Some(Event::Reply { serial, result }) = conn.pop_event() {
            assert!(wiring.handle_reply(&mut conn, serial, result, t0));
        }
        conn.drive(t0).unwrap();
        let c1 = decode_tx(&mut conn.stream_mut().tx);
        let connect_msg =
            c1.iter().find(|m| m.member.as_deref() == Some("Connect")).expect("Connect");
        assert_eq!(connect_msg.flags, 0x02);
        assert_eq!(connect_msg.dest.as_deref(), Some(":1.25"));

        let mut conn_rep = Body::new();
        conn_rep.int16(0).uint16(3);
        conn.stream_mut().rx.extend(encode_raw(
            2,
            6,
            Some(connect_msg.serial),
            None,
            None,
            None,
            &conn_rep,
        ));
        conn.drive(t0).unwrap();
        if let Some(Event::Reply { serial, result }) = conn.pop_event() {
            assert!(wiring.handle_reply(&mut conn, serial, result, t0));
        }
        conn.drive(t0).unwrap();
        let q2 = decode_tx(&mut conn.stream_mut().tx);
        let mut paused_list = Body::new();
        paused_list.int16(0);
        paused_list
            .array("(qqqnn)", |a| {
                a.structure(|s| {
                    s.uint16(3).uint16(54).uint16(1).int16(0).int16(5);
                    Ok(())
                })?;
                Ok(())
            })
            .unwrap();
        conn.stream_mut().rx.extend(encode_raw(
            2,
            7,
            Some(q2[0].serial),
            None,
            None,
            None,
            &paused_list,
        ));
        conn.drive(t0).unwrap();
        if let Some(Event::Reply { serial, result }) = conn.pop_event() {
            assert!(wiring.handle_reply(&mut conn, serial, result, t0));
        }
        assert_eq!(wiring.pop_reply(), Some((7, SoundNotice::Paused)));

        // 5. AsyncSetSourceState (usi) arrives -> answered with METHOD_RETURN (i) +
        //    AckSetSourceState (ui) AND triggers fresh GetListMainConnections (now CS_CONNECTED=2)
        //    -> SoundNotice::Playing.
        let mut sss = Body::new();
        sss.uint32(42).string("internet").unwrap().int32(1);
        conn.stream_mut().rx.extend(encode_raw(
            1,
            8,
            None,
            Some(SRC_PATH),
            Some(SRC_IFACE),
            Some("AsyncSetSourceState"),
            &sss,
        ));
        conn.drive(t0).unwrap();
        if let Some(Event::Call(call)) = conn.pop_event() {
            assert!(wiring.handle_call(&mut conn, &call, t0));
        }
        conn.drive(t0).unwrap();
        let after_sss = decode_tx(&mut conn.stream_mut().tx);
        let ack = after_sss
            .iter()
            .find(|m| m.member.as_deref() == Some("AckSetSourceState"))
            .expect("AckSetSourceState");
        assert_eq!(ack.raw_body.len(), 8, "AckSetSourceState must encode (ui)");
        assert_eq!(u32::from_le_bytes(ack.raw_body[0..4].try_into().unwrap()), 42);
        assert_eq!(i32::from_le_bytes(ack.raw_body[4..8].try_into().unwrap()), 0);
        let q3 = after_sss
            .iter()
            .find(|m| m.member.as_deref() == Some("GetListMainConnections"))
            .expect("recheck query");
        let mut playing_list = Body::new();
        playing_list.int16(0);
        playing_list
            .array("(qqqnn)", |a| {
                a.structure(|s| {
                    s.uint16(3).uint16(54).uint16(1).int16(0).int16(2);
                    Ok(())
                })?;
                Ok(())
            })
            .unwrap();
        conn.stream_mut().rx.extend(encode_raw(
            2,
            9,
            Some(q3.serial),
            None,
            None,
            None,
            &playing_list,
        ));
        conn.drive(t0).unwrap();
        if let Some(Event::Reply { serial, result }) = conn.pop_event() {
            assert!(wiring.handle_reply(&mut conn, serial, result, t0));
        }
        assert_eq!(wiring.pop_reply(), Some((7, SoundNotice::Playing)));

        // 5b. Unreadable AsyncSetSourceState (wrong signature) -> D-Bus ERROR reply, no ack.
        let mut bad_sss = Body::new();
        bad_sss.uint16(42).string("internet").unwrap().int32(1);
        conn.stream_mut().rx.extend(encode_raw(
            1,
            10,
            None,
            Some(SRC_PATH),
            Some(SRC_IFACE),
            Some("AsyncSetSourceState"),
            &bad_sss,
        ));
        conn.drive(t0).unwrap();
        if let Some(Event::Call(call)) = conn.pop_event() {
            assert!(wiring.handle_call(&mut conn, &call, t0));
        }
        conn.drive(t0).unwrap();
        let err_msgs = decode_tx(&mut conn.stream_mut().tx);
        assert_eq!(err_msgs.len(), 1);
        assert_eq!(err_msgs[0].kind, 3, "unreadable call must reply with D-Bus ERROR");
        assert_eq!(
            err_msgs[0].error_name.as_deref(),
            Some("org.freedesktop.DBus.Error.InvalidArgs")
        );

        // 6. SOUND OFF -> Query -> Disconnect(3) -> Query -> idle, plus tick/shutdown/bus_lost.
        wiring.sound_off_or_disconnect(Some(&mut conn), 7, t0);
        wiring.tick(Some(&mut conn), t0);
        conn.drive(t0).unwrap();
        let q4 = decode_tx(&mut conn.stream_mut().tx);
        assert!(q4.iter().any(|m| m.member.as_deref() == Some("GetListMainConnections")));
        wiring.sound_shutdown(Some(&mut conn), t0);
        wiring.on_bus_lost();
        assert!(!wiring.has_in_flight());
    }
}
