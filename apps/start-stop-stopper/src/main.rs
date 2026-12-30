//! Switches Stop and Start off at ignition on.

use nac_app::{Position, Switch};

fn main() -> std::process::ExitCode {
    nac_app::ensure(Switch::StopStart, Position::Off)
}
