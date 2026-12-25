//! Work's device presentation and isolated Preview focus picks.
use gitterm_core::work::summary::Focus;
use std::{collections::BTreeMap, path::Path};

pub(crate) fn local(w: &gitterm_core::workspace_config::WorkspaceConfig) -> bool {
    !w.is_legacy_remote()
        && !matches!(
            w.location,
            Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent { .. })
        )
}

// The wire representation is src/workspace_overview.rs::FocusPicks: sorted
// folder keys, snake-case externally tagged enum, pretty JSON, no newline.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum PersistedFocus {
    All,
    Coordinator(String),
}
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct FocusPicks(BTreeMap<String, PersistedFocus>);
impl FocusPicks {
    fn load(root: &Path) -> Self {
        let path = root.join("overview-focus.json");
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                eprintln!("[workspace-overview] ignoring unreadable focus picks: {e}");
                Self::default()
            }),
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    eprintln!(
                        "[workspace-overview] cannot read focus picks {}: {e}",
                        path.display()
                    );
                }
                Self::default()
            }
        }
    }
}
/// Stage 4 (F1): the device's focus picks, in its `global` shard by
/// workspace UID (handoff D resolved the folder keys to UIDs). A workspace
/// without a UID has no saved pick.
pub(crate) fn shard_focus(live: &crate::stage4_live::Stage4Live, uid: Option<&str>) -> Focus {
    let pick = uid.and_then(|uid| {
        live.shard(gitterm_core::stage4_settings::GLOBAL_SHARD)?
            .get(FOCUS_FIELD)?
            .get(uid)
            .cloned()
    });
    match pick.map(serde_json::from_value::<PersistedFocus>) {
        Some(Ok(PersistedFocus::All)) => Focus::AllRecent,
        Some(Ok(PersistedFocus::Coordinator(id))) => Focus::Coordinator(id),
        Some(Err(error)) => {
            eprintln!("[workspace-overview] ignoring unreadable focus pick: {error}");
            Focus::Latest
        }
        None => Focus::Latest,
    }
}
/// Stage 4 (F1): save a focus pick to the device's `global` shard.
pub(crate) fn stage_focus(live: &crate::stage4_live::Stage4Live, uid: &str, focus: &Focus) {
    let mut picks = live
        .shard(gitterm_core::stage4_settings::GLOBAL_SHARD)
        .and_then(|mut global| global.remove(FOCUS_FIELD))
        .and_then(|picks| match picks {
            serde_json::Value::Object(picks) => Some(picks),
            _ => None,
        })
        .unwrap_or_default();
    let pick = match focus {
        Focus::Latest => None,
        Focus::AllRecent => Some(PersistedFocus::All),
        Focus::Coordinator(id) => Some(PersistedFocus::Coordinator(id.clone())),
    };
    match pick.map(serde_json::to_value) {
        Some(Ok(value)) => {
            picks.insert(uid.to_owned(), value);
        }
        Some(Err(error)) => {
            eprintln!("[workspace-overview] focus pick not saved: {error}");
            return;
        }
        None => {
            picks.remove(uid);
        }
    }
    let mut fields = serde_json::Map::new();
    fields.insert(FOCUS_FIELD.into(), serde_json::Value::Object(picks));
    live.stage_presentation(gitterm_core::stage4_settings::GLOBAL_SHARD, fields);
}
const FOCUS_FIELD: &str = "overview_focus";
pub(crate) fn load_focus(root: &Path, folder: &Path) -> Focus {
    match FocusPicks::load(root)
        .0
        .get(&folder.to_string_lossy().into_owned())
    {
        Some(PersistedFocus::All) => Focus::AllRecent,
        Some(PersistedFocus::Coordinator(id)) => Focus::Coordinator(id.clone()),
        None => Focus::Latest,
    }
}
