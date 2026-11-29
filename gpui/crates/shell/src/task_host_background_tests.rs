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
fn tru274_codex_named_wrapper_startup_records_conversation_and_reports_after_30_seconds(
    cx: &mut TestAppContext,
) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    if child("tru274_codex_named_wrapper_startup_records_conversation_and_reports_after_30_seconds") {
        return;
    }
    cx.background_executor.allow_parking();
    let fake = LiveFake::new();
    let (fixture, git) = fixture();
    std::fs::write(
        fixture.iced.join("settings.json"),
        serde_json::to_vec(&json!({"agent_presets":[{"name":"Codex","command":"codex-wrapper -m placeholder"}]})).unwrap(),
    ).unwrap();
    fresh_limits(&fixture, false);
    let (owner, sender) = start(&fixture, cx);
    fake.prepare_recorder(&owner, cx);
    let created = create(cx, &sender, &git.repo);
    let task = created["task_id"].as_str().unwrap();
    let launched = launch_live(cx, &sender, task, "Codex").unwrap();
    let session = launched["session_id"].as_str().unwrap();
    wait_until(cx, |_| fake.file("ready", 1).exists());
    owner.update(cx, |owner, _| owner.own_worker(worker_delegation("watchdog", task, session)));

    let record = stored_task(&owner, task, cx).sessions[0].clone();
    assert_eq!(record.objective_delivery, gitterm_core::tasks::ObjectiveDeliveryState::Pending);
    let day = PathBuf::from(std::env::var_os("HOME").unwrap())
        .join(".codex/sessions")
        .join(chrono::Local::now().format("%Y/%m/%d").to_string());
    std::fs::create_dir_all(&day).unwrap();
    let transcript = [
        json!({"timestamp":record.created_at,"type":"session_meta","payload":{"id":"placeholder-wrapper-started","cwd":created["worktree"]["path"],"originator":"codex_cli_rs"}}),
        json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":format!("GitTerm task session: {session}")}]}}),
    ].iter().map(|v| v.to_string()).collect::<Vec<_>>().join("\n");
    std::fs::write(day.join("rollout-placeholder-wrapper.jsonl"), transcript).unwrap();
    let mut clock = Instant::now();
    let mut tick = |cx: &mut TestAppContext| {
        clock += Duration::from_secs(5);
        owner.update(cx, |owner, cx| owner.poll_task_watchdogs_at(clock, cx));
    };
    wait_until(cx, |cx| {
        tick(cx);
        stored_task(&owner, task, cx).sessions[0].conversation.is_some()
    });
    let confirmed = stored_task(&owner, task, cx).sessions[0].clone();
    assert_eq!(confirmed.conversation.unwrap().session_id, "placeholder-wrapper-started");
    assert_eq!(confirmed.objective_delivery, gitterm_core::tasks::ObjectiveDeliveryState::Delivered);

    edit_background_store(&owner, cx, |doc| {
        doc["tasks"][0]["sessions"][0]["objective_delivery"] = json!("pending");
        doc["tasks"][0]["sessions"][0]["conversation"] = serde_json::Value::Null;
        doc["tasks"][0]["sessions"][0]["created_at"] = json!((chrono::Utc::now()-chrono::Duration::seconds(31)).to_rfc3339());
    });
    std::fs::remove_file(day.join("rollout-placeholder-wrapper.jsonl")).unwrap();
    wait_until(cx, |cx| {
        tick(cx);
        stored_task(&owner, task, cx).handoff.is_some()
    });
    assert!(stored_task(&owner, task, cx).handoff.as_ref().unwrap().summary.starts_with(
        "Worker stuck at startup: no harness session appeared within 30 seconds\n\nScreen tail:"
    ));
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
