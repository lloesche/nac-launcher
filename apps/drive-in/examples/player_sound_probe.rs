//! Live head-unit sound probe exercising Drive-in's unified `Player` controller (`PlayerMachine` +
//! `PlexStream` + `PlaybackSession` -> `TsDemuxer` -> `AacDecoder` -> corked `PulseOutput` with
//! `application.process.binary=internet`) against an in-process HTTPS fake Plex HLS server and
//! `nac-launcher`'s `/run/nac-launcher/window.sock`.
//!
//! Usage (on the unit):
//!   `player_sound_probe <ts_path> <ctrl_dir>`
//!
//! Control files watched in `<ctrl_dir>`:
//!   - `pause`: while present, calls `player.pause()`; when removed, `player.resume()`.
//!   - `call`: while present, feeds `SoundNotice::Paused`; when removed, `SoundNotice::Playing`.
//!   - `unsafe`: feeds `SafetyGate { safe: false }` (0 ms stop).
//!   - `stop`: calls `player.stop()` and exits cleanly.

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    use std::env;
    use std::fs;
    use std::io::{self, BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::process::ExitCode;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use drive_in::player::Player;
    use drive_in::player::state::{PlayerState, SafetyGate};
    use drive_in::player::stream::{PlayItem, PlexTarget};
    use nac_app::SoundNotice;
    use nac_app::runtime::handover::{ClientMsg, ServerMsg, WINDOW_SOCK_PATH};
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

    let args: Vec<String> = env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: {} <ts_path> <ctrl_dir>", args[0]);
        return ExitCode::FAILURE;
    }
    let ts_bytes = match fs::read(&args[1]) {
        Ok(b) => Arc::new(b),
        Err(err) => {
            eprintln!("read {}: {err}", args[1]);
            return ExitCode::FAILURE;
        }
    };
    let ctrl_dir = Path::new(&args[2]);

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
    let stop_seen = Arc::new(AtomicBool::new(false));
    let stop_seen_bg = Arc::clone(&stop_seen);
    let ts_bg = Arc::clone(&ts_bytes);

    let srv_handle = thread::spawn(move || {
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
                let mut m = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:10\n");
                for i in 0..12 {
                    m.push_str(&format!("#EXTINF:10.0,\n{i:05}.ts\n"));
                }
                m.push_str("#EXT-X-ENDLIST\n");
                m.into_bytes()
            } else if path.ends_with(".ts") {
                (*ts_bg).clone()
            } else {
                if path.contains("/stop") {
                    stop_seen_bg.store(true, Ordering::Release);
                }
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

    let mut sock = match UnixStream::connect(WINDOW_SOCK_PATH) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("connect {WINDOW_SOCK_PATH}: {err}");
            srv_done.store(true, Ordering::Release);
            let _ = srv_handle.join();
            return ExitCode::FAILURE;
        }
    };
    let _ = sock.set_write_timeout(Some(Duration::from_secs(5)));
    let reader_sock = sock.try_clone().expect("clone sock");
    let _ = reader_sock.set_read_timeout(Some(Duration::from_millis(20)));
    let mut reader = BufReader::new(reader_sock);

    let hello = ClientMsg::Hello { id: "drive-in".into(), had_window: false }.encode();
    if sock.write_all(&hello).is_err() {
        eprintln!("send HELLO failed");
        srv_done.store(true, Ordering::Release);
        let _ = srv_handle.join();
        return ExitCode::FAILURE;
    }

    let mut cfg = Config::default().with_root_store(roots);
    cfg.clock = Arc::new(CertValidClock);
    let mut player = Player::new(cfg);
    player.on_safety(SafetyGate { safe: true, reason: None });
    player.on_picture_visible(true);
    player.start(
        PlexTarget {
            base_url: format!("https://127.0.0.1:{port}"),
            token: "probe-token".into(),
            client_id: "probe-client".into(),
        },
        PlayItem {
            rating_key: "42".into(),
            key: "/library/metadata/42".into(),
            duration_ms: 120_000,
        },
        0,
        None,
    );

    let mut saw_sound_lost = false;
    let mut auto_sound_on_after_lost = 0usize;
    let mut last_clock_log = Instant::now() - Duration::from_secs(10);
    let mut user_paused = false;
    let mut in_call = false;
    let mut line = String::new();
    let deadline = Instant::now() + Duration::from_secs(120);

    let flush_sound_req =
        |player: &mut Player, sock: &mut UnixStream, saw_lost: bool, auto_after: &mut usize| {
            if let Some(want_on) = player.take_sound_request() {
                if want_on {
                    if saw_lost {
                        *auto_after += 1;
                    }
                    let _ = sock.write_all(&ClientMsg::SoundOn.encode());
                    println!("SENT_SOUND_ON");
                } else {
                    let _ = sock.write_all(&ClientMsg::SoundOff.encode());
                    println!("SENT_SOUND_OFF");
                }
                let _ = io::stdout().flush();
            }
        };

    while Instant::now() < deadline {
        if ctrl_dir.join("unsafe").exists() {
            player.on_safety(SafetyGate { safe: false, reason: Some("parking brake released") });
            flush_sound_req(&mut player, &mut sock, saw_sound_lost, &mut auto_sound_on_after_lost);
            println!("STOPPED_UNSAFE");
            let _ = io::stdout().flush();
            break;
        }
        if ctrl_dir.join("stop").exists() {
            player.stop();
            flush_sound_req(&mut player, &mut sock, saw_sound_lost, &mut auto_sound_on_after_lost);
            println!("STOPPED_USER");
            let _ = io::stdout().flush();
            break;
        }

        let want_pause = ctrl_dir.join("pause").exists();
        if want_pause != user_paused {
            user_paused = want_pause;
            if want_pause {
                player.pause();
            } else {
                player.resume();
            }
            flush_sound_req(&mut player, &mut sock, saw_sound_lost, &mut auto_sound_on_after_lost);
        }

        let want_call = ctrl_dir.join("call").exists();
        if want_call != in_call {
            in_call = want_call;
            player.on_sound(if want_call { SoundNotice::Paused } else { SoundNotice::Playing });
            flush_sound_req(&mut player, &mut sock, saw_sound_lost, &mut auto_sound_on_after_lost);
        }

        player.step();
        flush_sound_req(&mut player, &mut sock, saw_sound_lost, &mut auto_sound_on_after_lost);

        if last_clock_log.elapsed() >= Duration::from_secs(1)
            && matches!(player.state(), PlayerState::Active(a) if a.runs())
            && let Some(clk) = player.audio_clock_us()
        {
            println!("PCM_CLOCK={clk}");
            let _ = io::stdout().flush();
            last_clock_log = Instant::now();
        }

        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => match ServerMsg::parse(&line) {
                Some(ServerMsg::SoundPlaying) => {
                    println!("SOUND_PLAYING");
                    let _ = io::stdout().flush();
                    player.on_sound(SoundNotice::Playing);
                    flush_sound_req(
                        &mut player,
                        &mut sock,
                        saw_sound_lost,
                        &mut auto_sound_on_after_lost,
                    );
                }
                Some(ServerMsg::SoundPaused) => {
                    println!("SOUND_PAUSED");
                    let _ = io::stdout().flush();
                    player.on_sound(SoundNotice::Paused);
                    flush_sound_req(
                        &mut player,
                        &mut sock,
                        saw_sound_lost,
                        &mut auto_sound_on_after_lost,
                    );
                }
                Some(ServerMsg::SoundLost) => {
                    println!("SOUND_LOST");
                    let _ = io::stdout().flush();
                    saw_sound_lost = true;
                    player.on_sound(SoundNotice::Lost);
                    flush_sound_req(
                        &mut player,
                        &mut sock,
                        saw_sound_lost,
                        &mut auto_sound_on_after_lost,
                    );
                    thread::sleep(Duration::from_millis(300));
                    break;
                }
                _ => {}
            },
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => break,
        }

        if matches!(player.state(), PlayerState::Stopped { .. } | PlayerState::Idle) {
            break;
        }
    }

    player.shutdown(Instant::now() + Duration::from_millis(2500));
    println!("PLEX_STOP_SEEN={}", stop_seen.load(Ordering::Acquire));
    println!("AUTO_SOUND_ON_AFTER_LOST={auto_sound_on_after_lost}");
    let _ = io::stdout().flush();

    srv_done.store(true, Ordering::Release);
    let _ = srv_handle.join();
    ExitCode::SUCCESS
}

#[cfg(not(unix))]
fn main() -> std::process::ExitCode {
    std::process::ExitCode::SUCCESS
}
