//! Desktop projection of agent task delivery and delegation actions.
use super::*;
use gitterm_core::task_host::DeliveryChat;

impl TaskHostOwner {
    /// Iced's `delegations.auto_tell`, from the host's settings file: in
    /// fixture mode the fixture's, which `HostConfig::iced_config` names.
    pub(super) fn auto_tell(&self) -> bool {
        crate::workspace_config::load_iced_settings_from(&self.iced_config)
            .delegations
            .auto_tell
    }

    fn card_notice(&self, tab_id: usize, notice: String, cx: &mut Context<Self>) {
        eprintln!("[delegation] chat {tab_id}: {notice}");
        if let Some(pane) = self.delivery_pane(tab_id, cx) {
            pane.update(cx, |pane, cx| pane.show_notice(notice, cx));
        }
    }

    /// The same card intents as Iced, all checked against the requesting
    /// chat before reaching core. Only Live exposes these actions.
    pub(crate) fn card_action(
        &mut self,
        tab_id: usize,
        action: gitterm_gpui_chat::interactions::TranscriptAction,
        cx: &mut Context<Self>,
    ) {
        use gitterm_gpui_chat::interactions::TranscriptAction as A;
        if self.task_read_only {
            use gitterm_core::remote::client::{
                DismissDelegationAction, HostAction, SendDelegationAction,
            };
            let Some(pane) = chat_pane(tab_id, cx) else {
                return;
            };
            let session_uid = pane.read(cx).target().session_uid;
            let action = match action {
                A::SendDelegation { id, finding_ids } => {
                    HostAction::SendDelegation(SendDelegationAction {
                        session_uid,
                        delegation_id: id,
                        finding_ids,
                    })
                }
                A::Dismiss(request) => HostAction::DismissDelegation(DismissDelegationAction {
                    session_uid,
                    delegation_id: request.id,
                }),
                _ => {
                    self.card_notice(
                        tab_id,
                        "This task action is unavailable while the agent owns tasks".into(),
                        cx,
                    );
                    return;
                }
            };
            match self.mirror_action(action, cx) {
                Ok(job) => {
                    cx.spawn(async move |owner, cx| {
                        if let Err(error) = job.await {
                            let _ =
                                owner.update(cx, |owner, cx| owner.card_notice(tab_id, error, cx));
                        }
                    })
                    .detach();
                }
                Err(error) => self.card_notice(tab_id, error, cx),
            }
        }
    }
}

/// The GPUI chat panes, including their workspace's remote identity.
pub(crate) fn delivery_chats(cx: &App) -> Vec<DeliveryChat> {
    chat_panes(cx)
        .into_iter()
        .map(|pane| {
            let pane = pane.read(cx);
            let target = pane.target();
            DeliveryChat {
                tab_id: target.tab_id,
                session_uid: target.session_uid,
                chat_session_id: pane.chat_session_id(),
                remote: pane.is_remote(),
                streaming: pane.is_working(),
            }
        })
        .collect()
}

pub(super) fn chat_pane(tab_id: usize, cx: &App) -> Option<Entity<crate::chat::ChatPane>> {
    chat_panes(cx)
        .into_iter()
        .find(|pane| pane.read(cx).target().tab_id == tab_id)
}

/// The workspace owner's chat panes; none before the window exists.
fn chat_panes(cx: &App) -> Vec<Entity<crate::chat::ChatPane>> {
    cx.try_global::<crate::work_sidebar::IcedWorkSource>()
        .and_then(|source| source.owner.upgrade())
        .map(|owner| owner.read(cx).chats.values().cloned().collect())
        .unwrap_or_default()
}

impl TaskHostOwner {
    fn delivery_pane(&self, tab_id: usize, cx: &App) -> Option<Entity<crate::chat::ChatPane>> {
        chat_panes(cx).into_iter().find(|pane| {
            let pane = pane.read(cx);
            let target = pane.target();
            self.agent_delivery_target(&target.session_uid)
                .unwrap_or(target.tab_id)
                == tab_id
        })
    }
}

pub(super) fn agent_registered(uid: &str, agent_chat_id: &str, cx: &mut App) {
    if let Some(pane) = chat_panes(cx).into_iter().find(|pane| {
        let pane = pane.read(cx);
        pane.is_agent_local() && pane.target().session_uid == uid
    }) {
        pane.update(cx, |pane, cx| pane.agent_registered(agent_chat_id, cx));
    }
}

pub(super) fn is_agent_pane(uid: &str, cx: &App) -> bool {
    chat_panes(cx).iter().any(|pane| {
        let pane = pane.read(cx);
        pane.is_agent_local() && pane.target().session_uid == uid
    })
}
