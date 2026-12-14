use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    remote::{
        catalog::{DesktopTab, Mutation, CATALOG_TAB_ID},
        client::RemoteAgentBackend,
        config::{
            configured_remote_agents, RemoteAgentsFile, WorkspaceLocationConfig, REMOTE_AGENTS_FILE,
        },
    },
    settings::WorkspaceColor,
    workspace_config::{new_work_config, WorkspaceConfig, WorkspacesFile},
};

const FILE: &str = "remote-workspace-views.json";

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
struct Key {
    host: String,
    workspace_uid: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct View {
    key: Key,
    name: String,
    open: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
struct State {
    views: Vec<View>,
    selected: Option<Key>,
}

pub(super) struct DeviceViews {
    path: PathBuf,
    state: State,
    rows: Vec<WorkspaceConfig>,
}

pub(super) struct DeviceEdit {
    state: State,
    rows: Vec<WorkspaceConfig>,
}

impl DeviceViews {
    pub(super) fn open(root: &Path) -> Result<Self, String> {
        let path = root.join(FILE);
        let state: State = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
                format!("Read remote workspace views {}: {error}", path.display())
            })?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => State::default(),
            Err(error) => {
                return Err(format!(
                    "Read remote workspace views {}: {error}",
                    path.display()
                ))
            }
        };
        let rows = state
            .views
            .iter()
            .map(|view| {
                let mut row = new_work_config(
                    &view.name,
                    Path::new(""),
                    WorkspaceColor::Blue,
                    Default::default(),
                );
                row.workspace_uid = Some(view.key.workspace_uid.clone());
                row.location = Some(WorkspaceLocationConfig::RemoteAgent {
                    remote_id: view.key.host.clone(),
                    workspace_id: view.key.workspace_uid.clone(),
                    root: String::new(),
                });
                row.active = view.open;
                row
            })
            .collect();
        Ok(Self { path, state, rows })
    }

    pub(super) fn project(
        &self,
        mut host: WorkspacesFile,
        order: Option<&WorkspacesFile>,
    ) -> WorkspacesFile {
        let local = host
            .workspaces
            .iter()
            .filter(|row| row.active)
            .nth(host.active_workspace)
            .and_then(|row| row.workspace_uid.clone());
        host.workspaces.extend(self.rows.iter().cloned());
        if let Some(order) = order {
            let positions: HashMap<_, _> = order
                .workspaces
                .iter()
                .enumerate()
                .map(|(index, row)| ((remote_host(row), row.workspace_uid.as_deref()), index))
                .collect();
            host.workspaces.sort_by_key(|row| {
                positions
                    .get(&(remote_host(row), row.workspace_uid.as_deref()))
                    .copied()
                    .unwrap_or(usize::MAX)
            });
        }
        let active = host.workspaces.iter().filter(|row| row.active);
        host.active_workspace = self
            .state
            .selected
            .as_ref()
            .and_then(|key| {
                active
                    .clone()
                    .position(|row| view_key(row).ok().flatten().as_ref() == Some(key))
            })
            .or_else(|| {
                local.as_ref().and_then(|uid| {
                    active.clone().position(|row| {
                        remote_host(row).is_none() && row.workspace_uid.as_ref() == Some(uid)
                    })
                })
            })
            .unwrap_or(0);
        host
    }

    pub(super) fn prepare(&self, preferred: &WorkspacesFile) -> Result<DeviceEdit, String> {
        let mut rows = Vec::new();
        let mut ids = HashSet::new();
        for row in &preferred.workspaces {
            let Some(key) = view_key(row)? else { continue };
            if !ids.insert((key.host.clone(), key.workspace_uid.clone())) {
                return Err(format!(
                    "Workspace view {} is duplicated on {}",
                    key.workspace_uid, key.host
                ));
            }
            let mut row = row.clone();
            row.workspace_uid = Some(key.workspace_uid);
            rows.push(row);
        }
        let mut updated = self.state.clone();
        for view in &mut updated.views {
            view.open = false;
        }
        for row in &rows {
            let key = view_key(row)?.ok_or("Expected a remote workspace view")?;
            let view = View {
                key,
                name: row.name.clone(),
                open: row.active,
            };
            if let Some(old) = updated.views.iter_mut().find(|old| old.key == view.key) {
                *old = view;
            } else {
                updated.views.push(view);
            }
        }
        updated.selected = preferred
            .workspaces
            .iter()
            .filter(|row| row.active)
            .nth(preferred.active_workspace)
            .map(view_key)
            .transpose()?
            .flatten();
        Ok(DeviceEdit {
            state: updated,
            rows,
        })
    }

    pub(super) fn commit(&mut self, edit: DeviceEdit) -> Result<(), String> {
        if edit.state != self.state {
            let bytes = serde_json::to_vec(&edit.state)
                .map_err(|error| format!("Encode remote workspace views: {error}"))?;
            crate::atomic_file::write_atomically(&self.path, &bytes)?;
            self.state = edit.state;
        }
        self.rows = edit.rows;
        Ok(())
    }

    pub(super) fn commit_host_edits(
        &self,
        root: &Path,
        previous: &WorkspacesFile,
        preferred: &mut WorkspacesFile,
    ) -> Result<(), String> {
        let known: HashMap<_, _> = self
            .rows
            .iter()
            .filter_map(|row| view_key(row).ok().flatten().map(|key| (key, row)))
            .collect();
        let mut work = Vec::new();
        for row in &mut preferred.workspaces {
            let Some(key) = view_key(row)? else { continue };
            let old = known.get(&key).copied();
            let mut fields = serde_json::Map::new();
            let mut close = false;
            if let Some(before) = old {
                for (field, changed, value) in [
                    ("name", before.name != row.name, row.name.clone().into()),
                    (
                        "abbrev",
                        before.abbrev != row.abbrev,
                        row.abbrev.clone().into(),
                    ),
                    (
                        "color",
                        before.color != row.color,
                        serde_json::to_value(row.color).map_err(|error| error.to_string())?,
                    ),
                    (
                        "run_command",
                        before.run_command != row.run_command,
                        row.run_command.clone().into(),
                    ),
                ] {
                    if changed {
                        fields.insert(field.into(), value);
                    }
                }
                close = row.done_at != before.done_at && row.done_at.is_some() && !row.active;
            }
            let before: HashMap<_, _> = old
                .into_iter()
                .flat_map(|row| &row.tabs)
                .filter_map(DesktopTab::from_saved)
                .map(|tab| (tab.catalog_tab_id.clone(), tab))
                .collect();
            let mut after = HashSet::new();
            let mut upsert = Vec::new();
            for tab in &mut row.tabs {
                if !tab.extra.contains_key(CATALOG_TAB_ID) {
                    let already_observed = old.into_iter().flat_map(|row| &row.tabs).any(|old| {
                        old.session_uid.is_some()
                            && old.session_uid == tab.session_uid
                            && old.dir == tab.dir
                            && old.chat_session_id == tab.chat_session_id
                            && old.extra == tab.extra
                    });
                    if already_observed {
                        continue;
                    }
                    tab.extra.insert(
                        CATALOG_TAB_ID.into(),
                        uuid::Uuid::new_v4().to_string().into(),
                    );
                }
                let saved = DesktopTab::from_saved(tab).ok_or("Invalid catalog tab ID")?;
                after.insert(saved.catalog_tab_id.clone());
                if before.get(&saved.catalog_tab_id) != Some(&saved) {
                    upsert.push(saved);
                }
            }
            let remove: Vec<_> = before
                .keys()
                .filter(|id| !after.contains(*id))
                .cloned()
                .collect();
            if !upsert.is_empty() || !remove.is_empty() || !fields.is_empty() || close {
                work.push((key, upsert, remove, fields, close));
            }
        }
        if work.is_empty() {
            return Ok(());
        }
        let path = root.join(REMOTE_AGENTS_FILE);
        let definitions: Option<RemoteAgentsFile> = match std::fs::read(&path) {
            Ok(bytes) => {
                Some(serde_json::from_slice(&bytes).map_err(|error| {
                    format!("Read host connections {}: {error}", path.display())
                })?)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(format!("Read host connections {}: {error}", path.display())),
        };
        let definitions = configured_remote_agents(definitions, &previous.remote_agents);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("Start host workspace update: {error}"))?;
        for (key, upsert, remove, fields, close) in work {
            let host = definitions
                .iter()
                .find(|host| host.id == key.host)
                .ok_or_else(|| format!("Workspace host {} is unavailable", key.host))?;
            let backend = RemoteAgentBackend::new(
                host.clone().into(),
                crate::remote::token::resolve_token_ref,
                env!("CARGO_PKG_VERSION"),
            );
            runtime.block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(15), async {
                    let (catalog, mut revision, rows) = backend
                        .catalog_desktop_tabs(vec![key.workspace_uid.clone()])
                        .await?;
                    let current = rows.first().ok_or_else(|| {
                        crate::remote::client::RemoteAgentClientError::new(
                            "Host workspace tab inventory is unavailable",
                        )
                    })?;
                    let upsert: Vec<_> = upsert
                        .into_iter()
                        .filter(|tab| !current.tabs.contains(tab))
                        .collect();
                    let remove: Vec<_> = remove
                        .into_iter()
                        .filter(|id| current.tabs.iter().any(|tab| &tab.catalog_tab_id == id))
                        .collect();
                    if !upsert.is_empty() || !remove.is_empty() {
                        let mutation = Mutation::EditDesktopTabs {
                            workspace_uid: key.workspace_uid.clone(),
                            upsert,
                            remove,
                            order: None,
                        };
                        revision = send_intent(&backend, &catalog, revision, &mutation).await?;
                    }
                    if !fields.is_empty() {
                        let mutation = Mutation::PatchWorkspace {
                            workspace_uid: key.workspace_uid.clone(),
                            fields,
                        };
                        revision = send_intent(&backend, &catalog, revision, &mutation).await?;
                    }
                    if close {
                        let mutation = Mutation::SetOpen(crate::remote::catalog::SetOpen {
                            workspace_uid: key.workspace_uid,
                            active: false,
                        });
                        send_intent(&backend, &catalog, revision, &mutation).await?;
                    }
                    Ok::<_, crate::remote::client::RemoteAgentClientError>(())
                })
                .await
                .map_err(|_| format!("Save workspace on {} timed out", host.name))?
                .map_err(|error| format!("Save workspace on {}: {error}", host.name))
            })?;
        }
        Ok(())
    }
}

async fn send_intent(
    backend: &RemoteAgentBackend,
    catalog: &str,
    revision: u64,
    mutation: &Mutation,
) -> Result<u64, crate::remote::client::RemoteAgentClientError> {
    let intent = uuid::Uuid::new_v4().to_string();
    let send = || backend.mutate_catalog(catalog.into(), revision, intent.clone(), mutation);
    match send().await {
        Err(error) if error.is_transport_unavailable() => send().await,
        result => result,
    }
    .map(|receipt| receipt.revision)
}

fn remote_host(row: &WorkspaceConfig) -> Option<&str> {
    match &row.location {
        Some(WorkspaceLocationConfig::RemoteAgent { remote_id, .. }) => Some(remote_id),
        _ => None,
    }
}

fn view_key(row: &WorkspaceConfig) -> Result<Option<Key>, String> {
    let Some(WorkspaceLocationConfig::RemoteAgent {
        remote_id,
        workspace_id,
        ..
    }) = &row.location
    else {
        return Ok(None);
    };
    let id = row
        .extra
        .get("agent_workspace_uid")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            row.workspace_uid
                .as_deref()
                .filter(|uid| *uid == workspace_id)
        })
        .filter(|uid| !uid.trim().is_empty() && !uid.contains('/') && !uid.contains('\\'))
        .ok_or_else(|| format!("{} needs a workspace on {}", row.name, remote_id))?;
    Ok(Some(Key {
        host: remote_id.clone(),
        workspace_uid: id.into(),
    }))
}

pub(super) fn host_only(file: &WorkspacesFile, local_selection: usize) -> WorkspacesFile {
    let mut host = file.clone();
    let selected = file
        .workspaces
        .iter()
        .filter(|row| row.active)
        .nth(file.active_workspace);
    host.workspaces.retain(|row| {
        !matches!(
            row.location,
            Some(WorkspaceLocationConfig::RemoteAgent { .. })
        )
    });
    host.repos.retain(|repo| {
        !matches!(
            repo.location,
            Some(WorkspaceLocationConfig::RemoteAgent { .. })
        )
    });
    let local_rows = host.workspaces.iter().filter(|row| row.active);
    let max = local_rows.clone().count().saturating_sub(1);
    host.active_workspace = selected
        .and_then(|selected| {
            if remote_host(selected).is_some() {
                return None;
            }
            let uid = selected.workspace_uid.as_deref()?;
            local_rows
                .clone()
                .position(|row| row.workspace_uid.as_deref() == Some(uid))
        })
        .unwrap_or(local_selection.min(max));
    host
}
