//! Iced's Work maintenance, sharing its pure schedules and runtime jobs.
use gitterm_core::{issues, work::summary::Focus, work_notes};
use gpui::{App, Global};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Clone)]
pub(crate) struct LiveWork {
    root: PathBuf,
    notes: Arc<Mutex<work_notes::WorkNotes>>,
    notes_serial: Arc<Mutex<()>>,
    /// Held only while a notes commit or push runs: Iced's quit waits for
    /// those, and skips only the periodic probe/status.
    notes_writing: Arc<Mutex<()>>,
    writer: Option<Arc<work_notes::NotesWriter>>,
    issues: Arc<Mutex<Issues>>,
    focus_serial: Arc<Mutex<()>>,
    focus_pending: Arc<Mutex<VecDeque<(PathBuf, Focus)>>>,
    stopped: Arc<AtomicBool>,
    wake: Arc<tokio::sync::Notify>,
}
impl Global for LiveWork {}
impl LiveWork {
    pub fn install(root: &Path, settings: &crate::workspace_config::IcedSettings, cx: &mut App) {
        let home = dirs::home_dir();
        let isolated = gitterm_core::config_paths::resolve_dir_override(
            gitterm_core::config_paths::CONFIG_DIR_ENV,
            std::env::var_os(gitterm_core::config_paths::CONFIG_DIR_ENV),
        )
        .is_some();
        if home.is_none() {
            eprintln!("[work-notes] no home directory; ~/Work is not committed");
        }
        let notes = work_notes::WorkNotes::new(
            home.as_ref()
                .map_or_else(|| PathBuf::from("Work"), |h| h.join("Work")),
            settings.work_notes.auto_commit && !isolated && home.is_some(),
        );
        let writer = home
            .as_ref()
            .filter(|_| settings.work_notes.auto_commit && !isolated)
            .map(|home| work_notes::NotesWriter::authorize(home.join("Work"), true).map(Arc::new))
            .transpose()
            .unwrap_or_else(|error| {
                eprintln!("[work-notes] authorize notes writer: {error}");
                None
            });
        if settings.work_notes.auto_commit && isolated {
            eprintln!(
                "[work-notes] isolated config dir: {} is not committed",
                notes.root().display()
            );
        } else if !settings.work_notes.auto_commit {
            eprintln!(
                "[work-notes] work_notes.auto_commit is off: {} is not committed",
                notes.root().display()
            );
        }
        let this = Self {
            root: root.into(),
            notes: Arc::new(Mutex::new(notes)),
            writer,
            notes_serial: Default::default(),
            notes_writing: Default::default(),
            issues: Arc::new(Mutex::new(Issues::load(root, chrono::Utc::now()))),
            focus_serial: Default::default(),
            focus_pending: Default::default(),
            stopped: Default::default(),
            wake: Default::default(),
        };
        let drain = this.clone();
        if let Some(barrier) = cx.try_global::<crate::lifetime::Barrier>() {
            barrier.register("work-maintenance", move || drain.finish());
        }
        cx.set_global(this.clone());
        if crate::safe_mode::active(cx) {
            return;
        }
        cx.spawn(async move |cx| {
            loop {
                let before = crate::lock(&this.notes, "Read Work notes status")
                    .ok()
                    .and_then(|notes| notes.note().map(str::to_owned));
                let worker = this.clone();
                cx.background_executor()
                    .spawn(async move { worker.poll_notes() })
                    .await;
                let after = crate::lock(&this.notes, "Read Work notes status")
                    .ok()
                    .and_then(|notes| notes.note().map(str::to_owned));
                if after != before {
                    cx.update(|cx| cx.refresh_windows());
                }
                if this.stopped.load(Ordering::SeqCst) {
                    break;
                }
                tokio::select! {
                    _ = cx.background_executor().timer(Duration::from_secs(5)) => {},
                    _ = this.wake.notified() => {},
                }
            }
        })
        .detach();
    }
    fn finish(&self) -> anyhow::Result<()> {
        self.stopped.store(true, Ordering::SeqCst);
        // Like Iced's quit: a periodic probe/status is not waited for, but a
        // commit or push in flight is (stopping it midway can leave git locks).
        let _writing = self
            .notes_writing
            .lock()
            .map_err(|_| anyhow::anyhow!("work notes lock poisoned"))?;
        self.flush_focus().map_err(anyhow::Error::msg)?;
        self.issues
            .lock()
            .map_err(|_| anyhow::anyhow!("issue titles lock poisoned"))?
            .save_dirty(&self.root)
            .map_err(anyhow::Error::msg)
    }
    fn poll_notes(&self) {
        self.poll_notes_with_clock(Instant::now);
    }
    fn poll_notes_with_clock(&self, clock: impl Fn() -> Instant) {
        let Ok(_serial) = crate::lock(&self.notes_serial, "Poll Work notes") else {
            return;
        };
        while !self.stopped.load(Ordering::SeqCst) {
            let next = {
                let Ok(mut notes) = crate::lock(&self.notes, "Schedule Work notes") else {
                    return;
                };
                notes
                    .next_job(clock())
                    .map(|job| (notes.root().to_owned(), job))
            };
            let Some((root, job)) = next else {
                break;
            };
            let periodic = matches!(job, work_notes::Job::Probe | work_notes::Job::Status);
            let _writing = if periodic {
                None
            } else {
                let Ok(writing) = crate::lock(&self.notes_writing, "Write Work notes") else {
                    return;
                };
                Some(writing)
            };
            let result = work_notes::run(&root, job, self.writer.as_deref());
            let Ok(mut notes) = crate::lock(&self.notes, "Complete Work notes") else {
                return;
            };
            notes.finish(result, clock());
        }
    }
    pub fn notes_note(&self, dir: &Path, is_work: bool) -> Option<String> {
        let notes = crate::lock(&self.notes, "Read Work notes status").ok()?;
        notes
            .note()
            .filter(|_| is_work && notes.covers(dir))
            .map(str::to_owned)
    }
    pub fn parked(
        &self,
        workspace: &gitterm_core::workspace_config::WorkspaceConfig,
        claims: bool,
    ) {
        let Ok(mut notes) = crate::lock(&self.notes, "Park Work notes") else {
            return;
        };
        if (!workspace.chats.is_empty() || claims)
            && local(workspace)
            && notes.covers(Path::new(&workspace.dir))
        {
            notes.request_commit();
            self.wake.notify_one();
        }
    }
    pub fn queue_focus(&self, folder: PathBuf, focus: Focus) {
        if let Ok(mut pending) = crate::lock(&self.focus_pending, "Queue Work focus") {
            pending.push_back((folder, focus));
        }
    }
    pub fn flush_focus(&self) -> Result<(), String> {
        let _serial = self
            .focus_serial
            .lock()
            .map_err(|_| "focus writes lock poisoned")?;
        loop {
            let Some((folder, focus)) = crate::lock(&self.focus_pending, "Flush Work focus")?
                .front()
                .cloned()
            else {
                return Ok(());
            };
            save_focus(&self.root, &folder, &focus)?;
            crate::lock(&self.focus_pending, "Flush Work focus")?.pop_front();
        }
    }
    pub fn poll_issues(&self, keys: Vec<String>) -> Result<(), String> {
        let mut issues = match self.issues.try_lock() {
            Ok(state) => state,
            Err(std::sync::TryLockError::WouldBlock) => return Ok(()),
            Err(_) => return Err("issue titles lock poisoned".into()),
        };
        if self.stopped.load(Ordering::SeqCst) {
            return Ok(());
        }
        issues.poll(&self.root, &keys, Instant::now(), chrono::Utc::now())
    }
}

pub(crate) fn local(w: &gitterm_core::workspace_config::WorkspaceConfig) -> bool {
    !w.is_legacy_remote()
        && !matches!(
            w.location,
            Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent { .. })
        )
}

#[derive(Default)]
struct Issues {
    cache: Option<issues::IssueTitlesFile>,
    linear: Option<Option<PathBuf>>,
    failed: HashMap<String, Instant>,
    dirty: bool,
}
impl Issues {
    fn save_dirty(&mut self, root: &Path) -> Result<(), String> {
        if self.dirty {
            self.cache
                .as_ref()
                .ok_or("dirty issue titles have no cache")?
                .save(&issues::IssueTitlesFile::path_in(root))?;
            self.dirty = false;
        }
        Ok(())
    }
    fn load(root: &Path, now: chrono::DateTime<chrono::Utc>) -> Self {
        let mut cache = issues::IssueTitlesFile::load(&issues::IssueTitlesFile::path_in(root));
        let at = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let mut dirty = false;
        for entry in cache.issues.values_mut() {
            dirty |= entry.observe_done(&at);
        }
        Self {
            cache: Some(cache),
            dirty,
            ..Default::default()
        }
    }
    fn poll(
        &mut self,
        root: &Path,
        keys: &[String],
        now: Instant,
        wall: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), String> {
        let path = issues::IssueTitlesFile::path_in(root);
        let cache = self
            .cache
            .get_or_insert_with(|| issues::IssueTitlesFile::load(&path));
        let before = cache.clone();
        let at = wall.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        for entry in cache.issues.values_mut() {
            entry.observe_done(&at);
        }
        self.dirty |= *cache != before;
        if self.dirty {
            cache.save(&path)?;
            self.dirty = false;
            return Ok(());
        }
        let mut due = Vec::new();
        for key in keys {
            if due.len() == issues::ROUND_MAX_KEYS {
                break;
            }
            if !due.contains(key)
                && !self
                    .failed
                    .get(key)
                    .is_some_and(|at| now.saturating_duration_since(*at) < Duration::from_secs(600))
                && issues::needs_fetch(cache.issues.get(key), wall)
            {
                due.push(key.clone());
            }
        }
        if !due.is_empty() {
            let binary = self.linear.get_or_insert_with(|| {
                let found = issues::find_linear(std::env::var_os("PATH").as_deref());
                if found.is_none() { eprintln!("[issue-titles] no `linear` CLI on PATH, /opt/homebrew/bin or /usr/local/bin; issue titles are not read"); }
                found
            });
            if let Some(binary) = binary {
                let result = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| format!("issue titles runtime: {e}"))?
                    .block_on(issues::fetch_round(issues::RoundRequest {
                        binary: binary.clone(),
                        keys: due,
                        prefixes: cache.prefixes.clone(),
                    }));
                let finished = Instant::now();
                let mut failures: Vec<(&str, Vec<&str>)> = Vec::new();
                for (key, value) in &result.results {
                    if let issues::KeyResult::Failed(error) = value {
                        self.failed.insert(key.clone(), finished);
                        if let Some((_, keys)) =
                            failures.iter_mut().find(|(known, _)| *known == error)
                        {
                            keys.push(key);
                        } else {
                            failures.push((error, vec![key]));
                        }
                    } else {
                        self.failed.remove(key);
                        if matches!(value, issues::KeyResult::NotFound) {
                            eprintln!("[issue-titles] {key}: no linear workspace knows it");
                        }
                    }
                }
                for (error, keys) in failures {
                    eprintln!("[issue-titles] {}: not read: {error}", keys.join(", "));
                }
                cache.absorb(&result, &at);
            }
        }
        self.dirty |= *cache != before;
        if self.dirty {
            cache.save(&path)?;
            self.dirty = false;
        }
        Ok(())
    }
}

// The wire representation is src/workspace_overview.rs::FocusPicks: sorted
// folder keys, snake-case externally tagged enum, pretty JSON, no newline.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum PersistedFocus {
    All,
    Coordinator(String),
}
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct FocusPicks(BTreeMap<String, PersistedFocus>);
impl FocusPicks {
    fn load(root: &Path) -> Self {
        let path = root.join("overview-focus.json");
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                eprintln!("[workspace-overview] ignoring unreadable focus picks: {e}");
                Self::default()
            }),
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    eprintln!(
                        "[workspace-overview] cannot read focus picks {}: {e}",
                        path.display()
                    );
                }
                Self::default()
            }
        }
    }
}
/// Stage 4 (F1): the device's focus picks, in its `global` shard by
/// workspace UID (handoff D resolved the folder keys to UIDs). A workspace
/// without a UID has no saved pick.
pub(crate) fn shard_focus(live: &crate::stage4_live::Stage4Live, uid: Option<&str>) -> Focus {
    let pick = uid.and_then(|uid| {
        live.shard(gitterm_core::stage4_settings::GLOBAL_SHARD)?
            .get(FOCUS_FIELD)?
            .get(uid)
            .cloned()
    });
    match pick.map(serde_json::from_value::<PersistedFocus>) {
        Some(Ok(PersistedFocus::All)) => Focus::AllRecent,
        Some(Ok(PersistedFocus::Coordinator(id))) => Focus::Coordinator(id),
        Some(Err(error)) => {
            eprintln!("[workspace-overview] ignoring unreadable focus pick: {error}");
            Focus::Latest
        }
        None => Focus::Latest,
    }
}
/// Stage 4 (F1): save a focus pick to the device's `global` shard.
pub(crate) fn stage_focus(live: &crate::stage4_live::Stage4Live, uid: &str, focus: &Focus) {
    let mut picks = live
        .shard(gitterm_core::stage4_settings::GLOBAL_SHARD)
        .and_then(|mut global| global.remove(FOCUS_FIELD))
        .and_then(|picks| match picks {
            serde_json::Value::Object(picks) => Some(picks),
            _ => None,
        })
        .unwrap_or_default();
    let pick = match focus {
        Focus::Latest => None,
        Focus::AllRecent => Some(PersistedFocus::All),
        Focus::Coordinator(id) => Some(PersistedFocus::Coordinator(id.clone())),
    };
    match pick.map(serde_json::to_value) {
        Some(Ok(value)) => {
            picks.insert(uid.to_owned(), value);
        }
        Some(Err(error)) => {
            eprintln!("[workspace-overview] focus pick not saved: {error}");
            return;
        }
        None => {
            picks.remove(uid);
        }
    }
    let mut fields = serde_json::Map::new();
    fields.insert(FOCUS_FIELD.into(), serde_json::Value::Object(picks));
    live.stage_presentation(gitterm_core::stage4_settings::GLOBAL_SHARD, fields);
}
const FOCUS_FIELD: &str = "overview_focus";
pub(crate) fn load_focus(root: &Path, folder: &Path) -> Focus {
    match FocusPicks::load(root)
        .0
        .get(&folder.to_string_lossy().into_owned())
    {
        Some(PersistedFocus::All) => Focus::AllRecent,
        Some(PersistedFocus::Coordinator(id)) => Focus::Coordinator(id.clone()),
        None => Focus::Latest,
    }
}
pub(crate) fn save_focus(root: &Path, folder: &Path, focus: &Focus) -> Result<(), String> {
    // Different sidebars may finish their writes together; don't lose a pick.
    static WRITER: Mutex<()> = Mutex::new(());
    let _serial = WRITER.lock().map_err(|_| "focus picks lock poisoned")?;
    let mut picks = FocusPicks::load(root);
    let key = folder.to_string_lossy().into_owned();
    match focus {
        Focus::Latest => {
            picks.0.remove(&key);
        }
        Focus::AllRecent => {
            picks.0.insert(key, PersistedFocus::All);
        }
        Focus::Coordinator(id) => {
            picks.0.insert(key, PersistedFocus::Coordinator(id.clone()));
        }
    }
    std::fs::create_dir_all(root)
        .map_err(|e| format!("create focus picks directory {}: {e}", root.display()))?;
    gitterm_core::merge_plan::write_atomically(
        &root.join("overview-focus.json"),
        &serde_json::to_vec_pretty(&picks).map_err(|e| e.to_string())?,
    )
}

impl crate::Shell {
    pub(crate) fn poll_shown_issue_titles(&self, cx: &mut gpui::Context<Self>) {
        let Some(work) = cx.try_global::<LiveWork>().cloned() else {
            return;
        };
        let keys = self
            .active_workspace(cx)
            .filter(|_| {
                let regions = &self.active(cx).store.regions;
                regions.sidebar_mode == crate::SidebarMode::Work && !regions.sidebar_collapsed
            })
            .and_then(|workspace| {
                self.work_state
                    .borrow()
                    .pane(workspace.token())
                    .map(|p| p.summary.issue_keys.clone())
            })
            .unwrap_or_default();
        cx.background_executor()
            .spawn(async move {
                if let Err(error) = work.poll_issues(keys) {
                    eprintln!("[issue-titles] cache not saved: {error}");
                }
            })
            .detach();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    #[test]
    fn shutdown_waits_for_an_in_flight_notes_commit_like_iced() {
        let root = tempfile::tempdir().unwrap();
        let notes = root.path().join("Work");
        std::fs::create_dir(&notes).unwrap();
        let work = with_notes(work_notes::WorkNotes::new(notes, false));
        let writing = work.notes_writing.clone();
        let (ready, running) = std::sync::mpsc::channel();
        let job = std::thread::spawn(move || {
            let _commit = writing.lock().unwrap();
            ready.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(200));
        });
        running.recv().unwrap();
        let started = Instant::now();
        work.finish().unwrap();
        assert!(
            started.elapsed() >= Duration::from_millis(150),
            "quit must wait for a commit/push in flight"
        );
        job.join().unwrap();
    }
    #[test]
    fn shutdown_saves_focus_and_dirty_titles_without_waiting_for_periodic_notes() {
        let root = tempfile::tempdir().unwrap();
        let notes = root.path().join("Work");
        std::fs::create_dir(&notes).unwrap();
        let note = notes.join("placeholder.md");
        std::fs::write(&note, b"already saved note").unwrap();
        let mut cache = issues::IssueTitlesFile::default();
        cache.prefixes.insert("TEST".into(), "placeholder".into());
        let work = LiveWork {
            root: root.path().into(),
            notes: Arc::new(Mutex::new(work_notes::WorkNotes::new(notes, false))),
            notes_serial: Default::default(),
            notes_writing: Default::default(),
            writer: None,
            issues: Arc::new(Mutex::new(Issues {
                cache: Some(cache.clone()),
                dirty: true,
                ..Default::default()
            })),
            focus_serial: Default::default(),
            focus_pending: Default::default(),
            stopped: Default::default(),
            wake: Default::default(),
        };
        let serial = work.notes_serial.clone();
        let (ready, running) = std::sync::mpsc::channel();
        let job = std::thread::spawn(move || {
            let _in_flight = serial.lock().unwrap();
            ready.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(250));
        });
        running.recv().unwrap();
        let started = Instant::now();
        // The previous work-maintenance drain acquired this lock before saves.
        drop(work.notes_serial.lock().unwrap());
        eprintln!(
            "previous periodic notes shutdown wait: {:?}",
            started.elapsed()
        );
        job.join().unwrap();
        // A periodic push can hold this mutex for its whole network timeout.
        let in_flight = work.notes_serial.lock().unwrap();
        let folder = PathBuf::from("/placeholder/work");
        work.queue_focus(folder.clone(), Focus::AllRecent);
        let started = Instant::now();
        work.finish().unwrap();
        eprintln!(
            "shutdown without periodic notes wait: {:?}",
            started.elapsed()
        );
        assert!(work.stopped.load(Ordering::SeqCst));
        assert_eq!(load_focus(root.path(), &folder), Focus::AllRecent);
        assert_eq!(
            issues::IssueTitlesFile::load(&issues::IssueTitlesFile::path_in(root.path())),
            cache
        );
        assert!(!work.issues.lock().unwrap().dirty);
        assert_eq!(std::fs::read(note).unwrap(), b"already saved note");
        drop(in_flight);
    }

    fn script(path: &Path, text: &str) {
        std::fs::write(path, text).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    // Process-local PATH avoids races with the rest of the shell tests. Every
    // CLI name the fixtures could reach is replaced before the child starts.
    pub(crate) fn fixture_process(name: &str, body: impl FnOnce(&Path)) {
        if let Some(root) = std::env::var_os("GITTERM_PARITY_FIXTURE") {
            body(Path::new(&root));
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        script(
            &bin.join("git"),
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$GITTERM_PARITY_FIXTURE/git-calls"
case "$*" in
  'rev-parse --show-toplevel') pwd ;;
  'rev-parse --absolute-git-dir') printf '%s/.git\n' "$PWD" ;;
  'remote get-url origin') printf 'https://example.invalid/notes.git\n' ;;
  status*) if [ ! -f .committed ]; then printf '?? alpha/note.md\000'; fi ;;
  'diff --cached --name-only -z') if [ ! -f .committed ]; then printf 'alpha/note.md\000'; fi ;;
  commit*) : > .committed ;;
  'push origin HEAD') if [ ! -f .first-push ]; then : > .first-push; printf 'offline\n' >&2; exit 1; fi ;;
esac
"#,
        );
        script(
            &bin.join("linear"),
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$GITTERM_PARITY_FIXTURE/linear-calls"
case "$*" in
  'auth list') printf 'WORKSPACE TOKEN\nfixture token\n' ;;
  api*' --variable id=TEST-42 --workspace fixture') printf '{"data":{"issue":{"identifier":"TEST-42","title":"Example title","url":"https://linear.app/fixture/issue/TEST-42","state":{"name":"In Progress","type":"started"}}}}\n' ;;
  *) printf 'fixture CLI failure\n' >&2; exit 1 ;;
esac
"#,
        );
        script(&bin.join("gh"), "#!/bin/sh\nexit 99\n");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture", "--test-threads=1"])
            .env("PATH", &bin)
            .env("GITTERM_PARITY_FIXTURE", temp.path())
            .env("HOME", temp.path())
            .env("GITTERM_V6_CONFIG_DIR", temp.path().join("config"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    pub(crate) fn with_notes(notes: work_notes::WorkNotes) -> LiveWork {
        LiveWork {
            root: notes.root().join("fixture-config"),
            notes: Arc::new(Mutex::new(notes)),
            writer: None,
            notes_serial: Default::default(),
            notes_writing: Default::default(),
            issues: Default::default(),
            focus_serial: Default::default(),
            focus_pending: Default::default(),
            stopped: Default::default(),
            wake: Default::default(),
        }
    }
    #[test]
    fn tru274_review_f5_linear_failure_backoff_starts_when_round_completes() {
        fixture_process(
            "work_background::tests::tru274_review_f5_linear_failure_backoff_starts_when_round_completes",
            |root| {
                let mut state = Issues::default();
                let before = Instant::now();
                // Simulate a round scheduled twenty minutes earlier, without
                // making a test sleep or depending on the CLI's wall runtime.
                let start = before - Duration::from_secs(1200);
                let wall = "2026-11-29T10:00:00Z".parse().unwrap();
                let keys = ["TEST-99".into()];
                state
                    .poll(&root.join("config"), &keys, start, wall)
                    .unwrap();
                let finished = state.failed["TEST-99"];
                assert!(finished >= before, "failure stamped at scheduling time");
                let calls = std::fs::read(root.join("linear-calls")).unwrap();
                state
                    .poll(
                        &root.join("config"),
                        &keys,
                        finished + Duration::from_secs(599),
                        wall,
                    )
                    .unwrap();
                assert_eq!(std::fs::read(root.join("linear-calls")).unwrap(), calls);
                state
                    .poll(
                        &root.join("config"),
                        &keys,
                        finished + Duration::from_secs(600),
                        wall,
                    )
                    .unwrap();
                assert!(std::fs::read(root.join("linear-calls")).unwrap().len() > calls.len());
            },
        );
    }
    #[test]
    fn row118_ev276_notes_tick_quiet_push_retry_and_park() {
        fixture_process(
            "work_background::tests::row118_ev276_notes_tick_quiet_push_retry_and_park",
            |fixture| {
                let root = fixture.join("Work");
                std::fs::create_dir_all(root.join("alpha")).unwrap();
                std::fs::write(root.join("alpha/note.md"), "Example note").unwrap();
                let work = LiveWork {
                    root: fixture.join("config"),
                    notes: Arc::new(Mutex::new(work_notes::WorkNotes::new(root.clone(), true))),
                    writer: Some(Arc::new(
                        work_notes::NotesWriter::authorize(root.clone(), true).unwrap(),
                    )),
                    notes_serial: Default::default(),
                    notes_writing: Default::default(),
                    issues: Default::default(),
                    focus_serial: Default::default(),
                    focus_pending: Default::default(),
                    stopped: Default::default(),
                    wake: Default::default(),
                };
                let now = Instant::now();
                work.poll_notes_with_clock(|| now);
                let calls = std::fs::read(fixture.join("git-calls")).unwrap();
                work.poll_notes_with_clock(|| now + Duration::from_secs(59));
                assert_eq!(std::fs::read(fixture.join("git-calls")).unwrap(), calls);
                work.poll_notes_with_clock(|| now + Duration::from_secs(60));
                assert!(!root.join(".committed").exists());
                work.poll_notes_with_clock(|| now + Duration::from_secs(600));
                assert!(root.join(".committed").exists());
                assert!(
                    work.notes
                        .lock()
                        .unwrap()
                        .note()
                        .unwrap()
                        .contains("notes not pushed")
                );
                work.poll_notes_with_clock(|| now + Duration::from_secs(1500));
                assert!(work.notes.lock().unwrap().note().is_none());
                std::fs::remove_file(root.join(".committed")).unwrap();
                let mut workspace =
                    gitterm_core::workspace_config::initial_workspace(&root.join("alpha"));
                work.parked(&workspace, false); // Ordinary folder isn't work.
                work.poll_notes_with_clock(|| now + Duration::from_secs(1501));
                assert!(!root.join(".committed").exists());
                workspace.chats.push("example-chat".into());
                work.parked(&workspace, false);
                work.poll_notes_with_clock(|| now + Duration::from_secs(1501));
                assert!(root.join(".committed").exists());
                let calls = std::fs::read(fixture.join("git-calls")).unwrap();
                *work.notes.lock().unwrap() = work_notes::WorkNotes::new(root, false);
                work.poll_notes_with_clock(|| now + Duration::from_secs(10000));
                assert_eq!(std::fs::read(fixture.join("git-calls")).unwrap(), calls);
            },
        );
    }
    #[test]
    fn row117_ev_is1_linear_titles_persist_and_failed_keys_wait_ten_minutes() {
        fixture_process(
            "work_background::tests::row117_ev_is1_linear_titles_persist_and_failed_keys_wait_ten_minutes",
            |root| {
                let mut state = Issues::default();
                let now = Instant::now();
                let wall = "2026-11-29T10:00:00Z".parse().unwrap();
                state
                    .poll(
                        &root.join("config"),
                        &["TEST-42".into(), "TEST-99".into(), "TEST-42".into()],
                        now,
                        wall,
                    )
                    .unwrap();
                let cache = issues::IssueTitlesFile::load(&issues::IssueTitlesFile::path_in(
                    &root.join("config"),
                ));
                assert_eq!(
                    cache.issues["TEST-42"].title.as_deref(),
                    Some("Example title")
                );
                assert_eq!(
                    cache.issues["TEST-42"].state_type.as_deref(),
                    Some("started")
                );
                assert_eq!(cache.prefixes["TEST"], "fixture");
                let now = state.failed["TEST-99"];
                let calls = std::fs::read(root.join("linear-calls")).unwrap();
                state
                    .poll(
                        &root.join("config"),
                        &["TEST-42".into(), "TEST-99".into()],
                        now + Duration::from_secs(599),
                        wall,
                    )
                    .unwrap();
                assert_eq!(std::fs::read(root.join("linear-calls")).unwrap(), calls);
                state
                    .poll(
                        &root.join("config"),
                        &["TEST-99".into()],
                        now + Duration::from_secs(600),
                        wall,
                    )
                    .unwrap();
                assert!(std::fs::read(root.join("linear-calls")).unwrap().len() > calls.len());
            },
        );
    }
    #[test]
    fn ev287_focus_roundtrips_iced_bytes_and_clears_latest() {
        let temp = tempfile::tempdir().unwrap();
        let folder = Path::new("/fixture/work");
        save_focus(
            temp.path(),
            folder,
            &Focus::Coordinator("example-chat".into()),
        )
        .unwrap();
        assert_eq!(
            std::fs::read(temp.path().join("overview-focus.json")).unwrap(),
            b"{\n  \"/fixture/work\": {\n    \"coordinator\": \"example-chat\"\n  }\n}"
        );
        assert_eq!(
            load_focus(temp.path(), folder),
            Focus::Coordinator("example-chat".into())
        );
        save_focus(temp.path(), folder, &Focus::AllRecent).unwrap();
        assert_eq!(
            std::fs::read(temp.path().join("overview-focus.json")).unwrap(),
            b"{\n  \"/fixture/work\": \"all\"\n}"
        );
        save_focus(temp.path(), folder, &Focus::Latest).unwrap();
        assert_eq!(
            std::fs::read(temp.path().join("overview-focus.json")).unwrap(),
            b"{}"
        );
        assert_eq!(load_focus(temp.path(), folder), Focus::Latest);
    }
}

#[cfg(test)]
mod w6b_tests {
    use super::*;
    #[test]
    fn w6b_is2_saved_issue_cache_uses_iced_writer_bytes() {
        let root = tempfile::tempdir_in("/private/tmp").unwrap();
        let path = issues::IssueTitlesFile::path_in(root.path());
        let mut cache = issues::IssueTitlesFile::default();
        let at = chrono::Utc::now().to_rfc3339();
        cache.absorb(&issues::RoundOutcome { results: vec![("TEST-42".into(), issues::KeyResult::Found { workspace: "fixture".into(), info: issues::parse_issue(&serde_json::json!({"identifier":"TEST-42","title":"Placeholder","url":"https://linear.app/fixture/issue/TEST-42","state":{"name":"Done"}}).to_string()).unwrap() })] }, &at);
        cache.save(&path).unwrap();
        let mut state = Issues::load(root.path(), chrono::Utc::now());
        state
            .poll(root.path(), &[], Instant::now(), chrono::Utc::now())
            .unwrap();
        let expected = root.path().join("iced-cache.json");
        state.cache.unwrap().save(&expected).unwrap();
        assert_eq!(
            std::fs::read(path).unwrap(),
            std::fs::read(expected).unwrap()
        );
    }
}
