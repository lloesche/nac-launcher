//! Films and series from the user's own media server, on the touchscreen.

use std::process::ExitCode;

use drive_in::pages;

fn main() -> ExitCode {
    nac_app::gles_window(pages::DriveIn::new())
}
