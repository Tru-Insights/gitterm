use crate::{protocol, ChatHandle, Client, MobileError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, uniffi::Record)]
pub struct PhoneCapabilities {
    pub chat_start: bool,
    pub chat_settings: bool,
    pub chat_continue: bool,
}

impl PhoneCapabilities {
    pub(crate) fn all() -> Self {
        Self {
            chat_start: true,
            chat_settings: true,
            chat_continue: true,
        }
    }

    pub(crate) fn ids(self) -> Vec<&'static str> {
        [
            self.chat_start.then_some("chat_start_v1"),
            self.chat_settings.then_some("chat_settings_v1"),
            self.chat_continue.then_some("chat_continue_v1"),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    pub(crate) fn from_json(value: &Value) -> Self {
        let has = |key| {
            value
                .as_array()
                .is_some_and(|ids| ids.iter().any(|id| id == key))
        };
        Self {
            chat_start: has("chat_start_v1"),
            chat_settings: has("chat_settings_v1"),
            chat_continue: has("chat_continue_v1"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, uniffi::Record)]
pub struct ClaudeChoice {
    pub id: String,
    pub label: String,
    pub eligible: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, uniffi::Record)]
pub struct ClaudeLaunch {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permission_mode: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, uniffi::Record)]
pub struct ClaudeStartOptions {
    pub defaults: ClaudeLaunch,
    pub models: Vec<ClaudeChoice>,
    pub efforts: std::collections::HashMap<String, Vec<ClaudeChoice>>,
    pub modes: Vec<ClaudeChoice>,
    pub can_start: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, uniffi::Record)]
pub struct ClaudeLaunchOverrides {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permission_mode: Option<String>,
}

/// Keep the same request when retrying. Create a new intent only for a new chat.
#[derive(Debug, Clone, Serialize, uniffi::Record)]
pub struct ClaudeStartIntent {
    pub session_uid: String,
    pub launch_overrides: ClaudeLaunchOverrides,
}

#[uniffi::export]
pub fn new_claude_start(overrides: ClaudeLaunchOverrides) -> ClaudeStartIntent {
    ClaudeStartIntent {
        session_uid: uuid::Uuid::new_v4().to_string(),
        launch_overrides: overrides,
    }
}

#[derive(Debug, Clone, Deserialize, uniffi::Record)]
pub struct ClaudeStartReceipt {
    pub chat_id: String,
    pub session_uid: String,
    pub settings: ClaudeLaunch,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, uniffi::Record)]
pub struct ClaudeEffort {
    pub requested: Option<String>,
    pub applied: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, uniffi::Record)]
pub struct LiveClaudeSettings {
    pub launch: ClaudeLaunch,
    pub model: Option<String>,
    pub effort: Option<ClaudeEffort>,
    pub permission_mode: Option<String>,
    pub models: Vec<ClaudeChoice>,
    pub efforts: Vec<ClaudeChoice>,
    pub modes: Vec<ClaudeChoice>,
}

#[derive(Debug, Clone, Copy, Serialize, uniffi::Enum)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeSettingField {
    Model,
    Effort,
    PermissionMode,
}

#[derive(Debug, Clone, Copy, Deserialize, uniffi::Enum)]
#[serde(rename_all = "snake_case")]
pub enum SettingStatus {
    Applied,
    Refused,
    Uncertain,
}

#[derive(Debug, Clone, Deserialize, uniffi::Record)]
pub struct SettingReceipt {
    pub request_id: String,
    pub status: SettingStatus,
    pub reason: Option<String>,
}

#[uniffi::export(async_runtime = "tokio")]
impl Client {
    pub async fn capabilities(&self) -> Result<PhoneCapabilities> {
        Ok(self.transport.catalog().await?.capabilities)
    }

    pub async fn claude_start_options(&self, workspace: String) -> Result<ClaudeStartOptions> {
        let capabilities = self.capabilities().await?;
        if !capabilities.chat_start {
            return Err(MobileError::ReadOnly);
        }
        let url = self
            .transport
            .endpoint(&["api", "workspaces", &workspace, "chat-options"])?;
        let body = self
            .transport
            .request_with_capabilities("GET", url, None, capabilities)
            .await?;
        serde_json::from_value(body).map_err(|_| protocol("invalid Claude launch options"))
    }

    pub async fn start_claude(
        &self,
        workspace: String,
        intent: ClaudeStartIntent,
    ) -> Result<ClaudeStartReceipt> {
        let capabilities = self.capabilities().await?;
        if !capabilities.chat_start {
            return Err(MobileError::ReadOnly);
        }
        let url = self
            .transport
            .endpoint(&["api", "workspaces", &workspace, "chats"])?;
        let mut result = self
            .transport
            .request_with_capabilities("POST", url.clone(), Some(json!(&intent)), capabilities)
            .await;
        if matches!(
            result,
            Err(MobileError::Connection { .. } | MobileError::Server { status: 503, .. })
        ) {
            result = self
                .transport
                .request_with_capabilities("POST", url, Some(json!(&intent)), capabilities)
                .await;
        }
        let receipt: ClaudeStartReceipt = serde_json::from_value(result?)
            .map_err(|_| protocol("invalid Claude start receipt"))?;
        if receipt.session_uid != intent.session_uid {
            return Err(protocol("Claude start receipt does not match its request"));
        }
        Ok(receipt)
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl ChatHandle {
    pub async fn change_claude_setting(
        &self,
        field: ClaudeSettingField,
        value: String,
    ) -> Result<SettingReceipt> {
        self.writable().await?;
        if self.projection.lock().await.settings.is_none() {
            return Err(MobileError::ReadOnly);
        }
        let request_id = uuid::Uuid::new_v4().to_string();
        let url = self
            .transport
            .endpoint(&["api", "chats", &self.id, "change_setting"])?;
        let outcome = self
            .transport
            .request_with_capabilities(
                "POST",
                url,
                Some(json!({"request_id":request_id,"field":field,"value":value})),
                PhoneCapabilities {
                    chat_settings: true,
                    ..Default::default()
                },
            )
            .await;
        let outcome = match outcome {
            Err(MobileError::Connection { message }) => {
                return Ok(SettingReceipt {
                    request_id,
                    status: SettingStatus::Uncertain,
                    reason: Some(message),
                })
            }
            response => response?,
        };
        let receipt: SettingReceipt = serde_json::from_value(outcome)
            .map_err(|_| protocol("invalid Claude settings receipt"))?;
        if receipt.request_id != request_id {
            return Err(protocol(
                "Claude settings receipt does not match its request",
            ));
        }
        Ok(receipt)
    }
}
