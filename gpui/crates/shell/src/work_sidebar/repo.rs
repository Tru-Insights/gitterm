//! Demand lives with the visible Work sidebar. The catalog and chat facts
//! select repositories, and Repo supplies the checkout membership and live rows.
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::PathBuf,
    time::{Duration, SystemTime},
};

use gitterm_core::{
    remote::{
        protocol::v6 as pb,
        repo::{self, Code, Scope, Status},
    },
    work::summary::{
        BranchCandidate, BranchStatus, GitdirStamp, OwnedBranch, Ownership, StatusCounts,
        WorktreeInfo, resolve_owned,
    },
};

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Interest {
    pub candidates: Vec<BranchCandidate>,
    pub keys: Vec<String>,
    pub repos: Vec<PathBuf>,
    pub remote: bool,
}

impl Interest {
    pub(super) fn same_demand(&self, other: &Self) -> bool {
        self.remote == other.remote
            && self.keys == other.keys
            && self.repos == other.repos
            && self.candidates.len() == other.candidates.len()
            && self.candidates.iter().zip(&other.candidates).all(|(a, b)| {
                a.repo == b.repo
                    && a.checkout == b.checkout
                    && a.branch == b.branch
                    && a.ownership == b.ownership
                    && a.task.as_ref().map(|task| &task.base)
                        == b.task.as_ref().map(|task| &task.base)
            })
    }

    pub(super) fn apply_activity(&self, rows: &mut [BranchStatus]) {
        for row in rows {
            let owned = &mut row.owned;
            if let Ok(index) = self
                .candidates
                .binary_search_by(|c| c.checkout.cmp(&owned.checkout))
            {
                let candidate = &self.candidates[index];
                owned.last.clone_from(&candidate.last);
                owned.edits = candidate.edits;
                owned.owner.clone_from(&candidate.owner);
                owned.task.clone_from(&candidate.task);
            }
        }
    }
}

pub(super) enum Update {
    Rows {
        snapshot: bool,
        rows: Vec<BranchStatus>,
    },
    Unavailable(String),
}

pub(super) struct Watch(pub tokio::task::AbortHandle);

impl Drop for Watch {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Watch {
    pub(super) fn start(
        executor: &tokio::runtime::Handle,
        scope: Scope,
        interest: Interest,
    ) -> (Self, tokio::sync::mpsc::Receiver<Update>) {
        let (updates, rx) = tokio::sync::mpsc::channel(4);
        let job = executor.spawn(async move {
            let mut retry = Duration::from_secs(1);
            loop {
                let result = serve(&scope, &interest, &updates).await;
                let error = result.unwrap_err();
                let terminal = matches!(
                    error.code(),
                    Code::Unauthenticated
                        | Code::PermissionDenied
                        | Code::Unimplemented
                        | Code::InvalidArgument
                );
                if updates
                    .send(Update::Unavailable(repo::message(*error)))
                    .await
                    .is_err()
                    || terminal
                {
                    break;
                }
                tokio::time::sleep(retry).await;
                retry = (retry * 2).min(Duration::from_secs(30));
            }
        });
        (Self(job.abort_handle()), rx)
    }
}

async fn discover(scope: &Scope, interest: &Interest) -> Result<Vec<OwnedBranch>, Box<Status>> {
    if interest.remote {
        return Ok(interest
            .repos
            .iter()
            .map(|repo| OwnedBranch {
                repo: repo.clone(),
                checkout: repo.clone(),
                branch: None,
                is_main: true,
                ownership: Ownership::WorkedIn,
                owner: "host workspace".into(),
                last: None,
                edits: 0,
                task: None,
                gone: false,
            })
            .collect());
    }
    let mut roots = BTreeSet::from_iter(interest.repos.iter().cloned());
    roots.extend(
        interest
            .candidates
            .iter()
            .filter_map(|branch| branch.repo.clone()),
    );
    roots.extend(
        interest
            .candidates
            .iter()
            .filter(|branch| branch.repo.is_none())
            .map(|branch| branch.checkout.clone()),
    );
    let mut trees = HashMap::new();
    let mut jobs = tokio::task::JoinSet::new();
    for root in roots {
        let scope = scope.clone();
        jobs.spawn(async move {
            let rows = load_worktrees(&scope, &root).await;
            (root, rows)
        });
        if jobs.len() >= 4 {
            receive_worktrees(&mut jobs, &mut trees).await?;
        }
    }
    while !jobs.is_empty() {
        receive_worktrees(&mut jobs, &mut trees).await?;
    }
    let interest = interest.clone();
    tokio::task::spawn_blocking(move || {
        resolve_owned(
            &interest.candidates,
            &interest.keys,
            &interest.repos,
            &trees,
        )
    })
    .await
    .map_err(|error| Status::internal(error.to_string()).into())
}

type WorktreeReads = tokio::task::JoinSet<(PathBuf, Result<Vec<WorktreeInfo>, Box<Status>>)>;

async fn receive_worktrees(
    jobs: &mut WorktreeReads,
    trees: &mut HashMap<PathBuf, Vec<WorktreeInfo>>,
) -> Result<(), Box<Status>> {
    if let Some(result) = jobs.join_next().await {
        let (root, rows) = result.map_err(|err| Status::internal(err.to_string()))?;
        match rows {
            Ok(rows) => {
                trees.insert(root, rows);
            }
            // Facts can retain a path whose checkout has been deleted.
            Err(err) if matches!(err.code(), Code::PermissionDenied | Code::NotFound) => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

async fn load_worktrees(
    scope: &Scope,
    root: &std::path::Path,
) -> Result<Vec<WorktreeInfo>, Box<Status>> {
    use pb::repo_checkout_event::Update::Snapshot;
    let mut client = scope.client().await?;
    let mut stream = client
        .watch_checkout(scope.request(pb::RepoWatchCheckoutRequest {
            workspace_uid: scope.workspace_uid.clone(),
            checkout: root.to_string_lossy().into_owned(),
            fields: vec![
                pb::RepoField::Status as i32,
                pb::RepoField::Worktrees as i32,
            ],
            focused: false,
            from: None,
        })?)
        .await?
        .into_inner();
    while let Some(event) = stream.message().await? {
        if let Some(Snapshot(snapshot)) = event.update {
            if snapshot.status.is_some_and(|status| !status.is_git_repo) {
                return Ok(vec![]);
            }
            if let Some(worktrees) = snapshot.worktrees {
                if let Some(error) = worktrees.error {
                    return Err(Status::failed_precondition(error).into());
                }
                return Ok(worktrees
                    .worktrees
                    .into_iter()
                    .map(|row| WorktreeInfo {
                        path: row.path.into(),
                        branch: (!row.detached && !row.branch.is_empty()).then_some(row.branch),
                    })
                    .collect());
            }
        }
    }
    Err(Status::unavailable("Repo checkout stream ended").into())
}

async fn serve(
    scope: &Scope,
    interest: &Interest,
    updates: &tokio::sync::mpsc::Sender<Update>,
) -> Result<(), Box<Status>> {
    let owned = discover(scope, interest).await?;
    if owned.is_empty() {
        let _ = updates
            .send(Update::Rows {
                snapshot: true,
                rows: vec![],
            })
            .await;
        std::future::pending::<()>().await;
    }
    let owned = owned
        .into_iter()
        .map(|row| (row.checkout.clone(), row))
        .collect::<BTreeMap<_, _>>();
    let branches = owned
        .values()
        .map(|row| pb::RepoWatchBranch {
            checkout: row.checkout.to_string_lossy().into_owned(),
            task_base: row.task.as_ref().map(|task| task.base.clone()),
        })
        .collect();
    let mut client = scope.client().await?;
    let mut stream = client
        .watch_branches(scope.request(pb::RepoWatchBranchesRequest {
            workspace_uid: scope.workspace_uid.clone(),
            branches,
            from: None,
        })?)
        .await?
        .into_inner();
    while let Some(event) = stream.message().await? {
        let mut rows = event
            .branches
            .into_iter()
            .filter_map(|row| {
                owned
                    .get(std::path::Path::new(&row.checkout))
                    .map(|info| branch_status(info.clone(), row))
            })
            .collect::<Vec<_>>();
        if event.snapshot {
            rows.sort_by(|a, b| {
                a.owned
                    .repo
                    .cmp(&b.owned.repo)
                    .then_with(|| b.owned.is_main.cmp(&a.owned.is_main))
                    .then_with(|| a.owned.branch.cmp(&b.owned.branch))
            });
        }
        if updates
            .send(Update::Rows {
                snapshot: event.snapshot,
                rows,
            })
            .await
            .is_err()
        {
            return Err(Status::cancelled("Work sidebar closed").into());
        }
    }
    Err(Status::unavailable("Repo branch stream ended").into())
}

fn branch_status(mut owned: OwnedBranch, row: pb::RepoWorkBranch) -> BranchStatus {
    if row.status_available {
        owned.branch.clone_from(&row.head);
    }
    owned.gone = row.gone;
    let checked_at =
        SystemTime::UNIX_EPOCH + Duration::from_millis(row.checked_at_unix_millis.max(0) as u64);
    let stamp = row
        .git_activity_unix_millis
        .map_or_else(GitdirStamp::default, |time| {
            GitdirStamp::from_entries([
                Some((
                    SystemTime::UNIX_EPOCH + Duration::from_millis(time.max(0) as u64),
                    0,
                )),
                None,
                None,
            ])
        });
    BranchStatus {
        owned,
        base: row
            .base
            .and_then(|base| gitterm_gpui_review::repo::decode_base(base).ok()),
        status: row.status_available.then(|| StatusCounts {
            head: row.head,
            upstream: row.upstream,
            upstream_ab: row.upstream_ab.map(|ab| (ab.ahead, ab.behind)),
            staged: row.staged as usize,
            unstaged: row.unstaged as usize,
            untracked: row.untracked as usize,
            conflicted: row.conflicted as usize,
            files: row.files as usize,
            capped: row.capped,
        }),
        vs_base: row.base_ab.map(|ab| (ab.behind, ab.ahead)),
        error: row.error,
        stamp,
        checked_at,
    }
}
