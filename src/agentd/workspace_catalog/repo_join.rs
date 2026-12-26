//! Find joins run on the catalog writer, so eligibility, removal and the
//! resulting save use the same committed workspace document.
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    sync::Arc,
};

use gitterm_core::{
    chats::ChatIndexEntry,
    remote::catalog::{Mutation, OwnerCatalogDelta},
    state_lock::StateLock,
    tasks::TaskStore,
};
use serde_json::Value;
use tokio::sync::{broadcast, oneshot, watch};

use super::{
    CatalogChange, CatalogError, CatalogWriter, Command, Delta, Receipt, Result, Snapshot,
    WriterState,
};

#[derive(Clone)]
pub(in crate::agentd) struct Inputs {
    pub catalog: watch::Sender<()>,
    pub claims: watch::Sender<u64>,
}

impl Default for Inputs {
    fn default() -> Self {
        Self {
            catalog: watch::channel(()).0,
            claims: watch::channel(0).0,
        }
    }
}

impl CatalogWriter {
    pub(in crate::agentd) fn work_inputs(&self) -> &Inputs {
        &self.work_inputs
    }

    pub(in crate::agentd) async fn join_index_repos(
        &self,
        entries: Arc<Vec<ChatIndexEntry>>,
        tasks: Arc<TaskStore>,
        all: bool,
    ) -> Result<u64> {
        let (reply, done) = oneshot::channel();
        self.queue
            .send(Command::JoinIndexRepos(Request {
                entries,
                tasks,
                all,
                reply,
            }))
            .await
            .map_err(|_| CatalogError::Offline)?;
        done.await.map_err(|_| CatalogError::Offline)?
    }
}

pub(super) struct Request {
    entries: Arc<Vec<ChatIndexEntry>>,
    tasks: Arc<TaskStore>,
    all: bool,
    pub reply: oneshot::Sender<Result<u64>>,
}

impl WriterState {
    pub(super) fn join_index_repos(
        &mut self,
        lock: &StateLock,
        deltas: &broadcast::Sender<Arc<Delta>>,
        request: &Request,
    ) -> Result<u64> {
        self.finish_pending(lock, deltas)?;
        let seq = *self.work_inputs.claims.borrow();
        if !request.all && self.work_claims.pending.is_empty() {
            return Ok(seq);
        }
        let snapshot = self
            .published
            .borrow()
            .as_ref()
            .map_err(Clone::clone)?
            .clone();
        let file = snapshot.task_workspaces.as_ref().map_err(Clone::clone)?;
        let rows = file
            .workspaces
            .iter()
            .enumerate()
            .filter_map(|(index, row)| {
                let uid = row.workspace_uid.as_deref()?;
                (request.all || self.work_claims.pending.contains(uid))
                    .then(|| (index, row, self.work_claims.active.contains(uid)))
            });
        let joins =
            gitterm_core::workspace_repos::sync_index_repos(rows, &request.tasks, &request.entries);
        if joins.is_empty() {
            self.work_claims.pending.clear();
            return Ok(seq);
        }
        let before = file;
        let mut file = before.as_ref().clone();
        let mut changed = BTreeSet::new();
        for (index, dirs) in joins {
            file.join_discovered_repos_at(index, dirs)
                .map_err(CatalogError::Invalid)?;
            if file.workspaces[index].repos != before.workspaces[index].repos {
                changed.insert(index);
            }
        }
        if changed.is_empty() {
            self.work_claims.pending.clear();
            return Ok(seq);
        }
        let mut next = self.catalog.as_ref().map_err(Clone::clone)?.clone();
        for &index in &changed {
            next.rows()?[index]
                .as_object_mut()
                .ok_or(CatalogError::Target)?
                .insert("repos".into(), encode(&file.workspaces[index].repos)?);
        }
        // Preserve opaque fields and legacy terminal settings from existing
        // registry rows. The normalized task projection can move those settings.
        let mut original = HashMap::<_, VecDeque<_>>::new();
        for row in snapshot
            .document
            .get("repos")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let repo: gitterm_core::workspace_config::RepoConfig =
                serde_json::from_value(row.clone()).map_err(|error| {
                    CatalogError::Invalid(format!("decode repo settings: {error}"))
                })?;
            original.entry(repo.key()).or_default().push_back(repo);
        }
        for repo in &mut file.repos {
            if let Some(prior) = original.get_mut(&repo.key()).and_then(VecDeque::pop_front) {
                *repo = prior;
            }
        }
        next.snapshot
            .document
            .insert("repos".into(), encode(&file.repos)?);
        let delta = next
            .delta(
                changed,
                None,
                None,
                None,
                None,
                Some(OwnerCatalogDelta {
                    repos: Some(file.repos),
                    collapsed_repo_groups: None,
                }),
            )?
            .map(Arc::new);
        if let Some(delta) = &delta {
            next.mark_row_revisions(delta);
        }
        self.commit_change(lock, deltas, next, delta, CatalogChange::RepoJoin)?;
        self.work_claims.pending.clear();
        Ok(seq)
    }
}

fn encode(value: &impl serde::Serialize) -> Result<Value> {
    serde_json::to_value(value)
        .map_err(|error| CatalogError::Invalid(format!("encode discovered repos: {error}")))
}

#[derive(Default)]
pub(super) struct Claims {
    active: BTreeSet<String>,
    pending: BTreeSet<String>,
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

impl Claims {
    pub(super) fn accept(
        &mut self,
        claim: Option<Claim>,
        receipt: &Receipt,
        published: &watch::Sender<Result<Arc<Snapshot>>>,
        inputs: &Inputs,
    ) {
        let uid = match claim {
            Some(Claim::CreatedWorkspace) => receipt.workspace_uid.as_deref(),
            Some(Claim::EditedWorkspace(ref uid)) => Some(uid.as_str()),
            None => None,
        };
        let Some(uid) = uid else { return };
        let snapshot = published.borrow();
        let Some(row) = snapshot
            .as_ref()
            .ok()
            .and_then(|s| s.workspace_row(uid))
            .filter(|row| open_local(row))
        else {
            return;
        };
        // "Make workspace from chat" already owns its first chat. Give it
        // the one-time join on the current index without keeping a live claim.
        if (has_chats(row) || self.active.insert(uid.to_owned()))
            && self.pending.insert(uid.to_owned())
        {
            inputs.claims.send_modify(|seq| *seq += 1);
        }
    }

    pub(super) fn prune(
        &mut self,
        prior: Option<&Snapshot>,
        next: Option<&Snapshot>,
        delta: Option<&Delta>,
    ) {
        if prior.map(|s| &s.catalog_id) != next.map(|s| &s.catalog_id) {
            self.active.clear();
            self.pending.clear();
        }
        if let Some(delta) = delta {
            for uid in &delta.removed {
                self.active.remove(uid);
                self.pending.remove(uid);
            }
            for change in &delta.rows {
                if !open_local(&change.row) {
                    self.active.remove(&change.workspace_uid);
                    self.pending.remove(&change.workspace_uid);
                } else if has_chats(&change.row) {
                    self.active.remove(&change.workspace_uid);
                }
            }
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
