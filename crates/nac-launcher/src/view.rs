//! Pure view-model projection from launcher state into a [`Page`] (`07-grid` or `08-app-info`).

use std::collections::{BTreeMap, BTreeSet};

use crate::launcher::QueueItem;
use crate::layout::{
    APP_INFO_LAYOUT, AppInfoPageView, FooterNotice, GRID_LAYOUT, HeaderTone, InfoRevertView,
    InfoRowAction, InfoRowStop, InfoRowTarget, InfoRowView, Page, PageContent, Screen, StatusTone,
    SwitchView, TileBadge, TileView, ViewState,
};
use crate::manifest::{AppId, AppManifest, AppVersion};
use crate::settings::{AutostartTrigger, LauncherSettings};
use crate::units::{ActiveState, UnitSnapshot};
use crate::update::manifest::{AppPackage, UpdateManifest};
use crate::update::status::{UpdateOp, UpdatePhase, UpdateStatus};

/// Update-related snapshot passed into [`build_page`] for the `"App info"` right-hand columns.
pub struct UpdateViewInput<'a> {
    pub launcher_version: AppVersion,
    pub backups: &'a BTreeMap<AppId, AppVersion>,
    pub bundled_ids: &'a BTreeSet<AppId>,
    pub manifest: Option<&'a UpdateManifest>,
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
    pub view: ViewState,
    pub updates: UpdateViewInput<'a>,
}

/// Returns whether `app`'s manifest permits autostart for `trigger`.
pub const fn app_allows(app: &AppManifest, trigger: AutostartTrigger) -> bool {
    match trigger {
        AutostartTrigger::Boot => app.on_boot,
        AutostartTrigger::Ignition => app.on_ignition,
    }
}

/// Returns the total number of rows shown on the `"App info"` page (Launcher + installed apps +
/// uninstalled bundled apps in `manifest`). Shared by both layout projection and scroll clamping.
pub fn app_info_row_count(apps: &[AppManifest], manifest: Option<&UpdateManifest>) -> usize {
    let uninstalled = manifest
        .map_or(0, |m| m.apps.iter().filter(|p| !apps.iter().any(|a| a.id == p.id)).count());
    1 + apps.len() + uninstalled
}

/// Builds the pure [`Page`] view model from `input`.
pub fn build_page(input: &PageInput<'_>) -> Page {
    let screen = input.view.screen();
    let scroll_px = input.view.scroll_px();
    let (header_text, header_tone) = if !input.firmware_ok {
        ("Unsupported firmware version".to_owned(), HeaderTone::Error)
    } else if input.safe_mode {
        ("Safe mode: autostart is off".to_owned(), HeaderTone::Warning)
    } else if input.store_failed {
        ("Storage full: settings won't be saved".to_owned(), HeaderTone::Warning)
    } else {
        let title = match screen {
            Screen::Grid => "Applications",
            Screen::AppInfo => "App info",
        };
        (title.to_owned(), HeaderTone::Normal)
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
        header_text,
        header_tone,
        content,
        scroll_px,
        scrollbar: screen.scrollbar_for(total_items, scroll_px),
    }
}

fn build_app_info(input: &PageInput<'_>, scroll_px: i32) -> AppInfoPageView {
    let upd = &input.updates;
    let checking_now = upd.busy && upd.status.as_ref().is_some_and(|s| s.op == UpdateOp::Check);
    let footer_notice = upd.status.and_then(|s| match s.phase {
        UpdatePhase::Error => Some(FooterNotice {
            text: if s.message.is_empty() {
                "Update failed.".to_owned()
            } else {
                s.message.clone()
            },
            is_error: true,
        }),
        UpdatePhase::Done if !s.message.is_empty() => {
            Some(FooterNotice { text: s.message.clone(), is_error: false })
        }
        _ if upd.busy && s.op == UpdateOp::Launcher => Some(FooterNotice {
            text: "The page will disappear for a moment.".to_owned(),
            is_error: false,
        }),
        _ => None,
    });

    let mut rows = Vec::with_capacity(1 + input.apps.len() + 4);
    let mut row_idx = 0i32;

    // Row 0: Launcher.
    let y0 = APP_INFO_LAYOUT.origin_y + row_idx * APP_INFO_LAYOUT.row_height - scroll_px;
    rows.push(launcher_info_row(upd, y0));
    row_idx += 1;

    // Installed apps.
    for app in input.apps {
        let y = APP_INFO_LAYOUT.origin_y + row_idx * APP_INFO_LAYOUT.row_height - scroll_px;
        rows.push(installed_app_info_row(input, app, y));
        row_idx += 1;
    }

    // Uninstalled bundled apps listed in the checked manifest.
    if let Some(manifest) = upd.manifest {
        for pkg in &manifest.apps {
            if !input.apps.iter().any(|a| a.id == pkg.id) {
                let y = APP_INFO_LAYOUT.origin_y + row_idx * APP_INFO_LAYOUT.row_height - scroll_px;
                rows.push(uninstalled_app_info_row(upd, pkg, y));
                row_idx += 1;
            }
        }
    }

    AppInfoPageView {
        check_label: if checking_now {
            "Checking\u{2026}".to_owned()
        } else {
            "Check for updates".to_owned()
        },
        check_enabled: !upd.busy,
        busy: upd.busy,
        footer_notice,
        rows,
    }
}

fn launcher_info_row(upd: &UpdateViewInput<'_>, y: i32) -> InfoRowView {
    let (action, action_enabled) = if let Some(prog) = active_progress(upd, &UpdateOp::Launcher) {
        (prog, false)
    } else if let Some(manifest) = upd.manifest {
        if manifest.launcher.version > upd.launcher_version {
            (InfoRowAction::UpdateTo(manifest.launcher.version.to_string()), !upd.busy)
        } else {
            (InfoRowAction::UpToDate, false)
        }
    } else {
        (InfoRowAction::Blank, false)
    };
    InfoRowView {
        target: InfoRowTarget::Launcher,
        name: "Launcher".to_owned(),
        version: upd.launcher_version.to_string(),
        stop: InfoRowStop::None,
        on_boot: None,
        on_ignition: None,
        action,
        action_enabled,
        revert: None,
        y,
    }
}

fn installed_app_info_row(input: &PageInput<'_>, app: &AppManifest, y: i32) -> InfoRowView {
    let upd = &input.updates;
    let on_boot = switch_view(input, app, AutostartTrigger::Boot);
    let on_ignition = switch_view(input, app, AutostartTrigger::Ignition);

    let updating_this_app = active_progress(upd, &UpdateOp::App(app.id.clone()))
        .or_else(|| active_progress(upd, &UpdateOp::Revert(app.id.clone())));
    let stop =
        if updating_this_app.is_some() { InfoRowStop::None } else { info_row_stop(input, &app.id) };

    let (action, action_enabled, revert) = if !upd.bundled_ids.contains(&app.id) {
        // Unmanaged (third-party) apps show their version and switches, leaving the update/revert
        // column blank.
        (InfoRowAction::Blank, false, None)
    } else if let Some(prog) = updating_this_app {
        (prog, false, None)
    } else {
        let (action, enabled) = if let Some(pkg) = upd.manifest.and_then(|m| m.app(&app.id)) {
            if pkg.version > app.version {
                if upd.launcher_version < pkg.min_launcher_version {
                    (InfoRowAction::NeedsLauncher(pkg.min_launcher_version.to_string()), false)
                } else {
                    (InfoRowAction::UpdateTo(pkg.version.to_string()), !upd.busy)
                }
            } else {
                (InfoRowAction::UpToDate, false)
            }
        } else {
            (InfoRowAction::Blank, false)
        };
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
        on_boot,
        on_ignition,
        action,
        action_enabled,
        revert,
        y,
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

fn uninstalled_app_info_row(upd: &UpdateViewInput<'_>, pkg: &AppPackage, y: i32) -> InfoRowView {
    let op_app = UpdateOp::App(pkg.id.clone());
    let (action, action_enabled) = if let Some(prog) = active_progress(upd, &op_app) {
        (prog, false)
    } else if upd.launcher_version < pkg.min_launcher_version {
        (InfoRowAction::NeedsLauncher(pkg.min_launcher_version.to_string()), false)
    } else {
        (InfoRowAction::Install, !upd.busy)
    };

    InfoRowView {
        target: InfoRowTarget::App(pkg.id.clone()),
        name: pkg.name.clone(),
        version: "\u{2013}".to_owned(),
        stop: InfoRowStop::None,
        on_boot: None,
        on_ignition: None,
        action,
        action_enabled,
        revert: None,
        y,
    }
}

fn active_progress(upd: &UpdateViewInput<'_>, op: &UpdateOp) -> Option<InfoRowAction> {
    if !upd.busy {
        return None;
    }
    let st = upd.status?;
    if &st.op != op || st.phase.is_terminal() {
        return None;
    }
    let label = match st.phase {
        UpdatePhase::Checking => "Checking",
        UpdatePhase::Downloading => "Downloading",
        UpdatePhase::Verifying => "Verifying",
        UpdatePhase::Installing => "Installing",
        UpdatePhase::Reverting => "Reverting",
        UpdatePhase::Done | UpdatePhase::Error => return None,
    };
    Some(InfoRowAction::Progress { label: label.to_owned(), percent: st.percent })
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

/// Computes `(badge, small_subtitle)` for an app tile on the icon grid (`07-grid`).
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
