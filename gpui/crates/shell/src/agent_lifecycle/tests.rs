use super::*;
use crate::os_activation::{Installation, Job};
use gitterm_core::remote::protocol::v6 as pb;
use row::{APP_OLDER, Environment};
use std::path::PathBuf;

fn environment() -> Environment {
    let installation = Installation::new(PathBuf::from("/fixture"));
    Environment {
        root: installation.root(),
        installation: Some(installation),
        app: Some("/fixture/Fixture App.app".into()),
        build: Some("6.0.0+2.fixture"),
    }
}

fn states(env: &Environment, mode: Mode) -> Vec<(&'static str, Row)> {
    use pb::LifecycleState::*;
    let mut rows = vec![
        ("not-installed", env.not_installed(mode)),
        ("stopped", env.stopped(mode, Job::Stopped)),
        ("crash-loop", env.stopped(mode, Job::CrashLoop(78))),
        (
            "invalid-plist",
            env.plist_failed(
                mode,
                "The agent's launchd file has been changed. Run the installer to repair it.",
            ),
        ),
        ("starting-agent", Row::new("Starting the agent…")),
        ("authentication", env.authentication(mode)),
        ("agent-older", env.older(mode)),
        ("app-older", Row::new(APP_OLDER)),
        (
            "failed-package",
            env.failed_package("6.0.0+2.fixture", "Fixture candidate exited"),
        ),
    ];
    for (name, state) in [
        ("pending", UpdatePending),
        ("draining", Draining),
        ("activating", Activating),
        ("starting-updated-agent", Starting),
        ("restoring", Restoring),
        ("ready", Ready),
    ] {
        rows.push((
            name,
            env.health(
                mode,
                &pb::AgentHealth {
                    agent_version: "6.0.0+1.fixture".into(),
                    state: state.into(),
                    activity: Some(pb::AgentActivity {
                        workers: 2,
                        chats_busy: 1,
                        ..Default::default()
                    }),
                    pending_update: Some(pb::AgentUpdateReceipt {
                        request_id: "fixture-update".into(),
                        to_version: "6.0.0+2.fixture".into(),
                        blocked_by: vec!["workers".into(), "chats_busy".into()],
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ),
        ));
    }
    for (name, code) in [
        ("guard-before-drain", "guard_unavailable"),
        ("guard-during-startup", "guard_unavailable_at_startup"),
        ("restore-failed", "restore_failed"),
    ] {
        rows.push((
            name,
            env.update_error(
                mode,
                &pb::AgentUpdateError {
                    code: code.into(),
                    detail: "Fixture supervisor could not finish the request".into(),
                    ..Default::default()
                },
            )
            .unwrap(),
        ));
    }
    for (name, state) in [
        ("remote-waiting", pb::RemoteAccessState::WaitingForAddress),
        ("remote-bind-failed", pb::RemoteAccessState::BindFailed),
    ] {
        rows.push((
            name,
            env.health(
                mode,
                &pb::AgentHealth {
                    agent_version: "6.0.0+1.fixture".into(),
                    state: Ready.into(),
                    remote_access: Some(pb::RemoteAccessStatus {
                        state: state.into(),
                        address: "192.0.2.24:48291".into(),
                        os_error: "Address already in use".into(),
                    }),
                    ..Default::default()
                },
            ),
        ));
    }
    rows.push(("preview-down", env.preview_down()));
    rows
}

#[test]
fn lifecycle_states() {
    let rows = states(&environment(), Mode::Live);
    let get = |name| &rows.iter().find(|(key, _)| *key == name).unwrap().1;
    assert_eq!(get("stopped").message, "The agent isn't running.");
    assert_eq!(get("stopped").actions[0].label(), "Start agent");
    assert_eq!(
        get("crash-loop").detail.as_deref(),
        Some("Last exit code 78.")
    );
    assert_eq!(
        get("crash-loop")
            .actions
            .iter()
            .map(Action::label)
            .collect::<Vec<_>>(),
        ["Show agent log", "Copy rollback command"]
    );
    assert!(matches!(
        &get("crash-loop").actions[1],
        Action::Copy(_, command)
            if command.ends_with("/Contents/MacOS/gitterm-v6-agent\" rollback-installed")
    ));
    assert_eq!(
        get("pending").message,
        "Update to 6.0.0+2.fixture waits for 2 workers and 1 busy chat."
    );
    assert_eq!(
        get("pending")
            .actions
            .iter()
            .map(Action::label)
            .collect::<Vec<_>>(),
        ["Update now", "Cancel"]
    );
    assert_eq!(get("draining").actions[0].label(), "Cancel");
    let install = "\"/fixture/Fixture App.app/Contents/MacOS/gitterm-v6-agent\" update --package \"/fixture/Fixture App.app\"";
    assert_eq!(
        get("agent-older").actions,
        [
            Action::Copy("Copy install command", install.into()),
            Action::Copy(
                "Copy command that ends open terminals",
                format!("{install} --restart-agent")
            ),
        ]
    );
    assert_eq!(
        get("invalid-plist")
            .actions
            .iter()
            .map(Action::label)
            .collect::<Vec<_>>(),
        ["Show agent log", "Copy install command"]
    );
    assert_eq!(
        get("remote-waiting").detail.as_deref(),
        Some("Remote access is waiting for this Mac's network address (192.0.2.24:48291).")
    );
    let mut env = environment();
    let path = "/fixture/Fixture \"quote\" '$HOME' !again.app";
    env.app = Some(path.into());
    let Action::Copy(_, command) = &env.older(Mode::Live).actions[0] else {
        panic!("an older agent offers an installer command");
    };
    assert_eq!(
        shell_words::split(command).unwrap(),
        [
            format!("{path}/Contents/MacOS/gitterm-v6-agent"),
            "update".into(),
            "--package".into(),
            path.into(),
        ]
    );
}

#[test]
fn preview_never_touches_live_job() {
    let env = environment();
    assert!(!env.mutable(Mode::Preview));
    for (_, row) in states(&env, Mode::Preview) {
        assert!(
            !row.actions
                .iter()
                .any(|action| matches!(action, Action::Run(..)))
        );
    }
}

#[test]
#[ignore = "generates light and dark offscreen Metal renders in a caller-supplied directory"]
fn render_agent_lifecycle_offscreen() {
    use gpui::{HeadlessAppContext, IntoElement, size};

    let output = PathBuf::from(std::env::var_os("GITTERM_LIFECYCLE_RENDER_DIR").unwrap());
    std::fs::create_dir_all(&output).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut cx = HeadlessAppContext::with_platform(
        Arc::new(gpui_apple::AppleTextSystem::new()),
        Arc::new(()),
        || {
            Ok(Some(Box::new(
                gpui_apple::metal_renderer::MetalHeadlessRenderer::new()?,
            )))
        },
    );
    cx.update(gpui_component::init);
    let health = cx.update(|cx| HealthFixture::install(&runtime, cx));
    let fixture_root = tempfile::tempdir().unwrap();
    struct Settings(Entity<HealthPanel>);
    impl Render for Settings {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let palette = crate::theme::Palette::current(cx);
            div()
                .size_full()
                .px(px(18.))
                .py(px(16.))
                .bg(rgb(palette.mantle))
                .child(self.0.clone())
        }
    }
    let capture = |cx: &mut HeadlessAppContext, window, file: &str| {
        cx.update_window(window, |_, window, cx| window.draw(cx).clear(cx))
            .unwrap();
        cx.capture_screenshot(window)
            .unwrap()
            .save(output.join(file))
            .unwrap();
        cx.update_window(window, |_, window, _| window.remove_window())
            .unwrap();
    };
    for (theme, dark) in [("light", false), ("dark", true)] {
        cx.update(|cx| crate::theme::apply(dark, None, cx));
        for (name, row) in states(&environment(), Mode::Live) {
            cx.update(|cx| health.0.update(cx, |health, _| health.row = row));
            let window = cx
                .open_window(size(px(560.), px(156.)), |_, cx| {
                    let panel = health_panel(cx, true).unwrap();
                    cx.new(|_| Settings(panel))
                })
                .unwrap();
            capture(&mut cx, window.into(), &format!("{theme}-{name}.png"));
        }
        cx.update(|cx| health.stopped(cx));
        let window = cx
            .open_window(size(px(950.), px(590.)), |window, cx| {
                cx.new(|cx| {
                    let shell = crate::Shell::new(
                        std::rc::Rc::new(crate::data::SampleData),
                        fixture_root.path(),
                        window,
                        cx,
                    )
                    .unwrap();
                    for workspace in &shell.workspaces {
                        for pane in workspace.panes.values() {
                            pane.update(cx, |pane, _| {
                                if pane.terminal_cwd.is_some() {
                                    pane.terminal_cwd = Some("/fixture/workspace".into());
                                }
                            });
                        }
                    }
                    shell
                })
            })
            .unwrap();
        capture(
            &mut cx,
            window.into(),
            &format!("{theme}-main-window-banner.png"),
        );
        for (name, view) in [
            ("moving-workspaces", 0),
            ("moving-settings", 1),
            ("automatic-detection", 2),
        ] {
            let window = cx.update(|cx| {
                let before = cx.windows();
                let source = PathBuf::from("/fixture/workspaces");
                let catalog_wait = crate::live_catalog_startup::Waiting {
                    message: "The fixture agent connection was refused.".into(),
                    inactive: false,
                    unavailable: true,
                };
                cx.set_global(crate::startup_retry::RestartChain(Some(
                    output.join("unused-fixture-marker"),
                )));
                health.0.update(cx, |health, _| {
                    health.row = environment().stopped(Mode::Startup, Job::Stopped)
                });
                match view {
                    0 => {
                        crate::live_catalog_startup::show_window(source, catalog_wait, cx).unwrap()
                    }
                    1 => crate::stage4_live::show_window(
                        source,
                        crate::stage4_live::ConnectError::AgentUnavailable(
                            "The fixture agent connection was refused.".into(),
                        ),
                        cx,
                    )
                    .unwrap(),
                    _ => crate::live_catalog_startup::show_detection_window(
                        source,
                        crate::StartupWait::Catalog(catalog_wait),
                        |_, _| unreachable!(),
                        cx,
                    )
                    .unwrap(),
                }
                cx.windows()
                    .into_iter()
                    .find(|window| !before.contains(window))
                    .unwrap()
            });
            capture(&mut cx, window, &format!("{theme}-{name}.png"));
        }
    }
}

#[test]
#[ignore = "renders the Preview lifecycle panel via offscreen Metal"]
fn render_preview_panels_offscreen() {
    use gpui::{HeadlessAppContext, IntoElement, size};

    let output = PathBuf::from(std::env::var_os("GITTERM_PREVIEW_RENDER_DIR").unwrap());
    std::fs::create_dir_all(&output).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut cx = HeadlessAppContext::with_platform(
        Arc::new(gpui_apple::AppleTextSystem::new()),
        Arc::new(()),
        || {
            Ok(Some(Box::new(
                gpui_apple::metal_renderer::MetalHeadlessRenderer::new()?,
            )))
        },
    );
    cx.update(gpui_component::init);
    let health = cx.update(|cx| {
        let fixture = HealthFixture::install(&runtime, cx);
        HealthHub::mount(Mode::Preview, cx);
        fixture
    });
    struct Settings(Entity<HealthPanel>);
    impl Render for Settings {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let palette = crate::theme::Palette::current(cx);
            div()
                .size_full()
                .px(px(18.))
                .py(px(16.))
                .bg(rgb(palette.mantle))
                .child(self.0.clone())
        }
    }
    let env = environment();
    let ready_row = |preview_agents| {
        env.health(
            Mode::Preview,
            &pb::AgentHealth {
                state: pb::LifecycleState::Ready.into(),
                agent_version: "6.0.0".into(),
                activity: Some(pb::AgentActivity {
                    preview_agents,
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
    };
    for (theme, dark) in [("light", false), ("dark", true)] {
        cx.update(|cx| crate::theme::apply(dark, None, cx));
        for (state, row, supervised) in [
            ("supervised", ready_row(1), Some(true)),
            ("stopped", ready_row(0), None),
            (
                "compatibility-old",
                Row::new("Installed GitTerm agent reachable").detail("Agent version 6.0.0"),
                Some(false),
            ),
            (
                "compatibility-absent",
                Row::new("The GitTerm agent isn't installed on this Mac."),
                Some(false),
            ),
            ("installed-down", env.preview_down(), None),
        ] {
            let running = cx.update(|cx| {
                health.change(row, cx);
                supervised.map(|supervised| {
                    cx.global::<HealthHub>()
                        .preview_launcher()
                        .running(supervised)
                })
            });
            let window = cx
                .open_window(size(px(820.), px(160.)), |_, cx| {
                    let panel = health_panel(cx, true).unwrap();
                    cx.new(|_| Settings(panel))
                })
                .unwrap();
            cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
            cx.capture_screenshot(window.into())
                .unwrap()
                .save(output.join(format!("{theme}-{state}.png")))
                .unwrap();
            cx.update_window(window.into(), |_, window, _| window.remove_window())
                .unwrap();
            drop(running);
        }
    }
}

fn update_now_row(activity: Option<pb::AgentActivity>) -> Row {
    let mut row = environment().health(
        Mode::Live,
        &pb::AgentHealth {
            state: pb::LifecycleState::UpdatePending.into(),
            pending_update: Some(pb::AgentUpdateReceipt {
                request_id: "fixture-update".into(),
                to_version: "6.0.0+2.fixture".into(),
                blocked_by: vec!["terminals".into(), "workers".into()],
                ..Default::default()
            }),
            activity,
            ..Default::default()
        },
    );
    row.update_offer = row::UpdateOffer {
        activity,
        checks_activity: true,
    };
    row
}

#[gpui::test]
fn update_now_checks_the_current_activity_and_cancel_sends_nothing(cx: &mut gpui::TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let (commands, mut requests) = mpsc::channel(1);
    let initial = pb::AgentActivity {
        terminals: 3,
        workers: 1,
        ..Default::default()
    };
    let health = cx.update(|cx| {
        gpui_component::init(cx);
        let health = HealthFixture::install(&runtime, cx);
        health.0.update(cx, |health, _| health.commands = commands);
        health.change(update_now_row(Some(initial)), cx);
        health
    });
    let (_, cx) = cx.add_window_view(|window, cx| {
        let panel = health_panel(cx, true).unwrap();
        gpui_component::Root::new(panel, window, cx)
    });
    let draw = |cx: &mut gpui::VisualTestContext| {
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
    };
    let click = |cx: &mut gpui::VisualTestContext, name| {
        draw(cx);
        let bounds = cx
            .debug_bounds(name)
            .unwrap_or_else(|| panic!("missing {name}"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        draw(cx);
    };
    click(cx, "Update now");
    assert!(requests.try_recv().is_err());
    click(cx, "cancel-update-now");
    assert!(requests.try_recv().is_err());
    assert!(cx.debug_bounds("confirm-update-now").is_none());

    click(cx, "Update now");
    let latest = pb::AgentActivity {
        terminals: 4,
        ..initial
    };
    cx.update(|_, cx| health.change(update_now_row(Some(latest)), cx));
    click(cx, "confirm-update-now");
    assert!(requests.try_recv().is_err());
    assert!(cx.debug_bounds("update-activity-changed").is_some());
    cx.update(|window, cx| window.close_dialog(cx));
    click(cx, "Update now");
    cx.update(|_, cx| health.change(update_now_row(Some(initial)), cx));
    click(cx, "confirm-update-now");
    assert_eq!(
        requests.try_recv().unwrap(),
        connection::Command::ConfirmUpdateNow(
            "fixture-update".into(),
            update_now_row(Some(latest)).update_offer
        ),
    );

    click(cx, "Update now");
    cx.update(|_, cx| health.change(Row::new("Update no longer offered"), cx));
    click(cx, "confirm-update-now");
    assert!(requests.try_recv().is_err());
    assert!(cx.debug_bounds("update-activity-changed").is_some());
    cx.update(|window, cx| window.close_dialog(cx));

    let mut legacy = update_now_row(Some(initial));
    legacy.update_offer.checks_activity = false;
    cx.update(|_, cx| health.change(legacy.clone(), cx));
    click(cx, "Update now");
    assert!(requests.try_recv().is_err());
    click(cx, "confirm-update-now");
    assert_eq!(
        requests.try_recv().unwrap(),
        connection::Command::ConfirmUpdateNow("fixture-update".into(), legacy.update_offer),
    );

    cx.update(|_, cx| health.change(update_now_row(None), cx));
    click(cx, "Update now");
    assert!(requests.try_recv().is_err());
    click(cx, "confirm-update-now");
    assert_eq!(
        requests.try_recv().unwrap(),
        connection::Command::ConfirmUpdateNow(
            "fixture-update".into(),
            update_now_row(None).update_offer
        ),
    );

    let idle = update_now_row(Some(pb::AgentActivity::default()));
    cx.update(|_, cx| health.change(idle.clone(), cx));
    click(cx, "Update now");
    assert!(cx.debug_bounds("confirm-update-now").is_none());
    assert_eq!(
        requests.try_recv().unwrap(),
        connection::Command::ConfirmUpdateNow("fixture-update".into(), idle.update_offer),
    );
}

#[test]
#[ignore = "renders the Update now confirmation offscreen"]
fn render_update_confirmation_offscreen() {
    use gpui::{HeadlessAppContext, size};

    let output = PathBuf::from(std::env::var_os("GITTERM_LIFECYCLE_RENDER_DIR").unwrap());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut cx = HeadlessAppContext::with_platform(
        Arc::new(gpui_apple::AppleTextSystem::new()),
        Arc::new(()),
        || {
            Ok(Some(Box::new(
                gpui_apple::metal_renderer::MetalHeadlessRenderer::new()?,
            )))
        },
    );
    cx.update(gpui_component::init);
    let health = cx.update(|cx| HealthFixture::install(&runtime, cx));
    let busy = Some(pb::AgentActivity {
        terminals: 3,
        workers: 1,
        ..Default::default()
    });
    for (theme, dark) in [("light", false), ("dark", true)] {
        cx.update(|cx| crate::theme::apply(dark, None, cx));
        for (state, activity) in [("busy", busy), ("unknown", None), ("changed", busy)] {
            let mut row = update_now_row(activity);
            row.update_offer.checks_activity = false;
            cx.update(|cx| health.change(row.clone(), cx));
            let window = cx
                .open_window(size(px(620.), px(300.)), |window, cx| {
                    let panel = health_panel(cx, true).unwrap();
                    cx.new(|cx| gpui_component::Root::new(panel, window, cx))
                })
                .unwrap();
            cx.update_window(window.into(), |_, window, cx| {
                let (id, confirmed) = if state == "changed" {
                    ("expired-offer", Some(row.update_offer))
                } else {
                    ("fixture-update", None)
                };
                request_update_now(&health.0.downgrade(), id, confirmed, window, cx);
                window.draw(cx).clear(cx);
            })
            .unwrap();
            cx.capture_screenshot(window.into())
                .unwrap()
                .save(output.join(format!("{theme}-{state}.png")))
                .unwrap();
            cx.update_window(window.into(), |_, window, _| window.remove_window())
                .unwrap();
        }
    }
}
