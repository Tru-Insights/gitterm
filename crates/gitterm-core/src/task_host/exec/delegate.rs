//! Worker preparation and delegation writes, in shell order.
use super::effects::*;
use super::{DeliverySink, Executor, WorkerTerminals};
use crate::delegation_state::Caller;
use crate::preview::service::{preview_notice, AuthorizedTargets};
use crate::task_commands::*;
use crate::task_mcp::*;
use crate::task_worktree::*;
use crate::tasks::*;
use crate::{
    delegations::{CallerTab, WorkerPlace},
    task_commands::{
        SessionLaunch, TaskLaunchOrigin, WorkerCaller, WorkerCheckout, WorkerPreparationId,
    },
    task_mcp::DelegateTaskRequest,
    task_worktree::{AdoptWorktreeRequest, AdoptedWorktreeResolution},
    tasks::{
        CompletedWorktreePreparation, Delegation, DelegationRunOptions, WorkspaceIdentity,
        WorkspaceLocationIdentity,
    },
    workers::WorkerChoice,
};
use std::path::{Path, PathBuf};

/// The worker a `delegate_task` call asked for, carried through task
/// creation (Iced's `PendingWorker`).
pub(super) struct PendingWorker {
    authority: WorkerPreparationId,
    caller: CallerTab,
    choice: WorkerChoice,
    /// The request's run options, checked.
    pub(super) options: DelegationRunOptions,
    /// Where the worker acts: the repository and each extra folder, then
    /// the prepared worktree.
    targets: Vec<PathBuf>,
    authorized: AuthorizedTargets,
}

/// A request on its way through the off-thread target check (Iced's
/// `DelegateTargets`).
struct Targets {
    authority: WorkerPreparationId,
    request: DelegateTaskRequest,
    caller: Option<String>,
    tab: CallerTab,
    choice: WorkerChoice,
    place: WorkerPlace,
    options: DelegationRunOptions,
    authorized: AuthorizedTargets,
    /// How to set a task up around the requested checkout.
    adoption: Option<AdoptedWorktreeResolution>,
    #[cfg(test)]
    adoption_resolution_hook: Option<Box<dyn Fn(bool) + Send + Sync>>,
}

impl PendingWorker {
    pub(super) fn authority(&self) -> WorkerPreparationId {
        self.authority
    }
}

impl<W: WorkerTerminals, D: DeliverySink> Executor<W, D> {
    /// Iced's `delegate_task_requested`, after the gate authorized the
    /// request's targets.
    pub(super) async fn delegate_task(
        &mut self,
        reply: TaskControlReply,
        caller: Option<String>,
        request: DelegateTaskRequest,
        label: &'static str,
    ) {
        let prepared = (|| {
            let uid = caller
                .as_deref()
                .ok_or_else(|| crate::task_mcp::missing_caller_error(label))?;
            let identity = self.callers.caller(uid)?;
            let tab = identity.tab.clone();
            if tab.remote {
                return Err(format!(
                    "delegate_task creates a local task worktree from the calling tab's \
                     repository, and the tab's workspace {:?} is remote; remote workers are not \
                     supported yet",
                    tab.workspace
                ));
            }
            let settings = self.settings();
            let presets: Vec<crate::workers::PresetRef<'_>> = settings
                .agent_presets
                .iter()
                .map(|preset| crate::workers::PresetRef {
                    name: &preset.name,
                    command: &preset.command,
                })
                .collect();
            let choice = crate::workers::resolve_worker(
                &presets,
                request.preset_name.as_deref(),
                request.role,
                request.model.as_deref(),
                &settings.policy,
            )?;
            let (place, options) = crate::delegations::worker_targets(&(&request).into())?;
            // Refuse options the preset's CLI cannot take before any
            // worktree or task exists.
            let preset_command = settings
                .agent_presets
                .get(choice.preset_index)
                .map(|preset| preset.command.as_str())
                .ok_or_else(|| format!("preset {} is unavailable", choice.preset_name))?;
            crate::workers::with_launch_options(preset_command, options.effort, &options.add_dirs)
                .map_err(|error| format!("preset {}: {error}", choice.preset_name))?;
            let authorized =
                self.authorize_process(label, &place_targets(&place, &tab, &options))?;
            let facts = self.worker_facts(uid, true)?;
            let TaskMutationAction::WorkerAuthorityChecked { id: authority } = self.reduce(
                TaskMutation::BeginWorkerPreparation {
                    caller: uid.to_string(),
                },
                &facts,
            )?
            else {
                unreachable!("capture worker authority")
            };
            self.effects.worker_callers.insert(authority, identity);
            Ok(Targets {
                authority,
                request,
                caller: caller.clone(),
                tab,
                choice,
                place,
                options,
                authorized,
                adoption: None,
                #[cfg(test)]
                adoption_resolution_hook: self.effects.adoption_resolution_hook.take(),
            })
        })();
        let targets = match prepared {
            Ok(targets) => targets,
            Err(error) => return reply.send(Err(error)),
        };
        let checked = blocking(move || {
            let mut targets = targets;
            let result = check_targets(&mut targets);
            Ok((targets, result))
        })
        .await;
        match checked {
            Ok((targets, result)) => {
                self.delegate_targets_checked(targets, result, reply, label)
                    .await
            }
            Err(error) => reply.send(Err(error)),
        }
    }

    /// Iced's `delegate_task_targets_checked`, with the guard: the targets
    /// authorized before the check still resolve as they did, and the
    /// checked ones pass it too. Then the task is created as `task_create`
    /// creates it, with the worker on it.
    async fn delegate_targets_checked(
        &mut self,
        targets: Targets,
        result: Result<(), String>,
        reply: TaskControlReply,
        label: &'static str,
    ) {
        let authority = targets.authority;
        if !self.continues("delegate checked") {
            self.cancel_worker_preparation(authority);
            return reply.send(Err(SHUT_DOWN.to_string()));
        }
        let checked = self
            .worker_facts(&targets.tab.session_uid, false)
            .and_then(|facts| {
                self.reduce(
                    TaskMutation::CheckWorkerPreparation { id: authority },
                    &facts,
                )
            });
        if let Err(error) = checked {
            return reply.send(Err(error));
        }
        let pending = (|| {
            result?;
            self.host
                .services()
                .recheck(&targets.authorized)
                .map_err(|denied| denied.notice().to_string())?;
            let worker_targets = place_targets(&targets.place, &targets.tab, &targets.options);
            let authorized = self.authorize_process(label, &worker_targets)?;
            let repository = match &targets.place {
                WorkerPlace::Repository(repo) => repo.clone(),
                WorkerPlace::Checkout(checkout) => {
                    return Ok(Checked::Checkout {
                        checkout: checkout.clone(),
                        worker_targets,
                        authorized,
                    });
                }
                WorkerPlace::TabRepository => targets.tab.cwd.clone(),
            };
            let request = targets.request.clone();
            let create = CreateTaskRequest {
                title: request.title,
                objective: request.objective,
                repository_path: repository,
                workspace_name: request.workspace_name,
                issue_key: request.issue_key,
                base_reference: request.base_reference,
                stopping_boundary: request.stopping_boundary,
            };
            let mut pending =
                self.begin_create(reply.clone(), targets.caller.clone(), create, label)?;
            // Check the delegation's own rules before any worktree exists.
            crate::delegations::worker_delegation(
                &targets.tab,
                &pending.task_id,
                &pending.title,
                &pending.objective,
                &targets.choice,
                &targets.options,
            )?;
            pending.worker = Some(PendingWorker {
                authority,
                caller: targets.tab.clone(),
                choice: targets.choice.clone(),
                options: targets.options.clone(),
                targets: worker_targets,
                authorized,
            });
            Ok(Checked::Create(Box::new(pending)))
        })();
        match pending {
            Ok(Checked::Create(pending)) => self.resolve_create(*pending).await,
            Ok(Checked::Checkout {
                checkout,
                worker_targets,
                authorized,
            }) => {
                self.delegate_in_checkout(
                    targets,
                    checkout,
                    worker_targets,
                    authorized,
                    reply,
                    label,
                )
                .await
            }
            Err(error) => {
                self.cancel_worker_preparation(authority);
                reply.send(Err(error));
            }
        }
    }

    /// Iced's `delegate_task_in_checkout`: the task that owns the checkout
    /// carries the new objective, or a new task is set up around it (as
    /// Adopt does), and the worker launches there. Nothing is written when
    /// the request is refused: an archived task, one with a worker or a
    /// live session still in it, or (fixture only) a task this host did
    /// not create. The checkout passes the guard before each write, and
    /// the launch rechecks it right before the child starts.
    #[allow(clippy::too_many_arguments)]
    async fn delegate_in_checkout(
        &mut self,
        targets: Targets,
        checkout: PathBuf,
        worker_targets: Vec<PathBuf>,
        authorized: AuthorizedTargets,
        reply: TaskControlReply,
        label: &'static str,
    ) {
        use crate::tasks::{
            ExecutorTarget, IssueProvider, IssueReference, NewTaskRecord, TaskCreator,
            TaskCreatorKind, TaskWorktree, TaskWorktreeState,
        };
        let Targets {
            authority,
            request,
            caller,
            tab,
            choice,
            options,
            adoption,
            ..
        } = targets;
        let uid = tab.session_uid.clone();
        let name = request
            .workspace_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty());
        let caller_guard = self.callers.task_caller_guard(caller.as_deref());
        let workspace_uid = {
            let callers = self.callers.clone();
            let guard = caller_guard.clone();
            let add_dirs = options.add_dirs.clone();
            let adoption = adoption.clone();
            let caller = caller.clone();
            let checkout = checkout.clone();
            let repo = adoption
                .as_ref()
                .map(|resolution| resolution.repository.top_level.clone())
                .or_else(|| {
                    self.worktree_task(&checkout)
                        .and_then(|task| match &task.workspace.location {
                            WorkspaceLocationIdentity::Local { directory } => {
                                Some(directory.clone())
                            }
                            _ => None,
                        })
                });
            let name = name.map(str::to_owned);
            blocking(move || {
                let repo = repo.as_deref().unwrap_or(&checkout);
                let name = name.unwrap_or_else(|| crate::checkout_name::repo_name(repo));
                let workspace_uid = callers.task_workspace_uid(caller.as_deref(), &name, repo)?;
                if let Some(resolution) = &adoption {
                    crate::task_worktree::verify_worker_checkout(
                        &resolution.repository.top_level,
                        &resolution.repository.identity.common_dir,
                        &resolution.path,
                    )?;
                }
                if let Some(expected) = guard? {
                    if crate::delegations::resolve_checkout("checkout", &checkout, &expected.tab)?
                        != checkout
                    {
                        return Err("The selected worker checkout changed".into());
                    }
                    super::effects::recheck_acp_task_grant(
                        callers.as_ref(),
                        &expected,
                        workspace_uid.as_deref(),
                        repo,
                        &add_dirs,
                    )?;
                }
                Ok(workspace_uid)
            })
            .await
        };
        let prepared = (|| {
            let facts = self.worker_facts(&uid, false)?;
            self.reduce(
                TaskMutation::CheckWorkerPreparation { id: authority },
                &facts,
            )?;
            let workspace_uid = workspace_uid?;
            if self.callers.task_caller_guard(caller.as_deref())? != caller_guard? {
                return Err(
                    "The calling GitTerm tab changed before saving the worker checkout".into(),
                );
            }
            let title = request.title.trim().to_string();
            let objective = request.objective.trim().to_string();
            let issue_key = request
                .issue_key
                .as_deref()
                .map(|key| key.trim().to_uppercase())
                .filter(|key| !key.is_empty());
            if issue_key
                .as_deref()
                .is_some_and(|key| !crate::tasks::is_linear_issue_key(key))
            {
                return Err("Linear issue must look like TRU-106".to_string());
            }
            let stopping_boundary =
                crate::task_host::stopping_boundary_from_control(request.stopping_boundary);
            if let Some(resolution) = &adoption {
                let facts = self.checkout_facts(&uid, Some(&checkout), label)?;
                self.reduce(
                    TaskMutation::CheckWorkerDestination {
                        expected: CompletedWorktreePreparation {
                            repository: resolution.repository.identity.clone(),
                            base: resolution.base.clone(),
                            branch: resolution.branch.clone(),
                            path: checkout.clone(),
                        },
                    },
                    &facts,
                )?;
            }
            let owner = self.worktree_task(&checkout).cloned();
            let task_id = match &owner {
                Some(task) => task.task_id.clone(),
                None => TaskRecord::fresh_id(),
            };
            crate::delegations::worker_delegation(
                &tab, &task_id, &title, &objective, &choice, &options,
            )?;
            let timestamp = chrono::Utc::now().to_rfc3339();
            let issue = issue_key.map(|key| IssueReference {
                provider: IssueProvider::Linear,
                key,
                url: None,
            });
            match owner {
                Some(mut task) => {
                    if task.worktree.path.as_deref() != Some(checkout.as_path())
                        || adoption.as_ref().is_some_and(|resolution| {
                            task.repository.common_dir != resolution.repository.identity.common_dir
                        })
                    {
                        return Err("The saved task checkout changed before reuse".into());
                    }
                    if let Some(caller) = self.callers.task_caller_guard(caller.as_deref())? {
                        if task.workspace_uid != workspace_uid || workspace_uid.is_none() {
                            return Err(format!(
                                "Calling workspace {:?} does not own this task",
                                caller.tab.workspace
                            ));
                        }
                    }
                    self.check_worktree_cleanup(&task_id)?;
                    // An imported task stays as Iced wrote it.
                    if self.host.services().is_preview()
                        && !self.effects.own_tasks.contains(&task_id)
                    {
                        return Err(preview_notice(label));
                    }
                    let written = self.authorize_write(label, std::slice::from_ref(&checkout))?;
                    let facts = self.checkout_facts(&uid, Some(&checkout), label)?;
                    self.reduce(
                        TaskMutation::CheckWorkerCheckout {
                            task_id: task_id.clone(),
                            path: checkout.clone(),
                        },
                        &facts,
                    )?;
                    // The task now carries this work; its last handoff
                    // stays as the worker's context.
                    task.title = title;
                    task.objective = objective;
                    if issue.is_some() {
                        task.issue = issue;
                    }
                    task.stopping_boundary = stopping_boundary;
                    task.updated_at = timestamp;
                    let TaskMutationAction::PersistWorkerCheckoutReuse { replacement, .. } = self
                        .reduce(
                        TaskMutation::ReuseWorkerCheckout {
                            id: authority,
                            replacement: Box::new(task),
                        },
                        &facts,
                    )?
                    else {
                        unreachable!("reuse effect")
                    };
                    let saved = self
                        .host
                        .services()
                        .recheck(&written)
                        .map_err(|denied| denied.notice().to_string())
                        .and_then(|()| self.writable_store())
                        .and_then(|store| {
                            store
                                .replace(*replacement)
                                .map_err(|error| error.to_string())
                        });
                    let facts = self.saved_facts(&uid, authority, label)?;
                    self.reduce(
                        TaskMutation::WorkerCheckoutReuseSaved {
                            id: authority,
                            result: saved,
                        },
                        &facts,
                    )
                }
                None => {
                    let resolution = adoption.ok_or_else(|| {
                        format!(
                            "checkout {} was not resolved as a worktree; try again",
                            checkout.display()
                        )
                    })?;
                    let top_level = resolution.repository.top_level.clone();
                    let written = self.authorize_write(label, &[checkout.clone(), top_level])?;
                    let workspace_name = request
                        .workspace_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| {
                            crate::checkout_name::repo_name(&resolution.repository.top_level)
                        });
                    let mut record = TaskRecord::new_draft(
                        NewTaskRecord {
                            task_id: task_id.clone(),
                            title,
                            objective,
                            workspace: WorkspaceIdentity {
                                name: workspace_name,
                                location: WorkspaceLocationIdentity::Local {
                                    directory: resolution.repository.top_level.clone(),
                                },
                            },
                            repository: resolution.repository.identity.clone(),
                            issue,
                            base: resolution.base.clone(),
                            branch: resolution.branch.clone(),
                            executor: ExecutorTarget::Local,
                            harness: None,
                            stopping_boundary,
                        },
                        timestamp.clone(),
                    );
                    record.workspace_uid = workspace_uid;
                    record.created_by = Some(TaskCreator {
                        kind: TaskCreatorKind::Coordinator,
                        session_id: caller.clone(),
                        harness_label: None,
                        created_at: timestamp.clone(),
                    });
                    record.lifecycle = TaskLifecycle::Preparing;
                    record.worktree = TaskWorktree {
                        state: TaskWorktreeState::Preparing,
                        path: None,
                    };
                    let TaskMutationAction::PersistPreparing { record } = self.reduce(
                        TaskMutation::InsertPreparing {
                            record: Box::new(record),
                        },
                        &Default::default(),
                    )?
                    else {
                        unreachable!("metadata effect")
                    };
                    self.host
                        .services()
                        .recheck(&written)
                        .map_err(|denied| denied.notice().to_string())?;
                    self.writable_store()?
                        .insert(*record)
                        .map_err(|error| error.to_string())?;
                    self.effects.own_tasks.insert(task_id.clone());
                    let expected = CompletedWorktreePreparation {
                        repository: resolution.repository.identity.clone(),
                        base: resolution.base.clone(),
                        branch: resolution.branch.clone(),
                        path: checkout.clone(),
                    };
                    let facts = self.worker_facts(&uid, false)?;
                    self.reduce(
                        TaskMutation::BindWorkerPreparation {
                            id: authority,
                            task_id: task_id.clone(),
                            expected: expected.clone(),
                        },
                        &facts,
                    )?;
                    let facts = self.checkout_facts(&uid, Some(&checkout), label)?;
                    let TaskMutationAction::PersistWorkerPreparation { prepared, .. } = self
                        .reduce(
                            TaskMutation::WorkerPrepared {
                                id: authority,
                                result: Ok(expected),
                            },
                            &facts,
                        )?
                    else {
                        unreachable!("adoption effect")
                    };
                    let saved = self
                        .host
                        .services()
                        .recheck(&written)
                        .map_err(|denied| denied.notice().to_string())
                        .and_then(|()| self.writable_store())
                        .and_then(|store| {
                            store
                                .complete_worktree_preparation(&task_id, prepared, &timestamp)
                                .map_err(|error| error.to_string())
                        });
                    let facts = self.saved_facts(&uid, authority, label)?;
                    self.reduce(
                        TaskMutation::WorkerPreparationSaved {
                            id: authority,
                            result: saved,
                        },
                        &facts,
                    )
                }
            }
        })();
        match prepared {
            Ok(TaskMutationAction::StartWorker { task_id, .. }) => {
                let worker = PendingWorker {
                    authority,
                    caller: tab,
                    choice,
                    options,
                    targets: worker_targets,
                    authorized,
                };
                self.start_delegated_worker(&task_id, worker, reply, label)
            }
            Ok(_) => unreachable!("worker start effect"),
            Err(error) => {
                self.cancel_worker_preparation(authority);
                reply.send(Err(error));
            }
        }
    }

    /// Iced's `worktree_task`: the task whose worktree is `path`.
    fn worktree_task(&self, path: &Path) -> Option<&TaskRecord> {
        self.host.store().as_ref()?.tasks().iter().find(|task| {
            task.worktree
                .path
                .as_deref()
                .is_some_and(|worktree| crate::chat::checkout::paths_equal(worktree, path))
        })
    }

    /// Iced's `mutation_facts` for a worker mutation naming a destination
    /// checkout: the worker facts, with that destination as a preparation
    /// path and, when Git resolves it below the fixture, its checkout.
    fn checkout_facts(
        &self,
        uid: &str,
        destination: Option<&Path>,
        label: &'static str,
    ) -> Result<TaskMutationFacts, String> {
        let mut facts = self.worker_facts(uid, false)?;
        if let Some(path) = destination {
            if let Ok(normalized) = normalized_worker_path(path) {
                facts.preparation_paths.push(normalized);
            }
            if let Ok(checkout) = self
                .ceiling_for(path, label)
                .and_then(|ceiling| worker_checkout_fact(path, &ceiling))
            {
                facts.checkouts.push(checkout);
            }
        }
        Ok(facts)
    }

    /// The facts a worker save is reduced with: a save rechecks only its own
    /// task's checkout (Iced's `mutation_facts` for the saved arms).
    fn saved_facts(
        &self,
        uid: &str,
        id: WorkerPreparationId,
        label: &'static str,
    ) -> Result<TaskMutationFacts, String> {
        let mut facts = self.worker_facts(uid, false)?;
        if let Some((_, Some(path))) = self.host.pending_worker_subject(id) {
            let path = path.to_path_buf();
            facts.checkouts = self
                .ceiling_for(&path, label)
                .and_then(|ceiling| worker_checkout_fact(&path, &ceiling))
                .ok()
                .into_iter()
                .collect();
        }
        Ok(facts)
    }

    /// The `TaskMetadataResolved` arm's worker steps, after the preparing
    /// record is saved: the worker's authority again, then bound to the
    /// task and its proposed worktree.
    pub(super) fn bind_worker(
        &mut self,
        worker: &PendingWorker,
        task_id: &str,
        resolved: &ResolvedTaskPreparation,
    ) -> Result<(), String> {
        let facts = self.worker_facts(&worker.caller.session_uid, false)?;
        let expected = CompletedWorktreePreparation {
            repository: resolved.repository.identity.clone(),
            base: resolved.base.clone(),
            branch: resolved.proposal.branch.clone(),
            path: normalized_worker_path(&resolved.proposal.path)?,
        };
        self.reduce(
            TaskMutation::BindWorkerPreparation {
                id: worker.authority,
                task_id: task_id.to_string(),
                expected,
            },
            &facts,
        )
        .map(drop)
    }

    /// Before the worktree is prepared: whether the worker's authority still
    /// holds (the `TaskMetadataResolved` arm's first check).
    pub(super) fn check_worker(&mut self, worker: &PendingWorker) -> Result<(), String> {
        let facts = self.worker_facts(&worker.caller.session_uid, false)?;
        self.reduce(
            TaskMutation::CheckWorkerPreparation {
                id: worker.authority,
            },
            &facts,
        )
        .map(drop)
    }

    /// Iced's `complete_worker_preparation`, after the create's own recheck:
    /// the worker's targets recheck and the prepared worktree passes the
    /// guard, the preparation is saved, and the worker starts.
    pub(super) fn worker_prepared(
        &mut self,
        pending: PendingCreate,
        mut worker: PendingWorker,
        prepared: Result<PreparedTaskWorktree, String>,
    ) {
        let reply = pending.reply.clone().expect("worker control reply");
        if !self.continues("worker prepared") {
            self.cancel_worker_preparation(worker.authority);
            return reply.send(Err(SHUT_DOWN.to_string()));
        }
        let label = pending.label;
        let prepared = prepared.and_then(|prepared| {
            self.host
                .services()
                .recheck(&worker.authorized)
                .map_err(|denied| denied.notice().to_string())?;
            worker.targets.push(prepared.path.clone());
            worker.authorized = self.authorize_process(label, &worker.targets)?;
            Ok(prepared)
        });
        let id = worker.authority;
        let uid = worker.caller.session_uid.clone();
        let mutation = TaskMutation::WorkerPrepared {
            id,
            result: prepared.map(Into::into),
        };
        let result = (|| {
            let mut facts = self.worker_facts(&uid, false)?;
            facts.existing_paths = pending
                .worktree
                .iter()
                .filter(|path| path.exists())
                .filter_map(|path| std::fs::canonicalize(path).ok())
                .collect();
            if let Some(path) = &pending.worktree {
                if let Ok(path) = normalized_worker_path(path) {
                    facts.preparation_paths.push(path);
                }
            }
            if let TaskMutation::WorkerPrepared {
                result: Ok(prepared),
                ..
            } = &mutation
            {
                if let Ok(checkout) = self
                    .ceiling_for(&prepared.path, label)
                    .and_then(|ceiling| worker_checkout_fact(&prepared.path, &ceiling))
                {
                    facts.checkouts.push(checkout);
                }
            }
            let now = chrono::Utc::now().to_rfc3339();
            match self.reduce(mutation, &facts)? {
                TaskMutationAction::PersistWorkerPreparation {
                    task_id, prepared, ..
                } => {
                    let saved = self.writable_store().and_then(|store| {
                        store
                            .complete_worktree_preparation(&task_id, prepared, &now)
                            .map_err(|error| error.to_string())
                    });
                    let mut facts = self.worker_facts(&uid, false)?;
                    // A save rechecks only its own task's checkout.
                    if let Some((_, Some(path))) = self.host.pending_worker_subject(id) {
                        let path = path.to_path_buf();
                        facts.checkouts = self
                            .ceiling_for(&path, label)
                            .and_then(|ceiling| worker_checkout_fact(&path, &ceiling))
                            .ok()
                            .into_iter()
                            .collect();
                    }
                    self.reduce(
                        TaskMutation::WorkerPreparationSaved { id, result: saved },
                        &facts,
                    )
                }
                TaskMutationAction::PersistWorkerPreparationFailure {
                    task_id,
                    error,
                    cleanup_path,
                } => {
                    let saved = self.writable_store().and_then(|store| {
                        store
                            .fail_worktree_preparation(&task_id, error.clone(), cleanup_path, &now)
                            .map_err(|error| error.to_string())
                    });
                    if let Err(store_error) = saved {
                        eprintln!("GitTerm GPUI could not save the failed task: {store_error}");
                    }
                    Err(error)
                }
                _ => unreachable!("worker completion effect"),
            }
        })();
        match result {
            Ok(TaskMutationAction::StartWorker { task_id, .. }) => {
                self.start_delegated_worker(&task_id, worker, reply, label)
            }
            Ok(_) => unreachable!("worker start effect"),
            Err(error) => {
                self.cancel_worker_preparation(id);
                reply.send(Err(error));
            }
        }
    }

    /// Iced's `start_delegated_worker`: the worker delegation is stored as
    /// this host's own, then its session launches through the fixture
    /// launch path, and `delegate_task` is answered. The card and parent
    /// attention are UI and are not run.
    fn start_delegated_worker(
        &mut self,
        task_id: &str,
        worker: PendingWorker,
        reply: TaskControlReply,
        _label: &'static str,
    ) {
        let Some(task) = self
            .host
            .store()
            .as_ref()
            .and_then(|store| store.get(task_id))
            .cloned()
        else {
            return reply.send(Err(format!(
                "Task {task_id} disappeared after worktree preparation"
            )));
        };
        let caller_guard = match self
            .callers
            .task_caller_guard(Some(&worker.caller.session_uid))
        {
            Ok(guard)
                if guard.as_ref().is_none_or(|current| {
                    self.effects.worker_callers.get(&worker.authority) == Some(current)
                }) =>
            {
                guard.map(Box::new)
            }
            _ => {
                self.cancel_worker_preparation(worker.authority);
                return reply.send(Err(
                    "The calling GitTerm tab changed before worker launch".into()
                ));
            }
        };
        let new = match crate::delegations::worker_delegation(
            &worker.caller,
            task_id,
            &task.title,
            &task.objective,
            &worker.choice,
            &worker.options,
        ) {
            Ok(new) => new,
            Err(error) => return reply.send(Err(error)),
        };
        let delegation = Delegation::new_requested(new, chrono::Utc::now().to_rfc3339());
        let delegation_id = delegation.delegation_id.clone();
        if let Err(error) = self.writable_store().and_then(|store| {
            store
                .insert_delegation(delegation)
                .map_err(|error| error.to_string())
        }) {
            return reply.send(Err(format!(
                "Created task {task_id}, but could not record the worker delegation: {error}"
            )));
        }
        self.effects
            .own_delegations
            .insert(delegation_id.clone(), worker.authorized.clone());
        self.effects.worker_callers.remove(&worker.authority);
        let launch = SessionLaunch {
            task_id: task_id.to_string(),
            preset_name: Some(worker.choice.preset_name.clone()),
            origin: TaskLaunchOrigin::Agent,
            user_model_choice: false,
        };
        let routing = self.policy().report.routing;
        let response = serde_json::json!({
            "delegation_id": delegation_id,
            "task_id": task_id,
            "routing": routing,
            "provider": worker.choice.provider.label(),
            "cost_note": worker.options.user_model_choice.then_some(super::runs::COST_NOTE),
            "worktree_path": task.worktree.path,
            "branch": task.branch,
            "preset_name": worker.choice.preset_name,
            "model": worker.choice.model,
            "role": worker.choice.role.label(),
        });
        self.effects.outbox.push(ExecutorEffect::WorkerLaunch {
            reply,
            launch,
            preset_index: worker.choice.preset_index,
            delegation_id,
            caller_guard,
            response,
        });
    }

    pub(super) fn cancel_worker_preparation(&mut self, id: WorkerPreparationId) {
        self.effects.worker_callers.remove(&id);
        let _ = self.reduce(
            TaskMutation::CancelWorkerPreparation { id },
            &Default::default(),
        );
    }

    /// The facts a worker mutation is reduced with: the open panes, and the
    /// calling pane's worker authority. `required` surfaces why the caller
    /// cannot be resolved (Iced checks it before capturing authority);
    /// otherwise an unresolved caller is absent, which the reducer refuses.
    fn worker_facts(&self, uid: &str, required: bool) -> Result<TaskMutationFacts, String> {
        let callers = match self.worker_caller(uid) {
            Ok(caller) => vec![caller],
            Err(error) if required => return Err(error),
            Err(_) => Vec::new(),
        };
        let mut facts = self.mutation_facts();
        facts.callers = callers;
        Ok(facts)
    }

    /// Iced's `worker_authority_caller` for a GPUI chat pane.
    fn worker_caller(&self, uid: &str) -> Result<WorkerCaller, String> {
        let caller = self.callers.caller(uid)?;
        let ceiling = self.ceiling_for(&caller.tab.cwd, "delegate_task")?;
        worker_caller(&caller, &ceiling)
    }
}

/// A checked request's next step: a new task worktree, or the requested
/// existing checkout.
enum Checked {
    Create(Box<PendingCreate>),
    Checkout {
        checkout: PathBuf,
        worker_targets: Vec<PathBuf>,
        authorized: AuthorizedTargets,
    },
}

/// Where a worker acts before its worktree exists: the repository its
/// worktree comes from (the calling tab's, unless it names one) and each
/// extra folder.
fn place_targets(
    place: &WorkerPlace,
    tab: &CallerTab,
    options: &DelegationRunOptions,
) -> Vec<PathBuf> {
    let repository = match place {
        WorkerPlace::Repository(repo) | WorkerPlace::Checkout(repo) => repo,
        WorkerPlace::TabRepository => &tab.cwd,
    };
    std::iter::once(repository)
        .chain(&options.add_dirs)
        .cloned()
        .collect()
}

/// Iced's `check_delegate_targets`: the extra folders and the named
/// repository or checkout checked against the caller's workspace, a
/// repository folded to its main checkout, and for a checkout how a task
/// is set up around it. Blocking.
fn check_targets(targets: &mut Targets) -> Result<(), String> {
    crate::delegations::resolve_targets(&mut targets.options, &targets.tab)?;
    match &targets.place {
        WorkerPlace::TabRepository => {}
        WorkerPlace::Repository(repo) => {
            let top = crate::delegations::resolve_checkout("repo", repo, &targets.tab)?;
            targets.place = WorkerPlace::Repository(crate::workers::main_checkout(&top));
        }
        WorkerPlace::Checkout(_) => {
            let checkout = targets.options.checkout.clone().ok_or_else(|| {
                "delegate_task lost its checkout during the target check".to_string()
            })?;
            let request = AdoptWorktreeRequest {
                repository_path: crate::workers::main_checkout(&checkout),
                worktree_path: checkout.clone(),
            };
            #[cfg(test)]
            if let Some(hook) = &targets.adoption_resolution_hook {
                hook(true);
            }
            let resolution = crate::task_worktree::resolve_worktree_adoption_blocking(&request);
            #[cfg(test)]
            if let Some(hook) = &targets.adoption_resolution_hook {
                hook(false);
            }
            let resolution = resolution.map_err(|error| {
                format!(
                    "checkout {} cannot carry a worker: {error}",
                    checkout.display()
                )
            })?;
            if resolution.path != checkout {
                return Err(format!(
                    "Worker checkout resolution changed from {} to {} during adoption",
                    checkout.display(),
                    resolution.path.display()
                ));
            }
            targets.place = WorkerPlace::Checkout(checkout);
            targets.adoption = Some(resolution);
        }
    }
    Ok(())
}

/// Iced's `normalized_worker_path`: canonical, with the missing tail kept.
fn normalized_worker_path(path: &Path) -> Result<PathBuf, String> {
    let mut ancestor = path;
    let mut missing = Vec::new();
    loop {
        match std::fs::canonicalize(ancestor) {
            Ok(mut canonical) => {
                for component in missing.iter().rev() {
                    canonical.push(component);
                }
                return Ok(canonical);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let resolve = || format!("resolve worker destination {}: {error}", path.display());
                missing.push(ancestor.file_name().ok_or_else(resolve)?.to_os_string());
                ancestor = ancestor.parent().ok_or_else(resolve)?;
            }
            Err(error) => {
                return Err(format!(
                    "resolve worker destination {}: {error}",
                    path.display()
                ));
            }
        }
    }
}

/// Iced's `worker_repository_identity`: none outside Git, else the strict
/// main repository's identity.
fn worker_repository_identity(
    checkout: &Path,
) -> Result<Option<crate::tasks::RepositoryIdentity>, String> {
    if crate::workers::checkout_root(checkout).is_none() {
        return Ok(None);
    }
    crate::workers::trust_main_repository(checkout)?;
    crate::delegations::repository_identity(checkout).map(Some)
}

/// Iced's `worker_checkout_fact`: `path` is Git's current checkout root,
/// with its repository identity. Discovery stops below `ceiling` (Iced
/// discovers with git2).
fn worker_checkout_fact(path: &Path, ceiling: &Path) -> Result<WorkerCheckout, String> {
    let path = std::fs::canonicalize(path)
        .map_err(|error| format!("resolve worker destination {}: {error}", path.display()))?;
    if !path.is_dir() {
        return Err(format!(
            "worker destination {} is not a directory",
            path.display()
        ));
    }
    // core.worktree can redirect Git while leaving the old .git entry intact.
    let root = super::runs::work_tree(&path, ceiling)?;
    if std::fs::canonicalize(&root)
        .map_err(|error| format!("resolve worker checkout root {}: {error}", path.display()))?
        != path
    {
        return Err(format!(
            "worker destination {} is not Git's current checkout root",
            path.display()
        ));
    }
    let repository = worker_repository_identity(&path)?.ok_or_else(|| {
        format!(
            "worker destination {} is not a Git checkout",
            path.display()
        )
    })?;
    Ok(WorkerCheckout { path, repository })
}

pub(super) fn worker_caller(caller: &Caller, ceiling: &Path) -> Result<WorkerCaller, String> {
    let tab = &caller.tab;
    if tab.remote {
        return Err("Remote workers are not supported yet".into());
    }
    let canonical = |path: &Path| {
        std::fs::canonicalize(path)
            .map_err(|error| format!("resolve worker authority {}: {error}", path.display()))
    };
    let checkout = canonical(&tab.cwd)?;
    // Discovery stops below the caller's fixture, so it cannot leave it.

    // A non-repository workspace home can delegate to listed repos.
    let repository = worker_repository_identity(&checkout)?;
    let repository_workdir = if repository.is_some() {
        Some(canonical(&super::runs::work_tree(&checkout, ceiling)?)?)
    } else {
        None
    };
    let home = canonical(&tab.home)?;
    Ok(WorkerCaller {
        target: caller.target.clone(),
        chat_session_id: tab.chat_session_id.clone(),
        workspace: WorkspaceIdentity {
            name: tab.workspace.clone(),
            location: WorkspaceLocationIdentity::Local {
                directory: home.clone(),
            },
        },
        repository,
        repository_workdir,
        checkout,
        home,
        repos: tab
            .repos
            .iter()
            .map(|path| canonical(path))
            .collect::<Result<_, _>>()?,
        remote: false,
    })
}
