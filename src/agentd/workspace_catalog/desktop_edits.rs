use std::collections::{BTreeSet, HashMap, HashSet};

use gitterm_core::{
    remote::{
        catalog::{OwnerCatalogDelta, OwnerWorkspaceEdit},
        config::WorkspaceLocationConfig,
    },
    workspace_config::{
        detect_run_command, RepoEdit, WorkspaceConfig, WorkspaceTarget, WorkspacesFile,
    },
};
use serde_json::Value;

use super::{row_is_open, tabs, Catalog, CatalogError, Result};

type Changes = (
    BTreeSet<usize>,
    Option<Vec<String>>,
    Option<usize>,
    Option<OwnerCatalogDelta>,
    bool,
);

pub(super) fn edit_repo(
    catalog: &mut Catalog,
    uid: &str,
    edit: RepoEdit,
) -> Result<(BTreeSet<usize>, Option<OwnerCatalogDelta>)> {
    let mut document = catalog.snapshot.document.clone();
    document.entry("active_workspace").or_insert(0.into());
    let mut file: WorkspacesFile<String> = serde_json::from_value(Value::Object(document))
        .map_err(|error| CatalogError::Invalid(format!("read repo settings: {error}")))?;
    let index = super::unique_index(catalog.rows()?, "workspace_uid", uid)?;
    let workspace = &file.workspaces[index];
    if !workspace.active {
        return Err(CatalogError::Target);
    }
    let target = WorkspaceTarget::of(workspace);
    let edit = match edit {
        RepoEdit::Add { dir, .. } => {
            if !dir.is_absolute() {
                return Err(CatalogError::Target);
            }
            let dir = std::fs::canonicalize(&dir)
                .ok()
                .filter(|path| path.is_dir())
                .ok_or_else(|| {
                    CatalogError::Invalid(format!(
                        "repo directory is unavailable: {}",
                        dir.display()
                    ))
                })?;
            RepoEdit::Add {
                detected_command: detect_run_command(&dir),
                dir,
            }
        }
        RepoEdit::Rename(_) => return Err(CatalogError::Target),
        edit => edit,
    };
    let before = file.workspaces.clone();
    file.edit_repo(&target, edit)
        .map_err(CatalogError::Invalid)?;
    let mut changed = BTreeSet::new();
    for (index, (before, after)) in before.iter().zip(&file.workspaces).enumerate() {
        if before != after {
            let row = serde_json::to_value(after).map_err(|error| {
                CatalogError::Invalid(format!("encode workspace repo edit: {error}"))
            })?;
            catalog.rows()?[index] = row;
            changed.insert(index);
        }
    }
    let repos = update_owner_field(&mut catalog.snapshot.document, "repos", Some(&file.repos))?;
    let owner = repos.map(|repos| OwnerCatalogDelta {
        repos: Some(repos),
        collapsed_repo_groups: None,
    });
    Ok((changed, owner))
}

pub(super) fn apply(catalog: &mut Catalog, edit: &OwnerWorkspaceEdit) -> Result<Changes> {
    let mut changed = BTreeSet::new();
    let mut targeted = HashSet::new();
    let order;
    let mut visibility_changed = false;
    let existing_repos: Vec<gitterm_core::workspace_config::RepoConfig> =
        if edit.opened_folder.is_some() {
            catalog
                .snapshot
                .document
                .get("repos")
                .map(|rows| serde_json::from_value(rows.clone()))
                .transpose()
                .map_err(|error| CatalogError::Invalid(format!("read catalog repos: {error}")))?
                .unwrap_or_default()
        } else {
            Vec::new()
        };
    {
        let rows = catalog.rows()?;
        let requested_tabs: HashSet<_> = edit
            .workspaces
            .iter()
            .flat_map(|update| update.row["tabs"].as_array().into_iter().flatten())
            .filter_map(|tab| tab[gitterm_core::remote::catalog::CATALOG_TAB_ID].as_str())
            .collect();
        let mut previous_tabs = HashMap::new();
        for row in rows.iter() {
            for tab in row["tabs"].as_array().into_iter().flatten() {
                let key = gitterm_core::remote::catalog::CATALOG_TAB_ID;
                let Some(id) = tab[key].as_str().filter(|id| requested_tabs.contains(id)) else {
                    continue;
                };
                let uid = row["workspace_uid"].as_str().ok_or(CatalogError::Target)?;
                previous_tabs
                    .entry(id.to_owned())
                    .and_modify(|entry| *entry = None)
                    .or_insert_with(|| Some((uid.to_owned(), tab.clone())));
            }
        }
        // Validate against the original rows before applying any of the edit.
        for update in &edit.workspaces {
            for tab in update.row["tabs"].as_array().into_iter().flatten() {
                let Some(id) = tab[gitterm_core::remote::catalog::CATALOG_TAB_ID].as_str() else {
                    continue;
                };
                match previous_tabs.get(id) {
                    Some(Some((from, original))) if from != &update.workspace_uid => {
                        let target = serde_json::from_value(update.row.clone())
                            .map_err(|_| CatalogError::Target)?;
                        super::tabs::validate_moved_tab(rows, original, tab, &target)?;
                    }
                    Some(None) => return Err(CatalogError::Target),
                    _ => {}
                }
            }
        }
        let mut moved = HashSet::new();
        let opened_folder = edit
            .opened_folder
            .as_ref()
            .and_then(|uid| edit.workspaces.iter().find(|row| &row.workspace_uid == uid))
            .filter(|row| {
                !rows
                    .iter()
                    .any(|old| old["workspace_uid"] == row.workspace_uid)
            });
        let mut positions = HashMap::with_capacity(rows.len());
        for (index, row) in rows.iter().enumerate() {
            let uid = row["workspace_uid"].as_str().ok_or(CatalogError::Target)?;
            positions
                .entry(uid.to_owned())
                .and_modify(|position| *position = None)
                .or_insert(Some(index));
        }
        for update in &edit.workspaces {
            let uid = update.workspace_uid.as_str();
            if uid.is_empty()
                || !targeted.insert(uid)
                || update.row["workspace_uid"].as_str() != Some(uid)
            {
                return Err(CatalogError::Target);
            }
            let position = positions
                .get(uid)
                .copied()
                .map(|position| position.ok_or(CatalogError::Target))
                .transpose()?;
            let mut row = update.row.clone();
            validate_row(&mut row, position.map(|index| &rows[index]))?;
            if opened_folder.is_some_and(|opened| opened.workspace_uid == uid) {
                let workspace: WorkspaceConfig<String> =
                    serde_json::from_value(row.clone()).map_err(|_| CatalogError::Target)?;
                let path = std::path::Path::new(workspace.home_dir());
                let key = gitterm_core::workspace_config::RepoKey::local(path);
                let stored = existing_repos.iter().find(|repo| repo.key() == key);
                let command = stored
                    .map_or_else(|| detect_run_command(path), |repo| repo.run_command.clone());
                row["run_command"] = serde_json::to_value(command).map_err(|error| {
                    CatalogError::Invalid(format!("encode run command: {error}"))
                })?;
                if let Some(repo) = stored {
                    row["env"] = serde_json::to_value(gitterm_core::workspace_config::layered_env(
                        &repo.env,
                        &workspace.env_overrides,
                    ))
                    .map_err(|error| {
                        CatalogError::Invalid(format!("encode repo environment: {error}"))
                    })?;
                }
            }
            let moved_here: Vec<_> = row["tabs"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|tab| {
                    tab[gitterm_core::remote::catalog::CATALOG_TAB_ID]
                        .as_str()
                        .and_then(|id| previous_tabs.get(id))
                        .is_some_and(|entry| entry.as_ref().is_some_and(|(from, _)| from != uid))
                })
                .collect();
            if !moved_here.is_empty() {
                for tab in moved_here {
                    let id = tab[gitterm_core::remote::catalog::CATALOG_TAB_ID]
                        .as_str()
                        .ok_or(CatalogError::Target)?;
                    if !moved.insert(id.to_owned()) {
                        return Err(CatalogError::Target);
                    }
                }
            }
            match position {
                Some(index) if rows[index] == row => {}
                Some(index) => {
                    visibility_changed |= super::projection::visible(&rows[index])
                        != super::projection::visible(&row);
                    rows[index] = row;
                    changed.insert(uid.to_owned());
                }
                None => {
                    uuid::Uuid::parse_str(uid).map_err(|_| CatalogError::Target)?;
                    positions.insert(uid.to_owned(), Some(rows.len()));
                    rows.push(row);
                    changed.insert(uid.to_owned());
                }
            }
        }
        for uid in &edit.closed {
            if !targeted.insert(uid.as_str()) {
                return Err(CatalogError::Target);
            }
            let index = positions
                .get(uid)
                .copied()
                .flatten()
                .ok_or(CatalogError::Target)?;
            let row = rows[index].as_object_mut().ok_or(CatalogError::Target)?;
            if super::workspace_patch::apply(
                row,
                &super::Mutation::SetOpen(super::SetOpen {
                    workspace_uid: uid.clone(),
                    active: false,
                }),
            )? {
                changed.insert(uid.clone());
            }
        }
        for id in moved {
            if rows
                .iter()
                .flat_map(|row| row["tabs"].as_array().into_iter().flatten())
                .filter(|tab| {
                    tab[gitterm_core::remote::catalog::CATALOG_TAB_ID].as_str() == Some(&id)
                })
                .take(2)
                .count()
                > 1
            {
                return Err(CatalogError::Target);
            }
        }
        // Close is recoverable. Keep tombstones that the old view omitted.
        order = edit
            .order
            .as_ref()
            .map(|requested| {
                let present: HashSet<_> = requested.iter().map(String::as_str).collect();
                if present.len() != requested.len()
                    || present.iter().any(|uid| !positions.contains_key(*uid))
                {
                    return Err(CatalogError::Target);
                }
                let mut complete = requested.clone();
                for row in rows.iter() {
                    let uid = row["workspace_uid"].as_str().ok_or(CatalogError::Target)?;
                    if !present.contains(uid) {
                        complete.push(uid.into());
                    }
                }
                Ok(complete)
            })
            .transpose()?;
    }
    let (order, mut active) = if let Some(order) = &order {
        catalog.reorder(order)?
    } else {
        (None, None)
    };
    if let Some(selection) = edit.active_workspace {
        let open = catalog
            .rows()?
            .iter()
            .filter(|row| row_is_open(row))
            .count();
        if selection >= open.max(1) {
            return Err(CatalogError::Target);
        }
        active = catalog.select(selection).or(active);
    }
    let changed = catalog
        .rows()?
        .iter()
        .enumerate()
        .filter_map(|(index, row)| {
            changed
                .contains(row["workspace_uid"].as_str()?)
                .then_some(index)
        })
        .collect();
    if edit.repos.as_ref().is_some_and(|repos| {
        repos.iter().any(|repo| {
            matches!(
                repo.location,
                Some(WorkspaceLocationConfig::RemoteAgent { .. })
            )
        })
    }) {
        return Err(CatalogError::Target);
    }
    let mut requested_repos = edit.repos.clone();
    if let Some(repos) = &mut requested_repos {
        let existing: Vec<gitterm_core::workspace_config::RepoConfig> = catalog
            .snapshot
            .document
            .get("repos")
            .map(|rows| serde_json::from_value(rows.clone()))
            .transpose()
            .map_err(|error| CatalogError::Invalid(format!("read catalog repos: {error}")))?
            .unwrap_or_default();
        let previous: std::collections::HashSet<_> =
            existing.iter().map(|repo| &repo.dir).collect();
        for repo in repos
            .iter_mut()
            .filter(|repo| repo.run_command.is_none() && !previous.contains(&repo.dir))
        {
            repo.run_command =
                gitterm_core::workspace_config::detect_run_command(std::path::Path::new(&repo.dir));
        }
    }
    let repos = update_owner_field(
        &mut catalog.snapshot.document,
        "repos",
        requested_repos.as_ref(),
    )?;
    let groups = update_owner_field(
        &mut catalog.snapshot.document,
        "collapsed_repo_groups",
        edit.collapsed_repo_groups.as_ref(),
    )?;
    let owner = (repos.is_some() || groups.is_some()).then_some(OwnerCatalogDelta {
        repos,
        collapsed_repo_groups: groups,
    });
    Ok((changed, order, active, owner, visibility_changed))
}

fn update_owner_field<T: serde::Serialize + Clone>(
    doc: &mut serde_json::Map<String, Value>,
    key: &str,
    requested: Option<&T>,
) -> Result<Option<T>> {
    let Some(requested) = requested else {
        return Ok(None);
    };
    let next = serde_json::to_value(requested)
        .map_err(|error| CatalogError::Invalid(format!("serialize catalog {key}: {error}")))?;
    if doc.get(key) == Some(&next) {
        return Ok(None);
    }
    doc.insert(key.into(), next);
    Ok(Some(requested.clone()))
}

fn validate_row(row: &mut Value, before: Option<&Value>) -> Result<()> {
    let workspace: WorkspaceConfig<String> = serde_json::from_value(row.clone())
        .map_err(|error| CatalogError::Invalid(format!("invalid desktop workspace: {error}")))?;
    serde_json::from_value::<gitterm_core::settings::WorkspaceColor>(row["color"].clone())
        .map_err(|_| CatalogError::Invalid("invalid workspace color".into()))?;
    if workspace.name.trim().is_empty()
        || workspace.name.contains('\0')
        || matches!(
            workspace.location,
            Some(WorkspaceLocationConfig::RemoteAgent { .. })
        )
    {
        return Err(CatalogError::Target);
    }
    let path_changed = before.is_none_or(|before| before["dir"] != workspace.dir);
    if path_changed && !workspace.is_legacy_remote() {
        let path = std::path::Path::new(&workspace.dir);
        if !path.is_absolute() || !path.canonicalize().is_ok_and(|path| path.is_dir()) {
            return Err(CatalogError::Invalid(format!(
                "workspace directory is unavailable: {}",
                workspace.dir
            )));
        }
    }
    let fields = row.as_object_mut().ok_or(CatalogError::Target)?;
    super::workspace_patch::retain_auto_repos(
        fields,
        before.and_then(|row| row.get(gitterm_core::workspace_config::REPOS_AUTO_ADDED)),
    );
    let keep_running = fields
        .remove("keep_running")
        .and_then(|value| value.as_bool())
        == Some(true);
    let validate = ["home", "decisions_repo", "repos", "repos_added"]
        .into_iter()
        .filter_map(|key| {
            fields
                .get(key)
                .filter(|value| before.is_none_or(|before| before.get(key) != Some(*value)))
                .map(|value| (key.into(), value.clone()))
        })
        .collect();
    if !workspace.is_legacy_remote() {
        super::workspace_patch::validate_checkout_edits(&workspace, &validate)?;
    }
    for key in ["legacy_tab_imports", "running_park_id", "park_wake_reason"] {
        match before.and_then(|before| before.get(key)) {
            Some(saved)
                if key == "legacy_tab_imports"
                    || before.is_some_and(|before| {
                        before["active"] == fields["active"] && before["parked"] == fields["parked"]
                    }) =>
            {
                fields.insert(key.into(), saved.clone());
            }
            _ => {
                fields.remove(key);
            }
        }
    }
    if keep_running {
        if workspace.active
            || workspace.parked.is_none()
            || workspace.done_at.is_some()
            || before.is_none_or(|before| before["active"].as_bool() == Some(false))
        {
            return Err(CatalogError::Target);
        }
        fields.insert(
            "running_park_id".into(),
            uuid::Uuid::new_v4().to_string().into(),
        );
    }
    tabs::assign_ids(fields);
    Ok(())
}
