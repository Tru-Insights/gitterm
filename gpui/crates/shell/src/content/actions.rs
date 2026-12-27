//! Viewer actions: clipboard reads run off-thread; external opens use the platform.
use crate::Shell;
use gpui::{App, ClipboardItem, Context, Window};
use std::path::{Path, PathBuf};

/// Both Iced routes, carried through the normal window action tree.
#[derive(Clone, Debug, PartialEq, Eq, gpui::Action)]
#[action(namespace = gitterm_shell, no_json)]
pub(crate) struct OpenEditor {
    pub path: PathBuf,
    pub line: Option<usize>,
    pub terminal: bool,
}

impl OpenEditor {
    pub(crate) fn configured(path: PathBuf, line: Option<usize>) -> Self {
        Self {
            path,
            line,
            terminal: false,
        }
    }
    pub(crate) fn terminal(path: PathBuf) -> Self {
        Self {
            path,
            line: None,
            terminal: true,
        }
    }
}

pub(super) fn is_rendered(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "md" | "markdown" | "html" | "htm" | "excalidraw"
            )
        })
}

/// Paths handed to the platform opener, recorded instead under test so no
/// browser is ever launched.
#[cfg(test)]
pub(crate) static OPENED: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

pub(super) fn open_file(path: &Path, cx: &App) -> Result<(), String> {
    #[cfg(test)]
    {
        _ = cx;
        OPENED.lock().unwrap().push(path.to_path_buf());
        Ok(())
    }
    #[cfg(not(test))]
    open_platform(path, cx)
}

#[cfg(not(test))]
fn open_platform(path: &Path, cx: &App) -> Result<(), String> {
    use objc2_foundation::{NSString, NSURL};
    let path = path
        .to_str()
        .ok_or_else(|| format!("Open {}: invalid path", path.display()))?;
    let url = NSURL::fileURLWithPath(&NSString::from_str(path));
    let url = url
        .absoluteString()
        .ok_or_else(|| format!("Open {path}: invalid file URL"))?;
    cx.open_url(&url.to_string());
    Ok(())
}

impl Shell {
    pub(crate) fn open_editor(
        &mut self,
        request: OpenEditor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.active_workspace(cx) else {
            return;
        };
        if !self.local || self.data.terminal_cwd(workspace, cx).is_none() {
            return;
        }
        if crate::local_agent::lifecycle::action_reason(cx).is_some() {
            return;
        }
        #[cfg(test)]
        if cx
            .try_global::<crate::local_agent::lifecycle::HealthHub>()
            .is_none()
        {
            self.editor_requests.push(request);
            return;
        }
        if request.terminal {
            let cwd = self
                .active(cx)
                .active_session
                .and_then(|id| self.active(cx).panes.get(&crate::session_pane_id(id)))
                .and_then(|pane| pane.read(cx).task_folder(cx))
                .or_else(|| self.data.terminal_cwd(workspace, cx));
            let command = gitterm_core::editor::terminal_command(
                std::env::var("EDITOR").ok().as_deref(),
                &request.path,
            );
            self.new_terminal_launch(
                gpui_component::dock::DockPlacement::Center,
                cwd.clone(),
                Some(crate::PaneStart::Launch(gitterm_terminal::TerminalLaunch {
                    cwd,
                    startup_command: Some(command),
                    ..Default::default()
                })),
                window,
                cx,
            );
        } else {
            use super::client::{self, OwnerAgent};
            let setting = self.editor.clone();
            let agent = OwnerAgent::for_app(cx);
            let target = self.viewer_target(workspace, &request.path, cx);
            let runtime = cx
                .try_global::<crate::local_agent::lifecycle::HealthHub>()
                .map(|health| health.owner_transport().0);
            cx.spawn(async move |this, cx| {
                let result = async {
                    let agent = agent?;
                    let target = target?;
                    let runtime = runtime.ok_or("The GitTerm agent runtime is unavailable.")?;
                    client::run(&runtime, async move {
                        agent
                            .connect()
                            .await?
                            .open_editor(target, request.line, &setting)
                            .await
                    })
                    .await
                }
                .await;
                _ = this.update(cx, |this, cx| {
                    this.owner.update(cx, |owner, cx| {
                        owner.error = result.err();
                        cx.notify();
                    });
                });
            })
            .detach();
        }
    }

    pub(crate) fn edit_selected_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.active_workspace(cx) else {
            return;
        };
        let path = self
            .content
            .read(cx)
            .visits
            .get(&workspace)
            .and_then(|visit| self.active(cx).panes.get(&visit.pane))
            .and_then(|pane| match &pane.read(cx).content {
                crate::pane::PaneContent::Review(review) => review.read(cx).selected_path(),
                _ => None,
            })
            .or_else(|| {
                self.selected_files
                    .get(&workspace)
                    .map(|file| file.path.clone())
            });
        if let Some(path) = path {
            self.open_editor(OpenEditor::terminal(path), window, cx);
        }
    }

    pub(crate) fn viewer_error(&self, error: String, cx: &mut Context<Self>) {
        self.owner.update(cx, |owner, cx| {
            owner.error = Some(error);
            cx.notify();
        });
    }

    pub(crate) fn open_viewer_in_browser(
        &self,
        root: PathBuf,
        relative: PathBuf,
        cx: &mut Context<Self>,
    ) {
        use super::client::{self, OwnerAgent};
        let content = self.content.read(cx);
        if content
            .selected
            .as_ref()
            .is_some_and(|id| content.action_reason(id, cx).is_some())
        {
            return;
        }
        let agent = OwnerAgent::for_app(cx);
        let page = content.browser_content(&root, &relative);
        let runtime = cx
            .try_global::<crate::local_agent::lifecycle::HealthHub>()
            .map(|health| health.owner_transport().0);
        cx.spawn(async move |this, cx| {
            let result = async {
                let owner = agent?;
                let runtime = runtime.ok_or("The GitTerm agent runtime is unavailable.")?;
                client::run(&runtime, async move {
                    owner
                        .connect()
                        .await?
                        .create_browser_page(&root.join(relative), page?)
                        .await
                })
                .await
            }
            .await;
            _ = this.update(cx, |this, cx| {
                if let Err(error) = result.and_then(|path| open_file(&path, cx)) {
                    this.viewer_error(error, cx);
                }
            });
        })
        .detach();
    }

    pub(super) fn copy_viewer_file(
        &self,
        root: PathBuf,
        relative: PathBuf,
        cx: &mut Context<Self>,
    ) {
        if let Some(text) = self
            .content
            .read(cx)
            .displayed_text(&root, &relative)
            .filter(|text| !text.is_empty())
        {
            cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_load_rejects_missing_invalid_text_and_paths_outside_root() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("outside"), "outside fixture").unwrap();
        std::os::unix::fs::symlink(outside.path().join("outside"), root.path().join("link"))
            .unwrap();
        assert!(super::super::Document::local_file(root.path(), Path::new("link"), true).is_err());
        std::fs::write(root.path().join("binary"), [0xff]).unwrap();
        assert!(
            super::super::Document::local_file(root.path(), Path::new("binary"), true).is_err()
        );
        assert!(
            super::super::Document::local_file(root.path(), Path::new("missing"), true)
                .unwrap_err()
                .contains("missing")
        );
    }
}
