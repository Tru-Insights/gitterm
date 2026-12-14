//! One bounded writer queue per Stage 4 store, on a dedicated thread, so
//! file I/O never runs on the async runtime and jobs for one store run in
//! order. A full queue refuses the job at once.

use std::sync::mpsc::{self, SyncSender, TrySendError};

/// Jobs a store may have waiting (plan §4, "Store writes").
pub const QUEUE_DEPTH: usize = 1024;

type Job = Box<dyn FnOnce() + Send + 'static>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriterError {
    /// The queue holds `QUEUE_DEPTH` jobs.
    Full,
    /// The writer thread is gone (it panicked, or the store shut down).
    Stopped,
}

impl std::fmt::Display for WriterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Full => f.write_str("store writer queue is full"),
            Self::Stopped => f.write_str("store writer stopped"),
        }
    }
}

#[derive(Clone)]
pub struct StoreWriter {
    jobs: SyncSender<Job>,
}

impl StoreWriter {
    /// Start the writer thread for the store `name`. The thread ends when
    /// the last handle is dropped and the queue is drained.
    pub fn spawn(name: &str) -> std::io::Result<Self> {
        Self::spawn_with_depth(name, QUEUE_DEPTH)
    }

    fn spawn_with_depth(name: &str, depth: usize) -> std::io::Result<Self> {
        let (jobs, queue) = mpsc::sync_channel::<Job>(depth);
        std::thread::Builder::new()
            .name(format!("stage4-{name}"))
            .spawn(move || {
                for job in queue {
                    job();
                }
            })?;
        Ok(Self { jobs })
    }

    /// Run `job` on the writer thread and wait for its result.
    pub async fn run<R: Send + 'static>(
        &self,
        job: impl FnOnce() -> R + Send + 'static,
    ) -> Result<R, WriterError> {
        let (reply, result) = tokio::sync::oneshot::channel();
        self.jobs
            .try_send(Box::new(move || {
                let _ = reply.send(job());
            }))
            .map_err(|error| match error {
                TrySendError::Full(_) => WriterError::Full,
                TrySendError::Disconnected(_) => WriterError::Stopped,
            })?;
        result.await.map_err(|_| WriterError::Stopped)
    }

    /// Run `job` on the writer thread from blocking code.
    pub fn run_blocking<R: Send + 'static>(
        &self,
        job: impl FnOnce() -> R + Send + 'static,
    ) -> Result<R, WriterError> {
        let (reply, result) = mpsc::sync_channel(1);
        self.jobs
            .try_send(Box::new(move || {
                let _ = reply.send(job());
            }))
            .map_err(|error| match error {
                TrySendError::Full(_) => WriterError::Full,
                TrySendError::Disconnected(_) => WriterError::Stopped,
            })?;
        result.recv().map_err(|_| WriterError::Stopped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn jobs_run_in_order_off_the_runtime() {
        let writer = StoreWriter::spawn("test").unwrap();
        let runtime_thread = std::thread::current().id();
        let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        for index in 0..10 {
            let order = order.clone();
            let thread = writer
                .run(move || {
                    order.lock().unwrap().push(index);
                    std::thread::current().id()
                })
                .await
                .unwrap();
            assert_ne!(thread, runtime_thread);
        }
        assert_eq!(*order.lock().unwrap(), (0..10).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn a_full_queue_refuses_at_once() {
        let writer = StoreWriter::spawn_with_depth("test", 1).unwrap();
        let (release, gate) = mpsc::channel::<()>();
        let (started_tx, started) = mpsc::channel::<()>();
        // Occupy the thread (queued directly, so nothing waits on the
        // runtime), then fill the one queue slot.
        writer
            .jobs
            .try_send(Box::new(move || {
                started_tx.send(()).unwrap();
                gate.recv().unwrap();
            }))
            .unwrap();
        started.recv().unwrap();
        writer.jobs.try_send(Box::new(|| {})).unwrap();
        assert_eq!(writer.run(|| 2).await, Err(WriterError::Full));
        release.send(()).unwrap();
        // Once the queue drains, jobs are accepted again.
        let (drained_tx, drained) = mpsc::channel::<()>();
        writer
            .jobs
            .send(Box::new(move || drained_tx.send(()).unwrap()))
            .unwrap();
        drained.recv().unwrap();
        assert_eq!(writer.run(|| 3).await, Ok(3));
    }
}
