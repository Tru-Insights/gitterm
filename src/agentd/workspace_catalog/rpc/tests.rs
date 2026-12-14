use super::*;
use crate::agentd::workspace_catalog::{
    initialize,
    tests::{activation, fixture},
};
use gitterm_core::remote::{
    catalog::SetOpen,
    protocol::v6::{
        workspace_catalog_client::WorkspaceCatalogClient,
        workspace_catalog_server::WorkspaceCatalogServer,
    },
};
use tonic::transport::{Channel, Server};

fn authenticated<T>(token: &str, message: T) -> Request<T> {
    let mut request = Request::new(message);
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    request
}

async fn connect(address: std::net::SocketAddr) -> WorkspaceCatalogClient<Channel> {
    WorkspaceCatalogClient::connect(format!("http://{address}"))
        .await
        .unwrap()
}

#[tokio::test]
async fn rejects_using_the_shared_token_as_the_installation_credential() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let shared = Arc::new(String::from("fixture-shared"));
    let result = CatalogService::start(
        ImportPaths {
            source: root.join("source"),
            agent: root.clone(),
            legacy_live_record: root.join("record"),
            backups: root.join("backups"),
        },
        shared.clone(),
        shared,
        None,
    )
    .await;
    assert!(matches!(result, Err(CatalogError::Invalid(message)) if message.contains("distinct")));
}

struct Fixture {
    _temp: tempfile::TempDir,
    serve: tokio::task::JoinHandle<()>,
    client: WorkspaceCatalogClient<Channel>,
    catalog: Snapshot,
    phone: String,
}

impl Fixture {
    async fn start() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let mut document = fixture();
        let row = &mut document.get_mut("workspaces").unwrap()[0];
        row["env"] = serde_json::json!({"GH_TOKEN": "workspace-secret"});
        row["opaque"] = serde_json::json!({"PRIVATE_ENV_KEY": "opaque-secret"});
        row["tabs"][0]["startup_command"] = "show private-startup-argument".into();
        document.insert(
            "opaque_document".into(),
            serde_json::json!({"remote_agents": [{"token_ref": "remote-agent-token"}]}),
        );
        document.get_mut("workspaces").unwrap()[9]["tabs"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"dir": "/fixture/9", "session_uid": "tab-9-second"}));
        let catalog = initialize(&root, activation(&root), document).unwrap();
        let phones = PhoneRegistry::load(&root).unwrap();
        let pairing = phones
            .create_pairing("fixture", crate::agentd::phones::PhoneScope::Full)
            .unwrap();
        let phone = phones.redeem(&pairing.code).unwrap().token;
        let service = CatalogService::start(
            ImportPaths {
                source: catalog.activation.source.clone(),
                agent: root.clone(),
                legacy_live_record: root.join("unused-record"),
                backups: root.join("unused-backups"),
            },
            Arc::new("fixture-owner".into()),
            Arc::new("fixture-shared".into()),
            None,
        )
        .await
        .unwrap()
        .with_phones(phones);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let serve = tokio::spawn(async move {
            Server::builder()
                .add_service(WorkspaceCatalogServer::new(service))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
                .await
                .unwrap();
        });
        Self {
            _temp: temp,
            serve,
            client: connect(address).await,
            catalog,
            phone,
        }
    }

    fn activation(&self, token: &str) -> Request<CatalogActivateRequest> {
        authenticated(
            token,
            CatalogActivateRequest {
                source_root: self.catalog.activation.source.display().to_string(),
                accept_unflushed_iced: true,
                accept_unflushed_gpui: true,
                replace_catalog_id: None,
            },
        )
    }

    fn mutation(&self, operation: Mutation) -> CatalogMutationRequest {
        CatalogMutationRequest {
            catalog_id: self.catalog.catalog_id.clone(),
            revision: 1,
            intent_id: uuid::Uuid::new_v4().to_string(),
            operation_json: serde_json::to_vec(&operation).unwrap(),
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.serve.abort();
    }
}

fn patch(fields: serde_json::Value) -> Mutation {
    Mutation::PatchWorkspace {
        workspace_uid: "row-0".into(),
        fields: fields.as_object().unwrap().clone(),
    }
}

#[tokio::test]
async fn loopback_owner_can_activate_read_and_write_private_metadata() {
    let mut fixture = Fixture::start().await;
    let mut wrong = fixture.activation("fixture-owner");
    wrong.get_mut().source_root.push_str("-different");
    assert_eq!(
        fixture.client.activate(wrong).await.unwrap_err().code(),
        tonic::Code::FailedPrecondition,
    );
    let activation = fixture.activation("fixture-owner");
    let full = fixture
        .client
        .activate(activation)
        .await
        .unwrap()
        .into_inner();
    assert!(String::from_utf8(full.document_json)
        .unwrap()
        .contains("GH_TOKEN"));
    let mut request = fixture.mutation(patch(serde_json::json!({"env": {"GH_TOKEN": "updated"}})));
    let wrong_catalog = uuid::Uuid::new_v4().to_string();
    let right_catalog = std::mem::replace(&mut request.catalog_id, wrong_catalog);
    assert_eq!(
        fixture
            .client
            .mutate(authenticated("fixture-owner", request.clone()))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    request.catalog_id = right_catalog;
    let receipt = fixture
        .client
        .mutate(authenticated("fixture-owner", request.clone()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(receipt.revision, 2);
    let delta: Delta = serde_json::from_slice(&receipt.delta_json).unwrap();
    assert_eq!((delta.from_revision, delta.revision), (1, 2));
    assert_eq!(
        CatalogMutationReceipt {
            delta_json: Vec::new(),
            ..receipt
        },
        fixture
            .client
            .mutate(authenticated("fixture-owner", request))
            .await
            .unwrap()
            .into_inner()
    );
}

#[tokio::test]
async fn shared_desktop_can_rename_but_cannot_override_activation_or_write_private_metadata() {
    let mut fixture = Fixture::start().await;
    let activation = fixture.activation("fixture-shared");
    assert_eq!(
        fixture
            .client
            .activate(activation)
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    let forbidden = fixture.mutation(patch(
        serde_json::json!({"name":"Allowed", "env":{"GH_TOKEN":"bad"}}),
    ));
    assert_eq!(
        fixture
            .client
            .mutate(authenticated("fixture-shared", forbidden))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    let policy = fixture.mutation(Mutation::SetPhoneAutoMode { enabled: true });
    assert_eq!(
        fixture
            .client
            .mutate(authenticated("fixture-shared", policy))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied,
    );
    let rename = fixture.mutation(patch(serde_json::json!({"name":"Remote rename"})));
    let receipt = fixture
        .client
        .mutate(authenticated("fixture-shared", rename))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(receipt.workspace_uid, "row-0");
    assert_eq!(receipt.revision, 2);
}

#[tokio::test]
async fn paired_phone_can_read_even_if_closed_but_cannot_mutate_the_catalog() {
    let mut fixture = Fixture::start().await;
    let listed = fixture
        .client
        .list_host_rows(authenticated(&fixture.phone, CatalogHostRowsRequest {}))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.rows.len(), 43);
    assert_eq!(listed.rows[2].state, "closed");
    let close = fixture.mutation(Mutation::SetOpen(SetOpen {
        workspace_uid: "row-0".into(),
        active: false,
    }));
    assert_eq!(
        fixture
            .client
            .mutate(authenticated(&fixture.phone, close))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    let activate = fixture.activation(&fixture.phone);
    assert_eq!(
        fixture.client.activate(activate).await.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );
}

#[tokio::test]
async fn denied_credentials_get_no_catalog_and_read_projections_never_include_private_fields() {
    let mut fixture = Fixture::start().await;
    let request = || authenticated("unknown", CatalogSnapshotRequest {});
    assert_eq!(
        fixture.client.snapshot(request()).await.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        fixture.client.watch(request()).await.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );
    let clean = |bytes: &[u8]| {
        let json = std::str::from_utf8(bytes).unwrap();
        for forbidden in [
            "GH_TOKEN",
            "workspace-secret",
            "private-command-argument",
            "PRIVATE_ENV_KEY",
            "opaque-secret",
            "remote_agents",
            "remote-agent-token",
        ] {
            assert!(!json.contains(forbidden), "projection included {forbidden}");
        }
    };
    let mut watches = Vec::new();
    for token in ["fixture-shared", &fixture.phone] {
        let mut watch = fixture
            .client
            .watch(authenticated(token, CatalogSnapshotRequest {}))
            .await
            .unwrap()
            .into_inner();
        let Event::Snapshot(snapshot) = watch.message().await.unwrap().unwrap().event.unwrap()
        else {
            panic!("expected a snapshot")
        };
        assert!(snapshot.activation_json.is_empty());
        clean(&snapshot.document_json);
        watches.push(watch);
    }
    let change = fixture.mutation(patch(
        serde_json::json!({"name": "Changed", "run_command": "show private-command-argument"}),
    ));
    fixture
        .client
        .mutate(authenticated("fixture-owner", change))
        .await
        .unwrap();
    for mut watch in watches {
        let Event::DeltaJson(json) = watch.message().await.unwrap().unwrap().event.unwrap() else {
            panic!("expected a delta")
        };
        clean(&json);
        let delta: Delta = serde_json::from_slice(&json).unwrap();
        assert_eq!(delta.rows[0].workspace_uid, "row-0");
        assert_eq!(delta.rows[0].row["name"], "Changed");
        assert_eq!(delta.rows[0].row.as_object().unwrap().len(), 6);
    }
}

#[tokio::test]
async fn desktop_tabs_keep_private_fields_on_the_host_and_reject_phone_access() {
    use gitterm_core::remote::catalog::DesktopTabs;

    let mut fixture = Fixture::start().await;
    let request = || CatalogDesktopTabsRequest {
        workspace_uids: vec!["row-0".into()],
    };
    assert_eq!(
        fixture
            .client
            .list_desktop_tabs(authenticated(&fixture.phone, request()))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied,
    );
    let list = fixture
        .client
        .list_desktop_tabs(authenticated("fixture-shared", request()))
        .await
        .unwrap()
        .into_inner();
    let text = std::str::from_utf8(&list.rows_json).unwrap();
    assert!(!text.contains("private-startup-argument"));
    assert!(!text.contains("opaque_tab"));
    assert!(!text.contains("GH_TOKEN"));
    let mut rows: Vec<DesktopTabs> = serde_json::from_slice(&list.rows_json).unwrap();
    let mut tab = rows[0].tabs.pop().unwrap();
    let id = tab.catalog_tab_id.clone();
    assert!(uuid::Uuid::parse_str(&id).is_ok());
    tab.chat_session_id = Some("chat-updated-by-desktop".into());
    let command = fixture.mutation(Mutation::EditDesktopTabs {
        workspace_uid: "row-0".into(),
        upsert: vec![tab],
        remove: Vec::new(),
        order: None,
    });
    fixture
        .client
        .mutate(authenticated("fixture-shared", command))
        .await
        .unwrap();
    let full = fixture
        .client
        .snapshot(authenticated("fixture-owner", CatalogSnapshotRequest {}))
        .await
        .unwrap()
        .into_inner();
    let document: serde_json::Value = serde_json::from_slice(&full.document_json).unwrap();
    let tab = &document["workspaces"][0]["tabs"][0];
    assert_eq!(tab["catalog_tab_id"], id);
    assert_eq!(tab["chat_session_id"], "chat-updated-by-desktop");
    assert_eq!(tab["startup_command"], "show private-startup-argument");
    assert_eq!(tab["opaque_tab"]["history"], serde_json::json!([1, 2, 3]));
}

#[tokio::test]
async fn legacy_tabs_import_only_on_the_owner_and_keep_the_host_inventory_on_retry() {
    use serde_json::json;

    let mut fixture = Fixture::start().await;
    let root = fixture._temp.path().canonicalize().unwrap();
    let home = root.join("mini-home");
    let laptop_path = root.join("legacy-home-alias");
    std::fs::create_dir(&home).unwrap();
    std::os::unix::fs::symlink(&home, &laptop_path).unwrap();
    let create = fixture.mutation(Mutation::OpenFolder {
        directory: home.to_string_lossy().into_owned(),
        name: Some("Mini scratch".into()),
        initial_tab: None,
    });
    let workspace = fixture
        .client
        .mutate(authenticated("fixture-owner", create))
        .await
        .unwrap()
        .into_inner();
    let import = |id: String, startup: &str, bottom_terminals: Vec<serde_json::Value>| {
        Mutation::ImportLegacyTabs {
            workspace_uid: workspace.workspace_uid.clone(),
            import_id: id,
            settings: json!({"run_command":"cargo run"})
                .as_object()
                .unwrap()
                .clone(),
            tabs: vec![json!({
                "dir": laptop_path,
                "session_uid": "older-conversation",
                "startup_command": startup
            })],
            bottom_terminals,
        }
    };
    let initial = import(
        uuid::Uuid::new_v4().to_string(),
        "codex resume fixture",
        vec![],
    );
    let mut initial = fixture.mutation(initial);
    initial.revision = workspace.revision;
    assert_eq!(
        fixture
            .client
            .mutate(authenticated("fixture-shared", initial.clone()))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied,
    );
    let first = fixture
        .client
        .mutate(authenticated("fixture-owner", initial))
        .await
        .unwrap()
        .into_inner();
    let legacy = import(
        uuid::Uuid::new_v4().to_string(),
        "duplicate must not replace the host tab",
        vec![json!({"dir": laptop_path, "opaque_bottom": true})],
    );
    let mut update = fixture.mutation(legacy.clone());
    update.revision = first.revision;
    let saved = fixture
        .client
        .mutate(authenticated("fixture-owner", update))
        .await
        .unwrap()
        .into_inner();
    let mut retry = fixture.mutation(legacy);
    retry.revision = saved.revision;
    let repeated = fixture
        .client
        .mutate(authenticated("fixture-owner", retry))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(repeated.revision, saved.revision);

    let full = fixture
        .client
        .snapshot(authenticated("fixture-owner", CatalogSnapshotRequest {}))
        .await
        .unwrap()
        .into_inner();
    let document: serde_json::Value = serde_json::from_slice(&full.document_json).unwrap();
    let row = document["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["workspace_uid"] == workspace.workspace_uid)
        .unwrap();
    assert_eq!(row["run_command"], "cargo run");
    assert_eq!(row["tabs"].as_array().unwrap().len(), 1);
    assert_eq!(row["tabs"][0]["startup_command"], "codex resume fixture");
    assert_eq!(row["bottom_terminals"].as_array().unwrap().len(), 1);
    assert_eq!(row["bottom_terminals"][0]["opaque_bottom"], true);
    assert!(row["bottom_terminals"][0].get("session_uid").is_none());
    assert!(uuid::Uuid::parse_str(
        row["bottom_terminals"][0]["catalog_tab_id"]
            .as_str()
            .unwrap()
    )
    .is_ok());
}

#[tokio::test]
async fn phone_watch_skips_host_selection_and_keeps_its_revision_chain() {
    let mut fixture = Fixture::start().await;
    let mut watch = fixture
        .client
        .watch(authenticated(&fixture.phone, CatalogSnapshotRequest {}))
        .await
        .unwrap()
        .into_inner();
    let Event::Snapshot(snapshot) = watch.message().await.unwrap().unwrap().event.unwrap() else {
        panic!("expected initial snapshot");
    };
    let selection = fixture.mutation(Mutation::SelectWorkspace {
        workspace_uid: "row-9".into(),
        active_tab: Some(1),
        collapsed_issue_groups: None,
    });
    let receipt = fixture
        .client
        .mutate(authenticated("fixture-owner", selection))
        .await
        .unwrap()
        .into_inner();
    assert!(receipt.revision > snapshot.revision);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), watch.message())
            .await
            .is_err()
    );
    let mut rename = fixture.mutation(patch(serde_json::json!({"name": "renamed"})));
    rename.revision = receipt.revision;
    fixture
        .client
        .mutate(authenticated("fixture-owner", rename))
        .await
        .unwrap();
    let event = tokio::time::timeout(std::time::Duration::from_secs(2), watch.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .event
        .unwrap();
    let Event::DeltaJson(bytes) = event else {
        panic!("expected projected delta");
    };
    let delta: Delta = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(delta.from_revision, snapshot.revision);
    assert_eq!(delta.revision, receipt.revision + 1);
    assert_eq!(delta.rows[0].row["name"], "renamed");
}

#[tokio::test]
async fn shared_desktop_cannot_close_a_host_workspace() {
    let mut fixture = Fixture::start().await;
    let close = fixture.mutation(Mutation::SetOpen(SetOpen {
        workspace_uid: "row-0".into(),
        active: false,
    }));
    let error = fixture
        .client
        .mutate(authenticated("fixture-shared", close.clone()))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::PermissionDenied);
    let response = fixture
        .client
        .list_host_rows(authenticated("fixture-shared", CatalogHostRowsRequest {}))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.rows[0].state, "open");
    fixture
        .client
        .mutate(authenticated("fixture-owner", close))
        .await
        .unwrap();
    let response = fixture
        .client
        .list_host_rows(authenticated("fixture-shared", CatalogHostRowsRequest {}))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.rows[0].state, "closed");
}

async fn start_notice_service(root: &Path) -> CatalogService {
    let activation = activation(root);
    initialize(root, activation.clone(), fixture()).unwrap();
    CatalogService::start(
        ImportPaths {
            source: activation.source,
            agent: root.to_owned(),
            legacy_live_record: root.join("unused-record"),
            backups: root.join("unused-backups"),
        },
        Arc::new("owner".into()),
        Arc::new("shared".into()),
        None,
    )
    .await
    .unwrap()
}

async fn warns_about_legacy_writer(service: &CatalogService, desktop: Option<u32>) -> bool {
    service
        .source_notices(desktop)
        .await
        .contains(&gitterm_core::remote::catalog::LEGACY_WRITER_PRESENT.to_owned())
}

#[tokio::test]
async fn local_desktop_reidentifies_after_agent_restart_and_remote_viewers_share_the_exemption() {
    use std::process::{Command, Stdio};

    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let _desktop = gitterm_core::state_lock::StateLock::acquire(&activation(&root).source).unwrap();
    let service = start_notice_service(&root).await;

    let mut previous_desktop = Command::new("/bin/cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let pid = previous_desktop.id();
    let start = gitterm_core::worker_process::macos::info(pid)
        .unwrap()
        .unwrap()
        .start_us;
    service
        .legacy_writers
        .lock()
        .unwrap()
        .holders
        .push((pid, Some(start)));
    drop(previous_desktop.stdin.take());
    assert!(previous_desktop.wait().unwrap().success());

    assert!(warns_about_legacy_writer(&service, None).await);
    assert!(!warns_about_legacy_writer(&service, Some(std::process::id())).await);
    assert!(!warns_about_legacy_writer(&service, None).await);
}

#[tokio::test]
async fn the_periodic_refresh_finds_a_late_legacy_writer_and_clears_a_gone_holder() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let service = start_notice_service(&root).await;
    let source = activation(&root).source;
    tokio::time::pause();
    tokio::task::yield_now().await;
    assert!(service.legacy_writers.lock().unwrap().holders.is_empty());

    let iced = gitterm_core::state_lock::StateLock::acquire(&source).unwrap();
    assert!(service.legacy_writers.lock().unwrap().holders.is_empty());
    tokio::time::advance(LEGACY_WRITER_REFRESH).await;
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(8), async {
        while !warns_about_legacy_writer(&service, None).await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    drop(iced);
    tokio::time::pause();
    tokio::time::advance(LEGACY_WRITER_REFRESH).await;
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(8), async {
        while warns_about_legacy_writer(&service, None).await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn phone_watch_keeps_catalog_order_when_a_legacy_row_becomes_visible() {
    use gitterm_core::remote::catalog::{ChangedRow, OwnerWorkspaceEdit};

    let mut fixture = Fixture::start().await;
    let mut watch = fixture
        .client
        .watch(authenticated(&fixture.phone, CatalogSnapshotRequest {}))
        .await
        .unwrap()
        .into_inner();
    async fn next_event(watch: &mut tonic::Streaming<CatalogWatchEvent>) -> Event {
        tokio::time::timeout(std::time::Duration::from_secs(2), watch.message())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .event
            .unwrap()
    }
    next_event(&mut watch).await;

    let mut row = fixture.catalog.document["workspaces"][1].clone();
    row["color"] = serde_json::to_value(gitterm_core::settings::WorkspaceColor::Blue).unwrap();
    row["remote_session"] = serde_json::json!({
        "label": "Legacy SSH",
        "host_name": "Fixture",
        "ssh_target": "fixture",
        "identity_file": "/fixture/key",
        "session_name": "fixture",
        "remote_dir": "/fixture"
    });
    let edit = |row| {
        Mutation::CommitOwnerEdit(OwnerWorkspaceEdit {
            workspaces: vec![ChangedRow {
                workspace_uid: "row-1".into(),
                row,
            }],
            closed: vec![],
            order: None,
            active_workspace: None,
            repos: None,
            collapsed_repo_groups: None,
        })
    };
    let hide = fixture.mutation(edit(row.clone()));
    let hidden = fixture
        .client
        .mutate(authenticated("fixture-owner", hide))
        .await
        .unwrap()
        .into_inner();
    let Event::DeltaJson(bytes) = next_event(&mut watch).await else {
        panic!("expected removal");
    };
    let removed: Delta = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(removed.removed, ["row-1"]);

    row.as_object_mut().unwrap().remove("remote_session");
    let mut show = fixture.mutation(edit(row));
    show.revision = hidden.revision;
    fixture
        .client
        .mutate(authenticated("fixture-owner", show))
        .await
        .unwrap();
    let Event::DeltaJson(bytes) = next_event(&mut watch).await else {
        panic!("expected addition");
    };
    let shown: Delta = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(&shown.order.unwrap()[..3], ["row-0", "row-1", "row-2"]);
}
