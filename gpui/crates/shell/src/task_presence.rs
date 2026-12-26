use std::{cell::RefCell, collections::HashSet, rc::Rc};

use gitterm_core::remote::client::{TaskPresenceUpdate, TaskWorkspaceScope};
use gpui::{AppContext, Context, Task};

use crate::Shell;

#[derive(Default)]
pub(crate) struct Presence {
    scope: Option<TaskWorkspaceScope>,
    watching: Option<Task<()>>,
    pub(crate) missing: Rc<RefCell<HashSet<String>>>,
    pub(crate) notice: Option<String>,
}

impl Presence {
    fn apply(&mut self, update: TaskPresenceUpdate) -> Vec<(String, bool)> {
        let mut missing = self.missing.borrow_mut();
        if update.replace {
            let next: HashSet<_> = update
                .rows
                .into_iter()
                .filter_map(|row| row.missing.then_some(row.task_id))
                .collect();
            let changed = missing
                .difference(&next)
                .cloned()
                .map(|id| (id, false))
                .chain(next.difference(&missing).cloned().map(|id| (id, true)))
                .collect();
            *missing = next;
            changed
        } else {
            update
                .rows
                .into_iter()
                .filter_map(|row| {
                    let changed = if row.missing {
                        missing.insert(row.task_id.clone())
                    } else {
                        missing.remove(&row.task_id)
                    };
                    changed.then_some((row.task_id, row.missing))
                })
                .collect()
        }
    }
}

impl Shell {
    pub(crate) fn sync_task_presence(&mut self, cx: &mut Context<Self>) {
        if !self.task_rail_visible(cx) || crate::safe_mode::active(cx) {
            self.task_presence.watching = None;
            return;
        }
        let scope = self
            .active_workspace(cx)
            .and_then(|workspace| self.task_location(workspace, cx).presence_scope());
        if self.task_presence.scope != scope {
            let changed = !self.task_presence.missing.borrow().is_empty()
                || self.task_presence.notice.is_some();
            self.task_presence = Presence {
                scope: scope.clone(),
                ..Presence::default()
            };
            if changed {
                self.chrome.invalidate_task_rail(cx);
            }
        }
        let Some(scope) = scope else { return };
        let Some(host) = cx.try_global::<crate::task_host::GpuiTaskHost>() else {
            return;
        };
        let Ok(link) = host.0.read(cx).mirror_link() else {
            if self.task_presence.watching.take().is_some() {
                self.task_presence_notice(
                    Some(
                        "Task worktree status is stale. Start or reconnect the GitTerm agent."
                            .into(),
                    ),
                    cx,
                );
            }
            return;
        };
        if self.task_presence.watching.is_some() {
            return;
        }
        self.task_presence.watching = Some(cx.spawn(async move |shell, cx| {
            // A broken presence-only stream can reattach once. Further
            // recovery follows the task link or the next visibility edge.
            for _ in 0..2 {
                let transport = link.clone();
                let scope = scope.clone();
                let open = cx.background_spawn(async move { transport.watch_task_presence(scope) });
                let error = match open.await {
                    Err(error) => error,
                    Ok(mut watch) => loop {
                        match watch.receiver.recv().await {
                            Some(Ok(mut event)) => {
                                let Some(update) = event.task_presence.take() else {
                                    break "Update the GitTerm agent for task worktree status"
                                        .into();
                                };
                                if shell
                                    .update(cx, |shell, cx| shell.apply_task_presence(update, cx))
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            Some(Err(error)) => break error,
                            None => break "Task worktree status stream ended".into(),
                        }
                    },
                };
                let unsupported = error.starts_with("Update the GitTerm agent");
                if shell
                    .update(cx, |shell, cx| {
                        shell.task_presence_notice(Some(error), cx);
                    })
                    .is_err()
                    || unsupported
                {
                    return;
                }
            }
        }));
    }

    pub(crate) fn apply_task_presence(
        &mut self,
        update: TaskPresenceUpdate,
        cx: &mut Context<Self>,
    ) {
        let changed = self.task_presence.apply(update);
        if self.task_panel.as_ref().is_some_and(|panel| {
            panel
                .read(cx)
                .apply_presence(&self.task_presence.missing, &changed)
        }) {
            self.chrome.redraw_task_rail(cx);
        }
        self.task_presence_notice(None, cx);
    }

    fn task_presence_notice(&mut self, notice: Option<String>, cx: &mut Context<Self>) {
        if self.task_presence.notice != notice {
            self.task_presence.notice = notice;
            self.chrome.invalidate_task_rail(cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitterm_core::remote::protocol::v6::TaskPresenceRow;

    #[test]
    fn task_worktree_presence_is_owner_driven() {
        let mut presence = Presence::default();
        let row = |task_id: &str, missing| TaskPresenceRow {
            task_id: task_id.into(),
            missing,
        };
        let initial = presence.apply(TaskPresenceUpdate {
            replace: true,
            rows: (0..1000)
                .map(|index| row(&format!("fixture-{index}"), true))
                .collect(),
        });
        assert_eq!(initial.len(), 1000);
        let change = presence.apply(TaskPresenceUpdate {
            replace: false,
            rows: vec![row("fixture-0", false), row("fixture-1", true)],
        });
        assert_eq!(change, [("fixture-0".into(), false)]);
        assert_eq!(presence.missing.borrow().len(), 999);
        let resnapshot = presence.apply(TaskPresenceUpdate {
            replace: true,
            rows: vec![row("fixture-0", true)],
        });
        assert_eq!(resnapshot.len(), 1000);
        assert_eq!(
            *presence.missing.borrow(),
            HashSet::from(["fixture-0".into()])
        );
    }

    #[test]
    fn task_presence_desktop_source_has_no_filesystem_scan() {
        let sources = [include_str!("lib.rs"), include_str!("task_panel.rs")];
        for retired in [
            "task_worktree_missing",
            "missing_task_worktrees",
            "sync_task_worktree_presence",
        ] {
            assert!(
                sources.iter().all(|source| !source.contains(retired)),
                "{retired}"
            );
        }
    }
}
