//! Non-blocking Unix domain socket connection helper for [`crate::Connection`] and callers.

use std::io;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Instant;

use crate::{Connection, Error, Mode};

/// Connects to a Unix domain socket in non-blocking mode (`SOCK_NONBLOCK | SOCK_CLOEXEC` on
/// Linux) so a stuck peer with a full listen backlog can never block the caller's main loop.
pub fn connect_unix_stream(path: &Path) -> io::Result<UnixStream> {
    #[cfg(target_os = "linux")]
    {
        linux_connect_nonblocking(path)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let s = UnixStream::connect(path)?;
        s.set_nonblocking(true)?;
        Ok(s)
    }
}

impl Connection<UnixStream> {
    /// Connects to a Unix domain socket in non-blocking mode and starts the SASL handshake.
    pub fn connect_unix(
        path: &Path,
        mode: Mode,
        uid: u32,
        handshake_deadline: Instant,
    ) -> Result<Self, Error> {
        let stream = connect_unix_stream(path)?;
        Ok(Self::new(stream, mode, uid, handshake_deadline))
    }
}

#[cfg(target_os = "linux")]
fn linux_connect_nonblocking(path: &Path) -> io::Result<UnixStream> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::FromRawFd;

    const AF_UNIX: i32 = 1;
    const SOCK_STREAM: i32 = 1;
    const SOCK_NONBLOCK: i32 = 0o4000;
    const SOCK_CLOEXEC: i32 = 0o2000000;
    const EINPROGRESS: i32 = 115;

    #[repr(C)]
    struct SockAddrUn {
        sun_family: u16,
        sun_path: [u8; 108],
    }

    unsafe extern "C" {
        fn socket(domain: i32, ty: i32, protocol: i32) -> i32;
        fn connect(fd: i32, addr: *const SockAddrUn, addrlen: u32) -> i32;
        fn close(fd: i32) -> i32;
    }

    let path_bytes = path.as_os_str().as_bytes();
    if path_bytes.is_empty() || path_bytes.len() >= 108 || path_bytes.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid Unix socket path"));
    }

    // SAFETY: `socket` with standard Linux AF_UNIX/SOCK_STREAM flags returns a new fd or -1.
    let fd = unsafe { socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }

    let mut addr = SockAddrUn { sun_family: AF_UNIX as u16, sun_path: [0; 108] };
    addr.sun_path[..path_bytes.len()].copy_from_slice(path_bytes);
    let addr_len = (2 + path_bytes.len() + 1) as u32;

    // SAFETY: `addr` is properly initialized and `addr_len` fits within `SockAddrUn`.
    let rc = unsafe { connect(fd, &addr, addr_len) };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(EINPROGRESS) {
            // SAFETY: `fd` is owned here and not yet wrapped in `UnixStream`.
            unsafe { close(fd) };
            return Err(err);
        }
    }

    // SAFETY: `fd` is an open, owned Unix stream socket created above.
    Ok(unsafe { UnixStream::from_raw_fd(fd) })
}
