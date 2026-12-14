// Included in live_writes: no real HOME, provider history, CLI or V6 state.
fn queue_draw(cx: &mut gpui::VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.run_until_parked();
}

fn queue_click(cx: &mut gpui::VisualTestContext, selector: &'static str) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing {selector}"));
    cx.simulate_click(bounds.center(), gpui::Modifiers::none());
    queue_draw(cx);
}

fn queue_assert_draft(cx: &mut gpui::VisualTestContext, text: &str) {
    cx.simulate_keystrokes("cmd-a cmd-c");
    queue_draw(cx);
    assert_eq!(
        cx.read_from_clipboard()
            .and_then(|item| item.text())
            .as_deref(),
        Some(text)
    );
    cx.simulate_keystrokes("right");
    queue_draw(cx);
}

fn busy_queue_case(name: &str, variant: &str, cx: &mut TestAppContext) {
    use crate::chat::queue_fixture;
    use gitterm_core::chat::{
        state::{AgentEvent, PromptStatus},
        types::{AgentSessionState, HarnessEvent},
    };
    if child(name) {
        return;
    }
    let _cleanup = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    golive10_workspace(
        &fixture,
        &git.repo,
        json!([{
            "dir":git.repo, "tab_kind":"agent", "session_uid":"gpui-274-1",
            "agent_config":{"backend":"claude","model":"default"}
        }]),
        json!([]),
    );
    let (host, sender) = golive19_start(&fixture, cx);
    let (shell, cx) = golive10_shell(&fixture, &host, cx);
    cx.update(|window, cx| {
        window.replace_root(cx, |window, cx| {
            gpui_component::Root::new(shell.clone(), window, cx)
        });
    });
    queue_draw(cx);
    let chat = shell.read_with(cx, |shell, cx| {
        let pane = shell.active_chat_pane(cx).unwrap();
        let crate::pane::PaneContent::PreviewChat(chat) = &pane.read(cx).content else {
            panic!("expected hosted Live Claude pane");
        };
        chat.clone()
    });
    use std::os::unix::fs::PermissionsExt as _;
    let program = fixture._dir.path().join("placeholder-queue-harness");
    std::fs::write(&program, include_str!("busy_queue_harness.py")).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    chat.update_in(cx, |pane, window, cx| {
        queue_fixture::start(
            pane,
            fixture.roots.clone(),
            &program,
            if variant == "large" {
                crate::h4_tests::synthetic_transcript()
            } else {
                vec![]
            },
            window,
            cx,
        );
    });
    wait_until(cx, |cx| chat.read_with(cx, |pane, _| pane.runtime_ready()));
    queue_draw(cx);
    queue_click(cx, "composer-input");
    cx.simulate_input("first turn");
    queue_draw(cx);
    cx.simulate_keystrokes("enter");
    wait_until(cx, |cx| {
        chat.read_with(cx, |pane, _| {
            let state = queue_fixture::state(pane);
            matches!(state.state, AgentSessionState::Streaming)
                && state.conversation.iter().any(|event| {
                    matches!(event, AgentEvent::Harness(HarnessEvent::ItemStarted { id, .. })
                        if id == "placeholder-running-tool")
                })
        })
    });
    queue_draw(cx);
    chat.read_with(cx, |pane, _| {
        assert!(queue_fixture::state(pane).pending_requests.is_empty());
        if variant == "large" {
            assert!(queue_fixture::state(pane).conversation.len() >= 18_000);
        }
    });
    assert!(cx.debug_bounds("pending-request-panel").is_none());
    let view = chat.read_with(cx, |pane, _| pane.test_view());
    let focus = view.read_with(cx, |view, cx| view.composer_focus_handle(cx));
    cx.update(|window, _| assert!(focus.is_focused(window)));
    if variant == "baseline" {
        cx.simulate_input("queue test");
    } else if variant == "large" {
        for ch in "queue test".chars() {
            cx.simulate_input(&ch.to_string());
            queue_draw(cx);
        }
    } else {
        cx.simulate_input("queue ");
        queue_draw(cx);
        match variant {
            "refresh" => {
                std::fs::write(git.repo.join("queue-delta"), "placeholder").unwrap();
                shell.update(cx, |shell, cx| {
                    shell.roster_facts = None;
                    shell.refresh_saved_facts(cx);
                    cx.notify();
                });
                cx.executor().advance_clock(Duration::from_millis(500));
                wait_until(cx, |cx| {
                    chat.read_with(cx, |pane, _| {
                        pane.conversation_events().iter().any(|event| {
                            matches!(event, AgentEvent::Harness(HarnessEvent::TextDelta(text))
                                if text.contains("Mid-typing delta"))
                        })
                    })
                });
                wait_until(cx, |cx| {
                    shell.read_with(cx, |shell, _| shell.roster_facts.is_some())
                });
                shell.update(cx, |shell, cx| shell.sync_rosters(cx));
            }
            "worker" => {
                let caller = chat.read_with(cx, |pane, _| pane.target().session_uid);
                let _agent = register_fixture_claude(&host, &fixture, &caller, &git.repo, cx);
                let servers = host.read_with(cx, |host, _| host.claude_mcp_servers(&caller));
                let task = dispatch_as(
                    cx,
                    &sender,
                    TaskControlOperation::Create(req(json!({
                        "title":"Placeholder worker", "objective":"Placeholder objective",
                        "repository_path":git.repo, "issue_key":"TRU-274"
                    }))),
                    Some(&caller),
                )
                .unwrap();
                let env = |key: &str| {
                    servers[0]
                        .env
                        .iter()
                        .find(|(name, _)| name == key)
                        .unwrap()
                        .1
                        .clone()
                };
                let endpoint = env(gitterm_core::task_mcp::TASK_MCP_URL_ENV);
                let token = env(gitterm_core::task_mcp::TASK_MCP_TOKEN_ENV);
                let selected = shell.read_with(cx, |shell, cx| shell.active(cx).active_session);
                // Actual MCP ingress and tab adoption; only the terminal executable is inert.
                golive19_capture(&host, cx);
                let (send, receive) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    let client = McpClient::connect(&endpoint, &token);
                    send.send(
                        client.call("task_launch_session", json!({"task_id":task["task_id"]})),
                    )
                    .unwrap();
                });
                let result = pump_until(cx, &receive);
                assert_ne!(result["isError"], true, "{result}");
                wait_until(cx, |cx| {
                    shell.read_with(cx, |shell, cx| {
                        shell.active(cx).sessions.len() == 2
                            && !shell.owner.read(cx).workspace_save_pending
                    })
                });
                shell.read_with(cx, |shell, cx| {
                    assert_eq!(shell.active(cx).active_session, selected)
                });
            }
            "refocus" => {
                queue_click(cx, "chat-transcript");
                cx.update(|window, _| assert!(!focus.is_focused(window)));
                queue_click(cx, "composer-input");
            }
            _ => unreachable!(),
        }
        queue_draw(cx);
        cx.update(|window, _| assert!(focus.is_focused(window), "{variant} stole focus"));
        cx.simulate_input("test");
    }
    queue_draw(cx);
    queue_assert_draft(cx, "queue test");
    cx.simulate_keystrokes("enter");
    wait_until(cx, |cx| {
        chat.read_with(cx, |pane, _| {
            queue_fixture::state(pane)
                .queued_prompts
                .values()
                .any(|queued| {
                    queued.prompt.text == "queue test" && queued.status == PromptStatus::Queued
                })
        })
    });
    wait_until(cx, |_| git.repo.join("queue-user-1.json").exists());
    let dispatched: serde_json::Value =
        serde_json::from_slice(&std::fs::read(git.repo.join("queue-user-1.json")).unwrap())
            .unwrap();
    assert_eq!(
        dispatched["message"]["content"],
        json!([{"type":"text", "text":"queue test"}])
    );
    let id = chat.read_with(cx, |pane, _| {
        let state = queue_fixture::state(pane);
        assert!(matches!(state.state, AgentSessionState::Streaming));
        assert!(state.pending_requests.is_empty());
        assert_eq!(state.queued_prompts.len(), 1, "Enter must dispatch once");
        state.queued_prompts.keys().next().unwrap().clone()
    });
    queue_draw(cx);
    // This button is a child of the rendered "Queued · Claude reads it at its next step" tag.
    let selector = Box::leak(format!("withdraw-{id}").into_boxed_str());
    assert!(cx.debug_bounds(selector).is_some(), "queued marker missing");
    // A new insertion must contain only the probe: the accepted draft was cleared.
    cx.simulate_input("cleared probe");
    queue_draw(cx);
    queue_assert_draft(cx, "cleared probe");
    cx.simulate_keystrokes("cmd-a backspace");
    chat.update(cx, |pane, cx| pane.close(cx));
    golive19_stop(&shell, cx);
    host.update(cx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn tru274_busy_queue_baseline(cx: &mut TestAppContext) {
    busy_queue_case("tru274_busy_queue_baseline", "baseline", cx);
}
#[gpui::test]
fn tru274_busy_queue_refresh(cx: &mut TestAppContext) {
    busy_queue_case("tru274_busy_queue_refresh", "refresh", cx);
}
#[gpui::test]
fn tru274_busy_queue_worker_mcp(cx: &mut TestAppContext) {
    busy_queue_case("tru274_busy_queue_worker_mcp", "worker", cx);
}
#[gpui::test]
fn tru274_busy_queue_large_transcript(cx: &mut TestAppContext) {
    busy_queue_case("tru274_busy_queue_large_transcript", "large", cx);
}
#[gpui::test]
fn tru274_busy_queue_transcript_refocus(cx: &mut TestAppContext) {
    busy_queue_case("tru274_busy_queue_transcript_refocus", "refocus", cx);
}
