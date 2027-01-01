//! UI intent seam. The app adapter decides how to deliver these to a session.
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub enum ChatIntent {
    Send {
        text: String,
        images: Vec<gitterm_core::chat::types::ImageAttachment>,
    },
    Stop,
    FreshStart,
    ResolveFreshStartPrompt {
        id: String,
        resend: bool,
    },
    Withdraw {
        message_id: String,
    },
    ChangeSetting {
        change: gitterm_core::chat::types::SettingChange,
    },
    /// Bind an answer to the exact request the UI displayed.
    Answer {
        identity: gitterm_core::chat::state::RequestIdentity,
        answer: Box<ChatIntent>,
    },
    Permission {
        request_id: String,
        decision: PermissionDecision,
    },
    AnswerQuestion {
        request_id: String,
        answers: Vec<QuestionAnswer>,
    },
    DismissQuestion {
        request_id: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum PermissionDecision {
    Allow,
    /// The exact offered localSettings rule or ACP option, never an invented rule.
    AllowAlways {
        suggestion: Value,
    },
    Deny {
        reason: String,
    },
}

/// Kept structured so the adapter can encode the question-text → joined-label map.
#[derive(Debug, Clone, PartialEq)]
pub struct QuestionAnswer {
    pub question: String,
    pub selected: Vec<String>,
    pub free_text: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Question {
    pub question: String,
    #[cfg(target_os = "macos")]
    #[serde(default)]
    pub header: String,
    #[serde(default, rename = "multiSelect")]
    pub multi_select: bool,
    #[serde(default)]
    pub options: Vec<QuestionOption>,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct QuestionOption {
    pub label: String,
    #[cfg(target_os = "macos")]
    #[serde(default)]
    pub description: String,
}

impl ChatIntent {
    pub fn request_id(&self) -> Option<&str> {
        match self {
            Self::Answer { answer, .. } => answer.request_id(),
            Self::Permission { request_id, .. }
            | Self::AnswerQuestion { request_id, .. }
            | Self::DismissQuestion { request_id } => Some(request_id),
            _ => None,
        }
    }
}

/// A compact native view can show a structured request one question at a time.
/// Partial selections stay local; only a complete answer reaches the harness.
#[derive(Default)]
pub struct QuestionSequence {
    request_id: String,
    answers: std::collections::BTreeMap<String, String>,
}
impl QuestionSequence {
    /// Reused wire request IDs identify a new occurrence after resolution.
    pub fn observe(&mut self, event: &gitterm_core::chat::types::HarnessEvent) {
        use gitterm_core::chat::types::HarnessEvent;
        match event {
            HarnessEvent::RuntimeRequest { request_id, .. }
            | HarnessEvent::RuntimeRequestResolved { request_id }
                if *request_id == self.request_id =>
            {
                *self = Self::default();
            }
            HarnessEvent::SubagentEvent { event, .. } => self.observe(event),
            _ => {}
        }
    }
    pub fn next<'a>(&self, request_id: &str, questions: &'a [Question]) -> Option<&'a Question> {
        questions.iter().find(|question| {
            self.request_id != request_id || !self.answers.contains_key(&question.question)
        })
    }

    /// Keep the last choice uncommitted so a failed transport write can retry it.
    pub fn choose(
        &mut self,
        request_id: &str,
        questions: &[Question],
        choice: String,
    ) -> Result<Option<gitterm_core::chat::types::RuntimeDecision>, String> {
        if questions.is_empty() {
            return Err("question request has no questions".into());
        }
        if questions.iter().enumerate().any(|(index, question)| {
            questions[..index]
                .iter()
                .any(|other| other.question == question.question)
        }) {
            return Err("question request repeats a question text".into());
        }
        if self.request_id != request_id {
            self.request_id = request_id.into();
            self.answers.clear();
        }
        let question = self
            .next(request_id, questions)
            .ok_or("question request is already answered")?;
        let mut answers = self.answers.clone();
        answers.insert(question.question.clone(), choice);
        if answers.len() == questions.len() {
            Ok(Some(
                gitterm_core::chat::types::RuntimeDecision::AnswerQuestion { answers },
            ))
        } else {
            self.answers = answers;
            Ok(None)
        }
    }
}

#[cfg(test)]
mod question_sequence_tests {
    use super::*;
    #[test]
    fn sequences_questions_and_keeps_final_answer_retryable() {
        let questions: Vec<Question> = serde_json::from_value(serde_json::json!([
            {"question":"First?","options":[{"label":"One"}]},
            {"question":"Second?","options":[{"label":"Two"}]}
        ]))
        .unwrap();
        let mut sequence = QuestionSequence::default();
        assert!(sequence
            .choose("request", &questions, "One".into())
            .unwrap()
            .is_none());
        assert_eq!(
            sequence.next("request", &questions).unwrap().question,
            "Second?"
        );
        let answer = sequence
            .choose("request", &questions, "Two".into())
            .unwrap()
            .unwrap();
        assert_eq!(
            Some(answer),
            sequence
                .choose("request", &questions, "Two".into())
                .unwrap()
        );
        assert_eq!(
            sequence
                .next("different-request", &questions)
                .unwrap()
                .question,
            "First?"
        );
    }
}
