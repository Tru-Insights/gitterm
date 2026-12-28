use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc as sync_channel,
    },
    time::{Duration, Instant},
};

use gitterm_core::{
    find::{shared_local_index, SharedLocalIndex},
    preview::service::ServiceContext,
    remote::local_owner,
    work::pr_watch::LivePrs,
};
use serde_json::json;
use tokio_stream::StreamExt;
use tonic::Code;

use super::*;
use crate::agentd::{
    local_owner_server,
    protocol::v6::{find_client::FindClient, git_term_agent_client::GitTermAgentClient},
    stage4::rpc_tests::{fixture_with_document, request as device_request},
};

const KEY: &str = "synthetic-find-ranking-key";
const SESSION: &str = "10000000-0000-4000-8000-000000000001";

fn transcript(home: &Path, id: &str, cwd: &Path, text: &str) {
    let project = home.join(".claude/projects/fixture");
    std::fs::create_dir_all(&project).unwrap();
    let stamp = 1_750_000_000 + id.parse::<i64>().unwrap_or(100_000);
    let timestamp = chrono::DateTime::from_timestamp(stamp, 0).unwrap();
    std::fs::write(
        project.join(format!("{id}.jsonl")),
        format!(
            "{}\n",
            json!({
                "type": "user", "cwd": cwd, "timestamp": timestamp,
                "message": {"role": "user", "content": text},
            })
        ),
    )
    .unwrap();
}

fn workspace(cwd: &Path, uid: &str, id: &str) -> serde_json::Value {
    json!({
        "name": uid, "abbrev": "F", "color": "blue", "dir": cwd, "workspace_uid": uid,
        "run_chats_in_agent": true,
        "tabs": [{
            "dir": cwd, "tab_kind": "agent", "agent_config": {"backend": "claude", "model": "fixture"},
            "chat_session_id": id, "agent_local": true, "session_uid": SESSION,
        }],
    })
}

struct IndexFixture {
    _temp: tempfile::TempDir,
    path: PathBuf,
    home: PathBuf,
    cwd: PathBuf,
    other: PathBuf,
    owner: Arc<SharedLocalIndex>,
    live: LivePrs,
}

impl IndexFixture {
    fn new(count: usize) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().canonicalize().unwrap();
        let home = path.join("home");
        let cwd = path.join("checkout");
        let other = path.join("other");
        for dir in [
            &home,
            &cwd,
            &other,
            &home.join(".codex/sessions"),
            &home.join(".pi/agent/sessions"),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        for id in 0..count {
            transcript(&home, &id.to_string(), &cwd, "orchard apples");
        }
        let catalog: gitterm_core::workspace_config::WorkspacesFile =
            serde_json::from_value(json!({
                "active_workspace": 0, "workspaces": [workspace(&cwd, "find-fixture", "0")],
            }))
            .unwrap();
        let catalog = Arc::new(catalog);
        let live = LivePrs::new(
            path.clone(),
            path.join("tasks.json"),
            Arc::new(ServiceContext::production(&path, "find-fixture").unwrap()),
            Some(home.clone()),
            Arc::new(|| Err("the fixture has no GitHub client".into())),
        )
        .with_catalog_source(move || Ok(catalog.clone()));
        std::fs::write(
            path.join("tasks.json"),
            serde_json::to_vec(&gitterm_core::tasks::TaskStoreDocument::default()).unwrap(),
        )
        .unwrap();
        live.register_background().unwrap();
        let owner = shared_local_index(&home);
        let test = Self {
            _temp: temp,
            path,
            home,
            cwd,
            other,
            owner,
            live,
        };
        test.refresh();
        test
    }

    fn refresh(&self) {
        // Discovery publishes Find even when its subsequent GitHub phase
        // fails. The fixture never starts that external client.
        let result = self.live.refresh_background();
        if let Err(error) = result {
            assert_eq!(error, "the fixture has no GitHub client");
        }
        assert!(self.live.find_publication().snapshot().seq > 0);
    }

    fn source(&self) -> Arc<Publication> {
        self.live.find_publication()
    }

    async fn query(&self, request: pb::FindQueryRequest) -> Result<pb::FindQueryResponse, Status> {
        query_on(
            self.source(),
            Query::decode(request)?,
            CancellationToken::new(),
            |_| {},
        )
        .await
    }
}

impl Drop for IndexFixture {
    fn drop(&mut self) {
        let _ = self.live.finish();
    }
}

#[tokio::test]
async fn find_repo_join_runs_for_a_claim_after_publication() {
    use crate::agentd::{
        pr_watch,
        workspace_catalog::{initialize, Activation, CatalogWriter},
    };
    use gitterm_core::{
        chat_facts::{self, ChatChild, ChatFacts, ChildKind},
        remote::catalog::{ChangedRow, Mutation, OwnerWorkspaceEdit},
    };

    let fixture = IndexFixture::new(1);
    let facts_dir = chat_facts::facts_dir(&fixture.path);
    let facts = chat_facts::facts_path(&facts_dir, ChatBackend::Claude, "0").unwrap();
    chat_facts::runtime::write_facts(
        &facts,
        &ChatFacts {
            children: vec![ChatChild {
                extra: Default::default(),
                session_id: "saved-worker".into(),
                kind: ChildKind::Worker,
                delegation_id: None,
                task_id: None,
                title: Some("Saved worker".into()),
            }],
            ..Default::default()
        },
    )
    .unwrap();
    chat_facts::runtime::write_facts(
        &chat_facts::facts_path(&facts_dir, ChatBackend::Codex, "saved-worker").unwrap(),
        &ChatFacts {
            repo_work: vec![fixture.other.clone()],
            ..Default::default()
        },
    )
    .unwrap();
    fixture.live.request_refresh();
    fixture.refresh();
    let row = |uid, chats| {
        json!({
            "workspace_uid": uid, "name": "Work", "abbrev": "W", "color": "blue",
            "dir": fixture.cwd, "tabs": [], "chats": chats,
        })
    };
    let late = row("late", vec![]);
    initialize(
        &fixture.path,
        Activation {
            source: fixture.path.join("legacy"),
            source_identity: None,
            source_file: None,
            backup: None,
            replaces: None,
        },
        json!({"active_workspace": 0, "workspaces": [row("owned", vec!["0"]), late]})
            .as_object()
            .unwrap()
            .clone(),
    )
    .unwrap();
    let catalog = CatalogWriter::start(fixture.path.clone()).await.unwrap();
    let mut changes = catalog.subscribe();
    let index_refresh = catalog.work_inputs().catalog.subscribe();
    let stopped = CancellationToken::new();
    let job = tokio::spawn(pr_watch::join_index_repos(
        Arc::new(fixture.live.clone()),
        Some(catalog.clone()),
        stopped.clone(),
    ));

    let first = tokio::time::timeout(Duration::from_secs(3), changes.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.rows.len(), 1);
    assert_eq!(first.rows[0].workspace_uid, "owned");
    let snapshot = catalog.snapshot().unwrap();
    let walks = fixture.owner.passes_started();
    let seq = fixture.source().snapshot().seq;
    let late = snapshot.workspace_row("late").unwrap().clone();
    catalog
        .mutate(
            None,
            "local-owner".into(),
            "late-claim".into(),
            snapshot.revision,
            Mutation::CommitOwnerEdit(OwnerWorkspaceEdit {
                opened_folder: None,
                workspaces: vec![ChangedRow {
                    workspace_uid: "late".into(),
                    row: late,
                }],
                claims_new_chats: Some("late".into()),
                work_park_claim: None,
                closed: vec![],
                order: None,
                active_workspace: None,
                repos: None,
                collapsed_repo_groups: None,
            }),
        )
        .await
        .unwrap();
    let second = tokio::time::timeout(Duration::from_secs(3), changes.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.rows.len(), 1);
    assert_eq!(second.rows[0].workspace_uid, "late");
    assert_eq!(
        second.rows[0].row["repos"],
        json!([fixture.cwd, fixture.other])
    );
    // A join that added a repo is an ordinary catalog change for PRs and Find.
    assert!(index_refresh.has_changed().unwrap());
    assert_eq!(fixture.owner.passes_started(), walks);
    assert_eq!(fixture.source().snapshot().seq, seq);
    stopped.cancel();
    job.await.unwrap();
}

#[tokio::test]
async fn find_query_never_walks() {
    let fixture = IndexFixture::new(3);
    let generation = fixture.owner.snapshot().generation;
    let walks = fixture.owner.passes_started();
    transcript(&fixture.home, "4", &fixture.cwd, "unpublished transcript");
    for _ in 0..100 {
        let page = fixture
            .query(pb::FindQueryRequest::default())
            .await
            .unwrap();
        assert_eq!(page.entries.len(), 3);
    }
    assert_eq!(fixture.owner.snapshot().generation, generation);
    assert_eq!(fixture.owner.passes_started(), walks);
}

#[tokio::test]
async fn find_query_releases_mutex() {
    let fixture = IndexFixture::new(3);
    let source = fixture.source();
    let old = source.snapshot().seq;
    let (started, held) = tokio::sync::oneshot::channel();
    let (release, waiting) = sync_channel::channel();
    let mut started = Some(started);
    let slow = tokio::spawn(query_on(
        source.clone(),
        Query::decode(pb::FindQueryRequest::default()).unwrap(),
        CancellationToken::new(),
        move |_| {
            started.take().unwrap().send(()).unwrap();
            waiting.recv_timeout(Duration::from_secs(5)).unwrap();
        },
    ));
    held.await.unwrap();
    let home = fixture.home.clone();
    let cwd = fixture.cwd.clone();
    let live = fixture.live.clone();
    let index = fixture.owner.clone();
    let advanced = tokio::time::timeout(
        Duration::from_secs(2),
        blocking(move || {
            transcript(&home, "4", &cwd, "new transcript");
            live.request_refresh();
            let _ = live.refresh_background();
            assert!(index.claude_session_path("4").is_some());
            Ok(live.find_publication().snapshot().seq)
        }),
    )
    .await;
    release.send(()).unwrap();
    assert!(advanced.unwrap().unwrap() > old);
    let page = slow.await.unwrap().unwrap();
    assert_eq!(page.revision.unwrap().seq, old);
    assert_eq!(page.entries.len(), 3);
}

#[tokio::test]
async fn find_paged_large() {
    let fixture = IndexFixture::new(10_000);
    let source = fixture.source();
    let snapshot = source.snapshot();
    let old = revision(&source.epoch, snapshot.seq);
    let mut cursor = None;
    for index in 0..50 {
        let result = fixture
            .query(pb::FindQueryRequest {
                page_size: 200,
                cursor,
                revision: Some(old.clone()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(result.revision.as_ref(), Some(&old));
        assert_eq!(result.entries.len(), 200);
        assert_eq!(
            result.entries[0].id,
            format!("claude:{}", 9999 - 200 * index)
        );
        assert_eq!(
            result.entries[199].id,
            format!("claude:{}", 9800 - 200 * index)
        );
        cursor = result.next_cursor;
    }
    assert!(cursor.is_none());
    let first = fixture
        .query(pb::FindQueryRequest::default())
        .await
        .unwrap();
    transcript(&fixture.home, "10000", &fixture.cwd, "orchard apples");
    fixture.live.request_refresh();
    fixture.refresh();
    let status = fixture
        .query(pb::FindQueryRequest {
            cursor: first.next_cursor.clone(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::Aborted);
    assert_eq!(
        pb::FindRevision::decode(status.details()).unwrap().seq,
        old.seq + 1
    );
    let held = page(
        &snapshot,
        &source.epoch,
        Query::decode(pb::FindQueryRequest {
            cursor: first.next_cursor,
            ..Default::default()
        })
        .unwrap(),
        &CancellationToken::new(),
        |_| {},
    )
    .unwrap();
    assert_eq!(held.entries[0].id, "claude:9799");
}

#[test]
fn scoped_ranking_includes_matches_beyond_the_first_page() {
    let fixture = IndexFixture::new(510);
    let source = fixture.source();
    let snapshot = source.snapshot();
    let query = Query::decode(pb::FindQueryRequest {
        text: "orchard apples".into(),
        scope: Some(pb::FindScope {
            partition: Some(pb::find_scope::Partition::Checkout(
                fixture.cwd.to_string_lossy().into(),
            )),
        }),
        ..Default::default()
    })
    .unwrap();
    let cancelled = CancellationToken::new();
    let positions = rank_ids(&snapshot, &source.epoch, &query, &cancelled).unwrap();
    assert_eq!(positions.len(), 510);
    assert_eq!(snapshot.rows[*positions.last().unwrap()].id, "claude:0");
    let batches = ranking::candidates(&snapshot, &query.text, &positions, &cancelled).unwrap();
    assert_eq!(batches.len(), 3);
}

#[test]
fn scoped_ranking_uses_the_newest_duplicate_within_the_checkout() {
    let fixture = IndexFixture::new(1);
    for (project, cwd, stamp, title) in [
        (
            "duplicate-z",
            &fixture.cwd,
            "2025-09-01T00:00:00Z",
            "orchard apples tied",
        ),
        (
            "duplicate-a",
            &fixture.cwd,
            "2025-09-01T00:00:00Z",
            "orchard apples in scope",
        ),
        (
            "outside",
            &fixture.other,
            "2025-10-01T00:00:00Z",
            "orchard apples outside",
        ),
    ] {
        let folder = fixture.home.join(".claude/projects").join(project);
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(
            folder.join("0.jsonl"),
            format!(
                "{}\n",
                json!({
                    "type": "user", "cwd": cwd, "timestamp": stamp,
                    "message": {"role": "user", "content": title},
                })
            ),
        )
        .unwrap();
    }
    fixture.live.request_refresh();
    fixture.refresh();
    let source = fixture.source();
    let snapshot = source.snapshot();
    let scope = Some(pb::FindScope {
        partition: Some(pb::find_scope::Partition::Checkout(
            fixture.cwd.to_str().unwrap().into(),
        )),
    });
    let query = Query::decode(pb::FindQueryRequest {
        text: "orchard apples".into(),
        scope: scope.clone(),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(snapshot.partition(&query.scope).len(), 3);
    let cancelled = CancellationToken::new();
    let positions = rank_ids(&snapshot, &source.epoch, &query, &cancelled).unwrap();
    assert_eq!(positions.len(), 1);
    assert_eq!(
        snapshot.entries[positions[0]].title,
        "orchard apples in scope"
    );
    let labels = ranking::candidates(&snapshot, &query.text, &positions, &cancelled).unwrap();
    assert_eq!(labels.len(), 1);
    assert!(labels[0].contains("orchard apples in scope"));
    assert!(!labels[0].contains("orchard apples outside"));

    let ids = vec!["claude:0".into(), "claude:0".into()];
    let explicit = explicit_rank_positions(&snapshot, &ids, &cancelled).unwrap();
    assert_eq!(explicit.len(), 1);
    assert_eq!(
        snapshot.entries[explicit[0]].title,
        "orchard apples outside"
    );
    let rows = page(
        &snapshot,
        &source.epoch,
        Query::decode(pb::FindQueryRequest {
            scope,
            ids,
            ..Default::default()
        })
        .unwrap(),
        &cancelled,
        |_| {},
    )
    .unwrap()
    .entries;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].chat.as_ref().unwrap().title,
        "orchard apples in scope"
    );
}

#[tokio::test]
async fn find_cursor_gap_reset() {
    let fixture = IndexFixture::new(1);
    let source = fixture.source();
    let mut updates = source.subscribe();
    let prior = revision(&source.epoch, updates.borrow_and_update().seq);
    for number in 1..=2 {
        transcript(
            &fixture.home,
            &number.to_string(),
            &fixture.cwd,
            "new transcript",
        );
        fixture.live.request_refresh();
        fixture.refresh();
    }
    updates.changed().await.unwrap();
    let current = updates.borrow_and_update().clone();
    let update = watch_update(&current, &source.epoch, &Scope::Host, Some(&prior)).unwrap();
    assert!(update.reset);
    assert!(update.changed_ids.is_empty());
    assert_eq!(update.revision.unwrap().seq, prior.seq + 2);
    let foreign = revision("previous-agent", current.seq);
    assert!(
        watch_update(&current, &source.epoch, &Scope::Host, Some(&foreign))
            .unwrap()
            .reset
    );
}

#[tokio::test]
async fn find_watch_changed_ids_only() {
    let fixture = IndexFixture::new(2);
    let source = fixture.source();
    let mut updates = source.subscribe();
    let prior = revision(&source.epoch, updates.borrow_and_update().seq);
    transcript(&fixture.home, "1", &fixture.cwd, "changed");
    transcript(&fixture.home, "2", &fixture.other, "outside catalog");
    fixture.live.request_refresh();
    fixture.refresh();
    updates.changed().await.unwrap();
    let next = updates.borrow_and_update().clone();
    let update = watch_update(
        &next,
        &source.epoch,
        &Scope::Workspace("find-fixture".into()),
        Some(&prior),
    )
    .unwrap();
    assert_eq!(update.changed_ids, ["claude:1"]);
    assert!(!update.reset);
    let host = watch_update(&next, &source.epoch, &Scope::Host, Some(&prior)).unwrap();
    assert_eq!(host.changed_ids, ["claude:1", "claude:2"]);
    let checkout = watch_update(
        &next,
        &source.epoch,
        &Scope::Checkout(fixture.other.clone()),
        Some(&prior),
    )
    .unwrap();
    assert_eq!(checkout.changed_ids, ["claude:2"]);
    assert!(watch_update(
        &next,
        &source.epoch,
        &Scope::Workspace("foreign".into()),
        Some(&prior)
    )
    .is_none());
    let alias = fixture.path.join("checkout-alias");
    std::os::unix::fs::symlink(&fixture.other, &alias).unwrap();
    let query = fixture
        .query(pb::FindQueryRequest {
            scope: Some(pb::FindScope {
                partition: Some(pb::find_scope::Partition::Checkout(
                    alias.to_string_lossy().into_owned(),
                )),
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(query.entries.is_empty());
}

#[tokio::test]
async fn find_query_cancelled_stops_filter() {
    let fixture = IndexFixture::new(2_001);
    let (entered, first_chunk) = tokio::sync::oneshot::channel();
    let (release, blocked) = sync_channel::channel();
    let (stopped, ended) = sync_channel::channel();
    struct Stop(sync_channel::Sender<()>);
    impl Drop for Stop {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }
    let stop = Stop(stopped);
    let chunks = Arc::new(AtomicUsize::new(0));
    let observed = chunks.clone();
    let mut entered = Some(entered);
    let query = tokio::spawn(query_on(
        fixture.source(),
        Query::decode(pb::FindQueryRequest {
            text: "no match".into(),
            ..Default::default()
        })
        .unwrap(),
        CancellationToken::new(),
        move |chunk| {
            let _keep = &stop;
            observed.fetch_add(1, Ordering::Relaxed);
            if chunk == 0 {
                entered.take().unwrap().send(()).unwrap();
                blocked.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        },
    ));
    first_chunk.await.unwrap();
    query.abort();
    assert!(query.await.unwrap_err().is_cancelled());
    release.send(()).unwrap();
    ended.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(chunks.load(Ordering::Relaxed), 1);
}

#[test]
fn phone_listing_no_walk() {
    use gitterm_core::remote::phone::{agent_host::AgentPhoneHost, PhoneHost};
    let fixture = IndexFixture::new(1);
    let workspace: gitterm_core::workspace_config::WorkspaceConfig<String> =
        serde_json::from_value(workspace(&fixture.cwd, "find-fixture", "0")).unwrap();
    let workspaces = Arc::from([workspace]);
    let phone = AgentPhoneHost::new(
        Arc::clone(&*GitTermAgentService::new("fixture".into()).find_chats()),
        fixture.path.clone(),
        fixture.path.clone(),
        fixture.home.clone(),
    )
    .with_catalog_workspaces(move || Ok(Arc::clone(&workspaces)), |_| None);
    let generation = fixture.owner.snapshot().generation;
    // A request-driven refresh sees this file, fails and loses the listing.
    let transcript_root = fixture.home.join(".claude/projects");
    std::fs::rename(&transcript_root, fixture.home.join(".claude/saved")).unwrap();
    std::fs::write(&transcript_root, "no walk").unwrap();
    assert!(phone.listing().unwrap()["recent"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["session_id"] == "0"));
    assert_eq!(fixture.owner.snapshot().generation, generation);
    assert!(phone.history("unadmitted").unwrap().is_none());
}

struct Desktop {
    fixture: crate::agentd::stage4::rpc_tests::Fixture,
    service: GitTermAgentService,
    root: PathBuf,
}

impl Desktop {
    async fn new() -> Self {
        Self::with_rows(0).await
    }

    async fn with_rows(count: usize) -> Self {
        Self::with_settings_and_rows(b"{}", count).await
    }

    async fn with_settings_and_rows(settings: &[u8], count: usize) -> Self {
        let fixture = fixture_with_document(settings, true, |base| {
            json!({"active_workspace": 0, "workspaces": [workspace(&base.join("desktop"), "fixture", "fixture")]})
        }).await;
        fixture.services.activate(None, true).await.unwrap();
        let root = fixture.services.host.root().to_owned();
        let source = root.parent().unwrap().join("desktop");
        let home = root.parent().unwrap().join("home");
        let task_source = root.parent().unwrap().join("task-desktop");
        std::fs::create_dir(&task_source).unwrap();
        transcript(&home, "fixture", &source, "fixture transcript");
        transcript(&home, "outside", &home, "orchard outside the catalog");
        for id in 0..count {
            transcript(&home, &id.to_string(), &source, "orchard apples");
        }
        let service = GitTermAgentService::new("fixture".into())
            .with_workspace_config_root(source.clone())
            .with_local_host(&root, "fixture-owner".into())
            .unwrap()
            .with_stage4_fixture(fixture.services.clone(), None)
            .with_desktop_identity(fixture.services.identity.clone().unwrap())
            .with_find_fixture(&task_source, &root, home);
        Self {
            fixture,
            service,
            root,
        }
    }

    fn home(&self) -> PathBuf {
        self.root.parent().unwrap().join("home")
    }

    async fn enrolled(
        &self,
    ) -> (
        gitterm_core::remote::client::RemoteAgentBackend,
        tokio::task::JoinHandle<Result<(), String>>,
    ) {
        use gitterm_core::{
            remote::stage4_client::{self, LocalAgent, MemoryVault},
            stage4,
        };
        let (_, server) = self.tls().await;
        std::fs::write(self.root.join(stage4_client::TOKEN_FILE), "fixture-owner").unwrap();
        let agent = LocalAgent::read(&self.root).unwrap();
        let session = stage4_client::open(
            &agent,
            &MemoryVault::default(),
            stage4::CLIENT_STORES,
            false,
            "Find fixture",
        )
        .await
        .unwrap();
        (session.stage7_backend(None), server)
    }

    fn request<T>(&self, value: T, owner: bool) -> Request<T> {
        let mut request = device_request(value, owner, Some(&self.fixture.proofs[0]));
        request
            .metadata_mut()
            .insert("gitterm-stage7", "v1".parse().unwrap());
        use gitterm_core::stage4;
        request.metadata_mut().insert(
            stage4::REQUEST_CAPABILITY,
            stage4::REQUEST_VERSION.parse().unwrap(),
        );
        request.metadata_mut().insert(
            stage4::STORES_HEADER,
            stage4::stores_header_value(stage4::CLIENT_STORES)
                .parse()
                .unwrap(),
        );

        request
    }

    fn find(&self, shared: bool) -> FindService {
        self.service.find_service(shared).unwrap()
    }

    async fn shutdown(&self) {
        self.service.task_host().unwrap().shutdown().await.unwrap();
    }

    async fn tls(
        &self,
    ) -> (
        tonic::transport::Channel,
        tokio::task::JoinHandle<Result<(), String>>,
    ) {
        let bound = local_owner_server::bind(&self.root).await.unwrap();
        let address = bound.local_addr().unwrap();
        let service = self.service.clone();
        let identity = self.fixture.services.identity.clone().unwrap();
        let server = tokio::spawn(local_owner_server::serve(
            service,
            identity,
            Arc::new("fixture-owner".into()),
            bound,
        ));
        let channel = local_owner::channel(address, "fixture-owner".into(), None)
            .await
            .unwrap();
        (channel, server)
    }
}

#[tokio::test]
#[ignore = "isolated Find transport and v6 comparison"]
async fn find_bench() {
    let test = Desktop::with_rows(10_000).await;
    let (channel, server) = test.tls().await;
    let mut client = FindClient::new(channel);
    let first = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match client
                .query(test.request(pb::FindQueryRequest::default(), true))
                .await
            {
                Ok(page) => break page.into_inner(),
                Err(status) if status.code() == Code::Unavailable => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(status) => panic!("Find benchmark setup: {status}"),
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(first.entries.len(), 200);

    let home = test.root.parent().unwrap().join("home");
    let index = shared_local_index(&home);
    let (source, _) = test.service.task_host().unwrap().find_source().unwrap();
    let old_entries = index.snapshot().entries.clone();
    assert_eq!(old_entries.len(), 10_002);
    let mut direct_open = Vec::new();
    let mut agent_open = Vec::new();
    let mut direct_typing = Vec::new();
    let mut agent_typing = Vec::new();
    for iteration in 0..55 {
        let start = Instant::now();
        let mut entries = index.refresh().unwrap().entries.as_ref().clone();
        gitterm_core::chat_facts::attach_facts(&mut entries, &test.root.join("chat-facts"));
        std::hint::black_box(
            entries
                .iter()
                .filter(|entry| entry.matches_query(""))
                .count(),
        );
        let direct_open_sample = start.elapsed();
        let start = Instant::now();
        let page = client
            .query(test.request(pb::FindQueryRequest::default(), true))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(page.entries.len(), 200);
        let agent_open_sample = start.elapsed();
        let start = Instant::now();
        assert_eq!(
            old_entries
                .iter()
                .filter(|entry| entry.matches_query("substring absent"))
                .count(),
            0
        );
        let direct_typing_sample = start.elapsed();
        let start = Instant::now();
        let matches = client
            .query(test.request(
                pb::FindQueryRequest {
                    text: "substring absent".into(),
                    count_wider: true,
                    ..Default::default()
                },
                true,
            ))
            .await
            .unwrap()
            .into_inner();
        assert!(matches.entries.is_empty());
        let agent_typing_sample = start.elapsed();
        if iteration >= 5 {
            direct_open.push(direct_open_sample);
            agent_open.push(agent_open_sample);
            direct_typing.push(direct_typing_sample);
            agent_typing.push(agent_typing_sample);
        }
    }
    assert!(source.snapshot().seq > 0);
    fn percentiles(samples: &mut [Duration]) -> (f64, f64) {
        samples.sort_unstable();
        let ms = |index: usize| samples[index].as_secs_f64() * 1_000.0;
        (ms(24), ms(47))
    }
    let direct_open = percentiles(&mut direct_open);
    let agent_open = percentiles(&mut agent_open);
    let direct_typing = percentiles(&mut direct_typing);
    let agent_typing = percentiles(&mut agent_typing);
    eprintln!("Find fixture p50/p95 ms: open direct {direct_open:.3?}, local TLS {agent_open:.3?}; no-match keystroke direct {direct_typing:.3?}, local TLS {agent_typing:.3?}");
    assert!(agent_open.1 <= direct_open.1 && agent_open.1 <= 100.0);
    assert!(agent_typing.1 <= 30.0);
    server.abort();
    test.shutdown().await;
}

fn set(id: &str, key: &str) -> pb::FindSetRankingKeyRequest {
    pb::FindSetRankingKeyRequest {
        request_id: id.into(),
        operation: Some(pb::find_set_ranking_key_request::Operation::Key(key.into())),
    }
}

#[tokio::test]
async fn find_rank_owner_only() {
    let test = Desktop::new().await;
    let (channel, owner_server) = test.tls().await;
    let mut client = FindClient::new(channel);
    let result = client
        .set_ranking_key(test.request(set("set", KEY), false))
        .await
        .unwrap();
    assert!(result.into_inner().present);
    // A local TCP peer with the same metadata is still a shared bearer.
    assert_eq!(
        test.find(true)
            .rank(test.request(pb::FindRankRequest::default(), false))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    assert_eq!(
        test.find(true)
            .set_ranking_key(test.request(set("shared", KEY), false))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    // A phone/legacy caller without a verified local-device channel is denied.
    assert_eq!(
        test.find(false)
            .rank(test.request(pb::FindRankRequest::default(), false))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    let mut unauthenticated = Request::new(pb::FindRankRequest::default());
    unauthenticated
        .metadata_mut()
        .insert("gitterm-stage7", "v1".parse().unwrap());
    assert_eq!(
        client.rank(unauthenticated).await.unwrap_err().code(),
        Code::PermissionDenied
    );
    owner_server.abort();
    test.shutdown().await;
}

#[tokio::test]
async fn ranking_key_stored_redacted() {
    use crate::agentd::protocol::v6::git_term_agent_server::GitTermAgent;
    use pb::{find_set_ranking_key_request::Operation, ReadFileRequest};

    let test = Desktop::new().await;
    let find = test.find(false);
    const CHILD: &str = "GITTERM_FIND_REDACTION_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let response = find
            .rank(test.request(pb::FindRankRequest::default(), true))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            response.ranking_unavailable,
            pb::FindRankingUnavailable::KeyMissing as i32
        );
        test.shutdown().await;
        return;
    }
    let module = module_path!().split_once("::").unwrap().1;
    let child_test = format!("{module}::ranking_key_stored_redacted");
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &child_test, "--nocapture"])
        .env(CHILD, "1")
        .env("TYPESAFE_API_KEY", KEY)
        .output()
        .unwrap();
    // The child test starts with an empty agent store and a launch env fixture.
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stdout.contains(KEY));
    assert!(!stderr.contains(KEY));
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}
{stderr}"
    );
    let credentials = test
        .root
        .join("connections/connection-credentials/service:typesafe-ranking");
    let request = set("test", KEY);
    assert!(!format!("{request:?} {:?}", request.operation).contains(KEY));
    let state = find
        .set_ranking_key(test.request(request, true))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(state.state, "ready");
    assert!(!format!("{state:?}").contains(KEY));
    assert_eq!(
        std::fs::metadata(&credentials)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(ranking::Ranking::open(test.fixture.services.host.clone())
        .key()
        .is_ok_and(|(_, key)| key == KEY));
    let listing = test.fixture.services.host.connections().unwrap().snapshot();
    assert!(!format!("{listing:?}").contains(KEY));
    assert!(listing.rows.is_empty());
    let referenced =
        crate::agentd::stage4::connection_credentials::Credential::File(credentials.clone());
    assert!(referenced.resolve(&test.root).await.is_none());
    let listed = test
        .service
        .list_dir(Request::new(pb::ListDirRequest {
            workspace_id: gitterm_core::remote::content::PICKER_WORKSPACE.into(),
            root: test.root.to_string_lossy().into_owned(),
            current_dir: credentials.parent().unwrap().to_string_lossy().into_owned(),
            show_hidden: true,
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner();
    assert!(listed
        .entries
        .iter()
        .all(|entry| !entry.name.contains("typesafe-ranking")));
    let error = find
        .set_ranking_key(test.request(set("invalid", &format!("{KEY}\n")), true))
        .await
        .unwrap_err();
    assert!(!format!("{error:?}").contains(KEY));
    let download = ReadFileRequest {
        workspace_id: "fixture".into(),
        root: test.root.to_string_lossy().into_owned(),
        path: credentials.to_string_lossy().into_owned(),
        max_bytes: 0,
        ..Default::default()
    };
    let error = test
        .service
        .read_file(Request::new(download))
        .await
        .err()
        .unwrap();
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert_eq!(error.message(), "use_workspace_shape");
    let cleared = find
        .set_ranking_key(test.request(
            pb::FindSetRankingKeyRequest {
                request_id: "clear".into(),
                operation: Some(Operation::Clear(true)),
            },
            true,
        ))
        .await
        .unwrap()
        .into_inner();
    assert!(!cleared.present);
    assert!(!std::fs::read_to_string(&credentials).unwrap().contains(KEY));
    let replay = find
        .set_ranking_key(test.request(set("test", KEY), true))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(replay, state);
    assert!(matches!(
        test.service.ranking().unwrap().key(),
        Err(pb::FindRankingUnavailable::KeyMissing)
    ));
    test.shutdown().await;
}

#[tokio::test]
async fn ranking_key_missing_visible() {
    let test = Desktop::new().await;
    let (channel, owner_server) = test.tls().await;
    let mut agent = GitTermAgentClient::new(channel.clone());
    let mut find = FindClient::new(channel);
    let row = agent
        .handshake(test.request(pb::HandshakeRequest::default(), false))
        .await
        .unwrap()
        .into_inner()
        .subsystems
        .into_iter()
        .find(|row| row.name == "ranking")
        .unwrap();
    assert!(!row.ready);
    assert_eq!(row.reason, "key_missing");
    let mut tasks = agent
        .watch_tasks(test.request(
            pb::WatchTasksRequest {
                pr_deltas: true,
                ..Default::default()
            },
            false,
        ))
        .await
        .unwrap()
        .into_inner();
    assert!(tasks
        .next()
        .await
        .unwrap()
        .unwrap()
        .subsystems
        .contains(&row));
    let result = find
        .rank(test.request(pb::FindRankRequest::default(), false))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        result.ranking_unavailable,
        pb::FindRankingUnavailable::KeyMissing as i32
    );
    find.set_ranking_key(test.request(set("add", KEY), false))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if tasks
                .next()
                .await
                .unwrap()
                .unwrap()
                .subsystems
                .iter()
                .any(|row| row.name == "ranking" && row.ready)
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    owner_server.abort();
    test.shutdown().await;
}

#[tokio::test]
#[ignore = "records isolated slice 3 costs"]
async fn find_bench_10000() {
    let fixture = IndexFixture::new(10_000);
    let source = fixture.source();
    let mut mutex = Vec::new();
    let mut first = Vec::new();
    let mut filter = Vec::new();
    let mut concurrent = Vec::new();
    async fn measure(fixture: &IndexFixture, times: &mut Vec<Duration>, text: &str) {
        for _ in 0..100 {
            let start = Instant::now();
            let response = fixture
                .query(pb::FindQueryRequest {
                    text: text.into(),
                    ..Default::default()
                })
                .await
                .unwrap();
            assert_eq!(
                response.entries.len(),
                if text.is_empty() { 200 } else { 0 }
            );
            times.push(start.elapsed());
        }
    }
    measure(&fixture, &mut first, "").await;
    measure(&fixture, &mut filter, "substring absent").await;
    for _ in 0..100 {
        let start = Instant::now();
        std::hint::black_box(source.snapshot());
        mutex.push(start.elapsed());
    }
    let live = fixture.live.clone();
    let home = fixture.home.clone();
    let cwd = fixture.cwd.clone();
    let before = source.snapshot().seq;
    let publish = tokio::task::spawn_blocking(move || {
        for n in 10_000..10_003 {
            transcript(&home, &n.to_string(), &cwd, "concurrent update");
            live.request_refresh();
            let _ = live.refresh_background();
        }
    });
    measure(&fixture, &mut concurrent, "substring absent").await;
    publish.await.unwrap();
    assert!(source.snapshot().seq > before);
    let p95 = |mut samples: Vec<Duration>| {
        samples.sort_unstable();
        samples[94].as_secs_f64() * 1_000.0
    };
    eprintln!("Find 10000 entries p95 ms: first page {:.3}, full no-match {:.3}, concurrent no-match {:.3}, snapshot handle {:.6}",
        p95(first), p95(filter), p95(concurrent), p95(mutex));
}

#[tokio::test]
async fn find_shared_transport_and_relay_keep_host_scope() {
    let test = Desktop::new().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let endpoint = format!("http://{address}");
    let remote = tokio::spawn(crate::agentd::server::serve_bound(
        test.service.clone(),
        Arc::new("fixture-shared".into()),
        Arc::new("fixture-owner".into()),
        listener,
    ));
    let (channel, owner) = test.tls().await;
    let connection = test
        .fixture
        .services
        .host
        .connections()
        .unwrap()
        .upsert(
            "fixture",
            pb::ConnectionUpsertRequest {
                request_id: "fixture-find-relay".into(),
                row: Some(pb::ConnectionRow {
                    name: "Find upstream".into(),
                    endpoint,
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
    let relay_request = |body| {
        let mut request = test.request(body, false);
        request.metadata_mut().insert(
            gitterm_core::remote::metadata::CONNECTION,
            connection.parse().unwrap(),
        );
        request
    };
    let mut relayed = FindClient::new(channel.clone());
    let response = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match relayed
                .query(relay_request(pb::FindQueryRequest::default()))
                .await
            {
                Ok(page) => break page.into_inner(),
                Err(status) if status.code() == Code::Unavailable => {
                    tokio::time::sleep(Duration::from_millis(20)).await
                }
                Err(status) => panic!("relayed query failed: {status}"),
            }
        }
    })
    .await
    .unwrap();
    assert!(response
        .entries
        .iter()
        .any(|entry| entry.id == "claude:outside" && entry.workspace_uid.is_none()));
    let known = response
        .entries
        .iter()
        .find(|entry| entry.id == "claude:fixture")
        .unwrap();
    assert_eq!(known.session_uid.as_deref(), Some(SESSION));
    let mut request = test.request(
        pb::FindWatchOverviewRequest {
            session_uids: vec![SESSION.into()],
            ..Default::default()
        },
        false,
    );
    request.metadata_mut().insert(
        gitterm_core::remote::metadata::CONNECTION,
        connection.parse().unwrap(),
    );
    let mut overview = relayed.watch_overview(request).await.unwrap().into_inner();
    let row = tokio::time::timeout(Duration::from_secs(5), overview.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(row.asked.as_deref(), Some("fixture transcript"));
    assert!(!row.running);

    let mut forbidden = test.request(set("relayed", KEY), false);
    forbidden.metadata_mut().insert(
        gitterm_core::remote::metadata::CONNECTION,
        connection.parse().unwrap(),
    );
    assert_eq!(
        relayed.set_ranking_key(forbidden).await.unwrap_err().code(),
        Code::PermissionDenied
    );
    drop(overview);
    remote.abort();
    owner.abort();
    test.shutdown().await;
}

async fn enrolled_query(
    backend: &gitterm_core::remote::client::RemoteAgentBackend,
    request: pb::FindQueryRequest,
) -> pb::FindQueryResponse {
    let mut client = backend.find_client().await.unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match client
                .query(backend.find_request(request.clone()).unwrap())
                .await
            {
                Ok(page) => break page.into_inner(),
                Err(error) if error.code() == Code::Unavailable => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(error) => panic!("Find query over owner TLS: {error}"),
            }
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn terminal_restore_finds_unindexed_transcript() {
    let test = Desktop::new().await;
    let (backend, server) = test.enrolled().await;
    let home = test.home();
    let path = home.join(".claude/projects/fixture/never-indexed.jsonl");
    // With no real user prompt the index ignores this file. v6's terminal
    // decision checks existence, including before the first user message.
    std::fs::write(&path, "{}\n").unwrap();
    let exists = gitterm_core::task_host::claude_transcript_exists(
        &home.join(".claude/projects"),
        "never-indexed",
    );
    assert!(exists);
    let ids = vec!["claude:never-indexed".into(), "claude:absent".into()];
    let page = enrolled_query(
        &backend,
        pb::FindQueryRequest {
            ids,
            ..Default::default()
        },
    )
    .await;
    assert!(page.entries.is_empty());
    assert_eq!(page.present_ids, ["claude:never-indexed"]);
    assert_eq!(page.checked_ids, ["claude:never-indexed", "claude:absent"]);
    let startup = gitterm_core::task_host::restored_startup(
        Some("claude --resume never-indexed".into()),
        Some("never-indexed".into()),
        None,
        None,
        |_| None,
        |id| page.present_ids.contains(&format!("claude:{id}")),
        |command| command,
    );
    assert_eq!(
        startup.startup_command.as_deref(),
        Some("claude --resume never-indexed")
    );
    assert_eq!(startup.chat_session_id.as_deref(), Some("never-indexed"));
    server.abort();
    test.shutdown().await;
}

#[tokio::test]
async fn wider_scope_hints_match_v6() {
    let test = Desktop::with_rows(205).await;
    let (backend, server) = test.enrolled().await;
    let root = test.root.parent().unwrap().join("desktop");
    let filter = "orchard";
    let request = pb::FindQueryRequest {
        scope: Some(pb::FindScope {
            partition: Some(pb::find_scope::Partition::WorkspaceUid("fixture".into())),
        }),
        text: filter.into(),
        backends: vec!["claude".into()],
        page_size: 1,
        count_wider: true,
        ..Default::default()
    };
    let page = enrolled_query(&backend, request.clone()).await;
    let snapshot = gitterm_core::find::shared_local_index(&test.home()).snapshot();
    let count = |root| {
        gitterm_core::find::filter_chat_entries(
            &snapshot.entries,
            root,
            &[],
            Some(ChatBackend::Claude),
            filter,
        )
        .len() as u64
    };
    assert_eq!(page.entries.len(), 1);
    assert_eq!(
        page.match_counts,
        Some(pb::FindMatchCounts {
            on_host: count(None),
            in_scope: count(Some(&root)),
        }),
    );
    let counts = page.match_counts.unwrap();
    assert_eq!((counts.in_scope, counts.on_host), (205, 206));
    let mut client = backend.find_client().await.unwrap();
    let error = client
        .query(
            backend
                .find_request(pb::FindQueryRequest {
                    cursor: page.next_cursor,
                    ..request
                })
                .unwrap(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::InvalidArgument);
    server.abort();
    test.shutdown().await;
}

#[tokio::test]
async fn usage_report_matches_v6() {
    use gitterm_core::usage::{self, Pricing, UsageConfig, UsageSources, UsageWindow};
    let prices = json!({"pricing": {
        "claude-sonnet-4-6": {"input": 24.0, "output": 60.0, "cache_read": 6.0, "cache_write": 30.0}
    }});
    let settings = serde_json::to_vec(&json!({"usage": prices.clone()})).unwrap();
    let overrides: UsageConfig = serde_json::from_value(prices).unwrap();
    let test = Desktop::with_settings_and_rows(&settings, 0).await;
    let home = test.home();
    let sources = UsageSources::under(&home);
    let line = json!({
        "type": "assistant", "timestamp": chrono::Utc::now().to_rfc3339(),
        "message": {
            "id": "fixture-response", "model": "claude-sonnet-4-6",
            "usage": {"input_tokens": 1100, "output_tokens": 27},
        }
    });
    std::fs::write(
        sources.claude_projects.join("fixture/usage.jsonl"),
        format!("{line}\n"),
    )
    .unwrap();
    let (backend, server) = test.enrolled().await;
    let window = UsageWindow::Days7;
    let (one, two) = tokio::join!(
        backend.get_usage_report(window),
        backend.get_usage_report(window)
    );
    let mut actual = one.unwrap();
    let mut concurrent = two.unwrap();
    assert_eq!(actual.all.totals.tokens.output, 27);
    let mut expected = usage::scan_usage_local(
        &sources,
        window,
        &Pricing::with_overrides(&overrides),
        &mut Default::default(),
    );
    actual.stats = Default::default();
    concurrent.stats = Default::default();
    expected.stats = Default::default();
    let default_prices = usage::scan_usage_local(
        &sources,
        window,
        &Pricing::seeded(),
        &mut Default::default(),
    );
    assert_ne!(expected.all.totals.cost, default_prices.all.totals.cost);
    assert_eq!(concurrent, expected);
    assert_eq!(actual, expected);
    // The same real owner listener also routes the two F7 calls.
    let path = sources.claude_projects.join("fixture/fixture.jsonl");
    let preview = backend
        .chat_preview(path.to_string_lossy().into_owned(), ChatBackend::Claude)
        .await
        .unwrap();
    assert_eq!(preview.messages[0].text, "fixture transcript");
    let history = backend
        .claude_chat_history("fixture".into())
        .await
        .unwrap()
        .unwrap();
    assert!(!history.is_empty());
    server.abort();
    test.shutdown().await;
}

fn with_running_chats(test: &mut Desktop) -> Arc<crate::agentd::claude_chats::ClaudeChatRegistry> {
    use crate::agentd::claude_chats::{ChatLimits, ChatProcess, ClaudeChatRegistry};
    // Keep each process's event stream alive as long as the fixture owns it.
    struct Process {
        _events: tokio::sync::mpsc::UnboundedSender<gitterm_core::chat::runtime::RuntimeEvent>,
    }
    impl ChatProcess for Process {
        fn send(&self, _: crate::harness::HarnessCommand) -> Result<(), String> {
            Ok(())
        }

        fn send_answer(
            &self,
            _: crate::harness::HarnessCommand,
            _: gitterm_core::chat::runtime::CommandCorrelation,
        ) -> Result<(), String> {
            Ok(())
        }
    }
    let tick = std::sync::atomic::AtomicU64::new(0);
    let chats = ClaudeChatRegistry::with_parts(
        ChatLimits::default(),
        Arc::new(|_| {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            (Box::new(Process { _events: tx }), rx)
        }),
        Arc::new(move || {
            std::time::UNIX_EPOCH + Duration::from_secs(tick.fetch_add(1, Ordering::Relaxed))
        }),
    );
    test.service = test.service.clone().with_find_chats(chats.clone());
    chats
}

fn running_chat(
    chats: &crate::agentd::claude_chats::ClaudeChatRegistry,
    cwd: PathBuf,
    id: String,
) -> crate::agentd::claude_chats::ChatAttachment {
    chats.start_or_attach(
        crate::harness::claude::ClaudeSessionConfig {
            snapshot_facts_dir: None,
            cwd,
            model: None,
            permission_mode: "default".into(),
            effort: None,
            resume: Some(id),
            chrome: false,
            wire_log_dir: None,
            guidelines_file: None,
            guidelines_content: None,
            mcp_servers: vec![],
        },
        None,
    )
}

#[tokio::test]
async fn overview_shows_pending_question() {
    let mut test = Desktop::new().await;
    let chats = with_running_chats(&mut test);
    let chat = running_chat(&chats, test.home(), "uncatalogued-question".into());
    chat.chat
        .ingest(&crate::harness::HarnessEvent::RuntimeRequest {
            request_id: "fixture-question".into(),
            tool_use_id: "fixture-tool".into(),
            kind: gitterm_core::chat::types::RuntimeRequestKind::Question {
                questions: json!([{"question": "Which branch should I use?"}]),
            },
        });
    let (backend, server) = test.enrolled().await;
    let mut stream = backend
        .find_client()
        .await
        .unwrap()
        .watch_overview(
            backend
                .find_request(pb::FindWatchOverviewRequest {
                    include_running: true,
                    ..Default::default()
                })
                .unwrap(),
        )
        .await
        .unwrap()
        .into_inner();
    let row = tokio::time::timeout(Duration::from_secs(3), stream.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(row.state, "awaiting_input");
    let ask: gitterm_core::chat_summary::WaitingAsk =
        serde_json::from_str(&row.pending_question_json.unwrap()).unwrap();
    assert_eq!(
        ask,
        gitterm_core::chat_summary::WaitingAsk::Question {
            questions: vec!["Which branch should I use?".into()],
        }
    );
    server.abort();
    test.shutdown().await;
}

#[tokio::test]
async fn overview_lists_uncatalogued_running_chats() {
    let mut test = Desktop::new().await;
    let chats = with_running_chats(&mut test);
    let _running: Vec<_> = (0..66)
        .map(|n| running_chat(&chats, test.home(), format!("uncatalogued-{n}")))
        .collect();
    let (backend, server) = test.enrolled().await;
    let mut stream = backend
        .find_client()
        .await
        .unwrap()
        .watch_overview(
            backend
                .find_request(pb::FindWatchOverviewRequest {
                    include_running: true,
                    ..Default::default()
                })
                .unwrap(),
        )
        .await
        .unwrap()
        .into_inner();
    let mut discover = Vec::new();
    let omitted = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let row = stream.message().await.unwrap().unwrap();
            if row.session_uid.is_empty() {
                break row.omitted_sessions;
            }
            assert!(row.running);
            discover.push(row.running_chat.unwrap().id);
        }
    })
    .await
    .unwrap();
    assert_eq!(omitted, 2);
    assert_eq!(discover.len(), 64);
    assert_eq!(
        discover.first().map(String::as_str),
        Some("uncatalogued-65")
    );
    assert_eq!(discover.last().map(String::as_str), Some("uncatalogued-2"));
    server.abort();
    test.shutdown().await;
}

#[tokio::test]
async fn find_recreate_directory_requires_owner_action() {
    use std::os::unix::fs::symlink;

    let desktop = Desktop::new().await;
    let index = IndexFixture::new(0);
    let root = &index.path;
    let missing = root.join("missing/child");
    let out = root.join("outside");
    std::fs::create_dir(&out).unwrap();
    let link = root.join("symlink");
    symlink(&out, &link).unwrap();
    transcript(&index.home, "recreate", &missing, "recorded missing folder");
    transcript(
        &index.home,
        "escape",
        &link.join("escape"),
        "recorded symlink folder",
    );
    index.live.request_refresh();
    index.refresh();
    let publication = index.source();
    let stopped = CancellationToken::new();
    let find = FindService {
        source: Arc::new(move || Some((publication.clone(), stopped.clone()))),
        ..desktop.find(false)
    };
    let call = |id: &str, cwd: &Path| pb::FindRecreateDirectoryRequest {
        conversation_id: format!("claude:{id}"),
        expected_cwd: cwd.to_string_lossy().into_owned(),
    };

    assert_eq!(
        desktop
            .find(true)
            .recreate_directory(desktop.request(call("recreate", &missing), true))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    assert_eq!(
        find.recreate_directory(desktop.request(call("recreate", &out), true))
            .await
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );
    assert_eq!(
        find.recreate_directory(desktop.request(call("stale-id", &missing), true))
            .await
            .unwrap_err()
            .code(),
        Code::NotFound
    );
    assert!(!missing.exists());
    for _ in 0..2 {
        find.recreate_directory(desktop.request(call("recreate", &missing), true))
            .await
            .unwrap();
    }
    assert!(missing.is_dir());
    assert_eq!(
        find.recreate_directory(desktop.request(call("escape", &link.join("escape")), true))
            .await
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );
    assert!(!out.join("escape").exists());
    let identity = desktop.fixture.services.identity.as_ref().unwrap();
    let proof = &desktop.fixture.proofs[0];
    let device = identity.authenticate(Some(proof)).unwrap();
    identity
        .revoke(
            &crate::agentd::device_identity::OwnerProof::from_local_owner_connection(),
            Some(&desktop.fixture.proofs[1]),
            &device.device_id,
        )
        .unwrap();
    std::fs::remove_dir(&missing).unwrap();
    assert!(find
        .recreate_directory(desktop.request(call("recreate", &missing), true))
        .await
        .is_err());
    assert!(!missing.exists());
    desktop.shutdown().await;
}
