//! Embeds the prebuilt ARMv7 `nac-launcher-setup` binary and the deterministic `NACB` unit bundle
//! into `nac-launcher-install`, and computes `NAC_VERSION` from the workspace version and git HEAD.

use std::env;
use std::fs;
use std::path::PathBuf;

use nac_launcher_setup::bundle::{is_arm32_elf, pack_bundle_dir};

include!("../../scripts/version.rs");

fn main() {
    emit_version();

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));

    println!("cargo::rustc-check-cfg=cfg(embedded_setup)");
    println!("cargo::rustc-check-cfg=cfg(embedded_bundle)");

    println!("cargo::rerun-if-env-changed=NAC_LAUNCHER_SETUP");
    if let Some(path) = env::var_os("NAC_LAUNCHER_SETUP").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(&path);
        println!("cargo::rerun-if-changed={}", p.display());
        let bytes =
            fs::read(&p).unwrap_or_else(|err| panic!("failed to read {}: {err}", p.display()));
        assert!(is_arm32_elf(&bytes), "{} is not a 32-bit ARM ELF binary", p.display());
        fs::write(out_dir.join("setup"), bytes).expect("write setup blob");
        println!("cargo::rustc-cfg=embedded_setup");
    }

    println!("cargo::rerun-if-env-changed=NAC_LAUNCHER_BUNDLE");
    if let Some(path) = env::var_os("NAC_LAUNCHER_BUNDLE").filter(|v| !v.is_empty()) {
        let root = PathBuf::from(&path);
        println!("cargo::rerun-if-changed={}", root.display());
        let bundle_bytes = pack_bundle_dir(&root, &mut |p| {
            println!("cargo::rerun-if-changed={}", p.display());
        })
        .unwrap_or_else(|err| panic!("failed to pack bundle {}: {err}", root.display()));
        fs::write(out_dir.join("bundle"), bundle_bytes).expect("write bundle blob");
        println!("cargo::rustc-cfg=embedded_bundle");
    }
}
