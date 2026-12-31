use serde_json::json;
use std::path::Path;

use super::*;

pub(super) fn activation(root: &Path) -> Activation {
    Activation {
        source: root.join("historical-source"),
        source_identity: Some((41, 42)),
        backup: Some(root.join("fixture-backup")),
        source_file: None,
        replaces: None,
    }
}

pub(super) fn fixture() -> Map<String, Value> {
    let rows: Vec<_> = (0..43)
        .map(|index| {
            json!({
                "workspace_uid": format!("row-{index}"),
                "name": format!("Workspace {index}"),
                "abbrev": "ws",
                "dir": format!("/fixture/{}", index % 10),
                "color": "Blue",
                "active": index % 3 == 0,
                "parked": (index % 3 == 1).then_some(json!({
                    "note": "waiting", "parked_at": "2026-12-01T00:00:00Z", "opaque_wake_rule": {}
                })),
                "tabs": [{
                    "dir": "/fixture",
                    "session_uid": format!("tab-{index}"),
                    "opaque_tab": {"history": [1, 2, 3]}
                }],
                "active_tab": 0,
                "opaque_row": true
            })
        })
        .collect();
    let mut document = json!({
        "active_workspace": 3,
        "workspaces": rows,
        "opaque_document": {"welcome": true}
    });
    document["workspaces"][42]
        .as_object_mut()
        .unwrap()
        .remove("workspace_uid");
    document.as_object().unwrap().clone()
}

fn open(uid: &str, active: bool) -> SetOpen {
    SetOpen {
        workspace_uid: uid.to_owned(),
        active,
    }
}

fn patch(id: &str, chat: &str) -> TabMetadata {
    TabMetadata {
        workspace_uid: format!("row-{id}"),
        session_uid: format!("tab-{id}"),
        chat_session_id: Some(ChatSessionPatch::Set(chat.into())),
        worker_shutdown_refused: None,
    }
}

#[cfg(unix)]
#[tokio::test]
async fn repo_edits_resolve_aliases_and_project_commands_in_the_owner() {
    use gitterm_core::workspace_config::RepoEdit;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let repo = root.join("project");
    let alias = root.join("alias");
    std::fs::create_dir(&repo).unwrap();
    std::fs::write(repo.join("Cargo.toml"), "").unwrap();
    std::os::unix::fs::symlink(&repo, &alias).unwrap();
    let mut document = fixture();
    document.get_mut("workspaces").unwrap()[0]["dir"] = json!(root);
    let snapshot = initialize(&root, activation(&root), document).unwrap();
    let writer = CatalogWriter::start(root.clone()).await.unwrap();
    let mutate = |revision, edit| {
        writer.mutate(
            Some(snapshot.catalog_id.clone()),
            "local-owner".into(),
            uuid::Uuid::new_v4().to_string(),
            revision,
            Mutation::EditRepo {
                workspace_uid: "row-0".into(),
                edit,
            },
        )
    };
    let add = mutate(
        snapshot.revision,
        RepoEdit::Add {
            dir: alias.clone(),
            detected_command: Some("caller cannot choose the detected command".into()),
        },
    )
    .await
    .unwrap();
    let saved = writer.snapshot().unwrap();
    let work = &saved.document["workspaces"][0];
    assert_eq!(work["repos"][1], json!(repo));
    assert_eq!(work["opaque_row"], json!(true));
    assert_eq!(work["tabs"][0]["opaque_tab"]["history"], json!([1, 2, 3]));
    assert!(saved.document["repos"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| { row["dir"] == json!(repo) && row["run_command"] == "cargo run" }));
    let edit = mutate(
        add.revision,
        RepoEdit::RunCommand {
            dir: alias.clone(),
            draft: "custom run".into(),
        },
    )
    .await
    .unwrap();
    assert!(writer.snapshot().unwrap().document["repos"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| { row["dir"] == json!(repo) && row["run_command"] == "custom run" }));
    let remove = mutate(edit.revision, RepoEdit::Remove(vec![alias]))
        .await
        .unwrap();
    assert!(remove.revision > edit.revision);
    assert_eq!(
        writer.snapshot().unwrap().document["workspaces"][0]["repos"],
        json!([root])
    );
    assert!(mutate(
        remove.revision,
        RepoEdit::Add {
            dir: root.join("missing"),
            detected_command: None,
        }
    )
    .await
    .is_err());
    assert_eq!(writer.snapshot().unwrap().revision, remove.revision);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn stage6_k1_fields_dropped_after_p() {
    use crate::agentd::stage4::receipt::{self, HandoffReceipt, ReceiptState};
    let root = tempfile::tempdir().unwrap();
    let mut document = fixture();
    document.insert("collapsed_repo_groups".into(), json!(["tools"]));
    document.get_mut("workspaces").unwrap()[0]["collapsed_issue_groups"] = json!(["done"]);
    let first = initialize(root.path(), activation(root.path()), document).unwrap();
    assert!(first.document.contains_key("active_workspace"));
    assert!(first.document["workspaces"][0].get("active_tab").is_some());
    let lock =
        StateLock::acquire_named_in_existing_root(root.path(), ".stage4-state.lock").unwrap();
    receipt::save(
        &lock,
        &HandoffReceipt {
            handoff: gitterm_core::stage4::HANDOFF_PRESENTATION.into(),
            id: "fixture".into(),
            source: first.activation.source.clone(),
            source_identity: first.activation.source_identity,
            files: vec![],
            state: ReceiptState::Active,
            catalog_receipt: None,
            notes: vec![],
            extra: Map::new(),
        },
    )
    .unwrap();
    let writer = CatalogWriter::start(root.path().into()).await.unwrap();
    let current = writer.snapshot().unwrap();
    let check = |snapshot: &Snapshot| {
        assert!(!snapshot.document.contains_key("active_workspace"));
        assert!(!snapshot.document.contains_key("collapsed_repo_groups"));
        let row = &snapshot.document["workspaces"][0];
        assert!(row.get("active_tab").is_none());
        assert!(row.get("collapsed_issue_groups").is_none());
        assert_eq!(row["opaque_row"], true);
    };
    check(&current);
    writer
        .mutate(
            None,
            "local-owner".into(),
            "late-edit".into(),
            current.revision,
            Mutation::PatchWorkspace {
                workspace_uid: "row-0".into(),
                fields: json!({"active_tab": 0, "collapsed_issue_groups": [], "name": "Renamed"})
                    .as_object()
                    .unwrap()
                    .clone(),
            },
        )
        .await
        .unwrap();
    let latest = writer.snapshot().unwrap();
    check(&latest);
    assert_eq!(latest.document["workspaces"][0]["name"], "Renamed");
}

#[tokio::test]
async fn publishes_only_committed_rows_and_replays_same_intent() {
    let root = tempfile::tempdir().unwrap();
    let first = initialize(root.path(), activation(root.path()), fixture()).unwrap();
    let writer = CatalogWriter::start(root.path().into()).await.unwrap();
    let mut events = writer.subscribe();
    let receipt = writer
        .set_open("owner".into(), "close".into(), 1, open("row-0", false))
        .await
        .unwrap();
    let event = events.try_recv().unwrap();
    assert_eq!((event.from_revision, event.revision), (1, 2));
    assert_eq!(receipt.revision, 2);
    assert_eq!(event.rows.len(), 1);
    assert_eq!(event.rows[0].workspace_uid, "row-0");
    assert_eq!(event.rows[0].row["active"], false);
    assert_eq!(
        event.rows[0].row["tabs"][0]["opaque_tab"]["history"],
        json!([1, 2, 3])
    );
    assert_eq!(
        writer
            .set_open("owner".into(), "close".into(), 1, open("row-0", false))
            .await,
        Ok(receipt.clone())
    );
    assert!(matches!(
        writer
            .set_open("owner".into(), "close".into(), 2, open("row-15", false))
            .await,
        Err(CatalogError::Invalid(_))
    ));
    assert_eq!(
        writer
            .set_open(
                "another-owner".into(),
                "close".into(),
                1,
                open("row-0", true)
            )
            .await,
        Err(CatalogError::Conflict { revision: 2 })
    );
    assert!(events.try_recv().is_err());
    let last = writer.snapshot().unwrap();
    assert_eq!(last.catalog_id, first.catalog_id);
    for index in 1..43 {
        assert_eq!(
            last.document["workspaces"][index],
            first.document["workspaces"][index]
        );
    }
}

#[tokio::test]
async fn tab_move_commits_both_rows_and_preserves_the_saved_tab() {
    let root = tempfile::tempdir().unwrap();
    let mut document = fixture();
    let rows = document
        .get_mut("workspaces")
        .unwrap()
        .as_array_mut()
        .unwrap();
    rows[0]["tabs"][0]["dir"] = json!(root.path());
    rows[3]["dir"] = json!(root.path());
    let first = initialize(root.path(), activation(root.path()), document).unwrap();
    let tab = first.document["workspaces"][0]["tabs"][0].clone();
    let destination_tab = &first.document["workspaces"][3]["tabs"][0];
    let writer = CatalogWriter::start(root.path().into()).await.unwrap();
    let mut events = writer.subscribe();
    let wrong_destination = Mutation::MoveTab {
        workspace_uid: "row-0".into(),
        destination_uid: "row-5".into(),
        catalog_tab_id: tab["catalog_tab_id"].as_str().unwrap().into(),
        before_tab_id: None,
    };
    assert!(writer
        .mutate(
            None,
            "owner".into(),
            "bad-move".into(),
            1,
            wrong_destination
        )
        .await
        .is_err());
    assert_eq!(writer.snapshot().unwrap().revision, 1);
    assert!(events.try_recv().is_err());
    let move_tab = Mutation::MoveTab {
        workspace_uid: "row-0".into(),
        destination_uid: "row-3".into(),
        catalog_tab_id: tab["catalog_tab_id"].as_str().unwrap().into(),
        before_tab_id: destination_tab["catalog_tab_id"]
            .as_str()
            .map(str::to_owned),
    };
    let receipt = writer
        .mutate(None, "owner".into(), "move".into(), 1, move_tab.clone())
        .await
        .unwrap();
    let delta = events.try_recv().unwrap();
    assert_eq!(delta.revision, receipt.revision);
    assert_eq!(delta.rows.len(), 2);
    assert_eq!(delta.rows[0].row["tabs"], json!([]));
    assert_eq!(delta.rows[1].row["tabs"][0], tab);
    assert_eq!(delta.rows[1].row["active_tab"], 1);
    assert_eq!(
        writer
            .mutate(None, "owner".into(), "move".into(), 1, move_tab)
            .await,
        Ok(receipt)
    );
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn a_running_park_wakes_only_for_its_retained_session_and_current_park() {
    use gitterm_core::{park::WakeReason, workspace_config::ParkedInfo};

    let root = tempfile::tempdir().unwrap();
    initialize(root.path(), activation(root.path()), fixture()).unwrap();
    let writer = CatalogWriter::start(root.path().into()).await.unwrap();
    writer
        .mutate(
            None,
            "owner".into(),
            "park".into(),
            1,
            Mutation::ParkWorkspace {
                workspace_uid: "row-0".into(),
                parked: ParkedInfo {
                    note: "wait".into(),
                    parked_at: "2026-12-01T00:00:00Z".into(),
                },
                keep_running: true,
            },
        )
        .await
        .unwrap();
    let parked = writer.snapshot().unwrap();
    let row = &parked.document["workspaces"][0];
    let park_id = row["running_park_id"].as_str().unwrap();
    let mut events = writer.subscribe();
    for (id, park, session) in [
        ("old", "old-park-id", "tab-0"),
        ("phone", park_id, "new-phone-chat"),
        ("retained", park_id, "tab-0"),
    ] {
        writer
            .mutate(
                None,
                "agent".into(),
                id.into(),
                0,
                Mutation::WakePark {
                    workspace_uid: "row-0".into(),
                    park_id: park.into(),
                    session_uid: session.into(),
                    reason: WakeReason::NeedsYou,
                },
            )
            .await
            .unwrap();
    }
    let delta = events.try_recv().unwrap();
    assert_eq!(delta.rows.len(), 1);
    assert_eq!(delta.rows[0].row["active"], true);
    assert_eq!(delta.rows[0].row["park_wake_reason"], "needs_you");
    assert!(delta.rows[0].row.get("parked").is_none());
    assert_eq!(delta.rows[0].row["tabs"], row["tabs"]);
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn single_writer_and_exact_identity() {
    let root = tempfile::tempdir().unwrap();
    let mut document = fixture();
    document.get_mut("workspaces").unwrap()[1]["workspace_uid"] = json!("row-0");
    initialize(root.path(), activation(root.path()), document).unwrap();
    let writer = CatalogWriter::start(root.path().into()).await.unwrap();
    assert!(matches!(
        CatalogWriter::start(root.path().into()).await,
        Err(CatalogError::Busy)
    ));
    assert_eq!(
        writer
            .set_open("owner".into(), "ambiguous".into(), 1, open("row-0", false))
            .await,
        Err(CatalogError::Target),
    );
    // A different row on the same checkout is still an addressable row.
    assert!(writer
        .set_open("owner".into(), "unique".into(), 1, open("row-10", true))
        .await
        .is_ok());
    assert_eq!(
        writer.snapshot().unwrap().document["workspaces"][1]["workspace_uid"],
        "row-0"
    );
}

#[test]
fn coalesces_pending_metadata_with_a_durable_ordering_barrier() {
    use std::thread;

    let root = tempfile::tempdir().unwrap();
    initialize(root.path(), activation(root.path()), fixture()).unwrap();
    let lock = StateLock::acquire_named_in_existing_root(root.path(), WRITER_LOCK).unwrap();
    let (queue, receiver) = mpsc::channel(QUEUE_CAPACITY);
    let (deltas, mut events) = broadcast::channel(QUEUE_CAPACITY);
    let enqueue = |patch| {
        let (reply, receipt) = oneshot::channel();
        assert!(queue
            .try_send(Command::TabMetadata(MetadataRequest { patch, reply }))
            .is_ok());
        receipt
    };
    let first = enqueue(patch("0", "first"));
    let second = enqueue(patch("0", "second"));
    let (reply, closed) = oneshot::channel();
    assert!(queue
        .try_send(Command::Mutate {
            request: MutationRequest {
                catalog_id: None,
                principal: "owner".into(),
                intent: "close".into(),
                expected: 2,
                operation: Mutation::SetOpen(open("row-0", false)),
            },
            reply,
        })
        .is_ok());
    let last = enqueue(patch("0", "second"));
    drop(queue);
    thread::spawn(move || {
        let (publish, _) = watch::channel(Err(CatalogError::Inactive));
        let state = WriterState::load(&lock, publish, &deltas);
        run(&lock, receiver, deltas, state)
    })
    .join()
    .unwrap();

    assert_eq!(first.blocking_recv().unwrap().unwrap().revision, 2);
    assert_eq!(second.blocking_recv().unwrap().unwrap().revision, 2);
    assert_eq!(closed.blocking_recv().unwrap().unwrap().0.revision, 3);
    assert_eq!(last.blocking_recv().unwrap().unwrap().revision, 3);
    let patched = events.try_recv().unwrap();
    assert_eq!(patched.rows.len(), 1);
    assert_eq!(patched.rows[0].row["tabs"][0]["chat_session_id"], "second");
    assert_eq!(patched.rows[0].row["active"], true);
    let closed = events.try_recv().unwrap();
    assert_eq!(closed.rows.len(), 1);
    assert_eq!(closed.rows[0].row["active"], false);
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn stale_durable_edits_cannot_overwrite_new_tab_metadata() {
    let root = tempfile::tempdir().unwrap();
    initialize(root.path(), activation(root.path()), fixture()).unwrap();
    let writer = CatalogWriter::start(root.path().into()).await.unwrap();
    assert_eq!(
        writer
            .patch_tab(patch("0", "fresh"))
            .await
            .unwrap()
            .revision,
        2
    );
    assert_eq!(
        writer
            .set_open("owner".into(), "stale".into(), 1, open("row-0", false))
            .await,
        Err(CatalogError::Conflict { revision: 2 }),
    );
    writer
        .set_open("owner".into(), "unrelated".into(), 1, open("row-1", true))
        .await
        .unwrap();
    let snapshot = writer.snapshot().unwrap();
    assert_eq!(
        snapshot.document["workspaces"][0]["tabs"][0]["chat_session_id"],
        "fresh"
    );
}

#[tokio::test]
async fn busy_document_lock_rejects_edit_without_publication_and_allows_retry() {
    let root = tempfile::tempdir().unwrap();
    let catalog = initialize(root.path(), activation(root.path()), fixture()).unwrap();
    let writer = CatalogWriter::start(root.path().into()).await.unwrap();
    let lock =
        StateLock::acquire_named(root.path(), gitterm_core::workspace_document::LOCK_FILE).unwrap();
    let mut events = writer.subscribe();
    assert_eq!(writer.snapshot().unwrap().revision, 1);
    let operation = Mutation::SetOpen(open("row-0", false));
    let result = writer
        .mutate(
            Some(catalog.catalog_id.clone()),
            "owner".into(),
            "close".into(),
            1,
            operation.clone(),
        )
        .await;
    assert_eq!(result, Err(CatalogError::Busy));
    assert!(events.try_recv().is_err());
    drop(lock);
    let receipt = writer
        .mutate(
            Some(catalog.catalog_id),
            "owner".into(),
            "close".into(),
            1,
            operation,
        )
        .await
        .unwrap();
    assert_eq!(receipt.revision, 2);
    assert_eq!(events.try_recv().unwrap().rows.len(), 1);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn managed_creation_replays_the_row_and_initial_tab_receipt() {
    use gitterm_core::settings::WorkspaceColor;

    let root = tempfile::tempdir().unwrap();
    let first = initialize(root.path(), activation(root.path()), fixture()).unwrap();
    let writer = CatalogWriter::start(root.path().into()).await.unwrap();
    let work = root.path().join("work");
    let operation = Mutation::CreateWorkspace {
        parent: work.display().to_string(),
        name: "A test workspace".into(),
        color: WorkspaceColor::Lavender,
        repos: Vec::new(),
        decisions_repo: None,
        initial_tab: Some(json!({"dir": "", "repo_dir": "", "startup_command": "claude"})),
        claims_new_chats: true,
    };
    let intent = uuid::Uuid::new_v4().to_string();
    let mut notices = writer.subscribe();
    let claims = writer.work_inputs().subscribe();
    let before_claim = claims.borrow().version;
    let create = || {
        writer.mutate(
            Some(first.catalog_id.clone()),
            "local-owner".into(),
            intent.clone(),
            1,
            operation.clone(),
        )
    };
    let receipt = create().await.unwrap();
    assert_eq!(create().await.unwrap(), receipt);
    assert_eq!(claims.borrow().version, before_claim + 1);
    let delta = notices.try_recv().unwrap();
    assert_eq!(delta.rows.len(), 1);
    let row = &delta.rows[0].row;
    assert_eq!(row["workspace_uid"], receipt.workspace_uid.unwrap());
    assert_eq!(
        row["tabs"][0]["session_uid"],
        receipt.initial_session_uid.unwrap()
    );
    assert_eq!(row["tabs"][0]["startup_command"], "claude");
    assert_eq!(row["tabs"][0]["dir"], row["dir"]);
    assert_eq!(row["tabs"][0]["repo_dir"], row["dir"]);
    assert!(notices.try_recv().is_err());
    assert_eq!(std::fs::read_dir(work).unwrap().count(), 1);
}

#[tokio::test]
async fn durable_intents_check_the_row_and_reorder_sends_its_own_delta() {
    let root = tempfile::tempdir().unwrap();
    initialize(root.path(), activation(root.path()), fixture()).unwrap();
    let writer = CatalogWriter::start(root.path().into()).await.unwrap();
    let mut deltas = writer.subscribe();
    writer
        .set_open("owner".into(), "close-0".into(), 1, open("row-0", false))
        .await
        .unwrap();
    writer
        .set_open("owner".into(), "open-1".into(), 1, open("row-1", true))
        .await
        .unwrap();
    assert!(matches!(
        writer
            .set_open("owner".into(), "stale-0".into(), 1, open("row-0", true))
            .await,
        Err(CatalogError::Conflict { revision: 3 })
    ));
    let snapshot = writer.snapshot().unwrap();
    let mut order = workspace_order(snapshot.document["workspaces"].as_array().unwrap()).unwrap();
    order.swap(9, 12);
    writer
        .mutate(
            None,
            "owner".into(),
            "reorder".into(),
            3,
            Mutation::Reorder {
                workspace_uids: order.clone(),
            },
        )
        .await
        .unwrap();
    assert_eq!(deltas.try_recv().unwrap().rows[0].workspace_uid, "row-0");
    assert_eq!(deltas.try_recv().unwrap().rows[0].workspace_uid, "row-1");
    let delta = deltas.try_recv().unwrap();
    assert!(delta.rows.is_empty());
    assert_eq!(delta.order, Some(order));
    assert_eq!(delta.active_workspace, Some(4));
}

#[test]
fn mirror_rows_become_open_view_descriptors_and_plain_tabs_get_only_catalog_ids() {
    let root = tempfile::tempdir().unwrap();
    let mut document = fixture();
    let rows = document
        .get_mut("workspaces")
        .unwrap()
        .as_array_mut()
        .unwrap();
    rows[1]["location"] =
        json!({"kind":"remote_agent","remote_id":"mini","workspace_id":"name","root":"/fixture"});
    rows[0]["bottom_terminals"] = json!([{"dir":"/fixture"}]);
    rows[0]["tabs"][0]
        .as_object_mut()
        .unwrap()
        .remove("session_uid");
    let imported = initialize(root.path(), activation(root.path()), document).unwrap();
    assert_eq!(
        imported.document["workspaces"].as_array().unwrap().len(),
        42
    );
    assert_eq!(
        imported.document["legacy_host_views"][0]["remote_id"],
        "mini"
    );
    assert_eq!(
        imported.document["legacy_host_views"][0]["workspace_id"],
        "name"
    );
    let saved = &imported.document["workspaces"][0];
    for tab in [&saved["tabs"][0], &saved["bottom_terminals"][0]] {
        assert!(tab.get("session_uid").is_none());
        assert!(uuid::Uuid::parse_str(tab["catalog_tab_id"].as_str().unwrap()).is_ok());
    }
    assert_ne!(
        saved["tabs"][0]["catalog_tab_id"],
        saved["bottom_terminals"][0]["catalog_tab_id"]
    );
}

#[test]
fn coalesces_owner_selection_without_discarding_per_workspace_fields() {
    use gitterm_core::issues::IssueGroup;

    let root = tempfile::tempdir().unwrap();
    let first = initialize(root.path(), activation(root.path()), fixture()).unwrap();
    let lock = StateLock::acquire_named_in_existing_root(root.path(), WRITER_LOCK).unwrap();
    let (queue, receiver) = mpsc::channel(QUEUE_CAPACITY);
    let (deltas, mut events) = broadcast::channel(QUEUE_CAPACITY);
    let enqueue = |uid: &str, groups| {
        let (reply, receipt) = oneshot::channel();
        assert!(queue
            .try_send(Command::Selection(selection::Request {
                catalog_id: Some(first.catalog_id.clone()),
                workspace_uid: uid.into(),
                active_tab: Some(0),
                collapsed_issue_groups: groups,
                reply,
            }))
            .is_ok());
        receipt
    };
    let first = enqueue("row-0", Some(IssueGroup::default_collapsed()));
    let second = enqueue("row-6", Some(vec![]));
    drop(queue);
    std::thread::spawn(move || {
        let (publication, _) = watch::channel(Err(CatalogError::Inactive));
        let state = WriterState::load(&lock, publication, &deltas);
        run(&lock, receiver, deltas, state);
    })
    .join()
    .unwrap();
    let (first, acknowledged) = first.blocking_recv().unwrap().unwrap();
    let (second, _) = second.blocking_recv().unwrap().unwrap();
    assert_eq!(acknowledged.unwrap().revision, first.revision);
    assert_eq!((first.revision, second.revision), (2, 2));
    assert_eq!(first.workspace_uid.as_deref(), Some("row-0"));
    assert_eq!(second.workspace_uid.as_deref(), Some("row-6"));
    let delta = events.try_recv().unwrap();
    assert_eq!(delta.active_workspace, Some(2));
    assert_eq!(delta.rows.len(), 2);
    assert_eq!(delta.rows[0].workspace_uid, "row-0");
    assert_eq!(delta.rows[1].workspace_uid, "row-6");
    assert!(events.try_recv().is_err());
}
#[tokio::test]
async fn a_run_command_edit_updates_the_shared_repo_and_its_legacy_home_copies() {
    use gitterm_core::remote::{catalog::CatalogProjection, protocol::v6::CatalogDocument};

    let root = tempfile::tempdir().unwrap();
    let mut document = fixture();
    for row in document
        .get_mut("workspaces")
        .unwrap()
        .as_array_mut()
        .unwrap()
    {
        row["color"] = "blue".into();
    }
    document.insert(
        "repos".into(),
        json!([{"dir":"/fixture/0", "run_command":"old", "env":{"PRIVATE_ENV_KEY":"value"}, "opaque_repo":true}]),
    );
    let before = initialize(root.path(), activation(root.path()), document).unwrap();
    let mut owner = CatalogProjection::from_snapshot(CatalogDocument {
        catalog_id: before.catalog_id,
        revision: before.revision,
        document_json: serde_json::to_vec(&before.document).unwrap(),
        activation_json: vec![],
        repo_keys_follow: false,
    })
    .unwrap();
    let writer = CatalogWriter::start(root.path().into()).await.unwrap();
    let mut changes = writer.subscribe();
    let receipt = writer
        .mutate(
            None,
            "desktop".into(),
            "set-run-command".into(),
            1,
            Mutation::PatchWorkspace {
                workspace_uid: "row-0".into(),
                fields: json!({"run_command":"new"}).as_object().unwrap().clone(),
            },
        )
        .await
        .unwrap();
    assert_eq!(receipt.revision, 2);
    let delta = changes.try_recv().unwrap();
    assert_eq!(
        delta
            .rows
            .iter()
            .map(|row| row.workspace_uid.as_str())
            .collect::<Vec<_>>(),
        ["row-0", "row-10", "row-20", "row-30", "row-40"]
    );
    owner.apply_delta(Arc::unwrap_or_clone(delta)).unwrap();
    let repo = &owner.document.repos[0];
    assert_eq!(repo.run_command.as_deref(), Some("new"));
    assert_eq!(repo.env["PRIVATE_ENV_KEY"], "value");
    assert_eq!(repo.extra["opaque_repo"], true);
    let saved = writer.snapshot().unwrap();
    assert_eq!(saved.document["repos"][0]["run_command"], "new");
    assert_eq!(saved.document["workspaces"][20]["run_command"], "new");
    assert_eq!(
        writer
            .set_open(
                "owner".into(),
                "stale-shared-home".into(),
                1,
                open("row-10", true)
            )
            .await,
        Err(CatalogError::Conflict { revision: 2 }),
    );
}

#[tokio::test]
async fn closing_a_parked_row_preserves_its_saved_sessions_and_reopening_works() {
    let root = tempfile::tempdir().unwrap();
    let before = initialize(root.path(), activation(root.path()), fixture()).unwrap();
    let writer = CatalogWriter::start(root.path().into()).await.unwrap();
    let closed = writer
        .set_open(
            "owner".into(),
            "close-parked".into(),
            1,
            open("row-1", false),
        )
        .await
        .unwrap();
    assert_eq!(closed.revision, 2);
    let saved = writer.snapshot().unwrap();
    let row = &saved.document["workspaces"][1];
    assert_eq!(row["active"], false);
    assert!(row.get("parked").is_none());
    assert_eq!(row["tabs"], before.document["workspaces"][1]["tabs"]);
    writer
        .set_open("owner".into(), "reopen".into(), 2, open("row-1", true))
        .await
        .unwrap();
    assert_eq!(
        writer.snapshot().unwrap().document["workspaces"][1]["active"],
        true
    );
}

#[tokio::test]
async fn a_replaceable_tab_field_update_accepts_a_stale_revision_and_keeps_opaque_data() {
    use gitterm_core::remote::catalog::{ChangedTabFields, CATALOG_TAB_ID};

    let root = tempfile::tempdir().unwrap();
    let first = initialize(root.path(), activation(root.path()), fixture()).unwrap();
    let tab = &first.document["workspaces"][0]["tabs"][0];
    let id = tab[CATALOG_TAB_ID].as_str().unwrap().to_owned();
    let writer = CatalogWriter::start(root.path().into()).await.unwrap();
    writer
        .set_open(
            "owner".into(),
            "park".into(),
            first.revision,
            open("row-0", false),
        )
        .await
        .unwrap();
    let changed = writer
        .mutate(
            Some(first.catalog_id),
            "owner".into(),
            "metadata".into(),
            first.revision,
            Mutation::PatchTabFields {
                workspace_uid: "row-0".into(),
                tabs: vec![ChangedTabFields {
                    catalog_tab_id: id.clone(),
                    fields: [("chat_session_id".into(), Value::from("confirmed"))]
                        .into_iter()
                        .collect(),
                }],
            },
        )
        .await
        .unwrap();
    let current = writer.snapshot().unwrap();
    let row = &current.document["workspaces"][0];
    assert_eq!(changed.revision, 3);
    assert_eq!(row["active"], false);
    assert_eq!(row["tabs"][0][CATALOG_TAB_ID], id);
    assert_eq!(row["tabs"][0]["chat_session_id"], "confirmed");
    assert_eq!(row["tabs"][0]["opaque_tab"]["history"], json!([1, 2, 3]));
}

#[tokio::test]
async fn legacy_intents_replay_and_shrink_on_the_next_commit() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("workspace-catalog.json");
    let initial = initialize(root.path(), activation(root.path()), fixture()).unwrap();
    let mut raw: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let large_operation = Mutation::PatchWorkspace {
        workspace_uid: "row-0".into(),
        fields: [("run_command".into(), Value::String("x".repeat(16_384)))]
            .into_iter()
            .collect(),
    };
    let receipt = json!({"revision": initial.revision, "catalog_id": initial.catalog_id});
    let count = 24;
    for index in 0..count {
        raw["intents"]["owner"][&format!("fixture-{index}")] = json!({
            "committed_at": unix_seconds(), "operation": large_operation, "receipt": receipt
        });
    }
    std::fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
    let writer = CatalogWriter::start(root.path().into()).await.unwrap();
    assert_eq!(
        writer
            .mutate(
                None,
                "owner".into(),
                "fixture-0".into(),
                initial.revision,
                large_operation
            )
            .await
            .unwrap()
            .revision,
        initial.revision
    );
    writer
        .set_open(
            "owner".into(),
            "new".into(),
            initial.revision,
            open("row-0", false),
        )
        .await
        .unwrap();
    let saved: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let intents = saved["intents"]["owner"].as_object().unwrap();
    assert_eq!(intents.len(), count + 1);
    for intent in intents.values() {
        assert!(intent.get("operation").is_none());
        assert_eq!(intent["operation_digest"].as_str().unwrap().len(), 64);
    }
    assert!(serde_json::to_vec(intents).unwrap().len() < 256 * (count + 1));
}

#[tokio::test]
async fn incomplete_acp_transfer_keeps_tab_and_chat_membership_at_source() {
    use gitterm_core::remote::catalog::{ChangedRow, OwnerWorkspaceEdit};

    let root = tempfile::tempdir().unwrap();
    let mut document = fixture();
    let rows = document["workspaces"].as_array_mut().unwrap();
    rows[0]["tabs"][0] = json!({
        "dir": root.path(), "session_uid": "10000000-0000-4000-8000-000000000007", "tab_kind": "agent",
        "agent_config": {"backend":"acp", "agent":"codex", "model":"fixture"},
        "chat_session_id": "fixture-provider"
    });
    rows[0]["chats"] = json!(["fixture-provider"]);
    rows[3]["chats"] = json!([]);
    rows[3]["dir"] = json!(root.path());
    let first = initialize(root.path(), activation(root.path()), document).unwrap();
    let mut source = first.document["workspaces"][0].clone();
    let mut target = first.document["workspaces"][3].clone();
    let tab = source["tabs"].as_array_mut().unwrap().remove(0);
    source["chats"] = json!([]);
    target["tabs"].as_array_mut().unwrap().push(tab.clone());
    target["chats"] = json!(["fixture-provider"]);
    let writer = CatalogWriter::start(root.path().into()).await.unwrap();
    for operation in [
        Mutation::MoveTab {
            workspace_uid: "row-0".into(),
            destination_uid: "row-3".into(),
            catalog_tab_id: tab["catalog_tab_id"].as_str().unwrap().into(),
            before_tab_id: None,
        },
        Mutation::CommitOwnerEdit(OwnerWorkspaceEdit {
            workspaces: vec![
                ChangedRow {
                    workspace_uid: "row-0".into(),
                    row: source,
                },
                ChangedRow {
                    workspace_uid: "row-3".into(),
                    row: target,
                },
            ],
            work_park_claim: None,
            claims_new_chats: None,
            opened_folder: None,
            closed: vec![],
            order: None,
            active_workspace: None,
            repos: None,
            collapsed_repo_groups: None,
        }),
    ] {
        let result = writer
            .mutate(
                None,
                "owner".into(),
                uuid::Uuid::new_v4().to_string(),
                1,
                operation,
            )
            .await;
        assert!(result.is_err());
        assert_eq!(writer.snapshot().unwrap().document, first.document);
    }
}
