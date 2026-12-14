use std::{path::Path, sync::Arc};

use gitterm_core::{
    remote::config::WorkspaceLocationConfig,
    workspace_config::{WorkspaceConfig, WorkspacesFile},
};
use serde_json::Value;

use super::{CatalogError, Result, Snapshot};

pub(super) fn owned_rows(snapshot: &Snapshot) -> Result<Vec<WorkspaceConfig<String>>> {
    Ok(rows(snapshot)?.into_iter().filter(is_local).collect())
}

fn rows(snapshot: &Snapshot) -> Result<Vec<WorkspaceConfig<String>>> {
    let document: WorkspacesFile<String> =
        serde_json::from_value(Value::Object(snapshot.document.clone())).map_err(|error| {
            CatalogError::Invalid(format!("decode workspace catalog rows: {error}"))
        })?;
    Ok(document.workspaces)
}

pub(super) fn task_workspaces(snapshot: &Snapshot) -> Result<WorkspacesFile> {
    let mut file =
        serde_json::from_value::<WorkspacesFile>(Value::Object(snapshot.document.clone()))
            .map_err(|error| {
                CatalogError::Invalid(format!("decode workspace settings: {error}"))
            })?;
    file.normalize_repos();
    Ok(file)
}

fn is_local(row: &WorkspaceConfig<String>) -> bool {
    row.remote_session.is_none()
        && matches!(
            row.location,
            None | Some(WorkspaceLocationConfig::Local { .. })
        )
}

pub(super) fn admit(
    snapshot: &Snapshot,
    host_id: &str,
    workspace_uid: &str,
    cwd: &str,
) -> Result<(WorkspaceConfig<String>, String)> {
    if host_id != snapshot.catalog_id || workspace_uid.is_empty() {
        return Err(CatalogError::Target);
    }
    let workspaces = snapshot
        .phone_rows
        .as_ref()
        .map(Arc::clone)
        .or_else(|_| owned_rows(snapshot).map(Arc::from))?;
    let mut matches = workspaces
        .iter()
        .filter(|row| row.workspace_uid.as_deref() == Some(workspace_uid));
    let row = matches.next().ok_or(CatalogError::Target)?;
    if matches.next().is_some() {
        return Err(CatalogError::Target);
    }
    let cwd = canonical_checkout(cwd)?;
    let admitted = std::iter::once(&row.dir)
        .chain(row.repos.iter())
        .filter_map(|root| canonical_checkout(root).ok())
        .any(|root| Path::new(&cwd).starts_with(root));
    if !admitted {
        return Err(CatalogError::Target);
    }
    Ok((row.clone(), cwd))
}

fn canonical_checkout(path: &str) -> Result<String> {
    let path = Path::new(path);
    if !path.is_absolute() {
        return Err(CatalogError::Target);
    }
    let canonical = path.canonicalize().map_err(|_| CatalogError::Target)?;
    if !canonical.is_dir() {
        return Err(CatalogError::Target);
    }
    canonical
        .into_os_string()
        .into_string()
        .map_err(|_| CatalogError::Target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agentd::workspace_catalog::{
        initialize,
        tests::{activation, fixture},
    };

    #[test]
    fn admission_checks_host_workspace_and_canonical_checkout() {
        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path();
        let home = root.join("home");
        let repo = root.join("repo");
        let unrelated = root.join("unrelated");
        for directory in [&home, &repo, &unrelated] {
            std::fs::create_dir(directory).unwrap();
        }
        let mut document = fixture();
        let rows = document
            .get_mut("workspaces")
            .unwrap()
            .as_array_mut()
            .unwrap();
        rows[0]["dir"] = serde_json::json!(home);
        rows[0]["repos"] = serde_json::json!([repo]);
        rows[1]["dir"] = serde_json::json!(unrelated);
        rows[2]["dir"] = serde_json::json!(home);
        rows[2]["location"] = serde_json::json!({
            "kind": "remote_agent", "remote_id": "mini", "workspace_id": "row-0", "root": home
        });
        let snapshot = initialize(root, activation(root), document).unwrap();
        let host = &snapshot.catalog_id;
        let check =
            |host: &str, uid: &str, cwd: &Path| admit(&snapshot, host, uid, cwd.to_str().unwrap());
        assert!(check(host, "row-0", &home).is_ok());
        assert!(check(host, "row-0", &repo).is_ok());
        assert!(matches!(
            check(host, "row-0", &unrelated),
            Err(CatalogError::Target)
        ));
        assert!(matches!(
            check(host, "row-2", &home),
            Err(CatalogError::Target)
        ));
        assert!(matches!(
            check("other-host", "row-0", &home),
            Err(CatalogError::Target)
        ));
        let mut ambiguous = snapshot.clone();
        ambiguous.document.get_mut("workspaces").unwrap()[2]["workspace_uid"] =
            serde_json::json!("row-0");
        assert!(matches!(
            admit(&ambiguous, host, "row-0", home.to_str().unwrap()),
            Err(CatalogError::Target)
        ));

        #[cfg(unix)]
        {
            let escape = home.join("escape");
            std::os::unix::fs::symlink(&unrelated, &escape).unwrap();
            assert!(matches!(
                check(host, "row-0", &escape),
                Err(CatalogError::Target)
            ));
        }
    }
}
