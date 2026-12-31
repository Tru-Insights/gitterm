#[cfg(target_os = "macos")]
use std::path::{Path, PathBuf};
use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, RwLock},
    time::Duration,
};

use chrono::{DateTime, Utc};
use gitterm_core::{
    chat::types::HarnessEvent,
    tasks::{
        progress::{terminal_line, ChatProgress},
        ExecutorTarget, TaskLifecycle, TaskProgress, TaskRecord, TaskStore,
    },
};
use tokio::{
    sync::{broadcast, Notify},
    time::Instant,
};

use crate::agentd::protocol::v6::{TaskProgressRow, TaskProgressUpdate};
#[cfg(target_os = "macos")]
use crate::agentd::workspace_catalog::{CatalogWriter, Delta, Snapshot};

const INTERVAL: Duration = Duration::from_secs(5);
const BUFFERED_BATCHES: usize = 16;

pub(in crate::agentd) struct Inbox {
    state: RwLock<State>,
    ready: Notify,
    #[cfg(target_os = "macos")]
    runtime: std::sync::OnceLock<tokio::runtime::Handle>,
    updates: broadcast::Sender<Arc<TaskProgressUpdate>>,
    #[cfg(target_os = "macos")]
    feeds: std::sync::OnceLock<std::sync::Weak<crate::agentd::repo_feed::checkout::Feeds>>,
}

impl Inbox {
    #[cfg(test)]
    pub(in crate::agentd) fn new() -> Self {
        let inbox = Self::default();
        #[cfg(target_os = "macos")]
        inbox.install_runtime();
        inbox
    }

    #[cfg(target_os = "macos")]
    pub(super) fn install_runtime(&self) {
        self.runtime.get_or_init(tokio::runtime::Handle::current);
    }
}

impl Default for Inbox {
    fn default() -> Self {
        Self {
            state: RwLock::default(),
            #[cfg(target_os = "macos")]
            runtime: Default::default(),
            ready: Notify::new(),
            updates: broadcast::channel(BUFFERED_BATCHES).0,
            #[cfg(target_os = "macos")]
            feeds: std::sync::OnceLock::new(),
        }
    }
}

#[derive(Default)]
struct State {
    sessions: HashMap<String, Session>,
    chats: HashMap<String, Chat>,
    admitted: HashMap<String, Admission>,
    admitted_by_session: HashMap<String, Vec<String>>,
    #[cfg(target_os = "macos")]
    admitted_by_workspace: HashMap<String, BTreeSet<String>>,
    #[cfg(target_os = "macos")]
    checkouts: HashMap<PathBuf, Vec<usize>>,
    tasks: HashMap<usize, Task>,
    dirty: Vec<usize>,
    published: HashMap<String, TaskProgressRow>,
    removed: BTreeSet<String>,
    deadline: Option<Instant>,
}

struct Admission {
    session: String,
    #[cfg(target_os = "macos")]
    tab: String,
    #[cfg(target_os = "macos")]
    workspace: Option<String>,
}

struct Session {
    slot: usize,
    chat_id: Option<String>,
}

struct Chat {
    session: String,
    slot: usize,
    capture: ChatProgress,
}

struct Task {
    id: String,
    attempt: String,
    sessions: Vec<String>,
    #[cfg(target_os = "macos")]
    checkout: Option<PathBuf>,
    #[cfg(target_os = "macos")]
    saved_checkout: Option<PathBuf>,
    progress: TaskProgress,
    activity_minute: Option<i64>,
    counts: Option<(u32, u32)>,
    queued: Option<usize>,
}

impl Task {
    fn new(record: &TaskRecord, attempt: String, sessions: Vec<String>) -> Self {
        let mut progress = record.progress.clone().unwrap_or_default();
        let activity_minute = progress
            .last_activity_at
            .take()
            .and_then(|stamp| DateTime::parse_from_rfc3339(&stamp).ok())
            .map(|stamp| stamp.timestamp().div_euclid(60));
        Self {
            id: record.task_id.clone(),
            attempt,
            sessions,
            #[cfg(target_os = "macos")]
            checkout: None,
            #[cfg(target_os = "macos")]
            saved_checkout: None,
            activity_minute,
            progress,
            counts: None,
            queued: None,
        }
    }

    fn activity(&mut self, now: DateTime<Utc>) -> bool {
        let minute = now.timestamp().div_euclid(60);
        if self.activity_minute.is_some_and(|old| old >= minute) {
            return false;
        }
        self.activity_minute = Some(minute);
        self.progress.last_activity_at = Some(
            DateTime::from_timestamp(minute * 60, 0)
                .expect("rounded UTC minute")
                .to_rfc3339(),
        );
        true
    }

    #[cfg(target_os = "macos")]
    fn observe_counts(&mut self, status: Option<[usize; 3]>) -> bool {
        let next = status.map(gitterm_core::tasks::progress::counts);
        if self.counts == next {
            return false;
        }
        self.counts = next;
        true
    }

    fn queue(&mut self, index: usize, dirty: &mut Vec<usize>) {
        if self.queued.is_none() {
            self.queued = Some(dirty.len());
            dirty.push(index);
        }
    }

    fn row(&self) -> TaskProgressRow {
        TaskProgressRow {
            task_id: self.id.clone(),
            phase: self.progress.phase.clone(),
            line: self.progress.last_update_line.clone(),
            last_activity_at: self.progress.last_activity_at.clone(),
            changed: self.counts.map(|counts| counts.0),
            staged: self.counts.map(|counts| counts.1),
        }
    }
}

impl State {
    fn remove_session(&mut self, session: &str, slot: usize) {
        if self
            .sessions
            .get(session)
            .is_some_and(|entry| entry.slot == slot)
        {
            if let Some(chat_id) = self
                .sessions
                .remove(session)
                .and_then(|entry| entry.chat_id)
            {
                self.chats.remove(&chat_id);
            }
        }
    }

    fn register_session(&mut self, session: &str, slot: usize) {
        if let Some(entry) = self.sessions.get(session) {
            if entry.slot == slot {
                return;
            }
            self.remove_session(session, entry.slot);
        }
        self.sessions.insert(
            session.to_owned(),
            Session {
                slot,
                chat_id: None,
            },
        );
        self.bind_admitted(session);
    }

    fn bind_admitted(&mut self, session: &str) {
        let Some(entry) = self.sessions.get_mut(session) else {
            return;
        };
        let chat_id = self
            .admitted_by_session
            .get(session)
            .and_then(|ids| ids.last());
        if entry.chat_id.as_ref() == chat_id {
            return;
        }
        if let Some(previous) = entry.chat_id.take() {
            self.chats.remove(&previous);
        }
        if let Some(chat_id) = chat_id {
            entry.chat_id = Some(chat_id.clone());
            self.chats.insert(
                chat_id.clone(),
                Chat {
                    session: session.to_owned(),
                    slot: entry.slot,
                    capture: ChatProgress::default(),
                },
            );
        }
    }

    fn remove_admitted_session(&mut self, chat_id: &str, session: &str) {
        if let Some(ids) = self.admitted_by_session.get_mut(session) {
            ids.retain(|id| id != chat_id);
            if ids.is_empty() {
                self.admitted_by_session.remove(session);
            }
        }
        self.bind_admitted(session);
    }

    fn insert_admitted_session(&mut self, chat_id: &str, session: &str) {
        self.admitted_by_session
            .entry(session.to_owned())
            .or_default()
            .push(chat_id.to_owned());
        self.bind_admitted(session);
    }

    fn forget_admission(&mut self, chat_id: &str) {
        let Some(admission) = self.admitted.remove(chat_id) else {
            return;
        };
        #[cfg(target_os = "macos")]
        if let Some(workspace) = admission.workspace {
            if let Some(ids) = self.admitted_by_workspace.get_mut(&workspace) {
                ids.remove(chat_id);
                if ids.is_empty() {
                    self.admitted_by_workspace.remove(&workspace);
                }
            }
        }
        self.remove_admitted_session(chat_id, &admission.session);
    }

    #[cfg(target_os = "macos")]
    fn rebind_workspaces<'a>(
        &mut self,
        snapshot: Option<&'a Snapshot>,
        changed: &BTreeSet<&'a str>,
    ) {
        let mut bindings = HashMap::new();
        for &workspace in changed {
            for (tab, session) in snapshot
                .into_iter()
                .flat_map(|s| s.progress_tab_sessions(workspace))
            {
                bindings
                    .entry(tab)
                    .and_modify(|value| *value = None)
                    .or_insert(Some((workspace, session.unwrap_or(tab))));
            }
        }
        let mut ids: BTreeSet<_> = changed
            .iter()
            .flat_map(|workspace| self.admitted_by_workspace.get(*workspace))
            .flatten()
            .cloned()
            .collect();
        // A move split over two publications temporarily binds the chat by
        // its tab UID. The destination then finds it without scanning all admissions.
        let mut source_tabs = HashMap::new();
        for tab in bindings.keys() {
            ids.extend(
                self.admitted_by_session
                    .get(*tab)
                    .into_iter()
                    .flatten()
                    .filter(|id| {
                        let admission = &self.admitted[*id];
                        admission.tab == *tab
                            && admission.workspace.as_deref().is_some_and(|workspace| {
                                !source_tabs
                                    .entry(workspace)
                                    .or_insert_with(|| {
                                        snapshot
                                            .into_iter()
                                            .flat_map(|s| s.progress_tab_sessions(workspace))
                                            .map(|(tab, _)| tab)
                                            .collect::<BTreeSet<_>>()
                                    })
                                    .contains(*tab)
                            })
                    })
                    .cloned(),
            );
        }
        for id in ids {
            let admission = self.admitted.get_mut(&id).expect("admitted chat");
            let (workspace, session) = bindings
                .get(admission.tab.as_str())
                .copied()
                .flatten()
                .map_or(
                    (admission.workspace.as_deref(), admission.tab.as_str()),
                    |(workspace, session)| (Some(workspace), session),
                );
            let old_workspace = (workspace != admission.workspace.as_deref())
                .then(|| (admission.workspace.clone(), workspace.map(str::to_owned)));
            let old_session = (session != admission.session).then(|| {
                let session = session.to_owned();
                (
                    std::mem::replace(&mut admission.session, session.clone()),
                    session,
                )
            });
            if let Some((previous, next)) = old_workspace {
                admission.workspace.clone_from(&next);
                if let Some(previous) = previous {
                    if let Some(ids) = self.admitted_by_workspace.get_mut(&previous) {
                        ids.remove(&id);
                        if ids.is_empty() {
                            self.admitted_by_workspace.remove(&previous);
                        }
                    }
                }
                if let Some(next) = next {
                    self.admitted_by_workspace
                        .entry(next)
                        .or_default()
                        .insert(id.clone());
                }
            }
            if let Some((previous, next)) = old_session {
                self.remove_admitted_session(&id, &previous);
                self.insert_admitted_session(&id, &next);
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn unregister_checkout(&mut self, index: usize, path: Option<&Path>) {
        if let Some(path) = path {
            let slots = self.checkouts.get_mut(path).expect("registered checkout");
            slots.retain(|slot| *slot != index);
            if slots.is_empty() {
                self.checkouts.remove(path);
            }
        }
    }

    fn drop_row(&mut self, task: Task) {
        if let Some(position) = task.queued {
            self.dirty.swap_remove(position);
            if let Some(moved) = self.dirty.get(position) {
                self.tasks.get_mut(moved).expect("queued task").queued = Some(position);
            }
        }
        if self.published.remove(&task.id).is_some() {
            self.removed.insert(task.id);
        }
    }

    fn snapshot(&self) -> TaskProgressUpdate {
        TaskProgressUpdate {
            replace: true,
            rows: self.published.values().cloned().collect(),
            ..Default::default()
        }
    }
}

impl Inbox {
    pub(super) fn reset_tasks(&self) {
        let mut state = self.state.write().unwrap();
        let previous = std::mem::take(&mut *state);
        state.admitted = previous.admitted;
        state.admitted_by_session = previous.admitted_by_session;
        #[cfg(target_os = "macos")]
        {
            state.admitted_by_workspace = previous.admitted_by_workspace;
        }
    }

    pub(super) fn task_commits(
        self: &Arc<Self>,
        store: &TaskStore,
        changed: impl IntoIterator<Item = usize>,
    ) {
        #[cfg(target_os = "macos")]
        let mut resolve = Vec::new();
        let mut state = self.state.write().unwrap();
        for index in changed {
            let old = state.tasks.remove(&index);
            #[cfg(target_os = "macos")]
            if let Some(old) = &old {
                state.unregister_checkout(index, old.checkout.as_deref());
            }
            let Some(record) = store.tasks().get(index) else {
                if let Some(old) = old {
                    for session in &old.sessions {
                        state.remove_session(session, index);
                    }
                    state.drop_row(old);
                }
                continue;
            };
            let attempt = record.active_attempt_id.as_ref().filter(|_| {
                record.executor == ExecutorTarget::Local
                    && matches!(
                        record.lifecycle,
                        TaskLifecycle::Running | TaskLifecycle::WaitingForInput
                    )
            });
            let Some(attempt) = attempt else {
                if let Some(old) = old {
                    for session in &old.sessions {
                        state.remove_session(session, index);
                    }
                    state.drop_row(old);
                }
                continue;
            };
            let sessions: Vec<_> = record
                .sessions
                .iter()
                .filter(|session| {
                    session
                        .worker
                        .as_ref()
                        .is_none_or(|worker| worker.exit.is_none())
                })
                .map(|session| session.task_session_id.clone())
                .collect();
            #[allow(unused_mut)]
            let mut task = match old {
                Some(mut old)
                    if old.id == record.task_id
                        && old.attempt == *attempt
                        && (old.sessions.is_empty() || !sessions.is_empty()) =>
                {
                    if old.sessions != sessions {
                        let retained: std::collections::HashSet<_> = sessions.iter().collect();
                        for session in &old.sessions {
                            if !retained.contains(session) {
                                state.remove_session(session, index);
                            }
                        }
                    }
                    old.sessions = sessions;
                    old
                }
                old => {
                    if let Some(old) = old {
                        for session in &old.sessions {
                            state.remove_session(session, index);
                        }
                        state.drop_row(old);
                    }
                    Task::new(record, attempt.clone(), sessions)
                }
            };
            for session in &task.sessions {
                state.register_session(session, index);
            }
            #[cfg(target_os = "macos")]
            {
                use gitterm_core::tasks::TaskWorktreeState;
                let path = (record.worktree.state == TaskWorktreeState::Ready)
                    .then_some(record.worktree.path.as_ref())
                    .flatten();
                if task.saved_checkout.as_ref() != path {
                    task.saved_checkout = path.cloned();
                    task.checkout = path.cloned();
                    if let Some(path) = &task.checkout {
                        resolve.push((index, path.clone()));
                    }
                }
                if let Some(path) = &task.checkout {
                    state.checkouts.entry(path.clone()).or_default().push(index);
                }
                if task.observe_counts(
                    task.checkout
                        .as_deref()
                        .and_then(|path| self.existing_counts(path)),
                ) {
                    task.queue(index, &mut state.dirty);
                }
            }
            state.tasks.insert(index, task);
        }
        let reserve = state.tasks.len().saturating_sub(state.dirty.len());
        state.dirty.reserve(reserve);
        self.arm(&mut state);
        drop(state);
        #[cfg(target_os = "macos")]
        if !resolve.is_empty() {
            let inbox = Arc::downgrade(self);
            // A saved worktree may use a symlink spelling. Resolve it once when
            // registered so it can match the canonical checkout of a Repo feed.
            self.runtime
                .get()
                .expect("task host runtime")
                .spawn_blocking(move || {
                    for (slot, saved) in resolve {
                        if let Ok(root) = saved.canonicalize() {
                            if root != saved {
                                let Some(inbox) = inbox.upgrade() else { break };
                                inbox.resolved_checkout(slot, &saved, root);
                            }
                        }
                    }
                });
        }
    }

    #[cfg(target_os = "macos")]
    fn existing_counts(&self, path: &Path) -> Option<[usize; 3]> {
        self.feeds.get()?.upgrade()?.progress_counts(path)
    }

    #[cfg(target_os = "macos")]
    fn resolved_checkout(&self, slot: usize, saved: &Path, root: PathBuf) {
        let mut state = self.state.write().unwrap();
        if !state
            .tasks
            .get(&slot)
            .is_some_and(|task| task.checkout.as_deref() == Some(saved))
        {
            return;
        }
        state.unregister_checkout(slot, Some(saved));
        state.checkouts.entry(root.clone()).or_default().push(slot);
        let counts = self.existing_counts(&root);
        let State { tasks, dirty, .. } = &mut *state;
        let task = tasks.get_mut(&slot).expect("registered checkout");
        task.checkout = Some(root);
        if task.observe_counts(counts) {
            task.queue(slot, dirty);
            self.arm(&mut state);
        }
    }

    pub(in crate::agentd) fn admit_chat(
        &self,
        chat_id: &str,
        tab: &str,
        #[cfg(target_os = "macos")] workspace: Option<&str>,
        #[cfg(target_os = "macos")] catalog: Option<&CatalogWriter>,
    ) {
        let mut state = self.state.write().unwrap();
        #[cfg(target_os = "macos")]
        let snapshot = catalog.and_then(|catalog| catalog.snapshot().ok());
        #[cfg(target_os = "macos")]
        let session = workspace
            .zip(snapshot.as_deref())
            .and_then(|(workspace, snapshot)| {
                snapshot
                    .task_tab_sessions(workspace)
                    .find_map(|(uid, session)| (uid == tab).then_some(session))
            })
            .unwrap_or(tab);
        #[cfg(not(target_os = "macos"))]
        let session = tab;
        if let Some(old) = state.admitted.get(chat_id) {
            if old.session == session {
                #[cfg(not(target_os = "macos"))]
                return;
                #[cfg(target_os = "macos")]
                if old.workspace.as_deref() == workspace && old.tab == tab {
                    return;
                }
            }
            state.forget_admission(chat_id);
        }
        #[cfg(target_os = "macos")]
        if let Some(workspace) = workspace {
            state
                .admitted_by_workspace
                .entry(workspace.to_owned())
                .or_default()
                .insert(chat_id.to_owned());
        }
        let admission = Admission {
            session: session.to_owned(),
            #[cfg(target_os = "macos")]
            tab: tab.to_owned(),
            #[cfg(target_os = "macos")]
            workspace: workspace.map(str::to_owned),
        };
        state.admitted.insert(chat_id.to_owned(), admission);
        state.insert_admitted_session(chat_id, session);
    }

    #[cfg(target_os = "macos")]
    pub(in crate::agentd) fn catalog_changed(
        &self,
        snapshot: impl FnOnce() -> Option<Arc<Snapshot>>,
        delta: Option<&Delta>,
    ) {
        if delta.is_some_and(|delta| delta.rows.is_empty() && delta.removed.is_empty()) {
            return;
        }
        let mut state = self.state.write().unwrap();
        if state.admitted_by_workspace.is_empty() {
            return;
        }
        let snapshot = snapshot();
        let workspaces: BTreeSet<_> = if let Some(delta) = delta {
            delta
                .rows
                .iter()
                .map(|row| row.workspace_uid.as_str())
                .chain(delta.removed.iter().map(String::as_str))
                .collect()
        } else if let Some(snapshot) = &snapshot {
            snapshot.row_positions.keys().map(String::as_str).collect()
        } else {
            let previous = state
                .admitted_by_workspace
                .keys()
                .cloned()
                .collect::<Vec<_>>();
            return state.rebind_workspaces(None, &previous.iter().map(String::as_str).collect());
        };
        state.rebind_workspaces(snapshot.as_deref(), &workspaces);
    }

    pub(super) fn chat(&self, chat_id: &str, event: &HarnessEvent) {
        // Most chat events have no task. They only need a shared lookup in memory.
        if !self.state.read().unwrap().chats.contains_key(chat_id) {
            return;
        }
        let mut state = self.state.write().unwrap();
        let State {
            chats,
            tasks,
            dirty,
            ..
        } = &mut *state;
        let Some(chat) = chats.get_mut(chat_id) else {
            return;
        };
        let task = tasks.get_mut(&chat.slot).expect("registered task chat");
        let activity = task.activity(Utc::now());
        if chat.capture.observe(&mut task.progress, event) || activity {
            task.queue(chat.slot, dirty);
            self.arm(&mut state);
        }
    }

    pub(in crate::agentd) fn output(&self, session: &str) {
        self.record(session, |task| task.activity(Utc::now()));
    }

    pub(in crate::agentd) fn title(&self, session: &str, title: &str) {
        if let Some(line) = terminal_line(title) {
            self.record(session, |task| {
                if task.progress.last_update_line.as_ref() == Some(&line) {
                    return false;
                }
                task.progress.last_update_line = Some(line);
                true
            });
        }
    }

    pub(in crate::agentd) fn discard_chat(&self, chat_id: &str) {
        let mut state = self.state.write().unwrap();
        let binding = state
            .chats
            .get(chat_id)
            .map(|chat| (chat.session.clone(), chat.slot));
        state.forget_admission(chat_id);
        let Some((session, slot)) = binding else {
            return;
        };
        if state.admitted_by_session.contains_key(&session) {
            return;
        }
        state.remove_session(&session, slot);
        let task = state.tasks.get_mut(&slot).expect("registered task");
        task.sessions.retain(|id| id != &session);
        if task.sessions.is_empty() {
            let task = state.tasks.remove(&slot).expect("registered task");
            #[cfg(target_os = "macos")]
            state.unregister_checkout(slot, task.checkout.as_deref());
            state.drop_row(task);
        }
        self.arm(&mut state);
    }

    pub(in crate::agentd) fn forget_chat(&self, chat_id: &str) {
        self.state.write().unwrap().forget_admission(chat_id);
    }

    #[cfg(test)]
    pub(in crate::agentd) fn test_chat_is_admitted(&self, chat_id: &str) -> bool {
        self.state.read().unwrap().admitted.contains_key(chat_id)
    }

    fn record(&self, session: &str, update: impl FnOnce(&mut Task) -> bool) {
        let mut state = self.state.write().unwrap();
        let Some(Session { slot, .. }) = state.sessions.get(session) else {
            return;
        };
        let slot = *slot;
        let State { tasks, dirty, .. } = &mut *state;
        let task = tasks.get_mut(&slot).expect("registered task");
        if update(task) {
            task.queue(slot, dirty);
            self.arm(&mut state);
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn install_feeds(
        self: &Arc<Self>,
        feeds: &Arc<crate::agentd::repo_feed::checkout::Feeds>,
    ) {
        let _ = self.feeds.set(Arc::downgrade(feeds));
        feeds.install_progress(self);
        let mut state = self.state.write().unwrap();
        let State { tasks, dirty, .. } = &mut *state;
        for (index, task) in tasks {
            let counts = task
                .checkout
                .as_deref()
                .and_then(|path| feeds.progress_counts(path));
            if task.observe_counts(counts) {
                task.queue(*index, dirty);
            }
        }
        self.arm(&mut state);
    }

    #[cfg(target_os = "macos")]
    pub(in crate::agentd) fn repo_status_changed(&self, path: &Path) {
        let mut state = self.state.write().unwrap();
        let State {
            checkouts,
            tasks,
            dirty,
            ..
        } = &mut *state;
        if let Some(slots) = checkouts.get(path) {
            let counts = self.existing_counts(path);
            for slot in slots {
                let task = tasks.get_mut(slot).expect("registered checkout");
                if task.observe_counts(counts) {
                    task.queue(*slot, dirty);
                }
            }
            self.arm(&mut state);
        }
    }

    fn arm(&self, state: &mut State) {
        if state.dirty.is_empty() && state.removed.is_empty() {
            if state.deadline.take().is_some() {
                self.ready.notify_one();
            }
        } else if state.deadline.is_none() {
            state.deadline = Some(Instant::now() + INTERVAL);
            self.ready.notify_one();
        }
    }

    pub(super) async fn wait(&self) {
        loop {
            let deadline = self.state.read().unwrap().deadline;
            if let Some(deadline) = deadline {
                tokio::select! {
                    _ = self.ready.notified() => {}
                    _ = tokio::time::sleep_until(deadline) => return,
                }
            } else {
                self.ready.notified().await;
            }
        }
    }

    pub(super) fn flush(&self) {
        let mut state = self.state.write().unwrap();
        if state
            .deadline
            .is_none_or(|deadline| deadline > Instant::now())
        {
            return;
        }
        let State {
            tasks,
            dirty,
            published,
            removed,
            deadline,
            ..
        } = &mut *state;
        *deadline = None;
        let mut update = TaskProgressUpdate::default();
        for index in dirty.drain(..) {
            let task = tasks.get_mut(&index).expect("queued task");
            task.queued = None;
            let row = task.row();
            if published.get(&row.task_id) != Some(&row) {
                removed.remove(&row.task_id);
                published.insert(row.task_id.clone(), row.clone());
                update.rows.push(row);
            }
        }
        update.removed_task_ids.extend(std::mem::take(removed));
        if !update.rows.is_empty() || !update.removed_task_ids.is_empty() {
            let _ = self.updates.send(Arc::new(update));
        }
    }

    pub(super) fn subscribe(
        &self,
    ) -> (
        TaskProgressUpdate,
        broadcast::Receiver<Arc<TaskProgressUpdate>>,
    ) {
        let state = self.state.read().unwrap();
        (state.snapshot(), self.updates.subscribe())
    }
}

#[cfg(test)]
pub(in crate::agentd) mod tests {
    use super::*;
    use gitterm_core::tasks::{
        GitBase, NewTaskRecord, ObjectiveDeliveryState, RepositoryIdentity, StoppingBoundary,
        TaskRecord, TaskSessionRecord, WorkspaceIdentity, WorkspaceLocationIdentity,
    };

    const STAMP: &str = "2026-01-01T00:00:00Z";

    pub(in crate::agentd) fn fixture(store: &mut TaskStore, id: &str, session: &str) {
        let mut task = TaskRecord::new_draft(
            NewTaskRecord {
                task_id: id.into(),
                title: "Fixture task".into(),
                objective: "Observe progress".into(),
                workspace: WorkspaceIdentity {
                    name: "Fixture".into(),
                    location: WorkspaceLocationIdentity::Local {
                        directory: "/fixture".into(),
                    },
                },
                repository: RepositoryIdentity {
                    common_dir: "/fixture/.git".into(),
                    remote_url: None,
                },
                issue: None,
                base: GitBase {
                    reference: "fixture-base".into(),
                    commit: "abcdef".into(),
                },
                branch: format!("task/{id}"),
                executor: ExecutorTarget::Local,
                harness: None,
                stopping_boundary: StoppingBoundary::ImplementUntilTestsPass,
            },
            STAMP,
        );
        task.lifecycle = TaskLifecycle::Ready;
        store.insert(task).unwrap();
        store
            .record_lifecycle_signal(id, TaskLifecycle::Running, None, STAMP)
            .unwrap();
        store
            .upsert_session(
                id,
                TaskSessionRecord {
                    task_session_id: session.into(),
                    label: "Fixture session".into(),
                    harness: None,
                    conversation: None,
                    objective_delivery: ObjectiveDeliveryState::Unknown,
                    launch_identity: None,
                    worker: None,
                    extra: Default::default(),
                    created_at: STAMP.into(),
                    updated_at: STAMP.into(),
                },
                STAMP,
            )
            .unwrap();
    }

    #[cfg(target_os = "macos")]
    pub(in crate::agentd) fn register_repo_fixture(
        inbox: &Arc<Inbox>,
        store: &mut TaskStore,
        checkout: PathBuf,
    ) {
        fixture(store, "fixture", "fixture-session");
        let mut task = store.get("fixture").unwrap().clone();
        task.worktree.path = Some(checkout);
        task.worktree.state = gitterm_core::tasks::TaskWorktreeState::Ready;
        store.replace(task).unwrap();
        inbox.task_commits(store, [0]);
    }

    #[cfg(target_os = "macos")]
    pub(in crate::agentd) fn install_repo_feed(
        inbox: &Arc<Inbox>,
        feeds: &Arc<crate::agentd::repo_feed::checkout::Feeds>,
    ) {
        inbox.install_feeds(feeds);
    }

    #[cfg(target_os = "macos")]
    pub(in crate::agentd) async fn repo_progress_row(inbox: &Inbox) -> TaskProgressRow {
        let (_, mut updates) = inbox.subscribe();
        tokio::time::timeout(Duration::from_secs(10), inbox.wait())
            .await
            .unwrap();
        inbox.flush();
        updates.try_recv().unwrap().rows[0].clone()
    }

    #[tokio::test(start_paused = true)]
    async fn task_progress_waits_only_for_dirty_tasks_and_drops_finished_tasks() {
        let root = tempfile::tempdir().unwrap();
        let mut store = TaskStore::load(root.path().join("tasks.json")).unwrap();
        fixture(&mut store, "fixture-a", "session-a");
        fixture(&mut store, "fixture-b", "session-b");
        let inbox = Arc::new(Inbox::new());
        inbox.task_commits(&store, [0, 1]);
        let (initial, mut updates) = inbox.subscribe();
        assert!(initial.replace && initial.rows.is_empty());
        assert_eq!(inbox.state.read().unwrap().deadline, None);
        let revision = store.revision();
        let bytes = std::fs::read(store.path()).unwrap();
        inbox.admit_chat(
            "chat-b",
            "session-b",
            #[cfg(target_os = "macos")]
            None,
            #[cfg(target_os = "macos")]
            None,
        );
        inbox.chat(
            "chat-b",
            &HarnessEvent::TextDelta(" Fixture reply \n".into()),
        );
        for _ in 0..100 {
            inbox.output("session-a");
            inbox.chat("chat-b", &HarnessEvent::TextDelta("ignored".into()));
        }
        tokio::time::advance(Duration::from_secs(4)).await;
        inbox.flush();
        assert!(updates.try_recv().is_err());
        inbox.wait().await;
        inbox.flush();
        let batch = updates.try_recv().unwrap();
        assert_eq!(batch.rows.len(), 2);
        let row = batch
            .rows
            .iter()
            .find(|row| row.task_id == "fixture-b")
            .unwrap();
        assert_eq!(row.line.as_deref(), Some("Fixture reply"));
        assert_eq!(row.phase.as_deref(), Some("Responding"));
        assert!(row
            .last_activity_at
            .as_ref()
            .unwrap()
            .ends_with(":00+00:00"));
        assert_eq!(store.revision(), revision);
        assert_eq!(std::fs::read(store.path()).unwrap(), bytes);
        assert_eq!(inbox.state.read().unwrap().deadline, None);
        assert_eq!(inbox.subscribe().0.rows.len(), 2);
        inbox.title("session-b", "Fixture reply");
        assert_eq!(inbox.state.read().unwrap().deadline, None);

        inbox.title("session-a", "Unpublished worker update");
        inbox.title("session-b", "Unpublished chat update");
        store
            .record_lifecycle_signal("fixture-a", TaskLifecycle::Completed, None, STAMP)
            .unwrap();
        inbox.task_commits(&store, [0]);
        inbox.discard_chat("chat-b");
        inbox.output("session-b");
        assert!(inbox.subscribe().0.rows.is_empty());
        inbox.wait().await;
        inbox.flush();
        let batch = updates.try_recv().unwrap();
        assert!(batch.rows.is_empty());
        let mut removed = batch.removed_task_ids.clone();
        removed.sort();
        assert_eq!(removed, ["fixture-a", "fixture-b"]);
        assert_eq!(inbox.state.read().unwrap().deadline, None);
    }

    #[tokio::test(start_paused = true)]
    async fn task_progress_lag_recovers_with_a_replacement_and_no_old_rows() {
        let root = tempfile::tempdir().unwrap();
        let mut store = TaskStore::load(root.path().join("tasks.json")).unwrap();
        fixture(&mut store, "fixture-a", "session-a");
        let inbox = Arc::new(Inbox::new());
        inbox.task_commits(&store, [0]);
        let (_, mut slow) = inbox.subscribe();
        for batch in 0..=BUFFERED_BATCHES {
            inbox.title("session-a", &format!("Fixture update {batch}"));
            inbox.wait().await;
            inbox.flush();
        }
        assert!(matches!(
            slow.try_recv(),
            Err(broadcast::error::TryRecvError::Lagged(_))
        ));
        inbox.admit_chat(
            "chat-a",
            "session-a",
            #[cfg(target_os = "macos")]
            None,
            #[cfg(target_os = "macos")]
            None,
        );
        inbox.discard_chat("chat-a");
        let (reset, mut next) = inbox.subscribe();
        assert!(reset.replace && reset.rows.is_empty());
        inbox.wait().await;
        inbox.flush();
        assert_eq!(next.try_recv().unwrap().removed_task_ids, ["fixture-a"]);
    }

    #[test]
    fn task_progress_activity_rounds_down_and_never_moves_backwards() {
        let root = tempfile::tempdir().unwrap();
        let mut store = TaskStore::load(root.path().join("tasks.json")).unwrap();
        fixture(&mut store, "fixture-a", "session-a");
        let record = store.get("fixture-a").unwrap();
        let mut task = Task::new(record, "attempt".into(), vec!["session-a".into()]);
        assert!(task.activity("2026-01-01T00:01:59Z".parse().unwrap()));
        assert!(!task.activity("2026-01-01T00:01:01Z".parse().unwrap()));
        assert!(!task.activity("2025-12-31T23:59:59Z".parse().unwrap()));
        assert_eq!(
            task.row().last_activity_at.as_deref(),
            Some("2026-01-01T00:01:00+00:00")
        );
    }

    #[test]
    fn task_progress_wire_size_at_ten_running_tasks() {
        use crate::agentd::protocol::v6::WatchTasksEvent;
        use prost::Message;
        let update = TaskProgressUpdate {
            rows: (0..10)
                .map(|index| TaskProgressRow {
                    task_id: format!("00000000-0000-4000-8000-{index:012}"),
                    phase: Some("Running Bash".into()),
                    line: Some("Checked the fixture and am running the focused task tests.".into()),
                    last_activity_at: Some("2026-01-01T00:01:00+00:00".into()),
                    changed: Some(12),
                    staged: Some(3),
                })
                .collect(),
            ..Default::default()
        };
        let event = WatchTasksEvent {
            task_progress: Some(update),
            ..Default::default()
        };
        assert_eq!(event.encoded_len(), 1463);
        assert_eq!(
            WatchTasksEvent::decode(event.encode_to_vec().as_slice()).unwrap(),
            event
        );
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn worker_pty_task_progress_uses_title_and_output_but_ignores_resize() {
        use crate::agentd::{sessions::SessionManager, worker_terminals::WorkerLaunch};
        use std::sync::Arc;

        let root = tempfile::tempdir().unwrap();
        let mut store = TaskStore::load(root.path().join("tasks.json")).unwrap();
        fixture(&mut store, "fixture-a", "session-a");
        let inbox = Arc::new(Inbox::new());
        inbox.task_commits(&store, [0]);
        let (_, mut updates) = inbox.subscribe();
        let sessions = SessionManager::default();
        let (exit_tx, mut exits) = tokio::sync::mpsc::unbounded_channel();
        let worker = sessions
            .start_inner(
                String::new(),
                root.path().to_str().unwrap().into(),
                "worker".into(),
                vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "printf '\\033]2;✳ Fixture work\\007'; read line".into(),
                ],
                vec![],
                80,
                24,
                Some(WorkerLaunch {
                    expected_checkout: root.path().canonicalize().unwrap(),
                    session_id: "session-a".into(),
                    exit_tx,
                    receipt_dir: None,
                    progress: Some(inbox.clone()),
                }),
            )
            .unwrap();
        let mut attached = sessions.attach(&worker.session_id, 0, 0).unwrap();
        while !attached.replay.contains(&7) {
            let crate::agentd::sessions::SessionOutput::Data(bytes) =
                attached.output_rx.recv().await.unwrap()
            else {
                panic!("worker exited before emitting its title");
            };
            attached.replay.extend_from_slice(&bytes);
        }
        inbox.wait().await;
        inbox.flush();
        let batch = updates.try_recv().unwrap();
        assert_eq!(batch.rows[0].line.as_deref(), Some("Fixture work"));
        assert!(batch.rows[0]
            .last_activity_at
            .as_ref()
            .unwrap()
            .ends_with(":00+00:00"));

        // Backdate the observation so any accidental resize activity queues a row.
        inbox
            .state
            .write()
            .unwrap()
            .tasks
            .get_mut(&0)
            .unwrap()
            .activity_minute = Some(Utc::now().timestamp().div_euclid(60) - 1);
        sessions.resize(&worker.session_id, 59, 19).unwrap();
        assert_eq!(inbox.state.read().unwrap().deadline, None);
        sessions.write_input(&worker.session_id, b"end\n").unwrap();
        exits.recv().await.unwrap();
    }
}
