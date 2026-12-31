//! On-unit app updates and offline revert: signed manifest verification, `NACB` package
//! unpacking, RAM-only worker status/lock files, systemd template unit generation, and the
//! isolated worker.
//!
//! All network and installation work runs outside the launcher's main loop in a dedicated
//! transient systemd template unit (`nac-update@.service`) invoking `nac-launcher --update %i`.
//! That unit is written once at startup (requiring zero `daemon-reload` calls when triggered),
//! survives ignition-off, and reports progress atomically through
//! `/run/nac-launcher/update-status.toml`.

pub mod installer;
pub mod manifest;
pub mod status;
pub mod worker;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io;
use std::path::Path;
use std::time::Duration;

use nac_apps::{AppId, AppVersion};

use crate::units::write_systemd_unit;
use crate::update::manifest::UpdateManifest;
use crate::update::status::{UpdateOp, UpdatePhase, UpdateStatus};
use crate::view::UpdateViewInput;

/// Systemd template unit written once to `/run/systemd/system/nac-update@.service`.
pub const UPDATE_TEMPLATE_UNIT: &str = "nac-update@.service";

/// Monotonic grace window after dispatching `StartUpdate` during which an `active == false` poll
/// with no status file yet will not clear `busy` before the worker acquires `update.lock`.
const START_GRACE_WINDOW: Duration = Duration::from_secs(5);

/// Compiled-in 32-byte Ed25519 public key used to verify `update.toml` from tagged releases.
///
/// Generated and committed by the project owner (see `docs/update-signing.md`). An all-zero key
/// means no release key is configured yet, and signature verification fails closed.
pub const RELEASE_PUBLIC_KEY: [u8; 32] = [0u8; 32];

/// Returns `true` when `key` has been populated with a non-zero release key.
pub const fn is_release_key_configured(key: &[u8; 32]) -> bool {
    let mut i = 0;
    let mut acc = 0u8;
    while i < 32 {
        acc |= key[i];
        i += 1;
    }
    acc != 0
}

/// Returns the systemd instance unit name for `op` (e.g. `nac-update@check.service`,
/// `nac-update@app-van-diesel.service`).
pub fn update_unit_instance(op: &UpdateOp) -> String {
    match op {
        UpdateOp::Check => "nac-update@check.service".to_owned(),
        UpdateOp::Launcher => "nac-update@launcher.service".to_owned(),
        UpdateOp::App(id) => format!("nac-update@app-{id}.service"),
        UpdateOp::Revert(id) => format!("nac-update@revert-{id}.service"),
    }
}

/// Renders `/run/systemd/system/nac-update@.service` (written once at startup).
///
/// Uses `KillMode=process` so a launcher restart or ignition-off stop never kills a detached
/// `nac-launcher-setup install-launcher` child mid-update or mid-rollback, and `TimeoutStopSec=15`
/// so the worker never holds up unit sleep.
pub fn render_update_template_unit(launcher_bin: &str) -> String {
    let mut out = String::with_capacity(512);
    let _ = writeln!(out, "[Unit]");
    let _ = writeln!(out, "ConditionPathExists=!/run/prohibit_service_start");
    let _ = writeln!(out);
    let _ = writeln!(out, "[Service]");
    let _ = writeln!(out, "Type=simple");
    let _ = writeln!(out, "ExecStart={launcher_bin} --update %i");
    let _ = writeln!(out, "KillMode=process");
    let _ = writeln!(out, "LimitCORE=1");
    let _ = writeln!(out, "TimeoutAbortSec=2");
    let _ = writeln!(out, "TimeoutStopSec=15");
    let _ = writeln!(out, "CPUAffinity=3");
    let _ = writeln!(out, "ControlGroup=cpu:/nac-apps");
    let _ = writeln!(out, "ControlGroupAttribute=cpu.shares 64");
    let _ = writeln!(out, "OOMScoreAdjust=500");
    out
}

/// Atomically writes `/run/systemd/system/nac-update@.service`, skipping the write when unchanged.
pub fn write_update_template_unit(systemd_dir: &Path, launcher_bin: &str) -> io::Result<()> {
    let content = render_update_template_unit(launcher_bin);
    write_systemd_unit(systemd_dir, UPDATE_TEMPLATE_UNIT, &content).map(|_| ())
}

/// Cohesive update-tracking state owned by [`crate::launcher::Launcher`].
///
/// No sequence numbers are used: the launcher deletes `update-status.toml` before starting each
/// job, and every `busy -> not busy` transition reloads both manifest and apps. If the lock is
/// free while the status file is missing or non-terminal, the job was interrupted.
#[derive(Clone, Debug)]
pub struct UpdateState {
    pub launcher_version: AppVersion,
    pub backups: BTreeMap<AppId, AppVersion>,
    pub bundled_ids: BTreeSet<AppId>,
    pub manifest: Option<UpdateManifest>,
    status: Option<UpdateStatus>,
    busy: bool,
    starting_until: Option<Duration>,
}

impl Default for UpdateState {
    fn default() -> Self {
        let launcher_version =
            AppVersion::parse(env!("CARGO_PKG_VERSION").split('+').next().unwrap_or("0.1.0"))
                .unwrap_or(AppVersion { major: 0, minor: 1, patch: 0, dev: None });
        Self {
            launcher_version,
            backups: BTreeMap::new(),
            bundled_ids: BTreeSet::new(),
            manifest: None,
            status: None,
            busy: false,
            starting_until: None,
        }
    }
}

impl UpdateState {
    pub const fn is_busy(&self) -> bool {
        self.busy
    }

    /// Returns `true` only while an app folder is actively being exchanged (installing or
    /// reverting), never while checking for updates, downloading, or updating the launcher itself.
    pub fn is_exchanging(&self) -> bool {
        self.busy
            && self.status.as_ref().is_some_and(|s| {
                !matches!(s.op, UpdateOp::Launcher)
                    && matches!(s.phase, UpdatePhase::Installing | UpdatePhase::Reverting)
            })
    }

    /// Marks an operation as starting, returning `false` if another operation is already active.
    pub fn begin(
        &mut self,
        op: UpdateOp,
        initial_phase: UpdatePhase,
        percent: Option<u8>,
        now: Duration,
    ) -> bool {
        if self.busy {
            return false;
        }
        self.busy = true;
        self.starting_until = Some(now + START_GRACE_WINDOW);
        self.status =
            Some(UpdateStatus { op, phase: initial_phase, percent, message: String::new() });
        true
    }

    /// Handles a D-Bus failure starting `nac-update@*.service`.
    pub fn start_failed(&mut self) {
        self.busy = false;
        self.starting_until = None;
        let op = self.status.as_ref().map_or(UpdateOp::Check, |s| s.op.clone());
        self.status = Some(UpdateStatus {
            op,
            phase: UpdatePhase::Error,
            percent: None,
            message: "Could not start update service.".to_owned(),
        });
    }

    /// Applies a fresh worker poll. Returns `true` whenever a job ends (either transitioning from
    /// busy to not busy, or observing a new terminal/interrupted status that differs from the last
    /// known status), signalling the caller to reload both the cached manifest and `apps/`.
    pub fn apply_poll(
        &mut self,
        active: bool,
        status: Option<UpdateStatus>,
        now: Duration,
    ) -> bool {
        let was_busy = self.busy;
        let is_terminal = status.as_ref().is_some_and(|s| s.phase.is_terminal());

        if !active
            && !is_terminal
            && let Some(deadline) = self.starting_until
            && now < deadline
        {
            return false;
        }

        self.starting_until = None;
        self.busy = active;

        if active {
            if let Some(st) = status {
                self.status = Some(st);
            }
            return false;
        }

        // Lock is free: any terminal status that differs from what we already know (or any
        // transition out of busy, including a worker killed before writing a final status) counts
        // as a completed job so the caller reloads manifest and apps.
        match status {
            Some(st) if st.phase.is_terminal() => {
                let changed = self.status.as_ref() != Some(&st);
                self.status = Some(st);
                was_busy || changed
            }
            Some(st) => {
                let interrupted = UpdateStatus {
                    op: st.op,
                    phase: UpdatePhase::Error,
                    percent: None,
                    message: "Update was interrupted.".to_owned(),
                };
                let changed = self.status.as_ref() != Some(&interrupted);
                self.status = Some(interrupted);
                was_busy || changed
            }
            None if was_busy => {
                let op = self.status.as_ref().map_or(UpdateOp::Check, |s| s.op.clone());
                self.status = Some(UpdateStatus {
                    op,
                    phase: UpdatePhase::Error,
                    percent: None,
                    message: "Update was interrupted.".to_owned(),
                });
                true
            }
            None => false,
        }
    }

    /// Borrows a read-only projection for [`crate::view::build_page`].
    pub fn view_input(&self) -> UpdateViewInput<'_> {
        UpdateViewInput {
            launcher_version: self.launcher_version,
            backups: &self.backups,
            bundled_ids: &self.bundled_ids,
            manifest: self.manifest.as_ref(),
            status: self.status.as_ref(),
            busy: self.busy,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_public_key_counts_as_unconfigured() {
        assert!(!is_release_key_configured(&[0u8; 32]));
        let mut key = [0u8; 32];
        key[31] = 1;
        assert!(is_release_key_configured(&key));
    }

    #[test]
    fn update_template_unit_isolates_worker_with_safe_limits() {
        let id = AppId::parse("van-diesel").unwrap();
        assert_eq!(update_unit_instance(&UpdateOp::Check), "nac-update@check.service");
        assert_eq!(update_unit_instance(&UpdateOp::App(id)), "nac-update@app-van-diesel.service");
        let unit = render_update_template_unit("/mnt/mmc_ovip_rw/launcher/nac-launcher");
        assert!(unit.contains("ConditionPathExists=!/run/prohibit_service_start"));
        assert!(unit.contains("Type=simple"));
        assert!(unit.contains("ExecStart=/mnt/mmc_ovip_rw/launcher/nac-launcher --update %i"));
        assert!(unit.contains("KillMode=process"));
        assert!(unit.contains("TimeoutStopSec=15"));
        assert!(unit.contains("CPUAffinity=3"));
        assert!(unit.contains("ControlGroup=cpu:/nac-apps"));
        assert!(unit.contains("LimitCORE=1"));
        assert!(!unit.contains("PartOf="));
        assert_eq!(update_unit_instance(&UpdateOp::Launcher), "nac-update@launcher.service");
    }

    #[test]
    fn failed_start_then_good_job_still_reloads_manifest_and_apps() {
        let mut st = UpdateState::default();
        assert!(st.begin(UpdateOp::Check, UpdatePhase::Checking, None, Duration::from_secs(10)));
        st.start_failed();
        assert!(!st.is_busy());
        assert_eq!(st.view_input().status.unwrap().message, "Could not start update service.");

        // Next good job completes -> apply_poll MUST return true so manifest & apps reload.
        assert!(st.begin(UpdateOp::Check, UpdatePhase::Checking, None, Duration::from_secs(20)));
        assert!(!st.apply_poll(
            true,
            Some(UpdateStatus {
                op: UpdateOp::Check,
                phase: UpdatePhase::Checking,
                percent: None,
                message: String::new(),
            }),
            Duration::from_secs(21),
        ));
        assert!(st.apply_poll(
            false,
            Some(UpdateStatus {
                op: UpdateOp::Check,
                phase: UpdatePhase::Done,
                percent: None,
                message: String::new(),
            }),
            Duration::from_secs(22),
        ));
        assert!(!st.is_busy());
    }

    #[test]
    fn worker_killed_without_done_shows_interrupted_and_reloads() {
        let mut st = UpdateState::default();
        let id = AppId::parse("van-diesel").unwrap();
        assert!(st.begin(
            UpdateOp::App(id.clone()),
            UpdatePhase::Downloading,
            Some(0),
            Duration::from_secs(10),
        ));
        // Worker acquires lock and writes non-terminal Downloading 40%.
        assert!(!st.apply_poll(
            true,
            Some(UpdateStatus {
                op: UpdateOp::App(id.clone()),
                phase: UpdatePhase::Downloading,
                percent: Some(40),
                message: String::new(),
            }),
            Duration::from_secs(11),
        ));
        // Worker is killed: lock is now free, status file still says Downloading.
        assert!(st.apply_poll(
            false,
            Some(UpdateStatus {
                op: UpdateOp::App(id),
                phase: UpdatePhase::Downloading,
                percent: Some(40),
                message: String::new(),
            }),
            Duration::from_secs(12),
        ));
        assert!(!st.is_busy());
        let final_st = st.view_input().status.unwrap();
        assert_eq!(final_st.phase, UpdatePhase::Error);
        assert_eq!(final_st.message, "Update was interrupted.");
    }

    #[test]
    fn terminal_status_differing_from_known_counts_as_end_once() {
        let mut st = UpdateState::default();
        let done = UpdateStatus {
            op: UpdateOp::Check,
            phase: UpdatePhase::Done,
            percent: None,
            message: String::new(),
        };
        // Even if the worker finished before `active == true` was ever observed (e.g. on the
        // first poll after launcher startup), a new terminal status counts as an end.
        assert!(st.apply_poll(false, Some(done.clone()), Duration::from_secs(10)));
        // Polling the same terminal status again does not trigger repeated reloads.
        assert!(!st.apply_poll(false, Some(done), Duration::from_secs(11)));
    }

    #[test]
    fn launcher_update_installing_does_not_block_app_starts() {
        let mut st = UpdateState::default();
        assert!(st.begin(
            UpdateOp::Launcher,
            UpdatePhase::Installing,
            None,
            Duration::from_secs(1)
        ));
        assert!(st.is_busy());
        assert!(
            !st.is_exchanging(),
            "launcher self-update must not block app starts during its 45 s watch"
        );

        let mut app_st = UpdateState::default();
        assert!(app_st.begin(
            UpdateOp::App(AppId::parse("van-diesel").unwrap()),
            UpdatePhase::Installing,
            None,
            Duration::from_secs(1),
        ));
        assert!(app_st.is_exchanging());
    }
}
