//! Host settings and device presentation as the agent and its desktop
//! clients read them (TRU-150 Stage 4, handoffs D and P).
//!
//! The desktop `settings.json` was split at handoff D: the device
//! presentation keys went to each device's `global` presentation shard,
//! every other top-level key became a host settings group. A desktop reads
//! the typed settings back from both, and splits each edit the same way.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::guidelines::GuidelinesSettings;
use crate::settings::DesktopSettings;

/// Device presentation keys of `settings.json` (device identity design,
/// "Inventory of the three mixed sources").
pub const PRESENTATION_KEYS: [&str; 11] = [
    "terminal_font_size",
    "ui_font_size",
    "chat_font_size",
    "font_size",
    "theme",
    "chat_width",
    "selection_color",
    "sidebar_width",
    "show_hidden",
    "console_height",
    "console_expanded",
];

/// Host settings groups from other sources.
pub const GUIDELINES_GROUP: &str = "guidelines";
/// Read-only: imported from `profiles.json`, never patched.
pub const PROFILES_GROUP: &str = "profiles";
pub use crate::stage4_outbox::GLOBAL_SHARD;

/// This device's `global` presentation shard as the app holds it (handoff
/// P). The desktop store keeps the device's workspace selection, active
/// tabs, collapsed groups and remote workspace views here instead of in
/// the shared catalog or `remote-workspace-views.json`.
pub trait DeviceShard: Send + Sync {
    /// The shard's fields as this device last saw them.
    fn global(&self) -> Map<String, Value>;
    /// Change fields: applied in memory now, sent to the agent once settled.
    fn stage_global(&self, fields: Map<String, Value>);
    #[cfg(feature = "runtime")]
    fn connection_backend(&self, _id: &str) -> Option<crate::remote::client::RemoteAgentBackend> {
        None
    }
}

fn settings_object(groups: &BTreeMap<String, Value>) -> Map<String, Value> {
    groups
        .iter()
        .filter(|(name, _)| {
            !name.starts_with('$')
                && name.as_str() != GUIDELINES_GROUP
                && name.as_str() != PROFILES_GROUP
                && !PRESENTATION_KEYS.contains(&name.as_str())
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

/// The typed settings agent consumers read, from projected host groups.
/// Presentation keys take their defaults: no agent consumer reads them.
pub fn desktop_settings(groups: &BTreeMap<String, Value>) -> Result<DesktopSettings, String> {
    serde_json::from_value(Value::Object(settings_object(groups)))
        .map_err(|error| format!("decode host settings: {error}"))
}

/// The settings a desktop reads: the host groups, with the presentation
/// keys of its own `global` shard.
pub fn client_settings(
    groups: &BTreeMap<String, Value>,
    global: &Map<String, Value>,
) -> Result<DesktopSettings, String> {
    let mut object = settings_object(groups);
    for key in PRESENTATION_KEYS {
        if let Some(value) = global.get(key).filter(|value| !value.is_null()) {
            object.insert(key.to_owned(), value.clone());
        }
    }
    serde_json::from_value(Value::Object(object))
        .map_err(|error| format!("decode host settings: {error}"))
}

/// The `guidelines` group, or the default (on everywhere) when absent.
pub fn guidelines(groups: &BTreeMap<String, Value>) -> Result<GuidelinesSettings, String> {
    match groups.get(GUIDELINES_GROUP) {
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|error| format!("decode guidelines group: {error}")),
        None => Ok(GuidelinesSettings::default()),
    }
}

/// One settings edit, split as handoff D split the file.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct SettingsEdit {
    /// Changed presentation keys, for the device's `global` shard.
    pub presentation: Map<String, Value>,
    /// Changed host groups by top-level key, each the whole new value.
    pub groups: BTreeMap<String, Value>,
}

impl SettingsEdit {
    pub fn is_empty(&self) -> bool {
        self.presentation.is_empty() && self.groups.is_empty()
    }
}

/// The top-level keys `edit` changed between `old` and `new`. A key the
/// new form omits is sent as `null`.
pub fn split_edit(old: &DesktopSettings, new: &DesktopSettings) -> Result<SettingsEdit, String> {
    let encode = |settings: &DesktopSettings| match serde_json::to_value(settings) {
        Ok(Value::Object(object)) => Ok(object),
        Ok(_) => Err("settings did not encode as an object".to_owned()),
        Err(error) => Err(format!("encode settings: {error}")),
    };
    let (old, new) = (encode(old)?, encode(new)?);
    let mut edit = SettingsEdit::default();
    let keys: std::collections::BTreeSet<&String> = old.keys().chain(new.keys()).collect();
    for key in keys {
        let value = new.get(key).cloned().unwrap_or(Value::Null);
        if old.get(key).unwrap_or(&Value::Null) == &value {
            continue;
        }
        if PRESENTATION_KEYS.contains(&key.as_str()) {
            edit.presentation.insert(key.clone(), value);
        } else {
            edit.groups.insert(key.clone(), value);
        }
    }
    Ok(edit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn groups(value: Value) -> BTreeMap<String, Value> {
        value
            .as_object()
            .unwrap()
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    }

    #[test]
    fn client_settings_overlay_the_device_presentation() {
        let host = groups(json!({
            "editor": "zed",
            "guidelines": {"enabled": false},
            "$extra": {"future": 1},
        }));
        let global = json!({"theme": "light", "sidebar_width": 310.0, "selected_workspace": {"workspace_uid": "w"}});
        let settings = client_settings(&host, global.as_object().unwrap()).unwrap();
        assert_eq!(settings.editor, "zed");
        assert_eq!(settings.theme, "light");
        assert_eq!(settings.sidebar_width, 310.0);
        assert!(!guidelines(&host).unwrap().enabled);
        // Agent readers never see a device's presentation.
        assert_eq!(
            desktop_settings(&host).unwrap().theme,
            DesktopSettings::default().theme
        );
    }

    #[test]
    fn an_edit_splits_into_presentation_and_groups() {
        let old = DesktopSettings::default();
        let mut new = old.clone();
        new.theme = "light".into();
        new.console_expanded = !old.console_expanded;
        new.terminal_log_mirroring_enabled = !old.terminal_log_mirroring_enabled;
        new.chat.remember_model("sonnet");
        let edit = split_edit(&old, &new).unwrap();
        assert_eq!(
            edit.presentation.keys().collect::<Vec<_>>(),
            ["console_expanded", "theme"]
        );
        assert_eq!(
            edit.groups.keys().collect::<Vec<_>>(),
            ["chat", "terminal_log_mirroring_enabled"]
        );
        assert!(split_edit(&old, &old).unwrap().is_empty());
    }
}
