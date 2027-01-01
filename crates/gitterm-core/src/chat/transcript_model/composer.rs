//! Disposable composer projection, with acknowledged settings and catalog pickers.
use gitterm_core::chat::{
    state::{AgentEvent, EventEffects, PromptStatus, State},
    types::{AgentSessionState, HarnessEvent, ItemKind},
};

#[derive(Debug, Clone)]
pub struct QueuedRow {
    pub id: String,
    pub text: String,
    pub status: PromptStatus,
    pub withdraw_pending: bool,
}
impl QueuedRow {
    pub fn withdrawable(&self) -> bool {
        !self.withdraw_pending
            && matches!(self.status, PromptStatus::Pending | PromptStatus::Queued)
    }
}

/// Iced's `.queued-tag` inside a queued bubble: its line and its `×`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedTag {
    pub id: String,
    pub label: String,
    /// `Some(enabled)` while the bubble shows the `×`.
    pub withdraw: Option<bool>,
    pub tooltip: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashCommand {
    pub name: String,
    pub description: String,
    pub argument_hint: String,
}
impl SlashCommand {
    /// Iced's row name: `/name` plus the argument hint when there is one.
    pub fn label(&self) -> String {
        if self.argument_hint.is_empty() {
            format!("/{}", self.name)
        } else {
            format!("/{} {}", self.name, self.argument_hint)
        }
    }
    /// Iced's row `title`; a command without a description has none.
    pub fn tooltip(&self) -> Option<&str> {
        Some(self.description.as_str()).filter(|text| !text.is_empty())
    }
}

/// One entry of Iced's checkout menu: a label, its detail line and the directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutChoice {
    pub label: String,
    pub detail: String,
    pub path: String,
}

pub const MODE_TOOLTIP: &str = "Permission mode (Shift+Tab in the message box cycles)";
pub const REVIEW_TOOLTIP: &str =
    "Ask a Claude subagent or Codex to review this checkout, or consult them";
pub const CHECKOUT_LOCKED_REASON: &str = "Set when the chat started; start a new chat to change it";
pub const NOT_IN_PREVIEW: &str = "not available in preview";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModeTone {
    Muted,
    Accent,
    Result,
    Warn,
    Error,
}

pub fn mode_tone(mode: &str) -> ModeTone {
    match mode {
        "acceptEdits" => ModeTone::Accent,
        "plan" => ModeTone::Result,
        "auto" => ModeTone::Warn,
        "dontAsk" | "bypassPermissions" => ModeTone::Error,
        _ => ModeTone::Muted,
    }
}

fn iced_model_label(
    value: &str,
    backend: Option<gitterm_core::chat::types::AgentBackend>,
    models: Option<&[serde_json::Value]>,
) -> String {
    use gitterm_core::chat::types::AgentBackend;
    let is_acp = matches!(backend, Some(AgentBackend::Acp(_)));
    if is_acp {
        if value == "default" {
            return match backend {
                Some(AgentBackend::Acp(agent)) => format!("{} default", agent.label()),
                _ => value.into(),
            };
        }
        return models
            .and_then(|models| {
                models
                    .iter()
                    .find(|info| info["value"] == value)
                    .and_then(|info| info["displayName"].as_str())
            })
            .unwrap_or(value)
            .into();
    }

    let base = value.strip_suffix("[1m]").unwrap_or(value);
    let Some(models) = models else {
        return if base == "default" {
            "Claude settings".into()
        } else {
            base.into()
        };
    };
    let fallback = [
        ("default", "Default", "Your Claude settings decide"),
        ("opus", "Opus", ""),
        ("sonnet", "Sonnet", ""),
        ("haiku", "Haiku", ""),
        ("fable", "Fable", ""),
    ];
    let info = models.iter().find(|info| info["value"] == base);
    let fallback_info = if models.is_empty() {
        fallback
            .iter()
            .find(|(fallback_value, _, _)| *fallback_value == base)
            .map(|(_, display_name, description)| (*display_name, *description))
    } else {
        None
    };
    let display_name = info
        .and_then(|info| info["displayName"].as_str())
        .or(fallback_info.map(|(display_name, _)| display_name));
    let description = info
        .and_then(|info| info["description"].as_str())
        .or(fallback_info.map(|(_, description)| description));
    if base == "default" {
        return description
            .map(|description| {
                let end = [" · ", " — ", " - "]
                    .iter()
                    .filter_map(|separator| description.find(separator))
                    .min()
                    .unwrap_or(description.len());
                description[..end].trim()
            })
            .filter(|description| !description.is_empty())
            .unwrap_or("Claude settings")
            .into();
    }
    display_name.unwrap_or(base).into()
}

/// Values shown by the chips before the process exists. The shell captures
/// these once for launch; subsequent choices go through acknowledged commands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchSettings {
    pub model: String,
    pub permission_mode: String,
    pub effort: Option<String>,
}
impl Default for LaunchSettings {
    fn default() -> Self {
        Self {
            model: "default".into(),
            permission_mode: "default".into(),
            effort: None,
        }
    }
}

#[derive(Debug, Default)]
pub struct ComposerState {
    pub queue: Vec<QueuedRow>,
    /// Queued prompts the harness's exit left unsent (Iced's `dropQueued`).
    exited_unsent: std::collections::HashSet<String>,
    pub pending_request: bool,
    pub streaming: bool,
    pub status: String,
    pub model: String,
    pub mode: String,
    pub mode_value: String,
    pub effort: String,
    pub checkout: String,
    pub checkout_path: Option<String>,
    pub commands: Vec<SlashCommand>,
    pub commands_ready: bool,
    pub notice: Option<String>,
    pub catalog: crate::chat::transcript_model::pickers::Catalog,
    pub picker: Option<crate::chat::transcript_model::pickers::Picker>,
    pub pending_setting: Option<gitterm_core::chat::types::SettingChange>,
    pub backend: Option<gitterm_core::chat::types::AgentBackend>,
    /// Picks made before the session was ready. They show as the chip value at
    /// once and are sent when it starts, as Iced applies a pre-start choice.
    pub prestart: Vec<gitterm_core::chat::types::SettingChange>,
    /// One picker change is in flight; the next waits for its acknowledgement.
    pub prestart_sent: bool,
    pub confirmed: gitterm_core::chat::state::AcknowledgedSettings,
    pub model_tooltip: String,
    pub guidelines_status: Option<bool>,
    pub effort_tooltip: String,
    /// Why the checkout can no longer change; `None` until the chat has started.
    pub checkout_locked: Option<String>,
    pub checkout_choices: Vec<CheckoutChoice>,
    /// Preview shows a pick that Iced would persist as `<label> · not available in preview`.
    pub checkout_notice: Option<String>,
    started_at_ms: Option<u64>,
    ended_at_ms: Option<u64>,
    /// Iced's __replay omits elapsed time until a new live turn starts.
    pub activity_replayed: bool,
    output_tokens: Option<u64>,
    cost_usd: Option<f64>,
    pub slash_index: usize,
    pub slash_dismissed: bool,
}
pub const GUIDELINES_TOOLTIP: &str = "GitTerm adds its change guidelines to this agent's system prompt (workspace settings switch them off)";

impl ComposerState {
    pub fn launch_settings(&self) -> LaunchSettings {
        use gitterm_core::chat::types::SettingChange;
        let mut settings = LaunchSettings {
            model: self
                .confirmed
                .model
                .clone()
                .unwrap_or_else(|| "default".into()),
            permission_mode: self
                .confirmed
                .mode
                .clone()
                .unwrap_or_else(|| "default".into()),
            effort: self
                .confirmed
                .effort
                .as_ref()
                .and_then(|effort| effort.effort.clone()),
        };
        for change in &self.prestart {
            match change {
                SettingChange::Model(value) => settings.model = value.clone(),
                SettingChange::Mode(value) => settings.permission_mode = value.clone(),
                SettingChange::Effort(value) => settings.effort = value.clone(),
            }
        }
        settings
    }

    /// Iced's `harnessName()`.
    fn harness_name(&self) -> &'static str {
        match self.backend {
            Some(gitterm_core::chat::types::AgentBackend::Claude) => "Claude",
            Some(gitterm_core::chat::types::AgentBackend::Pi) => "the agent",
            Some(gitterm_core::chat::types::AgentBackend::Acp(agent)) => agent.label(),
            None => "the agent",
        }
    }
    pub fn withdraw_tooltip(&self) -> String {
        format!(
            "Withdraw this message ({} keeps working)",
            self.harness_name()
        )
    }

    /// Iced's `queuedText()`.
    fn queued_text(&self) -> String {
        match self.backend {
            Some(gitterm_core::chat::types::AgentBackend::Acp(agent)) => {
                format!("Queued · sent when {} finishes this turn", agent.label())
            }
            _ => "Queued · Claude reads it at its next step".into(),
        }
    }
    /// The tag Iced shows on a bubble while its message is queued; none once
    /// it is delivered or withdrawn. Read-only leaves the `×` inert.
    pub fn queued_tag(&self, id: &str, read_only: bool) -> Option<QueuedTag> {
        let row = self.queue.iter().find(|row| row.id == id)?;
        let (label, withdraw) = match row.status {
            _ if row.withdraw_pending => ("Withdrawing…".into(), Some(false)),
            PromptStatus::Pending | PromptStatus::Queued => {
                (self.queued_text(), Some(!read_only && row.withdrawable()))
            }
            PromptStatus::Unsent if self.exited_unsent.contains(id) => {
                (format!("Not sent: {} exited before reading it", self.harness_name()), None)
            }
            PromptStatus::Unsent => ("Not sent".into(), None),
            PromptStatus::Uncertain => ("Delivery uncertain: the agent may have read this message. Check the conversation before sending it again.".into(), None),
            PromptStatus::Started | PromptStatus::Completed | PromptStatus::Cancelled => return None,
        };
        Some(QueuedTag {
            id: id.into(),
            label,
            withdraw,
            tooltip: self.withdraw_tooltip(),
        })
    }

    /// Iced's `title` for a chip; the checkout one adds its lock reason below the path.
    pub fn chip_tooltip(&self, id: &str, read_only: Option<&str>) -> Option<String> {
        match id {
            "review" => Some(REVIEW_TOOLTIP.into()),
            "model" => Some(self.model_tooltip.clone()),
            "effort" => Some(self.effort_tooltip.clone()),
            "mode" => Some(MODE_TOOLTIP.into()),
            "checkout" => Some(format!(
                "{}\n{}",
                self.checkout_path.as_deref().unwrap_or_default(),
                read_only
                    .map(str::to_owned)
                    .or_else(|| self.checkout_locked.clone())
                    .unwrap_or_else(|| "Where this chat runs".into())
            )),
            _ => None,
        }
    }
    /// Iced sets the Send title only while it can queue a message.
    pub fn send_tooltip(&self, blocked: bool) -> Option<String> {
        (self.streaming && !blocked).then(|| match self.backend {
            Some(gitterm_core::chat::types::AgentBackend::Acp(agent)) => format!(
                "{} is working: the message is queued and sent when this turn ends",
                agent.label()
            ),
            _ => "Claude is working: the message is queued and Claude reads it at its next step"
                .to_string(),
        })
    }
    fn is_acp(&self) -> bool {
        matches!(
            self.backend,
            Some(gitterm_core::chat::types::AgentBackend::Acp(_))
        )
    }
    pub fn project(&mut self, state: &State, effects: Option<&EventEffects>) {
        let was_pending = self.pending_setting.is_some();
        let mut acknowledged = state.acknowledged.clone();
        for change in &self.prestart {
            use gitterm_core::chat::types::SettingChange as C;
            match change {
                C::Model(value) => acknowledged.model = Some(value.clone()),
                C::Mode(value) => acknowledged.mode = Some(value.clone()),
                C::Effort(value) => {
                    acknowledged.effort = Some(gitterm_core::chat::state::ConfirmedEffort {
                        effort: value.clone(),
                        applied: None,
                    })
                }
            }
        }
        self.catalog = crate::chat::transcript_model::pickers::Catalog::project_with(
            state,
            &acknowledged,
            self.is_acp(),
        );
        self.pending_setting = state.pending_change().cloned();
        if was_pending && self.pending_setting.is_none() && self.prestart_sent {
            self.prestart_sent = false;
            if !self.prestart.is_empty() {
                self.prestart.remove(0);
            }
        }
        self.confirmed = state.acknowledged.clone();
        if (was_pending && self.pending_setting.is_none())
            || self.picker.is_some_and(|picker| {
                picker != crate::chat::transcript_model::pickers::Picker::Checkout
                    && self.catalog.options(picker).is_empty()
            })
            || effects.is_some_and(|effects| {
                !effects.notices.is_empty() || effects.settings_changed.is_some()
            })
        {
            self.picker = None;
        }
        self.pending_request = state.has_pending_requests();
        self.streaming = matches!(state.state, AgentSessionState::Streaming);
        let was_streaming = self.started_at_ms.is_some() && self.ended_at_ms.is_none();
        let mut reset = state.conversation.is_empty();
        let mut activity = "Working".to_string();
        let mut pending_activity = "Needs you".to_string();
        let mut started = None;
        let mut ended = None;
        let mut completed = None;
        self.output_tokens = None;
        self.cost_usd = None;
        for event in &state.conversation {
            match event {
                AgentEvent::Other(value) if value["kind"] == "turn_timing" => {
                    if let Some(ms) = value["start_ms"].as_u64() {
                        started = Some(ms);
                        ended = None;
                    }
                    if let Some(ms) = value["end_ms"].as_u64() {
                        ended = Some(ms);
                    }
                }
                AgentEvent::Harness(HarnessEvent::TurnStarted { .. }) => {
                    activity = "Working".into();
                    completed = None;
                    self.output_tokens = None;
                    self.cost_usd = None;
                }
                AgentEvent::Harness(HarnessEvent::TurnCompleted {
                    status,
                    usage,
                    cost_usd,
                    ..
                }) => {
                    completed = Some(match status {
                        gitterm_core::chat::types::TurnStatus::Completed => "Done",
                        gitterm_core::chat::types::TurnStatus::Interrupted => "Interrupted",
                        gitterm_core::chat::types::TurnStatus::Failed(_) => "Failed",
                    });
                    self.output_tokens = usage["output_tokens"].as_u64();
                    self.cost_usd = *cost_usd;
                }
                AgentEvent::Harness(HarnessEvent::ThinkingDelta(_)) => activity = "Thinking".into(),
                AgentEvent::Harness(HarnessEvent::TextDelta(_)) => activity = "Responding".into(),
                AgentEvent::Harness(HarnessEvent::ItemStarted {
                    kind: ItemKind::ToolCall { name, .. },
                    ..
                }) => activity = format!("Running {name}"),
                AgentEvent::Harness(HarnessEvent::ItemCompleted { .. }) => {
                    activity = "Working".into()
                }
                AgentEvent::Harness(HarnessEvent::RuntimeRequest {
                    request_id, kind, ..
                }) if state.pending_requests.contains(request_id) => {
                    pending_activity = match kind {
                        gitterm_core::chat::types::RuntimeRequestKind::Question { .. } => {
                            "Waiting for your answer".into()
                        }
                        gitterm_core::chat::types::RuntimeRequestKind::Permission {
                            tool_name,
                            ..
                        } => format!("Waiting for approval: {tool_name}"),
                    };
                }
                AgentEvent::Harness(HarnessEvent::ConversationReset { .. }) => {
                    activity = "Working".into();
                    reset = true;
                    started = None;
                    ended = None;
                    completed = None;
                    self.output_tokens = None;
                    self.cost_usd = None;
                }
                _ => {}
            }
        }
        self.started_at_ms = started.or_else(|| {
            if self.streaming {
                if was_streaming {
                    self.started_at_ms
                } else {
                    Some(now_ms())
                }
            } else if !reset {
                self.started_at_ms
            } else {
                None
            }
        });
        self.ended_at_ms = ended.or_else(|| {
            if self.streaming || reset {
                None
            } else {
                self.ended_at_ms.or_else(|| was_streaming.then(now_ms))
            }
        });
        self.status = if self.pending_request {
            pending_activity
        } else {
            match &state.state {
                AgentSessionState::Idle => completed
                    .unwrap_or(if self.started_at_ms.is_some() {
                        "Done"
                    } else {
                        "Ready"
                    })
                    .into(),
                AgentSessionState::Streaming => activity,
                AgentSessionState::Stopped => completed.unwrap_or("Stopped").into(),
                AgentSessionState::Errored(error) => format!("Failed · {error}"),
            }
        };
        let ready = state
            .conversation
            .iter()
            .rev()
            .find_map(|event| match event {
                AgentEvent::Harness(HarnessEvent::Ready { models, modes, .. }) => {
                    Some((models, modes))
                }
                _ => None,
            });
        let confirmed_model = acknowledged.model.as_deref();
        let base_model = confirmed_model.map(|value| {
            if self.is_acp() {
                value
            } else {
                value.strip_suffix("[1m]").unwrap_or(value)
            }
        });
        let model_label = |value: &str| {
            iced_model_label(
                value,
                self.backend,
                ready.map(|(models, _)| models.as_slice()),
            )
        };
        // Iced's chips read `current → requested…` while one change is pending.
        use gitterm_core::chat::types::SettingChange as Change;
        let pending = state.pending_change();
        let pending_model = match pending {
            Some(Change::Model(value)) => Some(model_label(if self.is_acp() {
                value
            } else {
                value.strip_suffix("[1m]").unwrap_or(value)
            })),
            _ => None,
        };
        self.model = base_model.map_or_else(|| "Model".into(), model_label);
        if let Some(requested) = pending_model {
            self.model = format!("{} → {requested}…", self.model);
        }
        let mode_label = |value: &str| -> String {
            {
                ready
                    .and_then(|(_, modes)| modes.iter().find(|info| info["value"] == value))
                    .and_then(|info| info["displayName"].as_str())
                    .unwrap_or(match value {
                        "default" => "Default",
                        "acceptEdits" => "Accept edits",
                        "plan" => "Plan mode",
                        "auto" => "Auto mode",
                        "dontAsk" => "Don't ask",
                        "bypassPermissions" => "Bypass permissions",
                        other => other,
                    })
                    .into()
            }
        };
        self.mode_value = acknowledged.mode.clone().unwrap_or_default();
        self.mode = acknowledged
            .mode
            .as_deref()
            .map_or_else(|| "Mode".into(), mode_label);
        if let Some(Change::Mode(requested)) = pending {
            self.mode = format!("{} → {}…", self.mode, mode_label(requested));
        }
        self.effort = acknowledged.effort.as_ref().map_or_else(
            || "Effort".into(),
            |effort| {
                let mut label =
                    crate::chat::transcript_model::pickers::effort_name(effort.effort.as_deref())
                        .to_string();
                let supported = self
                    .catalog
                    .efforts
                    .iter()
                    .any(|row| matches!(row.change, Change::Effort(_)));
                if supported {
                    if let Some(Change::Effort(requested)) = pending {
                        label.push_str(&format!(
                            " → {}…",
                            crate::chat::transcript_model::pickers::effort_name(
                                requested.as_deref()
                            )
                        ));
                    }
                }
                let context = if confirmed_model.is_some_and(|value| value.ends_with("[1m]")) {
                    "1M"
                } else {
                    "200k"
                };
                if self.is_acp() {
                    label
                } else if supported {
                    format!("{label} · {context}")
                } else {
                    context.into()
                }
            },
        );
        // The reducer owns the acknowledged path; the host's current-checkout
        // label is stable even when its absolute path changes.
        self.checkout = "Current checkout".into();
        self.checkout_locked = (state.session_id.is_some()
            || state.conversation.iter().any(|event| {
                matches!(event, AgentEvent::Harness(HarnessEvent::TurnStarted { .. }))
                    || matches!(event, AgentEvent::Other(value) if value["type"] == "user_prompt")
            }))
        .then(|| CHECKOUT_LOCKED_REASON.to_string());
        self.model_tooltip = format!("Model: {}", confirmed_model.unwrap_or_default());
        let effort_supported = self.catalog.efforts.iter().any(|row| {
            matches!(
                row.change,
                gitterm_core::chat::types::SettingChange::Effort(_)
            )
        });
        self.effort_tooltip = {
            let mut text = if !effort_supported {
                "This model has no effort setting".to_string()
            } else {
                let mut text = "Effort".to_string();
                if let Some(effort) = &acknowledged.effort {
                    if effort.effort.is_none() {
                        if let Some(applied) = &effort.applied {
                            text.push_str(&format!(" (auto runs at {applied})"));
                        }
                    }
                }
                text
            };
            if !self.is_acp() {
                let context = if confirmed_model.is_some_and(|value| value.ends_with("[1m]")) {
                    "1M"
                } else {
                    "200k"
                };
                text.push_str(&format!(" · context window {context}"));
            }
            text
        };
        self.checkout_path = state
            .checkout
            .as_ref()
            .map(|path| path.display().to_string());
        // Core marks the exit's queue Unsent; a prompt refused earlier keeps plain "Not sent".
        let waiting: Vec<_> = self
            .queue
            .iter()
            .filter(|row| matches!(row.status, PromptStatus::Pending | PromptStatus::Queued))
            .map(|row| row.id.clone())
            .collect();
        self.queue = state
            .queued_prompts
            .iter()
            .map(|(id, queued)| QueuedRow {
                id: id.clone(),
                text: queued.prompt.text.clone(),
                status: queued.status,
                withdraw_pending: queued.withdraw_pending,
            })
            .collect();
        if effects.is_some_and(|effects| effects.process_exited) {
            self.exited_unsent.extend(waiting.into_iter().filter(|id| {
                self.queue
                    .iter()
                    .any(|row| &row.id == id && row.status == PromptStatus::Unsent)
            }));
        }
        self.commands_ready = ready.is_some();
        self.commands = state
            .conversation
            .iter()
            .rev()
            .find_map(|event| match event {
                AgentEvent::Harness(HarnessEvent::Ready { commands, .. }) => Some(
                    commands
                        .iter()
                        .filter_map(|value| {
                            let name = value["name"].as_str()?.trim_start_matches('/');
                            if name.is_empty()
                                || name.chars().any(|c| c.is_whitespace() || c.is_control())
                            {
                                return None;
                            }
                            Some(SlashCommand {
                                name: name.into(),
                                description: value["description"]
                                    .as_str()
                                    .unwrap_or_default()
                                    .into(),
                                argument_hint: value["argumentHint"]
                                    .as_str()
                                    .unwrap_or_default()
                                    .into(),
                            })
                        })
                        .collect(),
                ),
                _ => None,
            })
            .unwrap_or_default();
        if let Some(effects) = effects {
            if !effects.notices.is_empty() {
                self.notice = Some(effects.notices.join("\n"));
            }
        }
    }

    /// The same chip sequence as agent_chat.html.
    pub fn chips(&self) -> [(&'static str, String); 6] {
        [
            ("review", "Review / Consult…".into()),
            ("model", self.model.clone()),
            ("effort", self.effort.clone()),
            ("mode", self.mode.clone()),
            (
                "checkout",
                self.checkout_notice
                    .clone()
                    .unwrap_or_else(|| self.checkout.clone()),
            ),
            (
                "guidelines",
                match self.guidelines_status {
                    Some(true) => "guidelines on",
                    Some(false) => "guidelines off",
                    None => "guidelines",
                }
                .into(),
            ),
        ]
    }

    /// Iced leaves `.activity` hidden until activity starts or finishes.
    pub fn activity_visible(&self) -> bool {
        !self.status.is_empty() && self.status != "Ready"
    }

    /// Iced's `__setTabId` names native harnesses; Pi has no harness descriptor.
    pub fn placeholder(&self, read_only: bool) -> String {
        use gitterm_core::chat::types::AgentBackend;
        if read_only {
            return "Read-only chat".into();
        }
        let name = match self.backend {
            Some(AgentBackend::Claude) => "Claude",
            Some(AgentBackend::Acp(agent)) => agent.label(),
            Some(AgentBackend::Pi) | None => "the agent",
        };
        format!("Message {name}... (Enter to send, Shift+Enter for newline)")
    }

    /// Retain the elapsed time when a fresh transcript still has the same turn.
    pub fn restore_activity_clock(&mut self, previous: &Self) {
        self.started_at_ms = previous.started_at_ms;
        self.ended_at_ms = previous.ended_at_ms;
        self.activity_replayed = previous.activity_replayed;
    }

    pub fn status_at(&self, now: u64) -> String {
        let mut status = self.status.clone();
        let mut meta = Vec::new();
        if !self.activity_replayed {
            if let Some(start) = self.started_at_ms {
                meta.push(elapsed(
                    self.ended_at_ms.unwrap_or(now).saturating_sub(start),
                ));
            }
        }
        if let Some(tokens) = self.output_tokens.filter(|tokens| *tokens > 0) {
            meta.push(format!("↓ {tokens} tokens"));
        }
        if let Some(cost) = self.cost_usd {
            meta.push(format!("${cost:.4} session"));
        }
        if !meta.is_empty() {
            status.push(' ');
            status.push_str(&meta.join(" · "));
        }
        status
    }

    pub fn slash_matches(&self, draft: &str) -> Vec<&SlashCommand> {
        if self.slash_dismissed {
            return vec![];
        }
        let Some(prefix) = draft.strip_prefix('/') else {
            return vec![];
        };
        if prefix.chars().any(char::is_whitespace) {
            return vec![];
        }
        let query = prefix.to_lowercase();
        let mut matches: Vec<_> = self
            .commands
            .iter()
            .filter(|command| command.name.to_lowercase().contains(&query))
            .collect();
        // Stable sort keeps the harness order within Iced's exact/prefix/within groups.
        matches.sort_by_key(|command| {
            let name = command.name.to_lowercase();
            if name == query {
                0
            } else if name.starts_with(&query) {
                1
            } else {
                2
            }
        });
        matches
    }

    pub fn slash_key(&mut self, draft: &str, key: &str) -> SlashOutcome {
        let matches = self.slash_matches(draft);
        if matches.is_empty() {
            return SlashOutcome::Ignored;
        }
        let count = matches.len();
        let index = self.slash_index.min(count - 1);
        match key {
            "down" => self.slash_index = (index + 1) % count,
            "up" => self.slash_index = (index + count - 1) % count,
            "escape" => self.slash_dismissed = true,
            "tab" | "enter" => {
                return SlashOutcome::Fill {
                    name: matches[index].name.clone(),
                    submit: key == "enter" && matches[index].argument_hint.is_empty(),
                };
            }
            _ => return SlashOutcome::Ignored,
        }
        SlashOutcome::Handled
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum SlashOutcome {
    Ignored,
    Handled,
    Fill { name: String, submit: bool },
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn elapsed(ms: u64) -> String {
    if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.)
    } else {
        format!("{}m {}s", ms / 60_000, ms / 1000 % 60)
    }
}

#[cfg(test)]
mod tests;
