//! Agent registrations are link-scoped authority; delivery reservations outlive a link.
use super::*;
use crate::local_agent::{Command, Connection, Deliver, Event, Hello, LocalAgentLink};
use gitterm_core::task_host::{DeliveryChat, DeliveryCompletion, DeliveryReceipt, Submission};
use std::collections::HashMap;

pub(super) struct Registered {
    chat: OpenChat,
    workspace: String,
    agent_chat_id: String,
    busy: bool,
}

#[derive(Default)]
pub(super) struct AgentHost {
    commands: Option<tokio::sync::mpsc::UnboundedSender<Command>>,
    binding: Option<crate::chat::remote::Binding>,
    ready: bool,
    generation: u64,
    pub(super) registrations: HashMap<String, Registered>,
    // Retain target identity across replays, including temporarily absent chats.
    targets: HashMap<String, usize>,
    pending: HashMap<String, (Deliver, Submission)>,
}
impl AgentHost {
    fn linked(&self) -> bool {
        self.ready
            && self
                .commands
                .as_ref()
                .is_some_and(|sender| !sender.is_closed())
    }
    fn send(&self, command: Command) -> bool {
        self.commands
            .as_ref()
            .is_some_and(|sender| sender.send(command).is_ok())
    }
}

impl TaskHostOwner {
    pub(crate) fn start_agent_link(
        &self,
        link: Arc<dyn LocalAgentLink>,
        cx: &mut Context<Self>,
    ) -> Option<Task<()>> {
        if !self.is_live() || crate::safe_mode::active(cx) {
            return None;
        }
        let servers = self.servers.as_ref()?;
        let hello = Hello {
            task_mcp_url: servers.task_mcp.endpoint().into(),
            task_mcp_token: servers.task_mcp.terminal_environment(None)[1].1.clone(),
            browser_mcp_url: servers.browser.endpoint().into(),
            browser_mcp_token: servers.browser.terminal_environment(None)[1].1.clone(),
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
                    let mut deadline =
                        std::pin::pin!(cx.background_executor().timer(Duration::from_secs(15)));
                    loop {
                        let event = if ready {
                            events.recv().await
                        } else {
                            use std::{future::Future, task::Poll};
                            let mut receive = std::pin::pin!(events.recv());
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
            agent: connection.agent,
            client: connection.client,
            running_chats: Default::default(),
        });
        (self.agent.generation, connection.events)
    }

    pub(crate) fn agent_disconnected(&mut self, cx: &mut Context<Self>) {
        for uid in self.agent.registrations.keys() {
            self.host.revoke_caller(uid);
        }
        self.agent.generation += 1;
        self.agent.ready = false;
        self.agent.commands = None;
        self.agent.binding = None;
        self.agent.registrations.clear();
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
            Event::Registered {
                session_uid,
                agent_chat_id,
                claude_session_id,
                workspace,
                cwd,
            } => {
                let error = if open_chats(cx)
                    .iter()
                    .any(|chat| chat.session_uid == session_uid)
                {
                    Some("session_uid conflicts with an open app pane".to_string())
                } else if uuid::Uuid::parse_str(&session_uid).is_err() || agent_chat_id.is_empty() {
                    Some("Invalid agent chat identity".to_string())
                } else if self.agent.registrations.get(&session_uid).is_some_and(|r| {
                    r.agent_chat_id != agent_chat_id
                        || r.workspace != workspace
                        || r.chat.cwd != cwd
                        || matches!((&r.chat.conversation, &claude_session_id), (Some(old), Some(new)) if old != new)
                }) {
                    Some("session_uid conflicts with an existing registration".to_string())
                } else {
                    self.agent_workspace(&workspace, &cwd, cx).err()
                };
                if let Some(reason) = error {
                    if self.agent.registrations.remove(&session_uid).is_some() {
                        self.host.revoke_caller(&session_uid);
                    }
                    self.agent.send(Command::Reject {
                        session_uid,
                        reason,
                    });
                    return;
                }
                let next = usize::MAX - self.agent.targets.len();
                let tab_id = *self
                    .agent
                    .targets
                    .entry(session_uid.clone())
                    .or_insert(next);
                let claude_session_id = claude_session_id.or_else(|| {
                    self.agent
                        .registrations
                        .get(&session_uid)
                        .and_then(|r| r.chat.conversation.clone())
                });
                let busy = self
                    .agent
                    .registrations
                    .get(&session_uid)
                    .is_some_and(|r| r.busy);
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
                        agent_chat_id: agent_chat_id.clone(),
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
                }
            }
            Event::ReplayDone => {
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
                if let (Some(binding), Some(commands)) = (&self.agent.binding, &self.agent.commands)
                {
                    cx.set_global(crate::local_agent::Access::linked(
                        binding.clone(),
                        commands,
                    ));
                }
                self.resend_agent_deliveries(cx);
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
            } => {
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
                if let Some((_, submission)) = self.agent.pending.remove(&id) {
                    if completion == DeliveryCompletion::Rejected {
                        eprintln!("[local-agent] delivery failed: {detail}");
                    }
                    if let DeliveryReceipt::SaveFailed(error) = self.host.delivery_completed(
                        submission.tab_id,
                        submission.delivery,
                        completion,
                    ) {
                        eprintln!("[local-agent] save delivery receipt: {error}");
                    }
                }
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
                            && !chats_conflict(&r.chat.session_uid, cx)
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
        if chats_conflict(uid, cx) {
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

    pub(super) fn agent_delivery_target(&self, uid: &str) -> Option<usize> {
        self.agent.targets.get(uid).copied()
    }

    pub(super) fn submit_to_agent(&mut self, submission: &Submission, cx: &App) -> bool {
        let Some((uid, _)) = self
            .agent
            .targets
            .iter()
            .find(|(_, tab_id)| **tab_id == submission.tab_id)
        else {
            return false;
        };
        let authorized = self.agent_caller(uid, cx).is_some();
        let deliver = Deliver {
            id: uuid::Uuid::new_v4().to_string(),
            session_uid: uid.clone(),
            prompt: submission.batch.message.clone(),
        };
        self.agent
            .pending
            .insert(deliver.id.clone(), (deliver.clone(), submission.clone()));
        if authorized {
            self.agent.send(Command::Deliver(deliver));
        }
        true
    }

    fn resend_agent_deliveries(&self, cx: &App) {
        if !self.agent.linked() {
            return;
        }
        for (deliver, _) in self.agent.pending.values() {
            if self.agent_caller(&deliver.session_uid, cx).is_some() {
                self.agent.send(Command::Deliver(deliver.clone()));
            }
        }
    }
}

fn chats_conflict(uid: &str, cx: &App) -> bool {
    open_chats(cx).iter().any(|chat| chat.session_uid == uid)
}

#[cfg(test)]
impl TaskHostOwner {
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
