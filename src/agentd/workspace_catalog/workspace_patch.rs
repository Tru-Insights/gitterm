use std::path::Path;

use gitterm_core::{
    remote::{catalog::Mutation, config::WorkspaceLocationConfig},
    workspace_config::WorkspaceConfig,
};
use serde_json::{Map, Value};

use super::{CatalogError, Result};

pub(super) fn apply(row: &mut Map<String, Value>, operation: &Mutation) -> Result<bool> {
    match operation {
        Mutation::SetOpen(open) => {
            if row.get("active").and_then(Value::as_bool).unwrap_or(true) == open.active {
                return Ok(false);
            }
            row.insert("active".into(), Value::Bool(open.active));
            Ok(true)
        }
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
            *row = next;
            Ok(true)
        }
        Mutation::OpenFolder { .. } | Mutation::CreateWorkspace { .. } => Err(
            CatalogError::Invalid("folder intent used as a settings operation".into()),
        ),
    }
}

fn validate_checkout_edits(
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
