//! Iced Find sidebar and centre preview; discovery and launches belong to the shell.
//!
//! Host hookup: retain `Rc<RefCell<State>>`, with one selection owner (the tab's
//! stable session UID). Mount `FindSidebar` in the left content region and
//! `FindPreview` in the centre while that owner has a selection. Subscribe to
//! `FindOutcome` on both. Reduce `outcome.intent(state, owner)` and execute core
//! effects asynchronously, returning their exact index/preview stamps. Open
//! focuses an existing conversation. Live resume, ownership and indexing controls
//! reach the shared shell paths; Preview emits Unavailable. On
//! workspace changes update Filter.machine/workspace_root/owned chat ids; refresh both entities
//! after reductions or host-fact changes. Closing returns to the host's overview.

#[cfg(test)]
use std::path::Path;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    path::PathBuf,
    rc::Rc,
    time::Duration,
};

use gitterm_core::{
    chats::{self, ChatBackend, ChatIndexEntry, ChatRef, ChatScope},
    find::state::{Intent as CoreIntent, Machine},
};
use gpui::{Entity, EventEmitter, Subscription, Window, div, prelude::*, px, rgb};
use gpui_component::{
    Disableable, Sizable,
    button::{Button, ButtonVariants},
    input::{Input, InputEvent, InputState},
};

use crate::theme::{self, Palette};
use gitterm_core::remote::protocol::v6 as pb;

pub(crate) mod agent;
pub(crate) mod search;
use gitterm_core::{chat_overview as overview, chat_summary as digest};

#[cfg(test)]
#[path = "find_sidebar_tests.rs"]
pub(crate) mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResumeMode {
    Session,
    Chat,
    RecreateDirectory,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FindOutcome {
    SetQuery(String),
    SetScope(ChatScope),
    SetBackend(Option<ChatBackend>),
    MoreResults(Machine),
    Select { id: ChatRef },
    ClosePreview,
    GoToChatOwner { id: ChatRef },
    IndexOlderChats,
    Open { id: ChatRef },
    Resume { id: ChatRef, mode: ResumeMode },
    Unavailable(String),
    OpenFile(PathBuf),
    MakeWorkspace { id: ChatRef },
    AddToWorkspace { id: ChatRef, workspace: u64 },
    OverviewGo(Box<overview::NavTarget>),
}

impl FindOutcome {
    /// Translate view input to the existing reducer. Open/Resume are host
    /// navigation/launch operations, never reducer or filesystem work here.
    pub fn intent(&self, state: &State, owner: &str) -> Option<Intent> {
        let mut filter = state.filter().clone();
        match self {
            Self::SetQuery(query) => filter.query = query.clone(),
            Self::SetScope(scope) => filter.scope = *scope,
            Self::SetBackend(backend) => filter.backend = *backend,
            Self::Select { id } => {
                let entry = entry(state, id)?;
                return Some(Intent::Select {
                    owner: owner.into(),
                    chat: id.clone(),
                    path: entry.path.clone(),
                    backend: entry.backend,
                });
            }
            Self::ClosePreview => return Some(Intent::ClosePreview(owner.into())),
            Self::MoreResults(_)
            | Self::GoToChatOwner { .. }
            | Self::IndexOlderChats
            | Self::Open { .. }
            | Self::Resume { .. }
            | Self::Unavailable(_)
            | Self::OpenFile(_)
            | Self::MakeWorkspace { .. }
            | Self::AddToWorkspace { .. }
            | Self::OverviewGo(_) => {
                return None;
            }
        }
        Some(Intent::SetFilter(filter))
    }
}

/// Tail and summary share the reducer's source/selection generation guard.
pub type State = gitterm_core::find::state::State<PreviewData>;
type Intent = CoreIntent<PreviewData>;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PreviewData {
    tail: chats::ChatPreview,
    summary: Summary,
}

impl std::ops::Deref for PreviewData {
    type Target = chats::ChatPreview;
    fn deref(&self) -> &Self::Target {
        &self.tail
    }
}

impl From<chats::ChatPreview> for PreviewData {
    fn from(tail: chats::ChatPreview) -> Self {
        let summary = Summary::from_messages(&tail.messages);
        Self { tail, summary }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Summary {
    ask: Option<String>,
    reply: Option<String>,
    files: Vec<String>,
    todos: Vec<digest::TodoItem>,
    waiting: Vec<digest::WaitingAsk>,
}
impl Summary {
    fn from_messages(messages: &[chats::ChatPreviewMessage]) -> Self {
        Self::from_digest(digest::digest_messages(messages))
    }
    fn from_digest(d: digest::ChatDigest) -> Self {
        Self {
            ask: d.latest_ask,
            reply: d.latest_reply,
            files: d.files_touched,
            todos: d.todos,
            waiting: d.waiting,
        }
    }
}

fn clip_lines(text: &str, limit: usize) -> (String, bool) {
    digest::clip_lines(text, limit)
}

async fn load_agent_preview(
    agent: gitterm_core::remote::client::RemoteAgentBackend,
    source: gitterm_core::find::state::PreviewStamp,
) -> Result<PreviewData, String> {
    let tail = agent
        .chat_preview(source.path.to_string_lossy().into_owned(), source.backend)
        .await
        .map_err(|error| error.to_string())?;
    let history = if source.backend == ChatBackend::Claude {
        agent
            .claude_chat_history(source.chat.id)
            .await
            .ok()
            .flatten()
    } else {
        None
    };
    tokio::task::spawn_blocking(move || {
        let mut data = PreviewData::from(tail);
        if let Some(history) = history {
            let replay = gitterm_core::chat::history::history_replay(history, &[]);
            if !replay.events.is_empty() {
                data.summary = Summary::from_digest(digest::digest(&replay.events));
            }
        }
        data
    })
    .await
    .map_err(|_| "Find preview worker stopped".into())
}

/// In display order: local machine, then configured remotes (including offline
/// ones). The active machine is `State::filter().machine`, not a second filter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MachineFacts {
    pub id: Machine,
    pub name: String,
    pub status: String,
    pub reachable: bool,
    pub claude_chat: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenSession {
    pub id: ChatRef,
    pub title: String,
    pub workspace: String,
    /// Session-strip marker and branch/about text, resolved by the host.
    pub marker: String,
    pub detail: String,
    pub selected: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FindFacts {
    pub overview: overview::OverviewSnapshot,
    pub overview_error: Option<String>,
    pub digests: Vec<(ChatRef, digest::ChatDigest)>,
    pub machines: Vec<MachineFacts>,
    /// Iced's open-tab order: needs-you, working, idle. Independent of filters.
    pub open_sessions: Vec<OpenSession>,
    /// Running remote native chats with no local tab. Resume joins the process.
    pub running_remote: Vec<ChatRef>,
    pub omitted_overview_sessions: u32,
    /// Open remote chats in a generic root workspace, with a verified mirror destination.
    pub remote_chat_moves: Vec<(ChatRef, String)>,
    pub workspaces: Vec<WorkspaceFacts>,
    /// Iced only offers Relevant with a configured ranking client.
    pub relevance_available: bool,
    pub relevance_down: bool,
    pub local_files_openable: bool,
    pub indexing_older: bool,
    pub indexing_note: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceFacts {
    pub id: u64,
    pub name: String,
    pub chats: Vec<String>,
    pub open: bool,
}

impl FindFacts {
    fn machine(&self, id: &Machine) -> Option<&MachineFacts> {
        self.machines.iter().find(|machine| machine.id == *id)
    }

    fn machine_name(&self, id: &Machine) -> String {
        self.machine(id)
            .map(|machine| machine.name.clone())
            .unwrap_or_else(|| id.clone().unwrap_or_else(|| "This Mac".into()))
    }

    fn open(&self, id: &ChatRef) -> Option<&OpenSession> {
        self.open_sessions.iter().find(|session| session.id == *id)
    }
}

pub(crate) fn entry<'a>(state: &'a State, id: &ChatRef) -> Option<&'a ChatIndexEntry> {
    state.row(id)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Control {
    label: String,
    outcome: FindOutcome,
}

#[derive(Debug)]
struct ChatRow {
    id: ChatRef,
    title: String,
    age: String,
    branch: Option<String>,
    meta: Vec<String>,
    backend: ChatBackend,
    details: Vec<String>,
    matched_detail: Option<usize>,
    selected: bool,
    child: bool,
    fold: Option<bool>,
    open: Option<Control>,
}

#[derive(Debug)]
enum Row {
    Machine {
        id: Machine,
        label: String,
        count: usize,
        expanded: bool,
    },
    Group {
        label: String,
        count: usize,
    },
    Chat(Box<ChatRow>),
    Note(String),
}

#[derive(Default)]
struct Disclosures {
    machines: HashSet<Machine>,
    roots: HashSet<ChatRef>,
    open_collapsed: bool,
}

fn chat_row(
    entry: &ChatIndexEntry,
    machine: &Machine,
    state: &State,
    owner: &str,
    facts: &FindFacts,
    child: bool,
    fold: Option<bool>,
) -> ChatRow {
    let id = ChatRef::new(machine.as_deref(), &entry.id);
    let open = facts.open(&id);
    let mut details = vec![];
    let mut matched_detail = None;
    if let Some(latest) = &entry.latest {
        details.push(format!("↳ {latest}"));
    }
    if let Some(label) = (!state.filter().query.is_empty())
        .then(|| entry.query_match(&state.filter().query.to_lowercase()))
        .flatten()
        .and_then(|matched| matched.label())
    {
        matched_detail = Some(details.len());
        details.push(label);
    }
    if let Some(facts) = &entry.facts {
        let capped = |items: Vec<String>| {
            let mut line = items.iter().take(3).cloned().collect::<Vec<_>>().join(" ");
            if items.len() > 3 {
                line.push_str(&format!(" +{}", items.len() - 3));
            }
            (!line.is_empty()).then_some(line)
        };
        let parts = [
            capped(facts.issue_keys.clone()),
            capped(facts.edited_repo_names()),
            facts.fan_out_line(),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
        if !parts.is_empty() {
            details.push(parts.join(" · "));
        }
    }
    let mut meta = vec![];
    if open.is_none() && entry.possibly_running() {
        meta.push("◐ possibly running".into());
    }
    if entry.is_worktree {
        meta.push("worktree".into());
    }
    if machine.is_some() {
        meta.push(format!("@ {}", facts.machine_name(machine)));
    }
    if entry.dead_cwd {
        meta.push("⚠ dir gone".into());
    }
    ChatRow {
        id: id.clone(),
        title: entry.title.clone(),
        age: chats::format_age(entry.mtime),
        branch: entry.branch.clone(),
        meta,
        backend: entry.backend,
        details,
        matched_detail,
        selected: state.selected(owner).is_some_and(|s| s.chat == id),
        child,
        fold,
        open: open.map(|session| Control {
            label: format!("● open in {}", session.workspace),
            outcome: FindOutcome::Open { id },
        }),
    }
}

#[cfg(test)]
fn rows(state: &State, owner: &str, facts: &FindFacts, folds: &Disclosures) -> Vec<Row> {
    rows_ordered(state, owner, facts, folds, None)
}

fn rows_ordered(
    state: &State,
    owner: &str,
    facts: &FindFacts,
    folds: &Disclosures,
    rank: Option<&[String]>,
) -> Vec<Row> {
    let filter = state.filter();
    let everywhere = filter.scope == ChatScope::Everywhere;
    let searching = !filter.query.is_empty();
    // Core owns filtering and index order. Partition its result by the host's
    // configured-machine order rather than the reducer's HashMap iteration.
    let visible = state.filtered_entries();
    let machines = if everywhere {
        facts.machines.iter().map(|m| m.id.clone()).collect()
    } else {
        vec![filter.machine.clone()]
    };
    let mut rows = vec![];
    for machine in machines {
        let mut entries: Vec<_> = visible
            .iter()
            .filter(|(m, _)| *m == machine)
            .map(|(_, e)| *e)
            .collect();
        if machine.is_none()
            && let Some(rank) = rank
        {
            if let Some(ranked) = state.ranked_entries() {
                entries = ranked.iter().collect();
            }
            let positions: HashMap<_, _> = rank
                .iter()
                .enumerate()
                .filter_map(|(position, id)| Some((id.split_once(':')?, position)))
                .collect();
            entries.sort_by_key(|entry| {
                positions
                    .get(&(entry.backend.label(), entry.id.as_str()))
                    .copied()
                    .unwrap_or(usize::MAX)
            });
        }
        let expanded = !everywhere || searching || folds.machines.contains(&machine);
        rows.push(Row::Machine {
            id: machine.clone(),
            label: facts.machine_name(&machine).to_uppercase(),
            count: entries.len(),
            expanded,
        });
        if !expanded {
            continue;
        }
        if let Some(index) = state.index(&machine)
            && let Some(error) = &index.error
        {
            rows.push(Row::Note(error.clone()));
        }
        if entries.is_empty()
            && state
                .index(&machine)
                .is_none_or(|index| index.error.is_none())
        {
            let note = if !state.has_agent_results(&machine) {
                "indexing conversations…"
            } else if everywhere && searching {
                "no matches"
            } else if everywhere {
                "no conversations indexed"
            } else if searching {
                "no matches in this scope"
            } else {
                "no conversations in this scope"
            };
            rows.push(Row::Note(note.into()));
        }
        let all = state
            .index(&machine)
            .map(|i| i.entries.as_slice())
            .unwrap_or_default();
        let folded = chats::fold_under_roots(&entries, all);
        let mut groups: Vec<(&std::path::Path, Vec<_>)> = vec![];
        for row in &folded {
            let root = row.root.group_root();
            let existing = if machine.is_none() && rank.is_some() {
                groups.last_mut().filter(|(key, _)| *key == root)
            } else {
                groups.iter_mut().find(|(key, _)| *key == root)
            };
            if let Some((_, group)) = existing {
                group.push(row);
            } else {
                groups.push((root, vec![row]));
            }
        }
        for (_, group) in groups {
            rows.push(Row::Group {
                label: group[0].root.group_name().to_uppercase(),
                count: group.len(),
            });
            for folded in group {
                let root = folded.root;
                let id = ChatRef::new(machine.as_deref(), &root.id);
                let has_children = !folded.children.is_empty()
                    || root.facts.as_ref().is_some_and(|f| !f.children.is_empty());
                let expanded = has_children
                    && (folds.roots.contains(&id)
                        || searching
                            && (!folded.children.is_empty()
                                || matches!(
                                    root.query_match(&filter.query.to_lowercase()),
                                    Some(chats::QueryMatch::Child(_))
                                )));
                rows.push(Row::Chat(Box::new(chat_row(
                    root,
                    &machine,
                    state,
                    owner,
                    facts,
                    false,
                    has_children.then_some(expanded),
                ))));
                if !expanded {
                    continue;
                }
                let children = if searching {
                    folded.children.clone()
                } else {
                    all.iter()
                        .filter(|e| e.root_id.as_deref() == Some(&root.id))
                        .collect()
                };
                for child in children {
                    rows.push(Row::Chat(Box::new(chat_row(
                        child, &machine, state, owner, facts, true, None,
                    ))));
                }
                if let Some(facts) = &root.facts {
                    let others: Vec<_> = facts
                        .children
                        .iter()
                        .filter(|child| {
                            !all.iter().any(|e| {
                                e.root_id.as_deref() == Some(&root.id) && e.id == child.session_id
                            })
                        })
                        .filter(|child| {
                            !searching
                                || child.title.as_ref().is_some_and(|t| {
                                    t.to_lowercase().contains(&filter.query.to_lowercase())
                                })
                        })
                        .collect();
                    for child in others.iter().rev().take(8) {
                        let kind = match child.kind {
                            gitterm_core::chat_facts::ChildKind::Subagent => "subagent",
                            gitterm_core::chat_facts::ChildKind::Worker => "worker",
                            gitterm_core::chat_facts::ChildKind::Review => "review",
                            gitterm_core::chat_facts::ChildKind::Consult => "consult",
                        };
                        rows.push(Row::Note(format!(
                            "{kind} · {}",
                            child.title.as_deref().unwrap_or("untitled")
                        )));
                    }
                    if others.len() > 8 {
                        rows.push(Row::Note(format!("… {} more", others.len() - 8)));
                    }
                }
            }
        }
    }
    rows
}

fn scopes(state: &State, facts: &FindFacts) -> Vec<Control> {
    [
        ("This workspace".into(), ChatScope::Workspace),
        (
            facts.machine_name(&state.filter().machine),
            ChatScope::Machine,
        ),
        ("Everywhere".into(), ChatScope::Everywhere),
    ]
    .into_iter()
    .map(|(label, scope)| Control {
        label,
        outcome: FindOutcome::SetScope(scope),
    })
    .collect()
}

fn widen_suggestions(state: &State, facts: &FindFacts) -> Vec<Control> {
    let filter = state.filter();
    if filter.query.is_empty() || filter.scope == ChatScope::Everywhere {
        return vec![];
    }
    let count = |machine: &Machine, workspace: bool| {
        state.agent_match_counts(machine).map_or(
            0,
            |(in_scope, on_host)| {
                if workspace { in_scope } else { on_host }
            },
        )
    };
    let mut controls = vec![];
    if filter.scope == ChatScope::Workspace {
        let n = count(&filter.machine, false).saturating_sub(count(&filter.machine, true));
        if n > 0 {
            controls.push(Control {
                label: format!(
                    "{n} match{} elsewhere on this machine",
                    if n == 1 { "" } else { "es" }
                ),
                outcome: FindOutcome::SetScope(ChatScope::Machine),
            });
        }
    }
    let n: u64 = facts
        .machines
        .iter()
        .filter(|m| m.id != filter.machine)
        .map(|m| count(&m.id, false))
        .sum();
    if n > 0 {
        controls.push(Control {
            label: format!(
                "{n} match{} on other machines",
                if n == 1 { "" } else { "es" }
            ),
            outcome: FindOutcome::SetScope(ChatScope::Everywhere),
        });
    }
    controls
}

fn backends() -> Vec<Control> {
    std::iter::once(Control {
        label: "All".into(),
        outcome: FindOutcome::SetBackend(None),
    })
    .chain(ChatBackend::ALL.into_iter().map(|b| Control {
        label: b.label().into(),
        outcome: FindOutcome::SetBackend(Some(b)),
    }))
    .collect()
}

#[derive(Debug, PartialEq, Eq)]
struct RankKey {
    text: String,
    backend: Option<ChatBackend>,
    scope: ChatScope,
    machine: Machine,
    ids: Vec<(&'static str, String)>,
}

impl RankKey {
    fn same_search(&self, other: &Self) -> bool {
        self.text == other.text
            && self.backend == other.backend
            && self.scope == other.scope
            && self.machine == other.machine
    }
}

fn rank_key(state: &State) -> Option<RankKey> {
    let filter = state.filter();
    if filter.machine.is_some() && filter.scope != ChatScope::Everywhere {
        return None;
    }
    let mut ids = state
        .index(&None)
        .into_iter()
        .flat_map(|index| &index.entries)
        .map(|entry| (entry.backend.label(), entry.id.clone()))
        .collect::<Vec<_>>();
    ids.sort_unstable();
    ids.dedup();
    Some(RankKey {
        text: filter.query.clone(),
        backend: filter.backend,
        scope: filter.scope,
        machine: filter.machine.clone(),
        ids,
    })
}

#[derive(Default)]
struct Relevance {
    in_flight: bool,
    result: Option<(RankKey, Vec<String>, bool)>,
    aborted: Option<RankKey>,
    error: Option<String>,
    down: bool,
}

fn ranking_note(reason: pb::FindRankingUnavailable) -> Option<&'static str> {
    use pb::FindRankingUnavailable::*;
    match reason {
        Unspecified => None,
        KeyMissing => Some("Ranking off: add the ranking key in Settings"),
        Rejected => Some("Ranking unavailable: key rejected"),
        Timeout => Some("Ranking unavailable: request timed out"),
        Error => Some("Ranking unavailable: request failed"),
    }
}

pub(crate) struct LocalRanking(pub(crate) pb::FindRankingState);

impl gpui::Global for LocalRanking {}

pub struct FindSidebar {
    state: Rc<RefCell<State>>,
    owner: String,
    facts: FindFacts,
    folds: Disclosures,
    query: Entity<InputState>,
    _subscription: Subscription,
    _ranking_subscription: Subscription,
    relevant: bool,
    relevance: Relevance,
    rank_task: Option<gpui::Task<()>>,
    ranking_status: Option<&'static str>,
    ranking_available: Option<bool>,
    ranking_target: Option<(pb::FindScope, Option<pb::FindRevision>)>,
    ranking_ready_task: Option<gpui::Task<()>>,
    executor: Option<std::sync::Arc<tokio::runtime::Runtime>>,
    more: HashSet<Machine>,
    active: bool,
}

impl EventEmitter<FindOutcome> for FindSidebar {}

impl FindSidebar {
    pub fn new(
        state: Rc<RefCell<State>>,
        owner: String,
        facts: FindFacts,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let query = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("search conversations…");
            input.set_value(state.borrow().filter().query.clone(), window, cx);
            input
        });
        let subscription = cx.subscribe(&query, |this, input, event, cx| {
            if matches!(event, InputEvent::Change) {
                let query = input.read(cx).value().to_string();
                if query != this.state.borrow().filter().query {
                    cx.emit(FindOutcome::SetQuery(query));
                }
            }
        });
        let ranking_subscription = cx.observe_global::<LocalRanking>(|sidebar, cx| {
            if sidebar.active {
                let present = cx.global::<LocalRanking>().0.present;
                sidebar.ranking_available = Some(present);
                sidebar.ranking_status = (!present)
                    .then(|| ranking_note(pb::FindRankingUnavailable::KeyMissing))
                    .flatten();
                sidebar.relevance = Relevance::default();
                sidebar.rank_task = None;
                sidebar.ranking_ready_task = None;
                sidebar.request_rank(cx);
                cx.notify();
            }
        });
        Self {
            state,
            owner,
            facts,
            folds: Disclosures::default(),
            relevant: false,
            relevance: Relevance::default(),
            rank_task: None,
            ranking_status: None,
            ranking_available: None,
            ranking_target: None,
            ranking_ready_task: None,
            executor: None,
            more: HashSet::new(),
            active: true,
            query,
            _subscription: subscription,
            _ranking_subscription: ranking_subscription,
        }
    }

    #[cfg(test)]
    pub(crate) fn open_machines(&self) -> &HashSet<Machine> {
        &self.folds.machines
    }

    /// Iced's "Show {machine} chats": only that machine's section open.
    pub fn show_only_machine(&mut self, machine: Machine, cx: &mut Context<Self>) {
        self.folds.machines.clear();
        self.folds.machines.insert(machine);
        cx.notify();
    }

    pub fn refresh(&mut self, facts: FindFacts, window: &mut Window, cx: &mut Context<Self>) {
        self.facts = facts;
        let query = self.state.borrow().filter().query.clone();
        if self.query.read(cx).value().as_str() != query {
            self.query
                .update(cx, |input, cx| input.set_value(query, window, cx));
        }
        self.request_rank(cx);
        cx.notify();
    }

    fn filter_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.rank_task = None;
        self.relevance.in_flight = false;
        self.more.clear();
        let query = self.state.borrow().filter().query.clone();
        if self.query.read(cx).value().as_str() != query {
            self.query
                .update(cx, |input, cx| input.set_value(query, window, cx));
        }
        cx.notify();
    }

    fn set_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.active != active {
            self.active = active;
            if !active {
                self.rank_task = None;
                self.ranking_ready_task = None;
                self.relevance.in_flight = false;
                return;
            }
            self.relevance.down = false;
            self.relevance.error = None;
            self.refresh_ranking_status(cx);
        }
    }

    fn refresh_ranking_status(&mut self, cx: &mut Context<Self>) {
        let Some(executor) = &self.executor else {
            return;
        };
        let Some(session) = cx
            .try_global::<crate::stage4_live::Stage4Live>()
            .and_then(crate::stage4_live::Stage4Live::agent_session)
        else {
            return;
        };
        let job = agent::Job(executor.spawn(async move { session.handshake().await }));
        self.ranking_ready_task = Some(cx.spawn(async move |view, cx| {
            let mut job = job;
            let Ok(Ok(response)) = (&mut job.0).await else {
                return;
            };
            let status = response
                .subsystems
                .iter()
                .find(|status| status.name == "ranking");
            _ = view.update(cx, |this, cx| {
                let available = status.is_some_and(|status| status.reason != "key_missing");
                let note = status.and_then(|status| match status.reason.as_str() {
                    "key_missing" => ranking_note(pb::FindRankingUnavailable::KeyMissing),
                    "failed" => Some("Ranking unavailable: request failed"),
                    _ => None,
                });
                if this.ranking_status != note || this.ranking_available != Some(available) {
                    this.ranking_status = note;
                    this.ranking_available = Some(available);
                    cx.notify();
                }
            });
        }));
    }

    fn agent_results_changed(
        &mut self,
        more: HashSet<Machine>,
        ranking_target: Option<(pb::FindScope, Option<pb::FindRevision>)>,
        cx: &mut Context<Self>,
    ) {
        self.more = more;
        self.ranking_target = ranking_target;
        self.request_rank(cx);
        cx.notify();
    }

    fn request_rank(&mut self, cx: &mut Context<Self>) {
        if !self.active || !self.relevant || self.relevance.down || self.relevance.in_flight {
            return;
        }
        let Some(executor) = &self.executor else {
            return;
        };
        let Ok(backend) = search::backend(cx, &None) else {
            return;
        };
        let Some((scope, revision)) = self.ranking_target.clone() else {
            return;
        };
        let state = self.state.borrow();
        if !state.answered(&None) {
            return;
        }
        let Some(key) = rank_key(&state) else {
            self.relevance.aborted = None;
            return;
        };
        if self.relevance.aborted.as_ref() == Some(&key) {
            return;
        }
        self.relevance.aborted = None;
        if key.ids.is_empty()
            || self
                .relevance
                .result
                .as_ref()
                .is_some_and(|(held, _, _)| *held == key)
        {
            return;
        }
        let filter = state.filter().clone();
        drop(state);
        self.relevance.in_flight = true;
        self.relevance.error = None;
        let request = pb::FindRankRequest {
            text: key.text.clone(),
            scope: Some(scope.clone()),
            revision,
            backends: key
                .backend
                .into_iter()
                .map(|backend| backend.label().into())
                .collect(),
            ..Default::default()
        };
        let shown_rows = key.ids.len();
        let job = agent::Job(executor.spawn(async move {
            let response = backend.find_rank(request).await?;
            let entries = if response.confident {
                let count = shown_rows
                    .max(agent::PAGE_SIZE as usize)
                    .min(response.ordered_ids.len());
                agent::lookup_entries(&backend, Some(scope), &response.ordered_ids[..count])
                    .await
                    .map_err(|error| {
                        gitterm_core::remote::repo::Status::unavailable(
                            gitterm_core::remote::repo::message(*error),
                        )
                    })?
                    .into_iter()
                    .map(|row| row.chat)
                    .collect()
            } else {
                vec![]
            };
            Ok::<_, Box<gitterm_core::remote::repo::Status>>((response, entries))
        }));
        self.rank_task = Some(cx.spawn(async move |view, cx| {
            let mut job = job;
            let Ok(result) = (&mut job.0).await else {
                return;
            };
            _ = view.update(cx, |this, cx| {
                this.relevance.in_flight = false;
                if rank_key(&this.state.borrow()).as_ref() == Some(&key) {
                    match result {
                        Ok((response, entries)) => {
                            this.state.borrow_mut().set_ranked_entries(filter, entries);
                            let reason = response.ranking_unavailable();
                            let note = ranking_note(reason);
                            this.relevance.error = note.map(str::to_owned);
                            if reason == pb::FindRankingUnavailable::KeyMissing {
                                this.ranking_status = note;
                                this.ranking_available = Some(false);
                            }
                            this.relevance.result =
                                Some((key, response.ordered_ids, response.confident));
                        }
                        Err(error) if error.code() == gitterm_core::remote::repo::Code::Aborted => {
                            this.relevance.aborted = Some(key);
                        }
                        Err(_) => {
                            this.relevance.error =
                                Some("Ranking unavailable: request failed".into());
                            this.relevance.result = Some((key, vec![], false));
                        }
                    }
                }
                this.request_rank(cx);
                cx.notify();
            });
        }));
    }

    fn control(
        &self,
        id: String,
        control: Control,
        active: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let p = Palette::current(cx);
        let selector = id.clone();
        if id == "find-backfill" || id.starts_with("find-widen-") {
            let disabled = id == "find-backfill"
                && (self.facts.indexing_older || crate::task_host::actions_offline(cx));
            return row_button(id, cx)
                .debug_selector({
                    let selector = selector.clone();
                    move || selector.clone()
                })
                .aria_label(control.label.clone())
                .px(px(8.))
                .py(px(3.))
                .text_size(px(theme::font_sizes(cx).ui - 2.))
                .child(
                    div()
                        .debug_selector({
                            let selector = selector.clone();
                            move || format!("{selector}-label")
                        })
                        .child(control.label.clone()),
                )
                .when(disabled, |row| row.opacity(0.6))
                .when(!disabled, |row| {
                    row.on_click(cx.listener(move |_, _, _, cx| {
                        cx.stop_propagation();
                        cx.emit(
                            if matches!(control.outcome, FindOutcome::IndexOlderChats)
                                && !crate::chat::policy::is_live(cx)
                            {
                                FindOutcome::Unavailable(control.label.clone())
                            } else {
                                control.outcome.clone()
                            },
                        );
                    }))
                })
                .into_any_element();
        }
        let backend = matches!(control.outcome, FindOutcome::SetBackend(_));
        let mut content = div()
            .flex()
            .items_center()
            .gap(px(4.))
            .text_size(px(theme::font_sizes(cx).ui - 2.));
        if let FindOutcome::SetBackend(Some(backend)) = &control.outcome {
            content = content.child(
                div()
                    .text_size(px(7.))
                    .text_color(backend_color(*backend, cx))
                    .child("●"),
            );
        }
        Button::new(id)
            .debug_selector(move || selector.clone())
            .ghost()
            .xsmall()
            .h_auto()
            .line_height(gpui::relative(theme::LABEL_LINE_HEIGHT))
            .px(px(if backend { 9. } else { 8. }))
            .py(px(if backend { 2. } else { 3. }))
            .when(backend, |b| {
                b.rounded_full().border_1().border_color(rgb(if active {
                    p.border
                } else {
                    p.surface
                }))
            })
            .accessibility_label(control.label.clone())
            .child(content.child(control.label.clone()))
            .when(active, |b| b.bg(rgb(p.surface)))
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.stop_propagation();
                cx.emit(control.outcome.clone());
            }))
            .into_any_element()
    }
}

// Iced's open-tab title/detail limits are character counts, not byte offsets.
fn open_lines(session: &OpenSession) -> (String, String) {
    let truncate = |text: &str, limit: usize| {
        if text.chars().count() > limit {
            format!("{}…", text.chars().take(limit - 1).collect::<String>())
        } else {
            text.to_string()
        }
    };
    let detail = if session.detail.is_empty() {
        session.workspace.clone()
    } else {
        format!("{} · {}", session.workspace, session.detail)
    };
    (truncate(&session.title, 48), truncate(&detail, 72))
}

// Plain clickable rows keep content at the Iced inset; Button centres its child.
fn row_button(id: impl Into<gpui::ElementId>, cx: &gpui::App) -> gpui::Stateful<gpui::Div> {
    let p = Palette::current(cx);
    div()
        .id(id)
        .role(gpui::Role::Button)
        .w_full()
        .flex_shrink_0()
        .flex()
        .items_start()
        .text_left()
        .line_height(gpui::relative(theme::LABEL_LINE_HEIGHT))
        .cursor_pointer()
        .hover(move |row| row.bg(rgb(p.overlay)))
}

fn header(id: String, parts: Vec<String>, cx: &gpui::App) -> gpui::Stateful<gpui::Div> {
    let p = Palette::current(cx);
    let selector = id.clone();
    row_button(id, cx)
        .aria_label(parts.join(" "))
        .px(px(6.))
        .py(px(6.))
        .items_center()
        .gap(px(8.))
        .text_size(px(10.))
        .text_color(rgb(p.subtext0))
        .children(parts.into_iter().enumerate().map(move |(i, part)| {
            let selector = selector.clone();
            div()
                .debug_selector(move || format!("{selector}-part-{i}"))
                .when(i == 2, |part| part.text_color(rgb(p.muted)))
                .child(part)
        }))
}

impl FindSidebar {
    /// While a ranking is refreshed, the previous one stays only if the same
    /// search now matches different chats. New text starts from recency.
    fn shown_rank(&self, current: Option<&RankKey>) -> Option<&[String]> {
        if !self.relevant || self.relevance.down {
            return None;
        }
        let (key, order, confident) = self.relevance.result.as_ref()?;
        let current = current?;
        let refreshing =
            self.relevance.in_flight || self.relevance.aborted.as_ref() == Some(current);
        (*confident && (key == current || refreshing && key.same_search(current)))
            .then_some(order.as_slice())
    }
}

impl Render for FindSidebar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::current(cx);
        let font_small = theme::font_sizes(cx).ui - 1.;
        let secondary = font_small - 1.;
        let state = self.state.borrow();
        let current_rank_key = self.relevant.then(|| rank_key(&state)).flatten();
        let rank = self.shown_rank(current_rank_key.as_ref());
        let mut scope = div().flex().gap(px(2.));
        for (i, control) in scopes(&state, &self.facts).into_iter().enumerate() {
            let active = control.outcome == FindOutcome::SetScope(state.filter().scope);
            scope = scope.child(self.control(format!("find-scope-{i}"), control, active, cx));
        }
        let mut backend = div().flex().gap(px(6.));
        for (i, control) in backends().into_iter().enumerate() {
            let active = control.outcome == FindOutcome::SetBackend(state.filter().backend);
            backend = backend.child(self.control(format!("find-backend-{i}"), control, active, cx));
        }
        let mut list = div()
            .id("find-results")
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(2.))
            .overflow_y_scroll()
            .px(px(6.))
            .py(px(4.));
        if state.filter().machine.is_none()
            && matches!(
                crate::workspace_config::ChatFactsSource::resolve(cx),
                crate::workspace_config::ChatFactsSource::Preview
            )
        {
            list = list.child(
                div()
                    .text_size(px(secondary))
                    .text_color(rgb(p.muted))
                    .child(format!(
                        "Saved chat facts · {}",
                        crate::workspace_config::PREVIEW_AGENT_UNAVAILABLE
                    )),
            );
        }
        if !self.facts.open_sessions.is_empty() {
            list = list.child(
                header(
                    "find-open".into(),
                    vec![
                        if self.folds.open_collapsed {
                            "▸"
                        } else {
                            "▾"
                        }
                        .into(),
                        "OPEN".into(),
                        self.facts.open_sessions.len().to_string(),
                    ],
                    cx,
                )
                .debug_selector(|| "find-open".into())
                .on_click(cx.listener(|this, _, _, cx| {
                    this.folds.open_collapsed = !this.folds.open_collapsed;
                    cx.notify();
                })),
            );
            if !self.folds.open_collapsed {
                for (i, session) in self.facts.open_sessions.iter().enumerate() {
                    let (title, detail) = open_lines(session);
                    let id = session.id.clone();
                    list = list.child(
                        row_button(format!("find-open-{i}"), cx)
                            .aria_label(format!("{title}, {detail}"))
                            .debug_selector(move || format!("find-open-{i}"))
                            .px(px(8.))
                            .py(px(4.))
                            .when(session.selected, |b| b.bg(rgb(p.surface)))
                            .child(
                                div()
                                    .w_full()
                                    .whitespace_normal()
                                    .text_left()
                                    .flex()
                                    .items_start()
                                    .gap(px(6.))
                                    .text_size(px(font_small))
                                    .child(
                                        div()
                                            .debug_selector(move || format!("find-open-icon-{i}"))
                                            .flex_shrink_0()
                                            .child(session.marker.trim_end().to_string()),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap(px(1.))
                                            .child(
                                                div()
                                                    .debug_selector(move || {
                                                        format!("find-open-title-{i}")
                                                    })
                                                    .child(title),
                                            )
                                            .child(
                                                div()
                                                    .debug_selector(move || {
                                                        format!("find-open-detail-{i}")
                                                    })
                                                    .text_size(px(secondary))
                                                    .text_color(rgb(p.muted))
                                                    .child(detail),
                                            ),
                                    ),
                            )
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(FindOutcome::Open { id: id.clone() });
                            })),
                    );
                }
            }
        }
        for (i, row) in rows_ordered(&state, &self.owner, &self.facts, &self.folds, rank)
            .into_iter()
            .enumerate()
        {
            match row {
                Row::Machine {
                    id,
                    label,
                    count,
                    expanded,
                } => {
                    let status = self
                        .facts
                        .machine(&id)
                        .map(|m| m.status.clone())
                        .unwrap_or_default();
                    let mut parts = vec![label];
                    if state.filter().scope == ChatScope::Everywhere {
                        parts.insert(0, if expanded { "▾" } else { "▸" }.into());
                        parts.push(count.to_string());
                        if !status.is_empty() {
                            parts.push(status);
                        }
                        list = list.child(
                            header(format!("find-machine-{i}"), parts, cx)
                                .debug_selector(move || format!("find-machine-{i}"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if !this.folds.machines.remove(&id) {
                                        this.folds.machines.insert(id.clone());
                                    }
                                    cx.notify();
                                })),
                        );
                    } else {
                        if !status.is_empty() {
                            parts.push(status);
                        }
                        list = list.child(
                            div()
                                .debug_selector(move || format!("find-machine-{i}"))
                                .flex_shrink_0()
                                .flex()
                                .gap(px(8.))
                                .px(px(2.))
                                .py(px(6.))
                                .text_size(px(10.))
                                .text_color(rgb(p.subtext0))
                                .children(parts.into_iter().map(|part| div().child(part))),
                        );
                    }
                }
                Row::Group { label, count } => {
                    list = list.child(
                        div()
                            .debug_selector(move || format!("find-group-{i}"))
                            .flex_shrink_0()
                            .flex()
                            .gap(px(6.))
                            .px(px(2.))
                            .py(px(6.))
                            .text_size(px(10.))
                            .text_color(rgb(p.muted))
                            .child(label)
                            .child(count.to_string()),
                    );
                }
                Row::Note(note) => {
                    list = list.child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(secondary))
                            .text_color(rgb(p.muted))
                            .child(note),
                    );
                }
                Row::Chat(row) => {
                    let id = row.id.clone();
                    let accessible_title = row.title.clone();
                    let mut meta = div()
                        .debug_selector(move || format!("find-meta-{i}"))
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .text_size(px(secondary))
                        .text_color(rgb(p.muted))
                        .child(row.age);
                    if let Some(branch) = row.branch {
                        meta = meta.child(div().text_color(rgb(p.subtext0)).child(branch));
                    }
                    if let Some(control) = row.open {
                        meta = meta.child(
                            Button::new(format!("find-focus-{i}"))
                                .accessibility_label(control.label.clone())
                                .debug_selector(move || format!("find-focus-{i}"))
                                .ghost()
                                .h_auto()
                                .line_height(gpui::relative(theme::LABEL_LINE_HEIGHT))
                                .p_0()
                                .child(
                                    div()
                                        .text_size(px(secondary))
                                        .text_color(rgb(p.green))
                                        .child(control.label.clone()),
                                )
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.stop_propagation();
                                    cx.emit(control.outcome.clone());
                                })),
                        );
                    }
                    for text in row.meta {
                        meta = meta.child(div().child(text));
                    }
                    let mut lines = div()
                        .w_full()
                        .whitespace_normal()
                        .text_left()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .debug_selector(move || format!("find-title-{i}"))
                                .flex()
                                .gap(px(6.))
                                .text_size(px(font_small))
                                .child(
                                    div()
                                        .text_size(px(8.))
                                        .text_color(backend_color(row.backend, cx))
                                        .child("●"),
                                )
                                .child(div().flex_1().min_w_0().child(row.title)),
                        );
                    for (line, detail) in row.details.into_iter().enumerate() {
                        lines = lines.child(
                            div()
                                .debug_selector(move || format!("find-detail-{i}-{line}"))
                                .text_size(px(secondary))
                                .text_color(rgb(if row.matched_detail == Some(line) {
                                    p.blue
                                } else {
                                    p.subtext0
                                }))
                                .child(detail),
                        );
                    }
                    let content = row_button(format!("find-chat-{i}"), cx)
                        .aria_label(accessible_title)
                        .debug_selector(move || format!("find-chat-{i}"))
                        .flex_1()
                        .min_w_0()
                        .px(px(8.))
                        .py(px(6.))
                        .when(row.child, |s| s.ml(px(18.)))
                        .when(row.selected, |s| {
                            s.bg(rgb(p.surface)).border_1().border_color(rgb(p.border))
                        })
                        .child(lines.child(meta))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(FindOutcome::Select { id: id.clone() })
                        }));
                    let mut line = div()
                        .w_full()
                        .flex_shrink_0()
                        .flex()
                        .items_start()
                        .child(content);
                    if let Some(expanded) = row.fold {
                        let id = row.id;
                        line = line.child(
                            Button::new(format!("find-fold-{i}"))
                                .label(if expanded { "▾" } else { "▸" })
                                .ghost()
                                .h_auto()
                                .px(px(8.))
                                .py(px(6.))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    if !this.folds.roots.remove(&id) {
                                        this.folds.roots.insert(id.clone());
                                    }
                                    cx.notify();
                                })),
                        );
                    }
                    list = list.child(line);
                }
            }
        }
        if state.filter().scope == ChatScope::Everywhere || state.filter().machine.is_none() {
            list = list.child(
                self.control(
                    "find-backfill".into(),
                    Control {
                        label: if self.facts.indexing_older {
                            "Indexing older chats…"
                        } else {
                            "Index older chats"
                        }
                        .into(),
                        outcome: FindOutcome::IndexOlderChats,
                    },
                    false,
                    cx,
                ),
            );
            let note = if crate::task_host::actions_offline(cx) {
                Some(crate::task_host::RECONNECT_AGENT)
            } else {
                self.facts.indexing_note.as_deref()
            };
            if let Some(note) = note {
                list = list.child(
                    div()
                        .debug_selector(|| "find-backfill-note".into())
                        .text_size(px(secondary))
                        .text_color(rgb(p.muted))
                        .child(note.to_owned()),
                );
            }
        }
        for (i, control) in widen_suggestions(&state, &self.facts)
            .into_iter()
            .enumerate()
        {
            list = list.child(self.control(format!("find-widen-{i}"), control, false, cx));
        }
        for machine in self
            .facts
            .machines
            .iter()
            .filter(|machine| self.more.contains(&machine.id))
        {
            let label = if self.more.len() == 1 {
                "More results".into()
            } else {
                format!("More results from {}", machine.name)
            };
            let control = Control {
                label,
                outcome: FindOutcome::MoreResults(machine.id.clone()),
            };
            list =
                list.child(self.control(format!("find-more-{}", machine.name), control, false, cx));
        }
        let mut search = div()
            .flex()
            .gap_1()
            .child(Input::new(&self.query).small().text_size(px(font_small)));
        if self
            .ranking_available
            .unwrap_or(self.facts.relevance_available)
        {
            search = search.child(
                Button::new("find-relevant")
                    .debug_selector(|| "find-relevant".into())
                    .label("Relevant")
                    .outline()
                    .xsmall()
                    .disabled(self.facts.relevance_down || self.relevance.down)
                    .when(self.relevant && !self.facts.relevance_down, |b| {
                        b.bg(rgb(p.surface))
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.relevant = !this.relevant;
                        if !this.relevant {
                            this.relevance.error = None;
                        }
                        this.request_rank(cx);
                        cx.notify();
                    })),
            );
        }
        div()
            .id("find-sidebar")
            .debug_selector(|| "find-sidebar".into())
            .size_full()
            .flex()
            .flex_col()
            .gap_1()
            .min_h_0()
            .bg(rgb(p.base))
            .text_color(rgb(p.text))
            .text_left()
            .font_family(theme::LABEL_FONT)
            .line_height(gpui::relative(theme::LABEL_LINE_HEIGHT))
            .text_size(px(font_small))
            .child(div().px_2().py(px(6.)).child(search))
            .child(div().px_2().child(scope))
            .child(div().px_2().py(px(2.)).child(backend))
            .children(self.ranking_status.map(|note| {
                div()
                    .debug_selector(|| "find-ranking-status".into())
                    .px_2()
                    .child(note)
            }))
            .when(self.relevant && self.ranking_status.is_none(), |panel| {
                let note = if let Some(error) = &self.relevance.error {
                    Some(format!("{error} · showing recent"))
                } else if current_rank_key.is_none() {
                    Some("relevance order covers this Mac's chats only".into())
                } else if self.relevance.in_flight {
                    Some("ranking by relevance…".into())
                } else if self
                    .relevance
                    .result
                    .as_ref()
                    .is_some_and(|(key, _, confident)| {
                        Some(key) == current_rank_key.as_ref() && !confident
                    })
                {
                    Some("not confident, showing recent".into())
                } else {
                    None
                };
                panel.children(note.map(|note| div().px_2().child(note)))
            })
            .child(list)
    }
}

fn backend_color(backend: ChatBackend, cx: &gpui::App) -> gpui::Hsla {
    let dark = gpui_component::Theme::global(cx).mode.is_dark();
    rgb(match (backend, dark) {
        (ChatBackend::Claude, true) => 0xfab387,
        (ChatBackend::Claude, false) => 0xfe640b,
        (ChatBackend::Codex, true) => 0x89b4fa,
        (ChatBackend::Codex, false) => 0x1e66f5,
        (ChatBackend::Pi, true) => 0xcba6f7,
        (ChatBackend::Pi, false) => 0x8839ef,
    })
    .into()
}

fn preview_actions(
    entry: &ChatIndexEntry,
    id: &ChatRef,
    facts: &FindFacts,
) -> (Vec<Control>, String) {
    let resume = |label: &str, mode| Control {
        label: label.into(),
        outcome: FindOutcome::Resume {
            id: id.clone(),
            mode,
        },
    };
    if let Some(session) = facts.open(id) {
        if let Some((_, destination)) = facts.remote_chat_moves.iter().find(|(chat, _)| chat == id)
        {
            return (
                vec![resume("Open Chat", ResumeMode::Chat)],
                format!("open in {} — moves to {destination}", session.workspace),
            );
        }
        return (
            vec![Control {
                label: "Go to Session".into(),
                outcome: FindOutcome::Open { id: id.clone() },
            }],
            "already open in a session — one process per conversation".into(),
        );
    }
    let remote = id.remote_id.is_some();
    let machine = facts.machine(&id.remote_id);
    let name = facts.machine_name(&id.remote_id);
    if remote && machine.is_none_or(|m| !m.reachable) {
        return (
            vec![],
            format!(
                "{name} is unreachable — shown from the cached index; resume when it reconnects"
            ),
        );
    }
    if remote && facts.running_remote.contains(id) {
        return (
            vec![resume("Open Chat", ResumeMode::Chat)],
            format!("● running on {name}"),
        );
    }
    if entry.dead_cwd {
        return if remote {
            (
                vec![],
                "the recorded directory is gone on the remote machine".into(),
            )
        } else {
            (
                vec![resume(
                    "Recreate directory & resume",
                    ResumeMode::RecreateDirectory,
                )],
                "the recorded directory was deleted; resume only works from it".into(),
            )
        };
    }
    let mut controls = vec![resume("Resume as Session", ResumeMode::Session)];
    let host = if remote {
        gitterm_core::chats::ChatMachine::Remote {
            claude_chat: machine.is_some_and(|m| m.claude_chat),
        }
    } else {
        gitterm_core::chats::ChatMachine::Local
    };
    if gitterm_core::chats::can_resume_as_chat(entry, host, false) {
        controls.push(resume("Resume as Chat", ResumeMode::Chat));
    }
    let note = if entry.possibly_running() {
        "◐ transcript is still growing — may be running in a terminal GitTerm didn't start".into()
    } else if remote {
        format!("starts an agentd session on {name}")
    } else {
        "resumes in the recorded directory".into()
    };
    (controls, note)
}

/// Companion centre view; subscribe to the same outcomes as the sidebar.
pub struct FindPreview {
    state: Rc<RefCell<State>>,
    owner: String,
    facts: FindFacts,
    raw_expanded: bool,
    idle_expanded: bool,
    ask_expanded: bool,
    reply_expanded: bool,
    file_overlay: bool,
    workspace_picker: bool,
}

impl EventEmitter<FindOutcome> for FindPreview {}

impl FindPreview {
    pub fn new(state: Rc<RefCell<State>>, owner: String, facts: FindFacts) -> Self {
        Self {
            state,
            owner,
            facts,
            raw_expanded: false,
            idle_expanded: false,
            ask_expanded: false,
            reply_expanded: false,
            file_overlay: false,
            workspace_picker: false,
        }
    }

    pub fn refresh(&mut self, facts: FindFacts, cx: &mut Context<Self>) {
        self.facts = facts;
        cx.notify();
    }
}

fn overview_place(
    facts: &FindFacts,
    session: &OpenSession,
    indexed: Option<&ChatIndexEntry>,
) -> String {
    let mut parts = vec![facts.machine_name(&session.id.remote_id)];
    if let Some(entry) = indexed {
        parts.push(entry.group_name());
        if let Some(branch) = &entry.branch {
            parts.push(branch.clone());
        }
        parts.push(entry.backend.label().into());
    } else {
        parts.extend([session.workspace.clone(), session.detail.clone()]);
    }
    parts
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

fn child_time(child: &overview::ChildActivity, now: std::time::SystemTime) -> String {
    if child.status.is_active() {
        child
            .started_at
            .and_then(|at| now.duration_since(at).ok())
            .map(overview::format_elapsed)
            .unwrap_or_default()
    } else {
        child
            .finished_at
            .map(|at| overview::format_ago(at, now))
            .unwrap_or_default()
    }
}

struct OverviewRow {
    icon: &'static str,
    title: String,
    meta: String,
    detail: Option<String>,
    gist: Option<String>,
    right: String,
    target: overview::NavTarget,
    indent: bool,
}
struct OverviewGroup {
    label: &'static str,
    rows: Vec<OverviewRow>,
}
fn overview_groups(
    snapshot: &overview::OverviewSnapshot,
    now: std::time::SystemTime,
) -> Vec<OverviewGroup> {
    let sections = overview::sections(snapshot, now);
    let elapsed = |at: Option<std::time::SystemTime>| {
        at.and_then(|at| now.duration_since(at).ok())
            .map(overview::format_elapsed)
            .unwrap_or_default()
    };
    let ago = |at: Option<std::time::SystemTime>| {
        at.map(|at| overview::format_ago(at, now))
            .unwrap_or_default()
    };
    let with_cost = |time: String, cost: Option<f64>| match (time.is_empty(), cost) {
        (_, None) => time,
        (true, Some(c)) => overview::format_cost(c),
        (false, Some(c)) => format!("{time} · {}", overview::format_cost(c)),
    };
    let place = |machine: &str, repo: &str, branch: Option<&str>| {
        [
            Some(machine.to_string()),
            (!repo.is_empty()).then(|| match branch {
                Some(b) => format!("{repo} · {b}"),
                None => repo.to_string(),
            }),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ")
    };
    let chat_place = |chat: &overview::ChatSnapshot| {
        let mut parts = vec![
            place(&chat.machine, &chat.repo, chat.branch.as_deref()),
            chat.harness.label().into(),
        ];
        if let Some(model) = &chat.model {
            parts.push(model.clone());
        }
        parts.join(" · ")
    };
    let mut groups = vec![];
    groups.push(OverviewGroup {
        label: "NEEDS YOU",
        rows: sections
            .needs_you
            .iter()
            .map(|r| OverviewRow {
                icon: "●",
                title: r
                    .parent
                    .map(|p| format!("{} · for {p}", r.title))
                    .unwrap_or_else(|| r.title.into()),
                meta: match r.harness {
                    Some(h) => format!("{} · {}", place(r.machine, r.repo, r.branch), h.label()),
                    None => place(r.machine, r.repo, r.branch),
                },
                detail: Some(r.what.into()),
                gist: r.gist.and_then(overview::gist_line),
                right: ago(r.last_activity),
                target: r.target.clone(),
                indent: false,
            })
            .collect(),
    });
    let mut working = vec![];
    for row in sections.working {
        match row {
            overview::WorkingRow::Chat(chat) => {
                working.push(OverviewRow {
                    icon: "▶",
                    title: chat.title.clone(),
                    meta: chat_place(chat),
                    detail: Some(chat.step.clone().unwrap_or_else(|| "Working".into())),
                    gist: chat.gist.as_ref().and_then(overview::gist_line),
                    right: with_cost(elapsed(chat.turn_started_at), chat.cost_usd),
                    target: chat.target.clone(),
                    indent: false,
                });
                for child in chat.children.iter().filter(|c| c.status.is_active()) {
                    working.push(OverviewRow {
                        icon: "↳",
                        title: child.label.clone(),
                        meta: String::new(),
                        detail: Some(
                            child
                                .step
                                .clone()
                                .unwrap_or_else(|| child.status.label().into()),
                        ),
                        gist: None,
                        right: elapsed(child.started_at),
                        target: child.target.clone(),
                        indent: true,
                    });
                }
            }
            overview::WorkingRow::Detached(d) => working.push(OverviewRow {
                icon: "▶",
                title: d.child.label.clone(),
                meta: format!("for {} · {}", d.parent, d.machine),
                detail: Some(
                    d.child
                        .step
                        .clone()
                        .unwrap_or_else(|| d.child.status.label().into()),
                ),
                gist: None,
                right: elapsed(d.child.started_at),
                target: d.child.target.clone(),
                indent: false,
            }),
        }
    }
    groups.push(OverviewGroup {
        label: "WORKING NOW",
        rows: working,
    });
    groups.push(OverviewGroup {
        label: "RECENTLY FINISHED · LAST 4 HOURS",
        rows: sections
            .finished
            .iter()
            .map(|r| OverviewRow {
                icon: if r.failed { "!" } else { "✓" },
                title: r
                    .parent
                    .map(|p| format!("{} · for {p}", r.title))
                    .unwrap_or_else(|| r.title.into()),
                meta: place(r.machine, r.repo, r.branch),
                detail: Some(r.result.into()),
                gist: r.gist.and_then(overview::gist_line),
                right: with_cost(overview::format_ago(r.at, now), r.cost_usd),
                target: r.target.clone(),
                indent: false,
            })
            .collect(),
    });
    groups.push(OverviewGroup {
        label: "IDLE BUT OPEN",
        rows: sections
            .idle
            .iter()
            .map(|chat| OverviewRow {
                icon: "✦",
                title: chat.title.clone(),
                meta: chat_place(chat),
                detail: if chat.state == overview::ChatState::Exited {
                    Some("Exited".into())
                } else {
                    chat.last_finished
                        .as_ref()
                        .map(|t| t.result.clone())
                        .or_else(|| chat.gist.as_ref().and_then(|g| g.reply.clone()))
                },
                gist: chat.gist.as_ref().and_then(overview::gist_line),
                right: with_cost(ago(chat.last_activity), chat.cost_usd),
                target: chat.target.clone(),
                indent: false,
            })
            .collect(),
    });
    groups
}

impl FindPreview {
    fn workspace_actions(&self, entry: &ChatIndexEntry, cx: &Context<Self>) -> gpui::Div {
        let root = entry.root_id.as_ref().unwrap_or(&entry.id);
        let owner = self
            .facts
            .workspaces
            .iter()
            .find(|w| w.chats.contains(root));
        let mut line = div().flex().flex_wrap().gap_2();
        if let Some(owner) = owner {
            let id = ChatRef::local(&entry.id);
            let label = format!(
                "Go to {}",
                gitterm_core::work::summary::shorten(&owner.name, 30)
            );
            line = line.child(format!("in workspace {}", owner.name)).child(
                Button::new("find-workspace-owner")
                    .debug_selector(|| "find-workspace-owner".into())
                    .label(label.clone())
                    .outline()
                    .xsmall()
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(if crate::chat::policy::is_live(cx) {
                            FindOutcome::GoToChatOwner { id: id.clone() }
                        } else {
                            FindOutcome::Unavailable(label.clone())
                        });
                    })),
            );
        } else if entry.root_id.is_none() {
            let id = ChatRef::local(&entry.id);
            line = line.child(
                Button::new("find-workspace-make")
                    .debug_selector(|| "find-workspace-make".into())
                    .label("Make workspace")
                    .outline()
                    .xsmall()
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(if crate::chat::policy::is_live(cx) {
                            FindOutcome::MakeWorkspace { id: id.clone() }
                        } else {
                            FindOutcome::Unavailable("Make workspace".into())
                        });
                    })),
            );
        }
        let targets: Vec<_> = self
            .facts
            .workspaces
            .iter()
            .filter(|w| w.open && !w.chats.contains(root))
            .collect();
        if !targets.is_empty() {
            let label = if entry.root_id.is_some() {
                "Add its coordinator to workspace…"
            } else {
                "Add to workspace…"
            };
            line = line.child(
                Button::new("find-workspace-add")
                    .debug_selector(|| "find-workspace-add".into())
                    .label(label)
                    .outline()
                    .xsmall()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if crate::chat::policy::is_live(cx) {
                            this.workspace_picker = !this.workspace_picker;
                            cx.notify();
                        } else {
                            cx.emit(FindOutcome::Unavailable(label.into()));
                        }
                    })),
            );
        }
        let mut block = div().flex().flex_col().gap_2().child(line);
        if self.workspace_picker {
            let mut picker = div().flex().flex_wrap().gap_2();
            for target in targets {
                let workspace = target.id;
                let id = ChatRef::local(&entry.id);
                picker = picker.child(
                    Button::new(format!("find-workspace-target-{workspace}"))
                        .debug_selector(move || format!("find-workspace-target-{workspace}"))
                        .label(target.name.clone())
                        .outline()
                        .xsmall()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.workspace_picker = false;
                            cx.emit(FindOutcome::AddToWorkspace {
                                id: id.clone(),
                                workspace,
                            });
                        })),
                );
            }
            block = block.child(picker);
        }
        block
    }

    fn projected_overview(&self, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        let p = Palette::current(cx);
        let small = theme::font_sizes(cx).ui - 1.;
        let snapshot = &self.facts.overview;
        let sections = overview::sections(snapshot, std::time::SystemTime::now());
        let mut summary = vec![];
        if !sections.needs_you.is_empty() {
            summary.push(format!("{} need you", sections.needs_you.len()));
        }
        if !sections.working.is_empty() {
            summary.push(format!("{} working", sections.working.len()));
        }
        summary.push(format!("{} open", snapshot.chats.len()));
        let mut body = div()
            .id("find-overview")
            .debug_selector(|| "find-overview".into())
            .size_full()
            .overflow_y_scroll()
            .px(px(18.))
            .py(px(14.))
            .flex()
            .flex_col()
            .gap(px(2.))
            .child(div().text_size(px(small + 3.)).child("Overview"))
            .child(div().text_color(rgb(p.subtext0)).child(summary.join(" · ")));
        for machine in &self.facts.machines {
            body = body.child(
                div()
                    .text_color(rgb(p.muted))
                    .child(format!("{} {}", machine.name, machine.status)),
            );
        }
        if let Some(error) = &self.facts.overview_error {
            body = body.child(div().text_color(rgb(p.muted)).child(error.clone()));
        }
        if self.facts.omitted_overview_sessions > 0 {
            body = body.child(div().text_color(rgb(p.muted)).child(format!(
                "{} older sessions omitted",
                self.facts.omitted_overview_sessions
            )));
        }
        let groups = overview_groups(snapshot, std::time::SystemTime::now());
        for (group_index, group) in groups
            .into_iter()
            .enumerate()
            .filter(|(_, g)| !g.rows.is_empty())
        {
            if group.label == "IDLE BUT OPEN" {
                body = body.child(
                    header(
                        "find-overview-idle".into(),
                        vec![
                            if self.idle_expanded { "▾" } else { "▸" }.into(),
                            group.label.into(),
                            group.rows.len().to_string(),
                        ],
                        cx,
                    )
                    .debug_selector(|| "find-overview-idle".into())
                    .aria_expanded(self.idle_expanded)
                    .pt(px(10.))
                    .pb(px(4.))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.idle_expanded = !this.idle_expanded;
                        cx.notify();
                    })),
                );
                if !self.idle_expanded {
                    continue;
                }
            } else {
                let count = if group_index == 1 {
                    sections.working.len()
                } else {
                    group.rows.len()
                };
                body = body.child(
                    div()
                        .flex()
                        .gap_2()
                        .pt(px(14.))
                        .pb(px(4.))
                        .px(px(6.))
                        .text_size(px(10.))
                        .text_color(rgb(p.subtext0))
                        .child(group.label)
                        .child(count.to_string()),
                );
            }
            for (row_index, row) in group.rows.into_iter().enumerate() {
                let key = format!("find-activity-{group_index}-{row_index}");
                let selector = key.clone();
                let detail_selector = format!("{key}-detail");
                let right_selector = format!("{key}-right");
                let mut lines = div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .child(row.title.clone());
                if !row.meta.is_empty() {
                    lines = lines.child(
                        div()
                            .text_size(px(small - 1.))
                            .text_color(rgb(p.muted))
                            .child(row.meta),
                    );
                }
                if let Some(detail) = row.detail {
                    lines = lines.child(
                        div()
                            .debug_selector(move || detail_selector.clone())
                            .text_color(rgb(if group_index == 0 {
                                p.peach
                            } else {
                                p.subtext0
                            }))
                            .child(detail),
                    );
                }
                if let Some(gist) = row.gist {
                    lines = lines.child(div().text_color(rgb(p.muted)).child(gist));
                }
                let target = row.target;
                body = body.child(
                    row_button(key, cx)
                        .debug_selector(move || selector.clone())
                        .aria_label(row.title)
                        .px(px(10.))
                        .py(px(5.))
                        .pl(px(if row.indent { 32. } else { 10. }))
                        .gap(px(8.))
                        .text_size(px(small))
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_color(rgb(if group_index == 0 {
                                    p.peach
                                } else if group_index == 3 {
                                    p.muted
                                } else {
                                    p.green
                                }))
                                .child(row.icon),
                        )
                        .child(lines)
                        .child(
                            div()
                                .debug_selector(move || right_selector.clone())
                                .flex_shrink_0()
                                .text_size(px(small - 1.))
                                .text_color(rgb(p.subtext0))
                                .child(row.right),
                        )
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(FindOutcome::OverviewGo(Box::new(target.clone())))
                        })),
                );
            }
        }
        body
    }

    fn overview(&self, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        if !self.facts.overview.is_empty() {
            return self.projected_overview(cx);
        }
        let p = Palette::current(cx);
        let font = theme::font_sizes(cx).ui;
        let small = font - 1.;
        let class = |s: &&OpenSession| match s.marker.as_str() {
            "●" => 0,
            "▶" => 1,
            _ => 2,
        };
        let counts = [0, 1, 2].map(|n| {
            self.facts
                .open_sessions
                .iter()
                .filter(|s| class(s) == n)
                .count()
        });
        let mut summary = vec![];
        if counts[0] > 0 {
            summary.push(format!("{} need you", counts[0]));
        }
        if counts[1] > 0 {
            summary.push(format!("{} working", counts[1]));
        }
        summary.push(format!("{} open", self.facts.open_sessions.len()));
        let mut body = div()
            .id("find-overview")
            .debug_selector(|| "find-overview".into())
            .size_full()
            .overflow_y_scroll()
            .px(px(18.))
            .py(px(14.))
            .flex()
            .flex_col()
            .gap(px(2.))
            .child(div().text_size(px(font + 2.)).child("Overview"))
            .child(div().text_color(rgb(p.subtext0)).child(summary.join(" · ")));
        for machine in &self.facts.machines {
            body = body.child(
                div()
                    .text_color(rgb(p.muted))
                    .child(format!("{} {}", machine.name, machine.status)),
            );
        }
        if let Some(error) = &self.facts.overview_error {
            body = body.child(div().text_color(rgb(p.muted)).child(error.clone()));
        }
        if self.facts.open_sessions.is_empty() && self.facts.running_remote.is_empty() {
            return body.child(div().p_4().child("Nothing open or running")).child("Chats, CLI sessions and Codex delegations show up here while they are open or running, on this Mac and connected machines. Pick a conversation on the left to preview it.");
        }
        for (group, label) in ["NEEDS YOU", "WORKING NOW", "IDLE BUT OPEN"]
            .into_iter()
            .enumerate()
        {
            if counts[group] == 0 {
                continue;
            }
            if group == 2 {
                body = body.child(
                    header(
                        "find-overview-idle".into(),
                        vec![
                            if self.idle_expanded { "▾" } else { "▸" }.into(),
                            label.into(),
                            counts[group].to_string(),
                        ],
                        cx,
                    )
                    .debug_selector(|| "find-overview-idle".into())
                    .aria_expanded(self.idle_expanded)
                    .pt(px(10.))
                    .pb(px(4.))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.idle_expanded = !this.idle_expanded;
                        cx.notify();
                    })),
                );
                if !self.idle_expanded {
                    continue;
                }
            } else {
                body = body.child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .gap(px(8.))
                        .pt(px(14.))
                        .pb(px(4.))
                        .px(px(6.))
                        .text_size(px(10.))
                        .text_color(rgb(p.subtext0))
                        .child(label)
                        .child(
                            div()
                                .text_color(rgb(p.muted))
                                .child(counts[group].to_string()),
                        ),
                );
            }
            for (i, session) in self
                .facts
                .open_sessions
                .iter()
                .enumerate()
                .filter(|(_, s)| class(s) == group)
            {
                let id = session.id.clone();
                let indexed = entry(&self.state.borrow(), &id).cloned();
                let place = overview_place(&self.facts, session, indexed.as_ref());
                let color = match group {
                    0 => p.peach,
                    1 => p.green,
                    _ => p.muted,
                };
                // shortcut: OpenSession exposes no elapsed/cost or gist facts;
                // show indexed activity age until the host supplies those facts.
                let right = indexed
                    .as_ref()
                    .map(|entry| format!("{} ago", chats::format_age(entry.mtime)))
                    .unwrap_or_default();
                let detail = match group {
                    0 => Some("waiting for you".to_string()),
                    1 => Some("Working".to_string()),
                    _ => indexed.as_ref().and_then(|entry| entry.latest.clone()),
                };
                let mut lines = div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .child(
                        div()
                            .debug_selector(move || format!("find-overview-title-{i}"))
                            .text_size(px(small))
                            .child(session.title.clone()),
                    )
                    .child(
                        div()
                            .debug_selector(move || format!("find-overview-meta-{i}"))
                            .text_size(px(small - 1.))
                            .text_color(rgb(p.muted))
                            .child(place),
                    );
                if let Some(detail) = detail {
                    lines = lines.child(
                        div()
                            .debug_selector(move || format!("find-overview-detail-{i}"))
                            .text_size(px(small))
                            .text_color(rgb(match group {
                                0 => p.peach,
                                1 => p.subtext0,
                                _ => p.muted,
                            }))
                            .child(detail),
                    );
                }
                body = body.child(
                    row_button(format!("find-overview-row-{i}"), cx)
                        .debug_selector(move || format!("find-overview-row-{i}"))
                        .aria_label(session.title.clone())
                        .px(px(10.))
                        .py(px(5.))
                        .gap(px(8.))
                        .child(
                            div()
                                .debug_selector(move || format!("find-overview-icon-{i}"))
                                .flex_shrink_0()
                                .text_size(px(small))
                                .text_color(rgb(color))
                                .child(session.marker.clone()),
                        )
                        .child(lines)
                        .child(
                            div()
                                .debug_selector(move || format!("find-overview-right-{i}"))
                                .flex_shrink_0()
                                .text_size(px(small - 1.))
                                .text_color(rgb(p.subtext0))
                                .child(right),
                        )
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(FindOutcome::Open { id: id.clone() })
                        })),
                );
            }
        }
        for (i, id) in self.facts.running_remote.iter().enumerate() {
            let state = self.state.borrow();
            let indexed = entry(&state, id);
            let title = indexed
                .map(|e| e.title.clone())
                .unwrap_or_else(|| id.id.clone());
            let disabled = indexed.is_none();
            let id = id.clone();
            body = body.child(
                row_button(format!("find-overview-remote-{i}"), cx)
                    .debug_selector(move || format!("find-overview-remote-{i}"))
                    .aria_label(format!(
                        "▶ {} · {}",
                        title,
                        self.facts.machine_name(&id.remote_id)
                    ))
                    .px(px(10.))
                    .py(px(5.))
                    .gap(px(8.))
                    .when(disabled, |row| row.cursor_default().opacity(0.5))
                    .child(
                        div()
                            .debug_selector(move || format!("find-overview-remote-icon-{i}"))
                            .text_color(rgb(p.green))
                            .child("▶"),
                    )
                    .child(
                        div()
                            .debug_selector(move || format!("find-overview-remote-title-{i}"))
                            .child(format!(
                                "{} · {}",
                                title,
                                self.facts.machine_name(&id.remote_id)
                            )),
                    )
                    .on_click(cx.listener(move |_, _, _, cx| {
                        if !disabled {
                            cx.emit(FindOutcome::Select { id: id.clone() })
                        }
                    })),
            );
        }
        body
    }

    fn summary(
        &self,
        entry: &ChatIndexEntry,
        id: &ChatRef,
        preview: Option<&PreviewData>,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let p = Palette::current(cx);
        let small = theme::font_sizes(cx).ui - 1.;
        let section = |label: &str, count: Option<String>| {
            div()
                .flex()
                .gap(px(8.))
                .text_size(px(10.))
                .text_color(rgb(p.subtext0))
                .child(label.to_string())
                .children(count.map(|n| div().text_color(rgb(p.muted)).child(n)))
        };
        let mut out = div().flex().flex_col().gap_3();
        let live = self
            .facts
            .digests
            .iter()
            .find(|(chat, _)| chat == id)
            .map(|(_, d)| Summary::from_digest(d.clone()));
        let Some(summary) = live.as_ref().or(preview.map(|p| &p.summary)) else {
            return out.child("reading the conversation…");
        };
        if let Some(session) = self.facts.open(id)
            && session.marker == "▶"
        {
            let step = self
                .facts
                .overview
                .chats
                .iter()
                .find(|c| c.chat.as_ref() == Some(id))
                .and_then(|c| c.step.clone())
                .unwrap_or_else(|| session.detail.clone());
            out = out.child("DOING NOW").child(step);
        }
        if let Some(full) = &summary.ask {
            let (clipped, cut) = clip_lines(full, 4);
            out = out.child("ASKED FOR").child(
                div()
                    .debug_selector(|| "find-summary-ask-text".into())
                    .child(if self.ask_expanded {
                        full.clone()
                    } else {
                        clipped
                    }),
            );
            if cut {
                out = out.child(
                    row_button("find-summary-ask", cx)
                        .debug_selector(|| "find-summary-ask".into())
                        .aria_label(if self.ask_expanded { "less" } else { "more" })
                        .px(px(6.))
                        .py(px(2.))
                        .child(
                            div()
                                .debug_selector(|| "find-summary-ask-label".into())
                                .child(if self.ask_expanded { "less" } else { "more" }),
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.ask_expanded = !this.ask_expanded;
                            cx.notify();
                        })),
                );
            }
        }
        if !summary.todos.is_empty() {
            let done = summary
                .todos
                .iter()
                .filter(|i| i.status == digest::TodoStatus::Completed)
                .count();
            out = out.child(section(
                "PROGRESS",
                Some(format!("{done}/{}", summary.todos.len())),
            ));
            for (i, item) in summary.todos.iter().enumerate() {
                let (glyph, color, text) = match item.status {
                    digest::TodoStatus::Completed => ("✓", p.green, p.subtext0),
                    digest::TodoStatus::InProgress => ("▶", p.lavender, p.text),
                    digest::TodoStatus::Pending => ("○", p.muted, p.subtext0),
                    digest::TodoStatus::Cancelled => ("–", p.muted, p.muted),
                };
                out = out.child(
                    div()
                        .debug_selector(move || format!("find-summary-todo-{i}"))
                        .flex()
                        .gap(px(8.))
                        .child(div().text_color(rgb(color)).child(glyph))
                        .child(div().text_color(rgb(text)).child(item.text.clone())),
                );
            }
        }
        let (_, agents) = digest::chat_in_overview(&self.facts.overview, id);
        if !agents.is_empty() {
            out = out.child(section("AGENTS", Some(agents.len().to_string())));
            for (i, child) in agents.iter().enumerate() {
                let target = child.target.clone();
                let detail = child
                    .step
                    .as_ref()
                    .or(child.result.as_ref())
                    .map(|s| format!("{} · {s}", child.status.label()))
                    .unwrap_or_else(|| child.status.label().into());
                let right = child_time(child, std::time::SystemTime::now());
                out = out.child(
                    row_button(format!("find-summary-agent-{i}"), cx)
                        .debug_selector(move || format!("find-summary-agent-{i}"))
                        .px(px(10.))
                        .py(px(5.))
                        .gap(px(8.))
                        .text_size(px(small))
                        .child({
                            let (icon, color) = match child.status {
                                overview::ChildStatus::Running => ("▶", p.green),
                                overview::ChildStatus::Queued => ("…", p.muted),
                                overview::ChildStatus::Blocked => ("●", p.yellow),
                                overview::ChildStatus::Done => ("✓", p.green),
                                overview::ChildStatus::Failed => ("!", p.red),
                                overview::ChildStatus::Stopped => ("○", p.muted),
                            };
                            div().flex_shrink_0().text_color(rgb(color)).child(icon)
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(1.))
                                .child(child.label.clone())
                                .child(div().text_color(rgb(p.subtext0)).child(detail)),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(small - 1.))
                                .text_color(rgb(p.subtext0))
                                .child(right),
                        )
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(FindOutcome::OverviewGo(Box::new(target.clone())))
                        })),
                );
            }
        }
        if !summary.files.is_empty() {
            out = out.child(format!("FILES TOUCHED {}", summary.files.len()));
            for (i, path) in summary.files.iter().take(8).enumerate() {
                let full = entry.cwd.join(path);
                let shown = full
                    .strip_prefix(&entry.cwd)
                    .ok()
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| path.clone());
                if id.remote_id.is_none() && self.facts.local_files_openable {
                    out = out.child(
                        row_button(format!("find-summary-file-{i}"), cx)
                            .debug_selector(move || format!("find-summary-file-{i}"))
                            .aria_label(shown.clone())
                            .px(px(6.))
                            .py(px(2.))
                            .child(
                                div()
                                    .debug_selector(move || format!("find-summary-file-label-{i}"))
                                    .child(shown),
                            )
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(FindOutcome::OpenFile(full.clone()))
                            })),
                    );
                } else {
                    out = out.child(shown);
                }
            }
            if summary.files.len() > 8 {
                out = out.child(format!("+{} more", summary.files.len() - 8));
            }
        }
        if self.facts.open(id).is_some_and(|s| s.marker == "●") {
            // Iced's ChatOverviewGo jumps to the waiting session's tab; this
            // button shows only while that session is open here.
            let target = id.clone();
            out = out.child("WAITING ON YOU");
            if summary.waiting.is_empty() {
                let what = self
                    .facts
                    .overview
                    .chats
                    .iter()
                    .find(|c| c.chat.as_ref() == Some(id))
                    .and_then(|c| match &c.state {
                        overview::ChatState::NeedsYou { what } => Some(what.clone()),
                        _ => None,
                    })
                    .unwrap_or_else(|| "waiting for you".into());
                out = out.child(what);
            }
            for (i, ask) in summary.waiting.iter().enumerate() {
                let mut line = div()
                    .flex()
                    .flex_col()
                    .debug_selector(move || format!("find-summary-wait-{i}"));
                match ask {
                    digest::WaitingAsk::Permission { tool, detail } => {
                        line = line.child(
                            div()
                                .text_color(rgb(p.yellow))
                                .child(format!("Permission · {tool}")),
                        );
                        if let Some(detail) = detail {
                            line =
                                line.child(div().font_family("monospace").child(
                                    digest::clip_lines(detail, digest::ASK_PREVIEW_LINES).0,
                                ));
                        }
                    }
                    digest::WaitingAsk::Question { questions } => {
                        line = line.child(div().text_color(rgb(p.yellow)).child("Question"));
                        for q in questions {
                            line = line.child(q.clone());
                        }
                    }
                }
                out = out.child(line);
            }
            out = out.child(
                Button::new("find-summary-prompt")
                    .debug_selector(|| "find-summary-prompt".into())
                    .label("Go to prompt")
                    .outline()
                    .xsmall()
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(FindOutcome::Open { id: target.clone() })
                    })),
            );
        }
        if let Some(full) = &summary.reply {
            let (clipped, cut) = clip_lines(full, 16);
            out = out.child("LATEST REPLY").child(
                div()
                    .debug_selector(|| "find-summary-reply-text".into())
                    .child(if self.reply_expanded {
                        full.clone()
                    } else {
                        clipped
                    }),
            );
            if cut {
                out = out.child(
                    row_button("find-summary-reply", cx)
                        .debug_selector(|| "find-summary-reply".into())
                        .aria_label(if self.reply_expanded { "less" } else { "more" })
                        .px(px(6.))
                        .py(px(2.))
                        .child(
                            div()
                                .debug_selector(|| "find-summary-reply-label".into())
                                .child(if self.reply_expanded { "less" } else { "more" }),
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.reply_expanded = !this.reply_expanded;
                            cx.notify();
                        })),
                );
            }
        }
        out
    }
}

impl Render for FindPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::current(cx);
        let state = self.state.borrow();
        let mut pane = div()
            .id("find-preview")
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(rgb(p.base))
            .text_color(rgb(p.text))
            .font_family(theme::LABEL_FONT)
            .line_height(gpui::relative(theme::LABEL_LINE_HEIGHT))
            .text_size(px(theme::font_sizes(cx).ui - 1.));
        let Some(selection) = state.selected(&self.owner) else {
            return pane.child(self.overview(cx));
        };
        let close = Button::new("find-close-preview")
            .debug_selector(|| "find-close-preview".into())
            .label("✕")
            .ghost()
            .small()
            .on_click(cx.listener(|_, _, _, cx| cx.emit(FindOutcome::ClosePreview)));
        let Some(entry) = state.selected_entry(&self.owner) else {
            return pane
                .child(div().p_4().child("conversation no longer in the index"))
                .child(close);
        };
        let preview = state.preview(&self.owner);
        let (actions, note) = preview_actions(entry, &selection.chat, &self.facts);
        let mut controls = div().flex().flex_wrap().gap_2();
        for (i, control) in actions.into_iter().enumerate() {
            controls = controls.child(
                Button::new(format!("find-preview-action-{i}"))
                    .debug_selector(move || format!("find-preview-action-{i}"))
                    .label(control.label.clone())
                    .outline()
                    .small()
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(
                            if matches!(control.outcome, FindOutcome::Resume { .. })
                                && !crate::chat::policy::is_live(cx)
                            {
                                FindOutcome::Unavailable(control.label.clone())
                            } else {
                                control.outcome.clone()
                            },
                        );
                    })),
            );
        }
        let mut place = vec![
            self.facts.machine_name(&selection.chat.remote_id),
            entry.group_name(),
        ];
        if let Some(branch) = &entry.branch {
            place.push(branch.clone());
        }
        let count = preview
            .and_then(|p| p.message_count)
            .map(|n| format!(" · {n} messages"))
            .unwrap_or_default();
        pane =
            pane.child(
                div()
                    .px_4()
                    .py_3()
                    .flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(div().text_size(px(15.)).child(entry.title.clone()))
                            .child(div().text_color(backend_color(entry.backend, cx)).child(
                                format!("● {} · {}", entry.backend.label(), place.join(" · ")),
                            ))
                            .children(self.facts.open(&selection.chat).map(|session| {
                                div().child(match session.marker.as_str() {
                                    "●" => "waiting for you",
                                    "▶" => "working",
                                    _ => "idle",
                                })
                            }))
                            .child(div().text_color(rgb(p.muted)).child(format!(
                                "{} · {} ago{count}",
                                chats::format_size(entry.size),
                                chats::format_age(entry.mtime)
                            )))
                            .child(format!(
                                "{}{}",
                                entry.cwd.display(),
                                if entry.dead_cwd {
                                    " — directory no longer exists"
                                } else {
                                    ""
                                }
                            ))
                            .child(controls)
                            .child(div().text_color(rgb(p.muted)).child(note))
                            .when(selection.chat.remote_id.is_none(), |header| {
                                header.child(self.workspace_actions(entry, cx))
                            }),
                    )
                    .child(close),
            );
        let mut body = div()
            .id("find-preview-body")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px_4()
            .py_3()
            .flex()
            .flex_col()
            .gap_3();
        body = body.child(self.summary(entry, &selection.chat, preview, cx));
        body = body.child(
            header(
                "find-preview-conversation".into(),
                vec![
                    if self.raw_expanded { "▾" } else { "▸" }.into(),
                    "CONVERSATION".into(),
                    preview
                        .map(|p| format!("last {}", p.messages.len()))
                        .unwrap_or_default(),
                ],
                cx,
            )
            .debug_selector(|| "find-preview-conversation".into())
            .on_click(cx.listener(|this, _, _, cx| {
                this.raw_expanded = !this.raw_expanded;
                cx.notify();
            })),
        );
        if let Some(error) = state.preview_error(&self.owner) {
            body = body.child(div().text_color(rgb(p.red)).child(error.to_string()));
        }
        if self.raw_expanded {
            match preview {
                None if state.preview_error(&self.owner).is_none() => {
                    body = body.child("loading preview…")
                }
                None => {}
                Some(preview) => {
                    if let Some(count) = preview
                        .message_count
                        .filter(|n| *n > preview.messages.len() as u64)
                    {
                        body = body.child(format!(
                            "— {} earlier messages —",
                            count - preview.messages.len() as u64
                        ));
                    }
                    if preview.messages.is_empty() {
                        body = body.child("no renderable messages in the transcript tail");
                    }
                    for message in &preview.messages {
                        body = body.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_size(px(9.))
                                        .text_color(if message.is_user {
                                            rgb(p.green).into()
                                        } else {
                                            backend_color(entry.backend, cx)
                                        })
                                        .child(if message.is_user {
                                            "YOU".into()
                                        } else {
                                            entry.backend.label().to_uppercase()
                                        }),
                                )
                                .child(message.text.clone()),
                        );
                    }
                    body =
                        body.child(div().text_color(rgb(p.muted)).child(
                            "end of transcript · read-only preview (resume lands in slice 2)",
                        ));
                }
            }
        }
        pane.child(body)
    }
}

/// Retained per tab, including subscriptions while another tab is selected.
pub(crate) struct FindViews {
    pub(crate) sidebar: Entity<FindSidebar>,
    preview: Entity<FindPreview>,
    _subscriptions: [Subscription; 2],
}

impl crate::Shell {
    pub(crate) fn find_owner_for(
        &self,
        workspace: &crate::WorkspaceDock,
        session: Option<crate::data::SessionId>,
        cx: &gpui::App,
    ) -> String {
        if let Some(session) = session
            && let Some(pane) = workspace.panes.get(&crate::session_pane_id(session))
        {
            if let Some(target) = &pane.read(cx).session {
                return target.session_uid.clone();
            }
            if let Some(uid) = pane
                .read(cx)
                .imported_tab
                .as_ref()
                .and_then(|t| t.session_uid.as_ref())
            {
                return uid.clone();
            }

            if let Some(saved) = self.owner.read(cx).iced_workspace(workspace.workspace.id)
                && let Some(index) = self
                    .owner
                    .read(cx)
                    .iced_sessions(workspace.workspace.id)
                    .iter()
                    .position(|s| s.id == session)
                && let Some(uid) = saved
                    .tabs
                    .get(index)
                    .and_then(|tab| tab.session_uid.as_ref())
            {
                return uid.clone();
            }
            // Legacy imported tabs have no UID or runtime target. Their retained
            // entity identity is stable for this tab's lifetime, never its index.
            return format!("gpui-find-tab-{}", pane.entity_id());
        }
        format!("gpui-find-workspace-{}", workspace.runtime_uid)
    }

    pub(crate) fn find_owner(&self, cx: &gpui::App) -> String {
        let workspace = self.active(cx);
        self.find_owner_for(workspace, workspace.active_session, cx)
    }

    pub(crate) fn find_conversation(
        &self,
        workspace: &crate::WorkspaceDock,
        session: &crate::data::Session,
        cx: &gpui::App,
    ) -> Option<ChatRef> {
        let remote_id = self
            .owner
            .read(cx)
            .iced_workspace(workspace.workspace.id)
            .and_then(crate::workspace_config::workspace_remote_id);
        if self.live_chat_enabled(cx)
            && let Some(pane) = workspace.panes.get(&crate::session_pane_id(session.id))
            && let crate::pane::PaneContent::PreviewChat(view) = &pane.read(cx).content
        {
            return view
                .read(cx)
                .chat_session_id()
                .map(|id| ChatRef::new(remote_id.as_deref(), &id));
        }
        if let Some(saved) = self.owner.read(cx).iced_workspace(workspace.workspace.id)
            && let Some(index) = self
                .owner
                .read(cx)
                .iced_sessions(workspace.workspace.id)
                .iter()
                .position(|s| s.id == session.id)
            && let Some(id) = saved
                .tabs
                .get(index)
                .and_then(|t| t.chat_session_id.as_deref())
        {
            return Some(ChatRef::new(remote_id.as_deref(), id));
        }
        let pane = workspace
            .panes
            .get(&crate::session_pane_id(session.id))?
            .read(cx);
        if let Some(id) = &pane.chat_session_id {
            return Some(ChatRef::new(remote_id.as_deref(), id));
        }
        let crate::pane::PaneContent::PreviewChat(view) = &pane.content else {
            return None;
        };
        // Only the legacy local history fallback needs a desktop cwd.
        // Remote identity comes from the workspace, never a local path lookup.
        if remote_id.is_some() {
            return None;
        }
        let cwd = self.data.terminal_cwd(workspace.workspace.id, cx)?;
        self.owner
            .read(cx)
            .chat_history(Some(&cwd))
            .iter()
            .find_map(|saved| {
                let id = saved.session_id.as_deref().unwrap_or(&saved.uid);
                view.read(cx)
                    .matches_chat(id)
                    .then(|| ChatRef::new(remote_id.as_deref(), id))
            })
    }

    fn find_remote_chat_mirror(
        &self,
        id: &ChatRef,
        workspace: crate::WorkspaceId,
        cx: &gpui::App,
    ) -> Option<String> {
        let remote = id.remote_id.as_deref()?;
        if self.mirror_root(workspace, cx).as_deref() != Some(remote) {
            return None;
        }
        let catalog = self.remote.mirrors.catalogs.get(remote)?.as_ref().ok()?;
        let uid = self
            .overview_reads
            .entries
            .get(id)
            .and_then(|row| row.workspace_uid.as_deref())
            .or_else(|| {
                self.find_searches
                    .route(id)
                    .and_then(|row| row.workspace_uid.as_deref())
            })?;
        let host = catalog
            .iter()
            .find(|host| host.workspace_uid.as_deref() == Some(uid))?;
        let machine = self.configured_remotes().iter().find(|r| r.id == remote)?;
        Some(format!("{} · {}", host.name, machine.name))
    }

    fn find_facts(&self, cx: &gpui::App) -> FindFacts {
        #[cfg(test)]
        FIND_FACTS.set(FIND_FACTS.get() + 1);
        let mut sessions = vec![];
        let mut snapshot = overview::OverviewSnapshot::default();
        let mut digests = vec![];
        let mut remote_chat_moves = vec![];
        let now = std::time::SystemTime::now();
        let tasks = crate::task_panel::host(cx).and_then(|h| h.store().as_ref());
        let mut delegations: Vec<_> = tasks
            .map(|s| s.delegations().iter().collect())
            .unwrap_or_else(|| {
                self.roster_facts
                    .as_ref()
                    .map(|f| f.workers.iter().collect())
                    .unwrap_or_default()
            });
        if tasks.is_none() {
            delegations.reverse();
        }
        let task_title = |d: &gitterm_core::tasks::Delegation| match &d.child {
            gitterm_core::tasks::DelegationChild::TaskSession { task_id, .. } => tasks
                .and_then(|s| s.get(task_id))
                .or_else(|| {
                    self.roster_facts
                        .as_ref()
                        .and_then(|f| f.tasks.iter().find(|t| t.task_id == *task_id))
                })
                .map(|t| match &t.issue {
                    Some(i) => format!("{} {}", i.key, t.title),
                    None => t.title.clone(),
                }),
            _ => None,
        };
        let mut open_uids = HashSet::new();
        for workspace in &self.workspaces {
            for session in &workspace.sessions {
                let Some(id) = self.find_conversation(workspace, session, cx) else {
                    continue;
                };
                let Some(pane) = workspace.panes.get(&crate::session_pane_id(session.id)) else {
                    continue;
                };
                let pane = pane.read(cx);
                if let Some(destination) =
                    self.find_remote_chat_mirror(&id, workspace.workspace.id, cx)
                {
                    remote_chat_moves.push((id.clone(), destination));
                }
                let title = pane.tab_title();
                let uid = self.find_owner_for(workspace, Some(session.id), cx);
                open_uids.insert(uid.clone());
                let indexed = self.overview_reads.entries.get(&id).map(|row| &row.chat);
                let observed = self
                    .overview_reads
                    .rows
                    .get(&id.remote_id)
                    .and_then(|rows| rows.get(&uid));
                let gist = observed.map(overview_gist);
                let machine = self
                    .configured_remotes()
                    .iter()
                    .find(|remote| Some(&remote.id) == id.remote_id.as_ref())
                    .map_or("This Mac", |remote| remote.name.as_str());
                let status = self.data.status(workspace.workspace.id, cx);
                let child_delegations = delegations
                    .iter()
                    .filter(|d| d.parent.session_uid == uid)
                    .map(|d| (*d, task_title(d)))
                    .collect();
                let cwd = self
                    .data
                    .terminal_cwd(workspace.workspace.id, cx)
                    .unwrap_or_default();
                let projected = match &pane.content {
                    crate::pane::PaneContent::PreviewChat(view) => {
                        let view = view.read(cx);
                        let (state, records) = view.find_source();
                        let restored = records
                            .iter()
                            .filter_map(|r| match &r.entry {
                                gitterm_gpui_chat::events::Entry::Harness(h) => {
                                    Some(gitterm_core::chat::state::AgentEvent::Harness(h.clone()))
                                }
                                gitterm_gpui_chat::events::Entry::UserPrompt(t) => {
                                    Some(gitterm_core::chat::state::AgentEvent::user_prompt(t))
                                }
                                gitterm_gpui_chat::events::Entry::SubmittedPrompt(t) => Some(
                                    gitterm_core::chat::state::AgentEvent::user_prompt(&t.text),
                                ),
                                _ => None,
                            })
                            .collect::<Vec<_>>();
                        let conversation = if !restored.is_empty() {
                            &restored
                        } else {
                            &state.conversation
                        };
                        let summary = digest::digest(conversation);
                        digests.push((id.clone(), summary));
                        overview::tab_snapshot(
                            overview::TabInput {
                                tab_id: session.id.token() as usize,
                                chat: Some(id.clone()),
                                index_title: indexed.as_ref().map(|e| e.title.as_str()),
                                display_title: &title,
                                machine,
                                repo: &workspace.workspace.name,
                                branch: Some(&status.branch),
                                cwd: Some(view.cwd()),
                                runs: overview::TabRuns::Chat(overview::SessionInput {
                                    harness: overview::Harness::Claude,
                                    conversation,
                                    pending_requests: state.pending_requests.len(),
                                    streaming: view.is_working(cx),
                                    stopped: matches!(
                                        state.state,
                                        gitterm_core::chat::types::AgentSessionState::Stopped
                                    ),
                                    configured_model: self
                                        .owner
                                        .read(cx)
                                        .iced_workspace(workspace.workspace.id)
                                        .and_then(|w| {
                                            w.tabs.iter().find(|t| {
                                                t.chat_session_id.as_deref() == Some(&id.id)
                                            })
                                        })
                                        .and_then(|t| t.agent_config.as_ref())
                                        .and_then(|c| c.chat_model()),
                                    live_times: &state.live_times,
                                }),
                                delegations: child_delegations,
                                gist: gist.clone(),
                                last_activity: state
                                    .live_times
                                    .last_activity
                                    .or(indexed.as_ref().map(|e| e.mtime)),
                            },
                            now,
                        )
                    }
                    _ => {
                        let needs_you = observed.is_some_and(|row| row.state == "awaiting_input")
                            || title.starts_with('✳');
                        let running = observed.map_or_else(
                            || {
                                title.trim_start().chars().next().is_some_and(|ch| {
                                    matches!(
                                        ch,
                                        '◐' | '◑' | '◒' | '◓' | '✢' | '✶' | '✻' | '✽' | '·'
                                    ) || ('\u{2800}'..='\u{28ff}').contains(&ch)
                                })
                            },
                            |row| row.state == "turn_running",
                        );
                        overview::tab_snapshot(
                            overview::TabInput {
                                tab_id: session.id.token() as usize,
                                chat: Some(id.clone()),
                                index_title: indexed.as_ref().map(|e| e.title.as_str()),
                                display_title: &title,
                                machine,
                                repo: &workspace.workspace.name,
                                branch: Some(&status.branch),
                                cwd: Some(&cwd),
                                runs: overview::TabRuns::Terminal(overview::TerminalInput {
                                    harness: overview::terminal_harness(
                                        indexed.as_ref().map(|e| e.backend),
                                        pane.startup_command.as_deref(),
                                        Some(&title),
                                    ),
                                    needs_you: needs_you.then_some("Input or approval needed"),
                                    pending_ask: observed
                                        .and_then(overview_pending)
                                        .as_ref()
                                        .map(|ask| digest::ask_line(ask, Some(&cwd))),
                                    running,
                                }),
                                delegations: child_delegations,
                                gist,
                                last_activity: indexed.as_ref().map(|e| e.mtime),
                            },
                            now,
                        )
                    }
                };
                let needs_you = matches!(projected.state, overview::ChatState::NeedsYou { .. });
                let working = projected.state == overview::ChatState::Working;
                snapshot.chats.push(projected);
                sessions.push((
                    if needs_you {
                        0
                    } else if working {
                        1
                    } else {
                        2
                    },
                    OpenSession {
                        id,
                        title,
                        workspace: workspace.workspace.name.clone(),
                        marker: if needs_you {
                            "●"
                        } else if working {
                            "▶"
                        } else {
                            "✦"
                        }
                        .into(),
                        detail: self.data.status(workspace.workspace.id, cx).branch,
                        selected: Some(workspace.workspace.id) == self.active_workspace(cx)
                            && workspace.active_session == Some(session.id),
                    },
                ));
            }
        }
        for delegation in delegations
            .iter()
            .filter(|d| !open_uids.contains(&d.parent.session_uid))
        {
            let parent = delegation
                .parent
                .chat_session_id
                .as_ref()
                .and_then(|id| {
                    self.overview_reads
                        .entries
                        .get(&ChatRef::local(id))
                        .map(|row| &row.chat)
                })
                .map(|e| (ChatRef::local(&e.id), e.title.as_str()));
            if let Some(detached) = overview::detached_activity(
                delegation,
                task_title(delegation).as_deref(),
                parent,
                "This Mac",
                now,
            ) {
                snapshot.detached.push(detached);
            }
        }
        let mut running_remote = Vec::new();
        for (machine, rows) in &self.overview_reads.discovered {
            let Some(remote) = machine.as_deref() else {
                continue;
            };
            let Some(host) = self
                .configured_remotes()
                .iter()
                .find(|host| host.id == remote)
            else {
                continue;
            };
            for event in rows.values() {
                let Some(chat) = &event.running_chat else {
                    continue;
                };
                let id = (!chat.id.is_empty()).then(|| ChatRef::new(Some(remote), &chat.id));
                if let Some(id) = &id {
                    running_remote.push(id.clone());
                    if snapshot
                        .chats
                        .iter()
                        .any(|row| row.chat.as_ref() == Some(id))
                    {
                        continue;
                    }
                }
                let status = match event.state.as_str() {
                    "turn_running" => overview::RemoteChatState::TurnRunning,
                    "awaiting_input" => overview::RemoteChatState::AwaitingInput,
                    _ => overview::RemoteChatState::Idle,
                };
                let mut row = overview::remote_chat_snapshot(
                    id,
                    (!chat.title.is_empty()).then_some(chat.title.as_str()),
                    &chat.cwd,
                    &host.name,
                    (!chat.branch.is_empty()).then_some(chat.branch.as_str()),
                    status,
                );
                if status == overview::RemoteChatState::AwaitingInput
                    && let Some(ask) = overview_pending(event)
                {
                    row.state = overview::ChatState::NeedsYou {
                        what: digest::ask_line(&ask, Some(std::path::Path::new(&chat.cwd))),
                    };
                }
                row.gist = Some(overview_gist(event));
                row.last_activity = std::time::UNIX_EPOCH.checked_add(Duration::from_secs(
                    chat.mtime_unix_secs.try_into().unwrap_or_default(),
                ));
                snapshot.chats.push(row);
            }
        }
        // Stable sort preserves workspace/tab order among equal attention classes.
        sessions.sort_by_key(|(class, _)| *class);
        FindFacts {
            overview: snapshot,
            overview_error: self
                .overview_reads
                .errors
                .iter()
                .min_by_key(|((machine, _), error)| (*error, machine))
                .map(|((machine, _), error)| {
                    let name = match machine {
                        None => "This Mac",
                        Some(id) => self
                            .configured_remotes()
                            .iter()
                            .find(|host| host.id == *id)
                            .map_or(id.as_str(), |host| host.name.as_str()),
                    };
                    format!("{name} · {error}")
                }),
            digests,
            machines: std::iter::once(MachineFacts {
                id: None,
                name: "This Mac".into(),
                status: String::new(),
                reachable: true,
                claude_chat: false,
            })
            .chain(self.configured_remotes().iter().map(|remote| {
                let id = Some(remote.id.clone());
                let state = self.find_state.borrow();
                let index = state
                    .index(&id)
                    .filter(|i| i.loaded_at.is_some() || state.loading_index(&id));
                let status = gitterm_core::find::state::RemoteIndexStatus::of(index.map(|i| {
                    (
                        state.loading_index(&id),
                        i.error.is_some(),
                        !i.entries.is_empty(),
                    )
                }));
                MachineFacts {
                    reachable: status == gitterm_core::find::state::RemoteIndexStatus::Connected,
                    id,
                    name: remote.name.clone(),
                    status: status.label().into(),
                    claude_chat: self.remote_runs_claude_chat(&remote.id),
                }
            }))
            .collect(),
            open_sessions: sessions.into_iter().map(|(_, session)| session).collect(),
            running_remote,
            omitted_overview_sessions: self
                .overview_reads
                .discovered
                .values()
                .filter_map(|rows| rows.get(""))
                .map(|event| event.omitted_sessions)
                .fold(0, u32::saturating_add),
            remote_chat_moves,
            workspaces: self
                .owner
                .read(cx)
                .iced_catalog()
                .map(|catalog| {
                    catalog
                        .all()
                        .filter(|(_, w)| {
                            !w.is_legacy_remote()
                                && crate::workspace_config::workspace_remote_id(w).is_none()
                        })
                        .map(|(id, w)| WorkspaceFacts {
                            id: id.token(),
                            name: w.name.clone(),
                            chats: w.chats.clone(),
                            open: w.active,
                        })
                        .collect()
                })
                .unwrap_or_else(|| {
                    self.workspaces
                        .iter()
                        .map(|w| WorkspaceFacts {
                            id: w.workspace.id.token(),
                            name: w.workspace.name.clone(),
                            chats: vec![],
                            open: true,
                        })
                        .collect()
                }),
            relevance_available: false,
            relevance_down: false,
            indexing_older: self.chat_backfill_running,
            indexing_note: self.chat_backfill_note.clone(),
            local_files_openable: self.active_agent_tab(cx),
        }
    }

    fn find_facts_key(&self, cx: &gpui::App) -> FactsKey {
        let panes = self
            .workspaces
            .iter()
            .flat_map(|w| {
                w.sessions.iter().filter_map(|session| {
                    let pane = w.panes.get(&crate::session_pane_id(session.id))?.read(cx);
                    let chat = match &pane.content {
                        crate::pane::PaneContent::PreviewChat(chat) => {
                            let entity = chat.entity_id();
                            let chat = chat.read(cx);
                            let (state, records) = chat.find_source();
                            Some(ChatFactsKey {
                                entity,
                                session_id: state.session_id.clone(),
                                source_revision: chat.find_revision,
                                reducer_revision: state.revision,
                                events: state.conversation.len(),
                                records: records.len(),
                                pending_requests: state.pending_requests.len(),
                                state: format!("{:?}", state.state),
                                cwd: chat.cwd().to_owned(),
                            })
                        }
                        _ => None,
                    };
                    Some(PaneFactsKey {
                        session: session.id.token(),
                        title: pane.tab_title(),
                        chat,
                    })
                })
            })
            .collect();
        FactsKey {
            owner: self.find_owner(cx),
            find_open: self.active(cx).store.regions.sidebar_mode == crate::SidebarMode::Find
                && !self.active(cx).store.regions.sidebar_collapsed,
            saved: self.saved_facts_generation,
            indexing_older: self.chat_backfill_running,
            indexing_note: self.chat_backfill_note.clone(),
            tasks: crate::task_panel::host(cx)
                .and_then(|h| h.store().as_ref())
                .map(|s| s.revision()),
            workspaces: self
                .workspaces
                .iter()
                .map(|w| {
                    (
                        w.workspace.id.token(),
                        w.workspace.name.clone(),
                        self.data.status(w.workspace.id, cx).branch,
                        self.data.terminal_cwd(w.workspace.id, cx),
                    )
                })
                .collect(),
            panes,
        }
    }

    pub(crate) fn refresh_find_access(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(live) = cx.try_global::<crate::stage4_live::Stage4Live>() else {
            return;
        };
        let Some(probe) = live.find_access_probe() else {
            return;
        };
        let mut connected = live.session_online();
        let online = *connected.borrow_and_update();
        if self.find_searches.access_watch.is_none() {
            self.find_searches.access_watch = Some(cx.spawn_in(window, async move |shell, cx| {
                while connected.changed().await.is_ok() {
                    if shell
                        .update_in(cx, |shell, window, cx| {
                            shell.refresh_find_access(window, cx);
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }));
        }
        self.find_searches.access_query = None;
        if crate::local_agent::ready_binding(cx).is_none() || online == Some(false) {
            search::set_exact_access(cx, Err(search::UNAVAILABLE.into()));
            return;
        }
        let Some(executor) = self.owner.read(cx).repo_executor() else {
            return;
        };
        let mut job = agent::Job(executor.spawn(probe));
        self.find_searches.access_query = Some(cx.spawn_in(window, async move |shell, cx| {
            if let Ok(access) = (&mut job.0).await {
                _ = shell.update_in(cx, |shell, _, cx| {
                    shell.find_searches.access_query = None;
                    if crate::local_agent::ready_binding(cx).is_some() {
                        search::set_exact_access(cx, access);
                    }
                });
            }
        }));
    }

    pub(crate) fn refresh_remote_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_visible_find_connections(window, cx);
        if self
            .folder_picker()
            .is_some_and(|picker| picker.read(cx).machine().is_some())
            && self.remote.picker_find.is_none()
        {
            self.watch_picker_recents(window, cx);
        }
    }

    pub(crate) fn refresh_find_connections(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_visible_find_connections(window, cx);
        if self.remote.picker_find.is_none() && self.folder_picker().is_some() {
            self.watch_picker_recents(window, cx);
        }
        if let Some(id) = self.active_workspace(cx)
            && let Some(work) = self.work_sidebars.get(&id)
        {
            work.update(cx, |work, cx| work.sync_work_find(cx));
        }
        self.refresh_new_work_recents(cx);
        if self.usage_open && self.usage_input.error.is_some() {
            self.request_usage_scan(cx);
        }
    }

    fn sync_visible_find_connections(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.find_visible(cx) {
            return;
        }
        self.sync_find_searches(window, cx);
        self.sync_find_overview(window, cx);
        let facts = self.find_facts(cx);
        if self
            .find_views
            .get(&self.find_owner(cx))
            .is_some_and(|views| views.sidebar.read(cx).facts != facts)
        {
            self.refresh_find_facts(facts, window, cx);
        }
    }

    pub(crate) fn ensure_find_views(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) {
        if self.remote.picker_find.is_none()
            && self
                .folder_picker()
                .is_some_and(|picker| self.find_backend(cx, picker.read(cx).machine()).is_ok())
        {
            self.watch_picker_recents(window, cx);
        }
        if self.active_workspace(cx).is_some() {
            let mut filter = self.find_state.borrow().filter().clone();
            let machine = self.active_machine(cx);
            let workspace = self.active(cx).workspace.id;
            let saved = self.owner.read(cx).iced_workspace(workspace);
            let root = saved
                .as_ref()
                .map(|saved| match &saved.location {
                    Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent {
                        root,
                        ..
                    }) => PathBuf::from(root),
                    _ => PathBuf::from(&saved.dir),
                })
                .or_else(|| self.data.terminal_cwd(workspace, cx));
            let workspace_chat_ids = saved.map(|saved| saved.chats.clone()).unwrap_or_default();
            if filter.machine != machine
                || filter.workspace_root != root
                || filter.workspace_chat_ids != workspace_chat_ids
            {
                filter.machine = machine;
                filter.workspace_root = root;
                filter.workspace_chat_ids = workspace_chat_ids;
                self.find_state
                    .borrow_mut()
                    .reduce(Intent::SetFilter(filter));
            }
        }
        if !self.find_visible(cx) {
            self.sync_find_searches(window, cx);
            self.sync_find_overview(window, cx);
            self.find_key.replace(None);
            for views in self.find_views.values() {
                views
                    .sidebar
                    .update(cx, |sidebar, cx| sidebar.set_active(false, cx));
            }
            return;
        }
        self.sync_find_searches(window, cx);
        let key = self.find_facts_key(cx);
        if self.find_key.borrow().as_ref() == Some(&key)
            && self
                .find_expiry
                .get()
                .is_none_or(|at| std::time::SystemTime::now() <= at)
        {
            return;
        }
        self.find_key.replace(Some(key));
        self.sync_find_overview(window, cx);
        let mut alive = HashSet::new();
        for workspace in &self.workspaces {
            if workspace.sessions.is_empty() {
                alive.insert(self.find_owner_for(workspace, None, cx));
            }
            for session in &workspace.sessions {
                alive.insert(self.find_owner_for(workspace, Some(session.id), cx));
            }
        }
        self.find_views.retain(|owner, _| {
            if alive.contains(owner) {
                true
            } else {
                self.find_state
                    .borrow_mut()
                    .reduce(Intent::ClosePreview(owner.clone()));
                false
            }
        });
        let owner = self.find_owner(cx);
        let facts = self.find_facts(cx);
        self.note_find_expiry(&facts);
        if !self.find_views.contains_key(&owner) {
            let executor = self.owner.read(cx).repo_executor();
            let sidebar = cx.new(|cx| {
                let mut sidebar = FindSidebar::new(
                    self.find_state.clone(),
                    owner.clone(),
                    facts.clone(),
                    window,
                    cx,
                );
                sidebar.executor = executor;
                sidebar.refresh_ranking_status(cx);
                sidebar
            });
            let preview =
                cx.new(|_| FindPreview::new(self.find_state.clone(), owner.clone(), facts.clone()));
            let sidebar_owner = owner.clone();
            let preview_owner = owner.clone();
            let subscriptions = [
                cx.subscribe_in(
                    &sidebar,
                    window,
                    move |shell, _, outcome: &FindOutcome, window, cx| {
                        shell.find_outcome(&sidebar_owner, outcome, window, cx)
                    },
                ),
                cx.subscribe_in(
                    &preview,
                    window,
                    move |shell, _, outcome: &FindOutcome, window, cx| {
                        shell.find_outcome(&preview_owner, outcome, window, cx)
                    },
                ),
            ];
            self.find_views.insert(
                owner.clone(),
                FindViews {
                    sidebar,
                    preview,
                    _subscriptions: subscriptions,
                },
            );
        }
        if self
            .find_views
            .get(&owner)
            .is_some_and(|views| views.sidebar.read(cx).facts != facts)
        {
            self.refresh_find_facts(facts, window, cx);
        }
        let regions = &self.active(cx).store.regions;
        let find_open =
            regions.sidebar_mode == crate::SidebarMode::Find && !regions.sidebar_collapsed;
        for (id, views) in &self.find_views {
            views.sidebar.update(cx, |sidebar, cx| {
                let active = find_open && *id == owner;
                sidebar.set_active(active, cx);
                sidebar.request_rank(cx);
            });
        }
    }

    pub(crate) fn refresh_find(&self, window: &mut Window, cx: &mut gpui::Context<Self>) {
        // No workspace (the empty content's Open Folder) has no Find views.
        if self.active_workspace(cx).is_none() {
            return;
        }
        self.find_key.replace(None);
        let regions = &self.active(cx).store.regions;
        if regions.sidebar_mode != crate::SidebarMode::Find || regions.sidebar_collapsed {
            return;
        }
        let facts = self.find_facts(cx);
        self.refresh_find_facts(facts, window, cx);
    }

    fn note_find_expiry(&self, facts: &FindFacts) {
        let now = std::time::SystemTime::now();
        self.find_expiry.set(
            facts
                .overview
                .chats
                .iter()
                .flat_map(|chat| &chat.children)
                .chain(facts.overview.detached.iter().map(|row| &row.child))
                .filter_map(|child| child.finished_at?.checked_add(overview::RECENT_WINDOW))
                .filter(|at| *at >= now)
                .min(),
        );
    }

    fn refresh_find_facts(
        &self,
        facts: FindFacts,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) {
        self.note_find_expiry(&facts);
        let owner = self.find_owner(cx);
        if let Some(views) = self.find_views.get(&owner) {
            views.sidebar.update(cx, |sidebar, cx| {
                if sidebar.facts != facts {
                    sidebar.refresh(facts.clone(), window, cx);
                }
            });
            views
                .preview
                .update(cx, |preview, cx| preview.refresh(facts, cx));
        }
    }

    pub(crate) fn reduce_find(
        &mut self,
        intent: Intent,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) {
        use gitterm_core::find::state::Effect;
        if let Intent::SetFilter(filter) = intent {
            if self.find_state.borrow().filter() != &filter {
                self.find_state
                    .borrow_mut()
                    .reduce(Intent::SetFilter(filter));
                if self.active_workspace(cx).is_some()
                    && let Some(views) = self.find_views.get(&self.find_owner(cx))
                {
                    views
                        .sidebar
                        .update(cx, |sidebar, cx| sidebar.filter_changed(window, cx));
                }
                self.sync_find_searches(window, cx);
            }
            return;
        }
        let selection = matches!(&intent, Intent::Select { .. } | Intent::ClosePreview(_));
        let loading_index = matches!(&intent, Intent::LoadIndex { .. });
        let effects = self.find_state.borrow_mut().reduce(intent);
        // A freshness no-op must not schedule another render/load loop.
        if effects.is_empty() && loading_index {
            return;
        }
        for effect in effects {
            match effect {
                Effect::LoadIndex(_) => self.sync_find_searches(window, cx),
                Effect::LoadPreview(stamp) => {
                    let route = self.find_backend(cx, &stamp.chat.remote_id);
                    let executor = self.owner.read(cx).repo_executor();
                    let source = stamp.clone();
                    let result = match (route, executor) {
                        (Ok(backend), Some(executor)) => agent::Job(
                            executor
                                .spawn(async move { load_agent_preview(backend, source).await }),
                        ),
                        (route, _) => {
                            self.find_state
                                .borrow_mut()
                                .reduce(Intent::PreviewFinished {
                                    stamp,
                                    result: Err(route
                                        .err()
                                        .unwrap_or_else(|| "Find agent unavailable".into())),
                                });
                            continue;
                        }
                    };
                    cx.spawn_in(window, async move |shell, cx| {
                        let mut job = result;
                        let result = (&mut job.0)
                            .await
                            .unwrap_or_else(|_| Err("Preview request ended".into()));
                        _ = shell.update_in(cx, |shell, window, cx| {
                            shell.reduce_find(Intent::PreviewFinished { stamp, result }, window, cx)
                        });
                    })
                    .detach();
                }
                Effect::FilterChanged => self.sync_find_searches(window, cx),
                Effect::IndexChanged(_) => {}
            }
        }
        if selection {
            self.sync_find_overview(window, cx);
        }
        self.refresh_find(window, cx);
        cx.notify();
    }

    /// Sidebar mode Find, as the Chats overview opens it.
    pub(crate) fn open_find_sidebar(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) {
        if self.active_workspace(cx).is_none() {
            return;
        }
        if self.usage_open {
            self.toggle_usage(window, cx);
        }
        if self.plans_open {
            self.toggle_plans(window, cx);
        }
        self.update_regions(
            |r| {
                r.sidebar_mode = crate::SidebarMode::Find;
                r.sidebar_collapsed = false;
            },
            cx,
        );
        self.ensure_find_views(window, cx);
    }

    pub(crate) fn find_outcome(
        &mut self,
        owner: &str,
        outcome: &FindOutcome,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) {
        if matches!(outcome, FindOutcome::Resume { .. }) && !self.live_chat_enabled(cx) {
            self.owner.update(cx, |owner, cx| {
                owner.error = Some("Conversation resume not available in preview".into());
                cx.notify();
            });
            return;
        }
        if let FindOutcome::MoreResults(machine) = outcome {
            self.find_next_page(machine.clone(), window, cx);
            return;
        }
        let write_source = match outcome {
            FindOutcome::Resume { id, .. }
            | FindOutcome::MakeWorkspace { id }
            | FindOutcome::AddToWorkspace { id, .. }
            | FindOutcome::GoToChatOwner { id } => Some(&id.remote_id),
            FindOutcome::IndexOlderChats => Some(&None),
            _ => None,
        };
        if write_source.is_some_and(|machine| {
            self.find_state
                .borrow()
                .index(machine)
                .is_some_and(|index| index.error.is_some())
        }) {
            self.owner.update(cx, |owner, cx| {
                owner.error = Some("Reconnect to the chat’s agent to make changes".into());
                cx.notify();
            });
            return;
        }
        if let FindOutcome::Unavailable(label) = outcome {
            self.owner.update(cx, |owner, cx| {
                owner.error = Some(format!("{label} · not available in preview"));
                cx.notify();
            });
            return;
        }
        if let FindOutcome::OverviewGo(target) = outcome {
            match target.as_ref() {
                overview::NavTarget::Tab(tab_id) | overview::NavTarget::Roster { tab_id, .. } => {
                    if let Some((workspace, session)) = self.workspaces.iter().find_map(|w| {
                        w.resolve_session_token(*tab_id as u64)
                            .map(|id| (w.workspace.id, id))
                    }) {
                        self.select_workspace_id(workspace, window, cx);
                        self.select_session_id(session, window, cx);
                    }
                }
                overview::NavTarget::Task(id) => self.activate_task(id, window, cx),
                overview::NavTarget::OpenChat(id) => {
                    self.find_outcome(owner, &FindOutcome::Open { id: id.clone() }, window, cx)
                }
                overview::NavTarget::Nowhere => {}
            }
            return;
        }
        if let FindOutcome::MakeWorkspace { id } = outcome {
            if id.remote_id.is_none() {
                self.make_chat_workspace(&id.id, window, cx);
            }
            return;
        }
        if let FindOutcome::AddToWorkspace { id, workspace } = outcome {
            let selected = self.find_entry_for_action(owner, id);
            if let Some(entry) = selected.filter(|_| id.remote_id.is_none())
                && let Some(target) = self
                    .owner
                    .read(cx)
                    .resolve_workspace_token(*workspace)
                    .and_then(|id| self.owner.read(cx).saved_workspace_for_edit(id).ok())
                    .cloned()
            {
                self.save_chat_workspace(
                    crate::work_sidebar::ChatWorkspaceSave::Add {
                        root: entry.root_id.unwrap_or(entry.id.clone()),
                        target: gitterm_core::workspace_config::WorkspaceTarget::of(&target),
                    },
                    entry.id,
                    window,
                    cx,
                );
            }
            return;
        }
        if let FindOutcome::IndexOlderChats = outcome {
            self.index_older_chats(window, cx);
            self.refresh_find(window, cx);
            return;
        }
        if let FindOutcome::GoToChatOwner { id } = outcome {
            if self.live_chat_enabled(cx) {
                self.find_state
                    .borrow_mut()
                    .reduce(Intent::ClosePreview(owner.into()));
            }
            self.go_to_chat_owner(id, window, cx);
            if self.live_chat_enabled(cx) {
                let target_owner = self.find_owner(cx);
                self.find_state
                    .borrow_mut()
                    .reduce(Intent::ClosePreview(target_owner));
                self.refresh_find(window, cx);
            }
            return;
        }
        if let FindOutcome::OpenFile(path) = outcome {
            if let Some(views) = self.find_views.get(owner) {
                views
                    .preview
                    .update(cx, |preview, _| preview.file_overlay = true);
            }
            if let Some(workspace) = self.active_workspace(cx) {
                self.open_file_viewer(
                    &crate::FileOpen {
                        workspace,
                        path: path.clone(),
                        changed: None,
                        from_files: true,
                    },
                    window,
                    cx,
                );
            }
            return;
        }
        let intent = outcome.intent(&self.find_state.borrow(), owner);
        if let Some(intent) = intent {
            if matches!(
                outcome,
                FindOutcome::Select { .. } | FindOutcome::ClosePreview
            ) && let Some(views) = self.find_views.get(owner)
            {
                views
                    .preview
                    .update(cx, |preview, _| preview.file_overlay = false);
            }
            self.reduce_find(intent, window, cx);
            cx.notify();
            return;
        }
        let (FindOutcome::Open { id } | FindOutcome::Resume { id, .. }) = outcome else {
            return;
        };
        let target = self.workspaces.iter().find_map(|workspace| {
            workspace.sessions.iter().find_map(|session| {
                (self.find_conversation(workspace, session, cx).as_ref() == Some(id))
                    .then_some((workspace.workspace.id, session.id))
            })
        });
        if let Some((workspace, session)) = target
            && matches!(
                outcome,
                FindOutcome::Resume {
                    mode: ResumeMode::Chat,
                    ..
                }
            )
            && self.find_remote_chat_mirror(id, workspace, cx).is_some()
        {
            let indexed = self.find_entry_for_action(owner, id);
            if let Some(indexed) = indexed {
                self.move_find_remote_chat(
                    id.remote_id.as_deref().unwrap(),
                    indexed,
                    (workspace, session),
                    window,
                    cx,
                );
                return;
            }
        }
        if let Some((workspace, session)) = target.filter(|(workspace, _)| {
            id.remote_id.is_some()
                || !self.live_chat_enabled(cx)
                || (!self.owner.read(cx).workspace_save_pending
                    && self.workspace(*workspace).on_bar())
        }) {
            self.find_state
                .borrow_mut()
                .reduce(Intent::ClosePreview(owner.into()));
            if !self.workspace(workspace).on_bar() {
                self.reopen_workspace(workspace, window, cx);
            }
            self.select_workspace_id(workspace, window, cx);
            self.close_file_viewer(workspace, window, cx);
            self.select_session_id(session, window, cx);
            let target_owner = self.find_owner(cx);
            self.find_state
                .borrow_mut()
                .reduce(Intent::ClosePreview(target_owner));
            self.refresh_find(window, cx);
            cx.notify();
        } else if self.live_chat_enabled(cx) {
            let indexed = self.find_entry_for_action(owner, id).or_else(|| {
                let chat = self
                    .overview_reads
                    .discovered
                    .get(&id.remote_id)?
                    .values()
                    .filter_map(|row| row.running_chat.as_ref())
                    .find(|chat| chat.id == id.id)?;
                gitterm_core::remote::find::decode_chat(chat.clone())
            });
            let mode = match outcome {
                FindOutcome::Resume { mode, .. } => *mode,
                _ if indexed
                    .as_ref()
                    .is_some_and(|e| e.backend != ChatBackend::Claude) =>
                {
                    ResumeMode::Session
                }
                _ => ResumeMode::Chat,
            };
            match self.resume_indexed_chat(id, indexed, mode, None, window, cx) {
                Ok(()) => {
                    self.find_state
                        .borrow_mut()
                        .reduce(Intent::ClosePreview(owner.into()));
                }
                Err(error) => self.owner.update(cx, |owner, cx| {
                    owner.error = Some(format!("Resume chat: {error:#}"));
                    cx.notify();
                }),
            }
        } else {
            self.owner.update(cx, |owner, cx| {
                owner.error = Some("Conversation resume not available in preview".into());
                cx.notify();
            });
        }
    }

    fn find_entry_for_action(&self, owner: &str, id: &ChatRef) -> Option<ChatIndexEntry> {
        let state = self.find_state.borrow();
        state
            .selected(owner)
            .filter(|selection| selection.chat == *id)
            .and_then(|_| state.selected_entry(owner))
            .or_else(|| entry(&state, id))
            .cloned()
    }

    pub(crate) fn find_preview_file_overlay(&self, cx: &gpui::App) -> bool {
        self.find_views
            .get(&self.find_owner(cx))
            .is_some_and(|views| views.preview.read(cx).file_overlay)
    }

    pub(crate) fn find_content(
        &self,
        state: &crate::WorkspaceDock,
        cx: &gpui::Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let owner = self.find_owner_for(state, state.active_session, cx);
        let regions = &state.store.regions;
        if regions.sidebar_mode == crate::SidebarMode::Find
            && !regions.sidebar_collapsed
            && let Some(views) = self.find_views.get(&owner)
            && (if Some(state.workspace.id) == self.active_workspace(cx) {
                self.content.read(cx).selected.is_none()
            } else {
                !views.preview.read(cx).file_overlay
            })
        {
            let selected = self.find_state.borrow().selected(&owner).is_some();
            return div()
                .id("find-centre")
                .debug_selector(move || {
                    if selected {
                        "find-centre".into()
                    } else {
                        "session-content".into()
                    }
                })
                .flex_1()
                .min_w_0()
                .h_full()
                .child(views.preview.clone());
        }
        self.file_viewer_content(state, cx)
    }
}

#[derive(Default)]
pub(crate) struct OverviewReads {
    exact: HashMap<Machine, OverviewExact>,
    entries: HashMap<ChatRef, gitterm_core::remote::find::Row>,
    errors: HashMap<(Machine, Vec<String>), String>,
    rows: HashMap<Machine, HashMap<String, pb::FindOverviewEvent>>,
    discovered: HashMap<Machine, HashMap<String, pb::FindOverviewEvent>>,
    watches: HashMap<(Machine, Vec<String>), gpui::Task<()>>,
}
struct OverviewExact {
    ids: HashSet<String>,
    queued: HashSet<String>,
    failed: HashSet<String>,
    lookup: Option<gpui::Task<()>>,
    _watch: gpui::Task<()>,
    #[cfg(test)]
    revision: Option<pb::FindRevision>,
}

impl OverviewReads {
    pub(crate) fn update_local_entries(
        &mut self,
        rows: Vec<gitterm_core::remote::find::Row>,
    ) -> bool {
        self.update_entries(&None, rows)
    }

    fn update_entries(
        &mut self,
        machine: &Machine,
        rows: Vec<gitterm_core::remote::find::Row>,
    ) -> bool {
        let mut changed = false;
        for row in rows {
            let id = ChatRef::new(machine.as_deref(), &row.chat.id);
            if self.entries.get(&id) != Some(&row) {
                self.entries.insert(id, row);
                changed = true;
            }
        }
        changed
    }

    fn remove_entry(&mut self, machine: &Machine, qualified_id: &str) -> bool {
        let Some((_, id)) = qualified_id.split_once(':') else {
            return false;
        };
        let id = ChatRef::new(machine.as_deref(), id);
        if self
            .entries
            .get(&id)
            .is_some_and(|row| row.id == qualified_id)
        {
            self.entries.remove(&id);
            return true;
        }
        false
    }
}

fn overview_pending(event: &pb::FindOverviewEvent) -> Option<digest::WaitingAsk> {
    serde_json::from_str(event.pending_question_json.as_deref()?).ok()
}

fn overview_gist(event: &pb::FindOverviewEvent) -> overview::ChatGist {
    overview::ChatGist {
        asked: event.asked.clone(),
        reply: event.reply.clone(),
        todos_done: event.todos_done as usize,
        todos_total: event.todos_total as usize,
        files: event.files as usize,
    }
}

impl crate::Shell {
    pub(crate) fn sync_find_overview(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) {
        if !self.find_visible(cx)
            || self
                .find_state
                .borrow()
                .selected(&self.find_owner(cx))
                .is_some()
        {
            self.overview_reads.watches.clear();
            self.overview_reads.exact.clear();
            return;
        }
        let Some(executor) = self.owner.read(cx).repo_executor() else {
            return;
        };
        let mut shown: HashMap<Machine, Vec<String>> = HashMap::new();
        let mut exact: HashMap<Machine, HashSet<String>> = HashMap::new();
        for workspace in &self.workspaces {
            for session in &workspace.sessions {
                if let Some(chat) = self.find_conversation(workspace, session, cx) {
                    let uid = self.find_owner_for(workspace, Some(session.id), cx);
                    let provider = workspace
                        .panes
                        .get(&crate::session_pane_id(session.id))
                        .map(|pane| pane.read(cx))
                        .map(|pane| match &pane.content {
                            crate::pane::PaneContent::PreviewChat(chat) => {
                                match chat.read(cx).config().backend() {
                                    gitterm_core::chat::types::AgentBackend::Pi => "pi",
                                    gitterm_core::chat::types::AgentBackend::Acp(_) => "codex",
                                    _ => "claude",
                                }
                            }
                            _ => match overview::terminal_harness(
                                None,
                                pane.startup_command.as_deref(),
                                None,
                            ) {
                                overview::Harness::CodexCli => "codex",
                                overview::Harness::Pi => "pi",
                                _ => "claude",
                            },
                        })
                        .unwrap_or("claude");
                    exact
                        .entry(chat.remote_id.clone())
                        .or_default()
                        .insert(format!("{provider}:{}", chat.id));
                    if !uid.starts_with("gpui-find-") {
                        shown.entry(chat.remote_id).or_default().push(uid);
                    }
                }
            }
        }
        if let Some(store) = crate::task_panel::host(cx).and_then(|host| host.store().as_ref()) {
            let open: HashSet<_> = shown
                .get(&None)
                .into_iter()
                .flatten()
                .map(String::as_str)
                .collect();
            for worker in store.delegations() {
                if !open.contains(worker.parent.session_uid.as_str())
                    && let Some(id) = &worker.parent.chat_session_id
                {
                    exact
                        .entry(None)
                        .or_default()
                        .insert(format!("claude:{id}"));
                }
            }
        }
        self.sync_overview_entries(exact, &executor, window, cx);
        let mut keys: HashSet<_> = self
            .configured_remotes()
            .iter()
            .map(|host| (Some(host.id.clone()), Vec::new()))
            .collect();
        for (machine, mut uids) in shown {
            uids.sort_unstable();
            uids.dedup();
            keys.extend(
                uids.chunks(64)
                    .map(|chunk| (machine.clone(), chunk.to_vec())),
            );
        }
        self.overview_reads
            .watches
            .retain(|key, _| keys.contains(key));
        self.overview_reads
            .errors
            .retain(|key, _| keys.contains(key));
        for (machine, uids) in keys {
            let key = (machine.clone(), uids.clone());
            let backend = match self.find_backend(cx, &machine) {
                Ok(backend) => backend,
                Err(error) => {
                    self.overview_reads.watches.remove(&key);
                    self.overview_reads
                        .errors
                        .insert(key, search::stale_message(error));
                    continue;
                }
            };
            if self.overview_reads.watches.contains_key(&key) {
                continue;
            }
            let stream_key = key.clone();
            let (watch, mut updates) = agent::stream(executor.handle(), move || {
                agent::overview(backend.clone(), uids.clone(), uids.is_empty())
            });
            let discover = key.1.is_empty();
            let task = cx.spawn_in(window, async move |shell, cx| {
                let _watch = watch;
                let mut batch = Vec::new();
                let mut initial = discover;
                while updates.recv_many(&mut batch, 64).await != 0 {
                    if shell
                        .update_in(cx, |shell, window, cx| {
                            let rows = if discover {
                                &mut shell.overview_reads.discovered
                            } else {
                                &mut shell.overview_reads.rows
                            }
                            .entry(machine.clone())
                            .or_default();
                            let mut changed = false;
                            for update in batch.drain(..) {
                                let row = match update {
                                    Ok(row) => row,
                                    Err(error) => {
                                        initial = discover;
                                        let error = search::stale_message(error);
                                        changed |= shell.overview_reads.errors.get(&stream_key)
                                            != Some(&error);
                                        shell
                                            .overview_reads
                                            .errors
                                            .insert(stream_key.clone(), error);
                                        continue;
                                    }
                                };
                                changed |=
                                    shell.overview_reads.errors.remove(&stream_key).is_some();
                                if initial {
                                    changed |= !rows.is_empty();
                                    rows.clear();
                                    initial = false;
                                }
                                if row.removed {
                                    changed |= rows.remove(&row.session_uid).is_some();
                                } else if rows.get(&row.session_uid) != Some(&row) {
                                    rows.insert(row.session_uid.clone(), row);
                                    changed = true;
                                }
                            }
                            if changed {
                                shell.refresh_find(window, cx);
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            });
            self.overview_reads.watches.insert(key, task);
        }
    }

    fn sync_overview_entries(
        &mut self,
        targets: HashMap<Machine, HashSet<String>>,
        executor: &tokio::runtime::Runtime,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.overview_reads
            .exact
            .retain(|machine, _| targets.contains_key(machine));
        self.overview_reads.entries.retain(|chat, row| {
            targets
                .get(&chat.remote_id)
                .is_some_and(|ids| ids.contains(&row.id))
        });
        for (machine, ids) in targets {
            let Ok(backend) = self.find_backend(cx, &machine) else {
                self.overview_reads.exact.remove(&machine);
                continue;
            };
            if let Some(exact) = self.overview_reads.exact.get_mut(&machine) {
                if exact.ids != ids {
                    exact.queued.retain(|id| ids.contains(id));
                    exact.failed.retain(|id| ids.contains(id));
                    exact.queued.extend(ids.difference(&exact.ids).cloned());
                    exact.ids = ids;
                    self.lookup_overview_entries(&machine, window, cx);
                }
                continue;
            }
            let (watch, mut updates) = agent::stream(executor.handle(), move || {
                agent::watch(backend.clone(), agent::host_scope())
            });
            let host = machine.clone();
            let delivery = cx.spawn_in(window, async move |shell, cx| {
                let _watch = watch;
                while let Some(update) = updates.recv().await {
                    let Ok(event) = update else { continue };
                    if shell
                        .update_in(cx, |shell, window, cx| {
                            shell.overview_exact_updated(&host, event, window, cx);
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            });
            self.overview_reads.exact.insert(
                machine,
                OverviewExact {
                    ids,
                    queued: HashSet::new(),
                    failed: HashSet::new(),
                    lookup: None,
                    _watch: delivery,
                    #[cfg(test)]
                    revision: None,
                },
            );
        }
    }

    fn overview_exact_updated(
        &mut self,
        machine: &Machine,
        event: pb::FindWatchEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(exact) = self.overview_reads.exact.get_mut(machine) else {
            return;
        };
        #[cfg(test)]
        {
            exact.revision = event.revision;
        }
        exact.queued.extend(exact.failed.drain());
        if event.reset {
            exact.queued.extend(exact.ids.iter().cloned());
        } else {
            exact.queued.extend(
                event
                    .changed_ids
                    .into_iter()
                    .filter(|id| exact.ids.contains(id)),
            );
        }
        self.lookup_overview_entries(machine, window, cx);
    }

    fn lookup_overview_entries(
        &mut self,
        machine: &Machine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(exact) = self.overview_reads.exact.get(machine) else {
            return;
        };
        if exact.lookup.is_some() || exact.queued.is_empty() {
            return;
        }
        let Ok(backend) = self.find_backend(cx, machine) else {
            return;
        };
        let Some(executor) = self.owner.read(cx).repo_executor() else {
            return;
        };
        let exact = self
            .overview_reads
            .exact
            .get_mut(machine)
            .expect("overview host is tracked");
        let mut ids: Vec<_> = exact.queued.drain().collect();
        ids.sort_unstable();
        let host = machine.clone();
        let task = cx.spawn_in(window, async move |shell, cx| {
            let requested = ids.clone();
            let mut query = agent::Job(
                executor
                    .spawn(async move { agent::lookup_entries(&backend, None, &requested).await }),
            );
            let result = (&mut query.0).await;
            _ = shell.update_in(cx, |shell, window, cx| {
                let Some(exact) = shell.overview_reads.exact.get_mut(&host) else {
                    return;
                };
                exact.lookup = None;
                match result {
                    Ok(Ok(mut rows)) => {
                        rows.retain(|row| exact.ids.contains(&row.id));
                        let returned: HashSet<_> = rows.iter().map(|row| row.id.as_str()).collect();
                        let mut changed = false;
                        for id in ids {
                            if !returned.contains(id.as_str()) {
                                changed |= shell.overview_reads.remove_entry(&host, &id);
                            }
                        }
                        changed |= shell.overview_reads.update_entries(&host, rows);
                        if changed {
                            shell.refresh_find(window, cx);
                        }
                    }
                    _ => exact
                        .failed
                        .extend(ids.into_iter().filter(|id| exact.ids.contains(id))),
                }
                shell.lookup_overview_entries(&host, window, cx);
            });
        });
        exact.lookup = Some(task);
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static FIND_FACTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Navigation, authoritative task facts and per-chat reducer revisions. Index,
/// remote and transcript read completions explicitly clear this key in refresh_find.
#[derive(PartialEq)]
pub(crate) struct FactsKey {
    owner: String,
    find_open: bool,
    saved: u64,
    indexing_older: bool,
    indexing_note: Option<String>,
    tasks: Option<u64>,
    panes: Vec<PaneFactsKey>,
    workspaces: Vec<(u64, String, String, Option<std::path::PathBuf>)>,
}

#[derive(PartialEq)]
struct PaneFactsKey {
    session: u64,
    title: String,
    chat: Option<ChatFactsKey>,
}

#[derive(PartialEq)]
struct ChatFactsKey {
    entity: gpui::EntityId,
    session_id: Option<String>,
    source_revision: u64,
    reducer_revision: u64,
    events: usize,
    records: usize,
    pending_requests: usize,
    state: String,
    cwd: std::path::PathBuf,
}
