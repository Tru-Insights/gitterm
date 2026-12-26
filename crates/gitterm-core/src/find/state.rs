//! Conversation browser state. Sources are supplied by the host; loading an
//! index never authorizes catch-up/backfill writes to provider or facts roots.
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::chats::{ChatBackend, ChatIndexEntry, ChatPreview, ChatRef, ChatScope};

pub const REMOTE_INDEX_FRESH: Duration = Duration::from_secs(60);
pub const INDEX_FRESH: Duration = Duration::from_secs(30);

/// None identifies the local machine, as in ChatRef.
pub type Machine = Option<String>;
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexStamp {
    pub machine: Machine,
    pub generation: u64,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewStamp {
    /// Tab session UID, retained across tab switching; replaced on tab creation.
    pub owner: String,
    pub source_generation: u64,
    pub chat: ChatRef,
    pub path: PathBuf,
    pub backend: ChatBackend,
    pub generation: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Filter {
    pub query: String,
    pub scope: ChatScope,
    pub backend: Option<ChatBackend>,
    pub machine: Machine,
    pub workspace_root: Option<PathBuf>,
    pub workspace_chat_ids: Vec<String>,
}
impl Filter {
    fn same_scope(&self, other: &Self) -> bool {
        self.scope == other.scope
            && self.machine == other.machine
            && self.backend == other.backend
            && self.workspace_root == other.workspace_root
            && self.workspace_chat_ids == other.workspace_chat_ids
    }
}
#[derive(Debug, Default)]
pub struct Index {
    pub entries: Vec<ChatIndexEntry>,
    pub loaded_at: Option<Instant>,
    pub error: Option<String>,
    loading: Option<IndexStamp>,
    result_filter: Option<Filter>,
}
#[derive(Debug)]
pub enum Intent<P = ChatPreview> {
    SetFilter(Filter),
    /// Refresh every stale source on pane open. Force is the explicit refresh.
    LoadIndex {
        machine: Machine,
        now: Instant,
        force: bool,
    },
    IndexFinished {
        stamp: IndexStamp,
        result: Result<Vec<ChatIndexEntry>, String>,
        now: Instant,
    },
    /// Host resolved this exact (machine, id) to its transcript and backend.
    Select {
        owner: String,
        chat: ChatRef,
        path: PathBuf,
        backend: ChatBackend,
    },
    PreviewFinished {
        stamp: PreviewStamp,
        result: Result<P, String>,
    },
    ClosePreview(String),
    /// Must be sent when a remote configuration is replaced, even with the same id.
    SourceChanged(Machine),
    /// Source disconnected/replaced: old index and preview jobs lose authority.
    RemoveMachine(Machine),
}
#[derive(Debug)]
pub enum Effect {
    LoadIndex(IndexStamp),
    LoadPreview(PreviewStamp),
    /// Host may recompute optional relevance ranking; filtering itself is pure.
    FilterChanged,
    IndexChanged(Machine),
}
#[derive(Debug)]
pub struct State<P = ChatPreview> {
    filter: Filter,
    indexes: HashMap<Machine, Index>,
    match_counts: HashMap<Machine, (Filter, (u64, u64))>,
    selections: HashMap<String, Selection<P>>,
    ranked_local: Option<(Filter, Vec<ChatIndexEntry>)>,
    sources: HashMap<Machine, u64>,
    generation: u64,
}
impl<P> Default for State<P> {
    fn default() -> Self {
        Self {
            filter: Filter::default(),
            indexes: HashMap::new(),
            match_counts: HashMap::new(),
            selections: HashMap::new(),
            ranked_local: None,
            sources: HashMap::new(),
            generation: 0,
        }
    }
}
/// P is one atomic preview result (tail plus digest in Iced). Core does not
/// split that result or allow an old digest to replace a current tail.
#[derive(Debug)]
struct Selection<P> {
    stamp: PreviewStamp,
    entry: Option<ChatIndexEntry>,
    loading: bool,
    preview: Option<P>,
    error: Option<String>,
}
impl<P> State<P> {
    pub fn filter(&self) -> &Filter {
        &self.filter
    }
    pub fn agent_match_counts(&self, machine: &Machine) -> Option<(u64, u64)> {
        let (filter, counts) = self.match_counts.get(machine)?;
        filter.same_scope(&self.filter).then_some(*counts)
    }

    pub fn set_agent_match_counts(&mut self, machine: Machine, counts: Option<(u64, u64)>) -> bool {
        let changed = self.agent_match_counts(&machine) != counts;
        if let Some(counts) = counts {
            self.match_counts
                .insert(machine, (self.filter.clone(), counts));
        } else {
            self.match_counts.remove(&machine);
        }
        changed
    }

    pub fn index(&self, machine: &Machine) -> Option<&Index> {
        self.indexes.get(machine)
    }
    pub fn selected(&self, owner: &str) -> Option<&PreviewStamp> {
        self.selections.get(owner).map(|s| &s.stamp)
    }
    pub fn preview(&self, owner: &str) -> Option<&P> {
        self.selections.get(owner).and_then(|s| s.preview.as_ref())
    }
    pub fn preview_error(&self, owner: &str) -> Option<&str> {
        self.selections.get(owner).and_then(|s| s.error.as_deref())
    }
    pub fn loading_index(&self, machine: &Machine) -> bool {
        self.indexes
            .get(machine)
            .is_some_and(|i| i.loading.is_some())
    }
    pub fn ranked_entries(&self) -> Option<&[ChatIndexEntry]> {
        let (filter, rows) = self.ranked_local.as_ref()?;
        (*filter == self.filter && !rows.is_empty()).then_some(rows)
    }

    pub fn set_ranked_entries(&mut self, filter: Filter, rows: Vec<ChatIndexEntry>) {
        self.ranked_local = Some((filter, rows));
    }

    pub fn row(&self, id: &ChatRef) -> Option<&ChatIndexEntry> {
        self.index(&id.remote_id)
            .and_then(|index| index.entries.iter().find(|row| row.id == id.id))
            .or_else(|| {
                if id.remote_id.is_some() {
                    return None;
                }
                self.ranked_entries()?.iter().find(|row| row.id == id.id)
            })
    }

    pub fn selected_entry(&self, owner: &str) -> Option<&ChatIndexEntry> {
        self.selections.get(owner)?.entry.as_ref()
    }

    pub fn answered(&self, machine: &Machine) -> bool {
        self.index(machine)
            .and_then(|index| index.result_filter.as_ref())
            == Some(&self.filter)
    }

    pub fn filtered_entries(&self) -> Vec<(Machine, &ChatIndexEntry)> {
        self.indexes
            .iter()
            .filter(|(machine, index)| {
                (self.filter.scope == ChatScope::Everywhere || **machine == self.filter.machine)
                    && index
                        .result_filter
                        .as_ref()
                        .is_some_and(|f| f.same_scope(&self.filter))
            })
            .flat_map(|(machine, index)| index.entries.iter().map(|entry| (machine.clone(), entry)))
            .collect()
    }

    /// Apply the pages already filtered by the owning agent. An unavailable
    /// source keeps its previous rows so the view can label them stale.
    pub fn set_agent_results(
        &mut self,
        machine: Machine,
        result: Result<(Filter, Vec<ChatIndexEntry>), String>,
    ) -> bool {
        let index = self.indexes.entry(machine).or_default();
        index.loaded_at = Some(Instant::now());
        match result {
            Ok((filter, entries)) => {
                let changed = index.error.take().is_some()
                    || index.result_filter.as_ref() != Some(&filter)
                    || index.entries != entries;
                index.result_filter = Some(filter);
                index.entries = entries;
                changed
            }
            Err(error) if index.error.as_ref() != Some(&error) => {
                index.error = Some(error);
                true
            }
            Err(_) => false,
        }
    }

    pub fn has_agent_results(&self, machine: &Machine) -> bool {
        self.index(machine)
            .is_some_and(|index| index.result_filter.is_some())
    }

    pub fn append_agent_results(&mut self, machine: &Machine, rows: Vec<ChatIndexEntry>) {
        if let Some(index) = self.indexes.get_mut(machine) {
            index.entries.extend(rows);
        }
    }
    pub fn invalidate_local_index(&mut self) {
        if let Some(index) = self.indexes.get_mut(&None) {
            index.loaded_at = None;
            index.loading = None;
        }
    }

    fn generation(&mut self) -> u64 {
        self.generation = self
            .generation
            .checked_add(1)
            .expect("Find generation exhausted");
        self.generation
    }
    pub fn reduce(&mut self, intent: Intent<P>) -> Vec<Effect> {
        match intent {
            Intent::SetFilter(filter) => {
                self.filter = filter;
                vec![Effect::FilterChanged]
            }
            Intent::LoadIndex {
                machine,
                now,
                force,
            } => {
                if self.indexes.get(&machine).is_some_and(|index| {
                    index.loading.is_some()
                        || (!force
                            && index.loaded_at.is_some_and(|at| {
                                now.saturating_duration_since(at)
                                    < if machine.is_some() {
                                        REMOTE_INDEX_FRESH
                                    } else {
                                        INDEX_FRESH
                                    }
                            }))
                }) {
                    return vec![];
                }
                let stamp = IndexStamp {
                    machine: machine.clone(),
                    generation: self.generation(),
                };
                self.indexes.entry(machine).or_default().loading = Some(stamp.clone());
                vec![Effect::LoadIndex(stamp)]
            }
            Intent::IndexFinished { stamp, result, now } => {
                let Some(index) = self
                    .indexes
                    .get_mut(&stamp.machine)
                    .filter(|i| i.loading.as_ref() == Some(&stamp))
                else {
                    return vec![];
                };
                index.loading = None;
                index.loaded_at = Some(now);
                match result {
                    Ok(entries) => {
                        index.entries = entries;
                        index.result_filter = Some(self.filter.clone());
                        index.error = None;
                    }
                    Err(error) => {
                        index.error = Some(error);
                        return vec![];
                    }
                }
                vec![Effect::IndexChanged(stamp.machine)]
            }
            Intent::Select {
                owner,
                chat,
                path,
                backend,
            } => {
                if self
                    .selected(&owner)
                    .is_some_and(|stamp| stamp.chat == chat)
                {
                    return self.reduce(Intent::ClosePreview(owner));
                }
                let source_generation = *self.sources.entry(chat.remote_id.clone()).or_default();
                let stamp = PreviewStamp {
                    owner: owner.clone(),
                    source_generation,
                    chat,
                    path,
                    backend,
                    generation: self.generation(),
                };
                let entry = self.row(&stamp.chat).cloned();
                self.selections.insert(
                    owner,
                    Selection {
                        stamp: stamp.clone(),
                        entry,
                        loading: true,
                        preview: None,
                        error: None,
                    },
                );
                vec![Effect::LoadPreview(stamp)]
            }
            Intent::PreviewFinished { stamp, result } => {
                let Some(selection) = self
                    .selections
                    .get_mut(&stamp.owner)
                    .filter(|s| s.loading && s.stamp == stamp)
                else {
                    return vec![];
                };
                selection.loading = false;
                match result {
                    Ok(preview) => {
                        selection.preview = Some(preview);
                        selection.error = None;
                    }
                    Err(error) => selection.error = Some(error),
                }
                vec![]
            }
            Intent::ClosePreview(owner) => {
                self.selections.remove(&owner);
                vec![]
            }
            Intent::RemoveMachine(machine) | Intent::SourceChanged(machine) => {
                self.indexes.remove(&machine);
                self.match_counts.remove(&machine);
                if machine.is_none() {
                    self.ranked_local = None;
                }
                let generation = self.generation();
                self.sources.insert(machine.clone(), generation);
                self.selections
                    .retain(|_, s| s.stamp.chat.remote_id != machine);
                vec![]
            }
        }
    }
}

/// A remote machine's chat-index state as the Chats/Find machine header
/// names it. This Mac has no status: its index is always local.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteIndexStatus {
    Syncing,
    Unreachable,
    UnreachableCached,
    Connected,
    NotSynced,
}

impl RemoteIndexStatus {
    /// From the index (loading, failed, has entries), or None before a sync.
    pub fn of(index: Option<(bool, bool, bool)>) -> Self {
        match index {
            Some((true, _, _)) => Self::Syncing,
            Some((false, true, false)) => Self::Unreachable,
            Some((false, true, true)) => Self::UnreachableCached,
            Some((false, false, _)) => Self::Connected,
            None => Self::NotSynced,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Syncing => "⟳ syncing",
            Self::Unreachable => "○ unreachable",
            Self::UnreachableCached => "○ unreachable · cached index",
            Self::Connected => "● connected",
            Self::NotSynced => "○ not yet synced",
        }
    }
}

#[cfg(test)]
mod tests;
