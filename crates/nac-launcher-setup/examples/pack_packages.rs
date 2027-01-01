//! Packs per-app and launcher `NACB` v1 update packages, verifies each with `nac_apps::nacb`,
//! and emits `update.toml` with their checksums for a release.
//!
//! Usage:
//!   cargo run --release --locked -p nac-launcher-setup --example pack_packages -- \
//!     <release_version> <release_tag> <bundle_dir> <setup_bin> <out_dir> [--prev-dir <dir>]

use std::path::PathBuf;
use std::process::ExitCode;

#[cfg(not(target_arch = "arm"))]
fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (positional, prev_dir) = match args.as_slice() {
        [ver, tag, bundle, setup, out] => ((ver, tag, bundle, setup, out), None),
        [ver, tag, bundle, setup, out, flag, prev] if flag == "--prev-dir" => {
            ((ver, tag, bundle, setup, out), Some(PathBuf::from(prev)))
        }
        _ => {
            eprintln!(
                "usage: pack_packages <release_version> <release_tag> <bundle_dir> <setup_bin> \
                 <out_dir> [--prev-dir <dir>]"
            );
            return ExitCode::from(2);
        }
    };

    if let Err(err) = nac_launcher_setup::packages::build_release_packages(
        positional.0,
        positional.1,
        &PathBuf::from(positional.2),
        &PathBuf::from(positional.3),
        &PathBuf::from(positional.4),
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
