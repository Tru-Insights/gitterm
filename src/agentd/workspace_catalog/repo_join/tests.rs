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

async fn join(writer: &CatalogWriter, chats: Vec<ChatIndexEntry>, all: bool) -> u64 {
    writer
        .join_index_repos(Arc::new(chats), Arc::new(TaskStore::empty_read_only()), all)
        .await
        .unwrap()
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
    let chats = Arc::new(chats);
    assert_eq!(
        writer
            .join_index_repos(chats.clone(), tasks.clone(), true)
            .await
            .unwrap(),
        1
    );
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
        !index_refresh.has_changed().unwrap(),
        "the join save must not wake indexing"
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
    assert_eq!(
        writer.join_index_repos(chats, tasks, true).await.unwrap(),
        1
    );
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
        ["park", "close", "first", "restart", "old", "refused"]
            .into_iter()
            .map(|uid| row(uid, &home, &[]))
            .collect(),
    )
    .await;
    let changes = writer.work_inputs().claims.subscribe();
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
    assert_eq!(*changes.borrow(), 4);
    let chats = |ids: &[&str]| Mutation::PatchWorkspace {
        workspace_uid: "first".into(),
        fields: json!({"chats": ids}).as_object().unwrap().clone(),
    };
    mutate(&writer, "owns-first-chat", chats(&["in-folder"])).await;
    mutate(&writer, "transfers-chat", chats(&[])).await;
    mutate(&writer, "first", first).await;
    assert_eq!(
        *changes.borrow(),
        4,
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
    assert_eq!(
        join(
            &writer,
            vec![chat("in-folder", &home, vec![repo.clone()])],
            true
        )
        .await,
        4
    );
    assert!(listed(&writer, "restart", &repo));
    for uid in ["park", "close", "first", "old", "refused"] {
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
    assert_eq!(
        join(
            &writer,
            vec![chat("in-folder", &home, vec![after_restart.clone()])],
            true
        )
        .await,
        0
    );
    assert_eq!(revision(&writer), before);
    assert!(!listed(&writer, "restart", &after_restart));
}
