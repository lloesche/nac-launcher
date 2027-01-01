//! Packs per-app and launcher `NACB` v1 update packages and emits `update.toml` with their
//! checksums for a release.
//!
//! Usage:
//!   cargo run --release --locked -p nac-launcher-setup --example pack_packages -- \
//!     <release_version> <release_tag> <bundle_dir> <setup_bin> <out_dir>

use std::path::Path;
use std::process::ExitCode;

#[cfg(not(target_arch = "arm"))]
fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [version, tag, bundle, setup, out] = args.as_slice() else {
        eprintln!(
            "usage: pack_packages <release_version> <release_tag> <bundle_dir> <setup_bin> <out_dir>"
        );
        return ExitCode::from(2);
    };

    if let Err(err) = nac_launcher_setup::packages::build_release_packages(
        version,
        tag,
        Path::new(bundle),
        Path::new(setup),
        Path::new(out),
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
