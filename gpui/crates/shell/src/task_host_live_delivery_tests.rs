// Every case runs in live_writes' subprocess: HOME and the absolute V6 root
// are synthetic before services, provider detection, or GPUI are initialized.
#[gpui::test]
fn tru150_live_link_hello_readiness_drop_and_reconnect(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    if child("tru150_live_link_hello_readiness_drop_and_reconnect") {
        return;
    }
    use crate::local_agent::{Command, Connection, Event, Hello, LocalAgentLink};
    use std::{collections::VecDeque, sync::Mutex};
    use tokio::sync::mpsc;
    #[derive(Default)]
    struct Link {
        hellos: Mutex<Vec<Hello>>,
        connections: Mutex<VecDeque<Connection>>,
    }
    impl LocalAgentLink for Link {
        fn connect(&self, hello: Hello) -> Result<Connection, String> {
            self.hellos.lock().unwrap().push(hello);
            self.connections
                .lock()
                .unwrap()
                .pop_front()
                .ok_or("offline".into())
        }
    }
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let (_chats, _) = open_live_caller(&fixture, &git, cx);
    let (owner, _) = start(&fixture, cx);
    let link = Arc::new(Link::default());
    let mut events = Vec::new();
    let mut outputs = Vec::new();
    for _ in 0..2 {
        let (commands, output) = mpsc::unbounded_channel();
        let (sender, receiver) = mpsc::unbounded_channel();
        link.connections.lock().unwrap().push_back(Connection {
            agent: crate::local_agent::agent_under(&fixture.iced).unwrap(),
            client: Arc::new(crate::remote_client::Offline),
            commands,
            events: receiver,
        });
        events.push(sender);
        outputs.push(output);
    }
    owner.update(cx, |owner, cx| {
        owner.test_replace_agent_link(link.clone(), cx)
    });
    wait_until(cx, |_| !link.hellos.lock().unwrap().is_empty());
    {
        let hellos = link.hellos.lock().unwrap();
        let hello = &hellos[0];
        assert!(hello.task_mcp_url.is_empty());
        assert!(hello.browser_mcp_url.is_empty());
        assert!(hello.task_mcp_token.is_empty());
        assert!(hello.browser_mcp_token.is_empty());
        assert_eq!(hello.app_pid, std::process::id());
        assert!(!hello.app_version.is_empty());
    }
    let uid = uuid::Uuid::new_v4().to_string();
    let registration = Event::Registered {
        acp_binding: None,
        session_uid: uid.clone(),
        agent_chat_id: "agent-handle".into(),
        claude_session_id: None,
        workspace: "FX".into(),
        cwd: git.repo.clone(),
    };
    events[0].send(registration.clone()).unwrap();
    wait_until(cx, |cx| {
        cx.executor().advance_clock(Duration::from_millis(20));
        matches!(outputs[0].try_recv(), Ok(Command::Ack { .. }))
    });
    assert!(owner.read_with(cx, |owner, cx| owner.test_caller_admission(&uid, None, cx).is_err()));
    events[0].send(Event::ReplayDone { task_host_error: String::new(), link_generation: String::new(),}).unwrap();
    wait_until(cx, |cx| {
        cx.executor().advance_clock(Duration::from_millis(20));
        matches!(outputs[0].try_recv(), Ok(Command::Ready))
    });
    assert!(owner.read_with(cx, |owner, cx| owner.test_caller_admission(&uid, None, cx).is_ok()));
    // A remote stream closes on its runtime thread, while the foreground
    // receiver is parked. Its sender must not retain a GPUI task waker.
    let disconnected = events.remove(0);
    std::thread::spawn(move || drop(disconnected)).join().unwrap();
    wait_until(cx, |cx| {
        cx.executor().advance_clock(Duration::from_millis(20));
        owner.read_with(cx, |owner, cx| owner.test_caller_admission(&uid, None, cx).is_err())
    });
    wait_until(cx, |cx| {
        cx.executor().advance_clock(Duration::from_millis(100));
        link.hellos.lock().unwrap().len() >= 2
    });
    events[0].send(registration).unwrap();
    events[0].send(Event::ReplayDone { task_host_error: String::new(), link_generation: String::new(),}).unwrap();
    wait_until(cx, |cx| {
        cx.executor().advance_clock(Duration::from_millis(20));
        matches!(outputs[1].try_recv(), Ok(Command::Ready))
    });
    assert!(owner.read_with(cx, |owner, cx| owner.test_caller_admission(&uid, None, cx).is_ok()));
    events[0]
        .send(Event::Unregistered {
            session_uid: uid.clone(),
        })
        .unwrap();
    wait_until(cx, |cx| {
        cx.executor().advance_clock(Duration::from_millis(20));
        owner.read_with(cx, |owner, cx| owner.test_caller_admission(&uid, None, cx).is_err())
    });
    owner.update(cx, |owner, _| owner.shutdown());
}

#[gpui::test]
fn tru150_terminal_caller_uid_collision_is_rejected(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    if child("tru150_terminal_caller_uid_collision_is_rejected") {
        return;
    }
    use crate::local_agent::{Command, Connection, Event};
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let (_chats, _) = open_live_caller(&fixture, &git, cx);
    let (owner, _) = start(&fixture, cx);
    let uid = uuid::Uuid::new_v4().to_string();
    let (commands, mut output) = tokio::sync::mpsc::unbounded_channel();
    let (_events, receiver) = tokio::sync::mpsc::unbounded_channel();
    owner.update(cx, |owner, cx| {
        owner.host_mut().issue_caller(&uid);
        owner
            .terminal_callers
            .push(gitterm_core::delegation_state::Caller {
                target: gitterm_core::session::Target {
                    tab_id: 12345,
                    session_uid: uid.clone(),
                    task_id: None,
                    task_session_id: None,
                },
                tab: gitterm_core::delegations::CallerTab {
                    session_uid: uid.clone(),
                    chat_session_id: None,
                    workspace: "FX".into(),
                    cwd: git.repo.clone(),
                    remote: false,
                    home: git.root.clone(),
                    repos: vec![git.repo.clone()],
                },
                workspace_uid: 1,
                local_root: Some(git.root.clone()),
            });
        let (generation, _) = owner.agent_connected(
            Connection {
                agent: crate::local_agent::agent_under(&fixture.iced).unwrap(),
                client: Arc::new(crate::remote_client::Offline),
                commands,
                events: receiver,
            },
            cx,
        );
        owner.agent_event(
            generation,
            Event::Registered {
                acp_binding: None,
                session_uid: uid.clone(),
                agent_chat_id: "intruder".into(),
                claude_session_id: None,
                workspace: "FX".into(),
                cwd: git.repo.clone(),
            },
            cx,
        );
        assert!(matches!(output.try_recv().unwrap(), Command::Reject { .. }));
        owner.agent_disconnected(cx);
        assert!(
            owner
                .host()
                .require_issued_caller(Some(&uid), "terminal")
                .is_ok(),
            "agent drop must not revoke terminal authority"
        );
    });
    owner.update(cx, |owner, _| owner.shutdown());
}
