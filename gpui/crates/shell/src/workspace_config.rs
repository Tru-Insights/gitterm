//! Iced workspace reads and isolated preview metadata persistence.
use crate::data::{SessionId, WorkspaceId, WorkspaceIds};
use anyhow::{Context, Result, ensure};
use gitterm_core::workspace_config::{WorkspaceConfig, WorkspaceTabConfig};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
#[cfg(test)]
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Folders {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    preview_chats: Vec<crate::chat::SavedChat>,
    version: u32,
    folders: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    parked_workspaces: Vec<crate::park::SavedPark>,
}

#[cfg(test)]
pub fn local_folder(path: &Path) -> Result<PathBuf> {
    let path = path
        .canonicalize()
        .with_context(|| format!("resolve folder {}", path.display()))?;
    ensure!(
        path.is_dir(),
        "workspace is not a folder: {}",
        path.display()
    );
    Ok(path)
}

pub(crate) type IdentityAliases = std::collections::BTreeMap<String, String>;

/// Stage 4 Live: the rename aliases in the device's `global` shard (review
/// fix 3), in the shape of `workspace-identities.json`.
const IDENTITIES_FIELD: &str = "workspace_identities";

fn valid_aliases(aliases: &IdentityAliases) -> bool {
    aliases.iter().all(|(key, original)| {
        [key, original].iter().all(|value| {
            value.strip_prefix("workspace-").is_some_and(|suffix| {
                suffix.len() == 16 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        })
    })
}

pub struct WorkspaceStore {
    pub(crate) identity_aliases: IdentityAliases,
    /// Stage 4 Live: rename aliases are kept in this device's `global`
    /// shard, since the GPUI root writer keeps nothing past a restart.
    pub(crate) presentation: Option<crate::stage4_live::Stage4Live>,
    pub(crate) iced: Option<IcedCatalog>,
    pub(crate) chats: Vec<crate::chat::SavedChat>,
    pub(crate) parked: Vec<crate::park::SavedPark>,
    path: PathBuf,
    refused: bool,
    pub(crate) guard: Option<std::sync::Arc<crate::preview::Writer>>,
}
impl WorkspaceStore {
    #[cfg(test)]
    pub fn new(config: &Path) -> Self {
        Self {
            identity_aliases: Default::default(),
            presentation: None,
            iced: None,
            chats: vec![],
            parked: vec![],
            path: config.join("local-workspaces.json"),
            refused: false,
            guard: None,
        }
    }
    pub(crate) fn guarded(guard: std::sync::Arc<crate::preview::Writer>) -> Self {
        Self {
            identity_aliases: Default::default(),
            presentation: None,
            iced: None,
            chats: vec![],
            parked: vec![],
            path: guard.preview().layout().join("local-workspaces.json"),
            refused: false,
            guard: Some(guard),
        }
    }
    pub fn load(&mut self) -> Result<Vec<PathBuf>> {
        let result = (|| {
            if let Some(guard) = &self.guard {
                guard.preview().scoped(&self.path)?;
            }
            let alias_path = self.path.with_file_name("workspace-identities.json");
            if let Some(guard) = &self.guard {
                guard.preview().scoped(&alias_path)?;
            }
            // Stage 4: a guarded store reads this session's saves from memory.
            let read = |path: &Path| match &self.guard {
                Some(guard) => guard.read(path),
                None => std::fs::read(path),
            };
            self.identity_aliases = match read(&alias_path) {
                Ok(bytes) => {
                    let aliases: IdentityAliases =
                        serde_json::from_slice(&bytes).with_context(|| {
                            format!("read workspace identities {}", alias_path.display())
                        })?;
                    ensure!(valid_aliases(&aliases), "invalid workspace identity alias");
                    aliases
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Default::default(),
                Err(error) => return Err(error.into()),
            };
            // Live: renames since the cutover, over the historical file's.
            if let Some(saved) = self.presentation.as_ref().and_then(|live| {
                live.shard(gitterm_core::stage4_settings::GLOBAL_SHARD)?
                    .remove(IDENTITIES_FIELD)
            }) {
                let aliases: IdentityAliases = serde_json::from_value(saved)
                    .context("read the presentation's workspace identities")?;
                ensure!(valid_aliases(&aliases), "invalid workspace identity alias");
                self.identity_aliases.extend(aliases);
            }
            let bytes = match read(&self.path) {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
                Err(e) => return Err(e.into()),
            };
            let stored: Folders = serde_json::from_slice(&bytes)?;
            ensure!(
                stored.version == 1,
                "unsupported folders version {}",
                stored.version
            );
            let mut seen = std::collections::HashSet::new();
            for path in &stored.folders {
                ensure!(
                    path.is_absolute(),
                    "workspace path must be absolute: {}",
                    path.display()
                );
                ensure!(
                    seen.insert(path),
                    "duplicate workspace path: {}",
                    path.display()
                );
            }
            crate::park::validate_saved(&stored.parked_workspaces)?;
            for chat in &stored.preview_chats {
                chat.validate()?;
            }
            self.chats = stored.preview_chats;
            self.parked = stored.parked_workspaces;
            Ok(stored.folders)
        })()
        .with_context(|| format!("load local folders {}", self.path.display()));
        self.refused = result.is_err();
        result
    }
    fn bytes(&self, folders: &[PathBuf]) -> Result<Vec<u8>> {
        ensure!(
            !self.refused,
            "refusing to overwrite invalid local folders file"
        );
        Ok(serde_json::to_vec_pretty(&Folders {
            preview_chats: self.chats.clone(),
            version: 1,
            folders: if self.iced.is_some() {
                vec![]
            } else {
                folders.to_vec()
            },
            parked_workspaces: self.parked.clone(),
        })?)
    }
    pub(crate) fn layout_key(
        &self,
        workspace: &gitterm_core::workspace_config::WorkspaceConfig,
    ) -> String {
        let key = iced_layout_key(workspace);
        self.identity_aliases.get(&key).cloned().unwrap_or(key)
    }

    /// This GPUI-only record must reach disk before the V6 name changes.
    pub(crate) fn prepare_rename_alias(
        &self,
        workspace: &gitterm_core::workspace_config::WorkspaceConfig,
        draft: &str,
    ) -> Result<Option<(IdentityAliases, crate::preview::SaveResult)>> {
        let mut renamed = workspace.clone();
        if !gitterm_core::workspace_config::rename_workspace(&mut renamed.name, draft) {
            return Ok(None);
        }
        let destination = iced_layout_key(&renamed);
        ensure!(
            !self.iced.as_ref().is_some_and(|catalog| catalog
                .workspaces()
                .iter()
                .chain(catalog.closed())
                .any(|other| iced_layout_key(other) == destination)),
            "Another workspace already uses this name and folder"
        );
        let mut aliases = self.identity_aliases.clone();
        aliases.insert(destination, self.layout_key(workspace));
        ensure!(
            !self.refused,
            "refusing to overwrite invalid workspace identities"
        );
        if let Some(live) = &self.presentation {
            // Queued like every presentation change: sent once settled, kept
            // in the outbox across a quit while the agent is down.
            let mut fields = serde_json::Map::new();
            fields.insert(IDENTITIES_FIELD.into(), serde_json::to_value(&aliases)?);
            live.stage_presentation(gitterm_core::stage4_settings::GLOBAL_SHARD, fields);
            let (send, receive) = tokio::sync::oneshot::channel();
            let _ = send.send(Ok(()));
            return Ok(Some((aliases, receive)));
        }
        let bytes = serde_json::to_vec_pretty(&aliases)?;
        let path = self.path.with_file_name("workspace-identities.json");
        let save = if let Some(guard) = &self.guard {
            guard.submit(path, bytes)?
        } else {
            #[cfg(not(test))]
            anyhow::bail!("workspace writer has no preview guard");
            #[cfg(test)]
            {
                gitterm_core::atomic_file::write_atomically(&path, &bytes)
                    .map_err(anyhow::Error::msg)?;
                let (send, receive) = tokio::sync::oneshot::channel();
                let _ = send.send(Ok(()));
                receive
            }
        };
        Ok(Some((aliases, save)))
    }

    pub(crate) fn save_async(&self, folders: &[PathBuf]) -> Result<crate::preview::SaveResult> {
        let bytes = self.bytes(folders)?;
        if let Some(guard) = &self.guard {
            return guard.submit(self.path.clone(), bytes);
        }
        #[cfg(test)]
        {
            self.save(folders)?;
            let (reply, receipt) = tokio::sync::oneshot::channel();
            let _ = reply.send(Ok(()));
            Ok(receipt)
        }
        #[cfg(not(test))]
        anyhow::bail!("workspace writer has no preview guard")
    }
    #[cfg(test)]
    pub fn save(&self, folders: &[PathBuf]) -> Result<()> {
        (|| -> Result<()> {
            ensure!(
                !self.refused,
                "refusing to overwrite invalid local folders file"
            );
            let bytes = self.bytes(folders)?;
            if let Some(guard) = &self.guard {
                guard.replace_layout(&self.path, &bytes)?;
            } else {
                #[cfg(not(test))]
                anyhow::bail!("workspace writer has no preview guard");
                #[cfg(test)]
                {
                    let dir = self.path.parent().context("folders file has no parent")?;
                    std::fs::create_dir_all(dir)?;
                    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
                    temp.write_all(&bytes)?;
                    temp.as_file().sync_all()?;
                    temp.persist(&self.path)?;
                }
            }
            Ok(())
        })()
        .with_context(|| format!("save local folders {}", self.path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn folders_roundtrip_and_invalid_files_are_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = WorkspaceStore::new(dir.path());
        assert!(store.load().unwrap().is_empty());
        let folder = local_folder(dir.path()).unwrap();
        store.save(std::slice::from_ref(&folder)).unwrap();
        assert_eq!(store.load().unwrap(), [folder]);
        for invalid in [
            "{",
            r#"{"version":2,"folders":[]}"#,
            r#"{"version":1,"folders":["relative"]}"#,
            r#"{"version":1,"folders":["/fixture","/fixture"]}"#,
        ] {
            std::fs::write(&store.path, invalid).unwrap();
            assert!(store.load().is_err());
            assert!(store.save(&[]).is_err());
            assert_eq!(std::fs::read_to_string(&store.path).unwrap(), invalid);
        }
        assert!(local_folder(&store.path).is_err());
    }
}

/// Explicit read authority only. This reader never enters the preview writer or
/// claims an Iced lease, including when the source is absent or half-written.
#[derive(Clone, Default)]
pub(crate) struct IcedCatalog {
    pub source: PathBuf,
    pub repos: std::sync::Arc<[gitterm_core::workspace_config::RepoConfig]>,
    pub remote_agents: std::sync::Arc<[gitterm_core::remote::config::RemoteAgentConfig]>,
    pub remote_sessions: std::sync::Arc<[gitterm_core::workspace_config::RemoteSessionConfig]>,
    workspaces: std::sync::Arc<[WorkspaceConfig]>,
    closed: std::sync::Arc<[WorkspaceConfig]>,
    open_ids: std::sync::Arc<[WorkspaceId]>,
    remote_open: HashMap<String, OpenMirrors>,
    closed_ids: std::sync::Arc<[WorkspaceId]>,
    rows: HashMap<WorkspaceId, CatalogRow>,
    unresolved: HashSet<WorkspaceId>,
    ids: WorkspaceIds,
    pub claims: HashSet<WorkspaceId>,
    order: Vec<WorkspaceId>,
    pub active: Option<WorkspaceId>,
    pub repos_on_bar: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SavedCatalogKey {
    pub(super) source: PathBuf,
    pub(super) repos: std::sync::Arc<[gitterm_core::workspace_config::RepoConfig]>,
    pub(super) workspaces: std::sync::Arc<[WorkspaceConfig]>,
    pub(super) open_ids: std::sync::Arc<[WorkspaceId]>,
    closed: std::sync::Arc<[WorkspaceConfig]>,
    closed_ids: std::sync::Arc<[WorkspaceId]>,
}

#[derive(Clone, Default)]
pub(crate) struct OpenMirrors {
    pub(crate) workspaces: Vec<WorkspaceId>,
    pub(crate) by_uid: HashMap<String, Option<WorkspaceId>>,
    pub(crate) tabs: HashMap<String, Vec<WorkspaceId>>,
}

#[derive(Clone)]
struct CatalogRow {
    index: usize,
    open: bool,
    tabs: Vec<SessionId>,
    tab_indices: HashMap<SessionId, usize>,
    ambiguous: bool,
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
enum LocationKey<'a> {
    Local(&'a str),
    Remote(&'a str, &'a str, &'a str),
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
enum RowKey<'a> {
    WorkspaceUid {
        uid: &'a str,
        host: Option<&'a str>,
    },
    Legacy {
        name: &'a str,
        dir: &'a str,
        location: Option<LocationKey<'a>>,
        legacy: Option<&'a str>,
    },
}
impl<'a> From<&'a WorkspaceConfig> for RowKey<'a> {
    fn from(w: &'a WorkspaceConfig) -> Self {
        use gitterm_core::remote::config::WorkspaceLocationConfig::*;
        if let Some(uid) = w.workspace_uid.as_deref().filter(|uid| !uid.is_empty()) {
            let host = match &w.location {
                Some(RemoteAgent { remote_id, .. }) => Some(remote_id.as_str()),
                _ => None,
            };
            return Self::WorkspaceUid { uid, host };
        }
        Self::legacy(w)
    }
}

impl<'a> RowKey<'a> {
    fn legacy(w: &'a WorkspaceConfig) -> Self {
        use gitterm_core::remote::config::WorkspaceLocationConfig::*;
        Self::Legacy {
            name: &w.name,
            dir: &w.dir,
            location: w.location.as_ref().map(|location| match location {
                Local { root } => LocationKey::Local(root),
                RemoteAgent {
                    remote_id,
                    workspace_id,
                    root,
                } => LocationKey::Remote(remote_id, workspace_id, root),
            }),
            legacy: w.remote_session.as_ref().map(|s| s.session_name.as_str()),
        }
    }
}

// None marks a repeated witness, including one used by several tabs in one row.
fn insert_unique<K: std::hash::Hash + Eq, V>(map: &mut HashMap<K, Option<V>>, key: K, value: V) {
    map.entry(key)
        .and_modify(|found| *found = None)
        .or_insert(Some(value));
}

#[derive(Default)]
struct RowGroup<'a, T> {
    rows: Vec<T>,
    witnesses: HashMap<&'a str, Option<T>>,
}
impl<'a, T: Copy> RowGroup<'a, T> {
    fn add(&mut self, row: T, saved: &'a WorkspaceConfig) {
        self.rows.push(row);
        for uid in saved
            .tabs
            .iter()
            .filter_map(|tab| tab.session_uid.as_deref())
        {
            insert_unique(&mut self.witnesses, uid, row);
        }
    }
}

fn reconcile_rows<'a>(
    previous: Option<&IcedCatalog>,
    incoming: impl Iterator<Item = (usize, &'a WorkspaceConfig)>,
    receipt: Option<(Option<WorkspaceId>, usize)>,
) -> (
    HashMap<usize, WorkspaceId>,
    HashSet<usize>,
    HashSet<WorkspaceId>,
) {
    let mut before = HashMap::<_, RowGroup<'_, WorkspaceId>>::new();
    if let Some(previous) = previous {
        for (id, saved) in previous.all() {
            if receipt.is_none_or(|(target, _)| Some(id) != target) {
                before
                    .entry(RowKey::from(saved))
                    .or_insert_with(|| RowGroup {
                        rows: Vec::new(),
                        witnesses: HashMap::new(),
                    })
                    .add(id, saved);
            }
        }
    }
    let incoming: Vec<_> = incoming.collect();
    let mut stable_counts = HashMap::<_, usize>::new();
    for (_, saved) in &incoming {
        if let key @ RowKey::WorkspaceUid { .. } = RowKey::from(*saved) {
            *stable_counts.entry(key).or_default() += 1;
        }
    }
    let mut after = HashMap::<_, RowGroup<'_, usize>>::new();
    for (index, saved) in incoming {
        let mut key = RowKey::from(saved);
        if stable_counts.get(&key) == Some(&1) && !before.contains_key(&key) {
            let legacy = RowKey::legacy(saved);
            if before.contains_key(&legacy) {
                key = legacy;
            }
        }
        after.entry(key).or_default().add(index, saved);
    }
    let mut matches = HashMap::new();
    let mut ambiguous = HashSet::new();
    let mut unresolved = HashSet::new();
    for (key, next) in after {
        let old = before.get(&key);
        if matches!(key, RowKey::WorkspaceUid { .. })
            && (next.rows.len() > 1 || old.is_some_and(|group| group.rows.len() > 1))
        {
            ambiguous.extend(next.rows);
            if let Some(old) = old {
                unresolved.extend(
                    old.rows
                        .iter()
                        .copied()
                        .filter(|id| previous.is_some_and(|catalog| !catalog.is_ambiguous(*id))),
                );
            }
            continue;
        }
        if next.rows.len() == 1 && old.is_some_and(|group| group.rows.len() == 1) {
            let index = next.rows[0];
            if receipt.is_none_or(|(_, target)| target != index) {
                matches.insert(index, old.unwrap().rows[0]);
            }
            continue;
        }
        if next.rows.len() == 1 && old.is_none() {
            continue;
        }
        let witnessed: HashSet<_> = next.witnesses.values().filter_map(|owner| *owner).collect();
        let mut forward = HashMap::new();
        let mut reverse = HashMap::new();
        if let Some(old) = old {
            // Ambiguous placeholder rows were never mounted. Repeated reads
            // of the same duplicates must not keep accumulating their IDs.
            unresolved.extend(
                old.rows
                    .iter()
                    .copied()
                    .filter(|id| previous.is_some_and(|catalog| !catalog.is_ambiguous(*id))),
            );
            for (uid, next_index) in &next.witnesses {
                if let (Some(index), Some(Some(id))) = (next_index, old.witnesses.get(uid))
                    && receipt.is_none_or(|(_, target)| target != *index)
                {
                    forward
                        .entry(*index)
                        .and_modify(|prior| {
                            if *prior != Some(*id) {
                                *prior = None;
                            }
                        })
                        .or_insert(Some(*id));
                    reverse
                        .entry(*id)
                        .and_modify(|prior| {
                            if *prior != Some(*index) {
                                *prior = None;
                            }
                        })
                        .or_insert(Some(*index));
                }
            }
        }
        let mut unmatched = Vec::new();
        let next_count = next.rows.len();
        for index in next.rows {
            if receipt.is_some_and(|(_, target)| target == index) {
                if !witnessed.contains(&index) && next_count > 1 {
                    ambiguous.insert(index);
                }
                continue;
            }
            if let Some(Some(id)) = forward.get(&index)
                && reverse.get(id) == Some(&Some(index))
            {
                matches.insert(index, *id);
            } else {
                unmatched.push(index);
                if old.is_some() || !witnessed.contains(&index) {
                    ambiguous.insert(index);
                }
            }
        }
        if let ([index], Some(old)) = (unmatched.as_slice(), old) {
            let mut remaining = old.rows.iter().copied().filter(|id| {
                !matches!(reverse.get(id), Some(Some(index)) if matches.get(index) == Some(id))
            });
            if let (Some(id), None) = (remaining.next(), remaining.next()) {
                // Elimination preserves the pane even when the duplicate
                // still has no caller witness for a transaction.
                matches.insert(*index, id);
                if witnessed.contains(index) {
                    ambiguous.remove(index);
                }
            }
        }
    }
    if let Some((Some(id), index)) = receipt {
        matches.insert(index, id);
    }
    (matches, ambiguous, unresolved)
}

#[derive(Hash, PartialEq, Eq)]
enum TabKey<'a> {
    Caller(&'a str),
    Catalog(&'a str),
    Conversation(&'static str, &'a str),
    Legacy(String),
}
impl<'a> TabKey<'a> {
    fn of(tab: &'a WorkspaceTabConfig) -> Option<Self> {
        use gitterm_core::chat::types::AgentBackend;
        if let Some(uid) = &tab.session_uid {
            return Some(Self::Caller(uid));
        }
        if let Some(id) = tab
            .extra
            .get("catalog_tab_id")
            .and_then(serde_json::Value::as_str)
        {
            return Some(Self::Catalog(id));
        }
        if let (Some(agent), Some(conversation)) = (&tab.agent_config, &tab.chat_session_id)
            && !conversation.is_empty()
        {
            let provider = match agent.backend() {
                AgentBackend::Pi => "pi",
                AgentBackend::Claude => "claude",
                AgentBackend::Acp(agent) => agent.program(),
            };
            return Some(Self::Conversation(provider, conversation));
        }
        serde_json::to_string(tab).ok().map(Self::Legacy)
    }
}

fn reconcile_tabs(
    old: Option<(&WorkspaceConfig, &CatalogRow)>,
    saved: &WorkspaceConfig,
) -> Vec<SessionId> {
    if saved.tabs.is_empty() {
        return if !saved.is_legacy_remote() && workspace_remote_id(saved).is_none() {
            vec![
                old.filter(|(w, _)| w.tabs.is_empty())
                    .and_then(|(_, row)| row.tabs.first().copied())
                    .unwrap_or_else(SessionId::allocate),
            ]
        } else {
            vec![]
        };
    }
    let mut previous = HashMap::new();
    if let Some((workspace, row)) = old {
        for (tab, id) in workspace.tabs.iter().zip(&row.tabs) {
            if let Some(key) = TabKey::of(tab) {
                insert_unique(&mut previous, key, *id);
            }
        }
    }
    let keys: Vec<_> = saved.tabs.iter().map(TabKey::of).collect();
    let mut incoming = HashMap::new();
    for (index, key) in keys.iter().enumerate() {
        if let Some(key) = key {
            insert_unique(&mut incoming, key, index);
        }
    }
    keys.iter()
        .enumerate()
        .map(|(index, key)| {
            if let Some(key) = key
                && incoming.get(key) == Some(&Some(index))
                && let Some(Some(id)) = previous.get(key)
            {
                *id
            } else {
                SessionId::allocate()
            }
        })
        .collect()
}

pub(crate) use crate::legacy_workspace_import::read_iced_document;

pub(crate) fn catalog_repo_key(
    dir: &str,
    location: Option<&gitterm_core::remote::config::WorkspaceLocationConfig>,
    keys: Option<&gitterm_core::desktop_store::RepoKeys>,
) -> Option<gitterm_core::workspace_config::RepoKey> {
    use gitterm_core::workspace_config::RepoKey;
    #[cfg(test)]
    if keys.is_none() {
        return Some(RepoKey::of_config(dir, location));
    }
    RepoKey::from_catalog(dir, location, |dir| keys?.canonical_path(dir))
}

pub(crate) fn live_read_document(
    desktop: Option<&gitterm_core::desktop_store::DesktopStore>,
    source: &Path,
) -> Result<std::sync::Arc<gitterm_core::workspace_config::WorkspacesFile>, String> {
    if let Some(desktop) = desktop.filter(|store| store.uses_agent_catalog()) {
        return desktop.latest_catalog();
    }
    #[cfg(test)]
    {
        let mut file = read_iced_document(source).map_err(|error| error.to_string())?;
        file.normalize_repos();
        Ok(std::sync::Arc::new(file))
    }
    #[cfg(not(test))]
    {
        Err(format!(
            "The owning agent's workspace catalog is unavailable for {}",
            source.display()
        ))
    }
}

pub(crate) fn preview_document_from_projection(
    catalog: &IcedCatalog,
) -> gitterm_core::workspace_config::WorkspacesFile {
    gitterm_core::workspace_config::WorkspacesFile {
        workspaces: catalog
            .open()
            .map(|(_, row)| row.clone())
            .chain(catalog.closed().iter().cloned())
            .collect(),
        repos: catalog.repos.to_vec(),
        ..Default::default()
    }
}

pub(crate) fn read_bound_row_from(
    config: &Path,
    desktop: Option<&gitterm_core::desktop_store::DesktopStore>,
    preview: Option<&IcedCatalog>,
) -> Result<std::sync::Arc<gitterm_core::workspace_config::WorkspacesFile>, String> {
    if let Some(catalog) = preview {
        return Ok(std::sync::Arc::new(preview_document_from_projection(
            catalog,
        )));
    }
    live_read_document(desktop, config)
}

impl IcedCatalog {
    pub fn read(config: &Path) -> Result<Self> {
        Ok(Self::from_document(config, read_iced_document(config)?))
    }
    pub(crate) fn from_document(
        config: &Path,
        file: gitterm_core::workspace_config::WorkspacesFile,
    ) -> Self {
        Self::from_document_after(config, file, None, None, None)
    }

    pub(crate) fn from_document_after(
        config: &Path,
        mut file: gitterm_core::workspace_config::WorkspacesFile,
        previous: Option<&Self>,
        transition: Option<(WorkspaceId, &WorkspaceConfig)>,
        keys: Option<&gitterm_core::desktop_store::RepoKeys>,
    ) -> Self {
        file.normalize_repos_with(|dir, location| catalog_repo_key(dir, location, keys));
        let mut ranks = HashMap::new();
        for (rank, agent) in file.remote_agents.iter().enumerate() {
            ranks.entry(agent.id.as_str()).or_insert(rank + 1);
        }
        let mut open = Vec::new();
        let mut closed = Vec::new();
        for row in file.workspaces {
            if row.active {
                open.push(row);
            } else {
                closed.push(row);
            }
        }
        let selected = file.active_workspace.min(open.len().saturating_sub(1));
        let mut open: Vec<_> = open.into_iter().enumerate().collect();
        open.sort_by_key(|(_, w)| match &w.location {
            Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent {
                remote_id,
                ..
            }) => ranks
                .get(remote_id.as_str())
                .copied()
                .unwrap_or(usize::MAX / 2),
            None if w.remote_session.is_some() => usize::MAX / 2 + 1,
            _ => 0,
        });
        let active = open.iter().position(|(i, _)| *i == selected);
        let open: Vec<_> = open.into_iter().map(|(_, row)| row).collect();
        let receipt = transition.and_then(|(id, target)| {
            let mut candidates = open
                .iter()
                .chain(&closed)
                .enumerate()
                .filter(|(_, row)| same_saved_workspace(row, target));
            let (index, _) = candidates.next()?;
            (previous.is_some_and(|previous| {
                previous.get(id).is_some() || previous.unresolved.contains(&id)
            }) && candidates.next().is_none())
            .then_some((Some(id), index))
        });
        let mut catalog = Self::bind(
            config.to_owned(),
            file.repos,
            open,
            closed,
            active,
            !file.collapsed_repo_groups.iter().any(|g| g == "local"),
            previous,
            receipt,
        );
        catalog.remote_agents = file.remote_agents.into();
        catalog.remote_sessions = file.remote_sessions.into();
        catalog
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "binds one complete catalog snapshot"
    )]
    fn bind(
        source: PathBuf,
        repos: Vec<gitterm_core::workspace_config::RepoConfig>,
        workspaces: Vec<WorkspaceConfig>,
        closed: Vec<WorkspaceConfig>,
        active: Option<usize>,
        repos_on_bar: bool,
        previous: Option<&Self>,
        receipt: Option<(Option<WorkspaceId>, usize)>,
    ) -> Self {
        let open_count = workspaces.len();
        let incoming = workspaces.iter().chain(&closed).enumerate();
        let (mut matches, ambiguous, mut unresolved) = reconcile_rows(previous, incoming, receipt);
        if let Some(previous) = previous {
            unresolved.extend(previous.unresolved.iter().copied());
        }
        for id in matches.values() {
            unresolved.remove(id);
        }
        let mut ids = previous.map(|old| old.ids.clone()).unwrap_or_default();
        let mut rows = HashMap::new();
        let mut ordered = Vec::new();
        let mut remote_open = HashMap::<String, OpenMirrors>::new();
        for (index, saved) in workspaces.iter().chain(&closed).enumerate() {
            let id = matches.remove(&index).unwrap_or_else(|| ids.allocate());
            let old = previous.and_then(|old| Some((old.get(id)?, old.rows.get(&id)?)));
            let open = index < open_count;
            if open
                && !ambiguous.contains(&index)
                && crate::remote_workspaces::detaches(saved)
                && let Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent {
                    remote_id,
                    workspace_id,
                    ..
                }) = &saved.location
            {
                let host = remote_open.entry(remote_id.clone()).or_default();
                host.workspaces.push(id);
                insert_unique(&mut host.by_uid, workspace_id.clone(), id);
                if !saved
                    .extra
                    .contains_key(crate::local_agent::HOST_WORKSPACE_UID)
                    && !workspace_id.starts_with("legacy:")
                    && let Some(name) = crate::remote_workspaces::name(saved)
                {
                    insert_unique(&mut host.by_uid, format!("legacy:{name}"), id);
                }
                for uid in saved.tabs.iter().filter_map(|tab| tab.session_uid.as_ref()) {
                    host.tabs.entry(uid.clone()).or_default().push(id);
                }
            }
            let tabs = reconcile_tabs(old, saved);
            let tab_indices = tabs
                .iter()
                .enumerate()
                .map(|(index, &id)| (id, index))
                .collect();
            rows.insert(
                id,
                CatalogRow {
                    index: if open { index } else { index - open_count },
                    open,
                    tabs,
                    tab_indices,
                    ambiguous: ambiguous.contains(&index),
                },
            );
            ordered.push(id);
        }
        let closed_ids = ordered.split_off(open_count);
        let active = active.and_then(|index| ordered.get(index).copied());
        let claims = previous
            .into_iter()
            .flat_map(|old| old.claims.iter().copied())
            .filter(|id| rows.contains_key(id))
            .collect();
        let order = if let Some(old) = previous {
            let mut kept = HashSet::new();
            old.order
                .iter()
                .copied()
                .filter(|id| rows.contains_key(id))
                .chain(ordered.iter().copied())
                .filter(|id| kept.insert(*id))
                .collect()
        } else {
            ordered.clone()
        };
        Self {
            source,
            repos: repos.into(),
            remote_agents: previous
                .map(|old| old.remote_agents.clone())
                .unwrap_or_default(),
            remote_sessions: previous
                .map(|old| old.remote_sessions.clone())
                .unwrap_or_default(),
            workspaces: workspaces.into(),
            closed: closed.into(),
            open_ids: ordered.into(),
            remote_open,
            closed_ids: closed_ids.into(),
            rows,
            unresolved,
            ids,
            claims,
            order,
            active,
            repos_on_bar,
        }
    }

    pub(crate) fn with_update(
        &self,
        saved: LiveWorkspaceSaved,
        target: Option<WorkspaceId>,
        append: bool,
    ) -> Result<(Self, WorkspaceId), String> {
        let LiveWorkspaceSaved {
            repos,
            workspace,
            mut closed,
            transition,
            ..
        } = saved;
        let key = RowKey::from(&workspace);
        let mut existing: Vec<_> = self
            .all()
            .filter(|(_, row)| RowKey::from(*row) == key)
            .collect();
        if existing.is_empty() {
            existing.extend(
                self.all()
                    .filter(|(_, row)| same_saved_workspace(row, &workspace)),
            );
        }
        let target = target.or(transition
            .as_ref()
            .map(|before| before.resolve(self))
            .transpose()?);
        let id = if let Some(target) = target {
            self.get(target)
                .ok_or("Workspace is no longer in the saved catalog")?;
            Some(target)
        } else {
            match existing.as_slice() {
                [] => None,
                [(id, row)] if !append || !row.active => Some(*id),
                _ if append => None,
                _ => {
                    let (matches, _, _) =
                        reconcile_rows(Some(self), [(0, &workspace)].into_iter(), None);
                    Some(*matches.get(&0).ok_or("Workspace identity is ambiguous")?)
                }
            }
        };
        let mut open = self.workspaces.to_vec();
        let previous = id
            .and_then(|id| self.rows.get(&id))
            .filter(|row| row.open)
            .map(|row| row.index);
        let index = if workspace.active {
            if let Some(index) = previous {
                open[index] = workspace;
                index
            } else {
                open.push(workspace);
                open.len() - 1
            }
        } else {
            if let Some(index) = previous {
                open.remove(index);
            }
            let mut matches = closed.iter().enumerate().filter(|(_, candidate)| {
                same_saved_workspace(candidate, &workspace) && candidate.chats == workspace.chats
            });
            match (matches.next(), matches.next()) {
                (Some((index, _)), None) => {
                    closed[index] = workspace;
                    open.len() + index
                }
                (None, None) => {
                    closed.push(workspace);
                    open.len() + closed.len() - 1
                }
                _ => return Err("Workspace identity is ambiguous".into()),
            }
        };
        let mut next = Self::bind(
            self.source.clone(),
            repos,
            open,
            closed,
            None,
            self.repos_on_bar,
            Some(self),
            Some((id, index)),
        );
        let id = next
            .open_ids
            .iter()
            .chain(next.closed_ids.iter())
            .nth(index)
            .copied()
            .expect("published row has a handle");
        next.active = self
            .active
            .filter(|id| next.is_open(*id))
            .or_else(|| next.open_ids.first().copied());
        Ok((next, id))
    }

    pub(crate) fn confirmed_open_workspace(&self, saved: &WorkspaceConfig) -> Option<WorkspaceId> {
        let key = RowKey::from(saved);
        if !matches!(key, RowKey::WorkspaceUid { .. }) {
            return None;
        }
        let (id, _) = self.open().find(|(_, row)| RowKey::from(*row) == key)?;
        (!self.is_ambiguous(id)).then_some(id)
    }

    pub(crate) fn get(&self, id: WorkspaceId) -> Option<&WorkspaceConfig> {
        let row = self.rows.get(&id)?;
        Some(if row.open {
            &self.workspaces[row.index]
        } else {
            &self.closed[row.index]
        })
    }
    pub(crate) fn open_row_index(&self, id: WorkspaceId) -> Option<usize> {
        let row = self.rows.get(&id)?;
        row.open.then_some(row.index)
    }

    pub(crate) fn open_mirrors(&self, host: &str) -> Option<&OpenMirrors> {
        self.remote_open.get(host)
    }

    pub(crate) fn is_open(&self, id: WorkspaceId) -> bool {
        self.rows.get(&id).is_some_and(|row| row.open)
    }
    pub(crate) fn is_ambiguous(&self, id: WorkspaceId) -> bool {
        self.unresolved.contains(&id) || self.rows.get(&id).is_some_and(|row| row.ambiguous)
    }
    pub(crate) fn saved_key(&self) -> SavedCatalogKey {
        SavedCatalogKey {
            source: self.source.clone(),
            repos: self.repos.clone(),
            workspaces: self.workspaces.clone(),
            open_ids: self.open_ids.clone(),
            closed: self.closed.clone(),
            closed_ids: self.closed_ids.clone(),
        }
    }

    pub(crate) fn open(&self) -> impl Iterator<Item = (WorkspaceId, &WorkspaceConfig)> {
        self.open_ids.iter().copied().zip(self.workspaces.iter())
    }
    pub(crate) fn claim_published_creation(
        &mut self,
        saved: &WorkspaceConfig,
    ) -> Option<WorkspaceId> {
        let key = RowKey::from(saved);
        let id = {
            let mut matching = self.open().filter(|(_, row)| RowKey::from(*row) == key);
            let (id, _) = matching.next()?;
            if matching.next().is_some() || self.is_ambiguous(id) {
                return None;
            }
            id
        };
        self.claims.insert(id);
        Some(id)
    }
    pub(crate) fn closed_rows(&self) -> impl Iterator<Item = (WorkspaceId, &WorkspaceConfig)> {
        self.closed_ids.iter().copied().zip(self.closed.iter())
    }
    pub(crate) fn all(&self) -> impl Iterator<Item = (WorkspaceId, &WorkspaceConfig)> {
        self.open().chain(self.closed_rows())
    }
    pub(crate) fn workspaces(&self) -> &[WorkspaceConfig] {
        &self.workspaces
    }
    pub(crate) fn closed(&self) -> &[WorkspaceConfig] {
        &self.closed
    }
    pub(crate) fn shared_open(&self) -> std::sync::Arc<[WorkspaceConfig]> {
        self.workspaces.clone()
    }
    pub(crate) fn shared_closed(&self) -> std::sync::Arc<[WorkspaceConfig]> {
        self.closed.clone()
    }
    pub(crate) fn tab_ids(&self, id: WorkspaceId) -> &[SessionId] {
        self.rows.get(&id).map_or(&[], |row| &row.tabs)
    }
    pub(crate) fn tab_index(&self, workspace: WorkspaceId, session: SessionId) -> Option<usize> {
        self.rows
            .get(&workspace)?
            .tab_indices
            .get(&session)
            .copied()
    }
    pub(crate) fn tab_checkout_name(
        &self,
        workspace: WorkspaceId,
        session: SessionId,
    ) -> Option<&str> {
        let saved = self.get(workspace)?;
        let tab = saved.tabs.get(self.tab_index(workspace, session)?)?;
        let checkout = Path::new(tab.repo_dir.as_deref().unwrap_or(&tab.dir));
        let home = Path::new(&saved.dir);
        let repo = saved
            .repos
            .iter()
            .map(Path::new)
            .filter(|repo| checkout.starts_with(repo) && (tab.repo_dir.is_none() || *repo != home))
            .max_by_key(|repo| repo.components().count())
            .or_else(|| (tab.repo_dir.is_none() && checkout.starts_with(home)).then_some(home))
            .unwrap_or(checkout);
        repo.file_name()?.to_str()
    }
    pub(crate) fn transfer_tab(
        &mut self,
        workspace: WorkspaceId,
        conversation: &str,
        session: SessionId,
    ) -> Option<(usize, Option<String>)> {
        let saved = self.get(workspace)?;
        let mut matches = saved
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, tab)| tab.chat_session_id.as_deref() == Some(conversation));
        let (index, tab) = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        let caller = tab.session_uid.clone();
        let row = self.rows.get_mut(&workspace)?;
        let prior = std::mem::replace(&mut row.tabs[index], session);
        row.tab_indices.remove(&prior);
        row.tab_indices.insert(session, index);
        Some((index, caller))
    }

    pub(crate) fn bind_mounted_tabs(
        &mut self,
        workspace: WorkspaceId,
        mounted: &HashMap<String, SessionId>,
    ) {
        let Some(row) = self.rows.get_mut(&workspace) else {
            return;
        };
        let saved = if row.open {
            &self.workspaces[row.index]
        } else {
            &self.closed[row.index]
        };
        let mut witnesses = HashMap::new();
        for (index, tab) in saved.tabs.iter().enumerate() {
            if let Some(uid) = tab.session_uid.as_deref() {
                insert_unique(&mut witnesses, uid, index);
            }
        }
        for (uid, &session) in mounted {
            if let Some(Some(index)) = witnesses.get(uid.as_str()) {
                let prior = std::mem::replace(&mut row.tabs[*index], session);
                row.tab_indices.remove(&prior);
                row.tab_indices.insert(session, *index);
            }
        }
    }
    pub(crate) fn ordered_ids(&self) -> &[WorkspaceId] {
        &self.order
    }
    pub(crate) fn move_to_end(&mut self, id: WorkspaceId) {
        if self.is_open(id) {
            self.order.retain(|candidate| *candidate != id);
            self.order.push(id);
        }
    }

    #[cfg(test)]
    pub(crate) fn set_rows_for_test(&mut self, rows: Vec<WorkspaceConfig>, active: usize) {
        // Tests replace fixture rows in place, including intentional mock
        // machine or directory transitions.
        let mut previous = self.clone();
        for (old, new) in std::sync::Arc::make_mut(&mut previous.workspaces)
            .iter_mut()
            .zip(&rows)
        {
            old.name.clone_from(&new.name);
            old.dir.clone_from(&new.dir);
            old.location.clone_from(&new.location);
            old.remote_session.clone_from(&new.remote_session);
        }
        *self = Self::bind(
            self.source.clone(),
            self.repos.to_vec(),
            rows,
            self.closed.to_vec(),
            Some(active),
            self.repos_on_bar,
            Some(&previous),
            None,
        );
    }
    #[cfg(test)]
    pub(crate) fn row_for_test(&mut self, index: usize) -> &mut WorkspaceConfig {
        &mut std::sync::Arc::make_mut(&mut self.workspaces)[index]
    }

    pub fn bar_layout(
        &self,
        active: Option<crate::data::WorkspaceId>,
    ) -> gitterm_core::workspace::BarLayout {
        use gitterm_core::workspace::{BarChip, bar_layout};
        let chips: Vec<_> = self
            .order
            .iter()
            .map(|&id| (id, self.get(id).expect("ordered workspace")))
            .map(|(id, w)| BarChip {
                group: iced_group(w),
                work: crate::remote_workspaces::name(w).is_some()
                    || gitterm_core::work::catalog::is_work(&w.chats, self.claims.contains(&id)),
                parked: !w.active,
                host_mirror: stays_on_bar(w),
            })
            .collect();
        let active = active.or(self.active);
        let active = self
            .order
            .iter()
            .position(|id| Some(*id) == active)
            .unwrap_or(0);
        bar_layout(&chips, active, self.repos_on_bar)
    }
    pub fn visible_order(&self, active: Option<WorkspaceId>) -> Vec<WorkspaceId> {
        gitterm_core::workspace::visible_order(&self.bar_layout(active))
            .into_iter()
            .map(|index| self.order[index])
            .collect()
    }
}
/// GPUI keeps every explicitly opened agent workspace in the persistent bar
/// zone, whether it came from the folder picker or the host catalog.
pub(crate) fn stays_on_bar(w: &gitterm_core::workspace_config::WorkspaceConfig) -> bool {
    matches!(
        w.location,
        Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent { .. })
    )
}

pub(crate) fn read_bound_row<'a>(
    file: &'a gitterm_core::workspace_config::WorkspacesFile,
    saved: &WorkspaceConfig,
) -> Result<&'a WorkspaceConfig, String> {
    let key = RowKey::from(saved);
    let exact = file
        .workspaces
        .iter()
        .any(|row| row.active && RowKey::from(row) == key);
    let mut matching = file.workspaces.iter().filter(|row| {
        row.active && (RowKey::from(*row) == key || !exact && same_saved_workspace(row, saved))
    });
    let first = matching.next().ok_or("Workspace is no longer open")?;
    let Some(second) = matching.next() else {
        return Ok(first);
    };
    let mut witnessed = HashMap::new();
    for tab in &saved.tabs {
        if let Some(uid) = tab.session_uid.as_deref() {
            insert_unique(&mut witnessed, uid, ());
        }
    }
    let mut projections = HashMap::new();
    let candidates: Vec<_> = std::iter::once(first)
        .chain(std::iter::once(second))
        .chain(matching)
        .collect();
    for (index, row) in candidates.iter().enumerate() {
        for uid in row.tabs.iter().filter_map(|tab| tab.session_uid.as_deref()) {
            if witnessed.get(uid).is_some_and(Option::is_some) {
                insert_unique(&mut projections, uid, index);
            }
        }
    }
    let mut indices = projections.values().filter_map(|index| *index);
    let index = indices.next().ok_or("Workspace identity is ambiguous")?;
    if indices.any(|other| other != index) {
        return Err("Workspace identity is ambiguous".into());
    }
    Ok(candidates[index])
}

pub(crate) fn same_saved_workspace(left: &WorkspaceConfig, right: &WorkspaceConfig) -> bool {
    match (RowKey::from(left), RowKey::from(right)) {
        (left @ RowKey::WorkspaceUid { .. }, right @ RowKey::WorkspaceUid { .. }) => left == right,
        _ => RowKey::legacy(left) == RowKey::legacy(right),
    }
}

pub(crate) fn iced_group(w: &gitterm_core::workspace_config::WorkspaceConfig) -> String {
    match &w.location {
        Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent {
            remote_id,
            ..
        }) => format!("agent:{remote_id}"),
        _ if w.location.is_none() && w.remote_session.is_some() => {
            format!("ssh:{}", w.remote_session.as_ref().unwrap().session_name)
        }
        _ => "local".into(),
    }
}
pub(crate) fn iced_layout_key(w: &gitterm_core::workspace_config::WorkspaceConfig) -> String {
    // A named piece of work owns a layout even when another work shares its home.
    let identity = serde_json::to_string(&(&w.name, &w.dir, &w.location)).expect("string identity");
    crate::layout::workspace_layout_key(Path::new(&identity))
}

pub(crate) fn iced_config_dir() -> Result<PathBuf> {
    gitterm_core::config_paths::desktop_config_dir()
        .map(Path::to_path_buf)
        .map_err(|error| {
            eprintln!("Resolve read-only Iced config root: {error}");
            anyhow::Error::from(error)
        })
}

/// Later Live startup shares its lifetime lease with the full-document owner.
/// Preview never calls this constructor and retains read-only Iced readers.
#[cfg(test)]
pub(crate) fn live_desktop_store(
    lock: std::sync::Arc<gitterm_core::state_lock::StateLock>,
) -> Result<gitterm_core::desktop_store::DesktopStore> {
    gitterm_core::desktop_store::DesktopStore::with_lock(lock).map_err(anyhow::Error::msg)
}

pub(crate) struct SavedChatFact {
    pub facts: gitterm_core::chat_facts::ChatFacts,
    pub path: std::path::PathBuf,
    pub modified: std::time::SystemTime,
}

pub(crate) const PREVIEW_AGENT_UNAVAILABLE: &str = "Not available in Preview without the agent";

pub(crate) enum ChatFactsSource {
    Agent(Result<std::sync::Arc<dyn crate::local_agent::LocalAgentLink>, String>),
    Preview,
}

#[cfg(test)]
impl ChatFactsSource {
    pub(crate) fn fixture(root: &Path) -> Self {
        Self::Agent(Ok(std::sync::Arc::new(FixtureChatFacts(root.to_owned()))))
    }
}

#[cfg(test)]
struct FixtureChatFacts(PathBuf);

#[cfg(test)]
impl crate::local_agent::LocalAgentLink for FixtureChatFacts {
    fn connect(
        &self,
        _: gitterm_core::remote::task_host_link::Hello,
    ) -> Result<crate::local_agent::Connection, String> {
        Err("Fixture only supports saved chat facts".into())
    }

    fn list_chat_facts(
        &self,
        ids: Vec<gitterm_core::remote::client::ChatFactId>,
    ) -> Result<Vec<gitterm_core::remote::client::ChatFact>, String> {
        use gitterm_core::{chat_facts, chats::ChatBackend, remote::client::ChatFact};
        let dir = chat_facts::facts_dir(&self.0);
        let mut rows = Vec::new();
        for id in ids {
            let backend =
                ChatBackend::from_label(&id.provider).ok_or("Unknown fixture provider")?;
            let path = chat_facts::facts_path(&dir, backend, &id.conversation_id)
                .map_err(|error| error.to_string())?;
            let Some(facts) = chat_facts::load_facts(&path).map_err(|error| error.to_string())?
            else {
                continue;
            };
            let modified = std::fs::metadata(&path)
                .and_then(|meta| meta.modified())
                .ok()
                .map(chrono::DateTime::<chrono::Utc>::from);
            rows.push(ChatFact {
                chat_id: Some(id),
                facts_json: serde_json::to_string(&facts).map_err(|error| error.to_string())?,
                path: path.to_string_lossy().into_owned(),
                modified_seconds: modified.map(|time| time.timestamp()),
                modified_nanos: modified.map_or(0, |time| time.timestamp_subsec_nanos()),
            });
        }
        Ok(rows)
    }
}

impl ChatFactsSource {
    pub fn resolve(cx: &gpui::App) -> Self {
        if let Some(live) = cx.try_global::<crate::pr_live::LivePrs>() {
            return Self::Agent(live.link());
        }
        if crate::chat::policy::is_live(cx) {
            return Self::Agent(Err("Agent chat facts unavailable".into()));
        }
        Self::Preview
    }

    pub fn read(
        &self,
        ids: impl IntoIterator<Item = (gitterm_core::chats::ChatBackend, String)>,
    ) -> Result<
        std::collections::HashMap<(gitterm_core::chats::ChatBackend, String), SavedChatFact>,
        String,
    > {
        use gitterm_core::{chat_facts, chats::ChatBackend, remote::client::ChatFactId};
        use std::time::SystemTime;
        let Self::Agent(link) = self else {
            return Ok(Default::default());
        };
        let mut result = std::collections::HashMap::new();
        let ids: std::collections::HashSet<_> = ids
            .into_iter()
            .filter(|(backend, id)| chat_facts::facts_path(Path::new(""), *backend, id).is_ok())
            .collect();
        if ids.is_empty() {
            return Ok(result);
        }
        let rows = link.as_ref().map_err(Clone::clone)?.list_chat_facts(
            ids.into_iter()
                .map(|(backend, conversation_id)| ChatFactId {
                    provider: backend.label().into(),
                    conversation_id,
                })
                .collect(),
        )?;
        for row in rows {
            let id = row.chat_id.ok_or("Agent facts omitted the chat ID")?;
            let backend = ChatBackend::from_label(&id.provider)
                .ok_or_else(|| format!("Unknown agent facts provider {}", id.provider))?;
            let facts = serde_json::from_str(&row.facts_json).map_err(|error| {
                format!("Read agent chat facts for {}: {error}", id.conversation_id)
            })?;
            result.insert(
                (backend, id.conversation_id),
                SavedChatFact {
                    facts,
                    path: row.path.into(),
                    modified: row
                        .modified_seconds
                        .and_then(|seconds| {
                            chrono::DateTime::from_timestamp(seconds, row.modified_nanos)
                        })
                        .map_or(SystemTime::UNIX_EPOCH, SystemTime::from),
                },
            );
        }
        Ok(result)
    }

    #[cfg(test)]
    pub fn attach(
        &self,
        entries: &mut [gitterm_core::chats::ChatIndexEntry],
    ) -> Result<(), String> {
        let mut facts = self.read(
            entries
                .iter()
                .map(|entry| (entry.backend, entry.id.clone())),
        )?;
        for entry in entries {
            entry.facts = facts
                .remove(&(entry.backend, entry.id.clone()))
                .map(|row| row.facts);
        }
        Ok(())
    }

    pub fn read_tree(
        &self,
        roots: impl IntoIterator<Item = String>,
    ) -> Result<
        std::collections::HashMap<(gitterm_core::chats::ChatBackend, String), SavedChatFact>,
        String,
    > {
        use gitterm_core::chats::ChatBackend;
        let mut result = std::collections::HashMap::new();
        let mut seen = std::collections::HashSet::new();
        let mut pending: Vec<_> = roots.into_iter().collect();
        while !pending.is_empty() {
            let ids = std::mem::take(&mut pending);
            let rows = self.read(
                ids.into_iter()
                    .filter(|id| seen.insert(id.clone()))
                    .flat_map(|id| {
                        ChatBackend::ALL
                            .into_iter()
                            .map(move |backend| (backend, id.clone()))
                    }),
            )?;
            for row in rows.values() {
                pending.extend(
                    row.facts
                        .children
                        .iter()
                        .map(|child| child.session_id.clone()),
                );
            }
            result.extend(rows);
        }
        Ok(result)
    }
}

// Keep host-owned usage data opaque while parsing the shared settings schema.
pub(crate) type IcedSettings = gitterm_core::settings::SettingsWithVoice<
    gitterm_core::settings::WorkspaceColor,
    serde_json::Value,
    PathBuf,
>;

pub(crate) fn load_iced_settings() -> IcedSettings {
    match iced_config_dir() {
        Ok(root) => load_iced_settings_from(&root),
        Err(_) => IcedSettings::default(),
    }
}

/// Read authority only: no migration, directory creation, lease or write-back.
pub(crate) fn load_iced_settings_from(config: &Path) -> IcedSettings {
    // Stage 4: once the agent holds this root's settings (handoff D), the
    // file is historical and Live reads the agent's snapshot in memory.
    if let Some(view) = gitterm_core::host_view::current(config) {
        return serde_json::to_value(&*view.settings)
            .and_then(serde_json::from_value)
            .unwrap_or_else(|error| {
                eprintln!("Read the agent's host settings: {error}; using Iced defaults");
                IcedSettings::default()
            });
    }
    let path = config.join("settings.json");
    let result = (|| -> Result<IcedSettings> {
        let bytes = std::fs::read(&path)
            .with_context(|| format!("read Iced settings {}", path.display()))?;
        serde_json::from_slice(&bytes)
            .with_context(|| format!("parse Iced settings {}", path.display()))
    })();
    result.unwrap_or_else(|error| {
        eprintln!("{error:#}; using Iced defaults");
        IcedSettings::default()
    })
}

pub(crate) fn load_iced_workspaces(
    store: &mut WorkspaceStore,
) -> Result<crate::workspace_status::WorkspaceStatus> {
    Ok(load_iced_workspaces_from(store, &iced_config_dir()?))
}
pub(crate) fn load_iced_workspaces_from(
    store: &mut WorkspaceStore,
    config: &Path,
) -> crate::workspace_status::WorkspaceStatus {
    // Only preview chat/park metadata comes from this store. Its old folder list
    // must never become a fallback catalog when Iced's file is missing or invalid.
    if let Err(error) = store.load() {
        eprintln!("Load preview metadata: {error:#}");
    }
    let catalog = IcedCatalog::read(config).unwrap_or_else(|error| {
        eprintln!("{error:#}");
        IcedCatalog::default()
    });
    let model = crate::workspace_status::WorkspaceStatus::from_iced(&catalog);
    store.iced = Some(catalog);
    model
}

#[cfg(test)]
mod iced_tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn invalid_iced_root_is_reported_without_panicking() {
        const CHILD: &str = "GITTERM_BAD_ROOT_CHILD";
        if let Some(root) = std::env::var_os(CHILD) {
            let root = PathBuf::from(root);
            assert!(iced_config_dir().is_err());
            let _ = load_iced_settings();
            let mut store = WorkspaceStore::new(&root.join("preview"));
            assert!(load_iced_workspaces(&mut store).is_err());
            assert!(!root.join("preview").exists());
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let bad = root.path().join("loop");
        std::os::unix::fs::symlink(&bad, &bad).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "workspace_config::iced_tests::invalid_iced_root_is_reported_without_panicking",
                "--nocapture",
            ])
            .env(CHILD, root.path())
            .env("HOME", home)
            .env("GITTERM_V6_CONFIG_DIR", bad)
            .env("GITTERM_GPUI_CONFIG_DIR", root.path().join("preview"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn settings_missing_or_invalid_use_iced_defaults_without_writing() {
        let fixture = tempfile::tempdir().unwrap();
        let missing = fixture.path().join("absent");
        let expected = serde_json::to_value(IcedSettings::default()).unwrap();
        assert_eq!(
            serde_json::to_value(load_iced_settings_from(&missing)).unwrap(),
            expected
        );
        assert!(!missing.exists());
        for invalid in [b"{".as_slice(), br#"{"ui_font_size":"invalid"}"#] {
            let path = fixture.path().join("settings.json");
            std::fs::write(&path, invalid).unwrap();
            let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
            assert_eq!(
                serde_json::to_value(load_iced_settings_from(fixture.path())).unwrap(),
                expected
            );
            assert_eq!(std::fs::read(&path).unwrap(), invalid);
            assert_eq!(
                std::fs::metadata(path).unwrap().modified().unwrap(),
                modified
            );
        }
    }

    #[test]
    fn settings_load_preserves_source_bytes_entries_and_mtimes() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("settings.json");
        let bytes = br#"{ "theme": "light", "ui_font_size": 17, "terminal_font_size": 19,
            "usage": {"pricing": {"fixture": null}}, "stt_enabled": false, "future": true }"#;
        std::fs::write(&path, bytes).unwrap();
        let sentinel = fixture.path().join("sentinel");
        std::fs::write(&sentinel, b"unchanged").unwrap();
        let modified = |path: &Path| std::fs::metadata(path).unwrap().modified().unwrap();
        let before = (
            modified(fixture.path()),
            modified(&path),
            modified(&sentinel),
        );
        let settings = load_iced_settings_from(fixture.path());
        assert!(!settings.stt_enabled);
        assert_eq!(settings.theme, "light");
        assert_eq!(settings.ui_font_size, 17.);
        assert_eq!(settings.terminal_font_size, 19.);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"unchanged");
        assert_eq!(std::fs::read_dir(fixture.path()).unwrap().count(), 2);
        assert_eq!(
            (
                modified(fixture.path()),
                modified(&path),
                modified(&sentinel)
            ),
            before
        );
    }

    fn fixture(iced: &Path) {
        std::fs::create_dir_all(iced).unwrap();
        std::fs::write(iced.join("sentinel"), b"keep exact bytes").unwrap();
        let entry = |name: &str, active: bool, chats: Vec<&str>| {
            serde_json::json!({
                "name": name, "abbrev":"FX", "dir":"/fixture/shared", "color":"blue", "active":active,
                "repos":["/fixture/api", "/fixture/shared"], "home":"/fixture/api", "chats":chats, "active_tab":1,
                "tabs":[{"dir":"/fixture/shared", "startup_command":"must-never-run", "session_uid":format!("{name}-terminal")},
                        {"dir":"/fixture/api", "tab_kind":"agent", "agent_config":{"backend":"claude", "model":"default"}, "chat_session_id":"chat-1", "session_uid":format!("{name}-agent")}]
            })
        };
        std::fs::write(iced.join("workspaces.json"), serde_json::to_vec(&serde_json::json!({
            "active_workspace":1, "workspaces":[entry("Folder", true, vec![]), entry("Closed", false, vec![]), entry("Named work", true, vec!["chat-1", "chat-2"]) ]
        })).unwrap()).unwrap();
    }
    fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| {
                let path = e.unwrap().path();
                (
                    path.file_name().unwrap().into(),
                    std::fs::read(path).unwrap(),
                )
            })
            .collect()
    }
    #[test]
    fn reads_named_work_same_folder_tabs_selection_and_iced_bar_order() {
        let dir = tempfile::tempdir().unwrap();
        fixture(dir.path());
        let before = snapshot(dir.path());
        let catalog = IcedCatalog::read(dir.path()).unwrap();
        assert_eq!(
            catalog
                .workspaces()
                .iter()
                .map(|w| w.name.as_str())
                .collect::<Vec<_>>(),
            ["Folder", "Named work"]
        );
        assert_eq!(catalog.active, Some(WorkspaceId::fixture(2))); // Saved index addresses OPEN entries.
        assert_eq!(
            catalog.visible_order(None),
            [WorkspaceId::fixture(2), WorkspaceId::fixture(1)]
        );
        assert_eq!(
            catalog.workspaces()[1].repos,
            ["/fixture/api", "/fixture/shared"]
        );
        let model = crate::workspace_status::WorkspaceStatus::from_iced(&catalog);
        assert_eq!(model.workspaces.len(), 2);
        assert_eq!(model.workspaces[1].folder, PathBuf::from("/fixture/shared"));
        assert_eq!(model.active(), Some(crate::data::WorkspaceId::fixture(2)));
        assert_ne!(
            iced_layout_key(&catalog.workspaces()[0]),
            iced_layout_key(&catalog.workspaces()[1])
        );
        let sessions = crate::data::iced_sessions(&catalog.workspaces()[1]);
        assert_eq!(sessions.len(), 2); // Owned chats are not extra open tabs.
        assert_eq!(catalog.workspaces()[1].chats, ["chat-1", "chat-2"]);
        // Unindexed conversations keep Iced's repo fallback, not their id (ST1).
        assert_eq!(sessions[1].title, "api");
        assert_ne!(sessions[0].id, sessions[1].id);
        assert_eq!(snapshot(dir.path()), before);
    }
    #[test]
    fn source_and_all_entries_unchanged_after_preview_layout_and_metadata_saves() {
        use gitterm_core::preview::{Preview, ProtectedRoots};
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let iced = dir.path().join("iced");
        fixture(&iced);
        let before = snapshot(&iced);
        let protected = ProtectedRoots::new(&dir.path().join("home"), [iced.clone()]).unwrap();
        let roots = Arc::new(Preview::validate(&dir.path().join("preview"), protected).unwrap());
        let writer = Arc::new(crate::preview::Writer::new(roots.clone()));
        let mut store = WorkspaceStore::guarded(writer.clone());
        let model = load_iced_workspaces_from(&mut store, &iced);
        assert_eq!(model.workspaces.len(), 2);
        writer
            .replace_layout(&roots.layout().join("layout-1.json"), b"{}")
            .unwrap();
        store
            .save_async(&model.folders())
            .unwrap()
            .blocking_recv()
            .unwrap()
            .unwrap();
        assert!(
            writer
                .submit(iced.join("workspaces.json"), b"bad".to_vec())
                .is_err()
        );
        assert!(roots.scoped(&iced.join("new-file")).is_err());
        assert!(
            Preview::validate(
                &iced,
                ProtectedRoots::new(&dir.path().join("home"), [iced.clone()]).unwrap()
            )
            .is_err()
        );
        assert_eq!(snapshot(&iced), before);
    }
    #[test]
    fn missing_or_partial_source_is_empty_despite_saved_local_folders() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = WorkspaceStore::new(&dir.path().join("preview"));
        store.save(&[dir.path().join("stale-folder")]).unwrap();
        let source = dir.path().join("missing-iced");
        assert!(
            load_iced_workspaces_from(&mut store, &source)
                .workspaces
                .is_empty()
        );
        assert!(!source.exists());
        std::fs::create_dir(&source).unwrap();
        for bytes in ["{", "null", r#"{"workspaces":[]}"#] {
            std::fs::write(source.join("workspaces.json"), bytes).unwrap();
            let before = snapshot(&source);
            assert!(
                load_iced_workspaces_from(&mut store, &source)
                    .workspaces
                    .is_empty()
            );
            assert_eq!(snapshot(&source), before);
        }
    }
    #[test]
    fn env_override_reads_fixture() {
        const CHILD: &str = "GITTERM_PSRC_FIXTURE_CHILD";
        if let Some(preview) = std::env::var_os(CHILD) {
            let mut store = WorkspaceStore::new(Path::new(&preview));
            let model = load_iced_workspaces(&mut store).unwrap();
            assert_eq!(model.workspaces.len(), 2);
            assert_eq!(
                store.iced.as_ref().unwrap().workspaces[1].name,
                "Named work"
            );
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let iced = dir.path().join("iced");
        fixture(&iced);
        let before = snapshot(&iced);
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "workspace_config::iced_tests::env_override_reads_fixture",
                "--nocapture",
            ])
            .env(CHILD, dir.path().join("preview"))
            .env("GITTERM_V6_CONFIG_DIR", &iced)
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(snapshot(&iced), before);
    }
}

#[cfg(test)]
mod iced_projection_tests {
    use super::*;
    #[test]
    fn remote_group_order_collapsed_repos_and_invalid_saved_selection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspaces.json");
        std::fs::write(&path, r#"{"active_workspace":999,"collapsed_repo_groups":["local"],"workspaces":[
            {"name":"Remote","abbrev":"R","dir":"opaque:remote","color":"blue","location":{"kind":"remote_agent","remote_id":"r","workspace_id":"w","root":"opaque:remote"},"tabs":[]},
            {"name":"Folder","abbrev":"F","dir":"/fixture/folder","color":"blue","tabs":[]},
            {"name":"Work","abbrev":"W","dir":"/fixture/work","color":"blue","chats":["c"],"active_tab":99,"tabs":[{"dir":"/fixture/other"},{"dir":"/fixture/work"}]}
        ]}"#).unwrap();
        let catalog = IcedCatalog::read(dir.path()).unwrap();
        assert_eq!(
            catalog
                .workspaces()
                .iter()
                .map(|w| w.name.as_str())
                .collect::<Vec<_>>(),
            ["Folder", "Work", "Remote"]
        );
        assert_eq!(catalog.active, Some(WorkspaceId::fixture(2)));
        assert_eq!(
            catalog.visible_order(None),
            [WorkspaceId::fixture(2), WorkspaceId::fixture(3)]
        );
        assert_eq!(
            catalog.visible_order(Some(crate::data::WorkspaceId::fixture(3))),
            [WorkspaceId::fixture(2), WorkspaceId::fixture(3)]
        );
        assert_eq!(crate::data::iced_active_tab(&catalog.workspaces()[1]), 1);
        let mut model = crate::workspace_status::WorkspaceStatus::from_iced(&catalog);
        model.dispatch(
            crate::workspace_status::Intent::Activate(crate::data::WorkspaceId::fixture(3)),
            std::time::Instant::now(),
        );
        // Remote Files/Git now uses the same status reducer; the owner routes
        // this request to the remote source instead of running local Git.
        assert_eq!(
            model.dispatch(
                crate::workspace_status::Intent::Opened,
                std::time::Instant::now()
            ),
            [crate::workspace_status::Command::Status {
                owner: 3,
                command: gitterm_core::status::StatusCommand::CollectStatus {
                    root: "opaque:remote".into(),
                },
            }]
        );
        assert!(model.workspaces[2].remote);
    }
    #[gpui::test]
    fn imported_panes_keep_selection_without_terminal_or_agent_construction(
        cx: &mut gpui::TestAppContext,
    ) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        use gpui::AppContext;
        use std::rc::Rc;
        cx.background_executor.allow_parking();
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::preview::tests::guarded_store(&dir.path().join("preview"));
        let path = dir.path().join("iced");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("workspaces.json"), r#"{"active_workspace":1,"workspaces":[
            {"name":"First","abbrev":"F","dir":"/fixture/same","color":"blue","tabs":[]},
            {"name":"Selected work","abbrev":"S","dir":"/fixture/same","color":"green","chats":["owned-chat"],"active_tab":1,"tabs":[{"dir":"/fixture/same","startup_command":"MUST NOT RUN"},{"dir":"/fixture/same","tab_kind":"agent","agent_config":{"backend":"claude","model":"default"},"chat_session_id":"owned-chat"}]}
        ]}"#).unwrap();
        let model = load_iced_workspaces_from(&mut store, &path);
        let layout = store.guard.as_ref().unwrap().preview().layout();
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let owner = cx.new(|cx| crate::WorkspaceOwner::new(model, Some(store), cx));
            let data = Rc::new(crate::data::LocalData(owner.clone()));
            crate::Shell::with_owner(data, owner, &layout, true, window, cx).unwrap()
        });
        cx.read(|cx| {
            let shell = shell.read(cx);
            assert_eq!(
                shell.active_workspace(cx),
                Some(crate::data::WorkspaceId::fixture(2))
            );
            let active = shell.active(cx);
            assert_eq!(active.active_session, Some(active.sessions[1].id));
            assert!(crate::pane_id_visible(
                active,
                &crate::session_pane_id(active.sessions[1].id),
                cx
            ));
            assert!(!crate::pane_id_visible(
                active,
                &crate::session_pane_id(active.sessions[0].id),
                cx
            ));
            for session in &active.sessions {
                let pane = active.panes[&crate::session_pane_id(session.id)].read(cx);
                assert!(matches!(
                    pane.content,
                    crate::pane::PaneContent::IcedSession(_)
                ));
                assert!(pane.session.is_none());
            }
            assert!(shell.owner.read(cx).chats.is_empty());
        });
    }
}

#[cfg(test)]
mod preview_terminal_restore_test {
    use super::*;
    #[gpui::test]
    fn imported_work_restores_and_resaves_only_its_preview_terminal_inventory(
        cx: &mut gpui::TestAppContext,
    ) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        use gpui::AppContext;
        use std::rc::Rc;
        cx.background_executor.allow_parking();
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::preview::tests::guarded_store(&dir.path().join("preview"));
        let source = dir.path().join("iced");
        std::fs::create_dir(&source).unwrap();
        let bytes = br#"{"active_workspace":0,"workspaces":[{"name":"Work","abbrev":"W","dir":"/fixture/work","color":"blue","tabs":[{"dir":"/fixture/work","startup_command":"MUST NOT RUN"}]}]}"#;
        std::fs::write(source.join("workspaces.json"), bytes).unwrap();
        let model = load_iced_workspaces_from(&mut store, &source);
        let layout = store.guard.as_ref().unwrap().preview().layout();
        let key = iced_layout_key(&store.iced.as_ref().unwrap().workspaces[0]);
        let path = crate::layout::workspace_layout_path(&layout, &key);
        let mut saved = crate::layout::LayoutStore::guarded(
            path.clone(),
            store.guard.as_ref().unwrap().clone(),
        );
        saved.terminals = Some(vec![crate::layout::TerminalSession {
            id: 777,
            cwd: dir.path().canonicalize().unwrap(),
            startup_command: None,
            task_id: None,
            task_session_id: None,
            session_uid: None,
            chat_session_id: None,
            bottom: false,
        }]);
        let state = gpui_component::dock::DockAreaState {
            version: Some(1),
            center: gpui_component::dock::PanelState {
                panel_name: "StackPanel".into(),
                children: vec![],
                info: gpui_component::dock::PanelInfo::stack(vec![], gpui::Axis::Horizontal),
            },
            ..Default::default()
        };
        saved.save(&state).unwrap();
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let owner = cx.new(|cx| crate::WorkspaceOwner::new(model, Some(store), cx));
            crate::Shell::with_owner(
                Rc::new(crate::data::LocalData(owner.clone())),
                owner,
                &layout,
                true,
                window,
                cx,
            )
            .unwrap()
        });
        cx.read(|cx| {
            let state = shell.read(cx).active(cx);
            assert_eq!(state.sessions.len(), 2);
            let imported = state.panes[&crate::session_pane_id(state.sessions[0].id)].read(cx);
            assert!(matches!(
                imported.content,
                crate::pane::PaneContent::IcedSession(_)
            ));
            assert!(imported.session.is_none());
            assert!(matches!(
                state.panes[&crate::session_pane_id(state.sessions[1].id)]
                    .read(cx)
                    .content,
                crate::pane::PaneContent::Terminal(_)
            ));
            assert_eq!(state.store.terminals.as_ref().unwrap()[0].id, 777);
            state.store.save(&state.dock.read(cx).dump(cx)).unwrap();
        });
        let writer = cx.read(|cx| shell.read(cx).owner.read(cx).writer().unwrap());
        let saved: serde_json::Value =
            serde_json::from_slice(&writer.read(&path).unwrap()).unwrap();
        assert_eq!(saved["terminal_sessions"][0]["id"], 777);
        assert_eq!(
            std::fs::read(source.join("workspaces.json")).unwrap(),
            bytes
        );
    }
}

#[cfg(test)]
mod live_constructor_tests {
    use super::*;

    #[test]
    fn live_constructor_owns_full_document_and_leaves_preview_projection_read_only() {
        use gitterm_core::desktop_store::LoadState;
        let temp = tempfile::tempdir().unwrap();
        let bytes = br#"{"active_workspace":1,"workspaces":[
            {"name":"Open","abbrev":"O","dir":"/fixture/open","color":"blue","tabs":[]},
            {"name":"Parked","abbrev":"P","dir":"/fixture/parked","color":"red","active":false,"tabs":[]}
        ]}"#;
        std::fs::write(temp.path().join("workspaces.json"), bytes).unwrap();
        let projection = IcedCatalog::read(temp.path()).unwrap();
        assert_eq!(projection.workspaces.len(), 1);
        let lease =
            std::sync::Arc::new(gitterm_core::state_lock::StateLock::acquire(temp.path()).unwrap());
        let store = live_desktop_store(lease).unwrap();
        let LoadState::Valid(file) = store.snapshot().wait().unwrap().workspaces.loaded else {
            panic!("valid document")
        };
        assert_eq!(file.workspaces.len(), 2);
        assert_eq!(file.active_workspace, 1);
        store.drain().wait().unwrap();
        assert_eq!(
            std::fs::read(temp.path().join("workspaces.json")).unwrap(),
            bytes
        );
    }
}

/// Installed only after Live admission; Preview has no catalog write authority.
#[derive(Clone)]
pub(crate) struct LiveWorkspaces(pub gitterm_core::desktop_store::DesktopStore);
impl gpui::Global for LiveWorkspaces {}

#[derive(Clone)]
pub(crate) enum LiveWorkspaceAction {
    LocalFolder {
        dir: PathBuf,
        new_workspace: bool,
        active: Option<(
            gitterm_core::workspace_config::WorkspaceTarget,
            Option<String>,
        )>,
        session_uid: String,
    },
    RemoteChatFolder {
        remote_id: String,
        cwd: PathBuf,
        repo_root: Option<PathBuf>,
        active: Option<SavedWorkspaceTarget>,
        running: Vec<gitterm_core::workspace_config::WorkspaceTarget>,
    },
    ChatFolder {
        name: String,
        dir: PathBuf,
    },
    Create {
        name: String,
        start: gitterm_core::work::catalog::WorkStart,
        home: PathBuf,
    },
    Park {
        active_tab: Option<usize>,
        tabs: Vec<gitterm_core::workspace_config::WorkspaceTabConfig>,
        bottom_terminals: Vec<gitterm_core::workspace_config::BottomTerminalConfig>,
        key: gitterm_core::park::Key,
        info: gitterm_core::park::Info,
        done: bool,
    },
    Resume {
        key: gitterm_core::park::Key,
        reopen: bool,
        for_chat: bool,
        open: Vec<gitterm_core::park::Key>,
    },
    Done(gitterm_core::park::Key),
    Return {
        key: gitterm_core::park::Key,
        ordinal: usize,
    },
}

/// Saved address captured from a validated runtime row. Lifecycle is part of
/// the address, including closed rows whose panes still run.
#[derive(Clone)]
pub(crate) struct SavedWorkspaceTarget {
    target: gitterm_core::workspace_config::WorkspaceTarget,
    local_uid: Option<String>,
    active: bool,
    witnesses: HashSet<String>,
}
impl SavedWorkspaceTarget {
    pub(crate) fn of(row: &WorkspaceConfig) -> Self {
        let mut witnesses = HashMap::new();
        for uid in row.tabs.iter().filter_map(|tab| tab.session_uid.as_ref()) {
            insert_unique(&mut witnesses, uid, ());
        }
        Self {
            target: gitterm_core::workspace_config::WorkspaceTarget::of(row),
            local_uid: match RowKey::from(row) {
                RowKey::WorkspaceUid { uid, host: None } if !row.is_legacy_remote() => {
                    Some(uid.to_owned())
                }
                _ => None,
            },
            active: row.active,
            witnesses: witnesses
                .into_iter()
                .filter_map(|(uid, seen)| seen.map(|_| uid.clone()))
                .collect(),
        }
    }
    pub(crate) fn with_active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }
    pub(crate) fn matches(&self, row: &WorkspaceConfig) -> bool {
        self.active == row.active && self.target.matches(row)
    }
    pub(crate) fn resolve(&self, catalog: &IcedCatalog) -> Result<WorkspaceId, String> {
        let (id, _) = self.address(catalog.all())?;
        if catalog.is_ambiguous(id) {
            return Err("Workspace identity is ambiguous".into());
        }
        Ok(id)
    }
    pub(crate) fn target(&self) -> &gitterm_core::workspace_config::WorkspaceTarget {
        &self.target
    }
    pub(crate) fn index(
        &self,
        file: &gitterm_core::workspace_config::WorkspacesFile,
    ) -> Result<usize, String> {
        self.write_address(file).map(|(index, _)| index)
    }
    fn reopen_index(
        &self,
        file: &gitterm_core::workspace_config::WorkspacesFile,
    ) -> Result<usize, String> {
        let Some(uid) = &self.local_uid else {
            return self.index(file);
        };
        let mut matching = file.workspaces.iter().enumerate().filter(|(_, row)| {
            !row.is_legacy_remote()
                && RowKey::from(*row) == (RowKey::WorkspaceUid { uid, host: None })
        });
        let (index, _) = matching
            .next()
            .ok_or("Workspace is no longer in the saved catalog")?;
        if matching.next().is_some() {
            return Err("Workspace identity is ambiguous".into());
        }
        Ok(index)
    }
    pub(crate) fn write_address<'a>(
        &self,
        file: &'a gitterm_core::workspace_config::WorkspacesFile,
    ) -> Result<(usize, Option<&'a str>), String> {
        self.address(file.workspaces.iter().enumerate())
    }
    fn address<'a, T: Copy + Eq>(
        &self,
        rows: impl Iterator<Item = (T, &'a WorkspaceConfig)>,
    ) -> Result<(T, Option<&'a str>), String> {
        let mut rows = rows.filter(|(_, row)| self.matches(row));
        let first = rows
            .next()
            .ok_or("Workspace is no longer in the saved catalog")?;
        let Some(second) = rows.next() else {
            return Ok((first.0, None));
        };
        let mut witnesses = HashMap::new();
        for (id, row) in [first, second].into_iter().chain(rows) {
            for uid in row.tabs.iter().filter_map(|tab| tab.session_uid.as_deref()) {
                if self.witnesses.contains(uid) {
                    insert_unique(&mut witnesses, uid, id);
                }
            }
        }
        let mut unique = witnesses
            .into_iter()
            .filter_map(|(uid, id)| id.map(|id| (id, uid)));
        if let Some((id, uid)) = unique.next()
            && unique.all(|(other, _)| other == id)
        {
            return Ok((id, Some(uid)));
        }
        Err("Workspace identity is ambiguous".into())
    }
}

/// Transaction-time main-tab address, captured from an issued pane binding.
#[derive(Clone)]
pub(crate) struct SavedTabTarget(WorkspaceTabConfig);
impl SavedTabTarget {
    pub(crate) fn of(tab: &WorkspaceTabConfig) -> Self {
        Self(tab.clone())
    }
    pub(crate) fn index(&self, tabs: &[WorkspaceTabConfig]) -> Result<Option<usize>, String> {
        let expected = TabKey::of(&self.0).ok_or("Saved tab identity could not be read")?;
        let mut matches = tabs
            .iter()
            .enumerate()
            .filter(|(_, tab)| TabKey::of(tab).as_ref() == Some(&expected));
        let first = matches.next().map(|(index, _)| index);
        if matches.next().is_some() {
            return Err("Tab identity is ambiguous".into());
        }
        Ok(first)
    }
}

pub(crate) type TabUpdate = (SavedTabTarget, WorkspaceTabConfig);

pub(crate) fn resolve_tab_updates(
    tabs: &[WorkspaceTabConfig],
    mounted: Vec<TabUpdate>,
) -> Result<Vec<(usize, WorkspaceTabConfig)>, String> {
    mounted
        .into_iter()
        .map(|(target, tab)| {
            let index = target
                .index(tabs)?
                .ok_or("Mounted terminal is no longer in the saved inventory")?;
            Ok((index, tab))
        })
        .collect()
}

pub(crate) type WorkspaceAcknowledgement = (u64, gitterm_core::workspace_config::WorkspacesFile);

pub(crate) type LiveCloseReceipt = gitterm_core::desktop_store::Receipt<Option<LiveWorkspaceSaved>>;

pub(crate) struct LiveWorkspaceSaved {
    pub repos: Vec<gitterm_core::workspace_config::RepoConfig>,
    pub workspace: gitterm_core::workspace_config::WorkspaceConfig,
    pub closed: Vec<gitterm_core::workspace_config::WorkspaceConfig>,
    pub transition: Option<SavedWorkspaceTarget>,
    pub order: Option<u64>,
}

impl LiveWorkspaceSaved {
    pub(crate) fn wait(
        receipt: gitterm_core::desktop_store::Receipt<Self>,
    ) -> Result<Self, String> {
        let (order, mut saved) = receipt.wait_ordered()?;
        saved.order = Some(order);
        Ok(saved)
    }

    pub(crate) fn wait_close(receipt: LiveCloseReceipt) -> Result<Option<Self>, String> {
        let (order, saved) = receipt.wait_ordered()?;
        Ok(saved.map(|mut saved| {
            saved.order = Some(order);
            saved
        }))
    }

    pub(crate) fn from_document(
        file: &gitterm_core::workspace_config::WorkspacesFile,
        index: usize,
    ) -> Self {
        let mut workspace = file.workspaces[index].clone();
        workspace.repair_local_tab_directories();
        Self {
            workspace,
            transition: None,
            order: None,
            repos: file.repos.clone(),
            closed: file
                .workspaces
                .iter()
                .filter(|w| !w.active)
                .cloned()
                .map(|mut row| {
                    row.repair_local_tab_directories();
                    row
                })
                .collect(),
        }
    }
}

pub(crate) fn workspace_remote_id(
    workspace: &gitterm_core::workspace_config::WorkspaceConfig,
) -> Option<String> {
    match &workspace.location {
        Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent {
            remote_id,
            ..
        }) => Some(remote_id.clone()),
        _ => None,
    }
}

pub(crate) struct WorkspaceSaveSelection {
    pub key: gitterm_core::park::Key,
    pub workspace_uid: Option<String>,
}

impl WorkspaceSaveSelection {
    fn matches(&self, row: &WorkspaceConfig) -> bool {
        self.key.matches(row)
            && self
                .workspace_uid
                .as_ref()
                .is_none_or(|uid| row.workspace_uid.as_ref() == Some(uid))
    }
}

/// Runs on a background executor; DesktopStore owns the complete document and
/// publishes no candidate on a failed save. UI callers apply effects only on Ok.
#[cfg(test)]
pub(crate) fn save_live_workspace(
    store: &gitterm_core::desktop_store::DesktopStore,
    action: LiveWorkspaceAction,
    active: Option<gitterm_core::park::Key>,
) -> Result<LiveWorkspaceSaved, String> {
    let active = active.map(|key| WorkspaceSaveSelection {
        key,
        workspace_uid: None,
    });
    save_live_workspace_for(store, action, active, None, false, None, None)
}

pub(crate) fn save_live_workspace_for(
    store: &gitterm_core::desktop_store::DesktopStore,
    action: LiveWorkspaceAction,
    active: Option<WorkspaceSaveSelection>,
    bound: Option<SavedWorkspaceTarget>,
    keep_running: bool,
    work_park_claim: Option<String>,
    legacy_folder: Option<PathBuf>,
) -> Result<LiveWorkspaceSaved, String> {
    use gitterm_core::{park, workspace_config::ParkedInfo};
    if store.uses_agent_catalog()
        && let LiveWorkspaceAction::Create { name, start, home } = &action
    {
        use gitterm_core::remote::catalog::Mutation;

        let before = store.committed_workspaces().wait()?;
        let initial_tab = serde_json::to_value(crate::chat::resume::tab(
            Path::new(""),
            crate::sessions::fresh_target().session_uid,
            None,
        ))
        .map_err(|error| format!("Prepare workspace chat: {error}"))?;
        let path = |path: &Path| {
            path.to_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("Workspace path must be UTF-8: {}", path.display()))
        };
        let (order, (receipt, saved)) = store
            .catalog_action(Mutation::CreateWorkspace {
                parent: path(&home.join("Work"))?,
                name: name.clone(),
                color: next_workspace_color(&before),
                repos: start
                    .repos
                    .iter()
                    .map(|repo| path(repo))
                    .collect::<Result<Vec<_>, _>>()?,
                decisions_repo: start.decisions_repo.as_deref().map(path).transpose()?,
                initial_tab: Some(initial_tab),
                claims_new_chats: true,
            })
            .wait_ordered()?;
        let index = saved
            .workspaces
            .iter()
            .position(|row| row.workspace_uid.as_deref() == Some(&receipt.workspace_uid))
            .ok_or("Created workspace is missing from the acknowledged host catalog")?;
        let mut result = LiveWorkspaceSaved::from_document(&saved, index);
        result.order = Some(order);
        return Ok(result);
    }
    #[cfg(test)]
    let fixture_create = legacy_folder.is_none();
    let folder = match (&action, legacy_folder) {
        (LiveWorkspaceAction::Create { .. }, Some(folder)) => Some(folder),
        #[cfg(test)]
        (LiveWorkspaceAction::Create { name, home, .. }, None) => Some(
            gitterm_core::workspace_config::create_work_folder(&home.join("Work"), name).map_err(
                |error| {
                    format!(
                        "cannot create a folder in {}: {error}",
                        home.join("Work").display()
                    )
                },
            )?,
        ),
        #[cfg(not(test))]
        (LiveWorkspaceAction::Create { .. }, None) => {
            return Err("Workspace folder is unavailable".into());
        }
        _ => None,
    };
    #[cfg(test)]
    let created = if fixture_create { folder.clone() } else { None };
    let keep_running = keep_running && store.uses_agent_catalog();
    let agent_catalog = store.uses_agent_catalog();
    let keys = store.repo_keys();
    let local_uid = match &action {
        LiveWorkspaceAction::LocalFolder { session_uid, .. } => Some(session_uid.clone()),
        _ => None,
    };
    let opened_folder = local_uid
        .as_ref()
        .map(|_| -> fn(&(usize, _)) -> usize { |(index, _)| *index });
    let result = LiveWorkspaceSaved::wait(store.transact_workspaces_parking(
        work_park_claim,
        opened_folder,
        move |file| {
            let previous_active = active
                .as_ref()
                .and_then(|selected| {
                    file.workspaces
                        .iter()
                        .filter(|w| w.active)
                        .position(|w| selected.matches(w))
                })
                .unwrap_or(file.active_workspace);
            let returning_at = if let LiveWorkspaceAction::Return { ordinal, .. } = &action {
                Some(*ordinal)
            } else {
                None
            };
            let target = match &action {
                LiveWorkspaceAction::LocalFolder { .. }
                | LiveWorkspaceAction::Create { .. }
                | LiveWorkspaceAction::ChatFolder { .. }
                | LiveWorkspaceAction::RemoteChatFolder { .. } => None,
                LiveWorkspaceAction::Park { key, .. }
                | LiveWorkspaceAction::Resume { key, .. }
                | LiveWorkspaceAction::Done(key)
                | LiveWorkspaceAction::Return { key, .. } => Some(key),
            };
            let prepared = if let Some(bound) = &bound {
                Some(
                    if agent_catalog && matches!(&action, LiveWorkspaceAction::Resume { .. }) {
                        bound.reopen_index(file)?
                    } else {
                        bound.index(file)?
                    },
                )
            } else if let Some(key) = target {
                let mut matching = file
                    .workspaces
                    .iter()
                    .enumerate()
                    .filter(|(_, row)| key.matches(row));
                let first = matching.next().map(|(index, _)| index);
                if matching.next().is_some() {
                    return Err("Workspace identity is ambiguous".into());
                }
                first
            } else {
                None
            };
            let mut transition = None;
            let removed = matches!(
                &action,
                LiveWorkspaceAction::Park { .. }
                    | LiveWorkspaceAction::Resume { .. }
                    | LiveWorkspaceAction::Return { .. }
            );
            let mut result_index = matches!(&action, LiveWorkspaceAction::Done(_))
                .then_some(prepared)
                .flatten();
            let workspace = match action {
                LiveWorkspaceAction::LocalFolder {
                    dir,
                    new_workspace,
                    active,
                    session_uid,
                } => open_local_folder(
                    file,
                    &dir,
                    new_workspace,
                    active.as_ref(),
                    session_uid,
                    &mut transition,
                )?,
                LiveWorkspaceAction::RemoteChatFolder {
                    remote_id,
                    cwd,
                    repo_root,
                    active,
                    running,
                } => {
                    let active = active.and_then(|target| target.index(file).ok());
                    file.open_remote_chat_workspace(
                        &remote_id,
                        &cwd,
                        repo_root.as_deref(),
                        active,
                        &running,
                    )?
                }
                LiveWorkspaceAction::ChatFolder { name, dir } => {
                    new_work_config(&name, &dir, next_workspace_color(file), Default::default())
                }
                LiveWorkspaceAction::Create { name, start, .. } => {
                    let dir = folder.as_ref().expect("created folder");
                    let mut workspace =
                        new_work_config(&name, dir, next_workspace_color(file), start);
                    workspace.tabs.push(crate::chat::resume::tab(
                        dir,
                        crate::sessions::fresh_target().session_uid,
                        None,
                    ));
                    workspace
                }
                LiveWorkspaceAction::Park {
                    key,
                    info,
                    done,
                    tabs,
                    bottom_terminals,
                    active_tab,
                } => {
                    let index = prepared
                        .filter(|&i| file.workspaces[i].active || file.workspaces[i].is_parked())
                        .ok_or_else(|| format!("Workspace {} is no longer open", key.name))?;
                    let mut workspace = park::parked_config(
                        file.workspaces.remove(index),
                        ParkedInfo {
                            note: info.note,
                            parked_at: info.parked_at,
                        },
                    );
                    let mut tabs = tabs;
                    // A provider acknowledgement can reach the serialized owner
                    // after the UI captured its park request. Keep that metadata
                    // and fields this desktop cannot render.
                    for tab in &mut tabs {
                        if tab.session_uid.is_some()
                            && let Some(confirmed) = workspace
                                .tabs
                                .iter()
                                .find(|saved| saved.session_uid == tab.session_uid)
                        {
                            let mut extra = confirmed.extra.clone();
                            extra.extend(tab.extra.clone());
                            tab.extra = extra;
                            if confirmed.chat_session_id.is_some()
                                && (tab.chat_session_id.is_none()
                                    || tab.chat_session_id == confirmed.chat_session_id)
                            {
                                tab.chat_session_id = confirmed.chat_session_id.clone();
                                tab.agent_config = confirmed.agent_config.clone();
                                tab.repo_dir = confirmed.repo_dir.clone();
                            }
                        }
                    }
                    workspace.tabs = tabs;
                    workspace.bottom_terminals = bottom_terminals;
                    workspace.active_tab = active_tab;
                    if done {
                        workspace.done_at = Some(chrono::Utc::now().to_rfc3339());
                    } else if keep_running {
                        workspace.extra.insert("keep_running".into(), true.into());
                    }
                    workspace
                }
                LiveWorkspaceAction::Resume {
                    key,
                    reopen,
                    for_chat,
                    open,
                } => {
                    if let Some(index) = prepared.filter(|&i| {
                        file.workspaces[i].active
                            && !file.workspaces[i].is_legacy_remote()
                            && workspace_remote_id(&file.workspaces[i]).is_none()
                    }) {
                        return Ok((index, None));
                    }
                    if for_chat
                        && let Some(workspace) = prepared
                            .map(|index| &mut file.workspaces[index])
                            .filter(|w| w.done_at.is_some())
                    {
                        workspace.tabs.clear();
                        workspace.bottom_terminals.clear();
                        workspace.active_tab = None;
                    }
                    if reopen
                        && let Some(index) = prepared
                        && !file.workspaces[index].active
                    {
                        file.workspaces[index].done_at = None;
                    }
                    let index = prepared
                        .filter(|&i| file.workspaces[i].is_parked())
                        .ok_or_else(|| format!("Workspace {} is no longer parked", key.name))?;
                    let mut workspace = file.workspaces.remove(index);
                    // Reuse Iced's conversation ownership and active-tab mapping.
                    let state = park::State {
                        open: file
                            .workspaces
                            .iter()
                            .filter(|w| {
                                w.active
                                    || w.extra.contains_key("running_park_id")
                                    || open.iter().any(|key| key.matches(w))
                            })
                            .map(|w| park::OpenWorkspace {
                                target: park::Target {
                                    uid: 0,
                                    tabs: vec![],
                                },
                                key: park::Key {
                                    name: w.name.clone(),
                                    dir: w.dir.clone(),
                                },
                                running: None,
                                remote_id: workspace_remote_id(w),
                                conversations: w
                                    .tabs
                                    .iter()
                                    .filter_map(|t| t.chat_session_id.clone())
                                    .collect(),
                            })
                            .collect(),
                        closed: vec![],
                    };
                    let park::Effect::FilteredRestore {
                        indices,
                        active_tab,
                    } = state.reduce(park::Intent::FilterRestore {
                        remote_id: workspace_remote_id(&workspace),
                        tabs: workspace
                            .tabs
                            .iter()
                            .map(|t| t.session_identity())
                            .collect(),
                        active_tab: workspace.active_tab,
                    })
                    else {
                        unreachable!("filter restore effect")
                    };
                    workspace.tabs = workspace
                        .tabs
                        .into_iter()
                        .enumerate()
                        .filter_map(|(i, t)| indices.contains(&i).then_some(t))
                        .collect();
                    workspace.active_tab = active_tab;
                    if workspace.tabs.is_empty() {
                        workspace
                            .tabs
                            .push(gitterm_core::workspace_config::WorkspaceTabConfig {
                                extra: Default::default(),
                                dir: workspace.dir.clone(),
                                repo_dir: Some(workspace.dir.clone()),
                                startup_command: None,
                                tab_kind: None,
                                agent_config: None,
                                chat_session_id: None,
                                task_id: None,
                                task_session_id: None,
                                worker_shutdown_refused: false,
                                session_uid: None,
                            });
                        workspace.active_tab = Some(0);
                    }
                    for tab in &mut workspace.tabs {
                        if tab.session_uid.is_none() {
                            tab.session_uid = Some(crate::sessions::fresh_target().session_uid);
                        }
                    }
                    workspace.active = true;
                    workspace.parked = None;
                    workspace.done_at = None;
                    workspace
                }
                LiveWorkspaceAction::Return { key, .. } => {
                    let index = prepared
                        .filter(|&i| file.workspaces[i].is_parked())
                        .ok_or_else(|| format!("Workspace {} is no longer parked", key.name))?;
                    let mut workspace = file.workspaces.remove(index);
                    workspace.active = true;
                    workspace.parked = None;
                    workspace
                }
                LiveWorkspaceAction::Done(key) => {
                    let index = prepared
                        .filter(|&i| file.workspaces[i].is_parked())
                        .ok_or_else(|| format!("Workspace {} is no longer parked", key.name))?;
                    file.workspaces[index].done_at = Some(chrono::Utc::now().to_rfc3339());
                    file.workspaces[index].clone()
                }
            };
            // Mirror Iced's open-then-closed full-document order. Running parks are
            // saved closed too; their runtime ownership stays exclusively in Shell.
            let identity = gitterm_core::workspace_config::WorkspaceTarget::of(&workspace);
            if result_index.is_none() && !removed {
                // open_local_folder appends the new UID even to rows with legacy tabs.
                let mut matching = file.workspaces.iter().enumerate().filter(|(_, row)| {
                    identity.matches(row)
                        && row.done_at == workspace.done_at
                        && row.active == workspace.active
                        && local_uid.as_ref().is_none_or(|uid| {
                            row.tabs
                                .iter()
                                .any(|tab| tab.session_uid.as_ref() == Some(uid))
                        })
                });
                result_index = matching.next().map(|(index, _)| index);
                if matching.next().is_some() {
                    return Err("Workspace identity is ambiguous".into());
                }
            }
            let result_index = result_index.unwrap_or_else(|| {
                file.workspaces.push(workspace.clone());
                file.workspaces.len() - 1
            });
            let mut rows: Vec<_> = std::mem::take(&mut file.workspaces)
                .into_iter()
                .enumerate()
                .collect();
            rows.sort_by_key(|(_, row)| {
                (
                    !row.active,
                    local_uid.is_some()
                        && (workspace_remote_id(row).is_some() || row.is_legacy_remote()),
                )
            });
            let mut index = rows
                .iter()
                .position(|(at, _)| *at == result_index)
                .expect("edited row in document");
            file.workspaces = rows.into_iter().map(|(_, row)| row).collect();
            if let Some(ordinal) = returning_at {
                let returned = file.workspaces.remove(index);
                index = ordinal.min(file.workspaces.iter().filter(|w| w.active).count());
                file.workspaces.insert(index, returned);
            }
            if active.is_some() || workspace.active {
                file.active_workspace = file
                    .workspaces
                    .iter()
                    .enumerate()
                    .filter(|(_, row)| row.active)
                    .position(|(at, row)| {
                        active
                            .as_ref()
                            .map_or(at == index, |selected| selected.matches(row))
                    })
                    .unwrap_or_else(|| {
                        previous_active.min(
                            file.workspaces
                                .iter()
                                .filter(|w| w.active)
                                .count()
                                .saturating_sub(1),
                        )
                    });
            }
            file.normalize_repos_with(|dir, location| {
                catalog_repo_key(dir, location, keys.as_deref())
            });
            Ok((index, transition))
        },
        |file, (index, transition)| {
            let mut saved = LiveWorkspaceSaved::from_document(file, index);
            saved.transition = transition;
            saved
        },
    ));
    #[cfg(test)]
    if result.is_err()
        && let Some(created) = created
    {
        cleanup_created_workspace_folder(store, &created);
    }
    result
}

fn next_workspace_color(
    file: &gitterm_core::workspace_config::WorkspacesFile,
) -> gitterm_core::settings::WorkspaceColor {
    use gitterm_core::settings::WorkspaceColor as C;
    let colors = [
        C::Lavender,
        C::Blue,
        C::Green,
        C::Peach,
        C::Pink,
        C::Yellow,
        C::Red,
        C::Teal,
    ];
    let used: Vec<_> = file
        .workspaces
        .iter()
        .filter(|row| row.active)
        .map(|row| row.color)
        .collect();
    colors
        .iter()
        .copied()
        .find(|color| !used.contains(color))
        .unwrap_or(colors[used.len() % colors.len()])
}

#[cfg(test)]
fn cleanup_created_workspace_folder(
    store: &gitterm_core::desktop_store::DesktopStore,
    created: &Path,
) {
    // Another edit may have saved a workspace using the folder before cleanup.
    let snapshot = match store.snapshot().wait() {
        Ok(snapshot) => snapshot,
        Err(error) => {
            eprintln!(
                "Check saved workspace {} before cleanup: {error}",
                created.display()
            );
            return;
        }
    };
    let owns_folder = |file: &gitterm_core::workspace_config::WorkspacesFile| {
        file.workspaces
            .iter()
            .any(|workspace| Path::new(&workspace.dir) == created)
    };
    let committed = matches!(&snapshot.workspaces.loaded, gitterm_core::desktop_store::LoadState::Valid(file) if owns_folder(file));
    // Never remove user files which appeared while the save was in flight.
    if !committed && let Err(error) = std::fs::remove_dir(created) {
        eprintln!("Remove unsaved workspace {}: {error}", created.display());
    }
}

// Iced's FolderSelected/open_local_folder_tab and WorkspaceCreated saved effects.
fn open_local_folder(
    file: &mut gitterm_core::workspace_config::WorkspacesFile,
    dir: &Path,
    new_workspace: bool,
    active: Option<&(
        gitterm_core::workspace_config::WorkspaceTarget,
        Option<String>,
    )>,
    session_uid: String,
    transition: &mut Option<SavedWorkspaceTarget>,
) -> Result<gitterm_core::workspace_config::WorkspaceConfig, String> {
    use gitterm_core::{settings::WorkspaceColor as C, workspace_config::WorkspaceTabConfig};
    // Iced normalizes legacy repo settings before registering open workspaces.
    #[cfg(test)]
    file.normalize_repos();
    let local = |w: &gitterm_core::workspace_config::WorkspaceConfig| {
        matches!(
            w.location,
            None | Some(gitterm_core::remote::config::WorkspaceLocationConfig::Local { .. })
        ) && !w.is_legacy_remote()
    };
    let selected = if new_workspace {
        let mut candidates = file.workspaces.iter().enumerate().filter(|(_, w)| {
            !w.active && local(w) && w.chats.is_empty() && Path::new(&w.dir) == dir
        });
        let first = candidates.next().map(|(index, _)| index);
        if candidates.next().is_some() {
            return Err("Workspace identity is ambiguous".into());
        }
        first
    } else if let Some((target, uid)) = active.filter(|(target, _)| {
        !file
            .workspaces
            .iter()
            .any(|row| row.active && target.matches(row) && !local(row))
    }) {
        let index = target.index_for_session(file, uid.as_deref())?;
        if !local(&file.workspaces[index]) {
            return Err("Workspace changed machine".into());
        }
        Some(index)
    } else {
        let mut selected = None;
        let mut rank = None;
        let mut tied = false;
        for (index, row) in file
            .workspaces
            .iter()
            .enumerate()
            .filter(|(_, row)| local(row) && row.chats.is_empty() && dir.starts_with(&row.dir))
        {
            let candidate = (row.active, Path::new(&row.dir).components().count());
            if rank.is_none_or(|prior| candidate > prior) {
                rank = Some(candidate);
                selected = Some(index);
                tied = false;
            } else if rank == Some(candidate) {
                tied = true;
            }
        }
        if tied {
            return Err("Workspace identity is ambiguous".into());
        }
        selected
    };
    let open_at = selected.filter(|&index| file.workspaces[index].active && !new_workspace);
    let mut workspace = if let Some(index) = selected {
        let mut saved = file.workspaces.remove(index);
        if !new_workspace && !saved.active && saved.done_at.is_none() {
            let state = gitterm_core::park::State {
                open: file
                    .workspaces
                    .iter()
                    .filter(|w| w.active)
                    .map(|w| gitterm_core::park::OpenWorkspace {
                        target: gitterm_core::park::Target {
                            uid: 0,
                            tabs: vec![],
                        },
                        key: gitterm_core::park::Key {
                            name: w.name.clone(),
                            dir: w.dir.clone(),
                        },
                        running: None,
                        remote_id: workspace_remote_id(w),
                        conversations: w
                            .tabs
                            .iter()
                            .filter_map(|tab| tab.chat_session_id.clone())
                            .collect(),
                    })
                    .collect(),
                closed: vec![],
            };
            let gitterm_core::park::Effect::FilteredRestore { indices, .. } =
                state.reduce(gitterm_core::park::Intent::FilterRestore {
                    remote_id: None,
                    tabs: saved
                        .tabs
                        .iter()
                        .map(|tab| tab.session_identity())
                        .collect(),
                    active_tab: saved.active_tab,
                })
            else {
                unreachable!("filter restore effect")
            };
            saved.tabs = saved
                .tabs
                .into_iter()
                .enumerate()
                .filter_map(|(i, tab)| indices.contains(&i).then_some(tab))
                .collect();
        }
        if new_workspace {
            let before = SavedWorkspaceTarget::of(&saved);
            let old_location = saved.location.clone();
            saved.location = Some(
                gitterm_core::remote::config::WorkspaceLocationConfig::Local {
                    root: dir.to_string_lossy().into_owned(),
                },
            );
            if saved.location != old_location {
                *transition = Some(before);
            }
            saved.remote_session = None;
            saved.home = Some(saved.dir.clone());
        }
        if new_workspace || saved.done_at.is_some() {
            saved.tabs.clear();
            saved.bottom_terminals.clear();
        }
        saved.active = true;
        saved.parked = None;
        saved.done_at = None;
        saved
    } else {
        let colors = [
            C::Lavender,
            C::Blue,
            C::Green,
            C::Peach,
            C::Pink,
            C::Yellow,
            C::Red,
            C::Teal,
        ];
        let used: Vec<_> = file
            .workspaces
            .iter()
            .filter(|w| w.active)
            .map(|w| w.color)
            .collect();
        let color = colors
            .iter()
            .copied()
            .find(|c| !used.contains(c))
            .unwrap_or(colors[used.len() % colors.len()]);
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| {
                if new_workspace {
                    "Workspace".into()
                } else {
                    dir.to_string_lossy().into_owned()
                }
            });
        let workspace = new_work_config(&name, dir, color, Default::default());
        #[cfg(test)]
        let workspace = {
            let mut workspace = workspace;
            workspace.run_command = gitterm_core::workspace_config::detect_run_command(dir);
            if let Some(repo) = workspace
                .repo_key(workspace.home_dir())
                .filter(|key| {
                    file.workspaces.iter().any(|w| {
                        w.active
                            && w.repos
                                .iter()
                                .any(|dir| w.repo_key(dir).as_ref() == Some(key))
                    })
                })
                .and_then(|key| file.repo(&key))
            {
                // Iced's RepoRegistry::attach retains the existing shared settings.
                workspace.run_command = repo.run_command.clone();
                workspace.env = gitterm_core::workspace_config::layered_env(
                    &repo.env,
                    &workspace.env_overrides,
                );
            }
            workspace
        };
        workspace
    };
    workspace.tabs.push(WorkspaceTabConfig::from_terminal(
        dir,
        dir,
        new_workspace.then_some("claude"),
        &gitterm_core::session::Target {
            tab_id: 0,
            session_uid,
            task_id: None,
            task_session_id: None,
        },
        None,
        false,
    ));
    workspace.active_tab = Some(workspace.tabs.len() - 1);
    // Existing open workspaces keep their bar position; newly opened ones append.
    let at = open_at.unwrap_or_else(|| file.workspaces.iter().filter(|w| w.active).count());
    file.workspaces.insert(at, workspace.clone());
    Ok(workspace)
}

use gitterm_core::workspace_config::new_work_config;

#[cfg(test)]
mod live_workspace_tests {
    use super::*;
    use gitterm_core::{
        desktop_store::{DesktopStore, LoadState},
        park::{Info, Key},
        workspace_config::WorkspacesFile,
    };
    fn isolated(name: &str, test: impl FnOnce(&Path, &Path)) {
        if std::env::var("GITTERM_WORKSPACE_CONTRACT").as_deref() == Ok(name) {
            let home = PathBuf::from(std::env::var_os("HOME").unwrap());
            let root = PathBuf::from(std::env::var_os("GITTERM_V6_CONFIG_DIR").unwrap());
            assert!(root.is_absolute() && home.is_absolute());
            test(&root, &home);
            return;
        }
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("desktop");
        let home = fixture.path().join("home");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&home).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("workspace_config::live_workspace_tests::{name}"),
                "--nocapture",
            ])
            .env("GITTERM_WORKSPACE_CONTRACT", name)
            .env("HOME", home)
            .env("GITTERM_V6_CONFIG_DIR", root)
            .status()
            .unwrap();
        assert!(status.success());
    }
    #[test]
    fn golive20b_remote_park_resume_done_preserves_machine_and_partitions_conversations() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("workspaces.json");
        let tab = serde_json::json!({"dir":"/remote/project","repo_dir":"/remote/project","tab_kind":"agent","agent_config":{"backend":"claude","model":"opus","permission_mode":"plan","effort":"high"},"chat_session_id":"shared-id","session_uid":"remote-caller","future":"retained"});
        let remote = serde_json::json!({"name":"Remote","abbrev":"R","dir":"/remote/project","color":"blue","location":{"kind":"remote_agent","remote_id":"placeholder","workspace_id":"fixture","root":"/remote/project"},"env":{"PLACEHOLDER":"value"},"future":"keep","tabs":[tab],"active_tab":0});
        let local = serde_json::json!({"name":"Local","abbrev":"L","dir":"/local/project","color":"red","tabs":[{"dir":"/local/project","chat_session_id":"shared-id"}]});
        std::fs::write(
            &path,
            serde_json::to_vec(
                &serde_json::json!({"future":42,"workspaces":[remote,local],"active_workspace":0}),
            )
            .unwrap(),
        )
        .unwrap();
        let key = Key {
            name: "Remote".into(),
            dir: "/remote/project".into(),
        };
        let store = DesktopStore::open(root.path()).unwrap();
        let before: WorkspacesFile =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let parked = save_live_workspace(
            &store,
            LiveWorkspaceAction::Park {
                key: key.clone(),
                info: Info::new("later", "2026-11-20T00:00:00Z".into()),
                done: false,
                tabs: before.workspaces[0].tabs.clone(),
                bottom_terminals: vec![],
                active_tab: Some(0),
            },
            None,
        )
        .unwrap();
        assert!(parked.workspace.is_parked());
        assert_eq!(parked.workspace.location, before.workspaces[0].location);
        assert_eq!(parked.workspace.env, before.workspaces[0].env);
        assert_eq!(parked.workspace.extra, before.workspaces[0].extra);
        drop(store);
        let store = DesktopStore::open(root.path()).unwrap();
        let resumed = save_live_workspace(
            &store,
            LiveWorkspaceAction::Resume {
                key: key.clone(),
                reopen: false,
                for_chat: false,
                open: vec![],
            },
            None,
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&resumed.workspace.tabs).unwrap(),
            serde_json::to_value(&before.workspaces[0].tabs).unwrap(),
            "a local conversation with the same id cannot remove a remote chat"
        );
        save_live_workspace(
            &store,
            LiveWorkspaceAction::Park {
                key: key.clone(),
                info: Info::new("done", "2026-11-20T00:00:00Z".into()),
                done: false,
                tabs: resumed.workspace.tabs,
                bottom_terminals: vec![],
                active_tab: Some(0),
            },
            None,
        )
        .unwrap();
        let done =
            save_live_workspace(&store, LiveWorkspaceAction::Done(key.clone()), None).unwrap();
        assert!(done.workspace.done_at.is_some());
        assert_eq!(done.workspace.location, before.workspaces[0].location);
        let resumed = save_live_workspace(
            &store,
            LiveWorkspaceAction::Resume {
                key,
                reopen: true,
                for_chat: false,
                open: vec![],
            },
            None,
        )
        .unwrap();
        assert!(resumed.workspace.active && resumed.workspace.done_at.is_none());
        assert_eq!(
            serde_json::to_value(&resumed.workspace.tabs).unwrap(),
            serde_json::to_value(&before.workspaces[0].tabs).unwrap()
        );
        let after: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(after["future"], 42);
    }

    fn fixture(root: &Path) -> Key {
        // The original Iced format, before repo normalization and park notes.
        std::fs::write(root.join("workspaces.json"), br#"{"active_workspace":0,"workspaces":[
            {"name":"Open","abbrev":"O","dir":"/fixture/open","color":"blue","tabs":[]},
            {"name":"Old work","abbrev":"OW","dir":"/fixture/old","color":"green","active":false,"chats":["owned"],"tabs":[{"dir":"/fixture/repo","tab_kind":"agent","agent_config":{"backend":"claude","model":"default"},"chat_session_id":"owned"}],"env":{"KEEP":"yes"}}
        ]}"#).unwrap();
        Key {
            name: "Old work".into(),
            dir: "/fixture/old".into(),
        }
    }
    fn document(root: &Path) -> WorkspacesFile {
        serde_json::from_slice(&std::fs::read(root.join("workspaces.json")).unwrap()).unwrap()
    }
    #[test]
    fn old_iced_park_round_trip() {
        isolated("old_iced_park_round_trip", |root, _| {
            let key = fixture(root);
            let store = DesktopStore::open(root).unwrap();
            let old = document(root).workspaces[1].clone();
            let resumed = save_live_workspace(
                &store,
                LiveWorkspaceAction::Resume {
                    key: key.clone(),
                    reopen: false,
                    for_chat: false,
                    open: vec![],
                },
                None,
            )
            .unwrap();
            assert!(resumed.workspace.active);
            assert_eq!(resumed.workspace.env, old.env);
            let resumed_uid = resumed.workspace.tabs[0].session_uid.clone();
            assert!(resumed_uid.as_ref().is_some_and(|uid| !uid.is_empty()));
            // Iced assigns a caller id when an old tab predates that field.
            let mut expected_tabs = old.tabs.clone();
            expected_tabs[0].session_uid = resumed_uid.clone();
            assert_eq!(
                serde_json::to_value(&resumed.workspace.tabs).unwrap(),
                serde_json::to_value(&expected_tabs).unwrap()
            );
            let info = Info::new("  come back here  ", "2026-11-27T20:00:00Z".into());
            let parked = save_live_workspace(
                &store,
                LiveWorkspaceAction::Park {
                    active_tab: resumed.workspace.active_tab,
                    key: key.clone(),
                    info: info.clone(),
                    done: false,
                    bottom_terminals: resumed.workspace.bottom_terminals,
                    tabs: resumed.workspace.tabs,
                },
                None,
            )
            .unwrap();
            assert!(!parked.workspace.active);
            assert_eq!(parked.workspace.parked.unwrap().note, "come back here");
            drop(store);
            let restarted = DesktopStore::open(root).unwrap();
            let done =
                save_live_workspace(&restarted, LiveWorkspaceAction::Done(key.clone()), None)
                    .unwrap();
            assert!(done.workspace.done_at.is_some());
            let reopened = save_live_workspace(
                &restarted,
                LiveWorkspaceAction::Resume {
                    key,
                    reopen: true,
                    for_chat: false,
                    open: vec![],
                },
                None,
            )
            .unwrap();
            assert!(reopened.workspace.active && reopened.workspace.done_at.is_none());
            assert_eq!(reopened.workspace.chats, ["owned"]);
            assert_eq!(reopened.workspace.tabs.len(), 1);
            assert_eq!(reopened.workspace.tabs[0].session_uid, resumed_uid);
        });
    }
    #[test]
    fn cancel_creates_no_folder_or_document() {
        isolated("cancel_creates_no_folder_or_document", |root, home| {
            // Cancel emits no catalog mutation, even after editing the draft.
            let mut sheet = gitterm_core::work::catalog::NewWorkSheet {
                name: "Cancelled work".into(),
                ..Default::default()
            };
            sheet.use_picked_folder(home.join("repo"));
            let store = DesktopStore::open(root).unwrap();
            drop(sheet);
            store.drain().wait().unwrap();
            assert!(!root.join("workspaces.json").exists());
            assert!(!home.join("Work").exists());
        });
    }
    #[test]
    fn stage_a_publishes_retained_rows_from_the_committed_document() {
        isolated(
            "stage_a_publishes_retained_rows_from_the_committed_document",
            |root, _| {
                let key = fixture(root);
                let store = DesktopStore::open(root).unwrap();
                let path = root.join("workspaces.json");
                let mut disk: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                disk["workspaces"]
                    .as_array_mut()
                    .unwrap()
                    .push(serde_json::json!({
                        "name":"Unseen", "abbrev":"U", "dir":"/fixture/unseen", "color":"blue",
                        "active":false, "tabs":[]
                    }));
                disk["repos"] = serde_json::json!([{"dir":"/fixture/unseen","future_repo":true}]);
                std::fs::write(&path, disk.to_string()).unwrap();
                let published =
                    save_live_workspace(&store, LiveWorkspaceAction::Done(key), None).unwrap();
                assert!(
                    document(root)
                        .workspaces
                        .iter()
                        .any(|row| row.name == "Unseen")
                );
                assert!(published.closed.iter().any(|row| row.name == "Unseen"));
                assert!(
                    published
                        .repos
                        .iter()
                        .any(|repo| repo.extra.get("future_repo").is_some())
                );
            },
        );
    }

    #[test]
    fn stage_a_create_timeout_discards_transaction_and_cleans_up_folder() {
        isolated(
            "stage_a_create_timeout_discards_transaction_and_cleans_up_folder",
            |root, home| {
                fixture(root);
                let store = DesktopStore::open(root).unwrap();
                let repo = home.join("repo");
                let lock =
                    gitterm_core::state_lock::StateLock::acquire_named(root, ".workspaces.lock")
                        .unwrap();
                let result = save_live_workspace(
                    &store,
                    LiveWorkspaceAction::Create {
                        name: "Retried work".into(),
                        home: home.into(),
                        start: gitterm_core::work::catalog::WorkStart::new(
                            vec![repo.clone()],
                            Some(repo),
                        )
                        .unwrap(),
                    },
                    None,
                );
                assert!(matches!(result, Err(error) if error.contains("busy")));
                let folder = home.join("Work/retried-work");
                assert!(
                    !folder.exists(),
                    "a failed transaction leaves no workspace folder"
                );
                drop(lock);
                store.drain().wait().unwrap();
                assert!(
                    !document(root)
                        .workspaces
                        .iter()
                        .any(|workspace| Path::new(&workspace.dir) == folder)
                );
            },
        );
    }
    #[test]
    fn failed_save_keeps_old_file_and_owner_snapshot() {
        isolated(
            "failed_save_keeps_old_file_and_owner_snapshot",
            |root, _| {
                use std::os::unix::fs::PermissionsExt;
                let key = fixture(root);
                let bytes = std::fs::read(root.join("workspaces.json")).unwrap();
                let store = DesktopStore::open(root).unwrap();
                std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o555)).unwrap();
                let result = save_live_workspace(
                    &store,
                    LiveWorkspaceAction::Resume {
                        key,
                        reopen: false,
                        for_chat: false,
                        open: vec![],
                    },
                    None,
                );
                std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o755)).unwrap();
                assert!(result.is_err());
                assert_eq!(std::fs::read(root.join("workspaces.json")).unwrap(), bytes);
                let snapshot = store.snapshot().wait().unwrap();
                assert!(!snapshot.workspaces.dirty);
                let LoadState::Valid(file) = snapshot.workspaces.loaded else {
                    panic!("valid")
                };
                assert!(!file.workspaces[1].active);
                store.drain().wait().unwrap();
                assert_eq!(std::fs::read(root.join("workspaces.json")).unwrap(), bytes);
            },
        );
    }
    #[test]
    fn create_plans_root_and_bidirectional_wire_contract() {
        isolated(
            "create_plans_root_and_bidirectional_wire_contract",
            |root, home| {
                fixture(root);
                let store = DesktopStore::open(root).unwrap();
                let repo = home.join("repo");
                let created = save_live_workspace(
                    &store,
                    LiveWorkspaceAction::Create {
                        name: "Cloud migration".into(),
                        home: home.into(),
                        start: gitterm_core::work::catalog::WorkStart::new(
                            vec![repo.clone()],
                            Some(repo.clone()),
                        )
                        .unwrap(),
                    },
                    None,
                )
                .unwrap();
                assert_eq!(
                    created.workspace.dir,
                    home.join("Work/cloud-migration").to_string_lossy()
                );
                assert_eq!(
                    created.workspace.decisions_repo,
                    Some(repo.to_string_lossy().into_owned())
                );
                assert_eq!(created.workspace.repos_added, [repo.to_string_lossy()]);
                let (plans, docs) = gitterm_core::workspace_config::document_roots(Path::new(
                    &created.workspace.dir,
                ));
                assert_eq!(plans, home.join("Work/cloud-migration/.plans"));
                assert_eq!(docs, home.join("Work/cloud-migration/docs"));
                // GPUI reads Iced's shared DTO, and Iced's reader accepts GPUI's write.
                let iced: WorkspacesFile = document(root);
                let gpui = IcedCatalog::read(root).unwrap();
                let saved = gpui
                    .workspaces
                    .iter()
                    .find(|w| w.name == "Cloud migration")
                    .unwrap();
                let from_iced = iced
                    .workspaces
                    .iter()
                    .find(|w| w.name == "Cloud migration")
                    .unwrap();
                assert_eq!(
                    serde_json::to_value(saved).unwrap(),
                    serde_json::to_value(from_iced).unwrap()
                );
                assert_eq!(iced.active_workspace, 1);
                drop(store);
                std::fs::write(
                    root.join("workspaces.json"),
                    serde_json::to_vec_pretty(&iced).unwrap(),
                )
                .unwrap();
                assert_eq!(IcedCatalog::read(root).unwrap().workspaces[1].tabs.len(), 1);
            },
        );
    }
    #[test]
    fn resume_skips_a_chat_open_in_a_running_park() {
        isolated("resume_skips_a_chat_open_in_a_running_park", |root, _| {
            let key = fixture(root);
            let mut file = document(root);
            let tab = file.workspaces[1].tabs[0].clone();
            file.workspaces[0].active = false;
            file.workspaces[0].tabs.push(tab);
            let running = Key {
                name: file.workspaces[0].name.clone(),
                dir: file.workspaces[0].dir.clone(),
            };
            std::fs::write(
                root.join("workspaces.json"),
                serde_json::to_vec(&file).unwrap(),
            )
            .unwrap();
            let store = DesktopStore::open(root).unwrap();
            let restored = save_live_workspace(
                &store,
                LiveWorkspaceAction::Resume {
                    key,
                    reopen: false,
                    for_chat: false,
                    open: vec![running],
                },
                None,
            )
            .unwrap();
            assert_eq!(restored.workspace.chats, ["owned"]);
            assert!(
                restored
                    .workspace
                    .tabs
                    .iter()
                    .all(|tab| tab.chat_session_id.is_none())
            );
            assert_eq!(restored.workspace.tabs.len(), 1); // Iced's default shell after filtering.
        });
    }
    #[test]
    fn ambiguous_legacy_identity_never_changes_the_wrong_workspace() {
        isolated(
            "ambiguous_legacy_identity_never_changes_the_wrong_workspace",
            |root, _| {
                let key = fixture(root);
                let mut file = document(root);
                file.workspaces.push(file.workspaces[1].clone());
                let bytes = serde_json::to_vec(&file).unwrap();
                std::fs::write(root.join("workspaces.json"), &bytes).unwrap();
                let store = DesktopStore::open(root).unwrap();
                assert!(
                    save_live_workspace(
                        &store,
                        LiveWorkspaceAction::Resume {
                            key,
                            reopen: false,
                            for_chat: false,
                            open: vec![]
                        },
                        None
                    )
                    .is_err()
                );
                assert_eq!(std::fs::read(root.join("workspaces.json")).unwrap(), bytes);
                store.drain().wait().unwrap();
                assert_eq!(std::fs::read(root.join("workspaces.json")).unwrap(), bytes);
            },
        );
    }
    #[test]
    fn park_keeps_a_provider_identity_confirmed_after_ui_capture() {
        isolated(
            "park_keeps_a_provider_identity_confirmed_after_ui_capture",
            |root, _| {
                let key = fixture(root);
                let mut file = document(root);
                file.workspaces[1].active = true;
                file.workspaces[1].tabs[0].session_uid = Some("caller".into());
                let mut captured = file.workspaces[1].tabs.clone();
                captured[0].chat_session_id = None;
                std::fs::write(
                    root.join("workspaces.json"),
                    serde_json::to_vec(&file).unwrap(),
                )
                .unwrap();
                let store = DesktopStore::open(root).unwrap();
                let saved = save_live_workspace(
                    &store,
                    LiveWorkspaceAction::Park {
                        key,
                        info: Info::new("note", "2026-11-27T00:00:00Z".into()),
                        done: false,
                        active_tab: Some(0),
                        bottom_terminals: file.workspaces[1].bottom_terminals.clone(),
                        tabs: captured,
                    },
                    None,
                )
                .unwrap();
                assert_eq!(
                    saved.workspace.tabs[0].chat_session_id.as_deref(),
                    Some("owned")
                );
            },
        );
    }
}

#[cfg(test)]
mod review_regressions {
    use super::*;
    use gitterm_core::{
        desktop_store::{DesktopStore, LoadState},
        workspace_config::{RepoEdit, WorkspaceTarget, WorkspacesFile},
    };

    fn fixture(root: &Path) -> WorkspacesFile {
        let file = serde_json::from_value(serde_json::json!({"active_workspace":0,"workspaces":[{
            "name":"Original", "abbrev":"O", "color":"blue", "dir":"/fixture/home", "repos":["/fixture/home"],
            "tabs":[{"dir":"/fixture/home", "session_uid":"saved-shell"}, {"dir":"/fixture/home", "tab_kind":"agent", "chat_session_id":"saved-chat"}]
        }]})).unwrap();
        std::fs::write(
            root.join("workspaces.json"),
            serde_json::to_vec(&file).unwrap(),
        )
        .unwrap();
        file
    }

    #[test]
    fn review_regression_f2_rename_restart_keeps_layout_inventory_and_imported_ids() {
        let root = tempfile::tempdir_in("/private/tmp").unwrap();
        let file = fixture(root.path());
        let desktop = DesktopStore::open(root.path()).unwrap();
        let mut metadata = WorkspaceStore::new(&root.path().join("gpui"));
        metadata.iced = Some(IcedCatalog::from_document(root.path(), file.clone()));
        let saved = &file.workspaces[0];
        let key = metadata.layout_key(saved);
        let layout_hint = crate::layout::imported_tab_layout_id(&key, saved, 0);
        let path = crate::layout::workspace_layout_path(&root.path().join("gpui"), &key);
        let mut layout = crate::layout::LayoutStore::new(path.clone());
        layout.regions.sidebar_width = 421.;
        layout.terminals = Some(vec![crate::layout::TerminalSession {
            id: 777,
            cwd: "/fixture/extra".into(),
            startup_command: None,
            task_id: None,
            task_session_id: None,
            session_uid: None,
            chat_session_id: None,
            bottom: false,
        }]);
        layout.save(&Default::default()).unwrap();
        for name in ["Renamed", "Renamed again"] {
            let (aliases, receipt) = metadata
                .prepare_rename_alias(&metadata.iced.as_ref().unwrap().workspaces[0], name)
                .unwrap()
                .unwrap();
            receipt.blocking_recv().unwrap().unwrap();
            // A concurrent chat metadata save cannot overwrite the alias file.
            metadata.save(&[]).unwrap();
            metadata.identity_aliases = aliases;
            let target = WorkspaceTarget::of(&metadata.iced.as_ref().unwrap().workspaces[0]);
            let name = name.to_string();
            let file = desktop
                .try_edit_workspaces(move |file| file.edit_repo(&target, RepoEdit::Rename(name)))
                .wait()
                .unwrap();
            metadata.iced = Some(IcedCatalog::from_document(root.path(), file));
        }
        let mut restarted = WorkspaceStore::new(&root.path().join("gpui"));
        restarted.load().unwrap();
        let catalog = IcedCatalog::read(root.path()).unwrap();
        let renamed = &catalog.workspaces()[0];
        assert_eq!(restarted.layout_key(renamed), key);
        assert_eq!(
            crate::layout::imported_tab_layout_id(&restarted.layout_key(renamed), renamed, 0),
            layout_hint
        );
        let mut restored = crate::layout::LayoutStore::new(crate::layout::workspace_layout_path(
            &root.path().join("gpui"),
            &restarted.layout_key(renamed),
        ));
        assert_eq!(restored.load_terminals().unwrap().unwrap()[0].id, 777);
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(value["regions"]["sidebar_width"], 421.);
        let wire: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.path().join("workspaces.json")).unwrap())
                .unwrap();
        assert!(wire["workspaces"][0].get("identity_aliases").is_none());
    }

    /// Review fix 3: in Live a rename's alias is kept in the device's
    /// `global` shard, so after a restart the renamed workspace keeps its
    /// layout key: its tab hints, the UIDs of older bottom-terminal rows
    /// (no `session_uid`) and the panes of its saved dock tree.
    #[test]
    fn live_rename_restart_keeps_layout_key_and_pane_hints() {
        use crate::stage4_live::fake::{FakeAgent, live};
        use gitterm_core::stage4_settings::GLOBAL_SHARD;
        use gitterm_core::workspace_config::BottomTerminalConfig;
        use gpui_component::dock::{DockAreaState, PanelInfo, PanelState};
        use std::sync::Arc;
        let root = tempfile::tempdir_in("/private/tmp").unwrap();
        let gpui = root.path().join("gpui");
        std::fs::create_dir_all(&gpui).unwrap();
        let mut file = fixture(root.path());
        file.workspaces[0].workspace_uid = Some("uid-1".into());
        let agent = Arc::new(FakeAgent::default());
        let first = live(agent.clone(), root.path(), &gpui, serde_json::json!({}));
        first.start();
        // The app's GPUI root writer, which keeps nothing past a restart.
        let mut metadata = crate::preview::tests::guarded_store(&gpui);
        metadata.presentation = Some(first.clone());
        metadata.iced = Some(IcedCatalog::from_document(root.path(), file.clone()));
        let mut current = file.workspaces[0].clone();
        let key = metadata.layout_key(&current);
        let hint = crate::layout::imported_tab_layout_id(&key, &current, 0);
        let bottom = BottomTerminalConfig {
            extra: Default::default(),
            dir: "/fixture/home".into(),
        };
        let bottom_uid = crate::terminal_setup::bottom_terminal_uid(&key, 0, &bottom);
        let shard = crate::stage4_live::workspace_shard(&current);
        let pane = format!("session-{hint}");
        let dock = DockAreaState {
            version: Some(1),
            center: PanelState {
                panel_name: crate::pane::PANEL_NAME.into(),
                children: vec![],
                info: PanelInfo::panel(serde_json::json!(pane)),
            },
            ..Default::default()
        };
        crate::layout::LayoutStore::presented(gpui.join("layout.json"), first.clone(), shard)
            .save_async(&dock)
            .unwrap();
        for name in ["Renamed", "Renamed again"] {
            let (aliases, receipt) = metadata
                .prepare_rename_alias(&current, name)
                .unwrap()
                .unwrap();
            receipt.blocking_recv().unwrap().unwrap();
            metadata.identity_aliases = aliases;
            gitterm_core::workspace_config::rename_workspace(&mut current.name, name);
            let mut renamed = file.clone();
            renamed.workspaces[0] = current.clone();
            metadata.iced = Some(IcedCatalog::from_document(root.path(), renamed));
        }
        assert_ne!(iced_layout_key(&current), key);
        // Every change is sent once settled (250 ms).
        let started = std::time::Instant::now();
        while agent.applied.lock().unwrap().is_empty() {
            assert!(started.elapsed() < std::time::Duration::from_secs(10));
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
        let aliases = serde_json::json!(metadata.identity_aliases);
        metadata.guard.as_ref().unwrap().drain().unwrap();
        drop(metadata);
        drop(first);

        // Restart: a new connection reads the agent's presentation.
        let second = live(agent.clone(), root.path(), &gpui, serde_json::json!({}));
        let mut restarted = crate::preview::tests::guarded_store(&gpui);
        restarted.presentation = Some(second.clone());
        restarted.load().unwrap();
        let restarted_key = restarted.layout_key(&current);
        assert_eq!(restarted_key, key);
        assert_eq!(
            crate::layout::imported_tab_layout_id(&restarted_key, &current, 0),
            hint
        );
        assert_eq!(
            crate::terminal_setup::bottom_terminal_uid(&restarted_key, 0, &bottom),
            bottom_uid
        );
        let restored = crate::layout::LayoutStore::presented(
            gpui.join("layout.json"),
            second,
            crate::stage4_live::workspace_shard(&current),
        );
        let saved: serde_json::Value =
            serde_json::from_slice(&restored.saved_document().unwrap().unwrap()).unwrap();
        assert_eq!(saved["center"]["info"]["panel"], serde_json::json!(pane));
        assert_eq!(
            agent.shards.lock().unwrap()[GLOBAL_SHARD].1[IDENTITIES_FIELD],
            aliases
        );
        assert!(!gpui.join("workspace-identities.json").exists());
    }

    #[test]
    fn review_regression_f7_failed_repo_save_retains_acknowledged_identity() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir_in("/private/tmp").unwrap();
        let file = fixture(root.path());
        let before = std::fs::read(root.path().join("workspaces.json")).unwrap();
        let desktop = DesktopStore::open(root.path()).unwrap();
        let target = WorkspaceTarget::of(&file.workspaces[0]);
        let no_op = target.clone();
        desktop
            .try_edit_workspaces(move |file| file.edit_repo(&no_op, RepoEdit::Rename("  ".into())))
            .wait()
            .unwrap();
        assert_eq!(
            std::fs::read(root.path().join("workspaces.json")).unwrap(),
            before
        );
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let result = desktop
            .try_edit_workspaces(move |file| {
                file.edit_repo(&target, RepoEdit::Rename("Unsaved".into()))
            })
            .wait();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(result.is_err());
        let snapshot = desktop.snapshot().wait().unwrap();
        assert!(!snapshot.workspaces.dirty);
        let LoadState::Valid(file) = snapshot.workspaces.loaded else {
            panic!("expected valid acknowledged document")
        };
        assert_eq!(file.workspaces[0].name, "Original");
        assert_eq!(
            IcedCatalog::read(root.path()).unwrap().workspaces[0].name,
            "Original"
        );
        desktop.drain().wait().unwrap();
        assert_eq!(
            std::fs::read(root.path().join("workspaces.json")).unwrap(),
            before
        );
    }

    #[test]
    fn review_regression_f8_chat_repo_joins_are_saved_before_command_edit() {
        let root = tempfile::tempdir_in("/private/tmp").unwrap();
        let mut file = fixture(root.path());
        file.workspaces[0]
            .repos_removed
            .push("/fixture/removed".into());
        std::fs::write(
            root.path().join("workspaces.json"),
            serde_json::to_vec(&file).unwrap(),
        )
        .unwrap();
        let desktop = DesktopStore::open(root.path()).unwrap();
        let target = WorkspaceTarget::of(&file.workspaces[0]);
        let join_target = target.clone();
        let (_, joined) = desktop
            .try_edit_workspaces(move |file| {
                file.join_discovered_repos(
                    &join_target,
                    vec!["/fixture/joined".into(), "/fixture/removed".into()],
                )
            })
            .wait_ordered()
            .unwrap();
        assert!(
            joined.workspaces[0].repos_added.is_empty(),
            "automatic joins are not manual pins"
        );
        assert!(
            !joined.workspaces[0]
                .repos
                .contains(&"/fixture/removed".into())
        );
        assert!(
            IcedCatalog::read(root.path()).unwrap().workspaces[0]
                .repos
                .contains(&"/fixture/joined".into())
        );
        desktop
            .try_edit_workspaces(move |file| {
                file.edit_repo(
                    &target,
                    RepoEdit::RunCommand {
                        dir: "/fixture/joined".into(),
                        draft: "placeholder run".into(),
                    },
                )
            })
            .wait()
            .unwrap();
        let disk = IcedCatalog::read(root.path()).unwrap();
        assert_eq!(
            disk.repos
                .iter()
                .find(|repo| repo.dir == "/fixture/joined")
                .unwrap()
                .run_command
                .as_deref(),
            Some("placeholder run")
        );
    }
}

#[cfg(test)]
mod folder_parity_tests {
    use super::*;
    use gitterm_core::{
        desktop_store::DesktopStore,
        workspace_config::{WorkspaceTarget, WorkspacesFile},
    };

    #[test]
    fn tru274_review_f4_new_workspace_does_not_attach_closed_only_repo_settings() {
        let root = tempfile::tempdir().unwrap();
        git2::Repository::init(root.path()).unwrap();
        let mut closed = new_work_config(
            "Closed",
            root.path(),
            gitterm_core::settings::WorkspaceColor::Blue,
            Default::default(),
        );
        closed.active = false;
        closed.chats.push("placeholder-chat".into());
        closed
            .env
            .insert("PLACEHOLDER".into(), "closed-only".into());
        closed.run_command = Some("fixture-closed-run".into());
        let mut file = WorkspacesFile {
            workspaces: vec![closed],
            ..Default::default()
        };
        file.normalize_repos();
        let opened = open_local_folder(
            &mut file,
            root.path(),
            true,
            None,
            "new-tab".into(),
            &mut None,
        )
        .unwrap();
        assert!(opened.env.is_empty());
        assert_eq!(
            opened.run_command,
            gitterm_core::workspace_config::detect_run_command(root.path())
        );
    }

    #[test]
    fn local_folder_save_finds_workspace_when_existing_tabs_have_no_session_uid() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("workspaces.json");
        let folder = root.path().join("fixture");
        std::fs::create_dir(&folder).unwrap();
        let file: WorkspacesFile = serde_json::from_value(serde_json::json!({
            "active_workspace": 0,
            "workspaces": [{
                "name": "Existing", "abbrev": "EX", "dir": folder, "color": "blue",
                "tabs": [{"dir": folder}], "active_tab": 0
            }]
        }))
        .unwrap();
        assert!(file.workspaces[0].tabs[0].session_uid.is_none());
        std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();
        let active = WorkspaceTarget::of(&file.workspaces[0]);
        let store = DesktopStore::open(root.path()).unwrap();
        let saved = save_live_workspace(
            &store,
            LiveWorkspaceAction::LocalFolder {
                dir: folder,
                new_workspace: false,
                active: Some((active, None)),
                session_uid: "new-folder-tab".into(),
            },
            None,
        )
        .unwrap();
        assert_eq!(saved.workspace.name, "Existing");
        assert_eq!(saved.workspace.tabs.len(), 2);
        assert!(saved.workspace.tabs[0].session_uid.is_none());
        assert_eq!(saved.workspace.active_tab, Some(1));
        assert_eq!(
            saved.workspace.tabs[1].session_uid.as_deref(),
            Some("new-folder-tab")
        );
        let committed: WorkspacesFile =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(committed.workspaces.len(), 1);
        assert_eq!(
            serde_json::to_value(&committed.workspaces[0]).unwrap(),
            serde_json::to_value(&saved.workspace).unwrap()
        );
    }

    #[test]
    fn tru274_folder_from_remote_restores_filters_tabs_and_normalizes_machine_order() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("chosen");
        let child = folder.join("nested");
        std::fs::create_dir_all(&child).unwrap();
        git2::Repository::init(&folder).unwrap();
        let mut expected: WorkspacesFile = serde_json::from_value(serde_json::json!({"active_workspace":0,"workspaces":[
            {"name":"Remote","workspace_uid":"fixture-remote","abbrev":"R","dir":"/srv/fixture","color":"green","location":{"kind":"remote_agent","remote_id":"placeholder","workspace_id":"fixture","root":"/srv/fixture"},"tabs":[]},
            {"name":"Local","workspace_uid":"fixture-local","abbrev":"L","dir":root.path().join("other"),"color":"blue","tabs":[{"dir":root.path(),"tab_kind":"agent","chat_session_id":"already-open"}]},
            {"name":"Closed","workspace_uid":"fixture-closed","abbrev":"CL","dir":folder,"color":"pink","active":false,"parked":{"note":"later","parked_at":"2026-11-29T00:00:00Z"},"env":{"PLACEHOLDER":"retained"},"tabs":[{"dir":folder,"tab_kind":"agent","chat_session_id":"already-open"},{"dir":folder,"session_uid":"retained-terminal"}],"bottom_terminals":[{"dir":folder}]}
        ]})).unwrap();
        expected.normalize_repos();
        std::fs::write(
            root.path().join("workspaces.json"),
            serde_json::to_vec_pretty(&expected).unwrap(),
        )
        .unwrap();
        let active = WorkspaceTarget::of(&expected.workspaces[0]);
        let store = DesktopStore::open(root.path()).unwrap();
        let opened = save_live_workspace(
            &store,
            LiveWorkspaceAction::LocalFolder {
                dir: child.clone(),
                new_workspace: false,
                active: Some((active, None)),
                session_uid: "new-folder-tab".into(),
            },
            None,
        )
        .unwrap();
        assert_eq!(opened.workspace.name, "Closed");
        assert_eq!(opened.workspace.tabs.len(), 2);
        assert_eq!(
            opened.workspace.tabs[0].session_uid.as_deref(),
            Some("retained-terminal")
        );
        assert_eq!(opened.workspace.tabs[1].dir, child.to_string_lossy());
        assert!(opened.workspace.tabs[1].startup_command.is_none());
        assert_eq!(opened.workspace.bottom_terminals.len(), 1);
        assert!(opened.workspace.parked.is_none());
        let mut restored = expected.workspaces.remove(2);
        restored.active = true;
        restored.parked = None;
        restored.active_tab = Some(1);
        restored.tabs.remove(0);
        restored.tabs.push(
            gitterm_core::workspace_config::WorkspaceTabConfig::from_terminal(
                &child,
                &child,
                None,
                &gitterm_core::session::Target {
                    tab_id: 0,
                    session_uid: "new-folder-tab".into(),
                    task_id: None,
                    task_session_id: None,
                },
                None,
                false,
            ),
        );
        expected.workspaces.push(restored);
        expected
            .workspaces
            .sort_by_key(|w| workspace_remote_id(w).is_some());
        expected.active_workspace = 1;
        expected.normalize_repos();
        assert_eq!(
            std::fs::read(root.path().join("workspaces.json")).unwrap(),
            serde_json::to_vec_pretty(&expected).unwrap()
        );
    }
}

#[cfg(test)]
mod w6b_tests {
    #[test]
    fn w6b_bg121_index_load_joins_repos_without_opening_work() {
        use gitterm_core::{
            chat_facts::{ChatFacts, RepoTouch},
            chats::{ChatBackend, ChatIndexEntry},
        };
        let root = tempfile::tempdir_in("/private/tmp").unwrap();
        let home = root.path().join("home");
        let repo = root.path().join("repo");
        let linked = root.path().join("unowned-worktree");
        std::fs::create_dir(&home).unwrap();
        git2::Repository::init(&repo).unwrap();
        let git = |args: &[&str]| {
            let output = gitterm_core::git_status::git_command()
                .current_dir(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        };
        git(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            "fixture",
        ]);
        git(&[
            "worktree",
            "add",
            "-qb",
            "unowned",
            linked.to_str().unwrap(),
        ]);
        std::fs::write(root.path().join("workspaces.json"), serde_json::json!({"active_workspace":0,"workspaces":[{"name":"Placeholder","dir":home,"color":"blue","abbrev":"P","tabs":[],"chats":["placeholder-root"],"repos":[home]}]}).to_string()).unwrap();
        let desktop = gitterm_core::desktop_store::DesktopStore::open(root.path()).unwrap();
        let index = vec![ChatIndexEntry {
            id: "placeholder-root".into(),
            backend: ChatBackend::Claude,
            path: "/placeholder/no-transcript.jsonl".into(),
            cwd: home,
            repo_root: None,
            is_worktree: false,
            branch: None,
            title: "Placeholder".into(),
            latest: None,
            mtime: std::time::SystemTime::now(),
            size: 0,
            dead_cwd: false,
            root_id: None,
            facts: Some(ChatFacts {
                repos_touched: vec![RepoTouch {
                    extra: Default::default(),
                    dir: linked.clone(),
                    edits: 1,
                }],
                ..Default::default()
            }),
        }];
        let tasks = gitterm_core::tasks::TaskStore::empty_read_only();
        let (_, saved) = desktop
            .try_edit_workspaces(move |file| {
                let rows = file
                    .workspaces
                    .iter()
                    .enumerate()
                    .map(|(i, row)| (i, row, false));
                let joins = gitterm_core::workspace_repos::sync_index_repos(rows, &tasks, &index);
                for (i, dirs) in joins {
                    file.join_discovered_repos_at(i, dirs)?;
                }
                Ok(())
            })
            .wait_ordered()
            .unwrap();
        assert!(
            saved.workspaces[0]
                .repos
                .contains(&repo.to_string_lossy().to_string())
        );
        assert!(saved.workspaces[0].repos_added.is_empty());
        assert!(
            !saved.workspaces[0]
                .repos
                .contains(&linked.to_string_lossy().to_string())
        );
    }
}

#[cfg(test)]
mod runtime_identity_tests {
    use super::*;

    #[test]
    fn catalog_ids_keep_the_workspace_and_plain_tab_mounted_across_edits() {
        let mut file: gitterm_core::workspace_config::WorkspacesFile =
            serde_json::from_value(serde_json::json!({"active_workspace":0,"workspaces":[
                {"workspace_uid":"host-row","name":"Before","abbrev":"B","color":"blue","dir":"/fixture/work",
                 "tabs":[{"dir":"/fixture/work","catalog_tab_id":"host-tab"}]}
            ]})).unwrap();
        let path = Path::new("/fixture/config");
        let before = IcedCatalog::from_document(path, file.clone());
        let workspace = before.active.unwrap();
        let tabs = before.tab_ids(workspace).to_vec();
        assert_eq!(before.tab_checkout_name(workspace, tabs[0]), Some("work"));
        file.workspaces[0].name = "After".into();
        file.workspaces[0].tabs[0].dir = "/fixture/work/nested".into();
        let nested =
            IcedCatalog::from_document_after(path, file.clone(), Some(&before), None, None);
        assert_eq!(nested.tab_checkout_name(workspace, tabs[0]), Some("work"));
        file.workspaces[0].tabs[0].dir = "/fixture/work/new-repo/sub".into();
        file.workspaces[0].tabs[0].repo_dir = Some("/fixture/work/new-repo".into());
        let next = IcedCatalog::from_document_after(path, file, Some(&before), None, None);
        assert_eq!(next.active, Some(workspace));
        assert_eq!(next.tab_ids(workspace), tabs);
        assert_eq!(next.get(workspace).unwrap().name, "After");
        assert_eq!(next.tab_checkout_name(workspace, tabs[0]), Some("new-repo"));
    }

    #[test]
    fn tru150_one_unwitnessed_twin_keeps_its_handle_by_elimination() {
        let mut file: gitterm_core::workspace_config::WorkspacesFile =
            serde_json::from_value(serde_json::json!({"active_workspace":0,"workspaces":[
                {"name":"Twin","abbrev":"T","color":"blue","dir":"/fixture/twin","tabs":[]},
                {"name":"Twin","abbrev":"T","color":"green","dir":"/fixture/twin",
                 "tabs":[{"dir":"/fixture/twin","session_uid":"witness"}]}
            ]}))
            .unwrap();
        let path = Path::new("/fixture/config");
        let before = IcedCatalog::from_document(path, file.clone());
        let empty = before.active.unwrap();
        let empty_tab = before.tab_ids(empty).to_vec();
        file.workspaces.swap(0, 1);
        let next = IcedCatalog::from_document_after(path, file, Some(&before), None, None);
        assert!(next.get(empty).unwrap().tabs.is_empty());
        assert_eq!(next.tab_ids(empty), empty_tab);
        assert!(!next.unresolved.contains(&empty));
        assert!(
            next.is_ambiguous(empty),
            "an empty twin has no write address"
        );
    }

    #[test]
    fn duplicate_workspaces_need_agreeing_unique_tab_witnesses() {
        let mut file: gitterm_core::workspace_config::WorkspacesFile = serde_json::from_value(serde_json::json!({
            "active_workspace":0,"workspaces":[
                {"name":"Work","abbrev":"W","color":"blue","dir":"/fixture/work",
                 "tabs":[{"dir":"/fixture/work","session_uid":"a"},{"dir":"/fixture/work","session_uid":"b"}]},
                {"name":"Work","abbrev":"W","color":"green","dir":"/fixture/work",
                 "tabs":[{"dir":"/fixture/work","session_uid":"c"}]}
            ]
        })).unwrap();
        let path = Path::new("/fixture/config");
        let before = IcedCatalog::from_document(path, file.clone());
        let [(first, _), (second, _)] = before.open().collect::<Vec<_>>().try_into().unwrap();
        let target = SavedWorkspaceTarget::of(before.get(first).unwrap());
        let mut repeated = file.clone();
        let shared = repeated.workspaces[0].tabs[0].clone();
        repeated.workspaces[1].tabs.push(shared);
        assert_eq!(target.write_address(&repeated).unwrap(), (0, Some("b")));
        let tabs = before.tab_ids(first).to_vec();
        file.workspaces.swap(0, 1);
        file.workspaces[1].tabs.swap(0, 1);
        let reordered =
            IcedCatalog::from_document_after(path, file.clone(), Some(&before), None, None);
        assert_eq!(
            reordered.open().map(|(id, _)| id).collect::<Vec<_>>(),
            [second, first]
        );
        assert_eq!(reordered.tab_ids(first), [tabs[1], tabs[0]]);
        let moved = file.workspaces[1].tabs.pop().unwrap();
        file.workspaces[0].tabs.push(moved);
        assert_eq!(
            target.index(&file).unwrap_err(),
            "Workspace identity is ambiguous"
        );
        let disputed = IcedCatalog::from_document_after(path, file, Some(&reordered), None, None);
        assert!(disputed.get(first).is_none());
        assert!(disputed.get(second).is_none());
        assert!(disputed.open().all(|(id, _)| disputed.is_ambiguous(id)));
    }
}
