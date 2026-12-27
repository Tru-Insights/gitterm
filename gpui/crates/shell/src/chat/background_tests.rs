//! Each acceptance case executes only against synthetic HOME/state/provider roots.
use super::*;
use gitterm_core::{chat::types::HarnessCommand, preview::service::ServiceContext};
use std::{
    path::Path,
    time::{Duration, Instant},
};

fn isolated(name: &str) -> bool {
    if std::env::var_os("TRU274_BACKGROUND_ROOT").is_some() {
        return false;
    }
    let root = tempfile::tempdir_in("/private/tmp").unwrap();
    for dir in ["home/.claude", "config", "bin", "repo/nested"] {
        std::fs::create_dir_all(root.path().join(dir)).unwrap();
    }
    tests::script(
        &root.path().join("bin"),
        "claude",
        include_str!("background_fake.py"),
    );
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("chat::background_tests::{name}"),
            "--nocapture",
        ])
        .env_clear()
        .env(
            "GITTERM_V6_FIXTURE_AGENT",
            super::agent_fixture::fixture_binary(),
        )
        .env("TRU274_BACKGROUND_ROOT", root.path())
        .env("HOME", root.path().join("home"))
        .env("GITTERM_V6_CONFIG_DIR", root.path().join("config"))
        .env("GITTERM_GPUI_CONFIG_DIR", root.path().join("preview"))
        .env("CLAUDE_CONFIG_DIR", root.path().join("home/.claude"))
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", root.path().join("bin").display()),
        )
        .env("TMPDIR", root.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    true
}
fn root() -> PathBuf {
    std::env::var_os("TRU274_BACKGROUND_ROOT").unwrap().into()
}
fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("/usr/bin/git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().into()
}
fn repo() -> PathBuf {
    let repo = root().join("repo");
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("file.txt"), "base\n").unwrap();
    git(&repo, &["add", "file.txt"]);
    git(&repo, &["commit", "-qm", "fixture"]);
    repo
}
fn executor() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}
fn roots() -> gitterm_core::turn_snapshots::SnapshotRoots {
    gitterm_core::turn_snapshots::SnapshotRoots::new(root().join("config/turn-snapshots"), root())
        .unwrap()
}

#[test]
fn row14_live_claude_records_each_turn_for_review() {
    if isolated("row14_live_claude_records_each_turn_for_review") {
        return;
    }
    let repo = repo();
    let services = ServiceContext::production(&root().join("config"), "snapshots").unwrap();
    executor().block_on(async {
        let config = live_config(repo.clone(), &Default::default(), vec![], false);
        let (status, _) = std::sync::mpsc::channel();
        let (mut runtime, mut events) = provider::start_live(
            &services,
            config,
            root().join("preview"),
            "snapshot-caller",
            provider::LiveInstructions {
                workspace_off: true,
                places: None,
                status,
            },
        )
        .unwrap();
        for _ in 0..2 {
            runtime
                .send(HarnessCommand::SendUserMessage("placeholder turn".into()))
                .unwrap();
            loop {
                let event = tokio::time::timeout(Duration::from_secs(10), events.recv())
                    .await
                    .unwrap()
                    .unwrap();
                if matches!(
                    event,
                    RuntimeEvent::Harness(HarnessEvent::TurnCompleted { .. })
                ) {
                    break;
                }
                if let RuntimeEvent::Harness(HarnessEvent::Error(e)) = event {
                    panic!("{e}");
                }
            }
        }
        let mut turns =
            gitterm_core::turn_snapshots::turns(&roots(), &repo, "placeholder-turn-chat")
                .await
                .unwrap();
        turns.sort_by_key(|turn| turn.number);
        assert_eq!(
            turns.len(),
            2,
            "Review must have both turns before the chat closes"
        );
        let store = gitterm_core::turn_snapshots::store_path(&roots(), &repo)
            .await
            .unwrap();
        for (i, turn) in turns.iter().enumerate() {
            let before = git(
                &store,
                &[
                    "show",
                    &format!("{}:file.txt", turn.start.as_ref().unwrap()),
                ],
            );
            let after = git(
                &store,
                &["show", &format!("{}:file.txt", turn.end.as_ref().unwrap())],
            );
            assert_eq!(
                before,
                if i == 0 {
                    "base".to_owned()
                } else {
                    format!("turn {i}")
                }
            );
            assert_eq!(after, format!("turn {}", i + 1));
        }
        runtime.send(HarnessCommand::Shutdown).unwrap();
        runtime.completed().await.unwrap();
    });
}

// Live services, but no worker tick, provider CLI, or terminal launch except the
// explicitly submitted synthetic Claude above. The task host uses loopback ports.
fn shell(
    cx: &mut gpui::TestAppContext,
) -> (
    Entity<crate::Shell>,
    Entity<crate::task_host::TaskHostOwner>,
    &mut gpui::VisualTestContext,
) {
    shell_with_peer(cx, false)
}
fn shell_with_peer(
    cx: &mut gpui::TestAppContext,
    peer: bool,
) -> (
    Entity<crate::Shell>,
    Entity<crate::task_host::TaskHostOwner>,
    &mut gpui::VisualTestContext,
) {
    shell_with_chats(cx, peer, vec![])
}
fn shell_with_chats(
    cx: &mut gpui::TestAppContext,
    peer: bool,
    chats: Vec<String>,
) -> (
    Entity<crate::Shell>,
    Entity<crate::task_host::TaskHostOwner>,
    &mut gpui::VisualTestContext,
) {
    shell_with_catalog_fixture(cx, peer, chats, false, |_| {})
}

fn shell_with_rows(
    cx: &mut gpui::TestAppContext,
    peer: bool,
    chats: Vec<String>,
    edit_tab: impl FnOnce(&mut serde_json::Value),
) -> (
    Entity<crate::Shell>,
    Entity<crate::task_host::TaskHostOwner>,
    &mut gpui::VisualTestContext,
) {
    shell_with_catalog_fixture(cx, peer, chats, false, |path| {
        edit_catalog(path, |file| edit_tab(&mut file["workspaces"][0]["tabs"][0]));
    })
}

fn shell_with_catalog_fixture(
    cx: &mut gpui::TestAppContext,
    peer: bool,
    chats: Vec<String>,
    owner_catalog: bool,
    edit: impl FnOnce(&Path),
) -> (
    Entity<crate::Shell>,
    Entity<crate::task_host::TaskHostOwner>,
    &mut gpui::VisualTestContext,
) {
    cx.background_executor.allow_parking();
    cx.update(gpui_component::init);
    let base = root();
    let config = base.join("config");
    let repo = base.join("repo");
    std::fs::write(config.join("workspaces.json"), serde_json::json!({"active_workspace":0,"workspaces":[{"name":"Placeholder","abbrev":"P","color":"blue","dir":repo,"workspace_uid":"50000000-0000-4000-8000-000000000001","chats":chats,"tabs":[{"dir":repo.join("nested"),"repo_dir":repo,"tab_kind":"agent","session_uid":"gpui-500-1","agent_config":{"backend":"claude","model":"default","permission_mode":"default"}}]}]}).to_string()).unwrap();
    if peer {
        let path = config.join("workspaces.json");
        let mut file: gitterm_core::workspace_config::WorkspacesFile =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let mut peer = file.workspaces[0].clone();
        peer.name = "Peer".into();
        peer.workspace_uid = Some("50000000-0000-4000-8000-000000000002".into());
        peer.tabs[0].session_uid = Some("gpui-500-2".into());
        file.workspaces.push(peer);
        std::fs::write(path, serde_json::to_vec(&file).unwrap()).unwrap();
    }
    edit(&config.join("workspaces.json"));
    std::fs::create_dir_all(base.join("home/.local/bin")).unwrap();
    std::fs::copy(base.join("bin/claude"), base.join("home/.local/bin/claude")).unwrap();
    let agent = super::agent_fixture::AgentFixture::start(&base.join("home"), &config, &base);
    let agent_config = agent.config.clone();
    let agent_store =
        owner_catalog.then(|| agent.connect_desktop(&config, &base.join("presentation")));
    cx.update(|cx| cx.set_global(super::agent_fixture::AgentFixtureOwner { _process: agent }));
    let preview = Arc::new(
        gitterm_core::preview::Preview::validate(
            &base.join("preview"),
            gitterm_core::preview::ProtectedRoots::new(&base.join("home"), [config.clone()])
                .unwrap(),
        )
        .unwrap(),
    );
    let lock = Arc::new(crate::task_host::HostLock::acquire(&config).unwrap());
    let services = Arc::new(
        ServiceContext::production(&config, "background-fixture")
            .unwrap()
            .for_gpui_live(),
    );
    let desktop = agent_store.unwrap_or_else(|| {
        gitterm_core::desktop_store::DesktopStore::with_lock(lock.clone()).unwrap()
    });
    let (sender, receiver) = gitterm_core::task_commands::runtime::command_channel();
    let host = cx.update(|cx| {
        cx.set_global(crate::workspace_config::LiveWorkspaces(desktop));
        let host = crate::task_host::TaskHostOwner::start_live_for_test(
            crate::task_host::HostConfig {
                roots: preview,
                iced_config: config.clone(),
                ingress: crate::task_host::Ingress::Channel(sender, receiver),
            },
            lock,
            services.clone(),
            cx,
        )
        .unwrap();

        cx.set_global(crate::task_host::GpuiTaskHost(host.clone()));
        policy::install_live((*services).clone(), cx).unwrap();
        host
    });
    let mut store = crate::preview::tests::guarded_store(&base.join("preview"));
    let model = crate::workspace_config::load_iced_workspaces_from(&mut store, &config);
    let (shell, cx) = cx.add_window_view(|window, cx| {
        let owner = cx.new(|cx| crate::WorkspaceOwner::new(model, Some(store), cx));
        crate::Shell::with_owner(
            Rc::new(crate::data::LocalData(owner.clone())),
            owner,
            &base.join("preview"),
            true,
            window,
            cx,
        )
        .unwrap()
    });
    let find_backend = crate::remote_client::fixture_backend(agent_config.clone());
    cx.update(|_, cx| cx.set_global(crate::find_sidebar::search::ExactAccess(Ok(find_backend))));
    host.update(cx, |host, cx| {
        host.start_fixture_agent_link(agent_config, cx)
    });
    wait(cx, |cx| {
        cx.update(|_, cx| crate::local_agent::ready_binding(cx).is_some())
    });
    (shell, host, cx)
}
fn edit_catalog(path: &Path, edit: impl FnOnce(&mut serde_json::Value)) {
    let mut file = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    edit(&mut file);
    std::fs::write(path, serde_json::to_vec(&file).unwrap()).unwrap();
}

fn active(shell: &Entity<crate::Shell>, cx: &mut gpui::VisualTestContext) -> Entity<ChatPane> {
    shell.read_with(cx, |shell, cx| {
        let pane = shell.active_chat_pane(cx).unwrap();
        let crate::pane::PaneContent::PreviewChat(chat) = &pane.read(cx).content else {
            panic!("not a native chat")
        };
        chat.clone()
    })
}
fn wait(
    cx: &mut gpui::VisualTestContext,
    mut done: impl FnMut(&mut gpui::VisualTestContext) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        cx.run_until_parked();
        if done(cx) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "background effect did not arrive"
        );
        std::thread::sleep(Duration::from_millis(10));
        cx.executor().advance_clock(Duration::from_millis(10));
    }
}

#[gpui::test]
fn tru274_first_provider_ack_confirms_mounted_live_chat(cx: &mut gpui::TestAppContext) {
    if isolated("tru274_first_provider_ack_confirms_mounted_live_chat") {
        return;
    }
    let _cleanup = crate::test_app::Cleanup::new(cx);
    repo();
    // Install Live before Shell startup so its ordinary mount_live_chat path
    // restores the unsent tab; no direct confirmation or runtime injection.
    let (shell, _host, cx) = shell_with_chats(cx, false, vec!["earlier-chat".into()]);
    let pane = active(&shell, cx);
    let claim = pane.read_with(cx, |pane, _| {
        assert!(pane.controller.live);
        assert!(pane.saved.session_id.is_none());
        assert!(pane.controller.runtime.is_none());
        assert!(pane.persisted_id.is_none());
        pane.live_claim.clone().unwrap()
    });
    let view = pane.read_with(cx, |pane, _| pane.view.clone());
    let callback = ChatPane::intent_callback(pane.downgrade());
    for turn in 1..=2 {
        view.update(cx, |_, cx| {
            assert_eq!(
                callback(
                    ChatIntent::Send {
                        text: format!("placeholder turn {turn}"),
                        images: vec![],
                    },
                    cx,
                )
                .state,
                gitterm_gpui_chat::adapter::ReceiptState::ChannelAccepted
            );
        });
        wait(cx, |cx| {
            pane.read_with(cx, |pane, cx| {
                pane.saved.session_id.as_deref() == Some("placeholder-turn-chat")
                    && pane.user_prompts().len() == turn
                    && !pane.is_working(cx)
            })
        });
        pane.read_with(cx, |pane, _| {
            assert!(pane.resume_error.is_none(), "{:?}", pane.resume_error);
            assert!(Arc::ptr_eq(&claim, pane.live_claim.as_ref().unwrap()));
            assert_eq!(pane.persisted_id.as_deref(), Some("placeholder-turn-chat"));
            pane.shutdown.drain().unwrap();
        });
    }
    let file: gitterm_core::workspace_config::WorkspacesFile =
        serde_json::from_slice(&std::fs::read(root().join("config/workspaces.json")).unwrap())
            .unwrap();
    assert_eq!(file.workspaces[0].tabs.len(), 1);
    assert_eq!(
        file.workspaces[0].tabs[0].session_uid.as_deref(),
        Some("gpui-500-1")
    );
    assert_eq!(
        file.workspaces[0].tabs[0].chat_session_id.as_deref(),
        Some("placeholder-turn-chat")
    );
    assert_eq!(
        file.workspaces[0].chats,
        ["earlier-chat", "placeholder-turn-chat"]
    );
    shell.read_with(cx, |shell, cx| {
        assert_eq!(&shell.owner.read(cx).chats["gpui-500-1"], &pane);
        assert!(shell.owner.read(cx).error.is_none());
    });
    pane.update(cx, |pane, cx| pane.close(cx));
}

#[gpui::test]
fn first_live_send_waits_for_durable_save_then_dispatches(cx: &mut gpui::TestAppContext) {
    if isolated("first_live_send_waits_for_durable_save_then_dispatches") {
        return;
    }
    let _cleanup = crate::test_app::Cleanup::new(cx);
    repo();
    let (shell, _host, cx) = shell(cx);
    let pane = active(&shell, cx);
    pane.update(cx, |pane, cx| {
        pane.durable_open_saved = false;
        let receipt = pane.submit_prompt("Send while saving".into(), cx);
        assert_eq!(
            receipt.state,
            gitterm_gpui_chat::adapter::ReceiptState::ChannelAccepted
        );
        assert!(pane.send_after_save.is_some());
        assert!(pane.controller.runtime.is_none());
    });
    wait(cx, |cx| {
        pane.read_with(cx, |pane, cx| {
            pane.user_prompts().len() == 1 && !pane.is_working(cx)
        })
    });
    pane.update(cx, |pane, cx| {
        assert!(pane.durable_open_saved);
        assert!(pane.send_after_save.is_none());
        assert!(pane.close(cx));
    });
}

#[gpui::test]
fn row26_exit_preserves_history_and_resumes_owned_chat(cx: &mut gpui::TestAppContext) {
    if isolated("row26_exit_preserves_history_and_resumes_owned_chat") {
        return;
    }
    let _cleanup = crate::test_app::Cleanup::new(cx);
    repo();
    let (shell, _host, cx) = shell(cx);
    let pane = active(&shell, cx);
    let callback = ChatPane::intent_callback(pane.downgrade());
    let view = pane.read_with(cx, |pane, _| pane.view.clone());
    // A real send runs while ChatView is borrowed by the composer callback.
    view.update(cx, |_, cx| {
        assert_eq!(
            callback(
                ChatIntent::Send {
                    text: "exit after turn".into(),
                    images: vec![]
                },
                cx
            )
            .state,
            gitterm_gpui_chat::adapter::ReceiptState::ChannelAccepted
        )
    });
    wait(cx, |cx| {
        pane.read_with(cx, |p, _| {
            p.saved.session_id.is_some() && p.controller.runtime.is_none()
        })
    });
    cx.update(|w, cx| w.draw(cx).clear(cx));
    assert!(
        cx.debug_bounds("chat-read-only-note").is_none(),
        "Exited Live Claude must keep an editable composer"
    );
    let cwd = pane.read_with(cx, |p, _| p.cwd().to_path_buf());
    let old = pane.read_with(cx, |p, _| p.runtime_source());
    let uid = pane.read_with(cx, |p, _| p.saved.uid.clone());
    view.update(cx, |_, cx| {
        assert_eq!(
            callback(
                ChatIntent::Send {
                    text: "next turn".into(),
                    images: vec![]
                },
                cx
            )
            .state,
            gitterm_gpui_chat::adapter::ReceiptState::ChannelAccepted
        );
    });
    wait(cx, |cx| {
        pane.read_with(cx, |p, cx| p.user_prompts().len() == 2 && !p.is_working(cx))
    });
    assert_eq!(std::fs::read_to_string(cwd.join("counter")).unwrap(), "2");
    pane.update(cx, |pane, cx| {
        assert!(pane.resume_error.is_none(), "{:?}", pane.resume_error);
        assert_eq!(pane.saved.uid, uid);
        assert_eq!(
            pane.saved.session_id.as_deref(),
            Some("placeholder-turn-chat")
        );
        assert_ne!(old, pane.runtime_source());
        pane.receive_runtime_event(
            &old,
            RuntimeEvent::Harness(HarnessEvent::TextDelta("stale".into())),
            cx,
        );
        assert!(!pane.controller.adapter.state().conversation.iter().any(|event| {
            matches!(event, AgentEvent::Harness(HarnessEvent::TextDelta(text)) if text == "stale")
        }));
    });
    pane.update(cx, |pane, cx| pane.stop_agent_chat(cx));
    wait(cx, |cx| {
        pane.read_with(cx, |pane, _| pane.controller.runtime.is_none())
    });
    pane.update(cx, |pane, cx| {
        assert_eq!(
            pane.submit_prompt("Continue after Stop".into(), cx).state,
            gitterm_gpui_chat::adapter::ReceiptState::ChannelAccepted
        );
    });
    wait(cx, |cx| {
        pane.read_with(cx, |pane, cx| {
            pane.user_prompts().len() == 3 && !pane.is_working(cx)
        })
    });
    assert_eq!(std::fs::read_to_string(cwd.join("counter")).unwrap(), "3");
    pane.update(cx, |pane, cx| pane.close(cx));
}

#[gpui::test]
fn row24_first_turn_updates_title_without_selecting_chat(cx: &mut gpui::TestAppContext) {
    if isolated("row24_first_turn_updates_title_without_selecting_chat") {
        return;
    }
    let _cleanup = crate::test_app::Cleanup::new(cx);
    repo();
    let (shell, _host, cx) = shell(cx);
    let pane = active(&shell, cx);
    pane.update(cx, |pane, cx| {
        assert_eq!(
            pane.submit_prompt("first turn".into(), cx).state,
            gitterm_gpui_chat::adapter::ReceiptState::ChannelAccepted
        )
    });
    wait(cx, |cx| {
        shell.read_with(cx, |shell, cx| {
            shell
                .active(cx)
                .sessions
                .iter()
                .any(|s| s.title == "Placeholder first-turn title")
        })
    });
    pane.update(cx, |pane, cx| pane.close(cx));
}

#[gpui::test]
fn ev216_new_chat_inherits_active_tab_directory(cx: &mut gpui::TestAppContext) {
    if isolated("ev216_new_chat_inherits_active_tab_directory") {
        return;
    }
    let _cleanup = crate::test_app::Cleanup::new(cx);
    repo();
    let (shell, _host, cx) = shell(cx);
    shell.update(cx, |shell, cx| {
        let active = shell.active_chat_pane(cx).unwrap();
        active.update(cx, |pane, _| {
            pane.terminal_saved_dir = Some(root().join("repo/nested"))
        });
        assert_eq!(
            shell.session_working_directory(shell.active_workspace(cx).unwrap(), cx),
            Some(root().join("repo/nested"))
        );
    });
    shell.update_in(cx, |shell, window, cx| {
        shell.new_claude_chat(None, window, cx)
    });
    assert_eq!(
        active(&shell, cx).read_with(cx, |p, _| p.cwd().to_path_buf()),
        root().join("repo/nested")
    );
}

#[gpui::test]
fn row16_agent_facts_rpc_preserves_child_links(cx: &mut gpui::TestAppContext) {
    if isolated("row16_agent_facts_rpc_preserves_child_links") {
        return;
    }
    use gitterm_core::{
        chat_facts::{ChatChild, ChatFacts, ChildKind},
        remote::client::{ChatFactId, HostAction, PrWatchAction},
        work::pr_watch::Command,
    };
    let _cleanup = crate::test_app::Cleanup::new(cx);
    repo();
    let (shell, _host, cx) = shell(cx);
    let agent = cx.read(|cx| {
        let fixture = &cx
            .global::<super::agent_fixture::AgentFixtureOwner>()
            ._process;
        crate::remote_client::fixture_backend(fixture.config.clone())
    });
    let child = ChatChild {
        extra: Default::default(),
        session_id: "placeholder-child".into(),
        kind: ChildKind::Review,
        delegation_id: Some("placeholder-review".into()),
        task_id: None,
        title: Some("Placeholder review brief".into()),
    };
    let command = Command::FlushFacts {
        chat: "placeholder-turn-chat".into(),
        pending: Box::default(),
        children: vec![child.clone()],
        transcript: None,
        home: None,
        repos: vec![],
    };
    let runtime = executor();
    runtime
        .block_on(agent.host_action(HostAction::PrWatch(PrWatchAction {
            review_scope: None,
            command_json: serde_json::to_string(&command).unwrap(),
        })))
        .unwrap();
    let rows = runtime
        .block_on(agent.list_chat_facts(vec![ChatFactId {
            provider: "claude".into(),
            conversation_id: "placeholder-turn-chat".into(),
        }]))
        .unwrap();
    let [row] = rows.facts.as_slice() else {
        panic!("Expected the agent to return the saved chat facts");
    };
    assert_eq!(
        serde_json::from_str::<ChatFacts>(&row.facts_json)
            .unwrap()
            .children,
        [child]
    );
    active(&shell, cx).update(cx, |pane, cx| pane.close(cx));
}

fn legacy_ref(repo: &Path) {
    git(
        repo,
        &[
            "update-ref",
            "refs/gitterm/turns/placeholder/1/start",
            "HEAD",
        ],
    );
}
fn has_legacy(repo: &Path) -> bool {
    !git(repo, &["for-each-ref", "refs/gitterm/turns/"]).is_empty()
}

#[gpui::test]
fn row15_ev313_startup_hourly_and_close_cleanup_snapshots(cx: &mut gpui::TestAppContext) {
    if isolated("row15_ev313_startup_hourly_and_close_cleanup_snapshots") {
        return;
    }
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let repo = repo();
    legacy_ref(&repo);
    let (shell, _host, cx) = shell_with_catalog_fixture(cx, false, vec![], true, |path| {
        edit_catalog(path, |file| {
            file["workspaces"][0]["tabs"][0]["chat_session_id"] =
                serde_json::json!("placeholder-turn-chat");
        });
    });
    let shutdown = shell.read_with(cx, |shell, cx| shell.owner.read(cx).chat_shutdown.clone());
    shutdown.drain().unwrap();
    assert!(!has_legacy(&repo), "startup must remove legacy refs");
    legacy_ref(&repo);
    cx.executor().advance_clock(Duration::from_secs(3600));
    cx.run_until_parked();
    shutdown.drain().unwrap();
    assert!(
        !has_legacy(&repo),
        "hourly sweep must run without selecting a chat"
    );
    let pane = active(&shell, cx);
    pane.update(cx, |pane, cx| {
        assert_eq!(
            pane.saved.session_id.as_deref(),
            Some("placeholder-turn-chat")
        );
        legacy_ref(&repo);
        // Close is also the park-Done and task-Stop hook; no runtime is needed.
        pane.close(cx);
    });
    shutdown.drain().unwrap();
    assert!(
        !has_legacy(&repo),
        "closing an idle/restored chat must clean refs"
    );
}

fn seed_snapshot(repo: &Path, chat: &str) {
    executor().block_on(async {
        let oid = gitterm_core::turn_snapshots::snapshot(&roots(), repo)
            .await
            .unwrap()
            .unwrap();
        gitterm_core::turn_snapshots::save(&roots(), repo, chat, 1, "start", &oid)
            .await
            .unwrap();
    });
}
fn snapshot_count(repo: &Path, chat: &str) -> usize {
    executor()
        .block_on(gitterm_core::turn_snapshots::turns(&roots(), repo, chat))
        .unwrap()
        .len()
}
fn send_turn(pane: &Entity<ChatPane>, cx: &mut gpui::VisualTestContext) {
    pane.update(cx, |pane, cx| {
        assert_eq!(
            pane.submit_prompt("placeholder turn".into(), cx).state,
            gitterm_gpui_chat::adapter::ReceiptState::ChannelAccepted
        );
    });
    wait(cx, |cx| {
        pane.read_with(cx, |p, cx| {
            p.saved.session_id.is_some() && !p.is_working(cx)
        })
    });
}

#[gpui::test]
fn f1_quit_preserves_snapshots_and_close_removes_only_its_chat(cx: &mut gpui::TestAppContext) {
    if isolated("f1_quit_preserves_snapshots_and_close_removes_only_its_chat") {
        return;
    }
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let repo = repo();
    let (shell, _host, cx) = shell(cx);
    let pane = active(&shell, cx);
    send_turn(&pane, cx);
    seed_snapshot(&repo, "placeholder-other");
    let shutdown = pane.read_with(cx, |p, _| p.shutdown.clone());
    pane.update(cx, |p, cx| p.quit_runtime(cx));
    shutdown.drain().unwrap();
    assert_eq!(
        snapshot_count(&repo, "placeholder-turn-chat"),
        1,
        "quit must retain snapshots"
    );
    pane.update(cx, |p, cx| p.close(cx));
    shutdown.drain().unwrap();
    assert!(
        root()
            .join("home/.config/gitterm-v6-agent/closed-chats.json")
            .is_file(),
        "closing a detached pane must also close its agent registration"
    );
    assert_eq!(snapshot_count(&repo, "placeholder-turn-chat"), 0);
    assert_eq!(snapshot_count(&repo, "placeholder-other"), 1);
}

#[gpui::test]
fn f1_park_stop_preserves_snapshots(cx: &mut gpui::TestAppContext) {
    if isolated("f1_park_stop_preserves_snapshots") {
        return;
    }
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let repo = repo();
    let (shell, _host, cx) = shell(cx);
    let pane = active(&shell, cx);
    send_turn(&pane, cx);
    let shutdown = pane.read_with(cx, |p, _| p.shutdown.clone());
    shell.update_in(cx, |shell, window, cx| {
        let target = shell.active(cx).park_target(cx);
        shell.apply_park(
            gitterm_core::park::Effect::Park {
                target,
                mode: gitterm_core::park::Mode::Stop,
                info: gitterm_core::park::Info::new("", "2026-11-29T00:00:00Z".into()),
            },
            window,
            cx,
        );
    });
    wait(cx, |cx| {
        shell.read_with(cx, |s, cx| {
            !s.owner.read(cx).workspace_save_pending
                && s.workspaces.iter().any(|w| w.parked.is_some())
        })
    });
    shutdown.drain().unwrap();
    assert_eq!(
        snapshot_count(&repo, "placeholder-turn-chat"),
        1,
        "Park-Stop must retain snapshots"
    );
}

#[gpui::test]
fn f3_done_unloaded_park_cleans_saved_chats_only(cx: &mut gpui::TestAppContext) {
    if isolated("f3_done_unloaded_park_cleans_saved_chats_only") {
        return;
    }
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let repo = repo();
    let stopped = serde_json::json!({
        "name":"Stopped", "abbrev":"S", "color":"blue", "dir":repo,
        "workspace_uid":"50000000-0000-4000-8000-000000000003",
        "active":false, "parked":{"note":"placeholder", "parked_at":"2026-11-29T00:00:00Z"},
        "chats":["placeholder-saved"], "tabs":[
            {"dir":repo,"chat_session_id":"placeholder-tab","tab_kind":"agent"},
            {"dir":repo,"session_uid":"placeholder-pi","tab_kind":"agent","agent_config":{"backend":"pi","model":"default"}}
        ]
    });
    let (shell, _host, cx) = shell_with_catalog_fixture(cx, false, vec![], true, |path| {
        edit_catalog(path, |file| {
            file["workspaces"].as_array_mut().unwrap().push(stopped)
        });
    });
    let shutdown = shell.read_with(cx, |s, cx| s.owner.read(cx).chat_shutdown.clone());
    shutdown.drain().unwrap();
    for id in [
        "placeholder-saved",
        "placeholder-tab",
        "placeholder-pi",
        "placeholder-other",
    ] {
        seed_snapshot(&repo, id);
    }
    shell.update_in(cx, |s, window, cx| {
        s.change_live_workspace(
            crate::workspace_config::LiveWorkspaceAction::Done(gitterm_core::park::Key {
                name: "Stopped".into(),
                dir: repo.to_string_lossy().into(),
            }),
            crate::sessions::WorkspaceCompletion::Park(gitterm_core::park::Effect::None),
            window,
            cx,
        )
    });
    wait(cx, |cx| {
        shell.read_with(cx, |s, cx| !s.owner.read(cx).workspace_save_pending)
    });
    shell.read_with(cx, |s, cx| {
        assert!(
            s.owner.read(cx).error.is_none(),
            "{:?}",
            s.owner.read(cx).error
        )
    });
    shutdown.drain().unwrap();
    for id in ["placeholder-saved", "placeholder-tab", "placeholder-pi"] {
        assert_eq!(snapshot_count(&repo, id), 0, "Done must clean {id}");
    }
    assert_eq!(snapshot_count(&repo, "placeholder-other"), 1);
}

#[gpui::test]
fn f4_fresh_conversation_invalidates_previous_title(cx: &mut gpui::TestAppContext) {
    if isolated("f4_fresh_conversation_invalidates_previous_title") {
        return;
    }
    let _cleanup = crate::test_app::Cleanup::new(cx);
    repo();
    let (shell, _host, cx) = shell(cx);
    let chat = active(&shell, cx);
    chat.update(cx, |p, cx| {
        p.saved.session_id = Some("placeholder-missing".into());
        p.live_tab.as_mut().unwrap().tab.chat_session_id = p.saved.session_id.clone();
        cx.notify();
    });
    cx.run_until_parked();
    shell.update(cx, |s, cx| {
        let pane = s.active_chat_pane(cx).unwrap();
        pane.update(cx, |p, _| {
            p.notification_chat_title = Some("Previous conversation title".into());
            p.title = "Previous conversation title".into();
        });
        s.workspaces
            .iter_mut()
            .flat_map(|w| &mut w.sessions)
            .find(|s| s.kind == crate::data::SessionKind::Chat)
            .unwrap()
            .title = "Previous conversation title".into();
    });
    start_explicit_fresh_chat(&chat, cx);
    send_turn(&chat, cx);
    wait(cx, |cx| {
        shell.read_with(cx, |s, cx| {
            s.active_chat_pane(cx)
                .unwrap()
                .read(cx)
                .notification_chat_title
                .as_deref()
                == Some("Placeholder first-turn title")
        })
    });
    assert_eq!(
        chat.read_with(cx, |p, _| p.chat_session_id()).as_deref(),
        Some("placeholder-turn-chat")
    );
    assert_eq!(active(&shell, cx), chat);
    chat.update(cx, |p, cx| p.close(cx));
}

#[gpui::test]
fn f1_running_park_done_removes_only_its_chat(cx: &mut gpui::TestAppContext) {
    if isolated("f1_running_park_done_removes_only_its_chat") {
        return;
    }
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let repo = repo();
    let (shell, _host, cx) = shell(cx);
    let chat = active(&shell, cx);
    send_turn(&chat, cx);
    seed_snapshot(&repo, "placeholder-other");
    let shutdown = chat.read_with(cx, |p, _| p.shutdown.clone());
    shell.update_in(cx, |s, window, cx| {
        let target = s.active(cx).park_target(cx);
        let key = s.active(cx).park_key(cx);
        s.apply_park(
            gitterm_core::park::Effect::Park {
                target,
                mode: gitterm_core::park::Mode::KeepRunning,
                info: gitterm_core::park::Info::new("", "2026-11-29T00:00:00Z".into()),
            },
            window,
            cx,
        );
        s.park_intent(None, gitterm_core::park::Intent::Done(key), window, cx);
    });
    wait(cx, |cx| {
        shell.read_with(cx, |s, cx| !s.owner.read(cx).workspace_save_pending)
    });
    shell.read_with(cx, |s, cx| {
        assert!(
            s.owner.read(cx).error.is_none(),
            "{:?}",
            s.owner.read(cx).error
        )
    });
    shutdown.drain().unwrap();
    assert_eq!(snapshot_count(&repo, "placeholder-turn-chat"), 0);
    assert_eq!(snapshot_count(&repo, "placeholder-other"), 1);
}

fn early_done(cx: &mut gpui::TestAppContext, close: bool) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let repo = repo();
    let (shell, _host, cx) = shell_with_peer(cx, true);
    let chat = active(&shell, cx);
    chat.update(cx, |chat, cx| {
        assert_eq!(
            chat.submit_prompt("hold before acknowledgement".into(), cx)
                .state,
            gitterm_gpui_chat::adapter::ReceiptState::ChannelAccepted
        );
    });
    wait(cx, |_| repo.join("before-ack").exists());
    assert!(chat.read_with(cx, |chat, _| chat.chat_session_id().is_none()));
    assert_eq!(snapshot_count(&repo, "placeholder-turn-chat"), 1);
    seed_snapshot(&repo, "placeholder-other");
    let shutdown = chat.read_with(cx, |chat, _| chat.shutdown.clone());
    shell.update_in(cx, |shell, window, cx| {
        let target = shell.active(cx).park_target(cx);
        if close {
            shell.park_intent(
                None,
                gitterm_core::park::Intent::Close(target.uid),
                window,
                cx,
            );
        } else {
            let key = shell.active(cx).park_key(cx);
            shell.apply_park(
                gitterm_core::park::Effect::Park {
                    target,
                    mode: gitterm_core::park::Mode::KeepRunning,
                    info: gitterm_core::park::Info::new("", "2026-11-29T00:00:00Z".into()),
                },
                window,
                cx,
            );
            shell.park_intent(None, gitterm_core::park::Intent::Done(key), window, cx);
        }
    });
    wait(cx, |cx| {
        shell.read_with(cx, |shell, cx| !shell.owner.read(cx).workspace_save_pending)
    });
    shell.read_with(cx, |shell, cx| {
        assert!(shell.owner.read(cx).error.is_none())
    });
    shutdown.drain().unwrap();
    wait(cx, |_| snapshot_count(&repo, "placeholder-turn-chat") == 0);
    assert_eq!(snapshot_count(&repo, "placeholder-other"), 1);
}
#[gpui::test]
fn rereview_f2_close_before_ack_cancels_snapshots(cx: &mut gpui::TestAppContext) {
    if !isolated("rereview_f2_close_before_ack_cancels_snapshots") {
        early_done(cx, true);
    }
}
#[gpui::test]
fn rereview_f2_running_done_before_ack_cancels_snapshots(cx: &mut gpui::TestAppContext) {
    if !isolated("rereview_f2_running_done_before_ack_cancels_snapshots") {
        early_done(cx, false);
    }
}
#[gpui::test]
fn rereview_f3_fresh_conversation_resets_strip_to_folder(cx: &mut gpui::TestAppContext) {
    if isolated("rereview_f3_fresh_conversation_resets_strip_to_folder") {
        return;
    }
    let _cleanup = crate::test_app::Cleanup::new(cx);
    repo();
    let (shell, _host, cx) = shell(cx);
    let chat = active(&shell, cx);
    chat.update(cx, |chat, cx| {
        chat.saved.session_id = Some("placeholder-missing".into());
        chat.live_tab.as_mut().unwrap().tab.chat_session_id = chat.saved.session_id.clone();
        cx.notify();
    });
    cx.run_until_parked();
    shell.update(cx, |shell, cx| {
        let pane = shell.active_chat_pane(cx).unwrap();
        pane.update(cx, |pane, _| {
            pane.title = "Previous title".into();
            pane.notification_chat_title = Some("Previous title".into());
        });
        for session in shell.workspaces.iter_mut().flat_map(|w| &mut w.sessions) {
            if session.kind == crate::data::SessionKind::Chat {
                session.title = "Previous title".into();
            }
        }
    });
    start_explicit_fresh_chat(&chat, cx);
    cx.run_until_parked();
    shell.read_with(cx, |shell, cx| {
        let pane = shell.active_chat_pane(cx).unwrap().read(cx);
        assert!(pane.notification_chat_title.is_none());
        assert_eq!(pane.title, "nested");
        let session = shell
            .workspaces
            .iter()
            .flat_map(|w| &w.sessions)
            .find(|s| s.kind == crate::data::SessionKind::Chat)
            .unwrap();
        assert_eq!(session.title, "nested");
    });
    chat.update(cx, |chat, cx| chat.close(cx));
}

fn start_explicit_fresh_chat(chat: &Entity<ChatPane>, cx: &mut gpui::VisualTestContext) {
    let (uid, cwd) = chat.read_with(cx, |p, _| (p.saved.uid.clone(), p.saved.cwd.clone()));
    assert!(!cwd.join("launch.json").exists());
    chat.update(cx, |chat, cx| {
        chat.resume_failed("Saved transcript was unavailable".into(), cx);
        assert_eq!(chat.saved.uid, uid);
        chat.fresh_chat(cx);
        assert_ne!(chat.saved.uid, uid);
        assert!(chat.saved.session_id.is_none());
        chat.save_durable_open(cx).unwrap();
    });
    wait(cx, |cx| chat.read_with(cx, |p, _| p.durable_open_saved));
}

#[gpui::test]
fn strip_titles_without_index(cx: &mut gpui::TestAppContext) {
    if isolated("strip_titles_without_index") {
        return;
    }
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let cwd = repo();
    let (shell, _host, cx) = shell(cx);
    let pane = active(&shell, cx);
    pane.update(cx, |pane, cx| {
        pane.saved.session_id = Some("fixture-title-lag".into());
        cx.notify();
    });
    cx.run_until_parked();
    // Trigger the turn-end lookup with no transcript to read. The fixture
    // desktop has no index home, so only the agent can later supply the title.
    shell.update_in(cx, |shell, window, cx| {
        shell.refresh_strip_titles(true, window, cx);
        assert!(shell.strip_title_wait.is_some());
    });
    let project = root().join("home/.claude/projects/title-lag");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("fixture-title-lag.jsonl"),
        format!(
            "{}\n",
            serde_json::json!({
                "type": "user", "cwd": cwd, "timestamp": chrono::Utc::now().to_rfc3339(),
                "message": {"role": "user", "content": "Title published after the turn"},
            })
        ),
    )
    .unwrap();
    wait(cx, |cx| {
        shell.read_with(cx, |shell, cx| {
            shell.strip_title_wait.is_none()
                && shell
                    .active(cx)
                    .sessions
                    .iter()
                    .any(|session| session.title == "Title published after the turn")
        })
    });
}

#[gpui::test]
fn tru309_restores_chat_with_empty_repo_directory(cx: &mut gpui::TestAppContext) {
    if !isolated("tru309_restores_chat_with_empty_repo_directory") {
        tru309_restore_and_save(cx, false);
    }
}

#[gpui::test]
fn tru309_restores_chat_with_both_directories_empty(cx: &mut gpui::TestAppContext) {
    if !isolated("tru309_restores_chat_with_both_directories_empty") {
        tru309_restore_and_save(cx, true);
    }
}

fn tru309_restore_and_save(cx: &mut gpui::TestAppContext, empty_dir: bool) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let folder = repo();
    let (shell, _host, cx) = shell_with_rows(cx, false, vec![], |tab| {
        tab["repo_dir"] = "".into();
        tab["dir"] = if empty_dir {
            "".into()
        } else {
            folder.to_str().unwrap().into()
        };
    });
    let pane = active(&shell, cx);
    pane.read_with(cx, |pane, _| assert_eq!(pane.cwd(), folder));
    pane.update(cx, |pane, cx| pane.persist_live_tab(cx))
        .unwrap();
    pane.read_with(cx, |pane, _| pane.shutdown.drain()).unwrap();
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root().join("config/workspaces.json")).unwrap())
            .unwrap();
    let tab = &saved["workspaces"][0]["tabs"][0];
    assert_eq!(tab["dir"], folder.to_str().unwrap());
    assert_eq!(tab["repo_dir"], folder.to_str().unwrap());
}

#[gpui::test]
fn tru309_new_chat_inherits_the_repaired_local_directory(cx: &mut gpui::TestAppContext) {
    if isolated("tru309_new_chat_inherits_the_repaired_local_directory") {
        return;
    }
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let folder = repo();
    let (shell, _host, cx) = shell_with_rows(cx, false, vec![], |tab| {
        tab["repo_dir"] = "".into();
        tab["dir"] = "".into();
    });
    let original = active(&shell, cx);
    shell.update_in(cx, |shell, window, cx| {
        shell.new_claude_chat(None, window, cx)
    });
    let opened = active(&shell, cx);
    assert!(opened != original);
    opened.read_with(cx, |pane, _| assert_eq!(pane.cwd(), folder));
}

#[gpui::test]
fn tru309_agent_created_workspace_starts_its_first_chat(cx: &mut gpui::TestAppContext) {
    if isolated("tru309_agent_created_workspace_starts_its_first_chat") {
        return;
    }
    let _cleanup = crate::test_app::Cleanup::new(cx);
    repo();
    let (shell, _host, cx) = shell(cx);
    let desktop = cx.read(|cx| {
        cx.global::<super::agent_fixture::AgentFixtureOwner>()
            ._process
            .connect_desktop(&root().join("config"), &root().join("presentation"))
    });
    let home = root().join("home");
    cx.update(|_, cx| {
        cx.set_global(crate::workspace_config::LiveWorkspaces(desktop.clone()));
    });
    shell.update_in(cx, |shell, window, cx| {
        shell.change_live_workspace(
            crate::workspace_config::LiveWorkspaceAction::Create {
                name: "Created work".into(),
                start: Default::default(),
                home,
            },
            crate::sessions::WorkspaceCompletion::Open { created: true },
            window,
            cx,
        );
    });
    wait(cx, |cx| {
        shell.read_with(cx, |s, cx| !s.owner.read(cx).workspace_save_pending)
    });
    let pane = active(&shell, cx);
    let saved = desktop.committed_workspaces().wait().unwrap();
    let created = saved
        .workspaces
        .iter()
        .find(|row| row.name == "Created work")
        .unwrap();
    pane.update(cx, |pane, cx| {
        assert_eq!(
            pane.submit_prompt("first prompt".into(), cx).state,
            gitterm_gpui_chat::adapter::ReceiptState::ChannelAccepted
        );
    });
    wait(cx, |cx| {
        pane.read_with(cx, |pane, cx| {
            assert!(pane.resume_error.is_none(), "{:?}", pane.resume_error);
            pane.saved.session_id.as_deref() == Some("placeholder-turn-chat")
                && !pane.is_working(cx)
        })
    });
    let cwd = Path::new(&created.dir);
    assert!(cwd.is_absolute());
    pane.read_with(cx, |pane, _| assert_eq!(pane.cwd(), cwd));
    assert_eq!(std::fs::read_to_string(cwd.join("counter")).unwrap(), "1");
    pane.update(cx, |pane, cx| pane.close(cx));
}

#[gpui::test]
fn tru309_double_click_and_enter_submit_one_create(cx: &mut gpui::TestAppContext) {
    if isolated("tru309_double_click_and_enter_submit_one_create") {
        return;
    }
    use crate::workspace_sheet::WorkspaceSheetOutcome;
    let _cleanup = crate::test_app::Cleanup::new(cx);
    repo();
    let (shell, _host, cx) = shell(cx);
    let sheet = shell.update_in(cx, |shell, window, cx| {
        shell.open_new_work_sheet(window, cx);
        shell.new_work_sheet.clone().unwrap()
    });
    sheet.update_in(cx, |sheet, window, cx| {
        sheet.search_for_test("Created work", window, cx);
    });
    let requests = std::rc::Rc::new(std::cell::Cell::new(0));
    let observed = requests.clone();
    cx.update(|_, cx| {
        cx.subscribe(&sheet, move |_, outcome: &WorkspaceSheetOutcome, _| {
            if matches!(outcome, WorkspaceSheetOutcome::Create { .. }) {
                observed.set(observed.get() + 1);
            }
        })
        .detach();
    });
    crate::h2_tests::draw(cx);
    // Dispatch the rapid inputs without advancing the executor that handles
    // the save, as if the writer were still busy.
    let click = |cx: &mut gpui::VisualTestContext, click_count| {
        use gpui::{MouseButton, MouseDownEvent, MouseUpEvent, PlatformInput};
        let position = cx.debug_bounds("workspace-sheet-create").unwrap().center();
        cx.update(|window, cx| {
            window.dispatch_event(
                PlatformInput::MouseDown(MouseDownEvent {
                    button: MouseButton::Left,
                    position,
                    click_count,
                    ..Default::default()
                }),
                cx,
            );
            window.dispatch_event(
                PlatformInput::MouseUp(MouseUpEvent {
                    button: MouseButton::Left,
                    position,
                    click_count,
                    ..Default::default()
                }),
                cx,
            );
        });
    };
    click(cx, 1);
    assert!(shell.read_with(cx, |shell, cx| shell.owner.read(cx).workspace_save_pending));
    cx.update(|window, cx| window.draw(cx).clear(cx));
    click(cx, 2);
    cx.update(|window, cx| {
        use gpui::Focusable as _;
        sheet.read(cx).focus_handle(cx).focus(window, cx);
        window.dispatch_keystroke(gpui::Keystroke::parse("enter").unwrap(), cx);
    });
    wait(cx, |cx| {
        shell.read_with(cx, |shell, cx| !shell.owner.read(cx).workspace_save_pending)
    });
    assert_eq!(requests.get(), 1);
    assert_eq!(
        std::fs::read_dir(root().join("home/Work")).unwrap().count(),
        1
    );
}
