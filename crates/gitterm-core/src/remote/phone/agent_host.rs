//! Workspace-owned chat discovery for the headless agent's phone listener.
use super::{
    claude_chats::{Chat, ChatAttachment, ChatInfo, ClaudeChatRegistry},
    phone_http,
    phones::{PhoneInfo, PhoneRegistry},
    settings::{self, StartReceipt, StartRequest, StartSelection},
    PhoneHost,
};
use crate::{
    chat::types::AgentBackendConfig,
    chats::ChatIndexEntry,
    harness::remote_chat::RemoteClaudeChatStart,
    workspace_config::{WorkspaceConfig, WorkspaceTabConfig},
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use tonic::Status;

/// Legacy name-addressed workspace links require an unambiguous local row.
pub fn workspace_exposure(workspaces: &[WorkspaceConfig<String>]) -> HashMap<&str, bool> {
    let mut exposure = HashMap::new();
    for workspace in workspaces {
        exposure
            .entry(workspace.name.as_str())
            .and_modify(|unique| *unique = false)
            .or_insert(true);
    }
    exposure
}

fn agent_workspaces(
    workspaces: &[WorkspaceConfig<String>],
    all_local: bool,
) -> impl Iterator<Item = &WorkspaceConfig<String>> {
    let exposure = (!all_local).then(|| workspace_exposure(workspaces));
    workspaces.iter().filter(move |workspace| {
        exposure
            .as_ref()
            .is_none_or(|exposure| exposure[workspace.name.as_str()])
    })
}

fn is_registered_claude_tab(tab: &WorkspaceTabConfig) -> bool {
    tab.extra.get("agent_local").and_then(Value::as_bool) != Some(false)
        && (tab
            .extra
            .get("agent_chat_session_id")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty())
            || tab.extra.get("agent_chat_ended").and_then(Value::as_bool) == Some(true))
}

fn is_agent_claude_tab(tab: &WorkspaceTabConfig) -> bool {
    (tab.extra.get("agent_local").and_then(Value::as_bool) == Some(true)
        || is_registered_claude_tab(tab))
        && tab.tab_kind.as_deref() == Some("agent")
        && matches!(tab.agent_config, Some(AgentBackendConfig::Claude { .. }))
}

#[allow(clippy::result_large_err)]
pub fn canonical_dir(path: &str, label: &str) -> Result<PathBuf, Status> {
    let path = Path::new(path);
    if !path.is_absolute() {
        return Err(Status::invalid_argument(format!(
            "{label} must be absolute"
        )));
    }
    let canonical = std::fs::canonicalize(path)
        .map_err(|err| Status::not_found(format!("could not resolve {label}: {err}")))?;
    if !canonical.is_dir() {
        return Err(Status::invalid_argument(format!(
            "{label} is not a directory"
        )));
    }
    Ok(canonical)
}

/// Canonical, existing checkout directories from a workspace's saved grants.
pub fn workspace_checkout_dirs<'a>(
    dir: &'a str,
    repos: &'a [String],
) -> impl Iterator<Item = PathBuf> + 'a {
    std::iter::once(dir)
        .chain(repos.iter().map(String::as_str))
        .filter_map(|root| std::fs::canonicalize(root).ok())
        .filter(|root| root.is_dir())
}

/// Resolve a launch directory within the host workspace's directory or repos.
#[allow(clippy::result_large_err)]
pub fn workspace_cwd(cwd: &str, dir: &str, repos: &[String]) -> Result<String, Status> {
    let cwd = canonical_dir(cwd, "cwd")?;
    let contained = workspace_checkout_dirs(dir, repos).any(|root| cwd.starts_with(root));
    if !contained {
        return Err(Status::permission_denied(
            "cwd is outside workspace dir and repos",
        ));
    }
    cwd.into_os_string()
        .into_string()
        .map_err(|_| Status::invalid_argument("canonical cwd must be UTF-8"))
}

/// Resolve recent phone opens against the same host-owned tabs as discovery.
#[allow(clippy::result_large_err)]
pub fn saved_legacy_claude_start(
    root: &Path,
    session: &str,
    rows: &[WorkspaceConfig<String>],
) -> Result<Option<RemoteClaudeChatStart>, Status> {
    resolve_saved_claude(root, session, rows, false, false)
}

#[allow(clippy::result_large_err)]
pub fn saved_catalog_claude_start(
    root: &Path,
    session: &str,
    workspaces: &[WorkspaceConfig<String>],
) -> Result<Option<RemoteClaudeChatStart>, Status> {
    resolve_saved_claude(root, session, workspaces, true, false)
}

#[allow(clippy::result_large_err)]
fn resolve_saved_claude(
    root: &Path,
    session: &str,
    workspaces: &[WorkspaceConfig<String>],
    all_local: bool,
    phone: bool,
) -> Result<Option<RemoteClaudeChatStart>, Status> {
    let mut matches = agent_workspaces(workspaces, all_local).flat_map(|workspace| {
        workspace.tabs.iter().filter_map(move |tab| {
            (tab.chat_session_id.as_deref() == Some(session) && is_agent_claude_tab(tab))
                .then_some((workspace, tab))
        })
    });
    let Some((workspace, tab)) = matches.next() else {
        return Ok(None);
    };
    if matches.any(|(other_workspace, other_tab)| {
        other_workspace.workspace_uid != workspace.workspace_uid
            || other_workspace.name != workspace.name
            || other_tab.session_uid != tab.session_uid
    }) {
        return Err(Status::already_exists(format!(
            "Claude session {session} has conflicting saved workspace identities"
        )));
    }
    let session_uid = tab.session_uid.clone().ok_or_else(|| {
        Status::failed_precondition(format!("saved Claude session {session} has no session_uid"))
    })?;
    let Some(AgentBackendConfig::Claude {
        model,
        permission_mode,
        effort,
    }) = &tab.agent_config
    else {
        unreachable!("filtered to Claude tabs");
    };
    let model = model.trim();
    let cwd = workspace_cwd(&tab.dir, &workspace.dir, &workspace.repos)?;
    let guidelines = crate::guidelines::for_launch(
        root,
        Path::new(&cwd),
        workspace.guidelines_off,
        crate::guidelines::InstructionFile::Unknown,
    )
    .map(|guidelines| guidelines.text);
    Ok(Some(RemoteClaudeChatStart {
        cwd,
        workspace: workspace.name.clone(),
        workspace_uid: if is_registered_claude_tab(tab) {
            workspace.workspace_uid.clone()
        } else {
            None
        },
        session_uid,
        gitterm_tools: true,
        persist: true,
        allowed_tools: Vec::new(),
        model: (!model.is_empty() && model != "default").then(|| model.to_owned()),
        permission_mode: permission_mode.clone().unwrap_or_else(|| {
            if phone {
                String::new()
            } else {
                "default".into()
            }
        }),
        effort: effort.clone(),
        resume: Some(session.into()),
        chrome: workspace.claude_in_chrome,
        guidelines,
    }))
}

pub struct AgentPhoneHost {
    chats: Arc<ClaudeChatRegistry>,
    recordings: Box<dyn Fn() -> Option<PathBuf> + Send + Sync>,
    workspace_root: PathBuf,
    transcript_home: PathBuf,
    settings: Option<AgentPhoneSettings>,
    catalog_source: Option<CatalogSource>,
    wake: Option<Arc<Continue>>,
}

type ReadCatalogRows = dyn Fn() -> Result<Arc<[WorkspaceConfig<String>]>, Status> + Send + Sync;
type ChatWorkspaceUid = dyn Fn(&str) -> Option<String> + Send + Sync;

struct CatalogSource {
    read: Arc<ReadCatalogRows>,
    chat_workspace_uid: Arc<ChatWorkspaceUid>,
}

type PhoneStartHandler = dyn Fn(PhoneStart<'_>) -> Result<StartReceipt, Status> + Send + Sync;

pub const CONTINUE_CAPABILITY: &str = "chat_continue_v1";

#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContinueTarget {
    Chat,
    Session,
}

pub struct PhoneWake<'a> {
    pub id: &'a str,
    pub target: ContinueTarget,
    pairing: &'a str,
    root: &'a Path,
    catalog_source: Option<&'a CatalogSource>,
    phones: &'a PhoneRegistry,
}

pub(super) fn has_wake_mode(mode: &str) -> bool {
    !mode.trim().is_empty()
}

#[allow(clippy::result_large_err)]
impl PhoneWake<'_> {
    pub fn workspace_root(&self) -> &Path {
        self.root
    }

    pub fn admit_checkout(
        &self,
        workspace: &str,
        workspace_uid: Option<&str>,
        cwd: &str,
    ) -> Result<(), Status> {
        let phone = self
            .phones
            .get(self.pairing)
            .ok_or_else(|| Status::unauthenticated("this phone was revoked"))?;
        phone
            .scope
            .may_send_commands()
            .map_err(Status::permission_denied)?;
        let selector = if self.catalog_source.is_some() {
            workspace_uid.unwrap_or(workspace)
        } else {
            workspace
        };
        let workspace = enabled_workspace(self.catalog_source, selector)?;
        workspace_cwd(cwd, &workspace.dir, &workspace.repos)?;
        Ok(())
    }

    pub fn admit_start(&self, start: &RemoteClaudeChatStart) -> Result<(), Status> {
        self.admit_checkout(&start.workspace, start.workspace_uid.as_deref(), &start.cwd)?;
        if !has_wake_mode(&start.permission_mode) {
            return Err(Status::failed_precondition(
                "chat has no host-owned permission mode",
            ));
        }
        Ok(())
    }

    pub fn saved_start(&self) -> Result<Option<RemoteClaudeChatStart>, Status> {
        let rows = workspace_rows(self.catalog_source)?;
        resolve_saved_claude(
            self.root,
            self.id,
            &rows,
            self.catalog_source.is_some(),
            true,
        )
    }
}

type Continue = dyn Fn(PhoneWake<'_>) -> Result<String, Status> + Send + Sync;

struct AgentPhoneSettings {
    start: Arc<PhoneStartHandler>,
    auto_mode: Arc<dyn Fn() -> bool + Send + Sync>,
}

pub struct PhoneStart<'a> {
    pub workspace: &'a str,
    pub pairing: &'a str,
    pub session_uid: String,
    pub selection: StartSelection,
    root: &'a Path,
    catalog_source: Option<&'a CatalogSource>,
    phones: &'a PhoneRegistry,
    auto_mode: &'a dyn Fn() -> bool,
}

#[allow(clippy::result_large_err)]
impl PhoneStart<'_> {
    pub fn admit(&self) -> Result<WorkspaceConfig<String>, Status> {
        self.admit_phone()?;
        enabled_workspace(self.catalog_source, self.workspace)
    }

    pub fn admit_phone(&self) -> Result<PhoneInfo, Status> {
        let phone = self
            .phones
            .get(self.pairing)
            .ok_or_else(|| Status::unauthenticated("this phone was revoked"))?;
        settings::require_start(&phone).map_err(Status::permission_denied)?;
        Ok(phone)
    }

    pub fn allows_auto(&self) -> bool {
        (self.auto_mode)()
    }

    pub fn resolve(
        &self,
        phone: &PhoneInfo,
        workspace: &WorkspaceConfig<String>,
        allow_auto: bool,
    ) -> Result<RemoteClaudeChatStart, Status> {
        let resolved =
            settings::resolve_start(&host_chat_defaults(self.root), &self.selection, allow_auto)
                .map_err(Status::invalid_argument)?;
        settings::admit_start_mode(phone, &resolved.permission_mode, allow_auto)?;
        let cwd = workspace_cwd(&workspace.dir, &workspace.dir, &workspace.repos)?;
        let guidelines = crate::guidelines::for_launch(
            self.root,
            Path::new(&cwd),
            workspace.guidelines_off,
            crate::guidelines::InstructionFile::Unknown,
        )
        .map(|guidelines| guidelines.text);
        Ok(RemoteClaudeChatStart {
            cwd,
            workspace: workspace.name.clone(),
            workspace_uid: None,
            session_uid: self.session_uid.clone(),
            gitterm_tools: true,
            persist: true,
            allowed_tools: Vec::new(),
            model: resolved.model,
            effort: resolved.effort,
            permission_mode: resolved.permission_mode,
            resume: None,
            chrome: workspace.claude_in_chrome,
            guidelines,
        })
    }
}

#[allow(clippy::result_large_err)]
fn enabled_workspace(
    catalog_source: Option<&CatalogSource>,
    id: &str,
) -> Result<WorkspaceConfig<String>, Status> {
    let workspaces = workspace_rows(catalog_source)?;
    let all_local = catalog_source.is_some();
    let mut by_uid = agent_workspaces(&workspaces, all_local)
        .filter(|workspace| workspace.workspace_uid.as_deref() == Some(id));
    if all_local {
        if let Some(workspace) = by_uid.next() {
            return if by_uid.next().is_none() {
                Ok(workspace.clone())
            } else {
                Err(Status::failed_precondition(
                    "workspace identity is ambiguous",
                ))
            };
        }
    }
    let mut by_name =
        agent_workspaces(&workspaces, all_local).filter(|workspace| workspace.name == id);
    match (by_name.next(), by_name.next()) {
        (Some(workspace), None) => Ok(workspace.clone()),
        _ => Err(Status::not_found("workspace is unavailable to this phone")),
    }
}

#[allow(clippy::result_large_err)]
fn workspace_rows(
    catalog_source: Option<&CatalogSource>,
) -> Result<Arc<[WorkspaceConfig<String>]>, Status> {
    match catalog_source {
        Some(source) => (source.read)(),
        None => Err(Status::unavailable("workspace catalog unavailable")),
    }
}

fn exposed_row(workspace: &WorkspaceConfig<String>, all_local: bool) -> Value {
    if all_local {
        let id = workspace
            .workspace_uid
            .as_deref()
            .unwrap_or(&workspace.name);
        let state = if workspace.active {
            "open"
        } else if workspace.parked.is_some() {
            "parked"
        } else {
            "closed"
        };
        json!({
            "id": id,
            "workspace_uid": workspace.workspace_uid,
            "name": workspace.name,
            "dir": workspace.dir,
            "repos": workspace.repos,
            "color": workspace.color,
            "state": state,
        })
    } else {
        json!({"id": workspace.name, "name": workspace.name})
    }
}

fn host_chat_defaults(root: &Path) -> crate::settings::ChatDefaults {
    #[cfg(target_os = "macos")]
    {
        crate::host_view::current(root)
            .map_or_else(Default::default, |view| view.settings.chat.clone())
    }
    #[cfg(not(target_os = "macos"))]
    {
        use crate::desktop_store::{read_settings, LoadState};
        match read_settings(root) {
            LoadState::Valid(settings) => settings.chat,
            LoadState::Missing => Default::default(),
            LoadState::Refused(error) => {
                eprintln!("[phone] launch settings refused: {error}");
                Default::default()
            }
        }
    }
}

struct Catalog {
    running: Vec<ChatInfo>,
    ordered: Vec<Value>,
    by_session: HashMap<String, Value>,
    by_chat: HashMap<String, Value>,
}

impl AgentPhoneHost {
    pub fn new(
        chats: Arc<ClaudeChatRegistry>,
        recordings: PathBuf,
        workspace_root: PathBuf,
        transcript_home: PathBuf,
    ) -> Self {
        Self::with_recordings_source(
            chats,
            move || Some(recordings.clone()),
            workspace_root,
            transcript_home,
        )
    }

    pub fn with_recordings_source(
        chats: Arc<ClaudeChatRegistry>,
        recordings: impl Fn() -> Option<PathBuf> + Send + Sync + 'static,
        workspace_root: PathBuf,
        transcript_home: PathBuf,
    ) -> Self {
        Self {
            chats,
            recordings: Box::new(recordings),
            workspace_root,
            transcript_home,
            settings: None,
            catalog_source: None,
            wake: None,
        }
    }

    pub fn with_phone_settings(
        mut self,
        start: impl Fn(PhoneStart<'_>) -> Result<StartReceipt, Status> + Send + Sync + 'static,
        auto_mode: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        self.settings = Some(AgentPhoneSettings {
            start: Arc::new(start),
            auto_mode: Arc::new(auto_mode),
        });
        self
    }

    #[allow(clippy::result_large_err)] // Existing phone operations use tonic Status.
    pub fn with_catalog_workspaces(
        mut self,
        read: impl Fn() -> Result<Arc<[WorkspaceConfig<String>]>, Status> + Send + Sync + 'static,
        chat_workspace_uid: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        self.catalog_source = Some(CatalogSource {
            read: Arc::new(read),
            chat_workspace_uid: Arc::new(chat_workspace_uid),
        });
        self
    }

    pub fn with_phone_wake(
        mut self,
        wake: impl Fn(PhoneWake<'_>) -> Result<String, Status> + Send + Sync + 'static,
    ) -> Self {
        self.wake = Some(Arc::new(wake));
        self
    }

    fn catalog(&self) -> Result<Catalog, String> {
        let workspaces = workspace_rows(self.catalog_source.as_ref())
            .map_err(|error| error.message().to_owned())?;
        let all_local = self.catalog_source.is_some();
        let mut by_session = HashMap::new();
        let mut by_pane = HashMap::new();
        let mut ordered = Vec::new();
        let mut by_uid = HashMap::new();
        let mut by_name = HashMap::new();
        for workspace in agent_workspaces(&workspaces, all_local) {
            let row = exposed_row(workspace, all_local);
            let index = ordered.len();
            ordered.push(row.clone());
            if let Some(uid) = workspace.workspace_uid.as_deref() {
                by_uid
                    .entry(uid)
                    .and_modify(|position| *position = None)
                    .or_insert(Some(index));
            }
            by_name
                .entry(workspace.name.as_str())
                .and_modify(|position| *position = None)
                .or_insert(Some(index));
            for tab in &workspace.tabs {
                let Some(id) = &tab.chat_session_id else {
                    continue;
                };
                if is_agent_claude_tab(tab)
                    && tab.session_uid.as_ref().is_some_and(|uid| !uid.is_empty())
                    && workspace_cwd(&tab.dir, &workspace.dir, &workspace.repos).is_ok()
                {
                    by_session.entry(id.clone()).or_insert_with(|| row.clone());
                    if let Some(uid) = tab.session_uid.as_deref() {
                        by_pane
                            .entry(uid)
                            .and_modify(|position| *position = None)
                            .or_insert(Some(index));
                    }
                }
            }
        }
        let mut by_chat = HashMap::new();
        let running: Vec<_> = self
            .chats
            .list_with_acp()
            .into_iter()
            .filter(|chat| {
                let known_uid = self
                    .catalog_source
                    .as_ref()
                    .and_then(|source| (source.chat_workspace_uid)(&chat.chat_id));
                let position = if let Some(uid) = known_uid {
                    by_uid.get(uid.as_str()).copied().flatten()
                } else if all_local && by_pane.contains_key(chat.session_uid.as_str()) {
                    by_pane.get(chat.session_uid.as_str()).copied().flatten()
                } else {
                    by_name.get(chat.workspace.as_str()).copied().flatten()
                };
                let Some(row) = position.and_then(|index| ordered.get(index)) else {
                    return false;
                };
                by_chat.insert(chat.chat_id.clone(), row.clone());
                if let Some(id) = chat.phone_claude_session_id() {
                    // Runtime ownership wins over an older saved tab identity.
                    by_session.insert(id.to_owned(), row.clone());
                }
                true
            })
            .collect();
        Ok(Catalog {
            running,
            ordered,
            by_session,
            by_chat,
        })
    }

    /// The published index. Only a phone that asks before the agent's first
    /// walk finishes waits for it, so chats never look missing after a restart.
    fn index(&self) -> Result<crate::find::IndexSnapshot, String> {
        let index = crate::find::shared_local_index(&self.transcript_home);
        let snapshot = index.snapshot();
        if snapshot.generation == 0 {
            return index.refresh();
        }
        Ok(snapshot)
    }

    fn recent<'a>(
        snapshot: &'a crate::find::IndexSnapshot,
        catalog: &'a Catalog,
    ) -> impl Iterator<Item = &'a ChatIndexEntry> {
        snapshot
            .entries
            .iter()
            .filter(|entry| {
                entry.backend == crate::chats::ChatBackend::Claude
                    && catalog.by_session.contains_key(&entry.id)
            })
            .take(phone_http::RECENT_CHATS)
    }
}

// Filename-matched fallback for a running session not resolved by an index yet.
// Parse only candidates, preserving the index's message-recency ordering.
fn locate_transcript(home: &Path, session: &str) -> Result<Option<PathBuf>, String> {
    if session.is_empty()
        || !session
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err("invalid session id".into());
    }
    let projects = home.join(".claude/projects");
    let dirs = match std::fs::read_dir(&projects) {
        Ok(dirs) => dirs,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("read transcript projects: {e}")),
    };
    let mut candidates = Vec::new();
    for dir in dirs {
        let dir = dir
            .map_err(|e| format!("read transcript project: {e}"))?
            .path();
        if dir.is_dir() {
            candidates.push(dir.join(format!("{session}.jsonl")));
        }
    }
    candidates.reverse();
    candidates.insert(0, projects.join(format!("{session}.jsonl")));
    let mut newest = None;
    for path in candidates {
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() => {
                if let Some(entry) = crate::find::index::claude_session_entry(&path) {
                    if newest
                        .as_ref()
                        .is_none_or(|(mtime, _)| entry.mtime > *mtime)
                    {
                        newest = Some((entry.mtime, path));
                    }
                }
            }
            Ok(_) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(format!("stat transcript: {e}")),
        }
    }
    Ok(newest.map(|(_, path)| path))
}

impl AgentPhoneHost {
    fn history_path(&self, id: &str) -> Result<Option<PathBuf>, String> {
        let catalog = self.catalog()?;
        let runtime = catalog.running.iter().find(|chat| {
            !chat.is_acp && (chat.chat_id == id || chat.phone_claude_session_id() == Some(id))
        });
        let session = runtime
            .and_then(ChatInfo::phone_claude_session_id)
            .unwrap_or(id);
        if runtime.is_some() {
            let owner = crate::find::shared_local_index(&self.transcript_home);
            // A published index path takes precedence over an older registry
            // entry, including duplicate IDs whose newest transcript changed.
            let path = owner
                .claude_session_path(session)
                .or_else(|| self.chats.transcript_path(session));
            let path = match path {
                Some(path) if path.is_file() => Some(path),
                _ => locate_transcript(&self.transcript_home, session)?,
            };
            if let Some(path) = path {
                self.chats.record_transcript_path(session, path.clone());
                return Ok(Some(path));
            }
            if self.chats.transcript_path(session).is_some() {
                return Err(format!(
                    "the transcript of running session {session} is gone"
                ));
            }
            return Ok(None);
        }
        let snapshot = self.index()?;
        // Match the app's bounded recent authority, while keeping running
        // sessions readable even when they are older than the recent window.
        let entry = Self::recent(&snapshot, &catalog).find(|entry| entry.id == session);
        let Some(entry) = entry else {
            return Ok(None);
        };
        Ok(Some(entry.path.clone()))
    }
}

impl PhoneHost for AgentPhoneHost {
    fn recordings_dir(&self) -> Option<PathBuf> {
        (self.recordings)()
    }

    fn listing(&self) -> Result<Value, String> {
        let catalog = self.catalog()?;
        let snapshot = self.index()?;
        let mut entries: Vec<_> = Self::recent(&snapshot, &catalog).cloned().collect();
        // Keep indexed titles for running chats outside the recent window.
        let recent_ids: std::collections::HashSet<_> =
            entries.iter().map(|entry| entry.id.clone()).collect();
        entries.extend(catalog.running.iter().filter_map(|chat| {
            let id = chat.phone_claude_session_id()?;
            if recent_ids.contains(id) {
                return None;
            }
            snapshot.claude_entry(id).cloned()
        }));
        let (mut running, mut recent) =
            phone_http::chats_listing_with_repo(catalog.running, &entries, |cwd| {
                let checkout = snapshot.checkout_root(cwd);
                checkout
                    .file_name()
                    .unwrap_or(checkout.as_os_str())
                    .to_string_lossy()
                    .into_owned()
            });
        for row in &mut running {
            row["workspace"] =
                catalog.by_chat[row["chat_id"].as_str().ok_or("missing chat id")?].clone();
        }
        for row in &mut recent {
            row["workspace"] =
                catalog.by_session[row["session_id"].as_str().ok_or("missing session id")?].clone();
        }
        Ok(json!({"running": running, "recent": recent, "workspaces": catalog.ordered}))
    }

    fn list_chats(&self) -> Result<(Vec<Value>, Vec<Value>), String> {
        let listing = self.listing()?;
        Ok((
            listing["running"]
                .as_array()
                .ok_or("missing running chats")?
                .clone(),
            listing["recent"]
                .as_array()
                .ok_or("missing recent chats")?
                .clone(),
        ))
    }

    fn history(&self, id: &str) -> Result<Option<Vec<Value>>, String> {
        self.history_path(id)?
            .as_deref()
            .map(phone_http::history_events_from_path)
            .transpose()
    }

    fn history_page(
        &self,
        id: &str,
        before: Option<&str>,
    ) -> Result<Option<phone_http::HistoryPage>, phone_http::HistoryPageError> {
        self.history_path(id)
            .map_err(phone_http::HistoryPageError::Read)?
            .as_deref()
            .map(|path| phone_http::history_page_from_path(path, id, before))
            .transpose()
    }

    fn attach(&self, id: &str, after: Option<u64>) -> Option<ChatAttachment> {
        let chat = self.chats.get(id)?;
        if !self.chat_available(&chat) {
            return None;
        }
        if chat.is_acp() {
            chat.attach_acp_phone(after)
        } else {
            chat.attach_phone(after)
        }
    }

    fn attach_for_command(&self, id: &str) -> Option<ChatAttachment> {
        let chat = self.chats.get(id)?;
        if !self.chat_available(&chat) {
            return None;
        }
        if chat.is_acp() {
            chat.attach(None, true)
        } else {
            chat.attach_phone(None)
        }
    }

    fn capabilities(&self) -> &[&str] {
        if self.wake.is_some() && self.settings.is_some() {
            const FULL: &[&str] = &[
                settings::START_CAPABILITY,
                settings::SETTINGS_CAPABILITY,
                settings::READY_CAPABILITY,
                settings::PAGES_CAPABILITY,
                CONTINUE_CAPABILITY,
            ];
            FULL
        } else if self.settings.is_some() {
            settings::CAPABILITIES
        } else {
            &[settings::READY_CAPABILITY, settings::PAGES_CAPABILITY]
        }
    }

    fn launch_options(&self, phone: &PhoneInfo, workspace: &str) -> Result<Value, Status> {
        let workspace = enabled_workspace(self.catalog_source.as_ref(), workspace)?;
        workspace_cwd(&workspace.dir, &workspace.dir, &workspace.repos)?;
        Ok(settings::launch_options(
            &host_chat_defaults(&self.workspace_root),
            phone,
            self.allow_auto_mode(),
        ))
    }

    fn start_chat(
        &self,
        phones: &PhoneRegistry,
        pairing: &str,
        workspace: &str,
        request: StartRequest,
    ) -> Result<StartReceipt, Status> {
        let settings = self
            .settings
            .as_ref()
            .ok_or_else(|| Status::unimplemented("new chats are unavailable"))?;
        let (session_uid, selection) = request.selection().map_err(Status::invalid_argument)?;
        (settings.start)(PhoneStart {
            workspace,
            pairing,
            session_uid,
            selection,
            root: &self.workspace_root,
            catalog_source: self.catalog_source.as_ref(),
            phones,
            auto_mode: &*settings.auto_mode,
        })
    }

    fn continue_chat(
        &self,
        phones: &PhoneRegistry,
        pairing: &str,
        id: &str,
        target: ContinueTarget,
    ) -> Result<String, Status> {
        let wake = self
            .wake
            .as_ref()
            .ok_or_else(|| Status::unimplemented("chat continuation is unavailable"))?;
        wake(PhoneWake {
            id,
            target,
            pairing,
            root: &self.workspace_root,
            catalog_source: self.catalog_source.as_ref(),
            phones,
        })
    }

    fn running_chat(&self, id: &str) -> Option<Arc<Chat>> {
        let chat = self.chats.get(id)?;
        (!chat.is_acp() && self.chat_available(&chat)).then_some(chat)
    }

    fn allow_auto_mode(&self) -> bool {
        self.settings
            .as_ref()
            .is_some_and(|settings| (settings.auto_mode)())
    }

    fn device_command(
        &self,
        phone: PhoneInfo,
        phones: Arc<PhoneRegistry>,
        chat: Arc<Chat>,
        command: crate::chat::types::HarnessCommand,
    ) -> super::CommandFuture {
        if !self.chat_available(&chat) {
            return Box::pin(async { Err("chat is not running".into()) });
        }
        let request = chat.phone_request_instance(&command);
        let auto = self
            .settings
            .as_ref()
            .map(|settings| settings.auto_mode.clone());
        Box::pin(async move {
            let current = phones.get(&phone.id).ok_or("this phone was revoked")?;
            current.scope.may_send_commands()?;
            chat.send_phone_with_mode_policy(
                command,
                request,
                Arc::new(move |mode| {
                    phones.get(&phone.id).is_some_and(|phone| {
                        settings::admit_mode(
                            &phone,
                            mode,
                            mode == "auto" && auto.as_ref().is_some_and(|read| read()),
                        )
                        .is_ok()
                    })
                }),
            )
        })
    }

    fn chat_available(&self, chat: &Chat) -> bool {
        // Retained attachments must still deliver a listed chat's final exit
        // event after the registry has removed it from the running list.
        let id = self
            .catalog_source
            .as_ref()
            .and_then(|source| (source.chat_workspace_uid)(chat.chat_id()));
        enabled_workspace(
            self.catalog_source.as_ref(),
            id.as_deref().unwrap_or(chat.workspace()),
        )
        .is_ok()
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::claude_chats::ChatMetadata;
    use super::*;
    pub(in crate::remote::phone) fn use_fixture_catalog(
        host: AgentPhoneHost,
        root: &Path,
    ) -> AgentPhoneHost {
        let root = root.to_path_buf();
        #[allow(clippy::result_large_err)]
        let rows = move || {
            crate::workspace_document::read_legacy_local_workspaces(&root)
                .map(Arc::from)
                .map_err(Status::internal)
        };
        host.with_catalog_workspaces(rows, |_| None)
    }

    use crate::{chat::types::HarnessCommand, harness::claude::ClaudeSessionConfig};

    #[cfg(target_os = "macos")]
    #[test]
    fn stage6_phone_start_uses_host_settings() {
        let desktop = tempfile::tempdir().unwrap();
        std::fs::write(
            desktop.path().join("settings.json"),
            br#"{"chat":{"default_model":"sonnet"}}"#,
        )
        .unwrap();
        let phones = PhoneRegistry::load(desktop.path()).unwrap();
        let phone = PhoneInfo {
            id: "paired".into(),
            name: "fixture".into(),
            scope: super::super::phones::PhoneScope::Act,
            chat_start_grant: true,
            created_unix_secs: 0,
            last_seen_unix_secs: 0,
        };
        let workspace = serde_json::from_value(json!({
            "name": "fixture", "dir": desktop.path(), "abbrev": "F", "color": "blue", "tabs": []
        }))
        .unwrap();
        let mut start = PhoneStart {
            workspace: "fixture",
            pairing: "paired",
            session_uid: uuid::Uuid::new_v4().to_string(),
            selection: StartSelection::Inherit(Default::default()),
            root: desktop.path(),
            catalog_source: None,
            phones: &phones,
            auto_mode: &|| false,
        };
        let defaults = crate::settings::ChatDefaults::default().new_chat_selection();
        // Nobody chose a mode: the phone may not use Auto, so the chat asks.
        let asking = start.resolve(&phone, &workspace, false).unwrap();
        assert_eq!(asking.permission_mode, "default");
        let chat_defaults = crate::settings::ChatDefaults::default();
        for (allow_auto, mode) in [(false, "default"), (true, "auto")] {
            assert_eq!(
                settings::launch_options(&chat_defaults, &phone, allow_auto)["defaults"]
                    ["permission_mode"],
                mode
            );
        }
        start.selection = StartSelection::Inherit(crate::chats::ClaudeLaunchOverrides {
            permission_mode: Some("auto".into()),
            ..Default::default()
        });
        let denied = start.resolve(&phone, &workspace, false).unwrap_err();
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);
        assert!(denied
            .message()
            .contains("Auto mode is disabled on the host Mac"));
        start.selection = StartSelection::Inherit(Default::default());
        let resolved = start.resolve(&phone, &workspace, true).unwrap();
        assert_eq!(resolved.model.as_deref(), Some(defaults.model.as_str()));
        assert_eq!(resolved.permission_mode, "auto");
        let mut settings = crate::settings::DesktopSettings::default();
        settings.chat.default_model = "haiku".into();
        crate::host_view::publish(
            desktop.path(),
            crate::host_view::HostView {
                settings: Arc::new(settings),
                guidelines: Default::default(),
                profiles: None,
            },
        );
        assert_eq!(
            start
                .resolve(&phone, &workspace, true)
                .unwrap()
                .model
                .as_deref(),
            Some("haiku")
        );
    }

    #[test]
    fn running_locator_chooses_newest_duplicate_and_rejects_traversal() {
        let home = tempfile::tempdir().unwrap();
        let old = home.path().join(".claude/projects/old/session.jsonl");
        let new = home.path().join(".claude/projects/new/session.jsonl");
        for path in [&old, &new] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, json!({"type":"user","cwd":home.path(),"message":{"role":"user","content":"fixture"}}).to_string()).unwrap();
        }
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        assert_eq!(
            locate_transcript(home.path(), "session").unwrap(),
            Some(new.clone())
        );
        assert!(locate_transcript(home.path(), "../session").is_err());
        // Filesystem recency can differ from the index's message recency.
        for (path, timestamp) in [
            (&old, "2026-02-01T00:00:00Z"),
            (&new, "2026-01-01T00:00:00Z"),
        ] {
            std::fs::write(path, json!({"type":"user","cwd":home.path(),"timestamp":timestamp,"message":{"role":"user","content":"fixture"}}).to_string()).unwrap();
        }
        let snapshot = crate::find::shared_local_index(home.path())
            .refresh()
            .unwrap();
        assert_eq!(
            locate_transcript(home.path(), "session").unwrap().as_ref(),
            Some(&snapshot.entries[0].path)
        );
        assert_eq!(snapshot.entries[0].path, old);
    }

    #[tokio::test]
    async fn workspace_catalog_scopes_recent_and_history_by_session_ownership() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let outside_tab_dir = {
            let link = root.path().join("outside");
            std::os::unix::fs::symlink(outside.path(), &link).unwrap();
            link
        };
        #[cfg(not(unix))]
        let outside_tab_dir = outside.path().to_path_buf();
        let project = root.path().join(".claude/projects/fixture");
        std::fs::create_dir_all(&project).unwrap();
        for id in [
            "saved",
            "missing-uid",
            "outside-root",
            "running",
            "terminal",
            "disabled",
            "foreign",
            "app-hosted",
            "mirror",
        ] {
            let transcript = format!(
                "{}\n{}\n",
                json!({"type":"user", "cwd":root.path(), "message":{"role":"user","content":format!("Prompt {id}")}}),
                json!({"type":"assistant", "message":{"role":"assistant","content":[{"type":"text","text":"Reply"}]}})
            );
            std::fs::write(project.join(format!("{id}.jsonl")), transcript).unwrap();
        }
        // No walk yet: the first phone request waits for one.
        assert_eq!(
            crate::find::shared_local_index(root.path())
                .snapshot()
                .generation,
            0
        );
        let tab = |id: &str| json!({"dir": root.path(), "tab_kind":"agent", "agent_config":{"backend":"claude", "model":"fixture"}, "chat_session_id":id, "agent_local":true, "session_uid":uuid::Uuid::new_v4().to_string()});
        let mut registered = tab("saved");
        registered.as_object_mut().unwrap().remove("agent_local");
        registered["agent_chat_session_id"] = json!("registered-handle");
        let mut missing_uid = tab("missing-uid");
        missing_uid.as_object_mut().unwrap().remove("session_uid");
        let mut outside_tab = tab("outside-root");
        outside_tab["dir"] = json!(outside_tab_dir);
        let mut app_tab = tab("app-hosted");
        app_tab["agent_local"] = json!(false);
        let mut mirror_tab = tab("mirror");
        mirror_tab["agent_local"] = json!(false);
        mirror_tab["agent_chat_session_id"] = json!("foreign-handle");
        let file = json!({"active_workspace":0, "workspaces":[
            {"name":"Second", "abbrev":"S", "color":"blue", "dir":root.path(), "run_chats_in_agent":true, "tabs":[]},
            {"name":"First", "abbrev":"F", "color":"blue", "dir":root.path(), "run_chats_in_agent":true, "tabs":[registered, missing_uid, outside_tab, app_tab, mirror_tab, {"dir":root.path(), "chat_session_id":"terminal"}]},
            {"name":"Disabled", "abbrev":"D", "color":"blue", "dir":root.path(), "tabs":[tab("disabled")]},
            {"name":"Remote", "abbrev":"R", "color":"blue", "dir":"/fixture", "run_chats_in_agent":true, "location":{"kind":"remote_agent", "remote_id":"elsewhere", "workspace_id":"remote", "root":"/fixture"}, "tabs":[tab("foreign")]}
        ]});
        let bytes = serde_json::to_vec(&file).unwrap();
        std::fs::write(root.path().join("workspaces.json"), &bytes).unwrap();
        let registry = ClaudeChatRegistry::with_parts(
            Default::default(),
            Arc::new(|_| panic!("discovery must not launch Claude")),
            Arc::new(std::time::SystemTime::now),
        );
        for (id, workspace) in [
            ("running", "Second"),
            ("unowned", ""),
            ("hidden", "Disabled"),
            ("owner-outside", "First"),
        ] {
            let config = ClaudeSessionConfig {
                cwd: if id == "owner-outside" {
                    outside.path().into()
                } else {
                    root.path().into()
                },
                resume: Some(id.into()),
                snapshot_facts_dir: None,
                model: None,
                permission_mode: "default".into(),
                effort: None,
                wire_log_dir: None,
                mcp_servers: vec![],
                chrome: false,
                guidelines_file: None,
                guidelines_content: None,
            };
            registry
                .restore_lazy(
                    id.into(),
                    config,
                    ChatMetadata {
                        workspace: workspace.into(),
                        session_uid: id.into(),
                        persist: true,
                    },
                    false,
                )
                .unwrap();
        }
        let host = Arc::new(use_fixture_catalog(
            AgentPhoneHost::new(
                registry.clone(),
                root.path().join("recordings"),
                root.path().into(),
                root.path().into(),
            ),
            root.path(),
        ));
        #[cfg(feature = "acp-host")]
        {
            struct Watcher;
            impl super::super::claude_chats::ChatEventWatcher for Watcher {
                fn observe(&self, _: &str, _: &crate::chat::types::HarnessEvent) {}
            }
            let acp = registry
                .restore_acp(
                    "acp-fixture".into(),
                    root.path().into(),
                    ChatMetadata {
                        workspace: "Second".into(),
                        session_uid: "acp-fixture".into(),
                        persist: true,
                    },
                    Box::new(|_| panic!("phone must not start an ACP provider")),
                    false,
                    false,
                    Arc::new(Watcher),
                    Some(root.path().into()),
                )
                .unwrap();
            assert!(host.attach("acp-fixture", Some(0)).is_some());
            assert!(host.chat_available(&acp));
            assert!(host.command(acp, HarnessCommand::Shutdown).await.is_err());
        }
        let listing = host.listing().unwrap();
        let listed = listing["workspaces"].as_array().unwrap();
        assert_eq!(
            listed
                .iter()
                .map(|row| row["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["Second", "First", "Disabled"]
        );
        assert!(listed.iter().all(|row| row["state"] == "open"));
        let running = listing["running"].as_array().unwrap();
        assert_eq!(
            running
                .iter()
                .filter(|row| row["backend"] == "claude")
                .count(),
            3
        );
        assert_eq!(running.len(), 3 + usize::from(cfg!(feature = "acp-host")));
        #[cfg(feature = "acp-host")]
        assert!(running.iter().any(|row| {
            row["chat_id"] == "acp-fixture"
                && row["backend"] == "acp"
                && row["workspace"]["id"] == "Second"
                && row["claude_session_id"].is_null()
        }));
        assert!(host.attach("owner-outside", None).is_some());
        for (chat, workspace) in [
            ("running", "Second"),
            ("hidden", "Disabled"),
            ("owner-outside", "First"),
        ] {
            assert!(running
                .iter()
                .any(|row| row["chat_id"] == chat && row["workspace"]["id"] == workspace));
        }
        let recent = listing["recent"].as_array().unwrap();
        assert!(recent.iter().all(|r| r["session_id"] != "missing-uid"));
        assert!(recent.iter().all(|r| r["session_id"] != "outside-root"));
        assert_eq!(recent.len(), 3);
        assert!(recent
            .iter()
            .any(|r| r["session_id"] == "saved" && r["workspace"]["id"] == "First"));
        assert!(recent
            .iter()
            .any(|r| r["session_id"] == "running" && r["workspace"]["id"] == "Second"));
        assert!(host.history("saved").unwrap().is_some());
        assert!(host.history("disabled").unwrap().is_some());
        let owner = crate::find::shared_local_index(root.path());
        let before = owner.refresh().unwrap().generation;
        let full = host.history("running").unwrap().unwrap();
        let expected =
            phone_http::history_events_from_path(&project.join("running.jsonl")).unwrap();
        assert_eq!(
            full, expected,
            "running history retains the full wire payload"
        );
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let slow = owner.clone();
        let walking = std::thread::spawn(move || slow.test_refresh_paused(started_tx, release_rx));
        started_rx.recv().unwrap();
        let passes = owner.passes_started();
        let reader = host.clone();
        let (history_tx, history_rx) = std::sync::mpsc::channel();
        let history =
            std::thread::spawn(move || history_tx.send(reader.history("running")).unwrap());
        let result = history_rx.recv_timeout(std::time::Duration::from_secs(1));
        // Always release the fixture worker, including on a regression.
        release_tx.send(()).unwrap();
        walking.join().unwrap();
        history.join().unwrap();
        assert_eq!(
            result
                .expect("known running history must not wait for an unrelated walk")
                .unwrap()
                .unwrap(),
            expected
        );
        assert_eq!(
            owner.passes_started(),
            passes,
            "history starts no index pass"
        );
        assert!(registry.transcript_path("running").is_some());
        assert_eq!(owner.refresh().unwrap().generation, before);
        for id in [
            "missing-uid",
            "outside-root",
            "terminal",
            "foreign",
            "unowned",
            "app-hosted",
            "mirror",
            "../saved",
        ] {
            assert!(host.history(id).unwrap().is_none(), "{id}");
        }
        assert_eq!(host.recordings_dir(), Some(root.path().join("recordings")));
        // Live changes are read afresh and never saved back by phone discovery.
        assert_eq!(
            std::fs::read(root.path().join("workspaces.json")).unwrap(),
            bytes
        );
        // The command path still targets the registry, rather than a composer.
        assert!(host
            .command(registry.get("running").unwrap(), HarnessCommand::Interrupt)
            .await
            .is_ok());
        std::fs::write(root.path().join("workspaces.json"), b"malformed").unwrap();
        assert!(host.listing().is_err());
        assert!(host.history("saved").is_err());
        assert!(!host.chat_available(&registry.get("running").unwrap()));
        assert!(host.attach("running", None).is_none());
    }
}
