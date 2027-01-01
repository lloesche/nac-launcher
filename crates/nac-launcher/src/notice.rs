//! The short notices at the bottom of `"App info"`. They are all here so that a test can measure
//! them: the place of the row count is narrow, and what doesn't fit is cut off.

use nac_apps::AppVersion;

use crate::update::channel::Channel;

macro_rules! notices {
    ($($name:ident = $text:literal;)*) => {
        $(pub const $name: &str = $text;)*

        /// Every notice with a fixed text.
        pub const ALL: &[&str] = &[$($name),*];
    };
}

notices! {
    // States of the launcher.
    FIRMWARE_NOT_SUPPORTED = "Firmware not supported";
    SAFE_MODE = "Safe mode";
    STORAGE_FULL = "Storage full";
    LAUNCHER_WILL_RESTART = "Launcher will restart";

    // Network.
    CLOCK_NOT_SET = "Car clock not set yet";
    NO_INTERNET = "No internet";
    SERVER_NOT_FOUND = "Server not found";
    SERVER_NOT_REACHED = "Server not reached";
    WIFI_SIGN_IN = "Wi-Fi needs sign-in";
    NO_SECURE_CONNECTION = "No secure connection";
    UNEXPECTED_REDIRECT = "Unexpected redirect";
    UNEXPECTED_REPLY = "Unexpected reply";
    DOWNLOAD_INTERRUPTED = "Download interrupted";
    DOWNLOAD_TIMED_OUT = "Download timed out";
    DOWNLOAD_TOO_LARGE = "Download too large";
    WRONG_CHECKSUM = "Wrong checksum";

    // Checks.
    INVALID_UPDATE_LIST = "Invalid update list";
    UPDATES_NOT_SAVED = "Couldn't save updates";
    CHECK_FIRST = "Check for updates first";
    CHECK_AGAIN = "Check for updates again";

    // Installing and reverting.
    UP_TO_DATE = "Already up to date";
    NOT_IN_LIST = "App not in update list";
    NOT_MANAGED = "App not managed here";
    NOT_INSTALLED = "App not installed";
    APPS_UNREADABLE = "Couldn't read apps";
    APP_STATE_UNKNOWN = "App state unknown";
    APP_DIDNT_STOP = "App didn't stop";
    STILL_UPDATING = "Still updating";
    UPDATE_DIDNT_START = "Update didn't start";
    UPDATE_CANCELLED = "Update cancelled";
    UPDATE_INTERRUPTED = "Update interrupted";
    UPDATE_FAILED = "Update failed";
    INSTALL_FAILED = "Install failed";
    REVERT_FAILED = "Revert failed";
}

pub fn updated_to(version: AppVersion) -> String {
    format!("Updated to {version}")
}

pub fn reverted_to(version: AppVersion) -> String {
    format!("Reverted to {version}")
}

pub fn server_error(status: u16) -> String {
    format!("Server error {status}")
}

pub fn no_build_yet(channel: Channel) -> String {
    format!("No {channel} build yet")
}
