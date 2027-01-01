//! Touchscreen window handover protocol between `nac-launcher` and windowed apps (`kind = "window"`).
//!
//! Uses a single line-delimited Unix socket (`/run/nac-launcher/window.sock`):
//! - App -> Launcher: `HELLO <app-id> [HELD]\n`, `RELEASED\n`
//! - Launcher -> App: `SHOW\n`, `RELEASE\n`, `COVERED 1\n` / `COVERED 0\n`
//!
//! The pure [`HandoverHost`] state machine guarantees:
//! - The launcher destroys its own Wayland surface (with `wl_display::sync`) before sending `SHOW`.
//! - An app destroys its Wayland surface (with `wl_display::sync`) before sending `RELEASED`.
//! - If an app crashes (socket EOF), the launcher reclaims the touchscreen immediately.
//! - If an app hangs on `RELEASE` (> [`RELEASE_TIMEOUT`]), the launcher stops it via systemd and
//!   keeps it as the stopping holder until its process exits and closes the socket (so the
//!   launcher never races a still-alive hung process for the Wayland surface name).

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

/// Default Unix socket path for touchscreen window handover.
pub const WINDOW_SOCK_PATH: &str = "/run/nac-launcher/window.sock";

/// Wayland IVI surface name shared by the launcher and windowed apps.
pub const WINDOW_SURFACE_NAME: &str = "/Browser/IWebPageWindow1";

/// Touchscreen window dimensions (below the unit's 55 px top status bar on the 800×480 display).
pub const WINDOW_WIDTH: i32 = 800;
pub const WINDOW_HEIGHT: i32 = 425;

/// Maximum time the launcher waits for an app to reply `RELEASED` after `RELEASE` before asking
/// systemd to stop it.
pub const RELEASE_TIMEOUT: Duration = Duration::from_secs(2);

/// The same for `TOP OFF` after `TOP LOST`: an app that is still opening the top screen can't be
/// interrupted, which takes about 5 seconds.
pub const TOP_RELEASE_TIMEOUT: Duration = Duration::from_secs(8);

/// Maximum time the launcher waits for a newly started `kind = "window"` app to connect and send
/// `HELLO` before dropping the pending handover request.
pub const START_WINDOW_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum wire line length (prevents unbounded buffering from a broken peer).
pub const MAX_LINE_BYTES: usize = 128;

/// Validates an app identifier (`a-z`, `0-9`, `-`, non-empty, <= 64 bytes, no leading `-`, not
/// `"launcher"`).
pub fn is_valid_app_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && !id.starts_with('-')
        && id != "launcher"
        && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Sound state notice sent from `nac-launcher` to an app over `/run/nac-launcher/window.sock`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SoundNotice {
    Playing,
    Paused,
    Lost,
}

/// A windowed app's word on the top screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopRequest {
    /// It asks for the screen.
    On,
    /// It is connected again and has had the screen all along. Not a new wish: a dashboard that the
    /// user chose while no launcher knew of the picture wins.
    Held,
    /// It gave the screen back, or no longer waits for it. The end of its connection counts as this.
    Off,
}

impl TopRequest {
    /// What the app says on its next connection, now that the launcher said `TOP YOURS`. One that
    /// crossed `TOP OFF` changes nothing.
    #[cfg(any(test, unix))]
    fn granted(self) -> Self {
        if self == Self::On { Self::Held } else { self }
    }
}

/// The launcher's word on the top screen, which a windowed app asks for with `TOP ON`.
///
/// The app answers `Lost` with `TOP OFF` once its picture is gone, or is stopped after
/// [`TOP_RELEASE_TIMEOUT`]. It also sends `TOP OFF` when it gives up waiting for `Yours`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopNotice {
    /// No dashboard is left: open it. Sent again to an app that asks again.
    Yours,
    /// Give it back, or stop waiting for it.
    Lost,
}

/// Message sent from `nac-launcher` to a windowed app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerMsg {
    Show,
    Release,
    Covered(bool),
    SoundPlaying,
    SoundPaused,
    SoundLost,
    Top(TopNotice),
}

impl ServerMsg {
    pub fn from_sound(notice: SoundNotice) -> Self {
        match notice {
            SoundNotice::Playing => Self::SoundPlaying,
            SoundNotice::Paused => Self::SoundPaused,
            SoundNotice::Lost => Self::SoundLost,
        }
    }

    pub fn encode(self) -> &'static [u8] {
        match self {
            Self::Show => b"SHOW\n",
            Self::Release => b"RELEASE\n",
            Self::Covered(true) => b"COVERED 1\n",
            Self::Covered(false) => b"COVERED 0\n",
            Self::SoundPlaying => b"SOUND PLAYING\n",
            Self::SoundPaused => b"SOUND PAUSED\n",
            Self::SoundLost => b"SOUND LOST\n",
            Self::Top(TopNotice::Yours) => b"TOP YOURS\n",
            Self::Top(TopNotice::Lost) => b"TOP LOST\n",
        }
    }

    pub fn parse(line: &str) -> Option<Self> {
        match line.trim() {
            "SHOW" => Some(Self::Show),
            "RELEASE" => Some(Self::Release),
            "COVERED 1" => Some(Self::Covered(true)),
            "COVERED 0" => Some(Self::Covered(false)),
            "SOUND PLAYING" => Some(Self::SoundPlaying),
            "SOUND PAUSED" => Some(Self::SoundPaused),
            "SOUND LOST" => Some(Self::SoundLost),
            "TOP YOURS" => Some(Self::Top(TopNotice::Yours)),
            "TOP LOST" => Some(Self::Top(TopNotice::Lost)),
            _ => None,
        }
    }
}

/// Message sent from a windowed app to `nac-launcher`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientMsg {
    /// App connected and identified itself. `had_window` is `true` only when the app was holding
    /// the touchscreen window when the handover socket broke (launcher restart recovery).
    Hello {
        id: String,
        had_window: bool,
    },
    Released,
    SoundOn,
    SoundOff,
    Top(TopRequest),
}

impl ClientMsg {
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::Hello { id, had_window: false } => format!("HELLO {id}\n").into_bytes(),
            Self::Hello { id, had_window: true } => format!("HELLO {id} HELD\n").into_bytes(),
            Self::Released => b"RELEASED\n".to_vec(),
            Self::SoundOn => b"SOUND ON\n".to_vec(),
            Self::SoundOff => b"SOUND OFF\n".to_vec(),
            Self::Top(TopRequest::On) => b"TOP ON\n".to_vec(),
            Self::Top(TopRequest::Held) => b"TOP ON HELD\n".to_vec(),
            Self::Top(TopRequest::Off) => b"TOP OFF\n".to_vec(),
        }
    }

    pub fn parse(line: &str) -> Option<Self> {
        let trimmed = line.trim();
        match trimmed {
            "RELEASED" => return Some(Self::Released),
            "SOUND ON" => return Some(Self::SoundOn),
            "SOUND OFF" => return Some(Self::SoundOff),
            "TOP ON" => return Some(Self::Top(TopRequest::On)),
            "TOP ON HELD" => return Some(Self::Top(TopRequest::Held)),
            "TOP OFF" => return Some(Self::Top(TopRequest::Off)),
            _ => {}
        }
        let rest = trimmed.strip_prefix("HELLO ")?.trim();
        let mut parts = rest.split_whitespace();
        let id = parts.next()?;
        if !is_valid_app_id(id) {
            return None;
        }
        match (parts.next(), parts.next()) {
            (None, None) => Some(Self::Hello { id: id.to_owned(), had_window: false }),
            (Some("HELD"), None) => Some(Self::Hello { id: id.to_owned(), had_window: true }),
            _ => None,
        }
    }
}

/// What an app says first on a new connection. The end of the last one ended its wish for the top
/// screen, too, so an app that still waits for it, or has it, says so again.
#[cfg(any(test, unix))]
fn greeting(id: &str, had_window: bool, top: TopRequest) -> Vec<u8> {
    let mut lines = ClientMsg::Hello { id: id.to_owned(), had_window }.encode();
    if top != TopRequest::Off {
        lines.extend(ClientMsg::Top(top).encode());
    }
    lines
}

/// Wayland surface transition requested by [`HandoverHost`] for `nac-launcher`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceCmd {
    /// Suspend and destroy the launcher's Wayland surface (before sending `SHOW`).
    Release,
    /// Enable the launcher's Wayland surface (after an app released or exited).
    Acquire,
    /// Re-register the launcher's Wayland surface (after a restarted launcher sees an app reconnect).
    Reregister,
}

/// Side effect emitted by [`HandoverHost`] for the launcher shell to execute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostAction {
    /// Change the launcher's own Wayland surface state.
    LauncherSurface(SurfaceCmd),
    /// Send a handover message to a connected app.
    Send(String, ServerMsg),
    /// Ask systemd to stop a hung app that failed to release the touchscreen in time.
    StopApp(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HolderState {
    Active,
    Releasing { since: Instant },
    Stopping,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Holder {
    id: String,
    state: HolderState,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingOpen {
    id: String,
    requested_at: Instant,
}

/// Pure, I/O-free window handover state machine owned by `nac-launcher`.
#[derive(Debug)]
pub struct HandoverHost {
    connected: BTreeSet<String>,
    holder: Option<Holder>,
    pending: Option<PendingOpen>,
    covered: bool,
}

impl Default for HandoverHost {
    fn default() -> Self {
        Self::new()
    }
}

impl HandoverHost {
    pub fn new() -> Self {
        // Portal starts hidden (`visible = false`) until `setVisible(true)` arrives.
        Self { connected: BTreeSet::new(), holder: None, pending: None, covered: true }
    }

    /// Returns `true` when the launcher owns the touchscreen Wayland surface.
    pub fn launcher_owns_surface(&self) -> bool {
        self.holder.is_none()
    }

    /// Returns the app id that currently holds the touchscreen window, if any.
    pub fn holder(&self) -> Option<&str> {
        self.holder.as_ref().map(|h| h.id.as_str())
    }

    /// Returns the next monotonic deadline at which [`Self::tick`] needs to run, if any.
    pub fn next_deadline(&self) -> Option<Instant> {
        let rel = self.holder.as_ref().and_then(|h| match h.state {
            HolderState::Releasing { since } => Some(since + RELEASE_TIMEOUT),
            HolderState::Active | HolderState::Stopping => None,
        });
        let pend = self.pending.as_ref().map(|p| p.requested_at + START_WINDOW_TIMEOUT);
        match (rel, pend) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Records that the browser portal changed visibility (`visible == false` means covered).
    pub fn on_visible(&mut self, visible: bool) -> Vec<HostAction> {
        let new_covered = !visible;
        if self.covered == new_covered {
            return Vec::new();
        }
        self.covered = new_covered;
        if let Some(ref h) = self.holder
            && h.state == HolderState::Active
        {
            return vec![HostAction::Send(h.id.clone(), ServerMsg::Covered(new_covered))];
        }
        Vec::new()
    }

    /// Requests that `id` be given the touchscreen window (when tapped by the user).
    pub fn request_show(&mut self, id: String, now: Instant) -> Vec<HostAction> {
        let mut actions = Vec::new();
        if let Some(ref mut h) = self.holder {
            if h.id == id && h.state == HolderState::Active {
                self.pending = None;
                return actions;
            }
            if h.state == HolderState::Active {
                let old_id = h.id.clone();
                h.state = HolderState::Releasing { since: now };
                actions.push(HostAction::Send(old_id, ServerMsg::Release));
            }
            self.pending = Some(PendingOpen { id, requested_at: now });
            return actions;
        }

        if self.connected.contains(&id) {
            self.grant_window(id, &mut actions);
        } else {
            self.pending = Some(PendingOpen { id, requested_at: now });
        }
        actions
    }

    /// The launcher is stopping `id`: its running process gets no window any more. An open request
    /// is dropped, and a new one, for the app's next start, waits for the new process.
    pub fn on_stopping(&mut self, id: &str) {
        self.connected.remove(id);
        if self.pending.as_ref().is_some_and(|p| p.id == id) {
            self.pending = None;
        }
        if let Some(ref mut h) = self.holder
            && h.id == id
        {
            h.state = HolderState::Stopping;
        }
    }

    /// Handles `HELLO <id> [HELD]` from a newly connected app.
    pub fn on_hello(&mut self, id: String, had_window: bool) -> Vec<HostAction> {
        let mut actions = Vec::new();
        self.connected.insert(id.clone());
        if self.holder.is_none() {
            if self.pending.as_ref().is_some_and(|p| p.id == id) {
                self.grant_window(id, &mut actions);
            } else if had_window {
                // This app held the window while the launcher was away and just released its
                // surface on reconnect: re-register the launcher's surface in case the compositor
                // refused our earlier registration while the app still owned the name.
                actions.push(HostAction::LauncherSurface(SurfaceCmd::Reregister));
            }
        }
        actions
    }

    /// Handles `RELEASED` from `id` (either self-initiated close or reply to `RELEASE`).
    pub fn on_released(&mut self, id: &str) -> Vec<HostAction> {
        let mut actions = Vec::new();
        if self.holder.as_ref().is_some_and(|h| h.id == id) {
            self.holder = None;
            self.promote_pending_or_reclaim(&mut actions);
        }
        actions
    }

    /// Handles socket EOF/disconnect from `id` (e.g. app crashed, exited, or was stopped).
    pub fn on_disconnect(&mut self, id: &str) -> Vec<HostAction> {
        let mut actions = Vec::new();
        self.connected.remove(id);
        if self.holder.as_ref().is_some_and(|h| h.id == id) {
            self.holder = None;
            self.promote_pending_or_reclaim(&mut actions);
        }
        actions
    }

    /// Enforces [`RELEASE_TIMEOUT`] (hung holder -> stop via systemd and wait for process exit)
    /// and [`START_WINDOW_TIMEOUT`] (unresponsive pending open -> expire unconditionally).
    pub fn tick(&mut self, now: Instant) -> Vec<HostAction> {
        let mut actions = Vec::new();
        if let Some(ref mut h) = self.holder
            && let HolderState::Releasing { since } = h.state
            && now.saturating_duration_since(since) >= RELEASE_TIMEOUT
        {
            // Keep the hung app as the stopping holder until systemd kills it and its socket
            // closes (`on_disconnect`), so we never race a live process for the Wayland surface.
            h.state = HolderState::Stopping;
            actions.push(HostAction::StopApp(h.id.clone()));
        }
        if let Some(ref p) = self.pending
            && now.saturating_duration_since(p.requested_at) >= START_WINDOW_TIMEOUT
        {
            self.pending = None;
        }
        actions
    }

    fn grant_window(&mut self, id: String, actions: &mut Vec<HostAction>) {
        // Any older pending open is superseded once a window is granted.
        self.pending = None;
        // Launcher MUST destroy its own Wayland surface before the app receives SHOW.
        actions.push(HostAction::LauncherSurface(SurfaceCmd::Release));
        actions.push(HostAction::Send(id.clone(), ServerMsg::Show));
        if self.covered {
            actions.push(HostAction::Send(id.clone(), ServerMsg::Covered(true)));
        }
        self.holder = Some(Holder { id, state: HolderState::Active });
    }

    fn promote_pending_or_reclaim(&mut self, actions: &mut Vec<HostAction>) {
        if let Some(ref p) = self.pending
            && self.connected.contains(&p.id)
        {
            let next_id = p.id.clone();
            self.grant_window(next_id, actions);
        } else {
            actions.push(HostAction::LauncherSurface(SurfaceCmd::Acquire));
        }
    }
}

/// Unix-domain socket server (launcher) and client (app) for window handover.
#[cfg(unix)]
pub mod unix {
    use std::collections::BTreeMap;
    use std::fs;
    use std::io::{self, Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::io::{AsRawFd, RawFd};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    use crate::runtime::{RECONNECT_BACKOFFS, log};

    use super::{
        ClientMsg, HandoverHost, HostAction, MAX_LINE_BYTES, ServerMsg, SurfaceCmd, TopNotice,
        TopRequest,
    };

    /// Upper bound on concurrent handover socket peers to prevent FD exhaustion.
    pub const MAX_PEERS: usize = 32;
    /// Upper bound on queued outbound bytes per non-blocking socket.
    const MAX_TX_BYTES: usize = 4096;

    /// Non-blocking line-framed Unix socket with bounded `rx`/`tx` buffers.
    struct LineConn {
        stream: UnixStream,
        rx: Vec<u8>,
        tx: Vec<u8>,
    }

    impl LineConn {
        fn new(stream: UnixStream) -> Self {
            Self { stream, rx: Vec::new(), tx: Vec::new() }
        }

        fn fd(&self) -> RawFd {
            self.stream.as_raw_fd()
        }

        fn wants_write(&self) -> bool {
            !self.tx.is_empty()
        }

        fn queue(&mut self, bytes: &[u8]) -> bool {
            if self.tx.len() + bytes.len() > MAX_TX_BYTES {
                return false;
            }
            self.tx.extend_from_slice(bytes);
            self.flush()
        }

        fn flush(&mut self) -> bool {
            while !self.tx.is_empty() {
                match self.stream.write(&self.tx) {
                    Ok(0) => return false,
                    Ok(n) => {
                        self.tx.drain(..n);
                    }
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::NotConnected
                        ) =>
                    {
                        return true;
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => return false,
                }
            }
            true
        }

        fn read_lines(&mut self) -> (Vec<String>, bool) {
            let mut closed = false;
            let mut tmp = [0u8; 256];
            loop {
                match self.stream.read(&mut tmp) {
                    Ok(0) => {
                        closed = true;
                        break;
                    }
                    Ok(n) => {
                        self.rx.extend_from_slice(&tmp[..n]);
                        if self.rx.len() > MAX_LINE_BYTES * 4 {
                            closed = true;
                            break;
                        }
                    }
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::NotConnected
                        ) =>
                    {
                        break;
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        closed = true;
                        break;
                    }
                }
            }

            let mut lines = Vec::new();
            while let Some(nl) = self.rx.iter().position(|&b| b == b'\n') {
                lines.push(String::from_utf8_lossy(&self.rx[..nl]).into_owned());
                self.rx.drain(..=nl);
            }
            (lines, closed)
        }
    }

    struct PeerConn {
        conn: LineConn,
        id: Option<String>,
    }

    /// Sound request or disconnect observed on a handover socket peer.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum SoundEvent {
        On(u64),
        Off(u64),
        Disconnected(u64),
    }

    /// Non-blocking Unix socket server wrapping [`HandoverHost`] for `nac-launcher`.
    ///
    /// Intentionally has no `Drop` removing the socket path so an exiting old launcher cannot
    /// unlink a newly started launcher's socket.
    pub struct HandoverServer {
        path: PathBuf,
        listener: Option<UnixListener>,
        bind_retry_idx: usize,
        next_bind_retry: Option<Instant>,
        next_conn_id: u64,
        peers: BTreeMap<u64, PeerConn>,
        host: HandoverHost,
        sound_events: Vec<SoundEvent>,
        top_requests: Vec<(String, TopRequest)>,
    }

    impl HandoverServer {
        pub fn bind(path: impl Into<PathBuf>) -> Self {
            let mut server = Self {
                path: path.into(),
                listener: None,
                bind_retry_idx: 0,
                next_bind_retry: None,
                next_conn_id: 1,
                peers: BTreeMap::new(),
                host: HandoverHost::new(),
                sound_events: Vec::new(),
                top_requests: Vec::new(),
            };
            server.try_bind(Instant::now());
            server
        }

        /// Drains sound requests and peer disconnects observed since the last call.
        pub fn take_sound_events(&mut self) -> Vec<SoundEvent> {
            std::mem::take(&mut self.sound_events)
        }

        /// Sends `SOUND PLAYING`, `SOUND PAUSED`, or `SOUND LOST` to peer `cid`, if still connected.
        pub fn send_sound(&mut self, cid: u64, notice: super::SoundNotice) {
            let msg = ServerMsg::from_sound(notice);
            if let Some(peer) = self.peers.get_mut(&cid) {
                let _ = peer.conn.queue(msg.encode());
            }
        }

        /// Drains the apps' top screen requests since the last call, in the order they were made.
        pub fn take_top_requests(&mut self) -> Vec<(String, TopRequest)> {
            std::mem::take(&mut self.top_requests)
        }

        /// Sends `TOP YOURS` or `TOP LOST` to app `id`, if still connected.
        pub fn send_top(&mut self, id: &str, notice: TopNotice) {
            if let Some(cid) = self.find_cid(id)
                && let Some(peer) = self.peers.get_mut(&cid)
            {
                let _ = peer.conn.queue(ServerMsg::Top(notice).encode());
            }
        }

        fn try_bind(&mut self, now: Instant) {
            if let Some(parent) = self.path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::remove_file(&self.path);
            match UnixListener::bind(&self.path) {
                Ok(l) => {
                    let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600));
                    let _ = l.set_nonblocking(true);
                    self.listener = Some(l);
                    self.bind_retry_idx = 0;
                    self.next_bind_retry = None;
                }
                Err(err) => {
                    log(format_args!(
                        "nac-launcher: failed to bind window handover socket {}: {err}",
                        self.path.display()
                    ));
                    let delay =
                        RECONNECT_BACKOFFS[self.bind_retry_idx.min(RECONNECT_BACKOFFS.len() - 1)];
                    self.bind_retry_idx = self.bind_retry_idx.saturating_add(1);
                    self.next_bind_retry = Some(now + delay);
                }
            }
        }

        pub fn host(&self) -> &HandoverHost {
            &self.host
        }

        pub fn next_deadline(&self) -> Option<Instant> {
            match (self.host.next_deadline(), self.next_bind_retry) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            }
        }

        pub fn poll_fds(&self, out: &mut Vec<(RawFd, bool)>) {
            if let Some(ref l) = self.listener {
                out.push((l.as_raw_fd(), false));
            }
            for peer in self.peers.values() {
                out.push((peer.conn.fd(), peer.conn.wants_write()));
            }
        }

        /// Requests that `id` be given the touchscreen window. Returns any hung app IDs to stop.
        pub fn request_show(
            &mut self,
            id: String,
            now: Instant,
            on_surface: &mut impl FnMut(SurfaceCmd),
        ) -> Vec<String> {
            let actions = self.host.request_show(id, now);
            self.apply_io_actions(&actions, on_surface)
        }

        /// Tells the handover that the launcher is stopping `id` (see [`HandoverHost::on_stopping`]).
        pub fn on_stopping(&mut self, id: &str) {
            self.host.on_stopping(id);
        }

        /// Forwards portal visibility changes to the active holder. Returns any hung app IDs to stop.
        pub fn on_visible(
            &mut self,
            visible: bool,
            on_surface: &mut impl FnMut(SurfaceCmd),
        ) -> Vec<String> {
            let actions = self.host.on_visible(visible);
            self.apply_io_actions(&actions, on_surface)
        }

        /// Accepts peers, drains incoming messages, flushes queued writes, and enforces timeouts.
        /// Returns any hung app IDs that must be stopped via systemd.
        pub fn step(
            &mut self,
            now: Instant,
            on_surface: &mut impl FnMut(SurfaceCmd),
        ) -> Vec<String> {
            let mut to_stop = Vec::new();
            if self.listener.is_none() && self.next_bind_retry.is_none_or(|t| now >= t) {
                self.try_bind(now);
            }
            if let Some(ref listener) = self.listener {
                loop {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if self.peers.len() >= MAX_PEERS {
                                drop(stream);
                                continue;
                            }
                            let _ = stream.set_nonblocking(true);
                            let cid = self.next_conn_id;
                            self.next_conn_id = self.next_conn_id.wrapping_add(1).max(1);
                            self.peers
                                .insert(cid, PeerConn { conn: LineConn::new(stream), id: None });
                        }
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            }

            let cids: Vec<u64> = self.peers.keys().copied().collect();
            for cid in cids {
                let (lines, closed) = match self.peers.get_mut(&cid) {
                    Some(peer) => {
                        let write_ok = peer.conn.flush();
                        let (lines, read_closed) = peer.conn.read_lines();
                        (lines, !write_ok || read_closed)
                    }
                    None => continue,
                };

                // Process parsed messages BEFORE handling EOF so `RELEASED\n` + close works.
                for line in lines {
                    let Some(msg) = ClientMsg::parse(&line) else {
                        continue;
                    };
                    match msg {
                        ClientMsg::Hello { id, had_window } => {
                            if let Some(existing) = self.peers.get(&cid).and_then(|p| p.id.as_ref())
                            {
                                if existing == &id {
                                    continue;
                                }
                                self.drop_conn(cid, on_surface, &mut to_stop);
                                break;
                            }
                            // If another connection already registered `id`, disconnect it cleanly
                            // BEFORE registering the new one so `HandoverHost` never deadlocks.
                            if let Some(old_cid) = self.find_cid(&id) {
                                self.peers.remove(&old_cid);
                                self.sound_events.push(SoundEvent::Disconnected(old_cid));
                                self.top_requests.push((id.clone(), TopRequest::Off));
                                let acts = self.host.on_disconnect(&id);
                                to_stop.extend(self.apply_io_actions(&acts, on_surface));
                            }
                            if let Some(peer) = self.peers.get_mut(&cid) {
                                peer.id = Some(id.clone());
                                let acts = self.host.on_hello(id, had_window);
                                to_stop.extend(self.apply_io_actions(&acts, on_surface));
                            }
                        }
                        ClientMsg::Released => {
                            if let Some(id) = self.peers.get(&cid).and_then(|p| p.id.clone()) {
                                let acts = self.host.on_released(&id);
                                to_stop.extend(self.apply_io_actions(&acts, on_surface));
                            }
                        }
                        ClientMsg::SoundOn => {
                            self.sound_events.push(SoundEvent::On(cid));
                        }
                        ClientMsg::SoundOff => {
                            self.sound_events.push(SoundEvent::Off(cid));
                        }
                        ClientMsg::Top(request) => {
                            if let Some(id) = self.peers.get(&cid).and_then(|p| p.id.clone()) {
                                self.top_requests.push((id, request));
                            }
                        }
                    }
                }

                if closed && self.peers.contains_key(&cid) {
                    self.drop_conn(cid, on_surface, &mut to_stop);
                }
            }

            let tick_acts = self.host.tick(now);
            to_stop.extend(self.apply_io_actions(&tick_acts, on_surface));
            to_stop
        }

        fn find_cid(&self, id: &str) -> Option<u64> {
            self.peers.iter().find_map(|(&cid, p)| (p.id.as_deref() == Some(id)).then_some(cid))
        }

        fn drop_conn(
            &mut self,
            cid: u64,
            on_surface: &mut impl FnMut(SurfaceCmd),
            to_stop: &mut Vec<String>,
        ) {
            if let Some(peer) = self.peers.remove(&cid) {
                self.sound_events.push(SoundEvent::Disconnected(cid));
                if let Some(id) = peer.id
                    && self.find_cid(&id).is_none()
                {
                    self.top_requests.push((id.clone(), TopRequest::Off));
                    let acts = self.host.on_disconnect(&id);
                    to_stop.extend(self.apply_io_actions(&acts, on_surface));
                }
            }
        }

        fn apply_io_actions(
            &mut self,
            actions: &[HostAction],
            on_surface: &mut impl FnMut(SurfaceCmd),
        ) -> Vec<String> {
            let mut to_stop = Vec::new();
            for act in actions {
                match act {
                    // Run surface callback synchronously BEFORE any subsequent Send(Show) so the
                    // launcher's Wayland surface is always destroyed before the app is told to open.
                    HostAction::LauncherSurface(cmd) => on_surface(*cmd),
                    HostAction::Send(id, msg) => {
                        if let Some(cid) = self.find_cid(id) {
                            let ok = self
                                .peers
                                .get_mut(&cid)
                                .is_some_and(|p| p.conn.queue(msg.encode()));
                            if !ok {
                                // Peer socket overflowed or broke: if it was the active holder,
                                // stop it via systemd rather than reclaiming while it may still run.
                                if self.host.holder() == Some(id.as_str()) {
                                    to_stop.push(id.clone());
                                }
                            }
                        }
                    }
                    HostAction::StopApp(id) => to_stop.push(id.clone()),
                }
            }
            to_stop
        }
    }

    /// Self-healing client side of the window handover socket (used inside `nac_app::window`).
    pub struct HandoverClient {
        path: PathBuf,
        app_id: String,
        conn: Option<LineConn>,
        held: bool,
        sound_active: bool,
        pending_sound_lost: bool,
        /// Repeated on a new connection.
        top: TopRequest,
        recover_on_hello: bool,
        retry_idx: usize,
        next_retry: Option<Instant>,
    }

    impl HandoverClient {
        pub fn new(path: impl Into<PathBuf>, app_id: impl Into<String>) -> Self {
            Self {
                path: path.into(),
                app_id: app_id.into(),
                conn: None,
                held: false,
                sound_active: false,
                pending_sound_lost: false,
                top: TopRequest::Off,
                recover_on_hello: false,
                retry_idx: 0,
                next_retry: None,
            }
        }

        pub fn poll_fd(&self) -> Option<(RawFd, bool)> {
            self.conn.as_ref().map(|c| (c.fd(), c.wants_write()))
        }

        pub fn step(&mut self, now: Instant) -> Vec<ServerMsg> {
            let mut msgs = Vec::new();
            if std::mem::take(&mut self.pending_sound_lost) {
                msgs.push(ServerMsg::SoundLost);
            }
            if self.conn.is_none() {
                if self.next_retry.is_none_or(|t| now >= t) {
                    self.try_connect(now);
                }
                if std::mem::take(&mut self.pending_sound_lost) {
                    msgs.push(ServerMsg::SoundLost);
                }
                return msgs;
            }

            let (lines, closed) = match self.conn.as_mut() {
                Some(c) => {
                    let write_ok = c.flush();
                    let (lines, read_closed) = c.read_lines();
                    (lines, !write_ok || read_closed)
                }
                None => return msgs,
            };

            for line in lines {
                if let Some(msg) = ServerMsg::parse(&line) {
                    match msg {
                        ServerMsg::Show => self.held = true,
                        ServerMsg::Release => self.held = false,
                        ServerMsg::SoundLost => self.sound_active = false,
                        ServerMsg::Top(TopNotice::Yours) => self.top = self.top.granted(),
                        ServerMsg::Covered(_)
                        | ServerMsg::SoundPlaying
                        | ServerMsg::SoundPaused
                        | ServerMsg::Top(TopNotice::Lost) => {}
                    }
                    msgs.push(msg);
                }
            }

            if closed {
                if self.held {
                    self.held = false;
                    self.recover_on_hello = true;
                }
                self.disconnect(now);
                // Launcher restarted or vanished: treat as Release (and SoundLost if sound was
                // active, recorded inside `disconnect`) so the app cleans up immediately.
                msgs.push(ServerMsg::Release);
            }
            if std::mem::take(&mut self.pending_sound_lost) {
                msgs.push(ServerMsg::SoundLost);
            }
            msgs
        }

        pub fn send_released(&mut self, now: Instant) {
            self.held = false;
            if let Some(ref mut c) = self.conn
                && !c.queue(&ClientMsg::Released.encode())
            {
                self.disconnect(now);
            }
        }

        /// Requests main sound ownership (`SRC_INTERNET_STEREO`) from the launcher.
        /// Returns `false` if the launcher socket is not connected or the write failed (caller
        /// should deliver [`ServerMsg::SoundLost`] to the app).
        pub fn send_sound_on(&mut self, now: Instant) -> bool {
            let Some(ref mut c) = self.conn else {
                self.sound_active = false;
                return false;
            };
            if !c.queue(&ClientMsg::SoundOn.encode()) {
                self.sound_active = false;
                self.disconnect(now);
                return false;
            }
            self.sound_active = true;
            true
        }

        /// Releases main sound ownership back to the launcher so the previous source returns.
        pub fn send_sound_off(&mut self, now: Instant) {
            self.sound_active = false;
            if let Some(ref mut c) = self.conn
                && !c.queue(&ClientMsg::SoundOff.encode())
            {
                self.disconnect(now);
            }
        }

        /// Asks the launcher for the top screen, now or as soon as it is connected, and again after
        /// every reconnect until it is told [`TopRequest::Off`].
        pub fn send_top(&mut self, request: TopRequest, now: Instant) {
            self.top = request;
            if let Some(ref mut c) = self.conn
                && !c.queue(&ClientMsg::Top(request).encode())
            {
                self.disconnect(now);
            }
        }

        fn try_connect(&mut self, now: Instant) {
            match nac_dbus::connect_unix_stream(Path::new(&self.path)) {
                Ok(stream) => {
                    let mut conn = LineConn::new(stream);
                    let hello = super::greeting(&self.app_id, self.recover_on_hello, self.top);
                    if !conn.queue(&hello) {
                        self.disconnect(now);
                        return;
                    }
                    self.recover_on_hello = false;
                    self.conn = Some(conn);
                    self.retry_idx = 0;
                    self.next_retry = None;
                }
                Err(_) => {
                    let delay =
                        RECONNECT_BACKOFFS[self.retry_idx.min(RECONNECT_BACKOFFS.len() - 1)];
                    self.retry_idx = self.retry_idx.saturating_add(1);
                    self.next_retry = Some(now + delay);
                }
            }
        }

        fn disconnect(&mut self, now: Instant) {
            if std::mem::take(&mut self.sound_active) {
                self.pending_sound_lost = true;
            }
            self.conn = None;
            let delay = RECONNECT_BACKOFFS[self.retry_idx.min(RECONNECT_BACKOFFS.len() - 1)];
            self.retry_idx = self.retry_idx.saturating_add(1);
            self.next_retry = Some(now + delay);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handover_grants_window_forwards_covered_back_and_reclaims_on_release() {
        let t0 = Instant::now();
        let mut host = HandoverHost::new();
        assert!(host.launcher_owns_surface());
        assert!(host.on_visible(true).is_empty());

        // App starts, user tapped it -> pending until HELLO arrives.
        assert!(host.request_show("plex".into(), t0).is_empty());
        assert!(host.launcher_owns_surface());

        // App connects: launcher destroys its surface FIRST, then sends SHOW.
        let acts = host.on_hello("plex".into(), false);
        assert_eq!(
            acts,
            vec![
                HostAction::LauncherSurface(SurfaceCmd::Release),
                HostAction::Send("plex".into(), ServerMsg::Show),
            ]
        );
        assert!(!host.launcher_owns_surface());
        assert_eq!(host.holder(), Some("plex"));

        // Driver opens Settings -> portal hides page -> COVERED 1.
        assert_eq!(
            host.on_visible(false),
            vec![HostAction::Send("plex".into(), ServerMsg::Covered(true))]
        );
        assert_eq!(
            host.on_visible(true),
            vec![HostAction::Send("plex".into(), ServerMsg::Covered(false))]
        );

        // App closes its own window -> launcher reclaims surface.
        assert_eq!(
            host.on_released("plex"),
            vec![HostAction::LauncherSurface(SurfaceCmd::Acquire)]
        );
        assert!(host.launcher_owns_surface());

        // Driver taps already-running app again -> immediate SHOW without restarting!
        assert_eq!(
            host.request_show("plex".into(), t0 + Duration::from_secs(5)),
            vec![
                HostAction::LauncherSurface(SurfaceCmd::Release),
                HostAction::Send("plex".into(), ServerMsg::Show),
            ]
        );
    }

    #[test]
    fn crashing_holder_reclaims_touchscreen_immediately() {
        let t0 = Instant::now();
        let mut host = HandoverHost::new();
        let _ = host.on_visible(true);
        let _ = host.on_hello("plex".into(), false);
        let _ = host.request_show("plex".into(), t0);
        assert!(!host.launcher_owns_surface());

        let acts = host.on_disconnect("plex");
        assert_eq!(acts, vec![HostAction::LauncherSurface(SurfaceCmd::Acquire)]);
        assert!(host.launcher_owns_surface());
    }

    #[test]
    fn hung_holder_waits_for_process_exit_before_reclaiming_surface() {
        let t0 = Instant::now();
        let mut host = HandoverHost::new();
        let _ = host.on_visible(true);
        let _ = host.on_hello("hung".into(), false);
        let _ = host.request_show("hung".into(), t0);

        // Request another app -> sends RELEASE to hung holder.
        let acts = host.request_show("other".into(), t0 + Duration::from_secs(1));
        assert_eq!(acts, vec![HostAction::Send("hung".into(), ServerMsg::Release)]);

        // Before 2 s timeout: still waiting.
        assert!(host.tick(t0 + Duration::from_millis(2900)).is_empty());

        // At 2 s timeout: ONLY StopApp is emitted; launcher does NOT reclaim surface yet while
        // the hung process is still alive and holding `/Browser/IWebPageWindow1`!
        let acts = host.tick(t0 + Duration::from_secs(3));
        assert_eq!(acts, vec![HostAction::StopApp("hung".into())]);
        assert!(!host.launcher_owns_surface());
        assert_eq!(host.holder(), Some("hung"));

        // Once systemd kills the hung process, its socket closes -> on_disconnect reclaims surface.
        let acts = host.on_disconnect("hung");
        assert_eq!(acts, vec![HostAction::LauncherSurface(SurfaceCmd::Acquire)]);
        assert!(host.launcher_owns_surface());
    }

    #[test]
    fn tapping_a_clears_earlier_pending_b_and_never_spins_or_opens_b_later() {
        let t0 = Instant::now();
        let mut host = HandoverHost::new();
        let _ = host.on_visible(true);
        let _ = host.on_hello("app-a".into(), false);

        // Tap B while B is not yet connected -> pending = B.
        assert!(host.request_show("app-b".into(), t0).is_empty());
        assert!(host.next_deadline().is_some());

        // Before B is ready, tap A (already connected) -> A opens immediately and pending B is
        // cleared so next_deadline is None (no spin!) and B never opens when A closes later.
        let acts = host.request_show("app-a".into(), t0 + Duration::from_secs(1));
        assert_eq!(
            acts,
            vec![
                HostAction::LauncherSurface(SurfaceCmd::Release),
                HostAction::Send("app-a".into(), ServerMsg::Show),
            ]
        );
        assert_eq!(host.next_deadline(), None);

        // Even if B connects later and A closes an hour later, B does NOT steal the window.
        assert!(host.on_hello("app-b".into(), false).is_empty());
        let acts = host.on_released("app-a");
        assert_eq!(acts, vec![HostAction::LauncherSurface(SurfaceCmd::Acquire)]);
        assert!(host.launcher_owns_surface());
    }

    #[test]
    fn only_held_hello_triggers_reregister_normal_hello_does_not_flicker_launcher() {
        let mut host = HandoverHost::new();
        let _ = host.on_visible(true);
        // Normal startup/restart of a background app must NOT tear down the launcher's window.
        assert!(host.on_hello("plex".into(), false).is_empty());
        // Reconnect from an app that held the window when the launcher vanished DOES re-register.
        let acts = host.on_hello("plex".into(), true);
        assert_eq!(acts, vec![HostAction::LauncherSurface(SurfaceCmd::Reregister)]);
    }

    #[test]
    fn stopping_app_with_open_request_does_not_take_window_on_late_hello() {
        let t0 = Instant::now();
        let mut host = HandoverHost::new();
        let _ = host.on_visible(true);

        // Request show while app is still starting -> pending = win-a.
        assert!(host.request_show("win-a".into(), t0).is_empty());
        assert!(host.next_deadline().is_some());

        // Stopping a different app leaves win-a's pending request intact.
        host.on_stopping("win-b");
        assert!(host.next_deadline().is_some());

        // Stopping win-a cancels its pending request; a late HELLO must NOT take the touchscreen.
        host.on_stopping("win-a");
        assert_eq!(host.next_deadline(), None);
        assert!(host.on_hello("win-a".into(), false).is_empty());
        assert!(host.launcher_owns_surface());
    }

    #[test]
    fn app_started_again_while_stopping_gets_window_with_its_new_process() {
        let t0 = Instant::now();
        let mut host = HandoverHost::new();
        let _ = host.on_visible(true);
        assert!(host.on_hello("win-a".into(), false).is_empty());

        // Stopped, then tapped again before the old process has exited: it must not get the window.
        host.on_stopping("win-a");
        assert!(host.request_show("win-a".into(), t0).is_empty());
        assert!(host.on_disconnect("win-a").is_empty());
        assert!(host.launcher_owns_surface());

        // The new process does.
        assert!(
            host.on_hello("win-a".into(), false)
                .contains(&HostAction::Send("win-a".into(), ServerMsg::Show))
        );
        assert_eq!(host.holder(), Some("win-a"));
    }

    #[test]
    fn holder_started_again_while_stopping_gets_window_with_its_new_process() {
        let t0 = Instant::now();
        let mut host = HandoverHost::new();
        let _ = host.on_visible(true);
        let _ = host.on_hello("win-a".into(), false);
        let _ = host.request_show("win-a".into(), t0);
        assert_eq!(host.holder(), Some("win-a"));

        host.on_stopping("win-a");
        let _ = host.request_show("win-a".into(), t0);
        let _ = host.on_disconnect("win-a");
        assert!(host.launcher_owns_surface());
        let _ = host.on_hello("win-a".into(), false);
        assert_eq!(host.holder(), Some("win-a"));
    }

    #[test]
    fn client_msg_rejects_invalid_app_ids() {
        assert_eq!(ClientMsg::parse("HELLO -bad"), None);
        assert_eq!(ClientMsg::parse("HELLO launcher"), None);
        assert_eq!(ClientMsg::parse("HELLO plex-player EXTRA"), None);
        assert_eq!(
            ClientMsg::parse("HELLO plex-player"),
            Some(ClientMsg::Hello { id: "plex-player".into(), had_window: false })
        );
        assert_eq!(
            ClientMsg::parse("HELLO plex-player HELD"),
            Some(ClientMsg::Hello { id: "plex-player".into(), had_window: true })
        );
    }

    #[test]
    fn sound_messages_round_trip() {
        assert_eq!(ClientMsg::SoundOn.encode(), b"SOUND ON\n");
        assert_eq!(ClientMsg::parse("SOUND ON"), Some(ClientMsg::SoundOn));
        assert_eq!(ClientMsg::SoundOff.encode(), b"SOUND OFF\n");
        assert_eq!(ClientMsg::parse("SOUND OFF"), Some(ClientMsg::SoundOff));
        assert_eq!(ServerMsg::SoundPlaying.encode(), b"SOUND PLAYING\n");
        assert_eq!(ServerMsg::parse("SOUND PLAYING"), Some(ServerMsg::SoundPlaying));
        assert_eq!(ServerMsg::SoundPaused.encode(), b"SOUND PAUSED\n");
        assert_eq!(ServerMsg::parse("SOUND PAUSED"), Some(ServerMsg::SoundPaused));
        assert_eq!(ServerMsg::SoundLost.encode(), b"SOUND LOST\n");
        assert_eq!(ServerMsg::parse("SOUND LOST"), Some(ServerMsg::SoundLost));
    }

    #[test]
    fn top_screen_messages_round_trip() {
        for (request, line) in [
            (TopRequest::On, "TOP ON"),
            (TopRequest::Held, "TOP ON HELD"),
            (TopRequest::Off, "TOP OFF"),
        ] {
            let msg = ClientMsg::Top(request);
            assert_eq!(msg.encode(), format!("{line}\n").into_bytes());
            assert_eq!(ClientMsg::parse(line), Some(msg));
        }
        for (notice, line) in [(TopNotice::Yours, "TOP YOURS"), (TopNotice::Lost, "TOP LOST")] {
            let msg = ServerMsg::Top(notice);
            assert_eq!(msg.encode(), format!("{line}\n").into_bytes());
            assert_eq!(ServerMsg::parse(line), Some(msg));
        }
    }

    #[test]
    fn a_new_connection_repeats_the_wish_for_the_top_screen_after_hello() {
        assert_eq!(greeting("plex", true, TopRequest::On), b"HELLO plex HELD\nTOP ON\n");
        // An app that only waits asks anew, as above. After `TOP YOURS` it has the screen, unless
        // that crossed `TOP OFF`.
        let held = TopRequest::On.granted();
        assert_eq!(greeting("plex", false, held), b"HELLO plex\nTOP ON HELD\n");
        assert_eq!(TopRequest::Off.granted(), TopRequest::Off);
        assert_eq!(greeting("plex", false, TopRequest::Off), b"HELLO plex\n");
    }

    #[cfg(unix)]
    #[test]
    fn the_wish_for_the_top_screen_survives_a_launcher_restart_until_it_is_taken_back() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;

        let sock =
            std::env::temp_dir().join(format!("nac_top_wish_test_{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let t0 = Instant::now();
        let mut client = super::unix::HandoverClient::new(&sock, "plex");

        // No launcher yet: the wish waits for it.
        let _ = client.step(t0);
        client.send_top(TopRequest::On, t0);
        let launcher = UnixListener::bind(&sock).unwrap();
        // Hears the greeting of a new connection, answers, and hangs up, as in a crash.
        let heard = |client: &mut super::unix::HandoverClient, at: u64, answer: &[u8]| {
            let now = t0 + Duration::from_secs(at);
            let _ = client.step(now);
            let (mut conn, _) = launcher.accept().unwrap();
            let mut bytes = [0u8; 64];
            let n = conn.read(&mut bytes).unwrap();
            conn.write_all(answer).unwrap();
            drop(conn);
            let _ = client.step(now);
            String::from_utf8_lossy(&bytes[..n]).into_owned()
        };
        assert_eq!(heard(&mut client, 20, b""), "HELLO plex\nTOP ON\n");
        assert_eq!(heard(&mut client, 40, b"TOP YOURS\n"), "HELLO plex\nTOP ON\n");
        assert_eq!(heard(&mut client, 60, b""), "HELLO plex\nTOP ON HELD\n");
        client.send_top(TopRequest::Off, t0 + Duration::from_secs(61));
        assert_eq!(heard(&mut client, 80, b"TOP YOURS\n"), "HELLO plex\n");
        assert_eq!(heard(&mut client, 100, b""), "HELLO plex\n");
        let _ = std::fs::remove_file(&sock);
    }

    #[cfg(unix)]
    #[test]
    fn top_screen_requests_carry_the_app_id_and_end_with_the_connection() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;

        use super::unix::HandoverServer;

        let sock =
            std::env::temp_dir().join(format!("nac_top_requests_test_{}.sock", std::process::id()));
        let mut server = HandoverServer::bind(&sock);
        let t0 = Instant::now();
        let requests = |server: &mut HandoverServer| {
            let _ = server.step(t0, &mut |_| {});
            server.take_top_requests()
        };
        let [on, held, off] = [TopRequest::On, TopRequest::Held, TopRequest::Off]
            .map(|request| ("plex".to_owned(), request));

        // Nobody knows whose request this is before HELLO.
        let mut first = UnixStream::connect(&sock).unwrap();
        first.write_all(b"TOP ON\n").unwrap();
        assert!(requests(&mut server).is_empty());
        first.write_all(b"HELLO plex\nTOP ON\nTOP OFF\nTOP ON\n").unwrap();
        assert_eq!(requests(&mut server), [on.clone(), off.clone(), on]);

        // A second connection of the same app ends the first one's request before its own.
        let mut second = UnixStream::connect(&sock).unwrap();
        second.write_all(b"HELLO plex\nTOP ON HELD\n").unwrap();
        assert_eq!(requests(&mut server), [off.clone(), held]);

        server.send_top("plex", TopNotice::Yours);
        server.send_top("gone", TopNotice::Lost);
        let mut answer = [0u8; 10];
        second.read_exact(&mut answer).unwrap();
        assert_eq!(&answer, b"TOP YOURS\n");

        drop(second);
        assert_eq!(requests(&mut server), [off]);
        let _ = std::fs::remove_file(&sock);
    }
}
