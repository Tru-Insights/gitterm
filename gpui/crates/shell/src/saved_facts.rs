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
    workspace_bar::{self, Colors, FactRows, SavedFacts, SavedHome, SavedParked},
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
    lists: ListRows,
    catalog_key: Option<crate::workspace_config::SavedCatalogKey>,
}

#[derive(Default)]
pub(super) struct ListRows {
    ready_by_workspace: HashMap<WorkspaceId, Arc<crate::park_sheet::ReadyGroup>>,
    parked_by_workspace: HashMap<WorkspaceId, Arc<SavedParked>>,
    pub(super) ready: Arc<[Arc<crate::park_sheet::ReadyGroup>]>,
    pub(super) parked: Arc<[Arc<SavedParked>]>,
    #[cfg(test)]
    rebuilt: usize,
}

impl ListRows {
    pub(super) fn initial(
        catalog: &IcedCatalog,
        colors: Colors,
        homes: &HashMap<WorkspaceId, SavedHome>,
    ) -> Self {
        let mut rows = Self::default();
        rows.update(
            catalog,
            colors,
            homes,
            catalog.all().map(|(id, _)| id),
            true,
        );
        rows
    }

    fn update(
        &mut self,
        catalog: &IcedCatalog,
        colors: Colors,
        homes: &HashMap<WorkspaceId, SavedHome>,
        changed: impl Iterator<Item = WorkspaceId>,
        structure_changed: bool,
    ) {
        let mut ready_changed = structure_changed;
        let mut parked_changed = structure_changed;
        if structure_changed {
            self.ready_by_workspace
                .retain(|id, _| catalog.get(*id).is_some());
            self.parked_by_workspace
                .retain(|id, _| catalog.get(*id).is_some());
        }
        for id in changed {
            let home = homes.get(&id);
            let group = home.and_then(|home| home.group.as_ref());
            if self.ready_by_workspace.get(&id) != group {
                ready_changed = true;
                if let Some(group) = group {
                    self.ready_by_workspace.insert(id, group.clone());
                    #[cfg(test)]
                    {
                        self.rebuilt += 1;
                    }
                } else {
                    self.ready_by_workspace.remove(&id);
                }
            }
            let Some(row) = catalog.get(id).filter(|row| row.is_parked()) else {
                parked_changed |= self.parked_by_workspace.remove(&id).is_some();
                continue;
            };
            let color = colors.workspace(row.color);
            let news = home.and_then(|home| home.parked_news.as_ref());
            if self.parked_by_workspace.get(&id).is_some_and(|old| {
                old.key.name == row.name
                    && old.key.dir == row.dir
                    && old.color == color
                    && old.chats == row.chats.len()
                    && old.news.as_ref() == news
                    && match (&old.info, &row.parked) {
                        (Some(old), Some(parked)) => {
                            old.note == parked.note.trim() && old.parked_at == parked.parked_at
                        }
                        (None, None) => true,
                        _ => false,
                    }
            }) {
                continue;
            }
            let row = SavedParked {
                workspace: id,
                key: gitterm_core::park::Key {
                    name: row.name.clone(),
                    dir: row.dir.clone(),
                },
                color,
                chats: row.chats.len(),
                info: row.parked.as_ref().map(|parked| {
                    gitterm_core::park::Info::new(&parked.note, parked.parked_at.clone())
                }),
                news: news.cloned(),
            };
            self.parked_by_workspace.insert(id, Arc::new(row));
            parked_changed = true;
            #[cfg(test)]
            {
                self.rebuilt += 1;
            }
        }
        if ready_changed {
            let ordered: Vec<_> = catalog
                .all()
                .filter_map(|(id, _)| self.ready_by_workspace.get(&id).cloned())
                .collect();
            if self.ready.as_ref() != ordered {
                self.ready = ordered.into();
            }
        }
        if parked_changed {
            let mut ordered: Vec<_> = catalog
                .closed_rows()
                .filter_map(|(id, _)| self.parked_by_workspace.get(&id).cloned())
                .collect();
            ordered.sort_by_key(|row| {
                std::cmp::Reverse(
                    row.info
                        .as_ref()
                        .and_then(|p| gitterm_core::work::summary::parse_stamp(&p.parked_at)),
                )
            });
            if self.parked.as_ref() != ordered {
                self.parked = ordered.into();
            }
        }
    }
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
            let delta = self.store.as_ref().zip(changes).filter(|(old, changes)| {
                old.tasks().len() <= store.tasks().len()
                    && old.delegations().len() <= store.delegations().len()
                    && changes.tasks.iter().all(|row| {
                        usize::try_from(row.slot).ok().is_some_and(|slot| {
                            store
                                .tasks()
                                .get(slot)
                                .is_some_and(|task| task.task_id == row.id)
                                && old
                                    .tasks()
                                    .get(slot)
                                    .is_none_or(|task| task.task_id == row.id)
                        })
                    })
                    && changes.delegations.iter().all(|row| {
                        usize::try_from(row.slot).ok().is_some_and(|slot| {
                            store
                                .delegations()
                                .get(slot)
                                .is_some_and(|worker| worker.delegation_id == row.id)
                                && old
                                    .delegations()
                                    .get(slot)
                                    .is_none_or(|worker| worker.delegation_id == row.id)
                        })
                    })
            });
            if let Some((old, changes)) = delta {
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
        let key = catalog.saved_key();
        let structure_changed = self.catalog_key.as_ref() != Some(&key) || theme_changed;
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
                .iter()
                .copied()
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
        if structure_changed {
            self.lists.update(
                catalog,
                colors,
                &self.homes,
                catalog.all().map(|(id, _)| id),
                true,
            );
        } else {
            self.lists
                .update(catalog, colors, &self.homes, pending.into_iter(), false);
        }
        self.catalog_key = Some(key);
        let counts = self.attention.project(catalog, tasks, task_changes);
        Ok(SavedFacts::assemble(
            catalog,
            colors,
            counts,
            &self.homes,
            connections,
            Some(&self.lists),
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
        keys: Option<&gitterm_core::desktop_store::RepoKeys>,
    ) -> Option<Self> {
        let mut paths = crate::data::CanonicalPathMemo::new(keys);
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
        if changed {
            roster.task_revision = Default::default();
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
    fn saved_facts_mutations_at_workspace_and_task_scale() {
        use gitterm_core::{
            chat_facts::PrRef,
            prs::{NewsItem, NewsKind, WatchedPr},
            remote::protocol::v6::{TaskDurableChanges, TaskStoreRow},
            tasks::{TaskStoreDocument, WorkspaceLocationIdentity},
            workspace_config::ParkedInfo,
        };
        use std::time::Instant;

        let root = tempfile::tempdir().unwrap();
        let mut file = WorkspacesFile::default();
        for index in 0..40 {
            let dir = root.path().join(format!("workspace-{index}"));
            std::fs::create_dir(&dir).unwrap();
            let mut workspace = initial_workspace(&dir);
            workspace.workspace_uid = Some(format!("workspace-{index}"));
            workspace.active = index < 20;
            workspace.chats.push(format!("chat-{index}"));
            if workspace.active {
                for pane in 0..if index == 0 { 14 } else { 3 } {
                    workspace.tabs.push(
                        serde_json::from_value(serde_json::json!({
                            "dir": dir,
                            "session_uid": format!("pane-{index}-{pane}"),
                            "task_id": format!("fixture-task-{index}")
                        }))
                        .unwrap(),
                    );
                }
            } else {
                workspace.parked = Some(ParkedInfo {
                    note: "Fixture park".into(),
                    parked_at: "2026-01-01T00:00:00Z".into(),
                });
            }
            file.workspaces.push(workspace);
        }
        let path = root.path().join("tasks.json");
        let tasks: Vec<_> = (0..1000)
            .map(|index| {
                let mut task = crate::tasks::fixture_task(
                    &format!("fixture-task-{index}"),
                    "Fixture task",
                    &format!("task/{index}"),
                );
                task.workspace.location = WorkspaceLocationIdentity::Local {
                    directory: root.path().join(format!("workspace-{}", index % 20)),
                };
                task
            })
            .collect();
        std::fs::write(
            &path,
            serde_json::to_vec(&TaskStoreDocument {
                tasks,
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();
        let mut store = TaskStore::load(path).unwrap();
        let catalog = IcedCatalog::from_document(root.path(), file.clone());
        let fixture = Arc::new(Facts::default());
        let facts = ChatFactsSource::Agent(Ok(fixture.clone()));
        let reference = PrRef {
            extra: Default::default(),
            repo: "example/fixture".into(),
            number: 1,
            url: "https://github.com/example/fixture/pull/1".into(),
        };
        let mut pr = WatchedPr::new(reference.key());
        pr.news.push(NewsItem {
            key: "fixture-news".into(),
            kind: NewsKind::NewActivity,
            text: "Fixture activity".into(),
            at: "2026-01-01T00:00:00Z".into(),
            dismissed: false,
            told: false,
            approvals_only: false,
        });
        let mut snapshot = Snapshot::default();
        snapshot.watch.prs.insert(pr.key.id(), pr);
        let prs = LivePrs::from_snapshot(snapshot);
        let roots = HashMap::new();
        let mut projection = Projection::default();
        let mut cache = workspace_bar::SavedFactsCache::default();
        let mut sample = |label,
                          catalog: &IcedCatalog,
                          store: &TaskStore,
                          delta: Option<&TaskDurableChanges>,
                          change| {
            let ui_start = Instant::now();
            let key = Shell::saved_facts_catalog_key(catalog);
            let prepare = ui_start.elapsed();
            let start = Instant::now();
            let view = store.shared_committed_view();
            let rows_before = projection.lists.rebuilt;
            let result = projection
                .project(Inputs {
                    catalog,
                    roots: &roots,
                    colors: Colors::new(true),
                    dark: true,
                    tasks: &view,
                    task_changes: delta,
                    prs: Some(&prs),
                    facts: &facts,
                    connections: None,
                    change,
                })
                .unwrap();
            if label == "catalog" {
                std::hint::black_box(crate::data::RosterFacts::from_store(catalog, store, None));
            } else if let Some(delta) = delta {
                std::hint::black_box(
                    RosterDelta::prepare(catalog, store, delta.clone(), None).unwrap(),
                );
            }
            let background = start.elapsed();
            let rebuilt = projection.lists.rebuilt - rows_before;
            if label != "seed" {
                assert_eq!(rebuilt, usize::from(label != "task"));
            }
            let previous = cache.shared_snapshot();
            let publish = Instant::now();
            assert_eq!(key, Shell::saved_facts_catalog_key(catalog));
            let changed = result != *previous;
            cache.replace(result);
            eprintln!(
                "saved facts {label}: UI ingress + apply {:?}, background {background:?}, projection changed {changed}",
                prepare + publish.elapsed()
            );
            (previous, cache.shared_snapshot())
        };
        sample("seed", &catalog, &store, None, SavedFactsChange::default());
        file.workspaces[20].name = "Renamed fixture park".into();
        let catalog =
            IcedCatalog::from_document_after(root.path(), file, Some(&catalog), None, None);
        let (before, after) = sample(
            "catalog",
            &catalog,
            &store,
            None,
            SavedFactsChange::default(),
        );
        assert_eq!(
            before
                .parked_rows
                .iter()
                .zip(after.parked_rows.iter())
                .filter(|(a, b)| a != b)
                .count(),
            1
        );
        assert!(
            before.same_bar(&after),
            "a parked rename does not change the bar"
        );

        let mut task = store.tasks()[0].clone();
        task.attention.unread = true;
        store.replace(task).unwrap();
        let delta = TaskDurableChanges {
            tasks: vec![TaskStoreRow {
                slot: 0,
                id: "fixture-task-0".into(),
            }],
            delegations: vec![],
        };
        let (before, after) = sample(
            "task",
            &catalog,
            &store,
            Some(&delta),
            SavedFactsChange::default(),
        );
        assert!(Arc::ptr_eq(&before.parked_rows, &after.parked_rows));
        assert_eq!(after.attention_counts.len(), 1);
        assert!(
            !before.same_bar(&after),
            "task attention changes its bar chip"
        );

        fixture.by_id.lock().unwrap().insert(
            "chat-0".into(),
            ChatFacts {
                prs: vec![reference],
                ..Default::default()
            },
        );
        let (before, after) = sample(
            "fact",
            &catalog,
            &store,
            None,
            SavedFactsChange {
                facts: HashSet::from([(ChatBackend::Claude, "chat-0".into())]),
                ..Default::default()
            },
        );
        assert!(Arc::ptr_eq(&before.parked_rows, &after.parked_rows));
        assert_eq!(after.ready_groups.len(), 1);
        assert_eq!(after.news.len(), 1);
        assert!(!before.same_bar(&after), "new PR news changes the bar");
    }

    #[test]
    fn attention_rebuilds_when_a_durable_slot_names_another_task() {
        use gitterm_core::{
            remote::protocol::v6::{TaskDurableChanges, TaskStoreRow},
            tasks::TaskStoreDocument,
        };
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("tasks.json");
        let mut task = crate::tasks::fixture_task("fixture-task", "Fixture", "task/fixture");
        task.attention.unread = true;
        let mut row = initial_workspace(root.path());
        row.active = true;
        row.tabs.push(
            serde_json::from_value(serde_json::json!({
                "dir": root.path(), "task_id": "fixture-task"
            }))
            .unwrap(),
        );
        let catalog = IcedCatalog::from_document(
            root.path(),
            WorkspacesFile {
                workspaces: vec![row],
                ..Default::default()
            },
        );
        std::fs::write(
            &path,
            serde_json::to_vec(&TaskStoreDocument {
                tasks: vec![task.clone()],
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();
        let mut store = TaskStore::load(path).unwrap();
        let mut projection = Attention::default();
        let workspace = catalog.open().next().unwrap().0;
        assert_eq!(
            projection.project(&catalog, &store.shared_committed_view(), None)[&workspace],
            1
        );
        task.attention.unread = false;
        store.replace(task).unwrap();
        let stale = TaskDurableChanges {
            tasks: vec![TaskStoreRow {
                slot: 1,
                id: "fixture-task".into(),
            }],
            delegations: vec![],
        };
        assert!(
            projection
                .project(&catalog, &store.shared_committed_view(), Some(&stale))
                .is_empty()
        );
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
