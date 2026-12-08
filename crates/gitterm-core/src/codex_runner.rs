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

use std::collections::HashSet;
use std::ffi::OsString;
use std::fmt;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;

use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, Utc};
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::codex_review::{review_findings_from_rollout, review_findings_from_text};
use crate::tasks::{
    DelegationResult, ReviewFindings, ReviewTarget, ReviewTargetMode, ReviewedState, Reviewer,
    TaskHandoff,
};

const CODEX_HARNESS: &str = "codex";
const STDERR_TAIL_BYTES: usize = 2048;
const APPROVAL_REJECTION: &str = "Codex asked for approval, which a GitTerm run can't give; check the checkout's trust in ~/.codex/config.toml";
const ACTIVITY_MAX_CHARS: usize = 120;
const TERMINAL_EVENT_MAX_CHARS: usize = 500;
/// Today plus the two days before it (local and UTC calendars).
const ROLLOUT_SEARCH_DAYS: i64 = 3;
/// Repository-location variables git exports to hooks. A runner started
/// from a hook (or a test run under `cargo test` in a pre-commit hook) would
/// otherwise point git and Codex at the hook's repository and index instead
/// of `CodexRun::cwd`.
const GIT_LOCATION_VARS: [&str; 7] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_PREFIX",
];
const CONSULT_SECTIONS: [ConsultSection; 3] = [
    ConsultSection::Decisions,
    ConsultSection::NextSteps,
    ConsultSection::Blockers,
];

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

/// Where to look for `codex` and its session rollouts.
#[derive(Debug, Clone)]
pub struct CodexEnvironment {
    /// PATH used both to find `codex` and as the child's PATH.
    pub search_path: OsString,
    /// `$CODEX_HOME/sessions`, else `~/.codex/sessions`.
    pub sessions_root: PathBuf,
    /// The child's whole environment. `None` inherits this process's, as
    /// production always has. `Some` clears it and sets exactly these, for
    /// Codex and for the git preflight; PATH still comes from
    /// `search_path` and the git location variables are still removed.
    pub child_env: Option<Vec<(OsString, OsString)>>,
    /// Runs on the run's cwd after the git preflight, immediately before
    /// Codex is spawned; an error refuses the run. `None` checks nothing.
    pub before_spawn: Option<BeforeSpawn>,
    /// Stops the run when signalled: Codex runs as a process group leader,
    /// and the whole group is killed and the child reaped. `None` leaves a
    /// run without a time limit in this process's group, as production
    /// always has.
    pub stop: Option<CodexStop>,
}

/// See [`CodexEnvironment::before_spawn`].
#[derive(Clone)]
pub struct BeforeSpawn(std::sync::Arc<SpawnCheck>);

type SpawnCheck = dyn Fn(&Path) -> Result<(), String> + Send + Sync;

impl BeforeSpawn {
    pub fn new(check: impl Fn(&Path) -> Result<(), String> + Send + Sync + 'static) -> Self {
        Self(std::sync::Arc::new(check))
    }
}

impl fmt::Debug for BeforeSpawn {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("BeforeSpawn(..)")
    }
}

/// See [`CodexEnvironment::stop`]. Clones share one signal.
#[derive(Clone, Debug, Default)]
pub struct CodexStop {
    signal: tokio_util::sync::CancellationToken,
    /// The spawned Codex's process group, from its spawn until its reap.
    /// The spawn and [`Self::stop`] hold this lock, so a stop either finds
    /// the group or keeps Codex from starting.
    group: std::sync::Arc<Mutex<Option<StopGroup>>>,
}

impl CodexStop {
    pub fn new() -> Self {
        Self::default()
    }

    /// Stops the run: on Unix the Codex process group is killed before this
    /// returns, and a run that has not spawned Codex yet never does. The run
    /// itself then reaps the child (and on Windows kills its tree).
    pub fn stop(&self) {
        let group = lock_group(&self.group);
        self.signal.cancel();
        #[cfg(unix)]
        if let Some(group) = group.as_ref().and_then(std::sync::Weak::upgrade) {
            kill_group(&group);
        }
        // Hold the lock through the cancel on every platform.
        drop(group);
    }

    fn is_stopped(&self) -> bool {
        self.signal.is_cancelled()
    }

    /// Clear after reap; the shared child lock already revoked signal authority.
    fn reaped(&self) {
        *lock_group(&self.group) = None;
    }
}

#[cfg(unix)]
type RunnerGroup = std::sync::Arc<crate::worker_process::OwnedProcessGroup<tokio::process::Child>>;
#[cfg(unix)]
type StopGroup = std::sync::Weak<crate::worker_process::OwnedProcessGroup<tokio::process::Child>>;
#[cfg(not(unix))]
type StopGroup = crate::worker_process::LaunchIdentity;
#[cfg(unix)]
type RunnerChild = RunnerGroup;
#[cfg(not(unix))]
type RunnerChild = tokio::process::Child;

fn lock_group(group: &Mutex<Option<StopGroup>>) -> std::sync::MutexGuard<'_, Option<StopGroup>> {
    group
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(unix)]
fn kill_group(group: &RunnerGroup) {
    if let Err(error) = group.kill() {
        eprintln!("[codex-runner] refuse process group kill: {error}");
    }
}

async fn wait_child(child: &mut RunnerChild) -> std::io::Result<std::process::ExitStatus> {
    #[cfg(unix)]
    {
        child.wait_async().await
    }
    #[cfg(not(unix))]
    {
        child.wait().await
    }
}

fn child_id(child: &RunnerChild) -> Option<u32> {
    #[cfg(unix)]
    {
        Some(child.pid())
    }
    #[cfg(not(unix))]
    {
        child.id()
    }
}

impl CodexEnvironment {
    pub fn detect() -> Result<Self, CodexRunError> {
        let codex_home = match std::env::var_os("CODEX_HOME") {
            Some(home) if !home.is_empty() => PathBuf::from(home),
            _ => dirs::home_dir()
                .ok_or_else(|| CodexRunError::Io {
                    context: "locate the Codex sessions directory".to_string(),
                    source: std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "neither CODEX_HOME nor a home directory is set",
                    ),
                })?
                .join(".codex"),
        };
        Ok(Self {
            search_path: child_path(),
            sessions_root: codex_home.join("sessions"),
            child_env: None,
            before_spawn: None,
            stop: None,
        })
    }
}

/// Mirrors `harness::claude::extra_bin_dirs` (private there).
fn extra_bin_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        dirs.push(home.join(".local/bin"));
        dirs.push(home.join(".cargo/bin"));
    }
    dirs.push(PathBuf::from("/opt/homebrew/bin"));
    dirs.push(PathBuf::from("/usr/local/bin"));
    dirs
}

/// Mirrors `harness::claude::child_path`: the inherited PATH plus the usual
/// install dirs.
fn child_path() -> OsString {
    let mut entries: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    for dir in extra_bin_dirs() {
        if !entries.contains(&dir) {
            entries.push(dir);
        }
    }
    std::env::join_paths(entries).unwrap_or_default()
}

fn codex_program_names() -> &'static [&'static str] {
    if cfg!(windows) {
        &["codex.exe", "codex.cmd", "codex"]
    } else {
        &["codex"]
    }
}

fn resolve_codex(search_path: &OsString) -> Result<PathBuf, CodexRunError> {
    std::env::split_paths(search_path)
        .flat_map(|dir| codex_program_names().iter().map(move |name| dir.join(name)))
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| CodexRunError::CodexNotFound {
            search_path: search_path.to_string_lossy().into_owned(),
        })
}

/// The child's PATH: `search_path` plus the directory holding `codex`, so a
/// Node shim installed by nvm finds the `node` next to it.
fn child_search_path(search_path: &OsString, program: &Path) -> OsString {
    let mut entries: Vec<PathBuf> = std::env::split_paths(search_path).collect();
    if let Some(dir) = program.parent() {
        if !entries.iter().any(|entry| entry == dir) {
            entries.push(dir.to_path_buf());
        }
    }
    std::env::join_paths(entries).unwrap_or_else(|_| search_path.clone())
}

/// Runs Codex with the detected environment. Sends `Started`, `Activity`
/// and finally `Completed` or `Failed` on `progress`.
pub async fn run(
    run: CodexRun,
    progress: mpsc::UnboundedSender<CodexRunEvent>,
) -> Result<CodexRunOutcome, CodexRunError> {
    let log = LogWriter::new(run.log_path.clone());
    run_with_log(run, progress, log).await
}

/// Run with a caller-owned log handle, so desktop shutdown can flush and close
/// in-process logging while leaving the external child running.
pub async fn run_with_log(
    run: CodexRun,
    progress: mpsc::UnboundedSender<CodexRunEvent>,
    log: LogWriter,
) -> Result<CodexRunOutcome, CodexRunError> {
    match CodexEnvironment::detect() {
        Ok(environment) => run_with_log_environment(run, progress, &environment, log).await,
        Err(error) => {
            send(
                &progress,
                CodexRunEvent::Failed {
                    message: error.to_string(),
                },
            );
            Err(error)
        }
    }
}

/// [`run`] with an explicit environment (tests use a fake `codex` and a
/// temporary sessions root).
pub async fn run_with(
    run: CodexRun,
    progress: mpsc::UnboundedSender<CodexRunEvent>,
    environment: &CodexEnvironment,
) -> Result<CodexRunOutcome, CodexRunError> {
    let log = LogWriter::new(run.log_path.clone());
    run_with_log_environment(run, progress, environment, log).await
}

async fn run_with_log_environment(
    run: CodexRun,
    progress: mpsc::UnboundedSender<CodexRunEvent>,
    environment: &CodexEnvironment,
    log: LogWriter,
) -> Result<CodexRunOutcome, CodexRunError> {
    let result = run_inner(&run, &progress, environment, &log).await;
    match &result {
        Ok(_) => send(&progress, CodexRunEvent::Completed),
        Err(error) => send(
            &progress,
            CodexRunEvent::Failed {
                message: error.to_string(),
            },
        ),
    }
    result
}

/// Progress is advisory: a caller that dropped its receiver no longer wants
/// it, and the outcome is still returned.
fn send(progress: &mpsc::UnboundedSender<CodexRunEvent>, event: CodexRunEvent) {
    let _ = progress.send(event);
}

async fn run_inner(
    run: &CodexRun,
    progress: &mpsc::UnboundedSender<CodexRunEvent>,
    environment: &CodexEnvironment,
    log: &LogWriter,
) -> Result<CodexRunOutcome, CodexRunError> {
    if run.effort == Some(crate::workers::ReasoningEffort::Max) {
        return Err(CodexRunError::Io {
            context: "configure Codex effort".into(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Codex does not support max effort; use low, medium, high or xhigh",
            ),
        });
    }
    let program = resolve_codex(&environment.search_path)?;
    let git = git_state(&run.cwd, environment).await?;
    let last_message_path = run.log_path.with_extension("last.md");
    let (args, stdin_text) = codex_args(run, &last_message_path);

    log.open()?;

    let mut command = tokio::process::Command::new(&program);
    scope_env(&mut command, environment);
    command
        .args(&args)
        .current_dir(&run.cwd)
        .env(
            "PATH",
            child_search_path(&environment.search_path, &program),
        )
        .stdin(if stdin_text.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for var in GIT_LOCATION_VARS {
        command.env_remove(var);
    }
    // After the preflight's git, which can run repository hooks.
    if let Some(BeforeSpawn(check)) = &environment.before_spawn {
        check(&run.cwd).map_err(|message| CodexRunError::Refused { message })?;
    }
    // Its own process group lets a time limit or stop end descendants too.
    let mut child = spawn_unless_stopped(
        &mut command,
        environment.stop.as_ref(),
        run.time_limit.is_some() || environment.stop.is_some(),
    )
    .map_err(|error| match error {
        None => CodexRunError::Stopped,
        Some(source) => CodexRunError::Io {
            context: format!("start {} in {}", program.display(), run.cwd.display()),
            source,
        },
    })?;
    #[cfg(unix)]
    let (stdin, stdout, stderr) = (child.take_stdin(), child.take_stdout(), child.take_stderr());
    #[cfg(not(unix))]
    let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let stdout = stdout.ok_or_else(|| missing_pipe("stdout"))?;
    let stderr = stderr.ok_or_else(|| missing_pipe("stderr"))?;

    let write_stdin = async {
        match (stdin, stdin_text) {
            (Some(mut stdin), Some(text)) => {
                stdin.write_all(text.as_bytes()).await?;
                stdin.shutdown().await
            }
            _ => Ok(()),
        }
    };
    let read_stdout = async {
        let mut stream = StreamState::default();
        let mut approval_rejected = false;
        for_each_line(stdout, |line| {
            log.append(line)?;
            approval_rejected |= is_approval_rejection(line);
            for event in stream.handle_line(line) {
                send(progress, event);
            }
            Ok(())
        })
        .await?;
        Ok::<_, CodexRunError>((stream, approval_rejected))
    };
    let read_stderr = async {
        let mut tail = StderrTail::default();
        let mut approval_rejected = false;
        for_each_line(stderr, |line| {
            log.append(&serde_json::json!({"type": "gitterm.stderr", "line": line}).to_string())?;
            approval_rejected |= is_approval_rejection_message(line);
            tail.push(line);
            Ok(())
        })
        .await?;
        Ok::<_, CodexRunError>((tail, approval_rejected))
    };
    let child_id = child_id(&child);
    let work = async {
        let streams = tokio::join!(write_stdin, read_stdout, read_stderr);
        (streams, wait_child(&mut child).await)
    };
    let limited = async move {
        match run.time_limit {
            None => Some(work.await),
            Some(limit) => tokio::time::timeout(limit, work).await.ok(),
        }
    };
    let finished = match &environment.stop {
        None => limited.await,
        Some(stop) => tokio::select! {
            finished = limited => finished,
            () = stop.signal.cancelled() => {
                stop_process_tree(&mut child, child_id).await;
                stop.reaped();
                log.append(&serde_json::json!({"type": "gitterm.stopped"}).to_string())?;
                return Err(CodexRunError::Stopped);
            }
        },
    };
    let Some(((stdin_result, stream, stderr_tail), status)) = finished else {
        let limit = run.time_limit.unwrap_or_default();
        stop_process_tree(&mut child, child_id).await;
        if let Some(stop) = &environment.stop {
            stop.reaped();
        }
        log.append(
            &serde_json::json!({
                "type": "gitterm.time_limit",
                "limit_seconds": limit.as_secs(),
            })
            .to_string(),
        )?;
        return Err(CodexRunError::TimeLimit { limit });
    };
    if let Some(stop) = &environment.stop {
        stop.reaped();
    }
    let status = status.map_err(|source| CodexRunError::Io {
        context: "wait for codex to exit".to_string(),
        source,
    })?;
    let (stream, stdout_approval_rejected) = stream?;
    let (stderr_tail, stderr_approval_rejected) = stderr_tail?;
    let stderr_tail = stderr_tail.into_string();

    if stdout_approval_rejected || stderr_approval_rejected {
        return Err(CodexRunError::ApprovalRequired);
    }

    if !status.success() {
        return Err(CodexRunError::NonZeroExit {
            status: describe_status(&status),
            stderr_tail,
        });
    }
    stdin_result.map_err(|source| CodexRunError::Io {
        context: "write the brief to codex's stdin".to_string(),
        source,
    })?;
    if !stream.turn_completed {
        let mut reason = "codex exited without turn.completed".to_string();
        if let Some(event) = &stream.terminal_error {
            reason.push_str(&format!(" (last error event: {event})"));
        }
        return Err(CodexRunError::IncompleteStream {
            reason,
            stderr_tail,
        });
    }
    let Some(thread_id) = stream.thread_id.clone() else {
        return Err(CodexRunError::IncompleteStream {
            reason: "codex completed without thread.started".to_string(),
            stderr_tail,
        });
    };
    let final_text = match stream.final_text.clone() {
        Some(text) => text,
        None => std::fs::read_to_string(&last_message_path).map_err(|source| {
            CodexRunError::IncompleteStream {
                reason: format!(
                    "codex completed without a final agent message, and {} is unreadable: {source}",
                    last_message_path.display()
                ),
                stderr_tail: stderr_tail.clone(),
            }
        })?,
    };

    let reviewer = Reviewer {
        harness: CODEX_HARNESS.to_string(),
        model: run.model.clone(),
        conversation_id: Some(thread_id.clone()),
    };
    match &run.kind {
        CodexRunKind::Review(target) => {
            let review = review_from_sources(
                &thread_id,
                &final_text,
                &environment.sessions_root,
                &run.cwd,
                reviewer,
                Utc::now(),
            );
            Ok(CodexRunOutcome {
                thread_id,
                final_text,
                result: DelegationResult {
                    handoff: None,
                    findings: Some(review.findings),
                    reviewed: Some(ReviewedState {
                        head: git.head,
                        dirty: git.dirty,
                        target_description: describe_target(target),
                    }),
                },
                findings_source: Some(review.source),
                rollout_note: review.rollout_note,
                usage: stream.usage,
                skipped_lines: stream.skipped_lines,
            })
        }
        CodexRunKind::Consult { brief } => {
            if final_text.trim().is_empty() {
                return Err(CodexRunError::IncompleteStream {
                    reason: "codex completed the consult with an empty final message".to_string(),
                    stderr_tail,
                });
            }
            Ok(CodexRunOutcome {
                thread_id,
                result: DelegationResult {
                    handoff: Some(consult_handoff(brief, &final_text, Utc::now())),
                    findings: None,
                    reviewed: Some(ReviewedState {
                        head: git.head,
                        dirty: git.dirty,
                        target_description: "consult".to_string(),
                    }),
                },
                final_text,
                findings_source: None,
                rollout_note: None,
                usage: stream.usage,
                skipped_lines: stream.skipped_lines,
            })
        }
    }
}

/// Spawns `command` unless `stop` has been signalled (`Err(None)`), and
/// records the child's process group, under the lock [`CodexStop::stop`]
/// takes.
fn spawn_unless_stopped(
    command: &mut tokio::process::Command,
    stop: Option<&CodexStop>,
    grouped: bool,
) -> Result<RunnerChild, Option<std::io::Error>> {
    #[cfg(unix)]
    if grouped {
        command.process_group(0);
    }
    spawn_unless_stopped_with(stop, grouped, || command.spawn())
}

fn spawn_unless_stopped_with(
    stop: Option<&CodexStop>,
    grouped: bool,
    spawn: impl FnOnce() -> std::io::Result<tokio::process::Child>,
) -> Result<RunnerChild, Option<std::io::Error>> {
    let mut group = stop.map(|stop| lock_group(&stop.group));
    if stop.is_some_and(CodexStop::is_stopped) {
        return Err(None);
    }
    let child = spawn().map_err(Some)?;
    #[cfg(unix)]
    let child = std::sync::Arc::new(crate::worker_process::OwnedProcessGroup::new(
        child, grouped,
    ));
    #[cfg(unix)]
    if let Some(group) = group.as_mut() {
        **group = Some(std::sync::Arc::downgrade(&child));
    }
    #[cfg(not(unix))]
    let _ = (&mut group, grouped);
    Ok(child)
}

/// Kills Codex at its time limit or on a stop: its process group on Unix
/// (it was started as the group leader), its process tree on Windows, then
/// reaps the child. Failures are logged; the run ends as stopped either way.
async fn stop_process_tree(child: &mut RunnerChild, child_id: Option<u32>) {
    #[cfg(unix)]
    kill_group(child);
    #[cfg(windows)]
    if let Some(pid) = child_id {
        match tokio::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .output()
            .await
        {
            Ok(output) if output.status.success() => {}
            Ok(output) => eprintln!(
                "[codex-runner] could not kill process tree {pid}: {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
            Err(error) => {
                eprintln!("[codex-runner] could not run taskkill for process tree {pid}: {error}")
            }
        }
    }
    #[cfg(not(windows))]
    let _ = child_id;
    #[cfg(unix)]
    let reaped = wait_child(child).await.map(|_| ());
    #[cfg(not(unix))]
    let reaped = child.kill().await;
    if let Err(error) = reaped {
        if error.kind() != std::io::ErrorKind::InvalidInput {
            eprintln!("[codex-runner] could not kill codex: {error}");
        }
    }
}

fn is_approval_rejection(line: &str) -> bool {
    let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else {
        return false;
    };

    match event.get("type").and_then(serde_json::Value::as_str) {
        Some("gitterm.stderr") => event
            .get("line")
            .and_then(serde_json::Value::as_str)
            .is_some_and(is_approval_rejection_message),
        Some("item.completed") => {
            let Some(item) = event.get("item") else {
                return false;
            };
            match item.get("type").and_then(serde_json::Value::as_str) {
                Some("mcp_tool_call") => item
                    .get("error")
                    .and_then(|error| error.get("message"))
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|message| {
                        message.contains("interactive approval is unavailable in exec mode")
                    }),
                Some("command_execution")
                    if item.get("status").and_then(serde_json::Value::as_str) == Some("failed")
                        && item.get("exit_code").is_none_or(serde_json::Value::is_null) =>
                {
                    item.get("aggregated_output")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(is_approval_rejection_message)
                }
                _ => false,
            }
        }
        _ => false,
    }
}

fn is_approval_rejection_message(message: &str) -> bool {
    message.contains("command execution approval is not supported in exec mode")
        || message.contains("interactive approval is unavailable in exec mode")
        || (message.contains("Rejected(") && message.contains("approval request failed"))
}

fn missing_pipe(name: &str) -> CodexRunError {
    CodexRunError::Io {
        context: format!("capture codex {name}"),
        source: std::io::Error::other("the pipe was not created"),
    }
}

fn describe_status(status: &std::process::ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("exited with code {code}"),
        None => format!("terminated without an exit code ({status})"),
    }
}

/// The command line after the program, and the text to pipe to stdin.
pub(crate) fn codex_args(
    run: &CodexRun,
    last_message_path: &Path,
) -> (Vec<OsString>, Option<String>) {
    let mut args: Vec<OsString> = vec!["exec".into()];
    let mut stdin_text = None;
    match &run.kind {
        CodexRunKind::Review(target) => {
            args.push("review".into());
            match &target.focus {
                // `[PROMPT]` and a target flag are mutually exclusive (clap
                // error, rc 2), so a focused review states the target in its
                // custom instructions, read from stdin via `-`.
                Some(focus) => stdin_text = Some(focused_review_prompt(&target.mode, focus)),
                None => args.extend(target_flags(&target.mode)),
            }
        }
        CodexRunKind::Consult { brief } => {
            // A consult advises; it must not edit the checkout.
            args.extend(["--sandbox".into(), "read-only".into()]);
            stdin_text = Some(brief.clone());
        }
    }
    args.extend(["-c".into(), "approval_policy=\"never\"".into()]);
    if let Some(guidelines) = &run.guidelines {
        args.extend(
            crate::runner_guidelines::codex_args(guidelines)
                .into_iter()
                .map(OsString::from),
        );
    }
    if let Some(effort) = run.effort {
        args.push("-c".into());
        args.push(effort.codex_config_value().into());
    }
    args.push("--json".into());
    args.push("-o".into());
    args.push(last_message_path.as_os_str().to_os_string());
    if let Some(model) = &run.model {
        args.push("-m".into());
        args.push(model.into());
    }
    if stdin_text.is_some() {
        args.push("-".into());
    }
    (args, stdin_text)
}

fn target_flags(mode: &ReviewTargetMode) -> Vec<OsString> {
    match mode {
        ReviewTargetMode::Uncommitted => vec!["--uncommitted".into()],
        ReviewTargetMode::Base { reference } => vec!["--base".into(), reference.into()],
        ReviewTargetMode::Commit { sha } => vec!["--commit".into(), sha.into()],
    }
}

fn focused_review_prompt(mode: &ReviewTargetMode, focus: &str) -> String {
    let scope = match mode {
        ReviewTargetMode::Uncommitted => {
            "the staged, unstaged and untracked changes against HEAD".to_string()
        }
        ReviewTargetMode::Base { reference } => format!(
            "the changes between the merge base with `{reference}` and the working tree, \
             including uncommitted changes"
        ),
        ReviewTargetMode::Commit { sha } => {
            format!("the changes introduced by commit `{sha}`")
        }
    };
    format!("Review {scope}.\n\nFocus: {}", focus.trim())
}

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

#[derive(Debug, Clone)]
pub struct LogWriter {
    path: PathBuf,
    file: std::sync::Arc<Mutex<Option<std::fs::File>>>,
    closed: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl LogWriter {
    /// No filesystem work until the runner opens the log off the UI thread.
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            file: Default::default(),
            closed: Default::default(),
        }
    }

    fn io_error(&self, source: std::io::Error) -> CodexRunError {
        CodexRunError::Io {
            context: format!("access the Codex log {}", self.path.display()),
            source,
        }
    }

    fn open(&self) -> Result<(), CodexRunError> {
        let mut file = self
            .file
            .lock()
            .map_err(|_| self.io_error(std::io::Error::other("log lock poisoned")))?;
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) || file.is_some() {
            return Ok(());
        }
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| self.io_error(error))?;
        }
        *file = Some(
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
                .map_err(|error| self.io_error(error))?,
        );
        Ok(())
    }

    /// Stop admission immediately; close() can then run on a bounded worker.
    pub fn stop_writing(&self) {
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Flush and close every clone's writer. Closing before open is permanent.
    /// Further appends are discarded so closing never stops the child runner.
    pub fn close(&self) -> Result<(), CodexRunError> {
        self.stop_writing();
        let mut slot = self
            .file
            .lock()
            .map_err(|_| self.io_error(std::io::Error::other("log lock poisoned")))?;
        if let Some(mut file) = slot.take() {
            file.flush().map_err(|error| self.io_error(error))?;
        }
        Ok(())
    }

    fn append(&self, line: &str) -> Result<(), CodexRunError> {
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(());
        }
        let mut file = self
            .file
            .lock()
            .map_err(|_| self.io_error(std::io::Error::other("log lock poisoned")))?;
        if !self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            if let Some(file) = file.as_mut() {
                writeln!(file, "{line}").map_err(|error| self.io_error(error))?;
            }
        }
        Ok(())
    }
}

/// Reads lines (lossy UTF-8, without the newline) until EOF.
async fn for_each_line<R, F>(reader: R, mut on_line: F) -> Result<(), CodexRunError>
where
    R: AsyncRead + Unpin,
    F: FnMut(&str) -> Result<(), CodexRunError>,
{
    let mut reader = BufReader::new(reader);
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        let read = reader
            .read_until(b'\n', &mut buffer)
            .await
            .map_err(|source| CodexRunError::Io {
                context: "read codex output".to_string(),
                source,
            })?;
        if read == 0 {
            return Ok(());
        }
        let text = String::from_utf8_lossy(&buffer);
        on_line(text.trim_end_matches(['\n', '\r']))?;
    }
}

/// Keeps the last [`STDERR_TAIL_BYTES`] of stderr.
#[derive(Debug, Default)]
struct StderrTail {
    text: String,
}

impl StderrTail {
    fn push(&mut self, line: &str) {
        self.text.push_str(line);
        self.text.push('\n');
        if self.text.len() > STDERR_TAIL_BYTES * 2 {
            self.trim();
        }
    }

    fn trim(&mut self) {
        if self.text.len() <= STDERR_TAIL_BYTES {
            return;
        }
        let mut start = self.text.len() - STDERR_TAIL_BYTES;
        while !self.text.is_char_boundary(start) {
            start += 1;
        }
        self.text.drain(..start);
    }

    fn into_string(mut self) -> String {
        self.trim();
        self.text.trim_end().to_string()
    }
}

/// The parts of `codex exec --json` stdout the runner relies on (§8):
/// `thread.started.thread_id`, the last `agent_message` text,
/// `turn.completed` and its usage. Item ids and command output are ignored.
#[derive(Debug, Default)]
struct StreamState {
    thread_id: Option<String>,
    final_text: Option<String>,
    usage: Option<CodexUsage>,
    turn_completed: bool,
    /// A `turn.failed` or `error` event, verbatim (truncated).
    terminal_error: Option<String>,
    skipped_lines: usize,
    announced_items: HashSet<String>,
}

#[derive(Debug, Deserialize)]
struct StreamLine {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    thread_id: Option<String>,
    #[serde(default)]
    item: Option<StreamItem>,
    #[serde(default)]
    usage: Option<CodexUsage>,
}

#[derive(Debug, Deserialize)]
struct StreamItem {
    #[serde(default)]
    id: Option<String>,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    command: Option<String>,
}

impl StreamState {
    fn handle_line(&mut self, line: &str) -> Vec<CodexRunEvent> {
        if line.trim().is_empty() {
            return Vec::new();
        }
        let Ok(parsed) = serde_json::from_str::<StreamLine>(line) else {
            self.skipped_lines += 1;
            return Vec::new();
        };
        match parsed.kind.as_str() {
            "thread.started" => match parsed.thread_id {
                Some(thread_id) => {
                    self.thread_id = Some(thread_id.clone());
                    vec![CodexRunEvent::Started { thread_id }]
                }
                None => {
                    self.skipped_lines += 1;
                    Vec::new()
                }
            },
            "item.started" | "item.completed" => {
                let Some(item) = parsed.item else {
                    self.skipped_lines += 1;
                    return Vec::new();
                };
                if item.kind == "agent_message" {
                    if parsed.kind == "item.completed" {
                        if let Some(text) = item.text {
                            self.final_text = Some(text);
                        }
                    }
                    return Vec::new();
                }
                // Announce each item once, when it is first seen.
                if let Some(id) = &item.id {
                    if !self.announced_items.insert(id.clone()) {
                        return Vec::new();
                    }
                }
                activity_label(&item)
                    .map(|description| vec![CodexRunEvent::Activity { description }])
                    .unwrap_or_default()
            }
            "turn.completed" => {
                self.turn_completed = true;
                self.usage = parsed.usage;
                Vec::new()
            }
            "turn.failed" | "error" => {
                self.terminal_error = Some(truncate_chars(line, TERMINAL_EVENT_MAX_CHARS));
                Vec::new()
            }
            _ => Vec::new(),
        }
    }
}

/// A short label for an item. Only `command_execution` has verified fields
/// (§8); other item types are named by their type.
fn activity_label(item: &StreamItem) -> Option<String> {
    let label = match item.kind.as_str() {
        "command_execution" => {
            let command = item.command.as_deref()?;
            let inner = unwrap_shell(command);
            let first_line = inner.lines().next().unwrap_or(inner).trim();
            if first_line.is_empty() {
                return None;
            }
            first_line.to_string()
        }
        "reasoning" => "Thinking".to_string(),
        other => other.replace('_', " "),
    };
    Some(truncate_chars(&label, ACTIVITY_MAX_CHARS))
}

/// `/bin/zsh -lc 'git diff'` -> `git diff`.
fn unwrap_shell(command: &str) -> &str {
    for flag in [" -lc ", " -c "] {
        if let Some((shell, rest)) = command.split_once(flag) {
            if shell.starts_with('/') && !shell.contains(' ') {
                let rest = rest.trim();
                for quote in ['\'', '"'] {
                    if let Some(inner) = rest
                        .strip_prefix(quote)
                        .and_then(|value| value.strip_suffix(quote))
                    {
                        return inner;
                    }
                }
                return rest;
            }
        }
    }
    command
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    truncated.push('\u{2026}');
    truncated
}

struct GitState {
    head: String,
    dirty: bool,
}

/// An explicit child environment replaces the inherited one; callers set
/// PATH and remove the git location variables after this.
fn scope_env(command: &mut tokio::process::Command, environment: &CodexEnvironment) {
    if let Some(env) = &environment.child_env {
        command.env_clear();
        command.envs(env.iter().map(|(name, value)| (name, value)));
    }
}

async fn git_state(cwd: &Path, environment: &CodexEnvironment) -> Result<GitState, CodexRunError> {
    let head = git_output(cwd, &["rev-parse", "HEAD"], environment).await?;
    let status = git_output(cwd, &["status", "--porcelain"], environment).await?;
    Ok(GitState {
        head: head.trim().to_string(),
        dirty: !status.trim().is_empty(),
    })
}

async fn git_output(
    cwd: &Path,
    args: &[&str],
    environment: &CodexEnvironment,
) -> Result<String, CodexRunError> {
    let mut command = tokio::process::Command::new("git");
    scope_env(&mut command, environment);
    if environment.child_env.is_some() {
        // A cleared environment has no PATH to find git with.
        command.env("PATH", &environment.search_path);
        // A scoped run's checkout must not run its own fsmonitor hook, which
        // could move the checkout before Codex starts there.
        command.args(["-c", "core.fsmonitor=false"]);
    }
    command.args(args).current_dir(cwd).stdin(Stdio::null());
    if environment.stop.is_some() {
        // A stopped run that is dropped (the host's abort fallback) ends
        // its preflight's git too.
        command.kill_on_drop(true);
    }
    for var in GIT_LOCATION_VARS {
        command.env_remove(var);
    }
    let output = match &environment.stop {
        Some(stop) => stopped_git_output(&mut command, stop)
            .await?
            .map_err(|source| CodexRunError::Git {
                cwd: cwd.to_path_buf(),
                message: format!("could not run `git {}`: {source}", args.join(" ")),
            })?,
        None => command
            .output()
            .await
            .map_err(|source| CodexRunError::Git {
                cwd: cwd.to_path_buf(),
                message: format!("could not run `git {}`: {source}", args.join(" ")),
            })?,
    };
    if !output.status.success() {
        return Err(CodexRunError::Git {
            cwd: cwd.to_path_buf(),
            message: format!(
                "`git {}` {}: {}",
                args.join(" "),
                describe_status(&output.status),
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Runs a preflight git as its own process group, recorded with `stop` so a
/// stop kills git and what git started (a filter program, a hook). A stop
/// ends the run as `Stopped` once the group is killed and git is reaped. The
/// outer error is the stop; the inner one is git failing to run.
async fn stopped_git_output(
    command: &mut tokio::process::Command,
    stop: &CodexStop,
) -> Result<std::io::Result<std::process::Output>, CodexRunError> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match spawn_unless_stopped(command, Some(stop), true) {
        Ok(child) => child,
        Err(None) => return Err(CodexRunError::Stopped),
        Err(Some(source)) => return Ok(Err(source)),
    };
    let child_id = child_id(&child);
    #[cfg(unix)]
    let (stdout, stderr) = (child.take_stdout(), child.take_stderr());
    #[cfg(not(unix))]
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let work = async {
        let (out, err) = tokio::join!(read_all(stdout), read_all(stderr));
        let status = wait_child(&mut child).await;
        Ok::<_, std::io::Error>(std::process::Output {
            status: status?,
            stdout: out?,
            stderr: err?,
        })
    };
    let result = tokio::select! {
        result = work => Some(result),
        () = stop.signal.cancelled() => None,
    };
    // Both branches can be ready when a stop kills git before this task is
    // polled again; a requested stop wins over git's (killed) exit.
    let stopped = result.is_none() || stop.signal.is_cancelled();
    if stopped {
        stop_process_tree(&mut child, child_id).await;
    }
    stop.reaped();
    if stopped {
        Err(CodexRunError::Stopped)
    } else {
        Ok(result.expect("not stopped"))
    }
}

async fn read_all(pipe: Option<impl AsyncRead + Unpin>) -> std::io::Result<Vec<u8>> {
    let mut buffer = Vec::new();
    if let Some(mut pipe) = pipe {
        tokio::io::AsyncReadExt::read_to_end(&mut pipe, &mut buffer).await?;
    }
    Ok(buffer)
}

/// Finds `rollout-*-<thread_id>.jsonl` in the `YYYY/MM/DD` directories of
/// the last [`ROLLOUT_SEARCH_DAYS`] days (local and UTC calendars, since the
/// directory follows Codex's local start time). Missing day directories are
/// skipped.
pub fn find_rollout(
    sessions_root: &Path,
    thread_id: &str,
    now: DateTime<Utc>,
) -> std::io::Result<Option<PathBuf>> {
    // Step back calendar days, not 24-hour spans: a 25-hour day (the
    // daylight saving change) would otherwise skip a local date.
    let local_today = now.with_timezone(&Local).date_naive();
    let utc_today = now.date_naive();
    let mut days: Vec<NaiveDate> = Vec::new();
    for offset in 0..ROLLOUT_SEARCH_DAYS {
        for day in [
            local_today - Duration::days(offset),
            utc_today - Duration::days(offset),
        ] {
            if !days.contains(&day) {
                days.push(day);
            }
        }
    }
    for day in days {
        let dir = sessions_root
            .join(format!("{:04}", day.year()))
            .join(format!("{:02}", day.month()))
            .join(format!("{:02}", day.day()));
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(std::io::Error::new(
                    error.kind(),
                    format!("read {}: {error}", dir.display()),
                ))
            }
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if is_rollout_for(&name, thread_id) {
                return Ok(Some(entry.path()));
            }
        }
    }
    Ok(None)
}

/// `rollout-<YYYY-MM-DDTHH-MM-SS>-<thread_id>.jsonl`. The start time must
/// be digits, `-` and `T`, so `other-<thread_id>` never matches.
fn is_rollout_for(file_name: &str, thread_id: &str) -> bool {
    let Some(stem) = file_name
        .strip_prefix("rollout-")
        .and_then(|rest| rest.strip_suffix(".jsonl"))
        .and_then(|rest| rest.strip_suffix(thread_id))
        .and_then(|rest| rest.strip_suffix('-'))
    else {
        return false;
    };
    !stem.is_empty()
        && stem
            .chars()
            .all(|character| character.is_ascii_digit() || character == '-' || character == 'T')
}

struct ReviewFromSources {
    findings: ReviewFindings,
    source: FindingsSource,
    rollout_note: Option<String>,
}

/// The §8 fallback chain: rollout, then the rendered final message, which
/// `review_findings_from_text` itself falls back to as an unstructured
/// summary.
fn review_from_sources(
    thread_id: &str,
    final_text: &str,
    sessions_root: &Path,
    repo_root: &Path,
    reviewer: Reviewer,
    now: DateTime<Utc>,
) -> ReviewFromSources {
    let rollout_note = match find_rollout(sessions_root, thread_id, now) {
        Ok(Some(path)) => match std::fs::read_to_string(&path) {
            Ok(rollout) => {
                match review_findings_from_rollout(&rollout, repo_root, reviewer.clone()) {
                    Ok(findings) => {
                        return ReviewFromSources {
                            findings,
                            source: FindingsSource::Rollout(path),
                            rollout_note: None,
                        }
                    }
                    Err(error) => format!("{}: {error}", path.display()),
                }
            }
            Err(error) => format!("read {}: {error}", path.display()),
        },
        Ok(None) => format!(
            "no rollout for thread {thread_id} under {} in the last {ROLLOUT_SEARCH_DAYS} days",
            sessions_root.display()
        ),
        Err(error) => format!("search for the rollout of thread {thread_id}: {error}"),
    };
    ReviewFromSources {
        findings: review_findings_from_text(final_text, repo_root, reviewer),
        source: FindingsSource::FinalMessage,
        rollout_note: Some(rollout_note),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConsultSection {
    Decisions,
    NextSteps,
    Blockers,
}

impl ConsultSection {
    fn heading(self) -> &'static str {
        match self {
            Self::Decisions => "Decisions",
            Self::NextSteps => "Next steps",
            Self::Blockers => "Blockers",
        }
    }
}

/// The consult handoff: the final message is the summary. When the brief
/// names one of the headings `Decisions`, `Next steps` or `Blockers`, the
/// matching sections of the reply are read into lists and the summary is
/// the text before the first of them.
fn consult_handoff(brief: &str, final_text: &str, now: DateTime<Utc>) -> TaskHandoff {
    let requested: Vec<ConsultSection> = CONSULT_SECTIONS
        .into_iter()
        .filter(|section| brief.contains(section.heading()))
        .collect();
    let mut handoff = TaskHandoff {
        summary: final_text.trim().to_string(),
        decisions: Vec::new(),
        next_steps: Vec::new(),
        blockers: Vec::new(),
        updated_by_session_id: None,
        updated_at: now.to_rfc3339(),
    };
    if requested.is_empty() {
        return handoff;
    }

    let mut preamble: Vec<&str> = Vec::new();
    let mut current: Option<Option<ConsultSection>> = None;
    for line in final_text.lines() {
        if let Some(heading) = heading_text(line) {
            current = Some(
                requested
                    .iter()
                    .copied()
                    .find(|section| heading == section.heading()),
            );
            continue;
        }
        match current {
            None => preamble.push(line),
            Some(Some(section)) => {
                let item = strip_list_marker(line.trim());
                if !item.is_empty() {
                    match section {
                        ConsultSection::Decisions => handoff.decisions.push(item.to_string()),
                        ConsultSection::NextSteps => handoff.next_steps.push(item.to_string()),
                        ConsultSection::Blockers => handoff.blockers.push(item.to_string()),
                    }
                }
            }
            // A section the brief did not ask for: not summary, not a list.
            Some(None) => {}
        }
    }
    let preamble = preamble.join("\n").trim().to_string();
    if !preamble.is_empty() {
        handoff.summary = preamble;
    }
    handoff
}

/// `## Decisions`, `**Decisions**`, `Decisions:` -> `Decisions`. Returns
/// `None` for lines that are not headings.
fn heading_text(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix('#') {
        let text = rest.trim_start_matches('#').trim();
        return Some(text.trim_end_matches(':').trim());
    }
    if let Some(inner) = trimmed
        .strip_prefix("**")
        .and_then(|value| value.strip_suffix("**"))
    {
        return Some(inner.trim().trim_end_matches(':').trim());
    }
    let without_colon = trimmed.strip_suffix(':')?;
    CONSULT_SECTIONS
        .iter()
        .any(|section| without_colon == section.heading())
        .then_some(without_colon)
}

fn strip_list_marker(line: &str) -> &str {
    for marker in ["- ", "* ", "\u{2022} "] {
        if let Some(rest) = line.strip_prefix(marker) {
            return rest.trim();
        }
    }
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 {
        if let Some(rest) = line[digits..]
            .strip_prefix(". ")
            .or_else(|| line[digits..].strip_prefix(") "))
        {
            return rest.trim();
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::ReviewVerdict;

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/fixtures/codex");
    const REVIEW_STREAMS: [&str; 6] = [
        "uncommitted",
        "base",
        "commit",
        "schema",
        "ephemeral",
        "clean",
    ];

    fn fixture(name: &str) -> String {
        let path = Path::new(FIXTURES).join(name);
        std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("read fixture {}: {error}", path.display()))
    }

    fn parse_stream(text: &str) -> (StreamState, Vec<CodexRunEvent>) {
        let mut state = StreamState::default();
        let mut events = Vec::new();
        for line in text.lines() {
            events.extend(state.handle_line(line));
        }
        (state, events)
    }

    fn reviewer(thread_id: &str) -> Reviewer {
        Reviewer {
            harness: CODEX_HARNESS.to_string(),
            model: None,
            conversation_id: Some(thread_id.to_string()),
        }
    }

    fn fixture_thread_id(name: &str) -> String {
        parse_stream(&fixture(&format!("review-{name}.jsonl")))
            .0
            .thread_id
            .expect("fixture has a thread id")
    }

    fn day_dir(root: &Path, day: NaiveDate) -> PathBuf {
        root.join(format!("{:04}", day.year()))
            .join(format!("{:02}", day.month()))
            .join(format!("{:02}", day.day()))
    }

    fn plant_rollout(root: &Path, day: NaiveDate, thread_id: &str, content: &str) -> PathBuf {
        let dir = day_dir(root, day);
        std::fs::create_dir_all(&dir).expect("create day dir");
        let path = dir.join(format!("rollout-2026-10-08T10-44-19-{thread_id}.jsonl"));
        std::fs::write(&path, content).expect("write rollout");
        path
    }

    #[test]
    fn stream_parser_reads_every_review_fixture() {
        for name in REVIEW_STREAMS {
            let stream = fixture(&format!("review-{name}.jsonl"));
            let (state, events) = parse_stream(&stream);
            let thread_id = state.thread_id.clone().expect("thread id");
            assert_eq!(thread_id.len(), 36, "{name}: {thread_id}");
            assert_eq!(
                events.first(),
                Some(&CodexRunEvent::Started {
                    thread_id: thread_id.clone()
                }),
                "{name}"
            );
            let activities: Vec<&str> = events
                .iter()
                .filter_map(|event| match event {
                    CodexRunEvent::Activity { description } => Some(description.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(activities.len(), 3, "{name}: {activities:?}");
            for description in &activities {
                assert!(!description.is_empty(), "{name}");
                assert!(
                    !description.starts_with("/bin/zsh"),
                    "{name}: {description}"
                );
                assert!(description.chars().count() <= ACTIVITY_MAX_CHARS, "{name}");
            }
            assert!(state.turn_completed, "{name}");
            assert_eq!(state.usage, Some(CodexUsage::default()), "{name}");
            assert_eq!(state.skipped_lines, 0, "{name}");
            let final_text = state.final_text.clone().expect("final text");
            assert!(!final_text.trim().is_empty(), "{name}");
            if !matches!(name, "schema" | "ephemeral") {
                assert_eq!(
                    final_text,
                    fixture(&format!("review-{name}.last.md")),
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn stream_parser_counts_unparseable_lines_and_keeps_going() {
        let stream = fixture("review-uncommitted.jsonl");
        let mut lines: Vec<&str> = stream.lines().collect();
        lines.insert(1, "not json");
        lines.insert(3, "{\"no_type\":true}");
        lines.insert(4, "");
        let (state, _) = parse_stream(&lines.join("\n"));
        assert_eq!(state.skipped_lines, 2);
        assert!(state.turn_completed);
        assert!(state.final_text.is_some());
    }

    #[test]
    fn stream_parser_records_terminal_error_events_without_completing() {
        let (state, _) = parse_stream(
            "{\"type\":\"thread.started\",\"thread_id\":\"t\"}\n{\"type\":\"turn.failed\",\"error\":{}}",
        );
        assert!(!state.turn_completed);
        assert!(state
            .terminal_error
            .as_deref()
            .is_some_and(|event| event.contains("turn.failed")));
    }

    #[test]
    fn activity_labels_unwrap_the_shell() {
        assert_eq!(
            unwrap_shell("/bin/zsh -lc 'git diff HEAD'"),
            "git diff HEAD"
        );
        assert_eq!(
            unwrap_shell("/bin/bash -c \"python3 -B x.py\""),
            "python3 -B x.py"
        );
        assert_eq!(unwrap_shell("git status"), "git status");
    }

    #[test]
    fn find_rollout_searches_the_last_three_days_only() {
        let root = tempfile::tempdir().expect("tempdir");
        let now = Utc::now();
        let today = now.with_timezone(&Local).date_naive();
        let recent = plant_rollout(root.path(), today - Duration::days(2), "thread-a", "{}");
        plant_rollout(root.path(), today - Duration::days(5), "thread-old", "{}");
        plant_rollout(root.path(), today, "other-thread-a", "{}");

        assert_eq!(
            find_rollout(root.path(), "thread-a", now).expect("search"),
            Some(recent)
        );
        assert_eq!(
            find_rollout(root.path(), "thread-old", now).expect("search"),
            None
        );
        assert_eq!(
            find_rollout(root.path(), "missing", now).expect("search"),
            None
        );
        let empty = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            find_rollout(&empty.path().join("absent"), "thread-a", now).expect("search"),
            None
        );
    }

    #[test]
    fn review_prefers_the_rollout() {
        let root = tempfile::tempdir().expect("tempdir");
        let thread_id = fixture_thread_id("base");
        let now = Utc::now();
        let path = plant_rollout(
            root.path(),
            now.with_timezone(&Local).date_naive(),
            &thread_id,
            &fixture("review-base.rollout.jsonl"),
        );
        let review = review_from_sources(
            &thread_id,
            &fixture("review-base.last.md"),
            root.path(),
            Path::new("/scratch/repo"),
            reviewer(&thread_id),
            now,
        );
        assert_eq!(review.source, FindingsSource::Rollout(path));
        assert_eq!(review.rollout_note, None);
        assert!(review.findings.structured);
        assert_eq!(review.findings.verdict, ReviewVerdict::NeedsChanges);
        assert_eq!(review.findings.findings.len(), 3);
        assert!(review.findings.findings[0].confidence.is_some());
        assert_eq!(
            review.findings.reviewer.conversation_id.as_deref(),
            Some(thread_id.as_str())
        );
    }

    #[test]
    fn review_falls_back_to_the_rendered_text_then_the_whole_text() {
        let root = tempfile::tempdir().expect("tempdir");
        let now = Utc::now();
        let thread_id = fixture_thread_id("base");

        let missing = review_from_sources(
            &thread_id,
            &fixture("review-base.last.md"),
            root.path(),
            Path::new("/scratch/repo"),
            reviewer(&thread_id),
            now,
        );
        assert_eq!(missing.source, FindingsSource::FinalMessage);
        assert!(missing
            .rollout_note
            .as_deref()
            .is_some_and(|note| note.contains("no rollout")));
        assert!(missing.findings.structured);
        assert_eq!(missing.findings.findings.len(), 3);
        // Text findings carry no confidence: proves the rollout was not used.
        assert!(missing.findings.findings[0].confidence.is_none());
        assert_eq!(
            missing.findings.findings[0].file.as_deref(),
            Some(Path::new("stats.py"))
        );

        plant_rollout(
            root.path(),
            now.with_timezone(&Local).date_naive(),
            &thread_id,
            "not json\n",
        );
        let corrupt = review_from_sources(
            &thread_id,
            "Looks fine overall, but see my notes in prose.",
            root.path(),
            Path::new("/scratch/repo"),
            reviewer(&thread_id),
            now,
        );
        assert_eq!(corrupt.source, FindingsSource::FinalMessage);
        assert!(corrupt
            .rollout_note
            .as_deref()
            .is_some_and(|note| note.contains("not JSON")));
        assert!(!corrupt.findings.structured);
        assert!(corrupt.findings.findings.is_empty());
        assert_eq!(
            corrupt.findings.summary,
            "Looks fine overall, but see my notes in prose."
        );
    }

    #[test]
    fn consult_without_requested_sections_keeps_the_whole_message() {
        let text = "It is a terminal.\n\n## Decisions\n- none";
        let handoff = consult_handoff(
            "In two sentences, what does this repository do?",
            text,
            Utc::now(),
        );
        assert_eq!(handoff.summary, text);
        assert!(handoff.decisions.is_empty());
        assert!(handoff.next_steps.is_empty());
        assert!(handoff.blockers.is_empty());
    }

    #[test]
    fn consult_reads_the_sections_the_brief_asked_for() {
        let brief = "Assess the plan. Answer with sections Decisions, Next steps and Blockers.";
        let text = "Use option B.\nIt is smaller.\n\n## Decisions\n- Take option B\n- Keep the store\n\n**Next steps:**\n1. Write S3\n2) Wire S4\n\nBlockers:\n* Caller identity\n\n## Appendix\nignored";
        let handoff = consult_handoff(brief, text, Utc::now());
        assert_eq!(handoff.summary, "Use option B.\nIt is smaller.");
        assert_eq!(handoff.decisions, vec!["Take option B", "Keep the store"]);
        assert_eq!(handoff.next_steps, vec!["Write S3", "Wire S4"]);
        assert_eq!(handoff.blockers, vec!["Caller identity"]);
    }

    #[test]
    fn stderr_tail_keeps_the_last_two_kilobytes() {
        let mut tail = StderrTail::default();
        for index in 0..500 {
            tail.push(&format!("line {index} \u{00e9}"));
        }
        let text = tail.into_string();
        assert!(text.len() <= STDERR_TAIL_BYTES);
        assert!(text.ends_with("line 499 \u{00e9}"));
    }

    #[tokio::test]
    async fn max_effort_is_refused_before_direct_codex_execution() {
        let (progress, _events) = mpsc::unbounded_channel();
        let run = CodexRun {
            kind: CodexRunKind::Consult {
                brief: "synthetic".into(),
            },
            cwd: PathBuf::from("/nonexistent"),
            model: None,
            guidelines: None,
            effort: Some(crate::workers::ReasoningEffort::Max),
            time_limit: None,
            log_path: PathBuf::from("/nonexistent/log.jsonl"),
        };
        let env = CodexEnvironment {
            search_path: OsString::new(),
            sessions_root: PathBuf::from("/nonexistent"),
            child_env: None,
            before_spawn: None,
            stop: None,
        };
        let error = run_with(run, progress, &env).await.unwrap_err();
        assert!(error
            .to_string()
            .contains("Codex does not support max effort"));
    }

    #[test]
    fn args_map_targets_focus_and_consults() {
        let last = Path::new("/logs/d1.last.md");
        let review = |mode, focus: Option<&str>| CodexRun {
            kind: CodexRunKind::Review(ReviewTarget {
                mode,
                focus: focus.map(str::to_string),
            }),
            cwd: PathBuf::from("/repo"),
            model: None,
            guidelines: None,
            effort: None,
            time_limit: None,
            log_path: PathBuf::from("/logs/d1.jsonl"),
        };
        let strings = |args: Vec<OsString>| -> Vec<String> {
            args.into_iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect()
        };

        let (args, stdin) = codex_args(&review(ReviewTargetMode::Uncommitted, None), last);
        assert_eq!(
            strings(args),
            [
                "exec",
                "review",
                "--uncommitted",
                "-c",
                "approval_policy=\"never\"",
                "--json",
                "-o",
                "/logs/d1.last.md"
            ]
        );
        assert_eq!(stdin, None);

        let (args, _) = codex_args(
            &review(
                ReviewTargetMode::Base {
                    reference: "main".into(),
                },
                None,
            ),
            last,
        );
        assert_eq!(
            &strings(args)[..6],
            [
                "exec",
                "review",
                "--base",
                "main",
                "-c",
                "approval_policy=\"never\""
            ]
        );

        let (args, _) = codex_args(
            &review(
                ReviewTargetMode::Commit {
                    sha: "abc123".into(),
                },
                None,
            ),
            last,
        );
        assert_eq!(
            &strings(args)[..6],
            [
                "exec",
                "review",
                "--commit",
                "abc123",
                "-c",
                "approval_policy=\"never\""
            ]
        );

        let (args, stdin) = codex_args(
            &review(ReviewTargetMode::Uncommitted, Some("error handling")),
            last,
        );
        assert_eq!(
            strings(args),
            [
                "exec",
                "review",
                "-c",
                "approval_policy=\"never\"",
                "--json",
                "-o",
                "/logs/d1.last.md",
                "-"
            ]
        );
        let stdin = stdin.expect("focused review prompt");
        assert!(stdin.contains("untracked changes against HEAD"));
        assert!(stdin.ends_with("Focus: error handling"));

        let consult = CodexRun {
            kind: CodexRunKind::Consult {
                brief: "Why?".into(),
            },
            cwd: PathBuf::from("/repo"),
            model: Some("gpt-6-astra".into()),
            guidelines: None,
            effort: None,
            time_limit: None,
            log_path: PathBuf::from("/logs/d1.jsonl"),
        };
        let (args, stdin) = codex_args(&consult, last);
        assert_eq!(
            strings(args),
            [
                "exec",
                "--sandbox",
                "read-only",
                "-c",
                "approval_policy=\"never\"",
                "--json",
                "-o",
                "/logs/d1.last.md",
                "-m",
                "gpt-6-astra",
                "-"
            ]
        );
        assert_eq!(stdin.as_deref(), Some("Why?"));

        // The guidelines go in as one `-c` override before the output flags.
        let guided = CodexRun {
            guidelines: Some(crate::runner_guidelines::Guidelines {
                path: PathBuf::from("/cfg/agent-guidelines.md"),
                text: "Be brief.\n".into(),
            }),
            ..review(ReviewTargetMode::Uncommitted, None)
        };
        let (args, _) = codex_args(&guided, last);
        assert_eq!(
            strings(args),
            [
                "exec",
                "review",
                "--uncommitted",
                "-c",
                "approval_policy=\"never\"",
                "-c",
                r#"developer_instructions="Be brief.\n""#,
                "--json",
                "-o",
                "/logs/d1.last.md"
            ]
        );
    }

    #[cfg(unix)]
    mod process {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        struct FakeCodex {
            dir: tempfile::TempDir,
            repo: tempfile::TempDir,
            sessions: tempfile::TempDir,
        }

        impl FakeCodex {
            /// A `codex` script that records its argv and stdin, prints
            /// `stdout`, writes a benign stderr line and exits with `code`.
            fn new(stdout: &str, code: i32) -> Self {
                Self::with_stderr(
                    stdout,
                    code,
                    "ERROR codex_models_manager::manager: failed to refresh available models: request timed out\n",
                )
            }

            fn with_stderr(stdout: &str, code: i32, stderr: &str) -> Self {
                let dir = tempfile::tempdir().expect("tempdir");
                let stdout_path = dir.path().join("stdout.jsonl");
                std::fs::write(&stdout_path, stdout).expect("write stdout fixture");
                let stderr_path = dir.path().join("stderr.txt");
                std::fs::write(&stderr_path, stderr).expect("write stderr fixture");
                let script = format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{dir}/args'\ncat > '{dir}/stdin'\ncat '{out}'\ncat '{stderr}' >&2\nexit {code}\n",
                    dir = dir.path().display(),
                    out = stdout_path.display(),
                    stderr = stderr_path.display(),
                );
                let program = dir.path().join("codex");
                std::fs::write(&program, script).expect("write fake codex");
                std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
                    .expect("chmod fake codex");
                Self {
                    dir,
                    repo: scratch_repo(),
                    sessions: tempfile::tempdir().expect("tempdir"),
                }
            }

            /// A `codex` that starts a long `sleep` (recording its pid) and
            /// waits for it, past any test's time limit.
            fn hanging() -> Self {
                let fake = Self::new("", 0);
                let script = format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{dir}/args'\necho '{{\"type\":\"thread.started\",\"thread_id\":\"thread-slow\"}}'\nsleep 30 &\necho $! > '{dir}/sleep.pid'\nwait\n",
                    dir = fake.dir.path().display(),
                );
                std::fs::write(fake.dir.path().join("codex"), script).expect("write fake codex");
                fake
            }

            fn environment(&self) -> CodexEnvironment {
                CodexEnvironment {
                    search_path: std::env::join_paths([
                        self.dir.path(),
                        Path::new("/bin"),
                        Path::new("/usr/bin"),
                    ])
                    .expect("join paths"),
                    sessions_root: self.sessions.path().to_path_buf(),
                    child_env: None,
                    before_spawn: None,
                    stop: None,
                }
            }

            fn run(&self, kind: CodexRunKind) -> CodexRun {
                CodexRun {
                    kind,
                    cwd: self.repo.path().to_path_buf(),
                    model: None,
                    guidelines: None,
                    effort: None,
                    time_limit: None,
                    log_path: self.dir.path().join("logs").join("d1.jsonl"),
                }
            }

            fn recorded(&self, name: &str) -> String {
                std::fs::read_to_string(self.dir.path().join(name)).expect("recorded file")
            }
        }

        fn git(repo: &Path, args: &[&str]) -> String {
            let mut command = std::process::Command::new("git");
            for var in GIT_LOCATION_VARS {
                command.env_remove(var);
            }
            for (var, value) in [
                ("GIT_AUTHOR_NAME", "Test"),
                ("GIT_AUTHOR_EMAIL", "test@example.com"),
                ("GIT_COMMITTER_NAME", "Test"),
                ("GIT_COMMITTER_EMAIL", "test@example.com"),
            ] {
                command.env(var, value);
            }
            let output = command
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .current_dir(repo)
                .output()
                .expect("run git");
            assert!(output.status.success(), "git {args:?}: {output:?}");
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        }

        fn scratch_repo() -> tempfile::TempDir {
            let repo = tempfile::tempdir().expect("tempdir");
            git(repo.path(), &["init", "-q"]);
            std::fs::write(repo.path().join("stats.py"), "x = 1\n").expect("write");
            git(repo.path(), &["add", "."]);
            git(repo.path(), &["commit", "-q", "-m", "init"]);
            std::fs::write(repo.path().join("stats.py"), "x = 2\n").expect("write");
            repo
        }

        async fn run_collect(
            fake: &FakeCodex,
            run: CodexRun,
        ) -> (Result<CodexRunOutcome, CodexRunError>, Vec<CodexRunEvent>) {
            let (sender, mut receiver) = mpsc::unbounded_channel();
            let result = run_with(run, sender, &fake.environment()).await;
            let mut events = Vec::new();
            while let Ok(event) = receiver.try_recv() {
                events.push(event);
            }
            (result, events)
        }

        /// The variables `file` (one `env` dump) holds, without the ones
        /// `/bin/sh` adds itself.
        fn recorded_env(file: &Path) -> Vec<(String, String)> {
            let mut env: Vec<(String, String)> = std::fs::read_to_string(file)
                .expect("recorded env")
                .lines()
                .filter_map(|line| line.split_once('='))
                .filter(|(name, _)| !matches!(*name, "PWD" | "OLDPWD" | "SHLVL" | "_"))
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect();
            env.sort();
            env
        }

        #[tokio::test]
        async fn explicit_child_env_replaces_the_inherited_one_for_codex_and_git() {
            let fake = FakeCodex::new("", 0);
            // Codex records its environment too.
            let script = format!(
                "#!/bin/sh\nenv > '{dir}/codex.env'\nprintf '%s\\n' \"$@\" > '{dir}/args'\ncat > '{dir}/stdin'\n",
                dir = fake.dir.path().display(),
            );
            std::fs::write(fake.dir.path().join("codex"), script).expect("write fake codex");
            // A `git` ahead of the real one records the preflight's
            // environment, then runs the real git.
            let real_git = std::process::Command::new("sh")
                .args(["-c", "command -v git"])
                .output()
                .expect("find git");
            let real_git = String::from_utf8(real_git.stdout).expect("utf-8");
            let git_script = format!(
                "#!/bin/sh\nenv > '{dir}/git.env'\nexec '{git}' \"$@\"\n",
                dir = fake.dir.path().display(),
                git = real_git.trim(),
            );
            let wrapper = fake.dir.path().join("git");
            std::fs::write(&wrapper, git_script).expect("write git wrapper");
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))
                .expect("chmod git wrapper");
            let mut environment = fake.environment();
            let ceiling = fake.repo.path().parent().expect("repo parent");
            environment.child_env = Some(vec![
                ("HOME".into(), "/fixture/home".into()),
                ("GIT_CEILING_DIRECTORIES".into(), ceiling.into()),
                // Location variables are removed even when given.
                ("GIT_DIR".into(), "/elsewhere/.git".into()),
                ("PATH".into(), "/ignored".into()),
            ]);
            let (sender, _receiver) = mpsc::unbounded_channel();
            let run = fake.run(CodexRunKind::Consult {
                brief: "Scoped.".to_string(),
            });
            let _ = run_with(run, sender, &environment).await;
            let expected = |path: &OsString| {
                let mut env = vec![
                    (
                        "GIT_CEILING_DIRECTORIES".to_string(),
                        ceiling.display().to_string(),
                    ),
                    ("HOME".to_string(), "/fixture/home".to_string()),
                    ("PATH".to_string(), path.to_string_lossy().into_owned()),
                ];
                env.sort();
                env
            };
            let program = fake.dir.path().join("codex");
            assert_eq!(
                recorded_env(&fake.dir.path().join("codex.env")),
                expected(&child_search_path(&environment.search_path, &program))
            );
            assert_eq!(
                recorded_env(&fake.dir.path().join("git.env")),
                expected(&environment.search_path)
            );
        }

        /// The fake's search path with the real git's directory added.
        fn with_real_git(fake: &FakeCodex) -> CodexEnvironment {
            let real_git = std::process::Command::new("sh")
                .args(["-c", "command -v git"])
                .output()
                .expect("find git");
            let real_git = PathBuf::from(String::from_utf8(real_git.stdout).expect("utf-8").trim());
            let mut environment = fake.environment();
            let mut path: Vec<PathBuf> = std::env::split_paths(&environment.search_path).collect();
            path.push(real_git.parent().expect("git dir").to_path_buf());
            environment.search_path = std::env::join_paths(path).expect("join paths");
            environment.child_env = Some(vec![("HOME".into(), fake.dir.path().into())]);
            environment
        }

        #[tokio::test]
        async fn scoped_preflight_never_runs_the_checkouts_fsmonitor_hook() {
            let fake = FakeCodex::new("", 0);
            let marker = fake.dir.path().join("fsmonitor-ran");
            let hook = fake.dir.path().join("fsmonitor-hook");
            std::fs::write(
                &hook,
                format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
            )
            .expect("write hook");
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))
                .expect("chmod hook");
            git(
                fake.repo.path(),
                &["config", "core.fsmonitor", hook.to_str().expect("utf-8")],
            );
            // A plain `git status` runs it.
            git(fake.repo.path(), &["status", "--porcelain"]);
            assert!(marker.exists(), "the fixture hook runs under plain git");
            std::fs::remove_file(&marker).expect("reset marker");

            let (sender, _receiver) = mpsc::unbounded_channel();
            let run = fake.run(CodexRunKind::Consult {
                brief: "Scoped.".to_string(),
            });
            let _ = run_with(run, sender, &with_real_git(&fake)).await;
            assert!(
                fake.dir.path().join("args").exists(),
                "the preflight passed"
            );
            assert!(!marker.exists(), "the preflight ran the fsmonitor hook");
        }

        #[tokio::test]
        async fn before_spawn_runs_after_the_preflight_and_can_refuse() {
            let fake = FakeCodex::new("", 0);
            let mut environment = with_real_git(&fake);
            let seen = std::sync::Arc::new(Mutex::new(None));
            environment.before_spawn = Some(BeforeSpawn::new({
                let seen = seen.clone();
                move |cwd: &Path| {
                    *seen.lock().unwrap() = Some(cwd.to_path_buf());
                    Err("the checkout moved".to_string())
                }
            }));
            let (sender, _receiver) = mpsc::unbounded_channel();
            let run = fake.run(CodexRunKind::Consult {
                brief: "Refused.".to_string(),
            });
            let error = run_with(run, sender, &environment)
                .await
                .expect_err("refused");
            assert!(
                matches!(&error, CodexRunError::Refused { message } if message == "the checkout moved"),
                "{error:?}"
            );
            assert_eq!(seen.lock().unwrap().as_deref(), Some(fake.repo.path()));
            assert!(
                !fake.dir.path().join("args").exists(),
                "Codex started after a refusal"
            );
        }

        #[test]
        fn a_stop_kills_the_process_group_before_it_returns() {
            let fake = FakeCodex::hanging();
            let mut environment = fake.environment();
            let stop = CodexStop::new();
            environment.stop = Some(stop.clone());
            let run = fake.run(CodexRunKind::Consult {
                brief: "Until stopped.".to_string(),
            });
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            let (sender, _receiver) = mpsc::unbounded_channel();
            let _running = runtime.spawn(async move { run_with(run, sender, &environment).await });
            let pid_file = fake.dir.path().join("sleep.pid");
            runtime.block_on(async {
                for _ in 0..600 {
                    if std::fs::read_to_string(&pid_file).is_ok_and(|pid| pid.ends_with('\n')) {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            });
            let pid: i32 = fake
                .recorded("sleep.pid")
                .trim()
                .parse()
                .expect("sleep pid");
            stop.stop();
            // The run is never polled again: dropping it kills only its
            // direct child, so the descendant ends only if `stop` killed
            // the group.
            runtime.shutdown_timeout(std::time::Duration::ZERO);
            let gone = (0..300).any(|_| {
                // SAFETY: signal 0 only checks that the process exists.
                let alive = unsafe { libc::kill(pid, 0) } == 0;
                if alive {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                !alive
            });
            assert!(gone, "sleep {pid} outlived the stop");
        }

        struct Descendant(crate::worker_process::LaunchIdentity);
        impl Drop for Descendant {
            fn drop(&mut self) {
                let _ = crate::worker_process::kill_owned_process(&self.0);
            }
        }

        async fn exited_leader_run(timeout: bool, preflight: bool) {
            let fake = FakeCodex::new("", 0);
            let script = format!(
                "#!/bin/sh\ntrap '' HUP\n/bin/sleep 30 &\necho $! > '{dir}/sleep.pid'\nwhile [ ! -f '{dir}/release' ]; do /bin/sleep 0.01; done\nexit 0\n",
                dir = fake.dir.path().display(),
            );
            let program = fake
                .dir
                .path()
                .join(if preflight { "git" } else { "codex" });
            std::fs::write(&program, script).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
            let mut environment = fake.environment();
            environment.child_env = Some(Vec::new());
            let stop = CodexStop::new();
            environment.stop = Some(stop.clone());
            let mut run = fake.run(CodexRunKind::Consult {
                brief: "Placeholder".into(),
            });
            if timeout {
                run.time_limit = Some(std::time::Duration::from_secs(5));
            }
            let (sender, _receiver) = mpsc::unbounded_channel();
            let mut running =
                tokio::spawn(async move { run_with(run, sender, &environment).await });
            let pid_file = fake.dir.path().join("sleep.pid");
            tokio::select! {
                () = wait_for_file(&pid_file, |text| text.ends_with('\n')) => {},
                early = &mut running => panic!("runner ended before fixture startup: {early:?}"),
            }
            let pid: u32 = fake.recorded("sleep.pid").trim().parse().unwrap();
            let _cleanup = Descendant(crate::worker_process::capture_identity(pid).unwrap());
            let group = lock_group(&stop.group)
                .as_ref()
                .and_then(std::sync::Weak::upgrade)
                .expect("owned group");
            std::fs::write(fake.dir.path().join("release"), "placeholder").unwrap();
            for _ in 0..100 {
                if group.exit_status().unwrap().is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert!(
                group.exit_status().unwrap().is_some(),
                "leader must exit before stop"
            );
            assert_eq!(
                unsafe { libc::kill(pid as i32, 0) },
                0,
                "descendant must outlive leader"
            );
            if !timeout {
                stop.stop();
            }
            let result = tokio::time::timeout(std::time::Duration::from_secs(10), running)
                .await
                .expect("bounded stop")
                .unwrap()
                .unwrap_err();
            if timeout {
                assert!(
                    matches!(result, CodexRunError::TimeLimit { .. }),
                    "{result:?}"
                );
            } else {
                assert!(matches!(result, CodexRunError::Stopped), "{result:?}");
            }
            for _ in 0..300 {
                if unsafe { libc::kill(pid as i32, 0) } == -1 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert_eq!(
                unsafe { libc::kill(pid as i32, 0) },
                -1,
                "descendant survived stop"
            );
            assert!(
                group.kill().is_err(),
                "reaped group must lose signal authority"
            );
        }

        #[tokio::test]
        async fn f1_runner_cancel_stops_descendant_when_leader_exits_before_capture() {
            let dir = tempfile::tempdir().unwrap();
            let mut command = tokio::process::Command::new("/bin/sh");
            command
                .args([
                    "-c",
                    "trap '' HUP; /bin/sleep 30 & echo $! > sleep.pid; exit 0",
                ])
                .current_dir(dir.path())
                .process_group(0);
            let stop = CodexStop::new();
            let mut descendant = None;
            let mut group = spawn_unless_stopped_with(Some(&stop), true, || {
                let child = command.spawn()?;
                let pid = child.id().unwrap();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                loop {
                    let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
                    assert_eq!(
                        unsafe {
                            libc::waitid(
                                libc::P_PID,
                                pid,
                                &mut info,
                                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                            )
                        },
                        0
                    );
                    if unsafe { info.si_pid() } != 0 {
                        break;
                    }
                    assert!(std::time::Instant::now() < deadline, "leader exit deadline");
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                let descendant_pid = std::fs::read_to_string(dir.path().join("sleep.pid"))
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
                descendant = Some(Descendant(
                    crate::worker_process::capture_identity(descendant_pid).unwrap(),
                ));
                // The leader is still unreaped, but macOS cannot rediscover its group.
                #[cfg(target_os = "macos")]
                assert_eq!(unsafe { libc::getpgid(pid as i32) }, -1);
                Ok(child)
            })
            .unwrap();
            let pid = descendant.as_ref().unwrap().0.pid;
            assert_eq!(unsafe { libc::kill(pid as i32, 0) }, 0);
            stop.stop();
            let leader = child_id(&group);
            stop_process_tree(&mut group, leader).await;
            stop.reaped();
            for _ in 0..500 {
                if unsafe { libc::kill(pid as i32, 0) } == -1 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert_eq!(
                unsafe { libc::kill(pid as i32, 0) },
                -1,
                "descendant survived cancellation after leader exited before capture"
            );
        }

        #[tokio::test]
        async fn normal_completion_does_not_implicitly_stop_a_detached_descendant() {
            let stream = concat!(
                "{\"type\":\"thread.started\",\"thread_id\":\"placeholder-thread\"}\n",
                "{\"type\":\"item.completed\",\"item\":{\"id\":\"item_0\",\"type\":\"agent_message\",\"text\":\"Placeholder\"}}\n",
                "{\"type\":\"turn.completed\"}\n",
            );
            let fake = FakeCodex::new(stream, 0);
            let program = fake.dir.path().join("codex");
            let script = std::fs::read_to_string(&program).unwrap().replace(
                "#!/bin/sh\n",
                &format!(
                    "#!/bin/sh\n/bin/sleep 30 >/dev/null 2>&1 &\necho $! > '{}/sleep.pid'\n",
                    fake.dir.path().display()
                ),
            );
            std::fs::write(program, script).unwrap();
            let mut environment = fake.environment();
            environment.stop = Some(CodexStop::new());
            let (sender, _receiver) = mpsc::unbounded_channel();
            let result = run_with(
                fake.run(CodexRunKind::Consult {
                    brief: "Placeholder".into(),
                }),
                sender,
                &environment,
            )
            .await;
            let pid: u32 = fake.recorded("sleep.pid").trim().parse().unwrap();
            let _cleanup = Descendant(
                crate::worker_process::capture_identity(pid)
                    .expect("normal completion leaves detached descendant alone"),
            );
            result.expect("normal run succeeds");
        }

        #[tokio::test]
        async fn f1_cancel_stops_descendant_after_leader_exits() {
            exited_leader_run(false, false).await;
        }

        #[tokio::test]
        async fn f1_timeout_stops_descendant_after_leader_exits() {
            exited_leader_run(true, false).await;
        }

        #[tokio::test]
        async fn f1_preflight_cancel_stops_descendant_after_git_leader_exits() {
            exited_leader_run(false, true).await;
        }

        /// A `git` that records its process group, answers `rev-parse`, and
        /// for `status` starts a background `sleep` (recording its pid)
        /// and waits. Needs a scoped environment so PATH finds it.
        fn with_fake_git(fake: &FakeCodex) -> CodexEnvironment {
            let script = format!(
                "#!/bin/sh\nps -o pgid= -p $$ | tr -d ' ' > '{dir}/git.pgid'\nfor arg in \"$@\"; do\n  case \"$arg\" in\n    rev-parse) echo 0123456789abcdef; exit 0;;\n    status) sleep 30 &\n      echo $! > '{dir}/git-sleep.pid'\n      wait;;\n  esac\ndone\n",
                dir = fake.dir.path().display(),
            );
            let program = fake.dir.path().join("git");
            std::fs::write(&program, script).expect("write fake git");
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
                .expect("chmod fake git");
            let mut environment = fake.environment();
            environment.child_env = Some(Vec::new());
            environment
        }

        async fn wait_for_file(path: &Path, complete: impl Fn(&str) -> bool) {
            for _ in 0..600 {
                if std::fs::read_to_string(path).is_ok_and(|text| complete(&text)) {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            panic!("{} never appeared", path.display());
        }

        #[tokio::test]
        async fn stop_during_preflight_kills_git_descendants() {
            let fake = FakeCodex::new("", 0);
            let mut environment = with_fake_git(&fake);
            let stop = CodexStop::new();
            environment.stop = Some(stop.clone());
            let run = fake.run(CodexRunKind::Consult {
                brief: "Stopped early.".to_string(),
            });
            let (sender, _receiver) = mpsc::unbounded_channel();
            let running = tokio::spawn(async move { run_with(run, sender, &environment).await });
            let pid_file = fake.dir.path().join("git-sleep.pid");
            wait_for_file(&pid_file, |pid| pid.ends_with('\n')).await;
            let pid: i32 = fake
                .recorded("git-sleep.pid")
                .trim()
                .parse()
                .expect("sleep pid");
            stop.stop();
            let error = tokio::time::timeout(std::time::Duration::from_secs(30), running)
                .await
                .expect("the stop ends the run")
                .expect("join")
                .expect_err("stopped");
            assert!(matches!(error, CodexRunError::Stopped), "{error:?}");
            let gone = (0..300).any(|_| {
                // SAFETY: signal 0 only checks that the process exists.
                let alive = unsafe { libc::kill(pid, 0) } == 0;
                if alive {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                !alive
            });
            assert!(gone, "git's sleep {pid} outlived the stop");
            assert!(
                !fake.dir.path().join("args").exists(),
                "Codex started after a stop"
            );
        }

        /// A stop that kills git while the runner isn't polled leaves both
        /// select branches ready; the run must still end as `Stopped`. The
        /// unbiased select picks either, so 20 rounds catch a regression.
        // Multi-thread: the runtime notices git's exit while this test, not
        // the runner, holds the thread, so both branches are ready together.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_stop_wins_when_git_has_already_exited() {
            for round in 0..20 {
                let fake = FakeCodex::new("", 0);
                let mut environment = with_fake_git(&fake);
                let stop = CodexStop::new();
                environment.stop = Some(stop.clone());
                let run = fake.run(CodexRunKind::Consult {
                    brief: "Stopped while parked.".to_string(),
                });
                let (sender, _receiver) = mpsc::unbounded_channel();
                let running = run_with(run, sender, &environment);
                tokio::pin!(running);
                let pid_file = fake.dir.path().join("git-sleep.pid");
                // Drive the run until git waits in `status`.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
                while !std::fs::read_to_string(&pid_file).is_ok_and(|pid| pid.ends_with('\n')) {
                    assert!(std::time::Instant::now() < deadline, "git never started");
                    let _ =
                        tokio::time::timeout(std::time::Duration::from_millis(20), &mut running)
                            .await;
                }
                let pid: i32 = fake
                    .recorded("git-sleep.pid")
                    .trim()
                    .parse()
                    .expect("sleep pid");
                // Kill the group without polling the run, and let git die.
                stop.stop();
                let gone = (0..300).any(|_| {
                    // SAFETY: signal 0 only checks that the process exists.
                    let alive = unsafe { libc::kill(pid, 0) } == 0;
                    if alive {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    !alive
                });
                assert!(gone, "round {round}: git's sleep {pid} outlived the stop");
                std::thread::sleep(std::time::Duration::from_millis(100));
                let error = tokio::time::timeout(std::time::Duration::from_secs(30), running)
                    .await
                    .expect("the stop ends the run")
                    .expect_err("stopped");
                assert!(
                    matches!(error, CodexRunError::Stopped),
                    "round {round}: {error:?}"
                );
            }
        }

        #[tokio::test]
        async fn the_preflight_leads_its_own_group_only_with_a_stop() {
            for (with_stop, same_group) in [(false, true), (true, false)] {
                let fake = FakeCodex::new("", 0);
                let mut environment = with_fake_git(&fake);
                if with_stop {
                    environment.stop = Some(CodexStop::new());
                }
                // Ends the run right after the preflight, before Codex.
                environment.before_spawn =
                    Some(BeforeSpawn::new(|_| Err("after the preflight".to_string())));
                let run = fake.run(CodexRunKind::Consult {
                    brief: "Refused.".to_string(),
                });
                let (sender, _receiver) = mpsc::unbounded_channel();
                // A fast fake git (it never waits in `status`).
                std::fs::write(
                    fake.dir.path().join("git"),
                    format!(
                        "#!/bin/sh\nps -o pgid= -p $$ | tr -d ' ' > '{}/git.pgid'\necho 0123456789abcdef\n",
                        fake.dir.path().display()
                    ),
                )
                .expect("rewrite fake git");
                let error = run_with(run, sender, &environment)
                    .await
                    .expect_err("refused");
                assert!(matches!(error, CodexRunError::Refused { .. }), "{error:?}");
                let pgid: i32 = fake.recorded("git.pgid").trim().parse().expect("pgid");
                // SAFETY: getpgrp has no preconditions.
                let ours = unsafe { libc::getpgrp() };
                assert_eq!(pgid == ours, same_group, "stop={with_stop} pgid={pgid}");
            }
        }

        #[tokio::test]
        async fn a_stop_kills_and_reaps_the_whole_process_tree() {
            let fake = FakeCodex::hanging();
            let mut environment = fake.environment();
            let stop = CodexStop::new();
            environment.stop = Some(stop.clone());
            let run = fake.run(CodexRunKind::Consult {
                brief: "Until stopped.".to_string(),
            });
            let log_path = run.log_path.clone();
            let (sender, _receiver) = mpsc::unbounded_channel();
            let running = tokio::spawn(async move { run_with(run, sender, &environment).await });
            let pid_file = fake.dir.path().join("sleep.pid");
            for _ in 0..600 {
                if std::fs::read_to_string(&pid_file).is_ok_and(|pid| pid.ends_with('\n')) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            let pid: i32 = fake
                .recorded("sleep.pid")
                .trim()
                .parse()
                .expect("sleep pid");
            stop.stop();
            let error = tokio::time::timeout(std::time::Duration::from_secs(30), running)
                .await
                .expect("the stop ends the run")
                .expect("join")
                .expect_err("stopped");
            assert!(matches!(error, CodexRunError::Stopped), "{error:?}");
            let log = std::fs::read_to_string(log_path).expect("log");
            assert!(log.lines().any(|line| line.contains("gitterm.stopped")));
            let gone = (0..300).any(|_| {
                // SAFETY: signal 0 only checks that the process exists.
                let alive = unsafe { libc::kill(pid, 0) } == 0;
                if alive {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                !alive
            });
            assert!(gone, "sleep {pid} outlived the stop");
        }

        #[tokio::test]
        async fn review_run_uses_the_rollout_and_logs_both_streams() {
            let fake = FakeCodex::new(&fixture("review-uncommitted.jsonl"), 0);
            let thread_id = fixture_thread_id("uncommitted");
            plant_rollout(
                fake.sessions.path(),
                Local::now().date_naive(),
                &thread_id,
                &fixture("review-uncommitted.rollout.jsonl"),
            );
            let head = git(fake.repo.path(), &["rev-parse", "HEAD"]);
            let run = fake.run(CodexRunKind::Review(ReviewTarget {
                mode: ReviewTargetMode::Uncommitted,
                focus: None,
            }));
            let log_path = run.log_path.clone();

            let (result, events) = run_collect(&fake, run).await;
            let outcome = result.expect("review succeeds despite stderr noise");

            assert_eq!(outcome.thread_id, thread_id);
            assert!(matches!(
                outcome.findings_source,
                Some(FindingsSource::Rollout(_))
            ));
            let findings = outcome.result.findings.expect("findings");
            assert!(findings.structured);
            assert_eq!(findings.findings.len(), 1);
            assert_eq!(
                outcome.result.reviewed,
                Some(ReviewedState {
                    head,
                    dirty: true,
                    target_description: "uncommitted changes".to_string(),
                })
            );
            assert!(outcome.result.handoff.is_none());

            let args = fake.recorded("args");
            let args: Vec<&str> = args.lines().collect();
            assert_eq!(
                &args[..7],
                [
                    "exec",
                    "review",
                    "--uncommitted",
                    "-c",
                    "approval_policy=\"never\"",
                    "--json",
                    "-o"
                ]
            );
            assert!(args[7].ends_with("d1.last.md"));

            assert_eq!(
                events.first(),
                Some(&CodexRunEvent::Started {
                    thread_id: thread_id.clone()
                })
            );
            assert_eq!(events.last(), Some(&CodexRunEvent::Completed));
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(event, CodexRunEvent::Activity { .. }))
                    .count(),
                3
            );

            let log = std::fs::read_to_string(log_path).expect("log");
            let log_lines: Vec<&str> = log.lines().collect();
            assert_eq!(log_lines.len(), 11, "10 stdout lines + 1 stderr line");
            assert!(log_lines.iter().any(
                |line| line.contains("gitterm.stderr") && line.contains("codex_models_manager")
            ));
        }

        #[tokio::test]
        async fn a_run_past_its_time_limit_is_stopped_not_crashed() {
            let fake = FakeCodex::hanging();
            let mut run = fake.run(CodexRunKind::Consult {
                brief: "Take your time.".to_string(),
            });
            run.effort = Some(crate::workers::ReasoningEffort::Medium);
            // Long enough for the fake to start and report its thread on a
            // loaded machine (5 s was not, with parallel builds running).
            run.time_limit = Some(std::time::Duration::from_secs(15));
            let log_path = run.log_path.clone();

            let started = std::time::Instant::now();
            let (result, events) = run_collect(&fake, run).await;
            assert!(
                started.elapsed() < std::time::Duration::from_secs(45),
                "the limit stops the run: {:?}",
                started.elapsed()
            );
            let error = result.expect_err("the run is stopped");
            assert!(error.is_time_limit(), "{error:?}");
            assert_eq!(
                error.to_string(),
                "stopped at the time limit (15.0 seconds); GitTerm ended the Codex run, it did \
                 not crash"
            );
            assert_eq!(
                events.first(),
                Some(&CodexRunEvent::Started {
                    thread_id: "thread-slow".to_string()
                })
            );
            assert!(matches!(
                events.last(),
                Some(CodexRunEvent::Failed { message }) if message.contains("time limit")
            ));
            let args = fake.recorded("args");
            assert!(args
                .lines()
                .any(|arg| arg == "model_reasoning_effort=\"medium\""));
            let log = std::fs::read_to_string(log_path).expect("log");
            assert!(log.lines().any(|line| line.contains("gitterm.time_limit")));

            // The whole process group went, not only the shim: the `sleep`
            // Codex started is gone too.
            let pid: i32 = fake
                .recorded("sleep.pid")
                .trim()
                .parse()
                .expect("sleep pid");
            let gone = (0..300).any(|_| {
                // SAFETY: signal 0 only checks that the process exists.
                let alive = unsafe { libc::kill(pid, 0) } == 0;
                if alive {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                !alive
            });
            assert!(gone, "sleep {pid} outlived the time limit");
            assert_eq!(
                describe_limit(std::time::Duration::from_secs(45 * 60)),
                "45 minutes"
            );
        }

        #[tokio::test]
        async fn consult_run_pipes_the_brief_and_returns_a_handoff() {
            let stream = concat!(
                "{\"type\":\"thread.started\",\"thread_id\":\"thread-consult\"}\n",
                "{\"type\":\"turn.started\"}\n",
                "{\"type\":\"item.completed\",\"item\":{\"id\":\"item_0\",\"type\":\"agent_message\",\"text\":\"It is a terminal. It has tabs.\"}}\n",
                "{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":12,\"output_tokens\":7}}\n",
            );
            let fake = FakeCodex::new(stream, 0);
            let head = git(fake.repo.path(), &["rev-parse", "HEAD"]);
            let mut run = fake.run(CodexRunKind::Consult {
                brief: "In two sentences, what does this repository do?".to_string(),
            });
            run.model = Some("gpt-6-astra".to_string());

            let (result, events) = run_collect(&fake, run).await;
            let outcome = result.expect("consult succeeds");

            let handoff = outcome.result.handoff.expect("handoff");
            assert_eq!(handoff.summary, "It is a terminal. It has tabs.");
            assert!(handoff.decisions.is_empty());
            assert!(outcome.result.findings.is_none());
            assert_eq!(outcome.result.reviewed.map(|state| state.head), Some(head));
            assert_eq!(
                outcome.usage,
                Some(CodexUsage {
                    input_tokens: 12,
                    output_tokens: 7,
                    ..CodexUsage::default()
                })
            );
            assert_eq!(
                fake.recorded("stdin"),
                "In two sentences, what does this repository do?"
            );
            let args = fake.recorded("args");
            let args: Vec<&str> = args.lines().collect();
            assert_eq!(
                &args[..6],
                [
                    "exec",
                    "--sandbox",
                    "read-only",
                    "-c",
                    "approval_policy=\"never\"",
                    "--json"
                ]
            );
            assert_eq!(&args[args.len() - 3..], ["-m", "gpt-6-astra", "-"]);
            assert_eq!(events.last(), Some(&CodexRunEvent::Completed));
        }

        #[tokio::test]
        async fn fallback_artifacts_preserve_exact_bytes_and_append_existing_logs() {
            let stream = concat!(
                "{\"type\":\"thread.started\",\"thread_id\":\"thread-artifact\"}\n",
                "{\"type\":\"turn.completed\"}\n",
            );
            let answer = "Summary\nA preserved answer.\n\nDecisions\n- Keep the format.\n";
            let fake = FakeCodex::with_stderr(stream, 0, "fixture stderr\n");
            std::fs::write(fake.dir.path().join("answer.md"), answer).unwrap();
            let script = format!(
                "#!/bin/sh\nwhile [ \"$#\" -gt 0 ]; do\n  if [ \"$1\" = '-o' ]; then shift; cat '{dir}/answer.md' > \"$1\"; fi\n  shift\ndone\ncat > /dev/null\ncat '{dir}/stdout.jsonl'\ncat '{dir}/stderr.txt' >&2\n",
                dir = fake.dir.path().display(),
            );
            std::fs::write(fake.dir.path().join("codex"), script).unwrap();
            let run = fake.run(CodexRunKind::Consult {
                brief: "Preserve artifacts.".into(),
            });
            let log_path = run.log_path.clone();
            std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
            std::fs::write(&log_path, "existing record\n").unwrap();
            let (result, events) = run_collect(&fake, run).await;
            assert_eq!(result.unwrap().final_text, answer);
            assert_eq!(events.last(), Some(&CodexRunEvent::Completed));
            assert_eq!(
                std::fs::read(log_path.with_extension("last.md")).unwrap(),
                answer.as_bytes()
            );
            let log = std::fs::read_to_string(log_path).unwrap();
            let appended = log.strip_prefix("existing record\n").unwrap();
            // The two pipes may interleave; each recorded line and newline is exact.
            assert!(appended.ends_with('\n'));
            let mut lines: Vec<_> = appended.split_inclusive('\n').collect();
            lines.sort_unstable();
            let mut expected: Vec<_> = stream.split_inclusive('\n').collect();
            expected.push("{\"line\":\"fixture stderr\",\"type\":\"gitterm.stderr\"}\n");
            expected.sort_unstable();
            assert_eq!(lines, expected);
        }

        #[tokio::test]
        async fn approval_rejections_in_the_recorded_log_fail_the_run() {
            let stream = concat!(
                "{\"type\":\"thread.started\",\"thread_id\":\"thread-consult\"}\n",
                "{\"type\":\"turn.started\"}\n",
                "{\"type\":\"item.completed\",\"item\":{\"id\":\"item_0\",\"type\":\"agent_message\",\"text\":\"No work performed.\"}}\n",
                "{\"type\":\"turn.completed\"}\n",
            );
            let fake = FakeCodex::with_stderr(
                stream,
                0,
                "command execution approval is not supported in exec mode\nRejected(\"approval request failed\")\n",
            );
            let run = fake.run(CodexRunKind::Consult {
                brief: "Review the implementation.".to_string(),
            });
            let log_path = run.log_path.clone();

            let (result, events) = run_collect(&fake, run).await;

            assert!(matches!(result, Err(CodexRunError::ApprovalRequired)));
            assert!(matches!(
                events.last(),
                Some(CodexRunEvent::Failed { message }) if message == APPROVAL_REJECTION
            ));
            let log = std::fs::read_to_string(log_path).expect("recorded log");
            assert!(log.contains("command execution approval is not supported in exec mode"));
            assert!(log.contains("Rejected(\\\"approval request failed\\\")"));
        }

        #[tokio::test]
        async fn rejection_text_in_successful_output_and_agent_text_does_not_fail() {
            let rejection = "command execution approval is not supported in exec mode; interactive approval is unavailable in exec mode";
            let stream = [
                serde_json::json!({"type":"thread.started", "thread_id":"thread-success"}).to_string(),
                serde_json::json!({"type":"turn.started"}).to_string(),
                serde_json::json!({
                    "type":"item.completed",
                    "item":{"id":"item_0", "type":"command_execution", "command":"git diff", "aggregated_output":rejection, "exit_code":0, "status":"completed"}
                }).to_string(),
                serde_json::json!({
                    "type":"item.completed",
                    "item":{"id":"item_1", "type":"agent_message", "text":rejection}
                }).to_string(),
                serde_json::json!({"type":"turn.completed"}).to_string(),
            ]
            .join("\n");
            let fake = FakeCodex::new(&stream, 0);
            let run = fake.run(CodexRunKind::Consult {
                brief: "Explain the result.".to_string(),
            });

            let (result, events) = run_collect(&fake, run).await;

            let outcome = result.expect("successful run must retain its result");
            assert_eq!(outcome.result.handoff.expect("handoff").summary, rejection);
            assert_eq!(events.last(), Some(&CodexRunEvent::Completed));
        }

        #[test]
        fn mcp_approval_error_message_is_a_rejection() {
            let event = serde_json::json!({
                "type":"item.completed",
                "item":{
                    "type":"mcp_tool_call",
                    "error":{"message":"interactive approval is unavailable in exec mode"},
                    "status":"failed"
                }
            });

            assert!(is_approval_rejection(&event.to_string()));
        }

        #[test]
        fn failed_command_without_exit_code_can_report_rejection() {
            let event = serde_json::json!({
                "type":"item.completed",
                "item":{
                    "type":"command_execution",
                    "aggregated_output":"Rejected(\"approval request failed\")",
                    "exit_code":null,
                    "status":"failed"
                }
            });

            assert!(is_approval_rejection(&event.to_string()));
        }

        #[test]
        fn recorded_stderr_event_carries_the_approval_rejection() {
            let event = serde_json::json!({
                "type":"gitterm.stderr",
                "line":"ERROR codex_app_server: command execution approval is not supported in exec mode"
            });

            assert!(is_approval_rejection(&event.to_string()));
        }

        #[tokio::test]
        async fn missing_codex_fails_before_spawning() {
            let fake = FakeCodex::new("", 0);
            let empty = tempfile::tempdir().expect("tempdir");
            let environment = CodexEnvironment {
                search_path: std::env::join_paths([empty.path()]).expect("join"),
                sessions_root: fake.sessions.path().to_path_buf(),
                child_env: None,
                before_spawn: None,
                stop: None,
            };
            let (sender, mut receiver) = mpsc::unbounded_channel();
            let result = run_with(
                fake.run(CodexRunKind::Consult {
                    brief: "hi".to_string(),
                }),
                sender,
                &environment,
            )
            .await;
            assert!(matches!(result, Err(CodexRunError::CodexNotFound { .. })));
            assert!(matches!(
                receiver.try_recv(),
                Ok(CodexRunEvent::Failed { message }) if message.contains("could not find the `codex`")
            ));
        }

        #[tokio::test]
        async fn non_zero_exit_fails_with_the_stderr_tail() {
            let fake = FakeCodex::new(&fixture("review-uncommitted.jsonl"), 3);
            let (result, events) = run_collect(
                &fake,
                fake.run(CodexRunKind::Review(ReviewTarget {
                    mode: ReviewTargetMode::Uncommitted,
                    focus: None,
                })),
            )
            .await;
            match result {
                Err(CodexRunError::NonZeroExit {
                    status,
                    stderr_tail,
                }) => {
                    assert_eq!(status, "exited with code 3");
                    assert!(stderr_tail.contains("codex_models_manager"));
                }
                other => panic!("expected NonZeroExit, got {other:?}"),
            }
            assert!(matches!(events.last(), Some(CodexRunEvent::Failed { .. })));
        }

        #[tokio::test]
        async fn a_stream_without_turn_completed_fails() {
            let stream = fixture("review-uncommitted.jsonl");
            let truncated: Vec<&str> = stream
                .lines()
                .filter(|line| !line.contains("turn.completed"))
                .collect();
            let fake = FakeCodex::new(&(truncated.join("\n") + "\nnot json\n"), 0);
            let (result, events) = run_collect(
                &fake,
                fake.run(CodexRunKind::Review(ReviewTarget {
                    mode: ReviewTargetMode::Uncommitted,
                    focus: None,
                })),
            )
            .await;
            assert!(
                matches!(&result, Err(CodexRunError::IncompleteStream { reason, .. }) if reason.contains("turn.completed")),
                "{result:?}"
            );
            assert!(matches!(events.last(), Some(CodexRunEvent::Failed { .. })));
        }

        #[tokio::test]
        async fn a_non_git_cwd_fails_before_spawning() {
            let fake = FakeCodex::new("", 0);
            let plain = tempfile::tempdir().expect("tempdir");
            let mut run = fake.run(CodexRunKind::Consult {
                brief: "hi".to_string(),
            });
            run.cwd = plain.path().to_path_buf();
            let (result, _) = run_collect(&fake, run).await;
            assert!(
                matches!(result, Err(CodexRunError::Git { .. })),
                "{result:?}"
            );
            assert!(!fake.dir.path().join("args").exists());
        }
    }
}

#[cfg(test)]
mod log_shutdown_tests {
    use super::*;

    #[test]
    fn close_flushes_the_log_and_prevents_appends_after_state_lock_release() {
        let dir = tempfile::tempdir().unwrap();
        let lock = crate::state_lock::StateLock::acquire(dir.path()).unwrap();
        let path = dir.path().join("delegation.jsonl");
        let log = LogWriter::new(path.clone());
        log.open().unwrap();
        log.append("before barrier").unwrap();
        let writer = log.clone();
        let (resume, after_release) = std::sync::mpsc::channel();
        let stream = std::thread::spawn(move || {
            after_release.recv().unwrap();
            for _ in 0..100 {
                writer.append("after lock release").unwrap();
            }
            writer.open().unwrap(); // Closed writers can never reopen.
            writer.append("after reopen attempt").unwrap();
        });
        log.close().unwrap();
        drop(lock);
        let _next_owner = crate::state_lock::StateLock::acquire(dir.path()).unwrap();
        resume.send(()).unwrap();
        stream.join().unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), "before barrier\n");
    }

    #[test]
    fn closing_before_runner_preflight_finishes_never_opens_a_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("not-created/delegation.jsonl");
        let log = LogWriter::new(path.clone());
        log.close().unwrap();
        log.open().unwrap();
        log.append("late preflight").unwrap();
        assert!(!path.parent().unwrap().exists());
    }
}
