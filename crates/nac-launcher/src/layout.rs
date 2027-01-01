//! Data-driven layout, navigation state, and view model for the launcher's two pages (`800×425`).
//!
//! Coordinates, palette colours, typography, hit-target rectangles, and scroll metrics follow the
//! mock-ups `07-grid` and `10-release-channel` and live here in one place:
//! - [`Screen::Grid`] (`07-grid`): 45 px header, 3-column × 2-row icon grid (`[10+260c, 45+160r,
//!   260, 160]`), 84 px icons with running/pending/alert badges, and bottom-right `"App info"`
//!   target (`[610, 365, 190, 60]`).
//! - [`Screen::AppInfo`] (`10-release-channel`): 60 px header, 3 visible 102 px rows
//!   (`y = 60 + 102r`) with name, `"Stop"` and autostart switches on the left, then the cells
//!   `"Status"`, `"Release channel"`, `"Version"` and the way back, and a footer with
//!   `"Check for updates"`, the row count or a short notice, and `"Apps"`.
//!
//! Both pages keep `[0, 365, 80, 60]` free for the unit's native back arrow.

use crate::manifest::AppId;
use crate::settings::AutostartTrigger;
use crate::update::channel::Channel;

/// Palette in sRGB hex (`0xRRGGBB`), matching the mock-ups.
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
    pub const LOCKED_BG: u32 = 0x15_1f_30;
    pub const OPEN_BG: u32 = 0x23_47_65;
    pub const MENU_BG: u32 = 0x20_35_4e;
    pub const MENU_RULE: u32 = 0x51_67_7d;
    pub const MENU_MARGIN: u32 = 0x07_0e_1b;
    pub const MENU_SHADE: u32 = 0x06_0a_13;
}

/// A rectangle in page coordinates, or relative to the top of a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    /// The same rectangle, `dy` further down.
    pub const fn down(self, dy: i32) -> Self {
        Self { y: self.y + dy, ..self }
    }

    pub fn contains(&self, x: i32, y: i32) -> bool {
        (self.x..self.x + self.width).contains(&x) && (self.y..self.y + self.height).contains(&y)
    }

    /// The same rectangle with a margin of `by` all around.
    pub const fn grown(self, by: i32) -> Self {
        Self {
            x: self.x - by,
            y: self.y - by,
            width: self.width + 2 * by,
            height: self.height + 2 * by,
        }
    }

    pub const fn center_x(&self) -> i32 {
        self.x + self.width / 2
    }
}

/// Shared canvas, footer, and scrollbar geometry (`800×425`).
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub width: i32,
    pub height: i32,
    /// Corner of the unit's back arrow: nothing of ours takes a touch there.
    pub back_arrow: Rect,
    pub drag_threshold_px: i32,
    pub header_title_x: i32,
    pub header_title_font_size: f32,
    pub header_title_max_width: i32,
    pub footer_rule_x: i32,
    pub footer_rule_width: i32,
    pub app_info_start_x: i32,
    pub app_info_icon_cx: f32,
    pub app_info_icon_cy: f32,
    pub app_info_icon_radius: f32,
    pub app_info_text_center_x: i32,
    pub app_info_font_size: f32,
    pub scroll_track_x: i32,
    pub scroll_track_width: i32,
    pub scroll_radius: f32,
    pub footer_baseline: i32,
}

/// Geometry constants for the 3-column × 2-row applications grid (`07-grid`).
#[derive(Clone, Copy, Debug)]
pub struct GridLayout {
    pub list_bottom: i32,
    pub corner_divider_y: i32,
    pub corner_divider_height: i32,
    pub count_center_x: i32,
    pub count_font_size: f32,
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

/// Place of the `"Stop"` button, as high as [`AppInfoLayout::controls_height`].
#[derive(Clone, Copy, Debug)]
pub struct StopSlot {
    pub x: i32,
    pub width: i32,
    pub icon_x: i32,
    pub label_center_x: i32,
}

/// Touch target of one autostart switch, as high as [`AppInfoLayout::controls_height`], with the
/// label and the track centred at `center_x`.
#[derive(Clone, Copy, Debug)]
pub struct SwitchSlot {
    pub x: i32,
    pub width: i32,
    pub center_x: i32,
    pub label_font_size: f32,
}

/// Geometry constants for the `"App info"` list page (`10-release-channel`). Offsets count from the
/// top of a row, and the cells of a row are relative to it.
#[derive(Clone, Copy, Debug)]
pub struct AppInfoLayout {
    pub header_height: i32,
    pub list_bottom: i32,
    pub visible_rows: usize,
    pub origin_y: i32,
    pub row_height: i32,
    pub heading_baseline: f32,
    pub heading_font_size: f32,
    pub name_x: i32,
    pub name_max_width: i32,
    pub name_font_size: f32,
    /// Baseline of the name above `"Stop"` or a switch.
    pub name_upper_baseline_offset: i32,
    /// Baseline of texts in the middle of a row.
    pub middle_baseline_offset: i32,
    pub controls_top_offset: i32,
    pub controls_height: i32,
    pub stop: StopSlot,
    /// Place of `"Stop"` in a row with both switches.
    pub narrow_stop: StopSlot,
    pub stop_radius: f32,
    pub stop_icon_top_offset: i32,
    pub stop_icon_size: i32,
    pub stop_icon_radius: f32,
    pub stop_baseline_offset: i32,
    pub stop_font_size: f32,
    pub stopping_font_size: f32,
    /// Place of the only switch in a row.
    pub single_switch: SwitchSlot,
    /// Places of both switches in a row.
    pub boot_switch: SwitchSlot,
    pub ignition_switch: SwitchSlot,
    pub switch_label_baseline_offset: i32,
    pub switch_center_offset: i32,
    pub switch_track_width: i32,
    pub switch_track_height: i32,
    pub switch_knob_radius: f32,
    pub switch_knob_dx: i32,
    pub divider_x: i32,
    pub divider_y_offset: i32,
    pub divider_height: i32,
    pub cell_radius: f32,
    pub status: Rect,
    pub status_font_size: f32,
    pub action_font_size: f32,
    pub action_baseline_offset: i32,
    pub action_version_font_size: f32,
    pub action_version_baseline_offset: i32,
    pub progress_label_font_size: f32,
    pub progress_percent_baseline_offset: i32,
    pub progress_bar: Rect,
    pub channel: Rect,
    pub channel_radius: f32,
    pub channel_text_x: i32,
    pub channel_font_size: f32,
    pub channel_arrow_center_x: i32,
    pub channel_arrow_center_offset: i32,
    pub version_center_x: i32,
    pub version_max_width: i32,
    pub version_font_size: f32,
    pub revert: Rect,
    pub revert_icon_center_offset: i32,
    pub revert_version_baseline_offset: i32,
    pub revert_version_font_size: f32,
    pub menu_x: i32,
    pub menu_width: i32,
    pub menu_item_height: i32,
    /// Top of the menu below its field.
    pub menu_below_offset: i32,
    /// Top of the menu above its field, where there is no place below.
    pub menu_above_offset: i32,
    pub menu_radius: f32,
    pub menu_border: i32,
    pub menu_margin: i32,
    pub menu_baseline_offset: i32,
    pub menu_rule_inset: i32,
    pub menu_check_center_x: i32,
    pub menu_shade_alpha: f32,
    pub separator_x: i32,
    pub separator_width: i32,
    pub scroll_track_y: i32,
    pub scroll_track_height: i32,
    pub corner_divider_y: i32,
    pub corner_divider_height: i32,
    pub check: Rect,
    pub check_icon_center: (f32, f32),
    pub check_text_x: i32,
    pub footer_baseline: i32,
    pub notice_center_x: i32,
    pub notice_baseline: i32,
    pub notice_font_size: f32,
    pub notice_max_width: i32,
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

/// Shared `800×425` page chrome.
pub const LAYOUT: Layout = Layout {
    width: nac_app::runtime::handover::WINDOW_WIDTH,
    height: nac_app::runtime::handover::WINDOW_HEIGHT,
    back_arrow: Rect { x: 0, y: 365, width: 80, height: 60 },
    drag_threshold_px: 8,
    header_title_x: 24,
    header_title_font_size: 24.0,
    header_title_max_width: 752,
    footer_rule_x: 16,
    footer_rule_width: 760,
    app_info_start_x: 610,
    app_info_icon_cx: 650.0,
    app_info_icon_cy: 396.0,
    app_info_icon_radius: 12.0,
    app_info_text_center_x: 721,
    app_info_font_size: 22.0,
    scroll_track_x: 789,
    scroll_track_width: 5,
    scroll_radius: 2.5,
    footer_baseline: 403,
};

/// 3-column × 2-visible-row applications grid (`07-grid`): `[10+260c, 45+160r, 260, 160]`.
pub const GRID_LAYOUT: GridLayout = GridLayout {
    list_bottom: 365,
    corner_divider_y: 376,
    corner_divider_height: 38,
    count_center_x: 400,
    count_font_size: 21.0,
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

/// `"App info"` list geometry (`10-release-channel`).
pub const APP_INFO_LAYOUT: AppInfoLayout = AppInfoLayout {
    header_height: 60,
    list_bottom: 364,
    visible_rows: 3,
    origin_y: 60,
    row_height: 102,
    heading_baseline: 38.0,
    heading_font_size: 21.0,
    name_x: 20,
    name_max_width: 246,
    name_font_size: 22.0,
    name_upper_baseline_offset: 28,
    middle_baseline_offset: 58,
    controls_top_offset: 36,
    controls_height: 60,
    stop: StopSlot { x: 18, width: 94, icon_x: 30, label_center_x: 75 },
    narrow_stop: StopSlot { x: 12, width: 82, icon_x: 21, label_center_x: 61 },
    stop_radius: 6.0,
    stop_icon_top_offset: 60,
    stop_icon_size: 12,
    stop_icon_radius: 2.0,
    stop_baseline_offset: 73,
    stop_font_size: 21.0,
    stopping_font_size: 18.0,
    single_switch: SwitchSlot { x: 132, width: 140, center_x: 202, label_font_size: 19.0 },
    boot_switch: SwitchSlot { x: 100, width: 76, center_x: 138, label_font_size: 18.0 },
    ignition_switch: SwitchSlot { x: 178, width: 96, center_x: 226, label_font_size: 18.0 },
    switch_label_baseline_offset: 55,
    switch_center_offset: 75,
    switch_track_width: 50,
    switch_track_height: 24,
    switch_knob_radius: 9.0,
    switch_knob_dx: 13,
    divider_x: 276,
    divider_y_offset: 21,
    divider_height: 60,
    cell_radius: 6.0,
    status: Rect { x: 288, y: 16, width: 114, height: 70 },
    status_font_size: 20.0,
    action_font_size: 21.0,
    action_baseline_offset: 45,
    action_version_font_size: 18.0,
    action_version_baseline_offset: 70,
    progress_label_font_size: 19.0,
    progress_percent_baseline_offset: 68,
    progress_bar: Rect { x: 294, y: 78, width: 102, height: 5 },
    channel: Rect { x: 416, y: 20, width: 182, height: 62 },
    channel_radius: 6.0,
    channel_text_x: 429,
    channel_font_size: 20.0,
    channel_arrow_center_x: 575,
    channel_arrow_center_offset: 51,
    version_center_x: 656,
    version_max_width: 104,
    version_font_size: 19.0,
    revert: Rect { x: 706, y: 16, width: 76, height: 70 },
    revert_icon_center_offset: 38,
    revert_version_baseline_offset: 73,
    revert_version_font_size: 17.0,
    menu_x: 415,
    menu_width: 184,
    menu_item_height: 64,
    menu_below_offset: 85,
    menu_above_offset: -111,
    menu_radius: 7.0,
    menu_border: 1,
    menu_margin: 3,
    menu_baseline_offset: 39,
    menu_rule_inset: 11,
    menu_check_center_x: 574,
    menu_shade_alpha: 0.46,
    separator_x: 16,
    separator_width: 760,
    scroll_track_y: 65,
    scroll_track_height: 296,
    corner_divider_y: 377,
    corner_divider_height: 34,
    check: Rect { x: 84, y: 364, width: 264, height: 61 },
    check_icon_center: (115.0, 394.0),
    check_text_x: 143,
    footer_baseline: 402,
    notice_center_x: 448,
    notice_baseline: 403,
    notice_font_size: 20.0,
    notice_max_width: 236,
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
    pub list_bottom: i32,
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
                list_bottom: GRID_LAYOUT.list_bottom,
                columns: GRID_LAYOUT.columns,
                visible_rows: GRID_LAYOUT.visible_rows,
                row_height: GRID_LAYOUT.row_height,
                scroll_track_y: GRID_LAYOUT.scroll_track_y,
                scroll_track_height: GRID_LAYOUT.scroll_track_height,
            },
            Self::AppInfo => ScreenMetrics {
                header_height: APP_INFO_LAYOUT.header_height,
                list_bottom: APP_INFO_LAYOUT.list_bottom,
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

/// Active page, scroll offset, open menu and touch-gesture tracking for the launcher UI.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ViewState {
    screen: Screen,
    scroll_px: i32,
    gesture: Option<Gesture>,
    channel_menu: Option<InfoRowTarget>,
}

impl ViewState {
    pub const fn screen(&self) -> Screen {
        self.screen
    }

    pub const fn scroll_px(&self) -> i32 {
        self.scroll_px
    }

    /// The row whose release channel menu is open.
    pub const fn channel_menu(&self) -> Option<&InfoRowTarget> {
        self.channel_menu.as_ref()
    }

    pub fn open_channel_menu(&mut self, target: InfoRowTarget) {
        self.channel_menu = Some(target);
    }

    pub fn close_channel_menu(&mut self) {
        self.channel_menu = None;
    }

    /// Resets back to the top of the icon grid and drops any active gesture.
    pub fn reset_to_grid(&mut self) {
        *self = Self::default();
    }

    /// Toggles between [`Screen::Grid`] and [`Screen::AppInfo`] at scroll position 0.
    pub fn toggle_app_info(&mut self) {
        let screen = match self.screen {
            Screen::Grid => Screen::AppInfo,
            Screen::AppInfo => Screen::Grid,
        };
        *self = Self { screen, ..Self::default() };
    }

    /// Adapts to a list that has other rows now: it may be shorter, and the row of an open menu may
    /// have moved. If that closes a menu, a finger that is down doesn't count any more: it
    /// touched the menu's page, and lifting it must not hit a row.
    pub fn list_changed(&mut self, app_count: usize) {
        if self.channel_menu.take().is_some() {
            self.gesture = None;
        }
        self.scroll_px = self.scroll_px.min(self.screen.max_scroll(app_count));
    }

    /// Begins a touch gesture if `(x, y)` is in an interactive region: the scrollable body, the
    /// bottom-right corner, or `"Check for updates"` on `AppInfo`. An open menu takes all touches,
    /// because any of them closes it. The unit's back arrow corner never counts.
    pub fn touch_down(&mut self, x: i32, y: i32) {
        if !(0..LAYOUT.width).contains(&x)
            || !(0..LAYOUT.height).contains(&y)
            || LAYOUT.back_arrow.contains(x, y)
        {
            return;
        }
        let in_corner = y >= self.screen.metrics().list_bottom && x >= LAYOUT.app_info_start_x;
        let in_check_updates =
            self.screen == Screen::AppInfo && APP_INFO_LAYOUT.check.contains(x, y);
        if self.channel_menu.is_some() || self.in_body(y) || in_corner || in_check_updates {
            self.gesture = Some(Gesture {
                start_x: x,
                start_y: y,
                start_scroll: self.scroll_px,
                dragging: false,
            });
        }
    }

    /// Updates an active touch gesture. Once it exceeds the drag threshold, it closes an open menu
    /// and scrolls the body.
    pub fn touch_move(&mut self, x: i32, y: i32, app_count: usize) {
        let Some(mut g) = self.gesture else {
            return;
        };
        if (x - g.start_x).abs().max((y - g.start_y).abs()) >= LAYOUT.drag_threshold_px {
            g.dragging = true;
            self.gesture = Some(g);
            self.channel_menu = None;
        }
        if g.dragging && self.in_body(g.start_y) {
            let max_scroll = self.screen.max_scroll(app_count);
            self.scroll_px = (g.start_scroll + (g.start_y - y)).clamp(0, max_scroll);
        }
    }

    /// Completes a touch gesture. A tap counts where the finger went down, not where it lifts.
    pub fn touch_up(&mut self, app_count: usize) -> Option<(i32, i32)> {
        let g = self.gesture.take()?;
        if g.dragging {
            self.snap_scroll_after(g, app_count);
            return None;
        }
        Some((g.start_x, g.start_y))
    }

    /// Cancels any active gesture, snapping scroll if a body drag was in progress.
    pub fn touch_cancel(&mut self, app_count: usize) {
        if let Some(g) = self.gesture.take()
            && g.dragging
        {
            self.snap_scroll_after(g, app_count);
        }
    }

    fn in_body(&self, y: i32) -> bool {
        let m = self.screen.metrics();
        (m.header_height..m.list_bottom).contains(&y)
    }

    fn snap_scroll_after(&mut self, drag: Gesture, app_count: usize) {
        if !self.in_body(drag.start_y) {
            return;
        }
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

/// Visual state of an autostart switch on `"App info"`.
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

/// Content of a row's `"Status"` cell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InfoRowAction {
    /// Nothing known: not checked yet, not in the channel's manifest, or an app of somebody else.
    Blank,
    /// The installed version is the one of the row's channel.
    UpToDate,
    /// Actionable update button with the version of the row's channel.
    Update(String),
    /// Actionable install button for an app that isn't installed.
    Install,
    /// Active operation on this row.
    Progress { label: &'static str, percent: Option<u8> },
}

/// Local backup revert button on an `"App info"` row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InfoRevertView {
    pub version: String,
    pub enabled: bool,
}

/// Stop control shown in an installed app's row on the `"App info"` page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InfoRowStop {
    /// No stop control (stopped, unknown, launcher row, uninstalled app, or updating/reverting).
    None,
    /// Interactive `"Stop"` button.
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
    pub channel: Channel,
    pub revert: Option<InfoRevertView>,
    /// Top y coordinate of this row in page coordinates (after scroll).
    pub y: i32,
}

impl InfoRowView {
    /// The row's switches with their places.
    pub fn switches(&self) -> impl Iterator<Item = (AutostartTrigger, SwitchView, SwitchSlot)> {
        let a = APP_INFO_LAYOUT;
        let (boot_slot, ignition_slot) = if self.has_both_switches() {
            (a.boot_switch, a.ignition_switch)
        } else {
            (a.single_switch, a.single_switch)
        };
        let boot = self.on_boot.map(|view| (AutostartTrigger::Boot, view, boot_slot));
        let ignition =
            self.on_ignition.map(|view| (AutostartTrigger::Ignition, view, ignition_slot));
        boot.into_iter().chain(ignition)
    }

    /// The place of `"Stop"` or `"Stopping…"` in this row.
    pub const fn stop_slot(&self) -> StopSlot {
        if self.has_both_switches() { APP_INFO_LAYOUT.narrow_stop } else { APP_INFO_LAYOUT.stop }
    }

    const fn has_both_switches(&self) -> bool {
        self.on_boot.is_some() && self.on_ignition.is_some()
    }

    /// Whether the release channel can be changed: not while this row is being updated.
    pub const fn channel_enabled(&self) -> bool {
        !matches!(self.action, InfoRowAction::Progress { .. })
    }

    fn hit_test(&self, x: i32, y: i32) -> Option<HitTarget> {
        let a = APP_INFO_LAYOUT;
        let control = |left: i32, width: i32| {
            Rect { x: left, y: self.y + a.controls_top_offset, width, height: a.controls_height }
                .contains(x, y)
        };
        if self.channel_enabled() && a.channel.down(self.y).contains(x, y) {
            return Some(HitTarget::OpenChannelMenu(self.target.clone()));
        }
        if self.action_enabled && a.status.down(self.y).contains(x, y) {
            return match (&self.target, &self.action) {
                (InfoRowTarget::Launcher, InfoRowAction::Update(_)) => {
                    Some(HitTarget::UpdateLauncher)
                }
                (InfoRowTarget::App(id), InfoRowAction::Update(_)) => {
                    Some(HitTarget::UpdateApp(id.clone()))
                }
                (InfoRowTarget::App(id), InfoRowAction::Install) => {
                    Some(HitTarget::InstallApp(id.clone()))
                }
                _ => None,
            };
        }
        let InfoRowTarget::App(id) = &self.target else {
            return None;
        };
        let stop = self.stop_slot();
        if self.stop == InfoRowStop::Stop && control(stop.x, stop.width) {
            return Some(HitTarget::StopApp(id.clone()));
        }
        if self.revert.as_ref().is_some_and(|r| r.enabled) && a.revert.down(self.y).contains(x, y) {
            return Some(HitTarget::RevertApp(id.clone()));
        }
        self.switches().find_map(|(trigger, view, slot)| match view {
            SwitchView::Active { enabled } if control(slot.x, slot.width) => {
                Some(HitTarget::Switch { id: id.clone(), trigger, enabled: !enabled })
            }
            _ => None,
        })
    }
}

/// The open release channel menu of one row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelMenuView {
    pub target: InfoRowTarget,
    pub current: Channel,
    /// Top y coordinate of the row that the menu belongs to.
    pub row_y: i32,
}

impl ChannelMenuView {
    /// The menu's frame: below its field, or above it where the footer is in the way. Rows always
    /// rest on whole steps while a menu is open, because a drag closes it.
    pub const fn frame(&self) -> Rect {
        let a = APP_INFO_LAYOUT;
        let height = a.menu_item_height * Channel::ALL.len() as i32;
        let below = self.row_y + a.menu_below_offset;
        let y =
            if below + height <= a.list_bottom { below } else { self.row_y + a.menu_above_offset };
        Rect { x: a.menu_x, y, width: a.menu_width, height }
    }

    /// The menu's entries from top to bottom with the top of each.
    pub fn items(&self) -> impl Iterator<Item = (Channel, i32)> {
        let top = self.frame().y;
        Channel::ALL.into_iter().zip((top..).step_by(APP_INFO_LAYOUT.menu_item_height as usize))
    }

    fn hit_test(&self, x: i32, y: i32) -> HitTarget {
        if self.frame().contains(x, y)
            && let Some((channel, _)) = self.items().filter(|&(_, top)| top <= y).last()
        {
            return HitTarget::ChooseChannel { target: self.target.clone(), channel };
        }
        HitTarget::CloseChannelMenu
    }
}

/// Footer status line on the `"App info"` page (either a calm informational notice such as
/// `"No stable build yet"` or an amber error), short enough for the place of the row count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FooterNotice {
    pub text: String,
    pub is_error: bool,
}

/// Full `"App info"` page content including the footer's `"Check for updates"` button and optional
/// notice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppInfoPageView {
    pub check_label: String,
    pub check_enabled: bool,
    pub footer_notice: Option<FooterNotice>,
    pub rows: Vec<InfoRowView>,
    pub channel_menu: Option<ChannelMenuView>,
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
    /// A tap on a switch that is to be `enabled` now.
    Switch {
        id: AppId,
        trigger: AutostartTrigger,
        enabled: bool,
    },
    ToggleAppInfo,
    CheckUpdates,
    UpdateLauncher,
    UpdateApp(AppId),
    InstallApp(AppId),
    RevertApp(AppId),
    OpenChannelMenu(InfoRowTarget),
    ChooseChannel {
        target: InfoRowTarget,
        channel: Channel,
    },
    CloseChannelMenu,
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
    /// Never matches the unit's back arrow corner, disabled switches in safe mode, or disabled
    /// update/revert buttons while busy. An open menu takes all other taps.
    pub fn hit_test(&self, x: i32, y: i32) -> Option<HitTarget> {
        if !(0..LAYOUT.width).contains(&x)
            || !(0..LAYOUT.height).contains(&y)
            || LAYOUT.back_arrow.contains(x, y)
        {
            return None;
        }
        if let PageContent::AppInfo(AppInfoPageView { channel_menu: Some(menu), .. }) =
            &self.content
        {
            return Some(menu.hit_test(x, y));
        }
        let ScreenMetrics { header_height, list_bottom, .. } = self.screen().metrics();
        // Bottom-right "App info" / "Apps" toggle corner.
        if y >= list_bottom && x >= LAYOUT.app_info_start_x {
            return Some(HitTarget::ToggleAppInfo);
        }
        if let PageContent::AppInfo(info) = &self.content
            && APP_INFO_LAYOUT.check.contains(x, y)
        {
            return info.check_enabled.then_some(HitTarget::CheckUpdates);
        }
        if !(header_height..list_bottom).contains(&y) {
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
            PageContent::AppInfo(info) => info.rows.iter().find_map(|row| row.hit_test(x, y)),
        }
    }
}
