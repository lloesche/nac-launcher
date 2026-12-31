//! Live head-unit touch probe running Drive-in's real `PlaybackUi`, `playback_draw`, `Player`,
//! and `PatternDecoder` (`--features test-decoder`) inside `nac_app::gles_window`.
//!
//! Starts on a single library tile; tapping it opens the real playback controls page so live tests
//! can exercise every touch interaction: start, hide, pause, resume, tap-seek, drag-seek, real
//! CAN brake release (`parked-only`), brake re-engage (`resume` on black), and Back.

#[cfg(all(unix, feature = "test-decoder"))]
fn main() -> std::process::ExitCode {
    use std::env;
    use std::fs;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use drive_in::pages::playback::{PlaybackHost, PlaybackInfo};
    use drive_in::player::stream::{PlayItem, PlexTarget};
    use nac_app::{Car, Color, Shape, SoundNotice, Touch, Window, WindowAction, WindowApp};
    use nac_draw::{Canvas, Nv12Frame};
    use nac_http::{Clock, Config};
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use rustls::{RootCertStore, ServerConfig, ServerConnection, StreamOwned};

    #[derive(Debug)]
    struct CertValidClock;
    impl Clock for CertValidClock {
        fn now(&self) -> SystemTime {
            let min = UNIX_EPOCH + Duration::from_secs(nac_http::MIN_VALID_UNIX_SECS + 86_400);
            SystemTime::now().max(min)
        }
    }

    let ts_path = env::var("NAC_PIC_TS").unwrap_or_else(|_| "/tmp/player-page/film.ts".into());
    let ts_bytes = Arc::new(fs::read(&ts_path).expect("read NAC_PIC_TS"));

    let ca_key = KeyPair::generate().unwrap();
    let mut ca = CertificateParams::default();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = ca.self_signed(&ca_key).unwrap();
    let key = KeyPair::generate().unwrap();
    let cert = CertificateParams::new(vec!["127.0.0.1".into()])
        .unwrap()
        .signed_by(&key, &ca, &ca_key)
        .unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(ca.der().clone()).unwrap();
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls_cfg = Arc::new(
        ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
            )
            .unwrap(),
    );

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake plex");
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let srv_done = Arc::new(AtomicBool::new(false));
    let srv_done_bg = Arc::clone(&srv_done);
    let ts_bg = Arc::clone(&ts_bytes);

    let _srv = thread::spawn(move || {
        while !srv_done_bg.load(Ordering::Acquire) {
            let Ok((tcp, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            let _ = tcp.set_nonblocking(false);
            let _ = tcp.set_read_timeout(Some(Duration::from_secs(2)));
            let Ok(conn) = ServerConnection::new(Arc::clone(&tls_cfg)) else { continue };
            let mut sock = StreamOwned::new(conn, tcp);
            let mut buf = [0u8; 4096];
            let Ok(n) = sock.read(&mut buf) else { continue };
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req.lines().next().unwrap_or("").split_whitespace().nth(1).unwrap_or("/");
            let body: Vec<u8> = if path.starts_with("/video/:/transcode/universal/decision") {
                br#"{"MediaContainer":{"generalDecisionCode":1000}}"#.to_vec()
            } else if path.starts_with("/video/:/transcode/universal/start.m3u8") {
                b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1328000\nbase/index.m3u8\n".to_vec()
            } else if path.ends_with("/index.m3u8") {
                let mut m = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:60\n");
                for i in 0..30 {
                    m.push_str(&format!("#EXTINF:60.0,\n{i:05}.ts\n"));
                }
                m.push_str("#EXT-X-ENDLIST\n");
                m.into_bytes()
            } else if path.ends_with(".ts") {
                (*ts_bg).clone()
            } else {
                Vec::new()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes());
            let _ = sock.write_all(&body);
            let _ = sock.flush();
        }
    });

    struct PageProbeApp {
        playback: PlaybackHost,
        http_cfg: Config,
        base_url: String,
        srv_done: Arc<AtomicBool>,
    }

    impl WindowApp for PageProbeApp {
        fn update(&mut self, car: &Car, window: Window, elapsed: Duration) -> WindowAction {
            let ended = self.playback.update(car, window, elapsed);
            if ended {
                eprintln!("PAGE_ENDED");
            }
            WindowAction::Keep
        }

        fn draw(&self, canvas: &mut Canvas) {
            if self.playback.draw(canvas) {
                return;
            }
            // Simple library screen with a distinct orange film tile at (100..260, 100..220).
            canvas.fill(Shape::rectangle((0.0, 0.0), (800.0, 424.0), 0.0), Color::rgb(0x101827));
            canvas
                .fill(Shape::rectangle((100.0, 100.0), (160.0, 120.0), 8.0), Color::rgb(0xee8822));
        }

        fn video_frame(&self) -> Option<Nv12Frame> {
            self.playback.video_frame()
        }

        fn touch(&mut self, touch: Touch) {
            if self.playback.is_active() {
                if let Some(cmd) = self.playback.touch(touch) {
                    if matches!(
                        cmd,
                        drive_in::pages::playback::PlaybackCommand::Resume
                            | drive_in::pages::playback::PlaybackCommand::Retry
                    ) {
                        self.playback.resume();
                    }
                    eprintln!("PAGE_CMD={cmd:?}");
                }
                return;
            }
            if let Touch::Up { x, y } = touch
                && (100..=260).contains(&x)
                && (100..=220).contains(&y)
            {
                let info = PlaybackInfo {
                    title: "Amber Relay".into(),
                    subtitle: Some("S2 E2 · The Last Frequency".into()),
                    duration_ms: 1_800_000,
                };
                self.playback.open(
                    self.http_cfg.clone(),
                    PlexTarget {
                        base_url: self.base_url.clone(),
                        token: "probe-token".into(),
                        client_id: "probe-client".into(),
                    },
                    PlayItem {
                        rating_key: "42".into(),
                        key: "/library/metadata/42".into(),
                        duration_ms: 1_800_000,
                    },
                    info,
                    0,
                    None,
                );
                eprintln!("PAGE_OPENED");
            }
        }

        fn sound(&mut self, notice: SoundNotice) {
            self.playback.sound(notice);
        }

        fn take_sound_request(&mut self) -> Option<bool> {
            self.playback.take_sound_request()
        }

        fn on_stop(&mut self) {
            self.playback.on_stop();
            self.srv_done.store(true, Ordering::Release);
        }
    }

    let mut cfg = Config::default().with_root_store(roots);
    cfg.clock = Arc::new(CertValidClock);
    let app = PageProbeApp {
        playback: PlaybackHost::new(),
        http_cfg: cfg,
        base_url: format!("https://127.0.0.1:{port}"),
        srv_done,
    };

    #[cfg(all(target_arch = "arm", target_os = "linux", target_env = "gnu"))]
    {
        nac_app::gles_window(app)
    }
    #[cfg(not(all(target_arch = "arm", target_os = "linux", target_env = "gnu")))]
    {
        nac_app::window(app)
    }
}

#[cfg(not(all(unix, feature = "test-decoder")))]
fn main() -> std::process::ExitCode {
    std::process::ExitCode::SUCCESS
}
