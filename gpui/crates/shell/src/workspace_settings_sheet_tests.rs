//! Settings sheet (A02–A10): Preview refusals and Live V6 parity.
use super::WorkspaceSettingsSheet;
use crate::*;

use gpui::{TestAppContext, VisualTestContext};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.run_until_parked();
}
fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing {selector}"));
    cx.simulate_click(bounds.center(), gpui::Modifiers::none());
    draw(cx);
}

struct Fixture {
    catalog: Option<CatalogFixture>,
    _health_runtime: Option<tokio::runtime::Runtime>,
    _root: tempfile::TempDir,
    source: PathBuf,
    shell: Entity<Shell>,
}

type CatalogFixture = (
    gitterm_core::desktop_store::DesktopStore,
    crate::chat::agent_fixture::AgentFixture,
);

fn fixture(cx: &mut TestAppContext, guidelines_file: bool) -> (Fixture, &mut VisualTestContext) {
    let (root, source) = fixture_source(guidelines_file);
    mount_fixture(cx, root, source, None)
}

fn fixture_source(guidelines_file: bool) -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir_in("/private/tmp").unwrap();
    let source = root.path().join("iced");
    let work = root.path().join("work");
    let other = root.path().join("other");
    for dir in [&source, &work, &other] {
        std::fs::create_dir(dir).unwrap();
    }
    std::fs::write(source.join("settings.json"), r#"{"console_height":240}"#).unwrap();
    std::fs::write(
        source.join("profiles.json"),
        r#"{"alpha":{"env":{"FIXTURE_KEY":"one"}},"beta":{"env":{"OTHER":"x"}}}"#,
    )
    .unwrap();
    std::fs::write(
        source.join("agent-guidelines.json"),
        serde_json::json!({"enabled": false, "future_guidelines": {"keep": 1}}).to_string(),
    )
    .unwrap();
    if guidelines_file {
        std::fs::write(
            source.join("agent-guidelines.md"),
            "fixture guidelines text",
        )
        .unwrap();
    }
    std::fs::write(
        source.join("workspaces.json"),
        serde_json::json!({
            "active_workspace": 0, "future_document": {"keep": 1},
            "repos": [{"dir": work, "env": {"FIXTURE_KEY": "one", "ZED": "last"}, "future_repo": {"keep": 2}}, {"dir":other}],
            "workspaces": [{
                "name": "Fixture", "workspace_uid": "fixture-work", "abbrev": "FX", "color": "peach", "dir": work,
                "repos": [work, other], "home": work, "decisions_repo": other,
                "env": {"FIXTURE_KEY":"one", "ZED":"last", "AAA":"first"},
                "claude_in_chrome": true, "guidelines_off": true,
                "env_overrides": {"AAA": "first"}, "future_workspace": {"keep": 3},
                "active_tab":0,
                "tabs": [{"dir": work, "future_tab": {"keep": 4}}, {"dir": other.join("sub"), "repo_dir":other}]
            }]
        })
        .to_string(),
    )
    .unwrap();
    (root, source)
}

fn mount_fixture(
    cx: &mut TestAppContext,
    root: tempfile::TempDir,
    source: PathBuf,
    catalog: Option<CatalogFixture>,
) -> (Fixture, &mut VisualTestContext) {
    cx.background_executor.allow_parking();
    cx.update(gpui_component::init);
    cx.update(install_app_menus);
    let mut store = preview::tests::guarded_store(&root.path().join("preview"));
    let model = if let Some((desktop, _)) = &catalog {
        let file = desktop.committed_workspaces().wait().unwrap();
        let iced = workspace_config::IcedCatalog::from_document(&source, file);
        let model = WorkspaceStatus::from_iced(&iced);
        store.iced = Some(iced);
        model
    } else {
        workspace_config::load_iced_workspaces_from(&mut store, &source)
    };
    let layout = store.guard.as_ref().unwrap().preview().layout();
    let settings = workspace_config::load_iced_settings_from(&source);
    let (shell, cx) = cx.add_window_view(|window, cx| {
        let owner = cx.new(|cx| WorkspaceOwner::new(model, Some(store), cx));
        Shell::with_owner_settings(
            Rc::new(data::LocalData(owner.clone())),
            owner,
            &layout,
            true,
            &settings,
            window,
            cx,
        )
        .unwrap()
    });
    cx.simulate_resize(size(px(1400.), px(900.)));
    draw(cx);
    (
        Fixture {
            catalog,
            _health_runtime: None,
            _root: root,
            source,
            shell,
        },
        cx,
    )
}

fn snapshot(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            (
                path.file_name().unwrap().to_string_lossy().into_owned(),
                std::fs::read(&path).unwrap(),
            )
        })
        .collect();
    files.sort();
    files
}

fn notice(f: &Fixture, cx: &mut VisualTestContext) -> Option<String> {
    cx.read(|cx| f.shell.read(cx).owner.read(cx).error.clone())
}

#[gpui::test]
fn gear_opens_sheet_with_fixture_values_and_esc_closes(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (f, cx) = fixture(cx, true);
    assert!(cx.debug_bounds("settings-card").is_none());
    click(cx, "pstrip-settings");
    assert!(cx.debug_bounds("settings-card").is_some());
    let model = cx.read(|cx| {
        f.shell
            .read(cx)
            .settings_sheet
            .as_ref()
            .unwrap()
            .read(cx)
            .model()
            .clone()
    });
    assert_eq!(model.name, "Fixture");
    assert_eq!(model.color, gitterm_core::settings::WorkspaceColor::Peach);
    assert_eq!(
        model.env,
        [
            ("AAA".to_owned(), "first".to_owned()),
            ("FIXTURE_KEY".to_owned(), "one".to_owned()),
            ("ZED".to_owned(), "last".to_owned())
        ]
    );
    // Only `alpha`'s keys all match the layered env.
    assert_eq!(
        model.profiles,
        Some(vec![("alpha".to_owned(), true), ("beta".to_owned(), false)])
    );
    assert!(!model.guidelines_enabled);
    assert!(!model.guidelines_workspace);
    assert!(model.chrome);
    assert!(model.guidelines_repo.is_none());
    assert!(
        model.decisions.starts_with("other \u{00B7} "),
        "{}",
        model.decisions
    );
    assert!(!model.decisions.contains("not listed"));
    for selector in [
        "settings-title",
        "settings-rename",
        "settings-color-Peach",
        "settings-profile-alpha",
        "settings-guidelines-all",
        "settings-guidelines-workspace",
        "settings-guidelines-repo-status",
        "settings-edit-guidelines",
        "settings-chrome",
        "settings-decisions",
        "settings-env-remove-ZED",
        "settings-key",
        "settings-value",
        "settings-env-add",
        "settings-close",
    ] {
        assert!(cx.debug_bounds(selector).is_some(), "missing {selector}");
    }
    cx.simulate_keystrokes("escape");
    draw(cx);
    assert!(cx.debug_bounds("settings-card").is_none());
    assert!(cx.read(|cx| f.shell.read(cx).settings_sheet.is_none()));
    // The Close control closes too.
    click(cx, "pstrip-settings");
    click(cx, "settings-close");
    assert!(cx.debug_bounds("settings-card").is_none());
}

#[gpui::test]
fn write_controls_change_nothing_and_show_their_notice(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (f, cx) = fixture(cx, true);
    let before = snapshot(&f.source);
    click(cx, "pstrip-settings");
    let cases = [
        ("settings-color-Blue", "Color"),
        ("settings-profile-beta", "Profile beta"),
        ("settings-env-remove-ZED", "Remove ZED"),
        ("settings-env-add", "Add environment variable"),
        ("settings-guidelines-all", "Guidelines for all workspaces"),
        (
            "settings-guidelines-workspace",
            "Guidelines for this workspace",
        ),
        ("settings-chrome", "Claude in Chrome"),
        ("settings-decisions", "Decisions repo"),
    ];
    for (selector, label) in cases {
        click(cx, selector);
        let expected = format!("{label} \u{00B7} not available in preview");
        assert_eq!(
            notice(&f, cx).as_deref(),
            Some(expected.as_str()),
            "{selector}"
        );
        assert!(cx.debug_bounds("settings-notice").is_some(), "{selector}");
    }
    // Typing a draft is local; Enter would add, so it only shows the notice.
    click(cx, "settings-key");
    cx.simulate_input("NEWKEY");
    cx.simulate_keystrokes("enter");
    draw(cx);
    assert_eq!(
        notice(&f, cx).as_deref(),
        Some("Add environment variable \u{00B7} not available in preview")
    );
    // Rename: the field opens as a draft; submitting writes nothing.
    click(cx, "settings-rename");
    cx.simulate_input("X");
    cx.simulate_keystrokes("enter");
    draw(cx);
    assert_eq!(
        notice(&f, cx).as_deref(),
        Some("Rename \u{00B7} not available in preview")
    );
    let model_name = cx.read(|cx| {
        f.shell
            .read(cx)
            .settings_sheet
            .as_ref()
            .unwrap()
            .read(cx)
            .model()
            .name
            .clone()
    });
    assert_eq!(model_name, "Fixture");
    assert_eq!(
        snapshot(&f.source),
        before,
        "fixture files stay byte-identical"
    );
}

#[gpui::test]
fn edit_guidelines_opens_viewer_when_agent_admits_file(cx: &mut TestAppContext) {
    use crate::chat::agent_fixture::{AgentFixture, STAGE4_FIXTURE_KEYCHAIN_LIBRARY};
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (f, cx) = fixture(cx, true);
    let root = f._root.path();
    let home = root.join("guidelines-home");
    let presentation = root.join("guidelines-presentation");
    for directory in [&home, &presentation] {
        std::fs::create_dir(directory).unwrap();
    }
    crate::stage4_trace_tests::build_library(
        root,
        &root.join(STAGE4_FIXTURE_KEYCHAIN_LIBRARY),
        "stage4_agent_isolation.c",
        &[
            "-Wno-deprecated-declarations",
            "-framework",
            "CoreFoundation",
            "-framework",
            "Security",
        ],
    );
    let agent = AgentFixture::start_for_stage4_audit(&home, &f.source, root, &presentation);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    cx.update(|_, cx| {
        cx.set_global(crate::local_agent::lifecycle::HealthHub::fixture(
            runtime.handle().clone(),
            agent.state_dir.clone(),
        ));
    });
    let path = gitterm_core::guidelines::guidelines_path(&f.source);
    let guidelines = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    click(cx, "pstrip-settings");
    click(cx, "settings-edit-guidelines");
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        cx.executor().advance_clock(Duration::from_millis(40));
        draw(cx);
        if cx.read(|cx| {
            f.shell
                .read(cx)
                .settings_sheet
                .as_ref()
                .unwrap()
                .read(cx)
                .notice()
                .is_some()
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "missing guidelines notice did not arrive"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    cx.read(|cx| {
        assert_eq!(
            f.shell
                .read(cx)
                .settings_sheet
                .as_ref()
                .unwrap()
                .read(cx)
                .notice(),
            Some("Edit guidelines · not available in preview"),
        )
    });
    assert!(!path.exists());
    std::fs::write(&path, guidelines).unwrap();
    let before = snapshot(&f.source);
    cx.simulate_keystrokes("escape");
    click(cx, "pstrip-settings");
    click(cx, "settings-edit-guidelines");
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        cx.executor().advance_clock(Duration::from_millis(40));
        draw(cx);
        let opened = cx.read(|cx| {
            let shell = f.shell.read(cx);
            let workspace = shell.active(cx).workspace.id;
            let content = shell.content.read(cx);
            if let Some(sheet) = &shell.settings_sheet {
                assert!(
                    sheet.read(cx).notice().is_none(),
                    "{:?}",
                    sheet.read(cx).notice()
                );
            }
            let Some(id) = shell.session_viewer_pane(workspace, cx) else {
                return false;
            };
            assert!(content.failure(&id).is_none(), "{:?}", content.failure(&id));
            content
                .document(&id)
                .is_some_and(|document| document.html().contains("fixture guidelines text"))
        });
        if opened {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "guidelines file did not open in the viewer"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(cx.debug_bounds("settings-card").is_none(), "sheet closes");
    assert_eq!(snapshot(&f.source), before);
}

#[gpui::test]
fn edit_guidelines_without_agent_keeps_preview_sheet_and_creates_nothing(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (f, cx) = fixture(cx, false);
    let before = snapshot(&f.source);
    click(cx, "pstrip-settings");
    click(cx, "settings-edit-guidelines");
    cx.read(|cx| {
        let sheet = f.shell.read(cx).settings_sheet.as_ref().unwrap();
        assert_eq!(
            sheet.read(cx).notice(),
            Some("Preview needs the GitTerm agent. Start it from GitTerm.")
        );
    });
    assert!(
        cx.debug_bounds("settings-card").is_some(),
        "sheet stays open"
    );
    assert_eq!(snapshot(&f.source), before);
}

fn settings_agent_roots(root: &Path) -> (PathBuf, PathBuf) {
    use crate::chat::agent_fixture::STAGE4_FIXTURE_KEYCHAIN_LIBRARY;
    let home = root.join("guidelines-home");
    let presentation = root.join("guidelines-presentation");
    for dir in [&home, &presentation] {
        std::fs::create_dir(dir).unwrap();
    }
    crate::stage4_trace_tests::build_library(
        root,
        &root.join(STAGE4_FIXTURE_KEYCHAIN_LIBRARY),
        "stage4_agent_isolation.c",
        &[
            "-Wno-deprecated-declarations",
            "-framework",
            "CoreFoundation",
            "-framework",
            "Security",
        ],
    );
    (home, presentation)
}

#[track_caller]
fn wait_repo_row(
    f: &Fixture,
    cx: &mut VisualTestContext,
    check: impl Fn(&WorkspaceSettingsSheet) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        draw(cx);
        if cx.read(|cx| check(f.shell.read(cx).settings_sheet.as_ref().unwrap().read(cx))) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "unexpected guidelines row: {:?}",
            cx.read(|cx| {
                let sheet = f.shell.read(cx).settings_sheet.as_ref().unwrap().read(cx);
                (
                    sheet.model.guidelines_path.clone(),
                    sheet.model.guidelines_repo.clone(),
                    sheet.guidelines_issue.clone(),
                )
            })
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[gpui::test]
fn guidelines_row_loads_missing_folder_and_recovers_with_sheet_open(cx: &mut TestAppContext) {
    use crate::chat::agent_fixture::AgentFixture;
    use crate::local_agent::lifecycle::HealthHub;
    use gitterm_core::remote::content::UPDATE_AGENT;

    let _test_app = crate::test_app::Cleanup::new(cx);
    let (f, cx) = fixture(cx, true);
    let root = f._root.path();
    let (home, presentation) = settings_agent_roots(root);
    let agent = AgentFixture::start_for_stage4_audit(&home, &f.source, root, &presentation);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let state = agent.state_dir.clone();
    cx.update(|_, cx| cx.set_global(HealthHub::fixture(runtime.handle().clone(), state)));
    let missing = root.join("work");
    std::fs::remove_dir(&missing).unwrap();
    f.shell.update_in(cx, |shell, window, cx| {
        shell.open_settings_sheet(WorkspaceId::fixture(1), window, cx);
        let sheet = shell.settings_sheet.as_ref().unwrap().read(cx);
        assert!(sheet.guidelines_task.is_some());
        assert!(sheet.guidelines_issue.is_none());
        assert!(sheet.model.guidelines_repo.is_none());
    });
    wait_repo_row(&f, cx, |sheet| {
        sheet
            .model
            .guidelines_repo
            .as_ref()
            .is_some_and(|(path, on)| Path::new(path) == missing && *on)
    });
    assert!(cx.debug_bounds("settings-guidelines-repo").is_some());
    click(cx, "settings-guidelines-repo");
    assert_eq!(
        notice(&f, cx).as_deref(),
        Some("Guidelines for this repo · not available in preview")
    );
    drop(agent);
    wait_repo_row(&f, cx, |sheet| {
        sheet.model.guidelines_repo.is_none()
            && sheet.guidelines_issue.as_deref() == Some(crate::preview_launch::NEEDS_AGENT)
    });
    assert!(cx.debug_bounds("settings-guidelines-repo-status").is_some());
    let _replacement =
        AgentFixture::restart_for_stage4_audit(&home, &f.source, root, &presentation);
    wait_repo_row(&f, cx, |sheet| sheet.model.guidelines_repo.is_some());
    assert!(cx.debug_bounds("settings-guidelines-repo-status").is_none());

    f.shell.update_in(cx, |shell, window, cx| {
        shell.close_settings_sheet(window, cx);
    });
    let old_root = root.join("old-agent");
    std::fs::create_dir(&old_root).unwrap();
    let stop = runtime.block_on(crate::local_agent::lifecycle::agent_without_folder_facts(
        &old_root,
    ));
    cx.update(|_, cx| cx.set_global(HealthHub::fixture(runtime.handle().clone(), old_root)));
    click(cx, "pstrip-settings");
    wait_repo_row(&f, cx, |sheet| {
        sheet.guidelines_issue.as_deref() == Some(UPDATE_AGENT)
    });
    assert!(cx.debug_bounds("settings-guidelines-repo").is_none());
    assert!(cx.debug_bounds("settings-guidelines-repo-status").is_some());
    runtime.block_on(stop);
}

fn live_guidelines_fixture(cx: &mut TestAppContext) -> (Fixture, &mut VisualTestContext) {
    use crate::chat::agent_fixture::AgentFixture;
    use crate::local_agent::lifecycle::HealthHub;
    let (root, source) = fixture_source(true);
    let (home, presentation) = settings_agent_roots(root.path());
    let agent = AgentFixture::start_for_stage4_audit(&home, &source, root.path(), &presentation);
    let vault = gitterm_core::remote::stage4_client::MemoryVault::default();
    let live = crate::stage4_live::connect(&agent.state_dir, &source, &presentation, false, &vault)
        .unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let desktop = agent.connect_desktop(&source, &root.path().join("desktop-presentation"));
    cx.update(|cx| {
        cx.set_global(HealthHub::fixture(
            runtime.handle().clone(),
            agent.state_dir.clone(),
        ));
        cx.set_global(live);
        cx.set_global(workspace_config::LiveWorkspaces(desktop.clone()));
    });
    let (mut f, cx) = mount_fixture(cx, root, source, Some((desktop, agent)));
    f._health_runtime = Some(runtime);
    click(cx, "pstrip-settings");
    wait_repo_row(&f, cx, |sheet| sheet.model.guidelines_repo.is_some());
    (f, cx)
}

fn live_fixture(cx: &mut TestAppContext) -> (Fixture, &mut VisualTestContext) {
    let (fixture, cx) = fixture(cx, true);
    let desktop = gitterm_core::desktop_store::DesktopStore::open(&fixture.source).unwrap();
    // Stage 4: the agent (a fake) holds the guidelines and profiles groups.
    let read = |name: &str| -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(fixture.source.join(name)).unwrap()).unwrap()
    };
    let mut groups = serde_json::Map::new();
    groups.insert("guidelines".into(), read("agent-guidelines.json"));
    groups.insert("profiles".into(), read("profiles.json"));
    let settings: gitterm_core::settings::DesktopSettings =
        serde_json::from_value(read("settings.json")).unwrap();
    cx.update(|_, cx| {
        cx.set_global(workspace_config::LiveWorkspaces(desktop));
        crate::stage4_live::fake::install_with(&fixture.source, &settings, groups, cx);
    });
    click(cx, "pstrip-settings");
    (fixture, cx)
}

fn saved(f: &Fixture) -> gitterm_core::workspace_config::WorkspacesFile {
    if let Some((desktop, _)) = &f.catalog {
        return desktop.committed_workspaces().wait().unwrap();
    }
    serde_json::from_slice(&std::fs::read(f.source.join("workspaces.json")).unwrap()).unwrap()
}

fn install_catalog(fixture: &mut Fixture, cx: &mut VisualTestContext) {
    cx.update(|_, cx| {
        cx.remove_global::<workspace_config::LiveWorkspaces>();
    });
    let (agent, desktop) =
        crate::chat::agent_fixture::AgentFixture::desktop(fixture._root.path(), &fixture.source);
    let keys = desktop.repo_keys().unwrap();
    let file = desktop.committed_workspaces().wait().unwrap();
    let home = file.workspaces[0].home_dir();
    let deadline = Instant::now() + Duration::from_secs(10);
    while keys.canonical_path(home).is_none() {
        assert!(Instant::now() < deadline, "home repo key was not published");
        std::thread::sleep(Duration::from_millis(10));
    }
    fixture.shell.update(cx, |shell, cx| {
        cx.set_global(workspace_config::LiveWorkspaces(desktop.clone()));
        shell.watch_repo_paths(cx);
    });
    fixture.catalog = Some((desktop, agent));
    draw(cx);
}

fn catalog_fixture(cx: &mut TestAppContext) -> (Fixture, &mut VisualTestContext) {
    let (mut fixture, cx) = live_fixture(cx);
    install_catalog(&mut fixture, cx);
    (fixture, cx)
}

fn wait_complete(f: &Fixture, cx: &mut VisualTestContext) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        draw(cx);
        if !cx.read(|cx| f.shell.read(cx).owner.read(cx).workspace_save_pending) {
            break;
        }
        assert!(Instant::now() < deadline, "settings save timed out");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_saved(f: &Fixture, cx: &mut VisualTestContext) {
    wait_complete(f, cx);
    assert_eq!(notice(f, cx), None);
}

fn assert_saved(f: &Fixture, expected: &gitterm_core::workspace_config::WorkspacesFile) {
    let wire: serde_json::Value = if f.catalog.is_some() {
        serde_json::to_value(saved(f)).unwrap()
    } else {
        serde_json::from_slice(&std::fs::read(f.source.join("workspaces.json")).unwrap()).unwrap()
    };
    assert_eq!(wire, serde_json::to_value(expected).unwrap());
    assert_eq!(wire["future_document"], serde_json::json!({"keep":1}));
    assert_eq!(
        wire["repos"][0]["future_repo"],
        serde_json::json!({"keep":2})
    );
    assert_eq!(
        wire["workspaces"][0]["future_workspace"],
        serde_json::json!({"keep":3})
    );
    assert_eq!(
        wire["workspaces"][0]["tabs"][0]["future_tab"],
        serde_json::json!({"keep":4})
    );
}

#[gpui::test]
fn live_env_add_remove_and_profile_match_iced_handlers(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (f, cx) = catalog_fixture(cx);
    let untouched_settings = std::fs::read(f.source.join("settings.json")).unwrap();
    let mut expected = saved(&f);
    expected.normalize_repos();
    // Iced WorkspaceSettingsEnvAdd trims both inputs, updating existing overrides.
    let sheet = cx.read(|cx| f.shell.read(cx).settings_sheet.clone().unwrap());
    sheet.update_in(cx, |sheet, window, cx| {
        sheet
            .key
            .update(cx, |input, cx| input.set_value(" AAA ", window, cx));
        sheet
            .value
            .update(cx, |input, cx| input.set_value(" edited ", window, cx));
    });
    click(cx, "settings-env-add");
    wait_saved(&f, cx);
    expected.workspaces[0]
        .env_overrides
        .insert("AAA".into(), "edited".into());
    expected.workspaces[0].env = gitterm_core::workspace_config::layered_env(
        &expected.repos[0].env,
        &expected.workspaces[0].env_overrides,
    );
    assert_saved(&f, &expected);
    sheet.read_with(cx, |sheet, cx| {
        assert!(sheet.key.read(cx).value().is_empty());
        assert!(sheet.value.read(cx).value().is_empty());
    });
    // Add to the shared home repo via Enter, then remove from it.
    sheet.update_in(cx, |sheet, window, cx| {
        sheet
            .key
            .update(cx, |input, cx| input.set_value(" NEW ", window, cx));
        sheet
            .value
            .update(cx, |input, cx| input.set_value(" value ", window, cx));
        sheet.key.update(cx, |input, cx| input.focus(window, cx));
    });
    cx.simulate_keystrokes("enter");
    wait_saved(&f, cx);
    expected.repos[0].env.insert("NEW".into(), "value".into());
    expected.workspaces[0]
        .env
        .insert("NEW".into(), "value".into());
    assert_saved(&f, &expected);
    click(cx, "settings-env-remove-NEW");
    wait_saved(&f, cx);
    expected.repos[0].env.remove("NEW");
    expected.workspaces[0].env.remove("NEW");
    assert_saved(&f, &expected);
    click(cx, "settings-env-remove-AAA");
    wait_saved(&f, cx);
    expected.workspaces[0].env_overrides.clear();
    expected.workspaces[0].env.remove("AAA");
    assert_saved(&f, &expected);
    // Iced WorkspaceSettingsApplyProfile replaces the home env, clearing overrides.
    click(cx, "settings-profile-beta");
    wait_saved(&f, cx);
    expected.repos[0].env = std::collections::HashMap::from([("OTHER".into(), "x".into())]);
    expected.workspaces[0].env = expected.repos[0].env.clone();
    assert_saved(&f, &expected);
    assert_eq!(
        std::fs::read(f.source.join("settings.json")).unwrap(),
        untouched_settings
    );
}

#[gpui::test]
fn live_guidelines_all_workspace_and_repo_match_iced_handlers(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (f, cx) = live_guidelines_fixture(cx);
    let before = std::fs::read(f.source.join("workspaces.json")).unwrap();
    let mut expected = saved(&f);
    click(cx, "settings-guidelines-all");
    wait_saved(&f, cx);
    assert_eq!(
        std::fs::read(f.source.join("workspaces.json")).unwrap(),
        before
    );
    // Stage 4: the agent's `guidelines` group, never agent-guidelines.json.
    let path = f.source.join("agent-guidelines.json");
    let file = std::fs::read(&path).unwrap();
    let held = gitterm_core::guidelines::load_settings(&f.source);
    assert!(held.enabled && held.off_repos.is_empty());
    click(cx, "settings-guidelines-workspace");
    wait_saved(&f, cx);
    expected.workspaces[0].guidelines_off = false;
    assert_saved(&f, &expected);
    let workspaces_before_repo = std::fs::read(f.source.join("workspaces.json")).unwrap();
    wait_repo_row(&f, cx, |sheet| sheet.model.guidelines_repo.is_some());
    click(cx, "settings-guidelines-repo");
    wait_saved(&f, cx);
    let mut iced = gitterm_core::guidelines::GuidelinesSettings::default();
    iced.set_repo_off(Path::new(&expected.workspaces[0].tabs[0].dir), true);
    assert_eq!(
        gitterm_core::guidelines::load_settings(&f.source).off_repos,
        iced.off_repos
    );
    assert_eq!(std::fs::read(&path).unwrap(), file);
    assert_eq!(
        std::fs::read(f.source.join("workspaces.json")).unwrap(),
        workspaces_before_repo
    );
    wait_repo_row(&f, cx, |sheet| sheet.model.guidelines_repo.is_some());
    click(cx, "settings-guidelines-repo");
    wait_saved(&f, cx);
    assert!(
        gitterm_core::guidelines::load_settings(&f.source)
            .off_repos
            .is_empty()
    );
}

#[gpui::test]
fn live_chrome_matches_iced_claude_in_chrome_toggled(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (f, cx) = live_fixture(cx);
    let mut expected = saved(&f);
    click(cx, "settings-chrome");
    wait_saved(&f, cx);
    expected.workspaces[0].claude_in_chrome = false;
    assert_saved(&f, &expected);
    click(cx, "settings-chrome");
    wait_saved(&f, cx);
    expected.workspaces[0].claude_in_chrome = true;
    assert_saved(&f, &expected);
}

#[gpui::test]
fn live_decisions_repo_matches_iced_decisions_repo_picked(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (f, cx) = live_fixture(cx);
    let mut expected = saved(&f);
    let sheet = cx.read(|cx| f.shell.read(cx).settings_sheet.clone().unwrap());
    sheet.update(cx, |sheet, cx| {
        sheet.decisions.update(cx, |_, cx| {
            cx.emit(gpui_component::select::SelectEvent::<
                Vec<super::DecisionsChoice>,
            >::Confirm(Some(Some(
                expected.workspaces[0].dir.clone(),
            ))))
        });
    });
    wait_saved(&f, cx);
    expected.workspaces[0].decisions_repo = Some(expected.workspaces[0].dir.clone());
    assert_saved(&f, &expected);
    sheet.update(cx, |sheet, cx| {
        sheet.decisions.update(cx, |_, cx| {
            cx.emit(gpui_component::select::SelectEvent::<
                Vec<super::DecisionsChoice>,
            >::Confirm(Some(None)))
        });
    });
    wait_saved(&f, cx);
    expected.workspaces[0].decisions_repo = None;
    assert_saved(&f, &expected);
}

#[gpui::test]
fn live_color_matches_iced_workspace_settings_color_change(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (f, cx) = live_fixture(cx);
    let mut expected = saved(&f);
    let untouched = std::fs::read(f.source.join("agent-guidelines.json")).unwrap();
    click(cx, "settings-color-Blue");
    wait_saved(&f, cx);
    expected.workspaces[0].color = gitterm_core::settings::WorkspaceColor::Blue;
    assert_saved(&f, &expected);
    let before = std::fs::read(f.source.join("workspaces.json")).unwrap();
    click(cx, "settings-color-Blue");
    wait_saved(&f, cx);
    assert_eq!(
        std::fs::read(f.source.join("workspaces.json")).unwrap(),
        before
    );
    assert_eq!(
        std::fs::read(f.source.join("agent-guidelines.json")).unwrap(),
        untouched
    );
}

#[gpui::test]
fn live_failed_save_keeps_sheet_and_owner_at_acknowledged_settings(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt;
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (f, cx) = live_fixture(cx);
    let path = f.source.join("workspaces.json");
    let before = std::fs::read(&path).unwrap();
    std::fs::set_permissions(&f.source, std::fs::Permissions::from_mode(0o555)).unwrap();
    click(cx, "settings-chrome");
    wait_complete(&f, cx);
    std::fs::set_permissions(&f.source, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(notice(&f, cx).unwrap().contains("workspaces.json"));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    cx.read(|cx| {
        let shell = f.shell.read(cx);
        assert!(shell.settings_sheet.as_ref().unwrap().read(cx).model.chrome);
        assert!(
            shell
                .owner
                .read(cx)
                .iced_workspace(WorkspaceId::fixture(1))
                .unwrap()
                .claude_in_chrome
        );
    });
}

#[gpui::test]
fn live_guidelines_repo_follows_current_session_and_survives_model_refresh(
    cx: &mut TestAppContext,
) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (f, cx) = live_guidelines_fixture(cx);
    let expected = saved(&f);
    let repo_b = gitterm_core::guidelines::repo_key(Path::new(&expected.workspaces[0].repos[1]));
    f.shell.update_in(cx, |shell, window, cx| {
        shell.close_settings_sheet(window, cx);
        let session = shell.active(cx).sessions[1].id;
        shell.select_session_id(session, window, cx);
        assert_eq!(
            shell
                .owner
                .read(cx)
                .iced_workspace(WorkspaceId::fixture(1))
                .unwrap()
                .active_tab,
            expected.workspaces[0].active_tab
        );
        shell.open_settings_sheet(WorkspaceId::fixture(1), window, cx);
    });
    draw(cx);
    // An unrelated save rebuilds the model too: it must still use B.
    click(cx, "settings-chrome");
    wait_saved(&f, cx);
    wait_repo_row(&f, cx, |sheet| sheet.model.guidelines_repo.is_some());
    cx.read(|cx| {
        let sheet = f.shell.read(cx).settings_sheet.as_ref().unwrap().read(cx);
        assert_eq!(
            sheet.model.guidelines_repo.as_ref().unwrap().0,
            repo_b.display().to_string()
        );
    });
    click(cx, "settings-guidelines-repo");
    wait_saved(&f, cx);
    assert_eq!(
        gitterm_core::guidelines::load_settings(&f.source).off_repos,
        vec![repo_b]
    );
}

fn set_env_draft(f: &Fixture, cx: &mut VisualTestContext, key: &str, value: &str) {
    let sheet = cx.read(|cx| f.shell.read(cx).settings_sheet.clone().unwrap());
    sheet.update_in(cx, |sheet, window, cx| {
        sheet
            .key
            .update(cx, |input, cx| input.set_value(key.to_owned(), window, cx));
        sheet.value.update(cx, |input, cx| {
            input.set_value(value.to_owned(), window, cx)
        });
        sheet.key.update(cx, |input, cx| input.focus(window, cx));
    });
    draw(cx);
}

fn assert_env_draft(f: &Fixture, cx: &mut VisualTestContext, key: &str, value: &str) {
    cx.read(|cx| {
        let sheet = f.shell.read(cx).settings_sheet.as_ref().unwrap().read(cx);
        assert_eq!(sheet.key.read(cx).value().as_ref(), key);
        assert_eq!(sheet.value.read(cx).value().as_ref(), value);
    });
}

#[gpui::test]
fn live_failed_env_add_retains_draft_for_successful_retry(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (mut f, cx) = live_fixture(cx);
    set_env_draft(&f, cx, " NEW ", " value ");
    let before = std::fs::read(f.source.join("workspaces.json")).unwrap();
    click(cx, "settings-env-add");
    wait_complete(&f, cx);
    assert_eq!(
        notice(&f, cx).as_deref(),
        Some("The owning agent has not published this repo's settings")
    );
    assert_eq!(
        std::fs::read(f.source.join("workspaces.json")).unwrap(),
        before
    );
    assert_env_draft(&f, cx, " NEW ", " value ");
    install_catalog(&mut f, cx);
    click(cx, "settings-env-add");
    wait_saved(&f, cx);
    assert_env_draft(&f, cx, "", "");
    assert_eq!(saved(&f).workspaces[0].env["NEW"], "value");
}

#[gpui::test]
fn live_pending_save_visibly_disables_writes_and_preserves_env_draft(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (f, cx) = live_guidelines_fixture(cx);
    set_env_draft(&f, cx, "NEW", "value");
    // Model an in-flight owner save (including saves started outside the sheet).
    // Its blocking receipt must not run on GPUI's deterministic test executor.
    f.shell.update(cx, |shell, cx| {
        shell.owner.update(cx, |owner, cx| {
            owner.begin_workspace_save();
            cx.notify();
        })
    });
    draw(cx);
    assert!(cx.debug_bounds("settings-saving").is_some());
    for selector in [
        "settings-guidelines-all",
        "settings-guidelines-workspace",
        "settings-guidelines-repo",
        "settings-chrome",
        "settings-color-Blue",
        "settings-profile-beta",
        "settings-env-remove-ZED",
        "settings-env-add",
        "settings-rename",
        "settings-decisions",
    ] {
        click(cx, selector);
    }
    cx.simulate_keystrokes("enter");
    draw(cx);
    assert_env_draft(&f, cx, "NEW", "value");
    cx.read(|cx| {
        let sheet = f.shell.read(cx).settings_sheet.as_ref().unwrap().read(cx);
        assert!(sheet.save_pending);
        assert!(sheet.rename.is_none());
        assert_eq!(
            sheet.model.color,
            gitterm_core::settings::WorkspaceColor::Peach
        );
    });
    f.shell.update(cx, |shell, cx| {
        shell.owner.update(cx, |owner, cx| {
            owner.workspace_save_pending = false;
            cx.notify();
        })
    });
    draw(cx);
    assert!(cx.debug_bounds("settings-saving").is_none());
    click(cx, "settings-chrome");
    wait_saved(&f, cx);
    let actual = saved(&f);
    assert!(!actual.workspaces[0].claude_in_chrome);
    assert!(actual.workspaces[0].guidelines_off);
    assert!(!actual.workspaces[0].env.contains_key("NEW"));
    assert!(actual.workspaces[0].env.contains_key("ZED"));
    assert!(!gitterm_core::guidelines::load_settings(&f.source).enabled);
    // The same controls work after acknowledgement.
    click(cx, "settings-guidelines-all");
    wait_saved(&f, cx);
    click(cx, "settings-env-add");
    wait_saved(&f, cx);
    assert_eq!(saved(&f).workspaces[0].env["NEW"], "value");
    assert_env_draft(&f, cx, "", "");
}

#[gpui::test]
fn live_env_add_acknowledgement_preserves_a_newer_draft(cx: &mut TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let (f, cx) = catalog_fixture(cx);
    set_env_draft(&f, cx, "FIRST", "one");
    // Start the real save and edit the draft before yielding to the executor.
    f.shell.update_in(cx, |shell, window, cx| {
        shell.save_sheet_edit(
            WorkspaceId::fixture(1),
            super::Edit::Env(super::EnvEdit::Set {
                key: "FIRST".into(),
                value: Some("one".into()),
            }),
            window,
            cx,
        );
        let sheet = shell.settings_sheet.clone().unwrap();
        sheet.update(cx, |sheet, cx| {
            assert_eq!(sheet.key.read(cx).value().as_ref(), "FIRST");
            sheet
                .key
                .update(cx, |input, cx| input.set_value("SECOND", window, cx));
            sheet
                .value
                .update(cx, |input, cx| input.set_value("two", window, cx));
        });
    });
    wait_saved(&f, cx);
    assert_env_draft(&f, cx, "SECOND", "two");
    assert_eq!(saved(&f).workspaces[0].env["FIRST"], "one");
    click(cx, "settings-env-add");
    wait_saved(&f, cx);
    assert_eq!(saved(&f).workspaces[0].env["SECOND"], "two");
    assert_env_draft(&f, cx, "", "");
}
