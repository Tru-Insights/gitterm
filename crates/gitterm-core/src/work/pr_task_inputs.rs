//! The task owner's committed input for PR attribution and worker scans.
use crate::tasks::{Delegation, DelegationChild, TaskRecord, TaskStore};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
};

pub(super) struct TaskInputs {
    pub store: Arc<TaskStore>,
    pub revision: u64,
    tasks: HashMap<String, usize>,
    task_workers: HashMap<String, BTreeSet<usize>>,
    parents: HashMap<String, BTreeMap<usize, String>>,
    pub pending_workers: BTreeSet<usize>,
    pub scan_all: bool,
}

fn task_id(delegation: &Delegation) -> Option<&str> {
    match &delegation.child {
        DelegationChild::TaskSession { task_id, .. } => Some(task_id),
        _ => None,
    }
}

impl TaskInputs {
    #[cfg(feature = "agent-host")]
    pub fn repo_join_changed(
        &self,
        store: &TaskStore,
        tasks: &[usize],
        delegations: &[usize],
    ) -> bool {
        fn task_key(task: &TaskRecord) -> (&str, &std::path::Path, Option<&std::path::Path>) {
            (
                &task.task_id,
                &task.repository.common_dir,
                task.worktree.path.as_deref(),
            )
        }
        fn delegation_key(
            delegation: &Delegation,
        ) -> (
            Option<&str>,
            Option<&std::path::Path>,
            &[std::path::PathBuf],
            Option<&str>,
        ) {
            (
                delegation.parent.chat_session_id.as_deref(),
                delegation.options.checkout.as_deref(),
                &delegation.options.add_dirs,
                task_id(delegation),
            )
        }
        // The commit observer already has the changed slots. Compare just
        // their join inputs so progress, lifecycle and handoff writes stay cheap.
        tasks
            .iter()
            .any(|&i| self.store.tasks().get(i).map(task_key) != store.tasks().get(i).map(task_key))
            || delegations.iter().any(|&i| {
                self.store.delegations().get(i).map(delegation_key)
                    != store.delegations().get(i).map(delegation_key)
            })
    }

    pub fn new(store: &TaskStore) -> Self {
        let mut this = Self {
            store: store.shared_committed_view(),
            revision: store.revision(),
            tasks: store
                .tasks()
                .iter()
                .enumerate()
                .map(|(index, task)| (task.task_id.clone(), index))
                .collect(),
            task_workers: HashMap::new(),
            parents: HashMap::new(),
            pending_workers: BTreeSet::new(),
            scan_all: true,
        };
        for (index, delegation) in store.delegations().iter().enumerate() {
            this.add_delegation(index, delegation);
        }
        this
    }

    pub fn task(&self, id: &str) -> Option<&TaskRecord> {
        self.tasks
            .get(id)
            .and_then(|index| self.store.tasks().get(*index))
    }

    pub fn parent(&self, uid: &str) -> Option<String> {
        self.parents
            .get(uid)?
            .first_key_value()
            .map(|(_, id)| id.clone())
    }

    fn add_delegation(&mut self, index: usize, delegation: &Delegation) {
        if let Some(id) = task_id(delegation) {
            self.task_workers
                .entry(id.to_owned())
                .or_default()
                .insert(index);
        }
        if let Some(id) = &delegation.parent.chat_session_id {
            self.parents
                .entry(delegation.parent.session_uid.clone())
                .or_default()
                .insert(index, id.clone());
        }
    }

    pub fn apply(&mut self, store: &TaskStore, tasks: &[usize], delegations: &[usize]) -> bool {
        let before = self.store.clone();
        let mut discovery_changed = false;
        for &index in tasks {
            let task = &store.tasks()[index];
            self.tasks.insert(task.task_id.clone(), index);
            let prior = before.tasks().get(index);
            let sessions_changed = prior.is_none_or(|prior| {
                !prior
                    .sessions
                    .iter()
                    .map(|session| (&session.task_session_id, &session.conversation))
                    .eq(task
                        .sessions
                        .iter()
                        .map(|session| (&session.task_session_id, &session.conversation)))
            });
            let workers = self.task_workers.get(&task.task_id);
            let has_workers = workers.is_some_and(|rows| !rows.is_empty());
            let branch_changed = prior.is_none_or(|prior| {
                prior.branch != task.branch
                    || prior.repository.remote_url != task.repository.remote_url
            });
            let coordinator = |task: &TaskRecord| {
                task.created_by.as_ref().is_some_and(|creator| {
                    creator.kind == crate::tasks::TaskCreatorKind::Coordinator
                        && task
                            .sessions
                            .iter()
                            .any(|session| session.conversation.is_some())
                })
            };
            let creator_changed = prior.is_none_or(|prior| prior.created_by != task.created_by);
            discovery_changed |= (has_workers && (sessions_changed || branch_changed))
                || ((coordinator(task) || prior.is_some_and(coordinator))
                    && (sessions_changed || creator_changed));
            if sessions_changed {
                self.pending_workers.extend(workers.into_iter().flatten());
            }
        }
        for &index in delegations {
            let delegation = &store.delegations()[index];
            let prior = before.delegations().get(index);
            let placement_changed = prior.is_none_or(|prior| {
                prior.parent != delegation.parent
                    || prior.child != delegation.child
                    || prior.created_at != delegation.created_at
                    || prior.brief != delegation.brief
                    || prior.kind != delegation.kind
            });
            if placement_changed {
                if let Some(prior) = prior {
                    if let Some(rows) = task_id(prior).and_then(|id| self.task_workers.get_mut(id))
                    {
                        rows.remove(&index);
                    }
                    if let Some(rows) = self.parents.get_mut(&prior.parent.session_uid) {
                        rows.remove(&index);
                    }
                }
                self.add_delegation(index, delegation);
                discovery_changed = true;
            }
            if task_id(delegation).is_some()
                && (placement_changed
                    || prior.is_some_and(|prior| {
                        prior.status != delegation.status
                            || prior.updated_at != delegation.updated_at
                    }))
            {
                self.pending_workers.insert(index);
            }
        }
        if discovery_changed {
            self.revision = store.revision();
        }
        self.store = store.shared_committed_view();
        discovery_changed
    }
}
