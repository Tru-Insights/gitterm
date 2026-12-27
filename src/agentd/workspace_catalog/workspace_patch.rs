use std::path::Path;

use gitterm_core::{
    remote::{catalog::Mutation, config::WorkspaceLocationConfig},
    workspace_config::WorkspaceConfig,
};
use serde_json::{Map, Value};

use super::{CatalogError, Result};

pub(super) fn running_park<'a>(row: &'a Map<String, Value>, session_uid: &str) -> Option<&'a str> {
    let id = row.get("running_park_id")?.as_str()?;
    if row.get("active").and_then(Value::as_bool) != Some(false)
        || row.get("parked").is_none_or(Value::is_null)
        || row.get("done_at").is_some_and(|value| !value.is_null())
    {
        return None;
    }
    let matches = |tab: &Value| {
        tab["session_uid"].as_str() == Some(session_uid)
            || tab[gitterm_core::remote::catalog::CATALOG_TERMINAL_SESSION].as_str()
                == Some(session_uid)
            || tab[gitterm_core::remote::catalog::CATALOG_TAB_ID].as_str() == Some(session_uid)
    };
    ["tabs", "bottom_terminals"]
        .iter()
        .any(|key| {
            row.get(*key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .any(matches)
        })
        .then_some(id)
}

pub(super) fn apply(row: &mut Map<String, Value>, operation: &Mutation) -> Result<bool> {
    match operation {
        Mutation::SetOpen(open) => {
            let same = row.get("active").and_then(Value::as_bool).unwrap_or(true) == open.active;
            let parked = row.get("parked").is_some_and(|value| !value.is_null());
            let done = row.get("done_at").is_some_and(|value| !value.is_null());
            if parked {
                row.remove("parked");
            }
            if open.active && done {
                row.remove("done_at");
            }
            if !same {
                row.insert("active".into(), Value::Bool(open.active));
            }
            let cleared_running = row.remove("running_park_id").is_some();
            let cleared_wake = row.remove("park_wake_reason").is_some();
            Ok(!same || parked || open.active && done || cleared_running || cleared_wake)
        }
        Mutation::ParkWorkspace {
            parked,
            keep_running,
            ..
        } => {
            if row.get("active").and_then(Value::as_bool) == Some(false) {
                return Err(CatalogError::Target);
            }
            chrono::DateTime::parse_from_rfc3339(&parked.parked_at)
                .map_err(|_| CatalogError::Invalid("invalid parked timestamp".into()))?;
            row.insert("active".into(), false.into());
            row.insert("parked".into(), serde_json::json!(parked));
            row.remove("done_at");
            row.remove("park_wake_reason");
            if *keep_running {
                row.insert(
                    "running_park_id".into(),
                    uuid::Uuid::new_v4().to_string().into(),
                );
            } else {
                row.remove("running_park_id");
            }
            Ok(true)
        }
        Mutation::WakePark {
            park_id,
            session_uid,
            reason,
            ..
        } => {
            if running_park(row, session_uid) != Some(park_id) {
                return Ok(false);
            }
            row.insert("active".into(), true.into());
            row.remove("parked");
            row.remove("running_park_id");
            row.insert("park_wake_reason".into(), serde_json::json!(reason));
            Ok(true)
        }
        Mutation::PatchTabFields { tabs, .. } => super::tabs::replace_fields(row, tabs),
        Mutation::EditDesktopTabs {
            upsert,
            remove,
            order,
            ..
        } => super::tabs::edit_desktop(row, upsert, remove, order.as_deref()),
        Mutation::PatchWorkspace { fields, .. } => {
            let mut next = row.clone();
            for (key, value) in fields {
                match key.as_str() {
                    "name"
                    | "abbrev"
                    | "color"
                    | "active"
                    | "parked"
                    | "done_at"
                    | "active_tab"
                    | "tabs"
                    | "bottom_terminals"
                    | "chats"
                    | "run_command"
                    | "env"
                    | "env_overrides"
                    | "guidelines_off"
                    | "claude_in_chrome"
                    | "home"
                    | "decisions_repo"
                    | "repos"
                    | "repos_added"
                    | "repos_removed"
                    | "collapsed_issue_groups" => {
                        next.insert(key.clone(), value.clone());
                    }
                    _ => {
                        return Err(CatalogError::Invalid(format!(
                            "workspace field {key} is not mutable through settings"
                        )))
                    }
                }
            }
            if next == *row {
                return Ok(false);
            }
            let workspace: WorkspaceConfig<String> =
                serde_json::from_value(Value::Object(next.clone()))
                    .map_err(|_| CatalogError::Invalid("invalid workspace field value".into()))?;
            if let Some(color) = fields.get("color") {
                serde_json::from_value::<gitterm_core::settings::WorkspaceColor>(color.clone())
                    .map_err(|_| CatalogError::Invalid("invalid workspace color".into()))?;
            }
            if workspace.name.trim().is_empty() || workspace.name.contains('\0') {
                return Err(CatalogError::Invalid("invalid workspace name".into()));
            }
            validate_checkout_edits(&workspace, fields)?;
            if fields.contains_key("tabs") || fields.contains_key("bottom_terminals") {
                super::tabs::assign_ids(&mut next);
            }
            if fields.contains_key("active")
                || fields.contains_key("parked")
                || fields.contains_key("done_at")
            {
                next.remove("running_park_id");
                next.remove("park_wake_reason");
            }
            if fields
                .keys()
                .any(|field| matches!(field.as_str(), "repos" | "repos_added" | "repos_removed"))
            {
                retain_auto_repos(
                    &mut next,
                    row.get(gitterm_core::workspace_config::REPOS_AUTO_ADDED),
                );
            }
            *row = next;
            Ok(true)
        }
        Mutation::ImportLegacyTabs {
            workspace_uid,
            import_id,
            settings,
            tabs,
            bottom_terminals,
        } => {
            let mut next = row.clone();
            let mut imported = next
                .get("legacy_tab_imports")
                .cloned()
                .unwrap_or(Value::Array(vec![]));
            let receipts = imported.as_array_mut().ok_or(CatalogError::Target)?;
            let import_id = uuid::Uuid::parse_str(import_id)
                .map_err(|_| CatalogError::Invalid("legacy host import requires a UUID".into()))?;
            if receipts
                .iter()
                .any(|receipt| receipt.as_str() == Some(import_id.to_string().as_str()))
            {
                return Ok(false);
            }
            if settings.keys().any(|key| {
                !matches!(
                    key.as_str(),
                    "abbrev"
                        | "color"
                        | "run_command"
                        | "env"
                        | "env_overrides"
                        | "guidelines_off"
                        | "claude_in_chrome"
                        | "home"
                        | "decisions_repo"
                        | "repos"
                        | "repos_added"
                        | "repos_removed"
                )
            }) {
                return Err(CatalogError::Invalid(
                    "invalid legacy workspace settings".into(),
                ));
            }
            // Validate and merge in a candidate row so one invalid tab cannot
            // apply settings or leave a partially imported workspace.
            apply(
                &mut next,
                &Mutation::PatchWorkspace {
                    workspace_uid: workspace_uid.clone(),
                    fields: settings.clone(),
                },
            )?;
            let workspace =
                serde_json::from_value::<WorkspaceConfig<String>>(Value::Object(next.clone()))
                    .map_err(|_| {
                        CatalogError::Invalid("invalid host workspace for legacy import".into())
                    })?;
            if workspace.remote_session.is_some()
                || matches!(
                    &workspace.location,
                    Some(WorkspaceLocationConfig::RemoteAgent { .. })
                )
            {
                return Err(CatalogError::Target);
            }
            super::tabs::merge_legacy(&mut next, &workspace, tabs, bottom_terminals)?;
            receipts.push(Value::String(import_id.to_string()));
            next.insert("legacy_tab_imports".into(), imported);
            *row = next;
            Ok(true)
        }
        Mutation::OpenFolder { .. }
        | Mutation::CreateWorkspace { .. }
        | Mutation::CommitOwnerEdit(_)
        | Mutation::EditRepo { .. }
        | Mutation::MoveTab { .. }
        | Mutation::SelectWorkspace { .. }
        | Mutation::Reorder { .. }
        | Mutation::SetPhoneAutoMode { .. } => Err(CatalogError::Invalid(
            "folder intent used as a settings operation".into(),
        )),
    }
}

pub(super) fn validate_checkout_edits(
    workspace: &WorkspaceConfig<String>,
    fields: &Map<String, Value>,
) -> Result<()> {
    const CHECKOUT_FIELDS: [&str; 4] = ["home", "decisions_repo", "repos", "repos_added"];
    if !CHECKOUT_FIELDS.iter().any(|key| fields.contains_key(*key)) {
        return Ok(());
    }
    if workspace.remote_session.is_some()
        || !matches!(
            workspace.location,
            None | Some(WorkspaceLocationConfig::Local { .. })
        )
    {
        return Err(CatalogError::Invalid(
            "checkout settings must be changed on the owning host".into(),
        ));
    }
    for key in CHECKOUT_FIELDS {
        let Some(value) = fields.get(key) else {
            continue;
        };
        let paths = value
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(std::slice::from_ref(value));
        for path in paths.iter().filter_map(Value::as_str).map(Path::new) {
            if !path.is_absolute()
                || !path
                    .canonicalize()
                    .is_ok_and(|canonical| canonical.is_dir())
            {
                return Err(CatalogError::Invalid(format!(
                    "invalid workspace checkout {}",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

/// Only discovery may mark an addition as automatic. Owner edits can retain
/// that provenance for repos that remain listed and have no manual pin.
pub(super) fn retain_auto_repos(row: &mut Map<String, Value>, prior: Option<&Value>) {
    let field = gitterm_core::workspace_config::REPOS_AUTO_ADDED;
    let listed = row.get("repos").and_then(Value::as_array);
    let pinned = row.get("repos_added").and_then(Value::as_array);
    let removed = row.get("repos_removed").and_then(Value::as_array);
    let retained: Vec<_> = prior
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|dir| {
            listed.is_some_and(|repos| repos.contains(dir))
                && !pinned.is_some_and(|repos| repos.contains(dir))
                && !removed.is_some_and(|repos| repos.contains(dir))
        })
        .cloned()
        .collect();
    if retained.is_empty() {
        row.remove(field);
    } else {
        row.insert(field.into(), Value::Array(retained));
    }
}
