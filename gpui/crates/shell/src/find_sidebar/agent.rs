use std::path::PathBuf;
use std::time::Duration;

use gitterm_core::remote::{
    client::RemoteAgentBackend,
    find::{Row, Streaming},
    protocol::v6 as pb,
    repo::{Code, Status},
};
use tokio::{sync::mpsc, task::JoinHandle};

pub(crate) const PAGE_SIZE: u32 = 200;

pub(crate) fn host_scope() -> pb::FindScope {
    pb::FindScope {
        partition: Some(pb::find_scope::Partition::Host(true)),
    }
}

pub(crate) fn workspace_scope(uid: String) -> pb::FindScope {
    pb::FindScope {
        partition: Some(pb::find_scope::Partition::WorkspaceUid(uid)),
    }
}

pub(crate) struct QueryPage {
    pub(super) revision: Option<pb::FindRevision>,
    pub(crate) rows: Vec<Row>,
    pub(super) next: Option<pb::FindCursor>,
    pub(super) counts: Option<pb::FindMatchCounts>,
}

pub(crate) async fn query(
    backend: &RemoteAgentBackend,
    mut request: pb::FindQueryRequest,
    pages: usize,
) -> Result<QueryPage, Box<Status>> {
    let mut client = backend.find_client().await?;
    let mut rows = Vec::new();
    let mut revision = None;
    let mut counts = None;
    for _ in 0..pages {
        let page = client
            .query(backend.find_request(request.clone())?)
            .await?
            .into_inner();
        rows.extend(page.entries);
        revision = page.revision;
        if request.count_wider {
            counts = page.match_counts;
            request.count_wider = false;
        }
        request.cursor = page.next_cursor;
        if request.cursor.is_none() {
            break;
        }
    }
    let rows = tokio::task::spawn_blocking(move || {
        rows.into_iter()
            .filter_map(|row| Row::decode(row).transpose())
            .collect::<Result<Vec<_>, _>>()
    })
    .await
    .map_err(|_| Status::internal("Find page worker stopped"))?
    .map_err(|_| Status::internal("Find returned unreadable chat facts"))?;
    Ok(QueryPage {
        revision,
        rows,
        next: request.cursor,
        counts,
    })
}

pub(crate) struct Job<T>(pub(crate) JoinHandle<T>);

impl<T> Drop for Job<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The backoff runs only after a visible stream fails. Dropping the view
/// cancels connection setup, the stream, and any outstanding backoff.
pub(crate) fn stream<T, F, Connect>(
    executor: &tokio::runtime::Handle,
    mut connect: Connect,
) -> (Job<()>, mpsc::Receiver<Result<T, String>>)
where
    T: Send + 'static,
    F: Future<Output = Result<Streaming<T>, Box<Status>>> + Send + 'static,
    Connect: FnMut() -> F + Send + 'static,
{
    let (updates, incoming) = mpsc::channel(8);
    let job = executor.spawn(async move {
        let minimum = Duration::from_secs(1);
        let mut delay = minimum;
        let mut last_error = None;
        loop {
            let result: Result<(), Box<Status>> = async {
                let mut stream = connect().await?;
                while let Some(event) = stream.message().await? {
                    delay = minimum;
                    last_error = None;
                    if updates.send(Ok(event)).await.is_err() {
                        return Ok(());
                    }
                }
                Err(Status::unavailable("Find stream ended").into())
            }
            .await;
            let Err(status) = result else { break };
            let terminal = status.details() == b"update_required"
                || matches!(
                    status.code(),
                    Code::InvalidArgument
                        | Code::PermissionDenied
                        | Code::Unauthenticated
                        | Code::Unimplemented
                );
            let message = gitterm_core::remote::repo::message(*status);
            if last_error.as_ref() != Some(&message) {
                last_error = Some(message.clone());
                if updates.send(Err(message)).await.is_err() {
                    break;
                }
            }
            if terminal {
                break;
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_secs(30));
        }
    });
    (Job(job), incoming)
}

pub(crate) async fn watch(
    backend: RemoteAgentBackend,
    scope: pb::FindScope,
) -> Result<Streaming<pb::FindWatchEvent>, Box<Status>> {
    Ok(backend
        .find_client()
        .await?
        .watch(backend.find_request(pb::FindWatchRequest {
            scope: Some(scope),
            from: None,
        })?)
        .await?
        .into_inner())
}

pub(crate) async fn recent_folders(
    backend: &RemoteAgentBackend,
    max: usize,
) -> Result<Vec<PathBuf>, Box<Status>> {
    let mut client = backend.find_client().await?;
    let mut request = pb::FindQueryRequest {
        scope: Some(host_scope()),
        page_size: PAGE_SIZE,
        ..Default::default()
    };
    let mut folders = Vec::new();
    loop {
        let page = client
            .query(backend.find_request(request.clone())?)
            .await?
            .into_inner();
        for chat in page.entries.into_iter().filter_map(|entry| entry.chat) {
            if !chat.dead_cwd {
                let folder = PathBuf::from(if chat.repo_root.is_empty() {
                    chat.cwd
                } else {
                    chat.repo_root
                });
                if !folders.contains(&folder) {
                    folders.push(folder);
                    if folders.len() == max {
                        return Ok(folders);
                    }
                }
            }
        }
        request.cursor = page.next_cursor;
        if request.cursor.is_none() {
            return Ok(folders);
        }
    }
}

pub(super) async fn overview(
    backend: RemoteAgentBackend,
    session_uids: Vec<String>,
    include_running: bool,
) -> Result<Streaming<pb::FindOverviewEvent>, Box<Status>> {
    Ok(backend
        .find_client()
        .await?
        .watch_overview(backend.find_request(pb::FindWatchOverviewRequest {
            session_uids,
            include_running,
        })?)
        .await?
        .into_inner())
}
