// Included with the agent mirror fixture.
use crate::task_panel::{
    Inputs as PanelInputs, Location as PanelLocation, Modal as PanelModal, Write as PanelWrite,
};

fn panel_inputs(repo: &Path) -> PanelInputs {
    PanelInputs {
        workspace_name: "Placeholder".into(),
        has_workspace: true,
        location: PanelLocation::local(repo),
        active_repo: Some(repo.into()),
        ..Default::default()
    }
}

#[gpui::test]
fn task_panel_form_creates_through_the_agent(cx: &mut TestAppContext) {
    if child("task_panel_form_creates_through_the_agent") {
        return;
    }
    let _cleanup = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    golive10_workspace(
        &fixture,
        &git.repo,
        json!([{"dir":git.repo,"session_uid":"placeholder-home"}]),
        json!([]),
    );
    let fake = Arc::new(MirrorFake::default());
    let mut peer = mirror_peer(&fake, &fixture);
    let (host, _) = start_mirror(&fixture, fake.clone(), cx);
    peer.events
        .send(MirrorEvent::ReplayDone {
            task_host_error: String::new(),
            link_generation: "fixture-link".into(),
        })
        .unwrap();
    assert_eq!(mirror_command(&mut peer, cx), MirrorCommand::Ready);

    let (shell, cx) = golive10_shell(&fixture, &host, cx);
    let panel = shell.update_in(cx, |shell, window, cx| shell.ensure_task_panel(window, cx));
    let inputs = panel_inputs(&git.repo);
    panel.update_in(cx, |panel, window, cx| {
        panel.open_create(&inputs, window, cx);
        let Some(PanelModal::Create(form)) = &panel.modal else {
            panic!("missing create form");
        };
        form.title.update(cx, |input, cx| {
            input.set_value("  Placeholder task  ", window, cx)
        });
        form.objective.update(cx, |input, cx| {
            input.set_value("  Placeholder objective  ", window, cx)
        });
        form.issue
            .update(cx, |input, cx| input.set_value("TRU-274", window, cx));
    });
    let before = std::fs::read(fixture.source()).unwrap();
    panel.update(cx, |panel, cx| {
        panel.write(PanelWrite::CreateSubmit, &inputs, cx);
    });
    mirror_wait(cx, |cx| !panel.read_with(cx, |panel, _| panel.modal_open()));
    let controls = fake.controls.lock().unwrap();
    let [forwarded] = controls.as_slice() else {
        panic!("expected a single agent task command");
    };
    assert!(forwarded.caller.is_none());
    let TaskControlOperation::Create(request) =
        serde_json::from_str(&forwarded.operation_json).unwrap()
    else {
        panic!("expected the agent's create operation");
    };
    assert_eq!(request.title, "  Placeholder task  ");
    assert_eq!(request.objective, "  Placeholder objective  ");
    assert_eq!(request.repository_path, git.repo);
    assert_eq!(request.issue_key.as_deref(), Some("TRU-274"));
    assert_eq!(request.workspace_name.as_deref(), Some("Placeholder"));
    assert_eq!(std::fs::read(fixture.source()).unwrap(), before);
    host.update(cx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn task_panel_archive_finished_sends_one_owner_request(cx: &mut TestAppContext) {
    if child("task_panel_archive_finished_sends_one_owner_request") {
        return;
    }
    let _app = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    let task = |id, lifecycle, worktree: &Path| {
        let mut task = task_at(id, lifecycle, worktree);
        task.workspace.location = gitterm_core::tasks::WorkspaceLocationIdentity::Local {
            directory: git.repo.clone(),
        };
        task
    };
    fixture.write_iced(
        vec![
            task("failed-a", TaskLifecycle::Failed, &git.worktree),
            task("failed-b", TaskLifecycle::Failed, &git.worktree),
            task(
                "missing",
                TaskLifecycle::Completed,
                &git.root.join("missing"),
            ),
            task("ready", TaskLifecycle::Ready, &git.worktree),
        ],
        vec![],
    );
    let fake = Arc::new(MirrorFake::default());
    let mut peer = mirror_peer(&fake, &fixture);
    let (host, _) = start_mirror(&fixture, fake.clone(), cx);
    peer.events
        .send(MirrorEvent::ReplayDone {
            task_host_error: String::new(),
            link_generation: "fixture-link".into(),
        })
        .unwrap();
    assert_eq!(mirror_command(&mut peer, cx), MirrorCommand::Ready);

    let panel = cx.update(|cx| {
        cx.set_global(crate::task_host::GpuiTaskHost(host.clone()));
        cx.new(|_| crate::task_panel::TaskPanel::default())
    });
    let inputs = panel_inputs(&git.repo);
    let before = std::fs::read(fixture.source()).unwrap();
    let archive_ids = || {
        let actions = fake.actions.lock().unwrap();
        let mut ids: Vec<_> = actions
            .iter()
            .filter_map(|action| match action {
                MirrorAction::ArchiveTask(request) => Some(request.task_id.clone()),
                _ => None,
            })
            .collect();
        ids.sort();
        ids
    };
    panel.update(cx, |panel, cx| {
        panel.write(PanelWrite::ArchiveFailed, &inputs, cx)
    });
    mirror_wait(cx, |_| archive_ids().len() == 2);
    assert_eq!(archive_ids(), ["failed-a", "failed-b"]);
    *fake.action_reply.lock().unwrap() = Some(json!({
        "archived": ["missing"],
        "errors": [],
    }));
    panel.update(cx, |panel, cx| {
        panel.write(PanelWrite::ArchiveFinished, &inputs, cx)
    });
    mirror_wait(cx, |_| fake.actions.lock().unwrap().len() == 3);
    assert_eq!(archive_ids(), ["failed-a", "failed-b"]);
    let actions = fake.actions.lock().unwrap();
    let MirrorAction::ArchiveFinishedTasks(request) = &actions[2] else {
        panic!("expected one workspace archive request");
    };
    let scope = request.workspace.as_ref().unwrap();
    assert_eq!(scope.dir, git.repo.to_str().unwrap());
    assert_eq!(scope.root, scope.dir);
    assert!(scope.remote_id.is_none());
    drop(actions);
    assert_eq!(std::fs::read(fixture.source()).unwrap(), before);
    host.update(cx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn review_task_changes_uses_the_agent_launch_when_a_task_has_no_open_tab(cx: &mut TestAppContext) {
    if child("review_task_changes_uses_the_agent_launch_when_a_task_has_no_open_tab") {
        return;
    }
    let _cleanup = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    golive10_workspace(
        &fixture,
        &git.repo,
        json!([{"dir":git.repo,"session_uid":"placeholder-home"}]),
        json!([]),
    );
    let mut task = task_at("worker", TaskLifecycle::Ready, &git.worktree);
    task.workspace.location = gitterm_core::tasks::WorkspaceLocationIdentity::Local {
        directory: git.repo.clone(),
    };
    fixture.write_iced(vec![task], vec![]);
    let fake = Arc::new(MirrorFake::default());
    let mut peer = mirror_peer(&fake, &fixture);
    let (host, _) = start_mirror(&fixture, fake.clone(), cx);
    peer.events
        .send(MirrorEvent::ReplayDone {
            task_host_error: String::new(),
            link_generation: "fixture-link".into(),
        })
        .unwrap();
    assert_eq!(mirror_command(&mut peer, cx), MirrorCommand::Ready);
    let (shell, cx) = golive10_shell(&fixture, &host, cx);
    let panel = shell.update_in(cx, |shell, window, cx| shell.ensure_task_panel(window, cx));
    panel.update(cx, |_, cx| {
        cx.emit(crate::task_panel::TaskPanelOutcome::Review("worker".into()))
    });
    mirror_wait(cx, |_| !fake.actions.lock().unwrap().is_empty());
    assert!(matches!(
        &fake.actions.lock().unwrap()[0],
        MirrorAction::LaunchFromUi(request) if request.task_id == "worker" && request.preset_name.is_none()
    ));
    shell.read_with(cx, |shell, cx| {
        assert_eq!(shell.selected_task.as_deref(), Some("worker"));
        assert_eq!(
            shell.active(cx).store.regions.sidebar_mode,
            crate::layout::SidebarMode::Git
        );
    });
    host.update(cx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn task_panel_delete_modal_sends_only_safe_cleanup(cx: &mut TestAppContext) {
    if child("task_panel_delete_modal_sends_only_safe_cleanup") {
        return;
    }
    use gitterm_core::remote::client::CleanupTaskWorktreeAction;
    use gitterm_core::tasks::{CleanupInspection, CleanupRisk, WorkspaceLocationIdentity};

    let _cleanup = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    let (fixture, git_fixture) = fixture();
    let repo = &git_fixture.repo;
    golive10_workspace(&fixture, repo, json!([]), json!([]));
    let base = git(repo, &["rev-parse", "HEAD"]).trim().to_owned();
    let checkout = |id: &str| git_fixture.root.join(id);
    let mut records = Vec::new();
    for id in ["dirty", "unpushed", "clean", "missing"] {
        let path = checkout(id);
        let branch = format!("task/{id}");
        if id == "missing" {
            git(repo, &["branch", &branch]);
        } else {
            git(
                repo,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    &branch,
                    path.to_str().unwrap(),
                ],
            );
        }
        let mut task = task_at(id, TaskLifecycle::Ready, &path);
        task.branch = branch;
        task.base.commit = base.clone();
        task.workspace.location = WorkspaceLocationIdentity::Local {
            directory: repo.clone(),
        };
        records.push(task);
    }
    std::fs::write(checkout("dirty").join("unsaved.txt"), "unsaved").unwrap();
    git(
        &checkout("unpushed"),
        &["commit", "-q", "--allow-empty", "-m", "unpushed"],
    );
    fixture.write_iced(records, vec![]);

    let fake = Arc::new(MirrorFake::default());
    let mut peer = mirror_peer(&fake, &fixture);
    let (host, _) = start_mirror(&fixture, fake.clone(), cx);
    peer.events
        .send(MirrorEvent::ReplayDone {
            task_host_error: String::new(),
            link_generation: "fixture-link".into(),
        })
        .unwrap();
    assert_eq!(mirror_command(&mut peer, cx), MirrorCommand::Ready);
    let (shell, cx) = golive10_shell(&fixture, &host, cx);
    let panel = shell.update_in(cx, |shell, window, cx| shell.ensure_task_panel(window, cx));
    let inputs = panel_inputs(repo);
    let inspect = |id, reply, cx: &mut gpui::VisualTestContext| {
        *fake.inspection_reply.lock().unwrap() = Some(reply);
        panel.update(cx, |panel, cx| panel.open_delete(id, &inputs, cx));
        let mut result = None;
        mirror_wait(cx, |cx| {
            result = panel.read_with(cx, |panel, _| match &panel.modal {
                Some(PanelModal::Delete { inspection, .. }) => inspection.clone(),
                _ => panic!("expected delete modal for {id}"),
            });
            result.is_some()
        });
        crate::h2_tests::draw(cx);
        result.unwrap()
    };
    let reply = |id, dirty, unpushed_commits, risks| {
        serde_json::to_value(CleanupInspection {
            path_exists: id != "missing",
            registered: id != "missing",
            dirty,
            unpushed_commits,
            upstream: None,
            risks,
        })
        .unwrap()
    };
    let mut old_reply = reply("clean", false, 0, vec![]);
    old_reply.as_object_mut().unwrap().remove("path_exists");
    assert!(inspect("clean", old_reply, cx).unwrap_err().contains("path_exists"));
    assert!(cx.debug_bounds("task-delete-confirm").is_none());
    panel.update(cx, |panel, cx| panel.write(PanelWrite::DeleteConfirm, &inputs, cx));
    crate::h2_tests::click(cx, "task-delete-keep");

    for (id, dirty, unpushed, risk) in [
        ("dirty", true, 0, CleanupRisk::UncommittedChanges),
        ("unpushed", false, 1, CleanupRisk::UnpushedCommits { count: 1 }),
    ] {
        let inspection = inspect(id, reply(id, dirty, unpushed, vec![risk]), cx).unwrap();
        assert_eq!(
            (inspection.dirty, inspection.unpushed_commits),
            (dirty, unpushed)
        );
        assert!(cx.debug_bounds("task-delete-confirm").is_none());
        // The write path must refuse the same unsafe inspection.
        panel.update(cx, |panel, cx| {
            panel.write(PanelWrite::DeleteConfirm, &inputs, cx)
        });
        crate::h2_tests::click(cx, "task-delete-keep");
    }
    assert!(fake.actions.lock().unwrap().is_empty());

    for (index, (id, remove_checkout)) in [("clean", true), ("missing", false)]
        .into_iter()
        .enumerate()
    {
        let risks = if remove_checkout {
            vec![]
        } else {
            vec![CleanupRisk::WorktreeMissing, CleanupRisk::WorktreeNotRegistered]
        };
        let inspection = inspect(id, reply(id, false, 0, risks), cx).unwrap();
        assert_eq!(
            (inspection.path_exists, inspection.registered),
            (remove_checkout, remove_checkout)
        );
        crate::h2_tests::click(cx, "task-delete-confirm");
        mirror_wait(cx, |_| fake.actions.lock().unwrap().len() > index);
        assert_eq!(
            fake.actions.lock().unwrap()[index],
            MirrorAction::CleanupTaskWorktree(CleanupTaskWorktreeAction {
                task_id: id.into(),
                expected_worktree: checkout(id).to_string_lossy().into_owned(),
                remove_checkout,
            })
        );
    }
    assert_eq!(fake.actions.lock().unwrap().len(), 2);
    host.update(cx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn task_panel_launch_sends_the_chosen_preset_name(cx: &mut TestAppContext) {
    if child("task_panel_launch_sends_the_chosen_preset_name") {
        return;
    }
    let _cleanup = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    fixture.write_iced(
        vec![task_at("worker", TaskLifecycle::Ready, &git.worktree)],
        vec![],
    );
    std::fs::write(
        fixture.iced.join("settings.json"),
        serde_json::to_vec(&json!({
            "agent_presets": [
                {"name": "First fixture preset", "command": "first"},
                {"name": "Chosen fixture preset", "command": "chosen"}
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let fake = Arc::new(MirrorFake::default());
    let mut peer = mirror_peer(&fake, &fixture);
    let (host, _) = start_mirror(&fixture, fake.clone(), cx);
    peer.events
        .send(MirrorEvent::ReplayDone {
            task_host_error: String::new(),
            link_generation: "fixture-link".into(),
        })
        .unwrap();
    assert_eq!(mirror_command(&mut peer, cx), MirrorCommand::Ready);

    let panel = cx.update(|cx| {
        cx.set_global(crate::task_host::GpuiTaskHost(host.clone()));
        cx.new(|_| crate::task_panel::TaskPanel::default())
    });
    panel.update(cx, |panel, cx| {
        panel.write(
            PanelWrite::Launch {
                task_id: "worker".into(),
                preset: Some(1),
            },
            &panel_inputs(&git.repo),
            cx,
        );
    });
    mirror_wait(cx, |_| !fake.actions.lock().unwrap().is_empty());
    assert_eq!(
        *fake.actions.lock().unwrap(),
        [MirrorAction::LaunchFromUi(
            gitterm_core::remote::client::LaunchFromUiAction {
                task_id: "worker".into(),
                preset_name: Some("Chosen fixture preset".into()),
            }
        )]
    );
    host.update(cx, |host, cx| host.quit(cx));
}

#[gpui::test]
fn task_panel_archive_stopped_sends_one_owner_request(cx: &mut TestAppContext) {
    if child("task_panel_archive_stopped_sends_one_owner_request") {
        return;
    }
    let _app = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    let (fixture, git) = fixture();
    golive10_workspace(
        &fixture,
        &git.repo,
        json!([{"dir":git.repo,"session_uid":"placeholder-home"}]),
        json!([]),
    );
    let tasks: Vec<_> = (0..151).map(|i| {
        let mut task = task_at(&format!("stopped-{i}"), TaskLifecycle::Stopped, &git.worktree);
        task.workspace.name = "Placeholder".into();
        task.workspace.location = gitterm_core::tasks::WorkspaceLocationIdentity::Local {
            directory: git.repo.clone(),
        };
        task
    }).collect();
    let archived: Vec<_> = tasks[..150].iter().map(|task| &task.task_id).collect();
    let receipt = json!({ "archived": archived, "errors": ["1 queued task still in use"] });
    fixture.write_iced(tasks, vec![]);
    let fake = Arc::new(MirrorFake::default());
    let mut peer = mirror_peer(&fake, &fixture);
    let (host, _) = start_mirror(&fixture, fake.clone(), cx);
    peer.events.send(MirrorEvent::ReplayDone {
        task_host_error: String::new(),
        link_generation: "fixture-link".into(),
    }).unwrap();
    assert_eq!(mirror_command(&mut peer, cx), MirrorCommand::Ready);

    peer.workers.send(Ok(MirrorSnapshot {
        revision: 1,
        archive_busy_task_ids: vec!["stopped-150".into()],
        ..Default::default()
    })).unwrap();
    mirror_wait(cx, |cx| host.read_with(cx, |host, _| {
        host.archive_busy_tasks() == ["stopped-150"]
    }));
    let (shell, visual) = golive10_shell(&fixture, &host, cx);
    let panel = shell.update_in(visual, |shell, window, cx| {
        shell.show_task_rail(cx);
        shell.ensure_task_panel(window, cx)
    });
    crate::h2_tests::draw(visual);
    let inputs = shell.read_with(visual, |shell, cx| shell.task_inputs(cx));
    assert_eq!(panel.read_with(visual, |panel, _| {
        panel.cached_stopped_count(&inputs, &["stopped-150".into()])
    }), Some(150));
    *fake.action_reply.lock().unwrap() = Some(receipt);
    crate::h2_tests::click(visual, "task-archive-stopped");
    mirror_wait(cx, |cx| panel.read_with(cx, |panel, _| {
        panel.notice.as_deref() == Some("Archived 150 tasks. 1 queued task still in use")
    }));
    let actions = fake.actions.lock().unwrap();
    let [MirrorAction::ArchiveFinishedTasks(request)] = actions.as_slice() else {
        panic!("expected one bulk archive request");
    };
    assert!(request.workspace.is_none());
    let stopped = request.stopped.as_ref().unwrap();
    assert_eq!(stopped.workspace.as_ref().unwrap().dir, git.repo.to_str().unwrap());
    drop(actions);
    host.update(cx, |host, cx| host.quit(cx));
}
