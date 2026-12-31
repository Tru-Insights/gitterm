//! Publish the canonical keys used by the desktop's repo settings and Run controls.
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs, io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
};

use tokio::sync::mpsc;

use super::Snapshot;
use crate::agentd::{
    protocol::v6::{CatalogRepoKey, CatalogRepoKeys},
    vnode_watch::{self, Watch},
};

pub(super) type Frames = mpsc::Receiver<io::Result<CatalogRepoKeys>>;

#[cfg(test)]
struct PausedResolution {
    path: PathBuf,
    entered: tokio::sync::oneshot::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
static PAUSED_RESOLUTION: Mutex<Option<PausedResolution>> = Mutex::new(None);

#[cfg(test)]
pub(super) fn pause_resolution(
    path: PathBuf,
) -> (
    std::sync::mpsc::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
) {
    let (entered, started) = tokio::sync::oneshot::channel();
    let (permit, release) = std::sync::mpsc::channel();
    assert!(PAUSED_RESOLUTION
        .lock()
        .unwrap()
        .replace(PausedResolution {
            path,
            entered,
            release
        })
        .is_none());
    (permit, started)
}

pub(super) struct Feed {
    input: Arc<Mutex<Input>>,
    wake: vnode_watch::Wake,
}

#[derive(Default)]
struct Input {
    snapshot: Option<Arc<Snapshot>>,
    closed: bool,
}

impl Feed {
    pub(super) fn open(initial: Arc<Snapshot>) -> io::Result<(Self, Frames)> {
        let (watch, wake) = Watch::new()?;
        let input = Arc::new(Mutex::new(Input::default()));
        let pending = input.clone();
        let (send, receive) = mpsc::channel(4);
        std::thread::Builder::new()
            .name("catalog-repo-keys".into())
            .spawn(move || {
                if let Err(error) = run(watch, &initial, &pending, &send) {
                    let _ = send.blocking_send(Err(error));
                }
            })?;
        Ok((Self { wake, input }, receive))
    }

    pub(super) fn catalog(&self, snapshot: Arc<Snapshot>) -> io::Result<()> {
        self.input.lock().unwrap().snapshot = Some(snapshot);
        self.wake.signal()
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.input.lock().unwrap().closed = true;
        let _ = self.wake.signal();
    }
}

fn run(
    mut watch: Watch,
    initial: &Snapshot,
    input: &Mutex<Input>,
    send: &mpsc::Sender<io::Result<CatalogRepoKeys>>,
) -> io::Result<()> {
    let mut aliases = Aliases::default();
    let mut revision = initial.revision;
    let mut replace = true;
    let mut rows = aliases.set(initial, &mut watch)?;
    loop {
        if (replace || !rows.is_empty())
            && send
                .blocking_send(Ok(CatalogRepoKeys {
                    revision,
                    replace,
                    rows,
                    error: None,
                }))
                .is_err()
        {
            return Ok(());
        }
        replace = false;
        let events = watch.next()?;
        if send.is_closed() {
            return Ok(());
        }
        rows = Vec::new();
        if events.wake {
            let snapshot = {
                let mut pending = input.lock().unwrap();
                if pending.closed {
                    return Ok(());
                }
                pending.snapshot.take()
            };
            if let Some(snapshot) = snapshot {
                revision = snapshot.revision;
                rows.extend(aliases.set(&snapshot, &mut watch)?);
            }
        }
        rows.extend(aliases.changed(events.changed, &mut watch)?);
    }
}

#[derive(Default)]
struct Aliases {
    paths: HashMap<String, Resolved>,
    by_parent: HashMap<PathBuf, HashSet<String>>,
}

#[derive(PartialEq, Eq)]
struct Resolved {
    key: PathBuf,
    entries: HashMap<PathBuf, Option<(u64, u64)>>,
}

fn identity(path: &Path) -> Option<(u64, u64)> {
    fs::symlink_metadata(path)
        .ok()
        .map(|metadata| (metadata.dev(), metadata.ino()))
}

fn entries(path: &Path) -> HashMap<PathBuf, Option<(u64, u64)>> {
    let mut result = HashMap::new();
    let mut parent = if path.is_absolute() {
        PathBuf::from("/")
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd
    } else {
        return result;
    };
    let mut remaining: VecDeque<_> = path
        .components()
        .map(|part| part.as_os_str().to_owned())
        .collect();
    let mut links = 0;
    while let Some(component) = remaining.pop_front() {
        let component_path = Path::new(&component);
        match component_path.components().next() {
            Some(Component::RootDir) => parent = PathBuf::from("/"),
            Some(Component::ParentDir) => {
                parent.pop();
            }
            Some(Component::Normal(_)) => {
                let entry = parent.join(&component);
                let metadata = fs::symlink_metadata(&entry).ok();
                result.insert(
                    entry.clone(),
                    metadata.as_ref().map(|info| (info.dev(), info.ino())),
                );
                match metadata {
                    Some(info) if info.is_dir() => parent = entry,
                    Some(info) if info.is_symlink() && links < 40 => {
                        links += 1;
                        let Ok(target) = fs::read_link(&entry) else {
                            break;
                        };
                        for part in target.components().rev() {
                            remaining.push_front(part.as_os_str().to_owned());
                        }
                    }
                    _ => break,
                }
            }
            _ => {}
        }
    }
    result
}

impl Aliases {
    fn set(&mut self, snapshot: &Snapshot, watch: &mut Watch) -> io::Result<Vec<CatalogRepoKey>> {
        let workspaces = snapshot.phone_rows.as_ref().map_err(|error| {
            io::Error::other(super::rpc::status(error.clone()).message().to_owned())
        })?;
        let repos = snapshot
            .document
            .get("repos")
            .map(|rows| {
                serde_json::from_value::<Vec<gitterm_core::workspace_config::RepoConfig>>(
                    rows.clone(),
                )
            })
            .transpose()?
            .unwrap_or_default();
        let local = |location: &Option<gitterm_core::remote::config::WorkspaceLocationConfig>| {
            matches!(
                location,
                None | Some(gitterm_core::remote::config::WorkspaceLocationConfig::Local { .. })
            )
        };
        let desired: HashSet<_> = repos
            .iter()
            .filter(|row| local(&row.location))
            .map(|row| row.dir.as_str())
            .chain(
                workspaces
                    .iter()
                    .filter(|row| !row.is_legacy_remote() && local(&row.location))
                    .flat_map(|row| {
                        [row.dir.as_str(), row.home_dir()]
                            .into_iter()
                            .chain(row.repos.iter().map(String::as_str))
                    }),
            )
            .collect();
        let removed: Vec<_> = self
            .paths
            .keys()
            .filter(|path| !desired.contains(path.as_str()))
            .cloned()
            .collect();
        let mut rows = Vec::new();
        for path in removed {
            self.unbind(&path, watch);
            rows.push(CatalogRepoKey {
                configured_path: path,
                canonical_path: None,
            });
        }
        for path in desired {
            if !self.paths.contains_key(path) {
                if let Some(row) = self.resolve(path, watch)? {
                    rows.push(row);
                }
            }
        }
        Ok(rows)
    }

    fn unbind(&mut self, path: &str, watch: &mut Watch) -> Option<Resolved> {
        let previous = self.paths.remove(path)?;
        for parent in previous.entries.keys().filter_map(|entry| entry.parent()) {
            let Some(users) = self.by_parent.get_mut(parent) else {
                continue;
            };
            users.remove(path);
            if users.is_empty() {
                self.by_parent.remove(parent);
                watch.remove(parent);
            }
        }
        Some(previous)
    }

    fn resolve(&mut self, path: &str, watch: &mut Watch) -> io::Result<Option<CatalogRepoKey>> {
        #[cfg(test)]
        {
            let pause = {
                let mut current = PAUSED_RESOLUTION.lock().unwrap();
                if current
                    .as_ref()
                    .is_some_and(|pause| pause.path == Path::new(path))
                {
                    current.take()
                } else {
                    None
                }
            };
            if let Some(pause) = pause {
                let _ = pause.entered.send(());
                let _ = pause.release.recv();
            }
        }
        let previous = self.unbind(path, watch);
        for _ in 0..4 {
            let deps = entries(Path::new(path));
            let mut bound = Vec::new();
            let mut raced = false;
            for parent in deps.keys().filter_map(|entry| entry.parent()) {
                match watch.add(parent, libc::NOTE_WRITE) {
                    Ok(()) => bound.push(parent),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        raced = true;
                        break;
                    }
                    Err(error) => return Err(error),
                }
            }
            let key = super::repo_join::canonical(path);
            if raced || deps.iter().any(|(entry, prior)| identity(entry) != *prior) {
                for parent in bound {
                    if !self.by_parent.contains_key(parent) {
                        watch.remove(parent);
                    }
                }
                continue;
            }
            for parent in bound {
                self.by_parent
                    .entry(parent.to_owned())
                    .or_default()
                    .insert(path.to_owned());
            }
            let changed = previous.as_ref().is_none_or(|before| before.key != key);
            let row = changed.then(|| CatalogRepoKey {
                configured_path: path.to_owned(),
                canonical_path: Some(key.as_os_str().as_bytes().to_vec()),
            });
            self.paths
                .insert(path.to_owned(), Resolved { key, entries: deps });
            return Ok(row);
        }
        Err(io::Error::other(
            "repo alias changed while binding its directory watcher",
        ))
    }

    fn changed(
        &mut self,
        events: Vec<(PathBuf, u32)>,
        watch: &mut Watch,
    ) -> io::Result<Vec<CatalogRepoKey>> {
        let mut affected = HashSet::new();
        let mut observed = HashMap::new();
        for (parent, flags) in events {
            let Some(users) = self.by_parent.get(&parent) else {
                continue;
            };
            let moved = flags & vnode_watch::MOVED != 0;
            if moved {
                watch.remove(&parent);
            }
            affected.extend(
                users
                    .iter()
                    .filter(|&path| {
                        moved
                            || self.paths[path]
                                .entries
                                .iter()
                                .filter(|(entry, _)| entry.parent() == Some(parent.as_path()))
                                .any(|(entry, prior)| {
                                    observed
                                        .entry(entry.clone())
                                        .or_insert_with(|| identity(entry))
                                        != prior
                                })
                    })
                    .cloned(),
            );
        }
        let mut rows = Vec::new();
        for path in affected {
            if let Some(row) = self.resolve(&path, watch)? {
                rows.push(row);
            }
        }
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[tokio::test]
    async fn repo_keys_include_the_distinct_dir_and_home_of_a_parked_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let checkout = root.join("checkout");
        let alias = root.join("alias");
        let home = root.join("home");
        fs::create_dir(&checkout).unwrap();
        fs::create_dir(&home).unwrap();
        symlink(&checkout, &alias).unwrap();
        let document = serde_json::json!({"active_workspace":0, "workspaces":[{
            "workspace_uid":"00000000-0000-4000-8000-000000000001",
            "name":"Parked", "abbrev":"P", "color":"blue", "active":false,
            "parked":{"note":"waiting", "parked_at":"2026-12-01T00:00:00Z"},
            "dir":alias, "home":home, "repos":[home], "tabs":[]
        }]})
        .as_object()
        .unwrap()
        .clone();
        super::super::initialize(&root, super::super::tests::activation(&root), document).unwrap();
        let writer = super::super::CatalogWriter::start(root.clone())
            .await
            .unwrap();
        let snapshot = writer.snapshot().unwrap();
        let (mut watch, _) = Watch::new().unwrap();
        let rows = Aliases::default().set(&snapshot, &mut watch).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows
            .iter()
            .any(|row| row.configured_path == alias.to_str().unwrap()
                && row.canonical_path.as_deref() == Some(checkout.as_os_str().as_bytes())));
        assert!(rows
            .iter()
            .any(|row| row.configured_path == home.to_str().unwrap()));
    }

    #[test]
    fn repo_keys_follow_symlink_components_and_a_missing_target() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first");
        let second = root.path().join("second");
        let leaf = root.path().join("alias/checkout");
        fs::create_dir_all(first.join("checkout")).unwrap();
        fs::create_dir(&second).unwrap();
        symlink("first", root.path().join("alias")).unwrap();
        let other_paths: Vec<_> = (1..140)
            .map(|index| {
                let path = root.path().join(format!("checkout-{index}"));
                fs::create_dir(&path).unwrap();
                path
            })
            .collect();
        let (mut watch, _) = Watch::new().unwrap();
        let mut aliases = Aliases::default();
        for path in other_paths {
            aliases.resolve(path.to_str().unwrap(), &mut watch).unwrap();
        }
        let configured = leaf.to_str().unwrap();
        let row = aliases.resolve(configured, &mut watch).unwrap().unwrap();
        assert_eq!(
            row.canonical_path.unwrap(),
            first
                .join("checkout")
                .canonicalize()
                .unwrap()
                .as_os_str()
                .as_bytes()
        );
        assert_eq!(aliases.paths.len(), 140);
        let canonical_root = root.path().canonicalize().unwrap();
        assert!(aliases
            .by_parent
            .contains_key(&canonical_root.join("first")));
        eprintln!(
            "repo alias fixture: {} configured paths, {} distinct parents",
            aliases.paths.len(),
            aliases.by_parent.len()
        );
        symlink("second", root.path().join("replacement")).unwrap();
        fs::rename(root.path().join("replacement"), root.path().join("alias")).unwrap();
        let rows = aliases
            .changed(watch.next().unwrap().changed, &mut watch)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].canonical_path.as_deref(),
            Some(leaf.as_os_str().as_bytes())
        );
        fs::create_dir(second.join("checkout")).unwrap();
        let rows = aliases
            .changed(watch.next().unwrap().changed, &mut watch)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].canonical_path.as_deref(),
            Some(
                second
                    .join("checkout")
                    .canonicalize()
                    .unwrap()
                    .as_os_str()
                    .as_bytes()
            )
        );
    }
}
