//! Agent registrations are link-scoped authority.
use super::*;
use crate::local_agent::{Command, Connection, Event, LocalAgentLink};
use crate::remote_workspaces::{
    AcpRegistration, AcpRegistrationCheck, SavedAcpTabs, check_local_registration_checkout,
};
use gitterm_core::{
    remote::task_host_link::{AcpChatBinding, CheckoutBinding},
    tasks::AgentDeliveryRecipient,
};
use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
};

pub(super) struct Registered {
    chat: OpenChat,
    workspace: String,
    busy: bool,
    admitted: bool,
    serial: u64,
    adoption_fence: Arc<()>,
    acp_binding: Option<AcpChatBinding>,
}

/// Order durable proof within one registration. Distinct agents, origins or
/// pins describe different identities.
fn acp_binding_order(
    previous: Option<&AcpChatBinding>,
    reported: Option<&AcpChatBinding>,
) -> Option<Ordering> {
    use CheckoutBinding::{CatalogTabId, NoTab};
    match (previous, reported) {
        (None, None) => Some(Ordering::Equal),
        (None, Some(_)) => Some(Ordering::Less),
        (Some(_), None) => Some(Ordering::Greater),
        (Some(previous), Some(reported)) if previous == reported => Some(Ordering::Equal),
        (Some(previous), Some(reported))
            if previous.origin_workspace_uid == reported.origin_workspace_uid
                && previous.agent == reported.agent =>
        {
            match (&previous.checkout_binding, &reported.checkout_binding) {
                (Some(NoTab(true)), Some(CatalogTabId(_))) => Some(Ordering::Less),
                (Some(CatalogTabId(_)), Some(NoTab(true))) => Some(Ordering::Greater),
                _ => None,
            }
        }
        _ => None,
    }
}

#[cfg(test)]
type BeforeAcpRetry = Box<dyn FnOnce(&mut TaskHostOwner, &mut Context<TaskHostOwner>)>;

#[derive(Default)]
pub(super) struct AgentHost {
    commands: Option<tokio::sync::mpsc::UnboundedSender<Command>>,
    binding: Option<crate::chat::remote::Binding>,
    ready: bool,
    pub(super) browser_push: bool,
    pub(super) generation: u64,
    pub(super) registrations: HashMap<String, Registered>,
    // Recognize agent callers across replays, including temporarily absent chats.
    targets: HashMap<String, usize>,
    identities: HashMap<String, AgentDeliveryRecipient>,
    pending_acp: HashSet<String>,
    deferred_acp: HashSet<String>,
    adopting_acp: bool,
    repo_keys_watch: Option<Task<()>>,
    repo_keys_epoch: u64,
    registration_serial: u64,
    #[cfg(test)]
    adoption_attempts: usize,
    #[cfg(test)]
    on_failed_acp_adoption: Option<Box<dyn FnOnce()>>,
    #[cfg(test)]
    fail_acp_presentation: bool,
    #[cfg(test)]
    before_acp_retry: Option<BeforeAcpRetry>,
}
impl AgentHost {
    pub(super) fn connected(&self) -> bool {
        self.commands
            .as_ref()
            .is_some_and(|sender| !sender.is_closed())
    }

    pub(super) fn linked(&self) -> bool {
        self.ready && self.connected()
    }
    pub(super) fn config(
        &self,
    ) -> Result<&gitterm_core::remote::config::RemoteAgentConfig, String> {
        if !self.linked() {
            return Err("Local agent is disconnected".into());
        }
        self.binding
            .as_ref()
            .map(|binding| &binding.agent)
            .ok_or_else(|| "Local agent configuration is unavailable".into())
    }
    pub(super) fn send(&self, command: Command) -> bool {
        self.commands
            .as_ref()
            .is_some_and(|sender| sender.send(command).is_ok())
    }
}

impl TaskHostOwner {
    pub(crate) fn agent_chat_busy(&self, uid: &str) -> bool {
        self.agent.registrations.get(uid).is_some_and(|r| r.busy)
    }

    pub(crate) fn snapshot_link(&self) -> Result<Arc<dyn LocalAgentLink>, String> {
        #[cfg(test)]
        if self.mirror.is_none()
            && self.agent.linked()
            && let Some(binding) = &self.agent.binding
        {
            return Ok(Arc::new(crate::local_agent::FixtureLink(
                binding.agent.clone(),
            )));
        }
        self.mirror_link()
    }

    #[cfg(test)]
    pub(crate) fn start_agent_link(
        &self,
        link: Arc<dyn LocalAgentLink>,
        cx: &mut Context<Self>,
    ) -> Option<Task<()>> {
        if !self.is_live() || crate::safe_mode::active(cx) {
            return None;
        }
        self.runtime.as_ref()?;
        let hello = super::mirror::hello();
        Some(cx.spawn(async move |owner: gpui::WeakEntity<Self>, cx| {
            let mut backoff = Duration::from_secs(1);
            loop {
                let Ok((stopped, catalog_ready)) = owner.update(cx, |owner, cx| {
                    (
                        owner.is_shut_down(),
                        cx.try_global::<crate::work_sidebar::IcedWorkSource>()
                            .is_some(),
                    )
                }) else {
                    break;
                };
                if stopped {
                    break;
                }
                if !catalog_ready {
                    cx.background_executor()
                        .timer(Duration::from_millis(100))
                        .await;
                    continue;
                }
                let transport = link.clone();
                let greeting = hello.clone();
                let connected = cx
                    .background_executor()
                    .spawn(async move { transport.connect(greeting) })
                    .await;
                if let Ok(connection) = connected {
                    let receiver = owner.update(cx, |owner, cx| {
                        if owner.is_shut_down() {
                            return None;
                        }
                        Some(owner.agent_connected(connection, cx))
                    });
                    let Ok(Some((generation, mut events))) = receiver else {
                        break;
                    };
                    let mut ready = false;
                    let mut deadline =
                        Some(cx.background_executor().timer(Duration::from_secs(15)));
                    loop {
                        let (event, waiting) = cx
                            .background_spawn(async move {
                                let event = if let Some(timer) = deadline.as_mut() {
                                    tokio::select! {
                                        biased;
                                        event = events.recv() => event,
                                        () = timer => None,
                                    }
                                } else {
                                    events.recv().await
                                };
                                (event, (events, deadline))
                            })
                            .await;
                        (events, deadline) = waiting;
                        let Some(event) = event else {
                            break;
                        };
                        let Ok(linked) = owner.update(cx, |owner, cx| {
                            owner.agent_event(generation, event, cx);
                            owner.agent.linked()
                        }) else {
                            return;
                        };
                        if linked && !ready {
                            ready = true;
                            deadline = None;
                            backoff = Duration::from_secs(1);
                        }
                    }
                    if owner
                        .update(cx, |owner, cx| owner.agent_disconnected(cx))
                        .is_err()
                    {
                        break;
                    }
                }
                if owner
                    .update(cx, |owner, _| owner.is_shut_down())
                    .unwrap_or(true)
                {
                    break;
                }
                cx.background_executor().timer(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(30));
            }
        }))
    }

    pub(crate) fn agent_connected(
        &mut self,
        connection: Connection,
        cx: &mut Context<Self>,
    ) -> (u64, tokio::sync::mpsc::UnboundedReceiver<Event>) {
        self.agent_disconnected(cx);
        self.agent.commands = Some(connection.commands);
        self.agent.binding = Some(crate::chat::remote::Binding {
            agent_local: true,
            tools_workspace: None,
            agent: connection.agent,
            client: connection.client,
            running_chats: Default::default(),
        });
        (self.agent.generation, connection.events)
    }

    pub(crate) fn agent_disconnected(&mut self, cx: &mut Context<Self>) {
        self.mirror_disconnected(cx);
        for uid in self.agent.registrations.keys() {
            self.host.revoke_caller(uid);
        }
        self.agent.generation += 1;
        if std::mem::take(&mut self.agent.ready) {
            cx.emit(super::BrowserLinkChanged);
        }
        self.agent.browser_push = false;
        self.agent.commands = None;
        self.agent.binding = None;
        self.agent.registrations.clear();
        self.agent.pending_acp.clear();
        self.agent.deferred_acp.clear();
        self.agent.adopting_acp = false;
        self.agent.repo_keys_watch = None;
        if cx
            .try_global::<crate::local_agent::Access>()
            .is_some_and(|access| access.0.is_some())
        {
            cx.set_global(crate::local_agent::Access(None));
        }
    }

    fn apply_task_host_error(&mut self, cause: &str, cx: &mut Context<Self>) {
        let next = super::mirror::startup_failure(cause);
        if self.agent_task_failure == next {
            return;
        }
        let previous = std::mem::replace(&mut self.agent_task_failure, next.clone());
        if let Some(failure) = next {
            self.raise(failure, cx);
        } else if self.notice == previous {
            self.notice = None;
            cx.notify();
        }
    }

    pub(crate) fn agent_event(&mut self, generation: u64, event: Event, cx: &mut Context<Self>) {
        if generation != self.agent.generation || !self.agent.connected() || self.is_shut_down() {
            return;
        }
        match event {
            Event::Disconnected { .. } => return,
            Event::Registered {
                session_uid,
                agent_chat_id,
                claude_session_id,
                workspace,
                cwd,
                acp_binding,
            } => {
                let acp = agent_chat_id.strip_prefix("acp-") == Some(session_uid.as_str());
                let previous = self.agent.registrations.get(&session_uid);
                let binding_order = if acp && let Some(previous) = previous {
                    acp_binding_order(previous.acp_binding.as_ref(), acp_binding.as_ref())
                } else {
                    Some(Ordering::Equal)
                };
                let error = if self.app_caller_conflicts(&session_uid, cx) {
                    Some("session_uid conflicts with an open app pane or terminal".to_string())
                } else if !gitterm_core::session::valid_task_host_uid(&session_uid)
                    || agent_chat_id.is_empty()
                {
                    Some("Invalid agent chat identity".to_string())
                } else if binding_order.is_none() || self.agent.identities.get(&session_uid).is_some_and(|r| {
                    r.agent_chat_id != agent_chat_id
                        || (!acp && r.workspace != workspace)
                        || r.cwd != cwd
                        // `/clear` legitimately starts a new Claude conversation in the same chat.
                        || (acp && matches!((&r.claude_session_id, &claude_session_id), (Some(old), Some(new)) if old != new))
                }) {
                    Some("session_uid conflicts with an existing registration".to_string())
                } else if !acp {
                    self.registered_legacy_workspace(&workspace, &cwd, cx).err()
                } else {
                    None
                };
                if let Some(reason) = error {
                    self.agent.deferred_acp.remove(&session_uid);
                    if self.agent.registrations.remove(&session_uid).is_some() {
                        self.host.revoke_caller(&session_uid);
                    }
                    self.agent.pending_acp.remove(&session_uid);
                    self.agent.send(Command::Reject {
                        session_uid,
                        reason,
                    });
                    return;
                }
                // A snapshot can arrive after the live transition it predates.
                // Keep the complete newer registration and its adoption fence.
                if acp
                    && previous.is_some_and(|previous| {
                        binding_order == Some(Ordering::Greater)
                            || (previous.chat.conversation.is_some() && claude_session_id.is_none())
                    })
                {
                    return;
                }
                self.agent.deferred_acp.remove(&session_uid);
                let next = usize::MAX - self.agent.targets.len();
                let tab_id = *self
                    .agent
                    .targets
                    .entry(session_uid.clone())
                    .or_insert(next);
                let claude_session_id = if acp {
                    claude_session_id
                } else {
                    claude_session_id.or_else(|| {
                        self.agent
                            .identities
                            .get(&session_uid)
                            .and_then(|r| r.claude_session_id.clone())
                    })
                };
                let busy = self
                    .agent
                    .registrations
                    .get(&session_uid)
                    .is_some_and(|r| r.busy);
                self.agent.identities.insert(
                    session_uid.clone(),
                    AgentDeliveryRecipient {
                        session_uid: session_uid.clone(),
                        agent_chat_id: agent_chat_id.clone(),
                        workspace: workspace.clone(),
                        cwd: cwd.clone(),
                        claude_session_id: claude_session_id.clone(),
                    },
                );
                self.agent.registration_serial += 1;
                self.agent.registrations.insert(
                    session_uid.clone(),
                    Registered {
                        chat: OpenChat {
                            tab_id,
                            session_uid: session_uid.clone(),
                            conversation: claude_session_id,
                            task_id: None,
                            task_session_id: None,
                            cwd,
                        },
                        workspace,
                        busy,
                        admitted: !acp,
                        serial: self.agent.registration_serial,
                        adoption_fence: Arc::new(()),
                        acp_binding,
                    },
                );
                if acp {
                    self.host.revoke_caller(&session_uid);
                    self.agent.pending_acp.insert(session_uid);
                    if self.agent.ready {
                        self.flush_acp_registrations(false, cx);
                    }
                    return;
                }
                if let Some(recipient) = self.agent.identities.get(&session_uid) {
                    crate::remote_workspaces::adopt_registered(recipient, cx);
                }
                delivery::agent_registered(&session_uid, &agent_chat_id, cx);
                if self.agent.send(Command::Ack {
                    session_uid: session_uid.clone(),
                }) && self.agent.linked()
                {
                    self.host.issue_caller(&session_uid);
                }
            }
            Event::DeliverToPane(_) => return,
            Event::TaskRecoveryNotice(notice) => {
                if self.notice.as_deref() != Some(&notice) {
                    self.notice = Some(notice.clone());
                    cx.emit(super::TaskNotice(notice));
                }
                return;
            }
            Event::BrowserPushSupported => {
                self.agent.browser_push = true;
                return;
            }
            Event::BrowserRevision(revision) => {
                cx.emit(super::BrowserRevision(revision));
                return;
            }
            Event::LegacyLinkGeneration(link_generation) => {
                if let Some(mirror) = &mut self.mirror {
                    mirror.link_generation = link_generation;
                    mirror.mcp_ready = true;
                }
                return;
            }
            Event::TaskHostErrorChanged(error) => {
                self.apply_task_host_error(&error, cx);
                return;
            }
            Event::ReplayDone {
                task_host_error,
                link_generation,
            } => {
                self.apply_task_host_error(&task_host_error, cx);
                if let Some(mirror) = &mut self.mirror
                    && !link_generation.is_empty()
                {
                    mirror.link_generation = link_generation;
                }
                if !self.agent.ready {
                    self.flush_acp_registrations(true, cx);
                }
                return;
            }
            Event::Closed { session_uid } => {
                self.agent.pending_acp.remove(&session_uid);
                self.agent.deferred_acp.remove(&session_uid);
                self.agent.registrations.remove(&session_uid);
                self.host.revoke_caller(&session_uid);
                crate::remote_workspaces::closed_on_host(session_uid, cx);
            }
            Event::Unregistered { session_uid } => {
                self.agent.pending_acp.remove(&session_uid);
                self.agent.deferred_acp.remove(&session_uid);
                self.agent.registrations.remove(&session_uid);
                self.host.revoke_caller(&session_uid);
            }
            Event::State {
                session_uid,
                busy,
                #[cfg(test)]
                acp_awaiting_input,
                #[cfg(test)]
                acp_attention,
                ..
            } => {
                #[cfg(test)]
                if let Some(awaiting) = acp_awaiting_input {
                    crate::chat::acp_host_attention(
                        &session_uid,
                        busy,
                        awaiting,
                        acp_attention,
                        cx,
                    );
                }
                let Some(registration) = self.agent.registrations.get_mut(&session_uid) else {
                    return;
                };
                let changed = registration.busy != busy;
                registration.busy = busy;
                if !changed || !self.agent.linked() {
                    return;
                }
            }
            Event::DeliveryResult { status, detail, .. } => {
                if self.agent.linked() {
                    match status.as_str() {
                        "failed" => eprintln!("[local-agent] delivery failed: {detail}"),
                        "delivered" | "held" => {}
                        _ => eprintln!("[local-agent] unknown delivery status {status}"),
                    }
                }
                return;
            }
        }
        cx.notify();
    }

    fn finish_agent_replay(&mut self, cx: &mut Context<Self>) {
        if self.agent.ready {
            return;
        }
        if !self.agent.send(Command::Ready) {
            self.agent_disconnected(cx);
            return;
        }
        self.agent.ready = true;
        cx.emit(super::BrowserLinkChanged);
        for (uid, registration) in &self.agent.registrations {
            if registration.admitted {
                self.host.issue_caller(uid);
            }
        }
        if self.is_live()
            && let (Some(binding), Some(commands)) = (&self.agent.binding, &self.agent.commands)
        {
            cx.set_global(crate::local_agent::Access::linked(
                binding.clone(),
                commands,
            ));
            cx.emit(super::AgentReady);
        }
        if self.mirror.is_some() {
            self.notice = self.agent_task_failure.clone();
        }
        cx.notify();
    }

    fn flush_acp_registrations(&mut self, replay: bool, cx: &mut Context<Self>) {
        if self.agent.adopting_acp {
            return;
        }
        if self.agent.pending_acp.is_empty() {
            if replay {
                self.finish_agent_replay(cx);
            }
            return;
        }
        let recipients: Vec<_> = self
            .agent
            .pending_acp
            .drain()
            .filter_map(|uid| {
                let registration = self.agent.registrations.get(&uid)?;
                Some((
                    AcpRegistration {
                        recipient: self.agent.identities.get(&uid)?.clone(),
                        binding: registration.acp_binding.clone(),
                    },
                    registration.serial,
                    Arc::downgrade(&registration.adoption_fence),
                ))
            })
            .collect();
        let Some(store) = cx
            .try_global::<crate::workspace_config::LiveWorkspaces>()
            .map(|store| store.0.clone())
        else {
            if replay {
                self.finish_agent_replay(cx);
            }
            self.raise(
                "ACP registration checks require the live workspace catalog".into(),
                cx,
            );
            return;
        };
        if self.agent.repo_keys_watch.is_none()
            && let Some(keys) = store.repo_keys()
        {
            let (_, mut updates) = keys.subscribe();
            let generation = self.agent.generation;
            self.agent.repo_keys_watch = Some(cx.spawn(async move |owner, cx| {
                while !matches!(
                    updates.recv().await,
                    Err(tokio::sync::broadcast::error::RecvError::Closed)
                ) {
                    // Coalesce any keys frames already available.
                    for _ in 0..updates.len() {
                        if matches!(
                            updates.try_recv(),
                            Err(tokio::sync::broadcast::error::TryRecvError::Empty
                                | tokio::sync::broadcast::error::TryRecvError::Closed)
                        ) {
                            break;
                        }
                    }
                    let live = owner.update(cx, |owner, cx| {
                        if owner.agent.generation != generation
                            || !owner.agent.connected()
                            || owner.is_shut_down()
                        {
                            return false;
                        }
                        owner.agent.repo_keys_epoch += 1;
                        if !owner.agent.adopting_acp && !owner.agent.deferred_acp.is_empty() {
                            owner
                                .agent
                                .pending_acp
                                .extend(owner.agent.deferred_acp.drain());
                            owner.flush_acp_registrations(false, cx);
                        }
                        true
                    });
                    if !live.unwrap_or(false) {
                        break;
                    }
                }
            }));
        }
        self.check_acp_batch(store, recipients, replay, false, cx);
    }

    fn check_acp_batch(
        &mut self,
        store: gitterm_core::desktop_store::DesktopStore,
        recipients: Vec<(AcpRegistration, u64, std::sync::Weak<()>)>,
        replay: bool,
        retry: bool,
        cx: &mut Context<Self>,
    ) {
        self.agent.adopting_acp = true;
        let generation = self.agent.generation;
        #[cfg(test)]
        {
            self.agent.adoption_attempts += 1;
            if retry && let Some(event) = self.agent.before_acp_retry.take() {
                event(self, cx);
                if self.agent.generation != generation {
                    return;
                }
            }
        }
        let repo_keys_epoch = self.agent.repo_keys_epoch;
        let root = store.root().to_path_buf();
        let workspace_owner = cx
            .try_global::<crate::work_sidebar::IcedWorkSource>()
            .map(|source| source.owner.clone());
        let receipt = crate::remote_workspaces::adopt_acp_batch(
            &store,
            recipients
                .iter()
                .map(|(registration, _, fence)| (registration.clone(), fence.clone()))
                .collect(),
            retry,
        );
        cx.spawn(async move |owner, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { receipt.wait_ordered() })
                .await;
            let _ = owner.update(cx, |owner, cx| {
                if generation != owner.agent.generation
                    || !owner.agent.connected()
                    || owner.is_shut_down()
                {
                    return;
                }
                owner.agent.adopting_acp = false;
                #[cfg(test)]
                let result =
                    if result.is_ok() && std::mem::take(&mut owner.agent.fail_acp_presentation) {
                        Err("fixture presentation failed after durable adoption".into())
                    } else {
                        result
                    };
                let checks = match result {
                    Ok((order, adoption)) => {
                        if let Some(document) = adoption.document
                            && let Some(workspace_owner) = workspace_owner
                        {
                            let current: HashSet<_> = recipients
                                .iter()
                                .filter_map(|(checked, serial, _)| {
                                    let uid = checked.recipient.session_uid.as_str();
                                    owner
                                        .agent
                                        .registrations
                                        .get(uid)
                                        .filter(|registration| registration.serial == *serial)
                                        .map(|_| uid)
                                })
                                .collect();
                            let _ = workspace_owner.update(cx, |workspace_owner, cx| {
                                if workspace_owner.apply_desktop_ack(&root, (order, document), cx)
                                    && let Some(catalog) = workspace_owner.iced_catalog()
                                {
                                    let rows: HashMap<_, _> = catalog
                                        .open()
                                        .filter_map(|(id, row)| {
                                            Some((row.workspace_uid.clone()?, id))
                                        })
                                        .collect();
                                    for (workspace, uid) in adoption.changed_tabs {
                                        if current.contains(uid.as_str())
                                            && let Some(&workspace) = rows.get(&workspace)
                                            && !workspace_owner.chats.contains_key(&uid)
                                        {
                                            cx.emit(crate::remote_workspaces::LocalChatAdopted {
                                                workspace,
                                                uid,
                                            });
                                        }
                                    }
                                }
                            });
                        }
                        adoption.checks
                    }
                    Err(error) => {
                        #[cfg(test)]
                        if let Some(repair) = owner.agent.on_failed_acp_adoption.take() {
                            repair();
                        }
                        let remaining: Vec<_> = recipients
                            .into_iter()
                            .filter(|(checked, serial, _)| {
                                let uid = &checked.recipient.session_uid;
                                owner
                                    .agent
                                    .registrations
                                    .get(uid)
                                    .is_some_and(|registration| {
                                        registration.serial == *serial
                                            && registration.acp_binding == checked.binding
                                    })
                                    && owner.agent.identities.get(uid) == Some(&checked.recipient)
                            })
                            .collect();
                        if repo_keys_epoch != owner.agent.repo_keys_epoch {
                            owner
                                .agent
                                .pending_acp
                                .extend(owner.agent.deferred_acp.drain());
                        }
                        if !retry && !remaining.is_empty() {
                            owner.check_acp_batch(store, remaining, replay, true, cx);
                            return;
                        }
                        owner.flush_acp_registrations(replay, cx);
                        if !remaining.is_empty() {
                            owner.raise(
                                format!(
                                    "Could not verify {} ACP registrations: {error}",
                                    remaining.len()
                                ),
                                cx,
                            );
                        }
                        return;
                    }
                };
                let mut settled = false;
                let mut unavailable = None;
                for ((checked_registration, serial, _), checked) in
                    recipients.into_iter().zip(checks)
                {
                    let recipient = checked_registration.recipient;
                    let uid = recipient.session_uid;
                    let Some(registration) = owner
                        .agent
                        .registrations
                        .get_mut(&uid)
                        .filter(|registration| registration.serial == serial)
                    else {
                        continue;
                    };
                    settled |= !matches!(checked, AcpRegistrationCheck::AwaitingCheckout);
                    match checked {
                        AcpRegistrationCheck::Stale => {}
                        AcpRegistrationCheck::AwaitingCheckout => {
                            owner.agent.deferred_acp.insert(uid);
                        }
                        AcpRegistrationCheck::CheckoutUnavailable(reason) => {
                            owner.agent.deferred_acp.insert(uid);
                            unavailable = Some(reason);
                        }
                        AcpRegistrationCheck::Unavailable(reason) => {
                            unavailable = Some(reason);
                        }
                        AcpRegistrationCheck::Conflict(reason) => {
                            owner.agent.registrations.remove(&uid);
                            owner.host.revoke_caller(&uid);
                            owner.agent.send(Command::Reject {
                                session_uid: uid,
                                reason,
                            });
                        }
                        AcpRegistrationCheck::Saved(_) | AcpRegistrationCheck::Absent(_) => {
                            let adopted = matches!(checked, AcpRegistrationCheck::Saved(_));
                            registration.admitted = adopted;
                            delivery::agent_registered(&uid, &recipient.agent_chat_id, cx);
                            if owner.agent.send(Command::Ack {
                                session_uid: uid.clone(),
                            }) && owner.agent.linked()
                                && adopted
                            {
                                owner.host.issue_caller(&uid);
                            }
                        }
                    }
                }
                if repo_keys_epoch != owner.agent.repo_keys_epoch {
                    owner
                        .agent
                        .pending_acp
                        .extend(owner.agent.deferred_acp.drain());
                }
                owner.flush_acp_registrations(replay, cx);
                if let Some(reason) = unavailable {
                    if owner.notice.as_ref() != Some(&reason) {
                        owner.raise(reason, cx);
                    }
                } else if !replay && settled {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn registered_legacy_workspace<'a>(
        &self,
        name: &str,
        cwd: &Path,
        cx: &'a App,
    ) -> Result<&'a gitterm_core::workspace_config::WorkspaceConfig, String> {
        let workspaces = cx
            .try_global::<crate::work_sidebar::IcedWorkSource>()
            .map_or(&[][..], |source| &source.workspaces[..]);
        let mut candidates = workspaces.iter().filter(|w| {
            w.name == name
                && !w.is_legacy_remote()
                && crate::workspace_config::workspace_remote_id(w).is_none()
        });
        let workspace = candidates
            .next()
            .ok_or("Agent chat must name one current local workspace")?;
        if candidates.next().is_some() {
            return Err("Agent chat must name one current local workspace".into());
        }
        check_local_registration_checkout(workspace, cwd, repo_keys(cx).as_deref())?;
        Ok(workspace)
    }

    /// Add registration authority without changing the existing operator,
    /// Preview or app-owned descriptor paths when there is no agent link.
    #[cfg(test)]
    fn agent_provenance_required(&self, uid: &str, cx: &App) -> bool {
        self.agent.targets.contains_key(uid)
            || delivery::is_agent_pane(uid, cx)
            || (self.agent.commands.is_some()
                && self
                    .host
                    .require_issued_caller(Some(uid), "caller")
                    .is_err())
    }

    #[cfg(test)]
    fn caller_admission(
        &self,
        uid: &str,
        expected: Option<u64>,
        cx: &App,
    ) -> std::result::Result<u64, String> {
        if self.is_shut_down() {
            return Err("GitTerm task host is shutting down".into());
        }
        let app_caller = open_chats(cx).iter().any(|chat| chat.session_uid == uid)
            || self.live_terminal_caller(uid).is_some();
        if self.agent_provenance_required(uid, cx)
            && !app_caller
            && self.agent_caller(uid, cx).is_none()
        {
            return Err("caller is not an open pane or a ready registered agent chat".into());
        }
        let generation = if !app_caller && self.agent.targets.contains_key(uid) {
            self.agent.generation
        } else {
            0
        };
        if expected.is_some_and(|expected| expected != generation) {
            return Err("caller authorization changed while the browser request was queued".into());
        }
        Ok(generation)
    }

    /// Both pane and registry callers use the same admission snapshots.
    pub(super) fn caller_chats(&self, cx: &App) -> Vec<OpenChat> {
        let mut chats = open_chats(cx);
        if self.agent.linked() {
            let app_chats: HashSet<_> = chats.iter().map(|chat| &chat.session_uid).collect();
            let terminals: HashSet<_> = self
                .terminal_callers
                .iter()
                .map(|caller| &caller.target.session_uid)
                .filter(|uid| {
                    self.host
                        .require_issued_caller(Some(uid), "Terminal")
                        .is_ok()
                })
                .collect();
            let registered = with_acp_workspaces(cx, |workspaces| {
                let acp = self
                    .agent
                    .registrations
                    .iter()
                    .any(|(uid, r)| {
                        r.admitted && self.agent.identities.get(uid).is_some_and(is_acp)
                    })
                    .then(|| SavedAcpTabs::new(workspaces));
                self.agent
                    .registrations
                    .values()
                    .filter(|r| {
                        let uid = &r.chat.session_uid;
                        !app_chats.contains(uid)
                            && !terminals.contains(uid)
                            && self
                                .registration_workspace(r, workspaces, acp.as_ref(), cx)
                                .is_ok()
                    })
                    .map(|r| r.chat.clone())
                    .collect::<Vec<_>>()
            });
            chats.extend(registered);
        }
        chats
    }

    pub(super) fn agent_caller(
        &self,
        uid: &str,
        cx: &App,
    ) -> Option<gitterm_core::delegation_state::Caller> {
        if !self.agent.linked() || self.app_caller_conflicts(uid, cx) {
            return None;
        }
        let r = self.agent.registrations.get(uid)?;
        with_acp_workspaces(cx, |workspaces| {
            let acp = self
                .agent
                .identities
                .get(uid)
                .is_some_and(is_acp)
                .then(|| SavedAcpTabs::new(workspaces));
            let workspace = self
                .registration_workspace(r, workspaces, acp.as_ref(), cx)
                .ok()?;
            if !workspace.active {
                return None;
            }
            let home = PathBuf::from(&workspace.dir);
            Some(gitterm_core::delegation_state::Caller {
                tab: gitterm_core::delegations::CallerTab {
                    session_uid: uid.into(),
                    chat_session_id: r.chat.conversation.clone(),
                    workspace: workspace.name.clone(),
                    cwd: r.chat.cwd.clone(),
                    remote: false,
                    home: home.clone(),
                    repos: workspace.repos.iter().map(PathBuf::from).collect(),
                },
                target: r.chat.session_state().target,
                workspace_uid: crate::layout::stable_path_hash(&home),
                local_root: Some(home),
            })
        })
    }

    fn registration_workspace<'a>(
        &self,
        registration: &Registered,
        workspaces: &'a [gitterm_core::workspace_config::WorkspaceConfig],
        acp: Option<&SavedAcpTabs<'_>>,
        cx: &'a App,
    ) -> Result<&'a gitterm_core::workspace_config::WorkspaceConfig, String> {
        if !registration.admitted {
            return Err("Agent registration is awaiting its ordered workspace check".into());
        }
        let uid = &registration.chat.session_uid;
        let identity = self
            .agent
            .identities
            .get(uid)
            .ok_or("Missing agent registration identity")?;
        if is_acp(identity) {
            let row = acp
                .ok_or("Missing ACP workspace catalog")?
                .registration_workspace(
                    &AcpRegistration {
                        recipient: identity.clone(),
                        binding: registration.acp_binding.clone(),
                    },
                    repo_keys(cx).as_deref(),
                )?;
            Ok(&workspaces[row])
        } else {
            self.registered_legacy_workspace(&registration.workspace, &registration.chat.cwd, cx)
        }
    }

    fn app_caller_conflicts(&self, uid: &str, cx: &App) -> bool {
        cx.try_global::<crate::work_sidebar::IcedWorkSource>()
            .and_then(|source| source.owner.upgrade())
            .and_then(|owner| owner.read(cx).chats.get(uid))
            .is_some_and(|pane| !pane.read(cx).is_agent_hosted())
            || self.live_terminal_caller(uid).is_some()
    }

    pub(super) fn agent_delivery_target(&self, uid: &str) -> Option<usize> {
        self.agent.targets.get(uid).copied()
    }

    #[cfg(test)]
    pub(crate) fn test_before_acp_retry(
        &mut self,
        event: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
    ) {
        self.agent.before_acp_retry = Some(Box::new(event));
    }

    #[cfg(test)]
    pub(crate) fn test_fail_acp_presentation(&mut self) {
        self.agent.fail_acp_presentation = true;
    }

    #[cfg(test)]
    pub(crate) fn test_repair_acp_adoption(&mut self, repair: impl FnOnce() + 'static) {
        self.agent.on_failed_acp_adoption = Some(Box::new(repair));
    }

    #[cfg(test)]
    pub(crate) fn test_acp_adoption_attempts(&self) -> usize {
        self.agent.adoption_attempts
    }

    #[cfg(test)]
    pub(crate) fn test_agent_conversation(&self, uid: &str) -> Option<String> {
        self.agent.registrations.get(uid)?.chat.conversation.clone()
    }

    #[cfg(test)]
    pub(crate) fn test_defer_acp_checkout(&mut self, uid: &str) {
        assert!(self.agent.pending_acp.remove(uid));
        self.agent.deferred_acp.insert(uid.into());
    }

    #[cfg(test)]
    pub(crate) fn test_acp_checkout_keys_arrived_during_adoption(&mut self) {
        assert!(self.agent.adopting_acp);
        self.agent.repo_keys_epoch += 1;
    }
}

#[cfg(test)]
impl TaskHostOwner {
    pub(crate) fn test_caller_chat_count(&self, cx: &App) -> usize {
        self.caller_chats(cx).len()
    }

    pub(crate) fn test_caller_admission(
        &self,
        uid: &str,
        expected: Option<u64>,
        cx: &App,
    ) -> std::result::Result<u64, String> {
        self.caller_admission(uid, expected, cx)
    }

    pub(crate) fn test_replace_agent_link(
        &mut self,
        link: Arc<dyn LocalAgentLink>,
        cx: &mut Context<Self>,
    ) {
        self._agent_link = None;
        self.agent_disconnected(cx);
        self._agent_link = self.start_agent_link(link, cx);
    }
}

fn is_acp(identity: &AgentDeliveryRecipient) -> bool {
    identity.agent_chat_id.strip_prefix("acp-") == Some(identity.session_uid.as_str())
}

fn repo_keys(cx: &App) -> Option<Arc<gitterm_core::desktop_store::RepoKeys>> {
    cx.try_global::<crate::workspace_config::LiveWorkspaces>()
        .and_then(|store| store.0.repo_keys())
}

fn with_acp_workspaces<R>(
    cx: &App,
    f: impl FnOnce(&[gitterm_core::workspace_config::WorkspaceConfig]) -> R,
) -> R {
    if let Some(store) = cx.try_global::<crate::workspace_config::LiveWorkspaces>()
        && store.0.watch_catalog().is_some()
    {
        let published = store.0.latest_catalog();
        return f(published
            .as_ref()
            .map_or(&[], |file| file.workspaces.as_slice()));
    }
    f(cx.try_global::<crate::work_sidebar::IcedWorkSource>()
        .map_or(&[], |source| &source.workspaces))
}
