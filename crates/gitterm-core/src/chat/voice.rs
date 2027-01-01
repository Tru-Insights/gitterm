//! Frontend-independent voice command interpretation and hands-free turn rules.

use serde::{Deserialize, Serialize};

use super::transcript_model::{
    model::{ChatModel, RowKind},
    tool_runs,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Speech {
    pub key: String,
    pub text: String,
}

/// Already-projected prompt content; permission summaries come from `permission_salient`.
pub enum SpeechPrompt<'a> {
    Permission {
        tool_name: &'a str,
        summary: &'a str,
    },
    Question {
        question: &'a str,
        options: &'a [String],
    },
}

pub fn prompt_speech(prompt: SpeechPrompt<'_>) -> String {
    match prompt {
        SpeechPrompt::Permission { tool_name, summary } => {
            let subject = match tool_name {
                "Bash" | "shell" => format!("run {}", short_command(summary)),
                "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => {
                    format!("edit {}", basename(summary))
                }
                "Read" => format!("read {}", basename(summary)),
                "WebFetch" => format!("look up {}", web_target(summary)),
                "WebSearch" => format!("look up {}", summary),
                _ => format!("use {tool_name}"),
            };
            format!("Claude wants to {subject}. Allow or deny?")
        }
        SpeechPrompt::Question { question, options } => {
            let mut text = plain_speech(question);
            for (index, label) in options.iter().enumerate() {
                text.push_str(&format!(" Option {}: {}.", index + 1, plain_speech(label)));
            }
            text
        }
    }
}

/// Only finished turns are eligible, never a streaming answer or a subagent's text.
pub fn reply_speech(model: &ChatModel) -> Option<Speech> {
    let turn = model
        .completed_turns
        .iter()
        .rev()
        .find(|turn| turn.succeeded)?;
    let rows = &model.rows[turn.rows.clone()];
    let tools: Vec<_> = rows
        .iter()
        .filter(|row| row.scope.is_empty() && !row.hidden())
        .filter_map(|row| row.tool.as_ref())
        .collect();
    let mut parts = Vec::new();
    if !tools.is_empty() {
        parts.push(format!("{}.", tool_runs::run_label(&tools)));
    }
    let answer = rows
        .iter()
        .rev()
        .find(|row| row.scope.is_empty() && row.kind == RowKind::Assistant && !row.hidden());
    if let Some(answer) = answer {
        let text = reply_text(&answer.body);
        if !text.is_empty() {
            parts.push(text);
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(Speech {
        // Use the row that supplied the answer (or the tool summary).
        key: format!(
            "turn-{}",
            answer
                .or_else(|| rows
                    .iter()
                    .find(|row| { row.scope.is_empty() && !row.hidden() && row.tool.is_some() }))
                .expect("speech has an answer or a tool")
                .id
        ),
        text: parts.join(" "),
    })
}

fn plain_speech(source: &str) -> String {
    fn walk(node: &markdown::mdast::Node, out: &mut String) {
        use markdown::mdast::Node;
        match node {
            Node::Text(text) => {
                out.push_str(&speech_tokens(&text.value));
                return;
            }
            Node::Code(_) => {
                out.push_str(" Code omitted. ");
                return;
            }
            Node::Html(_) => return,
            Node::InlineCode(code) => {
                out.push_str(&speech_tokens(&code.value));
                return;
            }
            Node::Link(link) => {
                let text = link
                    .children
                    .iter()
                    .map(Node::to_string)
                    .collect::<String>();
                if text.trim().is_empty() {
                    out.push_str(" a link ");
                } else {
                    walk_children(&link.children, out);
                }
                return;
            }
            Node::LinkReference(link) => {
                walk_children(&link.children, out);
                return;
            }
            _ => {}
        }
        if let Some(children) = node.children() {
            walk_children(children, out);
        } else {
            out.push_str(&speech_tokens(&node.to_string()));
        }
        match node {
            Node::Heading(_) | Node::ListItem(_) => {
                while out.chars().last().is_some_and(char::is_whitespace) {
                    out.pop();
                }
                if !out
                    .chars()
                    .last()
                    .is_some_and(|ch| matches!(ch, '.' | '!' | '?'))
                {
                    out.push('.');
                }
                out.push(' ');
            }
            Node::Paragraph(_) | Node::TableRow(_) | Node::TableCell(_) | Node::Break(_) => {
                out.push(' ')
            }
            _ => {}
        }
    }
    fn walk_children(children: &[markdown::mdast::Node], out: &mut String) {
        for child in children {
            walk(child, out);
        }
    }
    let ast = markdown::to_mdast(source, &markdown::ParseOptions::gfm()).expect("GFM parse");
    let mut text = String::new();
    walk(&ast, &mut text);
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn reply_text(source: &str) -> String {
    let full = plain_speech(source);
    if full.split_whitespace().count() <= 120 {
        return full;
    }
    let ast = markdown::to_mdast(source, &markdown::ParseOptions::gfm()).expect("GFM parse");
    let first = ast
        .children()
        .and_then(|children| children.first())
        .map(|paragraph| plain_speech(&paragraph.to_string()))
        .unwrap_or_default();
    let excerpt = sentence_excerpt(&first, 60);
    format!("{excerpt} The rest is on screen.")
}

fn sentence_excerpt(text: &str, target_words: usize) -> String {
    let words = text.split_whitespace().count();
    if words <= target_words {
        return text.to_owned();
    }
    let mut end = 0;
    let mut count = 0;
    for (index, ch) in text.char_indices() {
        if ch.is_whitespace() {
            count += 1;
        }
        if count >= target_words && matches!(ch, '.' | '!' | '?') {
            end = index + ch.len_utf8();
            break;
        }
    }
    if end == 0 {
        if let Some((index, ch)) = text.char_indices().find(|(index, ch)| {
            *index > 0
                && count_words(&text[..*index]) >= target_words
                && matches!(ch, '.' | '!' | '?')
        }) {
            end = index + ch.len_utf8();
        }
    }
    if end == 0 {
        text.to_owned()
    } else {
        text[..end].trim().to_owned()
    }
}

fn count_words(text: &str) -> usize {
    text.split_whitespace().count()
}

fn speech_tokens(text: &str) -> String {
    let leading = text.chars().take_while(|c| c.is_whitespace()).count();
    let trailing = text.chars().rev().take_while(|c| c.is_whitespace()).count();
    let normalized = text
        .split_whitespace()
        .map(|token| {
            let leading = token
                .chars()
                .take_while(|c| matches!(c, '(' | '[' | '{' | '"' | '\''))
                .collect::<String>();
            let body = &token[leading.len()..];
            let trailing = body
                .chars()
                .rev()
                .take_while(|c| {
                    matches!(
                        c,
                        ')' | ']' | '}' | ',' | ';' | ':' | '"' | '\'' | '.' | '!' | '?'
                    )
                })
                .collect::<String>()
                .chars()
                .rev()
                .collect::<String>();
            let core = &body[..body.len() - trailing.len()];
            let spoken = if core.contains("://") {
                "a link".to_owned()
            } else if core.contains('/') {
                basename(core).to_owned()
            } else {
                core.to_owned()
            };
            format!("{leading}{spoken}{trailing}")
        })
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "{}{}{}",
        " ".repeat(leading.min(1)),
        normalized,
        " ".repeat(trailing.min(1))
    )
}

fn basename(path: &str) -> &str {
    path.trim()
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path)
        .trim_matches('`')
}

fn web_target(value: &str) -> String {
    value
        .split_whitespace()
        .find(|part| part.contains("://"))
        .map(|url| {
            url.split_once("://")
                .map(|(_, host)| host.split('/').next().unwrap_or(host))
                .unwrap_or(url)
                .to_owned()
        })
        .unwrap_or_else(|| value.to_owned())
}

fn short_command(command: &str) -> String {
    let first_line = command.lines().next().unwrap_or(command).trim();
    let tokens: Vec<_> = first_line.split_whitespace().collect();
    let operators = ["&&", "||", "|", ";"];
    let mut count = 0;
    let mut end = 0;
    for (index, token) in tokens.iter().enumerate() {
        if !operators.contains(token) {
            count += 1;
        }
        end = index + 1;
        if count == 12 {
            break;
        }
    }
    if end == tokens.len() {
        tokens.join(" ")
    } else {
        format!("{} and more", tokens[..end].join(" "))
    }
}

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
    PromptChanged(Option<PendingPrompt>),
    Speak(String),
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
    pending: Option<PendingPrompt>,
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
            pending: None,
        }
    }

    pub fn state(&self) -> HandsFreeState {
        self.state
    }

    pub fn handle(&mut self, input: HandsFreeInput) -> Vec<HandsFreeAction> {
        match input {
            HandsFreeInput::PromptChanged(pending) => {
                self.pending = pending;
                self.transcript.clear();
                self.pause_started_at_ms = None;
                self.state = HandsFreeState::Listening;
                vec![
                    HandsFreeAction::StopSpeaking,
                    HandsFreeAction::StopListening,
                    HandsFreeAction::StartListening,
                ]
            }
            HandsFreeInput::Speak(text) => {
                self.state = HandsFreeState::Speaking;
                self.transcript.clear();
                self.pause_started_at_ms = None;
                vec![HandsFreeAction::Speak(text)]
            }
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
                match interpret(&self.transcript, self.pending.as_ref()) {
                    VoiceCommand::Ignored => {
                        self.state = HandsFreeState::Listening;
                        self.transcript.clear();
                        vec![
                            HandsFreeAction::StopListening,
                            HandsFreeAction::StartListening,
                        ]
                    }
                    VoiceCommand::Cancel => {
                        self.state = HandsFreeState::Listening;
                        self.transcript.clear();
                        vec![
                            HandsFreeAction::StopListening,
                            HandsFreeAction::StartListening,
                        ]
                    }
                    VoiceCommand::Stop => {
                        self.state = HandsFreeState::Speaking;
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
                        self.state = HandsFreeState::Speaking;
                        self.transcript.clear();
                        let mut actions = Vec::new();
                        if let Some(text) = confirmation(&command, self.pending.as_ref()) {
                            actions.push(HandsFreeAction::Confirm(text));
                        }
                        actions.push(HandsFreeAction::Apply(command));
                        actions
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
                    return vec![
                        HandsFreeAction::StopListening,
                        HandsFreeAction::StartListening,
                    ];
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
                vec![
                    HandsFreeAction::StopListening,
                    HandsFreeAction::StartListening,
                ]
            }
            _ => vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::chat::transcript_model::events::{
        Entry, HarnessEvent, ItemKind, Record, TurnStatus,
    };
    fn record(event: HarnessEvent) -> Record {
        Record {
            at_ms: None,
            entry: Entry::Harness(event),
        }
    }
    fn completed(status: TurnStatus) -> Record {
        record(HarnessEvent::TurnCompleted {
            status,
            usage: serde_json::Value::Null,
            cost_usd: None,
            rate_limit: None,
        })
    }
    #[test]
    fn completed_speech_reuses_tool_labels_strips_markdown_and_has_a_replay_stable_key() {
        let mut records = vec![Record {
            at_ms: None,
            entry: Entry::UserPrompt("Go".into()),
        }];
        for (id, name, input) in [
            ("b1", "Bash", serde_json::json!({"command":"one"})),
            ("b2", "Bash", serde_json::json!({"command":"two"})),
            ("b3", "Bash", serde_json::json!({"command":"three"})),
            ("r1", "Read", serde_json::json!({"file_path":"a.rs"})),
            ("r2", "Read", serde_json::json!({"file_path":"b.rs"})),
        ] {
            records.push(record(HarnessEvent::ItemStarted {
                id: id.into(),
                kind: ItemKind::ToolCall {
                    name: name.into(),
                    input,
                },
            }));
            records.push(record(HarnessEvent::ItemCompleted {
                id: id.into(),
                output: "ok".into(),
                is_error: false,
            }));
        }
        records.push(record(HarnessEvent::ThinkingDelta(
            "private thinking".into(),
        )));
        records.push(record(HarnessEvent::TextDelta("# Done\n\n**Updated** `main.rs`. See [details](https://example.com).\n\n```rust\nsecret();\n```".into())));
        assert!(reply_speech(&ChatModel::from_records(&records)).is_none());
        records.push(completed(TurnStatus::Completed));
        let mut model = ChatModel::from_records(&records);
        let speech = reply_speech(&model).unwrap();
        assert_eq!(
            speech.text,
            "Ran 3 commands and read 2 files. Done. Updated main.rs. See details. Code omitted."
        );
        assert_eq!(
            reply_speech(&ChatModel::from_records(&records)),
            Some(speech.clone())
        );
        model.apply(&Record {
            at_ms: None,
            entry: Entry::UserPrompt("Next".into()),
        });
        model.apply(&record(HarnessEvent::TextDelta("still streaming".into())));
        assert_eq!(reply_speech(&model), Some(speech));
    }
    #[test]
    fn interrupted_or_failed_turn_is_not_a_completed_reply() {
        for status in [TurnStatus::Interrupted, TurnStatus::Failed("oops".into())] {
            let records = [
                record(HarnessEvent::TextDelta("partial".into())),
                completed(status),
            ];
            assert!(reply_speech(&ChatModel::from_records(&records)).is_none());
        }
    }
    #[test]
    fn prompt_text_and_confirmation_before_apply() {
        assert_eq!(
            prompt_speech(SpeechPrompt::Permission {
                tool_name: "Bash",
                summary: "cargo test"
            }),
            "Claude wants to run cargo test. Allow or deny?"
        );
        assert_eq!(
            prompt_speech(SpeechPrompt::Question {
                question: "Which **fruit**?",
                options: &["Red apple".into(), "Blue berry".into()]
            }),
            "Which fruit? Option 1: Red apple. Option 2: Blue berry."
        );
        let mut session = HandsFree::new();
        session.handle(HandsFreeInput::PromptChanged(Some(permission())));
        session.handle(HandsFreeInput::Transcript("allow".into()));
        session.handle(HandsFreeInput::SpeechPaused { at_ms: 0 });
        assert_eq!(
            session.handle(HandsFreeInput::Tick { now_ms: 1500 }),
            vec![
                HandsFreeAction::Confirm("Allowing".into()),
                HandsFreeAction::Apply(VoiceCommand::Allow)
            ]
        );
        assert!(session
            .handle(HandsFreeInput::Tick { now_ms: 3000 })
            .is_empty());
    }

    #[test]
    fn permission_speech_uses_natural_tool_specific_summaries() {
        for (tool, summary, expected) in [
            (
                "Edit",
                "/Users/sam/project/src/main.rs",
                "Claude wants to edit main.rs. Allow or deny?",
            ),
            (
                "Write",
                "/tmp/report.md",
                "Claude wants to edit report.md. Allow or deny?",
            ),
            (
                "Read",
                "/Users/sam/project/README.md",
                "Claude wants to read README.md. Allow or deny?",
            ),
            (
                "WebFetch",
                "https://example.com/docs/page",
                "Claude wants to look up example.com. Allow or deny?",
            ),
            (
                "WebSearch",
                "best rust async runtime",
                "Claude wants to look up best rust async runtime. Allow or deny?",
            ),
            (
                "Grep",
                "src/**/*.rs",
                "Claude wants to use Grep. Allow or deny?",
            ),
        ] {
            assert_eq!(
                prompt_speech(SpeechPrompt::Permission {
                    tool_name: tool,
                    summary
                }),
                expected
            );
        }
        assert_eq!(
            prompt_speech(SpeechPrompt::Permission {
                tool_name: "Bash",
                summary: "git status --short && cargo build --release && cargo test --workspace && cargo clippy --all-targets -j 4\nsecond line",
            }),
            "Claude wants to run git status --short && cargo build --release && cargo test --workspace && cargo clippy --all-targets and more. Allow or deny?"
        );
    }

    #[test]
    fn reply_speech_naturalizes_markdown_and_folds_long_answers() {
        let short = [
            record(HarnessEvent::TextDelta("# Ready\n\n- Open `/Users/sam/project/main.rs`.\n- Visit https://example.com/docs.\n- Keep `cargo test` handy.".into())),
            completed(TurnStatus::Completed),
        ];
        let text = reply_speech(&ChatModel::from_records(&short)).unwrap().text;
        assert_eq!(
            text,
            "Ready. Open main.rs. Visit a link. Keep cargo test handy."
        );

        let opening = (1..=60)
            .map(|n| format!("word{n}"))
            .collect::<Vec<_>>()
            .join(" ")
            + ".";
        let rest = (61..=125)
            .map(|n| format!("word{n}"))
            .collect::<Vec<_>>()
            .join(" ")
            + ".";
        let long = [
            record(HarnessEvent::TextDelta(format!("{opening}\n\n{rest}"))),
            completed(TurnStatus::Completed),
        ];
        assert_eq!(
            reply_speech(&ChatModel::from_records(&long)).unwrap().text,
            format!("{opening} The rest is on screen.")
        );
    }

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
            vec![
                HandsFreeAction::StopListening,
                HandsFreeAction::StartListening
            ]
        );
        assert_eq!(hands_free.state(), HandsFreeState::Listening);
        hands_free.handle(HandsFreeInput::Transcript("".into()));
        hands_free.handle(HandsFreeInput::SpeechPaused { at_ms: 2_000 });
        assert_eq!(
            hands_free.handle(HandsFreeInput::Tick { now_ms: 3_500 }),
            vec![
                HandsFreeAction::StopListening,
                HandsFreeAction::StartListening
            ]
        );
    }

    #[test]
    fn completed_speech_resets_recognition_but_barge_in_preserves_first_words() {
        let mut session = HandsFree::new();
        session.handle(HandsFreeInput::Speak("Answer".into()));
        assert_eq!(
            session.handle(HandsFreeInput::SpeakingFinished),
            vec![
                HandsFreeAction::StopListening,
                HandsFreeAction::StartListening
            ]
        );
        session.handle(HandsFreeInput::Speak("Another answer".into()));
        assert_eq!(
            session.handle(HandsFreeInput::SpeechStarted),
            vec![
                HandsFreeAction::StopSpeaking,
                HandsFreeAction::StartListening
            ]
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
