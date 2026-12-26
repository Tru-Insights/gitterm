//! One cancellable job per demanded feed. RPCs and sleeps belong to the job.
use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    hash::Hash,
    sync::{Arc, Mutex},
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tonic::Status;

type Entries<K, D, T> = Arc<Mutex<HashMap<K, Arc<Feed<D, T>>>>>;
pub(in crate::agentd::stage4::relay) type Sample<T> = Option<Result<Arc<T>, Status>>;

pub(in crate::agentd::stage4::relay) struct Pollers<K, D, T>(Entries<K, D, T>);
impl<K, D, T> Default for Pollers<K, D, T> {
    fn default() -> Self {
        Self(Arc::default())
    }
}

pub(in crate::agentd::stage4::relay) struct Feed<D, T> {
    pub cancel: CancellationToken,
    pub epoch: String,
    pub demand: watch::Sender<BTreeMap<uuid::Uuid, D>>,
    pub samples: watch::Sender<Sample<T>>,
}

impl<D, T: PartialEq> Feed<D, T> {
    pub fn publish(&self, sample: T) {
        self.samples.send_if_modified(|previous| {
            if matches!(previous, Some(Ok(previous)) if *previous.as_ref() == sample) {
                return false;
            }
            *previous = Some(Ok(Arc::new(sample)));
            true
        });
    }
}

pub(in crate::agentd::stage4::relay) struct Lease<K: Eq + Hash, D, T> {
    entries: Entries<K, D, T>,
    key: K,
    pub id: uuid::Uuid,
    pub feed: Arc<Feed<D, T>>,
}

impl<K: Eq + Hash, D, T> Drop for Lease<K, D, T> {
    fn drop(&mut self) {
        let mut entries = self.entries.lock().unwrap();
        let mut last = false;
        self.feed.demand.send_modify(|demand| {
            demand.remove(&self.id);
            last = demand.is_empty();
        });
        if last {
            self.feed.cancel.cancel();
            if entries
                .get(&self.key)
                .is_some_and(|feed| Arc::ptr_eq(feed, &self.feed))
            {
                entries.remove(&self.key);
            }
        }
    }
}

impl<K, D, T> Pollers<K, D, T>
where
    K: Clone + Eq + Hash,
    D: Send + Sync + 'static,
    T: Send + Sync + 'static,
{
    pub fn subscribe<F>(
        &self,
        key: K,
        demand: D,
        run: impl FnOnce(Arc<Feed<D, T>>) -> F,
    ) -> Lease<K, D, T>
    where
        F: Future<Output = Result<(), Status>> + Send + 'static,
    {
        let mut entries = self.0.lock().unwrap();
        let id = uuid::Uuid::new_v4();
        if let Some(feed) = entries.get(&key).filter(|feed| !feed.cancel.is_cancelled()) {
            feed.demand.send_modify(|viewers| {
                viewers.insert(id, demand);
            });
            return Lease {
                entries: self.0.clone(),
                key,
                id,
                feed: feed.clone(),
            };
        }
        let feed = Arc::new(Feed {
            cancel: CancellationToken::new(),
            epoch: uuid::Uuid::new_v4().to_string(),
            demand: watch::channel(BTreeMap::from([(id, demand)])).0,
            samples: watch::channel(None).0,
        });
        entries.insert(key.clone(), feed.clone());
        let run = run(feed.clone());
        let task = feed.clone();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = task.cancel.cancelled() => {},
                result = run => {
                    if let Err(status) = result {
                        task.samples.send_replace(Some(Err(status)));
                    }
                    task.cancel.cancel();
                }
            }
        });
        Lease {
            entries: self.0.clone(),
            key,
            id,
            feed,
        }
    }
}

pub(super) async fn next<T>(updates: &mut watch::Receiver<Sample<T>>) -> Result<Arc<T>, Status> {
    loop {
        if let Some(sample) = updates.borrow_and_update().clone() {
            return sample;
        }
        updates
            .changed()
            .await
            .map_err(|_| Status::unavailable("remote feed stopped"))?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    use tokio::time::{self, Duration, Instant};

    #[tokio::test(start_paused = true)]
    async fn shared_schedule_stops_after_last_lease() {
        let polls = Pollers::<&str, (), ()>::default();
        let count = Arc::new(AtomicUsize::new(0));
        let collect = |_| {
            let count = count.clone();
            async move {
                let period = Duration::from_secs(3);
                let mut ticks = time::interval_at(Instant::now() + period, period);
                loop {
                    ticks.tick().await;
                    count.fetch_add(1, Relaxed);
                }
            }
        };
        time::advance(Duration::from_secs(90)).await;
        assert_eq!(count.load(Relaxed), 0);
        let first = polls.subscribe("fixture", (), collect);
        let second = polls.subscribe("fixture", (), |_| async {
            panic!("second lease started a separate timer")
        });
        tokio::task::yield_now().await;
        for tick in 1..=30 {
            time::advance(Duration::from_secs(3)).await;
            tokio::task::yield_now().await;
            assert_eq!(count.load(Relaxed), tick);
        }
        drop(first);
        time::advance(Duration::from_secs(3)).await;
        tokio::task::yield_now().await;
        assert_eq!(count.load(Relaxed), 31);
        drop(second);
        time::advance(Duration::from_secs(90)).await;
        tokio::task::yield_now().await;
        assert_eq!(count.load(Relaxed), 31);
        assert!(polls.0.lock().unwrap().is_empty());
    }
}
