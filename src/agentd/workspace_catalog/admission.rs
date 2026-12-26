use std::path::Path;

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
    let document: WorkspacesFile<String> = serde_json::from_value(projection_document(snapshot))
        .map_err(|error| {
            CatalogError::Invalid(format!("decode workspace catalog rows: {error}"))
        })?;
    Ok(document.workspaces)
}

pub(super) fn task_workspaces(snapshot: &Snapshot) -> Result<WorkspacesFile> {
    let mut file = serde_json::from_value::<WorkspacesFile>(projection_document(snapshot))
        .map_err(|error| CatalogError::Invalid(format!("decode workspace settings: {error}")))?;
    // The catalog writer publishes paths without resolving them. Legacy
    // home settings are normalized by the consumers that read those settings.
    for row in &mut file.workspaces {
        let home = row.home_dir().to_owned();
        row.repos.retain(|dir| *dir != home);
        row.repos.insert(0, home);
    }
    Ok(file)
}

fn projection_document(snapshot: &Snapshot) -> Value {
    let mut document = snapshot.document.clone();
    // P stores selection in the device shard. These projections only use the
    // workspaces and repos, but the legacy WorkspacesFile decoder needs an index.
    document
        .entry("active_workspace")
        .or_insert_with(|| Value::from(0));
    Value::Object(document)
}

fn is_local(row: &WorkspaceConfig<String>) -> bool {
    row.remote_session.is_none()
        && matches!(
            row.location,
            None | Some(WorkspaceLocationConfig::Local { .. })
        )
}

pub(in crate::agentd) fn admit(
    snapshot: &Snapshot,
    host_id: &str,
    workspace_uid: &str,
    cwd: &str,
) -> Result<(WorkspaceConfig<String>, String)> {
    let row = workspace(snapshot, host_id, workspace_uid)?;
    let cwd = canonical_checkout(cwd)?;
    if match_depth(&row, Path::new(&cwd)).is_none() {
        return Err(CatalogError::Target);
    }
    Ok((row, cwd))
}

pub(in crate::agentd) fn workspace(
    snapshot: &Snapshot,
    host_id: &str,
    workspace_uid: &str,
) -> Result<WorkspaceConfig<String>> {
    if host_id != snapshot.catalog_id || workspace_uid.is_empty() {
        return Err(CatalogError::Target);
    }
    let value = snapshot
        .workspace_row(workspace_uid)
        .ok_or(CatalogError::Target)?;
    let row = serde_json::from_value::<WorkspaceConfig<String>>(value.clone())
        .map_err(|_| CatalogError::Target)?;
    if !is_local(&row) {
        return Err(CatalogError::Target);
    }
    Ok(row)
}

pub(in crate::agentd) fn resolve_checkout(
    snapshot: &Snapshot,
    host_id: &str,
    cwd: &str,
) -> Result<(WorkspaceConfig<String>, String)> {
    if host_id != snapshot.catalog_id {
        return Err(CatalogError::Target);
    }
    let cwd = canonical_checkout(cwd)?;
    let rows = snapshot.phone_rows.as_ref().map_err(Clone::clone)?;
    let mut best = None;
    let mut ambiguous = false;
    for row in rows.iter() {
        let Some(depth) = match_depth(row, Path::new(&cwd)) else {
            continue;
        };
        match best {
            Some((_, previous)) if depth < previous => {}
            Some((_, previous)) if depth == previous => ambiguous = true,
            _ => {
                best = Some((row, depth));
                ambiguous = false;
            }
        }
    }
    let (row, _) = best.ok_or(CatalogError::Target)?;
    row.workspace_uid
        .as_deref()
        .and_then(|uid| snapshot.workspace_row(uid))
        .filter(|_| !ambiguous)
        .ok_or(CatalogError::Target)?;
    Ok((row.clone(), cwd))
}

fn match_depth(row: &WorkspaceConfig<String>, cwd: &Path) -> Option<usize> {
    std::iter::once(&row.dir)
        .chain(&row.repos)
        .filter_map(|root| canonical_checkout(root).ok())
        .map(std::path::PathBuf::from)
        .filter(|root| cwd.starts_with(root))
        .map(|root| root.components().count())
        .max()
}

pub(in crate::agentd) fn canonical_checkout(path: &str) -> Result<String> {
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
        CatalogWriter,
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
        ambiguous.index_workspace_rows();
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

    #[tokio::test]
    async fn resolves_a_checkout_alias_to_the_most_specific_workspace_on_that_host() {
        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path();
        let checkout = root.join("checkout");
        let alias = root.join("device-alias");
        std::fs::create_dir(&checkout).unwrap();
        std::os::unix::fs::symlink(&checkout, &alias).unwrap();
        let mut document = fixture();
        let rows = document
            .get_mut("workspaces")
            .unwrap()
            .as_array_mut()
            .unwrap();
        rows[0]["dir"] = serde_json::json!(root);
        rows[1]["dir"] = serde_json::json!(checkout);
        initialize(root, activation(root), document).unwrap();
        let writer = CatalogWriter::start(root.into()).await.unwrap();
        let snapshot = writer.snapshot().unwrap();
        let (row, cwd) =
            resolve_checkout(&snapshot, &snapshot.catalog_id, alias.to_str().unwrap()).unwrap();
        assert_eq!(row.workspace_uid.as_deref(), Some("row-1"));
        assert_eq!(Path::new(&cwd), checkout.canonicalize().unwrap());
    }
}
