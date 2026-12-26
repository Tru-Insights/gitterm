//! Retain the rows and fact dependencies behind each workspace's bar projection.
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
};

use gitterm_core::{chats::ChatBackend, tasks::TaskStore};
use gpui::{App, Context};

use crate::{
    Shell,
    data::WorkspaceId,
    pr_live::{LivePrs, SavedFactsChange, Snapshot},
    stage4_live::Stage4Live,
    workspace_bar::{self, Colors, FactRows, SavedFacts, SavedHome},
    workspace_config::{ChatFactsSource, IcedCatalog},
};

impl Shell {
    pub(super) fn owner_saved_facts(&self, cx: &App) -> bool {
        cx.try_global::<crate::workspace_config::LiveWorkspaces>()
            .is_some_and(|live| live.0.uses_agent_catalog())
    }

    pub(super) fn queue_saved_task_changes(
        &mut self,
        next: Option<gitterm_core::remote::protocol::v6::TaskDurableChanges>,
    ) {
        match (&mut self.saved_task_changes, next) {
            (Some(Some(pending)), Some(next)) => {
                pending.tasks.extend(next.tasks);
                pending.delegations.extend(next.delegations);
            }
            (pending @ None, next) => *pending = Some(next),
            (pending, None) => *pending = Some(None),
            (Some(None), Some(_)) => {}
        }
    }

    pub(super) fn watch_saved_pr_facts(&mut self, cx: &mut Context<Self>) {
        if !self.owner_saved_facts(cx) {
            return;
        }
        let Some(live) = cx.try_global::<LivePrs>() else {
            return;
        };
        let mut updates = live.saved_facts_changes();
        cx.spawn(async move |shell, cx| {
            loop {
                let update = updates.recv().await;
                if matches!(
                    update,
                    Err(tokio::sync::broadcast::error::RecvError::Closed)
                ) {
                    break;
                }
                if shell
                    .update(cx, |shell, cx| {
                        if crate::safe_mode::active(cx) {
                            return;
                        }
                        let pending = &mut shell.saved_pr_change;
                        if let Ok(update) = update {
                            if let Some(error) = &update.error {
                                if shell.saved_pr_error.as_ref() != Some(error) {
                                    shell.saved_pr_error = Some(error.clone());
                                    shell.chrome.redraw_bar(cx);
                                }
                                return;
                            }
                            if update.reset && shell.saved_pr_error.take().is_some() {
                                shell.chrome.redraw_bar(cx);
                            }
                            pending.reset |= update.reset;
                            pending.prs.extend(update.prs.iter().cloned());
                            pending.plans.extend(update.plans.iter().cloned());
                            pending.facts.extend(update.facts.iter().cloned());
                        } else {
                            pending.reset = true;
                        }
                        shell.refresh_saved_facts(cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    pub(super) fn schedule_saved_roots(
        &mut self,
        at: Option<std::time::SystemTime>,
        cx: &mut Context<Self>,
    ) {
        if self.saved_roots_deadline.as_ref().map(|(at, _)| *at) == at {
            return;
        }
        self.saved_roots_deadline = at.map(|at| {
            let delay = at
                .duration_since(std::time::SystemTime::now())
                .unwrap_or_default();
            let timer = cx.background_executor().timer(delay);
            let task = cx.spawn(async move |shell, cx| {
                timer.await;
                let _ = shell.update(cx, |shell, cx| {
                    shell.saved_roots_deadline = None;
                    if !crate::safe_mode::active(cx) {
                        shell.refresh_saved_facts(cx);
                    }
                });
            });
            (at, task)
        });
    }
}

#[derive(Default)]
pub(super) struct Projection {
    source: Option<PathBuf>,
    dark: Option<bool>,
    inputs: HashMap<WorkspaceId, HomeInput>,
    homes: HashMap<WorkspaceId, SavedHome>,
    rows: FactRows,
    checked: HashSet<(ChatBackend, String)>,
    refs: HashMap<String, usize>,
    pending: HashSet<WorkspaceId>,
    attention: Attention,
}

#[derive(Default)]
struct Attention {
    store: Option<Arc<TaskStore>>,
    tabs: HashMap<WorkspaceId, Vec<AttentionBinding>>,
    needs_task: HashSet<String>,
    needs_parent: HashMap<String, usize>,
    counts: HashMap<WorkspaceId, usize>,
}

#[derive(PartialEq, Eq)]
struct AttentionBinding {
    task: Option<String>,
    parent: Option<String>,
}

impl Attention {
    fn project(
        &mut self,
        catalog: &IcedCatalog,
        store: &Arc<TaskStore>,
        changes: Option<&gitterm_core::remote::protocol::v6::TaskDurableChanges>,
    ) -> HashMap<WorkspaceId, usize> {
        use gitterm_core::tasks::{Delegation, DelegationStatus, TaskAttentionReason, TaskRecord};
        let task_needs = |task: &TaskRecord| {
            task.attention.reason != Some(TaskAttentionReason::Interrupted)
                && (task.attention.unread || task.attention.reason.is_some())
        };
        let worker_needs = |worker: &Delegation| {
            worker.dismissed_at.is_none()
                && matches!(
                    worker.status,
                    DelegationStatus::Completed
                        | DelegationStatus::Failed { .. }
                        | DelegationStatus::Blocked
                )
        };
        let mut tasks = HashSet::new();
        let mut parents = HashSet::new();
        let mut reset = false;
        if self
            .store
            .as_ref()
            .is_none_or(|old| old.revision() != store.revision())
        {
            if let Some((old, changes)) = self.store.as_ref().zip(changes) {
                for row in &changes.tasks {
                    if let Some(task) = store.tasks().get(row.slot as usize) {
                        let changed = if task_needs(task) {
                            self.needs_task.insert(task.task_id.clone())
                        } else {
                            self.needs_task.remove(&task.task_id)
                        };
                        if changed {
                            tasks.insert(task.task_id.clone());
                        }
                    }
                }
                // A coalesced update can include the same slot in several frames.
                let mut visited = HashSet::new();
                for row in changes
                    .delegations
                    .iter()
                    .filter(|row| visited.insert(row.slot))
                {
                    let previous = old
                        .delegations()
                        .get(row.slot as usize)
                        .filter(|worker| worker_needs(worker));
                    let next = store
                        .delegations()
                        .get(row.slot as usize)
                        .filter(|worker| worker_needs(worker));
                    let prior = previous.map(|worker| &worker.parent.session_uid);
                    let after = next.map(|worker| &worker.parent.session_uid);
                    if prior != after {
                        if let Some(prior) = prior
                            && let Some(count) = self.needs_parent.get_mut(prior)
                        {
                            *count -= 1;
                            if *count == 0 {
                                self.needs_parent.remove(prior);
                                parents.insert(prior.clone());
                            }
                        }
                        if let Some(after) = after {
                            let count = self.needs_parent.entry(after.clone()).or_default();
                            if *count == 0 {
                                parents.insert(after.clone());
                            }
                            *count += 1;
                        }
                    }
                }
            } else {
                reset = true;
                self.needs_task = store
                    .tasks()
                    .iter()
                    .filter(|task| task_needs(task))
                    .map(|task| task.task_id.clone())
                    .collect();
                self.needs_parent.clear();
                for worker in store
                    .delegations()
                    .iter()
                    .filter(|worker| worker_needs(worker))
                {
                    *self
                        .needs_parent
                        .entry(worker.parent.session_uid.clone())
                        .or_default() += 1;
                }
            }
            self.store = Some(store.clone());
        }
        let tabs: HashMap<_, _> = catalog
            .open()
            .filter(|(_, row)| row.active)
            .map(|(workspace, row)| {
                (
                    workspace,
                    row.tabs
                        .iter()
                        .map(|tab| AttentionBinding {
                            task: tab.task_id.clone(),
                            parent: tab.session_uid.clone(),
                        })
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        self.counts.retain(|id, _| tabs.contains_key(id));
        for (&id, tabs) in &tabs {
            if reset
                || self.tabs.get(&id) != Some(tabs)
                || tabs.iter().any(|AttentionBinding { task, parent }| {
                    task.as_ref().is_some_and(|id| tasks.contains(id))
                        || parent.as_ref().is_some_and(|id| parents.contains(id))
                })
            {
                let count = tabs
                    .iter()
                    .filter(|AttentionBinding { task, parent }| {
                        task.as_ref().is_some_and(|id| self.needs_task.contains(id))
                            || parent
                                .as_ref()
                                .is_some_and(|id| self.needs_parent.contains_key(id))
                    })
                    .count();
                if count == 0 {
                    self.counts.remove(&id);
                } else {
                    self.counts.insert(id, count);
                }
            }
        }
        self.tabs = tabs;
        self.counts.clone()
    }
}

#[derive(PartialEq, Eq)]
struct HomeInput {
    name: String,
    active: bool,
    roots: Vec<String>,
}

pub(super) struct Inputs<'a> {
    pub(super) catalog: &'a IcedCatalog,
    pub(super) roots: &'a HashMap<WorkspaceId, Vec<String>>,
    pub(super) colors: Colors,
    pub(super) dark: bool,
    pub(super) tasks: &'a Arc<TaskStore>,
    pub(super) task_changes: Option<&'a gitterm_core::remote::protocol::v6::TaskDurableChanges>,
    pub(super) prs: Option<&'a LivePrs>,
    pub(super) facts: &'a ChatFactsSource,
    pub(super) connections: Option<&'a Stage4Live>,
    pub(super) change: SavedFactsChange,
}

impl Projection {
    pub(super) fn project(&mut self, input: Inputs<'_>) -> anyhow::Result<SavedFacts> {
        let Inputs {
            catalog,
            roots,
            colors,
            dark,
            tasks,
            task_changes,
            prs,
            facts,
            connections,
            change,
        } = input;
        if self.source.as_ref() != Some(&catalog.source) {
            *self = Self::default();
            self.source = Some(catalog.source.clone());
        }
        let theme_changed = self.dark.replace(dark) != Some(dark);
        let homes: HashMap<_, _> = catalog
            .all()
            .filter_map(|(id, row)| {
                let extra = roots.get(&id).map_or(&[][..], Vec::as_slice);
                let roots = SavedFacts::home_roots(id, row, extra)?;
                Some((
                    id,
                    HomeInput {
                        name: row.name.clone(),
                        active: row.active,
                        roots,
                    },
                ))
            })
            .collect();
        let removed: Vec<_> = self
            .homes
            .keys()
            .copied()
            .filter(|id| !homes.contains_key(id))
            .collect();
        for id in removed {
            let old = self.homes.remove(&id).expect("saved home present");
            self.release(&old.chats);
            self.pending.remove(&id);
        }
        self.pending.retain(|id| homes.contains_key(id));
        let changed_facts: HashSet<_> = change.facts.iter().map(|(_, id)| id.as_str()).collect();
        for (&id, new) in &homes {
            if change.reset
                || theme_changed
                || self.inputs.get(&id) != Some(new)
                || self.homes.get(&id).is_some_and(|home| {
                    !home.prs.is_disjoint(&change.prs)
                        || !home.roots.is_disjoint(&change.plans)
                        || changed_facts.iter().any(|id| home.chats.contains(*id))
                })
            {
                self.pending.insert(id);
            }
        }
        self.inputs = homes;
        if change.reset {
            self.rows.clear();
            self.checked.clear();
        } else {
            for key in change.facts {
                self.rows.remove(&key);
                self.checked.remove(&key);
            }
        }
        let pending: Vec<_> = self.pending.iter().copied().collect();
        let roots: Vec<_> = pending
            .iter()
            .flat_map(|id| self.inputs[id].roots.iter().cloned())
            .collect();
        self.load_trees(roots, facts).map_err(anyhow::Error::msg)?;
        let replacements = |snapshot: &Snapshot| {
            pending
                .into_iter()
                .map(|id| {
                    let row = catalog.get(id).expect("current home exists");
                    let home = workspace_bar::project_home(
                        id,
                        row,
                        self.inputs[&id].roots.clone(),
                        colors,
                        &self.rows,
                        snapshot,
                    );
                    (id, home)
                })
                .collect::<Vec<_>>()
        };
        let replacements = if let Some(prs) = prs {
            prs.read(replacements)
        } else {
            replacements(&Snapshot::default())
        };
        let mut unused = Vec::new();
        for (id, home) in replacements {
            for key in &home.chats {
                *self.refs.entry(key.clone()).or_default() += 1;
            }
            unused.extend(self.homes.insert(id, home));
        }
        for old in unused {
            self.release(&old.chats);
        }
        self.pending.clear();
        let counts = self.attention.project(catalog, tasks, task_changes);
        Ok(SavedFacts::assemble(
            catalog,
            colors,
            counts,
            &self.homes,
            connections,
        ))
    }

    fn release(&mut self, chats: &HashSet<String>) {
        for id in chats {
            let count = self.refs.get_mut(id).expect("saved home reference");
            *count -= 1;
            if *count == 0 {
                self.refs.remove(id);
                for backend in ChatBackend::ALL {
                    self.checked.remove(&(backend, id.clone()));
                    self.rows.remove(&(backend, id.clone()));
                }
            }
        }
    }

    fn load_trees(
        &mut self,
        mut pending: Vec<String>,
        facts: &ChatFactsSource,
    ) -> Result<(), String> {
        let mut seen = HashSet::new();
        while !pending.is_empty() {
            pending.retain(|id| seen.insert(id.clone()));
            let unchecked: Vec<_> = pending
                .iter()
                .flat_map(|id| {
                    ChatBackend::ALL
                        .into_iter()
                        .map(move |backend| (backend, id.clone()))
                })
                .filter(|key| !self.checked.contains(key))
                .collect();
            for batch in unchecked.chunks(500) {
                let rows = facts.read(batch.iter().cloned())?;
                self.checked.extend(batch.iter().cloned());
                self.rows.extend(rows);
            }
            let current = std::mem::take(&mut pending);
            for id in current {
                for backend in ChatBackend::ALL {
                    if let Some(row) = self.rows.get(&(backend, id.clone())) {
                        pending.extend(
                            row.facts
                                .children
                                .iter()
                                .map(|child| child.session_id.clone()),
                        );
                    }
                }
            }
        }
        Ok(())
    }
}

pub(super) struct RosterDelta {
    pub(super) tasks: Vec<(usize, gitterm_core::tasks::TaskRecord, Vec<WorkspaceId>)>,
    pub(super) delegations: Vec<(usize, gitterm_core::tasks::Delegation)>,
}

pub(super) enum RosterUpdate {
    Complete(crate::data::RosterFacts),
    Delta(RosterDelta),
}

impl RosterDelta {
    pub(super) fn prepare(
        catalog: &IcedCatalog,
        store: &TaskStore,
        changes: gitterm_core::remote::protocol::v6::TaskDurableChanges,
    ) -> Option<Self> {
        let mut paths = crate::data::CanonicalPathMemo::default();
        let mut tasks = Vec::new();
        let mut delegations = Vec::new();
        for row in changes.tasks {
            let slot = usize::try_from(row.slot).ok()?;
            let task = store
                .tasks()
                .get(slot)
                .filter(|task| task.task_id == row.id)?;
            let workspaces = catalog
                .open()
                .filter_map(|(id, row)| {
                    crate::data::task_in_workspace(task, row, &mut paths).then_some(id)
                })
                .collect();
            tasks.push((slot, task.clone(), workspaces));
        }
        for row in changes.delegations {
            let slot = usize::try_from(row.slot).ok()?;
            let worker = store
                .delegations()
                .get(slot)
                .filter(|worker| worker.delegation_id == row.id)?;
            delegations.push((slot, worker.clone()));
        }
        Some(Self { tasks, delegations })
    }

    pub(super) fn apply(self, roster: &mut crate::data::RosterFacts) -> bool {
        let mut changed = false;
        for (slot, task, members) in self.tasks {
            if let Some(old) = roster.tasks.get_mut(slot) {
                if *old != task {
                    *old = task.clone();
                    changed = true;
                }
            } else if slot == roster.tasks.len() {
                roster.tasks.push(task.clone());
                changed = true;
            }
            for (id, current) in &mut roster.workspace_tasks {
                changed |= if members.contains(id) {
                    current.insert(task.task_id.clone())
                } else {
                    current.remove(&task.task_id)
                };
            }
        }
        for (slot, worker) in self.delegations {
            if slot == roster.workers.len() {
                roster.workers.insert(0, worker);
                changed = true;
            } else if let Some(at) = roster.workers.len().checked_sub(slot + 1)
                && roster.workers[at] != worker
            {
                roster.workers[at] = worker;
                changed = true;
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitterm_core::{
        chat_facts::{ChatChild, ChatFacts, ChildKind},
        remote::client::{ChatFact, ChatFactId},
        remote::task_host_link::Hello,
        workspace_config::{WorkspacesFile, initial_workspace},
    };
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Facts {
        by_id: Mutex<HashMap<String, ChatFacts>>,
        reads: Mutex<Vec<Vec<String>>>,
    }

    impl crate::local_agent::LocalAgentLink for Facts {
        fn connect(&self, _: Hello) -> Result<crate::local_agent::Connection, String> {
            Err("fixture only supplies facts".into())
        }

        fn list_chat_facts(&self, ids: Vec<ChatFactId>) -> Result<Vec<ChatFact>, String> {
            self.reads
                .lock()
                .unwrap()
                .push(ids.iter().map(|id| id.conversation_id.clone()).collect());
            let facts = self.by_id.lock().unwrap();
            Ok(ids
                .into_iter()
                .filter(|id| id.provider == "claude")
                .filter_map(|id| {
                    let value = facts.get(&id.conversation_id)?;
                    Some(ChatFact {
                        chat_id: Some(id),
                        facts_json: serde_json::to_string(value).unwrap(),
                        ..Default::default()
                    })
                })
                .collect())
        }
    }

    #[test]
    fn facts_only_child_reads_one_qualified_row_and_discovers_new_children() {
        let fixture = Arc::new(Facts::default());
        let workspace = |index| {
            let mut row =
                initial_workspace(std::path::Path::new(&format!("/fixture/workspace-{index}")));
            row.active = true;
            row.chats.push(format!("chat-{index}"));
            row
        };
        let catalog = IcedCatalog::from_document(
            std::path::Path::new("/fixture"),
            WorkspacesFile {
                workspaces: (0..40).map(workspace).collect(),
                ..Default::default()
            },
        );
        let child = |id: &str| ChatChild {
            session_id: id.into(),
            kind: ChildKind::Subagent,
            extra: Default::default(),
            delegation_id: None,
            task_id: None,
            title: None,
        };
        fixture.by_id.lock().unwrap().insert(
            "chat-0".into(),
            ChatFacts {
                children: vec![child("fixture-child")],
                ..Default::default()
            },
        );
        let parent = catalog.open().next().unwrap().0;
        let facts = ChatFactsSource::Agent(Ok(fixture.clone()));
        let tasks = Arc::new(TaskStore::empty_read_only());
        let roots = HashMap::new();
        let inputs = |change| Inputs {
            catalog: &catalog,
            roots: &roots,
            colors: Colors::new(true),
            dark: true,
            tasks: &tasks,
            task_changes: None,
            prs: None,
            facts: &facts,
            connections: None,
            change,
        };
        let mut projection = Projection::default();
        projection
            .project(inputs(SavedFactsChange::default()))
            .unwrap();
        assert_eq!(projection.homes.len(), 40);
        assert!(projection.homes[&parent].chats.contains("fixture-child"));
        fixture.reads.lock().unwrap().clear();
        fixture.by_id.lock().unwrap().insert(
            "fixture-child".into(),
            ChatFacts {
                children: vec![child("fixture-grandchild")],
                ..Default::default()
            },
        );
        projection
            .project(inputs(SavedFactsChange {
                facts: HashSet::from([(ChatBackend::Claude, "fixture-child".into())]),
                ..Default::default()
            }))
            .unwrap();
        assert!(
            projection.homes[&parent]
                .chats
                .contains("fixture-grandchild")
        );
        let reads = fixture.reads.lock().unwrap();
        assert_eq!(
            reads.as_slice(),
            &[
                vec!["fixture-child".to_owned()],
                vec!["fixture-grandchild".to_owned(); ChatBackend::ALL.len()],
            ]
        );
    }
}
