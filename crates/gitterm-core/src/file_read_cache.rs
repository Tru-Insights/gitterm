//! Opt-in parsed-file reuse for a frontend's read-only background projections.
//! Without a scope, loaders execute exactly as before (including Iced).
use std::{
    any::{Any, TypeId},
    cell::RefCell,
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};

// A stamp retains only its exact path's write counter. Dead paths leave no
// registry entry; native notifications never touch these counters.
#[derive(Debug)]
struct WriteRevision {
    path: PathBuf,
    value: std::sync::atomic::AtomicU64,
}
static WRITES: std::sync::LazyLock<Mutex<HashMap<PathBuf, std::sync::Weak<WriteRevision>>>> =
    std::sync::LazyLock::new(Default::default);
impl Drop for WriteRevision {
    fn drop(&mut self) {
        let mut writes = WRITES.lock().unwrap();
        if writes
            .get(&self.path)
            .is_some_and(|w| w.strong_count() == 0)
        {
            writes.remove(&self.path);
        }
    }
}
#[derive(Clone, Debug)]
struct WriteStamp {
    _revision: Arc<WriteRevision>,
    value: u64,
}
impl PartialEq for WriteStamp {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}
impl Eq for WriteStamp {}
fn write_stamp(path: &Path) -> WriteStamp {
    let mut writes = WRITES.lock().unwrap();
    let revision = writes
        .get(path)
        .and_then(std::sync::Weak::upgrade)
        .unwrap_or_else(|| {
            let revision = Arc::new(WriteRevision {
                path: path.into(),
                value: Default::default(),
            });
            writes.insert(path.into(), Arc::downgrade(&revision));
            revision
        });
    WriteStamp {
        value: revision.value.load(std::sync::atomic::Ordering::SeqCst),
        _revision: revision,
    }
}
#[cfg(any(feature = "agent-host", test))]
pub(crate) fn committed(path: &Path) {
    // Release the routing lock before the last strong reference could drop.
    let revision = WRITES
        .lock()
        .unwrap()
        .get(path)
        .and_then(std::sync::Weak::upgrade);
    if let Some(revision) = revision {
        revision
            .value
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Stamp {
    write: WriteStamp,
    modified: Option<SystemTime>,
    len: u64,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64, u32),
}
pub(crate) fn stamp(path: &Path) -> std::io::Result<Option<Stamp>> {
    match std::fs::metadata(path) {
        Ok(meta) => Ok(Some(Stamp {
            write: write_stamp(path),
            modified: meta.modified().ok(),
            len: meta.len(),
            #[cfg(unix)]
            identity: {
                use std::os::unix::fs::MetadataExt;
                (
                    meta.dev(),
                    meta.ino(),
                    meta.ctime(),
                    meta.ctime_nsec(),
                    meta.mode(),
                )
            },
        })),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}
struct Entry {
    stamp: Option<Stamp>,
    value: Box<dyn Any + Send + Sync>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReadCounts {
    pub reads: usize,
    pub parses: usize,
}
#[derive(Default)]
struct State {
    entries: HashMap<(PathBuf, TypeId), Entry>,
    counts: HashMap<PathBuf, ReadCounts>,
}
/// Own one cache for the lifetime of the consuming frontend. Values are never
/// used for writes. Every lookup stats the path; errors invalidate and retry the
/// original loader, never substitute stale data. Atomic replacements (even with
/// restored mtime/length) are detected by inode/ctime on Unix.
pub struct ReadCache {
    state: Mutex<State>,
    reuse: bool,
}
impl Default for ReadCache {
    fn default() -> Self {
        Self {
            state: Default::default(),
            reuse: true,
        }
    }
}
thread_local! {
    static ACTIVE: RefCell<Option<Arc<ReadCache>>> = const { RefCell::new(None) };
}
impl ReadCache {
    /// A synchronous scope: enter inside the background job, not across await.
    pub fn scope<R>(self: &Arc<Self>, read: impl FnOnce() -> R) -> R {
        struct Restore(Option<Arc<ReadCache>>);
        impl Drop for Restore {
            fn drop(&mut self) {
                ACTIVE.with(|active| *active.borrow_mut() = self.0.take());
            }
        }
        let _restore = Restore(ACTIVE.with(|active| active.replace(Some(self.clone()))));
        read()
    }
    pub fn counts(&self) -> HashMap<PathBuf, ReadCounts> {
        self.state.lock().unwrap().counts.clone()
    }
    /// Instrument the same loaders with reuse disabled for a baseline fixture.
    pub fn recording() -> Self {
        Self {
            state: Default::default(),
            reuse: false,
        }
    }
}

/// Wrap a loader that performs one file read and (for an existing file) parse.
/// Only successful, stable reads are retained; diagnostics and fallback/error
/// behavior remain the loader's responsibility.
pub fn read<T: Clone + Send + Sync + 'static, E>(
    path: &Path,
    load: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    let Some(cache) = ACTIVE.with(|active| active.borrow().clone()) else {
        return load();
    };
    let key = (path.to_owned(), TypeId::of::<T>());
    let before = stamp(path);
    {
        let mut state = cache.state.lock().unwrap();
        let hit = before
            .as_ref()
            .ok()
            .filter(|_| cache.reuse)
            .and_then(|before| state.entries.get(&key).filter(|e| &e.stamp == before))
            .and_then(|entry| entry.value.downcast_ref::<T>().cloned());
        if let Some(value) = hit {
            return Ok(value);
        }
        state.entries.remove(&key);
        let counts = state.counts.entry(path.to_owned()).or_default();
        counts.reads += 1;
        counts.parses += usize::from(matches!(before, Ok(Some(_))));
    }
    let value = load()?;
    let unchanged = before
        .ok()
        .filter(|before| cache.reuse && stamp(path).ok().as_ref() == Some(before));
    if let Some(before) = unchanged {
        cache.state.lock().unwrap().entries.insert(
            key,
            Entry {
                stamp: before,
                value: Box::new(value.clone()),
            },
        );
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn json(path: &Path) -> Result<serde_json::Value, String> {
        read(path, || {
            let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
            serde_json::from_slice(&bytes).map_err(|error| error.to_string())
        })
    }
    #[test]
    fn unchanged_replaced_deleted_and_bad_files_never_return_stale_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("placeholder.json");
        std::fs::write(&path, "[1]").unwrap();
        let cache = Arc::new(ReadCache::default());
        cache.scope(|| {
            assert_eq!(json(&path).unwrap(), serde_json::json!([1]));
            assert_eq!(json(&path).unwrap(), serde_json::json!([1]));
            assert_eq!(cache.counts()[&path].parses, 1);
            #[cfg(unix)]
            let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
            let replacement = dir.path().join("replacement.json");
            std::fs::write(&replacement, "[2]").unwrap();
            #[cfg(unix)]
            std::fs::File::options()
                .write(true)
                .open(&replacement)
                .unwrap()
                .set_modified(modified)
                .unwrap();
            std::fs::rename(&replacement, &path).unwrap();
            assert_eq!(json(&path).unwrap(), serde_json::json!([2]));
            std::fs::remove_file(&path).unwrap();
            assert!(json(&path).is_err());
            std::fs::write(&path, "{bad").unwrap();
            assert!(json(&path).is_err());
            assert!(json(&path).is_err(), "failures remain retryable");
            std::fs::write(&path, "[3]").unwrap();
            assert_eq!(json(&path).unwrap(), serde_json::json!([3]));
        });
        // A non-opted-in frontend always executes the original loader.
        assert!(read::<serde_json::Value, _>(&path, || Err("unscoped original loader")).is_err());
    }
    #[test]
    fn racing_write_is_not_retained_and_scope_restores_after_unwind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("placeholder.json");
        std::fs::write(&path, "[1]").unwrap();
        let cache = Arc::new(ReadCache::default());
        cache.scope(|| {
            let _: serde_json::Value = read(&path, || {
                let old = json(&path)?;
                std::fs::write(&path, "[200]").unwrap();
                Ok::<_, String>(old)
            })
            .unwrap();
            assert_eq!(json(&path).unwrap(), serde_json::json!([200]));
        });
        let _ = std::panic::catch_unwind(|| cache.scope(|| panic!("placeholder unwind")));
        assert!(ACTIVE.with(|active| active.borrow().is_none()));
    }
    #[test]
    fn known_commit_invalidates_only_exact_cached_path_without_native_delivery() {
        let root = tempfile::tempdir().unwrap();
        let a = root.path().join("a.json");
        let b = root.path().join("b.json");
        std::fs::write(&a, "[1]").unwrap();
        std::fs::write(&b, "[2]").unwrap();
        let cache = Arc::new(ReadCache::default());
        cache.scope(|| {
            json(&a).unwrap();
            json(&b).unwrap();
            // Hold metadata equal to isolate the synchronous hook from OS stamps.
            committed(&a);
            json(&a).unwrap();
            json(&b).unwrap();
        });
        assert_eq!(cache.counts()[&a].parses, 2);
        assert_eq!(cache.counts()[&b].parses, 1);
    }
}
