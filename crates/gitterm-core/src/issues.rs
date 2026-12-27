//! Issue titles for the Work page's Issues section (TRU-203), read from
//! the user's own `linear` CLI, read-only.
//!
//! Which workspaces: `linear auth list` (its WORKSPACE column). Per key:
//! `linear api <query> --variable id=<KEY> --workspace <slug>`, trying first
//! the workspace that last resolved the key's prefix ([`try_order`]). One CLI call at a time, each within
//! [`CALL_TIMEOUT`]; a round reads at most [`ROUND_MAX_KEYS`] keys.
//!
//! What was read is cached in `issue-titles.json` in the config dir
//! ([`IssueTitlesFile`]): per key its title, URL, state, assignee and when
//! it was read, plus the prefix -> workspace map. A found entry is read
//! again after [`FOUND_FRESH`] while its section shows; a key no
//! workspace knows is remembered as not found and tried again after
//! [`NOT_FOUND_RETRY`] ([`needs_fetch`]). Nothing here reads or prints a
//! token; `linear auth token` is never called.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
#[cfg(feature = "agent-host")]
use std::process::Stdio;
use std::time::Duration;

/// The cache file in the config dir.
pub const CACHE_FILE_NAME: &str = "issue-titles.json";
/// One `linear` call at most this long.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(15);
/// Keys one round reads at most; the rest wait for the next round.
pub const ROUND_MAX_KEYS: usize = 20;
/// A found entry is read again after this long.
pub const FOUND_FRESH: Duration = Duration::from_secs(3600);
/// A key no workspace knows is tried again after this long.
pub const NOT_FOUND_RETRY: Duration = Duration::from_secs(24 * 3600);

/// Where `linear` is looked for after `PATH` (an app started from the
/// Finder gets a short PATH), as for `gh`.
#[cfg(feature = "agent-host")]
const EXTRA_BIN_DIRS: [&str; 2] = ["/opt/homebrew/bin", "/usr/local/bin"];

// ---------------------------------------------------------------------------
// Keys and workspaces.

/// A key's prefix (`ABC` of `ABC-12`), when `key` is a whole issue key:
/// `[A-Z][A-Z0-9]{1,9}-[0-9]{1,7}`. Also what makes a key safe to pass to
/// the CLI as an argument.
pub fn key_prefix(key: &str) -> Option<&str> {
    let (prefix, number) = key.split_once('-')?;
    let mut chars = prefix.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_uppercase());
    let rest_ok = chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
    let prefix_ok = first_ok && rest_ok && (2..=10).contains(&prefix.len());
    let number_ok =
        (1..=7).contains(&number.len()) && number.bytes().all(|byte| byte.is_ascii_digit());
    (prefix_ok && number_ok).then_some(prefix)
}

/// A workspace slug safe to pass to the CLI.
fn valid_slug(slug: &str) -> bool {
    !slug.is_empty()
        && !slug.starts_with('-')
        && slug
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Removes terminal colour codes (`ESC [ ... letter`).
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if next.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// The workspace slugs of `linear auth list`, in its order: the first
/// column under the `WORKSPACE` header, the `*` default marker dropped.
/// An output without that header is an error.
pub fn parse_auth_list(output: &str) -> Result<Vec<String>, String> {
    let clean = strip_ansi(output);
    let mut lines = clean.lines();
    let header = lines
        .by_ref()
        .find(|line| line.split_whitespace().next() == Some("WORKSPACE"));
    if header.is_none() {
        return Err("`linear auth list` printed no WORKSPACE header".to_string());
    }
    let mut slugs: Vec<String> = Vec::new();
    for line in lines {
        let line = line.trim_start();
        let line = line.strip_prefix('*').unwrap_or(line);
        let Some(slug) = line.split_whitespace().next() else {
            continue;
        };
        if !valid_slug(slug) {
            return Err(format!(
                "`linear auth list` row does not start with a workspace slug: {:?}",
                shorten(line, 80)
            ));
        }
        if !slugs.iter().any(|known| known == slug) {
            slugs.push(slug.to_string());
        }
    }
    Ok(slugs)
}

/// The order to try `workspaces` in for `key`: the one that last resolved
/// its prefix first (when still listed), then the rest in listed order.
pub fn try_order(
    key: &str,
    prefixes: &BTreeMap<String, String>,
    workspaces: &[String],
) -> Vec<String> {
    let remembered = key_prefix(key)
        .and_then(|prefix| prefixes.get(prefix))
        .filter(|slug| workspaces.contains(slug));
    let mut order: Vec<String> = remembered.into_iter().cloned().collect();
    order.extend(
        workspaces
            .iter()
            .filter(|slug| Some(*slug) != remembered)
            .cloned(),
    );
    order
}

/// Workspace segment from a canonical Linear issue URL, for caches written
/// before workspace identity was stored explicitly.
pub fn workspace_from_issue_url(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    if url.scheme() != "https"
        || url.host_str() != Some("linear.app")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return None;
    }
    let mut segments = url.path_segments()?;
    let workspace = segments.next()?;
    let issue_segment = segments.next()?;
    let key = segments.next()?;
    if !valid_slug(workspace) || issue_segment != "issue" || key_prefix(key).is_none() {
        return None;
    }
    Some(workspace.to_string())
}

// ---------------------------------------------------------------------------
// Issues.

/// Title and workflow metadata read through the Linear CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueInfo {
    pub identifier: String,
    pub title: String,
    pub url: String,
    pub state: String,
    pub state_type: Option<String>,
    pub assignee: Option<String>,
}

/// Reads `identifier`, `title`, `url` and `state.name` (all required), optional
/// `state.type`, and `assignee` (`displayName`, else `name`; null when unassigned).
pub fn parse_issue(json: &str) -> Result<IssueInfo, String> {
    let value: Value =
        serde_json::from_str(json).map_err(|error| format!("issue JSON: {error}"))?;
    let required = |field: &str, found: Option<&str>| -> Result<String, String> {
        found
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
            .ok_or_else(|| format!("issue JSON has no {field}"))
    };
    let identifier = required(
        "identifier",
        value.get("identifier").and_then(Value::as_str),
    )?;
    let title = required("title", value.get("title").and_then(Value::as_str))?;
    let url = required("url", value.get("url").and_then(Value::as_str))?;
    if !url.starts_with("https://") {
        return Err(format!(
            "issue JSON url is not https: {}",
            shorten(&url, 80)
        ));
    }
    let state = required(
        "state.name",
        value
            .get("state")
            .and_then(|state| state.get("name"))
            .and_then(Value::as_str),
    )?;
    let assignee = match value.get("assignee") {
        None | Some(Value::Null) => None,
        Some(assignee) => Some(
            ["displayName", "name"]
                .iter()
                .find_map(|field| {
                    assignee
                        .get(field)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                })
                .map(str::to_string)
                .ok_or("issue JSON assignee has no displayName or name")?,
        ),
    };
    Ok(IssueInfo {
        identifier,
        title,
        url,
        state,
        state_type: value
            .get("state")
            .and_then(|state| state.get("type"))
            .and_then(Value::as_str)
            .map(str::to_string),
        assignee,
    })
}

/// The raw API envelope printed by `linear api`.
#[cfg(any(feature = "agent-host", test))]
fn parse_api_issue(json: &str) -> Result<Option<IssueInfo>, String> {
    let value: Value =
        serde_json::from_str(json).map_err(|error| format!("issue JSON: {error}"))?;
    if value
        .get("errors")
        .and_then(Value::as_array)
        .is_some_and(|errors| !errors.is_empty())
    {
        return Err("issue API returned GraphQL errors".to_string());
    }
    let issue = value
        .get("data")
        .and_then(|data| data.get("issue"))
        .ok_or("issue API has no data.issue")?;
    if issue.is_null() {
        return Ok(None);
    }
    parse_issue(&issue.to_string()).map(Some)
}

/// A failed CLI read that means "this workspace has no such issue":
/// the CLI prints `... not found ...` (its NotFoundError and the API's
/// "Entity not found") or the API's "Could not find referenced Issue.".
pub fn is_not_found(stderr: &str) -> bool {
    let stderr = strip_ansi(stderr).to_ascii_lowercase();
    stderr.contains("not found") || stderr.contains("could not find referenced issue")
}

/// The Work page's Issues groups, in display order (TRU-243).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueGroup {
    InProgress,
    InDevForTesting,
    Backlog,
    Done,
}

impl IssueGroup {
    pub const ALL: [Self; 4] = [
        Self::InProgress,
        Self::InDevForTesting,
        Self::Backlog,
        Self::Done,
    ];

    pub fn of_state(state: &str) -> Self {
        match state.to_ascii_lowercase().as_str() {
            "in progress"
            | "waiting for deploy to dev"
            | "in review"
            | "ready for review"
            | "changes requested" => Self::InProgress,
            "in dev for testing" | "staging" | "in prod for validation" => Self::InDevForTesting,
            "done" | "released" | "canceled" | "duplicate" => Self::Done,
            _ => Self::Backlog,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::InProgress => "In progress",
            Self::InDevForTesting => "In DEV for testing",
            Self::Backlog => "Backlog",
            Self::Done => "Done",
        }
    }

    pub fn default_collapsed() -> Vec<Self> {
        vec![Self::Done]
    }
}

// ---------------------------------------------------------------------------
// The cache.

/// One key's cached read.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedIssue {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The workspace that resolved this issue, retained for page-store selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Linear workflow type, independent of the team-specific state name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_type: Option<String>,
    /// RFC 3339: first observed in any Done-group state, cleared on reopening.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_seen_done_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignee: Option<String>,
    /// RFC 3339.
    pub fetched_at: String,
    /// No workspace knew the key at `fetched_at`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub not_found: bool,
}

impl CachedIssue {
    pub fn found(info: IssueInfo, workspace: &str, at: &str) -> Self {
        let first_seen_done_at =
            (IssueGroup::of_state(&info.state) == IssueGroup::Done).then(|| at.to_string());
        Self {
            title: Some(info.title),
            url: Some(info.url),
            workspace: Some(workspace.to_string()),
            state: Some(info.state),
            state_type: info.state_type,
            first_seen_done_at,
            assignee: info.assignee,
            fetched_at: at.to_string(),
            not_found: false,
        }
    }

    pub fn group(&self) -> IssueGroup {
        if self.not_found {
            IssueGroup::Backlog
        } else {
            IssueGroup::of_state(self.state.as_deref().unwrap_or_default())
        }
    }

    /// Initialize older cache entries at first sight, never at their old fetch time.
    pub fn observe_done(&mut self, at: &str) -> bool {
        let before = self.first_seen_done_at.clone();
        if self.group() != IssueGroup::Done {
            self.first_seen_done_at = None;
        } else if self
            .first_seen_done_at
            .as_deref()
            .and_then(|stamp| chrono::DateTime::parse_from_rfc3339(stamp).ok())
            .is_none()
        {
            // Retain the legacy observation stamp for cache compatibility.
            // Visibility now depends on workflow type, not this timestamp.
            self.first_seen_done_at = Some(at.to_string());
        }
        before != self.first_seen_done_at
    }

    /// Unknown workflow types stay visible until the next title refresh.
    pub fn visible_in_issues(&self, _now: chrono::DateTime<chrono::Utc>) -> bool {
        self.not_found || !matches!(self.state_type.as_deref(), Some("completed" | "canceled"))
    }

    pub fn not_found(at: &str) -> Self {
        Self {
            fetched_at: at.to_string(),
            not_found: true,
            ..Self::default()
        }
    }
}

/// Whether `key` is read again at `now`: never read, a found entry older
/// than [`FOUND_FRESH`], a not-found one older than [`NOT_FOUND_RETRY`],
/// or an entry whose `fetched_at` does not parse.
pub fn needs_fetch(entry: Option<&CachedIssue>, now: chrono::DateTime<chrono::Utc>) -> bool {
    let Some(entry) = entry else {
        return true;
    };
    if !entry.not_found && entry.workspace.is_none() {
        return true;
    }
    let Some(age) = chrono::DateTime::parse_from_rfc3339(&entry.fetched_at)
        .ok()
        .map(|at| now.signed_duration_since(at))
    else {
        return true;
    };
    let limit = if entry.not_found {
        NOT_FOUND_RETRY
    } else {
        FOUND_FRESH
    };
    // A stamp in the future (clock change) is stale too.
    age.to_std().map_or(true, |age| age >= limit)
}

/// `issue-titles.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueTitlesFile {
    #[serde(default)]
    pub issues: BTreeMap<String, CachedIssue>,
    /// Key prefix -> the workspace slug that last resolved it.
    #[serde(default)]
    pub prefixes: BTreeMap<String, String>,
}

impl IssueTitlesFile {
    pub fn path_in(config_dir: &Path) -> PathBuf {
        config_dir.join(CACHE_FILE_NAME)
    }

    /// The file at `path`; missing is empty, unreadable is logged and empty
    /// (left alone until the next save replaces it).
    #[cfg(feature = "runtime")]
    pub fn load(path: &Path) -> Self {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
                eprintln!(
                    "[issue-titles] {} is not an issue-titles file ({error}); starting empty",
                    path.display()
                );
                Self::default()
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(error) => {
                eprintln!(
                    "[issue-titles] cannot read {}: {error}; starting empty",
                    path.display()
                );
                Self::default()
            }
        }
    }

    /// Blocking: run it off the UI thread.
    #[cfg(feature = "agent-host")]
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let encoded = serde_json::to_vec_pretty(self)
            .map_err(|error| format!("cannot encode {}: {error}", path.display()))?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
        }
        crate::merge_plan::write_atomically(path, &encoded)
    }

    /// Group visible keys without changing their incoming mention-count order.
    /// Empty groups are omitted; hidden keys stay in the overview and chat facts.
    pub fn grouped_keys<'a>(
        &self,
        keys: &'a [String],
        now: chrono::DateTime<chrono::Utc>,
    ) -> Vec<(IssueGroup, Vec<&'a String>)> {
        IssueGroup::ALL
            .into_iter()
            .filter_map(|group| {
                let rows: Vec<_> = keys
                    .iter()
                    .filter(|key| {
                        let entry = self.issues.get(*key);
                        entry.map_or(IssueGroup::Backlog, CachedIssue::group) == group
                            && entry.is_none_or(|entry| entry.visible_in_issues(now))
                    })
                    .collect();
                (!rows.is_empty()).then_some((group, rows))
            })
            .collect()
    }

    /// Applies one round's results stamped `at`; a failed key is left as
    /// it was.
    pub fn absorb(&mut self, outcome: &RoundOutcome, at: &str) {
        for (key, result) in &outcome.results {
            match result {
                KeyResult::Found { info, workspace } => {
                    if let Some(prefix) = key_prefix(key) {
                        self.prefixes.insert(prefix.to_string(), workspace.clone());
                    }
                    let mut entry = CachedIssue::found(info.clone(), workspace, at);
                    if entry.group() == IssueGroup::Done {
                        if let Some(previous) = self
                            .issues
                            .get(key)
                            .filter(|old| old.group() == IssueGroup::Done)
                        {
                            entry.first_seen_done_at = previous.first_seen_done_at.clone();
                            entry.observe_done(at);
                        }
                    }
                    self.issues.insert(key.clone(), entry);
                }
                KeyResult::NotFound => {
                    self.issues.insert(key.clone(), CachedIssue::not_found(at));
                }
                KeyResult::Failed(_) => {}
            }
        }
    }
}

/// `text` cut to `max` characters with an ellipsis.
pub fn shorten(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let cut: String = text.chars().take(max.saturating_sub(1)).collect();
    format!("{}\u{2026}", cut.trim_end())
}

// ---------------------------------------------------------------------------
// The CLI.

/// `linear` on `path_var` (a `PATH` value), else in the usual Homebrew
/// directories.
#[cfg(feature = "agent-host")]
pub fn find_linear(path_var: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let dirs: Vec<PathBuf> = path_var
        .map(|paths| std::env::split_paths(paths).collect())
        .unwrap_or_default();
    dirs.into_iter()
        .chain(EXTRA_BIN_DIRS.iter().map(PathBuf::from))
        .map(|dir| dir.join("linear"))
        .find(|candidate| is_executable(candidate))
}

#[cfg(unix)]
#[cfg(feature = "agent-host")]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
#[cfg(feature = "agent-host")]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// One round: the keys to read and what is known of their prefixes.
#[derive(Debug, Clone)]
pub struct RoundRequest {
    pub binary: PathBuf,
    pub keys: Vec<String>,
    pub prefixes: BTreeMap<String, String>,
}

/// What reading one key gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyResult {
    Found {
        info: IssueInfo,
        workspace: String,
    },
    /// Every listed workspace said it has no such issue.
    NotFound,
    /// Not read (an error, a timeout, or no workspaces); tried again later.
    Failed(String),
}

#[derive(Debug, Clone, Default)]
pub struct RoundOutcome {
    pub results: Vec<(String, KeyResult)>,
}

#[cfg(feature = "agent-host")]
enum CallError {
    NotFound,
    Failed(String),
    TimedOut(String),
}

#[cfg(feature = "agent-host")]
async fn run_linear(binary: &Path, args: &[&str]) -> Result<String, CallError> {
    let what = format!("linear {}", args.join(" "));
    let mut command = tokio::process::Command::new(binary);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = match tokio::time::timeout(CALL_TIMEOUT, command.output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => return Err(CallError::Failed(format!("{what}: {error}"))),
        Err(_) => {
            return Err(CallError::TimedOut(format!(
                "{what}: timed out after {}s",
                CALL_TIMEOUT.as_secs()
            )))
        }
    };
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if is_not_found(&stderr) || is_not_found(&String::from_utf8_lossy(&output.stdout)) {
        return Err(CallError::NotFound);
    }
    Err(CallError::Failed(format!(
        "{what}: exited {}: {}",
        output.status,
        shorten(strip_ansi(&stderr).trim(), 200)
    )))
}

/// Reads `request.keys` one CLI call at a time. Each key tries the
/// workspaces in [`try_order`]; a found key stops there. A timeout ends
/// the round (the rest are `Failed` and wait for the next one).
#[cfg(feature = "agent-host")]
pub async fn fetch_round(request: RoundRequest) -> RoundOutcome {
    let mut outcome = RoundOutcome::default();
    let fail_all = |keys: &[String], why: &str| -> Vec<(String, KeyResult)> {
        keys.iter()
            .map(|key| (key.clone(), KeyResult::Failed(why.to_string())))
            .collect()
    };
    let workspaces = match run_linear(&request.binary, &["auth", "list"]).await {
        Ok(stdout) => parse_auth_list(&stdout),
        Err(CallError::NotFound) => Err("linear auth list: not found".to_string()),
        Err(CallError::Failed(error) | CallError::TimedOut(error)) => Err(error),
    };
    let workspaces = match workspaces {
        Ok(slugs) if slugs.is_empty() => {
            outcome.results = fail_all(&request.keys, "linear has no workspaces logged in");
            return outcome;
        }
        Ok(slugs) => slugs,
        Err(error) => {
            outcome.results = fail_all(&request.keys, &error);
            return outcome;
        }
    };
    let mut prefixes = request.prefixes.clone();
    for (index, key) in request.keys.iter().enumerate() {
        if key_prefix(key).is_none() {
            outcome.results.push((
                key.clone(),
                KeyResult::Failed("not an issue key".to_string()),
            ));
            continue;
        }
        let mut failure: Option<String> = None;
        let mut result: Option<KeyResult> = None;
        for workspace in try_order(key, &prefixes, &workspaces) {
            // issue view's JSON omits state.type (linear-cli 2.0); request it
            // through the same CLI so credentials, workspace routing and timeouts stay here.
            let query = "query GitTermIssue($id: String!) { issue(id: $id) { identifier title url state { name type } assignee { name displayName } } }";
            let variable = format!("id={key}");
            let args = [
                "api",
                query,
                "--variable",
                variable.as_str(),
                "--workspace",
                workspace.as_str(),
            ];
            match run_linear(&request.binary, &args).await {
                Ok(stdout) => match parse_api_issue(&stdout) {
                    Ok(None) => {}
                    Ok(Some(info)) => {
                        if let Some(prefix) = key_prefix(key) {
                            prefixes.insert(prefix.to_string(), workspace.clone());
                        }
                        result = Some(KeyResult::Found { info, workspace });
                        break;
                    }
                    Err(error) => {
                        failure = Some(format!("{key} in {workspace}: {error}"));
                    }
                },
                Err(CallError::NotFound) => {}
                Err(CallError::Failed(error)) => failure = Some(error),
                Err(CallError::TimedOut(error)) => {
                    outcome
                        .results
                        .push((key.clone(), KeyResult::Failed(error.clone())));
                    outcome.results.extend(fail_all(
                        &request.keys[index + 1..],
                        &format!("skipped after a timeout ({error})"),
                    ));
                    return outcome;
                }
            }
        }
        // Not found only when every workspace said so: one that failed
        // might know it.
        let result = match (result, failure) {
            (Some(found), _) => found,
            (None, Some(error)) => KeyResult::Failed(error),
            (None, None) => KeyResult::NotFound,
        };
        outcome.results.push((key.clone(), result));
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    const AUTH_LIST: &str = "  WORKSPACE   ORG NAME    USER\n\
* acme        Acme        Pat Example <pat@example.com>\n  \
globex      Globex Corp Pat Example <pat@example.com>\n";

    #[test]
    fn auth_list_reads_the_workspace_column_without_the_default_marker() {
        assert_eq!(parse_auth_list(AUTH_LIST).unwrap(), vec!["acme", "globex"]);
        let coloured = "\u{1b}[1m  WORKSPACE  USER\u{1b}[22m\n\u{1b}[32m* acme\u{1b}[39m Pat\n";
        assert_eq!(parse_auth_list(coloured).unwrap(), vec!["acme"]);
        assert_eq!(
            parse_auth_list("  WORKSPACE  USER\n\n").unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn auth_list_without_its_header_or_with_odd_rows_is_an_error() {
        assert!(parse_auth_list("No workspaces configured\n").is_err());
        assert!(parse_auth_list("  WORKSPACE  USER\n* --flag x\n").is_err());
        assert!(parse_auth_list("  WORKSPACE  USER\n  a;b x\n").is_err());
    }

    const ISSUE: &str = r#"{
        "identifier": "ABC-12",
        "title": "Make the widget faster",
        "description": "long text",
        "url": "https://linear.app/acme/issue/ABC-12/make-the-widget-faster",
        "branchName": "pat/abc-12-make-the-widget-faster",
        "state": {"name": "In Progress", "type": "started", "color": "yellow"},
        "assignee": {"name": "pat", "displayName": "Pat Example"},
        "priority": 2
    }"#;

    #[test]
    fn issue_json_gives_title_url_state_and_assignee() {
        let info = parse_issue(ISSUE).unwrap();
        assert_eq!(info.identifier, "ABC-12");
        assert_eq!(info.title, "Make the widget faster");
        assert_eq!(
            info.url,
            "https://linear.app/acme/issue/ABC-12/make-the-widget-faster"
        );
        assert_eq!(info.state, "In Progress");
        assert_eq!(info.state_type.as_deref(), Some("started"));
        assert_eq!(info.assignee.as_deref(), Some("Pat Example"));
    }

    #[test]
    fn api_issue_envelope_preserves_state_and_rejects_errors() {
        let json = format!(r#"{{"data":{{"issue":{ISSUE}}}}}"#);
        assert_eq!(parse_api_issue(&json).unwrap().unwrap(), info());
        assert_eq!(parse_api_issue(r#"{"data":{"issue":null}}"#).unwrap(), None);
        assert!(
            parse_api_issue(r#"{"errors":[{"message":"offline"}],"data":{"issue":null}}"#).is_err()
        );
        assert!(parse_api_issue("{}").is_err());
    }

    #[test]
    fn issue_json_unassigned_and_name_only_assignees() {
        let unassigned = ISSUE.replace(r#"{"name": "pat", "displayName": "Pat Example"}"#, "null");
        assert_eq!(parse_issue(&unassigned).unwrap().assignee, None);
        let name_only = ISSUE.replace(r#", "displayName": "Pat Example""#, "");
        assert_eq!(
            parse_issue(&name_only).unwrap().assignee.as_deref(),
            Some("pat")
        );
    }

    #[test]
    fn issue_json_missing_required_fields_is_an_error() {
        assert!(parse_issue("not json").is_err());
        assert!(
            parse_issue(r#"{"identifier":"ABC-1","url":"https://x","state":{"name":"Todo"}}"#)
                .is_err()
        );
        assert!(
            parse_issue(r#"{"identifier":"ABC-1","title":"t","state":{"name":"Todo"}}"#).is_err()
        );
        assert!(parse_issue(r#"{"identifier":"ABC-1","title":"t","url":"https://x"}"#).is_err());
        assert!(parse_issue(
            r#"{"identifier":"ABC-1","title":"t","url":"file:///etc/passwd","state":{"name":"Todo"}}"#
        )
        .is_err());
        assert!(parse_issue(
            r#"{"identifier":"ABC-1","title":"t","url":"https://x","state":{"name":"Todo"},"assignee":{}}"#
        )
        .is_err());
    }

    #[test]
    fn not_found_is_read_from_stderr() {
        assert!(is_not_found("\n Issue not found: ABC-12\n"));
        assert!(is_not_found("\u{1b}[31mEntity not found\u{1b}[39m"));
        assert!(is_not_found("Could not find referenced Issue."));
        assert!(!is_not_found("Authentication failed"));
    }

    #[test]
    fn prefix_extraction_follows_the_key_pattern() {
        assert_eq!(key_prefix("ABC-12"), Some("ABC"));
        assert_eq!(key_prefix("A1-2"), Some("A1"));
        assert_eq!(key_prefix("ABCDEFGHIJ-1234567"), Some("ABCDEFGHIJ"));
        for bad in [
            "A-1",
            "ABCDEFGHIJK-1",
            "abc-1",
            "1BC-1",
            "ABC-",
            "ABC-12345678",
            "ABC-1x",
            "ABC",
            "-ABC-1",
            "ABC-1-2",
        ] {
            assert_eq!(key_prefix(bad), None, "{bad}");
        }
    }

    fn slugs(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn try_order_puts_the_remembered_workspace_first() {
        let workspaces = slugs(&["acme", "globex", "initech"]);
        let mut prefixes = BTreeMap::new();
        assert_eq!(try_order("ABC-1", &prefixes, &workspaces), workspaces);
        prefixes.insert("ABC".to_string(), "initech".to_string());
        assert_eq!(
            try_order("ABC-1", &prefixes, &workspaces),
            slugs(&["initech", "acme", "globex"])
        );
        // Another prefix keeps the listed order.
        assert_eq!(try_order("XYZ-1", &prefixes, &workspaces), workspaces);
        // A remembered workspace no longer listed is not tried.
        prefixes.insert("ABC".to_string(), "gone".to_string());
        assert_eq!(try_order("ABC-1", &prefixes, &workspaces), workspaces);
    }

    #[test]
    fn legacy_issue_cache_uses_a_validated_linear_url_and_refreshes() {
        let legacy: CachedIssue = serde_json::from_str(
            r#"{"url":"https://linear.app/sample-workspace/issue/ABC-12/sample-title","fetched_at":"2026-01-01T10:00:00Z","title":"Sample issue","state":"Todo"}"#,
        )
        .unwrap();
        assert_eq!(legacy.workspace, None);
        assert_eq!(
            workspace_from_issue_url(legacy.url.as_deref().unwrap()),
            Some("sample-workspace".to_string())
        );
        assert!(needs_fetch(Some(&legacy), at("2026-01-01T10:00:01Z")));
        assert_eq!(
            workspace_from_issue_url("https://example.test/sample-workspace/issue/ABC-12/x"),
            None
        );
        assert_eq!(
            workspace_from_issue_url("https://linear.app/sample-workspace/issue/not-an-issue/x"),
            None
        );
    }

    fn at(stamp: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339(stamp)
            .unwrap()
            .with_timezone(&chrono::Utc)
    }

    fn info() -> IssueInfo {
        parse_issue(ISSUE).unwrap()
    }

    #[test]
    fn issue_groups_match_all_contract_states_case_insensitively() {
        for (group, states) in [
            (
                IssueGroup::InProgress,
                vec![
                    "In Progress",
                    "Waiting for deploy to DEV",
                    "In Review",
                    "Ready for Review",
                    "Changes requested",
                ],
            ),
            (
                IssueGroup::InDevForTesting,
                vec!["In DEV for Testing", "Staging", "In PROD for Validation"],
            ),
            (
                IssueGroup::Backlog,
                vec![
                    "Backlog", "Todo", "To Do", "Triage", "Ideation", "Ideating", "Parked",
                    "Unknown", "",
                ],
            ),
            (
                IssueGroup::Done,
                vec!["Done", "Released", "Canceled", "Duplicate"],
            ),
        ] {
            for state in states {
                assert_eq!(IssueGroup::of_state(state), group, "{state}");
                assert_eq!(
                    IssueGroup::of_state(&state.to_uppercase()),
                    group,
                    "{state}"
                );
                assert_eq!(
                    IssueGroup::of_state(&state.to_lowercase()),
                    group,
                    "{state}"
                );
            }
        }
    }

    #[test]
    fn workflow_types_filter_terminal_issues_and_keep_unknown_states() {
        let mut file = IssueTitlesFile::default();
        let keys = slugs(&["ABC-1", "ABC-2", "ABC-3", "ABC-4", "ABC-5"]);
        for (key, state_type) in
            keys.iter()
                .zip([Some("completed"), Some("canceled"), Some("started"), None])
        {
            file.issues.insert(
                key.clone(),
                CachedIssue {
                    state: Some("Custom state".into()),
                    state_type: state_type.map(str::to_string),
                    ..Default::default()
                },
            );
        }
        let encoded = serde_json::to_string(&file).unwrap();
        let file: IssueTitlesFile = serde_json::from_str(&encoded).unwrap();
        assert_eq!(
            file.grouped_keys(&keys, at("2026-01-01T10:00:00Z")),
            vec![(IssueGroup::Backlog, keys[2..].iter().collect())]
        );
        let legacy: CachedIssue =
            serde_json::from_str(r#"{"state":"Done","fetched_at":"2025-01-01T00:00:00Z"}"#)
                .unwrap();
        assert!(legacy.visible_in_issues(at("2026-01-01T10:00:00Z")));
    }

    #[test]
    fn old_done_cache_is_stamped_at_first_sight_without_extending_it_on_poll() {
        let mut entry: CachedIssue = serde_json::from_str(
            r#"{
            "state":"Done", "fetched_at":"2025-12-01T10:00:00Z"
        }"#,
        )
        .unwrap();
        assert_eq!(entry.first_seen_done_at, None);
        assert!(entry.observe_done("2026-01-01T10:00:00Z"));
        assert!(!entry.observe_done("2026-01-02T10:00:00Z"));
        assert_eq!(
            entry.first_seen_done_at.as_deref(),
            Some("2026-01-01T10:00:00Z")
        );
        assert!(entry.visible_in_issues(at("2026-01-02T10:00:00Z")));
        entry.state = Some("Backlog".to_string());
        assert!(entry.observe_done("2026-01-02T11:00:00Z"));
        assert_eq!(entry.first_seen_done_at, None);
    }

    #[test]
    fn found_entries_refresh_after_an_hour() {
        let entry = CachedIssue::found(info(), "globex", "2026-01-01T10:00:00Z");
        assert!(!needs_fetch(Some(&entry), at("2026-01-01T10:59:59Z")));
        assert!(needs_fetch(Some(&entry), at("2026-01-01T11:00:00Z")));
        assert!(needs_fetch(None, at("2026-01-01T10:00:00Z")));
    }

    #[test]
    fn not_found_entries_retry_after_a_day() {
        let entry = CachedIssue::not_found("2026-01-01T10:00:00Z");
        assert!(!needs_fetch(Some(&entry), at("2026-01-01T12:00:00Z")));
        assert!(!needs_fetch(Some(&entry), at("2026-01-02T09:59:59Z")));
        assert!(needs_fetch(Some(&entry), at("2026-01-02T10:00:00Z")));
    }

    #[test]
    fn bad_or_future_stamps_are_stale() {
        let mut entry = CachedIssue::found(info(), "globex", "yesterday");
        assert!(needs_fetch(Some(&entry), at("2026-01-01T10:00:00Z")));
        entry.fetched_at = "2026-01-01T12:00:00Z".to_string();
        assert!(needs_fetch(Some(&entry), at("2026-01-01T10:00:00Z")));
    }

    #[test]
    fn absorb_records_found_and_not_found_and_skips_failures() {
        let mut file = IssueTitlesFile::default();
        file.issues.insert(
            "XYZ-3".to_string(),
            CachedIssue::found(info(), "globex", "2026-01-01T09:00:00Z"),
        );
        let outcome = RoundOutcome {
            results: vec![
                (
                    "ABC-12".to_string(),
                    KeyResult::Found {
                        info: info(),
                        workspace: "globex".to_string(),
                    },
                ),
                ("ABC-99".to_string(), KeyResult::NotFound),
                (
                    "XYZ-3".to_string(),
                    KeyResult::Failed("offline".to_string()),
                ),
            ],
        };
        file.absorb(&outcome, "2026-01-01T10:00:00Z");
        assert_eq!(file.prefixes.get("ABC").map(String::as_str), Some("globex"));
        let found = &file.issues["ABC-12"];
        assert_eq!(found.title.as_deref(), Some("Make the widget faster"));
        assert_eq!(found.workspace.as_deref(), Some("globex"));
        assert!(!found.not_found);
        assert!(file.issues["ABC-99"].not_found);
        assert_eq!(file.issues["ABC-99"].url, None);
        assert_eq!(file.issues["XYZ-3"].fetched_at, "2026-01-01T09:00:00Z");
    }

    #[test]
    #[cfg(feature = "agent-host")]
    fn cache_file_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = IssueTitlesFile::path_in(dir.path());
        assert_eq!(IssueTitlesFile::load(&path), IssueTitlesFile::default());
        let mut file = IssueTitlesFile::default();
        file.issues.insert(
            "ABC-12".to_string(),
            CachedIssue::found(info(), "globex", "2026-01-01T10:00:00Z"),
        );
        file.issues.insert(
            "ABC-99".to_string(),
            CachedIssue::not_found("2026-01-01T10:00:00Z"),
        );
        file.prefixes.insert("ABC".to_string(), "acme".to_string());
        file.save(&path).unwrap();
        assert_eq!(IssueTitlesFile::load(&path), file);
        std::fs::write(&path, "{ not json").unwrap();
        assert_eq!(IssueTitlesFile::load(&path), IssueTitlesFile::default());
    }

    #[test]
    fn shorten_cuts_long_titles_with_an_ellipsis() {
        assert_eq!(shorten("short", 60), "short");
        let long = "x".repeat(80);
        let cut = shorten(&long, 60);
        assert_eq!(cut.chars().count(), 60);
        assert!(cut.ends_with('\u{2026}'));
    }

    #[test]
    #[cfg(feature = "agent-host")]
    fn find_linear_looks_on_the_given_path() {
        let dir = tempfile::tempdir().unwrap();
        let missing = std::ffi::OsString::from(dir.path());
        let found_elsewhere = find_linear(Some(&missing));
        assert!(found_elsewhere.is_none_or(|path| !path.starts_with(dir.path())));
        let binary = dir.path().join("linear");
        std::fs::write(&binary, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(find_linear(Some(&missing)), Some(binary));
    }

    /// A stand-in `linear`: two workspaces; `ABC-1` lives in `globex`
    /// only, `ABC-2` nowhere. Each `issue view` call is logged.
    #[cfg(unix)]
    #[cfg(feature = "agent-host")]
    fn fake_linear(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let binary = dir.join("linear");
        let script = r#"#!/bin/sh
here=$(dirname "$0")
if [ "$1" = auth ] && [ "$2" = list ]; then
  printf '  WORKSPACE  ORG  USER\n* acme  Acme  Pat\n  globex  Globex  Pat\n'
  exit 0
fi
echo "$*" >> "$here/calls.log"
if [ "$4" = id=ABC-1 ] && [ "$6" = globex ]; then
  printf '{"data":{"issue":{"identifier":"ABC-1","title":"Fix it","url":"https://linear.app/globex/issue/ABC-1/fix-it","state":{"name":"Todo","type":"unstarted","color":"grey"},"assignee":null}}}'
  exit 0
fi
printf '\n Issue not found: %s\n' "$3" >&2
exit 1
"#;
        std::fs::write(&binary, script).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        binary
    }

    #[cfg(unix)]
    #[tokio::test]
    #[cfg(feature = "agent-host")]
    async fn a_round_tries_workspaces_in_order_and_learns_the_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let binary = fake_linear(dir.path());
        let outcome = fetch_round(RoundRequest {
            binary,
            keys: slugs(&["ABC-1", "ABC-2"]),
            prefixes: BTreeMap::new(),
        })
        .await;
        assert_eq!(outcome.results.len(), 2);
        match &outcome.results[0] {
            (key, KeyResult::Found { info, workspace }) => {
                assert_eq!(key, "ABC-1");
                assert_eq!(workspace, "globex");
                assert_eq!(info.title, "Fix it");
                assert_eq!(info.state_type.as_deref(), Some("unstarted"));
                assert_eq!(info.assignee, None);
            }
            other => panic!("ABC-1: {other:?}"),
        }
        assert_eq!(
            outcome.results[1],
            ("ABC-2".to_string(), KeyResult::NotFound)
        );
        let calls = std::fs::read_to_string(dir.path().join("calls.log")).unwrap();
        let tried: Vec<&str> = calls
            .lines()
            .filter_map(|line| line.rsplit(' ').next())
            .collect();
        // ABC-1: acme then globex; ABC-2: globex (learned) first, then acme.
        assert_eq!(tried, ["acme", "globex", "globex", "acme"]);
        assert!(calls
            .lines()
            .all(|line| line.contains("state { name type }") && line.contains("--variable id=")));
    }
}
