//! Renders a [`Page`] onto a `nac-draw` [`Picture`] matching `nac-launcher-art/01-page`.
//!
//! All coordinates, palette colours, and typography come from [`crate::layout::LAYOUT`]. Long
//! user-provided app names and status strings are ellipsized using [`TextStyle::width`].

use std::collections::BTreeMap;

use nac_draw::{Align, Canvas, Color, Image, Picture, Shape, TextStyle};

use crate::layout::{LAYOUT, Page, RowView, SwitchView, palette};
use crate::manifest::AppId;

/// Records the `800×425` launcher page into `picture`.
pub fn draw_page(page: &Page, icons: &BTreeMap<AppId, Image>, picture: &mut Picture) {
    let w = LAYOUT.width as u32;
    let h = LAYOUT.height as u32;
    picture.record(w, h, |canvas| {
        // 1. Background (#101827).
        canvas.fill(
            Shape::rectangle((0.0, 0.0), (LAYOUT.width as f32, LAYOUT.height as f32), 0.0),
            Color::rgb(palette::BACKGROUND),
        );

        // 2. List rows (or empty state).
        if page.rows.is_empty() {
            draw_empty_state(canvas);
        } else {
            for row in &page.rows {
                if row.y + LAYOUT.row_height <= LAYOUT.list_top || row.y >= LAYOUT.list_bottom {
                    continue;
                }
                draw_row(canvas, row, icons.get(&row.id));
            }
        }

        // 3. Opaque header masks any top-clipped scrolled row.
        draw_header(canvas, page);

        // 4. Opaque bottom band (60 px) masks any bottom-clipped scrolled row and holds page count.
        draw_footer(canvas, page);

        // 5. Scrollbar (only when > 4 apps).
        if let Some(sb) = page.scrollbar {
            canvas.fill(
                Shape::rectangle(
                    (LAYOUT.scroll_track_x as f32, LAYOUT.scroll_track_y as f32),
                    (LAYOUT.scroll_track_width as f32, LAYOUT.scroll_track_height as f32),
                    2.5,
                ),
                Color::rgb(palette::RULE),
            );
            canvas.fill(
                Shape::rectangle(
                    (LAYOUT.scroll_track_x as f32, sb.thumb_y as f32),
                    (LAYOUT.scroll_track_width as f32, sb.thumb_height as f32),
                    2.5,
                ),
                Color::rgb(palette::BLUE),
            );
        }
    });
}

fn draw_header(canvas: &mut Canvas, page: &Page) {
    canvas.fill(
        Shape::rectangle((0.0, 0.0), (LAYOUT.width as f32, LAYOUT.header_height as f32), 0.0),
        Color::rgb(palette::HEADER_BG),
    );
    canvas.fill(
        Shape::rectangle((0.0, (LAYOUT.header_height - 1) as f32), (LAYOUT.width as f32, 1.0), 0.0),
        Color::rgb(palette::RULE),
    );

    let title_style = TextStyle::new(24.0, Color::rgb(page.header_tone.color())).on_baseline();
    let title = ellipsize(&page.header_text, &title_style, 520.0);
    canvas.text(&title, (24.0, 30.0), &title_style);

    if page.show_autostart_column {
        let col_style =
            TextStyle::new(21.0, Color::rgb(palette::SECONDARY)).align(Align::Center).on_baseline();
        canvas.text("Autostart", (676.0, 30.0), &col_style);
    }
}

fn draw_footer(canvas: &mut Canvas, page: &Page) {
    let footer_h = (LAYOUT.height - LAYOUT.list_bottom) as f32;
    canvas.fill(
        Shape::rectangle((0.0, LAYOUT.list_bottom as f32), (LAYOUT.width as f32, footer_h), 0.0),
        Color::rgb(palette::BACKGROUND),
    );
    if let Some(sb) = page.scrollbar {
        let count = format!("{}\u{2013}{} of {}", sb.first_visible, sb.last_visible, sb.total);
        let style =
            TextStyle::new(20.0, Color::rgb(palette::SECONDARY)).align(Align::Center).on_baseline();
        canvas.text(
            &count,
            (LAYOUT.page_count_center_x as f32, LAYOUT.page_count_baseline as f32),
            &style,
        );
    }
}

fn draw_empty_state(canvas: &mut Canvas) {
    // 2x2 grid starting at (369, 141), 26 px squares, radius 5, pitch 36, last square blue.
    let origin_x = 369.0;
    let origin_y = 141.0;
    let size = 26.0;
    let pitch = 36.0;
    let radius = 5.0;
    for r in 0..2 {
        for c in 0..2 {
            let color = if r == 1 && c == 1 {
                Color::rgb(palette::BLUE)
            } else {
                Color::rgb(palette::RULE)
            };
            canvas.fill(
                Shape::rectangle(
                    (origin_x + (c as f32) * pitch, origin_y + (r as f32) * pitch),
                    (size, size),
                    radius,
                ),
                color,
            );
        }
    }
    let style =
        TextStyle::new(28.0, Color::rgb(palette::PRIMARY)).align(Align::Center).on_baseline();
    canvas.text("No apps installed", (400.0, 248.0), &style);
}

fn draw_row(canvas: &mut Canvas, row: &RowView, icon: Option<&Image>) {
    let y = row.y as f32;

    if let Some(img) = icon {
        canvas.image(
            img,
            (LAYOUT.icon_x as f32, y + LAYOUT.icon_y_offset as f32),
            (LAYOUT.icon_size as f32, LAYOUT.icon_size as f32),
        );
    } else {
        // Subtle placeholder square when an app has no icon.png.
        canvas.fill(
            Shape::rectangle(
                (LAYOUT.icon_x as f32, y + LAYOUT.icon_y_offset as f32),
                (LAYOUT.icon_size as f32, LAYOUT.icon_size as f32),
                8.0,
            ),
            Color::rgb(palette::RULE),
        );
    }

    let max_w = LAYOUT.text_max_width as f32;
    let name_style = TextStyle::new(28.0, Color::rgb(palette::PRIMARY)).on_baseline();
    let name = ellipsize(&row.name, &name_style, max_w);
    canvas.text(&name, (LAYOUT.text_x as f32, y + LAYOUT.name_baseline_offset as f32), &name_style);

    let status_style = TextStyle::new(21.0, Color::rgb(row.status_tone.color())).on_baseline();
    let status = ellipsize(&row.status, &status_style, max_w);
    canvas.text(
        &status,
        (LAYOUT.text_x as f32, y + LAYOUT.status_baseline_offset as f32),
        &status_style,
    );

    if let Some(switch) = row.switch {
        draw_switch(canvas, y, switch);
    }

    canvas.fill(
        Shape::rectangle(
            (LAYOUT.separator_x as f32, y + (LAYOUT.row_height - 1) as f32),
            (LAYOUT.separator_width as f32, 1.0),
            0.0,
        ),
        Color::rgb(palette::SEPARATOR),
    );
}

fn draw_switch(canvas: &mut Canvas, row_y: f32, switch: SwitchView) {
    let label_y = row_y + LAYOUT.switch_label_baseline_offset as f32;
    let line_y = row_y + LAYOUT.switch_underline_y_offset as f32;
    let w = LAYOUT.switch_underline_width as f32;

    let (off_label_col, on_label_col, off_line_col, on_line_col, off_h, on_h) = match switch {
        SwitchView::Off => (
            palette::PRIMARY,
            palette::SECONDARY,
            palette::BLUE,
            palette::BLUE,
            LAYOUT.switch_active_height as f32,
            LAYOUT.switch_inactive_height as f32,
        ),
        SwitchView::On => (
            palette::SECONDARY,
            palette::PRIMARY,
            palette::BLUE,
            palette::BLUE,
            LAYOUT.switch_inactive_height as f32,
            LAYOUT.switch_active_height as f32,
        ),
        SwitchView::Disabled => (
            palette::MUTED_LABEL,
            palette::MUTED_LABEL,
            palette::MUTED_LINE,
            palette::MUTED_LINE,
            LAYOUT.switch_inactive_height as f32,
            LAYOUT.switch_inactive_height as f32,
        ),
    };

    let off_style =
        TextStyle::new(24.0, Color::rgb(off_label_col)).align(Align::Center).on_baseline();
    canvas.text("OFF", (LAYOUT.switch_off_center_x as f32, label_y), &off_style);

    let on_style =
        TextStyle::new(24.0, Color::rgb(on_label_col)).align(Align::Center).on_baseline();
    canvas.text("ON", (LAYOUT.switch_on_center_x as f32, label_y), &on_style);

    canvas.fill(
        Shape::rectangle((LAYOUT.switch_off_start_x as f32, line_y), (w, off_h), 0.0),
        Color::rgb(off_line_col),
    );
    canvas.fill(
        Shape::rectangle((LAYOUT.switch_on_start_x as f32, line_y), (w, on_h), 0.0),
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

    use nac_draw::CpuRenderer;

    use super::*;
    use crate::launcher::{Launcher, Memory};
    use crate::manifest::{AppKind, AppManifest};

    #[test]
    fn renders_empty_and_populated_pages_to_800x425_argb8888() {
        let mut renderer = CpuRenderer::new();
        let mut picture = Picture::new();
        let icons = BTreeMap::new();
        let mut buf = vec![0u8; (LAYOUT.width * LAYOUT.height * 4) as usize];

        let empty = Launcher::new(Vec::new(), BTreeMap::new(), Memory::default(), true);
        draw_page(&empty.page(), &icons, &mut picture);
        renderer.render_argb8888(&picture, &mut buf).unwrap();
        assert!(buf.iter().any(|&b| b != 0));

        let apps = vec![AppManifest {
            id: AppId::parse("van-diesel").unwrap(),
            version: crate::manifest::AppVersion::parse("0.2.0").unwrap(),
            name: "Van Diesel With A Very Long Title That Must Be Ellipsized Cleanly".to_owned(),
            icon: None,
            program: "van-diesel".to_owned(),
            kind: AppKind::Top,
            on_boot: false,
            on_ignition: true,
            dir: PathBuf::from("/mnt/mmc_ovip_rw/apps/van-diesel-0.2.0.app"),
        }];
        let populated = Launcher::new(apps, BTreeMap::new(), Memory::default(), true);
        draw_page(&populated.page(), &icons, &mut picture);
        renderer.render_argb8888(&picture, &mut buf).unwrap();
    }
}
