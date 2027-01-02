//! Agent-owned workspace persistence. Clients exchange snapshots and intents
//! with the service and never open the active catalog file.
#[cfg(target_os = "macos")]
pub(super) mod admission;
mod creation;
mod desktop_edits;
pub(super) mod disk;
#[cfg(all(test, target_os = "macos"))]
pub(super) use disk::fixture_disk_stamp;
#[cfg(target_os = "macos")]
pub mod import;
#[cfg(target_os = "macos")]
pub(super) mod managed_folder;
pub(super) mod projection;
mod repo_command;
#[cfg(target_os = "macos")]
pub(super) mod repo_join;
#[cfg(target_os = "macos")]
mod repo_keys;
#[cfg(target_os = "macos")]
pub mod rpc;
mod selection;
mod tabs;
mod workspace_patch;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};

use gitterm_core::remote::catalog::ChangedRow;
pub use gitterm_core::remote::catalog::{CatalogDelta as Delta, SetOpen};
use gitterm_core::{remote::catalog::Mutation, state_lock::StateLock};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

const SCHEMA: u32 = 1;
const QUEUE_CAPACITY: usize = 128;
const INTENT_LIMIT: usize = 512;
const INTENT_LIFETIME: u64 = 7 * 24 * 60 * 60;
const WRITER_LOCK: &str = ".workspace-catalog-writer.lock";

pub use crate::agentd::state_handoff::SourceFile;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Activation {
    pub source: PathBuf,
    pub source_identity: Option<(u64, u64)>,
    pub backup: Option<PathBuf>,
    #[serde(default)]
    pub source_file: Option<SourceFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Snapshot {
    pub catalog_id: String,
    pub revision: u64,
    pub activation: Activation,
    // Use the shared DTO to validate/project this document. Preserve the raw
    // values so opaque fields nested inside older DTOs survive the cutover.
    pub document: Map<String, Value>,
    #[cfg(target_os = "macos")]
    #[serde(skip)]
    pub(crate) row_positions: Arc<BTreeMap<String, Option<usize>>>,
    #[cfg(target_os = "macos")]
    #[serde(skip, default = "unpublished_phone_rows")]
    pub(crate) phone_rows: PhoneRows,
    #[cfg(target_os = "macos")]
    #[serde(skip)]
    pub(crate) listed_chat_owners: Arc<std::collections::HashMap<String, Arc<str>>>,
    #[cfg(target_os = "macos")]
    #[serde(skip, default = "unpublished_task_workspaces")]
    pub(crate) task_workspaces: TaskWorkspaces,
}

#[cfg(target_os = "macos")]
impl Snapshot {
    pub(super) fn listed_chat_owner(&self, id: &str) -> Option<&str> {
        self.listed_chat_owners.get(id).map(AsRef::as_ref)
    }

    fn index_listed_chat_owners(&mut self) {
        let mut owners = std::collections::HashMap::new();
        if let Ok(rows) = &self.phone_rows {
            for row in rows.iter() {
                if let Some(uid) = &row.workspace_uid {
                    let uid = Arc::<str>::from(uid.as_str());
                    for chat in &row.chats {
                        owners.entry(chat.clone()).or_insert_with(|| uid.clone());
                    }
                }
            }
        }
        self.listed_chat_owners = Arc::new(owners);
    }

    pub(crate) fn workspace_row(&self, uid: &str) -> Option<&Value> {
        let position = self.row_positions.get(uid).copied().flatten()?;
        self.document.get("workspaces")?.as_array()?.get(position)
    }

    pub(super) fn task_tab_sessions(&self, workspace: &str) -> impl Iterator<Item = (&str, &str)> {
        self.progress_tab_sessions(workspace)
            .filter_map(|(tab, task)| Some((tab, task?)))
    }

    pub(super) fn progress_tab_sessions(
        &self,
        workspace: &str,
    ) -> impl Iterator<Item = (&str, Option<&str>)> {
        self.workspace_row(workspace)
            .filter(|row| projection::visible(row))
            .and_then(|row| row["tabs"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|tab| {
                Some((
                    tab["session_uid"].as_str()?,
                    tab["task_session_id"].as_str(),
                ))
            })
    }

    pub(crate) fn index_workspace_rows(&mut self) {
        let mut positions = BTreeMap::new();
        if let Some(rows) = self.document.get("workspaces").and_then(Value::as_array) {
            for (position, row) in rows.iter().enumerate() {
                if let Some(uid) = row["workspace_uid"].as_str() {
                    positions
                        .entry(uid.to_owned())
                        .and_modify(|current| *current = None)
                        .or_insert(Some(position));
                }
            }
        }
        self.row_positions = Arc::new(positions);
    }
}

#[cfg(target_os = "macos")]
type TaskWorkspaces = Result<Arc<gitterm_core::workspace_config::WorkspacesFile>>;

#[cfg(target_os = "macos")]
fn unpublished_task_workspaces() -> TaskWorkspaces {
    Err(CatalogError::Inactive)
}

#[cfg(target_os = "macos")]
type PhoneRows = Result<Arc<[gitterm_core::workspace_config::WorkspaceConfig<String>]>>;

#[cfg(target_os = "macos")]
fn unpublished_phone_rows() -> PhoneRows {
    Err(CatalogError::Inactive)
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Receipt {
    pub catalog_id: String,
    pub revision: u64,
    pub workspace_uid: Option<String>,
    pub initial_session_uid: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogError {
    Inactive,
    Busy,
    Offline,
    Target,
    Conflict { revision: u64 },
    Invalid(String),
    Io(String),
    Uncertain(String),
}

type Result<T> = std::result::Result<T, CatalogError>;

impl From<crate::agentd::state_handoff::HandoffError> for CatalogError {
    fn from(error: crate::agentd::state_handoff::HandoffError) -> Self {
        use crate::agentd::state_handoff::HandoffError;
        match error {
            HandoffError::Invalid(message) => Self::Invalid(message),
            HandoffError::Io(message) => Self::Io(message),
            HandoffError::Uncertain(message) => Self::Uncertain(message),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatSessionPatch {
    Set(String),
    Clear,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TabMetadata {
    pub workspace_uid: String,
    pub session_uid: String,
    // These patches never create or move tabs.
    pub chat_session_id: Option<ChatSessionPatch>,
    pub worker_shutdown_refused: Option<bool>,
}

#[derive(Clone, Deserialize, Serialize)]
struct CommittedIntent {
    #[serde(default)]
    committed_at: u64,
    #[serde(alias = "operation", deserialize_with = "read_operation_digest")]
    operation_digest: String,
    receipt: Receipt,
}

fn operation_digest(operation: &Mutation) -> std::result::Result<String, serde_json::Error> {
    let mut operation = serde_json::to_value(operation)?;
    operation.sort_all_objects();
    let digest = ring::digest::digest(&ring::digest::SHA256, &serde_json::to_vec(&operation)?);
    Ok(digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn read_operation_digest<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<String, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StoredOperation {
        Digest(String),
        Legacy(Box<Mutation>),
    }
    match StoredOperation::deserialize(deserializer)? {
        StoredOperation::Digest(digest) => Ok(digest),
        StoredOperation::Legacy(operation) => {
            operation_digest(&operation).map_err(serde::de::Error::custom)
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct Catalog {
    schema: u32,
    snapshot: Snapshot,
    intents: BTreeMap<String, BTreeMap<String, CommittedIntent>>,
    #[serde(default)]
    row_revisions: BTreeMap<String, u64>,
    #[serde(skip)]
    presentation_owned: bool,
}

const PRESENTATION_ROW_FIELDS: &[&str] = &["active_tab", "collapsed_issue_groups"];

fn unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl Catalog {
    #[cfg(any(test, target_os = "macos"))]
    fn imported(activation: Activation, mut document: Map<String, Value>) -> Result<Self> {
        use gitterm_core::workspace_config::WorkspacesFile;
        use std::collections::HashSet;

        let typed =
            serde_json::from_value::<WorkspacesFile<String>>(Value::Object(document.clone()))
                .map_err(|error| {
                    CatalogError::Invalid(format!("decode legacy workspaces: {error}"))
                })?;
        let mut used: HashSet<_> = typed
            .workspaces
            .iter()
            .filter_map(|row| row.workspace_uid.clone())
            .collect();
        let rows = document
            .get_mut("workspaces")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| CatalogError::Invalid("legacy workspaces has no row array".into()))?;
        let mut retained = Vec::with_capacity(rows.len());
        let mut legacy_views = Vec::new();
        let mut active_workspace = typed.active_workspace;
        let mut prior_open = 0;
        let mut retained_open = 0;
        for (mut row, typed_row) in std::mem::take(rows).into_iter().zip(typed.workspaces) {
            let selected = typed_row.active && prior_open == typed.active_workspace;
            if typed_row.active {
                prior_open += 1;
            }
            if selected {
                active_workspace = retained_open;
            }
            use gitterm_core::remote::config::WorkspaceLocationConfig;
            if let Some(WorkspaceLocationConfig::RemoteAgent {
                remote_id,
                workspace_id,
                root,
            }) = typed_row.location
            {
                legacy_views.push(serde_json::json!({
                    "remote_id": remote_id,
                    "workspace_id": workspace_id,
                    "root": root,
                    "name": typed_row.name,
                    "open": typed_row.active,
                    "selected": selected,
                }));
                continue;
            }
            if typed_row.active {
                retained_open += 1;
            }
            if typed_row
                .workspace_uid
                .as_ref()
                .is_none_or(String::is_empty)
            {
                let uid = loop {
                    let uid = uuid::Uuid::new_v4().to_string();
                    if used.insert(uid.clone()) {
                        break uid;
                    }
                };
                row.as_object_mut()
                    .expect("validated workspace row")
                    .insert("workspace_uid".into(), Value::String(uid));
            }
            tabs::assign_ids(row.as_object_mut().expect("validated workspace row"));
            retained.push(row);
        }
        *rows = retained;
        if !legacy_views.is_empty() {
            document.insert(
                "active_workspace".into(),
                serde_json::json!(active_workspace.min(retained_open.saturating_sub(1))),
            );
            document.insert("legacy_host_views".into(), Value::Array(legacy_views));
        }
        if let Some(Value::Array(repos)) = document.get_mut("repos") {
            repos.retain(|repo| repo["location"]["kind"] != "remote_agent");
        }
        let catalog = Self {
            schema: SCHEMA,
            snapshot: Snapshot {
                catalog_id: uuid::Uuid::new_v4().to_string(),
                revision: 1,
                activation,
                document,
                #[cfg(target_os = "macos")]
                row_positions: Arc::default(),
                #[cfg(target_os = "macos")]
                phone_rows: unpublished_phone_rows(),
                #[cfg(target_os = "macos")]
                listed_chat_owners: Arc::default(),
                #[cfg(target_os = "macos")]
                task_workspaces: unpublished_task_workspaces(),
            },
            intents: BTreeMap::new(),
            row_revisions: BTreeMap::new(),
            presentation_owned: false,
        };
        #[cfg(target_os = "macos")]
        let catalog = {
            let mut catalog = catalog;
            catalog.snapshot.index_workspace_rows();
            catalog
        };
        Ok(catalog)
    }

    fn rows(&mut self) -> Result<&mut Vec<Value>> {
        self.snapshot
            .document
            .get_mut("workspaces")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| CatalogError::Invalid("catalog has no workspace row array".into()))
    }

    fn check_revision(&self, expected: u64) -> Result<()> {
        if expected != self.snapshot.revision {
            return Err(CatalogError::Conflict {
                revision: self.snapshot.revision,
            });
        }
        Ok(())
    }

    fn check_row_revision(&self, uid: &str, expected: u64) -> Result<()> {
        let last = self.row_revisions.get(uid).copied().unwrap_or(1);
        if expected < last || expected > self.snapshot.revision {
            return Err(CatalogError::Conflict {
                revision: self.snapshot.revision,
            });
        }
        Ok(())
    }

    fn receipt(&self) -> Receipt {
        Receipt {
            catalog_id: self.snapshot.catalog_id.clone(),
            revision: self.snapshot.revision,
            workspace_uid: None,
            initial_session_uid: None,
        }
    }

    fn delta(
        &mut self,
        changed: BTreeSet<usize>,
        order: Option<Vec<String>>,
        active_workspace: Option<usize>,
        phone_allow_auto_mode: Option<bool>,
        repo: Option<gitterm_core::workspace_config::RepoConfig>,
        owner: Option<gitterm_core::remote::catalog::OwnerCatalogDelta>,
    ) -> Result<Option<Delta>> {
        if changed.is_empty()
            && order.is_none()
            && active_workspace.is_none()
            && phone_allow_auto_mode.is_none()
            && repo.is_none()
            && owner.is_none()
        {
            return Ok(None);
        }
        let from_revision = self.snapshot.revision;
        let revision = from_revision
            .checked_add(1)
            .ok_or_else(|| CatalogError::Invalid("catalog revision overflow".into()))?;
        let presentation_owned = self.presentation_owned;
        let rows = self.rows()?;
        if presentation_owned {
            for index in &changed {
                let fields = rows[*index].as_object_mut().ok_or(CatalogError::Target)?;
                for key in PRESENTATION_ROW_FIELDS {
                    fields.remove(*key);
                }
            }
        }
        let changed_rows = changed
            .into_iter()
            .map(|index| {
                let row = &rows[index];
                Ok(ChangedRow {
                    workspace_uid: row["workspace_uid"]
                        .as_str()
                        .ok_or(CatalogError::Target)?
                        .into(),
                    row: row.clone(),
                })
            })
            .collect::<Result<_>>()?;
        self.snapshot.revision = revision;
        Ok(Some(Delta {
            catalog_id: self.snapshot.catalog_id.clone(),
            from_revision,
            revision,
            rows: changed_rows,
            order,
            removed: vec![],
            active_workspace,
            phone_allow_auto_mode,
            repo,
            owner,
        }))
    }

    fn mutate(
        &mut self,
        owner: &StateLock,
        request: MutationRequest,
        #[cfg(target_os = "macos")] rollback: &mut Option<managed_folder::CreatedFolder>,
    ) -> Result<(Receipt, Option<Delta>, bool)> {
        let MutationRequest {
            catalog_id,
            principal,
            intent,
            expected,
            mut operation,
        } = request;
        if catalog_id.is_some_and(|id| id != self.snapshot.catalog_id) {
            return Err(CatalogError::Target);
        }
        let digest = operation_digest(&operation)
            .map_err(|error| CatalogError::Invalid(format!("encode catalog operation: {error}")))?;
        if let Some(previous) = self
            .intents
            .get(&principal)
            .and_then(|intents| intents.get(&intent))
            .filter(|previous| {
                unix_seconds().saturating_sub(previous.committed_at) <= INTENT_LIFETIME
            })
        {
            return if previous.operation_digest == digest {
                Ok((previous.receipt.clone(), None, false))
            } else {
                Err(CatalogError::Invalid(
                    "catalog intent was reused for a different operation".into(),
                ))
            };
        }
        if self.presentation_owned {
            match &mut operation {
                Mutation::PatchWorkspace { fields, .. } => {
                    for field in PRESENTATION_ROW_FIELDS {
                        fields.remove(*field);
                    }
                }
                Mutation::CommitOwnerEdit(edit) => {
                    edit.active_workspace = None;
                    edit.collapsed_repo_groups = None;
                    for workspace in &mut edit.workspaces {
                        if let Some(row) = workspace.row.as_object_mut() {
                            for field in PRESENTATION_ROW_FIELDS {
                                row.remove(*field);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        let selection = self.selected_row();
        let mut order = None;
        let mut active_workspace = None;
        let mut phone_allow_auto_mode = None;
        let mut repo = None;
        let mut additional_rows = BTreeSet::new();
        let mut owner_delta = None;
        let mut visibility_changed = false;
        let (changed, workspace_uid, initial_session_uid) = match &operation {
            Mutation::SetPhoneAutoMode { enabled } => {
                self.check_revision(expected)?;
                let key = "phone_allow_auto_mode";
                if self.snapshot.document.get(key).and_then(Value::as_bool) != Some(*enabled) {
                    self.snapshot.document.insert(key.into(), (*enabled).into());
                    phone_allow_auto_mode = Some(*enabled);
                }
                (None, None, None)
            }
            Mutation::Reorder { workspace_uids } => {
                self.check_revision(expected)?;
                (order, active_workspace) = self.reorder(workspace_uids)?;
                (None, None, None)
            }
            Mutation::SelectWorkspace { .. } => {
                return Err(CatalogError::Invalid(
                    "selection requires a replaceable patch".into(),
                ));
            }
            Mutation::CommitOwnerEdit(edit) => {
                if edit.order.is_some()
                    || edit.repos.is_some()
                    || edit.collapsed_repo_groups.is_some()
                    || edit.active_workspace.is_some()
                {
                    self.check_revision(expected)?;
                } else {
                    for uid in edit
                        .workspaces
                        .iter()
                        .map(|row| &row.workspace_uid)
                        .chain(&edit.closed)
                    {
                        self.check_row_revision(uid, expected)?;
                    }
                }
                (
                    additional_rows,
                    order,
                    active_workspace,
                    owner_delta,
                    visibility_changed,
                ) = desktop_edits::apply(self, edit)?;
                (None, None, None)
            }
            Mutation::EditRepo {
                workspace_uid,
                edit,
            } => {
                self.check_revision(expected)?;
                (additional_rows, owner_delta) =
                    desktop_edits::edit_repo(self, workspace_uid, edit.clone())?;
                (None, Some(workspace_uid.clone()), None)
            }
            Mutation::MoveTab {
                workspace_uid,
                destination_uid,
                catalog_tab_id,
                before_tab_id,
            } => {
                self.check_row_revision(workspace_uid, expected)?;
                self.check_row_revision(destination_uid, expected)?;
                let rows = self.rows()?;
                let source = unique_index(rows, "workspace_uid", workspace_uid)?;
                let destination = unique_index(rows, "workspace_uid", destination_uid)?;
                let changed = tabs::move_tab(
                    rows,
                    source,
                    destination,
                    catalog_tab_id,
                    before_tab_id.as_deref(),
                )?;
                if changed && source != destination {
                    additional_rows.insert(destination);
                }
                (
                    changed.then_some(source),
                    Some(destination_uid.clone()),
                    None,
                )
            }
            _ if operation.workspace_uid().is_some() => {
                let uid = operation.workspace_uid().expect("workspace mutation");
                if !matches!(
                    operation,
                    Mutation::WakePark { .. } | Mutation::PatchTabFields { .. }
                ) {
                    self.check_row_revision(uid, expected)?;
                }
                let rows = self.rows()?;
                let index = unique_index(rows, "workspace_uid", uid)?;
                let row = rows[index].as_object_mut().ok_or(CatalogError::Target)?;
                let changed = workspace_patch::apply(row, &operation)?;
                if !changed && matches!(operation, Mutation::WakePark { .. }) {
                    return Ok((self.receipt(), None, false));
                }
                let edits_command = match &operation {
                    Mutation::PatchWorkspace { fields, .. } => fields.contains_key("run_command"),
                    Mutation::ImportLegacyTabs { settings, .. } => {
                        settings.contains_key("run_command")
                    }
                    _ => false,
                };
                if edits_command {
                    (repo, additional_rows) =
                        repo_command::update(&mut self.snapshot.document, index)?;
                }
                (changed.then_some(index), Some(uid.to_owned()), None)
            }
            _ => {
                self.check_revision(expected)?;
                let rows = self.rows()?;
                let created = creation::apply(
                    owner,
                    rows,
                    &principal,
                    &intent,
                    &operation,
                    #[cfg(target_os = "macos")]
                    rollback,
                )?;
                (
                    created.changed.then_some(created.row_index),
                    Some(created.workspace_uid),
                    created.initial_session_uid,
                )
            }
        };
        let changed: BTreeSet<_> = changed.into_iter().chain(additional_rows).collect();
        if let Some((selected_row, previous_ordinal)) =
            selection.filter(|_| order.is_none() && active_workspace.is_none() && !changed.is_empty()
                && !matches!(&operation, Mutation::CommitOwnerEdit(edit) if edit.active_workspace.is_some()))
        {
            let rows = self.rows()?;
            let ordinal = open_ordinal(rows, selected_row).unwrap_or_else(|| {
                previous_ordinal.min(
                    rows.iter()
                        .filter(|row| row_is_open(row))
                        .count()
                        .saturating_sub(1),
                )
            });
            active_workspace = self.select(ordinal);
        }
        if visibility_changed && order.is_none() {
            order = Some(workspace_order(self.rows()?)?);
        }
        let delta = self.delta(
            changed,
            order,
            active_workspace,
            phone_allow_auto_mode,
            repo,
            owner_delta,
        )?;
        if let Some(delta) = &delta {
            self.mark_row_revisions(delta);
        }
        let receipt = Receipt {
            workspace_uid,
            initial_session_uid,
            ..self.receipt()
        };
        let now = unix_seconds();
        let intents = self.intents.entry(principal).or_default();
        intents.retain(|_, record| now.saturating_sub(record.committed_at) <= INTENT_LIFETIME);
        if intents.len() >= INTENT_LIMIT {
            let oldest = intents
                .iter()
                .min_by_key(|(_, record)| (record.committed_at, record.receipt.revision))
                .map(|(intent, _)| intent.clone())
                .expect("full intent table");
            intents.remove(&oldest);
        }
        intents.insert(
            intent,
            CommittedIntent {
                committed_at: now,
                operation_digest: digest,
                receipt: receipt.clone(),
            },
        );
        Ok((receipt, delta, true))
    }

    fn mark_row_revisions(&mut self, delta: &Delta) {
        for row in &delta.rows {
            self.row_revisions
                .insert(row.workspace_uid.clone(), delta.revision);
        }
    }

    fn select(&mut self, index: usize) -> Option<usize> {
        if self.presentation_owned {
            return None;
        }
        let position = serde_json::json!(index);
        if self.snapshot.document.get("active_workspace") == Some(&position) {
            return None;
        }
        self.snapshot
            .document
            .insert("active_workspace".into(), position);
        Some(index)
    }

    fn selected_row(&self) -> Option<(usize, usize)> {
        let rows = self.snapshot.document.get("workspaces")?.as_array()?;
        let ordinal = self
            .snapshot
            .document
            .get("active_workspace")?
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())?;
        let mut opened = rows.iter().enumerate().filter(|(_, row)| row_is_open(row));
        opened.nth(ordinal).map(|(index, _)| (index, ordinal))
    }

    fn reorder(&mut self, order: &[String]) -> Result<(Option<Vec<String>>, Option<usize>)> {
        let active = self.selected_row().map(|(index, _)| index);
        let rows = self.rows()?;
        let before = workspace_order(rows)?;
        if order == before {
            return Ok((None, None));
        }
        let expected: BTreeSet<_> = before.iter().collect();
        if expected.len() != before.len()
            || order.len() != expected.len()
            || order.iter().collect::<BTreeSet<_>>() != expected
        {
            return Err(CatalogError::Target);
        }
        let selected = active.and_then(|index| before.get(index)).cloned();
        let mut by_uid: BTreeMap<_, _> = before.into_iter().zip(std::mem::take(rows)).collect();
        rows.extend(
            order
                .iter()
                .map(|uid| by_uid.remove(uid).expect("validated workspace order")),
        );
        let active = selected.and_then(|uid| {
            rows.iter()
                .filter(|row| row_is_open(row))
                .position(|row| row["workspace_uid"] == uid)
        });
        Ok((
            Some(order.to_vec()),
            active.and_then(|ordinal| self.select(ordinal)),
        ))
    }
}

#[cfg(target_os = "macos")]
fn work_park_folder(before: &Value, after: &Value, claims: bool) -> Option<PathBuf> {
    if !row_is_open(before)
        || row_is_open(after)
        || before["dir"] != after["dir"]
        || after["parked"].is_null() && after["done_at"].is_null()
    {
        return None;
    }
    let row: gitterm_core::workspace_config::WorkspaceConfig<String> =
        serde_json::from_value(after.clone()).ok()?;
    if row.is_legacy_remote()
        || matches!(
            row.location,
            Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent { .. })
        )
        || !gitterm_core::work::catalog::is_work(&row.chats, claims)
    {
        return None;
    }
    Some(PathBuf::from(row.dir))
}

fn row_is_open(row: &Value) -> bool {
    row["active"].as_bool().unwrap_or(true)
}

// The legacy presentation field counts open rows, including when closed rows
// are interleaved in the document.
fn open_ordinal(rows: &[Value], index: usize) -> Option<usize> {
    row_is_open(rows.get(index)?)
        .then(|| rows[..index].iter().filter(|row| row_is_open(row)).count())
}

fn workspace_order(rows: &[Value]) -> Result<Vec<String>> {
    rows.iter()
        .map(|row| {
            row["workspace_uid"]
                .as_str()
                .map(str::to_owned)
                .ok_or(CatalogError::Target)
        })
        .collect()
}

fn unique_index(rows: &[Value], field: &str, id: &str) -> Result<usize> {
    if id.is_empty() {
        return Err(CatalogError::Target);
    }
    let mut matches = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.get(field).and_then(Value::as_str) == Some(id));
    let index = matches.next().ok_or(CatalogError::Target)?.0;
    if matches.next().is_some() {
        return Err(CatalogError::Target);
    }
    Ok(index)
}

struct MetadataRequest {
    patch: TabMetadata,
    reply: oneshot::Sender<Result<Receipt>>,
}

#[derive(Clone)]
struct MutationRequest {
    catalog_id: Option<String>,
    principal: String,
    intent: String,
    expected: u64,
    operation: Mutation,
}

type MutationOutcome = (Receipt, Option<Arc<Delta>>);

enum Command {
    Mutate {
        request: MutationRequest,
        reply: oneshot::Sender<Result<MutationOutcome>>,
    },
    #[cfg(target_os = "macos")]
    Activate {
        paths: std::sync::Arc<import::ImportPaths>,
        options: crate::iced_retirement::CatalogDrain,
        replace_catalog_id: Option<String>,
        reply: oneshot::Sender<Result<Snapshot>>,
    },
    TabMetadata(MetadataRequest),
    #[cfg(target_os = "macos")]
    JoinIndexRepos(repo_join::Request),
    Selection(selection::Request),
    #[cfg(target_os = "macos")]
    RetirePresentation(oneshot::Sender<Result<()>>),
}

#[cfg(target_os = "macos")]
type WorkHost = Arc<std::sync::RwLock<std::sync::Weak<super::stage4::host::Stage4Host>>>;

#[cfg(target_os = "macos")]
type TaskProgress = Arc<std::sync::OnceLock<std::sync::Weak<super::task_host::progress::Inbox>>>;

#[derive(Clone)]
pub struct CatalogWriter {
    queue: mpsc::Sender<Command>,
    deltas: broadcast::Sender<Arc<Delta>>,
    published: watch::Receiver<Result<Arc<Snapshot>>>,
    #[cfg(target_os = "macos")]
    work_host: WorkHost,
    #[cfg(target_os = "macos")]
    task_progress: TaskProgress,
    #[cfg(target_os = "macos")]
    work_inputs: repo_join::Inputs,
}

impl CatalogWriter {
    pub async fn start(root: PathBuf) -> Result<Self> {
        let (queue, receiver) = mpsc::channel(QUEUE_CAPACITY);
        let (deltas, _) = broadcast::channel(QUEUE_CAPACITY);
        let (started, ready) = oneshot::channel();
        let (publish, published) = watch::channel(Err(CatalogError::Inactive));
        let publications = deltas.clone();
        #[cfg(target_os = "macos")]
        let work_host = WorkHost::default();
        #[cfg(target_os = "macos")]
        let work_writer = work_host.clone();
        #[cfg(target_os = "macos")]
        let task_progress = TaskProgress::default();
        #[cfg(target_os = "macos")]
        let progress_writer = task_progress.clone();
        #[cfg(target_os = "macos")]
        let work_inputs = repo_join::Inputs::default();
        #[cfg(target_os = "macos")]
        let writer_inputs = work_inputs.clone();
        std::thread::Builder::new()
            .name("workspace-catalog".into())
            .spawn(move || {
                let result = StateLock::acquire_named_in_existing_root(&root, WRITER_LOCK)
                    .map_err(disk::lock_error);
                match result {
                    Ok(lock) => {
                        let state = WriterState::load(&lock, publish, &publications);
                        #[cfg(target_os = "macos")]
                        let state = WriterState {
                            work_host: work_writer,
                            task_progress: progress_writer,
                            work_inputs: writer_inputs,
                            ..state
                        };
                        #[cfg(target_os = "macos")]
                        state.work_inputs.changed(
                            None,
                            state.published.borrow().as_deref().ok(),
                            None,
                        );
                        if started.send(Ok(())).is_ok() {
                            run(&lock, receiver, publications, state);
                        }
                    }
                    Err(error) => {
                        let _ = started.send(Err(error));
                    }
                }
            })
            .map_err(|error| CatalogError::Io(format!("start catalog writer: {error}")))?;
        ready.await.map_err(|_| CatalogError::Offline)??;
        Ok(Self {
            queue,
            deltas,
            published,
            #[cfg(target_os = "macos")]
            work_host,
            #[cfg(target_os = "macos")]
            task_progress,
            #[cfg(target_os = "macos")]
            work_inputs,
        })
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn install_work_host(&self, host: &Arc<super::stage4::host::Stage4Host>) {
        *self.work_host.write().expect("Work host slot") = Arc::downgrade(host);
    }

    #[cfg(target_os = "macos")]
    pub(super) fn install_task_progress(&self, inbox: &Arc<super::task_host::progress::Inbox>) {
        assert!(
            self.task_progress.set(Arc::downgrade(inbox)).is_ok(),
            "catalog task progress already installed"
        );
        inbox.catalog_changed(|| self.snapshot().ok(), None);
    }

    /// Subscribe before fetching the snapshot, ignore already observed
    /// revisions, and fetch a fresh snapshot after a reported gap.
    pub fn subscribe(&self) -> broadcast::Receiver<Arc<Delta>> {
        self.deltas.subscribe()
    }

    pub fn snapshot(&self) -> Result<Arc<Snapshot>> {
        self.published.borrow().clone()
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(super) fn with_snapshot_fixture(&self) -> (Self, watch::Sender<Result<Arc<Snapshot>>>) {
        let (published, receiver) = watch::channel(self.snapshot());
        let mut writer = self.clone();
        writer.published = receiver;
        (writer, published)
    }

    #[cfg(test)]
    async fn set_open(
        &self,
        principal: String,
        intent: String,
        expected: u64,
        operation: SetOpen,
    ) -> Result<Receipt> {
        self.mutate(
            None,
            principal,
            intent,
            expected,
            Mutation::SetOpen(operation),
        )
        .await
    }

    pub async fn mutate(
        &self,
        catalog_id: Option<String>,
        principal: String,
        intent: String,
        expected: u64,
        operation: Mutation,
    ) -> Result<Receipt> {
        self.mutate_with_delta(catalog_id, principal, intent, expected, operation)
            .await
            .map(|(receipt, _)| receipt)
    }

    pub(super) async fn mutate_with_delta(
        &self,
        catalog_id: Option<String>,
        principal: String,
        intent: String,
        expected: u64,
        operation: Mutation,
    ) -> Result<MutationOutcome> {
        if let Mutation::SelectWorkspace {
            workspace_uid,
            active_tab,
            collapsed_issue_groups,
        } = operation
        {
            return self
                .request(|reply| {
                    Command::Selection(selection::Request {
                        catalog_id,
                        workspace_uid,
                        active_tab,
                        collapsed_issue_groups,
                        reply,
                    })
                })
                .await;
        }
        if principal.is_empty() || intent.is_empty() {
            return Err(CatalogError::Invalid(
                "catalog intent requires principal and ID".into(),
            ));
        }
        self.request(|reply| Command::Mutate {
            request: MutationRequest {
                catalog_id,
                principal,
                intent,
                expected,
                operation,
            },
            reply,
        })
        .await
    }

    #[cfg(target_os = "macos")]
    pub async fn activate(
        &self,
        paths: std::sync::Arc<import::ImportPaths>,
        options: crate::iced_retirement::CatalogDrain,
        replace_catalog_id: Option<String>,
    ) -> Result<Snapshot> {
        self.request(|reply| Command::Activate {
            paths,
            options,
            replace_catalog_id,
            reply,
        })
        .await
    }

    pub async fn patch_tab(&self, patch: TabMetadata) -> Result<Receipt> {
        self.request(|reply| Command::TabMetadata(MetadataRequest { patch, reply }))
            .await
    }

    #[cfg(target_os = "macos")]
    pub(crate) async fn retire_presentation(&self) -> Result<()> {
        self.request(Command::RetirePresentation).await
    }

    #[cfg(target_os = "macos")]
    pub(super) fn wake_parked_session(
        &self,
        workspace_uid: &str,
        session_uid: &str,
        reason: gitterm_core::park::WakeReason,
        attention: Option<Arc<super::attention_service::AttentionHub>>,
    ) {
        let Ok(snapshot) = self.snapshot() else {
            return;
        };
        let Some(park_id) = snapshot
            .workspace_row(workspace_uid)
            .and_then(Value::as_object)
            .and_then(|row| workspace_patch::running_park(row, session_uid))
        else {
            return;
        };
        let request = MutationRequest {
            catalog_id: Some(snapshot.catalog_id.clone()),
            principal: "agent-running-park".into(),
            intent: uuid::Uuid::new_v4().to_string(),
            expected: snapshot.revision,
            operation: Mutation::WakePark {
                workspace_uid: workspace_uid.into(),
                park_id: park_id.into(),
                session_uid: session_uid.into(),
                reason,
            },
        };
        let queue = self.queue.clone();
        let workspace_uid = workspace_uid.to_owned();
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            eprintln!("[workspace catalog] cannot wake {workspace_uid}: agent runtime unavailable");
            return;
        };
        runtime.spawn(async move {
            let queue = &queue;
            let wake = |request| async move {
                let (reply, result) = oneshot::channel();
                queue
                    .send(Command::Mutate { request, reply })
                    .await
                    .map_err(|_| CatalogError::Offline)?;
                result.await.map_err(|_| CatalogError::Offline)?
            };
            let result = match wake(request.clone()).await {
                Err(CatalogError::Busy | CatalogError::Uncertain(_)) => wake(request).await,
                result => result,
            };
            match result {
                Ok((_, Some(_))) => {
                    if let Some(attention) = attention {
                        attention.parked_return(&workspace_uid, reason);
                    }
                }
                Ok((_, None)) => {}
                Err(error) => eprintln!("[workspace catalog] cannot wake running park: {error:?}"),
            }
        });
    }

    async fn request<T>(
        &self,
        command: impl FnOnce(oneshot::Sender<Result<T>>) -> Command,
    ) -> Result<T> {
        let (reply, result) = oneshot::channel();
        self.queue
            .try_send(command(reply))
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => CatalogError::Busy,
                mpsc::error::TrySendError::Closed(_) => CatalogError::Offline,
            })?;
        result.await.map_err(|_| CatalogError::Offline)?
    }
}

#[derive(Default)]
struct Publication {
    delta: Option<Arc<Delta>>,
    #[cfg(target_os = "macos")]
    claim: Option<(repo_join::Claim, Receipt)>,
}

struct WriterState {
    catalog: Result<Catalog>,
    published: watch::Sender<Result<Arc<Snapshot>>>,
    pending_publication: Option<Publication>,
    #[cfg(target_os = "macos")]
    recover_activation: bool,
    #[cfg(target_os = "macos")]
    work_host: WorkHost,
    #[cfg(target_os = "macos")]
    task_progress: TaskProgress,
    #[cfg(target_os = "macos")]
    pending_work_parks: Vec<PathBuf>,
    #[cfg(target_os = "macos")]
    work_inputs: repo_join::Inputs,
}

impl WriterState {
    fn load(
        lock: &StateLock,
        published: watch::Sender<Result<Arc<Snapshot>>>,
        deltas: &broadcast::Sender<Arc<Delta>>,
    ) -> Self {
        #[allow(unused_mut)]
        let mut state = Self {
            catalog: disk::load(lock),
            published,
            pending_publication: None,
            #[cfg(target_os = "macos")]
            recover_activation: false,
            #[cfg(target_os = "macos")]
            work_host: WorkHost::default(),
            #[cfg(target_os = "macos")]
            task_progress: TaskProgress::default(),
            #[cfg(target_os = "macos")]
            pending_work_parks: Vec::new(),
            #[cfg(target_os = "macos")]
            work_inputs: repo_join::Inputs::default(),
        };
        #[cfg(target_os = "macos")]
        if let Err(error) = state.restore_presentation_floor(lock, deltas) {
            eprintln!("[workspace catalog] retire frozen presentation fields: {error:?}");
        }
        #[cfg(not(target_os = "macos"))]
        let _ = deltas;
        state.publish_snapshot(&Publication::default());
        state
    }

    #[cfg(target_os = "macos")]
    fn restore_presentation_floor(
        &mut self,
        lock: &StateLock,
        deltas: &broadcast::Sender<Arc<Delta>>,
    ) -> Result<()> {
        use super::stage4::receipt::{self, ReceiptState};
        if self.catalog.is_ok()
            && receipt::load(lock, gitterm_core::stage4::HANDOFF_PRESENTATION)?
                .is_some_and(|receipt| receipt.state == ReceiptState::Active)
        {
            disk::with_document_lock(lock, || self.retire_presentation(lock, deltas))?;
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn retire_presentation(
        &mut self,
        lock: &StateLock,
        deltas: &broadcast::Sender<Arc<Delta>>,
    ) -> Result<()> {
        self.finish_pending(lock, deltas)?;
        let catalog = self.catalog.as_mut().map_err(|error| error.clone())?;
        if catalog.presentation_owned {
            return Ok(());
        }
        let mut next = catalog.clone();
        next.presentation_owned = true;
        let active = next.snapshot.document.remove("active_workspace").is_some();
        let groups = next
            .snapshot
            .document
            .remove("collapsed_repo_groups")
            .is_some();
        let changed: BTreeSet<_> = next
            .rows()?
            .iter()
            .enumerate()
            .filter(|(_, row)| {
                PRESENTATION_ROW_FIELDS
                    .iter()
                    .any(|field| row.get(*field).is_some())
            })
            .map(|(index, _)| index)
            .collect();
        if !active && !groups && changed.is_empty() {
            catalog.presentation_owned = true;
            return Ok(());
        }
        let order = (active || groups)
            .then(|| workspace_order(next.rows()?))
            .transpose()?;
        let delta = next
            .delta(changed, order, None, None, None, None)?
            .map(Arc::new);
        if let Some(delta) = &delta {
            next.mark_row_revisions(delta);
        }
        self.commit(lock, deltas, next, delta)
    }

    fn publish_snapshot(&mut self, publication: &Publication) {
        #[cfg(not(target_os = "macos"))]
        let _ = publication;
        #[cfg(target_os = "macos")]
        let delta = publication.delta.as_deref();
        let prior = self.published.send_replace(
            self.catalog
                .as_ref()
                .map(|catalog| {
                    #[cfg(target_os = "macos")]
                    {
                        let mut snapshot = catalog.snapshot.clone();
                        let prior = self.published.borrow();
                        let reuse = prior.as_ref().ok().zip(delta).filter(|(prior, change)| {
                            prior.catalog_id == snapshot.catalog_id
                                && change.order.is_none()
                                && change.removed.is_empty()
                                && change
                                    .rows
                                    .iter()
                                    .all(|row| prior.row_positions.contains_key(&row.workspace_uid))
                        });
                        if let Some((prior, _)) = reuse {
                            snapshot.row_positions = prior.row_positions.clone();
                        } else {
                            snapshot.index_workspace_rows();
                        }
                        snapshot.phone_rows = admission::owned_rows(&snapshot).map(Arc::from);
                        // Index the same immutable catalog revision that supplies
                        // ACP tabs and checkout grants. Request cost stays independent
                        // of the size of saved conversation lists.
                        if let Some((prior, _)) = reuse.filter(|(prior, change)| {
                            prior.phone_rows.is_ok()
                                && snapshot.phone_rows.is_ok()
                                && change.rows.iter().all(|changed| {
                                    prior
                                        .workspace_row(&changed.workspace_uid)
                                        .is_some_and(|old| {
                                            ["chats", "location", "remote_session"]
                                                .iter()
                                                .all(|key| old.get(*key) == changed.row.get(*key))
                                        })
                                })
                        }) {
                            snapshot.listed_chat_owners = prior.listed_chat_owners.clone();
                        } else {
                            snapshot.index_listed_chat_owners();
                        }
                        snapshot.task_workspaces =
                            admission::task_workspaces(&snapshot).map(Arc::new);
                        Arc::new(snapshot)
                    }
                    #[cfg(not(target_os = "macos"))]
                    Arc::new(catalog.snapshot.clone())
                })
                .map_err(Clone::clone),
        );
        #[cfg(not(target_os = "macos"))]
        let _ = prior;
        #[cfg(target_os = "macos")]
        {
            let next = self.published.borrow();
            let prior = prior.as_ref().ok().map(Arc::as_ref);
            let next = next.as_ref().ok().map(Arc::as_ref);
            self.work_inputs.changed(prior, next, delta);
            if repo_join::catalog_change_affects_work(prior, next, delta) {
                self.work_inputs.catalog.send_replace(());
            }
        }
        #[cfg(target_os = "macos")]
        if let Some(progress) = self.task_progress.get().and_then(std::sync::Weak::upgrade) {
            progress.catalog_changed(|| self.published.borrow().as_ref().ok().cloned(), delta);
        }
    }

    fn finish_pending(
        &mut self,
        lock: &StateLock,
        deltas: &broadcast::Sender<Arc<Delta>>,
    ) -> Result<()> {
        if self.pending_publication.is_some() {
            disk::sync_root(lock)?;
            let publication = self
                .pending_publication
                .take()
                .expect("pending publication");
            self.finish_publication(deltas, publication);
            #[cfg(target_os = "macos")]
            {
                let parked = std::mem::take(&mut self.pending_work_parks);
                self.request_work_commits(parked);
            }
        }
        #[cfg(target_os = "macos")]
        if self.recover_activation {
            disk::sync_root(lock)?;
            self.recover_activation = false;
            self.install_activation(disk::load(lock), deltas);
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn activate(
        &mut self,
        lock: &StateLock,
        deltas: &broadcast::Sender<Arc<Delta>>,
        paths: &import::ImportPaths,
        options: &crate::iced_retirement::CatalogDrain,
        replace_catalog_id: Option<&str>,
        cancelled: impl Fn() -> bool,
    ) -> Result<Snapshot> {
        self.finish_pending(lock, deltas)?;
        if let Ok(catalog) = &self.catalog {
            if catalog.snapshot.activation.source != paths.source {
                return Err(CatalogError::Invalid(
                    "catalog already activated for a different source".into(),
                ));
            }
            if replace_catalog_id.is_none() {
                return Ok(catalog.snapshot.clone());
            }
        }
        let result =
            import::activate_on_writer(paths, lock, options, replace_catalog_id, |_, _, _, _| {
                if cancelled() {
                    std::ops::ControlFlow::Break(())
                } else {
                    std::ops::ControlFlow::Continue(())
                }
            });
        self.recover_activation = matches!(result, Err(CatalogError::Uncertain(_)));
        let catalog = result?;
        let snapshot = catalog.snapshot.clone();
        self.install_activation(Ok(catalog), deltas);
        self.restore_presentation_floor(lock, deltas)?;
        Ok(snapshot)
    }

    #[cfg(target_os = "macos")]
    fn install_activation(
        &mut self,
        catalog: Result<Catalog>,
        deltas: &broadcast::Sender<Arc<Delta>>,
    ) {
        let reset = catalog.as_ref().ok().and_then(|next| {
            let prior = self.catalog.as_ref().ok();
            prior
                .is_none_or(|prior| prior.snapshot.catalog_id != next.snapshot.catalog_id)
                .then(|| Delta {
                    catalog_id: next.snapshot.catalog_id.clone(),
                    from_revision: prior.map_or(0, |prior| prior.snapshot.revision),
                    revision: next.snapshot.revision,
                    rows: vec![],
                    removed: vec![],
                    order: None,
                    active_workspace: None,
                    phone_allow_auto_mode: None,
                    repo: None,
                    owner: None,
                })
        });
        self.catalog = catalog;
        self.publish_snapshot(&Publication::default());
        publish(deltas, reset.map(Arc::new));
    }

    fn mutate(
        &mut self,
        lock: &StateLock,
        deltas: &broadcast::Sender<Arc<Delta>>,
        request: MutationRequest,
    ) -> Result<MutationOutcome> {
        self.finish_pending(lock, deltas)?;
        let mut catalog = self.catalog.as_ref().map_err(Clone::clone)?.clone();
        #[cfg(target_os = "macos")]
        let park = request.principal == "local-owner"
            && matches!(
                request.operation,
                Mutation::ParkWorkspace { .. } | Mutation::CommitOwnerEdit(_)
            );
        #[cfg(target_os = "macos")]
        let work_park_claim = match &request.operation {
            Mutation::CommitOwnerEdit(edit) if park => edit.work_park_claim.clone(),
            _ => None,
        };
        #[cfg(target_os = "macos")]
        let claim = repo_join::Claim::from_edit(&request.principal, &request.operation);
        #[cfg(target_os = "macos")]
        let mut rollback = None;
        let result = (|| {
            let (receipt, delta, write) = catalog.mutate(
                lock,
                request,
                #[cfg(target_os = "macos")]
                &mut rollback,
            )?;
            let delta = delta.map(Arc::new);
            if write {
                #[cfg(target_os = "macos")]
                let parked = if park {
                    let before = self.published.borrow();
                    delta
                        .iter()
                        .flat_map(|delta| &delta.rows)
                        .filter_map(|row| {
                            work_park_folder(
                                before.as_ref().ok()?.workspace_row(&row.workspace_uid)?,
                                &row.row,
                                work_park_claim.as_deref() == Some(row.workspace_uid.as_str()),
                            )
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                let publication = Publication {
                    delta: delta.clone(),
                    #[cfg(target_os = "macos")]
                    claim: claim.map(|claim| (claim, receipt.clone())),
                };
                let committed = self.commit_publication(lock, deltas, catalog, publication);
                #[cfg(target_os = "macos")]
                match &committed {
                    Ok(()) => self.request_work_commits(parked),
                    Err(CatalogError::Uncertain(_)) => self.pending_work_parks = parked,
                    Err(_) => {}
                }
                committed?;
            }
            Ok((receipt, delta))
        })();
        #[cfg(target_os = "macos")]
        if matches!(&result, Err(error) if !matches!(error, CatalogError::Uncertain(_))) {
            if let Some(folder) = rollback {
                // Use only the committed catalog. If its rows cannot be proven,
                // leave the directory for the owner rather than deleting it.
                if let Ok(rows) = self
                    .catalog
                    .as_ref()
                    .map_err(Clone::clone)
                    .and_then(|catalog| catalog.snapshot.phone_rows.as_ref().map_err(Clone::clone))
                {
                    if let Err(error) =
                        folder.rollback(|path| managed_folder::saved_rows_use(rows, path))
                    {
                        eprintln!("[catalog] remove unsaved workspace folder: {error}");
                    }
                }
            }
        }
        result
    }

    #[cfg(target_os = "macos")]
    fn request_work_commits(&self, parked: Vec<PathBuf>) {
        if parked.is_empty() {
            return;
        }
        let host = self.work_host.read().expect("Work host slot").upgrade();
        if let Some(work) = host.and_then(|host| host.work()) {
            for dir in parked {
                work.park(&dir);
            }
        }
    }

    fn commit(
        &mut self,
        lock: &StateLock,
        deltas: &broadcast::Sender<Arc<Delta>>,
        catalog: Catalog,
        delta: Option<Arc<Delta>>,
    ) -> Result<()> {
        self.commit_publication(
            lock,
            deltas,
            catalog,
            Publication {
                delta,
                #[cfg(target_os = "macos")]
                claim: None,
            },
        )
    }

    fn finish_publication(
        &mut self,
        deltas: &broadcast::Sender<Arc<Delta>>,
        publication: Publication,
    ) {
        if publication.delta.is_some() {
            self.publish_snapshot(&publication);
        }
        #[cfg(target_os = "macos")]
        if let Some((claim, receipt)) = publication.claim {
            if let Ok(snapshot) = &*self.published.borrow() {
                self.work_inputs.accept(claim, &receipt, snapshot);
            }
        }
        publish(deltas, publication.delta);
    }

    fn commit_publication(
        &mut self,
        lock: &StateLock,
        deltas: &broadcast::Sender<Arc<Delta>>,
        catalog: Catalog,
        publication: Publication,
    ) -> Result<()> {
        let saved = disk::save(lock, &catalog);
        match &saved {
            Ok(()) => {
                self.catalog = Ok(catalog);
                self.finish_publication(deltas, publication);
            }
            Err(CatalogError::Uncertain(_)) => {
                self.catalog = Ok(catalog);
                self.pending_publication = Some(publication);
            }
            Err(_) => {}
        }
        saved
    }
}

fn run(
    lock: &StateLock,
    mut receiver: mpsc::Receiver<Command>,
    deltas: broadcast::Sender<Arc<Delta>>,
    mut state: WriterState,
) {
    let mut next = None;
    while let Some(command) = next.take().or_else(|| receiver.blocking_recv()) {
        match command {
            Command::Mutate { request, reply } => {
                let result =
                    disk::with_document_lock(lock, || state.mutate(lock, &deltas, request));
                let _ = reply.send(result);
            }
            #[cfg(target_os = "macos")]
            Command::Activate {
                paths,
                options,
                replace_catalog_id,
                reply,
            } => {
                if !reply.is_closed() {
                    let result = state.activate(
                        lock,
                        &deltas,
                        &paths,
                        &options,
                        replace_catalog_id.as_deref(),
                        || reply.is_closed(),
                    );
                    let _ = reply.send(result);
                }
            }
            Command::Selection(request) => {
                let mut batch = vec![request];
                while batch.len() < QUEUE_CAPACITY {
                    match receiver.try_recv() {
                        Ok(Command::Selection(request)) => batch.push(request),
                        Ok(command) => {
                            next = Some(command);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                selection::commit(lock, &deltas, &mut state, batch);
            }
            #[cfg(target_os = "macos")]
            Command::JoinIndexRepos(request) => {
                let result = state.apply_repo_join(lock, &deltas, request.result);
                let _ = request.reply.send(result);
            }
            #[cfg(target_os = "macos")]
            Command::RetirePresentation(reply) => {
                let result =
                    disk::with_document_lock(lock, || state.retire_presentation(lock, &deltas));
                let _ = reply.send(result);
            }
            Command::TabMetadata(request) => {
                let mut batch = vec![request];
                while batch.len() < QUEUE_CAPACITY {
                    match receiver.try_recv() {
                        Ok(Command::TabMetadata(request)) => batch.push(request),
                        Ok(command) => {
                            next = Some(command);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                write_metadata(lock, &deltas, &mut state, batch);
            }
        }
    }
}

fn publish(deltas: &broadcast::Sender<Arc<Delta>>, delta: Option<Arc<Delta>>) {
    if let Some(delta) = delta {
        let _ = deltas.send(delta);
    }
}

// Retain originals only for the individual fields touched in this batch.
// Multiple updates to a field become one durable change and a return to its
// original value produces no publication.
type Field = (usize, usize, &'static str);

fn write_metadata(
    lock: &StateLock,
    deltas: &broadcast::Sender<Arc<Delta>>,
    state: &mut WriterState,
    batch: Vec<MetadataRequest>,
) {
    let mut replies = Vec::with_capacity(batch.len());
    let mut batch = batch.into_iter();
    let result = disk::with_document_lock(lock, || {
        state.finish_pending(lock, deltas)?;
        let catalog = state.catalog.as_mut().map_err(|error| error.clone())?;
        let prior_revision = catalog.snapshot.revision;
        let mut original = BTreeMap::<Field, Option<Value>>::new();
        for request in batch.by_ref() {
            let result = apply_metadata(catalog, &mut original, request.patch);
            replies.push((request.reply, result));
        }
        let changed = {
            let rows = catalog.rows()?;
            original
                .iter()
                .filter_map(|(&(row, tab, key), before)| {
                    (rows[row]["tabs"][tab].get(key) != before.as_ref()).then_some(row)
                })
                .collect()
        };
        let delta = catalog
            .delta(changed, None, None, None, None, None)
            .map(|delta| delta.map(Arc::new));
        let mut previous_row_revisions = Vec::new();
        let saved = delta.and_then(|delta| {
            if let Some(delta) = &delta {
                for change in &delta.rows {
                    let uid = change.workspace_uid.clone();
                    previous_row_revisions.push((
                        uid.clone(),
                        catalog.row_revisions.insert(uid, delta.revision),
                    ));
                }
            }
            let saved = if delta.is_some() {
                disk::save(lock, catalog)
            } else {
                Ok(())
            };
            match saved {
                Ok(()) => Ok(delta),
                Err(error @ CatalogError::Uncertain(_)) => {
                    state.pending_publication = Some(Publication {
                        delta,
                        #[cfg(target_os = "macos")]
                        claim: None,
                    });
                    Err(error)
                }
                Err(error) => Err(error),
            }
        });
        match saved {
            Ok(delta) => {
                let receipt = catalog.receipt();
                state.finish_publication(
                    deltas,
                    Publication {
                        delta,
                        #[cfg(target_os = "macos")]
                        claim: None,
                    },
                );
                Ok(receipt)
            }
            Err(error) => {
                if !matches!(error, CatalogError::Uncertain(_)) {
                    catalog.snapshot.revision = prior_revision;
                    for (uid, revision) in previous_row_revisions {
                        if let Some(revision) = revision {
                            catalog.row_revisions.insert(uid, revision);
                        } else {
                            catalog.row_revisions.remove(&uid);
                        }
                    }
                    let rows = catalog.rows()?;
                    for ((row, tab, key), old) in original {
                        let fields = rows[row]["tabs"][tab].as_object_mut().expect("patched tab");
                        if let Some(old) = old {
                            fields.insert(key.into(), old);
                        } else {
                            fields.remove(key);
                        }
                    }
                }
                Err(error)
            }
        }
    });
    for (reply, validated) in replies {
        let _ = reply.send(validated.and(result.clone()));
    }
    for request in batch {
        let _ = request.reply.send(result.clone());
    }
}

fn apply_metadata(
    catalog: &mut Catalog,
    original: &mut BTreeMap<Field, Option<Value>>,
    patch: TabMetadata,
) -> Result<()> {
    let rows = catalog.rows()?;
    let row = unique_index(rows, "workspace_uid", &patch.workspace_uid)?;
    let tabs = rows[row]
        .get_mut("tabs")
        .and_then(Value::as_array_mut)
        .ok_or(CatalogError::Target)?;
    let tab = unique_index(tabs, "session_uid", &patch.session_uid)?;
    let fields = tabs[tab].as_object_mut().ok_or(CatalogError::Target)?;
    for (key, value) in [
        (
            "chat_session_id",
            patch.chat_session_id.map(|patch| match patch {
                ChatSessionPatch::Set(id) => Some(Value::String(id)),
                ChatSessionPatch::Clear => None,
            }),
        ),
        (
            "worker_shutdown_refused",
            patch
                .worker_shutdown_refused
                .map(|refused| refused.then_some(Value::Bool(true))),
        ),
    ] {
        if let Some(value) = value {
            let before = fields.get(key).cloned();
            if value != before {
                original.entry((row, tab, key)).or_insert(before);
                if let Some(value) = value {
                    fields.insert(key.into(), value);
                } else {
                    fields.remove(key);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn initialize(
    root: &std::path::Path,
    activation: Activation,
    document: Map<String, Value>,
) -> Result<Snapshot> {
    let lock =
        StateLock::acquire_named_in_existing_root(root, WRITER_LOCK).map_err(disk::lock_error)?;
    disk::with_document_lock(&lock, || {
        match disk::load(&lock) {
            Ok(catalog)
                if catalog.snapshot.activation.source == activation.source
                    && catalog.snapshot.activation.source_identity
                        == activation.source_identity =>
            {
                return Ok(catalog.snapshot);
            }
            Ok(_) => {
                return Err(CatalogError::Invalid(
                    "catalog already activated for a different source".into(),
                ))
            }
            Err(CatalogError::Inactive) => {}
            Err(error) => return Err(error),
        }
        let catalog = Catalog::imported(activation, document)?;
        disk::save(&lock, &catalog)?;
        Ok(catalog.snapshot)
    })
}

#[cfg(test)]
mod tests;
