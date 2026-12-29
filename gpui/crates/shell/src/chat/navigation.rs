//! Read-only chat navigation is separate from roster reveal and preview mutations.
use gitterm_core::tasks::Delegation;
use gitterm_gpui_chat::model::roster::RosterOutcome;
use std::path::Path;
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Navigation<'a> {
    Worker(&'a str),
    File(&'a Path, bool, Option<usize>),
}
pub(crate) fn navigation(outcome: &RosterOutcome) -> Option<Navigation<'_>> {
    match outcome {
        RosterOutcome::OpenWorker { id } => Some(Navigation::Worker(id)),
        RosterOutcome::OpenFile { path, review, line } => {
            Some(Navigation::File(path, *review, *line))
        }
        RosterOutcome::Open { .. }
        | RosterOutcome::Dismiss { .. }
        | RosterOutcome::ArchiveStopped => None,
    }
}
pub(crate) fn worker_tab_target<T>(
    delegation: &Delegation,
    find: impl FnOnce(&str) -> Option<T>,
) -> Result<T, String> {
    gitterm_core::delegations::worker_tab_target(delegation, find)
}
use crate::{FileOpen, Shell, pane};
use gpui::{Context, Entity, TaskExt, Window};
impl Shell {
    pub(crate) fn open_chat_checkout(
        &mut self,
        requested: Option<&Path>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(focused) = self.focused_chat(window, cx) else {
            return;
        };
        let source = self
            .workspaces
            .iter()
            .flat_map(|w| w.panes.values())
            .find_map(|pane| {
                if pane.entity_id() != focused {
                    return None;
                }
                match &pane.read(cx).content {
                    pane::PaneContent::PreviewChat(view) => Some(view.clone()),
                    _ => None,
                }
            });
        let Some(source) = source else {
            return;
        };
        if source.read(cx).is_remote() {
            return;
        }
        let current = source.read(cx).cwd();
        if let Some(path) = gitterm_core::editor::known_checkout_path(
            &[],
            current,
            requested.unwrap_or(current),
            self.local,
        ) {
            self.open_editor(
                crate::content::actions::OpenEditor::configured(path, None),
                window,
                cx,
            );
        } else {
            source.update(cx, |source, cx| {
                source.show_notice(
                    "That checkout is not available in this workspace.".into(),
                    cx,
                )
            });
        }
    }

    pub(crate) fn open_chat_file(
        &mut self,
        source: &Entity<super::ChatPane>,
        path: &std::path::Path,
        (review, line): (bool, Option<usize>),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.local || source.read(cx).is_remote() {
            return;
        }
        let Some(workspace) = self.workspaces.iter().find(|workspace| workspace.panes.values().any(|pane| matches!(&pane.read(cx).content, pane::PaneContent::PreviewChat(chat) if chat == source))) else { return; };
        let workspace_id = workspace.workspace.id;
        let root = source.read(cx).cwd().to_path_buf();
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            root.join(path)
        };
        if review {
            // Match Iced open_review_from_chat: find the owning checkout rather
            // than consulting the workspace home's status snapshot.
            let source = source.clone();
            let scope = self.review_host(workspace_id, cx).repo;
            let executor = self.owner.read(cx).repo_executor();
            let (Some(scope), Some(executor)) = (scope, executor) else {
                source.update(cx, |pane, cx| {
                    pane.show_notice("Repository review needs an available agent".into(), cx)
                });
                return;
            };
            let sidebar = self.work_sidebars.get(&workspace_id).cloned();
            let work = cx.background_executor().spawn(async move {
                gitterm_core::review::edit::checkout_containing(&path)
                    .ok_or_else(|| format!("no git checkout contains {}.", path.display()))
                    .map(|checkout| (checkout, path))
            });
            cx.spawn_in(window, async move |shell, cx| {
                let result = work.await;
                let resolved = match result {
                    Ok((checkout, path)) => {
                        let known = shell.update(cx, |_, cx| {
                            sidebar
                                .as_ref()
                                .and_then(|sidebar| sidebar.read(cx).review_target(&checkout))
                        })?;
                        executor
                            .spawn(gitterm_gpui_review::repo::edit(
                                scope, checkout, path, known,
                            ))
                            .await
                            .map_err(|error| format!("Resolve chat review: {error}"))
                            .and_then(|result| result)
                    }
                    Err(error) => Err(error),
                };
                shell.update_in(cx, |shell, window, cx| match resolved {
                    Ok(open) => shell.open_edit_review(workspace_id, open, window, cx),
                    Err(error) => source.update(cx, |pane, cx| {
                        pane.show_notice(format!("Not opened in review: {error}"), cx)
                    }),
                })
            })
            .detach_and_log_err(cx);
            return;
        }
        let event = FileOpen {
            workspace: workspace_id,
            path: path.clone(),
            changed: None,
            from_files: !review,
        };
        self.open_file_viewer_at_line(&event, line, window, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitterm_core::tasks::DelegationChild;
    #[test]
    fn h24_roster_reveal_and_hide_never_switch_the_host_session() {
        assert_eq!(
            navigation(&RosterOutcome::Open {
                id: "dlg:worker".into()
            }),
            None
        );
        assert_eq!(
            navigation(&RosterOutcome::Dismiss {
                id: "dlg:worker".into()
            }),
            None
        );
        assert_eq!(
            navigation(&RosterOutcome::OpenWorker {
                id: "worker".into()
            }),
            Some(Navigation::Worker("worker"))
        );
    }
    #[test]
    fn h09_h13_review_and_finding_choose_the_correct_pane_without_effects() {
        let file = RosterOutcome::OpenFile {
            path: "src/lib.rs".into(),
            review: false,
            line: None,
        };
        let review = RosterOutcome::OpenFile {
            path: "src/lib.rs".into(),
            review: true,
            line: None,
        };
        assert_eq!(
            navigation(&file),
            Some(Navigation::File(Path::new("src/lib.rs"), false, None))
        );
        assert_eq!(
            navigation(&review),
            Some(Navigation::File(Path::new("src/lib.rs"), true, None))
        );
    }
    #[test]
    fn h13a_open_worker_focuses_only_an_existing_session_and_reports_closed_or_queued() {
        let mut worker:Delegation=serde_json::from_value(serde_json::json!({
            "delegation_id":"worker","kind":"implement","parent":{"session_uid":"parent","workspace":"sample","cwd":"/private/tmp/sample"},
            "child":{"runner":"task_session","task_id":"task","task_session_id":"session"},"brief":"work","status":{"state":"running"},"created_at":"2026-11-20T00:00:00Z","updated_at":"2026-11-20T00:00:00Z"
        })).unwrap();
        assert_eq!(
            worker_tab_target(&worker, |id| {
                assert_eq!(id, "session");
                Some(7)
            }),
            Ok(7)
        );
        assert_eq!(
            worker_tab_target::<()>(&worker, |_| None).unwrap_err(),
            "The worker's tab is closed. Open its task from the Tasks rail to resume it."
        );
        if let DelegationChild::TaskSession {
            task_session_id, ..
        } = &mut worker.child
        {
            *task_session_id = None;
        }
        assert_eq!(
            worker_tab_target::<()>(&worker, |_| panic!(
                "queued worker has no session to look up"
            ))
            .unwrap_err(),
            "The worker has not started yet (it is queued behind other tasks)."
        );
    }
}
