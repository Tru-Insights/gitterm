//! Finder/Dock startup errors must be visible before the process exits.
use gpui::{
    App, AppContext as _, Context, IntoElement, Render, Window, WindowOptions, div, prelude::*,
};

fn detail(error: &str, label: &str, root: &std::path::Path) -> String {
    format!("{error}\n\n{label}: {}", root.display())
}

/// Iced's wording when the other app holds the state root (src/main.rs
/// show_state_lock_alert); other startup failures keep the generic prompt.
fn prompt_text(error: &str, label: &str, root: &std::path::Path) -> (&'static str, String) {
    if error.contains("already in use") {
        return (
            "GitTerm V6 is already open",
            format!(
                "Another GitTerm window is using {}. Quit it first (GitTerm V6 or GitTerm GPUI in Live mode), then open this one again.",
                root.display()
            ),
        );
    }
    ("GitTerm GPUI could not start", detail(error, label, root))
}

fn installed_executable() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(std::path::Path::to_path_buf))
        .and_then(|macos| {
            let contents = macos.parent()?;
            Some(
                macos.file_name().is_some_and(|name| name == "MacOS")
                    && contents.file_name().is_some_and(|name| name == "Contents")
                    && contents.parent().is_some_and(|bundle| {
                        bundle
                            .extension()
                            .is_some_and(|extension| extension == "app")
                    }),
            )
        })
        .unwrap_or(false)
}

fn root_for_message() -> (&'static str, std::path::PathBuf) {
    let args = std::env::args_os().collect::<Vec<_>>();
    let preview = args
        .iter()
        .any(|arg| arg == "--preview" || arg == "--sample");
    let live = !preview && (args.iter().any(|arg| arg == "--live") || installed_executable());
    if live {
        let root = gitterm_core::config_paths::desktop_config_dir()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|_| {
                std::env::var_os("GITTERM_V6_CONFIG_DIR")
                    .map(std::path::PathBuf::from)
                    .or_else(|| dirs::home_dir().map(|home| home.join(".config/gitterm-v6")))
                    .unwrap_or_else(|| "<home directory unavailable>".into())
            });
        return ("V6 state root", root);
    }
    let root = std::env::var_os("GITTERM_GPUI_CONFIG_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".config/gitterm-gpui")))
        .unwrap_or_else(|| "<home directory unavailable>".into());
    if std::env::args_os().any(|arg| arg == "--sample") {
        ("Preview root", root.join("sample"))
    } else {
        ("Preview root", root)
    }
}

struct StartupFailure(String, &'static str);
impl StartupFailure {
    fn prompt(&self, window: &mut Window, cx: &mut App) -> impl Future<Output = ()> + use<> {
        let answer = window.prompt(
            gpui::PromptLevel::Critical,
            self.1,
            Some(&self.0),
            &["Quit"],
            cx,
        );
        async move {
            let _ = answer.await;
        }
    }
}
impl Render for StartupFailure {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().p_4().child(self.0.clone())
    }
}

pub(crate) fn show(cx: &mut App, error: &str) {
    eprintln!("[gpui-startup] {error}");
    show_prompt(cx, error, None);
}

pub(crate) fn already_running(cx: &mut App, pid: i32) {
    let message = gitterm_core::remote::lifecycle::GPUI_ALREADY_RUNNING_MESSAGE;
    eprintln!("[gpui-startup] {message}");
    show_prompt(cx, message, Some(pid));
}

fn show_prompt(cx: &mut App, error: &str, other_gpui: Option<i32>) {
    let (label, root) = root_for_message();
    let (title, message) = if other_gpui.is_some() {
        (
            gitterm_core::remote::lifecycle::GPUI_ALREADY_RUNNING_MESSAGE,
            String::new(),
        )
    } else {
        prompt_text(error, label, &root)
    };
    let finish = move |cx: &mut App| {
        if let Some(pid) = other_gpui {
            crate::os_activation::activate_gpui(pid);
            crate::lifetime::quit(cx);
        } else {
            std::process::exit(1);
        }
    };
    let opened = cx.open_window(WindowOptions::default(), move |window, cx| {
        let failure = StartupFailure(message, title);
        let answer = failure.prompt(window, cx);
        cx.spawn(async move |cx| {
            answer.await;
            cx.update(finish);
        })
        .detach();
        cx.new(|_| failure)
    });
    let window_id = match opened {
        Ok(window) => gpui::AnyWindowHandle::from(window).window_id(),
        Err(error) => {
            eprintln!("show GPUI startup failure window: {error:#}");
            std::process::exit(1);
        }
    };
    cx.on_window_closed(move |cx, closed| {
        if closed == window_id {
            finish(cx);
        }
    })
    .detach();
    cx.activate(true);
}

/// Used when startup failed before there was a GPUI event loop or state writer.
pub fn show_startup_failure(error: &str) -> ! {
    eprintln!("[gpui-startup] {error}");
    let error = error.to_owned();
    gpui_kit::application().run(move |cx| show_prompt(cx, &error, None));
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    #[gpui::test]
    fn tru150_in_app_startup_failure_is_logged(cx: &mut gpui::TestAppContext) {
        const CHILD: &str = "GITTERM_GPUI_STARTUP_FAILURE_FIXTURE";
        const EXAMPLE: &str = "refuse live browser-profile ownership: fixture Chromium";
        if std::env::var_os(CHILD).is_some() {
            let _app = crate::test_app::Cleanup::new(cx);
            cx.update(|cx| super::show(cx, EXAMPLE));
            assert!(cx.has_pending_prompt());
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "startup_failure::tests::tru150_in_app_startup_failure_is_logged",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("GITTERM_GPUI_CONFIG_DIR", dir.path())
            .env("GITTERM_V6_CONFIG_DIR", dir.path().join("desktop"))
            .env("GITTERM_V6_AGENT_CONFIG_DIR", dir.path().join("agent"))
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{output:?}");
        assert!(stderr.contains(EXAMPLE), "{stderr}");
    }

    #[test]
    fn startup_failure_presented_to_user_contains_error_and_preview_root() {
        let text = super::detail(
            "recorded launch PID 123 is still alive",
            "Preview root",
            std::path::Path::new("/tmp/preview"),
        );
        assert!(text.contains("PID 123 is still alive"));
        assert!(text.contains("Preview root: /tmp/preview"));
    }

    #[test]
    fn state_root_in_use_uses_iceds_alert_wording() {
        let root = std::path::Path::new("/tmp/v6");
        let (title, text) = super::prompt_text(
            "GitTerm state root is already in use: /tmp/v6",
            "V6 state root",
            root,
        );
        assert_eq!(title, "GitTerm V6 is already open");
        assert_eq!(
            text,
            "Another GitTerm window is using /tmp/v6. Quit it first (GitTerm V6 or GitTerm GPUI in Live mode), then open this one again."
        );
        let (title, _) = super::prompt_text("could not open state", "V6 state root", root);
        assert_eq!(title, "GitTerm GPUI could not start");
    }

    #[test]
    fn startup_failure_uses_the_v6_state_root_label_in_live_mode() {
        let text = super::detail(
            "could not open state",
            "V6 state root",
            std::path::Path::new("/tmp/v6"),
        );
        assert!(text.contains("V6 state root: /tmp/v6"));
        assert!(!text.contains("Preview root"));
    }

    #[gpui::test]
    fn startup_failure_presents_a_native_prompt_headlessly(cx: &mut gpui::TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        use gpui::AppContext as _;
        let view = cx.update(|cx| {
            cx.open_window(gpui::WindowOptions::default(), |window, cx| {
                let failure = super::StartupFailure(
                    super::detail(
                        "startup refused",
                        "Preview root",
                        std::path::Path::new("/tmp/preview"),
                    ),
                    "GitTerm GPUI could not start",
                );
                // Exercise the production presentation path without its exit task.
                let _answer = failure.prompt(window, cx);
                cx.new(|_| failure)
            })
            .unwrap()
        });
        assert!(cx.has_pending_prompt());
        view.update(cx, |failure, _, _| {
            assert!(failure.0.contains("startup refused"));
            assert!(failure.0.contains("Preview root: /tmp/preview"));
        })
        .unwrap();
    }
}
