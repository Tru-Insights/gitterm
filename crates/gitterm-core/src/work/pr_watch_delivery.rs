//! Durable PR notifications using the task host's existing delivery boundary.
use super::pr_watch::{auto_tells, LivePrs};
use crate::task_host::exec::{DeliveryRequest, DeliverySink, DeliveryStatus};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

#[derive(serde::Serialize, serde::Deserialize)]
struct Pending {
    id: String,
    uid: String,
    prompt: String,
    items: Vec<(String, String)>,
}
pub struct AutoTell {
    path: PathBuf,
    pending: Vec<Pending>,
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
        Ok(Self { path, pending })
    }
    fn save(&self) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(&self.pending)
            .map_err(|e| format!("Encode PR deliveries: {e}"))?;
        crate::merge_plan::write_atomically(&self.path, &bytes)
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
        let current = live.snapshot();
        let mut snapshot = current.clone();
        let reserved: HashSet<_> = self
            .pending
            .iter()
            .flat_map(|p| p.items.iter().cloned())
            .collect();
        for (pr, key) in reserved {
            if let Some(item) = snapshot
                .watch
                .prs
                .get_mut(&pr)
                .and_then(|p| p.news.iter_mut().find(|n| n.key == key))
            {
                item.told = true;
            }
        }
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
        for tell in auto_tells(&snapshot, &eligible, chrono::Utc::now()) {
            self.pending.push(Pending {
                id: uuid::Uuid::new_v4().to_string(),
                uid: recipients[&tell.root].clone(),
                prompt: tell.prompt,
                items: tell.items,
            });
        }
        // Persist before any send. Unknown outcomes always reuse the same UUID.
        if !self.pending.is_empty() {
            self.save()?;
        }
        let mut completed = Vec::new();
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
                    if !pending.items.iter().any(|(pr, key)| {
                        current.watch.prs.get(pr).is_some_and(|pr| {
                            pr.news.iter().find(|n| n.key == *key).is_some_and(|item| {
                                crate::prs::auto_tell_due(pr, item, chrono::Utc::now())
                            })
                        })
                    }) {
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
                DeliveryStatus::Delivered => match live.mark_told(&pending.items) {
                    Ok(()) => completed.push(pending.id.clone()),
                    Err(error) => errors.push(format!("Save told PR news {}: {error}", pending.id)),
                },
                DeliveryStatus::Held => {}
                // Failed guarantees nothing was submitted. Keep the news
                // untold so the normal eligibility rules can retry it later.
                DeliveryStatus::Failed { detail } => {
                    completed.push(pending.id.clone());
                    errors.push(format!("PR delivery {} failed: {detail}", pending.id));
                }
            }
        }
        if !completed.is_empty() {
            self.pending.retain(|p| !completed.contains(&p.id));
            self.save()?;
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}
