//! Retains root scans independently, then spends the original shared
//! scan budget in source order when assembling the workspace list.
use super::*;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Root {
    pub path: PathBuf,
    pub well_known_only: bool,
}

impl Root {
    pub fn matches_file(&self, name: &str) -> bool {
        is_markdown_path(Path::new(name)) && (!self.well_known_only || is_well_known_name(name))
    }
}

#[derive(Default)]
pub struct LiveScan {
    docs_dir: PathBuf,
    roots: Vec<Root>,
    walks: HashMap<Root, RootWalk>,
    written: Vec<PathBuf>,
    written_order: Vec<PathBuf>,
    written_files: HashMap<PathBuf, Option<Found>>,
    checkouts: HashMap<PathBuf, Option<Checkout>>,
    details: Details,
}

#[derive(Default)]
struct RootWalk {
    entries: usize,
    files: Vec<(usize, Found)>,
    at_depth_limit: Option<usize>,
    more_entries: bool,
}

impl LiveScan {
    /// Refresh source membership and Git metadata without opening documents.
    pub fn configure(&mut self, request: &ScanRequest, git: &mut dyn GitDiscovery) {
        let mut resolver = Resolver {
            git,
            by_root: HashMap::new(),
        };
        self.docs_dir.clone_from(&request.docs_dir);
        let mut roots = vec![Root {
            path: request.docs_dir.clone(),
            well_known_only: false,
        }];
        for repo in &request.repos {
            for (index, checkout) in resolver.list_repo(repo).into_iter().enumerate() {
                if index > 0 && is_scratch_worktree(&checkout, &request.task_worktrees) {
                    continue;
                }
                roots.extend([
                    Root {
                        path: checkout.join(".plans"),
                        well_known_only: false,
                    },
                    Root {
                        path: checkout.join("docs"),
                        well_known_only: true,
                    },
                ]);
            }
        }
        let current: HashSet<_> = roots.iter().collect();
        self.walks.retain(|root, _| current.contains(root));
        self.roots = roots;
        self.checkouts = resolver.by_root;
        self.written_order.clone_from(&request.written);
        self.written = request
            .written
            .iter()
            .filter(|path| {
                is_markdown_path(path) && !is_scratch_worktree(path, &request.task_worktrees)
            })
            .cloned()
            .collect();
        let written: HashSet<_> = self.written.iter().collect();
        self.written_files.retain(|path, _| written.contains(path));
    }

    pub fn opened_files(&self) -> usize {
        self.details.opens
    }

    pub fn roots(&self) -> &[Root] {
        &self.roots
    }

    pub fn written(&self) -> &[PathBuf] {
        &self.written
    }

    pub fn walk(&mut self, root: &Root) {
        let mut walk = RootWalk::default();
        walk.visit(&root.path, root, 0);
        self.walks.insert(root.clone(), walk);
    }

    pub fn refresh_written(&mut self, path: &Path) {
        let found = std::fs::canonicalize(path)
            .ok()
            .and_then(|canonical| found_file(&canonical));
        self.written_files.insert(path.to_owned(), found);
    }

    pub fn assemble(&mut self, git: &mut dyn GitDiscovery) -> ScanResult {
        let mut budget = Budget::new();
        let mut found = Vec::new();
        let mut seen = HashSet::new();
        for root in &self.roots {
            if let Some(walk) = self.walks.get(root) {
                walk.append(&mut budget, &mut seen, &mut found);
            }
        }
        for path in &self.written_order {
            if budget.files == 0 {
                budget.truncated = true;
                break;
            }
            if let Some(Some(file)) = self.written_files.get(path) {
                if seen.insert(file.path.clone()) {
                    budget.files -= 1;
                    found.push(file.clone());
                }
            }
        }
        self.details.rows.retain(|path, _| seen.contains(path));
        let mut resolver = Resolver {
            git,
            by_root: std::mem::take(&mut self.checkouts),
        };
        let documents = group_with(
            found,
            &canonical(&self.docs_dir),
            &mut resolver,
            &mut self.details,
        );
        self.checkouts = resolver.by_root;
        ScanResult {
            documents,
            truncated: budget.truncated,
        }
    }
}

impl RootWalk {
    fn visit(&mut self, dir: &Path, root: &Root, depth: usize) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            if self.entries == MAX_ENTRIES {
                self.more_entries = true;
                return;
            }
            self.entries += 1;
            let name = entry.file_name();
            let Some(name) = name.to_str().filter(|name| visible_name(name)) else {
                continue;
            };
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                if depth + 1 < MAX_DEPTH {
                    self.visit(&path, root, depth + 1);
                    if self.more_entries {
                        return;
                    }
                } else {
                    self.at_depth_limit.get_or_insert(self.entries);
                }
            } else if kind.is_file() && root.matches_file(name) {
                if let Some(file) = found_file(&canonical(&path)) {
                    self.files.push((self.entries, file));
                }
            }
        }
    }

    fn append(&self, budget: &mut Budget, seen: &mut HashSet<PathBuf>, found: &mut Vec<Found>) {
        let visited = if budget.files == 0 {
            0
        } else {
            self.entries.min(budget.entries)
        };
        for (index, file) in self.files.iter().take_while(|(index, _)| *index <= visited) {
            if seen.insert(file.path.clone()) {
                found.push(file.clone());
                budget.files -= 1;
                if budget.files == 0 {
                    budget.entries -= *index;
                    budget.truncated |= *index < self.entries
                        || self.more_entries
                        || self.at_depth_limit.is_some_and(|limit| limit <= *index);
                    return;
                }
            }
        }
        budget.truncated |= visited < self.entries
            || self.more_entries
            || self.at_depth_limit.is_some_and(|limit| limit <= visited);
        budget.entries -= visited;
    }
}

#[derive(Default)]
pub(super) struct Details {
    rows: HashMap<PathBuf, Detail>,
    opens: usize,
}

struct Detail {
    size: u64,
    modified: SystemTime,
    title: String,
    digest: Option<ring::digest::Digest>,
}

impl Details {
    fn read(&mut self, file: &Found) -> &Detail {
        let details = self.rows.entry(file.path.clone()).or_insert_with(|| {
            self.opens += 1;
            Detail::read(file)
        });
        if (details.size, details.modified) != (file.size, file.modified) {
            self.opens += 1;
            *details = Detail::read(file);
        }
        details
    }
}

impl DocumentContents for Details {
    fn title(&mut self, file: &Found) -> String {
        self.read(file).title.clone()
    }
    fn same(&mut self, left: &Found, right: &Found) -> bool {
        if left.size != right.size {
            return false;
        }
        let digest = self.read(left).digest;
        digest.is_some_and(|digest| {
            self.read(right)
                .digest
                .as_ref()
                .is_some_and(|other| digest.as_ref() == other.as_ref())
        })
    }
    fn differ(&mut self, copies: &[&Found]) -> bool {
        let Some(first) = copies.first() else {
            return false;
        };
        copies[1..].iter().any(|other| !self.same(first, other))
    }
}

impl Detail {
    fn read(found: &Found) -> Self {
        let mut head = Vec::new();
        let digest = (|| {
            let mut file = std::fs::File::open(&found.path).ok()?;
            (&mut file).take(TITLE_BYTES).read_to_end(&mut head).ok()?;
            let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
            digest.update(&head);
            let mut buf = [0u8; 8192];
            loop {
                let count = file.read(&mut buf).ok()?;
                if count == 0 {
                    return Some(digest.finish());
                }
                digest.update(&buf[..count]);
            }
        })();
        Self {
            size: found.size,
            modified: found.modified,
            title: title_from_head(&found.path, &String::from_utf8_lossy(&head)),
            digest,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct NoGit;

    impl GitDiscovery for NoGit {
        fn list_worktrees(&mut self, _: &Path) -> Result<Vec<WorktreeInfo>, String> {
            Ok(vec![])
        }

        fn git_common_dir(&mut self, _: &Path) -> Result<PathBuf, String> {
            Err("plain folder".into())
        }
    }

    #[test]
    fn work_documents_cached_roots_match_legacy_truncation() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("docs");
        std::fs::create_dir(&home).unwrap();
        let repo = root.path().join("repo");
        std::fs::create_dir_all(repo.join(".plans")).unwrap();
        for index in 0..MAX_FILES - 1 {
            std::fs::write(home.join(format!("note-{index:04}.md")), "# Fixture").unwrap();
        }
        for index in 0..3 {
            std::fs::write(
                repo.join(".plans").join(format!("plan-{index}.md")),
                "# Plan",
            )
            .unwrap();
        }
        let request = ScanRequest {
            docs_dir: home,
            repos: vec![repo],
            ..Default::default()
        };
        let previous = scan(&request, &mut NoGit);
        assert_eq!(previous.documents.len(), MAX_FILES);
        assert!(previous.truncated);
        let mut next = LiveScan::default();
        next.configure(&request, &mut NoGit);
        for root in next.roots().to_vec() {
            next.walk(&root);
        }
        assert_eq!(next.assemble(&mut NoGit), previous);
        let opens = next.opened_files();
        let root = next.roots()[0].clone();
        next.walk(&root);
        assert_eq!(next.assemble(&mut NoGit), previous);
        assert_eq!(next.opened_files(), opens);
    }
}
