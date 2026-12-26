//! Agent runtime adapter over core's replay, lifecycle and phone chat registry.
use crate::harness::{claude::ClaudeSession, HarnessCommand};
use gitterm_core::chat::runtime::CommandCorrelation;
use gitterm_core::remote::phone::claude_chats::ClaudeChatRegistry as Registry;
pub use gitterm_core::remote::phone::claude_chats::{
    Chat, ChatActivity, ChatAttachment, ChatClock, ChatEventWatcher, ChatInfo, ChatLimits,
    ChatOpened, ChatProcess, ChatSpawner, DeliveryAdmission, EventBuffer, Gap, SeqEvent,
    DEFAULT_BUFFER_MAX_BYTES, DEFAULT_BUFFER_MAX_EVENTS, DEFAULT_IDLE_TIMEOUT,
};
use std::sync::Arc;
impl ChatProcess for ClaudeSession {
    fn send(&self, command: HarnessCommand) -> Result<(), String> {
        ClaudeSession::send(self, command)
    }
    fn close_tab(&self) -> Result<(), String> {
        self.close_turn_snapshots();
        self.send(HarnessCommand::CloseTab)
    }
    fn send_answer(
        &self,
        command: HarnessCommand,
        correlation: CommandCorrelation,
    ) -> Result<(), String> {
        if matches!(
            command,
            HarnessCommand::SetPermissionMode(_)
                | HarnessCommand::SetModel(_)
                | HarnessCommand::SetEffort(_)
        ) {
            self.send_chat_setting(command, correlation)
        } else {
            self.send_chat(command, correlation).map(|_| ())
        }
    }
}
pub struct ClaudeChatRegistry {
    registry: Arc<Registry>,
    #[cfg(test)]
    pub(super) enumerations: std::sync::atomic::AtomicUsize,
}
impl std::ops::Deref for ClaudeChatRegistry {
    type Target = Arc<Registry>;
    fn deref(&self) -> &Self::Target {
        &self.registry
    }
}
impl ClaudeChatRegistry {
    pub fn new(limits: ChatLimits) -> Arc<Self> {
        Self::with_parts(
            limits,
            Arc::new(|config| {
                let (session, events) = ClaudeSession::spawn_runtime(config);
                (Box::new(session) as Box<dyn ChatProcess>, events)
            }),
            Arc::new(std::time::SystemTime::now),
        )
    }
    pub fn with_parts(limits: ChatLimits, spawner: ChatSpawner, clock: ChatClock) -> Arc<Self> {
        Arc::new(Self {
            registry: Registry::with_parts(limits, spawner, clock),
            #[cfg(test)]
            enumerations: Default::default(),
        })
    }

    #[cfg(test)]
    pub fn list(&self) -> Vec<ChatInfo> {
        self.enumerations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.registry.list()
    }

    #[cfg(test)]
    pub fn list_with_acp(&self) -> Vec<ChatInfo> {
        self.enumerations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.registry.list_with_acp()
    }
}

#[cfg(test)]
#[derive(Clone)]
pub(super) struct TestEvents(
    tokio::sync::mpsc::UnboundedSender<gitterm_core::chat::runtime::RuntimeEvent>,
);
#[cfg(test)]
impl TestEvents {
    pub fn send(
        &self,
        event: crate::harness::HarnessEvent,
    ) -> Result<
        (),
        Box<tokio::sync::mpsc::error::SendError<gitterm_core::chat::runtime::RuntimeEvent>>,
    > {
        self.0
            .send(gitterm_core::chat::runtime::RuntimeEvent::Harness(event))
            .map_err(Box::new)
    }
}
#[cfg(test)]
pub(super) fn test_event_channel() -> (
    TestEvents,
    tokio::sync::mpsc::UnboundedReceiver<gitterm_core::chat::runtime::RuntimeEvent>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    (TestEvents(tx), rx)
}
