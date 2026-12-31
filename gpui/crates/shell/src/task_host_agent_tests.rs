// Round-2 fake-agent acceptance without the real agent, tokens, or GUI launch.
use crate::local_agent::{Command, Connection, Event, Hello, LocalAgentLink};
use std::{collections::VecDeque, sync::Mutex};
use tokio::sync::mpsc;

#[derive(Default)]
struct FakeLink {
    connections: Mutex<VecDeque<Connection>>,
    hellos: Mutex<Vec<Hello>>,
}
impl LocalAgentLink for FakeLink {
    fn connect(&self, hello: Hello) -> Result<Connection, String> {
        self.hellos.lock().unwrap().push(hello);
        self.connections
            .lock()
            .unwrap()
            .pop_front()
            .ok_or("offline".into())
    }
}
struct Peer {
    commands: mpsc::UnboundedReceiver<Command>,
    events: mpsc::UnboundedSender<Event>,
    received: mpsc::UnboundedReceiver<Event>,
    generation: u64,
}
impl Peer {
    fn connect(
        link: &FakeLink,
        owner: &Entity<TaskHostOwner>,
        fixture: &Fixture,
        cx: &mut TestAppContext,
    ) -> Self {
        let (commands, output) = mpsc::unbounded_channel();
        let (events, input) = mpsc::unbounded_channel();
        link.connections.lock().unwrap().push_back(Connection {
            agent: crate::local_agent::agent_under(&fixture.iced).unwrap(),
            client: Arc::new(crate::remote_client::Offline),
            commands,
            events: input,
        });
        let hello = Hello {
            app_pid: 42,
            app_version: "test".into(),
            task_mcp_url: String::new(),
            task_mcp_token: String::new(),
            browser_mcp_url: String::new(),
            browser_mcp_token: String::new(),
        };
        let connection = link.connect(hello).unwrap();
        let (generation, received) =
            owner.update(cx, |owner, cx| owner.agent_connected(connection, cx));
        Self {
            commands: output,
            events,
            received,
            generation,
        }
    }
    fn event(&mut self, event: Event, owner: &Entity<TaskHostOwner>, cx: &mut TestAppContext) {
        self.events.send(event).unwrap();
        while let Ok(event) = self.received.try_recv() {
            owner.update(cx, |owner, cx| {
                owner.agent_event(self.generation, event, cx)
            });
        }
    }
    fn register(
        &mut self,
        uid: &str,
        cwd: &Path,
        owner: &Entity<TaskHostOwner>,
        cx: &mut TestAppContext,
    ) {
        self.event(
            Event::Registered {
                acp_binding: None,
                session_uid: uid.into(),
                agent_chat_id: format!("handle-{uid}"),
                claude_session_id: Some("root-chat".into()),
                workspace: "FX".into(),
                cwd: cwd.into(),
            },
            owner,
            cx,
        );
        assert_eq!(
            self.commands.try_recv().unwrap(),
            Command::Ack {
                session_uid: uid.into()
            }
        );
    }
    fn ready(&mut self, owner: &Entity<TaskHostOwner>, cx: &mut TestAppContext) {
        self.event(
            Event::ReplayDone {
                task_host_error: String::new(),
                link_generation: String::new(),
            },
            owner,
            cx,
        );
        assert_eq!(self.commands.try_recv().unwrap(), Command::Ready);
    }
}

struct RegistrationFixture {
    fixture: Fixture,
    git: GitFixture,
    chats: Chats,
    caller: String,
    owner: Entity<TaskHostOwner>,
}
impl RegistrationFixture {
    fn start(cx: &mut TestAppContext) -> Self {
        cx.background_executor.allow_parking();
        let fixture = Fixture::new();
        let git = GitFixture::new(&fixture);
        let chats = Chats::new(&fixture, cx);
        chats.set_workspaces(vec![req(json!({
            "name": "FX", "abbrev": "FX", "color": "blue",
            "dir": git.root, "repos": [git.repo], "tabs": []
        }))], cx);
        let caller = chats.open_in(&fixture, Some("root-chat"), &git.repo, cx);
        let (owner, _) = fixture.start(cx);
        Self { fixture, git, chats, caller, owner }
    }
}

fn close_parent(runs: &mut RegistrationFixture, cx: &mut TestAppContext) {
    runs.chats.owner.update(cx, |owner, _| owner.chats.clear());
    runs.caller = uuid::Uuid::new_v4().to_string();
}

#[gpui::test]
fn tru150_uid_conflict_and_unverified_workspace_rejected(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let runs = RegistrationFixture::start(cx);
    let link = FakeLink::default();
    let mut peer = Peer::connect(&link, &runs.owner, &runs.fixture, cx);
    peer.event(
        Event::Registered {
            acp_binding: None,
            session_uid: runs.caller.clone(),
            agent_chat_id: "agent".into(),
            claude_session_id: None,
            workspace: "FX".into(),
            cwd: runs.git.repo.clone(),
        },
        &runs.owner,
        cx,
    );
    assert!(
        matches!(peer.commands.try_recv().unwrap(), Command::Reject { session_uid, reason } if session_uid == runs.caller && reason.contains("open app pane"))
    );
    let uid = uuid::Uuid::new_v4().to_string();
    peer.event(
        Event::Registered {
            acp_binding: None,
            session_uid: uid.clone(),
            agent_chat_id: "other".into(),
            claude_session_id: None,
            workspace: "FX".into(),
            cwd: runs.git.outside.clone(),
        },
        &runs.owner,
        cx,
    );
    assert!(matches!(
        peer.commands.try_recv().unwrap(),
        Command::Reject { .. }
    ));
    peer.ready(&runs.owner, cx);
    assert!(runs.owner.read_with(cx, |owner, cx| {
        owner.test_caller_admission(&uid, None, cx).is_err()
    }));
    // Preview and fixture hosts never call the transport themselves.
    runs.owner.update(cx, |owner, cx| {
        assert!(
            owner
                .start_agent_link(Arc::new(FakeLink::default()), cx)
                .is_none()
        )
    });
    runs.owner.update(cx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn tru150_agent_pane_never_confers_authority_and_close_keeps_registration(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let mut runs = RegistrationFixture::start(cx);
    close_parent(&mut runs, cx);
    let old_uid = runs.chats.open_in(&runs.fixture, None, &runs.git.repo, cx);
    let pane = runs
        .chats
        .owner
        .update(cx, |owner, _| owner.chats.remove(&old_uid).unwrap());
    let binding = crate::chat::remote::Binding {
        agent_local: true,
        tools_workspace: None,
        agent: crate::local_agent::agent_under(&runs.fixture.iced).unwrap(),
        client: Arc::new(crate::remote_client::Offline),
        running_chats: Default::default(),
    };
    pane.update(cx, |pane, cx| pane.bind_remote(Some(binding), cx));
    runs.caller = pane.read_with(cx, |pane, _| pane.target().session_uid);
    assert!(uuid::Uuid::parse_str(&runs.caller).is_ok());
    runs.chats.owner.update(cx, |owner, _| {
        owner.chats.insert(runs.caller.clone(), pane);
    });
    assert!(runs.owner.read_with(cx, |owner, cx| {
        owner.test_caller_admission(&runs.caller, None, cx).is_err()
    }));
    let link = FakeLink::default();
    let mut peer = Peer::connect(&link, &runs.owner, &runs.fixture, cx);
    peer.register(&runs.caller, &runs.git.repo, &runs.owner, cx);
    peer.ready(&runs.owner, cx);
    assert!(runs.owner.read_with(cx, |owner, cx| {
        owner.test_caller_admission(&runs.caller, None, cx).is_ok()
    }));
    runs.chats.owner.update(cx, |owner, _| owner.chats.clear());
    assert!(
        runs.owner.read_with(cx, |owner, cx| owner
            .test_caller_admission(&runs.caller, None, cx)
            .is_ok()),
        "authority belongs to registration after pane close"
    );
    runs.owner
        .update(cx, |owner, cx| owner.agent_disconnected(cx));
    assert!(runs.owner.read_with(cx, |owner, cx| {
        owner.test_caller_admission(&runs.caller, None, cx).is_err()
    }));
    runs.owner.update(cx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn clearing_a_chat_revokes_only_an_app_owned_caller(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let mut runs = RegistrationFixture::start(cx);
    close_parent(&mut runs, cx);
    let old_uid = runs.chats.open_in(&runs.fixture, None, &runs.git.repo, cx);
    let pane = runs
        .chats
        .owner
        .update(cx, |owner, _| owner.chats.remove(&old_uid).unwrap());
    let binding = crate::chat::remote::Binding {
        agent_local: true,
        tools_workspace: None,
        agent: crate::local_agent::agent_under(&runs.fixture.iced).unwrap(),
        client: Arc::new(crate::remote_client::Offline),
        running_chats: Default::default(),
    };
    pane.update(cx, |pane, cx| pane.bind_remote(Some(binding), cx));
    runs.caller = pane.read_with(cx, |pane, _| pane.target().session_uid);
    runs.chats.owner.update(cx, |owner, _| {
        owner.chats.insert(runs.caller.clone(), pane.clone());
    });
    let link = FakeLink::default();
    let mut peer = Peer::connect(&link, &runs.owner, &runs.fixture, cx);
    peer.register(&runs.caller, &runs.git.repo, &runs.owner, cx);
    peer.ready(&runs.owner, cx);
    cx.update(|cx| cx.set_global(crate::task_host::GpuiTaskHost(runs.owner.clone())));

    let app_uid = runs.chats.open_in(&runs.fixture, None, &runs.git.repo, cx);
    let app_pane = runs
        .chats
        .owner
        .read_with(cx, |owner, _| owner.chats[&app_uid].clone());
    let issued = |uid: &str, cx: &mut TestAppContext| {
        runs.owner.read_with(cx, |owner, _| {
            owner
                .host()
                .require_issued_caller(Some(uid), "caller")
                .is_ok()
        })
    };
    runs.owner.update(cx, |owner, _| {
        owner.host().issue_caller(&runs.caller);
        owner.host().issue_caller(&app_uid);
    });
    assert!(issued(&runs.caller, cx) && issued(&app_uid, cx));

    pane.update(cx, |pane, cx| pane.test_conversation_reset(cx));
    app_pane.update(cx, |pane, cx| pane.test_conversation_reset(cx));

    assert!(issued(&runs.caller, cx), "the registration keeps its caller");
    assert!(!issued(&app_uid, cx), "the app revokes its own caller");
    runs.owner.update(cx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn tru150_registration_adds_provider_id_and_rejects_identity_replacement(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let mut runs = RegistrationFixture::start(cx);
    close_parent(&mut runs, cx);
    let link = FakeLink::default();
    let mut peer = Peer::connect(&link, &runs.owner, &runs.fixture, cx);
    let mut registration = Event::Registered {
        acp_binding: None,
        session_uid: runs.caller.clone(),
        agent_chat_id: "handle".into(),
        claude_session_id: None,
        workspace: "FX".into(),
        cwd: runs.git.repo.clone(),
    };
    peer.event(registration.clone(), &runs.owner, cx);
    assert!(matches!(
        peer.commands.try_recv().unwrap(),
        Command::Ack { .. }
    ));
    peer.ready(&runs.owner, cx);
    assert_eq!(
        runs.owner
            .read_with(cx, |owner, _| owner.test_agent_conversation(&runs.caller)),
        None
    );
    if let Event::Registered {
        claude_session_id, ..
    } = &mut registration
    {
        *claude_session_id = Some("provider".into());
    }
    peer.event(registration.clone(), &runs.owner, cx);
    assert!(matches!(
        peer.commands.try_recv().unwrap(),
        Command::Ack { .. }
    ));
    assert_eq!(
        runs.owner
            .read_with(cx, |owner, _| owner.test_agent_conversation(&runs.caller)),
        Some("provider".into())
    );
    // `/clear` gives the same chat a new conversation; it keeps its tools.
    if let Event::Registered {
        claude_session_id, ..
    } = &mut registration
    {
        *claude_session_id = Some("after-clear".into());
    }
    peer.event(registration.clone(), &runs.owner, cx);
    assert!(matches!(
        peer.commands.try_recv().unwrap(),
        Command::Ack { .. }
    ));
    runs.owner.read_with(cx, |owner, cx| {
        assert_eq!(
            owner.test_agent_conversation(&runs.caller),
            Some("after-clear".into())
        );
        owner.test_caller_admission(&runs.caller, None, cx).unwrap();
    });
    if let Event::Registered { agent_chat_id, .. } = &mut registration {
        *agent_chat_id = "replacement".into();
    }
    peer.event(registration, &runs.owner, cx);
    assert!(matches!(
        peer.commands.try_recv().unwrap(),
        Command::Reject { .. }
    ));
    assert!(runs.owner.read_with(cx, |owner, cx| {
        owner.test_caller_admission(&runs.caller, None, cx).is_err()
    }));
    runs.owner.update(cx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn acp_registration_replay_batches_ordered_adoption_before_ui_ack(cx: &mut TestAppContext) {
    use crate::remote_workspaces::ACP_TAB_INDEX_PASSES;
    use crate::workspace_config::LiveWorkspaces;

    let _cleanup = crate::test_app::Cleanup::new(cx);
    let mut runs = RegistrationFixture::start(cx);
    close_parent(&mut runs, cx);
    std::fs::write(runs.fixture.iced.join("workspaces.json"), r#"{"active_workspace":0,"workspaces":[]}"#).unwrap();
    let store = gitterm_core::desktop_store::DesktopStore::open(&runs.fixture.iced).unwrap();
    let source = json!({
        "name":"Reserved destination", "abbrev":"RD", "color":"blue", "dir":runs.git.root,
        "workspace_uid":"10000000-0000-4000-8000-000000000010", "tabs":[]
    });
    let mut source: gitterm_core::workspace_config::WorkspaceConfig = req(source);
    let uids: Vec<_> = (0..72).map(|_| uuid::Uuid::new_v4().to_string()).collect();
    source.tabs = uids[..70].iter().map(|uid| req(json!({
        "tab_kind":"agent", "dir":runs.git.repo, "session_uid":uid,
        "catalog_tab_id":uid, "agent_config":{"backend":"acp","agent":"codex","model":"fixture"}
    }))).collect();
    // A real identity conflict beside the legitimate unbound registration.
    source.tabs.push(req(json!({"dir":runs.git.repo,"session_uid":uids[71]})));
    store.transact_workspaces(move |file| {
        file.workspaces.push(source);
        Ok(())
    }).wait().unwrap();
    cx.update(|cx| cx.set_global(LiveWorkspaces(store.clone())));
    assert!(cx.read(|cx| {
        !cx.global::<crate::work_sidebar::IcedWorkSource>().workspaces.iter().any(|row| row.name == "Reserved destination")
    }));
    let link = FakeLink::default();
    let mut peer = Peer::connect(&link, &runs.owner, &runs.fixture, cx);
    for uid in &uids {
        peer.event(Event::Registered {
            acp_binding: Some(acp_binding(
                "10000000-0000-4000-8000-000000000010",
                (uid != &uids[70]).then_some(uid.as_str()),
            )),
            session_uid: uid.clone(),
            agent_chat_id: format!("acp-{uid}"),
            claude_session_id: Some(format!("provider-{uid}")),
            workspace: "Reserved destination".into(),
            cwd: runs.git.repo.clone(),
        }, &runs.owner, cx);
    }
    ACP_TAB_INDEX_PASSES.with(|passes| passes.set(0));
    peer.event(Event::ReplayDone { task_host_error: String::new(), link_generation: String::new() }, &runs.owner, cx);
    let mut commands = Vec::new();
    wait_until(cx, |_| {
        commands.extend(std::iter::from_fn(|| peer.commands.try_recv().ok()));
        commands.last() == Some(&Command::Ready)
    });
    assert_eq!(commands.len(), 73);
    assert_eq!(commands.iter().filter(|command| matches!(command, Command::Ack { .. })).count(), 71);
    assert!(commands.iter().any(|command| matches!(command, Command::Reject { session_uid, .. } if session_uid == &uids[71])));
    assert!(commands.iter().any(|command| matches!(command, Command::Ack { session_uid } if session_uid == &uids[70])));
    assert_eq!(ACP_TAB_INDEX_PASSES.with(|passes| passes.get()), 0);
    let picked = runs.owner.read_with(cx, |owner, cx| owner.test_caller_chat_count(cx));
    assert_eq!(picked, 70);
    assert_eq!(ACP_TAB_INDEX_PASSES.with(|passes| passes.get()), 1);
    let document = store.committed_workspaces().wait().unwrap();
    let destination = document.workspaces.iter().find(|workspace| workspace.name == "Reserved destination").unwrap();
    assert_eq!(destination.tabs.len(), 71);
    for tab in &destination.tabs[..70] {
        let uid = tab.session_uid.as_deref().unwrap();
        assert_eq!(tab.extra[crate::local_agent::CHAT_ID], format!("acp-{uid}"));
    }
    runs.owner.update(cx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn acp_delayed_replay_preserves_the_provider_and_durable_pin(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let mut runs = RegistrationFixture::start(cx);
    close_parent(&mut runs, cx);
    let origin = "00000000-0000-4000-8000-000000000100";
    let pin = "00000000-0000-4000-8000-000000000111";
    let uid = runs.caller.clone();
    let path = runs.fixture.iced.join("workspaces.json");
    std::fs::write(&path, json!({
        "active_workspace": 0, "workspaces": [{
            "name": "FX", "abbrev": "FX", "color": "blue", "dir": runs.git.root,
            "workspace_uid": origin, "tabs": [
                {"dir": runs.git.repo, "session_uid": uid, "tab_kind": "agent", "catalog_tab_id": pin,
                 "agent_config": {"backend":"acp","agent":"codex","model":"fixture"}}
            ]
        }]
    }).to_string()).unwrap();
    let store = gitterm_core::desktop_store::DesktopStore::open(&runs.fixture.iced).unwrap();
    cx.update(|cx| cx.set_global(crate::workspace_config::LiveWorkspaces(store)));
    let mut peer = Peer::connect(&FakeLink::default(), &runs.owner, &runs.fixture, cx);
    peer.ready(&runs.owner, cx);
    let registration = |provider: Option<&str>, pin| Event::Registered {
        acp_binding: Some(acp_binding(origin, pin)),
        session_uid: uid.clone(),
        agent_chat_id: format!("acp-{uid}"),
        claude_session_id: provider.map(str::to_owned),
        workspace: "FX".into(),
        cwd: runs.git.repo.clone(),
    };
    peer.event(registration(Some("confirmed"), Some(pin)), &runs.owner, cx);
    let ack = Command::Ack { session_uid: uid.clone() };
    wait_until(cx, |_| peer.commands.try_recv().as_ref() == Ok(&ack));
    let attempts = runs.owner.read_with(cx, |owner, _| owner.test_acp_adoption_attempts());
    // The snapshot was taken before Ready, or before the first durable binding.
    for replay in [registration(None, Some(pin)), registration(Some("confirmed"), None)] {
        peer.event(replay, &runs.owner, cx);
        runs.owner.read_with(cx, |owner, _| {
            assert_eq!(owner.test_agent_conversation(&uid).as_deref(), Some("confirmed"));
            assert_eq!(owner.test_acp_adoption_attempts(), attempts);
            assert!(owner.host().require_issued_caller(Some(&uid), "caller").is_ok());
        });
        assert!(peer.commands.try_recv().is_err());
    }
    peer.event(
        registration(None, Some("00000000-0000-4000-8000-000000000999")),
        &runs.owner,
        cx,
    );
    wait_until(cx, |_| matches!(peer.commands.try_recv(), Ok(Command::Reject { session_uid, .. }) if session_uid == uid));
    runs.owner.update(cx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn acp_keys_received_during_failed_adoption_also_wake_deferred_registrations(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let mut runs = RegistrationFixture::start(cx);
    close_parent(&mut runs, cx);
    let origin = "00000000-0000-4000-8000-000000000100";
    let deferred = "00000000-0000-4000-8000-000000000111";
    let failing = "00000000-0000-4000-8000-000000000112";
    let path = runs.fixture.iced.join("workspaces.json");
    std::fs::write(&path, json!({
        "active_workspace": 0, "workspaces": [{
            "name": "FX", "abbrev": "FX", "color": "blue", "dir": runs.git.root,
            "workspace_uid": origin, "tabs": ([deferred, failing].map(|uid| json!({
                "dir": runs.git.repo, "session_uid": uid, "tab_kind": "agent", "catalog_tab_id": uid,
                "agent_config": {"backend":"acp","agent":"codex","model":"fixture"}
            })))
        }]
    }).to_string()).unwrap();
    let store = gitterm_core::desktop_store::DesktopStore::open(&runs.fixture.iced).unwrap();
    assert_eq!(store.committed_workspaces().wait().unwrap().workspaces[0].tabs.len(), 2);
    cx.update(|cx| cx.set_global(crate::workspace_config::LiveWorkspaces(store)));
    let mut peer = Peer::connect(&FakeLink::default(), &runs.owner, &runs.fixture, cx);
    let registration = |uid: &str| Event::Registered {
        acp_binding: Some(acp_binding(origin, Some(uid))),
        session_uid: uid.into(),
        agent_chat_id: format!("acp-{uid}"),
        claude_session_id: Some(format!("provider-{uid}")),
        workspace: "FX".into(),
        cwd: runs.git.repo.clone(),
    };
    peer.event(registration(deferred), &runs.owner, cx);
    runs.owner.update(cx, |owner, _| owner.test_defer_acp_checkout(deferred));
    peer.ready(&runs.owner, cx);

    let original = path.with_extension("original");
    std::fs::rename(&path, &original).unwrap();
    std::fs::create_dir(&path).unwrap();
    let event = registration(failing);
    runs.owner.update(cx, |owner, cx| {
        owner.test_repair_acp_adoption(move || {
            std::fs::rename(&path, path.with_extension("blocked")).unwrap();
            std::fs::rename(original, path).unwrap();
        });
        owner.agent_event(peer.generation, event, cx);
        owner.test_acp_checkout_keys_arrived_during_adoption();
    });
    let mut commands = Vec::new();
    wait_until(cx, |cx| {
        commands.extend(std::iter::from_fn(|| peer.commands.try_recv().ok()));
        runs.owner.read_with(cx, |owner, _| owner.test_acp_adoption_attempts()) == 3
            && commands.len() >= 2
    });
    assert_eq!(commands, [
        Command::Ack { session_uid: failing.into() },
        Command::Ack { session_uid: deferred.into() },
    ]);
    runs.owner.update(cx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn acp_registration_failed_adoption_never_acknowledges_the_batch(cx: &mut TestAppContext) {
    check_failed_adoption(cx, AdoptionFault::PermanentWrite);
}

#[gpui::test]
fn acp_registration_retries_the_failed_batch_once(cx: &mut TestAppContext) {
    check_failed_adoption(cx, AdoptionFault::TransientWrite);
}

#[gpui::test]
fn acp_registration_reconciles_presentation_after_the_durable_write(cx: &mut TestAppContext) {
    check_failed_adoption(cx, AdoptionFault::Presentation);
}

#[gpui::test]
fn acp_registration_retry_adopts_only_the_newest_serial(cx: &mut TestAppContext) {
    check_failed_adoption(cx, AdoptionFault::Superseded);
}

#[gpui::test]
fn acp_registration_retry_skips_closed_registrations(cx: &mut TestAppContext) {
    check_failed_adoption(cx, AdoptionFault::Closed);
}

#[gpui::test]
fn acp_registration_retry_stops_after_disconnect(cx: &mut TestAppContext) {
    check_failed_adoption(cx, AdoptionFault::Disconnected);
}

#[derive(Clone, Copy)]
enum AdoptionFault {
    PermanentWrite,
    TransientWrite,
    Presentation,
    Superseded,
    Closed,
    Disconnected,
}

fn check_failed_adoption(cx: &mut TestAppContext, fault: AdoptionFault) {
    use crate::workspace_config::LiveWorkspaces;
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let mut runs = RegistrationFixture::start(cx);
    close_parent(&mut runs, cx);
    let path = runs.fixture.iced.join("workspaces.json");
    let uids = [
        "00000000-0000-4000-8000-000000000111",
        "00000000-0000-4000-8000-000000000112",
        "00000000-0000-4000-8000-000000000113",
    ];
    std::fs::write(&path, json!({
        "active_workspace": 0, "workspaces": [{
            "name": "FX", "abbrev": "FX", "color": "blue", "dir": runs.git.root,
            "workspace_uid": "00000000-0000-4000-8000-000000000100", "tabs": [
                {"dir": runs.git.repo, "session_uid": uids[0]},
                {"dir": runs.git.repo, "session_uid": uids[1], "tab_kind": "agent",
                 "catalog_tab_id": uids[1],
                 "agent_config": {"backend":"acp","agent":"codex","model":"fixture"}}
            ]
        }]
    }).to_string()).unwrap();
    let store = gitterm_core::desktop_store::DesktopStore::open(&runs.fixture.iced).unwrap();
    assert_eq!(store.committed_workspaces().wait().unwrap().workspaces[0].tabs.len(), 2);
    // Refuse the whole ordered write after checking a conflict, a valid
    // adoption that needs a write, and a registration with no saved tab.
    if !matches!(fault, AdoptionFault::Presentation) {
        std::fs::rename(&path, path.with_extension("original")).unwrap();
        std::fs::create_dir(&path).unwrap();
    }
    cx.update(|cx| cx.set_global(LiveWorkspaces(store.clone())));
    let mut peer = Peer::connect(&FakeLink::default(), &runs.owner, &runs.fixture, cx);
    match fault {
        AdoptionFault::PermanentWrite => {}
        AdoptionFault::Presentation => {
            runs.owner.update(cx, |owner, _| owner.test_fail_acp_presentation());
        }
        _ => {
            runs.owner.update(cx, |owner, _| {
                owner.test_repair_acp_adoption(move || {
                    std::fs::rename(&path, path.with_extension("blocked")).unwrap();
                    std::fs::rename(path.with_extension("original"), &path).unwrap();
                });
            });
        }
    }
    let generation = peer.generation;
    let cwd = runs.git.repo.clone();
    runs.owner.update(cx, |owner, _| {
        owner.test_before_acp_retry(move |owner, cx| {
            match fault {
                AdoptionFault::Superseded => owner.agent_event(generation, Event::Registered {
                    acp_binding: Some(acp_binding("00000000-0000-4000-8000-000000000100", Some(uids[1]))),
                    session_uid: uids[1].into(),
                    agent_chat_id: format!("acp-{}", uids[1]),
                    claude_session_id: Some("new-provider".into()),
                    workspace: "FX".into(),
                    cwd,
                }, cx),
                AdoptionFault::Closed => owner.agent_event(
                    generation, Event::Closed { session_uid: uids[1].into() }, cx,
                ),
                AdoptionFault::Disconnected => owner.agent_disconnected(cx),
                _ => {}
            }
        });
    });
    for uid in uids {
        peer.event(Event::Registered {
            acp_binding: Some(acp_binding(
                "00000000-0000-4000-8000-000000000100",
                (uid != uids[2]).then_some(uid),
            )),
            session_uid: uid.into(),
            agent_chat_id: format!("acp-{uid}"),
            claude_session_id: None,
            workspace: "FX".into(),
            cwd: runs.git.repo.clone(),
        }, &runs.owner, cx);
    }
    peer.event(Event::ReplayDone {
        task_host_error: String::new(),
        link_generation: String::new(),
    }, &runs.owner, cx);
    if matches!(fault, AdoptionFault::Disconnected) {
        wait_until(cx, |_| peer.commands.is_closed());
        let file = store.committed_workspaces().wait().unwrap();
        assert!(!file.workspaces[0].tabs[1].extra.contains_key(crate::local_agent::CHAT_ID));
        assert!(matches!(peer.commands.try_recv(), Err(mpsc::error::TryRecvError::Disconnected)));
        runs.owner.update(cx, |owner, _| owner.shutdown());
        return;
    }
    let mut commands = Vec::new();
    wait_until(cx, |_| {
        commands.extend(std::iter::from_fn(|| peer.commands.try_recv().ok()));
        commands.last() == Some(&Command::Ready)
    });
    let attempts = if matches!(fault, AdoptionFault::Superseded) { 3 } else { 2 };
    assert_eq!(runs.owner.read_with(cx, |owner, _| owner.test_acp_adoption_attempts()), attempts);
    match fault {
        AdoptionFault::PermanentWrite => {
            assert_eq!(commands, [Command::Ready]);
            assert!(runs.owner.read_with(cx, |owner, _| {
                owner.notice.as_ref().is_some_and(|notice| notice.contains("ACP"))
            }));
        }
        AdoptionFault::Closed => {
            assert_eq!(commands.len(), 3);
            assert!(commands.contains(&Command::Ack { session_uid: uids[2].into() }));
            assert!(!commands.contains(&Command::Ack { session_uid: uids[1].into() }));
        }
        _ => {
            assert_eq!(commands.len(), 4);
            assert!(commands.iter().any(|command| matches!(command, Command::Reject { session_uid, .. } if session_uid == uids[0])));
            for uid in &uids[1..] {
                assert!(commands.contains(&Command::Ack { session_uid: (*uid).into() }));
            }
            let file = store.committed_workspaces().wait().unwrap();
            let tab = &file.workspaces[0].tabs[1];
            assert_eq!(tab.extra[crate::local_agent::CHAT_ID], format!("acp-{}", uids[1]));
            if matches!(fault, AdoptionFault::Superseded) {
                assert_eq!(tab.chat_session_id.as_deref(), Some("new-provider"));
            }
            assert_eq!(file.workspaces[0].tabs.len(), 2);
            assert_eq!(runs.owner.read_with(cx, |owner, cx| owner.test_caller_chat_count(cx)), 1);
        }
    }
    runs.owner.update(cx, |owner, _| owner.shutdown());
}

#[test]
fn acp_registration_checks_provider_and_tab_id_conflicts_across_workspaces() {
    use crate::remote_workspaces::SavedAcpTabs;
    let workspaces: Vec<gitterm_core::workspace_config::WorkspaceConfig> = req(json!([
        {"name":"A", "abbrev":"A", "color":"blue", "dir":"/checkout", "tabs":[
            {"dir":"/checkout", "tab_kind":"agent", "session_uid":"provider-original",
             "agent_config":{"backend":"acp","agent":"codex","model":"fixture"},
             "chat_session_id":"duplicate-provider"},
            {"dir":"/checkout", "tab_kind":"agent", "session_uid":"tab-original",
             "agent_config":{"backend":"acp","agent":"codex","model":"fixture"},
             "catalog_tab_id":"00000000-0000-4000-8000-000000000001"}
        ]},
        {"name":"B", "abbrev":"B", "color":"blue", "dir":"/checkout", "tabs":[
            {"dir":"/checkout", "tab_kind":"agent", "session_uid":"provider-conflict",
             "agent_config":{"backend":"acp","agent":"codex","model":"fixture"},
             "chat_session_id":"duplicate-provider",
             "catalog_tab_id":"00000000-0000-4000-8000-000000000001"}
        ]}
    ]));
    let tabs = SavedAcpTabs::new(&workspaces);
    let checks = [
        tabs.get("absent", "acp-absent", Some("other-provider")),
        tabs.get("provider-original", "acp-provider-original", Some("duplicate-provider")),
        tabs.get("tab-original", "acp-tab-original", None),
    ];
    assert_eq!(checks[0], Ok(None));
    assert!(checks[1..].iter().all(Result::is_err), "{checks:?}");
}

fn acp_binding(
    origin: &str,
    tab: Option<&str>,
) -> gitterm_core::remote::task_host_link::AcpChatBinding {
    use gitterm_core::remote::task_host_link::{AcpChatBinding, CheckoutBinding};
    AcpChatBinding {
        origin_workspace_uid: origin.into(),
        agent: "codex".into(),
        checkout_binding: Some(tab.map_or(
            CheckoutBinding::NoTab(true),
            |tab| CheckoutBinding::CatalogTabId(tab.into()),
        )),
    }
}
