//! Display projection of the owning Mac's catalog, streamed through the agent.
use gitterm_core::remote::{
    catalog::{CatalogDelta, HostWorkspace},
    client::{AgentWorkspace, RemoteAgentBackend},
    protocol::v6::{CatalogWatchEvent, catalog_watch_event::Event as Wire},
};
use std::collections::{HashMap, HashSet};
use tokio::sync::mpsc;

pub enum Event {
    Snapshot {
        catalog_id: String,
        revision: u64,
        workspaces: Vec<AgentWorkspace>,
    },
    Delta {
        catalog_id: String,
        from_revision: u64,
        revision: u64,
        rows: Vec<AgentWorkspace>,
        removed: Vec<String>,
        order: Option<Vec<String>>,
    },
    Unavailable(String),
}

#[derive(Default)]
pub(crate) struct Position {
    catalog_id: String,
    revision: u64,
    indices: HashMap<String, Option<usize>>,
}

impl Position {
    pub(crate) fn apply(
        &mut self,
        delta: Event,
        current: &mut Vec<AgentWorkspace>,
    ) -> Result<bool, String> {
        match delta {
            Event::Snapshot {
                catalog_id,
                revision,
                workspaces,
            } => {
                self.catalog_id = catalog_id;
                self.revision = revision;
                if *current == workspaces {
                    self.indices = index_rows(current);
                    return Ok(false);
                }
                self.indices = index_rows(&workspaces);
                *current = workspaces;
                Ok(true)
            }
            Event::Delta {
                catalog_id,
                from_revision,
                revision,
                rows,
                removed,
                order,
            } => {
                if catalog_id != self.catalog_id || from_revision != self.revision {
                    return Err("Host workspace catalog changed; reconnecting".into());
                }
                let mut updates = Vec::with_capacity(rows.len());
                let mut seen = HashSet::new();
                for row in rows {
                    let uid = row
                        .workspace_uid
                        .as_deref()
                        .ok_or("Host workspace has no UID")?;
                    if !seen.insert(uid.to_owned())
                        || self.indices.get(uid).is_some_and(Option::is_none)
                    {
                        return Err("Host workspace UID is ambiguous".into());
                    }
                    updates.push((self.indices.get(uid).copied().flatten(), row));
                }
                let mut changed = false;
                if let Some(order) = order {
                    let removed: HashSet<_> = removed.into_iter().collect();
                    let mut by_id: HashMap<_, _> = current
                        .iter()
                        .filter_map(|workspace| {
                            workspace
                                .workspace_uid
                                .clone()
                                .map(|uid| (uid, workspace.clone()))
                        })
                        .collect();
                    if by_id.len() != current.len() {
                        return Err("Host workspace order contains an ambiguous UID".into());
                    }
                    by_id.retain(|uid, _| !removed.contains(uid));
                    for (_, row) in updates {
                        by_id.insert(row.workspace_uid.clone().expect("validated host UID"), row);
                    }
                    let mut reordered = Vec::with_capacity(order.len());
                    for uid in order {
                        reordered.push(by_id.remove(&uid).ok_or("Invalid host workspace order")?);
                    }
                    if !by_id.is_empty() {
                        return Err("Incomplete host workspace order".into());
                    }
                    if *current != reordered {
                        self.indices = index_rows(&reordered);
                        *current = reordered;
                        changed = true;
                    }
                } else {
                    if !removed.is_empty() {
                        return Err("Host workspace removals require an order".into());
                    }
                    for (position, row) in updates {
                        match position {
                            Some(index) if current[index] == row => {}
                            Some(index) => {
                                current[index] = row;
                                changed = true;
                            }
                            None => {
                                self.indices.insert(
                                    row.workspace_uid.clone().expect("validated host UID"),
                                    Some(current.len()),
                                );
                                current.push(row);
                                changed = true;
                            }
                        }
                    }
                }
                self.revision = revision;
                Ok(changed)
            }
            Event::Unavailable(error) => Err(error),
        }
    }
}

fn index_rows(rows: &[AgentWorkspace]) -> HashMap<String, Option<usize>> {
    let mut indices = HashMap::with_capacity(rows.len());
    for (index, row) in rows.iter().enumerate() {
        if let Some(uid) = &row.workspace_uid {
            indices
                .entry(uid.clone())
                .and_modify(|current| *current = None)
                .or_insert(Some(index));
        }
    }
    indices
}

fn project(row: HostWorkspace) -> AgentWorkspace {
    AgentWorkspace {
        workspace_uid: Some(row.workspace_uid),
        agent_enabled: true,
        name: row.name,
        dir: row.dir,
        repos: row.repos,
        color: row.color,
    }
}

fn decode(event: CatalogWatchEvent) -> Result<Event, String> {
    match event.event {
        Some(Wire::Snapshot(snapshot)) => {
            #[derive(serde::Deserialize)]
            struct Snapshot {
                workspaces: Vec<HostWorkspace>,
            }
            let document = serde_json::from_slice::<Snapshot>(&snapshot.document_json)
                .map_err(|_| "Invalid host workspace snapshot")?;
            Ok(Event::Snapshot {
                catalog_id: snapshot.catalog_id,
                revision: snapshot.revision,
                workspaces: document.workspaces.into_iter().map(project).collect(),
            })
        }
        Some(Wire::DeltaJson(bytes)) => {
            let delta = serde_json::from_slice::<CatalogDelta>(&bytes)
                .map_err(|_| "Invalid host workspace delta")?;
            let rows = delta
                .rows
                .into_iter()
                .map(|row| {
                    serde_json::from_value::<HostWorkspace>(row.row)
                        .map(project)
                        .map_err(|_| "Invalid host workspace row")
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Event::Delta {
                catalog_id: delta.catalog_id,
                from_revision: delta.from_revision,
                revision: delta.revision,
                rows,
                removed: delta.removed,
                order: delta.order,
            })
        }
        None => Err("Host workspace event was empty".into()),
    }
}

pub(crate) fn subscribe(backend: RemoteAgentBackend) -> Result<mpsc::Receiver<Event>, String> {
    let (send, events) = mpsc::channel(8);
    std::thread::Builder::new()
        .name("remote-workspace-catalog".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            match runtime {
                Ok(runtime) => runtime.block_on(async move {
                    let mut last_error = None;
                    loop {
                        let result = tokio::select! {
                            () = send.closed() => return,
                            result = backend.watch_catalog() => result,
                        };
                        let error = match result {
                            Ok(mut stream) => loop {
                                let result = tokio::select! {
                                    () = send.closed() => return,
                                    event = stream.message() => event,
                                };
                                match result {
                                    Ok(Some(event)) => match decode(event) {
                                        Ok(event) => {
                                            last_error = None;
                                            if send.send(event).await.is_err() {
                                                return;
                                            }
                                        }
                                        Err(error) => break error,
                                    },
                                    Ok(None) => break "Host workspace stream closed".into(),
                                    Err(error) => break error.message().to_owned(),
                                }
                            },
                            Err(error) => error.to_string(),
                        };
                        if last_error.as_ref() != Some(&error) {
                            last_error = Some(error.clone());
                            if send.send(Event::Unavailable(error)).await.is_err() {
                                return;
                            }
                        }
                        tokio::select! {
                            () = send.closed() => return,
                            () = tokio::time::sleep(std::time::Duration::from_secs(3)) => {}
                        }
                    }
                }),
                Err(error) => {
                    let _ = send.blocking_send(Event::Unavailable(format!(
                        "Start host workspace watch: {error}"
                    )));
                }
            }
        })
        .map_err(|error| format!("Start host workspace watch: {error}"))?;
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(uid: &str, name: &str) -> AgentWorkspace {
        AgentWorkspace {
            workspace_uid: Some(uid.into()),
            agent_enabled: true,
            name: name.into(),
            dir: "/host/project".into(),
            repos: vec![],
            color: "Blue".into(),
        }
    }

    #[test]
    fn host_stream_updates_uid_order_and_ignores_unchanged_rows() {
        let mut position = Position::default();
        let mut current = vec![];
        let first = row("A", "One");
        let second = row("B", "Two");
        assert!(
            position
                .apply(
                    Event::Snapshot {
                        catalog_id: "host".into(),
                        revision: 1,
                        workspaces: vec![first.clone(), second.clone()],
                    },
                    &mut current,
                )
                .unwrap()
        );
        let delta = |from_revision, rows, order| Event::Delta {
            catalog_id: "host".into(),
            from_revision,
            revision: from_revision + 1,
            rows,
            removed: vec![],
            order,
        };
        assert!(
            !position
                .apply(delta(1, vec![first.clone()], None), &mut current)
                .unwrap()
        );
        let renamed = row("B", "Renamed");
        assert!(
            position
                .apply(
                    delta(2, vec![renamed.clone()], Some(vec!["B".into(), "A".into()])),
                    &mut current,
                )
                .unwrap()
        );
        assert_eq!(current, [renamed, first]);
        assert!(
            position
                .apply(delta(8, vec![], None), &mut current)
                .is_err()
        );
    }
}
