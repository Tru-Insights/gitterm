//! The native Work document worker owns its watchers and filesystem reads.
#[path = "native.rs"]
mod native;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use gitterm_core::work::documents::{
    live::{LiveScan, Root},
    GitDiscovery, ScanRequest,
};
use tokio::sync::watch;

use super::View;
use crate::agentd::vnode_watch;
use native::{Direct, Pending, RootMap, Stream, Target, WrittenPaths};

#[derive(Default)]
pub(super) struct Inputs {
    pub(super) request: Option<ScanRequest>,
    pub(super) notice: Option<String>,
    pub(super) clear: bool,
    pub(super) running: BTreeMap<PathBuf, usize>,
}

struct Commands {
    inputs: Option<Inputs>,
    refresh: bool,
    stopped: bool,
}

pub(super) struct Feed {
    wake: vnode_watch::Wake,
    commands: Arc<Mutex<Commands>>,
    updates: watch::Receiver<Option<Arc<View>>>,
    #[cfg(test)]
    instrumentation: Arc<Instrumentation>,
    #[cfg(test)]
    pending: Arc<Mutex<Pending>>,
}

impl Feed {
    pub(super) fn open(
        inputs: Option<Inputs>,
        git: impl GitDiscovery + Send + 'static,
    ) -> io::Result<Self> {
        let (watch, wake) = vnode_watch::Watch::new()?;
        let commands = Arc::new(Mutex::new(Commands {
            inputs,
            refresh: false,
            stopped: false,
        }));
        let (publish, updates) = watch::channel(None);
        let pending = Arc::new(Mutex::new(Pending::default()));
        #[cfg(test)]
        let instrumentation = Arc::new(Instrumentation::default());
        let state = State {
            #[cfg(test)]
            instrumentation: instrumentation.clone(),
            scan: LiveScan::default(),
            native: None,
            roots: Arc::default(),
            authored: Arc::default(),
            direct: Direct::default(),
            pending: pending.clone(),
            wake: wake.clone(),
            commands: commands.clone(),
            dirty: HashMap::new(),
            last: HashMap::new(),
            written_dirty: HashSet::new(),
            running: Arc::default(),
            json: Arc::default(),
            input_notice: None,
            watcher_error: None,
            direct_error: None,
            retry: None,
            backoff: Duration::from_secs(1),
        };
        std::thread::Builder::new()
            .name("work-documents".into())
            .spawn({
                #[cfg(test)]
                let instrumentation = instrumentation.clone();
                move || {
                    if let Err(error) = state.run(watch, git, &publish) {
                        let notice = format!("Watch Work documents: {error}");
                        publish.send_modify(|previous| {
                            let mut row = previous
                                .as_ref()
                                .map(|row| (**row).clone())
                                .unwrap_or_default();
                            row.notice = Some(notice);
                            *previous = Some(Arc::new(row));
                        });
                    }
                    #[cfg(test)]
                    {
                        instrumentation.live_streams.store(0, Ordering::Release);
                        instrumentation.direct_paths.store(0, Ordering::Release);
                        instrumentation.stopped.store(true, Ordering::Release);
                    }
                }
            })?;
        Ok(Self {
            wake,
            commands,
            updates,
            #[cfg(test)]
            instrumentation,
            #[cfg(test)]
            pending,
        })
    }

    pub(super) fn updates(&self) -> watch::Receiver<Option<Arc<View>>> {
        self.updates.clone()
    }

    pub(super) fn configure(&self, mut inputs: Inputs) {
        let mut commands = self.commands.lock().unwrap();
        if let Some(previous) = commands.inputs.take() {
            if inputs.request.is_none() && !inputs.clear {
                inputs.request = previous.request;
                inputs.clear = previous.clear;
            }
        }
        commands.inputs = Some(inputs);
        drop(commands);
        self.signal();
    }

    pub(super) fn refresh(&self) {
        self.commands.lock().unwrap().refresh = true;
        self.signal();
    }

    #[cfg(test)]
    fn test_stream_failure(&self, message: &str) {
        self.pending.lock().unwrap().failure = Some(message.into());
        self.signal();
    }

    fn signal(&self) {
        if let Err(error) = self.wake.signal() {
            eprintln!("[work-documents] wake: {error}");
        }
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.commands.lock().unwrap().stopped = true;
        self.signal();
    }
}

#[cfg(test)]
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[cfg(test)]
#[derive(Default)]
struct Instrumentation {
    stopped: AtomicBool,
    walks: AtomicUsize,
    opens: AtomicUsize,
    physical_roots: AtomicUsize,
    direct_paths: AtomicUsize,
    stream_starts: AtomicUsize,
    live_streams: AtomicUsize,
}

struct State {
    #[cfg(test)]
    instrumentation: Arc<Instrumentation>,
    scan: LiveScan,
    native: Option<Stream>,
    roots: Arc<RootMap>,
    authored: Arc<WrittenPaths>,
    direct: Direct,
    pending: Arc<Mutex<Pending>>,
    wake: vnode_watch::Wake,
    commands: Arc<Mutex<Commands>>,
    dirty: HashMap<Root, Instant>,
    last: HashMap<Root, Instant>,
    written_dirty: HashSet<PathBuf>,
    running: Arc<BTreeMap<PathBuf, usize>>,
    json: Arc<[u8]>,
    input_notice: Option<String>,
    watcher_error: Option<String>,
    direct_error: Option<String>,
    retry: Option<Instant>,
    backoff: Duration,
}

impl State {
    fn run(
        mut self,
        mut watch: vnode_watch::Watch,
        mut git: impl GitDiscovery,
        publish: &watch::Sender<Option<Arc<View>>>,
    ) -> Result<(), String> {
        let mut changes = Vec::new();
        loop {
            let (inputs, refresh) = {
                let mut commands = self.commands.lock().unwrap();
                if commands.stopped {
                    return Ok(());
                }
                (
                    commands.inputs.take(),
                    std::mem::take(&mut commands.refresh),
                )
            };
            let mut publish_needed = refresh || inputs.is_some();
            let mut documents_changed = false;
            if let Some(inputs) = inputs {
                self.input_notice = inputs.notice;
                if *self.running != inputs.running {
                    self.running = Arc::new(inputs.running);
                }
                if inputs.clear {
                    documents_changed = true;
                    self.scan = LiveScan::default();
                    self.dirty.clear();
                    self.last.clear();
                    self.written_dirty.clear();
                    self.bind(&mut watch, true);
                } else if let Some(request) = inputs.request {
                    documents_changed = true;
                    self.configure(&request, &mut git);
                    self.bind(&mut watch, true);
                }
            }
            let direct = self
                .direct
                .changes(&mut watch, std::mem::take(&mut changes));
            if !direct.is_empty() {
                let mut rebind_roots = false;
                for change in direct {
                    match change {
                        Target::Root(root) => {
                            self.mark_dirty(root);
                            rebind_roots = true;
                        }
                        Target::Written(path) => {
                            if let Err(error) = self.direct.rebind_written(&mut watch, &path) {
                                self.direct_error = Some(error);
                            }
                            self.written_dirty.insert(path);
                        }
                    }
                }
                if rebind_roots {
                    self.bind(&mut watch, false);
                }
                publish_needed = true;
            }
            if refresh {
                self.mark_all();
                self.written_dirty
                    .extend(self.scan.written().iter().cloned());
                self.bind(&mut watch, true);
            }
            let pending = std::mem::take(
                &mut *self
                    .pending
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()),
            );
            for root in pending.dirty {
                self.mark_dirty(root);
            }
            self.written_dirty.extend(pending.written);
            if let Some(error) = pending.failure {
                if self.watcher_error.is_none() {
                    self.mark_all();
                }
                self.failed(error);
                publish_needed = true;
            }
            if self.retry.is_some_and(|due| due <= Instant::now()) {
                self.bind(&mut watch, true);
                publish_needed = true;
            }
            let now = Instant::now();
            let ready: Vec<_> = self
                .dirty
                .iter()
                .filter(|(_, due)| **due <= now)
                .map(|(root, _)| root.clone())
                .collect();
            #[cfg(test)]
            let walks = ready.len();
            for root in ready {
                self.dirty.remove(&root);
                if self.scan.roots().contains(&root) {
                    self.last.insert(root.clone(), Instant::now());
                    self.scan.walk(&root);
                    documents_changed = true;
                }
            }
            for path in self.written_dirty.drain() {
                self.scan.refresh_written(&path);
                documents_changed = true;
            }
            if documents_changed {
                let result = self.scan.assemble(&mut git);
                #[cfg(test)]
                self.instrumentation
                    .opens
                    .store(self.scan.opened_files(), Ordering::Release);
                let json = serde_json::to_vec(&result)
                    .map_err(|error| format!("Encode Work documents: {error}"))?;
                if self.json.as_ref() != json.as_slice() {
                    self.json = json.into();
                }
            }
            #[cfg(test)]
            self.instrumentation
                .walks
                .fetch_add(walks, Ordering::Release);
            if publish_needed || documents_changed {
                self.publish(publish);
            }
            let due = self.dirty.values().copied().chain(self.retry).min();
            changes = watch
                .next_with_timeout(due.map(|due| due.saturating_duration_since(Instant::now())))
                .map_err(|error| error.to_string())?
                .changed;
        }
    }

    fn configure(&mut self, request: &ScanRequest, git: &mut dyn GitDiscovery) {
        let prior: HashSet<_> = self.scan.roots().iter().cloned().collect();
        let written: HashSet<_> = self.scan.written().iter().cloned().collect();
        self.scan.configure(request, git);
        let current: HashSet<_> = self.scan.roots().iter().cloned().collect();
        self.last.retain(|root, _| current.contains(root));
        self.dirty.retain(|root, _| current.contains(root));
        for root in current.difference(&prior) {
            self.mark_dirty(root.clone());
        }
        self.written_dirty.extend(
            self.scan
                .written()
                .iter()
                .filter(|path| !written.contains(*path))
                .cloned(),
        );
    }

    fn bind(&mut self, watch: &mut vnode_watch::Watch, replace: bool) {
        let mut roots = RootMap::new();
        for root in self.scan.roots() {
            if let Some(path) = root.path.canonicalize().ok().filter(|path| path.is_dir()) {
                roots.entry(path).or_default().push(root.clone());
            }
        }
        let mut outside = Vec::new();
        let mut distinct = HashSet::new();
        let mut authored: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
        for path in self.scan.written() {
            if let Some(canonical) = native::inside_root(path, &roots) {
                authored.entry(canonical).or_default().push(path.clone());
            } else if outside.len() < gitterm_core::work::documents::MAX_FILES
                && distinct.insert(path)
            {
                outside.push(path.clone());
            }
        }
        {
            let mut current = self
                .authored
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if **current != authored {
                self.written_dirty.extend(
                    authored
                        .iter()
                        .filter(|(path, aliases)| current.get(*path) != Some(*aliases))
                        .flat_map(|(_, aliases)| aliases.iter().cloned()),
                );
                *current = Arc::new(authored);
            }
        }
        let roots_changed = *self.roots != roots;
        if roots_changed || (replace && self.watcher_error.is_some()) {
            let had_roots = !self.roots.is_empty();
            let changed: HashSet<_> = roots
                .iter()
                .chain(self.roots.iter())
                .filter(|(path, _)| roots.get(*path) != self.roots.get(*path))
                .flat_map(|(_, roots)| roots.iter().cloned())
                .collect();
            for root in changed {
                self.mark_dirty(root);
            }
            let roots = Arc::new(roots);
            match Stream::start(
                roots.clone(),
                self.authored.clone(),
                self.pending.clone(),
                self.wake.clone(),
            ) {
                Ok((new, error)) => {
                    let old = self.native.replace(new);
                    self.roots = roots;
                    #[cfg(test)]
                    {
                        let roots = self.roots.len();
                        self.instrumentation
                            .physical_roots
                            .store(roots, Ordering::Release);
                        self.instrumentation
                            .stream_starts
                            .fetch_add(usize::from(roots > 0), Ordering::Release);
                        self.instrumentation
                            .live_streams
                            .store(usize::from(roots > 0), Ordering::Release);
                    }
                    drop(old);
                    if roots_changed && had_roots {
                        // The retired stream may still have undelivered events.
                        self.mark_all();
                    }
                    if let Some(error) = error {
                        self.failed(error);
                    } else {
                        if self.watcher_error.take().is_some() {
                            self.mark_all();
                        }
                        self.retry = None;
                        self.backoff = Duration::from_secs(1);
                    }
                }
                Err(error) => self.failed(error),
            }
        }
        let errors = self.direct.configure(watch, self.scan.roots(), outside);
        self.direct_error = errors.into_iter().next();
        #[cfg(test)]
        self.instrumentation
            .direct_paths
            .store(self.direct.paths(), Ordering::Release);
    }

    fn mark_dirty(&mut self, root: Root) {
        let due = native::next_due(self.last.get(&root).copied(), Instant::now());
        self.dirty.entry(root).or_insert(due);
    }

    fn mark_all(&mut self) {
        for root in self.scan.roots().to_vec() {
            self.mark_dirty(root);
        }
    }

    fn failed(&mut self, error: String) {
        self.watcher_error = Some(error);
        self.retry = Some(Instant::now() + self.backoff);
        self.backoff = (self.backoff * 2).min(Duration::from_secs(30));
    }

    fn publish(&self, publish: &watch::Sender<Option<Arc<View>>>) {
        let row = View {
            json: self.json.clone(),
            running: self.running.clone(),
            notice: self
                .input_notice
                .clone()
                .or_else(|| self.watcher_error.clone())
                .or_else(|| self.direct_error.clone()),
        };
        publish.send_if_modified(|previous| {
            if previous.as_deref() == Some(&row) {
                return false;
            }
            *previous = Some(Arc::new(row));
            true
        });
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
