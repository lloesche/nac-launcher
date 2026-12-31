//! Packs per-app and launcher `NACB` v1 update packages, verifies each with `nac_apps::nacb`,
//! and emits unsigned `update-body.toml` + `packages.sha256` for tagged releases.
//!
//! Usage:
//!   cargo run --release --locked -p nac-launcher-setup --example pack_packages -- \
//!     <release_version> <bundle_dir> <setup_bin> <out_dir> [--prev-dir <dir>]

use std::path::PathBuf;
use std::process::ExitCode;

#[cfg(not(target_arch = "arm"))]
fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [cmd, path] = args.as_slice()
        && cmd == "pubkey"
    {
        let Ok(src) = std::fs::read_to_string(path) else {
            eprintln!("pack_packages: could not read {path}");
            return ExitCode::FAILURE;
        };
        return match nac_launcher_setup::packages::parse_release_public_key(&src) {
            Ok(hex) => {
                println!("{hex}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("pack_packages: {err}");
                ExitCode::FAILURE
            }
        };
    }

    let (positional, prev_dir) = match args.as_slice() {
        [ver, bundle, setup, out] => ((ver, bundle, setup, out), None),
        [ver, bundle, setup, out, flag, prev] if flag == "--prev-dir" => {
            ((ver, bundle, setup, out), Some(PathBuf::from(prev)))
        }
        _ => {
            eprintln!(
                "usage: pack_packages <release_version> <bundle_dir> <setup_bin> <out_dir> \
                 [--prev-dir <dir>] | pack_packages pubkey <mod.rs>"
            );
            return ExitCode::from(2);
        }
    };

    if let Err(err) = nac_launcher_setup::packages::build_release_packages(
        positional.0,
        &PathBuf::from(positional.1),
        &PathBuf::from(positional.2),
        &PathBuf::from(positional.3),
        prev_dir.as_deref(),
    ) {
        eprintln!("pack_packages: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[cfg(target_arch = "arm")]
fn main() -> ExitCode {
    eprintln!("pack_packages runs on the build host");
    ExitCode::FAILURE
}
