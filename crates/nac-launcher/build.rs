//! Embeds the workspace version (`NAC_VERSION`) into `nac-launcher` so `nac-launcher --version`
//! reports the exact version on the unit.

include!("../../scripts/version.rs");

fn main() {
    emit_version();
}
