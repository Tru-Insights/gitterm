//! Runtime half of the Stage 4 guard. The subprocess uses GPUI's test
//! platform, the production Live composition and RPCs, and a disposable agent.
use super::*;
use gitterm_core::{
    remote::{protocol::v6 as pb, stage4_client::MemoryVault},
    stage4_outbox::OUTBOX_FILE,
};
use gpui::TestAppContext;
use std::{
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

const CHILD: &str = "stage4_trace_tests::stage4_trace_child";
const CHILD_MODE: &str = "GITTERM_STAGE4_AUDIT_CHILD";
const QUIT_DOWN: &str = "quit with agent down";

const FILES: &[&str] = &[
    "settings.json",
    "profiles.json",
    "agent-guidelines.json",
    "workspaces.json",
    "local-workspaces.json",
    "workspace-identities.json",
    "remote-workspace-views.json",
    "live-source.json",
    "live-activation.json",
    "remote-agents.json",
    "remotes.json",
    "overview-focus.json",
    "issue-titles.json",
    "review-viewed.json",
    "host-settings.json",
    "host-settings.last-good.json",
    "connections.json",
    "presentation-desktop.json",
    "global.json",
    "catalog-tabs.json",
    "seed-claim.json",
    "recovery-focus.json",
    "stage4-floor.json",
    ".stage4-state.lock",
    ".stage4-store.lock",
    OUTBOX_FILE,
];
const DIRECTORIES: &[&str] = &[
    "tokens",
    "connection-credentials",
    "connections",
    "host-tab-imports",
    "presentation-parts",
    "presentation-seed",
    "stage4-presentation",
    "stage4-staging",
    "stage4-sources",
    "stage4-d",
    "stage4-p",
    "stage4-k",
    "stage4-v",
    "review-marks",
];

const AGENT_FILES: &[&str] = &[
    "tasks.json",
    ".task-host.lock",
    "pr-watch.json",
    "pr-actions.json",
    "pr-deliveries.json",
    "github-accounts.json",
    "plan-limits.json",
    "deliveries.json",
    "pane-deliveries.json",
    "phones.json",
    "phone-host.json",
    "browser.json",
    "mcp-tokens.json",
];
const AGENT_DIRECTORIES: &[&str] = &[
    "task-briefs",
    "worktrees",
    "delegations",
    "chat-meta",
    "worker-pr-scans",
    "merge-plans",
    "browser-profile",
    "recordings",
    "task-recordings",
    "stage6-staging",
    "stage6-archive",
    "stage6-recovery",
];

struct Roots {
    home: PathBuf,
    desktop: PathBuf,
    agent: PathBuf,
    gpui: PathBuf,
    checkout: PathBuf,
}

impl Roots {
    fn new(root: &Path) -> Self {
        let home = root.join("home");
        Self {
            agent: home.join(".config/gitterm-v6-agent"),
            home,
            desktop: root.join("desktop"),
            gpui: root.join("gpui"),
            checkout: root.join("checkout"),
        }
    }

    fn from_child() -> Self {
        let roots = Self::new(&std::env::current_dir().unwrap());
        for (var, path) in roots.environment() {
            assert_eq!(std::env::var_os(var).as_deref(), Some(path.as_os_str()));
        }
        roots
    }

    fn environment(&self) -> [(&str, &Path); 4] {
        [
            ("HOME", &self.home),
            ("GITTERM_V6_CONFIG_DIR", &self.desktop),
            ("GITTERM_V6_AGENT_CONFIG_DIR", &self.agent),
            ("GITTERM_GPUI_CONFIG_DIR", &self.gpui),
        ]
    }

    fn scoped_path<'a>(&self, path: &'a Path) -> Option<(&Path, &'a Path)> {
        [&self.desktop, &self.agent, &self.gpui, &self.home]
            .into_iter()
            .find_map(|root| {
                path.strip_prefix(root)
                    .ok()
                    .map(|relative| (root.as_path(), relative))
            })
    }
}

fn matches_file(name: &str, file: &str) -> bool {
    name == file
        || name
            .strip_prefix('.')
            .unwrap_or(name)
            .strip_prefix(file)
            .is_some_and(|suffix| suffix.starts_with('.') && suffix.ends_with(".tmp"))
}

fn stage4_path(path: &Path) -> bool {
    let mut instance = false;
    path.iter().any(|part| {
        let part = part.to_str().expect("UTF-8 path in audit fixture");
        let name = part.strip_prefix('.').unwrap_or(part);
        let legacy_settings = instance && matches_file(part, "config.json");
        instance = part.starts_with("instance-");
        legacy_settings
            || FILES.iter().any(|file| matches_file(part, file))
            || DIRECTORIES.contains(&part)
            || [
                "layout-",
                "host-settings.unreadable-",
                "stage4-receipt-",
                "ws-",
                "remote-",
                "catalog-tabs-",
            ]
            .iter()
            .any(|prefix| name.starts_with(prefix))
                && (name.ends_with(".json") || name.contains(".json.") && name.ends_with(".tmp"))
    })
}

struct Trace {
    violations: Vec<String>,
    outbox_publications: usize,
}

fn inspect(roots: &Roots, stderr: &str, cold: bool) -> Trace {
    let mut phase = "before startup";
    let mut trace = Trace {
        violations: Vec::new(),
        outbox_publications: 0,
    };
    assert_eq!(
        stderr.lines().filter(|l| *l == "stage4-fs-ready").count(),
        1,
        "the client process must load the tracer exactly once:\n{stderr}"
    );
    for line in stderr.lines() {
        if let Some(next) = line.strip_prefix("stage4-phase\t") {
            phase = next;
        }
        if cold && let Some(effect) = line.strip_prefix("stage4-effect\t") {
            trace.violations.push(format!("{phase}: {effect}"));
        }
        let Some(event) = line.strip_prefix("stage4-fs\t") else {
            continue;
        };
        let fields: Vec<_> = event.splitn(3, '\t').collect();
        let [operation, path, stack] = fields.as_slice() else {
            panic!("truncated trace event: {line}");
        };
        let path = Path::new(path);
        let (root, relative) = roots
            .scoped_path(path)
            .expect("event under an isolated root");
        let agent_owned = cold
            && relative.iter().any(|part| {
                let name = part.to_str().expect("UTF-8 path in audit fixture");
                AGENT_FILES.iter().any(|file| matches_file(name, file))
                    || AGENT_DIRECTORIES.contains(&name)
            });
        if !agent_owned && !stage4_path(relative) {
            continue;
        }
        let outbox = root == roots.gpui
            && relative.iter().count() == 1
            && relative
                .to_str()
                .is_some_and(|name| matches_file(name, OUTBOX_FILE));
        if outbox
            && phase == QUIT_DOWN
            && matches!(*operation, "open" | "rename-from" | "rename-to")
        {
            trace.outbox_publications +=
                usize::from(*operation == "rename-to" && relative == Path::new(OUTBOX_FILE));
        } else {
            trace.violations.push(format!(
                "{phase}: {operation} {}\n  {stack}",
                path.display()
            ));
        }
    }
    trace
}

fn run_audit(scenario: &str) -> Trace {
    let cold = scenario.starts_with("cold-live");
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let root = root.as_path();
    let roots = Roots::new(root);
    for dir in [&roots.home, &roots.desktop, &roots.gpui, &roots.checkout] {
        fs::create_dir(dir).unwrap();
    }
    fs::write(roots.desktop.join("settings.json"), b"{}\n").unwrap();
    let mut rows = vec![serde_json::json!({
        "name": "Audit checkout", "dir": roots.checkout, "tabs": [],
        "abbrev": "A", "color": "blue",
    })];
    if scenario.starts_with("repo-") {
        let output = Command::new("/usr/bin/git")
            .args(["init", "-q", "-b", "fixture"])
            .current_dir(&roots.checkout)
            .env("TMPDIR", root)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        fs::write(roots.checkout.join("before.txt"), b"before").unwrap();
        let second = root.join("inactive");
        fs::create_dir(&second).unwrap();
        rows.push(serde_json::json!({
            "name": "Inactive checkout", "dir": second, "tabs": [],
            "abbrev": "B", "color": "blue",
        }));
    }
    fs::write(
        roots.desktop.join("workspaces.json"),
        serde_json::to_vec(&serde_json::json!({
            "workspaces": rows,
            "active_workspace": 0,
        }))
        .unwrap(),
    )
    .unwrap();
    let agent_binary = (!cold).then(|| {
        let binary = std::env::var_os("GITTERM_V6_FIXTURE_AGENT")
            .map(PathBuf::from)
            .expect("GITTERM_V6_FIXTURE_AGENT must point to this checkout's built agent");
        assert!(binary.is_absolute() && binary.is_file());
        binary
    });
    if cold {
        fs::create_dir_all(&roots.agent).unwrap();
        fs::write(
            roots.agent.join("config.json"),
            br#"{"bind_addr":"127.0.0.1:1"}"#,
        )
        .unwrap();
    }
    // Keep the Stage 4 services off while the fixture still serves its
    // catalog and device identity, as on a pre-Stage-4 agent.
    let _disable_stage4 = (scenario == "outdated").then(|| {
        gitterm_core::state_lock::StateLock::acquire_named(&roots.agent, ".stage4-state.lock")
            .unwrap()
    });
    let dylib = root.join("write-trace.dylib");
    build_library(root, &dylib, "stage4_write_trace.c", &[]);
    if !cold {
        build_library(
            root,
            &root.join(chat::agent_fixture::STAGE4_FIXTURE_KEYCHAIN_LIBRARY),
            "stage4_agent_isolation.c",
            &[
                "-Wno-deprecated-declarations",
                "-framework",
                "CoreFoundation",
                "-framework",
                "Security",
            ],
        );
    }

    // Both the phase markers and syscall events use one stream. A file keeps
    // the traced process from blocking when a mutation produces many frames.
    let output = root.join("trace.log");
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.env_clear();
    if let Some(binary) = agent_binary {
        command.env("GITTERM_V6_FIXTURE_AGENT", binary);
    }
    let mut child = command
        .args(["--exact", CHILD, "--ignored", "--nocapture"])
        .current_dir(root)
        .envs(roots.environment())
        .env("TMPDIR", root)
        .env("PATH", "/usr/bin:/bin")
        .env("DYLD_INSERT_LIBRARIES", dylib)
        .env(CHILD_MODE, scenario)
        .stderr(Stdio::from(fs::File::create(&output).unwrap()))
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > Duration::from_secs(100) {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!(
                "timed out in audit child:\n{}",
                fs::read_to_string(&output).unwrap()
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let stderr = fs::read_to_string(output).unwrap();
    let trace = inspect(&roots, &stderr, cold);
    assert!(
        status.success() && stderr.contains("stage4-phase\tfinished\n"),
        "audit child {status}:\n{stderr}\nviolations:\n{}",
        trace.violations.join("\n")
    );
    trace
}

fn build_library(root: &Path, dylib: &Path, source: &str, flags: &[&str]) {
    let compiler = Command::new("/usr/bin/cc")
        .args(["-Wall", "-Wextra", "-Werror", "-dynamiclib"])
        .args(flags)
        .arg(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(source),
        )
        .arg("-o")
        .arg(dylib)
        .env("TMPDIR", root)
        .output()
        .unwrap();
    assert!(
        compiler.status.success(),
        "compile {source}: {}",
        String::from_utf8_lossy(&compiler.stderr)
    );
}

fn assert_clean(trace: &Trace) {
    assert!(
        trace.violations.is_empty(),
        "Forbidden GPUI effects:\n{}",
        trace.violations.join("\n")
    );
}

#[test]
fn git_sidebar_hidden_holds_no_stream() {
    assert_clean(&run_audit("repo-hidden-git"));
}

#[test]
fn inactive_workspace_no_repo_stream() {
    assert_clean(&run_audit("repo-inactive"));
}

#[test]
fn work_overview_hidden_no_branch_stream() {
    assert_clean(&run_audit("repo-hidden-work"));
}

#[test]
fn repo_agent_down_keeps_stale_data_and_recovers() {
    assert_clean(&run_audit("repo-recovery"));
}

#[test]
fn stage4_trace_client_writes() {
    let trace = run_audit("audit");
    assert_clean(&trace);
    assert_eq!(trace.outbox_publications, 1);
    assert_clean(&run_audit("outdated"));
    let negative = run_audit("restore-settings-writer");
    assert!(
        negative.violations.iter().any(|event| {
            event.starts_with("ordinary use: rename-to ")
                && event.contains("/desktop/settings.json\n")
        }),
        "the restored settings writer was missed: {:?}",
        negative.violations
    );
    eprintln!(
        "Stage 4 audit: zero forbidden client writes, one offline quit outbox; restored settings writer detected"
    );
}

// Run explicitly to see the same zero-write assertion fail (cargo exit 101).
#[test]
#[ignore = "intentionally fails when the trace detects the restored writer"]
fn stage4_trace_client_writes_negative_control() {
    assert_clean(&run_audit("restore-settings-writer"));
}

#[test]
fn stage6_cold_live_has_no_agent_effects() {
    assert_clean(&run_audit("cold-live"));
    let negative = run_audit("cold-live-restore-effects");
    for expected in [
        "bind\tInternet socket",
        "listen\tsocket",
        "spawn\t/bin/true",
    ] {
        assert!(
            negative
                .violations
                .iter()
                .any(|line| line.contains(expected)),
            "missing {expected:?} in {:?}",
            negative.violations,
        );
    }
    for path in COLD_LIVE_PLANTED {
        let destination = format!("/desktop/{path}\n");
        assert!(
            negative.violations.iter().any(|line| {
                line.starts_with("cold Live startup: rename-to ") && line.contains(&destination)
            }),
            "missed the restored writer for {path}: {:?}",
            negative.violations
        );
    }
}

const COLD_LIVE_PLANTED: &[&str] = &[
    "tasks.json",
    "pr-watch.json",
    "chat-meta/claude-fixture.json",
    "plan-limits.json",
    "deliveries.json",
    "recordings/fixture.mp4",
    "phones.json",
];

fn phase(label: &str) {
    eprintln!("stage4-phase\t{label}");
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(12);
    while !done() {
        assert!(Instant::now() < deadline, "timeout waiting for {what}");
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn prepare(roots: &Roots, vault: &MemoryVault) -> LiveStartup {
    assert!(live_catalog_startup::floor_refusal(&roots.agent).is_none());
    let prepared = live_catalog_startup::open(&roots.desktop)
        .unwrap_or_else(|error| panic!("prepare catalog: {}", error.message));
    LiveStartup::prepare(&roots.desktop, prepared, vault)
        .unwrap()
        .unwrap()
}

fn mount(roots: &Roots, startup: LiveStartup) -> (TestAppContext, gpui::WindowHandle<Root>) {
    let cx = TestAppContext::single();
    cx.background_executor.allow_parking();
    let marker = safe_mode::LaunchMarker::begin(roots.gpui.join("startup-launch")).unwrap();
    let window = cx.update(|cx| {
        gpui_kit::init(cx);
        open_shell(
            Some(startup),
            Vec::new(),
            false,
            Instant::now(),
            (safe_mode::SafeMode::default(), marker),
            |_| {},
            cx,
        )
        .unwrap();
        let windows = cx.windows();
        assert_eq!(windows.len(), 1);
        windows[0].downcast::<Root>().expect("Live shell mounted")
    });
    cx.run_until_parked();
    (cx, window)
}

fn quit(cx: TestAppContext) {
    assert!(cx.update(lifetime::shutdown));
    cx.quit();
}

#[inline(never)]
fn restore_deleted_settings_writer(roots: &Roots, live: &stage4_live::Stage4Live) {
    gitterm_core::settings::save_to(&roots.desktop, &*live.settings()).unwrap();
}

fn await_work(
    updates: &mut tokio::sync::mpsc::Receiver<work_client::Update>,
    what: &str,
    expected: impl Fn(work_client::Update) -> bool,
) {
    wait_for(what, || updates.try_recv().is_ok_and(&expected));
}

#[test]
#[ignore = "started only inside the audited subprocess"]
fn stage4_trace_child() {
    use chat::agent_fixture::AgentFixture;
    let scenario = std::env::var(CHILD_MODE).expect("launch with the Stage 4 write tracer");
    assert!(
        matches!(
            scenario.as_str(),
            "audit"
                | "outdated"
                | "restore-settings-writer"
                | "cold-live"
                | "cold-live-restore-effects"
        ) || scenario.starts_with("repo-")
    );
    let roots = Roots::from_child();
    if scenario.starts_with("cold-live") {
        cold_live(&roots, scenario.ends_with("restore-effects"));
        phase("finished");
        return;
    }
    let temporary = std::env::current_dir().unwrap();
    let fixture =
        AgentFixture::start_for_stage4_audit(&roots.home, &roots.desktop, &temporary, &roots.gpui);
    let vault = MemoryVault::default();
    if scenario.starts_with("repo-") {
        repo_audit(&roots, &temporary, fixture, &vault, &scenario);
        phase("finished");
        return;
    }

    if scenario == "outdated" {
        phase("agent outdated");
        let prepared = live_catalog_startup::open(&roots.desktop).unwrap_or_else(|error| {
            panic!(
                "outdated agent must still serve the catalog: {}",
                error.message
            )
        });
        let result = LiveStartup::prepare(&roots.desktop, prepared, &vault).unwrap();
        assert!(matches!(result, Err(stage4_live::ConnectError::Waiting(_))));
        phase("finished");
        return;
    }

    phase("startup");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (mode, _) = live::launch_mode(&mut vec!["--live".into()]).unwrap();
    assert_eq!(mode, launch::LaunchMode::Live);
    assert_eq!(live::selected_root().unwrap(), roots.desktop);
    let startup = prepare(&roots, &vault);
    let uid = startup.workspaces.workspaces[0]
        .workspace_uid
        .clone()
        .unwrap();
    let live = startup.stage4.clone();
    let (mut cx, window) = mount(&roots, startup);
    let session = live.agent_session().unwrap();
    assert!(live.presentation_saved());
    assert!(
        gitterm_core::stage4::read_floor(&roots.agent)
            .unwrap()
            .contains("v")
    );

    phase("ordinary use");
    window
        .update(&mut cx, |root, window, cx| {
            let shell = root.view().clone().downcast::<Shell>().ok().unwrap();
            shell.update(cx, |shell, cx| {
                shell.toggle_view_theme(window, cx);
                let workspace = shell.workspaces.first_mut().expect("mounted workspace");
                workspace.store.regions.resize_sidebar(341.);
                save_layout(workspace, cx);
            });
        })
        .unwrap();
    cx.run_until_parked();
    work_focus::stage_focus(&live, &uid, &gitterm_core::work::summary::Focus::AllRecent);
    if scenario == "restore-settings-writer" {
        restore_deleted_settings_writer(&roots, &live);
    }
    let old_mirroring = live.settings().terminal_log_mirroring_enabled;
    runtime
        .block_on(live.patch_settings(|settings| {
            settings.terminal_log_mirroring_enabled = !old_mirroring;
        }))
        .unwrap();
    wait_for("settings receipt and projection", || {
        live.settings().terminal_log_mirroring_enabled != old_mirroring
    });
    let saved = live
        .save_connection(
            "Audit connection".into(),
            "http://127.0.0.1:1".into(),
            "audit-fixture-token".into(),
            None,
        )
        .unwrap();
    assert_eq!(saved.name, "Audit connection");
    let checkout = roots.checkout.to_string_lossy().into_owned();
    fs::write(roots.checkout.join("sample.txt"), b"review fixture").unwrap();
    runtime
        .block_on(session.patch_review_marks(
            checkout.clone(),
            vec![pb::ReviewMarkChange {
                file: "sample.txt".into(),
                next: Some(pb::review_mark_change::Next::NextId(
                    "fixture-content".into(),
                )),
                ..Default::default()
            }],
        ))
        .unwrap();
    let marks = runtime.block_on(session.review_marks(checkout)).unwrap();
    assert_eq!(marks.marks.len(), 1);
    let (work, mut updates) = live.watch_work(vec![]).unwrap();
    await_work(&mut updates, "initial Work subscription", |update| {
        matches!(update, work_client::Update::Snapshot(..))
    });
    work.set_interest(vec!["TRU-150".into()]);
    await_work(
        &mut updates,
        "applied Work interest",
        |update| matches!(update, work_client::Update::Applied(keys) if keys == ["TRU-150"]),
    );
    wait_for("settled initial layout, theme and focus", || {
        live.patches_sent() >= 2 && !live.presentation_pending()
    });

    if scenario == "restore-settings-writer" {
        phase("quit");
        quit(cx);
        phase("finished");
        return;
    }

    phase("agent down");
    drop(fixture);
    await_work(&mut updates, "disconnected Work subscription", |update| {
        matches!(update, work_client::Update::Unavailable)
    });
    assert!(live_catalog_startup::open(&roots.desktop).is_err());
    live.stage_presentation(
        "global",
        serde_json::json!({"sidebar_width": 367.})
            .as_object()
            .unwrap()
            .clone(),
    );
    assert!(!roots.gpui.join(OUTBOX_FILE).exists());

    phase("agent restarted");
    let fixture = AgentFixture::restart_for_stage4_audit(
        &roots.home,
        &roots.desktop,
        &temporary,
        &roots.gpui,
    );
    phase("reconnect");
    await_work(&mut updates, "reconnected Work subscription", |update| {
        matches!(update, work_client::Update::Snapshot(..))
    });
    wait_for("offline patch receipt after reconnect", || {
        !live.presentation_pending() && presentation_width(&runtime, &session) == Some(367.)
    });
    drop(work);
    phase("quit");
    quit(cx);
    assert!(!roots.gpui.join(OUTBOX_FILE).exists());

    phase("startup before offline quit");
    let startup = prepare(&roots, &vault);
    let live = startup.stage4.clone();
    let (cx, _) = mount(&roots, startup);
    phase("agent down before offline quit");
    drop(fixture);
    live.stage_presentation(
        "global",
        serde_json::json!({"sidebar_width": 391.})
            .as_object()
            .unwrap()
            .clone(),
    );
    assert!(!roots.gpui.join(OUTBOX_FILE).exists());
    phase(QUIT_DOWN);
    quit(cx);
    let patches = gitterm_core::stage4_outbox::read(&roots.gpui).unwrap();
    assert_eq!(patches.len(), 1);
    assert_eq!(patches[0].fields["sidebar_width"], 391.);
    let mode = fs::metadata(roots.gpui.join(OUTBOX_FILE))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);

    phase("finished");
}

fn repo_audit(
    roots: &Roots,
    temporary: &Path,
    fixture: chat::agent_fixture::AgentFixture,
    vault: &MemoryVault,
    scenario: &str,
) {
    phase("startup");
    let startup = prepare(roots, vault);
    let live = startup.stage4.clone();
    let (mut cx, window) = mount(roots, startup);
    phase("ordinary use");
    let (shell, owner, first) = window
        .update(&mut cx, |root, _, cx| {
            let shell = root.view().clone().downcast::<Shell>().ok().unwrap();
            let owner = shell.read(cx).owner.clone();
            let first = owner.read(cx).model.active().unwrap();
            (shell, owner, first)
        })
        .unwrap();
    let status = |cx: &mut TestAppContext| cx.read(|cx| owner.read(cx).model.status_view(first));
    wait_for("first Repo snapshot", || {
        cx.run_until_parked();
        status(&mut cx)
            .files
            .iter()
            .any(|file| file.path == "before.txt")
    });
    match scenario {
        "repo-hidden-git" => {
            let view = cx.read(|cx| {
                let dock = shell.read(cx).active(cx);
                dock.panes
                    .values()
                    .find_map(|pane| pane.read(cx).git.clone())
                    .unwrap()
            });
            cx.update(|cx| {
                shell.update(cx, |shell, cx| {
                    shell.update_regions(
                        |regions| {
                            regions.sidebar_mode = SidebarMode::Git;
                            regions.sidebar_collapsed = false;
                        },
                        cx,
                    )
                });
                view.update(cx, |view, cx| view.show_worktrees_for_test(cx));
                assert!(view.read(cx).has_worktree_feed());
                shell.update(cx, |shell, cx| {
                    shell.update_regions(
                        |regions| {
                            regions.sidebar_collapsed = true;
                        },
                        cx,
                    )
                });
                assert!(!view.read(cx).has_worktree_feed());
                assert_eq!(owner.read(cx).repo_subscription(), Some((first, 1)));
            });
        }
        "repo-inactive" => {
            cx.update(|cx| {
                let second = shell
                    .read(cx)
                    .workspaces
                    .iter()
                    .map(|row| row.workspace.id)
                    .find(|id| *id != first)
                    .unwrap();
                assert_eq!(owner.read(cx).repo_subscription(), Some((first, 1)));
                owner.update(cx, |owner, cx| {
                    owner.dispatch(Intent::Activate(second), Instant::now(), cx)
                });
                assert_eq!(owner.read(cx).repo_subscription(), Some((second, 1)));
            });
        }
        "repo-hidden-work" => {
            window
                .update(&mut cx, |_, window, cx| {
                    shell.update(cx, |shell, cx| {
                        shell.update_regions(
                            |regions| {
                                regions.sidebar_mode = SidebarMode::Work;
                                regions.sidebar_collapsed = false;
                            },
                            cx,
                        );
                        shell.ensure_work_sidebars(window, cx);
                        shell.sync_work_watch(cx);
                    });
                })
                .unwrap();
            wait_for("visible Work subscription", || {
                cx.run_until_parked();
                cx.read(|cx| {
                    shell
                        .read(cx)
                        .work_sidebars
                        .get(&first)
                        .is_some_and(|view| view.read(cx).has_branch_feed())
                })
            });
            cx.update(|cx| {
                shell.update(cx, |shell, cx| {
                    shell.update_regions(|regions| regions.sidebar_collapsed = true, cx);
                    shell.sync_work_watch(cx);
                    assert!(!shell.work_sidebars[&first].read(cx).has_branch_feed());
                });
            });
        }
        "repo-recovery" => {
            drop(fixture);
            wait_for("retained stale Repo status", || {
                cx.run_until_parked();
                let view = status(&mut cx);
                view.error.is_some_and(|error| error.contains("Stale"))
                    && view.files.iter().any(|file| file.path == "before.txt")
            });
            fs::write(roots.checkout.join("after.txt"), b"after").unwrap();
            let fixture = chat::agent_fixture::AgentFixture::restart_for_stage4_audit(
                &roots.home,
                &roots.desktop,
                temporary,
                &roots.gpui,
            );
            wait_for("Repo status recovered", || {
                cx.run_until_parked();
                let view = status(&mut cx);
                view.error.is_none() && view.files.iter().any(|file| file.path == "after.txt")
            });
            wait_for("presentation after reconnect", || {
                !live.presentation_pending()
            });
            phase("quit");
            quit(cx);
            drop(fixture);
            return;
        }
        _ => unreachable!(),
    }
    wait_for("presentation before quit", || !live.presentation_pending());
    phase("quit");
    quit(cx);
    drop(fixture);
}

fn cold_live(roots: &Roots, negative: bool) {
    phase("cold Live startup");
    let (mode, _) = live::launch_mode(&mut vec!["--live".into()]).unwrap();
    assert_eq!(mode, launch::LaunchMode::Live);
    let source = live::selected_root().unwrap();
    assert_eq!(source, roots.desktop);
    assert!(live_catalog_startup::floor_refusal(&roots.agent).is_none());
    let cx = TestAppContext::single();
    cx.background_executor.allow_parking();
    cx.update(|cx| {
        gpui_kit::init(cx);
        start_from_catalog(
            source,
            true,
            |_, _| panic!("cold Live unexpectedly mounted a shell"),
            cx,
        );
    });
    wait_for("cold Live waiting window", || {
        cx.run_until_parked();
        cx.update(|cx| {
            let windows = cx.windows();
            windows.len() == 1
                && windows[0]
                    .downcast::<live_catalog_startup::MovingWorkspaces>()
                    .is_some()
        })
    });
    if negative {
        for path in COLD_LIVE_PLANTED {
            let destination = roots.desktop.join(path);
            let scratch = destination.with_extension("fixture.tmp");
            fs::create_dir_all(destination.parent().unwrap()).unwrap();
            fs::write(&scratch, b"{}").unwrap();
            fs::rename(scratch, destination).unwrap();
        }
        let error = std::net::TcpListener::bind("127.0.0.1:0").unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EPERM));
        let socket = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
        assert!(socket >= 0);
        assert_eq!(unsafe { libc::listen(socket, 1) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EPERM)
        );
        assert_eq!(unsafe { libc::close(socket) }, 0);
        assert_eq!(
            Command::new("/bin/true")
                .status()
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EPERM)
        );
    }
    phase("cold Live quit");
    quit(cx);
}

fn presentation_width(
    runtime: &tokio::runtime::Runtime,
    session: &gitterm_core::remote::stage4_client::Stage4Session,
) -> Option<f64> {
    runtime.block_on(async {
        let snapshot = tokio::time::timeout(Duration::from_secs(2), session.presentation())
            .await
            .ok()?
            .ok()?;
        let shard = snapshot.shards.iter().find(|shard| shard.key == "global")?;
        serde_json::from_str::<serde_json::Value>(&shard.json).ok()?["sidebar_width"].as_f64()
    })
}
