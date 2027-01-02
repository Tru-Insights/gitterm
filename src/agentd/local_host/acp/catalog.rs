use super::*;
use crate::agentd::workspace_catalog::Snapshot;
use gitterm_core::remote::catalog::CATALOG_TAB_ID;
use serde_json::Value;

const CHAT_ID: &str = "agent_chat_session_id";
const ORIGIN: &str = "acp_owner_workspace_uid";

type Entry<'a> = (&'a Value, &'a Value);
type Index<'a, K> = HashMap<K, Option<Entry<'a>>>;

/// Request-local index. Session, handle, and tab conflicts in remote and hidden
/// rows count just as much as conflicts in the eventual local owner.
pub(in crate::agentd) struct Catalog<'a> {
    snapshot: &'a Snapshot,
    local: HashMap<&'a str, &'a WorkspaceConfig<String>>,
    sessions: Index<'a, &'a str>,
    handles: Index<'a, &'a str>,
    providers: Index<'a, (&'a str, AcpAgent)>,
    ids: Index<'a, &'a str>,
}

pub(in crate::agentd) struct Owner<'a> {
    pub workspace: &'a WorkspaceConfig<String>,
    tab: Option<&'a Value>,
}

#[derive(Debug, PartialEq, Eq)]
pub(in crate::agentd) struct HistoryClaim {
    pub workspace_uid: String,
    pub session_uid: Option<String>,
}

fn add<'a, K: std::hash::Hash + Eq>(index: &mut Index<'a, K>, key: Option<K>, entry: Entry<'a>) {
    if let Some(key) = key {
        index
            .entry(key)
            .and_modify(|slot| *slot = None)
            .or_insert(Some(entry));
    }
}

fn agent(tab: &Value) -> Option<AcpAgent> {
    let config = tab.get("agent_config")?;
    if config["backend"] != "acp" {
        return None;
    }
    match config["agent"].as_str()? {
        "antigravity" => Some(AcpAgent::Antigravity),
        "opencode" => Some(AcpAgent::OpenCode),
        "codex" => Some(AcpAgent::Codex),
        "gemini" => Some(AcpAgent::Gemini),
        _ => None,
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static CATALOG_PASSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl<'a> Catalog<'a> {
    pub(in crate::agentd) fn new(snapshot: &'a Snapshot) -> Result<Self, String> {
        #[cfg(test)]
        CATALOG_PASSES.with(|passes| passes.set(passes.get() + 1));
        let rows = snapshot
            .phone_rows
            .as_ref()
            .map_err(|error| format!("{error:?}"))?;
        let mut result = Self {
            snapshot,
            local: rows
                .iter()
                .filter_map(|row| Some((row.workspace_uid.as_deref()?, row)))
                .collect(),
            sessions: HashMap::new(),
            handles: HashMap::new(),
            providers: HashMap::new(),
            ids: HashMap::new(),
        };
        let rows = snapshot
            .document
            .get("workspaces")
            .and_then(Value::as_array)
            .ok_or("invalid workspace catalog")?;
        for row in rows {
            for tab in ["tabs", "bottom_terminals"]
                .into_iter()
                .filter_map(|key| row[key].as_array())
                .flatten()
            {
                let entry = (row, tab);
                add(&mut result.sessions, tab["session_uid"].as_str(), entry);
                add(&mut result.handles, tab[CHAT_ID].as_str(), entry);
                add(
                    &mut result.providers,
                    tab["chat_session_id"].as_str().zip(agent(tab)),
                    entry,
                );
                add(&mut result.ids, tab[CATALOG_TAB_ID].as_str(), entry);
            }
        }
        Ok(result)
    }

    pub(in crate::agentd) fn workspace(
        &self,
        uid: &str,
    ) -> Result<&'a WorkspaceConfig<String>, String> {
        self.snapshot
            .workspace_row(uid)
            .ok_or("unknown or ambiguous ACP workspace")?;
        self.local
            .get(uid)
            .copied()
            .ok_or_else(|| "ACP workspace is not local".into())
    }

    /// Unlike a launch, history also recognizes a saved provider tab or a
    /// closed registration. A conflicted claim must never become folder scope.
    pub(in crate::agentd) fn history_claim(
        &self,
        local: &LocalHost,
        agent: AcpAgent,
        id: &str,
    ) -> Result<Option<HistoryClaim>, &'static str> {
        let tab = match self.providers.get(&(id, agent)) {
            None => None,
            Some(Some((row, tab))) => Some(HistoryClaim {
                workspace_uid: row["workspace_uid"]
                    .as_str()
                    .ok_or("Missing ACP workspace identity")?
                    .to_owned(),
                session_uid: tab["session_uid"].as_str().map(str::to_owned),
            }),
            Some(None) => return Err("Conflicting saved ACP tabs"),
        };
        let records = local
            .records
            .try_lock()
            .map_err(|_| "ACP registrations are busy")?;
        let mut open = None;
        let mut closed = None;
        let mut closed_conflict = false;
        for (index, record) in records.provider(agent, id).enumerate() {
            if index == 16 {
                return Err("Too many ACP registrations for this history");
            }
            let acp = record.acp.as_ref().expect("indexed ACP registration");
            if acp.is_closed() {
                if closed.is_some_and(|uid| uid != acp.workspace_uid.as_str()) {
                    closed_conflict = true;
                }
                closed = Some(acp.workspace_uid.as_str());
            } else if open.replace(record).is_some() {
                return Err("Conflicting ACP registrations");
            }
        }
        let claim = if let Some(record) = open {
            let owner = self
                .owner(record)
                .map_err(|_| "Unresolved ACP registration")?;
            Some(HistoryClaim {
                workspace_uid: owner
                    .workspace
                    .workspace_uid
                    .clone()
                    .ok_or("Missing ACP owner")?,
                session_uid: Some(record.start.session_uid.clone()),
            })
        } else if let Some(workspace_uid) = closed {
            if closed_conflict {
                return Err("Conflicting closed ACP registrations");
            }
            Some(HistoryClaim {
                workspace_uid: workspace_uid.to_owned(),
                session_uid: None,
            })
        } else {
            None
        };
        drop(records);
        if let (Some(tab), Some(claim)) = (&tab, &claim) {
            if tab.workspace_uid != claim.workspace_uid {
                return Err("Saved ACP tab and registration disagree about the workspace");
            }
        }
        let claim = tab.or(claim);
        if let Some(claim) = &claim {
            self.workspace(&claim.workspace_uid)
                .map_err(|_| "ACP owner workspace is unavailable")?;
        }
        Ok(claim)
    }

    pub(in crate::agentd::local_host) fn owner(
        &self,
        record: &Record,
    ) -> Result<Owner<'a>, String> {
        let acp = record.acp.as_ref().ok_or("missing ACP registration")?;
        if acp.closed || acp.unresolved {
            return Err("ACP registration is closed or unresolved".into());
        }
        if self
            .snapshot
            .row_positions
            .get(&acp.workspace_uid)
            .is_some_and(Option::is_none)
        {
            return Err("ACP origin workspace identity is ambiguous".into());
        }
        let session = record.start.session_uid.as_str();
        let provider = record.start.resume.as_deref();
        let matched = self.sessions.get(session);
        let related = [
            self.handles.get(record.chat_id.as_str()),
            provider.and_then(|id| self.providers.get(&(id, acp.agent))),
            acp.catalog_tab_id
                .as_deref()
                .and_then(|id| self.ids.get(id)),
        ];
        let (row, tab) = match matched {
            None if acp.catalog_no_tab
                && acp.catalog_tab_id.is_none()
                && related.iter().all(Option::is_none) =>
            {
                return Ok(Owner {
                    workspace: self.workspace(&acp.workspace_uid)?,
                    tab: None,
                });
            }
            Some(Some(entry))
                if related
                    .iter()
                    .flatten()
                    .all(|other| other.is_some_and(|(_, tab)| std::ptr::eq(tab, entry.1))) =>
            {
                *entry
            }
            _ => return Err("saved ACP tab is missing or ambiguous".into()),
        };
        let uid = row["workspace_uid"]
            .as_str()
            .ok_or("missing ACP workspace UID")?;
        if uuid::Uuid::parse_str(uid).is_err() {
            return Err("invalid ACP workspace UID".into());
        }
        let workspace = self.workspace(uid)?;
        let tab_id = tab[CATALOG_TAB_ID]
            .as_str()
            .ok_or("missing ACP catalog tab ID")?;
        if uuid::Uuid::parse_str(tab_id).is_err()
            || !matches!(self.ids.get(tab_id), Some(Some(_)))
            || acp.catalog_tab_id.as_deref().is_some_and(|id| id != tab_id)
            || tab["tab_kind"] != "agent"
            || agent(tab) != Some(acp.agent)
            || record.chat_id.strip_prefix("acp-") != Some(session)
            || (!tab[ORIGIN].is_null() && tab[ORIGIN].as_str() != Some(acp.workspace_uid.as_str()))
            || (!tab[CHAT_ID].is_null() && tab[CHAT_ID].as_str() != Some(record.chat_id.as_str()))
            || (!tab["chat_session_id"].is_null() && tab["chat_session_id"].as_str() != provider)
        {
            return Err("saved ACP tab conflicts with its registration".into());
        }
        let complete = record.confirmed
            && provider.is_some()
            && tab["chat_session_id"].as_str() == provider
            && tab[CHAT_ID].as_str() == Some(record.chat_id.as_str());
        if uid != acp.workspace_uid && (!complete || acp.catalog_no_tab) {
            return Err("ACP workspace transfer requires a confirmed saved tab".into());
        }
        Ok(Owner {
            workspace,
            tab: Some(tab),
        })
    }
}

impl Owner<'_> {
    pub(super) fn binding(&self) -> Option<&str> {
        self.tab?[CATALOG_TAB_ID].as_str()
    }

    #[allow(clippy::result_large_err)]
    pub(in crate::agentd) fn validate_cwd(&self, registered: &str) -> Result<(), Status> {
        let resolve = |cwd| workspace_cwd(cwd, &self.workspace.dir, &self.workspace.repos);
        if resolve(registered)? != registered {
            return Err(Status::permission_denied("registered ACP checkout changed"));
        }
        if let Some(tab) = self.tab {
            let cwd = tab["dir"]
                .as_str()
                .ok_or_else(|| Status::permission_denied("missing ACP tab directory"))?;
            let repo = match tab.get("repo_dir") {
                None | Some(Value::Null) => cwd,
                Some(Value::String(repo)) if repo.is_empty() => cwd,
                Some(Value::String(repo)) => repo,
                _ => return Err(Status::permission_denied("invalid ACP tab repository")),
            };
            if resolve(cwd)? != registered || resolve(repo)? != registered {
                return Err(Status::permission_denied(
                    "saved ACP checkout does not match the registration",
                ));
            }
        }
        Ok(())
    }
}

pub(super) fn same_registration(before: &Record, current: &Record) -> bool {
    before.start.session_uid == current.start.session_uid
        && before.start.cwd == current.start.cwd
        && before.start.resume == current.start.resume
        && before.confirmed == current.confirmed
        && before
            .acp
            .as_ref()
            .zip(current.acp.as_ref())
            .is_some_and(|(before, current)| {
                before.workspace_uid == current.workspace_uid
                    && before.catalog_tab_id == current.catalog_tab_id
                    && before.catalog_no_tab == current.catalog_no_tab
                    && before.agent == current.agent
                    && before.closed == current.closed
            })
}

impl LocalHost {
    #[allow(clippy::result_large_err)]
    pub(in crate::agentd) fn acp_catalog_snapshot(&self) -> Result<Arc<Snapshot>, Status> {
        use crate::agentd::workspace_catalog::CatalogError;

        self.workspace_catalog()
            .ok_or(CatalogError::Inactive)
            .and_then(|writer| writer.snapshot())
            .map_err(|error| match error {
                CatalogError::Inactive => Status::unavailable("workspace catalog unavailable"),
                error => Status::unavailable(format!("workspace catalog unavailable: {error:?}")),
            })
    }

    pub(in crate::agentd) fn acp_catalog_current(&self, snapshot: &Arc<Snapshot>) -> bool {
        self.workspace_catalog()
            .and_then(|writer| writer.snapshot().ok())
            .is_some_and(|current| Arc::ptr_eq(&current, snapshot))
    }
}

impl LocalHost {
    pub(super) fn check_acp_spawn(&self, snapshot: &Arc<Snapshot>, id: &str) -> Result<(), String> {
        let records = self.records.lock().expect("registry poisoned");
        if !self.acp_catalog_current(snapshot)
            || records
                .get(id)
                .and_then(|record| record.acp.as_ref())
                .is_none_or(|registration| {
                    registration.closed || registration.unresolved || registration.unreaped
                })
        {
            return Err("ACP registration or workspace publication changed before launch".into());
        }
        Ok(())
    }

    pub(super) fn validate_acp_launch(
        &self,
        id: &str,
        expected: &WorkspaceConfig<String>,
    ) -> Result<(Arc<Snapshot>, Option<String>), String> {
        let snapshot = self
            .acp_catalog_snapshot()
            .map_err(|error| error.message().to_owned())?;
        let catalog = Catalog::new(&snapshot)?;
        let record = self
            .records
            .lock()
            .expect("registry poisoned")
            .get(id)
            .cloned()
            .ok_or("ACP registration disappeared")?;
        let owner = catalog.owner(&record)?;
        if owner.workspace.workspace_uid != expected.workspace_uid
            || owner.workspace.dir != expected.dir
            || owner.workspace.repos != expected.repos
            || owner.workspace.guidelines_off != expected.guidelines_off
            || gitterm_core::guidelines::config_document_places(owner.workspace)
                != gitterm_core::guidelines::config_document_places(expected)
        {
            return Err("ACP workspace launch settings changed; retry open".into());
        }
        owner
            .validate_cwd(&record.start.cwd)
            .map_err(|error| error.message().to_owned())?;
        if !self.acp_catalog_current(&snapshot) {
            return Err("ACP workspace publication changed; retry open".into());
        }
        let documents = super::acp_chat_documents(owner.workspace, &record.start.session_uid);
        Ok((snapshot, documents))
    }
}

impl LocalHost {
    pub(in crate::agentd) fn authorize_acp_caller(
        &self,
        uid: &str,
        repo: Option<&Path>,
    ) -> Result<
        Option<(
            crate::agentd::claude_chats::ChatInfo,
            String,
            WorkspaceConfig<String>,
        )>,
        String,
    > {
        self.validate_acp_caller(uid, repo, false)
    }

    pub(in crate::agentd) fn authorize_acp_transport(&self, uid: &str) -> Result<(), String> {
        self.validate_acp_caller(uid, None, true)?
            .map(drop)
            .ok_or_else(|| "unknown ACP transport caller".into())
    }

    fn validate_acp_caller(
        &self,
        uid: &str,
        repo: Option<&Path>,
        bootstrap: bool,
    ) -> Result<
        Option<(
            crate::agentd::claude_chats::ChatInfo,
            String,
            WorkspaceConfig<String>,
        )>,
        String,
    > {
        let Some((chat, generation)) = self.live_acp_caller_with(uid, bootstrap)? else {
            return Ok(None);
        };
        let snapshot = self
            .acp_catalog_snapshot()
            .map_err(|error| error.message().to_owned())?;
        let catalog = Catalog::new(&snapshot)?;
        let record = self
            .records
            .lock()
            .expect("registry poisoned")
            .get(&chat.chat_id)
            .cloned()
            .ok_or("ACP registration disappeared")?;
        let owner = catalog.owner(&record)?;
        if !owner.workspace.active {
            return Err("calling workspace is closed or unknown".into());
        }
        owner
            .validate_cwd(&record.start.cwd)
            .map_err(|error| error.message().to_owned())?;
        if repo.is_some_and(|repo| {
            !crate::agentd::server::GitTermAgentService::checkout_grants(owner.workspace)
                .contains(repo)
        }) {
            return Err("task repository is outside the ACP workspace checkout grants".into());
        }
        if !self.acp_catalog_current(&snapshot)
            || self
                .live_acp_caller_with(uid, bootstrap)?
                .as_ref()
                .map(|(_, current)| current)
                != Some(&generation)
        {
            return Err("ACP caller or workspace publication changed during authorization".into());
        }
        if bootstrap {
            // Transport discovery can precede Ready on session/load. Its
            // exact reservation has no authority to dispatch a tool call.
            return Ok(Some((chat, generation, owner.workspace.clone())));
        }
        if let Some(binding) = owner.binding() {
            let mut records = self.records.lock().expect("registry poisoned");
            let current = records
                .get(&chat.chat_id)
                .ok_or("ACP registration disappeared")?;
            let acp = current.acp.as_ref().ok_or("ACP registration disappeared")?;
            let live = self
                .chats
                .upgrade()
                .and_then(|chats| chats.get(&chat.chat_id));
            if !self.acp_catalog_current(&snapshot)
                || live.as_ref().and_then(|chat| chat.runtime_generation()) != Some(&generation)
                || !current.matches_live_acp(&chat)
                || !current.start.gitterm_tools
                || acp.closed
                || acp.unresolved
            {
                return Err(
                    "ACP caller or workspace publication changed during authorization".into(),
                );
            }
            match acp.catalog_tab_id.as_deref() {
                Some(id) if id != binding => return Err("ACP catalog binding changed".into()),
                None => {
                    let mut next = current.clone();
                    let acp = next.acp.as_mut().expect("ACP registration");
                    acp.catalog_tab_id = Some(binding.into());
                    acp.catalog_no_tab = false;
                    self.commit_acp(&mut records, next)?;
                    drop(records);
                    self.registered(&chat.chat_id);
                }
                Some(_) => {}
            }
        }
        Ok(Some((chat, generation, owner.workspace.clone())))
    }
}
