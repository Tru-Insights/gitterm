//! Startup transcript confirmation and stable-prompt watchdogs, polled by the agent.
use super::*;
use crate::{
    find::{codex_message, codex_meta_is_subagent},
    tasks::{
        HarnessConversationBackend, HarnessConversationRef, ObjectiveDeliveryState, TaskHandoff,
        TaskLifecycle, TaskStore,
    },
};
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    time::Instant,
};

impl<W: WorkerTerminals, D: DeliverySink> Executor<W, D> {
    pub async fn poll_task_watchdogs_at(
        &mut self,
        home: &Path,
        now: Instant,
        utc: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), String> {
        if self.workers.watchdog_poll.is_some_and(|previous| {
            now.saturating_duration_since(previous) < Duration::from_secs(5)
        }) {
            return Ok(());
        }
        self.workers.watchdog_poll = Some(now);
        let Some(store) = self.host.store().as_ref() else {
            return Ok(());
        };
        let mut probes = Vec::new();
        let mut waiting = Vec::new();
        for (id, worker) in &mut self.workers.launched {
            if worker.exited {
                continue;
            }
            let Some(task) = store.get(&worker.task_id) else {
                continue;
            };
            let Some(session) = task
                .sessions
                .iter()
                .find(|session| &session.task_session_id == id)
            else {
                continue;
            };
            if session.objective_delivery == ObjectiveDeliveryState::Pending {
                let backend = session
                    .conversation
                    .as_ref()
                    .map(|conversation| conversation.backend)
                    .or(worker.backend);
                let unconfirmable_claude = backend == Some(HarnessConversationBackend::Claude)
                    && session.conversation.is_none();
                if let Some(backend) = backend.filter(|_| !unconfirmable_claude) {
                    probes.push((
                        task.task_id.clone(),
                        worker.cwd.clone(),
                        session.clone(),
                        backend,
                    ));
                }
            } else if !worker.managed_acp
                && !worker.watchdog_reported
                && worker.live.is_some()
                && active_worker(store, &task.task_id, id)
            {
                let screen = screen_tail(&self.terminals.screen_text(&worker.id)?);
                if worker.prompt.observe(&screen, now) {
                    waiting.push((
                        task.task_id.clone(),
                        id.clone(),
                        "Worker waiting at a prompt for 60 seconds without progress".to_string(),
                    ));
                }
            }
        }
        for (task, session, message) in waiting {
            self.report_task_watchdog(&task, &session, message, utc)?;
        }
        for (task, cwd, session, backend) in probes {
            let id = session.task_session_id.clone();
            let home = home.to_path_buf();
            let result = tokio::task::spawn_blocking(move || {
                started_task_conversation_under(&home, &cwd, &session, backend)
            })
            .await
            .map_err(|error| format!("worker startup probe failed: {error}"))?;
            self.task_startup_checked(&task, &id, result, utc)?;
        }
        Ok(())
    }

    pub fn task_startup_checked(
        &mut self,
        task: &str,
        id: &str,
        result: Result<Option<HarnessConversationRef>, String>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), String> {
        if !self.workers.launched.contains_key(id) {
            return Ok(());
        }
        let Some(mut session) = self
            .host
            .store()
            .as_ref()
            .and_then(|store| store.get(task))
            .and_then(|task| {
                task.sessions
                    .iter()
                    .find(|session| session.task_session_id == id)
            })
            .filter(|session| session.objective_delivery == ObjectiveDeliveryState::Pending)
            .cloned()
        else {
            return Ok(());
        };
        match result {
            Ok(Some(conversation)) => {
                session.objective_delivery = ObjectiveDeliveryState::Delivered;
                session.conversation = Some(conversation);
                session.updated_at = now.to_rfc3339();
                self.host
                    .store_mut()
                    .as_mut()
                    .ok_or("GitTerm's task store is unavailable")?
                    .upsert_session(task, session, &now.to_rfc3339())
                    .map_err(|error| error.to_string())?;
            }
            result => {
                let elapsed = match chrono::DateTime::parse_from_rfc3339(&session.created_at) {
                    Ok(start) => now.signed_duration_since(start).num_seconds().max(0) as u64,
                    Err(error) => {
                        return self.report_task_watchdog(
                            task,
                            id,
                            format!(
                                "Cannot verify worker startup: invalid session start time: {error}"
                            ),
                            now,
                        )
                    }
                };
                if crate::workers::startup_timed_out(elapsed, false) {
                    let detail = result
                        .err()
                        .map(|error| format!("; {error}"))
                        .unwrap_or_default();
                    self.report_task_watchdog(task, id, format!("Worker stuck at startup: no harness session appeared within 30 seconds{detail}"), now)?;
                }
            }
        }
        Ok(())
    }

    fn report_task_watchdog(
        &mut self,
        task: &str,
        id: &str,
        message: String,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), String> {
        let Some(worker) = self.workers.launched.get(id) else {
            return Ok(());
        };
        if worker.watchdog_reported {
            return Ok(());
        }
        let Some(store) = self.host.store().as_ref() else {
            return Ok(());
        };
        if !active_worker(store, task, id) {
            return Ok(());
        }
        let screen = screen_tail(&self.terminals.screen_text(&worker.id)?);
        let handoff = TaskHandoff {
            summary: format!("{message}\n\nScreen tail:\n{screen}"),
            decisions: vec![
                "Watchdog reported the waiting worker without sending terminal input".into(),
            ],
            next_steps: vec![
                "Inspect the worker tab and resolve the prompt or relaunch the session".into(),
            ],
            blockers: vec![message],
            updated_at: now.to_rfc3339(),
            updated_by_session_id: Some(id.into()),
        };
        let store = self
            .host
            .store_mut()
            .as_mut()
            .ok_or("GitTerm's task store is unavailable")?;
        if let Some(delegation) = crate::delegations::record_watchdog_handoff(
            store,
            task,
            id,
            handoff,
            &now.to_rfc3339(),
        )? {
            self.workers.launched.get_mut(id).unwrap().watchdog_reported = true;
            self.workers.worker_reported_live(id, false);
            store
                .record_lifecycle_signal(
                    task,
                    TaskLifecycle::WaitingForInput,
                    None,
                    &now.to_rfc3339(),
                )
                .map_err(|error| error.to_string())?;
            self.request_finished_prs(&delegation);
        }
        Ok(())
    }

    pub fn expire_worker_limits_at(
        &mut self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), String> {
        let Some(store) = self.host.store().as_ref() else {
            return Ok(());
        };
        let expired: Vec<_> = store
            .delegations()
            .iter()
            .filter(|delegation| delegation.status.is_active())
            .filter_map(|delegation| {
                let crate::tasks::DelegationChild::TaskSession {
                    task_id,
                    task_session_id: Some(session),
                    ..
                } = &delegation.child else {
                    return None;
                };
                // The saved Close deadline also applies to a recovered session
                // whose guard no longer has a tab owned by this executor.
                if let Some(deadline) = delegation.acp_close_deadline_unix_ms {
                    return (now.timestamp_millis() >= deadline).then(|| (
                        delegation.delegation_id.clone(),
                        session.clone(),
                        "Antigravity worker session exceeded its finishing deadline".into(),
                    ));
                }
                self.workers.launched.get(session)?;
                let expired = match store.worker_time_limit(&delegation.delegation_id) {
                    Ok(Some(timer)) => timer.remaining(now.timestamp_millis()).is_zero(),
                    Ok(None) => false,
                    Err(error) => {
                        eprintln!("[delegation] cannot restore worker time limit: {error}; stopping worker");
                        true
                    }
                };
                expired.then(|| (
                    delegation.delegation_id.clone(),
                    session.clone(),
                    crate::delegations::time_limit_message(
                        delegation.options.time_limit_minutes.unwrap_or_default(),
                        store.get(task_id).and_then(|task| task.worktree.path.as_deref()),
                        true,
                    ),
                ))
            })
            .collect();
        let mut errors = Vec::new();
        for (id, session, message) in expired {
            if let Err(error) = self
                .host
                .store_mut()
                .as_mut()
                .unwrap()
                .stop_delegation_at_time_limit(&id, message, &now.to_rfc3339())
            {
                errors.push(format!("expire worker {id}: {error}"));
            } else {
                if self
                    .workers
                    .launched
                    .get(&session)
                    .is_some_and(|worker| worker.managed_acp)
                {
                    self.workers.accept_worker_report(&session, true);
                }
                self.request_finished_prs(&id);
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

fn active_worker(store: &TaskStore, task: &str, session: &str) -> bool {
    store.open_worker_delegations(task).iter().any(|d| d.status.is_active() && matches!(&d.child,
        crate::tasks::DelegationChild::TaskSession { task_session_id: Some(id), .. } if id == session))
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
pub fn started_task_conversation_under(
    home: &Path,
    cwd: &Path,
    session: &crate::tasks::TaskSessionRecord,
    backend: crate::tasks::HarnessConversationBackend,
) -> Result<Option<crate::tasks::HarnessConversationRef>, String> {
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
    session: &crate::tasks::TaskSessionRecord,
    backend: crate::tasks::HarnessConversationBackend,
    local_date: chrono::NaiveDate,
) -> Result<Option<crate::tasks::HarnessConversationRef>, String> {
    use crate::tasks::{HarnessConversationBackend as Backend, HarnessConversationRef};
    if let Some(conversation) = session
        .conversation
        .as_ref()
        .filter(|conversation| conversation.backend == Backend::Claude)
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
        if let Some((true, text)) = codex_message(&value) {
            if text.lines().any(|line| line == marker) {
                return Ok(id);
            }
        }
    }
    Ok(None)
}
