//! Films and series from the user's own media server, on the touchscreen.

use std::process::ExitCode;

use drive_in::pages;

fn main() -> ExitCode {
    #[cfg(all(
        target_arch = "arm",
        target_os = "linux",
        target_env = "gnu",
        feature = "video-playback"
    ))]
    {
        nac_app::gles_window(pages::DriveIn::new())
    }
    #[cfg(not(all(
        target_arch = "arm",
        target_os = "linux",
        target_env = "gnu",
        feature = "video-playback"
    )))]
    {
        nac_app::window(pages::DriveIn::new())
    }
}
