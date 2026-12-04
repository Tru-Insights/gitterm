//! GPUI-only startup recovery and the single automatic-work policy.
use anyhow::{Context as _, Result};
use gpui::{App, Global};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

pub(crate) const STARTUP_WINDOW: Duration = Duration::from_secs(60);
#[derive(Clone, Copy, Default)]
pub(crate) struct SafeMode(pub bool);
impl Global for SafeMode {}
pub(crate) fn active(cx: &App) -> bool {
    cx.try_global::<SafeMode>().is_some_and(|mode| mode.0)
}

pub(crate) struct LaunchMarker {
    path: PathBuf,
    token: String,
}
impl LaunchMarker {
    fn exists(path: &Path) -> Result<bool> {
        match std::fs::metadata(path) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => {
                Err(error).with_context(|| format!("read launch marker {}", path.display()))
            }
        }
    }
    fn begin(path: PathBuf) -> Result<Self> {
        let token = uuid::Uuid::new_v4().to_string();
        std::fs::write(&path, &token)
            .with_context(|| format!("record launch marker {}", path.display()))?;
        Ok(Self { path, token })
    }
    fn clear(&self) -> Result<()> {
        match std::fs::read_to_string(&self.path) {
            Ok(token) if token == self.token => std::fs::remove_file(&self.path)
                .with_context(|| format!("clear launch marker {}", self.path.display())),
            Ok(_) => Ok(()), // Another launch owns the marker now.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => {
                Err(error).with_context(|| format!("read launch marker {}", self.path.display()))
            }
        }
    }
    fn ran_for(&self, elapsed: Duration) -> Result<()> {
        if elapsed >= STARTUP_WINDOW {
            self.clear()?;
        }
        Ok(())
    }
    pub(crate) fn install(self, elapsed: Duration, cx: &mut App) {
        let marker = std::rc::Rc::new(self);
        let quit = marker.clone();
        cx.on_app_quit(move |_| {
            if let Err(error) = quit.clear() {
                eprintln!("{error:#}");
            }
            std::future::ready(())
        })
        .detach();
        cx.spawn(async move |cx| {
            cx.background_executor()
                .timer(STARTUP_WINDOW.saturating_sub(elapsed))
                .await;
            if let Err(error) = marker.ran_for(STARTUP_WINDOW) {
                eprintln!("{error:#}");
            }
        })
        .detach();
    }
}
fn choose(option: bool, crashed: bool, prompt: impl FnOnce() -> bool) -> bool {
    option || (crashed && prompt())
}

/// Runs before settings, task-store reconciliation, services or workspace owners.
pub(crate) fn enter(sample: bool) -> Result<(SafeMode, LaunchMarker)> {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{
        NSAlert, NSAlertFirstButtonReturn, NSApplication, NSEvent, NSEventModifierFlags,
    };
    use objc2_foundation::NSString;
    let roots = crate::preview::roots_from_environment(sample)?;
    let path = roots.scoped(&roots.root().join("startup-launch"))?;
    let crashed = LaunchMarker::exists(&path)?;
    let option = NSEvent::modifierFlags_class().contains(NSEventModifierFlags::Option);
    let restarting = std::env::args_os().any(|arg| arg == "--restart-normally");
    let safe = !restarting
        && choose(option, crashed, || {
            let main_thread = MainThreadMarker::new().expect("GPUI starts on the main thread");
            // This prompt precedes GPUI's creation of the native application.
            let _application = NSApplication::sharedApplication(main_thread);
            let alert = NSAlert::new(main_thread);
            alert.setMessageText(&NSString::from_str(
                "GitTerm closed unexpectedly. Start in safe mode?",
            ));
            alert.addButtonWithTitle(&NSString::from_str("Safe mode"));
            alert.addButtonWithTitle(&NSString::from_str("Start normally"));
            alert.runModal() == NSAlertFirstButtonReturn
        });
    roots.create_private_dir(roots.root())?;
    Ok((SafeMode(safe), LaunchMarker::begin(path)?))
}

pub(crate) fn banner(cx: &App) -> Option<impl gpui::IntoElement> {
    use gpui::prelude::*;
    use gpui_component::{Sizable, button::Button};
    active(cx).then(|| {
        gpui::div()
            .flex()
            .items_center()
            .justify_between()
            .p_2()
            .child("Safe mode: automatic work is paused")
            .child(
                Button::new("restart-normally")
                    .label("Restart normally")
                    .small()
                    .on_click(|_, _, cx| {
                        // Drain workers and remove both lifetime and launch markers before relaunch.
                        if crate::lifetime::shutdown(cx) {
                            cx.restart();
                        }
                    }),
            )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn marker_crash_clean_quit_and_elapsed_startup_window() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("launch");
        let marker = LaunchMarker::begin(path.clone()).unwrap();
        marker.ran_for(Duration::from_secs(59)).unwrap();
        assert!(LaunchMarker::exists(&path).unwrap()); // crash: no clean callback
        marker.clear().unwrap();
        assert!(!LaunchMarker::exists(&path).unwrap());
        let marker = LaunchMarker::begin(path.clone()).unwrap();
        marker.ran_for(Duration::from_secs(60)).unwrap();
        assert!(!LaunchMarker::exists(&path).unwrap());
    }
    #[test]
    fn option_bypasses_prompt_and_crash_choice_is_respected() {
        assert!(choose(true, true, || panic!("Option bypasses prompt")));
        assert!(!choose(false, false, || panic!("no crash")));
        assert!(choose(false, true, || true));
        assert!(!choose(false, true, || false));
    }
}
