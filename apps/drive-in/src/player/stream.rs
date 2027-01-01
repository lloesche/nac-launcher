//! Plex HLS streaming client (`decision` -> `start.m3u8` -> whole-segment `.ts` fetch,
//! `POST /:/timeline`, `/ping`, `/stop`).
//!
//! Shares client identity headers with [`crate::plex::api::with_plex_headers`]. Tokens are never
//! printed in `Debug`, `Display`, or errors. Segment URLs are validated to match the server's
//! origin before sending `X-Plex-Token`.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use nac_http::{Client, Error as HttpError, Method, Request, Url};
use serde_json::Value;

use crate::plex::api::{encoded as percent_encode, with_plex_headers};

/// Fixed target video resolution (`800x424`).
pub const VIDEO_RESOLUTION: &str = "800x424";
/// Fixed target video bitrate in kbit/s (`1.2 Mbit/s`).
pub const VIDEO_BITRATE_KBPS: u32 = 1200;
/// The server needs the name of a profile that it knows, or it refuses every film: it finds none
/// for a platform "Linux".
const PROFILE_NAME: &str = "Generic";
/// What to change in that profile: H.264 and AAC stereo only, in place of its own HLS formats.
const PROFILE_EXTRA: &str = "add-transcode-target(type=videoProfile&context=streaming&protocol=hls\
    &container=mpegts&videoCodec=h264&audioCodec=aac&replace=true)\
    +add-limitation(scope=videoAudioCodec&scopeName=aac&type=upperBound&name=audio.channels&value=2)\
    +add-limitation(scope=videoAudioCodec&scopeName=aac&type=upperBound&name=audio.bitrate&value=128)";

/// Length of the pieces. The server starts a film at the beginning of one, so this is also how far
/// a start or a jump can be off; its own choice would be 8 seconds.
const SECONDS_PER_SEGMENT: u32 = 2;

/// Timeline reporting cadence on mobile data (20 s).
pub const TIMELINE_INTERVAL: Duration = Duration::from_secs(20);
/// Keepalive ping cadence while paused (30 s).
pub const PING_INTERVAL: Duration = Duration::from_secs(30);

const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);
/// Generous total cap for a slow segment; per-I/O stagnation is bounded by `Config::idle_timeout`
/// (15 s with no bytes arriving).
const SEGMENT_TOTAL_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_CONTROL_BYTES: u64 = 512 * 1024;
/// Hard cap on a single HLS `.ts` segment (4 MiB).
pub const MAX_SEGMENT_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum segments accepted in a single HLS media playlist.
pub const MAX_PLAYLIST_SEGMENTS: usize = 10_000;

/// Server coordinates and credentials for playback (custom `Debug` redacts `token`).
#[derive(Clone)]
pub struct PlexTarget {
    pub base_url: String,
    pub token: String,
    pub client_id: String,
}

impl fmt::Debug for PlexTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PlexTarget")
            .field("base_url", &self.base_url)
            .field("token", &"<redacted>")
            .field("client_id", &self.client_id)
            .finish()
    }
}

/// Metadata identifying the item to play.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlayItem {
    pub rating_key: String,
    pub key: String,
    pub duration_ms: u64,
}

/// Playback state reported to `POST /:/timeline`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimelineState {
    Playing,
    Paused,
    Buffering,
    Stopped,
}

impl TimelineState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Playing => "playing",
            Self::Paused => "paused",
            Self::Buffering => "buffering",
            Self::Stopped => "stopped",
        }
    }
}

/// Parsed HLS media playlist. The server always lists the whole film, wherever it starts.
#[derive(Clone, Debug, PartialEq)]
pub struct MediaPlaylist {
    pub segments: Vec<Segment>,
    pub end_list: bool,
}

impl MediaPlaylist {
    /// The segment that holds `offset_ms`, or the last one, and the time in the film at which it
    /// starts.
    pub fn segment_at(&self, offset_ms: u64) -> (usize, u64) {
        let mut start_ms = 0;
        for (n, segment) in self.segments.iter().enumerate() {
            let end_ms = start_ms + segment.duration_ms;
            if offset_ms < end_ms || n + 1 == self.segments.len() {
                return (n, start_ms);
            }
            start_ms = end_ms;
        }
        (0, 0)
    }
}

/// One MPEG-TS segment in an HLS media playlist.
#[derive(Clone, Debug, PartialEq)]
pub struct Segment {
    pub uri: String,
    pub duration_ms: u64,
}

/// Errors returned by [`PlexStream`] (never contain the Plex token).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamError {
    Unauthorized,
    /// Server returned 404/410 for an existing transcode session (e.g. expired during a long pause).
    SessionGone,
    Refused(String),
    Network(String),
    Playlist(String),
    Cancelled,
}

impl StreamError {
    /// Names the request in a refusal, for the log.
    fn refused_at(self, request: &str) -> Self {
        match self {
            Self::Refused(why) => Self::Refused(format!("{request}: {why}")),
            other => other,
        }
    }
}

impl fmt::Display for StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unauthorized => f.write_str("Plex session unauthorized (HTTP 401)"),
            Self::SessionGone => f.write_str("Plex transcode session expired"),
            Self::Refused(m) => write!(f, "Plex server refused playback: {m}"),
            Self::Network(m) => write!(f, "network error: {m}"),
            Self::Playlist(m) => write!(f, "invalid HLS playlist: {m}"),
            Self::Cancelled => f.write_str("stream cancelled"),
        }
    }
}

impl std::error::Error for StreamError {}

impl From<HttpError> for StreamError {
    fn from(err: HttpError) -> Self {
        match err {
            HttpError::Cancelled => Self::Cancelled,
            other => Self::Network(other.to_string()),
        }
    }
}

/// Blocking Plex HLS client used on the `Stream` worker thread.
pub struct PlexStream {
    client: Client,
    target: PlexTarget,
    session_id: String,
    stop: Arc<AtomicBool>,
}

impl PlexStream {
    pub fn new(
        client: Client,
        target: PlexTarget,
        session_id: String,
        stop: Arc<AtomicBool>,
    ) -> Self {
        Self { client, target, session_id, stop }
    }

    /// Updates the server base URL and Plex token after a mid-film 401 refresh.
    /// Returns `true` if the server base URL changed.
    pub fn set_route(&mut self, base_url: String, token: String) -> bool {
        let changed = self.target.base_url.trim_end_matches('/') != base_url.trim_end_matches('/');
        self.target.base_url = base_url;
        self.target.token = token;
        changed
    }

    /// Replaces the Plex transcode session ID (used on in-session seek).
    pub fn set_session_id(&mut self, session_id: String) {
        self.session_id = session_id;
    }

    /// Runs `decision` + `start.m3u8` and returns the resolved media playlist URL.
    pub fn start(&self, item: &PlayItem, offset_ms: u64) -> Result<String, StreamError> {
        let query = self.transcode_query(item, offset_ms);
        let decision_url = format!("{}/video/:/transcode/universal/decision?{query}", self.base());
        let decision_bytes = self
            .get_control(&decision_url, CONTROL_TIMEOUT)
            .map_err(|err| err.refused_at("decision"))?;
        check_decision_json(&decision_bytes)?;

        let master_url = format!("{}/video/:/transcode/universal/start.m3u8?{query}", self.base());
        let master_bytes = self
            .get_control(&master_url, CONTROL_TIMEOUT)
            .map_err(|err| err.refused_at("start"))?;
        let master_text = String::from_utf8_lossy(&master_bytes);
        let variant_rel = parse_master_playlist(&master_text)?;
        let resolved = resolve_url(&master_url, &variant_rel);
        self.check_same_origin(&resolved)?;
        Ok(resolved)
    }

    /// Fetches and parses the HLS media playlist, validating every segment URL is same-origin
    /// and rejecting playlists exceeding [`MAX_PLAYLIST_SEGMENTS`].
    pub fn fetch_media_playlist(&self, media_url: &str) -> Result<MediaPlaylist, StreamError> {
        self.check_same_origin(media_url)?;
        let bytes = self.get_control(media_url, CONTROL_TIMEOUT)?;
        let text = String::from_utf8_lossy(&bytes);
        let pl = parse_media_playlist(&text, media_url)?;
        for seg in &pl.segments {
            self.check_same_origin(&seg.uri)?;
        }
        Ok(pl)
    }

    /// Downloads one complete `.ts` segment (at most [`MAX_SEGMENT_BYTES`]) in one piece so
    /// failed or truncated downloads are never partially queued. Per-read stagnation is bounded by
    /// `nac_http::Config::idle_timeout` (15 s default).
    pub fn fetch_segment_bytes(&self, segment_url: &str) -> Result<Vec<u8>, StreamError> {
        self.check_same_origin(segment_url)?;
        let req = self
            .build_request_inner(Method::Get, segment_url, SEGMENT_TOTAL_TIMEOUT, true)
            .max_body_bytes(MAX_SEGMENT_BYTES);
        let resp = self.client.send(req)?;
        check_status(resp.status())?;
        Ok(resp.into_bytes()?)
    }

    /// Sends `POST /:/timeline` with an explicit timeout and cancellability.
    pub fn report_timeline(
        &self,
        item: &PlayItem,
        state: TimelineState,
        time_ms: u64,
        timeout: Duration,
        cancellable: bool,
    ) -> Result<(), StreamError> {
        if timeout.is_zero() {
            return Ok(());
        }
        let url = format!(
            "{}/:/timeline?ratingKey={}&key={}&state={}&time={}&duration={}",
            self.base(),
            percent_encode(&item.rating_key),
            percent_encode(&item.key),
            state.as_str(),
            time_ms,
            item.duration_ms,
        );
        let req = self
            .build_request_inner(Method::Post, &url, timeout, cancellable)
            .max_body_bytes(MAX_CONTROL_BYTES);
        let resp = self.client.send(req)?;
        check_status(resp.status())?;
        let _ = resp.into_bytes();
        Ok(())
    }

    /// Sends `/video/:/transcode/universal/ping?session=...` while paused.
    pub fn ping(&self) -> Result<(), StreamError> {
        let url = format!(
            "{}/video/:/transcode/universal/ping?session={}",
            self.base(),
            percent_encode(&self.session_id)
        );
        let _ = self.get_control(&url, CONTROL_TIMEOUT)?;
        Ok(())
    }

    /// Sends `/video/:/transcode/universal/stop?session=...` within `timeout` (non-cancellable
    /// so teardown/SIGTERM always informs the server within the shared stop deadline).
    pub fn stop_transcode(&self, timeout: Duration) -> Result<(), StreamError> {
        if timeout.is_zero() {
            return Ok(());
        }
        let url = format!(
            "{}/video/:/transcode/universal/stop?session={}",
            self.base(),
            percent_encode(&self.session_id)
        );
        let req = self
            .build_request_inner(Method::Get, &url, timeout, false)
            .max_body_bytes(MAX_CONTROL_BYTES);
        let resp = self.client.send(req)?;
        check_status(resp.status())?;
        let _ = resp.into_bytes();
        Ok(())
    }

    fn base(&self) -> &str {
        self.target.base_url.trim_end_matches('/')
    }

    fn check_same_origin(&self, url: &str) -> Result<(), StreamError> {
        let base = Url::parse(&self.target.base_url)
            .map_err(|e| StreamError::Playlist(format!("invalid server URL: {e}")))?;
        let cand = Url::parse(url)
            .map_err(|e| StreamError::Playlist(format!("invalid segment URL: {e}")))?;
        if base.host.eq_ignore_ascii_case(&cand.host) && base.port == cand.port {
            Ok(())
        } else {
            Err(StreamError::Playlist("segment URL points to a different server".into()))
        }
    }

    fn transcode_query(&self, item: &PlayItem, offset_ms: u64) -> String {
        let offset_secs = offset_ms / 1000;
        format!(
            "path={}&protocol=hls&directPlay=0&directStream=0&directStreamAudio=1\
             &autoAdjustQuality=0&videoResolution={}&videoBitrate={}&audioBoost=100\
             &subtitles=burn&location=wan&secondsPerSegment={}&offset={}&session={}",
            percent_encode(&item.key),
            VIDEO_RESOLUTION,
            VIDEO_BITRATE_KBPS,
            SECONDS_PER_SEGMENT,
            offset_secs,
            percent_encode(&self.session_id),
        )
    }

    fn get_control(&self, url: &str, timeout: Duration) -> Result<Vec<u8>, StreamError> {
        let req = self
            .build_request_inner(Method::Get, url, timeout, true)
            .max_body_bytes(MAX_CONTROL_BYTES);
        let resp = self.client.send(req)?;
        check_status(resp.status())?;
        Ok(resp.into_bytes()?)
    }

    fn build_request_inner(
        &self,
        method: Method,
        url: &str,
        timeout: Duration,
        cancellable: bool,
    ) -> Request {
        let req = with_plex_headers(
            Request::new(method, url),
            &self.target.client_id,
            Some(&self.target.token),
        )
        .header("Accept", "application/json")
        .header("X-Plex-Client-Profile-Name", PROFILE_NAME)
        .header("X-Plex-Client-Profile-Extra", PROFILE_EXTRA)
        .total_timeout(timeout);
        if cancellable { req.cancel(Arc::clone(&self.stop)) } else { req }
    }
}

fn check_status(status: u16) -> Result<(), StreamError> {
    if status == 401 {
        return Err(StreamError::Unauthorized);
    }
    if status == 404 || status == 410 {
        return Err(StreamError::SessionGone);
    }
    if !(200..300).contains(&status) {
        return Err(StreamError::Refused(format!("HTTP {status}")));
    }
    Ok(())
}

fn check_decision_json(bytes: &[u8]) -> Result<(), StreamError> {
    if bytes.is_empty() {
        return Ok(());
    }
    let Ok(val) = serde_json::from_slice::<Value>(bytes) else {
        return Ok(());
    };
    let mc = val.get("MediaContainer").unwrap_or(&val);
    if let Some(code) = mc.get("generalDecisionCode").and_then(Value::as_i64)
        && code != 1000
        && code != 1001
    {
        let text = mc
            .get("generalDecisionText")
            .and_then(Value::as_str)
            .unwrap_or("server declined playback");
        return Err(StreamError::Refused(format!("{text} (code {code})")));
    }
    Ok(())
}

fn parse_master_playlist(text: &str) -> Result<String, StreamError> {
    let mut expect_uri = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("#EXT-X-STREAM-INF") {
            expect_uri = true;
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        if expect_uri || line.ends_with(".m3u8") || line.contains(".m3u8?") {
            return Ok(line.to_owned());
        }
    }
    Err(StreamError::Playlist("master playlist has no variant stream".into()))
}

fn parse_media_playlist(text: &str, base_url: &str) -> Result<MediaPlaylist, StreamError> {
    let mut segments = Vec::new();
    let mut end_list = false;
    let mut next_duration_ms = 0;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            let num = rest.split(',').next().unwrap_or("0").trim();
            next_duration_ms = (num.parse::<f32>().unwrap_or(0.0) * 1000.0).round() as u64;
        } else if line == "#EXT-X-ENDLIST" {
            end_list = true;
        } else if !line.starts_with('#') {
            if segments.len() >= MAX_PLAYLIST_SEGMENTS {
                return Err(StreamError::Playlist("playlist exceeds segment limit".into()));
            }
            segments
                .push(Segment { uri: resolve_url(base_url, line), duration_ms: next_duration_ms });
            next_duration_ms = 0;
        }
    }
    if segments.is_empty() {
        return Err(StreamError::Playlist("media playlist has no segments".into()));
    }
    Ok(MediaPlaylist { segments, end_list })
}

fn resolve_url(base_url: &str, rel: &str) -> String {
    if rel.starts_with("http://") || rel.starts_with("https://") {
        return rel.to_owned();
    }
    let without_query = base_url.split('?').next().unwrap_or(base_url);
    if rel.starts_with('/') {
        if let Some(scheme_end) = without_query.find("://") {
            let rest = &without_query[scheme_end + 3..];
            if let Some(path_start) = rest.find('/') {
                return format!("{}{}", &without_query[..scheme_end + 3 + path_start], rel);
            }
        }
        return format!("{}{}", without_query.trim_end_matches('/'), rel);
    }
    match without_query.rfind('/') {
        Some(idx) => format!("{}{}", &without_query[..=idx], rel),
        None => format!("{without_query}/{rel}"),
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Mutex;
    use std::sync::atomic::Ordering;
    use std::thread;

    use nac_http::Config;
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use rustls::{RootCertStore, ServerConfig, ServerConnection, StreamOwned};

    use super::*;

    const SECRET_TOKEN: &str = "super-secret-plex-token-never-log";

    fn make_test_tls() -> (RootCertStore, Arc<ServerConfig>) {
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
        let cfg = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
            )
            .unwrap();
        (roots, Arc::new(cfg))
    }

    struct FakeBehavior {
        decision_status: u16,
        decision_body: String,
        media_playlist_body: Option<String>,
    }

    impl Default for FakeBehavior {
        fn default() -> Self {
            Self {
                decision_status: 200,
                decision_body: r#"{"MediaContainer":{"generalDecisionCode":1000}}"#.into(),
                media_playlist_body: None,
            }
        }
    }

    struct FakePlex {
        base_url: String,
        roots: RootCertStore,
        seen: Arc<Mutex<Vec<String>>>,
        done: Arc<AtomicBool>,
        handle: thread::JoinHandle<()>,
    }

    fn spawn_fake_plex(behavior: FakeBehavior) -> FakePlex {
        let (roots, tls_cfg) = make_test_tls();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_bg = Arc::clone(&seen);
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
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let first = req.lines().next().unwrap_or("").to_owned();
                let path = first.split_whitespace().nth(1).unwrap_or("/");
                seen_bg.lock().unwrap().push(first.clone());
                assert!(req.contains(&format!("X-Plex-Token: {SECRET_TOKEN}")));
                assert!(req.contains("X-Plex-Device: Head unit"));
                assert!(req.contains("X-Plex-Client-Profile-Name: Generic\r\n"));

                let (status, body): (u16, Vec<u8>) = if path
                    .starts_with("/video/:/transcode/universal/decision")
                {
                    (behavior.decision_status, behavior.decision_body.as_bytes().to_vec())
                } else if path.starts_with("/video/:/transcode/universal/start.m3u8") {
                    (
                            200,
                            b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1328000\nsession/abc/base/index.m3u8\n"
                                .to_vec(),
                        )
                } else if path.ends_with("/index.m3u8") {
                    let b = behavior.media_playlist_body.clone().unwrap_or_else(|| {
                        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\n00000.ts\n#EXT-X-ENDLIST\n"
                            .into()
                    });
                    (200, b.into_bytes())
                } else if path.ends_with(".ts") {
                    (200, vec![0x47u8; 188 * 16])
                } else {
                    (200, Vec::new())
                };
                let hdr = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(hdr.as_bytes());
                let _ = sock.write_all(&body);
                let _ = sock.flush();
            }
        });
        FakePlex {
            base_url: format!("https://127.0.0.1:{}", addr.port()),
            roots,
            seen,
            done,
            handle,
        }
    }

    fn make_stream(base_url: String, roots: RootCertStore) -> PlexStream {
        let client = Client::new(Config::default().with_root_store(roots)).unwrap();
        PlexStream::new(
            client,
            PlexTarget { base_url, token: SECRET_TOKEN.into(), client_id: "test-client".into() },
            "sess-1".into(),
            Arc::new(AtomicBool::new(false)),
        )
    }

    fn sample_item() -> PlayItem {
        PlayItem {
            rating_key: "123".into(),
            key: "/library/metadata/123".into(),
            duration_ms: 120_000,
        }
    }

    #[test]
    fn full_hls_flow_seek_timeline_ping_stop() {
        let srv = spawn_fake_plex(FakeBehavior::default());
        let stream = make_stream(srv.base_url, srv.roots);
        let item = sample_item();

        let media_url = stream.start(&item, 30_000).unwrap();
        let pl = stream.fetch_media_playlist(&media_url).unwrap();
        assert!(pl.end_list);
        assert_eq!(pl.segments.len(), 1);

        let bytes = stream.fetch_segment_bytes(&pl.segments[0].uri).unwrap();
        assert_eq!(bytes.len(), 188 * 16);

        stream
            .report_timeline(&item, TimelineState::Playing, 34_000, Duration::from_secs(5), true)
            .unwrap();
        stream.ping().unwrap();
        stream.stop_transcode(Duration::from_secs(2)).unwrap();

        srv.done.store(true, Ordering::Release);
        srv.handle.join().unwrap();

        let reqs = srv.seen.lock().unwrap();
        assert!(reqs.iter().any(|r| r.contains("videoResolution=800x424")
            && r.contains("videoBitrate=1200")
            && r.contains("secondsPerSegment=2")
            && r.contains("offset=30")));
        assert!(reqs.iter().any(|r| r.starts_with("POST /:/timeline?")));
        assert!(reqs.iter().any(|r| r.contains("/ping?session=sess-1")));
        assert!(reqs.iter().any(|r| r.contains("/stop?session=sess-1")));
    }

    #[test]
    fn cross_origin_segment_url_is_rejected_before_sending_token() {
        let srv = spawn_fake_plex(FakeBehavior {
            media_playlist_body: Some(
                "#EXTM3U\n#EXTINF:4.0,\nhttps://evil.example:443/steal.ts\n#EXT-X-ENDLIST\n".into(),
            ),
            ..FakeBehavior::default()
        });
        let stream = make_stream(srv.base_url, srv.roots);
        let media_url = stream.start(&sample_item(), 0).unwrap();
        let err = stream.fetch_media_playlist(&media_url).unwrap_err();
        assert!(matches!(err, StreamError::Playlist(_)));
        srv.done.store(true, Ordering::Release);
        srv.handle.join().unwrap();
    }

    #[test]
    fn unauthorized_refused_and_vanishing_network_never_leak_token() {
        let srv401 =
            spawn_fake_plex(FakeBehavior { decision_status: 401, ..FakeBehavior::default() });
        let err401 =
            make_stream(srv401.base_url, srv401.roots).start(&sample_item(), 0).unwrap_err();
        assert_eq!(err401, StreamError::Unauthorized);
        assert!(!err401.to_string().contains(SECRET_TOKEN));
        srv401.done.store(true, Ordering::Release);
        srv401.handle.join().unwrap();

        let srv_ref = spawn_fake_plex(FakeBehavior {
            decision_body:
                r#"{"MediaContainer":{"generalDecisionCode":2000,"generalDecisionText":"denied"}}"#
                    .into(),
            ..FakeBehavior::default()
        });
        let err_ref =
            make_stream(srv_ref.base_url, srv_ref.roots).start(&sample_item(), 0).unwrap_err();
        assert!(matches!(err_ref, StreamError::Refused(_)));
        assert!(!err_ref.to_string().contains(SECRET_TOKEN));
        srv_ref.done.store(true, Ordering::Release);
        srv_ref.handle.join().unwrap();

        let srv400 =
            spawn_fake_plex(FakeBehavior { decision_status: 400, ..FakeBehavior::default() });
        let err400 =
            make_stream(srv400.base_url, srv400.roots).start(&sample_item(), 0).unwrap_err();
        assert_eq!(err400, StreamError::Refused("decision: HTTP 400".into()));
        srv400.done.store(true, Ordering::Release);
        srv400.handle.join().unwrap();
    }

    #[test]
    fn a_time_in_the_film_belongs_to_the_segment_that_holds_it() {
        let text = "#EXTINF:2,\na.ts\n#EXTINF:2,\nb.ts\n#EXTINF:1.5,\nc.ts\n#EXT-X-ENDLIST\n";
        let playlist = parse_media_playlist(text, "https://host/index.m3u8").unwrap();
        for (offset_ms, want) in [
            (0, (0, 0)),
            (1_999, (0, 0)),
            (2_000, (1, 2_000)),
            (5_400, (2, 4_000)),
            (60_000, (2, 4_000)),
        ] {
            assert_eq!(playlist.segment_at(offset_ms), want, "{offset_ms}");
        }
    }
}
