//! Durable PR notifications using the task host's existing delivery boundary.
use super::pr_watch::{auto_tells, LivePrs};
use crate::task_host::exec::{DeliveryRequest, DeliverySink, DeliveryStatus};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Pending {
    id: String,
    uid: String,
    prompt: String,
    items: Vec<(String, String)>,
}
pub struct AutoTell {
    path: PathBuf,
    pending: Vec<Pending>,
    dirty: bool,
}
impl AutoTell {
    pub fn load(root: &std::path::Path) -> Result<Self, String> {
        let path = root.join("pr-deliveries.json");
        let pending = match std::fs::read(&path) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).map_err(|e| format!("Read PR deliveries: {e}"))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(format!("Read PR deliveries: {e}")),
        };
        Ok(Self {
            path,
            pending,
            dirty: false,
        })
    }
    pub fn has_new_delivery(live: &LivePrs, recipients: &HashMap<String, String>) -> bool {
        if recipients.is_empty() {
            return false;
        }
        let now = chrono::Utc::now();
        live.read(|snapshot| {
            snapshot
                .groups
                .values()
                .flatten()
                .filter(|group| recipients.contains_key(&group.root))
                .flat_map(|group| &group.prs)
                .filter_map(|pr| snapshot.watch.prs.get(&pr.key.id()))
                .any(|pr| {
                    pr.news
                        .iter()
                        .any(|item| crate::prs::auto_tell_due(pr, item, now))
                })
        })
    }

    pub fn has_pending(&self) -> bool {
        self.dirty || !self.pending.is_empty()
    }

    async fn save_dirty(&mut self) -> Result<(), String> {
        if !self.dirty {
            return Ok(());
        }
        let path = self.path.clone();
        let pending = self.pending.clone();
        tokio::task::spawn_blocking(move || {
            let bytes = serde_json::to_vec_pretty(&pending)
                .map_err(|error| format!("Encode PR deliveries: {error}"))?;
            crate::merge_plan::write_atomically(&path, &bytes)
        })
        .await
        .map_err(|error| format!("Save PR deliveries: {error}"))??;
        self.dirty = false;
        Ok(())
    }
    pub async fn tick(
        &mut self,
        live: &LivePrs,
        sink: &impl DeliverySink,
        recipients: &HashMap<String, String>,
        enabled: bool,
    ) -> Result<(), String> {
        if !enabled {
            return Ok(());
        }
        let reserved: HashSet<_> = self
            .pending
            .iter()
            .flat_map(|item| {
                item.items
                    .iter()
                    .map(|(pr, key)| (pr.as_str(), key.as_str()))
            })
            .collect();
        let mut errors = Vec::new();
        let mut eligible = HashSet::new();
        for (root, uid) in recipients {
            match sink.chat_state(uid) {
                Ok(Some(state)) if !state.busy => {
                    eligible.insert(root.clone());
                }
                Ok(_) => {}
                Err(error) => errors.push(format!("Read PR recipient {uid}: {error}")),
            }
        }
        let tells =
            live.read(|snapshot| auto_tells(snapshot, &eligible, &reserved, chrono::Utc::now()));
        for tell in tells {
            self.dirty = true;
            self.pending.push(Pending {
                id: uuid::Uuid::new_v4().to_string(),
                uid: recipients[&tell.root].clone(),
                prompt: tell.prompt,
                items: tell.items,
            });
        }
        // Persist before any send. Unknown outcomes always reuse the same UUID.
        self.save_dirty().await?;
        let mut completed = HashSet::new();
        let mut delivered = Vec::new();
        for pending in &self.pending {
            let receipt = match sink.receipt(&pending.id) {
                Ok(receipt) => receipt,
                Err(error) => {
                    errors.push(format!("Read PR receipt {}: {error}", pending.id));
                    continue;
                }
            };
            let status = match receipt {
                Some(status @ (DeliveryStatus::Delivered | DeliveryStatus::Failed { .. })) => {
                    status
                }
                _ => {
                    // New deliveries contain one event. Legacy multi-event batches
                    // keep their immutable UUID/prompt if any event is still due:
                    // dropping or rewriting an uncertain send could lose or duplicate news.
                    let still_due = live.read(|snapshot| {
                        pending.items.iter().any(|(pr, key)| {
                            snapshot.watch.prs.get(pr).is_some_and(|pr| {
                                pr.news.iter().find(|n| n.key == *key).is_some_and(|item| {
                                    crate::prs::auto_tell_due(pr, item, chrono::Utc::now())
                                })
                            })
                        })
                    });
                    if !still_due {
                        continue;
                    }
                    match sink.chat_state(&pending.uid) {
                        Ok(Some(state)) if !state.busy => {}
                        Ok(_) => continue,
                        Err(error) => {
                            errors.push(format!("Read PR recipient {}: {error}", pending.uid));
                            continue;
                        }
                    }
                    match sink
                        .deliver(DeliveryRequest {
                            id: pending.id.clone(),
                            session_uid: pending.uid.clone(),
                            prompt: pending.prompt.clone(),
                        })
                        .await
                    {
                        Ok(status) => status,
                        Err(error) => {
                            errors.push(format!("Send PR delivery {}: {error}", pending.id));
                            continue;
                        }
                    }
                }
            };
            match status {
                DeliveryStatus::Delivered => delivered.push(pending),
                DeliveryStatus::Held => {}
                // Failed guarantees nothing was submitted. Keep the news
                // untold so the normal eligibility rules can retry it later.
                DeliveryStatus::Failed { detail } => {
                    completed.insert(pending.id.clone());
                    errors.push(format!("PR delivery {} failed: {detail}", pending.id));
                }
            }
        }
        if !delivered.is_empty() {
            let items: Vec<_> = delivered
                .iter()
                .flat_map(|pending| pending.items.iter().cloned())
                .collect();
            let live = live.clone();
            match tokio::task::spawn_blocking(move || live.mark_told(&items)).await {
                Ok(Ok(())) => {
                    completed.extend(delivered.into_iter().map(|pending| pending.id.clone()))
                }
                Ok(Err(error)) => errors.push(format!("Save told PR news: {error}")),
                Err(error) => errors.push(format!("Join told PR news save: {error}")),
            }
        }
        if !completed.is_empty() {
            self.pending.retain(|p| !completed.contains(&p.id));
            self.dirty = true;
            self.save_dirty().await?;
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}
