use std::{
    collections::{HashMap, HashSet},
    io::{BufRead, BufReader, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

use gitterm_core::{
    chat::history::parse_claude_transcript,
    chat_overview::ChatGist,
    chat_summary::{self, TranscriptTracker},
    chats::ChatBackend,
    find::publication::Publication,
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tonic::Status;

use super::{blocking, pb, Access, Stream};
use crate::agentd::claude_chats::{ChatActivity, ClaudeChatRegistry};

const CHECK_RUNNING: Duration = Duration::from_millis(4500);

#[derive(Default)]
struct Tail {
    path: PathBuf,
    modified: Option<SystemTime>,
    size: u64,
    offset: u64,
    tracker: TranscriptTracker,
    gist: ChatGist,
}

impl Tail {
    fn read(
        &mut self,
        path: &Path,
        backend: ChatBackend,
        stop: &CancellationToken,
    ) -> std::io::Result<()> {
        let file = std::fs::File::open(path)?;
        let meta = file.metadata()?;
        let modified = meta.modified().ok();
        if self.path == path && self.modified == modified && self.size == meta.len() {
            return Ok(());
        }
        if self.path != path || self.size > meta.len() || self.size == meta.len() {
            *self = Self {
                path: path.to_owned(),
                ..Self::default()
            };
        }
        if backend == ChatBackend::Claude {
            let mut file = BufReader::new(file);
            file.seek(SeekFrom::Start(self.offset))?;
            let mut line = Vec::new();
            while !stop.is_cancelled() {
                line.clear();
                let len = file.read_until(b'\n', &mut line)?;
                if line.last() != Some(&b'\n') {
                    break;
                }
                self.tracker.feed(
                    &parse_claude_transcript(&String::from_utf8_lossy(&line))
                        .into_iter()
                        .map(Into::into)
                        .collect::<Vec<_>>(),
                );
                self.offset += len as u64;
            }
            self.gist = self.tracker.gist();
        } else {
            let preview = gitterm_core::find::load_preview(path, backend);
            self.gist = chat_summary::gist(&chat_summary::digest_messages(&preview.messages));
        }
        self.modified = modified;
        self.size = meta.len();
        Ok(())
    }
}

fn transcript_path(path: &Path, home: Option<&Path>) -> std::io::Result<PathBuf> {
    let canonical = path.canonicalize()?;
    if !home.is_some_and(|home| canonical.starts_with(home)) {
        return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
    }
    Ok(canonical)
}

pub(super) fn watch(
    mut access: Access,
    request: pb::FindWatchOverviewRequest,
    source: Arc<Publication>,
    stopped: CancellationToken,
    chats: Arc<ClaudeChatRegistry>,
) -> Result<Stream<pb::FindOverviewEvent>, Status> {
    if request.session_uids.len() > 64
        || request
            .session_uids
            .iter()
            .any(|uid| uid.is_empty() || uid.len() > 128)
    {
        return Err(Status::invalid_argument(
            "Find overview accepts up to 64 session UIDs",
        ));
    }
    let ids: Arc<HashSet<_>> = Arc::new(request.session_uids.into_iter().collect());
    let (tx, rx) = mpsc::channel(1);
    if ids.is_empty() {
        return Ok(ReceiverStream::new(rx));
    }
    tokio::spawn(async move {
        let cancelled = stopped.child_token();
        let _cancel_on_drop = cancelled.clone().drop_guard();
        let mut tick = tokio::time::interval(CHECK_RUNNING);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut tails = HashMap::<String, Tail>::new();
        let mut last = HashMap::new();
        loop {
            tokio::select! {
                _ = tx.closed() => break,
                _ = stopped.cancelled() => break,
                _ = access.ended() => break,
                _ = tick.tick() => {},
            }
            let ids = ids.clone();
            let chats = chats.clone();
            let snapshot = source.snapshot();
            let stop = cancelled.clone();
            let work = blocking(move || {
                let running: HashMap<_, _> = chats
                    .list_with_acp()
                    .into_iter()
                    .filter(|chat| ids.contains(&chat.session_uid))
                    .map(|chat| (chat.session_uid.clone(), chat))
                    .collect();
                let home = (!snapshot.transcript_home.as_os_str().is_empty())
                    .then(|| snapshot.transcript_home.canonicalize().ok())
                    .flatten();
                let mut events = Vec::with_capacity(ids.len());
                for uid in ids.iter() {
                    if stop.is_cancelled() {
                        break;
                    }
                    let chat = running.get(uid);
                    let entry = snapshot.by_session(uid);
                    let state = match chat.map(|chat| chat.activity) {
                        Some(ChatActivity::Idle) => "idle",
                        Some(ChatActivity::TurnRunning) => "turn_running",
                        Some(ChatActivity::AwaitingInput) => "awaiting_input",
                        None => "stopped",
                    };
                    let mut event = pb::FindOverviewEvent {
                        session_uid: uid.clone(),
                        running: chat.is_some(),
                        state: state.into(),
                        ..Default::default()
                    };
                    let entry = entry.or_else(|| {
                        let id = chat?.claude_session_id.as_deref()?;
                        snapshot.by_id(&format!("claude:{id}"))
                    });
                    if let Some(entry) = entry {
                        let tail = tails.entry(uid.clone()).or_default();
                        let read = transcript_path(&entry.path, home.as_deref())
                            .and_then(|path| tail.read(&path, entry.backend, &stop));
                        match read {
                            Ok(()) => {
                                event.asked.clone_from(&tail.gist.asked);
                                event.reply.clone_from(&tail.gist.reply);
                                event.todos_done =
                                    tail.gist.todos_done.try_into().unwrap_or(u32::MAX);
                                event.todos_total =
                                    tail.gist.todos_total.try_into().unwrap_or(u32::MAX);
                                event.files = tail.gist.files.try_into().unwrap_or(u32::MAX);
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                                tails.remove(uid);
                            }
                            Err(_) => {
                                event.state = "transcript_unavailable".into();
                            }
                        }
                    }
                    events.push(event);
                }
                Ok((tails, events))
            });
            let result = tokio::select! {
                _ = tx.closed() => break,
                _ = stopped.cancelled() => break,
                _ = access.ended() => break,
                result = work => result,
            };
            let events;
            match result {
                Ok((next, rows)) => {
                    tails = next;
                    events = rows;
                }
                Err(error) => {
                    let _ = tx.send(Err(error)).await;
                    break;
                }
            }
            for event in events {
                if last.get(&event.session_uid) == Some(&event) {
                    continue;
                }
                last.insert(event.session_uid.clone(), event.clone());
                tokio::select! {
                    _ = stopped.cancelled() => return,
                    _ = access.ended() => return,
                    result = tx.send(Ok(event)) => if result.is_err() { return; },
                }
            }
        }
    });
    Ok(ReceiverStream::new(rx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_overview_refuses_transcript_symlinks_outside_home() {
        let fixture = tempfile::tempdir().unwrap();
        let home = fixture.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let home = home.canonicalize().unwrap();
        let inside = home.join("inside.jsonl");
        std::fs::write(&inside, "{}").unwrap();
        assert_eq!(transcript_path(&inside, Some(&home)).unwrap(), inside);
        let outside = fixture.path().join("outside.jsonl");
        std::fs::write(&outside, "{}").unwrap();
        let link = home.join("escape.jsonl");
        std::os::unix::fs::symlink(outside, &link).unwrap();
        assert_eq!(
            transcript_path(&link, Some(&home)).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }
}
