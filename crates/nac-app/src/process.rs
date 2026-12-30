//! App identity, panic-safe stderr logging, panic hook, and `/run/nac-launcher/<id>.{result,panic}`.

use std::cell::Cell;
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::panic::{UnwindSafe, catch_unwind};
use std::path::Path;

const RUNTIME_DIR: &str = "/run/nac-launcher";

/// Environment variable set by `nac-launcher` in each app's systemd unit file.
pub const APP_ID_ENV: &str = "NAC_APP_ID";

/// Maximum length of a valid app identifier.
pub const MAX_APP_ID_LEN: usize = 64;

thread_local! {
    /// This thread is inside [`catch_panic`], so a panic ends only the closure.
    static CATCHING: Cell<bool> = const { Cell::new(false) };
}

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

/// Runs `run` and returns `None` if it panics, which is only logged. Anywhere else, a panic ends the
/// app.
///
/// For code of others that may trip over broken data. Threads that `run` starts aren't covered.
pub fn catch_panic<T>(run: impl FnOnce() -> T + UnwindSafe) -> Option<T> {
    let before = CATCHING.replace(true);
    let result = catch_unwind(run).ok();
    CATCHING.set(before);
    result
}

/// Installs a panic hook that writes `/run/nac-launcher/<id>.panic` first, logs to stderr
/// (ignoring errors so a closed stderr never aborts), and exits with code 1. Inside
/// [`catch_panic`] it only logs.
pub(crate) fn install_panic_hook(app_id: Option<String>) {
    std::panic::set_hook(Box::new(move |info| {
        let text = info.to_string();
        if CATCHING.get() {
            log(format_args!("nac-app: caught a panic: {text}"));
            return;
        }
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

    /// The hook holds for a whole process and ends it, so the test runs itself in a second one.
    #[test]
    fn a_panic_ends_the_process_unless_it_is_caught() {
        const INNER: &str = "NAC_APP_TEST_PANIC_HOOK";
        if std::env::var_os(INNER).is_some() {
            install_panic_hook(None);
            assert_eq!(catch_panic(|| 7), Some(7));
            let caught = catch_panic(|| {
                assert_eq!(catch_panic(|| panic!("the inner one")), None::<()>);
                panic!("the outer one");
            });
            assert_eq!(caught, None::<()>);
            log(format_args!("still running"));
            panic!("the last one");
        }

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "process::tests::a_panic_ends_the_process_unless_it_is_caught"])
            .arg("--nocapture")
            .env(INNER, "1")
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&output.stderr);
        for line in ["the inner one", "the outer one", "still running", "the last one"] {
            assert!(log.contains(line), "no {line:?} in: {log}");
        }
        assert_eq!(output.status.code(), Some(1), "{log}");
    }
}
