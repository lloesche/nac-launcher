//! Films and series from the user's own media server, on the touchscreen.

mod pages;
use drive_in::plex;

use std::process::ExitCode;

fn main() -> ExitCode {
    nac_app::window(pages::DriveIn::new())
}
