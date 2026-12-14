//! Client-side catalog protocol. This module has no filesystem writer.
use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use tonic::Request;

use super::{
    client::{
        connect_channel, connect_long_lived_channel, RemoteAgentBackend, RemoteAgentClientError,
    },
    protocol::v6::{
        workspace_catalog_client::WorkspaceCatalogClient, CatalogActivateRequest, CatalogAdmission,
        CatalogAdmissionRequest, CatalogDocument, CatalogHostRows, CatalogHostRowsRequest,
        CatalogMutationReceipt, CatalogMutationRequest, CatalogResolveCheckoutRequest,
        CatalogSnapshotRequest, CatalogWatchEvent,
    },
};
use crate::workspace_config::{RepoConfig, WorkspaceConfig, WorkspacesFile};

pub const CAPABILITY: &str = "workspace_catalog_v1";
pub const INACTIVE_STATUS: &str = "workspace_catalog_not_activated";
pub const SOURCE_CHANGED: &str = "workspace_catalog_source_changed";
pub const LEGACY_WRITER_PRESENT: &str = "workspace_catalog_legacy_writer_present";
pub const REQUEST_CAPABILITY: &str = "gitterm-workspace-catalog";
pub const OWNER_TOKEN_FILE: &str = "catalog-owner-token";

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct HostWorkspace {
    pub workspace_uid: String,
    pub name: String,
    pub dir: String,
    pub repos: Vec<String>,
    pub color: String,
    pub state: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ChangedRow {
    pub workspace_uid: String,
    pub row: serde_json::Value,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct CatalogDelta {
    pub catalog_id: String,
    pub from_revision: u64,
    pub revision: u64,
    pub rows: Vec<ChangedRow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_workspace: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phone_allow_auto_mode: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<RepoConfig>,
}

/// Applies only the acknowledged rows from one owning catalog. A client
/// keeps this projection during an outage and replaces it on resubscribe.
pub struct CatalogProjection {
    pub catalog_id: String,
    pub revision: u64,
    pub document: WorkspacesFile,
    positions: HashMap<String, Option<usize>>,
}

impl CatalogProjection {
    pub fn from_snapshot(snapshot: CatalogDocument) -> Result<Self, RemoteAgentClientError> {
        let document = decode_document(&snapshot)?;
        let positions = positions(&document.workspaces);
        Ok(Self {
            catalog_id: snapshot.catalog_id,
            revision: snapshot.revision,
            document,
            positions,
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
        let invalid = || RemoteAgentClientError::new("invalid workspace catalog delta");
        let mut prepared = HashMap::with_capacity(delta.rows.len());
        for change in delta.rows {
            let row: WorkspaceConfig = serde_json::from_value(change.row).map_err(|_| invalid())?;
            if change.workspace_uid.is_empty()
                || row.workspace_uid.as_deref() != Some(&change.workspace_uid)
                || self
                    .positions
                    .get(&change.workspace_uid)
                    .is_some_and(Option::is_none)
                || prepared.insert(change.workspace_uid, row).is_some()
            {
                return Err(invalid());
            }
        }
        if let Some(order) = delta.order {
            let removed: HashSet<_> = delta.removed.into_iter().collect();
            let kept = |uid: &String| !removed.contains(uid);
            let known: HashSet<_> = self
                .positions
                .keys()
                .filter(|uid| kept(uid))
                .chain(prepared.keys())
                .collect();
            if self.positions.len() != self.document.workspaces.len()
                || removed
                    .iter()
                    .any(|uid| !self.positions.contains_key(uid) || prepared.contains_key(uid))
                || order.iter().collect::<HashSet<_>>() != known
                || order.len() != known.len()
            {
                return Err(invalid());
            }
            for row in std::mem::take(&mut self.document.workspaces) {
                let uid = row.workspace_uid.clone().expect("indexed workspace");
                prepared.entry(uid).or_insert(row);
            }
            self.document.workspaces = order
                .into_iter()
                .map(|uid| prepared.remove(&uid).expect("validated workspace order"))
                .collect();
            self.positions = positions(&self.document.workspaces);
        } else {
            if !delta.removed.is_empty()
                || prepared
                    .keys()
                    .filter(|uid| !self.positions.contains_key(*uid))
                    .count()
                    > 1
            {
                return Err(invalid());
            }
            for (uid, row) in prepared {
                if let Some(index) = self.positions.get(&uid) {
                    self.document.workspaces[index.expect("validated workspace position")] = row;
                } else {
                    self.positions
                        .insert(uid, Some(self.document.workspaces.len()));
                    self.document.workspaces.push(row);
                }
            }
        }
        if let Some(active) = delta.active_workspace {
            self.document.active_workspace = active;
        }
        if let Some(enabled) = delta.phone_allow_auto_mode {
            self.document
                .extra
                .insert("phone_allow_auto_mode".into(), enabled.into());
        }
        if let Some(repo) = delta.repo {
            if let Some(existing) = self
                .document
                .repos
                .iter_mut()
                .find(|existing| existing.dir == repo.dir && existing.location == repo.location)
            {
                *existing = repo;
            } else {
                self.document.repos.push(repo);
            }
        }
        self.revision = delta.revision;
        Ok(())
    }
}

fn positions(rows: &[WorkspaceConfig]) -> HashMap<String, Option<usize>> {
    let mut positions = HashMap::with_capacity(rows.len());
    for (index, row) in rows.iter().enumerate() {
        if let Some(uid) = &row.workspace_uid {
            positions
                .entry(uid.clone())
                .and_modify(|position| *position = None)
                .or_insert(Some(index));
        }
    }
    positions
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
    SetPhoneAutoMode {
        enabled: bool,
    },
    ImportLegacyTabs {
        workspace_uid: String,
        import_id: String,
        settings: serde_json::Map<String, serde_json::Value>,
        tabs: Vec<serde_json::Value>,
        bottom_terminals: Vec<serde_json::Value>,
    },
    Reorder {
        workspace_uids: Vec<String>,
    },
    SelectWorkspace {
        workspace_uid: String,
        active_tab: Option<usize>,
        collapsed_issue_groups: Option<Vec<crate::issues::IssueGroup>>,
    },
    PatchWorkspace {
        workspace_uid: String,
        fields: serde_json::Map<String, serde_json::Value>,
    },
    MoveTab {
        workspace_uid: String,
        destination_uid: String,
        catalog_tab_id: String,
        before_tab_id: Option<String>,
    },
    ParkWorkspace {
        workspace_uid: String,
        parked: crate::workspace_config::ParkedInfo,
        keep_running: bool,
    },
    WakePark {
        workspace_uid: String,
        park_id: String,
        session_uid: String,
        reason: crate::park::WakeReason,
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
            Self::PatchWorkspace { workspace_uid, .. }
            | Self::MoveTab { workspace_uid, .. }
            | Self::ParkWorkspace { workspace_uid, .. }
            | Self::WakePark { workspace_uid, .. }
            | Self::SelectWorkspace { workspace_uid, .. }
            | Self::ImportLegacyTabs { workspace_uid, .. } => Some(workspace_uid),
            Self::OpenFolder { .. }
            | Self::CreateWorkspace { .. }
            | Self::Reorder { .. }
            | Self::SetPhoneAutoMode { .. } => None,
        }
    }
}

impl RemoteAgentBackend {
    pub async fn activate_catalog(
        &self,
        source_root: String,
        accept_unflushed_iced: bool,
        accept_unflushed_gpui: bool,
        replace_catalog_id: Option<String>,
    ) -> Result<CatalogDocument, RemoteAgentClientError> {
        let mut request = Request::new(CatalogActivateRequest {
            source_root,
            accept_unflushed_iced,
            accept_unflushed_gpui,
            replace_catalog_id,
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

    pub async fn resolve_catalog_checkout(
        &self,
        catalog_id: String,
        cwd: String,
    ) -> Result<CatalogAdmission, RemoteAgentClientError> {
        let mut request = Request::new(CatalogResolveCheckoutRequest { catalog_id, cwd });
        self.authorize(&mut request)?;
        WorkspaceCatalogClient::new(connect_channel(&self.config().endpoint).await?)
            .resolve_checkout(request)
            .await
            .map(tonic::Response::into_inner)
            .map_err(|err| catalog_error("resolve host workspace", err))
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
            removed: vec![],
            order: None,
            active_workspace: None,
            phone_allow_auto_mode: None,
            repo: None,
        };
        let rename = ChangedRow {
            workspace_uid: "first".into(),
            row: row("first", "Renamed"),
        };
        assert!(projection
            .apply_delta(delta("remote", vec![rename.clone()]))
            .is_err());
        let wrong_row = ChangedRow {
            workspace_uid: "second".into(),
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
