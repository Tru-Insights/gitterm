use std::collections::HashSet;

use gitterm_core::{
    attention::{harness_event_attention_reason, terminal_title_attention_reason},
    attention_notifications::{strip_title_status_glyphs, terminal_title_shows_working},
    chat::types::HarnessEvent,
    park::WakeReason,
    tasks::{
        DelegationStatus, ExecutorTarget, TaskAttentionReason, TaskLifecycle, TaskStore,
        WorkspaceLocationIdentity,
    },
};

use super::*;

#[derive(Default)]
pub(super) struct Chat {
    pending: HashSet<String>,
    catalog_owned: bool,
    running: bool,
    reason: Option<AttentionReason>,
    blocked_in_front: bool,
    since: u64,
    workspace: String,
    title: String,
}

impl Chat {
    fn set_reason(&mut self, reason: Option<AttentionReason>, now: Time) {
        self.blocked_in_front = false;
        if self.reason != reason {
            self.reason = reason;
            self.since = reason.map_or(0, |_| now.millis);
        }
    }

    fn project(&self) -> Projection {
        Projection {
            workspace: self.workspace.clone(),
            title: self.title.clone(),
            reason: self.reason,
            notice_only: self.blocked_in_front.then_some(WORKER_BLOCKED),
            pending: self.pending.len() as u32,
            running: self.running,
            since: self.since,
            ..Default::default()
        }
    }
}

#[derive(Default)]
pub(super) struct Worker {
    task: Option<String>,
    workspace: String,
    title: String,
    terminal: Option<String>,
    title_observed: bool,
    live: bool,
    needs_input: bool,
}

impl Worker {
    pub(super) fn mapped_workspace(&self) -> Option<&str> {
        self.task.as_ref().map(|_| self.workspace.as_str())
    }

    pub(super) fn belongs_to(&self, workspace: Option<&str>, task: Option<&str>) -> bool {
        self.mapped_workspace()
            .is_some_and(|mapped| Some(mapped) == workspace)
            && self.task.as_deref() == task
    }
}

#[cfg(test)]
impl Worker {
    pub(super) fn fixture(workspace: &str) -> Self {
        Self {
            task: Some("fixture-task".into()),
            workspace: workspace.into(),
            ..Default::default()
        }
    }
}

pub(super) fn catalog_session(catalog: &Snapshot, workspace: Option<&str>, session: &str) -> bool {
    let Some(row) = workspace
        .filter(|uid| admitted(catalog, uid))
        .and_then(|uid| catalog.workspace_row(uid))
    else {
        return false;
    };
    row["tabs"].as_array().is_some_and(|tabs| {
        tabs.iter()
            .any(|tab| tab["session_uid"].as_str() == Some(session))
    })
}

pub(super) fn workspace_for_session<'a>(catalog: &'a Snapshot, session: &str) -> Option<&'a str> {
    let mut matches = catalog
        .row_positions
        .keys()
        .filter(|uid| catalog_session(catalog, Some(uid), session));
    let workspace = matches.next()?;
    matches.next().is_none().then_some(workspace.as_str())
}

fn parent_is_front(state: &State, session: &str) -> bool {
    state.viewers.values().any(|viewer| {
        viewer.connection.is_some() && viewer.front.session.as_deref() == Some(session)
    })
}

impl AttentionHub {
    pub(in crate::agentd) fn observes_chat(event: &HarnessEvent) -> bool {
        matches!(
            event,
            HarnessEvent::Ready { .. }
                | HarnessEvent::TurnStarted { .. }
                | HarnessEvent::ConversationReset { .. }
                | HarnessEvent::FreshStartDivider { .. }
                | HarnessEvent::RuntimeRequest { .. }
                | HarnessEvent::RuntimeRequestResolved { .. }
                | HarnessEvent::TurnCompleted { .. }
                | HarnessEvent::Error(_)
                | HarnessEvent::ProcessExited { .. }
        )
    }

    pub(in crate::agentd) fn admit_acp_chat(&self, session: &str, workspace: &str, title: &str) {
        let mut state = self.state.lock().unwrap();
        if state.closed_catalog_chats.contains(session) {
            return;
        }
        let chat = state.chats.entry(session.into()).or_insert_with(|| Chat {
            workspace: workspace.into(),
            title: title.into(),
            ..Default::default()
        });
        chat.catalog_owned = true;
    }

    pub(in crate::agentd) fn chat_event(
        &self,
        workspace: &str,
        session: &str,
        title: &str,
        event: &HarnessEvent,
    ) {
        if !Self::observes_chat(event) {
            return;
        }
        let mut state = self.state.lock().unwrap();
        if state.closed_catalog_chats.contains(session) {
            return;
        }
        let now = Time::now();
        state.expire(now);
        let front = parent_is_front(&state, session);
        let between_workspaces = state.removed_catalog_chats.contains_key(session);
        let existing = state.chats.get(session);
        let update_workspace = existing.is_none()
            || existing.is_some_and(|chat| !chat.catalog_owned && chat.workspace != workspace)
                && self
                    .catalog()
                    .is_ok_and(|catalog| catalog_session(&catalog, Some(workspace), session));
        // An admitted runtime can produce its first event before its tab is
        // committed. Reconciliation only fences tabs that actually left.
        let chat = state.chats.entry(session.into()).or_default();
        if update_workspace {
            chat.workspace = workspace.into();
        }
        if !chat.catalog_owned && chat.title != title {
            chat.title = title.into();
        }
        match event {
            HarnessEvent::ConversationReset { .. } | HarnessEvent::FreshStartDivider { .. } => {
                chat.running = false;
                chat.pending.clear();
                chat.set_reason(None, now);
            }
            HarnessEvent::TurnStarted { .. } => chat.running = true,
            HarnessEvent::RuntimeRequest { request_id, .. } => {
                chat.pending.insert(request_id.clone());
            }
            HarnessEvent::RuntimeRequestResolved { request_id } => {
                chat.pending.remove(request_id);
                if chat.pending.is_empty()
                    && chat.reason == Some(AttentionReason::HumanInputRequired)
                {
                    chat.set_reason(None, now);
                }
            }
            HarnessEvent::TurnCompleted { .. } | HarnessEvent::ProcessExited { .. } => {
                chat.running = false;
                chat.pending.clear();
                if chat.reason == Some(AttentionReason::HumanInputRequired) {
                    chat.set_reason(None, now);
                }
            }
            _ => {}
        }
        if let Some(reason) = harness_event_attention_reason(event) {
            chat.set_reason(
                (reason != AttentionReason::CompletedUnread || !front).then_some(reason),
                now,
            );
        }
        if between_workspaces {
            return;
        }
        let row = chat.project();
        if self.set_row(
            &mut state,
            TargetId::Session(session.into()),
            Some(row),
            now,
        ) {
            self.observe(&mut state, now);
        }
    }

    pub(super) fn reconcile_catalog_chats(
        &self,
        old: &Snapshot,
        new: &Snapshot,
        changed: &HashSet<&str>,
        now: Time,
    ) {
        fn sessions<'a>(catalog: &'a Snapshot, uid: &str) -> impl Iterator<Item = (&'a str, bool)> {
            catalog
                .workspace_row(uid)
                .filter(|_| admitted(catalog, uid))
                .and_then(|row| row["tabs"].as_array())
                .into_iter()
                .flatten()
                .filter_map(|tab| {
                    Some((
                        tab["session_uid"].as_str()?,
                        tab["tab_kind"].as_str() == Some("agent"),
                    ))
                })
        }
        let mut removed = Vec::new();
        let mut added = HashMap::new();
        let mut renamed = Vec::new();
        for uid in changed {
            let previous: HashMap<_, _> = sessions(old, uid).collect();
            let next: HashMap<_, _> = sessions(new, uid).collect();
            removed.extend(
                previous
                    .iter()
                    .filter(|(session, _)| !next.contains_key(*session))
                    .map(|(session, chat_tab)| (*uid, *session, *chat_tab)),
            );
            let previous_title = old.workspace_row(uid).and_then(|row| row["name"].as_str());
            if let Some(title) = new
                .workspace_row(uid)
                .and_then(|row| row["name"].as_str())
                .filter(|title| Some(*title) != previous_title)
            {
                renamed.extend(next.iter().filter_map(|(&session, &chat_tab)| {
                    (chat_tab && previous.contains_key(session)).then_some((*uid, session, title))
                }));
            }
            added.extend(
                next.keys()
                    .filter(|session| !previous.contains_key(*session))
                    .map(|session| (*session, *uid)),
            );
        }
        if removed.is_empty() && added.is_empty() && renamed.is_empty() {
            return;
        }
        let mut state = self.state.lock().unwrap();
        let mut observed = false;
        for (workspace, session, chat_tab) in removed {
            if state.closed_catalog_chats.remove(session) {
                continue;
            }
            if state
                .chats
                .get(session)
                .is_some_and(|chat| chat.workspace != workspace)
            {
                continue;
            }
            let moves_now = added.contains_key(session);
            // Separate device edits can move a live terminal between
            // workspaces. An explicit stop or exit releases its state.
            if chat_tab || moves_now || state.terminals.contains_key(session) {
                state
                    .removed_catalog_chats
                    .insert(session.into(), workspace.into());
            } else {
                state.chats.remove(session);
            }
            if !moves_now {
                observed |= self.set_row(&mut state, TargetId::Session(session.into()), None, now);
            }
        }
        for (session, workspace) in added {
            if state.removed_catalog_chats.remove(session).is_none() {
                continue;
            }
            let chat = state.chats.get_mut(session).map(|chat| {
                chat.workspace = workspace.into();
                if chat.catalog_owned {
                    if let Some(title) = new
                        .workspace_row(workspace)
                        .and_then(|row| row["name"].as_str())
                    {
                        chat.title = title.into();
                    }
                }
                chat.project()
            });
            let terminal = state.terminals.get_mut(session).map(|terminal| {
                terminal.workspace = workspace.into();
                terminal.clone()
            });
            if let Some(row) = terminal.or(chat) {
                observed |= self.set_row(
                    &mut state,
                    TargetId::Session(session.into()),
                    Some(row),
                    now,
                );
            }
        }
        for (workspace, session, title) in renamed {
            if let Some(chat) = state.chats.get_mut(session).filter(|chat| {
                chat.catalog_owned && chat.workspace == workspace && chat.title != title
            }) {
                chat.title = title.into();
                let row = chat.project();
                observed |= self.set_row(
                    &mut state,
                    TargetId::Session(session.into()),
                    Some(row),
                    now,
                );
            }
        }
        if observed {
            self.observe(&mut state, now);
        }
    }

    pub(in crate::agentd) fn close_chat(&self, session: &str) {
        let mut state = self.state.lock().unwrap();
        if self
            .local_host
            .get()
            .and_then(std::sync::Weak::upgrade)
            .is_some_and(|host| host.uid_is_registered(session))
        {
            return;
        }
        let removed = state.removed_catalog_chats.remove(session).is_some();
        let tracked = state.chats.remove(session).is_some();
        // The runtime close can reach us before the catalog subscriber.
        if tracked && !removed {
            state.closed_catalog_chats.insert(session.into());
        }
        let now = Time::now();
        if tracked && self.set_row(&mut state, TargetId::Session(session.into()), None, now) {
            self.observe(&mut state, now);
        }
        self.publish_close(&mut state, session, now);
    }

    pub(super) fn visit(
        &self,
        principal: Principal,
        request: pb::AttentionVisitRequest,
        now: Time,
    ) -> Result<(), Status> {
        let mut state = self.state.lock().unwrap();
        if state.received(&principal, Mutation::Visit, &request.request_id) {
            return Ok(());
        }
        if !state
            .viewers
            .iter()
            .any(|(key, viewer)| key.principal == principal && viewer.connection.is_some())
        {
            return Err(Status::failed_precondition("Attention Watch is required"));
        }
        let catalog = self.catalog()?;
        let session = &request.session_uid;
        let target = TargetId::Session(session.clone());
        let allowed = state
            .rows
            .get(&target)
            .is_some_and(|row| admitted(&catalog, &row.workspace))
            || state
                .workers
                .get(session)
                .and_then(Worker::mapped_workspace)
                .is_some_and(|workspace| admitted(&catalog, workspace))
            || workspace_for_session(&catalog, session).is_some();
        if !allowed {
            return Err(Status::permission_denied(
                "Attention session is outside the host catalog",
            ));
        }
        if let Some(chat) = state.chats.get_mut(session) {
            let clear_reason = matches!(
                chat.reason,
                Some(
                    AttentionReason::CompletedUnread
                        | AttentionReason::DelegationReady(_)
                        | AttentionReason::DelegationFailed(_)
                        | AttentionReason::DelegationBlocked(_)
                )
            );
            if clear_reason {
                chat.set_reason(None, now);
            }
            if clear_reason || std::mem::take(&mut chat.blocked_in_front) {
                let row = chat.project();
                self.set_row(&mut state, target, Some(row), now);
                self.observe(&mut state, now);
            }
        }
        state.record(principal, Mutation::Visit, request.request_id);
        Ok(())
    }

    pub(in crate::agentd) fn terminal_title(
        &self,
        session: &str,
        workspace: Option<&str>,
        fallback: &str,
        title: Option<String>,
    ) {
        let mut state = self.state.lock().unwrap();
        let now = Time::now();
        let id = TargetId::Session(session.into());
        if let Some(workspace) = workspace {
            let before = state.terminals.get(session);
            let row = terminal_projection(
                before,
                before.map_or(workspace, |row| &row.workspace),
                None,
                fallback,
                title.as_deref(),
                false,
                false,
                now,
            );
            state.terminals.insert(session.into(), row.clone());
            if state.removed_catalog_chats.contains_key(session) {
                return;
            }
            if self.set_row(&mut state, id, Some(row), now) {
                self.observe(&mut state, now);
            }
        } else {
            let State { rows, workers, .. } = &mut *state;
            let worker = workers.entry(session.into()).or_default();
            worker.terminal = title;
            worker.title_observed = true;
            let row = worker_projection(rows.get(&id), worker, now);
            if self.set_row(&mut state, id, row, now) {
                self.observe(&mut state, now);
            }
        }
    }

    pub(in crate::agentd) fn terminal_closed(&self, session: &str, worker: bool) {
        let mut state = self.state.lock().unwrap();
        let now = Time::now();
        if worker {
            if let Some(worker) = state.workers.get_mut(session) {
                worker.terminal = None;
                worker.title_observed = false;
            }
        } else if state.terminals.remove(session).is_some()
            && state.removed_catalog_chats.remove(session).is_some()
        {
            state.chats.remove(session);
        }
        if self.set_row(&mut state, TargetId::Session(session.into()), None, now) {
            self.observe(&mut state, now);
        }
    }

    pub(in crate::agentd) fn task_commits(
        &self,
        store: &TaskStore,
        tasks: impl IntoIterator<Item = usize>,
        delegations: impl IntoIterator<Item = usize>,
        seed: bool,
    ) {
        let mut state = self.state.lock().unwrap();
        let Ok(catalog) = self.catalog() else {
            state.seeded_catalog = None;
            return;
        };
        let now = Time::now();
        state.expire(now);
        let reseed = seed || state.seeded_catalog.as_ref() != Some(&catalog.catalog_id);
        if reseed {
            state.seeded_catalog = Some(catalog.catalog_id.clone());
        }
        let mut changed = false;
        let tasks = (0..if reseed { store.tasks().len() } else { 0 })
            .chain(tasks.into_iter().filter(|_| !reseed));
        for index in tasks {
            let task = &store.tasks()[index];
            let target = TargetId::Task(task.task_id.clone());
            let workspace = if task.lifecycle != TaskLifecycle::Archived
                && task.executor == ExecutorTarget::Local
            {
                task_workspace(&catalog, &task.workspace)
            } else {
                None
            };
            match workspace {
                Some(uid) => {
                    state
                        .task_workspaces
                        .insert(task.task_id.clone(), uid.into());
                }
                None => {
                    state.task_workspaces.remove(&task.task_id);
                }
            }
            let title = task.issue.as_ref().map_or_else(
                || task.title.clone(),
                |issue| format!("{} {}", issue.key, task.title),
            );
            let row = workspace
                .filter(|_| task.attention.reason == Some(TaskAttentionReason::RequiresInput))
                .map(|workspace| Projection {
                    workspace: workspace.into(),
                    title: title.clone(),
                    reason: Some(AttentionReason::HumanInputRequired),
                    ..Default::default()
                });
            changed |= self.set_row(&mut state, target, row, now);
            for session in &task.sessions {
                let id = TargetId::Session(session.task_session_id.clone());
                let State { rows, workers, .. } = &mut *state;
                let worker = workers.entry(session.task_session_id.clone()).or_default();
                worker.workspace = workspace.unwrap_or_default().into();
                worker.task = workspace.map(|_| task.task_id.clone());
                worker.title.clone_from(&title);
                let row = worker_projection(rows.get(&id), worker, now);
                changed |= self.set_row(&mut state, id, row, now);
            }
        }
        // Apply live transitions before baselining any remaining statuses.
        let delegations = delegations.into_iter().map(|index| (index, seed)).chain(
            (0..if reseed { store.delegations().len() } else { 0 }).map(|index| (index, true)),
        );
        for (index, baseline) in delegations {
            let row = &store.delegations()[index];
            let status = state
                .delegation_status
                .entry(row.delegation_id.clone())
                .or_insert(DelegationStatus::Requested);
            if *status == row.status {
                continue;
            }
            status.clone_from(&row.status);
            let session = &row.parent.session_uid;
            if baseline
                || state.closed_catalog_chats.contains(session)
                || store.delegation_task_archived(row)
            {
                continue;
            }
            let reason = match row.status {
                DelegationStatus::Completed if row.superseded_by.is_none() => {
                    AttentionReason::DelegationReady(row.kind)
                }
                DelegationStatus::Blocked => AttentionReason::DelegationBlocked(row.kind),
                DelegationStatus::Failed { .. } => AttentionReason::DelegationFailed(row.kind),
                _ => continue,
            };
            let move_source = state.removed_catalog_chats.get(session);
            let moving = move_source.is_some();
            let move_source = move_source.cloned();
            let front = !moving && parent_is_front(&state, session);
            let notify_only = reason.label() == WORKER_BLOCKED && front;
            let chat = match state.chats.entry(session.clone()) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    if front && !notify_only {
                        continue;
                    }
                    let Some(workspace) = move_source
                        .as_deref()
                        .or_else(|| workspace_for_session(&catalog, session))
                    else {
                        continue;
                    };
                    entry.insert(Chat {
                        workspace: workspace.into(),
                        title: row.parent.workspace.clone(),
                        ..Default::default()
                    })
                }
            };
            if moving || admitted(&catalog, &chat.workspace) {
                if front {
                    // A front viewer consumes the shared marker. Background
                    // viewers still need their own worker-blocked edge.
                    if chat.blocked_in_front == notify_only {
                        continue;
                    }
                    chat.blocked_in_front = notify_only;
                } else {
                    chat.set_reason(Some(reason), now);
                }
                if moving {
                    continue;
                }
                let row = chat.project();
                changed |= self.set_row(
                    &mut state,
                    TargetId::Session(session.clone()),
                    Some(row),
                    now,
                );
            }
        }
        if changed {
            self.observe(&mut state, now);
        }
    }

    pub(in crate::agentd) fn update_worker_rows(
        &self,
        before: &[pb::TaskWorkerRow],
        after: &[pb::TaskWorkerRow],
    ) {
        let mut previous: HashMap<_, _> = before
            .iter()
            .map(|row| (row.task_session_id.as_str(), (row.live, row.needs_input)))
            .collect();
        let mut state = self.state.lock().unwrap();
        let now = Time::now();
        let mut changed = false;
        for row in after {
            let id = row.task_session_id.as_str();
            let live = (row.live, row.needs_input);
            if previous.remove(id).unwrap_or_default() != live {
                changed |= self.worker_live(&mut state, id, live, now);
            }
        }
        for (id, live) in previous {
            if live != (false, false) {
                changed |= self.worker_live(&mut state, id, (false, false), now);
            }
        }
        if changed {
            self.observe(&mut state, now);
        }
    }

    fn worker_live(
        &self,
        state: &mut State,
        session: &str,
        (live, needs_input): (bool, bool),
        now: Time,
    ) -> bool {
        let worker = state.workers.entry(session.into()).or_default();
        if (worker.live, worker.needs_input) == (live, needs_input) {
            return false;
        }
        worker.live = live;
        worker.needs_input = needs_input;
        let id = TargetId::Session(session.into());
        let row = worker_projection(state.rows.get(&id), worker, now);
        self.set_row(state, id, row, now)
    }

    pub(in crate::agentd) fn parked_return(&self, workspace: &str, reason: WakeReason) {
        self.parked_return_at(workspace, reason, Time::now());
    }

    pub(super) fn parked_return_at(&self, workspace: &str, reason: WakeReason, now: Time) {
        if reason == WakeReason::NeedsYou {
            return;
        }
        let mut state = self.state.lock().unwrap();
        state.expire(now);
        if state.viewers.is_empty() {
            return;
        }
        let Ok(catalog) = self.catalog() else {
            return;
        };
        if !admitted(&catalog, workspace) {
            return;
        }
        let title = catalog
            .workspace_row(workspace)
            .and_then(|row| row["name"].as_str())
            .unwrap_or("Workspace");
        let body = format!("Back from parked: {}", reason.label());
        for viewer in state.viewers.values_mut().filter(|viewer| viewer.notify) {
            viewer.notice(
                &self.epoch,
                now,
                TargetId::Workspace(workspace.into()),
                workspace.into(),
                pb::AttentionNotice {
                    label: reason.label().into(),
                    title: title.into(),
                    body: body.clone(),
                    ..Default::default()
                },
            );
        }
    }
}

fn task_workspace<'a>(
    catalog: &'a Snapshot,
    identity: &gitterm_core::tasks::WorkspaceIdentity,
) -> Option<&'a str> {
    let WorkspaceLocationIdentity::Local { directory } = &identity.location else {
        return None;
    };
    let workspaces = catalog.task_workspaces.as_ref().ok()?;
    let mut matching = workspaces
        .workspaces
        .iter()
        .filter(|row| row.name == identity.name && std::path::Path::new(&row.dir) == directory)
        .filter_map(|row| row.workspace_uid.as_deref())
        .filter(|uid| admitted(catalog, uid));
    let uid = matching.next()?;
    matching.next().is_none().then_some(uid)
}

fn worker_projection(
    before: Option<&Projection>,
    worker: &Worker,
    now: Time,
) -> Option<Projection> {
    let task = worker.task.clone()?;
    (worker.live || worker.needs_input || worker.title_observed).then(|| {
        terminal_projection(
            before,
            &worker.workspace,
            Some(task),
            &worker.title,
            worker.terminal.as_deref(),
            worker.live,
            worker.needs_input,
            now,
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn terminal_projection(
    before: Option<&Projection>,
    workspace: &str,
    task: Option<String>,
    fallback: &str,
    title: Option<&str>,
    live: bool,
    needs_input: bool,
    now: Time,
) -> Projection {
    let reason = needs_input
        .then_some(AttentionReason::HumanInputRequired)
        .or_else(|| title.and_then(terminal_title_attention_reason));
    let since = reason.map_or(0, |reason| {
        before
            .filter(|row| row.reason == Some(reason))
            .map_or(now.millis, |row| row.since)
    });
    Projection {
        workspace: workspace.into(),
        task,
        title: title
            .map(strip_title_status_glyphs)
            .filter(|topic| !topic.is_empty())
            .unwrap_or(fallback)
            .into(),
        reason,
        running: live || title.is_some_and(terminal_title_shows_working),
        requires_work: true,
        since,
        ..Default::default()
    }
}

impl AttentionHub {
    /// The relay checked the selected connection, device and older host's
    /// workspace grants before supplying these legacy observations.
    pub(in crate::agentd) fn remote_watch(
        self: &Arc<Self>,
        device: String,
        request: pb::AttentionWatchRequest,
    ) -> Result<crate::agentd::stage7_stream::Stream<pb::AttentionWatchEvent>, Status> {
        validate_id(&request.viewer_id)?;
        let key = ViewerKey {
            principal: Principal::Owner(device),
            id: request.viewer_id.clone(),
        };
        Ok(self.watch(key, request, Time::now())?.into_stream(None))
    }

    pub(in crate::agentd) fn remote_front(
        &self,
        device: String,
        request: pb::AttentionSetFrontRequest,
    ) -> Result<pb::AttentionReceipt, Status> {
        validate_id(&request.viewer_id)?;
        validate_id(&request.request_id)?;
        for id in request
            .workspace_uid
            .iter()
            .chain(&request.session_uid)
            .chain(&request.task_id)
        {
            validate_id(id)?;
        }
        let mut state = self.state.lock().unwrap();
        let principal = Principal::Owner(device);
        if state.received(&principal, Mutation::Front, &request.request_id) {
            return Ok(pb::AttentionReceipt {});
        }
        let key = ViewerKey {
            principal: principal.clone(),
            id: request.viewer_id,
        };
        active_viewer(&mut state, &key)?.front = Front {
            workspace: request.workspace_uid,
            session: request.session_uid,
            task: request.task_id,
        };
        state.record(principal, Mutation::Front, request.request_id);
        Ok(pb::AttentionReceipt {})
    }

    pub(in crate::agentd) fn remote_notify(
        &self,
        device: String,
        request: pb::AttentionSetNotifyRequest,
    ) -> Result<pb::AttentionReceipt, Status> {
        let key = ViewerKey {
            principal: Principal::Owner(device),
            id: request.viewer_id,
        };
        self.mutate_viewer(key, Mutation::Notify, request.request_id, |viewer| {
            viewer.set_notify(request.enabled)
        })
        .map(Response::into_inner)
    }

    pub(in crate::agentd) fn remote_ack(
        &self,
        device: String,
        request: pb::AttentionAckRequest,
    ) -> Result<pb::AttentionReceipt, Status> {
        if request.notice_ids.len() > QUEUE {
            return Err(Status::invalid_argument("too many Attention notice IDs"));
        }
        for id in &request.notice_ids {
            validate_id(id)?;
        }
        let ids: HashSet<_> = request.notice_ids.into_iter().collect();
        let key = ViewerKey {
            principal: Principal::Owner(device),
            id: request.viewer_id,
        };
        self.mutate_viewer(key, Mutation::Ack, request.request_id, |viewer| {
            viewer
                .notices
                .retain(|entry| !ids.contains(&entry.notice.notice_id));
            false
        })
        .map(Response::into_inner)
    }

    pub(in crate::agentd) fn remote_observations(
        &self,
        catalog: Arc<Snapshot>,
        chats: Vec<pb::ClaudeChatInfo>,
        closed: HashSet<String>,
        workers: impl Iterator<Item = (String, pb::WorkerSummary)>,
    ) {
        let now = Time::now();
        let mut state = self.state.lock().unwrap();
        let previous_closes = std::mem::replace(&mut state.legacy_closes, closed);
        let new_closes: Vec<_> = state
            .legacy_closes
            .difference(&previous_closes)
            .cloned()
            .collect();
        let mut next = HashMap::new();
        let names: HashMap<_, _> = catalog
            .row_positions
            .keys()
            .filter_map(|uid| Some((catalog.workspace_row(uid)?["name"].as_str()?, uid.as_str())))
            .collect();
        for chat in chats {
            let Some(&workspace) = names.get(chat.workspace.as_str()) else {
                continue;
            };
            if chat.session_uid.is_empty() {
                continue;
            }
            let state = pb::ClaudeChatState::try_from(chat.state);
            let awaiting = state == Ok(pb::ClaudeChatState::AwaitingInput);
            next.insert(
                TargetId::Session(chat.session_uid),
                Projection {
                    workspace: workspace.into(),
                    title: chat.workspace,
                    running: state == Ok(pb::ClaudeChatState::TurnRunning),
                    pending: u32::from(awaiting),
                    reason: awaiting.then_some(AttentionReason::HumanInputRequired),
                    ..Default::default()
                },
            );
        }
        for (workspace, row) in workers.filter(|(_, row)| row.needs_input) {
            if row.delegation_status == "blocked" && !row.parent_session_uid.is_empty() {
                let kind = match row.delegation_kind.as_str() {
                    "Review" | "review" => DelegationKind::Review,
                    "Consult" | "consult" => DelegationKind::Consult,
                    _ => DelegationKind::Implement,
                };
                let parent = next
                    .entry(TargetId::Session(row.parent_session_uid))
                    .or_insert_with(|| Projection {
                        workspace: workspace.clone(),
                        title: row.title.clone(),
                        ..Default::default()
                    });
                if parent.workspace == workspace && parent.reason.is_none() {
                    parent.reason = Some(AttentionReason::DelegationBlocked(kind));
                }
            } else if !row.task_id.is_empty() {
                next.insert(
                    TargetId::Task(row.task_id),
                    Projection {
                        workspace,
                        title: row.title,
                        running: row.state == "running",
                        reason: Some(AttentionReason::HumanInputRequired),
                        ..Default::default()
                    },
                );
            }
        }
        // Publish removals against the previous grants before replacing them.
        let removed: Vec<_> = state
            .rows
            .keys()
            .filter(|id| !next.contains_key(*id))
            .cloned()
            .collect();
        let mut changed = false;
        for id in removed {
            changed |= self.set_row(&mut state, id, None, now);
        }
        *self.remote_catalog.write().unwrap() = Some(catalog);
        for (id, mut row) in next {
            if row.reason.is_some() {
                row.since = state
                    .rows
                    .get(&id)
                    .filter(|old| old.reason == row.reason)
                    .map_or(now.millis, |old| old.since);
            }
            changed |= self.set_row(&mut state, id, Some(row), now);
        }
        if changed {
            self.observe(&mut state, now);
        }
        for uid in new_closes {
            self.publish_close(&mut state, &uid, now);
        }
    }
}
