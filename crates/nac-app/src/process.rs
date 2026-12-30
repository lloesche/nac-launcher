//! App identity, panic-safe stderr logging, panic hook, and `/run/nac-launcher/<id>.{result,panic}`.

use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

const RUNTIME_DIR: &str = "/run/nac-launcher";

/// Writes a diagnostic line to stderr (which systemd sends to the journal), ignoring write errors
/// so a closed stderr can never panic the app.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn log(args: fmt::Arguments<'_>) {
    let _ = writeln!(io::stderr(), "nac-app: {args}");
}

/// Derives the app id from the executable's folder or file stem (`a-z`, `0-9`, `-`).
pub(crate) fn detect_app_id() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    if let Some(parent) = exe.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str())
        && is_valid_app_id(parent)
    {
        return Some(parent.to_owned());
    }
    if let Some(stem) = exe.file_stem().and_then(|s| s.to_str())
        && is_valid_app_id(stem)
    {
        return Some(stem.to_owned());
    }
    None
}

fn is_valid_app_id(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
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
