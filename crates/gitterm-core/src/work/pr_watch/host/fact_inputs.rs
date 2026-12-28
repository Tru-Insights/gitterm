use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    sync::Arc,
};

use crate::{chats::ChatBackend, file_read_cache::Stamp};

/// Sidecar inputs from the existing discovery walk, including chats that have
/// no transcript row. Sharing the input map avoids copying the Find index.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct FactInputs {
    directory: PathBuf,
    files: Arc<BTreeMap<PathBuf, Option<Stamp>>>,
}

impl FactInputs {
    pub(super) fn new(directory: PathBuf, files: Arc<BTreeMap<PathBuf, Option<Stamp>>>) -> Self {
        Self { directory, files }
    }

    pub(super) fn same_walk(&self, other: &Self) -> bool {
        self.directory == other.directory && Arc::ptr_eq(&self.files, &other.files)
    }

    pub fn changed(&self, old: &Self) -> HashSet<(ChatBackend, String)> {
        if self.same_walk(old) {
            return HashSet::new();
        }
        self.files
            .iter()
            .filter(|(path, stamp)| {
                path.parent() == Some(self.directory.as_path())
                    && old.files.get(*path) != Some(*stamp)
            })
            .map(|(path, _)| path)
            .chain(old.files.keys().filter(|path| {
                path.parent() == Some(old.directory.as_path()) && !self.files.contains_key(*path)
            }))
            .filter_map(|path| {
                let (backend, id) = path.file_stem()?.to_str()?.split_once('-')?;
                let backend = ChatBackend::from_label(backend)?;
                let proof = crate::chat_facts::facts_path(path.parent()?, backend, id).ok()?;
                (proof == *path).then(|| (backend, id.to_owned()))
            })
            .collect()
    }
}
