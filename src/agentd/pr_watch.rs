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
    let index = live.find_publication().subscribe_repo_inputs();
    let tasks = live.subscribe_repo_task_inputs();
    drive_repo_joins(catalog, index, tasks, stopped, move |work| {
        let tasks = live
            .tasks_for_repo_join()
            .map_err(|error| format!("read tasks for repo discovery: {error}"))?;
        work.discover(&tasks)
    })
    .await;
}

#[cfg(target_os = "macos")]
use super::workspace_catalog::{repo_join, CatalogError, CatalogWriter, Snapshot};
#[cfg(target_os = "macos")]
use gitterm_core::{find::publication::RepoInput, tasks::TaskStore};
#[cfg(target_os = "macos")]
use tokio::{
    sync::{oneshot, watch},
    time::Instant,
};
#[cfg(target_os = "macos")]
use tokio_util::sync::CancellationToken;

#[cfg(target_os = "macos")]
pub(super) struct RepoWork {
    snapshot: Arc<Snapshot>,
    requests: repo_join::Requests,
    index: RepoInput,
    all: bool,
    recover: bool,
}

#[cfg(target_os = "macos")]
impl RepoWork {
    pub(super) fn discover(self, tasks: &TaskStore) -> Result<repo_join::Discovery, String> {
        repo_join::Discovery::run(
            &self.snapshot,
            self.requests,
            self.all,
            &self.index.entries,
            tasks,
            self.recover,
        )
        .map_err(|error| format!("discover workspace repos: {error:?}"))
    }
}

#[cfg(target_os = "macos")]
pub(super) async fn drive_repo_joins(
    catalog: CatalogWriter,
    mut index: watch::Receiver<Option<RepoInput>>,
    mut tasks: watch::Receiver<u64>,
    stopped: CancellationToken,
    discover: impl Fn(RepoWork) -> Result<repo_join::Discovery, String> + Clone + Send + 'static,
) {
    const FIRST_RETRY: Duration = Duration::from_secs(5);
    const MAX_RETRY: Duration = Duration::from_secs(300);
    let mut requests = catalog.work_inputs().subscribe();
    let mut processed = None;
    let mut recovery = false;
    let mut retry = None;
    let mut delay = FIRST_RETRY;
    let mut last_error = None;
    loop {
        if stopped.is_cancelled() {
            return;
        }
        let input = index.borrow_and_update().clone();
        let task_version = *tasks.borrow_and_update();
        let pending = requests.borrow_and_update().clone();
        if let Some(input) = input {
            let key = (input.version, task_version, pending.version);
            if processed != Some(key) {
                let all = processed.is_none_or(|(index, tasks, _)| {
                    (index, tasks) != (input.version, task_version)
                });
                let result = match catalog.snapshot() {
                    Ok(snapshot) => {
                        let work = RepoWork {
                            snapshot,
                            requests: pending,
                            index: input,
                            all,
                            recover: recovery,
                        };
                        let Some(found) =
                            probe_repos(&catalog, &stopped, work, discover.clone()).await
                        else {
                            return;
                        };
                        match found {
                            Ok(found) => tokio::select! {
                                biased;
                                _ = stopped.cancelled() => return,
                                applied = catalog.apply_repo_join(found) => {
                                    recovery = matches!(applied, Err(CatalogError::Uncertain(_))) || (recovery && applied.is_err());
                                    applied.map_err(|error| format!("apply workspace repo discovery: {error:?}"))
                                }
                            },
                            Err(error) => Err(error),
                        }
                    }
                    Err(CatalogError::Inactive) => Ok(true),
                    Err(error) => Err(format!("read workspace catalog: {error:?}")),
                };
                match result {
                    Ok(true) => {
                        processed = Some(key);
                        delay = FIRST_RETRY;
                        retry = None;
                        last_error = None;
                    }
                    Ok(false) => continue,
                    Err(error) => {
                        if last_error.as_ref() != Some(&error) {
                            eprintln!("[workspace catalog] {error}");
                            last_error = Some(error);
                        }
                        retry = Some(Instant::now() + delay);
                        delay = (delay * 2).min(MAX_RETRY);
                    }
                }
            }
        }
        tokio::select! {
            biased;
            _ = stopped.cancelled() => return,
            changed = index.changed() => if changed.is_err() { return; },
            changed = tasks.changed() => if changed.is_err() { return; },
            changed = requests.changed() => if changed.is_err() { return; },
            _ = async { tokio::time::sleep_until(retry.expect("retry armed")).await }, if retry.is_some() => {},
        }
    }
}

#[cfg(target_os = "macos")]
async fn probe_repos(
    catalog: &CatalogWriter,
    stopped: &CancellationToken,
    work: RepoWork,
    discover: impl FnOnce(RepoWork) -> Result<repo_join::Discovery, String> + Send + 'static,
) -> Option<Result<repo_join::Discovery, String>> {
    let guard = tokio::select! {
        biased;
        _ = stopped.cancelled() => return None,
        guard = catalog.work_inputs().discovery.clone().lock_owned() => guard,
    };
    let (send, mut receive) = oneshot::channel();
    // A filesystem probe can hang indefinitely. Keep it out of Tokio's
    // blocking pool so even runtime shutdown can leave it behind.
    if let Err(error) = std::thread::Builder::new()
        .name("workspace-repo-discovery".into())
        .spawn(move || {
            let found = discover(work);
            drop(guard);
            let _ = send.send(found);
        })
    {
        return Some(Err(format!("start repo discovery worker: {error}")));
    }
    let receive_error = |_| Err("repo discovery worker stopped before replying".into());
    tokio::select! {
        biased;
        _ = stopped.cancelled() => return None,
        result = &mut receive => return Some(result.unwrap_or_else(receive_error)),
        _ = tokio::time::sleep(Duration::from_secs(5)) => {
            eprintln!("[workspace catalog] repo discovery is waiting on a blocking probe");
        }
    }
    tokio::select! {
        biased;
        _ = stopped.cancelled() => None,
        result = receive => Some(result.unwrap_or_else(receive_error)),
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
