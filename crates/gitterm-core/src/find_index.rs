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
    claude: Arc<HashMap<String, usize>>,
    checkout_roots: Arc<HashMap<PathBuf, PathBuf>>,
    pub(super) checkout_revision: u64,
    pub(super) positions: Arc<HashMap<PathBuf, usize>>,
}
impl IndexSnapshot {
    fn new(generation: u64, entries: Vec<ChatIndexEntry>, index: &LocalIndex) -> Self {
        let mut claude = HashMap::new();
        let mut checkout_roots = HashMap::new();
        let mut positions = HashMap::with_capacity(entries.len());
        // Newest first, including when multiple transcripts share an ID.
        for (position, entry) in entries.iter().enumerate() {
            positions.insert(entry.path.clone(), position);
            if let std::collections::hash_map::Entry::Vacant(slot) =
                checkout_roots.entry(entry.cwd.clone())
            {
                slot.insert(index.checkout_path(&entry.cwd).to_owned());
            }
            if entry.backend == ChatBackend::Claude {
                claude.entry(entry.id.clone()).or_insert(position);
            }
        }
        Self {
            generation,
            entries: Arc::new(entries),
            claude: Arc::new(claude),
            checkout_roots: Arc::new(checkout_roots),
            checkout_revision: index.checkout_revision(),
            positions: Arc::new(positions),
        }
    }

    pub fn checkout_root<'a>(&'a self, cwd: &'a Path) -> &'a Path {
        self.checkout_roots.get(cwd).map_or(cwd, PathBuf::as_path)
    }

    pub fn claude_entry(&self, id: &str) -> Option<&ChatIndexEntry> {
        self.claude.get(id).map(|&position| &self.entries[position])
    }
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
    gate: super::watch::Gate,
    stopped: bool,
    background_consumers: usize,
    initial_background: bool,
    error: Option<String>,
}
/// One home per owner. Production owners are keyed by home, never cleared when
/// another reader uses a different home. No frontend owns a second metadata cache.
pub struct SharedLocalIndex {
    home: PathBuf,
    state: Mutex<State>,
    ready: Condvar,
    pub inputs: super::watch::Inputs,
}
impl SharedLocalIndex {
    pub fn new(home: PathBuf) -> Self {
        Self {
            inputs: super::watch::Inputs::new(home.clone()),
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
    /// Read the last publication without triggering or waiting for a walk.
    pub fn snapshot(&self) -> IndexSnapshot {
        self.state
            .lock()
            .expect("Read local index: lock poisoned")
            .snapshot
            .clone()
    }

    /// No filesystem walk; only use after the caller checks current authority.
    pub fn claude_session_path(&self, session: &str) -> Option<PathBuf> {
        self.snapshot()
            .claude_entry(session)
            .map(|entry| entry.path.clone())
    }
    pub fn refresh(&self) -> Result<IndexSnapshot, String> {
        self.refresh_impl(
            false,
            std::time::Instant::now(),
            std::time::SystemTime::now(),
            LocalIndex::try_refresh_published,
        )
    }
    /// Does not start the controller. Agent loops register before calling this.
    pub fn refresh_background(&self) -> Result<IndexSnapshot, String> {
        self.refresh_background_at(std::time::Instant::now(), std::time::SystemTime::now())
    }
    fn refresh_background_at(
        &self,
        now: std::time::Instant,
        wall: std::time::SystemTime,
    ) -> Result<IndexSnapshot, String> {
        self.refresh_impl(true, now, wall, LocalIndex::try_refresh_published)
    }
    /// Agent service lifetime, shared across config interests for this home.
    #[cfg(test)]
    pub fn register_background(&self, config: &Path) -> Result<(), String> {
        self.register_task_store(
            config,
            Some(&crate::tasks::TaskStore::path_for_config_root(config)),
            true,
        )
    }

    pub(crate) fn register_task_store(
        &self,
        config: &Path,
        task_store_path: Option<&Path>,
        legacy_workspaces: bool,
    ) -> Result<(), String> {
        self.retain_background()?;
        if let Err(error) =
            self.inputs
                .register_task_store(config, task_store_path, legacy_workspaces)
        {
            self.release_background()?;
            return Err(error);
        }
        Ok(())
    }
    pub(crate) fn retain_background(&self) -> Result<(), String> {
        let mut state = self
            .state
            .lock()
            .expect("Register local background consumer: lock poisoned");
        if state.stopped {
            return Err("Local index owner stopped".into());
        }
        if state.background_consumers == 0 {
            state.initial_background = true;
        }
        state.background_consumers += 1;
        Ok(())
    }
    pub fn release_background(&self) -> Result<(), String> {
        let last = {
            let mut state = self
                .state
                .lock()
                .expect("Release local background consumer: lock poisoned");
            if state.background_consumers == 0 {
                return Err("Local index background consumer not registered".into());
            }
            state.background_consumers -= 1;
            if state.background_consumers == 0 {
                state.stopped = true;
                self.ready.notify_all();
                true
            } else {
                false
            }
        };
        if last {
            self.inputs.stop()
        } else {
            Ok(())
        }
    }
    pub(crate) fn safety_due(&self, now: std::time::Instant, wall: std::time::SystemTime) -> bool {
        let state = self
            .state
            .lock()
            .expect("Read index safety deadline: lock poisoned");
        state.initial_background || state.gate.safety_due(now, wall)
    }
    pub(crate) fn pending(&self) -> bool {
        let state = self
            .state
            .lock()
            .expect("Read index pending inputs: lock poisoned");
        state.running
            || state.clear_roots
            || state.initial_background
            || state.error.is_some()
            || state
                .gate
                .pending(self.inputs.token(super::watch::Domain::Index))
    }
    pub fn stop(&self) -> Result<(), String> {
        {
            let mut state = self.state.lock().expect("Stop local index: lock poisoned");
            state.stopped = true;
            self.ready.notify_all();
        }
        self.inputs.stop()
    }
    fn refresh_impl(
        &self,
        background: bool,
        now: std::time::Instant,
        wall: std::time::SystemTime,
        walk: impl FnOnce(
            &mut LocalIndex,
            &Path,
            Option<&IndexSnapshot>,
        ) -> Result<Option<Vec<ChatIndexEntry>>, String>,
    ) -> Result<IndexSnapshot, String> {
        let mut state = self
            .state
            .lock()
            .expect("Refresh local index: lock poisoned");
        if state.stopped {
            return Err("Local index owner stopped".into());
        }
        let token = self.inputs.token(super::watch::Domain::Index);
        // Pure predicate under the state lock; no pass/counter/ack on a no-op.
        if background
            && !state.running
            && !state.clear_roots
            && !state.initial_background
            && !state.gate.due(token, now, wall, false)
        {
            if let Some(error) = &state.error {
                return Err(error.clone());
            }
            if state.snapshot.generation != 0 {
                return Ok(state.snapshot.clone());
            }
        }
        // A caller arriving during a walk must wait for the NEXT walk. All such
        // callers share that one queued pass, rather than serially walking.
        #[cfg(test)]
        {
            state.requests += 1;
        }
        let target = state.started + 1;
        let mut waited = std::time::Duration::ZERO;
        loop {
            if state.stopped {
                return Err("Local index owner stopped".into());
            }
            if state.completed >= target {
                return state
                    .error
                    .clone()
                    .map_or_else(|| Ok(state.snapshot.clone()), Err);
            }
            if !state.running {
                break;
            }
            let waiting = std::time::Instant::now();
            state = self
                .ready
                .wait(state)
                .expect("Wait for local index: lock poisoned");
            waited += waiting.elapsed();
        }
        state.running = true;
        state.initial_background = false;
        state.started += 1;
        let pass = state.started;
        let token = self.inputs.token(super::watch::Domain::Index);
        state.gate.begin(token, now + waited, wall + waited);
        let mut index = state.index.take().unwrap_or_default();
        if std::mem::take(&mut state.clear_roots) {
            index.clear_repo_roots();
        }
        let prior = state.snapshot.clone();
        drop(state);
        // Wake all waiters even on a worker panic, so they can retry instead of
        // waiting forever. Never publish an empty substitute for a failed walk.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let entries = walk(
                &mut index,
                &self.home,
                (prior.generation != 0).then_some(&prior),
            )?;
            Ok::<_, String>(entries.map(|entries| {
                let next = IndexSnapshot::new(prior.generation + 1, entries, &index);
                index.mark_published(&next);
                next
            }))
        }));
        let mut state = self
            .state
            .lock()
            .expect("Publish local index: lock poisoned");
        self.inputs
            .fallback(super::watch::Domain::Index, index.fallback());
        state.index = Some(index);
        state.running = false;
        match result {
            Ok(Ok(next)) if !state.stopped => {
                if let Some(next) = next {
                    self.inputs.index_published();
                    state.snapshot = next;
                }
                state.completed = pass;
                state.gate.complete(token);
                state.error = None;
                let snapshot = state.snapshot.clone();
                self.ready.notify_all();
                Ok(snapshot)
            }
            Ok(result) => {
                self.ready.notify_all();
                match result {
                    Err(error) => {
                        state.completed = pass;
                        state.error = Some(error.clone());
                        Err(error)
                    }
                    Ok(_) => Err("Local index owner stopped during refresh".into()),
                }
            }
            Err(error) => {
                state.completed = pass;
                state.error =
                    Some("Local index walk panicked; verification remains pending".into());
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
        self.refresh_impl(
            false,
            std::time::Instant::now(),
            std::time::SystemTime::now(),
            |index, home, prior| {
                let result = index.try_refresh_published(home, prior);
                started.send(()).unwrap();
                release.recv().unwrap();
                result
            },
        )
        .unwrap()
    }
    #[cfg(test)]
    pub(crate) fn age_for_test(&self, age: std::time::Duration) {
        self.state.lock().unwrap().gate.age_for_test(age);
    }
    /// Count actual walk starts, including an in-flight walk.
    pub fn passes_started(&self) -> u64 {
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
        let handle = std::thread::spawn(move || first.test_refresh_paused(started_tx, release_rx));
        started_rx.recv().unwrap();
        write(dir.path(), "second");
        let queued: Vec<_> = (0..70)
            .map(|_| {
                let owner = owner.clone();
                std::thread::spawn(move || owner.refresh().unwrap())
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
        assert_eq!(owner.refresh().unwrap().generation, 2);
        assert_eq!(owner.counts(), Default::default());
    }
    #[test]
    fn shared_index_failed_walk_can_be_retried() {
        let home = tempfile::tempdir().unwrap();
        write(home.path(), "fixture");
        let owner = SharedLocalIndex::new(home.path().into());
        assert!(std::panic::catch_unwind(|| owner.refresh_impl(
            false,
            std::time::Instant::now(),
            std::time::SystemTime::now(),
            |_, _, _| panic!("fixture walk failed")
        ))
        .is_err());
        assert_eq!(owner.refresh().unwrap().entries.len(), 1);
    }
    #[test]
    fn shared_index_homes_do_not_thrash_and_duplicate_session_uses_newest() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        write(a.path(), "same");
        write(b.path(), "other");
        let one = shared_local_index(a.path());
        assert!(Arc::ptr_eq(&one, &shared_local_index(a.path())));
        one.refresh().unwrap();
        shared_local_index(b.path()).refresh().unwrap();
        one.refresh().unwrap();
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
        one.refresh().unwrap();
        assert_eq!(one.claude_session_path("same"), Some(newer));
    }
    #[test]
    fn clean_background_is_a_pure_noop_and_user_demand_never_starts_native() {
        let home = tempfile::tempdir().unwrap();
        write(home.path(), "fixture");
        let owner = SharedLocalIndex::new(home.path().into());
        let first = owner.refresh().unwrap();
        let counters = {
            let state = owner.state.lock().unwrap();
            (state.started, state.completed)
        };
        for _ in 0..70 {
            let next = owner.refresh_background().unwrap();
            assert!(Arc::ptr_eq(&first.entries, &next.entries));
        }
        let state = owner.state.lock().unwrap();
        assert_eq!((state.started, state.completed), counters);
        assert_eq!(owner.inputs.counts().stream_starts, 0);
        assert_eq!(owner.inputs.counts().probes, 0);
        drop(state);
        owner.refresh().unwrap();
        assert_eq!(owner.passes_started(), counters.0 + 1);
        owner.stop().unwrap();
        assert!(owner.refresh().is_err());
        assert!(owner.refresh_background().is_err());
    }
    #[test]
    fn continuous_appends_at_two_hundred_ms_count_real_bulk_walks_with_five_second_floor() {
        use super::super::watch::{Domain, INPUT_FLOOR};
        let home = tempfile::tempdir().unwrap();
        write(home.path(), "fixture");
        let owner = SharedLocalIndex::new(home.path().into());
        let config = home.path().join("config");
        std::fs::create_dir_all(&config).unwrap();
        owner.register_background(&config).unwrap();
        let at = std::time::Instant::now();
        let wall = std::time::SystemTime::now();
        let mut starts = Vec::new();
        let mut discovery = super::super::watch::Gate::default();
        let steps = (INPUT_FLOOR * 4).as_millis() / 200;
        for step in 0..steps {
            use std::io::Write;
            writeln!(
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(home.path().join(".claude/projects/fixture/fixture.jsonl"))
                    .unwrap(),
                "{{}}"
            )
            .unwrap();
            owner.inputs.dirty(Domain::Index, false);
            // A task/facts commit admits discovery immediately, even while a
            // transcript epoch is waiting for the index's own floor.
            let before_local = owner.inputs.token(Domain::Discovery);
            crate::atomic_file::write_atomically(
                &config.join("tasks.json"),
                step.to_string().as_bytes(),
            )
            .unwrap();
            assert_ne!(before_local, owner.inputs.token(Domain::Discovery));
            let elapsed = std::time::Duration::from_millis(step as u64 * 200);
            let before = owner.passes_started();
            let token = owner.inputs.token(Domain::Discovery);
            assert!(discovery.due(token, at + elapsed, wall + elapsed, false));
            discovery.begin(token, at + elapsed, wall + elapsed);
            owner
                .refresh_background_at(at + elapsed, wall + elapsed)
                .unwrap();
            discovery.complete(token);
            if owner.passes_started() != before {
                starts.push(elapsed);
            }
        }
        assert_eq!(
            starts.len(),
            4,
            "only four actual metadata walks in four floor windows"
        );
        assert!(starts.windows(2).all(|w| w[1] - w[0] >= INPUT_FLOOR));
        owner.stop().unwrap();
    }
    #[test]
    fn event_and_known_write_during_walk_remain_pending_after_publication() {
        let home = tempfile::tempdir().unwrap();
        write(home.path(), "first");
        let owner = Arc::new(SharedLocalIndex::new(home.path().into()));
        let (started, begun) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let running = owner.clone();
        let worker = std::thread::spawn(move || running.test_refresh_paused(started, released));
        begun.recv().unwrap();
        write(home.path(), "later");
        owner.inputs.dirty(super::super::watch::Domain::Index, true);
        release.send(()).unwrap();
        assert_eq!(worker.join().unwrap().entries.len(), 1);
        assert_eq!(owner.refresh_background().unwrap().entries.len(), 2);
        assert_eq!(owner.passes_started(), 2);
    }
    #[test]
    fn silent_loss_and_repo_proof_changes_recover_on_one_shared_safety_deadline() {
        use super::super::watch::INPUT_SAFETY_INTERVAL;
        let home = tempfile::tempdir().unwrap();
        write(home.path(), "first");
        let owner = SharedLocalIndex::new(home.path().into());
        let at = std::time::Instant::now();
        let wall = std::time::SystemTime::now();
        let run = |at, wall| owner.refresh_background_at(at, wall).unwrap();
        run(at, wall);
        write(home.path(), "missed-event");
        assert_eq!(run(at + INPUT_SAFETY_INTERVAL / 2, wall).entries.len(), 1);
        assert_eq!(
            run(at + INPUT_SAFETY_INTERVAL, wall + INPUT_SAFETY_INTERVAL)
                .entries
                .len(),
            2
        );
        for _ in 0..70 {
            run(at + INPUT_SAFETY_INTERVAL, wall + INPUT_SAFETY_INTERVAL);
        }
        assert_eq!(owner.passes_started(), 2);
    }
    #[cfg(unix)]
    #[test]
    fn outside_child_symlink_is_readable_but_marked_degraded_with_reference_equality() {
        let home = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        write(outside.path(), "linked");
        std::fs::create_dir_all(home.path().join(".claude/projects")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join(".claude/projects/fixture"),
            home.path().join(".claude/projects/link"),
        )
        .unwrap();
        let owner = SharedLocalIndex::new(home.path().into());
        let snapshot = owner.refresh().unwrap();
        assert_eq!(
            *snapshot.entries,
            super::super::index::build_local_index(home.path())
        );
        assert_ne!(owner.inputs.counts().degraded_domains, 0);
    }
    #[test]
    fn multiple_config_consumers_share_owner_and_only_last_release_stops_it() {
        let home = tempfile::tempdir().unwrap();
        write(home.path(), "fixture");
        let owner = SharedLocalIndex::new(home.path().into());
        owner
            .register_background(&home.path().join("first-config"))
            .unwrap();
        owner
            .register_background(&home.path().join("second-config"))
            .unwrap();
        let snapshot = owner.refresh_background().unwrap();
        owner.release_background().unwrap();
        assert_eq!(owner.refresh().unwrap().generation, snapshot.generation);
        assert!(owner.inputs.check_running().is_ok());
        owner.release_background().unwrap();
        assert!(owner.refresh().is_err());
        assert!(owner.register_background(home.path()).is_err());
    }
    #[test]
    fn unchanged_metadata_event_reuses_arc_and_parses_nothing() {
        use super::super::watch::{Domain, INPUT_FLOOR};
        let home = tempfile::tempdir().unwrap();
        write(home.path(), "fixture");
        let owner = SharedLocalIndex::new(home.path().into());
        let at = std::time::Instant::now();
        let wall = std::time::SystemTime::now();
        let first = owner.refresh_background_at(at, wall).unwrap();
        owner.inputs.dirty(Domain::Index, false);
        let next = owner
            .refresh_background_at(at + INPUT_FLOOR, wall + INPUT_FLOOR)
            .unwrap();
        assert!(Arc::ptr_eq(&first.entries, &next.entries));
        assert_eq!(first.generation, next.generation);
        assert_eq!(owner.counts(), Default::default());
    }

    #[test]
    fn find_safety_walk_keeps_rows_without_copying() {
        use super::super::watch::INPUT_SAFETY_INTERVAL;
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let project = home.join(".claude/projects/fixture");
        let changing_cwd = home.join("closing checkout");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir(&changing_cwd).unwrap();
        let write = |id: &str, cwd: &Path, title: &str, timestamp: &str| {
            std::fs::write(
                project.join(format!("{id}.jsonl")),
                serde_json::json!({
                    "type": "user", "cwd": cwd, "timestamp": timestamp,
                    "message": {"role": "user", "content": title}
                })
                .to_string(),
            )
            .unwrap();
        };
        let tied = "2026-01-01T00:00:00Z";
        write("editing", home, "before", tied);
        write("closing", &changing_cwd, "closing", tied);
        write("unchanged", home, "unchanged", tied);
        let owner = SharedLocalIndex::new(home.into());
        let initial = owner.refresh_background().unwrap();
        let at = std::time::Instant::now();
        let wall = std::time::SystemTime::now();
        let safety_walk = |step| {
            let elapsed = INPUT_SAFETY_INTERVAL * step;
            owner
                .refresh_background_at(at + elapsed, wall + elapsed)
                .unwrap()
        };
        let quiet = safety_walk(1);
        assert_eq!(owner.passes_started(), 2);
        assert!(Arc::ptr_eq(&initial.entries, &quiet.entries));
        assert_eq!(initial.generation, quiet.generation);
        assert_eq!(owner.counts(), Default::default());

        write("editing", home, "after", "2026-01-02T00:00:00Z");
        std::fs::remove_dir(&changing_cwd).unwrap();
        let changed = safety_walk(2);
        assert_eq!(changed.generation, initial.generation + 1);
        assert_eq!(changed.entries[0].id, "editing");
        assert_eq!(changed.entries[0].title, "after");
        assert!(changed.claude_entry("closing").unwrap().dead_cwd);
        let mut changed_ids: Vec<_> = changed
            .entries
            .iter()
            .filter(|entry| initial.claude_entry(&entry.id) != Some(entry))
            .map(|entry| entry.id.as_str())
            .collect();
        changed_ids.sort_unstable();
        assert_eq!(changed_ids, ["closing", "editing"]);
        assert_eq!(
            *changed.entries,
            super::super::index::build_local_index(home)
        );
        assert_eq!(owner.counts().rows_materialized, 3);
        assert_eq!(owner.counts().full_sorts, 1);
        assert!(Arc::ptr_eq(&changed.entries, &safety_walk(3).entries));
        assert_eq!(owner.counts(), Default::default());
    }

    #[test]
    fn find_equal_mtime_walk_order_publishes_and_counts_each_copy() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let folder = home.join(".claude/projects/fixture");
        std::fs::create_dir_all(&folder).unwrap();
        for id in ["first", "second"] {
            let path = folder.join(format!("{id}.jsonl"));
            std::fs::write(
                &path,
                serde_json::json!({
                    "type": "user", "cwd": home,
                    "timestamp": "2026-01-01T00:00:00Z",
                    "message": {"role": "user", "content": id}
                })
                .to_string(),
            )
            .unwrap();
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(12345))
                .unwrap();
        }
        let owner = SharedLocalIndex::new(home.into());
        let walk = |reverse| {
            owner
                .refresh_impl(
                    false,
                    std::time::Instant::now(),
                    std::time::SystemTime::now(),
                    |index, home, prior| index.test_ordered_walk(home, prior, reverse),
                )
                .unwrap()
        };
        let first = walk(false);
        assert_eq!(first.entries[0].mtime, first.entries[1].mtime);
        assert_eq!(&first.entries[0].id, "first");
        assert_eq!(owner.counts().rows_materialized, 2);
        let second = walk(true);
        assert_eq!(&second.entries[0].id, "second");
        assert_eq!(second.generation, first.generation + 1);
        assert!(!Arc::ptr_eq(&first.entries, &second.entries));
        assert_eq!(owner.counts().rows_materialized, 2);
        assert_eq!(owner.counts().transcripts_parsed, 0);
        assert!(Arc::ptr_eq(&second.entries, &walk(true).entries));
        assert_eq!(owner.counts().rows_materialized, 0);
    }

    #[test]
    fn failed_queued_pass_returns_error_to_all_seventy_waiters_without_rewalking() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        std::fs::write(home.path().join(".claude/projects"), "not a directory").unwrap();
        let owner = Arc::new(SharedLocalIndex::new(home.path().into()));
        let (start, begun) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let first = owner.clone();
        let running = std::thread::spawn(move || {
            first.refresh_impl(
                false,
                std::time::Instant::now(),
                std::time::SystemTime::now(),
                |_, _, _| {
                    start.send(()).unwrap();
                    blocked.recv().unwrap();
                    Err("injected read failure".into())
                },
            )
        });
        begun.recv().unwrap();
        let waiters: Vec<_> = (0..70)
            .map(|_| {
                let owner = owner.clone();
                std::thread::spawn(move || owner.refresh())
            })
            .collect();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while owner.state.lock().unwrap().requests != 71 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        release.send(()).unwrap();
        assert!(running.join().unwrap().is_err());
        for waiter in waiters {
            assert!(waiter.join().unwrap().is_err());
        }
        assert_eq!(owner.passes_started(), 2);
        assert!(owner.refresh_background().is_err());
        assert_eq!(owner.passes_started(), 2);
    }
}
