use std::{
    collections::{HashMap, HashSet},
    io::{BufRead, BufReader, Seek, SeekFrom},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, Weak},
    time::{Duration, SystemTime, UNIX_EPOCH},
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
use crate::agentd::{
    claude_chats::{ChatActivity, ChatInfo},
    server::GitTermAgentService,
};

const MAX_SESSIONS: usize = 64;

const CHECK_RUNNING: Duration = Duration::from_millis(4500);

#[derive(Default)]
pub(in crate::agentd) struct Tails(Mutex<HashMap<PathBuf, Weak<SharedTail>>>);

struct SharedTail {
    owner: Weak<Tails>,
    path: PathBuf,
    tail: Mutex<Option<Tail>>,
    available: Condvar,
}

impl SharedTail {
    fn read(
        &self,
        backend: ChatBackend,
        stop: &CancellationToken,
    ) -> std::io::Result<(ChatGist, Option<chat_summary::WaitingAsk>)> {
        let mut tail = self
            .available
            .wait_while(self.tail.lock().unwrap(), |tail| tail.is_none())
            .unwrap()
            .take()
            .unwrap();
        let result = tail
            .read(&self.path, backend, stop)
            .map(|()| (tail.gist.clone(), tail.tracker.pending()));
        *self.tail.lock().unwrap() = Some(tail);
        self.available.notify_one();
        result
    }
}

impl Tails {
    fn acquire(self: &Arc<Self>, path: &Path) -> Arc<SharedTail> {
        let mut paths = self.0.lock().unwrap();
        if let Some(tail) = paths.get(path).and_then(Weak::upgrade) {
            return tail;
        }
        let tail = Arc::new(SharedTail {
            owner: Arc::downgrade(self),
            path: path.to_owned(),
            tail: Mutex::new(Some(Tail::default())),
            available: Condvar::new(),
        });
        paths.insert(path.to_owned(), Arc::downgrade(&tail));
        tail
    }
}

impl Drop for SharedTail {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.upgrade() {
            let mut paths = owner.0.lock().unwrap();
            if paths
                .get(&self.path)
                .is_some_and(|tail| tail.strong_count() == 0)
            {
                paths.remove(&self.path);
            }
        }
    }
}

#[derive(Default)]
struct Tail {
    file_id: Option<(u64, u64)>,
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
        if stop.is_cancelled() {
            return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
        }
        let meta = std::fs::metadata(path)?;
        let file_id = Some((meta.dev(), meta.ino()));
        let modified = meta.modified().ok();
        if self.file_id == file_id && self.modified == modified && self.size == meta.len() {
            return Ok(());
        }
        if self.file_id != file_id || self.offset > meta.len() || self.size >= meta.len() {
            *self = Self::default();
            self.file_id = file_id;
        }
        if backend == ChatBackend::Claude {
            let mut file = BufReader::new(std::fs::File::open(path)?);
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
        if stop.is_cancelled() {
            return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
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
    agent: GitTermAgentService,
    shared_tails: Arc<Tails>,
) -> Result<Stream<pb::FindOverviewEvent>, Status> {
    if request.session_uids.len() > MAX_SESSIONS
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
    let include_running = request.include_running;
    if ids.is_empty() && !include_running {
        return Ok(ReceiverStream::new(rx));
    }
    tokio::spawn(async move {
        let cancelled = stopped.child_token();
        let _cancel_on_drop = cancelled.clone().drop_guard();
        let mut tick = tokio::time::interval(CHECK_RUNNING);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut tails = HashMap::<PathBuf, Arc<SharedTail>>::new();
        let mut last = HashMap::new();
        loop {
            tokio::select! {
                _ = tx.closed() => break,
                _ = stopped.cancelled() => break,
                _ = access.ended() => break,
                _ = tick.tick() => {},
            }
            let ids = ids.clone();
            let agent = agent.clone();
            let snapshot = source.snapshot();
            let stop = cancelled.clone();
            let shared_tails = shared_tails.clone();
            let work = blocking(move || {
                let closed: HashSet<_> = agent.closed_chat_sessions().into_iter().collect();
                let chats = agent.find_chats();
                let running: HashMap<_, _> = chats
                    .list_with_acp()
                    .into_iter()
                    .filter(|chat| {
                        !closed.contains(&chat.session_uid)
                            && (ids.contains(&chat.session_uid)
                                || (include_running && !chat.is_acp))
                    })
                    .map(|chat| (overview_id(&chat), chat))
                    .collect();
                let mut selected: Vec<_> = ids
                    .iter()
                    .chain(running.keys().filter(|uid| !ids.contains(*uid)))
                    .collect();
                selected.sort_unstable_by(|a, b| {
                    let last = |uid: &str| {
                        running
                            .get(uid)
                            .map(|chat| chat.last_activity_unix_secs)
                            .or_else(|| {
                                snapshot
                                    .by_session(uid)?
                                    .mtime
                                    .duration_since(UNIX_EPOCH)
                                    .ok()
                                    .map(|age| age.as_secs())
                            })
                            .unwrap_or_default()
                    };
                    last(b).cmp(&last(a)).then_with(|| a.cmp(b))
                });
                let omitted = selected.len().saturating_sub(MAX_SESSIONS);
                selected.truncate(MAX_SESSIONS);
                let home = (!snapshot.transcript_home.as_os_str().is_empty())
                    .then(|| snapshot.transcript_home.canonicalize().ok())
                    .flatten();
                let mut events = Vec::with_capacity(selected.len());
                let mut shown_paths = HashSet::new();
                for uid in selected {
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
                    if let Some(chat) = chat.filter(|chat| include_running && !chat.is_acp) {
                        event.running_chat = Some(discovered_chat(chat, entry));
                    }
                    let mut pending = chat
                        .filter(|chat| chat.activity == ChatActivity::AwaitingInput)
                        .and_then(|chat| chats.get(&chat.chat_id)?.waiting_ask());
                    if let Some(entry) = entry {
                        let read = transcript_path(&entry.path, home.as_deref()).and_then(|path| {
                            shown_paths.insert(path.clone());
                            let shared = tails
                                .entry(path.clone())
                                .or_insert_with(|| shared_tails.acquire(&path));
                            shared.read(entry.backend, &stop)
                        });
                        match read {
                            Ok((gist, transcript_pending)) => {
                                pending = pending.or(transcript_pending);
                                event.asked = gist.asked;
                                event.reply = gist.reply;
                                event.todos_done = gist.todos_done.try_into().unwrap_or(u32::MAX);
                                event.todos_total = gist.todos_total.try_into().unwrap_or(u32::MAX);
                                event.files = gist.files.try_into().unwrap_or(u32::MAX);
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                            Err(_) if !event.running => {
                                event.state = "transcript_unavailable".into();
                            }
                            Err(_) => {}
                        }
                    }
                    event.pending_question_json = pending
                        .as_ref()
                        .map(serde_json::to_string)
                        .transpose()
                        .map_err(|error| {
                            Status::internal(format!("Encode pending question: {error}"))
                        })?;
                    events.push(event);
                }
                tails.retain(|path, _| shown_paths.contains(path));
                if include_running {
                    events.push(pb::FindOverviewEvent {
                        omitted_sessions: omitted.try_into().unwrap_or(u32::MAX),
                        ..Default::default()
                    });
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
            let current: HashSet<_> = events
                .iter()
                .map(|event| event.session_uid.as_str())
                .collect();
            let removed: Vec<_> = last
                .keys()
                .filter(|uid: &&String| !current.contains(uid.as_str()))
                .cloned()
                .collect();
            for uid in removed {
                last.remove(&uid);
                let event = pb::FindOverviewEvent {
                    session_uid: uid,
                    removed: true,
                    ..Default::default()
                };
                tokio::select! {
                    _ = stopped.cancelled() => return,
                    _ = access.ended() => return,
                    result = tx.send(Ok(event)) => if result.is_err() { return; },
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

fn overview_id(chat: &ChatInfo) -> String {
    if chat.session_uid.is_empty() {
        format!("running:{}", chat.chat_id)
    } else {
        chat.session_uid.clone()
    }
}

fn discovered_chat(
    chat: &ChatInfo,
    entry: Option<&gitterm_core::chats::ChatIndexEntry>,
) -> pb::ChatEntry {
    if let Some(entry) = entry {
        return super::super::server::chat_entry_to_proto(entry.clone());
    }
    pb::ChatEntry {
        id: chat.claude_session_id.clone().unwrap_or_default(),
        backend: ChatBackend::Claude.label().to_owned(),
        cwd: chat.cwd.clone(),
        mtime_unix_secs: chat.last_activity_unix_secs.try_into().unwrap_or(i64::MAX),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_overview_shares_one_tail_until_last_view_closes() {
        let tails = Arc::new(Tails::default());
        let path = Path::new("/fixture/chat.jsonl");
        let first = tails.acquire(path);
        let second = tails.acquire(path);
        assert!(Arc::ptr_eq(&first, &second));
        drop(first);
        assert_eq!(tails.0.lock().unwrap().len(), 1);
        drop(second);
        assert!(tails.0.lock().unwrap().is_empty());
    }

    #[test]
    fn find_overview_restarts_a_shared_tail_when_the_file_is_replaced() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("chat.jsonl");
        let write = |path: &Path, message: &str| {
            let row = serde_json::json!({"type": "user", "message": {"content": message}});
            std::fs::write(path, format!("{row}\n")).unwrap();
        };
        write(&path, "first prompt");
        let tails = Arc::new(Tails::default());
        let lease = tails.acquire(&path);
        let stop = CancellationToken::new();
        assert_eq!(
            lease
                .read(ChatBackend::Claude, &stop)
                .unwrap()
                .0
                .asked
                .as_deref(),
            Some("first prompt")
        );
        let replacement = path.with_extension("replacement");
        write(&replacement, "replacement prompt is longer");
        std::fs::rename(replacement, &path).unwrap();
        assert_eq!(
            lease
                .read(ChatBackend::Claude, &stop)
                .unwrap()
                .0
                .asked
                .as_deref(),
            Some("replacement prompt is longer")
        );
    }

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
