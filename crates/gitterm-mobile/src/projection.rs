use crate::*;
use gitterm_core::chat::{
    state::{AgentEvent, Effect, Intent, State},
    transcript_model::{
        cards::permission_salient,
        composer::{now_ms, ComposerState},
        intents::{Question, QuestionSequence},
        model::{ChatModel, LegacyBlock, Row, RowKind as CoreRowKind},
    },
    types::{AgentSessionState, HarnessEvent, RuntimeDecision, RuntimeRequestKind},
};

#[derive(Default)]
pub(crate) struct Projection {
    pub state: State,
    /// GPUI's composer status ("Working 12s · ↓ 3868 tokens · $0.12 session").
    pub composer: ComposerState,
    pub model: ChatModel,
    pub cursor: u64,
    pub connected: bool,
    pub reconnecting: bool,
    pub stopped: bool,
    pub settings: Option<LiveClaudeSettings>,
    settings_seq: u64,
    scope: Option<Scope>,
    questions: QuestionSequence,
    partial_request: Option<String>,
    requests: std::collections::HashMap<String, u64>,
    turn_seq: Option<u64>,
    /// The agent process run these sequence numbers belong to.
    runtime: Option<u64>,
    session: Option<String>,
    standing_kinds: std::collections::HashMap<std::mem::Discriminant<HarnessEvent>, u64>,
}

/// Only local progress for the same wire occurrence can cross a fresh reload.
#[derive(Default)]
pub(crate) struct ReconnectProgress {
    question: Option<(String, u64, QuestionSequence)>,
    turn: Option<(u64, u64, ComposerState)>,
}
impl Projection {
    pub fn opened(&mut self, value: &Value, fresh: bool) -> Result<()> {
        check_protocol(value)?;
        self.scope = Some(Scope::parse(&value["scope"])?);
        self.settings = None;
        self.settings_seq = 0;
        self.update_settings(value, "head_seq")?;
        if fresh {
            self.cursor = value["head_seq"]
                .as_u64()
                .ok_or_else(|| protocol("missing head_seq"))?;
            self.runtime = value["runtime"].as_u64();
            self.session = value["claude_session_id"].as_str().map(str::to_owned);
        }
        Ok(())
    }

    pub fn update_settings(&mut self, frame: &Value, sequence: &str) -> Result<bool> {
        let Some(settings) = frame.get("settings") else {
            return Ok(false);
        };
        let seq = frame[sequence]
            .as_u64()
            .ok_or_else(|| protocol("missing settings sequence"))?;
        if self.settings.is_some() && seq <= self.settings_seq {
            return Ok(false);
        }
        let next = serde_json::from_value(settings.clone())
            .map_err(|_| protocol("invalid Claude settings snapshot"))?;
        let changed = self.settings.as_ref() != Some(&next);
        self.settings_seq = seq;
        self.settings = Some(next);
        Ok(changed)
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
        // As GPUI does for a replay: show the status, not a stale timer.
        self.composer = ComposerState::default();
        self.composer.project(&self.state, None);
        self.composer.activity_replayed = true;
        Ok(())
    }
    pub fn event(&mut self, frame: &Value) -> Result<bool> {
        let seq = frame["seq"]
            .as_u64()
            .ok_or_else(|| protocol("missing event sequence"))?;
        let redelivered = frame["redelivered"]
            .as_bool()
            .ok_or_else(|| protocol("missing redelivery flag"))?;
        if !redelivered {
            if seq <= self.cursor {
                return Ok(false);
            }
            if seq != self.cursor + 1 {
                return Err(protocol("noncontiguous socket sequence"));
            }
        }
        let event = decode(&frame["event"])?;
        if let AgentEvent::Harness(harness) = &event {
            if matches!(
                harness,
                HarnessEvent::Ready { .. }
                    | HarnessEvent::TurnStarted { .. }
                    | HarnessEvent::PermissionModeChanged(_)
                    | HarnessEvent::ModelChanged(_)
                    | HarnessEvent::EffortChanged { .. }
            ) {
                let kind = std::mem::discriminant(harness);
                let applied = self.standing_kinds.get(&kind).copied();
                if redelivered && applied.is_some_and(|applied| seq <= applied) {
                    return Ok(false);
                }
                self.standing_kinds.insert(kind, seq);
                // A Codex history already shows its latest standing events.
                let turn = matches!(harness, HarnessEvent::TurnStarted { .. });
                if redelivered && applied.is_none() && !turn && self.last_of_kind(harness) {
                    return Ok(false);
                }
            } else if redelivered && !matches!(harness, HarnessEvent::RuntimeRequest { .. }) {
                return Ok(false);
            }
            match harness {
                HarnessEvent::RuntimeRequest { request_id, .. } => {
                    if redelivered && self.requests.contains_key(request_id) {
                        return Ok(false);
                    }
                    self.requests.insert(request_id.clone(), seq);
                    if redelivered && self.state.pending_requests.contains(request_id) {
                        return Ok(false);
                    }
                }
                HarnessEvent::RuntimeRequestResolved { request_id } => {
                    self.requests.remove(request_id);
                }
                HarnessEvent::TurnStarted { .. } => {
                    self.turn_seq = Some(seq);
                    if redelivered
                        && matches!(self.state.state, AgentSessionState::Streaming)
                        && self.last_of_kind(harness)
                    {
                        self.composer.activity_replayed = false;
                        return Ok(true);
                    }
                }
                HarnessEvent::TurnCompleted { .. } | HarnessEvent::ProcessExited { .. } => {
                    self.turn_seq = None;
                    self.requests.clear();
                    self.partial_request = None;
                    self.questions = QuestionSequence::default();
                }
                _ => {}
            }
            if matches!(harness, HarnessEvent::RuntimeRequest { request_id, .. }
                | HarnessEvent::RuntimeRequestResolved { request_id }
                if self.partial_request.as_ref() == Some(request_id))
            {
                self.partial_request = None;
            }
            self.questions.observe(harness);
        } else if redelivered {
            return Ok(false);
        }
        let effect = self.state.reduce(Intent::Event(event.clone()));
        let effects = match &effect {
            Effect::Event(effects) => Some(effects),
            _ => None,
        };
        self.composer.project(&self.state, effects);
        // As GPUI: a live turn start restarts the visible timer after a replay.
        if matches!(
            &event,
            AgentEvent::Harness(gitterm_core::chat::types::HarnessEvent::TurnStarted { .. })
        ) {
            self.composer.activity_replayed = false;
        }
        self.state.reduce(Intent::Record {
            event: event.clone(),
            now_ms: None,
        });
        self.model.apply_agent(&event);
        if !redelivered {
            self.cursor = seq;
        }
        Ok(true)
    }

    /// Whether the newest event of this kind in the conversation is this one.
    fn last_of_kind(&self, harness: &HarnessEvent) -> bool {
        let kind = std::mem::discriminant(harness);
        self.state
            .conversation
            .iter()
            .rev()
            .find_map(|event| match event {
                AgentEvent::Harness(event) if std::mem::discriminant(event) == kind => Some(event),
                _ => None,
            })
            == Some(harness)
    }

    /// A reload of the same session came back empty although `shown` has rows.
    pub fn lost_history_of(&self, shown: &Self) -> bool {
        self.model.rows.is_empty()
            && !shown.model.rows.is_empty()
            && self.session.is_some()
            && self.session == shown.session
    }

    pub fn save_progress(&mut self, progress: &mut ReconnectProgress) {
        if let Some(id) = self.partial_request.take() {
            if let Some(&seq) = self.requests.get(&id) {
                progress.question = Some((id, seq, std::mem::take(&mut self.questions)));
            }
        }
        if let (Some(runtime), Some(seq)) = (self.runtime, self.turn_seq) {
            progress.turn = Some((runtime, seq, std::mem::take(&mut self.composer)));
        }
    }

    pub fn restore_progress(&mut self, progress: &mut ReconnectProgress) -> bool {
        let mut changed = false;
        if progress
            .question
            .as_ref()
            .is_some_and(|(id, seq, _)| self.requests.get(id) == Some(seq))
        {
            let (id, _, questions) = progress.question.take().expect("matching question");
            self.partial_request = Some(id);
            self.questions = questions;
            changed = true;
        }
        if progress.turn.as_ref().is_some_and(|(runtime, seq, _)| {
            self.runtime == Some(*runtime) && self.turn_seq == Some(*seq)
        }) {
            let (_, _, composer) = progress.turn.take().expect("matching turn");
            self.composer.restore_activity_clock(&composer);
            changed = true;
        }
        changed
    }

    /// GPUI's status line above the reply box, timed against now.
    pub fn status_line(&self) -> Option<String> {
        self.composer
            .activity_visible()
            .then(|| self.composer.status_at(now_ms()))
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
        let row_views: Vec<Option<RowView>> = self
            .model
            .rows
            .iter()
            .map(|row| {
                if row.hidden() {
                    return None;
                }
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
                let (side, sender) = row_origin(row);
                let tool = row.tool.as_ref();
                let detail = tool.map(|tool| {
                    let mut detail =
                        gitterm_core::chat::transcript_model::model::tool_input_text(tool);
                    if let Some(output) = &tool.output {
                        if !detail.is_empty() {
                            detail.push_str("\n\n");
                        }
                        detail.push_str(if tool.is_error { "Error\n" } else { "Result\n" });
                        detail.push_str(output);
                    }
                    detail
                });
                let title = if kind == RowKind::Tool {
                    Some(match tool {
                        Some(tool) => {
                            let brief = gitterm_core::chat::transcript_model::tool_runs::tool_brief(
                                row, None,
                            );
                            if brief.is_empty() {
                                tool.name.clone()
                            } else {
                                format!("{} · {brief}", tool.name)
                            }
                        }
                        None => row.title.clone(),
                    })
                } else {
                    if let Some(tool) = tool.filter(|_| kind == RowKind::Subagent) {
                        let summary = gitterm_core::chat::transcript_model::model::salient(
                            &tool.name,
                            &tool.input,
                        )
                        .and_then(|summary| summary.lines().next())
                        .filter(|summary| !summary.is_empty());
                        Some(if let Some(summary) = summary {
                            format!(
                                "{} · {}",
                                row.title,
                                summary.chars().take(80).collect::<String>()
                            )
                        } else {
                            row.title.clone()
                        })
                    } else {
                        (!row.title.is_empty()).then(|| row.title.clone())
                    }
                };
                Some(RowView {
                    id: row.id,
                    kind,
                    side,
                    sender,
                    markdown: if tool.is_some() {
                        String::new()
                    } else {
                        row.body.clone()
                    },
                    blocks: if tool.is_some() {
                        vec![]
                    } else {
                        gitterm_core::chat::transcript_model::display::message_blocks(&row.body)
                            .into_iter()
                            .map(Into::into)
                            .collect()
                    },
                    recording: row.recording.clone().map(Into::into),
                    title,
                    detail: detail.or_else(|| row.tooltip.clone()),
                    // GPUI shows thinking open (italic text); only tool work folds.
                    folded: row.collapsible() && kind != RowKind::Thinking,
                })
            })
            .collect();
        let rows: Vec<RowView> = row_views.iter().flatten().cloned().collect();
        let folds = gitterm_core::chat::transcript_model::turns::work_folds(&self.model);
        let runs = gitterm_core::chat::transcript_model::tool_runs::group(&self.model, &folds);
        let fold_starts: std::collections::HashMap<usize, _> =
            folds.iter().map(|fold| (fold.range.start, fold)).collect();
        let run_starts: std::collections::HashMap<usize, _> =
            runs.iter().map(|run| (run.range.start, run)).collect();
        let make_run = |run: &gitterm_core::chat::transcript_model::tool_runs::Run| {
            let id = row_views[run.range.clone()]
                .iter()
                .flatten()
                .next()
                .map(|row| row.id.to_string())
                .unwrap_or_else(|| self.model.rows[run.range.start].id.to_string());
            FoldView {
                id,
                kind: FoldKind::ToolRun,
                label: run.label.clone(),
                failed_count: self.model.rows[run.range.clone()]
                    .iter()
                    .filter(|row| row.tool.as_ref().is_some_and(|tool| tool.is_error))
                    .count() as u32,
                items: row_views[run.range.clone()]
                    .iter()
                    .flatten()
                    .cloned()
                    .map(|row| ChatItem::Row { row })
                    .collect(),
            }
        };
        let mut items = Vec::new();
        let mut index = 0;
        while index < self.model.rows.len() {
            if let Some(fold) = fold_starts.get(&index) {
                let mut folded_items = Vec::new();
                let mut nested = fold.range.start;
                while nested < fold.range.end {
                    if let Some(run) = run_starts.get(&nested) {
                        folded_items.push(ChatItem::Fold {
                            fold: make_run(run),
                        });
                        nested = run.range.end;
                    } else {
                        if let Some(row) = &row_views[nested] {
                            folded_items.push(ChatItem::Row { row: row.clone() });
                        }
                        nested += 1;
                    }
                }
                let id = row_views[fold.range.clone()]
                    .iter()
                    .flatten()
                    .next()
                    .map(|row| row.id.to_string())
                    .unwrap_or_else(|| self.model.rows[fold.range.start].id.to_string());
                items.push(ChatItem::Fold {
                    fold: FoldView {
                        id,
                        kind: FoldKind::Turn,
                        label: fold.label.clone(),
                        failed_count: fold.failed as u32,
                        items: folded_items,
                    },
                });
                index = fold.range.end;
            } else if let Some(run) = run_starts.get(&index).filter(|run| {
                !folds
                    .iter()
                    .any(|fold| fold.range.contains(&run.range.start))
            }) {
                items.push(ChatItem::Fold {
                    fold: make_run(run),
                });
                index = run.range.end;
            } else {
                if let Some(row) = &row_views[index] {
                    items.push(ChatItem::Row { row: row.clone() });
                }
                index += 1;
            }
        }
        ChatSnapshot {
            reply_speech: gitterm_core::chat::voice::reply_speech(&self.model).map(Into::into),
            prompt_speech: prompt.as_ref().map(crate::voice::prompt_text),
            status: self.status_line(),
            rows,
            items,
            prompt,
            state,
            can_reply: self.can_reply(),
            reconnecting: self.reconnecting,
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
                let decision = self
                    .questions
                    .choose(id, &questions, choice)
                    .map_err(|message| MobileError::InvalidInput { message })?;
                if decision.is_none() {
                    self.partial_request = Some(id.to_owned());
                }
                Ok(decision)
            }
            _ => Err(MobileError::InvalidInput {
                message: "decision does not match this prompt".into(),
            }),
        }
    }
}

#[cfg(test)]
mod fold_tests {
    use super::*;
    use gitterm_core::chat::transcript_model::{
        events::{Entry, HarnessEvent, ItemKind, Record, TurnStatus},
        model::ChatModel,
    };

    fn record(entry: Entry) -> Record {
        Record { at_ms: None, entry }
    }

    fn prompt() -> Record {
        record(Entry::UserPrompt("Do the work".into()))
    }

    fn tool(id: &str, name: &str, input: serde_json::Value) -> Record {
        record(Entry::Harness(HarnessEvent::ItemStarted {
            id: id.into(),
            kind: ItemKind::ToolCall {
                name: name.into(),
                input,
            },
        }))
    }

    fn result(id: &str, error: bool) -> Record {
        record(Entry::Harness(HarnessEvent::ItemCompleted {
            id: id.into(),
            output: "ok".into(),
            is_error: error,
        }))
    }

    fn projection(records: &[Record]) -> Projection {
        Projection {
            model: ChatModel::from_records(records),
            ..Projection::default()
        }
    }

    fn fold(item: &ChatItem) -> &FoldView {
        match item {
            ChatItem::Fold { fold } => fold,
            ChatItem::Row { .. } => panic!("expected fold"),
        }
    }

    #[test]
    fn finished_turn_exposes_iced_work_fold_with_nested_run_label() {
        let records = vec![
            prompt(),
            tool("b1", "Bash", serde_json::json!({"command":"one"})),
            result("b1", false),
            tool("b2", "Bash", serde_json::json!({"command":"two"})),
            result("b2", false),
            tool("b3", "Bash", serde_json::json!({"command":"three"})),
            result("b3", false),
            tool("r1", "Read", serde_json::json!({"file_path":"a.rs"})),
            result("r1", false),
            tool("r2", "Read", serde_json::json!({"file_path":"b.rs"})),
            result("r2", false),
            record(Entry::Harness(HarnessEvent::TurnCompleted {
                status: TurnStatus::Completed,
                usage: serde_json::Value::Null,
                cost_usd: None,
                rate_limit: None,
            })),
        ];
        let snapshot = projection(&records).snapshot();
        let turn = fold(&snapshot.items[1]);
        assert_eq!(turn.kind, FoldKind::Turn);
        assert_eq!(turn.label, "Worked");
        assert_eq!(turn.failed_count, 0);
        assert_eq!(turn.items.len(), 1);
        let run = fold(&turn.items[0]);
        assert_eq!(run.kind, FoldKind::ToolRun);
        assert_eq!(run.label, "Ran 3 commands and read 2 files");
        assert_eq!(
            snapshot.reply_speech.unwrap().text,
            "Ran 3 commands and read 2 files."
        );
        assert_eq!(run.items.len(), 5);
    }

    #[test]
    fn live_turn_uses_iced_now_run_label() {
        let mut model = ChatModel::default();
        model.apply(&prompt());
        model.apply(&tool("b1", "Bash", serde_json::json!({"command":"one"})));
        model.apply(&result("b1", false));
        model.apply(&tool("b2", "Bash", serde_json::json!({"command":"two"})));
        let mut projection = Projection {
            model,
            ..Projection::default()
        };
        projection
            .model
            .apply(&record(Entry::Harness(HarnessEvent::TextDelta(
                "Still working".into(),
            ))));
        let snapshot = projection.snapshot();
        let run = fold(&snapshot.items[1]);
        assert_eq!(run.kind, FoldKind::ToolRun);
        assert_eq!(run.label, "Ran 2 commands · now: two");
    }

    #[test]
    fn failed_tool_remains_outside_the_turn_fold() {
        let records = vec![
            prompt(),
            tool("ok", "Bash", serde_json::json!({"command":"ok"})),
            result("ok", false),
            tool("bad", "Bash", serde_json::json!({"command":"bad"})),
            result("bad", true),
            record(Entry::Harness(HarnessEvent::TurnCompleted {
                status: TurnStatus::Completed,
                usage: serde_json::Value::Null,
                cost_usd: None,
                rate_limit: None,
            })),
        ];
        let snapshot = projection(&records).snapshot();
        let turn = fold(&snapshot.items[1]);
        assert_eq!(turn.kind, FoldKind::Turn);
        assert_eq!(turn.failed_count, 1);
        assert!(
            matches!(snapshot.items[2], ChatItem::Row { ref row } if row.kind == RowKind::Tool && row.detail.as_deref().is_some_and(|detail| detail.contains("bad")))
        );
        assert!(turn.items.iter().all(|item| match item {
            ChatItem::Fold { fold } => fold.items.iter().all(|item| match item {
                ChatItem::Row { row } =>
                    row.kind != RowKind::Tool
                        || !row
                            .detail
                            .as_deref()
                            .is_some_and(|detail| detail.contains("bad")),
                ChatItem::Fold { .. } => true,
            }),
            ChatItem::Row { row } =>
                row.kind != RowKind::Tool
                    || !row
                        .detail
                        .as_deref()
                        .is_some_and(|detail| detail.contains("bad")),
        }));
    }
}
// Core already distinguishes owner prompts, GitTerm deliveries and worker cards.
fn row_origin(row: &Row) -> (RowSide, Option<String>) {
    if row.delivery.is_some() {
        return (RowSide::Incoming, Some("GitTerm delivery".into()));
    }
    match row.kind {
        CoreRowKind::User => (RowSide::Incoming, None),
        CoreRowKind::Worker | CoreRowKind::Delegation => {
            let sender = if let Some(card) = &row.delegation {
                if card.is_worker() {
                    format!("Worker · {}", card.target())
                } else {
                    card.header()
                }
            } else if row.title.is_empty() {
                "Worker".into()
            } else {
                format!("Worker · {}", row.title)
            };
            (RowSide::Incoming, Some(sender))
        }
        _ => (RowSide::Agent, None),
    }
}
fn decode(value: &Value) -> Result<AgentEvent> {
    if value["kind"] == "harness" {
        let event = serde_json::from_value(value["event"].clone())
            .map_err(|_| protocol("invalid harness event"))?;
        validate_questions(&event)?;
        Ok(AgentEvent::Harness(event))
    } else if value.is_object() {
        // Every other entry goes to core's reducer as-is, exactly as GPUI
        // feeds it (`AgentEvent::webview_payload`); core decides what it shows.
        Ok(AgentEvent::Other(value.clone()))
    } else {
        Err(protocol("history/event entry is not an object"))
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

#[cfg(test)]
mod tests {
    use super::*;
    use gitterm_core::chat::{
        state::AgentEvent,
        types::{HarnessEvent, ItemKind},
    };

    #[test]
    fn running_and_completed_tool_rows_are_folded_with_raw_data_in_detail() {
        let started = AgentEvent::Harness(HarnessEvent::ItemStarted {
            id: "tool-1".into(),
            kind: ItemKind::ToolCall {
                name: "Bash".into(),
                input: json!({"command":"cargo test"}),
            },
        });
        let running = Projection {
            model: ChatModel::from_conversation(std::slice::from_ref(&started)),
            ..Default::default()
        }
        .snapshot()
        .rows
        .remove(0);
        assert!(running.folded);
        assert!(running
            .title
            .as_deref()
            .is_some_and(|title| { title.contains("Bash") && title.contains("cargo test") }));
        assert!(!running.markdown.contains("cargo test"));
        assert!(running
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("cargo test")));

        let completed = AgentEvent::Harness(HarnessEvent::ItemCompleted {
            id: "tool-1".into(),
            output: "all tests passed".into(),
            is_error: false,
        });
        let done = Projection {
            model: ChatModel::from_conversation(&[started, completed]),
            ..Default::default()
        }
        .snapshot()
        .rows
        .remove(0);
        assert!(done.folded);
        assert!(!done.markdown.contains("cargo test"));
        assert!(!done.markdown.contains("all tests passed"));
        let detail = done.detail.as_deref().unwrap();
        assert!(detail.contains("cargo test"));
        assert!(detail.contains("all tests passed"));
    }

    #[test]
    fn owner_and_relayed_owner_prompts_are_incoming_without_sender() {
        for event in [
            AgentEvent::user_prompt("Owner prompt"),
            AgentEvent::relayed_prompt(Some("phone-1"), "Owner prompt", 0, false),
            AgentEvent::Harness(HarnessEvent::UserMessageEcho {
                id: None,
                text: "Owner prompt".into(),
                image_count: 0,
                delivery: None,
            }),
        ] {
            let projection = Projection {
                model: ChatModel::from_conversation(&[event]),
                ..Default::default()
            };
            let rows = projection.snapshot().rows;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].side, RowSide::Incoming);
            assert_eq!(rows[0].sender, None);
        }
    }

    #[test]
    fn gpui_phone_history_fixture_decodes_prompts_tools_and_other_events() {
        let history: Value =
            serde_json::from_str(include_str!("../tests/fixtures/gpui/history.json")).unwrap();
        let mut projection = Projection::default();
        projection.history(&history).unwrap();
        let rows = projection.snapshot().rows;
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0].kind, RowKind::User);
        assert_eq!(rows[0].side, RowSide::Incoming);
        assert_eq!(rows[0].markdown, "Please inspect the fixture\\.");
        assert_eq!(rows[1].kind, RowKind::Tool);
        assert!(rows[1].folded);
        assert!(rows[1]
            .title
            .as_deref()
            .is_some_and(|title| title.contains("Bash")));
        assert!(rows[1]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("pwd") && detail.contains("/fixture/product")));
        assert_eq!(rows[2].side, RowSide::Incoming);
        assert_eq!(rows[2].sender.as_deref(), Some("Worker · Inspect fixture"));
        assert!(
            matches!(&rows[3].blocks[0], MessageBlock::Table { header, rows } if header.len() == 2 && rows.len() == 1)
        );
        assert!(
            matches!(&rows[3].blocks[1], MessageBlock::Paragraph { spans } if spans[0].link.as_deref() == Some("https://github.com/Tru-Insights/gitterm"))
        );
        let recording = rows[4].recording.as_ref().expect("recording row");
        assert_eq!(recording.id, "0123456789abcdef");
        assert_eq!(recording.label, "Fixture recording");
        assert_eq!(recording.duration_ms, 2500);
    }

    #[test]
    fn delivery_card_uses_core_detection_and_has_sender() {
        let mut projection = Projection::default();
        projection
            .history(&json!([{"type":"user_prompt", "text":format!(
                "{}\nWorker reports done\nReady\nFull record: delegation_get worker-1",
                gitterm_core::chat::history::DELIVERY_SOURCE_LINE
            )}]))
            .unwrap();
        let rows = projection.snapshot().rows;
        assert_eq!(rows[0].side, RowSide::Incoming);
        assert_eq!(rows[0].sender.as_deref(), Some("GitTerm delivery"));
        assert!(rows[0].markdown.contains("Ready"));
    }

    #[test]
    fn worker_and_review_cards_are_incoming_with_core_labels() {
        for (kind, sender) in [
            ("implement", "Worker · Build bridge"),
            ("review", "Codex review · test-model"),
        ] {
            let mut projection = Projection::default();
            projection.history(&json!([{
                "kind":"delegation", "delegation": {
                    "delegation_id":"job-1", "kind":kind,
                    "parent":{"session_uid":"parent","workspace":"sample","cwd":"/private/tmp/sample"},
                    "child":{"runner":"codex_review","model":"test-model"},
                    "brief":"Build bridge", "status":{"state":"completed"},
                    "created_at":"2026-12-05T00:00:00Z", "updated_at":"2026-12-05T00:01:00Z"
                }
            }])).unwrap();
            let rows = projection.snapshot().rows;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].side, RowSide::Incoming);
            assert_eq!(rows[0].sender.as_deref(), Some(sender));
        }
    }

    #[test]
    fn status_line_follows_gpui_composer() {
        let mut projection = Projection::default();
        projection.history(&serde_json::json!([])).unwrap();
        assert_eq!(
            projection.snapshot().status,
            None,
            "hidden until activity, as in GPUI"
        );
        projection.connected = true;
        let started = serde_json::json!({"seq": 1, "redelivered": false, "event": {"kind": "harness",
            "event": serde_json::to_value(gitterm_core::chat::types::HarnessEvent::TurnStarted {
                session_id: Some("s1".into()), model: None }).unwrap()}});
        projection.event(&started).unwrap();
        let status = projection.snapshot().status.expect("visible while working");
        assert!(!status.is_empty() && status != "Ready", "{status}");
    }

    #[test]
    fn a_redelivered_pending_request_is_applied_once_with_or_without_history() {
        let mut projection = Projection::default();
        let request = json!({"seq":3,"redelivered":true,"event":{"kind":"harness",
            "event":{"type":"runtime_request","data":{"request_id":"permission","tool_use_id":"tool",
                "kind":{"type":"permission","tool_name":"Read","input":{},"suggestions":[],"decision_reason":null}}}}});
        projection.history(&json!([request["event"]])).unwrap();
        projection.cursor = 3;
        let rows = projection.model.rows.len();
        assert!(!projection.event(&request).unwrap());
        assert_eq!(projection.model.rows.len(), rows);
        assert_eq!(projection.model.pending_rows().len(), 1);

        let mut projection = Projection {
            cursor: 3,
            ..Projection::default()
        };
        assert!(projection.event(&request).unwrap());
        let rows = projection.model.rows.len();
        assert!(!projection.event(&request).unwrap());
        assert_eq!(projection.model.rows.len(), rows);
        assert_eq!(projection.model.pending_rows().len(), 1);
    }

    #[test]
    fn an_empty_reload_of_the_same_session_is_lost_history_but_a_cleared_chat_is_not() {
        let open = |session: &str, history: Value| {
            let mut projection = Projection::default();
            projection
                .opened(
                    &json!({"protocol":1,"scope":"act","head_seq":1,"claude_session_id":session}),
                    true,
                )
                .unwrap();
            projection.history(&history).unwrap();
            projection
        };
        let shown = open("a", json!([{"type":"user_prompt","text":"hello"}]));
        assert!(open("a", json!([])).lost_history_of(&shown));
        assert!(!open("b", json!([])).lost_history_of(&shown));
        assert!(!open("a", json!([])).lost_history_of(&open("a", json!([]))));
    }

    #[test]
    fn standing_status_events_already_in_history_are_not_shown_twice() {
        let model = json!({"seq":3,"redelivered":true,"event":{"kind":"harness",
            "event":serde_json::to_value(HarnessEvent::ModelChanged("model-a".into())).unwrap()}});
        let mut projection = Projection::default();
        projection.history(&json!([model["event"]])).unwrap();
        let rows = projection.model.rows.len();
        assert_eq!(rows, 1);
        assert!(!projection.event(&model).unwrap());
        assert!(!projection.event(&model).unwrap());
        assert_eq!(projection.model.rows.len(), rows);
    }

    #[test]
    fn a_fresh_history_for_the_same_live_turn_preserves_the_composer_clock() {
        let start = now_ms().saturating_sub(30_000);
        let turn = serde_json::json!({"seq": 3, "redelivered": true, "event": {"kind": "harness",
            "event": serde_json::to_value(HarnessEvent::TurnStarted {
                session_id: Some("session".into()), model: None }).unwrap()}});
        let run = |runtime| Projection {
            runtime: Some(runtime),
            ..Projection::default()
        };
        let mut before = run(1);
        before
            .history(&json!([{"kind":"turn_timing","start_ms":start}]))
            .unwrap();
        before.event(&turn).unwrap();

        let mut after = run(1);
        after.history(&json!([])).unwrap();
        after.event(&turn).unwrap();
        let mut restarted = run(2);
        restarted.event(&turn).unwrap();

        let now = now_ms();
        let expected = before.composer.status_at(now);
        assert_ne!(after.composer.status_at(now), expected);
        let mut progress = ReconnectProgress::default();
        before.save_progress(&mut progress);
        assert!(!restarted.restore_progress(&mut progress));
        assert!(after.restore_progress(&mut progress));
        assert_eq!(after.composer.status_at(now), expected);
    }

    #[test]
    fn agent_rows_and_tool_subagents_stay_on_agent_side() {
        let mut projection = Projection {
            model: ChatModel::from_conversation(&[AgentEvent::user_prompt("seed")]),
            ..Default::default()
        };
        for kind in [
            CoreRowKind::Assistant,
            CoreRowKind::Thinking,
            CoreRowKind::Tool,
            CoreRowKind::Status,
            CoreRowKind::Warning,
            CoreRowKind::Error,
            CoreRowKind::Visual,
            CoreRowKind::Legacy(LegacyBlock::Thinking),
            CoreRowKind::Legacy(LegacyBlock::Tool),
            CoreRowKind::Legacy(LegacyBlock::ToolResult),
        ] {
            projection.model.rows[0].kind = kind;
            let rows = projection.snapshot().rows;
            assert_eq!(rows[0].side, RowSide::Agent, "{kind:?}");
            assert_eq!(rows[0].sender, None);
            if matches!(
                kind,
                CoreRowKind::Thinking | CoreRowKind::Legacy(LegacyBlock::Thinking)
            ) {
                assert!(!rows[0].folded, "thinking stays open, as in GPUI");
            }
        }
        projection.model.rows[0].kind = CoreRowKind::Worker;
        projection.model.rows[0].title = "Core tests".into();
        let rows = projection.snapshot().rows;
        assert_eq!(rows[0].side, RowSide::Incoming);
        assert_eq!(rows[0].sender.as_deref(), Some("Worker · Core tests"));
    }
}

#[cfg(test)]
mod decode_tests {
    use super::*;

    #[test]
    fn unrecognised_entries_reach_core_instead_of_failing_the_history() {
        // GPUI records entries the agent never sends; one must not blank the chat.
        let mut projection = Projection::default();
        projection
            .history(&serde_json::json!([
                {"type": "user_prompt", "text": "hello"},
                {"kind": "something_gpui_records", "detail": 1}
            ]))
            .unwrap();
        assert!(decode(&serde_json::json!("not an object")).is_err());
    }
}
