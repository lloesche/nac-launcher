//! What the live tests on an emulated unit share.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use nac_launcher_setup::bundle::encode_bundle;
use nac_testbed::TestUnit;

/// The ARMv7 program that the environment variable `var` names.
pub fn required_binary(var: &str) -> Vec<u8> {
    let path = env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| panic!("set {var} to the ARMv7 binary path before running live tests"));
    fs::read(&path).unwrap_or_else(|err| panic!("read {} ({var}): {err}", path.display()))
}

/// Installs the launcher (`NAC_LAUNCHER_BIN`) the way the installer does, with
/// `nac-launcher-setup` (`NAC_LAUNCHER_SETUP`), but without any app.
pub fn install_launcher(unit: &TestUnit) {
    let setup = required_binary("NAC_LAUNCHER_SETUP");
    let launcher = required_binary("NAC_LAUNCHER_BIN");
    let bundle = encode_bundle(&[
        ("launcher/nac-launcher", 0o755, &launcher),
        ("launcher/glibc/ld-linux.so.3", 0o755, b"none of the tests' own apps needs it"),
    ]);
    unit.put_bytes(&setup, "/tmp/nac-launcher-setup-live", 0o700, Duration::from_secs(60))
        .expect("upload nac-launcher-setup");
    unit.put_bytes(&bundle, "/tmp/nac-launcher.nacb", 0o644, Duration::from_secs(60))
        .expect("upload the bundle");
    let install = unit
        .exec(
            &format!(
                "/tmp/nac-launcher-setup-live install {} </tmp/nac-launcher.nacb",
                bundle.len()
            ),
            Duration::from_secs(120),
        )
        .expect("install nac-launcher");
    assert_eq!(install.exit_code, 0, "install failed:\n{}", install.stdout);
}
