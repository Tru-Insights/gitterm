//! Iced's task attention acknowledgement and chat-index session links.
use super::*;
use gitterm_core::{
    chats::{ChatBackend, ChatIndexEntry},
    tasks::{
        HarnessConversationBackend, HarnessConversationRef, HarnessKind, HarnessSelection,
        ObjectiveDeliveryState, TaskSessionRecord,
    },
};
use std::collections::HashMap;

enum SaveError {
    Retry(String),
    Refused(String),
}
impl From<gitterm_core::tasks::TaskStoreError> for SaveError {
    fn from(error: gitterm_core::tasks::TaskStoreError) -> Self {
        if matches!(
            error.operation(),
            "atomically write" | "create parent directory for"
        ) {
            Self::Retry(error.to_string())
        } else {
            Self::Refused(error.to_string())
        }
    }
}

type Saved = Result<(TaskStore, Result<bool, String>), String>;
pub(super) struct PendingSave {
    result: std::sync::mpsc::Receiver<Saved>,
    operation: &'static str,
    show_notice: bool,
    turn: Option<StoreTurn>,
    persist_on_shutdown: Option<StorePersistence>,
    resume: Option<tokio::sync::oneshot::Sender<TaskStore>>,
}

type StorePersistence =
    Box<dyn FnOnce(&mut TaskHost, &mut DrainFacts) -> Result<(), String> + Send>;

#[derive(Default)]
pub(super) struct DrainFacts {
    pub(super) terminals: HashMap<String, super::launch::DrainTerminal>,
    pub(super) chats: Vec<OpenChat>,
    pub(super) callers: HashMap<String, (gitterm_core::delegation_state::Caller, PathBuf)>,
}

impl DrainFacts {
    pub(super) fn task_session_outcome(
        &self,
        store: &TaskStore,
        task_id: &str,
        ended: Option<gitterm_core::task_host::TaskSessionOutcome>,
    ) -> Option<gitterm_core::task_host::TaskSessionOutcome> {
        let linked = self
            .terminals
            .iter()
            .filter(|(_, s)| s.present && s.task_id == task_id)
            .map(|(id, s)| gitterm_core::task_host::LinkedSession {
                live: s.live,
                is_final: store.worker_session_is_final(task_id, Some(id)),
            })
            .chain(
                self.chats
                    .iter()
                    .filter(|c| c.task_id.as_deref() == Some(task_id))
                    .map(|c| gitterm_core::task_host::LinkedSession {
                        live: None,
                        is_final: store
                            .worker_session_is_final(task_id, c.task_session_id.as_deref()),
                    }),
            )
            .collect::<Vec<_>>();
        gitterm_core::task_host::task_session_signal(&linked, ended)
    }

    pub(super) fn worker_facts(&self, uid: &str) -> TaskMutationFacts {
        let callers = self
            .callers
            .get(uid)
            .and_then(|(caller, ceiling)| {
                super::delegate::worker_caller_from_identity(caller.clone(), ceiling).ok()
            })
            .into_iter()
            .collect();
        TaskMutationFacts {
            callers,
            sessions: self
                .terminals
                .values()
                .filter(|s| s.present)
                .map(|s| session::State {
                    target: s.target.clone(),
                    control: session::TurnControl::Terminal,
                    task_live: s.live.is_some(),
                    last_tab: false,
                })
                .chain(self.chats.iter().map(OpenChat::session_state))
                .collect(),
            working_sessions: self
                .terminals
                .values()
                .filter(|s| {
                    s.present
                        && s.live == Some(gitterm_core::task_host::TaskSessionLiveState::Working)
                })
                .map(|s| s.target.session_uid.clone())
                .collect(),
            ..Default::default()
        }
    }
}

pub(super) type StoreTurn = Box<dyn FnOnce(&mut TaskHostOwner, &mut Context<TaskHostOwner>)>;

impl TaskHostOwner {
    /// Insert a UI turn in the same FIFO as background saves. Waiting happens
    /// on the runtime; only a ready snapshot and continuation reach GPUI.
    pub(crate) fn with_task_store<R: 'static>(
        &mut self,
        cx: &mut Context<Self>,
        work: impl FnOnce(&mut Self, &mut Context<Self>) -> Result<R, String> + 'static,
    ) -> Task<Result<R, String>> {
        self.with_task_store_or_drain(cx, work, None)
    }

    fn with_task_store_or_drain<R: 'static>(
        &mut self,
        cx: &mut Context<Self>,
        work: impl FnOnce(&mut Self, &mut Context<Self>) -> Result<R, String> + 'static,
        persist_on_shutdown: Option<StorePersistence>,
    ) -> Task<Result<R, String>> {
        if self.task_store_ready(cx) {
            return Task::ready(work(self, cx));
        }
        let (send, receive) = tokio::sync::oneshot::channel();
        let turn = Box::new(move |owner: &mut Self, cx: &mut Context<Self>| {
            _ = send.send(work(owner, cx));
        });
        let previous = self.task_save_tail.take().expect("pending store tail");
        let (next, tail) = tokio::sync::oneshot::channel();
        self.task_save_tail = Some(tail);
        let (publish, result) = std::sync::mpsc::channel();
        let (resume, resumed) = tokio::sync::oneshot::channel();
        self.task_saves.push_back(PendingSave {
            result,
            operation: "order task store access",
            show_notice: false,
            turn: Some(turn),
            persist_on_shutdown,
            resume: Some(resume),
        });
        let (done, finished) = tokio::sync::oneshot::channel();
        let servers = self.servers.as_mut().expect("live task runtime");
        servers.limits_jobs.retain(|job| !job.is_finished());
        servers.limits_jobs.push(servers.runtime.spawn(async move {
            match previous.await {
                Ok(store) => {
                    _ = publish.send(Ok((store, Ok(false))));
                    _ = done.send(());
                    if let Ok(store) = resumed.await {
                        _ = next.send(store);
                    }
                }
                Err(_) => {
                    _ = publish.send(Err("earlier task save stopped".into()));
                    _ = done.send(());
                }
            }
        }));
        cx.spawn(async move |owner: gpui::WeakEntity<Self>, cx| {
            _ = finished.await;
            _ = owner.update(cx, |owner, cx| owner.pump_task_store(cx));
        })
        .detach();
        cx.spawn(async move |_, _| receive.await.unwrap_or_else(|_| Err(SHUT_DOWN.into())))
    }

    /// One payload is consumed by either the normal continuation or its
    /// headless persistence, never both.
    pub(super) fn with_task_store_persistence<T: Send + 'static, R: 'static>(
        &mut self,
        cx: &mut Context<Self>,
        data: T,
        work: impl FnOnce(&mut Self, T, &mut Context<Self>) -> Result<R, String> + 'static,
        persist: impl FnOnce(T, &mut TaskStore) -> Result<(), String> + Send + 'static,
    ) -> Task<Result<R, String>> {
        self.with_task_host_persistence(cx, data, work, move |data, host, _| {
            persist(data, host.store_mut().as_mut().ok_or(STORE_UNAVAILABLE)?)
        })
    }

    pub(super) fn with_task_host_persistence<T: Send + 'static, R: 'static>(
        &mut self,
        cx: &mut Context<Self>,
        data: T,
        work: impl FnOnce(&mut Self, T, &mut Context<Self>) -> Result<R, String> + 'static,
        persist: impl FnOnce(T, &mut TaskHost, &mut DrainFacts) -> Result<(), String> + Send + 'static,
    ) -> Task<Result<R, String>> {
        let data = Arc::new(std::sync::Mutex::new(Some(data)));
        let drained = data.clone();
        self.with_task_store_or_drain(
            cx,
            move |owner, cx| work(owner, data.lock().unwrap().take().unwrap(), cx),
            Some(Box::new(move |host, facts| {
                persist(drained.lock().unwrap().take().unwrap(), host, facts)
            })),
        )
    }

    pub(super) fn task_drain_facts(&self, cx: &App) -> DrainFacts {
        let terminals = self.drain_terminal_states();
        let chats = open_chats(cx);
        let callers = terminals
            .values()
            .map(|s| s.target.session_uid.as_str())
            .chain(chats.iter().map(|c| c.session_uid.as_str()))
            .chain(
                self.terminal_callers
                    .iter()
                    .map(|c| c.target.session_uid.as_str()),
            )
            .filter_map(|uid| {
                let caller = self.delegation_identity(uid, cx).ok()?;
                let ceiling = self.ceiling_for(&caller.tab.cwd, "delegate_task").ok()?;
                Some((uid.to_owned(), (caller, ceiling)))
            })
            .collect();
        DrainFacts {
            terminals,
            chats,
            callers,
        }
    }

    pub(super) fn defer_task_store(
        &mut self,
        cx: &mut Context<Self>,
        work: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
    ) {
        self.with_task_store(cx, move |owner, cx| {
            work(owner, cx);
            Ok(())
        })
        .detach();
    }

    /// A completed background operation already owes a store write. Its UI
    /// effects may be cancelled at quit; its persistence stays in FIFO order.
    pub(super) fn defer_task_store_with_persistence(
        &mut self,
        cx: &mut Context<Self>,
        work: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
        persist: impl FnOnce(&mut TaskStore) -> Result<(), String> + Send + 'static,
    ) {
        self.with_task_store_or_drain(
            cx,
            move |owner, cx| {
                work(owner, cx);
                Ok(())
            },
            Some(Box::new(move |host, _| {
                persist(host.store_mut().as_mut().ok_or(STORE_UNAVAILABLE)?)
            })),
        )
        .detach();
    }

    pub(super) fn defer_task_host_persistence(
        &mut self,
        cx: &mut Context<Self>,
        work: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
        persist: impl FnOnce(&mut TaskHost, &mut DrainFacts) -> Result<(), String> + Send + 'static,
    ) {
        self.with_task_store_or_drain(
            cx,
            move |owner, cx| {
                work(owner, cx);
                Ok(())
            },
            Some(Box::new(persist)),
        )
        .detach();
    }

    pub(crate) fn task_store_ready(&mut self, cx: &mut Context<Self>) -> bool {
        // Ingress can run inside a Shell or panel update. Only publish save
        // receipts here: UI turns can update those entities themselves and
        // must run from the independent completion callback.
        if self.collect_task_saves() {
            cx.notify();
        }
        self.task_store_turn_running || self.task_saves.is_empty()
    }

    fn pump_task_store(&mut self, cx: &mut Context<Self>) {
        if self.is_shut_down() || self.task_store_turn_running {
            return;
        }
        while !self.task_saves.is_empty() {
            // Save-only publication can also run without a GPUI context.
            if self.collect_task_saves() {
                cx.notify();
            }
            let Some(pending) = self.task_saves.front() else {
                break;
            };
            if pending.turn.is_none() {
                break;
            }
            let saved = match pending.result.try_recv() {
                Ok(saved) => saved,
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    Err("task store ordering job stopped".into())
                }
            };
            let mut pending = self.task_saves.pop_front().unwrap();
            match saved {
                Ok((store, _)) => {
                    *self.host.store_mut() = Some(store);
                    self.task_store_turn_running = true;
                    pending.turn.take().unwrap()(self, cx);
                    self.task_store_turn_running = false;
                    if let Some(store) = self.host.store().as_ref() {
                        _ = pending.resume.take().unwrap().send(store.clone());
                    }
                }
                Err(error) => self.task_save_error(pending.operation, true, error),
            }
        }
        if self.task_saves.is_empty() {
            self.task_save_tail = None;
        }
    }

    /// Persistence is accepted when submitted, not when a foreground callback
    /// happens to run. The result resolves after the core writer has saved;
    /// dropping the UI task never cancels the runtime's job.
    pub(super) fn save_task_store<R: Send + 'static>(
        &mut self,
        operation: &'static str,
        edit: impl FnOnce(&mut TaskStore) -> Result<R, String> + Send + 'static,
        cx: &mut Context<Self>,
    ) -> Task<Result<R, String>> {
        let (send, receive) = tokio::sync::oneshot::channel();
        let (published, publication) = tokio::sync::oneshot::channel();
        let mut edit = Some(edit);
        let mut send = Some(send);
        self.enqueue_task_save(
            operation,
            true,
            move |store| {
                let result = edit.take().expect("single-shot task edit")(store);
                let saved = result.as_ref().map(|_| true).map_err(Clone::clone);
                _ = send.take().unwrap().send(result);
                saved.map_err(SaveError::Refused)
            },
            Some(published),
            cx,
        );
        cx.spawn(async move |owner: gpui::WeakEntity<Self>, cx| {
            _ = publication.await;
            let result = receive.await.unwrap_or_else(|_| Err(SHUT_DOWN.into()));
            _ = owner.update(cx, |owner, cx| {
                if owner.collect_task_saves() {
                    cx.notify();
                }
            });
            result
        })
    }

    /// Like save_live_plan_limits: enqueue in call order, wait off the UI
    /// thread, and retain the jobs through shutdown. Passing the store along
    /// the FIFO also preserves unsaved delivery receipts; reloading the file
    /// here would lose those. UI access inserts a turn in the same FIFO
    /// before reading or saving.
    fn enqueue_task_save(
        &mut self,
        operation: &'static str,
        show_notice: bool,
        mut edit: impl FnMut(&mut TaskStore) -> Result<bool, SaveError> + Send + 'static,
        published: Option<tokio::sync::oneshot::Sender<()>>,
        cx: &mut Context<Self>,
    ) {
        if !self.is_live() || self.is_shut_down() {
            return;
        }
        let Some(store) = self.host.store().as_ref() else {
            return;
        };
        let Some(lock) = self.lock.clone() else {
            return;
        };
        if store.path() != TaskStore::path_for_config_root(lock.root()) {
            self.task_save_error(
                operation,
                show_notice,
                "Live task store differs from locked root".into(),
            );
            cx.notify();
            return;
        }
        let previous = self.task_save_tail.take();
        let seed = previous.is_none().then(|| store.clone());
        let (next, tail) = tokio::sync::oneshot::channel();
        self.task_save_tail = Some(tail);
        let (send, result) = std::sync::mpsc::channel();
        self.task_saves.push_back(PendingSave {
            result,
            operation,
            show_notice,
            turn: None,
            persist_on_shutdown: None,
            resume: None,
        });
        self.wrote = true;
        let (done, finished) = tokio::sync::oneshot::channel();
        let stopping = self.task_save_stopping.clone();
        #[cfg(test)]
        let failures = self.task_save_failures.clone();
        #[cfg(test)]
        let gate = self.task_save_gate.clone();
        let servers = self.servers.as_mut().unwrap();
        servers.limits_jobs.retain(|job| !job.is_finished());
        servers.limits_jobs.push(servers.runtime.spawn(async move {
            let store = match previous {
                Some(previous) => previous
                    .await
                    .map_err(|_| "earlier task save stopped".to_string()),
                None => Ok(seed.unwrap()),
            };
            let saved = match store {
                Ok(mut store) => tokio::task::spawn_blocking(move || {
                    let _lock = lock;
                    // A failed atomic write has not changed this snapshot.
                    // Retain the edit at its FIFO position until it saves;
                    // shutdown makes one final attempt and then reports failure.
                    let result = loop {
                        #[cfg(test)]
                        let held = gate.as_ref().map(|gate| gate.lock().unwrap());
                        let result = edit(&mut store);
                        #[cfg(test)]
                        drop(held);
                        match result {
                            Err(SaveError::Retry(error)) if !stopping.load(Ordering::Relaxed) => {
                                #[cfg(test)]
                                failures.fetch_add(1, Ordering::Relaxed);
                                eprintln!("GitTerm V6 {operation}; retrying: {error}");
                                std::thread::sleep(Duration::from_millis(100));
                            }
                            result => {
                                break result.map_err(|error| match error {
                                    SaveError::Retry(error) | SaveError::Refused(error) => error,
                                });
                            }
                        }
                    };
                    (store, result)
                })
                .await
                .map_err(|error| format!("task save job failed: {error}")),
                Err(error) => Err(error),
            };
            if let Ok((store, _)) = &saved {
                _ = next.send(store.clone());
            }
            _ = send.send(saved);
            if let Some(published) = published {
                _ = published.send(());
            }
            _ = done.send(());
        }));
        cx.spawn(async move |owner: gpui::WeakEntity<Self>, cx| {
            _ = finished.await;
            _ = owner.update(cx, |owner, cx| {
                owner.pump_task_store(cx);
            });
        })
        .detach();
    }

    /// Nonblocking publication on ingress closes the save/completion-callback
    /// gap. A UI fence is reduced only by pump_task_store, with its context.
    pub(super) fn collect_task_saves(&mut self) -> bool {
        if self.task_store_turn_running {
            return false;
        }
        let mut changed = false;
        while let Some(pending) = self.task_saves.front() {
            if pending.turn.is_some() {
                break;
            }
            let saved = match pending.result.try_recv() {
                Ok(saved) => saved,
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    Err("task save stopped before acknowledgement".into())
                }
            };
            let pending = self.task_saves.pop_front().unwrap();
            let result = saved.and_then(|(store, result)| {
                *self.host.store_mut() = Some(store);
                result
            });
            match result {
                Ok(wrote) => changed |= wrote,
                Err(error) => {
                    self.task_save_error(pending.operation, pending.show_notice, error);
                    changed |= pending.show_notice;
                }
            }
        }
        if self.task_saves.is_empty() {
            self.task_save_tail = None;
        }
        changed
    }

    fn task_save_error(&mut self, operation: &str, show_notice: bool, error: String) {
        eprintln!("GitTerm V6 {operation}: {error}");
        if show_notice {
            self.notice = Some(error);
        }
    }

    pub(crate) fn acknowledge_task_attention(&mut self, id: &str, cx: &mut Context<Self>) {
        let id = id.to_owned();
        let timestamp = chrono::Utc::now().to_rfc3339();
        self.enqueue_task_save(
            "dropped a task attention acknowledgement",
            false,
            move |store| {
                if store.get(&id).is_none_or(|task| {
                    !task.attention.unread
                        && task.attention.reason
                            != Some(gitterm_core::tasks::TaskAttentionReason::CompletedUnread)
                }) {
                    return Ok(false);
                }
                store
                    .acknowledge_attention(&id, &timestamp)
                    .map_err(SaveError::from)
            },
            None,
            cx,
        );
    }

    fn sync_task_sessions_from_chat_index(
        &mut self,
        index: &[ChatIndexEntry],
        open: &HashMap<String, (String, String)>,
        cx: &mut Context<Self>,
    ) {
        let index = index.to_vec();
        let open = open.clone();
        let timestamp = chrono::Utc::now().to_rfc3339();
        self.enqueue_task_save(
            "could not link task conversation history",
            true,
            move |store| {
                link_task_sessions(store, &index, &open, &timestamp).map_err(SaveError::from)
            },
            None,
            cx,
        );
    }
}

pub(super) struct DrainSave {
    result: std::sync::mpsc::Receiver<Saved>,
    operation: &'static str,
    resume: Option<tokio::sync::oneshot::Sender<TaskStore>>,
    persist: Option<StorePersistence>,
}

pub(super) fn shutdown_task_saves(
    pending: &mut std::collections::VecDeque<PendingSave>,
) -> Vec<DrainSave> {
    pending
        .drain(..)
        .map(|pending| DrainSave {
            result: pending.result,
            operation: pending.operation,
            resume: pending.resume,
            persist: pending.persist_on_shutdown,
        })
        .collect()
}

/// Drain accepted persistence without GPUI. UI-only turns (including reads
/// whose reply was cancelled by host.shutdown) forward their unchanged store.
pub(super) fn drain_task_saves(pending: Vec<DrainSave>, mut host: TaskHost, mut facts: DrainFacts) {
    for pending in pending {
        match pending.result.recv() {
            Ok(Ok((store, result))) => {
                if let Err(error) = result {
                    eprintln!("GitTerm V6 {}: {error}", pending.operation);
                }
                *host.store_mut() = Some(store);
                if let Some(persist) = pending.persist
                    && let Err(error) = persist(&mut host, &mut facts)
                {
                    eprintln!("GitTerm V6 drain task persistence: {error}");
                }
                if let Some(resume) = pending.resume {
                    _ = resume.send(host.store().as_ref().expect("draining task store").clone());
                }
            }
            Ok(Err(error)) => eprintln!("GitTerm V6 {}: {error}", pending.operation),
            Err(_) => eprintln!("GitTerm V6 {}: task save stopped", pending.operation),
        }
    }
    // Core may retain an accepted prompt's receipt in memory after an I/O
    // failure. A no-op queued edit must not drop that obligation at quit.
    if let Some(store) = host.store_mut().as_mut()
        && let Err(error) = store.retry_delivery_acknowledgements()
    {
        eprintln!("GitTerm V6 drain delivery acknowledgements: {error}");
    }
}

fn link_task_sessions(
    store: &mut TaskStore,
    index: &[ChatIndexEntry],
    open: &HashMap<String, (String, String)>,
    timestamp: &str,
) -> Result<bool, gitterm_core::tasks::TaskStoreError> {
    let mut grouped: HashMap<&Path, Vec<&ChatIndexEntry>> = HashMap::new();
    for entry in index {
        grouped.entry(&entry.cwd).or_default().push(entry);
    }
    let mut changed = vec![];
    for mut task in store.tasks().to_vec() {
        let Some(path) = &task.worktree.path else {
            continue;
        };
        let before = task.sessions.len();
        for entry in grouped.get(path.as_path()).into_iter().flatten() {
            let (backend, preset) = match entry.backend {
                ChatBackend::Claude => (HarnessConversationBackend::Claude, "Claude"),
                ChatBackend::Codex => (HarnessConversationBackend::Codex, "Codex"),
                ChatBackend::Pi => (HarnessConversationBackend::Pi, "Pi"),
            };
            let conversation = HarnessConversationRef {
                backend,
                session_id: entry.id.clone(),
            };
            if task
                .sessions
                .iter()
                .any(|s| s.conversation.as_ref() == Some(&conversation))
            {
                continue;
            }
            let id = open
                .get(&entry.id)
                .filter(|(id, _)| id == &task.task_id)
                .map(|(_, session)| session.clone())
                .unwrap_or_else(|| format!("chat-{}-{}", entry.backend.label(), entry.id));
            task.sessions.push(TaskSessionRecord {
                task_session_id: id,
                label: if entry.title.trim().is_empty() {
                    preset.into()
                } else {
                    entry.title.clone()
                },
                harness: Some(HarnessSelection {
                    kind: HarnessKind::TerminalPreset {
                        preset_name: preset.into(),
                    },
                    model: None,
                }),
                conversation: Some(conversation),
                objective_delivery: ObjectiveDeliveryState::Unknown,
                launch_identity: None,
                created_at: timestamp.to_owned(),
                updated_at: timestamp.to_owned(),
            });
        }
        if task.sessions.len() != before {
            task.updated_at = timestamp.to_owned();
            changed.push(task);
        }
    }
    if changed.is_empty() {
        return Ok(false);
    }
    store.replace_many(changed)?;
    Ok(true)
}

/// Called when the fact-bearing local index is applied, never reads transcripts.
pub(crate) fn chat_index_loaded(index: &[ChatIndexEntry], cx: &mut App) {
    let Some(host) = cx.try_global::<GpuiTaskHost>().map(|h| h.0.clone()) else {
        return;
    };
    let open = cx
        .try_global::<crate::work_sidebar::IcedWorkSource>()
        .map(|source| {
            source
                .workspaces
                .iter()
                .flat_map(|w| &w.tabs)
                .filter_map(|tab| {
                    Some((
                        tab.chat_session_id.clone()?,
                        (tab.task_id.clone()?, tab.task_session_id.clone()?),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    host.update(cx, |host, cx| {
        host.sync_task_sessions_from_chat_index(index, &open, cx)
    });
}
