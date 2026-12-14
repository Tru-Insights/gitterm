use std::collections::BTreeSet;

use serde_json::{Map, Value};

const TAB_UID: &str = "catalog_tab_id";

pub(super) fn assign_ids(row: &mut Map<String, Value>) {
    let mut used = BTreeSet::new();
    for field in ["tabs", "bottom_terminals"] {
        if let Some(tabs) = row.get_mut(field).and_then(Value::as_array_mut) {
            for tab in tabs.iter_mut().filter_map(Value::as_object_mut) {
                if tab
                    .get(TAB_UID)
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.is_empty() && used.insert(id.to_owned()))
                {
                    continue;
                }
                let id = loop {
                    let id = uuid::Uuid::new_v4().to_string();
                    if used.insert(id.clone()) {
                        break id;
                    }
                };
                tab.insert(TAB_UID.into(), Value::String(id));
            }
        }
    }
}

pub(super) fn merge_legacy(
    row: &mut Map<String, Value>,
    workspace: &gitterm_core::workspace_config::WorkspaceConfig<String>,
    tabs: &[Value],
    bottoms: &[Value],
) -> super::Result<()> {
    use gitterm_core::workspace_config::{BottomTerminalConfig, WorkspaceTabConfig};

    let roots: Vec<_> = std::iter::once(&workspace.dir)
        .chain(&workspace.repos)
        .map(std::path::Path::new)
        .filter(|path| path.is_absolute())
        .filter_map(|path| path.canonicalize().ok())
        .collect();
    for (field, incoming) in [("tabs", tabs), ("bottom_terminals", bottoms)] {
        if incoming.is_empty() {
            continue;
        }
        let existing = row
            .entry(field)
            .or_insert_with(|| Value::Array(vec![]))
            .as_array_mut()
            .ok_or(super::CatalogError::Target)?;
        let mut session_uids: BTreeSet<_> = existing
            .iter()
            .filter_map(session_id)
            .map(str::to_owned)
            .collect();
        for value in incoming {
            let cwd = if field == "tabs" {
                serde_json::from_value::<WorkspaceTabConfig>(value.clone()).map(|tab| tab.dir)
            } else {
                serde_json::from_value::<BottomTerminalConfig>(value.clone()).map(|tab| tab.dir)
            }
            .map_err(|_| super::CatalogError::Invalid("invalid legacy host tab".into()))?;
            let path = std::path::Path::new(&cwd);
            if !path.is_absolute()
                || !path
                    .canonicalize()
                    .is_ok_and(|cwd| cwd.is_dir() && roots.iter().any(|root| cwd.starts_with(root)))
            {
                return Err(super::CatalogError::Target);
            }
            if session_id(value).is_none_or(|uid| session_uids.insert(uid.to_owned())) {
                existing.push(value.clone());
            }
        }
    }
    assign_ids(row);
    Ok(())
}

fn session_id(tab: &Value) -> Option<&str> {
    tab["session_uid"].as_str().filter(|id| !id.is_empty())
}
