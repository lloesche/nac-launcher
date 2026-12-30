//! Integration tests for `nac-draw`'s public drawing API, CPU renderer, fonts, and
//! `assert_pictures`.

use std::sync::atomic::{AtomicUsize, Ordering};

use nac_draw::{
    Align, Canvas, Color, CpuRenderer, DrawError, Frame, Image, Picture, Shape, TextStyle,
    assert_pictures,
};

const BLACK: Color = Color::rgb(0x00_00_00);
const WHITE: Color = Color::rgb(0xff_ff_ff);

fn render_cpu(cpu: &mut CpuRenderer, w: u32, h: u32, f: impl FnOnce(&mut Canvas)) -> Frame {
    let mut pic = Picture::new();
    pic.record(w, h, f);
    cpu.render(&pic).expect("render")
}

fn nested_still_inner(canvas: &mut Canvas) {
    canvas.fill(Shape::rectangle((16.0, 16.0), (140.0, 56.0), 10.0), Color::rgb(0x1e_32_52));
}

fn static_backdrop(canvas: &mut Canvas) {
    let (w, h) = canvas.size();
    canvas.fill(Shape::rectangle((0.0, 0.0), (w, h), 0.0), Color::rgb(0x12_16_1e));
    // Nested `still` must draw on top of the outer `still`.
    canvas.still(nested_still_inner);
}

fn alternate_still(canvas: &mut Canvas) {
    canvas.fill(Shape::rectangle((0.0, 0.0), canvas.size(), 0.0), Color::rgb(0x20_10_10));
}

static STILL_CALLS: AtomicUsize = AtomicUsize::new(0);

fn counted_corner_still(canvas: &mut Canvas) {
    STILL_CALLS.fetch_add(1, Ordering::Relaxed);
    let (w, h) = canvas.size();
    canvas.fill(Shape::rectangle((w - 20.0, h - 20.0), (16.0, 16.0), 0.0), Color::rgb(0x30_e0_90));
}

/// Encodes a solid-colour RGBA PNG directly (supporting semi-transparent alpha).
fn make_rgba_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
    for _ in 0..(width * height) {
        pixels.extend_from_slice(&rgba);
    }
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().expect("png header");
    writer.write_image_data(&pixels).expect("png data");
    drop(writer);
    out
}

fn has_lit_pixels(frame: &Frame) -> bool {
    frame.pixels().as_chunks::<4>().0.iter().any(|px| *px != [0, 0, 0, 255])
}

#[test]
fn color_rgb_and_alpha_render_as_specified() {
    let mut cpu = CpuRenderer::new();
    let f = render_cpu(&mut cpu, 4, 4, |c| {
        c.fill(Shape::rectangle((0.0, 0.0), (4.0, 4.0), 0.0), Color::rgb(0x80_40_20).alpha(0.5));
    });
    // Half alpha over black produces ~0x40, 0x20, 0x10.
    let px = &f.pixels()[0..4];
    assert!(px[0].abs_diff(0x40) <= 1 && px[1].abs_diff(0x20) <= 1 && px[2].abs_diff(0x10) <= 1);

    for bad_alpha in [0.0, -1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let f = render_cpu(&mut cpu, 4, 4, |c| {
            c.fill(Shape::rectangle((0.0, 0.0), (4.0, 4.0), 0.0), WHITE.alpha(bad_alpha));
        });
        assert!(!has_lit_pixels(&f), "alpha {bad_alpha} should draw nothing");
    }
}

#[test]
fn embedded_fonts_have_uniform_tabular_digit_widths() {
    for style in [TextStyle::new(36.0, WHITE), TextStyle::readout(36.0, WHITE)] {
        let w0 = style.width("0");
        assert!(w0 > 0.0);
        for d in '1'..='9' {
            let wd = style.width(&d.to_string());
            assert!((wd - w0).abs() < 1e-4, "digit '{d}' width {wd} != '0' width {w0}");
        }
        assert!((style.width("111") - style.width("888")).abs() < 1e-4);
        assert_eq!(TextStyle::new(0.0, WHITE).width("123"), 0.0);
        assert_eq!(TextStyle::new(f32::NAN, WHITE).width("123"), 0.0);
        assert_eq!(TextStyle::new(1e9, WHITE).width("123"), 0.0);
        assert_eq!(TextStyle::new(f32::MAX, WHITE).width("123"), 0.0);
    }
}

#[test]
fn image_from_png_rejects_corrupt_and_oversized_headers_before_decoding() {
    assert!(Image::from_png(b"not a png").is_err());

    // Craft a tiny valid PNG header claiming 2000x2000 (4,000,000 pixels > 1,000,000 limit)
    // with no pixel data: must be rejected from the header without allocating 16+ MB.
    let mut bad_png = Vec::new();
    bad_png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let ihdr_data: [u8; 13] = [
        0x00, 0x00, 0x07, 0xd0, // width = 2000
        0x00, 0x00, 0x07, 0xd0, // height = 2000
        8, 6, 0, 0, 0, // 8-bit RGBA
    ];
    bad_png.extend_from_slice(&(ihdr_data.len() as u32).to_be_bytes());
    bad_png.extend_from_slice(b"IHDR");
    bad_png.extend_from_slice(&ihdr_data);
    let mut crc: u32 = 0xffff_ffff;
    for &b in b"IHDR".iter().chain(ihdr_data.iter()) {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
        }
    }
    bad_png.extend_from_slice(&(!crc).to_be_bytes());
    bad_png.extend_from_slice(&0u32.to_be_bytes());
    bad_png.extend_from_slice(b"IDAT");
    let err = Image::from_png(&bad_png).expect_err("2000x2000 PNG must be rejected");
    assert!(err.to_string().contains("1,000,000"), "unexpected error: {err}");
}

#[test]
fn large_finite_angles_wrap_modulo_360_and_clamp_sweep() {
    let mut cpu = CpuRenderer::new();
    let mut p90 = Picture::new();
    let mut p36090 = Picture::new();

    let draw_at = |c: &mut Canvas, deg: f32, sweep: f32| {
        c.place((32.0, 32.0), deg, |inner| {
            inner.fill(Shape::rectangle((0.0, -4.0), (20.0, 8.0), 0.0), WHITE);
        });
        c.stroke(Shape::arc((32.0, 32.0), 22.0, deg, sweep), 3.0, Color::rgb(0x40_c0_ff));
    };

    p90.record(64, 64, |c| draw_at(c, 90.0, 360.0));
    p36090.record(64, 64, |c| draw_at(c, 36_090.0, 720.0));
    assert_eq!(p90, p36090);

    let f90 = cpu.render(&p90).expect("90 deg");
    let f36090 = cpu.render(&p36090).expect("36090 deg");
    assert!(has_lit_pixels(&f90));
    assert_eq!(f90.pixels(), f36090.pixels());
}

#[test]
fn non_finite_and_huge_values_draw_nothing_while_good_and_boundary_values_draw() {
    let mut cpu = CpuRenderer::new();
    let img = Image::from_png(&make_rgba_png(8, 8, [255, 255, 255, 255])).expect("valid png");

    // 1. Positive control: every single primitive draws visible pixels with valid arguments.
    type DrawCase = (&'static str, Box<dyn Fn(&mut Canvas)>);
    let good_cases: [DrawCase; 11] = [
        ("circle fill", Box::new(|c| c.fill(Shape::circle((32.0, 32.0), 12.0), WHITE))),
        ("circle stroke", Box::new(|c| c.stroke(Shape::circle((32.0, 32.0), 12.0), 3.0, WHITE))),
        ("arc fill", Box::new(|c| c.fill(Shape::arc((32.0, 32.0), 16.0, 0.0, 120.0), WHITE))),
        (
            "arc stroke",
            Box::new(|c| c.stroke(Shape::arc((32.0, 32.0), 16.0, 0.0, 120.0), 4.0, WHITE)),
        ),
        (
            "rect fill",
            Box::new(|c| c.fill(Shape::rectangle((10.0, 10.0), (24.0, 24.0), 4.0), WHITE)),
        ),
        (
            "rect stroke",
            Box::new(|c| c.stroke(Shape::rectangle((10.0, 10.0), (24.0, 24.0), 4.0), 3.0, WHITE)),
        ),
        (
            "line stroke",
            Box::new(|c| c.stroke(Shape::line(&[(8.0, 8.0), (56.0, 56.0)]), 3.0, WHITE)),
        ),
        (
            "polygon fill",
            Box::new(|c| {
                c.fill(Shape::polygon(&[(10.0, 50.0), (32.0, 10.0), (54.0, 50.0)]), WHITE)
            }),
        ),
        ("text", Box::new(|c| c.text("88", (32.0, 32.0), &TextStyle::new(24.0, WHITE)))),
        (
            "image",
            Box::new({
                let img = img.clone();
                move |c| c.image(&img, (16.0, 16.0), (16.0, 16.0))
            }),
        ),
        (
            "place",
            Box::new(|c| {
                c.place((32.0, 32.0), 45.0, |inner| {
                    inner.fill(Shape::rectangle((-8.0, -8.0), (16.0, 16.0), 0.0), WHITE);
                });
            }),
        ),
    ];
    for (name, draw) in &good_cases {
        let frame = render_cpu(&mut cpu, 64, 64, |c| draw(c));
        assert!(has_lit_pixels(&frame), "good primitive '{name}' drew nothing");
    }

    // 2. Just below the 10,000 limit: each shape, stroke, and text renders cleanly without panic.
    let near = 9_999.0f32;
    let boundary_cases: [DrawCase; 7] = [
        (
            "circle near limit",
            Box::new(move |c| c.fill(Shape::circle((-near + 40.0, 32.0), near), WHITE)),
        ),
        (
            "arc near limit",
            Box::new(move |c| {
                c.stroke(Shape::arc((-near + 40.0, 32.0), near, -5.0, 10.0), 4.0, WHITE)
            }),
        ),
        (
            "rect near limit",
            Box::new(move |c| {
                c.fill(Shape::rectangle((-near + 40.0, 0.0), (near, 64.0), 4.0), WHITE)
            }),
        ),
        (
            "line near limit",
            Box::new(move |c| c.stroke(Shape::line(&[(-near, 32.0), (near, 32.0)]), 4.0, WHITE)),
        ),
        (
            "polygon near limit",
            Box::new(move |c| {
                c.fill(Shape::polygon(&[(-near, 0.0), (near, 0.0), (0.0, near)]), WHITE)
            }),
        ),
        (
            "stroke width near limit",
            Box::new(move |c| c.stroke(Shape::line(&[(16.0, 32.0), (48.0, 32.0)]), near, WHITE)),
        ),
        (
            "text near limit",
            Box::new(move |c| {
                c.text("I", (32.0, 32.0), &TextStyle::new(near, WHITE).align(Align::Center))
            }),
        ),
    ];
    for (name, draw) in &boundary_cases {
        let frame = render_cpu(&mut cpu, 64, 64, |c| draw(c));
        assert!(has_lit_pixels(&frame), "boundary primitive '{name}' drew nothing");
    }

    // 3. Unusable coordinates/sizes (> 10,000, NaN, ±inf) and non-finite angles draw nothing.
    for bad in [
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        10_001.0,
        -10_001.0,
        1e9,
        -1e9,
        f32::MAX,
        f32::MIN,
    ] {
        let frame = render_cpu(&mut cpu, 64, 64, |c| {
            c.fill(Shape::circle((bad, 10.0), 10.0), WHITE);
            c.fill(Shape::circle((10.0, 10.0), bad), WHITE);
            c.fill(Shape::rectangle((bad, 0.0), (20.0, 20.0), 4.0), WHITE);
            c.fill(Shape::rectangle((0.0, 0.0), (bad, 20.0), 4.0), WHITE);
            c.fill(Shape::rectangle((0.0, 0.0), (20.0, 20.0), bad), WHITE);
            c.stroke(Shape::line(&[(0.0, 0.0), (bad, 10.0)]), 2.0, WHITE);
            c.fill(Shape::polygon(&[(0.0, 0.0), (10.0, bad), (5.0, 5.0)]), WHITE);
            c.stroke(Shape::circle((32.0, 32.0), 15.0), bad, WHITE);
            c.text("ok", (bad, 10.0), &TextStyle::new(14.0, WHITE));
            c.text("ok", (10.0, 10.0), &TextStyle::new(bad, WHITE));
            c.image(&img, (bad, 0.0), (16.0, 16.0));
            c.image(&img, (0.0, 0.0), (bad, 16.0));
            c.place((bad, 0.0), 0.0, |inner| {
                inner.fill(Shape::circle((32.0, 32.0), 20.0), WHITE);
            });
        });
        assert!(!has_lit_pixels(&frame), "bad value {bad} drew non-black pixels");
    }

    for non_finite in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let frame = render_cpu(&mut cpu, 64, 64, |c| {
            c.fill(Shape::arc((32.0, 32.0), 16.0, non_finite, 90.0), WHITE);
            c.stroke(Shape::arc((32.0, 32.0), 16.0, 0.0, non_finite), 4.0, WHITE);
            c.place((32.0, 32.0), non_finite, |inner| {
                inner.fill(Shape::circle((0.0, 0.0), 16.0), WHITE);
            });
        });
        assert!(!has_lit_pixels(&frame), "non-finite angle {non_finite} drew pixels");
    }
}

#[test]
fn still_draws_unrotated_once_per_size_and_supports_nesting() {
    let mut cpu = CpuRenderer::new();

    // Nested `still` draws on top of outer `still`.
    let nested = render_cpu(&mut cpu, 200, 100, |c| c.still(static_backdrop));
    assert_eq!(&nested.pixels()[0..4], &[0x12, 0x16, 0x1e, 255]);
    let idx = (24 * 200 + 24) * 4;
    assert_eq!(&nested.pixels()[idx..idx + 4], &[0x1e, 0x32, 0x52, 255]);

    // `still` called inside a rotated `place` still covers the whole canvas (bottom-right mark
    // lands unrotated in the bottom-right corner) and runs once per canvas size.
    STILL_CALLS.store(0, Ordering::Relaxed);
    let draw_turned = |c: &mut Canvas| {
        c.place((100.0, 100.0), 45.0, |inner| inner.still(counted_corner_still));
    };

    let f1 = render_cpu(&mut cpu, 768, 400, draw_turned);
    let f2 = render_cpu(&mut cpu, 768, 400, draw_turned);
    assert_eq!(STILL_CALLS.load(Ordering::Relaxed), 1);
    assert_eq!(f1.pixels(), f2.pixels());
    let br_full = ((400 - 10) * 768 + (768 - 10)) * 4;
    assert_eq!(&f1.pixels()[br_full..br_full + 4], &[0x30, 0xe0, 0x90, 255]);

    let h1 = render_cpu(&mut cpu, 384, 400, draw_turned);
    let h2 = render_cpu(&mut cpu, 384, 400, draw_turned);
    assert_eq!(STILL_CALLS.load(Ordering::Relaxed), 2);
    assert_eq!(h1.pixels(), h2.pixels());
    let br_half = ((400 - 10) * 384 + (384 - 10)) * 4;
    assert_eq!(&h1.pixels()[br_half..br_half + 4], &[0x30, 0xe0, 0x90, 255]);
}

#[test]
fn picture_equality_detects_every_kind_of_change() {
    let img_a = Image::from_png(&make_rgba_png(8, 8, [255, 255, 255, 255])).expect("img a");
    let img_b = Image::from_png(&make_rgba_png(8, 8, [255, 255, 255, 255])).expect("img b");

    let record_base = |p: &mut Picture| {
        p.record(200, 100, |c| {
            c.still(static_backdrop);
            c.place((50.0, 50.0), 15.0, |inner| {
                inner.fill(Shape::circle((10.0, 10.0), 8.0), Color::rgb(0x11_22_33));
            });
            c.text("hello", (20.0, 20.0), &TextStyle::new(18.0, WHITE));
            c.image(&img_a, (80.0, 10.0), (16.0, 16.0));
        });
    };

    let mut base = Picture::new();
    let mut same = Picture::new();
    record_base(&mut base);
    record_base(&mut same);
    assert_eq!(base, same);

    let mut diff = Picture::new();
    // Different text.
    diff.record(200, 100, |c| {
        c.still(static_backdrop);
        c.place((50.0, 50.0), 15.0, |inner| {
            inner.fill(Shape::circle((10.0, 10.0), 8.0), Color::rgb(0x11_22_33));
        });
        c.text("world", (20.0, 20.0), &TextStyle::new(18.0, WHITE));
        c.image(&img_a, (80.0, 10.0), (16.0, 16.0));
    });
    assert_ne!(base, diff);

    // Different colour.
    diff.record(200, 100, |c| {
        c.still(static_backdrop);
        c.place((50.0, 50.0), 15.0, |inner| {
            inner.fill(Shape::circle((10.0, 10.0), 8.0), Color::rgb(0x44_55_66));
        });
        c.text("hello", (20.0, 20.0), &TextStyle::new(18.0, WHITE));
        c.image(&img_a, (80.0, 10.0), (16.0, 16.0));
    });
    assert_ne!(base, diff);

    // Different point.
    diff.record(200, 100, |c| {
        c.still(static_backdrop);
        c.place((50.0, 50.0), 15.0, |inner| {
            inner.fill(Shape::circle((11.0, 10.0), 8.0), Color::rgb(0x11_22_33));
        });
        c.text("hello", (20.0, 20.0), &TextStyle::new(18.0, WHITE));
        c.image(&img_a, (80.0, 10.0), (16.0, 16.0));
    });
    assert_ne!(base, diff);

    // Different angle.
    diff.record(200, 100, |c| {
        c.still(static_backdrop);
        c.place((50.0, 50.0), 25.0, |inner| {
            inner.fill(Shape::circle((10.0, 10.0), 8.0), Color::rgb(0x11_22_33));
        });
        c.text("hello", (20.0, 20.0), &TextStyle::new(18.0, WHITE));
        c.image(&img_a, (80.0, 10.0), (16.0, 16.0));
    });
    assert_ne!(base, diff);

    // Different `still` function.
    diff.record(200, 100, |c| {
        c.still(alternate_still);
        c.place((50.0, 50.0), 15.0, |inner| {
            inner.fill(Shape::circle((10.0, 10.0), 8.0), Color::rgb(0x11_22_33));
        });
        c.text("hello", (20.0, 20.0), &TextStyle::new(18.0, WHITE));
        c.image(&img_a, (80.0, 10.0), (16.0, 16.0));
    });
    assert_ne!(base, diff);

    // Different image.
    diff.record(200, 100, |c| {
        c.still(static_backdrop);
        c.place((50.0, 50.0), 15.0, |inner| {
            inner.fill(Shape::circle((10.0, 10.0), 8.0), Color::rgb(0x11_22_33));
        });
        c.text("hello", (20.0, 20.0), &TextStyle::new(18.0, WHITE));
        c.image(&img_b, (80.0, 10.0), (16.0, 16.0));
    });
    assert_ne!(base, diff);

    // Different size.
    diff.record(201, 100, |c| {
        c.still(static_backdrop);
        c.place((50.0, 50.0), 15.0, |inner| {
            inner.fill(Shape::circle((10.0, 10.0), 8.0), Color::rgb(0x11_22_33));
        });
        c.text("hello", (20.0, 20.0), &TextStyle::new(18.0, WHITE));
        c.image(&img_a, (80.0, 10.0), (16.0, 16.0));
    });
    assert_ne!(base, diff);
}

#[test]
fn reference_scene_matches_committed_full_and_half_pictures_and_argb8888() {
    let translucent_png = Image::from_png(&make_rgba_png(16, 16, [0xf0, 0xc8, 0x32, 128]))
        .expect("decode translucent png");

    let draw_scene = |c: &mut Canvas| {
        let (w, h) = c.size();
        let cx = w * 0.65;
        let cy = h * 0.45;

        // Nested still backdrop
        c.still(static_backdrop);

        // Filled & stroked rectangle (rounded and sharp)
        c.fill(Shape::rectangle((24.0, 88.0), (110.0, 48.0), 10.0), Color::rgb(0x22_44_66));
        c.stroke(Shape::rectangle((24.0, 88.0), (110.0, 48.0), 10.0), 3.0, Color::rgb(0x70_c0_ff));
        c.stroke(Shape::rectangle((24.0, 148.0), (110.0, 32.0), 0.0), 2.0, Color::rgb(0x90_a0_b0));

        // Filled & stroked circle + half-transparent overlay
        c.fill(Shape::circle((60.0, 224.0), 24.0), Color::rgb(0x28_b4_82));
        c.stroke(Shape::circle((60.0, 224.0), 24.0), 3.0, WHITE);
        c.fill(Shape::circle((82.0, 224.0), 24.0), Color::rgb(0x4a_a8_f0).alpha(0.5));

        // Filled arc (wedge) & stroked arc
        c.fill(Shape::arc((cx, cy), 56.0, -90.0, 130.0), Color::rgb(0x28_80_60).alpha(0.5));
        c.stroke(Shape::arc((cx, cy), 72.0, 135.0, 210.0), 10.0, Color::rgb(0x28_d2_6e));

        // Line & stroked polygon
        c.stroke(
            Shape::line(&[(24.0, 274.0), (74.0, 260.0), (132.0, 282.0)]),
            4.0,
            Color::rgb(0x4a_a8_f0),
        );
        c.stroke(
            Shape::polygon(&[(24.0, 310.0), (74.0, 294.0), (120.0, 326.0)]),
            2.5,
            Color::rgb(0xf5_b9_2d),
        );

        // Rotated needle via `place`
        c.place((cx, cy), -35.0, |inner| {
            inner.fill(
                Shape::polygon(&[(-4.0, 14.0), (0.0, -60.0), (4.0, 14.0)]),
                Color::rgb(0xf5_4b_3c),
            );
            inner.fill(Shape::circle((0.0, 0.0), 7.0), WHITE);
        });

        // Half-transparent PNG drawn over the background
        c.image(&translucent_png, (24.0, 340.0), (44.0, 44.0));

        // All three alignments, both baselines, and both fonts (Questrial + Dash540)
        c.text("Left", (24.0, 44.0), &TextStyle::new(20.0, WHITE).align(Align::Left));
        c.text("128", (cx, cy + 96.0), &TextStyle::readout(44.0, WHITE).align(Align::Center));
        c.text(
            "km/h",
            (w - 20.0, 44.0),
            &TextStyle::new(18.0, Color::rgb(0x9b_aa_c3)).align(Align::Right),
        );
        c.text("83.4", (88.0, 368.0), &TextStyle::readout(26.0, WHITE).on_baseline());
        c.text("base", (158.0, 368.0), &TextStyle::new(18.0, Color::rgb(0x78_d2_a0)).on_baseline());
    };

    let ref_base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("pictures")
        .join("reference");
    assert_pictures(draw_scene, &ref_base);

    // Verify `render_argb8888` matches `render`.
    let mut cpu = CpuRenderer::new();
    let mut pic = Picture::new();
    pic.record(384, 400, draw_scene);
    let from_pic = cpu.render(&pic).expect("render picture");

    let mut argb = vec![0u8; 384 * 400 * 4];
    cpu.render_argb8888(&pic, &mut argb).expect("render_argb8888");
    for (rgba, bgra) in from_pic.pixels().as_chunks::<4>().0.iter().zip(argb.as_chunks::<4>().0) {
        assert_eq!([rgba[2], rgba[1], rgba[0], rgba[3]], *bgra);
    }

    let mut short = vec![0u8; 16];
    assert!(matches!(cpu.render_argb8888(&pic, &mut short), Err(DrawError::BufferLength { .. })));
}

#[test]
fn assert_pictures_enforces_edge_diff_cap_cleans_actual_and_reports_size_mismatch() {
    let dir = std::env::temp_dir().join(format!("nac-draw-pic-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let base = dir.join("scene");

    // First call creates the reference PNGs and panics so the developer inspects them.
    let first = std::panic::catch_unwind(|| {
        assert_pictures(
            |c| c.fill(Shape::circle((50.0, 50.0), 20.0), Color::rgb(0x80_80_80)),
            &base,
        );
    });
    assert!(first.is_err());
    assert!(dir.join("scene-full.png").exists());
    assert!(dir.join("scene-half.png").exists());

    // Exact match and 2-level diff pass.
    assert_pictures(|c| c.fill(Shape::circle((50.0, 50.0), 20.0), Color::rgb(0x80_80_80)), &base);
    assert_pictures(|c| c.fill(Shape::circle((50.0, 50.0), 20.0), Color::rgb(0x82_7e_81)), &base);

    // Even a tiny 2x2 bright dot (4 pixels <= 32, but diff 255 > 32 levels — e.g. missing `.` or `°`)
    // MUST fail!
    let tiny_dot = std::panic::catch_unwind(|| {
        assert_pictures(
            |c| {
                c.fill(Shape::circle((50.0, 50.0), 20.0), Color::rgb(0x80_80_80));
                c.fill(Shape::rectangle((100.0, 100.0), (2.0, 2.0), 0.0), WHITE);
            },
            &base,
        );
    });
    assert!(tiny_dot.is_err(), "4 bright pixels (> 32 levels) must fail assert_pictures");
    assert!(dir.join("scene-full.actual.png").exists());

    // Re-running with matching drawing deletes the stale `.actual.png`.
    assert_pictures(|c| c.fill(Shape::circle((50.0, 50.0), 20.0), Color::rgb(0x80_80_80)), &base);
    assert!(!dir.join("scene-full.actual.png").exists());

    // Size mismatch reports both expected and actual dimensions.
    std::fs::write(dir.join("scene-full.png"), make_rgba_png(16, 16, [0, 0, 0, 255]))
        .expect("write wrong-size ref");
    let size_err = std::panic::catch_unwind(|| {
        assert_pictures(
            |c| c.fill(Shape::circle((50.0, 50.0), 20.0), Color::rgb(0x80_80_80)),
            &base,
        );
    })
    .expect_err("wrong size must panic");
    let msg = size_err
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| size_err.downcast_ref::<&str>().copied())
        .unwrap_or("");
    assert!(msg.contains("16x16") && msg.contains("768x400"), "unexpected msg: {msg}");

    let _ = std::fs::remove_dir_all(&dir);
    let _ = BLACK;
}
