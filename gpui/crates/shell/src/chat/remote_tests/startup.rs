//! Startup ordering and receiver ownership against the synthetic local agent.
use super::*;
use crate::{Shell, local_agent, task_host};
use gpui::{Entity, TestAppContext, VisualTestContext};
use std::collections::VecDeque;

fn startup_shell(
    cx: &mut TestAppContext,
    ready_before_shell: bool,
    saved_handle: bool,
    saved_history: bool,
) -> (
    Fixture,
    Entity<task_host::TaskHostOwner>,
    Entity<Shell>,
    &mut VisualTestContext,
) {
    cx.background_executor.allow_parking();
    cx.update(gpui_component::init);
    let root = tempfile::tempdir_in("/private/tmp").unwrap();
    let state = root.path().join("state");
    let project = root.path().join("project");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    let workspace_uid = "40000000-0000-4000-8000-000000000002";
    let tabs: Vec<_> = (0..if saved_handle { 2 } else { 3 })
        .map(|index| {
            let mut tab = serde_json::json!({
                "dir":project, "session_uid":format!("gpui-102-{}", index + 1),
                "tab_kind":"agent", "agent_config":{"backend":"claude", "model":"default"},
                "agent_local":true,
            });
            if saved_history && (!saved_handle || index == 0) {
                tab["chat_session_id"] = uuid::Uuid::new_v4().to_string().into();
            }
            if saved_handle && index == 0 {
                tab[local_agent::CHAT_ID] = "startup-saved-handle".into();
                tab[local_agent::HOST_WORKSPACE_UID] = workspace_uid.into();
            }
            tab
        })
        .collect();
    let workspace: WorkspaceConfig = serde_json::from_value(serde_json::json!({
        "name":"Startup", "abbrev":"S", "color":"blue", "dir":project,
        "workspace_uid":workspace_uid,
        "guidelines_off":true, "run_chats_in_agent":true, "active_tab":0, "tabs":tabs
    }))
    .unwrap();
    std::fs::write(
        state.join("workspaces.json"),
        serde_json::to_vec(&serde_json::json!({"active_workspace":0, "workspaces":[workspace]}))
            .unwrap(),
    )
    .unwrap();
    let mut saved = crate::preview::tests::guarded_store(&root.path().join("preview"));
    let model = crate::workspace_config::load_iced_workspaces_from(&mut saved, &state);
    let preview = saved.guard.as_ref().unwrap().preview().clone();
    let layout = preview.layout();
    let agent = local_agent::agent_under(root.path()).unwrap();
    let (calls, received) = mpsc::channel();
    let fake = Arc::new(Fake {
        config: agent.clone().into(),
        persistent: true,
        calls,
        history: Mutex::new(vec![]),
        history_replay: Mutex::new(None),
        attach_error: Mutex::new(None),
        running: Mutex::new(None),
        local_opens: Mutex::new(vec![]),
    });
    let lock = Arc::new(task_host::HostLock::acquire(&state).unwrap());
    let store = gitterm_core::desktop_store::DesktopStore::with_lock(lock.clone()).unwrap();
    let services = Arc::new(
        gitterm_core::preview::service::ServiceContext::production(&state, "startup-fixture")
            .unwrap()
            .for_gpui_live(),
    );
    let host = cx.update(|cx| {
        cx.set_global(crate::workspace_config::LiveWorkspaces(store.clone()));
        let (sender, receiver) = gitterm_core::task_commands::runtime::command_channel();
        let host = task_host::TaskHostOwner::start_live_for_test(
            task_host::HostConfig {
                roots: preview.clone(),
                iced_config: state,
                ingress: task_host::Ingress::Channel(sender, receiver),
            },
            lock,
            services.clone(),
            cx,
        )
        .unwrap();

        cx.set_global(task_host::GpuiTaskHost(host.clone()));
        policy::install_live((*services).clone(), cx).unwrap();
        host
    });
    if ready_before_shell {
        publish_ready(&host, &agent, Arc::new(Client(fake.clone())), cx);
    }
    let (shell, cx) = cx.add_window_view(|window, cx| {
        let owner = cx.new(|cx| crate::WorkspaceOwner::new(model, Some(saved), cx));
        Shell::with_owner(
            std::rc::Rc::new(crate::data::LocalData(owner.clone())),
            owner,
            &layout,
            true,
            window,
            cx,
        )
        .unwrap()
    });
    let shutdown = shell.read_with(cx, |s, cx| s.owner.read(cx).chat_shutdown.clone());
    let f = Fixture {
        _root: root,
        preview,
        workspace,
        agent,
        fake,
        calls: received,
        shutdown,
        store,
    };
    (f, host, shell, cx)
}

struct FixtureLinkCommands {
    _receiver: channel::UnboundedReceiver<local_agent::Command>,
}

impl gpui::Global for FixtureLinkCommands {}

fn publish_ready(
    host: &Entity<task_host::TaskHostOwner>,
    agent: &RemoteAgentConfig,
    client: Arc<dyn crate::remote_client::RemoteClient>,
    cx: &mut impl gpui::AppContext,
) {
    let (commands, mut output) = channel::unbounded_channel();
    let (_events, events) = channel::unbounded_channel();
    host.update(cx, |host, cx| {
        let (generation, _) = host.agent_connected(
            local_agent::Connection {
                agent: agent.clone(),
                client,
                commands,
                events,
            },
            cx,
        );
        host.agent_event(
            generation,
            local_agent::Event::ReplayDone {
                task_host_error: String::new(),
                link_generation: String::new(),
            },
            cx,
        );
        assert_eq!(output.try_recv().unwrap(), local_agent::Command::Ready);
        cx.set_global(FixtureLinkCommands { _receiver: output });
    });
}

fn startup(cx: &mut TestAppContext, ready_before_shell: bool) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, host, shell, cx) = startup_shell(cx, ready_before_shell, false, true);
    if !ready_before_shell {
        assert!(f.fake.local_opens.lock().unwrap().is_empty());
        publish_ready(&host, &f.agent, Arc::new(Client(f.fake.clone())), cx);
    }
    let mut streams = vec![call(&f, cx)];
    assert!(
        f.calls.try_recv().is_err(),
        "background tabs do not open runtimes"
    );
    let background = shell.read_with(cx, |shell, cx| {
        shell
            .active(cx)
            .sessions
            .iter()
            .skip(1)
            .map(|session| session.id)
            .collect::<Vec<_>>()
    });
    for id in background {
        shell.update_in(cx, |shell, window, cx| {
            shell.select_session_id(id, window, cx);
        });
        streams.push(call(&f, cx));
    }

    let mut starts: Vec<_> = streams
        .iter()
        .map(|stream| {
            let ClaudeChatOpen::Start { start_json } = &stream.open else {
                panic!("saved tab must start with resume");
            };
            serde_json::from_str::<serde_json::Value>(start_json).unwrap()["resume"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    let mut expected: Vec<_> = f
        .workspace
        .tabs
        .iter()
        .map(|t| t.chat_session_id.clone().unwrap())
        .collect();
    starts.sort();
    expected.sort();
    assert_eq!(starts, expected);
    let panes: Vec<Entity<ChatPane>> = shell.read_with(cx, |s, cx| {
        assert!(
            s.owner.read(cx).error.is_none(),
            "{:?}",
            s.owner.read(cx).error
        );
        s.owner.read(cx).chats.values().cloned().collect()
    });
    assert_eq!(panes.len(), 3);
    // Ready notifications and tab selection can repeat while the first stream
    // is opening. They must preserve its receiver, even before registration.
    let sources: Vec<_> = panes
        .iter()
        .map(|p| p.read_with(cx, |p, _| p.controller.source.clone()))
        .collect();
    publish_ready(&host, &f.agent, Arc::new(Client(f.fake.clone())), cx);
    cx.run_until_parked();
    assert_eq!(*f.fake.local_opens.lock().unwrap(), vec![None; 3]);
    for (pane, source) in panes.iter().zip(sources) {
        pane.read_with(cx, |p, _| assert_eq!(p.controller.source, source));
    }
    for stream in &streams {
        opened(stream, 0, false);
    }
    // An ordinary stream loss is still core's reattach, not another resume start.
    let lost = streams.remove(0);
    drop(lost);
    let reattached = call(&f, cx);
    assert!(matches!(reattached.open, ClaudeChatOpen::Chat { .. }));
    opened(&reattached, 0, false);
    streams.push(reattached);
    assert_eq!(f.fake.local_opens.lock().unwrap().len(), 3);
    for pane in panes {
        pane.update(cx, |p, cx| p.close(cx));
    }
    drop(streams);
    f.shutdown.drain().unwrap();
}

#[gpui::test]
fn tru150_startup_ready_before_shell_starts_once_per_selected_tab(cx: &mut TestAppContext) {
    startup(cx, true);
}

#[gpui::test]
fn tru150_startup_ready_after_shell_starts_once_per_selected_tab(cx: &mut TestAppContext) {
    startup(cx, false);
}

#[gpui::test]
fn tru150_startup_history_and_selection_keep_one_receiver(cx: &mut TestAppContext) {
    let f = Fixture::new(cx, true);
    let mut tab = resume::tab(
        std::path::Path::new(&f.workspace.dir),
        "startup-overlap".into(),
        Some(uuid::Uuid::new_v4().to_string()),
    );
    tab.extra.insert(local_agent::TAB_FLAG.into(), true.into());
    tab.extra
        .insert(local_agent::CHAT_ID.into(), "startup-handle".into());
    let (pane, cx) = cx.add_window_view(|window, cx| {
        let mut pane = f.saved_pane(tab, window, cx);
        assert!(pane.history_loading);
        // The Ready/selection pass runs before history completes.
        pane.load_saved_history(cx);
        pane
    });
    let stream = call(&f, cx);
    wait(cx, |cx| !pane.read_with(cx, |p, _| p.history_loading));
    assert_eq!(
        *f.fake.local_opens.lock().unwrap(),
        vec![Some("startup-handle".into())]
    );
    opened(&stream, 0, false);
    event(
        &stream,
        HarnessEvent::TextDelta("original receiver".into()),
        1,
        false,
    );
    wait(cx, |cx| {
        pane.read_with(cx, |p, _| {
            p.project_records().iter().any(|r| matches!(
        &r.entry, Entry::Harness(HarnessEvent::TextDelta(text)) if text == "original receiver"
    ))
        })
    });
    // Agent restart/not-found ends the runtime. A later restore is allowed to
    // acquire a new receiver; ownership is not a permanent attached flag.
    event(
        &stream,
        HarnessEvent::ProcessExited { code: None },
        2,
        false,
    );
    wait(cx, |cx| {
        pane.read_with(cx, |p, _| p.controller.runtime.is_none())
    });
    drop(stream);
    pane.update(cx, |p, cx| p.load_saved_history(cx));
    let stream = call(&f, cx);
    assert_eq!(f.fake.local_opens.lock().unwrap().len(), 2);
    assert!(matches!(stream.open, ClaudeChatOpen::Chat { .. }));
    opened(&stream, 0, false);
    pane.update(cx, |p, cx| p.close(cx));
    drop(stream);
    f.shutdown.drain().unwrap();
}

struct StartupHistory {
    fake: Arc<Fake>,
    history_errors: Mutex<VecDeque<crate::remote_client::SavedHistoryError>>,
    reads: Arc<std::sync::atomic::AtomicUsize>,
    open_error: Option<&'static str>,
}

impl crate::remote_client::RemoteClient for StartupHistory {
    fn handshake(&self, remote: &RemoteAgentConfig) -> Result<RemoteAgentHandshake, String> {
        Client(self.fake.clone()).handshake(remote)
    }

    fn list_dir(
        &self,
        _: &RemoteAgentConfig,
        _: String,
    ) -> gitterm_core::remote::source::SourceDirListing {
        unreachable!("startup restores no folders")
    }

    fn list_sessions(
        &self,
        _: &gitterm_core::remote::ssh_sessions::RemoteHostConfig,
    ) -> gitterm_core::remote::ssh_sessions::RemoteSessionsSnapshot {
        unreachable!("startup restores a local chat")
    }

    fn list_phones(
        &self,
        _: &RemoteAgentConfig,
    ) -> Result<Vec<gitterm_core::remote::phone_panel::PairedPhoneInfo>, String> {
        unreachable!("startup does not list phones")
    }

    fn saved_chat_history(
        &self,
        _: &RemoteAgentConfig,
        _: &str,
        _: &[(String, String)],
    ) -> Result<gitterm_core::chat::history::HistoryReplay, crate::remote_client::SavedHistoryError>
    {
        self.reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(error) = self.history_errors.lock().unwrap().pop_front() {
            return Err(error);
        }
        Ok(vec![AgentEvent::Harness(HarnessEvent::TextDelta(
            "saved transcript".into(),
        ))]
        .into())
    }

    fn local_chat_runtime(
        &self,
        remote: &RemoteAgentConfig,
        config: ClaudeSessionConfig,
        start: local_agent::Start,
        attach: Option<String>,
    ) -> Result<(Session, channel::UnboundedReceiver<HarnessEvent>), String> {
        if let Some(reason) = self.open_error {
            return Err(reason.into());
        }
        Client(self.fake.clone()).local_chat_runtime(remote, config, start, attach)
    }
}

fn selected_pane(shell: &Entity<Shell>, cx: &VisualTestContext) -> Entity<ChatPane> {
    shell.read_with(cx, |shell, cx| {
        let pane = shell.active_chat_pane(cx).unwrap();
        let crate::pane::PaneContent::PreviewChat(chat) = &pane.read(cx).content else {
            panic!("saved tab did not mount a live chat");
        };
        chat.clone()
    })
}

fn select_saved_tab(shell: &Entity<Shell>, cx: &mut VisualTestContext) {
    shell.update_in(cx, |shell, window, cx| {
        let id = shell.active(cx).active_session.unwrap();
        shell.select_session_id(id, window, cx);
    });
}

#[gpui::test]
fn tru150_startup_new_ready_during_failed_history_read(cx: &mut TestAppContext) {
    use crate::remote_client::SavedHistoryError;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, host, shell, cx) = startup_shell(cx, false, true, true);
    let pane = selected_pane(&shell, cx);
    let old_reads = Arc::new(AtomicUsize::new(0));
    let new_reads = Arc::new(AtomicUsize::new(0));
    let client = |result: Option<_>, reads| {
        Arc::new(StartupHistory {
            fake: f.fake.clone(),
            history_errors: Mutex::new(result.into_iter().collect()),
            reads,
            open_error: None,
        })
    };
    publish_ready(
        &host,
        &f.agent,
        client(
            Some(SavedHistoryError::Unavailable("agent restarting".into())),
            old_reads.clone(),
        ),
        cx,
    );
    pane.read_with(cx, |pane, _| {
        assert!(pane.history_loading);
        assert!(pane.durable_open_saved, "saved facts already on disk");
    });
    publish_ready(&host, &f.agent, client(None, new_reads.clone()), cx);
    assert_eq!(old_reads.load(Relaxed), 0, "history reply is still pending");
    assert!(pane.read_with(cx, |pane, _| pane.controller.runtime.is_none()));
    cx.run_until_parked();
    assert_eq!(old_reads.load(Relaxed), 1);
    assert_eq!(
        new_reads.load(Relaxed),
        1,
        "the Ready event must retry the read"
    );
    assert_eq!(
        *f.fake.local_opens.lock().unwrap(),
        vec![Some("startup-saved-handle".into())]
    );
    pane.read_with(cx, |pane, _| {
        assert!(pane.resume_error.is_none());
        assert!(pane.controller.runtime.is_some());
        assert_eq!(pane.conversation_events().len(), 1);
    });
    pane.update(cx, |pane, cx| pane.quit_runtime(cx));
}

#[gpui::test]
fn tru150_startup_ready_retries_first_unavailable_attach(cx: &mut TestAppContext) {
    use std::sync::atomic::AtomicUsize;

    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, host, shell, cx) = startup_shell(cx, false, true, true);
    let pane = selected_pane(&shell, cx);
    let provider_id = pane.read_with(cx, |pane, _| pane.saved.session_id.clone().unwrap());
    let (release, gate) = mpsc::channel();
    *f.fake.attach_error.lock().unwrap() = Some((
        gate,
        rpc_failed("attach", tonic::Status::unavailable("agent restarting")),
    ));
    let client = Arc::new(StartupHistory {
        fake: f.fake.clone(),
        history_errors: Mutex::default(),
        reads: Arc::new(AtomicUsize::new(0)),
        open_error: None,
    });
    publish_ready(&host, &f.agent, client.clone(), cx);
    cx.run_until_parked();
    assert!(pane.read_with(cx, |pane, _| !pane.history_loading));
    pane.update_in(cx, |pane, window, cx| pane.focus_composer(window, cx));
    cx.simulate_input("keep this draft");
    cx.simulate_keystrokes("enter");
    // Publish Ready while the first runtime still owns the pane, before its
    // rejection can be handled on the foreground executor.
    assert!(pane.read_with(cx, |pane, _| pane.controller.runtime.is_some()));
    publish_ready(&host, &f.agent, client, cx);
    release.send(()).unwrap();
    wait(cx, |cx| {
        pane.read_with(cx, |pane, _| {
            pane.controller.runtime.is_none() || f.fake.local_opens.lock().unwrap().len() > 1
        })
    });
    assert_eq!(
        *f.fake.local_opens.lock().unwrap(),
        vec![Some("startup-saved-handle".into()); 2]
    );
    let mut stream = call(&f, cx);
    assert!(matches!(
        stream.open,
        ClaudeChatOpen::Chat {
            ref chat_id,
            after_seq: None,
        } if chat_id == "startup-saved-handle"
    ));
    stream
        .frames
        .send(Ok(ClaudeChatFrame::Opened(ClaudeChatOpened {
            runtime_generation: None,
            chat_id: "startup-saved-handle".into(),
            attached: true,
            claude_session_id: provider_id.clone(),
            head_seq: 0,
            gap: false,
            read_only_reason: None,
        })))
        .unwrap();
    event(
        &stream,
        HarnessEvent::Ready {
            session_id: Some(provider_id),
            permission_mode: None,
            models: vec![],
            modes: vec![],
            commands: vec![],
        },
        1,
        false,
    );
    wait(cx, |cx| pane.read_with(cx, |pane, _| pane.controller.ready));
    assert!(
        stream.commands.try_recv().is_err(),
        "retry did not resend the draft"
    );
    pane.update_in(cx, |pane, window, cx| pane.focus_composer(window, cx));
    cx.simulate_keystrokes("enter");
    let prompt = receive_command(&mut stream, cx);
    assert_eq!(prompt["data"]["text"], "keep this draft");
    assert!(stream.commands.try_recv().is_err());
    pane.update(cx, |pane, cx| pane.quit_runtime(cx));
    drop(stream);
}

#[gpui::test]
fn tru150_startup_attach_uses_ready_link_after_durable_receipt(cx: &mut TestAppContext) {
    use std::sync::atomic::AtomicUsize;

    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, host, shell, cx) = startup_shell(cx, false, true, false);
    let pane = selected_pane(&shell, cx);
    // Hold admission at the real workspace store receipt.
    pane.update(cx, |pane, _| pane.durable_open_saved = false);
    let client = |open_error| {
        Arc::new(StartupHistory {
            fake: f.fake.clone(),
            history_errors: Mutex::default(),
            reads: Arc::new(AtomicUsize::new(0)),
            open_error,
        })
    };
    publish_ready(
        &host,
        &f.agent,
        client(Some("original agent link closed")),
        cx,
    );
    pane.read_with(cx, |pane, _| {
        assert!(pane.durable_open_save.is_some());
        assert!(pane.attach_after_save);
        assert!(pane.controller.runtime.is_none());
    });
    publish_ready(&host, &f.agent, client(None), cx);
    assert!(!pane.read_with(cx, |pane, _| pane.durable_open_saved));
    cx.run_until_parked();
    pane.read_with(cx, |pane, _| {
        assert!(pane.durable_open_saved);
        assert!(pane.controller.runtime.is_some(), "{:?}", pane.resume_error);
    });
    assert_eq!(
        *f.fake.local_opens.lock().unwrap(),
        vec![Some("startup-saved-handle".into())]
    );
    pane.update(cx, |pane, cx| pane.quit_runtime(cx));
}

#[gpui::test]
fn tru150_startup_failed_history_retries_on_replacement_ready(cx: &mut TestAppContext) {
    use crate::remote_client::SavedHistoryError;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, host, shell, cx) = startup_shell(cx, false, true, true);
    let pane = selected_pane(&shell, cx);
    let old_reads = Arc::new(AtomicUsize::new(0));
    let new_reads = Arc::new(AtomicUsize::new(0));
    let client = |history_error: Option<_>, reads| {
        Arc::new(StartupHistory {
            fake: f.fake.clone(),
            history_errors: Mutex::new(history_error.into_iter().collect()),
            reads,
            open_error: None,
        })
    };
    publish_ready(
        &host,
        &f.agent,
        client(
            Some(SavedHistoryError::Failed("saved session missing".into())),
            old_reads.clone(),
        ),
        cx,
    );
    cx.run_until_parked();
    pane.read_with(cx, |pane, _| {
        assert_eq!(pane.resume_error.as_deref(), Some("saved session missing"));
        assert!(pane.controller.runtime.is_none());
    });
    // The same publication can cause the observer to run again. Keep its identity.
    cx.update(|_, cx| {
        let same = cx.global::<local_agent::Access>().clone();
        cx.set_global(same);
    });
    cx.run_until_parked();
    assert_eq!(old_reads.load(Relaxed), 1);
    assert!(f.fake.local_opens.lock().unwrap().is_empty());

    publish_ready(&host, &f.agent, client(None, new_reads.clone()), cx);
    cx.run_until_parked();
    assert_eq!(old_reads.load(Relaxed), 1);
    assert_eq!(new_reads.load(Relaxed), 1);
    assert_eq!(
        *f.fake.local_opens.lock().unwrap(),
        vec![Some("startup-saved-handle".into())]
    );
    pane.read_with(cx, |pane, _| {
        assert!(pane.resume_error.is_none());
        assert!(pane.controller.runtime.is_some());
    });
    pane.update(cx, |pane, cx| pane.quit_runtime(cx));
}

#[gpui::test]
fn tru150_startup_selection_can_retry_history_on_the_same_link(cx: &mut TestAppContext) {
    use crate::remote_client::SavedHistoryError;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, host, shell, cx) = startup_shell(cx, false, true, true);
    let pane = selected_pane(&shell, cx);
    let reads = Arc::new(AtomicUsize::new(0));
    let client = Arc::new(StartupHistory {
        fake: f.fake.clone(),
        history_errors: Mutex::new(VecDeque::from([SavedHistoryError::Failed(
            "saved session missing".into(),
        )])),
        reads: reads.clone(),
        open_error: None,
    });
    publish_ready(&host, &f.agent, client, cx);
    cx.run_until_parked();
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(
        reads.load(Relaxed),
        1,
        "no automatic retry on the same link"
    );
    assert!(f.fake.local_opens.lock().unwrap().is_empty());

    select_saved_tab(&shell, cx);
    cx.run_until_parked();
    assert_eq!(reads.load(Relaxed), 2);
    assert_eq!(
        *f.fake.local_opens.lock().unwrap(),
        vec![Some("startup-saved-handle".into())]
    );
    pane.update(cx, |pane, cx| pane.quit_runtime(cx));
}

fn unavailable_history(f: &Fixture, failures: usize) -> Arc<StartupHistory> {
    use crate::remote_client::SavedHistoryError;
    Arc::new(StartupHistory {
        fake: f.fake.clone(),
        history_errors: Mutex::new(
            (0..failures)
                .map(|_| SavedHistoryError::Unavailable("temporary history outage".into()))
                .collect(),
        ),
        reads: Arc::default(),
        open_error: None,
    })
}

#[gpui::test]
fn tru150_startup_same_ready_history_retry_attaches_once(cx: &mut TestAppContext) {
    use std::sync::atomic::Ordering::Relaxed;
    use std::time::Duration;

    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, host, shell, cx) = startup_shell(cx, false, true, true);
    let pane = selected_pane(&shell, cx);
    let client = unavailable_history(&f, 1);
    publish_ready(&host, &f.agent, client.clone(), cx);
    cx.run_until_parked();
    assert_eq!(client.reads.load(Relaxed), 1);
    assert!(f.fake.local_opens.lock().unwrap().is_empty());

    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(client.reads.load(Relaxed), 2);
    assert_eq!(
        *f.fake.local_opens.lock().unwrap(),
        vec![Some("startup-saved-handle".into())]
    );
    pane.read_with(cx, |pane, _| {
        assert!(pane.controller.runtime.is_some());
        assert!(pane.resume_error.is_none());
    });
    pane.update(cx, |pane, cx| pane.quit_runtime(cx));
}

#[gpui::test]
fn tru150_startup_same_ready_history_retry_is_bounded(cx: &mut TestAppContext) {
    use std::sync::atomic::Ordering::Relaxed;
    use std::time::Duration;

    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, host, shell, cx) = startup_shell(cx, false, true, true);
    let pane = selected_pane(&shell, cx);
    let client = unavailable_history(&f, 2);
    publish_ready(&host, &f.agent, client.clone(), cx);
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(30));
    cx.run_until_parked();

    assert_eq!(client.reads.load(Relaxed), 2);
    assert!(f.fake.local_opens.lock().unwrap().is_empty());
    pane.read_with(cx, |pane, _| {
        assert!(pane.controller.runtime.is_none());
        assert_eq!(
            pane.resume_error.as_deref(),
            Some("temporary history outage")
        );
        assert!(!pane.history_loading);
    });
}

#[gpui::test]
fn tru150_startup_tab_switch_cancels_same_ready_history_retry(cx: &mut TestAppContext) {
    use std::sync::atomic::Ordering::Relaxed;
    use std::time::Duration;

    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, host, shell, cx) = startup_shell(cx, false, true, true);
    let pane = selected_pane(&shell, cx);
    let client = unavailable_history(&f, 1);
    publish_ready(&host, &f.agent, client.clone(), cx);
    cx.run_until_parked();
    let first = shell.update_in(cx, |shell, window, cx| {
        let state = shell.active(cx);
        let first = state.active_session.unwrap();
        let second = state
            .sessions
            .iter()
            .find(|session| session.id != first)
            .unwrap()
            .id;
        shell.select_session_id(second, window, cx);
        first
    });
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    assert_eq!(client.reads.load(Relaxed), 1);
    assert!(f.fake.local_opens.lock().unwrap().is_empty());
    pane.read_with(cx, |pane, _| assert!(!pane.history_loading));
    shell.update_in(cx, |shell, window, cx| {
        shell.select_session_id(first, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(client.reads.load(Relaxed), 2);
    assert_eq!(
        *f.fake.local_opens.lock().unwrap(),
        vec![Some("startup-saved-handle".into())]
    );
    pane.update(cx, |pane, cx| pane.quit_runtime(cx));
}

#[gpui::test]
fn tru150_startup_replacement_ready_cancels_same_ready_history_retry(cx: &mut TestAppContext) {
    use std::sync::atomic::Ordering::Relaxed;
    use std::time::Duration;

    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, host, shell, cx) = startup_shell(cx, false, true, true);
    let pane = selected_pane(&shell, cx);
    let old = unavailable_history(&f, 1);
    let new = unavailable_history(&f, 0);
    publish_ready(&host, &f.agent, old.clone(), cx);
    cx.run_until_parked();
    publish_ready(&host, &f.agent, new.clone(), cx);
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    assert_eq!(old.reads.load(Relaxed), 1);
    assert_eq!(new.reads.load(Relaxed), 1);
    assert_eq!(
        *f.fake.local_opens.lock().unwrap(),
        vec![Some("startup-saved-handle".into())]
    );
    pane.update(cx, |pane, cx| pane.quit_runtime(cx));
}

#[gpui::test]
fn tru150_startup_hide_cancels_history_retry_after_attach_starts(cx: &mut TestAppContext) {
    use std::sync::atomic::Ordering::Relaxed;
    use std::time::Duration;

    let _cleanup = crate::test_app::Cleanup::new(cx);
    let (f, host, shell, cx) = startup_shell(cx, false, true, true);
    let pane = selected_pane(&shell, cx);
    let client = unavailable_history(&f, 1);
    publish_ready(&host, &f.agent, client.clone(), cx);
    cx.run_until_parked();
    assert_eq!(client.reads.load(Relaxed), 1);

    pane.update(cx, |pane, cx| {
        assert!(pane.history_loading);
        assert!(pane.controller.runtime.is_none());
        pane.attach_running_remote(cx);
        assert!(pane.controller.runtime.is_some());
        pane.set_chat_visible(false, cx);
    });
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(client.reads.load(Relaxed), 1);
    pane.read_with(cx, |pane, _| assert!(!pane.history_loading));

    pane.update(cx, |pane, cx| {
        pane.set_chat_visible(true, cx);
        pane.select_saved_history(cx);
    });
    cx.run_until_parked();
    assert_eq!(client.reads.load(Relaxed), 2);
    assert_eq!(
        *f.fake.local_opens.lock().unwrap(),
        vec![Some("startup-saved-handle".into())]
    );
    pane.update(cx, |pane, cx| pane.quit_runtime(cx));
}
