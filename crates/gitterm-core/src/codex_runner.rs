//! Runs Codex headlessly for a delegation (TRU-142 slice S3a; contract pinned
//! in `.plans/agent-handoff-ux.md` §8 and the `consult` addendum).
//!
//! Two kinds of run:
//! - **Review**: `codex exec review <target flag> --json -o <last.md>`. The
//!   findings come from the session rollout (`rollout-*-<thread_id>.jsonl`
//!   under the sessions root), then the rendered final message, then the
//!   whole final message as an unstructured summary.
//! - **Consult**: `codex exec --json --sandbox read-only -o <last.md> -` with
//!   the brief on stdin. The final agent message becomes the handoff summary.
//!
//! Every stdout line and every stderr line (wrapped as a JSON object) is
//! appended to the run's log. The child is killed when the `run` future is
//! dropped. Concurrency limits belong to the caller.
//!
//! A run may carry a reasoning effort (`-c model_reasoning_effort="…"`) and
//! a time limit (TRU-212). At the limit the runner kills Codex's process
//! group and ends with [`CodexRunError::TimeLimit`], which callers report as
//! "stopped at the time limit", not as a crash.

use std::fmt;
use std::path::PathBuf;

use serde::Deserialize;

const APPROVAL_REJECTION: &str = "Codex asked for approval, which a GitTerm run can't give; check the checkout's trust in ~/.codex/config.toml";

use crate::tasks::{DelegationResult, ReviewTarget, ReviewTargetMode};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexRunKind {
    Review(ReviewTarget),
    Consult { brief: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexRun {
    pub kind: CodexRunKind,
    /// The checkout Codex runs in. Must be a git work tree with a commit.
    pub cwd: PathBuf,
    /// `-m <model>`; `None` keeps Codex's configured default.
    pub model: Option<String>,
    /// GitTerm's change guidelines (TRU-174), passed as
    /// `-c developer_instructions=…`; `None` adds nothing.
    pub guidelines: Option<crate::runner_guidelines::Guidelines>,
    /// `-c model_reasoning_effort="…"`; `None` keeps Codex's configured
    /// effort (TRU-212).
    pub effort: Option<crate::workers::ReasoningEffort>,
    /// Stop Codex when the run takes longer (TRU-212).
    pub time_limit: Option<std::time::Duration>,
    /// JSONL log: stdout lines verbatim, stderr lines as
    /// `{"type":"gitterm.stderr","line":...}`. Codex writes the final message
    /// next to it with the extension `last.md`.
    pub log_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexRunEvent {
    Started { thread_id: String },
    Activity { description: String },
    Completed,
    Failed { message: String },
}

/// `turn.completed.usage`. All zeros for reviews in codex-cli 0.161.0, so
/// do not report cost from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
pub struct CodexUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub cached_input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub reasoning_output_tokens: u64,
}

/// Where a review's findings were read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FindingsSource {
    Rollout(PathBuf),
    /// The rendered final message (structured or not, see
    /// `ReviewFindings::structured`).
    FinalMessage,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CodexRunOutcome {
    pub thread_id: String,
    pub final_text: String,
    pub result: DelegationResult,
    /// Set for reviews.
    pub findings_source: Option<FindingsSource>,
    /// Why the rollout was not used, when a review fell back to the text.
    pub rollout_note: Option<String>,
    pub usage: Option<CodexUsage>,
    /// Non-empty stdout lines that were not JSON events.
    pub skipped_lines: usize,
}

#[derive(Debug)]
pub enum CodexRunError {
    CodexNotFound {
        search_path: String,
    },
    Git {
        cwd: PathBuf,
        message: String,
    },
    Io {
        context: String,
        source: std::io::Error,
    },
    NonZeroExit {
        status: String,
        stderr_tail: String,
    },
    ApprovalRequired,
    IncompleteStream {
        reason: String,
        stderr_tail: String,
    },
    /// The run reached its time limit and GitTerm stopped Codex.
    TimeLimit {
        limit: std::time::Duration,
    },
    /// [`CodexEnvironment::before_spawn`] refused the run; Codex never started.
    Refused {
        message: String,
    },
    /// [`CodexEnvironment::stop`] was signalled; Codex's process tree was
    /// killed and reaped.
    Stopped,
}

impl CodexRunError {
    pub fn is_time_limit(&self) -> bool {
        matches!(self, Self::TimeLimit { .. })
    }
}

/// "45 minutes", "1 minute", or seconds for a limit under a whole minute.
pub fn describe_limit(limit: std::time::Duration) -> String {
    let seconds = limit.as_secs();
    match (seconds / 60, seconds % 60) {
        (1, 0) => "1 minute".to_string(),
        (minutes, 0) if minutes > 0 => format!("{minutes} minutes"),
        _ => format!("{:.1} seconds", limit.as_secs_f64()),
    }
}

impl fmt::Display for CodexRunError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CodexNotFound { search_path } => write!(
                formatter,
                "could not find the `codex` executable on PATH ({search_path})"
            ),
            Self::Git { cwd, message } => {
                write!(formatter, "git failed in {}: {message}", cwd.display())
            }
            Self::Io { context, source } => write!(formatter, "{context}: {source}"),
            Self::NonZeroExit {
                status,
                stderr_tail,
            } => write!(
                formatter,
                "codex {status}; stderr: {}",
                or_none(stderr_tail)
            ),
            Self::ApprovalRequired => formatter.write_str(APPROVAL_REJECTION),
            Self::IncompleteStream {
                reason,
                stderr_tail,
            } => write!(formatter, "{reason}; stderr: {}", or_none(stderr_tail)),
            Self::TimeLimit { limit } => write!(
                formatter,
                "stopped at the time limit ({}); GitTerm ended the Codex run, it did not crash",
                describe_limit(*limit)
            ),
            Self::Refused { message } => formatter.write_str(message),
            Self::Stopped => formatter.write_str("GitTerm stopped the Codex run"),
        }
    }
}

impl std::error::Error for CodexRunError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

fn or_none(text: &str) -> &str {
    if text.trim().is_empty() {
        "(empty)"
    } else {
        text
    }
}

#[cfg(feature = "agent-host")]
mod host;
#[cfg(feature = "agent-host")]
pub use host::*;

pub fn describe_target(target: &ReviewTarget) -> String {
    let scope = match &target.mode {
        ReviewTargetMode::Uncommitted => "uncommitted changes".to_string(),
        ReviewTargetMode::Base { reference } => {
            format!("changes against {reference} (including uncommitted changes)")
        }
        ReviewTargetMode::Commit { sha } => format!("commit {sha}"),
    };
    match &target.focus {
        Some(focus) => format!("{scope}; focus: {}", focus.trim()),
        None => scope,
    }
}
