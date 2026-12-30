//! Moving top-screen test dashboard for verifying `nac-draw` on the unit.
//!
//! Draws a live animated 30 fps dashboard using the settled `docs/api.md` interface (`still`,
//! `Shape::arc`, `Shape::polygon`, `Shape::rectangle`, `place`, tabular digits, and `Image`) via
//! the non-blocking threaded [`nac_draw::top_screen::TopScreen`].
//!
//! Usage on the unit:
//!   top_dashboard [--duration-secs 180] [--view-file /tmp/top-view] [--compare-dir /tmp/cmp]
//!                 [--stress-toggle 100] [--reopen-test]

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("top_dashboard runs on Linux (the head unit).");
}

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use nac_draw::top_screen::{TopScreen, TopView, compare_cpu_and_gles_on_unit};

    static STOP: AtomicBool = AtomicBool::new(false);
    extern "C" fn handle_signal(_: libc::c_int) {
        STOP.store(true, Ordering::Relaxed);
    }

    // SAFETY: `handle_signal` is an async-signal-safe `extern "C"` handler that only writes an atomic.
    unsafe {
        libc::signal(libc::SIGTERM, handle_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, handle_signal as *const () as libc::sighandler_t);
    }

    let mut duration_secs: u64 = 180;
    let mut view_file: Option<PathBuf> = None;
    let mut compare_dir: Option<PathBuf> = None;
    let mut stress_toggles: u32 = 0;
    let mut reopen_count: u32 = 0;
    let mut initial_view = TopView::Full;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--duration-secs" => {
                if let Some(v) = args.next() {
                    duration_secs = v.parse().unwrap_or(180);
                }
            }
            "--view-file" => view_file = args.next().map(PathBuf::from),
            "--compare-dir" => compare_dir = args.next().map(PathBuf::from),
            "--stress-toggle" => {
                if let Some(v) = args.next() {
                    stress_toggles = v.parse().unwrap_or(100);
                }
            }
            "--reopen-test" => reopen_count = 2,
            "--reopen-count" => {
                if let Some(v) = args.next() {
                    reopen_count = v.parse().unwrap_or(50);
                }
            }
            "--view" => {
                if let Some(v) = args.next() {
                    initial_view = parse_view(&v);
                }
            }
            _ => {}
        }
    }

    let icon = build_demo_icon();

    if let Some(dir) = &compare_dir {
        if let Err(e) = fs::create_dir_all(dir) {
            eprintln!("mkdir {} failed: {e}", dir.display());
            return std::process::ExitCode::FAILURE;
        }
        match compare_cpu_and_gles_on_unit(768, 400, |c| draw_dashboard(c, 1.1, &icon)) {
            Ok((cpu_frame, gles_frame)) => {
                let _ = fs::write(dir.join("cpu.png"), cpu_frame.encode_png().unwrap_or_default());
                let _ =
                    fs::write(dir.join("gles2.png"), gles_frame.encode_png().unwrap_or_default());
                let mut sum: u64 = 0;
                let mut max_diff: u8 = 0;
                let mut above: u64 = 0;
                let px_count = 768u64 * 400u64;
                for (a, b) in cpu_frame
                    .pixels()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(gles_frame.pixels().as_chunks::<4>().0.iter())
                {
                    let mut pmax = 0u8;
                    for i in 0..3 {
                        let d = a[i].abs_diff(b[i]);
                        sum += u64::from(d);
                        pmax = pmax.max(d);
                        max_diff = max_diff.max(d);
                    }
                    if pmax > 16 {
                        above += 1;
                    }
                }
                let mean = sum as f32 / (px_count * 3) as f32;
                let frac = above as f32 / px_count as f32;
                println!(
                    "renderer_compare: mean_abs_diff={mean:.3} max_abs_diff={max_diff} frac_gt_16={:.4}%",
                    frac * 100.0
                );
                if mean > 3.0 || frac > 0.02 {
                    eprintln!("CPU vs GLES2 mismatch: mean={mean:.3}, frac={frac:.4}");
                    return std::process::ExitCode::FAILURE;
                }
            }
            Err(e) => {
                eprintln!("compare_cpu_and_gles_on_unit failed: {e}");
                return std::process::ExitCode::FAILURE;
            }
        }
    }

    if reopen_count > 0 {
        let before = read_proc_stats();
        println!(
            "reopen_test: running {reopen_count} open/draw/drop cycles (before: rss_kb={} threads={} fds={})...",
            before.0, before.1, before.2
        );
        let t0 = Instant::now();
        for i in 1..=reopen_count {
            let mut s = TopScreen::start();
            s.set_view(TopView::Full);
            let wait_start = Instant::now();
            while s.canvas_size().is_none() && wait_start.elapsed() < Duration::from_secs(10) {
                thread::sleep(Duration::from_millis(25));
            }
            if s.canvas_size().is_none() {
                let cur = read_proc_stats();
                eprintln!(
                    "reopen_test FAILED at cycle {i}/{reopen_count} (health={:?}, rss_kb={} threads={} fds={})",
                    s.health(),
                    cur.0,
                    cur.1,
                    cur.2
                );
                drop(s);
                return std::process::ExitCode::FAILURE;
            }
            s.draw(|c| draw_dashboard(c, i as f32 * 0.25, &icon));
            thread::sleep(Duration::from_millis(60));
            drop(s);
            if i == 1 || i % 10 == 0 || i == reopen_count {
                let cur = read_proc_stats();
                println!(
                    "  cycle {i:2}/{reopen_count}: rss_kb={} threads={} fds={}",
                    cur.0, cur.1, cur.2
                );
            }
        }
        let after = read_proc_stats();
        println!(
            "reopen_test: PASSED {reopen_count} cycles in {:.1}s (before: rss_kb={} threads={} fds={}; after: rss_kb={} threads={} fds={})",
            t0.elapsed().as_secs_f32(),
            before.0,
            before.1,
            before.2,
            after.0,
            after.1,
            after.2
        );
    }

    let mut screen = TopScreen::start();
    screen.set_view(initial_view);

    if stress_toggles > 0 {
        println!("stress_toggle: running {stress_toggles} Full <-> Hidden cycles...");
        let t0 = Instant::now();
        for i in 0..stress_toggles {
            screen.set_view(TopView::Hidden);
            thread::sleep(Duration::from_millis(35));
            screen.set_view(TopView::Full);
            thread::sleep(Duration::from_millis(35));
            screen.draw(|c| draw_dashboard(c, i as f32 * 0.1, &icon));
            if screen.is_stuck(Duration::from_secs(10)) {
                eprintln!("stress_toggle FAILED: worker stuck at cycle {i}");
                drop(screen);
                return std::process::ExitCode::FAILURE;
            }
        }
        println!(
            "stress_toggle: PASSED {stress_toggles} cycles in {:.1}s (rss_kb={})",
            t0.elapsed().as_secs_f32(),
            read_rss_kb()
        );
    }

    let frame_period = Duration::from_nanos(1_000_000_000 / 30);
    let start = Instant::now();
    let mut last_log = start;
    let mut frames_submitted: u64 = 0;
    let mut current_view = initial_view;

    println!("top_dashboard started (duration={duration_secs}s, initial_view={initial_view:?})");

    while !STOP.load(Ordering::Relaxed) && start.elapsed() < Duration::from_secs(duration_secs) {
        let tick_start = Instant::now();

        if let Some(path) = &view_file
            && let Ok(text) = fs::read_to_string(path)
        {
            let wanted = parse_view(text.trim());
            if wanted != current_view {
                screen.set_view(wanted);
                println!(
                    "t={:.2}s view changed {:?} -> {:?} (drawable={})",
                    start.elapsed().as_secs_f32(),
                    current_view,
                    wanted,
                    screen.canvas_size().is_some()
                );
                current_view = wanted;
            }
        }

        let t = start.elapsed().as_secs_f32();
        if screen.draw(|c| draw_dashboard(c, t, &icon)) {
            frames_submitted += 1;
        }

        if last_log.elapsed() >= Duration::from_secs(30) {
            let elapsed = start.elapsed().as_secs_f32();
            let fps = frames_submitted as f32 / elapsed.max(0.001);
            println!(
                "t={elapsed:.1}s frames={frames_submitted} fps={fps:.1} view={current_view:?} drawable={} stuck={} rss_kb={} health={:?}",
                screen.canvas_size().is_some(),
                screen.is_stuck(Duration::from_secs(10)),
                read_rss_kb(),
                screen.health()
            );
            last_log = Instant::now();
        }

        let spent = tick_start.elapsed();
        if spent < frame_period {
            thread::sleep(frame_period - spent);
        }
    }

    let elapsed = start.elapsed().as_secs_f32();
    let fps = frames_submitted as f32 / elapsed.max(0.001);
    println!(
        "top_dashboard stopping: elapsed={elapsed:.2}s frames={frames_submitted} avg_fps={fps:.2} rss_kb={}",
        read_rss_kb()
    );
    drop(screen);
    println!("top_dashboard closed cleanly");
    std::process::ExitCode::SUCCESS
}

#[cfg(target_os = "linux")]
fn parse_view(s: &str) -> nac_draw::top_screen::TopView {
    use nac_draw::top_screen::TopView;
    match s {
        "full" | "1" => TopView::from_can_mode(1),
        "half" | "3" => TopView::from_can_mode(3),
        "popup" | "2" => TopView::from_can_mode(2),
        _ => TopView::from_can_mode(0),
    }
}

#[cfg(target_os = "linux")]
fn build_demo_icon() -> nac_draw::Image {
    use nac_draw::{Color, CpuRenderer, Image, Picture, Shape};

    let mut cpu = CpuRenderer::new();
    let mut pic = Picture::new();
    pic.record(32, 32, |c| {
        c.fill(Shape::circle((16.0, 16.0), 13.0), Color::rgb(0x32c382));
    });
    let frame = cpu.render(&pic).expect("render");
    let png = frame.encode_png().expect("png");
    Image::from_png(&png).expect("decode")
}

#[cfg(target_os = "linux")]
fn static_dial(canvas: &mut nac_draw::Canvas) {
    use nac_draw::{Color, Shape};

    let (w, h) = canvas.size();
    let cx = w * 0.5;
    let cy = h * 0.54;
    let radius = w.min(h) * 0.36;

    canvas.fill(Shape::rectangle((0.0, 0.0), (w, h), 0.0), Color::rgb(0x0c1018));
    canvas.stroke(Shape::arc((cx, cy), radius, 135.0, 270.0), 14.0, Color::rgb(0x262e3e));
    if w >= 600.0 {
        canvas.fill(Shape::rectangle((28.0, 28.0), (175.0, 90.0), 14.0), Color::rgb(0x18202e));
    }
}

#[cfg(target_os = "linux")]
fn draw_dashboard(canvas: &mut nac_draw::Canvas, t: f32, icon: &nac_draw::Image) {
    use nac_draw::{Align, Color, Shape, TextStyle};

    canvas.still(static_dial);

    let (w, h) = canvas.size();
    let cx = w * 0.5;
    let cy = h * 0.54;
    let radius = w.min(h) * 0.36;

    let phase = (t * 0.8).sin() * 0.5 + 0.5;
    let speed = (phase * 180.0).round() as u32;
    let rpm = 900.0 + phase * 5200.0;

    let arc_color = if phase > 0.78 {
        Color::rgb(0xeb4137)
    } else if phase > 0.5 {
        Color::rgb(0xf5b92d)
    } else {
        Color::rgb(0x28d278)
    };
    canvas.stroke(Shape::arc((cx, cy), radius, 135.0, (270.0 * phase).max(2.0)), 14.0, arc_color);

    let needle_deg = 135.0 + 270.0 * phase + 90.0;
    canvas.place((cx, cy), needle_deg, |c| {
        c.fill(
            Shape::polygon(&[(-4.0, 14.0), (0.0, -(radius - 14.0)), (4.0, 14.0)]),
            Color::rgb(0xf04637),
        );
        c.fill(Shape::circle((0.0, 0.0), 9.0), Color::rgb(0xff_ff_ff));
    });

    canvas.text(
        &format!("{speed}"),
        (cx, cy + radius * 0.42),
        &TextStyle::readout(42.0, Color::rgb(0xff_ff_ff)).align(Align::Center),
    );
    canvas.text(
        "km/h",
        (cx, cy + radius * 0.68),
        &TextStyle::new(16.0, Color::rgb(0x9baac3)).align(Align::Center),
    );

    if w >= 600.0 {
        canvas.image(icon, (42.0, 44.0), (32.0, 32.0));
        canvas.text(
            &format!("{rpm:.0} rpm"),
            (86.0, 60.0),
            &TextStyle::new(20.0, Color::rgb(0xff_ff_ff)),
        );
        canvas.text(
            "WMDM 30fps",
            (42.0, 100.0),
            &TextStyle::new(14.0, Color::rgb(0x78d2a0)).on_baseline(),
        );
    }
}

#[cfg(target_os = "linux")]
fn read_proc_stats() -> (u64, u64, usize) {
    let mut rss = 0u64;
    let mut threads = 0u64;
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:")
                && let Some(val) = rest.split_whitespace().next()
            {
                rss = val.parse().unwrap_or(0);
            } else if let Some(rest) = line.strip_prefix("Threads:")
                && let Some(val) = rest.split_whitespace().next()
            {
                threads = val.parse().unwrap_or(0);
            }
        }
    }
    let fds = std::fs::read_dir("/proc/self/fd").map(|d| d.count()).unwrap_or(0);
    (rss, threads, fds)
}

#[cfg(target_os = "linux")]
fn read_rss_kb() -> u64 {
    read_proc_stats().0
}
