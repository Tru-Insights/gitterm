//! Agent registrations are link-scoped authority; delivery reservations outlive a link.
use super::*;
use crate::local_agent::{Command, Connection, Deliver, Event, Hello, LocalAgentLink};
use gitterm_core::task_host::{DeliveryChat, DeliveryCompletion, DeliveryReceipt, Submission};
use gitterm_core::tasks::{AgentDelivery, AgentDeliveryRecipient};
use std::collections::HashMap;

pub(super) struct Registered {
    chat: OpenChat,
    workspace: String,
    busy: bool,
}

#[derive(Default)]
pub(super) struct AgentHost {
    commands: Option<tokio::sync::mpsc::UnboundedSender<Command>>,
    binding: Option<crate::chat::remote::Binding>,
    ready: bool,
    pub(super) generation: u64,
    pub(super) registrations: HashMap<String, Registered>,
    // Retain target identity across replays, including temporarily absent chats.
    targets: HashMap<String, usize>,
    identities: HashMap<String, AgentDeliveryRecipient>,
    receipts: HashMap<String, DeliveryCompletion>,
    // A fresh draft may need durable agent registration before reserving a receipt.
    pending_opens: HashMap<String, Submission>,
}
impl AgentHost {
    pub(super) fn recover(host: &TaskHost) -> Result<Self> {
        let mut state = Self::default();
        for delivery in host.pending_agent_deliveries() {
            let uid = delivery.recipient.session_uid.clone();
            let mut recipient = delivery.recipient;
            if let Some(old) = state.identities.get(&uid) {
                anyhow::ensure!(
                    old.agent_chat_id == recipient.agent_chat_id
                        && old.workspace == recipient.workspace
                        && old.cwd == recipient.cwd
                        && !matches!((&old.claude_session_id, &recipient.claude_session_id), (Some(old), Some(new)) if old != new),
                    "Conflicting stored agent delivery recipients"
                );
                recipient.claude_session_id = recipient
                    .claude_session_id
                    .or_else(|| old.claude_session_id.clone());
            }
            let next = usize::MAX - state.targets.len();
            state.targets.entry(uid.clone()).or_insert(next);
            state.identities.insert(uid, recipient);
        }
        Ok(state)
    }

    pub(super) fn linked(&self) -> bool {
        self.ready
            && self
                .commands
                .as_ref()
                .is_some_and(|sender| !sender.is_closed())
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

    pub(crate) fn start_agent_link(
        &self,
        link: Arc<dyn LocalAgentLink>,
        cx: &mut Context<Self>,
    ) -> Option<Task<()>> {
        if !self.is_live() || crate::safe_mode::active(cx) {
            return None;
        }
        let servers = self.servers.as_ref()?;
        let task_mcp = servers.task_mcp.as_ref()?;
        let browser = servers.browser.as_ref()?;
        let hello = Hello {
            task_mcp_url: task_mcp.endpoint().into(),
            task_mcp_token: task_mcp.terminal_environment(None)[1].1.clone(),
            browser_mcp_url: browser.endpoint().into(),
            browser_mcp_token: browser.terminal_environment(None)[1].1.clone(),
            app_pid: std::process::id(),
            app_version: SERVER_VERSION.into(),
        };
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
                    let mut poll = IngressPoll::default();
                    let mut deadline =
                        std::pin::pin!(cx.background_executor().timer(Duration::from_secs(15)));
                    loop {
                        // Awaiting this Tokio receiver would let its sender retain
                        // and drop the foreground task's waker on a Tokio thread.
                        let receive = async {
                            loop {
                                match events.try_recv() {
                                    Ok(event) => {
                                        poll.activity();
                                        return Some(event);
                                    }
                                    Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                                        return None;
                                    }
                                    Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                                        let delivery_in_flight = owner
                                            .update(cx, |owner, _| {
                                                !owner.host.pending_agent_deliveries().is_empty()
                                            })
                                            .unwrap_or(false);
                                        let delay = poll.empty_poll(!ready || delivery_in_flight);
                                        cx.background_executor().timer(delay).await;
                                    }
                                }
                            }
                        };
                        let event = if ready {
                            receive.await
                        } else {
                            use std::{future::Future, task::Poll};
                            let mut receive = std::pin::pin!(receive);
                            std::future::poll_fn(|cx| {
                                if let Poll::Ready(event) = receive.as_mut().poll(cx) {
                                    return Poll::Ready(event);
                                }
                                if deadline.as_mut().poll(cx).is_ready() {
                                    return Poll::Ready(None);
                                }
                                Poll::Pending
                            })
                            .await
                        };
                        let Some(event) = event else {
                            break;
                        };
                        let Ok(linked) = owner.update(cx, |owner, cx| {
                            owner.agent_event(generation, event, cx);
                            owner.agent.linked()
                        }) else {
                            return;
                        };
                        ready = linked;
                        if ready {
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
        self.agent.ready = false;
        self.agent.commands = None;
        self.agent.binding = None;
        self.agent.registrations.clear();
        for (_, pending) in std::mem::take(&mut self.agent.pending_opens) {
            self.host.delivery_completed(
                pending.tab_id,
                pending.delivery,
                DeliveryCompletion::Rejected,
            );
        }
        cx.set_global(crate::local_agent::Access(None));
        // Unknown delivery outcomes retain both UUID and core reservation.
    }

    pub(crate) fn agent_event(&mut self, generation: u64, event: Event, cx: &mut Context<Self>) {
        if generation != self.agent.generation
            || !self
                .agent
                .commands
                .as_ref()
                .is_some_and(|sender| !sender.is_closed())
            || self.is_shut_down()
        {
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
            } => {
                let error = if self.app_caller_conflicts(&session_uid, cx) {
                    Some("session_uid conflicts with an open app pane or terminal".to_string())
                } else if !gitterm_core::session::valid_task_host_uid(&session_uid)
                    || agent_chat_id.is_empty()
                {
                    Some("Invalid agent chat identity".to_string())
                } else if self.agent.identities.get(&session_uid).is_some_and(|r| {
                    r.agent_chat_id != agent_chat_id
                        || r.workspace != workspace
                        || r.cwd != cwd
                        || matches!((&r.claude_session_id, &claude_session_id), (Some(old), Some(new)) if old != new)
                }) {
                    Some("session_uid conflicts with an existing registration".to_string())
                } else {
                    self.agent_workspace(&workspace, &cwd, cx).err()
                };
                if let Some(reason) = error {
                    if self.agent.registrations.remove(&session_uid).is_some() {
                        self.host.revoke_caller(&session_uid);
                    }
                    if let Some(pending) = self.agent.pending_opens.remove(&session_uid) {
                        self.host.delivery_completed(
                            pending.tab_id,
                            pending.delivery,
                            DeliveryCompletion::Rejected,
                        );
                    }
                    self.agent.send(Command::Reject {
                        session_uid,
                        reason,
                    });
                    return;
                }
                let next = self
                    .agent
                    .pending_opens
                    .get(&session_uid)
                    .map_or(usize::MAX - self.agent.targets.len(), |pending| {
                        pending.tab_id
                    });
                let tab_id = *self
                    .agent
                    .targets
                    .entry(session_uid.clone())
                    .or_insert(next);
                let claude_session_id = claude_session_id.or_else(|| {
                    self.agent
                        .identities
                        .get(&session_uid)
                        .and_then(|r| r.claude_session_id.clone())
                });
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
                if let Some(recipient) = self.agent.identities.get(&session_uid) {
                    crate::remote_workspaces::adopt_registered(recipient, cx);
                }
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
                    },
                );
                delivery::agent_registered(&session_uid, &agent_chat_id, cx);
                if self.agent.send(Command::Ack {
                    session_uid: session_uid.clone(),
                }) && self.agent.linked()
                {
                    self.host.issue_caller(&session_uid);
                    self.resend_agent_deliveries(cx);
                    if let Some(pending) = self.agent.pending_opens.remove(&session_uid) {
                        self.submit_to_agent(&pending, cx);
                    }
                }
            }
            // Only a mirror consumes agent task descriptors and pane delivery.
            Event::DeliverToPane(delivery) => {
                self.deliver_to_pane(delivery, cx);
                return;
            }
            Event::TaskRecoveryNotice(notice) => {
                if self.notice.as_deref() != Some(&notice) {
                    self.notice = Some(notice.clone());
                    cx.emit(super::TaskNotice(notice));
                }
                return;
            }
            Event::TaskMcp {
                url,
                token,
                browser_url,
                browser_token,
                link_generation,
            } => {
                if let Some(mirror) = &mut self.mirror {
                    let connections =
                        TaskMcpConnection::from_local_owner(url, token).and_then(|task| {
                            BrowserMcpEndpoint::from_local_owner(browser_url, browser_token)
                                .map(|browser| (task, browser))
                        });
                    match connections {
                        Ok((task, browser)) => {
                            self.agent_task_failure = None;
                            mirror.mcp = Some(task);
                            mirror.browser = Some(browser);
                            mirror.link_generation = link_generation;
                        }
                        Err(error) => self.raise(error, cx),
                    }
                }
                return;
            }
            Event::ReplayDone { task_host_error } => {
                if let Some(failure) = super::mirror::startup_failure(&task_host_error) {
                    self.agent_task_failure = Some(failure.clone());
                    self.raise(failure, cx);
                }
                if self.agent.ready {
                    return;
                }
                if !self.agent.send(Command::Ready) {
                    self.agent_disconnected(cx);
                    return;
                }
                self.agent.ready = true;
                for uid in self.agent.registrations.keys() {
                    self.host.issue_caller(uid);
                }
                if self.is_live()
                    && let (Some(binding), Some(commands)) =
                        (&self.agent.binding, &self.agent.commands)
                {
                    cx.set_global(crate::local_agent::Access::linked(
                        binding.clone(),
                        commands,
                    ));
                }
                if self.mirror.is_some() {
                    self.notice = self.agent_task_failure.clone();
                    self.publish_pane_chats(cx);
                }
                self.resend_agent_deliveries(cx);
            }
            Event::Closed { session_uid } => {
                self.agent.registrations.remove(&session_uid);
                self.host.revoke_caller(&session_uid);
                self.agent_delivery_open_failed(&session_uid);
                crate::remote_workspaces::closed_on_host(session_uid, cx);
            }
            Event::Unregistered { session_uid } => {
                self.agent.registrations.remove(&session_uid);
                self.host.revoke_caller(&session_uid);
                // A pending outcome is still unknown. Never free it on unregister.
            }
            Event::State {
                session_uid,
                busy,
                turn_ended,
                rate_limit_json,
                acp_awaiting_input,
                acp_attention,
            } => {
                if let Some(awaiting) = acp_awaiting_input {
                    crate::chat::acp_host_attention(
                        &session_uid,
                        busy,
                        awaiting,
                        acp_attention,
                        cx,
                    );
                }
                if !self.agent.linked() {
                    return;
                }
                let Some(registration) = self.agent.registrations.get_mut(&session_uid) else {
                    return;
                };
                registration.busy = busy;
                let tab_id = registration.chat.tab_id;
                if let Some(json) = rate_limit_json {
                    match serde_json::from_str::<gitterm_core::chat::types::RateLimitReading>(&json)
                    {
                        Ok(reading) => self.observe_claude_rate_limit(&reading, cx),
                        Err(error) => {
                            eprintln!("[local-agent] invalid rate-limit reading: {error}")
                        }
                    }
                }
                if turn_ended {
                    self.chat_turn_ended(tab_id, cx);
                }
            }
            Event::DeliveryResult { id, status, detail } => {
                if !self.agent.linked() {
                    return;
                }
                let completion = match status.as_str() {
                    "delivered" => DeliveryCompletion::Accepted,
                    "failed" => DeliveryCompletion::Rejected,
                    "held" => return,
                    _ => {
                        eprintln!("[local-agent] unknown delivery status {status}");
                        return;
                    }
                };
                if completion == DeliveryCompletion::Rejected {
                    eprintln!("[local-agent] delivery failed: {detail}");
                }
                self.agent.receipts.insert(id, completion);
                self.retry_agent_receipts();
            }
        }
        cx.notify();
    }

    fn agent_workspace<'a>(
        &self,
        name: &str,
        cwd: &Path,
        cx: &'a App,
    ) -> Result<&'a gitterm_core::workspace_config::WorkspaceConfig, String> {
        let workspaces = cx
            .try_global::<crate::work_sidebar::IcedWorkSource>()
            .map_or(&[][..], |source| &source.workspaces[..]);
        let candidates: Vec<_> = workspaces
            .iter()
            .filter(|w| {
                w.name == name
                    && !w.is_legacy_remote()
                    && crate::workspace_config::workspace_remote_id(w).is_none()
            })
            .collect();
        if candidates.len() != 1 {
            return Err("Agent chat must name one current local workspace".into());
        }
        let workspace = candidates[0];
        let cwd = cwd
            .canonicalize()
            .map_err(|error| format!("Resolve agent chat cwd {}: {error}", cwd.display()))?;
        let roots = std::iter::once(&workspace.dir).chain(workspace.repos.iter());
        if !roots
            .filter_map(|root| Path::new(root).canonicalize().ok())
            .any(|root| cwd.starts_with(root))
        {
            return Err("Agent chat cwd is outside its registered workspace".into());
        }
        Ok(workspace)
    }

    /// Add registration authority without changing the existing operator,
    /// Preview or app-owned descriptor paths when there is no agent link.
    pub(super) fn agent_provenance_required(&self, uid: &str, cx: &App) -> bool {
        self.agent.targets.contains_key(uid)
            || delivery::is_agent_pane(uid, cx)
            || (self.agent.commands.is_some()
                && self
                    .host
                    .require_issued_caller(Some(uid), "caller")
                    .is_err())
    }

    pub(super) fn caller_admission(
        &self,
        uid: &str,
        expected: Option<u64>,
        cx: &App,
    ) -> std::result::Result<u64, String> {
        if self.is_shut_down() {
            return Err("GitTerm task host is shutting down".into());
        }
        let app_caller = open_chats(cx).iter().any(|chat| chat.session_uid == uid)
            || self.live_terminal_caller(uid, cx).is_some();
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
            chats.extend(
                self.agent
                    .registrations
                    .values()
                    .filter(|r| {
                        self.agent_workspace(&r.workspace, &r.chat.cwd, cx).is_ok()
                            && !self.app_caller_conflicts(&r.chat.session_uid, cx)
                    })
                    .map(|r| r.chat.clone()),
            );
        }
        chats
    }

    pub(super) fn agent_caller(
        &self,
        uid: &str,
        cx: &App,
    ) -> Option<gitterm_core::delegation_state::Caller> {
        if !self.agent.linked() {
            return None;
        }
        let r = self.agent.registrations.get(uid)?;
        if self.app_caller_conflicts(uid, cx) {
            return None;
        }
        let workspace = self.agent_workspace(&r.workspace, &r.chat.cwd, cx).ok()?;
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
    }

    pub(super) fn delivery_chats(&self, cx: &App) -> Vec<DeliveryChat> {
        let mut chats = delivery::delivery_chats(cx);
        chats.retain(|chat| !self.agent.targets.contains_key(&chat.session_uid));
        // Keep fenced UID sentinels so core cannot fall back to another
        // pane with the same Claude conversation while a link is down.
        for (uid, tab_id) in &self.agent.targets {
            let r = self.agent.registrations.get(uid);
            let authorized = self.agent_caller(uid, cx).is_some();
            chats.push(DeliveryChat {
                tab_id: *tab_id,
                session_uid: uid.clone(),
                chat_session_id: r.and_then(|r| r.chat.conversation.clone()),
                remote: !authorized,
                streaming: !authorized || r.is_some_and(|r| r.busy),
            });
        }
        chats
    }

    fn app_caller_conflicts(&self, uid: &str, cx: &App) -> bool {
        open_chats(cx).iter().any(|chat| chat.session_uid == uid)
            || self.live_terminal_caller(uid, cx).is_some()
    }

    pub(super) fn agent_delivery_target(&self, uid: &str) -> Option<usize> {
        self.agent.targets.get(uid).copied()
    }

    pub(super) fn agent_recipient(&self, tab_id: usize) -> Option<AgentDeliveryRecipient> {
        let (uid, _) = self
            .agent
            .targets
            .iter()
            .find(|(_, target)| **target == tab_id)?;
        self.agent.identities.get(uid).cloned()
    }

    pub(crate) fn submit_to_agent(&mut self, submission: &Submission, cx: &mut App) -> bool {
        let Some(recipient) = self.agent_recipient(submission.tab_id) else {
            return self.register_agent_delivery_target(submission, cx);
        };
        match self.host.reserve_agent_delivery(submission, recipient) {
            Ok(delivery) => self.send_agent_delivery(&delivery, cx),
            Err(error) => {
                eprintln!("[local-agent] reserve delivery before send: {error}");
                self.host.delivery_completed(
                    submission.tab_id,
                    submission.delivery,
                    DeliveryCompletion::Rejected,
                );
            }
        }
        true
    }

    fn register_agent_delivery_target(&mut self, submission: &Submission, cx: &mut App) -> bool {
        // Fixture hooks stand in for the actual write and its receipt.
        #[cfg(test)]
        if self.submit_hook.is_some() {
            return false;
        }
        let Some(pane) = delivery::chat_pane(submission.tab_id, cx) else {
            return false;
        };
        let chat = pane.read(cx);
        if !chat.is_agent_local() {
            return false;
        }
        let uid = chat.target().session_uid;
        if let Some(pending) = self.agent.pending_opens.get(&uid) {
            if pending.delivery != submission.delivery || pending.tab_id != submission.tab_id {
                self.host.delivery_completed(
                    submission.tab_id,
                    submission.delivery,
                    DeliveryCompletion::Rejected,
                );
            }
            return true;
        }
        let result = pane.update(cx, |pane, cx| pane.open_local_agent_for_delivery(cx));
        match result {
            Ok(()) => {
                self.agent.pending_opens.insert(uid, submission.clone());
            }
            Err(error) => {
                pane.update(cx, |pane, cx| {
                    pane.show_notice(format!("Not sent: {error:#}"), cx)
                });
                self.host.delivery_completed(
                    submission.tab_id,
                    submission.delivery,
                    DeliveryCompletion::Rejected,
                );
            }
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn test_pending_agent_open(&self, uid: &str) -> bool {
        self.agent.pending_opens.contains_key(uid)
    }

    pub(crate) fn agent_delivery_open_failed(&mut self, uid: &str) {
        if let Some(pending) = self.agent.pending_opens.remove(uid) {
            self.host.delivery_completed(
                pending.tab_id,
                pending.delivery,
                DeliveryCompletion::Rejected,
            );
        }
    }

    pub(super) fn send_agent_delivery(&self, delivery: &AgentDelivery, cx: &App) {
        let uid = &delivery.recipient.session_uid;
        if self.agent_caller(uid, cx).is_some()
            && self.agent.identities.get(uid).is_some_and(|identity| {
                identity.agent_chat_id == delivery.recipient.agent_chat_id
                    && identity.workspace == delivery.recipient.workspace
                    && identity.cwd == delivery.recipient.cwd
                    && !matches!((&identity.claude_session_id, &delivery.recipient.claude_session_id),
                        (Some(current), Some(reserved)) if current != reserved)
            })
        {
            self.agent.send(Command::Deliver(Deliver { id: delivery.id.clone(),
                session_uid: uid.clone(), prompt: delivery.prompt.clone() }));
        }
    }

    pub(super) fn retry_agent_receipts(&mut self) {
        for (id, completion) in self.agent.receipts.clone() {
            match self.host.complete_agent_delivery(&id, completion) {
                DeliveryReceipt::SaveFailed(error) => {
                    eprintln!("[local-agent] save delivery receipt: {error}")
                }
                _ => {
                    self.agent.receipts.remove(&id);
                }
            }
        }
    }

    fn resend_agent_deliveries(&self, cx: &App) {
        if self.task_read_only || !self.agent.linked() {
            return;
        }
        for delivery in self.host.pending_agent_deliveries() {
            if !self.agent.receipts.contains_key(&delivery.id) {
                self.send_agent_delivery(&delivery, cx);
            }
        }
    }
}

#[cfg(test)]
impl TaskHostOwner {
    pub(crate) fn test_restart_agent_delivery(
        &mut self,
        sender: TaskControlSender,
        cx: &mut Context<Self>,
    ) {
        self.agent_disconnected(cx);
        let services = self.host.services().clone();
        let store = TaskStore::load(self.host.store().as_ref().unwrap().path()).unwrap();
        self.host = TaskHost::new(
            Some(store),
            services.clone(),
            sender,
            services.state_root(),
            services.state_root(),
        );
        self.agent = AgentHost::recover(&self.host).unwrap();
    }

    pub(crate) fn test_caller_admission(
        &self,
        uid: &str,
        expected: Option<u64>,
        cx: &App,
    ) -> std::result::Result<u64, String> {
        self.caller_admission(uid, expected, cx)
    }

    pub(crate) fn test_agent_limits(&mut self, root: &Path) {
        // Observer persistence must stay in the synthetic writable test root.
        self.iced_config = root.to_path_buf();
        self.plan_limits = Some(gitterm_core::limits::PlanLimitsState::load(root));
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

#[cfg(test)]
impl TaskHostOwner {
    pub(crate) fn test_mirror_event(&mut self, event: Event, cx: &mut Context<Self>) {
        self.agent_event(self.agent.generation, event, cx);
    }
}
