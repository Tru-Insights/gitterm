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
        let program = root.path().join("opencode");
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
    fs::write(
        desktop.join("workspaces.json"),
        json!({"active_workspace": 0, "workspaces": [workspace(&checkout)]}).to_string(),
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
    let mut saved = start(&checkout);
    saved.resume = Some("fixture-acp-session".into());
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
