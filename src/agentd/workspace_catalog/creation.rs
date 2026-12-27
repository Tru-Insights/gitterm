use std::path::{Path, PathBuf};

use gitterm_core::{
    remote::{catalog::Mutation, config::WorkspaceLocationConfig},
    settings::WorkspaceColor,
    state_lock::StateLock,
    work::catalog::WorkStart,
    workspace_config::{
        detect_run_command, initial_workspace, new_work_config, WorkspaceConfig, WorkspaceTabConfig,
    },
};
use serde_json::Value;

use super::{CatalogError, Result};

pub(super) struct Created {
    pub row_index: usize,
    pub changed: bool,
    pub workspace_uid: String,
    pub initial_session_uid: Option<String>,
}

pub(super) fn apply(
    lock: &StateLock,
    rows: &mut Vec<Value>,
    principal: &str,
    intent: &str,
    operation: &Mutation,
    #[cfg(target_os = "macos")] rollback: &mut Option<super::managed_folder::CreatedFolder>,
) -> Result<Created> {
    let (workspace, initial) = match operation {
        Mutation::OpenFolder {
            directory,
            name,
            initial_tab,
        } => {
            let folder = canonical_folder(directory)?;
            let target = if name.is_none() {
                resolve_folder(rows, &folder)?
            } else {
                None
            };
            if let Some(index) = target {
                return reopen(&mut rows[index], index, &folder, initial_tab.as_ref());
            }
            let mut workspace = match name {
                Some(name) => {
                    check_name(name)?;
                    new_work_config(
                        name,
                        &folder,
                        WorkspaceColor::Lavender,
                        WorkStart::default(),
                    )
                }
                None => initial_workspace(&folder),
            };
            workspace.run_command = detect_run_command(&folder);
            (workspace, initial_tab.as_ref())
        }
        Mutation::CreateWorkspace {
            parent,
            name,
            color,
            repos,
            decisions_repo,
            initial_tab,
            ..
        } => {
            check_name(name)?;
            let repos = repos
                .iter()
                .map(|repo| canonical_folder(repo))
                .collect::<Result<Vec<_>>>()?;
            let decisions = decisions_repo
                .as_deref()
                .map(canonical_folder)
                .transpose()?;
            let start = WorkStart::new(repos, decisions).map_err(CatalogError::Invalid)?;
            if let Some(initial) = initial_tab {
                let tab = decode_tab(initial)?;
                if !tab.dir.is_empty() {
                    let cwd = canonical_folder(&tab.dir)?;
                    if !start.repos.iter().any(|repo| cwd.starts_with(repo)) {
                        return Err(CatalogError::Target);
                    }
                }
            }
            let folder = managed(
                lock,
                principal,
                intent,
                operation,
                parent,
                name,
                #[cfg(target_os = "macos")]
                rollback,
            )?;
            (
                new_work_config(name, &folder, *color, start),
                initial_tab.as_ref(),
            )
        }
        _ => {
            return Err(CatalogError::Invalid(
                "workspace creation requires a folder operation".into(),
            ))
        }
    };
    let mut workspace = workspace;
    let workspace_uid = uuid::Uuid::new_v4().to_string();
    workspace.workspace_uid = Some(workspace_uid.clone());
    if let Some(initial) = initial {
        let tab = decode_tab(initial)?;
        let root = workspace.dir.clone();
        workspace.tabs = vec![prepare_tab(tab, &workspace, Path::new(&root))?];
    }
    let initial_session_uid = workspace
        .tabs
        .first()
        .and_then(|tab| tab.session_uid.clone());
    let row_index = rows.len();
    let mut row = serde_json::to_value(workspace)
        .map_err(|e| CatalogError::Invalid(format!("encode new workspace: {e}")))?;
    super::tabs::assign_ids(row.as_object_mut().expect("serialized workspace"));
    rows.push(row);
    Ok(Created {
        row_index,
        changed: true,
        workspace_uid,
        initial_session_uid,
    })
}

#[cfg(target_os = "macos")]
fn managed(
    lock: &StateLock,
    principal: &str,
    intent: &str,
    operation: &Mutation,
    parent: &str,
    name: &str,
    rollback: &mut Option<super::managed_folder::CreatedFolder>,
) -> Result<PathBuf> {
    use base64::Engine;
    let serialized = serde_json::to_vec(operation)
        .map_err(|e| CatalogError::Invalid(format!("encode workspace creation: {e}")))?;
    let fingerprint = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(ring::digest::digest(&ring::digest::SHA256, &serialized).as_ref());
    super::managed_folder::prepare(
        lock,
        principal,
        intent,
        fingerprint,
        Path::new(parent),
        name,
        rollback,
    )
}

#[cfg(not(target_os = "macos"))]
fn managed(_: &StateLock, _: &str, _: &str, _: &Mutation, _: &str, _: &str) -> Result<PathBuf> {
    Err(CatalogError::Invalid(
        "managed workspace folders require the macOS catalog service".into(),
    ))
}

fn check_name(name: &str) -> Result<()> {
    if name.trim().is_empty() || name.contains('\0') {
        return Err(CatalogError::Invalid("invalid workspace name".into()));
    }
    Ok(())
}

fn canonical_folder(path: &str) -> Result<PathBuf> {
    let path = Path::new(path);
    if !path.is_absolute() {
        return Err(CatalogError::Target);
    }
    let path = path.canonicalize().map_err(|_| CatalogError::Target)?;
    if path.is_dir() && path.to_str().is_some() {
        Ok(path)
    } else {
        Err(CatalogError::Target)
    }
}

fn resolve_folder(rows: &[Value], folder: &Path) -> Result<Option<usize>> {
    let mut matching = rows.iter().enumerate().filter(|(_, row)| {
        let local = row.get("remote_session").is_none_or(Value::is_null)
            && row.get("location").is_none_or(|location| {
                location.is_null() || location["kind"].as_str() == Some("local")
            });
        local
            && row["dir"]
                .as_str()
                .and_then(|dir| canonical_folder(dir).ok())
                .as_deref()
                == Some(folder)
    });
    let first = matching.next().map(|(index, _)| index);
    if matching.next().is_some() {
        return Err(CatalogError::Target);
    }
    Ok(first)
}

fn reopen(
    row: &mut Value,
    row_index: usize,
    folder: &Path,
    initial: Option<&Value>,
) -> Result<Created> {
    let before = row.clone();
    let workspace: WorkspaceConfig<String> = serde_json::from_value(row.clone())
        .map_err(|_| CatalogError::Invalid("invalid saved workspace".into()))?;
    let workspace_uid = workspace
        .workspace_uid
        .clone()
        .ok_or(CatalogError::Target)?;
    let tab = initial.map(decode_tab).transpose()?;
    let mut initial_session_uid = None;
    let object = row.as_object_mut().ok_or(CatalogError::Target)?;
    object.insert("active".into(), Value::Bool(true));
    object.remove("parked");
    object.remove("running_park_id");
    object.remove("park_wake_reason");
    if object
        .remove("done_at")
        .is_some_and(|value| !value.is_null())
    {
        object.insert("tabs".into(), Value::Array(Vec::new()));
        object.remove("bottom_terminals");
    }
    if let Some(tab) = tab {
        let tab = prepare_tab(tab, &workspace, folder)?;
        initial_session_uid = tab.session_uid.clone();
        let fields = object
            .entry("tabs")
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
            .ok_or_else(|| CatalogError::Invalid("saved workspace has no tab list".into()))?;
        fields
            .push(serde_json::to_value(&tab).map_err(|e| {
                CatalogError::Invalid(format!("encode initial workspace tab: {e}"))
            })?);
    }
    super::tabs::assign_ids(object);
    Ok(Created {
        row_index,
        changed: *row != before,
        workspace_uid,
        initial_session_uid,
    })
}

fn decode_tab(value: &Value) -> Result<WorkspaceTabConfig> {
    let tab: WorkspaceTabConfig = serde_json::from_value(value.clone())
        .map_err(|_| CatalogError::Invalid("invalid initial workspace tab".into()))?;
    if tab.task_id.is_some() || tab.task_session_id.is_some() || tab.worker_shutdown_refused {
        return Err(CatalogError::Invalid(
            "initial workspace tab cannot claim a task worker".into(),
        ));
    }
    Ok(tab)
}

fn prepare_tab<C>(
    mut tab: WorkspaceTabConfig,
    workspace: &WorkspaceConfig<C>,
    folder: &Path,
) -> Result<WorkspaceTabConfig> {
    if !matches!(
        workspace.location,
        None | Some(WorkspaceLocationConfig::Local { .. })
    ) {
        return Err(CatalogError::Target);
    }
    let cwd = if tab.dir.is_empty() {
        folder.to_owned()
    } else {
        canonical_folder(&tab.dir)?
    };
    let admitted = cwd.starts_with(folder)
        || workspace
            .repos
            .iter()
            .any(|repo| canonical_folder(repo).is_ok_and(|root| cwd.starts_with(root)));
    if !admitted {
        return Err(CatalogError::Target);
    }
    tab.dir = cwd.to_str().ok_or(CatalogError::Target)?.to_owned();
    if tab.repo_dir.as_deref() == Some("") {
        tab.repo_dir = Some(tab.dir.clone());
    }
    if tab.session_uid.is_none() && (tab.agent_config.is_some() || tab.startup_command.is_some()) {
        tab.session_uid = Some(uuid::Uuid::new_v4().to_string());
    }
    Ok(tab)
}
