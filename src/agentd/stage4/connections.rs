use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use gitterm_core::remote::connect::{
    remote_agent_id_slug, IDENTITY_CHANGED, INVALID_ENDPOINT, REQUIRED,
};
use gitterm_core::remote::state::Identity;
use gitterm_core::state_lock::StateLock;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use super::connection_credentials::{self as credentials, Credential};
use super::writer::StoreWriter;
use crate::agentd::protocol::v6 as pb;
use crate::agentd::state_handoff::{self, HandoffError, Result};

pub const STORE: &str = "connections";
pub const FILE: &str = "connections.json";

#[derive(Clone, Serialize, Deserialize)]
pub struct Row {
    pub name: String,
    pub endpoint: String,
    pub fields: Map<String, Value>,
    pub credential: Credential,
    pub revision: u64,
    #[serde(default)]
    verified: u64,
    #[serde(default)]
    credential_failed: bool,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub(super) extra: Map<String, Value>,
}

impl Row {
    pub fn imported(mut json: Map<String, Value>) -> Result<(String, Self)> {
        let take = |json: &mut Map<String, Value>, key: &str| {
            json.remove(key)
                .and_then(|value| value.as_str().map(str::to_owned))
                .ok_or_else(|| HandoffError::Invalid(format!("connection row is missing {key}")))
        };
        let id = take(&mut json, "id")?;
        let name = take(&mut json, "name")?;
        let endpoint = take(&mut json, "endpoint")?;
        let credential = json
            .remove("auth")
            .as_ref()
            .and_then(|auth| auth.get("token_ref"))
            .and_then(Value::as_str)
            .map(Credential::reference)
            .unwrap_or_default();
        let fields = [
            "shell_command",
            "session_commands",
            "remote_sessions",
            "remote_session",
        ]
        .into_iter()
        .filter_map(|key| json.remove(key).map(|value| (key.to_owned(), value)))
        .collect();
        Ok((
            id,
            Self {
                name,
                endpoint,
                credential,
                fields,
                revision: 1,
                verified: 0,
                credential_failed: false,
                extra: json,
            },
        ))
    }

    pub fn message(&self, id: &str) -> pb::ConnectionRow {
        pb::ConnectionRow {
            id: id.into(),
            name: self.name.clone(),
            endpoint: self.endpoint.clone(),
            json: Value::Object(self.fields.clone()).to_string(),
            credential: Some(
                self.credential
                    .status(self.verified, self.credential_failed),
            ),
            revision: self.revision,
        }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Data {
    pub revision: u64,
    pub rows: BTreeMap<String, Row>,
    pub order: Vec<String>,
    pub legacy: Map<String, Value>,
    #[serde(default)]
    pub extra: Map<String, Value>,
    #[serde(default)]
    receipts: BTreeMap<String, BTreeMap<String, SavedReceipt>>,
}

#[derive(Clone, Serialize, Deserialize)]
struct SavedReceipt {
    id: String,
    row: Row,
}

#[derive(Clone)]
pub struct ConnectionsStore {
    root: PathBuf,
    lock: Arc<StateLock>,
    credentials: Arc<StateLock>,
    data: Arc<RwLock<Data>>,
    changes: broadcast::Sender<pb::ConnectionRow>,
    targets: Arc<std::sync::Mutex<BTreeMap<String, Arc<CancellationToken>>>>,
    pub jobs: StoreWriter,
}

pub(super) struct Target {
    pub endpoint: String,
    pub credential: Credential,
    pub revision: u64,
    pub credential_failed: bool,
    pub changed: Arc<CancellationToken>,
}

fn invalid(message: &str) -> HandoffError {
    HandoffError::Invalid(message.into())
}

impl Data {
    pub fn import() -> Self {
        Self {
            revision: 1,
            ..Self::default()
        }
    }
}

impl ConnectionsStore {
    pub fn open(root: &Path) -> Result<Self> {
        let lock = StateLock::acquire_named_in_existing_root(root, super::STORE_LOCK)
            .map_err(|_| HandoffError::Io("could not lock connections".into()))?;
        let data = state_handoff::read_optional(&root.join(FILE))?
            .ok_or_else(|| invalid("connections store is missing"))?;
        let credentials = credentials::lock_dir(root)?;
        let (changes, _) = broadcast::channel(256);
        Ok(Self {
            root: root.to_path_buf(),
            lock: Arc::new(lock),
            credentials: Arc::new(credentials),
            data: Arc::new(RwLock::new(data)),
            changes,
            targets: Arc::default(),
            jobs: StoreWriter::spawn("connections")
                .map_err(|err| HandoffError::Io(format!("start connections writer: {err}")))?,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub(in crate::agentd) fn write_ranking_credential(&self, bytes: &[u8]) -> Result<()> {
        credentials::write(&self.credentials, credentials::RANKING_ENTRY, bytes).map(|_| ())
    }

    pub fn row(&self, id: &str) -> Option<Row> {
        self.data
            .read()
            .expect("connections store poisoned")
            .rows
            .get(id)
            .cloned()
    }

    pub(super) fn target(&self, id: &str) -> Option<Target> {
        let data = self.data.read().expect("connections store poisoned");
        let row = data.rows.get(id)?;
        let changed = self
            .targets
            .lock()
            .unwrap()
            .entry(id.into())
            .or_default()
            .clone();
        Some(Target {
            endpoint: row.endpoint.clone(),
            credential: row.credential.clone(),
            revision: row.revision,
            credential_failed: row.credential_failed,
            changed,
        })
    }

    pub(super) fn ids(&self) -> Vec<String> {
        self.data
            .read()
            .expect("connections store poisoned")
            .rows
            .keys()
            .cloned()
            .collect()
    }

    pub fn snapshot(&self) -> pb::ConnectionsSnapshot {
        let data = self.data.read().expect("connections store poisoned");
        pb::ConnectionsSnapshot {
            revision: data.revision,
            rows: data
                .order
                .iter()
                .filter_map(|id| data.rows.get(id).map(|row| row.message(id)))
                .collect(),
            remote_sessions_json: data
                .legacy
                .get("remote_sessions")
                .map(Value::to_string)
                .unwrap_or_default(),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<pb::ConnectionRow> {
        self.changes.subscribe()
    }

    pub fn upsert(
        &self,
        device: &str,
        request: pb::ConnectionUpsertRequest,
    ) -> Result<pb::ConnectionReceipt> {
        let request_id = request.request_id;
        if request_id.is_empty() || request_id.len() > 128 {
            return Err(invalid("connection request ID must be 1 to 128 bytes"));
        }
        let mut data = self
            .data
            .read()
            .expect("connections store poisoned")
            .clone();
        if let Some(saved) = data
            .receipts
            .get(device)
            .and_then(|receipts| receipts.get(&request_id))
        {
            return Ok(pb::ConnectionReceipt {
                request_id,
                row: Some(saved.row.message(&saved.id)),
            });
        }
        let draft = request.row.ok_or_else(|| invalid(REQUIRED))?;
        let name = draft.name.trim();
        let input = draft.endpoint.trim();
        if name.is_empty() || input.is_empty() {
            return Err(invalid(REQUIRED));
        }
        let endpoint = if input.contains("://") {
            input.to_owned()
        } else {
            format!("http://{input}")
        };
        Identity::new("validation".into(), endpoint.clone())
            .map_err(|_| invalid(INVALID_ENDPOINT))?;
        let id = if draft.id.is_empty() {
            let base = remote_agent_id_slug(name);
            if !data.rows.contains_key(&base) {
                base
            } else {
                (2..)
                    .map(|suffix| format!("{base}-{suffix}"))
                    .find(|id| !data.rows.contains_key(id))
                    .expect("finite row count")
            }
        } else {
            draft.id
        };
        let previous = data.rows.get(&id);
        if draft.revision > 0
            && !previous
                .is_some_and(|row| row.endpoint == endpoint && row.revision == draft.revision)
        {
            return Err(invalid(IDENTITY_CHANGED));
        }
        if previous.is_some() && draft.revision == 0 {
            return Err(invalid(IDENTITY_CHANGED));
        }
        let credential = match request.credential {
            Some(pb::connection_upsert_request::Credential::Token(token)) => {
                let token = token.trim();
                if token.is_empty()
                    || format!("Bearer {token}")
                        .parse::<tonic::metadata::MetadataValue<tonic::metadata::Ascii>>()
                        .is_err()
                {
                    return Err(invalid("invalid connection token"));
                }
                if let Some(row) =
                    previous.filter(|row| row.credential.matches_managed_token(&self.root, token))
                {
                    row.credential.clone()
                } else {
                    // The new file becomes visible to the relay with the row.
                    credentials::write(
                        &self.credentials,
                        &uuid::Uuid::new_v4().to_string(),
                        token.as_bytes(),
                    )?
                }
            }
            Some(pb::connection_upsert_request::Credential::TokenRef(reference)) => {
                let credential = Credential::reference(&reference);
                if credential == Credential::None {
                    return Err(invalid("invalid connection credential reference"));
                }
                credential
            }
            None => previous
                .map(|row| row.credential.clone())
                .ok_or_else(|| invalid(REQUIRED))?,
        };
        data.revision += 1;
        let row = Row {
            name: name.into(),
            endpoint,
            fields: previous.map(|row| row.fields.clone()).unwrap_or_default(),
            extra: previous.map(|row| row.extra.clone()).unwrap_or_default(),
            credential,
            revision: data.revision,
            verified: 0,
            credential_failed: false,
        };
        if previous.is_none() {
            data.order.push(id.clone());
        }
        data.rows.insert(id.clone(), row.clone());
        data.receipts.entry(device.into()).or_default().insert(
            request_id.clone(),
            SavedReceipt {
                id: id.clone(),
                row: row.clone(),
            },
        );
        let message = row.message(&id);
        self.commit(data, message.clone())?;
        Ok(pb::ConnectionReceipt {
            request_id,
            row: Some(message),
        })
    }

    pub fn record_test(
        &self,
        id: &str,
        revision: u64,
        verified: Option<u64>,
        credential_failed: bool,
    ) -> Result<()> {
        let mut data = self
            .data
            .read()
            .expect("connections store poisoned")
            .clone();
        let Some(row) = data.rows.get_mut(id).filter(|row| row.revision == revision) else {
            return Ok(());
        };
        if verified.unwrap_or(row.verified) == row.verified
            && row.credential_failed == credential_failed
        {
            return Ok(());
        }
        if let Some(verified) = verified {
            row.verified = verified;
        }
        row.credential_failed = credential_failed;
        data.revision += 1;
        row.revision = data.revision;
        let message = row.message(id);
        self.commit(data, message)
    }

    fn commit(&self, data: Data, message: pb::ConnectionRow) -> Result<()> {
        state_handoff::persist(&self.lock, &self.root.join(FILE), &data)?;
        let mut current = self.data.write().expect("connections store poisoned");
        let before = current.rows.get(&message.id);
        let after = data.rows.get(&message.id);
        if before.map(|row| (&row.endpoint, &row.credential))
            != after.map(|row| (&row.endpoint, &row.credential))
        {
            if let Some(target) = self.targets.lock().unwrap().remove(&message.id) {
                target.cancel();
            }
        }
        *current = data;
        drop(current);
        let _ = self.changes.send(message);
        Ok(())
    }
}

pub(super) fn check_update_store(root: &Path) -> anyhow::Result<()> {
    let path = root.join(FILE);
    state_handoff::read_optional::<Data>(&path)
        .map_err(|error| anyhow::anyhow!("{error}"))?
        .ok_or_else(|| anyhow::anyhow!("missing connections store {}", path.display()))?;
    Ok(())
}
