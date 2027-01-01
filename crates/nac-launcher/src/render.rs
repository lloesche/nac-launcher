//! Renders a [`Page`] (the icon grid or `"App info"`) onto a `nac-draw` [`Picture`].
//!
//! All coordinates, palette colours, corner radii, and typography come from [`crate::layout`].
//! Long user-provided app names and status messages are ellipsized using [`TextStyle::width`].

use std::collections::BTreeMap;

use nac_draw::{Align, Canvas, Color, Image, Picture, Shape, TextStyle};

use crate::layout::{
    APP_INFO_LAYOUT, AppInfoPageView, ChannelMenuView, EMPTY_STATE_LAYOUT, GRID_LAYOUT, HeaderTone,
    InfoRevertView, InfoRowAction, InfoRowStop, InfoRowView, LAYOUT, Page, PageContent, Rect,
    Screen, ScreenMetrics, StopSlot, SwitchSlot, SwitchView, TileBadge, TileView, palette,
};
use crate::manifest::AppId;
use crate::settings::AutostartTrigger;
use crate::update::channel::Channel;

/// Records the `800×425` active launcher page into `picture`.
pub fn draw_page(page: &Page, icons: &BTreeMap<AppId, Image>, picture: &mut Picture) {
    let w = LAYOUT.width as u32;
    let h = LAYOUT.height as u32;
    picture.record(w, h, |canvas| {
        // 1. Background (#101827).
        canvas.fill(
            Shape::rectangle((0.0, 0.0), (LAYOUT.width as f32, LAYOUT.height as f32), 0.0),
            Color::rgb(palette::BACKGROUND),
        );

        // 2. Scrollable body.
        let ScreenMetrics { header_height: list_top, list_bottom, .. } = page.screen().metrics();
        match &page.content {
            PageContent::Grid(tiles) => {
                if tiles.is_empty() {
                    draw_empty_state(canvas);
                } else {
                    for tile in tiles {
                        if tile.y + GRID_LAYOUT.row_height <= list_top || tile.y >= list_bottom {
                            continue;
                        }
                        draw_tile(canvas, tile, icons.get(&tile.id));
                    }
                }
            }
            PageContent::AppInfo(info) => {
                for row in &info.rows {
                    if row.y + APP_INFO_LAYOUT.row_height > list_top && row.y < list_bottom {
                        draw_info_row(canvas, row);
                    }
                }
            }
        }

        // 3. Opaque header masks any top-clipped scrolled item.
        draw_header(canvas, page);

        // 4. Opaque bottom band (60 px) masks bottom-clipped items, keeps [0,365,80,60] clear for
        //    the unit's native back arrow, and draws page count / warning + "App info" target.
        draw_footer(canvas, page);

        // 5. Scrollbar (only when content exceeds visible rows).
        if let Some(sb) = page.scrollbar {
            canvas.fill(
                Shape::rectangle(
                    (LAYOUT.scroll_track_x as f32, sb.track_y as f32),
                    (LAYOUT.scroll_track_width as f32, sb.track_height as f32),
                    LAYOUT.scroll_radius,
                ),
                Color::rgb(palette::RULE),
            );
            canvas.fill(
                Shape::rectangle(
                    (LAYOUT.scroll_track_x as f32, sb.thumb_y as f32),
                    (LAYOUT.scroll_track_width as f32, sb.thumb_height as f32),
                    LAYOUT.scroll_radius,
                ),
                Color::rgb(palette::BLUE),
            );
        }

        // 6. An open menu over the shaded page.
        if let PageContent::AppInfo(AppInfoPageView { channel_menu: Some(menu), .. }) =
            &page.content
        {
            draw_channel_menu(canvas, menu);
        }
    });
}

fn draw_header(canvas: &mut Canvas, page: &Page) {
    let header_h = page.screen().metrics().header_height;
    canvas.fill(
        Shape::rectangle((0.0, 0.0), (LAYOUT.width as f32, header_h as f32), 0.0),
        Color::rgb(palette::HEADER_BG),
    );
    canvas.fill(
        Shape::rectangle((0.0, (header_h - 1) as f32), (LAYOUT.width as f32, 1.0), 0.0),
        Color::rgb(palette::RULE),
    );

    match page.screen() {
        Screen::Grid => {
            let style =
                TextStyle::new(LAYOUT.header_title_font_size, Color::rgb(page.header_tone.color()))
                    .on_baseline();
            let title = ellipsize(&page.header_text, &style, LAYOUT.header_title_max_width as f32);
            canvas.text(
                &title,
                (LAYOUT.header_title_x as f32, GRID_LAYOUT.header_title_baseline),
                &style,
            );
        }
        Screen::AppInfo => {
            // On "App info", warnings take the place of the row count in the footer, so the header
            // always keeps its title and column headings.
            let a = APP_INFO_LAYOUT;
            let title_style =
                TextStyle::new(LAYOUT.header_title_font_size, Color::rgb(palette::BLUE))
                    .on_baseline();
            canvas.text(
                "App info",
                (LAYOUT.header_title_x as f32, a.heading_baseline),
                &title_style,
            );
            let style = TextStyle::new(a.heading_font_size, Color::rgb(palette::PRIMARY))
                .align(Align::Center)
                .on_baseline();
            for (text, center_x) in [
                ("Status", a.status.center_x()),
                ("Release channel", a.channel.center_x()),
                ("Version", a.version_center_x),
            ] {
                canvas.text(text, (center_x as f32, a.heading_baseline), &style);
            }
        }
    }
}

fn draw_check_updates_button(canvas: &mut Canvas, label: &str, enabled: bool) {
    let a = APP_INFO_LAYOUT;
    let col = Color::rgb(if enabled { palette::BLUE } else { palette::SECONDARY });
    let (cx, cy) = a.check_icon_center;
    draw_refresh_icon(canvas, cx, cy, col);
    let style = TextStyle::new(LAYOUT.app_info_font_size, col).on_baseline();
    canvas.text(label, (a.check_text_x as f32, a.footer_baseline as f32), &style);
}

fn draw_refresh_icon(canvas: &mut Canvas, cx: f32, cy: f32, col: Color) {
    // Two arcs, each ending in an arrowhead; the lower one is the upper one turned half around.
    for (from, side) in [(217.0, 1.0), (37.0, -1.0)] {
        let at = |dx: f32, dy: f32| (cx + side * dx, cy + side * dy);
        canvas.stroke(Shape::arc((cx, cy), 10.5, from, 128.0), 2.0, col);
        canvas.stroke(Shape::line(&[at(10.0, -9.0), at(10.0, -2.0), at(3.0, -2.0)]), 2.0, col);
    }
}

fn draw_footer(canvas: &mut Canvas, page: &Page) {
    let list_bottom = page.screen().metrics().list_bottom;
    fill_rect(
        canvas,
        Rect { x: 0, y: list_bottom, width: LAYOUT.width, height: LAYOUT.height - list_bottom },
        0.0,
        Color::rgb(palette::BACKGROUND),
    );
    let rule = |x, y, width, height| Rect { x, y, width, height };
    let row_count = page
        .scrollbar
        .map(|sb| format!("{}\u{2013}{} of {}", sb.first_visible, sb.last_visible, sb.total));
    let calm = Color::rgb(palette::SECONDARY);

    match &page.content {
        PageContent::Grid(_) => {
            let g = GRID_LAYOUT;
            fill_rect(
                canvas,
                rule(LAYOUT.footer_rule_x, list_bottom, LAYOUT.footer_rule_width, 1),
                0.0,
                Color::rgb(palette::RULE),
            );
            if let Some(count) = row_count {
                let style =
                    TextStyle::new(g.count_font_size, calm).align(Align::Center).on_baseline();
                canvas.text(
                    &count,
                    (g.count_center_x as f32, LAYOUT.footer_baseline as f32),
                    &style,
                );
            }
            let divider =
                rule(LAYOUT.app_info_start_x, g.corner_divider_y, 1, g.corner_divider_height);
            draw_footer_corner_button(
                canvas,
                "App info",
                divider,
                LAYOUT.footer_baseline,
                draw_info_icon,
            );
        }
        PageContent::AppInfo(info) => {
            let a = APP_INFO_LAYOUT;
            fill_rect(
                canvas,
                rule(a.separator_x, list_bottom, a.separator_width, 1),
                0.0,
                Color::rgb(palette::SEPARATOR),
            );
            draw_check_updates_button(canvas, &info.check_label, info.check_enabled);
            let notice = if page.header_tone != HeaderTone::Normal {
                Some((page.header_text.clone(), Color::rgb(page.header_tone.color())))
            } else if let Some(notice) = &info.footer_notice {
                let color = if notice.is_error { Color::rgb(palette::AMBER) } else { calm };
                Some((notice.text.clone(), color))
            } else {
                row_count.map(|count| (count, calm))
            };
            if let Some((text, color)) = notice {
                let style =
                    TextStyle::new(a.notice_font_size, color).align(Align::Center).on_baseline();
                let text = ellipsize(&text, &style, a.notice_max_width as f32);
                canvas.text(&text, (a.notice_center_x as f32, a.notice_baseline as f32), &style);
            }
            // Visible way back to the grid in the same corner.
            let divider =
                rule(LAYOUT.app_info_start_x, a.corner_divider_y, 1, a.corner_divider_height);
            draw_footer_corner_button(canvas, "Apps", divider, a.footer_baseline, draw_grid_icon);
        }
    }
}

fn draw_footer_corner_button(
    canvas: &mut Canvas,
    label: &str,
    divider: Rect,
    baseline: i32,
    draw_icon: fn(&mut Canvas),
) {
    fill_rect(canvas, divider, 0.0, Color::rgb(palette::RULE));
    draw_icon(canvas);
    let btn_style = TextStyle::new(LAYOUT.app_info_font_size, Color::rgb(palette::SECONDARY))
        .align(Align::Center)
        .on_baseline();
    canvas.text(label, (LAYOUT.app_info_text_center_x as f32, baseline as f32), &btn_style);
}

fn draw_info_icon(canvas: &mut Canvas) {
    let cx = LAYOUT.app_info_icon_cx;
    let cy = LAYOUT.app_info_icon_cy;
    let col = Color::rgb(palette::SECONDARY);
    canvas.stroke(Shape::circle((cx, cy), LAYOUT.app_info_icon_radius), 2.0, col);
    canvas.fill(Shape::circle((cx, cy - 4.5), 1.5), col);
    canvas.fill(Shape::rectangle((cx - 1.1, cy - 1.0), (2.2, 7.0), 1.0), col);
}

fn draw_grid_icon(canvas: &mut Canvas) {
    let cx = LAYOUT.app_info_icon_cx;
    let cy = LAYOUT.app_info_icon_cy;
    let col = Color::rgb(palette::SECONDARY);
    let sq = 9.0;
    let gap = 4.0;
    let left = cx - sq - gap / 2.0;
    let top = cy - sq - gap / 2.0;
    for r in 0..2 {
        for c in 0..2 {
            canvas.fill(
                Shape::rectangle(
                    (left + (c as f32) * (sq + gap), top + (r as f32) * (sq + gap)),
                    (sq, sq),
                    2.0,
                ),
                col,
            );
        }
    }
}

fn draw_empty_state(canvas: &mut Canvas) {
    let e = EMPTY_STATE_LAYOUT;
    for r in 0..2 {
        for c in 0..2 {
            let color = if r == 1 && c == 1 {
                Color::rgb(palette::BLUE)
            } else {
                Color::rgb(palette::RULE)
            };
            canvas.fill(
                Shape::rectangle(
                    (
                        e.grid_origin_x + (c as f32) * e.square_pitch,
                        e.grid_origin_y + (r as f32) * e.square_pitch,
                    ),
                    (e.square_size, e.square_size),
                    e.square_radius,
                ),
                color,
            );
        }
    }
    let style = TextStyle::new(e.label_font_size, Color::rgb(palette::PRIMARY))
        .align(Align::Center)
        .on_baseline();
    canvas.text("No apps installed", (e.label_center_x, e.label_baseline), &style);
}

fn draw_tile(canvas: &mut Canvas, tile: &TileView, icon: Option<&Image>) {
    let cx = (tile.x + GRID_LAYOUT.cell_width / 2) as f32;
    let icon_size = GRID_LAYOUT.icon_size as f32;
    let icon_x = cx - icon_size / 2.0;
    let icon_y = (tile.y + GRID_LAYOUT.icon_center_y_offset) as f32 - icon_size / 2.0;

    if let Some(img) = icon {
        canvas.image(img, (icon_x, icon_y), (icon_size, icon_size));
    } else {
        canvas.fill(
            Shape::rectangle((icon_x, icon_y), (icon_size, icon_size), GRID_LAYOUT.icon_radius),
            Color::rgb(palette::RULE),
        );
    }

    draw_tile_badge(canvas, cx, tile.y, tile.badge);

    let name_style = TextStyle::new(GRID_LAYOUT.name_font_size, Color::rgb(palette::PRIMARY))
        .align(Align::Center)
        .on_baseline();
    let name = ellipsize(&tile.name, &name_style, GRID_LAYOUT.name_max_width as f32);
    canvas.text(&name, (cx, (tile.y + GRID_LAYOUT.name_baseline_offset) as f32), &name_style);

    if tile.badge == TileBadge::Running {
        let bar_w = GRID_LAYOUT.running_bar_width as f32;
        canvas.fill(
            Shape::rectangle(
                (cx - bar_w / 2.0, (tile.y + GRID_LAYOUT.running_bar_y_offset) as f32),
                (bar_w, GRID_LAYOUT.running_bar_height as f32),
                GRID_LAYOUT.running_bar_radius,
            ),
            Color::rgb(palette::MINT),
        );
    } else if let Some((ref text, tone)) = tile.status {
        let status_style = TextStyle::new(GRID_LAYOUT.status_font_size, Color::rgb(tone.color()))
            .align(Align::Center)
            .on_baseline();
        let trimmed = ellipsize(text, &status_style, GRID_LAYOUT.name_max_width as f32);
        canvas.text(
            &trimmed,
            (cx, (tile.y + GRID_LAYOUT.status_baseline_offset) as f32),
            &status_style,
        );
    }
}

fn draw_tile_badge(canvas: &mut Canvas, tile_cx: f32, tile_y: i32, badge: TileBadge) {
    if badge == TileBadge::None {
        return;
    }
    let bx = tile_cx + GRID_LAYOUT.badge_dx as f32;
    let by = (tile_y + GRID_LAYOUT.badge_y_offset) as f32;
    let r = GRID_LAYOUT.badge_radius;
    let navy = Color::rgb(palette::BACKGROUND);

    canvas.fill(Shape::circle((bx, by), r + GRID_LAYOUT.badge_surround_pad), navy);
    match badge {
        TileBadge::None => {}
        TileBadge::Running => {
            canvas.fill(Shape::circle((bx, by), r), Color::rgb(palette::MINT));
        }
        TileBadge::Pending => {
            canvas.fill(Shape::circle((bx, by), r), Color::rgb(palette::BLUE));
            // Clock hands inside the blue badge.
            canvas.stroke(
                Shape::line(&[(bx, by - 5.0), (bx, by), (bx + 4.0, by + 2.0)]),
                2.0,
                navy,
            );
        }
        TileBadge::Alert(tone) => {
            canvas.fill(Shape::circle((bx, by), r), Color::rgb(tone.color()));
            // Exclamation mark inside the amber/red badge.
            canvas.fill(Shape::rectangle((bx - 1.2, by - 5.5), (2.4, 6.5), 1.0), navy);
            canvas.fill(Shape::circle((bx, by + 4.2), 1.4), navy);
        }
    }
}

fn draw_info_row(canvas: &mut Canvas, row: &InfoRowView) {
    let a = APP_INFO_LAYOUT;
    let middle = (row.y + a.middle_baseline_offset) as f32;

    let has_controls =
        row.stop != InfoRowStop::None || row.on_boot.is_some() || row.on_ignition.is_some();
    let name_baseline =
        if has_controls { (row.y + a.name_upper_baseline_offset) as f32 } else { middle };
    let name_style = TextStyle::new(a.name_font_size, Color::rgb(palette::PRIMARY)).on_baseline();
    let name = ellipsize(&row.name, &name_style, a.name_max_width as f32);
    canvas.text(&name, (a.name_x as f32, name_baseline), &name_style);

    draw_stop_control(canvas, row.y, row.stop, row.stop_slot());
    for (trigger, view, slot) in row.switches() {
        draw_switch(canvas, row.y, trigger, view, slot);
    }

    let divider =
        Rect { x: a.divider_x, y: a.divider_y_offset, width: 1, height: a.divider_height };
    fill_rect(canvas, divider.down(row.y), 0.0, Color::rgb(palette::RULE));
    draw_row_status(canvas, row);

    let tone = if row.channel_enabled() { ChannelTone::Closed } else { ChannelTone::Locked };
    draw_channel_field(canvas, row.y, row.channel, tone);

    let version_style = TextStyle::new(a.version_font_size, Color::rgb(palette::PRIMARY))
        .align(Align::Center)
        .on_baseline();
    let version = ellipsize(&row.version, &version_style, a.version_max_width as f32);
    canvas.text(&version, (a.version_center_x as f32, middle), &version_style);
    if let Some(revert) = &row.revert {
        draw_revert(canvas, row.y, revert);
    }

    let separator =
        Rect { x: a.separator_x, y: row.y + a.row_height - 1, width: a.separator_width, height: 1 };
    fill_rect(canvas, separator, 0.0, Color::rgb(palette::SEPARATOR));
}

fn draw_stop_control(canvas: &mut Canvas, row_y: i32, stop: InfoRowStop, slot: StopSlot) {
    let a = APP_INFO_LAYOUT;
    let button = Rect {
        x: slot.x,
        y: row_y + a.controls_top_offset,
        width: slot.width,
        height: a.controls_height,
    };
    let baseline = (row_y + a.stop_baseline_offset) as f32;
    match stop {
        InfoRowStop::None => {}
        InfoRowStop::Stop => {
            let cyan = Color::rgb(palette::BLUE);
            fill_rect(canvas, button, a.stop_radius, Color::rgb(palette::STOP_BG));
            let icon = Rect {
                x: slot.icon_x,
                y: row_y + a.stop_icon_top_offset,
                width: a.stop_icon_size,
                height: a.stop_icon_size,
            };
            fill_rect(canvas, icon, a.stop_icon_radius, cyan);
            let style = TextStyle::new(a.stop_font_size, cyan).align(Align::Center).on_baseline();
            canvas.text("Stop", (slot.label_center_x as f32, baseline), &style);
        }
        InfoRowStop::Stopping => {
            let label = "Stopping\u{2026}";
            let style = |size| {
                TextStyle::new(size, Color::rgb(palette::SECONDARY))
                    .align(Align::Center)
                    .on_baseline()
            };
            let natural = style(a.stopping_font_size).width(label);
            let fit = (slot.width as f32 / natural).min(1.0);
            canvas.text(
                label,
                (button.center_x() as f32, baseline),
                &style(a.stopping_font_size * fit),
            );
        }
    }
}

fn draw_switch(
    canvas: &mut Canvas,
    row_y: i32,
    trigger: AutostartTrigger,
    view: SwitchView,
    slot: SwitchSlot,
) {
    let a = APP_INFO_LAYOUT;
    let label = match trigger {
        AutostartTrigger::Boot => "On boot",
        AutostartTrigger::Ignition => "On ignition",
    };
    let (enabled, label_color, track, knob) = match view {
        SwitchView::Active { enabled: true } => {
            (true, palette::PRIMARY, palette::BLUE, palette::BACKGROUND)
        }
        SwitchView::Active { enabled: false } => {
            (false, palette::PRIMARY, palette::RULE, palette::SECONDARY)
        }
        // Safe mode: the saved choice stays visible in muted colours.
        SwitchView::Disabled { enabled: true } => {
            (true, palette::MUTED_LABEL, palette::MUTED_LINE, palette::BACKGROUND)
        }
        SwitchView::Disabled { enabled: false } => {
            (false, palette::MUTED_LABEL, palette::RULE, palette::MUTED_LABEL)
        }
    };
    let style = TextStyle::new(slot.label_font_size, Color::rgb(label_color))
        .align(Align::Center)
        .on_baseline();
    let baseline = (row_y + a.switch_label_baseline_offset) as f32;
    canvas.text(label, (slot.center_x as f32, baseline), &style);

    let center_y = row_y + a.switch_center_offset;
    let track_rect = Rect {
        x: slot.center_x - a.switch_track_width / 2,
        y: center_y - a.switch_track_height / 2,
        width: a.switch_track_width,
        height: a.switch_track_height,
    };
    fill_rect(canvas, track_rect, a.switch_track_height as f32 / 2.0, Color::rgb(track));
    let dx = if enabled { a.switch_knob_dx } else { -a.switch_knob_dx };
    canvas.fill(
        Shape::circle(((slot.center_x + dx) as f32, center_y as f32), a.switch_knob_radius),
        Color::rgb(knob),
    );
}

/// Draws the `"Status"` cell. Its button is grey while another operation runs.
fn draw_row_status(canvas: &mut Canvas, row: &InfoRowView) {
    let a = APP_INFO_LAYOUT;
    let cell = a.status.down(row.y);
    let text = |canvas: &mut Canvas, text: &str, size: f32, baseline: i32, color: u32| {
        let style = TextStyle::new(size, Color::rgb(color)).align(Align::Center).on_baseline();
        let text = ellipsize(text, &style, cell.width as f32);
        canvas.text(&text, (cell.center_x() as f32, (row.y + baseline) as f32), &style);
    };
    let button = Color::rgb(palette::HEADER_BG);
    let (label_color, version_color) = if row.action_enabled {
        (palette::BLUE, palette::PRIMARY)
    } else {
        (palette::SECONDARY, palette::SECONDARY)
    };
    match &row.action {
        InfoRowAction::Blank => {}
        InfoRowAction::UpToDate => {
            let (size, baseline) = (a.status_font_size, a.middle_baseline_offset);
            text(canvas, "Up to date", size, baseline, palette::SECONDARY);
        }
        InfoRowAction::Update(version) => {
            fill_rect(canvas, cell, a.cell_radius, button);
            let (size, baseline) = (a.action_font_size, a.action_baseline_offset);
            text(canvas, "Update", size, baseline, label_color);
            let (size, baseline) = (a.action_version_font_size, a.action_version_baseline_offset);
            text(canvas, version, size, baseline, version_color);
        }
        InfoRowAction::Install => {
            fill_rect(canvas, cell, a.cell_radius, button);
            text(canvas, "Install", a.action_font_size, a.middle_baseline_offset, label_color);
        }
        InfoRowAction::Progress { label, percent: None } => {
            let size = a.progress_label_font_size;
            text(canvas, label, size, a.middle_baseline_offset, palette::BLUE);
        }
        InfoRowAction::Progress { label, percent: Some(percent) } => {
            let percent = i32::from(*percent).min(100);
            let (size, baseline) = (a.progress_label_font_size, a.action_baseline_offset);
            text(canvas, label, size, baseline, palette::BLUE);
            let (size, baseline) = (a.action_version_font_size, a.progress_percent_baseline_offset);
            text(canvas, &format!("{percent}%"), size, baseline, palette::PRIMARY);
            let track = a.progress_bar.down(row.y);
            let done = Rect { width: track.width * percent / 100, ..track };
            let radius = track.height as f32 / 2.0;
            fill_rect(canvas, track, radius, Color::rgb(palette::RULE));
            if done.width > 0 {
                fill_rect(canvas, done, radius, Color::rgb(palette::BLUE));
            }
        }
    }
}

/// How a release channel field looks.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ChannelTone {
    Closed,
    /// Its menu is open.
    Open,
    /// The row's app is being exchanged.
    Locked,
}

fn draw_channel_field(canvas: &mut Canvas, row_y: i32, channel: Channel, tone: ChannelTone) {
    let a = APP_INFO_LAYOUT;
    let (background, text_color) = match tone {
        ChannelTone::Closed => (palette::HEADER_BG, palette::PRIMARY),
        ChannelTone::Open => (palette::OPEN_BG, palette::PRIMARY),
        ChannelTone::Locked => (palette::LOCKED_BG, palette::SECONDARY),
    };
    fill_rect(canvas, a.channel.down(row_y), a.channel_radius, Color::rgb(background));
    let style = TextStyle::new(a.channel_font_size, Color::rgb(text_color)).on_baseline();
    canvas.text(
        channel.label(),
        (a.channel_text_x as f32, (row_y + a.middle_baseline_offset) as f32),
        &style,
    );
    // The arrow points to where the menu goes: down to open, up to close.
    let dy = match tone {
        ChannelTone::Closed => 3.5,
        ChannelTone::Open => -3.5,
        ChannelTone::Locked => return,
    };
    let cx = a.channel_arrow_center_x as f32;
    let cy = (row_y + a.channel_arrow_center_offset) as f32;
    canvas.stroke(
        Shape::line(&[(cx - 7.0, cy - dy), (cx, cy + dy), (cx + 7.0, cy - dy)]),
        2.5,
        Color::rgb(palette::BLUE),
    );
}

/// Shades the page and draws the field and the menu of the row that is being changed.
fn draw_channel_menu(canvas: &mut Canvas, menu: &ChannelMenuView) {
    let a = APP_INFO_LAYOUT;
    let page = Rect { x: 0, y: 0, width: LAYOUT.width, height: LAYOUT.height };
    let shade = Color::rgb(palette::MENU_SHADE);
    fill_rect(canvas, page, 0.0, shade.alpha(a.menu_shade_alpha));
    draw_channel_field(canvas, menu.row_y, menu.current, ChannelTone::Open);

    let frame = menu.frame();
    let border = a.menu_border;
    let margin_radius = a.menu_radius + a.menu_margin as f32;
    let margin_color = Color::rgb(palette::MENU_MARGIN);
    fill_rect(canvas, frame.grown(a.menu_margin), margin_radius, margin_color);
    fill_rect(canvas, frame, a.menu_radius, Color::rgb(palette::BLUE));
    let inner_radius = a.menu_radius - border as f32;
    fill_rect(canvas, frame.grown(-border), inner_radius, Color::rgb(palette::MENU_BG));

    for (channel, top) in menu.items() {
        if top > frame.y {
            let rule = Rect {
                x: frame.x + a.menu_rule_inset,
                y: top,
                width: frame.width - 2 * a.menu_rule_inset,
                height: 1,
            };
            fill_rect(canvas, rule, 0.0, Color::rgb(palette::MENU_RULE));
        }
        let is_current = channel == menu.current;
        let color = Color::rgb(if is_current { palette::BLUE } else { palette::PRIMARY });
        let style = TextStyle::new(a.channel_font_size, color).on_baseline();
        let baseline = (top + a.menu_baseline_offset) as f32;
        canvas.text(channel.label(), (a.channel_text_x as f32, baseline), &style);
        if is_current {
            let cx = a.menu_check_center_x as f32;
            let cy = (top + a.menu_item_height / 2) as f32;
            canvas.stroke(
                Shape::line(&[(cx - 9.0, cy), (cx - 3.0, cy + 6.0), (cx + 9.0, cy - 7.0)]),
                2.5,
                color,
            );
        }
    }
}

fn draw_revert(canvas: &mut Canvas, row_y: i32, revert: &InfoRevertView) {
    let a = APP_INFO_LAYOUT;
    let cell = a.revert.down(row_y);
    let col = Color::rgb(if revert.enabled { palette::SECONDARY } else { palette::MUTED_LABEL });
    let cx = cell.center_x() as f32;
    draw_revert_icon(canvas, cx, (row_y + a.revert_icon_center_offset) as f32, col);
    let style = TextStyle::new(a.revert_version_font_size, col).align(Align::Center).on_baseline();
    let version = ellipsize(&revert.version, &style, cell.width as f32);
    canvas.text(&version, (cx, (row_y + a.revert_version_baseline_offset) as f32), &style);
}

fn fill_rect(canvas: &mut Canvas, rect: Rect, corner: f32, color: Color) {
    canvas.fill(
        Shape::rectangle(
            (rect.x as f32, rect.y as f32),
            (rect.width as f32, rect.height as f32),
            corner,
        ),
        color,
    );
}

fn draw_revert_icon(canvas: &mut Canvas, cx: f32, cy: f32, col: Color) {
    let (bend_x, r) = (cx + 6.0, 7.0);
    let left = cx - 11.0;
    canvas.stroke(Shape::line(&[(left, cy - r), (bend_x, cy - r)]), 2.5, col);
    canvas.stroke(Shape::arc((bend_x, cy), r, 270.0, 180.0), 2.5, col);
    canvas.stroke(Shape::line(&[(bend_x, cy + r), (cx - 3.0, cy + r)]), 2.5, col);
    canvas.stroke(
        Shape::line(&[(left + 7.0, cy - 2.0 * r), (left, cy - r), (left + 7.0, cy)]),
        2.5,
        col,
    );
}

/// Ellipsizes `text` with `"…"` so its rendered width fits within `max_width`.
pub fn ellipsize(text: &str, style: &TextStyle, max_width: f32) -> String {
    if style.width(text) <= max_width {
        return text.to_owned();
    }
    let ellipsis = "\u{2026}";
    let ell_w = style.width(ellipsis);
    if ell_w >= max_width {
        return ellipsis.to_owned();
    }
    let mut out = String::new();
    for ch in text.chars() {
        out.push(ch);
        if style.width(&out) + ell_w > max_width {
            out.pop();
            break;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out.push('\u{2026}');
    out
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use nac_draw::CpuRenderer;

    use super::*;
    use crate::launcher::{Event, Launcher, Memory};
    use crate::manifest::{AppKind, AppManifest};
    use crate::settings::LauncherSettings;

    #[test]
    fn renders_empty_grid_and_app_info_pages_to_800x425_argb8888() {
        let mut renderer = CpuRenderer::new();
        let mut picture = Picture::new();
        let icons = BTreeMap::new();
        let mut buf = vec![0u8; (LAYOUT.width * LAYOUT.height * 4) as usize];

        let empty = Launcher::new(Vec::new(), LauncherSettings::default(), Memory::default(), true);
        draw_page(&empty.page(), &icons, &mut picture);
        renderer.render_argb8888(&picture, &mut buf).unwrap();
        assert!(buf.iter().any(|&b| b != 0));

        let apps = vec![AppManifest {
            id: AppId::parse("van-diesel").unwrap(),
            version: crate::manifest::AppVersion::parse("0.2.0").unwrap(),
            name: "Van Diesel With A Very Long Title That Must Ellipsize Cleanly".to_owned(),
            icon: None,
            program: "van-diesel".to_owned(),
            kind: AppKind::Top,
            on_boot: false,
            on_ignition: true,
            dir: PathBuf::from("/mnt/mmc_ovip_rw/apps/van-diesel-0.2.0.app"),
        }];
        let mut populated =
            Launcher::new(apps, LauncherSettings::default(), Memory::default(), true);
        draw_page(&populated.page(), &icons, &mut picture);
        renderer.render_argb8888(&picture, &mut buf).unwrap();

        populated.handle(Event::Visible(true), Duration::from_secs(10));
        populated.handle(Event::TouchDown { x: 700, y: 400 }, Duration::from_secs(11));
        populated.handle(Event::TouchUp { x: 700, y: 400 }, Duration::from_secs(11));
        assert_eq!(populated.page().screen(), Screen::AppInfo);
        draw_page(&populated.page(), &icons, &mut picture);
        renderer.render_argb8888(&picture, &mut buf).unwrap();
    }
}
