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

#[path = "stage8_client_audit.rs"]
mod stage8;

const CHILD: &str = "stage4_trace_tests::stage4_trace_child";
const CHILD_MODE: &str = "GITTERM_STAGE4_AUDIT_CHILD";
const QUIT_DOWN: &str = "quit with agent down";
const STAGE7_DOWN: &str = "Stage 7 agent stopped";
const RECREATE_CANARY: &str = "recorded-missing-directory";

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
    git_launches: Option<usize>,
}

#[path = "stage7_repo_launch_tests.rs"]
mod repo_launch_tests;

fn inspect(roots: &Roots, stderr: &str, cold: bool, stage7: bool) -> Trace {
    let mut phase = "before startup";
    let mut agent_down = false;
    let mut trace = Trace {
        violations: Vec::new(),
        outbox_publications: 0,
        git_launches: None,
    };
    assert_eq!(
        stderr.lines().filter(|l| *l == "stage4-fs-ready").count(),
        1,
        "the client process must load the tracer exactly once:\n{stderr}"
    );
    for line in stderr.lines() {
        if let Some(count) = line.strip_prefix("stage7-git-launches\t") {
            trace.git_launches = Some(count.parse().unwrap());
        }
        if let Some(next) = line.strip_prefix("stage4-phase\t") {
            phase = next;
            agent_down |= stage7 && phase == STAGE7_DOWN;
        }
        if (cold || agent_down)
            && let Some(effect) = line.strip_prefix("stage4-effect\t")
        {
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
        if *operation == "read" {
            if agent_down && stage7_collection_input(roots, path) {
                trace
                    .violations
                    .push(format!("{phase}: read {}\n{stack}", path.display()));
            }
            continue;
        }
        if stage7 && !agent_down {
            continue;
        }
        if path.starts_with(&roots.checkout) {
            if stage7_collection_input(roots, path)
                || path.starts_with(roots.checkout.join(RECREATE_CANARY))
            {
                trace
                    .violations
                    .push(format!("{phase}: {operation} {}\n{stack}", path.display()));
            }
            continue;
        }
        let (root, relative) = roots
            .scoped_path(path)
            .expect("event under an isolated root");
        let agent_owned = (cold || agent_down)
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

fn stage7_collection_input(roots: &Roots, path: &Path) -> bool {
    [".claude", ".codex", ".pi"]
        .iter()
        .any(|source| path.starts_with(roots.home.join(source)))
        || path.starts_with(roots.checkout.join(".git"))
        || roots.scoped_path(path).is_some_and(|(_, relative)| {
            relative.iter().any(|part| {
                matches!(
                    part.to_str(),
                    Some("chat-meta" | "tasks.json" | "deliveries.json" | "pane-deliveries.json")
                )
            })
        })
}

fn run_audit(scenario: &str) -> Trace {
    let cold = scenario.starts_with("cold-live");
    let no_agent = stage8::without_agent(scenario);
    let stage7 = scenario.starts_with("stage7-down");
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let root = root.as_path();
    let roots = Roots::new(root);
    for dir in [&roots.home, &roots.desktop, &roots.gpui, &roots.checkout] {
        fs::create_dir(dir).unwrap();
    }
    fs::write(roots.desktop.join("settings.json"), b"{}\n").unwrap();
    if scenario == stage8::SCENARIO {
        stage8::seed(&roots, root);
    }
    let mut rows = vec![serde_json::json!({
        "name": "Audit checkout", "dir": roots.checkout, "tabs": [],
        "abbrev": "A", "color": "blue",
    })];
    if scenario.starts_with("repo-launch-") {
        rows = vec![repo_launch_tests::seed(root, &roots, scenario)];
    } else if scenario.starts_with("repo-") || stage7 {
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
        rows[0]["tabs"] = if stage7 {
            serde_json::json!([{"dir": roots.checkout, "repo_dir": roots.checkout, "session_uid":"fixture-first"}])
        } else {
            serde_json::json!([{"dir": roots.checkout, "session_uid":"fixture-first"}])
        };
        if matches!(scenario, "repo-hidden-work" | "repo-tab-churn") {
            rows[0]["tabs"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({
                    "dir": roots.checkout, "session_uid":"fixture-git"
                }));
        }
        if !stage7 {
            rows.push(serde_json::json!({
                "name": "Inactive checkout", "dir": second, "tabs": [{"dir": second, "session_uid":"fixture-second"}],
                "abbrev": "B", "color": "blue",
            }));
        }
        if scenario == "repo-adopt" {
            let git = |args: &[&str]| {
                let output = Command::new("/usr/bin/git")
                    .current_dir(&roots.checkout)
                    .args(args)
                    .output()
                    .unwrap();
                assert!(output.status.success(), "fixture git {args:?}: {output:?}");
            };
            git(&[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "fixture",
            ]);
            let linked = root.join("linked");
            git(&[
                "worktree",
                "add",
                "-qb",
                "fixture-adopt",
                linked.to_str().unwrap(),
            ]);
            let nested = linked.join("nested");
            fs::create_dir(&nested).unwrap();
            rows[0]["tabs"].as_array_mut().unwrap().push(
                serde_json::json!({"dir":nested,"repo_dir":linked,"session_uid":"fixture-adopted"}),
            );
            rows[1]["tabs"] = serde_json::json!([
                {"dir":linked,"repo_dir":linked,"session_uid":"fixture-parked"}
            ]);
            let dormant = root.join("dormant");
            fs::create_dir(&dormant).unwrap();
            rows.push(serde_json::json!({
                "name":"Dormant", "abbrev":"D", "color":"blue", "dir":dormant, "active":false,
                "tabs":[{"dir":linked,"repo_dir":linked,"session_uid":"fixture-dormant"}]
            }));
        }
        if scenario == "repo-failed-tab" {
            rows[0]["tabs"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({
                    "dir":root.join("missing-checkout"), "session_uid":"fixture-failed"
                }));
        }
        if matches!(scenario, "repo-edits" | "repo-tab-churn") {
            let bin = root.join("bin");
            fs::create_dir(&bin).unwrap();
            let git = bin.join("git");
            fs::write(
                &git,
                format!(
                    r#"#!/bin/sh
case " $* " in
  *'--git-dir='*) ;;
  *' status --porcelain=v2 --branch '*) printf '.\n' >> {counter} ;;
esac
exec /usr/bin/git "$@"
"#,
                    counter = gitterm_core::workers::shell_word(
                        &root.join("work-branch-launches").to_string_lossy()
                    )
                ),
            )
            .unwrap();
            fs::set_permissions(git, fs::Permissions::from_mode(0o700)).unwrap();
        }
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
    build_library(
        root,
        &dylib,
        "stage4_write_trace.c",
        &["-framework", "CoreServices"],
    );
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
        if no_agent {
            // An explicit Tasks open must be able to take the bundle fallback.
            command.env("GITTERM_V6_PREVIEW_TEST_AGENT", binary);
        } else {
            command.env("GITTERM_V6_FIXTURE_AGENT", binary);
        }
    }
    if stage7 {
        command.env("GITTERM_STAGE7_AUDIT_CHECKOUT", &roots.checkout);
    }
    let mut child = command
        .args(["--exact", CHILD, "--ignored", "--nocapture"])
        .current_dir(root)
        .envs(roots.environment())
        .env("TMPDIR", root)
        .env(
            "PATH",
            if scenario.starts_with("repo-launch-") {
                format!("{}/bin:/usr/bin:/bin", root.display())
            } else {
                "/usr/bin:/bin".into()
            },
        )
        .env("DYLD_INSERT_LIBRARIES", dylib)
        .env(CHILD_MODE, scenario)
        .env(
            "GITTERM_STAGE8_FAKE_ACTIVATION",
            root.join("fake-activation"),
        )
        .stderr(Stdio::from(fs::File::create(&output).unwrap()))
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        let timeout = if scenario.starts_with("repo-launch-") {
            320
        } else {
            100
        };
        if start.elapsed() > Duration::from_secs(timeout) {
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
    let trace = inspect(&roots, &stderr, cold, stage7);
    assert!(!stage7 || stderr.contains(&format!("stage4-phase\t{STAGE7_DOWN}\n")));
    assert!(
        status.success() && stderr.contains("stage4-phase\tfinished\n"),
        "audit child {status}:\n{stderr}\nviolations:\n{}",
        trace.violations.join("\n")
    );
    if scenario == stage8::SCENARIO {
        stage8::assert_observed(&roots, root, &stderr);
    }
    if no_agent {
        stage8::assert_cold_start(&roots, &stderr, scenario);
    }
    trace
}

pub(crate) fn build_library(root: &Path, dylib: &Path, source: &str, flags: &[&str]) {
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
fn worktree_watch_reopens_after_catalog_scope_changes() {
    assert_clean(&run_audit("repo-scope"));
}

#[test]
fn selecting_tab_with_failed_repo_watch_displays_its_error() {
    assert_clean(&run_audit("repo-failed-tab"));
}

#[test]
fn work_repo_twenty_chat_edits_do_not_restart_agent_git() {
    assert_clean(&run_audit("repo-edits"));
}

#[test]
fn tab_edits_keep_the_shown_work_feed_and_retry_an_external_checkout() {
    assert_clean(&run_audit("repo-tab-churn"));
}

#[test]
fn adopted_worktree_attaches_open_catalog_tab() {
    assert_clean(&run_audit("repo-adopt"));
}

#[test]
fn repo_agent_down_keeps_stale_data_and_recovers() {
    assert_clean(&run_audit("repo-recovery"));
}

#[test]
fn watch_hosts_recovers_after_the_owner_agent_restarts() {
    assert_clean(&run_audit("hosts-recovery"));
}

#[test]
fn connect_remotes_rebinds_the_host_watch_to_a_new_device() {
    assert_clean(&run_audit("hosts-rebind"));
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

#[test]
fn stage7_agent_down_trace() {
    let scenario = if std::env::var_os("GITTERM_STAGE7_RESTORE_REPO_POLL").is_some() {
        "stage7-down-restore-repo-poll"
    } else {
        "stage7-down"
    };
    assert_clean(&run_audit(scenario));
    let restored = run_audit("stage7-down-restore-repo-poll");
    assert!(
        restored.violations.iter().any(|line| {
            line.strip_prefix("idle Stage 7 views: spawn\t")
                .is_some_and(|path| path == "git" || path.ends_with("/git"))
        }),
        "the restored status poll escaped the trace: {:?}",
        restored.violations
    );
    assert!(
        restored
            .violations
            .iter()
            .any(|line| line.contains("mkdir ") && line.contains(RECREATE_CANARY)),
        "the restored directory creation escaped the trace: {:?}",
        restored.violations
    );
    assert!(std::panic::catch_unwind(|| assert_clean(&restored)).is_err());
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
    use std::io::Write as _;

    let record = format!("stage4-phase\t{label}\n");
    assert_eq!(
        std::io::stderr().lock().write(record.as_bytes()).unwrap(),
        record.len(),
    );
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
        if std::env::var(CHILD_MODE).as_deref() == Ok(stage8::SCENARIO) {
            // The shipped app always uses agent-backed terminal restore.
            cx.set_global(crate::terminal_setup::ExerciseAgentShell);
        }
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
                | stage8::SCENARIO
                | "outdated"
                | "restore-settings-writer"
                | "cold-live"
                | "cold-live-restore-effects"
                | "hosts-recovery"
                | "hosts-rebind"
        ) || scenario.starts_with("repo-")
            || scenario.starts_with("stage7-down")
            || stage8::without_agent(&scenario)
    );
    let roots = Roots::from_child();
    if stage8::without_agent(&scenario) {
        stage8::exercise_without_agent(&roots, &scenario);
        phase("finished");
        return;
    }
    if scenario.starts_with("cold-live") {
        cold_live(&roots, scenario.ends_with("restore-effects"));
        phase("finished");
        return;
    }
    let temporary = std::env::current_dir().unwrap();
    let fixture =
        AgentFixture::start_for_stage4_audit(&roots.home, &roots.desktop, &temporary, &roots.gpui);
    let vault = MemoryVault::default();
    if scenario == stage8::SCENARIO {
        stage8::exercise(&roots, &vault, &temporary);
        drop(fixture);
        phase("finished");
        return;
    }
    if scenario.starts_with("stage7-down") {
        stage7_down(
            &roots,
            fixture,
            &vault,
            scenario.ends_with("restore-repo-poll"),
        );
        phase("finished");
        return;
    }
    if scenario.starts_with("hosts-") {
        if scenario == "hosts-recovery" {
            audit_hosts_recovery(&roots, &temporary, fixture, &vault);
        } else {
            audit_hosts_rebind(&roots, &vault);
        }
        phase("finished");
        return;
    }
    if scenario.starts_with("repo-launch-") {
        repo_launch_tests::measure(&roots, &temporary, &vault, &scenario);
        drop(fixture);
        phase("finished");
        return;
    }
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
    let docs = roots.checkout.join("docs");
    fs::create_dir_all(&docs).unwrap();
    fs::write(docs.join("fixture.md"), "# Work owner fixture").unwrap();
    let (work, mut updates) = live.watch_work(vec![], Some(uid.clone())).unwrap();
    await_work(&mut updates, "initial Work subscription", |update| {
        matches!(update, work_client::Update::Snapshot(_, _, true))
    });
    await_work(&mut updates, "initial Work document list", |update| {
        matches!(update, work_client::Update::Documents(Some(list), _, None)
            if list.documents.iter().any(|row| row.title == "Work owner fixture"))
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

fn audit_hosts_recovery(
    roots: &Roots,
    temporary: &Path,
    fixture: chat::agent_fixture::AgentFixture,
    vault: &MemoryVault,
) {
    let live =
        stage4_live::connect(&roots.agent, &roots.desktop, &roots.gpui, false, vault).unwrap();
    let session = live.agent_session().unwrap();
    assert!(session.has_capability("hosts_v1"));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let (send, mut updates) = tokio::sync::mpsc::channel(8);
    let watch = runtime.spawn(remote_shell::watch_hosts(session, send));
    wait_for("initial Hosts.Watch snapshot", || {
        updates
            .try_recv()
            .is_ok_and(|event| event.is_some_and(|event| event.snapshot))
    });
    drop(fixture);
    wait_for("Hosts.Watch outage", || {
        updates.try_recv().is_ok_and(|event| event.is_none())
    });
    let _restarted = chat::agent_fixture::AgentFixture::restart_for_stage4_audit(
        &roots.home,
        &roots.desktop,
        temporary,
        &roots.gpui,
    );
    wait_for("fresh Hosts.Watch snapshot after owner restart", || {
        updates
            .try_recv()
            .is_ok_and(|event| event.is_some_and(|event| event.snapshot))
    });
    drop(updates);
    runtime.block_on(watch).unwrap();
}

fn audit_hosts_rebind(roots: &Roots, vault: &MemoryVault) {
    use remote_shell::Connection;

    phase("startup");
    let startup = prepare(roots, vault);
    let live = startup.stage4.clone();
    let original = live.agent_session().unwrap();
    let (mut cx, window) = mount(roots, startup);
    phase("ordinary use");
    let replacement = stage4_live::connect(
        &roots.agent,
        &roots.desktop,
        &roots.gpui,
        false,
        &MemoryVault::default(),
    )
    .unwrap();
    assert_ne!(
        original.device_id,
        replacement.agent_session().unwrap().device_id
    );

    let shell = window
        .update(&mut cx, |root, _, _| {
            root.view().clone().downcast::<Shell>().ok().unwrap()
        })
        .unwrap();
    cx.update(|cx| {
        shell.update(cx, |shell, cx| {
            assert!(shell.has_fixture_host_health());
            let original_client = shell.remote.client.clone();
            shell.connect_remotes(cx);
            assert!(std::sync::Arc::ptr_eq(
                &original_client,
                &shell.remote.client
            ));
            cx.set_global(replacement);
            shell.connect_remotes(cx);
            assert!(shell.has_fixture_host_health());
            assert!(!std::sync::Arc::ptr_eq(
                &original_client,
                &shell.remote.client
            ));

            // The new watch's real empty snapshot removes this stale connection.
            shell.remote.connections.insert(
                "fixture-stale".into(),
                Connection::Connected {
                    capabilities: vec![],
                },
            );
        });
    });
    wait_for("Hosts.Watch snapshot from the replacement device", || {
        cx.run_until_parked();
        cx.read(|cx| {
            shell.read(cx).remote.connections.get("fixture-stale") == Some(&Connection::Unreachable)
        })
    });
    wait_for("presentation before quit", || !live.presentation_pending());
    phase("quit");
    quit(cx);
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
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let scope = cx.read(|cx| owner.read(cx).repo_scope(first, cx).unwrap());
    let subscribed = |stream_id: &str| {
        runtime.block_on(async {
            let mut client = scope.client().await.unwrap();
            let request = scope
                .request(pb::RepoSetDemandRequest {
                    stream_id: stream_id.into(),
                    ..Default::default()
                })
                .unwrap();
            match client.set_demand(request).await {
                Ok(_) => true,
                Err(error) if error.code() == gitterm_core::remote::repo::Code::NotFound => false,
                Err(error) => panic!("check agent subscriber: {error}"),
            }
        })
    };
    match scenario {
        "repo-hidden-git" | "repo-adopt" | "repo-scope" => {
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
            });
            let mut stream = None;
            wait_for("agent Worktrees subscriber", || {
                cx.run_until_parked();
                stream = cx.read(|cx| view.read(cx).agent_stream_id.clone());
                stream.is_some()
            });
            let stream = stream.unwrap();
            assert!(subscribed(&stream));
            if scenario == "repo-scope" {
                let earlier = runtime.block_on(async {
                    let mut client = scope.client().await.unwrap();
                    let request = scope
                        .request(pb::RepoWatchCheckoutRequest {
                            workspace_uid: scope.workspace_uid.clone(),
                            checkout: roots.checkout.to_string_lossy().into_owned(),
                            fields: vec![pb::RepoField::Status as i32],
                            focused: true,
                            from: None,
                        })
                        .unwrap();
                    client
                        .watch_checkout(request)
                        .await
                        .unwrap()
                        .into_inner()
                        .message()
                        .await
                        .unwrap()
                        .unwrap()
                        .revision
                });
                fs::write(roots.checkout.join("review-race.txt"), "new status").unwrap();
                wait_for(
                    "checkout updates before a review of the previous revision",
                    || {
                        cx.run_until_parked();
                        status(&mut cx)
                            .files
                            .iter()
                            .any(|file| file.path == "review-race.txt")
                    },
                );
                let review = runtime.block_on(gitterm_gpui_review::repo::review(
                    scope.clone(),
                    first.token() as usize,
                    roots.checkout.clone(),
                    earlier,
                ));
                assert!(
                    review.unwrap().is_none(),
                    "a status race should wait for the new revision"
                );
                let new_root = roots.checkout.join("new-grant");
                fs::create_dir_all(&new_root).unwrap();
                let store = cx.read(|cx| cx.global::<workspace_config::LiveWorkspaces>().0.clone());
                let ack = store
                    .try_edit_workspaces(move |file| {
                        file.workspaces[0]
                            .repos
                            .push(new_root.to_string_lossy().into_owned());
                        Ok(())
                    })
                    .wait_ordered()
                    .unwrap();
                cx.update(|cx| {
                    shell.update(cx, |shell, cx| {
                        shell.repo_document_saved(store.root(), ack, cx)
                    })
                });
                wait_for(
                    "worktrees subscriber reopened for the new catalog scope",
                    || {
                        cx.run_until_parked();
                        cx.read(|cx| {
                            view.read(cx)
                                .agent_stream_id
                                .as_deref()
                                .is_some_and(|id| id != stream && subscribed(id))
                        }) && !subscribed(&stream)
                    },
                );
            }
            if scenario == "repo-adopt" {
                let path = temporary.join("linked");
                wait_for("adoption worktree snapshot", || {
                    cx.run_until_parked();
                    cx.read(|cx| view.read(cx).available_worktree_for_test(&path))
                });
                cx.update(|cx| {
                    view.update(cx, |view, cx| {
                        view.begin_operation(&path, false, cx).unwrap()
                    })
                });
                let store = cx.read(|cx| cx.global::<workspace_config::LiveWorkspaces>().0.clone());
                let ack = store
                    .try_edit_workspaces(|file| {
                        let parked = file
                            .workspaces
                            .iter_mut()
                            .find(|row| row.name == "Inactive checkout")
                            .unwrap();
                        parked.active = false;
                        Ok(())
                    })
                    .wait_ordered()
                    .unwrap();
                cx.update(|cx| {
                    shell.update(cx, |shell, cx| {
                        let mounted = shell
                            .workspaces
                            .iter_mut()
                            .find(|state| state.workspace.name == "Inactive checkout")
                            .unwrap();
                        assert!(!mounted.panes.is_empty());
                        mounted.parked = Some(park::Parked {
                            info: gitterm_core::park::Info::new(
                                "Fixture",
                                chrono::Utc::now().to_rfc3339(),
                            ),
                            running: true,
                            done: false,
                        });
                        shell.repo_document_saved(store.root(), ack, cx);
                    })
                });
                window
                    .update(&mut cx, |_, window, cx| {
                        shell.update(cx, |shell, cx| {
                            let session = SessionId::allocate();
                            let pane_id = session_pane_id(session);
                            let data = shell.data.clone();
                            let pane = cx.new(|cx| {
                                Pane::new(
                                    pane_id.clone(),
                                    "Old terminal".into(),
                                    pane::PaneKind::StoppedTerminal(path.clone(), true),
                                    first,
                                    data,
                                    window,
                                    cx,
                                )
                                .with_runtime_session(session)
                            });
                            let state = shell.workspace_mut_for_context(first);
                            state.store.bind_session(125, session);
                            state.store.terminals.get_or_insert_default().push(
                                layout::TerminalSession {
                                    id: 125,
                                    cwd: path.clone(),
                                    startup_command: None,
                                    task_id: None,
                                    task_session_id: None,
                                    session_uid: Some("fixture-legacy-terminal".into()),
                                    chat_session_id: None,
                                    bottom: false,
                                },
                            );
                            state.sessions.push(Session {
                                id: session,
                                title: "Old terminal".into(),
                                kind: data::SessionKind::Terminal,
                            });
                            state.panes.insert(pane_id, pane);
                            shell.live_worktree_action(
                                first,
                                &pane::git_view::GitAction::RemoveWorktree {
                                    path: path.clone(),
                                    force: false,
                                },
                                window,
                                cx,
                            );
                            view.update(cx, |view, cx| {
                                assert!(
                                    view.begin_operation(&path, false, cx).is_err(),
                                    "duplicate remove cleared the operation"
                                );
                                view.finish_operation(&path, Ok(()), false, cx);
                            });
                            shell.live_worktree_action(
                                first,
                                &pane::git_view::GitAction::AdoptWorktree(path),
                                window,
                                cx,
                            )
                        });
                    })
                    .unwrap();
                wait_for("adopted session attached to its saved task", || {
                    cx.run_until_parked();
                    cx.read(|cx| {
                        let owner = owner.read(cx);
                        let catalog = owner.iced_catalog().unwrap();
                        let panes = shell.read(cx).task_panes(cx);
                        !owner.workspace_save_pending
                            && [
                                "fixture-adopted",
                                "fixture-legacy-terminal",
                                "fixture-parked",
                            ]
                            .into_iter()
                            .all(|uid| {
                                catalog
                                    .all()
                                    .flat_map(|(_, workspace)| &workspace.tabs)
                                    .any(|tab| {
                                        tab.session_uid.as_deref() == Some(uid)
                                            && tab.task_id.is_some()
                                            && tab.task_session_id.is_some()
                                            && panes.iter().any(|pane| {
                                                Some(&pane.task_id) == tab.task_id.as_ref()
                                                    && pane.session.session_id
                                                        == tab.task_session_id
                                            })
                                    })
                            })
                            && catalog
                                .all()
                                .flat_map(|(_, workspace)| &workspace.tabs)
                                .any(|tab| {
                                    tab.session_uid.as_deref() == Some("fixture-dormant")
                                        && tab.task_id.is_none()
                                })
                    })
                });
                window
                    .update(&mut cx, |_, window, cx| {
                        shell.update(cx, |shell, cx| {
                            let session = {
                                let owner = owner.read(cx);
                                let saved = owner.iced_workspace(first).unwrap();
                                owner
                                    .iced_sessions(first)
                                    .into_iter()
                                    .zip(&saved.tabs)
                                    .find(|(_, tab)| {
                                        tab.session_uid.as_deref() == Some("fixture-adopted")
                                    })
                                    .unwrap()
                                    .0
                                    .id
                            };
                            view.update(cx, |view, cx| view.set_visible(false, cx));
                            let path = temporary.join("linked");
                            assert!(!view.read(cx).available_worktree_for_test(&path));
                            shell.live_worktree_action(
                                first,
                                &pane::git_view::GitAction::OpenWorktree(path),
                                window,
                                cx,
                            );
                            assert_eq!(shell.active(cx).active_session, Some(session));
                        });
                    })
                    .unwrap();
            }
            cx.update(|cx| {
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
            wait_for("agent Worktrees unsubscribe", || !subscribed(&stream));
            wait_for("active checkout still has a status subscriber", || {
                cx.run_until_parked();
                cx.read(|cx| owner.read(cx).repo_agent_stream().is_some_and(subscribed))
            });
        }
        "repo-failed-tab" => {
            let session = cx.read(|cx| owner.read(cx).iced_sessions(first)[1].id);
            let select = |owner: &mut WorkspaceOwner, cx: &mut Context<WorkspaceOwner>| {
                owner.dispatch(
                    Intent::SelectSession {
                        workspace: first,
                        session,
                        root: temporary.join("missing-checkout"),
                    },
                    Instant::now(),
                    cx,
                );
            };
            cx.update(|cx| owner.update(cx, select));
            wait_for("failed checkout status", || {
                cx.run_until_parked();
                status(&mut cx).error.is_some()
            });
            cx.update(|cx| {
                owner.update(cx, |owner, cx| {
                    let row = owner
                        .model
                        .workspaces
                        .iter_mut()
                        .find(|row| row.id == first)
                        .unwrap();
                    row.status.git_status_error = None;
                    row.status.git_status_loading = true;
                    select(owner, cx);
                })
            });
            let view = status(&mut cx);
            assert!(view.error.is_some() && !view.loading);
        }
        "repo-inactive" => {
            let old = cx.read(|cx| owner.read(cx).repo_agent_stream().unwrap().to_owned());
            assert!(subscribed(&old));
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
            wait_for("inactive checkout unsubscribe", || !subscribed(&old));
            wait_for("active checkout subscribe", || {
                cx.run_until_parked();
                cx.read(|cx| owner.read(cx).repo_agent_stream().is_some_and(subscribed))
            });
        }
        "repo-hidden-work" | "repo-edits" | "repo-tab-churn" => {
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
            use gitterm_core::work::summary::{BranchCandidate, Ownership, WorkSummary};
            let view = cx.read(|cx| shell.read(cx).work_sidebars[&first].clone());
            wait_for("initial Work load", || {
                cx.run_until_parked();
                cx.read(|cx| view.read(cx).initial_load_complete())
            });
            let mut summary = WorkSummary {
                candidates: vec![BranchCandidate {
                    repo: Some(roots.checkout.to_path_buf()),
                    checkout: roots.checkout.to_path_buf(),
                    branch: Some("fixture".into()),
                    ownership: Ownership::Edited,
                    owner: "Fixture chat".into(),
                    edits: 1,
                    last: None,
                    task: None,
                }],
                key_repos: vec![roots.checkout.to_path_buf()],
                ..Default::default()
            };
            cx.update(|cx| {
                view.update(cx, |view, cx| {
                    view.accept_fixture_summary(summary.clone(), cx)
                })
            });
            wait_for("first owned branch snapshot", || {
                cx.run_until_parked();
                cx.read(|cx| view.read(cx).fixture_branch_edits() == Some(1))
            });
            let cursor = runtime.block_on(async {
                let mut client = scope.client().await.unwrap();
                let request = scope
                    .request(pb::RepoWatchBranchesRequest {
                        workspace_uid: scope.workspace_uid.clone(),
                        branches: vec![pb::RepoWatchBranch {
                            checkout: roots.checkout.to_string_lossy().into_owned(),
                            task_base: None,
                        }],
                        from: None,
                    })
                    .unwrap();
                let mut stream = client.watch_branches(request).await.unwrap().into_inner();
                stream.message().await.unwrap().unwrap().cursor.unwrap()
            });
            if scenario == "repo-edits" {
                let count = || {
                    fs::read_to_string(temporary.join("work-branch-launches"))
                        .unwrap()
                        .lines()
                        .count()
                };
                let first = count();
                assert!(
                    first > 0,
                    "the log must observe agent branch status launches"
                );
                for edit in 2..=21 {
                    summary.candidates[0].edits = edit;
                    summary.candidates[0].last = Some(format!("2026-01-01T00:00:{edit:02}Z"));
                    cx.update(|cx| {
                        view.update(cx, |view, cx| {
                            view.accept_fixture_summary(summary.clone(), cx)
                        })
                    });
                    cx.run_until_parked();
                    assert_eq!(
                        cx.read(|cx| view.read(cx).fixture_branch_edits()),
                        Some(edit)
                    );
                }
                std::thread::sleep(Duration::from_millis(250));
                assert_eq!(count(), first, "chat edits restarted branch collection");
            }
            if scenario == "repo-tab-churn" {
                let count = || {
                    fs::read_to_string(temporary.join("work-branch-launches"))
                        .unwrap()
                        .lines()
                        .count()
                };
                let before = count();
                assert!(before > 0);
                let active = cx.read(|cx| shell.read(cx).workspace(first).active_session.unwrap());
                let original_stream =
                    cx.read(|cx| owner.read(cx).repo_agent_stream().unwrap().to_owned());
                let store = cx.read(|cx| cx.global::<workspace_config::LiveWorkspaces>().0.clone());
                let publish = |ack, cx: &mut TestAppContext| {
                    cx.update(|cx| {
                        owner.update(cx, |owner, cx| {
                            owner.apply_desktop_ack(store.root(), ack, cx)
                        })
                    });
                    cx.run_until_parked();
                    cx.read(|cx| {
                        assert!(
                            view.read(cx).fixture_has_branch_snapshot(),
                            "a tab edit reset Work's branch rows"
                        );
                        assert!(
                            view.read(cx).initial_load_complete(),
                            "a tab edit put Work back into its reading state"
                        );
                        assert_eq!(view.read(cx).fixture_branch_count(), 1);
                    });
                };
                let checkout = roots.checkout.clone();
                publish(
                    store
                        .try_edit_workspaces(move |file| {
                            let tabs = &mut file.workspaces[0].tabs;
                            let mut tab = tabs[0].clone();
                            tab.extra
                                .remove(gitterm_core::remote::catalog::CATALOG_TAB_ID);
                            tab.session_uid = Some("fixture-opened".into());
                            tab.dir = checkout.to_string_lossy().into_owned();
                            tabs.push(tab);
                            Ok(())
                        })
                        .wait_ordered()
                        .unwrap(),
                    &mut cx,
                );
                publish(
                    store
                        .try_edit_workspaces(|file| {
                            file.workspaces[0].tabs.swap(0, 1);
                            Ok(())
                        })
                        .wait_ordered()
                        .unwrap(),
                    &mut cx,
                );
                publish(
                    store
                        .try_edit_workspaces(|file| {
                            file.workspaces[0]
                                .tabs
                                .retain(|tab| tab.session_uid.as_deref() != Some("fixture-opened"));
                            Ok(())
                        })
                        .wait_ordered()
                        .unwrap(),
                    &mut cx,
                );
                let inside = roots.checkout.join("nested");
                fs::create_dir(&inside).unwrap();
                let terminal_cd = |directory: &Path, cx: &mut TestAppContext| {
                    let pane = cx.read(|cx| {
                        shell.read(cx).workspace(first).panes[&session_pane_id(active)].clone()
                    });
                    cx.update(|cx| {
                        pane.update(cx, |pane, cx| {
                            pane.terminal_directory_changed(directory, cx)
                        })
                    });
                };
                let saved_cwd = |directory: PathBuf| {
                    store
                        .try_edit_workspaces(move |file| {
                            file.workspaces[0]
                                .tabs
                                .iter_mut()
                                .find(|tab| tab.session_uid.as_deref() == Some("fixture-first"))
                                .unwrap()
                                .dir = directory.to_string_lossy().into_owned();
                            Ok(())
                        })
                        .wait_ordered()
                        .unwrap()
                };
                terminal_cd(&inside, &mut cx);
                publish(saved_cwd(inside.clone()), &mut cx);
                let external = temporary.join("external");
                fs::create_dir(&external).unwrap();
                assert!(
                    Command::new("/usr/bin/git")
                        .args(["init", "-qb", "external"])
                        .current_dir(&external)
                        .status()
                        .unwrap()
                        .success()
                );
                fs::write(external.join("external.txt"), b"outside").unwrap();
                // This second cd is deliberately withheld from the saved catalog.
                // The initial request must fail and the acknowledged folder must reopen it.
                wait_for("same-checkout directory change resolved", || {
                    cx.run_until_parked();
                    cx.read(|cx| {
                        let tab = &owner.read(cx).model.session_contexts[&active];
                        tab.cwd == inside && tab.repo == roots.checkout
                    })
                });
                assert_eq!(
                    cx.read(|cx| owner.read(cx).repo_agent_stream().unwrap().to_owned()),
                    original_stream
                );
                terminal_cd(&external, &mut cx);
                wait_for(
                    "external checkout refused before its folder is saved",
                    || {
                        cx.run_until_parked();
                        status(&mut cx).error.is_some()
                    },
                );
                publish(saved_cwd(external), &mut cx);
                wait_for("external checkout status after its folder is saved", || {
                    cx.run_until_parked();
                    let status = status(&mut cx);
                    status.error.is_none()
                        && status.files.iter().any(|file| file.path == "external.txt")
                });
                assert_eq!(
                    count(),
                    before,
                    "a tab edit restarted agent branch collection"
                );
                let generation = cx.read(|cx| view.read(cx).fixture_branch_generation().unwrap());
                let new_grant = temporary.join("grant-for-work");
                fs::create_dir(&new_grant).unwrap();
                let ack = store
                    .try_edit_workspaces(move |file| {
                        file.workspaces[0]
                            .repos
                            .push(new_grant.to_string_lossy().into_owned());
                        Ok(())
                    })
                    .wait_ordered()
                    .unwrap();
                cx.update(|cx| {
                    owner.update(cx, |owner, cx| {
                        owner.apply_desktop_ack(store.root(), ack, cx)
                    })
                });
                wait_for("Work branch snapshot under the new catalog scope", || {
                    cx.run_until_parked();
                    cx.read(|cx| {
                        let view = view.read(cx);
                        view.fixture_branch_generation().is_some_and(|next| {
                            next != generation && next == owner.read(cx).repo_scope_generation
                        }) && view.fixture_has_branch_snapshot()
                    })
                });
            }
            cx.update(|cx| {
                shell.update(cx, |shell, cx| {
                    if scenario == "repo-hidden-work" {
                        let next = shell
                            .workspace(first)
                            .sessions
                            .iter()
                            .find(|tab| Some(tab.id) != shell.workspace(first).active_session)
                            .unwrap()
                            .id;
                        shell
                            .workspace_mut_for_context(first)
                            .store
                            .regions
                            .session_modes
                            .insert(next, SidebarMode::Git);
                        shell.activate_session_context(first, next, cx);
                        assert_eq!(
                            shell.workspace(first).store.regions.sidebar_mode,
                            SidebarMode::Git
                        );
                    } else {
                        shell.update_regions(|regions| regions.sidebar_collapsed = true, cx);
                    }
                    assert!(!shell.work_sidebars[&first].read(cx).has_branch_feed());
                });
            });
            wait_for("agent branch feed dropped its final subscriber", || {
                runtime.block_on(async {
                    let mut client = scope.client().await.unwrap();
                    let request = scope
                        .request(pb::RepoWatchBranchesRequest {
                            workspace_uid: scope.workspace_uid.clone(),
                            branches: vec![pb::RepoWatchBranch {
                                checkout: roots.checkout.to_string_lossy().into_owned(),
                                task_base: None,
                            }],
                            from: Some(cursor.clone()),
                        })
                        .unwrap();
                    let mut stream = client.watch_branches(request).await.unwrap().into_inner();
                    tokio::time::timeout(Duration::from_millis(200), stream.message())
                        .await
                        .is_ok_and(|event| {
                            event.is_ok_and(|event| {
                                event.is_some_and(|event| event.snapshot && event.reset)
                            })
                        })
                })
            });
            if scenario == "repo-tab-churn" {
                cx.update(|cx| {
                    shell.update(cx, |shell, cx| {
                        shell.update_regions(
                            |regions| {
                                regions.sidebar_mode = SidebarMode::Tasks;
                                regions.sidebar_collapsed = false;
                            },
                            cx,
                        );
                    })
                });
                // Drive the view until its agent snapshot identifies the stream.
                let mut old = None;
                wait_for("Tasks rail snapshot", || {
                    cx.run_until_parked();
                    old = cx.read(|cx| shell.read(cx).rail_worktrees_agent_stream_id.clone());
                    old.as_deref().is_some_and(subscribed)
                });
                let old = old.unwrap();
                let new_grant = temporary.join("grant-for-tasks");
                fs::create_dir(&new_grant).unwrap();
                let store = cx.read(|cx| cx.global::<workspace_config::LiveWorkspaces>().0.clone());
                let ack = store
                    .try_edit_workspaces(move |file| {
                        file.workspaces[0]
                            .repos
                            .push(new_grant.to_string_lossy().into_owned());
                        Ok(())
                    })
                    .wait_ordered()
                    .unwrap();
                cx.update(|cx| {
                    shell.update(cx, |shell, cx| {
                        shell.repo_document_saved(store.root(), ack, cx)
                    })
                });
                wait_for("Tasks rail reopened under the new catalog scope", || {
                    cx.run_until_parked();
                    cx.read(|cx| {
                        shell
                            .read(cx)
                            .rail_worktrees_agent_stream_id
                            .as_deref()
                            .is_some_and(|id| id != old && subscribed(id))
                    }) && !subscribed(&old)
                });
            }
        }
        "repo-recovery" => {
            drop(fixture);
            wait_for("retained stale Repo status", || {
                cx.run_until_parked();
                let view = status(&mut cx);
                view.error.is_some_and(|error| error.contains("Stale"))
                    && view.files.iter().any(|file| file.path == "before.txt")
                    && cx.read(|cx| {
                        owner
                            .read(cx)
                            .notice()
                            .is_some_and(|notice| notice.contains("workspaces are stale"))
                    })
            });
            cx.update(|cx| {
                owner.update(cx, |owner, cx| {
                    assert!(owner.set_repo_capability(false, true, cx));
                    assert_eq!(
                        owner.repo_scope(first, cx).err().as_deref(),
                        Some("Update agent")
                    );
                })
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
                    .downcast::<gpui_component::Root>()
                    .is_some_and(|window| {
                        window
                            .update(cx, |root, _, _| {
                                root.view()
                                    .clone()
                                    .downcast::<live_catalog_startup::MovingWorkspaces>()
                                    .is_ok()
                            })
                            .unwrap_or(false)
                    })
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

fn stage7_down(
    roots: &Roots,
    fixture: chat::agent_fixture::AgentFixture,
    vault: &MemoryVault,
    restore_poll: bool,
) {
    phase("prepare Live shell and other-Mac connection");
    let startup = prepare(roots, vault);
    let live = startup.stage4.clone();
    let remote = live
        .save_connection(
            "Fixture other Mac".into(),
            "http://127.0.0.1:1".into(),
            "fixture-remote-token".into(),
            None,
        )
        .unwrap();
    let (mut cx, window) = mount(roots, startup);
    let shell = window
        .update(&mut cx, |root, _, _| {
            root.view().clone().downcast::<Shell>().unwrap()
        })
        .unwrap();
    cx.update(|cx| {
        shell.update(cx, |shell, cx| {
            assert!(
                shell
                    .reload_remotes(cx)
                    .iter()
                    .any(|row| row.id == remote.id)
            );
        })
    });
    wait_for("initial presentation receipt", || {
        cx.run_until_parked();
        !live.presentation_pending()
    });
    drop(fixture);
    phase(STAGE7_DOWN);
    let begin = unsafe {
        libc::dlsym(
            libc::RTLD_DEFAULT,
            c"stage7_begin_agent_down_trace".as_ptr(),
        )
    };
    assert!(!begin.is_null(), "Stage 7 uses the Stage 4 tracer");
    let begin = unsafe { std::mem::transmute::<*mut libc::c_void, extern "C" fn()>(begin) };
    begin();

    wait_for("Attention marks the stopped agent unavailable", || {
        cx.run_until_parked();
        cx.read(|cx| {
            shell
                .read(cx)
                .owner
                .read(cx)
                .notification_agent_unavailable()
        })
    });
    let missing = roots.checkout.join(RECREATE_CANARY);
    let chat = gitterm_core::chats::ChatRef::local("fixture-recreate");
    let recorded = gitterm_core::chats::ChatIndexEntry {
        id: chat.id.clone(),
        backend: gitterm_core::chats::ChatBackend::Claude,
        path: missing.join("fixture.jsonl"),
        cwd: missing.clone(),
        repo_root: None,
        is_worktree: false,
        branch: None,
        title: "Fixture recovery".into(),
        latest: None,
        mtime: std::time::UNIX_EPOCH,
        size: 0,
        dead_cwd: true,
        facts: None,
        root_id: None,
    };
    let mut pending = false;
    let session_before = window
        .update(&mut cx, |_, window, cx| {
            shell.update(cx, |shell, cx| {
                let before = shell.active(cx).sessions.len();
                match shell.resume_indexed_chat(
                    &chat,
                    Some(recorded),
                    crate::find_sidebar::ResumeMode::RecreateDirectory,
                    None,
                    window,
                    cx,
                ) {
                    Ok(()) => pending = true,
                    Err(error) => assert!(error.to_string().contains("unavailable"), "{error:#}"),
                }
                before
            })
        })
        .unwrap();
    if pending {
        wait_for("recreate reports the stopped owner", || {
            cx.run_until_parked();
            cx.read(|cx| {
                shell
                    .read(cx)
                    .owner
                    .read(cx)
                    .error
                    .as_deref()
                    .is_some_and(|error| error.starts_with("Resume chat:"))
            })
        });
    }
    cx.read(|cx| assert_eq!(shell.read(cx).active(cx).sessions.len(), session_before));
    assert!(
        !missing.exists(),
        "the desktop created a directory with its owner stopped"
    );

    if restore_poll {
        std::fs::create_dir_all(&missing).unwrap();
    }
    let advance = |cx: &TestAppContext, seconds| {
        for _ in 0..seconds * 5 {
            cx.executor().advance_clock(Duration::from_millis(200));
            cx.run_until_parked();
        }
    };

    phase("idle Stage 7 views");
    window
        .update(&mut cx, |_, window, cx| {
            shell.update(cx, |shell, cx| {
                shell.update_regions(
                    |regions| {
                        regions.sidebar_mode = SidebarMode::Git;
                        regions.sidebar_collapsed = false;
                    },
                    cx,
                );
                let git = shell
                    .active(cx)
                    .panes
                    .values()
                    .find_map(|pane| pane.read(cx).git.clone())
                    .expect("Git sidebar mounted for the saved checkout");
                git.update(cx, |git, cx| git.show_worktrees_for_test(cx));
                shell.sync_remote_view_streams(window, cx);
                shell.sync_notification_panes(cx);
                shell.refresh_notification_permission(cx);
                assert!(shell.owner.read(cx).notification_agent_unavailable());
                assert!(
                    shell
                        .owner
                        .read(cx)
                        .notification_permission_hint()
                        .is_some()
                );
                if restore_poll {
                    // Restore G1/G4's five-second client status collection. The
                    // negative control goes through the old collector and the
                    // same forbidden-effects assertion as the ordinary child.
                    let checkout = roots.checkout.clone();
                    cx.spawn(async move |_, cx| {
                        loop {
                            cx.background_executor().timer(Duration::from_secs(5)).await;
                            let checkout = checkout.clone();
                            cx.background_executor()
                                .spawn(async move {
                                    gitterm_core::git_status::collect_repo_status(&checkout);
                                })
                                .await;
                        }
                    })
                    .detach();
                }
            });
        })
        .unwrap();
    cx.run_until_parked();
    advance(&cx, 16);
    window
        .update(&mut cx, |_, window, cx| {
            shell.update(cx, |shell, cx| {
                shell.open_find_sidebar(window, cx);
                assert_eq!(
                    shell.active(cx).store.regions.sidebar_mode,
                    SidebarMode::Find
                );
            });
        })
        .unwrap();
    advance(&cx, 61);
    window
        .update(&mut cx, |_, window, cx| {
            shell.update(cx, |shell, cx| {
                shell.open_new_work_sheet(window, cx);
                assert!(
                    shell.new_work_sheet.is_some(),
                    "other-Mac choices are mounted"
                );
                assert!(
                    shell
                        .reload_remotes(cx)
                        .iter()
                        .any(|row| row.id == remote.id)
                );
            });
        })
        .unwrap();
    advance(&cx, 6);
    if restore_poll {
        // The clock controls the interval, but the blocking job runs on a
        // different executor. Wait for it to reach the tracer before quitting.
        wait_for("restored Git launch", || {
            cx.run_until_parked();
            fs::read_to_string(roots.checkout.parent().unwrap().join("trace.log"))
                .unwrap()
                .contains("stage4-effect\tspawn\t")
        });
    }
    phase(QUIT_DOWN);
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
