//! Frontend-independent voice command interpretation and hands-free turn rules.

use serde::{Deserialize, Serialize};

/// Silence duration required before a hands-free utterance is sent.
pub const PAUSE_TO_SEND_MS: u64 = 1_500;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum VoiceCommand {
    Allow,
    Deny,
    Option(usize),
    Stop,
    Cancel,
    Send(String),
    Ignored,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PendingPrompt {
    Permission,
    Question { options: Vec<String> },
}

/// Interpret a complete recognized utterance in the context of any pending prompt.
pub fn interpret(utterance: &str, pending: Option<&PendingPrompt>) -> VoiceCommand {
    let normalized = normalize(utterance);
    if normalized.is_empty() {
        return VoiceCommand::Ignored;
    }

    match pending {
        Some(PendingPrompt::Permission) => match normalized.as_str() {
            "allow" | "yes" | "approve" | "go ahead" => VoiceCommand::Allow,
            "deny" | "no" | "reject" | "don t" => VoiceCommand::Deny,
            _ => VoiceCommand::Ignored,
        },
        Some(PendingPrompt::Question { options }) => {
            if let Some(index) = option_index(&normalized, options.len()) {
                return VoiceCommand::Option(index);
            }

            let matches: Vec<usize> = options
                .iter()
                .enumerate()
                .filter_map(|(index, label)| (normalize(label) == normalized).then_some(index))
                .collect();
            match matches.as_slice() {
                [index] => VoiceCommand::Option(*index),
                _ => VoiceCommand::Ignored,
            }
        }
        None => match normalized.as_str() {
            "cancel" => VoiceCommand::Cancel,
            "stop" | "stop the turn" => VoiceCommand::Stop,
            _ => VoiceCommand::Send(utterance.trim().to_owned()),
        },
    }
}

/// Return a short spoken confirmation for an actionable voice command.
pub fn confirmation(command: &VoiceCommand, pending: Option<&PendingPrompt>) -> Option<String> {
    match command {
        VoiceCommand::Allow => Some("Allowing".to_owned()),
        VoiceCommand::Deny => Some("Denying".to_owned()),
        VoiceCommand::Option(index) => match pending {
            Some(PendingPrompt::Question { options }) => options
                .get(*index)
                .map(|label| format!("Option {}: {label}", index + 1)),
            _ => None,
        },
        VoiceCommand::Stop => Some("Stopping".to_owned()),
        VoiceCommand::Cancel => Some("Cancelled".to_owned()),
        VoiceCommand::Send(_) | VoiceCommand::Ignored => None,
    }
}

fn option_index(utterance: &str, option_count: usize) -> Option<usize> {
    let number = match utterance {
        "one" | "1" | "the first one" | "option one" | "option 1" => 0,
        "two" | "2" | "the second one" | "option two" | "option 2" => 1,
        "three" | "3" | "the third one" | "option three" | "option 3" => 2,
        "four" | "4" | "the fourth one" | "option four" | "option 4" => 3,
        "five" | "5" | "the fifth one" | "option five" | "option 5" => 4,
        "six" | "6" | "the sixth one" | "option six" | "option 6" => 5,
        "seven" | "7" | "the seventh one" | "option seven" | "option 7" => 6,
        "eight" | "8" | "the eighth one" | "option eight" | "option 8" => 7,
        "nine" | "9" | "the ninth one" | "option nine" | "option 9" => 8,
        _ => return None,
    };
    (number < option_count).then_some(number)
}

/// Lowercase, trim punctuation, and normalize punctuation between words as spaces.
fn normalize(value: &str) -> String {
    value
        .chars()
        .flat_map(char::to_lowercase)
        .map(|character| {
            if character.is_alphanumeric() || character.is_whitespace() {
                character
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HandsFreeState {
    Listening,
    Holding,
    Sending,
    WaitingForReply,
    Speaking,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HandsFreeInput {
    SpeechStarted,
    SpeechPaused { at_ms: u64 },
    Tick { now_ms: u64 },
    Transcript(String),
    ReplyStarted,
    ReplyReadyToSpeak,
    SpeakingFinished,
    UserInterrupted,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HandsFreeAction {
    StartListening,
    StopListening,
    Send(String),
    Speak(String),
    StopSpeaking,
    Apply(VoiceCommand),
    Confirm(String),
}

/// Deterministic hands-free turn state. The caller supplies all timestamps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandsFree {
    state: HandsFreeState,
    pause_started_at_ms: Option<u64>,
    transcript: String,
}

impl Default for HandsFree {
    fn default() -> Self {
        Self::new()
    }
}

impl HandsFree {
    pub fn new() -> Self {
        Self {
            state: HandsFreeState::Listening,
            pause_started_at_ms: None,
            transcript: String::new(),
        }
    }

    pub fn state(&self) -> HandsFreeState {
        self.state
    }

    pub fn handle(&mut self, input: HandsFreeInput) -> Vec<HandsFreeAction> {
        match input {
            HandsFreeInput::SpeechStarted if self.state == HandsFreeState::Speaking => {
                self.state = HandsFreeState::Listening;
                self.pause_started_at_ms = None;
                self.transcript.clear();
                vec![
                    HandsFreeAction::StopSpeaking,
                    HandsFreeAction::StartListening,
                ]
            }
            HandsFreeInput::UserInterrupted if self.state == HandsFreeState::Speaking => {
                self.state = HandsFreeState::Listening;
                self.pause_started_at_ms = None;
                self.transcript.clear();
                vec![
                    HandsFreeAction::StopSpeaking,
                    HandsFreeAction::StartListening,
                ]
            }
            HandsFreeInput::SpeechStarted if self.state == HandsFreeState::Holding => {
                self.state = HandsFreeState::Listening;
                self.pause_started_at_ms = None;
                vec![]
            }
            HandsFreeInput::SpeechStarted if self.state == HandsFreeState::Listening => vec![],
            HandsFreeInput::SpeechPaused { at_ms } if self.state == HandsFreeState::Listening => {
                self.state = HandsFreeState::Holding;
                self.pause_started_at_ms = Some(at_ms);
                vec![]
            }
            HandsFreeInput::Tick { now_ms } if self.state == HandsFreeState::Holding => {
                let elapsed = now_ms.saturating_sub(self.pause_started_at_ms.unwrap_or(now_ms));
                if elapsed < PAUSE_TO_SEND_MS {
                    return vec![];
                }
                self.pause_started_at_ms = None;
                match interpret(&self.transcript, None) {
                    VoiceCommand::Ignored => {
                        self.state = HandsFreeState::Listening;
                        self.transcript.clear();
                        vec![HandsFreeAction::StartListening]
                    }
                    VoiceCommand::Cancel => {
                        self.state = HandsFreeState::Listening;
                        self.transcript.clear();
                        vec![HandsFreeAction::StartListening]
                    }
                    VoiceCommand::Stop => {
                        self.state = HandsFreeState::Listening;
                        self.transcript.clear();
                        vec![
                            HandsFreeAction::Confirm("Stopping".to_owned()),
                            HandsFreeAction::Apply(VoiceCommand::Stop),
                        ]
                    }
                    VoiceCommand::Send(text) => {
                        self.state = HandsFreeState::Sending;
                        self.transcript.clear();
                        vec![HandsFreeAction::StopListening, HandsFreeAction::Send(text)]
                    }
                    command => {
                        self.state = HandsFreeState::Listening;
                        vec![HandsFreeAction::Apply(command)]
                    }
                }
            }
            HandsFreeInput::Transcript(text)
                if matches!(
                    self.state,
                    HandsFreeState::Listening | HandsFreeState::Holding
                ) =>
            {
                if interpret(&text, None) == VoiceCommand::Cancel {
                    self.transcript.clear();
                    self.pause_started_at_ms = None;
                    self.state = HandsFreeState::Listening;
                    return vec![HandsFreeAction::StartListening];
                }
                self.transcript = text;
                vec![]
            }
            HandsFreeInput::ReplyStarted
                if matches!(
                    self.state,
                    HandsFreeState::Sending | HandsFreeState::WaitingForReply
                ) =>
            {
                self.state = HandsFreeState::WaitingForReply;
                vec![]
            }
            HandsFreeInput::ReplyReadyToSpeak
                if matches!(
                    self.state,
                    HandsFreeState::Sending | HandsFreeState::WaitingForReply
                ) =>
            {
                self.state = HandsFreeState::Speaking;
                vec![]
            }
            HandsFreeInput::SpeakingFinished if self.state == HandsFreeState::Speaking => {
                self.state = HandsFreeState::Listening;
                vec![HandsFreeAction::StartListening]
            }
            _ => vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn permission() -> PendingPrompt {
        PendingPrompt::Permission
    }

    fn question() -> PendingPrompt {
        PendingPrompt::Question {
            options: vec![
                "Red apple".into(),
                "Blue berry".into(),
                "Green grape".into(),
            ],
        }
    }

    #[test]
    fn permission_commands_are_exact_and_other_speech_is_ignored() {
        for word in ["allow", "YES!", "approve", "go ahead"] {
            assert_eq!(interpret(word, Some(&permission())), VoiceCommand::Allow);
        }
        for word in ["deny", "no", "reject", "don't", "don’t"] {
            assert_eq!(interpret(word, Some(&permission())), VoiceCommand::Deny);
        }
        for word in [
            "maybe allow",
            "please approve this",
            "don't stop believing",
            "hello",
        ] {
            assert_eq!(interpret(word, Some(&permission())), VoiceCommand::Ignored);
        }
    }

    #[test]
    fn question_options_support_numbers_ordinals_and_unique_labels() {
        let prompt = question();
        for word in ["option two", "two", "2", "the second one"] {
            assert_eq!(interpret(word, Some(&prompt)), VoiceCommand::Option(1));
        }
        assert_eq!(
            interpret("BLUE, BERRY!", Some(&prompt)),
            VoiceCommand::Option(1)
        );
        assert_eq!(
            interpret("blue--berry", Some(&prompt)),
            VoiceCommand::Option(1)
        );
        assert_eq!(
            interpret("choose the second one", Some(&prompt)),
            VoiceCommand::Ignored
        );
        assert_eq!(
            interpret("option four", Some(&prompt)),
            VoiceCommand::Ignored
        );
        let duplicate = PendingPrompt::Question {
            options: vec!["Same label".into(), "same-label".into()],
        };
        assert_eq!(
            interpret("same label", Some(&duplicate)),
            VoiceCommand::Ignored
        );
    }

    #[test]
    fn no_prompt_commands_only_match_whole_utterances() {
        assert_eq!(interpret("  cancel!!! ", None), VoiceCommand::Cancel);
        assert_eq!(interpret("stop", None), VoiceCommand::Stop);
        assert_eq!(interpret("stop the turn", None), VoiceCommand::Stop);
        assert_eq!(interpret("", None), VoiceCommand::Ignored);
        assert_eq!(interpret(" \n ", None), VoiceCommand::Ignored);
        assert_eq!(
            interpret("don't stop believing", None),
            VoiceCommand::Send("don't stop believing".into())
        );
        assert_eq!(
            interpret("please cancel that", None),
            VoiceCommand::Send("please cancel that".into())
        );
        assert_eq!(
            interpret("  send this  ", None),
            VoiceCommand::Send("send this".into())
        );
    }

    #[test]
    fn confirmations_cover_actionable_commands() {
        let prompt = question();
        assert_eq!(
            confirmation(&VoiceCommand::Allow, None),
            Some("Allowing".into())
        );
        assert_eq!(
            confirmation(&VoiceCommand::Deny, None),
            Some("Denying".into())
        );
        assert_eq!(
            confirmation(&VoiceCommand::Option(1), Some(&prompt)),
            Some("Option 2: Blue berry".into())
        );
        assert_eq!(confirmation(&VoiceCommand::Option(9), Some(&prompt)), None);
        assert_eq!(confirmation(&VoiceCommand::Option(1), None), None);
        assert_eq!(
            confirmation(&VoiceCommand::Stop, None),
            Some("Stopping".into())
        );
        assert_eq!(
            confirmation(&VoiceCommand::Cancel, None),
            Some("Cancelled".into())
        );
        assert_eq!(confirmation(&VoiceCommand::Send("hi".into()), None), None);
        assert_eq!(confirmation(&VoiceCommand::Ignored, None), None);
    }

    #[test]
    fn pause_sends_at_the_1500_ms_boundary() {
        let mut hands_free = HandsFree::new();
        hands_free.handle(HandsFreeInput::Transcript("hello there".into()));
        hands_free.handle(HandsFreeInput::SpeechPaused { at_ms: 100 });
        assert!(hands_free
            .handle(HandsFreeInput::Tick { now_ms: 1_599 })
            .is_empty());
        assert_eq!(hands_free.state(), HandsFreeState::Holding);
        assert_eq!(
            hands_free.handle(HandsFreeInput::Tick { now_ms: 1_600 }),
            vec![
                HandsFreeAction::StopListening,
                HandsFreeAction::Send("hello there".into()),
            ]
        );
        assert_eq!(hands_free.state(), HandsFreeState::Sending);
    }

    #[test]
    fn cancel_during_pause_discards_transcript_and_resets_timer() {
        let mut hands_free = HandsFree::new();
        hands_free.handle(HandsFreeInput::Transcript("send this".into()));
        hands_free.handle(HandsFreeInput::SpeechPaused { at_ms: 10 });
        assert_eq!(
            hands_free.handle(HandsFreeInput::Transcript("cancel".into())),
            vec![HandsFreeAction::StartListening]
        );
        assert_eq!(hands_free.state(), HandsFreeState::Listening);
        hands_free.handle(HandsFreeInput::Transcript("".into()));
        hands_free.handle(HandsFreeInput::SpeechPaused { at_ms: 2_000 });
        assert_eq!(
            hands_free.handle(HandsFreeInput::Tick { now_ms: 3_500 }),
            vec![HandsFreeAction::StartListening]
        );
    }

    #[test]
    fn speech_resumes_cancel_the_hold_and_barge_in_stops_speech() {
        let mut hands_free = HandsFree::new();
        hands_free.handle(HandsFreeInput::SpeechPaused { at_ms: 1 });
        hands_free.handle(HandsFreeInput::SpeechStarted);
        assert_eq!(hands_free.state(), HandsFreeState::Listening);
        hands_free.handle(HandsFreeInput::Transcript("request".into()));
        hands_free.handle(HandsFreeInput::SpeechPaused { at_ms: 2 });
        hands_free.handle(HandsFreeInput::Tick { now_ms: 1_502 });
        hands_free.handle(HandsFreeInput::ReplyReadyToSpeak);
        assert_eq!(hands_free.state(), HandsFreeState::Speaking);
        assert_eq!(
            hands_free.handle(HandsFreeInput::SpeechStarted),
            vec![
                HandsFreeAction::StopSpeaking,
                HandsFreeAction::StartListening,
            ]
        );
        assert_eq!(hands_free.state(), HandsFreeState::Listening);
    }
}
