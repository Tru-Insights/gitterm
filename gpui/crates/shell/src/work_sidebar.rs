//! Standalone Iced Work sidebar port. The host owns the core reducer, executes
//! its effects, refreshes workspace facts, and subscribes to `WorkSidebarOutcome`.
//! Imported catalogs grant read authority for background Work loads; actions
//! that mutate Iced state report the preview limitation. Live repo mutations
//! use the shared rules and serialized DesktopStore owner.
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
    rc::Rc,
};

use crate::pr_confirm;
mod repo;
#[cfg(test)]
pub(crate) use repo::fixture_snapshot as fixture_branch_snapshot;
#[cfg(test)]
#[path = "task_host_index_fixture.rs"]
pub(crate) mod task_host_index_fixture;
use gitterm_core::work::pr_actions::{self, ActionKind, PrActionConfirm, RowGate};
use gitterm_core::{
    chat_facts::ChildKind,
    chats,
    work::{
        state::{Pane, State},
        summary::{self, BranchStatus, Coordinator, Focus},
    },
    workspace_config::ChatWorkspaceEdit,
};
use gpui::{Entity, EventEmitter, Subscription, Window, div, prelude::*, px, rgb};
use gpui_component::{
    Disableable, Sizable, StyledExt,
    button::{Button, ButtonVariants},
    input::{Input, InputEvent, InputState},
};

pub(crate) enum ChatWorkspaceSave {
    Make {
        root: String,
        name: String,
        parent: PathBuf,
    },
    Add {
        root: String,
        target: gitterm_core::workspace_config::WorkspaceTarget,
    },
}

// The historical reducer and descriptor-budget fixtures supply their own rows.
// The live sidebar gets measured rows through its Repo subscription.
#[cfg(test)]
fn fixture_refresh_completion(
    plan: gitterm_core::work::state::RefreshPlan,
    runtime: std::io::Result<std::sync::Arc<tokio::runtime::Runtime>>,
) -> gitterm_core::work::state::RefreshOutcome {
    let mut branches = plan.previous;
    let errors = match runtime {
        Ok(_) => {
            for branch in &mut branches {
                branch.owned.gone = !branch.owned.checkout.is_dir();
            }
            Vec::new()
        }
        Err(error) => vec![format!("Work refresh runtime: {error}")],
    };
    gitterm_core::work::state::RefreshOutcome {
        mode: plan.mode,
        branches,
        errors,
        git_runs: 0,
        skipped_unchanged: 0,
        took: std::time::Duration::ZERO,
    }
}

// One driver and one executing round across the window's retained sidebars.
// Waiting plans stay in each sidebar's slot, so a newer request replaces them.
#[cfg(test)]
#[derive(Clone)]
struct WorkRefreshExecutor {
    runtime: std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<tokio::runtime::Runtime>>>>,
    permit: std::sync::Arc<tokio::sync::Semaphore>,
}
#[cfg(test)]
impl Default for WorkRefreshExecutor {
    fn default() -> Self {
        Self {
            runtime: Default::default(),
            permit: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
        }
    }
}
#[cfg(test)]
impl gpui::Global for WorkRefreshExecutor {}
#[cfg(test)]
impl WorkRefreshExecutor {
    fn runtime(&self) -> std::io::Result<std::sync::Arc<tokio::runtime::Runtime>> {
        let mut runtime = crate::lock(&self.runtime, "Acquire Work refresh runtime")
            .map_err(std::io::Error::other)?;
        if runtime.is_none() {
            *runtime = Some(std::sync::Arc::new(
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .enable_all()
                    .build()?,
            ));
        }
        Ok(runtime.as_ref().expect("Work runtime initialized").clone())
    }
}
#[cfg(test)]
struct PendingRefresh {
    stamp: gitterm_core::work::state::Stamp,
    plan: gitterm_core::work::state::RefreshPlan,
    visible: bool,
}

/// Read authority comes from the owner's resolved Iced catalog. Sample views
/// and tests without an imported catalog never consult the user's config.
#[derive(Clone)]
pub(crate) struct IcedWorkSource {
    pub config: PathBuf,
    pub workspaces: std::sync::Arc<[gitterm_core::workspace_config::WorkspaceConfig]>,
    pub repos: std::sync::Arc<[gitterm_core::workspace_config::RepoConfig]>,
    pub owner: gpui::WeakEntity<crate::WorkspaceOwner>,
}
impl gpui::Global for IcedWorkSource {}
impl IcedWorkSource {
    fn saved<'a>(
        &self,
        token: u64,
        cx: &'a gpui::App,
    ) -> Option<&'a gitterm_core::workspace_config::WorkspaceConfig> {
        let owner = self.owner.upgrade()?;
        let owner = owner.read(cx);
        owner.iced_workspace(owner.resolve_workspace_token(token)?)
    }
}

/// Workspace/repository facts unavailable from the read-only Work reducer.
/// Paths are the same canonical repo paths supplied to the core summary.
#[derive(Clone, Debug)]
pub struct WorkspaceFacts {
    pub id: u64,
    pub name: String,
    pub dir: PathBuf,
    pub home: PathBuf,
    pub local: bool,
    pub repos: Vec<RepoFacts>,
    pub removed: Vec<PathBuf>,
    pub auto_added: Vec<PathBuf>,
    pub open_chats: HashSet<String>,
    pub owned_chats: Vec<String>,
    pub chat_owners: HashMap<String, String>,
    pub selected_checkout: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct RepoFacts {
    pub dir: PathBuf,
    pub local: bool,
    pub run_command: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkSidebarOutcome {
    OpenChat {
        workspace: u64,
        chat: String,
    },
    Focus {
        workspace: u64,
        focus: Focus,
    },
    AddRepo,
    Rename {
        workspace: u64,
        name: String,
    },
    /// A listed repo is removed; an unlisted touched repo is hidden.
    RemoveRepo {
        workspace: u64,
        repo: PathBuf,
    },
    UndoAutoRepo {
        workspace: u64,
        repos: Vec<PathBuf>,
    },
    EditRunCommand {
        repo: PathBuf,
        command: Option<String>,
    },
    DismissAutoRepos {
        workspace: u64,
    },
    RunRepoCommand {
        repo: PathBuf,
    },
    OpenReview {
        checkout: PathBuf,
        vs_base: bool,
    },
    OpenEditor {
        dir: PathBuf,
    },
    GoToChatOwner {
        chat: String,
    },
    MakeWorkspace {
        chat: String,
    },
    Refresh {
        workspace: u64,
    },
    OpenFind,
    IndexOlderChats,
    OpenDocument {
        workspace: u64,
        path: PathBuf,
    },
    OpenTask {
        task: String,
    },
    OpenUrl {
        url: String,
    },
    /// A PR or issue in the embedded Page, in its owner's or workspace's login
    /// store (Iced `Pr(OpenInViewer)`, `Issue(Open)`), not the OS browser.
    OpenPage {
        url: String,
        store: gitterm_core::page_store::PageStore,
    },
    /// The skills · MCPs · hooks line opens the Agent sidebar.
    OpenAgentConfig {
        workspace: u64,
    },
}

impl WorkSidebarOutcome {
    fn is_repo_edit(&self) -> bool {
        matches!(
            self,
            Self::AddRepo
                | Self::Rename { .. }
                | Self::RemoveRepo { .. }
                | Self::UndoAutoRepo { .. }
                | Self::EditRunCommand { .. }
                | Self::DismissAutoRepos { .. }
                | Self::MakeWorkspace { .. }
        )
    }
    pub fn preview_error(&self) -> Option<String> {
        let action = match self {
            Self::AddRepo => "Add repo",
            Self::Rename { .. } => "✎",
            Self::RemoveRepo { .. } => "Remove repo",
            Self::UndoAutoRepo { .. } => "Undo auto-added repos",
            Self::EditRunCommand { .. } => "Save run command",
            Self::DismissAutoRepos { .. } => "Dismiss auto-added repos",
            Self::MakeWorkspace { .. } => "Make workspace",
            // RunRepoCommand and OpenTask are carried out by the shell (as in
            // Iced), so a "not available" banner here would contradict them.
            _ => return None,
        };
        Some(format!("{action} · not available in preview"))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Fold {
    Repo(PathBuf),
    Pr(String),
    Done(String),
    Branch(PathBuf),
    Chat(String),
    Focus,
    Older,
    Also,
    Documents,
    AllDocuments,
    Document(String),
    Copies(String),
    Issues(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Action {
    Emit(WorkSidebarOutcome),
    Toggle(Fold),
    Edit(PathBuf),
    Rename,
    DismissAuto,
    Preview(String),
    /// Iced `Pr(ActionOpen)`: Approve, Merge and Ready for review open a
    /// confirmation panel first.
    Confirm(gitterm_core::merge_plan::PrKey, ActionKind),
    ReviewPr(gitterm_core::merge_plan::PrKey),
    LocalPr(pr_actions::LocalControl),
    /// Iced's disabled Approve/Merge (checks gate, draft): a click does nothing.
    Inert,
}

#[derive(Clone, Debug)]
struct Control {
    label: String,
    action: Action,
}

pub(crate) use gitterm_core::work::pr_watch::PullRequestGroup;

#[derive(Clone, Default)]
struct Row {
    label: String,
    small: bool,
    pr_number: Option<(u64, usize)>,
    pr_link: Option<Action>,
    repo_prefix: Option<String>,
    badges: Vec<String>,
    age: Option<String>,
    details: Vec<String>,
    action: Option<Action>,
    run: Option<Control>,
    controls: Vec<Control>,
    detail_controls: Vec<Control>,
    detail_rows: Vec<Row>,
    fold: Option<Fold>,
    expanded: bool,
    selected: bool,
    quiet: bool,
    heading: bool,
    indent: bool,
    editor: Option<PathBuf>,
    chat: bool,
}

impl Row {
    fn text(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            ..Self::default()
        }
    }

    fn control(&mut self, label: impl Into<String>, action: Action) {
        self.controls.push(Control {
            label: label.into(),
            action,
        });
    }
}

#[derive(Clone, PartialEq)]
pub(crate) struct MirrorWorkers {
    pub machine: String,
    pub rows: Option<crate::remote_workspaces::WorkerRows>,
    pub unavailable: Option<&'static str>,
}

const PR_STALE: &str = "Pull request state is stale. Start or reconnect the GitTerm agent.";

pub struct WorkSidebar {
    read_cache: std::sync::Arc<gitterm_core::file_read_cache::ReadCache>,
    scroll: gpui::ScrollHandle,
    pub(crate) editor_name: String,
    workspace: WorkspaceFacts,
    /// Shared reducer; blocking reads run through the read-only data adapter.
    state: Rc<RefCell<State>>,
    open: HashSet<Fold>,
    dismissed_auto: Vec<PathBuf>,
    editing: Option<(PathBuf, Entity<InputState>)>,
    renaming: Option<Entity<InputState>>,
    rename_subscription: Option<Subscription>,
    edit_subscription: Option<Subscription>,
    tasks: Vec<gitterm_core::tasks::TaskRecord>,
    tasks_revision: u64,
    mirror_workers: Option<MirrorWorkers>,
    running_task_ids: HashSet<String>,
    running_chats: Vec<(PathBuf, Option<String>)>,
    repo_recency: Vec<(PathBuf, std::time::SystemTime)>,
    source: Option<IcedWorkSource>,
    pull_requests: Vec<PullRequestGroup>,
    previous_data: Option<crate::data::IcedWorkData>,
    pr_plans: HashMap<String, gitterm_core::merge_plan::MergePlan>,
    pr_accounts: BTreeMap<String, String>,
    pr_revision: Option<u64>,
    prs_offline: bool,
    pr_error: Option<String>,
    preview_service_notice: bool,
    issues: gitterm_core::issues::IssueTitlesFile,
    collapsed_issue_groups: Vec<gitterm_core::issues::IssueGroup>,
    loading: bool,
    loaded_at: Option<std::time::Instant>,
    catalog_generation: u64,
    focus: Focus,
    focus_loaded: bool,
    error: Option<String>,
    /// The checkout whose review is shown, as Iced's `open_review_checkout`.
    review_checkout: Option<PathBuf>,
    agent_line: Option<String>,
    work_status: gitterm_core::remote::protocol::v6::WorkNotesStatus,
    work_unavailable: bool,
    work_claims: bool,
    work_watch: Option<crate::work_client::Watch>,
    documents_scope: Option<String>,
    documents: Option<crate::work_client::DocumentList>,
    documents_running: crate::work_client::RunningCounts,
    documents_notice: Option<String>,
    work_pr_updates: Option<gpui::Task<()>>,
    work_updates: Option<gpui::Task<()>>,
    find_watch: Option<gpui::Task<()>>,
    find_scope: Option<(crate::folder_picker::Machine, String)>,
    find_rows: Option<std::sync::Arc<Vec<gitterm_core::chats::ChatIndexEntry>>>,
    find_dirty: bool,
    find_error: Option<String>,
    confirm: Option<PrActionConfirm>,
    live_guard: Option<Result<gitterm_core::work::pr_live::Guard, String>>,
    /// The open panel's focus, for Escape.
    confirm_focus: Option<gpui::FocusHandle>,
    /// gh's active login, as Iced reads it with each PR poll (`gh api user`,
    /// core `prs::login_of`). A failed read keeps the last good value.
    active_login: Option<String>,
    repo_visible: bool,
    folder_observation: Option<(PathBuf, bool)>,
    repo_watch: Option<(repo::Interest, repo::Watch, gpui::Task<()>)>,
    repo_scope_generation: Option<u64>,
    repo_snapshot_received: bool,
    repo_review_cursor: Option<gitterm_core::remote::protocol::v6::RepoCursor>,
    repo_error: Option<String>,
    #[cfg(test)]
    refresh_running: bool,
    #[cfg(test)]
    refresh_pending: std::sync::Arc<std::sync::Mutex<Option<PendingRefresh>>>,
    #[cfg(test)]
    refresh_probe: Option<std::sync::Arc<tests::RefreshProbe>>,
}

#[cfg(test)]
thread_local! {
    pub(crate) static WORK_UPDATES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl WorkSidebar {
    #[cfg(test)]
    pub(crate) fn test_catalog_generation(&self) -> u64 {
        self.catalog_generation
    }

    #[cfg(test)]
    pub(crate) fn workspace_label_and_locality(&self) -> (&str, bool) {
        (&self.workspace.name, self.workspace.local)
    }

    /// Iced `overview_review_target`: prefer the Work row's owner and chosen base.
    pub(crate) fn review_target(
        &self,
        checkout: &std::path::Path,
    ) -> Option<gitterm_core::review::model::ReviewTarget> {
        let state = self.state.borrow();
        let row = state
            .pane(self.workspace.id)?
            .branches
            .iter()
            .find(|row| row.owned.checkout == checkout && !row.owned.gone)?;
        Some(gitterm_core::review::model::ReviewTarget {
            checkout: checkout.to_path_buf(),
            repo: summary::folder_name(&row.owned.repo),
            branch: row
                .owned
                .branch
                .clone()
                .unwrap_or_else(|| "(detached)".into()),
            owner: row.owner_label(),
            base: row.base.clone(),
        })
    }

    /// Iced `page_navigation_context`'s routes: mapped GitHub owners, and the
    /// Linear workspaces of cached issues.
    pub(crate) fn page_routes(&self) -> crate::content::window::PageRoutes {
        crate::content::window::PageRoutes {
            github_accounts: self.pr_accounts.clone(),
            linear_workspaces: self
                .issues
                .issues
                .values()
                .filter_map(|issue| {
                    issue.workspace.clone().or_else(|| {
                        issue
                            .url
                            .as_deref()
                            .and_then(gitterm_core::issues::workspace_from_issue_url)
                    })
                })
                .collect(),
        }
    }
    pub fn new(workspace: WorkspaceFacts, state: Rc<RefCell<State>>) -> Self {
        Self {
            read_cache: Default::default(),
            scroll: Default::default(),
            editor_name: "VS Code".into(),
            workspace,
            state,
            open: HashSet::new(),
            dismissed_auto: vec![],
            editing: None,
            renaming: None,
            rename_subscription: None,
            edit_subscription: None,
            tasks: vec![],
            tasks_revision: 0,
            mirror_workers: None,
            running_task_ids: HashSet::new(),
            running_chats: vec![],
            repo_recency: vec![],
            source: None,
            pull_requests: vec![],
            previous_data: None,
            pr_plans: HashMap::new(),
            pr_accounts: BTreeMap::new(),
            pr_revision: None,
            prs_offline: false,
            pr_error: None,
            preview_service_notice: false,
            issues: Default::default(),
            collapsed_issue_groups: vec![],
            loading: false,
            loaded_at: None,
            catalog_generation: 0,
            focus: Default::default(),
            focus_loaded: false,
            error: None,
            review_checkout: None,
            agent_line: None,
            work_status: Default::default(),
            work_unavailable: false,
            work_claims: false,
            work_watch: None,
            documents_scope: None,
            documents: None,
            documents_running: Default::default(),
            documents_notice: None,
            work_pr_updates: None,
            work_updates: None,
            find_watch: None,
            find_scope: None,
            find_rows: None,
            find_dirty: false,
            find_error: None,
            confirm: None,
            live_guard: None,
            confirm_focus: None,
            active_login: None,
            repo_visible: false,
            folder_observation: None,
            repo_watch: None,
            repo_scope_generation: None,
            repo_snapshot_received: false,
            repo_review_cursor: None,
            repo_error: None,
            #[cfg(test)]
            refresh_running: false,
            #[cfg(test)]
            refresh_pending: Default::default(),
            #[cfg(test)]
            refresh_probe: None,
        }
    }

    pub fn set_agent_line(&mut self, line: Option<String>, cx: &mut Context<Self>) {
        if self.agent_line != line {
            self.agent_line = line;
            cx.notify();
        }
    }

    pub fn review_checkout(&self) -> Option<&std::path::Path> {
        self.review_checkout.as_deref()
    }

    pub fn set_review_checkout(&mut self, checkout: Option<PathBuf>, cx: &mut Context<Self>) {
        if self.review_checkout != checkout {
            self.review_checkout = checkout;
            cx.notify();
        }
    }

    pub fn has_loaded(&self) -> bool {
        self.loaded_at.is_some()
    }

    #[cfg(test)]
    pub(crate) fn initial_load_complete(&self) -> bool {
        self.has_loaded() && !self.loading
    }

    /// Iced's chat index as last read for this workspace (empty until loaded).
    pub fn indexed_chats(&self) -> &[gitterm_core::chats::ChatIndexEntry] {
        self.previous_data
            .as_ref()
            .map_or(&[], |data| data.indexed_chats.as_slice())
    }

    pub fn tasks(&self) -> &[gitterm_core::tasks::TaskRecord] {
        &self.tasks
    }

    pub(crate) fn shell_inputs(&self) -> (u64, bool) {
        (self.tasks_revision, self.confirm_open())
    }

    /// Distinct live repo roots in Iced's newest-chat order, with exact activity
    /// times. Available after the background Work load; shortcut wiring is host-owned.
    pub fn repo_recency(&self) -> &[(PathBuf, std::time::SystemTime)] {
        &self.repo_recency
    }

    fn work_keys(&self) -> Vec<String> {
        self.state
            .borrow()
            .pane(self.workspace.id)
            .map(|pane| {
                let mut keys: Vec<_> = pane.summary.issue_keys.iter().take(512).cloned().collect();
                keys.sort_unstable();
                keys.dedup();
                keys
            })
            .unwrap_or_default()
    }

    fn send_work_interest(&self) {
        if let Some(watch) = &self.work_watch {
            watch.set_interest(self.work_keys());
        }
    }

    fn set_work_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        self.repo_visible = visible;
        self.sync_repo_watch(cx);
        self.sync_work_find(cx);
        if !visible {
            self.folder_observation = None;
            self.work_pr_updates = None;
            self.work_watch = None;
            self.work_updates = None;
            self.work_status = Default::default();
            self.work_unavailable = false;
            self.issues.issues.clear();
            return;
        }
        if self.sync_live_prs(cx) {
            cx.notify();
        }
        if let Some(live) = cx.try_global::<crate::pr_live::LivePrs>() {
            let mut changes = live.saved_facts_changes();
            self.work_pr_updates = Some(cx.spawn(async move |view, cx| {
                loop {
                    if matches!(
                        changes.recv().await,
                        Err(tokio::sync::broadcast::error::RecvError::Closed)
                    ) {
                        break;
                    }
                    if view
                        .update(cx, |view, cx| {
                            if view.sync_live_prs(cx) {
                                cx.notify();
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }));
        }
        if !self.has_loaded() || self.folder_observation.is_none() {
            self.load(true, cx);
        }
        let workspace_uid = self.documents_workspace_uid(cx);
        if self.documents_scope != workspace_uid {
            self.documents = None;
            self.documents_running.clear();
            self.documents_notice = None;
            self.documents_scope.clone_from(&workspace_uid);
        }
        if let Some((watch, mut updates)) = cx
            .try_global::<crate::stage4_live::Stage4Live>()
            .and_then(|live| live.watch_work(self.work_keys(), workspace_uid))
        {
            self.work_watch = Some(watch);
            self.work_updates = Some(cx.spawn(async move |view, cx| {
                while let Some(update) = updates.recv().await {
                    if view
                        .update(cx, |view, cx| {
                            if view.apply_work(update) {
                                cx.notify();
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }));
        }
    }

    fn documents_workspace_uid(&self, cx: &gpui::App) -> Option<String> {
        if !self.workspace.local {
            return None;
        }
        self.source
            .as_ref()?
            .saved(self.workspace.id, cx)?
            .workspace_uid
            .clone()
    }

    pub(crate) fn sync_work_find(&mut self, cx: &mut Context<Self>) {
        use crate::find_sidebar::{agent, search};
        use gitterm_core::remote::config::WorkspaceLocationConfig;
        let target = self
            .repo_visible
            .then(|| {
                let source = self.source.as_ref()?;
                let saved = source.saved(self.workspace.id, cx)?;
                let owner = source.owner.upgrade()?;
                let executor = owner.read(cx).repo_executor()?;
                let (machine, uid) = match saved.location.as_ref() {
                    Some(WorkspaceLocationConfig::RemoteAgent {
                        remote_id,
                        workspace_id,
                        ..
                    }) => (Some(remote_id.clone()), workspace_id.clone()),
                    _ => (None, saved.workspace_uid.clone()?),
                };
                Some((executor, (machine, uid)))
            })
            .flatten();
        let Some((executor, (machine, uid))) = target else {
            self.find_watch = None;
            return;
        };
        let key = (machine.clone(), uid.clone());
        if self.find_scope.as_ref() != Some(&key) {
            self.find_scope = Some(key);
            self.find_rows = None;
            self.find_watch = None;
        }
        if self.find_watch.is_some() {
            return;
        }
        let backend = match search::backend(cx, &machine) {
            Ok(backend) => backend,
            Err(error) => {
                self.find_error = Some(error);
                return;
            }
        };
        let scope = agent::workspace_scope(uid);
        let watcher = backend.clone();
        let watch_scope = scope.clone();
        let (watch, mut updates) = agent::stream(executor.handle(), move || {
            agent::watch(watcher.clone(), watch_scope.clone())
        });
        let mut last = self.find_rows.clone();
        self.find_watch = Some(cx.spawn(async move |view, cx| {
            let _watch = watch;
            while let Some(update) = updates.recv().await {
                let result = if let Err(error) = update {
                    Err(error)
                } else {
                    let backend = backend.clone();
                    let scope = scope.clone();
                    let previous = last.clone();
                    let mut job = agent::Job(executor.spawn(async move {
                        let result = agent::query(
                            &backend,
                            gitterm_core::remote::protocol::v6::FindQueryRequest {
                                scope: Some(scope),
                                page_size: agent::PAGE_SIZE,
                                ..Default::default()
                            },
                            usize::MAX,
                        )
                        .await?;
                        tokio::task::spawn_blocking(move || {
                            let rows: Vec<_> =
                                result.rows.into_iter().map(|row| row.chat).collect();
                            (previous.as_deref() != Some(&rows)).then(|| std::sync::Arc::new(rows))
                        })
                        .await
                        .map_err(|_| {
                            Box::new(gitterm_core::remote::repo::Status::internal(
                                "Work chat projection stopped",
                            ))
                        })
                    }));
                    match (&mut job.0).await {
                        Ok(Ok(rows)) => Ok(rows),
                        Ok(Err(error))
                            if error.code() == gitterm_core::remote::repo::Code::Aborted =>
                        {
                            continue;
                        }
                        Ok(Err(error)) => Err(gitterm_core::remote::repo::message(*error)),
                        Err(_) => break,
                    }
                };
                if let Ok(Some(rows)) = &result {
                    last = Some(rows.clone());
                }
                if view
                    .update(cx, |view, cx| match result {
                        Ok(rows) => {
                            if view.find_error.take().is_some() {
                                cx.notify();
                            }
                            if let Some(rows) = rows {
                                view.find_rows = Some(rows);
                                if view.loading {
                                    view.find_dirty = true;
                                } else {
                                    view.load(true, cx);
                                }
                            }
                        }
                        Err(error) => {
                            let message = format!("Work chats are stale · {error}");
                            if view.find_error.as_ref() != Some(&message) {
                                view.find_error = Some(message);
                                cx.notify();
                            }
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
    }

    #[cfg(test)]
    pub(crate) fn has_branch_feed(&self) -> bool {
        self.repo_watch.is_some()
    }

    #[cfg(test)]
    pub(crate) fn accept_fixture_summary(
        &mut self,
        summary: summary::WorkSummary,
        cx: &mut Context<Self>,
    ) {
        use gitterm_core::work::state::{Effect, Inputs, Intent, Source};
        use std::time::{Instant, SystemTime};
        let id = self.workspace.id;
        let mut state = self.state.borrow_mut();
        if state.inputs(id).is_none() {
            state.reduce(Intent::SetInputs(Inputs {
                workspace: id,
                source: Source::Folder(self.workspace.dir.clone()),
                tasks: vec![],
                focus: Default::default(),
            }));
        }
        let effects = state.reduce(Intent::IndexChanged {
            visible: Some(id),
            wall_time: SystemTime::now(),
        });
        let stamp = effects
            .into_iter()
            .find_map(|effect| {
                if let Effect::BuildSummary { stamp, .. } = effect {
                    Some(stamp)
                } else {
                    None
                }
            })
            .unwrap();
        state.reduce(Intent::SummaryFinished {
            stamp,
            result: Box::new(Ok(summary)),
            now: Instant::now(),
            visible: false,
        });
        drop(state);
        self.sync_repo_watch(cx);
    }

    #[cfg(test)]
    pub(crate) fn fixture_branch_edits(&self) -> Option<u64> {
        self.state
            .borrow()
            .pane(self.workspace.id)?
            .branches
            .first()
            .map(|row| row.owned.edits)
    }

    #[cfg(test)]
    pub(crate) fn fixture_branch_count(&self) -> usize {
        self.state
            .borrow()
            .pane(self.workspace.id)
            .map_or(0, |pane| pane.branches.len())
    }

    #[cfg(test)]
    pub(crate) fn fixture_has_branch_snapshot(&self) -> bool {
        self.repo_snapshot_received
    }

    #[cfg(test)]
    pub(crate) fn fixture_branch_generation(&self) -> Option<u64> {
        self.repo_watch.as_ref()?;
        self.repo_scope_generation
    }

    fn sync_repo_watch(&mut self, cx: &mut Context<Self>) {
        if !self.repo_visible || crate::safe_mode::active(cx) {
            self.repo_watch = None;
            self.repo_scope_generation = None;
            return;
        }
        let Some(source) = &self.source else { return };
        let Some(owner) = source.owner.upgrade() else {
            return;
        };
        let owner = owner.read(cx);
        let generation = owner.repo_scope_generation;
        let scope_changed = self.repo_scope_generation.replace(generation) != Some(generation);
        let Some(workspace) = owner.resolve_workspace_token(self.workspace.id) else {
            return;
        };
        let Some(executor) = owner.repo_executor() else {
            return;
        };
        let mut interest = {
            let states = self.state.borrow();
            let Some(pane) = states.pane(self.workspace.id) else {
                return;
            };
            repo::Interest {
                candidates: pane.summary.candidates.clone(),
                keys: pane.summary.issue_keys.clone(),
                repos: if self.workspace.local {
                    pane.summary.key_repos.clone()
                } else {
                    self.workspace
                        .repos
                        .iter()
                        .map(|repo| repo.dir.clone())
                        .collect()
                },
                remote: !self.workspace.local,
            }
        };
        interest
            .candidates
            .sort_unstable_by(|a, b| a.checkout.cmp(&b.checkout));
        interest.keys.sort_unstable();
        interest.keys.dedup();
        interest.repos.sort_unstable();
        interest.repos.dedup();
        if let Some((old, _, _)) = self.repo_watch.as_mut()
            && !scope_changed
            && old.same_demand(&interest)
        {
            if self.state.borrow_mut().apply_repo_activity(
                self.workspace.id,
                old.candidates
                    .iter()
                    .zip(&interest.candidates)
                    .filter_map(|(old, new)| (old != new).then_some(new)),
            ) {
                cx.notify();
            }
            *old = interest;
            return;
        }
        self.repo_watch = None;
        self.repo_snapshot_received = false;
        self.repo_review_cursor = None;
        let scope = match owner.repo_scope(workspace, cx) {
            Ok(scope) => scope,
            Err(error) => {
                self.repo_error = Some(error);
                cx.notify();
                return;
            }
        };
        let (watch, mut updates) = repo::Watch::start(executor.handle(), scope, interest.clone());
        let task = cx.spawn(async move |view, cx| {
            while let Some(update) = updates.recv().await {
                if view
                    .update(cx, |view, cx| {
                        let changed = match update {
                            repo::Update::Rows {
                                snapshot,
                                cursor,
                                mut rows,
                            } => {
                                view.repo_review_cursor = cursor;
                                let first = snapshot && !view.repo_snapshot_received;
                                view.repo_snapshot_received |= snapshot;
                                if let Some((interest, _, _)) = &view.repo_watch {
                                    interest.apply_activity(&mut rows);
                                }
                                let recovered = view.repo_error.take().is_some();
                                view.state.borrow_mut().apply_repo_rows(
                                    view.workspace.id,
                                    snapshot,
                                    rows,
                                ) || recovered
                                    || first
                            }
                            repo::Update::Unavailable(error) => {
                                let error = format!("Branch data is stale · {error}");
                                if view.repo_error.as_ref() == Some(&error) {
                                    return;
                                }
                                view.repo_error = Some(error);
                                true
                            }
                        };
                        if changed {
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        self.repo_watch = Some((interest, watch, task));
    }

    fn apply_work(&mut self, update: crate::work_client::Update) -> bool {
        #[cfg(test)]
        WORK_UPDATES.set(WORK_UPDATES.get() + 1);
        use crate::work_client::Update;
        let prior = self.notes_line().map(str::to_owned);
        let prior_notice = self.documents_notice.clone();
        let issues_changed = match update {
            Update::Snapshot(notes, issues, documents_follow) => {
                if !documents_follow && self.documents_scope.is_some() {
                    self.documents_notice = Some("Work documents need an updated agent.".into());
                }
                self.work_status = notes;
                self.work_unavailable = false;
                let changed = self.issues.issues != issues;
                self.issues.issues = issues;
                changed
            }
            Update::Notes(notes) => {
                self.work_status = notes;
                false
            }
            Update::Issue(key, issue) => {
                let changed = self.issues.issues.get(&key) != Some(&issue);
                self.issues.issues.insert(key, issue);
                changed
            }
            Update::Applied(keys) => {
                self.issues
                    .issues
                    .retain(|key, _| keys.binary_search(key).is_ok());
                false
            }
            Update::Documents(documents, running, notice) => {
                let changed = documents
                    .as_ref()
                    .is_some_and(|rows| self.documents.as_ref() != Some(rows));
                if let Some(documents) = documents {
                    self.documents = Some(documents);
                }
                let running_changed = running
                    .as_ref()
                    .is_some_and(|rows| &self.documents_running != rows);
                if let Some(running) = running {
                    self.documents_running = running;
                }
                self.documents_notice = notice;
                changed || running_changed
            }
            Update::Unavailable => {
                self.work_unavailable = true;
                if self.documents_scope.is_some() {
                    self.documents_notice = Some(
                        "Work documents are stale while this Mac’s agent is unavailable.".into(),
                    );
                }
                false
            }
        };
        issues_changed
            || prior.as_deref() != self.notes_line()
            || prior_notice != self.documents_notice
    }

    fn notes_line(&self) -> Option<&str> {
        if self.work_unavailable {
            return Some("Work is unavailable. Start or update this Mac’s agent.");
        }
        let notes = &self.work_status;
        let root = std::path::Path::new(&notes.root);
        if self.workspace.local
            && !notes.root.is_empty()
            && self.workspace.dir != root
            && self.workspace.dir.starts_with(root)
            && gitterm_core::work::catalog::is_work(&self.workspace.owned_chats, self.work_claims)
        {
            if !notes.text.is_empty() {
                return Some(&notes.text);
            }
            if !notes.error.is_empty() {
                return Some(&notes.error);
            }
        }
        (!notes.issue_error.is_empty()).then_some(notes.issue_error.as_str())
    }

    #[cfg(test)]
    pub(crate) fn poll(&mut self, visible: bool, now: std::time::Instant, cx: &mut Context<Self>) {
        use gitterm_core::work::state::{Effect, Intent};
        if crate::safe_mode::active(cx) || self.loading {
            return;
        }
        #[cfg(not(test))]
        if !visible {
            return;
        }
        if !self.workspace.local {
            if visible && self.state.borrow().pane(self.workspace.id).is_none() {
                self.load_refresh(false, cx);
            }
            return;
        }
        if visible && self.sync_live_prs(cx) {
            cx.notify();
        }
        if visible && self.state.borrow().pane(self.workspace.id).is_none() {
            self.load(false, cx);
            return;
        }
        let effects = self.state.borrow_mut().reduce(Intent::Poll {
            workspace: self.workspace.id,
            visible,
            now,
            wall_time: std::time::SystemTime::now(),
        });
        for effect in effects {
            match effect {
                // Like Iced, periodic rounds refresh branches, not the index,
                // repo discovery or documents (which have their own triggers).
                #[cfg(test)]
                Effect::Refresh { stamp, plan } => {
                    if self.repo_watch.is_some() {
                        continue;
                    }
                    self.queue_refresh(
                        PendingRefresh {
                            stamp,
                            plan,
                            visible,
                        },
                        cx,
                    );
                }
                #[cfg(not(test))]
                Effect::Refresh { .. } => {}
                Effect::BuildSummary { .. } => self.load(true, cx),
                Effect::RefreshIndex { .. } => {}
            }
        }
    }

    #[cfg(test)]
    fn queue_refresh(&mut self, request: PendingRefresh, cx: &mut Context<Self>) {
        let queued =
            if let Ok(mut pending) = crate::lock(&self.refresh_pending, "Queue Work refresh") {
                *pending = Some(request);
                true
            } else {
                false
            };
        if queued {
            self.start_refresh(cx);
        }
    }

    #[cfg(test)]
    fn start_refresh(&mut self, cx: &mut Context<Self>) {
        if self.refresh_running {
            return;
        }
        self.refresh_running = true;
        let pending = self.refresh_pending.clone();
        let executor = cx.default_global::<WorkRefreshExecutor>().clone();
        #[cfg(test)]
        let probe = self.refresh_probe.clone();
        let read = cx.background_executor().spawn(async move {
            let _permit = match executor.permit.acquire().await {
                Ok(permit) => permit,
                Err(error) => {
                    eprintln!("Schedule Work refresh: {error}");
                    return None;
                }
            };
            let request = crate::lock(&pending, "Take waiting Work refresh")
                .ok()?
                .take()?;
            let runtime = executor.runtime();
            #[cfg(test)]
            if let Some(probe) = &probe {
                probe.wait().await;
            }
            let result = fixture_refresh_completion(request.plan, runtime);
            Some((request.stamp, request.visible, result))
        });
        cx.spawn(async move |view, cx| {
            let result = read.await;
            _ = view.update(cx, |view, cx| {
                view.refresh_running = false;
                if let Some((stamp, visible, result)) = result {
                    view.state.borrow_mut().reduce(
                        gitterm_core::work::state::Intent::RefreshFinished {
                            stamp,
                            result,
                            now: std::time::Instant::now(),
                            visible,
                        },
                    );
                }
                let waiting = crate::lock(&view.refresh_pending, "Read waiting Work refresh")
                    .is_ok_and(|pending| pending.is_some());
                if waiting {
                    view.start_refresh(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn load(&mut self, force: bool, cx: &mut Context<Self>) {
        self.load_refresh(force, cx);
    }

    fn load_refresh(&mut self, force: bool, cx: &mut Context<Self>) {
        if self.source.is_none() {
            self.source = cx.try_global::<IcedWorkSource>().cloned();
        }
        self.sync_work_find(cx);
        self.work_claims = self
            .source
            .as_ref()
            .and_then(|source| source.owner.upgrade())
            .is_some_and(|owner| {
                owner.read(cx).iced_catalog().is_some_and(|catalog| {
                    owner
                        .read(cx)
                        .resolve_workspace_token(self.workspace.id)
                        .is_some_and(|id| catalog.claims.contains(&id))
                })
            });
        let Some(source) = self.source.clone() else {
            return;
        };
        let Some(saved) = source.saved(self.workspace.id, cx).cloned() else {
            let message = format!(
                "Load Iced Work {}: workspace {} is missing from the imported catalog",
                source.config.display(),
                self.workspace.id
            );
            if self.error.as_ref() != Some(&message) {
                eprintln!("{message}");
                self.error = Some(message);
            }
            return;
        };
        if self.loading
            || (!force
                && self
                    .loaded_at
                    .is_some_and(|at| at.elapsed() < gitterm_core::work::state::VISIBLE_POLL))
        {
            return;
        }
        self.loading = true;
        let id = self.workspace.id;
        let catalog_generation = self.catalog_generation;
        let focus = self.focus.clone();
        let mut requested_focus = focus.clone();
        let load_focus = !self.focus_loaded;
        let stage4 = cx.try_global::<crate::stage4_live::Stage4Live>().cloned();
        // The catalog is already loaded. Never display an invented Repos 0
        // while the much larger transcript/Git load is pending.
        self.workspace.local = !saved.is_legacy_remote()
            && !matches!(
                saved.location,
                Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent { .. })
            );
        self.workspace.home = saved.home_dir().into();
        self.workspace.dir = saved.dir.clone().into();
        self.workspace.owned_chats = saved.chats.clone();
        self.workspace.open_chats = saved
            .tabs
            .iter()
            .filter_map(|t| t.chat_session_id.clone())
            .collect();
        if self.previous_data.is_none() {
            self.workspace.repos = saved
            .repos
            .iter()
            .map(|dir| RepoFacts {
                dir: dir.into(),
                local: self.workspace.local,
                run_command: source
                    .repos
                    .iter()
                    .find(|r| r.dir == *dir && !matches!(r.location, Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent { .. })))
                    .and_then(|r| r.run_command.clone()),
            })
            .collect();
        }
        let config = source.config.clone();
        let tasks = crate::data::TaskSource::resolve(&source.config, cx);
        let facts_source = crate::workspace_config::ChatFactsSource::resolve(cx);
        let facts_unavailable = matches!(
            facts_source,
            crate::workspace_config::ChatFactsSource::Preview
        );
        let previous = self.previous_data.clone();
        let find_rows = self.find_rows.clone();
        let desktop = cx
            .try_global::<crate::workspace_config::LiveWorkspaces>()
            .cloned();
        let desktop_read = desktop.as_ref().map(|owner| owner.0.clone());
        let repo_keys = desktop_read.as_ref().and_then(|store| store.repo_keys());
        let preview_projection = desktop
            .is_none()
            .then(|| {
                source
                    .owner
                    .upgrade()
                    .and_then(|owner| owner.read(cx).iced_catalog().cloned())
            })
            .flatten();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let cache = self.read_cache.clone();
        #[cfg(test)]
        let remote = if !self.workspace.local {
            source
                .owner
                .upgrade()
                .map(|owner| {
                    owner.read(cx).resolve_workspace_token(id).map_or(
                        Err("Workspace is no longer in the saved catalog".into()),
                        |id| owner.read(cx).remote_source(id, cx),
                    )
                })
                .transpose()
        } else {
            Ok(None)
        };
        let workspace_path = PathBuf::from(&saved.dir);
        let folder_observation = self
            .folder_observation
            .as_ref()
            .filter(|(dir, _)| dir == &workspace_path)
            .map(|(_, missing)| *missing);
        let folder_query =
            (self.repo_visible && folder_observation.is_none() && !saved.chats.is_empty())
                .then(|| crate::content::client::FolderQuery::for_app(cx));
        let (folder_tx, folder_rx) = tokio::sync::oneshot::channel();
        let job = cx.background_executor().spawn(async move {
            if !crate::work_focus::local(&saved) {
                #[cfg(test)]
                let result = remote.map_err(anyhow::Error::msg).and_then(|remote| {
                    crate::data::IcedWorkData::read_remote(id, &saved, remote.flatten().as_ref())
                });
                #[cfg(not(test))]
                let result = crate::data::IcedWorkData::read_remote(id, &saved);
                _ = sender.send((result, Default::default(), Default::default(), focus));
                return;
            }
            let workspace_missing = if let Some(query) = folder_query {
                let listed = find_rows.as_deref().is_some_and(|rows| {
                    rows.iter()
                        .any(|row| row.cwd == workspace_path && !row.dead_cwd)
                });
                let missing = if listed {
                    false
                } else if let Ok(query) = query {
                    query
                        .read(vec![workspace_path.clone()], None)
                        .await
                        .ok()
                        .and_then(|mut rows| rows.remove(&workspace_path))
                        .is_some_and(|fact| {
                            fact.is_directory == Some(false) && fact.canonical_path.is_none()
                        })
                } else {
                    false
                };
                _ = folder_tx.send(Some((workspace_path, missing)));
                missing
            } else {
                _ = folder_tx.send(None);
                folder_observation.unwrap_or(false)
            };
            cache.scope(|| {
                let focus = if load_focus && saved.chats.is_empty() {
                    match &stage4 {
                        Some(live) => {
                            crate::work_focus::shard_focus(live, saved.workspace_uid.as_deref())
                        }
                        None => crate::work_focus::load_focus(
                            &source.config,
                            std::path::Path::new(&saved.dir),
                        ),
                    }
                } else {
                    focus
                };
                let plans: HashMap<String, gitterm_core::merge_plan::MergePlan> = HashMap::new();
                let accounts: BTreeMap<String, String> = BTreeMap::new();
                let result = crate::workspace_config::read_bound_row_from(
                    &source.config,
                    desktop_read.as_ref(),
                    preview_projection.as_ref(),
                )
                .map_err(anyhow::Error::msg)
                .and_then(|document| {
                    crate::data::IcedWorkData::read_document(
                        &source.config,
                        &document,
                        &tasks,
                        id,
                        &saved,
                        focus.clone(),
                        previous.as_ref(),
                        &facts_source,
                        find_rows.as_deref().map(Vec::as_slice),
                        workspace_missing,
                        repo_keys.as_deref(),
                        |data| {
                            _ = sender.send((
                                Ok(data.clone()),
                                plans.clone(),
                                accounts.clone(),
                                focus.clone(),
                            ));
                        },
                    )
                });
                _ = sender.send((result, plans, accounts, focus));
            })
        });
        cx.spawn(async move |view, cx| {
            if let Ok(Some(observation)) = folder_rx.await {
                _ = view.update(cx, |view, _| {
                    if view.repo_visible && view.catalog_generation == catalog_generation {
                        view.folder_observation = Some(observation);
                    }
                });
            }
            while let Some((result, plans, accounts, loaded_focus)) = receiver.recv().await {
                let updated = view.update(cx, |this, cx| {
                    if this.focus != requested_focus
                        || this.catalog_generation != catalog_generation
                    {
                        return false;
                    }
                    if !this.focus_loaded {
                        this.focus = loaded_focus.clone();
                        this.focus_loaded = true;
                    }
                    this.loaded_at = Some(std::time::Instant::now());
                    match result {
                        Ok(data) => {
                            #[cfg(not(test))]
                            let mut data = data;
                            #[cfg(not(test))]
                            if let Some(pane) = this.state.borrow().pane(this.workspace.id) {
                                data.branches.clone_from(&pane.branches);
                            }
                            this.previous_data = Some(data.clone());
                            this.pr_plans = plans;
                            this.pr_accounts = accounts;
                            let roots = this.saved_root_activity();
                            data.apply(&mut this.state.borrow_mut());
                            if roots != this.saved_root_activity() {
                                cx.emit(SavedRootsChanged);
                            }
                            #[cfg(not(test))]
                            this.state.borrow_mut().apply_repo_rows(
                                this.workspace.id,
                                true,
                                data.branches.clone(),
                            );
                            this.workspace = data.facts;
                            if this.tasks != data.tasks {
                                this.tasks = data.tasks;
                                this.tasks_revision += 1;
                            }
                            this.running_task_ids = data.running_task_ids;
                            this.repo_recency = data.repo_recency;
                            this.pull_requests = data.pull_requests;
                            this.send_work_interest();
                            this.sync_repo_watch(cx);
                            this.collapsed_issue_groups = data.collapsed_issue_groups;
                            this.error = None;
                            this.preview_service_notice = this.workspace.local && facts_unavailable;
                            this.pr_revision = None;
                            this.sync_live_prs(cx);
                        }
                        Err(error) => {
                            let message = format!("Load Iced Work {}: {error:#}", config.display());
                            eprintln!("{message}");
                            this.error = Some(message);
                        }
                    }
                    cx.notify();
                    true
                });
                if !matches!(updated, Ok(true)) {
                    break;
                }
                requested_focus = loaded_focus;
            }
            job.await;
            _ = view.update(cx, |this, cx| {
                this.loading = false;
                if std::mem::take(&mut this.find_dirty)
                    || this.focus != requested_focus
                    || this.catalog_generation != catalog_generation
                {
                    this.load(true, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn emit(&mut self, outcome: WorkSidebarOutcome, cx: &mut Context<Self>) {
        let error = (if cx
            .try_global::<crate::workspace_config::LiveWorkspaces>()
            .is_some()
            && outcome.is_repo_edit()
        {
            None
        } else {
            outcome.preview_error()
        })
        .or_else(|| {
            let label = match &outcome {
                WorkSidebarOutcome::OpenChat { .. } => "Open chat",
                WorkSidebarOutcome::GoToChatOwner { .. } => "Go to owning workspace",
                WorkSidebarOutcome::IndexOlderChats => "Index older chats",
                _ => return None,
            };
            (!crate::chat::policy::is_live(cx))
                .then(|| format!("{label} · not available in preview"))
        });
        if let Some(error) = error {
            self.notice(error, cx);
            return;
        }
        match &outcome {
            WorkSidebarOutcome::Refresh { .. } => {
                self.folder_observation = None;
                if let Some(live) = cx.try_global::<crate::pr_live::LivePrs>() {
                    live.request_refresh();
                }
                if let Some(watch) = &self.work_watch {
                    watch.refresh_documents();
                }
                self.load(true, cx);
            }
            WorkSidebarOutcome::Focus { focus, .. } => {
                self.open.remove(&Fold::Focus);
                self.focus = focus.clone();
                self.focus_loaded = true;
                let stage4 = cx.try_global::<crate::stage4_live::Stage4Live>().cloned();
                if self.workspace.owned_chats.is_empty()
                    && let Some(live) = stage4
                    && let Some(uid) = self
                        .source
                        .as_ref()
                        .and_then(|source| source.saved(self.workspace.id, cx))
                        .and_then(|saved| saved.workspace_uid.clone())
                {
                    crate::work_focus::stage_focus(&live, &uid, focus);
                }
                // The shell's focus outcome also invalidates its reducer.
                // Complete a new read after that notification has returned.
                self.loaded_at = None;
            }
            WorkSidebarOutcome::OpenUrl { url }
                if url.starts_with("https://") || url.starts_with("http://") =>
            {
                cx.open_url(url)
            }
            _ => {}
        }
        cx.emit(outcome);
    }

    fn notice(&mut self, message: String, cx: &mut Context<Self>) {
        self.error = Some(message.clone());
        if let Some(source) = &self.source {
            _ = source.owner.update(cx, |owner, cx| {
                owner.error = Some(message);
                cx.notify();
            });
        }
        cx.notify();
    }

    /// Call after the host reduces Work intents or changes workspace facts.
    /// Retain one entity per workspace so disclosures and drafts survive switches.
    pub fn refresh(&mut self, workspace: WorkspaceFacts, cx: &mut Context<Self>) {
        assert_eq!(workspace.id, self.workspace.id, "one sidebar per workspace");
        if workspace.auto_added != self.workspace.auto_added {
            self.dismissed_auto.clear();
        }
        self.workspace = workspace;
        cx.notify();
    }

    fn rows(&self) -> Vec<Row> {
        let state = self.state.borrow();
        let pane = state.pane(self.workspace.id);
        let mut title = Row::text(&self.workspace.name);
        title.heading = true;
        title.control("✎", Action::Rename);
        let reading = pane.is_some() && self.loading;
        title.control(
            if reading { "reading…" } else { "↻" },
            if pane.is_some() && !reading {
                Action::Emit(WorkSidebarOutcome::Refresh {
                    workspace: self.workspace.id,
                })
            } else {
                Action::Inert
            },
        );
        let mut rows = vec![title];
        if let Some(error) = &self.error {
            rows.push(Row::text(error));
        }
        if let Some(error) = &self.find_error {
            rows.push(Row::text(error));
        }
        if self.prs_offline {
            rows.push(Row::text(PR_STALE));
        } else if let Some(error) = &self.pr_error {
            rows.push(Row::text(error));
        }
        if self.preview_service_notice {
            let mut row = Row::text(format!(
                "Saved chat facts, pull requests and merge plans · {}",
                crate::workspace_config::PREVIEW_AGENT_UNAVAILABLE
            ));
            row.quiet = true;
            row.small = true;
            rows.push(row);
        }
        if let Some(note) = self.notes_line() {
            let mut row = Row::text(note);
            row.small = true;
            row.quiet = true;
            rows.push(row);
        }
        self.pull_request_rows(&mut rows);
        self.repo_rows(pane, &mut rows);
        // What the agent has here (Iced TRU-192): opens the Agent view.
        if let Some(line) = &self.agent_line {
            let mut row = Row::text("");
            row.small = true;
            row.control(
                line.clone(),
                Action::Emit(WorkSidebarOutcome::OpenAgentConfig {
                    workspace: self.workspace.id,
                }),
            );
            rows.push(row);
        }
        let Some(pane) = pane else {
            self.document_rows(&mut rows);
            rows.push(Row::text("Loading…"));
            return rows;
        };
        let summary = &pane.summary;
        if !summary.has_facts {
            let mut row = Row::text(format!(
                "No chat facts for this workspace yet ({} chats). Chat tabs record what they touch as they run; for older chats, run Index older chats.",
                summary.chat_count
            ));
            row.detail_controls.push(Control {
                label: "Index older chats".into(),
                action: Action::Emit(WorkSidebarOutcome::IndexOlderChats),
            });
            rows.push(row);
        }
        if summary.owned {
            let roots = if self.workspace.owned_chats.is_empty() {
                summary.coordinators.len()
            } else {
                self.workspace.owned_chats.len()
            };
            let mut ownership = Row::text(format!(
                "owns {roots} chat{} · new chats start in {}",
                if roots == 1 { "" } else { "s" },
                summary::folder_name(&self.workspace.dir)
            ));
            ownership.small = true;
            ownership.quiet = true;
            rows.push(ownership);
        } else if !summary.coordinators.is_empty() {
            let mut focus = Row::text(format!(
                "Focus: {}",
                summary::shorten(&summary.focus_label(), 46)
            ));
            focus.expanded = self.open.contains(&Fold::Focus);
            focus
                .label
                .push_str(if focus.expanded { " ▴" } else { " ▾" });
            focus.action = Some(Action::Toggle(Fold::Focus));
            rows.push(focus);
            if self.open.contains(&Fold::Focus) {
                for (label, focus) in [
                    ("Most recently active chat".into(), Focus::Latest),
                    (
                        format!(
                            "All recent work · {} chats, last 7 days",
                            summary.recent_count()
                        ),
                        Focus::AllRecent,
                    ),
                ] {
                    let mut row = Row::text(label);
                    row.selected = summary.focus == focus;
                    row.action = Some(Action::Emit(WorkSidebarOutcome::Focus {
                        workspace: self.workspace.id,
                        focus,
                    }));
                    rows.push(row);
                }
                rows.push(Row::text(
                    "Repos and Issues show this work; or click a chat in Chats",
                ));
            }
        }
        if !summary.coordinators.is_empty() {
            let mut heading = Row::text("Chats");
            heading.heading = true;
            heading.badges.push(if summary.owned {
                summary.coordinators.len().to_string()
            } else if summary.recent_count() == 0 {
                "none in the last 7 days".into()
            } else {
                format!("{} in the last 7 days", summary.recent_count())
            });
            rows.push(heading);
            if summary.owned {
                for chat in &summary.coordinators {
                    rows.push(self.chat_row(chat, false, true, None));
                }
            } else {
                let recent: Vec<_> = summary.coordinators.iter().filter(|c| c.recent).collect();
                for chat in recent.iter().take(12) {
                    rows.push(self.chat_row(chat, summary.focused.contains(&chat.id), false, None));
                }
                Self::more_row(recent.len(), 12, &mut rows);
                let older: Vec<_> = summary.coordinators.iter().filter(|c| !c.recent).collect();
                if !older.is_empty() {
                    let expanded = self.open.contains(&Fold::Older);
                    let mut row = Row::text(format!("{} older {}", older.len(), marker(expanded)));
                    row.action = Some(Action::Toggle(Fold::Older));
                    rows.push(row);
                    if expanded {
                        for chat in older.iter().take(20) {
                            rows.push(self.chat_row(
                                chat,
                                summary.focused.contains(&chat.id),
                                false,
                                None,
                            ));
                        }
                        Self::more_row(older.len(), 20, &mut rows);
                    }
                }
            }
        }
        self.document_rows(&mut rows);
        if !summary.also_worked.is_empty() {
            let mut also = Row::text("Also worked here");
            also.heading = true;
            also.badges.push(summary.also_worked.len().to_string());
            also.fold = Some(Fold::Also);
            also.expanded = self.open.contains(&Fold::Also);
            also.action = Some(Action::Toggle(Fold::Also));
            rows.push(also);
            if self.open.contains(&Fold::Also) {
                for item in summary.also_worked.iter().take(12) {
                    rows.push(self.chat_row(
                        &item.coordinator,
                        summary.focused.contains(&item.coordinator.id),
                        summary.owned,
                        Some(item.edits_here),
                    ));
                }
            }
        }
        self.issue_rows(&summary.issue_keys, &mut rows);
        for error in pane.errors.iter().chain(self.repo_error.iter()) {
            rows.push(Row::text(summary::shorten(error, 200)));
        }
        self.mirror_worker_rows(&mut rows);
        rows
    }

    fn pull_request_rows(&self, rows: &mut Vec<Row>) {
        use gitterm_core::{
            merge_plan::PrState,
            prs::{ChecksState, ReviewDecision},
        };
        let now = std::time::SystemTime::now().into();
        let groups: Vec<_> = self
            .pull_requests
            .iter()
            .filter_map(|group| {
                let prs: Vec<_> = group
                    .prs
                    .iter()
                    .filter(|pr| !pr.done() || gitterm_core::prs::done_pr_shown(pr.done_at(), now))
                    .collect();
                (!prs.is_empty()).then_some((group, prs))
            })
            .collect();
        if groups.is_empty() {
            return;
        }
        let several = groups.len() > 1;
        let mut heading = Row::text("Pull requests");
        heading.heading = true;
        let count = groups
            .iter()
            .flat_map(|(_, prs)| prs)
            .filter(|pr| !pr.done())
            .count();
        heading.badges.push(format!("{count} open"));
        let number_chars = groups
            .iter()
            .flat_map(|(group, prs)| {
                let done_open = self.open.contains(&Fold::Done(group.root.clone()));
                prs.iter().filter(move |pr| !pr.done() || done_open)
            })
            .map(|pr| pr.key.number.to_string().len() + 1)
            .max()
            .unwrap_or(0);
        rows.push(heading);
        for (group, prs) in groups {
            let briefs = group
                .prs
                .iter()
                .filter_map(|pr| pr.brief().map(|b| (pr.key.id(), b)))
                .collect();
            let ordered = self
                .pr_plans
                .get(&group.root)
                .map(|plan| gitterm_core::merge_plan::order_plan(plan, &briefs))
                .unwrap_or_default();
            let done = prs.iter().filter(|pr| pr.done()).count();
            let done_fold = Fold::Done(group.root.clone());
            let done_open = self.open.contains(&done_fold);
            let mut label = Row::text(summary::shorten(&group.title, 50));
            label.small = true;
            label.quiet = true;
            if done > 0 {
                let merged = prs
                    .iter()
                    .filter(|pr| pr.snapshot.state() == Some(PrState::Merged))
                    .count();
                let closed = done - merged;
                let count = match (merged, closed) {
                    (m, 0) => format!("{m} merged"),
                    (0, c) => format!("{c} closed"),
                    (m, c) => format!("{m} merged · {c} closed"),
                };
                let target = if several {
                    &mut label
                } else {
                    rows.last_mut().unwrap()
                };
                target.control(
                    format!("{count} {}", marker(done_open)),
                    Action::Toggle(done_fold),
                );
            }
            if several {
                rows.push(label);
            }
            for pr in prs
                .iter()
                .filter(|pr| !pr.done())
                .chain(prs.iter().filter(|pr| pr.done() && done_open))
            {
                let core = pr.snapshot.core.as_ref();
                let mut row = Row::text(
                    core.map(|c| c.title.as_str())
                        .filter(|t| !t.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| pr.key.label()),
                );
                row.pr_number = Some((pr.key.number, number_chars));
                row.pr_link = Some(Action::Emit(WorkSidebarOutcome::OpenPage {
                    url: pr.key.url(),
                    store: gitterm_core::page_store::PageStore::github(
                        pr.key.owner(),
                        &self.pr_accounts,
                    ),
                }));
                let plan_row = ordered.iter().find(|row| row.entry.key() == pr.key);
                let next = plan_row
                    .is_some_and(|row| row.status == gitterm_core::merge_plan::RowStatus::Next);
                let gate = RowGate::of(Some(pr));
                let draft = gate.draft;
                let gated = |name: &str| gate.label(name);
                // Iced enables Approve and Merge only for an open PR whose
                // checks pass; otherwise the label names why and a click is inert.
                let can_act = gate.can_act();
                let confirm = |kind| {
                    if can_act {
                        Action::Confirm(pr.key.clone(), kind)
                    } else {
                        Action::Inert
                    }
                };
                if next {
                    row.control(gated("Merge"), confirm(ActionKind::Merge));
                }
                let fold = Fold::Pr(pr.key.id());
                row.expanded = self.open.contains(&fold);
                row.fold = Some(fold.clone());
                row.action = Some(Action::Toggle(fold));
                if !row.expanded {
                    row.repo_prefix = Some(format!(
                        "{} · ",
                        pr.key.repo.rsplit('/').next().unwrap_or(&pr.key.repo)
                    ));
                }
                if core.is_some() && !pr.done() {
                    match pr.snapshot.checks() {
                        ChecksState::Pass => row.badges.push("✓".into()),
                        ChecksState::Fail => row.badges.push("✗".into()),
                        ChecksState::Pending => row.badges.push("●".into()),
                        ChecksState::None => {}
                    }
                    if pr.snapshot.review_decision() == ReviewDecision::ChangesRequested {
                        row.badges.push("changes requested".into());
                    }
                    if pr.unseen_comments > 0 {
                        row.badges.push(format!("{} new", pr.unseen_comments));
                    }
                    if pr.snapshot.conflicting() == Some(true) {
                        row.badges.push("conflicts".into());
                    }
                }
                if pr.snapshot.state() == Some(PrState::Draft) {
                    row.badges.push("draft".into());
                }
                if pr.error.is_some() {
                    row.badges.push("not read".into());
                }
                if row.expanded {
                    let mut meta = vec![pr.key.repo.clone()];
                    if let Some(core) = core {
                        if !core.head_ref.is_empty() && !core.base_ref.is_empty() {
                            meta.push(format!("{} → {}", core.head_ref, core.base_ref));
                        }
                        if !core.author.is_empty() {
                            meta.push(core.author.clone());
                        }
                    }
                    row.details.push(meta.join(" · "));
                    if let Some(plan_row) = plan_row {
                        use gitterm_core::merge_plan::RowStatus;
                        match &plan_row.status {
                            RowStatus::Held(hold) => {
                                let mut detail = Row::text(format!("hold: {hold}"));
                                detail.control(
                                    "clear hold",
                                    Action::LocalPr(pr_actions::LocalControl::ClearHold {
                                        root: group.root.clone(),
                                        key: pr.key.clone(),
                                    }),
                                );
                                row.detail_rows.push(detail);
                            }
                            RowStatus::Blocked(waits) => row.details.push(format!(
                                "waits for {}{}",
                                waits.join(", "),
                                if plan_row.stacked { " (stacked)" } else { "" }
                            )),
                            RowStatus::Unordered(reason) => {
                                row.details.push(format!("unordered: {reason}"))
                            }
                            _ => {}
                        }
                        row.details.extend(plan_row.entry.note.clone());
                    }
                    for news in pr.open_news() {
                        let mut detail =
                            Row::text(format!("● {}", summary::shorten(&news.text, 70)));
                        detail.age = summary::parse_stamp(&news.at).map(summary::age_label);
                        if news.told {
                            detail.badges.push("sent to chat ✓".into());
                        }
                        detail.control(
                            "×",
                            Action::LocalPr(pr_actions::LocalControl::DismissNews {
                                pr: pr.key.id(),
                                news: news.key.clone(),
                            }),
                        );
                        row.detail_rows.push(detail);
                    }
                    let own = pr_actions::own_pr(
                        &pr.key,
                        Some(pr),
                        &self.pr_accounts,
                        self.active_login.as_deref(),
                    );
                    let mut controls =
                        vec![("Review".to_string(), Action::ReviewPr(pr.key.clone()))];
                    if !own {
                        controls.push((gated("Approve"), confirm(ActionKind::Approve)));
                    }
                    if !next {
                        controls.push((gated("Merge"), confirm(ActionKind::Merge)));
                    }
                    if draft {
                        controls.push((
                            "Ready for review".into(),
                            Action::Confirm(pr.key.clone(), ActionKind::Ready),
                        ));
                    }
                    for (label, action) in controls {
                        row.detail_controls.push(Control { label, action });
                    }
                    row.detail_controls.push(Control {
                        label: "Open in browser".into(),
                        action: Action::Emit(WorkSidebarOutcome::OpenUrl { url: pr.key.url() }),
                    });
                    if let Some(error) = &pr.error {
                        row.details
                            .push(summary::shorten(&format!("not read: {error}"), 160));
                    }
                }
                rows.push(row);
            }
        }
    }

    fn issue_rows(&self, keys: &[String], rows: &mut Vec<Row>) {
        let groups = self
            .issues
            .grouped_keys(keys, std::time::SystemTime::now().into());
        let count: usize = groups.iter().map(|(_, keys)| keys.len()).sum();
        if count == 0 {
            return;
        }
        let mut heading = Row::text("Issues");
        heading.heading = true;
        heading.badges.push(count.to_string());
        rows.push(heading);
        for (group, keys) in groups {
            let fold = Fold::Issues(group.label().into());
            let expanded = !self.collapsed_issue_groups.contains(&group);
            let mut row = Row::text(group.label());
            row.heading = true;
            row.badges.push(keys.len().to_string());
            row.expanded = expanded;
            row.fold = Some(fold.clone());
            row.action = Some(Action::Toggle(fold));
            rows.push(row);
            if expanded {
                for key in keys {
                    let issue = self.issues.issues.get(key);
                    let mut row = Row::text(match issue.and_then(|issue| issue.title.as_deref()) {
                        Some(title) => format!("{key}  {}", summary::shorten(title, 60)),
                        None => key.clone(),
                    });
                    row.badges
                        .extend(issue.and_then(|issue| issue.state.clone()));
                    if let Some(issue) = issue
                        && let Some(url) = issue.url.clone()
                    {
                        let workspace = issue
                            .workspace
                            .clone()
                            .or_else(|| gitterm_core::issues::workspace_from_issue_url(&url));
                        let store =
                            gitterm_core::page_store::PageStore::linear(workspace.as_deref());
                        row.action =
                            Some(Action::Emit(WorkSidebarOutcome::OpenPage { url, store }));
                    }
                    rows.push(row);
                }
            }
        }
    }

    pub(crate) fn set_mirror_workers(
        &mut self,
        projection: Option<MirrorWorkers>,
        rows_changed: bool,
        cx: &mut Context<Self>,
    ) {
        if rows_changed || self.mirror_workers != projection {
            self.mirror_workers = projection;
            cx.notify();
        }
    }

    fn mirror_worker_rows(&self, rows: &mut Vec<Row>) {
        if let Some(MirrorWorkers {
            machine,
            rows: workers,
            unavailable,
        }) = &self.mirror_workers
        {
            let workers = workers
                .as_ref()
                .map(crate::remote_workspaces::WorkerRows::read);
            let mut header = Row::text("Workers");
            header.heading = true;
            header
                .badges
                .push(workers.as_ref().map_or(0, |rows| rows.len()).to_string());
            rows.push(header);
            let mut note = Row::text(format!("Workers run on {machine}"));
            note.small = true;
            note.quiet = true;
            if let Some(label) = unavailable {
                note.badges.push((*label).into());
            }
            rows.push(note);
            for worker in workers.iter().flat_map(|rows| rows.values()) {
                let mut row = Row::text(if worker.issue_key.is_empty() {
                    worker.title.clone()
                } else {
                    format!("{} · {}", worker.issue_key, worker.title)
                });
                row.quiet = unavailable.is_some();
                row.badges.push(worker.state.clone());
                if worker.attention {
                    row.badges.push("!".into());
                }
                if worker.needs_input {
                    row.badges.push("needs input".into());
                }
                if !worker.delegation_kind.is_empty() {
                    row.badges.push(worker.delegation_kind.clone());
                    row.badges.push(worker.delegation_status.clone());
                }
                row.details.extend(
                    [worker.branch.clone(), worker.updated_at.clone()]
                        .into_iter()
                        .filter(|s| !s.is_empty()),
                );
                rows.push(row);
            }
        }
    }

    fn document_rows(&self, rows: &mut Vec<Row>) {
        let documents = self
            .documents
            .as_ref()
            .filter(|result| !result.documents.is_empty());
        if documents.is_none() && self.documents_notice.is_none() {
            return;
        }
        let mut header = Row::text("Documents");
        header.heading = true;
        if let Some(documents) = documents {
            header.badges.push(documents.documents.len().to_string());
            header.fold = Some(Fold::Documents);
            header.expanded = self.open.contains(&Fold::Documents);
            header.action = Some(Action::Toggle(Fold::Documents));
        }
        rows.push(header);
        if let Some(notice) = &self.documents_notice {
            rows.push(Row::text(notice.clone()));
        }
        let Some(documents) = documents else {
            return;
        };
        if !self.open.contains(&Fold::Documents) {
            return;
        }
        let all = self.open.contains(&Fold::AllDocuments);
        for doc in documents
            .documents
            .iter()
            .take(if all { usize::MAX } else { 5 })
        {
            let newest = doc.newest();
            let fold = Fold::Document(doc.key.clone());
            let copies = Fold::Copies(doc.key.clone());
            let expanded = self.open.contains(&fold);
            let copies_open = self.open.contains(&copies);
            let mut row = Row::text(summary::shorten(&doc.title, 60));
            row.age = Some(summary::age_label(newest.modified));
            row.fold = Some(fold);
            row.expanded = expanded;
            row.action = Some(Action::Emit(WorkSidebarOutcome::OpenDocument {
                workspace: self.workspace.id,
                path: newest.path.clone(),
            }));
            if doc.copies.len() > 1 && (expanded || copies_open || doc.differ) {
                row.control(
                    format!(
                        "{} copies{} {}",
                        doc.copies.len(),
                        if doc.differ { " differ" } else { "" },
                        marker(copies_open)
                    ),
                    Action::Toggle(copies),
                );
            }
            if expanded {
                row.details
                    .push(format!("{} · {}", newest.source.label(), doc.rel));
            }
            rows.push(row);
            if copies_open {
                for (index, copy) in doc.copies.iter().enumerate() {
                    let mut row = Row::text(format!(
                        "{}{} · {}",
                        if index == 0 { "newest · " } else { "" },
                        copy.source.label(),
                        summary::age_label(copy.modified)
                    ));
                    row.indent = true;
                    row.action = Some(Action::Emit(WorkSidebarOutcome::OpenDocument {
                        workspace: self.workspace.id,
                        path: copy.path.clone(),
                    }));
                    rows.push(row);
                }
            }
        }
        if documents.documents.len() > 5 {
            let mut row = Row::text(if all {
                "▾ show fewer".into()
            } else {
                format!("▸ {} more", documents.documents.len() - 5)
            });
            row.action = Some(Action::Toggle(Fold::AllDocuments));
            rows.push(row);
        }
        if documents.truncated {
            rows.push(Row::text(
                "Stopped reading at the scan's limit; some documents may be missing.",
            ));
        }
    }

    fn more_row(count: usize, limit: usize, rows: &mut Vec<Row>) {
        if count > limit {
            let mut row = Row::text(format!("… {} more in Find", count - limit));
            row.action = Some(Action::Emit(WorkSidebarOutcome::OpenFind));
            rows.push(row);
        }
    }

    fn repo_rows(&self, pane: Option<&Pane>, rows: &mut Vec<Row>) {
        let ws = &self.workspace;
        let listed: Vec<_> = ws.repos.iter().map(|repo| repo.dir.clone()).collect();
        let docs = ws.dir.join("docs");
        let groups = summary::merge_repo_groups(
            &listed,
            &ws.removed,
            pane.map_or(&[], |p| p.summary.repos.as_slice()),
            pane.map_or(&[], |p| p.branches.as_slice()),
        );
        let mut header = Row::text("Repos");
        header.heading = true;
        header.badges.push(
            groups
                .iter()
                .filter(|group| group.dir != docs)
                .count()
                .to_string(),
        );
        if ws.local {
            header.control("+ Add repo…", Action::Emit(WorkSidebarOutcome::AddRepo));
        }
        rows.push(header);
        if !ws.auto_added.is_empty() && self.dismissed_auto != ws.auto_added {
            let names: Vec<_> = ws
                .auto_added
                .iter()
                .map(|dir| summary::folder_name(dir))
                .collect();
            let mut note = Row::text(format!(
                "{} added to this workspace's repos",
                names.join(", ")
            ));
            note.control(
                "Undo",
                Action::Emit(WorkSidebarOutcome::UndoAutoRepo {
                    workspace: ws.id,
                    repos: ws
                        .auto_added
                        .iter()
                        .filter(|dir| **dir != ws.home)
                        .cloned()
                        .collect(),
                }),
            );
            note.control("×", Action::DismissAuto);
            rows.push(note);
        }
        for group in groups.into_iter().filter(|group| group.dir != docs) {
            let repo = ws.repos.iter().find(|repo| repo.dir == group.dir);
            let local = repo.filter(|repo| repo.local);
            let (gone, live): (Vec<_>, Vec<_>) =
                group.rows.into_iter().partition(|row| row.owned.gone);
            let empty_note = (live.is_empty() && gone.is_empty()).then(|| {
                if group.edits.is_none() {
                    "no edits yet"
                } else if self.loading
                    || self.repo_visible
                        && !self.repo_snapshot_received
                        && self.repo_error.is_none()
                    || !self.repo_visible && pane.is_some_and(|p| p.last_full_refresh.is_none())
                {
                    "reading…"
                } else {
                    "no live checkout of this work"
                }
            });
            let fold = Fold::Repo(group.dir.clone());
            let expanded = self.open.contains(&fold);
            let mut row = Row::text(summary::folder_name(&group.dir));
            row.quiet = empty_note.is_some() && group.edits.is_none();
            row.action = Some(Action::Toggle(fold.clone()));
            row.expanded = expanded;
            let removable = group.dir != ws.home;
            if local.is_some() || !live.is_empty() || !gone.is_empty() || removable {
                row.fold = Some(fold);
            }
            if let Some(repo) = local {
                if self
                    .editing
                    .as_ref()
                    .is_some_and(|(dir, _)| *dir == group.dir)
                {
                    row.editor = Some(group.dir.clone());
                } else if let Some(command) = &repo.run_command {
                    row.run = Some(Control {
                        label: format!("▶ {command}"),
                        action: Action::Emit(WorkSidebarOutcome::RunRepoCommand {
                            repo: group.dir.clone(),
                        }),
                    });
                }
                if expanded {
                    row.control(
                        "Open in editor",
                        Action::Emit(WorkSidebarOutcome::OpenEditor {
                            dir: group.dir.clone(),
                        }),
                    );
                    if row.editor.is_none() {
                        row.control(
                            if repo.run_command.is_some() {
                                "✎"
                            } else {
                                "+ run command"
                            },
                            Action::Edit(group.dir.clone()),
                        );
                    }
                }
            }
            if expanded {
                if let Some(oldest) = live.iter().map(|row| row.checked_at).min() {
                    row.age = Some(summary::age_label(oldest));
                }
                if removable {
                    row.control(
                        "×",
                        Action::Emit(WorkSidebarOutcome::RemoveRepo {
                            workspace: ws.id,
                            repo: group.dir.clone(),
                        }),
                    );
                }
            }
            let mut facts = vec![summary::repo_facts(
                group.dir == ws.home,
                group.edits,
                empty_note,
            )];
            if !live.is_empty() {
                facts.push(format!(
                    "{} branch{}",
                    live.len(),
                    if live.len() == 1 { "" } else { "es" }
                ));
            }
            let prs = live.iter().filter(|row| row.pr_label().is_some()).count();
            if prs > 0 {
                facts.push(format!("{prs} PR{}", if prs == 1 { "" } else { "s" }));
            }
            let running = self.documents_running.get(&group.dir).copied().unwrap_or(0)
                + self
                    .running_chats
                    .iter()
                    .filter(|(checkout, task)| {
                        !task
                            .as_ref()
                            .is_some_and(|id| self.running_task_ids.contains(id))
                            && (*checkout == group.dir
                                || live.iter().any(|branch| branch.owned.checkout == *checkout))
                    })
                    .count();
            if running > 0 {
                facts.push(format!("{running} running"));
            }
            row.details.push(
                facts
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" · "),
            );
            rows.push(row);
            if expanded {
                for branch in live {
                    rows.push(self.branch_row(branch));
                }
                if !gone.is_empty() {
                    let names: Vec<_> = gone
                        .iter()
                        .map(|row| row.owned.branch.as_deref().unwrap_or("(detached)"))
                        .collect();
                    rows.push(Row::text(format!(
                        "▸ {} folder{} gone · {}",
                        gone.len(),
                        if gone.len() == 1 { "" } else { "s" },
                        summary::shorten(&names.join(", "), 60)
                    )));
                }
            }
        }
    }

    fn branch_row(&self, branch: &BranchStatus) -> Row {
        let fold = Fold::Branch(branch.owned.checkout.clone());
        let expanded = self.open.contains(&fold);
        let mut row = Row::text(summary::shorten(
            branch.owned.branch.as_deref().unwrap_or("(detached)"),
            40,
        ));
        row.indent = true;
        row.selected = self
            .review_checkout
            .as_ref()
            .or(self.workspace.selected_checkout.as_ref())
            == Some(&branch.owned.checkout);
        row.fold = Some(fold);
        row.expanded = expanded;
        row.action = Some(Action::Emit(WorkSidebarOutcome::OpenReview {
            checkout: branch.owned.checkout.clone(),
            vs_base: branch.status.as_ref().is_some_and(|s| s.files == 0) && branch.base.is_some(),
        }));
        if let Some(fact) = summary::branch_fact(branch.status.as_ref()) {
            row.badges.push(fact.label());
        }
        if expanded {
            let mut parts = vec![summary::short_checkout(
                &branch.owned,
                dirs::home_dir().as_deref(),
            )];
            match (summary::vs_base_label(branch), &branch.base) {
                (Some(label), _) => parts.push(label),
                (None, None) => parts.push("no base".into()),
                _ => {}
            }
            if let Some(status) = &branch.status {
                parts.push(summary::push_label(status.push_state()));
            }
            parts.extend(branch.pr_label());
            parts.push(branch.owner_label());
            if let Some(at) = branch.last_activity() {
                parts.push(chats::format_age(at));
            }
            row.details.push(parts.join(" · "));
            row.detail_controls.push(Control {
                label: "Open in editor".into(),
                action: Action::Emit(WorkSidebarOutcome::OpenEditor {
                    dir: branch.owned.checkout.clone(),
                }),
            });
        }
        if let Some(error) = &branch.error {
            row.details.push(summary::shorten(error, 160));
        }
        row
    }

    fn chat_row(
        &self,
        chat: &Coordinator,
        focused: bool,
        owning: bool,
        edits_here: Option<u64>,
    ) -> Row {
        let fold = Fold::Chat(chat.id.clone());
        let expanded = self.open.contains(&fold);
        let mut row = Row::text(format!("✦ {}", summary::shorten(&chat.title, 70)));
        row.chat = true;
        row.fold = Some(fold);
        row.expanded = expanded;
        row.selected = focused;
        row.action = Some(if owning {
            Action::Emit(WorkSidebarOutcome::OpenChat {
                workspace: self.workspace.id,
                chat: chat.id.clone(),
            })
        } else {
            Action::Emit(WorkSidebarOutcome::Focus {
                workspace: self.workspace.id,
                focus: Focus::Coordinator(chat.id.clone()),
            })
        });
        if self.workspace.open_chats.contains(&chat.id) {
            row.badges.push("open".into());
        }
        if let Some(edits) = edits_here {
            row.badges.push(format!(
                "{edits} edit{} here",
                if edits == 1 { "" } else { "s" }
            ));
        }
        if let Some(fan_out) = &chat.fan_out {
            row.badges.push(summary::shorten(fan_out, 28));
        }
        row.badges.push(chats::format_age(chat.active));
        if expanded {
            row.control(
                "↗",
                Action::Emit(WorkSidebarOutcome::OpenChat {
                    workspace: self.workspace.id,
                    chat: chat.id.clone(),
                }),
            );
            if let Some(latest) = &chat.latest {
                row.details
                    .push(format!("↳ {}", summary::shorten(latest, 90)));
            }
            for child in chat.children.iter().take(4) {
                let kind = match child.kind {
                    Some(ChildKind::Worker) => "worker",
                    Some(ChildKind::Review) => "review",
                    Some(ChildKind::Consult) => "consult",
                    Some(ChildKind::Subagent) => "subagent",
                    None => "chat",
                };
                row.details.push(format!(
                    "   {kind} · {} · {}",
                    summary::shorten(&child.title, 50),
                    chats::format_age(child.mtime)
                ));
            }
            if chat.children.len() > 4 {
                row.details
                    .push(format!("   … {} more", chat.children.len() - 4));
            }
        }
        let show_action = if owning {
            !self.workspace.owned_chats.contains(&chat.id)
        } else {
            focused
        };
        if show_action && (expanded || focused) {
            if let Some(owner) = self.workspace.chat_owners.get(&chat.id) {
                row.detail_controls.push(Control {
                    label: format!("→ Go to {}", summary::shorten(owner, 30)),
                    action: Action::Emit(WorkSidebarOutcome::GoToChatOwner {
                        chat: chat.id.clone(),
                    }),
                });
            } else {
                row.detail_controls.push(Control {
                    label: "⊞ Make workspace".into(),
                    action: Action::Emit(WorkSidebarOutcome::MakeWorkspace {
                        chat: chat.id.clone(),
                    }),
                });
            }
        }
        row
    }

    fn activate(&mut self, action: Action) -> Option<WorkSidebarOutcome> {
        match action {
            Action::Emit(WorkSidebarOutcome::RemoveRepo { ref repo, .. })
                if *repo == self.workspace.home =>
            {
                None
            }
            Action::Emit(outcome) => Some(outcome),
            Action::Toggle(fold) => {
                if !self.open.remove(&fold) {
                    self.open.insert(fold);
                }
                None
            }
            Action::DismissAuto => Some(WorkSidebarOutcome::DismissAutoRepos {
                workspace: self.workspace.id,
            }),
            Action::Edit(_)
            | Action::Rename
            | Action::Preview(_)
            | Action::Confirm(..)
            | Action::ReviewPr(..)
            | Action::LocalPr(..)
            | Action::Inert => None,
        }
    }

    fn local_pr_control(&mut self, control: pr_actions::LocalControl, cx: &mut Context<Self>) {
        let Some(live) = cx.try_global::<crate::pr_live::LivePrs>().cloned() else {
            self.notice(
                format!("{} · not available in preview", control.label()),
                cx,
            );
            return;
        };
        let work = cx
            .background_executor()
            .spawn(async move { live.local_control(control) });
        cx.spawn(async move |sidebar, cx| {
            let result = work.await;
            _ = sidebar.update(cx, |sidebar, cx| {
                if let Err(error) = result {
                    sidebar.notice(error, cx);
                } else {
                    sidebar.error = None;
                    if let Some(source) = &sidebar.source {
                        _ = source.owner.update(cx, |owner, cx| {
                            owner.error = None;
                            cx.notify();
                        });
                    }
                }
                sidebar.sync_live_prs(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn dispatch(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        if let Action::Toggle(Fold::Issues(label)) = &action
            && let Some(group) = gitterm_core::issues::IssueGroup::ALL
                .into_iter()
                .find(|group| group.label() == label)
        {
            if let Some(index) = self
                .collapsed_issue_groups
                .iter()
                .position(|item| *item == group)
            {
                self.collapsed_issue_groups.remove(index);
            } else {
                self.collapsed_issue_groups.push(group);
            }
            if let Some(desktop) = cx
                .try_global::<crate::workspace_config::LiveWorkspaces>()
                .cloned()
                && let Some(saved) = self
                    .source
                    .as_ref()
                    .and_then(|source| source.saved(self.workspace.id, cx))
            {
                let target = gitterm_core::workspace_config::WorkspaceTarget::of(saved);
                let save_target = target.clone();
                let receipt = desktop.0.try_edit_workspaces(move |file| {
                    let index = save_target.index(file)?;
                    let groups = &mut file.workspaces[index].collapsed_issue_groups;
                    if let Some(index) = groups.iter().position(|item| *item == group) {
                        groups.remove(index);
                    } else {
                        groups.push(group);
                    }
                    Ok(())
                });
                let owner = self.source.as_ref().map(|source| source.owner.clone());
                let root = desktop.0.root().to_path_buf();
                cx.spawn(async move |view, cx| {
                    let result = cx
                        .background_executor()
                        .spawn(async move { receipt.wait_ordered() })
                        .await;
                    _ = view.update(cx, |view, cx| match result {
                        Ok((order, file)) => {
                            if let Ok(index) = target.index(&file) {
                                view.collapsed_issue_groups =
                                    file.workspaces[index].collapsed_issue_groups.clone();
                            }
                            if let Some(owner) = &owner {
                                _ = owner.update(cx, |owner, cx| {
                                    owner.apply_desktop_ack(&root, (order, file), cx)
                                });
                            }
                            if let Some(source) = cx.try_global::<IcedWorkSource>() {
                                view.source = Some(source.clone());
                            }
                            cx.notify();
                        }
                        Err(error) => view.notice(format!("Save issue group: {error}"), cx),
                    });
                })
                .detach();
            }
            cx.notify();
            return;
        }
        if let Action::Toggle(Fold::Pr(id)) = &action
            && !self.open.contains(&Fold::Pr(id.clone()))
            && let Some(prs) = cx.try_global::<crate::pr_live::LivePrs>()
        {
            prs.row_opened(id.clone(), std::time::Instant::now());
        }
        if let Action::LocalPr(control) = action {
            self.local_pr_control(control, cx);
            return;
        }
        if let Action::Preview(label) = action {
            self.notice(format!("{label} · not available in preview"), cx);
            return;
        }
        if let Action::Confirm(key, kind) = action {
            self.open_confirm(key, kind, window, cx);
            return;
        }
        if let Action::ReviewPr(key) = action {
            self.review_pr(key, cx);
            return;
        }
        if let Action::Rename = action {
            let value = self.workspace.name.clone();
            let input = cx.new(|cx| {
                let mut input = InputState::new(window, cx).placeholder("Workspace name");
                input.set_value(value, window, cx);
                input
            });
            self.rename_subscription =
                Some(
                    cx.subscribe_in(&input, window, |this, input, event, _, cx| {
                        if matches!(event, InputEvent::PressEnter { .. }) {
                            let name = input.read(cx).value().to_string();
                            this.renaming = None;
                            this.emit(
                                WorkSidebarOutcome::Rename {
                                    workspace: this.workspace.id,
                                    name,
                                },
                                cx,
                            );
                        }
                        cx.notify();
                    }),
                );
            input.update(cx, |input, cx| input.focus(window, cx));
            self.renaming = Some(input);
        } else if let Action::Edit(dir) = action {
            let Some(repo) = self
                .workspace
                .repos
                .iter()
                .find(|repo| repo.dir == dir && repo.local)
            else {
                return;
            };
            let value = repo.run_command.clone().unwrap_or_default();
            let input = cx.new(|cx| {
                let mut input = InputState::new(window, cx).placeholder("npm run dev");
                input.set_value(value, window, cx);
                input
            });
            self.edit_subscription =
                Some(
                    cx.subscribe_in(&input, window, |this, input, event, _, cx| {
                        if matches!(event, InputEvent::PressEnter { .. }) {
                            let value = input.read(cx).value().to_string();
                            if let Some((repo, _)) = this.editing.take() {
                                this.emit(Self::run_command_outcome(repo, &value), cx);
                            }
                        }
                        cx.notify();
                    }),
                );
            input.update(cx, |input, cx| input.focus(window, cx));
            self.editing = Some((dir, input));
        } else if let Some(outcome) = self.activate(action) {
            self.emit(outcome, cx);
        }
        cx.notify();
    }

    /// Iced `ActionOpen`: the method defaults to the plan's, else merge.
    pub(crate) fn open_confirm(
        &mut self,
        key: gitterm_core::merge_plan::PrKey,
        kind: ActionKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.confirm.as_ref().is_some_and(|c| c.running) {
            return;
        }
        if self.sync_live_prs(cx) {
            cx.notify();
        }
        // The offline row already says why; a notice would outlive the outage.
        if self.prs_offline {
            return;
        }
        self.live_guard = cx.try_global::<crate::pr_live::LivePrs>().map(|_| {
            let watched = self
                .pull_requests
                .iter()
                .flat_map(|g| &g.prs)
                .find(|pr| pr.key.id() == key.id());
            let account = gitterm_core::prs::account_for(key.owner(), &self.pr_accounts);
            let login = account.as_deref().or(self.active_login.as_deref());
            gitterm_core::work::pr_live::Guard::capture(watched, login)
        });
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        self.confirm = Some(PrActionConfirm::open(
            key,
            kind,
            self.pr_plans.values(),
            &self.pr_accounts,
        ));
        self.confirm_focus = Some(focus);
        cx.notify();
    }

    /// Iced `ActionMethod`: local to the open panel.
    pub(crate) fn confirm_method(
        &mut self,
        method: gitterm_core::merge_plan::MergeMethod,
        cx: &mut Context<Self>,
    ) {
        if let Some(confirm) = self.confirm.as_mut() {
            confirm.choose_method(method);
            cx.notify();
        }
    }

    pub(crate) fn confirm_open(&self) -> bool {
        self.confirm.is_some()
    }

    /// Iced `ActionClose`: no other effect.
    pub(crate) fn confirm_close(&mut self, cx: &mut Context<Self>) {
        if pr_actions::close_action(&mut self.confirm) {
            self.confirm_focus = None;
            self.live_guard = None;
        }
        cx.notify();
    }

    /// Live validates the opening facts and executes the shared action off
    /// the UI thread. Preview keeps its notice in the panel and shell.
    pub(crate) fn confirm_run(&mut self, cx: &mut Context<Self>) {
        if self.sync_live_prs(cx) {
            cx.notify();
        }
        if self.prs_offline {
            return;
        }
        if let Some(live) = cx.try_global::<crate::pr_live::LivePrs>().cloned() {
            let Some(confirm) = self.confirm.as_mut().filter(|c| c.run_enabled()) else {
                return;
            };
            let guard = match self
                .live_guard
                .clone()
                .unwrap_or_else(|| Err("Reopen the confirmation".into()))
            {
                Ok(guard) => guard,
                Err(error) => {
                    confirm.error = Some(error);
                    cx.notify();
                    return;
                }
            };
            let command = confirm.clone();
            let key = command.key.clone();
            confirm.running = true;
            confirm.error = None;
            let job = cx
                .background_executor()
                .spawn(async move { live.confirm(&guard, &command) });
            cx.spawn(async move |view, cx| {
                let result = job.await;
                _ = view.update(cx, |this, cx| {
                    if pr_actions::finish_action(&mut this.confirm, &key, result) {
                        this.confirm_focus = None;
                        this.live_guard = None;
                    }
                    this.load(true, cx);
                    cx.notify();
                });
            })
            .detach();
            cx.notify();
            return;
        }
        let Some(confirm) = self.confirm.as_mut().filter(|c| c.run_enabled()) else {
            return;
        };
        let message = format!("{} · not available in preview", confirm.action().verb());
        confirm.error = Some(message.clone());
        self.notice(message, cx);
    }

    fn sync_live_prs(&mut self, cx: &gpui::App) -> bool {
        let Some(live) = cx.try_global::<crate::pr_live::LivePrs>() else {
            return false;
        };
        let revision = live.revision();
        live.read(|snapshot| {
            let mut changed = self.prs_offline != snapshot.offline;
            self.prs_offline = snapshot.offline;
            if self.pr_revision == Some(revision) {
                return changed;
            }
            self.pr_revision = Some(revision);
            let groups = self
                .source
                .as_ref()
                .and_then(|source| source.saved(self.workspace.id, cx))
                .and_then(|saved| {
                    snapshot
                        .groups
                        .get(&crate::workspace_config::iced_layout_key(saved))
                });
            if let Some(groups) = groups {
                if self.pull_requests != *groups {
                    self.pull_requests.clone_from(groups);
                    changed = true;
                }
            } else if !self.pull_requests.is_empty() {
                self.pull_requests.clear();
                changed = true;
            }
            if self.pr_plans != snapshot.plans {
                self.pr_plans.clone_from(&snapshot.plans);
                changed = true;
            }
            if self.pr_accounts != snapshot.accounts {
                self.pr_accounts.clone_from(&snapshot.accounts);
                changed = true;
            }
            if let Some(login) = snapshot.logins.get(&None)
                && self.active_login.as_ref() != Some(login)
            {
                self.active_login = Some(login.clone());
                changed = true;
            }
            if self.pr_error != snapshot.error {
                self.pr_error.clone_from(&snapshot.error);
                changed |= !self.prs_offline;
            }
            changed
        })
    }

    fn review_pr(&mut self, key: gitterm_core::merge_plan::PrKey, cx: &mut Context<Self>) {
        let Some(live) = cx.try_global::<crate::pr_live::LivePrs>().cloned() else {
            self.notice("Review · not available in preview".into(), cx);
            return;
        };
        let scope = self
            .source
            .as_ref()
            .and_then(|source| source.owner.upgrade())
            .and_then(|owner| {
                let owner = owner.read(cx);
                let workspace = owner.resolve_workspace_token(self.workspace.id)?;
                let saved = owner.iced_workspace(workspace)?;
                saved.workspace_uid.clone()
            });
        let cursor = self.repo_review_cursor.clone();
        let job = cx.background_executor().spawn(async move {
            let checkout = live.review(&key, scope, cursor)?;
            Ok::<_, String>((key, checkout))
        });
        cx.spawn(async move |view, cx| {
            let result = job.await;
            _ = view.update(cx, |this, cx| {
                match result {
                    Ok((_, Some(checkout))) => this.emit(
                        WorkSidebarOutcome::OpenReview {
                            checkout,
                            vs_base: true,
                        },
                        cx,
                    ),
                    Ok((key, None)) => {
                        this.emit(WorkSidebarOutcome::OpenUrl { url: key.url() }, cx)
                    }
                    Err(error) => this.notice(error, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The panel's live inputs: the PR's latest read and where its plan
    /// stands on it (Iced `view_pr_action_confirm`).
    fn confirm_model(&self, confirm: &PrActionConfirm) -> pr_confirm::Model {
        let id = confirm.key.id();
        let group = self
            .pull_requests
            .iter()
            .find(|group| group.prs.iter().any(|pr| pr.key.id() == id));
        let watched = group.and_then(|group| group.prs.iter().find(|pr| pr.key.id() == id));
        let status = group.and_then(|group| {
            let briefs = group
                .prs
                .iter()
                .filter_map(|pr| pr.brief().map(|b| (pr.key.id(), b)))
                .collect();
            let plan = self.pr_plans.get(&group.root)?;
            gitterm_core::merge_plan::order_plan(plan, &briefs)
                .into_iter()
                .find(|row| row.entry.key().id() == id)
                .map(|row| row.status)
        });
        let mut model = pr_confirm::Model::build(
            confirm,
            watched,
            status.as_ref(),
            self.active_login.as_deref(),
        );
        if self.prs_offline {
            model.run_enabled = false;
            model.error = Some(PR_STALE.into());
        }
        if confirm.kind == ActionKind::Merge
            && let Some(Ok(guard)) = &self.live_guard
        {
            model
                .command
                .push_str(&format!(" --match-head-commit {}", guard.head()));
        }
        model
    }

    fn run_command_outcome(repo: PathBuf, value: &str) -> WorkSidebarOutcome {
        WorkSidebarOutcome::EditRunCommand {
            repo,
            command: gitterm_core::workspace_config::run_command(value),
        }
    }

    fn pr_number_button(
        &self,
        index: usize,
        number: u64,
        chars: usize,
        action: Action,
        cx: &Context<Self>,
    ) -> Button {
        let p = crate::theme::Palette::current(cx);
        let small = crate::theme::font_sizes(cx).ui - 1.;
        let mut label = div()
            .font_family("Menlo")
            .font_weight(gpui::FontWeight::NORMAL)
            .text_size(px(small))
            .text_color(rgb(p.muted))
            .child(format!("#{number}"));
        let style = label.style().clone();
        Button::new(format!("work-pr-number-{index}"))
            .debug_selector(move || format!("work-pr-number-{index}"))
            .ghost()
            .compact()
            .p_0()
            .h_auto()
            .w(px((chars as f32 * small * 0.61).ceil()))
            .flex_shrink_0()
            .refine_style(&style)
            .accessibility_label(format!("#{number}"))
            .child(label)
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.dispatch(action.clone(), window, cx);
            }))
    }

    fn button(&self, id: String, control: Control, repo_row: bool, cx: &Context<Self>) -> Button {
        let p = crate::theme::Palette::current(cx);
        let run = matches!(
            control.action,
            Action::Emit(WorkSidebarOutcome::RunRepoCommand { .. })
        );
        let add = matches!(control.action, Action::Emit(WorkSidebarOutcome::AddRepo));
        let refresh = matches!(control.label.as_str(), "↻" | "reading…");
        let config = matches!(
            control.action,
            Action::Emit(WorkSidebarOutcome::OpenAgentConfig { .. })
        );
        let mono = run
            || refresh
            || (matches!(control.action, Action::Edit(_)) && control.label == "+ run command")
            || config;
        let color = control_color(&control.action, repo_row, &p);
        let size = if add {
            crate::theme::font_sizes(cx).ui - 2.
        } else if refresh {
            11.
        } else {
            10.
        };
        let tooltip = match control.label.as_str() {
            "↗" => "Open chat",
            "×" => "Remove or dismiss",
            "✎" if matches!(control.action, Action::Rename | Action::Preview(_)) => {
                "Rename workspace"
            }
            "✎" => "Edit run command",
            "▸" => "Expand",
            "▾" => "Collapse",
            "↻" | "reading…" => "Refresh",
            _ => &control.label,
        }
        .to_string();
        let unavailable = match &control.action {
            Action::Confirm(..) | Action::ReviewPr(_) | Action::LocalPr(_) if self.prs_offline => {
                Some(PR_STALE)
            }
            Action::Emit(WorkSidebarOutcome::IndexOlderChats)
                if crate::task_host::actions_offline(cx) =>
            {
                Some(crate::task_host::RECONNECT_AGENT)
            }
            _ => None,
        };
        let tooltip = if let Some(message) = unavailable {
            message.into()
        } else if matches!(
            control.action,
            Action::Emit(WorkSidebarOutcome::OpenEditor { .. })
        ) {
            format!("Open in {}", self.editor_name)
        } else {
            tooltip
        };
        let preview_label = control.label.clone();
        Button::new(id.clone())
            .debug_selector(move || id.clone())
            .ghost()
            .compact()
            .xsmall()
            .px_1()
            .flex_shrink_0()
            .font_family(if mono { "Menlo" } else { ".SystemUIFont" })
            .font_weight(gpui::FontWeight::NORMAL)
            .text_size(px(size))
            .when(config, |button| button.px_0().py(px(2.)))
            .when(add, |button| {
                button
                    .border_1()
                    .border_color(rgb(p.overlay0))
                    .rounded(px(6.))
                    .px(px(8.))
                    .py(px(3.))
                    .h_auto()
            })
            .disabled(unavailable.is_some() || matches!(control.action, Action::Inert))
            .text_color(rgb(color))
            .tooltip(tooltip)
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                let preview = match &control.action {
                    Action::Rename => true,
                    Action::Edit(_) | Action::DismissAuto => true,
                    Action::Emit(outcome) => {
                        outcome.preview_error().is_some()
                            || matches!(
                                outcome,
                                WorkSidebarOutcome::OpenChat { .. }
                                    | WorkSidebarOutcome::GoToChatOwner { .. }
                                    | WorkSidebarOutcome::IndexOlderChats
                            )
                    }
                    _ => false,
                };
                let repo_live = cx
                    .try_global::<crate::workspace_config::LiveWorkspaces>()
                    .is_some();
                let live = match &control.action {
                    Action::Rename | Action::Edit(_) | Action::DismissAuto => repo_live,
                    Action::Emit(outcome) => {
                        (repo_live && outcome.is_repo_edit())
                            || (crate::chat::policy::is_live(cx)
                                && matches!(
                                    outcome,
                                    WorkSidebarOutcome::OpenChat { .. }
                                        | WorkSidebarOutcome::GoToChatOwner { .. }
                                        | WorkSidebarOutcome::IndexOlderChats
                                ))
                    }
                    _ => false,
                };
                this.dispatch(
                    if preview && !live {
                        Action::Preview(preview_label.clone())
                    } else {
                        control.action.clone()
                    },
                    window,
                    cx,
                );
            }))
            .h_auto()
            .accessibility_label(control.label.clone())
            // Button's internal label sets its own size; style the child too.
            .child(
                div()
                    .whitespace_nowrap()
                    .text_size(px(size))
                    .child(control.label),
            )
    }
}

fn chat_mark(index: usize, small: f32, p: &crate::theme::Palette) -> gpui::Div {
    div()
        .debug_selector(move || format!("work-chat-mark-{index}"))
        .font_family(".SystemUIFont")
        .text_size(px(small))
        .text_color(rgb(p.mauve))
        .flex_shrink_0()
        .child("✦")
}

fn repo_name_label(label: gpui::Stateful<gpui::Div>, small: f32) -> gpui::Stateful<gpui::Div> {
    label
        .font_family(".SystemUIFont")
        .text_size(px(small))
        .font_weight(gpui::FontWeight::BOLD)
        .whitespace_nowrap()
}

fn heading_label(
    label: gpui::Stateful<gpui::Div>,
    workspace: bool,
    ui: f32,
    p: &crate::theme::Palette,
) -> gpui::Stateful<gpui::Div> {
    label
        .font_family(".SystemUIFont")
        .font_weight(gpui::FontWeight::BOLD)
        .text_size(px(if workspace { ui } else { ui - 1. }))
        .text_color(rgb(if workspace { p.text } else { p.subtext0 }))
}

fn row_badge(
    index: usize,
    badge_index: usize,
    badge: String,
    chat: bool,
    heading_size: Option<f32>,
    p: &crate::theme::Palette,
    warning: gpui::Hsla,
) -> gpui::Div {
    let color = if matches!(
        badge.as_str(),
        "conflicts" | "not read" | "changes requested" | "✗"
    ) {
        rgb(p.red).into()
    } else if matches!(badge.as_str(), "draft" | "●") {
        rgb(p.yellow).into()
    } else if badge == "open" || badge == "✓" {
        rgb(p.green).into()
    } else if chat && badge.contains("edit") {
        rgb(p.blue).into()
    } else if badge.contains("dirty") {
        warning
    } else {
        rgb(p.muted).into()
    };
    div()
        .debug_selector(move || format!("work-badge-{index}-{badge_index}"))
        .flex_shrink_0()
        .font_family(if heading_size.is_some() || (chat && badge == "open") {
            ".SystemUIFont"
        } else {
            "Menlo"
        })
        .text_size(px(heading_size.unwrap_or(10.)))
        .text_color(color)
        .child(badge)
}

fn row_detail(
    index: usize,
    detail_index: usize,
    detail: String,
    repo: bool,
    chat: bool,
    small: f32,
    p: &crate::theme::Palette,
) -> gpui::Div {
    let latest = chat && detail.starts_with("↳ ");
    div()
        .debug_selector(move || format!("work-facts-{index}-{detail_index}"))
        .font_family(if repo { "Menlo" } else { ".SystemUIFont" })
        .text_size(px(if latest { small - 1. } else { 10. }))
        .text_color(rgb(if latest { p.subtext0 } else { p.muted }))
        .child(detail)
}

fn age_label(index: usize, age: String, repo: bool, p: &crate::theme::Palette) -> gpui::Div {
    let base = div()
        .debug_selector(move || format!("work-age-{index}"))
        .font_family("Menlo")
        .text_size(px(10.))
        .text_color(rgb(p.muted));
    if repo {
        // Iced's age text wraps between words ("14s" / "ago") when the slot
        // is squeezed: each word is nowrap, the container wraps.
        base.flex()
            .flex_wrap()
            .flex_shrink_1()
            .min_w_0()
            .gap(px(4.))
            .children(
                age.split(' ')
                    .map(|word| div().whitespace_nowrap().child(word.to_string()))
                    .collect::<Vec<_>>(),
            )
    } else {
        base.child(age)
    }
}

fn control_color(action: &Action, repo_row: bool, p: &crate::theme::Palette) -> u32 {
    match action {
        Action::Emit(WorkSidebarOutcome::RunRepoCommand { .. }) => p.green,
        Action::Edit(_)
        | Action::Rename
        | Action::Toggle(_)
        | Action::Inert
        | Action::Emit(WorkSidebarOutcome::RemoveRepo { .. }) => p.muted,
        // Iced draws the repo row's Open in editor in text_muted.
        Action::Emit(WorkSidebarOutcome::OpenEditor { .. }) if repo_row => p.muted,
        Action::Emit(WorkSidebarOutcome::AddRepo) => p.text,
        Action::Emit(WorkSidebarOutcome::Refresh { .. }) => p.muted,
        Action::Preview(label) if label == "✎" => p.muted,
        _ => p.blue,
    }
}

fn marker(expanded: bool) -> &'static str {
    if expanded { "▾" } else { "▸" }
}

impl EventEmitter<WorkSidebarOutcome> for WorkSidebar {}

pub(crate) struct SavedRootsChanged;
impl EventEmitter<SavedRootsChanged> for WorkSidebar {}

impl WorkSidebar {
    fn saved_root_activity(&self) -> Vec<(String, std::time::SystemTime)> {
        self.state
            .borrow()
            .pane(self.workspace.id)
            .into_iter()
            .flat_map(|pane| &pane.summary.coordinators)
            .map(|root| (root.id.clone(), root.active))
            .collect()
    }
}

impl Render for WorkSidebar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        crate::idle_redraw_tests::SIDEBAR_RENDERS
            .set(crate::idle_redraw_tests::SIDEBAR_RENDERS.get() + 1);
        if !crate::safe_mode::active(cx)
            && (!self.has_loaded()
                || self
                    .state
                    .borrow()
                    .pane(self.workspace.id)
                    .is_some_and(|pane| pane.summary_stale))
        {
            self.load(false, cx);
        }
        self.sync_live_prs(cx);
        self.running_chats = self
            .source
            .as_ref()
            .and_then(|source| source.owner.upgrade())
            .map(|owner| owner.read(cx).running_work_chats(cx))
            .unwrap_or_default();
        let p = crate::theme::Palette::current(cx);
        let ui = crate::theme::font_sizes(cx).ui;
        let small = ui - 1.;
        let mut body = div()
            .id("work-sidebar")
            .debug_selector(|| "work-sidebar".into())
            .size_full()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .flex()
            .flex_col()
            .gap_1()
            .px_2()
            .py_2()
            .bg(rgb(p.base))
            .text_color(rgb(p.text))
            .font_family(".SystemUIFont")
            .font_weight(gpui::FontWeight::NORMAL)
            .text_size(px(small))
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    let cancelled = if this.renaming.take().is_some() {
                        this.rename_subscription = None;
                        true
                    } else if this.editing.take().is_some() {
                        this.edit_subscription = None;
                        true
                    } else {
                        false
                    };
                    if cancelled {
                        cx.stop_propagation();
                        cx.notify();
                    }
                }
            }));
        for (index, mut row) in self.rows().into_iter().enumerate() {
            let repo = matches!(row.action, Some(Action::Toggle(Fold::Repo(_))));
            let pr = row.pr_number.is_some();
            let compact = row.small || pr || repo;
            let config = row.controls.iter().any(|c| {
                matches!(
                    c.action,
                    Action::Emit(WorkSidebarOutcome::OpenAgentConfig { .. })
                )
            });
            let mut label = div()
                .id(format!("work-label-{index}"))
                .debug_selector(|| format!("work-label-{index}"))
                .min_w_0();
            if let Some(prefix) = row.repo_prefix {
                let prefix_len = prefix.len();
                label = label.child(
                    gpui::StyledText::new(format!("{prefix}{}", row.label)).with_highlights([(
                        0..prefix_len,
                        gpui::HighlightStyle {
                            color: Some(rgb(p.muted).into()),
                            ..Default::default()
                        },
                    )]),
                );
            } else if row.chat {
                // Iced Text defaults to word wrapping. GPUI's text fallback
                // splits oversized words into glyphs, so keep words atomic.
                // shortcut: whitespace boundaries; use Unicode line-break
                // spans if titles need punctuation/CJK break opportunities.
                label = label.flex().flex_wrap().overflow_hidden().children(
                    row.label
                        .strip_prefix("✦ ")
                        .unwrap()
                        .split_inclusive(char::is_whitespace)
                        .map(|word| {
                            div()
                                .flex_shrink_0()
                                .whitespace_nowrap()
                                .child(word.to_string())
                        })
                        .collect::<Vec<_>>(),
                );
            } else if index == 0 && self.renaming.is_some() {
                label = label.child(Input::new(self.renaming.as_ref().unwrap()).small());
            } else {
                label = label.child(row.label);
            }
            if pr {
                label = label
                    .flex_1()
                    .font_family(".SystemUIFont")
                    .text_size(px(small))
                    .whitespace_normal()
                    .line_clamp(2)
                    .overflow_hidden();
            }
            if row.chat {
                // Iced's title is Fill; the mark, open, fan-out and age take
                // their intrinsic widths first (src/main.rs:40545).
                label = label
                    .flex_1()
                    .min_w_0()
                    .font_family(".SystemUIFont")
                    .text_size(px(small))
                    .whitespace_normal();
            }
            if row.small {
                label = label
                    .when(!config, |label| label.flex_1())
                    .font_family(".SystemUIFont")
                    .text_size(px(10.));
            }
            if row.quiet {
                label = label.text_color(rgb(if row.small { p.subtext0 } else { p.muted }));
            }
            if repo {
                // Iced's name slot never shrinks, wraps or ellipsizes.
                label = repo_name_label(label, small);
            }
            if row.heading {
                label = heading_label(label, index == 0, ui, &p);
            }
            if row.indent {
                // Iced shortens, then lets the branch name wrap in a fill slot.
                label = label.font_family("Menlo").flex_1().whitespace_normal();
            }
            let mut line = div()
                .debug_selector(|| format!("work-line-{index}"))
                .w_full()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(6.));
            if let Some((number, chars)) = row.pr_number {
                line = line.child(self.pr_number_button(
                    index,
                    number,
                    chars,
                    row.pr_link.take().expect("PR number has viewer action"),
                    cx,
                ));
            }
            if row.chat {
                line = line.child(chat_mark(index, small, &p));
            }
            if repo {
                let action = row.action.take().unwrap();
                line = line.child(
                    Button::new(format!("work-name-{index}"))
                        .debug_selector(|| format!("work-name-{index}"))
                        .ghost()
                        .compact()
                        .h_auto()
                        .px(px(2.))
                        .py_0()
                        .flex_shrink_0()
                        .text_color(rgb(p.text))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.dispatch(action.clone(), window, cx);
                        }))
                        .child(label),
                );
            } else if !config {
                line = line.child(label);
            }
            if let Some(run) = row.run {
                line = line.child(self.button(format!("work-run-{index}"), run, repo, cx));
            }
            if row.editor.is_some()
                && let Some((_, input)) = &self.editing
            {
                line = line.child(
                    div()
                        .id("work-run-command-input")
                        .debug_selector(|| "work-run-command-input".into())
                        .w(px(160.))
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(Input::new(input)),
                );
            }
            if !row.heading && !pr && !row.small && !row.chat && !row.indent {
                line = line.child(
                    div()
                        .debug_selector(|| format!("work-space-{index}"))
                        .flex_1(),
                );
            }
            for (badge_index, badge) in row.badges.into_iter().enumerate() {
                line = line.child(row_badge(
                    index,
                    badge_index,
                    badge,
                    row.chat,
                    row.heading.then_some(small - 1.),
                    &p,
                    gpui_component::Theme::global(cx).warning,
                ));
            }
            if row.heading {
                line = line.child(div().flex_1());
            }
            let mut age = row.age;
            // Repo rows group the controls and age in one shrinking slot, like
            // Iced's `actions_slot`; other rows append them to the line.
            let mut actions = div()
                .debug_selector(|| format!("work-actions-{index}"))
                .min_w_0()
                .flex()
                .flex_shrink_1()
                .overflow_hidden()
                .items_center()
                .gap(px(2.));
            // The repo row's × sits beside the disclosure, outside the clipped
            // actions slot, so a narrow sidebar never hides it (TRU-274).
            let mut remove = None;
            for (control_index, control) in row.controls.into_iter().enumerate() {
                if matches!(
                    control.action,
                    Action::Emit(WorkSidebarOutcome::RemoveRepo { .. })
                ) && let Some(age) = age.take()
                {
                    let age = age_label(index, age, repo, &p);
                    if repo {
                        actions = actions.child(age);
                    } else {
                        line = line.child(age);
                    }
                }
                let id = if matches!(
                    control.action,
                    Action::Emit(WorkSidebarOutcome::OpenAgentConfig { .. })
                ) {
                    "work-agent-config".to_string()
                } else {
                    format!("work-control-{index}-{control_index}")
                };
                let is_remove = matches!(
                    control.action,
                    Action::Emit(WorkSidebarOutcome::RemoveRepo { .. })
                );
                let button = self.button(id, control, repo, cx);
                if repo && is_remove {
                    remove = Some(button);
                } else if repo {
                    actions = actions.child(button);
                } else {
                    line = line.child(button);
                }
            }
            if let Some(age) = age {
                let age = age_label(index, age, repo, &p);
                if repo {
                    actions = actions.child(age);
                } else {
                    line = line.child(age);
                }
            }
            if repo {
                line = line.child(actions);
            }
            if repo {
                // Iced constrains wrapping content to a fill slot beside the disclosure.
                line = div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(div().flex_1().min_w_0().overflow_hidden().child(line))
                    .children(remove);
            }
            if let Some(fold) = row.fold {
                let label = if fold == Fold::Focus {
                    if row.expanded { "▴" } else { "▾" }
                } else {
                    marker(row.expanded)
                };
                line = line.child(
                    self.button(
                        format!("work-fold-{index}"),
                        Control {
                            label: label.into(),
                            action: Action::Toggle(fold),
                        },
                        false,
                        cx,
                    )
                    .when(repo || pr, |button| {
                        button
                            .w(px(24.))
                            .debug_selector(move || format!("work-fold-{index}-{label}"))
                    }),
                );
            }
            let mut block = div()
                .w_full()
                .flex_shrink_0()
                .flex()
                .flex_col()
                .rounded_md()
                .px_1()
                .when(config, |block| block.px_0())
                .py(px(if row.small {
                    0.
                } else if compact {
                    3.
                } else {
                    4.
                }))
                .child(line);
            if row.selected {
                block = block
                    .bg(rgb(p.surface))
                    .debug_selector(|| format!("work-selected-{index}"));
            }
            if row.indent {
                block = block.ml_2();
            }
            for (detail_index, detail) in row.details.into_iter().enumerate() {
                block = block.child(row_detail(
                    index,
                    detail_index,
                    detail,
                    repo,
                    row.chat,
                    small,
                    &p,
                ));
            }
            for (detail_index, detail) in row.detail_rows.into_iter().enumerate() {
                let mut line = div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_1()
                    .text_size(px(10.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .whitespace_normal()
                            .child(detail.label),
                    );
                if let Some(age) = detail.age {
                    line = line.child(age);
                }
                for badge in detail.badges {
                    line = line.child(badge);
                }
                for (control_index, control) in detail.controls.into_iter().enumerate() {
                    line = line.child(self.button(
                        format!("work-inline-{index}-{detail_index}-{control_index}"),
                        control,
                        false,
                        cx,
                    ));
                }
                block = block.child(line);
            }
            let mut actions = div().flex().flex_wrap().gap_1();
            for (control_index, control) in row.detail_controls.into_iter().enumerate() {
                actions = actions.child(self.button(
                    format!("work-detail-{index}-{control_index}"),
                    control,
                    false,
                    cx,
                ));
            }
            block = block.child(actions);
            body = if let Some(action) = row.action {
                body.child(
                    Button::new(format!("work-row-{index}"))
                        .ghost()
                        .compact()
                        .w_full()
                        .h_auto()
                        .p_0()
                        .text_color(rgb(p.text))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.dispatch(action.clone(), window, cx)
                        }))
                        .child(block),
                )
            } else {
                body.child(block)
            };
        }
        if let (Some(confirm), Some(focus)) = (&self.confirm, &self.confirm_focus) {
            body = body.child(pr_confirm::view(
                self.confirm_model(confirm),
                focus,
                window,
                cx,
            ));
        }
        body
    }
}

#[cfg(test)]
#[path = "pr_confirm_tests.rs"]
mod pr_confirm_tests;
#[cfg(test)]
#[path = "work_sidebar_tests.rs"]
pub(crate) mod tests;

impl crate::Shell {
    fn repo_error(&self, error: String, cx: &mut Context<Self>) {
        self.owner.update(cx, |owner, cx| {
            owner.error = Some(error);
            cx.notify();
        });
    }

    pub(crate) fn repo_outcome(
        &mut self,
        outcome: &WorkSidebarOutcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use gitterm_core::workspace_config::RepoEdit;
        if let WorkSidebarOutcome::MakeWorkspace { chat } = outcome {
            self.make_chat_workspace(chat, window, cx);
            return;
        }
        if cx
            .try_global::<crate::workspace_config::LiveWorkspaces>()
            .is_none()
        {
            return;
        }
        let workspace = match outcome {
            WorkSidebarOutcome::RemoveRepo { workspace, .. }
            | WorkSidebarOutcome::UndoAutoRepo { workspace, .. }
            | WorkSidebarOutcome::Rename { workspace, .. }
            | WorkSidebarOutcome::DismissAutoRepos { workspace } => {
                let Some(id) = self.owner.read(cx).resolve_workspace_token(*workspace) else {
                    self.repo_error("Workspace is no longer in the saved catalog".into(), cx);
                    return;
                };
                id
            }
            _ => match self.active_workspace(cx) {
                Some(id) => id,
                None => return,
            },
        };
        let saved = match self.owner.read(cx).saved_workspace_for_edit(workspace) {
            Ok(saved) => saved,
            Err(error) => {
                self.repo_error(error, cx);
                return;
            }
        };
        let target = gitterm_core::workspace_config::WorkspaceTarget::of(saved);
        let edit = match outcome {
            WorkSidebarOutcome::AddRepo => {
                self.pick_repo(workspace, target, window, cx);
                return;
            }
            WorkSidebarOutcome::RemoveRepo { repo, .. } => RepoEdit::Remove(vec![repo.clone()]),
            WorkSidebarOutcome::UndoAutoRepo { repos, .. } => RepoEdit::Remove(repos.clone()),
            WorkSidebarOutcome::Rename { name, .. } => RepoEdit::Rename(name.clone()),
            WorkSidebarOutcome::EditRunCommand { repo, command } => RepoEdit::RunCommand {
                dir: repo.clone(),
                draft: command.clone().unwrap_or_default(),
            },
            WorkSidebarOutcome::DismissAutoRepos { .. } => {
                if let Some(sidebar) = self.work_sidebars.get(&workspace) {
                    sidebar.update(cx, |sidebar, cx| {
                        sidebar.dismissed_auto = sidebar.workspace.auto_added.clone();
                        cx.notify();
                    });
                }
                return;
            }
            _ => return,
        };
        self.save_repo_edit(workspace, target, edit, cx);
    }

    fn save_repo_edit(
        &mut self,
        workspace: crate::WorkspaceId,
        target: gitterm_core::workspace_config::WorkspaceTarget,
        edit: gitterm_core::workspace_config::RepoEdit,
        cx: &mut Context<Self>,
    ) {
        let Some(store) = cx
            .try_global::<crate::workspace_config::LiveWorkspaces>()
            .cloned()
        else {
            return;
        };
        if self.owner.read(cx).workspace_save_pending {
            return;
        }
        let renamed = matches!(&edit, gitterm_core::workspace_config::RepoEdit::Rename(_));
        let uid = match self.owner.read(cx).saved_workspace_for_edit(workspace) {
            Ok(saved) if target.matches(saved) => saved.workspace_uid.clone(),
            Ok(_) => {
                self.repo_error("Workspace changed while this action was open".into(), cx);
                return;
            }
            Err(error) => {
                self.repo_error(error, cx);
                return;
            }
        };
        let alias = if let gitterm_core::workspace_config::RepoEdit::Rename(draft) = &edit {
            match self.owner.read(cx).prepare_rename_alias(&target, draft) {
                Ok(alias) => alias,
                Err(error) => {
                    self.repo_error(format!("Save workspace identity: {error:#}"), cx);
                    return;
                }
            }
        } else {
            None
        };
        let pending = self.owner.update(cx, |owner, cx| {
            owner.begin_workspace_save();
            cx.notify();
            renamed.then(|| owner.register_workspace_rename(workspace))
        });
        let root = store.0.root().to_path_buf();
        let work = cx.background_executor().spawn(async move {
            if !renamed && store.0.uses_agent_catalog() {
                let result = uid
                    .ok_or_else(|| "Workspace has no owning catalog identity".into())
                    .and_then(|workspace_uid| {
                        store
                            .0
                            .catalog_action(gitterm_core::remote::catalog::Mutation::EditRepo {
                                workspace_uid,
                                edit,
                            })
                            .wait_ordered()
                            .map(|(order, (_, file))| (order, file))
                    });
                return (result, None);
            }
            let aliases = if let Some((aliases, receipt)) = alias {
                if let Err(error) = crate::preview::finish(Ok(receipt)).await {
                    return (Err(format!("Save workspace identity: {error:#}")), None);
                }
                Some(aliases)
            } else {
                None
            };
            let result = store
                .0
                .transact_workspaces_with_order(
                    move |file| {
                        let index = target.index(file)?;
                        match edit {
                            gitterm_core::workspace_config::RepoEdit::Rename(name) => {
                                gitterm_core::workspace_config::rename_workspace(
                                    &mut file.workspaces[index].name,
                                    &name,
                                );
                            }
                            #[cfg(test)]
                            edit => file.edit_repo(&target, edit)?,
                            #[cfg(not(test))]
                            _ => {
                                return Err(
                                    "The owning agent's workspace catalog is unavailable".into()
                                );
                            }
                        }
                        Ok(index)
                    },
                    move |file, index, order| {
                        if let Some(pending) = pending {
                            let _ = pending.set((order, file.workspaces[index].clone()));
                        }
                        file.clone()
                    },
                )
                .wait_ordered();
            (result, aliases)
        });
        cx.spawn(async move |shell, cx| {
            let (result, aliases) = work.await;
            _ = shell.update(cx, |shell, cx| {
                let saved = shell.owner.update(cx, |owner, cx| {
                    if let Some(aliases) = aliases {
                        owner.install_aliases(aliases);
                    }
                    let order = match result {
                        Ok(ack) => {
                            let order = ack.0;
                            owner.apply_desktop_ack(&root, ack, cx);
                            Ok(order)
                        }
                        Err(error) => Err(error),
                    };
                    if renamed {
                        owner.finish_workspace_rename(order.as_ref().ok().copied(), cx);
                    } else {
                        owner.finish_workspace_save(cx);
                    }
                    order
                });
                match saved {
                    Ok(_) => shell.work_catalog_saved(cx),
                    Err(error) => shell.repo_error(error, cx),
                }
            });
        })
        .detach();
    }

    pub(crate) fn repo_document_saved(
        &mut self,
        root: &std::path::Path,
        acknowledgement: crate::workspace_config::WorkspaceAcknowledgement,
        cx: &mut Context<Self>,
    ) {
        self.owner.update(cx, |owner, cx| {
            owner.apply_desktop_ack(root, acknowledgement, cx)
        });
    }

    pub(super) fn work_catalog_saved(&mut self, cx: &mut Context<Self>) {
        let source = cx.global::<IcedWorkSource>().clone();
        for state in &mut self.workspaces {
            if let Some(saved) = self.owner.read(cx).iced_workspace(state.workspace.id) {
                state.workspace.name = saved.name.clone();
            }
        }
        if let Some(sheet) = &self.settings_sheet {
            let id = sheet.read(cx).workspace_id;
            if let Some(name) = id
                .and_then(|id| self.owner.read(cx).iced_workspace(id))
                .map(|saved| saved.name.clone())
            {
                sheet.update(cx, |sheet, cx| sheet.saved_name(name, cx));
            }
        }
        let active = self.active_workspace(cx);
        for (&id, sidebar) in &self.work_sidebars {
            sidebar.update(cx, |sidebar, cx| {
                sidebar.catalog_generation += 1;
                sidebar.source = Some(source.clone());
                // Invalidate the read, not the displayed snapshot. The quick
                // pass has no branch discovery, just like Iced's summary rebuild.
                // The completed full read replaces these retained rows.
                sidebar.loaded_at = None;
                sidebar.loading = false;
                if let Some(saved) = source.saved(sidebar.workspace.id, cx) {
                    sidebar.workspace.name = saved.name.clone();
                    sidebar.workspace.owned_chats = saved.chats.clone();
                    sidebar.workspace.open_chats = saved
                        .tabs
                        .iter()
                        .filter_map(|t| t.chat_session_id.clone())
                        .collect();
                    sidebar.workspace.removed =
                        saved.repos_removed.iter().map(PathBuf::from).collect();
                }
                if active == Some(id) {
                    cx.notify();
                }
            });
        }
        cx.notify();
    }

    fn pick_repo(
        &mut self,
        workspace: crate::WorkspaceId,
        target: gitterm_core::workspace_config::WorkspaceTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::{
            folder_picker::{FolderPicker, FolderPickerOutcome, PickerFacts},
            workspace_sheet::FolderPickerPurpose,
        };
        if let Some(home) = dirs::home_dir() {
            self.remote
                .homes
                .borrow_mut()
                .entry(None)
                .or_insert_with(|| home.to_string_lossy().into_owned());
        }
        let remotes = self.reload_remotes(cx);
        let owner = self.owner.read(cx);
        let saved = owner
            .iced_catalog()
            .map(|c| c.workspaces())
            .unwrap_or_default();
        let find = self.find_state.borrow();
        let recents = std::iter::once(None).chain(remotes.iter().map(|r| Some(r.id.clone())))
            .map(|machine| {
                let open: Vec<PathBuf> = saved.iter().filter_map(|w| match (&w.location, &machine) {
                    (Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent { remote_id, root, .. }), Some(id)) if remote_id == id => Some(root.into()),
                    (Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent { .. }), _) => None,
                    (_, None) if !w.is_legacy_remote() => Some((&w.dir).into()),
                    _ => None,
                }).collect();
                let entries = find.index(&machine).map(|i| i.entries.as_slice()).unwrap_or_default();
                (machine, gitterm_core::folder_picker::recents(entries, &open, usize::MAX))
            }).collect();
        drop(find);
        let picker = cx.new(|cx| {
            FolderPicker::new(
                FolderPickerPurpose::AddRepo(workspace.token()),
                None,
                PickerFacts {
                    remotes,
                    client: self.remote.client.clone(),
                    homes: self.remote.homes.clone(),
                    last_dirs: self.remote.last_dirs.clone(),
                    recents,
                    start_hint: None,
                },
                window,
                cx,
            )
        });
        let subscription = cx.subscribe_in(
            &picker,
            window,
            move |shell, _, outcome: &FolderPickerOutcome, window, cx| {
                match outcome {
                    FolderPickerOutcome::Confirm {
                        remote_id: None,
                        dir,
                        ..
                    } => {
                        shell
                            .remote
                            .last_dirs
                            .borrow_mut()
                            .insert(None, dir.clone());
                        shell.add_picked_repo(workspace, target.clone(), dir.into(), cx);
                    }
                    FolderPickerOutcome::Confirm {
                        remote_id: Some(id),
                        ..
                    } => {
                        shell.repo_error(
                            format!("a repo on {id} cannot join; repos join from this Mac"),
                            cx,
                        );
                    }
                    FolderPickerOutcome::NativeDialog { purpose } => {
                        let response = cx.prompt_for_paths(gpui::PathPromptOptions {
                            files: false,
                            directories: true,
                            multiple: false,
                            prompt: Some(
                                crate::folder_picker::native_dialog_title(*purpose).into(),
                            ),
                        });
                        let target = target.clone();
                        cx.spawn(async move |shell, cx| {
                            let picked = response.await;
                            _ = shell.update(cx, |shell, cx| match picked {
                                Ok(Ok(Some(paths))) => {
                                    if let Some(path) = paths.first() {
                                        shell.add_picked_repo(workspace, target, path.clone(), cx);
                                    }
                                }
                                Ok(Ok(None)) => {}
                                Ok(Err(error)) => {
                                    shell.repo_error(format!("Pick folder: {error}"), cx)
                                }
                                Err(error) => shell.repo_error(format!("Pick folder: {error}"), cx),
                            });
                        })
                        .detach();
                    }
                    FolderPickerOutcome::ConnectMachine => {
                        shell.open_connect_form(window, cx);
                        return;
                    }
                    FolderPickerOutcome::MachineSelected(_) | FolderPickerOutcome::Cancel => {}
                }
                shell.drop_folder_picker(window, cx);
                shell.cover_sheet(false, window, cx);
                cx.notify();
            },
        );
        self.remote.picker_return_focus = Some(self.focus.clone());
        self.remote.picker = Some((picker, subscription));
        self.cover_sheet(true, window, cx);
        self.watch_picker_recents(window, cx);
        cx.notify();
    }

    fn add_picked_repo(
        &mut self,
        workspace: crate::WorkspaceId,
        target: gitterm_core::workspace_config::WorkspaceTarget,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        if cx
            .try_global::<crate::workspace_config::LiveWorkspaces>()
            .is_some_and(|store| store.0.uses_agent_catalog())
        {
            self.save_repo_edit(
                workspace,
                target,
                gitterm_core::workspace_config::RepoEdit::Add {
                    dir: path,
                    detected_command: None,
                },
                cx,
            );
            return;
        }
        #[cfg(not(test))]
        self.repo_error(
            "The owning agent's workspace catalog is unavailable".into(),
            cx,
        );
        #[cfg(test)]
        {
            let query = crate::content::client::FolderQuery::for_app(cx);
            cx.spawn(async move |shell, cx| {
                let result = async {
                    let query = query?;
                    let fixture_command = match &query {
                        crate::content::client::FolderQuery::Fixture(_) => {
                            gitterm_core::workspace_config::detect_run_command(&path)
                        }
                        _ => None,
                    };
                    let mut rows = query.read(vec![path.clone()], None).await?;
                    let dir = rows
                        .remove(&path)
                        .filter(|fact| fact.is_directory == Some(true))
                        .and_then(|row| row.canonical_path)
                        .ok_or("The selected folder is unavailable")?;
                    Ok(gitterm_core::workspace_config::RepoEdit::Add {
                        dir: dir.into(),
                        // The catalog mutation detects the run command on the host.
                        detected_command: fixture_command,
                    })
                }
                .await;
                _ = shell.update(cx, |shell, cx| match result {
                    Ok(edit) => shell.save_repo_edit(workspace, target, edit, cx),
                    Err(error) => shell.repo_error(error, cx),
                });
            })
            .detach();
        }
    }
}

impl crate::Shell {
    pub(crate) fn make_chat_workspace(
        &mut self,
        chat: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !crate::chat::policy::is_live(cx) {
            self.repo_error("Make workspace · not available in preview".into(), cx);
            return;
        }
        let indexed = self
            .find_state
            .borrow()
            .index(&None)
            .and_then(|i| i.entries.iter().find(|e| e.id == chat))
            .cloned()
            .or_else(|| {
                self.work_sidebars.values().find_map(|s| {
                    s.read(cx)
                        .indexed_chats()
                        .iter()
                        .find(|e| e.id == chat)
                        .cloned()
                })
            });
        let Some(entry) = indexed else {
            self.repo_error(
                format!("Cannot make workspace from {chat}: not in this Mac's index"),
                cx,
            );
            return;
        };
        if self.owner.read(cx).iced_catalog().is_some_and(|c| {
            c.workspaces()
                .iter()
                .chain(c.closed())
                .any(|w| w.chats.contains(&entry.id))
        }) {
            self.go_to_chat_owner(&chats::ChatRef::local(chat), window, cx);
            return;
        }
        #[cfg(test)]
        let home = self.find_home.clone();
        #[cfg(not(test))]
        let home = dirs::home_dir();
        let Some(home) = home else {
            self.repo_error("no home directory to put ~/Work in".into(), cx);
            return;
        };
        if entry.root_id.is_some() {
            self.repo_error("A child chat folds under its coordinator".into(), cx);
            return;
        }
        self.save_chat_workspace(
            ChatWorkspaceSave::Make {
                root: entry.id.clone(),
                name: summary::workspace_name_from_title(&entry.title),
                parent: home.join("Work"),
            },
            entry.id,
            window,
            cx,
        );
    }

    pub(crate) fn save_chat_workspace(
        &mut self,
        edit: ChatWorkspaceSave,
        shown: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let made = matches!(&edit, ChatWorkspaceSave::Make { .. });
        if !crate::chat::policy::is_live(cx) {
            self.repo_error(
                format!(
                    "{} · not available in preview",
                    if made {
                        "Make workspace"
                    } else {
                        "Add to workspace"
                    }
                ),
                cx,
            );
            return;
        }
        let Some(store) = cx
            .try_global::<crate::workspace_config::LiveWorkspaces>()
            .cloned()
        else {
            self.repo_error("Live workspace persistence owner unavailable".into(), cx);
            return;
        };
        if self.owner.read(cx).workspace_save_pending {
            return;
        }
        let root_chat = match &edit {
            ChatWorkspaceSave::Make { root, .. } | ChatWorkspaceSave::Add { root, .. } => {
                root.clone()
            }
        };
        // Legacy tab IDs include their old position. Retain each pane's DTO
        // before removal changes those positions in the published catalog.
        for workspace in &self.workspaces {
            if let Some(saved) = self
                .owner
                .read(cx)
                .iced_workspace(workspace.workspace.id)
                .cloned()
            {
                let imported = self.owner.read(cx).iced_sessions(workspace.workspace.id);
                for (tab, session) in saved.tabs.iter().zip(imported) {
                    if let Some(pane) = workspace.panes.get(&crate::session_pane_id(session.id)) {
                        pane.update(cx, |pane, _| {
                            if pane.imported_tab.is_none() {
                                pane.imported_tab = Some(tab.clone());
                            }
                            if pane.chat_session_id.is_none() {
                                pane.chat_session_id = tab.chat_session_id.clone();
                            }
                        });
                    }
                }
            }
        }
        // Capture hosts before publishing the new ownership lists.
        let mut moving = vec![];
        for id in std::iter::once(&root_chat).chain((shown != root_chat).then_some(&shown)) {
            for workspace in &self.workspaces {
                if let Some(saved) = self.owner.read(cx).iced_workspace(workspace.workspace.id)
                    && saved.remote_session.is_none()
                    && saved.location.as_ref().is_none_or(|l| {
                        matches!(
                            l,
                            gitterm_core::remote::config::WorkspaceLocationConfig::Local { .. }
                        )
                    })
                    && let Some(session) = workspace.sessions.iter().find(|s| {
                        self.find_conversation(workspace, s, cx).as_ref()
                            == Some(&chats::ChatRef::local(id))
                    })
                {
                    let acp = saved
                        .tabs
                        .iter()
                        .find(|tab| {
                            tab.acp_agent().is_some() && tab.chat_session_id.as_deref() == Some(id)
                        })
                        .cloned();
                    moving.push((workspace.workspace.id, session.id, saved.clone(), acp));
                    break;
                }
            }
        }
        self.owner.update(cx, |o, _| o.begin_workspace_save());
        let owner = self.owner.downgrade();
        let folder_query = made.then(|| crate::content::client::FolderQuery::for_app(cx));
        let chat = shown.clone();
        let recovery_store = store.0.clone();
        let save = cx.background_executor().spawn(async move {
            let (edit, claim) = match edit {
                ChatWorkspaceSave::Make { root, name, parent } => {
                    let client = folder_query.expect("Make workspace folder query")?;
                    let folder = client
                        .create_workspace_folder(parent.clone(), &name)
                        .await
                        .map_err(
                            |error| match error.strip_prefix("Create workspace folder: ") {
                                Some(error) => format!(
                                    "cannot create a folder in {}: {error}",
                                    parent.display()
                                ),
                                None => error,
                            },
                        )?;
                    let directory = PathBuf::from(&folder.directory);
                    let edit = ChatWorkspaceEdit::Make {
                        root,
                        name,
                        directory,
                    };
                    (edit, Some((client, folder)))
                }
                ChatWorkspaceSave::Add { root, target } => {
                    (ChatWorkspaceEdit::Add { root, chat, target }, None)
                }
            };
            let saved = store
                .0
                .transact_chat_workspace(
                    made,
                    move |file| file.chat_workspace(edit)?.index(file),
                    |file, index| (file.clone(), file.workspaces[index].clone()),
                )
                .wait_ordered();
            if let Some((client, folder)) = claim {
                let rollback = saved.as_ref().map_or(true, |(_, (_, workspace))| {
                    workspace.dir != folder.directory
                });
                client
                    .finish_workspace_folder(folder.creation_id, rollback)
                    .await;
            }
            saved
        });
        cx.spawn_in(window, async move |shell, cx| {
            let acp_move = moving.iter().any(|(_, _, _, acp)| acp.is_some());
            let (result, recovered) = match save.await {
                Ok((order, (file, target))) => {
                    let result = crate::owner::WorkspaceOwner::reconcile_chat_move(
                        &owner,
                        &recovery_store,
                        (order, file),
                        cx,
                    )
                    .await
                    .map(|()| target);
                    (result, false)
                }
                Err(error) if acp_move => {
                    let receipt = recovery_store.committed_workspaces();
                    let recovery = cx
                        .background_executor()
                        .spawn(async move { receipt.wait_ordered() })
                        .await;
                    let recovery = match recovery {
                        Ok(ack) => {
                            crate::owner::WorkspaceOwner::reconcile_chat_move(
                                &owner,
                                &recovery_store,
                                ack,
                                cx,
                            )
                            .await
                        }
                        Err(error) => Err(error),
                    };
                    match recovery {
                        Ok(()) => (Err(error), true),
                        Err(recovery_error) => (
                            Err(format!(
                                "{error}. Could not reconcile the saved move: {recovery_error}"
                            )),
                            false,
                        ),
                    }
                }
                Err(error) => (Err(error), false),
            };
            _ = shell.update_in(cx, |shell, window, cx| {
                shell.owner.update(cx, |o, cx| o.finish_workspace_save(cx));
                let requested = match result {
                    Ok(target) => shell.owner.update(cx, |owner, cx| {
                        owner.claim_chat_workspace(&target, made, cx)
                    }),
                    Err(error) => {
                        shell.repo_error(error, cx);
                        if !recovered {
                            return;
                        }
                        None
                    }
                };
                let committed = requested.is_some();
                let mut moved = None;
                let mut destination = requested;
                for (from, session, previous, acp) in moving {
                    let current = if let Some(acp) = acp {
                        let Some(uid) = acp.session_uid.as_deref() else {
                            continue;
                        };
                        let host = format!("acp-{uid}");
                        let resolved = cx.try_global::<IcedWorkSource>().and_then(|source| {
                            let (row, _) = crate::remote_workspaces::saved_acp_tab(
                                &source.workspaces,
                                uid,
                                &host,
                                acp.chat_session_id.as_deref(),
                            )
                            .ok()??;
                            Some(source.workspaces[row].clone())
                        });
                        resolved.and_then(|row| {
                            let target = shell.owner.update(cx, |owner, cx| {
                                owner.claim_chat_workspace(&row, false, cx)
                            })?;
                            Some((target, row))
                        })
                    } else {
                        requested.and_then(|target| {
                            Some((target, shell.owner.read(cx).iced_workspace(target)?.clone()))
                        })
                    };
                    let Some((target, row)) = current else {
                        continue;
                    };
                    if from != target {
                        if let Err(error) = shell.mount_workspace(target, window, cx) {
                            if let Some(pane) = shell
                                .workspaces
                                .iter()
                                .find(|w| w.workspace.id == from)
                                .and_then(|w| w.panes.get(&crate::session_pane_id(session)))
                                && let crate::pane::PaneContent::PreviewChat(chat) =
                                    &pane.read(cx).content
                            {
                                chat.clone().update(cx, |chat, _| {
                                    chat.rebind_live_workspace(&previous, &row)
                                });
                            }
                            shell.repo_error(format!("Open workspace: {error:#}"), cx);
                            continue;
                        }
                        if !shell.move_chat_session(
                            (from, session, &previous),
                            target,
                            &row,
                            window,
                            cx,
                        ) {
                            continue;
                        }
                    } else if !committed {
                        continue;
                    }
                    destination = Some(target);
                    moved = Some(session);
                }
                let Some(destination) = destination else {
                    return;
                };
                if let Err(error) = shell.mount_workspace(destination, window, cx) {
                    shell.repo_error(format!("Open workspace: {error:#}"), cx);
                    return;
                }
                if made || moved.is_some() {
                    shell.select_workspace_id(destination, window, cx);
                    if let Some(session) = moved {
                        shell.select_session_id(session, window, cx);
                    } else if let Err(error) = shell.resume_indexed_chat(
                        &chats::ChatRef::local(&shown),
                        None,
                        crate::find_sidebar::ResumeMode::Chat,
                        Some(destination),
                        window,
                        cx,
                    ) {
                        shell.repo_error(format!("Resume chat: {error:#}"), cx);
                    }
                }
                shell.refresh_saved_facts(cx);
                shell.ensure_work_sidebars(window, cx);
                shell.work_catalog_saved(cx);
                if made {
                    if let Some(state) = shell
                        .workspaces
                        .iter_mut()
                        .find(|w| w.workspace.id == destination)
                    {
                        state.store.regions.sidebar_mode = crate::SidebarMode::Work;
                    }
                    shell.sync_git_visibility(false, cx);
                    if let Some(sidebar) = shell.work_sidebars.get(&destination) {
                        sidebar.update(cx, |s, cx| s.dispatch(Action::Rename, window, cx));
                    }
                }
                shell.refresh_find(window, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn move_chat_session(
        &mut self,
        host: (
            crate::WorkspaceId,
            crate::SessionId,
            &gitterm_core::workspace_config::WorkspaceConfig,
        ),
        to: crate::WorkspaceId,
        next: &gitterm_core::workspace_config::WorkspaceConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let (from, session, previous) = host;
        let id = crate::session_pane_id(session);
        let Some(source) = self.workspaces.iter_mut().find(|w| w.workspace.id == from) else {
            return false;
        };
        let Some(at) = source.sessions.iter().position(|s| s.id == session) else {
            return false;
        };
        let Some(pane) = source.panes.remove(&id) else {
            return false;
        };
        let session_info = source.sessions.remove(at);
        if source.active_session == Some(session) {
            source.active_session = source
                .sessions
                .get(at)
                .or(source.sessions.last())
                .map(|s| s.id);
        }
        source
            .dock
            .update(cx, |dock, cx| dock.remove_panel(pane.clone(), window, cx));
        crate::save_layout(source, cx);
        let conversation =
            pane.read(cx)
                .chat_session_id
                .clone()
                .or_else(|| match &pane.read(cx).content {
                    crate::pane::PaneContent::PreviewChat(chat) => chat.read(cx).chat_session_id(),
                    _ => None,
                });
        let duplicates: Vec<_> = self
            .workspaces
            .iter()
            .find(|w| w.workspace.id == to)
            .into_iter()
            .flat_map(|w| {
                w.sessions.iter().filter_map(|s| {
                    self.find_conversation(w, s, cx)
                        .filter(|id| conversation.as_deref() == Some(&id.id))
                        .map(|_| s.id)
                })
            })
            .collect();
        pane.update(cx, |pane, cx| {
            pane.workspace = to;
            if let crate::pane::PaneContent::PreviewChat(chat) = &pane.content {
                chat.update(cx, |chat, cx| {
                    chat.move_workspace(previous, next, to);
                    chat.bind_tab_context(to, session, cx);
                });
            }
        });
        let saved_index = conversation.as_deref().and_then(|conversation| {
            self.owner.update(cx, |owner, _| {
                owner.transfer_saved_tab(from, to, session, conversation)
            })
        });
        let target = self
            .workspaces
            .iter_mut()
            .find(|w| w.workspace.id == to)
            .expect("mounted target");
        // A just-mounted workspace has placeholders for the saved moved tabs.
        // Keep the original entity/process instead of leaving a second view.
        for duplicate in duplicates {
            let duplicate_id = crate::session_pane_id(duplicate);
            if let Some(placeholder) = target.panes.remove(&duplicate_id) {
                target
                    .dock
                    .update(cx, |dock, cx| dock.remove_panel(placeholder, window, cx));
            }
            target.sessions.retain(|s| s.id != duplicate);
            self.registry.borrow_mut().remove(&duplicate_id);
        }
        let resume = matches!(
            pane.read(cx).content,
            crate::pane::PaneContent::IcedSession(_)
        )
        .then(|| pane.read(cx).imported_tab.clone())
        .flatten()
        .filter(|tab| tab.tab_kind.as_deref() == Some("agent"));
        if let Some(index) = saved_index {
            let hint =
                crate::layout::imported_tab_layout_id(&target.workspace.layout_key, next, index);
            target.store.bind_session(hint, session);
        }
        target.sessions.push(session_info);
        target.active_session = Some(session);
        target.panes.insert(id, pane);
        crate::save_layout(target, cx);
        if self
            .workspaces
            .iter()
            .any(|w| w.workspace.id == from && w.sessions.is_empty())
        {
            let replacement = self.owner.read(cx).iced_workspace(from).and_then(|saved| {
                self.owner
                    .read(cx)
                    .iced_sessions(from)
                    .first()
                    .cloned()
                    .zip(saved.tabs.first().cloned())
            });
            if let Some((info, tab)) = replacement {
                let pane_id = crate::session_pane_id(info.id);
                let data = self.data.clone();
                let pane = cx.new(|cx| {
                    crate::Pane::new(
                        pane_id.clone(),
                        info.title.clone(),
                        crate::pane::PaneKind::IcedSession("Shell".into()),
                        from,
                        data,
                        window,
                        cx,
                    )
                    .with_runtime_session(info.id)
                });
                pane.update(cx, |pane, _| pane.imported_tab = Some(tab));
                self.registry
                    .borrow_mut()
                    .insert(pane_id.clone(), pane.downgrade());
                self._subscriptions
                    .push(crate::sessions::subscribe(&pane, window, cx));
                self._subscriptions.push(cx.observe_in(
                    &pane,
                    window,
                    |shell, pane, window, cx| {
                        shell.wake_terminal(pane.clone(), window, cx);
                        cx.notify();
                    },
                ));
                let source = self
                    .workspaces
                    .iter_mut()
                    .find(|w| w.workspace.id == from)
                    .expect("source workspace");
                source.active_session = Some(info.id);
                source.sessions.push(info);
                source.panes.insert(pane_id, pane);
                crate::save_layout(source, cx);
            }
        }
        self.restore_live_workspace_sessions(from, window, cx);
        if let Some(tab) = resume
            && let Err(error) = self.mount_live_chat(to, tab, Some(session), false, window, cx)
        {
            self.repo_error(format!("Resume moved chat: {error:#}"), cx);
        }
        true
    }
}

impl crate::Shell {
    pub(crate) fn sync_work_watch(&mut self, cx: &mut Context<Self>) {
        let shown = self.active_workspace(cx).filter(|&id| {
            let regions = &self.workspace(id).store.regions;
            self.work_sidebars.contains_key(&id)
                && regions.sidebar_mode == crate::SidebarMode::Work
                && !regions.sidebar_collapsed
                && !crate::safe_mode::active(cx)
        });
        if self.visible_work_sidebar == shown {
            if let Some(id) = shown
                && let Some(sidebar) = self.work_sidebars.get(&id)
            {
                let generation = self.owner.read(cx).repo_scope_generation;
                sidebar.update(cx, |view, cx| {
                    if view.repo_scope_generation != Some(generation) {
                        view.sync_repo_watch(cx);
                        view.sync_work_find(cx);
                    }
                    if view.documents_scope != view.documents_workspace_uid(cx) {
                        view.set_work_visible(true, cx);
                    }
                });
            }
            return;
        }
        if let Some(id) = self.visible_work_sidebar
            && let Some(sidebar) = self.work_sidebars.get(&id)
        {
            sidebar.update(cx, |view, cx| view.set_work_visible(false, cx));
        }
        self.visible_work_sidebar = shown;
        if let Some(id) = shown
            && let Some(sidebar) = self.work_sidebars.get(&id)
        {
            sidebar.update(cx, |view, cx| view.set_work_visible(true, cx));
        }
    }
}
