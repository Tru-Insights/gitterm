//! PR polling belongs to the agent's task ownership lifetime.
use super::{local_host::LocalHost, task_host::AgentDeliverySink};
use gitterm_core::work::{pr_watch::LivePrs, pr_watch_delivery::AutoTell};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
    time::Duration,
};

pub(super) async fn run(
    live: Arc<LivePrs>,
    local: Weak<LocalHost>,
    legacy: tokio::sync::watch::Sender<Option<Arc<String>>>,
    stopped: tokio_util::sync::CancellationToken,
    settings_root: PathBuf,
    stream: Arc<super::pr_stream::PrStream>,
) -> Result<(), String> {
    let registering = live.clone();
    match tokio::task::spawn_blocking(move || registering.register_background()).await {
        Ok(Ok(())) => {}
        // Asked to stop before it registered: a clean stop, not a failure.
        Ok(Err(_)) if stopped.is_cancelled() => return finish(live).await,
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
    #[cfg(target_os = "macos")]
    let catalog = local
        .upgrade()
        .and_then(|local| local.workspace_catalog().cloned());
    #[cfg(target_os = "macos")]
    let changes = catalog
        .as_ref()
        .map(|catalog| catalog.work_inputs().catalog.subscribe());
    #[cfg(target_os = "macos")]
    let catalog_watch = catalog_changes(live.clone(), changes, stopped.clone());
    #[cfg(target_os = "macos")]
    let join = join_index_repos(live.clone(), catalog, stopped.clone());
    #[cfg(not(target_os = "macos"))]
    let join = std::future::ready(());
    #[cfg(not(target_os = "macos"))]
    let catalog_watch = std::future::ready(());
    tokio::join!(
        watch(
            live.clone(),
            local,
            legacy,
            stopped.clone(),
            &settings_root,
            stream,
        ),
        workers(live.clone(), stopped),
        catalog_watch,
        join,
    );
    finish(live).await
}

async fn finish(live: Arc<LivePrs>) -> Result<(), String> {
    tokio::task::spawn_blocking(move || live.finish())
        .await
        .map_err(|e| format!("Finish PR owner: {e}"))?
}
#[cfg(target_os = "macos")]
async fn catalog_changes(
    live: Arc<LivePrs>,
    changes: Option<tokio::sync::watch::Receiver<()>>,
    stopped: tokio_util::sync::CancellationToken,
) {
    let Some(mut changes) = changes else {
        return;
    };
    loop {
        tokio::select! {
            _ = stopped.cancelled() => return,
            changed = changes.changed() => {
                if changed.is_err() {
                    return;
                }
                live.catalog_changed();
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub(super) async fn join_index_repos(
    live: Arc<LivePrs>,
    catalog: Option<super::workspace_catalog::CatalogWriter>,
    stopped: tokio_util::sync::CancellationToken,
) {
    let Some(catalog) = catalog else { return };
    let mut index = live.find_publication().subscribe_repo_inputs();
    let mut claims = catalog.work_inputs().claims.subscribe();
    let mut index_version = 0;
    let mut claim_version = 0;
    loop {
        if stopped.is_cancelled() {
            return;
        }
        let input = index.borrow_and_update().clone();
        let claim = *claims.borrow_and_update();
        if let Some(input) =
            input.filter(|input| input.version != index_version || claim != claim_version)
        {
            let all = input.version != index_version;
            index_version = input.version;
            claim_version = claim;
            let source = live.clone();
            match tokio::task::spawn_blocking(move || source.tasks_for_repo_join()).await {
                Ok(Ok(tasks)) if !stopped.is_cancelled() => {
                    match catalog.join_index_repos(input.entries, tasks, all).await {
                        Ok(processed) => claim_version = processed,
                        Err(error) => {
                            eprintln!("[workspace catalog] join repos from chats: {error:?}")
                        }
                    }
                }
                Ok(Ok(_)) => return,
                Ok(Err(error)) => {
                    eprintln!("[workspace catalog] read tasks for repo discovery: {error}")
                }
                Err(error) => eprintln!("[workspace catalog] load repo discovery inputs: {error}"),
            }
        }
        tokio::select! {
            _ = stopped.cancelled() => return,
            changed = index.changed() => if changed.is_err() { return; },
            changed = claims.changed() => if changed.is_err() { return; },
        }
    }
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
        tokio::select! {
            _ = stopped.cancelled() => break,
            _ = live.worker_notified() => {},
            _ = tokio::time::sleep(Duration::from_secs(5)) => {},
        }
    }
}
async fn watch(
    live: Arc<LivePrs>,
    local: Weak<LocalHost>,
    legacy: tokio::sync::watch::Sender<Option<Arc<String>>>,
    stopped: tokio_util::sync::CancellationToken,
    settings_root: &Path,
    stream: Arc<super::pr_stream::PrStream>,
) {
    let mut delivery = None;
    let mut stream_revision = None;
    let mut legacy_revision = None;
    let mut next_legacy = tokio::time::Instant::now();
    let mut recipient_revisions = local.upgrade().map(|local| local.pr_recipient_revisions());
    let mut recipient_revision = None;
    let mut recipients = HashMap::new();
    let mut told_at = None;
    let mut delivery_input = None;
    let mut has_news = false;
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
            let next = recipient_revisions
                .as_mut()
                .map(|revisions| *revisions.borrow_and_update());
            if next != recipient_revision {
                recipient_revision = next;
                recipients = pr_recipients(&local);
            }
            if delivery.is_none() {
                match AutoTell::load(&live.root) {
                    Ok(loaded) => delivery = Some(loaded),
                    Err(error) => live.publish_error(error),
                }
            }
            let input = (live.revision(), recipient_revision);
            if delivery_input != Some(input) {
                has_news = AutoTell::has_new_delivery(&live, &recipients);
                delivery_input = Some(input);
            }
            if let Some(delivery) = &mut delivery {
                if has_news || delivery.has_pending() {
                    let result = match super::task_executor::read_settings(settings_root) {
                        Ok(settings) => {
                            let enabled = settings.pr_watch.auto_tell;
                            let revision = (input, enabled);
                            if told_at != Some(revision) || (enabled && delivery.has_pending()) {
                                let result = delivery
                                    .tick(
                                        &live,
                                        &AgentDeliverySink(Arc::downgrade(&local)),
                                        &recipients,
                                        enabled,
                                    )
                                    .await;
                                if result.is_ok() {
                                    told_at = Some(revision);
                                }
                                result
                            } else {
                                Ok(())
                            }
                        }
                        Err(error) => Err(error),
                    };
                    if let Err(error) = result {
                        live.publish_error(error);
                    }
                }
            }
        }
        let revision = live.revision();
        let legacy_due = legacy.receiver_count() != 0 && legacy_revision != Some(revision);
        let publish_stream = stream_revision != Some(revision);
        let publish_legacy = legacy_due && tokio::time::Instant::now() >= next_legacy;
        if publish_stream || publish_legacy {
            let source = live.clone();
            let stream = stream.clone();
            let legacy = legacy.clone();
            let published = tokio::task::spawn_blocking(move || {
                source.read(|snapshot| {
                    if publish_stream {
                        stream.publish(snapshot)?;
                    }
                    if publish_legacy {
                        let json = serde_json::to_string(snapshot)?;
                        legacy.send_if_modified(|previous| {
                            if previous.as_deref() == Some(&json) {
                                return false;
                            }
                            *previous = Some(Arc::new(json));
                            true
                        });
                    }
                    Ok::<_, serde_json::Error>(())
                })
            })
            .await;
            match published {
                Ok(Ok(())) => {
                    if publish_stream {
                        stream_revision = Some(revision);
                    }
                    if publish_legacy {
                        legacy_revision = Some(revision);
                        next_legacy = tokio::time::Instant::now() + Duration::from_secs(1);
                    }
                }
                Ok(Err(error)) => live.publish_error(format!("Encode PR snapshot: {error}")),
                Err(error) => live.publish_error(format!("Publish PR snapshot: {error}")),
            }
        }
        tokio::select! {
            _ = stopped.cancelled() => break,
            _ = live.notified() => {},
            changed = async { recipient_revisions.as_mut().expect("recipient watch").changed().await },
                if recipient_revisions.is_some() => {
                if changed.is_err() { recipient_revisions = None; }
            },
            _ = tokio::time::sleep_until(next_legacy), if legacy_due && !publish_legacy => {},
            _ = tokio::time::sleep(live.delay()) => {},
        }
    }
}

fn pr_recipients(local: &LocalHost) -> HashMap<String, String> {
    let mut recipients = HashMap::new();
    for chat in local.agent_chats() {
        if chat.activity == super::claude_chats::ChatActivity::Idle {
            if let Some(conversation) = chat.claude_session_id {
                recipients.entry(conversation).or_insert(chat.session_uid);
            }
        }
    }
    recipients
}

#[cfg(test)]
#[path = "pr_watch_tests.rs"]
pub(crate) mod tests;
