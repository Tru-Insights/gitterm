// Every case runs in live_writes' subprocess: HOME and the absolute V6 root
// are synthetic before services, provider detection, or GPUI are initialized.
use gitterm_core::{
    task_host::{DeliveryCompletion, DeliveryEffect, DeliveryReceipt, Submission},
    tasks::{DelegationResult, DelegationStatus, TaskHandoff},
};
use gitterm_gpui_chat::interactions::TranscriptAction as CardAction;
use std::{cell::RefCell, rc::Rc};

struct LiveDelivery {
    fixture: Fixture,
    git: GitFixture,
    chats: Chats,
    owner: Entity<TaskHostOwner>,
    sender: TaskControlSender,
    parent: String,
    tab: usize,
    sent: Rc<RefCell<Vec<Submission>>>,
    _fake: LiveFake,
}
impl LiveDelivery {
    fn new(cx: &mut TestAppContext) -> Self {
        cx.background_executor.allow_parking();
        let fake = LiveFake::new();
        let (fixture, git) = fixture();
        fresh_limits(&fixture, false);
        let (chats, parent) = open_live_caller(&fixture, &git, cx);
        fixture.write_iced(
            vec![task_at("worker", TaskLifecycle::Ready, &git.worktree)],
            vec![],
        );
        let (owner, sender) = start(&fixture, cx);
        let tab = chats.owner.read_with(cx, |owner, cx| {
            owner.chats[&parent].read(cx).target().tab_id
        });
        let sent = Rc::new(RefCell::new(Vec::new()));
        let captured = sent.clone();
        owner.update(cx, |owner, _| {
            owner.submit_hook = Some(Box::new(move |submission| {
                captured.borrow_mut().push(submission.clone());
                Some(true)
            }))
        });
        Self {
            fixture,
            git,
            chats,
            owner,
            sender,
            parent,
            tab,
            sent,
            _fake: fake,
        }
    }
    fn pane(&self, cx: &mut TestAppContext) -> Entity<crate::chat::ChatPane> {
        self.chats
            .owner
            .read_with(cx, |owner, _| owner.chats[&self.parent].clone())
    }
    fn result(&self, id: &str, cx: &mut TestAppContext) {
        self.insert_result(self.completed_result(id), cx);
    }
    fn completed_result(&self, id: &str) -> Delegation {
        let mut d = worker_delegation(id, "worker", &format!("child-{id}"));
        d.parent.session_uid = self.parent.clone();
        d.parent.chat_session_id = Some("placeholder-chat".into());
        d.parent.cwd = self.git.repo.clone();
        d.status = DelegationStatus::Completed;
        d.result = Some(DelegationResult {
            handoff: Some(TaskHandoff {
                summary: format!("Finished {id}"),
                decisions: vec![],
                next_steps: vec![],
                blockers: vec![],
                updated_by_session_id: None,
                updated_at: "2026-11-20T12:02:00Z".into(),
            }),
            findings: None,
            reviewed: None,
        });
        d
    }
    fn insert_result(&self, mut d: Delegation, cx: &mut TestAppContext) {
        let result = d.result.take().unwrap();
        let id = d.delegation_id.clone();
        d.status = DelegationStatus::Running;
        self.owner.update(cx, |owner, _| {
            let store = owner.host_mut().store_mut().as_mut().unwrap();
            store.insert_delegation(d).unwrap();
            store
                .complete_delegation(&id, result, "2026-11-20T12:02:00Z")
                .unwrap();
        });
    }
    fn tick(&self, cx: &mut TestAppContext) {
        self.owner.update(cx, |owner, cx| owner.deliver_results(cx));
        cx.run_until_parked();
    }
    fn record(&self, id: &str, cx: &mut TestAppContext) -> Delegation {
        self.owner.read_with(cx, |owner, _| {
            owner
                .host()
                .store()
                .as_ref()
                .unwrap()
                .delegation(id)
                .unwrap()
                .clone()
        })
    }
    fn chats(&self, cx: &mut TestAppContext) -> Vec<gitterm_core::task_host::DeliveryChat> {
        vec![
            self.pane(cx)
                .read_with(cx, |pane, _| gitterm_core::task_host::DeliveryChat {
                    tab_id: self.tab,
                    session_uid: self.parent.clone(),
                    chat_session_id: pane.chat_session_id(),
                    remote: false,
                    streaming: pane.is_working(),
                }),
        ]
    }
    fn action(&self, action: CardAction, cx: &mut TestAppContext) {
        self.owner
            .update(cx, |owner, cx| owner.card_action(self.tab, action, cx));
        cx.run_until_parked();
    }
    fn busy(&self, busy: bool, cx: &mut TestAppContext) {
        use gitterm_core::chat::{
            runtime::RuntimeEvent,
            types::{HarnessEvent, TurnStatus},
        };
        self.pane(cx).update(cx, |pane, cx| {
            let event = if busy {
                HarnessEvent::TurnStarted {
                    session_id: None,
                    model: None,
                }
            } else {
                HarnessEvent::TurnCompleted {
                    status: TurnStatus::Completed,
                    usage: json!({}),
                    cost_usd: None,
                    rate_limit: None,
                }
            };
            pane.receive_runtime_event(&pane.runtime_source(), RuntimeEvent::Harness(event), cx);
        });
    }
    fn stop(&self, cx: &mut TestAppContext) {
        self.owner.update(cx, |owner, _| owner.shutdown());
    }
}

#[gpui::test]
fn live_delivery_reserves_once_and_rejects_stale_completion(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("live_delivery_reserves_once_and_rejects_stale_completion") {
        return;
    }
    let d = LiveDelivery::new(cx);
    d.result("once", cx);
    let chats = d.chats(cx);
    let mut first = None;
    d.owner.update(cx, |owner, _| {
        for effect in owner.host_mut().flush_delivery(&chats, d.tab, true) {
            if let DeliveryEffect::Submit(s) = effect {
                first = Some(s);
            }
        }
        assert!(
            owner
                .host()
                .delivery_pending(d.tab, first.as_ref().unwrap().delivery)
        );
    });
    // A real Live tick must not submit a batch already reserved by core.
    d.tick(cx);
    assert!(d.sent.borrow().is_empty());
    let first = first.unwrap();
    d.owner.update(cx, |owner, _| {
        assert_eq!(
            owner.host_mut().delivery_completed(
                d.tab,
                first.delivery,
                DeliveryCompletion::Rejected
            ),
            DeliveryReceipt::NotSubmitted
        );
    });
    d.tick(cx);
    assert_eq!(d.sent.borrow().len(), 1);
    let second = d.sent.borrow()[0].clone();
    assert_ne!(first.delivery, second.delivery);
    d.owner.update(cx, |owner, _| {
        assert_eq!(
            owner.host_mut().delivery_completed(
                d.tab,
                first.delivery,
                DeliveryCompletion::Accepted
            ),
            DeliveryReceipt::Stale
        );
    });
    d.tick(cx);
    assert_eq!(d.sent.borrow().len(), 1);
    assert!(d.record("once", cx).is_delivered());
    d.stop(cx);
}

#[gpui::test]
fn live_delivery_receipt_save_failure_retries_without_duplicate(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("live_delivery_receipt_save_failure_retries_without_duplicate") {
        return;
    }
    let d = LiveDelivery::new(cx);
    d.result("receipt", cx);
    let before = std::fs::read(d.fixture.source()).unwrap();
    let root = d.fixture.iced.clone();
    let captured = d.sent.clone();
    d.owner.update(cx, |owner, _| {
        owner.submit_hook = Some(Box::new(move |submission| {
            captured.borrow_mut().push(submission.clone());
            live_set_mode(&root, 0o555);
            Some(true)
        }))
    });
    d.tick(cx);
    live_set_mode(&d.fixture.iced, 0o700);
    assert_eq!(d.sent.borrow().len(), 1);
    assert_eq!(std::fs::read(d.fixture.source()).unwrap(), before);
    assert!(
        d.record("receipt", cx).is_delivered(),
        "accepted receipt remains in memory"
    );
    d.tick(cx);
    d.tick(cx);
    assert_eq!(d.sent.borrow().len(), 1);
    assert!(
        TaskStore::load(d.fixture.source())
            .unwrap()
            .delegation("receipt")
            .unwrap()
            .is_delivered()
    );
    d.stop(cx);
}

#[gpui::test]
fn live_delivery_busy_closed_and_restart_preserve_undelivered_results(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("live_delivery_busy_closed_and_restart_preserve_undelivered_results") {
        return;
    }
    let mut d = LiveDelivery::new(cx);
    d.result("restart", cx);
    d.busy(true, cx);
    d.tick(cx);
    assert!(d.sent.borrow().is_empty());
    assert!(
        d.owner
            .read_with(cx, |owner, _| owner.host().delivery_held(d.tab, "restart"))
    );
    d.chats.owner.update(cx, |owner, _| {
        owner.chats.remove(&d.parent);
    });
    d.tick(cx);
    assert!(d.sent.borrow().is_empty());
    assert!(!d.record("restart", cx).is_delivered());
    d.stop(cx);
    // Wait for the old listener/runtime reaper to release the synthetic lease.
    wait_until(cx, |_| HostLock::acquire(&d.fixture.iced).is_ok());
    let (restarted, _) = start(&d.fixture, cx);
    d.owner = restarted;
    let sent = d.sent.clone();
    d.owner.update(cx, |owner, _| {
        owner.submit_hook = Some(Box::new(move |s| {
            sent.borrow_mut().push(s.clone());
            Some(true)
        }))
    });
    // Resume as Chat gets a new tab/UID but the same provider conversation.
    d.parent = d
        .chats
        .open_in(&d.fixture, Some("placeholder-chat"), &d.git.repo, cx);
    d.tab = d.pane(cx).read_with(cx, |pane, _| pane.target().tab_id);
    cx.executor().advance_clock(crate::task_host::DELIVERY_POLL);
    cx.run_until_parked();
    assert!(d.record("restart", cx).is_delivered());
    d.tick(cx);
    d.tick(cx);
    assert_eq!(d.sent.borrow().len(), 1);
    assert!(
        TaskStore::load(d.fixture.source())
            .unwrap()
            .delegation("restart")
            .unwrap()
            .is_delivered()
    );
    d.stop(cx);
}

#[gpui::test]
fn live_delivery_restores_unstarted_background_parent_without_selecting_it(
    cx: &mut TestAppContext,
) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("live_delivery_restores_unstarted_background_parent_without_selecting_it") {
        return;
    }
    deliver_to_restored_unstarted_parent(false, false, false, cx);
}

#[gpui::test]
fn live_card_send_launches_restored_unstarted_parent(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("live_card_send_launches_restored_unstarted_parent") {
        return;
    }
    deliver_to_restored_unstarted_parent(true, false, false, cx);
}

#[gpui::test]
fn safe_mode_keeps_held_restored_parent_result_undelivered(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("safe_mode_keeps_held_restored_parent_result_undelivered") {
        return;
    }
    deliver_to_restored_unstarted_parent(false, true, false, cx);
}

#[gpui::test]
fn closing_agent_pane_during_save_releases_delivery_reservations(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("closing_agent_pane_during_save_releases_delivery_reservations") {
        return;
    }
    deliver_to_restored_unstarted_parent(true, false, true, cx);
}

fn deliver_to_restored_unstarted_parent(manual: bool, safe: bool, close_during_save: bool, cx: &mut TestAppContext) {
    let mut d = LiveDelivery::new(cx);
    let mut result = d.completed_result("background-restart");
    result.parent.chat_session_id = None;
    result.parent.workspace = "Background".into();
    d.insert_result(result, cx);
    // Persist two open chats, with a different chat selected in another workspace.
    let tab = |uid: &str| crate::chat::resume::tab(&d.git.repo, uid.into(), None);
    std::fs::write(
        d.fixture.iced.join("workspaces.json"),
        serde_json::to_vec(&json!({"active_workspace": 0, "workspaces": [
            {"name":"Selected", "abbrev":"S", "dir":d.git.repo, "color":"blue",
             "workspace_uid":"51000000-0000-4000-8000-000000000001",
             "active_tab":0, "tabs":[tab("gpui-510-1")]},
            {"name":"Background", "abbrev":"B", "dir":d.git.repo, "color":"green",
             "workspace_uid":"51000000-0000-4000-8000-000000000002",
             "active_tab":0, "tabs":[tab(&d.parent)]}
        ]}))
        .unwrap(),
    )
    .unwrap();
    d.stop(cx);
    wait_until(cx, |_| HostLock::acquire(&d.fixture.iced).is_ok());
    let temporary = d.fixture.iced.parent().unwrap();
    let program = super::delivery_tests::fake_claude(temporary);
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let bin = home.join(".local/bin/claude");
    std::fs::copy(program, bin).unwrap();
    // This case exercises desktop-owned delivery with an agent-hosted chat.
    let agent_desktop = temporary.join("delivery-agent-desktop");
    std::fs::create_dir(&agent_desktop).unwrap();
    std::fs::copy(
        d.fixture.iced.join("workspaces.json"),
        agent_desktop.join("workspaces.json"),
    )
    .unwrap();
    let agent = Some(crate::chat::agent_fixture::AgentFixture::start(
        &home,
        &agent_desktop,
        temporary,
    ));
    let agent_config = agent.as_ref().unwrap().config.clone();
    cx.update(|cx| cx.set_global(crate::safe_mode::SafeMode(safe)));
    let (restarted, _) = start(&d.fixture, cx);
    d.owner = restarted;
    let services = d
        .owner
        .read_with(cx, |owner, _| owner.host().services().clone());
    cx.update(|cx| {
        gpui_component::init(cx);
        crate::chat::policy::install_live(services, cx).unwrap();
        cx.set_global(crate::task_host::GpuiTaskHost(d.owner.clone()));
    });
    let desktop = d.owner.read_with(cx, |owner, _| owner.fixture_desktop());
    cx.update(|cx| cx.set_global(crate::workspace_config::LiveWorkspaces(desktop)));
    let mut store = crate::preview::tests::guarded_store(&d.fixture.roots.root().join("shell"));
    let model = crate::workspace_config::load_iced_workspaces_from(&mut store, &d.fixture.iced);
    let layout = store.guard.as_ref().unwrap().preview().layout();
    let (shell, cx) = cx.add_window_view(|window, cx| {
        let owner = cx.new(|cx| crate::WorkspaceOwner::new(model, Some(store), cx));
        crate::Shell::with_owner(
            Rc::new(crate::data::LocalData(owner.clone())),
            owner,
            &layout,
            true,
            window,
            cx,
        )
        .unwrap()
    });
    let selected = shell.read_with(cx, |shell, cx| {
        (shell.active_workspace(cx), shell.active(cx).active_session)
    });
    let pane = shell
        .read_with(cx, |shell, cx| {
            shell.owner.read(cx).chats.get(&d.parent).cloned()
        })
        .expect("restored background parent must be registered before any selection");
    // Leave the restored pane unstarted. Delivery must launch it while the
    // task host is leased, then acknowledge only the accepted prompt.
    let connect = |cx: &mut gpui::VisualTestContext| {
        let config = agent_config.clone();
        d.owner.update(cx, |owner, cx| owner.start_fixture_agent_link(config, cx));
        let timeout = Instant::now() + Duration::from_secs(8);
        while !cx.update(|_, cx| crate::local_agent::ready_binding(cx).is_some()) {
            assert!(Instant::now() < timeout, "fixture task-host link failed to become ready");
            cx.executor().advance_clock(Duration::from_millis(10));
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    if !safe {
        connect(cx);
    }
    assert!(!pane.read_with(cx, |pane, _| pane.runtime_ready()));
    let tab = pane.read_with(cx, |pane, _| pane.target().tab_id);
    let chats = vec![
        pane.read_with(cx, |pane, _| gitterm_core::task_host::DeliveryChat {
            tab_id: tab,
            session_uid: pane.target().session_uid,
            chat_session_id: pane.chat_session_id(),
            remote: false,
            streaming: true,
        }),
    ];
    d.owner.update(cx, |owner, _| {
        owner.submit_hook = None;
        if !manual {
            // The result is held until the restored chat can accept a prompt.
            let effects = owner.host_mut().flush_delivery(&chats, tab, true);
            assert!(
                !effects
                    .iter()
                    .any(|effect| matches!(effect, DeliveryEffect::Submit(_)))
            );
            assert!(owner.host().delivery_held(tab, "background-restart"));
        }
    });
    if close_during_save {
        let uid = pane.read_with(cx, |pane, _| pane.target().session_uid);
        let mut idle = chats.clone();
        idle[0].streaming = false;
        let reserve = |owner: &mut TaskHostOwner| {
            owner.host_mut().send_delegation(&idle, tab, "background-restart", &[], true)
                .into_iter().find_map(|effect| match effect {
                    DeliveryEffect::Submit(submission) => Some(submission),
                    _ => None,
                }).expect("reserve delivery")
        };
        d.owner.update(cx, |owner, cx| {
            let first = reserve(owner);
            assert!(owner.submit_to_agent(&first, cx));
            assert!(owner.test_pending_agent_open(&uid));
            // The core can issue a replacement reservation before the old
            // open has finished. The frontend must complete that replacement.
            assert_eq!(
                owner.host_mut().delivery_completed(tab, first.delivery, DeliveryCompletion::Rejected),
                DeliveryReceipt::NotSubmitted
            );
            let second = reserve(owner);
            assert!(owner.submit_to_agent(&second, cx));
            assert!(!owner.host().delivery_pending(tab, second.delivery));
        });
        assert!(pane.update(cx, |pane, cx| pane.close(cx)));
        assert!(!d.owner.read_with(cx, |owner, _| owner.test_pending_agent_open(&uid)));
        assert!(!d.record("background-restart", cx).is_delivered());
        d.stop(cx);
        return;
    }
    if manual {
        d.owner.update(cx, |owner, cx| {
            owner.card_action(
                tab,
                CardAction::SendDelegation {
                    id: "background-restart".into(),
                    finding_ids: vec![],
                },
                cx,
            )
        });
    } else {
        d.tick(cx);
    }
    if safe {
        for _ in 0..3 {
            d.tick(cx);
        }
        assert_eq!(
            shell.read_with(cx, |shell, _| shell
                .browser
                .bar(crate::workspace_bar::Colors::new(true))
                .action),
            Some(crate::workspace_bar::BrowserAction::Open)
        );
        d.owner
            .update(cx, |owner, cx| owner.chat_turn_ended(tab, cx));
        assert!(!pane.read_with(cx, |pane, _| pane.runtime_ready()));
        assert!(pane.read_with(cx, |pane, _| pane.user_prompts().is_empty()));
        let record = TaskStore::load(d.fixture.source())
            .unwrap()
            .delegation("background-restart")
            .unwrap()
            .clone();
        assert!(!record.is_delivered());
        assert!(record.dismissed_at.is_none());
        assert!(d.owner.read_with(cx, |owner, _| {
            owner.host().delivery_held(tab, "background-restart")
        }));
        // A normal launch uses the unchanged path and delivers the same held report.
        cx.update(|_, cx| cx.set_global(crate::safe_mode::SafeMode(false)));
        connect(cx);
        d.tick(cx);
    }
    wait_until(cx, |cx| {
        cx.executor().advance_clock(Duration::from_millis(50));
        d.record("background-restart", cx).is_delivered()
    });
    for _ in 0..3 {
        d.tick(cx);
    }
    wait_until(cx, |_| d.git.repo.join("prompts.jsonl").exists());
    assert!(d.record("background-restart", cx).is_delivered());
    let delivery_echoes = |cx: &mut TestAppContext| {
        use gitterm_core::chat::{state::AgentEvent, types::HarnessEvent};
        pane.read_with(cx, |pane, _| {
            pane.conversation_events()
                .iter()
                .filter(|event| matches!(
                    event,
                    AgentEvent::Harness(HarnessEvent::UserMessageEcho { text, .. })
                        if text.contains("Finished background-restart")
                ))
                .count()
        })
    };
    wait_until(cx, |cx| delivery_echoes(cx) > 0);
    assert_eq!(delivery_echoes(cx), 1);
    assert_eq!(
        std::fs::read_to_string(d.git.repo.join("prompts.jsonl"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    assert_eq!(
        shell.read_with(cx, |shell, cx| {
            (shell.active_workspace(cx), shell.active(cx).active_session)
        }),
        selected
    );
    assert!(
        TaskStore::load(d.fixture.source())
            .unwrap()
            .delegation("background-restart")
            .unwrap()
            .is_delivered()
    );
    pane.update(cx, |pane, cx| pane.close(cx));
    d.stop(cx);
    drop(agent);
}

#[gpui::test]
fn live_card_manual_send_waits_when_auto_tell_is_off(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("live_card_manual_send_waits_when_auto_tell_is_off") {
        return;
    }
    let d = LiveDelivery::new(cx);
    std::fs::write(
        d.fixture.iced.join("settings.json"),
        r#"{"delegations":{"auto_tell":false}}"#,
    )
    .unwrap();
    d.result("manual", cx);
    d.busy(true, cx);
    d.action(
        CardAction::SendDelegation {
            id: "manual".into(),
            finding_ids: vec![],
        },
        cx,
    );
    assert!(d.sent.borrow().is_empty());
    assert!(
        d.owner
            .read_with(cx, |owner, _| owner.host().delivery_held(d.tab, "manual"))
    );
    d.busy(false, cx);
    d.owner
        .update(cx, |owner, cx| owner.chat_turn_ended(d.tab, cx));
    assert_eq!(d.sent.borrow().len(), 1);
    d.action(
        CardAction::SendDelegation {
            id: "manual".into(),
            finding_ids: vec![],
        },
        cx,
    );
    d.tick(cx);
    assert_eq!(d.sent.borrow().len(), 1);
    d.stop(cx);
}

#[gpui::test]
fn live_card_send_selected_findings_and_dismiss(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("live_card_send_selected_findings_and_dismiss") {
        return;
    }
    let d = LiveDelivery::new(cx);
    let review = finished_review("review", &d, cx);
    d.insert_result(review, cx);
    d.action(
        CardAction::SendDelegation {
            id: "review".into(),
            finding_ids: vec!["selected".into()],
        },
        cx,
    );
    assert_eq!(d.sent.borrow().len(), 1);
    let message = &d.sent.borrow()[0].batch.message;
    assert!(message.contains("Selected finding"), "{message}");
    assert!(!message.contains("Unselected finding"), "{message}");
    d.action(
        CardAction::Dismiss(gitterm_gpui_chat::interactions::DismissRequest {
            id: "review".into(),
            label: "Dismiss".into(),
            active: false,
        }),
        cx,
    );
    let record = d.record("review", cx);
    assert!(record.dismissed_at.is_some());
    assert_eq!(record.status, DelegationStatus::Completed);
    d.stop(cx);
}

fn finished_review(id: &str, d: &LiveDelivery, _: &mut TestAppContext) -> Delegation {
    req(json!({
        "delegation_id": id, "kind":"review",
        "parent":{"session_uid":d.parent,"chat_session_id":"placeholder-chat","workspace":"FX","cwd":d.git.repo},
        "child":{"runner":"codex_review","model":"placeholder"}, "brief":"Review the change",
        "target":{"mode":{"type":"uncommitted"}},
        "options":{"user_model_choice":true},
        "status":{"state":"completed"},
        "result":{"findings":{"verdict":"needs_changes","summary":"Review summary","structured":true,"reviewer":{"harness":"codex"},"findings":[
            {"id":"selected","severity":"P1","title":"Selected finding","body":"Fix it"},
            {"id":"unselected","severity":"P2","title":"Unselected finding","body":"Other issue"}
        ]},"reviewed":{"head":"old-reviewed-head","dirty":true,"target_description":"uncommitted"}},
        "created_at":"2026-11-20T12:00:00Z", "updated_at":"2026-11-20T12:01:00Z"
    }))
}

#[gpui::test]
fn live_card_rerun_uses_current_caller_and_fake_runner(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("live_card_rerun_uses_current_caller_and_fake_runner") {
        return;
    }
    let d = LiveDelivery::new(cx);
    let review = finished_review("review", &d, cx);
    d.insert_result(review, cx);
    d.action(
        CardAction::RerunDelegation {
            id: "review".into(),
        },
        cx,
    );
    wait_until(cx, |cx| {
        d.owner.read_with(cx, |owner, _| {
            owner.host().store().as_ref().unwrap().delegations().len() == 2
        })
    });
    let rerun = d.owner.read_with(cx, |owner, _| {
        owner.host().store().as_ref().unwrap().delegations()[1].clone()
    });
    assert_ne!(rerun.delegation_id, "review");
    assert_eq!(rerun.parent.session_uid, d.parent);
    assert!(
        matches!(&rerun.child, gitterm_core::tasks::DelegationChild::CodexReview { model: Some(model), .. } if model == "placeholder")
    );
    wait_until(cx, |cx| {
        d.record(&rerun.delegation_id, cx).status.is_final()
    });
    assert!(d._fake.file("ready", 1).exists());
    assert!(d.record(&rerun.delegation_id, cx).result.is_some());
    assert_eq!(rerun.previous.as_deref(), Some("review"));
    d.stop(cx);
}

#[gpui::test]
fn live_card_cancel_and_stop_tracking_leave_worker_task_untouched(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("live_card_cancel_and_stop_tracking_leave_worker_task_untouched") {
        return;
    }
    let d = LiveDelivery::new(cx);
    // A queued Codex request and a tracked worker: the same dismissal intent
    // cancels each, while only a headless run can be aborted.
    let mut review = finished_review("cancel", &d, cx);
    review.status = DelegationStatus::Requested;
    review.result = None;
    let mut worker = worker_delegation("tracking", "worker", "worker-session");
    worker.parent = review.parent.clone();
    d.owner.update(cx, |owner, _| {
        let store = owner.host_mut().store_mut().as_mut().unwrap();
        store.insert_delegation(review).unwrap();
        store.insert_delegation(worker).unwrap();
    });
    let before = stored_task(&d.owner, "worker", cx);
    for (id, label) in [("cancel", "Cancel"), ("tracking", "Stop tracking")] {
        d.action(
            CardAction::Dismiss(gitterm_gpui_chat::interactions::DismissRequest {
                id: id.into(),
                label: label.into(),
                active: true,
            }),
            cx,
        );
        let record = d.record(id, cx);
        assert_eq!(record.status, DelegationStatus::Cancelled);
        assert!(record.dismissed_at.is_some());
    }
    assert_eq!(stored_task(&d.owner, "worker", cx), before);
    assert!(d.sent.borrow().is_empty());
    d.stop(cx);
}

#[gpui::test]
fn live_delivery_reaches_fake_parent_process_once(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("live_delivery_reaches_fake_parent_process_once") {
        return;
    }
    let mut d = LiveDelivery::new(cx);
    let saved = crate::chat::SavedChat {
        uid: "synthetic-requester".into(),
        cwd: d.git.outside.clone(),
        provider: d.fixture.roots.provider(),
        session_id: None,
        records: vec![],
    };
    let (pane, window) = cx.add_window_view(|window, cx| {
        crate::chat::ChatPane::history(crate::chat::RuntimeShutdown::new(), saved, window, cx)
    });
    let program = super::delivery_tests::fake_claude(d.fixture.iced.parent().unwrap());
    pane.update_in(window, |pane, window, cx| {
        pane.start_fake_runtime(d.fixture.roots.clone(), &program, window, cx)
    })
    .unwrap();
    d.parent = pane.read_with(cx, |pane, _| pane.target().session_uid);
    d.tab = pane.read_with(cx, |pane, _| pane.target().tab_id);
    d.chats.owner.update(cx, |owner, _| {
        owner.chats.clear();
        owner.chats.insert(d.parent.clone(), pane.clone());
    });
    d.owner.update(cx, |owner, _| owner.submit_hook = None);
    wait_until(cx, |cx| pane.read_with(cx, |pane, _| pane.runtime_ready()));
    d.result("real-channel", cx);
    // UID matches even though this is a fresh conversation.
    d.tick(cx);
    wait_until(cx, |_| d.git.outside.join("prompts.jsonl").exists());
    for _ in 0..3 {
        d.tick(cx);
    }
    assert_eq!(pane.read_with(cx, |pane, _| pane.user_prompts().len()), 1);
    let prompts = std::fs::read_to_string(d.git.outside.join("prompts.jsonl")).unwrap();
    assert_eq!(prompts.lines().count(), 1);
    assert!(prompts.contains("Finished real-channel"));
    assert!(d.record("real-channel", cx).is_delivered());
    pane.update(cx, |pane, cx| pane.close(cx));
    d.stop(cx);
}

#[gpui::test]
fn live_delivery_moved_head_matches_iced_banner_and_delivery(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("live_delivery_moved_head_matches_iced_banner_and_delivery") {
        return;
    }
    let d = LiveDelivery::new(cx);
    let mut review = finished_review("moved", &d, cx);
    let old_head = gitterm_core::delegations::current_head(&d.git.repo).unwrap();
    review
        .result
        .as_mut()
        .unwrap()
        .reviewed
        .as_mut()
        .unwrap()
        .head = old_head;
    git(
        &d.git.repo,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            "Moved head",
        ],
    );
    let new_head = gitterm_core::delegations::current_head(&d.git.repo).unwrap();
    let card = gitterm_gpui_chat::delegation::DelegationCard {
        delegation: review.clone(),
        activity: None,
        held: false,
        worker: None,
        checkout_head: Some(new_head),
    };
    assert!(card.parts().iter().any(|part| matches!(part, gitterm_gpui_chat::delegation::CardPart::Banner(text) if text.starts_with("The branch has moved since"))));
    d.insert_result(review, cx);
    d.tick(cx);
    assert!(d.record("moved", cx).is_delivered());
    d.tick(cx);
    assert_eq!(d.sent.borrow().len(), 1);
    d.stop(cx);
}

#[gpui::test]
fn live_card_cancel_stops_fake_running_consult(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("live_card_cancel_stops_fake_running_consult") {
        return;
    }
    let d = LiveDelivery::new(cx);
    let program = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".local/bin/codex");
    let script = std::fs::read_to_string(&program).unwrap();
    // Keep the fake exec alive after its thread starts, so Cancel must stop
    // its actual process group and ignore the subsequent completion.
    let script = script.replace(
        "  echo '{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}'",
        "  exec /bin/sleep 60",
    );
    assert!(script.contains("  exec /bin/sleep 60"));
    std::fs::write(&program, script).unwrap();
    d.owner
        .read_with(cx, |owner, _| owner.claude_mcp_servers(&d.parent));
    let result = dispatch_as(
        cx,
        &d.sender,
        TaskControlOperation::RequestConsult(req(json!({
            "brief":"Wait for cancellation", "checkout":d.git.repo, "model":"placeholder"
        }))),
        Some(&d.parent),
    )
    .unwrap();
    let id = result["delegation_id"].as_str().unwrap();
    wait_until(cx, |cx| {
        d.record(id, cx).status == DelegationStatus::Running
    });
    let pid: u32 = d._fake.text("pid", 1).trim().parse().unwrap();
    d.action(
        CardAction::Dismiss(gitterm_gpui_chat::interactions::DismissRequest {
            id: id.into(),
            label: "Cancel".into(),
            active: true,
        }),
        cx,
    );
    wait_until(cx, |_| {
        gitterm_core::worker_process::macos::info(pid)
            .unwrap()
            .is_none()
    });
    let record = d.record(id, cx);
    assert_eq!(record.status, DelegationStatus::Cancelled);
    assert!(record.dismissed_at.is_some());
    d.tick(cx);
    assert!(d.sent.borrow().is_empty());
    d.stop(cx);
}

#[gpui::test]
fn safe_mode_leaves_old_codex_requests_queued_while_new_requests_run(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("safe_mode_leaves_old_codex_requests_queued_while_new_requests_run") {
        return;
    }
    let d = LiveDelivery::new(cx);
    let mut old = finished_review("old-queued", &d, cx);
    old.status = DelegationStatus::Requested;
    old.result = None;
    d.owner.update(cx, |owner, _| {
        owner
            .host_mut()
            .store_mut()
            .as_mut()
            .unwrap()
            .insert_delegation(old)
            .unwrap()
    });
    cx.update(|cx| cx.set_global(crate::safe_mode::SafeMode(true)));
    d.owner.update(cx, |owner, cx| owner.start_queued_runs(cx));
    assert_eq!(
        d.record("old-queued", cx).status,
        DelegationStatus::Requested
    );
    assert!(!d._fake.file("ready", 1).exists());
    // The same caller can request new work without admitting or failing the saved request.
    d.insert_result(finished_review("rerun-source", &d, cx), cx);
    d.action(
        CardAction::RerunDelegation {
            id: "rerun-source".into(),
        },
        cx,
    );
    wait_until(cx, |cx| {
        d.owner.read_with(cx, |owner, _| {
            owner.host().store().as_ref().unwrap().delegations().len() == 3
        })
    });
    let new = d.owner.read_with(cx, |owner, _| {
        owner.host().store().as_ref().unwrap().delegations()[2]
            .delegation_id
            .clone()
    });
    wait_until(cx, |cx| d.record(&new, cx).status.is_final());
    d.tick(cx);
    assert!(d.record(&new, cx).is_delivered());
    assert!(!d.record("rerun-source", cx).is_delivered());
    assert_eq!(
        d.record("old-queued", cx).status,
        DelegationStatus::Requested
    );
    d.stop(cx);
}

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
    let d = LiveDelivery::new(cx);
    let link = Arc::new(Link::default());
    let mut events = Vec::new();
    let mut outputs = Vec::new();
    for _ in 0..2 {
        let (commands, output) = mpsc::unbounded_channel();
        let (sender, receiver) = mpsc::unbounded_channel();
        link.connections.lock().unwrap().push_back(Connection {
            agent: crate::local_agent::agent_under(&d.fixture.iced).unwrap(),
            client: Arc::new(crate::remote_client::Offline),
            commands,
            events: receiver,
        });
        events.push(sender);
        outputs.push(output);
    }
    d.owner.update(cx, |owner, cx| {
        owner.test_replace_agent_link(link.clone(), cx)
    });
    wait_until(cx, |_| !link.hellos.lock().unwrap().is_empty());
    let expected = d.owner.read_with(cx, |owner, _| {
        (
            owner.task_endpoint().unwrap(),
            owner.browser_endpoint().unwrap(),
            owner.host().services().task_mcp().token().to_owned(),
        )
    });
    {
        let hellos = link.hellos.lock().unwrap();
        let hello = &hellos[0];
        assert_eq!(hello.task_mcp_url, expected.0);
        assert_eq!(hello.browser_mcp_url, expected.1);
        assert_eq!(hello.task_mcp_token, expected.2);
        assert!(!hello.browser_mcp_token.is_empty());
        assert_eq!(hello.app_pid, std::process::id());
        assert!(!hello.app_version.is_empty());
    }
    let uid = uuid::Uuid::new_v4().to_string();
    let registration = Event::Registered {
        session_uid: uid.clone(),
        agent_chat_id: "agent-handle".into(),
        claude_session_id: None,
        workspace: "FX".into(),
        cwd: d.git.repo.clone(),
    };
    events[0].send(registration.clone()).unwrap();
    wait_until(cx, |cx| {
        cx.executor().advance_clock(Duration::from_millis(20));
        matches!(outputs[0].try_recv(), Ok(Command::Ack { .. }))
    });
    assert!(dispatch_as(cx, &d.sender, TaskControlOperation::PlanLimits, Some(&uid)).is_err());
    events[0].send(Event::ReplayDone { task_host_error: String::new() }).unwrap();
    wait_until(cx, |cx| {
        cx.executor().advance_clock(Duration::from_millis(20));
        matches!(outputs[0].try_recv(), Ok(Command::Ready))
    });
    assert!(dispatch_as(cx, &d.sender, TaskControlOperation::PlanLimits, Some(&uid)).is_ok());
    // A remote stream closes on its runtime thread, while the foreground
    // receiver is parked. Its sender must not retain a GPUI task waker.
    let disconnected = events.remove(0);
    std::thread::spawn(move || drop(disconnected)).join().unwrap();
    wait_until(cx, |cx| {
        cx.executor().advance_clock(Duration::from_millis(20));
        dispatch_as(cx, &d.sender, TaskControlOperation::PlanLimits, Some(&uid)).is_err()
    });
    wait_until(cx, |cx| {
        cx.executor().advance_clock(Duration::from_millis(100));
        link.hellos.lock().unwrap().len() >= 2
    });
    events[0].send(registration).unwrap();
    events[0].send(Event::ReplayDone { task_host_error: String::new() }).unwrap();
    wait_until(cx, |cx| {
        cx.executor().advance_clock(Duration::from_millis(20));
        matches!(outputs[1].try_recv(), Ok(Command::Ready))
    });
    assert!(dispatch_as(cx, &d.sender, TaskControlOperation::PlanLimits, Some(&uid)).is_ok());
    events[0]
        .send(Event::Unregistered {
            session_uid: uid.clone(),
        })
        .unwrap();
    wait_until(cx, |cx| {
        cx.executor().advance_clock(Duration::from_millis(20));
        dispatch_as(cx, &d.sender, TaskControlOperation::PlanLimits, Some(&uid)).is_err()
    });
    d.stop(cx);
}

#[gpui::test]
fn tru150_terminal_caller_uid_collision_is_rejected(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    if child("tru150_terminal_caller_uid_collision_is_rejected") {
        return;
    }
    use crate::local_agent::{Command, Connection, Event};
    let d = LiveDelivery::new(cx);
    let uid = uuid::Uuid::new_v4().to_string();
    let (commands, mut output) = tokio::sync::mpsc::unbounded_channel();
    let (_events, receiver) = tokio::sync::mpsc::unbounded_channel();
    d.owner.update(cx, |owner, cx| {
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
                    cwd: d.git.repo.clone(),
                    remote: false,
                    home: d.git.root.clone(),
                    repos: vec![d.git.repo.clone()],
                },
                workspace_uid: 1,
                local_root: Some(d.git.root.clone()),
            });
        let (generation, _) = owner.agent_connected(
            Connection {
                agent: crate::local_agent::agent_under(&d.fixture.iced).unwrap(),
                client: Arc::new(crate::remote_client::Offline),
                commands,
                events: receiver,
            },
            cx,
        );
        owner.agent_event(
            generation,
            Event::Registered {
                session_uid: uid.clone(),
                agent_chat_id: "intruder".into(),
                claude_session_id: None,
                workspace: "FX".into(),
                cwd: d.git.repo.clone(),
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
    d.stop(cx);
}

#[gpui::test]
fn tru150_busy_manual_agent_send_is_durable_with_auto_delivery_off(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    if child("tru150_busy_manual_agent_send_is_durable_with_auto_delivery_off") {
        return;
    }
    use crate::local_agent::{Command, Connection, Event};
    let d = LiveDelivery::new(cx);
    std::fs::write(
        d.fixture.iced.join("settings.json"),
        br#"{"delegations":{"auto_tell":false}}"#,
    )
    .unwrap();
    let uid = uuid::Uuid::new_v4().to_string();
    let registration = Event::Registered {
        session_uid: uid.clone(),
        agent_chat_id: "busy-agent".into(),
        claude_session_id: None,
        workspace: "FX".into(),
        cwd: d.git.repo.clone(),
    };
    let connect = |cx: &mut TestAppContext| {
        let (commands, output) = tokio::sync::mpsc::unbounded_channel();
        let (_events, receiver) = tokio::sync::mpsc::unbounded_channel();
        let generation = d.owner.update(cx, |owner, cx| {
            let (generation, _) = owner.agent_connected(
                Connection {
                    agent: crate::local_agent::agent_under(&d.fixture.iced).unwrap(),
                    client: Arc::new(crate::remote_client::Offline),
                    commands,
                    events: receiver,
                },
                cx,
            );
            owner.agent_event(generation, registration.clone(), cx);
            owner.agent_event(generation, Event::ReplayDone { task_host_error: String::new() }, cx);
            generation
        });
        (generation, output)
    };
    let (generation, mut output) = connect(cx);
    assert!(matches!(output.try_recv(), Ok(Command::Ack { .. })));
    assert_eq!(output.try_recv().unwrap(), Command::Ready);
    d.owner.update(cx, |owner, cx| {
        owner.agent_event(
            generation,
            Event::State {
                session_uid: uid.clone(),
                busy: true,
                turn_ended: false,
                acp_attention: None,
                acp_awaiting_input: None,
                rate_limit_json: None,
            },
            cx,
        )
    });
    let mut result = worker_delegation("manual-agent", "worker", "child-manual");
    result.parent = gitterm_core::tasks::DelegationParent {
        session_uid: uid.clone(),
        chat_session_id: None,
        workspace: "FX".into(),
        cwd: d.git.repo.clone(),
    };
    result.result = Some(DelegationResult {
        handoff: Some(TaskHandoff {
            summary: "selected manual result".into(),
            decisions: vec![],
            next_steps: vec![],
            blockers: vec![],
            updated_by_session_id: None,
            updated_at: "t1".into(),
        }),
        ..Default::default()
    });
    d.insert_result(result, cx);
    d.owner.update(cx, |owner, cx| {
        owner.card_action(
            usize::MAX,
            CardAction::SendDelegation {
                id: "manual-agent".into(),
                finding_ids: vec![],
            },
            cx,
        )
    });
    let first = match output.try_recv().unwrap() {
        Command::Deliver(delivery) => delivery,
        other => panic!("{other:?}"),
    };
    d.owner.update(cx, |owner, cx| {
        owner.agent_event(
            generation,
            Event::DeliveryResult {
                id: first.id.clone(),
                status: "held".into(),
                detail: String::new(),
            },
            cx,
        )
    });
    assert!(!d.record("manual-agent", cx).is_delivered());
    d.owner.update(cx, |owner, cx| {
        owner.agent_disconnected(cx);
        owner.agent_event(
            generation,
            Event::DeliveryResult {
                id: first.id.clone(),
                status: "delivered".into(),
                detail: "late receipt on disconnected link".into(),
            },
            cx,
        );
    });
    d.tick(cx);
    assert!(!d.record("manual-agent", cx).is_delivered());
    let saved = TaskStore::load(d.fixture.source()).unwrap();
    assert_eq!(
        saved.pending_agent_deliveries()
            .iter()
            .map(|delivery| &delivery.id)
            .collect::<Vec<_>>(),
        [&first.id],
        "the outbox retains exactly the unresolved receipt"
    );
    d.owner.update(cx, |owner, cx| {
        owner.test_restart_agent_delivery(d.sender.clone(), cx)
    });
    let (generation, mut output) = connect(cx);
    assert!(matches!(output.try_recv(), Ok(Command::Ack { .. })));
    assert_eq!(output.try_recv().unwrap(), Command::Ready);
    let retry = match output.try_recv().unwrap() {
        Command::Deliver(delivery) => delivery,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        retry, first,
        "busy manual selection keeps its ID and exact prompt through restart"
    );
    d.owner.update(cx, |owner, cx| {
        owner.agent_event(
            generation,
            Event::DeliveryResult {
                id: retry.id,
                status: "delivered".into(),
                detail: String::new(),
            },
            cx,
        )
    });
    assert!(d.record("manual-agent", cx).is_delivered());
    d.stop(cx);
}
