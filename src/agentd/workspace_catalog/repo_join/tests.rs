use super::*;
use std::{
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use crate::agentd::workspace_catalog::{initialize, tests::activation, Activation};
use gitterm_core::{
    chat_facts::{ChatChild, ChatFacts, ChildKind},
    chats::ChatBackend,
    remote::catalog::{ChangedRow, OwnerWorkspaceEdit, SetOpen},
    tasks::{
        ExecutorTarget, GitBase, NewTaskRecord, RepositoryIdentity, StoppingBoundary, TaskRecord,
        TaskStoreDocument, WorkspaceIdentity, WorkspaceLocationIdentity,
    },
};
use serde_json::json;

fn snapshot(revision: u64) -> Snapshot {
    let document = json!({"workspaces": [{"workspace_uid": "w", "name": "Work", "active": true}]});
    let mut snapshot = Snapshot {
        catalog_id: "host".into(),
        revision,
        activation: Activation {
            source: "/source".into(),
            source_identity: None,
            backup: None,
            source_file: None,
            replaces: None,
        },
        document: document.as_object().unwrap().clone(),
        row_positions: Arc::default(),
        phone_rows: Err(CatalogError::Inactive),
        task_workspaces: Err(CatalogError::Inactive),
    };
    snapshot.index_workspace_rows();
    snapshot
}

#[test]
fn catalog_work_refresh_uses_attribution_changes_and_skips_selection_changes() {
    let prior = snapshot(1);
    let next = snapshot(2);
    let delta = |row| Delta {
        catalog_id: "host".into(),
        from_revision: 1,
        revision: 2,
        rows: vec![ChangedRow {
            workspace_uid: "w".into(),
            row,
        }],
        order: None,
        removed: vec![],
        active_workspace: Some(0),
        phone_allow_auto_mode: None,
        repo: None,
        owner: None,
    };
    assert!(!catalog_change_affects_work(
        Some(&prior),
        Some(&next),
        Some(&delta(
            json!({"workspace_uid": "w", "name": "Work", "active": true, "active_tab": 1})
        )),
    ));
    assert!(catalog_change_affects_work(
        Some(&prior),
        Some(&next),
        Some(&delta(
            json!({"workspace_uid": "w", "name": "Work", "active": false})
        )),
    ));
}

fn row(uid: &str, dir: &Path, chats: &[&str]) -> Value {
    json!({
        "workspace_uid": uid, "name": uid, "abbrev": "W", "color": "blue",
        "dir": dir, "chats": chats, "tabs": [], "opaque_row": {"retained": true}
    })
}

fn chat(id: &str, cwd: &Path, touched: Vec<PathBuf>) -> ChatIndexEntry {
    ChatIndexEntry {
        id: id.into(),
        backend: ChatBackend::Claude,
        path: cwd.join(format!("{id}.jsonl")),
        cwd: cwd.to_owned(),
        repo_root: None,
        is_worktree: false,
        branch: None,
        title: id.into(),
        latest: None,
        mtime: SystemTime::UNIX_EPOCH,
        size: 0,
        dead_cwd: false,
        facts: Some(ChatFacts {
            repo_work: touched,
            ..Default::default()
        }),
        root_id: None,
    }
}

fn folder(root: &Path, child: &str) -> PathBuf {
    let path = root.join(child);
    std::fs::create_dir(&path).unwrap();
    path
}

fn tasks_with_delegation(
    root: &Path,
    checkout: &Path,
    worker_repo: &Path,
    task_tree: &Path,
) -> Arc<TaskStore> {
    let at = "2026-01-01T00:00:00Z";
    let mut task = TaskRecord::new_draft(
        NewTaskRecord {
            task_id: "worker".into(),
            title: "Fixture worker".into(),
            objective: "Fixture".into(),
            workspace: WorkspaceIdentity {
                name: "Work".into(),
                location: WorkspaceLocationIdentity::Local {
                    directory: root.to_owned(),
                },
            },
            repository: RepositoryIdentity {
                common_dir: worker_repo.join(".git"),
                remote_url: None,
            },
            issue: None,
            base: GitBase {
                reference: "main".into(),
                commit: "fixture".into(),
            },
            branch: "fixture".into(),
            executor: ExecutorTarget::Local,
            harness: None,
            stopping_boundary: StoppingBoundary::ImplementUntilTestsPass,
        },
        at,
    );
    task.worktree.path = Some(task_tree.to_owned());
    task.worktree.state = gitterm_core::tasks::TaskWorktreeState::Ready;
    let document = TaskStoreDocument {
        tasks: vec![task],
        delegations: vec![serde_json::from_value(json!({
            "delegation_id": "delegate",
            "kind": "consult",
            "parent": {
                "session_uid": "fixture", "chat_session_id": "owned-chat", "workspace": "Work", "cwd": root,
            },
            "child": {"runner": "codex_consult"},
            "brief": "Fixture",
            "status": gitterm_core::tasks::DelegationStatus::Requested,
            "created_at": at,
            "updated_at": at,
            "options": {"checkout": checkout},
        })).unwrap()],
        ..Default::default()
    };
    let path = root.join("tasks.json");
    std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
    Arc::new(TaskStore::load_read_only(path).unwrap())
}

async fn start(root: &Path, rows: Vec<Value>) -> CatalogWriter {
    let doc = json!({"active_workspace": 0, "workspaces": rows});
    initialize(root, activation(root), doc.as_object().unwrap().clone()).unwrap();
    CatalogWriter::start(root.to_owned()).await.unwrap()
}

fn revision(writer: &CatalogWriter) -> u64 {
    writer.snapshot().unwrap().revision
}

fn claim(writer: &CatalogWriter, uid: &str) -> Mutation {
    let snapshot = writer.snapshot().unwrap();
    Mutation::CommitOwnerEdit(OwnerWorkspaceEdit {
        opened_folder: None,
        workspaces: vec![ChangedRow {
            workspace_uid: uid.into(),
            row: snapshot.workspace_row(uid).unwrap().clone(),
        }],
        work_park_claim: None,
        claims_new_chats: Some(uid.into()),
        closed: vec![],
        order: None,
        active_workspace: None,
        repos: None,
        collapsed_repo_groups: None,
    })
}

async fn mutate(writer: &CatalogWriter, intent: &str, operation: Mutation) {
    writer
        .mutate(
            None,
            "local-owner".into(),
            intent.into(),
            revision(writer),
            operation,
        )
        .await
        .unwrap();
}

fn discover(
    writer: &CatalogWriter,
    chats: &[ChatIndexEntry],
    tasks: &TaskStore,
    all: bool,
) -> Discovery {
    Discovery::run(
        &writer.snapshot().unwrap(),
        writer.work_inputs().subscribe().borrow().clone(),
        all,
        chats,
        tasks,
        false,
    )
    .unwrap()
}

async fn join(writer: &CatalogWriter, chats: &[ChatIndexEntry], tasks: &TaskStore, all: bool) {
    assert!(writer
        .apply_repo_join(discover(writer, chats, tasks, all))
        .await
        .unwrap());
}

fn listed(writer: &CatalogWriter, uid: &str, repo: &Path) -> bool {
    writer
        .snapshot()
        .unwrap()
        .task_workspaces
        .as_ref()
        .unwrap()
        .workspaces
        .iter()
        .find(|row| row.workspace_uid.as_deref() == Some(uid))
        .unwrap()
        .repos
        .iter()
        .any(|dir| Path::new(dir) == repo)
}

#[tokio::test]
async fn repo_join_v6_ownership_parity_and_ordinary_catalog_delta() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let home = folder(&root, "work");
    let owned = folder(&root, "owned");
    let claimed = folder(&root, "claimed");
    let removed = folder(&root, "removed");
    let other = folder(&root, "other");
    let worker_repo = folder(&root, "worker");
    let delegated = folder(&root, "delegated");
    folder(&delegated, ".git");
    let task_tree = folder(&root, "task-tree");
    let tasks = tasks_with_delegation(&root, &delegated, &worker_repo, &task_tree);
    let mut owner = row("owner", &home, &["owned-chat"]);
    owner["repos_removed"] = json!([removed]);
    let writer = start(
        &root,
        vec![owner, row("claim", &home, &[]), row("neither", &home, &[])],
    )
    .await;
    let unclaimed = writer.snapshot().unwrap();
    let mut saved = writer.subscribe();
    let mut index_refresh = writer.work_inputs().catalog.subscribe();
    index_refresh.mark_unchanged();
    mutate(&writer, "claim", claim(&writer, "claim")).await;

    let mut child = chat(
        "child",
        &other,
        vec![
            owned.clone(),
            removed.clone(),
            root.join("missing"),
            task_tree.clone(),
        ],
    );
    child.root_id = Some("owned-chat".into());
    child.facts.as_mut().unwrap().children.push(ChatChild {
        extra: Default::default(),
        session_id: "worker-chat".into(),
        kind: ChildKind::Worker,
        delegation_id: None,
        task_id: Some("worker".into()),
        title: None,
    });
    let chats = vec![
        chat("owned-chat", &other, vec![]),
        chat("in-folder", &home, vec![claimed.clone()]),
        child,
    ];
    join(&writer, &chats, &tasks, true).await;
    let delta = saved.try_recv().unwrap();
    assert_eq!(delta.from_revision, unclaimed.revision);
    assert_eq!(
        delta
            .rows
            .iter()
            .map(|row| row.workspace_uid.as_str())
            .collect::<Vec<_>>(),
        ["owner", "claim"]
    );
    assert!(
        index_refresh.has_changed().unwrap(),
        "a repo join must wake PR discovery and Find"
    );
    assert!(listed(&writer, "owner", &owned));
    assert!(listed(&writer, "owner", &worker_repo));
    assert!(listed(&writer, "owner", &delegated));
    assert!(!listed(&writer, "owner", &task_tree));
    assert!(!listed(&writer, "owner", &claimed));
    assert!(!listed(&writer, "owner", &removed));
    assert!(!listed(&writer, "owner", &root.join("missing")));
    assert!(listed(&writer, "claim", &claimed));
    assert!(!listed(&writer, "claim", &owned));
    assert!(!listed(&writer, "neither", &claimed));
    let snapshot = writer.snapshot().unwrap();
    let updated = snapshot.workspace_row("owner").unwrap();
    assert_eq!(
        updated["repos"],
        json!([home, owned, worker_repo, delegated])
    );
    assert_eq!(updated["repos_removed"], json!([removed]));
    assert!(updated.get("repos_added").is_none());
    assert_eq!(updated["opaque_row"], json!({"retained": true}));
    assert_eq!(snapshot.revision, unclaimed.revision + 1);
    index_refresh.mark_unchanged();
    join(&writer, &chats, &tasks, true).await;
    assert!(!index_refresh.has_changed().unwrap());
    assert_eq!(
        revision(&writer),
        snapshot.revision,
        "no save when no repo joins"
    );
    assert!(matches!(
        saved.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn repo_join_claims_follow_commits_and_never_survive_an_agent_restart() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let home = folder(&root, "work");
    let repo = folder(&root, "repo");
    let after_restart = folder(&root, "after-restart");
    let writer = start(
        &root,
        [
            "park", "close", "first", "restart", "old", "refused", "shared",
        ]
        .into_iter()
        .map(|uid| row(uid, &home, &[]))
        .collect(),
    )
    .await;
    let changes = writer.work_inputs().subscribe();
    let mut older = serde_json::to_value(claim(&writer, "old")).unwrap();
    // An old desktop omits the optional field.
    older
        .as_object_mut()
        .unwrap()
        .remove("claims_new_chats")
        .unwrap();
    mutate(&writer, "old", serde_json::from_value(older).unwrap()).await;
    let refused = writer
        .mutate(
            None,
            "local-owner".into(),
            "refused".into(),
            revision(&writer) + 1,
            claim(&writer, "refused"),
        )
        .await;
    assert!(matches!(refused, Err(CatalogError::Conflict { .. })));
    writer
        .mutate(
            None,
            "desktop-shared".into(),
            "shared".into(),
            revision(&writer),
            claim(&writer, "shared"),
        )
        .await
        .unwrap();
    assert!(!changes.has_changed().unwrap());

    let first = claim(&writer, "first");
    for (uid, operation) in [
        ("first", first.clone()),
        ("park", claim(&writer, "park")),
        ("close", claim(&writer, "close")),
        ("restart", claim(&writer, "restart")),
    ] {
        mutate(&writer, uid, operation).await;
    }
    assert_eq!(changes.borrow().claimed.len(), 4);
    let chats = |ids: &[&str]| Mutation::PatchWorkspace {
        workspace_uid: "first".into(),
        fields: json!({"chats": ids}).as_object().unwrap().clone(),
    };
    mutate(&writer, "owns-first-chat", chats(&["in-folder"])).await;
    mutate(&writer, "transfers-chat", chats(&[])).await;
    mutate(&writer, "first", first).await;
    assert_eq!(
        changes.borrow().claimed.len(),
        3,
        "replay cannot restore the dropped claim"
    );
    mutate(
        &writer,
        "parked",
        Mutation::ParkWorkspace {
            workspace_uid: "park".into(),
            parked: gitterm_core::workspace_config::ParkedInfo {
                note: "fixture".into(),
                parked_at: "2026-01-01T00:00:00Z".into(),
            },
            keep_running: false,
        },
    )
    .await;
    let open = |uid: &str, active| {
        Mutation::SetOpen(SetOpen {
            workspace_uid: uid.into(),
            active,
        })
    };
    mutate(&writer, "closed", open("close", false)).await;
    mutate(&writer, "returned", open("park", true)).await;
    mutate(&writer, "reopened", open("close", true)).await;

    // Only the still-live claim can pull in the folder chat. It is cleared
    // without changing durable workspace rows when the process exits.
    let tasks = TaskStore::empty_read_only();
    join(
        &writer,
        &[chat("in-folder", &home, vec![repo.clone()])],
        &tasks,
        true,
    )
    .await;
    assert!(listed(&writer, "restart", &repo));
    for uid in ["park", "close", "first", "old", "refused", "shared"] {
        assert!(!listed(&writer, uid, &repo), "{uid} must not keep a claim");
    }
    let mut finished = writer.subscribe();
    let before = revision(&writer);
    drop(writer);
    assert!(matches!(
        finished.recv().await,
        Err(broadcast::error::RecvError::Closed)
    ));
    let writer = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match CatalogWriter::start(root.clone()).await {
                Err(CatalogError::Busy) => tokio::task::yield_now().await,
                other => break other.unwrap(),
            }
        }
    })
    .await
    .unwrap();
    join(
        &writer,
        &[chat("in-folder", &home, vec![after_restart.clone()])],
        &tasks,
        true,
    )
    .await;
    assert_eq!(revision(&writer), before);
    assert!(!listed(&writer, "restart", &after_restart));
}

#[tokio::test]
async fn repo_join_folds_worktrees_and_skips_ineligible_rows() {
    use gitterm_core::chat_facts::{CheckoutTouch, RepoTouch};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let home = folder(&root, "work");
    let main = folder(&root, "main");
    let dot_git = folder(&main, ".git");
    let gitdir = folder(&folder(&dot_git, "worktrees"), "linked");
    let linked = folder(&root, "linked");
    std::fs::write(
        linked.join(".git"),
        format!("gitdir: {}\n", gitdir.display()),
    )
    .unwrap();
    std::fs::write(gitdir.join("commondir"), "../..").unwrap();
    std::fs::write(main.join("Cargo.toml"), "[package]\nname = \"fixture\"\n").unwrap();
    let touched = folder(&root, "touched");
    let checkout = folder(&root, "checkout");
    let read_only = folder(&root, "read-only");
    let mut entry = chat("chat", &home, vec![linked.clone()]);
    let facts = entry.facts.as_mut().unwrap();
    facts.repos_touched = vec![
        RepoTouch {
            dir: touched.clone(),
            edits: 1,
            extra: Default::default(),
        },
        RepoTouch {
            dir: read_only.clone(),
            edits: 0,
            extra: Default::default(),
        },
    ];
    facts.checkouts.push(CheckoutTouch {
        dir: checkout.clone(),
        repo: checkout.clone(),
        edits: 1,
        extra: Default::default(),
        last: "2026-01-01T00:00:00Z".into(),
        branch: None,
    });
    let mut legacy = row("legacy", &home, &["chat"]);
    legacy["remote_session"] = json!({
        "label": "Fixture", "host_name": "fixture", "ssh_target": "fixture",
        "identity_file": "", "session_name": "fixture", "remote_dir": "/fixture"
    });
    let mut remote = row("remote", &home, &["chat"]);
    remote["location"] = json!({
        "kind": "remote_agent", "remote_id": "fixture", "workspace_id": "fixture", "root": "/fixture"
    });
    let mut parked = row("parked", &home, &["chat"]);
    parked["parked"] = json!({"note": "fixture", "parked_at": "2026-01-01T00:00:00Z"});
    let mut done = row("done", &home, &["chat"]);
    done["done_at"] = json!("2026-01-01T00:00:00Z");
    let writer = start(
        &root,
        vec![row("local", &home, &["chat"]), legacy, parked, done],
    )
    .await;
    let tasks = TaskStore::empty_read_only();
    // Activation redirects remote-agent rows to presentation data. Inject
    // one to exercise the discovery guard even if such a row reaches a snapshot.
    let mut snapshot = writer.snapshot().unwrap().as_ref().clone();
    snapshot.document["workspaces"]
        .as_array_mut()
        .unwrap()
        .push(remote);
    snapshot.index_workspace_rows();
    snapshot.task_workspaces = super::super::admission::task_workspaces(&snapshot).map(Arc::new);
    let found = Discovery::run(
        &snapshot,
        Requests::default(),
        true,
        std::slice::from_ref(&entry),
        &tasks,
        false,
    )
    .unwrap();
    assert_eq!(
        found
            .rows
            .iter()
            .map(|row| row.uid.as_str())
            .collect::<Vec<_>>(),
        ["local"]
    );
    join(&writer, &[entry], &tasks, true).await;
    for dir in [&main, &touched, &checkout] {
        assert!(listed(&writer, "local", dir));
        for uid in ["legacy", "parked", "done"] {
            assert!(!listed(&writer, uid, dir), "{uid} joined {}", dir.display());
        }
    }
    assert!(!listed(&writer, "local", &linked));
    assert!(!listed(&writer, "local", &read_only));
    let snapshot = writer.snapshot().unwrap();
    let registry = snapshot.document["repos"].as_array().unwrap();
    let main_settings = registry
        .iter()
        .find(|repo| repo["dir"] == json!(main))
        .unwrap();
    assert_eq!(main_settings["run_command"], "cargo run");
    assert_eq!(
        snapshot.workspace_row("local").unwrap()[REPOS_AUTO_ADDED],
        json!([touched, checkout, main])
    );
}

#[tokio::test]
async fn repo_join_idle_chat_moves_and_reopened_rows_trigger_selective_discovery() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let home = folder(&root, "home");
    let repo = folder(&root, "repo");
    let mut closed = row("closed", &home, &["idle"]);
    closed["active"] = json!(false);
    let writer = start(
        &root,
        vec![
            row("previous", &home, &["idle"]),
            row("destination", &home, &[]),
            closed,
        ],
    )
    .await;
    let tasks = TaskStore::empty_read_only();
    let chats = [chat("idle", &home, vec![repo.clone()])];
    join(&writer, &chats, &tasks, false).await;
    assert!(
        listed(&writer, "previous", &repo),
        "activation queues one initial join"
    );

    let edit = |uid: &str, chats: &[&str]| Mutation::PatchWorkspace {
        workspace_uid: uid.into(),
        fields: json!({"chats": chats}).as_object().unwrap().clone(),
    };
    mutate(&writer, "remove-idle", edit("previous", &[])).await;
    mutate(&writer, "move-idle", edit("destination", &["idle"])).await;
    join(&writer, &chats, &tasks, false).await;
    assert!(listed(&writer, "destination", &repo));
    assert!(!listed(&writer, "closed", &repo));
    mutate(
        &writer,
        "reopen",
        Mutation::SetOpen(SetOpen {
            workspace_uid: "closed".into(),
            active: true,
        }),
    )
    .await;
    join(&writer, &chats, &tasks, false).await;
    assert!(listed(&writer, "closed", &repo));
}

#[test]
fn repo_join_uncertain_owner_commit_replays_the_original_claim() {
    use crate::agentd::{stage6::test_write, workspace_catalog::MutationRequest};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let home = folder(&root, "home");
    let doc = json!({"active_workspace": 0, "workspaces": [row("work", &home, &[])]});
    initialize(&root, activation(&root), doc.as_object().unwrap().clone()).unwrap();
    let lock = StateLock::acquire_named_in_existing_root(&root, super::super::WRITER_LOCK).unwrap();
    let published = watch::channel(Err(CatalogError::Inactive)).0;
    let deltas = broadcast::channel(4).0;
    let mut writer = WriterState::load(&lock, published, &deltas);
    let before = writer.published.borrow().clone().unwrap();
    let mut update = before.workspace_row("work").unwrap().clone();
    update["abbrev"] = json!("New");
    let request = || MutationRequest {
        catalog_id: Some(before.catalog_id.clone()),
        intent: "claim".into(),
        principal: "local-owner".into(),
        expected: before.revision,
        operation: owner_edit("work", update.clone(), Some("work")),
    };

    let result = test_write::after(1, || Ok(writer.mutate(&lock, &deltas, request()))).unwrap();
    assert!(matches!(result, Err(CatalogError::Uncertain(_))));
    assert!(writer.work_inputs.subscribe().borrow().claimed.is_empty());
    let (receipt, delta) = writer.mutate(&lock, &deltas, request()).unwrap();
    assert!(delta.is_none(), "the original edit was already saved");
    assert_eq!(receipt.revision, before.revision + 1);
    let pending = writer.work_inputs.subscribe();
    assert!(pending.borrow().claimed.contains("work"));
    assert!(pending.borrow().rows.contains_key("work"));
}

fn owner_edit(uid: &str, row: Value, claim: Option<&str>) -> Mutation {
    Mutation::CommitOwnerEdit(OwnerWorkspaceEdit {
        opened_folder: None,
        workspaces: vec![ChangedRow {
            workspace_uid: uid.into(),
            row,
        }],
        work_park_claim: None,
        claims_new_chats: claim.map(str::to_owned),
        closed: vec![],
        order: None,
        active_workspace: None,
        repos: None,
        collapsed_repo_groups: None,
    })
}

#[tokio::test]
async fn repo_join_hung_probe_allows_tab_title_write_and_a_later_claim() {
    use crate::agentd::pr_watch::drive_repo_joins;
    use gitterm_core::find::publication::RepoInput;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };
    use tokio_util::sync::CancellationToken;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let home = folder(&root, "home");
    let repo = folder(&root, "repo");
    let mut owner = row("owner", &home, &["owned"]);
    owner["tabs"] = json!([{"dir": home, "session_uid": "tab"}]);
    let writer = start(&root, vec![owner, row("claim", &home, &[])]).await;
    let before = writer.snapshot().unwrap();
    let (_index, source) = watch::channel(Some(RepoInput {
        version: 1,
        entries: Arc::new(vec![chat("owned", &home, vec![repo.clone()])]),
    }));
    let (_task_updates, tasks) = watch::channel(0);
    let (release, held) = mpsc::channel();
    let held = Arc::new(std::sync::Mutex::new(Some(held)));
    let (entered, mut started) = tokio::sync::mpsc::unbounded_channel();
    let stopped = CancellationToken::new();
    let passes = Arc::new(AtomicUsize::new(0));
    let task = tokio::spawn(drive_repo_joins(
        writer.clone(),
        source,
        tasks,
        stopped.clone(),
        {
            let passes = passes.clone();
            move |work| {
                passes.fetch_add(1, Ordering::Relaxed);
                entered.send(()).unwrap();
                if let Some(held) = held.lock().unwrap().take() {
                    held.recv().unwrap();
                }
                work.discover(&TaskStore::empty_read_only())
            }
        },
    ));
    started.recv().await.unwrap();
    let mut updated = before.workspace_row("owner").unwrap().clone();
    updated["tabs"][0]["title"] = json!("Busy");
    tokio::time::timeout(
        Duration::from_secs(1),
        mutate(&writer, "title", owner_edit("owner", updated, None)),
    )
    .await
    .unwrap();
    mutate(&writer, "claim", claim(&writer, "claim")).await;
    let mut events = writer.subscribe();
    release.send(()).unwrap();
    let (first, second) = tokio::time::timeout(Duration::from_secs(5), async {
        (events.recv().await.unwrap(), events.recv().await.unwrap())
    })
    .await
    .unwrap();
    assert_eq!(first.rows.len(), 1);
    assert_eq!(first.rows[0].workspace_uid, "owner");
    assert_eq!(first.rows[0].row["tabs"][0]["title"], "Busy");
    assert_eq!(second.rows.len(), 1);
    assert_eq!(second.rows[0].workspace_uid, "claim");
    assert_eq!(passes.load(Ordering::Relaxed), 2);
    assert!(listed(&writer, "owner", &repo));
    assert!(listed(&writer, "claim", &repo));

    let stale = owner_edit(
        "owner",
        before.workspace_row("owner").unwrap().clone(),
        None,
    );
    let refused = writer
        .mutate(
            None,
            "local-owner".into(),
            "rename".into(),
            first.from_revision,
            stale,
        )
        .await;
    assert!(matches!(refused, Err(CatalogError::Conflict { .. })));
    let mut retry = writer
        .snapshot()
        .unwrap()
        .workspace_row("owner")
        .unwrap()
        .clone();
    retry["name"] = json!("Updated");
    mutate(&writer, "rename", owner_edit("owner", retry, None)).await;
    assert!(listed(&writer, "owner", &repo));
    stopped.cancel();
    task.await.unwrap();
}

#[tokio::test]
async fn repo_join_stops_while_probe_is_blocked() {
    use crate::agentd::pr_watch::drive_repo_joins;
    use gitterm_core::find::publication::RepoInput;
    use tokio_util::sync::CancellationToken;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let writer = start(&root, vec![row("work", &root, &["chat"])]).await;
    let (_index, source) = watch::channel(Some(RepoInput {
        version: 1,
        entries: Arc::default(),
    }));
    let (_task_updates, tasks) = watch::channel(0);
    let (entered, mut started) = tokio::sync::mpsc::unbounded_channel();
    let (release, held) = std::sync::mpsc::channel();
    let held = Arc::new(std::sync::Mutex::new(Some(held)));
    let stopped = CancellationToken::new();
    let task = tokio::spawn(drive_repo_joins(
        writer,
        source,
        tasks,
        stopped.clone(),
        move |work| {
            entered.send(()).unwrap();
            let _ = held.lock().unwrap().take().unwrap().recv();
            work.discover(&TaskStore::empty_read_only())
        },
    ));
    started.recv().await.unwrap();
    stopped.cancel();
    let joined = tokio::time::timeout(Duration::from_secs(1), task).await;
    release.send(()).unwrap();
    joined.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn repo_join_retries_task_read_and_save_without_any_new_input() {
    use crate::agentd::pr_watch::drive_repo_joins;
    use gitterm_core::find::publication::RepoInput;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio_util::sync::CancellationToken;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let home = folder(&root, "home");
    let repo = folder(&root, "repo");
    let writer = start(&root, vec![row("work", &home, &["chat"])]).await;
    let dest = root.join("workspace-catalog.json");
    let backup = root.join("fixture-backup");
    std::fs::rename(&dest, &backup).unwrap();
    std::fs::create_dir(&dest).unwrap();
    let (_index, source) = watch::channel(Some(RepoInput {
        version: 1,
        entries: Arc::new(vec![chat("chat", &home, vec![repo.clone()])]),
    }));
    let (_task_updates, tasks) = watch::channel(0);
    let stopped = CancellationToken::new();
    let passes = Arc::new(AtomicUsize::new(0));
    let (outcomes, mut attempts) = tokio::sync::mpsc::unbounded_channel();
    let mut saved = writer.subscribe();
    let task = tokio::spawn(drive_repo_joins(
        writer.clone(),
        source,
        tasks,
        stopped.clone(),
        {
            let passes = passes.clone();
            move |work| {
                let pass = passes.fetch_add(1, Ordering::Relaxed);
                if pass == 2 {
                    std::fs::remove_dir(&dest).unwrap();
                    std::fs::rename(&backup, &dest).unwrap();
                }
                outcomes.send(pass).unwrap();
                if pass == 0 {
                    return Err("read tasks for repo discovery: fixture read failure".into());
                }
                work.discover(&TaskStore::empty_read_only())
            }
        },
    ));
    assert_eq!(attempts.recv().await, Some(0));
    assert_eq!(attempts.recv().await, Some(1));
    assert_eq!(attempts.recv().await, Some(2));
    let delta = saved.recv().await.unwrap();
    assert_eq!(delta.revision, 2);
    assert!(listed(&writer, "work", &repo));
    assert_eq!(passes.load(Ordering::Relaxed), 3);
    stopped.cancel();
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn repo_join_index_feedback_and_sixty_seconds_of_unrelated_updates() {
    use crate::agentd::pr_watch::drive_repo_joins;
    use gitterm_core::{
        chat_facts::{self, runtime::write_facts},
        find::publication::Scope,
        preview::service::ServiceContext,
        tasks::{DelegationStatus, TaskHandoff},
        work::pr_watch::LivePrs,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio_util::sync::CancellationToken;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let home = folder(&root, "home");
    let work = folder(&root, "work");
    let first = folder(&root, "first");
    let worker = folder(&root, "worker");
    let child = folder(&root, "task-worktree");
    let project = home.join(".claude/projects/fixture");
    for dir in [
        &project,
        &home.join(".codex/sessions"),
        &home.join(".pi/agent/sessions"),
    ] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let transcript = project.join("owned-chat.jsonl");
    let write_transcript = |revision: usize| {
        let user = json!({
            "type": "user", "cwd": work, "timestamp": "2026-01-01T00:00:00Z",
            "message": {"role": "user", "content": "Fixture prompt"},
        });
        let text = "a".repeat(revision);
        let assistant =
            json!({"type": "assistant", "message": {"role": "assistant", "content": text}});
        std::fs::write(&transcript, format!("{user}\n{assistant}\n")).unwrap();
    };
    write_transcript(0);
    std::fs::write(
        project.join("other-chat.jsonl"),
        json!({
            "type": "user", "cwd": first, "timestamp": "2026-01-01T00:00:00Z",
            "message": {"role": "user", "content": "Fixture in the new checkout"},
        })
        .to_string(),
    )
    .unwrap();
    let facts = chat_facts::facts_path(
        &chat_facts::facts_dir(&root),
        ChatBackend::Claude,
        "owned-chat",
    )
    .unwrap();
    write_facts(
        &facts,
        &ChatFacts {
            repo_work: vec![first.clone()],
            children: vec![ChatChild {
                extra: Default::default(),
                session_id: "worker-child".into(),
                kind: ChildKind::Worker,
                delegation_id: None,
                task_id: Some("worker".into()),
                title: None,
            }],
            ..Default::default()
        },
    )
    .unwrap();

    let stored = tasks_with_delegation(&root, &work, &worker, &child);
    let task_fixture = stored.tasks()[0].clone();
    let delegation = stored.delegations()[0].clone();
    let tasks_path = root.join("tasks.json");
    std::fs::write(
        &tasks_path,
        serde_json::to_vec(&TaskStoreDocument::default()).unwrap(),
    )
    .unwrap();
    let mut task_store = TaskStore::load(&tasks_path).unwrap();
    let writer = start(&root, vec![row("work", &work, &["owned-chat"])]).await;
    let live = Arc::new(
        LivePrs::new(
            root.clone(),
            tasks_path,
            Arc::new(ServiceContext::production(&root, "repo-join-fixture").unwrap()),
            Some(home),
            Arc::new(|| Err("fixture has no GitHub client".into())),
        )
        .with_catalog_source({
            let writer = writer.clone();
            move || {
                writer
                    .snapshot()
                    .unwrap()
                    .task_workspaces
                    .clone()
                    .map_err(|err| format!("{err:?}"))
            }
        }),
    );
    live.use_committed_tasks(&mut task_store);
    live.register_background().unwrap();
    refresh(&live);
    let source = live.find_publication();
    let scope = Scope::Workspace("work".into());
    assert_eq!(source.snapshot().partition(&scope).len(), 1);
    let mut repo_inputs = source.subscribe_repo_inputs();
    let tasks = live.subscribe_repo_task_inputs();
    let stopped = CancellationToken::new();
    let mut saves = writer.subscribe();
    let mut index_refresh = writer.work_inputs().catalog.subscribe();
    let passes = Arc::new(AtomicUsize::new(0));
    let job = tokio::spawn(drive_repo_joins(
        writer.clone(),
        repo_inputs.clone(),
        tasks,
        stopped.clone(),
        {
            let live = live.clone();
            let passes = passes.clone();
            move |work| {
                passes.fetch_add(1, Ordering::Relaxed);
                work.discover(live.tasks_for_repo_join()?.as_ref())
            }
        },
    ));

    until(|| saves.try_recv().is_ok()).await;
    assert!(listed(&writer, "work", &first));
    assert!(index_refresh.has_changed().unwrap());
    let before = repo_inputs.borrow_and_update().as_ref().unwrap().version;
    index_refresh.mark_unchanged();
    live.catalog_changed();
    refresh(&live);
    assert_eq!(source.snapshot().partition(&scope).len(), 2);
    let after = repo_inputs.borrow_and_update().as_ref().unwrap().version;
    assert!(after <= before + 1);
    assert!(!index_refresh.has_changed().unwrap());
    assert!(saves.try_recv().is_err());
    let before_streaming = 1 + (after - before) as usize;
    until(|| passes.load(Ordering::Relaxed) >= before_streaming).await;

    for n in 1..=60 {
        write_transcript(n);
        live.request_refresh();
        refresh(&live);
        tokio::time::advance(Duration::from_secs(1)).await;
    }
    assert!(!repo_inputs.has_changed().unwrap());
    assert_eq!(passes.load(Ordering::Relaxed), before_streaming);
    assert!(before_streaming <= 2);
    assert!(!index_refresh.has_changed().unwrap());

    task_store.insert(task_fixture).unwrap();
    until(|| saves.try_recv().is_ok()).await;
    assert!(listed(&writer, "work", &worker));
    task_store.insert_delegation(delegation).unwrap();
    // Ensure the inserted delegation has been processed before sampling the
    // status updates. Its checkout is the home, so it cannot save a new repo.
    let expected = before_streaming + 2;
    until(|| passes.load(Ordering::Relaxed) >= expected).await;
    index_refresh.mark_unchanged();

    let mut task_inputs = live.subscribe_repo_task_inputs();
    for n in 1..=60 {
        let timestamp = format!("2026-01-01T00:01:{:02}Z", n - 1);
        task_store
            .set_delegation_status(
                "delegate",
                if n % 2 == 0 {
                    DelegationStatus::Interrupted
                } else {
                    DelegationStatus::Running
                },
                &timestamp,
            )
            .unwrap();
        let mut task = task_store.get("worker").unwrap().clone();
        task.handoff = Some(TaskHandoff {
            summary: format!("Fixture progress {n}"),
            updated_at: timestamp.clone(),
            updated_by_session_id: None,
            decisions: vec![],
            next_steps: vec![],
            blockers: vec![],
        });
        task.updated_at = timestamp;
        task_store.replace(task).unwrap();
        tokio::time::advance(Duration::from_secs(1)).await;
    }
    assert!(!task_inputs.has_changed().unwrap());
    task_inputs.mark_unchanged();
    assert_eq!(passes.load(Ordering::Relaxed), expected);
    assert!(!index_refresh.has_changed().unwrap());
    assert!(saves.try_recv().is_err());
    eprintln!("repo discovery count after index feedback: {before_streaming}; streaming and status updates: 0 each over 60 seconds");
    stopped.cancel();
    job.await.unwrap();
    live.finish().unwrap();
}

fn refresh(live: &gitterm_core::work::pr_watch::LivePrs) {
    if let Err(error) = live.refresh_background() {
        assert_eq!(error, "fixture has no GitHub client");
    }
}

async fn until(mut condition: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(std::time::Instant::now() < deadline);
        tokio::task::yield_now().await;
    }
}

#[test]
fn repo_join_cost_at_ten_thousand_chats() {
    use crate::agentd::workspace_catalog::MutationRequest;
    use std::time::Instant;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let work = folder(&root, "work");
    let repo = folder(&root, "known");
    let worker = folder(&root, "worker");
    let task_tree = folder(&root, "task-tree");
    let extra = folder(&root, "extra");
    let fixture = tasks_with_delegation(&root, &work, &worker, &task_tree);
    let tasks_path = root.join("tasks.json");
    let tasks = (0..800)
        .map(|i| {
            let mut task = fixture.tasks()[0].clone();
            task.task_id = format!("task-{i}");
            task
        })
        .collect();
    let store = TaskStoreDocument {
        tasks,
        ..Default::default()
    };
    std::fs::write(&tasks_path, serde_json::to_vec(&store).unwrap()).unwrap();
    let tasks = TaskStore::load_read_only(tasks_path).unwrap();
    let mut chats = Vec::new();
    let mut rows = Vec::new();
    for i in 0..20 {
        let id = format!("root-{i}");
        let mut workspace = row(&format!("work-{i}"), &work, &[&id]);
        workspace["repos"] = json!([work, repo]);
        rows.push(workspace);
        chats.push(chat(&id, &work, vec![repo.clone()]));
        for j in 0..499 {
            let mut child = chat(&format!("child-{i}-{j}"), &work, vec![]);
            child.facts = None;
            child.root_id = Some(id.clone());
            chats.push(child);
        }
    }
    let doc = json!({"active_workspace": 0, "workspaces": rows});
    initialize(&root, activation(&root), doc.as_object().unwrap().clone()).unwrap();
    let lock = StateLock::acquire_named_in_existing_root(&root, super::super::WRITER_LOCK).unwrap();
    let published = watch::channel(Err(CatalogError::Inactive)).0;
    let deltas = broadcast::channel(4).0;
    let mut writer = WriterState::load(&lock, published, &deltas);
    let snapshot = writer.published.borrow().clone().unwrap();
    let pending = writer.work_inputs.subscribe();
    let begin = Instant::now();
    let empty = Discovery::run(
        &snapshot,
        pending.borrow().clone(),
        true,
        &chats,
        &tasks,
        false,
    )
    .unwrap();
    let full = begin.elapsed();
    assert!(empty.rows.is_empty(), "no writer command is needed");
    writer.work_inputs.complete(&empty.requests);
    assert_eq!(snapshot.revision, 1);

    let mut updated = snapshot.workspace_row("work-0").unwrap().clone();
    updated["dir"] = json!(worker);
    writer
        .mutate(
            &lock,
            &deltas,
            MutationRequest {
                catalog_id: Some(snapshot.catalog_id.clone()),
                principal: "local-owner".into(),
                intent: "changed-dir".into(),
                expected: snapshot.revision,
                operation: owner_edit("work-0", updated, None),
            },
        )
        .unwrap();
    let snapshot = writer.published.borrow().clone().unwrap();
    chats[0]
        .facts
        .as_mut()
        .unwrap()
        .repo_work
        .push(extra.clone());
    let begin = Instant::now();
    let result = Discovery::run(
        &snapshot,
        pending.borrow().clone(),
        false,
        &chats,
        &tasks,
        false,
    )
    .unwrap();
    let one = begin.elapsed();
    assert_eq!(result.rows.len(), 1);
    let begin = Instant::now();
    assert!(writer.apply_repo_join(&lock, &deltas, result).unwrap());
    let applied = begin.elapsed();
    let saved = writer.published.borrow().clone().unwrap();
    assert_eq!(saved.revision, 3);
    assert!(saved.workspace_row("work-0").unwrap()["repos"]
        .as_array()
        .unwrap()
        .contains(&json!(extra)));
    eprintln!("repo discovery 10k chats/20 workspaces/800 tasks: full {full:?}, one {one:?}; writer no-op 0 (no command), save {applied:?}");
}

#[tokio::test]
async fn repo_join_conflicts_with_stale_desktop_edit_and_normal_retry_keeps_the_repo() {
    use crate::agentd::{
        local_owner_server,
        server::GitTermAgentService,
        stage4::rpc_tests::fixture_with_document,
        workspace_catalog::{import::ImportPaths, rpc::CatalogService},
    };
    use gitterm_core::{
        desktop_store::DesktopStore,
        remote::stage4_client::{self, LocalAgent, MemoryVault},
        stage4,
    };
    let fixture = fixture_with_document(b"{}", true, |base| {
        json!({"active_workspace": 0, "workspaces": [row("work", &base.join("desktop"), &["chat"])]})
    }).await;
    fixture.services.activate(None, true).await.unwrap();
    let agent = fixture.services.host.root();
    let base = agent.parent().unwrap();
    let home = base.join("desktop");
    let repo = folder(base, "repo");
    let presentation = folder(base, "presentation");
    let unanswered = base.join("unanswered-volume");
    let document = json!({
        "active_workspace": 0,
        "workspaces": [row("work", &home, &["chat"])],
        "repos": [{"dir": unanswered, "env": {"KEEP": "pending"}}],
    });
    initialize(
        agent,
        Activation {
            source: home.clone(),
            ..activation(&home)
        },
        document.as_object().unwrap().clone(),
    )
    .unwrap();
    let catalog = CatalogService::start(
        ImportPaths {
            agent: agent.to_path_buf(),
            source: home.clone(),
            legacy_live_record: base.join("legacy-record"),
            backups: base.join("backups"),
        },
        Arc::new("fixture-catalog-owner".into()),
        Arc::new("fixture-shared".into()),
        None,
    )
    .await
    .unwrap();
    let writer = catalog.writer();
    let identity = fixture.services.identity.clone().unwrap();
    let service = GitTermAgentService::new("fixture".into())
        .with_workspace_config_root(home.clone())
        .with_local_host(agent, "fixture-owner".into())
        .unwrap()
        .with_stage4_fixture(fixture.services.clone(), Some(catalog))
        .with_desktop_identity(identity.clone());
    let bound = local_owner_server::bind(agent).await.unwrap();
    let server = tokio::spawn(local_owner_server::serve(
        service,
        identity,
        Arc::new("fixture-owner".into()),
        bound,
    ));
    std::fs::write(agent.join(stage4_client::TOKEN_FILE), "fixture-owner").unwrap();
    let backend = stage4_client::open(
        &LocalAgent::read(agent).unwrap(),
        &MemoryVault::default(),
        stage4::CLIENT_STORES,
        false,
        "Repo join fixture",
    )
    .await
    .unwrap()
    .stage7_backend(None);
    let initial = backend.catalog_snapshot().await.unwrap();
    let (resolution_permit, resolver_entered) =
        super::super::repo_keys::pause_resolution(unanswered.clone());
    let desktop = DesktopStore::with_workspace_catalog(
        Arc::new(StateLock::acquire(&presentation).unwrap()),
        &home,
        backend,
        initial,
        None,
    )
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), resolver_entered)
        .await
        .unwrap()
        .unwrap();
    let published = desktop.latest_catalog().unwrap();
    assert!(published
        .repos
        .iter()
        .any(|repo| Path::new(&repo.dir) == unanswered && repo.env["KEEP"] == "pending"));
    assert!(desktop
        .repo_keys()
        .unwrap()
        .canonical_path(unanswered.to_str().unwrap())
        .is_none());
    let (entered, started) = oneshot::channel();
    let (release, pending) = std::sync::mpsc::channel();
    let edit = |file: &mut gitterm_core::workspace_config::WorkspacesFile| {
        file.workspaces[0].name = "Updated".into();
        Ok(())
    };
    let stale = desktop.try_edit_workspaces(move |file| {
        entered.send(()).unwrap();
        pending.recv().unwrap();
        edit(file)
    });
    started.await.unwrap();
    join(
        &writer,
        &[chat("chat", &home, vec![repo.clone()])],
        &TaskStore::empty_read_only(),
        true,
    )
    .await;
    release.send(()).unwrap();
    let error = tokio::task::spawn_blocking(move || stale.wait())
        .await
        .unwrap()
        .unwrap_err();
    assert!(error.contains("workspace catalog revision"), "{error}");
    until(|| {
        desktop.latest_catalog().unwrap().workspaces[0]
            .repos
            .iter()
            .any(|dir| Path::new(dir) == repo)
    })
    .await;
    assert_eq!(desktop.latest_catalog().unwrap().workspaces[0].name, "work");
    let retry = desktop.try_edit_workspaces(edit);
    let saved = tokio::task::spawn_blocking(move || retry.wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.workspaces[0].name, "Updated");
    assert!(listed(&writer, "work", &repo));
    assert!(desktop
        .repo_keys()
        .unwrap()
        .canonical_path(unanswered.to_str().unwrap())
        .is_none());
    drop(resolution_permit);
    drop(desktop);
    server.abort();
    let _ = server.await;
}
