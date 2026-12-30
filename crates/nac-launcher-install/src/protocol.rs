//! Typed line protocol between `nac-launcher-setup` on the unit and `nac-launcher-install`.

use std::fmt;

use nac_ssh::RunOutcome;

/// One typed line emitted by `nac-launcher-setup`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event<'a> {
    Progress(&'a str),
    Detached,
    Warn(&'a str),
    Status(UnitStatus),
    Done(DoneLine),
    Other(&'a str),
}

/// Final typed result line from `nac-launcher-setup`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoneLine {
    pub ok: bool,
    pub wm_changed: bool,
    pub message: String,
}

/// Parsed `STATUS` summary from `nac-launcher-setup status`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnitStatus {
    pub state: String,
    pub running: String,
    pub wm: String,
    pub still_writable: bool,
    pub detail: String,
}

impl fmt::Display for UnitStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.state == "busy" {
            return writeln!(f, "An install is still running on the unit; ask again in a minute.");
        }
        let headline = match (self.state.as_str(), self.running.as_str()) {
            ("installed", "yes") => "The launcher is installed and running.",
            ("installed", "no") => "The launcher is installed, but not running.",
            ("installed", _) => {
                "The launcher is installed, but it could not be checked whether it is running."
            }
            ("original", "yes") => "The original browser is installed and running.",
            ("original", "no") => "The original browser is installed, but not running.",
            ("original", _) => {
                "The original browser is installed, but it could not be checked whether it is \
                 running."
            }
            ("incomplete", _) => "The installation is incomplete; run install or uninstall.",
            ("inactive", _) => "Launcher files are on storage, but the original browser is active.",
            _ => "Could not determine installation state.",
        };
        if self.detail.is_empty() {
            writeln!(f, "{headline}")?;
        } else {
            writeln!(f, "{headline} [{}]", self.detail)?;
        }
        match self.wm.as_str() {
            "swapped" => writeln!(f, "Top screen: ready for launcher apps.")?,
            "stock" => writeln!(f, "Top screen: original navigation priority.")?,
            "unexpected" => {
                writeln!(f, "Warning: /etc/windowmanager.conf has an unexpected format.")?;
            }
            _ => {}
        }
        if self.still_writable {
            writeln!(
                f,
                "Warning: the system partition is still writable. Switch the ignition off, lock \
                 the car and wait until the screens have been dark for some minutes."
            )?;
        }
        Ok(())
    }
}

/// Parses one stdout line from `nac-launcher-setup`.
pub fn parse_line(line: &str) -> Event<'_> {
    let line = line.trim_end_matches('\r');
    if let Some(msg) = line.strip_prefix("PROGRESS ") {
        Event::Progress(msg)
    } else if line == "DETACHED" {
        Event::Detached
    } else if let Some(msg) = line.strip_prefix("WARN ") {
        Event::Warn(msg)
    } else if let Some(rest) = line.strip_prefix("STATUS ") {
        parse_status(rest).map_or(Event::Other(line), Event::Status)
    } else if let Some(rest) = line.strip_prefix("DONE ") {
        parse_done(rest).map_or(Event::Other(line), Event::Done)
    } else {
        Event::Other(line)
    }
}

fn parse_done(rest: &str) -> Option<DoneLine> {
    let (kind, rest) = rest.split_once(' ')?;
    let ok = match kind {
        "ok" => true,
        "fail" => false,
        _ => return None,
    };
    let (wm_tok, message) = rest.split_once(' ')?;
    let wm_changed = match wm_tok.strip_prefix("wm=")? {
        "1" => true,
        "0" => false,
        _ => return None,
    };
    Some(DoneLine { ok, wm_changed, message: message.to_owned() })
}

fn parse_status(rest: &str) -> Option<UnitStatus> {
    let (head, detail) = match rest.split_once(" detail=") {
        Some((h, d)) => (h, d.to_owned()),
        None => (rest, String::new()),
    };
    let mut st = UnitStatus { detail, ..UnitStatus::default() };
    for token in head.split_whitespace() {
        let (k, v) = token.split_once('=')?;
        match k {
            "state" => st.state = v.to_owned(),
            "running" => st.running = v.to_owned(),
            "wm" => st.wm = v.to_owned(),
            "writable" => st.still_writable = v == "yes",
            _ => {}
        }
    }
    if st.state.is_empty() { None } else { Some(st) }
}

/// Collected state from streaming `nac-launcher-setup` output.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionReport {
    pub detached: bool,
    pub warnings: Vec<String>,
    pub status: Option<UnitStatus>,
    pub done: Option<DoneLine>,
}

impl SessionReport {
    pub fn record(&mut self, event: &Event<'_>) {
        match event {
            Event::Detached => self.detached = true,
            Event::Warn(msg) => self.warnings.push((*msg).to_owned()),
            Event::Status(st) => self.status = Some(st.clone()),
            Event::Done(done) => self.done = Some(done.clone()),
            Event::Progress(_) | Event::Other(_) => {}
        }
    }
}

/// Combines the SSH transport [`RunOutcome`] with the parsed [`SessionReport`].
///
/// A missing `DONE` line is never treated as success.
pub fn evaluate(outcome: &RunOutcome, report: &SessionReport) -> Result<DoneLine, String> {
    if let Some(done) = &report.done {
        return if done.ok { Ok(done.clone()) } else { Err(done.message.clone()) };
    }
    match outcome {
        RunOutcome::TimedOut { stderr } => {
            if report.detached {
                Err(with_detail(
                    "Timed out waiting for the unit; it is finishing on its own — run \"status\" \
                     to check the result.",
                    stderr,
                ))
            } else {
                Err(with_detail("Timed out waiting for the unit.", stderr))
            }
        }
        RunOutcome::Finished { success, stderr } => {
            if report.detached || *success {
                Err(with_detail(
                    "The connection ended before the unit reported its final result; run \
                     \"status\" to check.",
                    stderr,
                ))
            } else {
                Err(with_detail("The connection failed before the operation completed.", stderr))
            }
        }
    }
}

pub(crate) fn with_detail(plain: &str, detail: &str) -> String {
    if detail.is_empty() { plain.to_owned() } else { format!("{plain} [{detail}]") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_typed_protocol_lines() {
        assert_eq!(parse_line("PROGRESS Starting."), Event::Progress("Starting."));
        assert_eq!(parse_line("DETACHED"), Event::Detached);
        assert_eq!(parse_line("WARN careful"), Event::Warn("careful"));
        assert_eq!(
            parse_line("DONE ok wm=1 The launcher is installed and running."),
            Event::Done(DoneLine {
                ok: true,
                wm_changed: true,
                message: "The launcher is installed and running.".to_owned(),
            })
        );
        let Event::Status(st) = parse_line(
            "STATUS state=installed running=yes wm=swapped writable=no detail=fw=21.08.90.52",
        ) else {
            panic!("expected status");
        };
        assert_eq!(st.state, "installed");
        assert_eq!(st.running, "yes");
        assert_eq!(st.wm, "swapped");
        assert!(!st.still_writable);
        assert!(st.to_string().contains("The launcher is installed and running."));

        let Event::Status(unknown) = parse_line(
            "STATUS state=installed running=unknown wm=swapped writable=no detail=service=unknown",
        ) else {
            panic!("expected unknown status");
        };
        assert!(unknown.to_string().contains("could not be checked whether it is running"));
    }

    #[test]
    fn missing_done_line_is_never_success() {
        let report = SessionReport::default();
        let outcome = RunOutcome::Finished { success: true, stderr: String::new() };
        let err = evaluate(&outcome, &report).unwrap_err();
        assert!(err.contains("status"), "{err}");
    }

    #[test]
    fn connection_drop_after_detach_points_to_status() {
        let mut report = SessionReport::default();
        report.record(&Event::Detached);
        let outcome =
            RunOutcome::Finished { success: false, stderr: "Connection closed".to_owned() };
        let err = evaluate(&outcome, &report).unwrap_err();
        assert!(err.contains("status"), "{err}");
        assert!(err.contains("[Connection closed]"), "{err}");
    }
}
