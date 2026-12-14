//! Agent-owned workspace persistence. Clients exchange snapshots and intents
//! with the service and never open the active catalog file.
mod disk;

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    path::{Path, PathBuf},
};

use gitterm_core::{state_lock::StateLock, workspace_config::WorkspacesFile};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::sync::{broadcast, mpsc, oneshot};

const SCHEMA: u32 = 1;
const QUEUE_CAPACITY: usize = 128;
const WRITER_LOCK: &str = ".workspace-catalog-writer.lock";

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Activation {
    pub source: PathBuf,
    pub source_identity: Option<(u64, u64)>,
    pub backup: Option<PathBuf>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Snapshot {
    pub catalog_id: String,
    pub revision: u64,
    pub activation: Activation,
    // Use the shared DTO to validate/project this document. Preserve the raw
    // values so opaque fields nested inside older DTOs survive the cutover.
    pub document: Map<String, Value>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ChangedRow {
    pub index: usize,
    pub row: Value,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Delta {
    pub from_revision: u64,
    pub revision: u64,
    pub rows: Vec<ChangedRow>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Receipt {
    pub catalog_id: String,
    pub revision: u64,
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

#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Serialize)]
pub struct SetOpen {
    pub workspace_uid: String,
    pub active: bool,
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

#[derive(Deserialize, Serialize)]
struct CommittedIntent {
    operation: SetOpen,
    receipt: Receipt,
}

#[derive(Deserialize, Serialize)]
struct Catalog {
    schema: u32,
    snapshot: Snapshot,
    intents: BTreeMap<String, BTreeMap<String, CommittedIntent>>,
}

impl Catalog {
    fn imported(activation: Activation, mut document: Map<String, Value>) -> Result<Self> {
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
        for (row, typed_row) in rows.iter_mut().zip(typed.workspaces) {
            if typed_row.workspace_uid.is_none() {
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
        }
        Ok(Self {
            schema: SCHEMA,
            snapshot: Snapshot {
                catalog_id: uuid::Uuid::new_v4().to_string(),
                revision: 1,
                activation,
                document,
            },
            intents: BTreeMap::new(),
        })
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

    fn receipt(&self) -> Receipt {
        Receipt {
            catalog_id: self.snapshot.catalog_id.clone(),
            revision: self.snapshot.revision,
        }
    }

    fn delta(&mut self, changed: BTreeSet<usize>) -> Result<Option<Delta>> {
        if changed.is_empty() {
            return Ok(None);
        }
        let from_revision = self.snapshot.revision;
        let revision = from_revision
            .checked_add(1)
            .ok_or_else(|| CatalogError::Invalid("catalog revision overflow".into()))?;
        let rows = self.rows()?;
        let changed_rows = changed
            .into_iter()
            .map(|index| ChangedRow {
                index,
                row: rows[index].clone(),
            })
            .collect();
        self.snapshot.revision = revision;
        Ok(Some(Delta {
            from_revision,
            revision,
            rows: changed_rows,
        }))
    }

    fn set_open(
        &mut self,
        principal: String,
        intent: String,
        expected: u64,
        operation: SetOpen,
    ) -> Result<(Receipt, Option<Delta>, bool)> {
        if let Some(previous) = self
            .intents
            .get(&principal)
            .and_then(|intents| intents.get(&intent))
        {
            return if previous.operation == operation {
                Ok((previous.receipt.clone(), None, false))
            } else {
                Err(CatalogError::Invalid(
                    "catalog intent was reused for a different operation".into(),
                ))
            };
        }
        self.check_revision(expected)?;
        let rows = self.rows()?;
        let index = unique_index(rows, "workspace_uid", &operation.workspace_uid)?;
        let row = rows[index].as_object_mut().ok_or(CatalogError::Target)?;
        let mut changed = BTreeSet::new();
        if row.get("active").and_then(Value::as_bool).unwrap_or(true) != operation.active {
            row.insert("active".into(), Value::Bool(operation.active));
            changed.insert(index);
        }
        let delta = self.delta(changed)?;
        let receipt = self.receipt();
        self.intents.entry(principal).or_default().insert(
            intent,
            CommittedIntent {
                operation,
                receipt: receipt.clone(),
            },
        );
        Ok((receipt, delta, true))
    }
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
    expected: u64,
    patch: TabMetadata,
    reply: oneshot::Sender<Result<Receipt>>,
}

enum Command {
    Snapshot(oneshot::Sender<Result<Snapshot>>),
    SetOpen {
        principal: String,
        intent: String,
        expected: u64,
        operation: SetOpen,
        reply: oneshot::Sender<Result<Receipt>>,
    },
    TabMetadata(MetadataRequest),
}

#[derive(Clone)]
pub struct CatalogWriter {
    queue: mpsc::Sender<Command>,
    deltas: broadcast::Sender<Delta>,
}

impl CatalogWriter {
    pub async fn start(root: PathBuf) -> Result<Self> {
        let (queue, receiver) = mpsc::channel(QUEUE_CAPACITY);
        let (deltas, _) = broadcast::channel(QUEUE_CAPACITY);
        let (started, ready) = oneshot::channel();
        let publications = deltas.clone();
        std::thread::Builder::new()
            .name("workspace-catalog".into())
            .spawn(move || {
                let result = StateLock::acquire_named_in_existing_root(&root, WRITER_LOCK)
                    .map_err(disk::lock_error);
                match result {
                    Ok(lock) => {
                        if started.send(Ok(())).is_ok() {
                            run(&lock, receiver, publications);
                        }
                    }
                    Err(error) => {
                        let _ = started.send(Err(error));
                    }
                }
            })
            .map_err(|error| CatalogError::Io(format!("start catalog writer: {error}")))?;
        ready.await.map_err(|_| CatalogError::Offline)??;
        Ok(Self { queue, deltas })
    }

    /// Subscribe before fetching the snapshot, ignore already observed
    /// revisions, and fetch a fresh snapshot after a reported gap.
    pub fn subscribe(&self) -> broadcast::Receiver<Delta> {
        self.deltas.subscribe()
    }

    pub async fn snapshot(&self) -> Result<Snapshot> {
        self.request(Command::Snapshot).await
    }

    pub async fn set_open(
        &self,
        principal: String,
        intent: String,
        expected: u64,
        operation: SetOpen,
    ) -> Result<Receipt> {
        if principal.is_empty() || intent.is_empty() {
            return Err(CatalogError::Invalid(
                "catalog intent requires principal and ID".into(),
            ));
        }
        self.request(|reply| Command::SetOpen {
            principal,
            intent,
            expected,
            operation,
            reply,
        })
        .await
    }

    pub async fn patch_tab(&self, expected: u64, patch: TabMetadata) -> Result<Receipt> {
        self.request(|reply| {
            Command::TabMetadata(MetadataRequest {
                expected,
                patch,
                reply,
            })
        })
        .await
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

fn run(lock: &StateLock, mut receiver: mpsc::Receiver<Command>, deltas: broadcast::Sender<Delta>) {
    let mut next = None;
    while let Some(command) = next.take().or_else(|| receiver.blocking_recv()) {
        match command {
            Command::Snapshot(reply) => {
                let result = disk::with_document_lock(lock, || {
                    disk::load(lock).map(|catalog| catalog.snapshot)
                });
                let _ = reply.send(result);
            }
            Command::SetOpen {
                principal,
                intent,
                expected,
                operation,
                reply,
            } => {
                let result = disk::with_document_lock(lock, || {
                    let mut catalog = disk::load(lock)?;
                    let (receipt, delta, write) =
                        catalog.set_open(principal, intent, expected, operation)?;
                    if write {
                        disk::save(lock, &catalog)?;
                    }
                    publish(&deltas, delta);
                    Ok(receipt)
                });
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
                write_metadata(lock, &deltas, batch);
            }
        }
    }
}

fn publish(deltas: &broadcast::Sender<Delta>, delta: Option<Delta>) {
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
    deltas: &broadcast::Sender<Delta>,
    batch: Vec<MetadataRequest>,
) {
    let mut replies = Vec::with_capacity(batch.len());
    let mut batch = batch.into_iter();
    let result = disk::with_document_lock(lock, || {
        let mut catalog = disk::load(lock)?;
        let mut original = BTreeMap::<Field, Option<Value>>::new();
        for request in batch.by_ref() {
            let result =
                apply_metadata(&mut catalog, &mut original, request.expected, request.patch);
            replies.push((request.reply, result));
        }
        let rows = catalog.rows()?;
        let changed = original
            .into_iter()
            .filter_map(|((row, tab, key), before)| {
                (rows[row]["tabs"][tab].get(key) != before.as_ref()).then_some(row)
            })
            .collect();
        let delta = catalog.delta(changed)?;
        if delta.is_some() {
            disk::save(lock, &catalog)?;
        }
        publish(deltas, delta);
        Ok(catalog.receipt())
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
    expected: u64,
    patch: TabMetadata,
) -> Result<()> {
    catalog.check_revision(expected)?;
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

/// Prepare the initial catalog under its destination lock. The cutover
/// caller must hold the legacy quiescence lease and verify the backup before
/// invoking this operation.
pub fn initialize(
    root: &Path,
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
