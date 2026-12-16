//! Read-only view facts. Live data reads the application owner on the GPUI thread.
use gpui::App;

/// Read-only roster facts from the resolved Iced catalog, never the preview's
/// own config directory. Keep tasks outside the chat's home workspace too:
/// workers can run in another repository or worktree.
#[derive(Default, Clone)]
pub(crate) struct RosterFacts {
    pub tasks: Vec<gitterm_core::tasks::TaskRecord>,
    pub workspace_tasks: std::collections::HashMap<WorkspaceId, std::collections::HashSet<String>>,
    pub workers: Vec<gitterm_core::tasks::Delegation>,
    pub tabs: Vec<gitterm_core::workspace_config::WorkspaceTabConfig>,
}
impl PartialEq for RosterFacts {
    fn eq(&self, other: &Self) -> bool {
        self.tasks == other.tasks
            && self.workspace_tasks == other.workspace_tasks
            && self.workers == other.workers
            && serde_json::to_value(&self.tabs).expect("serialize roster tabs")
                == serde_json::to_value(&other.tabs).expect("serialize roster tabs")
    }
}
impl RosterFacts {
    #[cfg(test)]
    pub(crate) fn worker_tab(
        &self,
        task_id: &str,
        session: Option<&str>,
    ) -> gitterm_core::delegations::WorkerTab {
        self.worker_tab_with_tasks(task_id, session, &self.tasks)
    }

    pub(crate) fn worker_tab_with_tasks(
        &self,
        task_id: &str,
        session: Option<&str>,
        tasks: &[gitterm_core::tasks::TaskRecord],
    ) -> gitterm_core::delegations::WorkerTab {
        use gitterm_core::{delegations::WorkerTab, tasks::TaskLifecycle};
        if !self.tabs.iter().any(|tab| {
            tab.task_id.as_deref() == Some(task_id)
                && session.is_none_or(|id| tab.task_session_id.as_deref() == Some(id))
        }) {
            WorkerTab::Closed
        } else if tasks
            .iter()
            .any(|task| task.task_id == task_id && task.lifecycle == TaskLifecycle::WaitingForInput)
        {
            WorkerTab::AwaitingInput
        } else {
            WorkerTab::Idle
        }
    }

    #[cfg(test)]
    pub(crate) fn read_from(source: &std::path::Path) -> anyhow::Result<Self> {
        let catalog = crate::workspace_config::IcedCatalog::read(source)?;
        Self::read(&catalog, &TaskSource::iced(source))
    }
    /// The owner supplies the bound rows. Only tasks are read from disk here.
    pub(crate) fn read(
        catalog: &crate::workspace_config::IcedCatalog,
        tasks: &TaskSource,
    ) -> anyhow::Result<Self> {
        let store = tasks.load()?;
        let mut paths = CanonicalPathMemo::default();
        Ok(Self {
            tasks: store.tasks().to_vec(),
            workspace_tasks: workspace_task_ids(catalog.open(), store.tasks(), &mut paths),
            workers: store.delegations().iter().rev().cloned().collect(),
            tabs: catalog
                .open()
                .map(|(_, workspace)| workspace)
                .filter(|w| {
                    !w.is_legacy_remote()
                        && crate::workspace_config::workspace_remote_id(w).is_none()
                })
                .flat_map(|w| w.tabs.iter().cloned())
                .collect(),
        })
    }
}

fn workspace_task_ids<'a>(
    workspaces: impl Iterator<
        Item = (
            WorkspaceId,
            &'a gitterm_core::workspace_config::WorkspaceConfig,
        ),
    >,
    tasks: &[gitterm_core::tasks::TaskRecord],
    paths: &mut CanonicalPathMemo,
) -> std::collections::HashMap<WorkspaceId, std::collections::HashSet<String>> {
    workspaces
        .map(|(id, workspace)| {
            (
                id,
                tasks
                    .iter()
                    .filter(|task| task_in_workspace(task, workspace, paths))
                    .map(|task| task.task_id.clone())
                    .collect(),
            )
        })
        .collect()
}

/// Where the panes read tasks and delegations (H5b B8b): the preview task
/// host's store when the host runs, else Iced's `tasks.json`, read-only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TaskSource {
    /// Admitted Live root: index loads may persist missed workspace PRs.
    Live(std::path::PathBuf),
    /// Agent-owned tasks and PRs: catalog reads never catch up PR facts or
    /// load PR state from disk; LivePrs supplies the stream projection.
    Mirror(Option<std::path::PathBuf>),
    /// The host store's own file under the preview root. B4 seeds it from
    /// Iced's file (re-seeded every 2 s, replaced only by an atomic rename of
    /// a validated copy) and loads the host's store from it, so loading it
    /// reads the host's snapshot. A path, not a clone: `TaskStore` is not
    /// `Clone` and the readers run on the background executor.
    Host(std::path::PathBuf),
    /// Iced's own file: only when the host did not start.
    Iced(std::path::PathBuf),
}
impl TaskSource {
    /// Resolve on the GPUI thread, then load where the reader runs.
    /// `iced_config` is Iced's config root, used only when the host is down.
    pub(crate) fn resolve(iced_config: &std::path::Path, cx: &App) -> Self {
        if let Some(live) = cx.try_global::<crate::pr_live::LivePrs>() {
            return if live.is_mirror() {
                let path = crate::task_panel::host(cx)
                    .and_then(|host| host.store().as_ref())
                    .map(|store| store.path().to_owned())
                    .filter(|path| !path.as_os_str().is_empty());
                Self::Mirror(path)
            } else {
                Self::Live(live.root.join("tasks.json"))
            };
        }
        static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        Self::choose(crate::task_panel::host(cx), iced_config, &LOGGED, |line| {
            eprintln!("{line}")
        })
    }
    pub(crate) fn choose(
        host: Option<&gitterm_core::task_host::TaskHost>,
        iced_config: &std::path::Path,
        logged: &std::sync::atomic::AtomicBool,
        log: impl FnOnce(&str),
    ) -> Self {
        match host.and_then(|host| host.store().as_ref()) {
            Some(store) if store.path().as_os_str().is_empty() => Self::Mirror(None),
            Some(store) => Self::Host(store.path().to_owned()),
            None => {
                if !logged.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    log(
                        "GPUI panes read Iced's tasks.json directly: the preview task host is not running (see its startup error)",
                    );
                }
                Self::iced(iced_config)
            }
        }
    }
    pub(crate) fn iced(iced_config: &std::path::Path) -> Self {
        Self::Iced(gitterm_core::tasks::TaskStore::path_for_config_root(
            iced_config,
        ))
    }
    pub(crate) fn load(
        &self,
    ) -> Result<gitterm_core::tasks::TaskStore, gitterm_core::tasks::TaskStoreError> {
        match self {
            Self::Mirror(Some(path)) => gitterm_core::tasks::TaskStore::load_read_only(path),
            Self::Mirror(None) => Ok(gitterm_core::tasks::TaskStore::empty_read_only()),
            Self::Live(path) | Self::Host(path) | Self::Iced(path) => {
                gitterm_core::tasks::TaskStore::load_read_only(path)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkspaceId(u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SessionId(u64);

fn next_handle(counter: &std::sync::atomic::AtomicU64) -> u64 {
    counter
        .try_update(
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
            |id| id.checked_add(1),
        )
        .expect("runtime handle space exhausted")
}

impl WorkspaceId {
    pub(crate) fn token(self) -> u64 {
        self.0
    }

    #[cfg(test)]
    pub(crate) const fn fixture(token: u64) -> Self {
        Self(token)
    }
}

#[derive(Clone, Default)]
pub(crate) struct WorkspaceIds {
    // Fixture IDs are deterministic within each independent test catalog.
    #[cfg(test)]
    next: u64,
}
impl WorkspaceIds {
    pub(crate) fn allocate(&mut self) -> WorkspaceId {
        #[cfg(not(test))]
        {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
            WorkspaceId(next_handle(&NEXT))
        }
        #[cfg(test)]
        {
            self.next += 1;
            WorkspaceId(self.next)
        }
    }
}

/// A protocol number can only recover an identity from an authoritative registry.
pub(crate) fn resolve_workspace_token(
    token: u64,
    issued: impl IntoIterator<Item = WorkspaceId>,
) -> Option<WorkspaceId> {
    issued.into_iter().find(|id| id.token() == token)
}

impl SessionId {
    pub(crate) fn allocate() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1 << 48);
        Self(next_handle(&NEXT))
    }

    pub(crate) fn token(self) -> u64 {
        self.0
    }

    #[cfg(test)]
    pub(crate) const fn fixture(token: u64) -> Self {
        Self(token)
    }
}

#[derive(Clone, Debug)]
pub struct Workspace {
    pub id: WorkspaceId,
    pub layout_key: String,
    pub name: String,
    pub status: String,
    pub repositories: Vec<String>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionKind {
    Terminal,
    Chat,
}
#[derive(Clone, Debug)]
pub struct Session {
    pub id: SessionId,
    pub title: String,
    pub kind: SessionKind,
}
#[derive(Clone, Debug)]
pub struct ChangedFile {
    pub path: String,
    pub status: String,
    pub staged: bool,
}
#[derive(Clone, Debug)]
pub struct GitStatus {
    /// False until a first status result exists; the branch and files are placeholders.
    pub checked: bool,
    pub repository: String,
    pub branch: String,
    pub files: Vec<ChangedFile>,
    pub loading: bool,
    pub error: Option<String>,
    pub is_git_repo: bool,
}
#[derive(Clone, Debug)]
pub struct FileNode {
    pub name: String,
    pub children: Vec<FileNode>,
}

pub trait ShellData {
    fn local_owner(&self) -> Option<gpui::Entity<crate::WorkspaceOwner>> {
        None
    }
    fn workspaces(&self, cx: &App) -> Vec<Workspace>;
    fn sessions(&self, workspace: WorkspaceId, _cx: &App) -> Vec<Session>;
    fn active_session(&self, _workspace: WorkspaceId, _cx: &App) -> Option<SessionId> {
        None
    }
    fn imported_session(
        &self,
        _workspace: WorkspaceId,
        _id: SessionId,
        _cx: &App,
    ) -> Option<String> {
        None
    }
    fn imported_chat(
        &self,
        _workspace: WorkspaceId,
        _id: SessionId,
        _cx: &App,
    ) -> Option<gitterm_core::workspace_config::WorkspaceTabConfig> {
        None
    }
    fn status(&self, workspace: WorkspaceId, cx: &App) -> GitStatus;
    fn repository(&self, workspace: WorkspaceId, cx: &App) -> String {
        self.status(workspace, cx).repository
    }
    fn files(&self, workspace: WorkspaceId, cx: &App) -> Vec<FileNode>;
    /// Folder new terminals start in; `None` means the user's home folder.
    fn terminal_cwd(&self, _workspace: WorkspaceId, _cx: &App) -> Option<std::path::PathBuf> {
        None
    }
}

pub struct SampleData;
impl ShellData for SampleData {
    fn workspaces(&self, _cx: &App) -> Vec<Workspace> {
        [
            (1, "acme-api", "Working", vec!["acme-api", "shared-types"]),
            (2, "web-app", "Needs you", vec!["web-app"]),
            (3, "design-system", "Quiet", vec!["design-system"]),
        ]
        .into_iter()
        .map(|(id, name, status, repos)| Workspace {
            id: WorkspaceId(id),
            layout_key: id.to_string(),
            name: name.into(),
            status: status.into(),
            repositories: repos.into_iter().map(String::from).collect(),
        })
        .collect()
    }
    fn sessions(&self, workspace: WorkspaceId, _cx: &App) -> Vec<Session> {
        vec![
            Session {
                id: SessionId(workspace.token() * 10 + 1),
                title: "Codex · Retry handling".into(),
                kind: SessionKind::Chat,
            },
            Session {
                id: SessionId(workspace.token() * 10 + 2),
                title: "Shell".into(),
                kind: SessionKind::Terminal,
            },
        ]
    }
    fn status(&self, workspace: WorkspaceId, cx: &App) -> GitStatus {
        let repository = self
            .workspaces(cx)
            .into_iter()
            .find(|w| w.id == workspace)
            .expect("sample workspace exists")
            .name;
        GitStatus {
            checked: true,
            repository,
            loading: false,
            error: None,
            is_git_repo: true,
            branch: if workspace.token() == 3 {
                "main"
            } else {
                "fix/retry-handling"
            }
            .into(),
            files: if workspace.token() == 3 {
                vec![]
            } else {
                [
                    ("src/client.rs", "M", false),
                    ("src/retry.rs", "M", false),
                    ("tests/retry.rs", "A", true),
                    ("notes.md", "??", false),
                ]
                .into_iter()
                .map(|(path, status, staged)| ChangedFile {
                    path: path.into(),
                    status: status.into(),
                    staged,
                })
                .collect()
            },
        }
    }
    fn files(&self, _: WorkspaceId, _cx: &App) -> Vec<FileNode> {
        let leaf = |name: &str| FileNode {
            name: name.into(),
            children: vec![],
        };
        vec![
            FileNode {
                name: "src".into(),
                children: vec![leaf("client.rs"), leaf("retry.rs")],
            },
            FileNode {
                name: "tests".into(),
                children: vec![leaf("retry.rs")],
            },
            leaf("Cargo.toml"),
            leaf("README.md"),
            leaf("notes.md"),
        ]
    }
}

/// A view handle, never a second writable catalog or service owner.
pub struct LocalData(pub gpui::Entity<crate::WorkspaceOwner>);
impl ShellData for LocalData {
    fn local_owner(&self) -> Option<gpui::Entity<crate::WorkspaceOwner>> {
        Some(self.0.clone())
    }
    fn terminal_cwd(&self, workspace: WorkspaceId, cx: &App) -> Option<std::path::PathBuf> {
        self.0
            .read(cx)
            .model
            .workspaces
            .iter()
            .find(|w| w.id == workspace && !w.remote)
            .map(|w| w.folder.clone())
    }
    fn workspaces(&self, cx: &App) -> Vec<Workspace> {
        self.0
            .read(cx)
            .model
            .workspaces
            .iter()
            .map(|w| {
                if let Some(saved) = self.0.read(cx).iced_workspace(w.id) {
                    let home = saved.home_dir().to_owned();
                    let mut repositories = vec![home.clone()];
                    repositories.extend(saved.repos.iter().filter(|r| **r != home).cloned());
                    return Workspace {
                        id: w.id,
                        layout_key: self.0.read(cx).layout_key(saved),
                        name: saved.name.clone(),
                        status: w.status.branch_name.clone(),
                        repositories,
                    };
                }
                Workspace {
                    id: w.id,
                    layout_key: crate::layout::workspace_layout_key(&w.folder),
                    name: w
                        .folder
                        .file_name()
                        .unwrap_or(w.folder.as_os_str())
                        .to_string_lossy()
                        .into_owned(),
                    status: w.status.branch_name.clone(),
                    repositories: vec![w.status.repo_name.clone()],
                }
            })
            .collect()
    }
    fn sessions(&self, workspace: WorkspaceId, cx: &App) -> Vec<Session> {
        if self.0.read(cx).iced_workspace(workspace).is_some() {
            return self.0.read(cx).iced_sessions(workspace);
        }
        self.0
            .read(cx)
            .model
            .local_sessions
            .get(&workspace)
            .map(|id| {
                vec![Session {
                    id: *id,
                    title: "Shell".into(),
                    kind: SessionKind::Terminal,
                }]
            })
            .unwrap_or_default()
    }
    fn active_session(&self, workspace: WorkspaceId, cx: &App) -> Option<SessionId> {
        let owner = self.0.read(cx);
        let saved = owner.iced_workspace(workspace)?;
        owner
            .iced_catalog()?
            .tab_ids(workspace)
            .get(iced_active_tab(saved))
            .copied()
    }
    fn imported_session(&self, workspace: WorkspaceId, id: SessionId, cx: &App) -> Option<String> {
        let owner = self.0.read(cx);
        let saved = owner.iced_workspace(workspace)?;
        let sessions = owner.iced_sessions(workspace);
        let index = sessions.iter().position(|s| s.id == id)?;
        let dir = saved
            .tabs
            .get(index)
            .map(|tab| tab.dir.as_str())
            .unwrap_or(&saved.dir);
        let conversation = saved
            .tabs
            .get(index)
            .and_then(|tab| tab.chat_session_id.as_deref())
            .unwrap_or("Terminal");
        Some(format!(
            "{}\nIced session (read-only)\n{dir}\n{conversation}{}",
            sessions[index].title,
            if sessions[index].kind == SessionKind::Chat {
                "\nhistory unavailable in preview"
            } else {
                ""
            }
        ))
    }
    fn imported_chat(
        &self,
        workspace: WorkspaceId,
        id: SessionId,
        cx: &App,
    ) -> Option<gitterm_core::workspace_config::WorkspaceTabConfig> {
        let owner = self.0.read(cx);
        let saved = owner.iced_workspace(workspace)?;
        if (saved.is_legacy_remote()
            || matches!(
                saved.location,
                Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent { .. })
            ))
            && !crate::remote_workspaces::detaches(saved)
        {
            return None;
        }
        owner
            .iced_tab(workspace, id)
            .filter(|t| {
                use gitterm_core::chat::types::AgentBackendConfig;
                t.tab_kind.as_deref() == Some("agent")
                    && (matches!(t.agent_config, Some(AgentBackendConfig::Claude { .. }))
                        || (crate::chat::policy::is_live(cx)
                            && matches!(t.agent_config, Some(AgentBackendConfig::Acp { .. }))))
            })
            .cloned()
    }
    fn status(&self, workspace: WorkspaceId, cx: &App) -> GitStatus {
        self.0.read(cx).model.status_view(workspace)
    }
    fn repository(&self, workspace: WorkspaceId, cx: &App) -> String {
        self.0.read(cx).model.repository(workspace).to_owned()
    }
    fn files(&self, _: WorkspaceId, _: &App) -> Vec<FileNode> {
        vec![]
    }
}

#[cfg(test)]
pub(crate) fn iced_sessions(
    saved: &gitterm_core::workspace_config::WorkspaceConfig,
) -> Vec<Session> {
    let ids: Vec<_> = (0..saved.tabs.len().max(1))
        .map(|_| SessionId::allocate())
        .collect();
    iced_sessions_with_ids(saved, &ids)
}

pub(crate) fn iced_sessions_with_ids(
    saved: &gitterm_core::workspace_config::WorkspaceConfig,
    ids: &[SessionId],
) -> Vec<Session> {
    let mut sessions: Vec<_> = saved
        .tabs
        .iter()
        .zip(ids)
        .map(|(tab, &id)| Session {
            id,
            title: gitterm_core::checkout_name::repo_name(std::path::Path::new(
                tab.repo_dir.as_deref().unwrap_or(&tab.dir),
            )),
            kind: if tab.tab_kind.as_deref() == Some("agent") {
                SessionKind::Chat
            } else {
                SessionKind::Terminal
            },
        })
        .collect();
    if saved.tabs.is_empty()
        && let Some(&id) = ids.first()
    {
        sessions.push(Session {
            id,
            title: gitterm_core::checkout_name::repo_name(std::path::Path::new(&saved.dir)),
            kind: SessionKind::Terminal,
        });
    }
    sessions
}

pub(crate) fn iced_active_tab(saved: &gitterm_core::workspace_config::WorkspaceConfig) -> usize {
    saved
        .active_tab
        .filter(|&i| i < saved.tabs.len())
        .or_else(|| {
            saved.tabs.iter().position(|tab| {
                let equal =
                    |a: &str, b: &str| match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
                        (Ok(a), Ok(b)) => a == b,
                        _ => a == b,
                    };
                equal(&tab.dir, &saved.dir)
                    || tab
                        .repo_dir
                        .as_deref()
                        .is_some_and(|dir| equal(dir, &saved.dir))
            })
        })
        .unwrap_or(0)
}

/// A read-only Work load. No store mutation, migration, lease, or index backfill
/// is performed. The caller runs this blocking work away from the GPUI thread.
#[derive(Clone)]
pub(crate) struct IcedWorkData {
    pub facts: crate::work_sidebar::WorkspaceFacts,
    pub tasks: Vec<gitterm_core::tasks::TaskRecord>,
    pub running_task_ids: std::collections::HashSet<String>,
    pub repo_recency: Vec<(std::path::PathBuf, std::time::SystemTime)>,
    pub pull_requests: Vec<crate::work_sidebar::PullRequestGroup>,
    pub indexed_chats: Vec<gitterm_core::chats::ChatIndexEntry>,
    pub issues: gitterm_core::issues::IssueTitlesFile,
    pub collapsed_issue_groups: Vec<gitterm_core::issues::IssueGroup>,
    inputs: gitterm_core::work::state::Inputs,
    summary: gitterm_core::work::summary::WorkSummary,
    branches: Vec<gitterm_core::work::summary::BranchStatus>,
    documents: gitterm_core::work::documents::ScanResult,
    errors: Vec<String>,
}

#[derive(Default)]
struct CanonicalPathMemo {
    paths: std::collections::HashMap<std::path::PathBuf, std::path::PathBuf>,
    #[cfg(test)]
    calls: usize,
}

impl CanonicalPathMemo {
    fn canonicalized(&mut self, path: &std::path::Path) -> std::path::PathBuf {
        if let Some(canonical) = self.paths.get(path) {
            return canonical.clone();
        }
        #[cfg(test)]
        {
            self.calls += 1;
        }
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_owned());
        self.paths.insert(path.to_owned(), canonical.clone());
        canonical
    }
}

fn task_in_workspace(
    task: &gitterm_core::tasks::TaskRecord,
    saved: &gitterm_core::workspace_config::WorkspaceConfig,
    paths: &mut CanonicalPathMemo,
) -> bool {
    use gitterm_core::tasks::{TaskLifecycle, WorkspaceLocationIdentity};
    use std::path::Path;
    if task.lifecycle == TaskLifecycle::Archived {
        return false;
    }
    let equal = |a: &Path, b: &Path, paths: &mut CanonicalPathMemo| {
        a == b || paths.canonicalized(a) == paths.canonicalized(b)
    };
    match (&task.workspace.location, &saved.location) {
        (WorkspaceLocationIdentity::Local { directory }, _)
            if crate::work_background::local(saved) =>
        {
            let root = match &saved.location {
                Some(gitterm_core::remote::config::WorkspaceLocationConfig::Local { root }) => {
                    Path::new(root)
                }
                _ => Path::new(&saved.dir),
            };
            equal(directory, Path::new(&saved.dir), paths) || equal(directory, root, paths)
        }
        (
            WorkspaceLocationIdentity::RemoteAgent {
                remote_id: a,
                root: ar,
            },
            Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent {
                remote_id: b,
                root: br,
                ..
            }),
        ) => a == b && ar == br,
        _ => false,
    }
}

#[cfg(test)]
mod canonical_path_tests {
    use super::*;
    use std::path::Path;

    fn task_at(id: &str, path: &Path) -> gitterm_core::tasks::TaskRecord {
        let mut task = crate::tasks::fixture_task(id, id, id);
        let gitterm_core::tasks::WorkspaceLocationIdentity::Local { directory } =
            &mut task.workspace.location
        else {
            unreachable!()
        };
        *directory = path.to_owned();
        task
    }

    fn workspace_at(path: &Path) -> gitterm_core::workspace_config::WorkspaceConfig {
        serde_json::from_value(serde_json::json!({
            "name": "Fixture",
            "dir": path,
            "abbrev": "F",
            "color": "blue",
            "tabs": []
        }))
        .unwrap()
    }

    #[test]
    fn roster_membership_shares_one_memo_across_workspaces() {
        let temp = tempfile::tempdir().unwrap();
        let task_paths: Vec<_> = (0..600)
            .map(|i| temp.path().join(format!("task-{i}")))
            .collect();
        let workspace_paths: Vec<_> = (0..70)
            .map(|i| temp.path().join(format!("workspace-{i}")))
            .collect();
        let tasks: Vec<_> = task_paths
            .iter()
            .enumerate()
            .map(|(i, path)| task_at(&format!("task-{i}"), path))
            .collect();
        let workspaces: Vec<_> = workspace_paths
            .iter()
            .map(|path| workspace_at(path))
            .collect();

        let mut memo = CanonicalPathMemo::default();
        let _ = workspace_task_ids(
            workspaces
                .iter()
                .enumerate()
                .map(|(i, row)| (WorkspaceId::fixture(i as u64 + 1), row)),
            &tasks,
            &mut memo,
        );
        let distinct_paths: std::collections::HashSet<_> =
            task_paths.iter().chain(&workspace_paths).cloned().collect();
        assert_eq!(memo.calls, memo.paths.len());
        assert_eq!(memo.calls, distinct_paths.len());
        assert_eq!(memo.calls, 670);
    }

    #[cfg(unix)]
    #[test]
    fn task_in_workspace_uses_memo_for_symlinks_and_missing_paths() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        let alias = temp.path().join("alias");
        std::fs::create_dir(&target).unwrap();
        symlink(&target, &alias).unwrap();

        let mut memo = CanonicalPathMemo::default();
        assert!(task_in_workspace(
            &task_at(&alias.display().to_string(), &alias),
            &workspace_at(&target),
            &mut memo,
        ));

        let missing = temp.path().join("missing");
        let other_missing = temp.path().join("other-missing");
        assert!(!task_in_workspace(
            &task_at(&missing.display().to_string(), &missing),
            &workspace_at(&other_missing),
            &mut memo,
        ));
        let calls_before_identical_missing = memo.calls;
        assert!(task_in_workspace(
            &task_at(&missing.display().to_string(), &missing),
            &workspace_at(&missing),
            &mut memo,
        ));
        assert_eq!(memo.calls, calls_before_identical_missing);
    }
}

impl IcedWorkData {
    /// Mirrored Work reads only host RPCs. The laptop's task store never participates.
    pub(crate) fn read_remote(
        id: u64,
        saved: &gitterm_core::workspace_config::WorkspaceConfig,
        source: &crate::remote_client::source::RemoteSource,
    ) -> anyhow::Result<Self> {
        use gitterm_core::work::{state::*, summary::*};
        use std::{
            collections::{HashMap, HashSet},
            path::PathBuf,
            time::SystemTime,
        };
        let mut branches = vec![];
        for dir in &saved.repos {
            let mut repo = source.clone();
            repo.spec.root = dir.clone();
            let status = repo.status(id as usize);
            let counts = StatusCounts {
                head: Some(status.branch_name.clone()),
                staged: status.staged.len(),
                unstaged: status.unstaged.len(),
                untracked: status.untracked.len(),
                files: status.staged.len() + status.unstaged.len() + status.untracked.len(),
                ..Default::default()
            };
            branches.push(BranchStatus {
                owned: OwnedBranch {
                    repo: dir.into(),
                    checkout: dir.into(),
                    branch: Some(status.branch_name),
                    is_main: true,
                    ownership: Ownership::WorkedIn,
                    owner: "host workspace".into(),
                    last: None,
                    edits: 0,
                    task: None,
                    gone: false,
                },
                base: None,
                status: status.error.is_none().then_some(counts),
                vs_base: None,
                error: status.error,
                stamp: GitdirStamp::default(),
                checked_at: SystemTime::now(),
            });
        }
        let source = Source::Folder(saved.dir.clone().into());
        let focus = Focus::default();
        let summary = SummaryPlan {
            source: source.clone(),
            tasks: vec![],
            focus: focus.clone(),
            now: SystemTime::now(),
        }
        .build(&[]);
        Ok(Self {
            facts: crate::work_sidebar::WorkspaceFacts {
                id,
                name: saved.name.clone(),
                dir: saved.dir.clone().into(),
                home: saved.home_dir().into(),
                local: false,
                repos: saved
                    .repos
                    .iter()
                    .map(|dir| crate::work_sidebar::RepoFacts {
                        dir: dir.into(),
                        local: false,
                        run_command: None,
                    })
                    .collect(),
                removed: vec![],
                auto_added: vec![],
                open_chats: saved
                    .tabs
                    .iter()
                    .filter_map(|t| t.chat_session_id.clone())
                    .collect(),
                owned_chats: vec![],
                chat_owners: HashMap::new(),
                running_by_repo: HashMap::new(),
                selected_checkout: None,
            },
            tasks: vec![],
            running_task_ids: HashSet::new(),
            repo_recency: Vec::<(PathBuf, SystemTime)>::new(),
            pull_requests: vec![],
            indexed_chats: vec![],
            issues: Default::default(),
            collapsed_issue_groups: saved.collapsed_issue_groups.clone(),
            inputs: Inputs {
                workspace: id,
                source,
                tasks: vec![],
                focus,
                documents: None,
            },
            summary,
            branches,
            documents: Default::default(),
            errors: vec!["Host worker summaries are not available yet".into()],
        })
    }
    #[cfg(test)]
    pub fn read(
        config: &std::path::Path,
        tasks: &TaskSource,
        id: u64,
        saved: &gitterm_core::workspace_config::WorkspaceConfig,
        focus: gitterm_core::work::summary::Focus,
        previous: Option<&Self>,
        publish: impl FnMut(&Self),
    ) -> anyhow::Result<Self> {
        let mut document = crate::workspace_config::read_iced_document(config)?;
        document.normalize_repos();
        Self::read_document(
            config,
            &document,
            tasks,
            id,
            saved,
            focus,
            previous,
            &crate::workspace_config::ChatFactsSource::historical(config),
            publish,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn read_document(
        config: &std::path::Path,
        document: &gitterm_core::workspace_config::WorkspacesFile,
        tasks: &TaskSource,
        id: u64,
        saved: &gitterm_core::workspace_config::WorkspaceConfig,
        focus: gitterm_core::work::summary::Focus,
        previous: Option<&Self>,
        facts_source: &crate::workspace_config::ChatFactsSource,
        mut publish: impl FnMut(&Self),
    ) -> anyhow::Result<Self> {
        #[cfg(test)]
        let home: Option<std::path::PathBuf> = None;
        #[cfg(not(test))]
        let home = dirs::home_dir();
        // Retain indexed chats and repo presentation while partial facts publish
        // ahead of the slow full read, which replaces the snapshot.
        if home.is_some() {
            Self::read_projected(
                config,
                document,
                tasks,
                None,
                id,
                saved,
                focus.clone(),
                previous,
                false,
                facts_source,
                &mut publish,
            )?;
        }
        Self::read_projected(
            config,
            document,
            tasks,
            home.as_deref(),
            id,
            saved,
            focus,
            previous,
            true,
            facts_source,
            publish,
        )
    }
    #[cfg(test)]
    pub(crate) fn read_with_home(
        config: &std::path::Path,
        home: Option<&std::path::Path>,
        id: u64,
        saved: &gitterm_core::workspace_config::WorkspaceConfig,
        focus: gitterm_core::work::summary::Focus,
    ) -> anyhow::Result<Self> {
        Self::read_with_progress(
            config,
            &TaskSource::iced(config),
            home,
            id,
            saved,
            focus,
            None,
            true,
            |_| {},
        )
    }
    // Keep the prior snapshot explicit alongside the read inputs and progress sink.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn read_with_progress(
        config: &std::path::Path,
        task_source: &TaskSource,
        home: Option<&std::path::Path>,
        id: u64,
        saved: &gitterm_core::workspace_config::WorkspaceConfig,
        focus: gitterm_core::work::summary::Focus,
        previous: Option<&Self>,
        measure_branches: bool,
        publish: impl FnMut(&Self),
    ) -> anyhow::Result<Self> {
        let mut document = crate::workspace_config::read_iced_document(config)?;
        document.normalize_repos();
        Self::read_projected(
            config,
            &document,
            task_source,
            home,
            id,
            saved,
            focus,
            previous,
            measure_branches,
            &crate::workspace_config::ChatFactsSource::historical(config),
            publish,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn read_projected(
        config: &std::path::Path,
        document: &gitterm_core::workspace_config::WorkspacesFile,
        task_source: &TaskSource,
        home: Option<&std::path::Path>,
        id: u64,
        saved: &gitterm_core::workspace_config::WorkspaceConfig,
        focus: gitterm_core::work::summary::Focus,
        previous: Option<&Self>,
        measure_branches: bool,
        facts_source: &crate::workspace_config::ChatFactsSource,
        mut publish: impl FnMut(&Self),
    ) -> anyhow::Result<Self> {
        use gitterm_core::{
            chats,
            tasks::*,
            work::{documents, state::*, summary::*},
        };
        use std::{
            collections::HashMap,
            path::{Path, PathBuf},
            time::SystemTime,
        };
        let started = std::time::Instant::now();
        eprintln!(
            "[work-sidebar] reading {} (workspace {id}, transcripts: {})",
            config.display(),
            home.is_some()
        );
        let saved =
            crate::workspace_config::read_bound_row(document, saved).map_err(anyhow::Error::msg)?;
        let local = !saved.is_legacy_remote()
            && !matches!(
                saved.location,
                Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent { .. })
            );
        let mut facts = crate::work_sidebar::WorkspaceFacts {
            id,
            name: saved.name.clone(),
            dir: saved.dir.clone().into(),
            home: saved.home_dir().into(),
            local,
            repos: vec![],
            removed: saved.repos_removed.iter().map(PathBuf::from).collect(),
            auto_added: vec![],
            open_chats: saved
                .tabs
                .iter()
                .filter_map(|t| t.chat_session_id.clone())
                .collect(),
            owned_chats: saved.chats.clone(),
            chat_owners: document
                .workspaces
                .iter()
                .flat_map(|w| w.chats.iter().map(|chat| (chat.clone(), w.name.clone())))
                .collect(),
            running_by_repo: HashMap::new(),
            selected_checkout: None,
        };
        let store = task_source.load()?;
        let mut paths = CanonicalPathMemo::default();
        let mut tasks: Vec<_> = store
            .tasks()
            .iter()
            .filter(|task| {
                task_in_workspace(task, saved, &mut paths)
                    // Work lists activity across its repos; Iced's task rail
                    // and switcher retain the workspace's root-only scope.
                    || (local
                        && task.lifecycle != TaskLifecycle::Archived
                        && matches!(&task.workspace.location,
                            WorkspaceLocationIdentity::Local { directory }
                                if saved.repos.iter().any(|repo| {
                                    directory == Path::new(repo)
                                        || paths.canonicalized(directory)
                                            == paths.canonicalized(Path::new(repo))
                                })))
            })
            .cloned()
            .collect();
        tasks.sort_by(|a, b| {
            crate::tasks::sort_bucket(a)
                .cmp(&crate::tasks::sort_bucket(b))
                .then_with(|| b.updated_at.cmp(&a.updated_at))
        });
        let mut errors = vec![];
        let mut entries = if local {
            home.map(|home| {
                if matches!(task_source, TaskSource::Live(_)) {
                    read_live_chat_index(config, &document.workspaces, home)
                } else {
                    let mut entries = read_local_chat_index(home);
                    if let Err(error) = facts_source.attach(&mut entries) {
                        errors.push(error);
                    }
                    entries
                }
            })
            .unwrap_or_else(|| previous.map_or_else(Vec::new, |data| data.indexed_chats.clone()))
        } else {
            vec![]
        };
        // The host can later use this snapshot for recent-repo shortcuts. Keep
        // the index's order and message times, excluding dead directories as Iced does.
        let mut repo_recency = vec![];
        for entry in entries.iter().filter(|entry| !entry.dead_cwd) {
            let repo = entry.group_root();
            if !repo_recency.iter().any(|(seen, _)| seen == repo) {
                repo_recency.push((repo.to_owned(), entry.mtime));
            }
        }
        let indexed = !entries.is_empty();
        let links = if !indexed {
            vec![]
        } else {
            iced_chat_links(
                &document
                    .workspaces
                    .iter()
                    .filter(|row| row.active)
                    .cloned()
                    .collect::<Vec<_>>(),
                &store,
            )
        };
        gitterm_core::chat_facts::resolve_tree(&mut entries, &links);
        let indexed_chats = entries.clone();
        let infos: Vec<_> = store.tasks().iter().map(TaskInfo::from).collect();
        let source = if saved.chats.is_empty() {
            Source::Folder(saved.dir.clone().into())
        } else {
            Source::Owned(saved.chats.clone())
        };
        let summary = SummaryPlan {
            source: source.clone(),
            tasks: infos.clone(),
            focus: focus.clone(),
            now: SystemTime::now(),
        }
        .build(&entries);
        // Saved facts supply repo/PR ownership without inventing Chats rows.
        {
            let mut pending: Vec<_> = saved
                .chats
                .iter()
                .cloned()
                .chain(facts.open_chats.iter().cloned())
                .map(|id| (id.clone(), id))
                .collect();
            let rows = facts_source
                .read_tree(pending.iter().map(|(id, _)| id.clone()))
                .unwrap_or_else(|error| {
                    errors.push(error);
                    Default::default()
                });
            let indexed: std::collections::HashSet<_> =
                entries.iter().map(|entry| entry.id.clone()).collect();
            let mut seen = std::collections::HashSet::new();
            while let Some((chat, title)) = pending.pop() {
                if !seen.insert(chat.clone()) {
                    continue;
                }
                let Some((backend, row)) =
                    chats::ChatBackend::ALL.into_iter().find_map(|backend| {
                        rows.get(&(backend, chat.clone())).map(|row| (backend, row))
                    })
                else {
                    continue;
                };
                let chat_facts = &row.facts;
                pending.extend(chat_facts.children.iter().map(|c| {
                    (
                        c.session_id.clone(),
                        c.title.clone().unwrap_or_else(|| c.session_id.clone()),
                    )
                }));
                if indexed.contains(&chat) {
                    continue;
                }
                entries.push(chats::ChatIndexEntry {
                    id: chat,
                    backend,
                    path: row.path.clone(),
                    cwd: saved.dir.clone().into(),
                    repo_root: None,
                    is_worktree: false,
                    branch: None,
                    title,
                    latest: None,
                    mtime: row.modified,
                    size: 0,
                    dead_cwd: !Path::new(&saved.dir).exists(),
                    root_id: None,
                    facts: Some(chat_facts.clone()),
                });
            }
        }
        gitterm_core::chat_facts::resolve_tree(&mut entries, &links);
        let task_worktrees: Vec<PathBuf> = store
            .tasks()
            .iter()
            .filter_map(|t| t.worktree.path.clone())
            .collect();
        let mut git = WorkGit(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?,
        );
        let branches = vec![];
        if local {
            for dir in &saved.repos {
                let path = PathBuf::from(dir);
                let run_command = document
                    .repos
                    .iter()
                    .find(|r| r.dir == *dir && r.key().is_local())
                    .and_then(|r| r.run_command.clone());
                facts.repos.push(crate::work_sidebar::RepoFacts {
                    dir: path.clone(),
                    local,
                    run_command,
                });
            }
        } else {
            errors.push("The overview reads this Mac's chats and checkouts; this workspace is on another machine.".into());
        }
        let work_entries = match &source {
            Source::Owned(roots) => chats_under(&entries, roots),
            Source::Folder(dir) => work_chats(&entries, dir),
        };
        // Iced also lists repos with recognized write work and delegated worker
        // targets, even if no file-edit count has been recorded for them yet.
        if local && measure_branches {
            let workers = work_entries
                .iter()
                .filter_map(|entry| entry.facts.as_ref())
                .flat_map(|facts| &facts.children)
                .filter(|child| child.kind == gitterm_core::chat_facts::ChildKind::Worker)
                .filter_map(|child| child.task_id.as_deref())
                .filter_map(|id| store.get(id))
                .filter(|task| {
                    task.repository
                        .common_dir
                        .file_name()
                        .is_some_and(|name| name == ".git")
                })
                .filter_map(|task| task.repository.common_dir.parent().map(Path::to_path_buf))
                .collect::<Vec<_>>();
            let mut delegated = gitterm_core::workspace_repos::delegation_targets(
                &work_entries,
                store.delegations(),
                store.tasks(),
            );
            delegated.retain(|dir| !task_worktrees.iter().any(|tree| dir.starts_with(tree)));
            let candidates = saved.repos_added.iter().map(PathBuf::from).chain(
                gitterm_core::workspace_repos::auto_repo_candidates(
                    &work_entries,
                    &workers,
                    &task_worktrees,
                    &delegated,
                ),
            );
            let mut seen = std::collections::HashSet::new();
            for dir in candidates {
                if !seen.insert(dir.clone())
                    || !dir.is_dir()
                    || task_worktrees
                        .iter()
                        .any(|tree: &PathBuf| dir.starts_with(tree))
                {
                    continue;
                }
                let dir = git.main_checkout(&dir);
                if facts.home.starts_with(&dir)
                    || facts.removed.contains(&dir)
                    || facts.repos.iter().any(|repo| repo.dir == dir)
                {
                    continue;
                }
                let run_command = document
                    .repos
                    .iter()
                    .find(|repo| Path::new(&repo.dir) == dir && repo.key().is_local())
                    .and_then(|repo| repo.run_command.clone());
                facts.auto_added.push(dir.clone());
                facts.repos.push(crate::work_sidebar::RepoFacts {
                    dir,
                    local: true,
                    run_command,
                });
            }
        }
        for repo in &facts.repos {
            let common =
                gitterm_core::work::documents::GitDiscovery::git_common_dir(&mut git, &repo.dir)
                    .ok();
            let running = store
                .tasks()
                .iter()
                .filter(|task| {
                    task.lifecycle == TaskLifecycle::Running
                        && common.as_ref().is_some_and(|common| {
                            paths.canonicalized(&task.repository.common_dir)
                                == paths.canonicalized(common)
                        })
                })
                .count();
            if running > 0 {
                facts.running_by_repo.insert(repo.dir.clone(), running);
            }
        }
        let written = work_entries
            .iter()
            .filter_map(|e| e.facts.as_ref())
            .flat_map(|f| f.documents.iter().cloned())
            .collect();
        let request = documents::ScanRequest {
            docs_dir: gitterm_core::workspace_config::document_roots(Path::new(&saved.dir)).1,
            written,
            repos: facts.repos.iter().map(|r| r.dir.clone()).collect(),
            task_worktrees,
        };
        let documents = if local && measure_branches {
            documents::scan(&request, &mut git)
        } else {
            previous
                .filter(|data| local && data.facts.id == id && data.facts.dir == facts.dir)
                .map(|data| data.documents.clone())
                .unwrap_or_default()
        };
        let inputs = Inputs {
            workspace: id,
            source,
            tasks: infos,
            focus,
            documents: local.then_some(request),
        };
        let (watch, plans) = if matches!(task_source, TaskSource::Mirror(_)) {
            (Default::default(), Default::default())
        } else {
            (
                gitterm_core::prs::WatchFile::load(&gitterm_core::prs::WatchFile::path_in(config)),
                gitterm_core::merge_plan::load_plans(&gitterm_core::merge_plan::plans_dir(config)),
            )
        };
        let roots: Vec<_> = if saved.chats.is_empty() {
            summary
                .coordinators
                .iter()
                .filter(|root| root.recent)
                .map(|root| (root.id.clone(), root.title.clone()))
                .collect()
        } else {
            saved
                .chats
                .iter()
                .map(|id| {
                    let title = indexed_chats
                        .iter()
                        .find(|entry| entry.id == *id)
                        .map(|entry| entry.title.clone())
                        .unwrap_or_else(|| id.chars().take(8).collect());
                    (id.clone(), title)
                })
                .collect()
        };
        let pull_requests = roots
            .iter()
            .filter_map(|(id, title)| {
                let mut keys: Vec<_> = plans
                    .get(id)
                    .into_iter()
                    .flat_map(|plan| &plan.entries)
                    .map(|entry| entry.key())
                    .collect();
                let roots = vec![id.clone()];
                for entry in chats_under(&entries, &roots) {
                    for pr in entry.facts.iter().flat_map(|facts| &facts.prs) {
                        if !keys.iter().any(|key| key.id() == pr.key().id()) {
                            keys.push(pr.key());
                        }
                    }
                }
                let prs: Vec<_> = keys
                    .into_iter()
                    .map(|key| {
                        watch
                            .prs
                            .get(&key.id())
                            .cloned()
                            .unwrap_or_else(|| gitterm_core::prs::WatchedPr::new(key))
                    })
                    .collect();
                (!prs.is_empty()).then(|| crate::work_sidebar::PullRequestGroup {
                    root: id.clone(),
                    title: title.clone(),
                    prs,
                })
            })
            .collect();
        let issues = gitterm_core::issues::IssueTitlesFile::load(
            &gitterm_core::issues::IssueTitlesFile::path_in(config),
        );
        let mut data = Self {
            facts,
            tasks,
            running_task_ids: store
                .tasks()
                .iter()
                .filter(|task| task.lifecycle == TaskLifecycle::Running)
                .map(|task| task.task_id.clone())
                .collect(),
            repo_recency,
            pull_requests,
            indexed_chats,
            issues,
            collapsed_issue_groups: saved.collapsed_issue_groups.clone(),
            inputs,
            summary,
            branches,
            documents,
            errors,
        };
        // Real work can own hundreds of checkouts. Publish its overview before
        // probing status/base candidates for every branch, as Iced does.
        eprintln!(
            "[work-sidebar] overview {} (workspace {id}): {} repos, {} chats, {} documents in {:?}",
            config.display(),
            data.facts.repos.len(),
            data.summary.coordinators.len(),
            data.documents.documents.len(),
            started.elapsed()
        );
        data.publish_partial(previous, &mut publish);
        if local && measure_branches {
            let result = git
                .0
                .block_on(gitterm_core::workspace_overview::refresh_with_discovery(
                    gitterm_core::work::state::RefreshPlan {
                        mode: gitterm_core::work::state::RefreshMode::Full,
                        candidates: data.summary.candidates.clone(),
                        issue_keys: data.summary.issue_keys.clone(),
                        key_repos: data.summary.key_repos.clone(),
                        previous: previous
                            .map(|data| data.branches.clone())
                            .unwrap_or_default(),
                    },
                    |owned| {
                        data.branches = owned
                            .iter()
                            .cloned()
                            .map(|mut owned| {
                                owned.gone = !owned.checkout.is_dir();
                                BranchStatus {
                                    owned,
                                    base: None,
                                    status: None,
                                    vs_base: None,
                                    error: None,
                                    stamp: GitdirStamp::default(),
                                    checked_at: SystemTime::now(),
                                }
                            })
                            .collect();
                        data.publish_partial(previous, &mut publish);
                    },
                ));
            data.branches = result.branches;
            data.errors.extend(result.errors);
        }
        if !measure_branches {
            data.retain_repos(previous);
        }
        eprintln!(
            "[work-sidebar] finished {} (workspace {id}): {} branches in {:?}",
            config.display(),
            data.branches.len(),
            started.elapsed()
        );
        Ok(data)
    }

    fn retain_repos(&mut self, previous: Option<&Self>) {
        if let Some(previous) = previous.filter(|previous| {
            previous.facts.id == self.facts.id && previous.facts.dir == self.facts.dir
        }) {
            // A partial harness/status read cannot remove a repo or its facts.
            // The completed read is authoritative, including removals.
            self.facts.repos = previous.facts.repos.clone();
            self.facts.running_by_repo = previous.facts.running_by_repo.clone();
            self.summary.repos = previous.summary.repos.clone();
            self.branches = previous.branches.clone();
            self.pull_requests = previous.pull_requests.clone();
        }
    }

    fn publish_partial(&self, previous: Option<&Self>, publish: &mut impl FnMut(&Self)) {
        let mut partial = self.clone();
        partial.retain_repos(previous);
        publish(&partial);
    }

    pub fn apply(&self, state: &mut gitterm_core::work::state::State) {
        use gitterm_core::work::state::*;
        use std::time::{Instant, SystemTime};
        state.reduce(Intent::SetInputs(self.inputs.clone()));
        let effects = state.reduce(Intent::Open {
            workspace: self.facts.id,
            now: Instant::now(),
            wall_time: SystemTime::now(),
        });
        for effect in effects {
            match effect {
                Effect::BuildSummary { stamp, .. } => {
                    for refresh in state.reduce(Intent::SummaryFinished {
                        stamp,
                        result: Box::new(Ok(self.summary.clone())),
                        now: Instant::now(),
                        visible: true,
                    }) {
                        if let Effect::Refresh { stamp, .. } = refresh {
                            state.reduce(Intent::RefreshFinished {
                                stamp,
                                result: RefreshOutcome {
                                    mode: RefreshMode::Full,
                                    branches: self.branches.clone(),
                                    errors: self.errors.clone(),
                                    git_runs: 0,
                                    skipped_unchanged: 0,
                                    took: Default::default(),
                                },
                                now: Instant::now(),
                                visible: true,
                            });
                        }
                    }
                }
                Effect::ScanDocuments { stamp, .. } => {
                    state.reduce(Intent::DocumentsFinished {
                        stamp,
                        result: Ok(self.documents.clone()),
                        now: Instant::now(),
                    });
                }
                // Index backfill would write Iced data and is never executed.
                _ => {}
            }
        }
    }
}

/// Same task/delegation links as Iced, shared by the index and Live writer.
pub(crate) fn iced_chat_links(
    workspaces: &[gitterm_core::workspace_config::WorkspaceConfig],
    store: &gitterm_core::tasks::TaskStore,
) -> Vec<gitterm_core::chat_facts::ChildLink> {
    let mut uid_to_chat: std::collections::HashMap<String, String> = workspaces
        .iter()
        .flat_map(|w| &w.tabs)
        .filter_map(|t| Some((t.session_uid.clone()?, t.chat_session_id.clone()?)))
        .collect();
    for delegation in store.delegations() {
        if let Some(chat) = &delegation.parent.chat_session_id {
            uid_to_chat
                .entry(delegation.parent.session_uid.clone())
                .or_insert_with(|| chat.clone());
        }
    }
    gitterm_core::chat_facts::runtime::store_links(store.delegations(), store.tasks(), &uid_to_chat)
}

struct WorkGit(tokio::runtime::Runtime);
impl gitterm_core::work::documents::GitDiscovery for WorkGit {
    fn list_worktrees(
        &mut self,
        repo: &std::path::Path,
    ) -> Result<Vec<gitterm_core::work::summary::WorktreeInfo>, String> {
        let mut rows = vec![];
        self.0.block_on(gitterm_core::git_facts::run_git_records(
            repo,
            &[
                "--no-optional-locks",
                "worktree",
                "list",
                "--porcelain",
                "-z",
            ],
            gitterm_core::git_facts::GIT_TIMEOUT,
            b'\0',
            |record| {
                let field = std::str::from_utf8(record)
                    .map_err(|error| format!("read worktrees in {}: {error}", repo.display()))?;
                if let Some(path) = field.strip_prefix("worktree ") {
                    rows.push(gitterm_core::work::summary::WorktreeInfo {
                        path: std::path::Path::new(path)
                            .canonicalize()
                            .unwrap_or_else(|_| path.into()),
                        branch: None,
                    });
                } else if let Some(branch) = field.strip_prefix("branch refs/heads/")
                    && let Some(row) = rows.last_mut()
                {
                    row.branch = Some(branch.into());
                }
                Ok(true)
            },
        ))?;
        Ok(rows)
    }
    fn git_common_dir(&mut self, root: &std::path::Path) -> Result<std::path::PathBuf, String> {
        let dot_git = root.join(".git");
        if dot_git.is_dir() {
            return dot_git
                .canonicalize()
                .map_err(|error| format!("Resolve {}: {error}", dot_git.display()));
        }
        let path = self.text(
            root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        Ok(path.trim().into())
    }
}
impl WorkGit {
    fn main_checkout(&self, dir: &std::path::Path) -> std::path::PathBuf {
        gitterm_core::workers::main_checkout(dir)
    }
    fn text(&self, root: &std::path::Path, args: &[&str]) -> Result<String, String> {
        let mut read_args = vec!["--no-optional-locks"];
        read_args.extend_from_slice(args);
        let result = self.0.block_on(gitterm_core::git_facts::git_text(
            root,
            &read_args,
            gitterm_core::git_facts::GIT_TIMEOUT,
        ));
        if let Err(error) = &result {
            eprintln!(
                "[work-sidebar] git {} in {}: {error}",
                args.join(" "),
                root.display()
            );
        }
        result
    }
}

// All local readers use core's per-home process owner, on blocking workers.
pub(crate) fn read_local_chat_index(
    home: &std::path::Path,
) -> Vec<gitterm_core::chats::ChatIndexEntry> {
    gitterm_core::find::shared_local_index(home)
        .refresh()
        .map(|snapshot| snapshot.entries.as_ref().clone())
        .unwrap_or_else(|error| {
            eprintln!(
                "[chat-index] Refresh local chat index under {}: {error}",
                home.display()
            );
            Vec::new()
        })
}
pub(crate) fn clear_local_chat_repo_roots(home: &std::path::Path) {
    gitterm_core::find::shared_local_index(home).clear_repo_roots();
}

/// Each Live local-index load catches PR creates missed while a chat had no
/// native writer. Preview keeps using the read-only index adapter.
pub(crate) fn read_live_chat_index(
    config: &std::path::Path,
    workspaces: &[gitterm_core::workspace_config::WorkspaceConfig],
    home: &std::path::Path,
) -> Vec<gitterm_core::chats::ChatIndexEntry> {
    let mut entries = read_local_chat_index(home);
    catch_up_workspace_index(config, workspaces, home, &mut entries);
    entries
}
pub(crate) fn catch_up_workspace_index(
    config: &std::path::Path,
    workspaces: &[gitterm_core::workspace_config::WorkspaceConfig],
    home: &std::path::Path,
    entries: &mut [gitterm_core::chats::ChatIndexEntry],
) {
    let owned = workspaces
        .iter()
        .filter(|w| crate::work_background::local(w))
        .flat_map(|w| w.chats.iter().cloned())
        .collect();
    let hosted = workspaces
        .iter()
        .filter(|w| w.active && crate::work_background::local(w))
        .flat_map(|w| &w.tabs)
        .filter(|t| {
            t.tab_kind.as_deref() == Some("agent")
                && t.agent_config
                    .as_ref()
                    .is_some_and(|c| c.backend() == gitterm_core::chat::types::AgentBackend::Claude)
        })
        .filter_map(|t| t.chat_session_id.clone())
        .collect();
    let facts = gitterm_core::chat_facts::facts_dir(config);
    if let Err(error) = gitterm_core::chat_facts::runtime::catch_up_workspace_prs(
        entries,
        &owned,
        &hosted,
        &facts,
        Some(home),
    ) {
        eprintln!("[chat-index] {error}");
    }
    gitterm_core::chat_facts::attach_facts(entries, &facts);
}

#[cfg(test)]
mod work_index_tests {
    use super::IcedWorkData;
    use gitterm_core::{
        chat_facts::{self, ChatFacts, PrRef},
        chats::ChatBackend,
        work::{state::State, summary::Focus},
    };

    #[test]
    fn partial_publications_retain_four_repos_and_facts_until_the_full_read() {
        use gitterm_core::work::summary::{RepoTouched, merge_repo_groups};
        let root = tempfile::tempdir_in("/private/tmp").unwrap();
        let config = root.path().join("catalog");
        let repos: Vec<_> = ["home", "api", "tools", "server"]
            .map(|name| root.path().join(name))
            .into_iter()
            .collect();
        std::fs::create_dir_all(&config).unwrap();
        for repo in &repos {
            std::fs::create_dir_all(repo).unwrap();
        }
        let write_catalog = |repos: &[std::path::PathBuf]| {
            std::fs::write(
                config.join("workspaces.json"),
                serde_json::to_vec(&serde_json::json!({
                    "active_workspace": 0,
                    "workspaces": [{"name": "Fixture", "abbrev": "F", "color": "blue",
                        "dir": repos[0], "repos": repos, "tabs": []}],
                    "repos": []
                }))
                .unwrap(),
            )
            .unwrap();
        };
        write_catalog(&repos);
        let catalog = crate::workspace_config::IcedCatalog::read(&config).unwrap();
        let saved = &catalog.workspaces()[0];
        let mut first =
            IcedWorkData::read_with_home(&config, None, 1, saved, Focus::Latest).unwrap();
        assert_eq!(first.facts.repos.len(), 4);
        // The last completed read's measured facts must survive an incomplete read.
        first.summary.repos = vec![RepoTouched {
            dir: repos[3].clone(),
            edits: 7,
        }];
        first.facts.running_by_repo.insert(repos[3].clone(), 2);
        first.branches.push(crate::work_sidebar::tests::branch(
            repos[3].to_str().unwrap(),
            "feature",
            false,
        ));
        write_catalog(&repos[..3]);
        let mut publications = 0;
        let mut assert_retained = |data: &IcedWorkData| {
            publications += 1;
            assert_eq!(data.facts.repos.len(), 4);
            assert_eq!(data.summary.repos, first.summary.repos);
            assert_eq!(data.facts.running_by_repo, first.facts.running_by_repo);
            let listed = data
                .facts
                .repos
                .iter()
                .map(|repo| repo.dir.clone())
                .collect::<Vec<_>>();
            let groups = merge_repo_groups(
                &listed,
                &data.facts.removed,
                &data.summary.repos,
                &data.branches,
            );
            assert_eq!(groups.len(), 4);
            assert_eq!(groups[3].edits, Some(7));
            assert_eq!(groups[3].rows.len(), 1);
            assert_eq!(groups[3].rows[0].status, first.branches[0].status);
            let mut state = State::default();
            data.apply(&mut state);
            assert_eq!(state.pane(1).unwrap().summary.repos, first.summary.repos);
            assert_eq!(state.pane(1).unwrap().branches.len(), 1);
        };
        let partial = IcedWorkData::read_with_progress(
            &config,
            &super::TaskSource::iced(&config),
            None,
            1,
            saved,
            Focus::Latest,
            Some(&first),
            false,
            &mut assert_retained,
        )
        .unwrap();
        assert_retained(&partial);
        let full = IcedWorkData::read_with_progress(
            &config,
            &super::TaskSource::iced(&config),
            None,
            1,
            saved,
            Focus::Latest,
            Some(&partial),
            true,
            &mut assert_retained,
        )
        .unwrap();
        assert_eq!(
            publications, 4,
            "saved facts, partial result, overview, ownership"
        );
        assert_eq!(full.facts.repos.len(), 3);
        assert!(full.summary.repos.is_empty());
        assert!(full.facts.running_by_repo.is_empty());
        assert!(full.branches.is_empty());
    }

    #[test]
    fn partial_publish_retains_indexed_titles_and_full_read_replaces_the_snapshot() {
        let root = tempfile::tempdir_in("/private/tmp").unwrap();
        let config = root.path().join("catalog");
        let home = root.path().join("harness-home");
        let cwd = root.path().join("work");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        let owned = ["indexed-root-chat", "never-indexed-chat"];
        std::fs::write(
            config.join("workspaces.json"),
            serde_json::to_vec(&serde_json::json!({
                "active_workspace": 0,
                "workspaces": [{"name": "Fixture", "abbrev": "F", "color": "blue",
                    "dir": cwd, "chats": owned, "tabs": []}],
                "repos": []
            }))
            .unwrap(),
        )
        .unwrap();
        let facts_dir = chat_facts::facts_dir(&config);
        std::fs::create_dir_all(&facts_dir).unwrap();
        for (number, id) in owned.iter().enumerate() {
            let facts = ChatFacts {
                prs: vec![PrRef {
                    extra: Default::default(),
                    repo: "example/project".into(),
                    number: number as u64 + 1,
                    url: format!("https://github.com/example/project/pull/{}", number + 1),
                }],
                ..Default::default()
            };
            std::fs::write(
                chat_facts::facts_path(&facts_dir, ChatBackend::Claude, id).unwrap(),
                serde_json::to_vec(&facts).unwrap(),
            )
            .unwrap();
        }
        let transcript = home.join(".claude/projects/fixture/indexed-root-chat.jsonl");
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(
            &transcript,
            [
                serde_json::json!({"type": "user", "cwd": cwd,
                    "timestamp": "2026-11-20T12:00:00Z", "message": {"content": "Request"}}),
                serde_json::json!({"type": "ai-title", "aiTitle": "Retained title"}),
            ]
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
        )
        .unwrap();
        let catalog = crate::workspace_config::IcedCatalog::read(&config).unwrap();
        let saved = &catalog.workspaces()[0];
        let first =
            IcedWorkData::read_with_home(&config, Some(&home), 1, saved, Focus::Latest).unwrap();
        let mut state = State::default();
        first.apply(&mut state);
        assert_eq!(state.pane(1).unwrap().summary.coordinators.len(), 1);
        assert_eq!(first.indexed_chats.len(), 1);
        assert_eq!(first.pull_requests[0].title, "Retained title");
        assert_eq!(first.pull_requests[1].title, "never-in");
        std::fs::remove_file(transcript).unwrap();
        let mut publications = 0;
        let partial = IcedWorkData::read_with_progress(
            &config,
            &super::TaskSource::iced(&config),
            None,
            1,
            saved,
            Focus::Latest,
            Some(&first),
            false,
            |data| {
                publications += 1;
                data.apply(&mut state);
                let chats = &state.pane(1).unwrap().summary.coordinators;
                assert_eq!(chats.len(), 1);
                assert_eq!(chats[0].id, "indexed-root-chat");
                assert_eq!(chats[0].title, "Retained title");
                assert_eq!(data.pull_requests[0].title, "Retained title");
                assert_eq!(data.pull_requests[1].title, "never-in");
            },
        )
        .unwrap();
        assert_eq!(publications, 1);
        assert_eq!(partial.indexed_chats.len(), 1);
        std::fs::remove_file(
            chat_facts::facts_path(&facts_dir, ChatBackend::Claude, owned[0]).unwrap(),
        )
        .unwrap();
        let full = IcedWorkData::read_with_progress(
            &config,
            &super::TaskSource::iced(&config),
            Some(&home),
            1,
            saved,
            Focus::Latest,
            Some(&partial),
            true,
            |data| {
                data.apply(&mut state);
                assert!(state.pane(1).unwrap().summary.coordinators.is_empty());
                assert_eq!(data.pull_requests, first.pull_requests);
            },
        )
        .unwrap();
        full.apply(&mut state);
        assert!(state.pane(1).unwrap().summary.coordinators.is_empty());
        assert!(full.indexed_chats.is_empty());
        assert_eq!(full.pull_requests.len(), 1);
        assert_eq!(full.pull_requests[0].title, "never-in");
    }
}

/// Iced's tab working directory and derived panel context. Only `cwd` is
/// persisted (as the existing V6 tab `dir`); follow state is runtime-only.
#[derive(Debug)]
pub(crate) struct SessionContext {
    pub cwd: std::path::PathBuf,
    pub terminal_dir: Option<std::path::PathBuf>,
    pub repo: std::path::PathBuf,
    pub task_root: Option<std::path::PathBuf>,
    pub task_context: bool,
    pub panel_repo: Option<std::path::PathBuf>,
    pub follow: gitterm_core::worktree_follow::WorktreeFollow,
    pub observed_events: usize,
    pub follow_listing: bool,
    pub follow_pending: Vec<Vec<std::path::PathBuf>>,
}
impl SessionContext {
    pub(crate) fn panel_root(&self) -> std::path::PathBuf {
        self.task_root
            .clone()
            .or_else(|| self.panel_repo.clone())
            .or_else(|| self.follow.panel_root().map(std::path::Path::to_path_buf))
            .unwrap_or_else(|| self.repo.clone())
    }
}

fn is_tool_input_delta(event: &gitterm_core::chat::types::HarnessEvent) -> bool {
    use gitterm_core::chat::types::HarnessEvent;
    match event {
        HarnessEvent::ItemInputDelta { .. } => true,
        HarnessEvent::SubagentEvent { event, .. } => is_tool_input_delta(event),
        _ => false,
    }
}

impl crate::WorkspaceOwner {
    /// Tool inputs use the same streamed-input tracker and worktree decision
    /// policy as Iced. Git discovery runs off the UI thread.
    pub fn observe_session_worktree_events(
        &mut self,
        workspace: WorkspaceId,
        session: SessionId,
        events: &[gitterm_core::chat::state::AgentEvent],
        cx: &mut gpui::Context<Self>,
    ) {
        let Some(tab) = self.model.session_contexts.get_mut(&session) else {
            return;
        };
        if tab.task_context
            || self
                .model
                .workspaces
                .iter()
                .any(|w| w.id == workspace && w.remote)
        {
            return;
        }
        #[cfg(test)]
        let home: Option<std::path::PathBuf> = None;
        #[cfg(not(test))]
        let home = dirs::home_dir();
        // State::record merges consecutive input deltas into the final row.
        // Consume that row only once a later row makes it immutable; advancing
        // by length while it is still growing loses every subsequent fragment.
        let mutable_tail = matches!(events.last(),
            Some(gitterm_core::chat::state::AgentEvent::Harness(event)) if is_tool_input_delta(event));
        let ready = events.len() - usize::from(mutable_tail);
        for event in events.iter().take(ready).skip(tab.observed_events) {
            if let gitterm_core::chat::state::AgentEvent::Harness(event) = event {
                let candidates = tab.follow.tracker.observe(event, home.as_deref());
                if !candidates.is_empty() {
                    tab.follow_pending.push(candidates);
                }
            }
        }
        tab.observed_events = ready;
        if tab.follow_pending.is_empty() || tab.follow_listing {
            return;
        }
        tab.follow_listing = true;
        let repo = tab.repo.clone();
        let read = cx.background_executor().spawn(async move {
            let worktrees = gitterm_core::worktree_follow::list_worktrees(&repo);
            (repo, worktrees)
        });
        cx.spawn(async move |owner, cx| {
            let (repo, worktrees) = read.await;
            _ = owner.update(cx, |owner, cx| {
                let Some(tab) = owner.model.session_contexts.get_mut(&session) else {
                    return;
                };
                tab.follow_listing = false;
                let calls = std::mem::take(&mut tab.follow_pending);
                if tab.task_context {
                    return;
                }
                match worktrees {
                    Ok(worktrees) => {
                        let repo = gitterm_core::worktree_follow::resolve_for_match(&repo);
                        for candidates in calls {
                            let candidates: Vec<_> = candidates
                                .iter()
                                .map(|path| gitterm_core::worktree_follow::resolve_for_match(path))
                                .collect();
                            let decision = gitterm_core::worktree_follow::decide_all(
                                &candidates,
                                &repo,
                                &worktrees,
                            );
                            let label = match &decision {
                                gitterm_core::worktree_follow::FollowDecision::Follow(active) => {
                                    Some(gitterm_core::worktree_follow::short_worktree_label(
                                        &active.path,
                                        &worktrees,
                                        home.as_deref(),
                                    ))
                                }
                                _ => None,
                            };
                            tab.follow.apply(decision, label);
                        }
                        if owner.model.active_sessions.get(&workspace) == Some(&session) {
                            let root = tab.panel_root();
                            owner.dispatch(
                                crate::workspace_status::Intent::ContextChanged { workspace, root },
                                std::time::Instant::now(),
                                cx,
                            );
                        }
                    }
                    Err(error) => {
                        owner.error = Some(format!("Follow session worktree: {error}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn toggle_session_worktree_follow(
        &mut self,
        workspace: WorkspaceId,
        cx: &mut gpui::Context<Self>,
    ) {
        let Some(id) = self.model.active_sessions.get(&workspace) else {
            return;
        };
        let Some(tab) = self.model.session_contexts.get_mut(id) else {
            return;
        };
        if tab.follow.toggle() {
            let root = tab.panel_root();
            self.dispatch(
                crate::workspace_status::Intent::ContextChanged { workspace, root },
                std::time::Instant::now(),
                cx,
            );
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tab_context_tests {
    use super::*;
    use gitterm_core::chat::{
        state::AgentEvent,
        types::{HarnessEvent, ItemKind},
    };
    use gpui::{AppContext, TestAppContext};
    use std::time::{Duration, Instant};

    #[gpui::test]
    fn streamed_tool_inputs_survive_conversation_merging(cx: &mut TestAppContext) {
        use gitterm_core::{
            chat::state::{Intent, State},
            chat_facts::runtime::LiveFacts,
            harness::claude_parser::{ClaudeFrameParser, ParsedFrame},
            work::pr_created::CreatedPrs,
        };

        let _app = crate::test_app::Cleanup::new(cx);
        let fixtures = [
            include_str!(
                "../../../../tests/fixtures/claude/turn_pr_create_assistant_before_stop.jsonl"
            ),
            include_str!("../../../../tests/fixtures/claude/turn_pr_create_assistant_early.jsonl"),
        ];
        // An observer can run between every fragment or after a whole batch.
        for fixture in fixtures {
            for batch in [1, 3, usize::MAX] {
                for nested in [false, true] {
                    let mut model = crate::workspace_status::WorkspaceStatus::default();
                    let workspace = model.add("/repos/api".into(), Instant::now());
                    let session = SessionId::fixture(41);
                    model.session_contexts.insert(
                        session,
                        SessionContext {
                            cwd: "/repos/api".into(),
                            terminal_dir: None,
                            repo: "/repos/api".into(),
                            task_root: None,
                            task_context: false,
                            panel_repo: None,
                            follow: Default::default(),
                            observed_events: 0,
                            // Keep candidates in the queue; this test needs no git discovery.
                            follow_listing: true,
                            follow_pending: Vec::new(),
                        },
                    );
                    let owner = cx.new(|cx| crate::WorkspaceOwner::new(model, None, cx));
                    let mut parser = ClaudeFrameParser::new();
                    let mut state = State::default();
                    let mut live = LiveFacts::default();
                    let mut prs = CreatedPrs::default();
                    let mut created = Vec::new();
                    let mut count = 0;
                    for line in fixture.lines() {
                        for frame in parser.parse_line(line) {
                            let ParsedFrame::Event(mut event) = frame else {
                                continue;
                            };
                            if nested {
                                event = HarnessEvent::SubagentEvent {
                                    parent_tool_use_id: "placeholder-agent".into(),
                                    event: Box::new(event),
                                };
                            }
                            live.observe(&event, None);
                            created.extend(prs.observe(&event));
                            state.reduce(Intent::Record {
                                event: AgentEvent::Harness(event),
                                now_ms: None,
                            });
                            count += 1;
                            if count % batch == 0 {
                                owner.update(cx, |owner, cx| {
                                    owner.observe_session_worktree_events(
                                        workspace,
                                        session,
                                        &state.conversation,
                                        cx,
                                    )
                                });
                            }
                        }
                    }
                    owner.update(cx, |owner, cx| {
                        owner.observe_session_worktree_events(
                            workspace,
                            session,
                            &state.conversation,
                            cx,
                        );
                        // Re-observation must not duplicate a completed call.
                        owner.observe_session_worktree_events(
                            workspace,
                            session,
                            &state.conversation,
                            cx,
                        );
                    });
                    assert_eq!(
                        created.iter().map(|pr| pr.key().id()).collect::<Vec<_>>(),
                        ["fake/repo#1"]
                    );
                    assert_eq!(live.take_due(Instant::now(), true).unwrap().prs.len(), 1);
                    owner.read_with(cx, |owner, _| {
                        assert_eq!(
                            owner.model.session_contexts[&session].follow_pending,
                            vec![vec![std::path::PathBuf::from(
                                "/repos/api-worktrees/feature"
                            )]],
                            "batch={batch}, nested={nested}"
                        );
                    });
                }
            }
        }
    }

    #[gpui::test]
    fn tab_context_gap5_tools_follow_worktree_and_toggle_preserves_working_directory(
        cx: &mut TestAppContext,
    ) {
        let _app = crate::test_app::Cleanup::new(cx);
        cx.background_executor.allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let linked = temp.path().join("linked");
        std::fs::create_dir(&repo).unwrap();
        let repo = repo.canonicalize().unwrap();
        let git = |args: &[&str]| {
            let output = gitterm_core::git_status::git_command()
                .current_dir(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-q", "-b", "main"]);
        git(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "fixture",
            "--allow-empty",
        ]);
        git(&[
            "worktree",
            "add",
            "-qb",
            "feature",
            linked.to_str().unwrap(),
        ]);
        let linked = linked.canonicalize().unwrap();
        let mut model = crate::workspace_status::WorkspaceStatus::default();
        let workspace = model.add(repo.clone(), Instant::now());
        let session = SessionId::fixture(41);
        model.active_sessions.insert(workspace, session);
        model.session_contexts.insert(
            session,
            SessionContext {
                cwd: repo.clone(),
                terminal_dir: Some(repo.clone()),
                repo: repo.clone(),
                task_root: None,
                task_context: false,
                panel_repo: None,
                follow: Default::default(),
                observed_events: 0,
                follow_listing: false,
                follow_pending: Vec::new(),
            },
        );
        let owner = cx.new(|cx| crate::WorkspaceOwner::new(model, None, cx));
        let events = vec![
            AgentEvent::Harness(HarnessEvent::ItemStarted {
                id: "read".into(),
                kind: ItemKind::ToolCall {
                    name: "Read".into(),
                    input: serde_json::json!({"file_path": linked.join("new.txt")}),
                },
            }),
            AgentEvent::Harness(HarnessEvent::ItemCompleted {
                id: "read".into(),
                output: String::new(),
                is_error: false,
            }),
        ];
        owner.update(cx, |owner, cx| {
            owner.observe_session_worktree_events(workspace, session, &events, cx)
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            if !owner.read_with(cx, |owner, _| {
                owner.model.session_contexts[&session].follow_listing
            }) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "worktree discovery did not finish"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        owner.read_with(cx, |owner, _| {
            assert_eq!(owner.model.workspaces[0].root, linked);
            assert_eq!(owner.model.session_contexts[&session].cwd, repo);
        });
        owner.update(cx, |owner, cx| {
            owner.toggle_session_worktree_follow(workspace, cx)
        });
        owner.read_with(cx, |owner, _| {
            assert_eq!(owner.model.workspaces[0].root, repo)
        });
        owner.update(cx, |owner, cx| {
            owner.toggle_session_worktree_follow(workspace, cx)
        });
        owner.read_with(cx, |owner, _| {
            assert_eq!(owner.model.workspaces[0].root, linked)
        });
        owner.update(cx, |owner, cx| {
            owner.observe_session_worktree_events(workspace, session, &events, cx)
        });
        owner.read_with(cx, |owner, _| {
            assert!(
                !owner.model.session_contexts[&session].follow_listing,
                "replaying unchanged events must not run discovery again"
            )
        });
    }
}

#[cfg(test)]
mod background_parity_tests {
    use super::*;
    #[test]
    fn row85_workspace_pr_catchup_includes_parked_and_cli_but_skips_hosted() {
        crate::work_background::tests::fixture_process(
            "data::background_parity_tests::row85_workspace_pr_catchup_includes_parked_and_cli_but_skips_hosted",
            |root| {
                let config = root.join("config");
                let mut workspace = gitterm_core::workspace_config::initial_workspace(root);
                workspace.active = false;
                workspace.chats = vec!["parked".into(), "cli".into(), "hosted".into()];
                let transcript = concat!(
                    "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"name\":\"Bash\",\"id\":\"create\",\"input\":{\"command\":\"gh pr create\"}}]}}\n",
                    "{\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"create\",\"content\":\"https://github.com/example/docs/pull/20\"}]}}\n"
                );
                let mut entries = Vec::new();
                for id in ["parked", "cli", "hosted", "unowned"] {
                    let path = root.join(format!("{id}.jsonl"));
                    std::fs::write(&path, transcript).unwrap();
                    entries.push(gitterm_core::chats::ChatIndexEntry {
                        id: id.into(),
                        backend: gitterm_core::chats::ChatBackend::Claude,
                        path,
                        cwd: root.into(),
                        repo_root: None,
                        is_worktree: false,
                        branch: None,
                        title: "Example".into(),
                        latest: None,
                        mtime: std::time::SystemTime::UNIX_EPOCH,
                        size: 1,
                        dead_cwd: false,
                        root_id: None,
                        facts: None,
                    });
                }
                let mut opened = workspace.clone();
                opened.active = true;
                let mut tab: gitterm_core::workspace_config::WorkspaceTabConfig =
                    serde_json::from_value(serde_json::json!({"dir":root})).unwrap();
                tab.tab_kind = Some("agent".into());
                tab.agent_config = Some(gitterm_core::chat::types::AgentBackendConfig::Claude {
                    model: "default".into(),
                    permission_mode: None,
                    effort: None,
                });
                tab.chat_session_id = Some("hosted".into());
                opened.tabs = vec![tab];
                catch_up_workspace_index(&config, &[workspace, opened], root, &mut entries);
                assert_eq!(
                    entries[0].facts.as_ref().unwrap().prs[0].key().id(),
                    "example/docs#20"
                );
                assert_eq!(
                    entries[1].facts.as_ref().unwrap().prs[0].key().id(),
                    "example/docs#20"
                );
                assert!(entries[2].facts.is_none());
                assert!(entries[3].facts.is_none());
                assert_eq!(
                    std::fs::metadata(
                        gitterm_core::chat_facts::facts_path(
                            &gitterm_core::chat_facts::facts_dir(&config),
                            gitterm_core::chats::ChatBackend::Claude,
                            "parked"
                        )
                        .unwrap()
                    )
                    .unwrap()
                    .modified()
                    .unwrap(),
                    std::time::SystemTime::UNIX_EPOCH
                );
            },
        );
    }
}

pub(crate) fn scan_work_documents(
    request: &gitterm_core::work::documents::ScanRequest,
) -> Result<gitterm_core::work::documents::ScanResult, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    Ok(gitterm_core::work::documents::scan(
        request,
        &mut WorkGit(runtime),
    ))
}

#[cfg(test)]
#[path = "refresh_churn_tests.rs"]
mod refresh_churn_tests;
