//! Ordered live ACP events that have passed out of the in-memory replay window.

use super::SeqEvent;
use std::{path::PathBuf, sync::Arc};
use tokio::{
    fs::File,
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter},
    sync::mpsc,
};

pub(super) type Replay = mpsc::Receiver<Result<SeqEvent, String>>;

pub(super) struct Journal(mpsc::UnboundedSender<Message>);
enum Message {
    Event(SeqEvent),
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

impl Journal {
    pub(super) fn open() -> Result<Self, String> {
        let path =
            std::env::temp_dir().join(format!("gitterm-v6-acp-replay-{}", uuid::Uuid::new_v4()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options
            .open(&path)
            .map_err(|error| format!("create ACP replay journal: {error}"))?;
        let (tx, rx) = mpsc::unbounded_channel();
        let path = Arc::new(JournalFile(path));
        tokio::spawn(async move {
            if let Err(error) = write(File::from_std(file), path, rx).await {
                eprintln!("[ACP] write replay journal: {error}");
            }
        });
        Ok(Self(tx))
    }

    pub(super) fn record(&self, event: SeqEvent) {
        let _ = self.0.send(Message::Event(event));
    }

    pub(super) fn replay(&self, after: u64, through: u64) -> Option<Replay> {
        let (tx, rx) = mpsc::channel(64);
        self.0.send(Message::Replay { after, through, tx }).ok()?;
        Some(rx)
    }
}

async fn write(
    file: File,
    path: Arc<JournalFile>,
    mut rx: mpsc::UnboundedReceiver<Message>,
) -> std::io::Result<()> {
    let mut writer = BufWriter::with_capacity(64 * 1024, file);
    while let Some(message) = rx.recv().await {
        match message {
            Message::Event(event) => {
                writer
                    .write_all(format!("{} ", event.seq).as_bytes())
                    .await?;
                writer.write_all(event.json.as_bytes()).await?;
                writer.write_all(b"\n").await?;
            }
            Message::Replay { after, through, tx } => {
                writer.flush().await?;
                let path = path.clone();
                tokio::spawn(async move {
                    if let Err(error) = read(path, after, through, &tx).await {
                        let _ = tx.send(Err(error)).await;
                    }
                });
            }
        }
    }
    writer.flush().await
}

async fn read(
    path: Arc<JournalFile>,
    after: u64,
    through: u64,
    tx: &mpsc::Sender<Result<SeqEvent, String>>,
) -> Result<(), String> {
    let file = File::open(&path.0)
        .await
        .map_err(|error| format!("open ACP replay journal: {error}"))?;
    // Keep the journal file alive until the reader closes.
    let mut lines = BufReader::new(file).lines();
    let mut expected = after + 1;
    while let Some(line) = lines
        .next_line()
        .await
        .map_err(|error| format!("read ACP replay journal: {error}"))?
    {
        let (seq, json) = line.split_once(' ').ok_or("invalid ACP replay entry")?;
        let seq = seq
            .parse::<u64>()
            .map_err(|_| "invalid ACP replay position")?;
        if seq <= after {
            continue;
        }
        if seq != expected {
            return Err(format!("missing ACP replay event {expected}"));
        }
        if tx
            .send(Ok(SeqEvent {
                seq,
                json: json.into(),
                exited: false,
            }))
            .await
            .is_err()
            || seq == through
        {
            return Ok(());
        }
        expected += 1;
    }
    Err(format!("ACP replay ended before event {expected}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn replays_events_older_than_the_live_buffer() {
        let journal = Journal::open().unwrap();
        let json: Arc<str> = r#"{"TextDelta":"fixture"}"#.into();
        for seq in 1..=10_000 {
            journal.record(SeqEvent {
                seq,
                json: json.clone(),
                exited: false,
            });
        }
        let mut replay = journal.replay(5, 10_000).unwrap();
        for seq in 6..=10_000 {
            let event = replay.recv().await.unwrap().unwrap();
            assert_eq!(event.seq, seq);
            assert_eq!(event.json, json);
        }
        assert!(replay.recv().await.is_none());
    }
}
