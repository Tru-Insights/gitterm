//! UniFFI conversion only; voice behavior belongs to gitterm-core.
use crate::{PromptKind, PromptView};
use gitterm_core::chat::voice as core;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum VoiceCommandView {
    Allow,
    Deny,
    Option(u32),
    Stop,
    Cancel,
    Send(String),
    Ignored,
}
#[derive(Debug, Clone, uniffi::Enum)]
pub enum VoiceInput {
    SpeechStarted,
    PromptChanged(Option<PromptView>),
    Speak(String),
    SpeechPaused { at_ms: u64 },
    Tick { now_ms: u64 },
    Transcript(String),
    ReplyStarted,
    ReplyReadyToSpeak,
    SpeakingFinished,
    UserInterrupted,
}
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum VoiceAction {
    StartListening,
    StopListening,
    Send(String),
    Speak(String),
    StopSpeaking,
    Apply(VoiceCommandView),
    Confirm(String),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum VoiceState {
    Listening,
    Holding,
    Sending,
    WaitingForReply,
    Speaking,
}
#[derive(Debug, Clone, uniffi::Record)]
pub struct SpeechView {
    pub key: String,
    pub text: String,
}
impl From<core::Speech> for SpeechView {
    fn from(value: core::Speech) -> Self {
        Self {
            key: value.key,
            text: value.text,
        }
    }
}
fn pending(prompt: PromptView) -> core::PendingPrompt {
    match prompt.kind {
        PromptKind::Permission { .. } => core::PendingPrompt::Permission,
        PromptKind::Question { options, .. } => core::PendingPrompt::Question { options },
    }
}
pub(crate) fn prompt_text(prompt: &PromptView) -> String {
    core::prompt_speech(match &prompt.kind {
        PromptKind::Permission { tool_name, summary } => {
            core::SpeechPrompt::Permission { tool_name, summary }
        }
        PromptKind::Question { question, options } => {
            core::SpeechPrompt::Question { question, options }
        }
    })
}
#[uniffi::export]
pub fn interpret_voice(utterance: String, prompt: Option<PromptView>) -> VoiceCommandView {
    core::interpret(&utterance, prompt.map(pending).as_ref()).into()
}
#[uniffi::export]
pub fn voice_confirmation(command: VoiceCommandView, prompt: Option<PromptView>) -> Option<String> {
    core::confirmation(&command.into(), prompt.map(pending).as_ref())
}
#[derive(uniffi::Object)]
pub struct VoiceSession {
    inner: Mutex<core::HandsFree>,
}
#[uniffi::export]
impl VoiceSession {
    #[uniffi::constructor]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(core::HandsFree::new()),
        })
    }
    pub fn handle(&self, input: VoiceInput) -> Vec<VoiceAction> {
        self.inner
            .lock()
            .expect("voice session lock")
            .handle(input.into())
            .into_iter()
            .map(Into::into)
            .collect()
    }
    pub fn state(&self) -> VoiceState {
        match self.inner.lock().expect("voice session lock").state() {
            core::HandsFreeState::Listening => VoiceState::Listening,
            core::HandsFreeState::Holding => VoiceState::Holding,
            core::HandsFreeState::Sending => VoiceState::Sending,
            core::HandsFreeState::WaitingForReply => VoiceState::WaitingForReply,
            core::HandsFreeState::Speaking => VoiceState::Speaking,
        }
    }
}
impl From<VoiceCommandView> for core::VoiceCommand {
    fn from(value: VoiceCommandView) -> Self {
        match value {
            VoiceCommandView::Allow => core::VoiceCommand::Allow,
            VoiceCommandView::Deny => core::VoiceCommand::Deny,
            VoiceCommandView::Option(index) => core::VoiceCommand::Option(index as _),
            VoiceCommandView::Stop => core::VoiceCommand::Stop,
            VoiceCommandView::Cancel => core::VoiceCommand::Cancel,
            VoiceCommandView::Send(text) => core::VoiceCommand::Send(text),
            VoiceCommandView::Ignored => core::VoiceCommand::Ignored,
        }
    }
}
impl From<core::VoiceCommand> for VoiceCommandView {
    fn from(value: core::VoiceCommand) -> Self {
        match value {
            core::VoiceCommand::Allow => VoiceCommandView::Allow,
            core::VoiceCommand::Deny => VoiceCommandView::Deny,
            core::VoiceCommand::Option(index) => VoiceCommandView::Option(index as _),
            core::VoiceCommand::Stop => VoiceCommandView::Stop,
            core::VoiceCommand::Cancel => VoiceCommandView::Cancel,
            core::VoiceCommand::Send(text) => VoiceCommandView::Send(text),
            core::VoiceCommand::Ignored => VoiceCommandView::Ignored,
        }
    }
}
impl From<VoiceInput> for core::HandsFreeInput {
    fn from(value: VoiceInput) -> Self {
        match value {
            VoiceInput::SpeechStarted => core::HandsFreeInput::SpeechStarted,
            VoiceInput::PromptChanged(prompt) => {
                core::HandsFreeInput::PromptChanged(prompt.map(pending))
            }
            VoiceInput::Speak(text) => core::HandsFreeInput::Speak(text),
            VoiceInput::SpeechPaused { at_ms } => core::HandsFreeInput::SpeechPaused { at_ms },
            VoiceInput::Tick { now_ms } => core::HandsFreeInput::Tick { now_ms },
            VoiceInput::Transcript(text) => core::HandsFreeInput::Transcript(text),
            VoiceInput::ReplyStarted => core::HandsFreeInput::ReplyStarted,
            VoiceInput::ReplyReadyToSpeak => core::HandsFreeInput::ReplyReadyToSpeak,
            VoiceInput::SpeakingFinished => core::HandsFreeInput::SpeakingFinished,
            VoiceInput::UserInterrupted => core::HandsFreeInput::UserInterrupted,
        }
    }
}
impl From<core::HandsFreeAction> for VoiceAction {
    fn from(value: core::HandsFreeAction) -> Self {
        match value {
            core::HandsFreeAction::StartListening => VoiceAction::StartListening,
            core::HandsFreeAction::StopListening => VoiceAction::StopListening,
            core::HandsFreeAction::Send(text) => VoiceAction::Send(text),
            core::HandsFreeAction::Speak(text) => VoiceAction::Speak(text),
            core::HandsFreeAction::StopSpeaking => VoiceAction::StopSpeaking,
            core::HandsFreeAction::Apply(command) => VoiceAction::Apply(command.into()),
            core::HandsFreeAction::Confirm(text) => VoiceAction::Confirm(text),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn permission() -> PromptView {
        PromptView {
            request_id: "p".into(),
            kind: PromptKind::Permission {
                tool_name: "Bash".into(),
                summary: "cargo test".into(),
            },
        }
    }
    #[test]
    fn bridge_interprets_and_confirms_without_changing_core_commands() {
        assert_eq!(
            interpret_voice("allow".into(), Some(permission())),
            VoiceCommandView::Allow
        );
        assert_eq!(
            voice_confirmation(VoiceCommandView::Allow, Some(permission())),
            Some("Allowing".into())
        );
        assert_eq!(
            prompt_text(&permission()),
            "Claude wants to Bash: cargo test. Allow or deny?"
        );
        let question = PromptView {
            request_id: "q".into(),
            kind: PromptKind::Question {
                question: "Which fruit?".into(),
                options: vec!["Red apple".into(), "Blue berry".into()],
            },
        };
        assert_eq!(
            interpret_voice("option two".into(), Some(question.clone())),
            VoiceCommandView::Option(1)
        );
        assert_eq!(
            voice_confirmation(VoiceCommandView::Option(1), Some(question.clone())),
            Some("Option 2: Blue berry".into())
        );
        assert_eq!(
            prompt_text(&question),
            "Which fruit? Option 1: Red apple. Option 2: Blue berry."
        );
    }
    #[test]
    fn session_converts_pause_cancel_confirmation_and_barge_in() {
        let session = VoiceSession::new();
        session.handle(VoiceInput::Transcript("hello".into()));
        session.handle(VoiceInput::SpeechPaused { at_ms: 100 });
        assert!(session.handle(VoiceInput::Tick { now_ms: 1599 }).is_empty());
        assert_eq!(
            session.handle(VoiceInput::Tick { now_ms: 1600 }),
            vec![
                VoiceAction::StopListening,
                VoiceAction::Send("hello".into())
            ]
        );
        assert!(session.handle(VoiceInput::Tick { now_ms: 3100 }).is_empty());
        assert_eq!(session.state(), VoiceState::Sending);
        assert_eq!(
            session.handle(VoiceInput::Speak("Done.".into())),
            vec![VoiceAction::Speak("Done.".into())]
        );
        assert_eq!(
            session.handle(VoiceInput::SpeechStarted),
            vec![VoiceAction::StopSpeaking, VoiceAction::StartListening]
        );
        session.handle(VoiceInput::Transcript("cancel".into()));
        session.handle(VoiceInput::SpeechPaused { at_ms: 4000 });
        assert_eq!(
            session.handle(VoiceInput::Tick { now_ms: 5500 }),
            vec![VoiceAction::StopListening, VoiceAction::StartListening]
        );
        session.handle(VoiceInput::PromptChanged(Some(permission())));
        session.handle(VoiceInput::Transcript("allow".into()));
        session.handle(VoiceInput::SpeechPaused { at_ms: 6000 });
        assert_eq!(
            session.handle(VoiceInput::Tick { now_ms: 7500 }),
            vec![
                VoiceAction::Confirm("Allowing".into()),
                VoiceAction::Apply(VoiceCommandView::Allow)
            ]
        );
    }
}
