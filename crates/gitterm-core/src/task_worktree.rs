use crate::tasks::{CompletedWorktreePreparation, GitBase, RepositoryIdentity};
use std::{
    fmt,
    path::{Path, PathBuf},
};

#[cfg(feature = "agent-host")]
mod host;
#[cfg(feature = "agent-host")]
pub use host::*;

/// Internal request marker for the product default: prefer `develop`, then
/// `main`, and fall back to the current branch only when neither exists.
pub const DEFAULT_TASK_BASE: &str = "__gitterm_default_task_base__";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRepository {
    pub top_level: PathBuf,
    pub identity: RepositoryIdentity,
    pub current_branch: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskWorktreeProposal {
    pub branch: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrepareTaskWorktreeRequest {
    pub repository_path: PathBuf,
    pub worktree_root: PathBuf,
    pub task_id: String,
    pub title: String,
    pub issue_key: Option<String>,
    pub base_reference: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedTaskWorktree {
    pub repository: ResolvedRepository,
    pub base: GitBase,
    pub branch: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTaskPreparation {
    pub repository: ResolvedRepository,
    pub base: GitBase,
    pub proposal: TaskWorktreeProposal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptWorktreeRequest {
    pub repository_path: PathBuf,
    pub worktree_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptedWorktreeResolution {
    pub repository: ResolvedRepository,
    pub path: PathBuf,
    pub base: GitBase,
    pub branch: String,
}

impl From<PreparedTaskWorktree> for CompletedWorktreePreparation {
    fn from(prepared: PreparedTaskWorktree) -> Self {
        Self {
            repository: prepared.repository.identity,
            base: prepared.base,
            branch: prepared.branch,
            path: prepared.path,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupContext {
    pub process_running: bool,
    pub pull_request_url: Option<String>,
}

pub use crate::tasks::{CleanupInspection, CleanupRisk};

/// A pull request found for a task branch during delivery discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredPullRequest {
    pub url: String,
    pub number: u64,
    pub head_sha: String,
    pub is_draft: bool,
}

/// Snapshot of what a task worktree has delivered: its current HEAD and any
/// open pull request for its branch. Discovery only reads state — it never
/// pushes or publishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryDiscovery {
    pub local_head: String,
    pub pull_request: Option<DiscoveredPullRequest>,
}

#[derive(Debug, Clone)]
pub struct TaskWorktreeError {
    operation: &'static str,
    path: PathBuf,
    detail: String,
}

impl TaskWorktreeError {
    #[cfg(feature = "agent-host")]
    fn new(operation: &'static str, path: impl Into<PathBuf>, detail: impl Into<String>) -> Self {
        Self {
            operation,
            path: path.into(),
            detail: detail.into(),
        }
    }

    pub fn operation(&self) -> &str {
        self.operation
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl fmt::Display for TaskWorktreeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "failed to {} task worktree for {}: {}",
            self.operation,
            self.path.display(),
            self.detail
        )
    }
}

impl std::error::Error for TaskWorktreeError {}

pub fn suggested_task_branch(
    task_id: &str,
    issue_key: Option<&str>,
    title: &str,
) -> Option<String> {
    let identifier = slug(issue_key.unwrap_or(task_id), true, 48);
    let title = slug(title, false, 48);
    (!identifier.is_empty() && !title.is_empty()).then(|| format!("task/{identifier}-{title}"))
}

pub fn suggested_task_worktree_path(
    repository_path: &Path,
    worktree_root: &Path,
    branch: &str,
) -> Option<PathBuf> {
    let repository_name = repository_path
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| slug(name, false, 48))
        .filter(|name| !name.is_empty())?;
    let suffix = branch.strip_prefix("task/")?;
    Some(worktree_root.join(repository_name).join(suffix))
}

/// The branch name `gh pr create --base` expects: a stored base reference may
/// carry a remote or full-ref prefix, but the GitHub API wants the bare name.
pub fn pr_base_branch(reference: &str) -> &str {
    reference
        .strip_prefix("refs/remotes/origin/")
        .or_else(|| reference.strip_prefix("refs/heads/"))
        .or_else(|| reference.strip_prefix("origin/"))
        .unwrap_or(reference)
}

pub fn offer_force(error: &str) -> bool {
    error.contains("use --force") || error.contains("contains modified or untracked files")
}

/// Only a failed normal removal exposing Iced's force button authorizes force.
pub fn removal_force(requested: bool, previous_error: Option<&str>) -> Result<bool, String> {
    if requested && !previous_error.is_some_and(offer_force) {
        return Err("Force remove is only available after a failed removal".into());
    }
    Ok(requested)
}

fn slug(value: &str, preserve_case: bool, max_len: usize) -> String {
    let mut output = String::new();
    let mut last_was_separator = false;
    for character in value.trim().chars() {
        if character.is_ascii_alphanumeric() {
            if output.len() >= max_len {
                break;
            }
            output.push(if preserve_case {
                character
            } else {
                character.to_ascii_lowercase()
            });
            last_was_separator = false;
        } else if !output.is_empty() && !last_was_separator && output.len() < max_len {
            output.push('-');
            last_was_separator = true;
        }
    }
    while output.ends_with('-') {
        output.pop();
    }
    output
}
