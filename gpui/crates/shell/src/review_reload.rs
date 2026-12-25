//! Owner-scoped review refresh policy; independent of the dock and executor.
#[cfg(test)]
use crate::workspace_status::LocalWorkspace;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SnapshotKey {
    Repo(std::path::PathBuf, u64),
    #[cfg(test)]
    Fixture(std::path::PathBuf, Vec<(usize, String, String, bool)>),
}
#[cfg(test)]
impl SnapshotKey {
    pub fn new(workspace: &LocalWorkspace) -> Self {
        let status = &workspace.status;
        let mut files: Vec<_> = [&status.staged, &status.unstaged, &status.untracked]
            .into_iter()
            .enumerate()
            .flat_map(|(group, files)| {
                files.iter().map(move |file| {
                    (
                        group,
                        file.path.clone(),
                        file.status.clone(),
                        file.is_staged,
                    )
                })
            })
            .collect();
        files.sort();
        Self::Fixture(workspace.root.clone(), files)
    }
}

#[derive(Default)]
pub(crate) struct ReviewReload {
    pub visible: bool,
    last_loaded: Option<SnapshotKey>,
    running: bool,
    pending: bool,
    pub(crate) worker: Option<tokio::task::AbortHandle>,
    pub(crate) generation: u64,
}
impl ReviewReload {
    /// True means start one load. Clicks may request an initial load or retry.
    pub fn request(&mut self, key: SnapshotKey, force: bool) -> bool {
        self.pending |= force;
        if !self.visible || (!self.pending && self.last_loaded.as_ref() == Some(&key)) {
            return false;
        }
        if self.running {
            self.pending = true;
            return false;
        }
        self.running = true;
        self.pending = false;
        // Record the status that triggered this attempt, including failed loads;
        // errors are retried by clicking rather than on every maintenance tick.
        self.last_loaded = Some(key);
        true
    }
    pub fn finish(&mut self) {
        self.running = false;
        self.worker = None;
    }

    pub fn cancel(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.abort();
            self.running = false;
            self.generation += 1;
            self.last_loaded = None;
        }
    }

    pub fn retry_on_snapshot(&mut self) {
        self.last_loaded = None;
    }
}

#[cfg(test)]
mod tests;
