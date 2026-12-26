use std::{net::SocketAddr, path::PathBuf, pin::Pin, sync::Arc, time::Duration};

use futures_util::{stream, Stream, StreamExt};
use tokio::{sync::watch, time::Instant};
use tonic::{Request, Response, Status};

use super::{
    claude_chats::ChatActivity,
    protocol::v6::{
        lifecycle_server::Lifecycle, AgentActivity, AgentHealth, LifecycleState, WatchHealthRequest,
    },
    server::{GitTermAgentService, PROTOCOL_VERSION},
};

pub(super) const CAPABILITY: &str = "lifecycle_v1";
const MIN_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Clone)]
pub(super) struct Activity(watch::Sender<AgentActivity>);

impl Default for Activity {
    fn default() -> Self {
        Self(watch::Sender::new(AgentActivity::default()))
    }
}

impl Activity {
    pub(super) fn chat_changed(&self, before: ChatActivity, after: ChatActivity) {
        if before == after {
            return;
        }
        self.0.send_modify(|activity| {
            if let Some(count) = chat_count(activity, before) {
                *count -= 1;
            }
            if let Some(count) = chat_count(activity, after) {
                *count += 1;
            }
        });
    }

    pub(super) fn pty_started(&self, worker: bool) -> PtyActivity {
        self.0.send_modify(|activity| {
            activity.terminals += 1;
            activity.workers += u64::from(worker);
        });
        PtyActivity {
            activity: self.clone(),
            worker,
        }
    }

    pub(super) fn runs_changed(&self, count: usize) {
        self.set_count(count, |activity| &mut activity.runs);
    }

    pub(super) fn delegations_changed(&self, count: usize) {
        self.set_count(count, |activity| &mut activity.delegations_open);
    }

    fn set_count(&self, count: usize, select: impl FnOnce(&mut AgentActivity) -> &mut u64) {
        self.0.send_if_modified(|activity| {
            let slot = select(activity);
            let count = count as u64;
            let changed = *slot != count;
            *slot = count;
            changed
        });
    }

    #[cfg(test)]
    pub(super) fn current(&self) -> AgentActivity {
        *self.0.borrow()
    }
}

fn chat_count(activity: &mut AgentActivity, state: ChatActivity) -> Option<&mut u64> {
    match state {
        ChatActivity::Idle => None,
        ChatActivity::TurnRunning => Some(&mut activity.chats_busy),
        ChatActivity::AwaitingInput => Some(&mut activity.chats_awaiting_input),
    }
}

pub(super) struct PtyActivity {
    activity: Activity,
    worker: bool,
}

impl Drop for PtyActivity {
    fn drop(&mut self) {
        self.activity.0.send_modify(|activity| {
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
        let endpoint = if super::local_owner_server::owner_proof(&request).is_some() {
            self.owner_endpoint
        } else if self.distinct_legacy_owner && self.agent.is_local(&request) {
            request.local_addr()
        } else {
            None
        };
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
        let stream = if owner {
            watch_activity(health, self.agent.health_activity())
        } else {
            // The fields visible to this principal cannot change in slice 1.
            Box::pin(stream::once(async move { Ok(health) }).chain(stream::pending()))
        };
        Ok(Response::new(stream))
    }
}

fn watch_activity(mut health: AgentHealth, activity: &Activity) -> HealthStream {
    let mut rx = activity.0.subscribe();
    health.activity = Some(*rx.borrow_and_update());
    let state = (rx, health.clone(), Instant::now() + MIN_INTERVAL);
    Box::pin(
        stream::once(async move { Ok(health) }).chain(stream::unfold(
            state,
            |(mut rx, mut health, mut deadline)| async move {
                loop {
                    rx.changed().await.ok()?;
                    if Some(*rx.borrow_and_update()) == health.activity {
                        continue;
                    }
                    // Only an actual change arms this one-shot delay. Changes
                    // during the delay need no queue: sample the latest at expiry.
                    tokio::time::sleep_until(deadline).await;
                    let latest = *rx.borrow_and_update();
                    if Some(latest) != health.activity {
                        health.activity = Some(latest);
                        deadline = Instant::now() + MIN_INTERVAL;
                        return Some((Ok(health.clone()), (rx, health, deadline)));
                    }
                }
            },
        )),
    )
}

#[cfg(test)]
mod tests;
