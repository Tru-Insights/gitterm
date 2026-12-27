//! Checkout subscription lifetime and advisory demand, independent of panes.
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use gitterm_core::{
    remote::{
        protocol::v6::{self as pb, repo_file_change::Group},
        repo::{self, Code, Scope, Status},
    },
    status::{GitFileStatus, GitStatusState},
};
use tokio::sync::{mpsc, watch};

#[derive(Clone, Copy)]
pub(crate) struct Demand {
    pub focused: bool,
    pub event: pb::RepoDemandEvent,
}

impl Demand {
    /// Keep an event that was not sent yet when a weaker one follows it. A
    /// context change also wakes, and a wake collects no later than an input.
    fn merge(&mut self, focused: bool, event: pb::RepoDemandEvent) {
        let strength = |event| match event {
            pb::RepoDemandEvent::Unspecified => 0,
            pb::RepoDemandEvent::Input => 1,
            pb::RepoDemandEvent::Wake | pb::RepoDemandEvent::EnterGit => 2,
            pb::RepoDemandEvent::ContextChanged => 3,
        };
        self.focused = focused;
        if strength(event) > strength(self.event) {
            self.event = event;
        }
    }

    /// The demand to send now. Its event is delivered once.
    fn take(pending: &watch::Sender<Self>) -> Self {
        let mut demand = *pending.borrow();
        pending.send_if_modified(|pending| {
            demand = *pending;
            pending.event = pb::RepoDemandEvent::Unspecified;
            false
        });
        demand
    }
}

pub(crate) enum Update {
    Event(Box<pb::RepoCheckoutEvent>),
    Unavailable {
        detail: String,
        checkout_moved: bool,
    },
}

pub(crate) struct Watch {
    demand: Arc<watch::Sender<Demand>>,
    worker: tokio::task::AbortHandle,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

impl Watch {
    pub(crate) fn start(
        executor: &tokio::runtime::Handle,
        scope: Scope,
        checkout: String,
        fields: Vec<pb::RepoField>,
        focused: bool,
    ) -> (Self, mpsc::Receiver<Update>) {
        let (demand, interest) = watch::channel(Demand {
            focused,
            event: pb::RepoDemandEvent::Unspecified,
        });
        let demand = Arc::new(demand);
        let (updates, incoming) = mpsc::channel(8);
        let pending = (demand.clone(), interest);
        let worker = executor
            .spawn(run(scope, checkout, fields, pending, updates))
            .abort_handle();
        (Self { demand, worker }, incoming)
    }

    pub(crate) fn demand(&self, focused: bool, event: pb::RepoDemandEvent) {
        self.demand
            .send_modify(|pending| pending.merge(focused, event));
    }
}

async fn run(
    scope: Scope,
    checkout: String,
    fields: Vec<pb::RepoField>,
    (demand, mut interest): (Arc<watch::Sender<Demand>>, watch::Receiver<Demand>),
    updates: mpsc::Sender<Update>,
) {
    let minimum = Duration::from_secs(1);
    let mut retry = minimum;
    let mut last_unavailable = None;
    loop {
        let (error, received) = serve(
            &scope,
            &checkout,
            &fields,
            (&demand, &mut interest),
            &updates,
        )
        .await;
        let terminal = matches!(
            error.code(),
            Code::InvalidArgument
                | Code::PermissionDenied
                | Code::Unauthenticated
                | Code::Unimplemented
        );
        let checkout_moved = error.metadata().contains_key(repo::CHECKOUT_MOVED);
        let detail = repo::message(error);
        if received
            || last_unavailable
                .as_ref()
                .is_none_or(|(previous, moved)| previous != &detail || *moved != checkout_moved)
        {
            last_unavailable = Some((detail.clone(), checkout_moved));
            if updates
                .send(Update::Unavailable {
                    detail,
                    checkout_moved,
                })
                .await
                .is_err()
            {
                return;
            }
        }
        if terminal || checkout_moved {
            return;
        }
        if received {
            retry = minimum;
        }
        tokio::time::sleep(retry).await;
        retry = (retry * 2).min(Duration::from_secs(30));
    }
}

async fn serve(
    scope: &Scope,
    checkout: &str,
    fields: &[pb::RepoField],
    (pending, interest): (&watch::Sender<Demand>, &mut watch::Receiver<Demand>),
    updates: &mpsc::Sender<Update>,
) -> (Status, bool) {
    let mut received = false;
    let result: Result<(), Status> = async {
        let mut client = scope.client().await?;
        // Leaves a demand made before the stream opened to be sent below.
        let focused = interest.borrow().focused;
        let mut stream = client
            .watch_checkout(scope.request(pb::RepoWatchCheckoutRequest {
                workspace_uid: scope.workspace_uid.clone(),
                checkout: checkout.into(),
                fields: fields.iter().map(|field| *field as i32).collect(),
                focused,
                from: None,
            })?)
            .await?
            .into_inner();
        let mut stream_id = String::new();
        let mut next_demand = tokio::time::Instant::now();
        loop {
            tokio::select! {
                event = stream.message() => {
                    let event = event?.ok_or_else(|| Status::unavailable("Repo stream ended"))?;
                    stream_id.clone_from(&event.stream_id);
                    received = true;
                    if updates.send(Update::Event(Box::new(event))).await.is_err() {
                        return Err(Status::cancelled("Repo view closed"));
                    }
                }
                changed = interest.changed(), if !stream_id.is_empty() => {
                    changed.map_err(|_| Status::cancelled("Repo view closed"))?;
                    tokio::time::sleep_until(next_demand).await;
                    interest.mark_unchanged();
                    let demand = Demand::take(pending);
                    let mut request = scope.request(pb::RepoSetDemandRequest {
                        stream_id: stream_id.clone(),
                        focused: Some(demand.focused),
                        event: demand.event as i32,
                    })?;
                    request.set_timeout(Duration::from_secs(3));
                    client.set_demand(request).await?;
                    next_demand = tokio::time::Instant::now() + Duration::from_millis(100);
                }
            }
        }
    }
    .await;
    (result.unwrap_err(), received)
}

pub(crate) fn apply_status_delta(state: &mut GitStatusState, delta: pb::RepoStatusDelta) {
    if let Some(name) = delta.repo_name {
        state.repo_name = name;
    }
    if let Some(branch) = delta.branch_name {
        state.branch_name = branch;
    }
    if let Some(is_repo) = delta.is_git_repo {
        state.is_git_repo = is_repo;
    }
    let mut changes = [Vec::new(), Vec::new(), Vec::new()];
    for change in delta.files {
        let index = match Group::try_from(change.group) {
            Ok(Group::Staged) => 0,
            Ok(Group::Unstaged) => 1,
            Ok(Group::Untracked) => 2,
            _ => continue,
        };
        changes[index].push(change);
    }
    for (files, changes) in [&mut state.staged, &mut state.unstaged, &mut state.untracked]
        .into_iter()
        .zip(changes)
    {
        if !changes.is_empty() {
            apply_files(files, changes);
        }
    }
}

fn apply_files(files: &mut Vec<GitFileStatus>, changes: Vec<pb::RepoFileChange>) {
    if changes.iter().all(|change| {
        change.row.as_ref().is_some_and(|row| {
            files
                .get(change.position as usize)
                .is_some_and(|old| old.path == row.path)
        })
    }) && changes.iter().all(|change| change.occurrence == 0)
    {
        for change in changes {
            files[change.position as usize] = repo::file_status(change.row.unwrap());
        }
        return;
    }
    let mut edits = HashSet::new();
    let mut inserts = Vec::new();
    for change in changes {
        edits.insert((change.path, change.occurrence));
        if let Some(row) = change.row {
            inserts.push((change.position as usize, repo::file_status(row)));
        }
    }
    let mut seen = HashMap::new();
    let mut rest = std::mem::take(files).into_iter().filter(|row| {
        let occurrence = seen.entry(row.path.clone()).or_insert(0u32);
        let replaced = edits.contains(&(row.path.clone(), *occurrence));
        *occurrence += 1;
        !replaced
    });
    inserts.sort_unstable_by_key(|(position, _)| *position);
    let mut inserts = inserts.into_iter().peekable();
    loop {
        if inserts
            .peek()
            .is_some_and(|(position, _)| *position == files.len())
        {
            files.push(inserts.next().unwrap().1);
        } else if let Some(row) = rest.next() {
            files.push(row);
        } else {
            break;
        }
    }
}

#[cfg(test)]
pub(crate) struct FixtureScope(
    pub(crate) Scope,
    pub(crate) std::sync::Arc<tokio::runtime::Runtime>,
);

#[cfg(test)]
impl gpui::Global for FixtureScope {}

#[cfg(test)]
type RequestCounts = std::sync::Mutex<HashMap<String, Arc<std::sync::atomic::AtomicUsize>>>;

#[cfg(test)]
static REQUEST_COUNTS: std::sync::LazyLock<RequestCounts> =
    std::sync::LazyLock::new(RequestCounts::default);

#[cfg(test)]
pub(crate) struct FixtureRequests {
    reference: String,
    count: Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(test)]
impl FixtureRequests {
    pub(crate) fn record(config: &gitterm_core::remote::config::RemoteAgentConfig) -> Self {
        let gitterm_core::remote::config::RemoteAgentAuthConfig::Token { token_ref } = &config.auth;
        let reference = token_ref.clone();
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        assert!(
            REQUEST_COUNTS
                .lock()
                .unwrap()
                .insert(reference.clone(), count.clone())
                .is_none()
        );
        Self { reference, count }
    }

    pub(crate) fn count(&self) -> usize {
        self.count.load(std::sync::atomic::Ordering::Relaxed)
    }
}

#[cfg(test)]
impl Drop for FixtureRequests {
    fn drop(&mut self) {
        REQUEST_COUNTS.lock().unwrap().remove(&self.reference);
    }
}

#[cfg(test)]
pub(crate) fn record_fixture_request(reference: &str) {
    if let Some(count) = REQUEST_COUNTS.lock().unwrap().get(reference) {
        count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(test)]
pub(crate) fn attach_fixture_scope(
    cx: &mut gpui::VisualTestContext,
    checkout: &std::path::Path,
    linked_checkouts: &[&std::path::Path],
) -> (tempfile::TempDir, crate::chat::agent_fixture::AgentFixture) {
    let sandbox = tempfile::tempdir_in("/private/tmp").unwrap();
    let source = sandbox.path().join("desktop");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(
        source.join("workspaces.json"),
        serde_json::json!({
            "workspaces": [{"name": "Fixture Repo", "abbrev": "F", "color": "blue",
                "dir": checkout, "repos": linked_checkouts, "tabs": [], "active": true }],
            "active_workspace": 0,
        })
        .to_string(),
    )
    .unwrap();
    let (agent, desktop) =
        crate::chat::agent_fixture::AgentFixture::desktop(sandbox.path(), &source);
    let workspace_uid = desktop.committed_workspaces().wait().unwrap().workspaces[0]
        .workspace_uid
        .clone()
        .unwrap();
    let backend = crate::remote_client::fixture_backend(agent.config.clone());
    cx.update(|_, cx| {
        cx.set_global(FixtureScope(
            Scope {
                backend,
                workspace_uid,
            },
            std::sync::Arc::new(
                tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .worker_threads(1)
                    .build()
                    .unwrap(),
            ),
        ))
    });
    (sandbox, agent)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(path: &str, code: &str) -> GitFileStatus {
        GitFileStatus {
            path: path.into(),
            status: code.into(),
            is_staged: false,
        }
    }

    #[test]
    fn repo_status_delta_applies_positions_after_duplicate_removal() {
        let mut files = vec![
            status("same", "M"),
            status("removed", "M"),
            status("same", "D"),
        ];
        let group = Group::Unstaged as i32;
        apply_files(
            &mut files,
            vec![
                pb::RepoFileChange {
                    group,
                    path: "removed".into(),
                    occurrence: 0,
                    row: None,
                    position: 0,
                },
                pb::RepoFileChange {
                    group,
                    path: "same".into(),
                    occurrence: 1,
                    position: 0,
                    row: Some(pb::GitFileStatus {
                        path: "same".into(),
                        status: "A".into(),
                        is_staged: false,
                    }),
                },
                pb::RepoFileChange {
                    group,
                    path: "new".into(),
                    occurrence: 0,
                    position: 2,
                    row: Some(pb::GitFileStatus {
                        path: "new".into(),
                        status: "M".into(),
                        is_staged: false,
                    }),
                },
            ],
        );
        assert_eq!(
            files,
            [status("same", "A"), status("same", "M"), status("new", "M")]
        );
    }
}

#[cfg(test)]
mod demand_tests {
    use super::*;
    use pb::RepoDemandEvent as Event;

    #[test]
    fn unsent_refresh_survives_a_weaker_demand_and_is_sent_once() {
        for (first, then) in [
            (Event::EnterGit, Event::Unspecified),
            (Event::Wake, Event::Input),
            (Event::ContextChanged, Event::EnterGit),
        ] {
            let (pending, _interest) = watch::channel(Demand {
                focused: false,
                event: Event::Unspecified,
            });
            pending.send_modify(|demand| demand.merge(true, first));
            pending.send_modify(|demand| demand.merge(false, then));
            let sent = Demand::take(&pending);
            assert_eq!(sent.event, first);
            assert!(!sent.focused, "the latest visibility wins");
            assert_eq!(Demand::take(&pending).event, Event::Unspecified);
        }
    }
}
