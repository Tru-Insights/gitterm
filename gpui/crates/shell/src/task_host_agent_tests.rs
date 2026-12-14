//! Round-2 fake-agent acceptance without the real agent, tokens, or GUI launch.
use super::*;
use crate::local_agent::{Command, Connection, Deliver, Event, Hello, LocalAgentLink};
use std::{
    collections::{HashMap, VecDeque},
    sync::Mutex,
};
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
            task_mcp_url: "http://fixture/task".into(),
            task_mcp_token: "task-fixture".into(),
            browser_mcp_url: "http://fixture/browser".into(),
            browser_mcp_token: "browser-fixture".into(),
            app_pid: 42,
            app_version: "test".into(),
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
            },
            owner,
            cx,
        );
        assert_eq!(self.commands.try_recv().unwrap(), Command::Ready);
    }
    fn delivery(&mut self) -> Deliver {
        match self.commands.try_recv().unwrap() {
            Command::Deliver(d) => d,
            c => panic!("expected Deliver, got {c:?}"),
        }
    }
    fn result(
        &mut self,
        id: &str,
        status: &str,
        owner: &Entity<TaskHostOwner>,
        cx: &mut TestAppContext,
    ) {
        self.event(
            Event::DeliveryResult {
                id: id.into(),
                status: status.into(),
                detail: String::new(),
            },
            owner,
            cx,
        );
    }
}
fn close_parent(runs: &mut Runs, cx: &mut TestAppContext) {
    runs._chats.owner.update(cx, |owner, _| owner.chats.clear());
    runs.caller = uuid::Uuid::new_v4().to_string();
}
fn delivered(runs: &Runs, id: &str, cx: &mut TestAppContext) -> bool {
    runs.owner.read_with(cx, |owner, _| {
        owner
            .host()
            .store()
            .as_ref()
            .unwrap()
            .delegation(id)
            .unwrap()
            .is_delivered()
    })
}
fn completed_consult(runs: &Runs, cx: &mut TestAppContext) -> String {
    let id = runs.consult(cx);
    wait_until(cx, |cx| runs.status(&id, cx) == "completed");
    id
}

#[gpui::test]
fn tru150_registered_no_pane_delegate_and_ack(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let mut launches = Launches::start(cx);
    let runs = &mut launches.runs;
    close_parent(runs, cx);
    let link = FakeLink::default();
    let mut peer = Peer::connect(&link, &runs.owner, &runs.fixture, cx);
    peer.register(&runs.caller, &runs.git.repo, &runs.owner, cx);
    assert!(runs.consult_in(&runs.git.repo, cx).is_err(), "before Ready");
    peer.ready(&runs.owner, cx);
    assert!(
        dispatch_as(
            cx,
            &runs.sender,
            TaskControlOperation::HtmlRender(req(
                serde_json::json!({"html": "<p>agent</p>", "height": 300})
            )),
            Some(&runs.caller)
        )
        .is_ok()
    );
    let plan = dispatch_as(
        cx,
        &runs.sender,
        TaskControlOperation::MergePlanSet(req(serde_json::json!({"entries": []}))),
        Some(&runs.caller),
    )
    .unwrap();
    assert_eq!(plan["root_chat_id"], "root-chat");
    assert!(
        dispatch_as(
            cx,
            &runs.sender,
            TaskControlOperation::MergePlanGet,
            Some(&runs.caller)
        )
        .is_ok()
    );
    let reply = dispatch_as(cx, &runs.sender, TaskControlOperation::DelegateTask(req(serde_json::json!({
        "title": "No pane", "objective": "Check registered authority", "issue_key": "TRU-150", "preset_name": "Codex"
    }))), Some(&runs.caller)).unwrap();
    let id = reply["delegation_id"].as_str().unwrap();
    let task = reply["task_id"].as_str().unwrap();
    wait_until(cx, |_| launches.agent.started(1));
    runs.owner.update(cx, |owner, _| {
        owner
            .host_mut()
            .store_mut()
            .as_mut()
            .unwrap()
            .complete_delegation(
                id,
                gitterm_core::tasks::DelegationResult {
                    handoff: Some(gitterm_core::tasks::TaskHandoff {
                        summary: "Done without a pane".into(),
                        decisions: vec![],
                        next_steps: vec![],
                        blockers: vec![],
                        updated_by_session_id: None,
                        updated_at: "2026-12-06T12:00:00Z".into(),
                    }),
                    findings: None,
                    reviewed: None,
                },
                "2026-12-06T12:00:00Z",
            )
            .unwrap();
    });
    runs.owner.update(cx, |owner, cx| owner.deliver_results(cx));
    let delivery = peer.delivery();
    assert_eq!(delivery.session_uid, runs.caller);
    assert!(uuid::Uuid::parse_str(&delivery.id).is_ok());
    assert!(!delivered(runs, id, cx));
    peer.result(&delivery.id, "delivered", &runs.owner, cx);
    assert!(delivered(runs, id, cx));
    // Replayed terminal results cannot acknowledge a later reservation.
    peer.result(&delivery.id, "delivered", &runs.owner, cx);
    assert_eq!(
        runs.saved()
            .iter()
            .filter(|d| d.delegation_id == id)
            .count(),
        1
    );
    assert!(!task.is_empty());
    let owner = runs.owner.clone();
    launches.kill(1);
    owner.update(cx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn tru150_lost_ack_replays_same_uuid_once_and_held_stays_pending(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let mut runs = Runs::start(2, cx);
    close_parent(&mut runs, cx);
    let link = FakeLink::default();
    let mut peer = Peer::connect(&link, &runs.owner, &runs.fixture, cx);
    peer.register(&runs.caller, &runs.git.repo, &runs.owner, cx);
    peer.ready(&runs.owner, cx);
    let grant = runs.owner.read_with(cx, |owner, cx| {
        owner.test_caller_admission(&runs.caller, None, cx).unwrap()
    });
    let id = completed_consult(&runs, cx);
    runs.owner.update(cx, |owner, cx| owner.deliver_results(cx));
    let first = peer.delivery();
    for _ in 0..2 {
        peer.result(&first.id, "held", &runs.owner, cx);
    }
    runs.owner.update(cx, |owner, cx| owner.deliver_results(cx));
    assert!(peer.commands.try_recv().is_err());
    assert!(!delivered(&runs, &id, cx));
    // The fake's terminal log survives its connection, as required of A.
    let mut terminal_log = HashMap::new();
    terminal_log.insert(first.id.clone(), first.prompt.clone());
    let mut submissions = 1;
    runs.owner
        .update(cx, |owner, cx| owner.agent_disconnected(cx));
    assert!(
        runs.consult_in(&runs.git.repo, cx).is_err(),
        "fenced after drop"
    );
    runs._chats
        .open_in(&runs.fixture, Some("root-chat"), &runs.git.repo, cx);
    runs.owner.update(cx, |owner, cx| owner.deliver_results(cx));
    assert!(
        !delivered(&runs, &id, cx),
        "same-conversation pane cannot capture agent results"
    );
    // Even buffered old events cannot Ready a replacement stream.
    runs.owner.update(cx, |owner, cx| {
        owner.agent_event(
            peer.generation,
            Event::ReplayDone {
                task_host_error: String::new(),
            },
            cx,
        )
    });
    let mut replacement = Peer::connect(&link, &runs.owner, &runs.fixture, cx);
    replacement.ready(&runs.owner, cx);
    assert!(
        replacement.commands.try_recv().is_err(),
        "omitted replay recipient is not sent"
    );
    replacement.register(&runs.caller, &runs.git.repo, &runs.owner, cx);
    assert!(
        runs.owner
            .read_with(cx, |owner, cx| owner.test_caller_admission(
                &runs.caller,
                Some(grant),
                cx
            ))
            .is_err(),
        "browser calls queued on the dropped generation stay fenced after replay"
    );
    let retry = replacement.delivery();
    assert_eq!(retry, first);
    if terminal_log
        .insert(retry.id.clone(), retry.prompt.clone())
        .is_none()
    {
        submissions += 1;
    }
    assert_eq!(submissions, 1);
    replacement.result(&retry.id, "delivered", &runs.owner, cx);
    assert!(delivered(&runs, &id, cx));
    runs.owner.update(cx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn tru150_failed_delivery_releases_for_new_attempt(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let mut runs = Runs::start(2, cx);
    close_parent(&mut runs, cx);
    let link = FakeLink::default();
    let mut peer = Peer::connect(&link, &runs.owner, &runs.fixture, cx);
    peer.register(&runs.caller, &runs.git.repo, &runs.owner, cx);
    peer.ready(&runs.owner, cx);
    let id = completed_consult(&runs, cx);
    runs.owner.update(cx, |owner, cx| owner.deliver_results(cx));
    let first = peer.delivery();
    peer.result(&first.id, "failed", &runs.owner, cx);
    assert!(!delivered(&runs, &id, cx));
    runs.owner.update(cx, |owner, cx| owner.deliver_results(cx));
    let retry = peer.delivery();
    assert_ne!(retry.id, first.id);
    assert_eq!(retry.prompt, first.prompt);
    peer.result(&first.id, "delivered", &runs.owner, cx);
    assert!(!delivered(&runs, &id, cx), "old result cannot settle retry");
    peer.result(&retry.id, "delivered", &runs.owner, cx);
    assert!(delivered(&runs, &id, cx));
    runs.owner.update(cx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn tru150_uid_conflict_and_unverified_workspace_rejected(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let runs = Runs::start(2, cx);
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
    assert!(
        dispatch_as(
            cx,
            &runs.sender,
            TaskControlOperation::PlanLimits,
            Some(&uid)
        )
        .is_err()
    );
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
fn tru150_chat_state_rate_limit_and_turn_end_without_pane(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let mut runs = Runs::start(2, cx);
    close_parent(&mut runs, cx);
    runs.owner.update(cx, |owner, _| {
        owner.test_agent_limits(&runs.fixture.roots.root().join("limits"))
    });
    let link = FakeLink::default();
    let mut peer = Peer::connect(&link, &runs.owner, &runs.fixture, cx);
    peer.register(&runs.caller, &runs.git.repo, &runs.owner, cx);
    peer.ready(&runs.owner, cx);
    peer.event(
        Event::State {
            session_uid: runs.caller.clone(),
            busy: true,
            turn_ended: false,
            acp_attention: None,
            acp_awaiting_input: None,
            rate_limit_json: None,
        },
        &runs.owner,
        cx,
    );
    let id = completed_consult(&runs, cx);
    runs.owner.update(cx, |owner, cx| owner.deliver_results(cx));
    assert!(peer.commands.try_recv().is_err(), "waits for turn end");
    let reading = gitterm_core::chat::types::RateLimitReading {
        observed_at: 1796580000,
        info: serde_json::json!({
            "unifiedWindows": {"five_hour": {"utilization": 0.42, "resetsAt": 1796590000}}
        }),
    };
    peer.event(
        Event::State {
            session_uid: runs.caller.clone(),
            busy: false,
            turn_ended: true,
            acp_attention: None,
            acp_awaiting_input: None,
            rate_limit_json: Some(serde_json::to_string(&reading).unwrap()),
        },
        &runs.owner,
        cx,
    );
    let delivery = peer.delivery();
    runs.owner.read_with(cx, |owner, _| {
        let limits = owner.chrome_plan_limits().unwrap().claude.as_ref().unwrap();
        assert_eq!(limits.observed_at, reading.observed_at);
        assert_eq!(limits.windows[0].used_percent, Some(42.0));
    });
    peer.result(&delivery.id, "delivered", &runs.owner, cx);
    assert!(delivered(&runs, &id, cx));
    runs.owner.update(cx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn tru150_agent_pane_never_confers_authority_and_close_keeps_registration(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let mut runs = Runs::start(2, cx);
    close_parent(&mut runs, cx);
    let old_uid = runs._chats.open_in(&runs.fixture, None, &runs.git.repo, cx);
    let pane = runs
        ._chats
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
    runs._chats.owner.update(cx, |owner, _| {
        owner.chats.insert(runs.caller.clone(), pane);
    });
    assert!(
        dispatch_as(
            cx,
            &runs.sender,
            TaskControlOperation::PlanLimits,
            Some(&runs.caller)
        )
        .is_err()
    );
    let link = FakeLink::default();
    let mut peer = Peer::connect(&link, &runs.owner, &runs.fixture, cx);
    peer.register(&runs.caller, &runs.git.repo, &runs.owner, cx);
    peer.ready(&runs.owner, cx);
    assert!(
        dispatch_as(
            cx,
            &runs.sender,
            TaskControlOperation::PlanLimits,
            Some(&runs.caller)
        )
        .is_ok()
    );
    runs._chats.owner.update(cx, |owner, _| owner.chats.clear());
    assert!(
        dispatch_as(
            cx,
            &runs.sender,
            TaskControlOperation::PlanLimits,
            Some(&runs.caller)
        )
        .is_ok(),
        "authority belongs to registration after pane close"
    );
    runs.owner
        .update(cx, |owner, cx| owner.agent_disconnected(cx));
    assert!(
        dispatch_as(
            cx,
            &runs.sender,
            TaskControlOperation::PlanLimits,
            Some(&runs.caller)
        )
        .is_err()
    );
    runs.owner.update(cx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn tru150_registration_adds_provider_id_and_rejects_identity_replacement(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let mut runs = Runs::start(2, cx);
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
    let no_provider = dispatch_as(
        cx,
        &runs.sender,
        TaskControlOperation::MergePlanGet,
        Some(&runs.caller),
    )
    .unwrap_err();
    assert!(no_provider.contains("no conversation id"));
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
    let plan = dispatch_as(
        cx,
        &runs.sender,
        TaskControlOperation::MergePlanSet(req(serde_json::json!({"entries": []}))),
        Some(&runs.caller),
    )
    .unwrap();
    assert_eq!(plan["root_chat_id"], "provider");
    if let Event::Registered { agent_chat_id, .. } = &mut registration {
        *agent_chat_id = "replacement".into();
    }
    peer.event(registration, &runs.owner, cx);
    assert!(matches!(
        peer.commands.try_recv().unwrap(),
        Command::Reject { .. }
    ));
    assert!(
        dispatch_as(
            cx,
            &runs.sender,
            TaskControlOperation::PlanLimits,
            Some(&runs.caller)
        )
        .is_err()
    );
    runs.owner.update(cx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn tru150_recipient_identity_survives_reject_and_disconnect(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let mut runs = Runs::start(2, cx);
    close_parent(&mut runs, cx);
    let link = FakeLink::default();
    let mut peer = Peer::connect(&link, &runs.owner, &runs.fixture, cx);
    peer.register(&runs.caller, &runs.git.repo, &runs.owner, cx);
    peer.ready(&runs.owner, cx);
    let id = completed_consult(&runs, cx);
    runs.owner.update(cx, |owner, cx| owner.deliver_results(cx));
    let original = peer.delivery();
    for disconnected in [false, true] {
        if disconnected {
            runs.owner
                .update(cx, |owner, cx| owner.agent_disconnected(cx));
            peer = Peer::connect(&link, &runs.owner, &runs.fixture, cx);
            peer.ready(&runs.owner, cx);
        }
        for _ in 0..2 {
            peer.event(
                Event::Registered {
                    session_uid: runs.caller.clone(),
                    agent_chat_id: "replacement".into(),
                    claude_session_id: Some("root-chat".into()),
                    workspace: "FX".into(),
                    cwd: runs.git.repo.clone(),
                },
                &runs.owner,
                cx,
            );
            assert!(matches!(
                peer.commands.try_recv().unwrap(),
                Command::Reject { .. }
            ));
            assert!(
                peer.commands.try_recv().is_err(),
                "never send to a replacement identity"
            );
        }
    }
    peer.register(&runs.caller, &runs.git.repo, &runs.owner, cx);
    assert_eq!(peer.delivery(), original);
    peer.result(&original.id, "delivered", &runs.owner, cx);
    assert!(delivered(&runs, &id, cx));
    runs.owner.update(cx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn tru150_fenced_manual_send_survives_flush(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let mut runs = Runs::start(2, cx);
    close_parent(&mut runs, cx);
    let link = FakeLink::default();
    let mut peer = Peer::connect(&link, &runs.owner, &runs.fixture, cx);
    peer.register(&runs.caller, &runs.git.repo, &runs.owner, cx);
    peer.ready(&runs.owner, cx);
    peer.event(
        Event::State {
            session_uid: runs.caller.clone(),
            busy: true,
            turn_ended: false,
            acp_attention: None,
            acp_awaiting_input: None,
            rate_limit_json: None,
        },
        &runs.owner,
        cx,
    );
    let id = completed_consult(&runs, cx);
    let tab = runs.owner.update(cx, |owner, _cx| {
        let tab = usize::MAX;
        let chats = vec![gitterm_core::task_host::DeliveryChat {
            tab_id: tab,
            session_uid: runs.caller.clone(),
            chat_session_id: Some("root-chat".into()),
            remote: false,
            streaming: true,
        }];
        let effects = owner
            .host_mut()
            .send_delegation(&chats, tab, &id, &[], false);
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, gitterm_core::task_host::DeliveryEffect::Submit(_)))
        );
        assert!(owner.host().delivery_held(tab, &id));
        tab
    });
    runs.owner.update(cx, |owner, cx| {
        owner.agent_disconnected(cx);
        owner.deliver_results(cx);
        assert!(
            owner.host().delivery_held(tab, &id),
            "fencing must retain held manual intent"
        );
    });
    let mut peer = Peer::connect(&link, &runs.owner, &runs.fixture, cx);
    peer.register(&runs.caller, &runs.git.repo, &runs.owner, cx);
    peer.ready(&runs.owner, cx);
    runs.owner
        .update(cx, |owner, cx| owner.chat_turn_ended(tab, cx));
    let delivery = peer.delivery();
    peer.result(&delivery.id, "delivered", &runs.owner, cx);
    assert!(delivered(&runs, &id, cx));
    runs.owner.update(cx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn tru150_restart_restores_uuid_identity_and_exclusion_before_replay(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let mut runs = Runs::start(2, cx);
    close_parent(&mut runs, cx);
    let link = FakeLink::default();
    let mut peer = Peer::connect(&link, &runs.owner, &runs.fixture, cx);
    peer.register(&runs.caller, &runs.git.repo, &runs.owner, cx);
    peer.ready(&runs.owner, cx);
    let id = completed_consult(&runs, cx);
    runs.owner.update(cx, |owner, cx| owner.deliver_results(cx));
    let first = peer.delivery();
    runs.owner.update(cx, |owner, cx| {
        owner.test_restart_agent_delivery(runs.sender.clone(), cx)
    });
    assert!(
        runs.consult_in(&runs.git.repo, cx).is_err(),
        "fenced before replay"
    );
    runs._chats
        .open_in(&runs.fixture, Some("root-chat"), &runs.git.repo, cx);
    runs.owner.update(cx, |owner, cx| owner.deliver_results(cx));
    assert!(!delivered(&runs, &id, cx));
    let mut peer = Peer::connect(&link, &runs.owner, &runs.fixture, cx);
    peer.register(&runs.caller, &runs.git.repo, &runs.owner, cx);
    peer.ready(&runs.owner, cx);
    assert_eq!(peer.delivery(), first);
    peer.result(&first.id, "delivered", &runs.owner, cx);
    assert!(delivered(&runs, &id, cx));
    runs.owner.update(cx, |owner, cx| {
        owner.test_restart_agent_delivery(runs.sender.clone(), cx)
    });
    assert!(runs.owner.read_with(cx, |owner, _| {
        owner.host().pending_agent_deliveries().is_empty()
    }));
    runs.owner.update(cx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn tru150_browser_mcp_uses_registry_and_fences_existing_session(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let mut runs = Runs::start(2, cx);
    close_parent(&mut runs, cx);
    let link = FakeLink::default();
    let mut peer = Peer::connect(&link, &runs.owner, &runs.fixture, cx);
    peer.register(&runs.caller, &runs.git.repo, &runs.owner, cx);
    let descriptor = runs.owner.read_with(cx, |owner, _| {
        owner.claude_mcp_servers(&runs.caller).pop().unwrap()
    });
    let url = descriptor
        .env
        .iter()
        .find(|(name, _)| name == "GITTERM_V6_BROWSER_MCP_URL")
        .unwrap()
        .1
        .clone();
    let token = descriptor
        .env
        .iter()
        .find(|(name, _)| name == "GITTERM_V6_BROWSER_MCP_TOKEN")
        .unwrap()
        .1
        .clone();
    let client = McpClient::connect(&url, &token);
    let before = client.call_pumping(cx, "browser_status", serde_json::json!({}));
    assert_eq!(before["isError"], true, "{before}");
    assert!(
        before["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("ready registered")
    );
    peer.ready(&runs.owner, cx);
    let ready = client.call_pumping(cx, "browser_status", serde_json::json!({}));
    assert_ne!(ready["isError"], true, "{ready}");
    runs.owner
        .update(cx, |owner, cx| owner.agent_disconnected(cx));
    let dropped = client.call_pumping(cx, "browser_status", serde_json::json!({}));
    assert_eq!(
        dropped["isError"], true,
        "an existing MCP session confers no authority: {dropped}"
    );
    runs.owner.update(cx, |owner, _| owner.shutdown());
}
