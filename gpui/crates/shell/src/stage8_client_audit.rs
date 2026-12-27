//! Process-side check. The Stage 4 subprocess harness supplies an isolated
//! agent, a test platform for URL opens, and a syscall tracer on the client.
use super::*;

pub(super) const SCENARIO: &str = "stage8-client";
const FIXTURE_TEXT: &str = "Stage 8 audit";

#[test]
fn client_process_and_file_audit() {
    run_audit(SCENARIO);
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

pub(super) fn exercise(roots: &Roots, vault: &MemoryVault, root: &Path) {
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
            let shell = root.view().clone().downcast::<Shell>().ok().unwrap();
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
    if let Some((scratch, suffix)) = name
        .strip_prefix("task-agent-")
        .map(|name| name.split_once('/').unwrap_or((name, "")))
        && scratch.len() == 6
        && scratch.bytes().all(|byte| byte.is_ascii_alphanumeric())
    {
        return matches!(
            (operation, suffix),
            ("mkdir" | "rmdir", "" | "desktop") | ("open" | "unlink", "desktop/tasks.json")
        );
    }
    match operation {
        "mkdir" => name.is_empty(),
        "open" => {
            matches!(
                name,
                "gpui.stderr.log"
                    | ".stage4-n-client.lock"
                    | ".stage4-v-client.lock"
                    | ".task-host.lock"
                    | ".writer"
            ) || is_publication_temp(name)
        }
        "rename-from" => is_publication_temp(name) || name == "gpui.stderr.log",
        "rename-to" => matches!(
            name,
            "live-source.json" | "presentation-outbox.json" | "gpui.stderr.log.1"
        ),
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
    if let Some(id) = name.strip_prefix(".presentation-outbox.json.") {
        return id.len() == 36 && uuid::Uuid::parse_str(id).is_ok();
    }
    name.strip_prefix(".live-source.json.")
        .and_then(|suffix| suffix.split_once('.'))
        .is_some_and(|(pid, id)| {
            pid.parse::<u32>().is_ok() && id.len() == 32 && uuid::Uuid::parse_str(id).is_ok()
        })
}
