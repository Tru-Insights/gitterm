//! Small journals for replaceable, partitioned Stage 7 state.
use std::{
    collections::{BTreeMap, VecDeque},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use tokio::sync::watch;
use tonic::Status;

pub(super) const WINDOW: usize = 256;
pub(super) type BoxStream<T> = Pin<Box<dyn futures_util::Stream<Item = Result<T, Status>> + Send>>;
pub(super) struct Stream<T>(BoxStream<T>);

impl<T> Stream<T> {
    pub fn new(
        stream: impl futures_util::Stream<Item = Result<T, Status>> + Send + 'static,
    ) -> Self {
        Self(Box::pin(stream))
    }

    pub fn into_inner(self) -> BoxStream<T> {
        self.0
    }
}

impl<T> futures_util::Stream for Stream<T> {
    type Item = Result<T, Status>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.as_mut().poll_next(cx)
    }
}

#[allow(clippy::result_large_err)]
pub(super) fn require_stage7(metadata: &tonic::metadata::MetadataMap) -> Result<(), Status> {
    if metadata
        .get(gitterm_core::remote::metadata::STAGE7_CAPABILITY)
        .is_some_and(|value| value.as_bytes() == b"v1")
    {
        Ok(())
    } else {
        Err(Status::failed_precondition(
            "Stage 7 requires gitterm-stage7: v1",
        ))
    }
}

pub(super) struct Edit<K, V> {
    pub key: K,
    pub before: Option<Arc<V>>,
    pub after: Option<Arc<V>>,
}

pub(super) type Edits<K, V> = Arc<[Edit<K, V>]>;

pub(super) struct Journal<K, V> {
    pub rows: BTreeMap<K, Arc<V>>,
    pub history: VecDeque<(u64, Edits<K, V>)>,
    pub floor: u64,
    pub seq: u64,
    pub changed: watch::Sender<u64>,
}

impl<K, V> Default for Journal<K, V> {
    fn default() -> Self {
        Self {
            rows: BTreeMap::new(),
            history: VecDeque::new(),
            floor: 0,
            seq: 0,
            changed: watch::channel(0).0,
        }
    }
}

impl<K: Ord + Clone, V: PartialEq> Journal<K, V> {
    pub fn edit(&mut self, key: K, after: Option<Arc<V>>) -> Option<Edit<K, V>> {
        if self.rows.get(&key) == after.as_ref() {
            return None;
        }
        let before = if let Some(value) = &after {
            self.rows.insert(key.clone(), value.clone())
        } else {
            self.rows.remove(&key)
        };
        Some(Edit { key, before, after })
    }

    pub fn publish(&mut self, seq: u64, edits: Vec<Edit<K, V>>) {
        if edits.is_empty() {
            return;
        }
        self.seq = seq;
        if self.history.len() == WINDOW {
            self.floor = self.history.pop_front().unwrap().0;
        }
        self.history.push_back((seq, edits.into()));
        self.changed.send_replace(seq);
    }
}
