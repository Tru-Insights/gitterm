use crate::*;
use gitterm_core::chat::{
    state::{AgentEvent, Intent, State},
    transcript_model::{
        cards::permission_salient,
        intents::{Question, QuestionSequence},
        model::{ChatModel, LegacyBlock, RowKind as CoreRowKind},
    },
    types::{AgentSessionState, RuntimeDecision, RuntimeRequestKind},
};

#[derive(Default)]
pub(crate) struct Projection {
    pub state: State,
    pub model: ChatModel,
    pub cursor: u64,
    pub connected: bool,
    pub stopped: bool,
    scope: Option<Scope>,
    questions: QuestionSequence,
}
impl Projection {
    pub fn opened(&mut self, value: &Value, fresh: bool) -> Result<()> {
        check_protocol(value)?;
        self.scope = Some(Scope::parse(&value["scope"])?);
        if fresh {
            self.cursor = value["head_seq"]
                .as_u64()
                .ok_or_else(|| protocol("missing head_seq"))?;
            self.connected = false;
        } else {
            self.connected = true;
        }
        Ok(())
    }
    pub fn history(&mut self, value: &Value) -> Result<()> {
        let events = value
            .as_array()
            .ok_or_else(|| protocol("history events must be an array"))?
            .iter()
            .map(decode)
            .collect::<Result<Vec<_>>>()?;
        self.state = State::default();
        self.questions = QuestionSequence::default();
        // GPUI feeds lifecycle state separately from the recorded conversation.
        for event in &events {
            self.state.reduce(Intent::Event(event.clone()));
        }
        self.state.reduce(Intent::HistoryLoaded(events));
        self.model = ChatModel::from_conversation(&self.state.conversation);
        Ok(())
    }
    pub fn event(&mut self, frame: &Value, fresh: bool) -> Result<()> {
        let seq = frame["seq"]
            .as_u64()
            .ok_or_else(|| protocol("missing event sequence"))?;
        let redelivered = frame["redelivered"]
            .as_bool()
            .ok_or_else(|| protocol("missing redelivery flag"))?;
        if seq <= self.cursor && !(fresh && redelivered) {
            return Ok(());
        }
        if !redelivered && seq != self.cursor + 1 {
            return Err(protocol("noncontiguous socket sequence"));
        }
        let event = decode(&frame["event"])?;
        if let AgentEvent::Harness(event) = &event {
            self.questions.observe(event);
        }
        self.state.reduce(Intent::Event(event.clone()));
        self.state.reduce(Intent::Record {
            event: event.clone(),
            now_ms: None,
        });
        self.model.apply_agent(&event);
        if !redelivered {
            self.cursor = seq;
        }
        Ok(())
    }
    pub fn can_reply(&self) -> bool {
        self.connected
            && !self.stopped
            && !matches!(self.state.state, AgentSessionState::Stopped)
            && matches!(self.scope, Some(Scope::Act | Scope::Full))
    }
    pub fn snapshot(&self) -> ChatSnapshot {
        let prompt = self
            .model
            .pending_rows()
            .first()
            .and_then(|index| self.model.rows[*index].request.as_ref())
            .map(|request| {
                let kind = match &request.kind {
                    RuntimeRequestKind::Permission {
                        tool_name, input, ..
                    } => PromptKind::Permission {
                        tool_name: tool_name.clone(),
                        summary: permission_salient(tool_name, input),
                    },
                    RuntimeRequestKind::Question { questions } => {
                        // The wire keeps structured questions; the fixed mobile DTO has one text/options pair.
                        let questions: Vec<Question> = serde_json::from_value(questions.clone())
                            .expect("validated question payload");
                        let question = self
                            .questions
                            .next(&request.id, &questions)
                            .expect("validated nonempty questions");
                        PromptKind::Question {
                            question: question.question.clone(),
                            options: question.options.iter().map(|o| o.label.clone()).collect(),
                        }
                    }
                };
                PromptView {
                    request_id: request.id.clone(),
                    kind,
                }
            });
        let state = if self.stopped {
            ChatState::Stopped
        } else if prompt.is_some() {
            ChatState::NeedsYou
        } else {
            match self.state.state {
                AgentSessionState::Streaming => ChatState::Working,
                AgentSessionState::Stopped | AgentSessionState::Errored(_) => ChatState::Stopped,
                AgentSessionState::Idle => ChatState::Idle,
            }
        };
        let rows = self
            .model
            .rows
            .iter()
            .filter(|row| !row.hidden())
            .map(|row| {
                let kind = match row.kind {
                    CoreRowKind::User => RowKind::User,
                    CoreRowKind::Assistant => RowKind::Assistant,
                    CoreRowKind::Thinking | CoreRowKind::Legacy(LegacyBlock::Thinking) => {
                        RowKind::Thinking
                    }
                    CoreRowKind::Tool
                    | CoreRowKind::Visual
                    | CoreRowKind::Legacy(LegacyBlock::Tool | LegacyBlock::ToolResult) => {
                        if row.tool.as_ref().is_some_and(|t| t.sub.is_some()) {
                            RowKind::Subagent
                        } else {
                            RowKind::Tool
                        }
                    }
                    CoreRowKind::Worker | CoreRowKind::Delegation => RowKind::Subagent,
                    _ => RowKind::Notice,
                };
                RowView {
                    id: row.id,
                    kind,
                    markdown: row.body.clone(),
                    title: (!row.title.is_empty()).then(|| row.title.clone()),
                    detail: row
                        .tool
                        .as_ref()
                        .map(|tool| {
                            gitterm_core::chat::transcript_model::model::tool_input_text(tool)
                        })
                        .or_else(|| row.tooltip.clone()),
                    folded: row.collapsible()
                        && row.tool.as_ref().is_none_or(|t| t.output.is_some()),
                }
            })
            .collect();
        ChatSnapshot {
            rows,
            prompt,
            state,
            can_reply: self.can_reply(),
        }
    }
    pub fn decision(&mut self, id: &str, decision: Decision) -> Result<Option<RuntimeDecision>> {
        let request = self
            .model
            .pending_rows()
            .into_iter()
            .filter_map(|i| self.model.rows[i].request.as_ref())
            .find(|r| r.id == id)
            .ok_or_else(|| MobileError::InvalidInput {
                message: "request is no longer pending".into(),
            })?;
        match (&request.kind, decision) {
            (RuntimeRequestKind::Permission { .. }, Decision::Allow) => {
                Ok(Some(RuntimeDecision::Allow {
                    updated_input: None,
                    remember: None,
                }))
            }
            (_, Decision::Deny) => Ok(Some(RuntimeDecision::Deny {
                message: "Denied on phone".into(),
            })),
            (RuntimeRequestKind::Question { questions }, Decision::Choose(choice)) => {
                let questions: Vec<Question> = serde_json::from_value(questions.clone())
                    .map_err(|_| protocol("invalid structured questions"))?;
                self.questions
                    .choose(id, &questions, choice)
                    .map_err(|message| MobileError::InvalidInput { message })
            }
            _ => Err(MobileError::InvalidInput {
                message: "decision does not match this prompt".into(),
            }),
        }
    }
}
fn decode(value: &Value) -> Result<AgentEvent> {
    if value["kind"] == "harness" {
        let event = serde_json::from_value(value["event"].clone())
            .map_err(|_| protocol("invalid harness event"))?;
        validate_questions(&event)?;
        Ok(AgentEvent::Harness(event))
    } else if value["type"] == "user_prompt" && value["text"].is_string()
        || value["kind"] == "subagent_started_at"
    {
        Ok(AgentEvent::Other(value.clone()))
    } else {
        Err(protocol("unknown history/event payload"))
    }
}

fn validate_questions(event: &gitterm_core::chat::types::HarnessEvent) -> Result<()> {
    use gitterm_core::chat::types::HarnessEvent;
    match event {
        HarnessEvent::RuntimeRequest {
            kind: RuntimeRequestKind::Question { questions },
            ..
        } => {
            let questions: Vec<Question> = serde_json::from_value(questions.clone())
                .map_err(|_| protocol("invalid structured questions"))?;
            if questions.is_empty()
                || questions.iter().enumerate().any(|(i, q)| {
                    questions[..i]
                        .iter()
                        .any(|other| other.question == q.question)
                })
            {
                return Err(protocol(
                    "question request must have nonempty, distinct questions",
                ));
            }
        }
        HarnessEvent::SubagentEvent { event, .. } => validate_questions(event)?,
        _ => {}
    }
    Ok(())
}
