use std::{net::SocketAddr, path::PathBuf, pin::Pin, sync::Arc, time::Duration};

use futures_util::{stream, Stream, StreamExt};
use tokio::{sync::watch, time::Instant};
use tonic::{Request, Response, Status};

use super::{
    claude_chats::ChatActivity,
    protocol::v6::{
        lifecycle_server::Lifecycle, AgentActivity, AgentHealth, AgentUpdateReceipt,
        CancelAgentUpdateRequest, LifecycleState, RemoteAccessStatus, RequestAgentUpdateRequest,
        WatchHealthRequest,
    },
    server::{GitTermAgentService, PROTOCOL_VERSION},
};

pub(super) const CAPABILITY: &str = "lifecycle_v1";
const MIN_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Clone)]
pub(super) struct Activity {
    sessions: watch::Sender<AgentActivity>,
    task_work: watch::Sender<TaskWorkState>,
    remote_access: watch::Sender<Option<RemoteAccessStatus>>,
}

impl Default for Activity {
    fn default() -> Self {
        Self {
            sessions: watch::Sender::new(AgentActivity::default()),
            task_work: watch::Sender::new(TaskWorkState::default()),
            remote_access: watch::Sender::new(None),
        }
    }
}

impl Activity {
    pub(super) fn set_remote_access(&self, status: RemoteAccessStatus) {
        self.remote_access.send_if_modified(|previous| {
            if previous.as_ref() == Some(&status) {
                return false;
            }
            *previous = Some(status);
            true
        });
    }

    pub(super) fn chat_changed(&self, before: ChatActivity, after: ChatActivity) {
        if before == after {
            return;
        }
        self.sessions.send_modify(|activity| {
            if let Some(count) = chat_count(activity, before) {
                *count -= 1;
            }
            if let Some(count) = chat_count(activity, after) {
                *count += 1;
            }
        });
    }

    pub(super) fn pty_started(&self, worker: bool) -> PtyActivity {
        self.sessions.send_modify(|activity| {
            activity.terminals += 1;
            activity.workers += u64::from(worker);
        });
        PtyActivity {
            activity: self.clone(),
            worker,
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn admit_preview(&self) -> Option<PreviewActivity> {
        self.sessions
            .send_if_modified(|activity| {
                if self.task_work.borrow().draining {
                    return false;
                }
                activity.preview_agents += 1;
                true
            })
            .then(|| PreviewActivity(self.clone()))
    }

    #[cfg(all(target_os = "macos", feature = "stt"))]
    pub(super) fn admit_dictation(&self) -> Option<DictationActivity> {
        self.sessions
            .send_if_modified(|activity| {
                if self.task_work.borrow().draining {
                    return false;
                }
                activity.dictations += 1;
                true
            })
            .then(|| DictationActivity(self.clone()))
    }

    pub(super) fn runs_changed(&self, count: usize) {
        self.set_count(count, |activity| &mut activity.runs);
    }

    pub(super) fn delegations_changed(&self, count: usize) {
        self.set_count(count, |activity| &mut activity.delegations_open);
    }

    fn set_count(&self, count: usize, select: impl FnOnce(&mut AgentActivity) -> &mut u64) {
        self.sessions.send_if_modified(|activity| {
            let slot = select(activity);
            let count = count as u64;
            let changed = *slot != count;
            *slot = count;
            changed
        });
    }

    #[cfg(target_os = "macos")]
    pub(super) fn subscribe(&self) -> watch::Receiver<AgentActivity> {
        self.sessions.subscribe()
    }

    pub(super) fn admit_task_work(&self) -> Option<TaskWork> {
        let mut accepted = false;
        self.task_work.send_if_modified(|state| {
            if state.draining {
                return false;
            }
            accepted = true;
            state.count += 1;
            state.count == 1
        });
        accepted.then(|| TaskWork(self.task_work.clone()))
    }

    #[cfg(target_os = "macos")]
    pub(super) fn close_for_update(&self, force: bool) -> bool {
        self.close_admission(force, None)
    }

    #[cfg(target_os = "macos")]
    pub(super) fn close_for_confirmed_update(&self, expected: &AgentActivity) -> bool {
        self.close_admission(false, Some(expected))
    }

    #[cfg(target_os = "macos")]
    fn close_admission(&self, force: bool, expected: Option<&AgentActivity>) -> bool {
        let sessions = self.sessions.borrow();
        let allow = expected.map_or(force || *sessions == AgentActivity::default(), |counts| {
            gitterm_core::remote::lifecycle::activity_within_confirmation(&sessions, counts)
        });
        self.task_work.send_if_modified(|state| {
            // An admitted launch can acquire a PTY after the counters were
            // sampled. Wait for it to publish or finish before closing the gate.
            if state.draining || !allow || (!force && state.count != 0) {
                return false;
            }
            state.draining = true;
            true
        })
    }

    #[cfg(target_os = "macos")]
    pub(super) fn reopen_after_failed_drain(&self) {
        self.task_work.send_modify(|state| state.draining = false);
    }

    #[cfg(target_os = "macos")]
    pub(super) fn is_draining(&self) -> bool {
        self.task_work.borrow().draining
    }

    #[cfg(target_os = "macos")]
    pub(super) fn task_work_count(&self) -> usize {
        self.task_work.borrow().count
    }

    #[cfg(target_os = "macos")]
    pub(super) fn subscribe_task_work(&self) -> watch::Receiver<TaskWorkState> {
        self.task_work.subscribe()
    }

    #[cfg(test)]
    pub(super) fn current(&self) -> AgentActivity {
        *self.sessions.borrow()
    }
}

#[derive(Default)]
pub(super) struct TaskWorkState {
    pub(super) count: usize,
    pub(super) draining: bool,
}

pub(super) struct TaskWork(watch::Sender<TaskWorkState>);

impl Drop for TaskWork {
    fn drop(&mut self) {
        self.0.send_if_modified(|state| {
            state.count -= 1;
            state.count == 0
        });
    }
}

fn chat_count(activity: &mut AgentActivity, state: ChatActivity) -> Option<&mut u64> {
    match state {
        ChatActivity::Idle => None,
        ChatActivity::TurnRunning => Some(&mut activity.chats_busy),
        ChatActivity::AwaitingInput => Some(&mut activity.chats_awaiting_input),
    }
}

#[cfg(target_os = "macos")]
pub(super) struct PreviewActivity(Activity);

#[cfg(target_os = "macos")]
impl Drop for PreviewActivity {
    fn drop(&mut self) {
        self.0
            .sessions
            .send_modify(|activity| activity.preview_agents -= 1);
    }
}

#[cfg(all(target_os = "macos", feature = "stt"))]
pub(super) struct DictationActivity(Activity);

#[cfg(all(target_os = "macos", feature = "stt"))]
impl Drop for DictationActivity {
    fn drop(&mut self) {
        self.0
            .sessions
            .send_modify(|activity| activity.dictations -= 1);
    }
}

pub(super) struct PtyActivity {
    activity: Activity,
    worker: bool,
}

impl Drop for PtyActivity {
    fn drop(&mut self) {
        self.activity.sessions.send_modify(|activity| {
            activity.terminals -= 1;
            activity.workers -= u64::from(self.worker);
        });
    }
}

#[derive(Clone)]
pub(super) struct HealthService {
    pub(super) agent: GitTermAgentService,
    pub(super) root: Arc<PathBuf>,
    pub(super) owner_endpoint: Option<SocketAddr>,
    pub(super) distinct_legacy_owner: bool,
}

type HealthStream = Pin<Box<dyn Stream<Item = Result<AgentHealth, Status>> + Send>>;

#[tonic::async_trait]
impl Lifecycle for HealthService {
    type WatchStream = HealthStream;

    async fn watch(
        &self,
        request: Request<WatchHealthRequest>,
    ) -> Result<Response<Self::WatchStream>, Status> {
        #[cfg(target_os = "macos")]
        let claim = if let Some(floor) = self
            .agent
            .stage4_floor()
            .filter(|_| super::local_owner_server::owner_proof(&request).is_some())
        {
            floor.gpui_claims.claim(request.metadata())?
        } else {
            None
        };
        let endpoint = self.endpoint(&request);
        let owner = endpoint.is_some();
        let health = AgentHealth {
            agent_version: super::config::AGENT_VERSION.into(),
            protocol: PROTOCOL_VERSION,
            capabilities: self.agent.health_capabilities(),
            root: owner.then(|| self.root.to_string_lossy().into_owned()),
            endpoint: endpoint.map(|addr| addr.to_string()),
            state: LifecycleState::Ready.into(),
            ..Default::default()
        };
        #[cfg(target_os = "macos")]
        let updater = self.agent.updater.as_ref().filter(|_| owner);
        #[cfg(not(target_os = "macos"))]
        let updater = None::<()>;
        let stream: HealthStream = match updater {
            #[cfg(target_os = "macos")]
            Some(updater) => watch_updates(
                health,
                self.agent.health_activity().subscribe(),
                updater.subscribe(),
                self.agent.health_activity().remote_access.subscribe(),
            ),
            _ if owner => watch_activity(health, self.agent.health_activity()),
            // The fields visible to this principal cannot change in slice 1.
            _ => Box::pin(stream::once(async move { Ok(health) }).chain(stream::pending())),
        };
        #[cfg(target_os = "macos")]
        #[allow(clippy::result_large_err)] // Leave tonic status in the response stream.
        let stream: HealthStream = Box::pin(stream.map(move |event| {
            let _claim = &claim;
            event
        }));
        Ok(Response::new(stream))
    }

    async fn request_update(
        &self,
        request: Request<RequestAgentUpdateRequest>,
    ) -> Result<Response<AgentUpdateReceipt>, Status> {
        #[cfg(target_os = "macos")]
        {
            use super::protocol::v6::AgentUpdatePolicy;
            use super::update::receipt::UpdatePolicy;
            let updater = self.updater(&request)?;
            let request = request.into_inner();
            let policy = match request.policy() {
                AgentUpdatePolicy::WhenIdle => UpdatePolicy::WhenIdle,
                AgentUpdatePolicy::Now => UpdatePolicy::Now,
                _ => return Err(Status::invalid_argument("update policy is required")),
            };
            let receipt = updater
                .request(
                    &request.request_id,
                    policy,
                    request.retry_failed_package,
                    request.expected_activity,
                )
                .await
                .map_err(|error| {
                    use gitterm_core::remote::lifecycle::{update_refusal, PACKAGE_FAILED_BEFORE};
                    if let Some(failed) = error.downcast_ref::<super::update::PackageFailedBefore>()
                    {
                        return update_refusal(&super::protocol::v6::AgentUpdateError {
                            code: PACKAGE_FAILED_BEFORE.into(),
                            detail: failed.detail.clone(),
                            sha256: failed.hash.clone(),
                        });
                    }
                    Status::failed_precondition(format!("{error:#}"))
                })?;
            let current = *self.agent.health_activity().subscribe().borrow();
            return Ok(Response::new(update_receipt(&receipt, &current)));
        }
        #[cfg(not(target_os = "macos"))]
        {
            drop(request);
            Err(Status::unimplemented(
                "this host uses its own service supervisor",
            ))
        }
    }

    async fn cancel_update(
        &self,
        request: Request<CancelAgentUpdateRequest>,
    ) -> Result<Response<AgentUpdateReceipt>, Status> {
        #[cfg(target_os = "macos")]
        {
            let updater = self.updater(&request)?;
            let receipt = updater
                .cancel(&request.into_inner().request_id)
                .await
                .map_err(|error| Status::failed_precondition(format!("{error:#}")))?;
            return Ok(Response::new(update_receipt(
                &receipt,
                &AgentActivity::default(),
            )));
        }
        #[cfg(not(target_os = "macos"))]
        {
            drop(request);
            Err(Status::unimplemented(
                "this host uses its own service supervisor",
            ))
        }
    }
}

impl HealthService {
    fn endpoint<T>(&self, request: &Request<T>) -> Option<SocketAddr> {
        if request
            .metadata()
            .contains_key(gitterm_core::remote::metadata::CONNECTION)
        {
            return None;
        }
        if super::local_owner_server::owner_proof(request).is_some() {
            self.owner_endpoint
        } else if self.distinct_legacy_owner && self.agent.is_local(request) {
            request.local_addr()
        } else {
            None
        }
    }

    #[cfg(target_os = "macos")]
    #[allow(clippy::result_large_err)] // Tonic's status contract.
    fn updater<T>(
        &self,
        request: &Request<T>,
    ) -> Result<&super::update::driver::UpdateDriver, Status> {
        self.endpoint(request)
            .ok_or_else(|| Status::permission_denied("agent updates require the local owner"))?;
        self.agent
            .updater
            .as_deref()
            .ok_or_else(|| Status::unimplemented("this installation has no update supervisor"))
    }
}

#[cfg(target_os = "macos")]
fn update_receipt(
    receipt: &super::update::receipt::Receipt,
    activity: &AgentActivity,
) -> AgentUpdateReceipt {
    use super::{
        protocol::v6::{AgentUpdateError, AgentUpdatePolicy},
        update::{
            driver::blocked,
            receipt::{UpdatePolicy, UpdateState},
        },
    };
    AgentUpdateReceipt {
        request_id: receipt.request_id.clone(),
        from_version: receipt.from.clone(),
        to_version: receipt.to.clone(),
        sha256: receipt.sha256.clone(),
        policy: match receipt.policy {
            UpdatePolicy::Now => AgentUpdatePolicy::Now,
            UpdatePolicy::WhenIdle => AgentUpdatePolicy::WhenIdle,
        }
        .into(),
        state: receipt.state.as_str().into(),
        last_error: receipt.last_error.as_ref().map(|error| AgentUpdateError {
            code: error.code.clone(),
            detail: error.detail.clone(),
            sha256: receipt.sha256.clone(),
        }),
        blocked_by: if receipt.state == UpdateState::UpdatePending
            && receipt.policy == UpdatePolicy::WhenIdle
        {
            blocked(activity).into_iter().map(str::to_owned).collect()
        } else {
            Vec::new()
        },
    }
}

#[cfg(target_os = "macos")]
fn watch_updates(
    mut health: AgentHealth,
    mut activity: watch::Receiver<AgentActivity>,
    mut updates: watch::Receiver<Option<super::update::driver::DriverUpdate>>,
    mut remote_access: watch::Receiver<Option<RemoteAccessStatus>>,
) -> HealthStream {
    project_update(
        &mut health,
        *activity.borrow_and_update(),
        updates
            .borrow_and_update()
            .as_ref()
            .map(|update| &update.receipt),
    );
    health.remote_access = remote_access.borrow_and_update().clone();
    let state = (
        activity,
        updates,
        remote_access,
        health.clone(),
        Instant::now() + MIN_INTERVAL,
    );
    Box::pin(
        stream::once(async move { Ok(health) }).chain(stream::unfold(
            state,
            |(mut activity, mut updates, mut remote_access, mut last, mut deadline)| async move {
                loop {
                    tokio::select! {
                        result = activity.changed() => result.ok()?,
                        result = updates.changed() => result.ok()?,
                        result = remote_access.changed() => result.ok()?,
                    }
                    tokio::time::sleep_until(deadline).await;
                    let mut latest = last.clone();
                    project_update(
                        &mut latest,
                        *activity.borrow_and_update(),
                        updates
                            .borrow_and_update()
                            .as_ref()
                            .map(|update| &update.receipt),
                    );
                    latest.remote_access = remote_access.borrow_and_update().clone();
                    if latest != last {
                        last = latest.clone();
                        deadline = Instant::now() + MIN_INTERVAL;
                        return Some((
                            Ok(latest),
                            (activity, updates, remote_access, last, deadline),
                        ));
                    }
                }
            },
        )),
    )
}

#[cfg(target_os = "macos")]
fn project_update(
    health: &mut AgentHealth,
    activity: AgentActivity,
    receipt: Option<&super::update::receipt::Receipt>,
) {
    use super::update::receipt::UpdateState;
    health.activity = Some(activity);
    health.pending_update = None;
    health.last_update = None;
    health.last_error = None;
    health.state = LifecycleState::Ready.into();
    if let Some(receipt) = receipt {
        let projection = update_receipt(receipt, &activity);
        health.last_error.clone_from(&projection.last_error);
        if receipt.state.is_end() {
            health.last_update = Some(projection);
            return;
        }
        health.pending_update = Some(projection);
        health.state = match receipt.state {
            UpdateState::Staged | UpdateState::UpdatePending => LifecycleState::UpdatePending,
            UpdateState::Draining => LifecycleState::Draining,
            UpdateState::Activating => LifecycleState::Activating,
            UpdateState::Starting => LifecycleState::Starting,
            UpdateState::Restoring => LifecycleState::Restoring,
            _ => LifecycleState::Ready,
        }
        .into();
    }
}

fn watch_activity(mut health: AgentHealth, activity: &Activity) -> HealthStream {
    let mut rx = activity.sessions.subscribe();
    let mut remote_access = activity.remote_access.subscribe();
    health.activity = Some(*rx.borrow_and_update());
    health.remote_access = remote_access.borrow_and_update().clone();
    let state = (
        rx,
        remote_access,
        health.clone(),
        Instant::now() + MIN_INTERVAL,
    );
    Box::pin(
        stream::once(async move { Ok(health) }).chain(stream::unfold(
            state,
            |(mut rx, mut remote_access, mut health, mut deadline)| async move {
                loop {
                    tokio::select! {
                        result = rx.changed() => result.ok()?,
                        result = remote_access.changed() => result.ok()?,
                    }
                    // Only an actual change arms this one-shot delay. Changes
                    // during the delay need no queue: sample the latest at expiry.
                    tokio::time::sleep_until(deadline).await;
                    let latest = *rx.borrow_and_update();
                    let remote = remote_access.borrow_and_update().clone();
                    if Some(latest) != health.activity || remote != health.remote_access {
                        health.activity = Some(latest);
                        health.remote_access = remote;
                        deadline = Instant::now() + MIN_INTERVAL;
                        return Some((Ok(health.clone()), (rx, remote_access, health, deadline)));
                    }
                }
            },
        )),
    )
}

#[cfg(test)]
mod tests;
