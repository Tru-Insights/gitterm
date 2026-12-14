//! Iced's task attention acknowledgement and chat-index session links.
use super::*;
use gitterm_core::{
    chats::{ChatBackend, ChatIndexEntry},
    tasks::{
        HarnessConversationBackend, HarnessConversationRef, HarnessKind, HarnessSelection,
        ObjectiveDeliveryState, TaskSessionRecord,
    },
};
use std::collections::HashMap;

impl TaskHostOwner {
    pub(crate) fn acknowledge_task_attention(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.task_read_only
            || !self.is_live()
            || self.host.store().as_ref().and_then(|s| s.get(id)).is_none()
        {
            return;
        }
        // shortcut: synchronous task-store write on the UI thread, as v6's other task-store writers and Iced; move all writers to one background path together if tasks.json grows large.
        match self.writable_store().and_then(|store| {
            store
                .acknowledge_attention(id, &chrono::Utc::now().to_rfc3339())
                .map_err(|e| e.to_string())
        }) {
            Ok(true) => cx.notify(),
            Ok(false) => {}
            Err(error) => eprintln!("GitTerm V6 dropped a task attention acknowledgement: {error}"),
        }
    }

    fn sync_task_sessions_from_chat_index(
        &mut self,
        index: &[ChatIndexEntry],
        open: &HashMap<String, (String, String)>,
        cx: &mut Context<Self>,
    ) {
        if self.task_read_only || !self.is_live() || self.is_shut_down() {
            return;
        }
        let mut grouped: HashMap<&Path, Vec<&ChatIndexEntry>> = HashMap::new();
        for entry in index {
            grouped.entry(&entry.cwd).or_default().push(entry);
        }
        let timestamp = chrono::Utc::now().to_rfc3339();
        let mut changed = vec![];
        for mut task in self
            .host
            .store()
            .as_ref()
            .map(|s| s.tasks().to_vec())
            .unwrap_or_default()
        {
            let Some(path) = &task.worktree.path else {
                continue;
            };
            let before = task.sessions.len();
            for entry in grouped.get(path.as_path()).into_iter().flatten() {
                let (backend, preset) = match entry.backend {
                    ChatBackend::Claude => (HarnessConversationBackend::Claude, "Claude"),
                    ChatBackend::Codex => (HarnessConversationBackend::Codex, "Codex"),
                    ChatBackend::Pi => (HarnessConversationBackend::Pi, "Pi"),
                };
                let conversation = HarnessConversationRef {
                    backend,
                    session_id: entry.id.clone(),
                };
                if task
                    .sessions
                    .iter()
                    .any(|s| s.conversation.as_ref() == Some(&conversation))
                {
                    continue;
                }
                let id = open
                    .get(&entry.id)
                    .filter(|(id, _)| id == &task.task_id)
                    .map(|(_, session)| session.clone())
                    .unwrap_or_else(|| format!("chat-{}-{}", entry.backend.label(), entry.id));
                task.sessions.push(TaskSessionRecord {
                    task_session_id: id,
                    label: if entry.title.trim().is_empty() {
                        preset.into()
                    } else {
                        entry.title.clone()
                    },
                    harness: Some(HarnessSelection {
                        kind: HarnessKind::TerminalPreset {
                            preset_name: preset.into(),
                        },
                        model: None,
                    }),
                    conversation: Some(conversation),
                    objective_delivery: ObjectiveDeliveryState::Unknown,
                    worker: None,
                    extra: Default::default(),
                    launch_identity: None,
                    created_at: timestamp.clone(),
                    updated_at: timestamp.clone(),
                });
            }
            if task.sessions.len() != before {
                task.updated_at = timestamp.clone();
                changed.push(task);
            }
        }
        if changed.is_empty() {
            return;
        }
        // shortcut: synchronous task-store write on the UI thread, as v6's other task-store writers and Iced; move all writers to one background path together if tasks.json grows large.
        match self
            .writable_store()
            .and_then(|s| s.replace_many(changed).map_err(|e| e.to_string()))
        {
            Ok(()) => cx.notify(),
            Err(error) => {
                eprintln!("GitTerm V6 could not link task conversation history: {error}");
                self.notice = Some(error);
                cx.notify();
            }
        }
    }
}

/// Called when the fact-bearing local index is applied, never reads transcripts.
pub(crate) fn chat_index_loaded(index: &[ChatIndexEntry], cx: &mut App) {
    let Some(host) = cx.try_global::<GpuiTaskHost>().map(|h| h.0.clone()) else {
        return;
    };
    let open = cx
        .try_global::<crate::work_sidebar::IcedWorkSource>()
        .map(|source| {
            source
                .workspaces
                .iter()
                .flat_map(|w| &w.tabs)
                .filter_map(|tab| {
                    Some((
                        tab.chat_session_id.clone()?,
                        (tab.task_id.clone()?, tab.task_session_id.clone()?),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    host.update(cx, |host, cx| {
        host.sync_task_sessions_from_chat_index(index, &open, cx)
    });
}
