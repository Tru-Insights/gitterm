use std::{
    collections::{BTreeMap, VecDeque},
    sync::Mutex,
};

use gitterm_core::tasks::TaskStore;

use crate::agentd::protocol::v6::{TaskDurableChanges, TaskStoreRow};

#[derive(Default)]
pub(super) struct Changes(Mutex<Journal>);

#[derive(Default)]
struct Journal {
    revision: u64,
    commits: VecDeque<Commit>,
}

struct Commit {
    from: u64,
    to: u64,
    tasks: Vec<TaskStoreRow>,
    delegations: Vec<TaskStoreRow>,
}

impl Changes {
    pub(super) fn seed(&self, revision: u64) {
        *self.0.lock().unwrap() = Journal {
            revision,
            commits: VecDeque::new(),
        };
    }

    pub(super) fn committed(&self, store: &TaskStore, tasks: &[usize], delegations: &[usize]) {
        let row = |slot, id: &str| TaskStoreRow {
            slot: slot as u64,
            id: id.into(),
        };
        let mut journal = self.0.lock().unwrap();
        let from = std::mem::replace(&mut journal.revision, store.revision());
        journal.commits.push_back(Commit {
            from,
            to: store.revision(),
            tasks: tasks
                .iter()
                .filter_map(|&slot| store.tasks().get(slot).map(|task| row(slot, &task.task_id)))
                .collect(),
            delegations: delegations
                .iter()
                .filter_map(|&slot| {
                    store
                        .delegations()
                        .get(slot)
                        .map(|worker| row(slot, &worker.delegation_id))
                })
                .collect(),
        });
        if journal.commits.len() > 64 {
            journal.commits.pop_front();
        }
    }

    pub(super) fn since(&self, from: u64, to: u64) -> Option<TaskDurableChanges> {
        if from == to {
            return None;
        }
        let journal = self.0.lock().unwrap();
        let start = journal
            .commits
            .iter()
            .position(|commit| commit.from == from)?;
        let mut seen = from;
        let mut tasks = BTreeMap::new();
        let mut delegations = BTreeMap::new();
        for commit in journal.commits.iter().skip(start) {
            if commit.from != seen || commit.to > to {
                return None;
            }
            tasks.extend(commit.tasks.iter().map(|row| (row.slot, row)));
            delegations.extend(commit.delegations.iter().map(|row| (row.slot, row)));
            seen = commit.to;
            if seen == to {
                return Some(TaskDurableChanges {
                    tasks: tasks.into_values().cloned().collect(),
                    delegations: delegations.into_values().cloned().collect(),
                });
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_changes_coalesce_by_slot_and_seed_on_a_revision_gap() {
        let row = |slot, id: &str| TaskStoreRow {
            slot,
            id: id.into(),
        };
        let changes = Changes(Mutex::new(Journal {
            revision: 9,
            commits: VecDeque::from([
                Commit {
                    from: 3,
                    to: 5,
                    tasks: vec![row(2, "task-b")],
                    delegations: vec![row(0, "worker")],
                },
                Commit {
                    from: 5,
                    to: 9,
                    tasks: vec![row(0, "task-a"), row(2, "task-b")],
                    delegations: vec![],
                },
            ]),
        }));
        let update = changes.since(3, 9).unwrap();
        assert_eq!(update.tasks, vec![row(0, "task-a"), row(2, "task-b")]);
        assert_eq!(update.delegations, vec![row(0, "worker")]);
        assert!(changes.since(2, 9).is_none());
        assert!(changes.since(5, 5).is_none());
        assert!(changes.since(3, 8).is_none());
    }
}
