//! Agent adapter for the shared protocol-1 phone server.
pub use gitterm_core::remote::phone::phone_http::{
    phone_chat_html, routes, spawn, PhoneServerConfig, PhoneState,
};
use gitterm_core::remote::phone::{claude_chats::ChatAttachment, phone_http, PhoneHost};
use serde_json::Value;
use std::sync::Arc;
pub struct AgentPhoneHost(
    pub Arc<super::claude_chats::ClaudeChatRegistry>,
    pub std::path::PathBuf,
);
impl PhoneHost for AgentPhoneHost {
    fn recordings_dir(&self) -> Option<std::path::PathBuf> {
        Some(self.1.clone())
    }
    fn list_chats(&self) -> Result<(Vec<Value>, Vec<Value>), String> {
        Ok(phone_http::chats_listing(self.0.list()))
    }
    fn history(&self, id: &str) -> Result<Option<Vec<Value>>, String> {
        phone_http::history_events(id)
    }
    fn attach(&self, id: &str, after: Option<u64>) -> Option<ChatAttachment> {
        self.0.attach(id, after)
    }
}
