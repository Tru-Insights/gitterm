//! Explicit real-state probe. Never runs as part of the normal test suite.
use super::*;
use crate::local_agent::{Hello, LinkError, LocalAgentLink, TransportLink, WorkerEvents};
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
struct ProbeLink {
    connections: AtomicUsize,
}
impl LocalAgentLink for ProbeLink {
    fn handshake(&self) -> Result<gitterm_core::remote::client::RemoteAgentHandshake, String> {
        TransportLink.handshake()
    }
    fn connect(&self, hello: Hello) -> Result<crate::local_agent::Connection, String> {
        self.connect_mirror(hello).map_err(|e| e.to_string())
    }
    fn connect_mirror(&self, hello: Hello) -> Result<crate::local_agent::Connection, LinkError> {
        let attempt = self.connections.fetch_add(1, Ordering::Relaxed) + 1;
        let start = std::time::Instant::now();
        let mut connection = TransportLink.connect_mirror(hello)?;
        let (send, receiver) = tokio::sync::mpsc::unbounded_channel();
        std::thread::spawn(move || {
            let mut count = 0;
            let mut bytes = 0;
            loop {
                match connection.events.try_recv() {
                    Ok(event) => {
                        count += 1;
                        bytes += format!("{event:?}").len();
                        if matches!(event, crate::local_agent::Event::ReplayDone { .. }) {
                            eprintln!(
                                "PROBE replay attempt={attempt} events={count} debug_bytes={bytes} elapsed_ms={}",
                                start.elapsed().as_millis()
                            );
                        }
                        if send.send(event).is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                        eprintln!(
                            "PROBE closed attempt={attempt} events={count} elapsed_ms={}",
                            start.elapsed().as_millis()
                        );
                        break;
                    }
                    Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                        std::thread::sleep(Duration::from_millis(2))
                    }
                }
            }
        });
        Ok(crate::local_agent::Connection {
            events: receiver,
            ..connection
        })
    }
    fn watch_tasks(&self) -> Result<WorkerEvents, String> {
        TransportLink.watch_tasks()
    }
    fn host_action(
        &self,
        action: gitterm_core::remote::client::HostAction,
    ) -> Result<serde_json::Value, String> {
        TransportLink.host_action(action)
    }
}

#[gpui::test]
#[ignore = "requires an explicitly supplied scratch HOME and a scratch agent"]
fn real_link_scale(cx: &mut gpui::TestAppContext) {
    let scratch = PathBuf::from(std::env::var_os("GITTERM_LINK_PROBE_HOME").expect("scratch HOME"));
    assert_eq!(scratch.parent(), Some(Path::new("/private/tmp")));
    assert!(
        scratch
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("tru150-link-")
    );
    assert_eq!(dirs::home_dir().unwrap(), scratch);
    let root = scratch.join(".config/gitterm-v6");
    assert_eq!(
        gitterm_core::config_paths::desktop_config_dir().unwrap(),
        root
    );
    cx.background_executor.allow_parking();
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let preview_dir = tempfile::tempdir().unwrap();
    let roots = Arc::new(
        Preview::validate(
            &preview_dir.path().join("preview"),
            gitterm_core::preview::ProtectedRoots::new(&scratch, [root.clone()]).unwrap(),
        )
        .unwrap(),
    );
    let (sender, input) = gitterm_core::task_commands::runtime::command_channel();
    cx.update(gpui_component::init);
    let workspace_owner = cx.new(|cx| {
        crate::WorkspaceOwner::new(
            crate::workspace_status::WorkspaceStatus::default(),
            None,
            cx,
        )
    });
    let catalog: gitterm_core::workspace_config::WorkspacesFile =
        serde_json::from_slice(&std::fs::read(root.join("workspaces.json")).unwrap()).unwrap();
    cx.update(|cx| {
        cx.set_global(crate::work_sidebar::IcedWorkSource {
            config: root.clone(),
            workspaces: catalog.workspaces.clone().into(),
            repos: vec![].into(),
            owner: workspace_owner.downgrade(),
        })
    });
    let mut panes = 0;
    for (index, workspace) in catalog.workspaces.iter().enumerate() {
        for tab in &workspace.tabs {
            if tab.tab_kind.as_deref() != Some("agent") {
                continue;
            }
            let Some(id) = &tab.chat_session_id else {
                continue;
            };
            let saved = crate::chat::SavedChat {
                uid: tab.session_uid.clone().unwrap_or_default(),
                cwd: PathBuf::from(&tab.dir),
                provider: roots.provider(),
                session_id: Some(id.clone()),
                records: vec![],
            };
            // TestPlatform creates only an in-memory window, never a native window.
            let (pane, _) = cx.add_window_view(|window, cx| {
                crate::chat::ChatPane::history(
                    crate::chat::RuntimeShutdown::new(),
                    saved,
                    window,
                    cx,
                )
            });
            pane.update(cx, |pane, cx| {
                if let Some(uid) = &tab.session_uid {
                    pane.probe_restore_uid(uid.clone());
                }
                pane.bind_tab_context(
                    crate::WorkspaceId::fixture(index as u64 + 1),
                    crate::data::SessionId::fixture(panes + 1),
                    cx,
                );
            });
            let uid = pane.read_with(cx, |pane, _| pane.target().session_uid);
            workspace_owner.update(cx, |owner, _| {
                owner.chats.insert(uid, pane);
            });
            panes += 1;
        }
    }
    eprintln!("PROBE panes={panes}");
    let config = HostConfig {
        roots,
        iced_config: root.clone(),
        ingress: Ingress::Channel(sender, input),
    };
    let lock = Arc::new(HostLock::acquire(&root).unwrap());
    let services = Arc::new(
        ServiceContext::production(&root, "scale-probe")
            .unwrap()
            .for_gpui_live(),
    );
    let link = Arc::new(ProbeLink::default());
    let start = std::time::Instant::now();
    let owner = cx
        .update(|cx| {
            TaskHostOwner::start_agent_tasks_for_test(
                config,
                lock,
                services,
                true,
                link.clone(),
                cx,
            )
        })
        .unwrap();
    let duration = Duration::from_secs(
        std::env::var("GITTERM_LINK_PROBE_SECONDS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(80),
    );
    let mut ready = None;
    let mut linked = None;
    let acceptance = std::env::var_os("GITTERM_LINK_PROBE_ACCEPT").is_some();
    let mut action_started = false;
    let mut action_ok = false;
    let (action_send, action_receive) = std::sync::mpsc::channel();
    while start.elapsed() < duration {
        cx.run_until_parked();
        owner.read_with(cx, |owner, _| {
            if owner.agent.linked() && linked.is_none() {
                linked = Some(start.elapsed());
                eprintln!("PROBE linked_ms={}", start.elapsed().as_millis());
            }
            if owner.chat_mcp_ready() && ready.is_none() {
                ready = Some(start.elapsed());
                eprintln!("PROBE ready_ms={}", start.elapsed().as_millis());
            }
        });
        if acceptance && ready.is_some() && !action_started {
            let action = owner.read_with(cx, |owner, cx| {
                let panes = owner.pane_chat_snapshot(cx);
                let delegation = owner
                    .host
                    .store()
                    .as_ref()
                    .unwrap()
                    .delegations()
                    .iter()
                    .find(|d| {
                        !d.is_delivered()
                            && d.result.is_some()
                            && panes
                                .chats
                                .iter()
                                .any(|p| p.session_uid == d.parent.session_uid && !p.remote)
                    })
                    .expect("copied local pane must have a pending finished result");
                gitterm_core::remote::client::HostAction::SendDelegation(
                    gitterm_core::remote::client::SendDelegationAction {
                        session_uid: delegation.parent.session_uid.clone(),
                        delegation_id: delegation.delegation_id.clone(),
                        finding_ids: vec![],
                    },
                )
            });
            let send = action_send.clone();
            owner.update(cx, |owner, cx| {
                let task = owner
                    .mirror_action(action, cx)
                    .expect("ready mirror accepts action");
                cx.spawn(async move |_, _| {
                    let _ = send.send(task.await);
                })
                .detach();
            });
            action_started = true;
        }
        if let Ok(result) = action_receive.try_recv() {
            result.expect("chat-send style HostAction succeeds");
            action_ok = true;
            eprintln!("PROBE host_action_ok_ms={}", start.elapsed().as_millis());
        }
        cx.executor().advance_clock(Duration::from_millis(10));
        std::thread::sleep(Duration::from_millis(10));
    }
    let attempts = link.connections.load(Ordering::Relaxed);
    eprintln!(
        "PROBE summary linked_ms={:?} ready_ms={:?} attempts={attempts} duration_s={}",
        linked.map(|t| t.as_millis()),
        ready.map(|t| t.as_millis()),
        start.elapsed().as_secs()
    );
    if acceptance {
        assert!(ready.is_some_and(|time| time < Duration::from_secs(2)));
        assert_eq!(attempts, 1, "no reconnects during acceptance");
        assert!(
            owner.read_with(cx, |owner, _| owner.chat_mcp_ready()),
            "still ready"
        );
        assert!(action_ok, "HostAction completed during acceptance");
    }
    owner.update(cx, |owner, _| owner.shutdown());
}
