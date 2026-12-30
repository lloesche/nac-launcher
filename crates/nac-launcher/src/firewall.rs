//! Temporary IPv4 outgoing firewall opening for apps running on the head unit.
//!
//! Stock firmware sets `-P OUTPUT DROP` and `-P INPUT DROP` in the IPv4 `filter` table, allowing
//! outbound connections only to a handful of ports (DNS, DHCP, HTTP, HTTPS, MQTTS). Its `INPUT`
//! chain also accepts new connections on ports 80 and 443 from any interface, relying on
//! `OUTPUT DROP` to keep replies from leaving on Wi-Fi.
//!
//! Once the unit has finished booting, the launcher starts a short one-shot systemd unit
//! (`nac-firewall.service`) that runs `nac-launcher --allow-outgoing`. It reads the current IPv4
//! `filter` table with `iptables-save -t filter` and applies any missing pieces in a single
//! `iptables-restore --noflush` call (without taking the xtables lock, so concurrent rules from
//! the unit's own services are never rejected):
//!
//! 1. Sets the IPv4 `filter` `OUTPUT` policy to `ACCEPT` (existing `REJECT` and `DROP` rules in
//!    `OUTPUT`, including ports 111/2049 and the telematics connection limit, stay ahead of it).
//! 2. Appends `-A INPUT -m state --state ESTABLISHED,RELATED -j ACCEPT` if absent so replies to
//!    outgoing connections can enter.
//! 3. Appends `-A OUTPUT -m conntrack --ctdir REPLY -j DROP` if absent so replies to unsolicited
//!    incoming connections (such as ports 80 and 443 on Wi-Fi) stay blocked while the unit's own
//!    earlier `OUTPUT` rules continue to match first.
//!
//! Nothing is saved to flash and IPv6 (`ip6tables`) is left completely untouched. After a restart
//! without the launcher, the unit's stock rules are back unchanged.

use std::fmt::Write as _;
use std::io;
use std::path::Path;
use std::time::Duration;

use crate::units::write_systemd_unit;

/// Transient systemd unit name written to `/run/systemd/system`.
pub const FIREWALL_UNIT_NAME: &str = "nac-firewall.service";

/// CLI flag passed by [`FIREWALL_UNIT_NAME`] to apply the IPv4 outgoing policy and rules.
pub const ALLOW_OUTGOING_FLAG: &str = "--allow-outgoing";

/// Number of attempts made inside `--allow-outgoing` to ride out a brief kernel table-replace race.
const MAX_ATTEMPTS: u32 = 3;

/// Delay between retry attempts inside `--allow-outgoing` (bounded well inside `TimeoutStartSec`).
const RETRY_DELAY: Duration = Duration::from_secs(1);

#[cfg(unix)]
const IPTABLES_SAVE_BIN: &str = "/usr/sbin/iptables-save";

#[cfg(unix)]
const IPTABLES_RESTORE_BIN: &str = "/usr/sbin/iptables-restore";

const INPUT_REPLY_ACCEPT_RULE: &str = "-A INPUT -m state --state ESTABLISHED,RELATED -j ACCEPT";
const INPUT_REPLY_ACCEPT_CANONICAL: &str =
    "-A INPUT -m state --state RELATED,ESTABLISHED -j ACCEPT";
const OUTPUT_REPLY_DROP_RULE: &str = "-A OUTPUT -m conntrack --ctdir REPLY -j DROP";

/// Renders the transient systemd unit file that invokes `<launcher_bin> --allow-outgoing`.
///
/// Running through systemd keeps the launcher's main loop completely non-blocking and enforces a
/// strict `TimeoutStartSec=10` bound.
pub fn render_firewall_unit(launcher_bin: &str) -> String {
    let mut out = String::with_capacity(320);
    let _ = writeln!(out, "[Unit]");
    let _ = writeln!(out, "ConditionPathExists=!/run/prohibit_service_start");
    let _ = writeln!(out, "After=iptables.service");
    let _ = writeln!(out);
    let _ = writeln!(out, "[Service]");
    let _ = writeln!(out, "Type=oneshot");
    let _ = writeln!(out, "ExecStart={launcher_bin} {ALLOW_OUTGOING_FLAG}");
    let _ = writeln!(out, "LimitCORE=1");
    let _ = writeln!(out, "TimeoutStartSec=10");
    let _ = writeln!(out, "TimeoutStopSec=3");
    let _ = writeln!(out, "CPUAffinity=3");
    let _ = writeln!(out, "ControlGroup=cpu:/nac-apps");
    let _ = writeln!(out, "ControlGroupAttribute=cpu.shares 64");
    let _ = writeln!(out, "OOMScoreAdjust=900");
    out
}

/// Writes [`FIREWALL_UNIT_NAME`] into `systemd_dir` atomically, skipping the write when the file
/// on disk is already byte-identical. Returns `true` if the file was created or updated.
pub fn write_firewall_unit_file(systemd_dir: &Path, launcher_bin: &str) -> io::Result<bool> {
    write_systemd_unit(systemd_dir, FIREWALL_UNIT_NAME, &render_firewall_unit(launcher_bin))
}

/// Builds the atomic `iptables-restore --noflush` script for any missing outgoing/reply rules
/// based on the current `iptables-save -t filter` output, or returns `None` if already applied.
pub fn build_restore_script(current_filter_save: &str) -> Option<String> {
    let mut has_output_accept = false;
    let mut has_input_reply = false;
    let mut has_output_reply_drop = false;

    for raw in current_filter_save.lines() {
        let line = raw.trim();
        if line == ":OUTPUT ACCEPT" || line.starts_with(":OUTPUT ACCEPT ") {
            has_output_accept = true;
        } else if line == INPUT_REPLY_ACCEPT_CANONICAL || line == INPUT_REPLY_ACCEPT_RULE {
            has_input_reply = true;
        } else if line == OUTPUT_REPLY_DROP_RULE {
            has_output_reply_drop = true;
        }
    }

    if has_output_accept && has_input_reply && has_output_reply_drop {
        return None;
    }

    let mut script = String::with_capacity(160);
    let _ = writeln!(script, "*filter");
    if !has_output_accept {
        let _ = writeln!(script, ":OUTPUT ACCEPT [0:0]");
    }
    if !has_input_reply {
        let _ = writeln!(script, "{INPUT_REPLY_ACCEPT_RULE}");
    }
    if !has_output_reply_drop {
        let _ = writeln!(script, "{OUTPUT_REPLY_DROP_RULE}");
    }
    let _ = writeln!(script, "COMMIT");
    Some(script)
}

/// Applies the IPv4 outgoing firewall change through caller-provided `save`, `restore`, and
/// `sleep` functions, retrying up to [`MAX_ATTEMPTS`] times on transient failures.
pub fn allow_outgoing_with<S, R, W>(mut save: S, mut restore: R, mut sleep: W) -> Result<(), String>
where
    S: FnMut() -> io::Result<String>,
    R: FnMut(&str) -> io::Result<bool>,
    W: FnMut(Duration),
{
    let mut last_err = String::new();
    for attempt in 1..=MAX_ATTEMPTS {
        let current = match save() {
            Ok(text) => text,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(format!("iptables-save not found: {err}"));
            }
            Err(err) => {
                last_err = format!("iptables-save -t filter failed: {err}");
                if attempt < MAX_ATTEMPTS {
                    sleep(RETRY_DELAY);
                }
                continue;
            }
        };

        let Some(script) = build_restore_script(&current) else {
            return Ok(());
        };

        match restore(&script) {
            Ok(true) => return Ok(()),
            Ok(false) => {
                last_err = "iptables-restore --noflush exited with non-zero status".to_owned();
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(format!("iptables-restore not found: {err}"));
            }
            Err(err) => {
                last_err = format!("failed to run iptables-restore --noflush: {err}");
            }
        }

        if attempt < MAX_ATTEMPTS {
            sleep(RETRY_DELAY);
        }
    }

    Err(last_err)
}

/// Applies the IPv4 outgoing firewall change on the head unit using `iptables-save` and
/// `iptables-restore --noflush` (no xtables lock held).
#[cfg(unix)]
pub fn allow_outgoing() -> Result<(), String> {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    allow_outgoing_with(
        || {
            let output = Command::new(IPTABLES_SAVE_BIN)
                .args(["-t", "filter"])
                .stdin(Stdio::null())
                .output()?;
            if !output.status.success() {
                return Err(io::Error::other(format!(
                    "iptables-save exited with status {}",
                    output.status
                )));
            }
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        },
        |script| {
            let mut child = Command::new(IPTABLES_RESTORE_BIN)
                .arg("--noflush")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()?;
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(script.as_bytes())?;
            }
            child.wait().map(|s| s.success())
        },
        std::thread::sleep,
    )
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::units::DEFAULT_LAUNCHER_BIN;

    const STOCK_FILTER_SAVE: &str = "\
*filter
:INPUT DROP [0:0]
:FORWARD DROP [0:0]
:OUTPUT DROP [0:0]
-A INPUT -i lo -j ACCEPT
-A OUTPUT -o lo -j ACCEPT
COMMIT
";

    const APPLIED_FILTER_SAVE: &str = "\
*filter
:INPUT DROP [0:0]
:FORWARD DROP [0:0]
:OUTPUT ACCEPT [12:1024]
-A INPUT -i lo -j ACCEPT
-A INPUT -m state --state RELATED,ESTABLISHED -j ACCEPT
-A OUTPUT -o lo -j ACCEPT
-A OUTPUT -m conntrack --ctdir REPLY -j DROP
COMMIT
";

    #[test]
    fn firewall_unit_matches_bounded_oneshot_spec() {
        let unit = render_firewall_unit(DEFAULT_LAUNCHER_BIN);
        assert!(unit.contains("ConditionPathExists=!/run/prohibit_service_start"));
        assert!(unit.contains("After=iptables.service"));
        assert!(unit.contains("Type=oneshot"));
        assert!(unit.contains("ExecStart=/mnt/mmc_ovip_rw/launcher/nac-launcher --allow-outgoing"));
        assert!(unit.contains("TimeoutStartSec=10"));
        assert!(unit.contains("LimitCORE=1"));
        assert!(unit.contains("ControlGroup=cpu:/nac-apps"));
    }

    #[test]
    fn write_firewall_unit_file_skips_rewriting_identical_content() {
        let dir = std::env::temp_dir().join(format!("nac_fw_unit_idem_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        assert!(write_firewall_unit_file(&dir, DEFAULT_LAUNCHER_BIN).unwrap());
        let path = dir.join(FIREWALL_UNIT_NAME);
        let m1 = fs::metadata(&path).unwrap().modified().unwrap();
        assert!(!write_firewall_unit_file(&dir, DEFAULT_LAUNCHER_BIN).unwrap());
        let m2 = fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(m1, m2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn allow_outgoing_applies_policy_and_both_rules_in_one_restore() {
        let mut restored = Vec::new();
        let mut sleeps = 0;
        let res = allow_outgoing_with(
            || Ok(STOCK_FILTER_SAVE.to_owned()),
            |script| {
                restored.push(script.to_owned());
                Ok(true)
            },
            |_| sleeps += 1,
        );
        assert!(res.is_ok());
        assert_eq!(sleeps, 0);
        assert_eq!(
            restored,
            vec![
                "*filter\n\
                 :OUTPUT ACCEPT [0:0]\n\
                 -A INPUT -m state --state ESTABLISHED,RELATED -j ACCEPT\n\
                 -A OUTPUT -m conntrack --ctdir REPLY -j DROP\n\
                 COMMIT\n"
            ]
        );
    }

    #[test]
    fn allow_outgoing_is_a_noop_when_all_rules_are_already_present() {
        let mut restore_calls = 0;
        let res = allow_outgoing_with(
            || Ok(APPLIED_FILTER_SAVE.to_owned()),
            |_| {
                restore_calls += 1;
                Ok(true)
            },
            |_| {},
        );
        assert!(res.is_ok());
        assert_eq!(restore_calls, 0);
    }

    #[test]
    fn allow_outgoing_only_adds_missing_rule_on_partial_state() {
        let partial = "\
*filter
:INPUT DROP [0:0]
:OUTPUT ACCEPT [0:0]
-A INPUT -m state --state RELATED,ESTABLISHED -j ACCEPT
COMMIT
";
        assert_eq!(
            build_restore_script(partial).as_deref(),
            Some("*filter\n-A OUTPUT -m conntrack --ctdir REPLY -j DROP\nCOMMIT\n")
        );
    }

    #[test]
    fn allow_outgoing_stops_on_missing_iptables_binary() {
        let mut save_calls = 0;
        let mut restore_calls = 0;
        let mut sleeps = 0;
        let res = allow_outgoing_with(
            || {
                save_calls += 1;
                Err(io::Error::new(io::ErrorKind::NotFound, "iptables-save not found"))
            },
            |_| {
                restore_calls += 1;
                Ok(true)
            },
            |_| sleeps += 1,
        );
        assert!(res.is_err());
        assert_eq!(save_calls, 1);
        assert_eq!(restore_calls, 0);
        assert_eq!(sleeps, 0);
    }

    #[test]
    fn allow_outgoing_retries_three_times_one_second_apart_on_restore_race() {
        let mut restore_calls = 0;
        let mut sleeps = Vec::new();
        let res = allow_outgoing_with(
            || Ok(STOCK_FILTER_SAVE.to_owned()),
            |_| {
                restore_calls += 1;
                Ok(restore_calls == 3)
            },
            |d| sleeps.push(d),
        );
        assert!(res.is_ok());
        assert_eq!(restore_calls, 3);
        assert_eq!(sleeps, vec![RETRY_DELAY, RETRY_DELAY]);
    }

    #[test]
    fn allow_outgoing_fails_after_three_failed_restore_attempts() {
        let mut restore_calls = 0;
        let mut sleeps = Vec::new();
        let res = allow_outgoing_with(
            || Ok(STOCK_FILTER_SAVE.to_owned()),
            |_| {
                restore_calls += 1;
                Ok(false)
            },
            |d| sleeps.push(d),
        );
        assert!(res.is_err());
        assert_eq!(restore_calls, 3);
        assert_eq!(sleeps, vec![RETRY_DELAY, RETRY_DELAY]);
    }
}
