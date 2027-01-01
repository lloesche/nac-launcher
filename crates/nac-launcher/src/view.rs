//! Pure view-model projection from launcher state into a [`Page`] (the icon grid or `"App info"`).

use std::collections::{BTreeMap, BTreeSet};

use crate::launcher::QueueItem;
use crate::layout::{
    APP_INFO_LAYOUT, AppInfoPageView, ChannelMenuView, FooterNotice, GRID_LAYOUT, HeaderTone,
    InfoRevertView, InfoRowAction, InfoRowStop, InfoRowTarget, InfoRowView, Page, PageContent,
    Screen, StatusTone, SwitchView, TileBadge, TileView, ViewState,
};
use crate::manifest::{AppId, AppManifest, AppVersion};
use crate::notice;
use crate::settings::{AutostartTrigger, LauncherSettings};
use crate::units::{ActiveState, UnitSnapshot};
use crate::update::channel::Channel;
use crate::update::manifest::{AppPackage, UpdateManifest};
use crate::update::status::{UpdateOp, UpdatePhase, UpdateStatus};

/// Update-related snapshot passed into [`build_page`] for the `"App info"` page.
pub struct UpdateViewInput<'a> {
    pub launcher_version: AppVersion,
    pub backups: &'a BTreeMap<AppId, AppVersion>,
    pub bundled_ids: &'a BTreeSet<AppId>,
    pub manifests: &'a BTreeMap<Channel, UpdateManifest>,
    pub status: Option<&'a UpdateStatus>,
    pub busy: bool,
}

/// Snapshot of launcher state needed to project the active [`Page`].
pub struct PageInput<'a> {
    pub apps: &'a [AppManifest],
    pub settings: &'a LauncherSettings,
    pub units: &'a BTreeMap<AppId, Option<UnitSnapshot>>,
    pub unit_errors: &'a BTreeSet<AppId>,
    pub results: &'a BTreeMap<AppId, String>,
    pub queue: &'a [QueueItem],
    pub firmware_ok: bool,
    pub safe_mode: bool,
    pub store_failed: bool,
    pub view: &'a ViewState,
    pub updates: UpdateViewInput<'a>,
}

/// Returns whether `app`'s manifest permits autostart for `trigger`.
pub const fn app_allows(app: &AppManifest, trigger: AutostartTrigger) -> bool {
    match trigger {
        AutostartTrigger::Boot => app.on_boot,
        AutostartTrigger::Ignition => app.on_ignition,
    }
}

/// The apps in the checked manifests that aren't installed, in the order of their rows. Each has one
/// row, whichever channels have it, so that no row moves when a channel is chosen.
fn uninstalled_apps<'a>(
    apps: &[AppManifest],
    manifests: &'a BTreeMap<Channel, UpdateManifest>,
) -> BTreeMap<&'a AppId, &'a AppPackage> {
    manifests
        .values()
        .flat_map(|manifest| &manifest.apps)
        .filter(|pkg| !apps.iter().any(|app| app.id == pkg.id))
        .map(|pkg| (&pkg.id, pkg))
        .collect()
}

/// Returns the total number of rows shown on the `"App info"` page (Launcher + installed apps +
/// uninstalled apps in `manifests`). Shared by both layout projection and scroll clamping.
pub fn app_info_row_count(
    apps: &[AppManifest],
    manifests: &BTreeMap<Channel, UpdateManifest>,
) -> usize {
    1 + apps.len() + uninstalled_apps(apps, manifests).len()
}

/// Builds the pure [`Page`] view model from `input`.
pub fn build_page(input: &PageInput<'_>) -> Page {
    let screen = input.view.screen();
    let scroll_px = input.view.scroll_px();
    // The grid has the whole header for a warning, `"App info"` only the place of the row count.
    let warning = if !input.firmware_ok {
        Some(("Unsupported firmware version", notice::FIRMWARE_NOT_SUPPORTED, HeaderTone::Error))
    } else if input.safe_mode {
        Some(("Safe mode: autostart is off", notice::SAFE_MODE, HeaderTone::Warning))
    } else if input.store_failed {
        Some(("Storage full: settings won't be saved", notice::STORAGE_FULL, HeaderTone::Warning))
    } else {
        None
    };
    let (header_text, header_tone) = match (screen, warning) {
        (Screen::Grid, None) => ("Applications", HeaderTone::Normal),
        (Screen::AppInfo, None) => ("App info", HeaderTone::Normal),
        (Screen::Grid, Some((long, _, tone))) => (long, tone),
        (Screen::AppInfo, Some((_, short, tone))) => (short, tone),
    };

    let (content, total_items) = match screen {
        Screen::Grid => {
            let mut tiles = Vec::with_capacity(input.apps.len());
            for (i, app) in input.apps.iter().enumerate() {
                let col = i % GRID_LAYOUT.columns;
                let row = i / GRID_LAYOUT.columns;
                let x = GRID_LAYOUT.origin_x + (col as i32) * GRID_LAYOUT.cell_width;
                let y = GRID_LAYOUT.origin_y + (row as i32) * GRID_LAYOUT.row_height - scroll_px;
                let (badge, status) = tile_state(input, app);
                tiles.push(TileView {
                    id: app.id.clone(),
                    name: app.name.clone(),
                    badge,
                    status,
                    x,
                    y,
                });
            }
            let total = tiles.len();
            (PageContent::Grid(tiles), total)
        }
        Screen::AppInfo => {
            let info = build_app_info(input, scroll_px);
            let total = info.rows.len();
            (PageContent::AppInfo(info), total)
        }
    };

    Page {
        header_text: header_text.to_owned(),
        header_tone,
        content,
        scroll_px,
        scrollbar: screen.scrollbar_for(total_items, scroll_px),
    }
}

fn build_app_info(input: &PageInput<'_>, scroll_px: i32) -> AppInfoPageView {
    let upd = &input.updates;
    let checking_now = upd.busy && upd.status.as_ref().is_some_and(|s| s.op == UpdateOp::Check);
    let uninstalled = uninstalled_apps(input.apps, upd.manifests);
    let mut rows: Vec<InfoRowView> = std::iter::once(launcher_info_row(input))
        .chain(input.apps.iter().map(|app| installed_app_info_row(input, app)))
        .chain(uninstalled.values().map(|pkg| uninstalled_app_info_row(input, pkg)))
        .collect();
    for (row, top) in rows.iter_mut().zip((0..).step_by(APP_INFO_LAYOUT.row_height as usize)) {
        row.y = APP_INFO_LAYOUT.origin_y + top - scroll_px;
    }

    // After a check without a failure, a channel without a manifest has no build yet. That is only
    // worth a notice if a row could be updated from it.
    let updatable = |row: &&InfoRowView| match &row.target {
        InfoRowTarget::Launcher => true,
        InfoRowTarget::App(id) => upd.bundled_ids.contains(id) || uninstalled.contains_key(id),
    };
    let empty_channel = rows
        .iter()
        .filter(updatable)
        .map(|row| row.channel)
        .find(|channel| !upd.manifests.contains_key(channel));
    let footer_notice = upd.status.and_then(|s| match s.phase {
        UpdatePhase::Error => Some(FooterNotice {
            text: if s.message.is_empty() {
                notice::UPDATE_FAILED.to_owned()
            } else {
                s.message.clone()
            },
            is_error: true,
        }),
        UpdatePhase::Done if s.op == UpdateOp::Check => empty_channel
            .map(|channel| FooterNotice { text: notice::no_build_yet(channel), is_error: false }),
        UpdatePhase::Done if !s.message.is_empty() => {
            Some(FooterNotice { text: s.message.clone(), is_error: false })
        }
        _ if upd.busy && matches!(s.op, UpdateOp::Launcher(_)) => {
            Some(FooterNotice { text: notice::LAUNCHER_WILL_RESTART.to_owned(), is_error: false })
        }
        _ => None,
    });

    let channel_menu = input.view.channel_menu().and_then(|target| {
        let row = rows.iter().find(|row| &row.target == target && row.channel_enabled())?;
        Some(ChannelMenuView { target: target.clone(), current: row.channel, row_y: row.y })
    });

    AppInfoPageView {
        check_label: if checking_now {
            "Checking\u{2026}".to_owned()
        } else {
            "Check for updates".to_owned()
        },
        check_enabled: !upd.busy,
        footer_notice,
        rows,
        channel_menu,
    }
}

/// The status cell of an installed version: `offered` is the one of the row's channel, `None` if
/// that isn't known. Any other version is an update, also an older one: that is the way back from
/// development to stable.
fn update_action(
    upd: &UpdateViewInput<'_>,
    installed: AppVersion,
    offered: Option<AppVersion>,
) -> (InfoRowAction, bool) {
    match offered {
        None => (InfoRowAction::Blank, false),
        Some(version) if version == installed => (InfoRowAction::UpToDate, false),
        Some(version) => (InfoRowAction::Update(version.to_string()), !upd.busy),
    }
}

fn launcher_info_row(input: &PageInput<'_>) -> InfoRowView {
    let upd = &input.updates;
    let channel = input.settings.launcher_channel;
    let progress = active_progress(upd, "Updating", |op| matches!(op, UpdateOp::Launcher(_)));
    let (action, action_enabled) = progress.map_or_else(
        || {
            let offered = upd.manifests.get(&channel).map(|m| m.launcher.version);
            update_action(upd, upd.launcher_version, offered)
        },
        |progress| (progress, false),
    );
    InfoRowView {
        target: InfoRowTarget::Launcher,
        name: "Launcher".to_owned(),
        version: upd.launcher_version.to_string(),
        stop: InfoRowStop::None,
        on_boot: None,
        on_ignition: None,
        action,
        action_enabled,
        channel,
        revert: None,
        y: 0,
    }
}

fn installed_app_info_row(input: &PageInput<'_>, app: &AppManifest) -> InfoRowView {
    let upd = &input.updates;
    let channel = input.settings.app_channel(&app.id);
    let progress = active_progress(upd, "Updating", |op| op.is_for_app(&app.id));
    let stop = if progress.is_some() { InfoRowStop::None } else { info_row_stop(input, &app.id) };

    let (action, action_enabled, revert) = if !upd.bundled_ids.contains(&app.id) {
        // An app of somebody else: nothing here updates it.
        (InfoRowAction::Blank, false, None)
    } else if let Some(progress) = progress {
        (progress, false, None)
    } else {
        let offered = upd.manifests.get(&channel).and_then(|m| m.app(&app.id)).map(|p| p.version);
        let (action, enabled) = update_action(upd, app.version, offered);
        let revert = upd
            .backups
            .get(&app.id)
            .map(|bak| InfoRevertView { version: bak.to_string(), enabled: !upd.busy });
        (action, enabled, revert)
    };

    InfoRowView {
        target: InfoRowTarget::App(app.id.clone()),
        name: app.name.clone(),
        version: app.version.to_string(),
        stop,
        on_boot: switch_view(input, app, AutostartTrigger::Boot),
        on_ignition: switch_view(input, app, AutostartTrigger::Ignition),
        action,
        action_enabled,
        channel,
        revert,
        y: 0,
    }
}

fn info_row_stop(input: &PageInput<'_>, id: &AppId) -> InfoRowStop {
    if let Some(snap) = input.units.get(id).and_then(Option::as_ref) {
        if snap.is_stopping() {
            return InfoRowStop::Stopping;
        }
        if snap.is_starting_or_running() {
            return InfoRowStop::Stop;
        }
    }
    if input.queue.iter().any(|item| &item.id == id) {
        InfoRowStop::Stop
    } else {
        InfoRowStop::None
    }
}

fn uninstalled_app_info_row(input: &PageInput<'_>, pkg: &AppPackage) -> InfoRowView {
    let upd = &input.updates;
    let channel = input.settings.app_channel(&pkg.id);
    let progress = active_progress(upd, "Installing", |op| op.is_for_app(&pkg.id));
    let (action, action_enabled) = if let Some(progress) = progress {
        (progress, false)
    } else if upd.manifests.get(&channel).is_some_and(|m| m.app(&pkg.id).is_some()) {
        (InfoRowAction::Install, !upd.busy)
    } else {
        (InfoRowAction::Blank, false)
    };

    InfoRowView {
        target: InfoRowTarget::App(pkg.id.clone()),
        name: pkg.name.clone(),
        version: "-".to_owned(),
        stop: InfoRowStop::None,
        on_boot: None,
        on_ignition: None,
        action,
        action_enabled,
        channel,
        revert: None,
        y: 0,
    }
}

/// The progress of the operation that runs now, if it `is_for_row`. `label` is what the row calls
/// the way from the download to the installed version.
fn active_progress(
    upd: &UpdateViewInput<'_>,
    label: &'static str,
    is_for_row: impl Fn(&UpdateOp) -> bool,
) -> Option<InfoRowAction> {
    let status = upd.status.filter(|s| upd.busy && is_for_row(&s.op))?;
    let label = match status.phase {
        UpdatePhase::Checking
        | UpdatePhase::Downloading
        | UpdatePhase::Verifying
        | UpdatePhase::Installing => label,
        UpdatePhase::Reverting => "Reverting",
        UpdatePhase::Done | UpdatePhase::Error => return None,
    };
    Some(InfoRowAction::Progress { label, percent: status.percent })
}

fn switch_view(
    input: &PageInput<'_>,
    app: &AppManifest,
    trigger: AutostartTrigger,
) -> Option<SwitchView> {
    if !app_allows(app, trigger) {
        return None;
    }
    let enabled = input.settings.get(&app.id, trigger);
    Some(if input.safe_mode {
        SwitchView::Disabled { enabled }
    } else {
        SwitchView::Active { enabled }
    })
}

/// Computes `(badge, small_subtitle)` for an app tile on the icon grid.
///
/// Running is shown visually on the icon (mint dot + mint bar) without text. For `Inactive`,
/// only a result starting with `"Stopped:"` is shown as a warning; a task that completed cleanly
/// (e.g. `"Stop and Start is off"`) shows no badge and no subtitle.
fn tile_state(
    input: &PageInput<'_>,
    app: &AppManifest,
) -> (TileBadge, Option<(String, StatusTone)>) {
    let queued = input.queue.iter().any(|item| item.id == app.id);
    let Some(snap) = input.units.get(&app.id).and_then(Option::as_ref) else {
        if input.unit_errors.contains(&app.id) {
            return (
                TileBadge::Alert(StatusTone::Warning),
                Some(("Couldn't prepare app".to_owned(), StatusTone::Warning)),
            );
        }
        return if queued {
            (TileBadge::Pending, Some(("Starting…".to_owned(), StatusTone::Pending)))
        } else {
            (TileBadge::None, None)
        };
    };
    match snap.active_state {
        ActiveState::Active => (TileBadge::Running, None),
        ActiveState::Activating => {
            (TileBadge::Pending, Some(("Starting…".to_owned(), StatusTone::Pending)))
        }
        ActiveState::Deactivating => {
            (TileBadge::Pending, Some(("Stopping…".to_owned(), StatusTone::Pending)))
        }
        ActiveState::Inactive if snap.has_job || queued => {
            (TileBadge::Pending, Some(("Starting…".to_owned(), StatusTone::Pending)))
        }
        ActiveState::Failed => {
            let msg = if input.unit_errors.contains(&app.id) {
                ("Couldn't prepare app".to_owned(), StatusTone::Warning)
            } else if let Some(result_text) = input.results.get(&app.id) {
                (result_text.clone(), StatusTone::Warning)
            } else if snap.result == "start-limit" {
                ("Stopped: crashed too often".to_owned(), StatusTone::Warning)
            } else {
                ("Crashed".to_owned(), StatusTone::Error)
            };
            (TileBadge::Alert(msg.1), Some(msg))
        }
        ActiveState::Inactive | ActiveState::Unknown => {
            if input.unit_errors.contains(&app.id) {
                (
                    TileBadge::Alert(StatusTone::Warning),
                    Some(("Couldn't prepare app".to_owned(), StatusTone::Warning)),
                )
            } else if let Some(result_text) = input.results.get(&app.id)
                && result_text.starts_with("Stopped:")
            {
                (
                    TileBadge::Alert(StatusTone::Warning),
                    Some((result_text.clone(), StatusTone::Warning)),
                )
            } else {
                (TileBadge::None, None)
            }
        }
    }
}
