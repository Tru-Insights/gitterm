//! The display projection of the agent's connection inventory.
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use gitterm_core::remote::{
    config::RemoteAgentConfig, connection_snapshot::remote, protocol::v6 as pb,
    stage4_client::Stage4Session, state::Identity,
};
use gitterm_core::workspace_config::RemoteSessionConfig;
use tokio::sync::watch;

#[derive(Default)]
struct Rows {
    cursor: u64,
    order: Vec<String>,
    rows: BTreeMap<String, (u64, RemoteAgentConfig)>,
    sessions: Vec<RemoteSessionConfig>,
}

#[derive(Clone)]
pub(crate) struct Inventory {
    rows: Arc<RwLock<Rows>>,
    changes: watch::Sender<u64>,
}

impl Default for Inventory {
    fn default() -> Self {
        Self {
            rows: Default::default(),
            changes: watch::channel(0).0,
        }
    }
}

impl Inventory {
    pub(crate) fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    pub(crate) fn get(&self, id: &str) -> Option<RemoteAgentConfig> {
        self.rows
            .read()
            .expect("connection snapshot poisoned")
            .rows
            .get(id)
            .map(|(_, row)| row.clone())
    }

    pub(crate) fn remotes(&self) -> Vec<RemoteAgentConfig> {
        let rows = self.rows.read().expect("connection snapshot poisoned");
        rows.order
            .iter()
            .filter_map(|id| rows.rows.get(id).map(|(_, row)| row.clone()))
            .collect()
    }

    pub(crate) fn remote_sessions(&self) -> Vec<RemoteSessionConfig> {
        self.rows
            .read()
            .expect("connection snapshot poisoned")
            .sessions
            .clone()
    }

    pub(crate) fn replace(&self, snapshot: pb::ConnectionsSnapshot) -> Result<(), String> {
        let mut next = Rows {
            cursor: snapshot.revision,
            ..Default::default()
        };
        if !snapshot.remote_sessions_json.is_empty() {
            next.sessions = serde_json::from_str(&snapshot.remote_sessions_json)
                .map_err(|_| "Invalid remote sessions inventory")?;
        }
        for row in snapshot.rows {
            next.order.push(row.id.clone());
            next.rows.insert(
                row.id.clone(),
                (
                    row.revision,
                    remote(&row).map_err(|_| "Invalid connection row")?,
                ),
            );
        }
        let mut rows = self.rows.write().expect("connection snapshot poisoned");
        if next.cursor < rows.cursor {
            return Ok(());
        }
        for (id, (revision, config)) in &rows.rows {
            if *revision > next.cursor {
                if !next.rows.contains_key(id) {
                    next.order.push(id.clone());
                }
                next.rows.insert(id.clone(), (*revision, config.clone()));
            }
        }
        let visible_change = next.order != rows.order
            || next.sessions != rows.sessions
            || next
                .rows
                .iter()
                .any(|(id, (_, config))| rows.rows.get(id).is_none_or(|(_, old)| old != config));
        *rows = next;
        drop(rows);
        if visible_change {
            self.changes.send_modify(|stamp| *stamp += 1);
        }
        Ok(())
    }

    fn apply(&self, row: pb::ConnectionRow, from_watch: bool) -> Result<RemoteAgentConfig, String> {
        let config = remote(&row).map_err(|_| "Invalid connection row")?;
        let mut rows = self.rows.write().expect("connection snapshot poisoned");
        if from_watch {
            rows.cursor = rows.cursor.max(row.revision);
        }
        let visible_change = if let Some((revision, previous)) = rows.rows.get(&row.id) {
            if *revision > row.revision {
                return Ok(config);
            }
            previous != &config
        } else {
            rows.order.push(row.id.clone());
            true
        };
        rows.rows.insert(row.id, (row.revision, config.clone()));
        drop(rows);
        if visible_change {
            self.changes.send_modify(|stamp| *stamp += 1);
        }
        Ok(config)
    }

    pub(crate) async fn watch(self, session: Stage4Session) {
        use pb::connections_event::Event;
        loop {
            if let Ok(mut stream) = session.watch_connections().await {
                while let Ok(Some(event)) = stream.message().await {
                    let result = match event.event {
                        Some(Event::Snapshot(snapshot) | Event::Reset(snapshot)) => {
                            self.replace(snapshot)
                        }
                        Some(Event::Delta(row)) => self.apply(row, true).map(drop),
                        None => continue,
                    };
                    if let Err(error) = result {
                        eprintln!("[connections] {error}");
                        break;
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    }

    pub(crate) async fn save(
        &self,
        session: Stage4Session,
        name: String,
        endpoint: String,
        token: String,
        saved: Option<Identity>,
    ) -> Result<RemoteAgentConfig, String> {
        use pb::connection_upsert_request::Credential;
        let (id, revision) = if let Some(saved) = saved {
            let rows = self.rows.read().expect("connection snapshot poisoned");
            let Some((revision, row)) = rows.rows.get(saved.remote_id()) else {
                return Err(gitterm_core::remote::connect::IDENTITY_CHANGED.into());
            };
            if row.endpoint != saved.endpoint() {
                return Err(gitterm_core::remote::connect::IDENTITY_CHANGED.into());
            }
            (saved.remote_id().to_owned(), *revision)
        } else {
            (String::new(), 0)
        };
        let token = token.trim().to_owned();
        let credential = if ["file:", "env:", "keychain:"]
            .iter()
            .any(|prefix| token.starts_with(prefix))
        {
            Credential::TokenRef(token)
        } else {
            Credential::Token(token)
        };
        let request = pb::ConnectionUpsertRequest {
            request_id: uuid::Uuid::new_v4().to_string(),
            row: Some(pb::ConnectionRow {
                id,
                name,
                endpoint,
                revision,
                ..Default::default()
            }),
            credential: Some(credential),
        };
        let result = match session.upsert_connection(request.clone()).await {
            Err(error) if error.is_unavailable() => session.upsert_connection(request).await,
            result => result,
        };
        let receipt = result.map_err(|error| error.to_string())?;
        self.apply(receipt.row.ok_or("Missing connection receipt")?, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitterm_core::remote::config::RemoteAgentAuthConfig;

    #[test]
    fn gpui_never_reads_token() {
        let fixture = tempfile::tempdir().unwrap();
        let historical = fixture.path().join("unreadable");
        std::fs::create_dir(&historical).unwrap();
        assert!(std::fs::read_to_string(&historical).is_err());
        let inventory = Inventory::default();
        inventory
            .replace(pb::ConnectionsSnapshot {
                revision: 1,
                rows: vec![pb::ConnectionRow {
                    id: "fixture".into(),
                    name: "Fixture".into(),
                    endpoint: "http://fixture.invalid:7777".into(),
                    revision: 1,
                    json: format!(
                        r#"{{"token_ref":"file:{}","shell_command":"shell"}}"#,
                        historical.display()
                    ),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();
        let row = inventory.get("fixture").unwrap();
        assert_eq!(row.shell_command.as_deref(), Some("shell"));
        let RemoteAgentAuthConfig::Token { token_ref } = row.auth;
        assert!(token_ref.is_empty());
    }
}
