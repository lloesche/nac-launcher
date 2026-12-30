//! Pure, I/O-free launcher state machine.
//!
//! One plain [`Launcher`] struct holds the discovered apps, autostart switches, latest systemd
//! unit snapshots (`Option<UnitSnapshot>`, where `None` means not yet polled), result texts,
//! ignition level, scroll/gesture state, and the small [`Memory`] persisted to
//! `/run/nac-launcher/state.toml`. Nothing starts until the system bus is ready and every app has
//! a known snapshot.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::layout::{HeaderTone, HitTarget, LAYOUT, Page, RowView, StatusTone, SwitchView};
use crate::manifest::{AppId, AppKind, AppManifest};
use crate::units::{ActiveState, MEMORY_LIMIT_BYTES, UnitSnapshot};

/// Node state at or above which the unit is ready to autostart apps.
pub const READY_NODE_STATE: i32 = 5;

/// Fallback deadline from boot after which autostart proceeds even if node state never reached 5.
pub const BOOT_FALLBACK_DEADLINE: Duration = Duration::from_secs(180);

/// Maximum time the serial queue waits for one started app to become ready or finish.
pub const QUEUE_STEP_TIMEOUT: Duration = Duration::from_secs(20);

/// Interval after which a `StopUnit` sent to replace another dashboard is retried if still
/// deactivating (covers a lost `StopUnit` over a bus hiccup).
pub const STOP_RETRY_INTERVAL: Duration = Duration::from_secs(4);

/// Monotonic backoff before retrying `StartUnit("nac-firewall.service")` after a transient bus
/// failure.
pub const OUTGOING_RETRY_BACKOFF: Duration = Duration::from_secs(5);

/// Rolling window for counting launcher starts toward safe mode (10 minutes).
pub const SAFE_MODE_WINDOW_SECS: u64 = 600;

/// Number of starts within [`SAFE_MODE_WINDOW_SECS`] that triggers sticky safe mode.
pub const SAFE_MODE_THRESHOLD: usize = 4;

/// Interval between node-state queries while waiting for the unit to finish booting.
pub const NODE_STATE_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Unit polling interval while the page is visible, a start is in progress, or any app is still
/// unknown.
pub const FAST_UNIT_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Unit polling interval while idle and hidden.
pub const SLOW_UNIT_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Maximum number of startup systemd `Reload` attempts before giving up and letting starts try.
pub const MAX_RELOAD_ATTEMPTS: usize = 4;

/// Result text written to `/run/nac-launcher/<id>.result` when an app exceeds 200 MiB RSS.
pub const OOM_RESULT_TEXT: &str = "Stopped: used too much memory";

/// Why an app was placed into the serial start queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QueueReason {
    Boot,
    Ignition,
    User,
}

/// One pending start in [`Memory::queue`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueItem {
    pub id: AppId,
    pub reason: QueueReason,
}

/// Small state that survives a crash/restart of the launcher, saved as a whole to
/// `/run/nac-launcher/state.toml`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Memory {
    /// Monotonic boot-uptime seconds of recent launcher starts (pruned to 10 minutes).
    #[serde(default)]
    pub starts: Vec<u64>,
    /// Sticky safe mode until the next boot: autostart is off and switches are disabled.
    #[serde(default)]
    pub safe_mode: bool,
    /// Whether the `on_boot` apps have already been queued for this boot.
    #[serde(default)]
    pub booted: bool,
    /// Whether ignition was already observed as on (level-based, so `unknown -> on` fires once).
    #[serde(default)]
    pub ignition_on: bool,
    /// Pending starts waiting their turn.
    #[serde(default)]
    pub queue: Vec<QueueItem>,
}

/// Input event delivered to [`Launcher::handle`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// Periodic tick (drives node-state polling, queue timeouts, and stop retries).
    Tick,
    /// System D-Bus connection readiness changed.
    BusReady(bool),
    /// The portal showed or hid the launcher page.
    Visible(bool),
    /// Fresh snapshot of one app's systemd unit.
    Unit(AppId, UnitSnapshot),
    /// Latest `/run/nac-launcher/<id>.result` texts for apps.
    Results(BTreeMap<AppId, String>),
    /// Unit's `NodeStateManager` state (`>= 5` means ready).
    NodeState(i32),
    /// Result of the startup systemd `Reload` call (`true` = succeeded, `false` = failed).
    ReloadDone(bool),
    /// Ignition level from `nac_app::runtime::Ignition` (`None` = unknown).
    Ignition(Option<bool>),
    /// Whether the persistent switches `Store` failed its last write (eMMC full / read-only).
    StoreFailed(bool),
    /// systemd accepted `StartUnit` for `id`; the item now leaves [`Memory::queue`].
    StartAccepted(AppId),
    /// `StartUnit` failed for `id`. When `refused` is `true`, systemd rejected it and it leaves
    /// the queue; when `false` (transient bus loss), it stays queued for retry.
    StartFailed { id: AppId, refused: bool },
    /// `StartUnit` failed for `nac-firewall.service`. Transient failures (`refused == false`) are
    /// retried after [`OUTGOING_RETRY_BACKOFF`].
    OutgoingFailed { refused: bool },
    /// Touch press in page coordinates.
    TouchDown { x: i32, y: i32 },
    /// Touch movement in page coordinates.
    TouchMove { x: i32, y: i32 },
    /// Touch release in page coordinates.
    TouchUp { x: i32, y: i32 },
    /// Touch gesture cancelled by compositor or compositor disconnect.
    TouchCancel,
    /// `SIGTERM`: exit the launcher and leave all running apps alone.
    Sigterm,
    /// Unit shutdown (`/run/prohibit_service_start` or portal `sgnShutDown`): stop apps and exit.
    Shutdown,
}

/// Side effect emitted by [`Launcher::handle`] for the thin I/O shell to execute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Reset failed state and start `nac-app-<id>.service` (one operation in `dbus.rs`).
    Start(AppId),
    /// Stop `nac-app-<id>.service`.
    Stop(AppId),
    /// Write `reason` to `/run/nac-launcher/<id>.result` and stop `nac-app-<id>.service`.
    StopWithReason { id: AppId, reason: String, rss_bytes: Option<u64> },
    /// Persist [`Launcher::memory`] to `/run/nac-launcher/state.toml`.
    SaveMemory,
    /// Persist [`Launcher::switches`] via `Store`.
    SaveSwitches,
    /// Query `NodeStateManager.GetNodeState`.
    QueryNodeState,
    /// Reload systemd once after boot so newly written unit files are known.
    ReloadSystemd,
    /// Log that startup `Reload` failed repeatedly and the launcher is proceeding without it.
    ReloadGaveUp,
    /// Start `nac-firewall.service` to allow outgoing IPv4 connections.
    AllowOutgoing,
    /// Exit the launcher process.
    Exit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Gesture {
    start_x: i32,
    start_y: i32,
    start_scroll: i32,
    dragging: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ActiveStart {
    id: AppId,
    started_at: Duration,
    /// `true` while waiting for systemd's `StartUnit` reply (`StartAccepted` / `StartFailed`).
    awaiting_accept: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WantedStop {
    reason: Option<String>,
    rss_bytes: Option<u64>,
    last_sent: Option<Duration>,
}

/// Startup systemd `Reload` state (not persisted in [`Memory`] so a restarted launcher always
/// reloads once after boot).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReloadState {
    Pending,
    InFlight { retry_idx: usize },
    RetryAt { at: Duration, retry_idx: usize },
    Done,
}

/// The launcher core: one plain struct, no I/O, no hidden clock.
pub struct Launcher {
    apps: Vec<AppManifest>,
    switches: BTreeMap<AppId, bool>,
    units: BTreeMap<AppId, Option<UnitSnapshot>>,
    unit_errors: BTreeSet<AppId>,
    results: BTreeMap<AppId, String>,
    wanted_stops: BTreeMap<AppId, WantedStop>,
    bus_ready: bool,
    reload: ReloadState,
    ignition: Option<bool>,
    node_state: Option<i32>,
    last_node_query: Option<Duration>,
    firmware_ok: bool,
    store_failed: bool,
    visible: bool,
    scroll_px: i32,
    gesture: Option<Gesture>,
    active_start: Option<ActiveStart>,
    /// Earliest monotonic time at which `nac-firewall.service` may be started (`None` once
    /// dispatched or permanently refused).
    outgoing: Option<Duration>,
    shutting_down: bool,
    memory: Memory,
}

impl Launcher {
    /// Creates a new launcher core from loaded manifests, saved switches, recovered RAM memory,
    /// and the startup firmware check result. All unit snapshots start as `None` (unknown).
    pub fn new(
        apps: Vec<AppManifest>,
        switches: BTreeMap<AppId, bool>,
        memory: Memory,
        firmware_ok: bool,
    ) -> Self {
        let units = apps.iter().map(|a| (a.id.clone(), None)).collect();
        Self {
            apps,
            switches,
            units,
            unit_errors: BTreeSet::new(),
            results: BTreeMap::new(),
            wanted_stops: BTreeMap::new(),
            bus_ready: false,
            reload: ReloadState::Pending,
            ignition: None,
            node_state: None,
            last_node_query: None,
            firmware_ok,
            store_failed: false,
            visible: false,
            scroll_px: 0,
            gesture: None,
            active_start: None,
            outgoing: Some(Duration::ZERO),
            shutting_down: false,
            memory,
        }
    }

    /// Counts this launcher start before creating the window or drawing the first picture.
    ///
    /// Four or more starts within 10 minutes enter sticky safe mode until the next boot.
    pub fn record_start(&mut self, now: Duration) -> Vec<Action> {
        let now_secs = now.as_secs();
        let cutoff = now_secs.saturating_sub(SAFE_MODE_WINDOW_SECS);
        self.memory.starts.retain(|&ts| ts >= cutoff && ts <= now_secs);
        self.memory.starts.push(now_secs);
        if self.memory.starts.len() >= SAFE_MODE_THRESHOLD {
            self.memory.safe_mode = true;
            self.memory.queue.retain(|item| item.reason == QueueReason::User);
        }
        vec![Action::SaveMemory]
    }

    /// Records app ids whose unit files could not be written at startup so they show an error in
    /// each app's row and cannot be started.
    pub fn set_unit_errors(&mut self, errors: BTreeSet<AppId>) {
        self.unit_errors = errors;
    }

    /// Returns the persistent RAM memory to be written to `/run/nac-launcher/state.toml`.
    pub fn memory(&self) -> &Memory {
        &self.memory
    }

    /// Returns the current user autostart switch map.
    pub fn switches(&self) -> &BTreeMap<AppId, bool> {
        &self.switches
    }

    /// Returns the discovered app manifests.
    pub fn apps(&self) -> &[AppManifest] {
        &self.apps
    }

    /// Returns whether the page is currently visible.
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// Returns how often the shell should poll systemd for unit snapshots.
    pub fn unit_poll_interval(&self) -> Duration {
        if self.visible
            || self.reload != ReloadState::Done
            || !self.all_units_known()
            || !self.memory.queue.is_empty()
            || self.active_start.is_some()
            || !self.wanted_stops.is_empty()
        {
            FAST_UNIT_POLL_INTERVAL
        } else {
            SLOW_UNIT_POLL_INTERVAL
        }
    }

    /// Returns whether the launcher still needs periodic 1 s node-state polling at `now`.
    pub fn needs_node_state(&self, now: Duration) -> bool {
        !self.boot_ready(now)
    }

    /// Handles one event at monotonic time `now` (time since boot) and returns actions to perform.
    pub fn handle(&mut self, event: Event, now: Duration) -> Vec<Action> {
        if self.shutting_down {
            return Vec::new();
        }
        let mut actions = Vec::new();
        let mut memory_dirty = false;

        match event {
            Event::Tick => {
                self.maybe_query_node_state(now, &mut actions);
                self.maybe_reload_systemd(now, &mut actions);
                self.maybe_allow_outgoing(now, &mut actions);
                self.check_boot_and_ignition(now, &mut memory_dirty);
                self.flush_wanted_stops(now, &mut actions);
                self.advance_queue(now, &mut actions, &mut memory_dirty);
            }
            Event::BusReady(ready) => {
                self.bus_ready = ready;
                if ready {
                    self.maybe_query_node_state(now, &mut actions);
                    self.maybe_reload_systemd(now, &mut actions);
                    self.maybe_allow_outgoing(now, &mut actions);
                    self.flush_wanted_stops(now, &mut actions);
                    self.advance_queue(now, &mut actions, &mut memory_dirty);
                } else {
                    if self.reload != ReloadState::Done {
                        self.reload = ReloadState::Pending;
                    }
                    for ws in self.wanted_stops.values_mut() {
                        ws.last_sent = None;
                    }
                }
            }
            Event::Visible(visible) => {
                self.visible = visible;
                if !visible {
                    self.end_gesture();
                }
            }
            Event::Unit(id, snap) => {
                // Any poll arriving while a StartUnit chain for this app is still in flight is
                // necessarily from before systemd accepted our start; ignore it so it cannot
                // overwrite the optimistic Activating state.
                if self.active_start.as_ref().is_some_and(|a| a.id == id && a.awaiting_accept) {
                    return actions;
                }
                if snap.is_stopped() {
                    self.wanted_stops.remove(&id);
                }
                let over_mem = snap
                    .is_starting_or_running()
                    .then_some(snap.rss_bytes)
                    .flatten()
                    .filter(|&rss| rss > MEMORY_LIMIT_BYTES);
                self.units.insert(id.clone(), Some(snap));
                if let Some(rss) = over_mem {
                    self.request_stop(
                        id,
                        Some(OOM_RESULT_TEXT.to_owned()),
                        Some(rss),
                        now,
                        &mut actions,
                    );
                }
                self.flush_wanted_stops(now, &mut actions);
                self.advance_queue(now, &mut actions, &mut memory_dirty);
            }
            Event::Results(results) => {
                self.results = results;
            }
            Event::NodeState(state) => {
                self.node_state = Some(state);
                self.maybe_reload_systemd(now, &mut actions);
                self.maybe_allow_outgoing(now, &mut actions);
                self.check_boot_and_ignition(now, &mut memory_dirty);
                self.advance_queue(now, &mut actions, &mut memory_dirty);
            }
            Event::ReloadDone(ok) => {
                if ok {
                    self.reload = ReloadState::Done;
                    self.maybe_allow_outgoing(now, &mut actions);
                    self.advance_queue(now, &mut actions, &mut memory_dirty);
                } else if let ReloadState::InFlight { retry_idx } = self.reload {
                    let next_idx = retry_idx.saturating_add(1);
                    if next_idx >= MAX_RELOAD_ATTEMPTS {
                        self.reload = ReloadState::Done;
                        actions.push(Action::ReloadGaveUp);
                        self.maybe_allow_outgoing(now, &mut actions);
                        self.advance_queue(now, &mut actions, &mut memory_dirty);
                    } else {
                        let backoffs = nac_app::runtime::RECONNECT_BACKOFFS;
                        let delay = backoffs[retry_idx.min(backoffs.len() - 1)];
                        self.reload = ReloadState::RetryAt { at: now + delay, retry_idx: next_idx };
                    }
                }
            }
            Event::Ignition(level) => {
                self.ignition = level;
                match level {
                    Some(true) => {
                        self.check_boot_and_ignition(now, &mut memory_dirty);
                        self.advance_queue(now, &mut actions, &mut memory_dirty);
                    }
                    Some(false) => {
                        if self.memory.ignition_on {
                            self.memory.ignition_on = false;
                            memory_dirty = true;
                        }
                        let prev_len = self.memory.queue.len();
                        self.memory.queue.retain(|item| item.reason != QueueReason::Ignition);
                        if self.memory.queue.len() != prev_len {
                            memory_dirty = true;
                        }
                        let to_stop: Vec<AppId> = self
                            .apps
                            .iter()
                            .filter(|a| {
                                a.kind == AppKind::Task
                                    && self
                                        .unit(&a.id)
                                        .is_none_or(UnitSnapshot::is_starting_or_running)
                            })
                            .map(|a| a.id.clone())
                            .collect();
                        for id in to_stop {
                            self.request_stop(id, None, None, now, &mut actions);
                        }
                    }
                    None => {}
                }
            }
            Event::StoreFailed(failed) => {
                self.store_failed = failed;
            }
            Event::StartAccepted(id) => {
                if let Some(pos) = self.memory.queue.iter().position(|item| item.id == id) {
                    self.memory.queue.remove(pos);
                    memory_dirty = true;
                }
                if let Some(ref mut active) = self.active_start
                    && active.id == id
                {
                    active.awaiting_accept = false;
                }
            }
            Event::StartFailed { id, refused } => {
                if self.active_start.as_ref().is_some_and(|a| a.id == id) {
                    self.active_start = None;
                }
                if refused {
                    if self.unit(&id).is_some_and(|s| {
                        s.active_state == ActiveState::Activating && s.main_pid == 0
                    }) {
                        self.units.insert(id.clone(), Some(UnitSnapshot::default()));
                    }
                    if let Some(pos) = self.memory.queue.iter().position(|item| item.id == id) {
                        self.memory.queue.remove(pos);
                        memory_dirty = true;
                    }
                    self.advance_queue(now, &mut actions, &mut memory_dirty);
                } else {
                    // After a lost bus, systemd may have started the unit: treat as unknown until
                    // the next poll.
                    self.units.insert(id, None);
                }
            }
            Event::OutgoingFailed { refused } => {
                if !refused {
                    self.outgoing = Some(now + OUTGOING_RETRY_BACKOFF);
                }
            }
            Event::TouchDown { x, y } => {
                if self.visible && (LAYOUT.list_top..LAYOUT.list_bottom).contains(&y) {
                    self.gesture = Some(Gesture {
                        start_x: x,
                        start_y: y,
                        start_scroll: self.scroll_px,
                        dragging: false,
                    });
                }
            }
            Event::TouchMove { x, y } => {
                if let Some(ref mut g) = self.gesture {
                    let dx = (x - g.start_x).abs();
                    let dy = (y - g.start_y).abs();
                    if !g.dragging && dx.max(dy) >= LAYOUT.drag_threshold_px {
                        g.dragging = true;
                    }
                    if g.dragging {
                        let max_scroll = Page::max_scroll(self.apps.len());
                        self.scroll_px = (g.start_scroll + (g.start_y - y)).clamp(0, max_scroll);
                    }
                }
            }
            Event::TouchUp { x, y } => {
                if let Some(g) = self.gesture.take() {
                    if g.dragging {
                        self.snap_scroll();
                    } else if let Some(target) = self.page().hit_test(x, y) {
                        self.handle_tap(target, now, &mut actions, &mut memory_dirty);
                    }
                }
            }
            Event::TouchCancel => {
                self.end_gesture();
            }
            Event::Sigterm => {
                self.shutting_down = true;
                actions.push(Action::Exit);
            }
            Event::Shutdown => {
                self.shutting_down = true;
                for app in &self.apps {
                    if self.unit(&app.id).is_some_and(UnitSnapshot::is_starting_or_running) {
                        actions.push(Action::Stop(app.id.clone()));
                    }
                }
                actions.push(Action::Exit);
            }
        }

        if memory_dirty {
            actions.push(Action::SaveMemory);
        }
        actions
    }

    /// Computes the pure [`Page`] view model from the current state and unit snapshots.
    pub fn page(&self) -> Page {
        let (header_text, header_tone) = if !self.firmware_ok {
            ("Unsupported firmware version".to_owned(), HeaderTone::Error)
        } else if self.memory.safe_mode {
            ("Safe mode: autostart is off".to_owned(), HeaderTone::Warning)
        } else if self.store_failed {
            ("Storage full: settings won't be saved".to_owned(), HeaderTone::Warning)
        } else {
            ("Applications".to_owned(), HeaderTone::Normal)
        };

        let mut rows = Vec::with_capacity(self.apps.len());
        let mut any_autostart = false;
        for (i, app) in self.apps.iter().enumerate() {
            let y = LAYOUT.list_top + (i as i32) * LAYOUT.row_height - self.scroll_px;
            let (status, status_tone) = self.row_status(app);
            let switch = if app.can_autostart() {
                any_autostart = true;
                if self.memory.safe_mode {
                    Some(SwitchView::Disabled)
                } else if self.autostart_enabled(app) {
                    Some(SwitchView::On)
                } else {
                    Some(SwitchView::Off)
                }
            } else {
                None
            };
            rows.push(RowView {
                id: app.id.clone(),
                name: app.name.clone(),
                status,
                status_tone,
                switch,
                y,
            });
        }

        Page {
            header_text,
            header_tone,
            show_autostart_column: any_autostart,
            rows,
            scroll_px: self.scroll_px,
            scrollbar: Page::scrollbar_for(self.apps.len(), self.scroll_px),
        }
    }

    fn all_units_known(&self) -> bool {
        self.apps.iter().all(|a| self.unit(&a.id).is_some())
    }

    fn boot_ready(&self, now: Duration) -> bool {
        self.node_state.is_some_and(|s| s >= READY_NODE_STATE) || now >= BOOT_FALLBACK_DEADLINE
    }

    fn maybe_query_node_state(&mut self, now: Duration, actions: &mut Vec<Action>) {
        if self.boot_ready(now) || !self.bus_ready {
            return;
        }
        let due = self
            .last_node_query
            .is_none_or(|last| now.saturating_sub(last) >= NODE_STATE_POLL_INTERVAL);
        if due {
            self.last_node_query = Some(now);
            actions.push(Action::QueryNodeState);
        }
    }

    fn maybe_reload_systemd(&mut self, now: Duration, actions: &mut Vec<Action>) {
        if !self.bus_ready || !self.boot_ready(now) {
            return;
        }
        let next_idx = match self.reload {
            ReloadState::Pending => Some(0),
            ReloadState::RetryAt { at, retry_idx } if now >= at => Some(retry_idx),
            _ => None,
        };
        if let Some(retry_idx) = next_idx {
            self.reload = ReloadState::InFlight { retry_idx };
            actions.push(Action::ReloadSystemd);
        }
    }

    fn maybe_allow_outgoing(&mut self, now: Duration, actions: &mut Vec<Action>) {
        let Some(next_try) = self.outgoing else {
            return;
        };
        if self.reload != ReloadState::Done
            || !self.boot_ready(now)
            || !self.firmware_ok
            || !self.bus_ready
            || now < next_try
        {
            return;
        }
        self.outgoing = None;
        actions.push(Action::AllowOutgoing);
    }

    fn check_boot_and_ignition(&mut self, now: Duration, memory_dirty: &mut bool) {
        if !self.boot_ready(now) {
            return;
        }

        if !self.memory.booted {
            self.memory.booted = true;
            *memory_dirty = true;
            if self.firmware_ok && !self.memory.safe_mode {
                let ids: Vec<AppId> = self
                    .apps
                    .iter()
                    .filter(|a| a.on_boot && self.autostart_enabled(a))
                    .map(|a| a.id.clone())
                    .collect();
                for id in ids {
                    self.enqueue_unique(id, QueueReason::Boot, memory_dirty);
                }
            }
        }

        if self.ignition == Some(true) && !self.memory.ignition_on {
            self.memory.ignition_on = true;
            *memory_dirty = true;
            if self.firmware_ok && !self.memory.safe_mode {
                let ids: Vec<AppId> = self
                    .apps
                    .iter()
                    .filter(|a| a.on_ignition && self.autostart_enabled(a))
                    .map(|a| a.id.clone())
                    .collect();
                for id in ids {
                    self.enqueue_unique(id, QueueReason::Ignition, memory_dirty);
                }
            }
        }
    }

    fn enqueue_unique(&mut self, id: AppId, reason: QueueReason, memory_dirty: &mut bool) {
        if self.memory.queue.iter().any(|item| item.id == id) {
            return;
        }
        self.memory.queue.push(QueueItem { id, reason });
        *memory_dirty = true;
    }

    fn advance_queue(&mut self, now: Duration, actions: &mut Vec<Action>, memory_dirty: &mut bool) {
        if self.shutting_down
            || !self.firmware_ok
            || !self.bus_ready
            || self.reload != ReloadState::Done
            || !self.all_units_known()
        {
            return;
        }

        if let Some(ref active) = self.active_start {
            let timed_out = now.saturating_sub(active.started_at) >= QUEUE_STEP_TIMEOUT;
            let settled = !active.awaiting_accept
                && self.unit(&active.id).is_some_and(UnitSnapshot::is_settled);
            if settled || timed_out {
                self.active_start = None;
            } else {
                return;
            }
        }

        while let Some(front) = self.memory.queue.first().cloned() {
            let Some(app) = self.apps.iter().find(|a| a.id == front.id).cloned() else {
                self.memory.queue.remove(0);
                *memory_dirty = true;
                continue;
            };

            if self.unit_errors.contains(&app.id) {
                self.memory.queue.remove(0);
                *memory_dirty = true;
                continue;
            }

            if front.reason != QueueReason::User && self.memory.safe_mode {
                self.memory.queue.remove(0);
                *memory_dirty = true;
                continue;
            }

            // Skip only apps that are currently starting or running; a stopping (`Deactivating`)
            // app is started again so a short ignition off/on doesn't drop it.
            if self.unit(&app.id).is_some_and(UnitSnapshot::is_starting_or_running) {
                self.memory.queue.remove(0);
                *memory_dirty = true;
                continue;
            }

            if app.kind == AppKind::Top
                && let Some(other_id) = self.other_busy_top(&app.id)
            {
                if front.reason == QueueReason::User {
                    self.request_stop(other_id, None, None, now, actions);
                    // Keep the tapped dashboard at the head until the old one is gone.
                    return;
                }
                // Autostart never replaces a running or starting dashboard.
                self.memory.queue.remove(0);
                *memory_dirty = true;
                continue;
            }

            // Do not pop `memory.queue` yet: the item leaves once systemd accepts or refuses it.
            self.wanted_stops.remove(&app.id);
            self.units.insert(
                app.id.clone(),
                Some(UnitSnapshot {
                    active_state: ActiveState::Activating,
                    ..UnitSnapshot::default()
                }),
            );
            self.active_start =
                Some(ActiveStart { id: app.id.clone(), started_at: now, awaiting_accept: true });
            actions.push(Action::Start(app.id));
            return;
        }
    }

    fn handle_tap(
        &mut self,
        target: HitTarget,
        now: Duration,
        actions: &mut Vec<Action>,
        memory_dirty: &mut bool,
    ) {
        match target {
            HitTarget::App(id) => {
                if !self.firmware_ok || !self.all_units_known() {
                    return;
                }
                let Some(app) = self.apps.iter().find(|a| a.id == id).cloned() else {
                    return;
                };
                if self.unit(&id).is_some_and(UnitSnapshot::is_starting_or_running) {
                    let prev_len = self.memory.queue.len();
                    self.memory.queue.retain(|item| item.id != id);
                    if self.memory.queue.len() != prev_len {
                        *memory_dirty = true;
                    }
                    self.request_stop(id, None, None, now, actions);
                } else if !self.unit_errors.contains(&id) {
                    if app.kind == AppKind::Top {
                        // A driver's dashboard tap supersedes any queued dashboard (autostart or
                        // user) and goes to the head so `advance_queue` stops the current one.
                        self.memory.queue.retain(|item| {
                            !self.apps.iter().any(|a| a.id == item.id && a.kind == AppKind::Top)
                        });
                        if let Some(ref active) = self.active_start
                            && self.apps.iter().any(|a| a.id == active.id && a.kind == AppKind::Top)
                        {
                            self.active_start = None;
                        }
                        self.memory.queue.insert(0, QueueItem { id, reason: QueueReason::User });
                    } else {
                        self.memory.queue.retain(|item| item.id != id);
                        self.memory.queue.push(QueueItem { id, reason: QueueReason::User });
                    }
                    *memory_dirty = true;
                    self.advance_queue(now, actions, memory_dirty);
                }
            }
            HitTarget::AutostartOff(id) => {
                if self.memory.safe_mode {
                    return;
                }
                if self.switches.get(&id).copied() != Some(false) {
                    self.switches.insert(id, false);
                    actions.push(Action::SaveSwitches);
                }
            }
            HitTarget::AutostartOn(id) => {
                if self.memory.safe_mode {
                    return;
                }
                if self.switches.get(&id).copied() != Some(true) {
                    self.switches.insert(id, true);
                    actions.push(Action::SaveSwitches);
                }
            }
        }
    }

    fn request_stop(
        &mut self,
        id: AppId,
        reason: Option<String>,
        rss_bytes: Option<u64>,
        now: Duration,
        actions: &mut Vec<Action>,
    ) {
        if self.active_start.as_ref().is_some_and(|a| a.id == id) {
            self.active_start = None;
        }
        self.wanted_stops
            .entry(id)
            .and_modify(|ws| {
                if reason.is_some() {
                    ws.reason = reason.clone();
                }
                if rss_bytes.is_some() {
                    ws.rss_bytes = rss_bytes;
                }
            })
            .or_insert(WantedStop { reason, rss_bytes, last_sent: None });
        self.flush_wanted_stops(now, actions);
    }

    fn flush_wanted_stops(&mut self, now: Duration, actions: &mut Vec<Action>) {
        if !self.bus_ready {
            return;
        }
        let ids: Vec<AppId> = self.wanted_stops.keys().cloned().collect();
        for id in ids {
            if self.unit(&id).is_some_and(UnitSnapshot::is_stopped) {
                self.wanted_stops.remove(&id);
                continue;
            }
            let due = self.wanted_stops.get(&id).is_some_and(|ws| {
                ws.last_sent.is_none_or(|t| now.saturating_sub(t) >= STOP_RETRY_INTERVAL)
            });
            if due {
                let (reason, rss_bytes) =
                    self.wanted_stops.get_mut(&id).map_or((None, None), |ws| {
                        ws.last_sent = Some(now);
                        (ws.reason.clone(), ws.rss_bytes.take())
                    });
                self.units.insert(
                    id.clone(),
                    Some(UnitSnapshot {
                        active_state: ActiveState::Deactivating,
                        ..UnitSnapshot::default()
                    }),
                );
                if let Some(reason) = reason {
                    actions.push(Action::StopWithReason { id, reason, rss_bytes });
                } else {
                    actions.push(Action::Stop(id));
                }
            }
        }
    }

    fn other_busy_top(&self, id: &AppId) -> Option<AppId> {
        self.apps
            .iter()
            .find(|other| {
                other.kind == AppKind::Top
                    && &other.id != id
                    && self.unit(&other.id).is_some_and(|s| !s.is_stopped())
            })
            .map(|a| a.id.clone())
    }

    fn unit(&self, id: &AppId) -> Option<&UnitSnapshot> {
        self.units.get(id).and_then(Option::as_ref)
    }

    fn autostart_enabled(&self, app: &AppManifest) -> bool {
        self.switches.get(&app.id).copied().unwrap_or(false)
    }

    fn row_status(&self, app: &AppManifest) -> (String, StatusTone) {
        let queued = self.memory.queue.iter().any(|item| item.id == app.id);
        let Some(snap) = self.unit(&app.id) else {
            if self.unit_errors.contains(&app.id) {
                return ("Couldn't prepare app".to_owned(), StatusTone::Error);
            }
            return if queued {
                ("Starting…".to_owned(), StatusTone::Normal)
            } else {
                ("Off".to_owned(), StatusTone::Normal)
            };
        };
        match snap.active_state {
            ActiveState::Active => {
                if !snap.status_text.is_empty() {
                    (snap.status_text.clone(), StatusTone::Running)
                } else {
                    ("Running".to_owned(), StatusTone::Running)
                }
            }
            ActiveState::Activating => ("Starting…".to_owned(), StatusTone::Normal),
            ActiveState::Deactivating => ("Stopping…".to_owned(), StatusTone::Normal),
            ActiveState::Inactive if snap.has_job || queued => {
                ("Starting…".to_owned(), StatusTone::Normal)
            }
            ActiveState::Failed => {
                if self.unit_errors.contains(&app.id) {
                    ("Couldn't prepare app".to_owned(), StatusTone::Error)
                } else if let Some(result_text) = self.results.get(&app.id) {
                    (result_text.clone(), StatusTone::Warning)
                } else if snap.result == "start-limit" {
                    ("Stopped: crashed too often".to_owned(), StatusTone::Error)
                } else {
                    ("Crashed".to_owned(), StatusTone::Error)
                }
            }
            ActiveState::Inactive | ActiveState::Unknown => {
                if self.unit_errors.contains(&app.id) {
                    ("Couldn't prepare app".to_owned(), StatusTone::Error)
                } else if let Some(result_text) = self.results.get(&app.id) {
                    let tone = if result_text.starts_with("Stopped:") {
                        StatusTone::Warning
                    } else {
                        StatusTone::Normal
                    };
                    (result_text.clone(), tone)
                } else {
                    ("Off".to_owned(), StatusTone::Normal)
                }
            }
        }
    }

    fn snap_scroll(&mut self) {
        let max_scroll = Page::max_scroll(self.apps.len());
        let snapped =
            ((self.scroll_px + LAYOUT.row_height / 2) / LAYOUT.row_height) * LAYOUT.row_height;
        self.scroll_px = snapped.clamp(0, max_scroll);
    }

    fn end_gesture(&mut self) {
        if let Some(g) = self.gesture.take()
            && g.dragging
        {
            self.snap_scroll();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn id(s: &str) -> AppId {
        AppId::parse(s).unwrap()
    }

    fn app(name: &str, kind: AppKind, on_boot: bool, on_ignition: bool) -> AppManifest {
        AppManifest {
            id: id(name),
            version: crate::manifest::AppVersion::parse("0.1.0").unwrap(),
            name: name.to_owned(),
            icon: None,
            program: name.to_owned(),
            kind,
            on_boot,
            on_ignition,
            dir: PathBuf::from(format!("/mnt/mmc_ovip_rw/apps/{name}-0.1.0.app")),
        }
    }

    fn snap(state: ActiveState) -> UnitSnapshot {
        UnitSnapshot { active_state: state, ..UnitSnapshot::default() }
    }

    fn ready_launcher(
        apps: Vec<AppManifest>,
        switches: BTreeMap<AppId, bool>,
        memory: Memory,
        firmware_ok: bool,
    ) -> Launcher {
        let ids: Vec<AppId> = apps.iter().map(|a| a.id.clone()).collect();
        let mut l = Launcher::new(apps, switches, memory, firmware_ok);
        l.handle(Event::BusReady(true), Duration::from_secs(1));
        l.handle(Event::ReloadDone(true), Duration::from_secs(1));
        for app_id in ids {
            l.handle(Event::Unit(app_id, snap(ActiveState::Inactive)), Duration::from_secs(1));
        }
        l
    }

    #[test]
    fn crash_with_running_dashboard_and_queued_second_waits_for_all_snapshots_first() {
        // Launcher restarted with `van-diesel` queued while `light-foot` is already running.
        let apps = vec![
            app("light-foot", AppKind::Top, false, true),
            app("van-diesel", AppKind::Top, false, true),
        ];
        let mem = Memory {
            booted: true,
            ignition_on: true,
            queue: vec![QueueItem { id: id("van-diesel"), reason: QueueReason::Ignition }],
            ..Memory::default()
        };
        let mut l = Launcher::new(apps, BTreeMap::new(), mem, true);
        l.handle(Event::BusReady(true), Duration::from_secs(20));
        l.handle(Event::ReloadDone(true), Duration::from_secs(20));

        // First poll returns van-diesel = Inactive, light-foot is still None (unknown):
        // nothing must start yet!
        let a1 = l.handle(
            Event::Unit(id("van-diesel"), snap(ActiveState::Inactive)),
            Duration::from_secs(21),
        );
        assert!(!a1.iter().any(|a| matches!(a, Action::Start(_))));

        // Second poll returns light-foot = Active: autostart van-diesel must be skipped, NOT
        // started beside the running dashboard.
        let a2 = l.handle(
            Event::Unit(id("light-foot"), snap(ActiveState::Active)),
            Duration::from_secs(21),
        );
        assert!(!a2.iter().any(|a| matches!(a, Action::Start(_))));
        assert!(l.memory().queue.is_empty());
    }

    #[test]
    fn two_starts_with_overlapping_poll_do_not_start_second_early() {
        // First start is in flight; Tick and a pending-job snapshot must not start the second app
        // until StartAccepted + settled snapshot.
        let apps = vec![
            app("a-first", AppKind::Task, true, false),
            app("b-second", AppKind::Task, true, false),
        ];
        let switches = BTreeMap::from([(id("a-first"), true), (id("b-second"), true)]);
        let mut l = ready_launcher(apps, switches, Memory::default(), true);

        let a1 = l.handle(Event::NodeState(7), Duration::from_secs(10));
        assert!(a1.contains(&Action::Start(id("a-first"))));
        // Core optimistically marks a-first as Starting… and keeps it in queue until accepted.
        assert_eq!(l.page().rows[0].status, "Starting…");
        assert_eq!(l.memory().queue.len(), 2);

        // Tick before StartAccepted must not start b-second.
        assert!(
            !l.handle(Event::Tick, Duration::from_secs(11))
                .contains(&Action::Start(id("b-second")))
        );

        // systemd accepts StartUnit -> a-first leaves queue, still waits for settled snapshot.
        let a_acc = l.handle(Event::StartAccepted(id("a-first")), Duration::from_secs(11));
        assert!(a_acc.contains(&Action::SaveMemory));
        assert_eq!(l.memory().queue.len(), 1);

        // Poll reports Inactive with pending Job -> still waiting.
        let pending_job = UnitSnapshot {
            active_state: ActiveState::Inactive,
            has_job: true,
            ..UnitSnapshot::default()
        };
        let a2 = l.handle(Event::Unit(id("a-first"), pending_job), Duration::from_secs(12));
        assert!(!a2.contains(&Action::Start(id("b-second"))));

        // Bus drops: snapshot stays "Starting…", nothing starts while bus is down.
        l.handle(Event::BusReady(false), Duration::from_secs(13));
        assert_eq!(l.page().rows[0].status, "Starting…");
        let a_down = l.handle(
            Event::Unit(id("a-first"), snap(ActiveState::Inactive)),
            Duration::from_secs(13),
        );
        assert!(!a_down.contains(&Action::Start(id("b-second"))));

        // Bus returns: b-second starts now.
        let a_up = l.handle(Event::BusReady(true), Duration::from_secs(14));
        assert!(a_up.contains(&Action::Start(id("b-second"))));
    }

    #[test]
    fn stale_inactive_poll_in_same_round_as_start_does_not_start_second_dashboard() {
        // a-task finishes and starts light-foot; a stale Unit(light-foot, Inactive) arrives before
        // StartAccepted(light-foot), followed by StartAccepted and Tick. van-diesel must NOT start
        // beside light-foot.
        let apps = vec![
            app("a-task", AppKind::Task, true, false),
            app("light-foot", AppKind::Top, true, false),
            app("van-diesel", AppKind::Top, true, false),
        ];
        let switches = BTreeMap::from([
            (id("a-task"), true),
            (id("light-foot"), true),
            (id("van-diesel"), true),
        ]);
        let mut l = ready_launcher(apps, switches, Memory::default(), true);

        let a0 = l.handle(Event::NodeState(7), Duration::from_secs(10));
        assert!(a0.contains(&Action::Start(id("a-task"))));
        l.handle(Event::StartAccepted(id("a-task")), Duration::from_secs(10));

        // 1. Unit(a-task, Active) finishes a-task and starts light-foot.
        let a1 =
            l.handle(Event::Unit(id("a-task"), snap(ActiveState::Active)), Duration::from_secs(11));
        assert!(a1.contains(&Action::Start(id("light-foot"))));

        // 2. Stale Unit(light-foot, Inactive) arrives before StartAccepted(light-foot).
        let a2 = l.handle(
            Event::Unit(id("light-foot"), snap(ActiveState::Inactive)),
            Duration::from_secs(11),
        );
        assert!(!a2.contains(&Action::Start(id("van-diesel"))));

        // 3. StartAccepted(light-foot), then Tick: light-foot is still Activating, so van-diesel
        // must NOT start beside it.
        let a3 = l.handle(Event::StartAccepted(id("light-foot")), Duration::from_secs(11));
        assert!(!a3.contains(&Action::Start(id("van-diesel"))));
        let a4 = l.handle(Event::Tick, Duration::from_secs(11));
        assert!(!a4.contains(&Action::Start(id("van-diesel"))));
    }

    #[test]
    fn tapping_dashboard_b_while_autostart_a_is_starting_stops_a_and_retries_lost_stop() {
        // Autostart dashboard A is just starting, driver taps B.
        let apps = vec![
            app("light-foot", AppKind::Top, true, false),
            app("van-diesel", AppKind::Top, false, false),
        ];
        let switches = BTreeMap::from([(id("light-foot"), true)]);
        let mut l = ready_launcher(apps, switches, Memory::default(), true);
        l.handle(Event::Visible(true), Duration::from_secs(10));

        let a1 = l.handle(Event::NodeState(7), Duration::from_secs(10));
        assert!(a1.contains(&Action::Start(id("light-foot"))));

        // Driver taps row 1 (van-diesel) while light-foot is still Activating.
        l.handle(Event::TouchDown { x: 200, y: 145 }, Duration::from_secs(11));
        let a_tap = l.handle(Event::TouchUp { x: 200, y: 145 }, Duration::from_secs(11));
        assert!(a_tap.contains(&Action::Stop(id("light-foot"))));
        assert!(!a_tap.contains(&Action::Start(id("van-diesel"))));

        // Tick 1 s later: StopUnit is NOT spammed while waiting.
        assert!(
            !l.handle(Event::Tick, Duration::from_secs(12))
                .contains(&Action::Stop(id("light-foot")))
        );

        // If StopUnit was lost and light-foot is still Deactivating after 4 s, Stop is retried.
        let a_retry = l.handle(Event::Tick, Duration::from_secs(15));
        assert!(a_retry.contains(&Action::Stop(id("light-foot"))));

        // Once light-foot becomes Inactive, van-diesel starts.
        let a_go = l.handle(
            Event::Unit(id("light-foot"), snap(ActiveState::Inactive)),
            Duration::from_secs(16),
        );
        assert!(a_go.contains(&Action::Start(id("van-diesel"))));
    }

    #[test]
    fn ignition_off_and_on_within_one_poll_and_second_tap_on_starting_app() {
        // Ignition off during a start chain, then back on before any poll arrives (using the
        // core's own optimistic Activating/Deactivating states).
        let apps = vec![app("stt", AppKind::Task, false, true)];
        let switches = BTreeMap::from([(id("stt"), true)]);
        let mut l = ready_launcher(apps, switches, Memory::default(), true);
        l.handle(Event::NodeState(7), Duration::from_secs(10));

        let a_start = l.handle(Event::Ignition(Some(true)), Duration::from_secs(11));
        assert!(a_start.contains(&Action::Start(id("stt"))));

        // Ignition turns OFF before any poll arrives -> core knows stt is Activating, emits Stop
        // and marks it Deactivating.
        let a_off = l.handle(Event::Ignition(Some(false)), Duration::from_secs(11));
        assert!(a_off.contains(&Action::Stop(id("stt"))));

        // Ignition turns back ON before any poll arrives -> core knows stt is Deactivating, calls
        // Start anyway!
        let a_on = l.handle(Event::Ignition(Some(true)), Duration::from_secs(12));
        assert!(a_on.contains(&Action::Start(id("stt"))));

        // A second tap on a starting app stops it immediately without waiting for a poll.
        l.handle(Event::Visible(true), Duration::from_secs(12));
        l.handle(Event::TouchDown { x: 200, y: 70 }, Duration::from_secs(13));
        let a_stop = l.handle(Event::TouchUp { x: 200, y: 70 }, Duration::from_secs(13));
        assert!(a_stop.contains(&Action::Stop(id("stt"))));
    }

    #[test]
    fn start_is_not_lost_when_bus_drops_during_start_chain() {
        // Transient StartFailed (refused=false) keeps the item in the queue.
        let apps = vec![app("stt", AppKind::Task, true, false)];
        let switches = BTreeMap::from([(id("stt"), true)]);
        let mut l = ready_launcher(apps, switches, Memory::default(), true);

        let a1 = l.handle(Event::NodeState(7), Duration::from_secs(10));
        assert!(a1.contains(&Action::Start(id("stt"))));

        // Bus drops mid-start chain -> BusReady(false) then transient StartFailed.
        // State becomes unknown (None) until the next poll confirms whether systemd started it.
        l.handle(Event::BusReady(false), Duration::from_secs(11));
        l.handle(Event::StartFailed { id: id("stt"), refused: false }, Duration::from_secs(11));
        assert_eq!(l.memory().queue.len(), 1);

        // Bus reconnects: nothing starts until poll reports stt's real state.
        let a_wait = l.handle(Event::BusReady(true), Duration::from_secs(12));
        assert!(!a_wait.contains(&Action::Start(id("stt"))));

        // Poll reports Inactive -> stt starts again automatically!
        let a_retry =
            l.handle(Event::Unit(id("stt"), snap(ActiveState::Inactive)), Duration::from_secs(12));
        assert!(a_retry.contains(&Action::Start(id("stt"))));
    }

    #[test]
    fn lost_stop_during_bus_outage_or_oom_is_retried_until_stopped() {
        let apps = vec![app("stt", AppKind::Task, false, true)];
        let switches = BTreeMap::from([(id("stt"), true)]);
        let mut l = ready_launcher(apps, switches, Memory::default(), true);
        l.handle(Event::NodeState(7), Duration::from_secs(10));
        l.handle(Event::Ignition(Some(true)), Duration::from_secs(11));
        l.handle(Event::StartAccepted(id("stt")), Duration::from_secs(11));
        l.handle(Event::Unit(id("stt"), snap(ActiveState::Active)), Duration::from_secs(12));

        // Bus goes away while ignition turns OFF -> stop is remembered and sent when bus returns.
        l.handle(Event::BusReady(false), Duration::from_secs(13));
        let a_off = l.handle(Event::Ignition(Some(false)), Duration::from_secs(13));
        assert!(!a_off.contains(&Action::Stop(id("stt"))));
        let a_re = l.handle(Event::BusReady(true), Duration::from_secs(14));
        assert!(a_re.contains(&Action::Stop(id("stt"))));

        // If still Active 4 s later, Stop is retried.
        l.handle(Event::Unit(id("stt"), snap(ActiveState::Active)), Duration::from_secs(16));
        let a_retry = l.handle(Event::Tick, Duration::from_secs(18));
        assert!(a_retry.contains(&Action::Stop(id("stt"))));
    }

    #[test]
    fn first_ignition_of_the_day_from_unknown_to_on_starts_ignition_apps_once() {
        let apps = vec![app("stt", AppKind::Task, false, true)];
        let switches = BTreeMap::from([(id("stt"), true)]);
        let mut l = ready_launcher(apps, switches, Memory::default(), true);

        assert!(l.handle(Event::Ignition(Some(true)), Duration::from_secs(5)).is_empty());
        let actions = l.handle(Event::NodeState(7), Duration::from_secs(10));
        assert!(actions.contains(&Action::Start(id("stt"))));
        l.handle(Event::StartAccepted(id("stt")), Duration::from_secs(10));
        assert!(l.memory().ignition_on);

        let mut restarted = ready_launcher(
            vec![app("stt", AppKind::Task, false, true)],
            BTreeMap::from([(id("stt"), true)]),
            l.memory().clone(),
            true,
        );
        assert!(
            !restarted
                .handle(Event::NodeState(7), Duration::from_secs(15))
                .contains(&Action::Start(id("stt")))
        );
        assert!(
            !restarted
                .handle(Event::Ignition(Some(true)), Duration::from_secs(16))
                .contains(&Action::Start(id("stt")))
        );
    }

    #[test]
    fn two_dashboards_with_autostart_do_not_replace_running_dashboard() {
        let apps = vec![
            app("light-foot", AppKind::Top, false, true),
            app("van-diesel", AppKind::Top, false, true),
        ];
        let switches = BTreeMap::from([(id("light-foot"), true), (id("van-diesel"), true)]);
        let mut l = ready_launcher(apps, switches, Memory::default(), true);
        l.handle(Event::NodeState(7), Duration::from_secs(10));

        let a1 = l.handle(Event::Ignition(Some(true)), Duration::from_secs(11));
        assert!(a1.contains(&Action::Start(id("light-foot"))));
        l.handle(Event::StartAccepted(id("light-foot")), Duration::from_secs(11));

        let a2 = l.handle(
            Event::Unit(id("light-foot"), snap(ActiveState::Active)),
            Duration::from_secs(12),
        );
        assert!(!a2.contains(&Action::Start(id("van-diesel"))));
        assert!(!a2.contains(&Action::Stop(id("light-foot"))));
        assert!(l.memory().queue.is_empty());
    }

    #[test]
    fn task_result_text_and_memory_limit_are_shown_and_oom_not_spammed() {
        let apps = vec![
            app("stt", AppKind::Task, false, false),
            app("van-diesel", AppKind::Top, false, false),
        ];
        let mut l = ready_launcher(apps, BTreeMap::new(), Memory::default(), true);

        l.handle(Event::Unit(id("stt"), snap(ActiveState::Failed)), Duration::from_secs(10));
        l.handle(
            Event::Results(BTreeMap::from([(
                id("stt"),
                "The car didn't switch it off".to_owned(),
            )])),
            Duration::from_secs(10),
        );
        assert_eq!(l.page().rows[0].status, "The car didn't switch it off");
        assert_eq!(l.page().rows[0].status_tone, StatusTone::Warning);

        let over_mem = UnitSnapshot {
            active_state: ActiveState::Active,
            rss_bytes: Some(MEMORY_LIMIT_BYTES + 1),
            ..UnitSnapshot::default()
        };
        let a_oom =
            l.handle(Event::Unit(id("van-diesel"), over_mem.clone()), Duration::from_secs(15));
        assert!(a_oom.contains(&Action::StopWithReason {
            id: id("van-diesel"),
            reason: OOM_RESULT_TEXT.to_owned(),
            rss_bytes: Some(MEMORY_LIMIT_BYTES + 1),
        }));
        let a_repeat = l.handle(Event::Unit(id("van-diesel"), over_mem), Duration::from_secs(16));
        assert!(!a_repeat.iter().any(|a| matches!(a, Action::StopWithReason { .. })));
    }

    #[test]
    fn node_state_polled_every_second_and_three_minute_fallback_from_boot() {
        let apps = vec![app("boot-app", AppKind::Task, true, false)];
        let switches = BTreeMap::from([(id("boot-app"), true)]);
        let mut l = ready_launcher(apps, switches, Memory::default(), true);

        assert!(l.handle(Event::Tick, Duration::from_secs(10)).contains(&Action::QueryNodeState));
        assert!(!l.handle(Event::Tick, Duration::from_secs(10)).contains(&Action::QueryNodeState));
        assert!(l.handle(Event::Tick, Duration::from_secs(11)).contains(&Action::QueryNodeState));
        assert!(
            !l.handle(Event::NodeState(3), Duration::from_secs(12))
                .contains(&Action::Start(id("boot-app")))
        );

        let a_fb = l.handle(Event::Tick, Duration::from_secs(180));
        assert!(a_fb.contains(&Action::Start(id("boot-app"))));
        assert!(!a_fb.contains(&Action::QueryNodeState));
    }

    #[test]
    fn sigterm_leaves_apps_running_while_unit_shutdown_stops_them() {
        let apps = vec![app("van-diesel", AppKind::Top, false, false)];
        let mut l1 = ready_launcher(apps.clone(), BTreeMap::new(), Memory::default(), true);
        l1.handle(
            Event::Unit(id("van-diesel"), snap(ActiveState::Active)),
            Duration::from_secs(10),
        );
        assert_eq!(l1.handle(Event::Sigterm, Duration::from_secs(11)), vec![Action::Exit]);

        let mut l2 = ready_launcher(apps, BTreeMap::new(), Memory::default(), true);
        l2.handle(
            Event::Unit(id("van-diesel"), snap(ActiveState::Active)),
            Duration::from_secs(10),
        );
        assert_eq!(
            l2.handle(Event::Shutdown, Duration::from_secs(11)),
            vec![Action::Stop(id("van-diesel")), Action::Exit]
        );
    }

    #[test]
    fn fourth_start_in_ten_minutes_enters_sticky_safe_mode_and_preserves_switches() {
        let apps = vec![app("stt", AppKind::Task, true, true)];
        let switches = BTreeMap::from([(id("stt"), true)]);
        let mut mem = Memory::default();

        for secs in [10u64, 20, 30, 40] {
            let mut l = Launcher::new(apps.clone(), switches.clone(), mem, true);
            l.record_start(Duration::from_secs(secs));
            mem = l.memory().clone();
        }
        assert!(mem.safe_mode);

        let mut l = ready_launcher(apps, switches, mem, true);
        assert!(
            !l.handle(Event::NodeState(7), Duration::from_secs(50))
                .contains(&Action::Start(id("stt")))
        );

        let page = l.page();
        assert_eq!(page.header_text, "Safe mode: autostart is off");
        assert_eq!(page.header_tone, HeaderTone::Warning);
        assert_eq!(page.rows[0].switch, Some(SwitchView::Disabled));
        assert_eq!(l.switches().get(&id("stt")), Some(&true));
    }

    #[test]
    fn header_priority_wrong_firmware_over_safe_mode_over_storage_and_blocks_starts() {
        let apps = vec![app("stt", AppKind::Task, true, false)];
        let switches = BTreeMap::from([(id("stt"), true)]);
        let mem = Memory { safe_mode: true, ..Memory::default() };
        let mut l = ready_launcher(apps, switches, mem, false);
        l.handle(Event::StoreFailed(true), Duration::from_secs(10));
        l.handle(Event::Visible(true), Duration::from_secs(10));

        assert_eq!(l.page().header_text, "Unsupported firmware version");
        assert_eq!(l.page().header_tone, HeaderTone::Error);

        l.handle(Event::TouchDown { x: 200, y: 60 }, Duration::from_secs(11));
        let a = l.handle(Event::TouchUp { x: 200, y: 60 }, Duration::from_secs(11));
        assert!(!a.iter().any(|act| matches!(act, Action::Start(_))));
    }

    #[test]
    fn hiding_page_cancels_active_gesture_without_rescanning() {
        let apps = vec![app("stt", AppKind::Task, false, false)];
        let mut l = ready_launcher(apps, BTreeMap::new(), Memory::default(), true);
        assert!(l.handle(Event::Visible(true), Duration::from_secs(10)).is_empty());

        l.handle(Event::TouchDown { x: 200, y: 60 }, Duration::from_secs(11));
        l.handle(Event::Visible(false), Duration::from_secs(12));
        assert!(l.handle(Event::TouchUp { x: 200, y: 60 }, Duration::from_secs(13)).is_empty());
    }

    #[test]
    fn start_limit_failure_shows_message_and_manual_tap_starts_again() {
        let apps = vec![app("van-diesel", AppKind::Top, false, false)];
        let mut l = ready_launcher(apps, BTreeMap::new(), Memory::default(), true);
        l.handle(Event::Visible(true), Duration::from_secs(10));
        l.handle(
            Event::Unit(
                id("van-diesel"),
                UnitSnapshot {
                    active_state: ActiveState::Failed,
                    result: "start-limit".to_owned(),
                    ..UnitSnapshot::default()
                },
            ),
            Duration::from_secs(10),
        );
        assert_eq!(l.page().rows[0].status, "Stopped: crashed too often");
        assert_eq!(l.page().rows[0].status_tone, StatusTone::Error);

        l.handle(Event::TouchDown { x: 200, y: 60 }, Duration::from_secs(11));
        let a = l.handle(Event::TouchUp { x: 200, y: 60 }, Duration::from_secs(11));
        assert!(a.contains(&Action::Start(id("van-diesel"))));
    }

    #[test]
    fn scroll_drag_cancels_tap_and_snaps_to_row_boundary() {
        let apps: Vec<AppManifest> =
            (0..6).map(|i| app(&format!("app-{i}"), AppKind::Task, false, false)).collect();
        let mut l = ready_launcher(apps, BTreeMap::new(), Memory::default(), true);
        l.handle(Event::Visible(true), Duration::from_secs(10));

        l.handle(Event::TouchDown { x: 200, y: 200 }, Duration::from_secs(11));
        l.handle(Event::TouchMove { x: 200, y: 145 }, Duration::from_secs(11));
        assert!(l.handle(Event::TouchUp { x: 200, y: 145 }, Duration::from_secs(11)).is_empty());
        assert_eq!(l.page().scroll_px, 80);
        let sb = l.page().scrollbar.unwrap();
        assert_eq!((sb.first_visible, sb.last_visible, sb.total), (2, 5, 6));
    }

    #[test]
    fn queue_advances_after_20_second_timeout_and_on_refused_start() {
        let apps = vec![
            app("a-slow", AppKind::Top, true, false),
            app("b-next", AppKind::Task, true, false),
            app("c-third", AppKind::Task, true, false),
        ];
        let switches =
            BTreeMap::from([(id("a-slow"), true), (id("b-next"), true), (id("c-third"), true)]);
        let mut l = ready_launcher(apps, switches, Memory::default(), true);

        let a1 = l.handle(Event::NodeState(7), Duration::from_secs(10));
        assert!(a1.contains(&Action::Start(id("a-slow"))));
        l.handle(Event::StartAccepted(id("a-slow")), Duration::from_secs(10));

        l.handle(Event::Unit(id("a-slow"), snap(ActiveState::Activating)), Duration::from_secs(20));
        let a2 = l.handle(Event::Tick, Duration::from_secs(30));
        assert!(a2.contains(&Action::Start(id("b-next"))));

        let a3 = l.handle(
            Event::StartFailed { id: id("b-next"), refused: true },
            Duration::from_secs(31),
        );
        assert!(a3.contains(&Action::Start(id("c-third"))));
    }

    #[test]
    fn safe_mode_prunes_starts_older_than_ten_minutes() {
        let mut mem = Memory::default();
        for secs in [10u64, 20, 30] {
            let mut l = Launcher::new(Vec::new(), BTreeMap::new(), mem, true);
            l.record_start(Duration::from_secs(secs));
            mem = l.memory().clone();
        }
        assert!(!mem.safe_mode);
        let mut l = Launcher::new(Vec::new(), BTreeMap::new(), mem, true);
        l.record_start(Duration::from_secs(700));
        assert!(!l.memory().safe_mode);
        assert_eq!(l.memory().starts, vec![700]);
    }

    #[test]
    fn autostart_switch_taps_toggle_preference_and_safe_mode_ignores_them() {
        let apps = vec![app("stt", AppKind::Task, false, true)];
        let mut l = ready_launcher(apps, BTreeMap::new(), Memory::default(), true);
        l.handle(Event::Visible(true), Duration::from_secs(10));

        l.handle(Event::TouchDown { x: 700, y: 70 }, Duration::from_secs(11));
        assert_eq!(
            l.handle(Event::TouchUp { x: 700, y: 70 }, Duration::from_secs(11)),
            vec![Action::SaveSwitches]
        );
        assert_eq!(l.switches().get(&id("stt")), Some(&true));

        l.handle(Event::TouchDown { x: 620, y: 70 }, Duration::from_secs(12));
        assert_eq!(
            l.handle(Event::TouchUp { x: 620, y: 70 }, Duration::from_secs(12)),
            vec![Action::SaveSwitches]
        );
        assert_eq!(l.switches().get(&id("stt")), Some(&false));
    }

    #[test]
    fn empty_page_and_four_row_page_hide_scrollbar() {
        let empty = Launcher::new(Vec::new(), BTreeMap::new(), Memory::default(), true);
        assert!(empty.page().rows.is_empty());
        assert!(empty.page().scrollbar.is_none());

        let four: Vec<AppManifest> =
            (0..4).map(|i| app(&format!("app-{i}"), AppKind::Task, false, false)).collect();
        let l4 = Launcher::new(four, BTreeMap::new(), Memory::default(), true);
        assert!(l4.page().scrollbar.is_none());
    }

    #[test]
    fn memory_state_toml_roundtrip_preserves_queue_and_flags() {
        let mem = Memory {
            starts: vec![12, 45, 90],
            safe_mode: false,
            booted: true,
            ignition_on: true,
            queue: vec![QueueItem { id: id("van-diesel"), reason: QueueReason::User }],
        };
        let encoded = toml::to_string_pretty(&mem).unwrap();
        let decoded: Memory = toml::from_str(&encoded).unwrap();
        assert_eq!(decoded, mem);
    }

    #[test]
    fn unreadable_apps_dir_and_bad_toml_fall_back_to_empty() {
        let dir = std::env::temp_dir().join(format!("nac_scan_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let scan = crate::manifest::scan_apps(&dir);
        assert!(scan.apps.is_empty());
        assert!(!scan.complete);

        let bad_app = dir.join("broken-app-0.1.0.app");
        std::fs::create_dir_all(&bad_app).unwrap();
        std::fs::write(bad_app.join("app.toml"), b"not = [valid").unwrap();
        let scan2 = crate::manifest::scan_apps(&dir);
        assert!(scan2.apps.is_empty());
        assert!(!scan2.complete);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_reload_waits_for_boot_retries_with_backoff_and_survives_bus_loss_or_crash() {
        let apps = vec![app("boot-app", AppKind::Task, true, false)];
        let switches = BTreeMap::from([(id("boot-app"), true)]);
        let mut l = Launcher::new(apps.clone(), switches.clone(), Memory::default(), true);
        l.handle(Event::BusReady(true), Duration::from_secs(1));
        l.handle(Event::Unit(id("boot-app"), snap(ActiveState::Inactive)), Duration::from_secs(1));

        // Before unit has booted (NodeState < 5): no Reload and no Start yet.
        assert!(
            !l.handle(Event::NodeState(3), Duration::from_secs(5)).contains(&Action::ReloadSystemd)
        );

        // Unit reaches NodeState 5: ReloadSystemd is emitted, Start waits for ReloadDone(true).
        let a_boot = l.handle(Event::NodeState(5), Duration::from_secs(10));
        assert!(a_boot.contains(&Action::ReloadSystemd));
        assert!(!a_boot.contains(&Action::Start(id("boot-app"))));

        // Reload fails -> waits 1 s before retry 1, then 2 s before retry 2.
        l.handle(Event::ReloadDone(false), Duration::from_secs(10));
        assert!(!l.handle(Event::Tick, Duration::from_secs(10)).contains(&Action::ReloadSystemd));
        assert!(l.handle(Event::Tick, Duration::from_secs(11)).contains(&Action::ReloadSystemd));

        l.handle(Event::ReloadDone(false), Duration::from_secs(11));
        assert!(!l.handle(Event::Tick, Duration::from_secs(12)).contains(&Action::ReloadSystemd));
        assert!(l.handle(Event::Tick, Duration::from_secs(13)).contains(&Action::ReloadSystemd));

        // Bus drops while Reload is in flight -> retries immediately when bus returns.
        l.handle(Event::BusReady(false), Duration::from_secs(14));
        let a_bus = l.handle(Event::BusReady(true), Duration::from_secs(15));
        assert!(a_bus.contains(&Action::ReloadSystemd));
        assert!(!a_bus.contains(&Action::Start(id("boot-app"))));

        // Crash before ReloadDone: a restarted launcher with recovered Memory still reloads once
        // before starting anything!
        let mut restarted = Launcher::new(apps, switches, l.memory().clone(), true);
        restarted.handle(Event::BusReady(true), Duration::from_secs(20));
        restarted.handle(
            Event::Unit(id("boot-app"), snap(ActiveState::Inactive)),
            Duration::from_secs(20),
        );
        let a_re = restarted.handle(Event::NodeState(7), Duration::from_secs(21));
        assert!(a_re.contains(&Action::ReloadSystemd));
        assert!(!a_re.contains(&Action::Start(id("boot-app"))));

        // Once Reload succeeds, queued boot-app starts immediately.
        let a_go = restarted.handle(Event::ReloadDone(true), Duration::from_secs(22));
        assert!(a_go.contains(&Action::Start(id("boot-app"))));
    }

    #[test]
    fn startup_reload_gives_up_after_max_failures_and_lets_starts_proceed() {
        let apps = vec![app("boot-app", AppKind::Task, true, false)];
        let switches = BTreeMap::from([(id("boot-app"), true)]);
        let mut l = Launcher::new(apps, switches, Memory::default(), true);
        l.handle(Event::BusReady(true), Duration::from_secs(1));
        l.handle(Event::Unit(id("boot-app"), snap(ActiveState::Inactive)), Duration::from_secs(1));

        // Attempt 1 at t=10 -> fail (wait 1 s).
        assert!(
            l.handle(Event::NodeState(5), Duration::from_secs(10)).contains(&Action::ReloadSystemd)
        );
        // While queued and waiting for reload, row shows "Starting…".
        assert_eq!(l.page().rows[0].status, "Starting…");
        assert!(l.handle(Event::ReloadDone(false), Duration::from_secs(10)).is_empty());

        // Attempt 2 at t=11 -> fail (wait 2 s).
        assert!(l.handle(Event::Tick, Duration::from_secs(11)).contains(&Action::ReloadSystemd));
        assert!(l.handle(Event::ReloadDone(false), Duration::from_secs(11)).is_empty());

        // Attempt 3 at t=13 -> fail (wait 4 s).
        assert!(l.handle(Event::Tick, Duration::from_secs(13)).contains(&Action::ReloadSystemd));
        assert!(l.handle(Event::ReloadDone(false), Duration::from_secs(13)).is_empty());

        // Attempt 4 at t=17 -> fail: gives up and lets boot-app start!
        assert!(l.handle(Event::Tick, Duration::from_secs(17)).contains(&Action::ReloadSystemd));
        let gave_up = l.handle(Event::ReloadDone(false), Duration::from_secs(17));
        assert!(gave_up.contains(&Action::ReloadGaveUp));
        assert!(gave_up.contains(&Action::Start(id("boot-app"))));
    }

    #[test]
    fn unwriteable_unit_file_shows_in_app_row_blocks_start_but_allows_stop() {
        let apps = vec![app("van-diesel", AppKind::Top, true, false)];
        let switches = BTreeMap::from([(id("van-diesel"), true)]);
        let mut l = ready_launcher(apps, switches, Memory::default(), true);
        l.set_unit_errors(BTreeSet::from([id("van-diesel")]));
        l.handle(Event::Visible(true), Duration::from_secs(10));

        assert_eq!(l.page().rows[0].status, "Couldn't prepare app");
        assert_eq!(l.page().rows[0].status_tone, StatusTone::Error);

        let a = l.handle(Event::NodeState(7), Duration::from_secs(10));
        assert!(!a.contains(&Action::Start(id("van-diesel"))));

        // Tapping a stopped broken app must not touch the queue or dirty memory.
        l.handle(Event::TouchDown { x: 200, y: 70 }, Duration::from_secs(11));
        assert!(l.handle(Event::TouchUp { x: 200, y: 70 }, Duration::from_secs(11)).is_empty());
        assert!(l.memory().queue.is_empty());

        // If the broken-unit app is already running, tapping it MUST still stop it!
        l.handle(Event::Unit(id("van-diesel"), snap(ActiveState::Active)), Duration::from_secs(12));
        l.handle(Event::TouchDown { x: 200, y: 70 }, Duration::from_secs(13));
        assert!(
            l.handle(Event::TouchUp { x: 200, y: 70 }, Duration::from_secs(13))
                .contains(&Action::Stop(id("van-diesel")))
        );
    }

    #[test]
    fn outgoing_firewall_opens_once_node_state_reaches_five_and_not_before() {
        let mut l = ready_launcher(Vec::new(), BTreeMap::new(), Memory::default(), true);
        assert!(
            !l.handle(Event::NodeState(3), Duration::from_secs(10))
                .contains(&Action::AllowOutgoing)
        );
        assert!(
            l.handle(Event::NodeState(5), Duration::from_secs(11)).contains(&Action::AllowOutgoing)
        );
        // Once dispatched, never emitted a second time on ticks or later node states.
        assert!(!l.handle(Event::Tick, Duration::from_secs(12)).contains(&Action::AllowOutgoing));
        assert!(
            !l.handle(Event::NodeState(7), Duration::from_secs(13))
                .contains(&Action::AllowOutgoing)
        );
    }

    #[test]
    fn outgoing_firewall_opens_on_boot_fallback_and_retries_transient_failure() {
        let mut l = Launcher::new(Vec::new(), BTreeMap::new(), Memory::default(), true);
        // Bus becoming ready at or past the 3-minute boot fallback triggers ReloadSystemd first,
        // then ReloadDone emits AllowOutgoing.
        assert!(
            l.handle(Event::BusReady(true), Duration::from_secs(180))
                .contains(&Action::ReloadSystemd)
        );
        assert!(
            l.handle(Event::ReloadDone(true), Duration::from_secs(180))
                .contains(&Action::AllowOutgoing)
        );

        // Bus drops mid-start -> transient failure backs off for OUTGOING_RETRY_BACKOFF.
        l.handle(Event::BusReady(false), Duration::from_secs(181));
        l.handle(Event::OutgoingFailed { refused: false }, Duration::from_secs(181));
        assert!(
            !l.handle(Event::BusReady(true), Duration::from_secs(183))
                .contains(&Action::AllowOutgoing)
        );
        // Once backoff elapses, retry fires.
        assert!(l.handle(Event::Tick, Duration::from_secs(186)).contains(&Action::AllowOutgoing));

        // Permanent refusal stops retrying.
        l.handle(Event::OutgoingFailed { refused: true }, Duration::from_secs(186));
        assert!(!l.handle(Event::Tick, Duration::from_secs(200)).contains(&Action::AllowOutgoing));
    }

    #[test]
    fn outgoing_firewall_skipped_on_unsupported_firmware_but_runs_in_safe_mode() {
        let mut bad_fw = ready_launcher(Vec::new(), BTreeMap::new(), Memory::default(), false);
        assert!(
            !bad_fw
                .handle(Event::NodeState(7), Duration::from_secs(10))
                .contains(&Action::AllowOutgoing)
        );

        let safe_mem = Memory { safe_mode: true, ..Memory::default() };
        let mut safe = ready_launcher(Vec::new(), BTreeMap::new(), safe_mem, true);
        assert!(
            safe.handle(Event::NodeState(5), Duration::from_secs(10))
                .contains(&Action::AllowOutgoing)
        );
    }
}
