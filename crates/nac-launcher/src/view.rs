//! Pure view-model projection from launcher state into a [`Page`] (`07-grid` or `08-app-info`).

use std::collections::{BTreeMap, BTreeSet};

use crate::launcher::QueueItem;
use crate::layout::{
    APP_INFO_LAYOUT, GRID_LAYOUT, HeaderTone, InfoRowView, Page, PageContent, Screen, StatusTone,
    SwitchView, TileBadge, TileView, ViewState,
};
use crate::manifest::{AppId, AppManifest};
use crate::settings::{AutostartTrigger, LauncherSettings};
use crate::units::{ActiveState, UnitSnapshot};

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
}

/// Returns whether `app`'s manifest permits autostart for `trigger`.
pub const fn app_allows(app: &AppManifest, trigger: AutostartTrigger) -> bool {
    match trigger {
        AutostartTrigger::Boot => app.on_boot,
        AutostartTrigger::Ignition => app.on_ignition,
    }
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

    let content = match screen {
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
            PageContent::Grid(tiles)
        }
        Screen::AppInfo => {
            let mut rows = Vec::with_capacity(input.apps.len());
            for (i, app) in input.apps.iter().enumerate() {
                let y =
                    APP_INFO_LAYOUT.origin_y + (i as i32) * APP_INFO_LAYOUT.row_height - scroll_px;
                let on_boot = switch_view(input, app, AutostartTrigger::Boot);
                let on_ignition = switch_view(input, app, AutostartTrigger::Ignition);
                rows.push(InfoRowView {
                    id: app.id.clone(),
                    name: app.name.clone(),
                    version: app.version.to_string(),
                    on_boot,
                    on_ignition,
                    y,
                });
            }
            PageContent::AppInfo(rows)
        }
    };

    Page {
        header_text,
        header_tone,
        content,
        scroll_px,
        scrollbar: screen.scrollbar_for(input.apps.len(), scroll_px),
    }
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
