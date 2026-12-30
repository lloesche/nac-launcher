//! Golden-picture test helper (`assert_pictures`) for dashboards and launcher pages.

use std::fs;
use std::path::{Path, PathBuf};

use crate::canvas::{Canvas, Picture};
use crate::cpu::CpuRenderer;
use crate::image::Image;

/// Per-channel tolerance for ordinary rounding differences.
const CHANNEL_TOLERANCE: u8 = 2;

/// Maximum per-channel difference allowed on those few anti-aliased edge pixels.
///
/// Any pixel differing by more than this (e.g. a missing `.` or `°`) fails immediately.
const MAX_EDGE_DIFF: u8 = 32;

/// Maximum number of edge pixels allowed to differ between `CHANNEL_TOLERANCE` and `MAX_EDGE_DIFF`.
///
/// Anti-aliased curve edges are sampled at subpixel positions, so a 1-ULP difference in `sin`/`cos`
/// across platforms can shift an edge pixel's coverage by ~16 levels. Allowing up to 32 edge
/// pixels (bounded to `<= 32` levels each) prevents cross-platform false positives while still
/// catching any real visual regression.
const MAX_DIFFERING_PIXELS: usize = 32;

/// Renders a single [`Picture`] on the CPU and compares it against `<base>.png`.
///
/// Creates `<base>.png` and panics if missing; writes `<base>.actual.png` on mismatch.
pub fn assert_picture(picture: &Picture, base_path: impl AsRef<Path>) {
    let base = base_path.as_ref();
    let mut renderer = CpuRenderer::new();
    let expected_path = suffixed_path(base, ".png");
    let actual_path = suffixed_path(base, ".actual.png");
    if let Some(msg) = check_one(&mut renderer, picture, &expected_path, &actual_path) {
        panic!("picture check failed:\n  {msg}");
    }
}

/// Draws `draw` at both top-screen sizes (`768×400` and `384×400`) on the CPU and compares them
/// against `<base>-full.png` and `<base>-half.png`.
///
/// If a reference picture does not exist yet, writes it to disk for inspection and panics.
/// If it exists and differs beyond tolerance, writes `<base>-<view>.actual.png` and panics with
/// the difference summary. Passing checks delete any stale `.actual.png` file.
pub fn assert_pictures(draw: impl Fn(&mut Canvas), base_path: impl AsRef<Path>) {
    let base = base_path.as_ref();
    let mut renderer = CpuRenderer::new();
    let mut picture = Picture::new();
    let mut failures = Vec::new();

    for (suffix, (w, h)) in [("full", (768, 400)), ("half", (384, 400))] {
        picture.record(w, h, &draw);
        let expected_path = suffixed_path(base, &format!("-{suffix}.png"));
        let actual_path = suffixed_path(base, &format!("-{suffix}.actual.png"));
        if let Some(msg) = check_one(&mut renderer, &picture, &expected_path, &actual_path) {
            failures.push(msg);
        }
    }

    assert!(failures.is_empty(), "picture check failed:\n  {}", failures.join("\n  "));
}

fn check_one(
    renderer: &mut CpuRenderer,
    picture: &Picture,
    expected_path: &Path,
    actual_path: &Path,
) -> Option<String> {
    let frame = renderer.render(picture).expect("CPU render failed");

    if !expected_path.exists() {
        if let Some(parent) = expected_path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = fs::create_dir_all(parent);
        }
        let png = frame.encode_png().expect("PNG encode failed");
        fs::write(expected_path, &png).expect("failed to write new reference PNG");
        return Some(format!(
            "created new reference picture {}; inspect it and re-run",
            expected_path.display()
        ));
    }

    let stored_bytes = fs::read(expected_path).expect("failed to read reference PNG");
    let stored = Image::from_png(&stored_bytes).expect("reference PNG is corrupt");

    if stored.size() != frame.size() {
        let png = frame.encode_png().expect("PNG encode failed");
        let _ = fs::write(actual_path, &png);
        let (ew, eh) = stored.size();
        let (aw, ah) = frame.size();
        return Some(format!(
            "{} has size {ew}x{eh}, got {aw}x{ah} (wrote {})",
            expected_path.display(),
            actual_path.display()
        ));
    }

    let mut differing = 0usize;
    let mut max_diff = 0u8;
    for (a, b) in
        stored.premul_rgba().as_chunks::<4>().0.iter().zip(frame.pixels().as_chunks::<4>().0.iter())
    {
        let d = a[0]
            .abs_diff(b[0])
            .max(a[1].abs_diff(b[1]))
            .max(a[2].abs_diff(b[2]))
            .max(a[3].abs_diff(b[3]));
        if d > CHANNEL_TOLERANCE {
            differing += 1;
            max_diff = max_diff.max(d);
        }
    }

    if differing > MAX_DIFFERING_PIXELS || max_diff > MAX_EDGE_DIFF {
        let png = frame.encode_png().expect("PNG encode failed");
        let _ = fs::write(actual_path, &png);
        Some(format!(
            "{} differs ({differing} pixels beyond ±{CHANNEL_TOLERANCE}, max diff {max_diff}, limits {MAX_DIFFERING_PIXELS} px / {MAX_EDGE_DIFF} levels; wrote {})",
            expected_path.display(),
            actual_path.display()
        ))
    } else {
        let _ = fs::remove_file(actual_path);
        None
    }
}

fn suffixed_path(base: &Path, suffix: &str) -> PathBuf {
    let mut os = base.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}
