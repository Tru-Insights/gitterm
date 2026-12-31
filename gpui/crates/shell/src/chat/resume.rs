//! Local Claude resume metadata and confirmed identity writes.
use super::*;
use crate::workspace_config::LiveWorkspaceSaved;
#[cfg(test)]
use gitterm_core::chat::history::load_claude_session_with_delegations;
use gitterm_core::{
    chat::types::{AgentBackend, AgentBackendConfig},
    preview::service::ServiceContext,
    remote::catalog::CATALOG_TAB_ID,
    workspace_config::{WorkspaceConfig, WorkspaceTabConfig},
};
use std::path::Path;

#[cfg(test)]
mod review_tests;
#[cfg(test)]
mod store_tests;

const SAVED_HISTORY_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(120);

const FOLDER_UNKNOWN: &str =
    "The agent could not check this chat's folder, so nothing was changed. Try again.";

#[derive(Clone)]
pub(super) struct LiveTab {
    pub services: ServiceContext,
    pub workspace_name: String,
    pub workspace_uid: Option<String>,
    pub workspace_dir: String,
    pub tab: WorkspaceTabConfig,
    pub location: Option<gitterm_core::remote::config::WorkspaceLocationConfig>,
    pub(super) legacy_session: Option<String>,
    pub(super) acp_reservation: Option<Arc<std::sync::OnceLock<AcpReservation>>>,
}

pub(super) struct AcpReservation {
    pub(super) id: String,
    origin: Option<String>,
    checkout: PathBuf,
}

impl AcpReservation {
    fn check_origin(&self, tab: &WorkspaceTabConfig) -> Result<()> {
        anyhow::ensure!(
            tab.extra
                .get(super::acp::OWNER_WORKSPACE_UID)
                .map(serde_json::Value::as_str)
                == self.origin.as_deref().map(Some),
            "Saved ACP tab origin changed while saving"
        );
        Ok(())
    }

    fn check_tab(&self, tab: &WorkspaceTabConfig) -> Result<()> {
        self.check_origin(tab)?;
        let [dir, repo] = acp_tab_checkout_paths(tab);
        for path in std::iter::once(dir).chain((repo != dir).then_some(repo)) {
            anyhow::ensure!(
                canonical_acp_checkout(path)? == self.checkout,
                "Saved ACP tab checkout changed while saving"
            );
        }
        Ok(())
    }
}

fn canonical_acp_checkout(path: &str) -> Result<PathBuf> {
    let path = Path::new(path);
    anyhow::ensure!(
        path.is_absolute(),
        "Saved ACP tab checkout must be absolute"
    );
    let checkout = path
        .canonicalize()
        .with_context(|| format!("Resolve ACP checkout {}", path.display()))?;
    anyhow::ensure!(
        checkout.is_dir(),
        "ACP checkout {} is not a directory",
        checkout.display()
    );
    Ok(checkout)
}

pub(crate) fn acp_tab_checkout_paths(tab: &WorkspaceTabConfig) -> [&str; 2] {
    [
        &tab.dir,
        tab.repo_dir
            .as_deref()
            .filter(|dir| !dir.is_empty())
            .unwrap_or(&tab.dir),
    ]
}
impl LiveTab {
    pub fn new(
        services: ServiceContext,
        workspace: &WorkspaceConfig,
        tab: WorkspaceTabConfig,
    ) -> Self {
        Self {
            services,
            workspace_name: workspace.name.clone(),
            workspace_uid: workspace.workspace_uid.clone(),
            workspace_dir: workspace.dir.clone(),
            tab,
            acp_reservation: None,
            location: workspace.location.clone(),
            legacy_session: workspace
                .remote_session
                .as_ref()
                .map(|session| session.session_name.clone()),
        }
    }
    /// Submit before queuing receipt waits behind process shutdown. Tab removal
    /// uses this same owner, so a slow reaper cannot reorder a save after close.
    pub fn submit(
        &self,
        store: &gitterm_core::desktop_store::DesktopStore,
    ) -> gitterm_core::desktop_store::Receipt<()> {
        self.submit_with(store, true, |_, _| ())
    }

    pub(super) fn submit_acp_open(
        &self,
        store: &gitterm_core::desktop_store::DesktopStore,
    ) -> gitterm_core::desktop_store::Receipt<Result<AcpReservation, String>> {
        let live = self.clone();
        let receipt_binding = self.clone();
        let root = store.root().to_path_buf();
        store.transact_workspaces_with(
            move |file| {
                live.validate_store_root(&root)
                    .map_err(|error| format!("{error:#}"))?;
                live.update_document_for_claim(file, true, true, false)
                    .map_err(|error| format!("{error:#}"))?;
                let tab = live.reserved_acp_tab(file)?;
                let checkout = canonical_acp_checkout(acp_tab_checkout_paths(&live.tab)[1])
                    .map_err(|error| format!("{error:#}"))?;
                let origin = tab
                    .extra
                    .get(super::acp::OWNER_WORKSPACE_UID)
                    .map(|value| {
                        value
                            .as_str()
                            .map(str::to_owned)
                            .ok_or("Saved ACP tab origin is invalid")
                    })
                    .transpose()?;
                let reservation = AcpReservation {
                    id: catalog_tab_id(tab)
                        .ok_or("The reserved ACP tab has no catalog ID")?
                        .into(),
                    origin,
                    checkout,
                };
                reservation
                    .check_tab(tab)
                    .map_err(|error| format!("{error:#}"))?;
                Ok(reservation)
            },
            move |file, expected| {
                let saved = receipt_binding.reserved_acp_tab(file)?;
                if catalog_tab_id(saved) != Some(expected.id.as_str()) {
                    return Err("The ACP tab reservation changed while saving".into());
                }
                expected
                    .check_tab(saved)
                    .map_err(|error| format!("{error:#}"))?;
                Ok(expected)
            },
        )
    }

    fn reserved_acp_tab<'a>(
        &self,
        file: &'a gitterm_core::workspace_config::WorkspacesFile,
    ) -> Result<&'a WorkspaceTabConfig, String> {
        let uid = self
            .tab
            .session_uid
            .as_deref()
            .ok_or("Missing ACP caller UID")?;
        let (row, tab) = crate::remote_workspaces::saved_acp_tab(
            &file.workspaces,
            uid,
            &format!("acp-{uid}"),
            self.tab.chat_session_id.as_deref(),
        )?
        .ok_or("The reserved ACP tab is unavailable")?;
        let tab = &file.workspaces[row].tabs[tab];
        if !catalog_tab_id(tab).is_some_and(|id| uuid::Uuid::parse_str(id).is_ok()) {
            return Err("The reserved ACP tab has no valid catalog ID".into());
        }
        Ok(tab)
    }

    fn validate_store_root(&self, root: &Path) -> Result<()> {
        anyhow::ensure!(
            !self.services.is_preview(),
            "Cannot persist Live chat in Preview"
        );
        anyhow::ensure!(
            std::fs::canonicalize(self.services.state_root())? == root,
            "Live chat persistence owner belongs to another state root"
        );
        Ok(())
    }

    pub(super) fn submit_durable_open(
        &self,
        store: &gitterm_core::desktop_store::DesktopStore,
    ) -> gitterm_core::desktop_store::Receipt<Option<String>> {
        let saved_caller = self.tab.session_uid.clone();
        let registered_workspace = self
            .tab
            .extra
            .get(crate::local_agent::HOST_WORKSPACE_UID)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        self.submit_with(store, false, move |document, index| {
            let row = &document.workspaces[index];
            row.tabs
                .iter()
                .any(|tab| saved_caller.is_some() && tab.session_uid == saved_caller)
                .then(|| registered_workspace.or_else(|| row.workspace_uid.clone()))
                .flatten()
        })
    }

    fn submit_with<T: Send + 'static>(
        &self,
        store: &gitterm_core::desktop_store::DesktopStore,
        record_chat_owner: bool,
        acknowledge: impl FnOnce(&gitterm_core::workspace_config::WorkspacesFile, usize) -> T
        + Send
        + 'static,
    ) -> gitterm_core::desktop_store::Receipt<T> {
        self.submit_with_claim(store, record_chat_owner, false, acknowledge)
    }

    fn submit_with_claim<T: Send + 'static>(
        &self,
        store: &gitterm_core::desktop_store::DesktopStore,
        record_chat_owner: bool,
        claim_workspace: bool,
        acknowledge: impl FnOnce(&gitterm_core::workspace_config::WorkspacesFile, usize) -> T
        + Send
        + 'static,
    ) -> gitterm_core::desktop_store::Receipt<T> {
        let live = self.clone();
        let root = store.root().to_path_buf();
        store.transact_workspaces_with(
            move |file| {
                (|| -> Result<usize> {
                    live.validate_store_root(&root)?;
                    live.update_document_for_claim(file, record_chat_owner, false, claim_workspace)
                })()
                .map_err(|error| format!("{error:#}"))
            },
            acknowledge,
        )
    }
    #[cfg(test)]
    pub fn persist(&self, store: &gitterm_core::desktop_store::DesktopStore) -> Result<()> {
        self.submit(store).wait().map_err(anyhow::Error::msg)
    }
    #[cfg(test)]
    fn update_document(
        &self,
        file: &mut gitterm_core::workspace_config::WorkspacesFile,
        record_chat_owner: bool,
        reserve_acp: bool,
    ) -> Result<usize> {
        self.update_document_for_claim(file, record_chat_owner, reserve_acp, false)
    }

    fn update_document_for_claim(
        &self,
        file: &mut gitterm_core::workspace_config::WorkspacesFile,
        record_chat_owner: bool,
        reserve_acp: bool,
        claim_workspace: bool,
    ) -> Result<usize> {
        let uid = self.tab.session_uid.as_deref();
        let same_location = |workspace: &WorkspaceConfig| {
            workspace.dir == self.workspace_dir
                && workspace.location == self.location
                && workspace
                    .remote_session
                    .as_ref()
                    .map(|session| &session.session_name)
                    == self.legacy_session.as_ref()
        };
        let mut bound = file
            .workspaces
            .iter()
            .enumerate()
            .filter(|(_, row)| same_location(row))
            .flat_map(|(index, row)| {
                row.tabs
                    .iter()
                    .filter(|tab| uid.is_some() && tab.session_uid.as_deref() == uid)
                    .map(move |_| index)
            });
        let acp = matches!(
            self.tab
                .agent_config
                .as_ref()
                .map(AgentBackendConfig::backend),
            Some(AgentBackend::Acp(_))
        );
        let reservation = self
            .acp_reservation
            .as_ref()
            .and_then(|reservation| reservation.get());
        let mut acp_tab_index = None;
        let index = if acp {
            let incoming_backend = self
                .tab
                .agent_config
                .as_ref()
                .map(AgentBackendConfig::backend);
            let provider = self.tab.chat_session_id.as_deref();
            let saved_id = reservation
                .map(|reservation| reservation.id.as_str())
                .or_else(|| catalog_tab_id(&self.tab));
            if !reserve_acp && (provider.is_some() || self.acp_reservation.is_some()) {
                anyhow::ensure!(
                    saved_id.is_some() && (self.acp_reservation.is_none() || reservation.is_some()),
                    "ACP tab reservation is not confirmed"
                );
            }
            let conflicts_with_handle = |extra: &serde_json::Map<String, serde_json::Value>| {
                extra
                    .get(crate::local_agent::CHAT_ID)
                    .and_then(|id| id.as_str())
                    .is_some_and(|id| id.strip_prefix("acp-").is_some_and(|id| Some(id) == uid))
            };
            anyhow::ensure!(
                !file
                    .workspaces
                    .iter()
                    .flat_map(|row| &row.bottom_terminals)
                    .any(|tab| {
                        let value = |key| tab.extra.get(key).and_then(|value| value.as_str());
                        (uid.is_some() && value("session_uid") == uid)
                            || (saved_id.is_some() && value(CATALOG_TAB_ID) == saved_id)
                            || conflicts_with_handle(&tab.extra)
                            || (provider.is_some()
                                && value("chat_session_id") == provider
                                && crate::remote_workspaces::bottom_acp_agent(&tab.extra)
                                    .map(AgentBackend::Acp)
                                    == incoming_backend)
                    }),
                "Saved ACP tab identity conflicts with a bottom terminal"
            );
            let mut matches = file.workspaces.iter().enumerate().flat_map(|(index, row)| {
                row.tabs
                    .iter()
                    .enumerate()
                    .filter_map(move |(tab_index, tab)| {
                        let same_session = uid.is_some() && tab.session_uid.as_deref() == uid;
                        let same_id = saved_id.is_some() && catalog_tab_id(tab) == saved_id;
                        let same_provider = provider.is_some()
                            && tab.chat_session_id.as_deref() == provider
                            && tab.agent_config.as_ref().map(AgentBackendConfig::backend)
                                == incoming_backend;
                        (same_session
                            || same_id
                            || same_provider
                            || conflicts_with_handle(&tab.extra))
                        .then_some((index, row, tab_index, tab))
                    })
            });
            match matches.next() {
                Some((index, row, tab_index, tab)) => {
                    let legacy_open = reserve_acp
                        && tab.session_uid.is_none()
                        && provider.is_some()
                        && tab.chat_session_id.as_deref() == provider
                        && tab.extra.get(crate::local_agent::CHAT_ID).is_none_or(|id| {
                            id.as_str().and_then(|id| id.strip_prefix("acp-")) == uid
                        })
                        && self.workspace_uid.is_some()
                        && row.workspace_uid == self.workspace_uid
                        && same_location(row);
                    anyhow::ensure!(
                        matches.next().is_none()
                            && (tab.session_uid.as_deref() == uid || legacy_open)
                            && saved_id.is_none_or(|id| catalog_tab_id(tab) == Some(id))
                            && tab.tab_kind.as_deref() == Some("agent")
                            && tab.agent_config.as_ref().map(AgentBackendConfig::backend)
                                == self
                                    .tab
                                    .agent_config
                                    .as_ref()
                                    .map(AgentBackendConfig::backend)
                            && !matches!((&tab.chat_session_id, &self.tab.chat_session_id), (Some(a), Some(b)) if a != b)
                            && tab.extra.get(crate::local_agent::CHAT_ID).is_none_or(|id| {
                                id.as_str().and_then(|id| id.strip_prefix("acp-")) == uid
                            })
                            && row.workspace_uid.as_ref().is_some_and(|id| {
                                file.workspaces
                                    .iter()
                                    .filter(|row| row.workspace_uid.as_ref() == Some(id))
                                    .count()
                                    == 1
                            })
                            && row.remote_session.is_none()
                            && crate::workspace_config::workspace_remote_id(row).is_none(),
                        "Saved ACP tab identity changed while saving"
                    );
                    if !reserve_acp && let Some(reservation) = reservation {
                        if provider.is_some() && tab.chat_session_id.as_deref() == provider {
                            // Already confirmed. Its checkout paths are not rewritten here,
                            // so settings still save after the folder is deleted.
                            reservation.check_origin(tab)?;
                        } else {
                            reservation.check_tab(tab)?;
                        }
                    }
                    acp_tab_index = Some(tab_index);
                    index
                }
                None => {
                    anyhow::ensure!(
                        reserve_acp && saved_id.is_none(),
                        "Saved ACP tab disappeared while saving"
                    );
                    let workspace_uid = self
                        .workspace_uid
                        .as_ref()
                        .context("ACP workspace has no saved UID")?;
                    let mut rows = file
                        .workspaces
                        .iter()
                        .enumerate()
                        .filter(|(_, row)| row.workspace_uid.as_ref() == Some(workspace_uid));
                    let (index, row) = rows.next().context("Live chat workspace disappeared")?;
                    anyhow::ensure!(
                        rows.next().is_none() && same_location(row),
                        "ACP workspace identity changed while saving"
                    );
                    index
                }
            }
        } else if let Some(index) = bound.next() {
            anyhow::ensure!(bound.next().is_none(), "Workspace identity is ambiguous");
            index
        } else {
            let mut candidates = file
                .workspaces
                .iter()
                .enumerate()
                .filter(|(_, row)| same_location(row) && row.name == self.workspace_name);
            let Some((index, _)) = candidates.next() else {
                if file
                    .workspaces
                    .iter()
                    .any(|row| row.name == self.workspace_name && row.dir == self.workspace_dir)
                {
                    anyhow::bail!("Live chat workspace machine changed before saving");
                }
                anyhow::bail!("Live chat workspace disappeared");
            };
            anyhow::ensure!(
                candidates.next().is_none(),
                "Workspace identity is ambiguous"
            );
            index
        };
        drop(bound);
        let owner_to_record = self
            .tab
            .chat_session_id
            .as_deref()
            .filter(|_| record_chat_owner);
        let owned = owner_to_record.is_some_and(|id| {
            gitterm_core::work::summary::owning_workspace(
                file.workspaces.iter().map(|w| w.chats.as_slice()),
                id,
                None,
            )
            .is_some()
        });
        let workspace = &mut file.workspaces[index];
        // A delayed identity/history save must not resurrect a detached tab.
        if crate::remote_workspaces::is_suppressed(workspace, &self.tab) {
            return Ok(index);
        }
        // A delayed provider confirmation cannot restore a handle retired by
        // an authoritative host observation.
        if self.tab.extra.contains_key(crate::local_agent::CHAT_ID)
            && workspace.tabs.iter().any(|tab| {
                tab.session_uid == self.tab.session_uid
                    && tab.extra.get("agent_chat_ended").and_then(|v| v.as_bool()) == Some(true)
            })
        {
            return Ok(index);
        }
        let tabs = &mut workspace.tabs;
        let uid = self
            .tab
            .session_uid
            .as_deref()
            .context("Live chat has no caller identity")?;
        // An unsent chat may bind its checkout before a provider identity exists.
        let id = self.tab.chat_session_id.as_deref();
        let matched_tab = if acp {
            acp_tab_index.map(|index| &mut tabs[index])
        } else {
            anyhow::ensure!(
                !tabs.iter().any(|tab| id.is_some()
                    && tab.chat_session_id.as_deref() == id
                    && tab.session_uid.is_some()
                    && tab.session_uid.as_deref() != Some(uid)),
                "Confirmed Claude session already belongs to another tab"
            );
            tabs.iter_mut().find(|tab| {
                tab.session_uid.as_deref() == Some(uid)
                    || (id.is_some()
                        && tab.chat_session_id.as_deref() == id
                        && tab.session_uid.is_none())
            })
        };
        if let Some(tab) = matched_tab {
            // Iced also drops nested agent_config unknowns by re-serializing its typed config.
            // Preserve other fields a newer desktop may have written.
            let mut value = serde_json::to_value(&*tab)?;
            let object = value.as_object_mut().context("Invalid workspace tab")?;
            for (key, value) in serde_json::to_value(&self.tab)?
                .as_object()
                .context("Invalid live tab")?
            {
                if acp
                    && !reserve_acp
                    && (matches!(key.as_str(), "dir" | "repo_dir")
                        || (reservation.is_some() && key == super::acp::OWNER_WORKSPACE_UID))
                    || acp
                        && matches!(
                            key.as_str(),
                            super::acp::OWNER_WORKSPACE_UID
                                | CATALOG_TAB_ID
                                | crate::local_agent::CHAT_ID
                        )
                        && object.contains_key(key)
                {
                    continue;
                }
                object.insert(key.clone(), value.clone());
            }
            *tab = serde_json::from_value(value)?;
            if reserve_acp && catalog_tab_id(tab).is_none() {
                tab.extra.insert(
                    CATALOG_TAB_ID.into(),
                    uuid::Uuid::new_v4().to_string().into(),
                );
            }
        } else if acp
            || !tabs
                .iter()
                .any(|tab| id.is_some() && tab.chat_session_id.as_deref() == id)
        {
            let mut tab = self.tab.clone();
            if reserve_acp {
                tab.extra.insert(
                    CATALOG_TAB_ID.into(),
                    uuid::Uuid::new_v4().to_string().into(),
                );
            }
            tabs.push(tab);
        } else {
            anyhow::bail!("Confirmed Claude session already belongs to another tab");
        }
        if let Some(id) = owner_to_record
            && !owned
            && (!workspace.chats.is_empty()
                || (claim_workspace && workspace.workspace_uid == self.workspace_uid))
            && !workspace.chats.iter().any(|chat| chat == id)
        {
            workspace.chats.push(id.into());
        }
        Ok(index)
    }
}

fn catalog_tab_id(tab: &WorkspaceTabConfig) -> Option<&str> {
    tab.extra
        .get(CATALOG_TAB_ID)?
        .as_str()
        .filter(|id| !id.is_empty())
}

pub(super) fn default_config() -> AgentBackendConfig {
    AgentBackendConfig::Claude {
        model: "default".into(),
        permission_mode: Some("default".into()),
        effort: None,
    }
}
pub(crate) fn tab(cwd: &Path, uid: String, id: Option<String>) -> WorkspaceTabConfig {
    WorkspaceTabConfig {
        extra: Default::default(),
        dir: cwd.to_string_lossy().into_owned(),
        repo_dir: Some(cwd.to_string_lossy().into_owned()),
        startup_command: None,
        tab_kind: Some("agent".into()),
        agent_config: Some(default_config()),
        chat_session_id: id,
        task_id: None,
        task_session_id: None,
        worker_shutdown_refused: false,
        session_uid: Some(uid),
    }
}

impl ChatPane {
    pub(crate) fn rebind_live_workspace(
        &mut self,
        previous: &WorkspaceConfig,
        next: &WorkspaceConfig,
    ) {
        if let Some(live) = &mut self.live_tab
            && (live
                .workspace_uid
                .as_ref()
                .is_some_and(|uid| previous.workspace_uid.as_ref() == Some(uid))
                || live.workspace_uid.is_none()
                    && live.workspace_name == previous.name
                    && live.workspace_dir == previous.dir)
        {
            live.workspace_name = next.name.clone();
            live.workspace_uid = next.workspace_uid.clone();
            live.workspace_dir = next.dir.clone();
            live.location = next.location.clone();
            live.legacy_session = next
                .remote_session
                .as_ref()
                .map(|session| session.session_name.clone());
        }
    }

    pub(super) fn init_live_tab(&mut self, cx: &mut Context<Self>) {
        let Some(launch) = &self.deferred_live else {
            return;
        };
        let workspace = cx
            .try_global::<crate::work_sidebar::IcedWorkSource>()
            .and_then(|source| source.owner.upgrade())
            .and_then(|owner| owner.read(cx).iced_workspace(launch.workspace?).cloned());
        if let Some(workspace) = workspace {
            self.live_tab = Some(LiveTab::new(
                launch.services.clone(),
                &workspace,
                tab(&self.saved.cwd, self.saved.uid.clone(), None),
            ));
            self.refresh_live_checkout_source(cx);
        }
    }
    pub(super) fn confirm_provider_id(&mut self, id: &str, cx: &mut Context<Self>) -> Result<()> {
        let claim = self
            .live_claim
            .as_ref()
            .context("Live chat has no conversation claim")?;
        self.claim_provider(claim, id)?;
        let Some(tab) = &mut self.live_tab else {
            anyhow::bail!("Live chat has no workspace persistence binding");
        };
        if self.persisted_id.as_deref() == Some(id) {
            return Ok(());
        }
        tab.tab.chat_session_id = Some(id.into());
        self.persist_live_tab(cx)
    }
    pub(super) fn persist_live_tab(&mut self, cx: &mut Context<Self>) -> Result<()> {
        let tab = self
            .live_tab
            .as_mut()
            .context("Live chat has no workspace persistence binding")?;
        tab.tab.session_uid = Some(self.saved.uid.clone());
        tab.tab.repo_dir = Some(self.saved.cwd.to_string_lossy().into_owned());
        tab.tab.agent_config = Some(self.controller.config.clone());
        let tab = tab.clone();
        let store = cx
            .try_global::<crate::workspace_config::LiveWorkspaces>()
            .context("Live workspace persistence owner is unavailable")?
            .0
            .clone();
        self.persisted_id = tab.tab.chat_session_id.clone();
        if matches!(self.controller.config.backend(), AgentBackend::Acp(_)) {
            return self.persist_acp_tab(tab, &store, cx);
        }
        let (reply, saved) = std::sync::mpsc::channel();
        self.shutdown
            .sender
            .send(ShutdownCommand::Persist(tab.submit(&store), reply))
            .map_err(|_| anyhow::anyhow!("Live chat persistence queue stopped"))?;
        if let Some(owner) = cx
            .try_global::<crate::work_sidebar::IcedWorkSource>()
            .and_then(|source| source.owner.upgrade())
            && let Some(workspace) =
                self.tab_context
                    .map(|(workspace, _)| workspace)
                    .or_else(|| {
                        self.deferred_live
                            .as_ref()
                            .and_then(|launch| launch.workspace)
                    })
        {
            owner.update(cx, |owner, cx| {
                owner.confirm_live_tab(workspace, tab.tab.clone(), cx)
            });
        }
        cx.spawn(async move |pane, cx| {
            // A Tokio oneshot would carry this foreground task's waker to the
            // shutdown thread. Keep receipt delivery independent of GPUI handles.
            let mut poll = crate::task_host::IngressPoll::default();
            let result = loop {
                match saved.try_recv() {
                    Ok(result) => break result,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        break Err("Live chat persistence queue stopped".into());
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        cx.background_executor().timer(poll.empty_poll(false)).await
                    }
                }
            };
            if let Err(error) = result {
                let _ = pane.update(cx, |pane, cx| {
                    pane.persisted_id = None;
                    pane.view
                        .update(cx, |view, cx| view.set_status_error(error, cx))
                });
            }
        })
        .detach();
        Ok(())
    }

    fn persist_acp_tab(
        &mut self,
        tab: LiveTab,
        store: &gitterm_core::desktop_store::DesktopStore,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let owner = cx
            .try_global::<crate::work_sidebar::IcedWorkSource>()
            .map(|source| source.owner.clone());
        let workspace = self
            .tab_context
            .map(|(workspace, _)| workspace)
            .or_else(|| {
                self.deferred_live
                    .as_ref()
                    .and_then(|launch| launch.workspace)
            });
        let claimed = owner
            .as_ref()
            .and_then(|owner| owner.upgrade())
            .is_some_and(|owner| {
                workspace.is_some_and(|workspace| {
                    owner
                        .read(cx)
                        .iced_catalog()
                        .is_some_and(|catalog| catalog.claims.contains(&workspace))
                })
            });
        let receipt =
            tab.submit_with_claim(store, true, claimed, LiveWorkspaceSaved::from_document);
        let (reply, saved) = tokio::sync::oneshot::channel();
        self.shutdown
            .sender
            .send(ShutdownCommand::PersistAcp(receipt, reply))
            .map_err(|_| anyhow::anyhow!("Live chat persistence queue stopped"))?;
        cx.spawn(async move |pane, cx| {
            let result = saved
                .await
                .unwrap_or_else(|_| Err("Live chat persistence queue stopped".into()));
            match result {
                Ok(saved) => {
                    if let Some(owner) = owner {
                        let _ = owner.update(cx, |owner, cx| {
                            owner.publish_workspace(saved, false, cx);
                        });
                    }
                }
                Err(error) => {
                    let _ = pane.update(cx, |pane, cx| {
                        pane.persisted_id = None;
                        pane.view
                            .update(cx, |view, cx| view.set_status_error(error, cx));
                    });
                }
            }
        })
        .detach();
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn resume(
        shutdown: Arc<RuntimeShutdown>,
        preview: Arc<gitterm_core::preview::Preview>,
        workspace: WorkspaceConfig,
        tab: WorkspaceTabConfig,
        remote: Option<remote::Binding>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Self> {
        let handle = cx
            .try_global::<crate::work_sidebar::IcedWorkSource>()
            .and_then(|source| source.owner.upgrade())
            .and_then(|owner| {
                let catalog = owner.read(cx).iced_catalog()?;
                let target = gitterm_core::workspace_config::WorkspaceTarget::of(&workspace);
                let mut matches = catalog.open().filter(|(_, row)| target.matches(row));
                let (id, _) = matches.next()?;
                matches.next().is_none().then_some(id)
            });
        Self::resume_for_workspace(
            shutdown, preview, workspace, tab, remote, handle, window, cx,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "restore carries the source workspace handle"
    )]
    pub(crate) fn resume_for_workspace(
        shutdown: Arc<RuntimeShutdown>,
        preview: Arc<gitterm_core::preview::Preview>,
        workspace: WorkspaceConfig,
        tab: WorkspaceTabConfig,
        remote: Option<remote::Binding>,
        workspace_handle: Option<crate::WorkspaceId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Self> {
        let config = tab
            .agent_config
            .clone()
            .context("Saved chat has no recorded backend configuration")?;
        let acp = matches!(config.backend(), AgentBackend::Acp(_));
        anyhow::ensure!(
            config.backend() == AgentBackend::Claude
                || (policy::is_live(cx) && matches!(config.backend(), AgentBackend::Acp(_))),
            "Resume for this recorded backend is unavailable"
        );
        let id = tab.chat_session_id.clone();
        let policy::ChatLaunchPolicy::Live { services } = policy::current(preview.clone(), cx)
        else {
            anyhow::bail!("Conversation resume not available in preview");
        };
        let folder = Path::new(&tab.dir);
        let cwd = tab
            .repo_dir
            .as_deref()
            .map(Path::new)
            .or_else(|| {
                workspace
                    .repos
                    .iter()
                    .map(Path::new)
                    .filter(|repo| folder.starts_with(repo))
                    .max_by_key(|repo| repo.as_os_str().len())
            })
            .unwrap_or(folder)
            .to_path_buf();
        let mut pane = Self::new_with_defaults(shutdown, preview, cwd, false, window, cx);
        if !acp {
            pane.bind_remote(remote, cx);
        }
        let legacy_acp_uid = acp
            .then(|| {
                tab.extra
                    .get(crate::local_agent::CHAT_ID)?
                    .as_str()?
                    .strip_prefix("acp-")
                    .filter(|uid| gitterm_core::session::valid_task_host_uid(uid))
            })
            .flatten();
        pane.controller.target.session_uid = tab
            .session_uid
            .as_deref()
            .or(legacy_acp_uid)
            .map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_owned);
        pane.controller.target.task_id = tab.task_id.clone();
        pane.controller.target.task_session_id = tab.task_session_id.clone();
        pane.saved.uid = pane.controller.target.session_uid.clone();
        pane.controller.adapter = ChatAdapter::default();
        pane.controller.source = pane
            .controller
            .adapter
            .begin_runtime(pane.controller.target.clone());
        pane.controller.adapter.bind_session(id.clone());
        pane.saved.session_id = id.clone();
        let launch = pane
            .deferred_live
            .as_mut()
            .context("Live launch policy missing")?;
        launch.caller = pane.saved.uid.clone();
        launch.workspace = workspace_handle;
        let launch_settings = launch.settings.clone();
        let claim = Arc::new(provider::ConversationClaim::claim(
            &services,
            &pane.saved.uid,
        )?);
        if let Some(id) = &id {
            match config.backend() {
                AgentBackend::Acp(agent) => claim.acp_id(agent, id)?,
                _ => pane.claim_provider(&claim, id)?,
            }
        }
        pane.live_claim = Some(claim);
        let mut tab = tab;
        tab.session_uid = Some(pane.saved.uid.clone());
        pane.live_tab = Some(LiveTab::new(services, &workspace, tab));
        if let Some(host_uid) = pane.durable_host_workspace_uid() {
            pane.durable_open_saved = workspace.tabs.iter().any(|stored| {
                stored.session_uid.as_ref() == Some(&pane.saved.uid)
                    && stored
                        .extra
                        .get(crate::local_agent::HOST_WORKSPACE_UID)
                        .and_then(serde_json::Value::as_str)
                        .or(workspace.workspace_uid.as_deref())
                        == Some(host_uid)
            });
        }
        pane.refresh_live_checkout_source(cx);
        if matches!(config.backend(), AgentBackend::Acp(_)) {
            let restoring = config.read_only_note().is_none() && id.is_some();
            if restoring {
                pane.controller
                    .adapter
                    .begin_history(pane.controller.target.clone(), config.clone())
                    .context("Saved ACP history cannot be restored")?;
            }
            pane.configure_acp(config, cx);
            if pane.controller.config.read_only_note().is_none() {
                #[cfg(test)]
                pane.register_acp_attention(cx);
            }
            if restoring && !crate::safe_mode::active(cx) {
                pane.history_loading = true;
            }
            return Ok(pane);
        }
        let AgentBackendConfig::Claude {
            model,
            permission_mode,
            effort,
        } = &config
        else {
            unreachable!()
        };
        let settings = gitterm_gpui_chat::composer::LaunchSettings {
            model: model.clone(),
            permission_mode: permission_mode.clone().unwrap_or_else(|| "default".into()),
            effort: effort.clone(),
        };
        *launch_settings.borrow_mut() = settings.clone();
        pane.view.update(cx, |view, cx| {
            view.set_live_launch_settings(&settings, cx);
        });
        if id.is_some() {
            pane.controller.config = config.clone();
            pane.deferred_history = Some(config);
        } else {
            pane.controller.seed_launch(&settings);
        }
        if pane.live_tab.as_ref().is_some_and(|t| {
            t.tab
                .extra
                .get("agent_chat_ended")
                .and_then(|v| v.as_bool())
                == Some(true)
        }) {
            pane.show_notice("Chat ended on the host".into(), cx);
        }
        Ok(pane)
    }
    pub(super) fn history_delegations(&self, cx: &gpui::App) -> Vec<(String, String)> {
        // History can finish before the async roster read. Iced uses its task
        // store here too, with original-tab preference over a resumed copy.
        let source = cx.try_global::<crate::work_sidebar::IcedWorkSource>();
        let mut tabs: Vec<_> = source.into_iter().flat_map(|source| source.workspaces.iter())
            .flat_map(|workspace| workspace.tabs.iter().filter_map(move |tab| {
                (tab.tab_kind.as_deref() == Some("agent")).then_some((
                    tab.session_uid.as_deref()?, tab.chat_session_id.as_deref(),
                    workspace.is_legacy_remote() || matches!(workspace.location,
                        Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent { .. })),
                ))
            })).collect();
        let this = tabs
            .iter()
            .position(|(uid, _, _)| *uid == self.controller.target.session_uid)
            .unwrap_or_else(|| {
                tabs.push((
                    &self.controller.target.session_uid,
                    self.saved.session_id.as_deref(),
                    self.remote.is_some(),
                ));
                tabs.len() - 1
            });
        let workers: Vec<_> =
            match crate::task_panel::host(cx).and_then(|host| host.store().as_ref()) {
                Some(store) => store.delegations().iter().collect(),
                None => self.cards.iter().map(|card| &card.delegation).collect(),
            };
        let mut times: Vec<_> = workers
            .into_iter()
            .filter(|worker| {
                gitterm_core::delegations::parent_tab_id(
                    &worker.parent,
                    tabs.iter()
                        .enumerate()
                        .map(|(index, (uid, chat, remote))| (index, *uid, *chat, *remote)),
                ) == Some(this)
            })
            .map(|worker| (worker.delegation_id.clone(), worker.created_at.clone()))
            .collect();
        times.sort_by_key(|(_, created)| gitterm_core::work::summary::parse_stamp(created));
        times
    }

    pub(crate) fn load_saved_history(&mut self, cx: &mut Context<Self>) {
        use crate::remote_client::SavedHistoryError;
        if let Some(retry) = &self.saved_history_retry
            && !Self::saved_history_link_is_ready(&retry.access, cx)
        {
            self.cancel_saved_history_retry();
        }
        if self.history_loading {
            return;
        }
        let local = self.is_agent_local()
            || self.remote.is_none() && self.durable_host_workspace_uid().is_some();
        let access = local
            .then(|| crate::local_agent::ready_access(cx).cloned())
            .flatten();
        if let Some(SavedLocalOpen::Failed(previous)) = &self.saved_local_open {
            if self.controller.runtime.is_some()
                || access
                    .as_ref()
                    .is_none_or(|ready| Arc::ptr_eq(previous, ready))
            {
                return;
            }
            self.saved_local_open = None;
        }
        if self.controller.runtime.is_none()
            && let Some(access) = &access
        {
            self.remote = Some(access.binding.clone());
            self.controller.remote = true;
        }
        if local
            && access.is_none()
            && self.deferred_history.is_some()
            && (self.remote.is_none() || cx.try_global::<crate::local_agent::Access>().is_some())
        {
            return;
        }
        let Some(config) = self.deferred_history.clone() else {
            if self.remote.is_some()
                && (self.agent_chat_id().is_some()
                    || (self.saved.session_id.is_some()
                        && self.durable_host_workspace_uid().is_some()))
                && self.controller.runtime.is_none()
            {
                self.attach_running_remote(cx);
            }
            return;
        };
        // Delivery can record live messages while this restored tab is hidden.
        // Admit history at selection, as Iced does, before starting any read.
        let Some((ticket, id)) = self
            .controller
            .adapter
            .begin_history(self.controller.target.clone(), config)
        else {
            self.deferred_history = None;
            return;
        };
        // Launch-setting events belong after admission; they are not live output.
        if let Some(launch) = &self.deferred_live {
            self.controller.seed_launch(&launch.settings.borrow());
        }
        self.view.update(cx, |view, cx| {
            view.set_read_only(Some("Restoring saved Claude session…".into()), cx);
        });
        self.history_loading = true;
        let remote = self.remote.clone();
        let delegations = if self.is_agent_local() {
            self.history_delegations(cx)
        } else {
            vec![]
        };
        let read = Arc::new(move || {
            if let Some(remote) = &remote {
                return remote
                    .client
                    .saved_chat_history(&remote.agent, &id, &delegations);
            }
            Err(SavedHistoryError::Unavailable(
                "Agent chat history unavailable".into(),
            ))
        });
        let executor = cx.background_executor().clone();
        let load = executor.spawn({
            let read = read.clone();
            async move { read() }
        });
        self._history_load = Some(cx.spawn(async move |pane, cx| {
            let mut result = load.await;
            let retrying = matches!(result, Err(SavedHistoryError::Unavailable(_)))
                && access.as_ref().is_some_and(|access| {
                    pane.update(cx, |pane, cx| {
                        if !pane.external_runs_visible
                            || !Self::saved_history_link_is_ready(access, cx)
                            || !pane.controller.adapter.state().accepts_history(
                                &ticket,
                                &pane.controller.target,
                                AgentBackend::Claude,
                            )
                        {
                            return false;
                        }
                        pane.saved_history_retry = Some(SavedHistoryRetry {
                            access: access.clone(),
                            ticket: ticket.clone(),
                        });
                        true
                    })
                    .unwrap_or(false)
                });
            if retrying {
                executor.timer(SAVED_HISTORY_RETRY_DELAY).await;
                if !pane
                    .update(cx, |pane, cx| pane.keep_saved_history_retry(&ticket, cx))
                    .unwrap_or(false)
                {
                    return;
                }
                result = executor.spawn(async move { read() }).await;
            }
            let _ = pane.update(cx, |pane, cx| {
                if retrying {
                    if !pane.keep_saved_history_retry(&ticket, cx) {
                        return;
                    }
                    pane.saved_history_retry = None;
                }
                pane.history_loading = false;
                let result = match result {
                    Err(error)
                        if local
                            && (access.is_some()
                                || matches!(error, SavedHistoryError::Unavailable(_))) =>
                    {
                        let error = match error {
                            SavedHistoryError::Unavailable(error)
                            | SavedHistoryError::Failed(error) => error,
                        };
                        if pane
                            .controller
                            .adapter
                            .defer_history(&ticket, &pane.controller.target)
                        {
                            if pane.controller.runtime.is_none() {
                                pane.remote = None;
                                pane.saved_local_open = access.map(SavedLocalOpen::Failed);
                            }
                            pane.resume_failed(error, cx);
                            pane.retry_visible_local_open(cx);
                        }
                        return;
                    }
                    Err(
                        SavedHistoryError::Unavailable(error) | SavedHistoryError::Failed(error),
                    ) => Err(error),
                    Ok(replay) => Ok(replay),
                };
                pane.deferred_history = None;
                match pane.controller.adapter.complete_history_replay(
                    &ticket,
                    &pane.controller.target,
                    AgentBackend::Claude,
                    result,
                ) {
                    Ok(Some(update)) => {
                        pane.resume_error = None;
                        pane.pending.push(update);
                        pane.view
                            .update(cx, |view, cx| view.set_read_only(None, cx));
                        pane.changed(cx);
                        if pane.remote.is_some() {
                            pane.attach_running_remote(cx);
                        }
                    }
                    Ok(None) => {}
                    Err(error) => pane.resume_failed(error, cx),
                }
            });
        }));
    }

    fn saved_history_link_is_ready(
        access: &Arc<crate::local_agent::ReadyAccess>,
        cx: &gpui::App,
    ) -> bool {
        crate::local_agent::ready_access(cx).is_some_and(|ready| Arc::ptr_eq(access, ready))
    }

    fn keep_saved_history_retry(
        &mut self,
        ticket: &gitterm_core::chat::state::HistoryTicket,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(retry) = self
            .saved_history_retry
            .as_ref()
            .filter(|retry| &retry.ticket == ticket)
        else {
            return false;
        };
        if self.external_runs_visible && Self::saved_history_link_is_ready(&retry.access, cx) {
            return true;
        }
        self.cancel_saved_history_retry();
        if self.external_runs_visible {
            self.load_saved_history(cx);
        }
        false
    }

    pub(super) fn cancel_saved_history_retry(&mut self) {
        if let Some(retry) = self.saved_history_retry.take() {
            self.controller
                .adapter
                .defer_history(&retry.ticket, &self.controller.target);
            self._history_load = None;
            self.history_loading = false;
        }
    }

    pub(crate) fn select_saved_history(&mut self, cx: &mut Context<Self>) {
        if self.controller.runtime.is_none()
            && matches!(self.saved_local_open, Some(SavedLocalOpen::Failed(_)))
            && crate::local_agent::ready_access(cx).is_some()
        {
            self.saved_local_open = None;
        }
        self.load_saved_history(cx);
    }

    pub(super) fn retry_visible_local_open(&mut self, cx: &mut Context<Self>) {
        // Ready may have arrived while history or the first receiver was busy.
        if self.external_runs_visible
            && let Some(SavedLocalOpen::Failed(previous)) = &self.saved_local_open
            && crate::local_agent::ready_access(cx)
                .is_some_and(|ready| !Arc::ptr_eq(previous, ready))
        {
            self.load_saved_history(cx);
        }
    }

    pub(super) fn resume_failed(&mut self, error: String, cx: &mut Context<Self>) {
        self.resume_error = Some(error.clone());
        self.view.update(cx, |view, cx| {
            view.set_read_only(Some(error.clone()), cx);
            view.set_status_error(error, cx);
        });
        cx.notify();
    }
    pub(super) fn fresh_chat(&mut self, cx: &mut Context<Self>) {
        if self.history_loading
            || (self.controller.runtime.is_some() && self.resume_error.is_none())
        {
            return;
        }
        if self.is_remote() {
            self.fresh_chat_resolved(None, cx);
            return;
        }
        let cwd = self.saved.cwd.clone();
        let workspace = self
            .live_tab
            .as_ref()
            .map(|tab| PathBuf::from(&tab.workspace_dir));
        let query = match crate::content::client::FolderQuery::for_app(cx) {
            Ok(query) => query,
            #[cfg(test)]
            Err(_)
                if cx
                    .try_global::<crate::local_agent::lifecycle::HealthHub>()
                    .is_none() =>
            {
                let fallback = workspace.filter(|path| !cwd.is_dir() && path.is_dir());
                self.fresh_chat_resolved(fallback, cx);
                return;
            }
            Err(error) => {
                self.view
                    .update(cx, |view, cx| view.set_status_error(error, cx));
                return;
            }
        };
        let uid = self.saved.uid.clone();
        let session = self.saved.session_id.clone();
        cx.spawn(async move |chat, cx| {
            let result = query
                .read(
                    std::iter::once(cwd.clone())
                        .chain(workspace.clone())
                        .collect(),
                    None,
                )
                .await;
            _ = chat.update(cx, |chat, cx| {
                if chat.saved.uid != uid
                    || chat.saved.session_id != session
                    || chat.saved.cwd != cwd
                {
                    return;
                }
                match result {
                    Ok(rows) if rows.get(&cwd).and_then(|fact| fact.is_directory) == Some(true) => {
                        chat.fresh_chat_resolved(None, cx);
                    }
                    Ok(rows) => {
                        let is_directory = |path| rows.get(path).and_then(|fact| fact.is_directory);
                        let known_missing = is_directory(&cwd) == Some(false);
                        match workspace {
                            None if known_missing => {}
                            Some(workspace)
                                if known_missing && is_directory(&workspace) == Some(true) =>
                            {
                                chat.fresh_chat_resolved(Some(workspace), cx);
                            }
                            Some(workspace)
                                if known_missing && is_directory(&workspace) == Some(false) =>
                            {
                                chat.resume_failed(
                                    format!(
                                        "Chat directory is still missing: {}",
                                        workspace.display()
                                    ),
                                    cx,
                                );
                            }
                            // Unknown is not missing: keep the chat and say so.
                            _ => chat.view.update(cx, |view, cx| {
                                view.set_status_error(FOLDER_UNKNOWN.into(), cx)
                            }),
                        }
                    }
                    Err(error) => chat
                        .view
                        .update(cx, |view, cx| view.set_status_error(error, cx)),
                }
            });
        })
        .detach();
    }

    fn fresh_chat_resolved(&mut self, cwd: Option<PathBuf>, cx: &mut Context<Self>) {
        self.detach_remote_runtime();
        self.shutdown_runtime(cx);
        self.deferred_history = None;
        self.saved_local_open = None;
        // Keep the old provider session untouched; only this pane's binding is reset.
        if let Some(cwd) = cwd {
            self.saved.cwd = cwd;
            if let Some(tab) = &mut self.live_tab {
                tab.tab.dir = self.saved.cwd.to_string_lossy().into_owned();
            }
        }
        self.live_claim = None;
        let old_target = self.controller.target.clone();
        let config = self.controller.config.clone();
        if let Some(tab) = &mut self.live_tab {
            tab.tab.extra.remove(crate::local_agent::CHAT_ID);
        }
        self.controller = Controller::new();
        self.controller.config = config;
        self.controller.live = true;
        self.controller.remote = self.remote.is_some();
        self.controller.target.tab_id = old_target.tab_id;
        self.controller.target.task_id = old_target.task_id;
        self.controller.target.task_session_id = old_target.task_session_id;
        self.saved.uid = self.controller.target.session_uid.clone();
        if let Some(launch) = &mut self.deferred_live {
            launch.caller = self.saved.uid.clone();
        }
        if let Some(owner) = cx
            .try_global::<crate::work_sidebar::IcedWorkSource>()
            .and_then(|source| source.owner.upgrade())
        {
            let entity = cx.entity();
            owner.update(cx, |owner, _| {
                owner.chats.remove(&old_target.session_uid);
                owner.chats.insert(self.saved.uid.clone(), entity);
                if let Some((workspace, session)) = self.tab_context {
                    owner.bind_mounted_caller(workspace, self.saved.uid.clone(), session);
                    if let Some(tab) = owner.model.session_contexts.get_mut(&session) {
                        tab.follow.tracker = Default::default();
                    }
                }
            });
        }
        self.controller.source = self
            .controller
            .adapter
            .begin_runtime(self.controller.target.clone());
        if let Some(launch) = &self.deferred_live {
            self.controller.seed_launch(&launch.settings.borrow());
        }
        self.persisted_id = None;
        self.durable_open_saved = false;
        self.attach_after_save = false;
        self.durable_open_save = None;
        self.saved.session_id = None;
        self.saved.records.clear();
        self.resume_error = None;
        self.rejected_agent_open = false;
        self.failed_agent_open = None;
        if let Some(tab) = &mut self.live_tab {
            tab.tab.extra.remove(super::acp::OWNER_WORKSPACE_UID);
            tab.tab.chat_session_id = None;
            tab.tab.session_uid = Some(self.saved.uid.clone());
            tab.tab.repo_dir = Some(self.saved.cwd.to_string_lossy().into_owned());
        }
        self.pending.push(Update {
            presentation: Some(gitterm_gpui_chat::adapter::Presentation::Replay),
            ..Default::default()
        });
        let settings = self
            .deferred_live
            .as_ref()
            .map(|launch| launch.settings.borrow().clone())
            .unwrap_or_default();
        self.view.update(cx, |view, cx| {
            view.set_live_launch_settings(&settings, cx);
            view.set_status_error("Fresh chat · send a message to start".into(), cx);
        });
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    pub(super) fn install_store(root: &Path, cx: &mut gpui::App) {
        let store = gitterm_core::desktop_store::DesktopStore::open(root).unwrap();
        cx.set_global(crate::workspace_config::LiveWorkspaces(store));
    }
    pub(super) fn workspace(dir: &Path) -> WorkspaceConfig {
        serde_json::from_value(serde_json::json!({"name":"Synthetic", "dir":dir, "abbrev":"S", "color":"blue", "tabs":[]})).unwrap()
    }
    #[test]
    fn confirmed_identity_preserves_document_and_refuses_invalid_or_conflicting_state() {
        let dir = tempfile::tempdir_in("/private/tmp").unwrap();
        let services = ServiceContext::production(dir.path(), "resume-write-test").unwrap();
        let workspace = workspace(&dir.path().join("cwd"));
        let mut tab = tab(
            Path::new(&workspace.dir),
            "saved-caller".into(),
            Some("confirmed-id".into()),
        );
        tab.agent_config = Some(AgentBackendConfig::Claude {
            model: "opus".into(),
            permission_mode: Some("plan".into()),
            effort: Some("max".into()),
        });
        let path = dir.path().join("workspaces.json");
        let document = serde_json::json!({"future":"keep", "active_workspace":0, "workspaces":[{
            "name":workspace.name, "dir":workspace.dir, "abbrev":"S", "color":"blue", "future":42,
            "tabs":[{"dir":workspace.dir,"startup_command":"do not run","future":true}]
        }]});
        std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        let store = gitterm_core::desktop_store::DesktopStore::open(dir.path()).unwrap();
        let live = LiveTab::new(services, &workspace, tab.clone());
        live.persist(&store).unwrap();
        live.persist(&store).unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["future"], "keep");
        assert_eq!(saved["workspaces"][0]["future"], 42);
        assert_eq!(
            saved["workspaces"][0]["tabs"][0],
            document["workspaces"][0]["tabs"][0]
        );
        assert_eq!(saved["workspaces"][0]["tabs"].as_array().unwrap().len(), 2);
        let roundtrip: gitterm_core::workspace_config::WorkspacesFile =
            serde_json::from_value(saved).unwrap();
        let iced = &roundtrip.workspaces[0].tabs[1];
        assert_eq!(iced.chat_session_id.as_deref(), Some("confirmed-id"));
        assert_eq!(
            serde_json::to_value(&iced.agent_config).unwrap(),
            serde_json::to_value(&tab.agent_config).unwrap()
        );
        let mut conflicting = live.clone();
        conflicting.tab.session_uid = Some("other-caller".into());
        let before = std::fs::read(&path).unwrap();
        assert!(conflicting.persist(&store).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        drop(store);
        std::fs::write(&path, b"{partial").unwrap();
        let refused = gitterm_core::desktop_store::DesktopStore::open(dir.path()).unwrap();
        assert!(live.persist(&refused).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{partial");
    }
    #[gpui::test]
    fn missing_agent_history_keeps_saved_chat_read_only(cx: &mut gpui::TestAppContext) {
        use gitterm_core::remote::config::{RemoteAgentAuthConfig, RemoteAgentConfig};
        cx.background_executor.allow_parking();
        let _cleanup = crate::test_app::Cleanup::new(cx);
        cx.update(gpui_component::init);
        let (dir, preview) = super::super::tests::fixture();
        let services =
            ServiceContext::production(&dir.path().join("live"), "missing-history").unwrap();
        cx.update(|cx| policy::install_live(services, cx).unwrap());
        let (pane, cx) = cx.add_window_view(|window, cx| {
            ChatPane::resume_for_workspace(
                RuntimeShutdown::new(),
                preview,
                workspace(dir.path()),
                tab(
                    dir.path(),
                    "missing-history-caller".into(),
                    Some("missing-history-id".into()),
                ),
                None,
                None,
                window,
                cx,
            )
            .unwrap()
        });
        let (_runtime, find) = crate::find_sidebar::tests::attach_find_fixture(
            cx,
            &dir.path().join("find-agent"),
            &dir.path().join("find-home"),
            Default::default(),
            true,
        );
        let token = dir.path().join("fixture-token");
        std::fs::write(&token, "fixture").unwrap();
        let backend = RemoteAgentConfig {
            id: "fixture".into(),
            name: "Fixture".into(),
            endpoint: find.backend.config().endpoint.clone(),
            auth: RemoteAgentAuthConfig::Token {
                token_ref: format!("file:{}", token.display()),
            },
            shell_command: None,
            session_commands: Default::default(),
        };
        let binding = |agent| remote::Binding {
            agent_local: true,
            agent,
            tools_workspace: None,
            client: Arc::new(crate::remote_client::AgentClient::default()),
            running_chats: Default::default(),
        };
        let live = binding(backend.clone());
        let replay = live
            .client
            .chat_history_replay(&live.agent, "missing-history-id", &[])
            .expect("a live chat can have a stream gap before its first message");
        assert!(replay.events.is_empty());
        assert!(replay.source_times.is_empty());
        let mut offline = backend.clone();
        offline.endpoint = "http://127.0.0.1:9".into();
        pane.update(cx, |pane, cx| {
            pane.bind_remote(Some(binding(offline)), cx);
            pane.load_saved_history(cx);
        });
        crate::find_sidebar::tests::wait_find(cx, |cx| {
            pane.read_with(cx, |pane, _| {
                !pane.history_loading && pane.resume_error.is_some()
            })
        });
        pane.update(cx, |pane, cx| {
            assert!(
                pane.deferred_history.is_some(),
                "transport failure must preserve the saved load"
            );
            pane.bind_remote(Some(binding(backend)), cx);
            pane.load_saved_history(cx);
        });
        crate::find_sidebar::tests::wait_find(cx, |cx| {
            pane.read_with(cx, |pane, _| {
                !pane.history_loading && pane.deferred_history.is_none()
            })
        });
        pane.read_with(cx, |pane, _| {
            assert_eq!(
                pane.resume_error.as_deref(),
                Some("Saved Claude session not found: missing-history-id")
            );
            assert!(pane.controller.runtime.is_none());
            assert_eq!(pane.saved.session_id.as_deref(), Some("missing-history-id"));
        });
    }

    #[gpui::test]
    fn tru274_w6a_bg33_saved_local_history_waits_until_selected(cx: &mut gpui::TestAppContext) {
        let _cleanup = crate::test_app::Cleanup::new(cx);
        cx.update(gpui_component::init);
        let (dir, preview) = super::super::tests::fixture();
        let services =
            ServiceContext::production(&dir.path().join("live"), "lazy-history").unwrap();
        cx.update(|cx| policy::install_live(services, cx).unwrap());
        let projects = dir.path().join("placeholder-projects");
        std::fs::create_dir_all(projects.join("slug")).unwrap();
        std::fs::write(
            projects.join("slug/placeholder-history-bg33.jsonl"),
            "{\"type\":\"user\",\"message\":{\"content\":\"placeholder history\"}}\n",
        )
        .unwrap();
        let (pane, cx) = cx.add_window_view(|window, cx| {
            let mut pane = ChatPane::resume_for_workspace(
                RuntimeShutdown::new(),
                preview.clone(),
                workspace(dir.path()),
                tab(
                    dir.path(),
                    "placeholder-caller".into(),
                    Some("placeholder-history-bg33".into()),
                ),
                None,
                None,
                window,
                cx,
            )
            .unwrap();
            history_fixture::bind(&mut pane, projects, vec![], cx);
            pane
        });
        cx.run_until_parked();
        pane.read_with(cx, |pane, _| {
            assert!(!pane.history_loading);
            assert!(!pane.controller.chat_facts.has_pending());
            assert!(
                !format!("{:?}", pane.controller.adapter.state().conversation)
                    .contains("placeholder history")
            );
            assert!(pane.controller.runtime.is_none());
        });
        let facts = gitterm_core::chat_facts::runtime::facts_path(
            &gitterm_core::chat_facts::runtime::facts_dir(&dir.path().join("live")),
            gitterm_core::chats::ChatBackend::Claude,
            "placeholder-history-bg33",
        )
        .unwrap();
        assert!(!facts.exists(), "hidden history must not schedule catch-up");
        pane.update(cx, |pane, cx| pane.load_saved_history(cx));
        let shutdown = pane.read_with(cx, |pane, _| pane.shutdown.clone());
        shutdown.drain().unwrap();
        cx.run_until_parked();
        pane.update(cx, |pane, cx| {
            assert!(!pane.controller.chat_facts.has_pending());
            assert!(
                format!("{:?}", pane.controller.adapter.state().conversation)
                    .contains("placeholder history")
            );
            pane.quit_runtime(cx);
        });
        shutdown.drain().unwrap();
        assert!(
            !facts.exists(),
            "history display must leave saved facts to the agent"
        );
    }

    #[gpui::test]
    fn tru274_review_f3_live_delivery_prevents_deferred_history_read(
        cx: &mut gpui::TestAppContext,
    ) {
        let _cleanup = crate::test_app::Cleanup::new(cx);
        cx.update(gpui_component::init);
        let (dir, preview) = super::super::tests::fixture();
        let services = ServiceContext::production(&dir.path().join("live"), "placeholder").unwrap();
        cx.update(|cx| policy::install_live(services, cx).unwrap());
        let projects = dir.path().join("placeholder-projects");
        std::fs::create_dir_all(projects.join("slug")).unwrap();
        std::fs::write(
            projects.join("slug/placeholder-history-f3.jsonl"),
            "{\"type\":\"user\",\"message\":{\"content\":\"placeholder delivery\"}}\n",
        )
        .unwrap();
        let (pane, cx) = cx.add_window_view(|window, cx| {
            let mut pane = ChatPane::resume_for_workspace(
                RuntimeShutdown::new(),
                preview.clone(),
                workspace(dir.path()),
                tab(
                    dir.path(),
                    "placeholder-caller".into(),
                    Some("placeholder-history-f3".into()),
                ),
                None,
                None,
                window,
                cx,
            )
            .unwrap();
            history_fixture::bind(&mut pane, projects, vec![], cx);
            pane
        });
        let expected = pane.update(cx, |pane, cx| {
            // The unselected pane's delivery receiver records a live exchange.
            let target = pane.target();
            let source = pane.controller.adapter.begin_runtime(target.clone());
            pane.controller
                .adapter
                .receive(
                    &source,
                    &target,
                    AgentEvent::Harness(gitterm_core::chat::types::HarnessEvent::TextDelta(
                        "placeholder delivery".into(),
                    )),
                    None,
                    |_, _| {},
                )
                .unwrap();
            let expected = pane.controller.adapter.state().conversation.len();
            pane.load_saved_history(cx);
            assert!(
                !pane.history_loading,
                "admission must be checked when selection starts the read"
            );
            expected
        });
        cx.run_until_parked();
        pane.read_with(cx, |pane, _| {
            assert_eq!(pane.controller.adapter.state().conversation.len(), expected);
            assert!(pane.resume_error.is_none());
        });
    }

    #[gpui::test]
    fn async_history_is_shown_once_claims_before_send_and_requires_explicit_fresh(
        cx: &mut gpui::TestAppContext,
    ) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        cx.update(gpui_component::init);
        let (dir, preview) = super::super::tests::fixture();
        let services = ServiceContext::production(&dir.path().join("live"), "resume-test").unwrap();
        cx.update(|cx| policy::install_live(services.clone(), cx).unwrap());
        let projects = dir.path().join("synthetic-projects");
        std::fs::create_dir_all(projects.join("slug")).unwrap();
        let id = format!(
            "synthetic-{}",
            dir.path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .replace('.', "")
        );
        std::fs::write(
            projects.join("slug").join(format!("{id}.jsonl")),
            "{\"type\":\"user\",\"message\":{\"content\":\"restored once\"}}\n",
        )
        .unwrap();
        let workspace = workspace(dir.path());
        let mut tab = tab(dir.path(), "synthetic-caller".into(), Some(id));
        tab.agent_config = Some(AgentBackendConfig::Claude {
            model: "opus".into(),
            permission_mode: Some("plan".into()),
            effort: Some("max".into()),
        });
        let (pane, cx) = cx.add_window_view(|window, cx| {
            let mut pane = ChatPane::resume_from(
                RuntimeShutdown::new(),
                preview.clone(),
                workspace.clone(),
                tab.clone(),
                Some(projects.clone()),
                window,
                cx,
            )
            .unwrap();
            assert!(pane.history_loading);
            let receipt = pane.dispatch(
                ChatIntent::Send {
                    text: "blocked while loading".into(),
                    images: vec![],
                },
                cx,
            );
            assert!(matches!(
                receipt.state,
                gitterm_gpui_chat::adapter::ReceiptState::Rejected(_)
            ));
            assert!(pane.controller.runtime.is_none());
            pane
        });
        pane.read_with(cx, |pane, _| {
            assert!(pane.controller.runtime.is_none());
        });
        cx.run_until_parked();
        pane.read_with(cx, |pane, _| {
            assert!(!pane.history_loading);
            assert!(pane.resume_error.is_none(), "{:?}", pane.resume_error);
            assert_eq!(pane.user_prompts(), ["restored once"]);
            assert!(pane.controller.runtime.is_none());
            assert_eq!(
                pane.deferred_live.as_ref().unwrap().settings.borrow().model,
                "opus"
            );
            let config = pane
                .live_tab
                .as_ref()
                .unwrap()
                .tab
                .agent_config
                .clone()
                .unwrap();
            let mut adapter = ChatAdapter::default();
            adapter.bind_session(pane.saved.session_id.clone());
            assert!(
                adapter
                    .begin_history(pane.target(), config.clone())
                    .is_some()
            );
            assert!(adapter.begin_history(pane.target(), config).is_none());
        });
        std::fs::create_dir_all(services.state_root()).unwrap();
        let path = services.state_root().join("workspaces.json");
        let document = serde_json::json!({"active_workspace":0,"workspaces":[{
            "name":workspace.name,"dir":workspace.dir,"abbrev":"S","color":"blue","tabs":[tab.clone()]
        }]});
        std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        cx.update(|_, cx| install_store(services.state_root(), cx));
        let (release, gate) = std::sync::mpsc::channel();
        pane.update(cx, |pane, cx| {
            assert!(pane.persisted_id.is_none());
            pane.shutdown
                .sender
                .send(ShutdownCommand::Wait(gate))
                .unwrap();
            let id = pane.saved.session_id.clone().unwrap();
            pane.confirm_provider_id(&id, cx).unwrap();
        });
        // Poll the foreground receipt before the shutdown thread completes it.
        // A oneshot would retain that task's GPUI waker on the worker thread.
        cx.run_until_parked();
        release.send(()).unwrap();
        pane.update(cx, |pane, _| pane.shutdown.drain().unwrap());
        cx.run_until_parked();
        let persisted: gitterm_core::workspace_config::WorkspacesFile =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            persisted.workspaces[0].tabs[0].chat_session_id,
            tab.chat_session_id
        );
        assert_eq!(
            persisted.workspaces[0].tabs[0].session_uid.as_deref(),
            Some("synthetic-caller")
        );
        cx.update(|window, cx| {
            // A second pane is refused even though no process was started.
            let mut failure = None;
            let duplicate = cx.new(|cx| {
                match ChatPane::resume_from(
                    RuntimeShutdown::new(),
                    preview.clone(),
                    workspace.clone(),
                    tab.clone(),
                    Some(projects.clone()),
                    window,
                    cx,
                ) {
                    Ok(_) => panic!("duplicate claim accepted"),
                    Err(error) => {
                        failure = Some(error);
                        ChatPane::history(
                            RuntimeShutdown::new(),
                            pane.read(cx).saved.clone(),
                            window,
                            cx,
                        )
                    }
                }
            });
            assert!(failure.unwrap().to_string().contains("already open"));
            drop(duplicate);
            pane.update(cx, |pane, cx| pane.close(cx));
        });
        tab.session_uid = Some("missing-caller".into());
        tab.chat_session_id = Some("missing-session".into());
        cx.update(|window, cx| {
            pane.update(cx, |pane, cx| {
                *pane = ChatPane::resume_from(
                    RuntimeShutdown::new(),
                    preview,
                    workspace,
                    tab,
                    Some(projects),
                    window,
                    cx,
                )
                .unwrap()
            });
        });
        cx.run_until_parked();
        pane.update(cx, |pane, cx| {
            assert!(pane.resume_error.as_ref().unwrap().contains("not found"));
            assert!(matches!(
                pane.dispatch(
                    ChatIntent::Send {
                        text: "must not launch".into(),
                        images: vec![]
                    },
                    cx
                )
                .state,
                gitterm_gpui_chat::adapter::ReceiptState::Rejected(_)
            ));
            assert!(pane.controller.runtime.is_none());
            assert_eq!(pane.saved.session_id.as_deref(), Some("missing-session"));
            let old_uid = pane.saved.uid.clone();
            pane.fresh_chat(cx);
            assert_ne!(pane.saved.uid, old_uid);
            assert_eq!(pane.deferred_live.as_ref().unwrap().caller, pane.saved.uid);
            assert!(pane.resume_error.is_none());
            assert!(pane.saved.session_id.is_none());
            assert!(pane.controller.runtime.is_none());
        });
        cx.run_until_parked();
    }
    #[gpui::test]
    fn tab_context_chat_identity_reset_keeps_tab_and_restarts_follow_events(
        cx: &mut gpui::TestAppContext,
    ) {
        use gitterm_core::chat::types::HarnessEvent;
        let _test_app = crate::test_app::Cleanup::new(cx);
        cx.background_executor.allow_parking();
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let repo = repo.canonicalize().unwrap();
        let linked = temp.path().join("linked");
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec![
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
            ],
            vec![
                "worktree",
                "add",
                "-qb",
                "feature",
                linked.to_str().unwrap(),
            ],
        ] {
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
        }
        let linked = linked.canonicalize().unwrap();
        let services =
            ServiceContext::production(&temp.path().join("live"), "reset-follow-test").unwrap();
        cx.update(|cx| policy::install_live(services, cx).unwrap());
        let (_root, shell, cx) = crate::h2_tests::fixture_with(cx, false, |file| {
            file["active_workspace"] = serde_json::json!(0);
            file["workspaces"].as_array_mut().unwrap().truncate(1);
            file["workspaces"][0]["dir"] = serde_json::json!(repo);
            file["workspaces"][0]["tabs"] = serde_json::json!([]);
        });
        cx.update(|_, cx| {
            cx.set_global(crate::content::client::FixtureFolders(
                temp.path().canonicalize().unwrap(),
            ))
        });
        shell.update_in(cx, |shell, window, cx| {
            shell.new_claude_chat(None, window, cx)
        });
        let (owner, binding, chat) = shell.read_with(cx, |shell, cx| {
            let state = shell.active(cx);
            let session = state.active_session.unwrap();
            let pane = state.panes[&crate::session_pane_id(session)].read(cx);
            let crate::pane::PaneContent::PreviewChat(chat) = &pane.content else {
                panic!("chat");
            };
            (
                shell.owner.clone(),
                (state.workspace.id, session),
                chat.clone(),
            )
        });
        let event = |path: Option<&Path>| {
            RuntimeEvent::Harness(HarnessEvent::CheckoutContext(
                gitterm_core::chat::types::CheckoutContext {
                    checkout: path.map(Path::to_path_buf),
                    branch: path.map(|_| "feature".into()),
                    label: path.map(|_| "linked".into()),
                },
            ))
        };
        let wait_root = |path: &Path, cx: &mut gpui::VisualTestContext| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            loop {
                cx.run_until_parked();
                if owner.read_with(cx, |owner, _| owner.model.workspaces[0].root == path) {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "reset chat did not follow {}",
                    path.display()
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        };
        chat.update(cx, |chat, cx| {
            chat.receive_runtime_event(&chat.runtime_source(), event(Some(&linked)), cx);
            // An established conversation is longer than the reset's settings.
            for index in 0..8 {
                chat.receive_runtime_event(
                    &chat.runtime_source(),
                    RuntimeEvent::Harness(HarnessEvent::ItemCompleted {
                        id: format!("old-tool-{index}"),
                        output: String::new(),
                        is_error: false,
                    }),
                    cx,
                );
            }
        });
        wait_root(&linked, cx);
        let (old_uid, stamp, count) = chat.read_with(cx, |chat, _| {
            (
                chat.target().session_uid,
                chat.runtime_source(),
                chat.conversation_events().len(),
            )
        });
        // No answer about the folder keeps the chat and tells the user.
        let folders = |path: &Path, cx: &mut gpui::VisualTestContext| {
            let folders = crate::content::client::FixtureFolders(path.into());
            cx.update(|_, cx| cx.set_global(folders));
        };
        folders(&temp.path().join("elsewhere"), cx);
        chat.update(cx, |chat, cx| chat.fresh_chat(cx));
        cx.run_until_parked();
        assert_eq!(
            chat.read_with(cx, |chat, _| chat.target().session_uid),
            old_uid
        );
        assert!(cx.debug_bounds("composer-notice").is_some());
        folders(temp.path(), cx);
        chat.update(cx, |chat, cx| chat.fresh_chat(cx));
        // The reset waits for the agent's answer about the chat's folder.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            if chat.read_with(cx, |chat, _| chat.target().session_uid != old_uid) {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "chat was not reset");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let new_count = chat.update(cx, |chat, cx| {
            assert_eq!(chat.tab_context(), Some(binding));
            assert_ne!(chat.target().session_uid, old_uid);
            assert!(chat.controller.runtime.is_none());
            chat.receive_runtime_event(&chat.runtime_source(), event(None), cx);
            chat.receive_runtime_event(&stamp, event(Some(&linked)), cx);
            chat.conversation_events().len()
        });
        assert!(new_count < count);
        owner.read_with(cx, |owner, _| {
            assert!(!owner.chats.contains_key(&old_uid));
        });
        wait_root(&repo, cx);
        shell.read_with(cx, |shell, cx| {
            assert_eq!(shell.active(cx).active_session, Some(binding.1));
        });
    }

    #[gpui::test]
    fn missing_saved_cwd_offers_fresh_in_the_workspace_without_launching(
        cx: &mut gpui::TestAppContext,
    ) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        cx.update(gpui_component::init);
        let (dir, preview) = super::super::tests::fixture();
        let services =
            ServiceContext::production(&dir.path().join("live"), "missing-cwd-test").unwrap();
        cx.update(|cx| policy::install_live(services, cx).unwrap());
        let workspace = workspace(dir.path());
        let tab = tab(
            &dir.path().join("gone"),
            "missing-cwd-caller".into(),
            Some("missing-cwd-session".into()),
        );
        let (pane, cx) = cx.add_window_view(|window, cx| {
            ChatPane::resume_from(
                RuntimeShutdown::new(),
                preview,
                workspace,
                tab,
                Some(dir.path().join("synthetic-projects")),
                window,
                cx,
            )
            .unwrap()
        });
        cx.run_until_parked();
        pane.update(cx, |pane, cx| {
            assert!(
                pane.resume_error
                    .as_deref()
                    .unwrap()
                    .contains("directory is missing")
            );
            assert!(pane.controller.runtime.is_none());
            pane.bind_remote(None, cx);
            pane.fresh_chat(cx);
            assert_eq!(pane.saved.cwd, dir.path());
            assert!(pane.saved.session_id.is_none());
            assert!(pane.resume_error.is_none());
            assert!(pane.controller.runtime.is_none());
        });
        cx.run_until_parked();
    }
}

#[cfg(test)]
mod history_fixture {
    use super::*;
    use crate::remote_client::{Offline, RemoteClient, SavedHistoryError};
    use gitterm_core::{
        chat::history::{HistoryReplay, load_claude_session_replay},
        remote::{
            client::RemoteAgentHandshake,
            config::{RemoteAgentAuthConfig, RemoteAgentConfig},
            phone_panel::PairedPhoneInfo,
            source::SourceDirListing,
            ssh_sessions::{RemoteHostConfig, RemoteSessionsSnapshot},
        },
    };

    struct Client {
        projects: PathBuf,
        cwd: PathBuf,
        delegations: Vec<(String, String)>,
    }

    impl RemoteClient for Client {
        fn handshake(&self, _: &RemoteAgentConfig) -> Result<RemoteAgentHandshake, String> {
            Err("Fixture only serves saved history".into())
        }

        fn list_dir(&self, remote: &RemoteAgentConfig, dir: String) -> SourceDirListing {
            Offline.list_dir(remote, dir)
        }

        fn list_sessions(&self, host: &RemoteHostConfig) -> RemoteSessionsSnapshot {
            Offline.list_sessions(host)
        }

        fn list_phones(&self, remote: &RemoteAgentConfig) -> Result<Vec<PairedPhoneInfo>, String> {
            Offline.list_phones(remote)
        }

        fn saved_chat_history(
            &self,
            _: &RemoteAgentConfig,
            id: &str,
            _: &[(String, String)],
        ) -> Result<HistoryReplay, SavedHistoryError> {
            load_claude_session_replay(&self.projects, id, &self.cwd, &self.delegations)
                .map_err(SavedHistoryError::Failed)
        }

        fn running_chats(
            &self,
            _: &RemoteAgentConfig,
        ) -> Result<crate::remote_client::RunningChatList, String> {
            Ok(vec![])
        }
    }

    pub(super) fn bind(
        pane: &mut ChatPane,
        projects: PathBuf,
        delegations: Vec<(String, String)>,
        cx: &mut Context<ChatPane>,
    ) {
        let client = Arc::new(Client {
            projects,
            cwd: pane.saved.cwd.clone(),
            delegations,
        });
        pane.bind_remote(
            Some(remote::Binding {
                agent_local: false,
                tools_workspace: None,
                agent: RemoteAgentConfig {
                    id: "history-fixture".into(),
                    name: "History fixture".into(),
                    endpoint: "http://127.0.0.1:9".into(),
                    auth: RemoteAgentAuthConfig::Token {
                        token_ref: String::new(),
                    },
                    shell_command: None,
                    session_commands: Default::default(),
                },
                client,
                running_chats: Default::default(),
            }),
            cx,
        );
    }
}

#[cfg(test)]
impl ChatPane {
    fn resume_from(
        shutdown: Arc<RuntimeShutdown>,
        preview: Arc<gitterm_core::preview::Preview>,
        workspace: WorkspaceConfig,
        tab: WorkspaceTabConfig,
        projects: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Self> {
        let mut pane =
            Self::resume_for_workspace(shutdown, preview, workspace, tab, None, None, window, cx)?;
        if let Some(projects) = projects {
            history_fixture::bind(&mut pane, projects, vec![], cx);
        }
        pane.load_saved_history(cx);
        Ok(pane)
    }
}

#[cfg(test)]
mod publication_tests;

#[cfg(test)]
mod anchor_tests {
    use super::*;
    use gitterm_core::chat::{history::HistoryEvent, state::AgentEvent};
    use gitterm_gpui_chat::model::ChatModel;

    #[gpui::test]
    fn live_history_decorates_anchors_when_cards_arrive_before_replay(
        cx: &mut gpui::TestAppContext,
    ) {
        let _cleanup = crate::test_app::Cleanup::new(cx);
        cx.update(gpui_component::init);
        let (dir, preview) = super::super::tests::fixture();
        let services = ServiceContext::production(&dir.path().join("live"), "placeholder").unwrap();
        cx.update(|cx| policy::install_live(services, cx).unwrap());
        let projects = dir.path().join("projects");
        std::fs::create_dir_all(projects.join("placeholder")).unwrap();
        std::fs::write(projects.join("placeholder/saved.jsonl"), concat!(
            "{\"type\":\"user\",\"timestamp\":\"2026-01-01T10:00:00Z\",\"message\":{\"content\":\"prompt\"}}\n",
            "{\"type\":\"assistant\",\"timestamp\":\"2026-01-01T10:00:02Z\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"reply\"}]}}\n"
        )).unwrap();
        let workspace = serde_json::from_value(serde_json::json!({
            "name":"Placeholder", "dir":dir.path(), "abbrev":"P", "color":"blue", "tabs":[]
        }))
        .unwrap();
        let tab = serde_json::from_value(serde_json::json!({
            "dir":dir.path(), "tab_kind":"agent", "session_uid":"placeholder-parent", "chat_session_id":"saved",
            "agent_config":{"backend":"claude", "model":"placeholder"}
        })).unwrap();
        let (pane, cx) = cx.add_window_view(|window, cx| {
            let mut pane = ChatPane::resume_for_workspace(RuntimeShutdown::new(), preview, workspace, tab, None, None, window, cx).unwrap();
            pane.cards = vec![serde_json::from_value(serde_json::json!({
                "delegation":{"delegation_id":"placeholder-worker", "kind":"implement", "parent":{"session_uid":"placeholder-parent", "workspace":"Placeholder", "cwd":dir.path()}, "child":{"runner":"task_session", "task_id":"placeholder-task", "preset_name":"Codex"}, "brief":"Placeholder", "status":{"state":"running"}, "created_at":"2026-01-01T10:00:01Z", "updated_at":"2026-01-01T10:00:01Z"}
            })).unwrap()];
            pane.cards_ready = true;
            pane.show_cards(cx);
            let delegations = pane.history_delegations(cx);
            history_fixture::bind(&mut pane, projects, delegations, cx);
            pane.load_saved_history(cx);
            pane
        });
        cx.run_until_parked();
        let card_id = pane.read_with(cx, |pane, _| {
            assert!(pane.resume_error.is_none(), "{:?}", pane.resume_error);
            let mut model = ChatModel::from_conversation(pane.conversation_events());
            model.upsert_delegations(pane.cards.clone());
            assert_eq!(model.rows[0].body, "prompt");
            assert_eq!(
                model.rows[1].roster_id.as_deref(),
                Some("dlg:placeholder-worker")
            );
            assert_eq!(model.rows[2].body, "reply");
            model.rows[1].id
        });
        crate::workspace_bar::tests::draw(cx);
        assert!(
            cx.debug_bounds(format!("delegation-fold-{card_id}").leak())
                .is_some(),
            "the early card must populate its restored anchor"
        );
    }

    #[test]
    fn live_saved_history_restores_worker_cards_at_each_request() {
        let dir = tempfile::tempdir().unwrap();
        let projects = dir.path().join("projects");
        std::fs::create_dir_all(projects.join("placeholder")).unwrap();
        let mut lines = Vec::new();
        for (n, id) in [(1, "worker-one"), (2, "worker-two")] {
            lines.push(
                serde_json::json!({"type":"user", "message":{"content":format!("prompt {n}")}}),
            );
            lines.push(serde_json::json!({"type":"assistant", "message":{"content":[{"type":"tool_use", "id":format!("call-{n}"), "name":"mcp__gitterm_tasks__delegate_task", "input":{}}]}}));
            lines.push(serde_json::json!({"type":"user", "message":{"content":[{"type":"tool_result", "tool_use_id":format!("call-{n}"), "content":format!("{{\"delegation_id\":\"{id}\"}}"), "is_error":false}]}}));
            lines.push(serde_json::json!({"type":"assistant", "message":{"content":[{"type":"text", "text":format!("reply {n}")}]}}));
        }
        lines.insert(4, serde_json::json!({"type":"assistant", "message":{"content":[{"type":"text", "text":"continued 1"}]}}));
        lines.push(serde_json::json!({"type":"user", "message":{"content":"last prompt"}}));
        for (index, line) in lines.iter_mut().enumerate() {
            line["timestamp"] = serde_json::json!(format!("2026-01-01T10:00:{:02}Z", index + 1));
        }
        std::fs::write(
            projects.join("placeholder/saved.jsonl"),
            lines
                .into_iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        let delegations = [
            ("worker-one".into(), "unknown".into()),
            ("worker-page".into(), "2026-01-01T10:00:04Z".into()),
            ("worker-two".into(), "unknown".into()),
            ("no-anchor".into(), "unknown".into()),
        ];
        let events =
            load_claude_session_with_delegations(&projects, "saved", dir.path(), &delegations)
                .unwrap();
        let events: Vec<_> = events
            .into_iter()
            .map(|event| match event {
                HistoryEvent::Harness(event) => AgentEvent::Harness(event),
                HistoryEvent::Other(value) => AgentEvent::Other(value),
            })
            .collect();
        let mut model = ChatModel::from_conversation(&events);
        // The registry sends cards after replay, newest first, as in Live.
        for id in ["no-anchor", "worker-two", "worker-page", "worker-one"] {
            let card = serde_json::from_value(serde_json::json!({
                "delegation":{"delegation_id":id, "kind":"implement", "parent":{"session_uid":"placeholder", "workspace":"Placeholder", "cwd":"/placeholder"}, "child":{"runner":"task_session", "task_id":id, "preset_name":"Codex", "model":"gpt-6.1-sol"}, "brief":"Placeholder", "status":{"state":"running"}, "created_at":"unknown", "updated_at":"unknown"}
            })).unwrap();
            model.upsert_delegation(card);
        }
        let order: Vec<_> = model
            .rows
            .iter()
            .filter_map(|row| {
                if row.tool.is_some() {
                    return None;
                }
                row.roster_id
                    .clone()
                    .or_else(|| (!row.body.is_empty()).then(|| row.body.clone()))
            })
            .collect();
        assert_eq!(
            order,
            [
                "prompt 1",
                "dlg:worker-one",
                "reply 1",
                "dlg:worker-page",
                "continued 1",
                "prompt 2",
                "dlg:worker-two",
                "reply 2",
                "last prompt",
                "dlg:no-anchor"
            ]
        );
        assert!(
            model
                .rows
                .iter()
                .filter(|row| row
                    .roster_id
                    .as_deref()
                    .is_some_and(|id| id.starts_with("dlg:")))
                .all(|row| row.delegation.is_some())
        );
    }
}
