use super::*;
use serde_json::json;
use std::{fs, time::Duration};

const WORKSPACE: &str = "10000000-0000-4000-8000-000000000001";
const SESSION: &str = "10000000-0000-4000-8000-000000000002";

fn workspace(dir: &Path) -> WorkspaceConfig<String> {
    serde_json::from_value(json!({
        "name": "Fixture", "abbrev": "FX", "color": "blue", "dir": dir,
        "workspace_uid": WORKSPACE, "tabs": [], "guidelines_off": true,
    }))
    .unwrap()
}

fn start(dir: &Path) -> RemoteAcpChatStart {
    serde_json::from_value(json!({
        "workspace_uid": WORKSPACE, "session_uid": SESSION, "cwd": dir,
        "resume": null, "config": {"backend": "acp", "agent": "opencode", "model": ""},
    }))
    .unwrap()
}

#[tokio::test]
async fn closing_saved_acp_queues_its_snapshot_cleanup_once() {
    let root = tempfile::tempdir().unwrap();
    let chats = ClaudeChatRegistry::new(Default::default());
    let local = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
    let (send, mut close_jobs) = tokio::sync::mpsc::unbounded_channel();
    local.install_snapshot_maintenance(send);
    let mut start = start(root.path());
    start.resume = Some("fixture-conversation".into());
    let record = record_from_start(
        format!("acp-{SESSION}"),
        &workspace(root.path()),
        root.path().to_string_lossy().into_owned(),
        start,
        AcpAgent::OpenCode,
    );
    local
        .records
        .lock()
        .unwrap()
        .insert(record.chat_id.clone(), record);
    local.stop_acp(SESSION, true).unwrap();
    let job = close_jobs.try_recv().unwrap();
    assert_eq!(job.id, "fixture-conversation");
    assert_eq!(job.checkout, root.path());
    local.stop_acp(SESSION, true).unwrap();
    assert!(close_jobs.try_recv().is_err());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn acp_refuses_the_legacy_workspace_when_the_catalog_is_inactive() {
    let root = tempfile::tempdir().unwrap();
    let desktop = root.path().join("desktop");
    let agent = root.path().join("agent");
    fs::create_dir(&desktop).unwrap();
    fs::create_dir(&agent).unwrap();
    fs::write(
        desktop.join("workspaces.json"),
        json!({"active_workspace": 0, "workspaces": [workspace(&desktop)]}).to_string(),
    )
    .unwrap();
    let chats = ClaudeChatRegistry::new(Default::default());
    let local = LocalHost::new(&chats, &agent, "fixture".into()).unwrap();
    let writer =
        crate::agentd::workspace_catalog::CatalogWriter::start(agent.canonicalize().unwrap())
            .await
            .unwrap();
    local.install_workspace_catalog(writer);
    let error = local
        .open_durable_acp(desktop.clone(), start(&desktop), None, None)
        .map(drop)
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::Unavailable);
    assert_eq!(error.message(), "workspace catalog unavailable");
    assert!(local.records.lock().unwrap().is_empty());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn acp_attention_uses_its_catalog_workspace_registration() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("desktop");
    let agent = root.path().join("agent");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&agent).unwrap();
    let workspace = workspace(&source);
    fs::write(
        source.join("workspaces.json"),
        json!({"active_workspace": 0, "workspaces": [workspace]}).to_string(),
    )
    .unwrap();
    let chats = ClaudeChatRegistry::new(Default::default());
    let local = LocalHost::new(&chats, &agent, "fixture".into()).unwrap();
    local.install_catalog_fixture(&source, &agent);
    let attention = Arc::new(crate::agentd::attention_service::AttentionHub::default());
    attention.install_catalog(local.workspace_catalog().unwrap().clone());
    local.install_attention(attention.clone());
    let record = record_from_start(
        "fixture-acp".into(),
        &workspace,
        source.to_string_lossy().into_owned(),
        start(&source),
        AcpAgent::OpenCode,
    );
    local
        .records
        .lock()
        .unwrap()
        .insert(record.chat_id.clone(), record);
    let watcher = AcpWatcher {
        host: Arc::downgrade(&local),
        uid: SESSION.into(),
        activity: AtomicU8::new(ChatActivity::Idle as u8),
    };
    watcher.observe(
        "fixture-acp",
        &HarnessEvent::TurnStarted {
            session_id: None,
            model: None,
        },
    );
    let row = attention.test_session(SESSION).expect("ACP attention row");
    assert_eq!(row.workspace_uid, WORKSPACE);
    assert!(row.running);
}

#[test]
fn startup_clears_pre_identity_reap_flags_in_the_registry() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("acp-chats.json");
    let mut record = record_from_start(
        format!("acp-{SESSION}"),
        &workspace(root.path()),
        root.path().to_string_lossy().into_owned(),
        start(root.path()),
        AcpAgent::OpenCode,
    );
    record.acp.as_mut().unwrap().unreaped = true;
    // Produce the pre-fix format on disk, with the flag and no child or group.
    write_records_to(&path, std::iter::once(&record)).unwrap();
    let mut rows = read_records(&path).unwrap();
    recover_records(&path, &mut rows, &HashMap::new(), close_time()).unwrap();
    let rows = read_records(&path).unwrap();
    let registration = rows[0].acp.as_ref().unwrap();
    assert!(!registration.unreaped);
    assert!(!registration.unresolved);
    assert!(registration.child.is_none());
}

#[test]
fn startup_prunes_closed_acp_rows_by_age_and_preserves_recent_or_running_rows() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("acp-chats.json");
    let now = CLOSE_RETENTION_SECS * 2;
    let record = record_from_start(
        format!("acp-{SESSION}"),
        &workspace(root.path()),
        root.path().to_string_lossy().into_owned(),
        start(root.path()),
        AcpAgent::OpenCode,
    );
    let mut rows = Vec::new();
    let mut legacy_closes = HashMap::new();
    for (key, age) in [
        ("expired", Some(CLOSE_RETENTION_SECS + 1)),
        ("recent", Some(CLOSE_RETENTION_SECS)),
        ("open", None),
    ] {
        let mut row = record.clone();
        row.chat_id = key.into();
        row.start.session_uid = key.into();
        if let Some(age) = age {
            // Before this change the timestamp lived only in the close log.
            row.acp.as_mut().unwrap().closed = true;
            legacy_closes.insert(key.into(), now - age);
        }
        rows.push(row);
    }
    write_records_to(&path, rows.iter()).unwrap();
    recover_records(&path, &mut rows, &legacy_closes, now).unwrap();
    let rows = read_records(&path).unwrap();
    let ids: Vec<_> = rows.iter().map(|row| row.chat_id.as_str()).collect();
    assert_eq!(ids, ["recent", "open"]);
    assert_eq!(
        rows[0].acp.as_ref().unwrap().closed_at,
        Some(now - CLOSE_RETENTION_SECS)
    );
}

#[tokio::test]
async fn startup_continues_when_acp_replay_storage_cannot_be_swept() {
    let root = tempfile::tempdir().unwrap();
    let replay = root.path().join("acp-replay");
    fs::write(&replay, "unavailable directory").unwrap();
    let chats = ClaudeChatRegistry::with_parts(
        Default::default(),
        Arc::new(|_| panic!("startup must not spawn a chat")),
        Arc::new(std::time::SystemTime::now),
    );
    let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
    assert!(host.acp_replay.is_none());
    assert_eq!(
        fs::read_to_string(&replay).unwrap(),
        "unavailable directory"
    );

    fs::remove_file(&replay).unwrap();
    fs::create_dir(&replay).unwrap();
    let name = format!("gitterm-v6-acp-replay-{}", uuid::Uuid::new_v4());
    fs::write(replay.join(&name), "stale journal").unwrap();
    fs::write(root.path().join(&name), "outside the replay directory").unwrap();
    let host = LocalHost::new(&chats, root.path(), "fixture".into()).unwrap();
    assert_eq!(host.acp_replay.as_deref(), Some(replay.as_path()));
    assert!(!replay.join(&name).exists());
    assert!(root.path().join(name).exists());
}

#[cfg(unix)]
#[tokio::test]
async fn delegation_result_restores_an_idle_reaped_acp_provider_once() {
    use crate::agentd::task_host::{AgentDeliverySink, WorkerResultSink};
    use gitterm_core::task_host::exec::{DeliveryRequest, DeliverySink, DeliveryStatus};
    use std::os::unix::fs::PermissionsExt;

    const CHILD_ROOT: &str = "GITTERM_TEST_ACP_DELIVERY_ROOT";
    let Some(root) = std::env::var_os(CHILD_ROOT).map(PathBuf::from) else {
        let root = tempfile::tempdir().unwrap();
        let program = root.path().join("codex-acp");
        fs::write(
            &program,
            include_str!("../../../../tests/fixtures/acp/hosted_provider.py"),
        )
        .unwrap();
        fs::set_permissions(program, fs::Permissions::from_mode(0o700)).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "agentd::local_host::acp::tests::delegation_result_restores_an_idle_reaped_acp_provider_once", "--nocapture"])
            .env_clear()
            .env("HOME", root.path())
            .env("TMPDIR", root.path())
            .env("PATH", format!("{}:/usr/bin:/bin", root.path().display()))
            .env("GITTERM_V6_CONFIG_DIR", root.path().join("desktop"))
            .env("GITTERM_V6_AGENT_CONFIG_DIR", root.path().join("store"))
            .env(CHILD_ROOT, root.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    };

    let desktop = root.join("desktop");
    let store = root.join("store");
    let checkout = root.join("checkout");
    for path in [&desktop, &store, &checkout] {
        fs::create_dir(path).unwrap();
    }
    let mut saved = start(&checkout);
    saved.config = AgentBackendConfig::Acp {
        agent: AcpAgent::Codex,
        model: String::new(),
        mode: None,
        effort: None,
    };
    saved.resume = Some("fixture-acp-session".into());
    #[cfg(target_os = "macos")]
    let origin_only = {
        let path = root.join("origin-only");
        fs::create_dir(&path).unwrap();
        let nested = checkout.join("private");
        fs::create_dir(&nested).unwrap();
        for path in [&checkout, &path, &nested] {
            let repo = git2::Repository::init(path).unwrap();
            let tree = repo
                .find_tree(repo.index().unwrap().write_tree().unwrap())
                .unwrap();
            let signature = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
            repo.commit(
                Some("HEAD"),
                &signature,
                &signature,
                "Synthetic fixture",
                &tree,
                &[],
            )
            .unwrap();
        }
        path
    };
    #[cfg(target_os = "macos")]
    const DESTINATION: &str = "10000000-0000-4000-8000-000000000003";
    #[cfg(target_os = "macos")]
    const TAB: &str = "10000000-0000-4000-8000-000000000004";
    #[cfg(target_os = "macos")]
    const LATER: &str = "10000000-0000-4000-8000-000000000005";
    #[cfg(target_os = "macos")]
    const FORBIDDEN: &str = "10000000-0000-4000-8000-000000000006";
    #[cfg(target_os = "macos")]
    let rows = {
        let mut origin = serde_json::to_value(workspace(&checkout)).unwrap();
        let mut destination = origin.clone();
        destination["workspace_uid"] = json!(DESTINATION);
        destination["name"] = json!("Destination");
        destination["home"] = json!(root.join("destination-home"));
        origin["repos"] = json!([origin_only]);
        origin["chats"] = json!(["fixture-acp-session"]);
        origin["tabs"] = json!([{
            "catalog_tab_id": TAB, "dir": checkout, "repo_dir": checkout,
            "tab_kind": "agent", "agent_config": saved.config,
            "session_uid": SESSION, "chat_session_id": "fixture-acp-session",
            "agent_chat_session_id": format!("acp-{SESSION}"),
            "acp_owner_workspace_uid": WORKSPACE,
        }]);
        let mut later = destination.clone();
        later["workspace_uid"] = json!(LATER);
        later["name"] = json!("Later Destination");
        later["home"] = json!(root.join("later-home"));
        let mut forbidden = destination.clone();
        forbidden["workspace_uid"] = json!(FORBIDDEN);
        forbidden["name"] = json!("Forbidden");
        forbidden["dir"] = json!(origin_only);
        json!([origin, destination, later, forbidden])
    };
    #[cfg(not(target_os = "macos"))]
    let rows = json!([workspace(&checkout)]);
    fs::write(
        desktop.join("workspaces.json"),
        json!({"active_workspace": 0, "workspaces": rows}).to_string(),
    )
    .unwrap();
    let chats = ClaudeChatRegistry::with_parts(
        gitterm_core::remote::phone::claude_chats::ChatLimits {
            idle_timeout: Duration::ZERO,
            ..Default::default()
        },
        Arc::new(|_| panic!("unexpected Claude launch")),
        Arc::new(std::time::SystemTime::now),
    );
    let mut host = LocalHost::new_with_workspace_root(
        &chats,
        &store,
        "fixture".into(),
        Some(desktop.clone()),
        true,
    )
    .unwrap();
    #[cfg(target_os = "macos")]
    host.install_catalog_fixture(&desktop, &store);
    Arc::get_mut(&mut host).unwrap().acp_test_probe = Some(|root| {
        if root.join("probe-error").exists() {
            return Err("unrecognized process inventory row".into());
        }
        let pass_once = root.join("probe-pass-once");
        if pass_once.exists() {
            fs::rename(pass_once, root.join("probe-error")).unwrap();
        }
        Ok(!root.join("iced-running").exists())
    });
    #[cfg(target_os = "macos")]
    {
        // The requested pin belongs to the tab reserved before the fixture
        // catalog was replaced. A matching caller UID is insufficient.
        let mut replaced = saved.clone();
        replaced.catalog_tab_id = Some("10000000-0000-4000-8000-000000000099".into());
        let error = host
            .open_durable_acp(desktop.clone(), replaced, None, None)
            .map(drop)
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::PermissionDenied);
        assert!(error.message().contains("reservation changed"));
        assert!(host.records.lock().unwrap().is_empty());
        assert!(!checkout.join("launches").exists());
        saved.catalog_tab_id = Some(TAB.into());
    }
    let error = desktop.join("probe-error");
    fs::write(&error, "").unwrap();
    let opened = host
        .open_durable_acp(desktop.clone(), saved.clone(), Some(0), None)
        .unwrap();
    assert!(matches!(
        opened,
        OpenAcp::History {
            reason: ICED_CHECK_FAILED_NOTE,
            ..
        }
    ));
    assert!(host.records.lock().unwrap().is_empty());
    assert!(!checkout.join("launches").exists());
    fs::remove_file(&error).unwrap();
    #[cfg(target_os = "macos")]
    fs::write(checkout.join("record-system-prompt"), "").unwrap();

    let OpenAcp::Live(mut attachment) = host
        .open_durable_acp(desktop.clone(), saved.clone(), Some(0), None)
        .unwrap()
    else {
        panic!("legacy ACP chat should open live");
    };
    let id = attachment.chat.chat_id().to_owned();
    let mut claude = host.records.lock().unwrap()[&id].start.clone();
    claude.workspace_uid = Some(WORKSPACE.into());
    let Err(error) = host.open_durable(claude, None, None, false, &desktop, true) else {
        panic!("Claude opened an ACP-owned session UID");
    };
    assert_eq!(error.code(), tonic::Code::AlreadyExists);

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event = attachment.live.recv().await.unwrap();
            if matches!(
                serde_json::from_str(&event.json),
                Ok(HarnessEvent::Ready { .. })
            ) {
                break;
            }
        }
    })
    .await
    .unwrap();
    #[cfg(target_os = "macos")]
    let task_owner;
    #[cfg(target_os = "macos")]
    let (blocked_executor, queued_replacement, replaced_generation);
    #[cfg(target_os = "macos")]
    {
        use gitterm_core::{
            remote::catalog::{ChangedRow, Mutation, OwnerWorkspaceEdit, SetOpen},
            task_host::exec::CallerFacts,
            workspace_config::{ChatWorkspaceEdit, WorkspaceTarget, WorkspacesFile},
        };

        let writer = host.workspace_catalog().unwrap();
        let snapshot = writer.snapshot().unwrap();
        let mut find_document: WorkspacesFile =
            serde_json::from_value(serde_json::Value::Object(snapshot.document.clone())).unwrap();
        let target = WorkspaceTarget::of(&find_document.workspaces[1]);
        find_document
            .chat_workspace(ChatWorkspaceEdit::Add {
                target,
                root: "fixture-acp-session".into(),
                chat: "fixture-acp-session".into(),
            })
            .unwrap();
        for operation in [
            Mutation::CommitOwnerEdit(OwnerWorkspaceEdit {
                workspaces: find_document.workspaces[..2]
                    .iter()
                    .map(|row| ChangedRow {
                        workspace_uid: row.workspace_uid.clone().unwrap(),
                        row: serde_json::to_value(row).unwrap(),
                    })
                    .collect(),
                work_park_claim: None,
                claims_new_chats: None,
                opened_folder: None,
                closed: vec![],
                order: None,
                active_workspace: Some(find_document.active_workspace),
                repos: None,
                collapsed_repo_groups: None,
            }),
            Mutation::SetOpen(SetOpen {
                workspace_uid: WORKSPACE.into(),
                active: false,
            }),
        ] {
            let published = writer.snapshot().unwrap();
            writer
                .mutate(
                    Some(published.catalog_id.clone()),
                    "fixture".into(),
                    uuid::Uuid::new_v4().to_string(),
                    published.revision,
                    operation,
                )
                .await
                .unwrap();
        }
        let after = writer.snapshot().unwrap();
        assert!(after.workspace_row(WORKSPACE).unwrap()["chats"]
            .as_array()
            .is_none_or(Vec::is_empty));
        let target = after.workspace_row(DESTINATION).unwrap();
        assert_eq!(target["chats"], json!(["fixture-acp-session"]));
        assert_eq!(target["tabs"][0]["catalog_tab_id"], TAB);
        let caller = crate::agentd::task_host::AgentCallerFacts::new(Arc::downgrade(&host))
            .caller(SESSION)
            .expect("the live ACP chat should use the committed destination after A is Done");
        assert_eq!(caller.tab.workspace, "Destination");
        catalog::CATALOG_PASSES.with(|passes| passes.set(0));
        let watcher = AcpWatcher {
            host: Arc::downgrade(&host),
            uid: SESSION.into(),
            activity: AtomicU8::new(ChatActivity::Idle as u8),
        };
        let event = HarnessEvent::TextDelta("synthetic delta".into());
        for _ in 0..10_000 {
            watcher.observe(&id, &event);
        }
        assert_eq!(catalog::CATALOG_PASSES.with(|passes| passes.get()), 0);
        let callers = crate::agentd::task_host::AgentCallerFacts::new(Arc::downgrade(&host));
        assert_eq!(callers.open_chat_callers().len(), 1);
        assert_eq!(catalog::CATALOG_PASSES.with(|passes| passes.get()), 1);
        let (tx, mut replay) = mpsc::unbounded_channel();
        let link = host.register(TaskHostHello::default(), tx).unwrap();
        host.snapshot();
        let registration = std::iter::from_fn(|| replay.try_recv().ok())
            .find_map(|event| match event.unwrap().message {
                Some(task_host_event::Message::ChatRegistered(registration)) => Some(registration),
                _ => None,
            })
            .unwrap();
        let binding = registration.acp_binding.unwrap();
        assert_eq!(binding.origin_workspace_uid, WORKSPACE);
        assert_eq!(binding.agent, "codex");
        assert_eq!(
            binding.checkout_binding,
            Some(
                crate::agentd::protocol::v6::acp_chat_binding::CheckoutBinding::CatalogTabId(
                    TAB.into()
                )
            )
        );
        assert_eq!(registration.workspace, "Destination");
        assert_eq!(registration.agent_chat_id, id);
        assert_eq!(
            registration.claude_session_id.as_deref(),
            Some("fixture-acp-session")
        );
        host.ready().unwrap();
        assert!(!host.app.state.lock().unwrap().accepted.contains(SESSION));
        host.ack(SESSION).unwrap();
        assert!(host.app.state.lock().unwrap().accepted.contains(SESSION));
        drop(link);
        assert_eq!(
            host.open_durable_acp(desktop.clone(), saved.clone(), None, None)
                .map(drop)
                .unwrap_err()
                .code(),
            tonic::Code::PermissionDenied
        );
        let rollouts = root.join(".codex/sessions/2026/01/01");
        fs::create_dir_all(&rollouts).unwrap();
        let metadata = json!({"type":"session_meta","payload":{"id":"fixture-acp-session",
            "cwd": checkout, "originator":"codex_cli_rs","source":"cli"}});
        let user = json!({"type":"response_item","payload":{"type":"message","role":"user",
            "content":[{"type":"input_text","text":"Synthetic Codex question"}]}});
        fs::write(
            rollouts.join("rollout-fixture.jsonl"),
            format!("{metadata}\n{user}\n"),
        )
        .unwrap();
        task_owner = crate::agentd::task_host::AgentTaskHost::start_find_fixture(
            &desktop,
            &store,
            root.clone(),
            &host,
        )
        .unwrap();
        task_owner
            .wait_for_fixture_chat("codex:fixture-acp-session")
            .await;
        let proxy_session = assert_proxy_tools_use_destination(
            &host,
            &task_owner,
            &checkout,
            &origin_only,
            DESTINATION,
        )
        .await;
        let direct = task_owner
            .control(
                Some(SESSION.into()),
                gitterm_core::task_mcp::TaskControlOperation::PlanLimits,
            )
            .await;
        assert!(
            direct
                .as_ref()
                .is_err_and(|error| error.contains("authorization changed")),
            "ACP control without ingress admission returned {direct:?}"
        );
        let hold = task_owner.hold_fixture_executor().await;
        let queued = queued_proxy_tool(host.clone(), proxy_session.clone(), "plan_limits");
        task_owner.wait_for_fixture_task_request().await;
        for (target, expect_success) in [(FORBIDDEN, false), (LATER, true)] {
            let snapshot = writer.snapshot().unwrap();
            let result = writer
                .mutate(
                    Some(snapshot.catalog_id.clone()),
                    "fixture".into(),
                    uuid::Uuid::new_v4().to_string(),
                    snapshot.revision,
                    Mutation::MoveTab {
                        workspace_uid: DESTINATION.into(),
                        destination_uid: target.into(),
                        catalog_tab_id: TAB.into(),
                        before_tab_id: None,
                    },
                )
                .await;
            assert_eq!(result.is_ok(), expect_success, "{result:?}");
            if !expect_success {
                assert_eq!(writer.snapshot().unwrap().revision, snapshot.revision);
                assert_eq!(
                    callers.caller(SESSION).unwrap().tab.workspace,
                    "Destination"
                );
            }
        }
        drop(hold);
        assert_queued_proxy_tool_denied(queued).await;
        assert_eq!(
            callers.caller(SESSION).unwrap().tab.workspace,
            "Later Destination"
        );
        let OpenAcp::Live(attached) = host.attach_acp(desktop.clone(), &id, None, None).unwrap()
        else {
            panic!("attach should independently resolve the later destination")
        };
        assert_eq!(
            attached.opened.runtime_generation,
            attachment.opened.runtime_generation
        );
        {
            let records = host.records.lock().unwrap();
            let acp = records[&id].acp.as_ref().unwrap();
            assert_eq!(acp.workspace_uid, WORKSPACE);
            assert_eq!(acp.catalog_tab_id.as_deref(), Some(TAB));
        }
        saved.workspace_uid = LATER.into();
        replaced_generation = attached.opened.runtime_generation.clone().unwrap();
        blocked_executor = task_owner.hold_fixture_executor().await;
        queued_replacement = queued_proxy_tool(host.clone(), proxy_session, "merge_plan_get");
        task_owner.wait_for_fixture_task_request().await;
    }
    drop(attachment);
    assert_eq!(chats.reap_idle(), std::slice::from_ref(&id));
    tokio::time::timeout(Duration::from_secs(10), async {
        while chats.get(&id).is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let sink = WorkerResultSink(AgentDeliverySink(Arc::downgrade(&host)));
    assert!(!sink.chat_state(SESSION).unwrap().unwrap().busy);
    let request = DeliveryRequest {
        id: uuid::Uuid::new_v4().to_string(),
        session_uid: SESSION.into(),
        prompt: "delegation result once".into(),
    };
    let iced = desktop.join("iced-running");
    fs::write(&iced, "").unwrap();
    let opened = host
        .open_durable_acp(desktop.clone(), saved.clone(), Some(0), None)
        .unwrap();
    assert!(matches!(
        opened,
        OpenAcp::History {
            reason: ICED_RUNNING_NOTE,
            ..
        }
    ));
    let blocked = DeliveryRequest {
        id: uuid::Uuid::new_v4().to_string(),
        ..request.clone()
    };
    assert_eq!(
        sink.deliver(blocked.clone()).await.unwrap(),
        DeliveryStatus::Held
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(status) = sink.receipt(&blocked.id).unwrap() {
                assert_eq!(
                    status,
                    DeliveryStatus::Failed {
                        detail: ICED_RUNNING_NOTE.into()
                    }
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        fs::read_to_string(checkout.join("launches"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    fs::remove_file(iced).unwrap();

    assert_eq!(
        sink.deliver(request.clone()).await.unwrap(),
        DeliveryStatus::Held
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(status) = sink.receipt(&request.id).unwrap() {
                assert_eq!(status, DeliveryStatus::Delivered);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        sink.deliver(request).await.unwrap(),
        DeliveryStatus::Delivered
    );
    #[cfg(target_os = "macos")]
    {
        assert_ne!(
            host.live_acp_caller(SESSION).unwrap().unwrap().1,
            replaced_generation
        );
        let prompts = fs::read_to_string(checkout.join("system-prompts")).unwrap();
        let prompts: Vec<String> = prompts
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(prompts.len(), 2);
        let line = |home: &Path, label| {
            format!(
                "- {label}: `{}/docs/chats/{SESSION}.md` (not written yet)",
                home.display()
            )
        };
        assert!(prompts[0].contains(&line(&checkout, "This chat's notes")));
        assert!(prompts[1].contains(&line(&root.join("later-home"), "This chat's notes")));
        assert!(prompts[1].contains(&line(
            &root.join("destination-home"),
            "Previous notes for this chat"
        )));
        assert!(!root.join("destination-home/docs").exists());
        assert!(!root.join("later-home/docs").exists());
        drop(blocked_executor);
        assert_queued_proxy_tool_denied(queued_replacement).await;
        task_owner.shutdown().await.unwrap();
    }

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if chats.reap_idle() == std::slice::from_ref(&id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        while chats.get(&id).is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    // Iced can start after admission while the lazy launch is being prepared.
    fs::write(desktop.join("probe-pass-once"), "").unwrap();
    let OpenAcp::Live(mut attachment) = host
        .open_durable_acp(desktop, saved, Some(0), None)
        .unwrap()
    else {
        panic!("the admission probe should succeed");
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut saw_read_only = false;
        loop {
            let event = attachment.live.recv().await.unwrap();
            match serde_json::from_str(&event.json).unwrap() {
                HarnessEvent::ReadOnly { reason } => {
                    assert_eq!(reason, ICED_CHECK_FAILED_NOTE);
                    saw_read_only = true;
                }
                HarnessEvent::ProcessExited { .. } => break,
                HarnessEvent::Ready { .. } => panic!("provider launched after late probe error"),
                _ => {}
            }
        }
        assert!(saw_read_only);
    })
    .await
    .unwrap();
    assert_eq!(
        fs::read_to_string(checkout.join("launches"))
            .unwrap()
            .lines()
            .count(),
        2
    );

    let methods = fs::read_to_string(checkout.join("methods")).unwrap();
    assert_eq!(
        methods
            .lines()
            .filter(|method| *method == "session/load")
            .count(),
        2
    );
    assert_eq!(
        methods
            .lines()
            .filter(|method| *method == "session/prompt")
            .count(),
        1
    );
}

#[cfg(target_os = "macos")]
async fn post_task_proxy(
    host: &LocalHost,
    body: serde_json::Value,
    session: Option<&str>,
) -> (Option<String>, serde_json::Value) {
    let mut request = hyper::Request::post(format!(
        "{}/tasks/mcp?caller={SESSION}",
        host.proxy.endpoint
    ))
    .header("authorization", format!("Bearer {}", host.proxy.token))
    .header("content-type", "application/json")
    .header("accept", "application/json, text/event-stream")
    .header(
        gitterm_core::task_mcp::TASK_PROXY_ADMISSION_HEADER,
        "client-authored",
    );
    if let Some(session) = session {
        request = request.header("mcp-session-id", session);
    }
    let response = hyper::Client::new()
        .request(request.body(hyper::Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let session = response
        .headers()
        .get("mcp-session-id")
        .map(|value| value.to_str().unwrap().to_owned());
    let body = hyper::body::to_bytes(response).await.unwrap();
    let body = std::str::from_utf8(&body).unwrap();
    assert!(status.is_success(), "{status} {body}");
    let data = body
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("data:"))
        .unwrap_or(body)
        .trim();
    (
        session,
        if data.is_empty() {
            json!(null)
        } else {
            serde_json::from_str(data).unwrap()
        },
    )
}
#[cfg(target_os = "macos")]
fn queued_proxy_tool(
    host: Arc<LocalHost>,
    session: String,
    name: &'static str,
) -> tokio::task::JoinHandle<serde_json::Value> {
    tokio::spawn(async move {
        let (_, result) = post_task_proxy(
            &host,
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":name,"arguments":{}}}),
            Some(&session),
        ).await;
        result
    })
}

#[cfg(target_os = "macos")]
async fn assert_queued_proxy_tool_denied(queued: tokio::task::JoinHandle<serde_json::Value>) {
    let result = queued.await.unwrap();
    assert!(result["result"]["isError"] == true, "{result}");
    assert!(
        result
            .to_string()
            .contains("authorization changed while the request was queued"),
        "{result}"
    );
}

#[cfg(target_os = "macos")]
async fn assert_proxy_tools_use_destination(
    host: &LocalHost,
    owner: &crate::agentd::task_host::AgentTaskHost,
    allowed: &Path,
    denied: &Path,
    destination: &str,
) -> String {
    let (session, _) = post_task_proxy(host, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}
    }}), None).await;
    let session = session.expect("task MCP session id");
    let session_header = Some(session.as_str());
    post_task_proxy(
        host,
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        session_header,
    )
    .await;
    let tool = |id, name: &str, arguments| json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":arguments}});
    let (_, limits) =
        post_task_proxy(host, tool(2, "plan_limits", json!({})), session_header).await;
    assert!(
        limits.get("result").is_some() && limits["result"]["isError"] != true,
        "{limits}"
    );
    let (_, listed) = post_task_proxy(host, tool(7, "chat_list", json!({})), session_header).await;
    assert_eq!(
        listed["result"]["structuredContent"]["chats"][0]["source"]["chat_id"],
        "codex:fixture-acp-session",
        "{listed}"
    );
    let (_, read) = post_task_proxy(
        host,
        tool(8, "chat_read", json!({"id":"codex:fixture-acp-session"})),
        session_header,
    )
    .await;
    assert_eq!(
        read["result"]["structuredContent"]["page"]["messages"][0]["text"],
        "Synthetic Codex question",
        "{read}"
    );
    let create = |path: &Path| json!({"title":"fixture","objective":"Synthetic task","workspace_name":"Fixture","repository_path":path});
    let (_, refused) =
        post_task_proxy(host, tool(3, "task_create", create(denied)), session_header).await;
    assert!(
        refused.get("error").is_some() || refused["result"]["isError"] == true,
        "{refused}"
    );
    let count = || {
        gitterm_core::tasks::TaskStore::load_read_only(owner.task_store_path())
            .unwrap()
            .tasks()
            .len()
    };
    assert_eq!(count(), 0, "denied repository persisted a task");
    let (_, nested) = post_task_proxy(
        host,
        tool(4, "task_create", create(&allowed.join("private"))),
        session_header,
    )
    .await;
    assert!(
        nested.get("error").is_some() || nested["result"]["isError"] == true,
        "unlisted nested Git repository was accepted: {nested}"
    );
    assert_eq!(count(), 0);
    let (_, created) = post_task_proxy(
        host,
        tool(5, "task_create", create(allowed)),
        session_header,
    )
    .await;
    assert!(
        created.get("result").is_some() && created["result"]["isError"] != true,
        "{created}"
    );
    let saved = gitterm_core::tasks::TaskStore::load_read_only(owner.task_store_path()).unwrap();
    assert_eq!(saved.tasks().len(), 1);
    assert_eq!(saved.tasks()[0].workspace_uid.as_deref(), Some(destination));
    session
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn acp_catalog_checks_legacy_origin_aliases_and_conflicts_before_grants() {
    use crate::agentd::workspace_catalog::Snapshot;
    use gitterm_core::workspace_config::WorkspacesFile;

    let root = tempfile::tempdir().unwrap();
    let desktop = root.path().join("desktop");
    let agent = root.path().join("agent");
    let checkout = root.path().join("checkout");
    let unrelated = root.path().join("unrelated");
    for dir in [&desktop, &agent, &checkout, &unrelated] {
        fs::create_dir(dir).unwrap();
    }
    let checkout = checkout.canonicalize().unwrap();
    let alias = desktop.join("alias");
    std::os::unix::fs::symlink(&checkout, &alias).unwrap();
    let home = unrelated.join("elsewhere");
    fs::create_dir(&home).unwrap();
    let origin = workspace(&unrelated);
    let mut destination = serde_json::to_value(&origin).unwrap();
    let destination_id = "10000000-0000-4000-8000-000000000003";
    let tab_id = "10000000-0000-4000-8000-000000000004";
    let mut start = start(&checkout);
    start.config = AgentBackendConfig::Acp {
        agent: AcpAgent::Codex,
        model: "fixture".into(),
        mode: None,
        effort: None,
    };
    start.resume = Some("fixture-moved".into());
    let id = format!("acp-{SESSION}");
    destination["workspace_uid"] = json!(destination_id);
    destination["dir"] = json!(home);
    destination["repos"] = json!([alias]);
    destination["guidelines_off"] = json!(false);
    destination["tabs"] = json!([{
        "catalog_tab_id": tab_id, "dir": alias, "repo_dir": checkout, "tab_kind": "agent",
        "agent_config": start.config, "session_uid": SESSION, "chat_session_id": start.resume,
        "agent_chat_session_id": id, "acp_owner_workspace_uid": WORKSPACE,
    }]);
    fs::write(
        desktop.join("workspaces.json"),
        json!({"workspaces":[origin, destination], "active_workspace":0}).to_string(),
    )
    .unwrap();
    let chats = ClaudeChatRegistry::new(Default::default());
    let host = LocalHost::new(&chats, &agent, "fixture".into()).unwrap();
    host.install_catalog_fixture(&desktop, &agent);
    let snapshot = host.acp_catalog_snapshot().unwrap();
    let mut record = record_from_start(
        id,
        &origin,
        checkout.to_str().unwrap().into(),
        start,
        AcpAgent::Codex,
    );
    record.confirmed = true;
    record.acp.as_mut().unwrap().catalog_no_tab = false;
    let index = catalog::Catalog::new(&snapshot).unwrap();
    let owner = index.owner(&record).unwrap();
    assert_eq!(
        owner.workspace.workspace_uid.as_deref(),
        Some(destination_id)
    );
    assert!(
        !owner.workspace.guidelines_off,
        "same-name origin supplied launch settings"
    );
    owner.validate_cwd(&record.start.cwd).unwrap();
    assert_eq!(owner.binding(), Some(tab_id));

    let modified = |edit: fn(&mut serde_json::Value)| -> Snapshot {
        let mut copy = (*snapshot).clone();
        edit(copy.document.get_mut("workspaces").unwrap());
        copy.index_workspace_rows();
        let typed: WorkspacesFile<String> =
            serde_json::from_value(serde_json::Value::Object(copy.document.clone())).unwrap();
        copy.phone_rows = Ok(typed.workspaces.into());
        copy
    };
    for edit in [
        (|rows: &mut serde_json::Value| {
            rows[0]["tabs"] = rows[1]["tabs"].clone();
            rows[0]["active"] = json!(false);
        }) as fn(&mut serde_json::Value),
        |rows| {
            let mut duplicate = rows[1]["tabs"][0].clone();
            duplicate["catalog_tab_id"] = json!(uuid::Uuid::new_v4().to_string());
            duplicate["session_uid"] = json!(uuid::Uuid::new_v4().to_string());
            duplicate["agent_chat_session_id"] = json!("acp-unrelated");
            rows[0]["tabs"] = json!([duplicate]);
        },
        |rows| rows[0]["workspace_uid"] = rows[1]["workspace_uid"].clone(),
        |rows| rows[1]["tabs"][0]["acp_owner_workspace_uid"] = json!("wrong-origin"),
        |rows| rows[1]["tabs"][0]["agent_chat_session_id"] = json!("wrong-handle"),
        |rows| rows[1]["tabs"][0]["agent_config"]["agent"] = json!("opencode"),
    ] {
        let invalid = modified(edit);
        assert!(catalog::Catalog::new(&invalid)
            .unwrap()
            .owner(&record)
            .is_err());
    }
    record.acp.as_mut().unwrap().catalog_no_tab = true;
    assert!(
        index.owner(&record).is_err(),
        "explicit no-tab registrations must bind at their origin first"
    );
    let without_origin = modified(|rows| {
        rows[1]["tabs"][0]
            .as_object_mut()
            .unwrap()
            .remove("acp_owner_workspace_uid");
    });
    let historical = catalog::Catalog::new(&without_origin).unwrap();
    record.acp.as_mut().unwrap().catalog_no_tab = false;
    assert_eq!(
        historical
            .owner(&record)
            .unwrap()
            .workspace
            .workspace_uid
            .as_deref(),
        Some(destination_id)
    );
    record.acp.as_mut().unwrap().catalog_no_tab = true;
    let at_origin = modified(|rows| {
        rows[0]["tabs"] = std::mem::replace(&mut rows[1]["tabs"], json!([]));
        rows[0]["repos"] = rows[1]["repos"].clone();
    });
    let origin_index = catalog::Catalog::new(&at_origin).unwrap();
    assert_eq!(origin_index.owner(&record).unwrap().binding(), Some(tab_id));
    record.acp.as_mut().unwrap().catalog_no_tab = false;
    record.acp.as_mut().unwrap().catalog_tab_id = Some(tab_id.into());
    let missing = modified(|rows| rows[1]["tabs"] = json!([]));
    assert!(catalog::Catalog::new(&missing)
        .unwrap()
        .owner(&record)
        .is_err());
    fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(&unrelated, &alias).unwrap();
    assert!(owner.validate_cwd(&record.start.cwd).is_err());
}
