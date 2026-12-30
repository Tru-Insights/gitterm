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
