//! Live head-unit picture + sound probe running Drive-in's unified `Player` + `PatternDecoder`
//! (`--features test-decoder`) inside `nac_app::gles_window`.
//!
//! Uses real `SafetyGate::read(car)` (CAN ignition, speed, and parking brake) and real
//! `nac_app::Window` visibility (`Window::Open` / `Window::Covered` / `Window::Closed`).
//!
//! Control files watched in `NAC_PIC_CTRL`:
//!   - `seek`: triggers an in-session seek to 30 s (once per file creation; remove to re-arm).
//!   - `call`: while present, feeds `SoundNotice::Paused`; when removed, `SoundNotice::Playing`.
//!   - `resume`: calls `player.resume()` (once per file creation; remove to re-arm).
//!   - `stop`: stops playback and exits cleanly.

#[cfg(all(unix, feature = "test-decoder"))]
fn main() -> std::process::ExitCode {
    use std::env;
    use std::fs;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use drive_in::player::Player;
    use drive_in::player::state::{PlayerState, SafetyGate};
    use drive_in::player::stream::{PlayItem, PlexTarget};
    use nac_app::{Car, SoundNotice, Touch, Window, WindowAction, WindowApp};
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

    let ts_path = env::var("NAC_PIC_TS").unwrap_or_else(|_| "/tmp/player-pic/film.ts".into());
    let ctrl_dir =
        PathBuf::from(env::var("NAC_PIC_CTRL").unwrap_or_else(|_| "/tmp/player-pic/ctrl".into()));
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

    struct ProbeApp {
        player: Player,
        ctrl_dir: PathBuf,
        started: bool,
        base_url: String,
        in_call: bool,
        seek_armed: bool,
        resume_armed: bool,
        last_window: Option<Window>,
        last_safe: Option<bool>,
        last_sync_log: Instant,
        srv_done: Arc<AtomicBool>,
    }

    impl WindowApp for ProbeApp {
        fn update(&mut self, car: &Car, window: Window, _elapsed: Duration) -> WindowAction {
            let gate = SafetyGate::read(car);
            if self.last_safe != Some(gate.safe) {
                self.last_safe = Some(gate.safe);
                eprintln!("PROBE_SAFE={} reason={:?}", gate.safe, gate.reason);
            }
            self.player.on_safety(gate);

            if self.last_window != Some(window) {
                self.last_window = Some(window);
                eprintln!("PROBE_WINDOW={window:?}");
            }
            self.player.on_picture_visible(window == Window::Open);

            if !self.started && window == Window::Open && gate.safe {
                self.started = true;
                self.player.start(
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
                    0,
                    None,
                );
                eprintln!("PROBE_STARTED");
            }

            let want_call = self.ctrl_dir.join("call").exists();
            if want_call != self.in_call {
                self.in_call = want_call;
                self.player.on_sound(if want_call {
                    SoundNotice::Paused
                } else {
                    SoundNotice::Playing
                });
                eprintln!("PROBE_CALL={want_call}");
            }

            let want_seek = self.ctrl_dir.join("seek").exists();
            if want_seek && self.seek_armed {
                self.seek_armed = false;
                self.player.seek(30_000);
                eprintln!("PROBE_SEEK=30000");
            } else if !want_seek {
                self.seek_armed = true;
            }

            let want_resume = self.ctrl_dir.join("resume").exists();
            if want_resume && self.resume_armed {
                self.resume_armed = false;
                self.player.resume();
                eprintln!("PROBE_RESUME");
            } else if !want_resume {
                self.resume_armed = true;
            }

            self.player.step();

            if self.last_sync_log.elapsed() >= Duration::from_secs(1)
                && matches!(self.player.state(), PlayerState::Active(a) if a.runs())
                && let (Some(vpts), Some(apts)) =
                    (self.player.displayed_pts_us(), self.player.audio_clock_us())
            {
                let delta_ms = ((vpts as i64) - (apts as i64)) / 1000;
                eprintln!("SYNC_LOG video_pts_us={vpts} audio_pts_us={apts} delta_ms={delta_ms}");
                self.last_sync_log = Instant::now();
            }

            if self.ctrl_dir.join("stop").exists() {
                return WindowAction::Close;
            }
            WindowAction::Keep
        }

        fn draw(&self, _canvas: &mut Canvas) {}

        fn video_frame(&self) -> Option<Nv12Frame> {
            self.player.current_video_frame().cloned()
        }

        fn touch(&mut self, _touch: Touch) {}

        fn sound(&mut self, notice: SoundNotice) {
            eprintln!("PROBE_SOUND={notice:?}");
            self.player.on_sound(notice);
        }

        fn take_sound_request(&mut self) -> Option<bool> {
            self.player.take_sound_request()
        }

        fn on_stop(&mut self) {
            self.player.shutdown(Instant::now() + Duration::from_millis(2500));
            self.srv_done.store(true, Ordering::Release);
        }
    }

    let mut cfg = Config::default().with_root_store(roots);
    cfg.clock = Arc::new(CertValidClock);
    let app = ProbeApp {
        player: Player::new(cfg),
        ctrl_dir,
        started: false,
        base_url: format!("https://127.0.0.1:{port}"),
        in_call: false,
        seek_armed: true,
        resume_armed: true,
        last_window: None,
        last_safe: None,
        last_sync_log: Instant::now() - Duration::from_secs(10),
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
