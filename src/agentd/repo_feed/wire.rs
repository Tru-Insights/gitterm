use std::{
    collections::{BTreeMap, HashMap},
    io,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::Duration,
};

use gitterm_core::{
    git_facts::{BaseChoice, BaseSource, GIT_TIMEOUT},
    git_status::{collect_checkout_status, git_command, StatusReadOptions},
    status::{GitFileStatus, RepoStatus},
};
use tokio_util::sync::CancellationToken;
use tonic::Status;

use super::pb;
use pb::{
    repo_file_change::Group, GitStatusResponse, RepoBranchRow, RepoCheckoutDelta, RepoFileChange,
    RepoReviewBase, RepoStatusDelta, RepoWorktreeDelta, RepoWorktreeRow, RepoWorktrees,
};

pub(super) fn stale(revision: u64) -> Status {
    let mut status = Status::aborted(format!(
        "stale Repo revision; current revision is {revision}"
    ));
    status
        .metadata_mut()
        .insert(gitterm_core::remote::repo::REVISION, revision.into());
    status
}

fn file_status(file: &GitFileStatus) -> pb::GitFileStatus {
    pb::GitFileStatus {
        path: file.path.clone(),
        status: file.status.clone(),
        is_staged: file.is_staged,
    }
}

pub(in crate::agentd) fn status(status: &RepoStatus, workspace_uid: &str) -> GitStatusResponse {
    GitStatusResponse {
        workspace_id: workspace_uid.into(),
        root: status.root.to_string_lossy().into_owned(),
        is_git_repo: status.is_git_repo,
        repo_name: status.repo_name.clone(),
        branch_name: status.branch_name.clone(),
        staged: status.staged.iter().map(file_status).collect(),
        unstaged: status.unstaged.iter().map(file_status).collect(),
        untracked: status.untracked.iter().map(file_status).collect(),
    }
}

pub(super) fn groups(status: &RepoStatus) -> [(Group, &[GitFileStatus]); 3] {
    [
        (Group::Staged, &status.staged),
        (Group::Unstaged, &status.unstaged),
        (Group::Untracked, &status.untracked),
    ]
}

pub(in crate::agentd) fn status_delta(
    old: &RepoStatus,
    new: &RepoStatus,
) -> Option<RepoStatusDelta> {
    if old == new {
        return None;
    }
    let mut files = Vec::new();
    for ((group, old), (_, new)) in groups(old).into_iter().zip(groups(new)) {
        if old != new {
            file_changes(group, old, new, &mut files);
        }
    }
    Some(RepoStatusDelta {
        root: (old.root != new.root).then(|| new.root.to_string_lossy().into_owned()),
        repo_name: (old.repo_name != new.repo_name).then(|| new.repo_name.clone()),
        branch_name: (old.branch_name != new.branch_name).then(|| new.branch_name.clone()),
        is_git_repo: (old.is_git_repo != new.is_git_repo).then_some(new.is_git_repo),
        files,
    })
}

fn indexed_files(files: &[GitFileStatus]) -> Vec<((&str, u32), &GitFileStatus)> {
    let mut occurrences = HashMap::<&str, u32>::new();
    files
        .iter()
        .map(|file| {
            let occurrence = occurrences.entry(&file.path).or_default();
            let key = (file.path.as_str(), *occurrence);
            *occurrence += 1;
            (key, file)
        })
        .collect()
}

fn file_changes(
    group: Group,
    old: &[GitFileStatus],
    new: &[GitFileStatus],
    out: &mut Vec<RepoFileChange>,
) {
    let old = indexed_files(old);
    let new = indexed_files(new);
    let old_by_key: HashMap<_, _> = old.iter().copied().collect();
    let new_by_key: HashMap<_, _> = new.iter().copied().collect();
    let remaining = |key: &&(&str, u32), rows: &HashMap<_, _>| rows.contains_key(*key);
    let old_order = old
        .iter()
        .map(|(key, _)| key)
        .filter(|key| remaining(key, &new_by_key));
    let new_order = new
        .iter()
        .map(|(key, _)| key)
        .filter(|key| remaining(key, &old_by_key));
    let moved: std::collections::HashSet<_> = old_order
        .zip(new_order)
        .filter_map(|(old, new)| (old != new).then_some(*new))
        .collect();
    for ((path, occurrence), _) in old {
        if !new_by_key.contains_key(&(path, occurrence)) {
            out.push(RepoFileChange {
                group: group as i32,
                path: path.into(),
                occurrence,
                row: None,
                position: 0,
            });
        }
    }
    for (position, (key @ (path, occurrence), row)) in new.into_iter().enumerate() {
        if old_by_key.get(&key).copied() != Some(row) || moved.contains(&key) {
            out.push(RepoFileChange {
                group: group as i32,
                path: path.into(),
                occurrence,
                row: Some(file_status(row)),
                position: position as u32,
            });
        }
    }
}

#[derive(Clone)]
pub(super) struct Git {
    pub timeout: Duration,
    #[cfg(test)]
    pub path: Option<PathBuf>,
}

impl Default for Git {
    fn default() -> Self {
        Self {
            timeout: GIT_TIMEOUT,
            #[cfg(test)]
            path: None,
        }
    }
}

impl Git {
    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            timeout,
            #[cfg(test)]
            path: None,
        }
    }

    fn output(&self, command: Command) -> io::Result<Output> {
        let mut command = tokio::process::Command::from(command);
        #[cfg(test)]
        if let Some(path) = &self.path {
            command.env("PATH", path);
        }
        // Callers are blocking Repo jobs. Tokio drains both output pipes and
        // kills the child when the deadline drops the output future.
        command.kill_on_drop(true);
        tokio::runtime::Handle::current().block_on(async {
            tokio::time::timeout(self.timeout, command.output())
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Git deadline exceeded"))?
        })
    }

    pub fn checkout_status(&self, root: &Path) -> Result<RepoStatus, String> {
        collect_checkout_status(root, StatusReadOptions { fsmonitor: false }, |cmd| {
            self.output(cmd)
        })
        .map_err(|error| format!("git status in {}: {error}", root.display()))
    }

    fn text(&self, root: &Path, args: &[&str]) -> Result<String, String> {
        let what = || format!("git {} in {}", args.join(" "), root.display());
        let mut command = git_command();
        command
            .args(["--git-dir=.git", "--work-tree=."])
            .args(args)
            .current_dir(root);
        let output = self
            .output(command)
            .map_err(|error| format!("{}: {error}", what()))?;
        if !output.status.success() {
            return Err(format!(
                "{}: {}",
                what(),
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        String::from_utf8(output.stdout).map_err(|error| format!("{}: {error}", what()))
    }
}

pub(super) fn branches(
    root: &Path,
    include_remote_refs: bool,
) -> Result<(Vec<RepoBranchRow>, Vec<String>), String> {
    read_branch_refs(&Git::default(), root, include_remote_refs)
}

fn read_branches(git: &Git, root: &Path) -> Result<Vec<RepoBranchRow>, String> {
    read_branch_refs(git, root, false).map(|(branches, _)| branches)
}

fn read_branch_refs(
    git: &Git,
    root: &Path,
    include_remotes: bool,
) -> Result<(Vec<RepoBranchRow>, Vec<String>), String> {
    let mut args = vec![
        "--no-optional-locks",
        "for-each-ref",
        "--format=%(refname)%00%(refname:short)%00%(objectname)%00%(HEAD)%00%(upstream:short)",
        "refs/heads",
    ];
    if include_remotes {
        args.push("refs/remotes");
    }
    let text = git.text(root, &args)?;
    let mut branches = Vec::new();
    let mut remote_refs = Vec::new();
    for line in text.lines() {
        let parts: Vec<_> = line.split('\0').collect();
        let [reference, name, head, marker, upstream] = parts.as_slice() else {
            return Err(format!(
                "Read branches in {}: invalid ref record",
                root.display()
            ));
        };
        if let Some(remote) = reference.strip_prefix("refs/remotes/") {
            if !remote.ends_with("/HEAD") {
                remote_refs.push(remote.to_owned());
            }
        } else {
            branches.push(RepoBranchRow {
                name: (*name).into(),
                head: (*head).into(),
                current: *marker == "*",
                upstream: (!upstream.is_empty()).then(|| (*upstream).into()),
                worktree: None,
            });
        }
    }
    Ok((branches, remote_refs))
}

pub(super) fn collect_worktrees(
    git: &Git,
    root: &Path,
    current: &RepoStatus,
    previous: Option<&RepoWorktrees>,
    stop: &CancellationToken,
    allowed: impl Fn(&Path) -> bool,
) -> Result<Option<RepoWorktrees>, String> {
    read_worktrees(git, root, current, previous, stop, allowed)
}

fn read_worktrees(
    git: &Git,
    root: &Path,
    current: &RepoStatus,
    previous: Option<&RepoWorktrees>,
    stop: &CancellationToken,
    allowed: impl Fn(&Path) -> bool,
) -> Result<Option<RepoWorktrees>, String> {
    let Some(rows) = read_worktree_topology(git, root, stop)? else {
        return Ok(None);
    };
    let mut snapshot = RepoWorktrees::default();
    for RegisteredWorktree { mut row, canonical } in rows {
        if stop.is_cancelled() {
            return Ok(None);
        }
        if let Some(path) = canonical.filter(|path| allowed(path) && path.is_dir()) {
            let collected;
            let status = if row.current {
                current
            } else {
                collected = git.checkout_status(&path);
                let Ok(collected) = &collected else {
                    if let Some(previous) = previous.and_then(|previous| {
                        previous
                            .worktrees
                            .iter()
                            .find(|previous| previous.path == row.path)
                    }) {
                        row.available = previous.available;
                        row.staged = previous.staged;
                        row.unstaged = previous.unstaged;
                        row.untracked = previous.untracked;
                    }
                    snapshot.worktrees.push(row);
                    continue;
                };
                collected
            };
            row.available = status.is_git_repo;
            row.staged = status.staged.len() as u64;
            row.unstaged = status.unstaged.len() as u64;
            row.untracked = status.untracked.len() as u64;
        }
        snapshot.worktrees.push(row);
    }
    snapshot.worktrees.sort_by(|a, b| {
        let count = |row: &RepoWorktreeRow| row.staged + row.unstaged + row.untracked;
        b.current
            .cmp(&a.current)
            .then_with(|| count(b).cmp(&count(a)))
            .then_with(|| a.branch.cmp(&b.branch))
            .then_with(|| a.path.cmp(&b.path))
    });
    if stop.is_cancelled() {
        return Ok(None);
    }
    snapshot.branches = read_branches(git, root)?;
    let attached: HashMap<_, _> = snapshot
        .worktrees
        .iter()
        .filter(|row| !row.detached)
        .map(|row| (row.branch.as_str(), row.path.as_str()))
        .collect();
    for row in &mut snapshot.branches {
        row.worktree = attached
            .get(row.name.as_str())
            .map(|path| (*path).to_owned());
    }
    snapshot.branches.sort_by(|a, b| {
        b.current
            .cmp(&a.current)
            .then_with(|| b.worktree.is_some().cmp(&a.worktree.is_some()))
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(Some(snapshot))
}

pub(super) fn worktree_topology(root: &Path) -> Result<RepoWorktrees, String> {
    let rows = read_worktree_topology(&Git::default(), root, &CancellationToken::new())?
        .ok_or("Repo worktree read cancelled")?;
    Ok(RepoWorktrees {
        worktrees: rows.into_iter().map(|worktree| worktree.row).collect(),
        ..Default::default()
    })
}

struct RegisteredWorktree {
    row: RepoWorktreeRow,
    canonical: Option<PathBuf>,
}

fn read_worktree_topology(
    git: &Git,
    root: &Path,
    stop: &CancellationToken,
) -> Result<Option<Vec<RegisteredWorktree>>, String> {
    if stop.is_cancelled() {
        return Ok(None);
    }
    if root.canonicalize().ok().as_deref() != Some(root) {
        return Err(format!("Repo checkout moved: {}", root.display()));
    }
    let output = git.text(
        root,
        &[
            "--no-optional-locks",
            "worktree",
            "list",
            "--porcelain",
            "-z",
        ],
    )?;
    let mut rows = Vec::new();
    for records in output.split("\0\0") {
        if stop.is_cancelled() {
            return Ok(None);
        }
        let mut records = records.split('\0');
        let Some(path) = records
            .next()
            .and_then(|record| record.strip_prefix("worktree "))
        else {
            continue;
        };
        let path = PathBuf::from(path);
        let canonical = path.canonicalize().ok();
        let is_current = canonical.as_deref() == Some(root);
        let mut row = RepoWorktreeRow {
            path: canonical
                .as_deref()
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned(),
            current: is_current,
            ..Default::default()
        };
        for record in records {
            if let Some(head) = record.strip_prefix("HEAD ") {
                row.head = head.into();
            } else if let Some(branch) = record.strip_prefix("branch ") {
                row.branch = branch.strip_prefix("refs/heads/").unwrap_or(branch).into();
            } else if record == "detached" {
                row.detached = true;
            } else if record.starts_with("prunable") {
                row.prunable = true;
            }
        }
        rows.push(RegisteredWorktree { row, canonical });
    }
    Ok(Some(rows))
}

fn changes<'a, T>(
    old: impl Iterator<Item = &'a T>,
    new: impl Iterator<Item = &'a T>,
    key: impl Fn(&T) -> &str,
) -> (Vec<T>, Vec<String>)
where
    T: Clone + PartialEq + 'a,
{
    let old: BTreeMap<_, _> = old.map(|row| (key(row), row)).collect();
    let new: BTreeMap<_, _> = new.map(|row| (key(row), row)).collect();
    let removed = old
        .keys()
        .filter(|name| !new.contains_key(*name))
        .map(|name| (*name).to_owned())
        .collect();
    let changed = new
        .into_iter()
        .filter(|(name, row)| old.get(name).copied() != Some(*row))
        .map(|(_, row)| row.clone())
        .collect();
    (changed, removed)
}

pub(super) fn worktree_delta(
    old: Option<&RepoWorktrees>,
    new: &RepoWorktrees,
) -> Option<RepoWorktreeDelta> {
    if old == Some(new) {
        return None;
    }
    let (worktrees, removed_worktrees) = changes(
        old.into_iter().flat_map(|snapshot| &snapshot.worktrees),
        new.worktrees.iter(),
        |row| &row.path,
    );
    let (branches, removed_branches) = changes(
        old.into_iter().flat_map(|snapshot| &snapshot.branches),
        new.branches.iter(),
        |row| &row.name,
    );
    Some(RepoWorktreeDelta {
        worktrees,
        removed_worktrees,
        branches,
        removed_branches,
        error: new
            .error
            .clone()
            .filter(|error| old.and_then(|old| old.error.as_ref()) != Some(error)),
        cleared_error: new.error.is_none() && old.is_some_and(|old| old.error.is_some()),
    })
}

pub(super) fn project_worktrees(rows: &mut RepoWorktrees, grants: &[PathBuf]) {
    rows.worktrees.retain(|row| in_scope(&row.path, grants));
    for row in &mut rows.branches {
        project_branch(row, grants);
    }
}

pub(super) fn project_delta(delta: &mut RepoCheckoutDelta, grants: &[PathBuf]) {
    if let Some(trees) = &mut delta.worktrees {
        trees.worktrees.retain(|row| in_scope(&row.path, grants));
        trees
            .removed_worktrees
            .retain(|path| in_scope(path, grants));
        for row in &mut trees.branches {
            project_branch(row, grants);
        }
        if *trees == RepoWorktreeDelta::default() {
            delta.worktrees = None;
        }
    }
}

fn project_branch(row: &mut RepoBranchRow, grants: &[PathBuf]) {
    if row
        .worktree
        .as_ref()
        .is_some_and(|path| !in_scope(path, grants))
    {
        row.worktree = None;
    }
}

fn in_scope(path: &str, grants: &[PathBuf]) -> bool {
    let path = Path::new(path);
    !path
        .components()
        .any(|part| matches!(part, std::path::Component::ParentDir))
        && grants.iter().any(|grant| path.starts_with(grant))
}

pub(super) fn base_to_wire(base: BaseChoice) -> RepoReviewBase {
    use pb::repo_review_base::Source;
    RepoReviewBase {
        reference: base.reference,
        source: match base.source {
            BaseSource::Task => Source::Task,
            BaseSource::Tracking => Source::Tracking,
            BaseSource::Local => Source::Local,
            BaseSource::Remote => Source::Remote,
        } as i32,
        considered: base.considered as u64,
    }
}

pub(super) fn base_from_wire(base: RepoReviewBase) -> Result<BaseChoice, Status> {
    use pb::repo_review_base::Source;
    let source = match Source::try_from(base.source) {
        Ok(Source::Task) => BaseSource::Task,
        Ok(Source::Tracking) => BaseSource::Tracking,
        Ok(Source::Local) => BaseSource::Local,
        Ok(Source::Remote) => BaseSource::Remote,
        _ => return Err(Status::invalid_argument("unknown review base source")),
    };
    Ok(BaseChoice {
        reference: base.reference,
        source,
        considered: base.considered as usize,
    })
}
