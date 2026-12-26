use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Weak,
};

use gitterm_core::status::{
    GitFileStatus, GitStatusSnapshot, GitStatusState, RepoStatus, StatusCommand, StatusEvent,
};
use tokio::time::{self, Instant};

use super::{
    poll::{self, Feed, Pollers},
    *,
};
use crate::agentd::repo_feed::wire;

#[derive(Clone, Hash, PartialEq, Eq)]
struct Checkout {
    host: Uuid,
    workspace: String,
    path: String,
}

#[derive(Default)]
struct Demand {
    focused: bool,
    input: bool,
    wake: bool,
    reset: bool,
}

type StatusFeed = Feed<Demand, RepoStatus>;
type Streams = Arc<Mutex<HashMap<Uuid, (Uuid, String, Weak<StatusFeed>)>>>;

#[derive(Default)]
pub(super) struct Repos {
    polls: Pollers<Checkout, Demand, RepoStatus>,
    streams: Streams,
}

struct StreamId(Uuid, Streams);
impl Drop for StreamId {
    fn drop(&mut self) {
        self.1.lock().unwrap().remove(&self.0);
    }
}

impl Repos {
    pub async fn watch(
        &self,
        remote: Remote,
        device: String,
        request: pb::RepoWatchCheckoutRequest,
    ) -> Result<Stream<pb::RepoCheckoutEvent>, Status> {
        if request.workspace_uid.is_empty() || !Path::new(&request.checkout).is_absolute() {
            return Err(Status::invalid_argument(
                "workspace UID and checkout are required",
            ));
        }
        let mut status = request.fields.is_empty();
        let mut worktrees = false;
        for field in request.fields {
            match pb::RepoField::try_from(field) {
                Ok(pb::RepoField::Status) => status = true,
                Ok(pb::RepoField::Worktrees) => worktrees = true,
                _ => return Err(Status::invalid_argument("unknown Repo checkout field")),
            }
        }
        if !status {
            return Err(update_agent());
        }
        let host = remote.transport.link.generation;
        let key = Checkout {
            host,
            workspace: request.workspace_uid.clone(),
            path: request.checkout,
        };
        let lease = self.polls.subscribe(
            key.clone(),
            Demand {
                focused: request.focused,
                ..Default::default()
            },
            move |feed| run(feed, remote, key),
        );
        let updates = lease.feed.samples.subscribe();
        let id = StreamId(lease.id, self.streams.clone());
        self.streams
            .lock()
            .unwrap()
            .insert(lease.id, (host, device, Arc::downgrade(&lease.feed)));
        let state = (
            lease,
            id,
            updates,
            None::<Arc<RepoStatus>>,
            request.workspace_uid,
            0,
            request.from.is_some(),
            worktrees,
        );
        Ok(Stream::new(futures_util::stream::try_unfold(
            state,
            |(lease, id, mut updates, old, uid, seq, reset, worktrees)| async move {
                if seq > 0 {
                    updates
                        .changed()
                        .await
                        .map_err(|_| Status::unavailable("remote checkout stopped"))?;
                }
                let current = poll::next(&mut updates).await?;
                let revision = seq + 1;
                let stream_id = id.0.to_string();
                let epoch = lease.feed.epoch.clone();
                let workspace = uid.clone();
                let rows = current.clone();
                let event = tokio::task::spawn_blocking(move || {
                    use pb::repo_checkout_event::Update;
                    let (update, reset) = if let Some(old) = old {
                        (
                            Update::Delta(pb::RepoCheckoutDelta {
                                status: wire::status_delta(&old, &rows),
                                worktrees: None,
                            }),
                            false,
                        )
                    } else {
                        (
                            Update::Snapshot(pb::RepoCheckoutSnapshot {
                                status: Some(wire::status(&rows, &workspace)),
                                worktrees: worktrees.then(|| pb::RepoWorktrees {
                                    error: Some("Update agent".into()),
                                    ..Default::default()
                                }),
                            }),
                            reset,
                        )
                    };
                    pb::RepoCheckoutEvent {
                        stream_id,
                        revision,
                        cursor: Some(pb::RepoCursor {
                            agent_epoch: epoch,
                            seq: revision,
                        }),
                        reset,
                        update: Some(update),
                    }
                })
                .await
                .map_err(|_| Status::internal("remote checkout projection stopped"))?;
                Ok(Some((
                    event,
                    (
                        lease,
                        id,
                        updates,
                        Some(current),
                        uid,
                        revision,
                        reset,
                        worktrees,
                    ),
                )))
            },
        )))
    }

    pub fn demand(
        &self,
        host: Uuid,
        device: &str,
        request: pb::RepoSetDemandRequest,
    ) -> Result<pb::RepoSetDemandResponse, Status> {
        let id = Uuid::parse_str(&request.stream_id)
            .map_err(|_| Status::not_found("remote checkout stream is gone"))?;
        let event = pb::RepoDemandEvent::try_from(request.event)
            .map_err(|_| Status::invalid_argument("unknown Repo demand event"))?;
        let feed = self
            .streams
            .lock()
            .unwrap()
            .get(&id)
            .and_then(|(owner, principal, feed)| {
                (*owner == host && device == principal)
                    .then(|| feed.upgrade())
                    .flatten()
            })
            .ok_or_else(|| Status::not_found("remote checkout stream is gone"))?;
        feed.demand.send_if_modified(|viewers| {
            let Some(demand) = viewers.get_mut(&id) else {
                return false;
            };
            if let Some(focused) = request.focused {
                demand.focused = focused;
            }
            use pb::RepoDemandEvent as Event;
            demand.input |= event == Event::Input;
            demand.wake |= matches!(event, Event::Wake | Event::EnterGit | Event::ContextChanged);
            demand.reset |= event == Event::ContextChanged;
            true
        });
        Ok(pb::RepoSetDemandResponse {})
    }
}

async fn run(feed: Arc<StatusFeed>, remote: Remote, key: Checkout) -> Result<(), Status> {
    let mut retry = Retry::new(&remote);
    let mut updates = feed.demand.subscribe();
    let root = PathBuf::from(&key.path);
    let mut status = GitStatusState::new(String::new(), true, Instant::now().into_std());
    let workspace = key
        .workspace
        .strip_prefix("legacy:")
        .unwrap_or(&key.workspace);
    let collect = || async {
        remote
            .agent()
            .git_status(remote.request(pb::GitStatusRequest {
                workspace_id: workspace.into(),
                root: key.path.clone(),
            }))
            .await
            .map(Response::into_inner)
    };
    loop {
        updates.borrow_and_update();
        let mut focused = false;
        let command = {
            let now = Instant::now().into_std();
            let mut reduce = |event| status.reduce(event, now);
            feed.demand
                .send_if_modified(|viewers: &mut BTreeMap<_, _>| {
                    for demand in viewers.values_mut() {
                        focused |= demand.focused;
                        if std::mem::take(&mut demand.reset) {
                            reduce(StatusEvent::Reset);
                        }
                        if std::mem::take(&mut demand.wake) {
                            reduce(StatusEvent::Wake);
                        }
                        if std::mem::take(&mut demand.input) {
                            reduce(StatusEvent::Input);
                        }
                    }
                    false
                });
            reduce(StatusEvent::VisibilityChanged {
                focused,
                root: root.clone(),
            })
            .into_iter()
            .next()
        };
        match command {
            Some(StatusCommand::CollectStatus { .. }) => {
                let row = match collect().await {
                    Ok(row) => row,
                    Err(error) => {
                        let delay = retry.next(&remote, error)?;
                        tokio::select! {
                            biased;
                            () = retry.recovered() => {}
                            () = time::sleep(delay) => {}
                        }
                        let now = Instant::now().into_std();
                        status.reduce(StatusEvent::ClearLoading, now);
                        status.reduce(StatusEvent::Wake, now);
                        continue;
                    }
                };
                retry.reset();
                remote.verify_if_needed().await;
                let (next, rows) = tokio::task::spawn_blocking(move || {
                    let file = |file: pb::GitFileStatus| GitFileStatus {
                        path: file.path,
                        status: file.status,
                        is_staged: file.is_staged,
                    };
                    let rows = RepoStatus {
                        root: row.root.into(),
                        repo_name: row.repo_name,
                        branch_name: row.branch_name,
                        is_git_repo: row.is_git_repo,
                        staged: row.staged.into_iter().map(file).collect(),
                        unstaged: row.unstaged.into_iter().map(file).collect(),
                        untracked: row.untracked.into_iter().map(file).collect(),
                    };
                    status.reduce(
                        StatusEvent::Completed(GitStatusSnapshot {
                            tab_id: 0,
                            repo_path: rows.root.clone(),
                            repo_name: rows.repo_name.clone(),
                            branch_name: rows.branch_name.clone(),
                            is_git_repo: rows.is_git_repo,
                            staged: rows.staged.clone(),
                            unstaged: rows.unstaged.clone(),
                            untracked: rows.untracked.clone(),
                            error: None,
                        }),
                        Instant::now().into_std(),
                    );
                    (status, rows)
                })
                .await
                .map_err(|_| Status::internal("remote checkout reduction stopped"))?;
                status = next;
                feed.publish(rows);
            }
            Some(StatusCommand::SchedulePoll { after }) => {
                tokio::select! {
                    _ = updates.changed() => {},
                    _ = time::sleep(after) => {},
                }
            }
            None => return Err(Status::internal("remote checkout has no schedule")),
        }
    }
}
