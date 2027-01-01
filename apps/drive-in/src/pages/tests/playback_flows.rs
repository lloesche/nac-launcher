//! End-to-end tests driving `DriveIn` itself with `--features test-decoder`:
//! open film, Back, end of film, covered window, film on the top screen, and 401 token renewal without unlinking.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nac_app::{SoundNotice, TopNotice, Window, WindowAction, WindowApp};
use nac_http::{Clock, Config};
use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{RootCertStore, ServerConfig, ServerConnection, StreamOwned};

use super::super::Page;
use super::super::playback::{PlaybackScreen, TopStatus};
use super::Unit;
use crate::player::playback::tests::{PATIENCE, RealTimeSink, TONE_48K_TS, fast_timing};
use crate::player::playback::{RenewedRoute, TokenRefresher};
use crate::player::state::PlaybackError;
use crate::player::stream::PlexTarget;
use crate::plex::{PlayTarget, Request};

#[derive(Debug)]
struct CertValidClock;
impl Clock for CertValidClock {
    fn now(&self) -> SystemTime {
        let min = UNIX_EPOCH + Duration::from_secs(nac_http::MIN_VALID_UNIX_SECS + 86_400);
        SystemTime::now().max(min)
    }
}

fn ts_pkt(pid: u16, pusi: bool, cc: u8, payload: &[u8]) -> [u8; 188] {
    let mut pkt = [0xffu8; 188];
    pkt[0] = 0x47;
    pkt[1] = (if pusi { 0x40 } else { 0x00 }) | ((pid >> 8) as u8 & 0x1f);
    pkt[2] = (pid & 0xff) as u8;
    if payload.len() >= 184 {
        pkt[3] = 0x10 | (cc & 0x0f);
        pkt[4..188].copy_from_slice(&payload[..184]);
    } else {
        pkt[3] = 0x30 | (cc & 0x0f);
        let pad = 183 - payload.len();
        pkt[4] = pad as u8;
        if pad > 0 {
            pkt[5] = 0x00;
        }
        pkt[5 + pad..188].copy_from_slice(payload);
    }
    pkt
}

fn encode_pts(pts_90k: u64) -> [u8; 5] {
    [
        0x21 | (((pts_90k >> 30) & 0x07) << 1) as u8,
        ((pts_90k >> 22) & 0xff) as u8,
        0x01 | (((pts_90k >> 15) & 0x7f) << 1) as u8,
        ((pts_90k >> 7) & 0xff) as u8,
        0x01 | ((pts_90k & 0x7f) << 1) as u8,
    ]
}

/// Segments of a film of more than a minute, which no test sees the end of.
const LONG_FILM: usize = 400;
/// One AAC frame (1024 samples at 48 kHz) in 90 kHz ticks.
const AAC_TICKS: u64 = 1_920;

/// Builds the MPEG-TS segment `index` of a film, with 8 real 48 kHz AAC frames (from `TONE_48K_TS`)
/// and 4 H.264 IDR frames, one for every second AAC frame.
fn tiny_ts(index: u64) -> Vec<u8> {
    let mut out = Vec::new();
    let pat: [u8; 17] =
        [0x00, 0x00, 0xb0, 0x0d, 0x00, 0x01, 0xc1, 0x00, 0x00, 0x00, 0x01, 0xe1, 0x00, 0, 0, 0, 0];
    let pmt: [u8; 27] = [
        0x00, 0x02, 0xb0, 0x17, 0x00, 0x01, 0xc1, 0x00, 0x00, 0xe1, 0x01, 0xf0, 0x00, 0x1b, 0xe1,
        0x01, 0xf0, 0x00, 0x0f, 0xe1, 0x02, 0xf0, 0x00, 0, 0, 0, 0,
    ];
    out.extend_from_slice(&ts_pkt(0x0000, true, 0, &pat));
    out.extend_from_slice(&ts_pkt(0x0100, true, 0, &pmt));

    let mut demux = nac_video::demux::TsDemuxer::new();
    let mut pkts = Vec::new();
    demux.push(TONE_48K_TS, &mut pkts);
    demux.finish(&mut pkts);
    let aac: Vec<_> =
        pkts.into_iter().filter(|p| p.kind == nac_video::demux::StreamKind::AudioAac).collect();

    let mut vcc = 0u8;
    let mut acc = 0u8;
    for (i, a) in (0u64..8).zip(&aac) {
        let pts = 126_000 + (index * 8 + i) * AAC_TICKS;
        if i % 2 == 0 {
            let mut vpes = vec![0x00, 0x00, 0x01, 0xe0, 0x00, 0x00, 0x80, 0x80, 0x05];
            vpes.extend_from_slice(&encode_pts(pts));
            vpes.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21, 0xa0, 0x00]);
            out.extend_from_slice(&ts_pkt(0x0101, true, vcc, &vpes));
            vcc = vcc.wrapping_add(1);
        }

        let mut apes = vec![0x00, 0x00, 0x01, 0xc0, 0x00, 0x00, 0x80, 0x80, 0x05];
        apes.extend_from_slice(&encode_pts(pts));
        apes.extend_from_slice(&a.data);
        for (ci, chunk) in apes.chunks(184).enumerate() {
            out.extend_from_slice(&ts_pkt(0x0102, ci == 0, acc, chunk));
            acc = acc.wrapping_add(1);
        }
    }
    out
}

struct MiniPlex {
    base_url: String,
    http_cfg: Config,
    done: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MiniPlex {
    fn start(segments: usize, required_token: Option<&'static str>) -> Self {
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

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let done_bg = Arc::clone(&done);

        let handle = thread::spawn(move || {
            while !done_bg.load(Ordering::Acquire) {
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
                let path =
                    req.lines().next().unwrap_or("").split_whitespace().nth(1).unwrap_or("/");

                let auth_ok = match required_token {
                    None => true,
                    Some(tok) => req.lines().any(|l| {
                        l.to_ascii_lowercase().starts_with("x-plex-token:")
                            && l.split_once(':').is_some_and(|(_, v)| v.trim() == tok)
                    }),
                };
                if !auth_ok {
                    let _ = sock.write_all(
                        b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    let _ = sock.flush();
                    continue;
                }

                let body: Vec<u8> = if path.starts_with("/video/:/transcode/universal/decision") {
                    br#"{"MediaContainer":{"generalDecisionCode":1000}}"#.to_vec()
                } else if path.starts_with("/video/:/transcode/universal/start.m3u8") {
                    b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1328000\nbase/index.m3u8\n".to_vec()
                } else if path.ends_with("/index.m3u8") {
                    let mut m = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:1\n");
                    for i in 0..segments {
                        m.push_str(&format!("#EXTINF:0.16,\n{i:05}.ts\n"));
                    }
                    m.push_str("#EXT-X-ENDLIST\n");
                    m.into_bytes()
                } else if let Some(name) = path.strip_suffix(".ts") {
                    tiny_ts(name.rsplit('/').next().unwrap().parse().unwrap())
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

        let mut cfg = Config::default().with_root_store(roots);
        cfg.clock = Arc::new(CertValidClock);
        Self {
            base_url: format!("https://127.0.0.1:{port}"),
            http_cfg: cfg,
            done,
            handle: Some(handle),
        }
    }
}

impl Drop for MiniPlex {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn step(unit: &mut Unit) {
    unit.step();
    if unit.app.take_sound_request() == Some(true) {
        unit.app.sound(SoundNotice::Playing);
    }
}

fn unit_with_server(srv: &MiniPlex, token: &str, refresher: Option<TokenRefresher>) -> Unit {
    unit_counting_decoders(srv, token, refresher, &Arc::default())
}

/// `opened` counts how often the film's decoder is opened.
fn unit_counting_decoders(
    srv: &MiniPlex,
    token: &str,
    refresher: Option<TokenRefresher>,
    opened: &Arc<AtomicUsize>,
) -> Unit {
    let opened = Arc::clone(opened);
    let mut unit = Unit::at_home();
    let player = crate::player::Player::with_factories(
        srv.http_cfg.clone(),
        fast_timing(),
        Arc::new(|rate, _| {
            Ok(Box::new(RealTimeSink::with_speed(
                rate,
                Arc::new(std::sync::Mutex::new(Vec::new())),
                Arc::new(AtomicBool::new(false)),
                1,
            )))
        }),
        Arc::new(move |_| {
            opened.fetch_add(1, Ordering::Relaxed);
            Ok(Some(Box::new(crate::player::pattern::PatternDecoder::new())))
        }),
    );
    unit.app.playback.set_player(player);
    unit.line.borrow_mut().play_target = Some(PlayTarget {
        target: PlexTarget {
            base_url: srv.base_url.clone(),
            token: token.into(),
            client_id: "unit-client".into(),
        },
        http: srv.http_cfg.clone(),
        refresh: refresher,
    });
    // Open the first series on Recommended (130, 150); episodes sit at (500, 200).
    unit.tap(130, 150);
    unit.settle();
    step(&mut unit);
    unit.sent();
    unit
}

fn wait_until(unit: &mut Unit, pred: impl Fn(&Unit) -> bool) -> bool {
    let deadline = Instant::now() + PATIENCE;
    while Instant::now() < deadline {
        step(unit);
        if pred(unit) {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    false
}

#[test]
fn drive_in_open_and_back_refreshes_library() {
    let srv = MiniPlex::start(LONG_FILM, None);
    let mut unit = unit_with_server(&srv, "tok", None);

    // Tap first film in the Library grid.
    unit.tap(500, 200);
    assert!(unit.app.playback.is_active(), "tapping a film must open playback");

    assert!(
        wait_until(&mut unit, |u| {
            matches!(u.app.playback.screen(), Some(PlaybackScreen::Controls { loading: false, .. }))
        }),
        "film should reach playing Controls, got {:?}",
        unit.app.playback.screen()
    );

    // Tap Back (36, 36) -> returns to library and requests fresh items.
    unit.sent();
    unit.tap(36, 36);
    assert!(!unit.app.playback.is_active(), "Back must close playback");
    step(&mut unit);
    let sent = unit.sent();
    assert!(
        sent.iter().any(|r| {
            matches!(
                r,
                Request::Episodes { .. }
                    | Request::Seasons { .. }
                    | Request::Items { .. }
                    | Request::Shelves { .. }
            )
        }),
        "returning from playback must ask to refresh the library, sent={sent:?}"
    );
    unit.app.on_stop();
}

#[test]
fn drive_in_end_of_film_returns_to_library() {
    let srv = MiniPlex::start(1, None);
    let mut unit = unit_with_server(&srv, "tok", None);

    unit.tap(500, 200);
    assert!(unit.app.playback.is_active());

    assert!(
        wait_until(&mut unit, |u| !u.app.playback.is_active()),
        "short 1-segment film must reach EOF and return to library, screen={:?}",
        unit.app.playback.screen()
    );
    step(&mut unit);
    let sent = unit.sent();
    assert!(
        sent.iter().any(|r| {
            matches!(
                r,
                Request::Episodes { .. }
                    | Request::Seasons { .. }
                    | Request::Items { .. }
                    | Request::Shelves { .. }
            )
        }),
        "EOF return must refresh the library, sent={sent:?}"
    );
    unit.app.on_stop();
}

#[test]
fn drive_in_covered_window_pauses_picture_and_resumes_when_uncovered() {
    let srv = MiniPlex::start(LONG_FILM, None);
    let mut unit = unit_with_server(&srv, "tok", None);

    unit.tap(500, 200);
    assert!(
        wait_until(&mut unit, |u| u.app.video_frame().is_some()),
        "playing film must produce a video frame"
    );

    // Covering the window turns picture off while keeping playback active.
    unit.window = Window::Covered;
    assert!(
        wait_until(&mut unit, |u| u.app.video_frame().is_none()),
        "covered window must stop returning video frames"
    );
    assert!(unit.app.playback.is_active(), "covered window must keep playback active");

    // Uncovering restores picture.
    unit.window = Window::Open;
    assert!(
        wait_until(&mut unit, |u| u.app.video_frame().is_some()),
        "uncovering window must restore video frames (active={}, screen={:?})",
        unit.app.playback.is_active(),
        unit.app.playback.screen()
    );
    unit.app.on_stop();
}

const TRANSFER: (i32, i32) = (668, 35);

/// It has its sound, and a picture, which may come later.
fn is_playing_with_picture(unit: &Unit) -> bool {
    let screen = unit.app.playback.screen();
    matches!(screen, Some(PlaybackScreen::Controls { loading: false, .. }))
        && unit.app.video_frame().is_some()
}

/// Opens the film and moves it to the top screen, which the launcher gives at once.
fn move_to_top(unit: &mut Unit) {
    unit.tap(500, 200);
    assert!(wait_until(unit, is_playing_with_picture));
    unit.tap(TRANSFER.0, TRANSFER.1);
    assert!(unit.app.wants_top_screen());
    step(unit);
    assert!(unit.app.video_frame().is_some(), "on the touchscreen until the launcher answers");
    assert!(unit.app.top_frame().is_none());
    unit.app.top_screen(TopNotice::Yours);
    // In the same step: without a picture, the library would hide the screen again.
    assert!(unit.app.top_frame().is_some());
    assert!(unit.app.video_frame().is_none());
    step(unit);
}

fn is_on_top(unit: &Unit, status: TopStatus) -> bool {
    matches!(
        unit.app.playback.screen(),
        Some(PlaybackScreen::OnTop { status: now, .. }) if now == status
    )
}

/// Waits for a picture on the top screen that is newer than the present one.
fn film_goes_on_on_top(unit: &mut Unit) -> bool {
    let before = unit.app.top_frame().map(|frame| frame.id);
    wait_until(unit, |u| u.app.top_frame().is_some_and(|frame| Some(frame.id) > before))
}

#[test]
fn a_film_on_the_top_screen_needs_neither_the_window_nor_its_sound() {
    let srv = MiniPlex::start(LONG_FILM, None);
    let opened = Arc::default();
    let mut unit = unit_counting_decoders(&srv, "tok", None, &opened);
    move_to_top(&mut unit);
    for window in [Window::Covered, Window::Open] {
        unit.window = window;
        assert!(film_goes_on_on_top(&mut unit), "{window:?}");
    }
    // "Back" closes the window, and no more.
    unit.tap(36, 35);
    assert_eq!(unit.step(), WindowAction::Close);
    unit.window = Window::Closed;
    assert!(film_goes_on_on_top(&mut unit));
    unit.app.sound(SoundNotice::Lost);
    assert!(film_goes_on_on_top(&mut unit));
    assert_eq!(unit.app.take_sound_request(), None, "the sound is never taken back by itself");
    assert_eq!(opened.load(Ordering::Relaxed), 1, "one decoder all the time");

    unit.window = Window::Open;
    step(&mut unit);
    assert!(is_on_top(&unit, TopStatus::Playing), "{:?}", unit.app.playback.screen());
    // Back on the touchscreen, the user decides about the sound.
    unit.tap(TRANSFER.0, TRANSFER.1);
    step(&mut unit);
    assert!(unit.app.top_frame().is_none());
    assert!(is_paused_with_picture(&unit));
    unit.app.on_stop();
}

/// On the touchscreen, with the last picture and "Resume".
fn is_paused_with_picture(unit: &Unit) -> bool {
    let screen = unit.app.playback.screen();
    matches!(screen, Some(PlaybackScreen::Resume { on_black: false, .. }))
        && unit.app.video_frame().is_some()
}

#[test]
fn a_film_on_the_touchscreen_pauses_when_it_loses_its_sound() {
    let srv = MiniPlex::start(LONG_FILM, None);
    let mut unit = unit_with_server(&srv, "tok", None);
    unit.tap(500, 200);
    assert!(wait_until(&mut unit, is_playing_with_picture));
    unit.app.sound(SoundNotice::Lost);
    step(&mut unit);
    assert!(is_paused_with_picture(&unit));

    // Also while it waits for the top screen.
    unit.tap(400, 212);
    assert!(wait_until(&mut unit, is_playing_with_picture));
    unit.tap(TRANSFER.0, TRANSFER.1);
    step(&mut unit);
    unit.app.sound(SoundNotice::Lost);
    step(&mut unit);
    assert!(is_paused_with_picture(&unit));
    unit.app.on_stop();
}

#[test]
fn a_call_pauses_a_film_on_the_top_screen_and_it_goes_on_afterwards() {
    let srv = MiniPlex::start(LONG_FILM, None);
    let mut unit = unit_with_server(&srv, "tok", None);
    move_to_top(&mut unit);
    assert!(film_goes_on_on_top(&mut unit));
    unit.app.sound(SoundNotice::Paused);
    step(&mut unit);
    assert!(matches!(unit.app.playback.screen(), Some(PlaybackScreen::PhoneCall { .. })));
    assert!(unit.app.top_frame().is_some(), "the last picture stays");
    unit.app.sound(SoundNotice::Playing);
    // Three pictures may have been decoded before the call.
    for _ in 0..5 {
        assert!(film_goes_on_on_top(&mut unit));
    }
    assert!(is_on_top(&unit, TopStatus::Playing));
    unit.app.on_stop();
}

#[test]
fn a_film_that_loses_the_top_screen_waits_to_be_resumed_on_the_touchscreen() {
    let srv = MiniPlex::start(LONG_FILM, None);
    let mut unit = unit_with_server(&srv, "tok", None);
    move_to_top(&mut unit);
    unit.window = Window::Closed;
    step(&mut unit);

    unit.app.top_screen(TopNotice::Lost);
    assert!(!unit.app.wants_top_screen());
    assert!(unit.app.top_frame().is_none());
    assert!(!unit.app.is_idle(), "the paused film must not be lost");
    assert_eq!(unit.app.take_sound_request(), Some(false), "the radio comes back");

    unit.window = Window::Open;
    step(&mut unit);
    assert!(matches!(
        unit.app.playback.screen(),
        Some(PlaybackScreen::Resume { on_black: false, .. })
    ));
    assert!(unit.app.video_frame().is_some(), "with its last picture");
    unit.tap(400, 212);
    assert!(wait_until(&mut unit, |u| {
        matches!(u.app.playback.screen(), Some(PlaybackScreen::Controls { loading: false, .. }))
    }));
    assert!(!unit.app.wants_top_screen());
    unit.app.on_stop();
}

#[test]
fn the_top_screen_is_kept_between_films_until_the_launcher_takes_it() {
    let srv = MiniPlex::start(LONG_FILM, None);
    let mut unit = unit_with_server(&srv, "tok", None);
    move_to_top(&mut unit);
    unit.tap(TRANSFER.0, TRANSFER.1);
    unit.tap(36, 35);
    assert!(!unit.app.playback.is_active());
    assert!(unit.app.is_idle());
    step(&mut unit);
    assert!(unit.app.wants_top_screen());
    assert!(unit.app.top_frame().is_none());

    // The next film starts on the touchscreen, and moves without asking the launcher.
    unit.settle();
    unit.tap(500, 200);
    assert!(wait_until(&mut unit, |u| u.app.video_frame().is_some()));
    unit.tap(TRANSFER.0, TRANSFER.1);
    step(&mut unit);
    assert!(unit.app.top_frame().is_some());
    unit.tap(TRANSFER.0, TRANSFER.1);

    // A dashboard takes only the screen from a film on the touchscreen.
    unit.app.top_screen(TopNotice::Lost);
    step(&mut unit);
    assert!(!unit.app.wants_top_screen());
    assert!(matches!(unit.app.playback.screen(), Some(PlaybackScreen::Controls { .. })));
    unit.app.on_stop();
}

#[test]
fn a_film_on_its_way_up_keeps_its_decoder_behind_another_page() {
    let srv = MiniPlex::start(LONG_FILM, None);
    let opened = Arc::default();
    let mut unit = unit_counting_decoders(&srv, "tok", None, &opened);
    unit.tap(500, 200);
    assert!(wait_until(&mut unit, is_playing_with_picture));
    unit.tap(TRANSFER.0, TRANSFER.1);
    unit.window = Window::Covered;
    step(&mut unit);
    unit.app.top_screen(TopNotice::Yours);
    assert!(unit.app.top_frame().is_some());
    assert!(film_goes_on_on_top(&mut unit));
    assert_eq!(opened.load(Ordering::Relaxed), 1);
    unit.app.on_stop();
}

#[test]
fn a_wish_for_the_top_screen_ends_with_the_film_or_with_a_refusal() {
    let srv = MiniPlex::start(LONG_FILM, None);
    let mut unit = unit_with_server(&srv, "tok", None);
    unit.tap(500, 200);
    assert!(wait_until(&mut unit, |u| u.app.video_frame().is_some()));
    unit.tap(TRANSFER.0, TRANSFER.1);
    assert!(unit.app.wants_top_screen());
    unit.app.top_screen(TopNotice::Lost);
    assert!(!unit.app.wants_top_screen());
    step(&mut unit);
    assert!(
        matches!(unit.app.playback.screen(), Some(PlaybackScreen::Controls { moving: false, .. })),
        "the film goes on on the touchscreen"
    );
    unit.tap(TRANSFER.0, TRANSFER.1);
    assert!(unit.app.wants_top_screen());
    unit.tap(36, 35);
    assert!(!unit.app.wants_top_screen());
    unit.app.on_stop();
}

#[test]
fn drive_in_401_renews_token_without_unlinking() {
    let srv = MiniPlex::start(LONG_FILM, Some("fresh-token"));
    let refresh_calls = Arc::new(AtomicUsize::new(0));
    let refresh_calls_bg = Arc::clone(&refresh_calls);
    let base_url = srv.base_url.clone();
    let refresher: TokenRefresher = Arc::new(move |_cancel| {
        refresh_calls_bg.fetch_add(1, Ordering::Relaxed);
        Some(RenewedRoute { base_url: base_url.clone(), token: "fresh-token".into() })
    });

    let mut unit = unit_with_server(&srv, "stale-token", Some(refresher));
    unit.tap(500, 200);

    assert!(
        wait_until(&mut unit, |u| {
            matches!(u.app.playback.screen(), Some(PlaybackScreen::Controls { loading: false, .. }))
        }),
        "401 with working refresher must renew token and play, got {:?}",
        unit.app.playback.screen()
    );
    assert!(refresh_calls.load(Ordering::Relaxed) >= 1, "token refresher must be called");
    assert!(!matches!(unit.app.top, Page::Link(_)), "401 must never unlink the account");
    unit.app.on_stop();
}

#[test]
fn drive_in_401_without_renewal_shows_error_and_stays_linked() {
    let srv = MiniPlex::start(LONG_FILM, Some("other-token"));
    let refresher: TokenRefresher = Arc::new(|_cancel| None);
    let mut unit = unit_with_server(&srv, "stale-token", Some(refresher));
    unit.tap(500, 200);

    assert!(
        wait_until(&mut unit, |u| {
            matches!(
                u.app.playback.screen(),
                Some(PlaybackScreen::Error { error: PlaybackError::ServerRefused })
            )
        }),
        "unrecoverable 401 must show ServerRefused error, got {:?}",
        unit.app.playback.screen()
    );
    assert!(!matches!(unit.app.top, Page::Link(_)), "server 401 must not unlink the account");
    unit.app.on_stop();
}
