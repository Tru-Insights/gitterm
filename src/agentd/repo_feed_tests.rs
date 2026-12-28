use super::super::protocol::v6::{self as pb, repo_client::RepoClient};
use super::*;
use std::os::unix::fs::PermissionsExt;
use tokio::time::{sleep, timeout, Duration};
use tonic::transport::Channel;

struct Fixture {
    _temp: tempfile::TempDir,
    checkout: PathBuf,
    address: std::net::SocketAddr,
    service: GitTermAgentService,
    server: tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
    client: RepoClient<Channel>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Fixture {
    async fn new() -> Self {
        Self::setup(false, None).await
    }

    async fn setup(nested: bool, stub: Option<(&str, Duration)>) -> Self {
        Self::setup_with_saved_tab(nested, stub, false).await
    }

    async fn setup_with_saved_tab(
        nested: bool,
        stub: Option<(&str, Duration)>,
        saved_tab: bool,
    ) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-qb", "main"]);
        let checkout = if nested {
            let nested = repo.join("plain");
            std::fs::create_dir(&nested).unwrap();
            nested
        } else {
            repo
        }
        .canonicalize()
        .unwrap();
        let mut tabs = Vec::new();
        if saved_tab {
            let external = temp.path().join("external");
            std::fs::create_dir(&external).unwrap();
            git(&external, &["init", "-qb", "external"]);
            tabs.push(serde_json::json!({"dir":external, "session_uid":"external-tab"}));
        }
        let document = serde_json::json!({"active_workspace":0, "workspaces":[{
            "name":"Fixture", "abbrev":"F", "color":"Blue", "dir":checkout, "workspace_uid":"repo-fixture", "tabs":tabs
        }]});
        std::fs::write(temp.path().join("workspaces.json"), document.to_string()).unwrap();
        let mut service = GitTermAgentService::new("fixture".into());
        if let Some((script, deadline)) = stub {
            let bin = temp.path().join("bin");
            std::fs::create_dir(&bin).unwrap();
            let executable = bin.join("git");
            std::fs::write(&executable, script).unwrap();
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
            service.repo_feeds = Arc::new(super::super::repo_feed::checkout::Feeds::with_test_git(
                bin, deadline,
            ));
        }
        let service = tests::workspace_test_service(service, temp.path()).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(serve_bound(
            service.clone(),
            Arc::new("fixture-shared".into()),
            Arc::new("fixture-own".into()),
            listener,
        ));
        let client = timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(client) = RepoClient::connect(format!("http://{address}")).await {
                    break client;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        Self {
            _temp: temp,
            checkout,
            address,
            service,
            server,
            client,
        }
    }

    async fn watch(&mut self) -> tonic::Streaming<pb::RepoCheckoutEvent> {
        self.watch_fields(&[pb::RepoField::Status]).await
    }

    async fn watch_fields(
        &mut self,
        fields: &[pb::RepoField],
    ) -> tonic::Streaming<pb::RepoCheckoutEvent> {
        let request = pb::RepoWatchCheckoutRequest {
            workspace_uid: "repo-fixture".into(),
            checkout: self.checkout.to_str().unwrap().into(),
            fields: fields.iter().map(|field| *field as i32).collect(),
            focused: true,
            from: None,
        };
        self.client
            .watch_checkout(shared(request))
            .await
            .unwrap()
            .into_inner()
    }

    fn worktrees(&self, paths: &[&str]) {
        git(
            &self.checkout,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "fixture",
            ],
        );
        for (index, path) in paths.iter().enumerate() {
            git(
                &self.checkout,
                &["worktree", "add", "-qb", &format!("fixture-{index}"), path],
            );
        }
    }

    async fn wake(&mut self, stream_id: String) {
        self.client
            .set_demand(shared(pb::RepoSetDemandRequest {
                stream_id,
                focused: None,
                event: pb::RepoDemandEvent::Wake as i32,
            }))
            .await
            .unwrap();
    }
}

fn git(root: &Path, args: &[&str]) {
    let output = gitterm_core::git_status::git_command()
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn until(mut condition: impl FnMut() -> bool) {
    // Long enough for one retry after a slow Git start, shorter than the stubs' 30 s hang.
    timeout(Duration::from_secs(20), async {
        while !condition() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

fn snapshot(event: pb::RepoCheckoutEvent) -> pb::RepoCheckoutSnapshot {
    match event.update {
        Some(pb::repo_checkout_event::Update::Snapshot(snapshot)) => snapshot,
        _ => panic!("expected a checkout snapshot"),
    }
}

fn shared<T>(value: T) -> Request<T> {
    let mut request = Request::new(value);
    request
        .metadata_mut()
        .insert("gitterm-stage7", "v1".parse().unwrap());
    request
        .metadata_mut()
        .insert("authorization", "Bearer fixture-shared".parse().unwrap());
    request
}

async fn event(feed: &mut tonic::Streaming<pb::RepoCheckoutEvent>) -> pb::RepoCheckoutEvent {
    timeout(Duration::from_secs(3), feed.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}

async fn recovery_event(
    feed: &mut tonic::Streaming<pb::RepoCheckoutEvent>,
) -> pb::RepoCheckoutEvent {
    timeout(Duration::from_secs(30), feed.message())
        .await
        .expect("the next normal status poll should recover")
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn repo_feed_shared_by_two_clients() {
    let mut test = Fixture::new().await;
    let mut first = test.watch().await;
    let snapshot = event(&mut first).await;
    let mut second = test.watch().await;
    assert_eq!(event(&mut second).await.revision, snapshot.revision);
    assert_eq!(
        test.service
            .repo_feeds()
            .collects
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    std::fs::write(test.checkout.join("changed.txt"), "changed").unwrap();
    test.wake(snapshot.stream_id).await;
    let one = event(&mut first).await;
    let two = event(&mut second).await;
    assert_eq!(one.revision, two.revision);
    assert_eq!(
        test.service
            .repo_feeds()
            .collects
            .load(std::sync::atomic::Ordering::Relaxed),
        2
    );
    let Some(pb::repo_checkout_event::Update::Delta(delta)) = one.update else {
        panic!("expected the changed file delta");
    };
    let files = delta.status.unwrap().files;
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, "changed.txt");
}

#[tokio::test]
async fn repo_feed_nested_plain_folder_runs_zero_git_and_detects_init() {
    let mut fixture = Fixture::setup(
        true,
        Some((
            r#"#!/bin/sh
echo "$*" >> "${0%/*}/calls"
exec /usr/bin/git "$@"
"#,
            Duration::from_secs(3),
        )),
    )
    .await;
    let mut feed = fixture
        .watch_fields(&[pb::RepoField::Status, pb::RepoField::Worktrees])
        .await;
    let first_event = event(&mut feed).await;
    let first = snapshot(first_event);
    let status = first.status.unwrap();
    assert!(!status.is_git_repo);
    assert_eq!(status.root, fixture.checkout.to_string_lossy());
    assert_eq!(status.repo_name, "plain");
    assert_eq!(status.branch_name, "main");
    assert!(first.worktrees.unwrap().worktrees.is_empty());
    let calls = fixture._temp.path().join("bin/calls");
    assert!(
        !calls.exists(),
        "a plain folder must spawn zero Git processes"
    );

    tokio::time::pause();
    git(&fixture.checkout, &["init", "-qb", "discovered"]);
    tokio::time::advance(Duration::from_secs(19)).await;
    assert!(!calls.exists(), "the non-repo poll must wait 20 seconds");
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::time::resume();
    let Some(pb::repo_checkout_event::Update::Delta(delta)) = event(&mut feed).await.update else {
        panic!("expected Git initialization to update the existing feed");
    };
    assert_eq!(delta.status.unwrap().is_git_repo, Some(true));
    assert!(calls.exists());
}

#[tokio::test]
async fn repo_feed_slow_worktree_sweep_publishes_status_and_stops_without_demand() {
    let mut fixture = Fixture::setup(
        false,
        Some((
            r#"#!/bin/sh
case "$PWD" in
  */trees/*)
    echo "$PWD" >> "${0%/*}/calls"
    while [ ! -f "${0%/*}/release" ]; do /bin/sleep 0.02; done
    ;;
esac
exec /usr/bin/git "$@"
"#,
            Duration::from_secs(8),
        )),
    )
    .await;
    fixture.worktrees(&["trees/one", "trees/two"]);
    assert!(fixture.checkout.join("trees/one/.git").is_file());
    let bin = fixture._temp.path().join("bin");
    let calls = bin.join("calls");
    let release = bin.join("release");
    let mut both = fixture
        .watch_fields(&[pb::RepoField::Status, pb::RepoField::Worktrees])
        .await;
    let first = event(&mut both).await;
    let stream_id = first.stream_id.clone();
    let first = snapshot(first);
    assert!(first.status.unwrap().is_git_repo);
    assert!(first.worktrees.is_none());
    until(|| calls.exists()).await;

    std::fs::write(fixture.checkout.join("changed.txt"), "change").unwrap();
    fixture.wake(stream_id).await;
    let Some(pb::repo_checkout_event::Update::Delta(delta)) = event(&mut both).await.update else {
        panic!("expected a status delta while worktrees were blocked");
    };
    assert!(delta
        .status
        .unwrap()
        .files
        .iter()
        .any(|row| row.path == "changed.txt"));
    assert!(delta.worktrees.is_none());
    std::fs::write(&release, "").unwrap();
    let rows = snapshot(event(&mut both).await).worktrees.unwrap();
    assert_eq!(rows.worktrees.len(), 3);
    assert!(rows.worktrees.iter().all(|row| row.available));

    let mut status_only = fixture.watch().await;
    let _ = event(&mut status_only).await;
    std::fs::remove_file(&calls).unwrap();
    std::fs::remove_file(&release).unwrap();
    let feeds = fixture.service.repo_feeds();
    feeds.refresh_worktrees(&fixture.checkout);
    until(|| calls.exists()).await;
    drop(both);
    until(|| feeds.worktree_demand_ended(&fixture.checkout)).await;
    std::fs::write(&release, "").unwrap();
    until(|| !feeds.has_sweep(&fixture.checkout)).await;
    assert_eq!(std::fs::read_to_string(calls).unwrap().lines().count(), 1);
}

#[tokio::test]
async fn repo_feed_kills_hung_git_and_allows_reconnect() {
    let mut fixture = Fixture::setup(
        false,
        Some((
            r#"#!/bin/sh
if [ -f "${0%/*}/hang" ]; then
    echo $$ > "${0%/*}/pid"
    exec /bin/sleep 30
fi
exec /usr/bin/git "$@"
"#,
            // Also covers healthy reads, which are slow under a full suite.
            Duration::from_millis(1500),
        )),
    )
    .await;
    let bin = fixture._temp.path().join("bin");
    std::fs::write(bin.join("hang"), "").unwrap();
    let mut feed = fixture.watch().await;
    until(|| bin.join("pid").exists()).await;
    let pid = std::fs::read_to_string(bin.join("pid")).unwrap();
    until(|| {
        let output = std::process::Command::new("/bin/ps")
            .args(["-o", "stat=", "-p", pid.trim()])
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&output.stdout);
        !output.status.success() || state.trim().is_empty() || state.trim().starts_with('Z')
    })
    .await;
    std::fs::remove_file(bin.join("hang")).unwrap();
    assert!(
        snapshot(recovery_event(&mut feed).await)
            .status
            .unwrap()
            .is_git_repo
    );
}

#[tokio::test]
async fn repo_feed_status_failure_keeps_snapshot_and_recovers() {
    let mut fixture = Fixture::setup(
        false,
        Some((
            r#"#!/bin/sh
if [ -f "${0%/*}/hang" ]; then
    echo $$ > "${0%/*}/pid"
    exec /bin/sleep 30
fi
exec /usr/bin/git "$@"
"#,
            // Also covers healthy reads, which are slow under a full suite.
            Duration::from_millis(1500),
        )),
    )
    .await;
    let bin = fixture._temp.path().join("bin");
    let mut feed = fixture.watch().await;
    // One slow healthy read is retried later than `event` waits.
    let initial_event = recovery_event(&mut feed).await;
    let stream_id = initial_event.stream_id.clone();
    let initial = snapshot(initial_event);
    std::fs::write(fixture.checkout.join("recovered.txt"), "change").unwrap();
    std::fs::write(bin.join("hang"), "").unwrap();
    fixture.wake(stream_id).await;
    until(|| bin.join("pid").exists()).await;
    let mut observer = fixture.watch().await;
    let held = snapshot(event(&mut observer).await);
    assert_eq!(held.status, initial.status);
    let pid = std::fs::read_to_string(bin.join("pid")).unwrap();
    until(|| {
        !std::process::Command::new("/bin/kill")
            .args(["-0", pid.trim()])
            .output()
            .unwrap()
            .status
            .success()
    })
    .await;
    std::fs::remove_file(bin.join("hang")).unwrap();
    let update = recovery_event(&mut feed).await;
    assert!(matches!(
        update.update,
        Some(pb::repo_checkout_event::Update::Delta(_))
    ));
}

#[tokio::test]
async fn repo_feed_deleted_checkout_ends_stream() {
    let mut fixture = Fixture::new().await;
    let mut feed = fixture.watch().await;
    let snapshot = event(&mut feed).await;
    std::fs::remove_dir_all(&fixture.checkout).unwrap();
    fixture.wake(snapshot.stream_id).await;
    let error = timeout(Duration::from_secs(3), feed.message())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::Unavailable);
}

#[tokio::test]
async fn repo_feed_sweep_timeout_keeps_previous_row_values() {
    let mut fixture = Fixture::setup(
        false,
        Some((
            r#"#!/bin/sh
case "$PWD" in
  */trees/one)
    if [ -f "${0%/*}/hang" ]; then
        echo $$ > "${0%/*}/pid"
        exec /bin/sleep 30
    fi
    ;;
esac
exec /usr/bin/git "$@"
"#,
            // Also covers the healthy reads below, which are slow under a full suite.
            Duration::from_millis(1500),
        )),
    )
    .await;
    fixture.worktrees(&["trees/one"]);
    std::fs::write(fixture.checkout.join("trees/one/dirty.txt"), "change").unwrap();
    let mut feed = fixture
        .watch_fields(&[pb::RepoField::Status, pb::RepoField::Worktrees])
        .await;
    let first = snapshot(recovery_event(&mut feed).await);
    let rows = snapshot(recovery_event(&mut feed).await).worktrees.unwrap();
    let prior = rows
        .worktrees
        .iter()
        .find(|row| row.path.ends_with("trees/one"))
        .unwrap();
    assert!(prior.available);
    assert_eq!(prior.untracked, 1);

    let bin = fixture._temp.path().join("bin");
    std::fs::write(bin.join("hang"), "").unwrap();
    fixture
        .service
        .repo_feeds()
        .refresh_worktrees(&fixture.checkout);
    until(|| bin.join("pid").exists()).await;
    let pid = std::fs::read_to_string(bin.join("pid")).unwrap();
    until(|| {
        !std::process::Command::new("/bin/kill")
            .args(["-0", pid.trim()])
            .output()
            .unwrap()
            .status
            .success()
    })
    .await;
    let mut observer = fixture
        .watch_fields(&[pb::RepoField::Status, pb::RepoField::Worktrees])
        .await;
    let after = snapshot(event(&mut observer).await).worktrees.unwrap();
    let retained = after
        .worktrees
        .iter()
        .find(|row| row.path.ends_with("trees/one"))
        .unwrap();
    assert_eq!(retained.available, prior.available);
    assert_eq!(retained.staged, prior.staged);
    assert_eq!(retained.unstaged, prior.unstaged);
    assert_eq!(retained.untracked, prior.untracked);
    assert!(first.status.is_some());
}

#[tokio::test]
async fn repo_feed_no_change_no_delta() {
    let mut test = Fixture::new().await;
    let mut feed = test.watch().await;
    let snapshot = event(&mut feed).await;
    test.wake(snapshot.stream_id).await;
    assert!(timeout(Duration::from_millis(300), feed.message())
        .await
        .is_err());
}

#[tokio::test]
async fn repo_diff_stale_revision_aborted() {
    let mut test = Fixture::new().await;
    let mut feed = test.watch().await;
    let snapshot = event(&mut feed).await;
    std::fs::write(test.checkout.join("changed.txt"), "change").unwrap();
    test.wake(snapshot.stream_id.clone()).await;
    let latest = event(&mut feed).await;
    let result = test
        .client
        .get_diff(shared(pb::RepoGetDiffRequest {
            workspace_uid: "repo-fixture".into(),
            checkout: test.checkout.to_str().unwrap().into(),
            revision: snapshot.revision,
            file: "changed.txt".into(),
            staged: false,
        }))
        .await
        .unwrap_err();
    assert_eq!(result.code(), tonic::Code::Aborted);
    assert!(result.message().contains(&latest.revision.to_string()));
}

#[tokio::test]
async fn repo_feed_review_marks_escaping_symlink_and_continues() {
    let mut fixture = Fixture::new().await;
    let outside = fixture._temp.path().join("outside.txt");
    std::fs::write(&outside, "outside content").unwrap();
    std::os::unix::fs::symlink(&outside, fixture.checkout.join("a-escape")).unwrap();
    let outside_loop = fixture._temp.path().join("outside-loop");
    std::os::unix::fs::symlink("outside-loop", &outside_loop).unwrap();
    std::os::unix::fs::symlink(outside_loop, fixture.checkout.join("b-loop")).unwrap();
    std::fs::write(fixture.checkout.join("z-safe.txt"), "inside content\n").unwrap();
    let mut checkout = fixture.watch().await;
    let revision = event(&mut checkout).await.revision;
    let mut review = fixture
        .client
        .review(shared(pb::RepoReviewRequest {
            workspace_uid: "repo-fixture".into(),
            checkout: fixture.checkout.to_string_lossy().into(),
            revision,
        }))
        .await
        .unwrap()
        .into_inner();
    let patches = timeout(Duration::from_secs(3), async {
        let mut patches = Vec::new();
        while let Some(event) = review.message().await.unwrap() {
            if let Some(pb::repo_review_event::Update::Patch(patch)) = event.update {
                patches.push(patch);
            }
        }
        patches
    })
    .await
    .unwrap();
    assert_eq!(patches.len(), 3);
    for (patch, path) in patches.iter().zip(["a-escape", "b-loop"]) {
        assert_eq!(patch.path, path);
        assert!(patch.truncated && patch.patch.is_empty());
    }
    assert_eq!(patches[2].path, "z-safe.txt");
    assert!(patches[2].patch.contains("inside content"));
}

#[tokio::test]
async fn repo_feed_shared_cannot_remove_worktrees() {
    let mut test = Fixture::new().await;
    let result = test
        .client
        .worktree_action(shared(pb::RepoWorktreeActionRequest {
            request_id: "remove".into(),
            workspace_uid: "repo-fixture".into(),
            checkout: test.checkout.to_str().unwrap().into(),
            worktree: test.checkout.to_str().unwrap().into(),
            action: Some(pb::repo_worktree_action_request::Action::Remove(
                pb::RepoRemoveWorktree::default(),
            )),
        }))
        .await
        .unwrap_err();
    assert_eq!(result.code(), tonic::Code::PermissionDenied);
}

fn fixture_worktree_owner(fixture: &Fixture, agent_root: &Path) -> (GitTermAgentService, String) {
    use super::super::device_identity::{DesktopIdentity, MemoryBinding, OwnerProof};
    use gitterm_core::remote::local_owner::device_proof;
    let identity = DesktopIdentity::new(agent_root, Arc::new(MemoryBinding::default()));
    let secret = [17; 32];
    let owner = identity
        .enroll(
            &OwnerProof::from_local_owner_connection(),
            "fixture-device",
            &secret,
            "fixture",
        )
        .unwrap();
    let proof = device_proof(&owner.device_id, &secret);
    let service = fixture
        .service
        .clone()
        .with_desktop_identity(identity)
        .with_local_host(agent_root, "fixture-own".into())
        .unwrap();
    service
        .local
        .as_ref()
        .unwrap()
        .0
        .install_workspace_catalog(service.workspace_catalog().unwrap().writer());
    let service = service.with_task_host(agent_root).unwrap();
    (service, proof)
}

fn owner_worktree_request(
    fixture: &Fixture,
    worktree: &Path,
    proof: &str,
    id: &str,
    action: pb::repo_worktree_action_request::Action,
) -> Request<pb::RepoWorktreeActionRequest> {
    let mut request = shared(pb::RepoWorktreeActionRequest {
        request_id: id.into(),
        workspace_uid: "repo-fixture".into(),
        checkout: fixture.checkout.to_string_lossy().into_owned(),
        worktree: worktree.to_string_lossy().into_owned(),
        action: Some(action),
    });
    request
        .extensions_mut()
        .insert(super::super::local_owner_server::LocalOwnerConnection {
            peer: "127.0.0.1:12345".parse().unwrap(),
            stores: Default::default(),
        });
    request.metadata_mut().insert(
        gitterm_core::remote::local_owner::DEVICE_METADATA,
        proof.parse().unwrap(),
    );
    request
}

#[tokio::test]
async fn stale_destructive_request_refused() {
    use pb::{repo_server::Repo, repo_worktree_action_request::Action};
    let mut fixture = Fixture::new().await;
    fixture.worktrees(&["trees/removable"]);
    let worktree = fixture.checkout.join("trees/removable");
    let mut checkout = fixture.watch().await;
    let first = event(&mut checkout).await;
    std::fs::write(fixture.checkout.join("advance.txt"), "advance revision").unwrap();
    fixture.wake(first.stream_id).await;
    let latest = event(&mut checkout).await;
    let agent_state = tempfile::tempdir().unwrap();
    let (service, proof) = fixture_worktree_owner(&fixture, agent_state.path());
    let error = service
        .repo_service()
        .unwrap()
        .worktree_action(owner_worktree_request(
            &fixture,
            &worktree,
            &proof,
            "stale-remove",
            Action::Remove(pb::RepoRemoveWorktree {
                revision: first.revision,
                force: false,
            }),
        ))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::Aborted);
    assert!(error.message().contains(&latest.revision.to_string()));
    assert!(worktree.is_dir());
    service.task_host().unwrap().shutdown().await.unwrap();
}

#[tokio::test]
async fn repo_feed_slow_removal_keeps_task_driver_responsive_and_reserves_path() {
    use gitterm_core::task_mcp::{
        CreateTaskRequest, LaunchTaskSessionRequest, ListTasksRequest, TaskControlOperation,
    };
    use pb::{repo_server::Repo, repo_worktree_action_request::Action};

    let mut fixture = Fixture::new().await;
    fixture.worktrees(&["trees/removable"]);
    let worktree = fixture.checkout.join("trees/removable");
    let mut checkout = fixture.watch().await;
    let revision = event(&mut checkout).await.revision;
    let agent_state = tempfile::tempdir().unwrap();
    let (service, proof) = fixture_worktree_owner(&fixture, agent_state.path());
    let host = service.task_host().unwrap();
    let repo = service.repo_service().unwrap();
    let request = |id, action| owner_worktree_request(&fixture, &worktree, &proof, id, action);
    let (started, worker_ready) = tokio::sync::oneshot::channel();
    let (release, held) = std::sync::mpsc::channel();
    *service.repo_feeds().before_worktree_git.lock().unwrap() = Some(Box::new(move || {
        let _ = started.send(());
        let _ = held.recv_timeout(Duration::from_secs(8));
    }));
    let remove = || {
        request(
            "remove",
            Action::Remove(pb::RepoRemoveWorktree {
                revision,
                force: false,
            }),
        )
    };
    let removal = tokio::spawn({
        let repo = repo.clone();
        let request = remove();
        async move { repo.worktree_action(request).await }
    });
    timeout(Duration::from_secs(3), worker_ready)
        .await
        .unwrap()
        .unwrap();

    timeout(
        Duration::from_secs(3),
        host.control(
            None,
            TaskControlOperation::List(ListTasksRequest {
                include_archived: false,
            }),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let conflict = timeout(
        Duration::from_secs(3),
        repo.worktree_action(request(
            "adopt",
            Action::Adopt(pb::RepoAdoptWorktree::default()),
        )),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(conflict.code(), tonic::Code::FailedPrecondition);
    assert!(conflict.message().contains("already pending"));
    let create = TaskControlOperation::Create(CreateTaskRequest {
        title: "conflict".into(),
        objective: "Create from the pending checkout".into(),
        repository_path: worktree.clone(),
        workspace_name: None,
        issue_key: None,
        base_reference: None,
        stopping_boundary: None,
    });
    let conflict = timeout(Duration::from_secs(3), host.control(None, create))
        .await
        .unwrap()
        .unwrap_err();
    assert!(conflict.contains("already pending"));
    let activity = service.health_activity();
    let mut work = activity.subscribe_task_work();
    assert!(!super::super::update::driver::can_drain(
        super::super::update::receipt::UpdatePolicy::WhenIdle,
        &activity.current(),
        work.borrow().count,
    ));
    assert!(!removal.is_finished());

    release.send(()).unwrap();
    let receipt = timeout(Duration::from_secs(3), removal)
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_inner();
    assert_eq!(receipt.request_id, "remove");
    assert!(!worktree.exists());
    assert_eq!(
        repo.worktree_action(remove()).await.unwrap().into_inner(),
        receipt
    );
    work.wait_for(|state| state.count == 0).await.unwrap();
    assert!(activity.close_for_update(false));
    let rejected = host
        .control(
            None,
            TaskControlOperation::LaunchSession(LaunchTaskSessionRequest {
                task_id: "fixture".into(),
                preset_name: None,
                user_model_choice: false,
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(rejected, "Agent updating");
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn repo_feed_principals_and_checkout_scope() {
    use super::super::{
        device_identity::{DesktopIdentity, MemoryBinding, OwnerProof},
        local_owner_server::LocalOwnerConnection,
        phones::{PhoneRegistry, PhoneScope},
    };
    use gitterm_core::remote::local_owner::{device_proof, DEVICE_METADATA};
    use pb::repo_server::Repo;
    use tonic::Code;

    let mut fixture = Fixture::new().await;
    let outsider = fixture._temp.path().join("outside");
    std::fs::create_dir(&outsider).unwrap();
    let escape = fixture.checkout.join("escape");
    std::os::unix::fs::symlink(&outsider, &escape).unwrap();
    let list = |workspace: &str, checkout: &Path| pb::RepoListBranchesRequest {
        workspace_uid: workspace.into(),
        checkout: checkout.to_string_lossy().into_owned(),
        ..Default::default()
    };
    for (workspace, checkout) in [
        ("another-host-workspace", &fixture.checkout),
        ("repo-fixture", &outsider),
        ("repo-fixture", &escape),
    ] {
        assert_eq!(
            fixture
                .client
                .list_branches(shared(list(workspace, checkout)))
                .await
                .unwrap_err()
                .code(),
            Code::PermissionDenied,
        );
    }
    let phones = PhoneRegistry::load(fixture._temp.path()).unwrap();
    let pairing = phones.create_pairing("fixture", PhoneScope::Full).unwrap();
    let phone = phones.redeem(&pairing.code).unwrap();
    let mut request = shared(list("repo-fixture", &fixture.checkout));
    request.metadata_mut().insert(
        "authorization",
        format!("Bearer {}", phone.token).parse().unwrap(),
    );
    assert_eq!(
        fixture
            .client
            .list_branches(request)
            .await
            .unwrap_err()
            .code(),
        Code::Unauthenticated
    );

    let identity = DesktopIdentity::new(fixture._temp.path(), Arc::new(MemoryBinding::default()));
    let secret = [10; 32];
    let receipt = identity
        .enroll(
            &OwnerProof::from_local_owner_connection(),
            "fixture-device",
            &secret,
            "fixture",
        )
        .unwrap();
    let proof = device_proof(&receipt.device_id, &secret);
    let service = fixture.service.clone().with_desktop_identity(identity);
    let repo = service.repo_service().unwrap();
    let request = || {
        let mut request = shared(list("repo-fixture", &fixture.checkout));
        request.extensions_mut().insert(LocalOwnerConnection {
            peer: "127.0.0.1:12345".parse().unwrap(),
            stores: Default::default(),
        });
        request
    };
    assert_eq!(
        repo.list_branches(request()).await.unwrap_err().code(),
        Code::PermissionDenied
    );
    let mut verified = request();
    verified
        .metadata_mut()
        .insert(DEVICE_METADATA, proof.parse().unwrap());
    repo.list_branches(verified).await.unwrap();

    let mut remote = shared(list("repo-fixture", &fixture.checkout));
    remote
        .extensions_mut()
        .insert(tonic::transport::server::TcpConnectInfo {
            local_addr: None,
            remote_addr: Some("192.0.2.1:12345".parse().unwrap()),
        });
    repo.list_branches(remote).await.unwrap();
}

#[tokio::test]
#[allow(clippy::needless_update)] // One macro fills requests with and without other fields.
async fn repo_feed_saved_external_tab_is_local_owner_only() {
    use super::super::{
        device_identity::{DesktopIdentity, MemoryBinding, OwnerProof},
        local_owner_server::LocalOwnerConnection,
        phones::{PhoneRegistry, PhoneScope},
    };
    use gitterm_core::remote::local_owner::{device_proof, DEVICE_METADATA};
    use pb::repo_server::Repo;
    use tonic::Code;

    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("workspace");
    let other_repo = root.path().join("external");
    let nested = other_repo.join("nested");
    std::fs::create_dir(&home).unwrap();
    std::fs::create_dir_all(&nested).unwrap();
    git(&other_repo, &["init", "-qb", "external-branch"]);
    std::fs::write(other_repo.join("external.txt"), "fixture").unwrap();
    let document = serde_json::json!({"active_workspace":0,"workspaces":[{
        "workspace_uid":"fixture-saved-tab", "name":"Fixture", "abbrev":"F", "color":"blue", "dir":home,
        "tabs":[
            {"dir":nested,"session_uid":"external-tab","catalog_tab_id":"nested-tab"},
            {"dir":other_repo,"session_uid":"other-tab","catalog_tab_id":"root-tab"}
        ]
    }]});
    std::fs::write(root.path().join("workspaces.json"), document.to_string()).unwrap();
    let identity = DesktopIdentity::new(root.path(), Arc::new(MemoryBinding::default()));
    let secret = [23; 32];
    let enrollment = identity
        .enroll(
            &OwnerProof::from_local_owner_connection(),
            "fixture",
            &secret,
            "fixture",
        )
        .unwrap();
    let proof = device_proof(&enrollment.device_id, &secret);
    let agent_state = tempfile::tempdir().unwrap();
    let service = GitTermAgentService::new("fixture".into())
        .with_local_host(agent_state.path(), "fixture-owner".into())
        .unwrap()
        .with_desktop_identity(identity);
    let service = tests::workspace_test_service(service, root.path())
        .await
        .with_task_host(agent_state.path())
        .unwrap();
    let repo = service.repo_service().unwrap();
    fn owner_request<T>(message: T, proof: &str) -> Request<T> {
        let mut request = shared(message);
        request.extensions_mut().insert(LocalOwnerConnection {
            peer: "127.0.0.1:12345".parse().unwrap(),
            stores: Default::default(),
        });
        request
            .metadata_mut()
            .insert(DEVICE_METADATA, proof.parse().unwrap());
        request
    }
    let request = |path: &Path| pb::RepoWatchCheckoutRequest {
        workspace_uid: "fixture-saved-tab".into(),
        checkout: path.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let owner = |path: &Path| owner_request(request(path), &proof);
    let phones = PhoneRegistry::load(root.path()).unwrap();
    let pairing = phones.create_pairing("fixture", PhoneScope::Full).unwrap();
    let phone = phones.redeem(&pairing.code).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve_bound(
        service.clone(),
        Arc::new("fixture-shared".into()),
        Arc::new("fixture-owner".into()),
        listener,
    ));
    let mut client = timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(client) = RepoClient::connect(format!("http://{address}")).await {
                break client;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    for (bearer, code) in [
        ("Bearer fixture-shared".into(), Code::PermissionDenied),
        (format!("Bearer {}", phone.token), Code::Unauthenticated),
    ] {
        macro_rules! refused {
            ($method:ident, $message:ident) => {{
                let mut request = shared(pb::$message {
                    workspace_uid: "fixture-saved-tab".into(),
                    checkout: nested.to_string_lossy().into_owned(),
                    ..Default::default()
                });
                request
                    .metadata_mut()
                    .insert("authorization", bearer.parse().unwrap());
                assert_eq!(client.$method(request).await.err().unwrap().code(), code);
            }};
        }
        refused!(watch_checkout, RepoWatchCheckoutRequest);
        refused!(get_diff, RepoGetDiffRequest);
        refused!(review, RepoReviewRequest);
        refused!(list_branches, RepoListBranchesRequest);
    }
    let unrelated = root.path().join("unrelated");
    std::fs::create_dir(&unrelated).unwrap();
    assert_eq!(
        repo.watch_checkout(owner(&unrelated))
            .await
            .err()
            .unwrap()
            .code(),
        Code::PermissionDenied
    );
    for path in [&nested, &other_repo] {
        use tokio_stream::StreamExt as _;
        let mut stream = repo.watch_checkout(owner(path)).await.unwrap().into_inner();
        let event = timeout(Duration::from_secs(3), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let revision = event.revision;
        let status = snapshot(event).status.unwrap();
        assert!(status.is_git_repo);
        assert_eq!(Path::new(&status.root), other_repo.canonicalize().unwrap());
        assert!(status
            .untracked
            .iter()
            .any(|file| file.path == "external.txt"));
        macro_rules! owner_read {
            ($method:ident, $message:ident $(, $field:ident: $value:expr)* $(,)?) => {{
                repo.$method(owner_request(pb::$message {
                    workspace_uid: "fixture-saved-tab".into(),
                    checkout: path.to_string_lossy().into_owned(),
                    $($field: $value,)*
                    ..Default::default()
                }, &proof)).await
            }};
        }
        owner_read!(get_diff, RepoGetDiffRequest, revision: revision, file: "external.txt".into())
            .unwrap();
        owner_read!(review, RepoReviewRequest, revision: revision).unwrap();
        owner_read!(list_branches, RepoListBranchesRequest).unwrap();
        let error = owner_read!(
            worktree_action, RepoWorktreeActionRequest,
            request_id: "saved-tab-adoption".into(),
            worktree: other_repo.to_string_lossy().into_owned(),
            action: Some(pb::repo_worktree_action_request::Action::Adopt(pb::RepoAdoptWorktree::default())),
        )
        .unwrap_err();
        assert_eq!(error.code(), Code::PermissionDenied);
        assert_eq!(
            error.message(),
            "Worktree actions need a workspace repository grant"
        );
    }
    // Closing the first tab must not end the status of another tab in the
    // same checkout. Closing the last one must.
    use tokio_stream::StreamExt as _;
    let mut stream = repo
        .watch_checkout(owner(&other_repo))
        .await
        .unwrap()
        .into_inner();
    timeout(Duration::from_secs(3), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let catalog = service.workspace_catalog().unwrap().writer();
    for (tab, ends) in [("nested-tab", false), ("root-tab", true)] {
        let current = catalog.snapshot().unwrap();
        catalog
            .mutate(
                Some(current.catalog_id.clone()),
                "fixture".into(),
                format!("close-{tab}"),
                current.revision,
                gitterm_core::remote::catalog::Mutation::EditDesktopTabs {
                    workspace_uid: "fixture-saved-tab".into(),
                    upsert: Vec::new(),
                    remove: vec![tab.into()],
                    order: None,
                },
            )
            .await
            .unwrap();
        let next = timeout(Duration::from_secs(1), stream.next()).await;
        if ends {
            let error = next.unwrap().unwrap().unwrap_err();
            assert_eq!(error.code(), Code::PermissionDenied);
        } else {
            assert!(next.is_err(), "closing another tab ended the stream");
        }
    }
    server.abort();
    service.task_host().unwrap().shutdown().await.unwrap();
}

#[tokio::test]
async fn repo_feed_aggregate_review_does_not_read_external_untracked_symlinks() {
    let mut fixture = Fixture::new().await;
    let output = std::process::Command::new("git")
        .current_dir(&fixture.checkout)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            "base",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let secret = fixture._temp.path().join("foreign");
    std::fs::write(&secret, "outside content").unwrap();
    std::os::unix::fs::symlink(secret, fixture.checkout.join("external.txt")).unwrap();
    let response = fixture
        .client
        .aggregate_review(shared(pb::RepoAggregateReviewRequest {
            workspace_uid: "repo-fixture".into(),
            checkout: fixture.checkout.to_string_lossy().into_owned(),
            base: None,
            source: Some(pb::repo_aggregate_review_request::Source::Uncommitted(true)),
        }))
        .await
        .unwrap()
        .into_inner();
    let file = response
        .files
        .iter()
        .find(|file| file.path == "external.txt")
        .unwrap();
    assert!(file.hunks.is_empty());
    assert!(file.note.as_deref().unwrap().contains("outside"));
}

#[tokio::test]
async fn repo_feed_resumed_stream_has_a_fresh_demand_id() {
    let mut test = Fixture::new().await;
    let mut first = test.watch().await;
    let snapshot = event(&mut first).await;
    let mut resumed = test
        .client
        .watch_checkout(shared(pb::RepoWatchCheckoutRequest {
            workspace_uid: "repo-fixture".into(),
            checkout: test.checkout.to_string_lossy().into(),
            fields: vec![pb::RepoField::Status as i32],
            focused: true,
            from: snapshot.cursor,
        }))
        .await
        .unwrap()
        .into_inner();
    let ready = event(&mut resumed).await;
    assert_eq!(ready.revision, snapshot.revision);
    assert!(ready.update.is_none());
    assert_ne!(ready.stream_id, snapshot.stream_id);
    test.wake(ready.stream_id).await;
}

#[tokio::test]
async fn repo_feed_relay_reads_upstream_and_refuses_worktree_actions() {
    use crate::agentd::{local_owner_server, stage4::rpc_tests};
    use gitterm_core::remote::{local_owner, metadata::CONNECTION};
    use gitterm_core::stage4;

    let upstream = Fixture::setup_with_saved_tab(false, None, true).await;
    std::fs::write(upstream.checkout.join("upstream.txt"), "fixture").unwrap();
    let desktop = rpc_tests::fixture_with(b"{}", true).await;
    desktop.services.activate(None, true).await.unwrap();
    let connection = desktop
        .services
        .host
        .connections()
        .unwrap()
        .upsert(
            "fixture",
            pb::ConnectionUpsertRequest {
                request_id: "fixture-repo-relay".into(),
                row: Some(pb::ConnectionRow {
                    name: "Repo upstream".into(),
                    endpoint: format!("http://{}", upstream.address),
                    ..Default::default()
                }),
                credential: Some(pb::connection_upsert_request::Credential::Token(
                    "fixture-shared".into(),
                )),
            },
        )
        .unwrap()
        .row
        .unwrap()
        .id;
    let service = tests::workspace_test_service(
        GitTermAgentService::new("fixture relay".into()),
        &desktop._dir.path().join("desktop"),
    )
    .await;
    let catalog = service.workspace_catalog_rpc();
    let service = service.with_stage4_fixture(desktop.services.clone(), catalog);
    let bound = local_owner_server::bind(desktop.services.host.root())
        .await
        .unwrap();
    let address = bound.local_addr().unwrap();
    let server = tokio::spawn(local_owner_server::serve(
        service,
        desktop.services.identity.clone().unwrap(),
        Arc::new("fixture-owner".into()),
        bound,
    ));
    let channel = local_owner::channel(address, "fixture-owner".into(), None)
        .await
        .unwrap();
    let mut client = RepoClient::new(channel);
    fn request<T>(message: T, proof: &str, connection: &str) -> Request<T> {
        let mut request = rpc_tests::request(message, false, Some(proof));
        let metadata = request.metadata_mut();
        metadata.insert("gitterm-stage7", "v1".parse().unwrap());
        metadata.insert(CONNECTION, connection.parse().unwrap());
        metadata.insert(
            stage4::STORES_HEADER,
            stage4::stores_header_value(stage4::CLIENT_STORES)
                .parse()
                .unwrap(),
        );
        request
    }
    let proof = &desktop.proofs[0];
    let mut stream = client
        .watch_checkout(request(
            pb::RepoWatchCheckoutRequest {
                workspace_uid: "repo-fixture".into(),
                checkout: upstream.checkout.to_string_lossy().into_owned(),
                ..Default::default()
            },
            proof,
            &connection,
        ))
        .await
        .unwrap()
        .into_inner();
    let snapshot = event(&mut stream).await;
    let Some(pb::repo_checkout_event::Update::Snapshot(checkout)) = snapshot.update else {
        panic!("expected upstream checkout snapshot");
    };
    assert_eq!(checkout.status.unwrap().untracked[0].path, "upstream.txt");
    let external = upstream._temp.path().join("external");
    macro_rules! refused {
        ($method:ident, $message:ident) => {{
            let response = client
                .$method(request(
                    pb::$message {
                        workspace_uid: "repo-fixture".into(),
                        checkout: external.to_string_lossy().into_owned(),
                        ..Default::default()
                    },
                    proof,
                    &connection,
                ))
                .await;
            assert_eq!(
                response.err().unwrap().code(),
                tonic::Code::PermissionDenied
            );
        }};
    }
    refused!(watch_checkout, RepoWatchCheckoutRequest);
    refused!(get_diff, RepoGetDiffRequest);
    refused!(review, RepoReviewRequest);
    refused!(list_branches, RepoListBranchesRequest);
    client
        .set_demand(request(
            pb::RepoSetDemandRequest {
                stream_id: snapshot.stream_id,
                focused: Some(true),
                ..Default::default()
            },
            proof,
            &connection,
        ))
        .await
        .unwrap();
    let error = client
        .worktree_action(request(
            pb::RepoWorktreeActionRequest::default(),
            proof,
            &connection,
        ))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::PermissionDenied);
    assert_eq!(error.message(), "service cannot be relayed");
    server.abort();
}

#[tokio::test]
#[ignore = "isolated Repo latency benchmark"]
async fn repo_bench() {
    use gitterm_core::{
        git_diff::collect_file_diff,
        git_status::{collect_repo_status_with, StatusReadOptions},
    };
    use tokio::time::Instant;

    let mut fixture = Fixture::new().await;
    let files = fixture.checkout.join("files");
    std::fs::create_dir(&files).unwrap();
    for index in 0..3000 {
        std::fs::write(files.join(format!("{index}.txt")), "fixture\n").unwrap();
    }
    let changed_path = fixture.checkout.join("changed.txt");
    let base = "fixture line\n".repeat(1500);
    let changed = "replacement line\n".repeat(1500);
    std::fs::write(&changed_path, &base).unwrap();
    git(&fixture.checkout, &["add", "."]);
    fixture.worktrees(&[]);

    let feeds = fixture.service.repo_feeds().clone();
    let (record, collected) = tokio::sync::watch::channel(Instant::now());
    *feeds.after_status_git.lock().unwrap() = Some(record);
    let mut direct_status = Vec::new();
    let mut feed_status = Vec::new();
    let mut direct_diff = Vec::new();
    let mut feed_diff = Vec::new();
    let mut delta = Vec::new();

    for iteration in 0..55 {
        let started = Instant::now();
        assert!(collect_repo_status_with(
            &fixture.checkout,
            StatusReadOptions { fsmonitor: false },
        )
        .unstaged
        .is_empty());
        let local_status = started.elapsed();
        let started = Instant::now();
        let mut stream = fixture.watch().await;
        let snapshot = event(&mut stream).await;
        let remote_status = started.elapsed();
        assert!(matches!(
            snapshot.update,
            Some(pb::repo_checkout_event::Update::Snapshot(_))
        ));

        std::fs::write(&changed_path, &changed).unwrap();
        fixture.wake(snapshot.stream_id).await;
        let event = event(&mut stream).await;
        let post_collect = collected.borrow().elapsed();
        assert!(matches!(
            event.update,
            Some(pb::repo_checkout_event::Update::Delta(_))
        ));
        let started = Instant::now();
        let lines = collect_file_diff(&fixture.checkout, "changed.txt", false, 3000);
        let local_diff = started.elapsed();
        let started = Instant::now();
        let response = fixture
            .client
            .get_diff(shared(pb::RepoGetDiffRequest {
                workspace_uid: "repo-fixture".into(),
                checkout: fixture.checkout.to_string_lossy().into_owned(),
                revision: event.revision,
                file: "changed.txt".into(),
                staged: false,
            }))
            .await
            .unwrap()
            .into_inner();
        let remote_diff = started.elapsed();
        assert!(!lines.is_empty());
        assert!(!response.lines.is_empty());

        drop(stream);
        until(|| feeds.current_revision(&fixture.checkout) == 0).await;
        std::fs::write(&changed_path, &base).unwrap();
        if iteration >= 5 {
            direct_status.push(local_status);
            feed_status.push(remote_status);
            direct_diff.push(local_diff);
            feed_diff.push(remote_diff);
            delta.push(post_collect);
        }
    }

    fn percentiles(mut samples: Vec<Duration>) -> (f64, f64) {
        samples.sort_unstable();
        let millis = |index: usize| samples[index].as_secs_f64() * 1000.0;
        (millis(24), millis(47))
    }
    let direct_status = percentiles(direct_status);
    let feed_status = percentiles(feed_status);
    let direct_diff = percentiles(direct_diff);
    let feed_diff = percentiles(feed_diff);
    let delta = percentiles(delta);
    eprintln!("Repo fixture p50/p95 ms: clean status direct {direct_status:.3?}, feed {feed_status:.3?}; diff direct {direct_diff:.3?}, RPC {feed_diff:.3?}; delta after collect {delta:.3?}");
    assert!(feed_status.1 <= direct_status.1 + 10.0);
    assert!(feed_diff.1 <= direct_diff.1 + 10.0);
    assert!(delta.1 <= 5.0);
}

#[tokio::test]
async fn repo_feed_branch_watch_scoped_snapshot_and_reset() {
    let mut fixture = Fixture::new().await;
    std::fs::write(fixture.checkout.join("added.txt"), "test").unwrap();
    let request = |branches, from| {
        shared(pb::RepoWatchBranchesRequest {
            workspace_uid: "repo-fixture".into(),
            branches,
            from,
        })
    };
    let mut empty = fixture
        .client
        .watch_branches(request(vec![], None))
        .await
        .unwrap()
        .into_inner();
    let snapshot = timeout(Duration::from_secs(3), empty.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(snapshot.snapshot && snapshot.branches.is_empty());
    let mut stream = fixture
        .client
        .watch_branches(request(
            vec![pb::RepoWatchBranch {
                checkout: fixture.checkout.to_str().unwrap().into(),
                task_base: None,
            }],
            snapshot.cursor,
        ))
        .await
        .unwrap()
        .into_inner();
    let snapshot = timeout(Duration::from_secs(3), stream.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(snapshot.snapshot && snapshot.reset);
    assert_eq!(snapshot.branches.len(), 1);
    assert_eq!(snapshot.branches[0].untracked, 1);
    assert!(snapshot.branches[0].status_available);
}

#[tokio::test]
async fn repo_feed_lists_untracked_remote_branches_for_review() {
    let mut fixture = Fixture::new().await;
    fixture.worktrees(&[]);
    git(
        &fixture.checkout,
        &["update-ref", "refs/remotes/origin/review-base", "HEAD"],
    );
    git(
        &fixture.checkout,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/review-base",
        ],
    );
    let reply = fixture
        .client
        .list_branches(shared(pb::RepoListBranchesRequest {
            include_remote_refs: true,
            workspace_uid: "repo-fixture".into(),
            checkout: fixture.checkout.to_string_lossy().into_owned(),
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(reply.remote_refs, ["origin/review-base"]);
    assert!(reply
        .branches
        .iter()
        .all(|branch| branch.upstream.is_none()));
    let request = |head_only| {
        shared(pb::RepoListBranchesRequest {
            head_only,
            workspace_uid: "repo-fixture".into(),
            checkout: fixture.checkout.to_string_lossy().into_owned(),
            ..Default::default()
        })
    };
    let local = fixture
        .client
        .list_branches(request(false))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(local.branches, reply.branches);
    assert!(local.remote_refs.is_empty());
    let head = fixture
        .client
        .list_branches(request(true))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(head.head, reply.head);
    assert!(head.head.is_some() && head.branches.is_empty() && head.remote_refs.is_empty());
    assert_eq!(
        head.checkout.as_deref().map(Path::new),
        Some(fixture.checkout.as_path())
    );
}

#[tokio::test]
async fn review_popover_context_comes_from_owner() {
    let mut fixture = Fixture::new().await;
    fixture.worktrees(&[]);
    git(&fixture.checkout, &["branch", "fixture-base"]);
    git(&fixture.checkout, &["checkout", "-qb", "fixture-feature"]);
    fixture.worktrees(&[]);
    std::fs::write(
        fixture.checkout.join("agent-workflow.config.json"),
        r#"{"git":{"baseBranch":"fixture-base"}}"#,
    )
    .unwrap();
    let request = pb::RepoReviewContextRequest {
        workspace_uid: "repo-fixture".into(),
        checkout: fixture.checkout.to_string_lossy().into_owned(),
    };
    let first = fixture
        .client
        .review_context(shared(request.clone()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(first.base.as_deref(), Some("fixture-base"));
    assert_eq!(first.base_source.as_deref(), Some("agent-workflow"));
    assert_eq!(first.ahead, Some(1));
    assert!(first.dirty && first.error.is_none());
    assert!(first.head.is_some_and(|head| !head.is_empty()));

    std::fs::remove_file(fixture.checkout.join("agent-workflow.config.json")).unwrap();
    let reopened = fixture
        .client
        .review_context(shared(request.clone()))
        .await
        .unwrap()
        .into_inner();
    assert!(!reopened.dirty);
    assert_ne!(reopened.base_source.as_deref(), Some("agent-workflow"));
    let outside = pb::RepoReviewContextRequest {
        checkout: fixture._temp.path().to_string_lossy().into_owned(),
        ..request
    };
    assert!(fixture
        .client
        .review_context(shared(outside))
        .await
        .is_err());
}

#[tokio::test]
async fn pr_review_checkout_is_resolved_by_owner() {
    use gitterm_core::merge_plan::PrKey;
    let mut fixture = Fixture::new().await;
    let paths = ["a-without-origin", "b-first-match", "c-second-match"]
        .map(|name| fixture.checkout.join(name));
    for path in &paths {
        std::fs::create_dir(path).unwrap();
        git(path, &["init", "-qb", "fixture-head"]);
        git(
            path,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "fixture",
            ],
        );
    }
    for path in &paths[1..] {
        git(
            path,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/Example-Org/Example-Repo.git",
            ],
        );
    }
    let mut branch_watch = fixture
        .client
        .watch_branches(shared(pb::RepoWatchBranchesRequest {
            workspace_uid: "repo-fixture".into(),
            branches: paths
                .iter()
                .rev()
                .map(|path| pb::RepoWatchBranch {
                    checkout: path.to_string_lossy().into_owned(),
                    task_base: None,
                })
                .collect(),
            from: None,
        }))
        .await
        .unwrap()
        .into_inner();
    let event = timeout(Duration::from_secs(10), branch_watch.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(event.branches.len(), 3);
    let scope = pb::PrReviewScope {
        workspace_uid: "repo-fixture".into(),
        branches: event.cursor,
    };
    let key = PrKey::new("example-org/example-repo", 1);
    let head = Some("fixture-head".to_owned());
    let resolve = || {
        fixture
            .service
            .pr_review_checkout(scope.clone(), head.clone(), key.clone())
    };
    assert_eq!(resolve().await.unwrap(), Some(paths[1].clone()));
    git(&paths[1], &["checkout", "-qb", "moved"]);
    assert_eq!(resolve().await.unwrap(), Some(paths[2].clone()));
    git(&paths[2], &["remote", "remove", "origin"]);
    assert_eq!(resolve().await.unwrap(), None);
    assert_eq!(
        fixture
            .service
            .pr_review_checkout(
                pb::PrReviewScope {
                    branches: None,
                    ..scope
                },
                head,
                key
            )
            .await
            .unwrap(),
        None
    );
}
