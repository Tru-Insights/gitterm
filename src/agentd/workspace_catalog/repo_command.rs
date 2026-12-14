use std::{collections::BTreeSet, path::Path};

use gitterm_core::workspace_config::{RepoConfig, RepoKey, WorkspaceConfig};
use serde_json::{Map, Value};

use super::{CatalogError, Result};

/// The legacy workspace field mirrors its home repo's shared command.
pub(super) fn update(
    document: &mut Map<String, Value>,
    workspace_index: usize,
) -> Result<(Option<RepoConfig>, BTreeSet<usize>)> {
    let rows = document
        .get("workspaces")
        .and_then(Value::as_array)
        .ok_or(CatalogError::Target)?;
    let workspace = serde_json::from_value::<WorkspaceConfig<String>>(
        rows.get(workspace_index)
            .ok_or(CatalogError::Target)?
            .clone(),
    )
    .map_err(|_| CatalogError::Target)?;
    let key = workspace
        .repo_key(workspace.home_dir())
        .filter(RepoKey::is_local)
        .ok_or(CatalogError::Target)?;
    let command = workspace.run_command.clone();
    let repo_rows = document
        .entry("repos")
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or(CatalogError::Target)?;
    let mut matches = repo_rows
        .iter()
        .enumerate()
        .filter(|(_, row)| local_key(row, row["dir"].as_str()).as_ref() == Some(&key));
    let repo = match matches.next() {
        Some((index, row)) => {
            if matches.next().is_some() {
                return Err(CatalogError::Target);
            }
            let mut repo = serde_json::from_value::<RepoConfig>(row.clone())
                .map_err(|_| CatalogError::Target)?;
            if repo.run_command == command {
                return Ok((None, BTreeSet::new()));
            }
            repo.run_command.clone_from(&command);
            repo_rows[index] = encode(&repo)?;
            repo
        }
        None => {
            let repo = workspace.own_home_repo();
            repo_rows.push(encode(&repo)?);
            repo
        }
    };

    let command = command.map_or(Value::Null, Value::String);
    let rows = document
        .get_mut("workspaces")
        .and_then(Value::as_array_mut)
        .ok_or(CatalogError::Target)?;
    let mut changed = BTreeSet::new();
    for (index, row) in rows.iter_mut().enumerate() {
        if local_key(row, row["home"].as_str().or_else(|| row["dir"].as_str())).as_ref()
            == Some(&key)
        {
            if row["run_command"] != command {
                row["run_command"] = command.clone();
            }
            // These workspaces share the effective command, even if the older
            // row happened to hold the same value. Their stale edits conflict.
            changed.insert(index);
        }
    }
    Ok((Some(repo), changed))
}

fn local_key(row: &Value, path: Option<&str>) -> Option<RepoKey> {
    let local = row["remote_session"].is_null()
        && (row["location"].is_null() || row["location"]["kind"].as_str() == Some("local"));
    path.filter(|_| local)
        .map(|path| RepoKey::local(Path::new(path)))
}

fn encode(repo: &RepoConfig) -> Result<Value> {
    serde_json::to_value(repo)
        .map_err(|error| CatalogError::Invalid(format!("encode repo command settings: {error}")))
}
