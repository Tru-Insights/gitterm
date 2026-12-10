//! PR polling belongs to the agent's task ownership lifetime.
use super::{local_host::LocalHost, task_host::AgentDeliverySink};
use gitterm_core::work::{pr_watch::LivePrs, pr_watch_delivery::AutoTell};
use std::{
    collections::HashMap,
    sync::{Arc, Weak},
    time::Duration,
};

pub(super) async fn run(
    live: Arc<LivePrs>,
    local: Weak<LocalHost>,
    snapshots: tokio::sync::watch::Sender<super::protocol::v6::WatchTasksEvent>,
    stopped: tokio_util::sync::CancellationToken,
) -> Result<(), String> {
    let registering = live.clone();
    match tokio::task::spawn_blocking(move || registering.register_background()).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            live.publish_error(error.clone());
            return Err(error);
        }
        Err(error) => {
            let error = format!("Register PR input consumer: {error}");
            live.publish_error(error.clone());
            return Err(error);
        }
    }
    tokio::join!(
        watch(live.clone(), local, snapshots, stopped.clone()),
        workers(live.clone(), stopped)
    );
    tokio::task::spawn_blocking(move || live.finish())
        .await
        .map_err(|e| format!("Finish PR owner: {e}"))?
}
async fn workers(live: Arc<LivePrs>, stopped: tokio_util::sync::CancellationToken) {
    loop {
        if stopped.is_cancelled() {
            break;
        }
        let worker = live.clone();
        match tokio::task::spawn_blocking(move || worker.poll_worker_jobs()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => live.publish_error(error),
            Err(error) => live.publish_error(format!("Worker PR scan: {error}")),
        }
        tokio::select! { _ = stopped.cancelled() => break, _ = tokio::time::sleep(Duration::from_secs(5)) => {} }
    }
}
async fn watch(
    live: Arc<LivePrs>,
    local: Weak<LocalHost>,
    snapshots: tokio::sync::watch::Sender<super::protocol::v6::WatchTasksEvent>,
    stopped: tokio_util::sync::CancellationToken,
) {
    let mut delivery = None;
    let mut published = None;
    loop {
        if stopped.is_cancelled() {
            break;
        }
        let worker = live.clone();
        let result = tokio::task::spawn_blocking(move || worker.refresh_background()).await;
        if let Err(error) = result.unwrap_or_else(|e| Err(format!("PR watch worker: {e}"))) {
            live.publish_error(error);
        }
        if let Some(local) = local.upgrade() {
            let mut recipients = HashMap::new();
            for chat in local.agent_chats() {
                if chat.activity == super::claude_chats::ChatActivity::Idle {
                    if let Some(conversation) = chat.claude_session_id {
                        recipients.entry(conversation).or_insert(chat.session_uid);
                    }
                }
            }
            for pane in local
                .pane_chats()
                .into_iter()
                .filter(|p| !p.remote && !p.busy)
            {
                if let Some(conversation) = pane.chat_session_id {
                    recipients.entry(conversation).or_insert(pane.session_uid);
                }
            }
            if delivery.is_none() {
                match AutoTell::load(&live.root) {
                    Ok(loaded) => delivery = Some(loaded),
                    Err(error) => live.publish_error(error),
                }
            }
            let enabled =
                super::task_executor::read_settings(&live.root).map(|s| s.pr_watch.auto_tell);
            let result = match enabled {
                Ok(enabled) => match &mut delivery {
                    Some(delivery) => {
                        delivery
                            .tick(
                                &live,
                                &AgentDeliverySink(Arc::downgrade(&local)),
                                &recipients,
                                enabled,
                            )
                            .await
                    }
                    None => Ok(()),
                },
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                live.publish_error(error);
            }
        }
        let snapshot = live.snapshot();
        if published.as_ref() != Some(&snapshot) {
            match serde_json::to_string(&snapshot) {
                Ok(json) => {
                    snapshots.send_modify(|event| {
                        event.pr_watch_json = Some(json);
                        event.revision += 1;
                    });
                    published = Some(snapshot);
                }
                Err(error) => live.publish_error(format!("Encode PR snapshot: {error}")),
            }
        }
        tokio::select! {
            _ = stopped.cancelled() => break,
            _ = live.notified() => {},
            _ = tokio::time::sleep(live.delay()) => {},
        }
    }
}

#[cfg(test)]
#[path = "pr_watch_tests.rs"]
pub(crate) mod tests;
