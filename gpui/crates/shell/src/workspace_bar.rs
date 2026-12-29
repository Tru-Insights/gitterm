//! Standalone Iced workspace bar. The caller projects its catalog and handles
//! outcomes; rendering never selects, persists, launches or closes anything.
//!
//! Hookup: replace the plain bottom bar with `render(&input, &browser, Colors::new(dark),
//! emit)`. Project the owner roster in catalog order, using
//! `work::catalog::is_work` for BarChip::work. Resolve outcome IDs against the
//! current owner; selection uses the existing selection reducer, NewWork opens
//! the named-work sheet, and the host tracks the All workspaces popover.
//! Native GPUI tooltips replace Iced's delayed overlay hints; their placement
//! and rasterization are framework-specific. Live repo actions below reuse the
//! host picker, serialized desktop owner and remote connection/attachment paths.
use std::rc::Rc;

use gitterm_core::{park::WakeReason, settings::WorkspaceColor, workspace};
use gpui::{App, Div, SharedString, Stateful, Window, div, prelude::*, px, rgb};
use gpui_component::{
    Sizable as _,
    button::{Button, ButtonVariants},
    popover::Popover,
    tooltip::Tooltip,
};

use crate::data::WorkspaceId;

/// A read-only projection of Iced's saved PR and parked facts. The catalog
/// retains only open workspaces, so closed entries come from its source.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct SavedFacts {
    pub ready: usize,
    pub news_count: usize,
    pub parked: usize,
    pub attention_counts: std::collections::HashMap<WorkspaceId, usize>,
    pub news: std::collections::HashMap<WorkspaceId, News>,
    pub repo_machines: Vec<Machine>,
    pub remote_workspaces: Vec<RemoteWorkspace>,
    /// Iced's Ready list: each home with a next-to-merge PR or open news.
    pub ready_groups: std::sync::Arc<[std::sync::Arc<crate::park_sheet::ReadyGroup>]>,
    /// Iced's Parked list entries read from `workspaces.json`, newest first.
    pub parked_rows: std::sync::Arc<[std::sync::Arc<SavedParked>]>,
}
/// A closed, parked workspace of Iced's file, as the Parked list shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SavedParked {
    pub workspace: WorkspaceId,
    pub key: gitterm_core::park::Key,
    pub color: u32,
    pub chats: usize,
    pub info: Option<gitterm_core::park::Info>,
    pub news: Option<News>,
}
pub(crate) fn repo_machines(
    remotes: &[gitterm_core::remote::config::RemoteAgentConfig],
    colors: Colors,
) -> Vec<Machine> {
    remotes
        .iter()
        .map(|machine| Machine {
            key: format!("agent:{}", machine.id),
            name: machine.name.clone(),
            status: Some(News {
                label: "not connected".into(),
                color: colors.muted,
            }),
            connected: false,
            serves_phones: false,
        })
        .collect()
}

impl SavedFacts {
    pub(super) fn same_bar(&self, other: &Self) -> bool {
        self.ready == other.ready
            && self.news_count == other.news_count
            && self.parked == other.parked
            && self.attention_counts == other.attention_counts
            && self.news == other.news
            && self.repo_machines == other.repo_machines
            && self.remote_workspaces == other.remote_workspaces
    }

    #[cfg(test)]
    pub(crate) fn read_from(
        source: &std::path::Path,
        catalog: &crate::workspace_config::IcedCatalog,
        roots: &std::collections::HashMap<WorkspaceId, Vec<String>>,
        colors: Colors,
        tasks: &crate::data::TaskSource,
    ) -> anyhow::Result<Self> {
        let live = crate::pr_live::LivePrs::from_snapshot(crate::pr_live::Snapshot {
            watch: gitterm_core::prs::WatchFile::load(&gitterm_core::prs::WatchFile::path_in(
                source,
            )),
            plans: gitterm_core::merge_plan::load_plans(&gitterm_core::merge_plan::plans_dir(
                source,
            )),
            ..Default::default()
        });
        Self::read_projected(
            catalog,
            roots,
            colors,
            tasks,
            Some(&live),
            &crate::workspace_config::ChatFactsSource::fixture(source),
            None,
        )
    }

    pub(crate) fn read_projected(
        catalog: &crate::workspace_config::IcedCatalog,
        roots: &std::collections::HashMap<WorkspaceId, Vec<String>>,
        colors: Colors,
        tasks: &crate::data::TaskSource,
        live: Option<&crate::pr_live::LivePrs>,
        facts: &crate::workspace_config::ChatFactsSource,
        connections: Option<&crate::stage4_live::Stage4Live>,
    ) -> anyhow::Result<Self> {
        let tasks = tasks.load().map_err(anyhow::Error::msg)?;
        let home_roots = catalog
            .all()
            .filter_map(|(id, row)| {
                Self::home_roots(id, row, roots.get(&id).map_or(&[][..], Vec::as_slice))
                    .map(|roots| (id, row, roots))
            })
            .collect::<Vec<_>>();
        let facts = facts
            .read_tree(
                home_roots
                    .iter()
                    .flat_map(|(_, _, roots)| roots.iter().cloned()),
            )
            .map_err(anyhow::Error::msg)?;
        let project = |snapshot: &crate::pr_live::Snapshot| {
            home_roots
                .into_iter()
                .map(|(id, row, roots)| {
                    (id, project_home(id, row, roots, colors, &facts, snapshot))
                })
                .collect()
        };
        let homes = if let Some(live) = live {
            live.read(project)
        } else {
            project(&Default::default())
        };
        Ok(Self::assemble(
            catalog,
            colors,
            iced_tab_attention_counts(catalog.open(), &tasks),
            &homes,
            connections,
            None,
        ))
    }

    pub(super) fn home_roots(
        _: WorkspaceId,
        saved: &gitterm_core::workspace_config::WorkspaceConfig,
        extra: &[String],
    ) -> Option<Vec<String>> {
        (crate::work_focus::local(saved) && (saved.active || saved.is_parked())).then(|| {
            let mut roots = saved.chats.clone();
            if saved.active {
                roots.extend(extra.iter().cloned());
            }
            roots.extend(
                saved
                    .tabs
                    .iter()
                    .filter_map(|tab| tab.chat_session_id.clone()),
            );
            roots
        })
    }

    pub(super) fn assemble(
        catalog: &crate::workspace_config::IcedCatalog,
        colors: Colors,
        attention_counts: std::collections::HashMap<WorkspaceId, usize>,
        homes: &std::collections::HashMap<WorkspaceId, SavedHome>,
        connections: Option<&crate::stage4_live::Stage4Live>,
        rows: Option<&crate::saved_facts::ListRows>,
    ) -> Self {
        let mut result = Self {
            attention_counts,
            ..Default::default()
        };
        #[cfg(test)]
        if connections.is_none() {
            result.repo_machines =
                repo_machines(&crate::remote_client::fixture_remotes(catalog), colors);
        }
        let remote_sessions = connections
            .map(|live| live.remote_sessions())
            .unwrap_or_else(|| {
                #[cfg(test)]
                return catalog.remote_sessions.to_vec();
                #[cfg(not(test))]
                Vec::new()
            });
        let open_remote: std::collections::HashSet<_> = catalog
            .workspaces()
            .iter()
            .filter_map(|row| {
                row.remote_session
                    .as_ref()
                    .map(|open| open.session_name.as_str())
            })
            .collect();
        result.remote_workspaces = remote_sessions
            .into_iter()
            .filter(|session| !open_remote.contains(session.session_name.as_str()))
            .map(|session| RemoteWorkspace {
                name: format!("{}:{}", session.host_name, session.label),
                session_name: session.session_name,
            })
            .collect();
        for (id, _) in catalog.all() {
            if let Some(home) = homes.get(&id) {
                result.ready += home.ready;
                result.news_count += home.news_count;
                if let Some((_, news)) = &home.latest {
                    result.news.insert(id, news.clone());
                }
            }
        }
        let initial;
        let rows = match rows {
            Some(rows) => rows,
            None => {
                initial = crate::saved_facts::ListRows::initial(catalog, colors, homes);
                &initial
            }
        };
        result.parked = rows.parked.len();
        result.parked_rows = rows.parked.clone();
        result.ready_groups = rows.ready.clone();
        result
    }
}

#[derive(Default)]
pub(super) struct SavedHome {
    ready: usize,
    news_count: usize,
    latest: Option<(String, News)>,
    pub(super) parked_news: Option<News>,
    pub(super) group: Option<std::sync::Arc<crate::park_sheet::ReadyGroup>>,
    pub(super) roots: std::collections::HashSet<String>,
    pub(super) chats: std::collections::HashSet<String>,
    pub(super) prs: std::collections::HashSet<String>,
}

pub(super) type FactRows = std::collections::HashMap<
    (gitterm_core::chats::ChatBackend, String),
    crate::workspace_config::SavedChatFact,
>;

pub(super) fn project_home(
    workspace: WorkspaceId,
    saved: &gitterm_core::workspace_config::WorkspaceConfig,
    home_roots: Vec<String>,
    colors: Colors,
    facts: &FactRows,
    snapshot: &crate::pr_live::Snapshot,
) -> SavedHome {
    use gitterm_core::{chats::ChatBackend, merge_plan, prs};
    use std::collections::HashSet;
    let watch = &snapshot.watch;
    let plans = &snapshot.plans;
    let id = saved.active.then_some(workspace);
    let mut output = SavedHome::default();
    let news_color = |kind: prs::NewsKind| match kind {
        prs::NewsKind::ChecksFailed | prs::NewsKind::Conflicting | prs::NewsKind::Closed => {
            colors.red
        }
        prs::NewsKind::RequiredChecksPassed | prs::NewsKind::Merged => colors.green,
        prs::NewsKind::NewActivity => colors.blue,
    };
    let mut seen_roots = HashSet::new();
    let mut newest = None;
    let mut next_rows = Vec::new();
    let mut home_news: Vec<(String, crate::park_sheet::ReadyNews)> = Vec::new();
    for root in home_roots
        .into_iter()
        .filter(|root| seen_roots.insert(root.clone()))
    {
        output.roots.insert(root.clone());
        if let Some(plan) = plans.get(&root)
            && let Some(next) = merge_plan::next_to_merge(&merge_plan::order_plan(
                plan,
                &plan
                    .entries
                    .iter()
                    .filter_map(|entry| {
                        let id = entry.key().id();
                        Some((id.clone(), watch.prs.get(&id)?.brief()?))
                    })
                    .collect(),
            ))
        {
            output.ready += 1;
            let key = next.entry.key();
            next_rows.push(crate::park_sheet::ReadyNext {
                number: key.number,
                repo: key.repo.clone(),
                title: watch
                    .prs
                    .get(&key.id())
                    .and_then(|pr| pr.snapshot.core.as_ref())
                    .map(|core| core.title.clone())
                    .unwrap_or_default(),
            });
        }
        let mut keys: Vec<_> = plans
            .get(&root)
            .into_iter()
            .flat_map(|plan| plan.entries.iter().map(|entry| entry.key()))
            .collect();
        let mut pending = vec![root];

        while let Some(chat) = pending.pop() {
            if !output.chats.insert(chat.clone()) {
                continue;
            }
            for backend in ChatBackend::ALL {
                if let Some(row) = facts.get(&(backend, chat.clone())) {
                    pending.extend(
                        row.facts
                            .children
                            .iter()
                            .map(|child| child.session_id.clone()),
                    );
                    keys.extend(row.facts.prs.iter().map(|pr| pr.key()));
                }
            }
        }
        for key in keys.into_iter().filter(|key| output.prs.insert(key.id())) {
            if let Some(pr) = watch.prs.get(&key.id()) {
                for news in pr.open_news() {
                    output.news_count += 1;
                    home_news.push((
                        news.at.clone(),
                        crate::park_sheet::ReadyNews {
                            number: pr.key.number,
                            label: pr.key.label(),
                            text: news.text.clone(),
                            color: news_color(news.kind),
                        },
                    ));
                    if newest
                        .as_ref()
                        .is_none_or(|(_, old): &(_, &prs::NewsItem)| news.at > old.at)
                    {
                        newest = Some((pr.key.number, news));
                    }
                }
            }
        }
    }
    home_news.sort_by(|a, b| b.0.cmp(&a.0));
    let home_news: Vec<_> = home_news.into_iter().map(|(_, news)| news).collect();
    if id.is_none()
        && let Some(first) = home_news.first()
    {
        let mut label = format!("{} {}", first.label, first.text);
        if home_news.len() > 1 {
            label.push_str(&format!(" · +{} more", home_news.len() - 1));
        }
        output.parked_news = Some(News {
            label,
            color: first.color,
        });
    }
    if !next_rows.is_empty() || !home_news.is_empty() {
        output.group = Some(std::sync::Arc::new(crate::park_sheet::ReadyGroup {
            name: saved.name.clone(),
            home: id.map_or(
                crate::park_sheet::ReadyHome::Parked(workspace),
                crate::park_sheet::ReadyHome::Open,
            ),
            next: next_rows,
            news: home_news,
        }));
    }
    if let (Some(_), Some((number, news))) = (id, newest) {
        output.latest = Some((
            news.at.clone(),
            News {
                label: format!("#{number} {}", news.text),
                color: news_color(news.kind),
            },
        ));
    }
    output
}

/// Iced's workspace chip counts tabs whose live `TabState.attention` is set.
/// GPUI projects the durable equivalent per configured tab: task attention and
/// completed/failed/blocked workers both belong to that tab, so they count once.
pub(super) fn iced_tab_attention_counts<'a>(
    workspaces: impl Iterator<
        Item = (
            WorkspaceId,
            &'a gitterm_core::workspace_config::WorkspaceConfig,
        ),
    >,
    tasks: &gitterm_core::tasks::TaskStore,
) -> std::collections::HashMap<WorkspaceId, usize> {
    use gitterm_core::tasks::{DelegationStatus, TaskAttentionReason};
    let mut counts = std::collections::HashMap::new();
    for (id, workspace) in workspaces {
        if !workspace.active {
            continue;
        }
        let count = workspace
            .tabs
            .iter()
            .filter(|tab| {
                let task_attention = tab
                    .task_id
                    .as_deref()
                    .and_then(|id| tasks.get(id))
                    .is_some_and(|task| {
                        task.attention.reason != Some(TaskAttentionReason::Interrupted)
                            && (task.attention.unread || task.attention.reason.is_some())
                    });
                let worker_attention = tab.session_uid.as_deref().is_some_and(|uid| {
                    tasks.delegations().iter().any(|worker| {
                        worker.dismissed_at.is_none()
                            && worker.parent.session_uid == uid
                            && matches!(
                                worker.status,
                                DelegationStatus::Completed
                                    | DelegationStatus::Failed { .. }
                                    | DelegationStatus::Blocked
                            )
                    })
                });
                task_attention || worker_attention
            })
            .count();
        if count > 0 {
            counts.insert(id, count);
        }
    }
    counts
}

#[derive(Default)]
pub(crate) struct SavedFactsCache(std::sync::Arc<SavedFacts>);
impl SavedFactsCache {
    pub fn snapshot(&self) -> SavedFacts {
        (*self.0).clone()
    }

    pub fn shared_snapshot(&self) -> std::sync::Arc<SavedFacts> {
        self.0.clone()
    }

    pub fn replace(&mut self, facts: SavedFacts) {
        self.0 = std::sync::Arc::new(facts);
    }
}

#[cfg(test)]
mod saved_facts_cache_tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn render_snapshots_do_not_read_and_refresh_replaces_counts() {
        let reads = Cell::new(0);
        let mut cache = SavedFactsCache::default();
        let read = || {
            reads.set(reads.get() + 1);
            SavedFacts {
                ready: reads.get(),
                parked: reads.get() * 2,
                ..Default::default()
            }
        };

        cache.replace(read());
        let first_render = cache.snapshot();
        let second_render = cache.snapshot();
        assert_eq!(reads.get(), 1);
        assert_eq!(first_render.ready, 1);
        assert_eq!(second_render.parked, 2);

        cache.replace(read());
        let refreshed_render = cache.snapshot();
        assert_eq!(reads.get(), 2);
        assert_eq!(refreshed_render.ready, 2);
        assert_eq!(refreshed_render.parked, 4);
    }
}

#[cfg(test)]
mod attention_count_tests {
    use super::*;

    #[test]
    fn counts_attention_once_per_open_tab_and_excludes_seen_interrupted_and_dismissed() {
        use gitterm_core::tasks::{
            Delegation, DelegationChild, DelegationKind, DelegationParent, DelegationStatus,
            TaskStore, TaskStoreDocument,
        };
        let dir = tempfile::tempdir().unwrap();
        let task_path = dir.path().join("tasks.json");
        let task = |id: &str, reason: Option<&str>, unread: bool| {
            let fixture: serde_json::Value = serde_json::from_str(include_str!(
                "../../../../tests/fixtures/stage45/tasks/old.tasks.json"
            ))
            .unwrap();
            let mut record: gitterm_core::tasks::TaskRecord =
                serde_json::from_value(fixture["tasks"][0].clone()).unwrap();
            record.task_id = id.into();
            record.attention.reason = reason.map(|reason| match reason {
                "completed_unread" => gitterm_core::tasks::TaskAttentionReason::CompletedUnread,
                "interrupted" => gitterm_core::tasks::TaskAttentionReason::Interrupted,
                "requires_input" => gitterm_core::tasks::TaskAttentionReason::RequiresInput,
                "ready_for_review" => gitterm_core::tasks::TaskAttentionReason::ReadyForReview,
                "failed" => gitterm_core::tasks::TaskAttentionReason::ExecutionFailed,
                _ => unreachable!(),
            });
            record.attention.unread = unread;
            record
        };
        let worker = |id: &str, uid: &str, status: DelegationStatus, dismissed_at: Option<&str>| {
            Delegation {
                delegation_id: id.into(),
                kind: DelegationKind::Implement,
                parent: DelegationParent {
                    session_uid: uid.into(),
                    chat_session_id: None,
                    workspace: "fixture".into(),
                    cwd: "/fixture".into(),
                },
                child: DelegationChild::TaskSession {
                    task_id: "needs_input".into(),
                    task_session_id: None,
                    conversation: None,
                    preset_name: None,
                    model: None,
                    role: None,
                },
                brief: "fixture".into(),
                target: None,
                previous: None,
                superseded_by: None,
                result: matches!(&status, DelegationStatus::Completed).then(|| {
                    gitterm_core::tasks::DelegationResult {
                        handoff: Some(gitterm_core::tasks::TaskHandoff {
                            summary: "done".into(),
                            decisions: vec![],
                            next_steps: vec![],
                            blockers: vec![],
                            updated_by_session_id: None,
                            updated_at: "2026-01-01T00:00:00Z".into(),
                        }),
                        ..Default::default()
                    }
                }),
                status,
                created_at: "2026-01-01T00:00:00Z".into(),
                updated_at: "2026-01-01T00:00:00Z".into(),
                delivered_at: None,
                delivered: false,
                dismissed_at: dismissed_at.map(str::to_owned),
                options: Default::default(),
                time_limit_reached_at: None,
                time_limit_deadline_unix_ms: None,
                acp_close_deadline_unix_ms: None,
                extra: Default::default(),
                worker_recovery_required: false,
            }
        };
        let document = TaskStoreDocument {
            tasks: vec![
                task("unread", Some("completed_unread"), true),
                task("seen", None, false),
                task("restart", Some("interrupted"), true),
                task("needs_input", Some("requires_input"), false),
                task("ready_for_review", Some("ready_for_review"), false),
                task("failed", Some("failed"), false),
            ],
            delegations: vec![
                worker("visible", "parent-a", DelegationStatus::Completed, None),
                worker(
                    "dismissed",
                    "parent-b",
                    DelegationStatus::Failed {
                        message: "failed".into(),
                    },
                    Some("now"),
                ),
                worker(
                    "interrupted",
                    "parent-c",
                    DelegationStatus::Interrupted,
                    None,
                ),
                worker("completed", "parent-d", DelegationStatus::Completed, None),
            ],
            ..Default::default()
        };
        std::fs::write(&task_path, serde_json::to_vec(&document).unwrap()).unwrap();
        let store = TaskStore::load(&task_path).unwrap();
        let workspace: gitterm_core::workspace_config::WorkspaceConfig =
            serde_json::from_value(serde_json::json!({
                "name":"fixture", "abbrev":"f", "dir":"/fixture", "color":"lavender", "active":true,
                "tabs":[
                    {"dir":"/fixture/a", "task_id":"unread"},
                    {"dir":"/fixture/b", "task_id":"unread"},
                    {"dir":"/fixture/c", "task_id":"seen"},
                    {"dir":"/fixture/d", "task_id":"restart"},
                    {"dir":"/fixture/e", "task_id":"needs_input", "session_uid":"parent-a"},
                    {"dir":"/fixture/f", "session_uid":"parent-b"},
                    {"dir":"/fixture/g", "task_id":"ready_for_review"},
                    {"dir":"/fixture/h", "task_id":"failed"},
                    {"dir":"/fixture/i", "session_uid":"parent-c"},
                    {"dir":"/fixture/j", "session_uid":"parent-d"}
                ]
            }))
            .unwrap();
        let counts =
            iced_tab_attention_counts([(WorkspaceId::fixture(1), &workspace)].into_iter(), &store);
        assert_eq!(counts.get(&WorkspaceId::fixture(1)), Some(&6));
    }
}

pub type Handler<T> = Rc<dyn Fn(T, &mut Window, &mut App)>;

/// Resolved Iced colours, also used by the adjacent strip and spine.
#[derive(Clone, Copy, Debug)]
pub struct Colors {
    pub dark: bool,
    pub base: u32,
    pub crust: u32,
    pub surface0: u32,
    pub surface2: u32,
    pub text: u32,
    pub subtext0: u32,
    pub muted: u32,
    pub overlay0: u32,
    pub peach: u32,
    pub yellow: u32,
    pub red: u32,
    pub green: u32,
    pub blue: u32,
}
impl Colors {
    pub fn new(dark: bool) -> Self {
        let p = crate::theme::Palette::for_mode(dark);
        Self {
            dark,
            base: p.base,
            crust: p.crust,
            surface0: p.surface,
            surface2: p.surface2,
            text: p.text,
            subtext0: p.subtext0,
            muted: p.muted,
            overlay0: p.overlay0,
            peach: p.peach,
            yellow: p.yellow,
            red: p.red,
            green: p.green,
            blue: p.blue,
        }
    }
    pub fn workspace(self, color: WorkspaceColor) -> u32 {
        let p = crate::theme::Palette::for_mode(self.dark);
        match color {
            WorkspaceColor::Lavender => p.lavender,
            WorkspaceColor::Blue => p.blue,
            WorkspaceColor::Green => p.green,
            WorkspaceColor::Peach => p.peach,
            WorkspaceColor::Pink => p.pink,
            WorkspaceColor::Yellow => p.yellow,
            WorkspaceColor::Red => p.red,
            WorkspaceColor::Teal => p.teal,
        }
    }
}

/// Presentation facts for attention still owned by the Iced/root host.
/// The reason is supplied verbatim (including review/consult/worker wording).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attention {
    pub count: usize,
    pub kind: AttentionKind,
    pub reason: String,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttentionKind {
    NeedsYou,
    Failed,
    Review,
}
impl AttentionKind {
    pub fn color(self, colors: Colors) -> u32 {
        match self {
            Self::NeedsYou => colors.peach,
            Self::Failed => colors.red,
            Self::Review => colors.green,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct News {
    pub label: String,
    pub color: u32,
}
#[derive(Clone, Debug)]
pub struct Workspace {
    pub id: WorkspaceId,
    pub name: String,
    pub color: WorkspaceColor,
    /// Use core work::catalog::is_work for `work`, and the host's machine key.
    pub placement: workspace::BarChip,
    pub attention: Option<Attention>,
    pub woke: Option<WakeReason>,
    pub pr_news: Option<News>,
}
impl Workspace {
    pub fn label(&self, active: bool) -> String {
        if active {
            self.name.clone()
        } else {
            workspace::short_label(&self.name)
        }
    }
    pub fn attention(&self) -> Option<&Attention> {
        self.attention.as_ref().filter(|a| a.count > 0)
    }
    pub fn wake_label(&self, active: bool) -> Option<&'static str> {
        self.woke.filter(|_| !active).map(|reason| match reason {
            WakeReason::NeedsYou => "needs you",
            WakeReason::Finished => "finished",
            WakeReason::Failed => "failed",
        })
    }
    pub fn dot_color(&self, active: bool, pulse_bright: bool, c: Colors) -> u32 {
        match self.attention() {
            Some(a) if a.kind != AttentionKind::NeedsYou => a.kind.color(c),
            Some(_) if pulse_bright => c.peach,
            Some(_) => c.yellow,
            None if active => c.workspace(self.color),
            None => c.surface2,
        }
    }
    pub fn hint(&self) -> String {
        let mut parts = vec![self.name.clone()];
        if let Some(a) = self.attention() {
            parts.push(format!("{} · {}", a.count, a.reason));
        }
        if let Some(news) = &self.pr_news {
            parts.push(news.label.clone());
        }
        parts.join(" · ")
    }
}

#[derive(Clone, Debug)]
pub struct Input {
    /// Catalog order, never display-sorted by the host.
    pub workspaces: Vec<Workspace>,
    pub active: Option<WorkspaceId>,
    pub repos_on_bar: bool,
    pub all_workspaces_open: bool,
    pub facts_error: Option<News>,
    pub repo_machines: Vec<Machine>,
    pub remote_workspaces: Vec<RemoteWorkspace>,
    pub pulse_bright: bool,
    pub ready_count: usize,
    pub ready_news_count: usize,
    pub parked_count: usize,
    pub terminal_expanded: bool,
    pub terminal_running: bool,
    pub browser: Browser,
    pub more_open: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteWorkspace {
    pub session_name: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Browser {
    pub color: u32,
    pub driving: bool,
    pub hint: String,
    pub error: Option<String>,
    /// None while busy or unavailable; otherwise Open or Focus, per host status.
    pub action: Option<BrowserAction>,
    pub has_evidence: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Machine {
    pub key: String,
    pub name: String,
    pub status: Option<News>,
    pub connected: bool,
    pub serves_phones: bool,
}

impl Machine {
    pub(crate) fn local() -> Self {
        Self {
            key: workspace::LOCAL_GROUP.into(),
            name: "this Mac".into(),
            status: None,
            connected: true,
            serves_phones: false,
        }
    }

    pub(crate) fn is_local(&self) -> bool {
        self.key == workspace::LOCAL_GROUP
    }

    fn show_status_pill(&self) -> bool {
        !self.is_local() && !self.connected
    }

    pub(crate) fn reconnect(&self) -> Option<Outcome> {
        (self.key.starts_with("agent:") && !self.connected)
            .then(|| Outcome::Reconnect(self.key.clone()))
    }
}

pub(crate) fn ordered_machines<'a>(
    groups: impl IntoIterator<Item = &'a str>,
    configured: &'a [Machine],
    fallback_color: u32,
) -> Vec<Machine> {
    let mut machines = vec![Machine::local()];
    let mut seen = std::collections::HashSet::from([workspace::LOCAL_GROUP]);
    for key in groups
        .into_iter()
        .chain(configured.iter().map(|m| m.key.as_str()))
    {
        if seen.insert(key) {
            machines.push(
                configured
                    .iter()
                    .find(|m| m.key == key)
                    .cloned()
                    .unwrap_or_else(|| Machine {
                        name: key.split_once(':').map_or(key, |(_, name)| name).into(),
                        status: key.starts_with("agent:").then(|| News {
                            label: "not connected".into(),
                            color: fallback_color,
                        }),
                        key: key.into(),
                        connected: false,
                        serves_phones: false,
                    }),
            );
        }
    }
    machines
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowserAction {
    Open,
    Focus,
    Disconnect,
    Evidence,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Menu {
    AllWorkspaces,
    More,
}
#[derive(Clone, Debug)]
pub struct MenuChanged {
    pub menu: Menu,
    pub open: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    SelectWorkspace(WorkspaceId),
    OpenSettings(WorkspaceId),
    NewWork,
    OpenWork,
    OpenReady,
    OpenParked,
    ToggleTerminal,
    Browser(BrowserAction),
    OpenMoreMenu,
    /// A machine header's "+": the folder picker on that machine (key).
    AddWorkspace(String),
    OpenMachineWorkspace(String),
    /// "Open a repo…": the folder picker on the active machine.
    OpenFolder,
    /// "Show {machine} chats" (machine key): Find, that machine only.
    ShowMachineChats(String),
    /// "Pair a phone…" (machine key): the phone pairing panel.
    PairPhone(String),
    AddRepo,
    ToggleReposZone(String),
    Reconnect(String),
    OpenRemoteWorkspace(String),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    Workspace(usize),
    NewWork,
}
impl Input {
    pub fn layout(&self) -> workspace::BarLayout {
        let chips: Vec<_> = self
            .workspaces
            .iter()
            .map(|w| w.placement.clone())
            .collect();
        let active = self
            .workspaces
            .iter()
            .position(|w| Some(w.id) == self.active)
            .unwrap_or(usize::MAX);
        workspace::bar_layout(&chips, active, self.repos_on_bar)
    }
    #[cfg(test)]
    pub fn items(&self) -> Vec<Item> {
        Self::strip_items(self.layout()).collect()
    }
    fn strip_items(layout: workspace::BarLayout) -> impl Iterator<Item = Item> {
        layout
            .work
            .into_iter()
            .chain(layout.after)
            .map(Item::Workspace)
            .chain([Item::NewWork])
    }
    #[cfg(test)]
    pub fn hidden_news(&self) -> bool {
        self.has_hidden_news(&self.layout().hidden)
    }
    fn has_hidden_news(&self, hidden: &[usize]) -> bool {
        hidden.iter().any(|&i| {
            let w = &self.workspaces[i];
            w.attention().is_some() || w.pr_news.is_some()
        })
    }
    fn all_workspaces_label(&self) -> &'static str {
        if self.all_workspaces_open {
            "All workspaces ▴"
        } else {
            "All workspaces ▾"
        }
    }
    fn repos_on_bar_label(&self) -> String {
        format!(
            "{}Show folder workspaces on the bar",
            if self.repos_on_bar { "✓ " } else { "  " }
        )
    }
    #[cfg(test)]
    pub fn more_entries(&self) -> Vec<&'static str> {
        self.browser.more_entries()
    }
    fn workspace_actions(&self, has_workspaces: bool) -> Vec<(String, Outcome)> {
        let mut entries = vec![
            ("New workspace…".into(), Outcome::NewWork),
            ("Open a workspace…".into(), Outcome::OpenWork),
        ];
        if let Some(workspace) = self.workspaces.iter().find(|workspace| {
            Some(workspace.id) == self.active && workspace.placement.group == workspace::LOCAL_GROUP
        }) {
            entries.push((
                format!("Add a repo to {}…", workspace.name),
                Outcome::AddRepo,
            ));
        }
        entries.push(("Open a repo…".into(), Outcome::OpenFolder));
        if has_workspaces {
            entries.push((
                self.repos_on_bar_label(),
                Outcome::ToggleReposZone(workspace::LOCAL_GROUP.into()),
            ));
        }
        entries
    }
    pub fn terminal_color(&self, c: Colors) -> u32 {
        if self.terminal_expanded {
            c.blue
        } else if self.terminal_running {
            c.green
        } else {
            c.muted
        }
    }
}

pub(crate) fn dot(color: u32, width: f32, height: f32) -> Div {
    div()
        .flex_none()
        .w(px(width))
        .h(px(height))
        .rounded(px(3.))
        .bg(rgb(color))
}
pub(crate) fn control<T: Clone + 'static>(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    hint: impl Into<SharedString>,
    color: u32,
    colors: Colors,
    outcome: T,
    emit: Handler<T>,
) -> Stateful<Div> {
    let hint = hint.into();
    div()
        .id(id.into())
        .role(gpui::Role::Button)
        .aria_label(hint.clone())
        .font_family(crate::theme::LABEL_FONT)
        .text_size(px(11.))
        .text_color(rgb(color))
        .px(px(8.))
        .py(px(4.))
        .rounded(px(4.))
        .cursor_pointer()
        .hover(move |s| s.bg(rgb(colors.surface0)).text_color(rgb(colors.text)))
        .tooltip(move |window, cx| {
            Tooltip::new(hint.clone())
                .font_family(crate::theme::LABEL_FONT)
                .build(window, cx)
        })
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            emit(outcome.clone(), window, cx);
        })
        .child(label.into())
}

/// A menu entry that closes the popover, then emits `outcome`.
fn menu_control(
    id: String,
    label: String,
    outcome: Outcome,
    colors: Colors,
    emit: Handler<Outcome>,
    cx: &mut gpui::Context<gpui_component::popover::PopoverState>,
) -> Stateful<Div> {
    let weak = cx.entity().downgrade();
    let selector = id.clone();
    control(
        id,
        label.clone(),
        label,
        colors.muted,
        colors,
        outcome,
        Rc::new(move |outcome, window, cx| {
            let _ = weak.update(cx, |state, cx| state.dismiss(window, cx));
            emit(outcome, window, cx);
        }),
    )
    .debug_selector(move || selector.clone())
}

fn all_workspaces_menu(
    input: &Input,
    layout: &workspace::BarLayout,
    machines: &[Machine],
    hidden_news: bool,
    colors: Colors,
    menu_emit: Handler<Outcome>,
    menus: Handler<MenuChanged>,
) -> Popover {
    let error = input.facts_error.as_ref();
    let hint = match (hidden_news, error) {
        (true, Some(error)) => format!("All workspaces · news inside · {}", error.label),
        (true, None) => "All workspaces · news inside".into(),
        (false, Some(error)) => format!("All workspaces · {}", error.label),
        (false, None) => "All workspaces".into(),
    };
    let button = Button::new("pstrip-all-workspaces")
        .ghost()
        .xsmall()
        .label(input.all_workspaces_label())
        .tooltip(hint)
        .font_family(crate::theme::LABEL_FONT)
        .text_color(rgb(if input.all_workspaces_open {
            colors.text
        } else {
            colors.muted
        }))
        .when(input.all_workspaces_open, |s| s.bg(rgb(colors.surface0)))
        .h(px(27.))
        .px(px(6.))
        .flex_none()
        .debug_selector(|| "pstrip-all-workspaces".into())
        .when(hidden_news, |button| {
            button.child(
                dot(colors.peach, 6., 6.).debug_selector(|| "pstrip-all-workspaces-news".into()),
            )
        })
        .when_some(error, |button, error| {
            button.child(dot(error.color, 5., 5.))
        });
    let menu_input = input.clone();
    let machines = machines.to_vec();
    let sections = layout.sections.clone();
    Popover::new("pstrip-all-workspaces-menu")
        .anchor(gpui::Anchor::BottomRight)
        .open(input.all_workspaces_open)
        .on_open_change(move |open, window, cx| {
            menus(
                MenuChanged {
                    menu: Menu::AllWorkspaces,
                    open: *open,
                },
                window,
                cx,
            )
        })
        .trigger(button)
        .content(move |_, _, cx| {
            let mut menu = div()
                .id("pstrip-all-workspaces-list")
                .debug_selector(|| "pstrip-all-workspaces-list".into())
                .flex()
                .flex_col()
                .w(px(280.))
                .max_h(px(420.))
                .overflow_y_scroll()
                .font_family(crate::theme::LABEL_FONT)
                .text_size(px(11.));
            let mut sections = sections.iter().peekable();
            for (position, machine) in machines.iter().enumerate() {
                let mut header = div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .px(px(8.))
                    .py(px(4.))
                    .child(machine.name.to_uppercase());
                if let Some(status) = &machine.status {
                    header = header.child(dot(status.color, 6., 6.)).child(
                        div()
                            .text_color(rgb(colors.muted))
                            .child(status.label.clone()),
                    );
                }
                header = header.child(div().flex_1());
                if machine.key == workspace::LOCAL_GROUP || machine.key.starts_with("agent:") {
                    header = header.child(menu_control(
                        format!("pstrip-machine-add-{position}"),
                        "+".into(),
                        Outcome::AddWorkspace(machine.key.clone()),
                        colors,
                        menu_emit.clone(),
                        cx,
                    ));
                }
                menu = menu.child(header);
                if let Some(id) = machine.key.strip_prefix("agent:") {
                    menu = menu.child(menu_control(
                        format!("pstrip-machine-open-{position}"),
                        format!("Open a {} workspace…", machine.name),
                        Outcome::OpenMachineWorkspace(id.into()),
                        colors,
                        menu_emit.clone(),
                        cx,
                    ));
                }

                let indices = sections
                    .next_if(|section| section.key == machine.key)
                    .map(|section| section.workspaces.as_slice())
                    .unwrap_or_default();
                for &index in indices {
                    let workspace = &menu_input.workspaces[index];
                    let id = workspace.id;
                    let weak = cx.entity().downgrade();
                    let emit = menu_emit.clone();
                    menu = menu.child(
                        control(
                            format!("pstrip-repo-{}", id.token()),
                            "",
                            workspace.hint(),
                            colors.text,
                            colors,
                            Outcome::SelectWorkspace(id),
                            Rc::new(move |outcome, window, cx| {
                                let _ = weak.update(cx, |state, cx| state.dismiss(window, cx));
                                emit(outcome, window, cx);
                            }),
                        )
                        .w_full()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(dot(
                                    if workspace.attention().is_some() {
                                        colors.peach
                                    } else if menu_input.active == Some(id) {
                                        colors.workspace(workspace.color)
                                    } else {
                                        colors.surface2
                                    },
                                    6.,
                                    6.,
                                ))
                                .child(
                                    div()
                                        .flex_1()
                                        .text_color(rgb(if menu_input.active == Some(id) {
                                            colors.workspace(workspace.color)
                                        } else {
                                            colors.text
                                        }))
                                        .child(workspace.name.clone()),
                                )
                                .children(
                                    workspace
                                        .attention()
                                        .map(|attention| div().child(attention.count.to_string())),
                                ),
                        )
                        .debug_selector(move || format!("pstrip-repo-{}", id.token())),
                    );
                }
                if machine.is_local() {
                    for (index, (label, outcome)) in menu_input
                        .workspace_actions(!indices.is_empty())
                        .into_iter()
                        .enumerate()
                    {
                        menu = menu.child(menu_control(
                            format!("pstrip-repo-action-{position}-{index}"),
                            label,
                            outcome,
                            colors,
                            menu_emit.clone(),
                            cx,
                        ));
                    }
                }
            }
            if !menu_input.remote_workspaces.is_empty() {
                menu = menu.child(div().px(px(8.)).py(px(4.)).child("REMOTE SESSIONS"));
                for (index, remote) in menu_input.remote_workspaces.iter().enumerate() {
                    menu = menu.child(menu_control(
                        format!("pstrip-remote-workspace-{index}"),
                        format!("+ {}", remote.name),
                        Outcome::OpenRemoteWorkspace(remote.session_name.clone()),
                        colors,
                        menu_emit.clone(),
                        cx,
                    ));
                }
            }
            menu
        })
}

fn machine_pill(machine: &Machine, colors: Colors, emit: Handler<Outcome>) -> impl IntoElement {
    let (status, color) = machine
        .status
        .as_ref()
        .map_or(("remote session", colors.overlay0), |status| {
            (status.label.as_str(), status.color)
        });
    let label = format!("{} {status}", machine.name);
    let hint = format!("{label} · Other actions are in the Machines menu");
    let selector = format!("pstrip-machine-status-{}", machine.key);
    div()
        .id(SharedString::from(selector.clone()))
        .debug_selector(move || selector.clone())
        .flex()
        .min_w_0()
        .items_center()
        .gap(px(5.))
        .px(px(8.))
        .h(px(27.))
        .text_color(rgb(colors.muted))
        .tooltip(move |window, cx| {
            Tooltip::new(hint.clone())
                .font_family(crate::theme::LABEL_FONT)
                .build(window, cx)
        })
        .when_some(machine.reconnect(), |pill, outcome| {
            pill.role(gpui::Role::Button)
                .aria_label(label.clone())
                .cursor_pointer()
                .hover(move |pill| pill.bg(rgb(colors.surface0)))
                .on_click(move |_, window, cx| emit(outcome.clone(), window, cx))
        })
        .child(dot(color, 5., 5.))
        .child(
            div()
                .min_w_0()
                .overflow_hidden()
                .text_ellipsis()
                .child(label),
        )
}

impl Browser {
    fn more_entries(&self) -> Vec<&'static str> {
        let mut entries = vec!["Keyboard shortcuts"];
        match self.action {
            Some(BrowserAction::Open) => entries.push("Open browser"),
            Some(BrowserAction::Focus) => entries.extend(["Focus browser", "Disconnect browser"]),
            _ => {}
        }
        if self.has_evidence {
            entries.push("Browser evidence");
        }
        entries
    }
}

pub fn render(
    input: &Input,
    browser: &Browser,
    colors: Colors,
    emit: Handler<Outcome>,
    menus: Handler<MenuChanged>,
) -> gpui::Stateful<gpui::Div> {
    let mut chips = div()
        .id("pstrip-workspace-scroll")
        .debug_selector(|| "pstrip-workspace-scroll".into())
        .flex()
        .items_center()
        .flex_1()
        .min_w_0()
        .overflow_x_scroll()
        .px(px(4.));
    let layout = input.layout();
    let hidden_news = input.has_hidden_news(&layout.hidden);
    let machines = ordered_machines(
        layout.sections.iter().map(|section| section.key.as_str()),
        &input.repo_machines,
        browser.color,
    );
    let all_workspaces = all_workspaces_menu(
        input,
        &layout,
        &machines,
        hidden_news,
        colors,
        emit.clone(),
        menus.clone(),
    );
    for (position, item) in Input::strip_items(layout).enumerate() {
        if position > 0 && item != Item::NewWork {
            chips = chips.child(
                div()
                    .flex_none()
                    .w(px(1.))
                    .h(px(14.))
                    .bg(rgb(colors.surface0)),
            );
        }
        match item {
            Item::Workspace(index) => {
                let w = &input.workspaces[index];
                let active = input.active == Some(w.id);
                let id = w.id;
                let on_select = emit.clone();
                let hint = w.hint();
                let mut chip = div()
                    .id(SharedString::from(format!(
                        "pstrip-workspace-{}",
                        id.token()
                    )))
                    .debug_selector(move || format!("pstrip-workspace-{}", id.token()))
                    .role(gpui::Role::Tab)
                    .aria_label(w.name.clone())
                    .aria_selected(active)
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(6.))
                    .px(px(12.))
                    .h(px(27.))
                    .border_t_2()
                    .border_color(if active {
                        rgb(colors.workspace(w.color)).into()
                    } else {
                        gpui::transparent_black()
                    })
                    .when(active, |s| s.bg(rgb(colors.base)))
                    .when(!active, |s| s.hover(move |s| s.bg(rgb(colors.surface0))))
                    .cursor_pointer()
                    .tooltip(move |window, cx| {
                        Tooltip::new(hint.clone())
                            .font_family(crate::theme::LABEL_FONT)
                            .build(window, cx)
                    })
                    .on_click(move |_, window, cx| {
                        on_select(Outcome::SelectWorkspace(id), window, cx)
                    })
                    .child(dot(w.dot_color(active, input.pulse_bright, colors), 6., 6.))
                    .child(
                        div()
                            .text_color(rgb(if active {
                                colors.workspace(w.color)
                            } else {
                                colors.subtext0
                            }))
                            .child(w.label(active)),
                    );
                if active {
                    chip = chip.child(
                        control(
                            format!("pstrip-settings-{}", id.token()),
                            "⚙",
                            "Workspace settings",
                            colors.muted,
                            colors,
                            Outcome::OpenSettings(id),
                            emit.clone(),
                        )
                        .text_size(px(10.))
                        .px(px(4.))
                        .py_0()
                        .debug_selector(|| "pstrip-settings".into()),
                    );
                }
                if let Some(a) = w.attention() {
                    chip = chip.child(
                        div()
                            .text_size(px(9.))
                            .text_color(rgb(colors.crust))
                            .bg(rgb(a.kind.color(colors)))
                            .rounded(px(6.))
                            .px(px(4.))
                            .child(a.count.to_string())
                            .debug_selector(move || format!("pstrip-attention-{}", id.token())),
                    );
                }
                if let Some(label) = w.wake_label(active) {
                    let color = match w.woke {
                        Some(WakeReason::Failed) => colors.red,
                        Some(WakeReason::Finished) => colors.green,
                        _ => colors.peach,
                    };
                    chip = chip.child(
                        div()
                            .text_size(px(9.))
                            .text_color(rgb(color))
                            .child(label)
                            .debug_selector(move || format!("pstrip-wake-{}", id.token())),
                    );
                }
                if let Some(news) = &w.pr_news {
                    chip = chip.child(
                        dot(news.color, 6., 6.)
                            .debug_selector(move || format!("pstrip-pr-news-{}", id.token())),
                    );
                }
                chips = chips.child(chip);
            }
            Item::NewWork => {
                chips = chips.child(
                    control(
                        "pstrip-new-work",
                        "+",
                        "New workspace",
                        colors.muted,
                        colors,
                        Outcome::NewWork,
                        emit.clone(),
                    )
                    .flex_none()
                    .debug_selector(|| "pstrip-new-work".into()),
                )
            }
        }
    }
    let mut right = div().flex().flex_none().items_center();
    if input.ready_count > 0 || input.ready_news_count > 0 {
        right = right.child(
            control(
                "pstrip-ready",
                format!("↑{}", input.ready_count),
                if input.ready_news_count > 0 {
                    format!(
                        "{} to merge · {} new",
                        input.ready_count, input.ready_news_count
                    )
                } else {
                    format!("{} to merge", input.ready_count)
                },
                if input.ready_news_count > 0 {
                    colors.blue
                } else {
                    colors.muted
                },
                colors,
                Outcome::OpenReady,
                emit.clone(),
            )
            .debug_selector(|| "pstrip-ready".into()),
        );
    }
    if input.parked_count > 0 {
        right = right.child(
            control(
                "pstrip-parked",
                format!("⏸{}", input.parked_count),
                format!("{} parked", input.parked_count),
                colors.muted,
                colors,
                Outcome::OpenParked,
                emit.clone(),
            )
            .debug_selector(|| "pstrip-parked".into()),
        );
    }
    right = right
        .child(div().w(px(1.)).h(px(16.)).bg(rgb(colors.surface0)))
        .child(
            control(
                "pstrip-terminal",
                ">_",
                match (input.terminal_expanded, input.terminal_running) {
                    (true, _) => "Fold the terminal panel (⌘J)",
                    (false, true) => "Terminal panel, a command is running (⌘J)",
                    (false, false) => "Terminal panel (⌘J)",
                },
                input.terminal_color(colors),
                colors,
                Outcome::ToggleTerminal,
                emit.clone(),
            )
            .debug_selector(|| "pstrip-terminal".into()),
        );
    let glyph = div()
        .w(px(13.))
        .h(px(10.))
        .border_1()
        .border_color(rgb(browser.color))
        .rounded(px(2.))
        .when(browser.driving, |s| {
            s.bg(gpui::rgba((browser.color << 8) | 0x59))
        })
        .child(div().h(px(2.)).w_full().bg(rgb(browser.color)));
    let browser_hint = browser.hint.clone();
    let tooltip = browser
        .error
        .clone()
        .unwrap_or_else(|| browser_hint.clone());
    let mut browser_button = div()
        .id("pstrip-browser")
        .role(gpui::Role::Button)
        .aria_label(browser_hint.clone())
        .debug_selector(|| "pstrip-browser".into())
        .px(px(7.))
        .py(px(7.))
        .rounded(px(4.))
        .hover(move |s| s.bg(rgb(colors.surface0)))
        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
        .child(glyph);
    if let Some(action) = browser.action {
        let emit = emit.clone();
        browser_button = browser_button
            .cursor_pointer()
            .on_click(move |_, window, cx| emit(Outcome::Browser(action), window, cx));
    }
    let more_browser = browser.clone();
    let more_emit = emit.clone();
    let more = Button::new("pstrip-more")
        .ghost()
        .label("⋯")
        .tooltip("Help and browser actions")
        .text_color(rgb(if input.more_open {
            colors.text
        } else {
            colors.muted
        }))
        .h(px(27.))
        .px(px(8.))
        .debug_selector(|| "pstrip-more".into());
    right = right
        .child(browser_button)
        .child(
            Popover::new("pstrip-more-menu")
                .anchor(gpui::Anchor::BottomRight)
                .open(input.more_open)
                .on_open_change(move |open, window, cx| {
                    menus(
                        MenuChanged {
                            menu: Menu::More,
                            open: *open,
                        },
                        window,
                        cx,
                    )
                })
                .trigger(more)
                .content(move |_, _, cx| {
                    let mut menu = div()
                        .id("pstrip-more-list")
                        .debug_selector(|| "pstrip-more-list".into())
                        .flex()
                        .flex_col()
                        .w(px(250.))
                        .font_family(crate::theme::LABEL_FONT)
                        .text_size(px(11.));
                    for (index, label) in more_browser.more_entries().into_iter().enumerate() {
                        let emit = more_emit.clone();
                        let weak = cx.entity().downgrade();
                        menu = menu.child(
                            control(
                                format!("pstrip-more-item-{index}"),
                                if index == 0 {
                                    "Keyboard shortcuts    ⌥/"
                                } else {
                                    label
                                },
                                label,
                                colors.text,
                                colors,
                                (),
                                Rc::new(move |_, window, cx| {
                                    let _ = weak.update(cx, |state, cx| state.dismiss(window, cx));
                                    if label == "Keyboard shortcuts" {
                                        window.dispatch_action(
                                            Box::new(crate::app_menus::ToggleHelp),
                                            cx,
                                        );
                                    } else {
                                        let action = match label {
                                            "Open browser" => BrowserAction::Open,
                                            "Focus browser" => BrowserAction::Focus,
                                            "Disconnect browser" => BrowserAction::Disconnect,
                                            "Browser evidence" => BrowserAction::Evidence,
                                            _ => return,
                                        };
                                        emit(Outcome::Browser(action), window, cx);
                                    }
                                }),
                            )
                            .debug_selector(move || format!("pstrip-more-item-{index}")),
                        );
                        if index == 0 {
                            menu = menu.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .px(px(8.))
                                    .py(px(6.))
                                    .child(dot(more_browser.color, 6., 6.))
                                    .child(more_browser.hint.clone()),
                            );
                        }
                    }
                    menu
                }),
        )
        .pr(px(4.));
    div()
        .id("pstrip-workspace-bar")
        .debug_selector(|| "pstrip-workspace-bar".into())
        .whitespace_nowrap()
        .line_height(gpui::relative(crate::theme::LABEL_LINE_HEIGHT))
        .flex()
        .items_center()
        .w_full()
        .h(px(28.))
        .flex_none()
        .font_family(crate::theme::LABEL_FONT)
        .text_size(px(11.))
        .bg(rgb(colors.crust))
        .border_t_1()
        .border_color(rgb(colors.surface0))
        .child(chips)
        .child(
            div().flex().min_w_0().overflow_hidden().children(
                machines
                    .iter()
                    .filter(|machine| machine.show_status_pill())
                    .map(|machine| machine_pill(machine, colors, emit.clone())),
            ),
        )
        .child(div().flex_none().child(all_workspaces))
        .child(right)
}

impl crate::Shell {
    /// The Repos menu shares the Work sidebar picker and the desktop owner.
    pub(crate) fn repo_bar_outcome(
        &mut self,
        outcome: Outcome,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) {
        let Some(store) = cx
            .try_global::<crate::workspace_config::LiveWorkspaces>()
            .filter(|_| self.live_chat_enabled(cx))
            .map(|store| store.0.clone())
        else {
            let input = self.bar_input(cx);
            let label = match outcome {
                Outcome::AddRepo => input
                    .workspaces
                    .iter()
                    .find(|w| Some(w.id) == input.active)
                    .map_or_else(
                        || "Add a repo…".into(),
                        |w| format!("Add a repo to {}…", w.name),
                    ),
                Outcome::ToggleReposZone(_) => input.repos_on_bar_label(),
                Outcome::Reconnect(_) => "Reconnect…".into(),
                Outcome::OpenRemoteWorkspace(session) => input
                    .remote_workspaces
                    .iter()
                    .find(|remote| remote.session_name == session)
                    .map_or_else(
                        || "Open remote workspace".into(),
                        |remote| format!("+ {}", remote.name),
                    ),
                _ => return,
            };
            self.chrome_unavailable(&label, cx);
            return;
        };
        if self.owner.read(cx).workspace_save_pending {
            return;
        }
        match outcome {
            Outcome::AddRepo => {
                self.repo_outcome(
                    &crate::work_sidebar::WorkSidebarOutcome::AddRepo,
                    window,
                    cx,
                );
            }
            Outcome::Reconnect(key) => {
                let Some(id) = key.strip_prefix("agent:") else {
                    return;
                };
                self.reload_remotes(cx);
                if self
                    .configured_remotes()
                    .iter()
                    .any(|remote| remote.id == id)
                {
                    // Force the existing connection path to begin a new generation,
                    // so an earlier attempt cannot overwrite the retry's answer.
                    self.ensure_remote_connection(id, true, cx);
                } else {
                    self.bar_error(format!("Remote agent config not found for {id}"), cx);
                }
            }
            Outcome::ToggleReposZone(key) => {
                let root = store.root().to_path_buf();
                self.owner
                    .update(cx, |owner, _| owner.begin_workspace_save());
                let save = cx.background_executor().spawn(async move {
                    store
                        .try_edit_workspaces(move |file| {
                            file.toggle_repos_zone(&key);
                            Ok(())
                        })
                        .wait_ordered()
                });
                cx.spawn(async move |shell, cx| {
                    let result = save.await;
                    _ = shell.update(cx, |shell, cx| {
                        shell
                            .owner
                            .update(cx, |owner, cx| owner.finish_workspace_save(cx));
                        match result {
                            Ok(file) => shell.repo_document_saved(&root, file, cx),
                            Err(error) => {
                                shell.bar_error(format!("Save repo bar visibility: {error}"), cx)
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            Outcome::OpenRemoteWorkspace(session_name) => {
                let keys = store.repo_keys();
                self.owner
                    .update(cx, |owner, _| owner.begin_workspace_save());
                let home = dirs::home_dir().unwrap_or_else(|| ".".into());
                let save = cx.background_executor().spawn(async move {
                    crate::workspace_config::LiveWorkspaceSaved::wait(
                        store.transact_workspaces_with(
                            move |file| {
                                let workspace = file.open_remote_workspace(&session_name, &home)?;
                                gitterm_core::workspace_config::WorkspaceTarget::of(&workspace)
                                    .index(file)
                            },
                            move |file, index| {
                                let mut saved =
                                    crate::workspace_config::LiveWorkspaceSaved::from_document(
                                        file, index,
                                    );
                                // Catalog reads normalize legacy repo records in memory.
                                let mut projected = file.clone();
                                projected.normalize_repos_with(|dir, location| {
                                    crate::workspace_config::catalog_repo_key(
                                        dir,
                                        location,
                                        keys.as_deref(),
                                    )
                                });
                                saved.repos = projected.repos;
                                saved
                            },
                        ),
                    )
                });
                cx.spawn_in(window, async move |shell, cx| {
                    let result = save.await;
                    _ = shell.update_in(cx, |shell, window, cx| {
                        shell
                            .owner
                            .update(cx, |owner, cx| owner.finish_workspace_save(cx));
                        match result {
                            Ok(saved) => {
                                let id = shell.owner.update(cx, |owner, cx| {
                                    owner.publish_workspace(saved, false, cx)
                                });
                                if let Some(id) = id {
                                    if let Err(error) = shell.mount_workspace(id, window, cx) {
                                        shell.bar_error(
                                            format!("Open remote workspace: {error:#}"),
                                            cx,
                                        );
                                        return;
                                    }
                                    shell.select_workspace_id(id, window, cx);
                                    shell.restore_live_workspace_sessions(id, window, cx);
                                    shell.refresh_remote_sessions(window, cx);
                                    shell.refresh_saved_facts(cx);
                                }
                            }
                            Err(error) => {
                                shell.bar_error(format!("Open remote workspace: {error}"), cx)
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            _ => {}
        }
    }

    pub(crate) fn bar_error(&self, error: String, cx: &mut gpui::Context<Self>) {
        self.owner.update(cx, |owner, cx| {
            owner.error = Some(error);
            cx.notify();
        });
    }
}

#[cfg(test)]
#[path = "workspace_bar_live_tests.rs"]
mod live_tests;

#[cfg(test)]
fn right_side_labels(input: &Input) -> Vec<String> {
    let mut labels = Vec::new();
    if input.ready_count > 0 || input.ready_news_count > 0 {
        labels.push(format!("↑{}", input.ready_count));
    }
    if input.parked_count > 0 {
        labels.push(format!("⏸{}", input.parked_count));
    }
    labels.extend([">_".to_string(), "Browser".to_string(), "⋯".to_string()]);
    labels
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use gpui::{Context, Render, TestAppContext, VisualTestContext};
    use std::cell::RefCell;

    pub(crate) fn workspace(
        id: u64,
        name: &str,
        group: &str,
        work: bool,
        parked: bool,
    ) -> Workspace {
        Workspace {
            id: WorkspaceId::fixture(id),
            name: name.into(),
            color: WorkspaceColor::Lavender,
            placement: workspace::BarChip {
                group: group.into(),
                work,
                parked,
                host_mirror: false,
            },
            attention: None,
            woke: None,
            pr_news: None,
        }
    }
    pub(crate) fn input() -> Input {
        Input {
            workspaces: vec![
                workspace(1, "Folder", "local", false, false),
                workspace(2, "Docs and the release", "local", true, false),
                workspace(3, "Remote", "agent:mac", true, false),
                workspace(4, "Parked", "local", true, true),
            ],
            active: Some(WorkspaceId::fixture(2)),
            repos_on_bar: false,
            all_workspaces_open: false,
            facts_error: None,
            repo_machines: vec![],
            remote_workspaces: vec![],
            pulse_bright: false,
            ready_count: 0,
            ready_news_count: 0,
            parked_count: 0,
            terminal_expanded: false,
            terminal_running: false,
            browser: Browser {
                color: 0x9399b2,
                driving: false,
                hint: "Open browser".into(),
                error: None,
                action: Some(BrowserAction::Open),
                has_evidence: false,
            },
            more_open: false,
        }
    }
    #[test]
    fn labels_and_badges_follow_iced_rules() {
        let mut w = workspace(1, "Docs and the release", "local", true, false);
        assert_eq!(w.label(true), "Docs and the release");
        assert_eq!(w.label(false), "Docs release");
        assert_eq!(
            workspace(1, "  api  ", "local", true, false).label(false),
            "api"
        );
        assert_eq!(
            workspace(1, "Internationalisation rollout", "local", true, false).label(false),
            "Internationalisat…"
        );
        w.attention = Some(Attention {
            count: 0,
            kind: AttentionKind::Failed,
            reason: "Agent failed".into(),
        });
        let c = Colors::new(true);
        assert!(w.attention().is_none());
        assert_eq!(w.dot_color(false, false, c), c.surface2);
        w.attention.as_mut().unwrap().count = 2;
        assert_eq!(w.dot_color(false, false, c), c.red);
        w.attention.as_mut().unwrap().kind = AttentionKind::Review;
        assert_eq!(w.dot_color(false, false, c), c.green);
        w.attention.as_mut().unwrap().kind = AttentionKind::NeedsYou;
        assert_eq!(w.dot_color(false, false, c), c.yellow);
        assert_eq!(w.dot_color(false, true, c), c.peach);
        for (reason, label) in [
            (WakeReason::NeedsYou, "needs you"),
            (WakeReason::Finished, "finished"),
            (WakeReason::Failed, "failed"),
        ] {
            w.woke = Some(reason);
            assert_eq!(w.wake_label(false), Some(label));
            assert_eq!(w.wake_label(true), None);
        }
        w.pr_news = Some(News {
            label: "#841 checks failed".into(),
            color: c.red,
        });
        assert!(w.hint().contains("#841 checks failed"));
        assert!(w.hint().contains("Agent failed"));
    }
    #[test]
    fn core_orders_work_then_folders_then_pinned_remote() {
        let mut i = input();
        assert_eq!(i.items(), vec![Item::Workspace(1), Item::NewWork]);
        i.repos_on_bar = true;
        i.active = Some(WorkspaceId::fixture(3));
        assert_eq!(
            i.items(),
            vec![
                Item::Workspace(1),
                Item::Workspace(0),
                Item::Workspace(2),
                Item::NewWork
            ]
        );
        let indices: Vec<_> = i
            .items()
            .into_iter()
            .filter_map(|i| match i {
                Item::Workspace(index) => Some(index),
                _ => None,
            })
            .collect();
        assert_eq!(indices, workspace::visible_order(&i.layout()));
        i.workspaces[0].pr_news = Some(News {
            label: "PR merged".into(),
            color: 0,
        });
        assert!(!i.hidden_news(), "visible news stays on its chip");
        i.repos_on_bar = false;
        assert!(i.hidden_news());
        i.workspaces[0].pr_news = None;
        assert!(!i.hidden_news());
        i.workspaces[3].attention = Some(Attention {
            count: 1,
            kind: AttentionKind::NeedsYou,
            reason: "Input".into(),
        });
        assert!(!i.hidden_news(), "parked work is omitted entirely");
    }
    #[test]
    fn right_controls_match_iced_order_and_hide_zero_counts() {
        let mut i = input();
        i.ready_count = 2;
        i.parked_count = 16;
        assert_eq!(right_side_labels(&i), ["↑2", "⏸16", ">_", "Browser", "⋯"]);
        i.ready_count = 0;
        i.parked_count = 0;
        i.ready_news_count = 0;
        assert_eq!(right_side_labels(&i), [">_", "Browser", "⋯"]);
    }
    #[test]
    fn more_all_workspaces_and_terminal_states() {
        let mut i = input();
        let c = Colors::new(true);
        assert_eq!(i.all_workspaces_label(), "All workspaces ▾");
        i.all_workspaces_open = true;
        assert_eq!(i.all_workspaces_label(), "All workspaces ▴");
        assert_eq!(i.more_entries(), ["Keyboard shortcuts", "Open browser"]);
        i.browser.action = Some(BrowserAction::Focus);
        i.browser.has_evidence = true;
        assert_eq!(
            i.more_entries(),
            [
                "Keyboard shortcuts",
                "Focus browser",
                "Disconnect browser",
                "Browser evidence"
            ]
        );
        i.browser.action = None;
        assert_eq!(i.more_entries(), ["Keyboard shortcuts", "Browser evidence"]);
        i.browser.has_evidence = false;
        assert_eq!(i.more_entries(), ["Keyboard shortcuts"]);
        assert_eq!(i.terminal_color(c), c.muted);
        i.terminal_running = true;
        assert_eq!(i.terminal_color(c), c.green);
        i.terminal_expanded = true;
        assert_eq!(i.terminal_color(c), c.blue);
        let actions = i.workspace_actions(true);
        assert_eq!(
            actions
                .iter()
                .map(|(label, _)| label.as_str())
                .collect::<Vec<_>>(),
            [
                "New workspace…",
                "Open a workspace…",
                "Add a repo to Docs and the release…",
                "Open a repo…",
                "  Show folder workspaces on the bar",
            ]
        );
        assert_eq!(actions[0].1, Outcome::NewWork);
        assert_eq!(actions[1].1, Outcome::OpenWork);
        assert_eq!(
            actions[4].1,
            Outcome::ToggleReposZone(workspace::LOCAL_GROUP.into())
        );
        assert_eq!(i.workspace_actions(false).len(), 4);
        i.repos_on_bar = true;
        assert_eq!(
            i.workspace_actions(true)[4].0,
            "✓ Show folder workspaces on the bar"
        );
    }

    pub(crate) fn draw(cx: &mut VisualTestContext) {
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        cx.run_until_parked();
    }
    pub(crate) fn click(cx: &mut VisualTestContext, selector: &'static str) {
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("missing {selector}"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        draw(cx);
    }
    struct View {
        input: Input,
        events: Rc<RefCell<Vec<Outcome>>>,
        notices: Rc<RefCell<Vec<String>>>,
        focus: gpui::FocusHandle,
    }
    impl Render for View {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let events = self.events.clone();
            let weak = cx.weak_entity();
            let notices = self.notices.clone();
            div()
                .track_focus(&self.focus)
                .on_action(move |action: &crate::app_menus::PreviewUnavailable, _, _| {
                    notices.borrow_mut().push(action.label.clone());
                })
                .child(render(
                    &self.input,
                    &self.input.browser,
                    Colors::new(true),
                    Rc::new(move |outcome, _, _| events.borrow_mut().push(outcome)),
                    Rc::new(move |change, _, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            match change.menu {
                                Menu::AllWorkspaces => {
                                    this.input.all_workspaces_open = change.open;
                                    if change.open {
                                        this.input.more_open = false;
                                    }
                                }
                                Menu::More => {
                                    this.input.more_open = change.open;
                                    if change.open {
                                        this.input.all_workspaces_open = false;
                                    }
                                }
                            }
                            cx.notify();
                        });
                    }),
                ))
        }
    }
    #[gpui::test]
    fn browser_more_entries_emit_host_actions(cx: &mut TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        cx.background_executor.allow_parking();
        cx.update(gpui_component::init);
        let mut input = input();
        input.browser.action = Some(BrowserAction::Focus);
        input.browser.has_evidence = true;
        let events = Rc::new(RefCell::new(vec![]));
        let notices = Rc::new(RefCell::new(vec![]));
        let (view, cx) = cx.add_window_view(|_, cx| View {
            input,
            events: events.clone(),
            notices: notices.clone(),
            focus: cx.focus_handle(),
        });
        cx.update(|window, cx| {
            let focus = view.read(cx).focus.clone();
            focus.focus(window, cx);
        });
        cx.simulate_resize(gpui::size(px(1400.), px(800.)));
        draw(cx);
        for selector in [
            "pstrip-more-item-1",
            "pstrip-more-item-2",
            "pstrip-more-item-3",
        ] {
            click(cx, "pstrip-more");
            click(cx, selector);
        }
        assert_eq!(
            *events.borrow(),
            [
                Outcome::Browser(BrowserAction::Focus),
                Outcome::Browser(BrowserAction::Disconnect),
                Outcome::Browser(BrowserAction::Evidence)
            ]
        );
        assert!(notices.borrow().is_empty());
    }

    #[gpui::test]
    fn overflowing_chips_scroll_without_shrinking_and_right_controls_stay_pinned(
        cx: &mut TestAppContext,
    ) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        cx.background_executor.allow_parking();
        cx.update(gpui_component::init);
        let mut input = input();
        input.workspaces = (1..=30)
            .map(|id| workspace(id, "A long workspace name", "local", id <= 5, false))
            .collect();
        input.repos_on_bar = true;
        input.ready_count = 2;
        input.parked_count = 16;
        let (_, cx) = cx.add_window_view(|_, cx| View {
            input,
            events: Rc::new(RefCell::new(vec![])),
            notices: Rc::new(RefCell::new(vec![])),
            focus: cx.focus_handle(),
        });
        cx.simulate_resize(gpui::size(px(1400.), px(800.)));
        draw(cx);
        let chip_width = cx.debug_bounds("pstrip-workspace-1").unwrap().size.width;
        let ready_width = cx.debug_bounds("pstrip-ready").unwrap().size.width;
        let last_work = cx.debug_bounds("pstrip-workspace-5").unwrap();
        let first_folder = cx.debug_bounds("pstrip-workspace-6").unwrap();
        assert_eq!(first_folder.left() - last_work.right(), px(1.));
        for width in [320., 640., 1400.] {
            cx.simulate_resize(gpui::size(px(width), px(800.)));
            draw(cx);
            let bar = cx.debug_bounds("pstrip-workspace-bar").unwrap();
            let scroll = cx.debug_bounds("pstrip-workspace-scroll").unwrap();
            let all = cx.debug_bounds("pstrip-all-workspaces").unwrap();
            let ready = cx.debug_bounds("pstrip-ready").unwrap();
            let terminal = cx.debug_bounds("pstrip-terminal").unwrap();
            let browser = cx.debug_bounds("pstrip-browser").unwrap();
            assert_eq!(
                cx.debug_bounds("pstrip-workspace-1").unwrap().size.width,
                chip_width
            );
            assert_eq!(ready.size.width, ready_width);
            assert!(scroll.right() <= all.left() && all.right() <= ready.left());
            assert!(ready.left() >= bar.left() && browser.right() <= bar.right());
            let terminal_before = terminal;
            cx.simulate_event(gpui::ScrollEvent {
                position: scroll.center(),
                delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-10000.))),
                modifiers: Default::default(),
                touch_phase: gpui::TouchPhase::Moved,
                source: gpui::ScrollSource::Pointer,
            });
            draw(cx);
            let plus = cx.debug_bounds("pstrip-new-work").unwrap();
            assert!(
                plus.left() >= scroll.left() && plus.right() <= scroll.right(),
                "at width {width}: + {plus:?}, scroll {scroll:?}, All workspaces {all:?}"
            );
            assert_eq!(cx.debug_bounds("pstrip-all-workspaces").unwrap(), all);
            assert_eq!(cx.debug_bounds("pstrip-terminal").unwrap(), terminal_before);
            assert!(cx.debug_bounds("pstrip-more").is_some());
        }
    }
    #[gpui::test]
    fn only_non_local_unconnected_machines_show_status_pills(cx: &mut TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        cx.background_executor.allow_parking();
        cx.update(gpui_component::init);
        let events = Rc::new(RefCell::new(vec![]));
        let mut input = input();
        let mut local = Machine::local();
        local.connected = false;
        input.repo_machines = vec![
            local,
            Machine {
                key: "agent:mac".into(),
                name: "Mac".into(),
                status: Some(News {
                    label: "connected".into(),
                    color: 0,
                }),
                connected: true,
                serves_phones: true,
            },
            Machine {
                key: "agent:mini".into(),
                name: "Mini".into(),
                status: Some(News {
                    label: "unreachable".into(),
                    color: 0,
                }),
                connected: false,
                serves_phones: false,
            },
            Machine {
                key: "ssh:legacy".into(),
                name: "Legacy".into(),
                status: None,
                connected: false,
                serves_phones: false,
            },
        ];
        let (_, cx) = cx.add_window_view(|_, cx| View {
            input,
            events: events.clone(),
            notices: Rc::new(RefCell::new(vec![])),
            focus: cx.focus_handle(),
        });
        cx.simulate_resize(gpui::size(px(1400.), px(800.)));
        draw(cx);
        let scroll = cx.debug_bounds("pstrip-workspace-scroll").unwrap();
        let mini = cx.debug_bounds("pstrip-machine-status-agent:mini").unwrap();
        let legacy = cx.debug_bounds("pstrip-machine-status-ssh:legacy").unwrap();
        let all = cx.debug_bounds("pstrip-all-workspaces").unwrap();
        assert!(scroll.right() <= mini.left() && legacy.right() <= all.left());
        assert!(cx.debug_bounds("pstrip-machine-status-local").is_none());
        assert!(cx.debug_bounds("pstrip-machine-status-agent:mac").is_none());
        click(cx, "pstrip-machine-status-ssh:legacy");
        assert!(events.borrow().is_empty());
        click(cx, "pstrip-machine-status-agent:mini");
        assert_eq!(*events.borrow(), [Outcome::Reconnect("agent:mini".into())]);
    }

    #[gpui::test]
    fn every_bar_control_emits_typed_outcome(cx: &mut TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        cx.background_executor.allow_parking();
        cx.update(gpui_component::init);
        let events = Rc::new(RefCell::new(vec![]));
        let mut input = input();
        input.ready_count = 3;
        input.parked_count = 2;
        input.repos_on_bar = true;
        input.workspaces[0].attention = Some(Attention {
            count: 2,
            kind: AttentionKind::NeedsYou,
            reason: "Input or approval needed".into(),
        });
        input.workspaces[0].woke = Some(WakeReason::Finished);
        input.workspaces[0].pr_news = Some(News {
            label: "#841 merged".into(),
            color: 0xa6e3a1,
        });
        input.workspaces[1].woke = Some(WakeReason::NeedsYou);
        input.workspaces[2].pr_news = Some(News {
            label: "#842 failed".into(),
            color: 0xf38ba8,
        });
        let (view, cx) = cx.add_window_view(|_, cx| View {
            input,
            events: events.clone(),
            notices: Rc::new(RefCell::new(vec![])),
            focus: cx.focus_handle(),
        });
        cx.simulate_resize(gpui::size(px(1400.), px(800.)));
        draw(cx);
        for selector in [
            "pstrip-attention-1",
            "pstrip-wake-1",
            "pstrip-pr-news-1",
            "pstrip-all-workspaces-news",
        ] {
            assert!(cx.debug_bounds(selector).is_some(), "missing {selector}");
        }
        assert!(
            cx.debug_bounds("pstrip-wake-2").is_none(),
            "active workspace hides wake reason"
        );
        for selector in [
            "pstrip-workspace-1",
            "pstrip-settings",
            "pstrip-new-work",
            "pstrip-ready",
            "pstrip-parked",
            "pstrip-terminal",
            "pstrip-browser",
        ] {
            click(cx, selector);
        }
        assert_eq!(
            *events.borrow(),
            vec![
                Outcome::SelectWorkspace(WorkspaceId::fixture(1)),
                Outcome::OpenSettings(WorkspaceId::fixture(2)),
                Outcome::NewWork,
                Outcome::OpenReady,
                Outcome::OpenParked,
                Outcome::ToggleTerminal,
                Outcome::Browser(BrowserAction::Open)
            ]
        );
        assert!(cx.debug_bounds("pstrip-more").is_some());
        click(cx, "pstrip-all-workspaces");
        assert!(cx.debug_bounds("pstrip-all-workspaces-list").is_some());
        click(cx, "pstrip-repo-1");
        assert_eq!(
            events.borrow().last(),
            Some(&Outcome::SelectWorkspace(WorkspaceId::fixture(1)))
        );
        events.borrow_mut().clear();
        view.update(cx, |v, cx| {
            v.input.browser.action = Some(BrowserAction::Focus);
            v.input.workspaces[0].attention.as_mut().unwrap().count = 0;
            v.input.workspaces[0].woke = None;
            v.input.workspaces[0].pr_news = None;
            v.input.workspaces[2].pr_news = None;
            v.input.ready_count = 0;
            v.input.parked_count = 0;
            cx.notify();
        });
        draw(cx);
        for selector in [
            "pstrip-attention-1",
            "pstrip-wake-1",
            "pstrip-pr-news-1",
            "pstrip-all-workspaces-news",
        ] {
            assert!(
                cx.debug_bounds(selector).is_none(),
                "badge should hide: {selector}"
            );
        }
        assert!(cx.debug_bounds("pstrip-ready").is_none());
        assert!(cx.debug_bounds("pstrip-parked").is_none());
        view.update(cx, |v, cx| {
            v.input.ready_news_count = 1;
            cx.notify();
        });
        draw(cx);
        assert!(
            cx.debug_bounds("pstrip-ready").is_some(),
            "news alone shows ↑0"
        );
        click(cx, "pstrip-browser");
        assert_eq!(*events.borrow(), [Outcome::Browser(BrowserAction::Focus)]);
        assert!(cx.debug_bounds("pstrip-more").is_some());
        click(cx, "pstrip-all-workspaces");
        assert!(cx.debug_bounds("pstrip-all-workspaces-list").is_some());
        click(cx, "pstrip-repo-1");
        assert_eq!(
            events.borrow().last(),
            Some(&Outcome::SelectWorkspace(WorkspaceId::fixture(1)))
        );
        events.borrow_mut().clear();
        view.update(cx, |v, cx| {
            v.input.browser.action = None;
            cx.notify();
        });
        draw(cx);
        click(cx, "pstrip-browser");
        assert!(events.borrow().is_empty());
    }
}
