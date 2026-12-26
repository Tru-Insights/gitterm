use super::*;
use crate::notifications::HostAttentionChanged;

/// None means the whole workspace came into view or its host reconnected.
/// Some limits discovery to the sessions named by Attention.
type Scopes = HashMap<WorkspaceId, Option<HashSet<String>>>;

#[derive(Default)]
pub(super) struct ChatChanges {
    unknown: HashMap<String, WorkspaceId>,
    scopes: Scopes,
    reading: bool,
    connection_generation: u64,
    sample: Option<(Scopes, Vec<RunningClaudeChat>)>,
    closed: HashSet<String>,
    closed_during_read: HashSet<String>,
    writing: bool,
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

    #[cfg(test)]
    pub(super) fn idle(&self) -> bool {
        !self.reading && !self.writing && self.sample.is_none() && self.applied.is_none()
    }
    #[cfg(test)]
    pub(super) fn has_pending_close(&self, uid: &str) -> bool {
        self.closed.contains(uid)
    }

    pub(super) fn disconnected(&mut self) {
        self.connection_generation = self.connection_generation.wrapping_add(1);
        self.sample = None;
        self.scopes.clear();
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
        if open.is_none() && (!saving || event.closed.is_empty()) {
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
            if let Some((_, chats)) = &mut changes.sample {
                chats.retain(|chat| key(chat) != uid);
            }
            if saving || open.is_some_and(|open| open.tabs.contains_key(uid)) {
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
            self.flush_mirror_chats(&host, window, cx);
        }
        self.consume_closed_chats(window, cx);
    }

    fn flush_mirror_chats(&mut self, host: &str, window: &mut Window, cx: &mut Context<Self>) {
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
        if connected
            && !changes.reading
            && changes.sample.is_none()
            && !changes.scopes.is_empty()
            && let Some(remote) = remote.as_ref()
        {
            let scopes = std::mem::take(&mut changes.scopes);
            let read = self.remote.client.live_chats_for_adoption(remote);
            let job = runtime.spawn(read);
            let remote = remote.clone();
            let connection_generation = changes.connection_generation;
            let revision = self.remote.mirrors.revision.clone();
            let generation = revision.load(std::sync::atomic::Ordering::SeqCst);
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
                    if changes.connection_generation == connection_generation
                        && revision.load(std::sync::atomic::Ordering::SeqCst) == generation
                        && shell.remote.remotes.contains(&remote)
                        && matches!(
                            shell.remote.connections.get(&remote.id),
                            Some(crate::remote_shell::Connection::Connected { .. })
                        )
                    {
                        match result {
                            Ok(mut chats) => {
                                chats.retain(|chat| !closed_during_read.contains(key(chat)));
                                // A row arriving during the read can share this response
                                // when its metadata is already present.
                                let mut scopes = scopes;
                                for (workspace, pending) in &mut changes.scopes {
                                    let Some(pending) = pending else { continue };
                                    pending.retain(|uid| {
                                        if chats.iter().any(|chat| key(chat) == uid) {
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
                                changes.sample = Some((scopes, chats));
                            }
                            Err(error) => eprintln!("Read live host chats for adoption: {error}"),
                        }
                    }
                    shell.flush_mirror_chats(&remote.id, window, cx);
                });
            })
            .detach();
        }
        if owner.workspace_save_pending
            || changes.writing
            || (changes.closed.is_empty() && changes.sample.is_none())
        {
            return;
        }
        let Some(remote) = remote else { return };
        let Some(catalog) = owner.iced_catalog() else {
            return;
        };
        let Some(open) = catalog.open_mirrors(host) else {
            changes.closed.clear();
            changes.sample = None;
            return;
        };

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
        let chats = changes
            .sample
            .take()
            .map_or_else(Vec::new, |(scopes, chats)| {
                for (workspace, scope) in scopes {
                    edits.entry(workspace).or_default().adopt = Some(scope);
                }
                chats
            });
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
        let active: HashSet<_> = chats.iter().map(|chat| key(chat).to_owned()).collect();
        let retry_closes = closes.clone();
        let owner_host = remote.id.clone();
        changes.writing = true;
        let receipt = store.project_device_views_if(
            move |file| {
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
                        shell.flush_mirror_chats(&remote.id, window, cx);
                    }
                    Err(error) => {
                        changes.closed.extend(retry_closes);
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
