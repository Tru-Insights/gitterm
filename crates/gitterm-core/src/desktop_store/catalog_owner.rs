use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use crate::{
    remote::{
        catalog::{CatalogDelta, CatalogProjection, ChangedRow, Mutation, OwnerWorkspaceEdit},
        client::{RemoteAgentBackend, RemoteAgentClientError},
        protocol::v6::{
            catalog_watch_event, CatalogDocument, CatalogMutationReceipt, CatalogWatchEvent,
        },
    },
    workspace_config::WorkspacesFile,
};

struct Pending {
    mutation: Mutation,
    expected_revision: u64,
    intent_id: String,
}

/// The desktop's acknowledged projection while actions are serialized by its
/// existing worker. The owning agent validates and persists each command.
pub(super) struct CatalogOwner {
    backend: RemoteAgentBackend,
    runtime: tokio::runtime::Runtime,
    pub(super) catalog_id: String,
    pub(super) revision: u64,
    pending: Option<Pending>,
    pub(super) projection: CatalogProjection,
    pub(super) stale: Option<String>,
}

impl CatalogOwner {
    pub(super) fn new(
        backend: RemoteAgentBackend,
        initial: CatalogDocument,
    ) -> Result<Self, String> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("Start workspace transport: {error}"))?;
        Ok(Self {
            backend,
            runtime,
            catalog_id: initial.catalog_id.clone(),
            revision: initial.revision,
            pending: None,
            projection: CatalogProjection::from_snapshot(initial)
                .map_err(|error| error.to_string())?,
            stale: None,
        })
    }

    pub(super) fn settle(&mut self) -> Result<Option<CatalogMutationReceipt>, String> {
        self.pending
            .take()
            .map(|pending| self.send(pending))
            .transpose()
    }

    pub(super) fn mutate(&mut self, mutation: Mutation) -> Result<CatalogMutationReceipt, String> {
        if let Some(stale) = &self.stale {
            return Err(format!("Host workspaces are stale: {stale}"));
        }
        self.send(Pending {
            mutation,
            expected_revision: self.revision,
            intent_id: uuid::Uuid::new_v4().to_string(),
        })
    }

    fn send(&mut self, pending: Pending) -> Result<CatalogMutationReceipt, String> {
        let response = self.runtime.block_on(async {
            tokio::time::timeout(
                Duration::from_secs(15),
                self.backend.mutate_catalog(
                    self.catalog_id.clone(),
                    pending.expected_revision,
                    pending.intent_id.clone(),
                    &pending.mutation,
                ),
            )
            .await
            .map_err(|_| RemoteAgentClientError::new("Workspace command timed out"))
        });
        match response {
            Ok(Ok(receipt)) => Ok(receipt),
            Ok(Err(error)) if error.is_transport_unavailable() => {
                self.pending = Some(pending);
                Err(error.to_string())
            }
            Ok(Err(error)) => Err(error.to_string()),
            Err(error) => {
                self.pending = Some(pending);
                Err(error.to_string())
            }
        }
    }

    pub(super) fn accept_receipt(
        &mut self,
        receipt: &CatalogMutationReceipt,
    ) -> Result<(), String> {
        if receipt.catalog_id != self.catalog_id {
            return Err(
                "The owning agent returned a receipt for a different workspace catalog".into(),
            );
        }
        if receipt.revision > self.projection.revision {
            if !receipt.delta_json.is_empty() {
                let delta: CatalogDelta = serde_json::from_slice(&receipt.delta_json)
                    .map_err(|error| format!("Decode workspace command delta: {error}"))?;
                if delta.catalog_id != receipt.catalog_id || delta.revision != receipt.revision {
                    return Err(
                        "The owning agent returned an invalid workspace command delta".into(),
                    );
                }
                if delta.from_revision == self.projection.revision {
                    self.projection
                        .apply_delta(delta)
                        .map_err(|error| error.to_string())?;
                }
            }
            if receipt.revision > self.projection.revision {
                self.resync()?;
                if receipt.revision > self.projection.revision {
                    return Err(
                        "Workspace catalog resync did not include the committed revision".into(),
                    );
                }
            }
        }
        self.revision = self.projection.revision;
        Ok(())
    }

    fn resync(&mut self) -> Result<(), String> {
        let wire = self.runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(15), self.backend.catalog_snapshot())
                .await
                .map_err(|_| "Read host workspaces timed out".to_owned())?
                .map_err(|error| error.to_string())
        })?;
        if wire.catalog_id != self.catalog_id {
            return Err(
                "The workspace catalog was replaced. Reopen GitTerm to connect to it.".into(),
            );
        }
        self.projection =
            CatalogProjection::from_snapshot(wire).map_err(|error| error.to_string())?;
        self.revision = self.projection.revision;
        self.stale = None;
        Ok(())
    }
    pub(super) fn accept_watch(&mut self, event: CatalogWatchEvent) -> Result<bool, String> {
        match event.event {
            Some(catalog_watch_event::Event::Snapshot(snapshot)) => {
                if snapshot.catalog_id != self.catalog_id {
                    return Err(
                        "The workspace catalog was replaced. Reopen GitTerm to connect to it."
                            .into(),
                    );
                }
                if snapshot.revision < self.projection.revision {
                    return Ok(false);
                }
                let changed = snapshot.revision != self.projection.revision;
                self.projection = CatalogProjection::from_snapshot(snapshot)
                    .map_err(|error| error.to_string())?;
                self.revision = self.projection.revision;
                self.stale = None;
                Ok(changed)
            }
            Some(catalog_watch_event::Event::DeltaJson(bytes)) => {
                let delta: CatalogDelta =
                    serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
                if delta.revision <= self.projection.revision {
                    return Ok(false);
                }
                self.projection
                    .apply_delta(delta)
                    .map_err(|error| error.to_string())?;
                self.revision = self.projection.revision;
                self.stale = None;
                Ok(true)
            }
            Some(catalog_watch_event::Event::RepoKeys(_)) => Ok(false),
            None => Err("Workspace catalog sent an empty update".into()),
        }
    }
}

pub(super) fn owner_edit(
    previous: &WorkspacesFile,
    next: &mut WorkspacesFile,
) -> Result<Option<Mutation>, String> {
    let mut prior = HashMap::with_capacity(previous.workspaces.len());
    for workspace in &previous.workspaces {
        let uid = workspace
            .workspace_uid
            .as_deref()
            .ok_or("Host workspace has no UID")?;
        if prior.insert(uid, workspace).is_some() {
            return Err(format!("Host workspace UID {uid} is ambiguous"));
        }
    }
    let mut used = HashSet::new();
    let mut rows = vec![];
    let mut order = Vec::with_capacity(next.workspaces.len());
    for workspace in &mut next.workspaces {
        let uid = workspace
            .workspace_uid
            .get_or_insert_with(|| uuid::Uuid::new_v4().to_string())
            .clone();
        if !used.insert(uid.clone()) {
            return Err(format!("Workspace UID {uid} was used twice"));
        }
        order.push(uid.clone());
        let previous = prior.remove(uid.as_str());
        if previous != Some(&*workspace) {
            rows.push(ChangedRow {
                workspace_uid: uid,
                row: serde_json::to_value(&*workspace).map_err(|error| error.to_string())?,
            });
        }
    }
    let closed: Vec<_> = prior.keys().map(|uid| (*uid).to_owned()).collect();
    let order_changed = !previous
        .workspaces
        .iter()
        .filter_map(|row| row.workspace_uid.as_ref())
        .eq(&order);
    let active_workspace =
        (next.active_workspace != previous.active_workspace).then_some(next.active_workspace);
    let repos = (next.repos != previous.repos).then(|| next.repos.clone());
    let collapsed_repo_groups = (next.collapsed_repo_groups != previous.collapsed_repo_groups)
        .then(|| next.collapsed_repo_groups.clone());
    if closed.is_empty()
        && !order_changed
        && repos.is_none()
        && collapsed_repo_groups.is_none()
        && active_workspace.is_none()
    {
        let patch = match rows.as_slice() {
            [changed] => previous
                .workspaces
                .iter()
                .find(|row| row.workspace_uid.as_ref() == Some(&changed.workspace_uid))
                .zip(
                    next.workspaces
                        .iter()
                        .find(|row| row.workspace_uid.as_ref() == Some(&changed.workspace_uid)),
                )
                .map(|(before, after)| replaceable_tab_fields(before, after))
                .transpose()?
                .flatten()
                .map(|tabs| Mutation::PatchTabFields {
                    workspace_uid: changed.workspace_uid.clone(),
                    tabs,
                }),
            _ => None,
        };
        if patch.is_some() {
            return Ok(patch);
        }
    }
    if closed.is_empty() && !order_changed && repos.is_none() && collapsed_repo_groups.is_none() {
        if rows.is_empty() && active_workspace.is_none() {
            return Ok(None);
        }
        if let Some(selected) = next
            .workspaces
            .iter()
            .filter(|row| row.active)
            .nth(next.active_workspace)
        {
            if let Some(uid) = &selected.workspace_uid {
                let before = previous
                    .workspaces
                    .iter()
                    .find(|row| row.workspace_uid.as_deref() == Some(uid));
                if let Some(before) = before {
                    let compatible = match rows.as_slice() {
                        [] => true,
                        [changed] if &changed.workspace_uid == uid => {
                            let mut after = selected.clone();
                            after.active_tab = before.active_tab;
                            after.collapsed_issue_groups = before.collapsed_issue_groups.clone();
                            after == *before
                                && !(selected.active_tab.is_none() && before.active_tab.is_some())
                        }
                        _ => false,
                    };
                    if compatible {
                        return Ok(Some(Mutation::SelectWorkspace {
                            workspace_uid: uid.clone(),
                            active_tab: selected
                                .active_tab
                                .filter(|_| before.active_tab != selected.active_tab),
                            collapsed_issue_groups: (before.collapsed_issue_groups
                                != selected.collapsed_issue_groups)
                                .then(|| selected.collapsed_issue_groups.clone()),
                        }));
                    }
                }
            }
        }
    }
    Ok(Some(Mutation::CommitOwnerEdit(OwnerWorkspaceEdit {
        opened_folder: None,
        work_park_claim: None,
        claims_new_chats: None,
        workspaces: rows,
        closed,
        order: order_changed.then_some(order),
        active_workspace,
        repos,
        collapsed_repo_groups,
    })))
}

fn replaceable_tab_fields(
    before: &crate::workspace_config::WorkspaceConfig,
    after: &crate::workspace_config::WorkspaceConfig,
) -> Result<Option<Vec<crate::remote::catalog::ChangedTabFields>>, String> {
    use crate::remote::catalog::{ChangedTabFields, CATALOG_TAB_ID};

    if before.tabs.len() != after.tabs.len() {
        return Ok(None);
    }
    let mut without_edits = after.clone();
    without_edits.tabs.clone_from(&before.tabs);
    if *before != without_edits {
        return Ok(None);
    }
    let mut tabs = Vec::new();
    for (before, after) in before.tabs.iter().zip(&after.tabs) {
        if before == after {
            continue;
        }
        let Some(id) = before
            .extra
            .get(CATALOG_TAB_ID)
            .and_then(serde_json::Value::as_str)
        else {
            return Ok(None);
        };
        let mut unchanged = after.clone();
        unchanged.dir.clone_from(&before.dir);
        unchanged.repo_dir.clone_from(&before.repo_dir);
        unchanged
            .chat_session_id
            .clone_from(&before.chat_session_id);
        unchanged
            .startup_command
            .clone_from(&before.startup_command);
        unchanged.worker_shutdown_refused = before.worker_shutdown_refused;
        if *before != unchanged {
            return Ok(None);
        }
        let mut fields = serde_json::Map::new();
        for (field, changed, value) in [
            ("dir", before.dir != after.dir, after.dir.clone().into()),
            (
                "repo_dir",
                before.repo_dir != after.repo_dir,
                after.repo_dir.clone().into(),
            ),
            (
                "chat_session_id",
                before.chat_session_id != after.chat_session_id,
                after.chat_session_id.clone().into(),
            ),
            (
                "startup_command",
                before.startup_command != after.startup_command,
                after.startup_command.clone().into(),
            ),
            (
                "worker_shutdown_refused",
                before.worker_shutdown_refused != after.worker_shutdown_refused,
                after.worker_shutdown_refused.into(),
            ),
        ] {
            if changed {
                fields.insert(field.into(), value);
            }
        }
        tabs.push(ChangedTabFields {
            catalog_tab_id: id.into(),
            fields,
        });
    }
    Ok((!tabs.is_empty()).then_some(tabs))
}

/// Owned by the desktop worker, outside the UI executor. Reconnecting gets a
/// snapshot directly from the bound agent before any further deltas arrive.
pub(super) fn watch(
    backend: RemoteAgentBackend,
    mut stopped: tokio::sync::watch::Receiver<bool>,
    publish: impl Fn(Result<crate::remote::protocol::v6::CatalogWatchEvent, String>) -> bool
        + Send
        + 'static,
) -> Result<(), String> {
    std::thread::Builder::new()
        .name("desktop-catalog-watch".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    publish(Err(format!("Start catalog subscription: {error}")));
                    return;
                }
            };
            runtime.block_on(async move {
                let mut last_issue = None;
                loop {
                    let connected = tokio::select! {
                        _ = stopped.changed() => return,
                        result = backend.watch_owner_catalog() => result,
                    };
                    let issue = match connected {
                        Ok(mut stream) => loop {
                            let event = tokio::select! {
                                _ = stopped.changed() => return,
                                event = stream.message() => event,
                            };
                            match event {
                                Ok(Some(event)) => {
                                    last_issue = None;
                                    if !publish(Ok(event)) {
                                        return;
                                    }
                                }
                                Ok(None) => break "The workspace stream closed".into(),
                                Err(error) => break error.message().into(),
                            }
                        },
                        Err(error) => error.to_string(),
                    };
                    if last_issue.as_ref() != Some(&issue) {
                        last_issue = Some(issue.clone());
                        if !publish(Err(issue)) {
                            return;
                        }
                    }
                    tokio::select! {
                        _ = stopped.changed() => return,
                        _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                    }
                }
            });
        })
        .map(|_| ())
        .map_err(|error| format!("Start catalog subscription: {error}"))
}

#[test]
fn a_contiguous_receipt_updates_the_projection_without_another_rpc() {
    use crate::remote::client::RemoteAgentClientConfig;

    let backend = RemoteAgentBackend::new(
        RemoteAgentClientConfig {
            remote_id: "fixture".into(),
            name: "Fixture".into(),
            endpoint: "http://127.0.0.1:0".into(),
            token_ref: "fixture".into(),
        },
        |_| panic!("applying a contiguous receipt must not call the agent"),
        "fixture",
    );
    let mut catalog = CatalogOwner::new(
        backend,
        CatalogDocument {
            catalog_id: "fixture".into(),
            revision: 1,
            document_json: br#"{"workspaces":[],"active_workspace":0}"#.to_vec(),
            activation_json: vec![],
            repo_keys_follow: false,
        },
    )
    .unwrap();
    let bytes = serde_json::to_vec(&serde_json::json!({
        "catalog_id": "fixture", "from_revision": 1, "revision": 2,
        "rows": [], "phone_allow_auto_mode": true
    }))
    .unwrap();
    catalog
        .accept_receipt(&CatalogMutationReceipt {
            catalog_id: "fixture".into(),
            revision: 2,
            delta_json: bytes.clone(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        catalog.projection.document.extra["phone_allow_auto_mode"],
        true
    );
    assert_eq!(catalog.revision, 2);
    assert!(!catalog
        .accept_watch(CatalogWatchEvent {
            event: Some(catalog_watch_event::Event::DeltaJson(bytes))
        })
        .unwrap());
}

#[test]
fn a_receipt_uses_a_queued_watch_delta_before_requesting_a_snapshot() {
    use super::{acknowledged, load, Snapshot, StoreState};
    use crate::remote::client::RemoteAgentClientConfig;

    let backend = RemoteAgentBackend::new(
        RemoteAgentClientConfig {
            remote_id: "fixture".into(),
            name: "Fixture".into(),
            endpoint: "http://127.0.0.1:0".into(),
            token_ref: "fixture".into(),
        },
        |_| panic!("the queued watch update makes the receipt contiguous"),
        "fixture",
    );
    let catalog = CatalogOwner::new(
        backend,
        CatalogDocument {
            catalog_id: "fixture".into(),
            revision: 1,
            document_json: br#"{"workspaces":[],"active_workspace":0}"#.to_vec(),
            activation_json: vec![],
            repo_keys_follow: false,
        },
    )
    .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let (send, catalog_events) = std::sync::mpsc::channel();
    let mut state = StoreState {
        snapshot: Snapshot {
            workspaces: acknowledged(catalog.projection.document.clone()),
            settings: load(&temp.path().join("settings.json")),
        },
        settings_held_by_agent: false,
        catalog: Some(catalog),
        catalog_revision: 1,
        catalog_events,
        device_views: None,
        catalog_updates: None,
        published_workspaces: None,
        repo_keys: None,
    };
    send.send(Ok(CatalogWatchEvent {
        event: Some(catalog_watch_event::Event::DeltaJson(
            br#"{"catalog_id":"fixture","from_revision":1,"revision":2,"rows":[],"phone_allow_auto_mode":true}"#.to_vec(),
        )),
    })).unwrap();
    state.accept_catalog_receipt(&CatalogMutationReceipt {
        catalog_id: "fixture".into(),
        revision: 3,
        delta_json: br#"{"catalog_id":"fixture","from_revision":2,"revision":3,"rows":[],"active_workspace":0}"#.to_vec(),
        ..Default::default()
    }).unwrap();
    assert_eq!(state.catalog_revision, 3);
    let catalog = state.catalog.unwrap();
    assert_eq!(
        catalog.projection.document.extra["phone_allow_auto_mode"],
        true
    );
}
