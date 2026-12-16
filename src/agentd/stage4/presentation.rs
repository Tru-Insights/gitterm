//! Device presentation (device identity part 2; plan §2.1, §2.2 "Seed
//! claim"): each verified desktop device has its own directory of shards
//! (`global`, `ws-<workspace uid>`, `remote-<connection>-<workspace uid>`),
//! each a record file whose members are the shard's fields.
//!
//! The first eligible device to open its record claims the presentation
//! seed (handoff P): its directory is built from the seed in a staging
//! directory, marked as the claimant, and renamed into place in one step.
//! Every other device, and every later one, starts from defaults. A
//! consumed seed stays consumed through revocation, reinstall and rebind.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use gitterm_core::state_lock::StateLock;
use serde_json::{Map, Value};

use super::store::{Group, GroupPatch, PatchError, RecordFile};
use super::STORE_LOCK;
use crate::agentd::state_handoff::{self, HandoffError, Result};

/// One directory per device under this, in the agent root.
pub const DEVICES_DIR: &str = "stage4-presentation";
/// Inside a device directory: present only in the seed claimant's.
pub const CLAIM_MARKER: &str = "seed-claim.json";
pub const GLOBAL_SHARD: &str = "global";
const MAX_SHARD_KEY: usize = 200;
/// Patch receipts kept per device for retries by request ID.
const RECEIPT_LIMIT: usize = 256;

#[derive(Debug, Clone, PartialEq)]
pub struct Shard {
    pub key: String,
    pub revision: u64,
    /// The shard's fields, projected.
    pub fields: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DeviceSnapshot {
    pub device_id: String,
    pub shards: Vec<Shard>,
    pub seeded: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ShardReceipt {
    pub request_id: String,
    pub shard: Shard,
}

/// A shard key names one of the device's own shards; it never selects
/// another device.
pub fn valid_shard_key(key: &str) -> bool {
    let body = if key == GLOBAL_SHARD {
        return true;
    } else if let Some(rest) = key.strip_prefix("ws-") {
        rest
    } else if let Some(rest) = key.strip_prefix("remote-") {
        rest
    } else {
        return false;
    };
    !body.is_empty()
        && key.len() <= MAX_SHARD_KEY
        && body
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        && !body.starts_with('.')
}

fn shard_file(key: &str) -> String {
    format!("{key}.json")
}

/// Device IDs are agent-minted UUIDs; anything else never names a path.
fn valid_device_id(device_id: &str) -> bool {
    uuid::Uuid::parse_str(device_id).is_ok_and(|id| id.hyphenated().to_string() == device_id)
}

fn shard_from(key: &str, record: &RecordFile) -> Shard {
    Shard {
        key: key.to_owned(),
        revision: record.revision(),
        fields: record
            .groups()
            .into_iter()
            .map(|group: Group| (group.name, group.value))
            .collect(),
    }
}

fn private_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    match builder.create(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            match std::fs::symlink_metadata(path) {
                Ok(meta) if meta.is_dir() => Ok(()),
                _ => Err(HandoffError::Invalid(format!(
                    "{} is not a directory",
                    path.display()
                ))),
            }
        }
        Err(error) => Err(state_handoff::context(path, "create", error)),
    }
}

/// The seed (P's `presentation-seed/`): shard key to field map.
pub type Seed = BTreeMap<String, Map<String, Value>>;

/// Read a seed directory written by handoff P.
pub fn read_seed(dir: &Path) -> Result<Seed> {
    let mut seed = Seed::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(seed),
        Err(error) => return Err(state_handoff::context(dir, "list", error)),
    };
    for entry in entries {
        let entry = entry.map_err(|error| state_handoff::context(dir, "list", error))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(key) = name.strip_suffix(".json") else {
            continue;
        };
        if !valid_shard_key(key) {
            continue;
        }
        let path = entry.path();
        let Some((bytes, _)) = state_handoff::read_source_file(&path)? else {
            continue;
        };
        let text = String::from_utf8(bytes)
            .map_err(|_| HandoffError::Invalid(format!("{} is not UTF-8", path.display())))?;
        let record = RecordFile::parse(path, text)?;
        seed.insert(key.to_owned(), shard_from(key, &record).fields);
    }
    Ok(seed)
}

/// Write `seed` as shard record files into `dir` (which holds its lock).
pub fn write_shards(lock: &StateLock, seed: &Seed) -> Result<()> {
    for (key, fields) in seed {
        if !valid_shard_key(key) {
            return Err(HandoffError::Invalid(format!("invalid shard key {key:?}")));
        }
        let groups = fields.clone().into_iter().collect();
        let record = RecordFile::import(lock.root().join(shard_file(key)), &groups)?;
        state_handoff::persist_bytes(lock, record.path(), record.text().as_bytes())?;
    }
    Ok(())
}

struct Device {
    lock: StateLock,
    shards: BTreeMap<String, RecordFile>,
    seeded: bool,
    receipts: std::collections::VecDeque<ShardReceipt>,
}

/// Every device's presentation in this agent root. Blocking: call it on
/// the presentation writer.
/// A saved shard change, for `Watch`.
#[derive(Debug, Clone)]
pub struct ShardChange {
    pub device_id: String,
    pub request_id: String,
    pub shard: Shard,
}

pub struct PresentationStore {
    events: tokio::sync::broadcast::Sender<ShardChange>,
    agent_root: PathBuf,
    /// The lock of `stage4-presentation/`, whose directory is synced after
    /// a device record is renamed into it.
    devices_lock: StateLock,
    devices: Mutex<BTreeMap<String, Device>>,
}

impl PresentationStore {
    pub fn open(agent_root: &Path) -> Result<Self> {
        let dir = agent_root.join(DEVICES_DIR);
        private_dir(&dir)?;
        let devices_lock = StateLock::acquire_named_in_existing_root(&dir, STORE_LOCK)
            .map_err(|error| HandoffError::Io(error.to_string()))?;
        Ok(Self {
            events: tokio::sync::broadcast::channel(256).0,
            agent_root: agent_root.to_path_buf(),
            devices_lock,
            devices: Mutex::new(BTreeMap::new()),
        })
    }

    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<ShardChange> {
        self.events.subscribe()
    }

    fn devices_dir(&self) -> PathBuf {
        self.agent_root.join(DEVICES_DIR)
    }

    /// Whether any device already claimed the seed.
    fn seed_claimed(&self) -> Result<bool> {
        let entries = match std::fs::read_dir(self.devices_dir()) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(state_handoff::context(&self.devices_dir(), "list", error)),
        };
        for entry in entries {
            let entry = entry
                .map_err(|error| state_handoff::context(&self.devices_dir(), "list", error))?;
            if entry.path().join(CLAIM_MARKER).exists() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The device's snapshot, creating its record on first use. `seed` is
    /// the active P seed when this device may claim it (a verified Live
    /// local desktop of this installation); `None` gives defaults.
    pub fn device(&self, device_id: &str, seed: Option<&Seed>) -> Result<DeviceSnapshot> {
        if !valid_device_id(device_id) {
            return Err(HandoffError::Invalid("invalid device id".into()));
        }
        let mut devices = self.devices.lock().expect("presentation poisoned");
        if !devices.contains_key(device_id) {
            let device = self.load_or_create(device_id, seed)?;
            devices.insert(device_id.to_owned(), device);
        }
        let device = &devices[device_id];
        Ok(DeviceSnapshot {
            device_id: device_id.to_owned(),
            shards: device
                .shards
                .iter()
                .map(|(key, record)| shard_from(key, record))
                .collect(),
            seeded: device.seeded,
        })
    }

    fn load_or_create(&self, device_id: &str, seed: Option<&Seed>) -> Result<Device> {
        let dir = self.devices_dir().join(device_id);
        if !dir.exists() {
            let claimable = match seed {
                Some(seed) if !self.seed_claimed()? => Some(seed),
                _ => None,
            };
            // Build the record aside and rename it into place: the claim
            // marker and the seeded shards commit together, or not at all.
            let staging = self.agent_root.join(super::import_d::STAGING_DIR);
            private_dir(&staging)?;
            let building = staging.join(format!("device-{device_id}-{}", uuid::Uuid::new_v4()));
            private_dir(&building)?;
            {
                let lock = StateLock::acquire_named_in_existing_root(&building, STORE_LOCK)
                    .map_err(|error| HandoffError::Io(error.to_string()))?;
                if let Some(seed) = claimable {
                    write_shards(&lock, seed)?;
                    state_handoff::persist(
                        &lock,
                        &building.join(CLAIM_MARKER),
                        &serde_json::json!({"device_id": device_id}),
                    )?;
                }
            }
            std::fs::rename(&building, &dir)
                .map_err(|error| state_handoff::context(&dir, "create device record", error))?;
            state_handoff::sync_root(&self.devices_lock)?;
        }
        let lock = StateLock::acquire_named_in_existing_root(&dir, STORE_LOCK)
            .map_err(|error| HandoffError::Io(error.to_string()))?;
        let mut shards = BTreeMap::new();
        for entry in
            std::fs::read_dir(&dir).map_err(|error| state_handoff::context(&dir, "list", error))?
        {
            let entry = entry.map_err(|error| state_handoff::context(&dir, "list", error))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(key) = name.strip_suffix(".json") else {
                continue;
            };
            if !valid_shard_key(key) {
                continue;
            }
            shards.insert(key.to_owned(), RecordFile::load(&lock, &name)?);
        }
        Ok(Device {
            seeded: dir.join(CLAIM_MARKER).exists(),
            lock,
            shards,
            receipts: Default::default(),
        })
    }

    /// Replace `fields` of one of the device's own shards. The shard's
    /// revision must be `expected_revision` (0 for a shard not yet saved).
    pub fn patch(
        &self,
        device_id: &str,
        request_id: &str,
        key: &str,
        expected_revision: u64,
        fields: Map<String, Value>,
    ) -> std::result::Result<ShardReceipt, PatchError> {
        if !valid_shard_key(key) {
            return Err(PatchError::Invalid(format!("invalid shard key {key:?}")));
        }
        if request_id.is_empty() || request_id.len() > 128 {
            return Err(PatchError::Invalid("request_id must be 1-128 bytes".into()));
        }
        let mut devices = self.devices.lock().expect("presentation poisoned");
        let device = devices
            .get_mut(device_id)
            .ok_or_else(|| PatchError::Invalid("open the device presentation first".into()))?;
        if let Some(receipt) = device
            .receipts
            .iter()
            .find(|receipt| receipt.request_id == request_id)
        {
            return Ok(receipt.clone());
        }
        let current = device
            .shards
            .get(key)
            .cloned()
            .unwrap_or_else(|| RecordFile::empty(device.lock.root().join(shard_file(key))));
        if current.revision() != expected_revision {
            return Err(PatchError::Conflict(vec![Group {
                name: key.to_owned(),
                revision: current.revision(),
                value: Value::Object(shard_from(key, &current).fields),
            }]));
        }
        let patches: Vec<GroupPatch> = fields
            .into_iter()
            .map(|(field, value)| GroupPatch {
                expected_revision: current.group(&field).map_or(0, |group| group.revision),
                group: field,
                value,
            })
            .collect();
        let next = current.apply(&patches)?;
        state_handoff::persist_bytes(&device.lock, next.path(), next.text().as_bytes())?;
        let shard = shard_from(key, &next);
        device.shards.insert(key.to_owned(), next);
        let receipt = ShardReceipt {
            request_id: request_id.to_owned(),
            shard,
        };
        if device.receipts.len() == RECEIPT_LIMIT {
            device.receipts.pop_front();
        }
        device.receipts.push_back(receipt.clone());
        let _ = self.events.send(ShardChange {
            device_id: device_id.to_owned(),
            request_id: request_id.to_owned(),
            shard: receipt.shard.clone(),
        });
        Ok(receipt)
    }
}
