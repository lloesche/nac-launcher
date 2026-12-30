//! Minimal, self-healing Wayland `wl_shm` + `wl_ivi` window client.
//!
//! Shared by `nac-launcher` and windowed apps (`nac_app::window`) so the repository has a single
//! Wayland client.
//!
//! Key unit behaviours encoded here:
//! - `winston` advertises two `wl_seat` globals that both report every tap; we bind **only the
//!   first `wl_seat`**.
//! - Commits a first picture as soon as the surface is registered, and thereafter waits for
//!   `wl_buffer::release` before drawing into the shared buffer again.
//! - If the compositor is late or disconnects, reconnects with 1/2/4/10 s backoff without blocking
//!   the caller's poll loop.

/// Touch event delivered from `wl_touch` in surface-local integer pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchEvent {
    Down { id: i32, x: i32, y: i32 },
    Move { id: i32, x: i32, y: i32 },
    Up { id: i32 },
    Cancel,
}

/// Single-finger touch event with finger IDs resolved and last position remembered for `Up`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Touch {
    Down { x: i32, y: i32 },
    Move { x: i32, y: i32 },
    Up { x: i32, y: i32 },
    Cancel,
}

/// Tracks the first active finger from multi-touch `wl_touch` events, ignoring secondary fingers
/// until the active finger lifts or cancels.
#[derive(Debug, Default)]
pub struct SingleTouch {
    active_finger: Option<i32>,
    pos: (i32, i32),
}

impl SingleTouch {
    pub fn feed(&mut self, tev: TouchEvent) -> Option<Touch> {
        match tev {
            TouchEvent::Down { id, x, y } if self.active_finger.is_none() => {
                self.active_finger = Some(id);
                self.pos = (x, y);
                Some(Touch::Down { x, y })
            }
            TouchEvent::Move { id, x, y } if self.active_finger == Some(id) => {
                self.pos = (x, y);
                Some(Touch::Move { x, y })
            }
            TouchEvent::Up { id } if self.active_finger == Some(id) => {
                self.active_finger = None;
                Some(Touch::Up { x: self.pos.0, y: self.pos.1 })
            }
            TouchEvent::Cancel if self.active_finger.take().is_some() => Some(Touch::Cancel),
            _ => None,
        }
    }

    pub fn cancel(&mut self) -> Option<Touch> {
        self.active_finger.take().map(|_| Touch::Cancel)
    }
}

/// Encodes a Wayland string argument (4-byte length including NUL, bytes, NUL, 4-byte padding).
pub fn wl_put_str(buf: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    let len = (bytes.len() + 1) as u32;
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(bytes);
    buf.push(0);
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}

/// Decodes a little-endian `u32` from a Wayland event payload.
pub fn wl_read_u32(b: &[u8], off: &mut usize) -> Option<u32> {
    let end = off.checked_add(4)?;
    let slice = b.get(*off..end)?;
    *off = end;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Decodes a little-endian `i32` from a Wayland event payload.
pub fn wl_read_i32(b: &[u8], off: &mut usize) -> Option<i32> {
    wl_read_u32(b, off).map(|v| v as i32)
}

/// Decodes a Wayland 24.8 fixed-point coordinate rounded to integer pixels.
pub fn wl_fixed_to_px(raw: i32) -> i32 {
    ((raw as f64) / 256.0).round() as i32
}

/// Decodes a NUL-terminated padded Wayland string from `b` at `off` without 32-bit overflow.
pub fn wl_read_str(b: &[u8], off: &mut usize) -> Option<String> {
    let len = usize::try_from(wl_read_u32(b, off)?).ok()?;
    let padded = len.checked_next_multiple_of(4)?;
    let end = off.checked_add(padded)?;
    if len == 0 || end > b.len() {
        return None;
    }
    let s = String::from_utf8_lossy(&b[*off..*off + len - 1]).into_owned();
    *off = end;
    Some(s)
}

/// Pure Wayland protocol state machine (seat deduplication, double-buffered `wl_buffer::release`
/// gating, touch decoding).
#[derive(Debug)]
pub struct ProtocolState {
    next_id: u32,
    pub registry_id: u32,
    pub compositor_id: Option<u32>,
    pub shm_id: Option<u32>,
    pub ivi_id: Option<u32>,
    /// Only the FIRST `wl_seat` global is bound so `winston`'s dual seats never duplicate taps.
    pub seat_id: Option<u32>,
    pub touch_id: Option<u32>,
    pub surface_id: Option<u32>,
    pub pool_id: Option<u32>,
    pub buffer_ids: [Option<u32>; 2],
    pub buffer_busy: [bool; 2],
    pub first_frame_committed: bool,
    pub protocol_error: Option<String>,
}

/// Outbound Wayland wire message produced by [`ProtocolState`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutMsg {
    pub object_id: u32,
    pub opcode: u16,
    pub payload: Vec<u8>,
}

impl Default for ProtocolState {
    fn default() -> Self {
        Self::new()
    }
}

impl ProtocolState {
    pub fn new() -> Self {
        Self {
            next_id: 2,
            registry_id: 0,
            compositor_id: None,
            shm_id: None,
            ivi_id: None,
            seat_id: None,
            touch_id: None,
            surface_id: None,
            pool_id: None,
            buffer_ids: [None, None],
            buffer_busy: [false, false],
            first_frame_committed: false,
            protocol_error: None,
        }
    }

    pub fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(2);
        id
    }

    /// Emits `wl_display::get_registry`.
    pub fn request_registry(&mut self) -> OutMsg {
        let id = self.alloc_id();
        self.registry_id = id;
        OutMsg { object_id: 1, opcode: 1, payload: id.to_le_bytes().to_vec() }
    }

    /// Returns `true` when the essential globals (`wl_compositor`, `wl_shm`, `wl_ivi`) are bound.
    pub fn globals_ready(&self) -> bool {
        self.compositor_id.is_some() && self.shm_id.is_some() && self.ivi_id.is_some()
    }

    /// Returns the index (`0` or `1`) of a free double-buffer slot, if the surface is ready and
    /// at least one buffer has been released by the compositor.
    pub fn free_buffer_slot(&self) -> Option<usize> {
        self.surface_id?;
        (0..2).find(|&i| self.buffer_ids[i].is_some() && !self.buffer_busy[i])
    }

    /// Returns `true` when we have a registered surface and a released buffer to draw into.
    pub fn can_draw(&self) -> bool {
        self.free_buffer_slot().is_some()
    }

    /// Handles one incoming Wayland event frame, returning any outbound responses and touch events.
    pub fn handle_event(
        &mut self,
        obj: u32,
        op: u16,
        payload: &[u8],
        out: &mut Vec<OutMsg>,
        touches: &mut Vec<TouchEvent>,
    ) {
        let mut off = 0;
        if obj == 1 && op == 0 {
            let err_obj = wl_read_u32(payload, &mut off).unwrap_or(0);
            let code = wl_read_u32(payload, &mut off).unwrap_or(0);
            let msg = wl_read_str(payload, &mut off).unwrap_or_default();
            self.protocol_error =
                Some(format!("wl_display error obj={err_obj} code={code}: {msg}"));
            return;
        }
        if obj == self.registry_id && op == 0 {
            let Some(name) = wl_read_u32(payload, &mut off) else {
                return;
            };
            let Some(iface) = wl_read_str(payload, &mut off) else {
                return;
            };
            let _ver = wl_read_u32(payload, &mut off);
            match iface.as_str() {
                "wl_compositor" if self.compositor_id.is_none() => {
                    let id = self.bind_global(name, &iface, 1, out);
                    self.compositor_id = Some(id);
                }
                "wl_shm" if self.shm_id.is_none() => {
                    let id = self.bind_global(name, &iface, 1, out);
                    self.shm_id = Some(id);
                }
                "wl_ivi" if self.ivi_id.is_none() => {
                    let id = self.bind_global(name, &iface, 1, out);
                    self.ivi_id = Some(id);
                }
                "wl_seat" if self.seat_id.is_none() => {
                    // Bind ONLY the first seat so winston's second seat never duplicates taps.
                    let id = self.bind_global(name, &iface, 1, out);
                    self.seat_id = Some(id);
                }
                _ => {}
            }
            return;
        }
        if Some(obj) == self.seat_id && op == 0 {
            let Some(caps) = wl_read_u32(payload, &mut off) else {
                return;
            };
            // WL_SEAT_CAPABILITY_TOUCH = 4
            if (caps & 4) != 0 && self.touch_id.is_none() {
                let tid = self.alloc_id();
                self.touch_id = Some(tid);
                out.push(OutMsg { object_id: obj, opcode: 2, payload: tid.to_le_bytes().to_vec() });
            }
            return;
        }
        if Some(obj) == self.touch_id {
            match op {
                0 => {
                    let _serial = wl_read_u32(payload, &mut off);
                    let _time = wl_read_u32(payload, &mut off);
                    let _surf = wl_read_u32(payload, &mut off);
                    if let (Some(id), Some(fx), Some(fy)) = (
                        wl_read_i32(payload, &mut off),
                        wl_read_i32(payload, &mut off),
                        wl_read_i32(payload, &mut off),
                    ) {
                        touches.push(TouchEvent::Down {
                            id,
                            x: wl_fixed_to_px(fx),
                            y: wl_fixed_to_px(fy),
                        });
                    }
                }
                1 => {
                    let _serial = wl_read_u32(payload, &mut off);
                    let _time = wl_read_u32(payload, &mut off);
                    if let Some(id) = wl_read_i32(payload, &mut off) {
                        touches.push(TouchEvent::Up { id });
                    }
                }
                2 => {
                    let _time = wl_read_u32(payload, &mut off);
                    if let (Some(id), Some(fx), Some(fy)) = (
                        wl_read_i32(payload, &mut off),
                        wl_read_i32(payload, &mut off),
                        wl_read_i32(payload, &mut off),
                    ) {
                        touches.push(TouchEvent::Move {
                            id,
                            x: wl_fixed_to_px(fx),
                            y: wl_fixed_to_px(fy),
                        });
                    }
                }
                4 => touches.push(TouchEvent::Cancel),
                _ => {}
            }
            return;
        }
        if op == 0 {
            for i in 0..2 {
                if self.buffer_ids[i] == Some(obj) {
                    // wl_buffer::release
                    self.buffer_busy[i] = false;
                    return;
                }
            }
        }
    }

    fn bind_global(&mut self, name: u32, iface: &str, ver: u32, out: &mut Vec<OutMsg>) -> u32 {
        let new_id = self.alloc_id();
        let mut payload = Vec::new();
        payload.extend_from_slice(&name.to_le_bytes());
        wl_put_str(&mut payload, iface);
        payload.extend_from_slice(&ver.to_le_bytes());
        payload.extend_from_slice(&new_id.to_le_bytes());
        out.push(OutMsg { object_id: self.registry_id, opcode: 0, payload });
        new_id
    }
}

/// Unix Wayland socket & shared-memory buffer implementation (used on the head unit).
#[cfg(unix)]
pub mod unix {
    use std::fs::{self, File};
    use std::io::{self, Read, Write};
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::{AsRawFd, RawFd};
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::ptr;
    use std::slice;
    use std::time::Instant;

    use crate::runtime::{RECONNECT_BACKOFFS, log};

    use super::{OutMsg, ProtocolState, TouchEvent, wl_put_str};

    const SOL_SOCKET: i32 = 1;
    const SCM_RIGHTS: i32 = 1;
    const PROT_READ: i32 = 1;
    const PROT_WRITE: i32 = 2;
    const MAP_SHARED: i32 = 1;
    #[cfg(target_env = "musl")]
    type OffT = i64;
    #[cfg(not(target_env = "musl"))]
    type OffT = isize;

    #[repr(C)]
    struct Iovec {
        iov_base: *mut u8,
        iov_len: usize,
    }

    #[repr(C)]
    struct Msghdr {
        msg_name: *mut u8,
        msg_namelen: u32,
        msg_iov: *mut Iovec,
        msg_iovlen: usize,
        msg_control: *mut u8,
        msg_controllen: usize,
        msg_flags: i32,
    }

    #[repr(C)]
    struct Cmsghdr {
        cmsg_len: usize,
        cmsg_level: i32,
        cmsg_type: i32,
    }

    unsafe extern "C" {
        fn sendmsg(fd: i32, msg: *const Msghdr, flags: i32) -> isize;
        fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: OffT) -> *mut u8;
        fn munmap(addr: *mut u8, len: usize) -> i32;
        fn posix_fallocate(fd: i32, offset: OffT, len: OffT) -> i32;
    }

    struct ShmBuf {
        file: File,
        ptr: *mut u8,
        len: usize,
    }

    impl ShmBuf {
        fn new(size: usize) -> io::Result<Self> {
            // Without a name as soon as it is open: nothing stays behind, however we end.
            let path = format!("/tmp/nac_wayland_shm_{}", std::process::id());
            let _ = fs::remove_file(&path);
            let file =
                File::options().read(true).write(true).create_new(true).mode(0o600).open(&path)?;
            fs::remove_file(&path)?;
            // SAFETY: `file` is open. Reserving the blocks now makes a full `/tmp` an error here
            // instead of a SIGBUS at the first drawing.
            let rc = unsafe { posix_fallocate(file.as_raw_fd(), 0 as OffT, size as OffT) };
            if rc != 0 {
                return Err(io::Error::from_raw_os_error(rc));
            }
            // SAFETY: `file` is open and `size` bytes long.
            let ptr = unsafe {
                mmap(
                    ptr::null_mut(),
                    size,
                    PROT_READ | PROT_WRITE,
                    MAP_SHARED,
                    file.as_raw_fd(),
                    0 as OffT,
                )
            };
            if ptr == usize::MAX as *mut u8 || ptr.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { file, ptr, len: size })
        }

        fn as_mut_slice(&mut self) -> &mut [u8] {
            // SAFETY: `ptr` is valid for `len` bytes for the lifetime of `ShmBuf`.
            unsafe { slice::from_raw_parts_mut(self.ptr, self.len) }
        }
    }

    impl Drop for ShmBuf {
        fn drop(&mut self) {
            // SAFETY: `ptr` and `len` came from `mmap`, and nobody else has them.
            unsafe { munmap(self.ptr, self.len) };
        }
    }

    /// Self-healing Wayland `wl_shm` window registered with `wl_ivi`.
    pub struct Window {
        runtime_dir: PathBuf,
        surface_name: String,
        width: i32,
        height: i32,
        active: bool,
        sock: Option<UnixStream>,
        shm: Option<ShmBuf>,
        proto: ProtocolState,
        rx: Vec<u8>,
        retry_idx: usize,
        next_retry: Option<Instant>,
        cancel_pending: bool,
    }

    impl Window {
        pub fn new(surface_name: impl Into<String>, width: i32, height: i32) -> Self {
            let dir = std::env::var_os("XDG_RUNTIME_DIR").unwrap_or_else(|| "/tmp".into());
            Self::in_runtime_dir(dir.into(), surface_name, width, height)
        }

        /// A window of the compositor whose socket is in `runtime_dir`.
        pub(super) fn in_runtime_dir(
            runtime_dir: PathBuf,
            surface_name: impl Into<String>,
            width: i32,
            height: i32,
        ) -> Self {
            Self {
                runtime_dir,
                surface_name: surface_name.into(),
                width,
                height,
                active: true,
                sock: None,
                shm: None,
                proto: ProtocolState::new(),
                rx: Vec::new(),
                retry_idx: 0,
                next_retry: None,
                cancel_pending: false,
            }
        }

        /// Enables or disables this Wayland surface.
        ///
        /// Disabling destroys `wl_surface` and closes the compositor socket immediately so another
        /// process can register the same `wl_ivi` surface name cleanly.
        pub fn set_active(&mut self, active: bool) {
            if self.active == active {
                return;
            }
            self.active = active;
            if active {
                self.retry_idx = 0;
                self.next_retry = None;
            } else {
                self.release_surface();
            }
        }

        /// Immediately destroys the Wayland surface (if created), waits briefly for a
        /// `wl_display::sync` roundtrip so the compositor deregisters the IVI surface name before
        /// another process claims it, and closes the compositor socket.
        pub fn release_surface(&mut self) {
            if let Some(surf_id) = self.proto.surface_id {
                // wl_surface::destroy (opcode 0, no payload)
                let _ =
                    self.send_msg(&OutMsg { object_id: surf_id, opcode: 0, payload: Vec::new() });
                // wl_display::sync (object 1, opcode 0, new_id = callback_id)
                let cb_id = self.proto.alloc_id();
                if self
                    .send_msg(&OutMsg {
                        object_id: 1,
                        opcode: 0,
                        payload: cb_id.to_le_bytes().to_vec(),
                    })
                    .is_ok()
                {
                    self.wait_sync_done(cb_id, std::time::Duration::from_millis(100));
                }
            }
            self.sock = None;
            self.shm = None;
            self.proto = ProtocolState::new();
            self.rx.clear();
            self.cancel_pending = true;
        }

        /// Destroys and re-registers the surface when the launcher already believes it owns the
        /// window (e.g., recovering after a launcher restart while an app held the surface).
        pub fn reregister(&mut self) {
            if !self.active {
                return;
            }
            self.release_surface();
            self.retry_idx = 0;
            self.next_retry = None;
        }

        fn wait_sync_done(&mut self, cb_id: u32, limit: std::time::Duration) {
            let deadline = Instant::now() + limit;
            while Instant::now() < deadline {
                let Some(ref mut sock) = self.sock else {
                    return;
                };
                let mut tmp = [0u8; 512];
                match sock.read(&mut tmp) {
                    Ok(0) => return,
                    Ok(n) => self.rx.extend_from_slice(&tmp[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        let rem = deadline.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            return;
                        }
                        crate::runtime::poll(
                            &[(sock.as_raw_fd(), false)],
                            rem.min(std::time::Duration::from_millis(20)),
                        );
                        continue;
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => return,
                }
                while self.rx.len() >= 8 {
                    let obj = u32::from_le_bytes([self.rx[0], self.rx[1], self.rx[2], self.rx[3]]);
                    let word = u32::from_le_bytes([self.rx[4], self.rx[5], self.rx[6], self.rx[7]]);
                    let size = (word >> 16) as usize;
                    let op = (word & 0xffff) as u16;
                    if size < 8 || !size.is_multiple_of(4) {
                        return;
                    }
                    if self.rx.len() < size {
                        break;
                    }
                    self.rx.drain(..size);
                    if obj == cb_id && op == 0 {
                        return;
                    }
                }
            }
        }

        /// Returns the Wayland socket fd for `poll`, if currently connected.
        pub fn fd(&self) -> Option<RawFd> {
            self.sock.as_ref().map(AsRawFd::as_raw_fd)
        }

        /// Returns `true` when the window is ready to accept a frame (`wl_buffer::release` received
        /// or first frame not yet committed).
        pub fn can_draw(&self) -> bool {
            self.active && self.sock.is_some() && self.proto.can_draw()
        }

        /// Returns `true` if the window is connected and has not yet committed its first picture.
        pub fn needs_first_frame(&self) -> bool {
            self.can_draw() && !self.proto.first_frame_committed
        }

        /// Advances connection/healing and drains incoming Wayland events.
        pub fn step(&mut self, now: Instant) -> Vec<TouchEvent> {
            let mut touches = Vec::new();
            if std::mem::take(&mut self.cancel_pending) {
                touches.push(TouchEvent::Cancel);
            }
            if !self.active {
                return touches;
            }
            if self.sock.is_none() {
                if self.next_retry.is_none_or(|t| now >= t) {
                    self.try_connect(now);
                }
                return touches;
            }

            let mut failed = false;
            const MAX_WL_RX: usize = 256 * 1024;
            if let Some(ref mut sock) = self.sock {
                let mut tmp = [0u8; 4096];
                loop {
                    if self.rx.len() >= MAX_WL_RX {
                        failed = true;
                        break;
                    }
                    match sock.read(&mut tmp) {
                        Ok(0) => {
                            failed = true;
                            break;
                        }
                        Ok(n) => self.rx.extend_from_slice(&tmp[..n]),
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            failed = true;
                            break;
                        }
                    }
                }
            }

            if !failed {
                let mut out = Vec::new();
                while self.rx.len() >= 8 {
                    let obj = u32::from_le_bytes([self.rx[0], self.rx[1], self.rx[2], self.rx[3]]);
                    let word = u32::from_le_bytes([self.rx[4], self.rx[5], self.rx[6], self.rx[7]]);
                    let size = (word >> 16) as usize;
                    let op = (word & 0xffff) as u16;
                    if size < 8 || !size.is_multiple_of(4) {
                        failed = true;
                        break;
                    }
                    if self.rx.len() < size {
                        break;
                    }
                    let payload = self.rx[8..size].to_vec();
                    self.rx.drain(..size);
                    self.proto.handle_event(obj, op, &payload, &mut out, &mut touches);
                }
                if self.proto.protocol_error.is_some() {
                    failed = true;
                } else {
                    for msg in out {
                        if self.send_msg(&msg).is_err() {
                            failed = true;
                            break;
                        }
                    }
                    if !failed && self.proto.globals_ready() && self.proto.surface_id.is_none() {
                        match self.setup_surface_and_buffer() {
                            Ok(()) => self.retry_idx = 0,
                            Err(err) => {
                                log(format_args!("nac-app: wayland window setup failed: {err}"));
                                failed = true;
                            }
                        }
                    }
                }
            }

            if failed {
                self.disconnect(now);
                if std::mem::take(&mut self.cancel_pending) {
                    touches.push(TouchEvent::Cancel);
                }
            }
            touches
        }

        /// Renders `picture` directly into a free shared-memory double-buffer slot as premultiplied
        /// `ARGB8888` and commits the surface. Waits for `wl_buffer::release` before reusing a
        /// slot.
        pub fn present_picture(
            &mut self,
            renderer: &mut nac_draw::CpuRenderer,
            picture: &nac_draw::Picture,
            now: Instant,
        ) -> bool {
            if !self.active {
                return false;
            }
            let Some(slot) = self.proto.free_buffer_slot() else {
                return false;
            };
            let (Some(surf), Some(buf)) = (self.proto.surface_id, self.proto.buffer_ids[slot])
            else {
                return false;
            };
            let frame_bytes = (self.width * 4 * self.height) as usize;
            let Some(ref mut shm) = self.shm else {
                return false;
            };
            let start = slot * frame_bytes;
            let dst = &mut shm.as_mut_slice()[start..start + frame_bytes];
            if let Err(err) = renderer.render_argb8888(picture, dst) {
                log(format_args!("nac-app: render_argb8888 failed: {err}"));
                return false;
            }

            let mut attach = Vec::with_capacity(12);
            attach.extend_from_slice(&buf.to_le_bytes());
            attach.extend_from_slice(&0i32.to_le_bytes());
            attach.extend_from_slice(&0i32.to_le_bytes());

            let mut damage = Vec::with_capacity(16);
            damage.extend_from_slice(&0i32.to_le_bytes());
            damage.extend_from_slice(&0i32.to_le_bytes());
            damage.extend_from_slice(&self.width.to_le_bytes());
            damage.extend_from_slice(&self.height.to_le_bytes());

            let res = self
                .send_msg(&OutMsg { object_id: surf, opcode: 1, payload: attach })
                .and_then(|()| {
                    self.send_msg(&OutMsg { object_id: surf, opcode: 2, payload: damage })
                })
                .and_then(|()| {
                    self.send_msg(&OutMsg { object_id: surf, opcode: 6, payload: Vec::new() })
                });

            if res.is_err() {
                self.disconnect(now);
                return false;
            }
            self.proto.buffer_busy[slot] = true;
            self.proto.first_frame_committed = true;
            true
        }

        fn try_connect(&mut self, now: Instant) {
            match nac_dbus::connect_unix_stream(&self.runtime_dir.join("wayland-0")) {
                Ok(sock) => {
                    self.sock = Some(sock);
                    self.proto = ProtocolState::new();
                    self.rx.clear();
                    self.next_retry = None;
                    let req = self.proto.request_registry();
                    if self.send_msg(&req).is_err() {
                        self.disconnect(now);
                    }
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
            self.sock = None;
            self.shm = None;
            self.proto = ProtocolState::new();
            self.rx.clear();
            self.cancel_pending = true;
            let delay = RECONNECT_BACKOFFS[self.retry_idx.min(RECONNECT_BACKOFFS.len() - 1)];
            self.retry_idx = self.retry_idx.saturating_add(1);
            self.next_retry = Some(now + delay);
        }

        fn setup_surface_and_buffer(&mut self) -> io::Result<()> {
            let stride = self.width * 4;
            let frame_size = (stride * self.height) as usize;
            let pool_size = frame_size * 2;
            let shm = ShmBuf::new(pool_size)?;
            let shm_fd = shm.file.as_raw_fd();
            self.shm = Some(shm);

            let shm_id = self.proto.shm_id.ok_or_else(|| io::Error::other("missing wl_shm"))?;
            let comp_id = self
                .proto
                .compositor_id
                .ok_or_else(|| io::Error::other("missing wl_compositor"))?;
            let ivi_id = self.proto.ivi_id.ok_or_else(|| io::Error::other("missing wl_ivi"))?;

            let pool_id = self.proto.alloc_id();
            let mut pool_p = Vec::with_capacity(8);
            pool_p.extend_from_slice(&pool_id.to_le_bytes());
            pool_p.extend_from_slice(&(pool_size as i32).to_le_bytes());
            self.send_msg_with_fd(shm_id, 0, &pool_p, shm_fd)?;
            self.proto.pool_id = Some(pool_id);

            for i in 0..2 {
                let buf_id = self.proto.alloc_id();
                let offset = (i * frame_size) as i32;
                let mut buf_p = Vec::with_capacity(24);
                buf_p.extend_from_slice(&buf_id.to_le_bytes());
                buf_p.extend_from_slice(&offset.to_le_bytes());
                buf_p.extend_from_slice(&self.width.to_le_bytes());
                buf_p.extend_from_slice(&self.height.to_le_bytes());
                buf_p.extend_from_slice(&stride.to_le_bytes());
                buf_p.extend_from_slice(&0u32.to_le_bytes()); // WL_SHM_FORMAT_ARGB8888
                self.send_msg(&OutMsg { object_id: pool_id, opcode: 0, payload: buf_p })?;
                self.proto.buffer_ids[i] = Some(buf_id);
                self.proto.buffer_busy[i] = false;
            }

            let surf_id = self.proto.alloc_id();
            self.send_msg(&OutMsg {
                object_id: comp_id,
                opcode: 0,
                payload: surf_id.to_le_bytes().to_vec(),
            })?;
            let mut reg_p = Vec::new();
            reg_p.extend_from_slice(&surf_id.to_le_bytes());
            wl_put_str(&mut reg_p, &self.surface_name);
            self.send_msg(&OutMsg { object_id: ivi_id, opcode: 0, payload: reg_p })?;
            self.proto.surface_id = Some(surf_id);
            Ok(())
        }

        fn send_msg(&mut self, msg: &OutMsg) -> io::Result<()> {
            let sock = self.sock.as_mut().ok_or_else(|| io::Error::other("not connected"))?;
            let size = (8 + msg.payload.len()) as u32;
            let mut pkt = Vec::with_capacity(size as usize);
            pkt.extend_from_slice(&msg.object_id.to_le_bytes());
            pkt.extend_from_slice(&((size << 16) | (msg.opcode as u32)).to_le_bytes());
            pkt.extend_from_slice(&msg.payload);
            sock.write_all(&pkt)
        }

        fn send_msg_with_fd(
            &mut self,
            obj: u32,
            op: u16,
            payload: &[u8],
            fd_to_send: RawFd,
        ) -> io::Result<()> {
            let sock = self.sock.as_mut().ok_or_else(|| io::Error::other("not connected"))?;
            let size = (8 + payload.len()) as u32;
            let mut pkt = Vec::with_capacity(size as usize);
            pkt.extend_from_slice(&obj.to_le_bytes());
            pkt.extend_from_slice(&((size << 16) | (op as u32)).to_le_bytes());
            pkt.extend_from_slice(payload);

            let mut iov = Iovec { iov_base: pkt.as_mut_ptr(), iov_len: pkt.len() };
            let cmsg_hdr_size = std::mem::size_of::<Cmsghdr>();
            let align = std::mem::size_of::<usize>();
            let aligned_hdr = (cmsg_hdr_size + align - 1) & !(align - 1);
            let cmsg_len = aligned_hdr + 4;
            let cmsg_space = (cmsg_len + align - 1) & !(align - 1);
            // Allocate as `Vec<usize>` so the buffer is guaranteed `usize`-aligned for `Cmsghdr`.
            let mut cbuf = vec![0usize; cmsg_space.div_ceil(align)];
            let cbuf_bytes = cbuf.as_mut_ptr().cast::<u8>();
            // SAFETY: `cbuf` is `usize`-aligned and sized for one `Cmsghdr` + one `RawFd`.
            unsafe {
                let hdr = cbuf.as_mut_ptr().cast::<Cmsghdr>();
                (*hdr).cmsg_len = cmsg_len;
                (*hdr).cmsg_level = SOL_SOCKET;
                (*hdr).cmsg_type = SCM_RIGHTS;
                ptr::copy_nonoverlapping(
                    (&fd_to_send as *const i32).cast::<u8>(),
                    cbuf_bytes.add(aligned_hdr),
                    4,
                );
            }
            let msg = Msghdr {
                msg_name: ptr::null_mut(),
                msg_namelen: 0,
                msg_iov: &mut iov,
                msg_iovlen: 1,
                msg_control: cbuf_bytes,
                msg_controllen: cmsg_space,
                msg_flags: 0,
            };
            // SAFETY: `msg` references live `iov` and `cbuf` for the duration of `sendmsg`.
            let n = unsafe { sendmsg(sock.as_raw_fd(), &msg, 0) };
            if n != pkt.len() as isize {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn global_payload(name: u32, iface: &str, ver: u32) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&name.to_le_bytes());
        wl_put_str(&mut p, iface);
        p.extend_from_slice(&ver.to_le_bytes());
        p
    }

    #[test]
    fn binds_only_the_first_seat_ignoring_second_seat() {
        let mut proto = ProtocolState::new();
        let _ = proto.request_registry();
        let mut out = Vec::new();
        let mut touches = Vec::new();

        proto.handle_event(
            proto.registry_id,
            0,
            &global_payload(6, "wl_seat", 1),
            &mut out,
            &mut touches,
        );
        proto.handle_event(
            proto.registry_id,
            0,
            &global_payload(7, "wl_seat", 1),
            &mut out,
            &mut touches,
        );

        assert!(proto.seat_id.is_some());
        assert_eq!(out.len(), 1, "only the first wl_seat must be bound");
    }

    #[test]
    fn waits_for_buffer_release_before_allowing_next_draw() {
        let mut proto = ProtocolState::new();
        proto.surface_id = Some(10);
        proto.buffer_ids = [Some(11), Some(12)];
        assert_eq!(proto.free_buffer_slot(), Some(0));

        proto.buffer_busy[0] = true;
        assert_eq!(proto.free_buffer_slot(), Some(1));

        proto.buffer_busy[1] = true;
        assert!(!proto.can_draw());

        let mut out = Vec::new();
        let mut touches = Vec::new();
        proto.handle_event(11, 0, &[], &mut out, &mut touches);
        assert_eq!(proto.free_buffer_slot(), Some(0));
    }

    #[test]
    fn wl_read_str_rejects_max_u32_without_overflow() {
        let mut off = 0;
        assert_eq!(wl_read_str(&u32::MAX.to_le_bytes(), &mut off), None);
    }

    #[cfg(unix)]
    #[test]
    fn compositor_restart_emits_cancel_and_reconnects_after_backoff() {
        use std::os::unix::net::UnixListener;
        use std::time::{Duration, Instant};

        let dir = std::env::temp_dir().join(format!("nac_wl_restart_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("wayland-0");
        let l1 = UnixListener::bind(&sock_path).unwrap();
        l1.set_nonblocking(true).unwrap();

        let t0 = Instant::now();
        let mut win =
            unix::Window::in_runtime_dir(dir.clone(), "/Browser/IWebPageWindow1", 800, 425);
        let _ = win.step(t0);
        let (peer1, _) = l1.accept().unwrap();
        assert!(win.fd().is_some());

        // Compositor crashes (peer1 drops + listener replaced).
        drop(peer1);
        drop(l1);
        let touches = win.step(t0 + Duration::from_millis(10));
        assert_eq!(touches, vec![TouchEvent::Cancel]);
        assert!(win.fd().is_none());

        // Compositor restarts -> window reconnects after 1 s backoff.
        let _ = std::fs::remove_file(&sock_path);
        let l2 = UnixListener::bind(&sock_path).unwrap();
        l2.set_nonblocking(true).unwrap();
        let _ = win.step(t0 + Duration::from_secs(2));
        assert!(l2.accept().is_ok(), "window must reconnect after compositor restart");
        assert!(win.fd().is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
