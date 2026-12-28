//! The host settings store (handoff D): `host-settings.json` in the D store
//! directory, one group per top-level settings key plus `guidelines` and
//! the read-only `profiles`. Readers use an in-memory snapshot; every write
//! runs on the store's writer thread and replaces the snapshot after the
//! file is written.

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};

use gitterm_core::guidelines::GuidelinesSettings;
use gitterm_core::settings::{ChatDefaults, DesktopSettings};
use gitterm_core::state_lock::StateLock;
use serde_json::Value;

use super::settings_split::{self, GUIDELINES_GROUP, PROFILES_GROUP};
use super::store::{Group, GroupPatch, PatchError, RecordFile};
use crate::agentd::state_handoff::HandoffError;

pub const HOST_SETTINGS_FILE: &str = "host-settings.json";
/// Patch receipts kept for retries by request ID.
const RECEIPT_LIMIT: usize = 256;
/// Group deltas a watcher may fall behind before it gets a reset.
pub const WATCH_QUEUE: usize = 256;

pub(in crate::agentd) fn check_update_store(path: &Path) -> anyhow::Result<()> {
    use crate::agentd::state_handoff;
    let (bytes, _) = state_handoff::read_source_file(path)
        .map_err(|error| anyhow::anyhow!("{error}"))?
        .ok_or_else(|| anyhow::anyhow!("missing host settings store {}", path.display()))?;
    let record = RecordFile::parse(path.into(), String::from_utf8(bytes)?)
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    HostSnapshot::build(&record).map_err(anyhow::Error::msg)?;
    Ok(())
}

/// What agent consumers and clients read.
#[derive(Debug)]
pub struct HostSnapshot {
    pub revision: u64,
    pub groups: Vec<Group>,
    pub settings: Arc<DesktopSettings>,
    pub guidelines: GuidelinesSettings,
}

impl HostSnapshot {
    fn build(record: &RecordFile) -> Result<Self, String> {
        let groups = record.groups();
        let by_name: BTreeMap<String, Value> = groups
            .iter()
            .map(|group| (group.name.clone(), group.value.clone()))
            .collect();
        let settings = settings_split::desktop_settings(&by_name)?;
        let guidelines = match by_name.get(GUIDELINES_GROUP) {
            Some(value) => serde_json::from_value(value.clone())
                .map_err(|error| format!("decode guidelines group: {error}"))?,
            None => GuidelinesSettings::default(),
        };
        Ok(Self {
            revision: record.revision(),
            groups,
            settings: Arc::new(settings),
            guidelines,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Receipt {
    pub request_id: String,
    pub revision: u64,
    pub groups: Vec<Group>,
}

/// A host-level chat pick (`RememberChatPick`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatPick {
    Model(String),
    /// `None` is the model's default effort.
    Effort(Option<String>),
}

struct Inner {
    record: RecordFile,
    receipts: VecDeque<Receipt>,
}

pub struct HostSettingsStore {
    lock: StateLock,
    inner: Mutex<Inner>,
    current: RwLock<Arc<HostSnapshot>>,
    events: tokio::sync::broadcast::Sender<Group>,
}

impl HostSettingsStore {
    /// Open the store in `dir`, which holds its own writer lock.
    pub fn open(lock: StateLock) -> Result<Arc<Self>, HandoffError> {
        let record = RecordFile::load(&lock, HOST_SETTINGS_FILE)?;
        let snapshot = HostSnapshot::build(&record).map_err(|error| {
            HandoffError::Invalid(format!("{}: {error}", record.path().display()))
        })?;
        Ok(Arc::new(Self {
            lock,
            inner: Mutex::new(Inner {
                record,
                receipts: VecDeque::new(),
            }),
            current: RwLock::new(Arc::new(snapshot)),
            events: tokio::sync::broadcast::channel(WATCH_QUEUE).0,
        }))
    }

    /// Copy the current file to `name` beside it, under the store's lock,
    /// unless that copy is already identical.
    pub fn keep_copy(&self, name: &str) -> Result<(), HandoffError> {
        let dir = self.lock.root();
        let current = dir.join(HOST_SETTINGS_FILE);
        let copy = dir.join(name);
        let bytes = std::fs::read(&current)
            .map_err(|error| crate::agentd::state_handoff::context(&current, "read", error))?;
        if std::fs::read(&copy).ok().as_deref() != Some(bytes.as_slice()) {
            crate::agentd::state_handoff::persist_bytes(&self.lock, &copy, &bytes)?;
        }
        Ok(())
    }

    pub fn dir(&self) -> &Path {
        self.lock.root()
    }

    pub fn snapshot(&self) -> Arc<HostSnapshot> {
        self.current.read().expect("host settings poisoned").clone()
    }

    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Group> {
        self.events.subscribe()
    }

    /// Apply a client patch. Blocking: call it on the store's writer.
    pub fn patch(&self, request_id: &str, patches: &[GroupPatch]) -> Result<Receipt, PatchError> {
        if request_id.is_empty() || request_id.len() > 128 {
            return Err(PatchError::Invalid("request_id must be 1-128 bytes".into()));
        }
        let mut inner = self.inner.lock().expect("host settings poisoned");
        if let Some(receipt) = inner
            .receipts
            .iter()
            .find(|receipt| receipt.request_id == request_id)
        {
            return Ok(receipt.clone());
        }
        if patches.is_empty() {
            return Err(PatchError::Invalid(
                "a patch names at least one group".into(),
            ));
        }
        if let Some(patch) = patches.iter().find(|patch| patch.group == PROFILES_GROUP) {
            return Err(PatchError::Invalid(format!(
                "group {} is read-only",
                patch.group
            )));
        }
        self.commit(&mut inner, request_id, patches)
    }

    /// Record a model or effort pick on the current `chat` group, under the
    /// group's own remember rules (`ChatDefaults::remember_*`). No expected
    /// revision: a pick never races a defaults edit, it applies on top.
    pub fn remember_chat_pick(
        &self,
        request_id: &str,
        pick: ChatPick,
    ) -> Result<Receipt, PatchError> {
        let mut inner = self.inner.lock().expect("host settings poisoned");
        if let Some(receipt) = inner
            .receipts
            .iter()
            .find(|receipt| receipt.request_id == request_id)
        {
            return Ok(receipt.clone());
        }
        let current = inner.record.group("chat");
        let revision = current.as_ref().map_or(0, |group| group.revision);
        let mut chat: ChatDefaults = match &current {
            Some(group) => serde_json::from_value(group.value.clone())
                .map_err(|error| PatchError::Invalid(format!("decode chat group: {error}")))?,
            None => ChatDefaults::default(),
        };
        match &pick {
            ChatPick::Model(model) => chat.remember_model(model),
            ChatPick::Effort(effort) => chat.remember_effort(effort.as_deref()),
        }
        let mut value = serde_json::to_value(&chat)
            .map_err(|error| PatchError::Invalid(format!("encode chat group: {error}")))?;
        // Keep the group's other raw fields exactly; only `last` changes.
        if let (Some(group), Some(object)) = (&current, value.as_object_mut()) {
            if let Some(raw) = group.value.as_object() {
                let last = object.remove("last");
                *object = raw.clone();
                match last {
                    Some(last) => {
                        object.insert("last".into(), last);
                    }
                    None => {
                        object.remove("last");
                    }
                }
            }
        }
        self.commit(
            &mut inner,
            request_id,
            &[GroupPatch {
                group: "chat".into(),
                expected_revision: revision,
                value,
            }],
        )
    }

    fn commit(
        &self,
        inner: &mut Inner,
        request_id: &str,
        patches: &[GroupPatch],
    ) -> Result<Receipt, PatchError> {
        let next = inner.record.apply(patches)?;
        // Every group must still decode for the typed readers.
        let snapshot = HostSnapshot::build(&next).map_err(PatchError::Invalid)?;
        crate::agentd::state_handoff::persist_bytes(
            &self.lock,
            next.path(),
            next.text().as_bytes(),
        )?;
        inner.record = next;
        let groups: Vec<Group> = patches
            .iter()
            .filter_map(|patch| inner.record.group(&patch.group))
            .collect();
        let receipt = Receipt {
            request_id: request_id.to_owned(),
            revision: snapshot.revision,
            groups: groups.clone(),
        };
        *self.current.write().expect("host settings poisoned") = Arc::new(snapshot);
        if inner.receipts.len() == RECEIPT_LIMIT {
            inner.receipts.pop_front();
        }
        inner.receipts.push_back(receipt.clone());
        for group in groups {
            // No subscriber is fine.
            let _ = self.events.send(group);
        }
        Ok(receipt)
    }
}

/// The projected value of `group` in `snapshot`, if it exists.
pub fn group_value<'a>(snapshot: &'a HostSnapshot, group: &str) -> Option<&'a Value> {
    snapshot
        .groups
        .iter()
        .find(|candidate| candidate.name == group)
        .map(|group| &group.value)
}
