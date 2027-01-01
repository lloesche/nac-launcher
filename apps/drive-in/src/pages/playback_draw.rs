//! Drawing for Drive-in's playback controls page (800×424 overlay screens).
//!
//! Draws only the UI overlay (or solid navy background on `Loading`, `Error`, `OnTop`, and wherever
//! `on_black` is set); the video frame itself is composited underneath by the GLES2
//! touchscreen renderer.

use nac_app::{Align, Canvas, Color, Shape, TextStyle};

use super::geometry::{HEIGHT, MIDDLE, Rect, WIDTH};
use super::icons::Icon;
use super::look;
use super::playback::{
    BACK_BUTTON, PlaybackInfo, PlaybackScreen, RESUME_BUTTON, RETRY_BUTTON, TRACK_LEFT,
    TRACK_RIGHT, TopStatus,
};

const PLAY_CENTER: (f32, f32) = (400.0, 365.0);
const PLAY_RADIUS: f32 = 34.0;
const TRACK_Y: f32 = 293.0;
const TRACK_H: f32 = 6.0;
const THUMB_R: f32 = 10.0;
const THUMB_Y: f32 = 296.0;
const SPINNER_CENTER: (f32, f32) = (400.0, 185.0);
const TOP_SPINNER_CENTER: (f32, f32) = (400.0, 143.0);
/// Which way the button moves the picture.
const UP: f32 = 1.0;
const DOWN: f32 = -1.0;
const TITLE_WIDTH: f32 = 690.0;
/// Beside the button that moves the picture.
const TITLE_WIDTH_WITH_TRANSFER: f32 = 440.0;

/// Draws the playback screen overlay into `canvas` (`800 × 424`).
pub fn draw(canvas: &mut Canvas, info: &PlaybackInfo, screen: &PlaybackScreen) {
    match screen {
        PlaybackScreen::Playing => {
            // Unobstructed picture: draw nothing on the UI overlay.
        }
        PlaybackScreen::Loading { frame } => {
            look::fill(canvas, Rect::new(0.0, 0.0, WIDTH, HEIGHT), look::BACKGROUND);
            draw_header(canvas, info);
            draw_spinner(canvas, SPINNER_CENTER, 22.0, *frame);
            canvas.text("Loading…", (MIDDLE, 259.0), &look::centred(27.0, look::PRIMARY));
        }
        PlaybackScreen::Buffering { frame } => {
            draw_veil(canvas, 0.64);
            canvas.still(draw_fades);
            draw_header(canvas, info);
            draw_spinner(canvas, SPINNER_CENTER, 22.0, *frame);
            canvas.text("Loading…", (MIDDLE, 259.0), &look::centred(27.0, look::PRIMARY));
        }
        PlaybackScreen::Controls { paused, loading, frame, pos_ms, duration_ms, moving } => {
            canvas.still(draw_fades);
            draw_titles(canvas, info, TITLE_WIDTH_WITH_TRANSFER);
            draw_transfer(canvas, "To top screen", UP, !moving);
            draw_timeline(canvas, *pos_ms, *duration_ms, true);
            if *loading {
                draw_spinner(canvas, PLAY_CENTER, 18.0, *frame);
            } else {
                draw_play_pause(canvas, *paused);
            }
        }
        PlaybackScreen::OnTop { status, frame, pos_ms, duration_ms } => {
            look::fill(canvas, Rect::new(0.0, 0.0, WIDTH, HEIGHT), look::BACKGROUND);
            draw_titles(canvas, info, TITLE_WIDTH_WITH_TRANSFER);
            draw_transfer(canvas, "To touchscreen", DOWN, true);
            let text = match status {
                TopStatus::Playing => "Playing on the top screen",
                TopStatus::Paused => "Paused on the top screen",
                TopStatus::Loading => "Loading on the top screen…",
            };
            canvas.text(text, (MIDDLE, 211.0), &look::centred(26.0, look::PRIMARY));
            let ready = *status != TopStatus::Loading;
            draw_timeline(canvas, *pos_ms, *duration_ms, ready);
            if ready {
                let paused = *status == TopStatus::Paused;
                draw_top_screen(canvas, paused);
                draw_play_pause(canvas, paused);
            } else {
                draw_spinner(canvas, TOP_SPINNER_CENTER, 22.0, *frame);
            }
        }
        PlaybackScreen::PhoneCall { pos_ms, duration_ms, on_black } => {
            draw_dimmed(canvas, *on_black);
            draw_header(canvas, info);
            draw_phone_icon(canvas, (MIDDLE, 152.0));
            canvas.text("Paused for a call", (MIDDLE, 215.0), &look::centred(29.0, look::PRIMARY));
            canvas.text(
                "Playback will resume when the call ends.",
                (MIDDLE, 250.0),
                &look::centred(22.0, look::PRIMARY),
            );
            draw_timeline(canvas, *pos_ms, *duration_ms, false);
        }
        PlaybackScreen::Resume { pos_ms, duration_ms, on_black } => {
            draw_dimmed(canvas, *on_black);
            draw_header(canvas, info);
            look::button(canvas, RESUME_BUTTON, "Resume", true);
            draw_timeline(canvas, *pos_ms, *duration_ms, false);
        }
        PlaybackScreen::Error { error } => {
            look::fill(canvas, Rect::new(0.0, 0.0, WIDTH, HEIGHT), look::BACKGROUND);
            draw_header(canvas, info);
            Icon::Films.draw(canvas, (MIDDLE, 134.0), look::ACCENT);
            draw_error_message(canvas, error.user_message());
            look::button(canvas, RETRY_BUTTON, "Try again", true);
        }
    }
}

fn draw_header(canvas: &mut Canvas, info: &PlaybackInfo) {
    draw_titles(canvas, info, TITLE_WIDTH);
}

/// The button that moves the picture to the other screen, [`UP`] or [`DOWN`].
fn draw_transfer(canvas: &mut Canvas, text: &str, direction: f32, enabled: bool) {
    let (icon_color, text_color) =
        if enabled { (look::ACCENT, look::PRIMARY) } else { (look::MUTED, look::MUTED) };
    canvas.place((565.0, 34.0), 0.0, |canvas| draw_transfer_icon(canvas, direction, icon_color));
    canvas.text(text, (593.0, 42.0), &look::label(20.0, text_color));
}

/// A screen with an arrow into it, 28 pixels. Downwards, it is the same turned over.
fn draw_transfer_icon(canvas: &mut Canvas, direction: f32, color: Color) {
    let y = |up: f32| up * direction;
    canvas.stroke(Shape::rectangle((-12.0, y(-4.7) - 7.3), (24.0, 14.6), 1.7), 1.7, color);
    canvas.stroke(Shape::line(&[(0.0, y(12.9)), (0.0, y(-4.3))]), 2.1, color);
    canvas.stroke(Shape::line(&[(-5.1, y(0.9)), (0.0, y(-4.3)), (5.1, y(0.9))]), 2.1, color);
}

fn draw_titles(canvas: &mut Canvas, info: &PlaybackInfo, width: f32) {
    Icon::Back.draw(canvas, BACK_BUTTON.centre(), look::PRIMARY);
    let title_style = look::label(23.0, look::PRIMARY);
    look::title(canvas, &info.title, (80.0, 30.0), width, &title_style);
    if let Some(sub) = &info.subtitle {
        let sub_style = look::label(19.0, look::SECONDARY);
        look::title(canvas, sub, (80.0, 57.0), width, &sub_style);
    }
}

/// Darkens the picture, or covers the page if there is none on this screen.
fn draw_dimmed(canvas: &mut Canvas, on_black: bool) {
    if on_black {
        look::fill(canvas, Rect::new(0.0, 0.0, WIDTH, HEIGHT), look::BACKGROUND);
    } else {
        draw_veil(canvas, 0.64);
        canvas.still(draw_fades);
    }
}

fn draw_veil(canvas: &mut Canvas, alpha: f32) {
    look::fill(canvas, Rect::new(0.0, 0.0, WIDTH, HEIGHT), look::BACKGROUND.alpha(alpha));
}

/// Top fade (`93% -> 0%` over `y = 0..138`) and bottom fade (`0% -> 94%` over `y = 200..424`).
/// Uses 2 px integer-snapped strips so the gradient is smooth with no visible steps.
fn draw_fades(canvas: &mut Canvas) {
    let fade_color = Color::rgb(0x0b1120);
    let mut y = 0usize;
    while y < 138 {
        let y1 = (y + 2).min(138);
        let t = 1.0 - (y as f32 + 1.0) / 138.0;
        let a = 0.93 * t * t;
        if a > 0.004 {
            look::fill(
                canvas,
                Rect::new(0.0, y as f32, WIDTH, (y1 - y) as f32),
                fade_color.alpha(a),
            );
        }
        y = y1;
    }
    let bot_span = HEIGHT as usize - 200;
    let mut y = 0usize;
    while y < bot_span {
        let y1 = (y + 2).min(bot_span);
        let t = (y as f32 + 1.0) / bot_span as f32;
        let a = 0.94 * t * t;
        if a > 0.004 {
            look::fill(
                canvas,
                Rect::new(0.0, (200 + y) as f32, WIDTH, (y1 - y) as f32),
                fade_color.alpha(a),
            );
        }
        y = y1;
    }
}

/// Centers one line at baseline 200, or wraps onto two lines at baselines 184 and 217 (max 680 px).
fn draw_error_message(canvas: &mut Canvas, message: &str) {
    const MAX_W: f32 = 680.0;
    let style = look::centred(27.0, look::PRIMARY);
    if style.width(message) <= MAX_W {
        canvas.text(message, (MIDDLE, 200.0), &style);
        return;
    }
    // Split at the last space that fits within MAX_W on the first line.
    let mut split_at = None;
    for (idx, ch) in message.char_indices() {
        if ch == ' ' && style.width(&message[..idx]) <= MAX_W {
            split_at = Some(idx);
        }
    }
    if let Some(idx) = split_at {
        let first = message[..idx].trim();
        let second = message[idx + 1..].trim();
        canvas.text(first, (MIDDLE, 184.0), &style);
        look::title(canvas, second, (MIDDLE, 217.0), MAX_W, &style);
    } else {
        look::title(canvas, message, (MIDDLE, 200.0), MAX_W, &style);
    }
}

fn draw_timeline(canvas: &mut Canvas, pos_ms: u64, duration_ms: u64, with_thumb: bool) {
    let track_w = TRACK_RIGHT - TRACK_LEFT;
    let frac =
        if duration_ms > 0 { (pos_ms as f32 / duration_ms as f32).clamp(0.0, 1.0) } else { 0.0 };
    let fill_w = track_w * frac;
    canvas.fill(Shape::rectangle((TRACK_LEFT, TRACK_Y), (track_w, TRACK_H), 3.0), look::RULE);
    if fill_w > 0.5 {
        canvas.fill(Shape::rectangle((TRACK_LEFT, TRACK_Y), (fill_w, TRACK_H), 3.0), look::ACCENT);
    }
    if with_thumb && duration_ms > 0 {
        canvas.fill(Shape::circle((TRACK_LEFT + fill_w, THUMB_Y), THUMB_R), look::ACCENT);
    }

    let elapsed_txt = format_time(pos_ms);
    let time_l = TextStyle::readout(19.0, look::PRIMARY).on_baseline();
    canvas.text(&elapsed_txt, (105.0, 340.0), &time_l);
    if duration_ms > 0 {
        let total_txt = format_time(duration_ms);
        let time_r = time_l.align(Align::Right);
        canvas.text(&total_txt, (694.0, 340.0), &time_r);
    }
}

fn draw_play_pause(canvas: &mut Canvas, paused: bool) {
    canvas.fill(Shape::circle(PLAY_CENTER, PLAY_RADIUS), look::ACCENT);
    let (cx, cy) = PLAY_CENTER;
    if paused {
        let tri = [(cx - 9.0, cy - 14.0), (cx - 9.0, cy + 14.0), (cx + 15.0, cy)];
        canvas.fill(Shape::polygon(&tri), look::BACKGROUND);
    } else {
        canvas.fill(Shape::rectangle((cx - 11.0, cy - 13.0), (7.0, 26.0), 2.0), look::BACKGROUND);
        canvas.fill(Shape::rectangle((cx + 4.0, cy - 13.0), (7.0, 26.0), 2.0), look::BACKGROUND);
    }
}

/// A small screen that shows what the film does, not what a tap would do.
fn draw_top_screen(canvas: &mut Canvas, paused: bool) {
    canvas.stroke(Shape::rectangle((374.5, 118.5), (51.0, 37.0), 5.0), 4.5, look::ACCENT);
    canvas.stroke(Shape::line(&[(389.2, 162.2), (410.8, 162.2)]), 4.6, look::ACCENT);
    if paused {
        for x in [392.3, 402.3] {
            canvas.fill(Shape::rectangle((x, 127.5), (5.4, 19.0), 0.0), look::ACCENT);
        }
    } else {
        let triangle = [(392.0, 127.0), (392.0, 147.0), (409.0, 137.0)];
        canvas.fill(Shape::polygon(&triangle), look::ACCENT);
    }
}

/// 8-dot clockwise spinner (`radius = 22` for full-screen, `18` inside controls).
fn draw_spinner(canvas: &mut Canvas, (cx, cy): (f32, f32), radius: f32, step: usize) {
    let lead = step % 8;
    let scale = radius / 22.0;
    for i in 0..8 {
        let angle = (i as f32) * std::f32::consts::FRAC_PI_4 - std::f32::consts::FRAC_PI_2;
        let x = cx + radius * angle.cos();
        let y = cy + radius * angle.sin();
        let dist = (lead + 8 - i) % 8;
        let color = match dist {
            0 => look::ACCENT,
            1 => look::ACCENT.alpha(0.67),
            2 => look::ACCENT.alpha(0.40),
            _ => look::RULE.alpha(0.53),
        };
        let r = if dist == 0 { 5.0 * scale } else { 4.2 * scale };
        canvas.fill(Shape::circle((x, y), r), color);
    }
}

/// Solid filled diagonal telephone handset centred at `(cx, cy)`.
fn draw_phone_icon(canvas: &mut Canvas, (cx, cy): (f32, f32)) {
    const HANDSET: [(f32, f32); 20] = [
        (-16.0, -18.0),
        (-9.0, -19.0),
        (-5.0, -16.0),
        (-2.5, -9.5),
        (-4.5, -5.0),
        (-6.0, -2.5),
        (-2.0, 2.5),
        (2.5, 6.0),
        (5.5, 4.5),
        (10.0, 2.5),
        (16.0, 5.5),
        (19.0, 10.0),
        (18.0, 16.5),
        (13.5, 19.0),
        (6.5, 18.0),
        (-2.0, 13.5),
        (-9.5, 6.5),
        (-15.5, -2.0),
        (-18.5, -10.5),
        (-18.0, -15.5),
    ];
    let pts: Vec<(f32, f32)> = HANDSET.iter().map(|&(x, y)| (cx + x, cy + y)).collect();
    canvas.fill(Shape::polygon(&pts), look::ACCENT);
}

/// Formats milliseconds as `M:SS` or `H:MM:SS` (`18:24`, `1:05:12`).
pub fn format_time(ms: u64) -> String {
    let total_s = ms / 1_000;
    let h = total_s / 3_600;
    let m = (total_s % 3_600) / 60;
    let s = total_s % 60;
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}
