//! A Work stream lives as long as the sidebar that shows it.

use std::{collections::BTreeMap, time::Duration};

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
    Snapshot(pb::WorkNotesStatus, BTreeMap<String, CachedIssue>),
    Notes(pb::WorkNotesStatus),
    Issue(String, CachedIssue),
    Applied(Vec<String>),
    Unavailable,
}

pub(crate) struct Watch {
    interest: watch::Sender<Vec<String>>,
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
    ) -> (Self, mpsc::Receiver<Update>) {
        let (interest, shown) = watch::channel(keys);
        let (updates, receive) = mpsc::channel(32);
        let task = runtime.spawn(run(session, shown, updates)).abort_handle();
        (Self { interest, task }, receive)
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
    updates: mpsc::Sender<Update>,
) {
    let mut backoff = RETRY;
    loop {
        let first = shown.borrow_and_update().clone();
        let enrolled = match session.watch_work(first.clone()).await {
            Ok(stream) => {
                backoff = RETRY;
                serve(&session, &mut shown, &updates, stream, first).await;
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
                        Update::Snapshot(snapshot.notes.unwrap_or_default(), issues)
                    }
                    Some(Event::Notes(notes)) => Update::Notes(notes),
                    Some(Event::Issue(issue)) => {
                        let Some((key, issue)) = decode_issue(issue) else { continue; };
                        Update::Issue(key, issue)
                    }
                    None => continue,
                };
                if updates.send(update).await.is_err() { return; }
            }
            () = sleep_until(deadline), if !stream_id.is_empty() => {
                deadline = None;
                let keys = shown.borrow_and_update().clone();
                if keys != applied {
                    if session.set_work_interest(&stream_id, keys.clone()).await.is_err() {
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
