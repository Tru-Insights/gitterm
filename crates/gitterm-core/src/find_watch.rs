//! Coarse input epochs. Only agent background registration starts native intake.
//! The controller owns all backend calls and has no timer or polling loop.
use notify::{event::AccessKind, Event, EventKind, RecursiveMode, Watcher};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering::SeqCst},
        mpsc, Arc, LazyLock, Mutex, Weak,
    },
    time::{Duration, Instant, SystemTime},
};

pub const INPUT_SAFETY_INTERVAL: Duration = Duration::from_secs(60);
pub const INPUT_FLOOR: Duration = Duration::from_secs(5);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug)]
#[repr(usize)]
pub enum Domain {
    Index,
    Discovery,
    Workers,
    WatchFile,
    PrDirectories,
}
const ALL: u8 = (1 << 5) - 1;
fn bit(domain: Domain) -> u8 {
    1 << domain as usize
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Token {
    native: u64,
    local: u64,
}
#[derive(Default)]
struct Epochs {
    native: [AtomicU64; 5],
    local: [AtomicU64; 5],
    degraded: AtomicU8,
    fallback: AtomicU8,
    timed_out: AtomicBool,
    failed: AtomicBool,
    error_notice: AtomicBool,
    error_generation: AtomicU64,
    error: Mutex<Option<notify::Error>>,
    stopped: AtomicBool,
    callbacks: AtomicU64,
    non_transcript: AtomicU64,
    probes: AtomicU64,
    starts: AtomicU64,
    paths: AtomicU64,
    #[cfg(target_os = "macos")]
    codex_rollouts: std::sync::RwLock<Option<Weak<CodexRolloutListener>>>,
}
/// Native rollout file changes and whether a file appeared or was renamed.
#[cfg(target_os = "macos")]
pub type CodexRolloutListener = dyn Fn(&Path, bool) + Send + Sync;

impl Epochs {
    fn dirty(&self, domains: u8, local: bool) {
        for (i, epoch) in if local { &self.local } else { &self.native }
            .iter()
            .enumerate()
        {
            if domains & (1 << i) != 0 {
                epoch.fetch_add(1, SeqCst);
            }
        }
    }
    fn token(&self, domain: Domain) -> Token {
        Token {
            native: self.native[domain as usize].load(SeqCst),
            local: self.local[domain as usize].load(SeqCst),
        }
    }
}

/// Tracks successful verification separately from attempts. Failed unchanged
/// input retries only at safety, while new ingress and explicit demand may retry.
#[derive(Default)]
pub struct Gate {
    attempted: Option<(Token, Instant, SystemTime)>,
    verified: Option<Token>,
    retry_on_floor: bool,
}
impl Gate {
    pub fn due(&self, token: Token, now: Instant, wall: SystemTime, explicit: bool) -> bool {
        let Some((last, at, _)) = self.attempted else {
            return true;
        };
        if explicit || token.local != last.local {
            return true;
        }
        let safety = self.safety_due(now, wall);
        safety
            || ((token != last || self.retry_on_floor)
                && now.saturating_duration_since(at) >= INPUT_FLOOR)
    }
    pub fn safety_due(&self, now: Instant, wall: SystemTime) -> bool {
        self.attempted.is_none_or(|(_, at, time)| {
            now.saturating_duration_since(at) >= INPUT_SAFETY_INTERVAL
                || wall
                    .duration_since(time)
                    .map_or(true, |age| age >= INPUT_SAFETY_INTERVAL)
        })
    }
    pub fn pending(&self, token: Token) -> bool {
        self.verified != Some(token) || self.retry_on_floor
    }
    pub fn begin(&mut self, token: Token, now: Instant, wall: SystemTime) {
        self.attempted = Some((token, now, wall));
        self.retry_on_floor = false;
    }
    pub fn complete(&mut self, token: Token) {
        self.verified = Some(token);
        self.retry_on_floor = false;
    }
    pub fn retry_publication(&mut self) {
        self.retry_on_floor = true;
    }
    #[cfg(test)]
    pub(crate) fn age_for_test(&mut self, age: Duration) {
        if let Some((_, at, wall)) = &mut self.attempted {
            *at -= age;
            *wall -= age;
        }
    }
    pub fn clean(&self, token: Token, now: Instant, wall: SystemTime) -> bool {
        self.verified == Some(token) && !self.due(token, now, wall, false)
    }
}

#[derive(Clone)]
struct Slot {
    logical: PathBuf,
    recursive: bool,
    domains: u8,
}
fn source_slots(home: &Path) -> Vec<Slot> {
    [
        (
            ".claude/projects",
            bit(Domain::Index) | bit(Domain::Discovery),
        ),
        (".codex/sessions", bit(Domain::Index)),
        (".pi/agent/sessions", bit(Domain::Index)),
    ]
    .into_iter()
    .map(|(path, domains)| Slot {
        logical: home.join(path),
        recursive: true,
        domains,
    })
    .collect()
}
fn config_slots(root: &Path, _legacy_workspaces: bool) -> Vec<Slot> {
    #[allow(unused_mut)]
    let mut slots: Vec<_> = [
        (
            "chat-meta",
            true,
            bit(Domain::Discovery) | bit(Domain::PrDirectories),
        ),
        (
            "merge-plans",
            true,
            bit(Domain::Discovery) | bit(Domain::PrDirectories),
        ),
        ("github-accounts.json", false, bit(Domain::Discovery)),
        ("pr-watch.json", false, bit(Domain::WatchFile)),
    ]
    .into_iter()
    .map(|(path, recursive, domains)| Slot {
        logical: root.join(path),
        recursive,
        domains,
    })
    .collect();
    #[cfg(test)]
    if _legacy_workspaces {
        slots.push(Slot {
            logical: root.join(crate::workspace_document::LEGACY_WORKSPACES_FILE),
            recursive: false,
            domains: bit(Domain::Discovery) | bit(Domain::Workers),
        });
    }
    slots
}
fn task_store_slot(path: &Path) -> Slot {
    Slot {
        logical: path.into(),
        recursive: false,
        domains: bit(Domain::Discovery) | bit(Domain::Workers),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RootState {
    physical: Option<PathBuf>,
    // Directory mtime changes do not mean a root has been replaced.
    identity: Option<(u64, u64)>,
    link: Option<(u64, u64)>,
    file: Option<crate::file_read_cache::Stamp>,
}
#[cfg(unix)]
fn identity(meta: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}
#[cfg(not(unix))]
fn identity(meta: &std::fs::Metadata) -> (u64, u64) {
    (
        meta.created()
            .ok()
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map_or(0, |t| t.as_secs()),
        0,
    )
}
fn root_state(slot: &Slot) -> std::io::Result<RootState> {
    let link = match std::fs::symlink_metadata(&slot.logical) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(RootState {
                physical: None,
                identity: None,
                link: None,
                file: None,
            })
        }
        Err(e) => return Err(e),
    };
    let meta = match std::fs::metadata(&slot.logical) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(RootState {
                physical: None,
                identity: None,
                link: Some(identity(&link)),
                file: None,
            })
        }
        Err(e) => return Err(e),
    };
    Ok(RootState {
        physical: Some(std::fs::canonicalize(&slot.logical)?),
        identity: Some(identity(&meta)),
        link: link.is_symlink().then(|| identity(&link)),
        file: if slot.recursive {
            None
        } else {
            crate::file_read_cache::stamp(&slot.logical)?
        },
    })
}
fn needs_registration(old: &RootState, next: &RootState) -> bool {
    old.physical != next.physical
        || (cfg!(not(target_os = "macos")) && old.identity != next.identity)
}

#[derive(Clone, Copy, Default, Debug)]
pub struct WatchCounts {
    pub callbacks: u64,
    pub non_transcript_events: u64,
    pub probes: u64,
    /// Completed nonempty watch sets; a backend can start intermediate streams while adding paths.
    pub stream_starts: u64,
    pub paths: u64,
    pub degraded_domains: u8,
    pub timed_out: bool,
}
struct Controller {
    sender: mpsc::SyncSender<Command>,
}
enum Command {
    Configure(Vec<Slot>, mpsc::Sender<CommandReply>),
    Probe(Instant, mpsc::Sender<CommandReply>),
    Stop(mpsc::Sender<CommandReply>),
}
enum CommandReply {
    Started(Instant),
    Completed,
}
impl Command {
    fn started(&self) {
        let (Self::Configure(_, ack) | Self::Probe(_, ack) | Self::Stop(ack)) = self;
        let _ = ack.send(CommandReply::Started(Instant::now()));
    }
}
struct Routing {
    slots: Vec<Slot>,
    epochs: Weak<Epochs>,
}
static ROUTES: LazyLock<Mutex<Vec<Routing>>> = LazyLock::new(Default::default);
static NATIVE_DISABLED: AtomicBool = AtomicBool::new(false);
fn update_routes(epochs: &Arc<Epochs>, roots: &[(Slot, RootState)]) {
    let mut slots = Vec::new();
    for (slot, state) in roots {
        slots.push(slot.clone());
        if let Some(path) = &state.physical {
            if path != &slot.logical {
                slots.push(Slot {
                    logical: path.clone(),
                    ..slot.clone()
                });
            }
        }
    }
    let mut routes = ROUTES.lock().unwrap();
    routes.retain(|r| r.epochs.strong_count() > 0 && !r.epochs.ptr_eq(&Arc::downgrade(epochs)));
    routes.push(Routing {
        slots,
        epochs: Arc::downgrade(epochs),
    });
}

pub struct Inputs {
    home: PathBuf,
    epochs: Arc<Epochs>,
    slots: Mutex<Vec<Slot>>,
    controller: Mutex<Option<Controller>>,
    probe_at: Mutex<Option<Instant>>,
}
impl Inputs {
    pub fn new(home: PathBuf) -> Self {
        Self {
            slots: Mutex::new(source_slots(&home)),
            home,
            epochs: Default::default(),
            controller: Default::default(),
            probe_at: Default::default(),
        }
    }
    pub fn token(&self, domain: Domain) -> Token {
        let mut token = self.epochs.token(domain);
        if matches!(domain, Domain::Discovery) {
            let index = self.epochs.token(Domain::Index);
            token.native = token.native.wrapping_add(index.native);
            token.local = token.local.wrapping_add(index.local);
        }
        token
    }
    #[cfg(target_os = "macos")]
    pub fn set_codex_rollout_listener(&self, listener: Weak<CodexRolloutListener>) {
        *self.epochs.codex_rollouts.write().unwrap() = Some(listener);
    }

    pub fn registered(&self) -> bool {
        self.controller.lock().unwrap().is_some()
    }
    pub fn check_running(&self) -> Result<(), String> {
        if self.epochs.stopped.load(SeqCst) {
            Err("Local input owner stopped".into())
        } else {
            Ok(())
        }
    }
    pub(crate) fn task_committed(&self) {
        self.epochs.dirty(bit(Domain::Discovery), true);
    }

    pub(crate) fn catalog_changed(&self) {
        self.epochs
            .dirty(bit(Domain::Discovery) | bit(Domain::Workers), true);
    }

    /// Blocking-worker API, called solely by an agent background loop.
    #[cfg(test)]
    pub(crate) fn register(&self, root: &Path) -> Result<(), String> {
        self.register_task_store(
            root,
            Some(&crate::tasks::TaskStore::path_for_config_root(root)),
            true,
        )
    }

    pub(crate) fn register_task_store(
        &self,
        root: &Path,
        task_store_path: Option<&Path>,
        legacy_workspaces: bool,
    ) -> Result<(), String> {
        self.check_running()?;
        let mut controller = self.controller.lock().unwrap();
        let mut slots = self.slots.lock().unwrap();
        let config_added = !slots
            .iter()
            .any(|s| s.logical == root.join("pr-watch.json"));
        if config_added {
            slots.extend(config_slots(root, legacy_workspaces));
        }
        let task_added = task_store_path.is_some_and(|path| {
            if slots.iter().any(|s| s.logical == path) {
                return false;
            }
            slots.push(task_store_slot(path));
            true
        });
        if controller.is_some() && !config_added && !task_added {
            return Ok(());
        }
        // Registration precedes the initial read, including synchronous writes.
        {
            let mut routing = slots.clone();
            // Desktop persistence canonicalizes its root. Keep that writer's
            // alias even when native setup is disabled and cannot update routes.
            if let Ok(physical) = std::fs::canonicalize(root) {
                if physical != root {
                    routing.extend(config_slots(&physical, legacy_workspaces));
                }
            }
            let writer_path = task_store_path
                .and_then(|path| path.parent().zip(path.file_name()))
                .and_then(|(parent, name)| {
                    std::fs::canonicalize(parent).ok().map(|dir| dir.join(name))
                });
            if let Some(path) = writer_path.filter(|path| Some(path.as_path()) != task_store_path) {
                routing.push(task_store_slot(&path));
            }
            let mut routes = ROUTES.lock().unwrap();
            routes.retain(|r| {
                r.epochs.strong_count() > 0 && !r.epochs.ptr_eq(&Arc::downgrade(&self.epochs))
            });
            routes.push(Routing {
                slots: routing,
                epochs: Arc::downgrade(&self.epochs),
            });
        }
        if self.epochs.timed_out.load(SeqCst) || NATIVE_DISABLED.load(SeqCst) {
            self.epochs.timed_out.store(true, SeqCst);
            self.epochs.degraded.store(ALL, SeqCst);
            return Ok(());
        }
        if controller.is_none() {
            let (sender, receiver) = mpsc::sync_channel(1);
            let epochs = self.epochs.clone();
            let home = self.home.clone();
            if let Err(error) = std::thread::Builder::new()
                .name("local-input-controller".into())
                .spawn(move || controller_run(home, epochs, receiver))
            {
                self.epochs.timed_out.store(true, SeqCst);
                self.epochs.degraded.store(ALL, SeqCst);
                eprintln!("[local-inputs] start controller: {error}; using safety polling");
                return Ok(());
            }
            *controller = Some(Controller { sender });
        }
        let sender = controller.as_ref().unwrap().sender.clone();
        let paths = slots.clone();
        drop(slots);
        drop(controller);
        // FSEvents restarts synchronously for each added path. Budget each
        // restart and the final old-stream drop, rather than one probe budget.
        let timeout = COMMAND_TIMEOUT.saturating_mul(paths.len().saturating_add(1) as u32);
        self.command_with_timeout(&sender, |ack| Command::Configure(paths, ack), timeout);
        Ok(())
    }
    fn command(
        &self,
        sender: &mpsc::SyncSender<Command>,
        make: impl FnOnce(mpsc::Sender<CommandReply>) -> Command,
    ) {
        self.command_with_timeout(sender, make, COMMAND_TIMEOUT)
    }
    fn command_with_timeout(
        &self,
        sender: &mpsc::SyncSender<Command>,
        make: impl FnOnce(mpsc::Sender<CommandReply>) -> Command,
        timeout: Duration,
    ) {
        if self.epochs.timed_out.load(SeqCst) || NATIVE_DISABLED.load(SeqCst) {
            return;
        }
        // At most one executing command and one queued command precede us.
        // Either may be a full-set Configure, whose restart budget is longer
        // than a Probe's. Bound queueing separately from execution.
        let queue_budget = COMMAND_TIMEOUT
            .saturating_mul(self.slots.lock().unwrap().len().saturating_add(1) as u32)
            .saturating_mul(2);
        let mut deadline = Instant::now() + queue_budget;
        let (ack, reply) = mpsc::channel();
        let mut command = make(ack);
        let sent = loop {
            match sender.try_send(command) {
                Ok(()) => break true,
                Err(mpsc::TrySendError::Disconnected(_)) => break false,
                Err(mpsc::TrySendError::Full(pending)) => {
                    command = pending;
                    if Instant::now() >= deadline {
                        break false;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        };
        let completed = sent
            && loop {
                match reply.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(CommandReply::Started(at)) => deadline = at + timeout,
                    Ok(CommandReply::Completed) => break true,
                    Err(_) => break false,
                }
            };
        if !completed {
            self.epochs.timed_out.store(true, SeqCst);
            self.epochs.degraded.store(ALL, SeqCst);
            self.epochs.dirty(ALL, false);
            // Production never starts or retries another native stream in this process.
            #[cfg(not(test))]
            {
                NATIVE_DISABLED.store(true, SeqCst);
                for route in ROUTES.lock().unwrap().iter() {
                    if let Some(epochs) = route.epochs.upgrade() {
                        epochs.timed_out.store(true, SeqCst);
                        epochs.degraded.store(ALL, SeqCst);
                    }
                }
            }
            eprintln!("[local-inputs] controller command timed out or disconnected; native coverage disabled for this process; using safety polling");
        }
    }
    /// Existing loops request the bounded root probe, never a controller timer.
    pub fn probe(&self, now: Instant) -> Result<(), String> {
        self.check_running()?;
        if self.epochs.timed_out.load(SeqCst) || NATIVE_DISABLED.load(SeqCst) {
            return Ok(());
        }
        let mut last = self.probe_at.lock().unwrap();
        if last.is_some_and(|at| now.saturating_duration_since(at) < INPUT_FLOOR) {
            return Ok(());
        }
        let sender = self
            .controller
            .lock()
            .unwrap()
            .as_ref()
            .map(|c| c.sender.clone());
        if let Some(sender) = sender {
            *last = Some(now);
            drop(last);
            self.command(&sender, |ack| Command::Probe(now, ack));
        }
        Ok(())
    }
    pub fn stop(&self) -> Result<(), String> {
        self.epochs.stopped.store(true, SeqCst);
        let sender = self.controller.lock().unwrap().take().map(|c| c.sender);
        if let Some(sender) = sender {
            self.command(&sender, Command::Stop);
        }
        if self.epochs.timed_out.load(SeqCst) {
            Err("Local input controller teardown incomplete after bounded wait".into())
        } else {
            Ok(())
        }
    }
    pub(crate) fn index_published(&self) {
        self.epochs.dirty(bit(Domain::Discovery), false);
    }
    pub(crate) fn fallback(&self, domain: Domain, fallback: bool) {
        if fallback {
            self.epochs.fallback.fetch_or(bit(domain), SeqCst);
        } else {
            self.epochs.fallback.fetch_and(!bit(domain), SeqCst);
        }
    }
    pub fn counts(&self) -> WatchCounts {
        WatchCounts {
            callbacks: self.epochs.callbacks.load(SeqCst),
            non_transcript_events: self.epochs.non_transcript.load(SeqCst),
            probes: self.epochs.probes.load(SeqCst),
            stream_starts: self.epochs.starts.load(SeqCst),
            paths: self.epochs.paths.load(SeqCst),
            degraded_domains: if self.epochs.timed_out.load(SeqCst)
                || self.epochs.failed.load(SeqCst)
                || NATIVE_DISABLED.load(SeqCst)
            {
                ALL
            } else {
                self.epochs.degraded.load(SeqCst) | self.epochs.fallback.load(SeqCst)
            },
            timed_out: self.epochs.timed_out.load(SeqCst),
        }
    }
    #[cfg(test)]
    pub(crate) fn dirty(&self, domain: Domain, local: bool) {
        self.epochs.dirty(bit(domain), local);
    }
    #[cfg(test)]
    pub(crate) fn simulate_controller_timeout(&self) {
        self.stop().unwrap();
        let (sender, receiver) = mpsc::sync_channel::<Command>(1);
        let (release, held) = mpsc::channel::<()>();
        let controller = std::thread::spawn(move || {
            let command = receiver.recv().unwrap();
            command.started();
            let _ = held.recv();
        });
        self.command_with_timeout(&sender, Command::Stop, Duration::from_millis(1));
        drop(release);
        controller.join().unwrap();
        self.epochs.stopped.store(false, SeqCst);
    }
}
impl Drop for Inputs {
    fn drop(&mut self) {
        // Drop never waits and never drops a backend on a caller thread.
        self.epochs.stopped.store(true, SeqCst);
        if let Some(controller) = self.controller.get_mut().unwrap().take() {
            let (ack, _) = mpsc::channel();
            let _ = controller.sender.try_send(Command::Stop(ack));
        }
    }
}

/// Successful commit hook: no owner creation, filesystem access or controller wait.
pub(crate) fn committed(path: &Path) {
    let routes = ROUTES.lock().unwrap();
    for route in routes.iter() {
        if let Some(epochs) = route.epochs.upgrade() {
            let domains = route
                .slots
                .iter()
                .filter(|slot| matches_slot(slot, path))
                .fold(0, |domains, slot| domains | slot.domains);
            epochs.dirty(domains, true);
        }
    }
}
fn matches_slot(slot: &Slot, path: &Path) -> bool {
    if slot.recursive {
        path.starts_with(&slot.logical)
    } else {
        path == slot.logical
    }
}

fn handle_event(epochs: &Epochs, slots: &[(Slot, RootState)], event: notify::Result<Event>) {
    // Linux emits open/access while we read; discard before any epoch or work.
    if matches!(
        &event,
        Ok(Event {
            kind: EventKind::Access(
                AccessKind::Read
                    | AccessKind::Open(_)
                    | AccessKind::Close(notify::event::AccessMode::Read)
            ),
            ..
        })
    ) {
        return;
    }
    if epochs.timed_out.load(SeqCst) || epochs.stopped.load(SeqCst) || NATIVE_DISABLED.load(SeqCst)
    {
        return;
    }
    epochs.callbacks.fetch_add(1, SeqCst);
    let event = match event {
        Ok(event) => event,
        Err(error) => {
            epochs.error_generation.fetch_add(1, SeqCst);
            if !epochs.failed.swap(true, SeqCst) {
                epochs.degraded.store(ALL, SeqCst);
                epochs.dirty(ALL, false);
            }
            if let Ok(mut detail) = epochs.error.try_lock() {
                if detail.is_none() {
                    *detail = Some(error);
                }
            }
            epochs.error_notice.store(true, SeqCst);
            return;
        }
    };
    if event.need_rescan()
        || event.paths.is_empty()
        || matches!(event.kind, EventKind::Any | EventKind::Other)
    {
        epochs.dirty(ALL, false);
        return;
    }
    #[cfg(target_os = "macos")]
    let mut codex_rollouts = None;
    #[cfg(target_os = "macos")]
    let new_file = matches!(
        event.kind,
        EventKind::Create(_) | EventKind::Modify(notify::event::ModifyKind::Name(_))
    );
    let mut domains = 0;
    for path in &event.paths {
        for (slot, state) in slots {
            let physical_match = state.physical.as_ref().is_some_and(|root| {
                if slot.recursive {
                    path.starts_with(root)
                } else {
                    path == root
                }
            });
            if matches_slot(slot, path) || physical_match {
                domains |= slot.domains;
                #[cfg(target_os = "macos")]
                if slot.logical.ends_with(".codex/sessions")
                    && crate::codex_exec::is_rollout_path(path)
                {
                    if let Some(listener) = codex_rollouts.get_or_insert_with(|| {
                        epochs
                            .codex_rollouts
                            .read()
                            .unwrap()
                            .as_ref()
                            .and_then(Weak::upgrade)
                    }) {
                        listener(path, new_file);
                    }
                }
            }
        }
        if path.extension().is_none_or(|ext| ext != "jsonl")
            && slots.iter().any(|(s, state)| {
                s.logical.ends_with(".claude/projects")
                    && (path.starts_with(&s.logical)
                        || state.physical.as_ref().is_some_and(|p| path.starts_with(p)))
            })
        {
            epochs.non_transcript.fetch_add(1, SeqCst);
        }
    }
    // Paths outside our leaves are irrelevant (e.g. a rename's other endpoint).
    epochs.dirty(domains, false);
}

#[cfg(target_os = "macos")]
type Native = notify::FsEventWatcher;
#[cfg(any(target_os = "linux", target_os = "android"))]
type Native = notify::INotifyWatcher;
#[cfg(target_os = "windows")]
type Native = notify::ReadDirectoryChangesWatcher;
#[cfg(any(
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
type Native = notify::KqueueWatcher;
#[cfg(not(any(
    target_os = "macos",
    target_os = "linux",
    target_os = "android",
    target_os = "windows",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
)))]
type Native = notify::NullWatcher;

fn supported() -> bool {
    cfg!(any(
        target_os = "macos",
        target_os = "linux",
        target_os = "android",
        target_os = "windows",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))
}
fn read_roots(slots: &[Slot], epochs: &Epochs) -> Vec<(Slot, RootState)> {
    slots
        .iter()
        .map(|slot| {
            epochs.probes.fetch_add(1, SeqCst);
            let state = root_state(slot).unwrap_or_else(|error| {
                eprintln!("[local-inputs] probe {}: {error}", slot.logical.display());
                RootState {
                    physical: None,
                    identity: None,
                    link: None,
                    file: None,
                }
            });
            (slot.clone(), state)
        })
        .collect()
}
fn build_watcher(
    home: &Path,
    roots: &[(Slot, RootState)],
    epochs: &Arc<Epochs>,
) -> (Option<Native>, bool) {
    let error_generation = epochs.error_generation.load(SeqCst);
    let handler_epochs = epochs.clone();
    let handler_roots = roots.to_vec();
    let mut watcher = match Native::new(
        move |event| handle_event(&handler_epochs, &handler_roots, event),
        notify::Config::default().with_follow_symlinks(false),
    ) {
        Ok(watcher) if supported() => watcher,
        Ok(_) => {
            eprintln!("[local-inputs] native backend unsupported; using safety polling");
            epochs.degraded.store(ALL, SeqCst);
            return (None, false);
        }
        Err(error) => {
            eprintln!("[local-inputs] native setup: {error}");
            epochs.dirty(ALL, false);
            epochs.degraded.store(ALL, SeqCst);
            return (None, true);
        }
    };
    let (covered, mut degraded, retry) =
        register_paths(home, roots, |path, mode| watcher.watch(path, mode));
    // watch() can fail while restarting FSEvents, invalidating earlier adds.
    if cfg!(target_os = "macos") && retry {
        degraded = ALL;
    }
    epochs.failed.store(false, SeqCst);
    if epochs.error_generation.load(SeqCst) != error_generation {
        epochs.failed.store(true, SeqCst);
        epochs.dirty(ALL, false);
    }
    epochs.paths.store(covered as u64, SeqCst);
    epochs.degraded.store(degraded, SeqCst);
    if covered != 0 {
        epochs.starts.fetch_add(1, SeqCst);
    }
    (Some(watcher), retry || epochs.failed.load(SeqCst))
}
fn register_paths(
    home: &Path,
    roots: &[(Slot, RootState)],
    mut add: impl FnMut(&Path, RecursiveMode) -> notify::Result<()>,
) -> (usize, u8, bool) {
    let mut degraded = 0;
    let mut retry = false;
    let mut covered = HashSet::new();
    for (slot, state) in roots {
        let Some(physical) = &state.physical else {
            degraded |= slot.domains;
            continue;
        };
        // Include ancestor-component aliases as well as a symlink at the leaf.
        let aliased = physical != &slot.logical;
        let broad = aliased
            && std::iter::once(home.to_owned())
                .chain(
                    roots
                        .iter()
                        .filter(|(slot, _)| !slot.recursive)
                        .filter_map(|(slot, _)| slot.logical.parent().map(Path::to_owned)),
                )
                .any(|protected| {
                    std::fs::canonicalize(&protected)
                        .unwrap_or(protected)
                        .starts_with(physical)
                });
        if broad {
            degraded |= slot.domains;
            continue;
        }
        if !physical.try_exists().unwrap_or(false) {
            degraded |= slot.domains;
            retry = true;
            continue;
        }
        if covered.contains(physical) {
            continue;
        }
        let mode = if slot.recursive {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };
        // An absent path is never submitted (FSEvents otherwise returns Ok).
        match add(physical, mode) {
            Ok(()) => {
                covered.insert(physical.clone());
            }
            Err(error) => {
                eprintln!("[local-inputs] watch {}: {error}", physical.display());
                degraded |= slot.domains;
                retry = true;
            }
        }
    }
    if covered.is_empty() {
        degraded = ALL;
    }
    (covered.len(), degraded, retry)
}
fn controller_run(home: PathBuf, epochs: Arc<Epochs>, receiver: mpsc::Receiver<Command>) {
    controller_run_with(home, epochs, receiver, build_watcher)
}
fn controller_run_with<W>(
    home: PathBuf,
    epochs: Arc<Epochs>,
    receiver: mpsc::Receiver<Command>,
    mut build: impl FnMut(&Path, &[(Slot, RootState)], &Arc<Epochs>) -> (Option<W>, bool),
) {
    let mut roots: Vec<(Slot, RootState)> = Vec::new();
    let mut watcher = None;
    let mut retry = false;
    let mut configured_at = Instant::now();
    // A live ticket makes stuck setup/drop visible to the normal shutdown barrier.
    let mut ticket = None;
    while let Ok(command) = receiver.recv() {
        command.started();
        if epochs.error_notice.swap(false, SeqCst) {
            let detail = epochs.error.lock().unwrap().take();
            if epochs.failed.load(SeqCst) {
                retry = true;
                epochs.degraded.store(ALL, SeqCst);
            }
            if let Some(error) = detail {
                eprintln!(
                    "[local-inputs] native event backend: {error}; coverage uses safety recovery"
                );
            } else {
                eprintln!(
                    "[local-inputs] native event backend error; coverage uses safety recovery"
                );
            }
        }
        match command {
            Command::Configure(slots, ack) => {
                if epochs.timed_out.load(SeqCst) {
                    let _ = ack.send(CommandReply::Completed);
                    continue;
                }
                if slots.len() < roots.len() {
                    let _ = ack.send(CommandReply::Completed);
                    continue;
                }
                ticket.get_or_insert_with(|| {
                    crate::shutdown::operations().ticket(
                        crate::shutdown::Kind::Session,
                        "local input native controller",
                    )
                });
                let domains = if cfg!(target_os = "macos") || roots.is_empty() {
                    ALL
                } else {
                    slots
                        .iter()
                        .filter(|slot| !roots.iter().any(|(old, _)| old.logical == slot.logical))
                        .fold(0, |domains, slot| domains | slot.domains)
                };
                epochs.dirty(domains, false);
                roots = read_roots(&slots, &epochs);
                update_routes(&epochs, &roots);
                let (next, failed) = build(&home, &roots, &epochs);
                retry = failed;
                configured_at = Instant::now();
                if next.is_some() {
                    let old = std::mem::replace(&mut watcher, next);
                    drop(old); // New complete set is live before stopping the old stream.
                }
                // Initial reads may have raced the gap before the new stream
                // became live. No captured token may acknowledge that gap.
                epochs.dirty(domains, false);
                let _ = ack.send(CommandReply::Completed);
            }
            Command::Probe(now, ack) => {
                let slots: Vec<_> = roots.iter().map(|(s, _)| s.clone()).collect();
                let next = read_roots(&slots, &epochs);
                let mut rebuild = false;
                for ((slot, old), (_, new)) in roots.iter().zip(&next) {
                    if old != new {
                        epochs.dirty(slot.domains, false);
                    }
                    rebuild |= needs_registration(old, new);
                }
                if (rebuild
                    || (retry
                        && now.saturating_duration_since(configured_at) >= INPUT_SAFETY_INTERVAL))
                    && !epochs.timed_out.load(SeqCst)
                {
                    if cfg!(target_os = "macos") {
                        epochs.dirty(ALL, false);
                    }
                    let (next_watcher, failed) = build(&home, &next, &epochs);
                    retry = failed;
                    configured_at = Instant::now();
                    if next_watcher.is_some() {
                        let old = std::mem::replace(&mut watcher, next_watcher);
                        drop(old);
                    }
                }
                if roots
                    .iter()
                    .zip(&next)
                    .any(|((_, old), (_, new))| old.physical != new.physical)
                {
                    update_routes(&epochs, &next);
                }
                roots = next;
                let _ = ack.send(CommandReply::Completed);
            }
            Command::Stop(ack) => {
                drop(watcher.take());
                let _ = ack.send(CommandReply::Completed);
                break;
            }
        }
    }
    drop(watcher);
    drop(ticket);
}

#[cfg(test)]
#[path = "find_watch_tests.rs"]
mod tests;
