//! Protocol-1 phone service, shared by the agent and desktop hosts.
pub mod agent_host;
pub mod claude_chats;
pub mod host_config;
pub mod phone_http;
pub mod phone_push;
pub mod phones;
pub mod settings;

use crate::chat::types::HarnessCommand;
use claude_chats::{Chat, ChatAttachment};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{future::Future, path::PathBuf, pin::Pin, sync::Arc};
pub type CommandFuture = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;

/// Host-owned chat discovery and transcript access. Only native chats belong here.
pub trait PhoneHost: Send + Sync {
    /// Host-owned directory; never supplied by transcript or device input.
    fn recordings_dir(&self) -> Option<PathBuf> {
        None
    }
    /// Blocking discovery; the server runs this off the UI and async threads.
    fn list_chats(&self) -> Result<(Vec<Value>, Vec<Value>), String>;
    /// Hosts may add discovery metadata without changing the agent's response.
    fn listing(&self) -> Result<Value, String> {
        let (running, recent) = self.list_chats()?;
        Ok(serde_json::json!({"running": running, "recent": recent}))
    }
    fn history(&self, session_id: &str) -> Result<Option<Vec<Value>>, String>;
    fn history_page(
        &self,
        _session_id: &str,
        _before: Option<&str>,
    ) -> Result<Option<phone_http::HistoryPage>, phone_http::HistoryPageError> {
        Ok(None)
    }
    fn attach(&self, chat_id: &str, after_seq: Option<u64>) -> Option<ChatAttachment>;
    fn attach_for_command(&self, chat_id: &str) -> Option<ChatAttachment> {
        self.attach(chat_id, None)
    }
    fn capabilities(&self) -> &[&str] {
        &[]
    }
    #[allow(clippy::result_large_err)]
    fn launch_options(
        &self,
        _phone: &phones::PhoneInfo,
        _workspace: &str,
    ) -> Result<Value, tonic::Status> {
        Err(tonic::Status::unimplemented("new chats are unavailable"))
    }
    #[allow(clippy::result_large_err)]
    fn start_chat(
        &self,
        _phones: &phones::PhoneRegistry,
        _pairing: &str,
        _workspace: &str,
        _request: settings::StartRequest,
    ) -> Result<settings::StartReceipt, tonic::Status> {
        Err(tonic::Status::unimplemented("new chats are unavailable"))
    }
    #[allow(clippy::result_large_err)]
    fn continue_chat(
        &self,
        _phones: &phones::PhoneRegistry,
        _pairing: &str,
        _id: &str,
        _target: agent_host::ContinueTarget,
    ) -> Result<String, tonic::Status> {
        Err(tonic::Status::unimplemented(
            "chat continuation is unavailable",
        ))
    }
    fn running_chat(&self, _id: &str) -> Option<Arc<Chat>> {
        None
    }
    fn allow_auto_mode(&self) -> bool {
        false
    }
    /// Recheck host admission for retained attachments before commands or events.
    /// Hosts without a mutable workspace boundary keep their existing behavior.
    fn chat_available(&self, _chat: &Chat) -> bool {
        true
    }
    /// Complete admission through the host's authoritative command/permission path.
    fn command(&self, chat: Arc<Chat>, command: HarnessCommand) -> CommandFuture {
        if !self.chat_available(&chat) {
            return Box::pin(async { Err("chat is not running".into()) });
        }
        let request = chat.phone_request_instance(&command);
        Box::pin(async move { chat.send_phone(command, request) })
    }

    fn device_command(
        &self,
        _phone: phones::PhoneInfo,
        _phones: Arc<phones::PhoneRegistry>,
        chat: Arc<Chat>,
        command: HarnessCommand,
    ) -> CommandFuture {
        self.command(chat, command)
    }
}

/// APNs credentials are local agent configuration, never device input.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApnsConfig {
    pub p8_path: PathBuf,
    pub key_id: String,
    pub team_id: String,
    pub bundle_id: String,
}
