//! A Work stream lives as long as the sidebar that shows it.

use std::{collections::BTreeMap, path::PathBuf, time::Duration};

pub(crate) type DocumentList = gitterm_core::work::documents::ScanResult;
pub(crate) type RunningCounts = BTreeMap<PathBuf, usize>;

use gitterm_core::{
    issues::CachedIssue,
    remote::{
        protocol::v6::{self as pb, work_event::Event},
        stage4_client::{Stage4Session, WorkStream},
    },
};
use tokio::{
    sync::{mpsc, watch},
    time::Instant,
};

const SETTLE: Duration = Duration::from_millis(250);
const RETRY: Duration = Duration::from_secs(1);

pub(crate) enum Update {
    Snapshot(pb::WorkNotesStatus, BTreeMap<String, CachedIssue>, bool),
    Documents(Option<DocumentList>, Option<RunningCounts>, Option<String>),
    Notes(pb::WorkNotesStatus),
    Issue(String, CachedIssue),
    Applied(Vec<String>),
    Unavailable,
}

pub(crate) struct Watch {
    interest: watch::Sender<Vec<String>>,
    refresh: mpsc::Sender<()>,
    task: tokio::task::AbortHandle,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Watch {
    pub(crate) fn start(
        runtime: &tokio::runtime::Handle,
        session: Stage4Session,
        keys: Vec<String>,
        workspace_uid: Option<String>,
    ) -> (Self, mpsc::Receiver<Update>) {
        let (interest, shown) = watch::channel(keys);
        let (updates, receive) = mpsc::channel(32);
        let (refresh, refreshes) = mpsc::channel(1);
        let task = runtime
            .spawn(run(session, shown, workspace_uid, refreshes, updates))
            .abort_handle();
        (
            Self {
                interest,
                refresh,
                task,
            },
            receive,
        )
    }

    pub(crate) fn refresh_documents(&self) {
        let _ = self.refresh.try_send(());
    }

    pub(crate) fn set_interest(&self, keys: Vec<String>) {
        self.interest.send_if_modified(|old| {
            if *old == keys {
                return false;
            }
            *old = keys;
            true
        });
    }
}

async fn run(
    session: Stage4Session,
    mut shown: watch::Receiver<Vec<String>>,
    workspace_uid: Option<String>,
    mut refresh: mpsc::Receiver<()>,
    updates: mpsc::Sender<Update>,
) {
    let mut backoff = RETRY;
    loop {
        let first = shown.borrow_and_update().clone();
        let enrolled = match session
            .watch_work(first.clone(), workspace_uid.clone())
            .await
        {
            Ok(stream) => {
                backoff = RETRY;
                serve(&session, &mut shown, &mut refresh, &updates, stream, first).await;
                true
            }
            Err(error) => !error.is_revoked(),
        };
        if updates.send(Update::Unavailable).await.is_err() || !enrolled {
            return;
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

async fn serve(
    session: &Stage4Session,
    shown: &mut watch::Receiver<Vec<String>>,
    refresh: &mut mpsc::Receiver<()>,
    updates: &mpsc::Sender<Update>,
    mut stream: WorkStream,
    mut applied: Vec<String>,
) {
    let mut stream_id = String::new();
    let mut deadline = None;
    let mut cursor = 0;
    loop {
        tokio::select! {
            biased;
            changed = shown.changed() => {
                if changed.is_err() { return; }
                deadline = Some(Instant::now() + SETTLE);
            }
            event = stream.message() => {
                let Ok(Some(event)) = event else { return };
                if event.cursor != cursor + 1 {
                    return;
                }
                cursor = event.cursor;
                let update = match event.event {
                    Some(Event::Snapshot(snapshot) | Event::Reset(snapshot)) => {
                        stream_id = snapshot.stream_id;
                        let issues = snapshot.issues.into_iter().filter_map(decode_issue).collect();
                        Update::Snapshot(snapshot.notes.unwrap_or_default(), issues, snapshot.documents_follow)
                    }
                    Some(Event::Notes(notes)) => Update::Notes(notes),
                    Some(Event::Documents(row)) => {
                        let notice = row.notice;
                        let running = row.running.map(|counts| counts.by_repo.into_iter()
                            .map(|(path, count)| (path.into(), usize::try_from(count).unwrap_or(usize::MAX)))
                            .collect());
                        let result = tokio::task::spawn_blocking(move || {
                            if row.json.is_empty() {
                                Ok(None)
                            } else {
                                serde_json::from_slice::<DocumentList>(&row.json).map(Some)
                            }
                        }).await;
                        match result {
                            Ok(Ok(data)) => Update::Documents(data, running, notice),
                            Ok(Err(error)) => Update::Documents(None, running, Some(format!("Decode Work documents: {error}"))),
                            Err(error) => Update::Documents(None, running, Some(format!("Read Work documents: {error}"))),
                        }
                    }
                    Some(Event::Issue(issue)) => {
                        let Some((key, issue)) = decode_issue(issue) else { continue; };
                        Update::Issue(key, issue)
                    }
                    None => continue,
                };
                if updates.send(update).await.is_err() { return; }
            }
            request = refresh.recv(), if !stream_id.is_empty() => {
                if request.is_none() { return; }
                let keys = shown.borrow_and_update().clone();
                if session.set_work_interest(&stream_id, keys.clone(), true).await.is_err() {
                    return;
                }
                applied = keys;
                if updates.send(Update::Applied(applied.clone())).await.is_err() { return; }
            }
            () = sleep_until(deadline), if !stream_id.is_empty() => {
                deadline = None;
                let keys = shown.borrow_and_update().clone();
                if keys != applied {
                    if session.set_work_interest(&stream_id, keys.clone(), false).await.is_err() {
                        return;
                    }
                    applied = keys;
                    if updates.send(Update::Applied(applied.clone())).await.is_err() { return; }
                }
            }
        }
    }
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

fn decode_issue(issue: pb::WorkIssue) -> Option<(String, CachedIssue)> {
    match serde_json::from_str(&issue.json) {
        Ok(row) => Some((issue.key, row)),
        Err(error) => {
            eprintln!("[work] invalid issue row {}: {error}", issue.key);
            None
        }
    }
}
