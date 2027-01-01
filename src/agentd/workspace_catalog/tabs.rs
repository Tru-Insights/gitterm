use std::collections::BTreeSet;

#[cfg(target_os = "macos")]
use gitterm_core::remote::catalog::DesktopTabs;
use gitterm_core::remote::catalog::{
    DesktopTab, CATALOG_TAB_ID as TAB_UID, CATALOG_TERMINAL_SESSION,
};
use serde_json::{Map, Value};

#[cfg(target_os = "macos")]
use super::Snapshot;
use super::{unique_index, CatalogError, Result};

#[cfg(target_os = "macos")]
impl From<&Value> for TabProjection {
    fn from(tab: &Value) -> Self {
        let text = |key: &str| tab[key].as_str().map(str::to_owned);
        Self(DesktopTab {
            catalog_tab_id: text(TAB_UID).unwrap_or_default(),
            dir: text("dir").unwrap_or_default(),
            repo_dir: text("repo_dir"),
            tab_kind: text("tab_kind"),
            session_uid: text("session_uid"),
            chat_session_id: text("chat_session_id"),
            task_id: text("task_id"),
            task_session_id: text("task_session_id"),
            terminal_session: text(CATALOG_TERMINAL_SESSION),
        })
    }
}

#[cfg(target_os = "macos")]
struct TabProjection(DesktopTab);

#[cfg(target_os = "macos")]
pub(super) fn project(snapshot: &Snapshot, uids: Vec<String>) -> Result<Vec<DesktopTabs>> {
    uids.into_iter()
        .map(|workspace_uid| {
            let row = snapshot
                .workspace_row(&workspace_uid)
                .ok_or(CatalogError::Target)?;
            if !super::projection::visible(row) {
                return Err(CatalogError::Target);
            }
            let entries = |key: &str| {
                row[key]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|tab| TabProjection::from(tab).0)
                    .collect()
            };
            Ok(DesktopTabs {
                workspace_uid,
                tabs: entries("tabs"),
                bottom_terminals: entries("bottom_terminals"),
                active_tab: row["active_tab"]
                    .as_u64()
                    .and_then(|value| value.try_into().ok()),
            })
        })
        .collect()
}

pub(super) fn replace_fields(
    row: &mut Map<String, Value>,
    changes: &[gitterm_core::remote::catalog::ChangedTabFields],
) -> Result<bool> {
    let tabs = row
        .get_mut("tabs")
        .and_then(Value::as_array_mut)
        .ok_or(CatalogError::Target)?;
    let mut seen = std::collections::HashSet::new();
    let mut updated = false;
    for change in changes {
        if !seen.insert(&change.catalog_tab_id) {
            return Err(CatalogError::Target);
        }
        let index = unique_index(tabs, TAB_UID, &change.catalog_tab_id)?;
        let fields = tabs[index].as_object_mut().ok_or(CatalogError::Target)?;
        for (key, next) in &change.fields {
            match key.as_str() {
                "dir"
                    if next
                        .as_str()
                        .is_some_and(|dir| std::path::Path::new(dir).is_absolute()) => {}
                "repo_dir" | "chat_session_id" | "startup_command"
                    if next.is_string() || next.is_null() => {}
                "worker_shutdown_refused" if next.is_boolean() => {}
                _ => {
                    return Err(CatalogError::Invalid(format!(
                        "invalid replaceable tab field {key}"
                    )))
                }
            }
            if next.is_null() || key == "worker_shutdown_refused" && next.as_bool() == Some(false) {
                updated |= fields.remove(key).is_some();
            } else if fields.get(key) != Some(next) {
                fields.insert(key.clone(), next.clone());
                updated = true;
            }
        }
    }
    Ok(updated)
}

pub(super) fn edit_desktop(
    row: &mut Map<String, Value>,
    upsert: &[DesktopTab],
    remove: &[String],
    order: Option<&[String]>,
) -> Result<bool> {
    let value = Value::Object(row.clone());
    if !value["remote_session"].is_null()
        || !value["location"].is_null() && value["location"]["kind"] != "local"
    {
        return Err(CatalogError::Target);
    }
    let workspace: gitterm_core::workspace_config::WorkspaceConfig<String> =
        serde_json::from_value(value.clone()).map_err(|_| CatalogError::Target)?;
    let mut next = value["tabs"]
        .as_array()
        .cloned()
        .ok_or(CatalogError::Target)?;
    let selected = selected_tab(&value);
    let fallback = workspace.active_tab.unwrap_or(0);
    let mut seen = std::collections::HashSet::new();
    for tab in upsert {
        let uid = &tab.catalog_tab_id;
        if !seen.insert(uid.as_str()) || uuid::Uuid::parse_str(uid).is_err() {
            return Err(CatalogError::Target);
        }
        let found = next
            .iter()
            .position(|item| item[TAB_UID].as_str() == Some(uid));
        if next.iter().enumerate().any(|(index, existing)| {
            Some(index) != found
                && tab
                    .session_uid
                    .as_deref()
                    .is_some_and(|uid| session_id(existing) == Some(uid))
        }) {
            return Err(CatalogError::Target);
        }
        let mut fields = found
            .and_then(|index| next[index].as_object().cloned())
            .unwrap_or_default();
        if fields.get("dir").and_then(Value::as_str) != Some(tab.dir.as_str()) {
            gitterm_core::remote::phone::agent_host::workspace_cwd(
                &tab.dir,
                &workspace.dir,
                &workspace.repos,
            )
            .map_err(|error| CatalogError::Invalid(error.message().into()))?;
        }
        fields.insert(TAB_UID.into(), uid.clone().into());
        fields.insert("dir".into(), tab.dir.clone().into());
        for (field, incoming) in [
            ("repo_dir", &tab.repo_dir),
            ("tab_kind", &tab.tab_kind),
            ("session_uid", &tab.session_uid),
            ("chat_session_id", &tab.chat_session_id),
            ("task_id", &tab.task_id),
            ("task_session_id", &tab.task_session_id),
            (CATALOG_TERMINAL_SESSION, &tab.terminal_session),
        ] {
            match incoming {
                Some(value) => {
                    fields.insert(field.into(), value.clone().into());
                }
                None => {
                    fields.remove(field);
                }
            }
        }
        if tab.tab_kind.as_deref() == Some("agent") && !fields.contains_key("agent_config") {
            fields.insert(
                "agent_config".into(),
                serde_json::json!({"backend":"claude","model":"default"}),
            );
        }
        if let Some(index) = found {
            next[index] = Value::Object(fields);
        } else {
            next.push(Value::Object(fields));
        }
    }
    for id in remove {
        if !seen.insert(id) {
            return Err(CatalogError::Target);
        }
        if let Ok(index) = unique_index(&next, TAB_UID, id) {
            next.remove(index);
        }
    }
    if let Some(order) = order {
        if order.len() != next.len() {
            return Err(CatalogError::Target);
        }
        let mut rows: std::collections::HashMap<_, _> = next
            .into_iter()
            .map(|row| (row[TAB_UID].as_str().unwrap_or_default().to_owned(), row))
            .collect();
        next = order
            .iter()
            .map(|id| rows.remove(id).ok_or(CatalogError::Target))
            .collect::<Result<_>>()?;
    }
    if value["tabs"].as_array() == Some(&next) {
        return Ok(false);
    }
    let mut value = value;
    value["tabs"] = Value::Array(next);
    restore_selection(&mut value, selected, fallback);
    *row = value
        .as_object_mut()
        .map(std::mem::take)
        .expect("workspace object");
    Ok(true)
}

pub(super) fn validate_moved_tab(
    rows: &[Value],
    original: &Value,
    tab: &Value,
    target: &gitterm_core::workspace_config::WorkspaceConfig<String>,
) -> Result<()> {
    let next_config = &tab["agent_config"];
    let old_config = &original["agent_config"];
    let acp = old_config["backend"] == "acp" || next_config["backend"] == "acp";
    if acp {
        let keys = [
            TAB_UID,
            "tab_kind",
            "dir",
            "repo_dir",
            "session_uid",
            "chat_session_id",
            "agent_chat_session_id",
            "acp_owner_workspace_uid",
        ];
        let session = tab["session_uid"]
            .as_str()
            .filter(|uid| gitterm_core::session::valid_task_host_uid(uid))
            .ok_or(CatalogError::Target)?;
        if tab["tab_kind"] != "agent"
            || tab[TAB_UID]
                .as_str()
                .is_none_or(|id| uuid::Uuid::parse_str(id).is_err())
            || tab["chat_session_id"].as_str().is_none_or(str::is_empty)
            || tab["agent_chat_session_id"]
                .as_str()
                .and_then(|id| id.strip_prefix("acp-"))
                != Some(session)
            || !matches!(
                serde_json::from_value::<gitterm_core::chat::types::AgentBackendConfig>(
                    old_config.clone()
                )
                .map(|config| config.backend()),
                Ok(gitterm_core::chat::types::AgentBackend::Acp(_))
            )
            || next_config["backend"] != old_config["backend"]
            || next_config["agent"] != old_config["agent"]
            || keys.iter().any(|key| original[*key] != tab[*key])
            || target.remote_session.is_some()
            || !matches!(
                target.location,
                None | Some(gitterm_core::remote::config::WorkspaceLocationConfig::Local { .. })
            )
        {
            return Err(CatalogError::Target);
        }
        let mut related = rows
            .iter()
            .flat_map(|row| {
                ["tabs", "bottom_terminals"]
                    .into_iter()
                    .filter_map(|key| row[key].as_array())
                    .flatten()
            })
            .filter(|other| {
                [TAB_UID, "session_uid", "agent_chat_session_id"]
                    .iter()
                    .any(|key| !tab[*key].is_null() && tab[*key] == other[*key])
                    || (!tab["chat_session_id"].is_null()
                        && tab["chat_session_id"] == other["chat_session_id"]
                        && other["agent_config"]["backend"] == "acp"
                        && other["agent_config"]["agent"] == old_config["agent"])
            });
        if related.next().is_none() || related.next().is_some() {
            return Err(CatalogError::Target);
        }
    }
    let check = |cwd| {
        gitterm_core::remote::phone::agent_host::workspace_cwd(cwd, &target.dir, &target.repos)
            .map_err(|error| CatalogError::Invalid(error.message().into()))
    };
    let dir = tab["dir"].as_str().ok_or(CatalogError::Target)?;
    let cwd = check(dir)?;
    if acp {
        let repo = match tab.get("repo_dir") {
            None | Some(Value::Null) => dir,
            Some(Value::String(repo)) if repo.is_empty() => dir,
            Some(Value::String(repo)) => repo,
            _ => return Err(CatalogError::Target),
        };
        if check(repo)? != cwd {
            return Err(CatalogError::Target);
        }
    }
    Ok(())
}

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
    validate_moved_tab(rows, tab, tab, &destination_workspace)?;
    let previous: gitterm_core::workspace_config::WorkspaceConfig<String> =
        serde_json::from_value(rows[source].clone()).map_err(|_| CatalogError::Target)?;
    let mut saved_tab: gitterm_core::workspace_config::WorkspaceTabConfig =
        serde_json::from_value(tab.clone()).map_err(|_| CatalogError::Target)?;
    saved_tab.remember_previous_chat_docs(&previous);
    let destination_selected = selected_tab(&rows[destination]);
    let mut tab = rows[source]["tabs"]
        .as_array_mut()
        .expect("validated source tabs")
        .remove(source_index);
    tab.as_object_mut()
        .expect("validated moved tab")
        .extend(saved_tab.extra);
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
        // What the row already holds by cwd and command, so a saved terminal
        // with no session UID (a layout written before UIDs) is not imported
        // a second time (review finding 11). Each held tab matches once.
        let mut held: Vec<Option<(std::path::PathBuf, Option<String>)>> = existing
            .iter()
            .map(|tab| {
                terminal_identity(tab).map(|(cwd, command)| (cwd, command.map(str::to_owned)))
            })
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
            if session_id(value).is_none() {
                if let Some((cwd, command)) = terminal_identity(value) {
                    if let Some(slot) = held.iter_mut().find(|slot| {
                        slot.as_ref().is_some_and(|(held_cwd, held_command)| {
                            *held_cwd == cwd && held_command.as_deref() == command
                        })
                    }) {
                        *slot = None;
                        continue;
                    }
                }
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

/// A terminal's canonical cwd and startup command.
fn terminal_identity(tab: &Value) -> Option<(std::path::PathBuf, Option<&str>)> {
    let cwd = std::path::Path::new(tab["dir"].as_str()?)
        .canonicalize()
        .ok()?;
    Some((
        cwd,
        tab["startup_command"]
            .as_str()
            .filter(|command| !command.is_empty()),
    ))
}

#[cfg(test)]
mod legacy_tests {
    use serde_json::{json, Map, Value};

    /// Review finding 11: a saved terminal with no session UID that the
    /// row already holds (same cwd and command) is not imported again;
    /// a second identical one, and a different command, still are.
    #[test]
    fn legacy_terminals_without_a_uid_match_what_the_row_holds() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let sub = root.join("sub");
        std::fs::create_dir(&sub).unwrap();
        let mut row: Map<String, Value> = json!({
            "name": "w", "abbrev": "W", "dir": root, "color": "blue",
            "tabs": [
                {"dir": root, "session_uid": "held-1"},
                {"dir": sub, "startup_command": "claude --resume x", "session_uid": "held-2"},
            ],
        })
        .as_object()
        .unwrap()
        .clone();
        let workspace = serde_json::from_value(Value::Object(row.clone())).unwrap();
        super::merge_legacy(
            &mut row,
            &workspace,
            &[
                json!({"dir": root}),
                json!({"dir": sub, "startup_command": "claude --resume x"}),
                json!({"dir": root}),
                json!({"dir": sub, "startup_command": "codex"}),
            ],
            &[],
        )
        .unwrap();
        let tabs = row["tabs"].as_array().unwrap();
        let summary: Vec<(String, Option<&str>)> = tabs
            .iter()
            .map(|tab| {
                (
                    tab["dir"].as_str().unwrap().to_owned(),
                    tab["startup_command"].as_str(),
                )
            })
            .collect();
        let root = root.to_string_lossy().into_owned();
        let sub = sub.to_string_lossy().into_owned();
        assert_eq!(
            summary,
            vec![
                (root.clone(), None),
                (sub.clone(), Some("claude --resume x")),
                (root, None),
                (sub, Some("codex")),
            ]
        );
    }
}
