//! Persistent launcher settings stored in `/mnt/mmc_ovip_rw/settings/launcher.toml`.
//!
//! Per-trigger preferences live under `[on_boot]` and `[on_ignition]` (`app-id = bool`). The
//! legacy `[autostart]` table (`app-id = bool`) is kept intact as a fallback so older launchers
//! remain able to read the file and existing user preferences carry over automatically.
//!
//! `launcher_channel` and `[channels]` (`app-id = "development"`) hold the release channels.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::manifest::AppId;
use crate::update::channel::Channel;

/// Which autostart trigger a preference or UI switch controls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutostartTrigger {
    Boot,
    Ignition,
}

/// Persistent settings document stored in `/mnt/mmc_ovip_rw/settings/launcher.toml`.
///
/// `[autostart]` is preserved untouched for older launchers; newer launchers read `[on_boot]`
/// and `[on_ignition]` first and fall back to `[autostart]`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LauncherSettings {
    /// The launcher's own release channel. Apps have theirs in `channels`, where the launcher can't
    /// stand because `launcher` is no valid app id.
    pub launcher_channel: Channel,
    pub autostart: BTreeMap<AppId, bool>,
    pub on_boot: BTreeMap<AppId, bool>,
    pub on_ignition: BTreeMap<AppId, bool>,
    /// Release channels chosen for apps, installed or not.
    pub channels: BTreeMap<AppId, Channel>,
}

impl LauncherSettings {
    /// Returns the release channel of app `id`: `Stable` unless the user chose another.
    pub fn app_channel(&self, id: &AppId) -> Channel {
        self.channels.get(id).copied().unwrap_or_default()
    }

    /// Returns the effective preference for `(id, trigger)`, falling back to `[autostart]`.
    pub fn get(&self, id: &AppId, trigger: AutostartTrigger) -> bool {
        let specific = match trigger {
            AutostartTrigger::Boot => &self.on_boot,
            AutostartTrigger::Ignition => &self.on_ignition,
        };
        specific.get(id).or_else(|| self.autostart.get(id)).copied().unwrap_or(false)
    }

    /// Sets the preference for `(id, trigger)` in `[on_boot]` or `[on_ignition]`, leaving
    /// `[autostart]` untouched. Returns `true` if the effective preference changed.
    pub fn set(&mut self, id: AppId, trigger: AutostartTrigger, enabled: bool) -> bool {
        if self.get(&id, trigger) == enabled {
            return false;
        }
        let target = match trigger {
            AutostartTrigger::Boot => &mut self.on_boot,
            AutostartTrigger::Ignition => &mut self.on_ignition,
        };
        target.insert(id, enabled);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(s: &str) -> AppId {
        AppId::parse(s).unwrap()
    }

    #[test]
    fn reads_legacy_autostart_as_fallback_and_keeps_it_readable_for_older_launchers() {
        let toml = r#"
[autostart]
start-stop-stopper = true
van-diesel = false
"#;
        let mut parsed: LauncherSettings = toml::from_str(toml).unwrap();
        assert!(parsed.get(&id("start-stop-stopper"), AutostartTrigger::Boot));
        assert!(parsed.get(&id("start-stop-stopper"), AutostartTrigger::Ignition));
        assert!(!parsed.get(&id("van-diesel"), AutostartTrigger::Boot));
        assert!(!parsed.get(&id("van-diesel"), AutostartTrigger::Ignition));

        // Changing on_boot writes to [on_boot] and leaves [autostart] intact.
        assert!(parsed.set(id("start-stop-stopper"), AutostartTrigger::Boot, false));
        assert!(!parsed.get(&id("start-stop-stopper"), AutostartTrigger::Boot));
        assert!(parsed.get(&id("start-stop-stopper"), AutostartTrigger::Ignition));
        assert_eq!(parsed.autostart.get(&id("start-stop-stopper")), Some(&true));

        let encoded = toml::to_string_pretty(&parsed).unwrap();
        assert!(encoded.contains("[autostart]"));
        assert!(encoded.contains("[on_boot]"));
        let roundtrip: LauncherSettings = toml::from_str(&encoded).unwrap();
        assert_eq!(roundtrip, parsed);
    }

    #[test]
    fn specific_tables_override_legacy_autostart_and_unknown_keys_are_ignored() {
        let toml = r#"
future_top_key = 42

[autostart]
van-diesel = true

[on_boot]
van-diesel = false
boot-task = true

[on_ignition]
ign-task = true
"#;
        let parsed: LauncherSettings = toml::from_str(toml).unwrap();
        assert!(!parsed.get(&id("van-diesel"), AutostartTrigger::Boot));
        assert!(parsed.get(&id("van-diesel"), AutostartTrigger::Ignition));
        assert!(parsed.get(&id("boot-task"), AutostartTrigger::Boot));
        assert!(!parsed.get(&id("boot-task"), AutostartTrigger::Ignition));
        assert!(!parsed.get(&id("ign-task"), AutostartTrigger::Boot));
        assert!(parsed.get(&id("ign-task"), AutostartTrigger::Ignition));
    }

    #[test]
    fn channels_are_stable_in_an_older_file_and_survive_a_round_trip() {
        let older = "[on_boot]\nvan-diesel = true\n";
        let mut settings: LauncherSettings = toml::from_str(older).unwrap();
        assert!(settings.get(&id("van-diesel"), AutostartTrigger::Boot));
        assert_eq!(settings.launcher_channel, Channel::Stable);
        assert_eq!(settings.app_channel(&id("van-diesel")), Channel::Stable);

        settings.launcher_channel = Channel::Development;
        settings.channels.insert(id("van-diesel"), Channel::Development);
        let encoded = toml::to_string_pretty(&settings).unwrap();
        assert!(encoded.contains("launcher_channel = \"development\""), "{encoded}");
        assert_eq!(toml::from_str::<LauncherSettings>(&encoded).unwrap(), settings);
    }

    #[test]
    fn a_channel_of_a_later_launcher_counts_as_stable_and_costs_no_other_setting() {
        let later = "[on_boot]\nvan-diesel = true\n\n[channels]\nvan-diesel = \"nightly\"\n";
        let settings: LauncherSettings = toml::from_str(later).unwrap();
        assert_eq!(settings.app_channel(&id("van-diesel")), Channel::Stable);
        assert!(settings.get(&id("van-diesel"), AutostartTrigger::Boot));
    }
}
