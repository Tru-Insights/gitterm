//! Iced's task progress capture and five-second flush (main.rs:12062).
use super::*;
use gitterm_core::{
    chat::{
        runtime::RuntimeEvent,
        types::{HarnessEvent, ItemKind},
    },
    tasks::{ChangedFilesSummary, TaskProgress},
};
use std::time::Instant;

#[derive(Default)]
pub(super) struct Pending {
    progress: TaskProgress,
    activity: Option<Instant>,
    changes: Option<ChangedFilesSummary>,
}

impl TaskHostOwner {
    pub(super) fn terminal_progress(&mut self, task_id: &str, title: &str) {
        let text = gitterm_core::attention_notifications::strip_title_status_glyphs(title);
        if text.is_empty() || text.starts_with('/') || text.starts_with('~') {
            return;
        }
        if let Some(line) = crate::pane::task_progress_line(text) {
            self.progress
                .entry(task_id.into())
                .or_default()
                .progress
                .last_update_line = Some(line);
        }
    }

    pub(crate) fn chat_progress(&mut self, task_id: &str, event: &RuntimeEvent) {
        let pending = self.progress.entry(task_id.into()).or_default();
        pending.activity = Some(Instant::now());
        if let RuntimeEvent::Harness(event) = event {
            let phase = match event {
                HarnessEvent::ItemStarted {
                    kind: ItemKind::ToolCall { name, .. },
                    ..
                } => Some(format!("Running {name}")),
                HarnessEvent::ThinkingDelta(_) => Some("Thinking".into()),
                HarnessEvent::TextDelta(text) => {
                    if let Some(line) = crate::pane::task_progress_line(text) {
                        pending.progress.last_update_line = Some(line);
                        Some("Responding".into())
                    } else {
                        None
                    }
                }
                HarnessEvent::RuntimeRequest { .. } => Some("Waiting for approval".into()),
                _ => None,
            };
            if phase.is_some() {
                pending.progress.phase = phase;
            }
        }
    }

    pub(super) fn flush_task_progress(&mut self, cx: &mut Context<Self>) {
        for launched in self.launched.values_mut() {
            if let Some(view) = launched.view.upgrade() {
                let revision = view.read(cx).backend().output_revision();
                if revision != launched.progress_revision {
                    launched.progress_revision = revision;
                    self.progress
                        .entry(launched.task_id.clone())
                        .or_default()
                        .activity = Some(Instant::now());
                }
            }
        }
        if self.progress_poll.elapsed() < Duration::from_secs(5) {
            return;
        }
        self.progress_poll = Instant::now();
        let now = chrono::Utc::now();
        let updates: Vec<_> = self
            .progress
            .iter()
            .filter_map(|(id, pending)| {
                let task = self.host.store().as_ref()?.get(id)?;
                let mut progress = task.progress.clone().unwrap_or_default();
                if let Some(phase) = &pending.progress.phase {
                    progress.phase = Some(phase.clone());
                }
                if let Some(line) = &pending.progress.last_update_line {
                    progress.last_update_line = Some(line.clone());
                }
                if let Some(stamp) = pending.activity {
                    let wall = now
                        - chrono::Duration::seconds(
                            i64::try_from(stamp.elapsed().as_secs()).unwrap_or(0),
                        );
                    let coarse = wall.format("%Y-%m-%dT%H:%M:00+00:00").to_string();
                    if progress
                        .last_activity_at
                        .as_ref()
                        .is_none_or(|old| old < &coarse)
                    {
                        progress.last_activity_at = Some(coarse);
                    }
                }
                let changes = pending.changes.clone().filter(|summary| {
                    summary.changed != task.changes.changed || summary.staged != task.changes.staged
                });
                Some((id.clone(), progress, changes))
            })
            .collect();
        let mut changed = false;
        if let Some(store) = self.host.store_mut().as_mut() {
            for (id, progress, changes) in updates {
                match store.update_progress(&id, progress, changes, &now.to_rfc3339()) {
                    Ok(wrote) => changed |= wrote,
                    Err(error) => eprintln!("GitTerm V6 dropped a task progress update: {error}"),
                }
            }
        }
        if changed {
            cx.notify();
        }
    }

    pub(crate) fn worktree_changes(
        &mut self,
        rows: Vec<(PathBuf, [usize; 3])>,
        cx: &mut Context<Self>,
    ) {
        let now = chrono::Utc::now().to_rfc3339();
        let Some(store) = self.host.store().as_ref() else {
            return;
        };
        for (path, counts) in rows {
            let Some(task) = store.tasks().iter().find(|task| {
                task.worktree.path.as_deref().is_some_and(|p| {
                    gitterm_core::workspace_config::RepoKey::local(p)
                        == gitterm_core::workspace_config::RepoKey::local(&path)
                })
            }) else {
                continue;
            };
            let summary = ChangedFilesSummary {
                changed: u32::try_from(counts[1].saturating_add(counts[2])).unwrap_or(u32::MAX),
                staged: u32::try_from(counts[0]).unwrap_or(u32::MAX),
                checked_at: Some(now.clone()),
            };
            self.progress
                .entry(task.task_id.clone())
                .or_default()
                .changes = Some(summary);
        }
        cx.notify();
    }
}

#[cfg(test)]
impl TaskHostOwner {
    pub(crate) fn test_grid_changes_do_not_stamp_activity(
        &mut self,
        id: &str,
        cx: &mut Context<Self>,
    ) {
        self.test_flush_progress(cx);
        self.progress.remove(id);
        let launched = self
            .launched
            .values_mut()
            .find(|launched| launched.task_id == id)
            .unwrap();
        let view = launched.view.upgrade().unwrap();
        let before = view.read(cx).backend().revision();
        view.update(cx, |view, _| {
            view.backend_mut().resize_cells(57, 17);
            view.backend_mut().clear_screen();
            assert!(view.backend_mut().sync());
        });
        assert!(view.read(cx).backend().revision() > before);
        self.test_flush_progress(cx);
        assert!(
            !self.progress.contains_key(id),
            "grid-only changes must not create pending activity"
        );
    }

    pub(crate) fn test_flush_progress(&mut self, cx: &mut Context<Self>) {
        self.progress_poll = Instant::now() - Duration::from_secs(5);
        self.flush_task_progress(cx);
    }
}
