//! App identity, panic-safe stderr logging, panic hook, and `/run/nac-launcher/<id>.{result,panic}`.

use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

const RUNTIME_DIR: &str = "/run/nac-launcher";

/// Environment variable set by `nac-launcher` in each app's systemd unit file.
pub const APP_ID_ENV: &str = "NAC_APP_ID";

/// Maximum length of a valid app identifier.
pub const MAX_APP_ID_LEN: usize = 64;

/// Writes a diagnostic line to stderr (which systemd sends to the journal), ignoring write errors
/// so a closed stderr can never panic the app.
pub fn log(args: fmt::Arguments<'_>) {
    let _ = writeln!(io::stderr(), "{args}");
}

/// Validates an app identifier (`a-z`, `0-9`, `-`; non-empty, not starting with `-`, at most
/// [`MAX_APP_ID_LEN`] bytes).
pub fn validate_app_id(raw: &str) -> Result<(), &'static str> {
    if raw.is_empty() {
        return Err("app id is empty");
    }
    if raw.len() > MAX_APP_ID_LEN {
        return Err("app id is too long");
    }
    if raw.starts_with('-') {
        return Err("app id must not start with '-'");
    }
    if !raw.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
        return Err("app id must contain only lowercase ASCII letters, digits, and '-'");
    }
    if raw == "launcher" {
        return Err("app id 'launcher' is reserved");
    }
    Ok(())
}

/// Resolves the app's identifier from `NAC_APP_ID` (set by the launcher in the unit file).
///
/// Returns `None` if `NAC_APP_ID` is unset or invalid; never guesses from folder or binary names.
pub(crate) fn detect_app_id() -> Option<String> {
    let env_id = std::env::var(APP_ID_ENV).ok();
    detect_app_id_from(env_id.as_deref())
}

fn detect_app_id_from(env_id: Option<&str>) -> Option<String> {
    env_id.filter(|s| validate_app_id(s).is_ok()).map(str::to_owned)
}

/// Removes any stale `/run/nac-launcher/<id>.result` from a previous run so a killed second run
/// cannot leave an outdated `"Off"` behind.
pub(crate) fn clear_result(app_id: Option<&str>) {
    let Some(id) = app_id else {
        return;
    };
    let _ = fs::remove_file(Path::new(RUNTIME_DIR).join(format!("{id}.result")));
}

/// Writes `/run/nac-launcher/<id>.result` atomically via a temporary file.
pub(crate) fn write_result(app_id: Option<&str>, content: &str) {
    let Some(id) = app_id else {
        return;
    };
    write_runtime_file(id, "result", content);
}

/// Installs a panic hook that writes `/run/nac-launcher/<id>.panic` first, logs to stderr
/// (ignoring errors so a closed stderr never aborts), and exits with code 1.
pub(crate) fn install_panic_hook(app_id: Option<String>) {
    std::panic::set_hook(Box::new(move |info| {
        let text = info.to_string();
        if let Some(id) = &app_id {
            write_runtime_file(id, "panic", &text);
        }
        let _ = writeln!(io::stderr(), "nac-app panic: {text}");
        std::process::exit(1);
    }));
}

fn write_runtime_file(app_id: &str, ext: &str, content: &str) {
    let dir = Path::new(RUNTIME_DIR);
    let _ = fs::create_dir_all(dir);
    let tmp = dir.join(format!("{app_id}.{ext}.tmp"));
    let dst = dir.join(format!("{app_id}.{ext}"));
    if fs::write(&tmp, content.as_bytes()).is_ok() {
        let _ = fs::rename(&tmp, &dst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_app_id_accepts_only_valid_env_var() {
        assert_eq!(detect_app_id_from(Some("van-diesel")).as_deref(), Some("van-diesel"));
        assert_eq!(detect_app_id_from(Some("launcher")), None);
        assert_eq!(detect_app_id_from(Some("../bad")), None);
        assert_eq!(detect_app_id_from(Some("-leading")), None);
        assert_eq!(detect_app_id_from(Some("")), None);
        assert_eq!(detect_app_id_from(None), None);
    }
}
