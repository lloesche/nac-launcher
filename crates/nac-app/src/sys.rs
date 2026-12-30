//! Thin, documented Unix FFI layer (`poll`, `getuid`, and `SIGTERM` self-pipe).
//!
//! All `unsafe` code in `nac-app` lives in this module.

use std::os::unix::io::RawFd;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::Duration;

const SIGTERM: i32 = 15;
const F_GETFD: i32 = 1;
const F_SETFD: i32 = 2;
const F_GETFL: i32 = 3;
const F_SETFL: i32 = 4;
const FD_CLOEXEC: i32 = 1;
#[cfg(target_os = "linux")]
const O_NONBLOCK: i32 = 0o4000;
#[cfg(not(target_os = "linux"))]
const O_NONBLOCK: i32 = 0x0004;

pub(crate) const POLLIN: i16 = 0x0001;
pub(crate) const POLLOUT: i16 = 0x0004;

#[repr(C)]
pub(crate) struct PollFd {
    pub fd: i32,
    pub events: i16,
    pub revents: i16,
}

static SIGTERM_RECEIVED: AtomicBool = AtomicBool::new(false);
static WAKE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);
static WAKE_READ_FD: AtomicI32 = AtomicI32::new(-1);
static SIGTERM_ONCE: Once = Once::new();

unsafe extern "C" {
    fn poll(fds: *mut PollFd, nfds: usize, timeout: i32) -> i32;
    fn getuid() -> u32;
    fn signal(sig: i32, handler: usize) -> usize;
    fn pipe(fds: *mut i32) -> i32;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    fn read(fd: i32, buf: *mut std::ffi::c_void, count: usize) -> isize;
    fn write(fd: i32, buf: *const std::ffi::c_void, count: usize) -> isize;
}

extern "C" fn handle_sigterm(_sig: i32) {
    SIGTERM_RECEIVED.store(true, Ordering::SeqCst);
    let fd = WAKE_WRITE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let b = 1u8;
        // SAFETY: `write` is async-signal-safe and `fd` is non-blocking.
        let _ = unsafe { write(fd, (&b as *const u8).cast(), 1) };
    }
}

pub(crate) fn current_uid() -> u32 {
    // SAFETY: `getuid` has no preconditions and always succeeds.
    unsafe { getuid() }
}

pub(crate) fn poll_fds(fds: &mut [PollFd], timeout: Duration) {
    let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    // SAFETY: `fds` is a valid mutable slice of `PollFd` for the duration of the call.
    let _ = unsafe { poll(fds.as_mut_ptr(), fds.len(), ms) };
}

pub(crate) fn install_sigterm() -> Option<RawFd> {
    SIGTERM_ONCE.call_once(|| {
        let mut fds = [-1i32; 2];
        // SAFETY: `pipe` initializes the two-element array; `fcntl` on the freshly opened pipe
        // descriptors sets `FD_CLOEXEC` and `O_NONBLOCK` so the signal handler never blocks and
        // child processes do not inherit the pipe.
        unsafe {
            if pipe(fds.as_mut_ptr()) == 0 {
                for &fd in &fds {
                    let fd_flags = fcntl(fd, F_GETFD);
                    if fd_flags >= 0 {
                        let _ = fcntl(fd, F_SETFD, fd_flags | FD_CLOEXEC);
                    }
                    let fl_flags = fcntl(fd, F_GETFL);
                    if fl_flags >= 0 {
                        let _ = fcntl(fd, F_SETFL, fl_flags | O_NONBLOCK);
                    }
                }
                WAKE_READ_FD.store(fds[0], Ordering::Relaxed);
                WAKE_WRITE_FD.store(fds[1], Ordering::Relaxed);
            }
        }
        // SAFETY: `handle_sigterm` only performs atomic stores and an async-signal-safe
        // non-blocking `write`.
        unsafe {
            signal(SIGTERM, handle_sigterm as *const () as usize);
        }
    });
    let fd = WAKE_READ_FD.load(Ordering::Relaxed);
    (fd >= 0).then_some(fd)
}

pub(crate) fn drain_fd(fd: RawFd) {
    let mut buf = [0u8; 64];
    // SAFETY: `fd` is non-blocking and `buf` is valid for writes.
    while unsafe { read(fd, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
}

pub(crate) fn sigterm_received() -> bool {
    SIGTERM_RECEIVED.load(Ordering::SeqCst)
}
