//! Probe on the PR owner's discovery worker. The catalog writer only checks
//! the current inputs and persists the additions.
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use gitterm_core::{
    chats::ChatIndexEntry,
    remote::catalog::{Mutation, OwnerCatalogDelta},
    state_lock::StateLock,
    tasks::TaskStore,
    workspace_config::{detect_run_command, RepoConfig, WorkspaceConfig},
    workspace_repos::sync_index_repos,
};
use serde_json::Value;
use tokio::sync::{broadcast, oneshot, watch, Mutex};

use super::{
    disk, CatalogError, CatalogWriter, Command, Delta, Publication, Receipt, Result, Snapshot,
    WriterState,
};

use gitterm_core::workspace_config::REPOS_AUTO_ADDED;

#[derive(Clone)]
pub(in crate::agentd) struct Inputs {
    pub catalog: watch::Sender<()>,
    requests: watch::Sender<Requests>,
    pub discovery: Arc<Mutex<()>>,
}

impl Default for Inputs {
    fn default() -> Self {
        Self {
            catalog: watch::channel(()).0,
            requests: watch::channel(Requests::default()).0,
            discovery: Arc::default(),
        }
    }
}

#[derive(Clone, Default)]
pub(in crate::agentd) struct Requests {
    pub version: u64,
    all: Option<u64>,
    rows: BTreeMap<String, u64>,
    claimed: BTreeSet<String>,
}

impl Requests {
    fn request(&mut self, uid: &str) {
        self.version += 1;
        self.rows.insert(uid.into(), self.version);
    }
}

impl Inputs {
    pub fn subscribe(&self) -> watch::Receiver<Requests> {
        self.requests.subscribe()
    }

    fn complete(&self, processed: &Requests) {
        self.requests.send_if_modified(|current| {
            if current.all == processed.all {
                current.all = None;
            }
            current
                .rows
                .retain(|uid, version| processed.rows.get(uid) != Some(version));
            false
        });
    }

    pub(super) fn changed(
        &self,
        prior: Option<&Snapshot>,
        next: Option<&Snapshot>,
        delta: Option<&Delta>,
    ) {
        self.requests.send_if_modified(|requests| {
            if prior.map(|s| &s.catalog_id) != next.map(|s| &s.catalog_id) {
                requests.claimed.clear();
                requests.rows.clear();
                requests.version += 1;
                requests.all = Some(requests.version);
                return true;
            }
            let Some((prior, delta)) = prior.zip(delta) else {
                return false;
            };
            let version = requests.version;
            for uid in &delta.removed {
                requests.claimed.remove(uid);
                requests.rows.remove(uid);
            }
            for change in &delta.rows {
                let uid = &change.workspace_uid;
                if !open_local(&change.row) {
                    requests.claimed.remove(uid);
                    requests.rows.remove(uid);
                    continue;
                }
                if has_chats(&change.row) {
                    requests.claimed.remove(uid);
                }
                if prior.workspace_row(uid).map_or_else(
                    || has_chats(&change.row),
                    |before| {
                        !same_discovery_inputs(before, &change.row)
                            || !open_local(before)
                            || before.get("active") != change.row.get("active")
                    },
                ) {
                    requests.request(uid);
                }
            }
            version != requests.version
        });
    }

    pub(super) fn accept(&self, claim: Claim, receipt: &Receipt, snapshot: &Snapshot) {
        let uid = match &claim {
            Claim::CreatedWorkspace => receipt.workspace_uid.as_deref(),
            Claim::EditedWorkspace(uid) => Some(uid.as_str()),
        };
        let Some((uid, row)) = uid
            .and_then(|uid| Some((uid, snapshot.workspace_row(uid)?)))
            .filter(|(_, row)| open_local(row))
        else {
            return;
        };
        self.requests.send_if_modified(|requests| {
            // A workspace from a chat needs one join, without a live folder claim.
            if has_chats(row) || requests.claimed.insert(uid.into()) {
                requests.request(uid);
                true
            } else {
                false
            }
        });
    }
}

impl CatalogWriter {
    pub(in crate::agentd) fn work_inputs(&self) -> &Inputs {
        &self.work_inputs
    }

    pub(in crate::agentd) async fn apply_repo_join(&self, result: Discovery) -> Result<bool> {
        if result.rows.is_empty() && !result.recover {
            self.work_inputs.complete(&result.requests);
            return Ok(true);
        }
        let (reply, done) = oneshot::channel();
        self.queue
            .send(Command::JoinIndexRepos(Request { result, reply }))
            .await
            .map_err(|_| CatalogError::Offline)?;
        done.await.map_err(|_| CatalogError::Offline)?
    }
}

pub(super) struct Request {
    pub result: Discovery,
    pub reply: oneshot::Sender<Result<bool>>,
}

pub(in crate::agentd) struct Discovery {
    catalog_id: String,
    requests: Requests,
    rows: Vec<Row>,
    keys: HashMap<String, PathBuf>,
    recover: bool,
}

struct DiscoveredRepo {
    dir: PathBuf,
    key: PathBuf,
    run_command: Option<String>,
}

struct Row {
    uid: String,
    chats: Vec<String>,
    dir: String,
    repos_removed: Vec<String>,
    claimed: bool,
    repos: Vec<DiscoveredRepo>,
}

pub(super) fn canonical(dir: &str) -> PathBuf {
    let dir = Path::new(dir);
    dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf())
}

impl Discovery {
    pub fn run(
        snapshot: &Snapshot,
        requests: Requests,
        all: bool,
        entries: &[ChatIndexEntry],
        tasks: &TaskStore,
        recover: bool,
    ) -> Result<Self> {
        let file = snapshot.task_workspaces.as_ref().map_err(Clone::clone)?;
        let selected = file
            .workspaces
            .iter()
            .enumerate()
            .filter_map(|(index, row)| {
                let uid = row.workspace_uid.as_deref()?;
                (all || requests.all.is_some() || requests.rows.contains_key(uid)).then_some((
                    index,
                    row,
                    requests.claimed.contains(uid),
                ))
            });
        let mut keys = HashMap::new();
        let mut record = |dir: &str| {
            if !keys.contains_key(dir) {
                keys.insert(dir.to_owned(), canonical(dir));
            }
        };
        let rows: Vec<_> = sync_index_repos(selected, tasks, entries)
            .into_iter()
            .filter_map(|(index, repos)| {
                let row = &file.workspaces[index];
                let uid = row.workspace_uid.as_deref()?;
                for dir in row.repos.iter().chain(&row.repos_removed) {
                    record(dir);
                }
                Some(Row {
                    uid: uid.into(),
                    chats: row.chats.clone(),
                    dir: row.dir.clone(),
                    repos_removed: row.repos_removed.clone(),
                    claimed: requests.claimed.contains(uid),
                    repos: repos
                        .into_iter()
                        .map(|dir| DiscoveredRepo {
                            key: canonical(&dir.to_string_lossy()),
                            run_command: detect_run_command(&dir),
                            dir,
                        })
                        .collect(),
                })
            })
            .collect();
        if !rows.is_empty() {
            for repo in file
                .repos
                .iter()
                .filter(|repo| local_location(&repo.location))
            {
                record(&repo.dir);
            }
            for row in file.workspaces.iter().filter(|row| local_workspace(row)) {
                record(row.home_dir());
            }
        }
        Ok(Self {
            catalog_id: snapshot.catalog_id.clone(),
            requests,
            rows,
            keys,
            recover,
        })
    }
}

fn local_location(
    location: &Option<gitterm_core::remote::config::WorkspaceLocationConfig>,
) -> bool {
    use gitterm_core::remote::config::WorkspaceLocationConfig;
    matches!(location, None | Some(WorkspaceLocationConfig::Local { .. }))
}

fn local_workspace(row: &WorkspaceConfig) -> bool {
    row.remote_session.is_none() && local_location(&row.location)
}

fn same_discovery_inputs(before: &Value, row: &Value) -> bool {
    ["chats", "dir", "repos_removed"]
        .iter()
        .all(|&field| before.get(field) == row.get(field))
}

impl WriterState {
    pub(super) fn apply_repo_join(
        &mut self,
        lock: &StateLock,
        deltas: &broadcast::Sender<Arc<Delta>>,
        result: Discovery,
    ) -> Result<bool> {
        if self.pending_publication.is_some() || self.recover_activation {
            disk::with_document_lock(lock, || self.finish_pending(lock, deltas))?;
        }
        let snapshot = self.published.borrow().clone()?;
        if snapshot.catalog_id != result.catalog_id {
            return Ok(true);
        }
        let requests = self.work_inputs.requests.borrow();
        let file = snapshot.task_workspaces.as_ref().map_err(Clone::clone)?;
        let mut joins = Vec::new();
        // A concurrent repo edit may introduce a path the worker has never
        // resolved. Let it resolve the new path without blocking the writer.
        let repo_keys = |row: &WorkspaceConfig| {
            row.repos
                .iter()
                .chain(&row.repos_removed)
                .map(|dir| result.keys.get(dir))
                .collect::<Option<HashSet<_>>>()
        };
        for row in result.rows {
            let Some(position) = snapshot.row_positions.get(&row.uid).copied().flatten() else {
                continue;
            };
            let current = &file.workspaces[position];
            let raw = snapshot.workspace_row(&row.uid).expect("indexed row");
            if !open_local(raw)
                || (requests.claimed.contains(&row.uid) != row.claimed)
                || !(has_chats(raw) || row.claimed)
                || row.chats != current.chats
                || row.dir != current.dir
                || row.repos_removed != current.repos_removed
            {
                continue;
            }
            let Some(known) = repo_keys(current) else {
                return Ok(false);
            };
            let repos: Vec<_> = row
                .repos
                .into_iter()
                .filter(|repo| !known.contains(&repo.key))
                .collect();
            if !repos.is_empty() {
                joins.push((position, repos));
            }
        }
        drop(requests);
        if !joins.is_empty() {
            let Some(mut registry) = file
                .repos
                .iter()
                .filter(|repo| local_location(&repo.location))
                .map(|repo| result.keys.get(&repo.dir).cloned())
                .collect::<Option<HashSet<_>>>()
            else {
                return Ok(false);
            };
            let mut homes = HashMap::new();
            for active in [true, false] {
                for row in file
                    .workspaces
                    .iter()
                    .filter(|row| row.active == active && local_workspace(row))
                {
                    let Some(key) = result.keys.get(row.home_dir()) else {
                        return Ok(false);
                    };
                    homes.entry(key).or_insert(row);
                }
            }
            let mut next = self.catalog.as_ref().map_err(Clone::clone)?.clone();
            let mut changed = BTreeSet::new();
            let mut added = Vec::new();
            for (index, repos) in joins {
                let mut listed = file.workspaces[index].repos.clone();
                let before = listed.len();
                let row = next.rows()?[index]
                    .as_object_mut()
                    .ok_or(CatalogError::Target)?;
                let mut auto = row
                    .get(REPOS_AUTO_ADDED)
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for repo in repos {
                    let dir = repo.dir.to_string_lossy().into_owned();
                    if listed.contains(&dir) {
                        continue;
                    }
                    listed.push(dir.clone());
                    auto.push(Value::String(dir.clone()));
                    if registry.insert(repo.key.clone()) {
                        added.push(homes.get(&repo.key).map_or_else(
                            || RepoConfig {
                                dir,
                                run_command: repo.run_command,
                                extra: Default::default(),
                                location: None,
                                env: Default::default(),
                                bottom_terminals: Vec::new(),
                            },
                            |workspace| workspace.own_home_repo(),
                        ));
                    }
                }
                if listed.len() != before {
                    row.insert("repos".into(), encode(&listed)?);
                    row.insert(REPOS_AUTO_ADDED.into(), Value::Array(auto));
                    changed.insert(index);
                }
            }
            if changed.is_empty() {
                self.work_inputs.complete(&result.requests);
                return Ok(true);
            }
            // Keep existing opaque and legacy settings in the raw registry.
            let owner = if added.is_empty() {
                None
            } else {
                let repos = next
                    .snapshot
                    .document
                    .entry("repos")
                    .or_insert_with(|| Value::Array(vec![]))
                    .as_array_mut()
                    .ok_or(CatalogError::Target)?;
                repos.extend(added.iter().map(encode).collect::<Result<Vec<_>>>()?);
                Some(OwnerCatalogDelta {
                    repos: Some(serde_json::from_value(Value::Array(repos.clone())).map_err(
                        |error| CatalogError::Invalid(format!("decode repo settings: {error}")),
                    )?),
                    collapsed_repo_groups: None,
                })
            };
            let delta = next
                .delta(changed, None, None, None, None, owner)?
                .map(Arc::new);
            if let Some(delta) = &delta {
                next.mark_row_revisions(delta);
            }
            let publication = Publication { delta, claim: None };
            disk::with_document_lock(lock, || {
                self.commit_publication(lock, deltas, next, publication)
            })?;
        }
        self.work_inputs.complete(&result.requests);
        Ok(true)
    }
}

fn encode(value: &impl serde::Serialize) -> Result<Value> {
    serde_json::to_value(value)
        .map_err(|error| CatalogError::Invalid(format!("encode discovered repos: {error}")))
}

pub(super) enum Claim {
    CreatedWorkspace,
    EditedWorkspace(String),
}

impl Claim {
    pub(super) fn from_edit(principal: &str, operation: &Mutation) -> Option<Self> {
        if principal != "local-owner" {
            return None;
        }
        match operation {
            Mutation::CreateWorkspace {
                claims_new_chats: true,
                ..
            } => Some(Self::CreatedWorkspace),
            Mutation::CommitOwnerEdit(edit) => {
                let uid = edit.claims_new_chats.as_ref()?;
                edit.workspaces
                    .iter()
                    .any(|row| &row.workspace_uid == uid)
                    .then(|| Self::EditedWorkspace(uid.clone()))
            }
            _ => None,
        }
    }
}

fn has_chats(row: &Value) -> bool {
    row["chats"]
        .as_array()
        .is_some_and(|chats| !chats.is_empty())
}

fn open_local(row: &Value) -> bool {
    super::row_is_open(row)
        && row["parked"].is_null()
        && row["done_at"].is_null()
        && row["remote_session"].is_null()
        && row["location"]["kind"].as_str() != Some("remote_agent")
}

pub(super) fn catalog_change_affects_work(
    prior: Option<&Snapshot>,
    next: Option<&Snapshot>,
    delta: Option<&Delta>,
) -> bool {
    let Some((prior, next)) = prior.zip(next) else {
        return prior.is_some() || next.is_some();
    };
    if prior.catalog_id != next.catalog_id {
        return true;
    }
    delta.is_some_and(|delta| {
        delta.order.is_some()
            || !delta.removed.is_empty()
            || delta.rows.iter().any(|change| {
                prior
                    .workspace_row(&change.workspace_uid)
                    .is_none_or(|before| {
                        [
                            "name", "dir", "repos", "home", "active", "parked", "done_at", "chats",
                            "tabs",
                        ]
                        .into_iter()
                        .any(|field| before.get(field) != change.row.get(field))
                    })
            })
    })
}

#[cfg(test)]
mod tests;
