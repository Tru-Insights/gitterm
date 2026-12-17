use super::super::protocol::v6::{self as pb, repo_client::RepoClient};
use super::*;
use tokio::time::{sleep, timeout, Duration};
use tonic::transport::Channel;

struct Fixture {
    _temp: tempfile::TempDir,
    checkout: PathBuf,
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
        let temp = tempfile::tempdir().unwrap();
        let checkout = temp.path().join("repo");
        std::fs::create_dir(&checkout).unwrap();
        let checkout = checkout.canonicalize().unwrap();
        assert!(std::process::Command::new("git")
            .current_dir(&checkout)
            .args(["init", "-qb", "main"])
            .status()
            .unwrap()
            .success());
        let document = serde_json::json!({"active_workspace":0, "workspaces":[{
            "name":"Fixture", "abbrev":"F", "color":"Blue", "dir":checkout, "workspace_uid":"repo-fixture", "tabs":[]
        }]});
        std::fs::write(temp.path().join("workspaces.json"), document.to_string()).unwrap();
        let service =
            tests::workspace_test_service(GitTermAgentService::new("fixture".into()), temp.path())
                .await;
        let address = std::net::TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap();
        let server = tokio::spawn(serve_address(
            service.clone(),
            Arc::new("fixture-shared".into()),
            Arc::new("fixture-own".into()),
            address,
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
            service,
            server,
            client,
        }
    }

    async fn watch(&mut self) -> tonic::Streaming<pb::RepoCheckoutEvent> {
        let request = pb::RepoWatchCheckoutRequest {
            workspace_uid: "repo-fixture".into(),
            checkout: self.checkout.to_str().unwrap().into(),
            fields: vec![pb::RepoField::Status as i32],
            focused: true,
            from: None,
        };
        self.client
            .watch_checkout(shared(request))
            .await
            .unwrap()
            .into_inner()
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
