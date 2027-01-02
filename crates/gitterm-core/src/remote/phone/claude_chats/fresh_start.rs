use super::{Chat, ChatActivity, ChatMetadata, ClaudeLaunchDocuments, TurnAdmission};
use crate::chat::types::{
    FreshStartView, HarnessCommand, HarnessEvent, MessageState, TurnStatus, UserPrompt,
};
use crate::harness::transcript::{TimedEntry, TranscriptEntry};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::SystemTime;

const NOTES_LIMIT: usize = 16 * 1024;
const EXCHANGES_LIMIT: usize = 12 * 1024;
const CUT: &str = "[Earlier exchange text cut at 12 KB]\n";
const SECTIONS: [&str; 6] = [
    "Asked for",
    "Decisions and limits",
    "Done",
    "Running",
    "Next step",
    "Where to look",
];

pub(super) type Documents = Arc<OnceLock<Box<ClaudeLaunchDocuments>>>;

pub(super) struct Storage {
    pub root: PathBuf,
    pub projects: PathBuf,
    pub write: fn(&Path, &[u8]) -> Result<(), String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Record {
    chat_id: String,
    session_uid: String,
    old_session: String,
    notes: PathBuf,
    marker: String,
    context: Option<String>,
    context_delivered: bool,
    pending: VecDeque<UserPrompt>,
    in_flight: Option<UserPrompt>,
    unconfirmed: Vec<UserPrompt>,
}

#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    Notes {
        began: SystemTime,
        carry: String,
    },
    Clear,
    Recover,
    Drain,
    /// `retry` is false once Claude was told to stop: only a resume may continue.
    Paused {
        retry: bool,
    },
}

pub(super) struct FreshStart {
    storage: Arc<Storage>,
    documents: Documents,
    path: PathBuf,
    record: Option<Record>,
    phase: Phase,
    enabled: bool,
    busy: bool,
    reset_pending: bool,
    queued: HashSet<String>,
    held_transcript_offset: u64,
    view: FreshStartView,
}

impl FreshStart {
    pub fn load(
        storage: Arc<Storage>,
        documents: Documents,
        chat_id: &str,
        metadata: &ChatMetadata,
    ) -> Self {
        let path = storage.root.join(format!("fresh-start-{chat_id}.json"));
        let mut this = Self {
            storage,
            documents,
            path,
            record: None,
            phase: Phase::Recover,
            enabled: false,
            busy: false,
            reset_pending: false,
            queued: HashSet::new(),
            held_transcript_offset: 0,
            view: FreshStartView::default(),
        };
        match std::fs::read(&this.path) {
            Ok(bytes) => match serde_json::from_slice::<Record>(&bytes) {
                Ok(record)
                    if record.chat_id == chat_id && record.session_uid == metadata.session_uid =>
                {
                    let mut ids = HashSet::new();
                    if record
                        .pending
                        .iter()
                        .chain(&record.in_flight)
                        .chain(&record.unconfirmed)
                        .all(|prompt| {
                            prompt
                                .id
                                .as_ref()
                                .is_some_and(|id| !id.is_empty() && ids.insert(id))
                        })
                        && (!record.context_delivered || record.context.is_some())
                    {
                        this.record = Some(record);
                    } else {
                        this.pause(
                            "The saved fresh start record has invalid prompt IDs or context",
                        );
                    }
                }
                Ok(_) => this.pause("The saved fresh start record belongs to another chat"),
                Err(error) => this.pause(format!("Cannot decode the saved fresh start: {error}")),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => this.phase = Phase::Idle,
            Err(error) => this.pause(format!("Cannot read the saved fresh start: {error}")),
        }
        this
    }

    fn pause(&mut self, reason: impl Into<String>) {
        self.phase = Phase::Paused { retry: true };
        self.view.notice = Some(reason.into());
    }

    fn save(&self, record: Record) -> Result<Record, String> {
        let bytes = serde_json::to_vec(&record)
            .map_err(|error| format!("Encode fresh start record: {error}"))?;
        (self.storage.write)(&self.path, &bytes)?;
        Ok(record)
    }

    /// A pause without a usable record has nowhere to keep messages, so the
    /// chat works normally and only the fresh start stays unavailable.
    pub fn holding(&self) -> bool {
        match self.phase {
            Phase::Idle => false,
            Phase::Paused { .. } => self.record.is_some(),
            _ => true,
        }
    }

    pub fn clearing(&self) -> bool {
        matches!(self.phase, Phase::Clear)
    }

    pub fn pending_event(event: &HarnessEvent) -> bool {
        matches!(
            event,
            HarnessEvent::TurnCompleted { .. }
                | HarnessEvent::TurnStarted { .. }
                | HarnessEvent::Ready { .. }
                | HarnessEvent::MessageLifecycle { .. }
                | HarnessEvent::RuntimeRequest { .. }
                | HarnessEvent::RuntimeRequestResolved { .. }
                | HarnessEvent::ConversationReset { .. }
                | HarnessEvent::ClaudeBackgroundBusy(_)
                | HarnessEvent::FreshStartContextWritten { .. }
                | HarnessEvent::ProcessExited { .. }
        )
    }

    pub fn enable(&mut self, chat: &Chat, identity: &ChatMetadata) {
        self.enabled = self.notes(identity).is_some();
        self.view.available = self.enabled;
        let session = chat.lock().claude_session_id.clone();
        if let Some(session) = session {
            match self.storage.boundary(&session) {
                Ok(Some(_)) => self.view.replacement_session = Some(session),
                Ok(None) => self.view.replacement_session = None,
                Err(error) => self.view.notice = Some(error),
            }
        }
        self.recover(chat);
        self.publish(chat);
    }

    fn notes(&self, identity: &ChatMetadata) -> Option<(PathBuf, String)> {
        let instructions = self.documents.get()?(identity)?;
        let (notes, _) = crate::guidelines::chat_context_paths(&instructions)?;
        let checkpoint = crate::guidelines::workspace_context(&instructions)?
            .lines()
            .find(|line| line.starts_with(crate::guidelines::CHECKPOINT_LINE))?
            .to_owned();
        Some((notes.to_owned(), checkpoint))
    }

    fn refusal(&self, chat: &Chat) -> Option<&'static str> {
        if matches!(self.phase, Phase::Paused { .. }) {
            return Some("The previous fresh start is paused");
        }
        let state = chat.lock();
        refusal(
            self.holding(),
            state.activity(),
            !self.queued.is_empty()
                || !state.deliveries.is_empty()
                || !state.turn_deliveries.is_empty()
                || !state.receipts.is_empty(),
            self.busy,
            state.claude_session_id.is_some()
                && !self.reset_pending
                && !state.exited
                && !state.stopping
                && chat.read_only_reason().is_none(),
        )
    }

    pub fn publish(&mut self, chat: &Chat) {
        if !self.enabled && self.view.notice.is_none() && chat.fresh_start_view.borrow().is_none() {
            return;
        }
        let mut reason = self.refusal(chat);
        if self
            .record
            .as_ref()
            .is_some_and(|record| !record.unconfirmed.is_empty())
            && !self.holding()
        {
            reason = Some("Resolve the unconfirmed messages from the previous fresh start");
        }
        self.view.disabled_reason = if self.enabled {
            reason.map(str::to_owned)
        } else {
            Some("This chat has no notes file".into())
        };
        chat.fresh_start_view.send_if_modified(|previous| {
            if previous.as_ref() == Some(&self.view) {
                return false;
            }
            *previous = Some(self.view.clone());
            true
        });
    }

    pub fn start(&mut self, chat: &Chat, identity: &ChatMetadata) -> Result<(), String> {
        let (notes, checkpoint) = self.notes(identity).ok_or("This chat has no notes file")?;
        if let Some(reason) = self.refusal(chat) {
            return Err(reason.into());
        }
        if self.record.is_some() {
            return Err(
                "Resolve the unconfirmed messages from the previous fresh start first".into(),
            );
        }
        let old_session = chat
            .lock()
            .claude_session_id
            .clone()
            .ok_or("Claude has no session ID")?;
        let transcript = open_transcript(&self.storage.projects, &old_session)?
            .ok_or("The current Claude transcript could not be found")?;
        let exchanges = recent_exchanges(transcript_text(transcript)?);
        let marker = format!("GitTerm fresh start {}", uuid::Uuid::new_v4());
        let carry = format!(
            "{checkpoint}\n\nRecent exchanges from the previous session:\n{exchanges}\n\n{marker}"
        );
        self.record = Some(self.save(Record {
            chat_id: chat.chat_id.clone(),
            session_uid: identity.session_uid.clone(),
            old_session,
            notes: notes.clone(),
            marker,
            context: None,
            context_delivered: false,
            pending: VecDeque::new(),
            in_flight: None,
            unconfirmed: Vec::new(),
        })?);
        self.phase = Phase::Notes {
            began: SystemTime::now(),
            carry,
        };
        self.view.notice = Some("Writing chat notes…".into());
        let prompt = UserPrompt {
            text: format!(
                "Rewrite this chat's notes file now at `{}`, in the format in your workspace instructions. Give each section a `##` heading with exactly these names: {}. Record exactly what each approval covered. Finish the notes before ending this turn.",
                notes.display(),
                SECTIONS.join(", "),
            ),
            id: Some(uuid::Uuid::new_v4().to_string()),
            images: Vec::new(),
        };
        if let Err(error) = chat.process.send(HarnessCommand::SendUserMessage(prompt)) {
            self.end(format!(
                "Fresh start stopped before writing the notes: {error}"
            ));
            self.drain(chat);
        }
        self.publish(chat);
        Ok(())
    }

    pub fn track_prompt(&mut self, id: &str) {
        self.queued.insert(id.to_owned());
    }

    pub fn forget_prompt(&mut self, id: &str) {
        self.queued.remove(id);
    }

    pub fn hold(&mut self, chat: &Chat, prompt: UserPrompt) -> Result<(), String> {
        let mut record = self.record.clone().ok_or_else(|| {
            self.view
                .notice
                .clone()
                .unwrap_or_else(|| "Fresh start storage is unavailable".into())
        })?;
        if record
            .pending
            .iter()
            .chain(&record.in_flight)
            .chain(&record.unconfirmed)
            .any(|held| held.id == prompt.id)
        {
            return Ok(());
        }
        let id = prompt.id.clone().ok_or("Held prompt ID is missing")?;
        record.pending.push_back(prompt);
        self.record = Some(self.save(record)?);
        chat.ingest(&HarnessEvent::MessageLifecycle {
            id,
            state: MessageState::Queued,
        });
        self.drain(chat);
        self.publish(chat);
        Ok(())
    }

    pub fn withdraw(&mut self, chat: &Chat, id: &str) -> Result<bool, String> {
        let Some(mut record) = self.record.clone() else {
            return Ok(false);
        };
        let Some(index) = record
            .pending
            .iter()
            .position(|prompt| prompt.id.as_deref() == Some(id))
        else {
            return Ok(false);
        };
        record.pending.remove(index);
        self.record = Some(self.save(record)?);
        chat.ingest(&HarnessEvent::MessageLifecycle {
            id: id.into(),
            state: MessageState::Cancelled,
        });
        Ok(true)
    }

    pub fn resolve(&mut self, chat: &Chat, id: &str, resend: bool) -> Result<(), String> {
        let mut record = self
            .record
            .clone()
            .ok_or("No fresh start prompts to resolve")?;
        let index = record
            .unconfirmed
            .iter()
            .position(|prompt| prompt.id.as_deref() == Some(id))
            .ok_or("This prompt is no longer awaiting confirmation")?;
        let mut prompt = record.unconfirmed.remove(index);
        if resend {
            prompt.id = Some(uuid::Uuid::new_v4().to_string());
            record.pending.push_back(prompt);
        }
        self.record = Some(self.save(record)?);
        if matches!(self.phase, Phase::Idle) {
            self.phase = Phase::Drain;
        }
        self.drain(chat);
        self.publish(chat);
        Ok(())
    }

    fn end(&mut self, notice: impl Into<String>) {
        self.phase = Phase::Drain;
        self.view.notice = Some(notice.into());
    }

    pub fn recover(&mut self, chat: &Chat) {
        if matches!(self.phase, Phase::Paused { retry: true }) && self.record.is_some() {
            let state = chat.lock();
            if !state.exited && !state.stopping && state.activity() == ChatActivity::Idle {
                self.phase = Phase::Recover;
            }
        }
        if !matches!(self.phase, Phase::Recover) {
            return;
        }
        let Some(mut record) = self.record.clone() else {
            self.pause("Fresh start recovery has no saved record");
            return;
        };
        let Some(saved) = chat.lock().claude_session_id.clone() else {
            self.pause("Fresh start recovery could not find the saved Claude session ID");
            return;
        };
        if let Some(prompt) = record.in_flight.take() {
            record.unconfirmed.push(prompt);
        }
        let resumed_new = match recovery(&record, &saved) {
            Recovery::BeforeClear => {
                self.end("Fresh start stopped before /clear. The conversation was kept.");
                false
            }
            Recovery::OldSession => {
                self.end("Fresh start was interrupted. Claude is continuing the previous session.");
                false
            }
            Recovery::NewSession => {
                self.end("Fresh start recovered. Claude is continuing the replacement session.");
                true
            }
        };
        let result = (|| {
            if resumed_new && !record.context_delivered {
                let context = record
                    .context
                    .as_ref()
                    .ok_or("Fresh start context is missing")?;
                if transcript_has_marker(&self.storage.projects, &saved, &record.marker)? {
                    record.context_delivered = true;
                } else {
                    chat.process.send(HarnessCommand::CarryFreshStart {
                        context: context.clone(),
                        old_session: None,
                    })?;
                }
            } else if !resumed_new {
                record.context = None;
                record.context_delivered = false;
            }
            self.record = Some(self.save(record)?);
            Ok::<_, String>(())
        })();
        if let Err(error) = result {
            self.pause(format!("Fresh start recovery paused: {error}"));
        }
    }

    pub fn on_event(&mut self, chat: &Chat, event: &HarnessEvent) {
        match event {
            HarnessEvent::ClaudeBackgroundBusy(busy) => self.busy = *busy,
            HarnessEvent::ConversationReset { .. } => self.reset_pending = true,
            HarnessEvent::TurnStarted {
                session_id: Some(_),
                ..
            } => self.reset_pending = false,
            HarnessEvent::MessageLifecycle { id, state } => {
                if matches!(
                    state,
                    MessageState::Started | MessageState::Cancelled | MessageState::Completed
                ) {
                    self.forget_prompt(id);
                }
                if matches!(state, MessageState::Cancelled | MessageState::Completed)
                    && self
                        .record
                        .as_ref()
                        .and_then(|r| r.in_flight.as_ref())
                        .and_then(|p| p.id.as_deref())
                        == Some(id)
                {
                    self.settle_held(*state == MessageState::Completed);
                }
            }
            HarnessEvent::TurnCompleted { status, usage, .. } => {
                if matches!(self.phase, Phase::Idle) {
                    self.view.notice = None;
                }
                if *status == TurnStatus::Completed {
                    self.view.input_tokens = usage["gitterm_final_input_tokens"]
                        .as_u64()
                        .or(self.view.input_tokens);
                }
                if let Phase::Notes { began, carry } = &self.phase {
                    let result = if *status == TurnStatus::Completed {
                        self.commit_clear(chat, *began, carry.clone())
                    } else {
                        Err(format!("The notes turn did not complete: {status:?}"))
                    };
                    if let Err(error) = result {
                        self.end(format!("Fresh start stopped: {error}"));
                    }
                } else if matches!(self.phase, Phase::Drain)
                    && self.record.as_ref().is_some_and(|r| r.in_flight.is_some())
                {
                    // A terminal frame for the only submitted held prompt can
                    // precede its command lifecycle completion. Check the
                    // transcript before classifying the remaining reservation.
                    let confirmed = self.held_prompt_recorded(chat);
                    match confirmed {
                        Ok(confirmed) => self.settle_held(confirmed),
                        Err(error) => {
                            self.pause(format!("Could not confirm held message delivery: {error}"))
                        }
                    }
                }
            }
            HarnessEvent::FreshStartContextWritten {
                error,
                clear_rejected: true,
                ..
            } => match self.discard_context() {
                Ok(()) => self.end(format!(
                    "Fresh start stopped: {}",
                    error.as_deref().unwrap_or("Claude refused /clear")
                )),
                Err(error) => self.pause(format!("Could not save the refused clear: {error}")),
            },
            HarnessEvent::FreshStartContextWritten {
                session_id, error, ..
            } => {
                if let Err(error) =
                    self.finish_context(chat, session_id.as_deref(), error.as_deref())
                {
                    self.pause(format!(
                        "Fresh start paused: {error}. Held messages are saved."
                    ));
                    if let Err(error) = chat.process.send(HarnessCommand::Shutdown) {
                        self.pause(format!(
                            "Fresh start paused and Claude could not be stopped: {error}"
                        ));
                    }
                    self.phase = Phase::Paused { retry: false };
                }
            }
            HarnessEvent::ProcessExited { .. } if self.holding() => {
                if self
                    .record
                    .as_ref()
                    .is_some_and(|record| record.in_flight.is_some())
                {
                    let result = self.held_prompt_recorded(chat);
                    match result {
                        Ok(confirmed) => self.settle_held(confirmed),
                        Err(error) => {
                            self.settle_held(false);
                            self.pause(format!(
                                "Claude exited. Could not check held message delivery: {error}"
                            ));
                        }
                    }
                    if let Some(record) = &self.record {
                        self.view.unconfirmed = unconfirmed_messages(record);
                    }
                }
                if self.view.notice.is_none() || !matches!(self.phase, Phase::Paused { .. }) {
                    self.view.notice = Some(
                        "Claude exited during fresh start. Held messages are saved for resume."
                            .into(),
                    );
                }
            }
            _ => {}
        }
        if !matches!(event, HarnessEvent::ProcessExited { .. }) {
            self.drain(chat);
        }
        self.publish(chat);
    }

    fn commit_clear(
        &mut self,
        chat: &Chat,
        began: SystemTime,
        carry: String,
    ) -> Result<(), String> {
        let mut record = self.record.clone().ok_or("Fresh start record is missing")?;
        if self.busy {
            return Err(
                "Claude started a background command or subagent while writing the notes".into(),
            );
        }
        let notes = read_notes(&record.notes, began)?;
        let context = format!("Chat notes from before the fresh start:\n\n{notes}\n\n{carry}");
        record.context = Some(context.clone());
        let old_session = record.old_session.clone();
        self.record = Some(self.save(record)?);
        if let Err(error) = chat.process.send(HarnessCommand::CarryFreshStart {
            context,
            old_session: Some(old_session),
        }) {
            self.discard_context()?;
            return Err(error);
        }
        self.phase = Phase::Clear;
        self.view.notice = Some("Starting a new Claude session…".into());
        Ok(())
    }

    fn discard_context(&mut self) -> Result<(), String> {
        let mut record = self.record.clone().ok_or("Fresh start record is missing")?;
        record.context = None;
        record.context_delivered = false;
        self.record = Some(self.save(record)?);
        Ok(())
    }

    fn finish_context(
        &mut self,
        chat: &Chat,
        session: Option<&str>,
        error: Option<&str>,
    ) -> Result<(), String> {
        let mut record = self.record.clone().ok_or("Fresh start record is missing")?;
        let session = session.ok_or_else(|| {
            error
                .unwrap_or("Claude did not confirm the new context")
                .to_owned()
        })?;
        if session == record.old_session {
            return Err("Claude reported the old session after /clear".into());
        }
        if !transcript_has_marker(&self.storage.projects, session, &record.marker)? {
            return Err("Claude did not save the SessionStart context".into());
        }
        if self.clearing() {
            let watcher = chat
                .watcher
                .lock()
                .expect("chat watcher poisoned")
                .clone()
                .ok_or("Fresh start has no durable chat registry")?;
            let at = super::unix_secs((chat.clock)()) as i64;
            self.storage.write_boundary(session, &record, at)?;
            watcher.confirm_identity(&chat.chat_id, session, true)?;
            chat.lock().learn_session_id(&chat.chat_id, Some(session));
            chat.ingest_event(
                &HarnessEvent::FreshStartDivider {
                    at,
                    notes: record.notes.to_string_lossy().into_owned(),
                    session_id: session.into(),
                },
                Some(crate::chat::types::CheckoutContext {
                    checkout: None,
                    branch: None,
                    label: None,
                }),
            );
        }
        record.context_delivered = true;
        self.record = Some(self.save(record)?);
        self.end("Fresh start complete.");
        Ok(())
    }

    pub fn drain(&mut self, chat: &Chat) {
        if !matches!(self.phase, Phase::Drain) {
            return;
        }
        {
            let state = chat.lock();
            if state.exited
                || state.stopping
                || state.activity() != ChatActivity::Idle
                || (state.standing.ready.is_none()
                    && self.record.as_ref().is_some_and(|record| {
                        record.context.is_some() && !record.context_delivered
                    }))
            {
                return;
            }
        }
        if let Err(error) = self.deliver_next(chat) {
            self.pause(format!(
                "Held messages are saved and will be tried again with your next message. Delivery paused: {error}"
            ));
        }
    }

    fn deliver_next(&mut self, chat: &Chat) -> Result<(), String> {
        let Some(record) = self.record.as_ref() else {
            self.phase = Phase::Idle;
            return Ok(());
        };
        self.view.unconfirmed = unconfirmed_messages(record);
        if record.in_flight.is_some() {
            return Ok(());
        }
        if !record.pending.is_empty() {
            let session = chat
                .lock()
                .claude_session_id
                .clone()
                .ok_or("Claude session ID is missing")?;
            self.held_transcript_offset = open_transcript(&self.storage.projects, &session)?
                .map(|file| file.metadata().map(|metadata| metadata.len()))
                .transpose()
                .map_err(|error| format!("Read held prompt transcript position: {error}"))?
                .unwrap_or(0);
            let mut record = record.clone();
            let prompt = record
                .pending
                .pop_front()
                .expect("pending prompt checked above");
            record.in_flight = Some(prompt.clone());
            self.record = Some(self.save(record)?);
            // This durable reservation precedes the first possible Claude write.
            if let Err(error) = chat
                .process
                .send(HarnessCommand::SendUserMessage(prompt.clone()))
            {
                self.settle_held(false);
                return Err(error);
            }
            chat.lock().set_admission(Some(TurnAdmission::User));
            chat.ingest(&HarnessEvent::UserMessageEcho {
                id: prompt.id,
                text: prompt.text,
                image_count: prompt.images.len(),
                delivery: None,
            });
        } else if record.context.is_none() || record.context_delivered {
            self.phase = Phase::Idle;
            if record.unconfirmed.is_empty() {
                std::fs::remove_file(&self.path)
                    .map_err(|error| format!("Remove completed fresh start record: {error}"))?;
                self.record = None;
            }
        }
        Ok(())
    }

    fn held_prompt_recorded(&self, chat: &Chat) -> Result<bool, String> {
        let id = self
            .record
            .as_ref()
            .and_then(|record| record.in_flight.as_ref())
            .and_then(|prompt| prompt.id.as_deref())
            .ok_or("Held prompt ID is missing")?;
        let session = chat
            .lock()
            .claude_session_id
            .clone()
            .ok_or("Claude session ID is missing")?;
        transcript_contains(
            &self.storage.projects,
            &session,
            self.held_transcript_offset,
            id,
            |entry| entry["type"] == "user" && entry["uuid"] == id,
        )
    }

    fn settle_held(&mut self, confirmed: bool) {
        let Some(mut record) = self.record.clone() else {
            return;
        };
        let Some(prompt) = record.in_flight.take() else {
            return;
        };
        if !confirmed {
            record.unconfirmed.push(prompt);
        }
        match self.save(record) {
            Ok(record) => self.record = Some(record),
            Err(error) => self.pause(format!("Cannot confirm held message delivery: {error}")),
        }
    }
}

fn unconfirmed_messages(record: &Record) -> Vec<(String, String)> {
    record
        .unconfirmed
        .iter()
        .map(|prompt| {
            (
                prompt.id.clone().expect("journal validates prompt IDs"),
                prompt.text.clone(),
            )
        })
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
enum Recovery {
    BeforeClear,
    OldSession,
    NewSession,
}

fn recovery(record: &Record, saved: &str) -> Recovery {
    if record.context.is_none() {
        Recovery::BeforeClear
    } else if record.old_session == saved {
        Recovery::OldSession
    } else {
        Recovery::NewSession
    }
}

fn refusal(
    active: bool,
    activity: ChatActivity,
    queued: bool,
    background: bool,
    ready: bool,
) -> Option<&'static str> {
    if active {
        Some("Fresh start is already in progress")
    } else if activity == ChatActivity::AwaitingInput {
        Some("Answer Claude’s pending question or approval first")
    } else if queued {
        Some("Wait for the queued messages")
    } else if activity == ChatActivity::TurnRunning {
        Some("Wait for the current turn to finish")
    } else if background {
        Some("Wait for Claude’s background commands and subagents")
    } else if !ready {
        Some("Claude must have a running session")
    } else {
        None
    }
}

fn read_notes(path: &Path, began: SystemTime) -> Result<String, String> {
    let file = std::fs::File::open(path)
        .map_err(|error| format!("Read chat notes {}: {error}", path.display()))?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("Read chat notes metadata: {error}"))?;
    if !metadata.is_file() {
        return Err("The chat notes path is not a file".into());
    }
    let modified = metadata
        .modified()
        .map_err(|error| format!("Read chat notes modification time: {error}"))?;
    if modified < began {
        return Err("Claude did not rewrite the chat notes during the notes turn".into());
    }
    let mut bytes = Vec::new();
    file.take((NOTES_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("Read chat notes: {error}"))?;
    if bytes.len() > NOTES_LIMIT {
        return Err("The chat notes exceed 16 KB".into());
    }
    let text = String::from_utf8(bytes).map_err(|_| "The chat notes are not UTF-8")?;
    validate_notes(&text)?;
    Ok(text)
}

fn validate_notes(text: &str) -> Result<(), String> {
    if text.trim().is_empty() {
        return Err("The chat notes are empty".into());
    }
    let mut lines = text.lines();
    for prefix in ["title:", "status:", "next:", "updated:"] {
        if !lines.next().is_some_and(|line| line.starts_with(prefix)) {
            return Err(format!("The chat notes must start with title:, status:, next:, updated: in order. Expected {prefix}"));
        }
    }
    let headings: HashSet<_> = lines
        .filter_map(|line| {
            let heading = line.trim().strip_prefix('#')?.trim_start_matches('#');
            Some(heading.trim())
        })
        .collect();
    for section in SECTIONS {
        if !headings.contains(section) {
            return Err(format!(
                "The chat notes are missing the “{section}” section"
            ));
        }
    }
    Ok(())
}

fn recent_exchanges(entries: impl IntoIterator<Item = TranscriptEntry>) -> String {
    let mut last = VecDeque::with_capacity(3);
    let mut current = None::<(String, String)>;
    for entry in entries {
        match entry {
            TranscriptEntry::UserPrompt(user) => {
                if let Some((user, assistant)) = current
                    .take()
                    .filter(|(_, assistant)| !assistant.is_empty())
                {
                    if last.len() == 3 {
                        last.pop_front();
                    }
                    last.push_back((user, assistant));
                }
                current = Some((user, String::new()));
            }
            TranscriptEntry::Harness(HarnessEvent::TextDelta(text)) => {
                if let Some((_, assistant)) = &mut current {
                    if !assistant.is_empty() {
                        assistant.push('\n');
                    }
                    assistant.push_str(&text);
                }
            }
            _ => {}
        }
    }
    if let Some((user, assistant)) = current.filter(|(_, assistant)| !assistant.is_empty()) {
        if last.len() == 3 {
            last.pop_front();
        }
        last.push_back((user, assistant));
    }
    let exchanges: String = last
        .into_iter()
        .map(|(user, assistant)| format!("User:\n{user}\n\nAssistant:\n{assistant}\n\n"))
        .collect();
    if exchanges.len() <= EXCHANGES_LIMIT {
        return exchanges;
    }
    let mut cut = exchanges.len() - (EXCHANGES_LIMIT - CUT.len());
    while !exchanges.is_char_boundary(cut) {
        cut += 1;
    }
    format!("{CUT}{}", &exchanges[cut..])
}

fn open_transcript(projects: &Path, session: &str) -> Result<Option<std::fs::File>, String> {
    if session.is_empty()
        || !session
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        return Err("Invalid Claude session ID for fresh start context".into());
    }
    for folder in std::fs::read_dir(projects)
        .map_err(|error| format!("Read Claude transcript projects: {error}"))?
    {
        let folder = folder.map_err(|error| format!("Read Claude transcript project: {error}"))?;
        let path = folder.path().join(format!("{session}.jsonl"));
        if !folder
            .file_type()
            .map_err(|error| format!("Read Claude project type: {error}"))?
            .is_dir()
        {
            continue;
        }
        match std::fs::File::open(&path) {
            Ok(file) => return Ok(Some(file)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(format!(
                    "Read Claude transcript {}: {error}",
                    path.display()
                ))
            }
        }
    }
    Ok(None)
}

fn transcript_contains(
    projects: &Path,
    session: &str,
    offset: u64,
    needle: &str,
    matches: impl Fn(&Value) -> bool,
) -> Result<bool, String> {
    let Some(mut file) = open_transcript(projects, session)? else {
        return Ok(false);
    };
    file.seek(SeekFrom::Start(offset))
        .map_err(|error| format!("Seek Claude transcript confirmation: {error}"))?;
    for line in BufReader::new(file).lines() {
        let line = line.map_err(|error| format!("Read Claude transcript confirmation: {error}"))?;
        if line.contains(needle)
            && serde_json::from_str::<Value>(&line).is_ok_and(|entry| matches(&entry))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn transcript_has_marker(projects: &Path, session: &str, marker: &str) -> Result<bool, String> {
    transcript_contains(projects, session, 0, marker, |entry| {
        let attachment = &entry["attachment"];
        entry["type"] == "attachment"
            && attachment["type"] == "hook_additional_context"
            && attachment["hookEvent"] == "SessionStart"
            && attachment["content"].as_array().is_some_and(|content| {
                content
                    .iter()
                    .any(|line| line.as_str().is_some_and(|text| text.ends_with(marker)))
            })
    })
}

fn transcript_text(file: impl Read) -> Result<Vec<TranscriptEntry>, String> {
    let mut exchanges = Vec::new();
    for line in BufReader::new(file).lines() {
        let line = line.map_err(|error| format!("Read Claude exchange: {error}"))?;
        // The final append-only record can still be partial.
        let Ok(entry) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if entry["isMeta"] == true
            || entry["isSidechain"] == true
            || !entry["parent_tool_use_id"].is_null()
        {
            continue;
        }
        let (user, content) = match entry["type"].as_str() {
            Some("user") => (true, &entry["message"]["content"]),
            Some("assistant") if entry["message"]["model"] != "<synthetic>" => {
                (false, &entry["message"]["content"])
            }
            Some("attachment")
                if entry["attachment"]["type"] == "queued_command"
                    && entry["attachment"]["commandMode"] == "prompt" =>
            {
                (true, &entry["attachment"]["prompt"])
            }
            _ => continue,
        };
        let text = match content {
            Value::String(text) => text.clone(),
            Value::Array(blocks) => blocks
                .iter()
                .filter(|block| block["type"] == "text")
                .filter_map(|block| block["text"].as_str())
                .collect::<Vec<_>>()
                .join(
                    "
",
                ),
            _ => continue,
        };
        if text.is_empty()
            || (user
                && (text.starts_with("<task-notification>")
                    || text.starts_with("<local-command-")
                    || text.starts_with("<command-name>")
                    || text.starts_with("[Request interrupted by user")))
        {
            continue;
        }
        exchanges.push(if user {
            TranscriptEntry::UserPrompt(text)
        } else {
            TranscriptEntry::Harness(HarnessEvent::TextDelta(text))
        });
    }
    Ok(exchanges)
}

#[derive(Serialize, Deserialize)]
struct Boundary {
    old_session: String,
    at: i64,
    notes: PathBuf,
}

impl Storage {
    fn write_boundary(&self, session: &str, record: &Record, at: i64) -> Result<(), String> {
        let boundary = Boundary {
            old_session: record.old_session.clone(),
            at,
            notes: record.notes.clone(),
        };
        let bytes = serde_json::to_vec(&boundary)
            .map_err(|error| format!("Encode fresh start history boundary: {error}"))?;
        (self.write)(
            &self
                .root
                .join(format!("fresh-start-history-{session}.json")),
            &bytes,
        )
    }

    fn boundary(&self, session: &str) -> Result<Option<Boundary>, String> {
        if session.is_empty()
            || !session
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        {
            return Err("Invalid session ID in fresh start history".into());
        }
        let path = self
            .root
            .join(format!("fresh-start-history-{session}.json"));
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|error| format!("Decode fresh start history boundary: {error}")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("Read fresh start history boundary: {error}")),
        }
    }

    pub(super) fn replaces(&self, current: &str, previous: &str) -> Result<bool, String> {
        Ok(self
            .boundaries(current)?
            .iter()
            .any(|(_, boundary)| boundary.old_session == previous))
    }

    fn boundaries(&self, session: &str) -> Result<Vec<(String, Boundary)>, String> {
        let mut chain = Vec::new();
        let mut current = session.to_owned();
        let mut visited = HashSet::new();
        while let Some(boundary) = self.boundary(&current)? {
            if !visited.insert(current.clone()) {
                return Err("Cycle in fresh start history".into());
            }
            let previous = boundary.old_session.clone();
            chain.push((current, boundary));
            current = previous;
        }
        Ok(chain)
    }

    pub(super) fn older_history(&self, session: &str) -> Result<Vec<TimedEntry>, String> {
        let chain = self.boundaries(session)?;
        let mut entries = Vec::new();
        for (session, boundary) in chain.into_iter().rev() {
            let prior = crate::chat::history::load_claude_entries_from_projects(
                &self.projects,
                &boundary.old_session,
            )?;
            entries.extend(prior);
            entries.push(TimedEntry {
                at: None,
                entry: TranscriptEntry::Harness(HarnessEvent::FreshStartDivider {
                    at: boundary.at,
                    notes: boundary.notes.to_string_lossy().into_owned(),
                    session_id: session,
                }),
            });
        }
        Ok(entries)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    fn notes() -> String {
        let headings = SECTIONS.map(|section| format!("## {section}\nWork recorded.\n"));
        format!(
            "title: Example\nstatus: open\nnext: Continue\nupdated: 2026-01-01\n{}",
            headings.concat()
        )
    }

    #[test]
    fn fresh_start_refuses_turn_request_queue_and_background() {
        assert!(
            refusal(false, ChatActivity::TurnRunning, false, false, true)
                .unwrap()
                .contains("turn")
        );
        assert!(
            refusal(false, ChatActivity::AwaitingInput, false, false, true)
                .unwrap()
                .contains("approval")
        );
        assert!(refusal(false, ChatActivity::Idle, true, false, true)
            .unwrap()
            .contains("queued"));
        assert!(refusal(false, ChatActivity::Idle, false, true, true)
            .unwrap()
            .contains("background"));
        assert!(refusal(false, ChatActivity::Idle, false, false, false).is_some());
        assert_eq!(refusal(false, ChatActivity::Idle, false, false, true), None);
    }

    #[test]
    fn fresh_start_notes_checks_report_the_specific_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.md");
        assert!(read_notes(&path, UNIX_EPOCH)
            .unwrap_err()
            .contains("Read chat notes"));
        std::fs::write(&path, notes()).unwrap();
        assert!(
            read_notes(&path, SystemTime::now() + Duration::from_secs(1))
                .unwrap_err()
                .contains("rewrite")
        );
        assert_eq!(read_notes(&path, UNIX_EPOCH).unwrap(), notes());
        std::fs::write(&path, "x".repeat(NOTES_LIMIT + 1)).unwrap();
        assert!(read_notes(&path, UNIX_EPOCH).unwrap_err().contains("16 KB"));
        std::fs::write(&path, [0xff]).unwrap();
        assert!(read_notes(&path, UNIX_EPOCH).unwrap_err().contains("UTF-8"));
        assert!(validate_notes(" \n").unwrap_err().contains("empty"));
        for header in ["title:", "status:", "next:", "updated:"] {
            assert!(validate_notes(&notes().replace(header, "wrong:"))
                .unwrap_err()
                .ends_with(header));
        }
        for section in SECTIONS {
            assert!(validate_notes(&notes().replace(section, "other"))
                .unwrap_err()
                .contains(section));
        }
    }

    #[test]
    fn fresh_start_context_uses_three_exact_text_exchanges_and_caps_at_a_character() {
        let mut wire = String::new();
        for index in 1..=4 {
            for entry in [
                serde_json::json!({"type":"user","message":{"content":[{"type":"text","text":format!("  Ask {index}\n")},{"type":"image"}]}}),
                serde_json::json!({"type":"assistant","message":{"content":[{"type":"thinking","thinking":"private"},{"type":"text","text":format!("Reply {index}. ")}]}}),
                serde_json::json!({"type":"user","message":{"content":[{"type":"tool_result","content":"tool output"}]}}),
                serde_json::json!({"type":"assistant","parent_tool_use_id":"worker","message":{"content":"ignored"}}),
                serde_json::json!({"type":"assistant","message":{"content":[{"type":"text","text":"After the tool."}]}}),
            ] {
                wire.push_str(&entry.to_string());
                wire.push('\n');
            }
        }
        let text = recent_exchanges(transcript_text(wire.as_bytes()).unwrap());
        let expected: String = (2..=4)
            .map(|index| {
                format!(
                    "User:\n  Ask {index}\n\n\nAssistant:\nReply {index}. \nAfter the tool.\n\n"
                )
            })
            .collect();
        assert_eq!(text, expected);
        let clipped = recent_exchanges([
            TranscriptEntry::UserPrompt("hello".into()),
            TranscriptEntry::Harness(HarnessEvent::TextDelta("界".repeat(EXCHANGES_LIMIT))),
        ]);
        assert!(clipped.starts_with(CUT));
        assert!(clipped.ends_with("界\n\n"));
        assert!(clipped.len() <= EXCHANGES_LIMIT);
    }
}
