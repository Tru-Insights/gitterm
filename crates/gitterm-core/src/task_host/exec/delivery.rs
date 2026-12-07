//! Tick and turn-end delivery, without frontend handles or a timer owner.
//!
//! Core still selects/holds batches by its opaque integer handle. Before any
//! transport call the selected batch moves to core's durable UUID outbox; only
//! a terminal sink receipt releases it. Losing a future or restarting the
//! executor therefore cannot turn an unknown outcome into a fresh submission.
use super::*;
use crate::{
    preview::service::RunnerEffect,
    task_host::{
        waiting_delegation_log_lines, DeliveryChat, DeliveryCompletion, DeliveryEffect,
        DeliveryReceipt, Submission,
    },
    tasks::{AgentDelivery, AgentDeliveryRecipient},
};
use std::collections::HashSet;

pub const DELIVERY_POLL: Duration = Duration::from_secs(5);

impl<W: WorkerTerminals, D: DeliverySink> Executor<W, D> {
    /// Fresh sink facts; the integers exist only for core's reducer and never
    /// come from a frontend's tab catalog. Unavailable UIDs remain fenced, so
    /// held selections survive app closure and cannot fall back to another UID.
    pub fn delivery_chats(&mut self) -> Result<Vec<DeliveryChat>, String> {
        let mut uids: HashSet<String> = self.delivery.handles.keys().cloned().collect();
        if let Some(store) = self.host.store().as_ref() {
            uids.extend(
                store
                    .delegations()
                    .iter()
                    .map(|d| d.parent.session_uid.clone()),
            );
            uids.extend(
                store
                    .pending_agent_deliveries()
                    .iter()
                    .map(|d| d.recipient.session_uid.clone()),
            );
        }
        let mut uids: Vec<_> = uids.into_iter().collect();
        uids.sort();
        uids.into_iter()
            .map(|uid| {
                let state = self
                    .sink
                    .chat_state(&uid)
                    .map_err(|error| format!("read delivery chat {uid}: {error}"))?;
                Ok(DeliveryChat {
                    tab_id: self.delivery.handle(&uid),
                    session_uid: uid,
                    chat_session_id: None,
                    remote: state.is_none(),
                    streaming: state.is_none_or(|state| state.busy),
                })
            })
            .collect()
    }

    /// Shell's automatic delivery tick. The runtime calls this every five
    /// seconds, before closing final workers; no timer starts in the executor.
    pub async fn deliver_results(&mut self, auto_tell: bool) -> Result<(), String> {
        let mut errors = Vec::new();
        self.retry_deliveries(None, &mut errors).await;
        let chats = self.delivery_chats()?;
        let tick = self.host.deliver_finished(&chats, auto_tell);
        if let Some(error) = tick.receipt_error {
            errors.push(format!("retry delivery acknowledgements: {error}"));
        }
        for line in waiting_delegation_log_lines(&mut self.delivery.waiting_counts, tick.waiting) {
            eprintln!("{line}");
        }
        for handle in tick.tabs {
            if let Some(chat) = chats.iter().find(|chat| chat.tab_id == handle) {
                if let Err(error) = self.flush_chat(&chat.session_uid, auto_tell).await {
                    errors.push(error);
                }
            }
        }
        delivery_errors(errors)
    }

    /// Includes results finished since the last tick. A turn-end notification
    /// never overrides the sink's current busy/unavailable snapshot.
    pub async fn chat_turn_ended(&mut self, uid: &str, auto_tell: bool) -> Result<(), String> {
        let mut errors = Vec::new();
        self.retry_deliveries(Some(uid), &mut errors).await;
        if let Err(error) = self.flush_chat(uid, auto_tell).await {
            errors.push(error);
        }
        delivery_errors(errors)
    }

    pub async fn flush_chat(&mut self, uid: &str, auto_tell: bool) -> Result<(), String> {
        let handle = self.delivery.handle(uid);
        let chats = self.delivery_chats()?;
        let effects = self.host.flush_delivery(&chats, handle, auto_tell);
        self.run_delivery_effects(uid, effects).await
    }

    /// Like the shell's agent card send, reserve the selection durably even
    /// while busy or with auto-tell off. The sink owns holding this UUID.
    pub async fn send_delegation(
        &mut self,
        uid: &str,
        id: &str,
        finding_ids: &[String],
    ) -> Result<(), String> {
        let handle = self.delivery.handle(uid);
        let chats = self.delivery_chats()?;
        let parent = &self.host.chat_delegation(&chats, handle, id)?.parent;
        let recipient = delivery_recipient(uid, parent);
        self.host
            .services()
            .runner(RunnerEffect::AutomaticDelivery, Some(&recipient.cwd))
            .map_err(|error| error.to_string())?;
        let delivery =
            self.host
                .durable_manual_agent_send(&chats, handle, id, finding_ids, recipient)?;
        self.send_delivery(&delivery).await
    }

    /// Feed this directly to S2's `close_final_workers`. This retains core's
    /// rules for delivered, reducer-held, absent, and auto-tell-off requesters.
    pub fn final_workers_ready(&mut self, auto_tell: bool) -> Result<HashSet<String>, String> {
        let chats = self.delivery_chats()?;
        Ok(self.host.final_workers_ready(&chats, auto_tell))
    }

    pub fn delivery_held(&self, uid: &str, id: &str) -> bool {
        self.delivery
            .handles
            .get(uid)
            .is_some_and(|handle| self.host.delivery_held(*handle, id))
            || self.host.pending_agent_deliveries().iter().any(|d| {
                d.recipient.session_uid == uid
                    && d.delegation_ids.iter().any(|pending| pending == id)
            })
    }

    async fn run_delivery_effects(
        &mut self,
        uid: &str,
        effects: Vec<DeliveryEffect>,
    ) -> Result<(), String> {
        for effect in effects {
            match effect {
                DeliveryEffect::Submit(submission) => self.submit_result(uid, submission).await?,
                DeliveryEffect::Refresh(_) => {} // The host's store/reducer is the projection source.
                DeliveryEffect::NotQueued(error) => {
                    eprintln!("[delegation] chat {uid}: cannot queue result: {error}")
                }
                DeliveryEffect::AlreadyDelivered => {
                    eprintln!("[delegation] chat {uid}: That result was already sent to Claude.")
                }
                DeliveryEffect::NotSent(error) => return Err(format!("Not sent: {error}")),
            }
        }
        Ok(())
    }

    async fn submit_result(&mut self, uid: &str, submission: Submission) -> Result<(), String> {
        let reserved = (|| {
            if self.delivery.handles.get(uid) != Some(&submission.tab_id) {
                return Err("delivery handle changed before reservation".into());
            }
            // Check batch ownership, not availability. A chat can close after
            // selection; persist the UUID anyway, then let the fresh sink check
            // hold it. An unavailable chat must never become a rejection.
            let chats = [DeliveryChat {
                tab_id: submission.tab_id,
                session_uid: uid.into(),
                chat_session_id: None,
                remote: false,
                streaming: false,
            }];
            for id in &submission.batch.delegation_ids {
                self.host.chat_delegation(&chats, submission.tab_id, id)?;
            }
            let first = submission
                .batch
                .delegation_ids
                .first()
                .ok_or("empty delivery batch")?;
            let parent = &self
                .host
                .chat_delegation(&chats, submission.tab_id, first)?
                .parent;
            let recipient = delivery_recipient(uid, parent);
            self.host.reserve_agent_delivery(&submission, recipient)
        })();
        match reserved {
            Ok(delivery) => self.send_delivery(&delivery).await,
            Err(error) => {
                self.host.delivery_completed(
                    submission.tab_id,
                    submission.delivery,
                    DeliveryCompletion::Rejected,
                );
                Err(format!("reserve delivery before send: {error}"))
            }
        }
    }

    async fn retry_deliveries(&mut self, uid: Option<&str>, errors: &mut Vec<String>) {
        for delivery in self.host.pending_agent_deliveries() {
            if uid.is_some_and(|uid| uid != delivery.recipient.session_uid) {
                continue;
            }
            if let Err(error) = self.send_delivery(&delivery).await {
                errors.push(error);
            }
        }
    }

    async fn send_delivery(&mut self, delivery: &AgentDelivery) -> Result<(), String> {
        if self
            .host
            .services()
            .runner(
                RunnerEffect::AutomaticDelivery,
                Some(&delivery.recipient.cwd),
            )
            .is_err()
        {
            return Ok(());
        }
        // Receipts remain authoritative even when the requesting app is closed.
        // None is an unknown outcome: only replay this same durable request.
        let status = match self
            .sink
            .receipt(&delivery.id)
            .map_err(|error| format!("read delivery receipt {}: {error}", delivery.id))?
        {
            Some(status @ (DeliveryStatus::Delivered | DeliveryStatus::Failed { .. })) => status,
            _ => {
                if !self
                    .sink
                    .chat_state(&delivery.recipient.session_uid)
                    .map_err(|error| {
                        format!(
                            "read delivery chat {}: {error}",
                            delivery.recipient.session_uid
                        )
                    })?
                    .is_some_and(|state| !state.busy)
                {
                    return Ok(());
                }
                self.sink
                    .deliver(DeliveryRequest {
                        id: delivery.id.clone(),
                        session_uid: delivery.recipient.session_uid.clone(),
                        prompt: delivery.prompt.clone(),
                    })
                    .await
                    .map_err(|error| format!("send delivery {}: {error}", delivery.id))?
            }
        };
        let completion = match status {
            DeliveryStatus::Held => return Ok(()),
            DeliveryStatus::Delivered => DeliveryCompletion::Accepted,
            DeliveryStatus::Failed { detail } => {
                eprintln!("[local-agent] delivery failed: {detail}");
                DeliveryCompletion::Rejected
            }
        };
        if let DeliveryReceipt::SaveFailed(error) =
            self.host.complete_agent_delivery(&delivery.id, completion)
        {
            return Err(format!("save delivery receipt {}: {error}", delivery.id));
        }
        Ok(())
    }
}

fn delivery_recipient(
    uid: &str,
    parent: &crate::tasks::DelegationParent,
) -> AgentDeliveryRecipient {
    // The legacy outbox also stores an agent-chat id. Here the stable sink
    // UID is that identity; these metadata fields grant no transport authority.
    AgentDeliveryRecipient {
        session_uid: uid.into(),
        agent_chat_id: uid.into(),
        workspace: parent.workspace.clone(),
        cwd: parent.cwd.clone(),
        claude_session_id: parent.chat_session_id.clone(),
    }
}

fn delivery_errors(errors: Vec<String>) -> Result<(), String> {
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

#[cfg(test)]
#[path = "delivery_tests.rs"]
mod tests;
