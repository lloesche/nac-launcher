//! Pure, I/O-free launcher state machine.
//!
//! One plain [`Launcher`] struct holds the discovered apps, autostart switches, latest systemd
//! unit snapshots (`Option<UnitSnapshot>`, where `None` means not yet polled), result texts,
//! ignition level, scroll/gesture state, and the small [`Memory`] persisted to
//! `/run/nac-launcher/state.toml`. Nothing starts until the system bus is ready and every app has
//! a known snapshot.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use nac_app::runtime::handover::{TOP_RELEASE_TIMEOUT, TopNotice, TopRequest};
use serde::{Deserialize, Serialize};

use crate::layout::{HitTarget, InfoRowTarget, Page, Screen, ViewState};
use crate::manifest::{AppId, AppKind, AppManifest, AppVersion};
use crate::settings::{AutostartTrigger, LauncherSettings};
use crate::units::{ActiveState, MEMORY_LIMIT_BYTES, UnitSnapshot};
use crate::update::UpdateState;
use crate::update::channel::Channel;
use crate::update::manifest::UpdateManifest;
use crate::update::status::{UpdateOp, UpdatePhase, UpdateStatus};
use crate::view::{PageInput, app_allows, app_info_row_count, build_page};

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

/// How long after an app with the top screen is gone the navigation is told to ask for it again. The
/// window manager gives a dead client's screen away after six seconds, and an earlier request would
/// be refused.
const MAP_BACK_DELAY: Duration = Duration::from_secs(7);

/// Unit polling interval while idle and hidden.
pub const SLOW_UNIT_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Maximum number of startup systemd `Reload` attempts before giving up and letting starts try.
pub const MAX_RELOAD_ATTEMPTS: usize = 4;

/// Result text written to `/run/nac-launcher/<id>.result` when an app exceeds 200 MiB RSS.
pub const OOM_RESULT_TEXT: &str = "Stopped: used too much memory";

/// Result text written to `/run/nac-launcher/<id>.result` when a windowed app hangs on release of
/// the touchscreen or the top screen.
pub const HUNG_WINDOW_RESULT_TEXT: &str = "Stopped: did not release screen";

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
    /// A `kind = "window"` app failed to release the touchscreen in time; stop it with retries.
    StopHungWindow(AppId),
    /// A `kind = "window"` app's word on the top screen; `Off` also when its connection ended.
    Top(AppId, TopRequest),
    /// Fresh poll of the update worker (`nac-update@*.service`) and `/run/nac-launcher/update-status.toml`.
    UpdatePoll { active: bool, status: Option<UpdateStatus> },
    /// Starting `nac-update@*.service` via systemd failed on the bus.
    UpdateStartFailed,
    /// The manifests that the last checks left in `/run/nac-launcher/update-<channel>.toml`.
    UpdateManifestsLoaded(BTreeMap<Channel, UpdateManifest>),
    /// Fresh scan of `apps/` (live `.app`, `.bak` versions, and `.bundled` markers) after an app
    /// install, update, or revert.
    AppsReloaded {
        apps: Vec<AppManifest>,
        backups: BTreeMap<AppId, AppVersion>,
        bundled_ids: BTreeSet<AppId>,
        units_changed: bool,
    },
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
    /// Persist [`Launcher::settings`] via `Store`.
    SaveSettings,
    /// Query `NodeStateManager.GetNodeState`.
    QueryNodeState,
    /// Reload systemd once after boot so newly written unit files are known.
    ReloadSystemd,
    /// Log that startup `Reload` failed repeatedly and the launcher is proceeding without it.
    ReloadGaveUp,
    /// Start `nac-firewall.service` to allow outgoing IPv4 connections.
    AllowOutgoing,
    /// Hand the touchscreen window to a `kind = "window"` app (immediately if already connected,
    /// or as soon as it connects after starting).
    ShowWindow(AppId),
    /// Tell a `kind = "window"` app that the top screen is its own, or no longer.
    TellTop(AppId, TopNotice),
    /// Tell the unit's navigation the cluster's view, so that its map comes back.
    BringMapBack,
    /// Start `nac-update@<instance>.service` for a single update or revert operation.
    StartUpdate(UpdateOp),
    /// Reload `/run/nac-launcher/update-<channel>.toml` after a completed check.
    ReloadUpdateManifests,
    /// Re-scan `apps/` and refresh systemd unit files without restarting the launcher.
    ReloadApps,
    /// Exit the launcher process.
    Exit,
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

/// One app per screen: two dashboards share the top screen, two apps with a window the touchscreen.
/// A task has no screen.
fn share_screen(a: AppKind, b: AppKind) -> bool {
    a == b && a != AppKind::Task
}

/// Who has the top screen.
///
/// Not persisted: a `kind = "window"` app tells a restarted launcher with [`TopRequest::Held`].
#[derive(Debug, Default)]
struct TopLease {
    /// The dashboard seen running last, with its process id.
    dashboard: Option<(AppId, u32)>,
    /// When the process or the window app that had the screen was seen to be gone. An app that
    /// ends properly brings the map back itself; one that crashed can't.
    gone_at: Option<Duration>,
    /// The app that was told [`TopNotice::Yours`], by this launcher or the last one, and hasn't given the screen back.
    holder: Option<TopHolder>,
    /// The app that asked last, until no dashboard and no other app has the screen any more.
    waiting: Option<AppId>,
}

#[derive(Debug)]
struct TopHolder {
    id: AppId,
    /// When it was told [`TopNotice::Lost`].
    lost_at: Option<Duration>,
}

impl TopLease {
    fn is_held_by(&self, id: &AppId) -> bool {
        self.holder.as_ref().is_some_and(|h| &h.id == id)
    }

    /// The window app `id` has given the screen back, or is gone.
    fn end(&mut self, id: &AppId, now: Duration) {
        if self.holder.take_if(|h| &h.id == id).is_some() {
            self.gone_at = Some(now);
        }
        self.waiting.take_if(|w| w == id);
    }

    /// Takes note of the dashboard `id`'s process, 0 for none. systemd may have started a new one
    /// since the last look.
    fn see_dashboard(&mut self, id: &AppId, pid: u32, now: Duration) {
        if self.dashboard.take_if(|(seen, old)| seen == id && *old != pid).is_some() {
            self.gone_at = Some(now);
        }
        if pid != 0 {
            self.dashboard = Some((id.clone(), pid));
        }
    }

    /// Returns `true` once when the window manager has given the screen of a dead app away.
    fn take_map_due(&mut self, now: Duration) -> bool {
        self.gone_at.take_if(|at| now.saturating_sub(*at) >= MAP_BACK_DELAY).is_some()
    }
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
    settings: LauncherSettings,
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
    view: ViewState,
    active_start: Option<ActiveStart>,
    top: TopLease,
    /// Earliest monotonic time at which `nac-firewall.service` may be started (`None` once
    /// dispatched or permanently refused).
    outgoing: Option<Duration>,
    shutting_down: bool,
    memory: Memory,
    updates: UpdateState,
}

impl Launcher {
    /// Creates a new launcher core from loaded manifests, saved settings, recovered RAM memory,
    /// and the startup firmware check result. All unit snapshots start as `None` (unknown).
    pub fn new(
        apps: Vec<AppManifest>,
        settings: LauncherSettings,
        memory: Memory,
        firmware_ok: bool,
    ) -> Self {
        let units = apps.iter().map(|a| (a.id.clone(), None)).collect();
        Self {
            apps,
            settings,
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
            view: ViewState::default(),
            active_start: None,
            top: TopLease::default(),
            outgoing: Some(Duration::ZERO),
            shutting_down: false,
            memory,
            updates: UpdateState::default(),
        }
    }

    /// Sets the launcher's displayed version on the `"App info"` page.
    pub fn set_launcher_version(&mut self, version: AppVersion) {
        self.updates.launcher_version = version;
    }

    /// Sets the locally discovered `.bak` versions and `.bundled` app ids for `"App info"`.
    pub fn set_update_inventory(
        &mut self,
        backups: BTreeMap<AppId, AppVersion>,
        bundled_ids: BTreeSet<AppId>,
    ) {
        self.updates.backups = backups;
        self.updates.bundled_ids = bundled_ids;
    }

    /// Returns `true` while an update or revert worker operation is active.
    pub const fn is_update_busy(&self) -> bool {
        self.updates.is_busy()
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

    /// Returns the persistent launcher settings.
    pub fn settings(&self) -> &LauncherSettings {
        &self.settings
    }

    /// Returns the discovered app manifests.
    pub fn apps(&self) -> &[AppManifest] {
        &self.apps
    }

    /// Returns whether the page is currently visible.
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn is_booted(&self) -> bool {
        self.memory.booted
    }

    /// Returns how often the shell should poll systemd for unit snapshots.
    pub fn unit_poll_interval(&self) -> Duration {
        if self.visible
            || self.updates.is_busy()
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
                if self.bus_ready && self.top.take_map_due(now) {
                    actions.push(Action::BringMapBack);
                }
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
                    self.view.reset_to_grid();
                }
            }
            Event::Unit(id, mut snap) => {
                // Any poll arriving while a StartUnit chain for this app is still in flight is
                // necessarily from before systemd accepted our start; ignore it so it cannot
                // overwrite the optimistic Activating state.
                if self.active_start.as_ref().is_some_and(|a| a.id == id && a.awaiting_accept) {
                    return actions;
                }
                if snap.is_stopped() {
                    if self.wanted_stops.remove(&id).is_some() {
                        // The end of its connection says so, too, unless systemd had to give up on
                        // a process that can't be killed.
                        self.top.end(&id, now);
                    }
                } else if self.wanted_stops.contains_key(&id) {
                    snap.active_state = ActiveState::Deactivating;
                }
                if self.dashboards().contains(&id) {
                    self.top.see_dashboard(&id, snap.main_pid, now);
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
                // The compositor only delivers wl_touch while our surface is visible on screen;
                // if the launcher restarted while Connect Apps was already open, recover visibility.
                self.visible = true;
                self.view.touch_down(x, y);
            }
            Event::TouchMove { x, y } => {
                let count = self.page_item_count();
                self.view.touch_move(x, y, count);
            }
            Event::TouchUp { .. } => {
                let count = self.page_item_count();
                if let Some((tx, ty)) = self.view.touch_up(count)
                    && let Some(target) = self.page().hit_test(tx, ty)
                {
                    self.handle_tap(target, now, &mut actions, &mut memory_dirty);
                }
            }
            Event::TouchCancel => {
                let count = self.page_item_count();
                self.view.touch_cancel(count);
            }
            Event::UpdatePoll { active, status } => {
                let ended = self.updates.apply_poll(active, status, now);
                if ended {
                    // Mark all unit states unknown so the queue cannot act on stale states (e.g.
                    // starting a second dashboard while the worker just restarted one); it will
                    // advance automatically once fresh `Event::Unit` snapshots arrive.
                    for slot in self.units.values_mut() {
                        *slot = None;
                    }
                    actions.push(Action::ReloadUpdateManifests);
                    actions.push(Action::ReloadApps);
                } else if !self.updates.is_exchanging() {
                    self.advance_queue(now, &mut actions, &mut memory_dirty);
                }
            }
            Event::UpdateStartFailed => {
                self.updates.start_failed();
                self.advance_queue(now, &mut actions, &mut memory_dirty);
            }
            Event::UpdateManifestsLoaded(manifests) => {
                self.updates.manifests = manifests;
                self.view.list_changed(self.page_item_count());
            }
            Event::AppsReloaded { apps, backups, bundled_ids, units_changed } => {
                let mut next_units = BTreeMap::new();
                for app in &apps {
                    let existing = self.units.remove(&app.id).flatten();
                    next_units.insert(app.id.clone(), existing);
                }
                self.apps = apps;
                self.wanted_stops.retain(|id, _| next_units.contains_key(id));
                self.units = next_units;
                self.updates.backups = backups;
                self.updates.bundled_ids = bundled_ids;
                self.view.list_changed(self.page_item_count());
                if units_changed {
                    self.reload = ReloadState::Pending;
                    self.maybe_reload_systemd(now, &mut actions);
                }
            }
            Event::StopHungWindow(id) => {
                self.request_stop(
                    id,
                    Some(HUNG_WINDOW_RESULT_TEXT.to_owned()),
                    None,
                    now,
                    &mut actions,
                );
            }
            Event::Top(id, request) => {
                match request {
                    TopRequest::On => self.ask_for_top(id, &mut actions, &mut memory_dirty),
                    TopRequest::Held => self.recall_top_holder(id, &mut actions),
                    TopRequest::Off => self.top.end(&id, now),
                }
                self.advance_queue(now, &mut actions, &mut memory_dirty);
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
        build_page(&PageInput {
            apps: &self.apps,
            settings: &self.settings,
            units: &self.units,
            unit_errors: &self.unit_errors,
            results: &self.results,
            queue: &self.memory.queue,
            firmware_ok: self.firmware_ok,
            safe_mode: self.memory.safe_mode,
            store_failed: self.store_failed,
            view: &self.view,
            updates: self.updates.view_input(),
        })
    }

    fn page_item_count(&self) -> usize {
        match self.view.screen() {
            Screen::Grid => self.apps.len(),
            Screen::AppInfo => app_info_row_count(&self.apps, &self.updates.manifests),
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
            self.enqueue_trigger(AutostartTrigger::Boot, QueueReason::Boot, memory_dirty);
        }
        if self.ignition == Some(true) && !self.memory.ignition_on {
            self.memory.ignition_on = true;
            *memory_dirty = true;
            self.enqueue_trigger(AutostartTrigger::Ignition, QueueReason::Ignition, memory_dirty);
        }
    }

    fn enqueue_trigger(
        &mut self,
        trigger: AutostartTrigger,
        reason: QueueReason,
        memory_dirty: &mut bool,
    ) {
        if !self.firmware_ok || self.memory.safe_mode {
            return;
        }
        let ids: Vec<AppId> = self
            .apps
            .iter()
            .filter(|a| self.autostart_enabled(a, trigger))
            .map(|a| a.id.clone())
            .collect();
        for id in ids {
            self.enqueue_unique(id, reason, memory_dirty);
        }
    }

    fn enqueue_unique(&mut self, id: AppId, reason: QueueReason, memory_dirty: &mut bool) {
        if self.memory.queue.iter().any(|item| item.id == id) {
            return;
        }
        self.memory.queue.push(QueueItem { id, reason });
        *memory_dirty = true;
    }

    /// Takes note of a window app's wish for the top screen, which [`Self::drive_top`] fulfils.
    /// The newest wish wins: queued dashboards are dropped.
    fn ask_for_top(&mut self, id: AppId, actions: &mut Vec<Action>, memory_dirty: &mut bool) {
        if !self.is_window_app(&id) || self.wanted_stops.contains_key(&id) {
            return;
        }
        if let Some(holder) = self.top.holder.as_ref().filter(|h| h.id == id) {
            // While it is leaving, it asked before it read `TOP LOST`, which it has yet to answer.
            if holder.lost_at.is_none() {
                actions.push(Action::TellTop(id, TopNotice::Yours));
            }
            return;
        }
        if let Some(older) = self.top.waiting.replace(id.clone())
            && older != id
        {
            actions.push(Action::TellTop(older, TopNotice::Lost));
        }
        for dashboard in self.dashboards() {
            self.dequeue_app(&dashboard, memory_dirty);
        }
    }

    /// Takes note of a window app that got the top screen from the launcher before this one, or
    /// before its connection broke. What changed since then is newer than its wish.
    fn recall_top_holder(&mut self, id: AppId, actions: &mut Vec<Action>) {
        if !self.is_window_app(&id) {
            return;
        }
        match self.top.holder {
            None => self.top.holder = Some(TopHolder { id, lost_at: None }),
            Some(ref other) if other.id != id => {
                actions.push(Action::TellTop(id, TopNotice::Lost));
            }
            Some(_) => {}
        }
    }

    /// Passes the top screen on between dashboards and window apps. It has a single channel at the
    /// unit's window manager, so whoever has it must be gone before the next one may open it.
    fn drive_top(&mut self, now: Duration, actions: &mut Vec<Action>) {
        let dashboards = self.dashboards();
        let dashboard_tapped = self
            .memory
            .queue
            .iter()
            .any(|item| item.reason == QueueReason::User && dashboards.contains(&item.id));
        if dashboard_tapped && let Some(id) = self.top.waiting.take() {
            actions.push(Action::TellTop(id, TopNotice::Lost));
        }

        // One runs beside a holder only if it was started before the holder was recalled.
        let dashboard_runs = dashboards
            .iter()
            .any(|id| self.unit(id).is_some_and(UnitSnapshot::is_starting_or_running));
        if let Some(ref mut holder) = self.top.holder {
            let newer_wish = dashboard_tapped || dashboard_runs || self.top.waiting.is_some();
            if holder.lost_at.is_none() && newer_wish {
                holder.lost_at = Some(now);
                actions.push(Action::TellTop(holder.id.clone(), TopNotice::Lost));
            }
            let hung = holder.lost_at.is_some_and(|t| now.saturating_sub(t) >= TOP_RELEASE_TIMEOUT);
            if hung && !self.wanted_stops.contains_key(&holder.id) {
                let id = holder.id.clone();
                let reason = Some(HUNG_WINDOW_RESULT_TEXT.to_owned());
                self.request_stop(id, reason, None, now, actions);
            }
            return;
        }

        // The update worker starts a dashboard again after the exchange if it ran before.
        if self.top.waiting.is_none() || self.updates.is_exchanging() {
            return;
        }
        let mut free = true;
        for id in dashboards {
            let unit = self.unit(&id);
            free &= unit.is_some_and(UnitSnapshot::is_stopped);
            if unit.is_some_and(UnitSnapshot::is_starting_or_running) {
                self.request_stop(id, None, None, now, actions);
            }
        }
        if free && let Some(id) = self.top.waiting.take() {
            self.top.holder = Some(TopHolder { id: id.clone(), lost_at: None });
            actions.push(Action::TellTop(id, TopNotice::Yours));
        }
    }

    fn is_window_app(&self, id: &AppId) -> bool {
        self.apps.iter().any(|a| &a.id == id && a.kind == AppKind::Window)
    }

    fn dashboards(&self) -> Vec<AppId> {
        self.apps.iter().filter(|a| a.kind == AppKind::Top).map(|a| a.id.clone()).collect()
    }

    fn advance_queue(&mut self, now: Duration, actions: &mut Vec<Action>, memory_dirty: &mut bool) {
        self.drive_top(now, actions);

        if self.shutting_down
            || !self.firmware_ok
            || !self.bus_ready
            || self.reload != ReloadState::Done
            || self.updates.is_exchanging()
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

            // Wait until this app's own state is known (and for screen-owning apps, all apps on
            // the same screen so we never leave two apps running on one screen).
            if !self.state_known_for(&app) {
                return;
            }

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

            // Until its old process has given the top screen back or is gone, starting this app
            // again would only take back the stop of that process.
            if self.top.is_held_by(&app.id)
                && !self.unit(&app.id).is_some_and(UnitSnapshot::is_stopped)
            {
                return;
            }

            let others = self.busy_on_same_screen(&app);
            let lent_to_window_app = app.kind == AppKind::Top
                && (self.top.holder.is_some() || self.top.waiting.is_some());
            if !others.is_empty() || lent_to_window_app {
                if front.reason == QueueReason::User {
                    for other_id in others {
                        self.request_stop(other_id, None, None, now, actions);
                    }
                    if app.kind == AppKind::Top {
                        // Keep the tapped dashboard at the head until the screen is free.
                        return;
                    }
                } else {
                    // Autostart never replaces a running or starting app on the same screen.
                    self.memory.queue.remove(0);
                    *memory_dirty = true;
                    continue;
                }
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
            actions.push(Action::Start(app.id.clone()));
            if app.kind == AppKind::Window && front.reason == QueueReason::User {
                actions.push(Action::ShowWindow(app.id));
            }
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
                if !self.firmware_ok {
                    return;
                }
                let Some(app) = self.apps.iter().find(|a| a.id == id).cloned() else {
                    return;
                };
                if !self.state_known_for(&app) {
                    return;
                }
                if self.unit(&id).is_some_and(UnitSnapshot::is_starting_or_running) {
                    if app.kind == AppKind::Window {
                        // Two of them can run after all: one that crashed while no launcher was
                        // there to replace it has been started again by systemd.
                        for other in self.busy_on_same_screen(&app) {
                            self.request_stop(other, None, None, now, actions);
                        }
                        actions.push(Action::ShowWindow(id));
                        return;
                    }
                    self.dequeue_app(&id, memory_dirty);
                    self.request_stop(id, None, None, now, actions);
                } else if !self.unit_errors.contains(&id) {
                    if app.kind != AppKind::Task {
                        // A user tap supersedes any queued app on the same screen and goes to the
                        // head so `advance_queue` stops the current one and starts this one.
                        let same_screen = |id: &AppId| {
                            self.apps.iter().any(|a| &a.id == id && share_screen(a.kind, app.kind))
                        };
                        self.memory.queue.retain(|item| !same_screen(&item.id));
                        if self.active_start.as_ref().is_some_and(|a| same_screen(&a.id)) {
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
            HitTarget::StopApp(id) => {
                self.dequeue_app(&id, memory_dirty);
                if self.unit(&id).is_none_or(UnitSnapshot::is_starting_or_running) {
                    self.request_stop(id, None, None, now, actions);
                }
            }
            HitTarget::Switch { id, trigger, enabled } => {
                self.set_switch(id, trigger, enabled, actions);
            }
            HitTarget::ToggleAppInfo => {
                self.view.toggle_app_info();
            }
            HitTarget::CheckUpdates => {
                self.start_update_op(UpdateOp::Check, UpdatePhase::Checking, None, now, actions);
            }
            HitTarget::UpdateLauncher => {
                self.start_update_op(
                    UpdateOp::Launcher(self.settings.launcher_channel),
                    UpdatePhase::Downloading,
                    Some(0),
                    now,
                    actions,
                );
            }
            HitTarget::UpdateApp(id) | HitTarget::InstallApp(id) => {
                let channel = self.settings.app_channel(&id);
                self.start_update_op(
                    UpdateOp::App { id, channel },
                    UpdatePhase::Downloading,
                    Some(0),
                    now,
                    actions,
                );
            }
            HitTarget::RevertApp(id) => {
                self.start_update_op(
                    UpdateOp::Revert(id),
                    UpdatePhase::Reverting,
                    None,
                    now,
                    actions,
                );
            }
            HitTarget::OpenChannelMenu(target) => self.view.open_channel_menu(target),
            HitTarget::ChooseChannel { target, channel } => {
                self.view.close_channel_menu();
                let chosen = match target {
                    InfoRowTarget::Launcher => &mut self.settings.launcher_channel,
                    InfoRowTarget::App(id) => self.settings.channels.entry(id).or_default(),
                };
                if std::mem::replace(chosen, channel) != channel {
                    actions.push(Action::SaveSettings);
                }
            }
            HitTarget::CloseChannelMenu => self.view.close_channel_menu(),
        }
    }

    fn start_update_op(
        &mut self,
        op: UpdateOp,
        initial_phase: UpdatePhase,
        percent: Option<u8>,
        now: Duration,
        actions: &mut Vec<Action>,
    ) {
        if self.updates.begin(op.clone(), initial_phase, percent, now) {
            actions.push(Action::StartUpdate(op));
        }
    }

    fn set_switch(
        &mut self,
        id: AppId,
        trigger: AutostartTrigger,
        enabled: bool,
        actions: &mut Vec<Action>,
    ) {
        if self.memory.safe_mode {
            return;
        }
        let Some(app) = self.apps.iter().find(|a| a.id == id) else {
            return;
        };
        if !app_allows(app, trigger) {
            return;
        }
        if self.settings.set(id, trigger, enabled) {
            actions.push(Action::SaveSettings);
        }
    }

    fn dequeue_app(&mut self, id: &AppId, memory_dirty: &mut bool) {
        let prev_len = self.memory.queue.len();
        self.memory.queue.retain(|item| &item.id != id);
        if self.memory.queue.len() != prev_len {
            *memory_dirty = true;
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
        self.units.insert(
            id.clone(),
            Some(UnitSnapshot {
                active_state: ActiveState::Deactivating,
                ..UnitSnapshot::default()
            }),
        );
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
                if let Some(reason) = reason {
                    actions.push(Action::StopWithReason { id, reason, rss_bytes });
                } else {
                    actions.push(Action::Stop(id));
                }
            }
        }
    }

    fn state_known_for(&self, app: &AppManifest) -> bool {
        self.unit(&app.id).is_some()
            && !self
                .apps
                .iter()
                .any(|a| share_screen(a.kind, app.kind) && self.unit(&a.id).is_none())
    }

    /// The other apps on `app`'s screen that have to go before it may have the screen.
    ///
    /// The top screen has a single channel at the unit's window manager, so a dashboard that is
    /// still stopping counts, too. The touchscreen is free as soon as the launcher shows its page:
    /// a window that is on its way out, or hangs, holds nobody up.
    fn busy_on_same_screen(&self, app: &AppManifest) -> Vec<AppId> {
        let is_busy = |s: &UnitSnapshot| match app.kind {
            AppKind::Top => !s.is_stopped(),
            AppKind::Window | AppKind::Task => s.is_starting_or_running(),
        };
        self.apps
            .iter()
            .filter(|a| a.id != app.id && share_screen(a.kind, app.kind))
            .filter(|a| self.unit(&a.id).is_some_and(is_busy))
            .map(|a| a.id.clone())
            .collect()
    }

    fn unit(&self, id: &AppId) -> Option<&UnitSnapshot> {
        self.units.get(id).and_then(Option::as_ref)
    }

    fn autostart_enabled(&self, app: &AppManifest, trigger: AutostartTrigger) -> bool {
        app_allows(app, trigger) && self.settings.get(&app.id, trigger)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::layout::{
        APP_INFO_LAYOUT, GRID_LAYOUT, HeaderTone, InfoRowStop, InfoRowView, PageContent, Screen,
        StatusTone, SwitchView, TileBadge, TileView,
    };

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

    fn legacy_settings(ids: &[&str]) -> LauncherSettings {
        LauncherSettings {
            autostart: ids.iter().map(|s| (id(s), true)).collect(),
            ..LauncherSettings::default()
        }
    }

    fn grid_tiles(page: &Page) -> &[TileView] {
        match &page.content {
            PageContent::Grid(tiles) => tiles,
            PageContent::AppInfo(_) => panic!("expected Grid page"),
        }
    }

    fn info_rows(page: &Page) -> &[InfoRowView] {
        match &page.content {
            PageContent::AppInfo(info) => &info.rows,
            PageContent::Grid(_) => panic!("expected AppInfo page"),
        }
    }

    fn tap(l: &mut Launcher, x: i32, y: i32, t: u64) -> Vec<Action> {
        l.handle(Event::TouchDown { x, y }, Duration::from_secs(t));
        l.handle(Event::TouchUp { x, y }, Duration::from_secs(t))
    }

    fn ready_launcher(
        apps: Vec<AppManifest>,
        settings: LauncherSettings,
        memory: Memory,
        firmware_ok: bool,
    ) -> Launcher {
        let ids: Vec<AppId> = apps.iter().map(|a| a.id.clone()).collect();
        let mut l = Launcher::new(apps, settings, memory, firmware_ok);
        l.handle(Event::BusReady(true), Duration::from_secs(1));
        l.handle(Event::ReloadDone(true), Duration::from_secs(1));
        for app_id in ids {
            l.handle(Event::Unit(app_id, snap(ActiveState::Inactive)), Duration::from_secs(1));
        }
        l
    }

    #[test]
    fn the_map_comes_back_seven_seconds_after_an_app_with_the_top_screen_has_gone() {
        let at = Duration::from_secs;
        let pid = |pid| UnitSnapshot { main_pid: pid, ..snap(ActiveState::Active) };
        let dash = || Event::Unit(id("van-diesel"), pid(100));
        let gone = || Event::Unit(id("van-diesel"), snap(ActiveState::Failed));
        let map_back = |l: &mut Launcher, now| {
            l.handle(Event::Tick, at(now)).iter().filter(|a| **a == Action::BringMapBack).count()
        };
        let apps = || {
            vec![
                app("drive-in", AppKind::Window, false, false),
                app("van-diesel", AppKind::Top, false, false),
            ]
        };
        let new = || ready_launcher(apps(), Default::default(), Memory::default(), true);

        // Dead for good, and not before the window manager has noticed.
        let mut l = new();
        l.handle(dash(), at(20));
        l.handle(dash(), at(25));
        assert_eq!(map_back(&mut l, 60), 0, "it still runs");
        l.handle(gone(), at(60));
        l.handle(gone(), at(65));
        assert_eq!(map_back(&mut l, 66), 0);
        assert_eq!(map_back(&mut l, 67), 1);
        assert_eq!(map_back(&mut l, 80), 0, "once");

        // systemd was faster than the launcher's look and has started it again.
        l.handle(dash(), at(90));
        l.handle(Event::Unit(id("van-diesel"), pid(101)), at(95));
        assert_eq!(map_back(&mut l, 102), 1);

        // Without the bus, it waits for it.
        l.handle(gone(), at(110));
        l.handle(Event::BusReady(false), at(111));
        assert_eq!(map_back(&mut l, 120), 0);
        l.handle(Event::BusReady(true), at(121));
        assert_eq!(map_back(&mut l, 122), 1);

        // A window app: its connection ends with it. One that only asked never had the screen.
        let mut l = new();
        l.handle(Event::Top(id("drive-in"), TopRequest::Held), at(20));
        l.handle(Event::Top(id("drive-in"), TopRequest::Off), at(30));
        assert_eq!(map_back(&mut l, 36), 0);
        assert_eq!(map_back(&mut l, 37), 1);
        l.handle(Event::Top(id("drive-in"), TopRequest::Off), at(40));
        l.handle(Event::Unit(id("drive-in"), snap(ActiveState::Failed)), at(40));
        assert_eq!(map_back(&mut l, 60), 0);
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
        let mut l = Launcher::new(apps, LauncherSettings::default(), mem, true);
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
        let switches = legacy_settings(&["a-first", "b-second"]);
        let mut l = ready_launcher(apps, switches, Memory::default(), true);

        let a1 = l.handle(Event::NodeState(7), Duration::from_secs(10));
        assert!(a1.contains(&Action::Start(id("a-first"))));
        // Core optimistically marks a-first as Starting… and keeps it in queue until accepted.
        assert_eq!(
            grid_tiles(&l.page())[0].status,
            Some(("Starting…".to_owned(), StatusTone::Pending))
        );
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
        assert_eq!(
            grid_tiles(&l.page())[0].status,
            Some(("Starting…".to_owned(), StatusTone::Pending))
        );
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
        let apps = vec![
            app("a-task", AppKind::Task, true, false),
            app("light-foot", AppKind::Top, true, false),
            app("van-diesel", AppKind::Top, true, false),
        ];
        let switches = legacy_settings(&["a-task", "light-foot", "van-diesel"]);
        let mut l = ready_launcher(apps, switches, Memory::default(), true);

        let a0 = l.handle(Event::NodeState(7), Duration::from_secs(10));
        assert!(a0.contains(&Action::Start(id("a-task"))));
        l.handle(Event::StartAccepted(id("a-task")), Duration::from_secs(10));

        let a1 =
            l.handle(Event::Unit(id("a-task"), snap(ActiveState::Active)), Duration::from_secs(11));
        assert!(a1.contains(&Action::Start(id("light-foot"))));

        let a2 = l.handle(
            Event::Unit(id("light-foot"), snap(ActiveState::Inactive)),
            Duration::from_secs(11),
        );
        assert!(!a2.contains(&Action::Start(id("van-diesel"))));

        let a3 = l.handle(Event::StartAccepted(id("light-foot")), Duration::from_secs(11));
        assert!(!a3.contains(&Action::Start(id("van-diesel"))));
        let a4 = l.handle(Event::Tick, Duration::from_secs(11));
        assert!(!a4.contains(&Action::Start(id("van-diesel"))));
    }

    #[test]
    fn tapping_dashboard_b_while_autostart_a_is_starting_stops_a_and_retries_lost_stop() {
        // Autostart dashboard A is just starting, driver taps tile 1 (col 1, row 0 = van-diesel).
        let apps = vec![
            app("light-foot", AppKind::Top, true, false),
            app("van-diesel", AppKind::Top, false, false),
        ];
        let switches = legacy_settings(&["light-foot"]);
        let mut l = ready_launcher(apps, switches, Memory::default(), true);
        l.handle(Event::Visible(true), Duration::from_secs(10));

        let a1 = l.handle(Event::NodeState(7), Duration::from_secs(10));
        assert!(a1.contains(&Action::Start(id("light-foot"))));

        // Tile 1 sits at x = 16 + 190 = 206..396, y = 45..151.
        let a_tap = tap(&mut l, 300, 90, 11);
        assert!(a_tap.contains(&Action::Stop(id("light-foot"))));
        assert!(!a_tap.contains(&Action::Start(id("van-diesel"))));

        assert!(
            !l.handle(Event::Tick, Duration::from_secs(12))
                .contains(&Action::Stop(id("light-foot")))
        );

        let a_retry = l.handle(Event::Tick, Duration::from_secs(15));
        assert!(a_retry.contains(&Action::Stop(id("light-foot"))));

        let a_go = l.handle(
            Event::Unit(id("light-foot"), snap(ActiveState::Inactive)),
            Duration::from_secs(16),
        );
        assert!(a_go.contains(&Action::Start(id("van-diesel"))));
    }

    #[test]
    fn ignition_off_and_on_within_one_poll_and_second_tap_on_starting_app() {
        let apps = vec![app("stt", AppKind::Task, false, true)];
        let switches = legacy_settings(&["stt"]);
        let mut l = ready_launcher(apps, switches, Memory::default(), true);
        l.handle(Event::NodeState(7), Duration::from_secs(10));

        let a_start = l.handle(Event::Ignition(Some(true)), Duration::from_secs(11));
        assert!(a_start.contains(&Action::Start(id("stt"))));

        let a_off = l.handle(Event::Ignition(Some(false)), Duration::from_secs(11));
        assert!(a_off.contains(&Action::Stop(id("stt"))));

        let a_on = l.handle(Event::Ignition(Some(true)), Duration::from_secs(12));
        assert!(a_on.contains(&Action::Start(id("stt"))));

        // Tile 0 sits at x = 16..206, y = 45..151.
        l.handle(Event::Visible(true), Duration::from_secs(12));
        let a_stop = tap(&mut l, 100, 90, 13);
        assert!(a_stop.contains(&Action::Stop(id("stt"))));
    }

    #[test]
    fn start_is_not_lost_when_bus_drops_during_start_chain() {
        let apps = vec![app("stt", AppKind::Task, true, false)];
        let switches = legacy_settings(&["stt"]);
        let mut l = ready_launcher(apps, switches, Memory::default(), true);

        let a1 = l.handle(Event::NodeState(7), Duration::from_secs(10));
        assert!(a1.contains(&Action::Start(id("stt"))));

        l.handle(Event::BusReady(false), Duration::from_secs(11));
        l.handle(Event::StartFailed { id: id("stt"), refused: false }, Duration::from_secs(11));
        assert_eq!(l.memory().queue.len(), 1);

        let a_wait = l.handle(Event::BusReady(true), Duration::from_secs(12));
        assert!(!a_wait.contains(&Action::Start(id("stt"))));

        let a_retry =
            l.handle(Event::Unit(id("stt"), snap(ActiveState::Inactive)), Duration::from_secs(12));
        assert!(a_retry.contains(&Action::Start(id("stt"))));
    }

    #[test]
    fn lost_stop_during_bus_outage_or_oom_is_retried_until_stopped() {
        let apps = vec![app("stt", AppKind::Task, false, true)];
        let switches = legacy_settings(&["stt"]);
        let mut l = ready_launcher(apps, switches, Memory::default(), true);
        l.handle(Event::NodeState(7), Duration::from_secs(10));
        l.handle(Event::Ignition(Some(true)), Duration::from_secs(11));
        l.handle(Event::StartAccepted(id("stt")), Duration::from_secs(11));
        l.handle(Event::Unit(id("stt"), snap(ActiveState::Active)), Duration::from_secs(12));

        l.handle(Event::BusReady(false), Duration::from_secs(13));
        let a_off = l.handle(Event::Ignition(Some(false)), Duration::from_secs(13));
        assert!(!a_off.contains(&Action::Stop(id("stt"))));
        let a_re = l.handle(Event::BusReady(true), Duration::from_secs(14));
        assert!(a_re.contains(&Action::Stop(id("stt"))));

        l.handle(Event::Unit(id("stt"), snap(ActiveState::Active)), Duration::from_secs(16));
        let a_retry = l.handle(Event::Tick, Duration::from_secs(18));
        assert!(a_retry.contains(&Action::Stop(id("stt"))));
    }

    #[test]
    fn first_ignition_of_the_day_from_unknown_to_on_starts_ignition_apps_once() {
        let apps = vec![app("stt", AppKind::Task, false, true)];
        let switches = legacy_settings(&["stt"]);
        let mut l = ready_launcher(apps, switches, Memory::default(), true);

        assert!(l.handle(Event::Ignition(Some(true)), Duration::from_secs(5)).is_empty());
        let actions = l.handle(Event::NodeState(7), Duration::from_secs(10));
        assert!(actions.contains(&Action::Start(id("stt"))));
        l.handle(Event::StartAccepted(id("stt")), Duration::from_secs(10));
        assert!(l.memory().ignition_on);

        let mut restarted = ready_launcher(
            vec![app("stt", AppKind::Task, false, true)],
            legacy_settings(&["stt"]),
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
    fn split_autostart_switches_control_boot_and_ignition_independently() {
        let apps = vec![
            app("both-boot-only", AppKind::Task, true, true),
            app("both-ign-only", AppKind::Task, true, true),
        ];
        let switches = LauncherSettings {
            on_boot: BTreeMap::from([(id("both-boot-only"), true)]),
            on_ignition: BTreeMap::from([(id("both-ign-only"), true)]),
            ..LauncherSettings::default()
        };
        let mut l = ready_launcher(apps, switches, Memory::default(), true);

        // On boot: only `both-boot-only` starts.
        let a_boot = l.handle(Event::NodeState(7), Duration::from_secs(10));
        assert!(a_boot.contains(&Action::Start(id("both-boot-only"))));
        assert!(!a_boot.contains(&Action::Start(id("both-ign-only"))));
        l.handle(Event::StartAccepted(id("both-boot-only")), Duration::from_secs(10));
        l.handle(
            Event::Unit(id("both-boot-only"), snap(ActiveState::Inactive)),
            Duration::from_secs(11),
        );

        // On ignition: only `both-ign-only` starts.
        let a_ign = l.handle(Event::Ignition(Some(true)), Duration::from_secs(12));
        assert!(a_ign.contains(&Action::Start(id("both-ign-only"))));
        assert!(!a_ign.contains(&Action::Start(id("both-boot-only"))));
    }

    #[test]
    fn two_dashboards_with_autostart_do_not_replace_running_dashboard() {
        let apps = vec![
            app("light-foot", AppKind::Top, false, true),
            app("van-diesel", AppKind::Top, false, true),
        ];
        let switches = legacy_settings(&["light-foot", "van-diesel"]);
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
        let mut l = ready_launcher(apps, LauncherSettings::default(), Memory::default(), true);

        // Inactive task that finished cleanly ("Stop and Start is off") shows no badge and no text.
        l.handle(
            Event::Results(BTreeMap::from([(id("stt"), "Stop and Start is off".to_owned())])),
            Duration::from_secs(9),
        );
        assert_eq!(grid_tiles(&l.page())[0].badge, TileBadge::None);
        assert_eq!(grid_tiles(&l.page())[0].status, None);

        // Inactive app stopped with a "Stopped:" reason shows a warning badge and text.
        l.handle(
            Event::Results(BTreeMap::from([(id("van-diesel"), OOM_RESULT_TEXT.to_owned())])),
            Duration::from_secs(9),
        );
        assert_eq!(grid_tiles(&l.page())[1].badge, TileBadge::Alert(StatusTone::Warning));
        assert_eq!(
            grid_tiles(&l.page())[1].status,
            Some((OOM_RESULT_TEXT.to_owned(), StatusTone::Warning))
        );

        l.handle(Event::Unit(id("stt"), snap(ActiveState::Failed)), Duration::from_secs(10));
        l.handle(
            Event::Results(BTreeMap::from([(
                id("stt"),
                "The car didn't switch it off".to_owned(),
            )])),
            Duration::from_secs(10),
        );
        assert_eq!(
            grid_tiles(&l.page())[0].status,
            Some(("The car didn't switch it off".to_owned(), StatusTone::Warning))
        );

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
        let switches = legacy_settings(&["boot-app"]);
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
        let mut l1 =
            ready_launcher(apps.clone(), LauncherSettings::default(), Memory::default(), true);
        l1.handle(
            Event::Unit(id("van-diesel"), snap(ActiveState::Active)),
            Duration::from_secs(10),
        );
        assert_eq!(l1.handle(Event::Sigterm, Duration::from_secs(11)), vec![Action::Exit]);

        let mut l2 = ready_launcher(apps, LauncherSettings::default(), Memory::default(), true);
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
        let switches = legacy_settings(&["stt"]);
        let mut mem = Memory::default();

        for secs in [10u64, 20, 30, 40] {
            let mut l = Launcher::new(apps.clone(), switches.clone(), mem, true);
            l.record_start(Duration::from_secs(secs));
            mem = l.memory().clone();
        }
        assert!(mem.safe_mode);

        let mut l = ready_launcher(apps, switches, mem, true);
        l.handle(Event::Visible(true), Duration::from_secs(50));
        assert!(
            !l.handle(Event::NodeState(7), Duration::from_secs(50))
                .contains(&Action::Start(id("stt")))
        );

        let grid = l.page();
        assert_eq!(grid.header_text, "Safe mode: autostart is off");
        assert_eq!(grid.header_tone, HeaderTone::Warning);

        // Open "App info" -> row 0 is Launcher; row 1 (stt) has muted/disabled switches.
        tap(&mut l, 700, 400, 51);
        let info = l.page();
        assert_eq!(info.screen(), Screen::AppInfo);
        assert_eq!(info_rows(&info)[0].name, "Launcher");
        assert_eq!(info_rows(&info)[1].on_boot, Some(SwitchView::Disabled { enabled: true }));
        assert_eq!(info_rows(&info)[1].on_ignition, Some(SwitchView::Disabled { enabled: true }));
        assert!(l.settings().get(&id("stt"), AutostartTrigger::Boot));
        assert!(l.settings().get(&id("stt"), AutostartTrigger::Ignition));
    }

    #[test]
    fn header_priority_wrong_firmware_over_safe_mode_over_storage_and_blocks_starts() {
        let apps = vec![app("stt", AppKind::Task, true, false)];
        let switches = legacy_settings(&["stt"]);
        let mem = Memory { safe_mode: true, ..Memory::default() };
        let mut l = ready_launcher(apps, switches, mem, false);
        l.handle(Event::StoreFailed(true), Duration::from_secs(10));
        l.handle(Event::Visible(true), Duration::from_secs(10));

        assert_eq!(l.page().header_text, "Unsupported firmware version");
        assert_eq!(l.page().header_tone, HeaderTone::Error);

        let a = tap(&mut l, 100, 90, 11);
        assert!(!a.iter().any(|act| matches!(act, Action::Start(_))));
    }

    #[test]
    fn hiding_page_cancels_active_gesture_and_returns_to_grid() {
        let apps = vec![app("stt", AppKind::Task, false, false)];
        let mut l = ready_launcher(apps, LauncherSettings::default(), Memory::default(), true);
        assert!(l.handle(Event::Visible(true), Duration::from_secs(10)).is_empty());

        tap(&mut l, 700, 400, 11);
        assert_eq!(l.page().screen(), Screen::AppInfo);

        l.handle(Event::TouchDown { x: 200, y: 80 }, Duration::from_secs(11));
        l.handle(Event::Visible(false), Duration::from_secs(12));
        assert_eq!(l.page().screen(), Screen::Grid);
        assert!(l.handle(Event::TouchUp { x: 200, y: 80 }, Duration::from_secs(13)).is_empty());
    }

    #[test]
    fn start_limit_failure_shows_message_and_manual_tap_starts_again() {
        let apps = vec![app("van-diesel", AppKind::Top, false, false)];
        let mut l = ready_launcher(apps, LauncherSettings::default(), Memory::default(), true);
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
        assert_eq!(
            grid_tiles(&l.page())[0].status,
            Some(("Stopped: crashed too often".to_owned(), StatusTone::Warning))
        );

        let a = tap(&mut l, 100, 90, 11);
        assert!(a.contains(&Action::Start(id("van-diesel"))));
    }

    #[test]
    fn grid_and_app_info_scroll_drag_cancels_tap_and_snaps_to_row_boundary() {
        // 9 apps -> 3 grid rows (2 visible, 1 row of scroll = 160 px) and 9 info rows (3 visible).
        let apps: Vec<AppManifest> =
            (0..9).map(|i| app(&format!("app-{i}"), AppKind::Task, false, false)).collect();
        let mut l = ready_launcher(apps, LauncherSettings::default(), Memory::default(), true);
        l.handle(Event::Visible(true), Duration::from_secs(10));

        l.handle(Event::TouchDown { x: 200, y: 260 }, Duration::from_secs(11));
        l.handle(Event::TouchMove { x: 200, y: 140 }, Duration::from_secs(11));
        assert!(l.handle(Event::TouchUp { x: 200, y: 140 }, Duration::from_secs(11)).is_empty());
        assert_eq!(l.page().scroll_px, GRID_LAYOUT.row_height);
        let sb = l.page().scrollbar.unwrap();
        assert_eq!((sb.first_visible, sb.last_visible, sb.total), (4, 9, 9));

        // Open "App info": Launcher + 9 apps = 10 rows; scroll resets to 0, dragging snaps to 102 px.
        tap(&mut l, 700, 400, 12);
        assert_eq!(l.page().screen(), Screen::AppInfo);
        assert_eq!(l.page().scroll_px, 0);
        l.handle(Event::TouchDown { x: 200, y: 200 }, Duration::from_secs(13));
        l.handle(Event::TouchMove { x: 200, y: 120 }, Duration::from_secs(13));
        assert!(l.handle(Event::TouchUp { x: 200, y: 120 }, Duration::from_secs(13)).is_empty());
        assert_eq!(l.page().scroll_px, APP_INFO_LAYOUT.row_height);
        let sb2 = l.page().scrollbar.unwrap();
        assert_eq!((sb2.first_visible, sb2.last_visible, sb2.total), (2, 4, 10));
    }

    #[test]
    fn app_info_navigation_switches_and_back_arrow_corner() {
        let apps = vec![
            app("both", AppKind::Task, true, true),
            app("boot-only", AppKind::Task, true, false),
            app("ign-only", AppKind::Task, false, true),
            app("neither", AppKind::Top, false, false),
        ];
        let mut l = ready_launcher(apps, LauncherSettings::default(), Memory::default(), true);
        l.handle(Event::Visible(true), Duration::from_secs(10));
        assert_eq!(l.page().screen(), Screen::Grid);

        // Reserved bottom-left back-arrow corner ignores touch input.
        assert!(tap(&mut l, 40, 400, 10).is_empty());
        assert_eq!(l.page().screen(), Screen::Grid);

        // Tap bottom-right "App info" -> enters AppInfo (row 0 is Launcher).
        assert!(tap(&mut l, 700, 400, 11).is_empty());
        let page = l.page();
        assert_eq!(page.screen(), Screen::AppInfo);
        let rows = info_rows(&page);
        assert_eq!(rows[0].name, "Launcher");
        assert_eq!(rows[0].on_boot, None);
        assert_eq!(rows[0].on_ignition, None);
        assert_eq!(rows[1].on_boot, Some(SwitchView::Active { enabled: false }));
        assert_eq!(rows[1].on_ignition, Some(SwitchView::Active { enabled: false }));
        assert_eq!(rows[2].on_boot, Some(SwitchView::Active { enabled: false }));
        assert_eq!(rows[2].on_ignition, None);
        assert_eq!(rows[3].on_boot, None);
        assert_eq!(rows[3].on_ignition, Some(SwitchView::Active { enabled: false }));
        assert_eq!(rows[4].on_boot, None);
        assert_eq!(rows[4].on_ignition, None);

        // Toggle "On boot" ON for row 1 (both): y = 60 + 102 + 50 = 212.
        assert_eq!(
            tap(&mut l, APP_INFO_LAYOUT.boot_switch.center_x, 212, 12),
            vec![Action::SaveSettings]
        );
        assert!(l.settings().get(&id("both"), AutostartTrigger::Boot));
        assert!(!l.settings().get(&id("both"), AutostartTrigger::Ignition));

        // Toggle "On ignition" ON for row 1 (both): y = 212.
        assert_eq!(
            tap(&mut l, APP_INFO_LAYOUT.ignition_switch.center_x, 212, 13),
            vec![Action::SaveSettings]
        );
        assert!(l.settings().get(&id("both"), AutostartTrigger::Boot));
        assert!(l.settings().get(&id("both"), AutostartTrigger::Ignition));

        // The only switch of row 2 (boot-only, y = 60 + 204 + 50 = 314) has its own place, and a
        // tap anywhere on it turns it on, the next one off.
        let only = APP_INFO_LAYOUT.single_switch;
        for (x, enabled) in [(only.x, true), (only.x + only.width - 1, false)] {
            assert_eq!(tap(&mut l, x, 314, 14), vec![Action::SaveSettings]);
            assert_eq!(l.settings().get(&id("boot-only"), AutostartTrigger::Boot), enabled);
        }
        assert!(tap(&mut l, only.x - 1, 314, 14).is_empty());

        // Second tap on bottom-right corner ("Apps") returns to Grid.
        assert!(tap(&mut l, 700, 400, 15).is_empty());
        assert_eq!(l.page().screen(), Screen::Grid);

        // A tap counts where the finger went down (y = 363 in grid body), not where it lifts
        // (y = 367 in the "App info" footer corner).
        l.handle(Event::TouchDown { x: 700, y: 363 }, Duration::from_secs(18));
        l.handle(Event::TouchUp { x: 700, y: 367 }, Duration::from_secs(18));
        assert_eq!(l.page().screen(), Screen::Grid);
    }

    #[test]
    fn app_info_offline_revert_and_manual_update_check_flow() {
        let apps = vec![
            app("van-diesel", AppKind::Top, true, true),
            app("custom-app", AppKind::Task, true, false),
        ];
        let mut l = ready_launcher(apps, LauncherSettings::default(), Memory::default(), true);
        l.set_launcher_version(AppVersion::parse("0.1.0").unwrap());
        l.set_update_inventory(
            BTreeMap::from([(id("van-diesel"), AppVersion::parse("0.1.0").unwrap())]),
            BTreeSet::from([id("van-diesel")]),
        );
        l.handle(Event::Visible(true), Duration::from_secs(10));
        tap(&mut l, 700, 400, 11);

        // Before any check: offline Revert on row 1 (van-diesel, y = 60 + 102 + 50 = 212) works!
        let rev_acts = tap(&mut l, 744, 212, 12);
        assert_eq!(rev_acts, vec![Action::StartUpdate(UpdateOp::Revert(id("van-diesel")))]);
        assert!(l.is_update_busy());

        // While busy, tapping "Check for updates" is ignored.
        assert!(tap(&mut l, 200, 395, 13).is_empty());

        // Completion emits both ReloadUpdateManifests and ReloadApps.
        let done_acts = l.handle(
            Event::UpdatePoll {
                active: false,
                status: Some(UpdateStatus {
                    op: UpdateOp::Revert(id("van-diesel")),
                    phase: UpdatePhase::Done,
                    percent: None,
                    message: "Reverted to 0.1.0".to_owned(),
                }),
            },
            Duration::from_secs(14),
        );
        assert_eq!(done_acts, vec![Action::ReloadUpdateManifests, Action::ReloadApps]);
        assert!(!l.is_update_busy());

        // Now tapping "Check for updates" starts UpdateOp::Check.
        let check_acts = tap(&mut l, 200, 395, 15);
        assert_eq!(check_acts, vec![Action::StartUpdate(UpdateOp::Check)]);
    }

    #[test]
    fn downgrade_and_upgrade_preserve_user_on_boot_choice_and_offscreen_row_is_not_hit() {
        let apps_v2 = vec![
            app("my-app", AppKind::Task, true, true),
            app("other", AppKind::Task, true, false),
        ];
        let mut settings = LauncherSettings::default();
        settings.set(id("my-app"), AutostartTrigger::Boot, true);

        // Downgrade my-app to v1 where on_boot is not supported, toggle another app, and save.
        let apps_v1 = vec![
            app("my-app", AppKind::Task, false, true),
            app("other", AppKind::Task, true, false),
        ];
        let mut l_v1 = ready_launcher(apps_v1, settings, Memory::default(), true);
        l_v1.handle(Event::Visible(true), Duration::from_secs(10));
        tap(&mut l_v1, 700, 400, 11);
        // Row 0 is Launcher, row 1 is my-app, row 2 is other (y = 60 + 204 + 50 = 314).
        assert_eq!(
            tap(&mut l_v1, APP_INFO_LAYOUT.single_switch.center_x, 314, 12),
            vec![Action::SaveSettings]
        );
        let saved = l_v1.settings().clone();

        // Upgrade back to v2: my-app's saved "On boot" choice is still ON.
        let l_v2 = ready_launcher(apps_v2, saved, Memory::default(), true);
        assert!(l_v2.settings().get(&id("my-app"), AutostartTrigger::Boot));

        // On a 3×2 grid with 7 apps at scroll_px = 0, row 2 (app-06) starts at y = 365 and must
        // not be hit at y = 364 (hits app-03) or y = 365 (footer).
        let seven: Vec<AppManifest> =
            (0..7).map(|i| app(&format!("app-{i:02}"), AppKind::Task, false, false)).collect();
        let l7 = ready_launcher(seven, LauncherSettings::default(), Memory::default(), true);
        let page = l7.page();
        assert_eq!(page.hit_test(100, 364), Some(HitTarget::App(id("app-03"))));
        assert_eq!(page.hit_test(100, 365), None);
    }

    #[test]
    fn queue_advances_after_20_second_timeout_and_on_refused_start() {
        let apps = vec![
            app("a-slow", AppKind::Top, true, false),
            app("b-next", AppKind::Task, true, false),
            app("c-third", AppKind::Task, true, false),
        ];
        let switches = legacy_settings(&["a-slow", "b-next", "c-third"]);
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
            let mut l = Launcher::new(Vec::new(), LauncherSettings::default(), mem, true);
            l.record_start(Duration::from_secs(secs));
            mem = l.memory().clone();
        }
        assert!(!mem.safe_mode);
        let mut l = Launcher::new(Vec::new(), LauncherSettings::default(), mem, true);
        l.record_start(Duration::from_secs(700));
        assert!(!l.memory().safe_mode);
        assert_eq!(l.memory().starts, vec![700]);
    }

    #[test]
    fn empty_page_and_six_app_grid_hide_scrollbar() {
        let empty = Launcher::new(Vec::new(), LauncherSettings::default(), Memory::default(), true);
        assert!(grid_tiles(&empty.page()).is_empty());
        assert!(empty.page().scrollbar.is_none());

        let six: Vec<AppManifest> =
            (0..6).map(|i| app(&format!("app-{i}"), AppKind::Task, false, false)).collect();
        let l6 = Launcher::new(six, LauncherSettings::default(), Memory::default(), true);
        assert!(l6.page().scrollbar.is_none());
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
        let switches = legacy_settings(&["boot-app"]);
        let mut l = Launcher::new(apps.clone(), switches.clone(), Memory::default(), true);
        l.handle(Event::BusReady(true), Duration::from_secs(1));
        l.handle(Event::Unit(id("boot-app"), snap(ActiveState::Inactive)), Duration::from_secs(1));

        assert!(
            !l.handle(Event::NodeState(3), Duration::from_secs(5)).contains(&Action::ReloadSystemd)
        );

        let a_boot = l.handle(Event::NodeState(5), Duration::from_secs(10));
        assert!(a_boot.contains(&Action::ReloadSystemd));
        assert!(!a_boot.contains(&Action::Start(id("boot-app"))));

        l.handle(Event::ReloadDone(false), Duration::from_secs(10));
        assert!(!l.handle(Event::Tick, Duration::from_secs(10)).contains(&Action::ReloadSystemd));
        assert!(l.handle(Event::Tick, Duration::from_secs(11)).contains(&Action::ReloadSystemd));

        l.handle(Event::ReloadDone(false), Duration::from_secs(11));
        assert!(!l.handle(Event::Tick, Duration::from_secs(12)).contains(&Action::ReloadSystemd));
        assert!(l.handle(Event::Tick, Duration::from_secs(13)).contains(&Action::ReloadSystemd));

        l.handle(Event::BusReady(false), Duration::from_secs(14));
        let a_bus = l.handle(Event::BusReady(true), Duration::from_secs(15));
        assert!(a_bus.contains(&Action::ReloadSystemd));
        assert!(!a_bus.contains(&Action::Start(id("boot-app"))));

        let mut restarted = Launcher::new(apps, switches, l.memory().clone(), true);
        restarted.handle(Event::BusReady(true), Duration::from_secs(20));
        restarted.handle(
            Event::Unit(id("boot-app"), snap(ActiveState::Inactive)),
            Duration::from_secs(20),
        );
        let a_re = restarted.handle(Event::NodeState(7), Duration::from_secs(21));
        assert!(a_re.contains(&Action::ReloadSystemd));
        assert!(!a_re.contains(&Action::Start(id("boot-app"))));

        let a_go = restarted.handle(Event::ReloadDone(true), Duration::from_secs(22));
        assert!(a_go.contains(&Action::Start(id("boot-app"))));
    }

    #[test]
    fn startup_reload_gives_up_after_max_failures_and_lets_starts_proceed() {
        let apps = vec![app("boot-app", AppKind::Task, true, false)];
        let switches = legacy_settings(&["boot-app"]);
        let mut l = Launcher::new(apps, switches, Memory::default(), true);
        l.handle(Event::BusReady(true), Duration::from_secs(1));
        l.handle(Event::Unit(id("boot-app"), snap(ActiveState::Inactive)), Duration::from_secs(1));

        assert!(
            l.handle(Event::NodeState(5), Duration::from_secs(10)).contains(&Action::ReloadSystemd)
        );
        assert_eq!(
            grid_tiles(&l.page())[0].status,
            Some(("Starting…".to_owned(), StatusTone::Pending))
        );
        assert!(l.handle(Event::ReloadDone(false), Duration::from_secs(10)).is_empty());

        assert!(l.handle(Event::Tick, Duration::from_secs(11)).contains(&Action::ReloadSystemd));
        assert!(l.handle(Event::ReloadDone(false), Duration::from_secs(11)).is_empty());

        assert!(l.handle(Event::Tick, Duration::from_secs(13)).contains(&Action::ReloadSystemd));
        assert!(l.handle(Event::ReloadDone(false), Duration::from_secs(13)).is_empty());

        assert!(l.handle(Event::Tick, Duration::from_secs(17)).contains(&Action::ReloadSystemd));
        let gave_up = l.handle(Event::ReloadDone(false), Duration::from_secs(17));
        assert!(gave_up.contains(&Action::ReloadGaveUp));
        assert!(gave_up.contains(&Action::Start(id("boot-app"))));
    }

    #[test]
    fn unwriteable_unit_file_shows_in_app_tile_blocks_start_but_allows_stop() {
        let apps = vec![app("van-diesel", AppKind::Top, true, false)];
        let switches = legacy_settings(&["van-diesel"]);
        let mut l = ready_launcher(apps, switches, Memory::default(), true);
        l.set_unit_errors(BTreeSet::from([id("van-diesel")]));
        l.handle(Event::Visible(true), Duration::from_secs(10));

        assert_eq!(
            grid_tiles(&l.page())[0].status,
            Some(("Couldn't prepare app".to_owned(), StatusTone::Warning))
        );

        let a = l.handle(Event::NodeState(7), Duration::from_secs(10));
        assert!(!a.contains(&Action::Start(id("van-diesel"))));

        assert!(tap(&mut l, 100, 90, 11).is_empty());
        assert!(l.memory().queue.is_empty());

        l.handle(Event::Unit(id("van-diesel"), snap(ActiveState::Active)), Duration::from_secs(12));
        assert!(tap(&mut l, 100, 90, 13).contains(&Action::Stop(id("van-diesel"))));
    }

    #[test]
    fn outgoing_firewall_opens_once_node_state_reaches_five_and_not_before() {
        let mut l =
            ready_launcher(Vec::new(), LauncherSettings::default(), Memory::default(), true);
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
        let mut l = Launcher::new(Vec::new(), LauncherSettings::default(), Memory::default(), true);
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
        let mut bad_fw =
            ready_launcher(Vec::new(), LauncherSettings::default(), Memory::default(), false);
        assert!(
            !bad_fw
                .handle(Event::NodeState(7), Duration::from_secs(10))
                .contains(&Action::AllowOutgoing)
        );

        let safe_mem = Memory { safe_mode: true, ..Memory::default() };
        let mut safe = ready_launcher(Vec::new(), LauncherSettings::default(), safe_mem, true);
        assert!(
            safe.handle(Event::NodeState(5), Duration::from_secs(10))
                .contains(&Action::AllowOutgoing)
        );
    }

    #[test]
    fn window_app_starts_on_tap_and_reopens_window_when_already_running() {
        let apps = vec![app("plex", AppKind::Window, false, false)];
        let mut l = ready_launcher(apps, LauncherSettings::default(), Memory::default(), true);
        l.handle(Event::Visible(true), Duration::from_secs(10));

        // 1. Tap stopped window app -> Start + ShowWindow.
        let acts = tap(&mut l, 100, 90, 11);
        assert!(acts.contains(&Action::Start(id("plex"))));
        assert!(acts.contains(&Action::ShowWindow(id("plex"))));

        // 2. App is now Active (window closed in background): tile is marked running.
        l.handle(Event::StartAccepted(id("plex")), Duration::from_secs(12));
        l.handle(Event::Unit(id("plex"), snap(ActiveState::Active)), Duration::from_secs(12));
        assert_eq!(grid_tiles(&l.page())[0].badge, TileBadge::Running);

        // 3. Tap already-running window app -> ShowWindow only (never stops or restarts it).
        let acts = tap(&mut l, 100, 90, 13);
        assert_eq!(acts, vec![Action::ShowWindow(id("plex"))]);
    }

    #[test]
    fn tapping_known_window_app_works_even_when_another_app_state_is_unknown() {
        let apps = vec![
            app("win-a", AppKind::Window, false, false),
            app("dash-a", AppKind::Top, false, false),
        ];
        let mut l = Launcher::new(apps, LauncherSettings::default(), Memory::default(), true);
        l.handle(Event::BusReady(true), Duration::from_secs(1));
        l.handle(Event::ReloadDone(true), Duration::from_secs(2));
        l.handle(Event::Visible(true), Duration::from_secs(3));
        // Only win-a's unit state is known; dash-a (on another screen) is still unknown (None).
        l.handle(Event::Unit(id("win-a"), snap(ActiveState::Inactive)), Duration::from_secs(4));

        let acts = tap(&mut l, 100, 90, 5);
        assert!(acts.contains(&Action::Start(id("win-a"))));
        assert!(acts.contains(&Action::ShowWindow(id("win-a"))));
    }

    #[test]
    fn tapping_known_window_app_waits_when_same_screen_app_state_is_unknown() {
        let apps = vec![
            app("win-a", AppKind::Window, false, false),
            app("win-b", AppKind::Window, false, false),
        ];
        let mut l = Launcher::new(apps, LauncherSettings::default(), Memory::default(), true);
        l.handle(Event::BusReady(true), Duration::from_secs(1));
        l.handle(Event::ReloadDone(true), Duration::from_secs(2));
        l.handle(Event::Visible(true), Duration::from_secs(3));
        // win-a is known Inactive, but win-b on the same screen is still unknown (None).
        l.handle(Event::Unit(id("win-a"), snap(ActiveState::Inactive)), Duration::from_secs(4));

        assert!(tap(&mut l, 100, 90, 5).is_empty());

        // Once win-b's state arrives (Active), tapping win-a stops win-b and starts win-a.
        l.handle(Event::Unit(id("win-b"), snap(ActiveState::Active)), Duration::from_secs(6));
        let acts = tap(&mut l, 100, 90, 7);
        assert!(acts.contains(&Action::Stop(id("win-b"))), "{acts:?}");
        assert!(acts.contains(&Action::Start(id("win-a"))), "{acts:?}");
        assert!(acts.contains(&Action::ShowWindow(id("win-a"))), "{acts:?}");
    }

    #[test]
    fn window_app_replaces_running_window_app_immediately() {
        let apps = vec![
            app("win-a", AppKind::Window, false, false),
            app("win-b", AppKind::Window, false, false),
        ];
        let mut l = ready_launcher(apps, LauncherSettings::default(), Memory::default(), true);
        l.handle(Event::Visible(true), Duration::from_secs(10));
        l.handle(Event::Unit(id("win-a"), snap(ActiveState::Active)), Duration::from_secs(11));

        // Tap win-b (tile 2, x=400, y=90): stops win-a AND starts/shows win-b immediately.
        let acts = tap(&mut l, 400, 90, 12);
        assert!(acts.contains(&Action::Stop(id("win-a"))), "{acts:?}");
        assert!(acts.contains(&Action::Start(id("win-b"))), "{acts:?}");
        assert!(acts.contains(&Action::ShowWindow(id("win-b"))), "{acts:?}");

        // Returning to launcher or opening a unit page stops nobody.
        assert!(l.handle(Event::Visible(false), Duration::from_secs(13)).is_empty());
        assert!(l.handle(Event::Visible(true), Duration::from_secs(14)).is_empty());
    }

    #[test]
    fn showing_a_running_window_app_ends_another_one_that_runs_as_well() {
        let apps = vec![
            app("win-a", AppKind::Window, false, false),
            app("win-b", AppKind::Window, false, false),
            app("van-diesel", AppKind::Top, false, false),
        ];
        // A launcher that has just started finds both windows and a dashboard running.
        let mut l = ready_launcher(apps, LauncherSettings::default(), Memory::default(), true);
        l.handle(Event::Visible(true), Duration::from_secs(10));
        for app in ["win-a", "win-b", "van-diesel"] {
            l.handle(Event::Unit(id(app), snap(ActiveState::Active)), Duration::from_secs(11));
        }

        let acts = tap(&mut l, 400, 90, 12);
        assert!(acts.contains(&Action::Stop(id("win-a"))), "{acts:?}");
        assert!(acts.contains(&Action::ShowWindow(id("win-b"))), "{acts:?}");
        assert!(!acts.contains(&Action::Start(id("win-b"))), "{acts:?}");
        assert!(!acts.contains(&Action::Stop(id("van-diesel"))), "{acts:?}");
    }

    #[test]
    fn window_app_and_dashboard_run_side_by_side_and_task_stops_neither() {
        let apps = vec![
            app("drive-in", AppKind::Window, false, false),
            app("van-diesel", AppKind::Top, false, false),
            app("stopper", AppKind::Task, false, false),
        ];
        let mut l = ready_launcher(apps, LauncherSettings::default(), Memory::default(), true);
        l.handle(Event::Visible(true), Duration::from_secs(10));

        // 1. Start dashboard (tile 2, x=400, y=90).
        let a1 = tap(&mut l, 400, 90, 11);
        assert!(a1.contains(&Action::Start(id("van-diesel"))));
        l.handle(Event::StartAccepted(id("van-diesel")), Duration::from_secs(12));
        l.handle(Event::Unit(id("van-diesel"), snap(ActiveState::Active)), Duration::from_secs(12));

        // 2. Start window app (tile 1, x=100, y=90): dashboard is NOT stopped.
        let a2 = tap(&mut l, 100, 90, 13);
        assert!(a2.contains(&Action::Start(id("drive-in"))));
        assert!(a2.contains(&Action::ShowWindow(id("drive-in"))));
        assert!(!a2.contains(&Action::Stop(id("van-diesel"))));
        l.handle(Event::StartAccepted(id("drive-in")), Duration::from_secs(14));
        l.handle(Event::Unit(id("drive-in"), snap(ActiveState::Active)), Duration::from_secs(14));

        // 3. Start task (tile 3, x=660, y=90): neither dashboard nor window app is stopped.
        let a3 = tap(&mut l, 660, 90, 15);
        assert!(a3.contains(&Action::Start(id("stopper"))));
        assert!(!a3.contains(&Action::Stop(id("drive-in"))));
        assert!(!a3.contains(&Action::Stop(id("van-diesel"))));
    }

    #[test]
    fn window_app_does_not_wait_for_hung_previous_window_app() {
        let apps = vec![
            app("win-a", AppKind::Window, false, false),
            app("win-b", AppKind::Window, false, false),
        ];
        let mut l = ready_launcher(apps, LauncherSettings::default(), Memory::default(), true);
        l.handle(Event::Visible(true), Duration::from_secs(10));
        l.handle(Event::Unit(id("win-a"), snap(ActiveState::Active)), Duration::from_secs(11));

        // Tap win-b while win-a is running: win-b starts immediately without waiting for win-a.
        let acts = tap(&mut l, 400, 90, 12);
        assert!(acts.contains(&Action::Stop(id("win-a"))));
        assert!(acts.contains(&Action::Start(id("win-b"))));
        assert!(acts.contains(&Action::ShowWindow(id("win-b"))));
        l.handle(Event::StartAccepted(id("win-b")), Duration::from_secs(13));
        l.handle(Event::Unit(id("win-b"), snap(ActiveState::Active)), Duration::from_secs(13));

        // win-a hangs in Deactivating for > STOP_RETRY_INTERVAL: stop is retried in background,
        // while win-b stays running undisturbed.
        l.handle(
            Event::Unit(id("win-a"), snap(ActiveState::Deactivating)),
            Duration::from_secs(14),
        );
        let retry = l.handle(Event::Tick, Duration::from_secs(17));
        assert!(retry.contains(&Action::Stop(id("win-a"))), "{retry:?}");
        assert!(!retry.contains(&Action::Stop(id("win-b"))), "{retry:?}");
    }

    #[test]
    fn rapid_double_tap_on_two_window_apps_stops_first_and_starts_second() {
        let apps = vec![
            app("win-a", AppKind::Window, false, false),
            app("win-b", AppKind::Window, false, false),
        ];
        let mut l = ready_launcher(apps, LauncherSettings::default(), Memory::default(), true);
        l.handle(Event::Visible(true), Duration::from_secs(10));

        // Tap win-a (tile 1), then immediately tap win-b (tile 2) before StartAccepted arrives.
        let a1 = tap(&mut l, 100, 90, 11);
        assert!(a1.contains(&Action::Start(id("win-a"))));
        assert!(a1.contains(&Action::ShowWindow(id("win-a"))));

        let a2 = tap(&mut l, 400, 90, 11);
        assert!(a2.contains(&Action::Stop(id("win-a"))), "{a2:?}");
        assert!(a2.contains(&Action::Start(id("win-b"))), "{a2:?}");
        assert!(a2.contains(&Action::ShowWindow(id("win-b"))), "{a2:?}");

        // If win-b fails to start, win-a stays stopped (no automatic fallback to win-a).
        let a3 = l
            .handle(Event::StartFailed { id: id("win-b"), refused: true }, Duration::from_secs(12));
        assert!(!a3.contains(&Action::Start(id("win-a"))), "{a3:?}");
    }

    #[test]
    fn touch_after_restart_without_set_visible_recovers_visibility_and_opens_app() {
        let apps = vec![app("win-a", AppKind::Window, false, false)];
        let mut l = ready_launcher(apps, LauncherSettings::default(), Memory::default(), true);
        // Simulate restart while page is already visible: `setVisible(true)` was never re-sent.
        assert!(!l.is_visible());

        let acts = tap(&mut l, 100, 90, 11);
        assert!(l.is_visible());
        assert!(acts.contains(&Action::Start(id("win-a"))));
        assert!(acts.contains(&Action::ShowWindow(id("win-a"))));
    }

    #[test]
    fn queued_app_waits_only_during_exchange_and_for_fresh_unit_states_after() {
        let apps = vec![app("stt", AppKind::Task, false, true)];
        let switches = legacy_settings(&["stt"]);
        let mut l = ready_launcher(apps, switches, Memory::default(), true);
        l.handle(Event::NodeState(7), Duration::from_secs(10));

        // During a slow download (not yet exchanging folders), app starts are NOT blocked.
        l.handle(
            Event::UpdatePoll {
                active: true,
                status: Some(crate::update::status::UpdateStatus {
                    op: UpdateOp::App { id: id("stt"), channel: Channel::Stable },
                    phase: crate::update::status::UpdatePhase::Downloading,
                    percent: Some(25),
                    message: String::new(),
                }),
            },
            Duration::from_secs(11),
        );
        let a_dl = l.handle(Event::Ignition(Some(true)), Duration::from_secs(12));
        assert!(a_dl.contains(&Action::Start(id("stt"))));
        l.handle(Event::StartAccepted(id("stt")), Duration::from_secs(12));
        l.handle(Event::Unit(id("stt"), snap(ActiveState::Inactive)), Duration::from_secs(13));
        l.handle(Event::Ignition(Some(false)), Duration::from_secs(14));

        // Once the worker enters `Installing` (exchanging folders), queued starts wait.
        l.handle(
            Event::UpdatePoll {
                active: true,
                status: Some(crate::update::status::UpdateStatus {
                    op: UpdateOp::App { id: id("stt"), channel: Channel::Stable },
                    phase: crate::update::status::UpdatePhase::Installing,
                    percent: None,
                    message: "Installing".to_owned(),
                }),
            },
            Duration::from_secs(15),
        );
        let a_during = l.handle(Event::Ignition(Some(true)), Duration::from_secs(16));
        assert!(!a_during.contains(&Action::Start(id("stt"))));

        // Worker finishes -> ReloadApps & ReloadUpdateManifests fire, all unit states become
        // unknown, and `Start` is NOT emitted yet on stale states.
        let a_done = l.handle(
            Event::UpdatePoll {
                active: false,
                status: Some(crate::update::status::UpdateStatus {
                    op: UpdateOp::App { id: id("stt"), channel: Channel::Stable },
                    phase: crate::update::status::UpdatePhase::Done,
                    percent: None,
                    message: "Updated.".to_owned(),
                }),
            },
            Duration::from_secs(17),
        );
        assert!(a_done.contains(&Action::ReloadApps));
        assert!(!a_done.contains(&Action::Start(id("stt"))));

        // Once a fresh unit state arrives from systemd, the queued app starts safely.
        let a_fresh =
            l.handle(Event::Unit(id("stt"), snap(ActiveState::Inactive)), Duration::from_secs(18));
        assert!(a_fresh.contains(&Action::Start(id("stt"))));
    }

    #[test]
    fn worker_killed_after_rename_triggers_systemd_reload_only_when_unit_changed() {
        let apps = vec![app("van-diesel", AppKind::Top, false, false)];
        let mut l =
            ready_launcher(apps.clone(), LauncherSettings::default(), Memory::default(), true);
        l.handle(Event::NodeState(7), Duration::from_secs(10));

        // Worker was installing, then died without writing Done/Error after renaming the folder
        // (and before calling daemon-reload).
        l.handle(
            Event::UpdatePoll {
                active: true,
                status: Some(crate::update::status::UpdateStatus {
                    op: UpdateOp::App { id: id("van-diesel"), channel: Channel::Stable },
                    phase: crate::update::status::UpdatePhase::Installing,
                    percent: None,
                    message: String::new(),
                }),
            },
            Duration::from_secs(11),
        );
        let a_killed = l.handle(
            Event::UpdatePoll {
                active: false,
                status: Some(crate::update::status::UpdateStatus {
                    op: UpdateOp::App { id: id("van-diesel"), channel: Channel::Stable },
                    phase: crate::update::status::UpdatePhase::Installing,
                    percent: None,
                    message: String::new(),
                }),
            },
            Duration::from_secs(12),
        );
        assert!(a_killed.contains(&Action::ReloadApps));

        // ReloadApps writes a changed unit file -> launcher triggers its own ReloadSystemd.
        let a_reload = l.handle(
            Event::AppsReloaded {
                apps: apps.clone(),
                backups: BTreeMap::new(),
                bundled_ids: BTreeSet::new(),
                units_changed: true,
            },
            Duration::from_secs(13),
        );
        assert!(a_reload.contains(&Action::ReloadSystemd));
        l.handle(Event::ReloadDone(true), Duration::from_secs(14));

        // When no unit file changed, ReloadSystemd is NOT triggered.
        let a_same = l.handle(
            Event::AppsReloaded {
                apps,
                backups: BTreeMap::new(),
                bundled_ids: BTreeSet::new(),
                units_changed: false,
            },
            Duration::from_secs(15),
        );
        assert!(!a_same.contains(&Action::ReloadSystemd));
    }

    fn open_info(l: &mut Launcher, t: u64) {
        l.handle(Event::Visible(true), Duration::from_secs(t));
        tap(l, 700, 400, t);
        assert_eq!(l.page().screen(), Screen::AppInfo);
    }

    fn stop_btn_center(row: &InfoRowView) -> (i32, i32) {
        (
            row.stop_slot().x + row.stop_slot().width / 2,
            row.y + APP_INFO_LAYOUT.controls_top_offset + APP_INFO_LAYOUT.controls_height / 2,
        )
    }

    #[test]
    fn app_info_stop_running_app_transitions_to_stopping_and_none_without_restarting() {
        let apps = vec![app("stopper", AppKind::Task, false, true)];
        let settings = LauncherSettings {
            on_ignition: BTreeMap::from([(id("stopper"), true)]),
            ..LauncherSettings::default()
        };
        let mut l = ready_launcher(apps, settings, Memory::default(), true);
        l.handle(Event::NodeState(7), Duration::from_secs(10));
        l.handle(Event::Ignition(Some(true)), Duration::from_secs(10));
        l.handle(Event::StartAccepted(id("stopper")), Duration::from_secs(11));
        l.handle(
            Event::Unit(
                id("stopper"),
                UnitSnapshot {
                    active_state: ActiveState::Active,
                    main_pid: 42,
                    ..Default::default()
                },
            ),
            Duration::from_secs(12),
        );

        open_info(&mut l, 13);
        let rows = info_rows(&l.page()).to_vec();
        // Launcher row never shows a Stop button.
        assert_eq!(rows[0].stop, InfoRowStop::None);
        assert_eq!(rows[1].stop, InfoRowStop::Stop);
        let (sx, sy) = stop_btn_center(&rows[1]);
        // The bottom edge of the Stop button (y+95) hits StopApp, too.
        assert_eq!(
            l.page().hit_test(APP_INFO_LAYOUT.stop.x + 5, rows[1].y + 95),
            Some(HitTarget::StopApp(id("stopper")))
        );

        // Tap Stop -> Action::Stop emitted, button replaced by "Stopping…", target removed.
        let a_stop = tap(&mut l, sx, sy, 14);
        assert_eq!(a_stop, vec![Action::Stop(id("stopper"))]);
        assert_eq!(info_rows(&l.page())[1].stop, InfoRowStop::Stopping);
        assert_eq!(l.page().hit_test(sx, sy), None);

        // Second tap while stopping does nothing.
        assert!(tap(&mut l, sx, sy, 15).is_empty());

        // Unit finishes stopping -> nothing shown, row y unchanged, no auto-restart.
        let a_gone = l.handle(
            Event::Unit(id("stopper"), snap(ActiveState::Inactive)),
            Duration::from_secs(16),
        );
        assert!(!a_gone.contains(&Action::Start(id("stopper"))));
        let rows_after = info_rows(&l.page()).to_vec();
        assert_eq!(rows_after[1].stop, InfoRowStop::None);
        assert_eq!(rows_after[1].y, rows[1].y);

        // Next ignition cycle starts it again.
        l.handle(Event::Ignition(Some(false)), Duration::from_secs(17));
        let a_ign = l.handle(Event::Ignition(Some(true)), Duration::from_secs(18));
        assert!(a_ign.contains(&Action::Start(id("stopper"))));
    }

    #[test]
    fn app_info_stop_starting_and_queued_and_stopped_meanwhile() {
        let apps = vec![
            app("a-starting", AppKind::Top, false, false),
            app("b-queued", AppKind::Task, false, false),
            app("c-stopped", AppKind::Window, false, false),
        ];
        let mem = Memory {
            booted: true,
            queue: vec![
                QueueItem { id: id("a-starting"), reason: QueueReason::User },
                QueueItem { id: id("b-queued"), reason: QueueReason::User },
            ],
            ..Memory::default()
        };
        let mut l = ready_launcher(apps, LauncherSettings::default(), mem, true);
        // `a-starting` is now actively starting (in flight); `b-queued` is still Inactive and
        // waiting behind it in the queue.
        l.handle(Event::Unit(id("c-stopped"), snap(ActiveState::Active)), Duration::from_secs(5));

        open_info(&mut l, 6);
        let rows = info_rows(&l.page()).to_vec();
        assert_eq!(rows[1].stop, InfoRowStop::Stop); // a-starting
        assert_eq!(rows[2].stop, InfoRowStop::Stop); // b-queued

        // Tapping Stop on queued-only app dequeues it without sending Action::Stop or Stopping….
        let (bx, by) = stop_btn_center(&rows[2]);
        let a2 = tap(&mut l, bx, by, 7);
        assert!(!a2.iter().any(|a| matches!(a, Action::Stop(_))));
        assert!(a2.contains(&Action::SaveMemory));
        assert_eq!(info_rows(&l.page())[2].stop, InfoRowStop::None);

        // Tapping Stop on starting app sends Action::Stop, removes it from queue, and shows Stopping….
        let (ax, ay) = stop_btn_center(&rows[1]);
        let a1 = tap(&mut l, ax, ay, 8);
        assert!(a1.contains(&Action::Stop(id("a-starting"))));
        assert!(a1.contains(&Action::SaveMemory));
        assert!(l.memory().queue.is_empty());
        assert_eq!(info_rows(&l.page())[1].stop, InfoRowStop::Stopping);

        // Stopped meanwhile: if c-stopped becomes Inactive before tap lands, tap is a no-op.
        // Scroll down one row so c-stopped is visible.
        l.handle(Event::TouchDown { x: 400, y: 280 }, Duration::from_secs(9));
        l.handle(Event::TouchMove { x: 400, y: 178 }, Duration::from_secs(9));
        l.handle(Event::TouchUp { x: 400, y: 178 }, Duration::from_secs(9));
        let (cx, cy) = stop_btn_center(&info_rows(&l.page())[3]);
        l.handle(
            Event::Unit(id("c-stopped"), snap(ActiveState::Inactive)),
            Duration::from_secs(10),
        );
        assert!(tap(&mut l, cx, cy, 10).is_empty());
    }

    #[test]
    fn app_info_stop_hung_app_stays_stopping_with_one_stop_per_four_seconds() {
        let apps = vec![app("hung", AppKind::Window, false, false)];
        let mut l = ready_launcher(apps, LauncherSettings::default(), Memory::default(), true);
        let active =
            UnitSnapshot { active_state: ActiveState::Active, main_pid: 99, ..Default::default() };
        l.handle(Event::Unit(id("hung"), active.clone()), Duration::from_secs(5));
        open_info(&mut l, 6);
        let (sx, sy) = stop_btn_center(&info_rows(&l.page())[1]);

        // Tap Stop -> one Action::Stop at t=10.
        assert_eq!(tap(&mut l, sx, sy, 10), vec![Action::Stop(id("hung"))]);
        assert_eq!(info_rows(&l.page())[1].stop, InfoRowStop::Stopping);

        // App ignores stop: polls at t=11..13 report Active, must stay Stopping… and emit 0 stops.
        for t in 11..=13 {
            let a_unit = l.handle(Event::Unit(id("hung"), active.clone()), Duration::from_secs(t));
            let a_tick = l.handle(Event::Tick, Duration::from_secs(t));
            assert!(!a_unit.contains(&Action::Stop(id("hung"))));
            assert!(!a_tick.contains(&Action::Stop(id("hung"))));
            assert_eq!(info_rows(&l.page())[1].stop, InfoRowStop::Stopping);
            assert_eq!(l.page().hit_test(sx, sy), None);
        }

        // At t=14 (4 s later) -> exactly one retry.
        let retry1 = l.handle(Event::Tick, Duration::from_secs(14));
        assert_eq!(retry1.iter().filter(|a| **a == Action::Stop(id("hung"))).count(), 1);

        // Polls and ticks at t=15..17 emit 0 stops; t=18 emits one more retry.
        for t in 15..=17 {
            let a_unit = l.handle(Event::Unit(id("hung"), active.clone()), Duration::from_secs(t));
            let a_tick = l.handle(Event::Tick, Duration::from_secs(t));
            assert!(!a_unit.contains(&Action::Stop(id("hung"))));
            assert!(!a_tick.contains(&Action::Stop(id("hung"))));
            assert_eq!(info_rows(&l.page())[1].stop, InfoRowStop::Stopping);
        }
        let retry2 = l.handle(Event::Tick, Duration::from_secs(18));
        assert_eq!(retry2.iter().filter(|a| **a == Action::Stop(id("hung"))).count(), 1);

        // Once Inactive arrives, Stopping… clears and retries cease.
        l.handle(Event::Unit(id("hung"), snap(ActiveState::Inactive)), Duration::from_secs(19));
        assert_eq!(info_rows(&l.page())[1].stop, InfoRowStop::None);
        assert!(
            !l.handle(Event::Tick, Duration::from_secs(25)).contains(&Action::Stop(id("hung")))
        );
    }

    #[test]
    fn dashboard_replacement_ignoring_stop_stays_stopping_with_one_stop_per_four_seconds() {
        let apps = vec![
            app("dash-a", AppKind::Top, false, false),
            app("dash-b", AppKind::Top, false, false),
        ];
        let mut l = ready_launcher(apps, LauncherSettings::default(), Memory::default(), true);
        l.handle(Event::NodeState(7), Duration::from_secs(1));
        let active =
            UnitSnapshot { active_state: ActiveState::Active, main_pid: 55, ..Default::default() };
        l.handle(Event::Unit(id("dash-a"), active.clone()), Duration::from_secs(5));
        l.handle(Event::Visible(true), Duration::from_secs(5));

        // Tap dash-b tile (col 1, row 0) -> stops dash-a once at t=10.
        let a_tap = tap(&mut l, 400, 120, 10);
        assert_eq!(a_tap.iter().filter(|a| **a == Action::Stop(id("dash-a"))).count(), 1);
        assert!(!a_tap.contains(&Action::Start(id("dash-b"))));
        assert_eq!(
            grid_tiles(&l.page())[0].status,
            Some(("Stopping…".to_owned(), StatusTone::Pending))
        );

        // dash-a ignores stop: Active polls and ticks at t=11..13 emit 0 stops and keep Stopping….
        for t in 11..=13 {
            let a_unit =
                l.handle(Event::Unit(id("dash-a"), active.clone()), Duration::from_secs(t));
            let a_tick = l.handle(Event::Tick, Duration::from_secs(t));
            assert!(!a_unit.contains(&Action::Stop(id("dash-a"))));
            assert!(!a_tick.contains(&Action::Stop(id("dash-a"))));
            assert!(!a_tick.contains(&Action::Start(id("dash-b"))));
            assert_eq!(
                grid_tiles(&l.page())[0].status,
                Some(("Stopping…".to_owned(), StatusTone::Pending))
            );
        }

        // At t=14 (4 s later) -> exactly one retry; dash-b still waits.
        let retry = l.handle(Event::Tick, Duration::from_secs(14));
        assert_eq!(retry.iter().filter(|a| **a == Action::Stop(id("dash-a"))).count(), 1);
        assert!(!retry.contains(&Action::Start(id("dash-b"))));

        // When dash-a finally goes Inactive, dash-b starts.
        let a_done = l.handle(
            Event::Unit(id("dash-a"), snap(ActiveState::Inactive)),
            Duration::from_secs(15),
        );
        assert!(a_done.contains(&Action::Start(id("dash-b"))));
    }

    #[test]
    fn app_info_stop_with_unknown_unit_sends_stop_and_clears_queue() {
        let apps = vec![app("flaky", AppKind::Window, false, false)];
        let mem = Memory {
            booted: true,
            queue: vec![QueueItem { id: id("flaky"), reason: QueueReason::User }],
            ..Memory::default()
        };
        let mut l = ready_launcher(apps, LauncherSettings::default(), mem, true);
        // Transient StartFailed sets unit to None (unknown) while keeping it in the queue.
        l.handle(Event::StartFailed { id: id("flaky"), refused: false }, Duration::from_secs(5));
        open_info(&mut l, 6);
        let rows = info_rows(&l.page()).to_vec();
        assert_eq!(rows[1].stop, InfoRowStop::Stop);

        let (sx, sy) = stop_btn_center(&rows[1]);
        let a_stop = tap(&mut l, sx, sy, 7);
        assert!(a_stop.contains(&Action::Stop(id("flaky"))));
        assert!(a_stop.contains(&Action::SaveMemory));
        assert!(l.memory().queue.is_empty());
        assert_eq!(info_rows(&l.page())[1].stop, InfoRowStop::Stopping);

        l.handle(Event::Unit(id("flaky"), snap(ActiveState::Inactive)), Duration::from_secs(8));
        assert_eq!(info_rows(&l.page())[1].stop, InfoRowStop::None);
    }

    #[test]
    fn apps_reloaded_drops_wanted_stop_of_removed_app() {
        let apps = vec![app("gone", AppKind::Top, false, false)];
        let mut l = ready_launcher(apps, LauncherSettings::default(), Memory::default(), true);
        l.handle(Event::Unit(id("gone"), snap(ActiveState::Active)), Duration::from_secs(5));
        open_info(&mut l, 6);
        let (sx, sy) = stop_btn_center(&info_rows(&l.page())[1]);
        assert_eq!(tap(&mut l, sx, sy, 10), vec![Action::Stop(id("gone"))]);

        // App is removed from apps/ while stop was still wanted.
        l.handle(
            Event::AppsReloaded {
                apps: Vec::new(),
                backups: BTreeMap::new(),
                bundled_ids: BTreeSet::new(),
                units_changed: false,
            },
            Duration::from_secs(11),
        );
        // Future ticks must never repeat Action::Stop for the removed app.
        assert!(
            !l.handle(Event::Tick, Duration::from_secs(20)).contains(&Action::Stop(id("gone")))
        );
    }

    #[test]
    fn app_info_stop_offline_bus_safe_mode_and_pending_job() {
        let apps = vec![app("job-app", AppKind::Task, true, true)];
        let mem = Memory { safe_mode: true, ..Memory::default() };
        let mut l = ready_launcher(apps, LauncherSettings::default(), mem, true);
        // Inactive with pending job counts as starting -> Stop button shown even in safe mode.
        l.handle(
            Event::Unit(
                id("job-app"),
                UnitSnapshot {
                    active_state: ActiveState::Inactive,
                    has_job: true,
                    ..Default::default()
                },
            ),
            Duration::from_secs(5),
        );
        open_info(&mut l, 6);
        let rows = info_rows(&l.page()).to_vec();
        assert_eq!(rows[1].stop, InfoRowStop::Stop);
        assert!(matches!(rows[1].on_boot, Some(SwitchView::Disabled { .. })));

        // Bus goes offline before tap: tapping Stop immediately shows Stopping… and dispatches
        // Action::Stop as soon as the bus reconnects.
        l.handle(Event::BusReady(false), Duration::from_secs(7));
        let (sx, sy) = stop_btn_center(&rows[1]);
        assert!(tap(&mut l, sx, sy, 8).is_empty());
        assert_eq!(info_rows(&l.page())[1].stop, InfoRowStop::Stopping);
        assert_eq!(l.page().hit_test(sx, sy), None);

        let a_reconn = l.handle(Event::BusReady(true), Duration::from_secs(9));
        assert!(a_reconn.contains(&Action::Stop(id("job-app"))));
    }

    #[test]
    fn app_info_drag_starting_on_stop_button_scrolls_and_does_not_stop() {
        let apps = vec![
            app("app-a", AppKind::Window, false, false),
            app("app-b", AppKind::Top, false, false),
            app("app-c", AppKind::Task, false, true),
            app("app-d", AppKind::Top, false, false),
        ];
        let mut l = ready_launcher(apps, LauncherSettings::default(), Memory::default(), true);
        l.handle(Event::Unit(id("app-a"), snap(ActiveState::Active)), Duration::from_secs(5));
        open_info(&mut l, 6);
        let (sx, sy) = stop_btn_center(&info_rows(&l.page())[1]);

        // Vertical drag starting on the Stop button scrolls the list and must NOT stop app-a.
        l.handle(Event::TouchDown { x: sx, y: sy }, Duration::from_secs(7));
        l.handle(Event::TouchMove { x: sx, y: sy - 40 }, Duration::from_secs(7));
        let actions = l.handle(Event::TouchUp { x: sx, y: sy - 40 }, Duration::from_secs(7));
        assert!(actions.is_empty());
        assert_eq!(info_rows(&l.page())[1].stop, InfoRowStop::Stop);

        // Horizontal drag (even with 0 scroll) starting on the Stop button must NOT stop app-a.
        let (sx2, sy2) = stop_btn_center(&info_rows(&l.page())[1]);
        l.handle(Event::TouchDown { x: sx2, y: sy2 }, Duration::from_secs(8));
        l.handle(Event::TouchMove { x: sx2 + 20, y: sy2 }, Duration::from_secs(8));
        let actions2 = l.handle(Event::TouchUp { x: sx2 + 20, y: sy2 }, Duration::from_secs(8));
        assert!(actions2.is_empty());
        assert_eq!(info_rows(&l.page())[1].stop, InfoRowStop::Stop);
    }

    #[test]
    fn app_info_hides_stop_button_only_for_app_being_updated_or_reverted() {
        let apps = vec![
            app("app-a", AppKind::Top, false, false),
            app("app-b", AppKind::Window, false, false),
        ];
        let mut l = ready_launcher(apps, LauncherSettings::default(), Memory::default(), true);
        l.set_update_inventory(BTreeMap::new(), BTreeSet::from([id("app-a"), id("app-b")]));
        l.handle(Event::Unit(id("app-a"), snap(ActiveState::Active)), Duration::from_secs(5));
        l.handle(Event::Unit(id("app-b"), snap(ActiveState::Active)), Duration::from_secs(5));
        open_info(&mut l, 6);

        // Updating app-a hides app-a's Stop button, while app-b keeps its Stop button.
        l.handle(
            Event::UpdatePoll {
                active: true,
                status: Some(crate::update::status::UpdateStatus {
                    op: UpdateOp::App { id: id("app-a"), channel: Channel::Stable },
                    phase: crate::update::status::UpdatePhase::Downloading,
                    percent: Some(40),
                    message: String::new(),
                }),
            },
            Duration::from_secs(7),
        );
        let page = l.page();
        let rows = info_rows(&page);
        assert_eq!(rows[1].stop, InfoRowStop::None);
        assert_eq!(rows[2].stop, InfoRowStop::Stop);

        // Reverting app-b hides app-b's Stop button.
        l.handle(
            Event::UpdatePoll {
                active: true,
                status: Some(crate::update::status::UpdateStatus {
                    op: UpdateOp::Revert(id("app-b")),
                    phase: crate::update::status::UpdatePhase::Reverting,
                    percent: None,
                    message: String::new(),
                }),
            },
            Duration::from_secs(8),
        );
        assert_eq!(info_rows(&l.page())[2].stop, InfoRowStop::None);
    }

    const DRIVE_IN: (i32, i32) = (100, 90);
    const VAN_DIESEL: (i32, i32) = (400, 90);

    /// The page is open, `drive-in` runs, and two dashboards and another window app don't.
    fn launcher_with_film() -> Launcher {
        let apps = vec![
            app("drive-in", AppKind::Window, false, false),
            app("van-diesel", AppKind::Top, true, true),
            app("light-foot", AppKind::Top, false, false),
            app("web", AppKind::Window, false, false),
        ];
        let switches = legacy_settings(&["van-diesel"]);
        let booted = Memory { booted: true, ..Memory::default() };
        let mut l = ready_launcher(apps, switches, booted, true);
        l.handle(Event::NodeState(7), Duration::from_secs(10));
        l.handle(Event::Visible(true), Duration::from_secs(10));
        unit(&mut l, "drive-in", ActiveState::Active, 10_000);
        l
    }

    /// As [`launcher_with_film`], with the film on the top screen.
    fn launcher_with_film_on_top() -> Launcher {
        let mut l = launcher_with_film();
        assert_eq!(ask(&mut l, "drive-in", 11_000), [yours("drive-in")]);
        l
    }

    fn unit(l: &mut Launcher, app: &str, state: ActiveState, ms: u64) -> Vec<Action> {
        l.handle(Event::Unit(id(app), snap(state)), Duration::from_millis(ms))
    }

    fn ask(l: &mut Launcher, app: &str, ms: u64) -> Vec<Action> {
        l.handle(Event::Top(id(app), TopRequest::On), Duration::from_millis(ms))
    }

    fn give_back(l: &mut Launcher, app: &str, ms: u64) -> Vec<Action> {
        l.handle(Event::Top(id(app), TopRequest::Off), Duration::from_millis(ms))
    }

    fn tick(l: &mut Launcher, ms: u64) -> Vec<Action> {
        l.handle(Event::Tick, Duration::from_millis(ms))
    }

    fn yours(app: &str) -> Action {
        Action::TellTop(id(app), TopNotice::Yours)
    }

    fn lost(app: &str) -> Action {
        Action::TellTop(id(app), TopNotice::Lost)
    }

    fn start(app: &str) -> Action {
        Action::Start(id(app))
    }

    fn stop(app: &str) -> Action {
        Action::Stop(id(app))
    }

    fn stop_hung(app: &str) -> Action {
        let reason = HUNG_WINDOW_RESULT_TEXT.to_owned();
        Action::StopWithReason { id: id(app), reason, rss_bytes: None }
    }

    #[test]
    fn film_gets_top_screen_only_once_the_running_dashboard_is_gone() {
        let mut l = launcher_with_film();
        unit(&mut l, "van-diesel", ActiveState::Active, 11_000);

        assert_eq!(ask(&mut l, "drive-in", 12_000), [stop("van-diesel")]);
        // Asking again while the dashboard is still stopping changes nothing.
        assert_eq!(ask(&mut l, "drive-in", 12_500), []);
        assert_eq!(unit(&mut l, "van-diesel", ActiveState::Deactivating, 13_000), []);
        // A lost stop is sent again, as for a dashboard that replaces another.
        assert_eq!(tick(&mut l, 16_000), [stop("van-diesel")]);
        assert_eq!(unit(&mut l, "van-diesel", ActiveState::Inactive, 17_000), [yours("drive-in")]);
        assert_eq!(tick(&mut l, 18_000), []);
    }

    #[test]
    fn film_drops_queued_and_stops_starting_dashboard() {
        // Started, but not yet accepted by systemd: it is still in the queue, too.
        let mut l = launcher_with_film();
        assert!(tap(&mut l, VAN_DIESEL.0, VAN_DIESEL.1, 11).contains(&start("van-diesel")));
        assert_eq!(ask(&mut l, "drive-in", 12_000), [stop("van-diesel"), Action::SaveMemory]);
        assert!(l.memory().queue.is_empty());
        assert_eq!(unit(&mut l, "van-diesel", ActiveState::Inactive, 13_000), [yours("drive-in")]);
        assert_eq!(tick(&mut l, 40_000), []);

        // Waiting for another dashboard to stop.
        let mut l = launcher_with_film();
        unit(&mut l, "light-foot", ActiveState::Active, 11_000);
        tap(&mut l, VAN_DIESEL.0, VAN_DIESEL.1, 12);
        assert_eq!(l.memory().queue.len(), 1);
        assert_eq!(ask(&mut l, "drive-in", 12_500), [Action::SaveMemory]);
        assert_eq!(unit(&mut l, "light-foot", ActiveState::Inactive, 13_000), [yours("drive-in")]);
        assert!(l.memory().queue.is_empty());
    }

    #[test]
    fn tapped_dashboard_waits_at_the_head_until_the_film_gave_the_screen_back() {
        let mut l = launcher_with_film_on_top();
        let acts = tap(&mut l, VAN_DIESEL.0, VAN_DIESEL.1, 12);
        assert_eq!(acts, [lost("drive-in"), Action::SaveMemory]);
        assert_eq!(l.memory().queue[0].id, id("van-diesel"));
        // Told once; a request that crossed `TOP LOST` doesn't cost the dashboard its turn.
        assert_eq!(tick(&mut l, 12_500), []);
        assert_eq!(ask(&mut l, "drive-in", 13_000), []);

        assert_eq!(give_back(&mut l, "drive-in", 13_500), [start("van-diesel")]);
        assert_eq!(tick(&mut l, 20_000), []);
    }

    #[test]
    fn film_still_opening_the_screen_has_time_to_give_it_back() {
        let mut l = launcher_with_film_on_top();
        tap(&mut l, VAN_DIESEL.0, VAN_DIESEL.1, 12);
        for ms in [14_000, 17_000, 19_000] {
            assert_eq!(tick(&mut l, ms), []);
        }
        assert_eq!(give_back(&mut l, "drive-in", 19_500), [start("van-diesel")]);
    }

    #[test]
    fn film_that_keeps_the_screen_is_stopped_after_eight_seconds_and_the_dashboard_starts() {
        for connection_ends in [true, false] {
            let mut l = launcher_with_film_on_top();
            tap(&mut l, VAN_DIESEL.0, VAN_DIESEL.1, 12);
            assert_eq!(tick(&mut l, 19_999), []);
            assert_eq!(tick(&mut l, 20_000), [stop_hung("drive-in")]);
            assert_eq!(tick(&mut l, 20_500), []);
            assert_eq!(unit(&mut l, "drive-in", ActiveState::Deactivating, 21_000), []);
            assert_eq!(tick(&mut l, 24_000), [stop_hung("drive-in")]);

            // The end of the process closes its connection; if systemd gives up on a process that
            // can't be killed, its word is enough.
            let acts = if connection_ends {
                give_back(&mut l, "drive-in", 24_500)
            } else {
                unit(&mut l, "drive-in", ActiveState::Failed, 24_500)
            };
            assert_eq!(acts, [start("van-diesel")], "connection_ends: {connection_ends}");
        }
    }

    #[test]
    fn autostarted_dashboard_never_takes_the_screen_from_a_film_that_has_or_awaits_it() {
        let mut l = launcher_with_film_on_top();
        let acts = l.handle(Event::Ignition(Some(true)), Duration::from_secs(12));
        assert_eq!(acts, [Action::SaveMemory]);
        assert!(l.memory().queue.is_empty());
        assert_eq!(give_back(&mut l, "drive-in", 13_000), []);

        // While the film waits for another dashboard to stop, or for the same one.
        for running in ["light-foot", "van-diesel"] {
            let mut l = launcher_with_film();
            unit(&mut l, running, ActiveState::Active, 11_000);
            assert_eq!(ask(&mut l, "drive-in", 12_000), [stop(running)]);
            let acts = l.handle(Event::Ignition(Some(true)), Duration::from_secs(12));
            assert_eq!(acts, [Action::SaveMemory]);
            assert!(l.memory().queue.is_empty());
            assert_eq!(tick(&mut l, 12_500), []);
            assert_eq!(unit(&mut l, running, ActiveState::Inactive, 13_000), [yours("drive-in")]);
        }
    }

    #[test]
    fn hung_film_app_tapped_again_starts_once_when_its_old_process_is_gone() {
        for connection_ends in [true, false] {
            let mut l = launcher_with_film_on_top();
            tap(&mut l, VAN_DIESEL.0, VAN_DIESEL.1, 12);
            assert_eq!(tick(&mut l, 20_000), [stop_hung("drive-in")]);

            assert_eq!(tap(&mut l, DRIVE_IN.0, DRIVE_IN.1, 21), [Action::SaveMemory]);
            assert_eq!(tick(&mut l, 21_500), []);
            assert_eq!(tick(&mut l, 24_000), [stop_hung("drive-in")]);

            let acts = if connection_ends {
                give_back(&mut l, "drive-in", 24_500)
            } else {
                unit(&mut l, "drive-in", ActiveState::Failed, 24_500)
            };
            assert_eq!(acts, [start("drive-in"), Action::ShowWindow(id("drive-in"))]);
            assert_eq!(tick(&mut l, 25_000), []);

            // The dashboard that was tapped first still gets its turn.
            l.handle(Event::StartAccepted(id("drive-in")), Duration::from_secs(25));
            let acts = unit(&mut l, "drive-in", ActiveState::Active, 26_000);
            assert_eq!(acts, [start("van-diesel")]);
        }
    }

    #[test]
    fn stopping_or_crashing_film_app_frees_the_top_screen() {
        // "Stop" in App info.
        let mut l = launcher_with_film_on_top();
        open_info(&mut l, 12);
        let (x, y) = stop_btn_center(&info_rows(&l.page())[1]);
        assert_eq!(tap(&mut l, x, y, 12), [stop("drive-in")]);
        // A last request on its way out no longer counts.
        assert_eq!(ask(&mut l, "drive-in", 12_100), []);
        // A dashboard tapped meanwhile waits for the process; the stop's reason stays the user's.
        l.handle(Event::Visible(false), Duration::from_millis(12_200));
        let acts = tap(&mut l, VAN_DIESEL.0, VAN_DIESEL.1, 13);
        assert_eq!(acts, [lost("drive-in"), Action::SaveMemory]);
        assert_eq!(tick(&mut l, 15_500), []);
        assert_eq!(tick(&mut l, 16_000), [stop("drive-in")]);
        assert_eq!(unit(&mut l, "drive-in", ActiveState::Inactive, 17_000), [start("van-diesel")]);

        // A crash: the connection ends, and systemd starts the app again, without a film.
        let mut l = launcher_with_film_on_top();
        assert_eq!(give_back(&mut l, "drive-in", 12_000), []);
        unit(&mut l, "drive-in", ActiveState::Active, 13_000);
        assert!(tap(&mut l, VAN_DIESEL.0, VAN_DIESEL.1, 14).contains(&start("van-diesel")));
    }

    #[test]
    fn film_app_that_uses_too_much_memory_on_top_frees_the_screen() {
        let mut l = launcher_with_film_on_top();
        let too_big =
            UnitSnapshot { rss_bytes: Some(MEMORY_LIMIT_BYTES + 1), ..snap(ActiveState::Active) };
        let acts = l.handle(Event::Unit(id("drive-in"), too_big), Duration::from_secs(12));
        assert!(matches!(acts[..], [Action::StopWithReason { .. }]), "{acts:?}");
        unit(&mut l, "drive-in", ActiveState::Inactive, 13_000);
        assert!(tap(&mut l, VAN_DIESEL.0, VAN_DIESEL.1, 14).contains(&start("van-diesel")));
    }

    #[test]
    fn film_app_that_disconnects_while_waiting_never_gets_the_screen() {
        let mut l = launcher_with_film();
        unit(&mut l, "van-diesel", ActiveState::Active, 11_000);
        assert_eq!(ask(&mut l, "drive-in", 12_000), [stop("van-diesel")]);
        assert_eq!(give_back(&mut l, "drive-in", 12_500), []);
        assert_eq!(unit(&mut l, "van-diesel", ActiveState::Inactive, 13_000), []);
        assert!(tap(&mut l, VAN_DIESEL.0, VAN_DIESEL.1, 14).contains(&start("van-diesel")));
    }

    #[test]
    fn dashboard_tapped_while_the_film_still_waits_wins_without_waiting_for_an_answer() {
        let mut l = launcher_with_film();
        unit(&mut l, "light-foot", ActiveState::Active, 11_000);
        assert_eq!(ask(&mut l, "drive-in", 12_000), [stop("light-foot")]);
        let acts = tap(&mut l, VAN_DIESEL.0, VAN_DIESEL.1, 13);
        assert_eq!(acts, [lost("drive-in"), Action::SaveMemory]);
        assert_eq!(
            unit(&mut l, "light-foot", ActiveState::Inactive, 14_000),
            [start("van-diesel")]
        );
    }

    #[test]
    fn restarted_launcher_gives_the_screen_to_an_app_that_still_waits_once_it_knows_all_units() {
        let old = launcher_with_film_on_top();
        let memory = Memory {
            queue: vec![QueueItem { id: id("van-diesel"), reason: QueueReason::User }],
            ..old.memory().clone()
        };
        let mut l = Launcher::new(old.apps().to_vec(), old.settings().clone(), memory, true);

        // The app asks before the bus is there: nothing is known yet, and the film plays on.
        assert_eq!(ask(&mut l, "drive-in", 1_000), [Action::SaveMemory]);
        l.handle(Event::BusReady(true), Duration::from_secs(200));
        l.handle(Event::ReloadDone(true), Duration::from_secs(200));
        assert_eq!(unit(&mut l, "drive-in", ActiveState::Active, 201_000), []);
        assert_eq!(unit(&mut l, "van-diesel", ActiveState::Inactive, 201_000), []);
        // A dashboard that runs after all has to go first.
        assert_eq!(unit(&mut l, "light-foot", ActiveState::Active, 201_000), [stop("light-foot")]);
        assert_eq!(unit(&mut l, "light-foot", ActiveState::Inactive, 202_000), [yours("drive-in")]);

        unit(&mut l, "web", ActiveState::Inactive, 202_000);
        let acts = tap(&mut l, VAN_DIESEL.0, VAN_DIESEL.1, 203);
        assert_eq!(acts, [lost("drive-in"), Action::SaveMemory]);
        assert_eq!(give_back(&mut l, "drive-in", 203_500), [start("van-diesel")]);
    }

    /// A launcher that has just started, with what the last one left of `queue`.
    fn restarted(queue: &[&str]) -> Launcher {
        let old = launcher_with_film_on_top();
        let queue =
            queue.iter().map(|app| QueueItem { id: id(app), reason: QueueReason::User }).collect();
        let memory = Memory { queue, ..old.memory().clone() };
        let mut l = Launcher::new(old.apps().to_vec(), old.settings().clone(), memory, true);
        l.handle(Event::BusReady(true), Duration::from_secs(200));
        l.handle(Event::NodeState(7), Duration::from_secs(200));
        l.handle(Event::ReloadDone(true), Duration::from_secs(200));
        l.handle(Event::Visible(true), Duration::from_secs(200));
        l
    }

    fn still_held(l: &mut Launcher, app: &str, ms: u64) -> Vec<Action> {
        l.handle(Event::Top(id(app), TopRequest::Held), Duration::from_millis(ms))
    }

    #[test]
    fn film_on_top_keeps_the_screen_across_a_launcher_restart() {
        let mut l = restarted(&[]);
        // Before any unit is known.
        assert_eq!(still_held(&mut l, "drive-in", 201_000), []);
        for (app, state) in [
            ("drive-in", ActiveState::Active),
            ("van-diesel", ActiveState::Inactive),
            ("light-foot", ActiveState::Inactive),
            ("web", ActiveState::Inactive),
        ] {
            assert_eq!(unit(&mut l, app, state, 202_000), []);
        }
        let acts = l.handle(Event::Ignition(Some(true)), Duration::from_secs(203));
        assert_eq!(acts, [Action::SaveMemory]);
        assert!(l.memory().queue.is_empty());

        let acts = tap(&mut l, VAN_DIESEL.0, VAN_DIESEL.1, 204);
        assert_eq!(acts, [lost("drive-in"), Action::SaveMemory]);
        assert_eq!(give_back(&mut l, "drive-in", 204_500), [start("van-diesel")]);
    }

    #[test]
    fn dashboard_chosen_before_the_film_app_is_connected_again_wins() {
        // Already running, and known so before or after the app is back.
        for known_first in [true, false] {
            let mut l = restarted(&[]);
            let acts = if known_first {
                assert_eq!(unit(&mut l, "van-diesel", ActiveState::Active, 201_000), []);
                still_held(&mut l, "drive-in", 202_000)
            } else {
                assert_eq!(still_held(&mut l, "drive-in", 201_000), []);
                unit(&mut l, "van-diesel", ActiveState::Active, 202_000)
            };
            assert_eq!(acts, [lost("drive-in")], "known_first: {known_first}");
            assert_eq!(tick(&mut l, 203_000), []);
            assert_eq!(give_back(&mut l, "drive-in", 203_500), []);
        }

        // Still in the queue.
        let mut l = restarted(&["van-diesel"]);
        unit(&mut l, "van-diesel", ActiveState::Inactive, 201_000);
        assert_eq!(still_held(&mut l, "drive-in", 202_000), [lost("drive-in")]);
        assert_eq!(unit(&mut l, "light-foot", ActiveState::Inactive, 202_500), []);
        assert_eq!(give_back(&mut l, "drive-in", 203_000), [start("van-diesel")]);
    }

    #[test]
    fn film_app_connected_again_yields_to_another_one_that_got_the_screen_meanwhile() {
        let mut l = launcher_with_film_on_top();
        unit(&mut l, "web", ActiveState::Active, 12_000);
        give_back(&mut l, "drive-in", 12_000);
        assert_eq!(ask(&mut l, "web", 12_500), [yours("web")]);
        assert_eq!(still_held(&mut l, "drive-in", 13_000), [lost("drive-in")]);
        assert_eq!(give_back(&mut l, "drive-in", 13_500), []);
        // The other one has kept it, also if it says so once more.
        assert_eq!(still_held(&mut l, "web", 14_000), []);
        let acts = tap(&mut l, VAN_DIESEL.0, VAN_DIESEL.1, 15);
        assert_eq!(acts, [lost("web"), Action::SaveMemory]);
    }

    #[test]
    fn film_on_top_shows_a_running_tile_whose_tap_only_opens_the_window() {
        let mut l = launcher_with_film_on_top();
        assert_eq!(grid_tiles(&l.page())[0].badge, TileBadge::Running);
        let acts = tap(&mut l, DRIVE_IN.0, DRIVE_IN.1, 12);
        assert_eq!(acts, [Action::ShowWindow(id("drive-in"))]);
        // An app that has the screen and asks again is told so again, and keeps it.
        assert_eq!(ask(&mut l, "drive-in", 13_000), [yours("drive-in")]);
        assert_eq!(tick(&mut l, 20_000), []);
    }

    #[test]
    fn second_window_app_gets_the_screen_after_the_first_gave_it_back() {
        let mut l = launcher_with_film_on_top();
        unit(&mut l, "web", ActiveState::Active, 12_000);
        assert_eq!(ask(&mut l, "web", 12_000), [lost("drive-in")]);
        assert_eq!(give_back(&mut l, "drive-in", 12_500), [yours("web")]);
        // The same the other way round, with an app that doesn't answer.
        assert_eq!(ask(&mut l, "drive-in", 13_000), [lost("web")]);
        assert_eq!(tick(&mut l, 20_500), [Action::BringMapBack]); // For the first one's end.
        assert_eq!(tick(&mut l, 21_000), [stop_hung("web")]);
        assert_eq!(unit(&mut l, "web", ActiveState::Inactive, 22_000), [yours("drive-in")]);
    }

    #[test]
    fn second_window_app_that_asks_replaces_one_that_still_waits() {
        let mut l = launcher_with_film();
        unit(&mut l, "web", ActiveState::Active, 11_000);
        unit(&mut l, "van-diesel", ActiveState::Active, 11_000);
        assert_eq!(ask(&mut l, "drive-in", 12_000), [stop("van-diesel")]);
        assert_eq!(ask(&mut l, "web", 12_500), [lost("drive-in")]);
        // The answer of the first one doesn't end the wish of the second.
        assert_eq!(give_back(&mut l, "drive-in", 12_600), []);
        assert_eq!(unit(&mut l, "van-diesel", ActiveState::Inactive, 13_000), [yours("web")]);
    }

    #[test]
    fn only_window_apps_can_ask_for_the_top_screen() {
        let mut l = launcher_with_film();
        assert_eq!(ask(&mut l, "van-diesel", 11_000), []);
        assert_eq!(ask(&mut l, "unknown", 11_000), []);
        assert_eq!(still_held(&mut l, "unknown", 11_000), []);
        assert!(tap(&mut l, VAN_DIESEL.0, VAN_DIESEL.1, 12).contains(&start("van-diesel")));
    }

    #[test]
    fn film_waits_while_an_update_exchanges_an_app() {
        let mut l = launcher_with_film();
        unit(&mut l, "van-diesel", ActiveState::Active, 11_000);
        let poll = |active, phase| Event::UpdatePoll {
            active,
            status: Some(UpdateStatus {
                op: UpdateOp::App { id: id("van-diesel"), channel: Channel::Stable },
                phase,
                percent: None,
                message: String::new(),
            }),
        };
        l.handle(poll(true, UpdatePhase::Installing), Duration::from_secs(12));
        unit(&mut l, "van-diesel", ActiveState::Inactive, 12_000);
        assert_eq!(ask(&mut l, "drive-in", 12_500), []);

        // The worker has started the dashboard again: it is stopped like any other.
        l.handle(poll(false, UpdatePhase::Done), Duration::from_secs(14));
        unit(&mut l, "light-foot", ActiveState::Inactive, 15_000);
        assert_eq!(unit(&mut l, "van-diesel", ActiveState::Active, 15_000), [stop("van-diesel")]);
        assert_eq!(unit(&mut l, "van-diesel", ActiveState::Inactive, 16_000), [yours("drive-in")]);
    }
}
