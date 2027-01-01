//! Bounded disk replay for detached ACP views. The agent owns this directory
//! under its registry lock, so startup can remove files left by a crash.

use super::SeqEvent;
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::{
    fs::File,
    io::{AsyncBufReadExt, AsyncSeekExt, AsyncWriteExt, BufReader, BufWriter},
    sync::{mpsc, OwnedSemaphorePermit, Semaphore},
};

const PREFIX: &str = "gitterm-v6-acp-replay-";
const SEGMENT_BYTES: usize = 4 * 1024 * 1024;
const SEGMENT_EVENTS: usize = 2048;
const SEGMENTS: usize = 8;

pub(super) type Replay = mpsc::Receiver<Result<SeqEvent, String>>;

pub(super) struct Journal {
    tx: mpsc::Sender<Message>,
    queued_bytes: Arc<Semaphore>,
}

enum Message {
    Event(SeqEvent, OwnedSemaphorePermit),
    Replay {
        after: u64,
        through: u64,
        tx: mpsc::Sender<Result<SeqEvent, String>>,
    },
}

struct JournalFile(PathBuf);
impl Drop for JournalFile {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.0) {
            eprintln!("[ACP] remove temporary replay journal: {error}");
        }
    }
}

struct Segment {
    file: Arc<JournalFile>,
    first: u64,
    offsets: Vec<u64>,
    bytes: usize,
}

impl Segment {
    async fn create(root: &Path, first: u64) -> std::io::Result<(Self, BufWriter<File>)> {
        let path = root.join(format!("{PREFIX}{}", uuid::Uuid::new_v4()));
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let file = options.open(&path).await?;
        Ok((
            Self {
                file: Arc::new(JournalFile(path)),
                first,
                offsets: Vec::new(),
                bytes: 0,
            },
            BufWriter::with_capacity(64 * 1024, file),
        ))
    }

    fn end(&self) -> u64 {
        self.first + self.offsets.len() as u64
    }
}

pub(super) fn sweep(root: &Path) -> Result<(), String> {
    let sweep = || -> std::io::Result<()> {
        for entry in std::fs::read_dir(root)? {
            let entry = entry?;
            let name = entry.file_name();
            if name
                .to_str()
                .and_then(|name| name.strip_prefix(PREFIX))
                .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
                && entry.file_type()?.is_file()
            {
                std::fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    };
    sweep().map_err(|error| format!("sweep ACP replay journals: {error}"))
}

impl Journal {
    pub(super) fn open(root: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel(1024);
        tokio::spawn(async move {
            if let Err(error) = write(root, rx).await {
                eprintln!("[ACP] write replay journal: {error}");
            }
        });
        Self {
            tx,
            queued_bytes: Arc::new(Semaphore::new(4 * SEGMENT_BYTES)),
        }
    }

    pub(super) fn record(&self, event: SeqEvent) {
        // The hot path never blocks on disk. A discontinuity becomes a gap.
        // A long chat's whole history is one event of any size. It gets a
        // segment of its own and counts as one in the queue.
        let bytes = event.json.len().saturating_add(1).min(SEGMENT_BYTES);
        if let Ok(permit) = self
            .queued_bytes
            .clone()
            .try_acquire_many_owned(bytes as u32)
        {
            let _ = self.tx.try_send(Message::Event(event, permit));
        }
    }

    pub(super) fn replay(&self, after: u64, through: u64) -> Option<Replay> {
        let (tx, rx) = mpsc::channel(64);
        self.tx
            .try_send(Message::Replay { after, through, tx })
            .ok()?;
        Some(rx)
    }
}

async fn write(root: PathBuf, mut rx: mpsc::Receiver<Message>) -> std::io::Result<()> {
    let mut segments: VecDeque<Segment> = VecDeque::new();
    let mut writer: Option<BufWriter<File>> = None;
    let readers = Arc::new(Semaphore::new(2));
    while let Some(message) = rx.recv().await {
        match message {
            Message::Event(event, _permit) => {
                let bytes = event.json.len() + 1;
                if segments.back().is_none_or(|segment| {
                    segment.end() != event.seq
                        || segment.offsets.len() == SEGMENT_EVENTS
                        || segment.bytes + bytes > SEGMENT_BYTES
                }) {
                    if let Some(mut writer) = writer.take() {
                        writer.flush().await?;
                    }
                    if segments
                        .back()
                        .is_some_and(|segment| segment.end() != event.seq)
                    {
                        segments.clear();
                    }
                    let (segment, next_writer) = Segment::create(&root, event.seq).await?;
                    segments.push_back(segment);
                    writer = Some(next_writer);
                    if segments.len() > SEGMENTS {
                        segments.pop_front();
                    }
                }
                let segment = segments.back_mut().expect("current ACP replay segment");
                segment.offsets.push(segment.bytes as u64);
                segment.bytes += bytes;
                let writer = writer.as_mut().expect("current ACP replay writer");
                writer.write_all(event.json.as_bytes()).await?;
                writer.write_all(b"\n").await?;
            }
            Message::Replay { after, through, tx } => {
                let plan = if segments
                    .front()
                    .is_some_and(|segment| segment.first <= after + 1)
                    && segments
                        .back()
                        .is_some_and(|segment| segment.end() > through)
                {
                    readers.clone().try_acquire_owned().ok()
                } else {
                    None
                };
                if let Some(permit) = plan {
                    if let Some(writer) = &mut writer {
                        writer.flush().await?;
                    }
                    let files = segments
                        .iter()
                        .filter_map(|segment| {
                            let start = segment.first.max(after + 1);
                            let end = segment.end().min(through + 1);
                            (start < end).then(|| {
                                (
                                    segment.file.clone(),
                                    start..end,
                                    segment.offsets[(start - segment.first) as usize],
                                )
                            })
                        })
                        .collect();
                    tokio::spawn(async move {
                        let _permit = permit;
                        if let Err(error) = read(files, &tx).await {
                            let _ = tx.send(Err(error.to_string())).await;
                        }
                    });
                } else {
                    let _ = tx.try_send(Err("ACP replay window unavailable".into()));
                }
            }
        }
    }
    if let Some(mut writer) = writer {
        writer.flush().await?;
    }
    Ok(())
}

async fn read(
    segments: Vec<(Arc<JournalFile>, std::ops::Range<u64>, u64)>,
    tx: &mpsc::Sender<Result<SeqEvent, String>>,
) -> std::io::Result<()> {
    for (file, positions, offset) in segments {
        let mut file_handle = File::open(&file.0).await?;
        file_handle.seek(std::io::SeekFrom::Start(offset)).await?;
        let mut lines = BufReader::new(file_handle).lines();
        for seq in positions {
            let json = lines
                .next_line()
                .await?
                .ok_or(std::io::ErrorKind::UnexpectedEof)?;
            if tx
                .send(Ok(SeqEvent {
                    seq,
                    json: json.into(),
                    exited: false,
                    phone_json: None,
                    fresh_divider: false,
                    settings: None,
                    plan_exit: false,
                    checkout: None,
                }))
                .await
                .is_err()
            {
                return Ok(());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_long_history_replays_with_the_events_around_it() {
        let root = tempfile::tempdir().unwrap();
        let journal = Journal::open(root.path().into());
        let history = "h".repeat(5 * SEGMENT_BYTES);
        let events = ["before", &history, "after"];
        for (index, json) in events.iter().enumerate() {
            journal.record(SeqEvent {
                seq: index as u64 + 1,
                json: (*json).into(),
                exited: false,
                phone_json: None,
                fresh_divider: false,
                settings: None,
                plan_exit: false,
                checkout: None,
            });
        }
        let mut replay = journal.replay(0, 3).unwrap();
        for json in events {
            let event = replay.recv().await.unwrap().unwrap();
            assert!(event.json.as_ref() == json, "seq {} differs", event.seq);
        }
        assert!(replay.recv().await.is_none());
    }

    #[tokio::test]
    async fn bounded_journal_seeks_and_sweeps_stale_segments() {
        let root = tempfile::tempdir().unwrap();
        let journal = Journal::open(root.path().into());
        let count = (SEGMENTS + 2) * SEGMENT_EVENTS;
        for seq in 1..=count as u64 {
            let json = seq.to_string().into();
            let permit = journal.queued_bytes.clone().acquire_owned().await.unwrap();
            journal
                .tx
                .send(Message::Event(
                    SeqEvent {
                        seq,
                        json,
                        exited: false,
                        phone_json: None,
                        fresh_divider: false,
                        settings: None,
                        plan_exit: false,
                        checkout: None,
                    },
                    permit,
                ))
                .await
                .unwrap();
        }
        let mut replay = journal
            .tx
            .reserve()
            .await
            .map(|slot| {
                let (tx, rx) = mpsc::channel(64);
                slot.send(Message::Replay {
                    after: 3,
                    through: count as u64,
                    tx,
                });
                rx
            })
            .unwrap();
        assert!(replay.recv().await.unwrap().is_err());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), SEGMENTS);
        // Begin inside an old segment and cross into the next one.
        let start = count - SEGMENT_EVENTS - 3;
        let mut replay = journal.replay(start as u64, (start + 6) as u64).unwrap();
        for seq in start + 1..=start + 6 {
            let event = replay.recv().await.unwrap().unwrap();
            assert_eq!(event.seq, seq as u64);
            assert_eq!(event.json.as_ref(), seq.to_string());
        }
        assert!(replay.recv().await.is_none());
        let stale = root
            .path()
            .join(format!("{PREFIX}{}", uuid::Uuid::new_v4()));
        std::fs::write(&stale, "leftover").unwrap();
        let sweep_root = tempfile::tempdir().unwrap();
        let leftover = sweep_root.path().join(stale.file_name().unwrap());
        std::fs::rename(&stale, &leftover).unwrap();
        sweep(sweep_root.path()).unwrap();
        assert!(!leftover.exists());
    }
}
