use gitterm_core::{
    work::state::{VISIBLE_POLL, VISIBLE_SLOW_POLL},
    workspace_overview::REFRESH_DEADLINE,
};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, Weak},
};
use tokio::{
    sync::{mpsc, watch},
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use tonic::Status;

use super::{
    checkout::{Feeds, HISTORY_LIMIT},
    job, pb,
    reads::branch_status,
};
use pb::{RepoBranchesEvent, RepoCursor, RepoWatchBranch, RepoWorkBranch};

#[derive(Hash, PartialEq, Eq)]
struct Key {
    workspace: String,
    branches: Vec<(String, Option<String>)>,
}

#[derive(Default)]
pub(super) struct BranchFeeds(Mutex<HashMap<Arc<Key>, Weak<BranchFeed>>>);

#[derive(Default)]
struct Published {
    snapshot: Option<Arc<RepoBranchesEvent>>,
    history: VecDeque<(u64, Arc<RepoBranchesEvent>)>,
}

pub(super) struct BranchFeed {
    cancel: CancellationToken,
    published: Arc<Mutex<Published>>,
    ready: watch::Receiver<u64>,
}

impl Drop for BranchFeed {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl BranchFeeds {
    pub(super) fn review_snapshot(
        &self,
        workspace: &str,
        cursor: Option<&RepoCursor>,
    ) -> Option<Arc<RepoBranchesEvent>> {
        let cursor = cursor?;
        let registry = self.0.lock().unwrap();
        registry
            .iter()
            .filter(|(key, _)| key.workspace == workspace)
            .filter_map(|(_, feed)| feed.upgrade())
            .find_map(|feed| {
                let published = feed.published.lock().unwrap();
                let current = published.snapshot.as_ref()?;
                (current.cursor.as_ref() == Some(cursor)
                    || published.history.iter().any(|(from, event)| {
                        event.cursor.as_ref().is_some_and(|revision| {
                            revision.agent_epoch == cursor.agent_epoch && *from == cursor.seq
                        })
                    }))
                .then(|| current.clone())
            })
    }

    pub fn subscribe(
        &self,
        feeds: Arc<Feeds>,
        workspace: String,
        branches: Vec<RepoWatchBranch>,
    ) -> Arc<BranchFeed> {
        let key = Arc::new(Key {
            workspace,
            branches: branches
                .iter()
                .map(|branch| (branch.checkout.clone(), branch.task_base.clone()))
                .collect(),
        });
        let mut registry = self.0.lock().unwrap();
        if let Some(active) = registry.get(&key).and_then(Weak::upgrade) {
            return active;
        }
        let (updates, ready) = watch::channel(0);
        let published = Arc::new(Mutex::new(Published::default()));
        let active = Arc::new(BranchFeed {
            cancel: CancellationToken::new(),
            published: published.clone(),
            ready,
        });
        let weak = Arc::downgrade(&active);
        registry.insert(key.clone(), weak.clone());
        let cancel = active.cancel.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = cancel.cancelled() => {}
                () = collect(&feeds, &branches, published, updates) => {}
            }
            let mut registry = feeds.branches.0.lock().unwrap();
            if registry
                .get(&key)
                .is_some_and(|latest| latest.ptr_eq(&weak))
            {
                registry.remove(&key);
            }
        });
        active
    }
}

impl BranchFeed {
    pub async fn stream(
        self: Arc<Self>,
        tx: mpsc::Sender<Result<RepoBranchesEvent, Status>>,
        mut cursor: Option<RepoCursor>,
    ) -> Result<(), Status> {
        let mut ready = self.ready.clone();
        loop {
            ready.borrow_and_update();
            let next = self.published.lock().unwrap().next(cursor.as_ref());
            if let Some((next, reset)) = next {
                let value = job(move || {
                    let mut value = (*next).clone();
                    value.reset = reset;
                    Ok(value)
                })
                .await?;
                cursor = value.cursor.clone();
                if tx.send(Ok(value)).await.is_err() {
                    return Ok(());
                }
            } else if ready.changed().await.is_err() {
                return Err(Status::unavailable("Repo branch collection stopped"));
            }
        }
    }
}

impl Published {
    fn next(&self, cursor: Option<&RepoCursor>) -> Option<(Arc<RepoBranchesEvent>, bool)> {
        let snapshot = self.snapshot.as_ref()?;
        let Some(cursor) = cursor else {
            return Some((snapshot.clone(), false));
        };
        if snapshot.cursor.as_ref() == Some(cursor) {
            return None;
        }
        if snapshot
            .cursor
            .as_ref()
            .is_some_and(|current| current.agent_epoch == cursor.agent_epoch)
        {
            if let Some((_, event)) = self.history.iter().find(|(prior, _)| *prior == cursor.seq) {
                return Some((event.clone(), false));
            }
        }
        Some((snapshot.clone(), true))
    }
}

async fn collect(
    feeds: &Feeds,
    branches: &[RepoWatchBranch],
    published: Arc<Mutex<Published>>,
    updates: watch::Sender<u64>,
) {
    let mut previous = Vec::<RepoWorkBranch>::new();
    let mut bases: Vec<_> = branches.iter().map(|_| None).collect();
    let mut initial = true;
    let mut unchanged = 0_usize;
    loop {
        let start = Instant::now();
        let mut rows = Vec::with_capacity(branches.len());
        for (index, branch) in branches.iter().enumerate() {
            let row = if start.elapsed() >= REFRESH_DEADLINE {
                previous
                    .get(index)
                    .cloned()
                    .unwrap_or_else(|| RepoWorkBranch {
                        checkout: branch.checkout.clone(),
                        error: Some("not read: refresh time limit reached".into()),
                        ..Default::default()
                    })
            } else {
                branch_status(branch, &mut bases[index]).await
            };
            rows.push(row);
        }
        // The freshness stamp accompanies a published row but cannot turn
        // a stable branch into a change every 15 seconds.
        let changes: Vec<_> = rows
            .iter()
            .enumerate()
            .filter(|(index, row)| {
                previous.get(*index).is_none_or(|old| {
                    RepoWorkBranch {
                        checked_at_unix_millis: row.checked_at_unix_millis,
                        ..old.clone()
                    } != **row
                })
            })
            .map(|(_, row)| row.clone())
            .collect();
        if !initial && changes.is_empty() {
            unchanged = unchanged.saturating_add(1);
        } else {
            unchanged = 0;
            let cursor = RepoCursor {
                agent_epoch: feeds.epoch.clone(),
                seq: feeds.next_revision(),
            };
            let seq = cursor.seq;
            let mut state = published.lock().unwrap();
            if let Some(prior) = state
                .snapshot
                .as_ref()
                .and_then(|event| event.cursor.as_ref())
                .map(|cursor| cursor.seq)
            {
                if state.history.len() == HISTORY_LIMIT {
                    state.history.pop_front();
                }
                state.history.push_back((
                    prior,
                    Arc::new(RepoBranchesEvent {
                        cursor: Some(cursor.clone()),
                        snapshot: false,
                        reset: false,
                        branches: changes,
                    }),
                ));
            }
            state.snapshot = Some(Arc::new(RepoBranchesEvent {
                cursor: Some(cursor),
                snapshot: true,
                reset: false,
                branches: rows.clone(),
            }));
            updates.send_replace(seq);
        }
        initial = false;
        previous = rows;
        if branches.is_empty() {
            return std::future::pending().await;
        }
        tokio::time::sleep(if unchanged >= 2 {
            VISIBLE_SLOW_POLL
        } else {
            VISIBLE_POLL
        })
        .await;
    }
}
