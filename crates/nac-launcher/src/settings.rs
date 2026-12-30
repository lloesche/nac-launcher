//! Persistent launcher settings stored in `/mnt/mmc_ovip_rw/settings/launcher.toml`.
//!
//! Per-trigger preferences live under `[on_boot]` and `[on_ignition]` (`app-id = bool`). The
//! legacy `[autostart]` table (`app-id = bool`) is kept intact as a fallback so older launchers
//! remain able to read the file and existing user preferences carry over automatically.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::manifest::AppId;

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
    pub autostart: BTreeMap<AppId, bool>,
    pub on_boot: BTreeMap<AppId, bool>,
    pub on_ignition: BTreeMap<AppId, bool>,
}

impl LauncherSettings {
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
}
