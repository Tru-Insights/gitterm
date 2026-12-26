//! Headless review and consult lifecycle. The runtime drives returned Run effects
//! and feeds progress/completion back; it owns spawning and the shutdown barrier.
use super::effects::*;
use super::{DeliverySink, Executor, WorkerTerminals};
use crate::preview::service::{preview_notice, Access, AuthorizedTargets, Class};
use crate::{
    codex_runner::{BeforeSpawn, CodexEnvironment, CodexRunEvent, CodexRunOutcome, CodexStop},
    delegation_state::{Authority, Caller, Effect, Intent, RequestId},
    delegations::{CallerTab, RunFailure},
    task_host::RunnerCapacity,
    task_mcp::*,
    tasks::*,
};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    path::{Path, PathBuf},
};
pub const COST_NOTE: &str = "Explicit user model choice overrides plan limits; this may consume remaining allowance or credits.";
const START_LABEL: &str = "Start delegation";
pub enum CodexRequest {
    Review(ReviewDelegationRequest),
    Consult(ConsultDelegationRequest),
    Rerun(String),
}
pub type Outcome = Result<Box<CodexRunOutcome>, RunFailure>;
pub(super) struct PolicyNow {
    pub evaluation: crate::plan_limits::PolicyEvaluation,
    pub report: crate::plan_limits::PolicyReport,
}
impl<W: WorkerTerminals, D: DeliverySink> Executor<W, D> {
    /// S5 spawns this future and forwards its progress and completion to the
    /// executor; the environment carries the tracked shutdown stop signal.
    pub async fn run_codex(
        run: crate::codex_runner::CodexRun,
        environment: CodexEnvironment,
        progress: tokio::sync::mpsc::UnboundedSender<CodexRunEvent>,
    ) -> Outcome {
        crate::codex_runner::run_with(run, progress, &environment)
            .await
            .map(Box::new)
            .map_err(|error| {
                if error.is_time_limit() {
                    RunFailure::TimeLimit
                } else {
                    RunFailure::Failed(error.to_string())
                }
            })
    }
    pub(super) async fn request_codex_run(
        &mut self,
        reply: TaskControlReply,
        caller: Option<String>,
        request: CodexRequest,
        label: &'static str,
    ) {
        let prepared = (|| {
            let uid = caller
                .as_deref()
                .ok_or_else(|| crate::task_mcp::missing_caller_error(label))?;
            let identity = self.callers.caller(uid)?;
            let model = self.settings().review.codex_model;
            let new = match request {
                CodexRequest::Rerun(id) => {
                    let delegation = self
                        .host
                        .store()
                        .as_ref()
                        .and_then(|store| store.delegation(&id))
                        .filter(|d| d.parent.session_uid == uid)
                        .ok_or_else(|| format!("delegation {id} does not belong to this chat"))?;
                    crate::delegation_state::rerun(delegation, &identity.tab)
                }
                CodexRequest::Review(request) => crate::delegations::review_delegation(
                    &(&request).into(),
                    &identity.tab,
                    model.as_deref(),
                    None,
                ),
                CodexRequest::Consult(request) => crate::delegations::consult_delegation(
                    &(&request).into(),
                    &identity.tab,
                    model.as_deref(),
                    None,
                ),
            }?;
            let authorized = self.authorize_process(label, &new_targets(&new))?;
            let ceiling = self.ceiling_for(run_target(&new), label)?;
            if self.host.store().is_none() {
                return Err(STORE_UNAVAILABLE.to_string());
            }
            Ok((new, identity, authorized, ceiling))
        })();
        let (new, identity, authorized, ceiling) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => return reply.send(Err(error)),
        };
        let effect = self
            .host
            .delegations_mut()
            .reduce(Intent::Request {
                new: Box::new(new),
                caller: identity,
            })
            .pop();
        let (request, new, caller) = match effect {
            Some(Effect::Check {
                request,
                new,
                caller,
            }) => (request, *new, caller),
            Some(Effect::Rejected(error)) => return reply.send(Err(error)),
            _ => unreachable!("request effect"),
        };
        let checked = blocking(move || {
            let mut new = new;
            let result = check_delegation_run(&mut new, &caller, &ceiling);
            Ok((new, result))
        })
        .await;
        match checked {
            Ok((new, result)) => {
                self.codex_run_checked(request, new, authorized, result, reply, label)
                    .await
            }
            Err(error) => reply.send(Err(error)),
        }
    }

    /// Iced's `delegation_checked`: the guard again, then store and admit.
    #[allow(clippy::too_many_arguments)]
    async fn codex_run_checked(
        &mut self,
        request: RequestId,
        new: NewDelegation,
        authorized: AuthorizedTargets,
        result: Result<Authority, String>,
        reply: TaskControlReply,
        label: &'static str,
    ) {
        if !self.continues("checked") {
            return reply.send(Err(SHUT_DOWN.to_string()));
        }
        let result = result.and_then(|authority| {
            self.recheck_run(label, &authorized, &new_targets(&new), &authority)?;
            Ok(authority)
        });
        let caller = self.callers.caller(&new.parent.session_uid).ok();
        let effect = self
            .host
            .delegations_mut()
            .reduce(Intent::Checked {
                request,
                new: Box::new(new),
                caller: caller.as_ref(),
                result,
            })
            .pop();
        let (new, caller, authority) = match effect {
            Some(Effect::Insert {
                new,
                caller,
                authority,
            }) => (*new, *caller, *authority),
            Some(Effect::Rejected(error)) => return reply.send(Err(error)),
            None => return,
            _ => unreachable!("checked effect"),
        };
        let delegation = Delegation::new_requested(new, chrono::Utc::now().to_rfc3339());
        let id = delegation.delegation_id.clone();
        let user_model_choice = delegation.options.user_model_choice;
        if let Err(error) = self.writable_store().and_then(|store| {
            store
                .insert_delegation(delegation)
                .map_err(|error| error.to_string())
        }) {
            return reply.send(Err(error));
        }
        self.effects.own_delegations.insert(id.clone(), authorized);
        self.host.delegations_mut().reduce(Intent::Stored {
            id: id.clone(),
            caller,
            authority,
        });
        self.start_queued_runs().await;
        let queued = !self.host.delegations().admitted(&id);
        let routing = self.policy().report.routing;
        reply.send(Ok(serde_json::json!({
            "delegation_id": id,
            "status": "requested",
            "routing": routing,
            "provider": "codex",
            "cost_note": user_model_choice.then_some(COST_NOTE),
            "queued": queued,
            "detail": if queued {
                "Queued until plan limits and concurrency permit a Codex run. Do not wait or poll: the result appears as a card in the requesting chat tab, and delegation_get reads it."
            } else {
                "Codex is working in the background. Do not wait or poll: the result appears as a card in the requesting chat tab, and delegation_get reads it."
            },
        })));
    }

    pub async fn start_queued_runs(&mut self) {
        if !self.continues("queued start") {
            return;
        }
        let running = self.running_runs();
        let policy = self.policy().evaluation;
        let max_concurrent = self.settings().review.max_concurrent_reviews;
        let callers: HashMap<String, Caller> = self
            .host
            .store()
            .as_ref()
            .map(|store| {
                store
                    .delegations()
                    .iter()
                    .filter(|d| {
                        self.effects.own_delegations.contains_key(&d.delegation_id)
                            && d.codex_child().is_some()
                            && d.status == DelegationStatus::Requested
                            && !running.contains(&d.delegation_id)
                    })
                    .filter_map(|d| {
                        self.callers
                            .caller(&d.parent.session_uid)
                            .ok()
                            .map(|caller| (d.parent.session_uid.clone(), caller))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let capacity = RunnerCapacity {
            running: &running,
            max_concurrent,
            policy: &policy,
            running_workers: self.running_worker_count(crate::plan_limits::Provider::Codex),
        };
        let own = &self.effects.own_delegations;
        let effects = self
            .host
            .admit_delegations_where(capacity, &callers, |d| own.contains_key(&d.delegation_id));
        for effect in effects {
            match effect {
                Effect::CheckStart {
                    id,
                    check,
                    new,
                    caller,
                } => {
                    let ceiling = self.ceiling_for(run_target(&new), START_LABEL);
                    let result = blocking(move || {
                        let mut new = *new;
                        check_delegation_run(&mut new, &caller, &ceiling?)
                    })
                    .await;
                    self.queued_start_checked(id, check, result);
                }
                Effect::StartRejected { id, error } => {
                    self.record_outcome(&id, Err(RunFailure::Failed(error)));
                }
                _ => unreachable!("admission effect"),
            }
        }
    }
    fn queued_start_checked(
        &mut self,
        id: String,
        check: RequestId,
        result: Result<Authority, String>,
    ) {
        if !self.continues("queued start") {
            return;
        }
        let Some(delegation) = self
            .host
            .store()
            .as_ref()
            .and_then(|store| store.delegation(&id))
            .cloned()
        else {
            return;
        };
        let result = result.and_then(|authority| {
            let authorized = self
                .effects
                .own_delegations
                .get(&id)
                .cloned()
                .ok_or_else(|| preview_notice(START_LABEL))?;
            self.recheck_run(
                START_LABEL,
                &authorized,
                &delegation_targets(&delegation),
                &authority,
            )?;
            Ok(authority)
        });
        let running = self.running_runs();
        let policy = self.policy().evaluation;
        let capacity = RunnerCapacity {
            running: &running,
            max_concurrent: self.settings().review.max_concurrent_reviews,
            policy: &policy,
            running_workers: self.running_worker_count(crate::plan_limits::Provider::Codex),
        };
        let caller = self.callers.caller(&delegation.parent.session_uid).ok();
        let effects =
            self.host
                .delegation_start_checked(&id, check, result, capacity, caller.as_ref());
        for effect in effects {
            match effect {
                Effect::Start(id) => self.start_run(&id),
                Effect::StartRejected { id, error } => {
                    self.record_outcome(&id, Err(RunFailure::Failed(error)))
                }
                Effect::Refresh(_) => {}
                _ => unreachable!("checked start effect"),
            }
        }
    }

    fn start_run(&mut self, id: &str) {
        let started = (|| {
            let delegation = self
                .host
                .store()
                .as_ref()
                .and_then(|store| store.delegation(id))
                .ok_or_else(|| format!("delegation {id} is not stored"))?;
            let root = self.host.work_root();
            let mut run = crate::delegations::codex_run(delegation, root)?;
            run.guidelines = self.run_instructions(&run.cwd, &delegation.parent.workspace)?;
            let stop = CodexStop::new();
            let environment = if !self.host.services().is_preview() {
                let mut environment =
                    CodexEnvironment::detect().map_err(|error| error.to_string())?;
                environment.stop = Some(stop.clone());
                environment
            } else {
                let fixture = self.fixture_of(&run.cwd, START_LABEL)?;
                let targets = delegation_targets(delegation);
                let authorized = self.authorize_process(START_LABEL, &targets)?;
                let env = self.fixture_child_env(&fixture)?;
                let codex_home = PathBuf::from(
                    value_of(&env, "CODEX_HOME").ok_or("the fixture child has no CODEX_HOME")?,
                );
                let services = self.host.services().clone();
                let child_env = env.clone();
                let before_spawn = BeforeSpawn::new(move |_| {
                    services
                        .recheck(&authorized)
                        .and_then(|()| services.recheck_git_work_trees(&authorized, &child_env))
                        .map_err(|denied| denied.notice().to_string())
                });
                CodexEnvironment {
                    search_path: value_of(&env, "PATH").cloned().unwrap_or_default(),
                    sessions_root: codex_home.join("sessions"),
                    child_env: Some(env),
                    before_spawn: Some(before_spawn),
                    stop: Some(stop.clone()),
                }
            };
            Ok::<_, String>((run, environment, stop))
        })();
        match started {
            Ok((run, environment, stop)) => {
                self.effects.runs.insert(id.to_string(), stop);
                self.effects.outbox.push(ExecutorEffect::Run {
                    id: id.to_string(),
                    run,
                    environment,
                });
            }
            Err(error) => self.record_outcome(id, Err(RunFailure::Failed(error))),
        }
    }
    pub fn run_progress(&mut self, id: &str, event: CodexRunEvent) {
        if !self.continues("progress") {
            return;
        }
        let Some(effects) = self
            .host
            .reduce_delegation(id, |delegation| Intent::Progress { delegation, event })
        else {
            return;
        };
        for effect in effects {
            match effect {
                Effect::RecordStarted { id, thread_id } => {
                    let now = chrono::Utc::now().to_rfc3339();
                    if let Err(error) = self.writable_store().and_then(|store| {
                        store
                            .mark_delegation_started(&id, &thread_id, &now)
                            .map_err(|error| error.to_string())
                    }) {
                        eprintln!("[delegation] {id}: {error}");
                    }
                }
                Effect::Refresh(_) => {}
                _ => unreachable!("progress effect"),
            }
        }
    }

    pub fn interrupt_runs_for_update(&mut self, ids: &[String]) -> Result<(), String> {
        if ids.is_empty() {
            return Ok(());
        }
        let timestamp = chrono::Utc::now().to_rfc3339();
        let store = self.drain_store()?;
        for id in ids {
            if store
                .delegation(id)
                .is_some_and(|row| row.status.is_active())
            {
                store
                    .set_delegation_status(id, DelegationStatus::Interrupted, &timestamp)
                    .map_err(|error| error.to_string())?;
            }
        }
        Ok(())
    }

    /// Iced's `finish_delegation`. A run stopped by normal shutdown records nothing.
    pub async fn finish_run(&mut self, id: &str, outcome: Outcome) -> Vec<ExecutorEffect> {
        self.effects.runs.remove(id);
        if !self.continues("finish") {
            return Vec::new();
        }
        if let Some(mut effects) = self
            .host
            .reduce_delegation(id, |delegation| Intent::Finished { delegation })
        {
            if let Some(Effect::RecordCompletion(id)) = effects.pop() {
                self.record_outcome(&id, outcome);
                self.request_finished_prs(&id);
            }
        }
        self.start_queued_runs().await;
        std::mem::take(&mut self.effects.outbox)
    }

    /// Iced's `record_delegation_outcome`, including the background parent.
    fn record_outcome(&mut self, id: &str, outcome: Outcome) {
        if !self.effects.own_delegations.contains_key(id) {
            // An imported record stays as Iced wrote it.
            eprintln!("[delegation] {id} is not this host's; its outcome is not recorded");
            return;
        }
        let now = chrono::Utc::now().to_rfc3339();
        let saved = self.writable_store().and_then(|store| {
            let delegation = store
                .delegation(id)
                .ok_or_else(|| format!("delegation {id} is not in the store"))?;
            if !delegation.status.is_active() {
                eprintln!(
                    "[delegation] {id} finished after it was {}; the result is dropped",
                    delegation.status.label()
                );
                return Ok(());
            }
            let minutes = delegation.options.time_limit_minutes.unwrap_or_default();
            let checkout = delegation.run_checkout().to_path_buf();
            let failed = |store: &mut TaskStore, message: String| {
                eprintln!("[delegation] {id} failed: {message}");
                store
                    .set_delegation_status(id, DelegationStatus::Failed { message }, &now)
                    .map_err(|error| error.to_string())
            };
            match outcome {
                Ok(outcome) => match store.complete_delegation(id, outcome.result, &now) {
                    Ok(()) => Ok(()),
                    Err(error) => {
                        failed(store, format!("could not store the Codex result: {error}"))
                    }
                },
                Err(RunFailure::TimeLimit) => {
                    let message =
                        crate::delegations::time_limit_message(minutes, Some(&checkout), false);
                    store
                        .stop_delegation_at_time_limit(id, message, &now)
                        .map_err(|error| error.to_string())
                }
                Err(RunFailure::Failed(message)) => failed(store, message),
            }
        });
        if let Err(error) = saved {
            eprintln!("[delegation] {id}: {error}");
        }
    }

    fn recheck_run(
        &self,
        label: &'static str,
        authorized: &AuthorizedTargets,
        targets: &[PathBuf],
        authority: &Authority,
    ) -> Result<(), String> {
        self.host
            .services()
            .recheck(authorized)
            .map_err(|denied| denied.notice().to_string())?;
        let mut targets = targets.to_vec();
        targets.extend([
            authority.checkout.clone(),
            authority.workdir.clone(),
            authority.repository.common_dir.clone(),
        ]);
        self.authorize_process(label, &targets).map(drop)
    }

    /// The gate's process decision for `targets` (denied with none).
    pub(super) fn authorize_process(
        &self,
        label: &'static str,
        targets: &[PathBuf],
    ) -> Result<AuthorizedTargets, String> {
        let class = Class {
            label,
            access: Access::Process,
        };
        self.host
            .services()
            .authorize_targets(class, targets)
            .map_err(|denied| denied.notice().to_string())
    }

    /// The fixture root holding `path`, resolved.
    pub(super) fn fixture_of(&self, path: &Path, label: &'static str) -> Result<PathBuf, String> {
        let actual = std::fs::canonicalize(path).map_err(|_| preview_notice(label))?;
        self.effects
            .fixtures
            .iter()
            .find(|fixture| actual.starts_with(fixture))
            .cloned()
            .ok_or_else(|| preview_notice(label))
    }

    /// Git discovery from `path` stops below the fixture's parent.
    pub(super) fn ceiling_for(&self, path: &Path, label: &'static str) -> Result<PathBuf, String> {
        if !self.host.services().is_preview() {
            return Ok(PathBuf::from("/"));
        }
        let fixture = self.fixture_of(path, label)?;
        Ok(fixture.parent().unwrap_or(&fixture).to_path_buf())
    }

    fn run_instructions(
        &self,
        cwd: &Path,
        workspace: &str,
    ) -> Result<Option<crate::guidelines::Guidelines>, String> {
        let root = self.host.desktop_root();
        if self.host.services().is_preview() {
            self.preview_roots()?
                .scoped(root)
                .map_err(|error| error.to_string())?;
        }
        let workspaces = self.saved_workspaces()?;
        let saved = workspaces.iter().find(|ws| ws.name == workspace);
        let workspace_off = saved.is_some_and(|ws| ws.guidelines_off);
        let places = saved.and_then(crate::guidelines::config_document_places);
        let instance_root = root.join(format!(
            "instance-{}",
            self.host.services().task_mcp().instance_id()
        ));
        if !self.host.services().is_preview() {
            if let Some(places) = &places {
                if let Err(error) = std::fs::create_dir_all(&places.docs_dir) {
                    eprintln!(
                        "[guidelines] cannot create the work's docs folder {}: {error}",
                        places.docs_dir.display()
                    );
                }
            }
        }
        Ok(crate::guidelines::launch_instructions(
            crate::guidelines::for_launch(
                root,
                cwd,
                workspace_off,
                crate::guidelines::InstructionFile::AgentsMd,
            ),
            places.as_ref(),
            false,
            if self.host.services().is_preview() {
                root
            } else {
                &instance_root
            },
        ))
    }
    fn fixture_child_env(&self, fixture: &Path) -> Result<Vec<(OsString, OsString)>, String> {
        let inherited = std::env::vars_os()
            .filter(|(name, _)| !name.to_str().is_none_or(|name| name.starts_with("GIT_")));
        let mut env = self
            .host
            .services()
            .child_env(inherited)
            .map_err(|error| format!("the fixture child environment: {error}"))?;
        let home = self
            .host
            .services()
            .state_root()
            .join("provider-homes/home");
        let codex_home = home.join(".codex");
        let roots = self.preview_roots()?;
        for dir in [home.parent().unwrap_or(&home), &home, &codex_home] {
            roots
                .create_private_dir(dir)
                .map_err(|error| format!("prepare {}: {error}", dir.display()))?;
        }
        let pinned: Vec<(OsString, OsString)> = vec![
            ("HOME".into(), home.clone().into()),
            ("CODEX_HOME".into(), codex_home.into()),
            (
                "GIT_CEILING_DIRECTORIES".into(),
                fixture.parent().unwrap_or(fixture).into(),
            ),
        ];
        env.retain(|(name, _)| !pinned.iter().any(|(pin, _)| pin == name));
        env.extend(pinned);
        let readable = env
            .iter()
            .filter_map(|(n, v)| Some((n.to_str()?.to_string(), v.to_str()?.to_string())))
            .collect::<Vec<_>>();
        crate::workers::validate_codex_trust_home(&home, &readable, |_| None)?;
        Ok(env)
    }
    /// Includes admitted runs until their runtime completion has been joined.
    pub fn active_run_count(&self) -> usize {
        self.effects.runs.len()
    }

    fn running_runs(&self) -> HashSet<String> {
        self.effects.runs.keys().cloned().collect()
    }
    pub(super) fn policy(&self) -> PolicyNow {
        let file = crate::plan_limits::PlanLimitsFile::load(
            &crate::plan_limits::PlanLimitsFile::path_in(self.host.work_root()),
        );
        let evaluation = crate::plan_limits::evaluate_policy(&file, chrono::Utc::now().timestamp());
        PolicyNow {
            report: evaluation.report.clone(),
            evaluation,
        }
    }
    pub(super) fn settings(&self) -> crate::settings::DesktopSettings {
        let root = self.host.desktop_root();
        // After Stage 4 handoff D the agent's snapshot is the source (S11).
        if let Some(view) = crate::host_view::current(root) {
            return (*view.settings).clone();
        }
        read_settings(&root.join("settings.json")).unwrap_or_else(|error| {
            eprintln!("{error}; using defaults");
            Default::default()
        })
    }
}

/// No `settings.json` is the state before any host saves settings (a new
/// install; the Iced carry-over that created it is gone). That is defaults,
/// not an error: this is read on every task-host tick.
fn read_settings(path: &std::path::Path) -> Result<crate::settings::DesktopSettings, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|error| format!("parse settings {}: {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Default::default()),
        Err(error) => Err(format!("read settings {}: {error}", path.display())),
    }
}

pub(super) fn value_of<'a>(env: &'a [(OsString, OsString)], name: &str) -> Option<&'a OsString> {
    env.iter()
        .rev()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value)
}

/// Where a run acts: its checkout (else the caller's), then extra folders.
fn new_targets(new: &NewDelegation) -> Vec<PathBuf> {
    std::iter::once(run_target(new))
        .chain(&new.options.add_dirs)
        .cloned()
        .collect()
}

fn run_target(new: &NewDelegation) -> &PathBuf {
    new.options.checkout.as_ref().unwrap_or(&new.parent.cwd)
}

fn delegation_targets(delegation: &Delegation) -> Vec<PathBuf> {
    std::iter::once(delegation.run_checkout().to_path_buf())
        .chain(delegation.options.add_dirs.iter().cloned())
        .collect()
}

/// Iced's `check_delegation_run` (src/main.rs), in the same order: the
/// core target checks, then the checkout's Git identity. Discovery stops
/// below `ceiling`, so it cannot leave the fixture.
fn check_delegation_run(
    new: &mut NewDelegation,
    caller: &CallerTab,
    ceiling: &Path,
) -> Result<Authority, String> {
    if ceiling == Path::new("/") {
        return crate::task_host::command::check_delegation_run(new, caller);
    }
    crate::delegations::check_run(new, caller)?;
    let path = new.options.checkout.as_deref().unwrap_or(&new.parent.cwd);
    let checkout = std::fs::canonicalize(path)
        .map_err(|error| format!("resolve delegation checkout {}: {error}", path.display()))?;
    let repository = crate::delegations::repository_identity(&checkout)?;
    let workdir = work_tree(&checkout, ceiling)?;
    let workdir = std::fs::canonicalize(&workdir).map_err(|error| {
        format!(
            "resolve delegation working directory {}: {error}",
            workdir.display()
        )
    })?;
    let roots = std::iter::once(&caller.home)
        .chain(caller.repos.iter())
        .map(|root| std::fs::canonicalize(root).ok())
        .collect();
    Ok(Authority {
        checkout,
        repository,
        workdir,
        roots,
    })
}

/// The work tree Git discovers from `checkout` (Iced opens it with git2),
/// with the caller's `GIT_*` variables cleared and discovery stopped below
/// `ceiling`. `rev-parse` only reads.
pub(super) fn work_tree(checkout: &Path, ceiling: &Path) -> Result<PathBuf, String> {
    let mut command = std::process::Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.to_str().is_none_or(|name| name.starts_with("GIT_")) {
            command.env_remove(name);
        }
    }
    let output = command
        .env("GIT_CEILING_DIRECTORIES", ceiling)
        .arg("-C")
        .arg(checkout)
        .args(["rev-parse", "--show-toplevel"])
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| format!("open delegation checkout {}: {error}", checkout.display()))?;
    if !output.status.success() {
        return Err(format!(
            "delegation checkout {} has no working directory: {}",
            checkout.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let path = String::from_utf8(output.stdout)
        .map_err(|_| format!("delegation checkout {} is not UTF-8", checkout.display()))?;
    Ok(PathBuf::from(path.trim_end_matches('\n')))
}

#[cfg(test)]
mod settings_file_tests {
    #[test]
    fn a_missing_file_is_defaults_and_a_bad_one_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        assert_eq!(
            serde_json::to_value(super::read_settings(&path).unwrap()).unwrap(),
            serde_json::to_value(crate::settings::DesktopSettings::default()).unwrap()
        );
        std::fs::write(&path, b"{not json").unwrap();
        assert!(super::read_settings(&path)
            .unwrap_err()
            .starts_with("parse settings"));
        std::fs::write(&path, br#"{"theme":"light"}"#).unwrap();
        assert_eq!(super::read_settings(&path).unwrap().theme, "light");
    }
}
