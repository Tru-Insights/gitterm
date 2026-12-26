//! Local-owner PR projection and bounded catch-up journal.
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex},
};
use tokio::sync::{mpsc, watch};
use tonic::Status;

use super::protocol::v6::{
    pr_change::Change, ChatFactId, PrAccount, PrChange, PrPlan, PrRevision, PrRootGroup, PrRow,
    PrWatchStatus, PrWorkspace, WatchPrsEvent, WatchPrsRequest,
};
use gitterm_core::{
    merge_plan::MergePlan,
    prs::WatchedPr,
    work::pr_watch::{FactInputs, Snapshot},
};

const HISTORY: usize = 64;
const PAGE_SIZE: usize = 200;

pub(super) struct PrStream {
    epoch: String,
    revision: watch::Sender<u64>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    rows: BTreeMap<(u8, String), Arc<Change>>,
    prs: BTreeMap<String, WatchedPr>,
    plans: BTreeMap<String, MergePlan>,
    facts: FactInputs,
    history: VecDeque<Arc<WatchPrsEvent>>,
}

impl Default for PrStream {
    fn default() -> Self {
        Self {
            epoch: uuid::Uuid::new_v4().to_string(),
            revision: watch::channel(0).0,
            state: Mutex::default(),
        }
    }
}

impl PrStream {
    #[cfg(target_os = "macos")]
    pub(super) fn work_facts_revision(&self) -> watch::Receiver<u64> {
        self.revision.subscribe()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn work_facts_changed(
        &self,
        after: u64,
        scope: &std::collections::HashSet<String>,
    ) -> bool {
        let state = self.state.lock().unwrap();
        let revision = |event: &WatchPrsEvent| event.revision.as_ref().map_or(0, |rev| rev.seq);
        state.history.front().is_some_and(|event| revision(event) > after.saturating_add(1))
            || state.history.iter().filter(|event| revision(event) > after).any(|event| {
                event.changes.iter().any(|row| {
                    matches!(&row.change, Some(Change::FactsChanged(id)) if scope.contains(&id.conversation_id))
                })
            })
    }
    pub fn publish(&self, snapshot: &Snapshot) -> Result<(), serde_json::Error> {
        let mut state = self.state.lock().unwrap();
        let mut rows = BTreeMap::new();
        let mut prs: BTreeMap<_, _> = snapshot
            .watch
            .prs
            .iter()
            .map(|(id, pr)| (id.clone(), pr))
            .collect();
        for (key, groups) in &snapshot.groups {
            let groups = groups
                .iter()
                .map(|group| PrRootGroup {
                    root: group.root.clone(),
                    title: group.title.clone(),
                    pr_ids: group
                        .prs
                        .iter()
                        .map(|pr| {
                            let id = pr.key.id();
                            prs.entry(id.clone()).or_insert(pr);
                            id
                        })
                        .collect(),
                })
                .collect();
            rows.insert(
                (1, key.clone()),
                Arc::new(Change::Workspace(PrWorkspace {
                    layout_key: key.clone(),
                    groups,
                })),
            );
        }
        let mut edited_prs = Vec::new();
        for (id, pr) in &prs {
            let key = (0, id.clone());
            let row = if state.prs.get(id) == Some(*pr) {
                state.rows[&key].clone()
            } else {
                edited_prs.push((id.clone(), (*pr).clone()));
                Arc::new(Change::Pr(PrRow {
                    repo: pr.key.repo.clone(),
                    id: id.clone(),
                    row_json: Some(serde_json::to_string(pr)?),
                }))
            };
            rows.insert(key, row);
        }
        let mut edited_plans = Vec::new();
        for (root, plan) in &snapshot.plans {
            let key = (2, root.clone());
            let row = if state.plans.get(root) == Some(plan) {
                state.rows[&key].clone()
            } else {
                edited_plans.push((root.clone(), plan.clone()));
                Arc::new(Change::Plan(PrPlan {
                    root: root.clone(),
                    plan_json: Some(serde_json::to_string(plan)?),
                }))
            };
            rows.insert(key, row);
        }
        state.prs.retain(|id, _| prs.contains_key(id));
        state.prs.extend(edited_prs);
        state
            .plans
            .retain(|root, _| snapshot.plans.contains_key(root));
        state.plans.extend(edited_plans);
        for (owner, login) in &snapshot.accounts {
            rows.insert(
                (3, owner.clone()),
                Arc::new(Change::Account(PrAccount {
                    owner: owner.clone(),
                    login: Some(login.clone()),
                })),
            );
        }
        rows.insert(
            (4, String::new()),
            Arc::new(Change::Status(PrWatchStatus {
                active_login: snapshot.logins.get(&None).cloned(),
                error: snapshot.error.clone(),
            })),
        );
        let mut changes: Vec<_> = rows
            .iter()
            .filter(|(key, row)| state.rows.get(*key) != Some(*row))
            .map(|(_, row)| (**row).clone())
            .collect();
        changes.extend(
            state
                .rows
                .iter()
                .filter(|(key, _)| !rows.contains_key(*key))
                .map(|(_, old)| match (**old).clone() {
                    Change::Pr(mut row) => {
                        row.row_json = None;
                        Change::Pr(row)
                    }
                    Change::Workspace(mut row) => {
                        row.groups.clear();
                        Change::Workspace(row)
                    }
                    Change::Plan(mut row) => {
                        row.plan_json = None;
                        Change::Plan(row)
                    }
                    Change::Account(mut row) => {
                        row.login = None;
                        Change::Account(row)
                    }
                    Change::Status(_) | Change::FactsChanged(_) => unreachable!("ephemeral PR row"),
                }),
        );
        let mut facts: Vec<_> = snapshot
            .fact_inputs
            .changed(&state.facts)
            .into_iter()
            .collect();
        facts.sort_unstable_by(|a, b| (a.0.label(), &a.1).cmp(&(b.0.label(), &b.1)));
        changes.extend(facts.into_iter().map(|(backend, id)| {
            Change::FactsChanged(ChatFactId {
                provider: backend.label().into(),
                conversation_id: id,
            })
        }));
        state.facts = snapshot.fact_inputs.clone();
        if !changes.is_empty() {
            state.rows = rows;
            let seq = *self.revision.borrow() + 1;
            state.history.push_back(Arc::new(self.event(seq, changes)));
            if state.history.len() > HISTORY {
                state.history.pop_front();
            }
            self.revision.send_replace(seq);
        }
        Ok(())
    }

    fn event(&self, seq: u64, changes: Vec<Change>) -> WatchPrsEvent {
        WatchPrsEvent {
            revision: Some(PrRevision {
                agent_epoch: self.epoch.clone(),
                seq,
            }),
            changes: changes
                .into_iter()
                .map(|change| PrChange {
                    change: Some(change),
                })
                .collect(),
            ..Default::default()
        }
    }

    fn pending(&self, cursor: Option<&PrRevision>, page_size: usize) -> Vec<Arc<WatchPrsEvent>> {
        let state = self.state.lock().unwrap();
        let seq = *self.revision.borrow();
        if let Some(cursor) =
            cursor.filter(|cursor| cursor.agent_epoch == self.epoch && cursor.seq <= seq)
        {
            if cursor.seq == seq {
                return Vec::new();
            }
            if state
                .history
                .front()
                .is_some_and(|event| event.revision.as_ref().unwrap().seq <= cursor.seq + 1)
            {
                return state
                    .history
                    .iter()
                    .filter(|event| event.revision.as_ref().unwrap().seq > cursor.seq)
                    .cloned()
                    .collect();
            }
        }
        let mut rows = state.rows.values().map(|row| (**row).clone());
        let count = state.rows.len().div_ceil(page_size).max(1);
        (0..count)
            .map(|page| {
                let mut event = self.event(seq, rows.by_ref().take(page_size).collect());
                event.reset = page == 0 && cursor.is_some();
                event.snapshot = true;
                event.last_page = page + 1 == count;
                Arc::new(event)
            })
            .collect()
    }

    pub fn watch(
        self: &Arc<Self>,
        request: WatchPrsRequest,
        stopped: tokio_util::sync::CancellationToken,
    ) -> tokio_stream::wrappers::ReceiverStream<Result<WatchPrsEvent, Status>> {
        let stream = self.clone();
        let page_size = match request.page_size {
            0 => PAGE_SIZE,
            size => (size as usize).min(PAGE_SIZE),
        };
        let mut cursor = request.resume_revision;
        let mut revision = stream.revision.subscribe();
        let (tx, rx) = mpsc::channel(1);
        tokio::spawn(async move {
            loop {
                revision.borrow_and_update();
                for event in stream.pending(cursor.as_ref(), page_size) {
                    cursor.clone_from(&event.revision);
                    tokio::select! {
                        _ = stopped.cancelled() => return,
                        sent = tx.send(Ok((*event).clone())) => {
                            if sent.is_err() { return; }
                        }
                    }
                }
                tokio::select! {
                    _ = stopped.cancelled() => break,
                    _ = tx.closed() => break,
                    result = revision.changed() => if result.is_err() { break; },
                }
            }
        });
        tokio_stream::wrappers::ReceiverStream::new(rx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitterm_core::{merge_plan::PrKey, prs::WatchedPr, work::pr_watch::PullRequestGroup};

    #[test]
    fn stage6_pr_delta_one_row_and_epoch_reset() {
        let stream = PrStream::default();
        let mut snapshot = Snapshot::default();
        let pr = WatchedPr::new(PrKey::new("owner/repo", 17));
        snapshot.watch.prs.insert(pr.key.id(), pr.clone());
        snapshot.groups.insert(
            "workspace".into(),
            vec![PullRequestGroup {
                root: "parent".into(),
                title: "Parent".into(),
                prs: vec![pr.clone()],
            }],
        );
        snapshot.logins.insert(None, "active".into());
        stream.publish(&snapshot).unwrap();
        let initial = stream.pending(None, 1);
        assert_eq!(initial.len(), 3);
        assert!(initial.last().unwrap().last_page);
        snapshot.watch.prs.get_mut(&pr.key.id()).unwrap().error = Some("offline".into());
        stream.publish(&snapshot).unwrap();
        let changes = stream.pending(initial[0].revision.as_ref(), 1);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].changes.len(), 1);
        assert!(matches!(changes[0].changes[0].change, Some(Change::Pr(_))));
        let reset = PrStream::default().pending(changes[0].revision.as_ref(), 1);
        assert!(reset[0].reset && reset[0].snapshot && reset[0].last_page);
    }

    #[test]
    fn stage6_facts_changed_scoped() {
        use gitterm_core::{
            chat_facts, chats::ChatBackend, preview::service::ServiceContext,
            work::pr_watch::LivePrs,
        };
        let root = tempfile::tempdir().unwrap();
        let dir = chat_facts::facts_dir(root.path());
        std::fs::create_dir(&dir).unwrap();
        let claude = chat_facts::facts_path(&dir, ChatBackend::Claude, "same-chat").unwrap();
        let codex = chat_facts::facts_path(&dir, ChatBackend::Codex, "same-chat").unwrap();
        std::fs::write(&claude, "{}").unwrap();
        std::fs::write(&codex, "{}").unwrap();
        let owner = LivePrs::new(
            root.path().into(),
            root.path().join("tasks.json"),
            Arc::new(ServiceContext::production(root.path(), "fixture").unwrap()),
            None,
            Arc::new(|| Err("GitHub offline".into())),
        )
        .with_catalog_source(|| Ok(Arc::new(Default::default())));
        let stream = PrStream::default();
        assert_eq!(owner.refresh().unwrap_err(), "GitHub offline");
        let snapshot = owner.snapshot();
        assert!(snapshot.index.is_empty());
        stream.publish(&snapshot).unwrap();
        let initial = stream.pending(None, 20);
        std::fs::remove_file(&codex).unwrap();
        owner.request_refresh();
        assert_eq!(owner.refresh().unwrap_err(), "GitHub offline");
        stream.publish(&owner.snapshot()).unwrap();
        let changes = stream.pending(initial[0].revision.as_ref(), 20);
        assert_eq!(
            changes[0].changes,
            vec![PrChange {
                change: Some(Change::FactsChanged(ChatFactId {
                    provider: "codex".into(),
                    conversation_id: "same-chat".into(),
                })),
            }]
        );
    }
}
