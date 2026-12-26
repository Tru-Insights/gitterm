//! Handoff K's host-wide jobs and the scoped Work streams.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, Weak},
    time::Duration,
};

use gitterm_core::issues::{
    self, CachedIssue, IssueTitlesFile, KeyResult, RoundOutcome, RoundRequest,
};
use tokio::{
    sync::{oneshot, Notify},
    task::JoinHandle,
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use tonic::Status;

use super::{
    host_settings::HostSettingsStore,
    work_notes_jobs::{self, NotesConfig},
    writer::StoreWriter,
};
use crate::agentd::protocol::v6::{self as pb, work_event::Event};

const BUFFER: usize = 256;
const KEY_CAP: usize = 512;
const DEBOUNCE: Duration = Duration::from_millis(250);
const BACKOFF: Duration = Duration::from_secs(600);

type Keys = BTreeSet<String>;

pub(super) async fn sleep_until(due: Option<Instant>) {
    match due {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

#[allow(clippy::result_large_err)]
pub(super) fn interest(keys: Vec<String>) -> Result<Keys, Status> {
    if keys.len() > KEY_CAP {
        return Err(Status::resource_exhausted(
            "Work interest is limited to 512 keys",
        ));
    }
    if keys
        .iter()
        .any(|key| key.len() > 128 || issues::key_prefix(key).is_none())
    {
        return Err(Status::invalid_argument("invalid Work issue key"));
    }
    Ok(keys.into_iter().collect())
}

struct Pending {
    keys: Keys,
    reply: oneshot::Sender<bool>,
}

struct Subscriber {
    device: String,
    keys: Keys,
    due: Instant,
    pending: Option<Pending>,
    changed: Arc<Notify>,
    events: VecDeque<Event>,
    reset: bool,
    documents_requested: bool,
    documents: Option<Weak<super::work_documents::Lease>>,
}

impl Subscriber {
    fn push(&mut self, event: Event) {
        if !self.reset {
            if self.events.len() == BUFFER {
                self.events.clear();
                self.reset = true;
            } else {
                self.events.push_back(event);
            }
        }
        self.changed.notify_one();
    }
}

#[derive(Default)]
struct IssueIndex {
    entries: BTreeMap<String, CachedIssue>,
    watchers: BTreeMap<String, BTreeSet<String>>,
    due: BTreeSet<(Instant, String)>,
    deadlines: BTreeMap<String, Instant>,
    in_flight: Keys,
    failures: BTreeMap<String, Instant>,
    expiry: BTreeSet<(Instant, String)>,
}

impl IssueIndex {
    fn forget_expired(&mut self, now: Instant) {
        while self.expiry.first().is_some_and(|(at, _)| *at <= now) {
            let (_, key) = self.expiry.pop_first().expect("expired key");
            self.failures.remove(&key);
        }
    }

    fn remove_deadline(&mut self, key: &str) {
        if let Some(at) = self.deadlines.remove(key) {
            self.due.remove(&(at, key.to_owned()));
        }
    }

    fn schedule(&mut self, key: &str, now: Instant, utc: chrono::DateTime<chrono::Utc>) {
        if self.in_flight.contains(key) || !self.watchers.contains_key(key) {
            return;
        }
        let at = if let Some(failed) = self.failures.get(key).filter(|at| **at > now) {
            *failed
        } else if issues::needs_fetch(self.entries.get(key), utc) {
            now
        } else {
            let entry = &self.entries[key];
            let age = utc.signed_duration_since(
                chrono::DateTime::parse_from_rfc3339(&entry.fetched_at)
                    .expect("fresh issue timestamp"),
            );
            let fresh = if entry.not_found {
                issues::NOT_FOUND_RETRY
            } else {
                issues::FOUND_FRESH
            };
            now + fresh.saturating_sub(age.to_std().unwrap_or_default())
        };
        self.remove_deadline(key);
        self.due.insert((at, key.to_owned()));
        self.deadlines.insert(key.to_owned(), at);
    }

    fn change(&mut self, id: &str, old: &Keys, new: &Keys, now: Instant) {
        let utc = chrono::Utc::now();
        self.forget_expired(now);
        for key in old.difference(new) {
            let watchers = self.watchers.get_mut(key).expect("subscribed issue key");
            watchers.remove(id);
            if watchers.is_empty() {
                self.watchers.remove(key);
                self.remove_deadline(key);
            }
        }
        for key in new.difference(old) {
            let watchers = self.watchers.entry(key.clone()).or_default();
            watchers.insert(id.to_owned());
            if watchers.len() == 1 {
                self.schedule(key, now, utc);
            }
        }
    }

    fn round(&mut self, now: Instant) -> Vec<String> {
        self.forget_expired(now);
        let mut keys = Vec::new();
        while keys.len() < issues::ROUND_MAX_KEYS
            && self.due.first().is_some_and(|(at, _)| *at <= now)
        {
            let (_, key) = self.due.pop_first().expect("due issue key");
            self.deadlines.remove(&key);
            self.in_flight.insert(key.clone());
            keys.push(key);
        }
        keys
    }
}

#[derive(Default)]
struct State {
    watchers: BTreeMap<String, Subscriber>,
    pending: BTreeSet<(Instant, String)>,
    issues: IssueIndex,
    notes: pb::WorkNotesStatus,
    issue_error: String,
}

impl State {
    fn snapshot(&self, id: &str) -> pb::WorkSnapshot {
        pb::WorkSnapshot {
            stream_id: id.into(),
            notes: Some(self.notes_message()),
            documents_follow: self.watchers[id].documents_requested,
            issues: self.watchers[id]
                .keys
                .iter()
                .filter_map(|key| {
                    self.issues
                        .entries
                        .get(key)
                        .map(|row| issue_message(key, row))
                })
                .collect(),
        }
    }

    fn notes_message(&self) -> pb::WorkNotesStatus {
        pb::WorkNotesStatus {
            issue_error: self.issue_error.clone(),
            ..self.notes.clone()
        }
    }

    fn publish_notes(&mut self) {
        let notes = self.notes_message();
        for watcher in self.watchers.values_mut() {
            watcher.push(Event::Notes(notes.clone()));
        }
    }

    fn apply_pending(&mut self, now: Instant) -> bool {
        let mut changed = false;
        while self.pending.first().is_some_and(|(at, _)| *at <= now) {
            let (_, id) = self.pending.pop_first().expect("due interest");
            let sub = self.watchers.get_mut(&id).expect("pending Work stream");
            let Pending { keys, reply } = sub.pending.take().expect("pending interest");
            if sub.keys != keys {
                changed = true;
                self.issues.change(&id, &sub.keys, &keys, now);
                let cached: Vec<_> = keys
                    .difference(&sub.keys)
                    .filter_map(|key| {
                        self.issues
                            .entries
                            .get(key)
                            .map(|row| issue_message(key, row))
                    })
                    .collect();
                for row in cached {
                    sub.push(Event::Issue(row));
                }
                sub.keys = keys;
            }
            sub.due = now + DEBOUNCE;
            _ = reply.send(true);
        }
        changed
    }

    fn finish_round(
        &mut self,
        file: &IssueTitlesFile,
        outcome: &RoundOutcome,
        now: Instant,
        utc: chrono::DateTime<chrono::Utc>,
    ) {
        let mut error = "";
        for (key, result) in &outcome.results {
            self.issues.in_flight.remove(key);
            if let KeyResult::Failed(message) = result {
                let until = now + BACKOFF;
                self.issues.failures.insert(key.clone(), until);
                self.issues.expiry.insert((until, key.clone()));
                if error.is_empty() {
                    error = message;
                }
            } else if let Some(row) = file.issues.get(key) {
                let old = self.issues.entries.insert(key.clone(), row.clone());
                // Refreshing a timestamp alone changes neither the title nor
                // the visible workflow state.
                let changed = !old.is_some_and(|mut old| {
                    old.fetched_at.clone_from(&row.fetched_at);
                    old == *row
                });
                if let Some(ids) = self.issues.watchers.get(key).filter(|_| changed) {
                    let event = Event::Issue(issue_message(key, row));
                    for id in ids {
                        self.watchers
                            .get_mut(id)
                            .expect("indexed Work stream")
                            .push(event.clone());
                    }
                }
            }
            self.issues.schedule(key, now, utc);
        }
        if self.issue_error != error {
            if !error.is_empty() {
                eprintln!("[issue-titles] {error}");
            }
            self.issue_error = error.into();
            self.publish_notes();
        }
    }
}

fn issue_message(key: &str, row: &CachedIssue) -> pb::WorkIssue {
    pb::WorkIssue {
        key: key.into(),
        json: serde_json::to_string(row).expect("issue title DTO"),
    }
}

pub struct WorkJobs {
    pub(super) documents: super::work_documents::Hub,
    state: Mutex<State>,
    wake: Notify,
    interest_wake: Notify,
    park: Arc<Notify>,
    root: Option<PathBuf>,
    notes_settings: Option<Arc<HostSettingsStore>>,
    pub(super) stopping: CancellationToken,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    writer: StoreWriter,
    #[cfg(test)]
    saves: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    issue_wakes: std::sync::atomic::AtomicUsize,
}

impl WorkJobs {
    pub(super) fn start(
        path: PathBuf,
        file: IssueTitlesFile,
        settings: Arc<HostSettingsStore>,
        notes: NotesConfig,
        linear: impl Fn() -> Option<PathBuf> + Send + Sync + 'static,
    ) -> std::io::Result<Arc<Self>> {
        let writer = StoreWriter::spawn("issue-titles")?;
        let mut state = State::default();
        state.issues.entries.clone_from(&file.issues);
        state.notes.root = notes
            .root
            .as_ref()
            .map_or_else(String::new, |root| root.to_string_lossy().into_owned());
        let work = Arc::new(Self {
            documents: Default::default(),
            state: Mutex::new(state),
            wake: Notify::new(),
            interest_wake: Notify::new(),
            park: Arc::new(Notify::new()),
            root: notes.root.clone(),
            notes_settings: notes.allow_writes.then(|| settings.clone()),
            stopping: CancellationToken::new(),
            tasks: Mutex::default(),
            writer,
            #[cfg(test)]
            saves: Default::default(),
            #[cfg(test)]
            issue_wakes: Default::default(),
        });
        let tasks = vec![
            tokio::spawn(work.clone().run_interests()),
            tokio::spawn(work.clone().run_issues(path, Arc::new(file), linear)),
            tokio::spawn(work_notes_jobs::run(
                work.clone(),
                notes,
                settings,
                work.park.clone(),
            )),
        ];
        *work.tasks.lock().expect("Work tasks") = tasks;
        Ok(work)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("Work state")
    }

    pub fn park(&self, dir: &Path) {
        if self
            .notes_settings
            .as_ref()
            .is_some_and(|settings| settings.snapshot().settings.work_notes.auto_commit)
            && self
                .root
                .as_ref()
                .is_some_and(|root| dir != root && dir.starts_with(root))
        {
            self.park.notify_one();
        }
    }

    pub async fn shutdown(&self) {
        self.stopping.cancel();
        let tasks = std::mem::take(&mut *self.tasks.lock().expect("Work tasks"));
        for task in tasks {
            if let Err(error) = task.await {
                eprintln!("[work] drain: {error}");
            }
        }
    }

    pub(super) fn notes_status(&self, enabled: bool, text: &str, error: &str) {
        let mut state = self.state();
        if state.notes.enabled != enabled || state.notes.text != text || state.notes.error != error
        {
            state.notes.enabled = enabled;
            state.notes.text = text.into();
            state.notes.error = error.into();
            state.publish_notes();
        }
    }

    pub(super) fn watch(self: &Arc<Self>, device: String, keys: Keys) -> WorkWatch {
        let id = uuid::Uuid::new_v4().to_string();
        let mut state = self.state();
        let now = Instant::now();
        state.issues.change(&id, &Keys::new(), &keys, now);
        let changed = Arc::new(Notify::new());
        state.watchers.insert(
            id.clone(),
            Subscriber {
                device,
                keys,
                due: now + DEBOUNCE,
                pending: None,
                changed: changed.clone(),
                events: VecDeque::new(),
                reset: false,
                documents_requested: false,
                documents: None,
            },
        );
        let first = Some(Event::Snapshot(state.snapshot(&id)));
        drop(state);
        self.wake.notify_one();
        WorkWatch {
            work: self.clone(),
            id,
            changed,
            first,
            documents: None,
            document_update: None,
            last_documents: None,
            cursor: 0,
        }
    }

    pub(super) fn refresh_documents(&self, id: &str, device: &str) {
        let lease = self
            .state()
            .watchers
            .get(id)
            .filter(|watcher| watcher.device == device)
            .and_then(|watcher| watcher.documents.as_ref())
            .and_then(Weak::upgrade);
        if let Some(lease) = lease {
            lease.refresh();
        }
    }

    #[allow(clippy::result_large_err)]
    pub(super) fn set_interest(
        &self,
        id: &str,
        device: &str,
        keys: Keys,
    ) -> Result<oneshot::Receiver<bool>, Status> {
        let mut state = self.state();
        let sub = state
            .watchers
            .get_mut(id)
            .filter(|sub| sub.device == device)
            .ok_or_else(|| Status::not_found("Work stream has closed"))?;
        let (reply, result) = oneshot::channel();
        let due = sub.due.max(Instant::now());
        if let Some(old) = sub.pending.replace(Pending { keys, reply }) {
            _ = old.reply.send(false);
        } else {
            sub.due = due;
            state.pending.insert((due, id.into()));
            self.interest_wake.notify_one();
        }
        Ok(result)
    }

    async fn run_interests(self: Arc<Self>) {
        loop {
            let next = {
                let mut state = self.state();
                if state.apply_pending(Instant::now()) {
                    self.wake.notify_one();
                }
                state.pending.first().map(|(at, _)| *at)
            };
            tokio::select! {
                biased;
                _ = self.stopping.cancelled() => return,
                _ = self.interest_wake.notified() => {},
                _ = sleep_until(next) => {},
            }
        }
    }

    async fn run_issues(
        self: Arc<Self>,
        path: PathBuf,
        mut file: Arc<IssueTitlesFile>,
        linear: impl Fn() -> Option<PathBuf> + Send + Sync + 'static,
    ) {
        let linear = Arc::new(linear);
        let mut save_at = None;
        loop {
            if self.stopping.is_cancelled() {
                if save_at.is_some() {
                    self.save_issues(&path, &file).await;
                }
                break;
            }
            let now = Instant::now();
            let (keys, next) = {
                let mut state = self.state();
                let keys = state.issues.round(now);
                let next = state
                    .issues
                    .due
                    .first()
                    .map(|(at, _)| *at)
                    .into_iter()
                    .chain(save_at)
                    .min();
                (keys, next)
            };
            let ran = !keys.is_empty();
            if ran {
                let resolve = linear.clone();
                let binary = tokio::task::spawn_blocking(move || resolve())
                    .await
                    .ok()
                    .flatten();
                let outcome = match binary {
                    Some(binary) => {
                        issues::fetch_round(RoundRequest {
                            binary,
                            keys,
                            prefixes: file.prefixes.clone(),
                        })
                        .await
                    }
                    None => RoundOutcome {
                        results: keys
                            .into_iter()
                            .map(|key| {
                                (
                                    key,
                                    KeyResult::Failed(
                                        "linear CLI was not found in the agent's PATH".into(),
                                    ),
                                )
                            })
                            .collect(),
                    },
                };
                let utc = chrono::Utc::now();
                let now = Instant::now();
                if outcome
                    .results
                    .iter()
                    .any(|(_, result)| !matches!(result, KeyResult::Failed(_)))
                {
                    Arc::get_mut(&mut file)
                        .expect("issue writer is idle")
                        .absorb(
                            &outcome,
                            &utc.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                        );
                    save_at = Some(now);
                }
                self.state().finish_round(&file, &outcome, now, utc);
            }
            if save_at.is_some_and(|at| at <= Instant::now()) {
                save_at = (!self.save_issues(&path, &file).await).then(|| Instant::now() + BACKOFF);
            }
            if ran || next.is_some_and(|at| at <= Instant::now()) {
                continue;
            }
            tokio::select! {
                _ = self.stopping.cancelled() => {},
                _ = self.wake.notified() => {},
                _ = sleep_until(next) => {},
            }
            #[cfg(test)]
            self.issue_wakes
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    async fn save_issues(&self, path: &Path, file: &Arc<IssueTitlesFile>) -> bool {
        #[cfg(test)]
        self.saves
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = path.to_owned();
        let file = file.clone();
        match self.writer.run(move || file.save(&path)).await {
            Ok(Ok(())) => true,
            Ok(Err(error)) => {
                eprintln!("[issue-titles] save issue titles: {error}");
                false
            }
            Err(error) => {
                eprintln!("[issue-titles] issue writer stopped: {error}");
                false
            }
        }
    }
}

pub(super) struct WorkWatch {
    work: Arc<WorkJobs>,
    id: String,
    changed: Arc<Notify>,
    first: Option<Event>,
    documents: Option<(
        Arc<super::work_documents::Lease>,
        super::work_documents::Updates,
    )>,
    document_update: Option<Arc<super::work_documents::View>>,
    last_documents: Option<Arc<super::work_documents::View>>,
    cursor: u64,
}

impl WorkWatch {
    pub(super) fn with_documents(
        mut self,
        result: Result<Arc<super::work_documents::Lease>, String>,
    ) -> Self {
        let mut state = self.work.state();
        let sub = state
            .watchers
            .get_mut(&self.id)
            .expect("active Work stream");
        sub.documents_requested = true;
        match result {
            Ok(lease) => {
                sub.documents = Some(Arc::downgrade(&lease));
                let mut updates = lease.updates();
                self.document_update = updates.borrow_and_update().clone();
                self.documents = Some((lease, updates));
            }
            Err(error) => {
                self.document_update = Some(Arc::new(super::work_documents::View {
                    notice: Some(error),
                    ..Default::default()
                }));
            }
        }
        self.first = Some(Event::Snapshot(state.snapshot(&self.id)));
        drop(state);
        self
    }

    pub(super) async fn next(&mut self) -> Option<pb::WorkEvent> {
        loop {
            if self.work.stopping.is_cancelled() {
                return None;
            }
            let event = self
                .first
                .take()
                .or_else(|| {
                    self.document_update.take().map(|row| {
                        let previous = self.last_documents.replace(row.clone());
                        let json = if previous
                            .as_ref()
                            .is_none_or(|old| !Arc::ptr_eq(&old.json, &row.json))
                        {
                            row.json.to_vec()
                        } else {
                            Vec::new()
                        };
                        let running = previous
                            .as_ref()
                            .is_none_or(|old| !Arc::ptr_eq(&old.running, &row.running))
                            .then(|| pb::WorkRunningCounts {
                                by_repo: row
                                    .running
                                    .iter()
                                    .map(|(path, count)| {
                                        (path.to_string_lossy().into_owned(), *count as u64)
                                    })
                                    .collect(),
                            });
                        Event::Documents(pb::WorkDocuments {
                            json,
                            running,
                            notice: row.notice.clone(),
                        })
                    })
                })
                .or_else(|| {
                    let mut state = self.work.state();
                    let sub = state
                        .watchers
                        .get_mut(&self.id)
                        .expect("active Work stream");
                    if std::mem::take(&mut sub.reset) {
                        Some(Event::Reset(state.snapshot(&self.id)))
                    } else {
                        sub.events.pop_front()
                    }
                });
            if let Some(event) = event {
                self.cursor += 1;
                return Some(pb::WorkEvent {
                    event: Some(event),
                    cursor: self.cursor,
                });
            }
            tokio::select! {
                _ = self.work.stopping.cancelled() => return None,
                _ = self.changed.notified() => {},
                changed = async { self.documents.as_mut().expect("Work document feed").1.changed().await },
                    if self.documents.is_some() => {
                        if changed.is_ok() {
                            self.document_update = self.documents.as_mut()
                                .expect("Work document feed").1.borrow_and_update().clone();
                        } else {
                            self.documents = None;
                            let mut stale = self.last_documents.as_deref().cloned().unwrap_or_default();
                            stale.notice = Some("Work document stream closed.".into());
                            self.document_update = Some(Arc::new(stale));
                        }
                    }
            }
        }
    }
}

impl Drop for WorkWatch {
    fn drop(&mut self) {
        let Ok(mut state) = self.work.state.lock() else {
            return;
        };
        if let Some(sub) = state.watchers.remove(&self.id) {
            if sub.pending.is_some() {
                state.pending.remove(&(sub.due, self.id.clone()));
                self.work.interest_wake.notify_one();
            }
            state
                .issues
                .change(&self.id, &sub.keys, &Keys::new(), Instant::now());
        }
        self.work.wake.notify_one();
    }
}

#[cfg(test)]
mod tests;
