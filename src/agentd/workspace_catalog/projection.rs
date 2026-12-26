#[cfg(target_os = "macos")]
use gitterm_core::remote::catalog::HostWorkspace;
use serde_json::Value;

#[cfg(target_os = "macos")]
use super::{CatalogError, Result, Snapshot};

#[cfg(target_os = "macos")]
pub(super) fn row(value: &Value) -> Result<HostWorkspace> {
    let string = |key: &str| {
        value[key]
            .as_str()
            .map(str::to_owned)
            .ok_or(CatalogError::Target)
    };
    let repos = match value.get("repos") {
        Some(Value::Array(paths)) => paths
            .iter()
            .map(|path| path.as_str().map(str::to_owned).ok_or(CatalogError::Target))
            .collect::<Result<_>>()?,
        None => vec![],
        _ => return Err(CatalogError::Target),
    };
    let state = if value["active"].as_bool().unwrap_or(true) {
        "open"
    } else if !value["parked"].is_null() {
        "parked"
    } else {
        "closed"
    };
    Ok(HostWorkspace {
        workspace_uid: string("workspace_uid")?,
        name: string("name")?,
        dir: string("dir")?,
        repos,
        color: string("color")?,
        state: state.into(),
    })
}

pub(super) fn visible(row: &Value) -> bool {
    row["remote_session"].is_null()
        && (row["location"].is_null() || row["location"]["kind"].as_str() == Some("local"))
}

#[cfg(target_os = "macos")]
pub(in crate::agentd) fn rows(snapshot: &Snapshot) -> Result<Vec<HostWorkspace>> {
    snapshot
        .document
        .get("workspaces")
        .and_then(Value::as_array)
        .ok_or(CatalogError::Target)?
        .iter()
        .filter(|row| visible(row))
        .map(row)
        .collect()
}
