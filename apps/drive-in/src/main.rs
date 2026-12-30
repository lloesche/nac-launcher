//! Films and series from the user's own media server, on the touchscreen.

mod pages;
mod plex;

use std::process::ExitCode;

fn main() -> ExitCode {
    nac_app::window(pages::DriveIn::new())
}
