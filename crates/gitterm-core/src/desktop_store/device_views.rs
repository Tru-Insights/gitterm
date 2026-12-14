use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::{Deserialize, Serialize};

use crate::{
    issues::IssueGroup,
    remote::{
        catalog::{DesktopTab, Mutation, CATALOG_TAB_ID},
        client::RemoteAgentBackend,
        config::{
            configured_remote_agents, RemoteAgentsFile, WorkspaceLocationConfig, REMOTE_AGENTS_FILE,
        },
    },
    settings::WorkspaceColor,
    stage4_settings::DeviceShard,
    workspace_config::{new_work_config, WorkspaceConfig, WorkspacesFile},
};
use serde_json::{json, Map, Value};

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    done_at: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
struct State {
    views: Vec<View>,
    selected: Option<Key>,
    /// Stage 4 only: this device's own choices for the local (catalog)
    /// workspaces. With the file (before Stage 4) the catalog holds them.
    #[serde(skip)]
    local: Option<Local>,
}

/// This device's selection and folds for local workspaces, by workspace
/// UID (decision I4–I6 (a)): the device's `global` shard owns them, and
/// the catalog's copies are never read once seeded.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct Local {
    /// Selected local workspace, when no remote view is selected.
    selected: Option<String>,
    active_tabs: BTreeMap<String, usize>,
    collapsed_issue_groups: BTreeMap<String, Vec<IssueGroup>>,
    collapsed_repo_groups: Vec<String>,
}

/// Where the device views are kept: `remote-workspace-views.json` in the
/// presentation root before Stage 4, the device's `global` shard after.
enum Backing {
    File(PathBuf),
    Shard(Arc<dyn DeviceShard>),
}

pub(super) struct DeviceViews {
    backing: Backing,
    state: State,
    rows: Vec<WorkspaceConfig>,
}

/// A remote view as the `global` shard's `remote_views` keeps it (the
/// shape handoff P seeded).
#[derive(Deserialize)]
struct ShardView {
    host: String,
    workspace_uid: String,
    name: String,
    open: bool,
    #[serde(default)]
    done_at: Option<String>,
}

const SELECTED: &str = "selected_workspace";
const ACTIVE_TABS: &str = "active_tabs";
const COLLAPSED_ISSUES: &str = "collapsed_issue_groups";
const COLLAPSED_REPOS: &str = "collapsed_repo_groups";
const REMOTE_VIEWS: &str = "remote_views";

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
        Ok(Self {
            rows: view_rows(&state),
            backing: Backing::File(path),
            state,
        })
    }

    /// Stage 4: the views and this device's local selection and folds come
    /// from its `global` shard. A field the shard does not have yet is
    /// seeded once from the catalog document and written to the shard, so
    /// the catalog's copy is never read again.
    pub(super) fn open_shard(
        shard: Arc<dyn DeviceShard>,
        catalog: &WorkspacesFile,
    ) -> Result<Self, String> {
        let global = shard.global();
        fn decode(field: &'static str) -> impl Fn(serde_json::Error) -> String {
            move |error| format!("Read presentation {field}: {error}")
        }
        let mut seed = Map::new();
        let views = match global.get(REMOTE_VIEWS) {
            Some(value) => serde_json::from_value::<Vec<ShardView>>(value.clone())
                .map_err(decode(REMOTE_VIEWS))?
                .into_iter()
                .map(|view| View {
                    key: Key {
                        host: view.host,
                        workspace_uid: view.workspace_uid,
                    },
                    name: view.name,
                    open: view.open,
                    done_at: view.done_at,
                })
                .collect(),
            None => vec![],
        };
        let mut local = Local::default();
        let mut selected = None;
        match global.get(SELECTED) {
            Some(Value::Null) => {}
            Some(value) => {
                if let Some(remote) = value.get("remote") {
                    selected =
                        Some(serde_json::from_value(remote.clone()).map_err(decode(SELECTED))?);
                } else {
                    local.selected = Some(
                        value
                            .get("workspace_uid")
                            .and_then(Value::as_str)
                            .ok_or_else(|| format!("Read presentation {SELECTED}: {value}"))?
                            .to_owned(),
                    );
                }
            }
            None => {
                local.selected = catalog
                    .workspaces
                    .iter()
                    .filter(|row| row.active)
                    .nth(catalog.active_workspace)
                    .and_then(|row| row.workspace_uid.clone());
                seed.insert(SELECTED.into(), selection_json(&None, &local.selected));
            }
        }
        let rows = || {
            catalog
                .workspaces
                .iter()
                .filter_map(|row| row.workspace_uid.as_deref().map(|uid| (uid, row)))
        };
        match global.get(ACTIVE_TABS) {
            Some(value) => {
                local.active_tabs =
                    serde_json::from_value(value.clone()).map_err(decode(ACTIVE_TABS))?
            }
            None => {
                local.active_tabs = rows()
                    .filter_map(|(uid, row)| row.active_tab.map(|tab| (uid.to_owned(), tab)))
                    .collect();
                seed.insert(ACTIVE_TABS.into(), json!(local.active_tabs));
            }
        }
        match global.get(COLLAPSED_ISSUES) {
            Some(value) => {
                local.collapsed_issue_groups =
                    serde_json::from_value(value.clone()).map_err(decode(COLLAPSED_ISSUES))?
            }
            None => {
                local.collapsed_issue_groups = rows()
                    .map(|(uid, row)| (uid.to_owned(), row.collapsed_issue_groups.clone()))
                    .collect();
                seed.insert(COLLAPSED_ISSUES.into(), json!(local.collapsed_issue_groups));
            }
        }
        match global.get(COLLAPSED_REPOS) {
            Some(value) => {
                local.collapsed_repo_groups =
                    serde_json::from_value(value.clone()).map_err(decode(COLLAPSED_REPOS))?
            }
            None => {
                local.collapsed_repo_groups = catalog.collapsed_repo_groups.clone();
                seed.insert(COLLAPSED_REPOS.into(), json!(local.collapsed_repo_groups));
            }
        }
        if !seed.is_empty() {
            shard.stage_global(seed);
        }
        let state = State {
            views,
            selected,
            local: Some(local),
        };
        Ok(Self {
            rows: view_rows(&state),
            backing: Backing::Shard(shard),
            state,
        })
    }

    /// Whether this device, not the catalog, owns the local selection and
    /// folds (Stage 4).
    pub(super) fn owns_selection(&self) -> bool {
        self.state.local.is_some()
    }

    /// A catalog action of this device's own (open, create, wake) selected
    /// in the catalog: take that selection, and the new rows' tab and
    /// folds, as this device's.
    pub(super) fn adopt_catalog_action(&mut self, before: &WorkspacesFile, after: &WorkspacesFile) {
        let Some(local) = &self.state.local else {
            return;
        };
        let mut next = self.state.clone();
        let mut adopted = local.clone();
        let selected = |file: &WorkspacesFile| {
            file.workspaces
                .iter()
                .filter(|row| row.active)
                .nth(file.active_workspace)
                .and_then(|row| row.workspace_uid.clone())
        };
        let chosen = selected(after);
        if chosen != selected(before) && chosen.is_some() {
            adopted.selected = chosen;
            next.selected = None;
        }
        let known: HashSet<_> = before
            .workspaces
            .iter()
            .filter_map(|row| row.workspace_uid.as_deref())
            .collect();
        for row in &after.workspaces {
            let Some(uid) = row.workspace_uid.as_deref() else {
                continue;
            };
            if known.contains(uid) {
                continue;
            }
            if let Some(tab) = row.active_tab {
                adopted.active_tabs.insert(uid.to_owned(), tab);
            }
            adopted
                .collapsed_issue_groups
                .insert(uid.to_owned(), row.collapsed_issue_groups.clone());
        }
        next.local = Some(adopted);
        self.stage(next);
    }

    fn stage(&mut self, next: State) {
        if let Backing::Shard(shard) = &self.backing {
            let before = shard_fields(&self.state);
            let fields: Map<String, Value> = shard_fields(&next)
                .into_iter()
                .filter(|(key, value)| before.get(key) != Some(value))
                .collect();
            if !fields.is_empty() {
                shard.stage_global(fields);
            }
        }
        self.state = next;
    }
}

/// The shard fields this store owns, in the shape handoff P seeded.
fn shard_fields(state: &State) -> Map<String, Value> {
    let mut fields = Map::new();
    let local = state.local.clone().unwrap_or_default();
    fields.insert(
        SELECTED.into(),
        selection_json(&state.selected, &local.selected),
    );
    fields.insert(ACTIVE_TABS.into(), json!(local.active_tabs));
    fields.insert(COLLAPSED_ISSUES.into(), json!(local.collapsed_issue_groups));
    fields.insert(COLLAPSED_REPOS.into(), json!(local.collapsed_repo_groups));
    fields.insert(
        REMOTE_VIEWS.into(),
        Value::Array(
            state
                .views
                .iter()
                .map(|view| {
                    json!({
                        "host": view.key.host,
                        "workspace_uid": view.key.workspace_uid,
                        "name": view.name,
                        "open": view.open,
                        "done_at": view.done_at,
                    })
                })
                .collect(),
        ),
    );
    fields
}

fn selection_json(remote: &Option<Key>, local: &Option<String>) -> Value {
    match (remote, local) {
        (Some(key), _) => json!({"remote": {"host": key.host, "workspace_uid": key.workspace_uid}}),
        (None, Some(uid)) => json!({"workspace_uid": uid}),
        (None, None) => Value::Null,
    }
}

fn view_rows(state: &State) -> Vec<WorkspaceConfig> {
    state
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
            row.done_at = view.done_at.clone();
            row
        })
        .collect()
}

impl DeviceViews {
    pub(super) fn project(
        &self,
        mut host: WorkspacesFile,
        order: Option<&WorkspacesFile>,
    ) -> WorkspacesFile {
        let local = match &self.state.local {
            Some(device) => {
                for row in &mut host.workspaces {
                    let Some(uid) = row.workspace_uid.as_deref() else {
                        continue;
                    };
                    row.active_tab = device.active_tabs.get(uid).copied();
                    row.collapsed_issue_groups = device
                        .collapsed_issue_groups
                        .get(uid)
                        .cloned()
                        .unwrap_or_else(IssueGroup::default_collapsed);
                }
                host.collapsed_repo_groups
                    .clone_from(&device.collapsed_repo_groups);
                device.selected.clone()
            }
            None => host
                .workspaces
                .iter()
                .filter(|row| row.active)
                .nth(host.active_workspace)
                .and_then(|row| row.workspace_uid.clone()),
        };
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
            .or_else(|| {
                // Stage 4: the selected workspace was parked or closed (by
                // any client). Select its neighbour, as the catalog's park
                // transition does: its old open ordinal, kept in range.
                let uid = local.as_ref().filter(|_| self.state.local.is_some())?;
                let at = host.workspaces.iter().position(|row| {
                    remote_host(row).is_none() && row.workspace_uid.as_ref() == Some(uid)
                })?;
                let before = host.workspaces[..at]
                    .iter()
                    .filter(|row| row.active)
                    .count();
                Some(before.min(active.clone().count().saturating_sub(1)))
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
                done_at: row.done_at.clone(),
            };
            if let Some(old) = updated.views.iter_mut().find(|old| old.key == view.key) {
                *old = view;
            } else {
                updated.views.push(view);
            }
        }
        let selected_row = preferred
            .workspaces
            .iter()
            .filter(|row| row.active)
            .nth(preferred.active_workspace);
        updated.selected = selected_row.map(view_key).transpose()?.flatten();
        if updated.local.is_some() {
            let mut local = Local {
                selected: selected_row
                    .filter(|row| remote_host(row).is_none())
                    .and_then(|row| row.workspace_uid.clone()),
                collapsed_repo_groups: preferred.collapsed_repo_groups.clone(),
                ..Local::default()
            };
            for row in &preferred.workspaces {
                if remote_host(row).is_some() {
                    continue;
                }
                let Some(uid) = &row.workspace_uid else {
                    continue;
                };
                if let Some(tab) = row.active_tab {
                    local.active_tabs.insert(uid.clone(), tab);
                }
                local
                    .collapsed_issue_groups
                    .insert(uid.clone(), row.collapsed_issue_groups.clone());
            }
            updated.local = Some(local);
        }
        Ok(DeviceEdit {
            state: updated,
            rows,
        })
    }

    pub(super) fn commit(&mut self, edit: DeviceEdit) -> Result<(), String> {
        if edit.state != self.state {
            match &self.backing {
                Backing::File(path) => {
                    let bytes = serde_json::to_vec(&edit.state)
                        .map_err(|error| format!("Encode remote workspace views: {error}"))?;
                    crate::atomic_file::write_atomically(path, &bytes)?;
                    self.state = edit.state;
                }
                Backing::Shard(_) => self.stage(edit.state),
            }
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
            if !row.active
                && row.done_at.is_some()
                && old.is_some_and(|before| before.done_at != row.done_at)
            {
                continue;
            }
            let mut fields = serde_json::Map::new();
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
            if !upsert.is_empty() || !remove.is_empty() || !fields.is_empty() {
                work.push((key, upsert, remove, fields));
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
        for (key, upsert, remove, fields) in work {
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

#[test]
fn completing_a_remote_workspace_only_persists_the_device_view() {
    let root = tempfile::tempdir().unwrap();
    let mut views = DeviceViews::open(root.path()).unwrap();
    let mut presented = WorkspacesFile {
        workspaces: vec![new_work_config(
            "Remote workspace",
            Path::new("/fixture"),
            WorkspaceColor::Blue,
            Default::default(),
        )],
        ..Default::default()
    };
    presented.workspaces[0].workspace_uid = Some("fixture-workspace-uid".into());
    presented.workspaces[0].location = Some(WorkspaceLocationConfig::RemoteAgent {
        remote_id: "fixture-host".into(),
        workspace_id: "fixture-workspace-uid".into(),
        root: "/fixture".into(),
    });
    views.commit(views.prepare(&presented).unwrap()).unwrap();
    let previous = presented.clone();
    presented.workspaces[0].active = false;
    presented.workspaces[0].done_at = Some("2026-12-01T00:00:00Z".into());
    // No host is configured. Done must succeed without a host edit.
    views
        .commit_host_edits(root.path(), &previous, &mut presented)
        .unwrap();
    views.commit(views.prepare(&presented).unwrap()).unwrap();
    let reopened = DeviceViews::open(root.path()).unwrap();
    let reopened = reopened.project(WorkspacesFile::default(), None);
    assert!(!reopened.workspaces[0].active);
    assert!(reopened.workspaces[0].done_at.is_some());
}

#[cfg(test)]
#[derive(Default)]
struct FakeShard(std::sync::Mutex<Map<String, Value>>);

#[cfg(test)]
impl DeviceShard for FakeShard {
    fn global(&self) -> Map<String, Value> {
        self.0.lock().unwrap().clone()
    }

    fn stage_global(&self, fields: Map<String, Value>) {
        self.0.lock().unwrap().extend(fields);
    }
}

/// Decision I4–I6 (a): the device's `global` shard owns its selection,
/// active tabs and collapsed groups. Seeded once from the catalog, then a
/// catalog change from another device never moves them; this device's own
/// edits and catalog actions do, and land in the shard.
#[test]
fn device_selection_and_folds_come_from_the_shard_not_the_catalog() {
    let row = |name: &str, uid: &str| {
        let mut row = new_work_config(
            name,
            Path::new("/fixture"),
            WorkspaceColor::Blue,
            Default::default(),
        );
        row.workspace_uid = Some(uid.into());
        row.active_tab = Some(0);
        row.collapsed_issue_groups = vec![IssueGroup::Done];
        row
    };
    let mut catalog = WorkspacesFile {
        workspaces: vec![row("A", "uid-a"), row("B", "uid-b")],
        active_workspace: 0,
        collapsed_repo_groups: vec!["local".into()],
        ..Default::default()
    };
    let shard = Arc::new(FakeShard::default());
    let mut views = DeviceViews::open_shard(shard.clone(), &catalog).unwrap();
    // Seeded once from the catalog and written to the shard.
    assert_eq!(shard.global()[SELECTED], json!({"workspace_uid": "uid-a"}));
    assert_eq!(shard.global()[ACTIVE_TABS], json!({"uid-a": 0, "uid-b": 0}));
    assert_eq!(shard.global()[COLLAPSED_REPOS], json!(["local"]));

    // This device selects B, tab 1, and folds a group: shard only.
    let mut edited = views.project(catalog.clone(), None);
    edited.active_workspace = 1;
    edited.workspaces[1].active_tab = Some(1);
    edited.workspaces[1].collapsed_issue_groups = vec![];
    edited.collapsed_repo_groups = vec![];
    views.commit(views.prepare(&edited).unwrap()).unwrap();
    assert_eq!(shard.global()[SELECTED], json!({"workspace_uid": "uid-b"}));
    assert_eq!(shard.global()[ACTIVE_TABS]["uid-b"], json!(1));
    assert_eq!(shard.global()[COLLAPSED_ISSUES]["uid-b"], json!([]));

    // Another device changes the catalog's copies: nothing moves here.
    catalog.active_workspace = 0;
    catalog.workspaces[1].active_tab = Some(0);
    catalog.workspaces[1].collapsed_issue_groups = vec![IssueGroup::Done];
    catalog.collapsed_repo_groups = vec!["other".into()];
    let shown = views.project(catalog.clone(), None);
    assert_eq!(shown.active_workspace, 1, "selection moved by the catalog");
    assert_eq!(shown.workspaces[1].active_tab, Some(1));
    assert!(shown.workspaces[1].collapsed_issue_groups.is_empty());
    assert!(shown.collapsed_repo_groups.is_empty());

    // Reopening reads the shard, never the catalog.
    let reopened = DeviceViews::open_shard(shard.clone(), &catalog).unwrap();
    assert_eq!(reopened.project(catalog.clone(), None).active_workspace, 1);

    // This device's own catalog action (open a folder) selects the new row.
    let before = catalog.clone();
    catalog.workspaces.push(row("C", "uid-c"));
    catalog.active_workspace = 2;
    views.adopt_catalog_action(&before, &catalog);
    assert_eq!(shard.global()[SELECTED], json!({"workspace_uid": "uid-c"}));
    assert_eq!(views.project(catalog.clone(), None).active_workspace, 2);

    // Another client parks "C", this device's selection: its neighbour is
    // selected (the catalog's park rule), not the first workspace.
    catalog.workspaces.insert(2, row("D", "uid-d"));
    catalog.workspaces[3].active = false;
    assert_eq!(views.project(catalog, None).active_workspace, 2);
}

/// I7: with the shard, remote workspace views and a remote selection go to
/// the device's `global` shard; there is no `remote-workspace-views.json`.
#[test]
fn remote_views_go_to_the_shard() {
    let shard = Arc::new(FakeShard::default());
    let mut views = DeviceViews::open_shard(shard.clone(), &WorkspacesFile::default()).unwrap();
    let mut presented = WorkspacesFile {
        workspaces: vec![new_work_config(
            "Remote workspace",
            Path::new("/fixture"),
            WorkspaceColor::Blue,
            Default::default(),
        )],
        ..Default::default()
    };
    presented.workspaces[0].workspace_uid = Some("fixture-workspace-uid".into());
    presented.workspaces[0].location = Some(WorkspaceLocationConfig::RemoteAgent {
        remote_id: "fixture-host".into(),
        workspace_id: "fixture-workspace-uid".into(),
        root: "/fixture".into(),
    });
    views.commit(views.prepare(&presented).unwrap()).unwrap();
    let global = shard.global();
    assert_eq!(global[REMOTE_VIEWS][0]["host"], "fixture-host");
    assert_eq!(global[REMOTE_VIEWS][0]["open"], true);
    assert_eq!(
        global[SELECTED],
        json!({"remote": {"host": "fixture-host", "workspace_uid": "fixture-workspace-uid"}})
    );
    let reopened = DeviceViews::open_shard(shard, &WorkspacesFile::default()).unwrap();
    let shown = reopened.project(WorkspacesFile::default(), None);
    assert_eq!(shown.workspaces[0].name, "Remote workspace");
    assert_eq!(shown.active_workspace, 0);
}
