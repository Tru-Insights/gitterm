use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use anyhow::{bail, Context, Result};
use tokio::sync::{mpsc, watch, Mutex};

use super::{
    activation::{self, Armed},
    arm::Arm,
    paths::Paths,
    receipt::{Receipt, UpdateFailure, UpdateKind, UpdateLock, UpdatePolicy, UpdateState},
    supervisor::Launchd,
};
use crate::agentd::{lifecycle::Activity, protocol::v6::AgentActivity};

const LOCK_TIMEOUT: Duration = Duration::from_secs(10);
pub(in crate::agentd) const CAPABILITY: &str = "agent_update_v1";

pub(in crate::agentd) struct UpdateDriver {
    paths: Paths,
    changes: watch::Sender<Option<Receipt>>,
    operations: Mutex<()>,
    draining: AtomicBool,
}

impl UpdateDriver {
    pub(in crate::agentd) async fn new(root: std::path::PathBuf) -> Result<Option<Arc<Self>>> {
        tokio::task::spawn_blocking(move || {
            let Ok(paths) = Paths::live() else {
                return Ok(None);
            };
            if !paths.same_root(&root) {
                return Ok(None);
            }
            let receipt = Receipt::read(&paths.root)?;
            Ok(Some(Arc::new(Self {
                paths,
                changes: watch::channel(receipt).0,
                operations: Mutex::new(()),
                draining: AtomicBool::new(false),
            })))
        })
        .await?
    }

    pub(in crate::agentd) fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }

    pub(in crate::agentd) fn subscribe(&self) -> watch::Receiver<Option<Receipt>> {
        self.changes.subscribe()
    }

    pub(in crate::agentd) async fn request(
        &self,
        id: &str,
        policy: UpdatePolicy,
        retry_failed_package: bool,
    ) -> Result<Receipt> {
        if id.is_empty() || id.len() > 256 {
            bail!("request_id must contain 1 to 256 bytes");
        }
        let _serial = self.operations.lock().await;
        let copy = self.paths.clone();
        let package =
            tokio::task::spawn_blocking(move || activation::recorded_package(&copy)).await??;
        let receipt = activation::stage(
            &self.paths,
            &package,
            Some(id),
            UpdateKind::Update,
            policy,
            retry_failed_package,
            id.starts_with("install:"),
        )
        .await;
        let copy = self.paths.clone();
        let id = id.to_owned();
        let latest = tokio::task::spawn_blocking(move || {
            let lock = UpdateLock::acquire(&copy.root, LOCK_TIMEOUT)?;
            let mut latest = lock.read()?.context("no update receipt")?;
            if latest.state.can_cancel() && latest.request_id == id {
                if latest.state == UpdateState::Staged {
                    latest.transition(UpdateState::UpdatePending)?;
                }
                if policy == UpdatePolicy::Now {
                    latest.policy = policy;
                }
                lock.write(&latest)?;
            }
            Ok::<_, anyhow::Error>(latest)
        })
        .await?;
        if let Ok(latest) = latest {
            self.changes.send_replace(Some(latest));
        }
        receipt?;
        self.changes
            .borrow()
            .clone()
            .context("missing update receipt")
    }

    pub(in crate::agentd) async fn cancel(&self, id: &str) -> Result<Receipt> {
        let _serial = self.operations.lock().await;
        let root = self.paths.root.clone();
        let id = id.to_owned();
        let cancelled = tokio::task::spawn_blocking(move || {
            let lock = UpdateLock::acquire(&root, LOCK_TIMEOUT)?;
            let mut receipt = lock.read()?.context("no update is pending")?;
            if receipt.request_id != id {
                bail!("the pending update belongs to a different request_id");
            }
            receipt.transition(UpdateState::Cancelled)?;
            lock.write(&receipt)?;
            if let Some(arm) = Arm::read(lock.root())? {
                arm.remove_if_current(&lock)?;
            }
            Ok::<_, anyhow::Error>(receipt)
        })
        .await??;
        self.changes.send_replace(Some(cancelled.clone()));
        Ok(cancelled)
    }

    pub(in crate::agentd) async fn drive(
        self: Arc<Self>,
        activity: Activity,
        drain: mpsc::Sender<Drain>,
        stop: tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        let mut changes = self.subscribe();
        let mut activity = activity.subscribe();
        loop {
            let pending = changes.borrow_and_update().clone();
            let current = *activity.borrow_and_update();
            let pending = pending.filter(|r| r.kind == UpdateKind::Update && r.state.can_cancel());
            if let Some(pending) = pending.as_ref() {
                if can_drain(pending.policy, &current) {
                    let package_changed = {
                        let package = pending.package.clone();
                        let original = pending.sha256.clone();
                        tokio::task::spawn_blocking(move || {
                            super::package::package_hash(&package).map(|hash| hash != original)
                        })
                        .await?
                    };
                    match package_changed {
                        Ok(true) => {
                            if let Err(error) = activation::stage(
                                &self.paths,
                                &pending.package,
                                None,
                                UpdateKind::Update,
                                pending.policy,
                                false,
                                false,
                            )
                            .await
                            {
                                self.fail_if_pending(
                                    pending,
                                    "package_changed",
                                    format!("{error:#}"),
                                )
                                .await?;
                            }
                            let root = self.paths.root.clone();
                            let latest =
                                tokio::task::spawn_blocking(move || Receipt::read(&root)).await??;
                            self.changes.send_replace(latest);
                            continue;
                        }
                        Err(error) => {
                            self.fail_if_pending(pending, "package_changed", format!("{error:#}"))
                                .await?;
                            continue;
                        }
                        Ok(false) => (),
                    }
                    let paths = self.paths.clone();
                    let input = pending.clone();
                    let now_activity = activity.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        let mut armed = activation::arm(&paths, &input, &Launchd::current())?;
                        if !can_drain(input.policy, &now_activity.borrow()) {
                            armed.disarm(&paths)?;
                            return Ok(None);
                        }
                        armed.draining(&paths)?;
                        Ok::<_, anyhow::Error>(Some((
                            armed,
                            Receipt::read(&paths.root)?.context("draining receipt missing")?,
                        )))
                    })
                    .await?;
                    match result {
                        Ok(Some((armed, receipt))) => {
                            self.draining.store(true, Ordering::Release);
                            armed.expire_after_drain_deadline(self.paths.clone());
                            self.changes.send_replace(Some(receipt));
                            drain
                                .send(Drain {
                                    paths: self.paths.clone(),
                                    armed,
                                })
                                .await
                                .map_err(|_| {
                                    anyhow::anyhow!(
                                        "agent serve loop ended before accepting the drain"
                                    )
                                })?;
                            return Ok(());
                        }
                        Ok(None) => continue,
                        Err(error) => {
                            self.fail_if_pending(
                                pending,
                                "guard_unavailable",
                                format!("{error:#}"),
                            )
                            .await?;
                        }
                    }
                }
            }
            tokio::select! {
                _ = stop.cancelled() => return Ok(()),
                result = changes.changed() => result?,
                result = activity.changed(), if pending.is_some() => result?,
            }
        }
    }

    async fn fail_if_pending(&self, pending: &Receipt, code: &str, detail: String) -> Result<()> {
        let paths = self.paths.clone();
        let request_id = pending.request_id.clone();
        let code = code.to_owned();
        let receipt = tokio::task::spawn_blocking(move || {
            let lock = UpdateLock::acquire(&paths.root, LOCK_TIMEOUT)?;
            let mut latest = lock.read()?.context("pending receipt disappeared")?;
            if latest.request_id == request_id && latest.state.can_cancel() {
                latest.last_error = Some(UpdateFailure { code, detail });
                latest.transition(UpdateState::Failed)?;
                lock.write(&latest)?;
            }
            Ok::<_, anyhow::Error>(latest)
        })
        .await??;
        self.changes.send_replace(Some(receipt));
        Ok(())
    }
}

pub(in crate::agentd) struct Drain {
    paths: Paths,
    armed: Armed,
}

impl Drain {
    pub(in crate::agentd) async fn activate(self) -> Result<()> {
        tokio::task::spawn_blocking(move || {
            let supervisor = Launchd::current();
            let receipt = self.armed.activate(&self.paths, &supervisor)?;
            activation::wait_for_finish(&self.paths, &receipt, &supervisor)
        })
        .await?
    }
}

pub(in crate::agentd) fn blocked(activity: &AgentActivity) -> Vec<&'static str> {
    [
        ("chats_busy", activity.chats_busy),
        ("chats_awaiting_input", activity.chats_awaiting_input),
        ("workers", activity.workers),
        ("runs", activity.runs),
        ("delegations_open", activity.delegations_open),
        ("terminals", activity.terminals),
    ]
    .into_iter()
    .filter_map(|(name, count)| (count > 0).then_some(name))
    .collect()
}

fn can_drain(policy: UpdatePolicy, activity: &AgentActivity) -> bool {
    policy == UpdatePolicy::Now || *activity == AgentActivity::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_waits_for_idle() {
        let mut activity = AgentActivity {
            workers: 2,
            ..Default::default()
        };
        assert!(!can_drain(UpdatePolicy::WhenIdle, &activity));
        assert_eq!(blocked(&activity), ["workers"]);
        activity.workers = 0;
        assert!(can_drain(UpdatePolicy::WhenIdle, &activity));
    }

    #[test]
    fn idle_update_counts_terminals() {
        let activity = AgentActivity {
            terminals: 1,
            ..Default::default()
        };
        assert_eq!(blocked(&activity), ["terminals"]);
        assert!(!can_drain(UpdatePolicy::WhenIdle, &activity));
        assert!(can_drain(UpdatePolicy::Now, &activity));
    }
}
