use crate::{
    workspace_config::{
        LiveCloseReceipt, LiveWorkspaceSaved, WorkspaceAcknowledgement, WorkspaceStore,
    },
    workspace_status::{Command, Intent, WorkspaceStatus},
};
use gitterm_core::runtime::{StatusOutcome, StatusRuntime};
use gpui::*;
use std::{
    path::PathBuf,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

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
    pub(crate) chat_shutdown: Arc<crate::chat::RuntimeShutdown>,
    _chat_quit: Subscription,
    mounted_callers: std::collections::HashMap<
        crate::WorkspaceId,
        std::collections::HashMap<String, crate::SessionId>,
    >,
    pub(crate) chats: std::collections::HashMap<String, Entity<crate::chat::ChatPane>>,
    pub files: std::collections::HashMap<crate::data::WorkspaceId, crate::files::FileTree>,
    file_jobs: crate::files::FileJobs,
    pub(crate) source_client: Arc<dyn crate::remote_client::RemoteClient>,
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
    jobs: Arc<StatusRuntime>,
    status_contexts: std::collections::HashMap<crate::data::WorkspaceId, u64>,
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
                                    if !changed.is_empty() {
                                        cx.emit(LocalCatalogVisibilityChanged(changed));
                                    }
                                }
                            }
                            if stale {
                                owner.workspace_recovery_notice = None;
                                cx.emit(WorkspaceRecoveryNotice);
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
                repos: catalog.repos.clone().into(),
                owner: cx.entity().downgrade(),
            });
        }
        let (jobs, mut receiver) = StatusRuntime::new();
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
        let mut tasks = vec![cx.spawn(async move |owner, cx| {
            while let Some(outcome) = file_receiver.recv().await {
                if owner
                    .update(cx, |owner, cx| {
                        if let Some(tree) = owner.files.get_mut(&outcome.request.workspace) {
                            tree.complete(outcome);
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })];
        let review_workers = Arc::new(std::sync::Mutex::new(ReviewWorkers::default()));
        let mut quit = None;
        let managed_shutdown = cx.try_global::<crate::lifetime::Barrier>().is_some();
        if executor.is_some() {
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
            // This is the only maintenance clock. SchedulePoll commands are left
            // to the next tick, preserving core backoff and the hidden Git floor.
            tasks.push(cx.spawn(async move |owner, cx| {
                let mut last = Instant::now();
                loop {
                    cx.background_executor().timer(Duration::from_secs(5)).await;
                    let now = Instant::now();
                    if owner
                        .update(cx, |owner, cx| {
                            if crate::safe_mode::active(cx) {
                                return;
                            }
                            if now.saturating_duration_since(last) > Duration::from_secs(300) {
                                owner.dispatch(Intent::Wake, now, cx);
                            }
                            owner.dispatch(
                                Intent::Maintenance {
                                    focused: owner.git_visible,
                                },
                                now,
                                cx,
                            );
                        })
                        .is_err()
                    {
                        break;
                    }
                    last = now;
                }
            }));
            let shutdown = jobs.clone();
            let workers = review_workers.clone();
            quit = Some(cx.on_app_quit(move |_, _| {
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
                shutdown.close();
                async move {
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
                        jobs.teardown().await;
                        for worker in workers {
                            worker.await.map_err(anyhow::Error::from)?;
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
        let notifications = crate::chat::policy::is_live(cx).then(|| {
            tasks.push(crate::notifications::start(cx));
            crate::notifications::Notifications::new(Instant::now())
        });
        Self {
            worktree_operations: Default::default(),
            notifications,
            stopped_workspaces: Default::default(),
            model,
            files: Default::default(),
            reviews: Default::default(),
            file_jobs: Default::default(),
            #[cfg(not(test))]
            source_client: Arc::new(crate::remote_client::AgentClient::for_app(cx)),
            #[cfg(test)]
            source_client: Arc::new(crate::remote_client::Offline),
            file_sender,
            error: startup_error,
            workspace_recovery_notice: None,
            host_notices: Default::default(),
            workspace_save_pending: false,
            chats: Default::default(),
            mounted_callers: Default::default(),
            chat_shutdown,
            _chat_quit: chat_quit,
            store,
            publication_order: 0,
            full_publication_order: 0,
            pending_rename: None,
            catalog_refresh_pending: false,
            jobs,
            status_contexts: Default::default(),
            status_requests: Default::default(),
            executor,
            _tasks: tasks,
            _quit: quit,
            git_visible: true,
            review_loads: Default::default(),
            review_workers,
        }
    }
    pub(crate) fn running_work_chats(&self, cx: &App) -> Vec<(PathBuf, Option<String>)> {
        self.chats
            .iter()
            .filter_map(|(uid, chat)| {
                let chat = chat.read(cx);
                if !chat.is_working() {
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

    /// Every workspace save ends here: the notify lets Shell apply a pick the
    /// user made while the save was running.
    pub(crate) fn finish_workspace_save(&mut self, cx: &mut Context<Self>) {
        self.workspace_save_pending = false;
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
        let mut renamed = Vec::new();
        let changed_files = self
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
                        old.dir != new.dir
                            || old.location != new.location
                            || old.repos != new.repos
                            || old.home != new.home
                            || old.chats != new.chats
                    }
                    (None, None) => false,
                    _ => true,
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
            repos: catalog.repos.clone().into(),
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
        cx.emit(CatalogPublished {
            mount_new,
            changed_files,
            renamed,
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
                        file.normalize_repos();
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
                repos: catalog.repos.clone(),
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
        tab.repo = cwd;
        if self.model.active_sessions.get(&workspace) == Some(&session) {
            let root = tab.panel_root();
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
        let maintenance = matches!(&intent, Intent::Maintenance { .. });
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
        if let Some(workspace) = changed_context {
            *self.status_contexts.entry(workspace).or_default() += 1;
        }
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
        let commands = self.model.dispatch(intent, now);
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
                } else {
                    if let Some(job) = self.jobs.execute_with(
                        executor.handle(),
                        owner,
                        command,
                        gitterm_core::git_status::StatusReadOptions { fsmonitor: false },
                    ) {
                        let context = *self.status_contexts.entry(workspace).or_default();
                        self.status_requests.insert(job, (workspace, context));
                    }
                }
            }
        }
        // shortcut: patches with unchanged paths/groups/status letters stay stale,
        // as in Iced; use content-based invalidation if live patch refresh is needed.
        if let Some(workspace) = completed {
            self.request_review(workspace, false, cx);
        }
        if refresh_files
            && self.executor.is_some()
            && let Some(workspace) = self
                .model
                .workspaces
                .iter()
                .find(|w| Some(w.id) == self.model.active())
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
        cx.notify();
    }
    fn run_file_job(&mut self, request: crate::files::Request, cx: &App) {
        let source = self.remote_source(request.workspace, cx);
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
        if let Some(request) = self
            .files
            .get_mut(&workspace)
            .and_then(|tree| tree.more(workspace, path))
        {
            self.run_file_job(request, cx);
        }
        cx.notify();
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
        let target = self
            .model
            .workspaces
            .iter()
            .find(|w| w.id == workspace)
            .map(|w| w.root.as_path())
            .unwrap_or(std::path::Path::new("<review>"));
        if let Err(error) = crate::preview::executable(
            self.preview().as_deref(),
            gitterm_core::preview::Effect::Git,
            target,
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
        let source = self.remote_source(workspace, cx);
        let state = self.review_loads.entry(workspace).or_default();
        if !force && !state.visible {
            return;
        }
        let Ok(mut workers) = crate::lock(&self.review_workers, "Start review worker") else {
            return;
        };
        if workers.closed || !state.request(crate::review_reload::SnapshotKey::new(local), force) {
            return;
        }
        let root = local.root.clone();
        let generation = view.update(cx, |view, cx| view.begin_load(cx));
        let view = view.downgrade();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let handle = executor.handle().clone();
        workers.jobs.retain(|job| !job.is_finished());
        workers.jobs.push(executor.spawn(async move {
            let result = match source {
                Ok(Some(source)) => {
                    executor_source_review(source, workspace.token() as usize).await
                }
                Ok(None) => {
                    gitterm_gpui_review::repo::load(&handle, workspace.token() as usize, root).await
                }
                Err(error) => Err(error),
            };
            let _ = sender.send(result);
        }));
        drop(workers);
        cx.spawn(async move |owner, cx| {
            let result = receiver
                .await
                .unwrap_or_else(|error| Err(format!("Review worker failed: {error}")));
            let alive = view
                .update(cx, |view, cx| view.finish_load(generation, result, cx))
                .is_ok();
            _ = owner.update(cx, |owner, cx| {
                if let Some(state) = owner.review_loads.get_mut(&workspace) {
                    state.finish();
                }
                if alive {
                    owner.request_review(workspace, false, cx);
                }
            });
            // Keep the executor alive until repo::load has joined its workers,
            // even if the owner or the weak review view has gone away.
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
        if enter && visible && !self.git_visible {
            self.dispatch(Intent::EnterGit, Instant::now(), cx);
        }
        self.git_visible = visible;
    }
}
impl Drop for WorkspaceOwner {
    fn drop(&mut self) {
        self.jobs.close();
    }
}

pub(crate) struct CatalogPublished {
    pub mount_new: bool,
    pub changed_files: std::collections::HashSet<crate::WorkspaceId>,
    pub renamed: Vec<(crate::WorkspaceId, String)>,
}
impl EventEmitter<CatalogPublished> for WorkspaceOwner {}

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
        _session_uid: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Option<crate::WorkspaceId> {
        self.publish_workspace_inner(saved, false, new_workspace, None, cx)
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

async fn executor_source_review(
    source: crate::remote_client::source::RemoteSource,
    owner: usize,
) -> Result<
    (
        gitterm_core::status::GitStatusSnapshot,
        gitterm_gpui_review::model::Patches,
    ),
    String,
> {
    tokio::task::spawn_blocking(move || source.review(owner))
        .await
        .map_err(|error| format!("Remote review worker failed: {error}"))?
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
                task_context: false,
                panel_repo: None,
                follow,
                observed_events: 0,
                follow_listing: false,
                follow_pending: vec![],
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
