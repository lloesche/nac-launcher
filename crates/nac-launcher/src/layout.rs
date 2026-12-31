//! Data-driven layout, navigation state, and view model for the launcher's two pages (`800×425`).
//!
//! Coordinates, palette colours, typography, hit-target rectangles, and scroll metrics follow
//! `07-grid` and `08-app-info` and live here in one place:
//! - [`Screen::Grid`] (`07-grid`): 45 px header, 3-column × 2-row icon grid (`[10+260c, 45+160r,
//!   260, 160]`), 84 px icons with running/pending/alert badges, and bottom-right `"App info"`
//!   target (`[610, 365, 190, 60]`).
//! - [`Screen::AppInfo`] (`08-app-info`): 60 px header, 3 visible 102 px rows (`y = 60 + 102r`)
//!   with name, version, `"On boot"` (`x = 238`) and `"On ignition"` (`x = 383`) switches (only
//!   when allowed by `app.toml`), and reserved right-hand columns (`x = 543..774`) for future
//!   update and revert controls.
//!
//! Both pages keep `[0, 365, 80, 60]` free for the unit's native back arrow.

use crate::manifest::AppId;
use crate::settings::AutostartTrigger;

/// Palette in sRGB hex (`0xRRGGBB`), matching `07-grid` and `08-app-info`.
pub mod palette {
    pub const BACKGROUND: u32 = 0x10_18_27;
    pub const HEADER_BG: u32 = 0x19_2b_42;
    pub const PRIMARY: u32 = 0xf4_fa_ff;
    pub const SECONDARY: u32 = 0xad_c4_db;
    pub const RULE: u32 = 0x38_53_6e;
    pub const SEPARATOR: u32 = 0x50_62_79;
    pub const BLUE: u32 = 0x69_dc_ff;
    pub const MINT: u32 = 0x72_ef_bd;
    pub const AMBER: u32 = 0xff_b4_6f;
    pub const RED: u32 = 0xff_61_5c;
    pub const MUTED_LINE: u32 = 0x63_74_8a;
    pub const MUTED_LABEL: u32 = 0x82_93_a8;
    pub const STOP_BG: u32 = 0x19_36_50;
}

/// Shared canvas, footer, and scrollbar geometry (`800×425`).
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub width: i32,
    pub height: i32,
    pub list_bottom: i32,
    pub drag_threshold_px: i32,
    pub header_title_x: i32,
    pub header_title_font_size: f32,
    pub header_title_max_width: i32,
    pub footer_rule_x: i32,
    pub footer_rule_width: i32,
    pub app_info_start_x: i32,
    pub app_info_divider_y: i32,
    pub app_info_divider_height: i32,
    pub app_info_icon_cx: f32,
    pub app_info_icon_cy: f32,
    pub app_info_icon_radius: f32,
    pub app_info_text_center_x: i32,
    pub app_info_baseline: i32,
    pub app_info_font_size: f32,
    pub scroll_track_x: i32,
    pub scroll_track_width: i32,
    pub scroll_radius: f32,
    pub page_count_center_x: i32,
    pub page_count_baseline: i32,
    pub page_count_font_size: f32,
}

/// Geometry constants for the 3-column × 2-row applications grid (`07-grid`).
#[derive(Clone, Copy, Debug)]
pub struct GridLayout {
    pub header_height: i32,
    pub header_title_baseline: f32,
    pub columns: usize,
    pub visible_rows: usize,
    pub origin_x: i32,
    pub origin_y: i32,
    pub cell_width: i32,
    pub row_height: i32,
    pub icon_size: i32,
    pub icon_center_y_offset: i32,
    pub icon_radius: f32,
    pub badge_dx: i32,
    pub badge_y_offset: i32,
    pub badge_radius: f32,
    pub badge_surround_pad: f32,
    pub running_bar_width: i32,
    pub running_bar_height: i32,
    pub running_bar_y_offset: i32,
    pub running_bar_radius: f32,
    pub name_font_size: f32,
    pub name_max_width: i32,
    pub name_baseline_offset: i32,
    pub status_font_size: f32,
    pub status_baseline_offset: i32,
    pub scroll_track_y: i32,
    pub scroll_track_height: i32,
}

/// Geometry constants for the `"App info"` list page (`08-app-info`).
#[derive(Clone, Copy, Debug)]
pub struct AppInfoLayout {
    pub header_height: i32,
    pub header_title_baseline: f32,
    pub visible_rows: usize,
    pub origin_y: i32,
    pub row_height: i32,
    pub text_x: i32,
    pub name_baseline_offset: i32,
    pub version_baseline_offset: i32,
    pub text_max_width: i32,
    pub version_max_width: i32,
    pub name_font_size: f32,
    pub version_font_size: f32,
    pub stop_x: i32,
    pub stop_top_offset: i32,
    pub stop_width: i32,
    pub stop_height: i32,
    pub stop_radius: f32,
    pub stop_icon_x: i32,
    pub stop_icon_y_offset: i32,
    pub stop_icon_size: i32,
    pub stop_icon_radius: f32,
    pub stop_label_center_x: i32,
    pub stop_label_baseline_offset: i32,
    pub stop_label_font_size: f32,
    pub stopping_center_x: i32,
    pub stopping_baseline_offset: i32,
    pub stopping_font_size: f32,
    pub boot_switch_x: i32,
    pub ignition_switch_x: i32,
    pub switch_top_offset: i32,
    pub switch_half_width: i32,
    pub switch_height: i32,
    pub switch_label_baseline_offset: i32,
    pub switch_underline_y_offset: i32,
    pub switch_active_height: i32,
    pub switch_inactive_height: i32,
    pub switch_label_font_size: f32,
    pub column_header_font_size: f32,
    pub column_header_baseline: f32,
    pub action_divider_x: i32,
    pub action_divider_y_offset: i32,
    pub action_divider_height: i32,
    pub check_btn_x: i32,
    pub check_divider_y: i32,
    pub check_divider_height: i32,
    pub check_icon_cx: f32,
    pub check_icon_cy: f32,
    pub check_text_center_x: i32,
    pub check_text_baseline: f32,
    pub check_text_font_size: f32,
    pub action_x: i32,
    pub action_width: i32,
    pub action_top_offset: i32,
    pub action_height: i32,
    pub action_radius: f32,
    pub action_center_x: i32,
    pub revert_x: i32,
    pub revert_width: i32,
    pub revert_top_offset: i32,
    pub revert_height: i32,
    pub revert_center_x: i32,
    pub revert_icon_y_offset: i32,
    pub revert_version_baseline_offset: i32,
    pub progress_x: i32,
    pub progress_width: i32,
    pub progress_label_baseline_offset: i32,
    pub progress_pct_x: i32,
    pub progress_bar_y_offset: i32,
    pub progress_bar_height: i32,
    pub progress_bar_radius: f32,
    pub separator_x: i32,
    pub separator_width: i32,
    pub separator_max_y: i32,
    pub scroll_track_y: i32,
    pub scroll_track_height: i32,
    pub footer_baseline: i32,
}

/// Geometry constants for the centered empty-state graphic and label.
#[derive(Clone, Copy, Debug)]
pub struct EmptyStateLayout {
    pub grid_origin_x: f32,
    pub grid_origin_y: f32,
    pub square_size: f32,
    pub square_pitch: f32,
    pub square_radius: f32,
    pub label_center_x: f32,
    pub label_baseline: f32,
    pub label_font_size: f32,
}

/// Shared `800×425` page chrome matching `07-grid` and `08-app-info`.
pub const LAYOUT: Layout = Layout {
    width: nac_app::runtime::handover::WINDOW_WIDTH,
    height: nac_app::runtime::handover::WINDOW_HEIGHT,
    list_bottom: 365,
    drag_threshold_px: 8,
    header_title_x: 24,
    header_title_font_size: 24.0,
    header_title_max_width: 752,
    footer_rule_x: 16,
    footer_rule_width: 760,
    app_info_start_x: 610,
    app_info_divider_y: 376,
    app_info_divider_height: 38,
    app_info_icon_cx: 650.0,
    app_info_icon_cy: 396.0,
    app_info_icon_radius: 12.0,
    app_info_text_center_x: 721,
    app_info_baseline: 403,
    app_info_font_size: 22.0,
    scroll_track_x: 789,
    scroll_track_width: 5,
    scroll_radius: 2.5,
    page_count_center_x: 400,
    page_count_baseline: 403,
    page_count_font_size: 21.0,
};

/// 3-column × 2-visible-row applications grid (`07-grid`): `[10+260c, 45+160r, 260, 160]`.
pub const GRID_LAYOUT: GridLayout = GridLayout {
    header_height: 45,
    header_title_baseline: 30.5,
    columns: 3,
    visible_rows: 2,
    origin_x: 10,
    origin_y: 45,
    cell_width: 260,
    row_height: 160,
    icon_size: 84,
    icon_center_y_offset: 53,
    icon_radius: 14.0,
    badge_dx: 43,
    badge_y_offset: 23,
    badge_radius: 10.0,
    badge_surround_pad: 4.0,
    running_bar_width: 50,
    running_bar_height: 5,
    running_bar_y_offset: 135,
    running_bar_radius: 2.5,
    name_font_size: 24.0,
    name_max_width: 248,
    name_baseline_offset: 117,
    status_font_size: 18.0,
    status_baseline_offset: 143,
    scroll_track_y: 50,
    scroll_track_height: 310,
};

/// `"App info"` list geometry (`08-app-info`), leaving `x=543..774` open for Update and Revert.
pub const APP_INFO_LAYOUT: AppInfoLayout = AppInfoLayout {
    header_height: 60,
    header_title_baseline: 38.0,
    visible_rows: 3,
    origin_y: 60,
    row_height: 102,
    text_x: 20,
    name_baseline_offset: 27,
    version_baseline_offset: 73,
    text_max_width: 204,
    version_max_width: 74,
    name_font_size: 22.0,
    version_font_size: 20.0,
    stop_x: 100,
    stop_top_offset: 36,
    stop_width: 110,
    stop_height: 60,
    stop_radius: 7.0,
    stop_icon_x: 117,
    stop_icon_y_offset: 59,
    stop_icon_size: 14,
    stop_icon_radius: 2.0,
    stop_label_center_x: 165,
    stop_label_baseline_offset: 73,
    stop_label_font_size: 22.0,
    stopping_center_x: 155,
    stopping_baseline_offset: 73,
    stopping_font_size: 20.0,
    boot_switch_x: 238,
    ignition_switch_x: 383,
    switch_top_offset: 15,
    switch_half_width: 64,
    switch_height: 72,
    switch_label_baseline_offset: 54,
    switch_underline_y_offset: 65,
    switch_active_height: 8,
    switch_inactive_height: 2,
    switch_label_font_size: 20.0,
    column_header_font_size: 21.0,
    column_header_baseline: 38.0,
    action_divider_x: 528,
    action_divider_y_offset: 22,
    action_divider_height: 58,
    check_btn_x: 531,
    check_divider_y: 11,
    check_divider_height: 38,
    check_icon_cx: 562.0,
    check_icon_cy: 30.0,
    check_text_center_x: 678,
    check_text_baseline: 38.0,
    check_text_font_size: 22.0,
    action_x: 543,
    action_width: 129,
    action_top_offset: 15,
    action_height: 72,
    action_radius: 8.0,
    action_center_x: 608,
    revert_x: 678,
    revert_width: 96,
    revert_top_offset: 15,
    revert_height: 72,
    revert_center_x: 725,
    revert_icon_y_offset: 42,
    revert_version_baseline_offset: 74,
    progress_x: 548,
    progress_width: 216,
    progress_label_baseline_offset: 44,
    progress_pct_x: 764,
    progress_bar_y_offset: 61,
    progress_bar_height: 6,
    progress_bar_radius: 3.0,
    separator_x: 16,
    separator_width: 760,
    separator_max_y: 364,
    scroll_track_y: 65,
    scroll_track_height: 296,
    footer_baseline: 404,
};

/// Centered 2×2 empty-state graphic and `"No apps installed"` caption.
pub const EMPTY_STATE_LAYOUT: EmptyStateLayout = EmptyStateLayout {
    grid_origin_x: 369.0,
    grid_origin_y: 141.0,
    square_size: 26.0,
    square_pitch: 36.0,
    square_radius: 5.0,
    label_center_x: 400.0,
    label_baseline: 248.0,
    label_font_size: 28.0,
};

/// Row/column, header, and scroll metrics for a [`Screen`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScreenMetrics {
    pub header_height: i32,
    pub columns: usize,
    pub visible_rows: usize,
    pub row_height: i32,
    pub scroll_track_y: i32,
    pub scroll_track_height: i32,
}

/// Which page the launcher is currently displaying.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Screen {
    #[default]
    Grid,
    AppInfo,
}

impl Screen {
    /// Returns the geometry and scroll metrics for this screen.
    pub const fn metrics(self) -> ScreenMetrics {
        match self {
            Self::Grid => ScreenMetrics {
                header_height: GRID_LAYOUT.header_height,
                columns: GRID_LAYOUT.columns,
                visible_rows: GRID_LAYOUT.visible_rows,
                row_height: GRID_LAYOUT.row_height,
                scroll_track_y: GRID_LAYOUT.scroll_track_y,
                scroll_track_height: GRID_LAYOUT.scroll_track_height,
            },
            Self::AppInfo => ScreenMetrics {
                header_height: APP_INFO_LAYOUT.header_height,
                columns: 1,
                visible_rows: APP_INFO_LAYOUT.visible_rows,
                row_height: APP_INFO_LAYOUT.row_height,
                scroll_track_y: APP_INFO_LAYOUT.scroll_track_y,
                scroll_track_height: APP_INFO_LAYOUT.scroll_track_height,
            },
        }
    }

    /// Computes maximum scroll offset in pixels for `app_count` apps.
    pub fn max_scroll(self, app_count: usize) -> i32 {
        let m = self.metrics();
        let rows = app_count.div_ceil(m.columns);
        if rows <= m.visible_rows {
            return 0;
        }
        ((rows - m.visible_rows) as i32).saturating_mul(m.row_height)
    }

    /// Builds scrollbar geometry when this screen has more rows than fit in the viewport.
    pub fn scrollbar_for(self, app_count: usize, scroll_px: i32) -> Option<ScrollbarView> {
        let m = self.metrics();
        let rows = app_count.div_ceil(m.columns);
        if rows <= m.visible_rows {
            return None;
        }
        let max_scroll = self.max_scroll(app_count);
        let clamped = scroll_px.clamp(0, max_scroll);
        let track_h = m.scroll_track_height as f32;
        let thumb_h =
            ((track_h * (m.visible_rows as f32)) / (rows as f32)).round().max(16.0) as i32;
        let free = (m.scroll_track_height - thumb_h).max(0) as f32;
        let frac = if max_scroll > 0 { clamped as f32 / max_scroll as f32 } else { 0.0 };
        let thumb_y = m.scroll_track_y + (frac * free).round() as i32;

        let first_row = (clamped / m.row_height) as usize;
        let first_visible = (first_row * m.columns + 1).min(app_count);
        let last_visible = ((first_row + m.visible_rows) * m.columns).min(app_count);
        Some(ScrollbarView {
            track_y: m.scroll_track_y,
            track_height: m.scroll_track_height,
            thumb_y,
            thumb_height: thumb_h,
            first_visible,
            last_visible,
            total: app_count,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Gesture {
    start_x: i32,
    start_y: i32,
    start_scroll: i32,
    dragging: bool,
}

/// Active page, scroll offset, and touch-gesture tracking for the launcher UI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ViewState {
    screen: Screen,
    scroll_px: i32,
    gesture: Option<Gesture>,
}

impl ViewState {
    pub const fn screen(&self) -> Screen {
        self.screen
    }

    pub const fn scroll_px(&self) -> i32 {
        self.scroll_px
    }

    /// Resets back to the top of the icon grid and drops any active gesture.
    pub fn reset_to_grid(&mut self) {
        self.gesture = None;
        self.screen = Screen::Grid;
        self.scroll_px = 0;
    }

    /// Toggles between [`Screen::Grid`] and [`Screen::AppInfo`] at scroll position 0.
    pub fn toggle_app_info(&mut self) {
        self.gesture = None;
        self.screen = match self.screen {
            Screen::Grid => Screen::AppInfo,
            Screen::AppInfo => Screen::Grid,
        };
        self.scroll_px = 0;
    }

    /// Begins a touch gesture if `(x, y)` is in an interactive region (scrollable body,
    /// `"Check for updates"` header target on `AppInfo`, or bottom-right `"App info"` target;
    /// never the reserved bottom-left back-arrow corner or non-interactive footer middle).
    pub fn touch_down(&mut self, x: i32, y: i32) {
        let list_top = self.screen.metrics().header_height;
        let in_body = (list_top..LAYOUT.list_bottom).contains(&y);
        let in_app_info =
            (LAYOUT.list_bottom..LAYOUT.height).contains(&y) && x >= LAYOUT.app_info_start_x;
        let in_check_updates = self.screen == Screen::AppInfo
            && (0..APP_INFO_LAYOUT.header_height).contains(&y)
            && x >= APP_INFO_LAYOUT.check_btn_x;
        if (0..LAYOUT.width).contains(&x) && (in_body || in_app_info || in_check_updates) {
            self.gesture = Some(Gesture {
                start_x: x,
                start_y: y,
                start_scroll: self.scroll_px,
                dragging: false,
            });
        }
    }

    /// Updates an active touch gesture, scrolling the body once drag exceeds the threshold.
    pub fn touch_move(&mut self, x: i32, y: i32, app_count: usize) {
        let list_top = self.screen.metrics().header_height;
        if let Some(ref mut g) = self.gesture {
            let dx = (x - g.start_x).abs();
            let dy = (y - g.start_y).abs();
            if !g.dragging && dx.max(dy) >= LAYOUT.drag_threshold_px {
                g.dragging = true;
            }
            if g.dragging && (list_top..LAYOUT.list_bottom).contains(&g.start_y) {
                let max_scroll = self.screen.max_scroll(app_count);
                self.scroll_px = (g.start_scroll + (g.start_y - y)).clamp(0, max_scroll);
            }
        }
    }

    /// Completes a touch gesture. A tap counts where the finger went down, not where it lifts.
    pub fn touch_up(&mut self, app_count: usize) -> Option<(i32, i32)> {
        let list_top = self.screen.metrics().header_height;
        let g = self.gesture.take()?;
        if g.dragging {
            if (list_top..LAYOUT.list_bottom).contains(&g.start_y) {
                self.snap_scroll(app_count);
            }
            return None;
        }
        Some((g.start_x, g.start_y))
    }

    /// Cancels any active gesture, snapping scroll if a body drag was in progress.
    pub fn touch_cancel(&mut self, app_count: usize) {
        let list_top = self.screen.metrics().header_height;
        if let Some(g) = self.gesture.take()
            && g.dragging
            && (list_top..LAYOUT.list_bottom).contains(&g.start_y)
        {
            self.snap_scroll(app_count);
        }
    }

    fn snap_scroll(&mut self, app_count: usize) {
        let max_scroll = self.screen.max_scroll(app_count);
        let row_h = self.screen.metrics().row_height;
        let snapped = ((self.scroll_px + row_h / 2) / row_h) * row_h;
        self.scroll_px = snapped.clamp(0, max_scroll);
    }
}

/// Colour tone of the header title / warning message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeaderTone {
    Normal,
    Warning,
    Error,
}

impl HeaderTone {
    pub const fn color(self) -> u32 {
        match self {
            Self::Normal => palette::BLUE,
            Self::Warning => palette::AMBER,
            Self::Error => palette::RED,
        }
    }
}

/// Colour tone of a tile's small status/error subtitle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusTone {
    Pending,
    Warning,
    Error,
}

impl StatusTone {
    pub const fn color(self) -> u32 {
        match self {
            Self::Pending => palette::BLUE,
            Self::Warning => palette::AMBER,
            Self::Error => palette::RED,
        }
    }
}

/// Badge painted on the upper-right corner of an app tile icon (`07-grid`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TileBadge {
    /// Idle app: no badge.
    None,
    /// Running app: mint dot on icon + 50×5 mint underline under the name.
    Running,
    /// Starting or stopping: blue clock badge.
    Pending,
    /// Error or warning: amber/red exclamation badge.
    Alert(StatusTone),
}

/// Visual state of an autostart OFF/ON switch (`08-app-info`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchView {
    /// Interactive switch with saved choice (`true` = ON, `false` = OFF).
    Active { enabled: bool },
    /// Safe mode: retains saved rule position in muted colours and ignores taps.
    Disabled { enabled: bool },
}

/// One app tile on the icon grid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TileView {
    pub id: AppId,
    pub name: String,
    pub badge: TileBadge,
    /// Small subtitle below the name, present only for `"Starting…"`, `"Stopping…"`, or errors.
    pub status: Option<(String, StatusTone)>,
    /// Left x coordinate of this tile's cell.
    pub x: i32,
    /// Top y coordinate of this tile's cell (after scroll).
    pub y: i32,
}

/// Target represented by one row on the `"App info"` page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InfoRowTarget {
    Launcher,
    App(AppId),
}

/// Right-hand primary action or progress cell on an `"App info"` row (`08-app-info`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InfoRowAction {
    /// Blank before checking, or for third-party unmanaged apps.
    Blank,
    /// Installed version matches or exceeds the checked manifest.
    UpToDate,
    /// Actionable update button (`"Update to"` + version).
    UpdateTo(String),
    /// Actionable install button for an uninstalled bundled app.
    Install,
    /// Inactive status when the update requires a newer launcher version.
    NeedsLauncher(String),
    /// Active operation progress replacing both the primary and revert cells.
    Progress { label: String, percent: Option<u8> },
}

/// Local backup revert button on an `"App info"` row (`[678, y+15, 96, 72]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InfoRevertView {
    pub version: String,
    pub enabled: bool,
}

/// Stop control shown in an installed app's row on the `"App info"` page (`09-stop`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InfoRowStop {
    /// No stop control (stopped, unknown, launcher row, uninstalled app, or updating/reverting).
    None,
    /// Interactive `"Stop"` button (`[100, y+36, 110, 60]`).
    Stop,
    /// Non-interactive `"Stopping…"` label while the app is stopping.
    Stopping,
}

/// One row on the `"App info"` page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InfoRowView {
    pub target: InfoRowTarget,
    pub name: String,
    pub version: String,
    pub stop: InfoRowStop,
    pub on_boot: Option<SwitchView>,
    pub on_ignition: Option<SwitchView>,
    pub action: InfoRowAction,
    pub action_enabled: bool,
    pub revert: Option<InfoRevertView>,
    /// Top y coordinate of this row in page coordinates (after scroll).
    pub y: i32,
}

/// Footer status line on the `"App info"` page (either a calm informational notice such as
/// `"No updates published yet."` or an amber error sentence).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FooterNotice {
    pub text: String,
    pub is_error: bool,
}

/// Full `"App info"` page content including the header `"Check for updates"` button and optional
/// footer notice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppInfoPageView {
    pub check_label: String,
    pub check_enabled: bool,
    pub busy: bool,
    pub footer_notice: Option<FooterNotice>,
    pub rows: Vec<InfoRowView>,
}

/// Scrollbar geometry (present only when content exceeds the visible rows).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrollbarView {
    pub track_y: i32,
    pub track_height: i32,
    pub thumb_y: i32,
    pub thumb_height: i32,
    pub first_visible: usize,
    pub last_visible: usize,
    pub total: usize,
}

/// Interactive target produced by hit-testing a tap on [`Page`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HitTarget {
    App(AppId),
    StopApp(AppId),
    Switch { id: AppId, trigger: AutostartTrigger, enabled: bool },
    ToggleAppInfo,
    CheckUpdates,
    UpdateLauncher,
    UpdateApp(AppId),
    InstallApp(AppId),
    RevertApp(AppId),
}

/// Page-specific content inside [`Page`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PageContent {
    Grid(Vec<TileView>),
    AppInfo(AppInfoPageView),
}

/// Pure view model of the active launcher page, ready to render with `nac-draw` and hit-test.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub header_text: String,
    pub header_tone: HeaderTone,
    pub content: PageContent,
    pub scroll_px: i32,
    pub scrollbar: Option<ScrollbarView>,
}

impl Page {
    /// Returns which screen this page represents.
    pub const fn screen(&self) -> Screen {
        match self.content {
            PageContent::Grid(_) => Screen::Grid,
            PageContent::AppInfo(_) => Screen::AppInfo,
        }
    }

    /// Hit-tests `(x, y)` in page coordinates.
    ///
    /// Never matches the reserved bottom-left native back-arrow corner (`x < 80` in the footer),
    /// disabled switches in safe mode, or disabled update/revert buttons while busy.
    pub fn hit_test(&self, x: i32, y: i32) -> Option<HitTarget> {
        if !(0..LAYOUT.width).contains(&x) || !(0..LAYOUT.height).contains(&y) {
            return None;
        }
        // Bottom-right "App info" / "Apps" toggle corner ([610, 365, 190, 60]).
        if y >= LAYOUT.list_bottom && x >= LAYOUT.app_info_start_x {
            return Some(HitTarget::ToggleAppInfo);
        }
        // Top-right "Check for updates" button on App info ([531, 0, 269, 60]).
        if let PageContent::AppInfo(info) = &self.content
            && y < APP_INFO_LAYOUT.header_height
            && x >= APP_INFO_LAYOUT.check_btn_x
        {
            return info.check_enabled.then_some(HitTarget::CheckUpdates);
        }
        let list_top = self.screen().metrics().header_height;
        if !(list_top..LAYOUT.list_bottom).contains(&y) {
            return None;
        }
        match &self.content {
            PageContent::Grid(tiles) => {
                for tile in tiles {
                    if (tile.x..tile.x + GRID_LAYOUT.cell_width).contains(&x)
                        && (tile.y..tile.y + GRID_LAYOUT.row_height).contains(&y)
                    {
                        return Some(HitTarget::App(tile.id.clone()));
                    }
                }
                None
            }
            PageContent::AppInfo(info) => {
                for row in &info.rows {
                    let stop_top = row.y + APP_INFO_LAYOUT.stop_top_offset;
                    if let InfoRowTarget::App(ref id) = row.target
                        && row.stop == InfoRowStop::Stop
                        && (stop_top..stop_top + APP_INFO_LAYOUT.stop_height).contains(&y)
                        && (APP_INFO_LAYOUT.stop_x
                            ..APP_INFO_LAYOUT.stop_x + APP_INFO_LAYOUT.stop_width)
                            .contains(&x)
                    {
                        return Some(HitTarget::StopApp(id.clone()));
                    }
                    let sw_top = row.y + APP_INFO_LAYOUT.switch_top_offset;
                    if !(sw_top..sw_top + APP_INFO_LAYOUT.switch_height).contains(&y) {
                        continue;
                    }
                    if let InfoRowTarget::App(ref id) = row.target
                        && let Some(hit) = hit_switch(
                            x,
                            APP_INFO_LAYOUT.boot_switch_x,
                            row.on_boot,
                            id,
                            AutostartTrigger::Boot,
                        )
                        .or_else(|| {
                            hit_switch(
                                x,
                                APP_INFO_LAYOUT.ignition_switch_x,
                                row.on_ignition,
                                id,
                                AutostartTrigger::Ignition,
                            )
                        })
                    {
                        return Some(hit);
                    }
                    // Primary update/install cell ([543, y+15, 129, 72]).
                    if row.action_enabled
                        && (APP_INFO_LAYOUT.action_x
                            ..APP_INFO_LAYOUT.action_x + APP_INFO_LAYOUT.action_width)
                            .contains(&x)
                    {
                        return match (&row.target, &row.action) {
                            (InfoRowTarget::Launcher, InfoRowAction::UpdateTo(_)) => {
                                Some(HitTarget::UpdateLauncher)
                            }
                            (InfoRowTarget::App(id), InfoRowAction::UpdateTo(_)) => {
                                Some(HitTarget::UpdateApp(id.clone()))
                            }
                            (InfoRowTarget::App(id), InfoRowAction::Install) => {
                                Some(HitTarget::InstallApp(id.clone()))
                            }
                            _ => None,
                        };
                    }
                    // Local backup revert cell ([678, y+15, 96, 72]).
                    if let (InfoRowTarget::App(id), Some(rev)) = (&row.target, &row.revert)
                        && rev.enabled
                        && (APP_INFO_LAYOUT.revert_x
                            ..APP_INFO_LAYOUT.revert_x + APP_INFO_LAYOUT.revert_width)
                            .contains(&x)
                    {
                        return Some(HitTarget::RevertApp(id.clone()));
                    }
                }
                None
            }
        }
    }
}

fn hit_switch(
    x: i32,
    start_x: i32,
    switch: Option<SwitchView>,
    id: &AppId,
    trigger: AutostartTrigger,
) -> Option<HitTarget> {
    if !matches!(switch, Some(SwitchView::Active { .. })) {
        return None;
    }
    let half = APP_INFO_LAYOUT.switch_half_width;
    if (start_x..start_x + half).contains(&x) {
        Some(HitTarget::Switch { id: id.clone(), trigger, enabled: false })
    } else if (start_x + half..start_x + half * 2).contains(&x) {
        Some(HitTarget::Switch { id: id.clone(), trigger, enabled: true })
    } else {
        None
    }
}
