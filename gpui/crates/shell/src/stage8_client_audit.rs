//! Process-side check. The Stage 4 subprocess harness supplies an isolated
//! agent, a test platform for URL opens, and a syscall tracer on the client.
use super::*;

pub(super) const SCENARIO: &str = "stage8-client";
const NO_AGENT: &str = "stage8-no-agent";
const OPEN_TASKS: &str = "stage8-no-agent-open-tasks";
const SAFE_MODE: &str = "stage8-safe-mode";
const FIXTURE_TEXT: &str = "Stage 8 audit";

#[test]
fn client_process_and_file_audit() {
    run_audit(SCENARIO);
}

#[test]
fn client_starts_and_quits_without_an_agent() {
    run_audit(NO_AGENT);
}

#[test]
fn preview_tasks_without_agent_is_read_only() {
    run_audit(OPEN_TASKS);
}

#[test]
fn safe_mode_mount_without_agent_is_read_only() {
    run_audit(SAFE_MODE);
}

pub(super) fn without_agent(scenario: &str) -> bool {
    matches!(scenario, NO_AGENT | OPEN_TASKS | SAFE_MODE)
}

pub(super) fn exercise_without_agent(roots: &Roots, scenario: &str) {
    assert!(!roots.agent.exists());
    let cx = TestAppContext::single();
    cx.background_executor.allow_parking();
    trace_toggle(true);
    let marker = roots.gpui.join("startup-launch");
    let safe = scenario == SAFE_MODE;
    let shutdown = cx.update(|cx| {
        gpui_kit::init(cx);
        open_shell(
            None,
            Vec::new(),
            false,
            Instant::now(),
            (
                safe_mode::SafeMode(safe),
                safe_mode::LaunchMarker::begin(marker.clone()).unwrap(),
            ),
            |_| {},
            cx,
        )
        .unwrap()
    });
    cx.run_until_parked();
    assert!(marker.exists());
    assert_eq!(cx.read(safe_mode::active), safe);
    let shell = cx.update(|cx| {
        let [window] = cx.windows().try_into().expect("one Preview window");
        let window = window.downcast::<Root>().expect("Preview shell mounted");
        window
            .update(cx, |root, _, cx| {
                crate::dictation::shell_from_root(root.view(), cx)
            })
            .unwrap()
    });
    wait_for("Preview task route probe to finish without a child", || {
        cx.run_until_parked();
        !cx.read(|cx| {
            cx.global::<crate::task_host::GpuiTaskHost>()
                .0
                .read(cx)
                .preview_attempt_pending()
        })
    });
    if scenario == OPEN_TASKS {
        phase("explicit Preview Tasks");
        cx.update(|cx| shell.update(cx, |shell, cx| shell.show_task_rail(cx)));
        wait_for("the read-only Preview Tasks notice", || {
            cx.run_until_parked();
            cx.read(|cx| {
                cx.global::<crate::task_host::GpuiTaskHost>()
                    .0
                    .read(cx)
                    .notice
                    .as_deref()
                    == Some(crate::preview_launch::NEEDS_AGENT)
            })
        });
    }
    drop(shell);
    quit(cx);
    shutdown.finish().unwrap();
    assert!(!marker.exists());
    assert!(!roots.agent.exists());
    trace_toggle(false);
}

pub(super) fn assert_cold_start(roots: &Roots, stderr: &str, scenario: &str) {
    assert_eq!(
        stderr.contains("stage4-phase\texplicit Preview Tasks\n"),
        scenario == OPEN_TASKS
    );
    let mut unexpected: Vec<_> = stderr
        .lines()
        .filter(|line| line.starts_with("stage4-effect\t"))
        .collect();
    let mut marker_opened = false;
    let mut marker_cleared = false;
    for line in stderr.lines() {
        let Some(event) = line.strip_prefix("stage8-file\t") else {
            continue;
        };
        let (operation, path) = event.split_once('\t').expect("file event");
        let path = Path::new(path);
        if path == roots.gpui.join("startup-launch") {
            marker_opened |= operation == "open";
            marker_cleared |= operation == "unlink";
            continue;
        }
        if operation != "open" || path != roots.gpui.join("gpui.stderr.log") {
            unexpected.push(line);
        }
    }
    assert!(marker_opened && marker_cleared);
    assert!(
        unexpected.is_empty(),
        "unexpected Preview client effects:\n{}",
        unexpected.join("\n")
    );
}

#[cfg(test)]
pub(super) fn seed(roots: &Roots, root: &Path) {
    fs::write(roots.checkout.join("guide.txt"), FIXTURE_TEXT).unwrap();
    let executable = |name, script| {
        let path = root.join(name);
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    };
    executable(
        "fake-activation",
        "#!/bin/sh\n[ \"$#\" -eq 2 ] && [ \"$1\" = kickstart ]\n",
    );
    let editor = executable(
        "fixture-editor",
        "#!/bin/sh\n[ -f \"$1\" ] && printf '%s' \"$1\" > \"$GITTERM_V6_AGENT_CONFIG_DIR/editor-receipt\"\n",
    );
    fs::write(
        roots.desktop.join("settings.json"),
        serde_json::to_vec(&serde_json::json!({
            "editor": format!("{} {{path}}", editor.display()),
        }))
        .unwrap(),
    )
    .unwrap();
}

fn trace_toggle(enabled: bool) {
    let name = if enabled {
        c"stage8_begin_client_trace"
    } else {
        c"stage8_end_client_trace"
    };
    // The fixture dylib exports both symbols as extern void fn(void).
    let symbol = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
    assert!(
        !symbol.is_null(),
        "Stage 8 audit must load the syscall tracer"
    );
    let toggle = unsafe { std::mem::transmute::<*mut libc::c_void, extern "C" fn()>(symbol) };
    toggle();
}

pub(super) fn exercise(
    roots: &Roots,
    vault: &MemoryVault,
    root: &Path,
    fixture: crate::chat::agent_fixture::AgentFixture,
) {
    use crate::content::{actions, client};
    use crate::local_agent::lifecycle::{self, HealthHub};

    trace_toggle(true);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let startup = prepare(roots, vault);
    let live = startup.stage4.clone();
    let (mut cx, window) = mount(roots, startup);
    cx.update(|cx| {
        cx.set_global(HealthHub::fixture(
            runtime.handle().clone(),
            roots.agent.clone(),
        ));
    });
    runtime.block_on(crate::os_activation::audit_fake_activation(
        &roots.home,
        &root.join("fake-activation"),
    ));

    let path = roots.checkout.join("guide.txt");
    let relative = Path::new("guide.txt");
    let shell = window
        .update(&mut cx, |root, window, cx| {
            let shell = crate::dictation::shell_from_root(root.view(), cx);
            shell.update(cx, |shell, cx| {
                let workspace = shell.active_workspace(cx).expect("fixture workspace");
                shell.open_file_viewer(
                    &FileOpen {
                        workspace,
                        path: path.clone(),
                        changed: None,
                        from_files: true,
                    },
                    window,
                    cx,
                );
            });
            shell
        })
        .unwrap();
    wait_for("content opened through the fixture agent", || {
        cx.run_until_parked();
        cx.read(|cx| {
            let shell = shell.read(cx);
            let content = shell.content.read(cx);
            content.displayed_text(&roots.checkout, relative) == Some(FIXTURE_TEXT)
        })
    });
    window
        .update(&mut cx, |_, window, cx| {
            shell.update(cx, |shell, cx| {
                shell.open_viewer_in_browser(roots.checkout.clone(), relative.into(), cx);
                shell.open_editor(
                    actions::OpenEditor::configured(path.clone(), None),
                    window,
                    cx,
                );
                shell.toggle_log_mirroring(cx);
                shell.open_find_sidebar(window, cx);
                assert_eq!(
                    shell.active(cx).store.regions.sidebar_mode,
                    SidebarMode::Find
                );
            });
        })
        .unwrap();
    wait_for(
        "browser and editor receipts, Mirror acknowledgement",
        || {
            cx.run_until_parked();
            actions::OPENED.lock().unwrap().iter().any(|artifact| {
                artifact.starts_with(&roots.agent)
                    && artifact.extension().is_some_and(|ext| ext == "html")
            }) && fs::read_to_string(roots.agent.join("editor-receipt"))
                .is_ok_and(|receipt| Path::new(&receipt) == path)
                && live.settings().terminal_log_mirroring_enabled
        },
    );

    let image = cx.read(|cx| client::prepare_image_connection(cx).unwrap());
    // The composer supplies this decoded first frame. The picker and platform
    // URL open are supplied by GPUI's headless test platform.
    let frame = image::Frame::new(image::RgbaImage::new(2, 2));
    let raster = gitterm_gpui_chat::ImageRaster::from_decoded(
        "image/png",
        std::sync::Arc::new(gpui::RenderImage::new([frame])),
    )
    .unwrap();
    runtime.block_on(async {
        let prepared = image.await.unwrap()(raster).await.unwrap();
        assert_eq!(prepared.media_type, "image/png");
        assert!(!prepared.data.is_empty());
    });
    cx.update(|cx| shell.update(cx, |shell, cx| shell.open_terminal_logs(cx)));
    wait_for("terminal logs URL handed to GPUI's test platform", || {
        cx.run_until_parked();
        cx.opened_url()
            .is_some_and(|url| url.starts_with("http://127.0.0.1:"))
    });

    let refusal = runtime.block_on(lifecycle::audit_update(roots.agent.clone()));
    assert!(
        matches!(
            refusal.code(),
            tonic::Code::FailedPrecondition | tonic::Code::Unimplemented
        ),
        "{refusal}"
    );
    phase("enabled: new chat and terminal");
    window
        .update(&mut cx, |_, window, cx| {
            shell.update(cx, |shell, cx| shell.new_claude_chat(None, window, cx));
        })
        .unwrap();
    wait_for("new chat pane", || {
        cx.run_until_parked();
        cx.read(|cx| shell.read(cx).active_chat_pane(cx).is_some())
    });
    let previous = cx.read(|cx| shell.read(cx).active(cx).sessions.len());
    window
        .update(&mut cx, |_, window, cx| {
            shell.update(cx, |shell, cx| shell.new_terminal(window, cx));
        })
        .unwrap();
    wait_for("new terminal tab", || {
        cx.run_until_parked();
        cx.read(|cx| shell.read(cx).active(cx).sessions.len() > previous)
    });

    phase("agent stopped: content action gates");
    drop(fixture);
    let health = cx.update(|cx| {
        let health = lifecycle::HealthFixture::install(&runtime, cx);
        health.stopped(cx);
        health
    });
    let urls = actions::OPENED.lock().unwrap().len();
    window
        .update(&mut cx, |_, window, cx| {
            assert!(lifecycle::action_reason(cx).is_some());
            assert!(client::prepare_image_connection(cx).is_err());
            shell.update(cx, |shell, cx| {
                shell.open_viewer_in_browser(roots.checkout.clone(), relative.into(), cx);
                shell.open_editor(actions::OpenEditor::configured(path, None), window, cx);
            });
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(actions::OPENED.lock().unwrap().len(), urls);
    drop(health);
    drop(shell);
    quit(cx);
    assert!(!roots.gpui.join("startup-launch").exists());
    assert!(!roots.gpui.join(".gpui-shutdown-pending").exists());
    trace_toggle(false);
}

pub(super) fn assert_observed(roots: &Roots, root: &Path, stderr: &str) {
    let mut activation = 0;
    let mut marker = false;
    let mut unexpected = Vec::new();
    let fake = root.join("fake-activation");
    for line in stderr.lines() {
        if let Some(event) = line.strip_prefix("stage4-effect\t") {
            if event.strip_prefix("activation\t").map(Path::new) == Some(fake.as_path()) {
                activation += 1;
            } else {
                unexpected.push(line);
            }
        }
        if let Some(event) = line.strip_prefix("stage8-file\t") {
            let (operation, path) = event.split_once('\t').expect("file event");
            let path = Path::new(path);
            if path == roots.gpui.join("startup-launch") {
                marker = true;
            } else if !allowed_client_file(roots, operation, path) {
                unexpected.push(line);
            }
        }
    }
    assert!(
        marker && activation == 1,
        "audit must see the launch marker and one fake activation:\n{stderr}"
    );
    assert!(
        unexpected.is_empty(),
        "client effects:\n{}",
        unexpected.join("\n")
    );
}

fn allowed_client_file(roots: &Roots, operation: &str, path: &Path) -> bool {
    if path == Path::new("/dev/null") {
        return operation == "open";
    }
    let Ok(relative) = path.strip_prefix(&roots.gpui) else {
        return false;
    };
    let Some(name) = relative.to_str() else {
        return false;
    };
    match operation {
        "mkdir" => name.is_empty(),
        "open" => name == "gpui.stderr.log" || is_publication_temp(name),
        "rename-from" => is_publication_temp(name) || name == "gpui.stderr.log",
        "rename-to" => matches!(name, "presentation-outbox.json" | "gpui.stderr.log.1"),
        "unlink" => {
            matches!(name, "presentation-outbox.json" | "gpui.stderr.log.1")
                || is_publication_temp(name)
        }
        _ => false,
    }
}

fn is_publication_temp(name: &str) -> bool {
    let Some(name) = name.strip_suffix(".tmp") else {
        return false;
    };
    name.strip_prefix(".presentation-outbox.json.")
        .is_some_and(|id| id.len() == 36 && uuid::Uuid::parse_str(id).is_ok())
}
