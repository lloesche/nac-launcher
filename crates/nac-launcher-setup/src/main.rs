//! `nac-launcher-setup`: runs on a NAC head unit for `nac-launcher-install`.

use std::process::ExitCode;

#[cfg(target_os = "linux")]
fn main() -> ExitCode {
    use std::env;
    use std::io;
    use std::os::unix::io::AsRawFd;
    use std::time::Duration;

    use nac_launcher_setup::linux::{
        RealUnit, TimedFdReader, UnitLock, ignore_sighup, unlink_self_if_temp,
    };
    use nac_launcher_setup::{
        Paths, collect_status, run_install, run_install_launcher, run_uninstall,
    };

    unlink_self_if_temp();

    let paths = Paths::default();
    let args: Vec<String> = env::args().skip(1).collect();

    match args.as_slice() {
        [cmd] if cmd == "status" => {
            let lock = match UnitLock::try_shared(&paths.lock_file()) {
                Ok(Some(lock)) => lock,
                Ok(None) => {
                    emit_line("STATUS state=busy running=unknown wm=unknown writable=no detail=");
                    emit_line(
                        "DONE ok wm=0 An install is still running on the unit; ask again in a \
                         minute.",
                    );
                    return ExitCode::SUCCESS;
                }
                Err(err) => {
                    emit_line(&format!(
                        "DONE fail wm=0 Could not check lock [{}].",
                        sanitize(&err.to_string())
                    ));
                    return ExitCode::FAILURE;
                }
            };
            let unit = RealUnit::new(paths.clone());
            let st = collect_status(&paths, &unit);
            drop(lock);
            emit_line(&format!(
                "STATUS state={} running={} wm={} writable={} detail={}",
                st.state,
                st.running.as_str(),
                st.wm,
                if st.still_writable { "yes" } else { "no" },
                sanitize(&st.detail),
            ));
            emit_line("DONE ok wm=0 Status read.");
            ExitCode::SUCCESS
        }
        [cmd, len_str] if cmd == "install" || cmd == "install-launcher" => {
            let Some(lock) = acquire_exclusive(&paths) else {
                return ExitCode::FAILURE;
            };
            let Ok(expected_len) = len_str.parse::<usize>() else {
                emit_line("DONE fail wm=0 Invalid upload length.");
                return ExitCode::FAILURE;
            };
            let mut unit = RealUnit::new(paths.clone());
            let stdin = io::stdin();
            let reader = TimedFdReader::new(
                stdin.as_raw_fd(),
                Duration::from_secs(90),
                Duration::from_secs(30),
            );
            let mut on_detached = || {
                ignore_sighup();
                emit_line("DETACHED");
            };
            let mut on_progress = |msg: &str| emit_line(&format!("PROGRESS {}", sanitize(msg)));
            let res = if cmd == "install-launcher" {
                run_install_launcher(
                    &paths,
                    &mut unit,
                    expected_len,
                    reader,
                    &mut on_detached,
                    &mut on_progress,
                )
            } else {
                run_install(
                    &paths,
                    &mut unit,
                    expected_len,
                    reader,
                    &mut on_detached,
                    &mut on_progress,
                )
            };
            drop(lock);
            emit_result(&res)
        }
        [cmd] if cmd == "uninstall" => {
            let Some(lock) = acquire_exclusive(&paths) else {
                return ExitCode::FAILURE;
            };
            let mut unit = RealUnit::new(paths.clone());
            let res = run_uninstall(
                &paths,
                &mut unit,
                &mut || {
                    ignore_sighup();
                    emit_line("DETACHED");
                },
                &mut |msg| emit_line(&format!("PROGRESS {}", sanitize(msg))),
            );
            drop(lock);
            emit_result(&res)
        }
        _ => {
            emit_line("DONE fail wm=0 Unknown command.");
            ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "linux")]
fn acquire_exclusive(
    paths: &nac_launcher_setup::Paths,
) -> Option<nac_launcher_setup::linux::UnitLock> {
    match nac_launcher_setup::linux::UnitLock::try_exclusive(&paths.lock_file()) {
        Ok(Some(lock)) => Some(lock),
        Ok(None) => {
            emit_line("DONE fail wm=0 Another install or uninstall is already running.");
            None
        }
        Err(err) => {
            emit_line(&format!(
                "DONE fail wm=0 Could not lock the unit [{}].",
                sanitize(&err.to_string())
            ));
            None
        }
    }
}

#[cfg(target_os = "linux")]
fn emit_result(res: &nac_launcher_setup::ActionResult) -> ExitCode {
    for warn in &res.warnings {
        emit_line(&format!("WARN {}", sanitize(warn)));
    }
    let kind = if res.ok { "ok" } else { "fail" };
    emit_line(&format!("DONE {kind} wm={} {}", u8::from(res.wm_changed), sanitize(&res.message)));
    if res.ok { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

#[cfg(target_os = "linux")]
fn emit_line(line: &str) {
    use std::io::{self, Write};
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

#[cfg(target_os = "linux")]
fn sanitize(text: &str) -> String {
    text.chars().map(|c| if matches!(c, '\r' | '\n') { ' ' } else { c }).collect()
}

#[cfg(not(target_os = "linux"))]
fn main() -> ExitCode {
    eprintln!("nac-launcher-setup runs on a NAC head unit, started by nac-launcher-install");
    ExitCode::FAILURE
}
