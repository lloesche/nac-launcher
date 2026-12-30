//! System D-Bus client for systemd unit control, NodeStateManager, and portal hosting.
//!
//! Systemd `GetAll` property decoding lives in [`parse_unit_properties`] and
//! [`parse_service_properties`]. Portal replies are delegated to [`crate::portal::portal_response`].

use nac_dbus::{Body, Error};

use crate::units::{ActiveState, UnitSnapshot};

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

    use nac_app::runtime::{RECONNECT_BACKOFFS, current_uid, log};
    use nac_dbus::{Body, Connection, Error, Event, Method, Mode, SYSTEM_BUS_PATH, Serial};

    use super::{parse_service_properties, parse_unit_properties};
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

        /// Returns the next monotonic deadline (handshake, call timeout, or reconnect).
        pub fn next_deadline(&self) -> Option<Instant> {
            self.conn.as_ref().and_then(Connection::next_deadline).or(self.next_retry)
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
                    self.request_portal_name_and_match(now);
                    self.events.push_back(LauncherEvent::BusReady(true));
                }
                Event::Call(call) => {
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
                    }
                }
                Event::Reply { serial, result } => {
                    if let Some(op) = self.pending.remove(&serial) {
                        self.handle_reply(op, result, now);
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

        fn request_portal_name_and_match(&mut self, now: Instant) {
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
}
