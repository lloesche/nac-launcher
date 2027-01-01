//! Installs, updates, checks, and removes the NAC launcher over SSH.
//!
//! Copies the embedded static ARMv7 `nac-launcher-setup` program to `/tmp` on the unit, streams
//! the embedded unit bundle (`launcher/nac-launcher`, `launcher/glibc/`, and bundled `apps/`),
//! runs it over SSH with a wall-clock timeout, and removes the setup program on exit.

pub mod cli;
pub mod protocol;

use std::io::Write;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nac_ssh::{Address, RunOutcome};

use crate::protocol::{DoneLine, Event, SessionReport};

/// Embedded static ARMv7 `nac-launcher-setup` program, when built with `NAC_LAUNCHER_SETUP`.
#[cfg(embedded_setup)]
const SETUP: Option<&[u8]> = Some(include_bytes!(concat!(env!("OUT_DIR"), "/setup")));
#[cfg(not(embedded_setup))]
const SETUP: Option<&[u8]> = None;

/// Embedded `NACB` unit bundle (launcher, glibc runtime, bundled apps), when built with
/// `NAC_LAUNCHER_BUNDLE`.
#[cfg(embedded_bundle)]
const BUNDLE: Option<&[u8]> = Some(include_bytes!(concat!(env!("OUT_DIR"), "/bundle")));
#[cfg(not(embedded_bundle))]
const BUNDLE: Option<&[u8]> = None;

/// Wall-clock limit for copying `nac-launcher-setup` to `/tmp` on the unit.
const COPY_TIMEOUT: Duration = Duration::from_secs(60);

/// Wall-clock limit for `install` (upload + boot wait + runtime/apps swap + system update + check + rollback).
const INSTALL_TIMEOUT: Duration = Duration::from_secs(240);

/// Wall-clock limit for `uninstall` (boot wait + restore + check + cleanup).
const UNINSTALL_TIMEOUT: Duration = Duration::from_secs(150);

/// Wall-clock limit for `status`.
const STATUS_TIMEOUT: Duration = Duration::from_secs(30);

/// Printed after [`RESTART_AFTER_INSTALL`].
pub const CODING_HINT: &str =
    "If Connect Apps is still missing or grey after that: nac-coding set BZ3=on EHT=on";

/// Printed after an `install` that changed `/etc/windowmanager.conf`, above all the first one. The
/// unit reads that file only when it starts, and its own page behind Connect Apps may still wait
/// for the original browser.
pub const RESTART_AFTER_INSTALL: &str = "Now restart the unit: hold its phone button for \
     10 seconds, then let go. Until then, Connect Apps can be black or grey, and apps can't use the \
     top screen.";

/// Printed after an `uninstall` that changed `/etc/windowmanager.conf`.
pub const RESTART_AFTER_UNINSTALL: &str = "Now restart the unit to finish: hold its phone \
     button for 10 seconds, then let go.";

/// Installs or updates the embedded launcher, runtime, and bundled apps on the unit at `address`.
pub fn install(address: &Address, out: &mut impl Write) -> Result<(), String> {
    let bundle = BUNDLE.ok_or_else(|| {
        "This nac-launcher-install was built without its unit bundle; build it with `make`."
            .to_owned()
    })?;

    let len = bundle.len();
    let (done, _) =
        run_setup(address, &format!("install {len}"), bundle.to_vec(), INSTALL_TIMEOUT, out)?;
    let _ = writeln!(out, "{}", done.message);
    if done.wm_changed {
        let _ = writeln!(out, "{RESTART_AFTER_INSTALL}");
        let _ = writeln!(out, "{CODING_HINT}");
    }
    Ok(())
}

/// Removes the launcher and bundled apps from the unit at `address`, keeping user-installed apps.
pub fn uninstall(address: &Address, out: &mut impl Write) -> Result<(), String> {
    let (done, _) = run_setup(address, "uninstall", Vec::new(), UNINSTALL_TIMEOUT, out)?;
    let _ = writeln!(out, "{}", done.message);
    if done.wm_changed {
        let _ = writeln!(out, "{RESTART_AFTER_UNINSTALL}");
    }
    Ok(())
}

/// Queries what is installed and running on the unit at `address`.
pub fn status(address: &Address, out: &mut impl Write) -> Result<(), String> {
    let (_done, report) = run_setup(address, "status", Vec::new(), STATUS_TIMEOUT, out)?;
    let Some(st) = report.status else {
        return Err("The unit did not return a status summary.".to_owned());
    };
    let _ = write!(out, "{st}");
    Ok(())
}

fn copy_command(path: &str, len: usize) -> String {
    format!(
        "cat >{path} && [ $(wc -c <{path}) -eq {len} ] && chmod 700 {path} || \
         {{ rm -f {path}; exit 1; }}"
    )
}

fn run_setup(
    address: &Address,
    subcommand: &str,
    input: Vec<u8>,
    timeout: Duration,
    out: &mut impl Write,
) -> Result<(DoneLine, SessionReport), String> {
    let setup = SETUP.ok_or_else(|| {
        "This nac-launcher-install was built without its unit program; build it with `make`."
            .to_owned()
    })?;

    let id = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let remote_path = format!("/tmp/nac-launcher-setup-{}-{id:x}", std::process::id());

    let copy_outcome = nac_ssh::run_streaming(
        address,
        &copy_command(&remote_path, setup.len()),
        setup.to_vec(),
        COPY_TIMEOUT,
        |_| {},
    )
    .map_err(|err| format!("Couldn't start ssh [{err}]."))?;

    match copy_outcome {
        RunOutcome::Finished { success: true, .. } => {}
        RunOutcome::Finished { success: false, stderr } => {
            return Err(protocol::with_detail(
                &format!("Couldn't copy setup program to the unit at {address}."),
                &stderr,
            ));
        }
        RunOutcome::TimedOut { stderr } => {
            return Err(protocol::with_detail(
                &format!("Timed out copying setup program to the unit at {address}."),
                &stderr,
            ));
        }
    }

    let cmd = format!("{remote_path} {subcommand}; status=$?; rm -f {remote_path}; exit $status");
    let mut report = SessionReport::default();
    let outcome = nac_ssh::run_streaming(address, &cmd, input, timeout, |raw| {
        let event = protocol::parse_line(raw);
        report.record(&event);
        if let Event::Progress(msg) = event {
            let _ = writeln!(out, "  {msg}");
        }
    })
    .map_err(|err| format!("Couldn't start ssh [{err}]."))?;

    for w in &report.warnings {
        let _ = writeln!(out, "Warning: {w}");
    }

    let done = protocol::evaluate(&outcome, &report)?;
    Ok((done, report))
}
