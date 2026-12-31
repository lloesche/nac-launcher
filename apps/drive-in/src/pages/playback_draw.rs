//! Drawing for Drive-in's playback controls page (800×424 overlay screens).
//!
//! Draws only the UI overlay (or solid navy background on `Loading`, `Error`, `ParkedOnly`, and
//! `Resume { on_black: true }`); the video frame itself is composited underneath by the GLES2
//! touchscreen renderer.

use nac_app::{Align, Canvas, Color, Shape, TextStyle};

use super::geometry::{HEIGHT, MIDDLE, Rect, WIDTH};
use super::icons::Icon;
use super::look;
use super::playback::{
    BACK_BUTTON, PlaybackInfo, PlaybackScreen, RESUME_BUTTON, RETRY_BUTTON, TRACK_LEFT, TRACK_RIGHT,
};

const PLAY_CENTER: (f32, f32) = (400.0, 365.0);
const PLAY_RADIUS: f32 = 34.0;
const TRACK_Y: f32 = 293.0;
const TRACK_H: f32 = 6.0;
const THUMB_R: f32 = 10.0;
const THUMB_Y: f32 = 296.0;
const SPINNER_CENTER: (f32, f32) = (400.0, 185.0);

/// Draws the playback screen overlay into `canvas` (`800 × 424`).
pub fn draw(canvas: &mut Canvas, info: &PlaybackInfo, screen: &PlaybackScreen) {
    match screen {
        PlaybackScreen::Playing => {
            // Unobstructed picture: draw nothing on the UI overlay.
        }
        PlaybackScreen::ParkedOnly => {
            look::fill(canvas, Rect::new(0.0, 0.0, WIDTH, HEIGHT), look::BACKGROUND);
            Icon::Back.draw(canvas, BACK_BUTTON.centre(), look::PRIMARY);
            draw_parking_icon(canvas, (MIDDLE, 174.0));
            canvas.text(
                "Apply the parking brake to watch",
                (MIDDLE, 260.0),
                &look::centred(32.0, look::PRIMARY),
            );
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
        PlaybackScreen::Controls { paused, loading, frame, pos_ms, duration_ms } => {
            canvas.still(draw_fades);
            draw_header(canvas, info);
            draw_timeline(canvas, *pos_ms, *duration_ms, true);
            if *loading {
                draw_spinner(canvas, PLAY_CENTER, 18.0, *frame);
            } else {
                draw_play_pause(canvas, *paused);
            }
        }
        PlaybackScreen::PhoneCall { pos_ms, duration_ms } => {
            draw_veil(canvas, 0.64);
            canvas.still(draw_fades);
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
            if *on_black {
                look::fill(canvas, Rect::new(0.0, 0.0, WIDTH, HEIGHT), look::BACKGROUND);
            } else {
                draw_veil(canvas, 0.64);
                canvas.still(draw_fades);
            }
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
    Icon::Back.draw(canvas, BACK_BUTTON.centre(), look::PRIMARY);
    let title_style = look::label(23.0, look::PRIMARY);
    look::title(canvas, &info.title, (80.0, 30.0), 690.0, &title_style);
    if let Some(sub) = &info.subtitle {
        let sub_style = look::label(19.0, look::SECONDARY);
        look::title(canvas, sub, (80.0, 57.0), 690.0, &sub_style);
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

fn draw_parking_icon(canvas: &mut Canvas, (cx, cy): (f32, f32)) {
    canvas.stroke(Shape::circle((cx, cy), 22.0), 3.0, look::ACCENT);
    canvas.stroke(Shape::arc((cx, cy), 30.0, -35.0, 70.0), 3.0, look::ACCENT);
    canvas.stroke(Shape::arc((cx, cy), 30.0, 145.0, 70.0), 3.0, look::ACCENT);
    canvas.text("P", (cx, cy + 10.0), &look::centred(28.0, look::ACCENT));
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
