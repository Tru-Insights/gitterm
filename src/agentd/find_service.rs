//! Desktop Find RPCs over the agent's existing PR/index publications.
#![allow(clippy::result_large_err)] // The gRPC boundary returns Status by value.

#[cfg(feature = "find-test-fixture")]
pub(super) mod fixture;
pub(super) mod overview;
pub(super) mod ranking;
mod recreate;

use std::{
    collections::{HashMap, HashSet},
    path::{Component, PathBuf},
    sync::Arc,
};

use gitterm_core::{
    chats::ChatBackend,
    find::publication::{Publication, Scope, Snapshot},
};
use prost::Message;
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status};

use super::{
    device_identity::DeviceSignal,
    protocol::v6::{self as pb, find_server::Find},
    server::GitTermAgentService,
};

pub(super) use gitterm_core::remote::find::CAPABILITY;
const MAX_PAGE: usize = 200;
const FILTER_CHUNK: usize = 1_000;

type Stream<T> = ReceiverStream<Result<T, Status>>;

#[derive(Clone)]
pub(super) struct FindService {
    agent: GitTermAgentService,
    shared: bool,
    source: Arc<dyn Fn() -> Option<(Arc<Publication>, CancellationToken)> + Send + Sync>,
    #[cfg(feature = "find-test-fixture")]
    controls: Option<Arc<fixture::Controls>>,
}

struct Access {
    device: Option<String>,
    signal: Option<watch::Receiver<DeviceSignal>>,
}

impl Access {
    fn owner(&self) -> Result<&str, Status> {
        self.device.as_deref().ok_or_else(|| {
            Status::permission_denied("Find ranking requires a verified local owner")
        })
    }

    async fn ended(&mut self) {
        match &mut self.signal {
            Some(signal) => {
                let _ = signal.changed().await;
            }
            None => std::future::pending().await,
        }
    }
}

impl FindService {
    pub(super) fn new(agent: GitTermAgentService, shared: bool) -> Self {
        let owner = agent.clone();
        let source = Arc::new(move || {
            owner
                .task_host()
                .filter(|host| host.owns_tasks())
                .and_then(|host| host.find_source())
        });
        Self {
            agent,
            shared,
            source,
            #[cfg(feature = "find-test-fixture")]
            controls: None,
        }
    }

    async fn access<T: Send>(&self, request: Request<T>) -> Result<(Access, T), Status> {
        if request
            .metadata()
            .get(gitterm_core::remote::metadata::STAGE7_CAPABILITY)
            .map(|value| value.as_bytes())
            != Some(b"v1")
        {
            return Err(Status::failed_precondition(
                "Find requires gitterm-stage7: v1",
            ));
        }
        if self.shared {
            // The desktop bearer interceptor authenticates this listener.
            return Ok((
                Access {
                    device: None,
                    signal: None,
                },
                request.into_inner(),
            ));
        }
        let services = self
            .agent
            .stage4()
            .ok_or_else(|| Status::unavailable("local device verification unavailable"))?;
        let (device, signal, body) = super::stage4::relay::watch_device(&services, request).await?;
        Ok((
            Access {
                device: Some(device),
                signal: Some(signal),
            },
            body,
        ))
    }

    fn source(&self) -> Result<(Arc<Publication>, CancellationToken), Status> {
        (self.source)().ok_or_else(|| Status::unavailable("Find index owner is unavailable"))
    }
}

fn scope(input: Option<pb::FindScope>) -> Result<Scope, Status> {
    use pb::find_scope::Partition;
    match input.and_then(|input| input.partition) {
        None | Some(Partition::Host(true)) => Ok(Scope::Host),
        Some(Partition::WorkspaceUid(uid)) if !uid.is_empty() && uid.len() <= 128 => {
            Ok(Scope::Workspace(uid))
        }
        Some(Partition::Checkout(path)) => {
            let path = PathBuf::from(path);
            if !path.is_absolute()
                || path
                    .components()
                    .any(|part| matches!(part, Component::ParentDir))
            {
                return Err(Status::invalid_argument(
                    "Find requires an absolute checkout path",
                ));
            }
            // Exact match against the published checkout roots. A caller's
            // input never chooses a path for the agent to read.
            Ok(Scope::Checkout(path))
        }
        _ => Err(Status::invalid_argument("invalid Find scope")),
    }
}

struct Query {
    scope: Scope,
    scoped: bool,
    text: String,
    backends: Vec<ChatBackend>,
    size: usize,
    cursor: Option<pb::FindCursor>,
    revision: Option<pb::FindRevision>,
    ids: Vec<String>,
    count_wider: bool,
}

impl Query {
    fn decode(request: pb::FindQueryRequest) -> Result<Self, Status> {
        let size = match request.page_size as usize {
            0 => MAX_PAGE,
            size if size <= MAX_PAGE => size,
            _ => return Err(Status::invalid_argument("Find page size exceeds 200")),
        };
        if request.text.len() > 16_384 || request.backends.len() > ChatBackend::ALL.len() {
            return Err(Status::invalid_argument("Find query is too large"));
        }
        let backends = request
            .backends
            .iter()
            .map(|name| {
                ChatBackend::from_label(name)
                    .ok_or_else(|| Status::invalid_argument("unknown Find backend"))
            })
            .collect::<Result<_, _>>()?;
        let scoped = request.scope.is_some();
        let scope = scope(request.scope)?;
        if request.count_wider && request.cursor.is_some() {
            return Err(Status::invalid_argument("Find counts require a first page"));
        }
        if !request.ids.is_empty()
            && (!request.text.is_empty()
                || request.cursor.is_some()
                || request.count_wider
                || !request.backends.is_empty()
                || request.ids.len() > MAX_PAGE
                || request.ids.iter().any(|id| {
                    id.len() > 512
                        || id.split_once(':').is_none_or(|(backend, id)| {
                            ChatBackend::from_label(backend).is_none() || id.is_empty()
                        })
                }))
        {
            return Err(Status::invalid_argument(
                "Find exact lookup requires empty text and up to 200 qualified IDs",
            ));
        }
        Ok(Self {
            scope,
            scoped,
            text: request.text.trim().to_lowercase(),
            backends,
            size,
            cursor: request.cursor,
            revision: request.revision,
            ids: request.ids,
            count_wider: request.count_wider,
        })
    }

    fn matches(&self, entry: &gitterm_core::chats::ChatIndexEntry) -> bool {
        (self.backends.is_empty() || self.backends.contains(&entry.backend))
            && entry.matches_query(&self.text)
    }
}

fn revision(epoch: &str, seq: u64) -> pb::FindRevision {
    pb::FindRevision {
        agent_epoch: epoch.into(),
        seq,
    }
}

fn page(
    snapshot: &Snapshot,
    epoch: &str,
    query: Query,
    cancelled: &CancellationToken,
    mut on_chunk: impl FnMut(usize),
) -> Result<pb::FindQueryResponse, Status> {
    if snapshot.seq == 0 {
        return Err(Status::unavailable(gitterm_core::remote::find::UNPUBLISHED));
    }
    let revision = revision(epoch, snapshot.seq);
    check_revision(query.revision.as_ref(), &revision)?;
    if !query.ids.is_empty() {
        return exact_page(snapshot, revision, query, cancelled);
    }
    let start = match &query.cursor {
        Some(cursor) => {
            if cursor.revision.is_none() {
                return Err(Status::invalid_argument("Find cursor requires a revision"));
            }
            check_revision(cursor.revision.as_ref(), &revision)?;
            usize::try_from(cursor.next_position)
                .map_err(|_| Status::invalid_argument("Find cursor position is invalid"))?
        }
        None => 0,
    };
    let positions = snapshot.partition(&query.scope);
    let positions = positions
        .get(start..)
        .ok_or_else(|| Status::invalid_argument("Find cursor position is out of range"))?;
    let mut entries = Vec::with_capacity(query.size.min(positions.len()));
    let mut next_cursor = None;
    let mut in_scope = 0;
    'page: for (chunk_number, chunk) in positions.chunks(FILTER_CHUNK).enumerate() {
        on_chunk(chunk_number);
        if cancelled.is_cancelled() {
            return Err(Status::cancelled("Find query cancelled"));
        }
        for (offset, &position) in chunk.iter().enumerate() {
            if !query.matches(&snapshot.entries[position]) {
                continue;
            }
            in_scope += 1;
            if entries.len() < query.size {
                entries.push(encode_row(snapshot, position)?);
            } else {
                next_cursor.get_or_insert_with(|| pb::FindCursor {
                    revision: Some(revision.clone()),
                    next_position: (start + chunk_number * FILTER_CHUNK + offset) as u64,
                });
                if !query.count_wider {
                    break 'page;
                }
            }
        }
    }
    let match_counts = if query.count_wider {
        let mut on_host = in_scope;
        if query.scope != Scope::Host {
            for chunk in snapshot.partition(&Scope::Host).chunks(FILTER_CHUNK) {
                if cancelled.is_cancelled() {
                    return Err(Status::cancelled("Find query cancelled"));
                }
                on_host += chunk
                    .iter()
                    .filter(|&&position| {
                        !snapshot.rows[position].in_scope(&query.scope)
                            && query.matches(&snapshot.entries[position])
                    })
                    .count() as u64;
            }
        }
        Some(pb::FindMatchCounts { in_scope, on_host })
    } else {
        None
    };
    Ok(pb::FindQueryResponse {
        revision: Some(revision),
        entries,
        next_cursor,
        match_counts,
        ..Default::default()
    })
}

fn rank_ids(
    snapshot: &Snapshot,
    epoch: &str,
    query: &Query,
    cancelled: &CancellationToken,
) -> Result<Vec<usize>, Status> {
    if snapshot.seq == 0 {
        return Err(Status::unavailable(gitterm_core::remote::find::UNPUBLISHED));
    }
    check_revision(query.revision.as_ref(), &revision(epoch, snapshot.seq))?;
    let newest = newest_positions(snapshot, &query.scope, cancelled, |_| true)?;
    let mut positions = Vec::new();
    for chunk in snapshot.partition(&query.scope).chunks(FILTER_CHUNK) {
        if cancelled.is_cancelled() {
            return Err(Status::cancelled("Find ranking cancelled"));
        }
        positions.extend(chunk.iter().copied().filter(|&position| {
            newest.get(snapshot.rows[position].id.as_str()) == Some(&position)
                && query.matches(&snapshot.entries[position])
        }));
    }
    Ok(positions)
}

fn newest_positions<'a>(
    snapshot: &'a Snapshot,
    scope: &Scope,
    cancelled: &CancellationToken,
    include: impl Fn(&str) -> bool,
) -> Result<HashMap<&'a str, usize>, Status> {
    let mut newest = HashMap::new();
    for chunk in snapshot.partition(scope).chunks(FILTER_CHUNK) {
        if cancelled.is_cancelled() {
            return Err(Status::cancelled("Find query cancelled"));
        }
        for &position in chunk {
            let id = snapshot.rows[position].id.as_str();
            if !include(id) {
                continue;
            }
            let previous = newest.entry(id).or_insert(position);
            let current = &snapshot.entries[position];
            let old = &snapshot.entries[*previous];
            if current.mtime > old.mtime || (current.mtime == old.mtime && current.path < old.path)
            {
                *previous = position;
            }
        }
    }
    Ok(newest)
}

fn explicit_rank_positions(
    snapshot: &Snapshot,
    ids: &[String],
    cancelled: &CancellationToken,
) -> Result<Vec<usize>, Status> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    let mut remaining: HashSet<_> = ids.iter().map(String::as_str).collect();
    let newest = newest_positions(snapshot, &Scope::Host, cancelled, |id| {
        remaining.contains(id)
    })?;
    ids.iter()
        .filter(|id| remaining.remove(id.as_str()))
        .map(|id| {
            newest.get(id.as_str()).copied().ok_or_else(|| {
                Status::not_found("ranking candidate is absent from the current index")
            })
        })
        .collect()
}

fn exact_page(
    snapshot: &Snapshot,
    revision: pb::FindRevision,
    query: Query,
    cancelled: &CancellationToken,
) -> Result<pb::FindQueryResponse, Status> {
    let mut response = pb::FindQueryResponse {
        revision: Some(revision),
        ..Default::default()
    };
    let projects = snapshot.transcript_home.join(".claude/projects");
    let mut remaining: HashSet<_> = query.ids.iter().map(String::as_str).collect();
    for id in &query.ids {
        if cancelled.is_cancelled() {
            return Err(Status::cancelled("Find query cancelled"));
        }
        if !remaining.remove(id.as_str()) {
            continue;
        }
        let position = if query.scoped {
            scoped_exact_position(snapshot, &query.scope, id, cancelled, |_| true)?
        } else {
            snapshot.position_by_id(id)
        };
        if let Some(position) = position {
            response.entries.push(encode_row(snapshot, position)?);
            response.present_ids.push(id.clone());
            response.checked_ids.push(id.clone());
        } else if query.scope != Scope::Host {
            response.checked_ids.push(id.clone());
        } else if let Some(claude_id) = id.strip_prefix("claude:") {
            if !snapshot.transcript_home.as_os_str().is_empty() {
                if gitterm_core::task_host::claude_transcript_exists(&projects, claude_id) {
                    response.present_ids.push(id.clone());
                }
                response.checked_ids.push(id.clone());
            }
        } else {
            response.checked_ids.push(id.clone());
        }
    }
    Ok(response)
}

pub(super) fn scoped_exact_position(
    snapshot: &Snapshot,
    scope: &Scope,
    id: &str,
    cancelled: &CancellationToken,
    include: impl Fn(&gitterm_core::find::publication::Row) -> bool,
) -> Result<Option<usize>, Status> {
    let mut newest = None;
    for &position in snapshot.positions_by_id(id) {
        if cancelled.is_cancelled() {
            return Err(Status::cancelled("Find exact lookup cancelled"));
        }
        let row = &snapshot.rows[position];
        if row.in_scope(scope) && include(row) {
            let entry = &snapshot.entries[position];
            if newest.is_none_or(|old: usize| {
                let old = &snapshot.entries[old];
                entry.mtime > old.mtime || (entry.mtime == old.mtime && entry.path < old.path)
            }) {
                newest = Some(position);
            }
        }
    }
    Ok(newest)
}

fn encode_row(snapshot: &Snapshot, position: usize) -> Result<pb::FindEntry, Status> {
    let entry = &snapshot.entries[position];
    let row = &snapshot.rows[position];
    Ok(pb::FindEntry {
        id: row.id.clone(),
        chat: Some(super::server::chat_entry_to_proto(entry.clone())),
        latest: entry.latest.clone(),
        facts_json: entry
            .facts
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|_| Status::internal("could not encode Find chat facts"))?,
        root_id: entry.root_id.clone(),
        workspace_uid: row.links.workspace_uid.clone(),
        session_uid: row.links.session_uid.clone(),
        task_ids: row.links.task_ids.clone(),
        owner_workspace_uid: row.links.owner_workspace_uid.clone(),
    })
}

fn check_revision(
    expected: Option<&pb::FindRevision>,
    current: &pb::FindRevision,
) -> Result<(), Status> {
    if expected.is_some_and(|expected| expected != current) {
        return Err(Status::with_details(
            tonic::Code::Aborted,
            "Find index revision changed",
            current.encode_to_vec().into(),
        ));
    }
    Ok(())
}

async fn blocking<T: Send + 'static>(
    call: impl FnOnce() -> Result<T, Status> + Send + 'static,
) -> Result<T, Status> {
    tokio::task::spawn_blocking(call)
        .await
        .map_err(|_| Status::internal("Find worker failed"))?
}

async fn query_on(
    source: Arc<Publication>,
    query: Query,
    stopped: CancellationToken,
    on_chunk: impl FnMut(usize) + Send + 'static,
) -> Result<pb::FindQueryResponse, Status> {
    let cancelled = stopped.child_token();
    let _cancel_on_drop = cancelled.clone().drop_guard();
    blocking(move || {
        page(
            &source.snapshot(),
            &source.epoch,
            query,
            &cancelled,
            on_chunk,
        )
    })
    .await
}

fn watch_update(
    snapshot: &Snapshot,
    epoch: &str,
    scope: &Scope,
    from: Option<&pb::FindRevision>,
) -> Option<pb::FindWatchEvent> {
    if snapshot.seq == 0 {
        return None;
    }
    let revision = revision(epoch, snapshot.seq);
    if from == Some(&revision) {
        return None;
    }
    if from.is_none_or(|from| {
        from.agent_epoch != epoch || from.seq != snapshot.previous_seq || snapshot.reset
    }) {
        return Some(pb::FindWatchEvent {
            revision: Some(revision),
            reset: true,
            ..Default::default()
        });
    }
    let changed_ids: Vec<_> = snapshot
        .changes
        .iter()
        .filter(|change| change.in_scope(scope))
        .map(|change| change.id.clone())
        .collect();
    (!changed_ids.is_empty()).then_some(pb::FindWatchEvent {
        revision: Some(revision),
        changed_ids,
        reset: false,
    })
}

#[tonic::async_trait]
impl Find for FindService {
    async fn recreate_directory(
        &self,
        request: Request<pb::FindRecreateDirectoryRequest>,
    ) -> Result<Response<pb::FindRecreateDirectoryResponse>, Status> {
        recreate::request(self, request).await
    }

    async fn query(
        &self,
        request: Request<pb::FindQueryRequest>,
    ) -> Result<Response<pb::FindQueryResponse>, Status> {
        let (mut access, request) = self.access(request).await?;
        #[cfg(feature = "find-test-fixture")]
        if let Some(controls) = &self.controls {
            controls.record_lookup(&request)?;
            if controls.unchecked(&request) {
                return Ok(Response::new(pb::FindQueryResponse::default()));
            }
            controls.wait_if_held(&request.text).await;
        }
        let query = Query::decode(request)?;
        let (source, stopped) = self.source()?;
        let page = query_on(source, query, stopped, |_| {});
        tokio::select! {
            _ = access.ended() => Err(Status::permission_denied("Find device was revoked")),
            result = page => result.map(Response::new),
        }
    }

    type WatchStream = Stream<pb::FindWatchEvent>;
    async fn watch(
        &self,
        request: Request<pb::FindWatchRequest>,
    ) -> Result<Response<Self::WatchStream>, Status> {
        let (mut access, request) = self.access(request).await?;
        let scope = scope(request.scope)?;
        let (source, stopped) = self.source()?;
        #[cfg(feature = "find-test-fixture")]
        if let Some(controls) = &self.controls {
            controls.record_watch();
        }
        let epoch = source.epoch.clone();
        let mut updates = source.subscribe();
        let (tx, rx) = mpsc::channel(1);
        tokio::spawn(async move {
            let scope = Arc::new(scope);
            let mut from = request.from;
            loop {
                let snapshot = updates.borrow_and_update().clone();
                let work = {
                    let scope = scope.clone();
                    let epoch = epoch.clone();
                    let from = from.take();
                    let next = revision(&epoch, snapshot.seq);
                    blocking(move || {
                        Ok((next, watch_update(&snapshot, &epoch, &scope, from.as_ref())))
                    })
                };
                let result = tokio::select! {
                    _ = tx.closed() => break,
                    _ = stopped.cancelled() => break,
                    _ = access.ended() => break,
                    result = work => result,
                };
                let (next, event) = match result {
                    Ok(update) => update,
                    Err(error) => {
                        let _ = tx.send(Err(error)).await;
                        break;
                    }
                };
                from = Some(next);
                if let Some(event) = event {
                    tokio::select! {
                        _ = stopped.cancelled() => break,
                        _ = access.ended() => break,
                        result = tx.send(Ok(event)) => if result.is_err() { break; },
                    }
                }
                tokio::select! {
                    _ = tx.closed() => break,
                    _ = stopped.cancelled() => break,
                    _ = access.ended() => break,
                    result = updates.changed() => if result.is_err() { break; },
                }
            }
        });
        Ok(Response::new(ReceiverStream::new(rx)))
    }

    type WatchOverviewStream = Stream<pb::FindOverviewEvent>;
    async fn watch_overview(
        &self,
        request: Request<pb::FindWatchOverviewRequest>,
    ) -> Result<Response<Self::WatchOverviewStream>, Status> {
        let (access, request) = self.access(request).await?;
        let (source, stopped) = self.source()?;
        overview::watch(
            access,
            request,
            source,
            stopped,
            self.agent.clone(),
            self.agent.find_tails(),
        )
        .map(Response::new)
    }

    async fn rank(
        &self,
        request: Request<pb::FindRankRequest>,
    ) -> Result<Response<pb::FindRankResponse>, Status> {
        let (mut access, request) = self.access(request).await?;
        #[cfg(feature = "find-test-fixture")]
        if let Some(controls) = &self.controls {
            let (source, stopped) = self.source()?;
            let controls = controls.clone();
            return blocking(move || controls.rank(&source, request, &stopped))
                .await
                .map(Response::new);
        }
        access.owner()?;
        if request.candidate_ids.len() > 255 || request.text.len() > 16_384 {
            return Err(Status::invalid_argument(
                "Find rank accepts up to 255 candidates",
            ));
        }
        let store = self
            .agent
            .ranking()
            .ok_or_else(|| Status::unavailable("ranking credential store is unavailable"))?;
        let read = store.clone();
        let key = blocking(move || Ok(read.key())).await?;
        let (generation, key) = match key {
            Ok(key) => key,
            Err(reason) => return Ok(Response::new(ranking::unavailable(reason))),
        };
        let (source, stopped) = self.source()?;
        let cancelled = stopped.child_token();
        let _cancel_on_drop = cancelled.clone().drop_guard();
        let scoped = if request.scope.is_some() {
            if !request.candidate_ids.is_empty() {
                return Err(Status::invalid_argument(
                    "Select a scope or explicit ranking IDs",
                ));
            }
            Some(Query::decode(pb::FindQueryRequest {
                scope: request.scope,
                text: request.text.clone(),
                backends: request.backends,
                revision: request.revision,
                ..Default::default()
            })?)
        } else {
            None
        };
        let job = blocking(move || {
            let snapshot = source.snapshot();
            let positions = match scoped {
                Some(query) => rank_ids(&snapshot, &source.epoch, &query, &cancelled)?,
                None => explicit_rank_positions(&snapshot, &request.candidate_ids, &cancelled)?,
            };
            let bodies = ranking::candidates(&snapshot, &request.text, &positions, &cancelled)?;
            let ids = positions
                .into_iter()
                .map(|position| snapshot.rows[position].id.clone())
                .collect();
            Ok((ids, bodies))
        });
        let (ids, bodies) = tokio::select! {
            _ = stopped.cancelled() => return Err(Status::unavailable("Find index owner stopped")),
            _ = access.ended() => return Err(Status::permission_denied("Find device was revoked")),
            result = job => result?,
        };
        let response = tokio::select! {
            _ = stopped.cancelled() => return Err(Status::unavailable("Find index owner stopped")),
            _ = access.ended() => return Err(Status::permission_denied("Find device was revoked")),
            result = ranking::rank(&key, ids, bodies) => result,
        };
        let failure = response.as_ref().err().copied();
        blocking(move || {
            store.record(generation, failure);
            Ok(())
        })
        .await?;
        Ok(Response::new(response.unwrap_or_else(ranking::unavailable)))
    }

    async fn set_ranking_key(
        &self,
        request: Request<pb::FindSetRankingKeyRequest>,
    ) -> Result<Response<pb::FindRankingState>, Status> {
        let (access, request) = self.access(request).await?;
        let device = access.owner()?.to_owned();
        let store = self
            .agent
            .ranking()
            .ok_or_else(|| Status::unavailable("ranking credential store is unavailable"))?;
        blocking(move || store.set(device, request))
            .await
            .map(Response::new)
    }
}

#[cfg(test)]
mod tests;
