//! Iced's task startup and stable-prompt watchdogs (main.rs:12902).
use super::*;
use gitterm_core::{
    find::{codex_message, codex_meta_is_subagent},
    tasks::{
        HarnessConversationBackend, HarnessConversationRef, HarnessKind, ObjectiveDeliveryState,
        TaskHandoff,
    },
    workers::PromptWatch,
};
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Read},
    time::Instant,
};

#[derive(Default)]
pub(super) struct Watchdog {
    reported: bool,
    probing: bool,
    pub(super) prompt: PromptWatch,
}

#[derive(Clone)]
pub(crate) struct TerminalConversationFound {
    pub session_id: String,
    pub conversation_id: String,
}
impl gpui::EventEmitter<TerminalConversationFound> for TaskHostOwner {}

impl TaskHostOwner {
    pub(super) fn poll_task_watchdogs(&mut self, cx: &mut Context<Self>) {
        self.poll_task_watchdogs_at(Instant::now(), cx);
    }

    pub(crate) fn poll_task_watchdogs_at(&mut self, now: Instant, cx: &mut Context<Self>) {
        if !self.task_store_ready(cx) {
            self.defer_task_store(cx, move |owner, cx| owner.poll_task_watchdogs_at(now, cx));
            return;
        }
        // Iced's Tick subscription is five seconds (main.rs:23610).
        if now.saturating_duration_since(self.task_watchdog_poll) < Duration::from_secs(5) {
            return;
        }
        self.task_watchdog_poll = now;
        let Some(store) = self.host.store().as_ref() else {
            return;
        };
        let settings = crate::workspace_config::load_iced_settings_from(&self.iced_config);
        let mut probes = Vec::new();
        let mut waiting = Vec::new();
        for (id, launched) in &mut self.launched {
            let Some(task) = store.get(&launched.task_id) else {
                continue;
            };
            let Some(session) = task.sessions.iter().find(|s| &s.task_session_id == id) else {
                continue;
            };
            let Some(view) = launched.view.upgrade() else {
                continue;
            };
            if session.objective_delivery == ObjectiveDeliveryState::Pending {
                let backend = session
                    .conversation
                    .as_ref()
                    .map(|c| c.backend)
                    .or_else(|| {
                        let HarnessKind::TerminalPreset { preset_name } =
                            &session.harness.as_ref()?.kind
                        else {
                            return None;
                        };
                        settings
                            .agent_presets
                            .iter()
                            .find(|p| &p.name == preset_name)
                            .and_then(|p| {
                                match gitterm_core::workers::provider_for_command(&p.command) {
                                    gitterm_core::workers::WorkerProvider::Codex => {
                                        Some(HarnessConversationBackend::Codex)
                                    }
                                    gitterm_core::workers::WorkerProvider::Claude => {
                                        Some(HarnessConversationBackend::Claude)
                                    }
                                    _ => None,
                                }
                            })
                    });
                let unconfirmable_claude = backend == Some(HarnessConversationBackend::Claude)
                    && session.conversation.is_none();
                if let Some(backend) = backend.filter(|_| !unconfirmable_claude)
                    && !launched.watchdog.probing
                {
                    launched.watchdog.probing = true;
                    probes.push((
                        task.task_id.clone(),
                        launched.cwd.clone(),
                        session.clone(),
                        backend,
                    ));
                }
            } else if !launched.watchdog.reported
                && launched.live.is_some()
                && active_worker(store, &task.task_id, id)
                && let Some(text) = view.read(cx).backend().get_all_text()
            {
                let screen = screen_tail(&text);
                if launched.watchdog.prompt.observe(&screen, now) {
                    waiting.push((
                        task.task_id.clone(),
                        id.clone(),
                        "Worker waiting at a prompt for 60 seconds without progress".to_string(),
                    ));
                }
            }
        }
        for (task, session, message) in waiting {
            self.report_task_watchdog(&task, &session, message, cx);
        }
        for (task, session_cwd, session, backend) in probes {
            cx.spawn(async move |owner: gpui::WeakEntity<Self>, cx| {
                let id = session.task_session_id.clone();
                let result = cx
                    .background_executor()
                    .spawn(
                        async move { started_task_conversation(&session_cwd, &session, backend) },
                    )
                    .await;
                let _ = owner.update(cx, |owner, cx| {
                    owner.task_startup_checked(&task, &id, result, cx)
                });
            })
            .detach();
        }
    }

    fn task_startup_checked(
        &mut self,
        task_id: &str,
        session_id: &str,
        result: Result<Option<HarnessConversationRef>, String>,
        cx: &mut Context<Self>,
    ) {
        if !self.task_store_ready(cx) {
            let task_id = task_id.to_owned();
            let session_id = session_id.to_owned();
            let persist_task = task_id.clone();
            let persist_session = session_id.clone();
            let found = result.as_ref().ok().cloned().flatten();
            self.defer_task_host_persistence(
                cx,
                move |owner, cx| owner.task_startup_checked(&task_id, &session_id, result, cx),
                move |host, facts| {
                    if facts.terminals.contains_key(&persist_session)
                        && let Some(conversation) = found
                    {
                        save_startup_conversation(
                            host.store_mut().as_mut().ok_or(STORE_UNAVAILABLE)?,
                            &persist_task,
                            &persist_session,
                            conversation,
                            &chrono::Utc::now().to_rfc3339(),
                        )?;
                    }
                    Ok(())
                },
            );
            return;
        }
        if self.is_shut_down() {
            return;
        }
        let Some(launched) = self.launched.get_mut(session_id) else {
            return;
        };
        launched.watchdog.probing = false;
        let Some(session) = self
            .host
            .store()
            .as_ref()
            .and_then(|s| s.get(task_id))
            .and_then(|task| {
                task.sessions
                    .iter()
                    .find(|s| s.task_session_id == session_id)
            })
            .filter(|s| s.objective_delivery == ObjectiveDeliveryState::Pending)
            .cloned()
        else {
            return;
        };
        let now = chrono::Utc::now();
        match result {
            Ok(Some(conversation)) => {
                if let Err(error) = self.writable_store().and_then(|store| {
                    save_startup_conversation(
                        store,
                        task_id,
                        session_id,
                        conversation.clone(),
                        &now.to_rfc3339(),
                    )
                }) {
                    eprintln!("[tasks] confirm startup {task_id}/{session_id}: {error}");
                    self.notice = Some(error);
                    return;
                }
                if let Some(view) = self.launched.get(session_id).and_then(|l| l.view.upgrade()) {
                    self.terminal_conversations
                        .insert(conversation.session_id.clone(), view.downgrade());
                }
                cx.emit(TerminalConversationFound {
                    session_id: session_id.into(),
                    conversation_id: conversation.session_id,
                });
                cx.notify();
            }
            result => {
                let elapsed = chrono::DateTime::parse_from_rfc3339(&session.created_at)
                    .map(|start| now.signed_duration_since(start).num_seconds().max(0) as u64);
                if let Err(error) = elapsed {
                    self.report_task_watchdog(
                        task_id,
                        session_id,
                        format!(
                            "Cannot verify worker startup: invalid session start time: {error}"
                        ),
                        cx,
                    );
                    return;
                }
                if elapsed
                    .is_ok_and(|elapsed| gitterm_core::workers::startup_timed_out(elapsed, false))
                {
                    let detail = result.err().map(|e| format!("; {e}")).unwrap_or_default();
                    self.report_task_watchdog(task_id, session_id, format!("Worker stuck at startup: no harness session appeared within 30 seconds{detail}"), cx);
                }
            }
        }
    }

    fn report_task_watchdog(
        &mut self,
        task_id: &str,
        session_id: &str,
        message: String,
        cx: &mut Context<Self>,
    ) {
        let Some(launched) = self.launched.get(session_id) else {
            return;
        };
        if launched.watchdog.reported {
            return;
        }
        let Some(store) = self.host.store().as_ref() else {
            return;
        };
        if !active_worker(store, task_id, session_id) {
            return;
        }
        let screen = launched
            .view
            .upgrade()
            .and_then(|view| view.read(cx).backend().get_all_text())
            .map(|t| screen_tail(&t))
            .unwrap_or_default();
        let handoff = TaskHandoff {
            summary: format!("{message}\n\nScreen tail:\n{screen}"),
            decisions: vec![
                "Watchdog reported the waiting worker without sending terminal input".into(),
            ],
            next_steps: vec![
                "Inspect the worker tab and resolve the prompt or relaunch the session".into(),
            ],
            blockers: vec![message],
            updated_at: chrono::Utc::now().to_rfc3339(),
            updated_by_session_id: Some(session_id.into()),
        };
        let timestamp = handoff.updated_at.clone();
        match self.writable_store().and_then(|store| {
            gitterm_core::delegations::record_watchdog_handoff(
                store, task_id, session_id, handoff, &timestamp,
            )
        }) {
            Ok(Some(id)) => {
                self.launched.get_mut(session_id).unwrap().watchdog.reported = true;
                if let Err(error) = self.writable_store().and_then(|store| {
                    store
                        .record_lifecycle_signal(
                            task_id,
                            TaskLifecycle::WaitingForInput,
                            None,
                            &timestamp,
                        )
                        .map_err(|e| e.to_string())
                }) {
                    eprintln!("[delegation] {id}: task lifecycle not updated: {error}");
                }
                self.worker_reported_live(session_id, false);
                self.request_finished_task_prs(&id, cx);
                if let Some(parent) = self
                    .host
                    .store()
                    .as_ref()
                    .and_then(|s| s.delegation(&id))
                    .map(|d| d.parent.session_uid.clone())
                {
                    cx.defer(move |cx| {
                        crate::notifications::worker_reported(&parent, HandoffStatus::Blocked, cx)
                    });
                }
                cx.notify();
            }
            Ok(None) => {}
            Err(error) => {
                eprintln!("[tasks] report watchdog for {task_id}/{session_id}: {error}");
                self.notice = Some(error);
            }
        }
    }
}

fn active_worker(store: &TaskStore, task: &str, session: &str) -> bool {
    store.open_worker_delegations(task).iter().any(|d| d.status.is_active() && matches!(&d.child,
        gitterm_core::tasks::DelegationChild::TaskSession { task_session_id: Some(id), .. } if id == session))
}
fn screen_tail(text: &str) -> String {
    let mut lines: Vec<_> = text.trim_end().lines().rev().take(32).collect();
    lines.reverse();
    lines
        .iter()
        .map(|l| l.chars().take(240).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

fn claude_session_path_under(projects: &Path, session_id: &str) -> Option<PathBuf> {
    let file_name = format!("{session_id}.jsonl");
    std::fs::read_dir(projects)
        .ok()?
        .flatten()
        .map(|entry| entry.path().join(&file_name))
        .find(|path| path.is_file())
}

pub fn task_session_marker(session_id: &str) -> String {
    format!("GitTerm task session: {session_id}")
}

/// Probe the local-day rollout files around launch time. This is independent
/// of the Chats view/index and must run off the UI thread.
pub fn started_task_conversation(
    cwd: &Path,
    session: &gitterm_core::tasks::TaskSessionRecord,
    backend: gitterm_core::tasks::HarnessConversationBackend,
) -> Result<Option<gitterm_core::tasks::HarnessConversationRef>, String> {
    let home = dirs::home_dir()
        .ok_or_else(|| "Cannot locate home to verify worker startup".to_string())?;
    started_task_conversation_under(&home, cwd, session, backend)
}

fn started_task_conversation_under(
    home: &Path,
    cwd: &Path,
    session: &gitterm_core::tasks::TaskSessionRecord,
    backend: gitterm_core::tasks::HarnessConversationBackend,
) -> Result<Option<gitterm_core::tasks::HarnessConversationRef>, String> {
    started_task_conversation_under_local_date(
        home,
        cwd,
        session,
        backend,
        chrono::Local::now().date_naive(),
    )
}

fn started_task_conversation_under_local_date(
    home: &Path,
    cwd: &Path,
    session: &gitterm_core::tasks::TaskSessionRecord,
    backend: gitterm_core::tasks::HarnessConversationBackend,
    local_date: chrono::NaiveDate,
) -> Result<Option<gitterm_core::tasks::HarnessConversationRef>, String> {
    use gitterm_core::tasks::{HarnessConversationBackend as Backend, HarnessConversationRef};
    if let Some(conversation) = &session.conversation
        && conversation.backend == Backend::Claude
    {
        return Ok(claude_session_path_under(
            &home.join(".claude/projects"),
            &conversation.session_id,
        )
        .map(|_| conversation.clone()));
    }
    if backend != Backend::Codex {
        return Ok(None);
    }
    let started = chrono::DateTime::parse_from_rfc3339(&session.created_at).map_err(|error| {
        format!(
            "session {} has invalid start time: {error}",
            session.task_session_id
        )
    })?;
    let root = home.join(".codex/sessions");
    let dates = [
        local_date,
        local_date - chrono::Duration::days(1),
        local_date + chrono::Duration::days(1),
    ];
    for date in dates {
        let day = root.join(date.format("%Y/%m/%d").to_string());
        let files = match std::fs::read_dir(&day) {
            Ok(files) => files,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("read startup sessions {}: {error}", day.display())),
        };
        for entry in files {
            let path = entry
                .map_err(|error| {
                    format!("read startup session entry in {}: {error}", day.display())
                })?
                .path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                continue;
            }
            if let Some(id) = started_codex_session(&path, cwd, &session.task_session_id, started)?
            {
                return Ok(Some(HarnessConversationRef {
                    backend: Backend::Codex,
                    session_id: id,
                }));
            }
        }
    }
    Ok(None)
}

fn started_codex_session(
    path: &Path,
    cwd: &Path,
    task_session_id: &str,
    started: chrono::DateTime<chrono::FixedOffset>,
) -> Result<Option<String>, String> {
    // shortcut: bounded initial rollout scan; increase if launch instructions
    // exceed 2 MiB before the initial prompt is recorded.
    let file = std::fs::File::open(path)
        .map_err(|error| format!("read startup session {}: {error}", path.display()))?;
    let reader = BufReader::new(file.take(2 * 1024 * 1024));
    let marker = task_session_marker(task_session_id);
    let mut id = None;
    for line in reader.lines() {
        let line =
            line.map_err(|error| format!("read startup session {}: {error}", path.display()))?;
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) == Some("session_meta") {
            let Some(payload) = value.get("payload") else {
                return Ok(None);
            };
            let stamp = value
                .get("timestamp")
                .and_then(Value::as_str)
                .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok());
            if codex_meta_is_subagent(payload)
                || payload
                    .get("originator")
                    .and_then(Value::as_str)
                    .is_some_and(|origin| origin.contains("exec"))
                || payload
                    .get("cwd")
                    .and_then(Value::as_str)
                    .and_then(|path| std::fs::canonicalize(path).ok())
                    != std::fs::canonicalize(cwd).ok()
                || stamp.is_none_or(|stamp| stamp < started)
            {
                return Ok(None);
            }
            id = payload
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        if let Some((true, text)) = codex_message(&value)
            && text.lines().any(|line| line == marker)
        {
            return Ok(id);
        }
    }
    Ok(None)
}

fn save_startup_conversation(
    store: &mut TaskStore,
    task_id: &str,
    session_id: &str,
    conversation: HarnessConversationRef,
    now: &str,
) -> Result<(), String> {
    let Some(mut session) = store
        .get(task_id)
        .and_then(|task| {
            task.sessions
                .iter()
                .find(|s| s.task_session_id == session_id)
        })
        .filter(|s| s.objective_delivery == ObjectiveDeliveryState::Pending)
        .cloned()
    else {
        return Ok(());
    };
    session.objective_delivery = ObjectiveDeliveryState::Delivered;
    session.conversation = Some(conversation);
    session.updated_at = now.into();
    store
        .upsert_session(task_id, session, now)
        .map_err(|e| e.to_string())
}
