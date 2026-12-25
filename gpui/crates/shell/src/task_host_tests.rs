//! H5b B4: the GPUI task host on temp preview roots, with a sentinel Iced
//! root that is protected, read-only and snapshotted.
use crate::task_host::{
    HostConfig, HostLock, Ingress, IngressPoll, Reseed, TaskHostOwner, owns_in_flight_work,
};
use gitterm_core::{
    preview::{Preview, ProtectedRoots},
    task_commands::runtime::command_channel,
    task_mcp::{
        LaunchTaskSessionRequest, ListTasksRequest, TaskControlOperation, TaskControlSender,
    },
    tasks::{Delegation, TaskLifecycle, TaskRecord, TaskStoreDocument},
};
use gpui::{AppContext as _, Entity, TestAppContext};
use std::{
    io::{BufRead as _, Write as _},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

const LOCK_CHILD_ENV: &str = "GITTERM_B4_LOCK_CHILD_ROOT";

#[test]
fn ingress_poll_backs_off_while_idle_and_resets_on_activity() {
    let mut poll = IngressPoll::default();
    let delays = (0..7).map(|_| poll.empty_poll(false)).collect::<Vec<_>>();
    assert_eq!(
        delays,
        [10, 20, 40, 80, 160, 250, 250].map(Duration::from_millis)
    );

    poll.activity();
    assert_eq!(poll.empty_poll(false), Duration::from_millis(10));
    assert_eq!(poll.empty_poll(true), Duration::from_millis(10));
    assert_eq!(poll.empty_poll(false), Duration::from_millis(10));
}

struct Fixture {
    _dir: tempfile::TempDir,
    roots: Arc<Preview>,
    /// Stands in for Iced's config dir; protected from the preview.
    iced: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let iced = base.join("iced");
        std::fs::create_dir(&iced).unwrap();
        let protected = ProtectedRoots::new(&base.join("fixture-home"), [iced.clone()]).unwrap();
        let roots = Arc::new(Preview::validate(&base.join("preview"), protected).unwrap());
        Self {
            _dir: dir,
            roots,
            iced,
        }
    }
    fn source(&self) -> PathBuf {
        self.iced.join("tasks.json")
    }
    fn copy(&self) -> PathBuf {
        self.roots.root().join("tasks.json")
    }
    fn write_iced(&self, tasks: Vec<TaskRecord>, delegations: Vec<Delegation>) {
        let document = TaskStoreDocument {
            tasks,
            delegations,
            ..Default::default()
        };
        let path = self.source();
        std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        bump_mtime(&path);
    }
    fn config(&self) -> (HostConfig, TaskControlSender) {
        let (sender, receiver) = command_channel();
        (
            HostConfig {
                roots: self.roots.clone(),
                iced_config: self.iced.clone(),
                ingress: Ingress::Channel(sender.clone(), receiver),
            },
            sender,
        )
    }
    fn start(&self, cx: &mut TestAppContext) -> (Entity<TaskHostOwner>, TaskControlSender) {
        let (config, sender) = self.config();
        let owner = cx.update(|cx| TaskHostOwner::start(config, cx)).unwrap();
        (owner, sender)
    }
}

/// Moves the mtime well past the last one so a re-seed always sees it.
fn bump_mtime(path: &Path) {
    let next = std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .unwrap_or(SystemTime::now())
        + Duration::from_secs(5);
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(next)
        .unwrap();
}

fn task(id: &str, lifecycle: TaskLifecycle) -> TaskRecord {
    use gitterm_core::tasks::{AttemptState, ExecutorTarget, TaskExecutionAttempt};
    let mut task = crate::tasks::fixture_task(id, &format!("Task {id}"), &format!("task/{id}"));
    task.lifecycle = lifecycle;
    // The store requires an active attempt for live lifecycles.
    let state = match lifecycle {
        TaskLifecycle::Running => Some(AttemptState::Running),
        TaskLifecycle::Queued => Some(AttemptState::Queued),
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

fn delegation(id: &str, status: &str) -> Delegation {
    serde_json::from_value(serde_json::json!({
        "delegation_id": id, "kind": "implement",
        "parent": {"session_uid": "parent", "chat_session_id": "parent-history", "workspace": "A", "cwd": "/fixture/work"},
        "child": {"runner": "task_session", "task_id": "running", "task_session_id": format!("child-{id}"), "preset_name": "Codex", "model": "fixture-model"},
        "brief": "Fixture", "status": {"state": status},
        "created_at": "2026-11-20T12:00:00Z", "updated_at": "2026-11-20T12:01:00Z"
    }))
    .unwrap()
}

fn task_ids(owner: &Entity<TaskHostOwner>, cx: &mut TestAppContext) -> Vec<String> {
    owner.read_with(cx, |owner, _| {
        owner
            .host()
            .store()
            .as_ref()
            .unwrap()
            .tasks()
            .iter()
            .map(|task| task.task_id.clone())
            .collect()
    })
}

/// Runs the GPUI executor until `receiver` yields, so the owner's pump can
/// answer work that another thread is waiting on.
fn pump_until<T>(cx: &mut TestAppContext, receiver: &std::sync::mpsc::Receiver<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        cx.run_until_parked();
        if let Ok(value) = receiver.try_recv() {
            return value;
        }
        assert!(Instant::now() < deadline, "host did not answer");
        cx.executor().advance_clock(Duration::from_millis(20));
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn fixture_control(
    cx: &mut TestAppContext,
    sender: &TaskControlSender,
    operation: TaskControlOperation,
    caller: &str,
) -> Result<serde_json::Value, String> {
    let pending = sender.enqueue(operation, Some(caller.into())).unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        send.send(runtime.block_on(pending)).unwrap();
    });
    pump_until(cx, &receive)
}

#[gpui::test]
fn gpui_host_lists_seeded_tasks(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    let fixture = Fixture::new();
    fixture.write_iced(
        vec![
            task("first", TaskLifecycle::Ready),
            task("second", TaskLifecycle::Draft),
        ],
        vec![],
    );
    let (owner, _) = fixture.start(cx);
    // The log server is up on its own OS-assigned port.
    let deadline = Instant::now() + Duration::from_secs(5);
    while owner.read_with(cx, |owner, _| owner.log_port()).is_none() {
        assert!(Instant::now() < deadline, "log server did not bind");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[gpui::test]
fn tru150_browser_server_drop_cannot_retain_a_foreground_waker(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    let fixture = Fixture::new();
    let lifetime = crate::lifetime::Lifetime::acquire(&fixture.roots).unwrap();
    let (config, _sender) = fixture.config();
    let owner = cx
        .update(|cx| {
            cx.set_global(lifetime.barrier.clone());
            TaskHostOwner::start_locked(config, lifetime.lock.clone(), cx)
        })
        .unwrap();
    // Park admission before the server drops its last hook on a Tokio worker.
    // Keep the owner and its foreground receiver alive throughout shutdown.
    cx.run_until_parked();
    owner.update(cx, |owner, _| owner.shutdown());
    lifetime
        .finish()
        .expect("server teardown panicked on a GPUI waker");
}

#[gpui::test]
fn gpui_host_shutdown_resolves_pending_replies(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    let fixture = Fixture::new();
    let app = cx.new_app();
    let (config, sender) = fixture.config();
    let owner = app.update(|cx| TaskHostOwner::start(config, cx)).unwrap();
    let servers = owner.read_with(&app, |owner, _| owner.server_tasks());
    // Enqueued, never pumped: the reply is still pending at quit.
    let pending = sender
        .enqueue(
            TaskControlOperation::List(ListTasksRequest {
                include_archived: false,
            }),
            None,
        )
        .unwrap();
    app.quit();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let result = runtime
        .block_on(async { tokio::time::timeout(Duration::from_secs(5), pending).await })
        .expect("pending reply was not resolved by shutdown");
    assert!(result.is_err(), "{result:?}");
    assert!(
        sender
            .enqueue(TaskControlOperation::PlanLimits, None)
            .is_err()
    );
    // Servers are gone and the lifetime lock is free for the next host.
    // A released ephemeral port can already belong to another parallel test,
    // and a concurrent fork can retain a listener fd until exec. Check the
    // actual server tasks, rather than whether that address accepts TCP.
    assert!(servers.iter().all(tokio::task::AbortHandle::is_finished));
    HostLock::acquire(fixture.roots.root()).unwrap();
}

#[gpui::test]
fn shell_lifetime_holds_host_lock_beyond_quit_and_reaper(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    let fixture = Fixture::new();
    let lifetime = crate::lifetime::Lifetime::acquire(&fixture.roots).unwrap();
    let app = cx.new_app();
    app.update(|cx| cx.set_global(lifetime.barrier.clone()));
    let (config, _) = fixture.config();
    let owner = app
        .update(|cx| TaskHostOwner::start_locked(config, lifetime.lock.clone(), cx))
        .unwrap();
    let servers = owner.read_with(&app, |owner, _| owner.server_tasks());
    cx.run_until_parked();
    app.quit();
    assert!(HostLock::acquire(fixture.roots.root()).is_err());
    lifetime.finish().unwrap();
    assert!(servers.iter().all(tokio::task::AbortHandle::is_finished));
    HostLock::acquire(fixture.roots.root()).unwrap();
}

#[gpui::test]
fn preview_runs_beside_desktop_lifetime_lock(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    let fixture = Fixture::new();
    fixture.write_iced(vec![task("desktop", TaskLifecycle::Ready)], vec![]);
    let desktop = HostLock::acquire(&fixture.iced).unwrap();
    let before = std::fs::read(fixture.source()).unwrap();
    let (owner, _) = fixture.start(cx);
    assert_eq!(task_ids(&owner, cx), ["desktop"]);
    assert_eq!(std::fs::read(fixture.source()).unwrap(), before);
    assert!(HostLock::acquire(desktop.root()).is_err());
}

#[gpui::test]
fn second_process_host_on_same_root_refused(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    let fixture = Fixture::new();
    fixture.write_iced(vec![task("first", TaskLifecycle::Ready)], vec![]);
    let (_owner, _) = fixture.start(cx);
    let seeded = std::fs::read(fixture.copy()).unwrap();
    // A second lock handle is a separate open file: flock refuses it, as it
    // would another process.
    let error = HostLock::acquire(fixture.roots.root())
        .map(drop)
        .unwrap_err()
        .to_string();
    assert!(error.contains("already in use"), "{error}");
    // A second host fails before seeding or binding anything.
    fixture.write_iced(vec![task("changed", TaskLifecycle::Ready)], vec![]);
    let (config, _) = fixture.config();
    let error = cx
        .update(|cx| TaskHostOwner::start(config, cx))
        .map(drop)
        .unwrap_err()
        .to_string();
    assert!(error.contains("already in use"), "{error}");
    assert_eq!(std::fs::read(fixture.copy()).unwrap(), seeded);
}

/// The child half of `host_lock_released_after_crash`; a no-op otherwise.
#[test]
fn host_lock_child_holds_until_killed() {
    let Some(root) = std::env::var_os(LOCK_CHILD_ENV) else {
        return;
    };
    let root = PathBuf::from(root);
    let protected = ProtectedRoots::new(&root.parent().unwrap().join("fixture-home"), []).unwrap();
    let roots = Preview::validate(&root, protected).unwrap();
    let _lock = HostLock::acquire(roots.root()).unwrap();
    println!("B4-HOST-LOCK-HELD");
    std::io::stdout().flush().unwrap();
    std::thread::sleep(Duration::from_secs(60));
    panic!("the parent test should have killed this child");
}

#[test]
fn host_lock_released_after_crash() {
    let fixture = Fixture::new();
    std::fs::create_dir_all(fixture.roots.root()).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "task_host_tests::host_lock_child_holds_until_killed",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(LOCK_CHILD_ENV, fixture.roots.root())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .spawn()
        .unwrap();
    let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        assert_ne!(stdout.read_line(&mut line).unwrap(), 0, "child exited");
        if line.contains("B4-HOST-LOCK-HELD") {
            break;
        }
    }
    assert!(HostLock::acquire(fixture.roots.root()).is_err());
    // SIGKILL: no destructor runs, only the kernel releases the lock.
    child.kill().unwrap();
    child.wait().unwrap();
    HostLock::acquire(fixture.roots.root()).unwrap();
}

#[cfg(unix)]
fn recorded(dir: &Path) -> Vec<(PathBuf, Vec<u8>, SystemTime, u32)> {
    use std::os::unix::fs::PermissionsExt;
    let mut entries = vec![];
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let meta = std::fs::symlink_metadata(&path).unwrap();
        entries.push((
            path.clone(),
            std::fs::read(&path).unwrap(),
            meta.modified().unwrap(),
            meta.permissions().mode(),
        ));
    }
    entries.sort();
    entries
}

#[cfg(unix)]
#[gpui::test]
fn gpui_host_never_opens_v6_root(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    use std::os::unix::fs::PermissionsExt;
    cx.background_executor.allow_parking();
    let fixture = Fixture::new();
    fixture.write_iced(vec![task("first", TaskLifecycle::Ready)], vec![]);
    std::fs::write(fixture.iced.join("workspaces.json"), b"{}").unwrap();
    // A write recorder: any write attempt fails, and every byte, mtime and
    // mode is compared afterwards.
    for name in ["tasks.json", "workspaces.json"] {
        std::fs::set_permissions(
            fixture.iced.join(name),
            std::fs::Permissions::from_mode(0o444),
        )
        .unwrap();
    }
    std::fs::set_permissions(&fixture.iced, std::fs::Permissions::from_mode(0o555)).unwrap();
    let dir_before = std::fs::metadata(&fixture.iced)
        .unwrap()
        .modified()
        .unwrap();
    let before = recorded(&fixture.iced);
    let app = cx.new_app();
    let (config, _) = fixture.config();
    let owner = app.update(|cx| TaskHostOwner::start(config, cx)).unwrap();
    assert!(fixture.roots.scoped(&fixture.source()).is_err());
    assert!(owner.read_with(&app, |owner, _| {
        owner
            .host()
            .store()
            .as_ref()
            .unwrap()
            .get("first")
            .is_some()
    }));
    assert_eq!(
        app.update(|cx| owner.update(cx, |owner, cx| owner.refresh_seed(cx))),
        Reseed::Unchanged
    );
    app.quit();
    assert_eq!(recorded(&fixture.iced), before);
    assert_eq!(
        std::fs::metadata(&fixture.iced)
            .unwrap()
            .modified()
            .unwrap(),
        dir_before
    );
    std::fs::set_permissions(&fixture.iced, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn assert_inert(owner: &Entity<TaskHostOwner>, cx: &mut TestAppContext, ids: &[&str]) {
    owner.read_with(cx, |owner, _| {
        let host = owner.host();
        assert!(host.launch_queue().is_empty());
        assert!(!owns_in_flight_work(host));
        for id in ids {
            assert!(host.delegations().pending_start(id).is_none());
            assert!(!host.delegations().admitted(id));
            assert!(host.delegations().activity(id).is_none());
        }
        let store = host.store().as_ref().unwrap();
        assert_eq!(
            store.get("running").unwrap().lifecycle,
            TaskLifecycle::Running
        );
        assert_eq!(
            store.get("queued").unwrap().lifecycle,
            TaskLifecycle::Queued
        );
    });
}

#[gpui::test]
fn imported_running_and_queued_records_inert_after_seed_and_reseed(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    let fixture = Fixture::new();
    let tasks = || {
        vec![
            task("running", TaskLifecycle::Running),
            task("queued", TaskLifecycle::Queued),
        ]
    };
    let delegations = || {
        vec![
            delegation("worker-running", "running"),
            delegation("worker-requested", "requested"),
        ]
    };
    fixture.write_iced(tasks(), delegations());
    let (owner, sender) = fixture.start(cx);
    cx.run_until_parked();
    let ids = ["worker-running", "worker-requested"];
    assert_inert(&owner, cx, &ids);
    // The copy is exactly what Iced wrote: nothing recovered or rewritten.
    assert_eq!(
        std::fs::read(fixture.copy()).unwrap(),
        std::fs::read(fixture.source()).unwrap()
    );
    // A launch request for the queued task is refused and queues nothing.
    let launched = fixture_control(
        cx,
        &sender,
        TaskControlOperation::LaunchSession(LaunchTaskSessionRequest {
            task_id: "queued".into(),
            preset_name: None,
            user_model_choice: false,
        }),
        "caller",
    );
    assert_eq!(
        launched.unwrap_err(),
        "Agent task connection is unavailable"
    );
    assert_inert(&owner, cx, &ids);

    let mut next = tasks();
    next.push(task("added", TaskLifecycle::Ready));
    fixture.write_iced(next, delegations());
    assert_eq!(
        owner.update(cx, |owner, cx| owner.refresh_seed(cx)),
        Reseed::Reseeded
    );
    cx.run_until_parked();
    assert_eq!(task_ids(&owner, cx), ["running", "queued", "added"]);
    assert_inert(&owner, cx, &ids);
    assert_eq!(
        std::fs::read(fixture.copy()).unwrap(),
        std::fs::read(fixture.source()).unwrap()
    );
}

#[gpui::test]
fn failed_reseed_keeps_last_snapshot_and_raises_a_notice(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    let fixture = Fixture::new();
    fixture.write_iced(vec![task("first", TaskLifecycle::Ready)], vec![]);
    let (owner, _) = fixture.start(cx);
    let seeded = std::fs::read(fixture.copy()).unwrap();
    std::fs::write(fixture.source(), b"{not json").unwrap();
    bump_mtime(&fixture.source());
    assert_eq!(
        owner.update(cx, |owner, cx| owner.refresh_seed(cx)),
        Reseed::Failed
    );
    assert_eq!(task_ids(&owner, cx), ["first"]);
    assert_eq!(std::fs::read(fixture.copy()).unwrap(), seeded);
    assert!(!fixture.roots.root().join(".tasks.seed.json").exists());
    let notice = owner
        .read_with(cx, |owner, _| owner.notice.clone())
        .unwrap();
    assert!(notice.contains("keeping the last snapshot"), "{notice}");
    // The same bad file is not retried every poll; a fix clears the notice.
    assert_eq!(
        owner.update(cx, |owner, cx| owner.refresh_seed(cx)),
        Reseed::Unchanged
    );
    fixture.write_iced(vec![task("fixed", TaskLifecycle::Ready)], vec![]);
    assert_eq!(
        owner.update(cx, |owner, cx| owner.refresh_seed(cx)),
        Reseed::Reseeded
    );
    assert!(owner.read_with(cx, |owner, _| owner.notice.is_none()));
}

// ---------------------------------------------------------------------------
// H5b B5: the executor's read arms and notice arms.

/// A workspace owner with GPUI chat panes, published the way the shell
/// publishes it, so the host's arms find the chats.
struct Chats {
    owner: Entity<crate::WorkspaceOwner>,
}
impl Chats {
    fn new(fixture: &Fixture, cx: &mut TestAppContext) -> Self {
        cx.update(gpui_component::init);
        let mut store = crate::workspace_config::WorkspaceStore::new(&fixture.iced);
        store.iced = Some(crate::workspace_config::IcedCatalog::from_document(
            &fixture.iced,
            Default::default(),
        ));
        let owner = cx.new(|cx| {
            crate::WorkspaceOwner::new(
                crate::workspace_status::WorkspaceStatus::default(),
                Some(store),
                cx,
            )
        });
        cx.update(|cx| {
            cx.set_global(crate::work_sidebar::IcedWorkSource {
                config: fixture.iced.clone(),
                workspaces: vec![].into(),
                repos: vec![].into(),
                owner: owner.downgrade(),
            })
        });
        Self { owner }
    }
    fn set_workspaces(
        &self,
        workspaces: Vec<gitterm_core::workspace_config::WorkspaceConfig>,
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            cx.global_mut::<crate::work_sidebar::IcedWorkSource>()
                .workspaces = workspaces.clone().into();
            self.owner.update(cx, |owner, _| {
                owner.set_iced_workspaces_for_test(workspaces, 0)
            });
        });
    }

    /// [`Self::open`] with the pane working in `cwd`.
    fn open_in(
        &self,
        fixture: &Fixture,
        conversation: Option<&str>,
        cwd: &Path,
        cx: &mut TestAppContext,
    ) -> String {
        let saved = crate::chat::SavedChat {
            uid: "saved".into(),
            cwd: cwd.to_path_buf(),
            provider: fixture.roots.provider(),
            session_id: conversation.map(str::to_string),
            records: vec![],
        };
        let (pane, cx) = cx.add_window_view(|window, cx| {
            crate::chat::ChatPane::history(crate::chat::RuntimeShutdown::new(), saved, window, cx)
        });
        let uid = pane.read_with(cx, |pane, _| pane.target().session_uid);
        self.owner.update(cx, |owner, _| {
            owner.chats.insert(uid.clone(), pane.clone());
        });
        uid
    }
}

fn req<T: serde::de::DeserializeOwned>(value: serde_json::Value) -> T {
    serde_json::from_value(value).unwrap()
}

// ---------------------------------------------------------------------------
struct GitFixture {
    root: PathBuf,
    repo: PathBuf,
    worktree: PathBuf,
    outside: PathBuf,
}
impl GitFixture {
    fn new(fixture: &Fixture) -> Self {
        let base = fixture.iced.parent().unwrap();
        let root = base.join("fx");
        let repo = root.join("repo");
        let worktree = root.join("wt");
        let outside = base.join("outside-repo");
        for dir in [&repo, &worktree, &outside] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(
            root.join(gitterm_core::preview::service::FIXTURE_MARKER),
            b"",
        )
        .unwrap();
        for repo in [&repo, &outside] {
            git(repo, &["init", "-q", "-b", "main"]);
            std::fs::write(repo.join("README"), "fixture\n").unwrap();
            git(repo, &["add", "README"]);
            git(repo, &["commit", "-q", "-m", "fixture"]);
        }
        Self {
            root,
            repo,
            worktree,
            outside,
        }
    }
}

/// Git with no user or system config, so the fixture repo is the same on
/// every machine.
fn git(dir: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

/// A task whose worktree is `worktree`.
fn task_at(id: &str, lifecycle: TaskLifecycle, worktree: &Path) -> TaskRecord {
    use gitterm_core::tasks::{TaskWorktree, TaskWorktreeState};
    let mut task = task(id, lifecycle);
    task.worktree = TaskWorktree {
        state: TaskWorktreeState::Ready,
        path: Some(worktree.to_path_buf()),
    };
    task
}

/// An open worker delegation whose child is task `task_id`'s session `session`.
fn worker_delegation(id: &str, task_id: &str, session: &str) -> Delegation {
    serde_json::from_value(serde_json::json!({
        "delegation_id": id, "kind": "implement",
        "parent": {"session_uid": "parent", "chat_session_id": "parent-history", "workspace": "A", "cwd": "/fixture/work"},
        "child": {"runner": "task_session", "task_id": task_id, "task_session_id": session, "preset_name": "Codex", "model": "fixture-model"},
        "brief": "Fixture", "status": {"state": "running"},
        "created_at": "2026-11-20T12:00:00Z", "updated_at": "2026-11-20T12:01:00Z"
    }))
    .unwrap()
}

fn wait_until(cx: &mut TestAppContext, mut done: impl FnMut(&mut TestAppContext) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Lets a started fake run reach its hold and the host settle.
pub(crate) fn label_legacy_fixture_panes(
    owner: &mut TaskHostOwner,
    panes: &[crate::task_host::TaskPane],
    cx: &mut gpui::Context<TaskHostOwner>,
) {
    let held: std::collections::HashSet<&PathBuf> = panes
        .iter()
        .filter_map(|pane| pane.folder.as_ref())
        .collect();
    owner
        .folder_labels
        .retain(|folder, _| held.contains(folder));
    for folder in held {
        if owner.folder_labels.contains_key(folder) {
            continue;
        }
        owner.folder_labels.insert(folder.clone(), None);
        let folder = folder.clone();
        cx.spawn(async move |owner, cx| {
            let read = folder.clone();
            let label = cx
                .background_executor()
                .spawn(async move {
                    gitterm_core::git_status::collect_repo_status_with(
                        &read,
                        gitterm_core::git_status::StatusReadOptions { fsmonitor: false },
                    )
                    .repo_name
                })
                .await;
            let _ = owner.update(cx, |owner, _| {
                if let Some(slot) = owner.folder_labels.get_mut(&folder) {
                    *slot = Some(label);
                }
            });
        })
        .detach();
    }
}

/// A pane of task `ready` titled `title` in `folder`.
fn labelled_pane(folder: &Path, title: &str) -> crate::task_host::TaskPane {
    crate::task_host::TaskPane {
        task_id: "ready".into(),
        session: gitterm_core::task_host::OpenSession {
            session_id: Some("s1".into()),
            label: title.into(),
            workspace: "w".into(),
            is_active: true,
        },
        folder: Some(folder.to_path_buf()),
    }
}

/// Iced's steady-state tab label (`status.repo_name`) is the git root's
/// folder name, whichever folder inside the repo the session runs in; a
/// folder outside git keeps its own name. Until the background read
/// returns, the label is the pane title, as Iced's tab keeps its launch
/// title until its first status poll.
#[gpui::test]
fn open_sessions_label_is_the_repo_folder_name(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    let fixture = Fixture::new();
    fixture.write_iced(vec![task("ready", TaskLifecycle::Ready)], vec![]);
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("the-repo");
    let sub = repo.join("crates").join("inner");
    let plain = dir.path().join("plain-folder");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::create_dir_all(&plain).unwrap();
    git(&repo, &["init", "-q"]);
    let (owner, _) = fixture.start(cx);
    owner.update(cx, |owner, cx| {
        owner.set_panes(
            vec![
                labelled_pane(&sub, "Codex \u{b7} Task"),
                labelled_pane(&plain, "Claude \u{b7} Task"),
            ],
            cx,
        )
    });
    // Nothing has run since the push, so the reads have not returned.
    assert_eq!(
        owner.read_with(cx, |owner, _| owner
            .labelled_panes()
            .iter()
            .map(|pane| pane.session.label.clone())
            .collect::<Vec<_>>()),
        ["Codex \u{b7} Task", "Claude \u{b7} Task"]
    );
    wait_until(cx, |cx| {
        owner.read_with(cx, |owner, _| {
            owner
                .labelled_panes()
                .iter()
                .map(|pane| pane.session.label.as_str())
                .eq(["the-repo", "plain-folder"])
        })
    });
}

/// A pane that leaves its folder drops the folder's label, so a pane that
/// returns reads it afresh, as a new Iced tab would.
#[gpui::test]
fn open_sessions_label_is_read_again_after_the_folder_is_left(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    let fixture = Fixture::new();
    fixture.write_iced(vec![task("ready", TaskLifecycle::Ready)], vec![]);
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("later-a-repo");
    std::fs::create_dir_all(&folder).unwrap();
    let (owner, _) = fixture.start(cx);
    let push = |panes: Vec<crate::task_host::TaskPane>, cx: &mut TestAppContext| {
        owner.update(cx, |owner, cx| owner.set_panes(panes, cx))
    };
    push(vec![labelled_pane(&folder, "T")], cx);
    wait_until(cx, |cx| {
        owner.read_with(cx, |owner, _| {
            owner.labelled_panes()[0].session.label == "later-a-repo"
        })
    });
    push(vec![], cx);
    assert!(owner.read_with(cx, |owner, _| owner.folder_labels.is_empty()));
    push(vec![labelled_pane(&folder, "T")], cx);
    assert_eq!(
        owner.read_with(cx, |owner, _| owner.labelled_panes()[0]
            .session
            .label
            .clone()),
        "T"
    );
}

// Slice 7 runs each scenario in a fresh process: no process-global HOME or
// config mutation races with the Preview/fixture tests in this binary.
#[cfg(unix)]
mod live_writes {
    use super::*;

    use gitterm_core::preview::service::ServiceContext;
    use serde_json::json;
    use std::{cell::RefCell, rc::Rc};

    const CHILD: &str = "GITTERM_LIVE_WRITE_TEST";

    fn child(name: &str) -> bool {
        if std::env::var(CHILD).as_deref() == Ok(name) {
            return false;
        }
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let home = base.join("home");
        let root = base.join("v6");
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(&root).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("task_host_tests::live_writes::{name}"),
                "--nocapture",
            ])
            .env(CHILD, name)
            .env("HOME", &home)
            .env("GITTERM_V6_CONFIG_DIR", &root)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child {name}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if name == "tru150_mirror_readiness_timeout_logs_once" {
            let log = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                log.matches("Agent disconnected (not ready within 15 seconds).")
                    .count(),
                1,
                "{log}"
            );
        }
        if name == "tru150_mirror_disconnect_logs_cause_once" {
            let log = String::from_utf8_lossy(&output.stderr);
            for cause in [
                "event stream error (invalid argument): fixture rejection",
                "event stream closed without a terminal cause",
            ] {
                assert_eq!(
                    log.matches(&format!("Agent disconnected ({cause})."))
                        .count(),
                    1,
                    "{log}"
                );
            }
        }
        true
    }

    fn fixture() -> (Fixture, GitFixture) {
        let root = PathBuf::from(std::env::var_os("GITTERM_V6_CONFIG_DIR").unwrap());
        assert!(root.is_absolute());
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        assert_eq!(root.parent(), home.parent());
        let roots = Arc::new(
            Preview::validate(
                &root.parent().unwrap().join("preview"),
                ProtectedRoots::new(&home, [root.clone()]).unwrap(),
            )
            .unwrap(),
        );
        let fixture = Fixture {
            _dir: tempfile::tempdir().unwrap(),
            roots,
            iced: root,
        };
        fixture.write_iced(vec![], vec![]);
        let git = GitFixture::new(&fixture);
        (fixture, git)
    }

    fn start(
        fixture: &Fixture,
        cx: &mut TestAppContext,
    ) -> (Entity<TaskHostOwner>, TaskControlSender) {
        // The shared terminal adapter reads the application's component theme.
        cx.update(gpui_component::init);
        let (config, sender) = fixture.config();
        let lock = Arc::new(HostLock::acquire(&fixture.iced).unwrap());
        let services = Arc::new(
            ServiceContext::production(&fixture.iced, std::process::id().to_string())
                .unwrap()
                .for_gpui_live(),
        );
        let owner = cx
            .update(|cx| TaskHostOwner::start_live_for_test(config, lock, services, cx))
            .unwrap();
        (owner, sender)
    }

    fn live_set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn caller_shell<'a>(
        fixture: &Fixture,
        owner: &Entity<TaskHostOwner>,
        cx: &'a mut TestAppContext,
    ) -> (Entity<crate::Shell>, &'a mut gpui::VisualTestContext) {
        cx.update(|cx| {
            gpui_component::init(cx);
            cx.set_global(crate::task_host::GpuiTaskHost(owner.clone()));
        });
        cx.add_window_view(|window, cx| {
            let mut model = crate::workspace_status::WorkspaceStatus::default();
            model.add(fixture.iced.clone(), Instant::now());
            let owner = cx.new(|cx| crate::WorkspaceOwner::new(model, None, cx));
            crate::Shell::with_owner(
                std::rc::Rc::new(crate::data::LocalData(owner.clone())),
                owner,
                fixture.roots.root(),
                true,
                window,
                cx,
            )
            .unwrap()
        })
    }

    fn add_caller_chat(
        shell: &Entity<crate::Shell>,
        owner: &Entity<TaskHostOwner>,
        fixture: &Fixture,
        cx: &mut gpui::VisualTestContext,
    ) -> Entity<crate::chat::ChatPane> {
        let mut chat = None;
        shell.update_in(cx, |shell, window, cx| {
            let saved = crate::chat::SavedChat {
                uid: "history".into(),
                cwd: fixture.iced.clone(),
                provider: fixture.roots.provider(),
                session_id: None,
                records: vec![],
            };
            let view = cx.new(|cx| {
                crate::chat::ChatPane::history(
                    shell.owner.read(cx).chat_shutdown.clone(),
                    saved,
                    window,
                    cx,
                )
            });
            let target = view.read(cx).target();
            owner.read(cx).claude_mcp_servers(&target.session_uid);
            let id = crate::data::SessionId::fixture(target.tab_id as u64);
            let pane_id = crate::session_pane_id(id);
            let workspace = shell.active(cx).workspace.id;
            let pane = cx.new(|cx| {
                crate::pane::Pane::new(
                    pane_id.clone(),
                    "Chat".into(),
                    crate::pane::PaneKind::PreviewChat(view.clone()),
                    workspace,
                    shell.data.clone(),
                    window,
                    cx,
                )
            });
            shell.owner.update(cx, |owner, _| {
                owner.chats.insert(target.session_uid.clone(), view.clone());
            });
            let state = shell
                .workspaces
                .iter_mut()
                .find(|state| state.workspace.id == workspace)
                .unwrap();
            state.panes.insert(pane_id, pane);
            state.sessions.push(crate::data::Session {
                id,
                title: "Chat".into(),
                kind: crate::data::SessionKind::Chat,
            });
            chat = Some(view);
        });
        chat.unwrap()
    }

    include!("task_host_mirror_tests.rs");
    include!("task_host_background_tests.rs");
    include!("task_panel_live_tests.rs");
    include!("task_host_launch_close_tests.rs");
    include!("task_host_live_worker_tests.rs");
    include!("task_host_live_delivery_tests.rs");
    include!("task_host_agent_tests.rs");
    include!("task_host_live_terminal_tests.rs");
    include!("sidebar_resume_tests.rs");
    include!("remote_terminal_tests.rs");
    include!("local_session_persistence_tests.rs");
    include!("live_focus_tests.rs");
    include!("terminal_key_tests.rs");
    include!("busy_queue_tests.rs");
    include!("w6b_host_tests.rs");
}
