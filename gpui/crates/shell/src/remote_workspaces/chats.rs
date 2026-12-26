use super::*;
use crate::notifications::HostAttentionChanged;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};

/// None means the whole workspace came into view or its host reconnected.
/// Some limits discovery to the sessions named by Attention.
type Scopes = HashMap<WorkspaceId, Option<HashSet<String>>>;

struct ChatSample {
    remote: RemoteAgentConfig,
    stamp: ReadStamp,
    scopes: Scopes,
    chats: Vec<RunningClaudeChat>,
    closed: HashSet<String>,
}

struct ReadStamp {
    revision: (Arc<AtomicU64>, u64),
    connection: (Arc<AtomicU64>, u64),
    save: (Arc<AtomicU64>, u64),
}

impl ReadStamp {
    fn new(revision: &Arc<AtomicU64>, connection: &Arc<AtomicU64>, save: &Arc<AtomicU64>) -> Self {
        Self {
            revision: (revision.clone(), revision.load(SeqCst)),
            connection: (connection.clone(), connection.load(SeqCst)),
            save: (save.clone(), save.load(SeqCst)),
        }
    }

    fn current(&self) -> bool {
        [&self.revision, &self.connection, &self.save]
            .into_iter()
            .all(|(current, read)| current.load(SeqCst) == *read)
    }
}

#[derive(Default)]
pub(super) struct ChatChanges {
    unknown: HashMap<String, WorkspaceId>,
    scopes: Scopes,
    reading: bool,
    connection_generation: Arc<AtomicU64>,
    sample: Option<ChatSample>,
    read_deferred: bool,
    closed: HashSet<String>,
    closed_during_read: HashSet<String>,
    writing: bool,
    write_deferred: bool,
    applied: Option<AppliedChatChanges>,
}

impl ChatChanges {
    fn request(&mut self, workspace: WorkspaceId, session: &str) {
        if let Some(sessions) = self
            .scopes
            .entry(workspace)
            .or_insert_with(|| Some(HashSet::new()))
        {
            sessions.insert(session.into());
        }
    }

    fn requeue(&mut self, scopes: Scopes) {
        for (workspace, scope) in scopes {
            match scope {
                None => {
                    self.scopes.insert(workspace, None);
                }
                Some(sessions) => {
                    if let Some(wanted) = self
                        .scopes
                        .entry(workspace)
                        .or_insert_with(|| Some(HashSet::new()))
                    {
                        wanted.extend(sessions);
                    }
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) fn idle(&self) -> bool {
        !self.reading && !self.writing && self.sample.is_none() && self.applied.is_none()
    }
    #[cfg(test)]
    pub(super) fn has_pending_close(&self, uid: &str) -> bool {
        self.closed.contains(uid)
    }

    #[cfg(test)]
    pub(super) fn write_pending(&self) -> bool {
        self.writing
    }

    pub(super) fn disconnected(&mut self) {
        self.connection_generation.fetch_add(1, SeqCst);
        if let Some(sample) = self.sample.take() {
            self.requeue(sample.scopes);
        }
    }
}

impl Shell {
    pub(crate) fn mirror_attention_changed(
        &mut self,
        event: &HostAttentionChanged,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = event.host.as_deref() else {
            return;
        };
        let owner = self.owner.read(cx);
        let saving = owner.workspace_save_pending;
        let open = owner
            .iced_catalog()
            .and_then(|catalog| catalog.open_mirrors(host));
        let writing = self
            .remote
            .mirrors
            .chat_changes
            .get(host)
            .is_some_and(|changes| changes.writing);
        if open.is_none() && (event.closed.is_empty() || !(saving || writing)) {
            return;
        }
        let rows = owner
            .notifications
            .as_ref()
            .and_then(|n| n.rows(Some(host)));
        let changes = self
            .remote
            .mirrors
            .chat_changes
            .entry(host.into())
            .or_default();
        for uid in &event.removed {
            changes.unknown.remove(uid);
        }
        for uid in &event.changed {
            changes.closed.remove(uid);
            changes.closed_during_read.remove(uid);
            if let Some(sample) = &mut changes.sample {
                sample.closed.remove(uid);
            }
            let workspace = rows
                .and_then(|rows| rows.get(uid))
                .and_then(|row| open?.by_uid.get(&row.workspace_uid).copied().flatten());
            match workspace {
                Some(workspace)
                    if open.is_some_and(|open| {
                        open.tabs
                            .get(uid)
                            .is_none_or(|tabs| !tabs.contains(&workspace))
                    }) =>
                {
                    changes.unknown.insert(uid.clone(), workspace);
                    changes.request(workspace, uid);
                }
                _ => {
                    changes.unknown.remove(uid);
                }
            }
        }
        for uid in &event.closed {
            changes.unknown.remove(uid);
            if changes.reading {
                changes.closed_during_read.insert(uid.clone());
            }
            if let Some(sample) = &mut changes.sample {
                sample.chats.retain(|chat| key(chat) != uid);
            }
            if saving || writing || open.is_some_and(|open| open.tabs.contains_key(uid)) {
                changes.closed.insert(uid.clone());
            }
        }
        if event.reconnected
            && let Some(open) = open
        {
            changes
                .scopes
                .extend(open.workspaces.iter().map(|workspace| (*workspace, None)));
        }
        self.flush_mirror_chats(host, window, cx);
    }

    pub(super) fn mirror_chat_scope_changed(
        &mut self,
        host: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(changes) = self.remote.mirrors.chat_changes.get_mut(host) else {
            return;
        };
        let unknown = std::mem::take(&mut changes.unknown);
        if let Some(open) = self
            .owner
            .read(cx)
            .iced_catalog()
            .and_then(|c| c.open_mirrors(host))
        {
            for (uid, workspace) in unknown {
                if open
                    .tabs
                    .get(&uid)
                    .is_none_or(|tabs| !tabs.contains(&workspace))
                    && open.workspaces.contains(&workspace)
                {
                    changes.request(workspace, &uid);
                    changes.unknown.insert(uid, workspace);
                }
            }
        }
        self.flush_mirror_chats(host, window, cx);
    }

    pub(super) fn mirror_chat_visible(
        &mut self,
        workspace: Option<WorkspaceId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.remote.mirrors.visible_chat_workspace == workspace {
            return;
        }
        self.remote.mirrors.visible_chat_workspace = workspace;
        let Some((workspace, host)) = workspace.and_then(|id| {
            let saved = self.owner.read(cx).iced_workspace(id)?;
            (saved.active && detaches(saved)).then_some((id, remote_id(saved)?.to_owned()))
        }) else {
            return;
        };
        self.remote
            .mirrors
            .chat_changes
            .entry(host.clone())
            .or_default()
            .scopes
            .insert(workspace, None);
        self.flush_mirror_chats(&host, window, cx);
    }

    pub(crate) fn flush_mirror_chat_saves(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let hosts: Vec<_> = self.remote.mirrors.chat_changes.keys().cloned().collect();
        for host in hosts {
            if let Some(changes) = self.remote.mirrors.chat_changes.get_mut(&host) {
                changes.write_deferred = false;
            }
            self.drive_mirror_chats(&host, window, cx);
        }
        self.consume_closed_chats(window, cx);
    }

    fn flush_mirror_chats(&mut self, host: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(changes) = self.remote.mirrors.chat_changes.get_mut(host) {
            // Only an outside event re-enables a failed operation.
            changes.read_deferred = false;
            changes.write_deferred = false;
        }
        self.drive_mirror_chats(host, window, cx);
    }

    fn drive_mirror_chats(&mut self, host: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .remote
            .mirrors
            .chat_changes
            .get(host)
            .is_none_or(|changes| {
                changes.scopes.is_empty()
                    && changes.sample.is_none()
                    && changes.closed.is_empty()
                    && changes.applied.is_none()
            })
        {
            return;
        }
        if !self.live_chat_enabled(cx) || crate::safe_mode::active(cx) {
            return;
        }
        let Some(store) = cx.try_global::<LiveWorkspaces>().map(|live| live.0.clone()) else {
            return;
        };
        if !self.owner.read(cx).workspace_save_pending
            && let Some(applied) = self
                .remote
                .mirrors
                .chat_changes
                .get_mut(host)
                .and_then(|changes| changes.applied.take())
        {
            self.publish_mirror_chat_changes(applied, window, cx);
        }
        let owner = self.owner.read(cx);
        let Some(runtime) = owner.repo_executor() else {
            return;
        };
        let Some(changes) = self.remote.mirrors.chat_changes.get_mut(host) else {
            return;
        };
        let remote = self
            .remote
            .remotes
            .iter()
            .find(|remote| remote.id == host)
            .cloned();
        let connected = matches!(
            self.remote.connections.get(host),
            Some(crate::remote_shell::Connection::Connected { .. })
        );
        if changes.sample.as_ref().is_some_and(|sample| {
            owner.workspace_save_pending
                || !sample.stamp.current()
                || !connected
                || remote.as_ref() != Some(&sample.remote)
        }) && let Some(sample) = changes.sample.take()
        {
            changes.requeue(sample.scopes);
        }
        if owner.workspace_save_pending || changes.write_deferred {
            return;
        }
        let Some(catalog) = owner.iced_catalog() else {
            return;
        };
        let Some(open) = catalog.open_mirrors(host) else {
            changes.closed.clear();
            changes.sample = None;
            changes.scopes.clear();
            return;
        };
        if connected
            && !changes.read_deferred
            && !changes.reading
            && changes.sample.is_none()
            && !changes.scopes.is_empty()
            && let Some(remote) = remote.as_ref()
        {
            let scopes = std::mem::take(&mut changes.scopes);
            let read = self.remote.client.live_chats_for_adoption(remote);
            let job = runtime.spawn(read);
            let remote = remote.clone();
            let stamp = ReadStamp::new(
                &self.remote.mirrors.revision,
                &changes.connection_generation,
                &owner.workspace_save_generation,
            );
            changes.reading = true;
            cx.spawn_in(window, async move |shell, cx| {
                let result = job
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|result| result);
                _ = shell.update_in(cx, |shell, window, cx| {
                    let Some(changes) = shell.remote.mirrors.chat_changes.get_mut(&remote.id)
                    else {
                        return;
                    };
                    changes.reading = false;
                    let closed_during_read = std::mem::take(&mut changes.closed_during_read);
                    if !shell.remote.remotes.contains(&remote) {
                        changes.requeue(scopes);
                        return;
                    }
                    match result {
                        _ if !stamp.current() => changes.requeue(scopes),
                        Ok((mut chats, closed)) => {
                            if !closed_during_read.is_empty() {
                                chats.retain(|chat| !closed_during_read.contains(key(chat)));
                            }
                            // A row arriving during the read can share this response
                            // when its metadata is already present.
                            let mut scopes = scopes;
                            if !changes.scopes.is_empty() {
                                let present: HashSet<_> = chats.iter().map(key).collect();
                                for (workspace, pending) in &mut changes.scopes {
                                    let Some(pending) = pending else { continue };
                                    pending.retain(|uid| {
                                        if present.contains(uid.as_str()) {
                                            if let Some(wanted) = scopes
                                                .entry(*workspace)
                                                .or_insert_with(|| Some(HashSet::new()))
                                            {
                                                wanted.insert(uid.clone());
                                            }
                                            false
                                        } else {
                                            true
                                        }
                                    });
                                }
                                changes.scopes.retain(|_, pending| {
                                    pending.as_ref().is_none_or(|uids| !uids.is_empty())
                                });
                            }
                            changes.sample = Some(ChatSample {
                                remote: remote.clone(),
                                stamp,
                                scopes,
                                chats,
                                closed: closed.into_iter().take(1_000).collect(),
                            });
                        }
                        Err(error) => {
                            eprintln!("Read live host chats for adoption: {error}");
                            changes.requeue(scopes);
                            changes.read_deferred = true;
                        }
                    }
                    shell.drive_mirror_chats(&remote.id, window, cx);
                });
            })
            .detach();
        }
        if changes.writing || (changes.closed.is_empty() && changes.sample.is_none()) {
            return;
        }
        let Some(remote) = remote else { return };
        let closes = std::mem::take(&mut changes.closed);
        let mut edits = HashMap::<WorkspaceId, ChatEdit>::new();
        for uid in &closes {
            if let Some(workspaces) = open.tabs.get(uid) {
                for workspace in workspaces {
                    edits
                        .entry(*workspace)
                        .or_default()
                        .closed
                        .push(uid.clone());
                }
            }
        }
        let (stamp, retry_scopes, chats, snapshot_closed) = match changes.sample.take() {
            Some(sample) => {
                for (workspace, scope) in &sample.scopes {
                    edits.entry(*workspace).or_default().adopt = Some(scope.clone());
                }
                (
                    Some(sample.stamp),
                    sample.scopes,
                    sample.chats,
                    sample.closed,
                )
            }
            None => (None, Scopes::new(), Vec::new(), HashSet::new()),
        };
        let edits: Vec<_> = edits
            .into_iter()
            .filter_map(|(id, edit)| {
                let row = catalog.get(id)?;
                let Some(WorkspaceLocationConfig::RemoteAgent {
                    remote_id,
                    workspace_id,
                    ..
                }) = &row.location
                else {
                    return None;
                };
                let position = catalog.open_row_index(id)?;
                (remote_id == host).then(|| (id, workspace_id.clone(), position, edit))
            })
            .collect();
        if edits.is_empty() {
            return;
        }
        let root = store.root().to_path_buf();
        let published = catalog.shared_open();
        let retry_closes = closes.clone();
        let owner_host = remote.id.clone();
        let discarded = Arc::new(AtomicBool::new(false));
        let discard_in_store = discarded.clone();
        changes.writing = true;
        let receipt = store.project_device_views_if(
            move |file| {
                if stamp.as_ref().is_some_and(|stamp| !stamp.current()) {
                    discard_in_store.store(true, SeqCst);
                    return Ok(None);
                }
                let active: HashSet<_> = chats.iter().map(|chat| key(chat).to_owned()).collect();
                let mut changed = Vec::new();
                let mut removed = Vec::new();
                for (id, uid, published_index, edit) in edits {
                    let mut matching = file.workspaces.iter_mut().filter(|row| {
                        matches!(&row.location,
                            Some(WorkspaceLocationConfig::RemoteAgent { remote_id, workspace_id, .. }) if remote_id == &owner_host && workspace_id == &uid)
                            && row.active && detaches(row)
                    });
                    let Some(row) = matching.next() else { continue };
                    if matching.next().is_some() {
                        return Err("Host workspace identity is ambiguous".into());
                    }
                    let closed: Vec<_> = edit.closed.into_iter()
                        .filter(|uid| row.tabs.iter().any(|tab| tab.session_uid.as_ref() == Some(uid)))
                        .collect();
                    if !closed.is_empty() {
                        remove_closed_tabs(row, &closed);
                        removed.extend(closed.into_iter().map(|uid| (id, uid)));
                    }
                    if let Some(scope) = edit.adopt {
                        let matching: Vec<_> = chats.iter().filter(|chat| {
                            !closes.contains(key(chat)) && match &scope {
                                Some(uids) => uids.contains(key(chat)),
                                None => name(row) == Some(chat.workspace.as_str()),
                            }
                        }).cloned().collect();
                        if scope.is_some() {
                            adopt_live_chats(row, &matching);
                        } else {
                            if !snapshot_closed.is_empty() {
                                let removed_here = remove_closed_tabs_if(row, |tab| {
                                    !tab.extra.contains_key(gitterm_core::remote::catalog::CATALOG_TAB_ID)
                                        && tab.session_uid.as_ref().is_some_and(|uid| {
                                            snapshot_closed.contains(uid) && !active.contains(uid)
                                        })
                                });
                                for uid in removed_here {
                                    clear_suppression(row, &uid);
                                    removed.push((id, uid));
                                }
                            }
                            let clearable = suppression_ids(row);
                            reconcile(row, &matching, &active, &clearable, None);
                        }
                    }
                    let previous = &published[published_index];
                    if row.tabs != previous.tabs || row.extra.get(SUPPRESSED) != previous.extra.get(SUPPRESSED) {
                        changed.push(id);
                    }
                }
                Ok((!changed.is_empty() || !removed.is_empty()).then_some((changed, removed)))
            },
            |file, (affected, closed)| (file.clone(), affected, closed),
        );
        let job = runtime.spawn_blocking(move || receipt.wait_ordered());
        cx.spawn_in(window, async move |shell, cx| {
            let result = job
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
            _ = shell.update_in(cx, |shell, window, cx| {
                let Some(changes) = shell.remote.mirrors.chat_changes.get_mut(&remote.id) else {
                    return;
                };
                changes.writing = false;
                match result {
                    Ok(_) if discarded.load(SeqCst) => {
                        changes.requeue(retry_scopes);
                        changes.closed.extend(retry_closes);
                        shell.drive_mirror_chats(&remote.id, window, cx);
                    }
                    Ok(result) => {
                        changes.applied =
                            result
                                .1
                                .map(|(document, affected, closed)| AppliedChatChanges {
                                    root,
                                    remote: remote.clone(),
                                    order: result.0,
                                    document,
                                    affected,
                                    closed,
                                });
                        shell.drive_mirror_chats(&remote.id, window, cx);
                    }
                    Err(error) => {
                        changes.requeue(retry_scopes);
                        changes.closed.extend(retry_closes);
                        changes.write_deferred = true;
                        shell.owner.update(cx, |owner, cx| {
                            owner.set_host_notice(
                                &remote.id,
                                Some(format!("Apply host chat changes: {error}")),
                            );
                            cx.notify();
                        });
                    }
                }
            });
        })
        .detach();
    }

    fn publish_mirror_chat_changes(
        &mut self,
        applied: AppliedChatChanges,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let AppliedChatChanges {
            root,
            remote,
            order,
            document,
            affected,
            closed,
        } = applied;
        let owner = self.owner.read(cx);
        let catalog = owner.iced_catalog();
        let key = worker_key(&remote, "");
        let closed: Vec<_> = closed
            .into_iter()
            .filter_map(|(workspace, uid)| {
                let tab = owner.mounted_caller(workspace, &uid).or_else(|| {
                    let catalog = catalog?;
                    let index = catalog
                        .get(workspace)?
                        .tabs
                        .iter()
                        .position(|tab| tab.session_uid.as_ref() == Some(&uid))?;
                    catalog.tab_ids(workspace).get(index).copied()
                })?;
                Some((
                    Some(MirrorClosedTab {
                        host: key.clone(),
                        workspace,
                        tab,
                    }),
                    uid,
                ))
            })
            .collect();
        self.owner.update(cx, |owner, cx| {
            owner.apply_desktop_ack(&root, (order, document), cx)
        });
        for workspace in affected {
            self.mount_saved_mirror_tabs(workspace, window, cx);
        }
        if !closed.is_empty() && self.remote.remotes.contains(&remote) {
            let open = self
                .owner
                .read(cx)
                .iced_catalog()
                .and_then(|catalog| catalog.open_mirrors(&remote.id));
            let closed: Vec<_> = closed
                .into_iter()
                .filter(|(target, uid)| {
                    open.is_none_or(|open| {
                        open.tabs.get(uid).is_none_or(|tabs| {
                            target
                                .as_ref()
                                .is_none_or(|target| !tabs.contains(&target.workspace))
                        })
                    })
                })
                .collect();
            if !closed.is_empty() {
                cx.global_mut::<ClosedChats>().0.extend(closed);
            }
        }
    }
}

#[derive(Default)]
struct ChatEdit {
    closed: Vec<String>,
    adopt: Option<Option<HashSet<String>>>,
}

struct AppliedChatChanges {
    root: std::path::PathBuf,
    remote: RemoteAgentConfig,
    order: u64,
    document: WorkspacesFile,
    affected: Vec<WorkspaceId>,
    closed: Vec<(WorkspaceId, String)>,
}
