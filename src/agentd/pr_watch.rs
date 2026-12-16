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
    let _catalog_watch = tokio::spawn(catalog_changes(live.clone(), catalog, stopped.clone()));
    tokio::join!(
        watch(
            live.clone(),
            local,
            legacy,
            stopped.clone(),
            &settings_root,
            stream,
        ),
        workers(live.clone(), stopped)
    );
    tokio::task::spawn_blocking(move || live.finish())
        .await
        .map_err(|e| format!("Finish PR owner: {e}"))?
}
#[cfg(target_os = "macos")]
async fn catalog_changes(
    live: Arc<LivePrs>,
    catalog: Option<super::workspace_catalog::CatalogWriter>,
    stopped: tokio_util::sync::CancellationToken,
) {
    use tokio::sync::broadcast::error::RecvError;

    let Some(catalog) = catalog else {
        return;
    };
    let mut changes = catalog.subscribe();
    let mut prior = catalog.snapshot().ok();
    loop {
        let event = tokio::select! {
            _ = stopped.cancelled() => break,
            event = changes.recv() => event,
        };
        let next = catalog.snapshot().ok();
        let affects_work = match event {
            Err(RecvError::Closed) => break,
            Err(RecvError::Lagged(_)) => true,
            Ok(delta) => catalog_change_affects_work(prior.as_deref(), next.as_deref(), &delta),
        };
        prior = next;
        if affects_work {
            live.catalog_changed();
        }
    }
}

#[cfg(target_os = "macos")]
fn catalog_change_affects_work(
    prior: Option<&super::workspace_catalog::Snapshot>,
    next: Option<&super::workspace_catalog::Snapshot>,
    delta: &super::workspace_catalog::Delta,
) -> bool {
    let Some((prior, next)) = prior.zip(next) else {
        return true;
    };
    if prior.catalog_id == next.catalog_id && prior.revision == next.revision {
        return false;
    }
    if prior.catalog_id != delta.catalog_id
        || prior.revision != delta.from_revision
        || next.catalog_id != delta.catalog_id
        || next.revision != delta.revision
    {
        return true;
    }
    delta.order.is_some()
        || !delta.removed.is_empty()
        || delta.rows.iter().any(|change| {
            let before = prior.workspace_row(&change.workspace_uid);
            before.is_none_or(|before| {
                [
                    "name", "dir", "repos", "home", "active", "parked", "done_at", "chats", "tabs",
                ]
                .into_iter()
                .any(|field| before.get(field) != change.row.get(field))
            })
        })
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
    legacy: tokio::sync::watch::Sender<Option<Arc<String>>>,
    stopped: tokio_util::sync::CancellationToken,
    settings_root: &Path,
    stream: Arc<super::pr_stream::PrStream>,
) {
    let mut delivery = None;
    let mut stream_revision = None;
    let mut legacy_revision = None;
    let mut next_legacy = tokio::time::Instant::now();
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
                super::task_executor::read_settings(settings_root).map(|s| s.pr_watch.auto_tell);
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
            _ = tokio::time::sleep_until(next_legacy), if legacy_due && !publish_legacy => {},
            _ = tokio::time::sleep(live.delay()) => {},
        }
    }
}

#[cfg(test)]
#[path = "pr_watch_tests.rs"]
pub(crate) mod tests;

#[cfg(all(test, target_os = "macos"))]
mod catalog_tests {
    use super::*;
    use crate::agentd::workspace_catalog::{Activation, CatalogError, Delta, Snapshot};
    use gitterm_core::remote::catalog::ChangedRow;
    use serde_json::json;

    fn snapshot(revision: u64) -> Snapshot {
        let document =
            json!({"workspaces": [{"workspace_uid": "w", "name": "Work", "active": true}]});
        let mut snapshot = Snapshot {
            catalog_id: "host".into(),
            revision,
            activation: Activation {
                source: "/source".into(),
                source_identity: None,
                backup: None,
                source_file: None,
                replaces: None,
            },
            document: document.as_object().unwrap().clone(),
            row_positions: Arc::default(),
            phone_rows: Err(CatalogError::Inactive),
            task_workspaces: Err(CatalogError::Inactive),
        };
        snapshot.index_workspace_rows();
        snapshot
    }

    #[test]
    fn catalog_work_refresh_uses_attribution_changes_and_skips_selection_changes() {
        let prior = snapshot(1);
        let next = snapshot(2);
        let delta = |row| Delta {
            catalog_id: "host".into(),
            from_revision: 1,
            revision: 2,
            rows: vec![ChangedRow {
                workspace_uid: "w".into(),
                row,
            }],
            order: None,
            removed: vec![],
            active_workspace: Some(0),
            phone_allow_auto_mode: None,
            repo: None,
            owner: None,
        };
        assert!(!catalog_change_affects_work(
            Some(&prior),
            Some(&next),
            &delta(json!({"workspace_uid": "w", "name": "Work", "active": true, "active_tab": 1})),
        ));
        assert!(catalog_change_affects_work(
            Some(&prior),
            Some(&next),
            &delta(json!({"workspace_uid": "w", "name": "Work", "active": false})),
        ));
    }
}
