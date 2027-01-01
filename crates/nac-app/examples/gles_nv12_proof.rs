//! Live `nactwin` proof for `nac_app::gles_window`: renders a moving 800x424 NV12 test picture
//! (2 px coloured outer border + moving bright bar) on the touchscreen, logs frame count / FPS /
//! handover timings, and supports clean close on tap.
//!
//! Started by the launcher, it also shows the picture on the top screen. A tap on the left third of
//! the touchscreen closes the window (the picture on the top screen goes on), one in the middle
//! moves the picture to the top screen and back, and one on the right gives the top screen back.
//! While the picture is on the top screen, the touchscreen shows these three as buttons.

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use std::process::{Command, ExitCode};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use nac_app::{
        Align, Canvas, Car, Color, Nv12ColorSpace, Nv12Frame, Shape, SubmitTiming, TextStyle,
        TopNotice, Touch, Window, WindowAction, WindowApp,
    };

    if std::env::args().nth(1).as_deref() == Some("--self-test") {
        return run_self_test();
    }
    #[cfg(all(target_arch = "arm", target_os = "linux", target_env = "gnu"))]
    if std::env::args().nth(1).as_deref() == Some("--compare-nv12") {
        return run_compare_nv12();
    }

    #[cfg(all(target_arch = "arm", target_os = "linux", target_env = "gnu"))]
    fn run_compare_nv12() -> ExitCode {
        // Test cropped 754x424 frame inside 768x432 stride with BT.601 colour bars and red/blue
        // UV order check, comparing live GLES2 readback against pure-Rust reference RGBA.
        let stride = 768u32;
        let coded_h = 432u32;
        let crop = (6u32, 4u32, 754u32, 424u32);
        let mut y = vec![16u8; (stride * coded_h) as usize];
        let mut uv = vec![128u8; (stride * (coded_h / 2)) as usize];
        for row in crop.1..(crop.1 + crop.3) {
            for col in crop.0..(crop.0 + crop.2) {
                let rel_x = col - crop.0;
                let (yv, uv_u, uv_v) = if rel_x < 250 {
                    (81u8, 90u8, 240u8) // red
                } else if rel_x < 500 {
                    (145u8, 54u8, 34u8) // green
                } else {
                    (41u8, 240u8, 110u8) // blue
                };
                y[(row * stride + col) as usize] = yv;
                let off = ((row / 2) * stride + (col / 2) * 2) as usize;
                uv[off] = uv_u;
                uv[off + 1] = uv_v;
            }
        }
        let frame = Nv12Frame {
            id: 1,
            y: Arc::from(y),
            uv: Arc::from(uv),
            stride,
            coded_height: coded_h,
            crop,
            dest: (0, 0, crop.2, crop.3),
            color_space: Nv12ColorSpace::Bt601,
        };
        match nac_draw::top_screen::compare_nv12_on_unit(
            nac_app::runtime::handover::WINDOW_SURFACE_NAME,
            800,
            425,
            &frame,
        ) {
            Ok((ref_img, gles_img)) => {
                let mut max_diff = 0u8;
                let mut sum_diff = 0u64;
                let mut samples = 0u64;
                let (ref_w, _) = ref_img.size();
                let (gles_w, _) = gles_img.size();
                // Sample interior of each colour bar (away from 2-px chroma subsampling boundary).
                for row in (10..crop.3 - 10).step_by(8) {
                    for col in [100u32, 375, 625] {
                        let r_off = ((row * ref_w + col) * 4) as usize;
                        let g_off = ((row * gles_w + col) * 4) as usize;
                        for ch in 0..3 {
                            let d = ref_img.pixels()[r_off + ch]
                                .abs_diff(gles_img.pixels()[g_off + ch]);
                            max_diff = max_diff.max(d);
                            sum_diff += u64::from(d);
                            samples += 1;
                        }
                    }
                }
                let mean = sum_diff as f64 / samples.max(1) as f64;
                println!("NV12_COMPARE mean_diff={mean:.2} max_diff={max_diff}");
                if max_diff <= 8 { ExitCode::SUCCESS } else { ExitCode::FAILURE }
            }
            Err(e) => {
                eprintln!("NV12_COMPARE_ERR: {e}");
                ExitCode::FAILURE
            }
        }
    }

    fn wayland_pid() -> String {
        if let Ok(out) = Command::new("sh")
            .args(["-c", "ps | grep wayland-viv-com | grep -v grep | awk '{print $1}' | head -n 1"])
            .output()
        {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if !s.is_empty() {
                return s;
            }
        }
        "unknown".to_owned()
    }

    fn run_self_test() -> ExitCode {
        let sock_path = nac_app::runtime::handover::WINDOW_SOCK_PATH;
        if let Some(parent) = std::path::Path::new(sock_path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::remove_file(sock_path);
        let pid_before = wayland_pid();
        println!("[GLES-PROOF] wayland PID before = {pid_before}");

        let listener = UnixListener::bind(sock_path).expect("bind handover sock");
        let exe = std::env::current_exe().expect("current_exe");
        let mut child = Command::new(&exe)
            .env("NAC_APP_ID", "gles-proof")
            .env("XDG_RUNTIME_DIR", "/tmp")
            .spawn()
            .expect("spawn gles_nv12_proof child");

        let (mut conn, _) = listener.accept().expect("accept child");
        conn.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let mut buf = [0u8; 256];
        let n = conn.read(&mut buf).expect("read HELLO");
        let hello = String::from_utf8_lossy(&buf[..n]);
        println!("[GLES-PROOF] got: {}", hello.trim());
        assert!(hello.starts_with("HELLO "), "unexpected hello: {hello}");

        println!("[GLES-PROOF] 1. SHOW (10 s active NV12 drawing)...");
        conn.write_all(b"SHOW\n").expect("send SHOW");
        std::thread::sleep(Duration::from_secs(10));

        println!("[GLES-PROOF] 2. COVERED 1 (2.5 s — must keep ticking, never block)...");
        conn.write_all(b"COVERED 1\n").expect("send COVERED 1");
        std::thread::sleep(Duration::from_millis(2500));

        println!("[GLES-PROOF] 3. COVERED 0 (1.5 s — resume drawing)...");
        conn.write_all(b"COVERED 0\n").expect("send COVERED 0");
        std::thread::sleep(Duration::from_millis(1500));

        println!("[GLES-PROOF] 4. RELEASE (expect RELEASED)...");
        conn.write_all(b"RELEASE\n").expect("send RELEASE");
        let n = conn.read(&mut buf).expect("read RELEASED");
        let rel = String::from_utf8_lossy(&buf[..n]);
        println!("[GLES-PROOF] got: {}", rel.trim());
        assert!(rel.contains("RELEASED"), "expected RELEASED, got {rel}");

        println!("[GLES-PROOF] 5. SHOW then SIGKILL while drawing...");
        conn.write_all(b"SHOW\n").expect("send SHOW 2");
        std::thread::sleep(Duration::from_millis(1500));
        let _ = child.kill();
        let _ = child.wait();
        drop(conn);
        drop(listener);
        let _ = std::fs::remove_file(sock_path);
        std::thread::sleep(Duration::from_secs(1));

        let pid_after = wayland_pid();
        println!("[GLES-PROOF] wayland PID after  = {pid_after}");
        if pid_before != pid_after {
            eprintln!("[GLES-PROOF] ERROR: wayland PID changed! Dumping journalctl -u wayland:");
            if let Ok(out) = Command::new("journalctl")
                .args(["-u", "wayland", "-n", "100", "--no-pager"])
                .output()
            {
                eprintln!("{}", String::from_utf8_lossy(&out.stdout));
            }
            return ExitCode::FAILURE;
        }
        println!("[GLES-PROOF] PASS: wayland PID unchanged");
        ExitCode::SUCCESS
    }

    const STRIDE: u32 = 800;
    const CODED_H: u32 = 432;
    const VIS_W: u32 = 800;
    const VIS_H: u32 = 424;

    struct Nv12ProofApp {
        y_buf: Vec<u8>,
        uv_buf: Vec<u8>,
        frame_id: u64,
        presented: u64,
        upload_sum_us: u64,
        draw_sum_us: u64,
        upload_max_us: u64,
        draw_max_us: u64,
        started: Option<Instant>,
        last_log: Instant,
        close_requested: bool,
        /// The top screen is ours, or asked for.
        wants_top: bool,
        has_top: bool,
        /// The picture belongs on the top screen; until we have that, it stays on the touchscreen.
        to_top: bool,
    }

    impl Nv12ProofApp {
        fn new() -> Self {
            let y_buf = vec![24u8; (STRIDE * CODED_H) as usize];
            let uv_buf = vec![128u8; (STRIDE * (CODED_H / 2)) as usize];
            let mut app = Self {
                y_buf,
                uv_buf,
                frame_id: 0,
                presented: 0,
                upload_sum_us: 0,
                draw_sum_us: 0,
                upload_max_us: 0,
                draw_max_us: 0,
                started: None,
                last_log: Instant::now(),
                close_requested: false,
                wants_top: false,
                has_top: false,
                to_top: false,
            };
            app.paint_nv12(0);
            app
        }

        fn paint_nv12(&mut self, step: u64) {
            let stride = STRIDE as usize;
            let bar_x = ((step * 12) % (VIS_W as u64 - 48)) as usize;

            // Dark background + moving bright vertical bar.
            for row in 0..VIS_H as usize {
                let row_off = row * stride;
                let base = &mut self.y_buf[row_off..row_off + VIS_W as usize];
                base.fill(28);
                base[bar_x..bar_x + 48].fill(220);
            }
            // 2 px bright outer border (top/bottom/left/right) to verify exact crop.
            for row in 0..2 {
                let off = row * stride;
                self.y_buf[off..off + VIS_W as usize].fill(235);
            }
            for row in (VIS_H as usize - 2)..VIS_H as usize {
                let off = row * stride;
                self.y_buf[off..off + VIS_W as usize].fill(235);
            }
            for row in 0..VIS_H as usize {
                let off = row * stride;
                self.y_buf[off] = 235;
                self.y_buf[off + 1] = 235;
                self.y_buf[off + VIS_W as usize - 2] = 235;
                self.y_buf[off + VIS_W as usize - 1] = 235;
            }

            // Neutral chroma with a subtle tint on the moving bar.
            self.uv_buf.fill(128);
            for row in 0..(VIS_H as usize / 2) {
                let off = row * stride;
                for x in (bar_x / 2)..((bar_x + 48) / 2) {
                    self.uv_buf[off + x * 2] = 180;
                    self.uv_buf[off + x * 2 + 1] = 90;
                }
            }
        }
    }

    impl Nv12ProofApp {
        fn on_top(&self) -> bool {
            self.has_top && self.to_top
        }

        fn leave_top(&mut self) {
            self.wants_top = false;
            self.has_top = false;
            self.to_top = false;
        }

        fn picture(&self) -> Nv12Frame {
            Nv12Frame {
                id: self.frame_id,
                y: Arc::from(self.y_buf.as_slice()),
                uv: Arc::from(self.uv_buf.as_slice()),
                stride: STRIDE,
                coded_height: CODED_H,
                crop: (0, 0, VIS_W, VIS_H),
                dest: Nv12Frame::fit_dest(VIS_W, VIS_H, 800, 425),
                color_space: Nv12ColorSpace::Bt601,
            }
        }
    }

    impl WindowApp for Nv12ProofApp {
        fn update(&mut self, _car: &Car, window: Window, _elapsed: Duration) -> WindowAction {
            if self.close_requested {
                self.close_requested = false;
                return WindowAction::Close;
            }
            if window == Window::Open || self.on_top() {
                if self.started.is_none() {
                    self.started = Some(Instant::now());
                }
                self.frame_id += 1;
                self.paint_nv12(self.frame_id);
            }
            if self.last_log.elapsed() >= Duration::from_secs(1) {
                self.last_log = Instant::now();
                let secs = self.started.map_or(0.0, |t| t.elapsed().as_secs_f64()).max(0.001);
                let fps = self.presented as f64 / secs;
                let avg_up = self.upload_sum_us.checked_div(self.presented).unwrap_or(0);
                let avg_dr = self.draw_sum_us.checked_div(self.presented).unwrap_or(0);
                eprintln!(
                    "GLES_NV12_PROOF window={window:?} top={} frame={} presented={} fps={fps:.1} upload_avg_us={avg_up} upload_max_us={} draw_avg_us={avg_dr} draw_max_us={}",
                    self.on_top(),
                    self.frame_id,
                    self.presented,
                    self.upload_max_us,
                    self.draw_max_us
                );
            }
            WindowAction::Keep
        }

        fn video_frame(&self) -> Option<Nv12Frame> {
            (!self.on_top()).then(|| self.picture())
        }

        fn wants_top_screen(&self) -> bool {
            self.wants_top
        }

        fn top_frame(&self) -> Option<Nv12Frame> {
            self.to_top.then(|| self.picture())
        }

        fn top_screen(&mut self, notice: TopNotice) {
            eprintln!("GLES_NV12_PROOF top screen: {notice:?}");
            self.has_top = notice == TopNotice::Yours;
            if !self.has_top {
                self.leave_top();
            }
        }

        fn draw(&self, canvas: &mut Canvas) {
            // Leave canvas empty during fullscreen NV12 video so GlesSurfaceRenderer skips the
            // femtovg FBO pass completely and draws only the 2-texture NV12 quad.
            if !self.on_top() {
                return;
            }
            let (width, height) = canvas.size();
            let style = TextStyle::new(28.0, Color::rgb(0xffffff)).align(Align::Center);
            canvas.text("Playing on the top screen", (width / 2.0, 120.0), &style);
            let third = width / 3.0;
            for (i, label) in ["Close", "To touchscreen", "Give back"].into_iter().enumerate() {
                let left = third * i as f32;
                let button = Shape::rectangle((left + 10.0, 200.0), (third - 20.0, 150.0), 12.0);
                canvas.fill(button, Color::rgb(0x28405c));
                canvas.text(label, (left + third / 2.0, height * 0.67), &style);
            }
        }

        fn touch(&mut self, touch: Touch) {
            let Touch::Up { x, .. } = touch else {
                return;
            };
            match x * 3 / 800 {
                0 => self.close_requested = true,
                1 => {
                    self.to_top = !self.to_top;
                    self.wants_top |= self.to_top;
                }
                _ => self.leave_top(),
            }
        }

        fn on_submit_timing(&mut self, timing: SubmitTiming) {
            self.presented += 1;
            if self.presented <= 10 {
                eprintln!(
                    "GLES_NV12_FRAME #{} upload_us={} submit_us={}",
                    self.presented, timing.upload_us, timing.submit_us
                );
            }
            self.upload_sum_us += timing.upload_us;
            self.draw_sum_us += timing.submit_us;
            self.upload_max_us = self.upload_max_us.max(timing.upload_us);
            self.draw_max_us = self.draw_max_us.max(timing.submit_us);
        }
    }

    nac_app::gles_window(Nv12ProofApp::new())
}

#[cfg(not(unix))]
fn main() -> std::process::ExitCode {
    eprintln!("gles_nv12_proof runs on Linux ARMv7 only");
    std::process::ExitCode::SUCCESS
}
