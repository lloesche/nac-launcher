//! Embeds `nac-launcher-setup` into `nac-launcher-install` when `NAC_LAUNCHER_SETUP` names it.
//! Without the variable nothing is embedded, and the program says so when connecting.

use std::path::PathBuf;
use std::{env, fs};

const SETUP_ENV: &str = "NAC_LAUNCHER_SETUP";

fn main() {
    println!("cargo::rerun-if-env-changed={SETUP_ENV}");
    println!("cargo::rustc-check-cfg=cfg(embedded_setup)");
    let Some(path) = env::var_os(SETUP_ENV).filter(|path| !path.is_empty()) else {
        return;
    };
    let path = PathBuf::from(path);
    println!("cargo::rerun-if-changed={}", path.display());
    let setup =
        fs::read(&path).unwrap_or_else(|err| panic!("{SETUP_ENV}={}: {err}", path.display()));
    let is_32_bit_arm =
        setup.starts_with(b"\x7fELF\x01\x01") && setup.get(18..20) == Some(&[40, 0]);
    assert!(is_32_bit_arm, "{SETUP_ENV}={}: not a 32-bit ARM program", path.display());

    let out = PathBuf::from(env::var_os("OUT_DIR").expect("set by cargo"));
    fs::write(out.join("setup"), setup).expect("OUT_DIR is writable");
    println!("cargo::rustc-cfg=embedded_setup");
}
