use std::collections::BTreeSet;

use serde_json::{Map, Value};

use super::{unique_index, CatalogError, Result};

const TAB_UID: &str = "catalog_tab_id";

pub(super) fn move_tab(
    rows: &mut [Value],
    source: usize,
    destination: usize,
    tab_id: &str,
    before: Option<&str>,
) -> Result<bool> {
    let source_tabs = rows[source]["tabs"]
        .as_array()
        .ok_or(CatalogError::Target)?;
    let source_index = unique_index(source_tabs, TAB_UID, tab_id)?;
    let destination_tabs = rows[destination]["tabs"]
        .as_array()
        .ok_or(CatalogError::Target)?;
    let mut position = match before {
        Some(id) => unique_index(destination_tabs, TAB_UID, id)?,
        None => destination_tabs.len(),
    };
    let source_selected = selected_tab(&rows[source]);
    if source == destination {
        if source_index < position {
            position -= 1;
        }
        if position == source_index {
            return Ok(false);
        }
        let row = &mut rows[source];
        let tabs = row["tabs"]
            .as_array_mut()
            .expect("validated workspace tabs");
        let tab = tabs.remove(source_index);
        tabs.insert(position, tab);
        restore_selection(row, source_selected, source_index);
        return Ok(true);
    }

    let tab = &source_tabs[source_index];
    if destination_tabs.iter().any(|other| {
        other[TAB_UID].as_str() == Some(tab_id)
            || session_id(tab).is_some_and(|uid| session_id(other) == Some(uid))
    }) || rows[destination]["bottom_terminals"]
        .as_array()
        .is_some_and(|tabs| {
            tabs.iter()
                .any(|other| other[TAB_UID].as_str() == Some(tab_id))
        })
    {
        return Err(CatalogError::Target);
    }
    let destination_workspace: gitterm_core::workspace_config::WorkspaceConfig<String> =
        serde_json::from_value(rows[destination].clone()).map_err(|_| CatalogError::Target)?;
    let cwd = tab["dir"].as_str().ok_or(CatalogError::Target)?;
    gitterm_core::remote::phone::agent_host::workspace_cwd(
        cwd,
        &destination_workspace.dir,
        &destination_workspace.repos,
    )
    .map_err(|error| CatalogError::Invalid(error.message().into()))?;
    let destination_selected = selected_tab(&rows[destination]);
    let tab = rows[source]["tabs"]
        .as_array_mut()
        .expect("validated source tabs")
        .remove(source_index);
    rows[destination]["tabs"]
        .as_array_mut()
        .expect("validated destination tabs")
        .insert(position, tab);
    restore_selection(&mut rows[source], source_selected, source_index);
    restore_selection(&mut rows[destination], destination_selected, position);
    Ok(true)
}

fn selected_tab(row: &Value) -> Option<String> {
    let index = usize::try_from(row["active_tab"].as_u64()?).ok()?;
    row["tabs"].get(index)?[TAB_UID].as_str().map(str::to_owned)
}

fn restore_selection(row: &mut Value, selected: Option<String>, fallback: usize) {
    let Some(selected) = selected else {
        return;
    };
    let tabs = row["tabs"].as_array().expect("validated workspace tabs");
    row["active_tab"] = if tabs.is_empty() {
        Value::Null
    } else {
        let index = tabs
            .iter()
            .position(|tab| tab[TAB_UID].as_str() == Some(&selected))
            .unwrap_or(fallback.min(tabs.len() - 1));
        index.into()
    };
}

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
