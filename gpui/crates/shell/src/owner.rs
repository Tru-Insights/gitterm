use crate::repo_client;
#[cfg(test)]
use crate::workspace_status::Command;
use crate::{
    workspace_config::{
        LiveCloseReceipt, LiveWorkspaceSaved, WorkspaceAcknowledgement, WorkspaceStore,
    },
    workspace_status::{Intent, WorkspaceStatus},
};
use gitterm_core::remote::{
    protocol::v6::{self as pb, repo_checkout_event::Update as CheckoutUpdate},
    repo::Scope,
};
#[cfg(test)]
use gitterm_core::runtime::{StatusOutcome, StatusRuntime};
use gpui::*;
use std::{
    path::PathBuf,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

struct StatusWatch {
    watch: repo_client::Watch,
    _delivery: Task<()>,
    state: gitterm_core::status::GitStatusState,
    revision: Option<u64>,
    review_revision: u64,
    root: PathBuf,
    #[cfg(test)]
    agent_stream_id: Option<String>,
}

pub(crate) struct RepoStatusChanged {
    pub workspace: crate::WorkspaceId,
    pub branch_changed: bool,
}

type CommittedRename = Arc<OnceLock<(u64, gitterm_core::workspace_config::WorkspaceConfig)>>;

struct PendingRename {
    workspace: crate::WorkspaceId,
    committed: CommittedRename,
    acknowledged: bool,
}

/// Process/window owner. Dock panels hold read handles only. The executor and
/// outcome bridge survive every dock close, move, hide and reconstruction.
pub struct WorkspaceOwner {
    pub(crate) worktree_operations: crate::pane::git_view::WorktreeOperations,
    /// Startup park metadata blocks PTY construction until explicit resume.
    pub(crate) stopped_workspaces: std::collections::HashSet<crate::data::WorkspaceId>,
    pub(crate) notifications: Option<crate::notifications::Notifications>,
    pub model: WorkspaceStatus,
    pub error: Option<String>,
    workspace_recovery_notice: Option<String>,
    /// Each host's standing problem, by remote id. Kept apart from `error`,
    /// which every catalog publication replaces.
    host_notices: std::collections::BTreeMap<String, HostNotice>,
    pub(crate) workspace_save_pending: bool,
    pending_catalog_visibility: std::collections::HashSet<crate::WorkspaceId>,
    pub(crate) workspace_save_generation: Arc<AtomicU64>,
    pub(crate) chat_shutdown: Arc<crate::chat::RuntimeShutdown>,
    _chat_quit: Subscription,
    mounted_callers: std::collections::HashMap<
        crate::WorkspaceId,
        std::collections::HashMap<String, crate::SessionId>,
    >,
    pub(crate) chats: std::collections::HashMap<String, Entity<crate::chat::ChatPane>>,
    pub files: std::collections::HashMap<crate::data::WorkspaceId, crate::files::FileTree>,
    file_jobs: crate::files::FileJobs,
    file_disconnect: Option<Task<()>>,
    files_workspace: Option<crate::WorkspaceId>,
    pub(crate) source_client: Arc<dyn crate::remote_client::RemoteClient>,
    pub(crate) remote_content:
        std::collections::HashMap<String, Arc<crate::content::client::RemoteContent>>,
    pub(crate) reviews: std::collections::HashMap<
        crate::data::WorkspaceId,
        Entity<gitterm_gpui_review::ReviewView>,
    >,
    file_sender: tokio::sync::mpsc::UnboundedSender<crate::files::Outcome>,
    git_visible: bool,
    review_loads:
        std::collections::HashMap<crate::data::WorkspaceId, crate::review_reload::ReviewReload>,
    review_workers: Arc<std::sync::Mutex<ReviewWorkers>>,
    store: Option<WorkspaceStore>,
    publication_order: u64,
    full_publication_order: u64,
    pending_rename: Option<PendingRename>,
    catalog_refresh_pending: bool,
    repo_watches: std::collections::HashMap<PathBuf, StatusWatch>,
    repo_workspace: Option<crate::WorkspaceId>,
    repo_authority: Option<(String, String)>,
    pub(crate) repo_scope_generation: u64,
    repo_capable: Option<bool>,
    repo_selected: Option<PathBuf>,
    #[cfg(test)]
    jobs: Arc<StatusRuntime>,
    #[cfg(test)]
    status_contexts: std::collections::HashMap<crate::data::WorkspaceId, u64>,
    #[cfg(test)]
    status_requests:
        std::collections::HashMap<gitterm_core::runtime::JobId, (crate::data::WorkspaceId, u64)>,
    executor: Option<Arc<tokio::runtime::Runtime>>,
    _tasks: Vec<Task<()>>,
    _quit: Option<Subscription>,
}
struct HostNotice {
    message: String,
    dismissed: bool,
}

pub(crate) struct WorkspaceRecoveryNotice;
impl EventEmitter<WorkspaceRecoveryNotice> for WorkspaceOwner {}

pub(crate) struct LocalCatalogVisibilityChanged(pub Vec<crate::WorkspaceId>);
impl EventEmitter<LocalCatalogVisibilityChanged> for WorkspaceOwner {}

pub(crate) struct LocalCatalogReconnected;
impl EventEmitter<LocalCatalogReconnected> for WorkspaceOwner {}

pub(crate) struct WorkspaceSaveFinished;
impl EventEmitter<WorkspaceSaveFinished> for WorkspaceOwner {}

pub(crate) enum BottomTabTarget {
    CatalogId(String),
    LegacyPath(PathBuf, usize),
}

impl WorkspaceOwner {
    pub(crate) fn notice(&self) -> Option<&str> {
        self.workspace_recovery_notice
            .as_deref()
            .or(self.error.as_deref())
            .or_else(|| self.shown_host_notice().map(|notice| &*notice.message))
    }

    fn shown_host_notice(&self) -> Option<&HostNotice> {
        self.host_notices.values().find(|notice| !notice.dismissed)
    }

    /// Replaces a host's notice and returns whether it changed. A dismissed
    /// notice stays dismissed while polls keep reporting the same message.
    pub(crate) fn set_host_notice(&mut self, host: &str, message: Option<String>) -> bool {
        if self.host_notices.get(host).map(|notice| &notice.message) == message.as_ref() {
            return false;
        }
        match message {
            Some(message) => {
                let notice = HostNotice {
                    message,
                    dismissed: false,
                };
                self.host_notices.insert(host.to_owned(), notice);
            }
            None => {
                self.host_notices.remove(host);
            }
        }
        true
    }

    /// Forgets hosts that are no longer configured.
    pub(crate) fn retain_host_notices(&mut self, configured: impl Fn(&str) -> bool) -> bool {
        let before = self.host_notices.len();
        self.host_notices.retain(|host, _| configured(host));
        self.host_notices.len() != before
    }

    pub(crate) fn dismiss_notice(&mut self) {
        if self.workspace_recovery_notice.take().is_some() || self.error.take().is_some() {
            return;
        }
        if let Some(notice) = self
            .host_notices
            .values_mut()
            .find(|notice| !notice.dismissed)
        {
            notice.dismissed = true;
        }
    }

    pub(crate) fn watch_workspace_recovery(
        &mut self,
        mut notices: tokio::sync::mpsc::UnboundedReceiver<String>,
        cx: &mut Context<Self>,
    ) {
        self._tasks.push(cx.spawn(async move |owner, cx| {
            while let Some(notice) = notices.recv().await {
                if owner
                    .update(cx, |owner, cx| {
                        owner.workspace_recovery_notice = Some(notice);
                        cx.emit(WorkspaceRecoveryNotice);
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
    }

    pub(crate) fn watch_local_catalog(
        &mut self,
        root: PathBuf,
        mut updates: tokio::sync::watch::Receiver<gitterm_core::desktop_store::CatalogUpdate>,
        cx: &mut Context<Self>,
    ) {
        self._tasks.push(cx.spawn(async move |owner, cx| {
            let mut stale = false;
            loop {
                let update = updates.borrow_and_update().clone();
                if owner
                    .update(cx, |owner, cx| match update {
                        Ok(Some((order, document))) => {
                            if order > owner.full_publication_order {
                                let prior: Vec<_> = owner
                                    .iced_catalog()
                                    .into_iter()
                                    .flat_map(|catalog| catalog.all())
                                    .map(|(id, row)| (id, row.active))
                                    .collect();
                                if owner.apply_desktop_ack(&root, (order, (*document).clone()), cx)
                                {
                                    let changed = prior
                                        .into_iter()
                                        .filter_map(|(id, active)| {
                                            owner
                                                .iced_workspace(id)
                                                .filter(|row| row.active != active)
                                                .map(|_| id)
                                        })
                                        .collect::<Vec<_>>();
                                    if owner.workspace_save_pending {
                                        owner.pending_catalog_visibility.extend(changed);
                                    } else if !changed.is_empty() {
                                        cx.emit(LocalCatalogVisibilityChanged(changed));
                                    }
                                }
                            }
                            if stale {
                                owner.workspace_recovery_notice = None;
                                cx.emit(WorkspaceRecoveryNotice);
                                cx.emit(LocalCatalogReconnected);
                                stale = false;
                            }
                        }
                        Ok(None) => {}
                        Err(error) => {
                            stale = true;
                            let notice = format!("This Mac’s workspaces are stale. {error}");
                            if owner.workspace_recovery_notice.as_ref() != Some(&notice) {
                                owner.workspace_recovery_notice = Some(notice);
                                cx.emit(WorkspaceRecoveryNotice);
                            }
                        }
                    })
                    .is_err()
                    || updates.changed().await.is_err()
                {
                    break;
                }
            }
        }));
    }

    pub fn new(
        model: WorkspaceStatus,
        store: Option<WorkspaceStore>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with_executor(model, store, cx, || {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
        })
    }
    fn new_with_executor(
        model: WorkspaceStatus,
        store: Option<WorkspaceStore>,
        cx: &mut Context<Self>,
        create_executor: impl FnOnce() -> std::io::Result<tokio::runtime::Runtime>,
    ) -> Self {
        if let Some(catalog) = store.as_ref().and_then(|store| store.iced.as_ref()) {
            cx.set_global(crate::work_sidebar::IcedWorkSource {
                config: catalog.source.clone(),
                workspaces: catalog.shared_open(),
                repos: catalog.repos.clone(),
                owner: cx.entity().downgrade(),
            });
        }
        #[cfg(test)]
        let (jobs, mut receiver) = StatusRuntime::new();
        #[cfg(test)]
        let jobs = Arc::new(jobs);
        let mut startup_error = None;
        let executor = store.as_ref().and_then(|_| match create_executor() {
            Ok(executor) => Some(Arc::new(executor)),
            Err(error) => {
                let error = format!("Create GPUI status executor: {error}");
                eprintln!("{error}");
                startup_error = Some(error);
                None
            }
        });
        let (file_sender, mut file_receiver) =
            tokio::sync::mpsc::unbounded_channel::<crate::files::Outcome>();
        let tasks = vec![cx.spawn(async move |owner, cx| {
            while let Some(outcome) = file_receiver.recv().await {
                if owner
                    .update(cx, |owner, cx| {
                        let workspace = outcome.request.workspace;
                        let success = outcome.result.is_ok();
                        if owner
                            .files
                            .get_mut(&workspace)
                            .is_some_and(|tree| tree.complete(outcome))
                            && owner.model.active() == Some(workspace)
                        {
                            if success {
                                owner.watch_files(workspace, cx);
                            }
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })];
        #[cfg(test)]
        let mut tasks = tasks;
        let review_workers = Arc::new(std::sync::Mutex::new(ReviewWorkers::default()));
        let mut quit = None;
        let managed_shutdown = cx.try_global::<crate::lifetime::Barrier>().is_some();
        if executor.is_some() {
            #[cfg(test)]
            tasks.push(cx.spawn(async move |owner, cx| {
                while let Some(outcome) = receiver.recv().await {
                    if owner
                        .update(cx, |owner, cx| match outcome {
                            StatusOutcome::Completed { job, snapshot } => {
                                if let Some((workspace, context)) =
                                    owner.status_requests.remove(&job)
                                {
                                    owner.complete_context_status(workspace, context, snapshot, cx);
                                }
                            }
                            StatusOutcome::Cancelled { job, .. } => {
                                owner.status_requests.remove(&job);
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }));
            #[cfg(test)]
            let shutdown = jobs.clone();
            let workers = review_workers.clone();
            quit = Some(cx.on_app_quit(move |_, _| {
                #[cfg(test)]
                let shutdown = shutdown.clone();
                let workers = match crate::lock(&workers, "Close review workers") {
                    Ok(mut workers) => {
                        workers.closed = true;
                        if managed_shutdown {
                            Vec::new()
                        } else {
                            std::mem::take(&mut workers.jobs)
                        }
                    }
                    Err(_) => Vec::new(),
                };
                #[cfg(test)]
                shutdown.close();
                async move {
                    #[cfg(test)]
                    if !managed_shutdown {
                        shutdown.teardown().await;
                    }
                    for worker in workers {
                        let _ = worker.await;
                    }
                }
            }));
        }
        let chat_shutdown = crate::chat::RuntimeShutdown::new();
        if let Some(barrier) = cx.try_global::<crate::lifetime::Barrier>() {
            let chats = chat_shutdown.clone();
            barrier.register("chat-runtimes", move || chats.drain());
            #[cfg(test)]
            let jobs = jobs.clone();
            let workers = review_workers.clone();
            let executor = executor.clone();
            barrier.register("status-review-jobs", move || {
                let workers = {
                    let mut workers = crate::lock(&workers, "Drain review workers")
                        .map_err(anyhow::Error::msg)?;
                    workers.closed = true;
                    std::mem::take(&mut workers.jobs)
                };
                if let Some(executor) = executor {
                    executor.block_on(async {
                        #[cfg(test)]
                        jobs.teardown().await;
                        for worker in workers {
                            if let Err(error) = worker.await
                                && !error.is_cancelled()
                            {
                                return Err(anyhow::Error::from(error));
                            }
                        }
                        Ok::<_, anyhow::Error>(())
                    })?;
                }
                Ok(())
            });
        }
        let chat_quit = cx.on_app_quit(|owner: &mut Self, cx| {
            owner.chat_shutdown.begin_quit();
            for chat in owner.chats.values() {
                chat.update(cx, |chat, cx| chat.quit_runtime(cx));
            }
            if cx.try_global::<crate::lifetime::Barrier>().is_none()
                && let Err(error) = owner.chat_shutdown.drain()
            {
                eprintln!("Drain preview Claude runtimes on quit: {error:#}");
            }
            std::future::ready(())
        });
        let notifications = crate::chat::policy::is_live(cx)
            .then(|| crate::notifications::Notifications::new(Instant::now()));
        Self {
            worktree_operations: Default::default(),
            notifications,
            stopped_workspaces: Default::default(),
            model,
            files: Default::default(),
            reviews: Default::default(),
            file_jobs: Default::default(),
            file_disconnect: None,
            files_workspace: None,
            #[cfg(not(test))]
            source_client: Arc::new(crate::remote_client::AgentClient::for_app(cx)),
            #[cfg(test)]
            source_client: Arc::new(crate::remote_client::Offline),
            remote_content: Default::default(),
            file_sender,
            error: startup_error,
            workspace_recovery_notice: None,
            host_notices: Default::default(),
            workspace_save_pending: false,
            pending_catalog_visibility: Default::default(),
            workspace_save_generation: Arc::default(),
            chats: Default::default(),
            mounted_callers: Default::default(),
            chat_shutdown,
            _chat_quit: chat_quit,
            store,
            publication_order: 0,
            full_publication_order: 0,
            pending_rename: None,
            catalog_refresh_pending: false,
            repo_watches: Default::default(),
            repo_workspace: None,
            repo_authority: None,
            repo_scope_generation: 0,
            repo_capable: None,
            repo_selected: None,
            #[cfg(test)]
            jobs,
            #[cfg(test)]
            status_contexts: Default::default(),
            #[cfg(test)]
            status_requests: Default::default(),
            executor,
            _tasks: tasks,
            _quit: quit,
            git_visible: false,
            review_loads: Default::default(),
            review_workers,
        }
    }
    pub(crate) fn running_work_chats(&self, cx: &App) -> Vec<(PathBuf, Option<String>)> {
        self.chats
            .iter()
            .filter_map(|(uid, chat)| {
                let chat = chat.read(cx);
                if !chat.is_working(cx) {
                    return None;
                }
                let target = chat.target();
                let saved_tab = chat
                    .tab_context()
                    .and_then(|(workspace, session)| self.iced_tab(workspace, session));
                let dir = saved_tab
                    .map(|tab| PathBuf::from(tab.repo_dir.as_ref().unwrap_or(&tab.dir)))
                    .or_else(|| {
                        self.store
                            .as_ref()?
                            .chats
                            .iter()
                            .find(|chat| &chat.uid == uid)
                            .map(|chat| chat.cwd.clone())
                    })?;
                Some((dir, target.task_id))
            })
            .collect()
    }

    pub(crate) fn layout_key(
        &self,
        saved: &gitterm_core::workspace_config::WorkspaceConfig,
    ) -> String {
        self.store
            .as_ref()
            .map(|store| store.layout_key(saved))
            .unwrap_or_else(|| crate::workspace_config::iced_layout_key(saved))
    }
    pub(crate) fn iced_sessions(&self, id: crate::WorkspaceId) -> Vec<crate::data::Session> {
        let Some(catalog) = self.iced_catalog() else {
            return vec![];
        };
        let Some(saved) = catalog.get(id) else {
            return vec![];
        };
        crate::data::iced_sessions_with_ids(saved, catalog.tab_ids(id))
    }
    pub(crate) fn bind_mounted_caller(
        &mut self,
        workspace: crate::WorkspaceId,
        uid: String,
        session: crate::SessionId,
    ) {
        let callers = self.mounted_callers.entry(workspace).or_default();
        callers.retain(|_, id| *id != session);
        callers.insert(uid, session);
    }
    pub(crate) fn mounted_caller(
        &self,
        workspace: crate::WorkspaceId,
        uid: &str,
    ) -> Option<crate::SessionId> {
        self.mounted_callers.get(&workspace)?.get(uid).copied()
    }
    pub(crate) fn unbind_mounted_caller(&mut self, workspace: crate::WorkspaceId, uid: &str) {
        if let Some(callers) = self.mounted_callers.get_mut(&workspace) {
            callers.remove(uid);
        }
    }
    pub(crate) fn transfer_saved_tab(
        &mut self,
        from: crate::WorkspaceId,
        to: crate::WorkspaceId,
        session: crate::SessionId,
        conversation: &str,
    ) -> Option<usize> {
        let (index, caller) =
            self.store
                .as_mut()?
                .iced
                .as_mut()?
                .transfer_tab(to, conversation, session)?;
        if let Some(caller) = caller {
            self.unbind_mounted_caller(from, &caller);
            self.bind_mounted_caller(to, caller, session);
        }
        Some(index)
    }
    pub(crate) fn iced_tab(
        &self,
        workspace: crate::WorkspaceId,
        session: crate::SessionId,
    ) -> Option<&gitterm_core::workspace_config::WorkspaceTabConfig> {
        let catalog = self.iced_catalog()?;
        catalog
            .get(workspace)?
            .tabs
            .get(catalog.tab_index(workspace, session)?)
    }
    pub(crate) fn resolve_workspace_token(&self, token: u64) -> Option<crate::WorkspaceId> {
        let catalog = self.iced_catalog();
        self.model.resolve_token(token).or_else(|| {
            crate::data::resolve_workspace_token(
                token,
                catalog
                    .into_iter()
                    .flat_map(|catalog| catalog.all().map(|(id, _)| id)),
            )
        })
    }
    pub(crate) fn saved_workspace_for_edit(
        &self,
        id: crate::WorkspaceId,
    ) -> Result<&gitterm_core::workspace_config::WorkspaceConfig, String> {
        let catalog = self
            .iced_catalog()
            .ok_or("Workspace catalog is unavailable")?;
        if catalog.is_ambiguous(id) {
            return Err("Workspace identity is ambiguous".into());
        }
        catalog
            .get(id)
            .ok_or_else(|| "Workspace is no longer in the saved catalog".into())
    }
    pub(crate) fn prepare_rename_alias(
        &self,
        target: &gitterm_core::workspace_config::WorkspaceTarget,
        draft: &str,
    ) -> anyhow::Result<
        Option<(
            crate::workspace_config::IdentityAliases,
            crate::preview::SaveResult,
        )>,
    > {
        let store = self
            .store
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Workspace store is unavailable"))?;
        let catalog = store
            .iced
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Live catalog is unavailable"))?;
        let file = gitterm_core::workspace_config::WorkspacesFile {
            workspaces: catalog.workspaces().to_vec(),
            ..Default::default()
        };
        let index = target.index(&file).map_err(anyhow::Error::msg)?;
        store.prepare_rename_alias(&file.workspaces[index], draft)
    }
    pub(crate) fn install_aliases(&mut self, aliases: crate::workspace_config::IdentityAliases) {
        if let Some(store) = &mut self.store {
            store.identity_aliases = aliases;
        }
    }

    pub(crate) fn iced_workspace(
        &self,
        id: crate::data::WorkspaceId,
    ) -> Option<&gitterm_core::workspace_config::WorkspaceConfig> {
        self.iced_catalog()?.get(id)
    }
    /// Publish committed saved rows without reassigning existing docks.
    pub(crate) fn apply_desktop_document(
        &mut self,
        root: &std::path::Path,
        file: gitterm_core::workspace_config::WorkspacesFile,
        cx: &mut Context<Self>,
    ) {
        self.apply_desktop_document_with_receipt(root, file, None, cx);
    }

    fn accept_publication(&mut self, order: Option<u64>) -> bool {
        if let Some(order) = order {
            if order < self.publication_order {
                return false;
            }
            self.publication_order = order;
        }
        true
    }

    pub(crate) fn register_workspace_rename(
        &mut self,
        workspace: crate::WorkspaceId,
    ) -> CommittedRename {
        let committed = CommittedRename::default();
        self.pending_rename = Some(PendingRename {
            workspace,
            committed: committed.clone(),
            acknowledged: false,
        });
        committed
    }

    pub(crate) fn finish_workspace_rename(&mut self, order: Option<u64>, cx: &mut Context<Self>) {
        if let Some(rename) = &mut self.pending_rename
            && order.is_some_and(|order| self.full_publication_order < order)
        {
            rename.acknowledged = true;
            self.refresh_desktop_catalog(cx);
        } else {
            self.clear_workspace_rename(cx);
        }
    }

    fn clear_workspace_rename(&mut self, cx: &mut Context<Self>) {
        self.pending_rename = None;
        self.finish_workspace_save(cx);
    }

    pub(crate) fn begin_workspace_save(&mut self) {
        self.invalidate_workspace_chat_reads();
        self.workspace_save_pending = true;
    }

    pub(crate) fn invalidate_workspace_chat_reads(&self) {
        // The desktop store can reject queued reads across a save even if
        // the foreground has already received its completion.
        self.workspace_save_generation
            .fetch_add(1, Ordering::SeqCst);
    }

    /// Every workspace save ends here: the notify lets Shell apply a pick the
    /// user made while the save was running.
    pub(crate) fn finish_workspace_save(&mut self, cx: &mut Context<Self>) {
        self.workspace_save_pending = false;
        if !self.pending_catalog_visibility.is_empty() {
            cx.emit(LocalCatalogVisibilityChanged(
                self.pending_catalog_visibility.drain().collect(),
            ));
        }
        cx.emit(WorkspaceSaveFinished);
        cx.notify();
    }

    pub(crate) fn apply_desktop_ack(
        &mut self,
        root: &std::path::Path,
        (order, file): WorkspaceAcknowledgement,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.accept_publication(Some(order)) {
            return false;
        }
        self.full_publication_order = order;
        self.apply_desktop_document(root, file, cx);
        if self.pending_rename.as_ref().is_some_and(|rename| {
            rename.acknowledged && rename.committed.get().is_some_and(|(at, _)| *at <= order)
        }) {
            self.clear_workspace_rename(cx);
        }
        true
    }

    pub(crate) async fn reconcile_chat_move(
        owner: &WeakEntity<Self>,
        store: &gitterm_core::desktop_store::DesktopStore,
        mut acknowledgement: WorkspaceAcknowledgement,
        cx: &mut AsyncApp,
    ) -> Result<(), String> {
        loop {
            let current = owner
                .update(cx, |owner, cx| {
                    if acknowledgement.0 > owner.full_publication_order {
                        owner.apply_desktop_ack(store.root(), acknowledgement, cx);
                    }
                    owner.full_publication_order >= owner.publication_order
                })
                .map_err(|error| error.to_string())?;
            if current {
                return Ok(());
            }
            // A newer row did not reconcile the source of the move. Read
            // behind that publication in the same store's edit queue.
            let receipt = store.committed_workspaces();
            acknowledgement = cx
                .background_executor()
                .spawn(async move { receipt.wait_ordered() })
                .await?;
        }
    }

    fn refresh_desktop_catalog(&mut self, cx: &mut Context<Self>) {
        if self.catalog_refresh_pending {
            return;
        }
        let Some(desktop) = cx
            .try_global::<crate::workspace_config::LiveWorkspaces>()
            .map(|live| live.0.clone())
        else {
            self.catalog_refresh_failed("Live workspace store is unavailable".into(), cx);
            return;
        };
        self.catalog_refresh_pending = true;
        cx.spawn(async move |owner, cx| {
            loop {
                let receipt = desktop.committed_workspaces();
                let result = cx
                    .background_executor()
                    .spawn(async move { receipt.wait_ordered() })
                    .await;
                let complete = owner.update(cx, |owner, cx| {
                    match result {
                        Ok((order, _)) if order <= owner.full_publication_order => {}
                        Ok(ack) => {
                            if !owner.apply_desktop_ack(desktop.root(), ack, cx) {
                                return false;
                            }
                        }
                        Err(error) => owner.catalog_refresh_failed(error, cx),
                    }
                    owner.catalog_refresh_pending = false;
                    true
                });
                if complete.unwrap_or(true) {
                    break;
                }
            }
        })
        .detach();
    }

    fn catalog_refresh_failed(&mut self, error: String, cx: &mut Context<Self>) {
        if self
            .pending_rename
            .as_ref()
            .is_some_and(|rename| rename.acknowledged)
        {
            self.clear_workspace_rename(cx);
        }
        self.error = Some(format!("Refresh saved workspaces: {error}"));
        cx.notify();
    }

    pub(crate) fn apply_desktop_document_with_receipt(
        &mut self,
        root: &std::path::Path,
        file: gitterm_core::workspace_config::WorkspacesFile,
        receipt: Option<(
            crate::WorkspaceId,
            &gitterm_core::workspace_config::WorkspaceConfig,
        )>,
        cx: &mut Context<Self>,
    ) {
        let receipt = receipt.or_else(|| {
            let rename = self.pending_rename.as_ref()?;
            let (order, row) = rename.committed.get()?;
            (*order <= self.full_publication_order).then_some((rename.workspace, row))
        });
        let catalog = crate::workspace_config::IcedCatalog::from_document_after(
            root,
            file,
            self.iced_catalog(),
            receipt,
            cx.try_global::<crate::workspace_config::LiveWorkspaces>()
                .and_then(|store| store.0.repo_keys())
                .as_deref(),
        );
        self.install_catalog(catalog, receipt.map(|(id, _)| id), true, cx);
    }

    fn install_catalog(
        &mut self,
        mut catalog: crate::workspace_config::IcedCatalog,
        transitioned: Option<crate::WorkspaceId>,
        mount_new: bool,
        cx: &mut Context<Self>,
    ) {
        for (&workspace, callers) in &self.mounted_callers {
            catalog.bind_mounted_tabs(workspace, callers);
        }
        let active = self.model.active();
        let repo_scope_changed =
            active.is_some_and(|id| match (self.iced_workspace(id), catalog.get(id)) {
                (Some(old), Some(next)) => {
                    old.workspace_uid != next.workspace_uid
                        || old.dir != next.dir
                        || old.repos != next.repos
                        || old.location != next.location
                        || old.remote_session != next.remote_session
                }
                _ => true,
            });
        let status_grant_changed = !repo_scope_changed
            && (|| {
                let id = active?;
                let checkout = self.repo_selected.as_ref()?;
                let session = *self.model.active_sessions.get(&id)?;
                let next = catalog.get(id)?;
                let old_tab = self.iced_tab(id, session);
                let next_tab = catalog
                    .tab_index(id, session)
                    .and_then(|index| next.tabs.get(index));
                if old_tab.map(|tab| (&tab.dir, &tab.repo_dir))
                    == next_tab.map(|tab| (&tab.dir, &tab.repo_dir))
                {
                    return None;
                }
                // Only status follows a tab into a checkout outside the workspace
                // grants. The catalog can acknowledge its new folder after the
                // first status request has already been refused.
                Some(
                    !std::iter::once(&next.dir)
                        .chain(&next.repos)
                        .any(|dir| checkout.starts_with(dir)),
                )
            })()
            .unwrap_or(false);
        let mut renamed = Vec::new();
        let mut work_catalog_changed = self.iced_catalog().is_none_or(|old| {
            old.source != catalog.source
                || old.repos != catalog.repos
                || old.claims != catalog.claims
        });
        let changed_files: std::collections::HashSet<_> = self
            .model
            .workspaces
            .iter()
            .filter_map(|state| {
                let old = self.iced_workspace(state.id);
                let new = catalog.get(state.id);
                let changed = match (old, new) {
                    (Some(old), Some(new)) => {
                        if old.name != new.name {
                            renamed.push((state.id, new.name.clone()));
                        }
                        if (transitioned == Some(state.id)
                            || old.workspace_uid.is_some()
                                && old.workspace_uid == new.workspace_uid)
                            && (old.name != new.name
                                || old.dir != new.dir
                                || old.location != new.location)
                        {
                            for uid in old.tabs.iter().filter_map(|tab| tab.session_uid.as_ref()) {
                                if let Some(chat) = self.chats.get(uid) {
                                    chat.update(cx, |chat, _| chat.rebind_live_workspace(old, new));
                                }
                            }
                        }
                        let files_changed = old.dir != new.dir
                            || old.location != new.location
                            || old.repos != new.repos
                            || old.home != new.home
                            || old.chats != new.chats;
                        work_catalog_changed = work_catalog_changed
                            || files_changed
                            || old.workspace_uid != new.workspace_uid
                            || old.name != new.name
                            || old.active != new.active
                            || old.remote_session != new.remote_session
                            || old.repos_added != new.repos_added
                            || old.repos_removed != new.repos_removed
                            || old.collapsed_issue_groups != new.collapsed_issue_groups
                            || {
                                let old_chats = old.tabs.iter().filter_map(|tab| {
                                    Some((
                                        tab.session_uid.as_deref(),
                                        tab.chat_session_id.as_deref()?,
                                    ))
                                });
                                let new_chats = new.tabs.iter().filter_map(|tab| {
                                    Some((
                                        tab.session_uid.as_deref(),
                                        tab.chat_session_id.as_deref()?,
                                    ))
                                });
                                !old_chats.clone().eq(new_chats.clone())
                                    && old_chats.collect::<std::collections::HashSet<_>>()
                                        != new_chats.collect()
                            };
                        files_changed
                    }
                    (None, None) => false,
                    _ => {
                        work_catalog_changed = true;
                        true
                    }
                };
                changed.then_some(state.id)
            })
            .collect();
        let mut mounted = std::collections::HashSet::new();
        for local in &mut self.model.workspaces {
            mounted.insert(local.id);
            if let Some(saved) = catalog.get(local.id) {
                if local.name != saved.name {
                    local.name.clone_from(&saved.name);
                    local.status.repo_name.clone_from(&saved.name);
                }
                local.folder = saved.dir.clone().into();
                local.remote = saved.is_legacy_remote()
                    || crate::workspace_config::workspace_remote_id(saved).is_some();
            }
        }
        for (id, saved) in catalog.open() {
            if !mounted.contains(&id) && !catalog.is_ambiguous(id) {
                self.model
                    .admit_saved(id, saved, catalog.tab_ids(id), Instant::now());
            }
        }
        cx.set_global(crate::work_sidebar::IcedWorkSource {
            config: catalog.source.clone(),
            workspaces: catalog.shared_open(),
            repos: catalog.repos.clone(),
            owner: cx.entity().downgrade(),
        });
        if let Some(store) = &mut self.store {
            store.iced = Some(catalog);
        }
        let error = self.model.active().and_then(|id| {
            let catalog = self.iced_catalog()?;
            if catalog.is_ambiguous(id) {
                Some("Workspace identity is ambiguous".to_owned())
            } else if catalog.get(id).is_none() {
                Some("Workspace is no longer in the saved catalog".to_owned())
            } else {
                None
            }
        });
        if self.error != error {
            self.error = error;
            cx.notify();
        }
        if repo_scope_changed {
            self.refresh_repo_scope(cx);
        } else if status_grant_changed {
            if let Some(checkout) = self.repo_selected.take() {
                self.repo_watches.remove(&checkout);
            }
            self.sync_repo_status(cx);
        }
        cx.emit(CatalogPublished {
            mount_new,
            changed_files,
            renamed,
            repo_scope_changed,
            work_catalog_changed,
        });
    }

    pub(crate) fn iced_catalog(&self) -> Option<&crate::workspace_config::IcedCatalog> {
        self.store.as_ref()?.iced.as_ref()
    }
    #[cfg(test)]
    pub(crate) fn set_iced_workspaces_for_test(
        &mut self,
        workspaces: Vec<gitterm_core::workspace_config::WorkspaceConfig>,
        active: usize,
    ) {
        let catalog = self.store.as_mut().unwrap().iced.as_mut().unwrap();
        catalog.set_rows_for_test(workspaces, active);
        self.model = WorkspaceStatus::from_iced(catalog);
    }
    /// Iced removes a closed tab from its saved workspace. Commit that
    /// removal before the shell discards its runtime pane.
    pub(crate) fn close_live_tab(
        &self,
        workspace: crate::data::WorkspaceId,
        id: crate::data::SessionId,
        target: &gitterm_core::session::Target,
        bottom: Option<BottomTabTarget>,
        cx: &App,
    ) -> Result<Option<LiveCloseReceipt>, String> {
        let Ok(saved) = self.saved_workspace_for_edit(workspace) else {
            return Ok(None);
        };
        let binding = crate::workspace_config::SavedWorkspaceTarget::of(saved);
        if let Some(bottom) = bottom.filter(|_| {
            !saved.is_legacy_remote()
                && crate::workspace_config::workspace_remote_id(saved).is_none()
        }) {
            let desktop = cx
                .try_global::<crate::workspace_config::LiveWorkspaces>()
                .ok_or("Live workspace store is unavailable; terminal was kept open")?
                .0
                .clone();
            let uid = target.session_uid.clone();
            let keys = desktop.repo_keys();
            return Ok(Some(desktop.transact_workspaces_if(
                move |file| {
                    let Ok(index) = binding.index(file) else {
                        return Ok(None);
                    };
                    if file
                        .repos
                        .iter()
                        .any(|repo| !repo.bottom_terminals.is_empty())
                    {
                        file.normalize_repos_with(|dir, location| {
                            crate::workspace_config::catalog_repo_key(
                                dir,
                                location,
                                keys.as_deref(),
                            )
                        });
                    }
                    let terminals = &mut file.workspaces[index].bottom_terminals;
                    let at = match &bottom {
                        BottomTabTarget::CatalogId(uid) => terminals.iter().position(|terminal| {
                            terminal
                                .extra
                                .get(gitterm_core::remote::catalog::CATALOG_TAB_ID)
                                .and_then(serde_json::Value::as_str)
                                == Some(uid)
                        }),
                        BottomTabTarget::LegacyPath(dir, occurrence) => terminals
                            .iter()
                            .position(|terminal| {
                                terminal
                                    .extra
                                    .get("session_uid")
                                    .and_then(serde_json::Value::as_str)
                                    == Some(uid.as_str())
                            })
                            .or_else(|| {
                                terminals
                                    .iter()
                                    .enumerate()
                                    .filter(|(_, terminal)| {
                                        std::path::Path::new(&terminal.dir) == dir
                                    })
                                    .nth(*occurrence)
                                    .filter(|(_, terminal)| {
                                        !terminal.extra.contains_key("session_uid")
                                    })
                                    .map(|(index, _)| index)
                            }),
                    };
                    if let Some(at) = at {
                        terminals.remove(at);
                    }
                    Ok(Some(index))
                },
                LiveWorkspaceSaved::from_document,
            )));
        }
        let saved_tab = self.iced_tab(workspace, id).or_else(|| {
            saved
                .tabs
                .iter()
                .find(|tab| tab.session_uid.as_deref() == Some(&target.session_uid))
        });
        let at = saved_tab.map(crate::workspace_config::SavedTabTarget::of);
        let detach = crate::remote_workspaces::detaches(saved);
        let chat = self.chats.contains_key(&target.session_uid);
        if at.is_none() && !detach && !chat {
            return Ok(None);
        }
        let desktop = cx
            .try_global::<crate::workspace_config::LiveWorkspaces>()
            .ok_or("Live workspace store is unavailable; terminal was kept open")?
            .0
            .clone();
        // Resume may rotate the caller before its save is published. The pane
        // still addresses the same workspace and may close either caller.
        let mounted_uid = (chat || detach).then(|| target.session_uid.clone());
        Ok(Some(desktop.transact_workspaces_if(
            move |file| {
                let Ok(workspace_index) = binding.index(file) else {
                    return Ok(None);
                };
                let workspace = &mut file.workspaces[workspace_index];
                let mounted = if let Some(uid) = &mounted_uid {
                    let mut matches = workspace
                        .tabs
                        .iter()
                        .enumerate()
                        .filter(|(_, tab)| tab.session_uid.as_ref() == Some(uid));
                    let first = matches.next().map(|(index, _)| index);
                    if matches.next().is_some() {
                        return Ok(None);
                    }
                    first
                } else {
                    None
                };
                let index = if mounted.is_some() {
                    mounted
                } else if let Some(at) = at {
                    let Ok(index) = at.index(&workspace.tabs) else {
                        return Ok(None);
                    };
                    index
                } else {
                    None
                };
                if let Some(index) = index {
                    let removed = workspace.tabs.remove(index);
                    crate::remote_workspaces::clear_suppression(
                        workspace,
                        removed.session_uid.as_deref().unwrap_or_default(),
                    );
                    // Iced selects the right sibling, or the last tab when closing it.
                    workspace.active_tab = workspace.active_tab.and_then(|active| {
                        (!workspace.tabs.is_empty()).then(|| {
                            if active > index {
                                active - 1
                            } else {
                                active.min(workspace.tabs.len() - 1)
                            }
                        })
                    });
                } else if let Some(uid) = &mounted_uid {
                    crate::remote_workspaces::clear_suppression(workspace, uid);
                } else {
                    return Ok(None);
                }
                Ok(Some(workspace_index))
            },
            LiveWorkspaceSaved::from_document,
        )))
    }
    pub(crate) fn chat_history(
        &self,
        cwd: Option<&std::path::Path>,
    ) -> Vec<crate::chat::SavedChat> {
        self.store
            .as_ref()
            .map(|store| {
                store
                    .chats
                    .iter()
                    .filter(|chat| {
                        Some(chat.cwd.as_path()) == cwd
                            && self
                                .preview()
                                .is_some_and(|p| p.provider() == chat.provider)
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }
    pub(crate) fn confirm_live_tab(
        &mut self,
        workspace: crate::WorkspaceId,
        tab: gitterm_core::workspace_config::WorkspaceTabConfig,
        cx: &mut Context<Self>,
    ) {
        let saved = match self.saved_workspace_for_edit(workspace) {
            Ok(saved) => saved,
            Err(error) => {
                self.error = Some(format!("Save confirmed workspace chat: {error}"));
                cx.notify();
                return;
            }
        };
        let binding = crate::workspace_config::SavedWorkspaceTarget::of(saved);
        let previous = saved.clone();
        let caller = tab.session_uid.clone();
        let claim = self
            .iced_catalog()
            .is_some_and(|c| c.claims.contains(&workspace));
        let conversation = tab.chat_session_id.clone();
        let update = move |saved: &mut gitterm_core::workspace_config::WorkspaceConfig,
                           owned: bool|
              -> Result<(), String> {
            let uid = tab
                .session_uid
                .as_deref()
                .ok_or("Live chat has no caller identity")?;
            let conversation = tab.chat_session_id.as_deref();
            if saved.tabs.iter().any(|existing| {
                conversation.is_some()
                    && existing.chat_session_id.as_deref() == conversation
                    && existing
                        .session_uid
                        .as_deref()
                        .is_some_and(|existing| existing != uid)
            }) {
                return Err("Confirmed Claude session already belongs to another tab".into());
            }
            let mut matching = saved.tabs.iter_mut().filter(|existing| {
                existing.session_uid == tab.session_uid
                    || (conversation.is_some()
                        && existing.session_uid.is_none()
                        && existing.chat_session_id == tab.chat_session_id)
            });
            let first = matching.next();
            if matching.next().is_some() {
                return Err("Tab identity is ambiguous".into());
            }
            if !owned
                && (claim || !saved.chats.is_empty())
                && let Some(conversation) = conversation
                && !saved.chats.iter().any(|id| id == conversation)
            {
                saved.chats.push(conversation.to_owned());
            }
            if let Some(first) = first {
                *first = tab;
            } else {
                saved.tabs.push(tab);
            }
            Ok(())
        };
        if let Some(desktop) = cx
            .try_global::<crate::workspace_config::LiveWorkspaces>()
            .map(|s| s.0.clone())
        {
            let save = desktop.transact_workspaces_with(
                move |file| {
                    let index = match binding.index(file) {
                        Ok(index) => index,
                        Err(error) => {
                            // The provider save immediately ahead of this
                            // acknowledgement can add the newly confirmed root.
                            let mut rows = file
                                .workspaces
                                .iter()
                                .enumerate()
                                .filter(|(_, row)| {
                                    crate::workspace_config::same_saved_workspace(row, &previous)
                                })
                                .flat_map(|(index, row)| {
                                    row.tabs
                                        .iter()
                                        .filter(|tab| caller.is_some() && tab.session_uid == caller)
                                        .map(move |_| index)
                                });
                            let index = rows.next().ok_or(error)?;
                            if rows.next().is_some() {
                                return Err("Workspace identity is ambiguous".into());
                            }
                            index
                        }
                    };
                    let owned = conversation
                        .as_ref()
                        .is_some_and(|id| file.workspaces.iter().any(|row| row.chats.contains(id)));
                    update(&mut file.workspaces[index], owned)?;
                    Ok(index)
                },
                LiveWorkspaceSaved::from_document,
            );
            let work = cx
                .background_executor()
                .spawn(async move { LiveWorkspaceSaved::wait(save) });
            cx.spawn(async move |owner, cx| {
                let result = work.await;
                let _ = owner.update(cx, |owner, cx| match result {
                    Ok(saved) => {
                        owner.publish_workspace_for(saved, false, Some(workspace), cx);
                    }
                    Err(error) => {
                        owner.error = Some(format!("Save confirmed workspace chat: {error}"));
                        cx.notify();
                    }
                });
            })
            .detach();
        } else if let Some(catalog) = self.iced_catalog() {
            let mut row = saved.clone();
            if let Err(error) = update(&mut row, false) {
                self.error = Some(format!("Save confirmed workspace chat: {error}"));
                cx.notify();
                return;
            }
            let saved = LiveWorkspaceSaved {
                transition: None,
                order: None,
                repos: catalog.repos.to_vec(),
                workspace: row,
                closed: catalog.closed().to_vec(),
            };
            self.publish_workspace_for(saved, false, Some(workspace), cx);
        }
    }
    pub(crate) fn save_chat(&mut self, chat: crate::chat::SavedChat, cx: &mut Context<Self>) {
        let Some(preview) = self.preview() else {
            return;
        };
        if chat.provider != preview.provider() || !self.chats.contains_key(&chat.uid) {
            return;
        }
        let Some(store) = &mut self.store else { return };
        if let Some(saved) = store.chats.iter_mut().find(|saved| saved.uid == chat.uid) {
            *saved = chat;
        } else {
            store.chats.push(chat);
        }
        match store.save_async(&self.model.folders()) {
            Ok(save) => self.watch_save(save, cx),
            Err(error) => {
                self.error = Some(format!("Save preview chat history: {error:#}"));
                cx.notify();
            }
        }
    }
    pub(crate) fn writer(&self) -> Option<Arc<crate::preview::Writer>> {
        self.store.as_ref().and_then(|s| s.guard.clone())
    }
    pub(crate) fn saved_parked(&self) -> Vec<crate::park::SavedPark> {
        self.store
            .as_ref()
            .map(|store| store.parked.clone())
            .unwrap_or_default()
    }
    pub(crate) fn save_parked(
        &mut self,
        records: Vec<crate::park::SavedPark>,
        cx: &mut Context<Self>,
    ) {
        let Some(store) = &mut self.store else { return };
        store.parked = records;
        match store.save_async(&self.model.folders()) {
            Ok(save) => self.watch_save(save, cx),
            Err(error) => {
                self.error = Some(format!("Save parked workspaces: {error:#}"));
                cx.notify();
            }
        }
    }
    pub(crate) fn preview(&self) -> Option<Arc<gitterm_core::preview::Preview>> {
        self.store
            .as_ref()
            .and_then(|s| s.guard.as_ref().map(|g| g.preview().clone()))
    }
    /// Same identity as Iced's source_for_active_tab, never a local fallback.
    pub(crate) fn remote_source(
        &self,
        workspace: crate::data::WorkspaceId,
        cx: &App,
    ) -> Result<Option<crate::remote_client::source::RemoteSource>, String> {
        use gitterm_core::remote::config::WorkspaceLocationConfig;
        if !self
            .model
            .workspaces
            .iter()
            .any(|w| w.id == workspace && w.remote)
        {
            return Ok(None);
        }
        if !crate::chat::policy::is_live(cx) {
            return Err(gitterm_core::preview::service::preview_notice(
                "Remote Files and Git",
            ));
        }
        let saved = self
            .iced_workspace(workspace)
            .ok_or("Remote workspace is unavailable")?;
        let Some(WorkspaceLocationConfig::RemoteAgent {
            remote_id,
            workspace_id,
            root,
        }) = &saved.location
        else {
            return Err(
                "This workspace uses the legacy SSH remote prototype, which has no file browser"
                    .into(),
            );
        };
        let remote = if let Some(live) = cx
            .try_global::<crate::stage4_live::Stage4Live>()
            .filter(|live| live.has_connection_service())
        {
            live.remote(remote_id)
        } else {
            #[cfg(test)]
            {
                crate::remote_client::read_remotes(cx, self.iced_catalog())
                    .into_iter()
                    .find(|remote| &remote.id == remote_id)
            }
            #[cfg(not(test))]
            {
                None
            }
        }
        .ok_or_else(|| format!("Remote \"{remote_id}\" is unavailable in Connections"))?;
        Ok(Some(crate::remote_client::source::RemoteSource {
            spec: crate::remote_client::source::Spec {
                remote,
                workspace_id: workspace_id.clone(),
                root: root.clone(),
            },
            client: self.source_client.clone(),
            content: self.remote_content.get(remote_id).cloned(),
            task_checkout: self
                .model
                .active_sessions
                .get(&workspace)
                .and_then(|id| self.model.session_contexts.get(id))
                .and_then(|context| Some((context.task_id.clone()?, context.task_root.clone()?))),
        }))
    }
    pub(crate) fn terminal_directory_changed(
        &mut self,
        workspace: crate::WorkspaceId,
        session: crate::SessionId,
        cwd: PathBuf,
        cx: &mut Context<Self>,
    ) {
        if self
            .model
            .workspaces
            .iter()
            .any(|w| w.id == workspace && w.remote)
        {
            return;
        }
        let Some(tab) = self.model.session_contexts.get_mut(&session) else {
            return;
        };
        if tab.terminal_dir.as_ref() == Some(&cwd) && tab.cwd == cwd {
            return;
        }
        tab.terminal_dir = Some(cwd.clone());
        tab.cwd = cwd.clone();
        tab.repo = cwd.clone();
        if self.model.active_sessions.get(&workspace) == Some(&session) {
            let root = tab.panel_root();
            if self.repo_workspace == Some(workspace)
                && root == cwd
                && self.repo_selected.as_ref().is_some_and(|selected| {
                    self.repo_watches.get(selected).is_some_and(|watch| {
                        watch.state.is_git_repo
                            && watch.revision.is_some()
                            && (cwd.starts_with(&watch.root) || cwd.starts_with(selected))
                    })
                })
                && let Some(executor) = self.executor.as_ref()
                && let Ok(scope) = self.repo_scope(workspace, cx)
            {
                let directory = cwd.to_string_lossy().into_owned();
                let discovery = executor.spawn(async move {
                    let request = scope
                        .request(pb::RepoListBranchesRequest {
                            workspace_uid: scope.workspace_uid.clone(),
                            checkout: directory,
                            head_only: true,
                            ..Default::default()
                        })
                        .ok()?;
                    scope
                        .client()
                        .await
                        .ok()?
                        .list_branches(request)
                        .await
                        .ok()?
                        .into_inner()
                        .checkout
                        .map(PathBuf::from)
                });
                if self.check_file_visibility(workspace, cx) {
                    let request = self
                        .files
                        .entry(workspace)
                        .or_default()
                        .refresh(workspace, cwd.clone());
                    self.run_file_job(request, cx);
                }
                cx.spawn(async move |owner, cx| {
                    let checkout = discovery.await.ok().flatten();
                    _ = owner.update(cx, |owner, cx| {
                        let still_selected = owner.model.active() == Some(workspace)
                            && owner.model.active_sessions.get(&workspace) == Some(&session);
                        let existing = owner.repo_selected.as_ref().filter(|selected| {
                            owner.repo_watches.get(*selected).is_some_and(|watch| {
                                watch.revision.is_some() && checkout.as_ref() == Some(&watch.root)
                            })
                        });
                        let Some(tab) = owner.model.session_contexts.get_mut(&session) else {
                            return;
                        };
                        if tab.cwd != cwd || tab.panel_root() != root {
                            return;
                        }
                        if let Some(selected) = existing.filter(|_| still_selected) {
                            tab.repo.clone_from(selected);
                        } else if still_selected {
                            owner.dispatch(
                                Intent::ContextChanged { workspace, root },
                                Instant::now(),
                                cx,
                            );
                        } else {
                            owner.model.invalidate_session_status(session);
                        }
                    });
                })
                .detach();
                cx.notify();
                return;
            }
            self.dispatch(
                Intent::ContextChanged { workspace, root },
                Instant::now(),
                cx,
            );
        } else {
            self.model.invalidate_session_status(session);
        }
        cx.notify();
    }

    #[cfg(test)]
    fn complete_context_status(
        &mut self,
        workspace: crate::data::WorkspaceId,
        context: u64,
        snapshot: gitterm_core::status::GitStatusSnapshot,
        cx: &mut Context<Self>,
    ) {
        if self
            .status_contexts
            .get(&workspace)
            .copied()
            .unwrap_or_default()
            == context
        {
            if let Some(tab) = self
                .model
                .active_sessions
                .get(&workspace)
                .and_then(|id| self.model.session_contexts.get_mut(id))
            {
                let was_following = tab.follow.panel_root().is_some();
                if tab.follow.check_removed(std::path::Path::is_dir) && was_following {
                    let root = tab.panel_root();
                    if self.model.active() == Some(workspace) {
                        self.dispatch(
                            Intent::ContextChanged { workspace, root },
                            Instant::now(),
                            cx,
                        );
                    } else if let Some(local) =
                        self.model.workspaces.iter_mut().find(|w| w.id == workspace)
                    {
                        local.root = root;
                        local.checked = false;
                        local.status.reduce(
                            gitterm_core::status::StatusEvent::DiscardCompletion {
                                clear_hash: true,
                            },
                            Instant::now(),
                        );
                        local
                            .status
                            .reduce(gitterm_core::status::StatusEvent::Reset, Instant::now());
                        *self.status_contexts.entry(workspace).or_default() += 1;
                        cx.notify();
                    }
                    return;
                }
                if snapshot.error.is_none()
                    && tab.task_root.is_none()
                    && tab.panel_repo.is_none()
                    && tab.follow.panel_root().is_none()
                {
                    tab.repo = snapshot.repo_path.clone();
                }
            }
            self.model
                .accept_current_status_root(workspace, &snapshot.repo_path);
            self.dispatch(Intent::Completed(snapshot), Instant::now(), cx);
        }
    }

    pub fn dispatch(&mut self, intent: Intent, now: Instant, cx: &mut Context<Self>) {
        let demand = match &intent {
            Intent::Wake => Some(pb::RepoDemandEvent::Wake),
            Intent::EnterGit => Some(pb::RepoDemandEvent::EnterGit),
            Intent::ContextChanged { .. } | Intent::SelectSession { .. } => {
                Some(pb::RepoDemandEvent::ContextChanged)
            }
            Intent::Input { workspace, session }
                if self.model.active() == Some(*workspace)
                    && self.model.active_sessions.get(workspace) == Some(session) =>
            {
                Some(pb::RepoDemandEvent::Input)
            }
            _ => None,
        };
        #[cfg(test)]
        let maintenance = matches!(&intent, Intent::Maintenance { .. });
        #[cfg(test)]
        let changed_context = match &intent {
            Intent::ContextChanged { workspace, root } => self
                .model
                .workspaces
                .iter()
                .find(|w| w.id == *workspace)
                .filter(|w| w.root != *root)
                .map(|_| *workspace),
            Intent::SelectSession {
                workspace,
                session,
                root,
            } => (self.model.active_sessions.get(workspace) != Some(session)
                || self
                    .model
                    .workspaces
                    .iter()
                    .any(|w| w.id == *workspace && w.root != *root))
            .then_some(*workspace),
            _ => None,
        };
        #[cfg(test)]
        if let Some(workspace) = changed_context {
            *self.status_contexts.entry(workspace).or_default() += 1;
        }
        #[cfg(test)]
        let completed = match &intent {
            Intent::Completed(snapshot) => self.resolve_workspace_token(snapshot.tab_id as u64),
            _ => None,
        };
        let refresh_files = matches!(
            intent,
            Intent::SelectIndex(_)
                | Intent::Activate(_)
                | Intent::ContextChanged { .. }
                | Intent::SelectSession { .. }
        );
        let sync_repo = refresh_files || matches!(&intent, Intent::Opened);
        #[cfg(test)]
        let _commands = if sync_repo || self.repo_workspace.is_none() {
            self.model.dispatch(intent, now)
        } else {
            Vec::new()
        };
        #[cfg(not(test))]
        if sync_repo {
            self.model.dispatch(intent, now);
        }
        if sync_repo {
            self.sync_repo_status(cx);
        }
        if let Some(event) = demand {
            self.repo_demand(event);
        }
        #[cfg(test)]
        if self.repo_workspace.is_none() {
            let commands = _commands;

            // A maintenance tick that only schedules the next poll changes no
            // visible state. Actual collections still publish their loading edge.
            if maintenance
                && commands.iter().all(|command| {
                    matches!(
                        command,
                        Command::Status {
                            command: gitterm_core::status::StatusCommand::SchedulePoll { .. },
                            ..
                        }
                    )
                })
            {
                return;
            }
            for command in commands {
                if let Command::Status { owner, command } = command
                    && let Some(executor) = &self.executor
                {
                    let Some(workspace) = self.resolve_workspace_token(owner as u64) else {
                        continue;
                    };
                    let source = self.remote_source(workspace, cx);
                    if !matches!(source, Ok(None)) {
                        if matches!(
                            command,
                            gitterm_core::status::StatusCommand::CollectStatus { .. }
                        ) {
                            let context = self
                                .status_contexts
                                .get(&workspace)
                                .copied()
                                .unwrap_or_default();
                            let root = self
                                .model
                                .workspaces
                                .iter()
                                .find(|w| w.id == workspace)
                                .unwrap()
                                .root
                                .clone();
                            let failed_root = root.clone();
                            let job = self.jobs.collect_remote(
                                executor.handle(),
                                owner,
                                root.clone(),
                                async move {
                                    tokio::task::spawn_blocking(move || match source {
                                    Ok(Some(source)) => source.status(owner),
                                    Err(error) => {
                                        gitterm_core::remote::source::source_git_status_snapshot(
                                            owner,
                                            root,
                                            Err(error),
                                        )
                                    }
                                    Ok(None) => unreachable!(),
                                })
                                .await
                                .unwrap_or_else(|error| {
                                    gitterm_core::remote::source::source_git_status_snapshot(
                                        owner,
                                        failed_root,
                                        Err(format!("Remote status worker failed: {error}")),
                                    )
                                })
                                },
                            );
                            if let Some(job) = job {
                                self.status_requests.insert(job, (workspace, context));
                            }
                        }
                        continue;
                    }
                    let target = self
                        .model
                        .workspaces
                        .iter()
                        .find(|w| w.id == workspace)
                        .map(|w| w.folder.as_path())
                        .unwrap_or(std::path::Path::new("<status>"));
                    if let Err(error) = crate::preview::executable(
                        self.preview().as_deref(),
                        gitterm_core::preview::Effect::Git,
                        target,
                    ) {
                        self.error = Some(error.to_string());
                    }
                }
            }
            // shortcut: patches with unchanged paths/groups/status letters stay stale,
            // as in Iced; use content-based invalidation if live patch refresh is needed.
            if let Some(workspace) = completed {
                self.request_review(workspace, false, cx);
            }
        }
        if !sync_repo {
            #[cfg(test)]
            if self.repo_workspace.is_none() {
                cx.notify();
            }
            return;
        }
        if refresh_files {
            self.refresh_visible_files(cx);
        }
        cx.notify();
    }
    pub(crate) fn set_files_visible(&mut self, workspace: Option<crate::WorkspaceId>, cx: &App) {
        if self.files_workspace == workspace {
            return;
        }
        if let Some(previous) = self.files_workspace {
            self.file_jobs.cancel_workspace(previous);
        }
        self.file_disconnect = None;
        self.files_workspace = workspace;
        self.refresh_visible_files(cx);
    }

    fn watch_files(&mut self, workspace: crate::WorkspaceId, cx: &mut Context<Self>) {
        if self.files_workspace != Some(workspace)
            || self.file_disconnect.is_some()
            || self
                .model
                .workspaces
                .iter()
                .any(|row| row.id == workspace && row.remote)
        {
            return;
        }
        let Some(down) = crate::content::client::owner_down(cx) else {
            return;
        };
        self.file_disconnect = Some(cx.spawn(async move |owner, cx| {
            let reason = down.await;
            _ = owner.update(cx, |owner, cx| {
                owner.file_disconnect = None;
                if owner
                    .files
                    .get_mut(&workspace)
                    .is_some_and(|tree| tree.mark_stale(reason))
                {
                    cx.emit(FileListingStale(workspace));
                }
            });
        }));
    }

    fn refresh_visible_files(&mut self, cx: &App) {
        if self.executor.is_some()
            && let Some(workspace) = self
                .model
                .workspaces
                .iter()
                .find(|w| self.check_file_visibility(w.id, cx))
        {
            let request = self.files.entry(workspace.id).or_default().refresh(
                workspace.id,
                self.model
                    .active_sessions
                    .get(&workspace.id)
                    .and_then(|id| self.model.session_contexts.get(id))
                    .map(|tab| {
                        if tab.follow.panel_root().is_some()
                            || tab.task_root.is_some()
                            || tab.panel_repo.is_some()
                        {
                            tab.panel_root()
                        } else {
                            tab.cwd.clone()
                        }
                    })
                    .unwrap_or_else(|| workspace.folder.clone()),
            );
            self.run_file_job(request, cx);
        }
    }

    fn check_file_visibility(&self, workspace: crate::WorkspaceId, _cx: &App) -> bool {
        #[cfg(test)]
        if _cx
            .try_global::<crate::local_agent::lifecycle::HealthHub>()
            .is_none()
        {
            return self.model.active() == Some(workspace);
        }
        self.files_workspace == Some(workspace) && self.model.active() == Some(workspace)
    }

    fn run_file_job(&mut self, request: crate::files::Request, cx: &App) {
        use crate::{content::client, files::Source};
        let source = self
            .remote_source(request.workspace, cx)
            .and_then(|remote| {
                #[cfg(test)]
                if cx
                    .try_global::<crate::local_agent::lifecycle::HealthHub>()
                    .is_none()
                {
                    return Ok(Source::Fixture(remote));
                }
                if let Some(remote) = remote {
                    return Ok(Source::Remote(remote));
                }
                let agent = client::OwnerAgent::for_app(cx)?;
                let target = client::local_target(self, request.workspace, &request.path)?;
                Ok(Source::Owner(agent, target))
            });
        if let Some(executor) = &self.executor {
            self.file_jobs
                .execute(executor.handle(), request, source, self.file_sender.clone());
        }
    }
    pub fn toggle_directory(
        &mut self,
        workspace: crate::data::WorkspaceId,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        if let Some(request) = self
            .files
            .get_mut(&workspace)
            .and_then(|tree| tree.toggle(workspace, path))
        {
            self.run_file_job(request, cx);
        }
        cx.notify();
    }
    pub fn more_files(
        &mut self,
        workspace: crate::data::WorkspaceId,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        if self
            .files
            .get_mut(&workspace)
            .is_some_and(|tree| tree.more(&path))
        {
            cx.notify();
        }
    }
    pub fn open_file(
        &mut self,
        workspace: crate::data::WorkspaceId,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        let Some(local) = self.model.workspaces.iter().find(|w| w.id == workspace) else {
            return;
        };
        let changed = self
            .model
            .status_view(workspace)
            .files
            .into_iter()
            .find(|file| local.root.join(&file.path) == path);
        let intent = FileOpen {
            workspace,
            path,
            changed,
            from_files: true,
        };
        eprintln!(
            "FileOpen workspace={} path={} changed={}",
            workspace.token(),
            intent.path.display(),
            intent.changed.is_some()
        );
        cx.emit(intent);
    }
    pub fn open_changed_file(
        &mut self,
        workspace: crate::data::WorkspaceId,
        changed: crate::data::ChangedFile,
        cx: &mut Context<Self>,
    ) {
        if let Some(local) = self.model.workspaces.iter().find(|w| w.id == workspace) {
            cx.emit(FileOpen {
                workspace,
                path: local.root.join(&changed.path),
                changed: Some(changed),
                from_files: false,
            });
        }
    }
    pub(crate) fn repo_executor(&self) -> Option<Arc<tokio::runtime::Runtime>> {
        self.executor.clone()
    }

    pub(crate) fn refresh_repo_scope(&mut self, cx: &mut Context<Self>) {
        self.repo_scope_generation = self.repo_scope_generation.wrapping_add(1);
        self.repo_watches.clear();
        self.repo_selected = None;
        self.sync_repo_status(cx);
    }

    pub(crate) fn set_repo_capability(
        &mut self,
        capable: bool,
        previous: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.repo_capable.replace(capable).unwrap_or(previous) == capable {
            return false;
        }
        self.refresh_repo_scope(cx);
        true
    }

    pub(crate) fn repo_scope(
        &self,
        workspace: crate::WorkspaceId,
        cx: &App,
    ) -> Result<Scope, String> {
        use gitterm_core::remote::config::WorkspaceLocationConfig;
        #[cfg(test)]
        if let Some(fixture) = cx.try_global::<crate::repo_client::FixtureScope>() {
            return Ok(fixture.0.clone());
        }
        let saved = self
            .iced_workspace(workspace)
            .ok_or("Workspace catalog unavailable")?;
        let (uid, remote) = match &saved.location {
            Some(WorkspaceLocationConfig::RemoteAgent {
                remote_id,
                workspace_id,
                ..
            }) => (workspace_id.clone(), Some(remote_id.clone())),
            _ => (
                saved
                    .workspace_uid
                    .clone()
                    .ok_or("Workspace catalog identity unavailable")?,
                None,
            ),
        };
        let session = cx
            .try_global::<crate::stage4_live::Stage4Live>()
            .and_then(crate::stage4_live::Stage4Live::agent_session)
            .ok_or("This Mac's agent is unavailable")?;
        if !self
            .repo_capable
            .unwrap_or_else(|| session.has_capability(gitterm_core::remote::repo::CAPABILITY))
        {
            return Err("Update agent".into());
        }
        Ok(session.repo_scope(uid, remote))
    }

    fn repo_demand(&self, event: pb::RepoDemandEvent) {
        if let Some(watch) = self
            .repo_selected
            .as_ref()
            .and_then(|root| self.repo_watches.get(root))
        {
            watch.watch.demand(self.git_visible, event);
        }
    }

    #[cfg(test)]
    pub(crate) fn repo_subscription(&self) -> Option<(crate::WorkspaceId, usize)> {
        self.repo_workspace
            .map(|workspace| (workspace, self.repo_watches.len()))
    }

    #[cfg(test)]
    pub(crate) fn repo_agent_stream(&self) -> Option<&str> {
        self.repo_watches
            .get(self.repo_selected.as_ref()?)?
            .agent_stream_id
            .as_deref()
    }

    fn sync_repo_status(&mut self, cx: &mut Context<Self>) {
        let active = self.model.active();
        if self.repo_workspace != active {
            self.repo_watches.clear();
            self.repo_selected = None;
            self.repo_workspace = None;
        }
        let Some(workspace) = active else { return };
        let Some(executor) = self.executor.clone() else {
            return;
        };
        let Some(local) = self.model.workspaces.iter().find(|row| row.id == workspace) else {
            return;
        };
        if crate::safe_mode::active(cx) {
            return;
        }
        let name = local.name.clone();
        let scope = match self.repo_scope(workspace, cx) {
            Ok(scope) => scope,
            Err(error) => {
                #[cfg(not(test))]
                self.mark_repo_unavailable(workspace, error, cx);
                #[cfg(test)]
                let _ = error;
                return;
            }
        };
        let authority = (
            scope.workspace_uid.clone(),
            scope.backend.config().remote_id.clone(),
        );
        if self.repo_authority.as_ref() != Some(&authority) {
            self.repo_watches.clear();
            self.repo_selected = None;
            self.repo_authority = Some(authority);
        }
        self.repo_workspace = active;
        let current = self
            .model
            .active_sessions
            .get(&workspace)
            .and_then(|id| self.model.session_contexts.get(id))
            .map(|tab| tab.panel_root())
            .unwrap_or_else(|| local.root.clone());
        // Only the selected checkout has a visible status consumer. The
        // workspace reducer retains the previous status for each saved tab.
        let selected = current;
        self.repo_selected = Some(selected.clone());
        self.repo_watches.retain(|root, _| root == &selected);
        if !self.repo_watches.contains_key(&selected) {
            let path = selected.clone();
            let (watch, mut updates) = repo_client::Watch::start(
                executor.handle(),
                scope.clone(),
                path.to_string_lossy().into_owned(),
                vec![pb::RepoField::Status],
                self.git_visible,
            );
            let root = path.clone();
            let _delivery = cx.spawn(async move |owner, cx| {
                while let Some(update) = updates.recv().await {
                    if owner
                        .update(cx, |owner, cx| {
                            owner.repo_status_update(workspace, &root, update, cx)
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            });
            self.repo_watches.insert(
                path.clone(),
                StatusWatch {
                    watch,
                    _delivery,
                    state: gitterm_core::status::GitStatusState::new(
                        name.clone(),
                        false,
                        Instant::now(),
                    ),
                    revision: None,
                    review_revision: 0,
                    root: path,
                    #[cfg(test)]
                    agent_stream_id: None,
                },
            );
        }
        if let Some(entry) = self.repo_watches.get(&selected) {
            if let Some(error) = &entry.state.git_status_error {
                if entry.review_revision != 0 {
                    self.publish_repo_status(workspace, &selected, cx);
                } else {
                    self.mark_repo_unavailable(workspace, error.clone(), cx);
                }
            } else if entry.revision.is_some() {
                self.publish_repo_status(workspace, &selected, cx);
            }
        }
    }

    fn mark_repo_unavailable(
        &mut self,
        workspace: crate::WorkspaceId,
        error: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(local) = self
            .model
            .workspaces
            .iter_mut()
            .find(|row| row.id == workspace)
        {
            let error = if local.checked {
                format!("Stale · {error}")
            } else {
                error
            };
            if local.status.git_status_error.as_ref() != Some(&error) {
                local.status.git_status_loading = false;
                local.status.git_status_error = Some(error);
                cx.emit(RepoStatusChanged {
                    workspace,
                    branch_changed: false,
                });
            }
        }
    }

    fn repo_status_update(
        &mut self,
        workspace: crate::WorkspaceId,
        path: &std::path::Path,
        update: repo_client::Update,
        cx: &mut Context<Self>,
    ) {
        if self.repo_workspace != Some(workspace) {
            return;
        }
        let Some(entry) = self.repo_watches.get_mut(path) else {
            return;
        };
        let selected = self.repo_selected.as_deref() == Some(path);
        match update {
            repo_client::Update::Unavailable {
                detail,
                checkout_moved,
            } => {
                entry.revision = None;
                entry.state.git_status_loading = false;
                entry.state.git_status_error = Some(if entry.review_revision != 0 {
                    format!("Stale · {detail}")
                } else {
                    detail.clone()
                });
                if selected {
                    if checkout_moved
                        && let Some(session) = self.model.active_sessions.get(&workspace)
                        && let Some(tab) = self.model.session_contexts.get_mut(session)
                        && tab.follow.panel_root() == Some(path)
                    {
                        tab.follow.check_removed(|_| false);
                        let root = tab.panel_root();
                        self.dispatch(
                            Intent::ContextChanged { workspace, root },
                            Instant::now(),
                            cx,
                        );
                        return;
                    }
                    self.mark_repo_unavailable(workspace, detail, cx);
                    if let Some(state) = self.review_loads.get_mut(&workspace) {
                        state.cancel();
                        state.retry_on_snapshot();
                        if state.visible
                            && let Some(view) = self.reviews.get(&workspace)
                        {
                            let detail = self
                                .model
                                .workspaces
                                .iter()
                                .find(|row| row.id == workspace)
                                .and_then(|row| row.status.git_status_error.clone())
                                .unwrap_or_else(|| "Repository status is unavailable".into());
                            view.update(cx, |view, cx| {
                                let generation = view.begin_load(cx);
                                view.finish_load(generation, Err(detail), cx);
                            });
                        }
                    }
                }
                return;
            }
            repo_client::Update::Event(event) => {
                #[cfg(test)]
                {
                    entry.agent_stream_id = Some(event.stream_id.clone());
                }
                match event.update {
                    Some(CheckoutUpdate::Snapshot(snapshot)) => {
                        let Some(status) = snapshot.status else {
                            return;
                        };
                        let status = gitterm_core::remote::repo::status_snapshot(status, 0);
                        entry.root = status.repo_path.clone();
                        entry.review_revision = event.revision;
                        entry.state.reduce(
                            gitterm_core::status::StatusEvent::Completed(status),
                            Instant::now(),
                        );
                    }
                    Some(CheckoutUpdate::Delta(delta)) => {
                        let Some(status) = delta.status else { return };
                        entry.revision = Some(event.revision);
                        if status.root.is_some() || !status.files.is_empty() {
                            entry.review_revision = event.revision;
                        }
                        if let Some(root) = &status.root {
                            entry.root = root.into();
                        }
                        let visible = selected.then(|| status.clone());
                        repo_client::apply_status_delta(&mut entry.state, status);
                        if let Some(status) = visible
                            && let Some(local) = self
                                .model
                                .workspaces
                                .iter_mut()
                                .find(|row| row.id == workspace)
                        {
                            let branch_changed = status
                                .branch_name
                                .as_ref()
                                .is_some_and(|branch| local.status.branch_name != *branch);
                            if let Some(root) = &status.root {
                                local.root = root.into();
                            }
                            repo_client::apply_status_delta(&mut local.status, status);
                            cx.emit(RepoStatusChanged {
                                workspace,
                                branch_changed,
                            });
                            self.request_review(workspace, false, cx);
                        }
                        return;
                    }
                    None => return,
                }
                entry.revision = Some(event.revision);
            }
        }
        if selected {
            self.publish_repo_status(workspace, path, cx);
        }
    }

    fn publish_repo_status(
        &mut self,
        workspace: crate::WorkspaceId,
        path: &std::path::Path,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.repo_watches.get(path) else {
            return;
        };
        let Some(local) = self
            .model
            .workspaces
            .iter_mut()
            .find(|row| row.id == workspace)
        else {
            return;
        };
        let state = &entry.state;
        let branch_changed = local.status.branch_name != state.branch_name;
        let changed = !local.checked
            || branch_changed
            || local.status.repo_name != state.repo_name
            || local.status.is_git_repo != state.is_git_repo
            || local.status.git_status_loading != state.git_status_loading
            || local.status.git_status_error != state.git_status_error
            || local.status.staged != state.staged
            || local.status.unstaged != state.unstaged
            || local.status.untracked != state.untracked
            || local.root != entry.root;
        local.checked = true;
        if changed {
            local.root.clone_from(&entry.root);
            local.status = state.clone();
            cx.emit(RepoStatusChanged {
                workspace,
                branch_changed,
            });
        }
        self.request_review(workspace, false, cx);
    }

    pub(crate) fn reload_review(
        &mut self,
        workspace: crate::data::WorkspaceId,
        cx: &mut Context<Self>,
    ) {
        self.request_review(workspace, true, cx);
    }
    pub(crate) fn set_review_visible(
        &mut self,
        workspace: crate::data::WorkspaceId,
        visible: bool,
        cx: &mut Context<Self>,
    ) {
        let state = self.review_loads.entry(workspace).or_default();
        let showing = visible && !state.visible;
        state.visible = visible;
        if !visible {
            state.cancel();
        }
        if showing {
            self.request_review(workspace, false, cx);
        }
    }
    fn request_review(
        &mut self,
        workspace: crate::data::WorkspaceId,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        if crate::safe_mode::active(cx)
            || self.model.active() != Some(workspace)
            || (!force
                && !self
                    .review_loads
                    .get(&workspace)
                    .is_some_and(|state| state.visible))
        {
            return;
        }
        #[cfg(test)]
        if let Err(error) = crate::preview::executable(
            self.preview().as_deref(),
            gitterm_core::preview::Effect::Git,
            self.model
                .workspaces
                .iter()
                .find(|w| w.id == workspace)
                .map(|w| w.root.as_path())
                .unwrap_or(std::path::Path::new("<review>")),
        ) {
            self.error = Some(error.to_string());
            return;
        }
        let Some(view) = self.reviews.get(&workspace).cloned() else {
            return;
        };
        let Some(executor) = self.executor.clone() else {
            return;
        };
        let Some(local) = self.model.workspaces.iter().find(|w| w.id == workspace) else {
            return;
        };
        let scope = self.repo_scope(workspace, cx);
        #[cfg(test)]
        let fixture_source = self.remote_source(workspace, cx);
        let watch = self
            .repo_selected
            .as_ref()
            .and_then(|root| self.repo_watches.get(root));
        let revision = watch.and_then(|watch| watch.revision);
        if scope.is_ok() && revision.is_none() && local.status.git_status_error.is_none() {
            return;
        }
        let key = crate::review_reload::SnapshotKey::Repo(
            local.root.clone(),
            watch.map_or(0, |watch| watch.review_revision),
        );
        #[cfg(test)]
        let key = if scope.is_err() {
            crate::review_reload::SnapshotKey::new(local)
        } else {
            key
        };
        let state = self.review_loads.entry(workspace).or_default();
        let Ok(mut workers) = crate::lock(&self.review_workers, "Start review worker") else {
            return;
        };
        if workers.closed || !state.request(key, force) {
            return;
        }
        let root = local.root.clone();
        let unavailable = local.status.git_status_error.clone();
        state.generation += 1;
        let current = state.generation;
        let generation = view.update(cx, |view, cx| view.begin_load(cx));
        let view = view.downgrade();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        workers.jobs.retain(|job| !job.is_finished());
        let worker = executor.spawn(async move {
            let result = match (scope, revision) {
                (Ok(scope), Some(revision)) => {
                    gitterm_gpui_review::repo::review(
                        scope,
                        workspace.token() as usize,
                        root,
                        revision,
                    )
                    .await
                }
                #[cfg(test)]
                (Err(error), _) => {
                    let owner = workspace.token() as usize;
                    tokio::task::spawn_blocking(move || match fixture_source? {
                        Some(source) => source.review(owner),
                        None => Err(error),
                    })
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|result| result)
                    .map(Some)
                }
                (Ok(_), None) => {
                    Err(unavailable.unwrap_or_else(|| "Repository status is unavailable".into()))
                }
                #[cfg(not(test))]
                (Err(error), _) => Err(error),
            };
            let _ = sender.send(result);
        });
        state.worker = Some(worker.abort_handle());
        workers.jobs.push(worker);
        drop(workers);
        cx.spawn(async move |owner, cx| {
            let result = receiver
                .await
                .unwrap_or_else(|error| Err(format!("Review worker failed: {error}")));
            _ = owner.update(cx, |owner, cx| {
                let Some(state) = owner.review_loads.get_mut(&workspace) else {
                    return;
                };
                if state.generation != current {
                    return;
                }
                state.finish();
                let result = match result {
                    Ok(Some(result)) => Ok(result),
                    Err(error) => Err(error),
                    Ok(None) => {
                        state.retry_on_snapshot();
                        let latest = owner
                            .repo_selected
                            .as_ref()
                            .and_then(|path| owner.repo_watches.get(path))
                            .and_then(|watch| watch.revision);
                        if latest != revision {
                            owner.request_review(workspace, false, cx);
                        }
                        return;
                    }
                };
                let alive = view
                    .update(cx, |view, cx| view.finish_load(generation, result, cx))
                    .is_ok();
                if alive {
                    owner.request_review(workspace, false, cx);
                }
            });
            drop(executor);
        })
        .detach();
    }
    pub fn add_folder(
        &mut self,
        folder: PathBuf,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<crate::data::WorkspaceId> {
        anyhow::ensure!(
            self.iced_catalog().is_none(),
            "Live folders must be saved through the Live workspace store"
        );
        let mut folders = self.model.folders();
        if !folders.contains(&folder) {
            folders.push(folder.clone());
        }
        let save = self
            .store
            .as_ref()
            .expect("local owner has a store")
            .save_async(&folders)?;
        self.watch_save(save, cx);
        let id = self.model.add(folder, Instant::now());
        self.dispatch(Intent::Activate(id), Instant::now(), cx);
        self.dispatch(Intent::Opened, Instant::now(), cx);
        Ok(id)
    }
    pub(crate) fn watch_save(&self, save: crate::preview::SaveResult, cx: &mut Context<Self>) {
        cx.spawn(async move |owner, cx| {
            if let Err(error) = crate::preview::finish(Ok(save)).await {
                let _ = owner.update(cx, |owner, cx| {
                    let error = format!("Save local folders: {error:#}");
                    eprintln!("{error}");
                    owner.error = Some(error);
                    cx.notify();
                });
            }
        })
        .detach();
    }
    pub fn set_git_visible(&mut self, visible: bool, enter: bool, cx: &mut Context<Self>) {
        let changed = visible != self.git_visible;
        self.git_visible = visible;
        if enter && visible {
            self.dispatch(Intent::EnterGit, Instant::now(), cx);
        } else if changed {
            self.repo_demand(pb::RepoDemandEvent::Unspecified);
        }
    }
}
#[cfg(test)]
impl Drop for WorkspaceOwner {
    fn drop(&mut self) {
        self.jobs.close();
    }
}

pub(crate) struct CatalogPublished {
    pub mount_new: bool,
    pub changed_files: std::collections::HashSet<crate::WorkspaceId>,
    pub renamed: Vec<(crate::WorkspaceId, String)>,
    pub repo_scope_changed: bool,
    pub work_catalog_changed: bool,
}
impl EventEmitter<CatalogPublished> for WorkspaceOwner {}
impl EventEmitter<RepoStatusChanged> for WorkspaceOwner {}

pub(crate) struct FileListingStale(pub crate::WorkspaceId);
impl EventEmitter<FileListingStale> for WorkspaceOwner {}

/// File activation shared by Files and Git status; unchanged files retain the log fallback.
#[derive(Clone, Debug)]
pub struct FileOpen {
    pub workspace: crate::data::WorkspaceId,
    pub path: PathBuf,
    pub changed: Option<crate::data::ChangedFile>,
    pub from_files: bool,
}
impl EventEmitter<FileOpen> for WorkspaceOwner {}

#[derive(Default)]
struct ReviewWorkers {
    closed: bool,
    jobs: Vec<tokio::task::JoinHandle<()>>,
}

impl WorkspaceOwner {
    pub(crate) fn claim_chat_workspace(
        &mut self,
        saved: &gitterm_core::workspace_config::WorkspaceConfig,
        claim: bool,
        cx: &mut Context<Self>,
    ) -> Option<crate::WorkspaceId> {
        let binding = crate::workspace_config::SavedWorkspaceTarget::of(saved);
        let catalog = self.store.as_mut()?.iced.as_mut()?;
        match binding.resolve(catalog) {
            Ok(id) => {
                if claim {
                    catalog.claims.insert(id);
                }
                Some(id)
            }
            Err(error) => {
                self.error = Some(error);
                cx.notify();
                None
            }
        }
    }

    pub(crate) fn resumed_workspace_order(&mut self, id: crate::WorkspaceId) {
        if let Some(catalog) = self.store.as_mut().and_then(|s| s.iced.as_mut()) {
            catalog.move_to_end(id);
        }
    }
    pub(crate) fn publish_workspace(
        &mut self,
        saved: LiveWorkspaceSaved,
        claims_new_chats: bool,
        cx: &mut Context<Self>,
    ) -> Option<crate::WorkspaceId> {
        self.publish_workspace_for(saved, claims_new_chats, None, cx)
    }

    pub(crate) fn publish_workspace_for(
        &mut self,
        saved: LiveWorkspaceSaved,
        claims_new_chats: bool,
        target: Option<crate::WorkspaceId>,
        cx: &mut Context<Self>,
    ) -> Option<crate::WorkspaceId> {
        self.publish_workspace_inner(saved, claims_new_chats, false, target, cx)
    }

    pub(crate) fn publish_folder_workspace(
        &mut self,
        saved: LiveWorkspaceSaved,
        new_workspace: bool,
        cx: &mut Context<Self>,
    ) -> Option<crate::WorkspaceId> {
        self.publish_workspace_inner(saved, false, new_workspace, None, cx)
    }

    pub(crate) fn superseding_open_workspace(
        &self,
        saved: &LiveWorkspaceSaved,
    ) -> Option<crate::WorkspaceId> {
        if saved
            .order
            .is_some_and(|order| order < self.full_publication_order)
        {
            self.iced_catalog()?
                .confirmed_open_workspace(&saved.workspace)
        } else {
            None
        }
    }

    fn publish_workspace_inner(
        &mut self,
        saved: LiveWorkspaceSaved,
        claims_new_chats: bool,
        append: bool,
        target: Option<crate::WorkspaceId>,
        cx: &mut Context<Self>,
    ) -> Option<crate::WorkspaceId> {
        if !self.accept_publication(saved.order) {
            // A full catalog notice may already have published this create.
            // Claim its current row without replaying the older snapshot.
            if claims_new_chats
                && saved
                    .order
                    .is_some_and(|order| self.full_publication_order >= order)
            {
                let catalog = self.store.as_mut()?.iced.as_mut()?;
                return catalog.claim_published_creation(&saved.workspace);
            }
            if saved
                .order
                .is_some_and(|order| self.full_publication_order < order)
            {
                self.refresh_desktop_catalog(cx);
            }
            return None;
        }
        // A row-only snapshot cannot reconcile a rename elsewhere in the document.
        if self
            .pending_rename
            .as_ref()
            .and_then(|rename| rename.committed.get())
            .is_some_and(|(order, _)| {
                self.full_publication_order < *order
                    && saved.order.is_some_and(|saved| saved >= *order)
            })
        {
            self.refresh_desktop_catalog(cx);
            return None;
        }
        let transition = saved.transition.is_some();
        let (mut catalog, id) = match self.iced_catalog()?.with_update(saved, target, append) {
            Ok(update) => update,
            Err(error) => {
                self.error = Some(error);
                cx.notify();
                return None;
            }
        };
        if claims_new_chats {
            catalog.claims.insert(id);
        }
        let open = catalog.is_open(id);
        self.install_catalog(catalog, target.or(transition.then_some(id)), false, cx);
        open.then_some(id)
    }
}

#[cfg(test)]
mod task_panel_status_tests {
    use super::*;
    use ::core::prelude::v1::test;
    #[gpui::test]
    fn task_panel_context_rejects_late_main_status_and_keeps_toplevel_discovery(
        cx: &mut TestAppContext,
    ) {
        let mut model = WorkspaceStatus::default();
        let workspace = model.add("/tmp/placeholder-main".into(), Instant::now());
        let owner = cx.new(|cx| WorkspaceOwner::new(model, None, cx));
        let snapshot = |path: &str| gitterm_core::status::GitStatusSnapshot {
            tab_id: workspace.token() as usize,
            repo_path: path.into(),
            repo_name: "Placeholder".into(),
            branch_name: "placeholder".into(),
            is_git_repo: true,
            staged: vec![],
            unstaged: vec![],
            untracked: vec![],
            error: None,
        };
        owner.update(cx, |o, cx| {
            o.dispatch(
                Intent::ContextChanged {
                    workspace,
                    root: "/tmp/placeholder-task".into(),
                },
                Instant::now(),
                cx,
            );
            o.complete_context_status(workspace, 0, snapshot("/tmp/placeholder-main"), cx);
            assert_eq!(
                o.model.workspaces[0].root,
                PathBuf::from("/tmp/placeholder-task")
            );
            o.complete_context_status(workspace, 1, snapshot("/tmp/placeholder-task"), cx);
            // Toplevel discovery uses a new checkout: a previously visited root
            // is deliberately rejected by the per-tab stale-context guard.
            o.dispatch(
                Intent::ContextChanged {
                    workspace,
                    root: "/tmp/placeholder-other/subdir".into(),
                },
                Instant::now(),
                cx,
            );
            o.complete_context_status(workspace, 1, snapshot("/tmp/placeholder-task"), cx);
            assert_eq!(
                o.model.workspaces[0].root,
                PathBuf::from("/tmp/placeholder-other/subdir")
            );
            o.complete_context_status(workspace, 2, snapshot("/tmp/placeholder-other"), cx);
            assert_eq!(
                o.model.workspaces[0].root,
                PathBuf::from("/tmp/placeholder-other")
            );
        });
    }
}

#[cfg(test)]
mod parity_tests {
    use super::*;
    use ::core::prelude::v1::test;
    use gitterm_core::worktree_follow::{ActiveWorktree, FollowDecision};

    #[test]
    fn tru274_review_f1_pending_same_root_tab_restore_restarts_collection() {
        let temp = tempfile::tempdir().unwrap();
        git2::Repository::init(temp.path()).unwrap();
        let now = Instant::now();
        let mut model = WorkspaceStatus::default();
        let workspace = model.add(temp.path().into(), now);
        for session in [41, 42] {
            model.dispatch(
                Intent::SelectSession {
                    workspace,
                    session: crate::SessionId::fixture(session),
                    root: temp.path().into(),
                },
                now,
            );
            assert!(model.workspaces[0].status.git_status_loading);
        }
        let commands = model.dispatch(
            Intent::SelectSession {
                workspace,
                session: crate::SessionId::fixture(41),
                root: temp.path().into(),
            },
            now,
        );
        assert!(commands.iter().any(|command| matches!(command, Command::Status { command: gitterm_core::status::StatusCommand::CollectStatus { root }, .. } if root == temp.path())), "restoring a pending tab must replace its invalidated request");
    }

    #[gpui::test]
    fn tru274_row93_removed_follow_discards_status_and_returns_to_root(cx: &mut TestAppContext) {
        removed_follow_completion(false, cx);
    }

    #[gpui::test]
    fn tru274_review_f2_inactive_removed_follow_clears_abandoned_loading(cx: &mut TestAppContext) {
        removed_follow_completion(true, cx);
    }

    fn removed_follow_completion(inactive: bool, cx: &mut TestAppContext) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let linked = temp.path().join("worker");
        let repo = git2::Repository::init(&root).unwrap();
        let signature = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
        let tree = repo
            .find_tree(repo.index().unwrap().write_tree().unwrap())
            .unwrap();
        let oid = repo
            .commit(Some("HEAD"), &signature, &signature, "fixture", &tree, &[])
            .unwrap();
        let commit = repo.find_commit(oid).unwrap();
        let reference = repo
            .branch("worker", &commit, false)
            .unwrap()
            .into_reference();
        repo.worktree(
            "worker",
            &linked,
            Some(git2::WorktreeAddOptions::new().reference(Some(&reference))),
        )
        .unwrap();
        let session = crate::SessionId::fixture(41);
        let mut model = WorkspaceStatus::default();
        let workspace = model.add(root.clone(), Instant::now());
        let mut follow = gitterm_core::worktree_follow::WorktreeFollow::default();
        follow.apply(
            FollowDecision::Follow(ActiveWorktree {
                path: linked.clone(),
                branch: Some("worker".into()),
            }),
            Some("worker".into()),
        );
        model.active_sessions.insert(workspace, session);
        model.session_contexts.insert(
            session,
            crate::data::SessionContext {
                cwd: root.clone(),
                terminal_dir: Some(root.clone()),
                repo: root.clone(),
                task_root: None,
                task_id: None,
                task_context: false,
                panel_repo: None,
                follow,
            },
        );
        let owner = cx.new(|cx| WorkspaceOwner::new(model, None, cx));
        owner.update(cx, |o, cx| {
            o.dispatch(Intent::Activate(workspace), Instant::now(), cx);
            o.dispatch(
                Intent::ContextChanged {
                    workspace,
                    root: linked.clone(),
                },
                Instant::now(),
                cx,
            )
        });
        if inactive {
            owner.update(cx, |o, cx| {
                let other = o.model.add(temp.path().join("other"), Instant::now());
                o.dispatch(Intent::Activate(other), Instant::now(), cx);
                assert!(o.model.workspaces[0].status.git_status_loading);
            });
        }
        std::fs::remove_dir_all(&linked).unwrap();
        let stale = gitterm_core::status::GitStatusSnapshot {
            tab_id: workspace.token() as usize,
            repo_path: linked,
            repo_name: "worker".into(),
            branch_name: "worker".into(),
            is_git_repo: true,
            staged: vec![],
            unstaged: vec![],
            untracked: vec![],
            error: Some("removed".into()),
        };
        owner.update(cx, |o, cx| {
            o.complete_context_status(workspace, 1, stale, cx);
            assert_eq!(o.model.workspaces[0].root, root);
            assert!(!o.model.workspaces[0].checked);
            if inactive {
                assert!(
                    !o.model.workspaces[0].status.git_status_loading,
                    "discarding an inactive completion must permit polling again"
                );
                assert!(o.model.workspaces[0].status.last_git_status_hash.is_none());
            }
            assert_eq!(
                o.model.session_contexts[&session].follow.note.as_deref(),
                Some("worktree worker is gone; back to the workspace root")
            );
        });
    }

    #[gpui::test]
    fn tru274_row41_previous_session_completion_cannot_replace_current_poll(
        cx: &mut TestAppContext,
    ) {
        let temp = tempfile::tempdir().unwrap();
        git2::Repository::init(temp.path()).unwrap();
        let mut model = WorkspaceStatus::default();
        let workspace = model.add(temp.path().into(), Instant::now());
        let owner = cx.new(|cx| WorkspaceOwner::new(model, None, cx));
        owner.update(cx, |o, cx| {
            o.dispatch(
                Intent::SelectSession {
                    workspace,
                    session: crate::SessionId::fixture(41),
                    root: temp.path().into(),
                },
                Instant::now(),
                cx,
            );
            let previous = o
                .status_contexts
                .get(&workspace)
                .copied()
                .unwrap_or_default();
            o.dispatch(
                Intent::SelectSession {
                    workspace,
                    session: crate::SessionId::fixture(42),
                    root: temp.path().into(),
                },
                Instant::now(),
                cx,
            );
            let snapshot = || gitterm_core::status::GitStatusSnapshot {
                tab_id: workspace.token() as usize,
                repo_path: temp.path().into(),
                repo_name: "fixture".into(),
                branch_name: "fixture".into(),
                is_git_repo: true,
                staged: vec![],
                unstaged: vec![],
                untracked: vec![],
                error: None,
            };
            o.complete_context_status(workspace, previous, snapshot(), cx);
            assert!(
                !o.model.workspaces[0].checked,
                "a previous session's result must be discarded"
            );
            let current = o.status_contexts[&workspace];
            o.complete_context_status(workspace, current, snapshot(), cx);
            assert!(o.model.workspaces[0].checked);
        });
    }
}

#[cfg(test)]
impl WorkspaceOwner {
    pub(crate) fn test_git_visible(&self) -> bool {
        self.git_visible
    }
}

#[cfg(test)]
mod executor_failure_tests {
    use super::*;
    use ::core::prelude::v1::test;

    #[gpui::test]
    fn damaged_live_workspaces_show_backup_paths_on_startup_and_during_use(
        cx: &mut TestAppContext,
    ) {
        use gitterm_core::{desktop_store::DesktopStore, workspace_config::initial_workspace};

        let _cleanup = crate::test_app::Cleanup::new(cx);
        cx.background_executor.allow_parking();
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("workspaces.json");
        let startup_damage = b"{damaged at startup";
        std::fs::write(&path, startup_damage).unwrap();
        let store = DesktopStore::open(root.path()).unwrap();
        let notices = store.watch_workspace_recovery();
        let initial = initial_workspace(root.path());
        let file = store
            .try_edit_workspaces(move |file| {
                file.workspaces.push(initial);
                file.active_workspace = 0;
                Ok(())
            })
            .wait()
            .unwrap();
        assert_eq!(file.workspaces.len(), 1);

        let owner = cx.new(|cx| WorkspaceOwner::new(Default::default(), None, cx));
        owner.update(cx, |owner, cx| owner.watch_workspace_recovery(notices, cx));
        let assert_notice = |cx: &mut TestAppContext, damaged: &[u8]| {
            cx.run_until_parked();
            let backup = std::fs::read_dir(store.root())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| {
                    path.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("workspaces.json.corrupt-")
                        && std::fs::read(path).unwrap() == damaged
                })
                .expect("damaged bytes moved to a backup");
            owner.read_with(cx, |owner, _| {
                let notice = owner.notice().expect("visible recovery notice");
                assert!(notice.contains(backup.to_str().unwrap()), "{notice}");
            });
        };
        assert_notice(cx, startup_damage);

        let runtime_damage = b"{damaged during use";
        std::fs::write(&path, runtime_damage).unwrap();
        let file = store
            .edit_runtime_workspaces(|file| {
                file.workspaces[0].name = "Edited".into();
                Ok(())
            })
            .wait()
            .unwrap();
        assert_eq!(file.workspaces[0].name, "Edited");
        assert_notice(cx, runtime_damage);
        // A successful workspace edit can clear owner.error after the writer sends the notice.
        owner.update(cx, |owner, _| owner.error = None);
        assert_notice(cx, runtime_damage);

        owner.update(cx, |owner, _| owner.dismiss_notice());
        store
            .try_edit_workspaces(|file| {
                file.workspaces[0].name = "Edited again".into();
                Ok(())
            })
            .wait()
            .unwrap();
        cx.run_until_parked();
        owner.read_with(cx, |owner, _| assert!(owner.notice().is_none()));
    }

    #[gpui::test]
    fn host_notice_survives_catalog_publications_and_stays_dismissed(
        cx: &mut gpui::TestAppContext,
    ) {
        let _cleanup = crate::test_app::Cleanup::new(cx);
        let root = tempfile::tempdir().unwrap();
        let store = WorkspaceStore::new(root.path());
        let owner = cx.new(|cx| WorkspaceOwner::new(Default::default(), Some(store), cx));
        owner.update(cx, |owner, cx| {
            let missing = || Some("Garden needs a workspace on Mini".to_owned());
            assert!(owner.set_host_notice("mini", missing()));
            for _ in 0..2 {
                owner.apply_desktop_document_with_receipt(
                    root.path(),
                    Default::default(),
                    None,
                    cx,
                );
                assert_eq!(owner.notice(), missing().as_deref());
                assert!(!owner.set_host_notice("mini", missing()));
            }
            // An action's own error shows first and is dismissed first.
            owner.error = Some("Action failed".into());
            assert_eq!(owner.notice(), Some("Action failed"));
            owner.dismiss_notice();
            assert_eq!(owner.notice(), missing().as_deref());
            owner.dismiss_notice();
            assert!(!owner.set_host_notice("mini", missing()));
            assert_eq!(owner.notice(), None);
            // A different problem is news; a solved one or a removed host is not.
            assert!(owner.set_host_notice("mini", Some("Offline".into())));
            assert_eq!(owner.notice(), Some("Offline"));
            assert!(owner.set_host_notice("mini", None));
            assert_eq!(owner.notice(), None);
            assert!(owner.set_host_notice("mini", missing()));
            assert!(owner.retain_host_notices(|_| false));
            assert_eq!(owner.notice(), None);
        });
    }

    #[gpui::test]
    fn status_executor_failure_reaches_owner_error(cx: &mut gpui::TestAppContext) {
        let _cleanup = crate::test_app::Cleanup::new(cx);
        let root = tempfile::tempdir().unwrap();
        let store = WorkspaceStore::new(root.path());
        let owner = cx.new(|cx| {
            WorkspaceOwner::new_with_executor(Default::default(), Some(store), cx, || {
                Err(std::io::Error::other("fixture executor unavailable"))
            })
        });
        owner.update(cx, |owner, cx| {
            assert!(owner.executor.is_none());
            assert_eq!(
                owner.error.as_deref(),
                Some("Create GPUI status executor: fixture executor unavailable")
            );
            owner.dispatch(Intent::Maintenance { focused: false }, Instant::now(), cx);
        });
    }
}
