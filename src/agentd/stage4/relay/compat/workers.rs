use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::{
    poll::{self, Feed, Lease, Pollers},
    *,
};
use gitterm_core::remote::catalog::{CatalogDelta, ChangedRow, HostWorkspace};
use tokio::time::{self, Instant, MissedTickBehavior};

type Workspaces = BTreeMap<String, HostWorkspace>;
type Rows = BTreeMap<String, BTreeMap<String, pb::WorkerSummary>>;

#[derive(Debug, PartialEq)]
pub(super) struct WorkerSample {
    pub workspaces: Arc<Workspaces>,
    pub rows: Rows,
    missing: BTreeSet<String>,
}

#[derive(Default)]
pub(super) struct Workers(Pollers<Uuid, Selection, WorkerSample>);
pub(super) type WorkerLease = Lease<Uuid, Selection, WorkerSample>;

pub(super) enum Selection {
    All,
    Selected(Vec<String>),
}

#[derive(PartialEq, Eq)]
struct Demand {
    all: bool,
    uids: BTreeSet<String>,
}

impl Demand {
    fn read(viewers: &BTreeMap<Uuid, Selection>) -> Self {
        let all = viewers
            .values()
            .any(|selection| matches!(selection, Selection::All));
        let uids = viewers
            .values()
            .filter_map(|selection| match selection {
                Selection::Selected(uids) => Some(uids),
                Selection::All => None,
            })
            .flatten()
            .cloned()
            .collect();
        Self { all, uids }
    }

    fn adds_to(&self, previous: &Self, workspaces: &Workspaces) -> bool {
        (self.all && !previous.all)
            || self
                .uids
                .iter()
                .any(|uid| !previous.uids.contains(uid) && !workspaces.contains_key(uid))
            || (!previous.all && !self.uids.is_subset(&previous.uids))
    }
}

impl Workers {
    pub fn subscribe(&self, remote: Remote, selection: Selection) -> WorkerLease {
        self.0
            .subscribe(remote.transport.link.generation, selection, move |feed| {
                run(feed, remote)
            })
    }

    pub async fn watch(
        &self,
        remote: Remote,
        request: pb::WatchWorkerSummariesRequest,
    ) -> Result<Stream<pb::WatchWorkerSummariesEvent>, Status> {
        if !remote
            .transport
            .link
            .hello(&remote)
            .await?
            .has("worker_summaries")
        {
            return Err(update_agent());
        }
        crate::agentd::server::worker_summaries::watch::validate_selection(
            &request.workspace_uids,
        )?;
        let lease = self.subscribe(remote, Selection::Selected(request.workspace_uids.clone()));
        let updates = lease.feed.samples.subscribe();
        let state = (
            lease,
            updates,
            request.workspace_uids,
            None,
            request.from.is_some(),
            0,
        );
        Ok(Stream::new(futures_util::stream::unfold(
            Some(state),
            |state| async move {
                let (lease, mut updates, uids, mut previous, reset, mut seq) = state?;
                loop {
                    let sample = match poll::next(&mut updates).await {
                        Ok(sample) => sample,
                        Err(status) => return Some((Err(status), None)),
                    };
                    if uids.iter().any(|uid| sample.missing.contains(uid)) {
                        return Some((
                            Err(Status::permission_denied("worker workspace is unavailable")),
                            None,
                        ));
                    }
                    // A joining view can see a sample collected before its scope
                    // joined the feed. Wait for those workspace rows.
                    let complete = uids.iter().all(|uid| sample.rows.contains_key(uid));
                    let rows = if complete {
                        let current = sample.clone();
                        let old = previous.clone();
                        let selected = uids.clone();
                        match tokio::task::spawn_blocking(move || {
                            worker_deltas(&selected, old.as_deref(), &current)
                        })
                        .await
                        {
                            Ok(rows) => rows,
                            Err(_) => {
                                return Some((
                                    Err(Status::internal("remote worker projection stopped")),
                                    None,
                                ))
                            }
                        }
                    } else {
                        Vec::new()
                    };
                    if complete && (previous.is_none() || !rows.is_empty()) {
                        seq += 1;
                        let snapshot = previous.is_none();
                        return Some((
                            Ok(pb::WatchWorkerSummariesEvent {
                                cursor: Some(pb::Stage7Cursor {
                                    agent_epoch: lease.feed.epoch.clone(),
                                    seq,
                                    ..Default::default()
                                }),
                                snapshot,
                                reset: snapshot && reset,
                                rows,
                            }),
                            Some((lease, updates, uids, Some(sample), reset, seq)),
                        ));
                    }
                    if updates.changed().await.is_err() {
                        return None;
                    }
                    if complete {
                        previous = Some(sample);
                    }
                }
            },
        )))
    }
}

fn worker_deltas(
    uids: &[String],
    previous: Option<&WorkerSample>,
    sample: &WorkerSample,
) -> Vec<pb::WorkerSummaryChange> {
    let mut rows = Vec::new();
    for uid in uids {
        let workers = &sample.rows[uid];
        let old = previous.and_then(|old| old.rows.get(uid));
        if old == Some(workers) {
            continue;
        }
        rows.extend(
            workers
                .iter()
                .filter(|(key, row)| old.and_then(|old| old.get(*key)) != Some(*row))
                .map(|(key, row)| pb::WorkerSummaryChange {
                    workspace_uid: uid.clone(),
                    row_id: key.clone(),
                    row: Some(row.clone()),
                }),
        );
        if let Some(old) = old {
            rows.extend(
                old.keys()
                    .filter(|key| !workers.contains_key(*key))
                    .map(|key| pb::WorkerSummaryChange {
                        workspace_uid: uid.clone(),
                        row_id: key.clone(),
                        row: None,
                    }),
            );
        }
    }
    rows
}

async fn run(feed: Arc<Feed<Selection, WorkerSample>>, remote: Remote) -> Result<(), Status> {
    let mut batch = None;
    let mut workspaces = Arc::new(Workspaces::new());
    let mut demand = feed.demand.subscribe();
    let mut schedule = time::interval(INTERVAL);
    schedule.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut retry = Retry::new(&remote);
    let mut listed = false;
    let mut previous = Demand {
        all: false,
        uids: BTreeSet::new(),
    };
    loop {
        tokio::select! {
            biased;
            () = retry.tick(&mut schedule) => {},
            result = demand.changed() => {
                if result.is_err() { return Ok(()); }
                let next = Demand::read(&demand.borrow());
                if retry.backing_off() || !next.adds_to(&previous, &workspaces) {
                    continue;
                }
                schedule.reset_at(Instant::now() + INTERVAL);
            }
        }
        let requested = Demand::read(&demand.borrow_and_update());
        let polled = async {
            let batch = if let Some(batch) = batch {
                batch
            } else {
                let hello = remote.transport.link.hello(&remote).await?;
                *batch.insert(
                    hello
                        .has("worker_summaries")
                        .then(|| hello.has("worker_summaries_batch")),
                )
            };
            // Refresh admission on an expansion to an unknown workspace or
            // when the host rejects a formerly admitted name.
            if !listed
                || requested
                    .uids
                    .iter()
                    .any(|uid| !previous.uids.contains(uid) && !workspaces.contains_key(uid))
            {
                workspaces = Arc::new(list(&remote).await?);
                listed = true;
            }
            let Some(batch) = batch else {
                // Chat Attention still has a catalog scope on a host that
                // predates worker summaries.
                return Ok(workspaces
                    .keys()
                    .map(|uid| (uid.clone(), BTreeMap::new()))
                    .collect());
            };
            match collect(&remote, &requested, &workspaces, batch).await {
                Err(status)
                    if matches!(
                        status.code(),
                        tonic::Code::PermissionDenied | tonic::Code::NotFound
                    ) =>
                {
                    workspaces = Arc::new(list(&remote).await?);
                    collect(&remote, &requested, &workspaces, batch).await
                }
                result => result,
            }
        }
        .await;
        let rows = match polled {
            Ok(rows) => rows,
            Err(status) => {
                schedule.reset_after(retry.next(&remote, status)?);
                continue;
            }
        };
        retry.reset();
        remote.verify_if_needed().await;
        let missing = requested
            .uids
            .iter()
            .filter(|uid| !workspaces.contains_key(*uid))
            .cloned()
            .collect();
        previous = requested;
        feed.publish(WorkerSample {
            workspaces: workspaces.clone(),
            rows,
            missing,
        });
    }
}

pub(super) fn workspace_uid(row: &pb::AgentWorkspace) -> String {
    row.workspace_uid
        .clone()
        .filter(|uid| !uid.is_empty())
        .unwrap_or_else(|| format!("legacy:{}", row.name))
}

pub(super) async fn list(remote: &Remote) -> Result<Workspaces, Status> {
    let response = remote
        .agent()
        .list_workspaces(remote.request(pb::ListWorkspacesRequest {}))
        .await?
        .into_inner();
    let mut counts = HashMap::new();
    for row in &response.workspaces {
        *counts.entry(row.name.as_str()).or_insert(0) += 1;
    }
    let mut uids = HashMap::new();
    for row in &response.workspaces {
        *uids.entry(workspace_uid(row)).or_insert(0) += 1;
    }
    Ok(response
        .workspaces
        .iter()
        .filter_map(|row| {
            let uid = workspace_uid(row);
            (row.agent_enabled && counts[&row.name.as_str()] == 1 && uids[&uid] == 1).then(|| {
                (
                    uid.clone(),
                    HostWorkspace {
                        workspace_uid: uid,
                        name: row.name.clone(),
                        dir: row.dir.clone(),
                        repos: row.repos.clone(),
                        color: row.color.clone(),
                        state: "open".into(),
                    },
                )
            })
        })
        .collect())
}

async fn collect(
    remote: &Remote,
    demand: &Demand,
    workspaces: &Workspaces,
    batch: bool,
) -> Result<Rows, Status> {
    let targets: Vec<_> = workspaces
        .iter()
        .filter(|(uid, _)| demand.all || demand.uids.contains(*uid))
        .collect();
    let mut groups = HashMap::new();
    let mut client = remote.agent();
    if batch {
        for targets in targets.chunks(256) {
            let names = targets
                .iter()
                .map(|(_, workspace)| workspace.name.clone())
                .collect();
            let response = client
                .list_worker_summaries(remote.request(pb::ListWorkerSummariesRequest {
                    workspaces: names,
                    ..Default::default()
                }))
                .await?
                .into_inner();
            groups.extend(
                response
                    .groups
                    .into_iter()
                    .map(|group| (group.workspace, group.workers)),
            );
        }
    } else {
        for (_, workspace) in &targets {
            let response = client
                .list_worker_summaries(remote.request(pb::ListWorkerSummariesRequest {
                    workspace: workspace.name.clone(),
                    ..Default::default()
                }))
                .await?
                .into_inner();
            groups.insert(workspace.name.clone(), response.workers);
        }
    }
    let targets: Vec<_> = targets
        .into_iter()
        .map(|(uid, workspace)| {
            (
                uid.clone(),
                groups.remove(&workspace.name).unwrap_or_default(),
            )
        })
        .collect();
    tokio::task::spawn_blocking(move || {
        targets
            .into_iter()
            .map(|(uid, workers)| {
                let mut occurrences = HashMap::new();
                let rows = workers
                    .into_iter()
                    .map(|row| {
                        let key = if row.delegation_id.is_empty() {
                            format!("task:{}", row.task_id)
                        } else {
                            format!("delegation:{}", row.delegation_id)
                        };
                        let occurrence = occurrences.entry(key.clone()).or_insert(0);
                        let id = format!("{key}:{occurrence}");
                        *occurrence += 1;
                        (id, row)
                    })
                    .collect();
                (uid, rows)
            })
            .collect()
    })
    .await
    .map_err(|_| Status::internal("remote worker projection stopped"))
}

#[derive(Default)]
pub(super) struct Catalogs(Pollers<Uuid, (), Workspaces>);

impl Catalogs {
    pub async fn watch(
        &self,
        remote: Remote,
        _: pb::CatalogSnapshotRequest,
    ) -> Result<Stream<pb::CatalogWatchEvent>, Status> {
        let id = format!("legacy:{}", remote.transport.link.id());
        let lease = self.0.subscribe(
            remote.transport.link.generation,
            (),
            move |feed| async move {
                let mut schedule = time::interval(INTERVAL);
                schedule.set_missed_tick_behavior(MissedTickBehavior::Skip);
                let mut retry = Retry::new(&remote);
                loop {
                    retry.tick(&mut schedule).await;
                    let workspaces = match list(&remote).await {
                        Ok(rows) => rows,
                        Err(status) => {
                            schedule.reset_after(retry.next(&remote, status)?);
                            continue;
                        }
                    };
                    retry.reset();
                    remote.verify_if_needed().await;
                    feed.publish(workspaces);
                }
            },
        );
        let updates = lease.feed.samples.subscribe();
        let state = (lease, updates, id, None, 0_u64);
        Ok(Stream::new(futures_util::stream::try_unfold(
            state,
            |(lease, mut updates, id, old, seq)| async move {
                if seq > 0 {
                    updates
                        .changed()
                        .await
                        .map_err(|_| Status::unavailable("remote catalog stopped"))?;
                }
                let current = poll::next(&mut updates).await?;
                let next = seq + 1;
                let catalog_id = id.clone();
                let rows = current.clone();
                let event =
                    tokio::task::spawn_blocking(move || catalog_frame(catalog_id, seq, old, rows))
                        .await
                        .map_err(|_| Status::internal("remote catalog projection stopped"))??;
                Ok(Some((event, (lease, updates, id, Some(current), next))))
            },
        )))
    }
}

fn catalog_frame(
    id: String,
    seq: u64,
    old: Option<Arc<Workspaces>>,
    current: Arc<Workspaces>,
) -> Result<pb::CatalogWatchEvent, Status> {
    use pb::catalog_watch_event::Event;
    let encoding = |_| Status::internal("remote catalog encoding failed");
    let revision = seq + 1;
    let event = if let Some(old) = old {
        let rows = current
            .iter()
            .filter(|(uid, row)| old.get(*uid) != Some(*row))
            .map(|(uid, row)| {
                Ok(ChangedRow {
                    workspace_uid: uid.clone(),
                    row: serde_json::to_value(row).map_err(encoding)?,
                })
            })
            .collect::<Result<_, Status>>()?;
        let removed = old
            .keys()
            .filter(|uid| !current.contains_key(*uid))
            .cloned()
            .collect();
        let delta = CatalogDelta {
            catalog_id: id,
            from_revision: seq,
            revision,
            rows,
            removed,
            order: Some(current.keys().cloned().collect()),
            active_workspace: None,
            phone_allow_auto_mode: None,
            repo: None,
            owner: None,
        };
        Event::DeltaJson(serde_json::to_vec(&delta).map_err(encoding)?)
    } else {
        let document = serde_json::json!({ "workspaces": current.values().collect::<Vec<_>>() });
        Event::Snapshot(pb::CatalogDocument {
            catalog_id: id,
            revision,
            document_json: serde_json::to_vec(&document).map_err(encoding)?,
            activation_json: vec![],
            repo_keys_follow: false,
        })
    };
    Ok(pb::CatalogWatchEvent { event: Some(event) })
}
