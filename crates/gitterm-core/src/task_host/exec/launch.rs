//! Worker launch/publication, queue promotion and birth-checked final closure.
use super::{workers_state::Launched, *};
use crate::{
    plan_limits::{queued_limit_text, Provider},
    preview::service::{Access, Class},
    settings::DesktopSettings,
    task_commands::{SessionLaunch, TaskMutationFacts, TaskPreset},
    task_host::{
        launch::WORKER_LAUNCH_COMMAND, LaunchAdmission, LaunchPolicy, LaunchRequest,
        LaunchedSession, LinkedSession, Promotion, TaskSessionLiveState, TaskSessionOutcome,
    },
    tasks::{
        ExecutorTarget, HarnessConversationBackend, HarnessConversationRef, HarnessKind,
        HarnessSelection, ObjectiveDeliveryState, TaskLifecycle, TaskWorktreeState,
        WorkspaceLocationIdentity,
    },
    workers::{provider_for_command, WorkerProvider},
};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::Instant,
};

/// Fresh launch inputs supplied by ingress. `env` includes the task MCP base
/// URL/token and optional browser environment, before binding the new caller.
/// Home is explicit so fixture launches/probes cannot fall back to a real home.
pub struct LaunchContext<'a> {
    pub settings: &'a DesktopSettings,
    pub env: &'a [(String, String)],
    pub notify_endpoint: &'a str,
    pub home: &'a Path,
    pub caller: Option<&'a str>,
    pub codex_runs: usize,
    /// Existing browser command adapter; core has no browser dependency.
    pub configure_browser: fn(&str, &str) -> String,
    #[cfg(test)]
    pub(crate) test_executable: Option<&'a Path>,
}

#[derive(Debug)]
pub enum Started {
    Session(serde_json::Value),
    Queued(usize),
}

enum WorkerObjective<'a> {
    New(Option<&'a str>),
    Resume { interrupted: bool },
}

const RESUME_PROMPT: &str = "The GitTerm agent restarted while you were working. Continue the task from where you stopped and report back as before.";

fn folder_recovery_refusal(
    title: &str,
    reason: Option<&crate::tasks::WorkerRecoveryReason>,
) -> String {
    let mut message = format!(
        "GitTerm could not confirm that an earlier worker in this folder has stopped, so it will not start another one there. Task: {title}. Wait for GitTerm to confirm the worker has stopped."
    );
    if reason.is_none_or(|reason| reason.owner_release_allowed()) {
        message.push_str(" If the task details offer Release folder, use it after verifying the folder is safe to reuse.");
    }
    message
}

#[derive(Default)]
struct WorkerUsage {
    slot_holders: Vec<String>,
    claude: usize,
    codex: usize,
}

impl WorkerUsage {
    fn provider_count(&self, provider: Provider) -> usize {
        match provider {
            Provider::Claude => self.claude,
            Provider::Codex => self.codex,
        }
    }
}

fn holds_local_slot(task: &crate::tasks::TaskRecord) -> bool {
    task.executor == ExecutorTarget::Local && task.lifecycle == TaskLifecycle::Running
}

async fn verify_launch_checkout(task: &crate::tasks::TaskRecord) -> Result<(), String> {
    let WorkspaceLocationIdentity::Local { directory } = &task.workspace.location else {
        return Err("Task checkout is not local".into());
    };
    let repository = directory.clone();
    let common_dir = task.repository.common_dir.clone();
    let worktree = task
        .worktree
        .path
        .clone()
        .ok_or("Task has no prepared checkout")?;
    super::effects::blocking(move || {
        crate::task_worktree::verify_worker_checkout(&repository, &common_dir, &worktree)
    })
    .await
}

impl<W: WorkerTerminals, D: DeliverySink> Executor<W, D> {
    /// Must run before any worker is spawned. Repeated initialization preserves
    /// the one lossless receiver; the constructor itself remains side-effect free.
    pub fn initialize_workers(&mut self) -> Result<(), String> {
        if self.workers.exits.is_none() {
            self.workers.exits = Some(self.terminals.take_exit_events()?);
            self.workers.plan_limits = crate::limits::PlanLimitsState::load(self.host.work_root());
        }
        Ok(())
    }

    pub fn worker_launch_facts(&self, settings: &DesktopSettings) -> TaskMutationFacts {
        self.worker_launch_facts_with_slots(settings, self.worker_slot_holders())
    }

    fn worker_launch_facts_with_slots(
        &self,
        settings: &DesktopSettings,
        slot_holders: Vec<String>,
    ) -> TaskMutationFacts {
        TaskMutationFacts {
            sessions: self
                .callers
                .chat_sessions()
                .into_iter()
                .chain(self.workers.session_states())
                .collect(),
            working_sessions: self.workers.working_sessions(),
            presets: settings
                .agent_presets
                .iter()
                .map(|preset| TaskPreset {
                    name: preset.name.clone(),
                    command: preset.command.clone(),
                })
                .collect(),
            slot_holders,
            queue: self
                .host
                .launch_queue()
                .iter()
                .map(|entry| entry.task_id.clone())
                .collect(),
            concurrency_limit: settings.max_concurrent_local_tasks,
            directories: self.host.store().as_ref().map_or_else(Vec::new, |store| {
                store
                    .tasks()
                    .iter()
                    .filter_map(|task| task.worktree.path.as_ref())
                    .filter(|path| path.is_dir())
                    .cloned()
                    .collect()
            }),
            ..Default::default()
        }
    }

    pub fn worker_slot_holders(&self) -> Vec<String> {
        self.working_worker_usage().slot_holders
    }

    fn working_worker_usage(&self) -> WorkerUsage {
        let store = self.host.store().as_ref();
        let mut usage = WorkerUsage::default();
        for worker in self.workers.launched.values().filter(|worker| {
            !worker.exited && crate::task_host::worker_session_is_working(store, &worker.worker())
        }) {
            match worker.provider {
                Some(Provider::Claude) => usage.claude += 1,
                Some(Provider::Codex) => usage.codex += 1,
                None => {}
            }
            if store
                .and_then(|store| store.get(&worker.task_id))
                .is_some_and(holds_local_slot)
            {
                usage.slot_holders.push(worker.task_id.clone());
            }
        }
        usage.slot_holders.sort();
        usage.slot_holders.dedup();
        usage
    }

    fn may_fill_worker_slots(&self, limit: usize) -> bool {
        let Some(store) = self.host.store().as_ref() else {
            return false;
        };
        // Finality can only shrink this upper bound. Sessions of the same
        // running task share one local slot regardless of their provider.
        let mut tasks: HashSet<_> = self
            .workers
            .launched
            .values()
            .filter(|worker| {
                !worker.exited
                    && crate::task_host::worker_session_is_working(None, &worker.worker())
            })
            .map(|worker| worker.task_id.as_str())
            .collect();
        // When capacity is possible, match through the task records once.
        // Looking up each live worker separately would rescan the task list.
        tasks.len() >= limit
            && store
                .tasks()
                .iter()
                .filter(|task| holds_local_slot(task) && tasks.remove(task.task_id.as_str()))
                .take(limit)
                .count()
                == limit
    }

    /// Live workers spending `provider`, for plan limits and headless-run
    /// admission (the shell's `running_workers`): provider captured at launch
    /// (never re-derived from today's presets), not exited, and
    /// `worker_session_is_working`.
    pub fn running_worker_count(&self, provider: Provider) -> usize {
        self.workers
            .launched
            .values()
            .filter(|worker| {
                worker.provider == Some(provider)
                    && !worker.exited
                    && crate::task_host::worker_session_is_working(
                        self.host.store().as_ref(),
                        &worker.worker(),
                    )
            })
            .count()
    }

    pub async fn launch_worker(
        &mut self,
        launch: &SessionLaunch,
        context: &LaunchContext<'_>,
    ) -> Result<Started, String> {
        self.launch_worker_at(launch, context, None, None, None)
            .await
    }

    pub async fn launch_delegated_worker(
        &mut self,
        launch: &SessionLaunch,
        context: &LaunchContext<'_>,
        caller_guard: Option<&crate::delegation_state::Caller>,
    ) -> Result<Started, String> {
        self.launch_worker_at(launch, context, None, caller_guard, None)
            .await
    }

    async fn launch_worker_at(
        &mut self,
        launch: &SessionLaunch,
        context: &LaunchContext<'_>,
        queued_preset: Option<Option<usize>>,
        caller_guard: Option<&crate::delegation_state::Caller>,
        assessed_usage: Option<WorkerUsage>,
    ) -> Result<Started, String> {
        self.check_worktree_cleanup(&launch.task_id)?;
        self.initialize_workers()?;
        let exits = self.drain_worker_exits()?;
        let usage = assessed_usage
            .filter(|_| exits == 0)
            .unwrap_or_else(|| self.working_worker_usage());
        let uid = caller_guard
            .map(|guard| guard.tab.session_uid.as_str())
            .or(context.caller);
        let caller = uid.map(|uid| self.callers.caller(uid)).transpose()?;
        let missing = || format!("Task {} is not available", launch.task_id);
        let store = self.host.store().as_ref().ok_or_else(missing)?;
        let task = store.get(&launch.task_id).cloned().ok_or_else(missing)?;
        if task.lifecycle == TaskLifecycle::Archived {
            return Err("Archived tasks cannot start workers".into());
        }
        if let Some(fence) = task.worker_recovery_fences.first() {
            return Err(folder_recovery_refusal(&task.title, Some(&fence.reason)));
        }
        if launch.origin == crate::task_host::TaskLaunchOrigin::User {
            if let Some(path) = &task.worktree.path {
                if let Some((owner, fence)) = store
                    .tasks()
                    .iter()
                    .filter(|owner| owner.worktree.path.as_ref() == Some(path))
                    .find_map(|owner| {
                        owner
                            .worker_recovery_fences
                            .first()
                            .map(|fence| (owner, fence))
                    })
                {
                    return Err(folder_recovery_refusal(&owner.title, Some(&fence.reason)));
                }
            }
        }
        self.check_worker_drain(&task)?;
        if store.worker_requiring_recovery(&launch.task_id).is_some() {
            return Err(folder_recovery_refusal(&task.title, None));
        }
        let worktree = task
            .worktree
            .path
            .clone()
            .ok_or_else(|| format!("Task {} has no prepared worktree to resume", task.title))?;
        if task.worktree.state != TaskWorktreeState::Ready || !worktree.is_dir() {
            return Err(format!(
                "Task {} worktree is not ready at {}",
                task.title,
                worktree.display()
            ));
        }
        let WorkspaceLocationIdentity::Local { ref directory } = task.workspace.location else {
            return Err("Remote task sessions require the later remote-executor slice".into());
        };
        let captured = self.callers.task_caller_guard(uid)?;
        if caller_guard.is_some_and(|expected| captured.as_ref() != Some(expected)) {
            return Err("The calling GitTerm tab changed before worker launch".into());
        }
        let caller_guard = caller_guard.or(captured.as_ref());
        let facts =
            self.worker_launch_facts_with_slots(context.settings, usage.slot_holders.clone());
        // The reducer resolves explicit preset names with the shell's matching rules.
        let preset_idx = if let Some(index) = queued_preset {
            index
        } else {
            match self
                .host
                .reduce_mutation(
                    crate::task_commands::TaskMutationCommand {
                        reply: None,
                        mutation: crate::task_commands::TaskMutation::LaunchSession(launch.clone()),
                    },
                    &facts,
                )
                .action?
            {
                crate::task_commands::TaskMutationAction::LaunchSession {
                    preset_index, ..
                } => preset_index,
                crate::task_commands::TaskMutationAction::QueueSession { preset_index, .. } => {
                    Some(preset_index)
                }
                _ => unreachable!("launch decision"),
            }
        };
        let (mut command, label, mut harness, backend) = match preset_idx {
            Some(index) => {
                let preset = context
                    .settings
                    .agent_presets
                    .get(index)
                    .ok_or("The selected agent preset is unavailable")?;
                (
                    Some(preset.command.clone()),
                    preset.name.clone(),
                    Some(HarnessSelection {
                        kind: HarnessKind::TerminalPreset {
                            preset_name: preset.name.clone(),
                        },
                        model: None,
                    }),
                    preset_backend(&preset.name, &preset.command),
                )
            }
            None => (None, "Terminal".into(), None, None),
        };
        let worker = command
            .as_ref()
            .and_then(|_| self.awaiting_worker(&launch.task_id, &label));
        let options = worker
            .as_ref()
            .map(|worker| worker.options.clone())
            .unwrap_or_default();
        self.check_worker_task_grant(caller_guard, &task, directory, &options.add_dirs)
            .await?;
        let model = worker.as_ref().and_then(|worker| worker.model.as_deref());
        if let (Some(value), Some(model)) = (&mut command, model) {
            *value = crate::workers::with_model_flag(value, model).map_err(|error| {
                format!("The worker model {model} cannot be passed to preset {label}: {error}")
            })?;
            if let Some(harness) = &mut harness {
                harness.model = Some(model.into());
            }
        }
        command = command
            .map(|value| {
                crate::workers::with_launch_options(&value, options.effort, &options.add_dirs)
            })
            .transpose()?;
        let (command, conversation_id) = command
            .map(|value| {
                let (value, id) = crate::workers::with_preassigned_session_id(&value);
                (Some(value), id)
            })
            .unwrap_or((None, None));
        let provider = command
            .as_deref()
            .and_then(crate::task_host::launch_provider);
        let launched_agent = command.is_some();
        let targets: Vec<_> = std::iter::once(worktree.clone())
            .chain(options.add_dirs.iter().cloned())
            .collect();
        let authorized = self
            .host
            .services()
            .authorize_targets(
                Class {
                    label: "task_launch_session",
                    access: Access::Process,
                },
                &targets,
            )
            .map_err(|denied| denied.notice().to_string())?;
        let evaluation = self.workers.plan_limits.evaluation_for_launch();
        let policy = LaunchPolicy {
            reason: evaluation.report.routing.reason.clone(),
            evaluation,
            running_workers: provider.map_or(0, |provider| usage.provider_count(provider)),
            codex_runs: context.codex_runs,
        };
        let ticket = match self.host.admit_launch(
            LaunchRequest {
                task_id: launch.task_id.clone(),
                preset_idx,
                preset_name: preset_idx.map(|_| label.clone()),
                origin: launch.origin,
                user_model_choice: launch.user_model_choice,
                caller_guard: caller_guard.cloned().map(Box::new),
                worker,
                provider,
                harness: harness.clone(),
                launched_agent,
                worktree: worktree.clone(),
            },
            policy,
            facts,
        )? {
            LaunchAdmission::Queued { position } => return Ok(Started::Queued(position)),
            LaunchAdmission::Open(ticket) => ticket,
        };
        let checked = verify_launch_checkout(&task).await;
        if let Err(error) = checked {
            self.host.abandon_launch(ticket);
            return Err(error);
        }
        if let Err(error) = self
            .check_worker_task_grant(caller_guard, &task, directory, &options.add_dirs)
            .await
        {
            self.host.abandon_launch(ticket);
            return Err(error);
        }
        let session_id = ticket.session_id().to_string();
        let guarded = self.terminals.uses_worker_guard();
        let managed_acp = guarded
            && ticket.worker().is_some()
            && command.as_deref().is_some_and(|command| {
                provider_for_command(command) == WorkerProvider::Antigravity
            });
        let worker_launch_command = if guarded { command.clone() } else { None };
        let prepared = self.prepare_worker_command(
            command,
            backend,
            &session_id,
            WorkerObjective::New(ticket.worker()),
            &task,
            context,
        );
        let (mut terminal, objective_delivery) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                self.host.abandon_launch(ticket);
                return Err(error);
            }
        };
        if managed_acp {
            // Let the ACP adapter's exit drain the guarded PTY too. The
            // interactive launch shell would otherwise stay at its prompt.
            if let Some(command) = terminal.env.get_mut("GITTERM_STARTUP_CMD") {
                command.insert_str(0, "exec ");
            }
            terminal.env.insert(
                crate::task_commands::mcp_protocol::ACP_WORKER_AUTO_REPORT_ENV.into(),
                "1".into(),
            );
        }
        let env = terminal
            .env
            .iter()
            .map(|(key, value)| (key.into(), value.into()))
            .collect::<Vec<_>>();
        let checked = self
            .host
            .services()
            .recheck(&authorized)
            .and_then(|()| {
                self.host
                    .services()
                    .recheck_git_work_trees(&authorized, &env)
            })
            .map_err(|denied| denied.notice().to_string());
        if let Err(error) = checked {
            self.host.abandon_launch(ticket);
            return Err(error);
        }
        if let Some(before) = &caller {
            let checked = self
                .callers
                .caller(&before.tab.session_uid)
                .and_then(|current| {
                    if current == *before {
                        Ok(())
                    } else {
                        Err("The calling GitTerm tab changed; request the delegation again".into())
                    }
                });
            if let Err(error) = checked {
                self.host.abandon_launch(ticket);
                return Err(error);
            }
        }
        if let Err(error) = verify_launch_checkout(&task).await {
            self.host.abandon_launch(ticket);
            return Err(error);
        }
        if let Err(error) = self
            .check_worker_task_grant(caller_guard, &task, directory, &options.add_dirs)
            .await
        {
            self.host.abandon_launch(ticket);
            return Err(error);
        }
        let id = match self.terminals.spawn(terminal, session_id.clone()).await {
            Ok(id) => id,
            Err(error) => {
                self.host.abandon_launch(ticket);
                return Err(error);
            }
        };
        // Capture the spawn identity before any async continuation. Never read
        // a stored launch_identity (or a later replacement identity) for signals.
        let mut identity = self.terminals.child_identity(&id);
        if guarded && matches!(identity, Ok(None)) {
            identity = Err("worker guard exited before launch was committed".into());
        }
        let checked = self
            .check_worker_task_grant(caller_guard, &task, directory, &options.add_dirs)
            .await
            .and_then(|()| {
                if let Some(before) = &caller {
                    if self.callers.caller(&before.tab.session_uid)? != *before {
                        return Err(
                            "The calling GitTerm tab changed; request the delegation again".into(),
                        );
                    }
                }
                self.host
                    .services()
                    .recheck(&authorized)
                    .map_err(|denied| denied.notice().to_string())
            });
        let timestamp = chrono::Utc::now().to_rfc3339();
        let conversation = conversation_id.map(|id| HarnessConversationRef {
            backend: backend.unwrap_or(HarnessConversationBackend::Claude),
            session_id: id,
        });
        let guarding_delegation = ticket.worker().map(str::to_owned);
        let published = match checked {
            Ok(()) if identity.is_ok() => self.host.publish_launch(
                ticket,
                LaunchedSession {
                    label: label.clone(),
                    harness,
                    conversation,
                    objective_delivery,
                    timestamp,
                    guarded_identity: if guarded {
                        identity.as_ref().ok().and_then(Clone::clone)
                    } else {
                        None
                    },
                    worker_launch_command,
                },
                (),
            ),
            result => {
                self.host.abandon_launch(ticket);
                result.and(identity.as_ref().map(|_| ()).map_err(Clone::clone))
            }
        };
        if let Err(error) = published {
            let cleanup = self.discard_unpublished_worker(&id, identity).await;
            return Err(match cleanup {
                Ok(()) => error,
                Err(cleanup) => format!("{error}; {cleanup}"),
            });
        }
        self.workers.next_target += 1;
        let target = session::Target {
            tab_id: self.workers.next_target,
            session_uid: session_id.clone(),
            task_id: Some(task.task_id.clone()),
            task_session_id: Some(session_id.clone()),
        };
        self.workers.launched.insert(
            session_id.clone(),
            Launched {
                task_id: task.task_id.clone(),
                cwd: worktree,
                id: id.clone(),
                target,
                provider,
                backend,
                live: launched_agent.then_some(TaskSessionLiveState::Working),
                needs_input: false,
                closing: false,
                shutdown_refused: false,
                exited: false,
                identity: identity?,
                identity_persisted: guarded || !launched_agent,
                guarded,
                guarding_delegation,
                managed_acp,
                acp_keep_open: false,
                reported_final: false,
                watchdog_reported: false,
                prompt: Default::default(),
            },
        );
        self.host.issue_caller(&session_id);
        if let Err(error) = self.terminals.admit_provider(&id) {
            // Publication already committed. The ordinary exit path keeps
            // the guard's reservation if drain evidence is unavailable.
            eprintln!("[tasks] admit worker provider for {session_id}: {error}");
        }
        // Publication is the acceptance boundary: later observation/save
        // failures must not invite a retry of a worker already running.
        if launched_agent && !guarded {
            if let Err(error) = self.apply_worker_session_signal(&task.task_id, None) {
                eprintln!(
                    "[tasks] {}: lifecycle not updated after launch: {error}",
                    task.task_id
                );
            }
        }
        if let Err(error) = self.persist_worker_identities() {
            eprintln!("[tasks] persist worker launch for {session_id}: {error}");
        }
        // Includes an exit queued before spawn returned, after publication.
        if let Err(error) = self.drain_worker_exits() {
            eprintln!("[tasks] record worker exit after launch: {error}");
        }
        let conversation_id = self
            .host
            .store()
            .as_ref()
            .and_then(|store| store.get(&task.task_id))
            .and_then(|task| {
                task.sessions
                    .iter()
                    .find(|session| session.task_session_id == session_id)
            })
            .and_then(|session| session.conversation.as_ref())
            .map(|conversation| conversation.session_id.clone());
        Ok(Started::Session(
            serde_json::json!({ "task_id": task.task_id, "session_id": session_id, "label": label, "workspace": task.workspace.name,
            "worktree_path": task.worktree.path, "preset_name": preset_idx.map(|_| label), "conversation_id": conversation_id, "objective_submitted": false }),
        ))
    }

    /// Reopen a recorded conversation under the same PTY owner as new workers.
    pub async fn resume_worker(
        &mut self,
        task_id: &str,
        conversation_id: String,
        context: &LaunchContext<'_>,
        conversations: Vec<crate::task_commands::TaskConversationFact>,
    ) -> Result<crate::remote::client::ResumedTaskWorker, String> {
        self.check_worktree_cleanup(task_id)?;
        self.drain_worker_exits()?;
        let store = self
            .host
            .store()
            .as_ref()
            .ok_or("GitTerm's task store is unavailable")?;
        let task = store
            .get(task_id)
            .cloned()
            .ok_or("Task is no longer in the task store")?;
        if task.lifecycle == TaskLifecycle::Archived {
            return Err("Archived tasks cannot resume workers".into());
        }
        if let Some(fence) = task.worker_recovery_fences.first() {
            return Err(folder_recovery_refusal(&task.title, Some(&fence.reason)));
        }
        self.check_worker_drain(&task)?;
        if store.worker_requiring_recovery(task_id).is_some() {
            return Err(folder_recovery_refusal(&task.title, None));
        }
        let mut facts = TaskMutationFacts {
            sessions: self
                .callers
                .chat_sessions()
                .into_iter()
                .chain(self.workers.session_states())
                .collect(),
            directories: task
                .worktree
                .path
                .iter()
                .filter(|path| path.is_dir())
                .cloned()
                .collect(),
            conversations,
            ..Default::default()
        };
        if task.sessions.iter().any(|session| {
            session.conversation.as_ref().is_some_and(|conversation| {
                conversation.session_id == conversation_id
                    && conversation.backend == HarnessConversationBackend::Claude
            })
        }) && !crate::task_host::claude_transcript_exists(
            &context.home.join(".claude/projects"),
            &conversation_id,
        ) {
            facts.phantom_conversations.push(conversation_id.clone());
        }
        if task.sessions.iter().any(|session| {
            session
                .conversation
                .as_ref()
                .is_some_and(|conversation| conversation.session_id == conversation_id)
                && self
                    .workers
                    .launched
                    .get(&session.task_session_id)
                    .is_some_and(|worker| !worker.exited)
        }) {
            return Err(format!(
                "Conversation {conversation_id} is already open in another terminal"
            ));
        }
        let timestamp = chrono::Utc::now().to_rfc3339();
        let decision = crate::tasks::state::TaskAuthority::plan_panel_mutation(
            Some(store),
            crate::task_commands::TaskMutation::ResumeConversation {
                task_id: task_id.into(),
                chat_id: conversation_id.clone(),
                timestamp: timestamp.clone(),
            },
            &facts,
        )?;
        let crate::task_commands::TaskMutationAction::ResumeConversation { session, .. } = decision
        else {
            return Err("Task resume did not resolve a session".into());
        };
        let mut session = *session;
        let guarded = self.terminals.uses_worker_guard();
        let linked = if guarded {
            store.delegations().iter().rev().find(|delegation| {
                matches!(&delegation.child, crate::tasks::DelegationChild::TaskSession {
                        task_id: child, task_session_id: Some(id), ..
                    } if child == task_id && id == &session.task_session_id)
            })
        } else {
            None
        };
        let previous = linked
            .filter(|delegation| delegation.status == crate::tasks::DelegationStatus::Interrupted)
            .map(|delegation| delegation.delegation_id.clone());
        let interrupted = guarded
            && (previous.is_some()
                || session
                    .worker
                    .as_ref()
                    .map_or(task.lifecycle == TaskLifecycle::Interrupted, |worker| {
                        worker.exit == Some(crate::tasks::WorkerExitDisposition::Interrupted)
                    }));
        if guarded && (session.worker.is_some() || previous.is_some()) {
            session.task_session_id = uuid::Uuid::new_v4().to_string();
            session.created_at = timestamp.clone();
            session.worker = None;
        }
        let Some(conversation) = &session.conversation else {
            self.host
                .store_mut()
                .as_mut()
                .unwrap()
                .upsert_session(task_id, session, &timestamp)
                .map_err(|error| error.to_string())?;
            return Err("This Claude session has no recorded history — it never received a message. Launch a new session instead.".into());
        };
        let worktree = task
            .worktree
            .path
            .as_ref()
            .ok_or("This task has no prepared worktree")?
            .clone();
        let session_id = session.task_session_id.clone();
        let launch_command = if interrupted {
            original_worker_command(&session, linked, context.settings)?
        } else {
            None
        };
        let (command, add_dirs) = match launch_command.as_deref() {
            Some(preset) => {
                let dirs = if preset.contains("--add-dir") || preset.contains("writable_roots") {
                    crate::workers::launch_add_dirs(preset)?
                } else {
                    Vec::new()
                };
                (worker_resume_command(preset, conversation)?, dirs)
            }
            None => (
                crate::task_host::conversation_resume_command(conversation),
                Vec::new(),
            ),
        };
        let saved_command = guarded.then(|| launch_command.unwrap_or_else(|| command.clone()));
        let backend = Some(conversation.backend);
        let provider = crate::task_host::launch_provider(&command);
        let targets: Vec<_> = std::iter::once(worktree.clone())
            .chain(add_dirs.iter().cloned())
            .collect();
        let authorized = self
            .host
            .services()
            .authorize_targets(
                Class {
                    label: "Resume task worker",
                    access: Access::Process,
                },
                &targets,
            )
            .map_err(|error| error.notice().to_owned())?;
        let WorkspaceLocationIdentity::Local { ref directory } = task.workspace.location else {
            return Err("Remote task sessions require the later remote-executor slice".into());
        };
        let caller_guard = self.callers.task_caller_guard(context.caller)?;
        verify_launch_checkout(&task).await?;
        self.check_worker_task_grant(caller_guard.as_ref(), &task, directory, &add_dirs)
            .await?;
        let (terminal, _) = self.prepare_worker_command(
            Some(command),
            backend,
            &session_id,
            WorkerObjective::Resume { interrupted },
            &task,
            context,
        )?;
        let env = terminal
            .env
            .iter()
            .map(|(key, val)| (key.into(), val.into()))
            .collect::<Vec<_>>();
        self.host
            .services()
            .recheck(&authorized)
            .and_then(|()| {
                self.host
                    .services()
                    .recheck_git_work_trees(&authorized, &env)
            })
            .map_err(|error| error.notice().to_owned())?;
        verify_launch_checkout(&task).await?;
        self.check_worker_task_grant(caller_guard.as_ref(), &task, directory, &add_dirs)
            .await?;
        let id = self.terminals.spawn(terminal, session_id.clone()).await?;
        let identity = self.terminals.child_identity(&id);
        let checked = self
            .check_worker_task_grant(caller_guard.as_ref(), &task, directory, &add_dirs)
            .await;
        let saved = checked.and(identity.clone()).and_then(|identity| {
            session.launch_identity = identity;
            let store = self.host.store_mut().as_mut().expect("resume task store");
            if guarded {
                if session.launch_identity.is_none() {
                    return Err("worker guard exited before resume was committed".into());
                }
                session.worker = Some(Box::new(crate::tasks::WorkerSessionFacts {
                    guarded: true,
                    tracks_groups: true,
                    ..Default::default()
                }));
                if let Some(command) = saved_command {
                    session.extra.insert(
                        WORKER_LAUNCH_COMMAND.into(),
                        serde_json::Value::String(command),
                    );
                }
                store.publish_guarded_worker(
                    task_id,
                    session,
                    None,
                    previous.as_deref(),
                    &timestamp,
                )
            } else {
                store
                    .upsert_session(task_id, session, &timestamp)
                    .map(|_| None)
            }
            .map_err(|error| error.to_string())
        });
        let guarding_delegation = match saved {
            Ok(id) => id,
            Err(error) => {
                let cleanup = self.discard_unpublished_worker(&id, identity).await;
                return Err(match cleanup {
                    Ok(()) => error,
                    Err(cleanup) => format!("{error}; {cleanup}"),
                });
            }
        };
        self.workers.next_target += 1;
        let target = session::Target {
            tab_id: self.workers.next_target,
            session_uid: session_id.clone(),
            task_id: Some(task_id.into()),
            task_session_id: Some(session_id.clone()),
        };
        self.workers.launched.insert(
            session_id.clone(),
            Launched {
                task_id: task_id.into(),
                cwd: worktree.clone(),
                id: id.clone(),
                target,
                provider,
                backend,
                live: Some(TaskSessionLiveState::Working),
                needs_input: false,
                closing: false,
                shutdown_refused: false,
                exited: false,
                identity: identity?,
                identity_persisted: true,
                guarded,
                guarding_delegation,
                managed_acp: false,
                acp_keep_open: false,
                reported_final: false,
                watchdog_reported: false,
                prompt: Default::default(),
            },
        );
        self.host.issue_caller(&session_id);
        if guarded {
            if let Err(error) = self.terminals.admit_provider(&id) {
                eprintln!("[tasks] admit worker after resume of {session_id}: {error}");
            }
        } else if let Err(error) = self.apply_worker_session_signal(task_id, None) {
            eprintln!("[tasks] {task_id}: lifecycle not updated after resume: {error}");
        }
        if let Err(error) = self.drain_worker_exits() {
            eprintln!("[tasks] record worker exit after resume: {error}");
        }
        Ok(crate::remote::client::ResumedTaskWorker {
            task_id: task_id.into(),
            task_session_id: session_id,
            conversation_id,
            agent_session_id: id,
            workspace: task.workspace.name,
            worktree,
        })
    }

    fn prepare_worker_command(
        &self,
        command: Option<String>,
        backend: Option<HarnessConversationBackend>,
        session: &str,
        objective: WorkerObjective<'_>,
        task: &crate::tasks::TaskRecord,
        context: &LaunchContext<'_>,
    ) -> Result<(TerminalCommand, ObjectiveDeliveryState), String> {
        let root = self.host.desktop_root();
        let cwd = task
            .worktree
            .path
            .as_deref()
            .ok_or("task worktree disappeared")?;
        crate::task_worktree::check_canonical_checkout_path(cwd)?;
        let file = self
            .callers
            .workspace_document()
            .ok_or("workspace catalog unavailable")??;
        let saved = if let Some(uid) = task.workspace_uid.as_deref() {
            let mut rows = file
                .workspaces
                .iter()
                .filter(|row| row.workspace_uid.as_deref() == Some(uid));
            let row = rows.next().ok_or("task workspace is missing")?;
            if rows.next().is_some()
                || row.remote_session.is_some()
                || !matches!(
                    row.location,
                    None | Some(crate::remote::config::WorkspaceLocationConfig::Local { .. })
                )
            {
                return Err("task workspace is remote or ambiguous".into());
            }
            Some(row)
        } else {
            file.workspaces
                .iter()
                .find(|workspace| workspace.name == task.workspace.name)
        };
        let mut env: Vec<_> = saved
            .into_iter()
            .flat_map(|row| file.env_for_workspace(row, Some(cwd)))
            .collect();
        env.extend_from_slice(context.env);
        for (key, value) in &mut env {
            if key == crate::task_mcp::TASK_MCP_URL_ENV
                || key == crate::task_commands::mcp_protocol::BROWSER_MCP_URL_ENV
            {
                *value = crate::task_mcp::caller_endpoint(value, Some(session));
            }
        }
        if command
            .as_deref()
            .is_some_and(|command| provider_for_command(command) == WorkerProvider::Antigravity)
        {
            env.push((
                crate::task_commands::mcp_protocol::WORKER_NOTIFY_URL_ENV.into(),
                format!(
                    "{}?task_id={}&session_id={}",
                    context.notify_endpoint, task.task_id, session
                ),
            ));
        }
        let command = command.map(|command| {
            if backend == Some(HarnessConversationBackend::Codex) {
                crate::task_mcp::configure_codex_notify(
                    &command,
                    context.notify_endpoint,
                    &task.task_id,
                    session,
                )
            } else {
                command
            }
        });
        let (command, delivery) = match (command, objective) {
            (Some(command), WorkerObjective::New(worker))
                if backend.is_some()
                    || provider_for_command(&command) == WorkerProvider::Antigravity =>
            {
                match crate::task_host::command::write_task_brief(root, session, task, worker) {
                    Ok(brief) => {
                        let flag = if provider_for_command(&command) == WorkerProvider::Antigravity
                        {
                            " --prompt-interactive"
                        } else {
                            ""
                        };
                        (
                            Some(format!("{command}{flag} \"$(cat '{}')\"", brief.display())),
                            if matches!(
                                backend,
                                Some(
                                    HarnessConversationBackend::Claude
                                        | HarnessConversationBackend::Codex
                                )
                            ) {
                                ObjectiveDeliveryState::Pending
                            } else {
                                ObjectiveDeliveryState::Delivered
                            },
                        )
                    }
                    Err(error) => {
                        eprintln!("[tasks] brief for {session} could not be embedded ({error}); session starts unbriefed");
                        (Some(command), ObjectiveDeliveryState::NotDelivered)
                    }
                }
            }
            (Some(command), WorkerObjective::Resume { interrupted: true }) => (
                Some(format!(
                    "{command} {}",
                    crate::workers::shell_word(RESUME_PROMPT)
                )),
                ObjectiveDeliveryState::NotDelivered,
            ),
            (other, _) => (other, ObjectiveDeliveryState::NotDelivered),
        };
        let roots: Vec<_> = file
            .workspaces
            .iter()
            .filter(|workspace| {
                matches!(
                    workspace.location,
                    None | Some(crate::remote::config::WorkspaceLocationConfig::Local { .. })
                )
            })
            .flat_map(|workspace| std::iter::once(&workspace.dir).chain(&workspace.repos))
            .map(PathBuf::from)
            .collect();
        let command = command
            .map(|command| {
                let command = worker_trust_command(&command, cwd, context.home, &roots, &env)?;
                let command = if crate::guidelines::starts_a_harness(&command) {
                    let places = saved.and_then(crate::guidelines::config_document_places);
                    if let Some(places) = &places {
                        if let Err(error) = std::fs::create_dir_all(&places.docs_dir) {
                            eprintln!("[guidelines] create work docs: {error}");
                        }
                    }
                    let instance = root.join(format!(
                        "instance-{}",
                        self.host.services().task_mcp().instance_id()
                    ));
                    match crate::guidelines::launch_instructions(
                        crate::guidelines::for_launch(
                            root,
                            cwd,
                            saved.is_some_and(|workspace| workspace.guidelines_off),
                            crate::guidelines::instruction_file_for_command(&command),
                        ),
                        places.as_ref(),
                        true,
                        &instance,
                    ) {
                        Some(instructions) => {
                            crate::guidelines::configure_terminal_command(&command, &instructions)
                        }
                        None => command,
                    }
                } else {
                    command
                };
                Ok::<_, String>(crate::harness::claude::configure_terminal_chrome(
                    &command,
                    saved.is_some_and(|workspace| workspace.claude_in_chrome),
                ))
            })
            .transpose()?;
        let command = command
            .map(|command| {
                #[cfg(test)]
                if let Some(exe) = context.test_executable {
                    return crate::task_host::command::worker_startup_command_at(&command, || {
                        Ok(exe.to_path_buf())
                    });
                }
                crate::task_host::command::worker_startup_command(&command)
            })
            .transpose()?;
        let refs: Vec<_> = env
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        let mut terminal = crate::task_host::command::terminal_command(
            cwd,
            command.as_deref(),
            &refs,
            root,
            context.configure_browser,
        );
        // The agent's root, never inherited config/PID-file authority.
        terminal.env.insert(
            "GITTERM_V6_CONFIG_DIR".into(),
            root.to_string_lossy().into_owned(),
        );
        terminal.env.remove(crate::worker_process::PID_FILE_ENV);
        Ok((terminal, delivery))
    }

    fn awaiting_worker(
        &self,
        task: &str,
        preset: &str,
    ) -> Option<crate::task_host::AwaitingWorker> {
        self.host
            .worker_awaiting_launch(task, preset, |session| {
                self.workers.launched.contains_key(session)
            })
            .filter(|worker| {
                !self.terminals.uses_worker_guard()
                    || self
                        .host
                        .store()
                        .as_ref()
                        .and_then(|store| store.delegation(&worker.delegation_id))
                        .is_some_and(|delegation| delegation.result.is_none())
            })
    }

    async fn check_worker_task_grant(
        &self,
        expected: Option<&crate::delegation_state::Caller>,
        task: &crate::tasks::TaskRecord,
        repository: &Path,
        add_dirs: &[PathBuf],
    ) -> Result<(), String> {
        let Some(expected) = expected else {
            return Ok(());
        };
        let workspace_uid = task.workspace_uid.clone();
        let repository = repository.to_path_buf();
        let caller = expected.clone();
        let add_dirs = add_dirs.to_vec();
        let callers = self.callers.clone();
        super::effects::blocking(move || {
            super::effects::recheck_acp_task_grant(
                callers.as_ref(),
                &caller,
                workspace_uid.as_deref(),
                &repository,
                &add_dirs,
            )
        })
        .await?;
        if self
            .callers
            .task_caller_guard(Some(&expected.tab.session_uid))?
            .as_ref()
            != Some(expected)
        {
            return Err("The ACP caller changed before launch".into());
        }

        Ok(())
    }

    pub async fn promote_worker_queue(
        &mut self,
        context: &LaunchContext<'_>,
    ) -> Result<(), String> {
        let queued = self.host.launch_queue().len();
        if queued == 0 {
            return Ok(());
        }
        let limit = context.settings.max_concurrent_local_tasks.max(1);
        let mut usage: Option<WorkerUsage> = None;
        let mut may_fill_slots = self.may_fill_worker_slots(limit);
        for remaining in (1..=queued).rev() {
            let slots = if may_fill_slots {
                usage
                    .get_or_insert_with(|| self.working_worker_usage())
                    .slot_holders
                    .len()
            } else {
                // No finality decision can make the upper bound reach the limit.
                0
            };
            let mut entry = match self.host.next_queued_launch(slots, limit) {
                Promotion::Stop => {
                    // These entries did not reach the plan check this pass.
                    for waiting in self.host.launch_queue_mut().iter_mut().take(remaining) {
                        waiting.limit_label = None;
                    }
                    break;
                }
                Promotion::Skip => continue,
                Promotion::Start(entry) => entry,
            };
            let preset = entry
                .preset_idx
                .and_then(|index| context.settings.agent_presets.get(index));
            if let Some(provider) =
                preset.and_then(|preset| crate::task_host::launch_provider(&preset.command))
            {
                let evaluation = self.workers.plan_limits.evaluation_for_launch();
                let user_choice = entry.user_model_choice || entry.worker_model_choice;
                let blocked = |parallel| {
                    entry
                        .origin
                        .policy_blocked(&evaluation, provider, parallel, user_choice)
                };
                let now = chrono::Utc::now().timestamp();
                let reset = evaluation.launch_hold_reset(provider, now);
                let held = match (blocked(false), blocked(true)) {
                    (true, true) => true,
                    (false, false) => false,
                    _ => {
                        let policy = LaunchPolicy {
                            reason: evaluation.report.routing.reason.clone(),
                            evaluation,
                            running_workers: usage
                                .get_or_insert_with(|| self.working_worker_usage())
                                .provider_count(provider),
                            codex_runs: context.codex_runs,
                        };
                        self.host.launch_policy_blocked(
                            &policy,
                            provider,
                            entry.origin,
                            user_choice,
                        )
                    }
                };
                if held {
                    entry.limit_label =
                        Some(queued_limit_text(provider, reset, now, &chrono::Local));
                    // Let other providers take an available slot.
                    self.host.launch_queue_mut().push(entry);
                    continue;
                }
            }
            let launch = SessionLaunch {
                task_id: entry.task_id.clone(),
                preset_name: preset.map(|preset| preset.name.clone()),
                origin: entry.origin,
                user_model_choice: entry.user_model_choice,
            };
            let result = if entry
                .preset_idx
                .is_some_and(|index| context.settings.agent_presets.get(index).is_none())
            {
                Err("The selected agent preset is unavailable".into())
            } else {
                self.launch_worker_at(
                    &launch,
                    context,
                    Some(entry.preset_idx),
                    entry.caller_guard.as_deref(),
                    usage.take(),
                )
                .await
                .map(|_| ())
            };
            if let Err(error) = result {
                self.host.fail_queued_launch(&entry.task_id, &error);
            }
            usage = None;
            may_fill_slots = self.may_fill_worker_slots(limit);
        }
        Ok(())
    }

    pub fn persist_worker_identities(&mut self) -> Result<(), String> {
        let store = self
            .host
            .store_mut()
            .as_mut()
            .ok_or("GitTerm's task store is unavailable")?;
        let mut errors = Vec::new();
        for (session, worker) in &mut self.workers.launched {
            if worker.identity_persisted {
                continue;
            }
            if let Some(identity) = &worker.identity {
                match crate::worker_process::persist_identity_record(
                    store,
                    &worker.task_id,
                    session,
                    identity,
                ) {
                    Ok(()) => worker.identity_persisted = true,
                    Err(error) => {
                        errors.push(format!("persist worker launch for {session}: {error}"))
                    }
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    /// Drain only after publication. Unknown/unpublished ids never mutate a
    /// session; duplicate or stale events cannot clear a replacement worker.
    pub fn drain_worker_exits(&mut self) -> Result<usize, String> {
        let mut count = 0;
        loop {
            let event = self.workers.pending_exits.pop_front().or_else(|| {
                self.workers
                    .exits
                    .as_mut()
                    .and_then(|events| events.try_recv().ok())
            });
            let Some(event) = event else {
                break;
            };
            let Some(worker) = self
                .workers
                .launched
                .get_mut(&event.session_id)
                .filter(|worker| worker.id == event.id && !worker.exited)
            else {
                continue;
            };
            let live = worker.live.take();
            let task = worker.task_id.clone();
            self.host.revoke_caller(&event.session_id);
            let finished = if self.terminals.uses_worker_guard() {
                self.finish_worker_guard_exit(&task, &event.session_id)
            } else if live.is_some() {
                self.apply_worker_session_signal(&task, Some((TaskLifecycle::Stopped, None)))
                    .map(|_| false)
            } else {
                Ok(false)
            };
            let worker = self.workers.launched.get_mut(&event.session_id).unwrap();
            match finished {
                Err(error) => {
                    worker.live = live;
                    self.workers.pending_exits.push_front(event);
                    return Err(error);
                }
                Ok(true)
                    if (worker.shutdown_refused || worker.managed_acp)
                        && !self.workers.guard_stops.contains_key(&event.session_id) =>
                {
                    self.workers.launched.remove(&event.session_id);
                }
                Ok(_) => worker.exited = true,
            }
            count += 1;
        }
        Ok(count)
    }

    fn guard_exit_recorded(&self, task: &str, session: &str) -> bool {
        self.host
            .store()
            .as_ref()
            .and_then(|store| store.get(task))
            .and_then(|task| {
                task.sessions
                    .iter()
                    .find(|worker| worker.task_session_id == session)
            })
            .and_then(|session| session.worker.as_ref())
            .is_some_and(|worker| worker.exit.is_some())
    }

    pub fn forget_drained_worker(&mut self, task: &str, session: &str) {
        if !self.workers.guard_stops.contains_key(session)
            && self.workers.launched.get(session).is_some_and(|worker| {
                worker.task_id == task
                    && worker.exited
                    && (worker.shutdown_refused || worker.managed_acp)
            })
            && self.guard_exit_recorded(task, session)
        {
            self.workers.launched.remove(session);
        }
    }

    fn finish_worker_guard_exit(&mut self, task: &str, session: &str) -> Result<bool, String> {
        if self.guard_exit_recorded(task, session) {
            return Ok(true);
        }
        let receipt = match self.terminals.guarded_exit_receipt(session) {
            Ok(Some(receipt)) if receipt.disposition.proves_drain() => receipt,
            Ok(Some(_)) => {
                self.workers
                    .guard_rechecks
                    .push((task.into(), session.into()));
                return Ok(false);
            }
            Ok(None) => {
                eprintln!(
                    "[tasks] {task}: worker guard exited without a drain receipt for {session}"
                );
                self.workers
                    .guard_rechecks
                    .push((task.into(), session.into()));
                return Ok(false);
            }
            Err(error) => {
                eprintln!("[tasks] {task}: unverified worker exit for {session}: {error}");
                self.workers
                    .guard_rechecks
                    .push((task.into(), session.into()));
                return Ok(false);
            }
        };
        if self
            .workers
            .launched
            .get(session)
            .and_then(|worker| worker.identity.as_ref())
            .is_none_or(|identity| identity != &receipt.leader)
        {
            eprintln!("[tasks] {task}: worker receipt identity changed for {session}");
            self.workers
                .guard_rechecks
                .push((task.into(), session.into()));
            return Ok(false);
        }
        self.host
            .store_mut()
            .as_mut()
            .ok_or("task store unavailable for worker exit")?
            .record_guarded_exit(task, &receipt, &chrono::Utc::now().to_rfc3339())
            .map_err(|error| error.to_string())?;
        if let Err(error) = self.terminals.consume_guarded_exit(session) {
            eprintln!("[tasks] {task}: committed worker exit; {error}");
        }
        if let Some(delegation) = self
            .workers
            .launched
            .get(session)
            .filter(|worker| worker.managed_acp)
            .and_then(|worker| worker.guarding_delegation.as_deref())
        {
            self.request_finished_prs(delegation);
        }
        Ok(true)
    }

    fn check_worker_drain(&self, task: &crate::tasks::TaskRecord) -> Result<(), String> {
        if !self.terminals.uses_worker_guard() {
            return Ok(());
        }
        let draining = task.sessions.iter().any(|session| {
            session
                .worker
                .as_ref()
                .is_some_and(|worker| worker.guarded && worker.exit.is_none())
                && !task.worker_folder_releases.iter().any(|release| {
                    release.fence.session_id.as_deref() == Some(session.task_session_id.as_str())
                })
                && self
                    .workers
                    .launched
                    .get(&session.task_session_id)
                    .is_none_or(|worker| {
                        worker.exited
                            || worker.reported_final
                            || worker.closing
                            || worker.shutdown_refused
                    })
        });
        if draining {
            return Err(folder_recovery_refusal(&task.title, None));
        }
        Ok(())
    }

    pub fn take_worker_guard_rechecks(&mut self) -> Vec<crate::tasks::WorkerRecoveryTarget> {
        let rechecks = std::mem::take(&mut self.workers.guard_rechecks);
        let Some(store) = self.host.store().as_ref() else {
            return Vec::new();
        };
        rechecks
            .into_iter()
            .filter_map(|(task, session)| store.worker_recovery_target_for_session(&task, &session))
            .collect()
    }

    pub fn apply_worker_session_signal(
        &mut self,
        task: &str,
        ended: Option<TaskSessionOutcome>,
    ) -> Result<(), String> {
        let store = self
            .host
            .store()
            .as_ref()
            .ok_or("GitTerm's task store is unavailable")?;
        let sessions: Vec<_> = self
            .workers
            .launched
            .iter()
            .filter(|(_, worker)| worker.task_id == task)
            .map(|(id, worker)| LinkedSession {
                live: worker.live,
                is_final: store.worker_session_is_final(task, Some(id)),
            })
            .chain(
                self.callers
                    .task_chat_sessions(task)
                    .iter()
                    .map(|chat| LinkedSession {
                        live: None,
                        is_final: store
                            .worker_session_is_final(task, chat.target.task_session_id.as_deref()),
                    }),
            )
            .collect();
        if let Some((state, detail)) = crate::task_host::task_session_signal(&sessions, ended) {
            self.host
                .store_mut()
                .as_mut()
                .unwrap()
                .record_lifecycle_signal(task, state, detail, &chrono::Utc::now().to_rfc3339())
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    pub async fn close_final_workers(&mut self, ready: &HashSet<String>) -> Result<(), String> {
        let Some(store) = self.host.store().as_ref() else {
            return Ok(());
        };
        let mut closing = Vec::new();
        let mut errors = Vec::new();
        for (session, worker) in &mut self.workers.launched {
            let close = if worker.guarded && worker.reported_final {
                !worker.closing
                    && !worker.exited
                    && !worker.shutdown_refused
                    && worker
                        .guarding_delegation
                        .as_ref()
                        .is_none_or(|id| ready.contains(id))
            } else {
                crate::task_host::final_worker_closes(store, &worker.worker(), ready)
            };
            if close {
                worker.closing = true;
                worker.live = None;
                closing.push(session.clone());
            }
        }
        // Guarded task outcomes use the attempt owner's durable exit once
        // all guarded sessions have drained.
        if !self.terminals.uses_worker_guard() {
            for (task, state) in crate::task_host::closed_worker_task_outcomes(store, &closing) {
                if !self.workers.launched.values().any(|worker| {
                    worker.task_id == task && !worker.closing && worker.live.is_some()
                }) {
                    if let Err(error) = self
                        .host
                        .store_mut()
                        .as_mut()
                        .unwrap()
                        .record_lifecycle_signal(
                            &task,
                            state,
                            None,
                            &chrono::Utc::now().to_rfc3339(),
                        )
                    {
                        errors.push(format!("finalize worker task {task}: {error}"));
                    }
                }
            }
        }
        for session in closing {
            if let Err(error) = self.stop_worker(&session).await {
                errors.push(error);
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    async fn discard_unpublished_worker(
        &self,
        id: &str,
        identity: Result<Option<LaunchIdentity>, String>,
    ) -> Result<(), String> {
        match identity {
            Ok(Some(identity)) if self.terminals.uses_worker_guard() => {
                let stop = self.terminals.guarded_stop(id, &identity)?;
                let id = id.to_owned();
                tokio::spawn(async move {
                    if let Err(error) = stop.await {
                        eprintln!("[tasks] discard unpublished guarded worker {id}: {error}");
                    }
                });
                Ok(())
            }
            Ok(Some(identity)) => {
                self.terminals
                    .terminate(id, &identity, Duration::from_secs(2))
                    .await
            }
            Ok(None) if matches!(self.terminals.state(id), Ok(WorkerState::Exited { .. })) => {
                Ok(())
            }
            _ => Err("refuse unpublished worker shutdown: no launch identity".into()),
        }
    }

    pub fn request_guarded_stop(&mut self, session: &str) -> Result<super::GuardStopReply, String> {
        if let Some(stop) = self.workers.guard_stops.get(session) {
            return Ok(stop.reply.subscribe());
        }
        let worker = self
            .workers
            .launched
            .get_mut(session)
            .ok_or_else(|| format!("no owned worker session {session}"))?;
        let wait = worker
            .identity
            .as_ref()
            .ok_or_else(|| "refuse worker shutdown: no launch identity".to_string())
            .and_then(|identity| self.terminals.guarded_stop(&worker.id, identity));
        let wait = match wait {
            Ok(wait) => wait,
            Err(error) => {
                worker.closing = false;
                worker.shutdown_refused = true;
                return Err(format!("keep worker {session} open: {error}"));
            }
        };
        worker.closing = true;
        let (reply, receiver) = tokio::sync::watch::channel(None);
        self.workers.guard_stops.insert(
            session.to_owned(),
            super::workers_state::GuardStop {
                job: tokio::spawn(wait),
                reply,
            },
        );
        Ok(receiver)
    }

    pub async fn finish_guarded_stops(&mut self) -> Result<(), String> {
        let finished = self
            .workers
            .guard_stops
            .iter()
            .filter(|(_, stop)| stop.job.is_finished())
            .map(|(session, _)| session.clone())
            .collect::<Vec<_>>();
        let mut errors = Vec::new();
        for session in finished {
            let stop = self
                .workers
                .guard_stops
                .remove(&session)
                .expect("finished stop");
            let worker = &self.workers.launched[&session];
            let task = worker.task_id.clone();
            let exited = worker.exited;
            let result = stop
                .job
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result)
                .or_else(|error| {
                    if exited && self.guard_exit_recorded(&task, &session) {
                        Ok(())
                    } else {
                        Err(error)
                    }
                })
                .and_then(|()| {
                    if !self.finish_worker_guard_exit(&task, &session)? {
                        return Err("worker exited without proof its session drained".into());
                    }
                    self.workers.launched.remove(&session);
                    self.host.revoke_caller(&session);
                    Ok(())
                })
                .map_err(|error| {
                    let worker = self
                        .workers
                        .launched
                        .get_mut(&session)
                        .expect("owned worker");
                    worker.closing = false;
                    worker.shutdown_refused = true;
                    format!("keep worker {session} open: {error}")
                });
            if let Err(error) = &result {
                errors.push(error.clone());
            }
            stop.reply.send_replace(Some(result));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    pub async fn stop_worker(&mut self, session: &str) -> Result<(), String> {
        if self.terminals.uses_worker_guard() {
            self.request_guarded_stop(session)?;
            return Ok(());
        }
        let worker = self
            .workers
            .launched
            .get(session)
            .ok_or_else(|| format!("no owned worker session {session}"))?;
        let result = match &worker.identity {
            Some(identity) => {
                self.terminals
                    .terminate(&worker.id, identity, Duration::from_secs(2))
                    .await
            }
            None if worker.exited => Ok(()),
            None => Err("refuse worker shutdown: no launch identity".into()),
        };
        if let Err(error) = result {
            let worker = self.workers.launched.get_mut(session).unwrap();
            worker.closing = false;
            worker.shutdown_refused = true;
            return Err(format!("keep worker {session} open: {error}"));
        }
        let worker = self.workers.launched.remove(session).unwrap();
        self.host.revoke_caller(session);
        self.apply_worker_session_signal(
            &worker.task_id,
            worker
                .live
                .is_some()
                .then_some((TaskLifecycle::Stopped, None)),
        )?;
        Ok(())
    }

    /// Polling is driven by the agent; no timer or process starts at construction.
    pub async fn poll_worker_plan_limits(&mut self, sessions_root: Option<PathBuf>, now: Instant) {
        self.workers
            .plan_limits
            .evaluate(&[], chrono::Utc::now().timestamp());
        if self.workers.plan_limits.codex_read_due(now) {
            if let Some(job) = self
                .workers
                .plan_limits
                .begin_codex_read(sessions_root, now)
            {
                let event = job.run().await;
                self.update_worker_plan_limits(event);
            }
        }
        while let Some(job) =
            self.workers
                .plan_limits
                .begin_save(crate::plan_limits::PlanLimitsFile::path_in(
                    self.host.work_root(),
                ))
        {
            let event = job.run().await;
            let failed = matches!(&event, crate::limits::PlanLimitsEvent::Saved(Err(_)));
            self.update_worker_plan_limits(event);
            if failed {
                break;
            }
        }
    }

    pub fn update_worker_plan_limits(&mut self, event: crate::limits::PlanLimitsEvent) {
        self.workers.plan_limits.complete_event(
            event,
            &crate::plan_limits::PlanLimitsFile::path_in(self.host.work_root()),
            chrono::Utc::now().timestamp(),
        );
    }

    #[cfg(target_os = "macos")]
    pub async fn flush_worker_plan_limits(&mut self) -> Result<(), String> {
        use crate::limits::PlanLimitsEvent;
        let path = crate::plan_limits::PlanLimitsFile::path_in(self.host.work_root());
        while let Some(job) = self.workers.plan_limits.begin_save(path.clone()) {
            let PlanLimitsEvent::Saved(result) = job.run().await else {
                unreachable!("a plan limits save always returns Saved");
            };
            self.workers.plan_limits.finish_save(result.clone(), &path);
            result?;
        }
        Ok(())
    }

    pub async fn set_worker_routing_pin(
        &mut self,
        pin: Option<crate::plan_limits::RoutingPin>,
    ) -> Result<&crate::plan_limits::PlanLimitsFile, String> {
        use crate::limits::PlanLimitsEvent;
        let now = chrono::Utc::now().timestamp();
        if pin.as_ref().is_some_and(|pin| pin.until <= now) {
            return Err("Routing pin expiry must be in the future".into());
        }
        let path = crate::plan_limits::PlanLimitsFile::path_in(self.host.work_root());
        // The executor serializes writes. Publish the new policy only once it
        // is durable, so a failed click cannot affect worker admission later.
        let mut staged = self.workers.plan_limits.clone();
        staged.complete_event(PlanLimitsEvent::PinChanged(pin), &path, now);
        if let Some(job) = staged.begin_save(path.clone()) {
            let PlanLimitsEvent::Saved(result) = job.run().await else {
                unreachable!("a plan limits save always returns Saved");
            };
            result?;
            staged.finish_save(Ok(()), &path);
        }
        self.workers.plan_limits = staged;
        Ok(self.workers.plan_limits.file())
    }
}

fn original_worker_command(
    session: &crate::tasks::TaskSessionRecord,
    delegation: Option<&crate::tasks::Delegation>,
    settings: &DesktopSettings,
) -> Result<Option<String>, String> {
    if let Some(value) = session.extra.get(WORKER_LAUNCH_COMMAND) {
        return value
            .as_str()
            .filter(|value| !value.is_empty())
            .map(|value| Some(value.to_owned()))
            .ok_or_else(|| "The saved worker launch command is invalid".into());
    }
    // Older sessions recorded a preset name and separate delegation options.
    let Some(HarnessSelection {
        kind: HarnessKind::TerminalPreset { preset_name },
        model,
    }) = &session.harness
    else {
        return Ok(None);
    };
    let preset = settings
        .agent_presets
        .iter()
        .find(|preset| &preset.name == preset_name)
        .ok_or_else(|| format!("The recorded worker preset {preset_name:?} is unavailable"))?;
    let mut command = preset.command.clone();
    if let Some(model) = model {
        command = crate::workers::with_model_flag(&command, model)?;
    }
    if let Some(delegation) = delegation {
        command = crate::workers::with_launch_options(
            &command,
            delegation.options.effort,
            &delegation.options.add_dirs,
        )?;
    }
    Ok(Some(command))
}

fn worker_resume_command(
    preset: &str,
    conversation: &HarnessConversationRef,
) -> Result<String, String> {
    use HarnessConversationBackend::{Claude, Codex, Pi};
    let id = &conversation.session_id;
    let quoted_id = crate::workers::shell_word(id);
    // New Claude workers normally end in the exact suffix GitTerm assigned.
    // Retain the original command's spelling and any shell quoting in its preset.
    if conversation.backend == Claude {
        if let Some(command) = preset.strip_suffix(&format!(" --session-id {quoted_id}")) {
            return Ok(format!("{command} --resume {quoted_id}"));
        }
    }
    let argv = crate::workers::plain_shell_words(preset)
        .map_err(|error| format!("Cannot resume with the recorded worker preset: {error}"))?;
    let mut argv = argv.into_iter();
    let mut words = vec![argv.next().ok_or("The worker preset is empty")?];
    if conversation.backend == Codex {
        words.push("resume".into());
        if argv.as_slice().first().is_some_and(|word| word == "resume") {
            argv.next();
        }
    }
    while let Some(word) = argv.next() {
        let option = word.split_once('=').map_or(word.as_str(), |(flag, _)| flag);
        match (conversation.backend, option) {
            (Claude, "--resume" | "-r" | "--session-id") | (Pi, "--session") => {
                if word == option
                    && argv
                        .as_slice()
                        .first()
                        .is_some_and(|value| !value.starts_with('-'))
                {
                    argv.next();
                }
            }
            (Claude, "--continue" | "-c")
            | (Codex, "--last")
            | (Pi, "--continue" | "-c" | "--resume" | "-r") => (),
            (_, "--") if argv.as_slice().is_empty() => (),
            (_, "--") => return Err("The worker preset already supplies positional input".into()),
            _ => words.push(word),
        }
    }
    match conversation.backend {
        Claude => words.push("--resume".into()),
        Pi => words.push("--session".into()),
        Codex => (),
    }
    words.push(id.clone());
    Ok(words
        .iter()
        .map(|word| crate::workers::shell_word(word))
        .collect::<Vec<_>>()
        .join(" "))
}

pub(super) fn preset_backend(name: &str, command: &str) -> Option<HarnessConversationBackend> {
    let name = name.to_lowercase();
    let executable = command
        .split_whitespace()
        .next()
        .and_then(|word| Path::new(word.trim_matches(['\'', '"'])).file_name())
        .map(|word| word.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if name.contains("claude") || executable == "claude" {
        Some(HarnessConversationBackend::Claude)
    } else if name.contains("codex") || executable == "codex" {
        Some(HarnessConversationBackend::Codex)
    } else if name == "pi" || executable == "pi" {
        Some(HarnessConversationBackend::Pi)
    } else {
        None
    }
}

fn worker_trust_command(
    command: &str,
    cwd: &Path,
    home: &Path,
    roots: &[PathBuf],
    env: &[(String, String)],
) -> Result<String, String> {
    #[cfg(feature = "codex-trust")]
    {
        crate::workers::task_trust_command(command, cwd, home, roots, env)
    }
    #[cfg(not(feature = "codex-trust"))]
    {
        let _ = (cwd, home, roots, env);
        if matches!(
            provider_for_command(command),
            WorkerProvider::Claude | WorkerProvider::Codex
        ) {
            Err("worker trust requires the codex-trust feature".into())
        } else {
            Ok(command.into())
        }
    }
}

#[cfg(test)]
#[path = "worker_tests.rs"]
mod tests;

#[cfg(test)]
mod recovery_message_tests {
    use super::folder_recovery_refusal;
    use crate::tasks::WorkerRecoveryReason;

    #[test]
    fn folder_recovery_refusal_names_task_and_release_action() {
        assert_eq!(
            folder_recovery_refusal("Update parser", Some(&WorkerRecoveryReason::InspectionUnavailable)),
            "GitTerm could not confirm that an earlier worker in this folder has stopped, so it will not start another one there. Task: Update parser. Wait for GitTerm to confirm the worker has stopped. If the task details offer Release folder, use it after verifying the folder is safe to reuse."
        );
        assert!(
            !folder_recovery_refusal("Update parser", Some(&WorkerRecoveryReason::LiveWorker))
                .contains("Release folder")
        );
    }
}
