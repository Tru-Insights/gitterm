//! H5b B8a: the task rail, Overview verbs and modals on a preview task host
//! seeded from a temp stand-in for Iced's store. No real config, git or process.
use super::*;
use crate::task_host::{GpuiTaskHost, HostConfig, Ingress, TaskHostOwner, owns_in_flight_work};
use gitterm_core::{
    preview::{Preview, ProtectedRoots},
    task_commands::runtime::command_channel,
    tasks::{
        AttemptState, ExecutorTarget, TaskAttention, TaskAttentionReason, TaskExecutionAttempt,
        TaskStoreDocument,
    },
};
use gpui::{TestAppContext, VisualTestContext};
use std::{cell::RefCell, rc::Rc};

/// The fixture workspace directory `crate::tasks::fixture_task` records.
const DIR: &str = "/tmp/fixture";

struct Fixture {
    dir: tempfile::TempDir,
    roots: Arc<Preview>,
    iced: PathBuf,
}
use std::sync::Arc;
impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let iced = base.join("iced");
        std::fs::create_dir(&iced).unwrap();
        let protected = ProtectedRoots::new(&base.join("fixture-home"), [iced.clone()]).unwrap();
        let roots = Arc::new(Preview::validate(&base.join("preview"), protected).unwrap());
        Self { dir, roots, iced }
    }
    fn source(&self) -> PathBuf {
        self.iced.join("tasks.json")
    }
    fn copy(&self) -> PathBuf {
        self.roots.root().join("tasks.json")
    }
    fn write_iced(&self, tasks: Vec<TaskRecord>) {
        let document = TaskStoreDocument {
            tasks,
            ..Default::default()
        };
        std::fs::write(self.source(), serde_json::to_vec(&document).unwrap()).unwrap();
    }
    /// A real directory for a Ready worktree, so it is not "missing".
    fn worktree(&self, name: &str) -> PathBuf {
        let path = self.dir.path().canonicalize().unwrap().join(name);
        std::fs::create_dir_all(&path).unwrap();
        path
    }
    fn start(&self, cx: &mut TestAppContext) -> Entity<TaskHostOwner> {
        let (sender, receiver) = command_channel();
        let config = HostConfig {
            roots: self.roots.clone(),
            iced_config: self.iced.clone(),
            ingress: Ingress::Channel(sender, receiver),
        };
        let owner = cx.update(|cx| TaskHostOwner::start(config, cx)).unwrap();
        cx.update(|cx| cx.set_global(GpuiTaskHost(owner.clone())));
        owner
    }
}

fn task(id: &str, lifecycle: TaskLifecycle) -> TaskRecord {
    let mut task = crate::tasks::fixture_task(id, &format!("Task {id}"), &format!("task/{id}"));
    task.lifecycle = lifecycle;
    // As in saved tasks: the repository's name, not the workspace's.
    task.workspace.name = "some-repository".into();
    let state = match lifecycle {
        TaskLifecycle::Running => Some(AttemptState::Running),
        TaskLifecycle::Queued => Some(AttemptState::Queued),
        TaskLifecycle::WaitingForInput => Some(AttemptState::WaitingForInput),
        _ => None,
    };
    if let Some(state) = state {
        task.attempts.push(TaskExecutionAttempt {
            attempt_id: format!("attempt-{id}"),
            executor: ExecutorTarget::Local,
            harness: None,
            state,
            started_at: task.created_at.clone(),
            ended_at: None,
            extra: Default::default(),
            session_ref: None,
            failure: None,
        });
        task.active_attempt_id = Some(format!("attempt-{id}"));
    }
    task
}

fn with_worktree(mut task: TaskRecord, path: PathBuf) -> TaskRecord {
    task.worktree.state = TaskWorktreeState::Ready;
    task.worktree.path = Some(path);
    task
}

#[test]
fn recovery_preserves_review_access_and_resumes_the_interrupted_worker() {
    use gitterm_core::tasks::{WorkerRecoveryFence, WorkerRecoveryReason};

    let mut task = with_worktree(task("recovery", TaskLifecycle::Interrupted), DIR.into());
    let session = |id: &str, conversation: &str| {
        serde_json::from_value(serde_json::json!({
            "task_session_id":id,"label":"Fixture","created_at":"t1","updated_at":"t1",
            "conversation":{"backend":"claude","session_id":conversation}
        }))
        .unwrap()
    };
    task.sessions = vec![
        session("interrupted", "worker-chat"),
        session("sibling", "sibling-chat"),
    ];
    task.sessions[0].worker = Some(Box::new(gitterm_core::tasks::WorkerSessionFacts {
        guarded: true,
        exit: Some(gitterm_core::tasks::WorkerExitDisposition::Interrupted),
        ..Default::default()
    }));
    task.attempts.push(TaskExecutionAttempt {
        attempt_id: "interrupted-attempt".into(),
        executor: ExecutorTarget::Local,
        harness: None,
        state: AttemptState::Interrupted,
        started_at: "t1".into(),
        ended_at: Some("t2".into()),
        session_ref: Some("interrupted".into()),
        failure: None,
        extra: Default::default(),
    });
    let inputs = inputs(&[]);
    assert_eq!(state_line(&task, &inputs), "Interrupted · agent restarted");
    assert!(verbs(&task, &inputs).contains(&Verb::Resume));
    assert_eq!(latest_conversation(&task), Some("worker-chat"));

    task.worker_recovery_fences.push(WorkerRecoveryFence {
        session_id: Some("sibling".into()),
        delegation_id: None,
        reason: WorkerRecoveryReason::MissingIdentity,
    });
    let actions = verbs(&task, &inputs);
    assert_eq!(state_line(&task, &inputs), "Recovery required");
    assert!(!actions.contains(&Verb::Resume));
    assert!(actions.contains(&Verb::ReviewChanges));
}

fn with_issue(mut task: TaskRecord) -> TaskRecord {
    task.issue = Some(
        serde_json::from_value(serde_json::json!({"provider": "linear", "key": "TRU-274"}))
            .unwrap(),
    );
    task
}

fn target(task_id: &str) -> Target {
    Target {
        tab_id: 7,
        session_uid: format!("uid-{task_id}"),
        task_id: Some(task_id.into()),
        task_session_id: Some(format!("session-{task_id}")),
    }
}

fn inputs(open: &[&str]) -> Inputs {
    Inputs {
        directories: Default::default(),
        presence: Default::default(),
        presence_error: None,
        workspace_name: "Fixture".into(),
        workspace_uid: None,
        has_workspace: true,
        location: Location::local(DIR),
        active_repo: Some(PathBuf::from(DIR)),
        selected: None,
        general_sessions: 1,
        compact: false,
        rail_worktrees_stale: false,
        open_sessions: open.iter().map(|id| target(id)).collect(),
        saved_task_tabs: vec![],
        titles: Default::default(),
        presets: vec![],
        open_chats: vec![],
        conversations: vec![],
        worktrees: vec![],
    }
}

/// `inputs` whose active session sits in a real, empty Git repository at
/// `repo` (Iced's `tab.status.is_git_repo`).
fn repo_inputs(repo: &Path, open: &[&str]) -> Inputs {
    git2::Repository::init(repo).unwrap();
    Inputs {
        active_repo: Some(repo.to_owned()),
        ..inputs(open)
    }
}

/// Renders the three surfaces the shell mounts, for click-level checks.
struct Surfaces {
    panel: Entity<TaskPanel>,
    inputs: Rc<RefCell<Inputs>>,
}
impl gpui::Render for Surfaces {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        cx.observe(&self.panel, |_, _, cx| cx.notify()).detach();
        let mut inputs = self.inputs.borrow().clone();
        let store = host(cx).and_then(|host| host.store().as_ref());
        let mut paths: Vec<_> = inputs
            .worktrees
            .iter()
            .map(|row| row.path.clone())
            .collect();
        if let Location::Local { dir, root } = &inputs.location {
            paths.extend([dir.clone(), root.clone()]);
        }
        if let Some(store) = store {
            for task in store.tasks() {
                if let WorkspaceLocationIdentity::Local { directory } = &task.workspace.location {
                    paths.push(directory.clone());
                }
                paths.extend(task.worktree.path.clone());
            }
        }
        inputs.directories = Rc::new(DirectorySnapshot::resolve(
            store.map(TaskStore::revision),
            paths,
            &HashMap::new(),
        ));
        inputs.presence = Rc::new(std::cell::RefCell::new(
            store
                .into_iter()
                .flat_map(|store| store.tasks())
                .filter(|task| {
                    task.executor == ExecutorTarget::Local
                        && task
                            .worktree
                            .path
                            .as_ref()
                            .is_some_and(|path| !path.is_dir())
                })
                .map(|task| task.task_id.clone())
                .collect(),
        ));
        div()
            .size_full()
            .flex()
            .child(
                div()
                    .w(px(360.))
                    .child(rail_view(&self.panel, inputs.clone(), cx)),
            )
            .child(overview_view(&self.panel, inputs.clone(), cx))
            .children(modal_view(&self.panel, inputs, cx))
    }
}

type Outcomes = Rc<RefCell<Vec<TaskPanelOutcome>>>;

fn surfaces(
    cx: &mut TestAppContext,
    inputs: Inputs,
) -> (
    Entity<TaskPanel>,
    Rc<RefCell<Inputs>>,
    &mut VisualTestContext,
    Outcomes,
) {
    cx.update(gpui_component::init);
    let outcomes = Outcomes::default();
    let shared = Rc::new(RefCell::new(inputs));
    let mut panel = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|_| TaskPanel::default());
        let sink = outcomes.clone();
        cx.subscribe(&view, move |_, _, outcome: &TaskPanelOutcome, _| {
            sink.borrow_mut().push(outcome.clone())
        })
        .detach();
        panel = Some(view.clone());
        let root = cx.new(|_| Surfaces {
            panel: view,
            inputs: shared.clone(),
        });
        gpui_component::Root::new(root, window, cx)
    });
    draw(cx);
    (panel.unwrap(), shared, cx, outcomes)
}

fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| {
        _ = window.draw(cx);
    });
    cx.run_until_parked();
}

fn wait_for_repo(
    cx: &mut VisualTestContext,
    mut ready: impl FnMut(&mut VisualTestContext) -> bool,
) {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        cx.run_until_parked();
        if ready(cx) {
            return;
        }
        assert!(std::time::Instant::now() < end, "Repo reply did not arrive");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

fn click(selector: &str, cx: &mut VisualTestContext) {
    draw(cx);
    let bounds = cx
        .debug_bounds(Box::leak(selector.to_owned().into_boxed_str()))
        .unwrap_or_else(|| panic!("{selector} is not visible"));
    cx.simulate_click(bounds.center(), gpui::Modifiers::none());
    draw(cx);
}

fn visible(selector: &str, cx: &mut VisualTestContext) -> bool {
    draw(cx);
    cx.debug_bounds(Box::leak(selector.to_owned().into_boxed_str()))
        .is_some()
}

fn notice(panel: &Entity<TaskPanel>, cx: &mut VisualTestContext) -> Option<String> {
    panel.read_with(cx, |panel, _| panel.notice.clone())
}

#[gpui::test]
fn task_rows_from_host_snapshot(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let fixture = Fixture::new();
    fixture.write_iced(vec![
        task("seeded-a", TaskLifecycle::Ready),
        task("seeded-b", TaskLifecycle::Completed),
    ]);
    let _owner = fixture.start(cx);
    // Iced's file changes after the seed; the rail keeps the host's copy
    // (the owner re-seeds only on its own poll).
    fixture.write_iced(vec![task("real-file-only", TaskLifecycle::Ready)]);
    cx.update(|cx| {
        let store = host(cx).unwrap().store().as_ref().unwrap();
        assert_eq!(store.path(), fixture.copy());
        let model = rail(store, &Location::local(DIR), RailFilter::All);
        let mut ids: Vec<_> = model.rows.iter().map(|t| t.task_id.as_str()).collect();
        ids.sort();
        assert_eq!(ids, ["seeded-a", "seeded-b"]);
        assert!(
            rail(store, &Location::local("/elsewhere"), RailFilter::All)
                .rows
                .is_empty()
        );
    });
    let (_, _, cx, outcomes) = surfaces(cx, inputs(&[]));
    assert!(visible("task-row-seeded-a", cx));
    assert!(!visible("task-row-real-file-only", cx));
    click("task-row-seeded-a", cx);
    assert_eq!(
        outcomes.borrow().as_slice(),
        [TaskPanelOutcome::Select("seeded-a".into())]
    );
}

#[gpui::test]
fn task_write_intents_show_notice(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    let fixture = Fixture::new();
    let ready = fixture.worktree("ready");
    // A recorded worktree that is gone makes this task "finished" too.
    let failed = with_worktree(
        task("failed", TaskLifecycle::Failed),
        fixture.dir.path().join("gone"),
    );
    fixture.write_iced(vec![
        failed,
        with_issue(with_worktree(
            task("linked", TaskLifecycle::Ready),
            ready.clone(),
        )),
        with_worktree(task("unlinked", TaskLifecycle::Ready), ready.clone()),
        task("queued", TaskLifecycle::Queued),
        with_worktree(task("running", TaskLifecycle::Running), ready),
    ]);
    let owner = fixture.start(cx);
    let source = std::fs::read(fixture.source()).unwrap();
    let copy = std::fs::read(fixture.copy()).unwrap();
    let open = repo_inputs(&fixture.worktree("session-repo"), &["running"]);
    let (panel, _, cx, outcomes) = surfaces(cx, open.clone());
    let expect = |write: Write, label: &str, cx: &mut VisualTestContext| {
        panel.update(cx, |panel, cx| panel.write(write.clone(), &open, cx));
        assert_eq!(
            notice(&panel, cx).as_deref(),
            Some(format!("{label} · not available in preview").as_str()),
            "{write:?}"
        );
    };
    expect(Write::ArchiveFailed, "Close task", cx);
    expect(Write::ArchiveFinished, "Close task", cx);
    expect(Write::Archive("linked".into()), "Close task", cx);
    expect(
        Write::Publish {
            task_id: "linked".into(),
            action: TaskPublish::PushBranch,
        },
        "Publish",
        cx,
    );
    expect(Write::Stop("running".into()), "Close session", cx);
    expect(Write::CancelQueue("queued".into()), "Save task", cx);

    // A task without an issue asks first (a read), then publishes on confirm.
    panel.update(cx, |panel, cx| {
        panel.notice = None;
        panel.write(
            Write::Publish {
                task_id: "unlinked".into(),
                action: TaskPublish::OpenDraftPr,
            },
            &open,
            cx,
        )
    });
    assert!(notice(&panel, cx).is_none());
    assert!(visible("task-publish-cancel", cx));
    click("task-publish-confirm", cx);
    assert_eq!(
        notice(&panel, cx).as_deref(),
        Some("Publish · not available in preview")
    );
    click("task-publish-cancel", cx);
    assert!(!panel.read_with(cx, |panel, _| panel.modal_open()));

    // Delete: the fixture's repository is not a git checkout, so the
    // inspection fails and, as in Iced, no confirm is offered.
    panel.update(cx, |panel, cx| panel.open_delete("linked", &open, cx));
    draw(cx);
    panel.read_with(cx, |panel, _| match &panel.modal {
        Some(Modal::Delete {
            inspection: Some(Err(_)),
            ..
        }) => {}
        _ => panic!("delete confirmation should show the failed inspection"),
    });
    assert!(!visible("task-delete-confirm", cx));
    click("task-delete-keep", cx);

    // Create: Iced's validation first, then the refusal.
    panel.update_in(cx, |panel, window, cx| panel.open_create(&open, window, cx));
    click("task-create-submit", cx);
    assert_eq!(
        panel.read_with(cx, |panel, _| match &panel.modal {
            Some(Modal::Create(form)) => form.error.clone(),
            _ => None,
        }),
        Some("Title is required".into())
    );
    panel.update_in(cx, |panel, window, cx| {
        let Some(Modal::Create(form)) = &panel.modal else {
            panic!("create form should be open")
        };
        let (title, objective) = (form.title.clone(), form.objective.clone());
        title.update(cx, |input, cx| input.set_value("Outcome", window, cx));
        objective.update(cx, |input, cx| input.set_value("Do the work", window, cx));
    });
    click("task-create-submit", cx);
    assert_eq!(
        notice(&panel, cx).as_deref(),
        Some("Create task · not available in preview")
    );
    click("task-create-cancel", cx);
    assert!(!panel.read_with(cx, |panel, _| panel.modal_open()));

    // Stop and close on a running task session's tab.
    panel.update(cx, |panel, cx| {
        panel.open_stop_and_close(target("running"), cx)
    });
    click("task-stop-and-close", cx);
    assert_eq!(
        notice(&panel, cx).as_deref(),
        Some("Close session · not available in preview")
    );
    click("task-close-keep", cx);
    assert!(!panel.read_with(cx, |panel, _| panel.modal_open()));

    // Iced's running-tab rule, from the host's record.
    cx.update(|_, cx| {
        let running = target("running");
        assert!(close_needs_confirm(&running, &running, false, cx));
        let settled = target("linked");
        assert!(!close_needs_confirm(&settled, &settled, false, cx));
    });

    // Nothing was written, queued or started.
    assert_eq!(std::fs::read(fixture.source()).unwrap(), source);
    assert_eq!(std::fs::read(fixture.copy()).unwrap(), copy);
    owner.read_with(cx, |owner, _| {
        assert!(!owns_in_flight_work(owner.host()));
        let store = owner.host().store().as_ref().unwrap();
        assert_eq!(
            store.get("queued").unwrap().lifecycle,
            TaskLifecycle::Queued
        );
        assert_eq!(
            store.get("failed").unwrap().lifecycle,
            TaskLifecycle::Failed
        );
    });
    assert!(
        outcomes
            .borrow()
            .iter()
            .all(|outcome| matches!(outcome, TaskPanelOutcome::Notice(_)))
    );
}

#[gpui::test]
fn task_filter_chips_match_iced(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let fixture = Fixture::new();
    let mut input = task("input", TaskLifecycle::Ready);
    input.attention = TaskAttention::raised(
        TaskAttentionReason::RequiresInput,
        &TaskAttention::default(),
        "2026-01-01T00:00:00Z",
    );
    let mut archived = task("archived", TaskLifecycle::Archived);
    archived.archived_at = Some("2026-01-02T00:00:00Z".into());
    let calm = task("calm", TaskLifecycle::Ready);
    fixture.write_iced(vec![input, archived, calm]);
    let _owner = fixture.start(cx);
    let (panel, _, cx, _) = surfaces(cx, inputs(&[]));
    cx.update(|_, cx| {
        let store = host(cx).unwrap().store().as_ref().unwrap();
        let all = rail(store, &Location::local(DIR), RailFilter::All);
        assert_eq!((all.active, all.needs_you), (2, 1));
        assert_eq!(all.rows[0].task_id, "input", "attention sorts first");
        let needs = rail(store, &Location::local(DIR), RailFilter::NeedsYou);
        assert_eq!(needs.rows.len(), 1);
        let archived = rail(store, &Location::local(DIR), RailFilter::Archived);
        assert_eq!(archived.rows[0].task_id, "archived");
        assert!(all.failed.is_empty() && all.finished.is_empty());
    });
    for chip in [
        "task-filter-all",
        "task-filter-needs-you",
        "task-filter-archived",
    ] {
        assert!(visible(chip, cx), "{chip}");
    }
    // Hidden at zero, as Iced.
    assert!(!visible("task-archive-failed", cx));
    assert!(!visible("task-archive-finished", cx));
    click("task-filter-needs-you", cx);
    assert_eq!(panel.read_with(cx, |p, _| p.filter), RailFilter::NeedsYou);
    assert!(visible("task-row-input", cx));
    assert!(!visible("task-row-calm", cx));
    click("task-filter-archived", cx);
    assert!(visible("task-row-archived", cx));
    // Archived rows offer no Archive.
    assert!(!visible("task-row-archive-archived", cx));
    click("task-filter-all", cx);
    assert!(visible("task-row-archive-calm", cx));
}

#[test]
fn task_controls_hidden_disabled_like_iced() {
    let path = PathBuf::from("/tmp/fixture-worktree");
    let running = with_worktree(task("running", TaskLifecycle::Running), path.clone());
    let start = |continuing| Verb::Start {
        continuing,
        enabled: true,
    };
    assert_eq!(
        verbs(&running, &inputs(&["running"])),
        [
            start(true),
            Verb::GoToSession("session-running".into()),
            Verb::ReviewChanges,
            Verb::PushBranch,
            Verb::OpenDraftPr,
            Verb::Stop,
            Verb::Archive { enabled: false },
        ]
    );
    // Stop needs an open session of the task.
    assert!(!verbs(&running, &inputs(&[])).contains(&Verb::Stop));
    assert!(!row_archivable(&running, false));

    let queued = task("queued", TaskLifecycle::Queued);
    let no_worktree = Verb::Start {
        continuing: false,
        enabled: false,
    };
    assert_eq!(
        verbs(&queued, &inputs(&[])),
        [
            no_worktree.clone(),
            Verb::CancelQueue,
            Verb::Archive { enabled: false }
        ]
    );
    assert!(!delete_opener(&queued));

    let mut settled = with_worktree(task("settled", TaskLifecycle::Completed), path.clone());
    settled.delivery.pr_url = Some("https://example.invalid/pr/1".into());
    assert_eq!(
        verbs(&settled, &inputs(&[])),
        [
            start(false),
            Verb::ReviewChanges,
            Verb::PushBranch,
            Verb::Archive { enabled: true },
        ]
    );
    assert!(row_archivable(&settled, false));
    assert!(
        !row_archivable(&settled, true),
        "compact rail hides Archive"
    );
    assert!(delete_opener(&settled));

    let archived = with_worktree(task("archived", TaskLifecycle::Archived), path);
    assert_eq!(
        verbs(&archived, &inputs(&[])),
        [no_worktree, Verb::Archive { enabled: false }]
    );
    assert!(!row_archivable(&archived, false));
    assert!(delete_opener(&archived));

    // A running task's tab asks before closing; a settled one does not.
    let current = target("running");
    let state = |task_live| session::State {
        target: current.clone(),
        control: session::TurnControl::Terminal,
        task_live,
        last_tab: false,
    };
    let close = session::Intent::Close {
        target: current.clone(),
        confirmed: false,
    };
    assert!(matches!(
        state(true).reduce(close.clone()),
        session::Effect::ConfirmClose(_)
    ));
    assert!(matches!(
        state(false).reduce(close),
        session::Effect::Close(_)
    ));
}

/// The h7 shell over an isolated Iced fixture, its preview task host seeded
/// with `tasks` (given the shell workspace's directory).
fn shell_with_tasks(
    cx: &mut TestAppContext,
    tasks: impl FnOnce(&Path) -> Vec<TaskRecord>,
) -> (
    Fixture,
    tempfile::TempDir,
    Entity<crate::Shell>,
    Entity<TaskPanel>,
    &mut VisualTestContext,
) {
    let (root, shell, cx) = crate::h7_tests::fixture(cx);
    let fixture = Fixture::new();
    fixture.write_iced(tasks(&root.path().join("work")));
    fixture.start(cx);
    let panel =
        cx.update(|window, cx| shell.update(cx, |shell, cx| shell.ensure_task_panel(window, cx)));
    draw(cx);
    (fixture, root, shell, panel, cx)
}

fn in_dir(mut task: TaskRecord, dir: &Path) -> TaskRecord {
    task.workspace.location = WorkspaceLocationIdentity::Local {
        directory: dir.to_owned(),
    };
    task
}

fn run_tabs(shell: &Entity<crate::Shell>, cx: &mut VisualTestContext) -> usize {
    cx.read(|cx| shell.read(cx).bottom.read(cx).input.tabs.len())
}

/// F1: Iced consumes background commands while a task prompt is up.
#[gpui::test]
fn task_modal_blocks_background_shortcuts(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (_fixture, _root, shell, panel, cx) = shell_with_tasks(cx, |_| vec![]);
    panel.update(cx, |panel, cx| {
        panel.open_stop_and_close(target("running"), cx)
    });
    draw(cx);
    cx.update(|window, cx| {
        let context = shell.update(cx, |shell, cx| shell.menu_context(window, cx));
        assert!(!context.contains("IcedMain"), "{context}");
    });
    cx.simulate_keystrokes("cmd-shift-r");
    draw(cx);
    assert_eq!(run_tabs(&shell, cx), 0, "the run shortcut reached run_repo");
    // Dismissed, the same chord runs again (it is the modal that blocks it).
    panel.update(cx, |panel, cx| panel.dismiss(cx));
    draw(cx);
    cx.update(|window, cx| {
        let context = shell.update(cx, |shell, cx| shell.menu_context(window, cx));
        assert!(context.contains("IcedMain"), "{context}");
    });
    cx.simulate_keystrokes("cmd-shift-r");
    draw(cx);
    assert_eq!(run_tabs(&shell, cx), 1);
}

/// F2: an archived row selects its task, from the host snapshot.
#[gpui::test]
fn archived_rail_row_selects_task(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (_fixture, _root, shell, _panel, cx) = shell_with_tasks(cx, |work| {
        let mut archived = in_dir(task("archived", TaskLifecycle::Archived), work);
        archived.archived_at = Some("2026-01-02T00:00:00Z".into());
        vec![archived]
    });
    cx.update(|window, cx| {
        shell.update(cx, |shell, cx| {
            shell.activate_rail_task("archived", window, cx)
        })
    });
    draw(cx);
    cx.read(|cx| assert_eq!(shell.read(cx).selected_task.as_deref(), Some("archived")));
    // A task outside the workspace's rail is not selected.
    cx.update(|window, cx| {
        shell.update(cx, |shell, cx| {
            shell.activate_rail_task("absent", window, cx)
        })
    });
    cx.read(|cx| assert_eq!(shell.read(cx).selected_task.as_deref(), Some("archived")));
}

/// F3: a remote workspace's tasks match on remote id and root, as Iced.
#[test]
fn remote_workspace_rail_matches_remote_and_root() {
    let remote = |id: &str, remote_id: &str, root: &str| {
        let mut task = task(id, TaskLifecycle::Ready);
        task.workspace.location = WorkspaceLocationIdentity::RemoteAgent {
            remote_id: remote_id.into(),
            root: root.into(),
        };
        task
    };
    let location = Location::Remote {
        remote_id: "agent-1".into(),
        root: "/srv/repo".into(),
    };
    assert!(in_workspace(
        &remote("a", "agent-1", "/srv/repo"),
        &location
    ));
    assert!(!in_workspace(
        &remote("b", "agent-2", "/srv/repo"),
        &location
    ));
    assert!(!in_workspace(
        &remote("c", "agent-1", "/srv/other"),
        &location
    ));
    assert!(!in_workspace(
        &task("local", TaskLifecycle::Ready),
        &location
    ));
    // A local workspace matches its root as well as its directory.
    let local = Location::Local {
        dir: "/tmp/elsewhere".into(),
        root: DIR.into(),
    };
    assert!(in_workspace(&task("local", TaskLifecycle::Ready), &local));
    assert!(!in_workspace(&remote("a", "agent-1", "/srv/repo"), &local));
}

/// F4: Escape closes each task modal before background navigation and
/// gives focus back to the shell.
#[gpui::test]
fn escape_dismisses_task_modals(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (_fixture, root, shell, panel, cx) = shell_with_tasks(cx, |work| {
        vec![with_worktree(
            in_dir(task("ready", TaskLifecycle::Ready), work),
            work.to_owned(),
        )]
    });
    let shell_focus = cx.read(|cx| shell.read(cx).focus.clone());
    let work = root.path().join("work");
    let open = Inputs {
        location: Location::local(&work),
        ..repo_inputs(&work, &[])
    };
    type Open<'a> = &'a dyn Fn(&mut TaskPanel, &mut Window, &mut Context<TaskPanel>);
    let opens: [Open; 4] = [
        &|panel, window, cx| panel.open_create(&open, window, cx),
        &|panel, _, cx| panel.open_stop_and_close(target("ready"), cx),
        &|panel, _, cx| panel.open_delete("ready", &open, cx),
        &|panel, _, cx| {
            panel.modal = Some(Modal::Publish {
                task_id: "ready".into(),
                action: TaskPublish::PushBranch,
                error: None,
            });
            cx.notify();
        },
    ];
    for (index, open_modal) in opens.iter().enumerate() {
        panel.update_in(cx, |panel, window, cx| open_modal(panel, window, cx));
        draw(cx);
        assert!(
            panel.read_with(cx, |panel, _| panel.modal_open()),
            "modal {index}"
        );
        cx.simulate_keystrokes("escape");
        draw(cx);
        assert!(
            !panel.read_with(cx, |panel, _| panel.modal_open()),
            "modal {index}"
        );
        cx.update(|window, _| assert!(shell_focus.is_focused(window), "modal {index}"));
    }
}

/// F5: the create form goes through the core reducer's validation.
#[gpui::test]
fn create_uses_core_validation(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let fixture = Fixture::new();
    fixture.write_iced(vec![]);
    let _owner = fixture.start(cx);
    let open = repo_inputs(&fixture.worktree("session-repo"), &[]);
    let (panel, _, cx, _) = surfaces(cx, open.clone());
    let form_error = |cx: &mut VisualTestContext| {
        panel.read_with(cx, |panel, _| match &panel.modal {
            Some(Modal::Create(form)) => form.error.clone(),
            _ => None,
        })
    };
    let fill = |issue: &str, custom_base: Option<&str>, cx: &mut VisualTestContext| {
        panel.update_in(cx, |panel, window, cx| {
            let Some(Modal::Create(form)) = &mut panel.modal else {
                panic!("create form should be open")
            };
            // As a pick in the base picker does (Iced `base_touched`).
            form.base_custom = custom_base.is_some();
            form.base_touched = true;
            let fields = [
                (form.title.clone(), "Outcome"),
                (form.objective.clone(), "Do the work"),
                (form.issue.clone(), issue),
                (form.custom_base.clone(), custom_base.unwrap_or_default()),
            ];
            for (field, value) in fields {
                field.update(cx, |input, cx| input.set_value(value, window, cx));
            }
        });
    };
    panel.update_in(cx, |panel, window, cx| panel.open_create(&open, window, cx));
    fill("", Some("  "), cx);
    click("task-create-submit", cx);
    assert_eq!(
        form_error(cx).as_deref(),
        Some("Base reference is required")
    );
    assert!(
        notice(&panel, cx).is_none(),
        "no preview notice before validation"
    );
    fill("tru-105", None, cx);
    click("task-create-submit", cx);
    assert_eq!(
        form_error(cx).as_deref(),
        Some("Linear issue must look like TRU-105")
    );
    assert!(notice(&panel, cx).is_none());
    fill("TRU-105", Some(" origin/main "), cx);
    click("task-create-submit", cx);
    assert_eq!(
        notice(&panel, cx).as_deref(),
        Some("Create task · not available in preview")
    );
}

/// F6: a Ready task with an open session reads Iced's session copy.
#[test]
fn rail_state_label_reads_open_sessions() {
    use gitterm_core::tasks::{ObjectiveDeliveryState, TaskSessionRecord};
    let mut ready = task("ready", TaskLifecycle::Ready);
    let session = |delivery| TaskSessionRecord {
        task_session_id: "session-ready".into(),
        label: "Claude".into(),
        harness: None,
        conversation: None,
        objective_delivery: delivery,
        worker: None,
        extra: Default::default(),
        launch_identity: None,
        created_at: ready.created_at.clone(),
        updated_at: ready.created_at.clone(),
    };
    assert_eq!(
        state_line(&ready, &inputs(&["ready"])),
        "Ready · not started"
    );
    for (delivery, expected) in [
        (
            ObjectiveDeliveryState::NotDelivered,
            "Session open · no brief",
        ),
        (ObjectiveDeliveryState::Delivered, "Session open · briefed"),
        (
            ObjectiveDeliveryState::Unknown,
            "Session open · delivery unknown",
        ),
    ] {
        ready.sessions = vec![session(delivery)];
        assert_eq!(state_line(&ready, &inputs(&["ready"])), expected);
        // Another task's open session does not count.
        assert_eq!(
            state_line(&ready, &inputs(&["other"])),
            "Ready · not started"
        );
    }
}

/// T09c: Iced `task_base_choices`' own cases.
#[test]
fn base_choices_prefer_develop_then_main_then_current() {
    let branch = |name: &str, current| (name.to_owned(), current);
    let (choices, selected) = base_choices(&[
        branch("feature/zeta", false),
        branch("main", true),
        branch("develop", false),
    ]);
    assert_eq!(selected, "develop");
    assert_eq!(
        choices,
        ["develop", "main", "feature/zeta", "HEAD", CUSTOM_BASE]
    );
    let (_, selected) = base_choices(&[branch("main", false), branch("release", true)]);
    assert_eq!(selected, "main");
    let (choices, selected) = base_choices(&[branch("release", true), branch("Alpha", false)]);
    assert_eq!(selected, "release");
    assert_eq!(choices, ["release", "Alpha", "HEAD", CUSTOM_BASE]);
    let (choices, selected) = base_choices(&[]);
    assert_eq!(selected, "HEAD");
    assert_eq!(choices, ["HEAD", CUSTOM_BASE]);
}

fn git(dir: &Path, args: &[&str]) {
    let status = gitterm_core::git_status::git_command()
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

/// T09c: the form reads the repository's local branches (a git read) and
/// selects Iced's preferred base; a failed read keeps `HEAD`.
#[test]
fn create_form_lists_local_branches() {
    let cx = &mut TestAppContext::single();
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    let fixture = Fixture::new();
    fixture.write_iced(vec![]);
    fixture.start(cx);
    let repo = fixture.worktree("repo");
    git(&repo, &["init", "-q", "-b", "feature"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "fixture"]);
    for name in ["main", "develop", "zeta"] {
        git(&repo, &["branch", name]);
    }
    let refs_before = std::fs::read_dir(repo.join(".git/refs/heads"))
        .unwrap()
        .count();
    let (panel, _, cx, _) = surfaces(cx, inputs(&[]));
    let _repo = crate::repo_client::attach_fixture_scope(cx, &repo, &[]);
    let base = |panel: &Entity<TaskPanel>, cx: &mut VisualTestContext| {
        panel.read_with(cx, |panel, cx| match &panel.modal {
            Some(Modal::Create(form)) => (
                form.branches_loading,
                form.base.read(cx).selected_value().cloned(),
            ),
            _ => panic!("create form should be open"),
        })
    };
    let open = Inputs {
        location: Location::local(&repo),
        active_repo: Some(repo.clone()),
        ..inputs(&[])
    };
    panel.update_in(cx, |panel, window, cx| panel.open_create(&open, window, cx));
    wait_for_repo(cx, |cx| !base(&panel, cx).0);
    assert_eq!(base(&panel, cx), (false, Some("develop".to_owned())));
    assert_eq!(
        std::fs::read_dir(repo.join(".git/refs/heads"))
            .unwrap()
            .count(),
        refs_before
    );
}

/// Iced `TaskCreateOpen`'s refusals, in its order, each with Iced's text and
/// no form opened.
#[test]
fn create_refuses_without_workspace_session_or_git_repository() {
    let cx = &mut TestAppContext::single();
    let _test_app = crate::test_app::Cleanup::new(cx);
    let fixture = Fixture::new();
    fixture.write_iced(vec![]);
    fixture.start(cx);
    let (panel, _, cx, _) = surfaces(cx, inputs(&[]));
    let refusal = |open: Inputs, cx: &mut VisualTestContext| {
        panel.update_in(cx, |panel, window, cx| panel.open_create(&open, window, cx));
        assert!(
            !panel.read_with(cx, |panel, _| panel.modal_open()),
            "no form opens"
        );
        notice(&panel, cx)
    };
    assert_eq!(
        refusal(Inputs::default(), cx).as_deref(),
        Some("Open a local workspace before creating a task")
    );
    // Point 3: a workspace with no active session.
    assert_eq!(
        refusal(
            Inputs {
                active_repo: None,
                ..inputs(&[])
            },
            cx
        )
        .as_deref(),
        Some("Open a repository session before creating a task")
    );
    // Point 4: the active session's folder is not a Git repository.
    let plain = fixture.worktree("plain");
    let _repo = crate::repo_client::attach_fixture_scope(cx, &plain, &[]);
    let open = Inputs {
        active_repo: Some(plain.clone()),
        ..inputs(&[])
    };
    panel.update_in(cx, |panel, window, cx| panel.open_create(&open, window, cx));
    let expected = format!("{} is not a Git repository", plain.display());
    wait_for_repo(cx, |cx| notice(&panel, cx).as_deref() == Some(&expected));
    assert_eq!(notice(&panel, cx), Some(expected));
    assert!(!panel.read_with(cx, |panel, _| panel.modal_open()));
}

/// Iced's `canonical_task_workspace_directory`: a session inside another
/// task's worktree creates its task against the owning repository.
#[gpui::test]
fn create_from_a_task_worktree_uses_the_owning_repository(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    let fixture = Fixture::new();
    let owner_repo = fixture.worktree("owner-repo");
    let tree = fixture.worktree("owner-repo-task-tree");
    let session = tree.join("crates");
    std::fs::create_dir_all(&session).unwrap();
    git2::Repository::init(&tree).unwrap();
    fixture.write_iced(vec![in_dir(
        with_worktree(task("sibling", TaskLifecycle::Ready), tree.clone()),
        &owner_repo,
    )]);
    fixture.start(cx);
    let open = Inputs {
        location: Location::local(&owner_repo),
        active_repo: Some(session),
        ..inputs(&[])
    };
    let (panel, _, cx, _) = surfaces(cx, open.clone());
    panel.update_in(cx, |panel, window, cx| panel.open_create(&open, window, cx));
    panel.read_with(cx, |panel, _| match &panel.modal {
        Some(Modal::Create(form)) => assert_eq!(form.repository_path, owner_repo),
        _ => panic!("create form should be open"),
    });
}

fn with_conversation(mut task: TaskRecord) -> TaskRecord {
    task.sessions.push(
        serde_json::from_value(serde_json::json!({
            "task_session_id": "worker-1",
            "label": "Codex",
            "conversation": {"backend": "codex", "session_id": "conversation-1"},
            "objective_delivery": "unknown",
            "created_at": task.created_at,
            "updated_at": task.updated_at,
        }))
        .unwrap(),
    );
    task
}

/// T03/T03a/T04: Start with / Resume / Go to session. Opening the picker and
/// focusing a session are reads; launches stop at the preview notice.
#[gpui::test]
fn start_resume_and_go_to_session_like_iced(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let fixture = Fixture::new();
    let ready = fixture.worktree("ready");
    fixture.write_iced(vec![
        with_conversation(with_worktree(
            task("stopped", TaskLifecycle::Stopped),
            ready.clone(),
        )),
        with_worktree(task("fresh", TaskLifecycle::Interrupted), ready.clone()),
        with_worktree(task("running", TaskLifecycle::Running), ready),
    ]);
    fixture.start(cx);
    let source = std::fs::read(fixture.source()).unwrap();
    let copy = std::fs::read(fixture.copy()).unwrap();
    let open = inputs(&["running"]);
    let (panel, shared, cx, outcomes) = surfaces(cx, open.clone());
    let select = |id: &str, cx: &mut VisualTestContext| {
        shared.borrow_mut().selected = Some(id.into());
        panel.update(cx, |panel, cx| {
            panel.notice = None;
            cx.notify()
        });
        outcomes.borrow_mut().clear();
        draw(cx);
    };
    let launch = Some("Launch session · not available in preview");

    select("stopped", cx);
    assert!(visible("task-details", cx) && visible("task-sessions", cx));
    assert!(!visible("task-go-to-session", cx), "no open session");
    click("task-start", cx);
    assert_eq!(
        outcomes.borrow().as_slice(),
        [TaskPanelOutcome::Pick("stopped".into())]
    );
    // A recorded conversation resumes: a launch.
    click("task-resume", cx);
    assert_eq!(notice(&panel, cx).as_deref(), launch);

    // No conversation: Iced's Resume falls back to the picker.
    select("fresh", cx);
    click("task-resume", cx);
    assert_eq!(
        outcomes.borrow().as_slice(),
        [TaskPanelOutcome::Pick("fresh".into())]
    );
    assert!(notice(&panel, cx).is_none());
    // The picker's choice is a launch.
    panel.update(cx, |panel, cx| {
        panel.write(
            Write::Launch {
                task_id: "fresh".into(),
                preset: None,
            },
            &open,
            cx,
        )
    });
    assert_eq!(notice(&panel, cx).as_deref(), launch);

    select("running", cx);
    assert!(!visible("task-resume", cx));
    click("task-go-to-session", cx);
    assert_eq!(
        outcomes.borrow().as_slice(),
        [TaskPanelOutcome::FocusSession("session-running".into())]
    );
    outcomes.borrow_mut().clear();
    click("task-session-0", cx);
    assert_eq!(
        outcomes.borrow().as_slice(),
        [TaskPanelOutcome::FocusSession("session-running".into())]
    );
    assert_eq!(std::fs::read(fixture.source()).unwrap(), source);
    assert_eq!(std::fs::read(fixture.copy()).unwrap(), copy);
}

/// The Overview's detail rows, as Iced's `view_task_detail` lists them.
#[test]
fn overview_detail_rows_match_iced() {
    let mut settled = with_issue(with_worktree(
        task("settled", TaskLifecycle::Completed),
        PathBuf::from("/tmp/fixture-worktree"),
    ));
    settled.delivery.commit_sha = Some("0123456789abcdef".into());
    settled.last_error = Some("fixture error".into());
    let rows = detail_rows(&settled, &inputs(&[]));
    let labels: Vec<_> = rows.iter().map(|(label, _)| *label).collect();
    assert_eq!(
        labels,
        [
            "STATE",
            "DELIVERY",
            "ISSUE",
            "BASE",
            "BRANCH",
            "WORKTREE",
            "CREATED BY",
            "STOP WHEN",
            "LAST ERROR",
        ]
    );
    let value = |label| rows.iter().find(|(l, _)| *l == label).unwrap().1.clone();
    assert_eq!(value("DELIVERY"), "0123456789 · no PR");
    assert_eq!(value("ISSUE"), "TRU-274 ↗");
    assert_eq!(value("BRANCH"), "task/settled");
    assert_eq!(value("WORKTREE"), "/tmp/fixture-worktree");
    assert_eq!(value("STOP WHEN"), "Tests pass");

    // An active task adds Iced's live rows, from the stored snapshot.
    let running = task("running", TaskLifecycle::Running);
    let rows = detail_rows(&running, &inputs(&[]));
    let value = |label| rows.iter().find(|(l, _)| *l == label).map(|r| r.1.clone());
    assert_eq!(value("WORKTREE").as_deref(), Some("Not prepared"));
    assert_eq!(value("PHASE").as_deref(), Some("Working"));
    assert_eq!(value("LAST ACTIVITY").as_deref(), Some("Not observed yet"));
    assert_eq!(value("CHANGED FILES").as_deref(), Some("Not checked yet"));
    assert!(value("ELAPSED").is_some());
    assert!(value("VERIFICATION").is_some());
}

/// T04: Go to session focuses the open tab carrying the task session; the
/// picker's Continue is a launch and stops at the notice.
#[gpui::test]
fn go_to_session_focuses_the_open_tab(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (_fixture, _root, shell, panel, cx) = shell_with_tasks(cx, |work| {
        vec![with_worktree(
            in_dir(task("ready", TaskLifecycle::Ready), work),
            work.to_owned(),
        )]
    });
    let id = cx.update(|_, cx| {
        let state = shell.read(cx).active(cx);
        let id = state.sessions[0].id;
        let pane = state.panes[&crate::session_pane_id(id)].clone();
        pane.update(cx, |pane, _| {
            pane.session = Some(Target {
                task_id: Some("ready".into()),
                task_session_id: Some("session-ready".into()),
                ..target("ready")
            })
        });
        id
    });
    shell.update(cx, |shell, _| shell.selected_task = None);
    cx.update(|window, cx| {
        shell.update(cx, |shell, cx| {
            shell.focus_task_session("session-ready", window, cx)
        })
    });
    draw(cx);
    cx.read(|cx| {
        let shell = shell.read(cx);
        assert_eq!(shell.active(cx).active_session, Some(id));
        assert_eq!(shell.selected_task.as_deref(), Some("ready"));
    });
    cx.update(|window, cx| {
        shell.update(cx, |shell, cx| {
            shell.focus_task_session("gone-1234567", window, cx)
        })
    });
    assert_eq!(
        notice(&panel, cx).as_deref(),
        Some("Task session gone-123 is no longer open")
    );
    // Start with opens the task's session picker; its Terminal row launches.
    cx.update(|window, cx| {
        shell.update(cx, |shell, cx| shell.open_task_picker("ready", window, cx))
    });
    draw(cx);
    assert!(cx.read(|cx| shell.read(cx).session_picker.is_some()));
    cx.update(|window, cx| {
        shell.update(cx, |shell, cx| {
            shell.select_picker_outcome(
                &crate::session_picker::SessionPickerOutcome::Continue {
                    task_id: "ready".into(),
                    preset: None,
                },
                "Terminal",
                window,
                cx,
            )
        })
    });
    assert_eq!(
        notice(&panel, cx).as_deref(),
        Some("Launch session · not available in preview")
    );
}

/// Iced `task_session_count` / `first_open_task_tab` search every workspace.
#[gpui::test]
fn overview_session_verbs_find_sessions_in_other_workspaces(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (_fixture, _root, shell, _panel, cx) = shell_with_tasks(cx, |work| {
        vec![with_worktree(
            in_dir(task("ready", TaskLifecycle::Ready), work),
            work.to_owned(),
        )]
    });
    let pane = cx.read(|cx| {
        let this = shell.read(cx);
        let active = this.active_workspace(cx);
        let other = this
            .workspaces
            .iter()
            .find(|state| Some(state.workspace.id) != active)
            .expect("a second workspace");
        other.panes[&crate::session_pane_id(other.sessions[0].id)].clone()
    });
    cx.update(|_, cx| {
        pane.update(cx, |pane, _| {
            pane.session = Some(Target {
                task_id: Some("ready".into()),
                task_session_id: Some("session-ready".into()),
                ..target("ready")
            })
        })
    });
    let inputs = cx.read(|cx| shell.read(cx).task_inputs(cx));
    assert_eq!(inputs.task_sessions("ready").count(), 1);
    let task = task("ready", TaskLifecycle::Ready);
    let task = with_worktree(task, PathBuf::from(DIR));
    let verbs = verbs(&task, &inputs);
    assert!(matches!(
        verbs[0],
        Verb::Start {
            continuing: true,
            ..
        }
    ));
    assert!(verbs.contains(&Verb::GoToSession("session-ready".into())));
}

#[gpui::test]
fn preview_without_agent_refuses_worktree_delete(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let fixture = Fixture::new();
    let repo = fixture.worktree("repo");
    let worktree = fixture.worktree("checkout");
    fixture.write_iced(vec![with_worktree(
        in_dir(task("ready", TaskLifecycle::Ready), &repo),
        worktree.clone(),
    )]);
    fixture.start(cx);
    let source = std::fs::read(fixture.source()).unwrap();
    let copy = std::fs::read(fixture.copy()).unwrap();
    let open = inputs(&[]);
    let (panel, _, cx, _) = surfaces(cx, open.clone());
    panel.update(cx, |panel, cx| panel.open_delete("ready", &open, cx));
    draw(cx);
    assert!(panel.read_with(cx, |panel, _| matches!(
        panel.modal,
        Some(Modal::Delete {
            inspection: Some(Err(_)),
            ..
        })
    )));
    assert!(cx.debug_bounds("task-delete-confirm").is_none());
    panel.update(cx, |panel, cx| panel.write(Write::DeleteConfirm, &open, cx));
    assert_eq!(std::fs::read(fixture.source()).unwrap(), source);
    assert_eq!(std::fs::read(fixture.copy()).unwrap(), copy);
    assert!(worktree.is_dir());
}

/// T04: `Start with` / `+ Continue` copies the task's handoff prompt (the
/// core `task_handoff_prompt`, as Iced) and the picker says so.
#[gpui::test]
fn overview_copies_handoff_prompt(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (_fixture, _root, shell, _panel, cx) = shell_with_tasks(cx, |work| {
        vec![with_worktree(
            in_dir(task("ready", TaskLifecycle::Ready), work),
            work.to_owned(),
        )]
    });
    cx.update(|window, cx| {
        shell.update(cx, |shell, cx| {
            shell.activate_rail_task("ready", window, cx)
        })
    });
    click("task-start", cx);
    let expected = cx.read(|cx| {
        task_handoff_prompt(
            host(cx)
                .unwrap()
                .store()
                .as_ref()
                .unwrap()
                .get("ready")
                .unwrap(),
            None,
        )
    });
    assert!(expected.starts_with("Continue GitTerm task ready: Task ready"));
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some(expected)
    );
    // Iced's `handoff copied` line under CONTINUE TASK.
    assert!(visible("session-picker-handoff-copied", cx));
}

fn preset(name: &str, command: &str) -> gitterm_core::settings::AgentPreset {
    gitterm_core::settings::AgentPreset {
        name: name.into(),
        command: command.into(),
        resume_command: None,
        icon: String::new(),
        color: gitterm_core::settings::WorkspaceColor::Blue,
    }
}

fn conversation_session(id: &str, backend: &str, chat: &str, created: &str) -> serde_json::Value {
    serde_json::json!({
        "task_session_id": id,
        "label": format!("{backend} worker"),
        "conversation": {"backend": backend, "session_id": chat},
        "objective_delivery": "unknown",
        "created_at": created,
        "updated_at": created,
    })
}

/// A task with an open, a finished, a plain and (no worktree) a kept
/// conversation, per Iced's CONVERSATION HISTORY.
fn history_task(id: &str, worktree: Option<PathBuf>) -> TaskRecord {
    let mut task = task(id, TaskLifecycle::Stopped);
    task.sessions = ["open", "final", "plain"]
        .iter()
        .zip(["codex", "claude", "pi"])
        .map(|(name, backend)| {
            serde_json::from_value(conversation_session(
                &format!("worker-{name}"),
                backend,
                &format!("chat-{name}"),
                &task.created_at,
            ))
            .unwrap()
        })
        .collect();
    match worktree {
        Some(path) => with_worktree(task, path),
        None => task,
    }
}

fn open_chat(chat: &str, task_id: &str, session: &str) -> OpenChat {
    OpenChat {
        chat_id: chat.into(),
        target: Target {
            tab_id: 9,
            session_uid: format!("uid-{chat}"),
            task_id: Some(task_id.into()),
            task_session_id: Some(session.into()),
        },
    }
}

fn finished_worker(task_id: &str, session: &str) -> serde_json::Value {
    serde_json::json!({
        "delegation_id": "delegation-1", "kind": "implement",
        "parent": {"session_uid": "parent", "workspace": "Fixture", "cwd": DIR},
        "child": {"runner": "task_session", "task_id": task_id, "task_session_id": session},
        "brief": "work", "status": {"state": "failed", "message": "worker ended"},
        "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
    })
}

fn history_labels(
    task_id: &str,
    inputs: &Inputs,
    cx: &mut VisualTestContext,
) -> Vec<(String, String, String, &'static str)> {
    cx.read(|cx| {
        let host = host(cx).unwrap();
        let store = host.store().as_ref().unwrap();
        history(store.get(task_id).unwrap(), store, inputs)
            .into_iter()
            .map(|row| (row.badge, row.title, row.short_id, row.state.label()))
            .collect()
    })
}

/// T03b: the history rows read the task record: Iced's labels, order and
/// per-row state. `Open` focuses the tab; `Resume`/`Reopen` are launches.
#[gpui::test]
fn conversation_history_matches_iced(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let fixture = Fixture::new();
    let ready = fixture.worktree("ready");
    let mut tasks = vec![
        history_task("hist", Some(ready.clone())),
        history_task("kept", None),
        with_worktree(task("empty", TaskLifecycle::Stopped), ready),
    ];
    let mut document = TaskStoreDocument {
        tasks: vec![],
        ..Default::default()
    };
    document
        .delegations
        .push(serde_json::from_value(finished_worker("hist", "worker-final")).unwrap());
    document.tasks.append(&mut tasks);
    std::fs::write(fixture.source(), serde_json::to_vec(&document).unwrap()).unwrap();
    fixture.start(cx);
    let mut open = inputs(&[]);
    open.presets = vec![preset("Claude", "claude")];
    open.open_chats = vec![open_chat("chat-open", "hist", "worker-open")];
    let (panel, shared, cx, outcomes) = surfaces(cx, open.clone());
    shared.borrow_mut().selected = Some("hist".into());
    draw(cx);

    assert_eq!(
        history_labels("hist", &open, cx),
        [
            (
                "⌁".into(),
                "Codex · codex worker".into(),
                "chat-ope".into(),
                "Open"
            ),
            // The Claude preset has no icon: its first letter.
            (
                "C".into(),
                "Claude · claude worker".into(),
                "chat-fin".into(),
                "Reopen"
            ),
            (
                "π".into(),
                "Pi · pi worker".into(),
                "chat-pla".into(),
                "Resume"
            ),
        ]
    );
    let none = inputs(&[]);
    assert_eq!(
        history_labels("kept", &none, cx)
            .into_iter()
            .map(|row| row.3)
            .collect::<Vec<_>>(),
        ["Transcript kept"; 3]
    );

    click("task-history-row-0", cx);
    assert_eq!(
        outcomes.borrow().as_slice(),
        [TaskPanelOutcome::FocusConversation("uid-chat-open".into())]
    );
    assert!(notice(&panel, cx).is_none());
    let launch = Some("Launch session · not available in preview");
    for row in [1, 2] {
        panel.update(cx, |panel, cx| {
            panel.notice = None;
            cx.notify()
        });
        click(&format!("task-history-row-{row}"), cx);
        assert_eq!(notice(&panel, cx).as_deref(), launch, "row {row}");
    }

    // No worktree: the row is inert, as Iced's disabled button.
    shared.borrow_mut().selected = Some("kept".into());
    panel.update(cx, |panel, cx| {
        panel.notice = None;
        cx.notify()
    });
    outcomes.borrow_mut().clear();
    click("task-history-row-1", cx);
    assert!(notice(&panel, cx).is_none() && outcomes.borrow().is_empty());

    // No conversations: Iced's empty state, no rows.
    shared.borrow_mut().selected = Some("empty".into());
    assert!(!visible("task-history-row-0", cx));
    assert!(visible("task-history", cx));
}

/// T03a: `▸ Resume` focuses the tab of the recorded conversation when it
/// is open, as Iced's `resume_task_conversation`, and launches otherwise.
#[gpui::test]
fn resume_finds_the_open_conversation_tab(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let fixture = Fixture::new();
    let ready = fixture.worktree("ready");
    let mut document = TaskStoreDocument {
        tasks: vec![history_task("hist", Some(ready))],
        ..Default::default()
    };
    document
        .delegations
        .push(serde_json::from_value(finished_worker("hist", "worker-plain")).unwrap());
    std::fs::write(fixture.source(), serde_json::to_vec(&document).unwrap()).unwrap();
    fixture.start(cx);
    // The latest conversation is `chat-plain`.
    let mut open = inputs(&[]);
    let (panel, shared, cx, outcomes) = surfaces(cx, open.clone());
    shared.borrow_mut().selected = Some("hist".into());
    click("task-resume", cx);
    assert_eq!(
        notice(&panel, cx).as_deref(),
        Some("Launch session · not available in preview")
    );
    assert!(!focused(&outcomes));

    // Another conversation open does not count; the latest one does.
    open.open_chats = vec![open_chat("chat-open", "hist", "worker-open")];
    *shared.borrow_mut() = Inputs {
        selected: Some("hist".into()),
        ..open.clone()
    };
    panel.update(cx, |panel, cx| {
        panel.notice = None;
        cx.notify()
    });
    click("task-resume", cx);
    assert!(!focused(&outcomes));

    // The latest conversation is open, but its worker finished: Iced refuses.
    open.open_chats = vec![open_chat("chat-plain", "hist", "worker-plain")];
    *shared.borrow_mut() = Inputs {
        selected: Some("hist".into()),
        ..open.clone()
    };
    panel.update(cx, |panel, cx| {
        panel.notice = None;
        cx.notify()
    });
    click("task-resume", cx);
    assert_eq!(
        notice(&panel, cx).as_deref(),
        Some("This finished worker is closing. Reopen its conversation after its tab closes.")
    );
    assert!(!focused(&outcomes));

    // An open, live tab is focused; nothing launches.
    open.open_chats = vec![open_chat("chat-plain", "hist", "worker-live")];
    *shared.borrow_mut() = Inputs {
        selected: Some("hist".into()),
        ..open
    };
    panel.update(cx, |panel, cx| {
        panel.notice = None;
        cx.notify()
    });
    outcomes.borrow_mut().clear();
    click("task-resume", cx);
    assert!(notice(&panel, cx).is_none());
    assert_eq!(
        outcomes.borrow().as_slice(),
        [TaskPanelOutcome::FocusConversation("uid-chat-plain".into())]
    );
}

fn focused(outcomes: &Outcomes) -> bool {
    outcomes
        .borrow()
        .iter()
        .any(|outcome| matches!(outcome, TaskPanelOutcome::FocusConversation(_)))
}

/// T03: the first verb names Iced's first agent preset and the task picker
/// lists the presets, then Terminal.
#[gpui::test]
fn start_names_the_first_preset_and_the_picker_lists_presets(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    assert_eq!(start_label(false, "agent"), "▸ Start with agent ▾");
    assert_eq!(start_label(true, "Claude"), "+ Continue ▾");
    let (_fixture, _root, shell, _panel, cx) = shell_with_tasks(cx, |work| {
        vec![with_worktree(
            in_dir(task("ready", TaskLifecycle::Ready), work),
            work.to_owned(),
        )]
    });
    shell.update(cx, |shell, _| {
        shell.agent_presets = vec![preset("Fixture Agent", "fixture-agent"), preset("Pi", "pi")]
    });
    let inputs = cx.read(|cx| shell.read(cx).task_inputs(cx));
    assert_eq!(
        start_label(false, inputs.default_agent()),
        "▸ Start with Fixture Agent ▾"
    );
    let labels = cx.read(|cx| {
        let shell = shell.read(cx);
        let host = host(cx).unwrap();
        let task = host.store().as_ref().unwrap().get("ready").unwrap();
        let context = crate::session_picker::TaskContext::from_task(task, 0, true);
        let mut model =
            crate::session_picker::PickerModel::new(shell.picker_inputs(Some(context), cx));
        model.open();
        model
            .entries()
            .into_iter()
            .filter_map(|entry| match entry {
                crate::session_picker::PickerEntry::Row(row) => Some(row.label),
                _ => None,
            })
            .collect::<Vec<_>>()
    });
    assert_eq!(labels, ["Fixture Agent", "Pi", "Terminal"]);
}

thread_local! {
    pub(super) static RAIL_PROJECTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static CANONICALIZATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static DIRECTORY_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[gpui::test]
fn tru274_task_rail_reuses_projection_during_slide_and_clock_frames(cx: &mut TestAppContext) {
    let clock = crate::workspace_navigation::SlideClock::new();
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let fixture = Fixture::new();
    let records = (0..6)
        .map(|i| {
            let mut task = task(&format!("placeholder-{i}"), TaskLifecycle::Ready);
            task.workspace.location = WorkspaceLocationIdentity::Local {
                directory: if i < 3 {
                    "/fixture/folder"
                } else {
                    "/fixture/work"
                }
                .into(),
            };
            task
        })
        .collect();
    fixture.write_iced(records);
    let _host = fixture.start(cx);
    let (_root, shell, cx) = crate::h2_tests::fixture_catalog(cx, false);
    shell.update_in(cx, |shell, window, cx| {
        shell.ensure_task_panel(window, cx);
        for state in &mut shell.workspaces {
            state.store.regions.sidebar_mode = crate::SidebarMode::Tasks;
            state.store.regions.sidebar_collapsed = false;
        }
        cx.notify();
    });
    crate::h2_tests::draw(cx);
    assert!(cx.debug_bounds("task-row-placeholder-0").is_some());
    let counts = || {
        (
            RAIL_PROJECTIONS.get(),
            DIRECTORY_CHECKS.get(),
            CANONICALIZATIONS.get(),
        )
    };
    let before = counts();
    for _ in 0..20 {
        crate::h2_tests::draw(cx);
    }
    assert_eq!(counts(), before, "unchanged frames reuse rail facts");
    crate::h2_tests::click(cx, "pstrip-workspace-2");
    assert!(cx.debug_bounds("task-row-placeholder-3").is_some());
    let before = counts();
    let chrome = || {
        (
            crate::typing_redraw_tests::SPINES.get(),
            crate::typing_redraw_tests::STRIPS.get(),
            crate::typing_redraw_tests::BARS.get(),
            crate::typing_redraw_tests::TASK_INPUTS.get(),
        )
    };
    let chrome_before = chrome();
    for _ in 0..20 {
        clock.advance(std::time::Duration::from_millis(10), cx);
        crate::h2_tests::draw(cx);
    }
    assert_eq!(counts(), before, "slide geometry must reuse rail facts");
    assert_eq!(
        chrome(),
        chrome_before,
        "slide frames must not invalidate fixed chrome or rail inputs"
    );
    crate::workspace_navigation::settle_slide(cx, 0);
    shell.update(cx, |shell, cx| {
        shell.owner.update(cx, |owner, _| {
            owner.notifications = Some(crate::notifications::Notifications::new(
                std::time::Instant::now(),
            ))
        });
        let pane = shell.active_chat_pane(cx).unwrap();
        let crate::pane::PaneContent::PreviewChat(chat) = &pane.read(cx).content else {
            panic!("fixture chat")
        };
        chat.clone().update(cx, |chat, cx| {
            chat.notification_attention.event(
                &gitterm_core::chat::types::HarnessEvent::RuntimeRequest {
                    request_id: "placeholder-input".into(),
                    tool_use_id: "placeholder-tool".into(),
                    kind: gitterm_core::chat::types::RuntimeRequestKind::Question {
                        questions: serde_json::json!([]),
                    },
                },
                true,
            );
            cx.notify();
        });
        shell.sync_notification_panes(cx);
    });
    crate::h2_tests::draw(cx);
    let before = counts();
    let mut bright = shell.read_with(cx, |shell, cx| shell.attention_pulse(cx));
    for _ in 0..12 {
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(500));
        crate::h2_tests::draw(cx);
        let next = shell.read_with(cx, |shell, cx| shell.attention_pulse(cx));
        assert_ne!(next, bright, "exercise the real Iced 500ms attention pulse");
        bright = next;
    }
    assert_eq!(
        counts(),
        before,
        "pulse and Iced age ticks do not change rail facts"
    );
}

#[gpui::test]
fn tru274_cached_rail_tracks_tasks_workspace_paths_and_symlinks(cx: &mut TestAppContext) {
    let _app = crate::test_app::Cleanup::new(cx);
    let fixture = Fixture::new();
    let workspace = fixture.worktree("workspace");
    let alias = fixture.dir.path().join("alias");
    std::os::unix::fs::symlink(&workspace, &alias).unwrap();
    let mut first = in_dir(
        task("placeholder-linked", TaskLifecycle::Running),
        &alias.join("."),
    );
    let checkout = fixture.worktree("checkout");
    let checkout_alias = fixture.dir.path().join("checkout-alias");
    std::os::unix::fs::symlink(&checkout, &checkout_alias).unwrap();
    first = with_worktree(first, checkout_alias);
    fixture.write_iced(vec![first.clone()]);
    let host = fixture.start(cx);
    let (_root, shell, cx) = crate::h2_tests::fixture_with(cx, false, |file| {
        file["workspaces"][0]["dir"] = serde_json::json!(workspace);
        file["workspaces"][0]["tabs"][0]["dir"] = serde_json::json!(workspace);
    });
    shell.update_in(cx, |shell, window, cx| {
        shell.ensure_task_panel(window, cx);
        shell.rail_worktrees = Some((
            alias.clone(),
            vec![RailWorktree {
                path: checkout,
                branch: "placeholder-branch".into(),
                current: false,
                detached: false,
                prunable: false,
                available: true,
                counts: [0; 3],
            }],
        ));
        shell.show_task_rail(cx);
    });
    draw(cx);
    assert!(visible("task-row-placeholder-linked", cx));
    shell.read_with(cx, |shell, cx| {
        let input = shell.task_inputs(cx);
        assert_eq!(
            input.worktrees.len(),
            1,
            "aliased rail worktree root matches"
        );
        assert!(in_workspace(&first, &input.location));
        let panel = shell.task_panel.as_ref().unwrap().read(cx);
        let model =
            panel.rail_projection(super::host(cx).unwrap().store().as_ref().unwrap(), &input);
        assert!(
            model.unmanaged.is_empty(),
            "managed symlink must not appear as unmanaged"
        );
        assert_eq!(model.rows[0].lifecycle, TaskLifecycle::Running);
    });
    let baseline = RAIL_PROJECTIONS.get();
    let checked_checkout = fixture.worktree("checked-checkout");
    let added = with_worktree(
        in_dir(
            task("placeholder-added", TaskLifecycle::Ready),
            &workspace.join("."),
        ),
        checked_checkout.clone(),
    );
    host.update(cx, |host, cx| {
        host.host_mut()
            .store_mut()
            .as_mut()
            .unwrap()
            .insert(added)
            .unwrap();
        cx.notify();
    });
    draw(cx);
    assert!(visible("task-row-placeholder-added", cx));
    assert!(RAIL_PROJECTIONS.get() > baseline);
    first.lifecycle = TaskLifecycle::Failed;
    first.attempts[0].state = AttemptState::Failed;
    first.attempts[0].ended_at = Some(first.updated_at.clone());
    first.active_attempt_id = None;
    host.update(cx, |host, cx| {
        host.host_mut()
            .store_mut()
            .as_mut()
            .unwrap()
            .replace(first.clone())
            .unwrap();
        cx.notify();
    });
    draw(cx);
    assert!(
        visible("task-archive-failed", cx),
        "state change reaches cached rail"
    );
    host.update(cx, |host, cx| {
        host.host_mut()
            .store_mut()
            .as_mut()
            .unwrap()
            .archive(&first.task_id, "2026-01-01T00:00:00Z")
            .unwrap();
        cx.notify();
    });
    draw(cx);
    assert!(!visible("task-row-placeholder-linked", cx));
    click("task-filter-archived", cx);
    assert!(visible("task-row-placeholder-linked", cx));
    click("task-filter-all", cx);
    assert!(!visible("task-archive-finished", cx));
    use gitterm_core::remote::protocol::v6::{TaskPresenceRow, TaskPresenceUpdate};
    let owner_presence = |missing| TaskPresenceUpdate {
        replace: false,
        rows: vec![TaskPresenceRow {
            task_id: "placeholder-added".into(),
            missing,
        }],
    };
    std::fs::remove_dir(&checked_checkout).unwrap();
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(5));
    assert!(!visible("task-archive-finished", cx));
    shell.update(cx, |shell, cx| {
        shell.apply_task_presence(owner_presence(true), cx)
    });
    draw(cx);
    assert!(
        visible("task-archive-finished", cx),
        "owner delta marks missing worktree"
    );
    std::fs::create_dir(&checked_checkout).unwrap();
    shell.update(cx, |shell, cx| {
        shell.apply_task_presence(owner_presence(false), cx)
    });
    draw(cx);
    assert!(
        !visible("task-archive-finished", cx),
        "owner delta restores worktree"
    );
    let other = fixture.worktree("other-workspace");
    shell.update(cx, |shell, cx| {
        shell.owner.update(cx, |owner, cx| {
            owner.model.workspaces[0].folder = other;
            cx.notify();
        })
    });
    draw(cx);
    assert!(
        !visible("task-row-placeholder-added", cx),
        "workspace path invalidates membership"
    );
    shell.update(cx, |shell, cx| {
        shell.owner.update(cx, |owner, cx| {
            owner.model.workspaces[0].folder = alias;
            cx.notify();
        })
    });
    draw(cx);
    assert!(
        visible("task-row-placeholder-added", cx),
        "differently spelled directory still matches"
    );
}

#[test]
fn tru274_directory_snapshot_preserves_same_dir_results() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("directory");
    std::fs::create_dir(&directory).unwrap();
    let alias = root.path().join("alias");
    std::os::unix::fs::symlink(&directory, &alias).unwrap();
    let paths = vec![
        directory.clone(),
        alias,
        directory.join("."),
        root.path().join("missing"),
        root.path().join("missing/.."),
        PathBuf::from("."),
        std::env::current_dir().unwrap(),
    ];
    let snapshot = DirectorySnapshot::resolve(None, paths.clone(), &HashMap::new());
    for a in &paths {
        for b in &paths {
            assert_eq!(snapshot.same_dir(a, b), same_dir(a, b), "{a:?} vs {b:?}");
        }
    }
}

#[test]
fn render_archive_chips_fixture() {
    use gpui::{HeadlessAppContext, size};
    use gpui_apple::{AppleTextSystem, metal_renderer::MetalHeadlessRenderer};

    let Some(output) = std::env::var_os("GITTERM_ARCHIVE_PICTURES") else {
        return;
    };
    let output = PathBuf::from(output);
    let stage = std::env::var("GITTERM_ARCHIVE_PICTURE_STAGE").unwrap();
    let fixture = Fixture::new();
    let checkout = fixture.worktree("checkout");
    fixture.write_iced(vec![
        with_worktree(task("failed", TaskLifecycle::Failed), checkout.clone()),
        with_worktree(
            task("finished", TaskLifecycle::Completed),
            checkout.join("missing"),
        ),
        with_worktree(
            task("blocked", TaskLifecycle::WaitingForInput),
            checkout.clone(),
        ),
        with_worktree(
            task("interrupted", TaskLifecycle::Interrupted),
            checkout.clone(),
        ),
        with_worktree(task("stopped", TaskLifecycle::Stopped), checkout),
    ]);

    struct RailFixture {
        panel: Entity<TaskPanel>,
        inputs: Inputs,
    }

    impl gpui::Render for RailFixture {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .bg(rgb(Palette::current(cx).mantle))
                .child(rail_view(&self.panel, Rc::new(self.inputs.clone()), cx))
        }
    }

    let mut cx =
        HeadlessAppContext::with_platform(Arc::new(AppleTextSystem::new()), Arc::new(()), || {
            Ok(Some(Box::new(MetalHeadlessRenderer::new()?)))
        });
    cx.update(|cx| {
        gpui_component::init(cx);
        let (sender, receiver) = command_channel();
        let owner = TaskHostOwner::start(
            HostConfig {
                roots: fixture.roots.clone(),
                iced_config: fixture.iced.clone(),
                ingress: Ingress::Channel(sender, receiver),
            },
            cx,
        )
        .unwrap();
        cx.set_global(GpuiTaskHost(owner));
    });
    for (theme, dark) in [("light", false), ("dark", true)] {
        cx.update(|cx| crate::theme::apply(dark, None, cx));
        for width in [150, 161, 360] {
            let window = cx
                .open_window(size(px(width as f32), px(450.)), |window, cx| {
                    let panel = cx.new(|_| TaskPanel::default());
                    let inputs = Inputs {
                        compact: width <= 160,
                        presence: Rc::new(RefCell::new(HashSet::from(["finished".into()]))),
                        ..inputs(&[])
                    };
                    let rail = cx.new(|_| RailFixture { panel, inputs });
                    cx.new(|cx| gpui_component::Root::new(rail, window, cx))
                })
                .unwrap();
            cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
            cx.capture_screenshot(window.into())
                .unwrap()
                .save(output.join(format!("{stage}-{theme}-{width}.png")))
                .unwrap();
            cx.update_window(window.into(), |_, window, _| window.remove_window())
                .unwrap();
        }
    }
}

#[gpui::test]
fn archive_stopped_chip_hides_when_no_tasks_are_eligible(cx: &mut TestAppContext) {
    let _app = crate::test_app::Cleanup::new(cx);
    let fixture = Fixture::new();
    fixture.write_iced(vec![
        task("blocked", TaskLifecycle::WaitingForInput),
        task("interrupted", TaskLifecycle::Interrupted),
        task("stopped", TaskLifecycle::Stopped),
        task("queued", TaskLifecycle::Queued),
    ]);
    let _host = fixture.start(cx);
    let (panel, shared, cx, _) = surfaces(cx, inputs(&["blocked"]));
    assert!(visible("task-archive-stopped", cx));
    assert_eq!(
        panel.read_with(cx, |panel, _| {
            panel.cached_stopped_count(&shared.borrow(), &[])
        }),
        Some(2)
    );

    *shared.borrow_mut() = inputs(&["blocked", "interrupted", "stopped"]);
    assert!(!visible("task-archive-stopped", cx));
}
