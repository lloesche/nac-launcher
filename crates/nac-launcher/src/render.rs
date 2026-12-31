//! Renders a [`Page`] (`07-grid` or `08-app-info`) onto a `nac-draw` [`Picture`].
//!
//! All coordinates, palette colours, corner radii, and typography come from [`crate::layout`].
//! Long user-provided app names and status messages are ellipsized using [`TextStyle::width`].

use std::collections::BTreeMap;

use nac_draw::{Align, Canvas, Color, Image, Picture, Shape, TextStyle};

use crate::layout::{
    APP_INFO_LAYOUT, EMPTY_STATE_LAYOUT, GRID_LAYOUT, HeaderTone, InfoRevertView, InfoRowAction,
    InfoRowStop, InfoRowView, LAYOUT, Page, PageContent, Screen, SwitchView, TileBadge, TileView,
    palette,
};
use crate::manifest::AppId;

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
        let list_top = page.screen().metrics().header_height;
        match &page.content {
            PageContent::Grid(tiles) => {
                if tiles.is_empty() {
                    draw_empty_state(canvas);
                } else {
                    for tile in tiles {
                        if tile.y + GRID_LAYOUT.row_height <= list_top
                            || tile.y >= LAYOUT.list_bottom
                        {
                            continue;
                        }
                        draw_tile(canvas, tile, icons.get(&tile.id));
                    }
                }
            }
            PageContent::AppInfo(info) => {
                if info.rows.is_empty() {
                    draw_empty_state(canvas);
                } else {
                    for row in &info.rows {
                        if row.y + APP_INFO_LAYOUT.row_height <= list_top
                            || row.y >= LAYOUT.list_bottom
                        {
                            continue;
                        }
                        draw_info_row(canvas, row, info.busy);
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
            // On "App info", warnings appear centered in the footer (matching 08-app-info/safe),
            // so the header always keeps its title and "On boot" / "On ignition" column headings.
            let title_style =
                TextStyle::new(LAYOUT.header_title_font_size, Color::rgb(palette::BLUE))
                    .on_baseline();
            canvas.text(
                "App info",
                (LAYOUT.header_title_x as f32, APP_INFO_LAYOUT.header_title_baseline),
                &title_style,
            );
            let col_style = TextStyle::new(
                APP_INFO_LAYOUT.column_header_font_size,
                Color::rgb(palette::PRIMARY),
            )
            .align(Align::Center)
            .on_baseline();
            let half = APP_INFO_LAYOUT.switch_half_width;
            canvas.text(
                "On boot",
                (
                    (APP_INFO_LAYOUT.boot_switch_x + half) as f32,
                    APP_INFO_LAYOUT.column_header_baseline,
                ),
                &col_style,
            );
            canvas.text(
                "On ignition",
                (
                    (APP_INFO_LAYOUT.ignition_switch_x + half) as f32,
                    APP_INFO_LAYOUT.column_header_baseline,
                ),
                &col_style,
            );
            if let PageContent::AppInfo(info) = &page.content {
                draw_check_updates_button(canvas, &info.check_label, info.check_enabled);
            }
        }
    }
}

fn draw_check_updates_button(canvas: &mut Canvas, label: &str, enabled: bool) {
    let a = APP_INFO_LAYOUT;
    canvas.fill(
        Shape::rectangle(
            (a.check_btn_x as f32, a.check_divider_y as f32),
            (1.0, a.check_divider_height as f32),
            0.0,
        ),
        Color::rgb(palette::RULE),
    );
    let col = Color::rgb(if enabled { palette::BLUE } else { palette::SECONDARY });
    draw_refresh_icon(canvas, a.check_icon_cx, a.check_icon_cy, col);
    let style = TextStyle::new(a.check_text_font_size, col).align(Align::Center).on_baseline();
    canvas.text(label, (a.check_text_center_x as f32, a.check_text_baseline), &style);
}

fn draw_refresh_icon(canvas: &mut Canvas, cx: f32, cy: f32, col: Color) {
    let r = 9.0;
    // Upper and lower circular arcs with small arrowheads.
    canvas.stroke(Shape::arc((cx, cy), r, 210.0, 120.0), 2.0, col);
    canvas.stroke(Shape::arc((cx, cy), r, 30.0, 120.0), 2.0, col);
    canvas.stroke(
        Shape::line(&[(cx + 4.5, cy - 8.5), (cx + 8.5, cy - 4.5), (cx + 3.5, cy - 4.0)]),
        2.0,
        col,
    );
    canvas.stroke(
        Shape::line(&[(cx - 4.5, cy + 8.5), (cx - 8.5, cy + 4.5), (cx - 3.5, cy + 4.0)]),
        2.0,
        col,
    );
}

fn draw_footer(canvas: &mut Canvas, page: &Page) {
    let footer_h = (LAYOUT.height - LAYOUT.list_bottom) as f32;
    canvas.fill(
        Shape::rectangle((0.0, LAYOUT.list_bottom as f32), (LAYOUT.width as f32, footer_h), 0.0),
        Color::rgb(palette::BACKGROUND),
    );

    match page.screen() {
        Screen::Grid => {
            canvas.fill(
                Shape::rectangle(
                    (LAYOUT.footer_rule_x as f32, LAYOUT.list_bottom as f32),
                    (LAYOUT.footer_rule_width as f32, 1.0),
                    0.0,
                ),
                Color::rgb(palette::RULE),
            );
            if let Some(sb) = page.scrollbar {
                let count =
                    format!("{}\u{2013}{} of {}", sb.first_visible, sb.last_visible, sb.total);
                let style =
                    TextStyle::new(LAYOUT.page_count_font_size, Color::rgb(palette::SECONDARY))
                        .align(Align::Center)
                        .on_baseline();
                canvas.text(
                    &count,
                    (LAYOUT.page_count_center_x as f32, LAYOUT.page_count_baseline as f32),
                    &style,
                );
            }

            // Bottom-right "App info" button ([610, 365, 190, 60]): vertical divider, info icon,
            // and "App info" label.
            draw_footer_corner_button(canvas, "App info", draw_info_icon);
        }
        Screen::AppInfo => {
            let footer_notice: Option<(&str, u32)> = if page.header_tone != HeaderTone::Normal {
                Some((page.header_text.as_str(), page.header_tone.color()))
            } else if let PageContent::AppInfo(info) = &page.content {
                info.footer_notice.as_ref().map(|n| {
                    (n.text.as_str(), if n.is_error { palette::AMBER } else { palette::SECONDARY })
                })
            } else {
                None
            };
            if let Some((text, color)) = footer_notice {
                let style = TextStyle::new(LAYOUT.page_count_font_size, Color::rgb(color))
                    .align(Align::Center)
                    .on_baseline();
                let msg = ellipsize(text, &style, 500.0);
                canvas.text(&msg, (345.0, APP_INFO_LAYOUT.footer_baseline as f32), &style);
            } else if let Some(sb) = page.scrollbar {
                let count =
                    format!("{}\u{2013}{} of {}", sb.first_visible, sb.last_visible, sb.total);
                let style =
                    TextStyle::new(LAYOUT.page_count_font_size, Color::rgb(palette::SECONDARY))
                        .align(Align::Center)
                        .on_baseline();
                canvas.text(
                    &count,
                    (LAYOUT.page_count_center_x as f32, APP_INFO_LAYOUT.footer_baseline as f32),
                    &style,
                );
            }
            // Visible way back to the grid in the same [610, 365, 190, 60] corner.
            draw_footer_corner_button(canvas, "Apps", draw_grid_icon);
        }
    }
}

fn draw_footer_corner_button(canvas: &mut Canvas, label: &str, draw_icon: fn(&mut Canvas)) {
    canvas.fill(
        Shape::rectangle(
            (LAYOUT.app_info_start_x as f32, LAYOUT.app_info_divider_y as f32),
            (1.0, LAYOUT.app_info_divider_height as f32),
            0.0,
        ),
        Color::rgb(palette::RULE),
    );
    draw_icon(canvas);
    let btn_style = TextStyle::new(LAYOUT.app_info_font_size, Color::rgb(palette::SECONDARY))
        .align(Align::Center)
        .on_baseline();
    canvas.text(
        label,
        (LAYOUT.app_info_text_center_x as f32, LAYOUT.app_info_baseline as f32),
        &btn_style,
    );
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

fn draw_info_row(canvas: &mut Canvas, row: &InfoRowView, busy: bool) {
    let y = row.y as f32;
    let max_w = APP_INFO_LAYOUT.text_max_width as f32;

    let name_style =
        TextStyle::new(APP_INFO_LAYOUT.name_font_size, Color::rgb(palette::PRIMARY)).on_baseline();
    let name = ellipsize(&row.name, &name_style, max_w);
    canvas.text(
        &name,
        (APP_INFO_LAYOUT.text_x as f32, y + APP_INFO_LAYOUT.name_baseline_offset as f32),
        &name_style,
    );

    let ver_style =
        TextStyle::new(APP_INFO_LAYOUT.version_font_size, Color::rgb(palette::SECONDARY))
            .on_baseline();
    let ver = ellipsize(&row.version, &ver_style, APP_INFO_LAYOUT.version_max_width as f32);
    canvas.text(
        &ver,
        (APP_INFO_LAYOUT.text_x as f32, y + APP_INFO_LAYOUT.version_baseline_offset as f32),
        &ver_style,
    );

    draw_stop_control(canvas, y, row.stop);

    if let Some(sw) = row.on_boot {
        draw_switch_pair(canvas, y, APP_INFO_LAYOUT.boot_switch_x, sw);
    }
    if let Some(sw) = row.on_ignition {
        draw_switch_pair(canvas, y, APP_INFO_LAYOUT.ignition_switch_x, sw);
    }

    // Subtle vertical divider separating switches from the right-hand update/revert columns.
    canvas.fill(
        Shape::rectangle(
            (
                APP_INFO_LAYOUT.action_divider_x as f32,
                y + APP_INFO_LAYOUT.action_divider_y_offset as f32,
            ),
            (1.0, APP_INFO_LAYOUT.action_divider_height as f32),
            0.0,
        ),
        Color::rgb(palette::RULE),
    );

    draw_info_row_actions(canvas, y, &row.action, row.action_enabled, row.revert.as_ref(), busy);

    let sep_y = (row.y + APP_INFO_LAYOUT.row_height - 1).min(APP_INFO_LAYOUT.separator_max_y);
    canvas.fill(
        Shape::rectangle(
            (APP_INFO_LAYOUT.separator_x as f32, sep_y as f32),
            (APP_INFO_LAYOUT.separator_width as f32, 1.0),
            0.0,
        ),
        Color::rgb(palette::SEPARATOR),
    );
}

fn draw_stop_control(canvas: &mut Canvas, row_y: f32, stop: InfoRowStop) {
    let a = APP_INFO_LAYOUT;
    match stop {
        InfoRowStop::None => {}
        InfoRowStop::Stop => {
            canvas.fill(
                Shape::rectangle(
                    (a.stop_x as f32, row_y + a.stop_top_offset as f32),
                    (a.stop_width as f32, a.stop_height as f32),
                    a.stop_radius,
                ),
                Color::rgb(palette::STOP_BG),
            );
            let cyan = Color::rgb(palette::BLUE);
            canvas.fill(
                Shape::rectangle(
                    (a.stop_icon_x as f32, row_y + a.stop_icon_y_offset as f32),
                    (a.stop_icon_size as f32, a.stop_icon_size as f32),
                    a.stop_icon_radius,
                ),
                cyan,
            );
            let style =
                TextStyle::new(a.stop_label_font_size, cyan).align(Align::Center).on_baseline();
            canvas.text(
                "Stop",
                (a.stop_label_center_x as f32, row_y + a.stop_label_baseline_offset as f32),
                &style,
            );
        }
        InfoRowStop::Stopping => {
            let style = TextStyle::new(a.stopping_font_size, Color::rgb(palette::SECONDARY))
                .align(Align::Center)
                .on_baseline();
            canvas.text(
                "Stopping\u{2026}",
                (a.stopping_center_x as f32, row_y + a.stopping_baseline_offset as f32),
                &style,
            );
        }
    }
}

fn draw_info_row_actions(
    canvas: &mut Canvas,
    row_y: f32,
    action: &InfoRowAction,
    action_enabled: bool,
    revert: Option<&InfoRevertView>,
    busy: bool,
) {
    let a = APP_INFO_LAYOUT;
    match action {
        InfoRowAction::Blank => {}
        InfoRowAction::UpToDate => {
            let col = Color::rgb(if busy { palette::MUTED_LABEL } else { palette::SECONDARY });
            let style = TextStyle::new(20.0, col).align(Align::Center).on_baseline();
            canvas.text("Up to date", (a.action_center_x as f32, row_y + 58.0), &style);
        }
        InfoRowAction::UpdateTo(ver) => {
            draw_action_button_bg(canvas, row_y, action_enabled);
            let alpha = if action_enabled { 1.0 } else { 0.45 };
            let top_style = TextStyle::new(21.0, Color::rgb(palette::BLUE).alpha(alpha))
                .align(Align::Center)
                .on_baseline();
            let ver_style = TextStyle::new(20.0, Color::rgb(palette::PRIMARY).alpha(alpha))
                .align(Align::Center)
                .on_baseline();
            canvas.text("Update to", (a.action_center_x as f32, row_y + 45.0), &top_style);
            let trimmed = ellipsize(ver, &ver_style, (a.action_width - 12) as f32);
            canvas.text(&trimmed, (a.action_center_x as f32, row_y + 72.0), &ver_style);
        }
        InfoRowAction::Install => {
            draw_action_button_bg(canvas, row_y, action_enabled);
            let alpha = if action_enabled { 1.0 } else { 0.45 };
            let style = TextStyle::new(22.0, Color::rgb(palette::BLUE).alpha(alpha))
                .align(Align::Center)
                .on_baseline();
            canvas.text("Install", (a.action_center_x as f32, row_y + 59.0), &style);
        }
        InfoRowAction::NeedsLauncher(min_ver) => {
            let col = Color::rgb(if busy { palette::MUTED_LABEL } else { palette::AMBER });
            let style = TextStyle::new(18.0, col).align(Align::Center).on_baseline();
            canvas.text("Needs launcher", (a.action_center_x as f32, row_y + 45.0), &style);
            let trimmed = ellipsize(min_ver, &style, (a.action_width - 8) as f32);
            canvas.text(&trimmed, (a.action_center_x as f32, row_y + 70.0), &style);
        }
        InfoRowAction::Progress { label, percent } => {
            let lbl_style =
                TextStyle::new(20.0, Color::rgb(palette::BLUE)).align(Align::Left).on_baseline();
            let base_y = row_y + a.progress_label_baseline_offset as f32;
            canvas.text(label, (a.progress_x as f32, base_y), &lbl_style);
            if let Some(pct) = *percent {
                let pct_style = TextStyle::new(20.0, Color::rgb(palette::PRIMARY))
                    .align(Align::Right)
                    .on_baseline();
                canvas.text(
                    &format!("{}%", pct.min(100)),
                    (a.progress_pct_x as f32, base_y),
                    &pct_style,
                );

                let bar_y = row_y + a.progress_bar_y_offset as f32;
                let bar_w = a.progress_width as f32;
                let bar_h = a.progress_bar_height as f32;
                canvas.fill(
                    Shape::rectangle(
                        (a.progress_x as f32, bar_y),
                        (bar_w, bar_h),
                        a.progress_bar_radius,
                    ),
                    Color::rgb(palette::RULE),
                );
                let fill_w = (bar_w * (pct.min(100) as f32) / 100.0).max(0.0);
                if fill_w > 0.0 {
                    canvas.fill(
                        Shape::rectangle(
                            (a.progress_x as f32, bar_y),
                            (fill_w, bar_h),
                            a.progress_bar_radius,
                        ),
                        Color::rgb(palette::BLUE),
                    );
                }
            }
            return;
        }
    }

    if let Some(rev) = revert {
        let col = if rev.enabled {
            Color::rgb(palette::SECONDARY)
        } else {
            Color::rgb(palette::MUTED_LABEL)
        };
        draw_revert_icon(
            canvas,
            a.revert_center_x as f32,
            row_y + a.revert_icon_y_offset as f32,
            col,
        );
        let style = TextStyle::new(20.0, col).align(Align::Center).on_baseline();
        let trimmed = ellipsize(&rev.version, &style, (a.revert_width - 8) as f32);
        canvas.text(
            &trimmed,
            (a.revert_center_x as f32, row_y + a.revert_version_baseline_offset as f32),
            &style,
        );
    }
}

fn draw_action_button_bg(canvas: &mut Canvas, row_y: f32, enabled: bool) {
    let a = APP_INFO_LAYOUT;
    let bg = Color::rgb(palette::HEADER_BG).alpha(if enabled { 1.0 } else { 0.5 });
    canvas.fill(
        Shape::rectangle(
            (a.action_x as f32, row_y + a.action_top_offset as f32),
            (a.action_width as f32, a.action_height as f32),
            a.action_radius,
        ),
        bg,
    );
}

fn draw_revert_icon(canvas: &mut Canvas, cx: f32, cy: f32, col: Color) {
    // Curved undo arrow matching 08-app-info.
    canvas.stroke(
        Shape::line(&[
            (cx - 8.0, cy - 3.0),
            (cx + 3.0, cy - 3.0),
            (cx + 7.5, cy - 0.5),
            (cx + 8.0, cy + 3.0),
            (cx + 6.0, cy + 6.5),
            (cx + 2.0, cy + 8.0),
            (cx - 4.0, cy + 8.0),
        ]),
        2.0,
        col,
    );
    canvas.stroke(
        Shape::line(&[(cx - 3.5, cy - 8.0), (cx - 8.5, cy - 3.0), (cx - 3.5, cy + 2.0)]),
        2.0,
        col,
    );
}

fn draw_switch_pair(canvas: &mut Canvas, row_y: f32, switch_x: i32, switch: SwitchView) {
    let half = APP_INFO_LAYOUT.switch_half_width;
    let on_start_x = switch_x + half;
    let label_y = row_y + APP_INFO_LAYOUT.switch_label_baseline_offset as f32;
    let line_y = row_y + APP_INFO_LAYOUT.switch_underline_y_offset as f32;
    let w = half as f32;
    let active_h = APP_INFO_LAYOUT.switch_active_height as f32;
    let inactive_h = APP_INFO_LAYOUT.switch_inactive_height as f32;

    let (enabled, muted) = match switch {
        SwitchView::Active { enabled } => (enabled, false),
        SwitchView::Disabled { enabled } => (enabled, true),
    };
    let (active_label, inactive_label, active_line, inactive_line) = if muted {
        (palette::PRIMARY, palette::MUTED_LABEL, palette::MUTED_LABEL, palette::MUTED_LINE)
    } else {
        (palette::PRIMARY, palette::SECONDARY, palette::BLUE, palette::BLUE)
    };
    let (off_label_col, on_label_col, off_line_col, on_line_col, off_h, on_h) = if enabled {
        (inactive_label, active_label, inactive_line, active_line, inactive_h, active_h)
    } else {
        (active_label, inactive_label, active_line, inactive_line, active_h, inactive_h)
    };

    let off_style =
        TextStyle::new(APP_INFO_LAYOUT.switch_label_font_size, Color::rgb(off_label_col))
            .align(Align::Center)
            .on_baseline();
    canvas.text("OFF", ((switch_x + half / 2) as f32, label_y), &off_style);

    let on_style = TextStyle::new(APP_INFO_LAYOUT.switch_label_font_size, Color::rgb(on_label_col))
        .align(Align::Center)
        .on_baseline();
    canvas.text("ON", ((on_start_x + half / 2) as f32, label_y), &on_style);

    canvas.fill(
        Shape::rectangle((switch_x as f32, line_y), (w, off_h), 0.0),
        Color::rgb(off_line_col),
    );
    canvas.fill(
        Shape::rectangle((on_start_x as f32, line_y), (w, on_h), 0.0),
        Color::rgb(on_line_col),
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
