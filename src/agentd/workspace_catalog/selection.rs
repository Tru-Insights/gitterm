use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use gitterm_core::{issues::IssueGroup, state_lock::StateLock};
use serde_json::Value;
use tokio::sync::{broadcast, oneshot};

use super::{
    disk, open_ordinal, unique_index, CatalogError, Delta, MutationOutcome, Receipt, Result,
    WriterState,
};

pub(super) struct Request {
    pub catalog_id: Option<String>,
    pub workspace_uid: String,
    pub active_tab: Option<usize>,
    pub collapsed_issue_groups: Option<Vec<IssueGroup>>,
    pub reply: oneshot::Sender<Result<MutationOutcome>>,
}

pub(super) fn commit(
    lock: &StateLock,
    deltas: &broadcast::Sender<Arc<Delta>>,
    state: &mut WriterState,
    batch: Vec<Request>,
) {
    let mut processed = Vec::with_capacity(batch.len());
    let mut batch = batch.into_iter();
    let result = disk::with_document_lock(lock, || {
        state.finish_pending(lock, deltas)?;
        let catalog = state.catalog.as_ref().map_err(Clone::clone)?;
        let snapshot = &catalog.snapshot;
        let rows = snapshot
            .document
            .get("workspaces")
            .and_then(Value::as_array)
            .ok_or_else(|| CatalogError::Invalid("catalog has no workspace row array".into()))?;
        let mut updates = BTreeMap::<(usize, &str), Value>::new();
        let mut active = None;
        for request in batch.by_ref() {
            let result = if request
                .catalog_id
                .as_deref()
                .is_some_and(|id| id != snapshot.catalog_id)
            {
                Err(CatalogError::Target)
            } else {
                unique_index(rows, "workspace_uid", &request.workspace_uid).and_then(|index| {
                    let row = &rows[index];
                    if row["active"].as_bool() == Some(false) {
                        return Err(CatalogError::Target);
                    }
                    if let Some(tab) = request.active_tab {
                        if row["tabs"].as_array().is_none_or(|tabs| tab >= tabs.len()) {
                            return Err(CatalogError::Target);
                        }
                        if !catalog.presentation_owned {
                            updates.insert((index, "active_tab"), serde_json::json!(tab));
                        }
                    }
                    if let Some(groups) = request
                        .collapsed_issue_groups
                        .filter(|_| !catalog.presentation_owned)
                    {
                        updates
                            .insert((index, "collapsed_issue_groups"), serde_json::json!(groups));
                    }
                    if !catalog.presentation_owned {
                        active = Some(index);
                    }
                    Ok(request.workspace_uid)
                })
            };
            processed.push((request.reply, result));
        }
        updates.retain(|&(index, key), next| rows[index].get(key) != Some(next));
        let active = active
            .and_then(|index| open_ordinal(rows, index))
            .filter(|index| {
                snapshot.document.get("active_workspace") != Some(&serde_json::json!(index))
            });
        if updates.is_empty() && active.is_none() {
            return Ok((catalog.receipt(), None));
        }
        let mut next = catalog.clone();
        let rows = next.rows()?;
        let mut changed = BTreeSet::new();
        for ((index, key), value) in updates {
            rows[index]
                .as_object_mut()
                .ok_or(CatalogError::Target)?
                .insert(key.into(), value);
            changed.insert(index);
        }
        if let Some(active) = active {
            next.select(active);
        }
        let delta = next.delta(changed, None, active, None, None, None)?;
        if let Some(delta) = &delta {
            next.mark_row_revisions(delta);
        }
        let receipt = next.receipt();
        let delta = delta.map(Arc::new);
        state.commit(lock, deltas, next, delta.clone())?;
        Ok((receipt, delta))
    });
    for (reply, target) in processed {
        let _ = reply.send(target.and_then(|workspace_uid| {
            result.clone().map(|(receipt, delta)| {
                (
                    Receipt {
                        workspace_uid: Some(workspace_uid),
                        ..receipt
                    },
                    delta,
                )
            })
        }));
    }
    for request in batch {
        let _ = request.reply.send(result.clone());
    }
}
