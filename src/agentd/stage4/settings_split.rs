//! Handoff D's split of the desktop `settings.json` (plan §2.1): device
//! presentation keys go to the desktop presentation part, everything else
//! to host settings groups by top-level key. The split works on the raw
//! JSON tree; keys the typed settings do not know are kept in `$extra`
//! maps next to the keys they sat with, never dropped and never projected.

use std::collections::BTreeMap;

use gitterm_core::settings::DesktopSettings;
use serde_json::{Map, Value};

use super::store::EXTRA_KEY;

/// Device presentation keys of `settings.json` (device identity design,
/// "Inventory of the three mixed sources").
pub const PRESENTATION_KEYS: [&str; 10] = [
    "terminal_font_size",
    "ui_font_size",
    "chat_font_size",
    "font_size",
    "theme",
    "chat_width",
    "sidebar_width",
    "show_hidden",
    "console_height",
    "console_expanded",
];

/// Host settings groups from other sources.
pub const GUIDELINES_GROUP: &str = "guidelines";
/// Read-only: imported from `profiles.json`, never patched.
pub const PROFILES_GROUP: &str = "profiles";
/// Holds the unknown top-level keys of `settings.json`.
pub const UNKNOWN_GROUP: &str = EXTRA_KEY;

#[derive(Debug, Clone, PartialEq)]
pub struct Split {
    /// Host settings groups, each the raw value of one top-level key.
    pub groups: BTreeMap<String, Value>,
    /// The presentation keys present in the source, raw.
    pub presentation: Map<String, Value>,
}

/// Split a decoded `settings.json`. `settings` must already have passed the
/// typed decode (a malformed file never reaches this).
pub fn split_settings(settings: &Map<String, Value>) -> Result<Split, String> {
    let typed: DesktopSettings = serde_json::from_value(Value::Object(settings.clone()))
        .map_err(|error| format!("decode settings: {error}"))?;
    let typed = serde_json::to_value(typed).map_err(|error| format!("encode settings: {error}"))?;
    let typed = typed.as_object().expect("settings object");
    let mut groups = BTreeMap::new();
    let mut presentation = Map::new();
    let mut unknown = Map::new();
    for (key, value) in settings {
        if PRESENTATION_KEYS.contains(&key.as_str()) {
            presentation.insert(key.clone(), value.clone());
        } else if let Some(known) = typed.get(key) {
            groups.insert(key.clone(), classify(value, known));
        } else {
            unknown.insert(key.clone(), value.clone());
        }
    }
    if !unknown.is_empty() {
        groups.insert(UNKNOWN_GROUP.to_owned(), Value::Object(unknown));
    }
    Ok(Split {
        groups,
        presentation,
    })
}

/// `raw` with every key the typed form does not have moved into a `$extra`
/// map of the object that held it. Known values keep their raw form.
fn classify(raw: &Value, typed: &Value) -> Value {
    match (raw, typed) {
        (Value::Object(raw), Value::Object(typed)) => {
            let mut known = Map::new();
            let mut extra = Map::new();
            for (key, value) in raw {
                match typed.get(key) {
                    Some(typed) => {
                        known.insert(key.clone(), classify(value, typed));
                    }
                    None => {
                        extra.insert(key.clone(), value.clone());
                    }
                }
            }
            if !extra.is_empty() {
                known.insert(EXTRA_KEY.to_owned(), Value::Object(extra));
            }
            Value::Object(known)
        }
        (Value::Array(raw), Value::Array(typed)) if raw.len() == typed.len() => Value::Array(
            raw.iter()
                .zip(typed)
                .map(|(raw, typed)| classify(raw, typed))
                .collect(),
        ),
        _ => raw.clone(),
    }
}

/// The typed settings agent consumers read, from projected host groups.
/// Presentation keys take their defaults: no agent consumer reads them.
pub fn desktop_settings(groups: &BTreeMap<String, Value>) -> Result<DesktopSettings, String> {
    let object: Map<String, Value> = groups
        .iter()
        .filter(|(name, _)| {
            !name.starts_with('$')
                && name.as_str() != GUIDELINES_GROUP
                && name.as_str() != PROFILES_GROUP
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    serde_json::from_value(Value::Object(object))
        .map_err(|error| format!("decode host settings: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agentd::stage4::store::project;
    use serde_json::json;

    fn object(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn presentation_keys_split_from_host_groups() {
        let settings = object(json!({
            "terminal_font_size": 15.0,
            "ui_font_size": 12.0,
            "font_size": 16.0,
            "theme": "light",
            "chat_width": "wide",
            "sidebar_width": 300.0,
            "show_hidden": false,
            "console_height": 180.0,
            "console_expanded": false,
            "chat": {"default_model": "opus", "last": {"model": "sonnet", "effort": "high"}},
            "editor": "zed",
            "stt_enabled": false,
            "scrollback_lines": 5000,
            "terminal_log_mirroring_enabled": true,
            "future_top_level": {"x": 1},
        }));
        let split = split_settings(&settings).unwrap();
        assert_eq!(
            split.presentation.keys().collect::<Vec<_>>(),
            vec![
                "chat_width",
                "console_expanded",
                "console_height",
                "font_size",
                "show_hidden",
                "sidebar_width",
                "terminal_font_size",
                "theme",
                "ui_font_size"
            ]
        );
        // chat.last lands in group chat (host-level, decided).
        assert_eq!(
            split.groups["chat"]["last"],
            json!({"model": "sonnet", "effort": "high"})
        );
        assert_eq!(split.groups["stt_enabled"], json!(false));
        assert_eq!(split.groups["terminal_log_mirroring_enabled"], json!(true));
        assert_eq!(
            split.groups["$extra"],
            json!({"future_top_level": {"x": 1}})
        );
        // An absent optional field stays absent (presence is kept).
        assert!(!split.groups.contains_key("stt_model_path"));
        assert!(!split.groups.contains_key("task_worktree_root"));
    }

    #[test]
    fn nested_unknown_keys_go_to_extra_beside_their_siblings() {
        let settings = object(json!({
            "chat": {"default_model": "opus", "future_chat": 1,
                     "last": {"model": "m", "future_last": [1]}},
            "agent_presets": [{"name": "Pi", "command": "pi", "future_preset": true}],
        }));
        let split = split_settings(&settings).unwrap();
        assert_eq!(split.groups["chat"]["$extra"], json!({"future_chat": 1}));
        assert_eq!(
            split.groups["chat"]["last"]["$extra"],
            json!({"future_last": [1]})
        );
        assert_eq!(
            split.groups["agent_presets"][0]["$extra"],
            json!({"future_preset": true})
        );
        // Projection gives the client the known fields only, raw.
        assert_eq!(
            project(&split.groups["chat"]),
            json!({"default_model": "opus", "last": {"model": "m"}})
        );
        // The typed view decodes from the projected groups.
        let projected = split
            .groups
            .iter()
            .map(|(name, value)| (name.clone(), project(value)))
            .collect();
        let typed = desktop_settings(&projected).unwrap();
        assert_eq!(typed.chat.default_model, "opus");
    }

    #[test]
    fn typed_view_matches_the_source_for_every_host_field() {
        let source = json!({
            "editor": "zed",
            "agent_presets": [{"name": "X", "command": "x"}],
            "quick_commands": [{"name": "t", "command": "cargo test"}],
            "task_worktree_root": "/custom/worktrees",
            "max_concurrent_local_tasks": 3,
            "review": {"default_reviewer": "codex"},
            "chat": {"remember_last": false},
            "notifications": {"needs_you": false},
            "pr_watch": {"auto_tell": false},
            "delegations": {"auto_tell": false},
            "work_notes": {"auto_commit": false},
            "stt_model_path": null,
            "scrollback_lines": 1234,
        });
        let split = split_settings(&object(source.clone())).unwrap();
        let typed = desktop_settings(&split.groups).unwrap();
        let expected: DesktopSettings = serde_json::from_value(source).unwrap();
        assert_eq!(
            serde_json::to_value(&typed).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
    }
}
