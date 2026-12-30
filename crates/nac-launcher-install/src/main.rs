//! CLI entry point for `nac-launcher-install`.

use std::io::{self, Write};
use std::process::ExitCode;

use nac_launcher_install::cli::{Action, USAGE, parse};

fn main() -> ExitCode {
    let parsed = match parse(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::FAILURE;
        }
    };

    let mut out = io::stdout().lock();
    let result = match parsed.action {
        Action::Help => {
            let _ = writeln!(out, "{USAGE}");
            Ok(())
        }
        Action::Version => {
            let _ = writeln!(out, "nac-launcher-install {}", env!("NAC_VERSION"));
            Ok(())
        }
        Action::Install => nac_launcher_install::install(&parsed.address, &mut out),
        Action::Uninstall => nac_launcher_install::uninstall(&parsed.address, &mut out),
        Action::Status => nac_launcher_install::status(&parsed.address, &mut out),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("nac-launcher-install: {err}");
            ExitCode::FAILURE
        }
    }
}
