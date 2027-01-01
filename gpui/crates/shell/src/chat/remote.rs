//! Live remote chats use the core supervision and the same single pane receiver.
use super::*;
use gitterm_core::remote::config::RemoteAgentConfig;

#[derive(Clone)]
pub(crate) struct Binding {
    pub agent_local: bool,
    pub tools_workspace: Option<String>,
    pub agent: RemoteAgentConfig,
    pub client: Arc<dyn crate::remote_client::RemoteClient>,
    pub running_chats: crate::remote_client::RunningChats,
}
/// A close must outlive a canceled history load and even the pane itself.
/// The application's shutdown queue owns this lookup, stop, and completion.
pub(super) struct PendingStop {
    remote: Binding,
    session_uid: String,
    close_tab: bool,
    config: gitterm_core::harness::claude::ClaudeSessionConfig,
    chat_id: Option<String>,
    local: Option<crate::local_agent::Start>,
    _claim: Option<Arc<provider::ConversationClaim>>,
}
impl PendingStop {
    pub(super) fn run(self, executor: &tokio::runtime::Runtime) -> Result<()> {
        let id = if let Some(id) = self.chat_id {
            id
        } else if self.close_tab {
            let Some(chat) = self
                .remote
                .client
                .overview_running_chats(&self.remote.agent)
                .map_err(anyhow::Error::msg)
                .context("List original remote chat for close")?
                .into_iter()
                .find(|chat| chat.session_uid == self.session_uid)
            else {
                return Ok(());
            };
            chat.chat_id
        } else {
            // Ordinary Stop keeps its existing resume lookup semantics.
            let id = self
                .config
                .resume
                .as_deref()
                .context("Missing saved remote chat id")?;
            let Some(id) = self
                .remote
                .running_chats
                .lookup(self.remote.client.as_ref(), &self.remote.agent, id)
                .map_err(anyhow::Error::msg)
                .context("List running remote chat for stop")?
            else {
                return Ok(());
            };
            id
        };
        let attached = if let Some(start) = self.local {
            self.remote
                .client
                .local_chat_runtime(&self.remote.agent, self.config, start, Some(id))
        } else {
            self.remote
                .client
                .chat_runtime(&self.remote.agent, self.config, Some(id))
        };
        let (mut session, events) = attached
            .map_err(anyhow::Error::msg)
            .context("Attach remote chat for close")?;
        let sent = session.send(if self.close_tab {
            gitterm_core::chat::types::HarnessCommand::CloseTab
        } else {
            gitterm_core::chat::types::HarnessCommand::Shutdown
        });
        session.request_shutdown();
        let completed = executor.block_on(session.completed());
        drop(events);
        sent.map_err(anyhow::Error::msg)
            .context("Send remote chat Shutdown")?;
        completed
            .map_err(anyhow::Error::msg)
            .context("Reap stopped remote chat")
    }
}
impl ChatPane {
    pub(super) fn stop_restoring_remote(&self) -> Result<()> {
        let close_registered_chat = self.host_delivery_closing
            && self.durable_host_workspace_uid().is_some()
            && (self.agent_chat_id().is_some()
                || (self.is_agent_local() && self.durable_open_saved));
        if (!close_registered_chat && !self.history_loading && self.deferred_history.is_none())
            || self.controller.runtime.is_some()
        {
            return Ok(());
        }
        let Some(remote) = self.remote.clone() else {
            return Ok(());
        };
        let settings = self
            .deferred_live
            .as_ref()
            .map(|launch| launch.settings.borrow().clone())
            .unwrap_or_default();
        let mut config = live_config(self.saved.cwd.clone(), &settings, vec![], false);
        config.resume = self.saved.session_id.clone();
        let local = if remote.agent_local || remote.tools_workspace.is_some() {
            let mut start = crate::local_agent::Start::new(
                remote
                    .tools_workspace
                    .clone()
                    .or_else(|| self.live_tab.as_ref().map(|t| t.workspace_name.clone()))
                    .context("Missing agent workspace for close")?,
                self.target().session_uid,
                &config,
            );
            start.workspace_uid = self.durable_host_workspace_uid().map(str::to_owned);
            Some(start)
        } else {
            None
        };
        self.shutdown
            .sender
            .send(ShutdownCommand::StopRemote(Box::new(PendingStop {
                chat_id: self.agent_chat_id(),
                session_uid: self.target().session_uid,
                close_tab: self.host_delivery_closing,
                local,
                remote,
                config,
                _claim: self.live_claim.clone(),
            })))
            .map_err(|_| anyhow::anyhow!("Remote chat shutdown queue stopped"))
    }
    pub(crate) fn bind_remote(&mut self, binding: Option<Binding>, cx: &mut Context<Self>) {
        self.controller.remote = binding.is_some();
        let agent_local = binding.as_ref().is_some_and(|binding| binding.agent_local);
        let mirror = binding
            .as_ref()
            .is_some_and(|binding| binding.tools_workspace.is_some());
        self.remote = binding;
        if (agent_local || mirror) && self.saved.session_id.is_none() {
            // The local-agent contract uses an app-minted UUID as MCP caller.
            // Restores replace this with their persisted identity below.
            let uid = uuid::Uuid::new_v4().to_string();
            self.controller.target.session_uid = uid.clone();
            self.saved.uid = uid.clone();
            self.controller.source = self
                .controller
                .adapter
                .begin_runtime(self.controller.target.clone());
            if let Some(launch) = &mut self.deferred_live {
                launch.caller = uid.clone();
            }
            if let Some(tab) = &mut self.live_tab {
                tab.tab.session_uid = Some(uid);
            }
        }
        if self.remote.is_some() {
            if self.saved.session_id.is_some() || self.agent_chat_id().is_some() {
                self.defaults_loading = false;
            }
            let loading = self.defaults_loading;
            self.view.update(cx, |view, cx| {
                view.enable_live_permissions(cx);
                if !loading {
                    view.set_read_only(None, cx);
                }
            });
        }
    }
    pub(crate) fn observe_remote_tab(
        &mut self,
        observed: &gitterm_core::workspace_config::WorkspaceTabConfig,
        cx: &mut Context<Self>,
    ) {
        if !self.is_agent_local()
            && let Some(id) = observed.extra.get(crate::local_agent::CHAT_ID)
        {
            if let Some(live) = &mut self.live_tab {
                live.tab
                    .extra
                    .insert(crate::local_agent::CHAT_ID.into(), id.clone());
                live.tab.extra.remove("agent_chat_ended");
            }
            return;
        }
        if self.is_agent_local()
            || observed
                .extra
                .get("agent_chat_ended")
                .and_then(|v| v.as_bool())
                != Some(true)
        {
            return;
        }
        let Some(live) = &mut self.live_tab else {
            return;
        };
        if live
            .tab
            .extra
            .get("agent_chat_ended")
            .and_then(|v| v.as_bool())
            == Some(true)
            && !live.tab.extra.contains_key(crate::local_agent::CHAT_ID)
        {
            return;
        }
        live.tab.extra.remove(crate::local_agent::CHAT_ID);
        live.tab
            .extra
            .insert("agent_chat_ended".into(), true.into());
        self.cancel_saved_history_retry();
        self._history_load = None;
        self.history_loading = false;
        self.detach_remote_runtime();
        self.shutdown_runtime(cx);
        if self.saved.session_id.is_some() {
            self.deferred_history = Some(self.controller.config.clone());
        }
        self.show_notice("Chat ended on the host".into(), cx);
    }
    pub(crate) fn agent_chat_id(&self) -> Option<String> {
        self.live_tab
            .as_ref()?
            .tab
            .extra
            .get(crate::local_agent::CHAT_ID)?
            .as_str()
            .map(str::to_owned)
    }
    pub(crate) fn agent_registered(&mut self, id: &str, cx: &mut Context<Self>) {
        let local = self.is_agent_local();
        if !local && self.durable_host_workspace_uid().is_none() {
            return;
        }
        if self.agent_chat_id().as_deref() == Some(id) {
            return;
        }
        if let Some(tab) = &mut self.live_tab {
            if !local
                && let Some(owner) = cx
                    .try_global::<crate::work_sidebar::IcedWorkSource>()
                    .and_then(|source| source.owner.upgrade())
            {
                // This handle is saved without the workspace editor's pending flag.
                owner.read(cx).invalidate_workspace_chat_reads();
            }
            tab.tab.extra.remove("agent_chat_ended");
            tab.tab
                .extra
                .insert(crate::local_agent::CHAT_ID.into(), id.into());
            if !matches!(
                self.controller.config.backend(),
                gitterm_core::chat::types::AgentBackend::Acp(_)
            ) && let Err(error) = self.persist_live_tab(cx)
            {
                self.show_notice(format!("Save agent chat identity: {error:#}"), cx);
            }
        }
    }
    pub(super) fn claim_provider(
        &self,
        claim: &provider::ConversationClaim,
        id: &str,
    ) -> Result<()> {
        match &self.remote {
            Some(remote) if !remote.agent_local => claim.remote_provider_id(&remote.agent.id, id),
            _ => match self.controller.config.backend() {
                gitterm_core::chat::types::AgentBackend::Acp(agent) => claim.acp_id(agent, id),
                _ => claim.provider_id(id),
            },
        }
    }
    pub(super) fn durable_host_workspace_uid(&self) -> Option<&str> {
        self.live_tab
            .as_ref()?
            .tab
            .extra
            .get(crate::local_agent::HOST_WORKSPACE_UID)?
            .as_str()
    }

    pub(crate) fn save_durable_open(&mut self, cx: &mut Context<Self>) -> Result<()> {
        if (!self.is_agent_local() && self.durable_host_workspace_uid().is_none())
            || self.defaults_loading
            || self.durable_open_saved
            || self.durable_open_save.is_some()
        {
            return Ok(());
        }
        let tab = self.live_tab.as_ref().context("Missing saved Claude tab")?;
        let store = &cx
            .try_global::<crate::workspace_config::LiveWorkspaces>()
            .context("Workspace save service unavailable")?
            .0;
        let pending = tab.submit_durable_open(store);
        let caller = self.saved.uid.clone();
        self.durable_open_save = Some(cx.spawn(async move |pane, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { pending.wait() })
                .await;
            let _ = pane.update(cx, |pane, cx| {
                if pane.saved.uid == caller {
                    pane.durable_open_save = None;
                    match result.and_then(|uid| {
                        uid.ok_or_else(|| {
                            "Claude tab is missing from the committed workspace".into()
                        })
                    }) {
                        Ok(uid) => {
                            if let Some(tab) = pane.live_tab.as_mut() {
                                tab.tab.extra.insert(
                                    crate::local_agent::HOST_WORKSPACE_UID.into(),
                                    uid.into(),
                                );
                            }
                            pane.durable_open_saved = true;
                            if std::mem::take(&mut pane.attach_after_save) {
                                pane.attach_running_remote(cx);
                            }
                            if let Some((intent, source)) = pane.send_after_save.take()
                                && let gitterm_gpui_chat::adapter::ReceiptState::Rejected(reason) =
                                    pane.dispatch_from(intent, source, None, cx).state
                            {
                                pane.failed_agent_open = Some(reason);
                                cx.notify();
                            }
                        }
                        Err(error) => {
                            let reason = format!("Save Claude tab: {error}");
                            if pane.send_after_save.take().is_some() {
                                pane.failed_agent_open = Some(reason);
                                cx.notify();
                            } else {
                                pane.show_notice(reason, cx);
                            }
                        }
                    }
                }
            });
        }));
        Ok(())
    }

    pub(super) fn launch_remote(
        &mut self,
        attach: Option<String>,
        host: Option<&crate::task_host::TaskHostOwner>,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        // Selection/Ready can attach while saved history is loading. Its
        // completion must keep that receiver, whose supervisor owns reconnects.
        if self.controller.runtime.is_some() {
            return Ok(());
        }
        let launch = self
            .deferred_live
            .as_ref()
            .context("Live launch policy missing")?;
        anyhow::ensure!(!launch.services.is_preview(), "Remote chats require Live");
        let remote = self.remote.as_ref().context("Remote chat has no machine")?;
        let settings = launch.settings.borrow().clone();
        let durable = self.durable_host_workspace_uid().is_some();
        if durable {
            anyhow::ensure!(self.durable_open_saved, "Claude tab is still being saved");
        }
        let workspace = self.live_tab.as_ref().filter(|_| !durable).and_then(|tab| {
            cx.try_global::<crate::work_sidebar::IcedWorkSource>()
                .and_then(|source| source.owner.upgrade())
                .and_then(|owner| {
                    owner
                        .read(cx)
                        .iced_catalog()?
                        .workspaces()
                        .iter()
                        .find(|workspace| {
                            workspace.name == tab.workspace_name
                                && workspace.dir == tab.workspace_dir
                        })
                        .cloned()
                })
        });
        // These paths belong to the remote. No local cwd validation, provider
        // probing, task/browser MCP descriptors or snapshot recorder crosses machines.
        let mut config = live_config(
            self.saved.cwd.clone(),
            &settings,
            if !durable && remote.agent_local && attach.is_none() {
                live_mcp_servers(&launch.services, &launch.caller, host, false, cx)?
            } else {
                vec![]
            },
            workspace.as_ref().is_some_and(|w| w.claude_in_chrome),
        );
        config.resume = self.saved.session_id.clone();
        // Stage 9 row R1: Claude launches on older remote Macs seed shared guidelines.
        if !durable && attach.is_none() && (remote.agent_local || remote.tools_workspace.is_none())
        {
            use gitterm_core::guidelines;
            let instructions = guidelines::for_launch(
                launch.services.state_root(),
                &config.cwd,
                workspace.as_ref().is_some_and(|w| w.guidelines_off),
                guidelines::InstructionFile::Unknown,
            );
            config.guidelines_content = instructions.as_ref().map(|g| g.text.clone());
            // Core's wire config reads the shared guideline file, as Iced does.
            config.guidelines_file = instructions.map(|g| g.path);
        }
        let claim = match &self.live_claim {
            Some(claim) => claim.clone(),
            None => Arc::new(provider::ConversationClaim::claim(
                &launch.services,
                &launch.caller,
            )?),
        };
        if let Some(id) = &config.resume {
            self.claim_provider(&claim, id)?;
        }
        if attach.is_none()
            && self.agent_chat_id().is_none()
            && let Some(live) = &mut self.live_tab
        {
            live.tab.extra.remove("agent_chat_ended");
        }
        let mut local = crate::local_agent::Start::new(
            self.live_tab
                .as_ref()
                .map(|tab| tab.workspace_name.clone())
                .unwrap_or_default(),
            self.controller.target.session_uid.clone(),
            &config,
        );
        local.workspace_uid = self.durable_host_workspace_uid().map(str::to_owned);
        if let Some(host_workspace) = &remote.tools_workspace {
            local.workspace = host_workspace.clone();
        }
        let (session, mut events) = if local.workspace_uid.is_some() {
            remote.client.local_chat_runtime(
                &remote.agent,
                config,
                local,
                attach.or_else(|| self.agent_chat_id()),
            )
        } else if remote.agent_local || remote.tools_workspace.is_some() {
            let saved_id = self.agent_chat_id();
            let attach = attach.or(saved_id);
            anyhow::ensure!(
                attach.is_some() || self.saved.session_id.is_some() || self.live_claim.is_none(),
                "Saved agent chat has no attach identity"
            );
            remote
                .client
                .local_chat_runtime(&remote.agent, config, local, attach)
        } else {
            remote.client.chat_runtime(
                &remote.agent,
                config,
                attach.or_else(|| self.agent_chat_id()),
            )
        }
        .map_err(anyhow::Error::msg)?;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        cx.background_executor()
            .spawn(async move {
                while let Some(event) = events.recv().await {
                    if tx.send(RuntimeEvent::Harness(event)).is_err() {
                        break;
                    }
                }
            })
            .detach();
        self.live_claim = Some(claim.clone());
        self.controller.seed_launch(&settings);
        self.attach_runtime(
            OwnedRuntime {
                session,
                #[cfg(test)]
                _lease: None,
                _conversation: Some(claim),
                #[cfg(unix)]
                _preview_agent: None,
            },
            rx,
            cx,
        );
        Ok(())
    }

    pub(super) fn attach_running_remote(&mut self, cx: &mut Context<Self>) {
        if self.controller.runtime.is_some() || self.deferred_live.is_none() {
            return;
        }
        if self.durable_host_workspace_uid().is_some() && !self.durable_open_saved {
            self.attach_after_save = true;
            if let Err(error) = self.save_durable_open(cx) {
                self.show_notice(format!("Save Claude tab: {error:#}"), cx);
            }
            return;
        }
        // History and the workspace receipt can both outlive their link.
        // Resolve access again before the first attach.
        let access = if self.is_agent_local() {
            match crate::local_agent::ready_access(cx) {
                Some(access) => {
                    self.remote = Some(access.binding.clone());
                    self.controller.remote = true;
                    Some(access.clone())
                }
                None if cx.try_global::<crate::local_agent::Access>().is_some() => return,
                None => None,
            }
        } else {
            None
        };
        let Some(remote) = self.remote.clone() else {
            return;
        };
        if remote.agent_local || self.agent_chat_id().is_some() {
            match (self.agent_chat_id(), self.saved.session_id.as_ref()) {
                (id @ Some(_), _) | (id @ None, Some(_)) => {
                    if let Err(error) = self.launch_remote(id, None, cx) {
                        self.saved_local_open = access.map(SavedLocalOpen::Failed);
                        self.resume_failed(format!("Attach local agent chat: {error:#}"), cx);
                    } else {
                        self.saved_local_open = access.map(SavedLocalOpen::Attaching);
                    }
                }
                (None, None) => {
                    self.resume_failed("Saved agent chat has no attach identity".into(), cx)
                }
            }
            return;
        }
        let Some(id) = self.saved.session_id.clone() else {
            return;
        };
        let source = self.controller.source.clone();
        cx.spawn(async move |pane, cx| {
            let running = cx
                .background_executor()
                .spawn(async move {
                    remote
                        .running_chats
                        .lookup(remote.client.as_ref(), &remote.agent, &id)
                })
                .await;
            _ = pane.update(cx, |pane, cx| {
                if pane.controller.source != source
                    || pane.deferred_live.is_none()
                    || pane.controller.runtime.is_some()
                {
                    return;
                }
                match running {
                    Ok(Some(id)) => {
                        if let Err(error) = pane.launch_remote(Some(id), None, cx) {
                            pane.resume_failed(format!("Attach remote chat: {error:#}"), cx);
                        }
                    }
                    Err(error) => pane.view.update(cx, |view, cx| {
                        view.set_status_error(format!("List running remote chats: {error}"), cx)
                    }),
                    _ => {}
                }
            });
        })
        .detach();
    }

    /// History precedes the first attach, including redelivered pending requests.
    /// Gap repair uses core's history tickets to buffer live events during reload.
    pub(super) fn reload_remote_history(&mut self, attach_running: bool, cx: &mut Context<Self>) {
        let Some(remote) = self.remote.clone() else {
            return;
        };
        if !attach_running {
            if self.saved.session_id.is_none() {
                return;
            }
            self.cancel_saved_history_retry();
            self.pending.clear();
            self.pending.push(self.controller.adapter.reset_history());
        }
        let Some((ticket, id)) = self.controller.adapter.begin_history(
            self.controller.target.clone(),
            self.controller.config.clone(),
        ) else {
            return;
        };
        self.history_loading = true;
        let agent_id = self.agent_chat_id();
        let load = cx.background_executor().spawn(async move {
            let events = remote.client.chat_history_replay(&remote.agent, &id, &[])?;
            let running = if attach_running && (remote.agent_local || agent_id.is_some()) {
                Ok(agent_id)
            } else if attach_running {
                remote
                    .running_chats
                    .lookup(remote.client.as_ref(), &remote.agent, &id)
            } else {
                Ok(None)
            };
            Ok::<_, String>((events, running))
        });
        self._history_load = Some(cx.spawn(async move |pane, cx| {
            let result = load.await;
            let _ = pane.update(cx, |pane, cx| {
                pane.history_loading = false;
                let (history, running) = match result {
                    Ok((events, running)) => (Ok(events), running),
                    Err(error) => (Err(error), Ok(None)),
                };
                match pane.controller.adapter.complete_history_replay(
                    &ticket,
                    &pane.controller.target,
                    gitterm_core::chat::types::AgentBackend::Claude,
                    history,
                ) {
                    Ok(Some(update)) => {
                        pane.pending.push(update);
                        pane.view
                            .update(cx, |view, cx| view.set_read_only(None, cx));
                        pane.changed(cx);
                        match running {
                            Ok(Some(id)) if pane.controller.runtime.is_none() => {
                                if let Err(error) = pane.launch_remote(Some(id), None, cx) {
                                    pane.resume_failed(
                                        format!("Attach remote chat: {error:#}"),
                                        cx,
                                    );
                                }
                            }
                            Err(error) => pane.view.update(cx, |view, cx| {
                                view.set_status_error(
                                    format!("List running remote chats: {error}"),
                                    cx,
                                )
                            }),
                            _ => {}
                        }
                    }
                    Ok(None) => {}
                    Err(error) => pane.resume_failed(error, cx),
                }
            });
        }));
    }
}
