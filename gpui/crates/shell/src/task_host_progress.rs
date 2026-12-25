//! Desktop-side capture of chat and worktree observations.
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
