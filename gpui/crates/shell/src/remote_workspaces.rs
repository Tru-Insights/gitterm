//! Host workspace discovery and persistent mirrors. Only explicit opens create workspaces.

mod chats;
use crate::{
    Shell, WorkspaceId,
    remote_catalog::{WatchRetry, next_retry},
    remote_client::RemoteClient,
    workspace_config::{LiveWorkspaceSaved, LiveWorkspaces},
};
use gitterm_core::{
    chat::types::AcpAgent,
    remote::{
        catalog::CATALOG_TAB_ID,
        client::{AgentWorkspace, RunningClaudeChat, watch_rpc_failed},
        config::{RemoteAgentAuthConfig, RemoteAgentConfig, WorkspaceLocationConfig},
        task_host_link::{AcpChatBinding, CheckoutBinding},
    },
    tasks::AgentDeliveryRecipient,
    workspace_config::{WorkspaceConfig, WorkspaceTabConfig, WorkspacesFile},
};
use gpui::{
    AppContext as _, Context, InteractiveElement as _, ParentElement as _, Styled as _, Window, div,
};
use gpui_component::button::Button;
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::Path,
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};

pub(crate) const MIRROR: &str = "agent_workspace";
pub(crate) const DETACH: &str = "remote_chat_tabs";
const SUPPRESSED: &str = "suppressed_agent_chats";

// A saved remote ID can be reused for a different host or credential identity.
type WorkerKey = (String, String, String, String);

fn token_ref(remote: &RemoteAgentConfig) -> &str {
    let RemoteAgentAuthConfig::Token { token_ref } = &remote.auth;
    token_ref
}

fn worker_key(remote: &RemoteAgentConfig, workspace: &str) -> WorkerKey {
    (
        remote.id.clone(),
        workspace.to_owned(),
        remote.endpoint.clone(),
        token_ref(remote).to_owned(),
    )
}

fn matches_worker_key(key: &WorkerKey, remote: &RemoteAgentConfig, workspace: &str) -> bool {
    key.0 == remote.id
        && key.1 == workspace
        && key.2 == remote.endpoint
        && key.3 == token_ref(remote)
}

type WorkerSummary = gitterm_core::remote::protocol::v6::WorkerSummary;
type WorkerResults = Vec<(String, Result<Vec<WorkerSummary>, String>)>;

#[derive(Clone, Default)]
pub(crate) struct WorkerRows(Rc<RefCell<BTreeMap<String, WorkerSummary>>>);

impl PartialEq for WorkerRows {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl WorkerRows {
    pub(crate) fn read(&self) -> std::cell::Ref<'_, BTreeMap<String, WorkerSummary>> {
        self.0.borrow()
    }

    fn from_rows(rows: Vec<WorkerSummary>) -> Self {
        Self(Rc::new(RefCell::new(
            rows.into_iter()
                .enumerate()
                .map(|(index, row)| (index.to_string(), row))
                .collect(),
        )))
    }
}

type WorkerEvent = gitterm_core::remote::protocol::v6::WatchWorkerSummariesEvent;

async fn watch_workers(
    backend: impl Fn() -> Result<gitterm_core::remote::client::RemoteAgentBackend, String>,
    uid: String,
    send: tokio::sync::mpsc::Sender<Result<WorkerEvent, String>>,
) {
    let mut retry = WatchRetry::default();
    loop {
        let open = async {
            backend()?
                .watch_worker_summaries(vec![uid.clone()], None)
                .await
                .map_err(|error| error.to_string())
        };
        let opened = tokio::select! {
            () = send.closed() => return,
            result = open => result,
        };
        let mut first = true;
        let error = match opened {
            Ok(mut stream) => loop {
                let result = tokio::select! {
                    biased;
                    () = send.closed() => return,
                    message = stream.message() => message,
                };
                let event = match result {
                    Ok(Some(event)) => {
                        if event.rows.iter().any(|edit| edit.workspace_uid != uid) {
                            break "Host worker stream returned another workspace".into();
                        }
                        event
                    }
                    Ok(None) => break "Host worker stream closed".into(),
                    Err(error) => {
                        break watch_rpc_failed("watch_worker_summaries", error).to_string();
                    }
                };
                if first {
                    if !event.snapshot && !event.reset {
                        break "Host worker watch did not start with a snapshot".into();
                    }
                    first = false;
                    retry.snapshot_opened();
                }
                if send.send(Ok(event)).await.is_err() {
                    return;
                }
            },
            Err(error) => error,
        };
        if !retry.wait(&send, error, Err).await {
            return;
        }
    }
}

fn apply_worker_event(
    rows: &mut BTreeMap<String, gitterm_core::remote::protocol::v6::WorkerSummary>,
    event: WorkerEvent,
) -> bool {
    if event.snapshot || event.reset {
        let next = event
            .rows
            .into_iter()
            .filter_map(|edit| edit.row.map(|row| (edit.row_id, row)))
            .collect();
        if *rows == next {
            return false;
        }
        *rows = next;
        return true;
    }
    let mut changed = false;
    for edit in event.rows {
        if let Some(row) = edit.row {
            if rows.get(&edit.row_id) != Some(&row) {
                rows.insert(edit.row_id, row);
                changed = true;
            }
        } else {
            changed |= rows.remove(&edit.row_id).is_some();
        }
    }
    changed
}

pub(crate) struct LocalChatAdopted {
    pub(crate) workspace: WorkspaceId,
    pub(crate) uid: String,
}
impl gpui::EventEmitter<LocalChatAdopted> for crate::owner::WorkspaceOwner {}

#[derive(Default)]
pub(crate) struct ClosedChats(Vec<(Option<MirrorClosedTab>, String)>);

struct MirrorClosedTab {
    host: WorkerKey,
    workspace: WorkspaceId,
    tab: crate::SessionId,
}
impl gpui::Global for ClosedChats {}

fn remove_closed_tabs(workspace: &mut WorkspaceConfig, closed: &[String]) {
    remove_closed_tabs_if(workspace, |tab| {
        tab.session_uid
            .as_ref()
            .is_some_and(|uid| closed.contains(uid))
    });
    for uid in closed {
        clear_suppression(workspace, uid);
    }
}

fn remove_closed_tabs_if(
    workspace: &mut WorkspaceConfig,
    should_remove: impl Fn(&WorkspaceTabConfig) -> bool,
) -> Vec<String> {
    let active = workspace.active_tab;
    let mut before = 0;
    let mut index = 0;
    let mut removed = Vec::new();
    workspace.tabs.retain(|tab| {
        let remove = should_remove(tab);
        if remove && active.is_some_and(|active| index < active) {
            before += 1;
        }
        if remove && let Some(uid) = &tab.session_uid {
            removed.push(uid.clone());
        }
        index += 1;
        !remove
    });
    if !removed.is_empty() {
        workspace.active_tab = active.and_then(|active| {
            (!workspace.tabs.is_empty())
                .then(|| active.saturating_sub(before).min(workspace.tabs.len() - 1))
        });
    }
    removed
}

/// Only the agent's explicit requested-close event enters here. Unregister and
/// link loss retain saved tabs, including lazily resumable chats after restart.
pub(crate) fn closed_on_host(uid: String, cx: &mut Context<crate::task_host::TaskHostOwner>) {
    let Some(store) = cx.try_global::<LiveWorkspaces>().map(|s| s.0.clone()) else {
        return;
    };
    let Some(owner) = cx
        .try_global::<crate::work_sidebar::IcedWorkSource>()
        .map(|s| s.owner.clone())
    else {
        return;
    };
    let closed = uid.clone();
    let receipt = store.transact_workspaces_with(
        move |file| {
            let mut changed = false;
            for w in &mut file.workspaces {
                if remote_id(w).is_none()
                    && w.tabs.iter().any(|t| {
                        crate::local_agent::is_agent_tab(t)
                            && t.session_uid.as_ref() == Some(&closed)
                    })
                {
                    remove_closed_tabs(w, std::slice::from_ref(&closed));
                    changed = true;
                }
            }
            Ok(changed)
        },
        |file, changed| changed.then(|| file.clone()),
    );
    let root = store.root().to_path_buf();
    cx.spawn(async move |_, cx| {
        let result = cx
            .background_executor()
            .spawn(async move { receipt.wait_ordered() })
            .await;
        _ = owner.update(cx, |owner, cx| match result {
            Ok((order, document)) => {
                if let Some(document) = document {
                    owner.apply_desktop_ack(&root, (order, document), cx);
                }
                if cx.try_global::<ClosedChats>().is_none() {
                    cx.set_global(ClosedChats::default());
                }
                cx.global_mut::<ClosedChats>().0.push((None, uid));
            }
            Err(error) => {
                owner.error = Some(format!("Close agent chat tab: {error}"));
                cx.notify();
            }
        });
    })
    .detach();
}

#[derive(Default)]
pub(crate) struct State {
    pub catalogs: HashMap<String, Result<Arc<Vec<AgentWorkspace>>, String>>,
    catalog_watches: HashMap<String, (WorkerKey, gpui::Task<()>)>,
    worker_watch: Option<(WorkspaceId, WorkerKey, String, gpui::Task<()>)>,
    catalog_errors: HashMap<String, String>,
    catalog_hosts: HashMap<String, WorkerKey>,
    active_catalog_row: Option<(String, String)>,
    #[cfg(test)]
    fixture_view_streams: bool,
    dirty_tabs: HashMap<String, HashSet<String>>,
    pending_migration: HashSet<String>,
    migrated: HashSet<String>,
    projection_retries: HashMap<String, ProjectionRetry>,
    migration_notices: HashMap<String, Vec<String>>,
    pending: HashSet<String>,
    chat_changes: HashMap<String, chats::ChatChanges>,
    visible_chat_workspace: Option<WorkspaceId>,
    workers: HashMap<WorkerKey, WorkerRows>,
    worker_errors: HashSet<WorkerKey>,
    worker_loading: Option<WorkerKey>,
    activating: HashMap<WorkerKey, (u64, Vec<gitterm_core::session::Target>)>,
    revision: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

struct ProjectionRetry {
    delay: Duration,
    task: Option<gpui::Task<()>>,
}

fn mirror_publication_rows<'a>(
    remote: &str,
    rows: impl Iterator<Item = &'a gitterm_core::workspace_config::WorkspaceConfig>,
) -> Result<(Vec<serde_json::Value>, Vec<serde_json::Value>), String> {
    let mut open = Vec::new();
    let mut closed = Vec::new();
    for row in rows.filter(|row| remote_id(row) == Some(remote) && detaches(row)) {
        // The catalog normalizes repo fields. Compare only row identity and the
        // fields the host poll can change, in either the saved or published row.
        let fields = serde_json::to_value((
            &row.name,
            &row.dir,
            &row.location,
            &row.tabs,
            row.active_tab,
            row.extra.get(crate::local_agent::HOST_WORKSPACE_UID),
            row.extra.get(SUPPRESSED),
        ))
        .map_err(|error| error.to_string())?;
        if row.active {
            open.push(fields);
        } else {
            closed.push(fields);
        }
    }
    Ok((open, closed))
}
impl State {
    pub(crate) fn chat_is_working(
        &self,
        remote: &RemoteAgentConfig,
        workspace: &str,
        uid: &str,
    ) -> bool {
        let key = worker_key(remote, workspace);
        if self.worker_errors.contains(&key) {
            return true;
        }
        self.workers.get(&key).is_none_or(|rows| {
            rows.read().values().any(|row| {
                row.parent_session_uid == uid
                    && !matches!(
                        row.delegation_status.as_str(),
                        "completed" | "failed" | "cancelled"
                    )
            })
        })
    }

    fn apply_workers(&mut self, remote: &RemoteAgentConfig, results: WorkerResults) {
        for (name, result) in results {
            let key = worker_key(remote, &name);
            match result {
                Ok(rows) => {
                    self.worker_errors.remove(&key);
                    let rows = WorkerRows::from_rows(rows);
                    if self
                        .workers
                        .get(&key)
                        .is_none_or(|current| *current.read() != *rows.read())
                    {
                        self.workers.insert(key, rows);
                    }
                }
                Err(error) => {
                    if self.worker_errors.insert(key) {
                        eprintln!("List workers for {name}: {error}");
                    }
                }
            }
        }
    }

    fn retain_workers(&mut self, active: &HashSet<WorkerKey>) {
        self.workers.retain(|key, _| active.contains(key));
        self.worker_errors.retain(|key| active.contains(key));
        self.activating.retain(|key, _| active.contains(key));
    }

    pub(crate) fn host_disconnected(&mut self, id: &str) {
        if let Some(changes) = self.chat_changes.get_mut(id) {
            changes.disconnected();
        }
        self.catalog_watches.remove(id);
        self.projection_retries.remove(id);
        if self
            .worker_watch
            .as_ref()
            .is_some_and(|(_, key, _, _)| key.0 == id)
            && let Some((_, key, _, _)) = self.worker_watch.take()
        {
            self.worker_loading = None;
            self.worker_errors.insert(key);
        }
    }

    pub(crate) fn disconnect_all(&mut self) {
        for changes in self.chat_changes.values_mut() {
            changes.disconnected();
        }
        self.catalog_watches.clear();
        self.projection_retries.clear();
        self.worker_loading = None;
        if let Some((_, key, _, _)) = self.worker_watch.take() {
            self.worker_errors.insert(key);
        }
    }

    pub(crate) fn invalidate(&self) {
        self.revision
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}
pub(crate) fn name(workspace: &WorkspaceConfig) -> Option<&str> {
    workspace.extra.get(MIRROR)?.as_str()
}
pub(crate) fn detaches(workspace: &WorkspaceConfig) -> bool {
    name(workspace).is_some() || workspace.extra.get(DETACH).and_then(|v| v.as_bool()) == Some(true)
}
fn remote_id(workspace: &WorkspaceConfig) -> Option<&str> {
    match &workspace.location {
        Some(WorkspaceLocationConfig::RemoteAgent { remote_id, .. }) => Some(remote_id),
        _ => None,
    }
}
struct ChatMove {
    source: gitterm_core::workspace_config::WorkspaceTarget,
    tab: WorkspaceTabConfig,
    target: gitterm_core::session::Target,
}
fn browse_root(workspace: &WorkspaceConfig) -> bool {
    name(workspace).is_none()
        && (matches!(&workspace.location, Some(WorkspaceLocationConfig::RemoteAgent { root, .. }) if root == "/")
            || workspace
                .remote_session
                .as_ref()
                .is_some_and(|r| r.remote_dir == "/"))
}
fn detach_root_chat(
    file: &mut WorkspacesFile,
    moving: &ChatMove,
    remote: &str,
) -> Result<usize, String> {
    let index = moving.source.index(file)?;
    let w = &mut file.workspaces[index];
    if !browse_root(w) || remote_id(w) != Some(remote) {
        return Err("Chat is no longer in the generic remote workspace".into());
    }
    let expected = serde_json::to_value(&moving.tab).map_err(|e| e.to_string())?;
    let at = w
        .tabs
        .iter()
        .position(|tab| serde_json::to_value(tab).ok().as_ref() == Some(&expected))
        .ok_or("The open chat tab changed; try Open Chat again")?;
    w.tabs.remove(at);
    w.active_tab = match w.active_tab {
        _ if w.tabs.is_empty() => None,
        Some(active) if active > at => Some(active - 1),
        Some(active) => Some(active.min(w.tabs.len() - 1)),
        None => None,
    };
    Ok(index)
}
fn host_workspace_key(workspace: &AgentWorkspace) -> &str {
    workspace
        .workspace_uid
        .as_deref()
        .unwrap_or(&workspace.name)
}

fn unique<'a>(catalog: &'a [AgentWorkspace], key: &str) -> Result<&'a AgentWorkspace, String> {
    let mut by_uid = catalog
        .iter()
        .filter(|row| row.workspace_uid.as_deref() == Some(key));
    if let Some(row) = by_uid.next() {
        return if by_uid.next().is_none() {
            Ok(row)
        } else {
            Err(format!("Duplicate host workspace UID: {key}"))
        };
    }
    unique_name(catalog, key)
}

fn unique_name<'a>(catalog: &'a [AgentWorkspace], key: &str) -> Result<&'a AgentWorkspace, String> {
    let mut by_name = catalog.iter().filter(|row| row.name == key);
    let first = by_name
        .next()
        .ok_or_else(|| format!("Host workspace {key} is missing"))?;
    if by_name.next().is_some() {
        return Err(format!("Duplicate host workspace name: {key}"));
    }
    Ok(first)
}

#[cfg(test)]
fn workspace_containing<'a>(
    catalog: &'a [AgentWorkspace],
    cwd: &Path,
    host: &str,
) -> Result<&'a AgentWorkspace, String> {
    let mut best = None;
    let mut ambiguous = false;
    for workspace in catalog {
        let depth = std::iter::once(&workspace.dir)
            .chain(&workspace.repos)
            .map(Path::new)
            .filter(|root| root.is_absolute() && cwd.starts_with(root))
            .map(|root| root.components().count())
            .max();
        let Some(depth) = depth else {
            continue;
        };
        match best {
            Some((_, previous)) if depth < previous => {}
            Some((_, previous)) if depth == previous => ambiguous = true,
            _ => {
                ambiguous = false;
                best = Some((workspace, depth));
            }
        }
    }
    if ambiguous {
        return Err(format!(
            "Multiple workspaces on {host} contain {}",
            cwd.display()
        ));
    }
    best.map(|(workspace, _)| workspace)
        .ok_or_else(|| format!("{} needs a workspace on {host}", cwd.display()))
}

fn host_view_matches(row: &WorkspaceConfig, host: &AgentWorkspace) -> bool {
    if let (Some(saved), Some(uid)) = (
        row.extra
            .get(crate::local_agent::HOST_WORKSPACE_UID)
            .and_then(serde_json::Value::as_str),
        &host.workspace_uid,
    ) {
        return saved == uid;
    }
    match (&row.location, &host.workspace_uid) {
        (Some(WorkspaceLocationConfig::RemoteAgent { workspace_id, .. }), Some(uid))
            if workspace_id == uid =>
        {
            true
        }
        (Some(WorkspaceLocationConfig::RemoteAgent { workspace_id, .. }), Some(_)) => {
            workspace_id == &host.name && name(row) == Some(&host.name)
        }
        (_, None) => name(row) == Some(&host.name),
        _ => false,
    }
}
fn key(chat: &RunningClaudeChat) -> &str {
    if chat.session_uid.is_empty() {
        &chat.chat_id
    } else {
        &chat.session_uid
    }
}
#[cfg(test)]
pub(crate) fn suppress(workspace: &mut WorkspaceConfig, tab: &WorkspaceTabConfig) {
    if !detaches(workspace) || tab.tab_kind.as_deref() != Some("agent") {
        return;
    }
    let id = tab
        .session_uid
        .as_deref()
        .filter(|id| !id.is_empty())
        .or_else(|| {
            tab.extra
                .get(crate::local_agent::CHAT_ID)
                .and_then(|v| v.as_str())
        });
    if let Some(id) = id {
        suppress_uid(workspace, id);
    }
}
pub(crate) fn clear_suppression(workspace: &mut WorkspaceConfig, uid: &str) {
    if let Some(list) = workspace
        .extra
        .get_mut(SUPPRESSED)
        .and_then(|v| v.as_array_mut())
    {
        list.retain(|v| v.as_str() != Some(uid));
    }
}
#[cfg(test)]
pub(crate) fn suppress_uid(workspace: &mut WorkspaceConfig, id: &str) {
    let list = workspace
        .extra
        .entry(SUPPRESSED)
        .or_insert_with(|| serde_json::json!([]));
    if let Some(list) = list.as_array_mut()
        && !list.iter().any(|v| v.as_str() == Some(id))
    {
        list.push(id.into());
    }
}
pub(crate) fn is_suppressed(workspace: &WorkspaceConfig, tab: &WorkspaceTabConfig) -> bool {
    let id = tab.session_uid.as_deref().or_else(|| {
        tab.extra
            .get(crate::local_agent::CHAT_ID)
            .and_then(|v| v.as_str())
    });
    id.is_some_and(|id| {
        workspace
            .extra
            .get(SUPPRESSED)
            .and_then(|v| v.as_array())
            .is_some_and(|list| list.iter().any(|v| v.as_str() == Some(id)))
    })
}
fn suppression_ids(w: &WorkspaceConfig) -> Vec<String> {
    w.extra
        .get(SUPPRESSED)
        .and_then(|v| v.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}
fn tab(chat: &RunningClaudeChat) -> WorkspaceTabConfig {
    let mut tab = crate::chat::resume::tab(
        Path::new(&chat.cwd),
        key(chat).into(),
        (!chat.claude_session_id.is_empty()).then(|| chat.claude_session_id.clone()),
    );
    tab.extra.insert(
        crate::local_agent::CHAT_ID.into(),
        chat.chat_id.clone().into(),
    );
    tab
}
fn reconcile(
    workspace: &mut WorkspaceConfig,
    chats: &[RunningClaudeChat],
    active: &HashSet<String>,
    clearable: &[String],
    reopen: Option<&str>,
) {
    // A successful complete list is authoritative. Failed polls never enter here.
    if let Some(list) = workspace
        .extra
        .get_mut(SUPPRESSED)
        .and_then(|v| v.as_array_mut())
    {
        list.retain(|v| {
            v.as_str().is_some_and(|id| {
                (!clearable.iter().any(|known| known == id) || active.contains(id))
                    && Some(id) != reopen
            })
        });
    }
    for saved in &mut workspace.tabs {
        if saved.extra.contains_key(crate::local_agent::CHAT_ID)
            && saved
                .session_uid
                .as_deref()
                .is_some_and(|uid| !active.contains(uid))
        {
            saved.extra.remove(crate::local_agent::CHAT_ID);
            saved.extra.insert("agent_chat_ended".into(), true.into());
        }
    }
    adopt_live_chats(workspace, chats);
}

fn adopt_live_chats(workspace: &mut WorkspaceConfig, chats: &[RunningClaudeChat]) {
    for chat in chats {
        if workspace
            .extra
            .get(SUPPRESSED)
            .and_then(|v| v.as_array())
            .is_some_and(|list| list.iter().any(|v| v.as_str() == Some(key(chat))))
        {
            continue;
        }
        if let Some(old) = workspace.tabs.iter_mut().find(|t| {
            t.session_uid.as_deref() == Some(key(chat))
                || t.extra
                    .get(crate::local_agent::CHAT_ID)
                    .and_then(|v| v.as_str())
                    == Some(&chat.chat_id)
        }) {
            old.extra.remove("agent_chat_ended");
            old.extra.insert(
                crate::local_agent::CHAT_ID.into(),
                chat.chat_id.clone().into(),
            );
            if !chat.claude_session_id.is_empty() {
                old.chat_session_id = Some(chat.claude_session_id.clone());
            }
        } else {
            workspace.tabs.push(tab(chat));
        }
    }
}
fn remember_host_id(workspace: &mut WorkspaceConfig, host: &AgentWorkspace) {
    if let Some(uid) = &host.workspace_uid {
        workspace.extra.insert(
            crate::local_agent::HOST_WORKSPACE_UID.into(),
            uid.clone().into(),
        );
    }
}

pub(crate) fn open_mirror(
    file: &mut WorkspacesFile,
    remote: &RemoteAgentConfig,
    host: &AgentWorkspace,
) -> Result<usize, String> {
    if !Path::new(&host.dir).is_absolute() || host.name.trim().is_empty() {
        return Err("Host workspace has invalid name or directory".into());
    }
    let matches: Vec<_> = file
        .workspaces
        .iter()
        .enumerate()
        .filter(|(_, w)| remote_id(w) == Some(&remote.id) && host_view_matches(w, host))
        .map(|(i, _)| i)
        .collect();
    if matches.len() > 1 {
        return Err(format!("Duplicate mirrored workspace name: {}", host.name));
    }
    let index = if let Some(&index) = matches.first() {
        index
    } else {
        let value = serde_json::json!({"name":format!("{} · {}", host.name, remote.name), "abbrev": host.name.chars().take(2).collect::<String>(), "dir":host.dir, "color":host.color.to_lowercase(), "tabs":[], "repos":host.repos});
        let workspace: WorkspaceConfig = serde_json::from_value(value)
            .map_err(|e| format!("Host workspace {}: {e}", host.name))?;
        file.workspaces.push(workspace);
        file.workspaces.len() - 1
    };
    let w = &mut file.workspaces[index];
    w.extra.insert(MIRROR.into(), host.name.clone().into());
    remember_host_id(w, host);
    w.location = Some(WorkspaceLocationConfig::RemoteAgent {
        remote_id: remote.id.clone(),
        workspace_id: host_workspace_key(host).into(),
        root: host.dir.clone(),
    });
    w.dir = host.dir.clone();
    w.repos = host.repos.clone();
    w.home = Some(host.dir.clone());
    w.active = true;
    w.parked = None;
    w.done_at = None;
    Ok(index)
}

pub(crate) fn open_host_folder(
    file: &mut WorkspacesFile,
    remote: &RemoteAgentConfig,
    host: &AgentWorkspace,
    dir: &str,
    owning_tabs: gitterm_core::remote::catalog::DesktopTabs,
) -> Result<usize, String> {
    let index = open_mirror(file, remote, host)?;
    let workspace = &mut file.workspaces[index];
    hydrate_host_tabs(workspace, owning_tabs);
    let caller = uuid::Uuid::new_v4().to_string();
    workspace.tabs.push(WorkspaceTabConfig {
        extra: Default::default(),
        dir: dir.into(),
        repo_dir: Some(host.dir.clone()),
        startup_command: None,
        tab_kind: None,
        agent_config: None,
        chat_session_id: None,
        task_id: None,
        task_session_id: None,
        worker_shutdown_refused: false,
        session_uid: Some(caller),
    });
    workspace.active_tab = Some(workspace.tabs.len() - 1);
    file.active_workspace = file.workspaces[..index]
        .iter()
        .filter(|row| row.active)
        .count();
    Ok(index)
}

#[derive(serde::Deserialize)]
struct LegacyHostView {
    remote_id: String,
    workspace_id: String,
    root: String,
    name: String,
    open: bool,
    selected: bool,
}

type LegacyViewResolution = (Vec<(AgentWorkspace, LegacyHostView)>, Vec<String>);

fn resolve_legacy_views(
    file: &WorkspacesFile,
    client: &dyn RemoteClient,
    remote: &RemoteAgentConfig,
    catalog: &[AgentWorkspace],
) -> Result<LegacyViewResolution, String> {
    let Some(legacy) = file
        .extra
        .get("legacy_host_views")
        .and_then(|value| value.as_array())
    else {
        return Ok((Vec::new(), Vec::new()));
    };
    let mut resolved = Vec::new();
    let mut missing = Vec::new();
    static LOGGED_INVALID_ENTRIES: Mutex<BTreeSet<usize>> = Mutex::new(BTreeSet::new());
    for (index, view) in legacy.iter().enumerate() {
        // The error quotes saved text, so the log names only the position.
        let Ok(view) = <LegacyHostView as serde::Deserialize>::deserialize(view) else {
            let position = index + 1;
            if LOGGED_INVALID_ENTRIES.lock().unwrap().insert(position) {
                eprintln!("Could not read saved host workspace entry {position}");
            }
            continue;
        };
        if view.remote_id != remote.id || view.root == "/" {
            continue;
        }
        let target = if Path::new(&view.workspace_id).is_absolute() {
            match client.resolve_workspace_checkout(remote, Path::new(&view.root)) {
                Ok(uid) => unique(catalog, &uid),
                Err(error) if error.is_transport_unavailable() || error.is_timed_out() => {
                    return Err(error.to_string());
                }
                Err(error) => Err(error.to_string()),
            }
        } else {
            unique_name(catalog, &view.workspace_id)
        };
        match target {
            Ok(host) if host.workspace_uid.is_some() => {
                if !file
                    .workspaces
                    .iter()
                    .any(|row| remote_id(row) == Some(&remote.id) && host_view_matches(row, host))
                {
                    resolved.push((host.clone(), view));
                }
            }
            _ if view.open => missing.push(format!(
                "{} needs a workspace on {}",
                view.name, remote.name
            )),
            _ => {}
        }
    }
    Ok((resolved, missing))
}

fn hydrate_host_view(row: &mut WorkspaceConfig, remote: &RemoteAgentConfig, host: &AgentWorkspace) {
    let prior = name(row).unwrap_or(&host.name);
    if row.dir.is_empty() || row.name == format!("{prior} · {}", remote.name) {
        row.name = format!("{} · {}", host.name, remote.name);
    }
    row.extra.insert(MIRROR.into(), host.name.clone().into());
    remember_host_id(row, host);
    row.location = Some(WorkspaceLocationConfig::RemoteAgent {
        remote_id: remote.id.clone(),
        workspace_id: host_workspace_key(host).into(),
        root: host.dir.clone(),
    });
    row.dir.clone_from(&host.dir);
    row.repos.clone_from(&host.repos);
    row.home = Some(host.dir.clone());
}

pub(crate) fn hydrate_host_tabs(
    row: &mut WorkspaceConfig,
    tabs: gitterm_core::remote::catalog::DesktopTabs,
) {
    use gitterm_core::remote::catalog::CATALOG_TAB_ID;

    let mut visible = Vec::with_capacity(tabs.tabs.len());
    for entry in tabs.tabs {
        let mut tab = entry.into_saved();
        if let Some(previous) = row.tabs.iter().find(|old| {
            old.extra.get(CATALOG_TAB_ID) == tab.extra.get(CATALOG_TAB_ID)
                || old.session_uid.is_some() && old.session_uid == tab.session_uid
        }) {
            for key in [crate::local_agent::CHAT_ID, "agent_chat_ended"] {
                if let Some(value) = previous.extra.get(key) {
                    tab.extra.insert(key.into(), value.clone());
                }
            }
        }
        visible.push(tab);
    }
    // Live discovery can run before the host's saved tab commit.
    let saved_uids: HashSet<_> = visible
        .iter()
        .filter_map(|tab| tab.session_uid.clone())
        .collect();
    visible.extend(
        row.tabs
            .iter()
            .filter(|tab| {
                tab.tab_kind.as_deref() == Some("agent")
                    && !tab.extra.contains_key(CATALOG_TAB_ID)
                    && tab
                        .session_uid
                        .as_ref()
                        .is_some_and(|uid| !saved_uids.contains(uid))
            })
            .cloned(),
    );
    let selected = row
        .active_tab
        .and_then(|index| row.tabs.get(index))
        .and_then(|tab| tab.extra.get(CATALOG_TAB_ID));
    row.active_tab = selected
        .and_then(|selected| {
            visible
                .iter()
                .position(|tab| tab.extra.get(CATALOG_TAB_ID) == Some(selected))
        })
        .or(tabs.active_tab);
    row.tabs = visible;
    row.bottom_terminals = tabs
        .bottom_terminals
        .into_iter()
        .map(|entry| {
            let item = entry.into_saved();
            gitterm_core::workspace_config::BottomTerminalConfig {
                extra: item.extra,
                dir: item.dir,
            }
        })
        .collect();
}

fn update_local_workspace_agent() -> String {
    format!(
        "{} to open its workspaces",
        crate::remote_shell::UPDATE_LOCAL_AGENT
    )
}

impl Shell {
    pub(crate) fn refresh_sheet_remote_groups(&self, cx: &mut Context<Self>) {
        use crate::remote_shell::Connection;
        use crate::workspace_sheet::{RemoteGroup, RemoteRow, RemoteRowAction};
        use gitterm_core::work::catalog::{ExistingWorkStatus, existing_work_matches};
        let Some(sheet) = &self.new_work_sheet else {
            return;
        };
        let existing = sheet.read(cx).existing();
        let catalog = self.owner.read(cx).iced_catalog();
        let capability = if cx
            .try_global::<LiveWorkspaces>()
            .is_some_and(|live| live.0.uses_agent_catalog())
        {
            gitterm_core::remote::catalog::CAPABILITY
        } else {
            "workspaces"
        };
        let groups = self
            .remote
            .remotes
            .iter()
            .filter_map(|remote| {
                let machine = format!("agent:{}", remote.id);
                let here = existing_work_matches(existing, "")
                    .into_iter()
                    .filter(|w| w.machine == machine && w.status != ExistingWorkStatus::Done)
                    .collect::<Vec<_>>();
                let connection = self.remote.connections.get(&remote.id);
                let connected = matches!(connection, Some(Connection::Connected { capabilities })
                if capabilities.iter().any(|c| c == capability));
                if matches!(connection, Some(Connection::Connected { .. }))
                    && !connected
                    && here.is_empty()
                    && capability == "workspaces"
                {
                    return None;
                }
                let hosts = self.remote.mirrors.catalogs.get(&remote.id);
                let status = match connection {
                    Some(Connection::Connected { .. })
                        if connected
                            && self.remote.mirrors.catalog_errors.contains_key(&remote.id) =>
                    {
                        "workspaces unavailable"
                    }
                    Some(Connection::Connected { .. }) if connected => match hosts {
                        Some(Err(_)) => "unreachable",
                        _ => "connected",
                    },
                    Some(Connection::Connected { .. }) => "Update agent",
                    Some(Connection::Connecting) => "connecting",
                    Some(Connection::Unreachable) => "unreachable",
                    Some(Connection::UpdateAgent) => crate::remote_shell::UPDATE_LOCAL_AGENT,
                    None => "offline",
                };
                let mut rows = here
                    .iter()
                    .filter_map(|w| {
                        Some(RemoteRow {
                            name: w.name.clone(),
                            status: w.status.label().into(),
                            action: RemoteRowAction::Existing(w.action.clone()?),
                        })
                    })
                    .collect::<Vec<_>>();
                if let Some(Ok(hosts)) = hosts {
                    for host in hosts.iter() {
                        let already_here = catalog.is_some_and(|catalog| {
                            catalog
                                .workspaces()
                                .iter()
                                .chain(catalog.closed())
                                .any(|saved| {
                                    remote_id(saved) == Some(&remote.id)
                                        && host_view_matches(saved, host)
                                        && here.iter().any(|row| row.name == saved.name)
                                })
                        });
                        if !already_here {
                            rows.push(RemoteRow {
                                name: host.name.clone(),
                                status: if connected && status == "connected" {
                                    format!("on {}", remote.name)
                                } else {
                                    "stale".into()
                                },
                                action: RemoteRowAction::OpenHost(host_workspace_key(host).into()),
                            });
                        }
                    }
                }
                Some(RemoteGroup {
                    id: remote.id.clone(),
                    name: remote.name.clone(),
                    status: status.into(),
                    rows,
                    browse: connected && status == "connected",
                })
            })
            .collect();
        sheet.update(cx, |s, cx| s.set_remote_groups(groups, cx));
    }
    pub(crate) fn sync_remote_view_streams(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let workspace_shown = !(self.plans_open
            || self.new_work_sheet.is_some()
            || self.folder_picker().is_some()
            || self.settings_sheet.is_some());
        let active = workspace_shown.then(|| self.active_workspace(cx)).flatten();
        self.mirror_chat_visible(active, window, cx);
        #[cfg(test)]
        if !self.has_fixture_host_health() && !self.remote.mirrors.fixture_view_streams {
            return;
        }
        use crate::remote_catalog::{Event, Position};
        let sheet_shown = self.new_work_sheet.is_some() && self.folder_picker().is_none();
        let row = active.and_then(|id| self.owner.read(cx).iced_workspace(id));
        let catalog_row = row.and_then(|row| {
            let id = remote_id(row)?;
            let uid = row
                .extra
                .get(crate::local_agent::HOST_WORKSPACE_UID)
                .and_then(serde_json::Value::as_str)?;
            Some((id, uid))
        });
        let mirrors = &mut self.remote.mirrors;
        if mirrors
            .active_catalog_row
            .as_ref()
            .map(|(id, uid)| (id.as_str(), uid.as_str()))
            != catalog_row
        {
            mirrors.active_catalog_row =
                catalog_row.map(|(id, uid)| (id.to_owned(), uid.to_owned()));
            if let Some((id, uid)) = catalog_row
                && mirrors.catalogs.get(id).is_some_and(Result::is_ok)
            {
                mirrors
                    .dirty_tabs
                    .entry(id.to_owned())
                    .or_default()
                    .insert(uid.to_owned());
            }
        }
        let host = row.and_then(remote_id);
        let live = self.live_chat_enabled(cx) && !crate::safe_mode::active(cx);
        let eligible = |id: &str| {
            live && (sheet_shown || host == Some(id))
                && matches!(
                    self.remote.connections.get(id),
                    Some(crate::remote_shell::Connection::Connected { .. })
                )
        };
        let owner = self.owner.read(cx);
        self.remote.mirrors.catalog_watches.retain(|id, (key, _)| {
            let keep = eligible(id)
                && self
                    .remote
                    .remotes
                    .iter()
                    .any(|remote| matches_worker_key(key, remote, ""));
            if !keep && let Some(content) = owner.remote_content.get(id) {
                content.catalog_changed(false);
            }
            keep
        });
        self.remote
            .mirrors
            .projection_retries
            .retain(|id, _| self.remote.mirrors.catalog_watches.contains_key(id));
        let new: Vec<_> = self
            .remote
            .remotes
            .iter()
            .filter(|remote| {
                eligible(&remote.id)
                    && !self.remote.mirrors.catalog_watches.contains_key(&remote.id)
            })
            .cloned()
            .collect();
        self.sync_visible_worker_watch(active, window, cx);
        let ready = self
            .remote
            .mirrors
            .catalog_watches
            .keys()
            .filter(|id| {
                !self.remote.mirrors.catalog_errors.contains_key(*id)
                    && !self
                        .remote
                        .mirrors
                        .projection_retries
                        .get(*id)
                        .is_some_and(|retry| retry.task.is_some())
                    && (self.remote.mirrors.pending_migration.contains(*id)
                        || self
                            .remote
                            .mirrors
                            .dirty_tabs
                            .get(*id)
                            .is_some_and(|uids| !uids.is_empty()))
            })
            .cloned()
            .collect::<Vec<_>>();
        for id in ready {
            self.project_mirrors(&id, window, cx);
        }
        let Some(runtime) = self.owner.read(cx).repo_executor() else {
            return;
        };
        for remote in new {
            let id = remote.id.clone();
            let watch_id = id.clone();
            let key = worker_key(&remote, "");
            let current_key = key.clone();
            if self
                .remote
                .mirrors
                .catalog_hosts
                .insert(id.clone(), key.clone())
                .is_some_and(|old| old != key)
            {
                self.remote.mirrors.catalogs.remove(&id);
                self.remote.mirrors.migrated.remove(&id);
                self.remote.mirrors.pending_migration.remove(&id);
                self.remote.mirrors.migration_notices.remove(&id);
                self.remote.mirrors.dirty_tabs.remove(&id);
            }
            self.remote
                .mirrors
                .catalog_errors
                .insert(id.clone(), "Connecting to host workspaces…".into());
            let (send, mut events) = tokio::sync::mpsc::channel(8);
            let (restart, rejected) = tokio::sync::mpsc::unbounded_channel();
            let client = self.remote.client.clone();
            runtime.spawn(crate::remote_catalog::subscribe(
                move || client.backend(&remote),
                send,
                rejected,
            ));
            let watch = cx.spawn_in(window, async move |shell, cx| {
                let mut position = Position::default();
                let mut rejected = None;
                loop {
                    let (event, receiver) = cx
                        .background_spawn(async move { (events.recv().await, events) })
                        .await;
                    events = receiver;
                    let Some((generation, event)) = event else {
                        break;
                    };
                    if rejected == Some(generation) {
                        continue;
                    }
                    let result = shell.update_in(cx, |s, window, cx| {
                        let valid = s
                            .remote
                            .mirrors
                            .catalog_watches
                            .get(&id)
                            .is_some_and(|(key, _)| *key == current_key);
                        if !valid {
                            return false;
                        }
                        match event {
                            Event::Unavailable(error) => {
                                if let Some(content) = s.owner.read(cx).remote_content.get(&id) {
                                    content.catalog_changed(false);
                                }
                                s.host_catalog_notice(&id, error, cx);
                            }
                            event => {
                                let changed_tab_uids: Vec<_> = match &event {
                                    Event::Snapshot { workspaces, .. } => workspaces,
                                    Event::Delta { rows, .. } => rows,
                                    Event::Unavailable(_) => unreachable!(),
                                }
                                .iter()
                                .filter_map(|row| row.workspace_uid.clone())
                                .collect();
                                let snapshot = matches!(event, Event::Snapshot { .. });
                                let rows = s
                                    .remote
                                    .mirrors
                                    .catalogs
                                    .entry(id.clone())
                                    .or_insert_with(|| Ok(Arc::default()));
                                if rows.is_err() {
                                    *rows = Ok(Arc::default());
                                }
                                match position.apply(
                                    event,
                                    Arc::make_mut(rows.as_mut().expect("workspace projection")),
                                ) {
                                    Ok(changed) => {
                                        if (snapshot || changed)
                                            && let Some(content) =
                                                s.owner.read(cx).remote_content.get(&id)
                                        {
                                            content.catalog_changed(true);
                                        }
                                        let active_tabs_changed = s
                                            .remote
                                            .mirrors
                                            .active_catalog_row
                                            .as_ref()
                                            .is_some_and(|(host, uid)| {
                                                host == &id && changed_tab_uids.contains(uid)
                                            });
                                        if !changed_tab_uids.is_empty()
                                            && (changed || active_tabs_changed)
                                        {
                                            s.remote
                                                .mirrors
                                                .dirty_tabs
                                                .entry(id.clone())
                                                .or_default()
                                                .extend(changed_tab_uids);
                                        }
                                        let recovered =
                                            s.remote.mirrors.catalog_errors.remove(&id).is_some();
                                        if changed || recovered {
                                            s.owner
                                                .read(cx)
                                                .notification_catalog_changed(Some(id.clone()));
                                            s.notify_host_catalog(&id, cx);
                                            s.mirror_chat_scope_changed(&id, window, cx);
                                            let active = s
                                                .remote
                                                .mirrors
                                                .worker_watch
                                                .as_ref()
                                                .filter(|(_, key, _, _)| key.0 == id)
                                                .map(|(workspace, _, _, _)| *workspace);
                                            if active.is_some() {
                                                s.sync_visible_worker_watch(active, window, cx);
                                            }
                                        }
                                        if snapshot && !s.remote.mirrors.migrated.contains(&id) {
                                            s.remote.mirrors.pending_migration.insert(id.clone());
                                        }
                                        s.project_mirrors(&id, window, cx);
                                    }
                                    Err(error) => {
                                        if let Some(content) =
                                            s.owner.read(cx).remote_content.get(&id)
                                        {
                                            content.catalog_changed(false);
                                        }
                                        s.host_catalog_notice(&id, error.clone(), cx);
                                        rejected = Some(generation);
                                        return restart.send((generation, error)).is_ok();
                                    }
                                }
                            }
                        }
                        true
                    });
                    if !matches!(result, Ok(true)) {
                        break;
                    }
                }
            });
            self.remote
                .mirrors
                .catalog_watches
                .insert(watch_id, (key, watch));
        }
    }

    fn sync_visible_worker_watch(
        &mut self,
        active: Option<WorkspaceId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let scope = active.and_then(|id| {
            if !self.live_chat_enabled(cx) || crate::safe_mode::active(cx) {
                return None;
            }
            let workspace = self.owner.read(cx).iced_workspace(id)?;
            let host = remote_id(workspace)?;
            let name = name(workspace)?;
            let Some(crate::remote_shell::Connection::Connected { capabilities }) =
                self.remote.connections.get(host)
            else {
                return None;
            };
            let remote = self
                .remote
                .remotes
                .iter()
                .find(|remote| remote.id == host)?;
            let uid = workspace
                .extra
                .get(crate::local_agent::HOST_WORKSPACE_UID)
                .and_then(serde_json::Value::as_str)
                .or_else(|| {
                    let rows = self.remote.mirrors.catalogs.get(host)?.as_ref().ok()?;
                    unique(rows, name).ok()?.workspace_uid.as_deref()
                })
                .or_else(|| match &workspace.location {
                    Some(WorkspaceLocationConfig::RemoteAgent { workspace_id, .. })
                        if capabilities
                            .iter()
                            .any(|cap| cap == gitterm_core::remote::catalog::CAPABILITY) =>
                    {
                        Some(workspace_id.as_str())
                    }
                    _ => None,
                });
            (!self
                .remote
                .mirrors
                .activating
                .keys()
                .any(|key| matches_worker_key(key, remote, name)))
            .then_some((id, remote, name, uid))
        });
        if let (Some((id, remote, name, uid)), Some((old_id, key, old_uid, _))) =
            (&scope, &self.remote.mirrors.worker_watch)
            && id == old_id
            && matches_worker_key(key, remote, name)
            && uid.map_or_else(
                || old_uid.strip_prefix("legacy:") == Some(*name),
                |uid| uid == old_uid,
            )
        {
            return;
        }
        let scope = scope.map(|(id, remote, name, uid)| {
            (
                id,
                worker_key(remote, name),
                uid.map(str::to_owned)
                    .unwrap_or_else(|| format!("legacy:{name}")),
                remote.clone(),
            )
        });
        self.remote.mirrors.worker_watch = None;
        self.remote.mirrors.worker_loading = None;
        let Some((id, key, uid, remote)) = scope else {
            return;
        };
        let Some(runtime) = self.owner.read(cx).repo_executor() else {
            return;
        };
        let client = self.remote.client.clone();
        let (send, mut events) = tokio::sync::mpsc::channel(8);
        runtime.spawn(watch_workers(
            move || client.backend(&remote),
            uid.clone(),
            send,
        ));
        let watch_key = key.clone();
        self.remote.mirrors.worker_errors.remove(&key);
        self.remote.mirrors.worker_loading = Some(key.clone());
        self.sync_mirror_worker(id, false, cx);
        let watch = cx.spawn_in(window, async move |shell, cx| {
            loop {
                let (event, receiver) = cx
                    .background_spawn(async move { (events.recv().await, events) })
                    .await;
                events = receiver;
                let Some(event) = event else { break };
                let result = shell.update_in(cx, |shell, _, cx| {
                    shell.apply_worker_update(id, &watch_key, event, cx);
                });
                if result.is_err() {
                    break;
                }
            }
        });
        self.remote.mirrors.worker_watch = Some((id, key, uid, watch));
    }

    fn apply_worker_update(
        &mut self,
        id: WorkspaceId,
        watch_key: &WorkerKey,
        event: Result<WorkerEvent, String>,
        cx: &mut Context<Self>,
    ) {
        let mirrors = &mut self.remote.mirrors;
        if mirrors.worker_loading.as_ref() == Some(watch_key) {
            mirrors.worker_loading = None;
        }
        let (state_changed, rows_changed) = match event {
            Ok(event) => {
                let recovered = mirrors.worker_errors.remove(watch_key);
                let rows = mirrors.workers.entry(watch_key.clone()).or_default();
                let changed = apply_worker_event(&mut rows.0.borrow_mut(), event);
                (recovered, changed)
            }
            Err(error) => {
                eprintln!("Host worker stream for {}: {error}", watch_key.1);
                (mirrors.worker_errors.insert(watch_key.clone()), false)
            }
        };
        if state_changed || rows_changed {
            self.sync_mirror_worker(id, rows_changed, cx);
        }
    }

    #[cfg(test)]
    pub(crate) fn apply_fixture_worker_update(
        &mut self,
        id: WorkspaceId,
        remote: &RemoteAgentConfig,
        event: WorkerEvent,
        cx: &mut Context<Self>,
    ) {
        let workspace = self
            .owner
            .read(cx)
            .iced_workspace(id)
            .and_then(name)
            .unwrap();
        let key = worker_key(remote, workspace);
        self.apply_worker_update(id, &key, Ok(event), cx);
    }

    fn notify_host_catalog(&self, id: &str, cx: &mut Context<Self>) {
        if self.new_work_sheet.is_some() && self.folder_picker().is_none() {
            self.refresh_sheet_remote_groups(cx);
        }
        if self
            .active_workspace(cx)
            .and_then(|workspace| self.owner.read(cx).iced_workspace(workspace))
            .is_some_and(|row| remote_id(row) == Some(id) && browse_root(row))
        {
            cx.notify();
        }
    }

    fn host_catalog_notice(&mut self, id: &str, error: String, cx: &mut Context<Self>) {
        if self.remote.mirrors.catalog_errors.get(id) != Some(&error) {
            self.remote.mirrors.catalog_errors.insert(id.into(), error);
            self.notify_host_catalog(id, cx);
        }
    }

    fn retry_mirror_projection(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        if !self.remote.mirrors.catalog_watches.contains_key(&id) {
            return;
        }
        let retry = self
            .remote
            .mirrors
            .projection_retries
            .entry(id.clone())
            .or_insert(ProjectionRetry {
                delay: Duration::from_secs(1),
                task: None,
            });
        let timer = cx.background_executor().timer(next_retry(&mut retry.delay));
        retry.task = Some(cx.spawn_in(window, async move |shell, cx| {
            timer.await;
            let _ = shell.update_in(cx, |shell, window, cx| {
                if let Some(retry) = shell.remote.mirrors.projection_retries.get_mut(&id) {
                    retry.task = None;
                    shell.project_mirrors(&id, window, cx);
                }
            });
        }));
    }

    fn project_mirrors(&mut self, host: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.live_chat_enabled(cx)
            || crate::safe_mode::active(cx)
            || self.owner.read(cx).workspace_save_pending
        {
            return;
        }
        let remotes = &self.remote.remotes;
        self.owner.update(cx, |owner, cx| {
            if owner.retain_host_notices(|id| remotes.iter().any(|remote| remote.id == id)) {
                cx.notify();
            }
        });
        for remote in self
            .remote
            .remotes
            .iter()
            .filter(|remote| remote.id == host)
            .cloned()
        {
            let Some(crate::remote_shell::Connection::Connected { capabilities }) =
                self.remote.connections.get(&remote.id)
            else {
                continue;
            };
            let catalog_capable = capabilities
                .iter()
                .any(|capability| capability == gitterm_core::remote::catalog::CAPABILITY);
            let catalog_pending = self.remote.mirrors.pending_migration.contains(&remote.id)
                || self.remote.mirrors.dirty_tabs.contains_key(&remote.id);
            if !catalog_capable
                || !catalog_pending
                || !self.remote.mirrors.catalog_watches.contains_key(&remote.id)
                || self.remote.mirrors.catalog_errors.contains_key(&remote.id)
                || self
                    .remote
                    .mirrors
                    .projection_retries
                    .get(&remote.id)
                    .is_some_and(|retry| retry.task.is_some())
                || !self.remote.mirrors.pending.insert(remote.id.clone())
            {
                continue;
            }
            let catalog = self
                .remote
                .mirrors
                .catalogs
                .get(&remote.id)
                .and_then(|catalog| catalog.as_ref().ok())
                .cloned();
            let client = self.remote.client.clone();
            let store = cx.try_global::<LiveWorkspaces>().map(|s| s.0.clone());
            let agent_catalog = store
                .as_ref()
                .is_some_and(|store| store.uses_agent_catalog());
            let dirty_tabs = self
                .remote
                .mirrors
                .dirty_tabs
                .remove(&remote.id)
                .unwrap_or_default();
            let migrate = self.remote.mirrors.pending_migration.remove(&remote.id);
            let (open, closed_rows) = self
                .owner
                .read(cx)
                .iced_catalog()
                .map(|catalog| (catalog.shared_open(), catalog.shared_closed()))
                .unwrap_or_default();
            let active_tab_uid = self
                .remote
                .mirrors
                .active_catalog_row
                .as_ref()
                .filter(|(id, _)| *id == remote.id)
                .map(|(_, uid)| uid.clone());
            let request = remote.clone();
            let revision = self.remote.mirrors.revision.clone();
            let generation = revision.load(std::sync::atomic::Ordering::SeqCst);
            let retry_tabs = dirty_tabs.clone();
            let job = cx.background_executor().spawn(async move {
                let known = match &store {
                    Some(store) if agent_catalog => Some(store.latest_catalog()?),
                    Some(store) => match store.snapshot().wait()?.workspaces.loaded {
                        gitterm_core::desktop_store::LoadState::Valid(file) => {
                            Some(std::sync::Arc::new(file))
                        }
                        _ => None,
                    },
                    None => None,
                };
                let catalog = catalog.unwrap_or_default();
                let (legacy, migration_notices) = match &known {
                    Some(file) if agent_catalog && migrate => {
                        let (views, errors) =
                            resolve_legacy_views(file, client.as_ref(), &request, &catalog)?;
                        (views, Some(errors))
                    }
                    _ => (Vec::new(), None),
                };
                let mut host_tabs = HashMap::new();
                if agent_catalog {
                    let mut opened = HashSet::new();
                    for (host, view) in &legacy {
                        if view.open
                            && let Some(uid) = &host.workspace_uid
                        {
                            opened.insert(uid.clone());
                        }
                    }
                    if let Some(file) = &known {
                        for host in catalog.iter() {
                            if let Some(uid) = &host.workspace_uid
                                && active_tab_uid.as_ref() == Some(uid)
                                && dirty_tabs.contains(uid)
                                && file.workspaces.iter().any(|row| {
                                    row.active
                                        && remote_id(row) == Some(&request.id)
                                        && host_view_matches(row, host)
                                })
                            {
                                opened.insert(uid.clone());
                            }
                        }
                    }
                    for batch in opened.into_iter().collect::<Vec<_>>().chunks(128) {
                        for tabs in client.workspace_tabs(&request, batch.to_vec())? {
                            host_tabs.insert(tabs.workspace_uid.clone(), tabs);
                        }
                    }
                }
                let id = request.id.clone();
                let view_host = request.clone();
                let update = if let Some(store) = store {
                    let root = store.root().to_path_buf();
                    let previous =
                        mirror_publication_rows(&id, open.iter().chain(closed_rows.iter()))?;
                    let (order, document) = store
                        .project_device_views_with(
                            move |file| {
                                if revision.load(std::sync::atomic::Ordering::SeqCst) != generation
                                {
                                    return Ok(false);
                                }
                                for (host, view) in legacy {
                                    if file.workspaces.iter().any(|row| {
                                        remote_id(row) == Some(&id) && host_view_matches(row, &host)
                                    }) {
                                        continue;
                                    }
                                    let index = open_mirror(file, &view_host, &host)?;
                                    file.workspaces[index].active = view.open;
                                    if view.open && view.selected {
                                        file.active_workspace = file.workspaces[..index]
                                            .iter()
                                            .filter(|row| row.active)
                                            .count();
                                    }
                                }
                                for w in &mut file.workspaces {
                                    if (migrate || !dirty_tabs.is_empty())
                                        && agent_catalog
                                        && remote_id(w) == Some(&id)
                                        && let Some(host) =
                                            catalog.iter().find(|host| host_view_matches(w, host))
                                    {
                                        hydrate_host_view(w, &view_host, host);
                                        if let Some(tabs) = host
                                            .workspace_uid
                                            .as_deref()
                                            .and_then(|uid| host_tabs.remove(uid))
                                        {
                                            hydrate_host_tabs(w, tabs);
                                        }
                                    }
                                }
                                let current = mirror_publication_rows(&id, file.workspaces.iter())?;
                                Ok(current != previous)
                            },
                            |file, changed| changed.then(|| file.clone()),
                        )
                        .wait_ordered()?;
                    document.map(|document| (root, (order, document)))
                } else {
                    None
                };
                Ok::<_, String>((update, migration_notices))
            });
            cx.spawn_in(window, async move |shell, cx| {
                let result = job.await;
                _ = shell.update_in(cx, |s, window, cx| {
                    s.remote.mirrors.pending.remove(&remote.id);
                    if s.remote
                        .mirrors
                        .revision
                        .load(std::sync::atomic::Ordering::SeqCst)
                        != generation
                    {
                        if !retry_tabs.is_empty() {
                            s.remote
                                .mirrors
                                .dirty_tabs
                                .entry(remote.id.clone())
                                .or_default()
                                .extend(retry_tabs);
                        }
                        if migrate {
                            s.remote.mirrors.pending_migration.insert(remote.id.clone());
                        }
                        return;
                    }
                    if !s.remote.remotes.contains(&remote) {
                        return;
                    }
                    let error_prefix = format!("Host workspaces {}: ", remote.name);
                    let mut changed = false;
                    let mut mirror_changed = false;
                    let succeeded = result.is_ok();
                    match result {
                        Ok((update, migration_notices)) => {
                            s.remote.mirrors.projection_retries.remove(&remote.id);
                            if let Some(notices) = migration_notices {
                                if notices.is_empty() {
                                    s.remote.mirrors.migrated.insert(remote.id.clone());
                                    s.remote.mirrors.pending_migration.remove(&remote.id);
                                }
                                s.remote
                                    .mirrors
                                    .migration_notices
                                    .insert(remote.id.clone(), notices);
                            }
                            let notice = s
                                .remote
                                .mirrors
                                .migration_notices
                                .get(&remote.id)
                                .filter(|notices| !notices.is_empty())
                                .map(|notices| format!("{error_prefix}{}", notices.join(". ")));
                            if !s.remote.mirrors.projection_retries.contains_key(&remote.id) {
                                changed |= s
                                    .owner
                                    .update(cx, |o, _| o.set_host_notice(&remote.id, notice));
                            }
                            if s.owner.read(cx).workspace_save_pending {
                                return;
                            }
                            if let Some((root, document)) = update {
                                mirror_changed = s.owner.update(cx, |owner, cx| {
                                    owner.apply_desktop_ack(&root, document, cx)
                                });
                                changed |= mirror_changed;
                            }
                            let mirrors: Vec<_> = s
                                .owner
                                .read(cx)
                                .iced_catalog()
                                .into_iter()
                                .flat_map(|catalog| {
                                    catalog.open().filter(|(id, _)| !catalog.is_ambiguous(*id))
                                })
                                .filter(|(_, row)| {
                                    remote_id(row) == Some(&remote.id) && detaches(row)
                                })
                                .map(|(id, _)| id)
                                .collect();
                            if mirror_changed || !agent_catalog {
                                for id in mirrors {
                                    s.mount_saved_mirror_tabs(id, window, cx);
                                }
                            }
                        }
                        Err(error) => {
                            if !retry_tabs.is_empty() {
                                s.remote
                                    .mirrors
                                    .dirty_tabs
                                    .entry(remote.id.clone())
                                    .or_default()
                                    .extend(retry_tabs);
                            }
                            if migrate {
                                s.remote.mirrors.pending_migration.insert(remote.id.clone());
                            }
                            let message = format!("{error_prefix}{error}");
                            s.owner.update(cx, |o, cx| {
                                if o.set_host_notice(&remote.id, Some(message)) {
                                    cx.notify();
                                }
                            });
                            s.retry_mirror_projection(remote.id.clone(), window, cx);
                        }
                    }
                    if changed {
                        s.refresh_find(window, cx);
                        cx.notify();
                    }
                    if succeeded
                        && (s.remote.mirrors.pending_migration.contains(&remote.id)
                            || s.remote
                                .mirrors
                                .dirty_tabs
                                .get(&remote.id)
                                .is_some_and(|uids| !uids.is_empty()))
                    {
                        s.project_mirrors(&remote.id, window, cx);
                    }
                });
            })
            .detach();
        }
    }
    pub(crate) fn load_activating_mirror_workers(
        &mut self,
        workspace: &WorkspaceConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(name) = name(workspace).filter(|_| workspace.active) else {
            return;
        };
        let Some(remote) = self
            .remote
            .remotes
            .iter()
            .find(|r| Some(r.id.as_str()) == remote_id(workspace))
            .cloned()
        else {
            return;
        };
        if !self.live_chat_enabled(cx)
            || crate::safe_mode::active(cx)
            || self.owner.read(cx).iced_catalog().is_some_and(|catalog| {
                catalog
                    .open()
                    .any(|(_, w)| self::name(w) == Some(name) && remote_id(w) == Some(&remote.id))
            })
        {
            return;
        }
        let Some(crate::remote_shell::Connection::Connected { capabilities }) =
            self.remote.connections.get(&remote.id)
        else {
            return;
        };
        if !capabilities.iter().any(|c| c == "workspaces") {
            return;
        }
        let supported = capabilities.iter().any(|capability| {
            matches!(
                capability.as_str(),
                "worker_summaries" | "worker_summaries_batch" | "worker_summaries_watch_v1"
            )
        });
        let uid = workspace
            .extra
            .get(crate::local_agent::HOST_WORKSPACE_UID)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("legacy:{name}"));
        let Some(runtime) = self.owner.read(cx).repo_executor() else {
            return;
        };
        let name = name.to_owned();
        let key = worker_key(&remote, &name);
        let revision = self
            .remote
            .mirrors
            .revision
            .load(std::sync::atomic::Ordering::SeqCst);
        self.remote
            .mirrors
            .activating
            .insert(key.clone(), (revision, vec![]));
        let first = supported.then(|| self.remote.client.activation_workers(&remote, uid));
        let job = runtime.spawn(async move {
            let workers = if let Some(first) = first {
                tokio::time::timeout(Duration::from_secs(3), first)
                    .await
                    .unwrap_or_else(|_| Err("Host worker readiness deadline elapsed".into()))
            } else {
                Ok(vec![])
            };
            vec![(name, workers)]
        });
        cx.spawn_in(window, async move |shell, cx| {
            let results = job
                .await
                .unwrap_or_else(|error| vec![(key.1.clone(), Err(error.to_string()))]);
            _ = shell.update_in(cx, |s, window, cx| {
                if !s
                    .remote
                    .mirrors
                    .activating
                    .get(&key)
                    .is_some_and(|(generation, _)| *generation == revision)
                {
                    return;
                }
                let (_, closes) = s
                    .remote
                    .mirrors
                    .activating
                    .remove(&key)
                    .expect("activation checked");
                if !s
                    .remote
                    .remotes
                    .iter()
                    .any(|r| worker_key(r, &key.1) == key)
                {
                    return;
                }
                if s.remote
                    .mirrors
                    .revision
                    .load(std::sync::atomic::Ordering::SeqCst)
                    == revision
                {
                    s.remote.mirrors.apply_workers(&remote, results);
                    s.prune_mirror_workers(cx);
                    s.sync_mirror_workers(cx);
                }
                for target in closes {
                    s.close_target(&target, window, cx);
                }
                s.sync_remote_view_streams(window, cx);
            });
        })
        .detach();
    }

    pub(crate) fn defer_activating_mirror_close(
        &mut self,
        target: &gitterm_core::session::Target,
        cx: &gpui::App,
    ) -> bool {
        if self.remote.mirrors.activating.is_empty() {
            return false;
        }
        let key = self.workspaces.iter().find_map(|state| {
            if !state.panes.values().any(|pane| {
                let pane = pane.read(cx);
                pane.session.as_ref() == Some(target)
                    && !pane.worker_attach
                    && matches!(pane.content, crate::pane::PaneContent::PreviewChat(_))
            }) {
                return None;
            }
            let w = self.owner.read(cx).iced_workspace(state.workspace.id)?;
            let remote = self
                .remote
                .remotes
                .iter()
                .find(|r| Some(r.id.as_str()) == remote_id(w))?;
            Some(worker_key(remote, name(w)?))
        });
        let Some((_, closes)) = key.and_then(|key| self.remote.mirrors.activating.get_mut(&key))
        else {
            return false;
        };
        // Unknown worker data is not evidence of busy or idle. Decide once the
        // activation read completes, using the usual close checks and fences.
        if !closes.contains(target) {
            closes.push(target.clone());
        }
        true
    }
    pub(crate) fn prune_mirror_workers(&mut self, cx: &gpui::App) {
        let Some(catalog) = self.owner.read(cx).iced_catalog() else {
            return;
        };
        let remotes = self
            .remote
            .remotes
            .iter()
            .map(|r| (r.id.as_str(), r))
            .collect::<HashMap<_, _>>();
        let active = catalog
            .open()
            .filter_map(|(_, w)| Some(worker_key(remotes.get(remote_id(w)?)?, name(w)?)))
            .collect();
        self.remote.mirrors.retain_workers(&active);
    }
    pub(crate) fn sync_mirror_workers(&self, cx: &mut Context<Self>) {
        for &id in self.work_sidebars.keys() {
            self.sync_mirror_worker(id, false, cx);
        }
    }

    pub(crate) fn sync_mirror_worker(
        &self,
        id: WorkspaceId,
        rows_changed: bool,
        cx: &mut Context<Self>,
    ) {
        #[cfg(test)]
        crate::idle_redraw_tests::MIRROR_WORKER_PROJECTIONS
            .set(crate::idle_redraw_tests::MIRROR_WORKER_PROJECTIONS.get() + 1);
        let Some(sidebar) = self.work_sidebars.get(&id) else {
            return;
        };
        let projection = self.owner.read(cx).iced_workspace(id).and_then(|w| {
            let remote = self
                .remote
                .remotes
                .iter()
                .find(|r| Some(r.id.as_str()) == remote_id(w))?;
            let key = worker_key(remote, name(w)?);
            use crate::remote_shell::Connection;
            let connection = self.remote.connections.get(&key.0);
            let unavailable = match connection {
                Some(Connection::UpdateAgent) => Some("Update agent"),
                Some(Connection::Connected { .. })
                    if !self.remote.mirrors.worker_errors.contains(&key) =>
                {
                    None
                }
                _ => Some("unreachable"),
            };
            Some(crate::work_sidebar::MirrorWorkers {
                machine: remote.name.clone(),
                rows: self.remote.mirrors.workers.get(&key).cloned(),
                unavailable,
            })
        });
        sidebar.update(cx, |sidebar, cx| {
            sidebar.set_mirror_workers(projection, rows_changed, cx)
        });
    }

    pub(crate) fn mirror_root(&self, workspace: WorkspaceId, cx: &gpui::App) -> Option<String> {
        if !self.live_chat_enabled(cx) {
            return None;
        }
        let w = self.owner.read(cx).iced_workspace(workspace)?;
        let id = crate::workspace_config::workspace_remote_id(w)?;
        browse_root(w).then_some(id)
    }
    pub(crate) fn mirror_home(&self, id: &str, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        use crate::remote_shell::Connection;
        use gitterm_core::remote::catalog::{CAPABILITY, LEGACY_WRITER_PRESENT, SOURCE_CHANGED};
        let mut view = div()
            .id("host-workspaces")
            .flex_1()
            .h_full()
            .p_4()
            .flex()
            .flex_col()
            .gap_2()
            .child("Workspaces on this Mac");
        let connection = self.remote.connections.get(id);
        let host_name = self
            .remote
            .remotes
            .iter()
            .find(|remote| remote.id == id)
            .map_or(id, |remote| remote.name.as_str());
        let unavailable = match connection {
            Some(Connection::Connected { capabilities }) => {
                if !capabilities
                    .iter()
                    .any(|capability| capability == CAPABILITY)
                {
                    Some(format!(
                        "Update agent on {host_name} to open its workspaces"
                    ))
                } else {
                    if capabilities
                        .iter()
                        .any(|capability| capability == LEGACY_WRITER_PRESENT)
                    {
                        view = view.child(format!("Close the older GitTerm on {host_name}. It still holds the historical workspace lock."));
                    }
                    if capabilities
                        .iter()
                        .any(|capability| capability == SOURCE_CHANGED)
                    {
                        view = view.child(format!(
                            "Historical workspaces changed on {host_name} after the move."
                        ));
                    }
                    self.remote.mirrors.catalog_errors.get(id).cloned()
                }
            }
            Some(Connection::Connecting) => Some(format!("Connecting to {host_name}…")),
            Some(Connection::UpdateAgent) => Some(update_local_workspace_agent()),
            _ => Some(format!("{host_name} unavailable")),
        };
        if let Some(error) = unavailable {
            view = view.child(error);
            if let Some(Ok(rows)) = self.remote.mirrors.catalogs.get(id) {
                for workspace in rows.iter() {
                    view = view.child(workspace.name.clone());
                }
            }
            return view;
        }
        match self.remote.mirrors.catalogs.get(id) {
            None => view = view.child("Connecting to host workspaces…"),
            Some(Err(error)) => view = view.child(error.clone()),
            Some(Ok(catalog)) => {
                for host in catalog.iter() {
                    if let Err(error) = unique(catalog, host_workspace_key(host)) {
                        view = view.child(error);
                        continue;
                    }
                    let remote_id = id.to_owned();
                    let key = host_workspace_key(host).to_owned();
                    view = view.child(
                        Button::new(format!("open-host-{key}"))
                            .label(host.name.clone())
                            .on_click(cx.listener(move |s, _, window, cx| {
                                s.open_host_workspace(&remote_id, &key, window, cx);
                            })),
                    );
                }
            }
        }
        view
    }
    pub(crate) fn open_host_workspace(
        &mut self,
        id: &str,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_remote_workspace_chat(id, Some(name.to_owned()), None, None, window, cx);
    }
    /// Find uses a fresh complete list, never an observation retained after a failed poll.
    pub(crate) fn open_find_remote_chat(
        &mut self,
        id: &str,
        entry: gitterm_core::chats::ChatIndexEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_remote_workspace_chat(id, None, Some(entry), None, window, cx);
    }
    pub(crate) fn move_find_remote_chat(
        &mut self,
        id: &str,
        entry: gitterm_core::chats::ChatIndexEntry,
        source: (WorkspaceId, crate::SessionId),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let moving = (|| {
            let saved = self.owner.read(cx).iced_workspace(source.0)?;
            let pane = self
                .workspace(source.0)
                .panes
                .get(&crate::session_pane_id(source.1))?
                .read(cx);
            if !matches!(pane.content, crate::pane::PaneContent::PreviewChat(_)) {
                return None;
            }
            let target = pane.session.clone()?;
            let tab = saved
                .tabs
                .iter()
                .find(|tab| tab.session_uid.as_deref() == Some(&target.session_uid))
                .cloned()
                .or_else(|| pane.imported_tab.clone())
                .or_else(|| {
                    self.owner
                        .read(cx)
                        .iced_sessions(source.0)
                        .iter()
                        .position(|s| s.id == source.1)
                        .and_then(|index| saved.tabs.get(index))
                        .cloned()
                })?;
            Some(ChatMove {
                source: gitterm_core::workspace_config::WorkspaceTarget::of(saved),
                tab,
                target,
            })
        })();
        let Some(moving) = moving else {
            self.owner.update(cx, |o, cx| {
                o.error = Some("Open Chat: source tab is no longer available".into());
                cx.notify();
            });
            return;
        };
        self.open_remote_workspace_chat(id, None, Some(entry), Some(moving), window, cx);
    }
    fn open_remote_workspace_chat(
        &mut self,
        id: &str,
        name: Option<String>,
        entry: Option<gitterm_core::chats::ChatIndexEntry>,
        moving: Option<ChatMove>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.live_chat_enabled(cx) || self.owner.read(cx).workspace_save_pending {
            return;
        }
        let Some(remote) = self.remote.remotes.iter().find(|r| r.id == id).cloned() else {
            return;
        };
        let Some(store) = cx.try_global::<LiveWorkspaces>().map(|s| s.0.clone()) else {
            return;
        };
        let required = if store.uses_agent_catalog() {
            gitterm_core::remote::catalog::CAPABILITY
        } else {
            "workspaces"
        };
        let error = match self.remote.connections.get(id) {
            Some(crate::remote_shell::Connection::Connected { capabilities }) => {
                (!capabilities.iter().any(|capability| capability == required))
                    .then(|| format!("Update agent on {} to open its workspaces", remote.name))
            }
            Some(crate::remote_shell::Connection::UpdateAgent) => {
                Some(update_local_workspace_agent())
            }
            _ => Some(format!("{} unavailable", remote.name)),
        };
        if let Some(error) = error {
            self.owner.update(cx, |owner, cx| {
                owner.error = Some(error);
                cx.notify();
            });
            return;
        }
        let moved_target = moving.as_ref().map(|m| m.target.clone());
        let client = self.remote.client.clone();
        let sheet_open = name
            .is_some()
            .then(|| self.new_work_sheet.clone())
            .flatten();
        self.remote.mirrors.invalidate();
        self.owner.update(cx, |o, _| o.begin_workspace_save());
        let job = cx.background_executor().spawn(async move {
            let chats = client.overview_running_chats(&remote)?;
            let running = entry
                .as_ref()
                .and_then(|e| {
                    chats
                        .iter()
                        .find(|c| c.claude_session_id == e.id || c.chat_id == e.id)
                })
                .cloned();
            let host_name = name.or_else(|| {
                running
                    .as_ref()
                    .filter(|c| !c.workspace.is_empty())
                    .map(|c| c.workspace.clone())
            });
            let catalog = client.list_workspaces(&remote)?;
            let host = match host_name {
                Some(key) => unique(&catalog, &key),
                None => {
                    let entry = entry.as_ref().ok_or("Chat metadata is missing")?;
                    let uid = client
                        .resolve_workspace_checkout(&remote, &entry.cwd)
                        .map_err(|error| {
                            format!(
                                "{} needs a workspace on {} ({error})",
                                entry.cwd.display(),
                                remote.name
                            )
                        })?;
                    unique(&catalog, &uid)
                }
            }?
            .clone();
            if let Some(uid) = &host.workspace_uid {
                let cwd = entry
                    .as_ref()
                    .map_or_else(|| Path::new(&host.dir), |entry| &entry.cwd);
                client.admit_workspace_checkout(&remote, uid, cwd)?;
            }
            let mut owning_tabs = if store.uses_agent_catalog() {
                let uid = host
                    .workspace_uid
                    .clone()
                    .ok_or("Host workspace has no stable UID")?;
                client
                    .workspace_tabs(&remote, vec![uid])?
                    .into_iter()
                    .next()
            } else {
                None
            };
            let activate = running.as_ref().map(|c| key(c).to_string());
            let (order, (mut update, selected, mut detached)) = store
                .transact_workspaces_with(
                    move |file| {
                        let mut transition = None;
                        let before = file
                            .workspaces
                            .iter()
                            .find(|row| {
                                remote_id(row) == Some(&remote.id) && host_view_matches(row, &host)
                            })
                            .map(|row| {
                                (
                                    row.dir.clone(),
                                    row.location.clone(),
                                    crate::workspace_config::SavedWorkspaceTarget::of(row),
                                )
                            });
                        let index = open_mirror(file, &remote, &host)?;
                        if let Some((dir, location, target)) = before
                            && (file.workspaces[index].dir != dir
                                || file.workspaces[index].location != location)
                        {
                            transition = Some(target);
                        }
                        let detached = moving
                            .as_ref()
                            .map(|moving| detach_root_chat(file, moving, &remote.id))
                            .transpose()?;
                        let w = &mut file.workspaces[index];
                        if let Some(tabs) = owning_tabs.take() {
                            hydrate_host_tabs(w, tabs);
                        }
                        let mut matching: Vec<_> =
                            if let Some(n) = crate::remote_workspaces::name(w) {
                                chats.iter().filter(|c| c.workspace == n).cloned().collect()
                            } else {
                                running.clone().into_iter().collect()
                            };
                        if let Some(requested) = &running
                            && !matching.iter().any(|c| c.chat_id == requested.chat_id)
                        {
                            matching.push(requested.clone());
                        }
                        let active: HashSet<String> =
                            chats.iter().map(|c| key(c).to_owned()).collect();
                        // This fresh complete list also authoritatively retires ended markers.
                        let clearable = suppression_ids(w);
                        reconcile(w, &matching, &active, &clearable, activate.as_deref());
                        if running.is_none()
                            && let Some(entry) = &entry
                            && !w
                                .tabs
                                .iter()
                                .any(|t| t.chat_session_id.as_deref() == Some(&entry.id))
                        {
                            w.tabs.push(crate::chat::resume::tab(
                                &entry.cwd,
                                uuid::Uuid::new_v4().to_string(),
                                Some(entry.id.clone()),
                            ));
                        }
                        let selected = activate.or_else(|| {
                            entry
                                .as_ref()
                                .and_then(|e| {
                                    w.tabs
                                        .iter_mut()
                                        .find(|t| t.chat_session_id.as_deref() == Some(&e.id))
                                })
                                .map(|t| {
                                    t.extra.remove(crate::local_agent::CHAT_ID);
                                    t.extra.insert("agent_chat_ended".into(), true.into());
                                    t.session_uid
                                        .get_or_insert_with(|| uuid::Uuid::new_v4().to_string())
                                        .clone()
                                })
                        });
                        if let Some(uid) = &selected {
                            if let Some(list) =
                                w.extra.get_mut(SUPPRESSED).and_then(|v| v.as_array_mut())
                            {
                                list.retain(|v| v.as_str() != Some(uid));
                            }
                            w.active_tab = w
                                .tabs
                                .iter()
                                .position(|t| t.session_uid.as_ref() == Some(uid));
                        }
                        Ok((index, selected, detached, transition))
                    },
                    |file, (index, selected, detached, transition)| {
                        let mut saved = LiveWorkspaceSaved::from_document(file, index);
                        saved.transition = transition;
                        (
                            saved,
                            selected,
                            detached.map(|index| LiveWorkspaceSaved::from_document(file, index)),
                        )
                    },
                )
                .wait_ordered()?;
            update.order = Some(order);
            if let Some(detached) = &mut detached {
                detached.order = Some(order);
            }
            Ok::<_, String>((update, selected, detached))
        });
        cx.spawn_in(window, async move |shell, cx| {
            let result = job.await;
            _ = shell.update_in(cx, |s, window, cx| {
                s.owner.update(cx, |o, cx| o.finish_workspace_save(cx));
                match result {
                    Err(error) => {
                        if let Some(sheet) = &sheet_open {
                            sheet.update(cx, |sheet, cx| {
                                sheet.show_error(format!("Open host workspace: {error}"), cx)
                            });
                        }
                        s.owner.update(cx, |o, cx| {
                            o.error = Some(format!("Open host workspace: {error}"));
                            cx.notify();
                        });
                    }
                    Ok((update, active, detached)) => {
                        if let Some(detached) = detached {
                            s.owner.update(cx, |o, cx| {
                                o.publish_workspace(detached, false, cx);
                            });
                            if let Some(target) = &moved_target {
                                s.detach_moved_chat(target, window, cx);
                            }
                        }
                        if let Some(id) = s
                            .owner
                            .update(cx, |o, cx| o.publish_workspace(update, false, cx))
                        {
                            if let Err(e) = s.mount_workspace(id, window, cx) {
                                s.owner.update(cx, |o, cx| {
                                    o.error = Some(format!("Open host workspace: {e:#}"));
                                    cx.notify();
                                });
                                return;
                            }
                            if let Some(state) =
                                s.workspaces.iter_mut().find(|w| w.workspace.id == id)
                            {
                                state.parked = None;
                            }
                            s.owner.update(cx, |o, _| {
                                o.stopped_workspaces.remove(&id);
                            });
                            s.select_workspace_id(id, window, cx);
                            s.mount_saved_mirror_tabs(id, window, cx);
                            if let Some(uid) = active
                                && let Some(session) = s
                                    .workspace(id)
                                    .sessions
                                    .iter()
                                    .find(|session| {
                                        s.workspace(id)
                                            .panes
                                            .get(&crate::session_pane_id(session.id))
                                            .and_then(|p| p.read(cx).session.as_ref())
                                            .is_some_and(|t| t.session_uid == uid)
                                    })
                                    .map(|s| s.id)
                            {
                                s.select_session_id(session, window, cx);
                            }
                        }
                    }
                }
            });
        })
        .detach();
    }
    pub(crate) fn mount_saved_mirror_tabs(
        &mut self,
        id: WorkspaceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self
            .workspaces
            .iter()
            .any(|w| w.workspace.id == id && w.on_bar())
        {
            return;
        }
        let Some(saved) = self.owner.read(cx).iced_workspace(id).cloned() else {
            return;
        };
        let agent_catalog = cx
            .try_global::<LiveWorkspaces>()
            .is_some_and(|live| live.0.uses_agent_catalog());
        let mirrored = remote_id(&saved).is_some();
        let local = !mirrored && !saved.is_legacy_remote();
        if agent_catalog && !mirrored {
            return;
        }
        let imported = self.owner.read(cx).iced_sessions(id);
        if remote_id(&saved).is_some() && self.active_workspace(cx) != Some(id) {
            let mut added = false;
            for (session, tab) in imported.iter().zip(&saved.tabs) {
                if tab.tab_kind.as_deref() == Some("agent")
                    && !self
                        .workspace(id)
                        .panes
                        .contains_key(&crate::session_pane_id(session.id))
                {
                    match self.mount_remote_saved_session(id, session.id, window, cx) {
                        Ok(()) => added = true,
                        Err(error) => {
                            self.bar_error(format!("Show saved host chat: {error:#}"), cx)
                        }
                    }
                }
            }
            if added {
                self.sync_notification_panes(cx);
            }
            return;
        }
        for (i, tab) in saved.tabs.iter().enumerate() {
            if tab.tab_kind.as_deref() != Some("agent") {
                if agent_catalog
                    && let Some(session) = imported.get(i)
                    && let Err(error) = self.mount_remote_saved_session(id, session.id, window, cx)
                {
                    self.bar_error(format!("Open host terminal tab: {error:#}"), cx);
                }
                continue;
            }
            if let Some(chat) =
                self.workspace(id)
                    .panes
                    .values()
                    .find_map(|p| match &p.read(cx).content {
                        crate::pane::PaneContent::PreviewChat(chat)
                            if Some(chat.read(cx).target().session_uid.as_str())
                                == tab.session_uid.as_deref() =>
                        {
                            Some(chat.clone())
                        }
                        _ => None,
                    })
            {
                chat.update(cx, |pane, cx| pane.observe_remote_tab(tab, cx));
                continue;
            }
            let existing = imported.get(i).map(|s| s.id).filter(|sid| {
                self.workspace(id)
                    .panes
                    .contains_key(&crate::session_pane_id(*sid))
            });
            // A fresh local chat changes its caller before the saved row
            // catches up. Keep that mounted chat during registration replay.
            if local
                && existing.is_some_and(|sid| {
                    let pane = &self.workspace(id).panes[&crate::session_pane_id(sid)];
                    matches!(
                        pane.read(cx).content,
                        crate::pane::PaneContent::PreviewChat(_)
                    )
                })
            {
                continue;
            }
            if let Err(e) = self.mount_live_chat(id, tab.clone(), existing, false, window, cx) {
                self.owner.update(cx, |o, cx| {
                    o.error = Some(format!("Attach host chat: {e:#}"));
                    cx.notify();
                });
            }
        }
        if agent_catalog && !crate::safe_mode::active(cx) {
            self.restore_remote_terminals(id, &saved, window, cx);
        }
    }
    pub(crate) fn mount_local_adoption(
        &mut self,
        adoption: &LocalChatAdopted,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = adoption.workspace;
        let owner = self.owner.read(cx);
        if !self.live_chat_enabled(cx)
            || owner.chats.contains_key(&adoption.uid)
            || !self
                .workspaces
                .iter()
                .any(|state| state.workspace.id == workspace && state.on_bar())
        {
            return;
        }
        let Some(catalog) = owner.iced_catalog() else {
            return;
        };
        let Some(row) = catalog
            .get(workspace)
            .filter(|row| remote_id(row).is_none())
        else {
            return;
        };
        let Some((index, tab)) = row.tabs.iter().enumerate().find(|(_, tab)| {
            tab.session_uid.as_ref() == Some(&adoption.uid) && crate::local_agent::is_agent_tab(tab)
        }) else {
            return;
        };
        let existing = catalog.tab_ids(workspace).get(index).copied().filter(|id| {
            self.workspace(workspace)
                .panes
                .contains_key(&crate::session_pane_id(*id))
        });
        if let Err(error) =
            self.mount_live_chat(workspace, tab.clone(), existing, false, window, cx)
        {
            self.owner.update(cx, |owner, cx| {
                owner.error = Some(format!("Mount adopted local chat: {error:#}"));
                cx.notify();
            });
        }
    }

    pub(crate) fn consume_closed_chats(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.live_chat_enabled(cx) || self.owner.read(cx).workspace_save_pending {
            return;
        }
        if cx
            .try_global::<ClosedChats>()
            .is_none_or(|closed| closed.0.is_empty())
        {
            return;
        }
        let closed = std::mem::take(&mut cx.global_mut::<ClosedChats>().0);
        for (tab, uid) in closed {
            if let Some(MirrorClosedTab {
                host,
                workspace,
                tab,
            }) = tab
            {
                let owner = self.owner.read(cx);
                let valid_host = owner
                    .iced_workspace(workspace)
                    .and_then(remote_id)
                    .and_then(|id| self.remote.remotes.iter().find(|remote| remote.id == id))
                    .is_some_and(|remote| matches_worker_key(&host, remote, ""));
                if !valid_host {
                    continue;
                }
                let Some(pane) = self
                    .workspaces
                    .iter()
                    .find(|state| state.workspace.id == workspace)
                    .and_then(|state| state.panes.get(&crate::session_pane_id(tab)))
                    .cloned()
                else {
                    continue;
                };
                let target = match &pane.read(cx).content {
                    crate::pane::PaneContent::PreviewChat(chat) => Some(chat.read(cx).target()),
                    crate::pane::PaneContent::IcedSession(_)
                        if owner.iced_tab(workspace, tab).is_none() =>
                    {
                        Some(gitterm_core::session::Target {
                            session_uid: uid.clone(),
                            ..crate::sessions::fresh_target()
                        })
                    }
                    _ => None,
                };
                if let Some(target) = target.filter(|target| target.session_uid == uid) {
                    pane.update(cx, |pane, _| {
                        if matches!(pane.content, crate::pane::PaneContent::IcedSession(_)) {
                            pane.session = Some(target.clone());
                        }
                    });
                    self.remove_closed_chat(&target, Some((workspace, tab)), window, cx);
                }
            } else {
                let targets: Vec<_> = self
                    .workspaces
                    .iter()
                    .filter(|state| {
                        self.owner
                            .read(cx)
                            .iced_workspace(state.workspace.id)
                            .is_some_and(|row| remote_id(row).is_none())
                    })
                    .filter_map(|state| {
                        let id = self
                            .owner
                            .read(cx)
                            .mounted_caller(state.workspace.id, &uid)?;
                        let pane = state.panes.get(&crate::session_pane_id(id))?.read(cx);
                        let crate::pane::PaneContent::PreviewChat(chat) = &pane.content else {
                            return None;
                        };
                        let target = chat.read(cx).target();
                        (target.session_uid == uid).then_some((state.workspace.id, id, target))
                    })
                    .collect();
                for (workspace, id, target) in targets {
                    self.remove_closed_chat(&target, Some((workspace, id)), window, cx);
                }
            }
        }
    }
}

/// Registration is accepted independently of a pane. Replay merges the same saved tab.
pub(crate) fn adopt_registered(
    recipient: &gitterm_core::tasks::AgentDeliveryRecipient,
    cx: &mut gpui::Context<crate::task_host::TaskHostOwner>,
) {
    let Some(store) = cx.try_global::<LiveWorkspaces>().map(|s| s.0.clone()) else {
        return;
    };
    let Some(owner) = cx
        .try_global::<crate::work_sidebar::IcedWorkSource>()
        .map(|s| s.owner.clone())
    else {
        return;
    };
    let uid = recipient.session_uid.clone();
    let recipient = recipient.clone();
    let receipt = store.transact_workspaces_with(
        move |file| adopt(file, &recipient),
        |file, index| index.map(|index| LiveWorkspaceSaved::from_document(file, index)),
    );
    cx.spawn(async move |_, cx| {
        let result = cx
            .background_executor()
            .spawn(async move { receipt.wait_ordered() })
            .await;
        _ = owner.update(cx, |owner, cx| match result {
            Ok((order, Some(mut update))) => {
                update.order = Some(order);
                if let Some(workspace) = owner.publish_workspace(update, false, cx) {
                    cx.emit(LocalChatAdopted { workspace, uid });
                }
            }
            Ok((_, None)) => {}
            Err(error) => {
                owner.error = Some(format!("Adopt agent chat: {error}"));
                cx.notify();
            }
        });
    })
    .detach();
}
type TabPosition = (usize, usize);

/// Temporary index of one ordered catalog. A duplicate key is ambiguous even
/// when the duplicate is in a closed or remote workspace.
pub(crate) struct SavedAcpTabs<'a> {
    workspaces: &'a [WorkspaceConfig],
    sessions: HashMap<&'a str, Option<TabPosition>>,
    handles: HashMap<&'a str, Option<TabPosition>>,
    providers: HashMap<(&'a str, AcpAgent), Option<TabPosition>>,
    tab_ids: HashMap<&'a str, Option<TabPosition>>,
    workspaces_by_uid: HashMap<&'a str, Option<usize>>,
}

#[cfg(test)]
thread_local! {
    pub(crate) static ACP_TAB_INDEX_PASSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl<'a> SavedAcpTabs<'a> {
    pub(crate) fn new(workspaces: &'a [WorkspaceConfig]) -> Self {
        #[cfg(test)]
        ACP_TAB_INDEX_PASSES.with(|passes| passes.set(passes.get() + 1));
        let mut index = Self {
            workspaces,
            sessions: HashMap::new(),
            handles: HashMap::new(),
            providers: HashMap::new(),
            tab_ids: HashMap::new(),
            workspaces_by_uid: HashMap::new(),
        };
        for (row, workspace) in workspaces.iter().enumerate() {
            if let Some(uid) = workspace.workspace_uid.as_deref() {
                index
                    .workspaces_by_uid
                    .entry(uid)
                    .and_modify(|row| *row = None)
                    .or_insert(Some(row));
            }
            let mut add = |session,
                           extra: &'a serde_json::Map<String, serde_json::Value>,
                           provider,
                           position| {
                add_tab_identity(&mut index.sessions, session, position);
                add_tab_identity(
                    &mut index.handles,
                    extra
                        .get(crate::local_agent::CHAT_ID)
                        .and_then(|value| value.as_str()),
                    position,
                );
                add_tab_identity(
                    &mut index.tab_ids,
                    extra.get(CATALOG_TAB_ID).and_then(|value| value.as_str()),
                    position,
                );
                add_tab_identity(&mut index.providers, provider, position);
            };
            for (tab_index, tab) in workspace.tabs.iter().enumerate() {
                add(
                    tab.session_uid.as_deref(),
                    &tab.extra,
                    tab.chat_session_id.as_deref().zip(tab.acp_agent()),
                    Some((row, tab_index)),
                );
            }
            for tab in &workspace.bottom_terminals {
                let provider = tab.extra.get("chat_session_id").and_then(|id| id.as_str());
                let agent = bottom_acp_agent(&tab.extra);
                add(
                    tab.extra
                        .get("session_uid")
                        .and_then(|value| value.as_str()),
                    &tab.extra,
                    provider.zip(agent),
                    None,
                );
            }
        }
        index
    }

    pub(crate) fn get(
        &self,
        uid: &str,
        handle: &str,
        provider: Option<&str>,
    ) -> Result<Option<TabPosition>, String> {
        let session = self.sessions.get(uid);
        let saved_handle = self.handles.get(handle);
        let position = match (session, saved_handle) {
            (None, None) => return Ok(None),
            (Some(Some(position)), None) => *position,
            (Some(Some(position)), Some(Some(other))) if position == other => *position,
            _ => return Err(acp_registration_conflict()),
        };
        let (row, index) = position;
        let workspace = &self.workspaces[row];
        let tab = &workspace.tabs[index];
        let agent = tab.acp_agent().ok_or_else(acp_registration_conflict)?;
        if workspace.is_legacy_remote()
            || remote_id(workspace).is_some()
            || tab.tab_kind.as_deref() != Some("agent")
            || tab
                .extra
                .get(crate::local_agent::CHAT_ID)
                .is_some_and(|value| value.as_str() != Some(handle))
            || matches!((tab.chat_session_id.as_deref(), provider), (Some(saved), Some(reported)) if saved != reported)
            || tab
                .extra
                .get(CATALOG_TAB_ID)
                .and_then(|id| id.as_str())
                .is_some_and(|id| self.tab_ids.get(id) != Some(&Some(position)))
            || tab
                .chat_session_id
                .as_deref()
                .or(provider)
                .is_some_and(|id| {
                    self.providers
                        .get(&(id, agent))
                        .is_some_and(|owner| *owner != Some(position))
                })
            || workspace
                .workspace_uid
                .as_deref()
                .is_some_and(|uid| self.workspaces_by_uid.get(uid) != Some(&Some(row)))
        {
            return Err(acp_registration_conflict());
        }
        Ok(Some(position))
    }
}

fn add_tab_identity<K: std::hash::Hash + Eq>(
    index: &mut HashMap<K, Option<TabPosition>>,
    key: Option<K>,
    position: Option<TabPosition>,
) {
    if let Some(key) = key {
        index
            .entry(key)
            .and_modify(|existing| *existing = None)
            .or_insert(position);
    }
}

fn acp_registration_conflict() -> String {
    "Agent ACP registration conflicts with its saved tab".into()
}

pub(crate) fn saved_acp_tab(
    workspaces: &[WorkspaceConfig],
    uid: &str,
    handle: &str,
    provider: Option<&str>,
) -> Result<Option<TabPosition>, String> {
    SavedAcpTabs::new(workspaces).get(uid, handle, provider)
}

pub(crate) fn bottom_acp_agent(
    extra: &serde_json::Map<String, serde_json::Value>,
) -> Option<AcpAgent> {
    let config = extra.get("agent_config")?;
    if config["backend"] != "acp" {
        return None;
    }
    acp_agent_name(config["agent"].as_str()?)
}

fn acp_agent_name(name: &str) -> Option<AcpAgent> {
    use serde::Deserialize as _;
    AcpAgent::deserialize(serde::de::value::StrDeserializer::<serde::de::value::Error>::new(name))
        .ok()
}

fn valid_catalog_uid(uid: &str) -> bool {
    uuid::Uuid::parse_str(uid).is_ok()
}

/// Proof is link-scoped; the durable delivery tuple has a separate lifecycle.
#[derive(Clone)]
pub(crate) struct AcpRegistration {
    pub(crate) recipient: AgentDeliveryRecipient,
    pub(crate) binding: Option<AcpChatBinding>,
}

impl SavedAcpTabs<'_> {
    fn registration_position(&self, registration: &AcpRegistration) -> AcpRegistrationCheck {
        let recipient = &registration.recipient;
        let provider = recipient.claude_session_id.as_deref();
        // A missing proof is expected from older agents and from legacy
        // registrations whose first binding hasn't been committed yet.
        let compatibility = || {
            AcpRegistrationCheck::Unavailable(
            "ACP registration has no catalog binding proof. Update the agent or reopen the original saved chat.".into()
        )
        };
        let conflict = || AcpRegistrationCheck::Conflict(acp_registration_conflict());
        if recipient.agent_chat_id.strip_prefix("acp-") != Some(&recipient.session_uid) {
            return conflict();
        }
        let position = match self.get(&recipient.session_uid, &recipient.agent_chat_id, provider) {
            Ok(position) => position,
            Err(error) => return AcpRegistrationCheck::Conflict(error),
        };
        if let Some(binding) = &registration.binding {
            let origin = binding.origin_workspace_uid.as_str();
            let Some(agent) = acp_agent_name(&binding.agent) else {
                return conflict();
            };
            if !valid_catalog_uid(origin) || self.workspaces_by_uid.get(origin) == Some(&None) {
                return conflict();
            }
            match (&binding.checkout_binding, position) {
                (Some(CheckoutBinding::NoTab(true)), None)
                    if provider.is_none_or(|id| !self.providers.contains_key(&(id, agent))) =>
                {
                    if let Some(Some(row)) = self.workspaces_by_uid.get(origin) {
                        let workspace = &self.workspaces[*row];
                        if !workspace.is_legacy_remote() && remote_id(workspace).is_none() {
                            return AcpRegistrationCheck::Absent(*row);
                        }
                    }
                    return conflict();
                }
                (Some(CheckoutBinding::CatalogTabId(id)), Some((row, index))) => {
                    let workspace = &self.workspaces[row];
                    let tab = &workspace.tabs[index];
                    let owner = workspace.workspace_uid.as_deref();
                    if !valid_catalog_uid(id)
                        || tab.extra.get(CATALOG_TAB_ID).and_then(|id| id.as_str()) != Some(id)
                        || self.tab_ids.get(id.as_str()) != Some(&Some((row, index)))
                        || tab.acp_agent() != Some(agent)
                        || !owner.is_some_and(valid_catalog_uid)
                        || tab
                            .extra
                            .get(crate::chat::ACP_OWNER_WORKSPACE_UID)
                            .is_some_and(|saved| saved.as_str() != Some(origin))
                        || (owner != Some(origin) && !complete_acp_tab(tab, recipient))
                    {
                        return conflict();
                    }
                    return AcpRegistrationCheck::Saved((row, index));
                }
                // A first binding can arrive after the no-tab event and before
                // the check. Wait for the agent to advertise its durable pin.
                (Some(CheckoutBinding::NoTab(true)), Some((row, index)))
                    if self.workspaces[row].workspace_uid.as_deref() == Some(origin)
                        && self.workspaces[row].tabs[index].acp_agent() == Some(agent) =>
                {
                    return AcpRegistrationCheck::Unavailable(
                        "ACP registration is awaiting its first durable catalog binding".into(),
                    );
                }
                _ => return conflict(),
            }
        }
        if let Some((row, index)) = position {
            let workspace = &self.workspaces[row];
            let tab = &workspace.tabs[index];
            if complete_acp_tab(tab, recipient)
                && workspace
                    .workspace_uid
                    .as_deref()
                    .is_some_and(valid_catalog_uid)
                && tab
                    .extra
                    .get(CATALOG_TAB_ID)
                    .and_then(|id| id.as_str())
                    .is_some_and(valid_catalog_uid)
                && tab
                    .extra
                    .get(crate::chat::ACP_OWNER_WORKSPACE_UID)
                    .is_none_or(|origin| {
                        origin.as_str().is_some_and(|uid| {
                            valid_catalog_uid(uid) && self.workspaces_by_uid.get(uid) != Some(&None)
                        })
                    })
            {
                return AcpRegistrationCheck::Saved((row, index));
            }
        }
        compatibility()
    }

    pub(crate) fn registration_workspace(
        &self,
        registration: &AcpRegistration,
        keys: Option<&gitterm_core::desktop_store::RepoKeys>,
    ) -> Result<usize, String> {
        match self.registration_position(registration) {
            AcpRegistrationCheck::Saved((row, tab)) => self
                .check_checkout(row, tab, &registration.recipient.cwd, keys)
                .map(|()| row)
                .map_err(|check| match check {
                    AcpRegistrationCheck::Conflict(reason)
                    | AcpRegistrationCheck::Unavailable(reason) => reason,
                    _ => "Agent ACP checkout is awaiting catalog evidence".into(),
                }),
            AcpRegistrationCheck::Conflict(reason) | AcpRegistrationCheck::Unavailable(reason) => {
                Err(reason)
            }
            _ => Err("Agent ACP registration has no saved tab".into()),
        }
    }

    fn check_checkout(
        &self,
        row: usize,
        tab: usize,
        cwd: &Path,
        keys: Option<&gitterm_core::desktop_store::RepoKeys>,
    ) -> Result<(), AcpRegistrationCheck> {
        let workspace = &self.workspaces[row];
        match local_registration_checkout(workspace, cwd, keys, true) {
            Ok(true) => {}
            Ok(false) => {
                return Err(checkout_unavailable(keys));
            }
            Err(reason) => return Err(AcpRegistrationCheck::Conflict(reason)),
        }
        let tab = &workspace.tabs[tab];
        let current_keys = keys.filter(|keys| keys.error().is_none());
        let configured_checkout = |path: &str| {
            current_keys
                .and_then(|keys| keys.canonical_path(path))
                .map_or_else(|| Path::new(path) == cwd, |canonical| canonical == cwd)
        };
        let repo = tab
            .repo_dir
            .as_deref()
            .filter(|path| !path.is_empty())
            .unwrap_or(&tab.dir);
        if configured_checkout(&tab.dir) && configured_checkout(repo) {
            return Ok(());
        }
        // The alias feed covers configured workspace roots. Wait for a root
        // whose evidence is still in flight, but don't wait on arbitrary paths.
        let is_pending_root = |path: &str| {
            (path == workspace.dir || workspace.repos.iter().any(|root| root == path))
                && current_keys.is_none_or(|keys| keys.canonical_path(path).is_none())
        };
        if is_pending_root(&tab.dir) || is_pending_root(repo) {
            return Err(checkout_unavailable(keys));
        }
        Err(AcpRegistrationCheck::Conflict(
            "Saved ACP checkout does not match the registration".into(),
        ))
    }
}

fn complete_acp_tab(tab: &WorkspaceTabConfig, recipient: &AgentDeliveryRecipient) -> bool {
    recipient
        .claude_session_id
        .as_ref()
        .is_some_and(|provider| {
            !provider.is_empty() && tab.chat_session_id.as_ref() == Some(provider)
        })
        && tab
            .extra
            .get(crate::local_agent::CHAT_ID)
            .and_then(|id| id.as_str())
            == Some(recipient.agent_chat_id.as_str())
}

fn checkout_unavailable(
    keys: Option<&gitterm_core::desktop_store::RepoKeys>,
) -> AcpRegistrationCheck {
    match keys {
        Some(keys) => keys
            .error()
            .map_or(AcpRegistrationCheck::AwaitingCheckout, |error| {
                AcpRegistrationCheck::CheckoutUnavailable(format!(
                    "Agent ACP checkout evidence is unavailable: {error}"
                ))
            }),
        None => {
            AcpRegistrationCheck::Unavailable("Agent ACP checkout evidence is unavailable".into())
        }
    }
}

pub(crate) fn check_local_registration_checkout(
    workspace: &WorkspaceConfig,
    cwd: &Path,
    keys: Option<&gitterm_core::desktop_store::RepoKeys>,
) -> Result<(), String> {
    if local_registration_checkout(workspace, cwd, keys, false)? {
        Ok(())
    } else {
        Err("Agent chat checkout evidence is unavailable".into())
    }
}

fn local_registration_checkout(
    workspace: &WorkspaceConfig,
    cwd: &Path,
    keys: Option<&gitterm_core::desktop_store::RepoKeys>,
    defer: bool,
) -> Result<bool, String> {
    if !cwd.is_absolute()
        || cwd
            .components()
            .any(|part| part == std::path::Component::ParentDir)
    {
        return Err("Agent chat cwd is outside its registered workspace".into());
    }
    let roots =
        std::iter::once(workspace.dir.as_str()).chain(workspace.repos.iter().map(String::as_str));
    if roots.clone().any(|root| cwd.starts_with(root)) {
        return Ok(true);
    }
    let canonical = match keys {
        Some(keys) if defer => keys.contains_checkout(roots, cwd),
        Some(keys) => Some(roots.into_iter().any(|root| {
            keys.canonical_path(root)
                .is_some_and(|canonical| cwd.starts_with(canonical))
        })),
        None if defer => None,
        None => Some(false),
    };
    match canonical {
        Some(false) => Err("Agent chat cwd is outside its registered workspace".into()),
        confirmed => Ok(confirmed.is_some()),
    }
}

pub(crate) enum AcpRegistrationCheck {
    Saved(TabPosition),
    Absent(usize),
    Stale,
    AwaitingCheckout,
    CheckoutUnavailable(String),
    Unavailable(String),
    Conflict(String),
}

pub(crate) struct AcpAdoption {
    pub(crate) checks: Vec<AcpRegistrationCheck>,
    pub(crate) changed_tabs: Vec<(String, String)>,
    pub(crate) document: Option<WorkspacesFile>,
}

fn check_acp_registrations(
    index: &SavedAcpTabs<'_>,
    registrations: &[AcpRegistration],
    current: impl Fn(usize) -> bool,
    checkout: impl Fn(usize, Option<usize>, &Path) -> Result<(), AcpRegistrationCheck>,
) -> Vec<AcpRegistrationCheck> {
    let positions: Vec<_> = registrations
        .iter()
        .enumerate()
        .map(|(i, registration)| {
            if current(i) {
                index.registration_position(registration)
            } else {
                AcpRegistrationCheck::Stale
            }
        })
        .collect();
    let provider_key = |i: usize, (row, tab): TabPosition| {
        registrations[i]
            .recipient
            .claude_session_id
            .as_deref()
            .zip(index.workspaces[row].tabs[tab].acp_agent())
    };
    let mut reported = HashMap::new();
    for (i, check) in positions.iter().enumerate() {
        if let AcpRegistrationCheck::Saved(position) = check {
            add_tab_identity(&mut reported, provider_key(i, *position), Some(*position));
        }
    }
    positions
        .into_iter()
        .enumerate()
        .map(|(i, check)| match check {
            AcpRegistrationCheck::Saved(position) => {
                if provider_key(i, position)
                    .is_some_and(|key| reported.get(&key) != Some(&Some(position)))
                {
                    return AcpRegistrationCheck::Conflict(acp_registration_conflict());
                }
                let (row, tab) = position;
                match checkout(row, Some(tab), &registrations[i].recipient.cwd) {
                    Ok(()) => AcpRegistrationCheck::Saved(position),
                    Err(check) => check,
                }
            }
            AcpRegistrationCheck::Absent(row) => {
                match checkout(row, None, &registrations[i].recipient.cwd) {
                    Ok(()) => AcpRegistrationCheck::Absent(row),
                    Err(check) => check,
                }
            }
            check => check,
        })
        .collect()
}

pub(crate) fn adopt_acp_batch(
    store: &gitterm_core::desktop_store::DesktopStore,
    batch: Vec<(AcpRegistration, std::sync::Weak<()>)>,
    retry: bool,
) -> gitterm_core::desktop_store::Receipt<AcpAdoption> {
    let keys = store.repo_keys();
    store.transact_workspaces_with(
        move |file| {
            let index = SavedAcpTabs::new(&file.workspaces);
            let (registrations, fences): (Vec<_>, Vec<_>) = batch.into_iter().unzip();
            let mut checks = check_acp_registrations(
                &index,
                &registrations,
                |i| fences[i].strong_count() != 0,
                |row, tab, cwd| {
                    if let Some(tab) = tab {
                        return index.check_checkout(row, tab, cwd, keys.as_deref());
                    }
                    match local_registration_checkout(
                        &index.workspaces[row],
                        cwd,
                        keys.as_deref(),
                        true,
                    ) {
                        Ok(true) => Ok(()),
                        Ok(false) => Err(checkout_unavailable(keys.as_deref())),
                        Err(reason) => Err(AcpRegistrationCheck::Conflict(reason)),
                    }
                },
            );
            let mut changed_tabs = Vec::new();
            for ((registration, fence), check) in registrations.iter().zip(fences).zip(&mut checks)
            {
                if fence.strong_count() == 0 {
                    *check = AcpRegistrationCheck::Stale;
                    continue;
                }
                if let AcpRegistrationCheck::Saved((row, tab)) = check {
                    let workspace = &mut file.workspaces[*row];
                    let recipient = &registration.recipient;
                    let changed = registration.binding.is_some()
                        && adopt_acp_tab(&mut workspace.tabs[*tab], recipient);
                    if changed && let Some(workspace_uid) = &workspace.workspace_uid {
                        changed_tabs.push((workspace_uid.clone(), recipient.session_uid.clone()));
                    }
                }
            }
            Ok((checks, changed_tabs))
        },
        move |file, (checks, changed_tabs)| {
            // The host may have committed on the first attempt before the
            // presentation failed. Reconcile its document without a new write
            // or another adoption event for an already adopted tab.
            let reconcile = !changed_tabs.is_empty()
                || retry
                    && checks
                        .iter()
                        .any(|check| matches!(check, AcpRegistrationCheck::Saved(_)));
            AcpAdoption {
                checks,
                document: reconcile.then(|| file.clone()),
                changed_tabs,
            }
        },
    )
}

fn adopt_acp_tab(
    tab: &mut WorkspaceTabConfig,
    recipient: &gitterm_core::tasks::AgentDeliveryRecipient,
) -> bool {
    let mut changed = false;
    if tab
        .extra
        .get(crate::local_agent::CHAT_ID)
        .and_then(|id| id.as_str())
        != Some(&recipient.agent_chat_id)
    {
        tab.extra.insert(
            crate::local_agent::CHAT_ID.into(),
            recipient.agent_chat_id.clone().into(),
        );
        changed = true;
    }
    if recipient.claude_session_id.is_some() && tab.chat_session_id != recipient.claude_session_id {
        tab.chat_session_id.clone_from(&recipient.claude_session_id);
        changed = true;
    }
    changed
}

fn adopt(
    file: &mut WorkspacesFile,
    recipient: &gitterm_core::tasks::AgentDeliveryRecipient,
) -> Result<Option<usize>, String> {
    if recipient.agent_chat_id.strip_prefix("acp-") == Some(recipient.session_uid.as_str()) {
        return Ok(None); // ACP registrations use the ordered, proof-checked batch.
    }
    let candidates: Vec<_> = file
        .workspaces
        .iter()
        .enumerate()
        .filter(|(_, w)| {
            w.name == recipient.workspace && !w.is_legacy_remote() && remote_id(w).is_none()
        })
        .map(|(i, _)| i)
        .collect();
    if candidates.len() != 1 {
        return Err("Agent registration workspace is missing or ambiguous".into());
    }
    let i = candidates[0];
    if file.workspaces.iter().enumerate().any(|(j, w)| {
        j != i
            && remote_id(w).is_none()
            && w.tabs
                .iter()
                .any(|t| t.session_uid.as_deref() == Some(&recipient.session_uid))
    }) {
        return Err("Agent session identity is already saved in another workspace".into());
    }
    let w = &mut file.workspaces[i];
    let mut next = crate::chat::resume::tab(
        &recipient.cwd,
        recipient.session_uid.clone(),
        recipient.claude_session_id.clone(),
    );
    next.extra.insert(
        crate::local_agent::CHAT_ID.into(),
        recipient.agent_chat_id.clone().into(),
    );
    if let Some(old) = w.tabs.iter_mut().find(|t| {
        t.session_uid.as_deref() == Some(&recipient.session_uid)
            || t.extra
                .get(crate::local_agent::CHAT_ID)
                .and_then(|v| v.as_str())
                == Some(&recipient.agent_chat_id)
            || (crate::local_agent::is_agent_tab(t)
                && recipient.claude_session_id.is_some()
                && t.chat_session_id == recipient.claude_session_id)
    }) {
        old.session_uid = Some(recipient.session_uid.clone());
        old.extra.insert(
            crate::local_agent::CHAT_ID.into(),
            recipient.agent_chat_id.clone().into(),
        );
        if recipient.claude_session_id.is_some() {
            old.chat_session_id = recipient.claude_session_id.clone();
        }
    } else {
        w.tabs.push(next);
    }
    Ok(Some(i))
}

#[cfg(test)]
mod tests {
    mod stream_fixture;

    use super::*;
    use gitterm_core::remote::client::{RemoteAgentClientError, rpc_failed};

    fn acp_registration(
        uid: &str,
        binding: Option<CheckoutBinding>,
        provider: Option<&str>,
    ) -> AcpRegistration {
        AcpRegistration {
            binding: binding.map(|checkout_binding| AcpChatBinding {
                origin_workspace_uid: "00000000-0000-4000-8000-000000000001".into(),
                agent: "codex".into(),
                checkout_binding: Some(checkout_binding),
            }),
            recipient: AgentDeliveryRecipient {
                session_uid: uid.into(),
                agent_chat_id: format!("acp-{uid}"),
                workspace: "Alias".into(),
                cwd: "/canonical/checkout".into(),
                claude_session_id: provider.map(str::to_owned),
            },
        }
    }

    #[test]
    fn acp_batch_distinguishes_absence_pending_checkout_and_identity_conflict() {
        use AcpRegistrationCheck::*;
        let workspaces: Vec<WorkspaceConfig> = serde_json::from_value(serde_json::json!([
            {"name":"Alias", "abbrev":"A", "color":"blue", "dir":"/alias",
             "workspace_uid":"00000000-0000-4000-8000-000000000001", "tabs":[
                {"dir":"/alias", "tab_kind":"agent", "session_uid":"aliased",
                 "catalog_tab_id":"00000000-0000-4000-8000-000000000002",
                 "agent_config":{"backend":"acp","agent":"codex","model":"fixture"}},
                {"dir":"/alias", "session_uid":"conflict"},
                {"dir":"/alias", "tab_kind":"agent", "session_uid":"waiting-one",
                 "catalog_tab_id":"00000000-0000-4000-8000-000000000003",
                 "agent_config":{"backend":"acp","agent":"codex","model":"fixture"}},
                {"dir":"/alias", "tab_kind":"agent", "session_uid":"waiting-two",
                 "catalog_tab_id":"00000000-0000-4000-8000-000000000004",
                 "agent_config":{"backend":"acp","agent":"codex","model":"fixture"}}
            ]}
        ]))
        .unwrap();
        let bound = |id| {
            Some(CheckoutBinding::CatalogTabId(format!(
                "00000000-0000-4000-8000-00000000000{id}"
            )))
        };
        let registrations = [
            acp_registration("aliased", bound(2), None),
            acp_registration("no-tab", Some(CheckoutBinding::NoTab(true)), None),
            acp_registration("conflict", None, None),
            acp_registration("waiting-one", bound(3), Some("same-provider")),
            acp_registration("waiting-two", bound(4), Some("same-provider")),
        ];
        let passes_before = ACP_TAB_INDEX_PASSES.with(|passes| passes.get());
        let index = SavedAcpTabs::new(&workspaces);
        let checks = check_acp_registrations(
            &index,
            &registrations,
            |_| true,
            |_, tab, _| tab.map_or(Ok(()), |_| Err(AwaitingCheckout)),
        );
        assert!(matches!(
            checks.as_slice(),
            [
                AwaitingCheckout,
                Absent(0),
                Conflict(_),
                Conflict(_),
                Conflict(_)
            ]
        ));
        assert_eq!(
            ACP_TAB_INDEX_PASSES.with(|passes| passes.get()),
            passes_before + 1
        );
        let checks =
            check_acp_registrations(&index, &registrations[..1], |_| true, |_, _, _| Ok(()));
        assert!(matches!(checks.as_slice(), [Saved((0, 0))]));
    }

    fn remote() -> RemoteAgentConfig {
        serde_json::from_value(serde_json::json!({"id":"mini","name":"Mac Mini","endpoint":"http://127.0.0.1:1","auth":{"type":"token","token_ref":"fixture"}})).unwrap()
    }
    fn host() -> AgentWorkspace {
        AgentWorkspace {
            workspace_uid: Some("39000000-0000-4000-8000-000000000001".into()),
            name: "Garden".into(),
            dir: "/host/work".into(),
            repos: vec!["/host/repo".into()],
            color: "Blue".into(),
            agent_enabled: true,
        }
    }
    fn legacy_view(workspace_id: &str, open: bool) -> serde_json::Value {
        serde_json::json!({
            "remote_id": "mini", "workspace_id": workspace_id, "root": "/host/work",
            "name": workspace_id, "open": open, "selected": false
        })
    }

    #[test]
    fn unmatched_legacy_entries_only_warn_when_open_and_keep_refreshing() {
        let client = Fake {
            checkout_error: Some(rpc_failed(
                "resolve host workspace",
                tonic::Status::permission_denied("checkout was rejected"),
            )),
            ..Fake::default()
        };
        let good = host();
        let mut duplicate = host();
        duplicate.name = "Duplicate".into();
        let mut no_uid = host();
        no_uid.name = "No UID".into();
        no_uid.workspace_uid = None;
        let catalog = [good.clone(), duplicate.clone(), duplicate, no_uid];
        for open in [false, true] {
            let mut malformed = legacy_view("Invalid", open);
            malformed["open"] = serde_json::json!("fixture content must stay out of the log");
            let entries = [
                legacy_view("/refused", open),
                legacy_view("Missing", open),
                legacy_view("Duplicate", open),
                legacy_view("No UID", open),
                serde_json::Value::Null,
                malformed,
                legacy_view(&good.name, false),
            ];
            let mut file = WorkspacesFile::default();
            let saved = serde_json::json!(entries);
            file.extra.insert("legacy_host_views".into(), saved.clone());
            let (resolved, notices) =
                resolve_legacy_views(&file, &client, &remote(), &catalog).unwrap();
            let [(row, view)] = resolved.as_slice() else {
                panic!("expected the good entry to resolve");
            };
            assert_eq!(row.workspace_uid, good.workspace_uid);
            assert!(!view.open);
            assert_eq!(file.extra["legacy_host_views"], saved);
            if open {
                assert_eq!(
                    notices,
                    ["/refused", "Missing", "Duplicate", "No UID"]
                        .map(|name| format!("{name} needs a workspace on Mac Mini"))
                );
            } else {
                assert!(notices.is_empty());
            }
        }
    }

    #[test]
    fn legacy_workspace_timeout_and_disconnect_reach_retry() {
        for status in [
            tonic::Status::unavailable("fixture host offline"),
            tonic::Status::deadline_exceeded("fixture timed out"),
            tonic::Status::cancelled("Timeout expired"),
        ] {
            let error = rpc_failed("resolve host workspace", status);
            let expected = error.to_string();
            let client = Fake {
                checkout_error: Some(error),
                ..Fake::default()
            };
            let mut file = WorkspacesFile::default();
            file.extra.insert(
                "legacy_host_views".into(),
                serde_json::json!([legacy_view("/host/work", false)]),
            );
            assert_eq!(
                resolve_legacy_views(&file, &client, &remote(), &[]).err(),
                Some(expected)
            );
        }
    }

    fn chat() -> RunningClaudeChat {
        RunningClaudeChat {
            chat_id: "chat-handle".into(),
            claude_session_id: "claude-id".into(),
            cwd: "/host/repo".into(),
            state: gitterm_core::remote::client::RunningClaudeChatState::Idle,
            created_unix_secs: 0,
            last_activity_unix_secs: 0,
            attached_clients: 0,
            workspace: "Garden".into(),
            session_uid: "10000000-0000-4000-8000-000000000001".into(),
        }
    }
    fn poll(w: &mut WorkspaceConfig, chats: &[RunningClaudeChat]) {
        let active = chats.iter().map(|c| key(c).to_owned()).collect();
        let clearable = suppression_ids(w);
        reconcile(w, chats, &active, &clearable, None);
    }
    #[test]
    fn close_warning_matches_parent_machine_and_nonterminal_workers() {
        use gitterm_core::remote::protocol::v6::WorkerSummary;
        let remote = remote();
        let mut state = State::default();
        for status in [
            "requested",
            "running",
            "blocked",
            "interrupted",
            "completed",
            "failed",
            "cancelled",
        ] {
            state.workers.insert(
                worker_key(&remote, "Garden"),
                WorkerRows::from_rows(vec![WorkerSummary {
                    parent_session_uid: "parent".into(),
                    delegation_status: status.into(),
                    ..Default::default()
                }]),
            );
            assert_eq!(
                state.chat_is_working(&remote, "Garden", "parent"),
                !matches!(status, "completed" | "failed" | "cancelled")
            );
            assert!(!state.chat_is_working(&remote, "Garden", "another-parent"));
            assert!(state.chat_is_working(&remote, "Other", "parent"));
            let mut different = remote.clone();
            different.endpoint = "http://different.invalid:1".into();
            assert!(state.chat_is_working(&different, "Garden", "parent"));
        }
    }

    #[test]
    fn failed_or_unknown_worker_poll_keeps_close_warning() {
        use gitterm_core::remote::protocol::v6::WorkerSummary;
        let remote = remote();
        let mut state = State::default();
        assert!(state.chat_is_working(&remote, "Garden", "parent"));
        let key = worker_key(&remote, "Garden");
        state.workers.insert(
            key.clone(),
            WorkerRows::from_rows(vec![WorkerSummary {
                parent_session_uid: "parent".into(),
                delegation_status: "running".into(),
                ..Default::default()
            }]),
        );
        state.worker_errors.insert(key.clone());
        assert!(state.chat_is_working(&remote, "Garden", "parent"));
        assert_eq!(state.workers[&key].read()["0"].delegation_status, "running");
        state.workers.insert(key.clone(), WorkerRows::default());
        assert!(state.chat_is_working(&remote, "Garden", "parent"));
        state.worker_errors.remove(&key);
        assert!(!state.chat_is_working(&remote, "Garden", "parent"));
    }

    #[test]
    fn ordinary_stop_snapshot_keeps_tabs_on_host_and_peer() {
        for _ in ["stop_chat", "workspace_stop"] {
            let mut host: WorkspaceConfig = serde_json::from_value(serde_json::json!({
                "name":"Garden", "abbrev":"G", "color":"blue", "dir":"/fixture/project",
                "tabs":[{"dir":"/fixture/project", "tab_kind":"agent", "agent_local":true,
                    "session_uid":chat().session_uid, "chat_session_id":chat().claude_session_id}]
            }))
            .unwrap();
            let mut peer = host.clone();
            peer.extra.insert(MIRROR.into(), "Garden".into());
            // Ordinary Shutdown returns no closed UIDs. Missing running chats mark
            // peer tabs ended, while only explicit close tombstones remove tabs.
            remove_closed_tabs(&mut host, &[]);
            remove_closed_tabs(&mut peer, &[]);
            poll(&mut peer, &[]);
            assert_eq!(host.tabs.len(), 1);
            assert_eq!(peer.tabs.len(), 1);
            remove_closed_tabs(&mut host, &[chat().session_uid.clone()]);
            remove_closed_tabs(&mut peer, &[chat().session_uid]);
            assert!(host.tabs.is_empty() && peer.tabs.is_empty());
        }
    }

    #[test]
    fn opened_remote_workspace_stays_visible_after_deselection() {
        use crate::workspace_config::IcedCatalog;
        use gitterm_core::workspace::{SelectionEvent, SelectionState, WorkspaceFact};

        for mirrored in [true, false] {
            let mut file = WorkspacesFile::default();
            file.workspaces.push(
                serde_json::from_value(serde_json::json!({
                    "name":"Local", "abbrev":"L", "dir":"/fixture/local",
                    "color":"blue", "tabs":[]
                }))
                .unwrap(),
            );
            if mirrored {
                open_mirror(&mut file, &remote(), &host()).unwrap();
            } else {
                file.open_remote_folder("mini", "Example Mac", "/fixture/project", true, 0, &[])
                    .unwrap();
            }
            // Neither route needs a running chat to keep an explicitly opened
            // workspace visible. Selection must not change catalog membership.
            file.workspaces[1].tabs.clear();
            let catalog = IcedCatalog::from_document(Path::new("/fixture"), file);
            let roster = [
                WorkspaceFact {
                    id: 1,
                    parked: false,
                },
                WorkspaceFact {
                    id: 2,
                    parked: false,
                },
            ];
            let mut selection = SelectionState::default();
            let mut selected_position = None;
            for id in [2, 1] {
                selection.reduce(
                    SelectionEvent::Select(Some(id)),
                    &roster,
                    false,
                    std::time::Instant::now(),
                );
                assert_eq!(catalog.workspaces().len(), 2);
                assert!(catalog.workspaces()[1].active);
                let visible = catalog.visible_order(selection.active().map(WorkspaceId::fixture));
                let position = visible.iter().position(|&id| id == WorkspaceId::fixture(2)).unwrap_or_else(|| {
                    panic!("opened remote workspace left the bar: mirrored={mirrored}, selected={id}")
                });
                assert_eq!(
                    *selected_position.get_or_insert(position),
                    position,
                    "remote chip moved after selection: mirrored={mirrored}, selected={id}"
                );
            }
        }
    }

    // Real open routes, no chats or live connections. Indices after catalog
    // normalization: two local folders, mirror, picker, legacy SSH.
    fn remote_bar_document() -> WorkspacesFile {
        let mut file: WorkspacesFile = serde_json::from_value(serde_json::json!({
            "active_workspace":0, "collapsed_repo_groups":["local"],
            "workspaces":[
                {"name":"Local", "abbrev":"L", "dir":"/fixture/local", "color":"blue", "tabs":[]},
                {"name":"Other folder", "abbrev":"O", "dir":"/fixture/other", "color":"green", "tabs":[]}
            ]
        })).unwrap();
        open_mirror(&mut file, &remote(), &host()).unwrap();
        file.open_remote_folder("mini", "Example Mac", "/fixture/project", true, 0, &[])
            .unwrap();
        file.workspaces[2].tabs.clear();
        file.workspaces[3].tabs.clear();
        file.workspaces.push(serde_json::from_value(serde_json::json!({
            "name":"SSH folder", "abbrev":"S", "dir":"/fixture/ssh", "color":"pink", "tabs":[],
            "remote_session":{"label":"fixture", "host_name":"Example", "ssh_target":"fixture.invalid",
                "identity_file":"/fixture/key", "tmux_path":"tmux", "session_name":"fixture", "remote_dir":"/fixture/ssh", "shell_command":"sh"}
        })).unwrap());
        file.active_workspace = 0;
        file
    }

    fn remote_bar_fixture(
        cx: &mut gpui::TestAppContext,
    ) -> (
        tempfile::TempDir,
        gpui::Entity<crate::Shell>,
        &mut gpui::VisualTestContext,
    ) {
        crate::h2_tests::fixture_with(cx, false, |file| {
            *file = serde_json::to_value(remote_bar_document()).unwrap();
        })
    }

    #[gpui::test]
    fn remote_bar_chrome_projection_retains_both_kinds(cx: &mut gpui::TestAppContext) {
        let _cleanup = crate::test_app::Cleanup::new(cx);
        let (_root, shell, cx) = remote_bar_fixture(cx);
        shell.read_with(cx, |shell, cx| {
            let chrome = shell.chrome_workspaces(cx);
            for index in [2, 3] {
                assert!(chrome[index].placement.host_mirror, "remote index {index}");
            }
        });
    }

    #[gpui::test]
    fn remote_bar_items_keep_remote_news_out_of_hidden_menu(cx: &mut gpui::TestAppContext) {
        let _cleanup = crate::test_app::Cleanup::new(cx);
        let (_root, shell, cx) = remote_bar_fixture(cx);
        shell.read_with(cx, |shell, cx| {
            let mut input = shell.bar_input(cx);
            assert_eq!(input.active, Some(WorkspaceId::fixture(1)));
            // Give only the picker news: false must mean it is on the bar,
            // rather than simply having no attention to hide.
            input.workspaces[3].pr_news = Some(crate::workspace_bar::News {
                label: "Fixture news".into(),
                color: 0,
            });
            assert!(!input.hidden_news());
            for index in [2, 3] {
                assert!(
                    input
                        .items()
                        .contains(&crate::workspace_bar::Item::Workspace(index))
                );
            }
        });
    }

    #[gpui::test]
    fn remote_bar_mixed_catalog_chrome_slide_and_shortcut_order_agree(
        cx: &mut gpui::TestAppContext,
    ) {
        let _cleanup = crate::test_app::Cleanup::new(cx);
        let (_root, shell, cx) = remote_bar_fixture(cx);
        shell.update(cx, |shell, cx| {
            shell.owner.update(cx, |owner, _| {
                for id in [2, 4, 1, 3, 5] {
                    owner.resumed_workspace_order(WorkspaceId::fixture(id));
                }
            });
        });
        shell.read_with(cx, |shell, cx| {
            let input = shell.bar_input(cx);
            let catalog = shell.owner.read(cx).iced_catalog().unwrap();
            let expected = vec![3, 2, 0];
            assert_eq!(
                catalog.visible_order(input.active),
                expected
                    .iter()
                    .map(|&index| WorkspaceId::fixture(index as u64 + 1))
                    .collect::<Vec<_>>()
            );
            let chrome_order: Vec<_> = gitterm_core::workspace::visible_order(&input.layout())
                .iter()
                .map(|&i| input.workspaces[i].id.token() as usize - 1)
                .collect();
            assert_eq!(chrome_order, expected);
            let chips: Vec<_> = input
                .workspaces
                .iter()
                .map(|w| w.placement.clone())
                .collect();
            let active = input
                .workspaces
                .iter()
                .position(|w| Some(w.id) == input.active)
                .unwrap();
            let slide: Vec<_> =
                gitterm_core::workspace::slide_order(&chips, active, None, input.repos_on_bar)
                    .iter()
                    .map(|&i| input.workspaces[i].id.token() as usize - 1)
                    .collect();
            assert_eq!(slide, expected);
            assert_eq!(shell.visible_workspace_indices(cx), expected);
            let dots: Vec<_> = shell
                .spine_input(cx)
                .dots(crate::workspace_bar::Colors::new(true))
                .iter()
                .map(|dot| dot.workspace.token() as usize - 1)
                .collect();
            assert_eq!(dots, expected);
        });
        // Ctrl+digit uses the same visible slots, even after selection changes.
        for (slot, id) in [(0, WorkspaceId::fixture(4)), (1, WorkspaceId::fixture(3))] {
            shell.update_in(cx, |shell, window, cx| {
                shell.select_workspace(slot, window, cx);
                assert_eq!(shell.active_workspace(cx), Some(id));
            });
        }
    }

    #[gpui::test]
    fn remote_bar_ssh_and_collapsed_local_folder_still_hide(cx: &mut gpui::TestAppContext) {
        let _cleanup = crate::test_app::Cleanup::new(cx);
        let (_root, shell, cx) = remote_bar_fixture(cx);
        shell.read_with(cx, |shell, cx| {
            let input = shell.bar_input(cx);
            let catalog = shell.owner.read(cx).iced_catalog().unwrap();
            assert!(!input.repos_on_bar);
            for index in [1, 4] {
                assert!(!input.workspaces[index].placement.host_mirror);
                assert!(input.layout().hidden.contains(&index));
                assert!(
                    !input
                        .items()
                        .contains(&crate::workspace_bar::Item::Workspace(index))
                );
                assert!(
                    !catalog
                        .visible_order(input.active)
                        .contains(&input.workspaces[index].id)
                );
                assert!(
                    catalog
                        .visible_order(Some(input.workspaces[index].id))
                        .contains(&input.workspaces[index].id)
                );
            }
        });
    }

    #[gpui::test]
    fn remote_bar_park_unpark_and_close_both_kinds(cx: &mut gpui::TestAppContext) {
        use gitterm_core::park::{Intent, Mode};
        let _cleanup = crate::test_app::Cleanup::new(cx);
        let mut document = remote_bar_document();
        let picker = &mut document.workspaces[3];
        let uid = "39000000-0000-4000-8000-000000000002";
        picker
            .extra
            .insert("agent_workspace_uid".into(), uid.into());
        picker.workspace_uid = Some(uid.into());
        if let Some(WorkspaceLocationConfig::RemoteAgent { workspace_id, .. }) =
            &mut picker.location
        {
            *workspace_id = uid.into();
        }
        let views = document.workspaces[2..4].to_vec();
        let (root, shell, cx) = crate::h2_tests::fixture_with(cx, false, |file| {
            *file = serde_json::to_value(document).unwrap();
        });
        let source = root.path().join("iced");
        let historical = std::fs::read(source.join("workspaces.json")).unwrap();
        let (_agent, desktop) =
            crate::chat::agent_fixture::AgentFixture::desktop(root.path(), &source);
        desktop
            .edit_runtime_workspaces(move |file| {
                file.workspaces.extend(views);
                Ok(())
            })
            .wait()
            .unwrap();
        cx.update(|_, cx| {
            cx.set_global(LiveWorkspaces(desktop.clone()));
            shell.update(cx, |shell, _| {
                shell.set_remote_client(std::sync::Arc::new(Fake::default()))
            });
        });
        for id in [WorkspaceId::fixture(3), WorkspaceId::fixture(4)] {
            let target = shell.read_with(cx, |s, cx| s.workspace(id).park_target(cx));
            shell.update_in(cx, |s, window, cx| {
                s.park_workspace(&target, Mode::KeepRunning, window, cx)
            });
            settle(cx, |cx| {
                shell.read_with(cx, |s, cx| !s.owner.read(cx).workspace_save_pending)
            });
            let key = shell.read_with(cx, |s, cx| {
                let input = s.bar_input(cx);
                let index = input.workspaces.iter().position(|w| w.id == id).unwrap();
                let catalog = s.owner.read(cx).iced_catalog().unwrap();
                assert!(!catalog.visible_order(input.active).contains(&id));
                assert!(
                    !input
                        .layout()
                        .sections
                        .iter()
                        .any(|section| section.workspaces.contains(&index))
                );
                let chips: Vec<_> = input
                    .workspaces
                    .iter()
                    .map(|w| w.placement.clone())
                    .collect();
                // Even pinning the parked workspace as a slide's previous panel
                // cannot bring it back.
                assert!(
                    !gitterm_core::workspace::slide_order(
                        &chips,
                        0,
                        Some(index),
                        input.repos_on_bar
                    )
                    .contains(&index)
                );
                s.workspace(id).park_key(cx)
            });
            let name = key.name.clone();
            shell.update_in(cx, |s, window, cx| {
                s.park_intent(None, Intent::Resume(key), window, cx)
            });
            settle(cx, |cx| {
                shell.read_with(cx, |s, cx| !s.owner.read(cx).workspace_save_pending)
            });
            shell.update_in(cx, |s, window, cx| {
                s.select_workspace_id(WorkspaceId::fixture(1), window, cx)
            });
            shell.read_with(cx, |s, cx| {
                let input = s.bar_input(cx);
                assert!(
                    s.owner
                        .read(cx)
                        .iced_catalog()
                        .unwrap()
                        .visible_order(input.active)
                        .contains(&id)
                );
                assert!(
                    input
                        .items()
                        .contains(&crate::workspace_bar::Item::Workspace(
                            id.token() as usize - 1
                        ))
                );
            });
            let target = shell.read_with(cx, |s, cx| s.workspace(id).park_target(cx));
            shell.update_in(cx, |s, window, cx| {
                s.park_intent(Some(&target), Intent::Close(target.uid), window, cx)
            });
            settle(cx, |cx| {
                shell.read_with(cx, |s, cx| !s.owner.read(cx).workspace_save_pending)
            });
            shell.read_with(cx, |s, cx| {
                let input = s.bar_input(cx);
                assert!(
                    !s.owner
                        .read(cx)
                        .iced_catalog()
                        .unwrap()
                        .visible_order(input.active)
                        .contains(&id)
                );
                assert!(
                    !input
                        .items()
                        .contains(&crate::workspace_bar::Item::Workspace(
                            id.token() as usize - 1
                        ))
                );
            });
            let file = desktop.committed_workspaces().wait().unwrap();
            assert_eq!(
                std::fs::read(source.join("workspaces.json")).unwrap(),
                historical
            );
            let closed = file.workspaces.iter().find(|w| w.name == name).unwrap();
            assert!(!closed.active);
            assert!(closed.done_at.is_some());
            let reloaded = crate::workspace_config::IcedCatalog::from_document(&source, file);
            assert!(!reloaded.workspaces().iter().any(|w| w.name == name));
            assert!(reloaded.closed().iter().any(|w| w.name == name));
        }
        desktop.drain().wait().unwrap();
        drop(_cleanup);
    }

    #[test]
    fn explicit_mirror_and_tab_suppression_survive_restart_and_find_reopen() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("workspaces.json");
        let store = gitterm_core::desktop_store::DesktopStore::open(root.path()).unwrap();
        let i = store
            .transact_workspaces(|file| {
                assert!(file.workspaces.is_empty());
                let i = open_mirror(file, &remote(), &host())?;
                poll(&mut file.workspaces[i], &[chat()]);
                Ok(i)
            })
            .wait()
            .unwrap();
        let mut file: WorkspacesFile =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(file.workspaces[i].name, "Garden · Mac Mini");
        assert_eq!(file.workspaces[i].tabs.len(), 1);
        store
            .transact_workspaces(move |file| {
                let w = &mut file.workspaces[i];
                let removed = w.tabs.remove(0);
                suppress(w, &removed);
                Ok(())
            })
            .wait()
            .unwrap();
        drop(store);
        let store = gitterm_core::desktop_store::DesktopStore::open(root.path()).unwrap();
        store
            .transact_workspaces(move |file| {
                poll(&mut file.workspaces[i], &[chat()]);
                assert!(file.workspaces[i].tabs.is_empty());
                Ok(())
            })
            .wait()
            .unwrap();
        file = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(suppression_ids(&file.workspaces[i]), [chat().session_uid]);
        store
            .transact_workspaces(move |file| {
                let w = &mut file.workspaces[i];
                let active = [key(&chat()).to_owned()].into_iter().collect();
                reconcile(w, &[chat()], &active, &[], Some(key(&chat())));
                assert!(suppression_ids(w).is_empty());
                assert_eq!(w.tabs.len(), 1);
                Ok(())
            })
            .wait()
            .unwrap();
    }
    #[test]
    fn stale_poll_cannot_clear_a_new_close_and_ended_poll_does() {
        let mut file = WorkspacesFile::default();
        let i = open_mirror(&mut file, &remote(), &host()).unwrap();
        let w = &mut file.workspaces[i];
        poll(w, &[chat()]);
        let removed = w.tabs.remove(0);
        suppress(w, &removed);
        reconcile(w, &[], &HashSet::new(), &[], None);
        assert!(!suppression_ids(w).is_empty());
        poll(w, &[]);
        assert!(suppression_ids(w).is_empty());
        // An active chat without a workspace stays suppressed after its last tab closes.
        w.extra.remove(MIRROR);
        w.extra.insert(DETACH.into(), true.into());
        suppress(w, &removed);
        let clearable = suppression_ids(w);
        reconcile(
            w,
            &[],
            &[key(&chat()).to_owned()].into_iter().collect(),
            &clearable,
            None,
        );
        assert!(!suppression_ids(w).is_empty());
    }
    #[test]
    fn mirrors_keep_host_and_workspace_uid_across_renames_and_reject_duplicates() {
        let mut file = WorkspacesFile::default();
        let i = open_mirror(&mut file, &remote(), &host()).unwrap();
        let mut renamed = host();
        renamed.name = "Renamed".into();
        assert_eq!(i, open_mirror(&mut file, &remote(), &renamed).unwrap());
        let mut other = host();
        other.name = "other".into();
        other.workspace_uid = Some("39000000-0000-4000-8000-000000000002".into());
        let j = open_mirror(&mut file, &remote(), &other).unwrap();
        assert_ne!(i, j);
        let mut machine = remote();
        machine.id = "second".into();
        assert_ne!(i, open_mirror(&mut file, &machine, &host()).unwrap());
        assert!(
            unique(&[host(), host()], "Garden")
                .unwrap_err()
                .contains("Duplicate")
        );
        assert_eq!(i, open_mirror(&mut file, &remote(), &host()).unwrap());
    }
    #[test]
    fn host_adoption_merges_unmounted_saved_tabs_regardless_of_legacy_flag() {
        let mut file: WorkspacesFile=serde_json::from_value(serde_json::json!({"active_workspace":0,"workspaces":[{"name":"Garden","abbrev":"A","dir":"/host/work","color":"blue","tabs":[],"run_chats_in_agent":true}]})).unwrap();
        let recipient = gitterm_core::tasks::AgentDeliveryRecipient {
            session_uid: chat().session_uid,
            agent_chat_id: chat().chat_id,
            workspace: "Garden".into(),
            cwd: "/host/repo".into(),
            claude_session_id: None,
        };
        adopt(&mut file, &recipient).unwrap();
        adopt(&mut file, &recipient).unwrap();
        assert_eq!(file.workspaces[0].tabs.len(), 1);
        assert!(crate::local_agent::is_agent_tab(
            &file.workspaces[0].tabs[0]
        ));
        file.workspaces[0]
            .extra
            .insert("run_chats_in_agent".into(), false.into());
        let mut ready = recipient.clone();
        ready.claude_session_id = Some("confirmed".into());
        adopt(&mut file, &ready).unwrap();
        assert_eq!(
            file.workspaces[0].tabs[0].chat_session_id.as_deref(),
            Some("confirmed")
        );
        let mut new = recipient;
        new.session_uid = "new".into();
        new.agent_chat_id = "new".into();
        assert_eq!(adopt(&mut file, &new).unwrap(), Some(0));
        assert_eq!(file.workspaces[0].tabs.len(), 2);
    }
    #[test]
    fn acp_registration_requires_its_exact_pin_or_complete_legacy_evidence() {
        use AcpRegistrationCheck::*;
        let mut workspaces: Vec<WorkspaceConfig> = serde_json::from_value(serde_json::json!([
            {"name":"Moved", "abbrev":"B", "color":"blue", "dir":"/canonical/checkout",
             "workspace_uid":"00000000-0000-4000-8000-000000000009", "tabs":[
                {"dir":"/canonical/checkout", "tab_kind":"agent", "session_uid":"moved",
                 "catalog_tab_id":"00000000-0000-4000-8000-000000000002",
                 "acp_owner_workspace_uid":"00000000-0000-4000-8000-000000000001",
                 "agent_config":{"backend":"acp","agent":"codex","model":"fixture"}}
            ]}
        ]))
        .unwrap();
        let mut registration = acp_registration(
            "moved",
            Some(CheckoutBinding::CatalogTabId(
                "00000000-0000-4000-8000-000000000003".into(),
            )),
            Some("provider"),
        );
        assert!(matches!(
            SavedAcpTabs::new(&workspaces).registration_position(&registration),
            Conflict(_)
        ));
        registration.binding = None;
        assert!(matches!(
            SavedAcpTabs::new(&workspaces).registration_position(&registration),
            Unavailable(_)
        ));

        // A legacy event can recognize a complete moved tab but cannot fill in
        // the missing proof on the incomplete replacement above.
        let tab = &mut workspaces[0].tabs[0];
        tab.extra
            .insert(crate::local_agent::CHAT_ID.into(), "acp-moved".into());
        tab.chat_session_id = Some("provider".into());
        assert!(matches!(
            SavedAcpTabs::new(&workspaces).registration_position(&registration),
            Saved((0, 0))
        ));
        workspaces[0].tabs[0]
            .extra
            .remove(crate::chat::ACP_OWNER_WORKSPACE_UID);
        assert!(matches!(
            SavedAcpTabs::new(&workspaces).registration_position(&registration),
            Saved((0, 0))
        ));
        // A malformed model on a bottom terminal still claims this provider.
        workspaces[0].bottom_terminals.push(
            serde_json::from_value(serde_json::json!({
                "dir":"/canonical/checkout", "chat_session_id":"provider",
                "agent_config":{"backend":"acp", "agent":"codex", "model":{"malformed":true}}
            }))
            .unwrap(),
        );
        assert!(matches!(
            SavedAcpTabs::new(&workspaces).registration_position(&registration),
            Conflict(_)
        ));
    }

    #[derive(Default)]
    struct Fake {
        catalog: Option<Vec<AgentWorkspace>>,
        checkout_error: Option<RemoteAgentClientError>,
        tab_requests: Option<std::sync::atomic::AtomicUsize>,
        summary_requests: std::sync::Mutex<Vec<Vec<String>>>,
        summary_gate: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        summary_response: Option<
            Result<Vec<gitterm_core::remote::protocol::v6::WorkspaceWorkerSummaries>, String>,
        >,
        observations: std::sync::Mutex<Option<Vec<RunningClaudeChat>>>,
        adoption_requests: std::sync::atomic::AtomicUsize,
        adoption_gate: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        adoption_error: std::sync::Mutex<Option<String>>,
        adoption_closed: std::sync::Mutex<Vec<String>>,
        stops: std::sync::Mutex<
            Vec<tokio::sync::mpsc::UnboundedReceiver<gitterm_core::chat::types::HarnessCommand>>,
        >,
        keep: std::sync::Mutex<
            Vec<tokio::sync::mpsc::UnboundedSender<gitterm_core::chat::types::HarnessEvent>>,
        >,
    }
    impl crate::remote_client::RemoteClient for Fake {
        fn resolve_workspace_checkout(
            &self,
            remote: &RemoteAgentConfig,
            cwd: &Path,
        ) -> Result<String, RemoteAgentClientError> {
            if let Some(error) = self.checkout_error.clone() {
                return Err(error);
            }
            let rows = self
                .list_workspaces(remote)
                .map_err(RemoteAgentClientError::new)?;
            workspace_containing(&rows, cwd, &remote.name)
                .map(|row| host_workspace_key(row).to_owned())
                .map_err(RemoteAgentClientError::new)
        }

        fn admit_workspace_checkout(
            &self,
            remote: &RemoteAgentConfig,
            uid: &str,
            cwd: &Path,
        ) -> Result<(), String> {
            let rows = self.list_workspaces(remote)?;
            let row = unique(&rows, uid)?;
            std::iter::once(&row.dir)
                .chain(&row.repos)
                .any(|root| cwd.starts_with(root))
                .then_some(())
                .ok_or_else(|| format!("Checkout is outside workspace {uid}"))
        }

        fn list_worker_summaries(
            &self,
            _: &RemoteAgentConfig,
            workspace: String,
        ) -> Result<Vec<gitterm_core::remote::protocol::v6::WorkerSummary>, String> {
            self.summary_requests.lock().unwrap().push(vec![workspace]);
            Ok(vec![])
        }

        fn list_worker_summaries_batch(
            &self,
            _: &RemoteAgentConfig,
            workspaces: Vec<String>,
        ) -> Result<Vec<gitterm_core::remote::protocol::v6::WorkspaceWorkerSummaries>, String>
        {
            self.summary_requests
                .lock()
                .unwrap()
                .push(workspaces.clone());
            if let Some(gate) = self.summary_gate.lock().unwrap().take() {
                _ = gate.recv_timeout(Duration::from_secs(5));
            }
            if let Some(response) = &self.summary_response {
                return response.clone();
            }
            Ok(workspaces
                .into_iter()
                .map(
                    |workspace| gitterm_core::remote::protocol::v6::WorkspaceWorkerSummaries {
                        workspace,
                        workers: vec![],
                    },
                )
                .collect())
        }

        fn handshake(
            &self,
            _: &RemoteAgentConfig,
        ) -> Result<gitterm_core::remote::client::RemoteAgentHandshake, String> {
            Ok(gitterm_core::remote::client::RemoteAgentHandshake {
                owns_tasks: false,
                task_host_error: String::new(),
                remote_id: "mini".into(),
                endpoint: "http://127.0.0.1:1".into(),
                agent_name: "mini".into(),
                agent_version: "fixture".into(),
                protocol_version: 1,
                capabilities: vec![
                    "workspaces".into(),
                    "claude_chat".into(),
                    "remote_tools_start".into(),
                ],
                home_dir: "/host".into(),
            })
        }
        fn source_status(
            &self,
            spec: &crate::remote_client::source::Spec,
        ) -> Result<gitterm_core::content::source::SourceGitStatus, String> {
            assert!(spec.root.starts_with("/host/"));
            Ok(gitterm_core::content::source::SourceGitStatus {
                root: gitterm_core::remote::source::SourcePath::Remote(spec.root.clone()),
                is_git_repo: true,
                repo_name: "host-repo".into(),
                branch_name: "host-branch".into(),
                staged: vec![],
                unstaged: vec![],
                untracked: vec![],
            })
        }
        fn list_workspaces(&self, _: &RemoteAgentConfig) -> Result<Vec<AgentWorkspace>, String> {
            Ok(self.catalog.clone().unwrap_or_else(|| vec![host()]))
        }
        fn workspace_tabs(
            &self,
            _: &RemoteAgentConfig,
            _: Vec<String>,
        ) -> Result<Vec<gitterm_core::remote::catalog::DesktopTabs>, String> {
            use std::sync::atomic::Ordering::SeqCst;
            match &self.tab_requests {
                Some(attempts) if attempts.fetch_add(1, SeqCst) > 0 => Ok(vec![]),
                _ => Err("fixture tab read failed".into()),
            }
        }
        fn overview_running_chats(
            &self,
            _: &RemoteAgentConfig,
        ) -> Result<Vec<RunningClaudeChat>, String> {
            Ok(self
                .observations
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| vec![chat()]))
        }
        fn live_chats_for_adoption(
            &self,
            remote: &RemoteAgentConfig,
        ) -> crate::remote_client::RemoteRead<crate::remote_client::AdoptionSnapshot> {
            self.adoption_requests
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let gate = self.adoption_gate.lock().unwrap().take();
            let error = self.adoption_error.lock().unwrap().take();
            let chats = self.overview_running_chats(remote);
            let closed = self.adoption_closed.lock().unwrap().clone();
            Box::pin(async move {
                if let Some(gate) = gate {
                    gate.await.map_err(|error| error.to_string())?;
                }
                if let Some(error) = error {
                    return Err(error);
                }
                Ok((chats?, closed))
            })
        }
        fn activation_workers(
            &self,
            _: &RemoteAgentConfig,
            uid: String,
        ) -> crate::remote_client::RemoteRead<Vec<WorkerSummary>> {
            let workspace = uid.strip_prefix("legacy:").unwrap_or(&uid).to_owned();
            self.summary_requests.lock().unwrap().push(vec![workspace]);
            let gate = self.summary_gate.lock().unwrap().take();
            let response = self.summary_response.clone().unwrap_or_else(|| Ok(vec![]));
            Box::pin(async move {
                if let Some(gate) = gate {
                    tokio::task::spawn_blocking(move || gate.recv_timeout(Duration::from_secs(5)))
                        .await
                        .map_err(|error| error.to_string())?
                        .map_err(|error| error.to_string())?;
                }
                response.map(|groups| groups.into_iter().flat_map(|group| group.workers).collect())
            })
        }
        fn running_chats(
            &self,
            _: &RemoteAgentConfig,
        ) -> Result<crate::remote_client::RunningChatList, String> {
            Ok(self
                .observations
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| vec![chat()]))
            .map(|chats| {
                chats
                    .into_iter()
                    .map(|c| (c.claude_session_id, c.chat_id))
                    .collect()
            })
        }
        fn chat_history(
            &self,
            _: &RemoteAgentConfig,
            _: &str,
        ) -> Result<Vec<gitterm_core::chat::state::AgentEvent>, String> {
            Ok(vec![])
        }
        fn local_chat_runtime(
            &self,
            r: &RemoteAgentConfig,
            c: gitterm_core::harness::claude::ClaudeSessionConfig,
            _: crate::local_agent::Start,
            a: Option<String>,
        ) -> Result<
            (
                gitterm_core::chat::runtime::Session,
                tokio::sync::mpsc::UnboundedReceiver<gitterm_core::chat::types::HarnessEvent>,
            ),
            String,
        > {
            self.chat_runtime(r, c, a.or_else(|| Some("resumed-handle".into())))
        }
        fn chat_runtime(
            &self,
            _: &RemoteAgentConfig,
            _: gitterm_core::harness::claude::ClaudeSessionConfig,
            a: Option<String>,
        ) -> Result<
            (
                gitterm_core::chat::runtime::Session,
                tokio::sync::mpsc::UnboundedReceiver<gitterm_core::chat::types::HarnessEvent>,
            ),
            String,
        > {
            assert!(a.is_some(), "discovered chats only attach");
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            self.stops.lock().unwrap().push(rx);
            let (et, er) = tokio::sync::mpsc::unbounded_channel();
            self.keep.lock().unwrap().push(et);
            Ok((
                gitterm_core::chat::runtime::Session::from_port(tx, false),
                er,
            ))
        }
        fn list_dir(
            &self,
            r: &RemoteAgentConfig,
            d: String,
        ) -> gitterm_core::remote::source::SourceDirListing {
            crate::remote_client::RemoteClient::list_dir(&crate::remote_client::Offline, r, d)
        }
        fn list_sessions(
            &self,
            h: &gitterm_core::remote::ssh_sessions::RemoteHostConfig,
        ) -> gitterm_core::remote::ssh_sessions::RemoteSessionsSnapshot {
            crate::remote_client::RemoteClient::list_sessions(&crate::remote_client::Offline, h)
        }
        fn list_phones(
            &self,
            _: &RemoteAgentConfig,
        ) -> Result<Vec<gitterm_core::remote::phone_panel::PairedPhoneInfo>, String> {
            Ok(vec![])
        }
    }
    fn settle(
        cx: &mut gpui::VisualTestContext,
        mut ready: impl FnMut(&mut gpui::VisualTestContext) -> bool,
    ) {
        let end = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            cx.run_until_parked();
            if ready(cx) {
                return;
            }
            assert!(std::time::Instant::now() < end, "mirror UI did not settle");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    #[gpui::test]
    fn fifty_open_mirrors_adoption_does_no_worker_poll(cx: &mut gpui::TestAppContext) {
        let _app = crate::test_app::Cleanup::new(cx);
        let active = 50;
        let capabilities = vec!["workspaces".into(), "worker_summaries_batch".into()];
        let mut file = WorkspacesFile::default();
        let catalog = (0..50)
            .map(|i| AgentWorkspace {
                workspace_uid: None,
                name: format!("Workspace {i}"),
                ..host()
            })
            .collect::<Vec<_>>();
        for (i, host) in catalog.iter().enumerate() {
            let index = open_mirror(&mut file, &remote(), host).unwrap();
            file.workspaces[index].active = i < active;
        }
        let (root, shell, cx) = crate::h2_tests::fixture_with(cx, false, |fixture| {
            fixture["remote_agents"] = serde_json::json!([remote()]);
            fixture["workspaces"] = serde_json::to_value(&file.workspaces).unwrap();
        });
        let state = root.path().join("iced");
        let store = gitterm_core::desktop_store::DesktopStore::open(&state).unwrap();
        let fake = std::sync::Arc::new(Fake {
            catalog: Some(catalog),
            observations: std::sync::Mutex::new(Some(vec![])),
            ..Default::default()
        });
        cx.update(|_, cx| {
            cx.set_global(LiveWorkspaces(store.clone()));
            crate::chat::policy::install_live(
                gitterm_core::preview::service::ServiceContext::production(
                    &state,
                    "summary-fixture",
                )
                .unwrap()
                .for_gpui_live(),
                cx,
            )
            .unwrap();
        });
        shell.update_in(cx, |s, window, cx| {
            s.set_remote_client(fake.clone());
            s.remote.connections.insert(
                "mini".into(),
                crate::remote_shell::Connection::Connected { capabilities },
            );
            s.sync_remote_view_streams(window, cx);
        });
        settle(cx, |cx| {
            shell.read_with(cx, |s, _| {
                s.remote
                    .mirrors
                    .chat_changes
                    .values()
                    .all(|changes| changes.idle())
            })
        });
        assert!(fake.summary_requests.lock().unwrap().is_empty());
        shell.update(cx, |s, _| {
            for i in 0..active {
                s.remote.mirrors.workers.insert(
                    worker_key(&remote(), &format!("Workspace {i}")),
                    WorkerRows::default(),
                );
            }
        });
        {
            let path = state.join("workspaces.json");
            let before = std::fs::read(&path).unwrap();
            let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
            let panes = shell.read_with(cx, |s, _| {
                s.workspaces
                    .iter()
                    .map(|w| w.panes.len())
                    .collect::<Vec<_>>()
            });
            let owner = shell.read_with(cx, |s, _| s.owner.clone());
            let publications = std::rc::Rc::new(std::cell::Cell::new(0));
            let count = publications.clone();
            let observer = cx.update(|_, cx| {
                cx.subscribe(&owner, move |_, _: &crate::owner::CatalogPublished, _| {
                    count.set(count.get() + 1);
                })
            });
            shell.update_in(cx, |s, window, cx| {
                let active = s.active_workspace(cx);
                s.mirror_chat_visible(None, window, cx);
                s.mirror_chat_visible(active, window, cx);
            });
            settle(cx, |cx| {
                shell.read_with(cx, |s, _| {
                    s.remote
                        .mirrors
                        .chat_changes
                        .values()
                        .all(|changes| changes.idle())
                })
            });
            assert_eq!(
                publications.get(),
                0,
                "empty adoption must not publish workspaces"
            );
            assert_eq!(std::fs::read(&path).unwrap(), before);
            assert_eq!(
                std::fs::metadata(&path).unwrap().modified().unwrap(),
                modified
            );
            shell.read_with(cx, |s, _| {
                assert_eq!(
                    s.workspaces
                        .iter()
                        .map(|w| w.panes.len())
                        .collect::<Vec<_>>(),
                    panes
                )
            });
            drop(observer);
            // Use the real workspace-save completion, without waiting for a poll.
            for close in [false, true] {
                let name = if close { "Workspace 1" } else { "Workspace 0" };
                shell.update_in(cx, |s, window, cx| {
                    let id = s
                        .owner
                        .read(cx)
                        .iced_catalog()
                        .unwrap()
                        .open()
                        .find_map(|(id, row)| (self::name(row) == Some(name)).then_some(id))
                        .unwrap();
                    let target = s.workspace(id).park_target(cx);
                    s.remote
                        .mirrors
                        .worker_errors
                        .insert(worker_key(&remote(), name));
                    if close {
                        s.park_intent(
                            Some(&target),
                            gitterm_core::park::Intent::Close(target.uid),
                            window,
                            cx,
                        );
                    } else {
                        s.park_workspace(
                            &target,
                            gitterm_core::park::Mode::KeepRunning,
                            window,
                            cx,
                        );
                    }
                });
                settle(cx, |cx| {
                    shell.read_with(cx, |s, cx| !s.owner.read(cx).workspace_save_pending)
                });
                shell.read_with(cx, |s, _| {
                    assert!(
                        !s.remote
                            .mirrors
                            .workers
                            .contains_key(&worker_key(&remote(), name)),
                        "park/close must drop workers immediately"
                    );
                    assert!(
                        !s.remote
                            .mirrors
                            .worker_errors
                            .contains(&worker_key(&remote(), name))
                    );
                });
            }
            shell.read_with(cx, |s, _| assert_eq!(s.remote.mirrors.workers.len(), 48));
            let before_after_parking = std::fs::read(&path).unwrap();
            // A stale adoption result must not mutate the mirror.
            for credentials in [false, true] {
                shell.update_in(cx, |s, window, cx| {
                    let active = s.active_workspace(cx);
                    s.mirror_chat_visible(None, window, cx);
                    s.mirror_chat_visible(active, window, cx);
                    if credentials {
                        s.remote.remotes[0].endpoint = "http://127.0.0.1:2".into();
                    } else {
                        s.remote.mirrors.invalidate();
                    }
                });
                settle(cx, |cx| {
                    shell.read_with(cx, |s, _| {
                        s.remote
                            .mirrors
                            .chat_changes
                            .values()
                            .all(|changes| changes.idle())
                    })
                });
                assert_eq!(std::fs::read(&path).unwrap(), before_after_parking);
            }
        }
        assert!(fake.summary_requests.lock().unwrap().is_empty());
        store.drain().wait().unwrap();
    }

    #[gpui::test]
    fn live_chat_before_catalog_tab_is_adopted_and_marked_while_hidden(
        cx: &mut gpui::TestAppContext,
    ) {
        let _app = crate::test_app::Cleanup::new(cx);
        use gitterm_core::remote::protocol::v6::{self as pb, attention_watch_event::Event};
        use std::sync::atomic::Ordering::Relaxed;

        let remote = remote();
        let host = host();
        let mut started = chat();
        started.claude_session_id = "fixture-headless-adoption".into();
        let uid = started.session_uid.clone();
        let mut file = WorkspacesFile::default();
        open_mirror(&mut file, &remote, &host).unwrap();
        let (root, shell, cx) = crate::h2_tests::fixture_with(cx, false, |fixture| {
            fixture["remote_agents"] = serde_json::json!([remote]);
            fixture["workspaces"].as_array_mut().unwrap().truncate(1);
            fixture["workspaces"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::to_value(&file.workspaces[0]).unwrap());
            fixture["active_workspace"] = 0.into();
        });
        let state = root.path().join("iced");
        let store = gitterm_core::desktop_store::DesktopStore::open(&state).unwrap();
        cx.update(|_, cx| cx.set_global(LiveWorkspaces(store.clone())));
        enable_live_mirrors(cx, &state);
        let fake = Arc::new(Fake {
            observations: std::sync::Mutex::new(Some(vec![])),
            ..Default::default()
        });
        let (local, mirror) = shell.update(cx, |shell, cx| {
            shell.set_remote_client(fake.clone());
            shell.apply_host_health(
                Some(host_health(
                    pb::HostConnectionState::Connected,
                    &["workspaces"],
                )),
                cx,
            );
            (
                shell.workspaces[0].workspace.id,
                shell.workspaces[1].workspace.id,
            )
        });
        let wire = crate::notifications::tests::install_mirror_watch(&shell, &remote.id, cx);
        settle(cx, |cx| {
            shell.read_with(cx, |shell, _| {
                shell
                    .remote
                    .mirrors
                    .chat_changes
                    .values()
                    .all(|changes| changes.idle())
            })
        });

        let reads = || fake.adoption_requests.load(Relaxed);
        let before = reads();
        *fake.observations.lock().unwrap() = Some(vec![started]);
        let needs_input = |uid: String| {
            Event::Session(pb::SessionAttention {
                session_uid: uid,
                workspace_uid: host.workspace_uid.clone().unwrap(),
                reason: pb::SessionAttentionReason::HumanInputRequired.into(),
                pending: 1,
                ..Default::default()
            })
        };
        wire.emit(needs_input(uid.clone()));
        settle(cx, |cx| {
            shell.read_with(cx, |shell, cx| {
                shell
                    .owner
                    .read(cx)
                    .iced_workspace(mirror)
                    .unwrap()
                    .tabs
                    .len()
                    == 1
            })
        });
        assert_eq!(reads(), before + 1);
        assert!(
            fake.stops.lock().unwrap().is_empty(),
            "hidden adoption must not attach a chat runtime"
        );
        shell.read_with(cx, |shell, cx| {
            assert_eq!(shell.active_workspace(cx), Some(local));
            assert!(shell.workspace(mirror).panes.values().any(|pane| {
                matches!(
                    pane.read(cx).content,
                    crate::pane::PaneContent::IcedSession(_)
                )
            }));
            assert!(shell.bar_input(cx).workspaces.iter().any(|chip| {
                chip.id == mirror
                    && chip.attention.as_ref().is_some_and(|mark| {
                        mark.kind == crate::workspace_bar::AttentionKind::NeedsYou
                    })
            }));
        });

        let unknown = needs_input("fixture-unknown-session".into());
        wire.emit(unknown.clone());
        settle(cx, |cx| {
            reads() == before + 2
                && shell.read_with(cx, |shell, _| {
                    shell
                        .remote
                        .mirrors
                        .chat_changes
                        .values()
                        .all(|changes| changes.idle())
                })
        });
        wire.emit(unknown);
        wire.emit(Event::RemovedSessionUid(uid.clone()));
        settle(cx, |cx| {
            shell.read_with(cx, |shell, cx| {
                shell
                    .bar_input(cx)
                    .workspaces
                    .iter()
                    .any(|chip| chip.id == mirror && chip.attention.is_none())
            })
        });
        assert_eq!(
            reads(),
            before + 2,
            "an unchanged unknown UID must not be fetched again"
        );
        shell.read_with(cx, |shell, cx| {
            assert_eq!(
                shell
                    .owner
                    .read(cx)
                    .iced_workspace(mirror)
                    .unwrap()
                    .tabs
                    .len(),
                1
            );
        });
        // The host closes while the other workspace is on screen and this
        // device has a save pending. A row removal did not close the tab.
        shell.update(cx, |shell, cx| {
            shell
                .owner
                .update(cx, |owner, _| owner.begin_workspace_save());
        });
        wire.emit(Event::ClosedSessionUid(uid.clone()));
        settle(cx, |cx| {
            shell.read_with(cx, |shell, _| {
                shell.remote.mirrors.chat_changes[&remote.id].has_pending_close(&uid)
            })
        });
        shell.update(cx, |shell, cx| {
            shell.remote.mirrors.invalidate();
            shell
                .owner
                .update(cx, |owner, cx| owner.finish_workspace_save(cx));
        });
        settle(cx, |cx| {
            shell.read_with(cx, |shell, cx| {
                shell
                    .owner
                    .read(cx)
                    .iced_workspace(mirror)
                    .unwrap()
                    .tabs
                    .is_empty()
            })
        });
        assert!(
            fake.stops
                .lock()
                .unwrap()
                .iter_mut()
                .all(|rx| rx.try_recv().is_err())
        );
        assert_eq!(reads(), before + 2);
        let mut second = chat();
        second.session_uid = "fixture-second-live-chat".into();
        second.chat_id = "fixture-second-runtime".into();
        second.claude_session_id = "fixture-second-adopted-conversation".into();
        let second_uid = second.session_uid.clone();
        *fake.observations.lock().unwrap() = Some(vec![second]);
        wire.emit(needs_input(second_uid.clone()));
        settle(cx, |cx| {
            shell.read_with(cx, |shell, cx| {
                shell
                    .owner
                    .read(cx)
                    .iced_workspace(mirror)
                    .unwrap()
                    .tabs
                    .iter()
                    .any(|tab| tab.session_uid.as_ref() == Some(&second_uid))
            })
        });
        *fake.observations.lock().unwrap() = Some(vec![]);
        wire.emit(Event::ClosedSessionUid(second_uid));
        settle(cx, |cx| {
            shell.read_with(cx, |shell, cx| {
                shell
                    .owner
                    .read(cx)
                    .iced_workspace(mirror)
                    .unwrap()
                    .tabs
                    .is_empty()
            })
        });

        let mut idle = chat();
        idle.session_uid = "fixture-idle-live-chat".into();
        idle.chat_id = "fixture-idle-runtime".into();
        idle.claude_session_id = "fixture-idle-adopted-conversation".into();
        let idle_uid = idle.session_uid.clone();
        *fake.observations.lock().unwrap() = Some(vec![idle]);
        let hidden_reads = reads();
        cx.run_until_parked();
        assert_eq!(reads(), hidden_reads);
        shell.update_in(cx, |shell, window, cx| {
            shell.select_workspace_id(mirror, window, cx);
            shell.sync_remote_view_streams(window, cx);
        });
        settle(cx, |cx| {
            shell.read_with(cx, |shell, cx| {
                shell
                    .owner
                    .read(cx)
                    .iced_workspace(mirror)
                    .unwrap()
                    .tabs
                    .iter()
                    .any(|tab| tab.session_uid.as_ref() == Some(&idle_uid))
            })
        });
        assert_eq!(reads(), hidden_reads + 1);
        store.drain().wait().unwrap();
    }

    fn mirror_fixture<'a>(
        cx: &'a mut gpui::TestAppContext,
        remote: &RemoteAgentConfig,
        host: &AgentWorkspace,
    ) -> (
        tempfile::TempDir,
        gpui::Entity<Shell>,
        &'a mut gpui::VisualTestContext,
    ) {
        let mut file = WorkspacesFile::default();
        open_mirror(&mut file, remote, host).unwrap();
        crate::h2_tests::fixture_with(cx, false, |fixture| {
            fixture["remote_agents"] = serde_json::json!([remote]);
            fixture["workspaces"] = serde_json::to_value(&file.workspaces).unwrap();
            fixture["active_workspace"] = 0.into();
        })
    }

    fn mirror_chat_fixture<'a>(
        cx: &'a mut gpui::TestAppContext,
        mirrors: &[WorkspaceConfig],
        remotes: &[RemoteAgentConfig],
        fake: &Arc<Fake>,
    ) -> (
        tempfile::TempDir,
        gpui::Entity<Shell>,
        &'a mut gpui::VisualTestContext,
        gitterm_core::desktop_store::DesktopStore,
    ) {
        use gitterm_core::remote::protocol::v6::HostConnectionState;
        let (root, shell, cx) = crate::h2_tests::fixture_with(cx, false, |fixture| {
            let workspaces = fixture["workspaces"].as_array_mut().unwrap();
            workspaces.truncate(1);
            workspaces.extend(mirrors.iter().map(|row| serde_json::to_value(row).unwrap()));
            fixture["remote_agents"] = serde_json::json!(remotes);
            fixture["active_workspace"] = 0.into();
        });
        let state = root.path().join("iced");
        let store = gitterm_core::desktop_store::DesktopStore::open(&state).unwrap();
        cx.update(|_, cx| cx.set_global(LiveWorkspaces(store.clone())));
        enable_live_mirrors(cx, &state);
        shell.update(cx, |shell, cx| {
            shell.set_remote_client(fake.clone());
            let mut health = host_health(HostConnectionState::Connected, &["workspaces"]);
            let row = health.rows[0].clone();
            health.rows = remotes
                .iter()
                .map(|remote| {
                    let mut row = row.clone();
                    row.connection_id.clone_from(&remote.id);
                    row
                })
                .collect();
            shell.apply_host_health(Some(health), cx);
        });
        (root, shell, cx, store)
    }

    fn request_mirror_sample(
        shell: &gpui::Entity<Shell>,
        cx: &mut gpui::VisualTestContext,
        whole: bool,
    ) {
        shell.update_in(cx, |shell, window, cx| {
            shell.mirror_attention_changed(
                &crate::notifications::HostAttentionChanged {
                    host: Some(remote().id),
                    changed: vec![],
                    removed: vec!["fixture-unrelated-session".into()],
                    closed: vec![],
                    reconnected: whole,
                },
                window,
                cx,
            );
        });
    }

    fn adoption_reads(fake: &Fake) -> usize {
        fake.adoption_requests
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn settle_mirror_chats(shell: &gpui::Entity<Shell>, cx: &mut gpui::VisualTestContext) {
        settle(cx, |cx| {
            shell.read_with(cx, |shell, _| {
                shell
                    .remote
                    .mirrors
                    .chat_changes
                    .values()
                    .all(|changes| changes.idle())
            })
        });
    }

    fn saved_mirror_tabs(
        store: &gitterm_core::desktop_store::DesktopStore,
        host: &str,
    ) -> Vec<WorkspaceTabConfig> {
        let snapshot = store.snapshot().wait().unwrap();
        let gitterm_core::desktop_store::LoadState::Valid(file) = snapshot.workspaces.loaded else {
            panic!("fixture workspaces not loaded");
        };
        file.workspaces
            .iter()
            .find(|row| remote_id(row) == Some(host))
            .unwrap()
            .tabs
            .clone()
    }

    fn block_mirror_write(
        store: &gitterm_core::desktop_store::DesktopStore,
    ) -> std::sync::mpsc::Sender<()> {
        let (release, wait) = std::sync::mpsc::channel();
        store.project_device_views_if(
            move |_| {
                wait.recv_timeout(Duration::from_secs(5))
                    .map_err(|err| err.to_string())?;
                Ok(None::<()>)
            },
            |_, ()| (),
        );
        release
    }

    fn settle_queued_mirror_write(shell: &gpui::Entity<Shell>, cx: &mut gpui::VisualTestContext) {
        settle(cx, |cx| {
            shell.read_with(cx, |shell, _| {
                shell
                    .remote
                    .mirrors
                    .chat_changes
                    .get(&remote().id)
                    .is_some_and(|changes| changes.write_pending())
            })
        });
    }

    fn assert_live_tab(tabs: &[WorkspaceTabConfig]) {
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs[0].extra[crate::local_agent::CHAT_ID], chat().chat_id);
        assert!(!tabs[0].extra.contains_key("agent_chat_ended"));
    }

    #[gpui::test]
    fn mirror_chat_sample_crossing_a_save_is_read_again_once(cx: &mut gpui::TestAppContext) {
        let _app = crate::test_app::Cleanup::new(cx);
        let remote = remote();
        let mut file = WorkspacesFile::default();
        open_mirror(&mut file, &remote, &host()).unwrap();
        let fake = Arc::new(Fake {
            observations: std::sync::Mutex::new(Some(vec![])),
            ..Default::default()
        });
        let (_root, shell, cx, store) =
            mirror_chat_fixture(cx, &file.workspaces, std::slice::from_ref(&remote), &fake);
        settle_mirror_chats(&shell, cx);
        let before = adoption_reads(&fake);
        shell.update(cx, |shell, cx| {
            shell
                .owner
                .update(cx, |owner, _| owner.begin_workspace_save())
        });
        request_mirror_sample(&shell, cx, true);
        assert_eq!(
            adoption_reads(&fake),
            before,
            "save must prevent a new read"
        );

        let (release, read) = tokio::sync::oneshot::channel();
        *fake.adoption_gate.lock().unwrap() = Some(read);
        shell.update(cx, |shell, cx| {
            shell
                .owner
                .update(cx, |owner, cx| owner.finish_workspace_save(cx))
        });
        settle(cx, |_| adoption_reads(&fake) == before + 1);
        shell.update(cx, |shell, cx| {
            shell
                .owner
                .update(cx, |owner, _| owner.begin_workspace_save())
        });
        let ack = store
            .project_device_views_with(
                |file| {
                    file.workspaces
                        .iter_mut()
                        .find(|row| remote_id(row) == Some("mini"))
                        .unwrap()
                        .tabs
                        .push(tab(&chat()));
                    Ok(())
                },
                |file, ()| file.clone(),
            )
            .wait_ordered()
            .unwrap();
        shell.update(cx, |shell, cx| {
            shell.owner.update(cx, |owner, cx| {
                owner.apply_desktop_ack(store.root(), ack, cx)
            })
        });
        *fake.observations.lock().unwrap() = Some(vec![chat()]);
        release.send(()).unwrap();
        settle_mirror_chats(&shell, cx);
        assert_eq!(adoption_reads(&fake), before + 1);
        assert_live_tab(&saved_mirror_tabs(&store, &remote.id));

        shell.update(cx, |shell, cx| {
            shell
                .owner
                .update(cx, |owner, cx| owner.finish_workspace_save(cx))
        });
        settle(cx, |_| adoption_reads(&fake) == before + 2);
        settle_mirror_chats(&shell, cx);
        assert_live_tab(&saved_mirror_tabs(&store, &remote.id));
        assert_eq!(adoption_reads(&fake), before + 2);
    }

    #[gpui::test]
    fn mirror_chat_sample_cannot_undo_a_new_remote_handle(cx: &mut gpui::TestAppContext) {
        let _app = crate::test_app::Cleanup::new(cx);
        let remote = remote();
        let started = chat();
        let host = host();
        let mut draft = tab(&started);
        draft.chat_session_id = None;
        draft.extra.remove(crate::local_agent::CHAT_ID);
        draft.extra.insert(
            crate::local_agent::HOST_WORKSPACE_UID.into(),
            host.workspace_uid.clone().unwrap().into(),
        );
        let mut file = WorkspacesFile::default();
        open_mirror(&mut file, &remote, &host).unwrap();
        file.workspaces[0].tabs.push(draft.clone());
        let fake = Arc::new(Fake {
            observations: std::sync::Mutex::new(Some(vec![])),
            ..Default::default()
        });
        let (_root, shell, cx, store) =
            mirror_chat_fixture(cx, &file.workspaces, std::slice::from_ref(&remote), &fake);
        let pane = shell.update_in(cx, |shell, window, cx| {
            let workspace = shell.workspaces[1].workspace.id;
            let existing = shell
                .owner
                .read(cx)
                .iced_catalog()
                .unwrap()
                .tab_ids(workspace)[0];
            shell
                .mount_live_chat(workspace, draft, Some(existing), false, window, cx)
                .unwrap();
            shell.owner.read(cx).chats[&started.session_uid].clone()
        });
        settle_mirror_chats(&shell, cx);
        let before = adoption_reads(&fake);
        let (release, read) = tokio::sync::oneshot::channel();
        *fake.adoption_gate.lock().unwrap() = Some(read);
        request_mirror_sample(&shell, cx, true);
        settle(cx, |_| adoption_reads(&fake) == before + 1);

        pane.update(cx, |pane, cx| pane.agent_registered(&started.chat_id, cx));
        assert_live_tab(&saved_mirror_tabs(&store, &remote.id));
        *fake.observations.lock().unwrap() = Some(vec![started]);
        release.send(()).unwrap();
        settle_mirror_chats(&shell, cx);
        assert_eq!(adoption_reads(&fake), before + 2);
        assert_live_tab(&saved_mirror_tabs(&store, &remote.id));
    }

    #[gpui::test]
    fn mirror_chat_sample_checks_revision_in_the_store_queue(cx: &mut gpui::TestAppContext) {
        let _app = crate::test_app::Cleanup::new(cx);
        let remote = remote();
        let mut file = WorkspacesFile::default();
        open_mirror(&mut file, &remote, &host()).unwrap();
        file.workspaces[0].tabs.push(tab(&chat()));
        let fake = Arc::new(Fake::default());
        let (_root, shell, cx, store) =
            mirror_chat_fixture(cx, &file.workspaces, std::slice::from_ref(&remote), &fake);
        settle_mirror_chats(&shell, cx);
        let before = adoption_reads(&fake);

        *fake.observations.lock().unwrap() = Some(vec![]);
        let open_store = block_mirror_write(&store);
        request_mirror_sample(&shell, cx, true);
        settle_queued_mirror_write(&shell, cx);
        shell.update(cx, |shell, _| shell.remote.mirrors.invalidate());
        *fake.observations.lock().unwrap() = Some(vec![chat()]);
        let (release, read) = tokio::sync::oneshot::channel();
        *fake.adoption_gate.lock().unwrap() = Some(read);
        open_store.send(()).unwrap();

        settle(cx, |_| adoption_reads(&fake) == before + 2);
        assert_live_tab(&saved_mirror_tabs(&store, &remote.id));
        release.send(()).unwrap();
        settle_mirror_chats(&shell, cx);
        assert_eq!(adoption_reads(&fake), before + 2);
    }

    #[gpui::test]
    fn mirror_chat_close_during_adoption_removes_only_the_sending_hosts_tab(
        cx: &mut gpui::TestAppContext,
    ) {
        let _app = crate::test_app::Cleanup::new(cx);
        use gitterm_core::remote::protocol::v6::attention_watch_event::Event;
        let remote = remote();
        let other = RemoteAgentConfig {
            id: "fixture-other".into(),
            name: "Other".into(),
            ..remote.clone()
        };
        let mut file = WorkspacesFile::default();
        open_mirror(&mut file, &remote, &host()).unwrap();
        let other_index = open_mirror(&mut file, &other, &host()).unwrap();
        file.workspaces[other_index].tabs.push(tab(&chat()));
        let fake = Arc::new(Fake {
            observations: std::sync::Mutex::new(Some(vec![])),
            ..Default::default()
        });
        let (_root, shell, cx, store) = mirror_chat_fixture(
            cx,
            &file.workspaces,
            &[remote.clone(), other.clone()],
            &fake,
        );
        let wire = crate::notifications::tests::install_mirror_watch(&shell, &remote.id, cx);
        settle_mirror_chats(&shell, cx);
        *fake.observations.lock().unwrap() = Some(vec![chat()]);
        shell.update_in(cx, |shell, window, cx| {
            let other_workspace = shell.workspaces[2].workspace.id;
            shell.select_workspace_id(other_workspace, window, cx);
            assert_eq!(shell.active_workspace(cx), Some(other_workspace));
        });
        settle_mirror_chats(&shell, cx);
        assert_live_tab(&saved_mirror_tabs(&store, &other.id));
        let before = adoption_reads(&fake);

        let release = block_mirror_write(&store);
        request_mirror_sample(&shell, cx, true);
        settle_queued_mirror_write(&shell, cx);
        let uid = chat().session_uid;
        wire.emit(Event::ClosedSessionUid(uid.clone()));
        settle(cx, |cx| {
            shell.read_with(cx, |shell, _| {
                shell.remote.mirrors.chat_changes[&remote.id].has_pending_close(&uid)
            })
        });
        release.send(()).unwrap();
        settle_mirror_chats(&shell, cx);
        assert!(saved_mirror_tabs(&store, &remote.id).is_empty());
        let other_tabs = saved_mirror_tabs(&store, &other.id);
        assert_live_tab(&other_tabs);
        assert_eq!(other_tabs[0].session_uid.as_deref(), Some(uid.as_str()));
        assert_eq!(adoption_reads(&fake), before + 1);
    }

    #[gpui::test]
    fn mirror_chat_snapshot_removes_closed_adoptions_and_retains_ended_or_catalog_tabs(
        cx: &mut gpui::TestAppContext,
    ) {
        let _app = crate::test_app::Cleanup::new(cx);
        use gitterm_core::remote::catalog::CATALOG_TAB_ID;
        let remote = remote();
        let mut file = WorkspacesFile::default();
        open_mirror(&mut file, &remote, &host()).unwrap();
        let mut ended = tab(&chat());
        ended.session_uid = Some("fixture-ended".into());
        let mut catalog_tab = tab(&chat());
        catalog_tab.session_uid = Some("fixture-catalog".into());
        catalog_tab
            .extra
            .insert(CATALOG_TAB_ID.into(), "fixture-saved-tab".into());
        file.workspaces[0].tabs = vec![tab(&chat()), ended, catalog_tab];
        file.workspaces[0].active_tab = Some(1);
        let fake = Arc::new(Fake {
            observations: std::sync::Mutex::new(Some(vec![])),
            adoption_closed: std::sync::Mutex::new(vec![
                chat().session_uid,
                "fixture-catalog".into(),
            ]),
            ..Default::default()
        });
        let (_root, shell, cx, store) =
            mirror_chat_fixture(cx, &file.workspaces, std::slice::from_ref(&remote), &fake);
        request_mirror_sample(&shell, cx, true);
        settle_mirror_chats(&shell, cx);
        let tabs = saved_mirror_tabs(&store, &remote.id);
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs[0].session_uid.as_deref(), Some("fixture-ended"));
        assert_eq!(tabs[0].extra["agent_chat_ended"], true);
        assert_eq!(
            tabs[0].chat_session_id.as_deref(),
            Some(chat().claude_session_id.as_str())
        );
        assert_eq!(tabs[1].extra[CATALOG_TAB_ID], "fixture-saved-tab");
    }

    #[gpui::test]
    fn mirror_chat_read_and_write_failures_retry_scopes_on_the_next_host_event(
        cx: &mut gpui::TestAppContext,
    ) {
        let _app = crate::test_app::Cleanup::new(cx);
        let remote = remote();
        let mut file = WorkspacesFile::default();
        open_mirror(&mut file, &remote, &host()).unwrap();
        let fake = Arc::new(Fake {
            observations: std::sync::Mutex::new(Some(vec![])),
            ..Default::default()
        });
        let (_root, shell, cx, store) =
            mirror_chat_fixture(cx, &file.workspaces, std::slice::from_ref(&remote), &fake);
        settle_mirror_chats(&shell, cx);
        let before = adoption_reads(&fake);
        *fake.observations.lock().unwrap() = Some(vec![chat()]);
        *fake.adoption_error.lock().unwrap() = Some("fixture read failed".into());
        request_mirror_sample(&shell, cx, true);
        settle_mirror_chats(&shell, cx);
        assert_eq!(adoption_reads(&fake), before + 1);
        assert!(saved_mirror_tabs(&store, &remote.id).is_empty());
        shell.update(cx, |shell, cx| {
            shell.owner.update(cx, |owner, cx| {
                owner.begin_workspace_save();
                owner.finish_workspace_save(cx);
            });
        });
        settle_mirror_chats(&shell, cx);
        assert_eq!(adoption_reads(&fake), before + 1);

        let path = store.root().join("workspaces.json");
        let backup = store.root().join("fixture-workspaces-backup");
        std::fs::rename(&path, &backup).unwrap();
        std::fs::create_dir(&path).unwrap();
        request_mirror_sample(&shell, cx, false);
        settle_mirror_chats(&shell, cx);
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&backup, &path).unwrap();
        assert_eq!(adoption_reads(&fake), before + 2);
        assert!(saved_mirror_tabs(&store, &remote.id).is_empty());

        request_mirror_sample(&shell, cx, false);
        settle_mirror_chats(&shell, cx);
        assert_eq!(adoption_reads(&fake), before + 3);
        assert_live_tab(&saved_mirror_tabs(&store, &remote.id));
    }

    fn enable_live_mirrors(cx: &mut gpui::VisualTestContext, root: &Path) {
        cx.update(|_, cx| {
            crate::chat::policy::install_live(
                gitterm_core::preview::service::ServiceContext::production(root, "mirror-retry")
                    .unwrap()
                    .for_gpui_live(),
                cx,
            )
            .unwrap();
        });
    }

    fn host_health(
        state: gitterm_core::remote::protocol::v6::HostConnectionState,
        capabilities: &[&str],
    ) -> gitterm_core::remote::protocol::v6::HostsWatchEvent {
        use gitterm_core::remote::protocol::v6::{HostConnectionHealth, HostsWatchEvent};
        HostsWatchEvent {
            rows: vec![HostConnectionHealth {
                connection_id: "mini".into(),
                state: state.into(),
                capabilities: capabilities
                    .iter()
                    .map(|capability| (*capability).into())
                    .collect(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[gpui::test]
    fn host_health_loss_return_omission_and_capability_change(cx: &mut gpui::TestAppContext) {
        let _app = crate::test_app::Cleanup::new(cx);
        use crate::remote_shell::Connection;
        use gitterm_core::remote::protocol::v6::{HostConnectionState, HostsWatchEvent};
        let cap = gitterm_core::remote::catalog::CAPABILITY;
        let (root, shell, cx) = mirror_fixture(cx, &remote(), &host());
        enable_live_mirrors(cx, &root.path().join("iced"));
        let find_signals = std::rc::Rc::new(std::cell::Cell::new(0));
        let _find = shell.update(cx, |_, cx| {
            let signals = find_signals.clone();
            cx.subscribe_self(
                move |_, _: &crate::find_sidebar::search::RemoteFindChanged, _| {
                    signals.set(signals.get() + 1);
                },
            )
        });
        shell.update_in(cx, |s, window, cx| {
            s.remote.mirrors.fixture_view_streams = true;
            s.set_remote_client(Arc::new(Fake::default()));
            let connected = || host_health(HostConnectionState::Connected, &[cap]);
            s.apply_host_health(Some(connected()), cx);
            s.sync_remote_view_streams(window, cx);
            assert!(s.remote.mirrors.catalog_watches.contains_key("mini"));
            assert!(s.remote.mirrors.worker_watch.is_some());
            let previous = Arc::new(vec![host()]);
            s.remote
                .mirrors
                .catalogs
                .insert("mini".into(), Ok(previous.clone()));
            s.apply_host_health(Some(host_health(HostConnectionState::Unavailable, &[])), cx);
            assert_eq!(s.remote.connections["mini"], Connection::Unreachable);
            assert!(s.remote.mirrors.catalog_watches.is_empty());
            assert!(s.remote.mirrors.worker_watch.is_none());
            assert!(Arc::ptr_eq(
                s.remote.mirrors.catalogs["mini"].as_ref().unwrap(),
                &previous
            ));

            s.apply_host_health(Some(connected()), cx);
            s.sync_remote_view_streams(window, cx);
            assert!(s.remote.mirrors.catalog_watches.contains_key("mini"));
            s.apply_host_health(
                Some(HostsWatchEvent {
                    snapshot: true,
                    ..Default::default()
                }),
                cx,
            );
            assert_eq!(s.remote.connections["mini"], Connection::Unreachable);
            assert!(
                s.remote.mirrors.catalog_watches.is_empty(),
                "omitted hosts must release their catalog immediately"
            );
            assert!(s.remote.mirrors.worker_watch.is_none());

            s.apply_host_health(Some(connected()), cx);
            s.apply_host_health(
                Some(host_health(HostConnectionState::Connected, &["workspaces"])),
                cx,
            );
            assert_eq!(
                s.remote.connections["mini"],
                Connection::Connected {
                    capabilities: vec!["workspaces".into()]
                }
            );
        });
        // Up, down, up, omitted, up. The last change does not affect Find.
        assert_eq!(find_signals.get(), 5);
    }

    fn start_fixture_host(
        root: &Path,
        workspaces: serde_json::Value,
    ) -> (
        crate::chat::agent_fixture::AgentFixture,
        gitterm_core::desktop_store::DesktopStore,
    ) {
        let source = root.join("host");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(
            source.join("workspaces.json"),
            serde_json::json!({"active_workspace":0,"workspaces":workspaces}).to_string(),
        )
        .unwrap();
        crate::chat::agent_fixture::AgentFixture::desktop(root, &source)
    }

    #[gpui::test]
    fn visible_catalog_and_worker_watches_reopen_after_stream_loss(cx: &mut gpui::TestAppContext) {
        let _app = crate::test_app::Cleanup::new(cx);
        use gitterm_core::remote::protocol::v6::HostConnectionState;
        let host = host();
        let uid = host.workspace_uid.as_deref().unwrap();
        let mut remote = remote();
        let listener = stream_fixture::listener();
        remote.endpoint = format!("http://{}", listener.local_addr().unwrap());
        let (root, shell, cx) = mirror_fixture(cx, &remote, &host);
        let state = root.path().join("iced");
        let token = state.join("fixture-token");
        std::fs::write(&token, "fixture").unwrap();
        remote.auth = RemoteAgentAuthConfig::Token {
            token_ref: format!("file:{}", token.display()),
        };
        enable_live_mirrors(cx, &state);
        let (link, connected) = tokio::sync::watch::channel(true);
        let executor = shell.read_with(cx, |s, cx| s.owner.read(cx).repo_executor().unwrap());
        let server = executor.spawn(stream_fixture::serve(
            listener,
            host.clone(),
            connected,
            None,
        ));
        let key = worker_key(&remote, &host.name);
        let cap = gitterm_core::remote::catalog::CAPABILITY;
        shell.update_in(cx, |s, window, cx| {
            s.remote.remotes = vec![remote.clone()];
            s.remote.mirrors.fixture_view_streams = true;
            s.set_remote_client(Arc::new(Fake::default()));
            s.apply_host_health(
                Some(host_health(HostConnectionState::Connected, &[cap])),
                cx,
            );
            s.sync_remote_view_streams(window, cx);
            assert_eq!(s.remote.mirrors.worker_loading.as_ref(), Some(&key));
            assert!(!s.remote.mirrors.worker_errors.contains(&key));
            assert!(
                s.remote
                    .mirrors
                    .chat_is_working(&remote, &host.name, "idle")
            );
        });
        let ready = |s: &Shell| {
            s.remote
                .mirrors
                .catalogs
                .get("mini")
                .and_then(|rows| rows.as_ref().ok())
                .is_some_and(|rows| {
                    rows.iter()
                        .any(|row| row.workspace_uid.as_deref() == Some(uid))
                })
                && !s.remote.mirrors.catalog_errors.contains_key("mini")
                && s.remote.mirrors.workers.contains_key(&key)
                && !s.remote.mirrors.worker_errors.contains(&key)
        };
        settle(cx, |cx| shell.read_with(cx, |s, _| ready(s)));
        shell.read_with(cx, |s, _| {
            assert!(
                !s.remote
                    .mirrors
                    .chat_is_working(&remote, &host.name, "idle")
            );
        });
        link.send_replace(false);
        settle(cx, |cx| {
            shell.read_with(cx, |s, _| {
                s.remote.mirrors.catalog_errors.contains_key("mini")
                    && s.remote.mirrors.worker_errors.contains(&key)
            })
        });
        shell.read_with(cx, |s, _| {
            assert!(s.remote.mirrors.catalogs["mini"].is_ok());
            assert!(s.remote.mirrors.workers.contains_key(&key));
            assert!(matches!(
                s.remote.connections["mini"],
                crate::remote_shell::Connection::Connected { .. }
            ));
        });
        link.send_replace(true);
        settle(cx, |cx| shell.read_with(cx, |s, _| ready(s)));
        server.abort();
    }

    #[tokio::test]
    async fn snapshot_then_failure_backs_off_until_a_quiet_stream_recovers() {
        use crate::remote_catalog::{Event, subscribe};
        use gitterm_core::remote::protocol::v6 as pb;
        use tokio::{
            sync::{mpsc, watch},
            time::{Instant, sleep, timeout},
        };
        async fn assert_opened(
            attempts: &mut mpsc::UnboundedReceiver<&'static str>,
            limit: Duration,
        ) {
            let mut services = timeout(limit, async {
                [
                    attempts.recv().await.unwrap(),
                    attempts.recv().await.unwrap(),
                ]
            })
            .await
            .expect("both watches must open");
            services.sort_unstable();
            assert_eq!(
                services,
                [
                    pb::git_term_agent_server::SERVICE_NAME,
                    pb::workspace_catalog_server::SERVICE_NAME,
                ]
            );
        }

        let host = host();
        let uid = host.workspace_uid.clone().unwrap();
        let listener = stream_fixture::listener();
        let mut remote = remote();
        remote.endpoint = format!("http://{}", listener.local_addr().unwrap());
        let token = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(token.path(), "fixture").unwrap();
        remote.auth = RemoteAgentAuthConfig::Token {
            token_ref: format!("file:{}", token.path().canonicalize().unwrap().display()),
        };
        let backend = crate::remote_client::fixture_backend(remote);
        let (link, online) = watch::channel(true);
        let (opened, mut attempts) = mpsc::unbounded_channel();
        let server = tokio::spawn(stream_fixture::serve(listener, host, online, Some(opened)));
        let (catalog_out, mut catalog) = mpsc::channel(8);
        let (_restart, rejected) = mpsc::unbounded_channel();
        let catalog_backend = backend.clone();
        let catalog_watch = tokio::spawn(subscribe(
            move || Ok(catalog_backend.clone()),
            catalog_out,
            rejected,
        ));
        let (workers_out, mut workers) = mpsc::channel(8);
        let worker_watch =
            tokio::spawn(watch_workers(move || Ok(backend.clone()), uid, workers_out));
        let prompt = Duration::from_secs(3);
        assert_opened(&mut attempts, prompt).await;
        assert!(matches!(
            timeout(prompt, catalog.recv()).await.unwrap(),
            Some((1, Event::Snapshot { .. }))
        ));
        assert!(
            timeout(prompt, workers.recv())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .snapshot
        );

        let first_failure = Instant::now();
        link.send_replace(true); // Fail existing streams, while accepting new subscriptions.
        assert!(matches!(
            timeout(prompt, catalog.recv()).await.unwrap(),
            Some((1, Event::Unavailable(_)))
        ));
        assert!(
            timeout(prompt, workers.recv())
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        assert_opened(&mut attempts, prompt).await;
        assert!(first_failure.elapsed() >= Duration::from_secs(1));

        assert!(matches!(
            timeout(prompt, catalog.recv()).await.unwrap(),
            Some((2, Event::Snapshot { .. }))
        ));
        assert!(
            timeout(prompt, workers.recv())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .snapshot
        );

        let second_failure = Instant::now();
        link.send_replace(true);
        assert!(matches!(
            timeout(prompt, catalog.recv()).await.unwrap(),
            Some((2, Event::Unavailable(_)))
        ));
        assert!(
            timeout(prompt, workers.recv())
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        assert_opened(&mut attempts, Duration::from_secs(5)).await;
        assert!(second_failure.elapsed() >= Duration::from_secs(2));

        // The third snapshot arrives even though the current retry delay is
        // already longer than the publication deadline.
        assert!(matches!(
            timeout(prompt, catalog.recv()).await.unwrap(),
            Some((3, Event::Snapshot { .. }))
        ));
        assert!(
            timeout(prompt, workers.recv())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .snapshot
        );
        sleep(Duration::from_millis(4100)).await;
        link.send_replace(true);
        assert!(matches!(
            timeout(prompt, catalog.recv()).await.unwrap(),
            Some((3, Event::Unavailable(_)))
        ));
        assert!(
            timeout(prompt, workers.recv())
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        assert_opened(&mut attempts, prompt).await;

        drop((catalog, workers));
        timeout(prompt, catalog_watch).await.unwrap().unwrap();
        timeout(prompt, worker_watch).await.unwrap().unwrap();
        server.abort();
    }

    #[gpui::test]
    fn mirror_projection_retries_without_another_catalog_event(cx: &mut gpui::TestAppContext) {
        let _app = crate::test_app::Cleanup::new(cx);
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

        let remote = remote();
        let host = host();
        let uid = host.workspace_uid.clone().unwrap();
        let (root, shell, cx) = mirror_fixture(cx, &remote, &host);
        let (_agent, store) = start_fixture_host(
            root.path(),
            serde_json::json!([
                {"name":"Local","abbrev":"L","dir":"/fixture/local","color":"blue","tabs":[]}
            ]),
        );
        let mut saved_host = host.clone();
        saved_host.name = "Before rename".into();
        let (device_remote, device_host) = (remote.clone(), saved_host);
        let doc = store
            .project_device_views_with(
                move |file| {
                    let index = open_mirror(file, &device_remote, &device_host)?;
                    file.active_workspace = index;
                    Ok(())
                },
                |file, ()| file.clone(),
            )
            .wait()
            .unwrap();
        enable_live_mirrors(cx, &root.path().join("iced"));
        cx.update(|_, cx| cx.set_global(LiveWorkspaces(store.clone())));
        let fake = Arc::new(Fake {
            tab_requests: Some(AtomicUsize::new(0)),
            ..Default::default()
        });
        shell.update_in(cx, |s, window, cx| {
            s.owner
                .update(cx, |o, cx| o.apply_desktop_document(store.root(), doc, cx));
            s.set_remote_client(fake.clone());
            let cap = gitterm_core::remote::catalog::CAPABILITY;
            s.apply_host_health(
                Some(host_health(
                    gitterm_core::remote::protocol::v6::HostConnectionState::Connected,
                    &[cap],
                )),
                cx,
            );
            s.remote.mirrors.catalog_watches.insert(
                remote.id.clone(),
                (worker_key(&remote, ""), gpui::Task::ready(())),
            );
            s.remote
                .mirrors
                .catalogs
                .insert(remote.id.clone(), Ok(Arc::new(vec![host.clone()])));
            s.remote.mirrors.active_catalog_row = Some((remote.id.clone(), uid.clone()));
            s.remote
                .mirrors
                .dirty_tabs
                .insert(remote.id.clone(), HashSet::from([uid]));
            s.project_mirrors(&remote.id, window, cx);
            assert!(
                s.remote.mirrors.pending.contains("mini"),
                "projection did not start"
            );
        });
        settle(cx, |cx| {
            shell.read_with(cx, |s, _| !s.remote.mirrors.pending.contains("mini"))
        });
        shell.read_with(cx, |s, _| {
            assert!(!s.remote.mirrors.catalog_errors.contains_key("mini"));
            assert_eq!(fake.tab_requests.as_ref().unwrap().load(SeqCst), 1);
        });
        cx.executor().advance_clock(Duration::from_secs(1));
        settle(cx, |cx| {
            shell.read_with(cx, |s, cx| {
                s.owner
                    .read(cx)
                    .iced_catalog()
                    .unwrap()
                    .open()
                    .any(|(_, row)| name(row) == Some("Garden"))
            })
        });
        assert_eq!(fake.tab_requests.as_ref().unwrap().load(SeqCst), 2);
        store.drain().wait().unwrap();
    }

    #[gpui::test]
    fn remote_views_hidden_no_streams(cx: &mut gpui::TestAppContext) {
        let _app = crate::test_app::Cleanup::new(cx);
        let mut file = WorkspacesFile::default();
        let index = open_mirror(&mut file, &remote(), &host()).unwrap();
        file.active_workspace = index;
        file.workspaces.push(
            serde_json::from_value(serde_json::json!({
                "name":"Local", "abbrev":"L", "dir":"/fixture/local", "color":"blue", "tabs":[]
            }))
            .unwrap(),
        );
        let (root, shell, cx) = crate::h2_tests::fixture_with(cx, false, |fixture| {
            fixture["remote_agents"] = serde_json::json!([remote()]);
            fixture["workspaces"] = serde_json::to_value(&file.workspaces).unwrap();
            fixture["active_workspace"] = index.into();
        });
        let dir = root.path().join("iced");
        let store = gitterm_core::desktop_store::DesktopStore::open(&dir).unwrap();
        cx.update(|_, cx| {
            cx.set_global(LiveWorkspaces(store.clone()));
            crate::chat::policy::install_live(
                gitterm_core::preview::service::ServiceContext::production(&dir, "mirror-scope")
                    .unwrap()
                    .for_gpui_live(),
                cx,
            )
            .unwrap();
        });
        shell.update_in(cx, |s, window, cx| {
            s.remote.mirrors.fixture_view_streams = true;
            s.set_remote_client(std::sync::Arc::new(Fake::default()));
            s.remote.connections.insert(
                "mini".into(),
                crate::remote_shell::Connection::Connected {
                    capabilities: vec![
                        "workspaces".into(),
                        gitterm_core::remote::catalog::CAPABILITY.into(),
                    ],
                },
            );
            let active = s.active_workspace(cx).unwrap();
            assert_eq!(
                s.owner.read(cx).iced_workspace(active).and_then(remote_id),
                Some("mini")
            );
            s.sync_remote_view_streams(window, cx);
            assert_eq!(s.remote.mirrors.catalog_watches.len(), 1);
            assert!(
                s.remote
                    .mirrors
                    .worker_watch
                    .as_ref()
                    .is_some_and(|(id, _, _, _)| *id == active)
            );

            let local = s
                .workspaces
                .iter()
                .find(|row| row.workspace.id != active)
                .unwrap()
                .workspace
                .id;
            s.select_workspace_id(local, window, cx);
            s.sync_remote_view_streams(window, cx);
            assert!(s.remote.mirrors.catalog_watches.is_empty());
            assert!(s.remote.mirrors.worker_watch.is_none());
        });
        let attention = crate::notifications::tests::install_mirror_watch(&shell, "mini", cx);
        attention.assert_one_watch();
        attention.emit(crate::notifications::tests::watched_row(
            "fixture-hidden-chat",
        ));
        settle(cx, |cx| {
            shell.read_with(cx, |shell, cx| {
                shell
                    .owner
                    .read(cx)
                    .notifications
                    .as_ref()
                    .unwrap()
                    .rows(Some("mini"))
                    .and_then(|rows| rows.get("fixture-hidden-chat"))
                    .is_some()
            })
        });
        shell.update_in(cx, |shell, window, cx| {
            let mirror = shell
                .workspaces
                .iter()
                .find(|state| {
                    shell
                        .owner
                        .read(cx)
                        .iced_workspace(state.workspace.id)
                        .and_then(remote_id)
                        == Some("mini")
                })
                .unwrap()
                .workspace
                .id;
            let target = shell.workspace(mirror).park_target(cx);
            shell.park_intent(
                Some(&target),
                gitterm_core::park::Intent::Close(target.uid),
                window,
                cx,
            );
        });
        settle(cx, |_| attention.watch_closed());
        store.drain().wait().unwrap();
    }

    #[test]
    fn worker_stream_applies_only_changed_rows_and_resets() {
        use gitterm_core::remote::protocol::v6::WorkerSummaryChange;
        let mut rows = BTreeMap::new();
        let edit = |row_id: &str, title: Option<&str>| WorkerSummaryChange {
            workspace_uid: "fixture".into(),
            row_id: row_id.into(),
            row: title.map(|title| WorkerSummary {
                title: title.into(),
                ..Default::default()
            }),
        };
        assert!(apply_worker_event(
            &mut rows,
            WorkerEvent {
                snapshot: true,
                rows: vec![edit("a", Some("A")), edit("b", Some("B"))],
                ..Default::default()
            }
        ));
        assert!(!apply_worker_event(
            &mut rows,
            WorkerEvent {
                rows: vec![edit("a", Some("A"))],
                ..Default::default()
            }
        ));
        assert!(apply_worker_event(
            &mut rows,
            WorkerEvent {
                rows: vec![edit("a", None)],
                ..Default::default()
            }
        ));
        assert_eq!(rows["b"].title, "B");
        assert!(!rows.contains_key("a"));
        assert!(apply_worker_event(
            &mut rows,
            WorkerEvent {
                reset: true,
                ..Default::default()
            }
        ));
        assert!(rows.is_empty());
    }

    fn unpark_then_close_case(cx: &mut gpui::TestAppContext, outcome: &str) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        let prompt_context = cx.clone();
        let mut running = chat();
        running.claude_session_id = uuid::Uuid::new_v4().to_string();
        running.session_uid = uuid::Uuid::new_v4().to_string();
        let mut file = WorkspacesFile::default();
        let index = open_mirror(&mut file, &remote(), &host()).unwrap();
        reconcile(
            &mut file.workspaces[index],
            std::slice::from_ref(&running),
            &[running.session_uid.clone()].into_iter().collect(),
            &[],
            None,
        );
        let (root, shell, cx) =
            crate::h2_tests::fixture_with(cx, false, |fixture| {
                fixture["remote_agents"] = serde_json::json!([remote()]);
                fixture["workspaces"] = serde_json::to_value(&file.workspaces).unwrap();
                fixture["workspaces"].as_array_mut().unwrap().push(serde_json::json!({
                "name":"Other", "abbrev":"O", "dir":"/fixture/other", "color":"blue", "tabs":[]
            }));
            });
        let state = root.path().join("iced");
        let store = gitterm_core::desktop_store::DesktopStore::open(&state).unwrap();
        let response = match outcome {
            "error" => Err("fixture summary failure".into()),
            _ => Ok(vec![
                gitterm_core::remote::protocol::v6::WorkspaceWorkerSummaries {
                    workspace: "Garden".into(),
                    workers: if outcome == "busy" {
                        vec![gitterm_core::remote::protocol::v6::WorkerSummary {
                            parent_session_uid: running.session_uid.clone(),
                            delegation_status: "running".into(),
                            ..Default::default()
                        }]
                    } else {
                        vec![]
                    },
                },
            ]),
        };
        let (release, gate) = std::sync::mpsc::channel();
        let fake = std::sync::Arc::new(Fake {
            summary_response: Some(response),
            summary_gate: std::sync::Mutex::new(Some(gate)),
            observations: std::sync::Mutex::new(Some(vec![running])),
            ..Default::default()
        });
        cx.update(|_, cx| {
            cx.set_global(LiveWorkspaces(store.clone()));
            crate::chat::policy::install_live(
                gitterm_core::preview::service::ServiceContext::production(
                    &state,
                    "unpark-summary-fixture",
                )
                .unwrap()
                .for_gpui_live(),
                cx,
            )
            .unwrap();
        });
        let workspace = shell.read_with(cx, |s, cx| {
            s.owner
                .read(cx)
                .iced_catalog()
                .unwrap()
                .open()
                .find_map(|(id, w)| (name(w) == Some("Garden")).then_some(id))
                .unwrap()
        });
        let target = shell.update_in(cx, |s, window, cx| {
            s.set_remote_client(fake.clone());
            s.remote.connections.insert(
                "mini".into(),
                crate::remote_shell::Connection::Connected {
                    capabilities: vec![
                        "workspaces".into(),
                        "worker_summaries_batch".into(),
                        "claude_chat".into(),
                        "remote_tools_start".into(),
                    ],
                },
            );
            s.mount_workspace(workspace, window, cx).unwrap();
            for pane in s.workspace(workspace).panes.values() {
                pane.update(cx, |pane, _| {
                    pane.content = crate::pane::PaneContent::Error("Restoring fixture chat".into());
                    pane.session = None;
                });
            }
            s.restore_live_workspace_sessions(workspace, window, cx);
            let target = s
                .workspace(workspace)
                .panes
                .values()
                .find_map(|pane| match &pane.read(cx).content {
                    crate::pane::PaneContent::PreviewChat(view) => Some(view.read(cx).target()),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("live mirror chat: {:?}", s.owner.read(cx).error));
            let park_target = s.workspace(workspace).park_target(cx);
            s.park_workspace(
                &park_target,
                gitterm_core::park::Mode::KeepRunning,
                window,
                cx,
            );
            target
        });
        settle(cx, |cx| {
            shell.read_with(cx, |s, cx| !s.owner.read(cx).workspace_save_pending)
        });
        crate::notifications::tests::install_mirror_watch(&shell, "mini", cx);
        // Close from the save publication, before the held summary can finish.
        // Waiting for the headless executor to settle would release the race.
        let issued = std::rc::Rc::new(std::cell::Cell::new(false));
        let closed = issued.clone();
        let requested = target.clone();
        let port = fake.clone();
        let change_credentials = outcome == "credentials";
        let invalidate = outcome == "revision";
        let mut release = Some(release);
        let observer = shell.update_in(cx, |s, window, cx| {
            cx.subscribe_in(
                &s.owner,
                window,
                move |s, _, _: &crate::owner::CatalogPublished, window, cx| {
                    if closed.get()
                        || s.owner.read(cx).workspace_save_pending
                        || !s.owner.read(cx).iced_workspace(workspace).unwrap().active
                    {
                        return;
                    }
                    closed.set(true);
                    assert!(!s.remote.mirrors.activating.is_empty());
                    s.close_target(&requested, window, cx);
                    assert!(
                        !prompt_context.has_pending_prompt(),
                        "immediate close after unpark must wait for summaries"
                    );
                    assert!(
                        !s.owner.read(cx).workspace_save_pending,
                        "close must not save before summaries arrive"
                    );
                    assert!(
                        port.stops
                            .lock()
                            .unwrap()
                            .iter_mut()
                            .all(|rx| rx.try_recv().is_err())
                    );
                    if change_credentials {
                        s.remote.remotes[0].endpoint = "http://127.0.0.1:2".into();
                    } else if invalidate {
                        s.remote.mirrors.invalidate();
                    }
                    release.take().unwrap().send(()).unwrap();
                },
            )
        });
        shell.update_in(cx, |s, window, cx| {
            assert!(
                s.owner.read(cx).error.is_none(),
                "{:?}",
                s.owner.read(cx).error
            );
            assert!(!s.owner.read(cx).iced_workspace(workspace).unwrap().active);
            assert!(
                !s.remote
                    .mirrors
                    .workers
                    .contains_key(&worker_key(&remote(), "Garden"))
            );
            let target = s.workspace(workspace).park_target(cx);
            s.park_intent(
                Some(&target),
                gitterm_core::park::Intent::Return {
                    uid: target.uid,
                    woke: None,
                },
                window,
                cx,
            );
        });
        settle(cx, |_| issued.get());
        drop(observer);
        settle(cx, |_| !fake.summary_requests.lock().unwrap().is_empty());
        assert_eq!(
            *fake.summary_requests.lock().unwrap(),
            [vec![host().workspace_uid.unwrap()]]
        );
        if change_credentials {
            settle(cx, |cx| {
                shell.read_with(cx, |s, _| s.remote.mirrors.activating.is_empty())
            });
            assert!(!cx.has_pending_prompt());
            assert!(
                fake.stops
                    .lock()
                    .unwrap()
                    .iter_mut()
                    .all(|rx| rx.try_recv().is_err())
            );
            shell.read_with(cx, |s, _| {
                assert!(s.remote.mirrors.workers.is_empty());
                assert!(s.remote.mirrors.worker_errors.is_empty());
            });
        } else if outcome == "idle" {
            settle(cx, |cx| {
                shell.read_with(cx, |s, cx| {
                    !s.owner.read(cx).workspace_save_pending
                        && !s.workspaces.iter().any(|w| {
                            w.panes
                                .values()
                                .any(|p| p.read(cx).session.as_ref() == Some(&target))
                        })
                })
            });
            assert!(
                !cx.has_pending_prompt(),
                "idle mirror closes without Stop and close"
            );
        } else {
            settle(cx, |cx| cx.has_pending_prompt());
            assert_eq!(cx.pending_prompt().unwrap().0, "Stop and close?");
            if invalidate {
                shell.read_with(cx, |s, _| {
                    assert!(s.remote.mirrors.workers.is_empty());
                    assert!(s.remote.mirrors.worker_errors.is_empty());
                });
            }
            cx.simulate_prompt_answer("Cancel");
            cx.run_until_parked();
        }
        store.drain().wait().unwrap();
    }
    #[gpui::test]
    fn unpark_then_immediately_close_idle_mirror_does_not_prompt(cx: &mut gpui::TestAppContext) {
        unpark_then_close_case(cx, "idle");
    }
    #[gpui::test]
    fn unpark_then_immediately_close_busy_mirror_still_prompts(cx: &mut gpui::TestAppContext) {
        unpark_then_close_case(cx, "busy");
    }
    #[gpui::test]
    fn unpark_then_immediately_close_failed_summary_still_prompts(cx: &mut gpui::TestAppContext) {
        unpark_then_close_case(cx, "error");
    }
    #[gpui::test]
    fn unpark_summary_discards_changed_credentials_and_queued_close(cx: &mut gpui::TestAppContext) {
        unpark_then_close_case(cx, "credentials");
    }
    #[gpui::test]
    fn unpark_summary_discards_invalidated_revision(cx: &mut gpui::TestAppContext) {
        unpark_then_close_case(cx, "revision");
    }
    struct FindMoveCase {
        root: &'static str,
        source_mirror: bool,
        existing_mirror: bool,
        chat_workspace: &'static str,
        listed: bool,
        fresh_listed: bool,
    }
    impl Default for FindMoveCase {
        fn default() -> Self {
            Self {
                root: "/",
                source_mirror: false,
                existing_mirror: false,
                chat_workspace: "Garden",
                listed: true,
                fresh_listed: true,
            }
        }
    }
    fn find_move_case(cx: &mut gpui::TestAppContext, case: FindMoveCase) {
        use crate::find_sidebar::{
            FindOutcome, ResumeMode,
            tests::{install_running_remote_chat, shell_preview_actions},
        };
        let _test_app = crate::test_app::Cleanup::new(cx);
        let conversation = uuid::Uuid::new_v4().to_string();
        let tab = crate::chat::resume::tab(
            Path::new("/host/repo"),
            "legacy-root-tab".into(),
            Some(conversation.clone()),
        );
        let (root, shell, cx) = crate::h2_tests::fixture_with(cx, false, |file| {
            file["remote_agents"] = serde_json::json!([remote()]);
            let mut source = serde_json::json!({
                "name":"Orchard:remote", "abbrev":"OR", "dir":case.root, "color":"blue",
                "location":{"kind":"remote_agent", "remote_id":"mini", "workspace_id":case.root, "root":case.root},
                "tabs":[tab], "active_tab":0
            });
            if case.source_mirror {
                source["name"] = "Garden · Mac Mini".into();
                source[MIRROR] = "Garden".into();
            }
            file["workspaces"] = serde_json::json!([source]);
            if case.existing_mirror {
                let mut mirrors = WorkspacesFile::default();
                open_mirror(&mut mirrors, &remote(), &host()).unwrap();
                file["workspaces"]
                    .as_array_mut()
                    .unwrap()
                    .push(serde_json::to_value(&mirrors.workspaces[0]).unwrap());
            }
        });
        let state = root.path().join("iced");
        let store = gitterm_core::desktop_store::DesktopStore::open(&state).unwrap();
        let fake = std::sync::Arc::new(Fake {
            catalog: Some(if case.fresh_listed {
                vec![host()]
            } else {
                vec![]
            }),
            ..Default::default()
        });
        let mut running = chat();
        running.claude_session_id = conversation;
        running.workspace = case.chat_workspace.into();
        *fake.observations.lock().unwrap() = Some(vec![running.clone()]);
        cx.update(|_, cx| {
            cx.set_global(LiveWorkspaces(store.clone()));
            crate::chat::policy::install_live(
                gitterm_core::preview::service::ServiceContext::production(
                    &state,
                    "find-move-fixture",
                )
                .unwrap()
                .for_gpui_live(),
                cx,
            )
            .unwrap();
        });
        let id = shell.update_in(cx, |s, window, cx| {
            s.set_remote_client(fake.clone());
            s.remote.connections.insert(
                "mini".into(),
                crate::remote_shell::Connection::Connected {
                    capabilities: vec![
                        "workspaces".into(),
                        "claude_chat".into(),
                        "remote_tools_start".into(),
                    ],
                },
            );
            s.remote.mirrors.catalogs.insert(
                "mini".into(),
                Ok(Arc::new(if case.listed { vec![host()] } else { vec![] })),
            );
            // The fixture starts in Preview. Restore the legacy tab under Live with the fake port.
            for pane in s.workspace(WorkspaceId::fixture(1)).panes.values() {
                pane.update(cx, |pane, _| {
                    pane.content = crate::pane::PaneContent::Error("Restoring fixture chat".into());
                    pane.session = None;
                });
            }
            s.restore_live_workspace_sessions(WorkspaceId::fixture(1), window, cx);
            for pane in s.workspace(WorkspaceId::fixture(1)).panes.values() {
                let view = match &pane.read(cx).content {
                    crate::pane::PaneContent::PreviewChat(view) => Some(view.clone()),
                    _ => None,
                };
                if let Some(view) = view {
                    view.update(cx, |view, cx| view.load_saved_history(cx));
                }
            }
            install_running_remote_chat(s, "mini", running)
        });
        settle(cx, |cx| {
            !fake.stops.lock().unwrap().is_empty()
                && shell.read_with(cx, |s, cx| !s.owner.read(cx).workspace_save_pending)
        });
        let eligible = case.root == "/"
            && !case.source_mirror
            && !case.chat_workspace.is_empty()
            && case.listed;
        let action = shell.read_with(cx, |s, cx| {
            let (actions, note) = shell_preview_actions(s, &id, cx);
            assert_eq!(actions.len(), 1);
            if eligible {
                assert_eq!(actions[0].0, "Open Chat");
                assert!(note.contains("Orchard:remote"), "{note}");
                assert!(note.contains("moves to Garden · Mac Mini"), "{note}");
                assert_eq!(
                    actions[0].1,
                    FindOutcome::Resume {
                        id: id.clone(),
                        mode: ResumeMode::Chat
                    }
                );
            } else {
                assert_eq!(actions[0].0, "Go to Session");
                assert_eq!(actions[0].1, FindOutcome::Open { id: id.clone() });
            }
            actions[0].1.clone()
        });
        shell.update_in(cx, |s, window, cx| {
            let owner = s.find_owner(cx);
            s.find_outcome(&owner, &action, window, cx);
        });
        settle(cx, |cx| {
            shell.read_with(cx, |s, cx| !s.owner.read(cx).workspace_save_pending)
        });
        store.drain().wait().unwrap();
        let disk: WorkspacesFile =
            serde_json::from_slice(&std::fs::read(state.join("workspaces.json")).unwrap()).unwrap();
        if eligible && case.fresh_listed {
            assert!(disk.workspaces[0].tabs.is_empty());
            let mirror = disk
                .workspaces
                .iter()
                .find(|w| name(w) == Some("Garden"))
                .unwrap();
            assert_eq!(mirror.tabs.len(), 1);
            assert_eq!(
                mirror.tabs[0].chat_session_id.as_deref(),
                Some(id.id.as_str())
            );
            assert_eq!(mirror.active_tab, Some(0));
            shell.read_with(cx, |s, cx| {
                assert!(
                    s.owner.read(cx).error.is_none(),
                    "{:?}",
                    s.owner.read(cx).error
                );
                assert!(s.workspace(WorkspaceId::fixture(1)).sessions.is_empty());
                assert!(
                    s.owner
                        .read(cx)
                        .iced_workspace(WorkspaceId::fixture(1))
                        .unwrap()
                        .tabs
                        .is_empty()
                );
                let selected = s.active_workspace(cx).unwrap();
                assert_ne!(selected, WorkspaceId::fixture(1));
                assert!(s.workspace(selected).on_bar());
                assert_eq!(s.workspace(selected).sessions.len(), 1);
                let session = s.workspace(selected).active_session.unwrap();
                assert_eq!(
                    s.find_conversation(
                        s.workspace(selected),
                        &s.workspace(selected).sessions[0],
                        cx
                    ),
                    Some(id.clone())
                );
                assert_eq!(session, s.workspace(selected).sessions[0].id);
                assert_eq!(shell_preview_actions(s, &id, cx).0[0].0, "Go to Session");
            });
        } else {
            assert_eq!(disk.workspaces[0].tabs.len(), 1);
            assert_eq!(disk.workspaces.len(), 1 + usize::from(case.existing_mirror));
            shell.read_with(cx, |s, cx| {
                assert_eq!(s.active_workspace(cx), Some(WorkspaceId::fixture(1)));
                assert_eq!(s.workspace(WorkspaceId::fixture(1)).sessions.len(), 1);
                if eligible {
                    assert!(s.owner.read(cx).error.as_ref().unwrap().contains("missing"));
                }
            });
        }
        let shutdown = shell.read_with(cx, |s, cx| s.owner.read(cx).chat_shutdown.clone());
        shutdown.drain().unwrap();
        let mut ports = fake.stops.lock().unwrap();
        if eligible && case.fresh_listed {
            // Selection can attach before saved history finishes and reattaches the same tab.
            assert!(
                ports.len() >= 2,
                "the mirror must attach to the running chat"
            );
        } else {
            assert_eq!(ports.len(), 1);
        }
        for port in ports.iter_mut() {
            assert!(
                port.try_recv().is_err(),
                "moving or focusing must never send a command to the host chat"
            );
        }
        if eligible && case.fresh_listed {
            assert!(
                matches!(
                    ports[0].try_recv(),
                    Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
                ),
                "the old chat port must be detached"
            );
        }
    }
    #[gpui::test]
    fn find_moves_root_chat_to_new_mirror(cx: &mut gpui::TestAppContext) {
        find_move_case(cx, FindMoveCase::default());
    }
    #[gpui::test]
    fn find_moves_root_chat_to_existing_mirror(cx: &mut gpui::TestAppContext) {
        find_move_case(
            cx,
            FindMoveCase {
                existing_mirror: true,
                ..Default::default()
            },
        );
    }
    #[gpui::test]
    fn find_keeps_mirror_chat_in_its_session(cx: &mut gpui::TestAppContext) {
        find_move_case(
            cx,
            FindMoveCase {
                root: "/host/work",
                source_mirror: true,
                ..Default::default()
            },
        );
    }
    #[gpui::test]
    fn find_keeps_non_root_chat_in_its_session(cx: &mut gpui::TestAppContext) {
        find_move_case(
            cx,
            FindMoveCase {
                root: "/host/repo",
                ..Default::default()
            },
        );
    }
    #[gpui::test]
    fn find_keeps_chat_without_host_workspace_in_its_session(cx: &mut gpui::TestAppContext) {
        find_move_case(
            cx,
            FindMoveCase {
                chat_workspace: "",
                ..Default::default()
            },
        );
    }
    #[gpui::test]
    fn find_keeps_unlisted_host_chat_in_its_session(cx: &mut gpui::TestAppContext) {
        find_move_case(
            cx,
            FindMoveCase {
                listed: false,
                fresh_listed: false,
                ..Default::default()
            },
        );
    }
    #[gpui::test]
    fn find_move_revalidates_host_before_detaching(cx: &mut gpui::TestAppContext) {
        find_move_case(
            cx,
            FindMoveCase {
                fresh_listed: false,
                ..Default::default()
            },
        );
    }
    #[gpui::test]
    fn workspace_sheet_remote_groups_open_search_offline_browse_and_menu(
        cx: &mut gpui::TestAppContext,
    ) {
        let _app = crate::test_app::Cleanup::new(cx);
        use crate::remote_shell::Connection;
        use crate::workspace_sheet::{RemoteRowAction, WorkspaceSheetOutcome};
        use gitterm_core::work::catalog::ExistingWorkAction;
        let (root, shell, cx) = crate::h2_tests::fixture_with(cx, false, |file| {
            file["remote_agents"] = serde_json::json!([remote()]);
            let mut workspaces = (0..9).map(|i| serde_json::json!({"name":format!("Local {i}"),"abbrev":"L","dir":"/fixture/local","color":"blue","tabs":[]})).collect::<Vec<_>>();
            for (name, dir, active) in [
                ("Orchard", "/host/orchard", true),
                ("Chores", "/host/chores", false),
            ] {
                workspaces.push(serde_json::json!({"name":format!("{name} · Mac Mini"),"abbrev":"M","dir":dir,"color":"blue","active":active,"agent_workspace":name,"location":{"kind":"remote_agent","remote_id":"mini","workspace_id":name,"root":dir},"tabs":[],"parked": if active { serde_json::Value::Null } else { serde_json::json!({"note":"","parked_at":"2026-12-01T00:00:00Z"}) }}));
            }
            file["workspaces"] = workspaces.into();
        });
        let state = root.path().join("iced");
        let store = gitterm_core::desktop_store::DesktopStore::open(&state).unwrap();
        cx.update(|_, cx| {
            cx.set_global(LiveWorkspaces(store.clone()));
            crate::chat::policy::install_live(
                gitterm_core::preview::service::ServiceContext::production(
                    &state,
                    "sheet-remote-fixture",
                )
                .unwrap()
                .for_gpui_live(),
                cx,
            )
            .unwrap();
        });
        let mut chores = host();
        chores.name = "Chores".into();
        chores.dir = "/host/chores".into();
        chores.workspace_uid = Some("39000000-0000-4000-8000-000000000002".into());
        let mut orchard = host();
        orchard.name = "Orchard".into();
        orchard.dir = "/host/orchard".into();
        orchard.workspace_uid = Some("39000000-0000-4000-8000-000000000003".into());
        let mut study = host();
        study.name = "Local study".into();
        study.dir = "/host/study".into();
        study.agent_enabled = false;
        shell.update_in(cx, |s, _, cx| {
            let rows = vec![study, chores, orchard];
            s.remote
                .mirrors
                .catalogs
                .insert("mini".into(), Ok(Arc::new(rows.clone())));
            s.set_remote_client(std::sync::Arc::new(Fake {
                catalog: Some(rows),
                ..Default::default()
            }));
            // Supersede the fixture's in-flight Offline startup handshake.
            s.ensure_remote_connection("mini", true, cx);
        });
        settle(cx, |cx| {
            shell.read_with(cx, |s, _| {
                matches!(
                    s.remote.connections.get("mini"),
                    Some(Connection::Connected { .. })
                )
            })
        });
        shell.update_in(cx, |s, window, cx| {
            s.open_recent_work_sheet(window, cx);
        });
        settle(cx, |cx| {
            shell.read_with(cx, |s, _| !s.remote.mirrors.pending.contains("mini"))
        });
        crate::h2_tests::draw(cx);
        let sheet = shell.read_with(cx, |s, _| s.new_work_sheet.clone().unwrap());
        sheet.read_with(cx, |sheet, _| {
            let group = &sheet.remote_groups_for_test()[0];
            assert_eq!(group.status, "connected");
            assert_eq!(
                group
                    .rows
                    .iter()
                    .map(|r| r.name.as_str())
                    .collect::<Vec<_>>(),
                ["Orchard · Mac Mini", "Chores · Mac Mini", "Local study"]
            );
            assert!(matches!(
                group.rows[0].action,
                RemoteRowAction::Existing(ExistingWorkAction::Switch(_))
            ));
            assert!(matches!(
                group.rows[1].action,
                RemoteRowAction::Existing(ExistingWorkAction::Resume(_))
            ));
            assert!(matches!(group.rows[2].action, RemoteRowAction::OpenHost(_)));
            assert_eq!(group.rows[2].status, "on Mac Mini");
        });
        sheet.update_in(cx, |sheet, window, cx| {
            sheet.search_for_test("local", window, cx)
        });
        crate::h2_tests::draw(cx);
        sheet.read_with(cx, |sheet, _| {
            assert_eq!(sheet.matching_counts_for_test(), (9, vec![1]));
        });
        for connection in [None, Some(Connection::Unreachable)] {
            shell.update(cx, |s, cx| {
                s.remote.connections.remove("mini");
                if let Some(connection) = connection {
                    s.remote.connections.insert("mini".into(), connection);
                }
                s.refresh_sheet_remote_groups(cx);
            });
            sheet.read_with(cx, |sheet, _| {
                let group = &sheet.remote_groups_for_test()[0];
                assert!(matches!(group.status.as_str(), "offline" | "unreachable"));
                assert_eq!(group.rows.len(), 3);
                assert_eq!(group.rows[2].status, "stale");
                assert!(!group.browse);
            });
        }
        shell.update_in(cx, |s, window, cx| {
            s.remote
                .connections
                .insert("mini".into(), Connection::UpdateAgent);
            s.refresh_sheet_remote_groups(cx);
            let colors = crate::workspace_bar::Colors::new(true);
            let mut machines = crate::workspace_bar::repo_machines(&s.remote.remotes, colors);
            s.apply_machine_connections(&mut machines, colors);
            assert_eq!(
                machines[0].status.as_ref().unwrap().label,
                "Update agent on this Mac"
            );
            s.open_remote_workspace_chat(
                "mini",
                Some("Local study".into()),
                None,
                None,
                window,
                cx,
            );
            assert_eq!(
                s.owner.read(cx).error.as_deref(),
                Some("Update agent on this Mac to open its workspaces")
            );
        });
        sheet.read_with(cx, |sheet, _| {
            assert_eq!(
                sheet.remote_groups_for_test()[0].status,
                "Update agent on this Mac"
            );
        });
        shell.update_in(cx, |s, window, cx| {
            s.remote.connections.insert(
                "mini".into(),
                Connection::Connected {
                    capabilities: vec!["workspaces".into()],
                },
            );
            s.new_work_outcome(&WorkspaceSheetOutcome::Cancel, window, cx);
        });
        crate::h2_tests::draw(cx);
        crate::h2_tests::click(cx, "pstrip-all-workspaces");
        let menu = cx.debug_bounds("pstrip-all-workspaces-list").unwrap();
        cx.simulate_event(gpui::ScrollEvent {
            position: menu.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.), gpui::px(-500.))),
            ..Default::default()
        });
        crate::h2_tests::draw(cx);
        let item = cx.debug_bounds("pstrip-machine-open-1").unwrap();
        assert!(
            menu.contains(&item.center()),
            "remote menu item must be visible: {menu:?} {item:?}"
        );
        crate::h2_tests::click(cx, "pstrip-machine-open-1");
        crate::h2_tests::draw(cx);
        let list = cx.debug_bounds("workspace-sheet-list").unwrap();
        let header = cx.debug_bounds("workspace-sheet-remote-0").unwrap();
        assert!(
            header.top() >= list.top() && header.bottom() <= list.bottom(),
            "menu scrolls to the remote group: {header:?}, {list:?}"
        );
        crate::h2_tests::click(cx, "workspace-sheet-browse-0");
        shell.read_with(cx, |s, cx| {
            assert_eq!(
                s.folder_picker().unwrap().read(cx).machine().as_deref(),
                Some("mini")
            );
        });
        crate::h2_tests::click(cx, "folder-picker-cancel");
        let sheet = shell.read_with(cx, |s, _| s.new_work_sheet.clone().unwrap());
        sheet.update_in(cx, |sheet, window, cx| {
            sheet.search_for_test("Local study", window, cx)
        });
        crate::h2_tests::draw(cx);
        crate::h2_tests::click(cx, "workspace-sheet-remote-0-row-0");
        settle(cx, |cx| {
            shell.read_with(cx, |s, cx| !s.owner.read(cx).workspace_save_pending)
        });
        shell.read_with(cx, |s, cx| {
            assert!(s.new_work_sheet.is_none());
            let saved = s
                .owner
                .read(cx)
                .iced_workspace(s.active_workspace(cx).unwrap())
                .unwrap();
            assert_eq!(saved.name, "Local study · Mac Mini");
            assert!(!saved.extra.contains_key("agent_enabled"));
            assert_eq!(
                saved.location.as_ref().and_then(|_| name(saved)),
                Some("Local study")
            );
        });
        let disk: WorkspacesFile =
            serde_json::from_slice(&std::fs::read(state.join("workspaces.json")).unwrap()).unwrap();
        assert!(
            disk.workspaces
                .iter()
                .any(|w| w.name == "Local study · Mac Mini" && name(w) == Some("Local study"))
        );
        store.drain().wait().unwrap();
    }

    #[gpui::test]
    fn root_open_find_and_close_use_a_persistent_mirror(cx: &mut gpui::TestAppContext) {
        let _app = crate::test_app::Cleanup::new(cx);
        let (root, shell, cx) = crate::h2_tests::fixture_with(cx, false, |file| {
            file["remote_agents"] = serde_json::json!([remote()]);
            file["workspaces"] = serde_json::json!([{"name":"Mac Mini:remote","abbrev":"MM","dir":"/","color":"blue","location":{"kind":"remote_agent","remote_id":"mini","workspace_id":"/","root":"/"},"tabs":[]}]);
        });
        let state = root.path().join("iced");
        let store = gitterm_core::desktop_store::DesktopStore::open(&state).unwrap();
        let mut catalog_workspace = host();
        catalog_workspace.dir = "/host".into();
        let fake = std::sync::Arc::new(Fake {
            catalog: Some(vec![catalog_workspace]),
            ..Default::default()
        });
        assert!(
            shell
                .read_with(cx, |s, cx| s.mirror_root(WorkspaceId::fixture(1), cx))
                .is_none()
        );
        cx.update(|_, cx| {
            cx.set_global(LiveWorkspaces(store.clone()));
            crate::chat::policy::install_live(
                gitterm_core::preview::service::ServiceContext::production(
                    &state,
                    "mirror-fixture",
                )
                .unwrap()
                .for_gpui_live(),
                cx,
            )
            .unwrap();
        });
        shell.update_in(cx, |s, _, cx| {
            s.set_remote_client(fake.clone());
            s.remote.connections.insert(
                "mini".into(),
                crate::remote_shell::Connection::Connected {
                    capabilities: vec![
                        "workspaces".into(),
                        "claude_chat".into(),
                        "remote_tools_start".into(),
                    ],
                },
            );
            assert_eq!(
                s.mirror_root(WorkspaceId::fixture(1), cx).as_deref(),
                Some("mini")
            );
            s.remote.mirrors.catalogs.insert(
                "mini".into(),
                Ok(Arc::new(fake.list_workspaces(&remote()).unwrap())),
            );
        });
        settle(cx, |cx| {
            shell.read_with(cx, |s, _| s.remote.mirrors.catalogs.contains_key("mini"))
        });
        let disk: WorkspacesFile =
            serde_json::from_slice(&std::fs::read(state.join("workspaces.json")).unwrap()).unwrap();
        assert_eq!(disk.workspaces.len(), 1);
        shell.update_in(cx, |s, w, cx| {
            s.open_host_workspace("mini", "Garden", w, cx)
        });
        settle(cx, |cx| {
            shell.read_with(cx, |s, cx| {
                !s.owner.read(cx).workspace_save_pending && s.workspaces.len() == 2
            })
        });
        let mirror = shell.read_with(cx, |s, cx| {
            assert!(
                s.owner.read(cx).error.is_none(),
                "{:?}",
                s.owner.read(cx).error
            );
            s.active_workspace(cx).unwrap()
        });
        let target = shell.read_with(cx, |s, cx| {
            s.workspace(mirror)
                .panes
                .values()
                .find_map(|p| match &p.read(cx).content {
                    crate::pane::PaneContent::PreviewChat(c) => Some(c.read(cx).target()),
                    _ => None,
                })
                .unwrap()
        });
        use gitterm_core::remote::protocol::v6::{self as pb, attention_watch_event::Event};
        let wire = crate::notifications::tests::install_mirror_watch(&shell, "mini", cx);
        let row = |running| {
            Event::Session(pb::SessionAttention {
                session_uid: target.session_uid.clone(),
                workspace_uid: host().workspace_uid.unwrap(),
                running,
                ..Default::default()
            })
        };
        // Mirror state alone must warn, even before a live turn was replayed.
        wire.emit(row(true));
        settle(cx, |cx| {
            shell.read_with(cx, |s, cx| {
                s.owner
                    .read(cx)
                    .notification_session_running(mirror, &target.session_uid)
            })
        });
        wire.fail_watch(tonic::Status::unavailable("fixture reconnect"));
        settle(cx, |cx| {
            shell.read_with(cx, |s, cx| {
                s.owner.read(cx).attention_status(mirror) == Some("Agent unavailable")
            })
        });
        shell.update_in(cx, |s, w, cx| s.close_target(&target, w, cx));
        assert_eq!(cx.pending_prompt().unwrap().0, "Stop and close?");
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        assert!(
            fake.stops
                .lock()
                .unwrap()
                .iter_mut()
                .all(|rx| rx.try_recv().is_err())
        );
        settle(cx, |cx| {
            shell.read_with(cx, |s, cx| {
                s.owner.read(cx).attention_status(mirror).is_none()
            })
        });
        wire.emit(row(false));
        settle(cx, |cx| {
            shell.read_with(cx, |s, cx| {
                !s.owner
                    .read(cx)
                    .notification_session_running(mirror, &target.session_uid)
            })
        });
        shell.update_in(cx, |s, w, cx| {
            s.remote.mirrors.workers.insert(
                worker_key(&remote(), "Garden"),
                WorkerRows::from_rows(vec![WorkerSummary {
                    parent_session_uid: target.session_uid.clone(),
                    delegation_status: "running".into(),
                    ..Default::default()
                }]),
            );
            s.close_target(&target, w, cx);
        });
        assert!(cx.has_pending_prompt(), "idle mirror with a worker warns");
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        shell.update_in(cx, |s, w, cx| {
            s.remote
                .mirrors
                .worker_errors
                .remove(&worker_key(&remote(), "Garden"));
            s.remote
                .mirrors
                .workers
                .insert(worker_key(&remote(), "Garden"), WorkerRows::default());
            s.close_target(&target, w, cx);
        });
        settle(cx, |cx| {
            shell.read_with(cx, |s, cx| !s.owner.read(cx).workspace_save_pending)
        });
        let mut shutdowns = 0;
        settle(cx, |_| {
            for rx in fake.stops.lock().unwrap().iter_mut() {
                while let Ok(command) = rx.try_recv() {
                    assert!(matches!(
                        command,
                        gitterm_core::chat::types::HarnessCommand::CloseTab
                    ));
                    shutdowns += 1;
                }
            }
            shutdowns > 0
        });
        assert_eq!(shutdowns, 1);
        *fake.observations.lock().unwrap() = Some(vec![]);
        wire.emit(Event::ClosedSessionUid(target.session_uid.clone()));
        cx.run_until_parked();
        let disk: WorkspacesFile =
            serde_json::from_slice(&std::fs::read(state.join("workspaces.json")).unwrap()).unwrap();
        let w = disk
            .workspaces
            .iter()
            .find(|w| name(w) == Some("Garden"))
            .unwrap();
        assert!(w.tabs.is_empty());
        assert!(suppression_ids(w).is_empty());
        let home = root.path().join("find-home");
        let project = home.join(".claude/projects/fixture");
        std::fs::create_dir_all(&project).unwrap();
        let id = chat().claude_session_id;
        std::fs::write(
            project.join(format!("{id}.jsonl")),
            serde_json::json!({
                "type": "user", "cwd": "/host/repo", "message": {"role":"user", "content":"Garden"}
            })
            .to_string(),
        )
        .unwrap();
        let (_runtime, _find) = crate::find_sidebar::tests::attach_find_fixture(
            cx,
            &root.path().join("find-agent"),
            &home,
            Default::default(),
            true,
        );
        shell.update_in(cx, |s, window, cx| {
            if let Some(crate::remote_shell::Connection::Connected { capabilities }) =
                s.remote.connections.get_mut("mini")
            {
                capabilities.push(gitterm_core::remote::find::EXACT_CAPABILITY.into());
            }
            s.open_find_sidebar(window, cx);
            let mut filter = s.find_state.borrow().filter().clone();
            filter.scope = gitterm_core::chats::ChatScope::Everywhere;
            s.reduce_find(
                gitterm_core::find::state::Intent::SetFilter(filter),
                window,
                cx,
            );
        });
        let conversation = gitterm_core::chats::ChatRef::new(Some("mini"), &id);
        settle(cx, |cx| {
            shell.read_with(cx, |s, _| {
                s.find_state.borrow().row(&conversation).is_some()
            })
        });
        let entry = shell.read_with(cx, |s, _| {
            s.find_state.borrow().row(&conversation).unwrap().clone()
        });
        shell.update_in(cx, |s, w, cx| s.open_find_remote_chat("mini", entry, w, cx));
        settle(cx, |cx| {
            shell.read_with(cx, |s, cx| !s.owner.read(cx).workspace_save_pending)
        });
        let disk: WorkspacesFile =
            serde_json::from_slice(&std::fs::read(state.join("workspaces.json")).unwrap()).unwrap();
        let w = disk
            .workspaces
            .iter()
            .find(|w| name(w) == Some("Garden"))
            .unwrap();
        assert_eq!(w.tabs.len(), 1);
        assert!(suppression_ids(w).is_empty());

        assert_ne!(
            w.tabs[0].session_uid.as_deref(),
            Some(target.session_uid.as_str())
        );

        // Adoption receives the resumed chat's fresh caller identity.
        let mut resumed = chat();
        resumed.session_uid = w.tabs[0].session_uid.clone().unwrap();
        resumed.chat_id = "resumed-handle".into();
        let chat = move || resumed.clone();

        // Closing before the first saved observation also leaves no suppression.
        let unsaved = shell.update_in(cx, |s, w, cx| {
            s.new_claude_chat(None, w, cx);
            assert!(
                s.owner.read(cx).error.is_none(),
                "{:?}",
                s.owner.read(cx).error
            );
            let sid = s.workspace(mirror).active_session.unwrap();
            s.workspace(mirror).panes[&crate::session_pane_id(sid)]
                .read(cx)
                .session
                .clone()
                .unwrap()
        });
        assert_ne!(unsaved.session_uid, chat().session_uid);
        shell.update_in(cx, |s, w, cx| s.close_target(&unsaved, w, cx));
        settle(cx, |cx| {
            shell.read_with(cx, |s, cx| !s.owner.read(cx).workspace_save_pending)
        });
        let disk: WorkspacesFile =
            serde_json::from_slice(&std::fs::read(state.join("workspaces.json")).unwrap()).unwrap();
        assert!(
            suppression_ids(
                disk.workspaces
                    .iter()
                    .find(|w| name(w) == Some("Garden"))
                    .unwrap()
            )
            .is_empty()
        );

        // A completed adoption save whose publication was deferred is republished.
        settle(cx, |cx| {
            shell.read_with(cx, |s, _| s.remote.mirrors.pending.is_empty())
        });
        let mut second = chat();
        let second_uid = "10000000-0000-4000-8000-000000000002";
        second.session_uid = second_uid.into();
        second.chat_id = "second-handle".into();
        second.claude_session_id = "second-claude".into();
        *fake.observations.lock().unwrap() = Some(vec![chat(), second]);
        // Reproduce a completed disk save whose publication was deferred.
        let observed = chat();
        store
            .transact_workspaces(move |file| {
                let i = file
                    .workspaces
                    .iter()
                    .position(|w| name(w) == Some("Garden"))
                    .unwrap();
                let mut second = observed.clone();
                second.session_uid = second_uid.into();
                second.chat_id = "second-handle".into();
                second.claude_session_id = "second-claude".into();
                poll(&mut file.workspaces[i], &[observed, second]);
                Ok(())
            })
            .wait()
            .unwrap();
        assert_eq!(
            shell.read_with(cx, |s, cx| s
                .owner
                .read(cx)
                .iced_workspace(mirror)
                .unwrap()
                .tabs
                .len()),
            1
        );
        shell.update_in(cx, |s, _, cx| {
            let Some(crate::remote_shell::Connection::Connected { capabilities }) =
                s.remote.connections.get_mut("mini")
            else {
                panic!("expected a connected mirror host");
            };
            capabilities.push("worker_summaries".into());
            s.owner.update(cx, |o, cx| o.finish_workspace_save(cx));
            wire.emit(Event::Session(pb::SessionAttention {
                session_uid: second_uid.into(),
                workspace_uid: host().workspace_uid.unwrap(),
                ..Default::default()
            }));
        });
        settle(cx, |cx| {
            shell.read_with(cx, |s, cx| {
                s.owner.read(cx).iced_workspace(mirror).unwrap().tabs.len() == 2
            })
        });
        shell.read_with(cx, |s, cx| {
            assert_eq!(
                s.owner.read(cx).iced_workspace(mirror).unwrap().tabs.len(),
                2
            );
            assert!(s.workspace(mirror).panes.values().any(|pane| {
                pane.read(cx)
                    .session
                    .as_ref()
                    .is_some_and(|target| target.session_uid == second_uid)
            }));
        });
        assert!(
            fake.summary_requests.lock().unwrap().is_empty(),
            "republishing a chat snapshot must not request worker summaries"
        );

        // F3/F4/F5: folder fallback can reuse a mirror, and both running and
        // historical Find opens select the requested conversation without stale handles.
        let mut unscoped = chat();
        unscoped.workspace.clear();
        unscoped.claude_session_id = "unscoped-id".into();
        unscoped.chat_id = "unscoped-handle".into();
        unscoped.session_uid = "10000000-0000-4000-8000-000000000003".into();
        unscoped.cwd = "/host/work/nested".into();
        *fake.observations.lock().unwrap() = Some(vec![unscoped]);
        for id in ["unscoped-id", "historical-id"] {
            if id == "historical-id" {
                *fake.observations.lock().unwrap() = Some(vec![]);
            }
            let entry = gitterm_core::chats::ChatIndexEntry {
                id: id.into(),
                backend: gitterm_core::chats::ChatBackend::Claude,
                path: "/host/chat.jsonl".into(),
                cwd: "/host/work/nested".into(),
                repo_root: None,
                is_worktree: false,
                branch: None,
                title: id.into(),
                latest: None,
                mtime: std::time::SystemTime::UNIX_EPOCH,
                size: 0,
                dead_cwd: false,
                facts: None,
                root_id: None,
            };
            shell.update_in(cx, |s, w, cx| s.open_find_remote_chat("mini", entry, w, cx));
            settle(cx, |cx| {
                shell.read_with(cx, |s, cx| !s.owner.read(cx).workspace_save_pending)
            });
            shell.read_with(cx, |s, cx| {
                assert_eq!(s.active_workspace(cx), Some(mirror));
                let sid = s.workspace(mirror).active_session.unwrap();
                let pane = s.workspace(mirror).panes[&crate::session_pane_id(sid)].read(cx);
                let crate::pane::PaneContent::PreviewChat(chat) = &pane.content else {
                    panic!("Find did not select a chat");
                };
                assert_eq!(chat.read(cx).chat_session_id().as_deref(), Some(id));
            });
        }
        let disk: WorkspacesFile =
            serde_json::from_slice(&std::fs::read(state.join("workspaces.json")).unwrap()).unwrap();
        let mirror_saved = disk
            .workspaces
            .iter()
            .find(|w| name(w) == Some("Garden"))
            .unwrap();
        assert!(
            mirror_saved
                .tabs
                .iter()
                .all(|t| !t.extra.contains_key(crate::local_agent::CHAT_ID))
        );
        shell.update_in(cx, |s, _, cx| {
            s.remote.connections.insert(
                "mini".into(),
                crate::remote_shell::Connection::Connected {
                    capabilities: vec!["claude_chat".into()],
                },
            );
            assert_eq!(
                s.mirror_root(WorkspaceId::fixture(1), cx).as_deref(),
                Some("mini"),
                "the host view remains available to show the update state",
            );
            s.remote
                .connections
                .insert("mini".into(), crate::remote_shell::Connection::Unreachable);
            assert_eq!(
                s.mirror_root(WorkspaceId::fixture(1), cx).as_deref(),
                Some("mini"),
                "the host view keeps its identity when the host goes offline",
            );
        });
    }
    #[test]
    fn remote_work_uses_host_status_and_never_local_workers() {
        let mut file = WorkspacesFile::default();
        let i = open_mirror(&mut file, &remote(), &host()).unwrap();
        let source = crate::remote_client::source::RemoteSource {
            spec: crate::remote_client::source::Spec {
                remote: remote(),
                workspace_id: "Garden".into(),
                root: "/host/work".into(),
            },
            client: std::sync::Arc::new(Fake::default()),
            content: None,
            task_checkout: None,
        };
        let data =
            crate::data::IcedWorkData::read_remote(1, &file.workspaces[i], Some(&source)).unwrap();
        assert_eq!(data.facts.repos.len(), 1);
        assert!(!data.facts.repos[0].local);
        assert!(data.tasks.is_empty());
        let mut state = gitterm_core::work::state::State::default();
        data.apply(&mut state);
        assert_eq!(
            state.pane(1).unwrap().branches[0].owned.branch.as_deref(),
            Some("host-branch")
        );
    }
    #[test]
    fn remote_find_uses_the_most_specific_admitted_workspace() {
        let mut outer = host();
        outer.dir = "/host".into();
        outer.repos.clear();
        outer.workspace_uid = Some("outer".into());
        let mut inner = host();
        inner.dir = "/host/repo".into();
        inner.workspace_uid = Some("inner".into());
        let catalog = [outer, inner];
        assert_eq!(
            host_workspace_key(
                workspace_containing(&catalog, Path::new("/host/repo/nested"), "Mac Mini").unwrap()
            ),
            "inner",
        );
        assert!(
            workspace_containing(&catalog, Path::new("/elsewhere/repo"), "Mac Mini")
                .unwrap_err()
                .contains("needs a workspace on Mac Mini")
        );
        assert_eq!(
            host_workspace_key(unique(&catalog, "inner").unwrap()),
            "inner"
        );
        assert!(unique(&catalog, &catalog[0].name).is_err());
    }
}
