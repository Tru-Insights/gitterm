//! Browser data shared between the desktop and the agent.

use base64::Engine;
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime},
};

#[cfg(feature = "agent-host")]
mod host;
#[cfg(feature = "agent-host")]
pub use host::*;

const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(feature = "agent-host")]
const MAX_NODE_REF_CHARS: usize = 128;
#[cfg(feature = "agent-host")]
const MAX_LOCATOR_VALUE_CHARS: usize = 2_000;
#[cfg(feature = "agent-host")]
const MIN_VIEWPORT_DIMENSION: u32 = 200;
#[cfg(feature = "agent-host")]
const MAX_VIEWPORT_WIDTH: u32 = 7_680;
#[cfg(feature = "agent-host")]
const MAX_VIEWPORT_HEIGHT: u32 = 4_320;

#[derive(Debug)]
pub struct BrowserControlError {
    message: String,
}

impl BrowserControlError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for BrowserControlError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for BrowserControlError {}

pub type Result<T> = std::result::Result<T, BrowserControlError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserState {
    Stopped,
    Running,
    Exited,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserStatus {
    pub state: BrowserState,
    pub profile_dir: PathBuf,
    pub devtools_port: Option<u16>,
    pub process_id: Option<u32>,
    pub target_id: Option<String>,
    pub active_target: Option<String>,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserTargetInfo {
    pub name: String,
    pub target_id: String,
    pub url: String,
    pub title: String,
    pub active: bool,
}

/// What an agent's disconnect did (TRU-176): the caller's targets it
/// closed. Chrome itself is left running.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BrowserOwnerDisconnect {
    pub closed_targets: Vec<String>,
    pub browser_running: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BrowserOperation {
    Status,
    Open,
    Targets,
    TargetOpen,
    TargetFocus,
    TargetClose,
    Navigate,
    Snapshot,
    RecordStart,
    RecordStop,
    Click,
    Type,
    Press,
    Scroll,
    Resize,
    Reload,
    Wait,
    Console,
    Network,
    Dom,
    Styles,
    Disconnect,
}

impl BrowserOperation {
    pub fn active_label(self) -> &'static str {
        match self {
            Self::Status => "Checking status",
            Self::Open => "Opening browser",
            Self::Targets => "Listing browser targets",
            Self::TargetOpen => "Opening browser target",
            Self::TargetFocus => "Focusing browser target",
            Self::TargetClose => "Closing browser target",
            Self::Navigate => "Navigating",
            Self::Snapshot => "Capturing evidence",
            Self::RecordStart => "Starting recording",
            Self::RecordStop => "Saving recording",
            Self::Click => "Clicking",
            Self::Type => "Typing",
            Self::Press => "Pressing key",
            Self::Scroll => "Scrolling",
            Self::Resize => "Resizing",
            Self::Reload => "Reloading",
            Self::Wait => "Waiting",
            Self::Console => "Inspecting console",
            Self::Network => "Inspecting network",
            Self::Dom => "Inspecting page structure",
            Self::Styles => "Inspecting node styles",
            Self::Disconnect => "Closing chat's targets",
        }
    }

    pub fn completed_label(self) -> &'static str {
        match self {
            Self::Status => "Status checked",
            Self::Open => "Browser opened",
            Self::Targets => "Browser targets listed",
            Self::TargetOpen => "Browser target opened",
            Self::TargetFocus => "Browser target focused",
            Self::TargetClose => "Browser target closed",
            Self::Navigate => "Navigation complete",
            Self::Snapshot => "Evidence captured",
            Self::RecordStart => "Recording started",
            Self::RecordStop => "Recording saved",
            Self::Click => "Click complete",
            Self::Type => "Typing complete",
            Self::Press => "Key pressed",
            Self::Scroll => "Scroll complete",
            Self::Resize => "Viewport resized",
            Self::Reload => "Reload complete",
            Self::Wait => "Wait complete",
            Self::Console => "Console inspected",
            Self::Network => "Network inspected",
            Self::Dom => "Page structure inspected",
            Self::Styles => "Node styles inspected",
            Self::Disconnect => "Chat's targets closed",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserOperationActivity {
    pub id: u64,
    pub operation: BrowserOperation,
    pub started_at: SystemTime,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserOperationOutcome {
    pub operation: BrowserOperation,
    pub finished_at: SystemTime,
    pub error: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct BrowserEvidence {
    pub id: u64,
    /// The chat (calling tab's `session_uid`) whose target was captured.
    /// Evidence is matched and paired within one owner (TRU-176).
    pub owner: String,
    pub target: String,
    pub label: String,
    pub capture_mode: BrowserCaptureMode,
    pub title: String,
    pub display_url: Option<String>,
    pub viewport: BrowserViewport,
    pub captured_at: SystemTime,
    pub console_error_count: usize,
    pub failed_request_count: usize,
    #[serde(with = "evidence_png")]
    pub screenshot_png: Arc<Vec<u8>>,
}

mod evidence_png {
    use super::*;
    pub fn serialize<S: serde::Serializer>(
        value: &Arc<Vec<u8>>,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer
            .serialize_str(&base64::engine::general_purpose::STANDARD.encode(value.as_slice()))
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Arc<Vec<u8>>, D::Error> {
        let value = String::deserialize(deserializer)?;
        base64::engine::general_purpose::STANDARD
            .decode(value)
            .map(Arc::new)
            .map_err(serde::de::Error::custom)
    }
}

impl fmt::Debug for BrowserEvidence {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BrowserEvidence")
            .field("id", &self.id)
            .field("owner", &self.owner)
            .field("target", &self.target)
            .field("label", &self.label)
            .field("capture_mode", &self.capture_mode)
            .field("title", &self.title)
            .field("display_url", &self.display_url)
            .field("viewport", &self.viewport)
            .field("captured_at", &self.captured_at)
            .field("console_error_count", &self.console_error_count)
            .field("failed_request_count", &self.failed_request_count)
            .field("screenshot_png_bytes", &self.screenshot_png.len())
            .finish()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BrowserTelemetrySnapshot {
    pub revision: u64,
    pub active_agent_operation: Option<BrowserOperationActivity>,
    pub last_agent_operation: Option<BrowserOperationOutcome>,
    pub latest_evidence: Option<BrowserEvidence>,
    pub evidence: Vec<BrowserEvidence>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NavigationResult {
    pub url: String,
    pub frame_id: String,
    pub loader_id: Option<String>,
}

/// A strict locator for one visible page element.
///
/// Role and text locators are semantic and preferred. CSS remains available
/// as an explicit escape hatch. An action fails if the locator matches zero or
/// multiple visible elements so it cannot silently operate on the wrong node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BrowserLocator {
    Role {
        role: String,
        name: Option<String>,
        #[serde(default)]
        exact: bool,
    },
    Text {
        text: String,
        #[serde(default)]
        exact: bool,
    },
    Css {
        selector: String,
    },
    /// A ref such as `e3` from browser_snapshot_refs (agent-browser engine).
    Ref {
        #[serde(rename = "ref")]
        reference: String,
    },
}

impl BrowserLocator {
    pub fn role(role: impl Into<String>, name: impl Into<String>) -> Self {
        Self::Role {
            role: role.into(),
            name: Some(name.into()),
            exact: true,
        }
    }

    pub fn text(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            exact: true,
        }
    }

    pub fn css(selector: impl Into<String>) -> Self {
        Self::Css {
            selector: selector.into(),
        }
    }

    #[cfg(feature = "agent-host")]
    pub(crate) fn validate(&self) -> Result<()> {
        let (kind, value) = match self {
            Self::Role { role, .. } => ("role", role),
            Self::Text { text, .. } => ("text", text),
            Self::Css { selector } => ("CSS selector", selector),
            Self::Ref { reference } => return snapshot_ref(reference).map(|_| ()),
        };
        if value.trim().is_empty() {
            return Err(BrowserControlError::new(format!(
                "browser {kind} locator must not be empty"
            )));
        }
        if value.chars().count() > MAX_LOCATOR_VALUE_CHARS {
            return Err(BrowserControlError::new(format!(
                "browser {kind} locator must not exceed {MAX_LOCATOR_VALUE_CHARS} characters"
            )));
        }
        if let Self::Role {
            name: Some(name), ..
        } = self
        {
            if name.trim().is_empty() {
                return Err(BrowserControlError::new(
                    "browser role locator name must not be empty when provided",
                ));
            }
            if name.chars().count() > MAX_LOCATOR_VALUE_CHARS {
                return Err(BrowserControlError::new(format!(
                    "browser role locator name must not exceed {MAX_LOCATOR_VALUE_CHARS} characters"
                )));
            }
        }
        Ok(())
    }
}

/// The bare ref (`e3`) of a `ref` locator, which agents may also write as
/// `@e3`. Refs are short ASCII ids, so one can never be read as a flag or
/// a selector by the engine that resolves it.
#[cfg(feature = "agent-host")]
pub(crate) fn snapshot_ref(reference: &str) -> Result<&str> {
    let bare = reference.strip_prefix('@').unwrap_or(reference);
    let digits = bare.strip_prefix('e').unwrap_or_default();
    if digits.is_empty() || digits.len() > 6 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(BrowserControlError::new(format!(
            "browser ref locator must look like e3 (from browser_snapshot_refs), got {reference:?}"
        )));
    }
    Ok(bare)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserActionTarget {
    pub tag: String,
    pub role: Option<String>,
    pub name: Option<String>,
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct BrowserViewport {
    pub width: u32,
    pub height: u32,
    pub device_scale_factor: f64,
    pub mobile: bool,
}

impl BrowserViewport {
    pub fn desktop(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            device_scale_factor: 1.0,
            mobile: false,
        }
    }

    pub fn mobile(width: u32, height: u32, device_scale_factor: f64) -> Self {
        Self {
            width,
            height,
            device_scale_factor,
            mobile: true,
        }
    }

    #[cfg(feature = "agent-host")]
    pub(crate) fn validate(self) -> Result<Self> {
        if !(MIN_VIEWPORT_DIMENSION..=MAX_VIEWPORT_WIDTH).contains(&self.width) {
            return Err(BrowserControlError::new(format!(
                "browser viewport width must be between {MIN_VIEWPORT_DIMENSION} and {MAX_VIEWPORT_WIDTH}, got {}",
                self.width
            )));
        }
        if !(MIN_VIEWPORT_DIMENSION..=MAX_VIEWPORT_HEIGHT).contains(&self.height) {
            return Err(BrowserControlError::new(format!(
                "browser viewport height must be between {MIN_VIEWPORT_DIMENSION} and {MAX_VIEWPORT_HEIGHT}, got {}",
                self.height
            )));
        }
        if !self.device_scale_factor.is_finite() || !(0.5..=4.0).contains(&self.device_scale_factor)
        {
            return Err(BrowserControlError::new(format!(
                "browser device scale factor must be between 0.5 and 4.0, got {}",
                self.device_scale_factor
            )));
        }
        Ok(self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BrowserKey {
    Enter,
    Tab,
    Escape,
    Backspace,
    Delete,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    Home,
    End,
    PageUp,
    PageDown,
    Space,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InteractiveElement {
    pub index: usize,
    pub tag: String,
    pub role: Option<String>,
    pub name: Option<String>,
    pub text: String,
    pub disabled: bool,
    pub locator: BrowserLocator,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserConsoleError {
    pub source: String,
    pub text: String,
    pub url: Option<String>,
    pub line_number: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserNetworkFailure {
    pub url: String,
    pub method: Option<String>,
    pub status: Option<u16>,
    pub error_text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserDiagnostics {
    pub console_errors: Vec<BrowserConsoleError>,
    pub failed_requests: Vec<BrowserNetworkFailure>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserDomBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserDomNode {
    pub node_ref: String,
    pub parent_ref: Option<String>,
    pub depth: usize,
    pub tag: String,
    pub id: Option<String>,
    pub classes: Vec<String>,
    pub role: Option<String>,
    pub name: Option<String>,
    pub text: Option<String>,
    pub bounds: BrowserDomBounds,
    pub disabled: bool,
    pub expanded: Option<String>,
    pub selected: Option<String>,
    pub checked: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserDomOutline {
    pub target: String,
    pub document_id: String,
    pub url: String,
    pub title: String,
    pub nodes: Vec<BrowserDomNode>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BrowserNodeSelector {
    NodeRef { node_ref: String },
    Locator { locator: BrowserLocator },
}

impl BrowserNodeSelector {
    #[cfg(feature = "agent-host")]
    pub(crate) fn validate(&self) -> Result<()> {
        match self {
            Self::NodeRef { node_ref }
                if node_ref.trim().is_empty() || node_ref.chars().count() > MAX_NODE_REF_CHARS =>
            {
                Err(BrowserControlError::new(format!(
                    "browser DOM node_ref must contain 1 to {MAX_NODE_REF_CHARS} characters"
                )))
            }
            Self::NodeRef { .. } => Ok(()),
            Self::Locator { locator } => locator.validate(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserDomAttribute {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserStyleProperty {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserNodeDetails {
    pub target: String,
    pub document_id: String,
    pub node_ref: String,
    pub tag: String,
    pub id: Option<String>,
    pub classes: Vec<String>,
    pub role: Option<String>,
    pub name: Option<String>,
    pub text: Option<String>,
    pub bounds: BrowserDomBounds,
    pub attributes: Vec<BrowserDomAttribute>,
    pub attributes_truncated: bool,
    pub styles: Vec<BrowserStyleProperty>,
    pub outer_html: String,
    pub outer_html_truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BrowserLoadingState {
    Loading,
    Interactive,
    Complete,
}

impl BrowserLoadingState {
    #[cfg(feature = "agent-host")]
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Loading => "loading",
            Self::Interactive => "interactive",
            Self::Complete => "complete",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BrowserWaitCondition {
    Locator {
        locator: BrowserLocator,
    },
    Text {
        text: String,
        #[serde(default)]
        exact: bool,
    },
    Url {
        url: String,
        #[serde(default)]
        exact: bool,
    },
    LoadingState {
        state: BrowserLoadingState,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserSnapshot {
    pub target: String,
    pub capture_mode: BrowserCaptureMode,
    pub url: String,
    pub title: String,
    pub loading_state: String,
    pub visible_text: String,
    pub interactive_elements: Vec<InteractiveElement>,
    pub viewport: BrowserViewport,
    pub console_errors: Vec<BrowserConsoleError>,
    pub failed_requests: Vec<BrowserNetworkFailure>,
    #[serde(skip_serializing)]
    pub screenshot_png: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BrowserCaptureMode {
    Viewport,
    FullPage,
}

#[derive(Debug, Clone)]
pub struct BrowserLaunchOptions {
    pub executable: Option<PathBuf>,
    pub startup_timeout: Duration,
}

impl Default for BrowserLaunchOptions {
    fn default() -> Self {
        Self {
            executable: None,
            startup_timeout: DEFAULT_STARTUP_TIMEOUT,
        }
    }
}
