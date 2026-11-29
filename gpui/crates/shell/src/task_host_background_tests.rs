// Placeholder-only, isolated live_writes subprocess fixtures.
fn edit_background_store(
    owner: &Entity<TaskHostOwner>,
    cx: &mut TestAppContext,
    edit: impl FnOnce(&mut serde_json::Value),
) {
    owner.update(cx, |owner, _| {
        let path = owner.host().store().as_ref().unwrap().path().to_path_buf();
        let mut document = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        edit(&mut document);
        std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        owner
            .host_mut()
            .replace_store(Some(TaskStore::load(path).unwrap()));
    });
}

#[gpui::test]
fn tru274_row58_restores_queued_launches_oldest_first_and_fails_missing_presets(
    cx: &mut TestAppContext,
) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_row58_restores_queued_launches_oldest_first_and_fails_missing_presets") {
        return;
    }
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    fresh_limits(&fixture, true);
    let mut tasks = Vec::new();
    for (id, date, preset) in [
        ("later", "2026-11-20T12:01:00Z", Some("Codex")),
        ("first", "2026-11-20T12:00:00Z", Some("Claude")),
        ("missing", "2026-11-20T12:02:00Z", Some("Missing")),
        ("unsupported", "2026-11-20T12:03:00Z", None),
    ] {
        let mut task = task_at(id, TaskLifecycle::Queued, &git.repo);
        task.updated_at = date.into();
        task.harness =
            preset.map(|name| req(json!({"kind":{"kind":"terminal_preset","preset_name":name}})));
        tasks.push(task);
    }
    fixture.write_iced(tasks, vec![]);
    let (owner, _) = start(&fixture, cx);
    fake.prepare_recorder(&owner, cx);
    let queue = owner.read_with(cx, |owner, _| owner.host().launch_queue().to_vec());
    assert_eq!(
        queue.iter().map(|q| q.task_id.as_str()).collect::<Vec<_>>(),
        ["first", "later"]
    );
    assert!(
        queue
            .iter()
            .all(|q| !q.user_model_choice && q.origin == TaskLaunchOrigin::Agent)
    );
    let saved = TaskStore::load(fixture.source()).unwrap();
    assert_eq!(
        saved.get("missing").unwrap().lifecycle,
        TaskLifecycle::Failed
    );
    assert!(
        saved
            .get("missing")
            .unwrap()
            .last_error
            .as_ref()
            .unwrap()
            .contains("Missing")
    );
    assert_eq!(
        saved.get("unsupported").unwrap().last_error.as_deref(),
        Some("Queued task has no supported terminal preset; select an agent to restart it")
    );
    owner.update(cx, |owner, cx| owner.live_worker_tick(cx));
    assert!(!fake.file("ready", 1).exists());
    fresh_limits(&fixture, false);
    owner.update(cx, |owner, cx| {
        owner.test_reset_plan_limits(&fixture.iced);
        owner.live_worker_tick(cx);
    });
    wait_until(cx, |_| fake.file("ready", 1).exists());
    owner.update(cx, |owner, cx| owner.quit(cx));
}

#[gpui::test]
fn tru274_row69_startup_records_conversation_and_reports_after_30_seconds(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_row69_startup_records_conversation_and_reports_after_30_seconds") {
        return;
    }
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    fresh_limits(&fixture, false);
    let (owner, sender) = start(&fixture, cx);
    fake.prepare_recorder(&owner, cx);
    let created = create(cx, &sender, &git.repo);
    let task = created["task_id"].as_str().unwrap();
    let launched = launch_live(cx, &sender, task, "Codex").unwrap();
    let session = launched["session_id"].as_str().unwrap();
    wait_until(cx, |_| fake.file("ready", 1).exists());
    owner.update(cx, |owner, _| {
        owner.own_worker(worker_delegation("watchdog", task, session))
    });
    // Discovery follows the open worker's cwd, like Iced's tab.repo_path,
    // even when the task record now names a different prepared checkout.
    edit_background_store(&owner, cx, |doc| {
        doc["tasks"][0]["worktree"]["path"] = json!(git.repo)
    });
    let mut clock = Instant::now();
    let mut tick = |cx: &mut TestAppContext| {
        clock += Duration::from_secs(5);
        owner.update(cx, |owner, cx| owner.poll_task_watchdogs_at(clock, cx));
    };
    let record = stored_task(&owner, task, cx).sessions[0].clone();
    assert_eq!(
        record.objective_delivery,
        gitterm_core::tasks::ObjectiveDeliveryState::Pending
    );
    let day = PathBuf::from(std::env::var_os("HOME").unwrap())
        .join(".codex/sessions")
        .join(chrono::Local::now().format("%Y/%m/%d").to_string());
    std::fs::create_dir_all(&day).unwrap();
    let transcript = [
        json!({"timestamp": record.created_at, "type":"session_meta", "payload":{"id":"placeholder-started", "cwd":created["worktree"]["path"], "originator":"codex_cli_rs"}}),
        json!({"type":"response_item", "payload":{"type":"message", "role":"user", "content":[{"type":"input_text","text":format!("GitTerm task session: {session}")}]}}),
    ].iter().map(|v| v.to_string()).collect::<Vec<_>>().join("\n");
    std::fs::write(day.join("rollout-placeholder.jsonl"), transcript).unwrap();
    wait_until(cx, |cx| {
        tick(cx);
        stored_task(&owner, task, cx).sessions[0]
            .conversation
            .is_some()
    });
    let confirmed = stored_task(&owner, task, cx).sessions[0].clone();
    assert_eq!(
        confirmed.conversation.unwrap().session_id,
        "placeholder-started"
    );
    assert_eq!(
        confirmed.objective_delivery,
        gitterm_core::tasks::ObjectiveDeliveryState::Delivered
    );
    // Fake wall clock via persisted start time; no sleeps or real providers.
    edit_background_store(&owner, cx, |doc| {
        doc["tasks"][0]["sessions"][0]["objective_delivery"] = json!("pending");
        doc["tasks"][0]["sessions"][0]["conversation"] = serde_json::Value::Null;
        doc["tasks"][0]["sessions"][0]["created_at"] =
            json!((chrono::Utc::now() - chrono::Duration::seconds(29)).to_rfc3339());
    });
    std::fs::remove_file(day.join("rollout-placeholder.jsonl")).unwrap();
    tick(cx);
    settle(cx);
    assert!(stored_task(&owner, task, cx).handoff.is_none());
    edit_background_store(&owner, cx, |doc| {
        doc["tasks"][0]["sessions"][0]["created_at"] =
            json!((chrono::Utc::now() - chrono::Duration::seconds(31)).to_rfc3339())
    });
    wait_until(cx, |cx| {
        tick(cx);
        stored_task(&owner, task, cx).handoff.is_some()
    });
    let blocked = stored_task(&owner, task, cx);
    assert!(blocked.handoff.as_ref().unwrap().summary.starts_with(
        "Worker stuck at startup: no harness session appeared within 30 seconds\n\nScreen tail:"
    ));
    assert_eq!(blocked.lifecycle, TaskLifecycle::WaitingForInput);
    tick(cx);
    settle(cx);
    assert_eq!(stored_task(&owner, task, cx).handoff, blocked.handoff);
    owner.update(cx, |owner, cx| owner.quit(cx));
}

#[gpui::test]
fn tru274_row70_stable_prompt_reports_at_60_seconds_once(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_row70_stable_prompt_reports_at_60_seconds_once") {
        return;
    }
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    let bin = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".local/bin/codex");
    let script = std::fs::read_to_string(&bin).unwrap().replace(
        "printf ready",
        "printf 'Would you like to proceed?\\n'\nprintf ready",
    );
    std::fs::write(&bin, script).unwrap();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    fresh_limits(&fixture, false);
    let (owner, sender) = start(&fixture, cx);
    fake.prepare_recorder(&owner, cx);
    let created = create(cx, &sender, &git.repo);
    let task = created["task_id"].as_str().unwrap();
    let launched = launch_live(cx, &sender, task, "Codex").unwrap();
    let session = launched["session_id"].as_str().unwrap();
    wait_until(cx, |_| fake.file("ready", 1).exists());
    owner.update(cx, |owner, _| {
        owner.own_worker(worker_delegation("prompt-watch", task, session))
    });
    edit_background_store(&owner, cx, |doc| {
        doc["tasks"][0]["sessions"][0]["objective_delivery"] = json!("delivered")
    });
    // The clock is explicit: spinner redraws do not reset PromptWatch.
    let origin = Instant::now();
    owner.update(cx, |owner, cx| {
        owner.poll_task_watchdogs_at(origin + Duration::from_secs(4), cx)
    });
    let now = origin + Duration::from_secs(5);
    owner.update(cx, |owner, cx| owner.poll_task_watchdogs_at(now, cx));
    settle(cx);
    owner.update(cx, |owner, cx| {
        owner.poll_task_watchdogs_at(now + Duration::from_secs(55), cx)
    });
    assert!(stored_task(&owner, task, cx).handoff.is_none());
    owner.update(cx, |owner, cx| {
        owner.poll_task_watchdogs_at(now + Duration::from_secs(59), cx)
    });
    assert!(stored_task(&owner, task, cx).handoff.is_none());
    owner.update(cx, |owner, cx| {
        owner.poll_task_watchdogs_at(now + Duration::from_secs(60), cx)
    });
    let blocked = stored_task(&owner, task, cx);
    assert_eq!(
        blocked.handoff.as_ref().unwrap().blockers,
        ["Worker waiting at a prompt for 60 seconds without progress"]
    );
    assert!(
        blocked
            .handoff
            .as_ref()
            .unwrap()
            .summary
            .contains("Would you like to proceed?")
    );
    assert_eq!(blocked.lifecycle, TaskLifecycle::WaitingForInput);
    owner.update(cx, |owner, cx| {
        owner.poll_task_watchdogs_at(now + Duration::from_secs(120), cx)
    });
    assert_eq!(stored_task(&owner, task, cx).handoff, blocked.handoff);
    owner.update(cx, |owner, cx| owner.quit(cx));
}

#[gpui::test]
fn tru274_row68_held_runs_ignore_ticks_and_start_on_request_completion_dismissal(
    cx: &mut TestAppContext,
) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_row68_held_runs_ignore_ticks_and_start_on_request_completion_dismissal") {
        return;
    }
    let d = LiveDelivery::new(cx);
    d.owner
        .update(cx, |owner, _| owner.pause_live_worker_tick());
    d.owner
        .read_with(cx, |owner, _| owner.claude_mcp_servers(&d.parent));
    std::fs::write(
        d.fixture.iced.join("settings.json"),
        serde_json::to_vec(&json!({"review":{"max_concurrent_reviews":1}})).unwrap(),
    )
    .unwrap();
    let consult = |cx: &mut TestAppContext| {
        dispatch_as(cx, &d.sender, TaskControlOperation::RequestConsult(req(json!({"brief":"Placeholder question", "checkout":d.git.repo, "model":"placeholder"}))), Some(&d.parent)).unwrap()["delegation_id"].as_str().unwrap().to_string()
    };
    let limits = |held, cx: &mut TestAppContext| {
        fresh_limits(&d.fixture, held);
        d.owner
            .update(cx, |owner, _| owner.test_reset_plan_limits(&d.fixture.iced));
    };
    let ticks = |cx: &mut TestAppContext| {
        for _ in 0..3 {
            d.owner.update(cx, |owner, cx| owner.live_worker_tick(cx));
            settle(cx);
        }
    };
    limits(true, cx);
    let held = consult(cx);
    assert_eq!(d.record(&held, cx).status, DelegationStatus::Requested);
    limits(false, cx);
    ticks(cx);
    assert_eq!(
        d.record(&held, cx).status,
        DelegationStatus::Requested,
        "cleared limits never start paid runs on ticks"
    );
    // A new request admits the old request as well as the new one.
    let requested = consult(cx);
    wait_until(cx, |cx| {
        d.record(&held, cx).status.is_final() && d.record(&requested, cx).status.is_final()
    });
    // Hold one fake process so completion is a separately observed event.
    let bin = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".local/bin/codex");
    let gate = d._fake.trace.path().join("hold-exec");
    let script = std::fs::read_to_string(&bin).unwrap().replace(
        "  cat >",
        &format!(
            "  while [ -f '{}' ]; do /bin/sleep 0.02; done\n  cat >",
            gate.display()
        ),
    );
    std::fs::write(&bin, script).unwrap();
    std::fs::write(&gate, "placeholder").unwrap();
    let running = consult(cx);
    wait_until(cx, |_| d._fake.file("ready", 3).exists());
    limits(true, cx);
    let completion = consult(cx);
    limits(false, cx);
    ticks(cx);
    assert_eq!(
        d.record(&completion, cx).status,
        DelegationStatus::Requested
    );
    std::fs::remove_file(&gate).unwrap();
    wait_until(cx, |cx| {
        d.record(&running, cx).status.is_final() && d.record(&completion, cx).status.is_final()
    });
    limits(true, cx);
    let dismissed_trigger = consult(cx);
    let dismissed = consult(cx);
    limits(false, cx);
    ticks(cx);
    assert_eq!(
        d.record(&dismissed_trigger, cx).status,
        DelegationStatus::Requested
    );
    d.action(
        CardAction::Dismiss(gitterm_gpui_chat::interactions::DismissRequest {
            id: dismissed,
            label: "Cancel".into(),
            active: true,
        }),
        cx,
    );
    wait_until(cx, |cx| d.record(&dismissed_trigger, cx).status.is_final());
    d.stop(cx);
}

#[gpui::test]
fn tru274_w2_row72_run_results_light_background_parent(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_w2_row72_run_results_light_background_parent") {
        return;
    }
    let d = LiveDelivery::new(cx);
    d.chats.owner.update(cx, |owner, _| {
        owner.notifications = Some(crate::notifications::Notifications::new(Instant::now()));
    });
    d.owner
        .read_with(cx, |owner, _| owner.claude_mcp_servers(&d.parent));
    for failed in [false, true] {
        if failed {
            let bin = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".local/bin/codex");
            std::fs::write(bin, "#!/bin/sh\ncat >/dev/null\nexit 1\n").unwrap();
        }
        for review in [false, true] {
            let op = if review {
                TaskControlOperation::RequestReview(req(
                    json!({"target":"uncommitted","checkout":d.git.repo,"model":"placeholder"}),
                ))
            } else {
                TaskControlOperation::RequestConsult(req(
                    json!({"brief":"Placeholder question","checkout":d.git.repo,"model":"placeholder"}),
                ))
            };
            let result = dispatch_as(cx, &d.sender, op, Some(&d.parent)).unwrap();
            let id = result["delegation_id"].as_str().unwrap();
            wait_until(cx, |cx| d.record(id, cx).status.is_final());
            settle(cx);
            let kind = if review {
                gitterm_core::tasks::DelegationKind::Review
            } else {
                gitterm_core::tasks::DelegationKind::Consult
            };
            let expected = if failed {
                gitterm_core::attention::AttentionReason::DelegationFailed(kind)
            } else {
                gitterm_core::attention::AttentionReason::DelegationReady(kind)
            };
            assert_eq!(
                d.pane(cx)
                    .read_with(cx, |p, _| p.notification_attention.test_reason()),
                Some(expected)
            );
            assert!(
                TaskStore::load(d.fixture.source())
                    .unwrap()
                    .delegation(id)
                    .unwrap()
                    .status
                    .is_final()
            );
            d.pane(cx)
                .update(cx, |p, _| p.notification_attention.visit());
        }
    }
    d.stop(cx);
}

#[gpui::test]
fn tru274_w2_row74_tick_acknowledges_only_task_in_view(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_w2_row74_tick_acknowledges_only_task_in_view") {
        return;
    }
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    fixture.write_iced(
        vec![
            task_at("front", TaskLifecycle::Ready, &git.worktree),
            task_at("background", TaskLifecycle::Ready, &git.repo),
        ],
        vec![],
    );
    let (host, _) = start(&fixture, cx);
    let (shell, vcx) = caller_shell(&fixture, &host, cx);
    let _chat = add_caller_chat(&shell, &host, &fixture, vcx);
    shell.update(vcx, |s, _| {
        let state = s.workspaces.first_mut().unwrap();
        state.active_session = Some(state.sessions.last().unwrap().id);
    });
    let owner = shell.read_with(vcx, |s, _| s.owner.clone());
    owner.update(vcx, |o, _| {
        let mut state = crate::notifications::Notifications::new(Instant::now());
        state.enabled = false;
        o.notifications = Some(state);
    });
    let _tick = owner.update(vcx, |_, cx| crate::notifications::start(cx));
    shell.update_in(vcx, |s, _, cx| {
        s.selected_task = Some("front".into());
        s.sync_notification_panes(cx);
    });
    vcx.run_until_parked();
    for reason in [
        "completed_unread",
        "interrupted",
        "requires_input",
        "ready_for_review",
    ] {
        host.update(vcx, |h, _| {
            let path = h.host().store().as_ref().unwrap().path().to_owned();
            let mut doc: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            for task in doc["tasks"].as_array_mut().unwrap() {
                task["attention"] =
                    json!({"reason":reason,"unread":true,"since":"2026-11-20T12:00:00Z"});
            }
            std::fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
            h.host_mut()
                .replace_store(Some(TaskStore::load(path).unwrap()));
        });
        vcx.executor().advance_clock(Duration::from_millis(200));
        vcx.run_until_parked();
        wait_until(vcx, |_| {
            !TaskStore::load(fixture.source())
                .unwrap()
                .get("front")
                .unwrap()
                .attention
                .unread
        });
        let saved = TaskStore::load(fixture.source()).unwrap();
        assert!(!saved.get("front").unwrap().attention.unread, "{reason}");
        assert!(saved.get("background").unwrap().attention.unread);
        assert_eq!(
            saved.get("front").unwrap().attention.reason.is_none(),
            reason == "completed_unread"
        );
    }
    host.update(vcx, |h, cx| h.quit(cx));
}

#[gpui::test]
fn tru274_w2_row76_index_load_links_task_conversations(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_w2_row76_index_load_links_task_conversations") {
        return;
    }
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let (chats, _) = open_live_caller(&fixture, &git, cx);
    fixture.write_iced(
        vec![task_at("linked", TaskLifecycle::Ready, &git.worktree)],
        vec![],
    );
    let (host, _) = start(&fixture, cx);
    cx.update(|cx| {
        cx.set_global(crate::task_host::GpuiTaskHost(host.clone()));
        cx.global_mut::<crate::work_sidebar::IcedWorkSource>().workspaces[0].tabs = vec![req(json!({"dir":git.worktree,"chat_session_id":"placeholder-open","task_id":"linked","task_session_id":"open-task-session"}))];
    });
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let dir = home.join(".claude/projects/placeholder");
    std::fs::create_dir_all(&dir).unwrap();
    for (id, cwd, title) in [
        ("placeholder-open", &git.worktree, "Placeholder title"),
        ("placeholder-closed", &git.worktree, ""),
        ("placeholder-other", &git.repo, "Other"),
    ] {
        let lines = [json!({"type":"user","cwd":cwd,"timestamp":"2026-11-20T12:00:00Z","message":{"content":"Placeholder question"}}), json!({"type":"ai-title","aiTitle":title})].iter().map(ToString::to_string).collect::<Vec<_>>().join("\n");
        std::fs::write(dir.join(format!("{id}.jsonl")), lines).unwrap();
    }
    let codex = home.join(".codex/sessions/2026/11/20/rollout-placeholder.jsonl");
    std::fs::create_dir_all(codex.parent().unwrap()).unwrap();
    let lines = [
        json!({"type":"session_meta","payload":{"id":"placeholder-codex","cwd":git.worktree,"originator":"codex-tui"}}),
        json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Placeholder Codex question"}]}}),
    ].iter().map(ToString::to_string).collect::<Vec<_>>().join("\n");
    std::fs::write(codex, lines).unwrap();
    let saved = cx.read(|cx| {
        cx.global::<crate::work_sidebar::IcedWorkSource>()
            .workspaces[0]
            .clone()
    });
    std::fs::write(
        fixture.iced.join("workspaces.json"),
        serde_json::to_vec(&json!({"active_workspace":0,"workspaces":[saved]})).unwrap(),
    )
    .unwrap();
    let source = cx.read(|cx| crate::data::TaskSource::resolve(&fixture.iced, cx));
    let data = crate::data::IcedWorkData::read_with_progress(
        &fixture.iced,
        &source,
        Some(&home),
        1,
        &saved,
        gitterm_core::work::summary::Focus::Latest,
        None,
        true,
        |_| {},
    )
    .unwrap();
    let sidebar = cx.new(|_| crate::work_sidebar::task_host_index_fixture::seed(data));
    sidebar.update(cx, |s, cx| s.load(true, cx));
    wait_until(cx, |cx| sidebar.read_with(cx, |s, _| s.has_loaded()));
    wait_until(cx, |_| {
        TaskStore::load(fixture.source())
            .unwrap()
            .get("linked")
            .unwrap()
            .sessions
            .len()
            == 3
    });
    let linked = TaskStore::load(fixture.source())
        .unwrap()
        .get("linked")
        .unwrap()
        .clone();
    assert_eq!(linked.sessions.len(), 3);
    let codex = linked
        .sessions
        .iter()
        .find(|s| s.conversation.as_ref().unwrap().session_id == "placeholder-codex")
        .unwrap();
    assert_eq!(codex.task_session_id, "chat-codex-placeholder-codex");
    assert_eq!(
        codex.conversation.as_ref().unwrap().backend,
        gitterm_core::tasks::HarnessConversationBackend::Codex
    );
    let open = linked
        .sessions
        .iter()
        .find(|s| s.conversation.as_ref().unwrap().session_id == "placeholder-open")
        .unwrap();
    assert_eq!(open.task_session_id, "open-task-session");
    assert_eq!(open.label, "Placeholder title");
    let closed = linked
        .sessions
        .iter()
        .find(|s| s.conversation.as_ref().unwrap().session_id == "placeholder-closed")
        .unwrap();
    assert_eq!(closed.task_session_id, "chat-claude-placeholder-closed");
    assert_eq!(
        closed.objective_delivery,
        gitterm_core::tasks::ObjectiveDeliveryState::Unknown
    );
    sidebar.update(cx, |s, cx| s.load(true, cx));
    settle(cx);
    assert_eq!(
        TaskStore::load(fixture.source())
            .unwrap()
            .get("linked")
            .unwrap()
            .sessions,
        linked.sessions
    );
    host.update(cx, |h, cx| h.quit(cx));
    drop(chats);
}

#[gpui::test]
fn tru274_w2_ev45_preset_action_launches_task_child_with_environment_and_notice(
    cx: &mut TestAppContext,
) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_w2_ev45_preset_action_launches_task_child_with_environment_and_notice") {
        return;
    }
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    fresh_limits(&fixture, true);
    let (host, sender) = start(&fixture, cx);
    let created = dispatch(cx, &sender, TaskControlOperation::Create(req(json!({"title":"Placeholder task", "objective":"Placeholder objective", "repository_path":git.repo, "workspace_name":"Placeholder", "issue_key":"TRU-1"})))).unwrap();
    let task = created["task_id"].as_str().unwrap();
    golive10_workspace(
        &fixture,
        &git.repo,
        json!([{"dir":git.repo,"session_uid":"placeholder-host"}]),
        json!([]),
    );
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    vcx.run_until_parked();
    fake.prepare_recorder(&host, vcx);
    shell.update_in(vcx, |s, window, cx| {
        s.selected_task = Some(task.into());
        s.focus.focus(window, cx);
    });
    vcx.update(|window, cx| {
        window.draw(cx).clear(cx);
        window.dispatch_action(
            Box::new(crate::app_menus::TaskChildLaunchPreset { index: 1 }),
            cx,
        );
    });
    vcx.run_until_parked();
    assert_eq!(
        TaskStore::load(fixture.source())
            .unwrap()
            .get(task)
            .unwrap()
            .sessions
            .len(),
        1,
        "shortcut must launch in the task context"
    );
    wait_until(vcx, |_| fake.file("ready", 1).exists());
    let saved = TaskStore::load(fixture.source())
        .unwrap()
        .get(task)
        .unwrap()
        .clone();
    let session = &saved.sessions[0];
    let spec = fake.spec.borrow().clone().unwrap();
    assert_eq!(
        spec.cwd.to_string_lossy(),
        created["worktree"]["path"].as_str().unwrap()
    );
    assert!(fake.text("env", 1).contains(&format!(
        "GITTERM_V6_CONFIG_DIR={}\n",
        fixture.iced.display()
    )));
    assert_eq!(spec.env["PLACEHOLDER_ENV"], "workspace");
    assert_eq!(spec.env["PLACEHOLDER_REPO"], "yes");
    assert!(
        spec.env["GITTERM_V6_TASK_MCP_URL"]
            .ends_with(&format!("?caller={}", session.task_session_id))
    );
    shell.read_with(vcx, |s, cx| {
        assert_eq!(s.task_panel.as_ref().unwrap().read(cx).notice.as_deref(), Some("Explicit user preset choice overrides plan limits; this may consume remaining allowance or credits."));
    });
    host.update(vcx, |h, cx| h.quit(cx));
}

#[gpui::test]
fn tru274_f1_task_only_overview_acknowledges_and_launches_preset(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_f1_task_only_overview_acknowledges_and_launches_preset") {
        return;
    }
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    fresh_limits(&fixture, true);
    let (host, sender) = start(&fixture, cx);
    let created = create(cx, &sender, &git.repo);
    let task_id = created["task_id"].as_str().unwrap();
    edit_background_store(&host, cx, |doc| {
        doc["tasks"][0]["attention"] = req(json!({"reason":"completed_unread", "unread":true}));
    });
    golive10_workspace(
        &fixture,
        &git.repo,
        json!([{"dir":created["worktree"]["path"],"session_uid":"placeholder-task-session", "task_id":task_id, "task_session_id":"placeholder-task-session"}]),
        json!([]),
    );
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    vcx.run_until_parked();
    fake.prepare_recorder(&host, vcx);
    shell.update_in(vcx, |s, window, cx| {
        assert_eq!(s.active_task_context(cx).as_deref(), Some(task_id));
        s.selected_task = Some(task_id.into());
        s.general_context(true, window, cx);
        assert!(s.active(cx).active_session.is_none());
        assert_eq!(s.active_task_context(cx).as_deref(), Some(task_id));
        s.sync_notification_panes(cx);
    });
    let owner = shell.read_with(vcx, |s, _| s.owner.clone());
    let _tick = owner.update(vcx, |_, cx| crate::notifications::start(cx));
    vcx.executor().advance_clock(Duration::from_millis(200));
    wait_until(vcx, |_| {
        !TaskStore::load(fixture.source())
            .unwrap()
            .get(task_id)
            .unwrap()
            .attention
            .unread
    });
    vcx.update(|window, cx| {
        window.draw(cx).clear(cx);
        window.dispatch_action(
            Box::new(crate::app_menus::TaskChildLaunchPreset { index: 1 }),
            cx,
        );
    });
    wait_until(vcx, |_| fake.file("ready", 1).exists());
    assert_eq!(
        TaskStore::load(fixture.source())
            .unwrap()
            .get(task_id)
            .unwrap()
            .sessions
            .len(),
        1
    );
    host.update(vcx, |h, cx| h.quit(cx));
}

#[gpui::test]
fn tru274_f2_ui_enqueues_ordered_task_writes_with_identical_bytes(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_f2_ui_enqueues_ordered_task_writes_with_identical_bytes") {
        return;
    }
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let mut task = task_at("placeholder-task", TaskLifecycle::Ready, &git.worktree);
    task.attention = req(json!({"reason":"completed_unread", "unread":true}));
    fixture.write_iced(vec![task], vec![]);
    let (host, _) = start(&fixture, cx);
    cx.update(|cx| cx.set_global(crate::task_host::GpuiTaskHost(host.clone())));
    let before = std::fs::read(fixture.source()).unwrap();
    let gate = Arc::new(std::sync::Mutex::new(()));
    let held = gate.lock().unwrap();
    host.update(cx, |h, cx| {
        h.task_save_gate = Some(gate.clone());
        h.acknowledge_task_attention("placeholder-task", cx);
        assert_eq!(
            std::fs::read(fixture.source()).unwrap(),
            before,
            "poll acknowledgement must only enqueue on the UI thread"
        );
    });
    let entry = placeholder_task_history_entry(&git.worktree);
    cx.update(|cx| crate::task_host::chat_index_loaded(std::slice::from_ref(&entry), cx));
    assert_eq!(
        std::fs::read(fixture.source()).unwrap(),
        before,
        "index linking must only enqueue on the UI thread"
    );
    drop(held);
    wait_until(cx, |cx| {
        host.read_with(cx, |h, _| {
            h.host()
                .store()
                .as_ref()
                .unwrap()
                .get("placeholder-task")
                .unwrap()
                .sessions
                .len()
                == 1
        })
    });
    let saved = TaskStore::load(fixture.source()).unwrap();
    let task = saved.get("placeholder-task").unwrap();
    assert!(
        !task.attention.unread,
        "queued index write must retain the earlier acknowledgement"
    );
    let reference_path = fixture._dir.path().join("reference.json");
    std::fs::write(&reference_path, &before).unwrap();
    let mut reference = TaskStore::load(&reference_path).unwrap();
    reference
        .acknowledge_attention("placeholder-task", &task.updated_at)
        .unwrap();
    let mut expected = reference.get("placeholder-task").unwrap().clone();
    expected.sessions.push(req(json!({
        "task_session_id":"chat-codex-placeholder-chat", "label":"Placeholder title",
        "harness":{"kind":{"kind":"terminal_preset","preset_name":"Codex"}},
        "conversation":{"backend":"codex","session_id":"placeholder-chat"},
        "objective_delivery":"unknown", "created_at":task.updated_at,"updated_at":task.updated_at
    })));
    expected.updated_at = task.updated_at.clone();
    reference.replace_many(vec![expected]).unwrap();
    assert_eq!(
        std::fs::read(fixture.source()).unwrap(),
        std::fs::read(&reference_path).unwrap()
    );
    let mut next_entry = entry.clone();
    next_entry.id = "placeholder-next".into();
    cx.update(|cx| crate::task_host::chat_index_loaded(&[next_entry], cx));
    let job = host.update(cx, |h, cx| {
        h.execute_panel_action(
            gitterm_core::task_commands::TaskMutationAction::ArchiveTask {
                task_id: "placeholder-task".into(),
            },
            cx,
        )
        .unwrap()
    });
    let (send, receive) = std::sync::mpsc::channel();
    cx.spawn(async move |_| {
        _ = send.send(job.await);
    })
    .detach();
    pump_until(cx, &receive).unwrap();
    let saved = TaskStore::load(fixture.source()).unwrap();
    let task = saved.get("placeholder-task").unwrap();
    assert_eq!(task.lifecycle, TaskLifecycle::Archived);
    assert_eq!(
        task.sessions.len(),
        2,
        "completion must include prior queued saves"
    );
    settle(cx);
    assert_eq!(
        TaskStore::load(fixture.source())
            .unwrap()
            .get("placeholder-task")
            .unwrap()
            .lifecycle,
        TaskLifecycle::Archived,
        "late receipts must not undo a synchronous save"
    );
    host.update(cx, |h, cx| h.quit(cx));
}

fn placeholder_task_history_entry(cwd: &Path) -> gitterm_core::chats::ChatIndexEntry {
    gitterm_core::chats::ChatIndexEntry {
        id: "placeholder-chat".into(),
        backend: gitterm_core::chats::ChatBackend::Codex,
        path: cwd.join("placeholder.jsonl"),
        cwd: cwd.to_path_buf(),
        repo_root: None,
        is_worktree: true,
        branch: None,
        title: "Placeholder title".into(),
        latest: None,
        mtime: SystemTime::UNIX_EPOCH,
        size: 0,
        dead_cwd: false,
        root_id: None,
        facts: None,
    }
}

#[gpui::test]
fn tru274_f2_background_save_failure_and_shutdown_keep_store_contract(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_f2_background_save_failure_and_shutdown_keep_store_contract") {
        return;
    }
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let mut task = task_at("placeholder-task", TaskLifecycle::Ready, &git.worktree);
    task.attention = req(json!({"reason":"completed_unread", "unread":true}));
    fixture.write_iced(vec![task], vec![]);
    let (host, _) = start(&fixture, cx);
    cx.update(|cx| cx.set_global(crate::task_host::GpuiTaskHost(host.clone())));
    let before = std::fs::read(fixture.source()).unwrap();
    live_set_mode(&fixture.iced, 0o500);
    host.update(cx, |h, cx| {
        h.acknowledge_task_attention("placeholder-task", cx)
    });
    wait_until(cx, |cx| {
        host.read_with(cx, |h, _| h.test_task_save_failed())
    });
    // The failed receipt never publishes a candidate that did not reach disk.
    let unread = host.update(cx, |h, _| {
        h.host()
            .store()
            .as_ref()
            .unwrap()
            .get("placeholder-task")
            .unwrap()
            .attention
            .unread
    });
    live_set_mode(&fixture.iced, 0o700);
    assert!(unread);
    assert_eq!(std::fs::read(fixture.source()).unwrap(), before);
    let gate = Arc::new(std::sync::Mutex::new(()));
    let held = gate.lock().unwrap();
    host.update(cx, |h, _| h.task_save_gate = Some(gate.clone()));
    host.update(cx, |h, cx| {
        h.acknowledge_task_attention("placeholder-task", cx)
    });
    let (commands, mut receiver) = gitterm_core::task_commands::runtime::command_channel();
    let pending = commands
        .enqueue(
            TaskControlOperation::Get(req(json!({"task_id":"placeholder-task"}))),
            None,
        )
        .unwrap();
    host.update(cx, |h, cx| h.test_execute(receiver.try_recv().unwrap(), cx));
    cx.update(|cx| {
        crate::task_host::chat_index_loaded(&[placeholder_task_history_entry(&git.worktree)], cx)
    });
    drop(held);
    // No UI completion runs between enqueue and quit. The runtime drain must
    // finish both writes before releasing the lease, without a GPUI callback.
    host.update(cx, |h, cx| h.quit(cx));
    let saved = TaskStore::load(fixture.source()).unwrap();
    let task = saved.get("placeholder-task").unwrap();
    assert!(!task.attention.unread);
    assert_eq!(task.sessions.len(), 1);
    let result = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(pending);
    assert!(result.is_err(), "quit must resolve the queued MCP read");
}

#[gpui::test]
fn tru274_f1_store_busy_ui_paths_return_without_waiting(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_f1_store_busy_ui_paths_return_without_waiting") {
        return;
    }
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let mut task = task_at("placeholder-task", TaskLifecycle::Ready, &git.worktree);
    task.attention = req(json!({"reason":"completed_unread", "unread":true}));
    fixture.write_iced(vec![task], vec![]);
    let (host, _) = start(&fixture, cx);
    let gate = Arc::new(std::sync::Mutex::new(()));
    let (entered, ready) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let worker_gate = gate.clone();
    let worker = std::thread::spawn(move || {
        let _held = worker_gate.lock().unwrap();
        entered.send(()).unwrap();
        // Bound the baseline reproduction too: a blocked UI path fails its
        // assertion instead of hanging the test process on this fake save.
        _ = released.recv_timeout(Duration::from_millis(500));
    });
    ready.recv_timeout(Duration::from_secs(2)).unwrap();
    cx.update(|cx| cx.set_global(crate::task_host::GpuiTaskHost(host.clone())));
    let (commands, mut receiver) = gitterm_core::task_commands::runtime::command_channel();
    let pending = commands
        .enqueue(
            TaskControlOperation::Get(req(json!({"task_id":"placeholder-task"}))),
            None,
        )
        .unwrap();
    let before = std::fs::read(fixture.source()).unwrap();
    let began = Instant::now();
    let job = host.update(cx, |h, cx| {
        h.task_save_gate = Some(gate);
        h.acknowledge_task_attention("placeholder-task", cx);
        h.deliver_results(cx);
        h.live_worker_tick(cx);
        h.execute_panel_action(
            gitterm_core::task_commands::TaskMutationAction::ArchiveTask {
                task_id: "placeholder-task".into(),
            },
            cx,
        )
        .unwrap()
    });
    host.update(cx, |h, cx| h.test_execute(receiver.try_recv().unwrap(), cx));
    cx.update(|cx| {
        crate::task_host::chat_index_loaded(&[placeholder_task_history_entry(&git.worktree)], cx)
    });
    let elapsed = began.elapsed();
    let bytes_while_busy = std::fs::read(fixture.source()).unwrap();
    _ = release.send(());
    worker.join().unwrap();
    assert!(
        elapsed < Duration::from_millis(200),
        "UI waited for FIFO: {elapsed:?}"
    );
    assert_eq!(bytes_while_busy, before, "mutation ran ahead of its save");
    let (send, receive) = std::sync::mpsc::channel();
    cx.spawn(async move |_| {
        _ = send.send(job.await);
    })
    .detach();
    pump_until(cx, &receive).unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        _ = send.send(runtime.block_on(pending));
    });
    let read = pump_until(cx, &receive).unwrap();
    assert_eq!(
        read["lifecycle"], "archived",
        "read overtook the UI mutation"
    );
    assert_eq!(
        read["sessions"].as_array().unwrap().len(),
        0,
        "later index save overtook the read's FIFO position"
    );
    wait_until(cx, |cx| {
        host.read_with(cx, |h, _| {
            h.host()
                .store()
                .as_ref()
                .unwrap()
                .get("placeholder-task")
                .unwrap()
                .sessions
                .len()
                == 1
        })
    });
    let saved = TaskStore::load(fixture.source()).unwrap();
    let task = saved.get("placeholder-task").unwrap();
    assert!(!task.attention.unread);
    assert_eq!(task.lifecycle, TaskLifecycle::Archived);
    host.update(cx, |h, cx| h.quit(cx));
}

#[gpui::test]
fn tru274_f2_read_after_save_before_callback_sees_published_task(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_f2_read_after_save_before_callback_sees_published_task") {
        return;
    }
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let mut task = task_at("placeholder-task", TaskLifecycle::Ready, &git.worktree);
    task.attention = req(json!({"reason":"completed_unread", "unread":true}));
    fixture.write_iced(vec![task], vec![]);
    let (host, _) = start(&fixture, cx);
    let (commands, mut receiver) = gitterm_core::task_commands::runtime::command_channel();
    let pending = commands
        .enqueue(
            TaskControlOperation::Get(req(json!({"task_id":"placeholder-task"}))),
            None,
        )
        .unwrap();
    host.update(cx, |h, cx| {
        h.acknowledge_task_attention("placeholder-task", cx);
        // Stay in this single GPUI callback until the worker has completed.
        // No save-completion callback can publish the host snapshot here.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !h.test_task_saves_finished() {
            assert!(Instant::now() < deadline, "fake save did not finish");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            !TaskStore::load(fixture.source())
                .unwrap()
                .get("placeholder-task")
                .unwrap()
                .attention
                .unread
        );
        assert!(
            h.host()
                .store()
                .as_ref()
                .unwrap()
                .get("placeholder-task")
                .unwrap()
                .attention
                .unread,
            "test must enter the save/callback gap"
        );
        h.test_execute(receiver.try_recv().unwrap(), cx);
    });
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        _ = send.send(runtime.block_on(pending));
    });
    let task = pump_until(cx, &receive).unwrap();
    assert_eq!(
        task["attention"]["unread"], false,
        "MCP read captured the store from before an already completed save"
    );
    host.update(cx, |h, cx| h.quit(cx));
}

#[gpui::test]
fn tru274_round3_f1_ready_turn_does_not_reenter_shell_update(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_round3_f1_ready_turn_does_not_reenter_shell_update") {
        return;
    }
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    fixture.write_iced(vec![task_at("placeholder-task", TaskLifecycle::Ready, &git.worktree)], vec![]);
    let (host, _) = start(&fixture, cx);
    let (shell, vcx) = golive10_shell(&fixture, &host, cx);
    vcx.run_until_parked();
    let gate = Arc::new(std::sync::Mutex::new(()));
    let held = gate.lock().unwrap();
    let called = std::rc::Rc::new(std::cell::Cell::new(false));
    host.update(vcx, |h, cx| {
        h.task_save_gate = Some(gate.clone());
        h.acknowledge_task_attention("placeholder-task", cx);
        let shell = shell.clone();
        let called = called.clone();
        // The same cross-entity update as the adoption continuation in git_view.
        h.with_task_store(cx, move |_, cx| {
            shell.update(cx, |_, _| called.set(true));
            Ok(())
        }).detach();
    });
    drop(held);
    // Keep foreground completion callbacks parked. Ingress from a real Shell
    // update must never execute the queued cross-entity continuation inline.
    let deadline = Instant::now() + Duration::from_millis(200);
    while Instant::now() < deadline {
        shell.update(vcx, |_, cx| {
            host.update(cx, |h, cx| { h.task_store_ready(cx); });
        });
        std::thread::sleep(Duration::from_millis(1));
    }
    wait_until(vcx, |_| called.get());
    host.update(vcx, |h, cx| h.quit(cx));
}

#[gpui::test]
fn tru274_round3_f2_accepted_archive_survives_immediate_quit(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_round3_f2_accepted_archive_survives_immediate_quit") {
        return;
    }
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    fixture.write_iced(vec![task_at("placeholder-task", TaskLifecycle::Ready, &git.worktree)], vec![]);
    let (host, _) = start(&fixture, cx);
    let gate = Arc::new(std::sync::Mutex::new(()));
    let held = gate.lock().unwrap();
    let job = host.update(cx, |h, cx| {
        h.task_save_gate = Some(gate.clone());
        h.acknowledge_task_attention("placeholder-task", cx);
        h.execute_panel_action(gitterm_core::task_commands::TaskMutationAction::ArchiveTask {
            task_id: "placeholder-task".into(),
        }, cx).unwrap()
    });
    drop(held);
    // No foreground completion callback runs before shutdown.
    host.update(cx, |h, cx| h.quit(cx));
    assert_eq!(TaskStore::load(fixture.source()).unwrap().get("placeholder-task").unwrap().lifecycle,
        TaskLifecycle::Archived, "accepted archive was discarded at quit");
    let (send, receive) = std::sync::mpsc::channel();
    cx.spawn(async move |_| { _ = send.send(job.await); }).detach();
    pump_until(cx, &receive).unwrap();
}

#[gpui::test]
fn tru274_round3_f2_completed_preparation_and_run_survive_quit(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_round3_f2_completed_preparation_and_run_survive_quit") {
        return;
    }
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let run = req(json!({
        "delegation_id":"placeholder-run", "kind":"consult",
        "parent":{"session_uid":"placeholder-parent", "workspace":"Placeholder", "cwd":git.repo},
        "child":{"runner":"codex_consult"}, "brief":"Placeholder brief",
        "status":{"state":"running"}, "created_at":"2026-11-20T12:00:00Z",
        "updated_at":"2026-11-20T12:00:00Z"
    }));
    fixture.write_iced(vec![], vec![]);
    let (host, _) = start(&fixture, cx);
    let gate = Arc::new(std::sync::Mutex::new(()));
    let held = gate.lock().unwrap();
    let id = host.update(cx, |h, cx| {
        h.host_mut().store_mut().as_mut().unwrap().insert_delegation(run).unwrap();
        h.task_save_gate = Some(gate.clone());
        let id = h.test_prepared_behind_save(&git.repo, cx);
        h.test_finish_behind_save("placeholder-run", &git.repo, cx);
        id
    });
    drop(held);
    host.update(cx, |h, cx| h.quit(cx));
    let saved = TaskStore::load(fixture.source()).unwrap();
    assert_eq!(saved.get(&id).unwrap().lifecycle, TaskLifecycle::Ready,
        "completed preparation was lost with its UI callback");
    assert!(matches!(saved.delegation("placeholder-run").unwrap().status,
        gitterm_core::tasks::DelegationStatus::Failed { ref message } if message == "Placeholder run result"),
        "completed run was lost with its UI callback");
}

#[gpui::test]
fn tru274_failed_index_save_retries_without_another_index_event(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_failed_index_save_retries_without_another_index_event") { return; }
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    fixture.write_iced(vec![task_at("placeholder-task", TaskLifecycle::Ready, &git.worktree)], vec![]);
    let (host, _) = start(&fixture, cx);
    cx.update(|cx| cx.set_global(crate::task_host::GpuiTaskHost(host.clone())));
    let before = std::fs::read(fixture.source()).unwrap();
    live_set_mode(&fixture.iced, 0o500);
    cx.update(|cx| crate::task_host::chat_index_loaded(&[placeholder_task_history_entry(&git.worktree)], cx));
    wait_until(cx, |cx| host.read_with(cx, |h, _| h.test_task_save_failed()));
    assert_eq!(std::fs::read(fixture.source()).unwrap(), before);
    assert!(host.read_with(cx, |h, _| h.host().store().as_ref().unwrap().get("placeholder-task").unwrap().sessions.is_empty()));
    live_set_mode(&fixture.iced, 0o700);
    wait_until(cx, |cx| host.read_with(cx, |h, _| h.host().store().as_ref().unwrap().get("placeholder-task").unwrap().sessions.len() == 1));
    host.update(cx, |h, cx| h.quit(cx));
}

#[gpui::test]
fn tru274_round3_f2_closed_session_survives_quit(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_round3_f2_closed_session_survives_quit") { return; }
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    fresh_limits(&fixture, false);
    let (host, sender) = start(&fixture, cx);
    fake.prepare_recorder(&host, cx);
    let created = create(cx, &sender, &git.repo);
    let id = created["task_id"].as_str().unwrap();
    let launched = launch_live(cx, &sender, id, "Codex").unwrap();
    let session = launched["session_id"].as_str().unwrap();
    wait_until(cx, |_| fake.file("ready", 1).exists());
    let gate = Arc::new(std::sync::Mutex::new(()));
    let held = gate.lock().unwrap();
    host.update(cx, |h, cx| {
        h.task_save_gate = Some(gate.clone());
        h.acknowledge_task_attention(id, cx);
        h.session_closed(session, cx);
    });
    drop(held);
    host.update(cx, |h, cx| h.quit(cx));
    assert_eq!(TaskStore::load(fixture.source()).unwrap().get(id).unwrap().lifecycle, TaskLifecycle::Stopped);
}

#[gpui::test]
fn tru274_shutdown_finishes_persistent_background_write_failure(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_shutdown_finishes_persistent_background_write_failure") { return; }
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let mut task = task_at("placeholder-task", TaskLifecycle::Ready, &git.worktree);
    task.attention = req(json!({"reason":"completed_unread", "unread":true}));
    fixture.write_iced(vec![task], vec![]);
    let (host, _) = start(&fixture, cx);
    let before = std::fs::read(fixture.source()).unwrap();
    live_set_mode(&fixture.iced, 0o500);
    host.update(cx, |h, cx| h.acknowledge_task_attention("placeholder-task", cx));
    wait_until(cx, |cx| host.read_with(cx, |h, _| h.test_task_save_failed()));
    let began = Instant::now();
    host.update(cx, |h, cx| h.quit(cx));
    live_set_mode(&fixture.iced, 0o700);
    assert!(began.elapsed() < Duration::from_secs(5));
    assert_eq!(std::fs::read(fixture.source()).unwrap(), before);
    let _released = HostLock::acquire(&fixture.iced).expect("failed retry retained the root lease after quit");
}

#[gpui::test]
fn tru274_drain_orders_input_before_sibling_close(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_drain_orders_input_before_sibling_close") { return; }
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    fresh_limits(&fixture, false);
    let (host, sender) = start(&fixture, cx);
    fake.prepare_recorder(&host, cx);
    let created = create(cx, &sender, &git.repo);
    let id = created["task_id"].as_str().unwrap();
    let first = launch_live(cx, &sender, id, "Codex").unwrap();
    wait_until(cx, |_| fake.file("ready", 1).exists());
    let second = host.update(cx, |h, cx| h.launch_from_ui(id, Some(1), cx)).unwrap();
    wait_until(cx, |_| fake.file("ready", 2).exists());
    let gate = Arc::new(std::sync::Mutex::new(()));
    let held = gate.lock().unwrap();
    host.update(cx, |h, cx| {
        h.task_save_gate = Some(gate.clone());
        h.acknowledge_task_attention(id, cx);
        h.test_input_then_close(first["session_id"].as_str().unwrap(), second["session_id"].as_str().unwrap(), cx);
    });
    drop(held);
    host.update(cx, |h, cx| h.quit(cx));
    assert_eq!(TaskStore::load(fixture.source()).unwrap().get(id).unwrap().lifecycle, TaskLifecycle::Running,
        "later close used the live state from before the queued input");
}

#[gpui::test]
fn tru274_drain_dismissal_preserves_queued_worker_lifecycle(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_drain_dismissal_preserves_queued_worker_lifecycle") { return; }
    let d = LiveDelivery::new(cx);
    let mut delegation = worker_delegation("placeholder-queued-delegation", "placeholder-queued-task", "unused");
    delegation.parent.session_uid = d.parent.clone();
    delegation.parent.chat_session_id = Some("placeholder-chat".into());
    delegation.parent.cwd = d.git.repo.clone();
    delegation.status = DelegationStatus::Requested;
    if let gitterm_core::tasks::DelegationChild::TaskSession { task_session_id, .. } = &mut delegation.child { *task_session_id = None; }
    d.owner.update(cx, |h, _| {
        h.pause_live_worker_tick();
        h.host_mut().store_mut().as_mut().unwrap().insert(task_at("placeholder-queued-task", TaskLifecycle::Queued, &d.git.worktree)).unwrap();
        h.host_mut().store_mut().as_mut().unwrap().insert_delegation(delegation).unwrap();
        h.host_mut().restore_launch_queue(vec![gitterm_core::task_host::QueuedTaskLaunch {
            task_id: "placeholder-queued-task".into(), preset_idx: Some(0),
            origin: gitterm_core::task_commands::TaskLaunchOrigin::Agent, user_model_choice: false,
        }]);
    });
    let gate = Arc::new(std::sync::Mutex::new(()));
    let held = gate.lock().unwrap();
    d.owner.update(cx, |h, cx| {
        h.task_save_gate = Some(gate.clone());
        h.acknowledge_task_attention("worker", cx);
        h.card_action(d.tab, CardAction::Dismiss(gitterm_gpui_chat::interactions::DismissRequest {
            id: "placeholder-queued-delegation".into(), label: "Cancel".into(), active: true,
        }), cx);
    });
    drop(held);
    d.owner.update(cx, |h, cx| h.quit(cx));
    let saved = TaskStore::load(d.fixture.source()).unwrap();
    assert_eq!(saved.get("placeholder-queued-task").unwrap().lifecycle, TaskLifecycle::Stopped);
    let delegation = saved.delegation("placeholder-queued-delegation").unwrap();
    assert_eq!(delegation.status, DelegationStatus::Cancelled);
    assert!(delegation.dismissed_at.is_some());
}

fn check_worker_drain_authority(cx: &mut TestAppContext, change_caller: bool, redirect: bool) {
    cx.background_executor.allow_parking();
    let _fake = LiveFake::new();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    let (_chats, caller) = open_live_caller(&fixture, &git, cx);
    let (host, _) = start(&fixture, cx);
    let gate = Arc::new(std::sync::Mutex::new(()));
    let held = gate.lock().unwrap();
    let (id, path) = host.update(cx, |h, cx| {
        h.task_save_gate = Some(gate.clone());
        h.test_bound_preparation_behind_save(&caller, &git.repo, false, cx)
    });
    if change_caller {
        cx.update(|cx| cx.global_mut::<crate::work_sidebar::IcedWorkSource>().workspaces[0].name = "Placeholder changed workspace".into());
    }
    if redirect {
        std::fs::write(path.join(".git"), format!("gitdir: {}\n", git.outside.join(".git").display())).unwrap();
    }
    drop(held);
    host.update(cx, |h, cx| h.quit(cx));
    let saved = TaskStore::load(fixture.source()).unwrap();
    let task = saved.get(&id).unwrap();
    assert_eq!(task.lifecycle, if change_caller || redirect { TaskLifecycle::Preparing } else { TaskLifecycle::Ready });
    assert!(task.sessions.is_empty(), "quit must persist preparation without launching a worker");
}

#[gpui::test]
fn tru274_drain_keeps_valid_bound_worker_preparation(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_drain_keeps_valid_bound_worker_preparation") { return; }
    check_worker_drain_authority(cx, false, false);
}

#[gpui::test]
fn tru274_drain_refuses_changed_worker_caller(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_drain_refuses_changed_worker_caller") { return; }
    check_worker_drain_authority(cx, true, false);
}

#[gpui::test]
fn tru274_drain_refuses_redirected_worker_checkout(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_drain_refuses_redirected_worker_checkout") { return; }
    check_worker_drain_authority(cx, false, true);
}

fn check_ordinary_terminal_worker_completion(cx: &mut TestAppContext, quit_before_callback: bool) {
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    fresh_limits(&fixture, false);
    let (host, _) = start(&fixture, cx);
    fake.prepare_recorder(&host, cx);
    let uid = "placeholder-ordinary-terminal";
    host.update(cx, |h, _| {
        h.claude_mcp_servers(uid);
        h.terminal_callers.push(gitterm_core::delegation_state::Caller {
            target: gitterm_core::session::Target { tab_id: 1, session_uid: uid.into(), task_id: None, task_session_id: None },
            tab: gitterm_core::delegations::CallerTab {
                session_uid: uid.into(), chat_session_id: None, workspace: "FX".into(),
                cwd: git.repo.clone(), remote: false, home: git.root.clone(), repos: vec![git.repo.clone()],
            }, workspace_uid: crate::layout::stable_path_hash(&git.root), local_root: Some(git.root.clone()),
        });
    });
    let gate = Arc::new(std::sync::Mutex::new(()));
    let held = gate.lock().unwrap();
    let (id, _) = host.update(cx, |h, cx| {
        h.task_save_gate = Some(gate.clone());
        h.test_bound_preparation_behind_save(uid, &git.repo, false, cx)
    });
    drop(held);
    if !quit_before_callback {
        wait_until(cx, |_| fake.file("ready", 1).exists());
        assert_eq!(stored_task(&host, &id, cx).sessions.len(), 1);
    }
    host.update(cx, |h, cx| h.quit(cx));
    let saved = TaskStore::load(fixture.source()).unwrap();
    let task = saved.get(&id).unwrap();
    assert_eq!(task.lifecycle, if quit_before_callback { TaskLifecycle::Ready } else { TaskLifecycle::Running });
}

#[gpui::test]
fn tru274_ordinary_terminal_worker_completion_retains_caller(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_ordinary_terminal_worker_completion_retains_caller") { return; }
    check_ordinary_terminal_worker_completion(cx, false);
}

#[gpui::test]
fn tru274_ordinary_terminal_worker_preparation_survives_quit(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_ordinary_terminal_worker_preparation_survives_quit") { return; }
    check_ordinary_terminal_worker_completion(cx, true);
}

#[gpui::test]
fn tru274_fixture_preparation_failure_settles_without_destination(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_fixture_preparation_failure_settles_without_destination") { return; }
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    worker_settings(&fixture);
    let (_chats, caller) = open_live_caller(&fixture, &git, cx);
    let (host, _) = git.start(&fixture, cx);
    let (id, path) = host.update(cx, |h, cx| h.test_bound_preparation_behind_save(&caller, &git.repo, true, cx));
    assert!(!path.exists());
    let task = stored_task(&host, &id, cx);
    assert_eq!(task.lifecycle, TaskLifecycle::Failed);
    assert_eq!(task.last_error.as_deref(), Some("Placeholder preparation failed"));
    host.update(cx, |h, cx| h.quit(cx));
}

#[gpui::test]
fn tru274_drain_retries_accepted_delivery_receipt_after_noop_save(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_drain_retries_accepted_delivery_receipt_after_noop_save") { return; }
    let d = LiveDelivery::new(cx);
    d.result("placeholder-receipt", cx);
    let before = std::fs::read(d.fixture.source()).unwrap();
    let root = d.fixture.iced.clone();
    let sent = d.sent.clone();
    d.owner.update(cx, |h, _| h.submit_hook = Some(Box::new(move |submission| {
        sent.borrow_mut().push(submission.clone());
        live_set_mode(&root, 0o500);
        Some(true)
    })));
    d.tick(cx);
    live_set_mode(&d.fixture.iced, 0o700);
    assert_eq!(std::fs::read(d.fixture.source()).unwrap(), before);
    assert!(d.record("placeholder-receipt", cx).is_delivered());
    let gate = Arc::new(std::sync::Mutex::new(()));
    let held = gate.lock().unwrap();
    d.owner.update(cx, |h, cx| {
        h.task_save_gate = Some(gate.clone());
        h.acknowledge_task_attention("placeholder-missing-task", cx);
    });
    drop(held);
    d.owner.update(cx, |h, cx| h.quit(cx));
    assert!(TaskStore::load(d.fixture.source()).unwrap().delegation("placeholder-receipt").unwrap().is_delivered());
    assert_eq!(d.sent.borrow().len(), 1);
}
