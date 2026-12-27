//! One agent listing per expanded directory. Paging reveals more of that listing.
use crate::data::WorkspaceId;
use std::{collections::HashMap, path::PathBuf};

pub const PAGE_SIZE: usize = 2_000;
#[derive(Clone, Debug)]
pub struct Entry {
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
}
#[derive(Clone, Debug)]
pub struct Request {
    pub workspace: WorkspaceId,
    pub path: PathBuf,
    generation: u64,
    show_hidden: bool,
}
pub struct Outcome {
    pub request: Request,
    pub result: Result<Listing, String>,
}
#[derive(Clone)]
pub(crate) struct RemoteNavigation {
    pub current: PathBuf,
    pub parent: Option<PathBuf>,
    pub display: String,
}
pub struct Listing {
    navigation: Option<RemoteNavigation>,
    entries: Vec<Entry>,
}
#[derive(Default)]
struct Directory {
    generation: u64,
    limit: usize,
    navigation: Option<RemoteNavigation>,
    entries: Vec<Entry>,
    loading: bool,
    error: Option<String>,
}
pub struct FileTree {
    pub root: PathBuf,
    directories: HashMap<PathBuf, Directory>,
    generation: u64,
    show_hidden: bool,
}
impl Default for FileTree {
    fn default() -> Self {
        Self {
            root: PathBuf::new(),
            directories: HashMap::new(),
            generation: 0,
            show_hidden: true,
        }
    }
}
#[derive(Clone, Debug)]
pub enum Row {
    Entry {
        entry: Entry,
        expanded: bool,
        depth: usize,
    },
    Loading {
        depth: usize,
    },
    Error {
        message: String,
        depth: usize,
    },
    More {
        path: PathBuf,
        depth: usize,
    },
    Empty {
        depth: usize,
    },
}
impl FileTree {
    pub(crate) fn set_show_hidden(&mut self, show_hidden: bool) {
        self.show_hidden = show_hidden;
    }
    pub fn refresh(&mut self, workspace: WorkspaceId, root: PathBuf) -> Request {
        if self.root != root {
            self.directories.clear();
        }
        self.root = root.clone();
        self.request(workspace, root)
    }
    pub(crate) fn set_root(&mut self, root: PathBuf) {
        self.root = root;
        self.directories.clear();
    }
    pub fn toggle(&mut self, workspace: WorkspaceId, path: PathBuf) -> Option<Request> {
        if self.directories.contains_key(&path) {
            self.directories.retain(|key, _| !key.starts_with(&path));
            None
        } else {
            Some(self.request(workspace, path))
        }
    }
    pub fn more(&mut self, path: &PathBuf) -> bool {
        let Some(directory) = self.directories.get_mut(path) else {
            return false;
        };
        if directory.loading || directory.limit >= directory.entries.len() {
            return false;
        }
        directory.limit = directory.limit.saturating_add(PAGE_SIZE);
        true
    }
    fn request(&mut self, workspace: WorkspaceId, path: PathBuf) -> Request {
        self.generation += 1;
        let directory = self.directories.entry(path.clone()).or_default();
        directory.generation = self.generation;
        directory.loading = true;
        directory.limit = directory.limit.max(PAGE_SIZE);
        Request {
            workspace,
            path,
            generation: self.generation,
            show_hidden: self.show_hidden,
        }
    }
    pub fn complete(&mut self, outcome: Outcome) -> bool {
        let Some(directory) = self.directories.get_mut(&outcome.request.path) else {
            return false;
        };
        if directory.generation != outcome.request.generation {
            return false;
        }
        directory.loading = false;
        match outcome.result {
            Ok(listing) => {
                directory.navigation = listing.navigation;
                directory.entries = listing.entries;
                directory.error = None;
                if outcome.request.path == self.root {
                    self.directories.retain(|path, _| *path == self.root);
                }
            }
            Err(error) => {
                directory.error = Some(if directory.entries.is_empty() {
                    error
                } else {
                    format!("This listing is stale. {error}")
                })
            }
        }
        true
    }
    pub(crate) fn mark_stale(&mut self, reason: &str) -> bool {
        let Some(directory) = self.directories.get_mut(&self.root) else {
            return false;
        };
        if directory.loading || directory.error.is_some() {
            return false;
        }
        directory.error = Some(format!("This listing is stale. {reason}"));
        true
    }

    pub(crate) fn remote_navigation(&self) -> Option<&RemoteNavigation> {
        self.directories.get(&self.root)?.navigation.as_ref()
    }
    pub fn rows(&self) -> Vec<Row> {
        let mut rows = vec![];
        self.append_directory(&self.root, 0, &mut rows);
        rows
    }
    fn append_entries(&self, path: &PathBuf, depth: usize, rows: &mut Vec<Row>) {
        let Some(dir) = self.directories.get(path) else {
            return;
        };
        for entry in dir.entries.iter().take(dir.limit) {
            let expanded = entry.is_dir && self.directories.contains_key(&entry.path);
            rows.push(Row::Entry {
                entry: entry.clone(),
                expanded,
                depth,
            });
            if expanded {
                self.append_directory(&entry.path, depth + 1, rows);
            }
        }
    }
    fn append_directory(&self, path: &PathBuf, depth: usize, rows: &mut Vec<Row>) {
        let Some(dir) = self.directories.get(path) else {
            return;
        };
        if dir.loading {
            rows.push(Row::Loading { depth });
        }
        if let Some(message) = &dir.error {
            rows.push(Row::Error {
                message: message.clone(),
                depth,
            });
        }
        if !dir.loading && dir.error.is_none() && dir.entries.is_empty() {
            rows.push(Row::Empty { depth });
        }
        self.append_entries(path, depth, rows);
        if dir.limit < dir.entries.len() {
            rows.push(Row::More {
                path: path.clone(),
                depth,
            });
        }
    }
}

#[cfg(test)]
pub fn list(request: &Request) -> Result<Listing, String> {
    let fail = |error| format!("Read {}: {error}", request.path.display());
    let mut entries = vec![];
    for entry in std::fs::read_dir(&request.path).map_err(fail)? {
        let entry = entry.map_err(fail)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "node_modules" || name == "target" {
            continue;
        }
        if !request.show_hidden && name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let is_dir = match std::fs::metadata(&path) {
            Ok(metadata) => metadata.is_dir(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(format!("Inspect {}: {error}", path.display())),
        };
        entries.push(Entry { path, name, is_dir });
    }
    entries.sort_by_cached_key(|entry| (!entry.is_dir, entry.name.to_lowercase()));
    Ok(Listing {
        entries,
        navigation: None,
    })
}

/// Small owner-scoped job set, using the same executor as status. Replaced jobs
/// cannot publish stale results; dropping the owner aborts the async bridges.
#[derive(Default)]
pub struct FileJobs {
    jobs: HashMap<(WorkspaceId, PathBuf), tokio::task::JoinHandle<()>>,
}
pub(crate) enum Source {
    Owner(
        crate::content::client::OwnerAgent,
        crate::content::client::Target,
    ),
    Remote(crate::remote_client::source::RemoteSource),
    #[cfg(test)]
    Fixture(Option<crate::remote_client::source::RemoteSource>),
}

impl FileJobs {
    pub(crate) fn cancel_workspace(&mut self, workspace: WorkspaceId) {
        self.jobs.retain(|(owner, _), job| {
            if *owner == workspace {
                job.abort();
                return false;
            }
            true
        });
    }

    pub(crate) fn execute(
        &mut self,
        handle: &tokio::runtime::Handle,
        request: Request,
        source: Result<Source, String>,
        sender: tokio::sync::mpsc::UnboundedSender<Outcome>,
    ) {
        self.jobs.retain(|_, job| !job.is_finished());
        let key = (request.workspace, request.path.clone());
        if let Some(previous) = self.jobs.remove(&key) {
            previous.abort();
        }
        self.jobs.insert(
            key,
            handle.spawn(async move {
                let result = match source {
                    Ok(source) => list_from_source(&request, source).await,
                    Err(error) => Err(error),
                };
                let _ = sender.send(Outcome { request, result });
            }),
        );
    }
}
impl Drop for FileJobs {
    fn drop(&mut self) {
        for job in self.jobs.values() {
            job.abort();
        }
    }
}

async fn list_from_source(request: &Request, source: Source) -> Result<Listing, String> {
    use crate::content::client;
    let (listing, remote) = match source {
        Source::Owner(owner, target) => (
            target
                .list(&owner.connect().await?, request.show_hidden)
                .await?,
            false,
        ),
        Source::Remote(source) => (
            client::list_remote(&source, &request.path, request.show_hidden).await?,
            true,
        ),
        #[cfg(test)]
        Source::Fixture(None) => return list(request),
        #[cfg(test)]
        Source::Fixture(Some(source)) => {
            let listing = source.client.source_list(
                &source.spec,
                request.path.to_string_lossy().into_owned(),
                request.show_hidden,
            )?;
            if let Some(error) = listing.error {
                return Err(error);
            }
            return Ok(Listing {
                navigation: Some(RemoteNavigation {
                    current: PathBuf::from(listing.current_dir.display()),
                    parent: listing.parent.map(|path| PathBuf::from(path.display())),
                    display: listing.display_dir,
                }),
                entries: listing
                    .entries
                    .into_iter()
                    .map(|entry| Entry {
                        path: PathBuf::from(entry.path.display()),
                        name: entry.name,
                        is_dir: entry.is_dir,
                    })
                    .collect(),
            });
        }
    };
    let navigation = remote.then(|| {
        let current = PathBuf::from(listing.current_dir);
        let boundary = PathBuf::from(listing.root);
        let parent = current
            .parent()
            .filter(|path| path.starts_with(boundary))
            .map(PathBuf::from);
        RemoteNavigation {
            display: format!("{}/", current.display()),
            current,
            parent,
        }
    });
    let entries = listing
        .entries
        .into_iter()
        .map(|entry| {
            let path = if remote {
                PathBuf::from(entry.path)
            } else {
                request.path.join(&entry.name)
            };
            Entry {
                path,
                name: entry.name,
                is_dir: entry.is_dir,
            }
        })
        .collect();
    Ok(Listing {
        entries,
        navigation,
    })
}
#[cfg(test)]
mod tests;
