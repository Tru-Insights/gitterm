//! One event-driven native worker for the agent's outside-tool Codex cards.
use crate::harness::{claude::ClaudeSession, HarnessEvent, ItemKind};
use gitterm_core::{
    chat::runtime::RuntimeEvent,
    codex_exec::{
        is_exec_run, parse_exec_args, ExecArgs, Libproc, Processes, Root, RunKey, RunView, Watcher,
    },
    find::watch::CodexRolloutListener,
    harness::claude::ClaudeSessionConfig,
};
use std::{
    collections::{HashMap, HashSet},
    fs::{File, OpenOptions},
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU32, AtomicUsize, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use uuid::Uuid;

type Output = mpsc::UnboundedSender<RuntimeEvent>;
const RUN_UPDATE_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Default)]
pub(super) struct CodexRuns {
    worker: Mutex<Option<Arc<Inbox>>>,
    listener: OnceLock<Arc<CodexRolloutListener>>,
}

impl CodexRuns {
    pub(super) fn use_session_watch(self: &Arc<Self>, home: &Path) {
        let listener = self.listener.get_or_init(|| {
            let owner = Arc::downgrade(self);
            Arc::new(move |path, new_file| {
                let Some(owner) = owner.upgrade() else { return };
                let inbox = owner.worker.lock().unwrap().clone();
                if let Some(inbox) = inbox {
                    inbox.submit_file(path, new_file);
                }
            })
        });
        gitterm_core::find::shared_local_index(home)
            .inputs
            .set_codex_rollout_listener(Arc::downgrade(listener));
    }

    pub(super) fn spawn(
        &self,
        config: ClaudeSessionConfig,
        resolve_program: impl FnOnce() -> Result<PathBuf, String> + Send + 'static,
    ) -> (ClaudeSession, mpsc::UnboundedReceiver<RuntimeEvent>) {
        let worker = {
            let mut worker = self.worker.lock().unwrap();
            if worker.is_none() {
                match Inbox::start() {
                    Ok(inbox) => *worker = Some(inbox),
                    Err(error) => eprintln!("[codex-exec] start native run watcher: {error}"),
                }
            }
            worker.clone()
        };
        let marker = worker.as_ref().map(|_| Uuid::new_v4());
        let (session, pid, mut events) =
            ClaudeSession::spawn_attributed_runtime(config, marker, resolve_program);
        let Some((inbox, marker)) = worker.zip(marker) else {
            return (session, events);
        };
        let (output, receiver) = mpsc::unbounded_channel();
        inbox.chats.fetch_add(1, Ordering::Release);
        inbox.submit(|work| {
            work.launches.push((
                marker,
                Launch {
                    pid,
                    output: output.clone(),
                },
            ));
        });
        tokio::spawn(async move {
            let registration = Registration { marker, inbox };
            let mut bash_tools = HashSet::new();
            while let Some(event) = events.recv().await {
                let scan = match &event {
                    RuntimeEvent::Harness(
                        HarnessEvent::TurnCompleted { .. } | HarnessEvent::ConversationReset { .. },
                    ) => {
                        bash_tools.clear();
                        false
                    }
                    RuntimeEvent::Harness(event) => bash_trigger(event, &mut bash_tools),
                    _ => false,
                };
                let exited = matches!(
                    &event,
                    RuntimeEvent::Harness(HarnessEvent::ProcessExited { .. })
                );
                if output.send(event).is_err() || exited {
                    break;
                }
                if scan {
                    registration.inbox.submit(|work| work.bash.insert(marker));
                }
            }
        });
        (session, receiver)
    }

    #[cfg(test)]
    pub(super) fn scans(&self) -> u64 {
        self.worker
            .lock()
            .unwrap()
            .as_ref()
            .map_or(0, |inbox| inbox.scans.load(Ordering::Relaxed))
    }
}

impl Drop for CodexRuns {
    fn drop(&mut self) {
        if let Some(inbox) = self.worker.get_mut().unwrap() {
            inbox.submit(|work| work.stop = true);
        }
    }
}

fn bash_trigger(event: &HarnessEvent, tools: &mut HashSet<String>) -> bool {
    match event {
        HarnessEvent::ItemStarted {
            id,
            kind: ItemKind::ToolCall { name, .. },
        } if name == "Bash" => tools.insert(id.clone()),
        HarnessEvent::ItemCompleted { id, .. } => tools.remove(id),
        HarnessEvent::SubagentEvent { event, .. } => bash_trigger(event, tools),
        _ => false,
    }
}

struct Registration {
    marker: Uuid,
    inbox: Arc<Inbox>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.inbox.submit(|work| work.closed.insert(self.marker));
        self.inbox.chats.fetch_sub(1, Ordering::Release);
    }
}

struct Launch {
    pid: Arc<AtomicU32>,
    output: Output,
}

#[derive(Default)]
struct Work {
    launches: Vec<(Uuid, Launch)>,
    closed: HashSet<Uuid>,
    bash: HashSet<Uuid>,
    files: HashMap<PathBuf, bool>,
    stop: bool,
    queued: bool,
}

struct Inbox {
    queue: OwnedFd,
    chats: AtomicUsize,
    work: Mutex<Work>,
    tracked_files: Mutex<HashSet<PathBuf>>,
    #[cfg(test)]
    scans: std::sync::atomic::AtomicU64,
}

impl Inbox {
    fn start() -> io::Result<Arc<Self>> {
        // SAFETY: kqueue returns a new descriptor owned by the caller.
        let fd = unsafe { libc::kqueue() };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fd is a newly owned, valid descriptor.
        let queue = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: fcntl sets the descriptor's close-on-exec flag.
        if unsafe { libc::fcntl(queue.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let inbox = Arc::new(Self {
            queue,
            chats: AtomicUsize::new(0),
            work: Mutex::default(),
            tracked_files: Mutex::default(),
            #[cfg(test)]
            scans: Default::default(),
        });
        inbox.change(0, libc::EVFILT_USER, libc::EV_ADD | libc::EV_CLEAR, 0, 0)?;
        let worker = inbox.clone();
        std::thread::Builder::new()
            .name("codex-run-supervisor".into())
            .spawn(move || worker.supervise())?;
        Ok(inbox)
    }

    fn supervise(&self) {
        let mut state = State::default();
        let mut delay = Duration::from_millis(100);
        loop {
            let started = Instant::now();
            let result = std::thread::scope(|scope| {
                std::thread::Builder::new()
                    .name("codex-run-events".into())
                    .spawn_scoped(scope, || state.run(self))?
                    .join()
                    .map_err(|_| io::Error::other("native run watcher panicked"))?
            });
            let Err(error) = result else { return };
            if self.work.lock().unwrap().stop {
                return;
            }
            if started.elapsed() >= Duration::from_secs(30) {
                delay = Duration::from_millis(100);
            }
            eprintln!("[codex-exec] restart native run watcher after {delay:?}: {error}");
            std::thread::sleep(delay);
            delay = (delay * 2).min(Duration::from_secs(5));
        }
    }

    fn submit_file(&self, path: &Path, new_file: bool) {
        if self.chats.load(Ordering::Acquire) == 0
            || (!new_file && !self.tracked_files.lock().unwrap().contains(path))
        {
            return;
        }
        self.submit(|work| {
            work.files
                .entry(path.to_path_buf())
                .and_modify(|created| *created |= new_file)
                .or_insert(new_file);
        });
    }

    fn submit<T>(&self, update: impl FnOnce(&mut Work) -> T) {
        let mut work = self.work.lock().unwrap();
        update(&mut work);
        if !std::mem::replace(&mut work.queued, true) {
            if let Err(error) = self.change(0, libc::EVFILT_USER, 0, libc::NOTE_TRIGGER, 0) {
                work.queued = false;
                eprintln!("[codex-exec] wake native run watcher: {error}");
            }
        }
    }

    fn change(
        &self,
        ident: usize,
        filter: i16,
        flags: u16,
        fflags: u32,
        birth: i64,
    ) -> io::Result<()> {
        self.change_event(ident, filter, flags, fflags, birth, 0)
    }

    fn change_event(
        &self,
        ident: usize,
        filter: i16,
        flags: u16,
        fflags: u32,
        birth: i64,
        data: isize,
    ) -> io::Result<()> {
        let event = libc::kevent {
            ident,
            filter,
            flags,
            fflags,
            data,
            udata: birth as usize as *mut libc::c_void,
        };
        // SAFETY: event is one complete change; no output buffer is requested.
        if unsafe {
            libc::kevent(
                self.queue.as_raw_fd(),
                &event,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn track_exit(&self, key: RunKey) -> io::Result<()> {
        self.change(
            key.0 as usize,
            libc::EVFILT_PROC,
            libc::EV_ADD | libc::EV_ONESHOT,
            libc::NOTE_EXIT,
            key.1,
        )
    }

    fn forget_exit(&self, key: RunKey) {
        let _ = self.change(key.0 as usize, libc::EVFILT_PROC, libc::EV_DELETE, 0, 0);
    }

    fn arm_update(&self, key: RunKey, delay: Duration) -> io::Result<()> {
        self.change_event(
            key.0 as usize,
            libc::EVFILT_TIMER,
            libc::EV_ADD | libc::EV_ONESHOT,
            libc::NOTE_NSECONDS,
            key.1,
            delay.as_nanos().max(1) as isize,
        )
    }

    fn cancel_update(&self, key: RunKey) {
        let _ = self.change(key.0 as usize, libc::EVFILT_TIMER, libc::EV_DELETE, 0, 0);
    }
}

#[derive(Default)]
struct State {
    launches: HashMap<Uuid, (usize, Launch)>,
    outputs: HashMap<usize, (Output, HashSet<RunKey>)>,
    next_tab: usize,
    seen: HashMap<RunKey, Candidate>,
    watcher: Watcher,
    views: HashMap<RunKey, RunView>,
    by_path: HashMap<PathBuf, SessionFile>,
    file_events: HashMap<usize, PathBuf>,
    next_file: usize,
    pending: HashSet<RunKey>,
    pending_paths: HashMap<RunKey, PathBuf>,
    incomplete_files: HashSet<PathBuf>,
    unlinked_subagents: HashMap<String, HashSet<PathBuf>>,
    updates: HashMap<RunKey, RunPublication>,
}

struct RunPublication {
    last_sent: Instant,
    pending: Option<RunView>,
    tab: usize,
}

#[derive(Default)]
struct SessionFile {
    runs: HashSet<RunKey>,
    watch: Option<(usize, File)>,
}

fn session_paths(view: &RunView) -> impl Iterator<Item = &Path> {
    view.rollout_path
        .iter()
        .chain(view.subagents.iter().map(|sub| &sub.rollout_path))
        .map(Path::new)
}

fn thread_ids(view: &RunView) -> impl Iterator<Item = &str> {
    view.thread_id
        .as_deref()
        .into_iter()
        .chain(view.subagents.iter().map(|sub| sub.thread_id.as_str()))
}

enum Candidate {
    Ignored,
    Descendant(ExecArgs),
    Unreadable,
}

fn same_process(key: RunKey) -> bool {
    Libproc
        .info(key.0)
        .ok()
        .flatten()
        .is_some_and(|info| info.start_us == key.1)
}

impl State {
    fn run(&mut self, inbox: &Inbox) -> io::Result<()> {
        // SAFETY: kevent records are plain data; only initialized results are read.
        let mut events: [libc::kevent; 32] = unsafe { std::mem::zeroed() };
        loop {
            // SAFETY: events has capacity for the requested output records.
            let count = unsafe {
                libc::kevent(
                    inbox.queue.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    events.as_mut_ptr(),
                    events.len() as i32,
                    std::ptr::null(),
                )
            };
            if count < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            let events = &events[..count as usize];
            let mut work = if events.iter().any(|event| event.filter == libc::EVFILT_USER) {
                std::mem::take(&mut *inbox.work.lock().unwrap())
            } else {
                Work::default()
            };
            if work.stop {
                return Ok(());
            }
            for event in events
                .iter()
                .filter(|event| event.filter == libc::EVFILT_VNODE)
            {
                if let Some(path) = self.file_events.get(&(event.udata as usize)) {
                    work.files.entry(path.clone()).or_insert(false);
                }
            }
            // Apply queued paths before exit so a coalesced exit has the last tail.
            self.apply(inbox, work);
            for event in events {
                if event.filter == libc::EVFILT_PROC {
                    self.refresh(
                        inbox,
                        (event.ident as u32, event.udata as usize as i64),
                        false,
                        &[],
                    );
                }
            }
            for event in events
                .iter()
                .filter(|event| event.filter == libc::EVFILT_TIMER)
            {
                let key = (event.ident as u32, event.udata as usize as i64);
                if let Some(update) = self.updates.get_mut(&key) {
                    if let Some(view) = update.pending.take() {
                        update.last_sent = Instant::now();
                        if let Some((output, _)) = self.outputs.get(&update.tab) {
                            send_run(output, view);
                        }
                    }
                }
            }
        }
    }

    fn apply(&mut self, inbox: &Inbox, work: Work) {
        for (marker, launch) in work.launches {
            self.next_tab += 1;
            self.outputs
                .insert(self.next_tab, (launch.output.clone(), HashSet::new()));
            self.launches.insert(marker, (self.next_tab, launch));
        }
        for marker in work.closed {
            if let Some((_, keys)) = self
                .launches
                .remove(&marker)
                .and_then(|(tab, _)| self.outputs.remove(&tab))
            {
                for key in keys {
                    inbox.forget_exit(key);
                    self.watcher.forget(key);
                    self.remove_paths(inbox, key);
                    self.remove_update(inbox, key);
                }
            }
        }
        if self.launches.is_empty() {
            self.seen.clear();
            self.clear_incomplete_files(inbox);
            self.unlinked_subagents.clear();
            return;
        }
        let session_created = work.files.values().any(|created| *created);
        let discovered = if !work.bash.is_empty() || session_created {
            self.scan(inbox, &work.bash, session_created)
        } else {
            HashSet::new()
        };
        let mut updates = HashMap::<RunKey, Vec<PathBuf>>::new();
        for key in discovered {
            updates.entry(key).or_default();
        }
        if session_created {
            for &key in &self.pending {
                updates.entry(key).or_default();
            }
        }
        for (path, created) in work.files {
            if let Some(file) = self.by_path.get(&path) {
                for &key in &file.runs {
                    updates.entry(key).or_default().push(path.clone());
                }
            } else if (created || self.incomplete_files.contains(&path))
                && (!self.views.is_empty() || !updates.is_empty())
            {
                self.route_new_file(inbox, path, &mut updates);
            }
        }
        let mut updates: Vec<_> = updates.into_iter().collect();
        while let Some((key, paths)) = updates.pop() {
            self.refresh(inbox, key, true, &paths);
            if let Some(view) = self.views.get(&key) {
                let children: Vec<_> = thread_ids(view)
                    .filter_map(|thread| self.unlinked_subagents.remove(thread))
                    .flatten()
                    .collect();
                if !children.is_empty() {
                    updates.push((key, children));
                }
            }
        }
    }

    fn scan(
        &mut self,
        inbox: &Inbox,
        bash: &HashSet<Uuid>,
        session_created: bool,
    ) -> HashSet<RunKey> {
        #[cfg(test)]
        inbox.scans.fetch_add(1, Ordering::Relaxed);
        let processes = match Libproc.codex_processes() {
            Ok(processes) => processes,
            Err(error) => {
                eprintln!("[codex-exec] list Codex processes: {error}");
                return HashSet::new();
            }
        };
        let mut present = HashSet::new();
        let mut adopted = HashSet::new();
        let mut fallback = HashSet::new();
        for info in processes {
            let key = (info.pid, info.start_us);
            present.insert(key);
            if let Some(candidate) = self.seen.get(&key) {
                if !matches!(candidate, Candidate::Ignored) {
                    fallback.insert(key);
                }
                continue;
            }
            let candidate = match Libproc.args_and_marker(info.pid) {
                Ok((argv, marker, readable)) if same_process(key) && is_exec_run(&argv) => {
                    if let Some((tab, _)) = marker.and_then(|marker| self.launches.get(&marker)) {
                        let tab = *tab;
                        if self.adopt(inbox, key, tab, parse_exec_args(&argv)) {
                            adopted.insert(key);
                        }
                        Candidate::Ignored
                    } else if !readable || marker.is_none() {
                        // A pre-marker process can still be owned by actual ancestry.
                        fallback.insert(key);
                        Candidate::Descendant(parse_exec_args(&argv))
                    } else {
                        Candidate::Ignored
                    }
                }
                Ok(_) => Candidate::Ignored,
                Err(_) => {
                    fallback.insert(key);
                    Candidate::Unreadable
                }
            };
            self.seen.insert(key, candidate);
        }
        self.seen.retain(|key, _| present.contains(key));
        if fallback.is_empty() {
            return adopted;
        }
        // Only a chat with a Bash trigger needs its tree sampled on a Bash-only batch.
        let tabs: Vec<_> = self
            .launches
            .iter()
            .filter(|(marker, _)| session_created || bash.contains(marker))
            .map(|(_, (tab, launch))| (*tab, launch.pid.load(Ordering::Relaxed)))
            .collect();
        for (tab, pid) in tabs {
            let Ok(Some(root)) = Root::capture(tab, pid) else {
                continue;
            };
            let Ok(children) = Libproc.descendants(pid) else {
                continue;
            };
            if !same_process((root.pid, root.start_us)) {
                continue;
            }
            for child in children {
                let key = (child.pid, child.start_us);
                if !fallback.remove(&key) {
                    continue;
                }
                let args = match self.seen.remove(&key) {
                    Some(Candidate::Descendant(args)) => Some(args),
                    Some(Candidate::Unreadable) => Libproc
                        .argv(key.0)
                        .ok()
                        .filter(|argv| is_exec_run(argv))
                        .map(|argv| parse_exec_args(&argv)),
                    _ => None,
                };
                if args.is_some_and(|args| self.adopt(inbox, key, tab, args)) {
                    self.seen.insert(key, Candidate::Ignored);
                    adopted.insert(key);
                } else {
                    self.seen.insert(key, Candidate::Unreadable);
                }
            }
        }
        adopted
    }

    fn adopt(&mut self, inbox: &Inbox, key: RunKey, tab: usize, args: ExecArgs) -> bool {
        if !same_process(key) {
            return false;
        }
        if let Err(error) = inbox.track_exit(key) {
            if same_process(key) {
                eprintln!("[codex-exec] watch process {} exit: {error}", key.0);
            }
            return false;
        }
        if !same_process(key) {
            inbox.forget_exit(key);
            return false;
        }
        self.watcher.adopt(key, tab, args);
        self.outputs.get_mut(&tab).unwrap().1.insert(key);
        true
    }

    fn route_new_file(
        &mut self,
        inbox: &Inbox,
        path: PathBuf,
        updates: &mut HashMap<RunKey, Vec<PathBuf>>,
    ) {
        use gitterm_core::codex_exec::{read_session_meta, RolloutSource};
        match read_session_meta(&path) {
            Ok(None) => {
                inbox.tracked_files.lock().unwrap().insert(path.clone());
                self.incomplete_files.insert(path);
            }
            Ok(Some(meta)) => {
                self.complete_file(inbox, &path);
                if let RolloutSource::Subagent {
                    parent_thread_id, ..
                } = meta.source
                {
                    let mut linked = false;
                    for (&key, view) in &self.views {
                        if thread_ids(view).any(|thread| thread == parent_thread_id) {
                            updates.entry(key).or_default().push(path.clone());
                            linked = true;
                        }
                    }
                    if !linked {
                        // FSEvents can deliver a child's file before its parent's.
                        self.unlinked_subagents
                            .entry(parent_thread_id)
                            .or_default()
                            .insert(path);
                    }
                }
            }
            Err(_) => {
                self.complete_file(inbox, &path);
            }
        }
    }

    fn complete_file(&mut self, inbox: &Inbox, path: &Path) {
        if self.incomplete_files.remove(path) && !self.by_path.contains_key(path) {
            inbox.tracked_files.lock().unwrap().remove(path);
        }
    }

    fn clear_incomplete_files(&mut self, inbox: &Inbox) {
        let mut tracked = inbox.tracked_files.lock().unwrap();
        for path in self.incomplete_files.drain() {
            if !self.by_path.contains_key(&path) {
                tracked.remove(&path);
            }
        }
    }

    fn remove_paths(&mut self, inbox: &Inbox, key: RunKey) {
        self.pending.remove(&key);
        if let Some(path) = self.pending_paths.remove(&key) {
            self.unwatch_file(inbox, &path, key);
        }
        if let Some(view) = self.views.remove(&key) {
            for path in session_paths(&view) {
                self.unwatch_file(inbox, path, key);
            }
        }
        if self.views.is_empty() {
            self.clear_incomplete_files(inbox);
            self.unlinked_subagents.clear();
        }
    }

    fn unwatch_file(&mut self, inbox: &Inbox, path: &Path, key: RunKey) {
        if let Some(file) = self.by_path.get_mut(path) {
            file.runs.remove(&key);
            if file.runs.is_empty() {
                if let Some((cookie, _)) = self.by_path.remove(path).and_then(|file| file.watch) {
                    self.file_events.remove(&cookie);
                }
                if !self.incomplete_files.contains(path) {
                    inbox.tracked_files.lock().unwrap().remove(path);
                }
            }
        }
    }

    fn watch_file(&mut self, inbox: &Inbox, path: &Path, key: RunKey) {
        let file = self.by_path.entry(path.to_path_buf()).or_default();
        if file.runs.is_empty() {
            inbox
                .tracked_files
                .lock()
                .unwrap()
                .insert(path.to_path_buf());
            // FSEvents supplies discovery. A vnode event also reports writes
            // while an open rollout is still being appended.
            self.next_file += 1;
            let cookie = self.next_file;
            let watch = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_EVTONLY)
                .open(path)
                .and_then(|fd| {
                    inbox.change(
                        fd.as_raw_fd() as usize,
                        libc::EVFILT_VNODE,
                        libc::EV_ADD | libc::EV_CLEAR,
                        libc::NOTE_WRITE | libc::NOTE_EXTEND,
                        cookie as i64,
                    )?;
                    Ok(fd)
                });
            match watch {
                Ok(fd) => {
                    self.file_events.insert(cookie, path.to_path_buf());
                    file.watch = Some((cookie, fd));
                }
                Err(error) => eprintln!("[codex-exec] watch rollout {}: {error}", path.display()),
            }
        }
        file.runs.insert(key);
    }

    fn refresh(&mut self, inbox: &Inbox, key: RunKey, live: bool, paths: &[PathBuf]) {
        let now = chrono::Utc::now().timestamp_millis();
        let Some((tab, mut view)) =
            self.watcher
                .refresh(&Libproc, key, Some(live), now, Some(paths))
        else {
            return;
        };
        let old_candidate = self.pending_paths.remove(&key);
        let new_candidate = self.watcher.pending_path(key).map(Path::to_owned);
        if self.views.get(&key) == Some(&view) && old_candidate == new_candidate {
            self.pending_paths
                .extend(old_candidate.map(|path| (key, path)));
            return;
        }
        if live {
            let previous = self.views.remove(&key);
            let old_paths: HashSet<_> = previous
                .iter()
                .flat_map(session_paths)
                .chain(old_candidate.as_deref())
                .collect();
            let new_paths: HashSet<_> = session_paths(&view)
                .chain(new_candidate.as_deref())
                .collect();
            for path in old_paths.difference(&new_paths) {
                self.unwatch_file(inbox, path, key);
            }
            let added: Vec<_> = new_paths
                .difference(&old_paths)
                .map(|path| path.to_path_buf())
                .collect();
            for path in &added {
                self.watch_file(inbox, path, key);
            }
            // Close the interval between the first tail read and registration.
            if !added.is_empty() && new_candidate.is_none() {
                if let Some((_, updated)) =
                    self.watcher
                        .refresh(&Libproc, key, Some(true), now, Some(&added))
                {
                    view = updated;
                }
            }
            if view.rollout_path.is_some() {
                self.pending.remove(&key);
            } else {
                self.pending.insert(key);
                self.pending_paths
                    .extend(new_candidate.map(|path| (key, path)));
            }
            if previous.as_ref() == Some(&view) {
                self.views.extend(previous.map(|view| (key, view)));
                return;
            }
            self.views.insert(key, view.clone());
        } else {
            if let Some(path) = old_candidate {
                self.unwatch_file(inbox, &path, key);
            }
            self.remove_paths(inbox, key);
        }
        if live {
            self.publish(inbox, key, tab, view);
        } else {
            self.remove_update(inbox, key);
            if let Some((output, keys)) = self.outputs.get_mut(&tab) {
                keys.remove(&key);
                send_run(output, view);
            }
        }
    }

    fn publish(&mut self, inbox: &Inbox, key: RunKey, tab: usize, view: RunView) {
        let now = Instant::now();
        match self.updates.entry(key) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(RunPublication {
                    last_sent: now,
                    pending: None,
                    tab,
                });
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                let update = entry.get_mut();
                if update.pending.is_some() {
                    update.pending = Some(view);
                    return;
                }
                let delay = RUN_UPDATE_INTERVAL.saturating_sub(now - update.last_sent);
                if !delay.is_zero() {
                    match inbox.arm_update(key, delay) {
                        Ok(()) => {
                            update.pending = Some(view);
                            return;
                        }
                        Err(error) => eprintln!("[codex-exec] defer run {} update: {error}", key.0),
                    }
                }
                update.last_sent = now;
            }
        }
        if let Some((output, _)) = self.outputs.get(&tab) {
            send_run(output, view);
        }
    }

    fn remove_update(&mut self, inbox: &Inbox, key: RunKey) {
        if self
            .updates
            .remove(&key)
            .is_some_and(|update| update.pending.is_some())
        {
            inbox.cancel_update(key);
        }
    }
}

fn send_run(output: &Output, view: RunView) {
    let _ = output.send(RuntimeEvent::Harness(HarnessEvent::ExternalRuns(vec![
        view,
    ])));
}
