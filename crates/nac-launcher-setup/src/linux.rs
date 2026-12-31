//! Linux unit implementation of [`UnitOps`]: `flock`, `mount`, signals, and bounded I/O.

use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::Path;
use std::process::{Command, Stdio};
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

use crate::{BUS_NAME, BusOwner, MountMode, Paths, SERVICE_NAME, ServiceState, UnitOps};

/// Holds a shared or exclusive `flock(2)` on `/run/nac-launcher-install.lock` until dropped.
pub struct UnitLock {
    _file: File,
}

impl UnitLock {
    /// Acquires a non-blocking exclusive lock (`install` / `uninstall`).
    pub fn try_exclusive(path: &Path) -> io::Result<Option<Self>> {
        Self::try_lock(path, libc::LOCK_EX | libc::LOCK_NB)
    }

    /// Acquires a non-blocking shared lock (`status`, so concurrent `status` calls do not block
    /// each other while still detecting an active `install` / `uninstall`).
    pub fn try_shared(path: &Path) -> io::Result<Option<Self>> {
        Self::try_lock(path, libc::LOCK_SH | libc::LOCK_NB)
    }

    fn try_lock(path: &Path, op: libc::c_int) -> io::Result<Option<Self>> {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let file = OpenOptions::new().write(true).create(true).truncate(false).open(path)?;
        // SAFETY: valid file descriptor owned by `file`.
        let rc = unsafe { libc::flock(file.as_raw_fd(), op) };
        if rc == 0 {
            Ok(Some(Self { _file: file }))
        } else {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock { Ok(None) } else { Err(err) }
        }
    }
}

/// Ignores `SIGHUP` once upload is complete so the unit finishes autonomously if SSH drops.
pub fn ignore_sighup() {
    // SAFETY: `SIG_IGN` is a valid signal disposition for `SIGHUP`.
    unsafe {
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
}

/// Unlinks our own temporary binary in `/tmp/nac-launcher-setup-*` or `/run/nac-launcher/setup-*`
/// immediately after startup so it never leaks in RAM tmpfs even if killed.
pub fn unlink_self_if_temp() {
    if let Ok(exe) = std::env::current_exe()
        && let Some(s) = exe.to_str()
        && (s.starts_with("/tmp/nac-launcher-setup-") || s.starts_with("/run/nac-launcher/setup-"))
    {
        let _ = fs::remove_file(exe);
    }
}

/// `Read` adapter over a Unix fd bounded by both total and idle timeouts via `poll(2)`.
pub struct TimedFdReader {
    fd: RawFd,
    deadline: Instant,
    idle_limit: Duration,
}

impl TimedFdReader {
    pub fn new(fd: RawFd, total_limit: Duration, idle_limit: Duration) -> Self {
        Self { fd, deadline: Instant::now() + total_limit, idle_limit }
    }
}

impl Read for TimedFdReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let Some(rem) = self.deadline.checked_duration_since(Instant::now()) else {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "upload timed out"));
            };
            let wait = rem.min(self.idle_limit);
            let ms = wait.as_millis().min(i32::MAX as u128) as libc::c_int;
            let mut pfd = libc::pollfd { fd: self.fd, events: libc::POLLIN, revents: 0 };
            // SAFETY: valid `pollfd` pointing to `self.fd`.
            let prc = unsafe { libc::poll(&mut pfd, 1, ms) };
            if prc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if prc == 0 {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "upload timed out"));
            }
            // SAFETY: `buf` is valid for `buf.len()` writable bytes.
            let n = unsafe { libc::read(self.fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            return Ok(n as usize);
        }
    }
}

/// Real Linux head-unit implementation of [`UnitOps`].
pub struct RealUnit {
    paths: Paths,
    started: Instant,
}

impl RealUnit {
    pub fn new(paths: Paths) -> Self {
        Self { paths, started: Instant::now() }
    }
}

impl UnitOps for RealUnit {
    fn root_mount(&self) -> io::Result<MountMode> {
        mount_mode_of(&self.paths.sys_root)
    }

    fn emmc_is_rw(&self) -> io::Result<bool> {
        Ok(mount_mode_of(&self.paths.emmc_dir)? == MountMode::Rw)
    }

    fn emmc_free_bytes(&self) -> io::Result<u64> {
        let target = CString::new(self.paths.emmc_dir.as_os_str().as_bytes())
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
        // SAFETY: `statvfs` is plain old data; zero-init before syscall.
        let mut svfs: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: `target` is valid NUL-terminated and `svfs` is zero-initialized.
        if unsafe { libc::statvfs(target.as_ptr(), &mut svfs) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((svfs.f_bavail as u64).saturating_mul(svfs.f_frsize as u64))
    }

    fn check_binary_version(&self, bin: &Path) -> Option<String> {
        if !bin.is_file() {
            return None;
        }
        let bin_str = bin.to_str()?;
        let out = self.run_cmd(bin_str, &["--version"], Duration::from_secs(3)).ok()?;
        let line = out.lines().find(|l| !l.trim().is_empty())?.trim();
        let ver = line.strip_prefix("nac-launcher ")?.trim();
        if ver.is_empty() { None } else { Some(ver.to_owned()) }
    }

    fn remount(&mut self, mode: MountMode) -> io::Result<()> {
        let target = CString::new(self.paths.sys_root.as_os_str().as_bytes())
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
        let existing = existing_mount_flags(&target)?;
        let flags = (existing & !libc::MS_RDONLY)
            | libc::MS_REMOUNT
            | if mode == MountMode::Ro { libc::MS_RDONLY } else { 0 };
        // SAFETY: `target` is a valid NUL-terminated path; NULL source/fstype/data for MS_REMOUNT.
        let rc =
            unsafe { libc::mount(ptr::null(), target.as_ptr(), ptr::null(), flags, ptr::null()) };
        if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    fn is_shutting_down(&self) -> bool {
        self.paths.shutdown_flag().exists()
    }

    fn monotonic_micros(&self) -> u64 {
        // SAFETY: `timespec` is plain old data; zero-init before `clock_gettime`.
        let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
        // SAFETY: `ts` points to a valid `libc::timespec`.
        if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } == 0 {
            (ts.tv_sec.max(0) as u64)
                .saturating_mul(1_000_000)
                .saturating_add((ts.tv_nsec.max(0) as u64) / 1_000)
        } else {
            0
        }
    }

    fn restart_service(&mut self, reload: bool) -> io::Result<()> {
        if reload {
            self.run_cmd("systemctl", &["daemon-reload"], Duration::from_secs(30))?;
        }
        let _ = self.run_cmd("systemctl", &["reset-failed", SERVICE_NAME], Duration::from_secs(10));
        self.run_cmd(
            "systemctl",
            &["restart", "--no-block", SERVICE_NAME],
            Duration::from_secs(10),
        )?;
        Ok(())
    }

    fn stop_app_service(&mut self, app_id: &str) {
        let unit = format!("nac-app-{app_id}.service");
        let _ = self.run_cmd("systemctl", &["stop", &unit], Duration::from_secs(10));
    }

    fn service_state(&self) -> Option<ServiceState> {
        let show = self
            .run_cmd(
                "systemctl",
                &[
                    "show",
                    "-p",
                    "ActiveState",
                    "-p",
                    "SubState",
                    "-p",
                    "Result",
                    "-p",
                    "ExecMainStatus",
                    "-p",
                    "MainPID",
                    "-p",
                    "ExecMainStartTimestampMonotonic",
                    SERVICE_NAME,
                ],
                Duration::from_secs(5),
            )
            .ok()?;
        if show.trim().is_empty() {
            return None;
        }

        let mut st = ServiceState::default();
        let mut diag_parts = Vec::new();
        for line in show.lines() {
            if let Some(v) = line.strip_prefix("MainPID=") {
                st.main_pid = v.trim().parse().unwrap_or(0);
            } else if let Some(v) = line.strip_prefix("ExecMainStartTimestampMonotonic=") {
                st.start_stamp = v.trim().parse().unwrap_or(0);
            } else if let Some(v) = line.strip_prefix("ActiveState=") {
                let state = v.trim();
                st.active = state == "active";
                st.failed = state == "failed";
                diag_parts.push(line.trim().to_owned());
            } else if !line.trim().is_empty() {
                diag_parts.push(line.trim().to_owned());
            }
        }
        st.diag = diag_parts.join(" ");
        if st.main_pid != 0 {
            st.exe_is_launcher = pid_is_launcher(st.main_pid, &self.paths.launcher_bin());
        }
        Some(st)
    }

    fn bus_owner(&self) -> Option<BusOwner> {
        let name_arg = format!("string:{BUS_NAME}");
        let owner_out = self
            .run_cmd(
                "dbus-send",
                &[
                    "--system",
                    "--print-reply",
                    "--dest=org.freedesktop.DBus",
                    "/org/freedesktop/DBus",
                    "org.freedesktop.DBus.GetNameOwner",
                    &name_arg,
                ],
                Duration::from_secs(3),
            )
            .ok()?;
        let unique_name = owner_out.lines().find_map(|line| {
            let start = line.find("string \"")? + 8;
            let end = line[start..].find('"')?;
            Some(line[start..start + end].to_owned())
        })?;

        let unique_arg = format!("string:{unique_name}");
        let pid_out = self
            .run_cmd(
                "dbus-send",
                &[
                    "--system",
                    "--print-reply",
                    "--dest=org.freedesktop.DBus",
                    "/org/freedesktop/DBus",
                    "org.freedesktop.DBus.GetConnectionUnixProcessID",
                    &unique_arg,
                ],
                Duration::from_secs(3),
            )
            .ok()?;
        let pid = pid_out.lines().find_map(|line| {
            let rest = line.trim().strip_prefix("uint32 ")?;
            rest.trim().parse::<u32>().ok()
        })?;
        Some(BusOwner { unique_name, pid })
    }

    fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    fn sleep(&mut self, d: Duration) {
        thread::sleep(d);
    }
}

/// Reads existing mount flags via `statvfs(2)` so `MS_REMOUNT` preserves `noatime`/`relatime`/etc.
/// Fails rather than remounting with flags cleared.
fn existing_mount_flags(target: &CString) -> io::Result<libc::c_ulong> {
    // SAFETY: `statvfs` is plain old data; zero-init before syscall.
    let mut svfs: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `target` is valid NUL-terminated and `svfs` is zero-initialized.
    if unsafe { libc::statvfs(target.as_ptr(), &mut svfs) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let f = svfs.f_flag;
    let mut ms: libc::c_ulong = 0;
    if (f & libc::ST_NOSUID) != 0 {
        ms |= libc::MS_NOSUID;
    }
    if (f & libc::ST_NODEV) != 0 {
        ms |= libc::MS_NODEV;
    }
    if (f & libc::ST_NOEXEC) != 0 {
        ms |= libc::MS_NOEXEC;
    }
    if (f & libc::ST_SYNCHRONOUS) != 0 {
        ms |= libc::MS_SYNCHRONOUS;
    }
    if (f & libc::ST_NOATIME) != 0 {
        ms |= libc::MS_NOATIME;
    }
    if (f & libc::ST_NODIRATIME) != 0 {
        ms |= libc::MS_NODIRATIME;
    }
    // Linux ABI `ST_RELATIME` (0x1000), not exported by musl's `libc` bindings.
    const ST_RELATIME: libc::c_ulong = 0x1000;
    if (f & ST_RELATIME) != 0 {
        ms |= libc::MS_RELATIME;
    }
    Ok(ms)
}

fn mount_mode_of(mountpoint: &Path) -> io::Result<MountMode> {
    let mounts = fs::read_to_string("/proc/mounts")?;
    let target = mountpoint.to_string_lossy();
    let mut found = None;
    for line in mounts.lines() {
        let mut fields = line.split_whitespace();
        let (_dev, Some(mp), _fs, Some(opts)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if mp == target {
            for opt in opts.split(',') {
                if opt == "ro" {
                    found = Some(MountMode::Ro);
                } else if opt == "rw" {
                    found = Some(MountMode::Rw);
                }
            }
        }
    }
    found.ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, format!("mount not found: {target}"))
    })
}

fn pid_is_launcher(pid: u32, launcher_bin: &Path) -> bool {
    if fs::read_link(format!("/proc/{pid}/exe")).ok().as_deref() == Some(launcher_bin) {
        return true;
    }
    if let Ok(cmdline) = fs::read(format!("/proc/{pid}/cmdline")) {
        let needle = launcher_bin.as_os_str().as_bytes();
        if cmdline.split(|&b| b == 0).any(|arg| arg == needle) {
            return true;
        }
    }
    false
}

impl RealUnit {
    /// Runs a short-lived command with tiny stdout (`systemctl` / `dbus-send`) under a wall-clock
    /// limit, aborting immediately if `/run/prohibit_service_start` appears during execution.
    fn run_cmd(&self, program: &str, args: &[&str], timeout: Duration) -> io::Result<String> {
        let shutdown_flag = self.paths.shutdown_flag();
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;

        let deadline = Instant::now() + timeout;
        let mut aborted_shutdown = false;
        let status = loop {
            if let Some(st) = child.try_wait()? {
                break Some(st);
            }
            if shutdown_flag.exists() {
                aborted_shutdown = true;
                break None;
            }
            if Instant::now() >= deadline {
                break None;
            }
            thread::sleep(Duration::from_millis(25));
        };

        let Some(st) = status else {
            let _ = child.kill();
            // Reap with a short bound so a child stuck in uninterruptible sleep cannot hang setup.
            let reap_deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < reap_deadline {
                if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
            return if aborted_shutdown {
                Err(io::Error::new(io::ErrorKind::Interrupted, "unit is shutting down"))
            } else {
                Err(io::Error::new(io::ErrorKind::TimedOut, format!("{program} timed out")))
            };
        };

        if !st.success() {
            return Err(io::Error::other(format!("{program} exited with {st}")));
        }

        let mut out = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            let _ = stdout.take(64 * 1024).read_to_end(&mut out);
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    }
}
