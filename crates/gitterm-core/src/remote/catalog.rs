//! Client-side catalog protocol. This module has no filesystem writer.
use serde::{Deserialize, Serialize};
use tonic::Request;

use super::{
    client::{
        connect_channel, connect_long_lived_channel, RemoteAgentBackend, RemoteAgentClientError,
    },
    protocol::v6::{
        workspace_catalog_client::WorkspaceCatalogClient, CatalogActivateRequest, CatalogAdmission,
        CatalogAdmissionRequest, CatalogDocument, CatalogHostRows, CatalogHostRowsRequest,
        CatalogMutationReceipt, CatalogMutationRequest, CatalogSnapshotRequest, CatalogWatchEvent,
    },
};
use crate::workspace_config::{WorkspaceConfig, WorkspacesFile};

pub const CAPABILITY: &str = "workspace_catalog_v1";

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ChangedRow {
    pub index: usize,
    pub row: serde_json::Value,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct CatalogDelta {
    pub catalog_id: String,
    pub from_revision: u64,
    pub revision: u64,
    pub rows: Vec<ChangedRow>,
}

/// Applies only the acknowledged rows from one owning catalog. A client
/// keeps this projection during an outage and replaces it on resubscribe.
pub struct CatalogProjection {
    pub catalog_id: String,
    pub revision: u64,
    pub document: WorkspacesFile,
}

impl CatalogProjection {
    pub fn from_snapshot(snapshot: CatalogDocument) -> Result<Self, RemoteAgentClientError> {
        let document = decode_document(&snapshot)?;
        Ok(Self {
            catalog_id: snapshot.catalog_id,
            revision: snapshot.revision,
            document,
        })
    }

    pub fn apply_delta(&mut self, delta: CatalogDelta) -> Result<(), RemoteAgentClientError> {
        if delta.catalog_id != self.catalog_id {
            return Err(RemoteAgentClientError::new(
                "workspace catalog owner changed",
            ));
        }
        if delta.revision <= self.revision {
            return Ok(());
        }
        if delta.from_revision != self.revision
            || delta.from_revision.checked_add(1) != Some(delta.revision)
        {
            return Err(RemoteAgentClientError::new(
                "workspace catalog revision gap",
            ));
        }
        let mut prepared = Vec::with_capacity(delta.rows.len());
        let mut length = self.document.workspaces.len();
        let mut previous = None;
        for change in delta.rows {
            if change.index > length || previous.is_some_and(|index| change.index <= index) {
                return Err(RemoteAgentClientError::new(
                    "invalid workspace catalog row position",
                ));
            }
            let row: WorkspaceConfig = serde_json::from_value(change.row)
                .map_err(|_| RemoteAgentClientError::new("invalid workspace catalog row"))?;
            let uid = row.workspace_uid.as_deref().filter(|uid| !uid.is_empty());
            if uid.is_none()
                || self
                    .document
                    .workspaces
                    .get(change.index)
                    .is_some_and(|current| current.workspace_uid.as_deref() != uid)
            {
                return Err(RemoteAgentClientError::new(
                    "workspace catalog row identity changed",
                ));
            }
            if change.index == length {
                length += 1;
            }
            previous = Some(change.index);
            prepared.push((change.index, row));
        }
        for (index, row) in prepared {
            if let Some(current) = self.document.workspaces.get_mut(index) {
                *current = row;
            } else {
                self.document.workspaces.push(row);
            }
        }
        self.revision = delta.revision;
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct SetOpen {
    pub workspace_uid: String,
    pub active: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum Mutation {
    SetOpen(SetOpen),
    PatchWorkspace {
        workspace_uid: String,
        fields: serde_json::Map<String, serde_json::Value>,
    },
    OpenFolder {
        directory: String,
        name: Option<String>,
        initial_tab: Option<serde_json::Value>,
    },
    CreateWorkspace {
        parent: String,
        name: String,
        color: crate::settings::WorkspaceColor,
        repos: Vec<String>,
        decisions_repo: Option<String>,
        initial_tab: Option<serde_json::Value>,
    },
}

impl Mutation {
    pub fn workspace_uid(&self) -> Option<&str> {
        match self {
            Self::SetOpen(open) => Some(&open.workspace_uid),
            Self::PatchWorkspace { workspace_uid, .. } => Some(workspace_uid),
            Self::OpenFolder { .. } | Self::CreateWorkspace { .. } => None,
        }
    }
}

impl RemoteAgentBackend {
    pub async fn activate_catalog(
        &self,
        accept_unflushed_iced: bool,
    ) -> Result<CatalogDocument, RemoteAgentClientError> {
        let mut request = Request::new(CatalogActivateRequest {
            accept_unflushed_iced,
        });
        self.authorize(&mut request)?;
        WorkspaceCatalogClient::new(connect_long_lived_channel(&self.config().endpoint).await?)
            .activate(request)
            .await
            .map(tonic::Response::into_inner)
            .map_err(|err| catalog_error("activate workspace catalog", err))
    }

    pub async fn catalog_snapshot(&self) -> Result<CatalogDocument, RemoteAgentClientError> {
        let mut request = Request::new(CatalogSnapshotRequest {});
        self.authorize(&mut request)?;
        WorkspaceCatalogClient::new(connect_channel(&self.config().endpoint).await?)
            .snapshot(request)
            .await
            .map(tonic::Response::into_inner)
            .map_err(|err| catalog_error("read workspace catalog", err))
    }

    pub async fn watch_catalog(
        &self,
    ) -> Result<tonic::Streaming<CatalogWatchEvent>, RemoteAgentClientError> {
        let mut request = Request::new(CatalogSnapshotRequest {});
        self.authorize(&mut request)?;
        WorkspaceCatalogClient::new(connect_long_lived_channel(&self.config().endpoint).await?)
            .watch(request)
            .await
            .map(tonic::Response::into_inner)
            .map_err(|err| catalog_error("watch workspace catalog", err))
    }

    pub async fn mutate_catalog(
        &self,
        catalog_id: String,
        revision: u64,
        intent_id: String,
        mutation: &Mutation,
    ) -> Result<CatalogMutationReceipt, RemoteAgentClientError> {
        let operation_json = serde_json::to_vec(mutation).map_err(|error| {
            RemoteAgentClientError::new(format!("encode workspace catalog operation: {error}"))
        })?;
        let mut request = Request::new(CatalogMutationRequest {
            catalog_id,
            revision,
            intent_id,
            operation_json,
        });
        self.authorize(&mut request)?;
        WorkspaceCatalogClient::new(connect_channel(&self.config().endpoint).await?)
            .mutate(request)
            .await
            .map(tonic::Response::into_inner)
            .map_err(|err| catalog_error("mutate workspace catalog", err))
    }

    pub async fn admit_catalog_checkout(
        &self,
        catalog_id: String,
        workspace_uid: String,
        cwd: String,
    ) -> Result<CatalogAdmission, RemoteAgentClientError> {
        let mut request = Request::new(CatalogAdmissionRequest {
            catalog_id,
            workspace_uid,
            cwd,
        });
        self.authorize(&mut request)?;
        WorkspaceCatalogClient::new(connect_channel(&self.config().endpoint).await?)
            .admit(request)
            .await
            .map(tonic::Response::into_inner)
            .map_err(|err| catalog_error("admit workspace checkout", err))
    }

    pub async fn catalog_host_rows(&self) -> Result<CatalogHostRows, RemoteAgentClientError> {
        let mut request = Request::new(CatalogHostRowsRequest {});
        self.authorize(&mut request)?;
        WorkspaceCatalogClient::new(connect_channel(&self.config().endpoint).await?)
            .list_host_rows(request)
            .await
            .map(tonic::Response::into_inner)
            .map_err(|err| catalog_error("list host workspace catalog", err))
    }
}

fn catalog_error(operation: &str, status: tonic::Status) -> RemoteAgentClientError {
    if status.code() == tonic::Code::Unimplemented {
        return RemoteAgentClientError::new(
            "remote agent needs an upgrade for the workspace catalog",
        );
    }
    super::client::rpc_failed(operation, status)
}

pub fn decode_document(wire: &CatalogDocument) -> Result<WorkspacesFile, RemoteAgentClientError> {
    serde_json::from_slice(&wire.document_json)
        .map_err(|error| RemoteAgentClientError::new(format!("decode workspace catalog: {error}")))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn row(uid: &str, name: &str) -> serde_json::Value {
        json!({"workspace_uid": uid, "name": name, "abbrev": "WS", "dir": "/fixture", "color": "blue", "tabs": []})
    }

    #[test]
    fn projection_updates_the_acknowledged_row_and_refuses_a_partial_delta() {
        let mut projection = CatalogProjection::from_snapshot(CatalogDocument {
            catalog_id: "local".into(),
            revision: 1,
            document_json: serde_json::to_vec(&json!({
                "active_workspace": 0,
                "workspaces":[row("first", "First"), row("second", "Second")]
            }))
            .unwrap(),
            activation_json: Vec::new(),
        })
        .unwrap();
        let delta = |host: &str, rows| CatalogDelta {
            catalog_id: host.into(),
            from_revision: 1,
            revision: 2,
            rows,
        };
        let rename = ChangedRow {
            index: 0,
            row: row("first", "Renamed"),
        };
        assert!(projection
            .apply_delta(delta("remote", vec![rename.clone()]))
            .is_err());
        let wrong_row = ChangedRow {
            index: 1,
            row: row("other", "Other"),
        };
        assert!(projection
            .apply_delta(delta("local", vec![rename.clone(), wrong_row]))
            .is_err());
        assert_eq!(projection.revision, 1);
        assert_eq!(projection.document.workspaces[0].name, "First");
        projection
            .apply_delta(delta("local", vec![rename]))
            .unwrap();
        assert_eq!(projection.revision, 2);
        assert_eq!(projection.document.workspaces[0].name, "Renamed");
        assert_eq!(projection.document.workspaces[1].name, "Second");
    }
}
