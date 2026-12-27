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
pub struct ClaudeChatRegistry(
    Arc<Registry>,
    #[cfg(target_os = "macos")] Option<Arc<super::codex_runs::CodexRuns>>,
);
impl std::ops::Deref for ClaudeChatRegistry {
    type Target = Arc<Registry>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl ClaudeChatRegistry {
    pub fn new(limits: ChatLimits) -> Arc<Self> {
        #[cfg(target_os = "macos")]
        return Self::with_codex_runs(limits, crate::harness::claude::resolve_claude_program);
        #[cfg(not(target_os = "macos"))]
        Self::with_parts(
            limits,
            Arc::new(|config| {
                let (session, events) = ClaudeSession::spawn_runtime(config);
                (Box::new(session) as Box<dyn ChatProcess>, events)
            }),
            Arc::new(std::time::SystemTime::now),
        )
    }
    #[cfg(target_os = "macos")]
    pub(super) fn with_codex_runs(
        limits: ChatLimits,
        resolve: impl Fn() -> Result<std::path::PathBuf, String> + Clone + Send + Sync + 'static,
    ) -> Arc<Self> {
        let runs = Arc::new(super::codex_runs::CodexRuns::default());
        let watchers = runs.clone();
        let spawner: ChatSpawner = Arc::new(move |config| {
            let (session, events) = watchers.spawn(config, resolve.clone());
            (Box::new(session) as Box<dyn ChatProcess>, events)
        });
        Arc::new(Self(
            Registry::with_parts(limits, spawner, Arc::new(std::time::SystemTime::now)),
            Some(runs),
        ))
    }

    #[cfg(target_os = "macos")]
    pub(super) fn watch_codex_sessions(&self, home: &std::path::Path) {
        if let Some(runs) = &self.1 {
            runs.use_session_watch(home);
        }
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(super) fn codex_scans(&self) -> u64 {
        self.1.as_ref().unwrap().scans()
    }

    pub fn with_parts(limits: ChatLimits, spawner: ChatSpawner, clock: ChatClock) -> Arc<Self> {
        Arc::new(Self(
            Registry::with_parts(limits, spawner, clock),
            #[cfg(target_os = "macos")]
            None,
        ))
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
