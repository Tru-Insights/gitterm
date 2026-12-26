//! Catalog-scoped Git reads shared by desktop subscribers on this host.
#![allow(clippy::result_large_err)] // Tonic handlers and their helpers return Status by value.

pub(super) mod actions;
mod branches;
pub(super) mod checkout;
mod pr_review;
mod reads;
mod review_context;
pub(super) mod wire;

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::Arc,
};

use serde_json::Value;
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status};

use super::{
    device_identity::DeviceSignal,
    local_owner_server::owner_proof,
    protocol::v6::{self as pb, repo_server::Repo},
    server::GitTermAgentService,
    workspace_catalog::{self, CatalogWriter},
};
use checkout::{Feeds, Fields};

pub(super) const CAPABILITY: &str = "repo_feed_v1";
const REQUEST_CAPABILITY: &str = "gitterm-stage7";

type Stream<T> = ReceiverStream<Result<T, Status>>;

#[derive(Clone)]
pub(super) struct RepoService {
    agent: GitTermAgentService,
}

#[derive(Clone, PartialEq, Eq)]
enum Principal {
    Shared,
    Owner(String),
}

struct Access {
    principal: Principal,
    device: Option<(watch::Receiver<DeviceSignal>, u64)>,
}

impl Access {
    async fn ended(&mut self) {
        let Some((signal, generation)) = &mut self.device else {
            return std::future::pending().await;
        };
        let _ = signal
            .wait_for(|signal| signal.revoked || signal.generation != *generation)
            .await;
    }
}

struct Scope {
    writer: CatalogWriter,
    catalog_id: String,
    uid: String,
    authority: [Value; 4],
    grants: BTreeSet<PathBuf>,
    checkout: PathBuf,
    is_repo: bool,
    allow_linked: bool,
    // Every saved tab folder in the checkout. The grant lasts while one remains.
    saved_tab_paths: Vec<String>,
    name: String,
}

impl Scope {
    fn repo(&self) -> Result<&Path, Status> {
        if !self.is_repo {
            return Err(Status::failed_precondition(
                "checkout is not a Git repository",
            ));
        }
        Ok(&self.checkout)
    }

    async fn ended(
        &self,
        mut changes: tokio::sync::broadcast::Receiver<Arc<workspace_catalog::Delta>>,
    ) {
        loop {
            if !self.is_current() {
                return;
            }
            if matches!(
                changes.recv().await,
                Err(tokio::sync::broadcast::error::RecvError::Closed)
            ) {
                return;
            }
        }
    }

    fn is_current(&self) -> bool {
        self.writer.snapshot().is_ok_and(|snapshot| {
            snapshot.catalog_id == self.catalog_id
                && snapshot.workspace_row(&self.uid).is_some_and(|row| {
                    authority_fields(row)
                        .zip(self.authority.iter())
                        .all(|(current, expected)| current == expected)
                        && (self.saved_tab_paths.is_empty()
                            || row["tabs"].as_array().is_some_and(|tabs| {
                                tabs.iter()
                                    .flat_map(|tab| [tab["dir"].as_str(), tab["repo_dir"].as_str()])
                                    .flatten()
                                    .any(|dir| self.saved_tab_paths.iter().any(|path| path == dir))
                            }))
                })
        })
    }
}

const AUTHORITY_FIELDS: [&str; 4] = ["dir", "repos", "location", "remote_session"];

fn authority_fields(row: &Value) -> impl Iterator<Item = &Value> {
    AUTHORITY_FIELDS.into_iter().map(|key| &row[key])
}

pub(super) fn document_worktrees(
    path: &Path,
) -> Result<Vec<gitterm_core::work::summary::WorktreeInfo>, String> {
    use gitterm_core::work::summary::WorktreeInfo;

    let checkout = path
        .canonicalize()
        .map_err(|error| format!("Resolve {}: {error}", path.display()))?;
    let mut rows: Vec<_> = wire::worktree_topology(&checkout)?
        .worktrees
        .into_iter()
        .filter_map(|row| {
            let path = PathBuf::from(row.path);
            (!row.prunable && path.is_dir()).then(|| WorktreeInfo {
                path,
                branch: (!row.branch.is_empty()).then_some(row.branch),
            })
        })
        .collect();
    if rows.len() > 1 {
        rows[1..].sort_unstable_by(|a, b| a.path.cmp(&b.path));
    }
    Ok(rows)
}

impl RepoService {
    pub(super) fn new(agent: GitTermAgentService) -> Self {
        Self { agent }
    }

    fn feeds(&self) -> &Arc<Feeds> {
        self.agent.repo_feeds()
    }

    fn writer(&self) -> Result<CatalogWriter, Status> {
        Ok(self.agent.workspace_catalog()?.writer())
    }

    async fn access<T>(&self, request: &Request<T>) -> Result<Access, Status> {
        if request
            .metadata()
            .get(REQUEST_CAPABILITY)
            .and_then(|value| value.to_str().ok())
            != Some("v1")
        {
            return Err(Status::failed_precondition(
                "Repo requires gitterm-stage7: v1",
            ));
        }
        if owner_proof(request).is_none() {
            // The shared-bearer listener authenticates before dispatch.
            return Ok(Access {
                principal: Principal::Shared,
                device: None,
            });
        }
        let identity = self
            .agent
            .desktop_identity()
            .ok_or_else(|| Status::unavailable("desktop identity is unavailable"))?;
        let proof = request
            .metadata()
            .get(gitterm_core::remote::local_owner::DEVICE_METADATA)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| Status::permission_denied("Repo requires a verified desktop device"))?
            .to_owned();
        let (status, signal) = job(move || identity.watch(Some(&proof))).await?;
        Ok(Access {
            principal: Principal::Owner(status.device_id),
            device: Some((signal, status.generation)),
        })
    }

    async fn admit(
        &self,
        uid: String,
        checkout: String,
        principal: &Principal,
    ) -> Result<Scope, Status> {
        let writer = self.writer()?;
        let allow_linked = matches!(principal, Principal::Owner(_));
        job(move || admit(writer, uid, &checkout, allow_linked, allow_linked)).await
    }
}

fn admit(
    writer: CatalogWriter,
    uid: String,
    checkout: &str,
    allow_linked: bool,
    allow_saved_tab: bool,
) -> Result<Scope, Status> {
    use workspace_catalog::{admission, rpc::status};
    let snapshot = writer.snapshot().map_err(status)?;
    let row = admission::workspace(&snapshot, &snapshot.catalog_id, &uid).map_err(status)?;
    let root = PathBuf::from(admission::canonical_checkout(checkout).map_err(status)?);
    let grants = GitTermAgentService::checkout_grants(&row);
    let mut saved_tab_paths = Vec::new();
    let (checkout, is_repo) = if root.ancestors().any(|ancestor| grants.contains(ancestor)) {
        let (root, repo) = GitTermAgentService::workspace_git_checkout(root, &grants)?;
        let is_repo = repo.is_some();
        (repo.unwrap_or(root), is_repo)
    } else if let Some((paths, repo)) = allow_saved_tab
        .then(|| saved_tab_checkout(&row, &root))
        .flatten()
    {
        saved_tab_paths = paths;
        let is_repo = repo.is_some();
        (repo.unwrap_or(root), is_repo)
    } else if allow_linked {
        // In v6 an owner can follow a linked worktree outside the workspace's
        // roots. Prove the registration against an admitted repo on this host.
        let repo = git2::Repository::discover(&root)
            .ok()
            .and_then(|repo| repo.workdir()?.canonicalize().ok())
            .filter(|checkout| {
                gitterm_core::workers::trust_main_repository(checkout)
                    .is_ok_and(|main| grants.contains(&main))
                    || grants.iter().any(|grant| {
                        gitterm_core::task_worktree::check_open_worktree(grant, checkout).is_ok()
                    })
            })
            .ok_or_else(|| status(workspace_catalog::CatalogError::Target))?;
        (repo, true)
    } else {
        return Err(status(workspace_catalog::CatalogError::Target));
    };
    Ok(Scope {
        writer,
        catalog_id: snapshot.catalog_id.clone(),
        authority: authority(&snapshot, &uid),
        uid,
        grants,
        is_repo,
        allow_linked,
        saved_tab_paths,
        checkout,
        name: row.name,
    })
}

fn saved_tab_checkout(
    row: &gitterm_core::workspace_config::WorkspaceConfig<String>,
    requested: &Path,
) -> Option<(Vec<String>, Option<PathBuf>)> {
    let mut paths = Vec::new();
    let mut checkout = None;
    for path in row
        .tabs
        .iter()
        .flat_map(|tab| std::iter::once(&tab.dir).chain(tab.repo_dir.as_ref()))
    {
        if paths.contains(path) {
            continue;
        }
        let Ok(canonical) = Path::new(path).canonicalize() else {
            continue;
        };
        if !canonical.starts_with(requested) {
            continue;
        }
        let repo = git2::Repository::discover(&canonical)
            .ok()
            .and_then(|repo| repo.workdir()?.canonicalize().ok());
        if canonical == requested || repo.as_deref() == Some(requested) {
            paths.push(path.clone());
            checkout = checkout.or(repo);
        }
    }
    (!paths.is_empty()).then_some((paths, checkout))
}

// A Work view can have no owned branches. It still has to name a local
// workspace, and its idle subscription ends if that workspace is removed.
fn empty_branch_scope(writer: CatalogWriter, uid: String) -> Result<Scope, Status> {
    use workspace_catalog::{admission, rpc::status};
    let snapshot = writer.snapshot().map_err(status)?;
    let row = admission::workspace(&snapshot, &snapshot.catalog_id, &uid).map_err(status)?;
    Ok(Scope {
        writer,
        catalog_id: snapshot.catalog_id.clone(),
        authority: authority(&snapshot, &uid),
        uid,
        grants: BTreeSet::new(),
        is_repo: false,
        allow_linked: false,
        saved_tab_paths: Vec::new(),
        checkout: row.dir.into(),
        name: row.name,
    })
}

fn authority(snapshot: &workspace_catalog::Snapshot, uid: &str) -> [Value; 4] {
    let row = snapshot.workspace_row(uid).expect("admitted catalog row");
    std::array::from_fn(|index| row[AUTHORITY_FIELDS[index]].clone())
}

fn require_scoped_path(root: &Path, path: &Path) -> Result<(), Status> {
    for ancestor in path.ancestors() {
        match ancestor.canonicalize() {
            Ok(path) if path.starts_with(root) => return Ok(()),
            Ok(_) => {
                return Err(Status::permission_denied(
                    "path is outside the registered Git checkout",
                ))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(Status::failed_precondition(format!(
                    "resolve {}: {error}",
                    ancestor.display()
                )))
            }
        }
    }
    Err(Status::permission_denied(
        "path is outside the registered Git checkout",
    ))
}

async fn job<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Status> + Send + 'static,
) -> Result<T, Status> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| Status::internal(format!("Repo worker failed: {error}")))?
}

fn run_stream<T, F>(
    mut access: Access,
    scope: Scope,
    catalog_changes: tokio::sync::broadcast::Receiver<Arc<workspace_catalog::Delta>>,
    work: impl FnOnce(mpsc::Sender<Result<T, Status>>) -> F + Send + 'static,
) -> Stream<T>
where
    T: Send + 'static,
    F: std::future::Future<Output = Result<(), Status>> + Send + 'static,
{
    let (tx, rx) = mpsc::channel(1);
    tokio::spawn(async move {
        let result = tokio::select! {
            biased;
            () = tx.closed() => return,
            () = access.ended() => Err(Status::unauthenticated("Repo desktop proof ended")),
            () = scope.ended(catalog_changes) => Err(Status::permission_denied("Repo checkout grant changed")),
            result = work(tx.clone()) => result,
        };
        if let Err(error) = result {
            let _ = tx.send(Err(error)).await;
        }
    });
    ReceiverStream::new(rx)
}

#[tonic::async_trait]
impl Repo for RepoService {
    type WatchCheckoutStream = Stream<pb::RepoCheckoutEvent>;

    async fn watch_checkout(
        &self,
        request: Request<pb::RepoWatchCheckoutRequest>,
    ) -> Result<Response<Self::WatchCheckoutStream>, Status> {
        let access = self.access(&request).await?;
        let request = request.into_inner();
        let mut fields = Fields {
            status: request.fields.is_empty(),
            worktrees: false,
        };
        for value in request.fields {
            match pb::RepoField::try_from(value) {
                Ok(pb::RepoField::Status) => fields.status = true,
                Ok(pb::RepoField::Worktrees) => fields.worktrees = true,
                _ => return Err(Status::invalid_argument("unknown Repo checkout field")),
            }
        }
        let catalog_changes = self.writer()?.subscribe();
        let scope = self
            .admit(request.workspace_uid, request.checkout, &access.principal)
            .await?;
        let grants = matches!(access.principal, Principal::Shared)
            .then(|| Arc::<[PathBuf]>::from_iter(scope.grants.iter().cloned()));
        let mut subscription = self.feeds().subscribe(
            scope.checkout.clone(),
            access.principal.clone(),
            fields,
            request.focused,
            grants.clone(),
        );
        let epoch = self.feeds().epoch.clone();
        let uid = scope.uid.clone();
        let stream = run_stream(access, scope, catalog_changes, move |tx| async move {
            let mut cursor = request.from;
            let mut initial = true;
            loop {
                if *subscription.updates.borrow_and_update() == u64::MAX {
                    let mut status = Status::unavailable("Repo checkout disappeared or moved");
                    status.metadata_mut().insert(
                        gitterm_core::remote::repo::CHECKOUT_MOVED,
                        "true".parse().unwrap(),
                    );
                    return Err(status);
                }
                if let Some(next) = subscription.next(cursor.as_ref(), initial) {
                    let fields = subscription.output_fields();
                    let epoch = epoch.clone();
                    let id = subscription.id.clone();
                    let uid = uid.clone();
                    let grants = grants.clone();
                    let (next_cursor, event) =
                        job(move || Ok(next.encode(epoch, id, uid, fields, grants.as_deref())))
                            .await?;
                    cursor = Some(next_cursor);
                    if let Some(event) = event {
                        initial = false;
                        if tx.send(Ok(event)).await.is_err() {
                            return Ok(());
                        }
                    }
                    continue;
                }
                if subscription.updates.changed().await.is_err() {
                    return Ok(());
                }
            }
        });
        Ok(Response::new(stream))
    }

    async fn set_demand(
        &self,
        request: Request<pb::RepoSetDemandRequest>,
    ) -> Result<Response<pb::RepoSetDemandResponse>, Status> {
        let access = self.access(&request).await?;
        self.feeds()
            .demand(&access.principal, request.into_inner())?;
        Ok(Response::new(pb::RepoSetDemandResponse {}))
    }

    async fn get_diff(
        &self,
        request: Request<pb::RepoGetDiffRequest>,
    ) -> Result<Response<pb::GitDiffResponse>, Status> {
        let access = self.access(&request).await?;
        let request = request.into_inner();
        let scope = self
            .admit(request.workspace_uid, request.checkout, &access.principal)
            .await?;
        let status = self.feeds().status_at(&scope.checkout, request.revision)?;
        let feeds = self.feeds().clone();
        let response = job(move || {
            reads::file_diff(
                scope,
                request.file,
                request.staged,
                request.revision,
                &status,
                &feeds,
            )
        })
        .await?;
        Ok(Response::new(response))
    }

    type ReviewStream = Stream<pb::RepoReviewEvent>;

    async fn review(
        &self,
        request: Request<pb::RepoReviewRequest>,
    ) -> Result<Response<Self::ReviewStream>, Status> {
        let access = self.access(&request).await?;
        let request = request.into_inner();
        let changes = self.writer()?.subscribe();
        let scope = self
            .admit(request.workspace_uid, request.checkout, &access.principal)
            .await?;
        let status = self.feeds().status_at(&scope.checkout, request.revision)?;
        let feeds = self.feeds().clone();
        let uid = scope.uid.clone();
        Ok(Response::new(run_stream(
            access,
            scope,
            changes,
            move |tx| reads::review(tx, uid, status, request.revision, feeds),
        )))
    }

    async fn review_context(
        &self,
        request: Request<pb::RepoReviewContextRequest>,
    ) -> Result<Response<pb::RepoReviewContext>, Status> {
        self.popover_context(request).await
    }

    async fn aggregate_review(
        &self,
        request: Request<pb::RepoAggregateReviewRequest>,
    ) -> Result<Response<pb::RepoAggregateReviewResponse>, Status> {
        let access = self.access(&request).await?;
        let request = request.into_inner();
        let scope = self
            .admit(request.workspace_uid, request.checkout, &access.principal)
            .await?;
        let root = self.agent.workspace_config_root()?.to_path_buf();
        Ok(Response::new(
            reads::aggregate(scope, root, request.base, request.source).await?,
        ))
    }

    async fn list_branches(
        &self,
        request: Request<pb::RepoListBranchesRequest>,
    ) -> Result<Response<pb::RepoListBranchesResponse>, Status> {
        let access = self.access(&request).await?;
        let request = request.into_inner();
        let scope = self
            .admit(request.workspace_uid, request.checkout, &access.principal)
            .await?;
        let shared = access.principal == Principal::Shared;
        let response = job(move || {
            if request.worktree_topology {
                let mut rows = if scope.is_repo {
                    wire::worktree_topology(scope.repo()?).map_err(Status::failed_precondition)?
                } else {
                    pb::RepoWorktrees::default()
                };
                if shared {
                    let grants: Vec<_> = scope.grants.iter().cloned().collect();
                    wire::project_worktrees(&mut rows, &grants);
                }
                return Ok(pb::RepoListBranchesResponse {
                    is_git_repo: Some(scope.is_repo),
                    worktree_topology: Some(rows),
                    ..Default::default()
                });
            }
            if !scope.is_repo {
                return Ok(pb::RepoListBranchesResponse {
                    is_git_repo: Some(false),
                    ..Default::default()
                });
            }
            let root = scope.repo()?;
            if request.head_only {
                let head = git2::Repository::open(root)
                    .ok()
                    .and_then(|repo| repo.head().ok()?.target().map(|head| head.to_string()));
                return Ok(pb::RepoListBranchesResponse {
                    head,
                    is_git_repo: Some(true),
                    checkout: Some(root.to_string_lossy().into_owned()),
                    ..Default::default()
                });
            }
            let (branches, remote_refs) = wire::branches(root, request.include_remote_refs)
                .map_err(Status::failed_precondition)?;
            let head = branches
                .iter()
                .find(|row| row.current)
                .map(|row| row.head.clone())
                .or_else(|| gitterm_core::delegations::current_head(root).ok());
            Ok(pb::RepoListBranchesResponse {
                branches,
                head,
                remote_refs,
                is_git_repo: Some(true),
                ..Default::default()
            })
        })
        .await?;
        Ok(Response::new(response))
    }

    type WatchBranchesStream = Stream<pb::RepoBranchesEvent>;

    async fn watch_branches(
        &self,
        request: Request<pb::RepoWatchBranchesRequest>,
    ) -> Result<Response<Self::WatchBranchesStream>, Status> {
        let access = self.access(&request).await?;
        let request = request.into_inner();
        let writer = self.writer()?;
        let changes = writer.subscribe();
        let uid = request.workspace_uid;
        let allow_linked = matches!(access.principal, Principal::Owner(_));
        let (scope, branches) =
            job(move || reads::admit_branches(writer, uid, request.branches, allow_linked)).await?;
        let feed =
            self.feeds()
                .branches
                .subscribe(self.feeds().clone(), scope.uid.clone(), branches);
        Ok(Response::new(run_stream(
            access,
            scope,
            changes,
            move |tx| feed.stream(tx, request.from),
        )))
    }

    async fn worktree_action(
        &self,
        request: Request<pb::RepoWorktreeActionRequest>,
    ) -> Result<Response<pb::RepoWorktreeReceipt>, Status> {
        let access = self.access(&request).await?;
        let Principal::Owner(device) = &access.principal else {
            return Err(Status::permission_denied(
                "worktree actions require the owning desktop",
            ));
        };
        let request = request.into_inner();
        let host = self
            .agent
            .task_host()
            .filter(|host| host.owns_tasks())
            .ok_or_else(|| {
                Status::unavailable(
                    "Agent task store is unavailable; reconnect before changing a worktree",
                )
            })?;
        let scope = self
            .admit(request.workspace_uid, request.checkout, &access.principal)
            .await?;
        if !scope.saved_tab_paths.is_empty() {
            return Err(Status::permission_denied(
                "Worktree actions need a workspace repository grant",
            ));
        }
        actions::submit(
            host,
            self.feeds().clone(),
            device.clone(),
            scope,
            request.request_id,
            request.worktree,
            request.action,
        )
        .await
        .map(Response::new)
    }
}
