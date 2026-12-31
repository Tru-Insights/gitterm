//! ACP chat presentation and the owning agent connection.
use super::*;
use gitterm_core::{
    chat::types::{AgentBackend, AgentBackendConfig},
    harness::{acp_launch, remote_chat::RemoteAcpChatStart},
};

#[cfg(test)]
#[derive(Default)]
struct AttentionPanes(
    std::cell::RefCell<std::collections::HashMap<String, gpui::WeakEntity<ChatPane>>>,
);
#[cfg(test)]
impl gpui::Global for AttentionPanes {}

#[cfg(test)]
pub(crate) fn host_attention(
    uid: &str,
    busy: bool,
    awaiting: bool,
    attention: Option<gitterm_core::attention::AttentionReason>,
    cx: &mut gpui::App,
) {
    let pane = cx.try_global::<AttentionPanes>().and_then(|panes| {
        panes
            .0
            .borrow()
            .get(uid)
            .and_then(gpui::WeakEntity::upgrade)
    });
    if let Some(pane) = pane {
        pane.update(cx, |pane, cx| {
            if pane.notification_attention.acp_state(
                busy,
                awaiting,
                attention,
                !*pane.acp_visible.borrow(),
            ) {
                cx.notify();
            }
        });
    }
}

pub(crate) const OWNER_WORKSPACE_UID: &str = "acp_owner_workspace_uid";

impl ChatPane {
    pub(crate) fn backend_label(&self) -> String {
        match self.controller.config.backend() {
            AgentBackend::Claude => "Claude".into(),
            AgentBackend::Acp(agent) => agent.label().into(),
            AgentBackend::Pi => "pi".into(),
        }
    }
    pub(super) fn receive_acp_event(
        &mut self,
        event: &RuntimeEvent,
        cx: &mut Context<Self>,
    ) -> bool {
        if !matches!(self.controller.config.backend(), AgentBackend::Acp(_)) {
            return false;
        }
        match event {
            RuntimeEvent::Harness(HarnessEvent::ReadOnly { reason }) => {
                self.awaiting_resume = false;
                if self.acp_read_only.as_ref() != Some(reason) {
                    self.acp_read_only = Some(reason.clone());
                    self.view
                        .update(cx, |view, cx| view.set_read_only(Some(reason.clone()), cx));
                    cx.notify();
                }
                return true;
            }
            RuntimeEvent::Harness(HarnessEvent::Error(error)) if !self.controller.ready => {
                self.resume_error = Some(error.clone())
            }
            RuntimeEvent::Harness(HarnessEvent::Ready { session_id, .. }) => {
                if self.acp_read_only.take().is_some() {
                    self.view
                        .update(cx, |view, cx| view.set_read_only(None, cx));
                }
                if self.history_loading {
                    let source = self.controller.source.clone();
                    if let Some(update) = self.controller.apply_acp_history(
                        &source,
                        vec![],
                        &self.history_delegations(cx),
                    ) {
                        self.pending.push(update);
                    }
                    self.history_loading = false;
                }
                self.resume_error = None;
                self.awaiting_resume = false;
                if let Some(id) = session_id {
                    self.controller.adapter.bind_session(Some(id.clone()));
                    if let Err(error) = self.confirm_provider_id(id, cx) {
                        self.shutdown_runtime(cx);
                        self.resume_failed(format!("Cannot resume ACP: {error:#}"), cx);
                        return true;
                    }
                }
            }
            RuntimeEvent::Harness(HarnessEvent::HistoryReplayed { .. }) => {
                self.history_loading = false
            }
            _ => {}
        }
        false
    }
    pub(super) fn configure_acp(&mut self, config: AgentBackendConfig, cx: &mut Context<Self>) {
        let AgentBackendConfig::Acp {
            agent,
            model,
            mode,
            effort,
        } = &config
        else {
            return;
        };
        let settings = gitterm_gpui_chat::composer::LaunchSettings {
            model: model.clone(),
            permission_mode: mode.clone().unwrap_or_else(|| agent.default_mode().into()),
            effort: effort.clone(),
        };
        self.defaults_loading = false;
        self.controller.config = config.clone();
        self.controller.seed_launch(&settings);
        if let Some(launch) = &self.deferred_live {
            *launch.settings.borrow_mut() = settings.clone();
        }
        self.view.update(cx, |view, cx| {
            view.set_backend(config.backend(), cx);
            view.set_live_permissions(cx);
            view.set_live_launch_settings(&settings, cx);
            view.set_read_only(config.read_only_note().map(str::to_owned), cx);
        });
    }

    pub(crate) fn load_acp_history(&mut self, cx: &mut Context<Self>) {
        if crate::safe_mode::active(cx)
            || !self.history_loading
            || self.controller.runtime.is_some()
            || self.resume_error.is_some()
            || !matches!(self.controller.config.backend(), AgentBackend::Acp(_))
        {
            return;
        }
        if let Err(error) = self.launch_acp(cx) {
            self.history_loading = false;
            self.acp_open_failed(format!("{error:#}"), cx);
        }
    }

    pub(crate) fn can_reopen_acp_history(&self, cx: &gpui::App) -> bool {
        self.acp_read_only.is_some()
            && self.controller.runtime.is_none()
            && !crate::safe_mode::active(cx)
    }

    pub(crate) fn reopen_acp_history(&mut self, cx: &mut Context<Self>) {
        if !self.can_reopen_acp_history(cx) {
            return;
        }
        // A read-only stream can exit with history already loaded or before
        // replay completes. Retry admission without discarding that history.
        self.resume_error = None;
        self.history_loading = true;
        self.load_acp_history(cx);
    }

    pub(super) fn acp_open_failed(&mut self, error: String, cx: &mut Context<Self>) {
        self.resume_error = Some(error.clone());
        self.view
            .update(cx, |view, cx| view.set_status_error(error, cx));
        cx.notify();
    }

    pub(crate) fn is_live_acp(&self) -> bool {
        self.controller.live
            && matches!(self.controller.config.backend(), AgentBackend::Acp(_))
            && self.controller.config.read_only_note().is_none()
    }

    pub(super) fn stop_acp(&mut self, cx: &gpui::App) -> Result<()> {
        if self.acp_read_only.is_some() {
            self.detach_remote_runtime();
            return Ok(());
        }
        if !self.controller.remote && self.saved.session_id.is_none() {
            return Ok(());
        }
        let binding = acp_binding(cx)?;
        let uid = self.target().session_uid;
        let close_tab = self.host_delivery_closing;
        self.shutdown
            .sender
            .send(ShutdownCommand::StopAcp(Box::new(move || {
                binding.client.stop_acp_chat(&binding.agent, uid, close_tab)
            })))
            .map_err(|_| anyhow::anyhow!("ACP shutdown queue stopped"))?;
        self.detach_remote_runtime();
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn register_acp_attention(&mut self, cx: &mut Context<Self>) {
        let pane = cx.weak_entity();
        self.acp_attention_owner = Some(pane.entity_id());
        cx.default_global::<AttentionPanes>()
            .0
            .borrow_mut()
            .insert(self.controller.target.session_uid.clone(), pane);
    }

    #[cfg(test)]
    pub(super) fn unregister_acp_attention(&mut self, cx: &gpui::App) {
        if let Some(id) = self.acp_attention_owner.take()
            && let Some(panes) = cx.try_global::<AttentionPanes>()
        {
            let uid = &self.controller.target.session_uid;
            let mut panes = panes.0.borrow_mut();
            if panes.get(uid).is_some_and(|pane| pane.entity_id() == id) {
                panes.remove(uid);
            }
        }
    }

    pub(super) fn launch_acp(&mut self, cx: &mut Context<Self>) -> Result<()> {
        let launch = self
            .deferred_live
            .as_ref()
            .context("Live launch policy missing")?;
        anyhow::ensure!(
            !launch.services.is_preview(),
            "ACP requires a live workspace"
        );
        if let Some(reason) = self.controller.config.read_only_note() {
            anyhow::bail!("{reason}");
        }
        let tab = self
            .live_tab
            .as_mut()
            .context("Missing ACP workspace binding")?;
        anyhow::ensure!(
            tab.legacy_session.is_none()
                && matches!(
                    tab.location,
                    None | Some(
                        gitterm_core::remote::config::WorkspaceLocationConfig::Local { .. }
                    )
                ),
            "ACP requires the workspace's local owning agent"
        );
        let binding = acp_binding(cx)?;
        let start = RemoteAcpChatStart {
            catalog_tab_id: None,
            workspace_uid: tab
                .workspace_uid
                .clone()
                .context("ACP workspace has no saved UID")?,
            session_uid: self.controller.target.session_uid.clone(),
            cwd: self
                .saved
                .cwd
                .to_str()
                .context("ACP checkout path must be UTF-8")?
                .to_owned(),
            resume: self.saved.session_id.clone(),
            config: self.controller.config.clone(),
        };
        let claim = match &self.live_claim {
            Some(claim) => claim.clone(),
            None => Arc::new(provider::ConversationClaim::claim(
                &launch.services,
                &start.session_uid,
            )?),
        };
        let store = &cx
            .try_global::<crate::workspace_config::LiveWorkspaces>()
            .context("Live workspace persistence owner is unavailable")?
            .0;
        if start.resume.is_none()
            && !tab.tab.extra.contains_key(crate::local_agent::CHAT_ID)
            && !tab
                .tab
                .extra
                .contains_key(gitterm_core::remote::catalog::CATALOG_TAB_ID)
        {
            tab.tab
                .extra
                .entry(OWNER_WORKSPACE_UID)
                .or_insert_with(|| start.workspace_uid.clone().into());
        }
        let mut reserved = tab.clone();
        reserved.tab.agent_config = Some(start.config.clone());
        reserved.tab.repo_dir = Some(start.cwd.clone());
        reserved.tab.session_uid = Some(start.session_uid.clone());
        let persisted = reserved.submit_acp_open(store);
        let reservation = Arc::new(std::sync::OnceLock::new());
        let confirm_reservation = reservation.clone();
        let (session, mut events) = binding
            .client
            .acp_chat_runtime(
                &binding.agent,
                start,
                Box::new(move || {
                    let reservation = persisted.wait()??;
                    let id = reservation.id.clone();
                    confirm_reservation
                        .set(reservation)
                        .map_err(|_| "ACP reservation already confirmed".to_owned())?;
                    Ok(id)
                }),
                self.acp_visible.subscribe(),
            )
            .map_err(anyhow::Error::msg)?;
        tab.acp_reservation = Some(reservation);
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
        #[cfg(test)]
        if self.acp_attention_owner.is_none() {
            self.register_acp_attention(cx);
        }
        self.controller.remote = true;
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
}

pub(super) fn acp_binding(cx: &gpui::App) -> Result<super::remote::Binding> {
    if let Some(binding) = crate::local_agent::ready_binding(cx) {
        return Ok(binding);
    }
    #[cfg(not(test))]
    {
        Ok(super::remote::Binding {
            agent_local: true,
            tools_workspace: None,
            agent: crate::local_agent::system_agent().map_err(anyhow::Error::msg)?,
            client: Arc::new(crate::remote_client::AgentClient::default()),
            running_chats: Default::default(),
        })
    }
    #[cfg(test)]
    anyhow::bail!("The owning GitTerm agent is unavailable")
}

pub(crate) fn live_acp_catalog(
    defaults: &gitterm_core::settings::ChatDefaults,
) -> Vec<crate::session_picker::AcpChat> {
    gitterm_core::chat::types::AcpAgent::ALL
        .into_iter()
        .map(|id| {
            let config = acp_launch::new_chat_config(defaults, id);
            crate::session_picker::AcpChat {
                id,
                model: config.chat_model().unwrap_or_default().into(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests;

impl Controller {
    pub(super) fn apply_acp_history(
        &mut self,
        source: &RuntimeStamp,
        entries: Vec<gitterm_core::harness::transcript::TranscriptEntry>,
        delegations: &[(String, String)],
    ) -> Option<Update> {
        self.complete_acp_replay(source, build_acp_replay(entries, delegations))
    }

    pub(super) fn complete_acp_replay(
        &mut self,
        source: &RuntimeStamp,
        history: gitterm_core::chat::history::HistoryReplay,
    ) -> Option<Update> {
        let ticket = self
            .adapter
            .state()
            .history_ticket(self.target.clone(), self.config.backend())?;
        match self.adapter.complete_history_replay(
            &ticket,
            &self.target,
            self.config.backend(),
            Ok(history),
        ) {
            Ok(update) => update,
            Err(error) => self.adapter.receive(
                source,
                &self.target,
                AgentEvent::Harness(HarnessEvent::Error(error)),
                Some(now_ms()),
                |_, _| {},
            ),
        }
    }
}

pub(super) fn build_acp_replay(
    entries: Vec<gitterm_core::harness::transcript::TranscriptEntry>,
    delegations: &[(String, String)],
) -> gitterm_core::chat::history::HistoryReplay {
    let entries = entries
        .into_iter()
        .map(|entry| gitterm_core::harness::transcript::TimedEntry { at: None, entry })
        .collect();
    gitterm_core::chat::history::history_replay(entries, delegations)
}
