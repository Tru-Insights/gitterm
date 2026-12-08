//! Process-owned local metadata. All methods that wait or walk run on blocking workers.
use super::{index::LocalIndex, ChatBackend, ChatIndexEntry};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, LazyLock, Mutex},
};

#[derive(Clone, Default)]
pub struct IndexSnapshot {
    pub generation: u64,
    pub entries: Arc<Vec<ChatIndexEntry>>,
}
#[derive(Default)]
struct State {
    index: Option<LocalIndex>,
    started: u64,
    completed: u64,
    running: bool,
    #[cfg(test)]
    requests: u64,
    clear_roots: bool,
    snapshot: IndexSnapshot,
    paths: HashMap<String, PathBuf>,
}
/// One home per owner. Production owners are keyed by home, never cleared when
/// another reader uses a different home. No frontend owns a second metadata cache.
pub struct SharedLocalIndex {
    home: PathBuf,
    state: Mutex<State>,
    ready: Condvar,
}
impl SharedLocalIndex {
    pub fn new(home: PathBuf) -> Self {
        Self {
            home,
            state: Mutex::new(State::default()),
            ready: Condvar::new(),
        }
    }
    pub fn clear_repo_roots(&self) {
        self.state
            .lock()
            .expect("Invalidate local index: lock poisoned")
            .clear_roots = true;
    }
    /// No filesystem walk; only use after the caller checks current authority.
    pub fn claude_session_path(&self, session: &str) -> Option<PathBuf> {
        self.state
            .lock()
            .expect("Read session path: lock poisoned")
            .paths
            .get(session)
            .cloned()
    }
    pub fn refresh(&self) -> IndexSnapshot {
        self.refresh_with(|index, home| index.refresh(home))
    }
    fn refresh_with(
        &self,
        walk: impl FnOnce(&mut LocalIndex, &Path) -> Vec<ChatIndexEntry>,
    ) -> IndexSnapshot {
        let mut state = self
            .state
            .lock()
            .expect("Refresh local index: lock poisoned");
        // A caller arriving during a walk must wait for the NEXT walk. All such
        // callers share that one queued pass, rather than serially walking.
        #[cfg(test)]
        {
            state.requests += 1;
        }
        let target = state.started + 1;
        loop {
            if state.completed >= target {
                return state.snapshot.clone();
            }
            if !state.running {
                break;
            }
            state = self
                .ready
                .wait(state)
                .expect("Wait for local index: lock poisoned");
        }
        state.running = true;
        state.started += 1;
        let pass = state.started;
        let mut index = state.index.take().unwrap_or_default();
        if std::mem::take(&mut state.clear_roots) {
            index.clear_repo_roots();
        }
        drop(state);
        // Wake all waiters even on a worker panic, so they can retry instead of
        // waiting forever. Never publish an empty substitute for a failed walk.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            walk(&mut index, &self.home)
        }));
        let mut state = self
            .state
            .lock()
            .expect("Publish local index: lock poisoned");
        state.index = Some(index);
        state.running = false;
        match result {
            Ok(entries) => {
                if state.snapshot.generation == 0 || *state.snapshot.entries != entries {
                    let mut paths = HashMap::new();
                    // The index is newest first. Duplicate IDs choose that same file.
                    for entry in &entries {
                        if entry.backend == ChatBackend::Claude {
                            paths
                                .entry(entry.id.clone())
                                .or_insert_with(|| entry.path.clone());
                        }
                    }
                    state.paths = paths;
                    state.snapshot = IndexSnapshot {
                        generation: state.snapshot.generation + 1,
                        entries: Arc::new(entries),
                    };
                }
                state.completed = pass;
                let snapshot = state.snapshot.clone();
                self.ready.notify_all();
                snapshot
            }
            Err(error) => {
                self.ready.notify_all();
                drop(state);
                std::panic::resume_unwind(error);
            }
        }
    }
    #[cfg(test)]
    pub(crate) fn test_refresh_paused(
        &self,
        started: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    ) -> IndexSnapshot {
        self.refresh_with(|index, home| {
            let entries = index.refresh(home);
            started.send(()).unwrap();
            release.recv().unwrap();
            entries
        })
    }
    #[cfg(test)]
    pub(crate) fn passes_started(&self) -> u64 {
        self.state.lock().unwrap().started
    }
    pub fn counts(&self) -> super::index::RefreshCounts {
        self.state
            .lock()
            .expect("Read index counts: lock poisoned")
            .index
            .as_ref()
            .map(LocalIndex::counts)
            .unwrap_or_default()
    }
}
static OWNERS: LazyLock<Mutex<HashMap<PathBuf, Arc<SharedLocalIndex>>>> =
    LazyLock::new(Default::default);
pub fn shared_local_index(home: &Path) -> Arc<SharedLocalIndex> {
    OWNERS
        .lock()
        .expect("Get local index owner: lock poisoned")
        .entry(home.to_owned())
        .or_insert_with(|| Arc::new(SharedLocalIndex::new(home.to_owned())))
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    fn write(home: &Path, id: &str) {
        let dir = home.join(".claude/projects/fixture");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{id}.jsonl")),
            serde_json::json!({"type":"user", "cwd":home, "message":{"role":"user","content":id}})
                .to_string(),
        )
        .unwrap();
    }
    #[test]
    fn shared_index_request_during_walk_queues_a_fresh_pass() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "first");
        let owner = Arc::new(SharedLocalIndex::new(dir.path().into()));
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let first = owner.clone();
        let handle = std::thread::spawn(move || {
            first.refresh_with(|index, home| {
                let entries = index.refresh(home);
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                entries
            })
        });
        started_rx.recv().unwrap();
        write(dir.path(), "second");
        let queued: Vec<_> = (0..70)
            .map(|_| {
                let owner = owner.clone();
                std::thread::spawn(move || owner.refresh())
            })
            .collect();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while owner.state.lock().unwrap().requests != 71 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        release_tx.send(()).unwrap();
        assert_eq!(handle.join().unwrap().entries.len(), 1);
        for queued in queued {
            assert_eq!(queued.join().unwrap().entries.len(), 2);
        }
        assert_eq!(
            owner.state.lock().unwrap().started,
            2,
            "one running and one queued pass"
        );
        assert_eq!(owner.refresh().generation, 2);
        assert_eq!(owner.counts(), Default::default());
    }
    #[test]
    fn shared_index_failed_walk_can_be_retried() {
        let home = tempfile::tempdir().unwrap();
        write(home.path(), "fixture");
        let owner = SharedLocalIndex::new(home.path().into());
        assert!(std::panic::catch_unwind(
            || owner.refresh_with(|_, _| panic!("fixture walk failed"))
        )
        .is_err());
        assert_eq!(owner.refresh().entries.len(), 1);
    }
    #[test]
    fn shared_index_homes_do_not_thrash_and_duplicate_session_uses_newest() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        write(a.path(), "same");
        write(b.path(), "other");
        let one = shared_local_index(a.path());
        assert!(Arc::ptr_eq(&one, &shared_local_index(a.path())));
        one.refresh();
        shared_local_index(b.path()).refresh();
        one.refresh();
        assert_eq!(one.counts(), Default::default());
        let old = one.claude_session_path("same").unwrap();
        let newer = a.path().join(".claude/projects/newer/same.jsonl");
        std::fs::create_dir_all(newer.parent().unwrap()).unwrap();
        std::fs::copy(&old, &newer).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        one.refresh();
        assert_eq!(one.claude_session_path("same"), Some(newer));
    }
}
