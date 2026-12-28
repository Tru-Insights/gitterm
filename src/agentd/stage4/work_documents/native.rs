use std::{
    collections::{HashMap, HashSet},
    fs,
    os::unix::fs::MetadataExt,
    panic::{catch_unwind, AssertUnwindSafe},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use gitterm_core::work::documents::{live::Root, visible_name, MAX_DEPTH};
use notify::{
    event::{Flag, ModifyKind},
    Event, EventKind, FsEventWatcher, RecursiveMode, Watcher,
};

use crate::agentd::vnode_watch::{self, Wake};

pub(super) type RootMap = HashMap<PathBuf, Vec<Root>>;
pub(super) type WrittenPaths = Mutex<Arc<HashMap<PathBuf, Vec<PathBuf>>>>;

#[derive(Default)]
pub(super) struct Pending {
    pub(super) dirty: HashSet<Root>,
    pub(super) written: HashSet<PathBuf>,
    pub(super) failure: Option<String>,
}

fn file_or_directory(event: &Event, root: &Root, relative: &Path) -> bool {
    use notify::event::{CreateKind, RemoveKind};

    let mut depth = 0;
    for component in relative.iter() {
        if !component.to_str().is_some_and(visible_name) {
            return false;
        }
        depth += 1;
    }
    if depth > MAX_DEPTH {
        return false;
    }
    if event.attrs.flag() == Some(Flag::Rescan) {
        return true;
    }
    let name = relative.file_name().and_then(|name| name.to_str());
    match event.kind {
        EventKind::Modify(ModifyKind::Name(_))
        | EventKind::Create(CreateKind::Folder)
        | EventKind::Remove(RemoveKind::Folder) => true,
        EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(_) => {
            name.is_some_and(|name| root.matches_file(name))
        }
        _ => false,
    }
}

pub(super) struct Stream(Option<FsEventWatcher>);

impl Stream {
    pub(super) fn start(
        roots: Arc<RootMap>,
        written: Arc<WrittenPaths>,
        pending: Arc<Mutex<Pending>>,
        wake: Wake,
    ) -> Result<(Self, Option<String>), String> {
        if roots.is_empty() {
            return Ok((Self(None), None));
        }
        let handler_roots = roots.clone();
        let watcher = FsEventWatcher::new(
            move |event: notify::Result<Event>| {
                let result = catch_unwind(AssertUnwindSafe(|| match event {
                    Ok(event) => {
                        let written = written
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .clone();
                        apply_event(&event, &handler_roots, &written, &pending, &wake);
                    }
                    Err(error) => failed(&pending, &wake, format!("Work document stream: {error}")),
                }));
                if result.is_err() {
                    failed(
                        &pending,
                        &wake,
                        "Work document event handler panicked".into(),
                    );
                }
            },
            notify::Config::default().with_follow_symlinks(false),
        )
        .map_err(|error| format!("Create Work document stream: {error}"))?;
        let mut stream = Self(Some(watcher));
        let mut paths = stream.0.as_mut().expect("new Work stream").paths_mut();
        let mut error = None;
        for path in roots.keys() {
            if let Err(cause) = paths.add(path, RecursiveMode::Recursive) {
                error.get_or_insert_with(|| {
                    format!("Watch Work documents in {}: {cause}", path.display())
                });
            }
        }
        paths
            .commit()
            .map_err(|error| format!("Start Work document stream: {error}"))?;
        Ok((stream, error))
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if catch_unwind(AssertUnwindSafe(|| drop(self.0.take()))).is_err() {
            eprintln!("[work-documents] stopping FSEvents panicked");
        }
    }
}

fn apply_event(
    event: &Event,
    roots: &RootMap,
    written: &HashMap<PathBuf, Vec<PathBuf>>,
    pending: &Mutex<Pending>,
    wake: &Wake,
) {
    use notify::event::{CreateKind, RemoveKind};

    let mut matched = Vec::new();
    let mut authored = Vec::new();
    let rescan = event.attrs.flag() == Some(Flag::Rescan);
    let affects_descendants = rescan
        || matches!(
            event.kind,
            EventKind::Modify(ModifyKind::Name(_))
                | EventKind::Create(CreateKind::Folder)
                | EventKind::Remove(RemoveKind::Folder)
        );
    for path in &event.paths {
        if affects_descendants {
            authored.extend(
                written
                    .iter()
                    .filter(|(file, _)| file.starts_with(path))
                    .flat_map(|(_, aliases)| aliases),
            );
        } else if matches!(
            event.kind,
            EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(_)
        ) {
            authored.extend(written.get(path).into_iter().flatten());
        }
        for prefix in path.ancestors() {
            if let Some(logical) = roots.get(prefix) {
                let relative = path.strip_prefix(prefix).expect("ancestor");
                matched.extend(
                    logical
                        .iter()
                        .filter(|root| file_or_directory(event, root, relative)),
                );
            }
        }
        if rescan {
            // FSEvents can report a loss on an ancestor of a watched root.
            matched.extend(
                roots
                    .iter()
                    .filter(|(root, _)| root.starts_with(path))
                    .flat_map(|(_, roots)| roots),
            );
        }
    }
    if rescan && event.paths.is_empty() {
        matched.extend(roots.values().flatten());
        authored.extend(written.values().flatten());
    }
    if !matched.is_empty() || !authored.is_empty() {
        let mut pending = pending.lock().unwrap_or_else(|error| error.into_inner());
        let already_woken =
            !pending.dirty.is_empty() || !pending.written.is_empty() || pending.failure.is_some();
        pending.dirty.extend(matched.into_iter().cloned());
        pending.written.extend(authored.into_iter().cloned());
        if !already_woken {
            let _ = wake.signal();
        }
    }
}

fn failed(pending: &Mutex<Pending>, wake: &Wake, error: String) {
    pending
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .failure = Some(error);
    let _ = wake.signal();
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Identity {
    device: u64,
    inode: u64,
    canonical: PathBuf,
}

fn identity(path: &Path) -> Option<Identity> {
    let canonical = path.canonicalize().ok()?;
    let info = fs::metadata(&canonical).ok()?;
    Some(Identity {
        device: info.dev(),
        inode: info.ino(),
        canonical,
    })
}

#[derive(Default)]
pub(super) struct Direct {
    bindings: HashMap<PathBuf, HashSet<Target>>,
    parents: HashMap<Target, PathBuf>,
    identities: HashMap<Target, Option<Identity>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum Target {
    Root(Root),
    Written(PathBuf),
}

impl Target {
    fn path(&self) -> &Path {
        match self {
            Self::Root(root) => &root.path,
            Self::Written(path) => path,
        }
    }
}

impl Direct {
    #[cfg(test)]
    pub(super) fn paths(&self) -> usize {
        self.bindings.len()
    }

    pub(super) fn configure(
        &mut self,
        watch: &mut vnode_watch::Watch,
        roots: &[Root],
        outside: impl IntoIterator<Item = PathBuf>,
    ) -> Vec<String> {
        let mut next: HashMap<PathBuf, HashSet<Target>> = HashMap::new();
        let mut identities = HashMap::new();
        for target in roots
            .iter()
            .cloned()
            .map(Target::Root)
            .chain(outside.into_iter().map(Target::Written))
        {
            let path = target.path();
            let id = identity(path);
            let watched = match target {
                Target::Written(_) if id.is_some() => Some(path),
                _ => path.ancestors().skip(1).find(|parent| parent.is_dir()),
            };
            if let Some(watched) = watched {
                next.entry(watched.to_owned())
                    .or_default()
                    .insert(target.clone());
            }
            identities.insert(target, id);
        }
        for obsolete in self
            .bindings
            .keys()
            .filter(|path| !next.contains_key(*path))
        {
            watch.remove(obsolete);
        }
        let mut errors = Vec::new();
        next.retain(|path, targets| {
            let file = targets
                .iter()
                .any(|target| matches!(target, Target::Written(p) if p == path));
            let flags = if file {
                libc::NOTE_WRITE | libc::NOTE_ATTRIB | libc::NOTE_EXTEND | libc::NOTE_LINK
            } else {
                libc::NOTE_WRITE
            };
            if let Err(error) = watch.add(path, flags) {
                errors.push(format!("Watch Work entries in {}: {error}", path.display()));
                return false;
            }
            true
        });
        self.bindings = next;
        self.parents = self
            .bindings
            .iter()
            .flat_map(|(path, targets)| {
                targets.iter().cloned().map(|target| (target, path.clone()))
            })
            .collect();
        self.identities = identities;
        errors
    }

    pub(super) fn rebind_written(
        &mut self,
        watch: &mut vnode_watch::Watch,
        path: &Path,
    ) -> Result<(), String> {
        let target = Target::Written(path.to_owned());
        let id = identity(path);
        let next = if id.is_some() {
            Some(path)
        } else {
            path.ancestors().skip(1).find(|parent| parent.is_dir())
        };
        if self.parents.get(&target).map(PathBuf::as_path) != next {
            if let Some(old) = self.parents.remove(&target) {
                let aliases = self.bindings.get_mut(&old).expect("registered Work watch");
                aliases.remove(&target);
                if aliases.is_empty() {
                    self.bindings.remove(&old);
                    watch.remove(&old);
                }
            }
        }
        self.identities.insert(target.clone(), id);
        if let Some(next) = next {
            let flags = if next == path {
                libc::NOTE_WRITE | libc::NOTE_ATTRIB | libc::NOTE_EXTEND | libc::NOTE_LINK
            } else {
                libc::NOTE_WRITE
            };
            watch
                .add(next, flags)
                .map_err(|error| format!("Watch Work entry in {}: {error}", next.display()))?;
            if self.parents.get(&target).map(PathBuf::as_path) != Some(next) {
                self.bindings
                    .entry(next.to_owned())
                    .or_default()
                    .insert(target.clone());
                self.parents.insert(target, next.to_owned());
            }
        }
        Ok(())
    }

    /// A directory write matters only if an exact watched child has changed
    /// identity. Ordinary builds below checkout paths do no document work.
    pub(super) fn changes(
        &mut self,
        watch: &mut vnode_watch::Watch,
        events: Vec<(PathBuf, u32)>,
    ) -> HashSet<Target> {
        let mut changed = HashSet::new();
        for (path, flags) in events {
            let Some(targets) = self.bindings.get(&path) else {
                continue;
            };
            if flags & vnode_watch::MOVED != 0 {
                watch.remove(&path);
            }
            for target in targets {
                let is_file = matches!(target, Target::Written(p) if p == &path);
                let current = identity(target.path());
                if is_file || self.identities.get(target) != Some(&current) {
                    changed.insert(target.clone());
                }
                if flags & vnode_watch::MOVED != 0 {
                    // A watched parent can move before the child exists.
                    // The caller must find its new nearest existing parent.
                    changed.insert(target.clone());
                }
            }
        }
        changed
    }
}

pub(super) fn inside_root(path: &Path, roots: &RootMap) -> Option<PathBuf> {
    let canonical = path.canonicalize().ok().or_else(|| {
        let parent = path.parent()?.canonicalize().ok()?;
        Some(parent.join(path.file_name()?))
    })?;
    canonical
        .ancestors()
        .any(|candidate| roots.contains_key(candidate))
        .then_some(canonical)
}

pub(super) const COALESCE: Duration = Duration::from_secs(1);

pub(super) fn next_due(last: Option<Instant>, now: Instant) -> Instant {
    last.map_or(now, |last| (last + COALESCE).max(now))
}

#[cfg(test)]
#[test]
fn work_documents_rescan_marks_every_logical_root_once() {
    let physical = PathBuf::from("/fixture/shared/docs");
    let roots = ["/fixture/main/docs", "/fixture/worktree/docs"].map(|path| Root {
        path: path.into(),
        well_known_only: true,
    });
    let mapping = HashMap::from([(physical.clone(), roots.to_vec())]);
    let pending = Mutex::new(Pending::default());
    let (_watch, wake) = vnode_watch::Watch::new().unwrap();
    let authored = PathBuf::from("/fixture/main/docs/unlisted.md");
    let written = HashMap::from([(physical.join("unlisted.md"), vec![authored.clone()])]);
    let event = Event::new(EventKind::Other)
        .add_path(physical)
        .set_flag(Flag::Rescan);
    apply_event(&event, &mapping, &written, &pending, &wake);
    let pending = pending.into_inner().unwrap();
    assert_eq!(pending.dirty, HashSet::from(roots));
    assert_eq!(pending.written, HashSet::from([authored]));
}
