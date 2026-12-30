//! Data-driven layout and view model for the launcher page (`800×425`).
//!
//! All coordinates, palette colours, font sizes, hit-target rectangles, and scroll metrics live
//! here in one place, matching `nac-launcher-art/README.md` ("01-page").

use crate::manifest::AppId;

/// Palette in sRGB hex (`0xRRGGBB`), from `nac-launcher-art/README.md`.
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
}

/// Geometry and gesture constants for the `800×425` launcher page.
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub width: i32,
    pub height: i32,
    pub header_height: i32,
    pub list_top: i32,
    pub list_bottom: i32,
    pub row_height: i32,
    pub visible_rows: usize,
    pub app_target_end_x: i32,
    pub switch_off_start_x: i32,
    pub switch_off_end_x: i32,
    pub switch_on_start_x: i32,
    pub switch_on_end_x: i32,
    pub drag_threshold_px: i32,
    pub icon_x: i32,
    pub icon_y_offset: i32,
    pub icon_size: i32,
    pub text_x: i32,
    pub name_baseline_offset: i32,
    pub status_baseline_offset: i32,
    pub text_max_width: i32,
    pub switch_label_baseline_offset: i32,
    pub switch_off_center_x: i32,
    pub switch_on_center_x: i32,
    pub switch_underline_y_offset: i32,
    pub switch_underline_width: i32,
    pub switch_active_height: i32,
    pub switch_inactive_height: i32,
    pub separator_x: i32,
    pub separator_width: i32,
    pub scroll_track_x: i32,
    pub scroll_track_y: i32,
    pub scroll_track_width: i32,
    pub scroll_track_height: i32,
    pub page_count_center_x: i32,
    pub page_count_baseline: i32,
}

/// The single page layout matching `nac-launcher-art/01-page`.
pub const LAYOUT: Layout = Layout {
    width: 800,
    height: 425,
    header_height: 45,
    list_top: 45,
    list_bottom: 365,
    row_height: 80,
    visible_rows: 4,
    app_target_end_x: 564,
    switch_off_start_x: 580,
    switch_off_end_x: 676,
    switch_on_start_x: 676,
    switch_on_end_x: 772,
    drag_threshold_px: 8,
    icon_x: 22,
    icon_y_offset: 12,
    icon_size: 56,
    text_x: 100,
    name_baseline_offset: 34,
    status_baseline_offset: 62,
    text_max_width: 452,
    switch_label_baseline_offset: 44,
    switch_off_center_x: 628,
    switch_on_center_x: 724,
    switch_underline_y_offset: 54,
    switch_underline_width: 96,
    switch_active_height: 9,
    switch_inactive_height: 2,
    separator_x: 16,
    separator_width: 760,
    scroll_track_x: 789,
    scroll_track_y: 50,
    scroll_track_width: 5,
    scroll_track_height: 310,
    page_count_center_x: 400,
    page_count_baseline: 403,
};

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

/// Colour tone of a row's status subtitle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusTone {
    Normal,
    Running,
    Warning,
    Error,
}

impl StatusTone {
    pub const fn color(self) -> u32 {
        match self {
            Self::Normal => palette::SECONDARY,
            Self::Running => palette::MINT,
            Self::Warning => palette::AMBER,
            Self::Error => palette::RED,
        }
    }
}

/// Visual state of a row's autostart OFF/ON switch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchView {
    /// Stored preference is ON (interactive).
    On,
    /// Stored preference is OFF (interactive).
    Off,
    /// Safe mode: muted and inert; stored preference is preserved underneath.
    Disabled,
}

/// One row on the launcher page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowView {
    pub id: AppId,
    pub name: String,
    pub status: String,
    pub status_tone: StatusTone,
    pub switch: Option<SwitchView>,
    /// Top y coordinate of this row in page coordinates (after scroll).
    pub y: i32,
}

/// Scrollbar geometry (present only when `app_count > 4`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrollbarView {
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
    AutostartOff(AppId),
    AutostartOn(AppId),
}

/// Pure view model of the launcher page, ready to render with `nac-draw` and hit-test.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub header_text: String,
    pub header_tone: HeaderTone,
    pub show_autostart_column: bool,
    pub rows: Vec<RowView>,
    pub scroll_px: i32,
    pub scrollbar: Option<ScrollbarView>,
}

impl Page {
    /// Hit-tests `(x, y)` in page coordinates against the visible list area (`y=45..365`).
    ///
    /// Never matches the header, the reserved bottom 60 px (back arrow + count), or disabled
    /// switches in safe mode.
    pub fn hit_test(&self, x: i32, y: i32) -> Option<HitTarget> {
        if !(LAYOUT.list_top..LAYOUT.list_bottom).contains(&y) || !(0..LAYOUT.width).contains(&x) {
            return None;
        }
        for row in &self.rows {
            if y < row.y || y >= row.y + LAYOUT.row_height {
                continue;
            }
            if x < LAYOUT.app_target_end_x {
                return Some(HitTarget::App(row.id.clone()));
            }
            if let Some(SwitchView::On | SwitchView::Off) = row.switch {
                if (LAYOUT.switch_off_start_x..LAYOUT.switch_off_end_x).contains(&x) {
                    return Some(HitTarget::AutostartOff(row.id.clone()));
                }
                if (LAYOUT.switch_on_start_x..LAYOUT.switch_on_end_x).contains(&x) {
                    return Some(HitTarget::AutostartOn(row.id.clone()));
                }
            }
            return None;
        }
        None
    }

    /// Computes maximum scroll offset in pixels for `app_count` rows.
    pub fn max_scroll(app_count: usize) -> i32 {
        let content_h = (app_count as i32).saturating_mul(LAYOUT.row_height);
        let viewport_h = LAYOUT.list_bottom - LAYOUT.list_top;
        (content_h - viewport_h).max(0)
    }

    /// Builds scrollbar geometry when `app_count > LAYOUT.visible_rows`.
    pub fn scrollbar_for(app_count: usize, scroll_px: i32) -> Option<ScrollbarView> {
        if app_count <= LAYOUT.visible_rows {
            return None;
        }
        let max_scroll = Self::max_scroll(app_count);
        let clamped = scroll_px.clamp(0, max_scroll);
        let track_h = LAYOUT.scroll_track_height as f32;
        let thumb_h = ((track_h * (LAYOUT.visible_rows as f32)) / (app_count as f32))
            .round()
            .max(16.0) as i32;
        let free = (LAYOUT.scroll_track_height - thumb_h).max(0) as f32;
        let frac = if max_scroll > 0 { clamped as f32 / max_scroll as f32 } else { 0.0 };
        let thumb_y = LAYOUT.scroll_track_y + (frac * free).round() as i32;

        let first_idx = (clamped / LAYOUT.row_height) as usize;
        let first_visible = (first_idx + 1).min(app_count);
        let last_visible = (first_idx + LAYOUT.visible_rows).min(app_count);
        Some(ScrollbarView {
            thumb_y,
            thumb_height: thumb_h,
            first_visible,
            last_visible,
            total: app_count,
        })
    }
}
