//! The PR watch (TRU-173): live state of the PRs a piece of work produced,
//! and news about them. Actionable news ([`tells_by_itself`]) also goes to
//! the coordinator by itself (TRU-197); [`auto_tell_due`] decides which.
//!
//! One background poller in the app (never in `update()`, applied by
//! event) asks [`poll`] for the PRs that are due: every PR in a plan or in
//! the facts of an open workspace every [`OPEN_INTERVAL`], of a parked one
//! every [`PARKED_INTERVAL`]. A merged or closed PR is not polled again.
//!
//! Every read is a conditional REST request through `gh api -i` with
//! `If-None-Match` and the ETag of the last answer, so an unchanged
//! resource costs no rate limit; a 304 keeps the part of the snapshot that
//! answer produced. Per PR: the pull itself; the head commit's check runs
//! and combined status; the base branch's required checks (branch
//! protection and rulesets); reviews, issue comments and line comments.
//!
//! News ([`NewsKind`]) is the difference between two snapshots, each item
//! keyed so it is reported once ([`WatchedPr::absorb`]); the first snapshot
//! of a PR is the baseline and reports nothing. A merge conflict is news
//! only once it is settled ([`conflict_settled`]).
//!
//! Commands run as the GitHub account the config maps the repo owner to
//! (`github_accounts`), with `GH_TOKEN` from `gh auth token --user <user>`
//! set on that command only; without a mapping, gh's active account. Global
//! gh state is never touched. Approve and merge ([`run_action`]) run only
//! from the user's click in the confirmation that shows
//! [`action_command_line`].

#[cfg(feature = "agent-host")]
use std::collections::HashMap;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
#[cfg(feature = "agent-host")]
use std::process::Stdio;
use std::time::Duration;
#[cfg(feature = "agent-host")]
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::merge_plan::{MergeMethod, PrBrief, PrKey, PrRef, PrState};

/// Poll interval for PRs of open workspaces.
pub const OPEN_INTERVAL: Duration = Duration::from_secs(120);
/// Poll interval for PRs of parked workspaces.
pub const PARKED_INTERVAL: Duration = Duration::from_secs(600);
/// A PR whose last read had pending checks is read again after this, so
/// Merge wakes up soon after the checks pass.
pub const PENDING_INTERVAL: Duration = Duration::from_secs(30);
/// One `gh` call gives up after this long; the process is killed.
pub const GH_TIMEOUT: Duration = Duration::from_secs(20);
/// A whole poll stops starting new PRs after this long; the rest wait for
/// the next one.
pub const POLL_DEADLINE: Duration = Duration::from_secs(90);
/// The watch state file in the config dir.
pub const STATE_FILE_NAME: &str = "pr-watch.json";
/// News kept per PR, newest last.
const NEWS_KEPT: usize = 20;
/// Actionable news older than this is not sent to the coordinator by
/// itself (TRU-197): it waited for a chat that was closed or busy that long,
/// and by then it is likely stale or already seen on the chip; "Tell
/// coordinator" still sends it.
pub const AUTO_TELL_MAX_AGE: Duration = Duration::from_secs(2 * 3600);
/// How long a merged or closed PR stays in the PRs section (folded) after
/// it finished.
pub const DONE_PR_SHOWN_FOR: Duration = Duration::from_secs(24 * 3600);
/// Items read per list endpoint (one page).
#[cfg(feature = "agent-host")]
const PAGE: &str = "per_page=100";

// ---------------------------------------------------------------------------
// Snapshot pieces, one per endpoint.

/// The pull request itself (`GET repos/{repo}/pulls/{n}`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullCore {
    pub title: String,
    pub state: Option<PrState>,
    pub url: String,
    pub author: String,
    #[serde(default)]
    pub head_repo: String,
    pub head_ref: String,
    pub head_sha: String,
    pub base_ref: String,
    /// `mergeable`: `None` while GitHub computes it.
    pub mergeable: Option<bool>,
    /// `mergeable_state` ("clean", "dirty", "blocked", …).
    pub mergeable_state: String,
    pub requested_reviewers: u32,
}

/// One check run or commit status context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckItem {
    pub name: String,
    pub outcome: CheckOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckOutcome {
    Pass,
    Fail,
    Pending,
}

/// A review, issue comment or line comment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Activity {
    /// `review:<id>`, `comment:<id>` or `line:<id>`.
    pub id: String,
    pub author: String,
    /// A review's state (APPROVED, CHANGES_REQUESTED, COMMENTED,
    /// DISMISSED); empty for comments.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub review_state: String,
}

/// Everything the watch knows of one PR, assembled from its endpoints.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrSnapshot {
    #[serde(default)]
    pub core: Option<PullCore>,
    /// The head commit the checks below belong to.
    #[serde(default)]
    pub checks_sha: String,
    #[serde(default)]
    pub check_runs: Vec<CheckItem>,
    #[serde(default)]
    pub statuses: Vec<CheckItem>,
    /// Required check names of the base branch's classic protection.
    #[serde(default)]
    pub required: Vec<String>,
    /// Required check names of the rulesets on the base branch.
    #[serde(default)]
    pub required_rules: Vec<String>,
    #[serde(default)]
    pub reviews: Vec<Activity>,
    #[serde(default)]
    pub comments: Vec<Activity>,
    /// Checks were seen on some head of this PR, so a head with none yet
    /// is waiting for them to start (right after a push), not checkless.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub had_checks: bool,
}

/// The combined checks of the head commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChecksState {
    Pass,
    Fail,
    Pending,
    /// No checks reported.
    None,
}

impl ChecksState {
    pub fn label(self) -> &'static str {
        match self {
            ChecksState::Pass => "checks pass",
            ChecksState::Fail => "checks fail",
            ChecksState::Pending => "checks pending",
            ChecksState::None => "no checks",
        }
    }
}

/// Whether Merge and Approve may run, going by the latest read's checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChecksGate {
    Ready,
    Running,
    Failed,
}

impl ChecksGate {
    /// `checks` is the latest read's state; `None` = not read yet, which
    /// counts as pending. No checks at all counts as passed.
    pub fn from_checks(checks: Option<ChecksState>) -> Self {
        match checks {
            None | Some(ChecksState::Pending) => ChecksGate::Running,
            Some(ChecksState::Fail) => ChecksGate::Failed,
            Some(ChecksState::Pass | ChecksState::None) => ChecksGate::Ready,
        }
    }

    /// Why Merge / Approve is off; `None` when they may run.
    pub fn reason(self) -> Option<&'static str> {
        match self {
            ChecksGate::Ready => None,
            ChecksGate::Running => Some("checks running"),
            ChecksGate::Failed => Some("checks failed"),
        }
    }
}

/// Whether the PR is the user's own: its author is the login the action
/// would run as. Unknown on either side is not own (Approve stays shown).
pub fn is_own_pr(author: Option<&str>, login: Option<&str>) -> bool {
    match (author, login) {
        (Some(author), Some(login)) => {
            !author.is_empty() && !login.is_empty() && author.eq_ignore_ascii_case(login)
        }
        _ => false,
    }
}

/// The review decision, from each reviewer's latest deciding review.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDecision {
    Approved,
    ChangesRequested,
    ReviewRequested,
    None,
}

impl ReviewDecision {
    pub fn label(self) -> &'static str {
        match self {
            ReviewDecision::Approved => "approved",
            ReviewDecision::ChangesRequested => "changes requested",
            ReviewDecision::ReviewRequested => "review requested",
            ReviewDecision::None => "no review",
        }
    }
}

impl PrSnapshot {
    pub fn state(&self) -> Option<PrState> {
        self.core.as_ref().and_then(|core| core.state)
    }

    fn all_checks(&self) -> impl Iterator<Item = &CheckItem> {
        self.check_runs.iter().chain(self.statuses.iter())
    }

    /// [`Self::checks`] for gating Merge: no checks yet on a PR that has
    /// had them, or whose base requires some, is pending.
    pub fn gate_checks(&self) -> ChecksState {
        match self.checks() {
            ChecksState::None
                if self.had_checks
                    || !self.required.is_empty()
                    || !self.required_rules.is_empty() =>
            {
                ChecksState::Pending
            }
            state => state,
        }
    }

    pub fn checks(&self) -> ChecksState {
        let mut any = false;
        let mut pending = false;
        for check in self.all_checks() {
            any = true;
            match check.outcome {
                CheckOutcome::Fail => return ChecksState::Fail,
                CheckOutcome::Pending => pending = true,
                CheckOutcome::Pass => {}
            }
        }
        match (any, pending) {
            (false, _) => ChecksState::None,
            (true, true) => ChecksState::Pending,
            (true, false) => ChecksState::Pass,
        }
    }

    /// Names of the failing checks.
    pub fn failing_checks(&self) -> Vec<String> {
        self.all_checks()
            .filter(|check| check.outcome == CheckOutcome::Fail)
            .map(|check| check.name.clone())
            .collect()
    }

    /// Required check names of the base branch, both sources.
    pub fn required_checks(&self) -> Vec<&str> {
        let mut names: Vec<&str> = Vec::new();
        for name in self.required.iter().chain(self.required_rules.iter()) {
            if !names.contains(&name.as_str()) {
                names.push(name);
            }
        }
        names
    }

    /// Every required check passed. Without required checks on the base
    /// branch, every reported check passed (and at least one exists).
    pub fn required_passed(&self) -> bool {
        let required = self.required_checks();
        if required.is_empty() {
            return self.checks() == ChecksState::Pass;
        }
        required.iter().all(|name| {
            self.all_checks()
                .any(|check| check.name == *name && check.outcome == CheckOutcome::Pass)
        })
    }

    pub fn review_decision(&self) -> ReviewDecision {
        let mut latest: BTreeMap<&str, &str> = BTreeMap::new();
        for review in &self.reviews {
            if matches!(
                review.review_state.as_str(),
                "APPROVED" | "CHANGES_REQUESTED" | "DISMISSED"
            ) {
                latest.insert(review.author.as_str(), review.review_state.as_str());
            }
        }
        if latest.values().any(|state| *state == "CHANGES_REQUESTED") {
            ReviewDecision::ChangesRequested
        } else if latest.values().any(|state| *state == "APPROVED") {
            ReviewDecision::Approved
        } else if self
            .core
            .as_ref()
            .is_some_and(|core| core.requested_reviewers > 0)
        {
            ReviewDecision::ReviewRequested
        } else {
            ReviewDecision::None
        }
    }

    /// `Some(true)` when GitHub reports merge conflicts, `None` while it has
    /// not computed mergeability.
    pub fn conflicting(&self) -> Option<bool> {
        let core = self.core.as_ref()?;
        if core.mergeable_state == "dirty" {
            return Some(true);
        }
        core.mergeable.map(|mergeable| !mergeable)
    }

    fn activity(&self) -> impl Iterator<Item = &Activity> {
        self.reviews.iter().chain(self.comments.iter())
    }
}

// ---------------------------------------------------------------------------
// News.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NewsKind {
    ChecksFailed,
    RequiredChecksPassed,
    /// A new review or comment from someone other than the user.
    NewActivity,
    Conflicting,
    Merged,
    Closed,
}

/// One piece of news about a PR, reported once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewsItem {
    /// Unique per PR; what makes it reported once.
    pub key: String,
    pub kind: NewsKind,
    /// "checks failed: test, lint".
    pub text: String,
    /// RFC 3339 UTC.
    pub at: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dismissed: bool,
    /// Sent to the coordinator by itself (TRU-197); an older watch file may
    /// also carry items sent by hand.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub told: bool,
    /// [`NewsKind::NewActivity`] that is approvals only: informational.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub approvals_only: bool,
}

/// Whether news of this kind goes to the coordinator by itself (TRU-197):
/// what it must act on (conflicts, failed checks, review comments, changes
/// requested). Passed checks, merged, closed and approvals only update the
/// list and the chip.
pub fn tells_by_itself(item: &NewsItem) -> bool {
    match item.kind {
        NewsKind::Conflicting | NewsKind::ChecksFailed => true,
        NewsKind::NewActivity => !item.approvals_only,
        NewsKind::RequiredChecksPassed | NewsKind::Merged | NewsKind::Closed => false,
    }
}

/// Whether a PR that finished at `done_at` is still shown at `now`: within
/// [`DONE_PR_SHOWN_FOR`]. An unknown or unreadable time stays shown rather
/// than silently dropping the PR.
pub fn done_pr_shown(done_at: Option<&str>, now: chrono::DateTime<chrono::Utc>) -> bool {
    let Some(at) = done_at.and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok()) else {
        return true;
    };
    now.signed_duration_since(at.with_timezone(&chrono::Utc))
        .to_std()
        .map_or(true, |age| age < DONE_PR_SHOWN_FOR)
}

/// Whether `item` of `watched` is sent to the coordinator by itself at
/// `now`: actionable, not told or dismissed, newer than
/// [`AUTO_TELL_MAX_AGE`], and still true of the PR's latest read (open; a
/// failure or conflict still on its head commit), so a resolved condition
/// is never sent late.
pub fn auto_tell_due(
    watched: &WatchedPr,
    item: &NewsItem,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    if item.told || item.dismissed || !tells_by_itself(item) || watched.done() {
        return false;
    }
    let Some(at) = chrono::DateTime::parse_from_rfc3339(&item.at).ok() else {
        return false;
    };
    let fresh = now
        .signed_duration_since(at.with_timezone(&chrono::Utc))
        .to_std()
        .map_or(true, |age| age < AUTO_TELL_MAX_AGE);
    if !fresh {
        return false;
    }
    let snapshot = &watched.snapshot;
    let head = snapshot
        .core
        .as_ref()
        .map(|core| core.head_sha.as_str())
        .unwrap_or_default();
    match item.kind {
        NewsKind::ChecksFailed => {
            item.key == format!("checks_failed:{head}") && snapshot.checks() == ChecksState::Fail
        }
        NewsKind::Conflicting => {
            item.key == format!("conflicting:{head}") && snapshot.conflicting() == Some(true)
        }
        _ => true,
    }
}

/// Whether a merge conflict in `next` is settled: GitHub reported it on the
/// read before as well, for the same head commit and base branch. GitHub
/// reports "dirty" or not mergeable for a while as it recomputes after a
/// merge lower in a stack, so one read is not enough to call it a conflict.
pub fn conflict_settled(previous: &PrSnapshot, next: &PrSnapshot) -> bool {
    let (Some(was), Some(now)) = (previous.core.as_ref(), next.core.as_ref()) else {
        return false;
    };
    previous.conflicting() == Some(true)
        && next.conflicting() == Some(true)
        && was.head_sha == now.head_sha
        && was.base_ref == now.base_ref
}

/// The news between `previous` and `next` as `(key, kind, text)`, given the
/// user's login `me`. Keys name what happened (the head commit for checks
/// and conflicts, the activity ids for comments) so a condition that comes
/// back is not reported twice.
pub fn news_between(
    previous: &PrSnapshot,
    next: &PrSnapshot,
    me: &str,
) -> Vec<(String, NewsKind, String)> {
    let mut out = Vec::new();
    let Some(core) = next.core.as_ref() else {
        return out;
    };
    let sha = core.head_sha.as_str();
    let was = previous.state();
    match next.state() {
        Some(PrState::Merged) if was != Some(PrState::Merged) => {
            out.push(("merged".to_string(), NewsKind::Merged, "merged".to_string()));
        }
        Some(PrState::Closed) if was != Some(PrState::Closed) => {
            out.push(("closed".to_string(), NewsKind::Closed, "closed".to_string()));
        }
        _ => {}
    }
    let still_open = matches!(next.state(), Some(PrState::Open | PrState::Draft));
    if still_open && next.checks_sha == sha {
        if next.checks() == ChecksState::Fail {
            let failing = next.failing_checks();
            out.push((
                format!("checks_failed:{sha}"),
                NewsKind::ChecksFailed,
                format!("checks failed: {}", shorten_list(&failing, 3)),
            ));
        } else if next.required_passed() {
            let text = if next.required_checks().is_empty() {
                "checks passed"
            } else {
                "required checks passed"
            };
            out.push((
                format!("required_passed:{sha}"),
                NewsKind::RequiredChecksPassed,
                text.to_string(),
            ));
        }
    }
    // A baseline read (no previous core) reports nothing, but records the
    // conflict it shows so it is not news on the next read.
    let settled = previous.core.is_none() || conflict_settled(previous, next);
    if still_open && next.conflicting() == Some(true) && settled {
        out.push((
            format!("conflicting:{sha}"),
            NewsKind::Conflicting,
            "has merge conflicts".to_string(),
        ));
    }
    let known: BTreeSet<&str> = previous.activity().map(|a| a.id.as_str()).collect();
    let fresh: Vec<&Activity> = next
        .activity()
        .filter(|activity| !known.contains(activity.id.as_str()))
        .filter(|activity| !activity.author.eq_ignore_ascii_case(me))
        .collect();
    if let Some(first) = fresh.first() {
        let mut authors: Vec<&str> = Vec::new();
        for activity in &fresh {
            if !authors.contains(&activity.author.as_str()) {
                authors.push(activity.author.as_str());
            }
        }
        let reviews = fresh.iter().filter(|a| a.id.starts_with("review:")).count();
        let comments = fresh.len() - reviews;
        let mut parts = Vec::new();
        if reviews > 0 {
            parts.push(plural(reviews, "review"));
        }
        if comments > 0 {
            parts.push(plural(comments, "comment"));
        }
        out.push((
            format!("activity:{}", first.id),
            NewsKind::NewActivity,
            format!(
                "new {} from {}",
                parts.join(" and "),
                shorten_list(
                    &authors.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
                    3
                )
            ),
        ));
    }
    out
}

fn plural(count: usize, word: &str) -> String {
    if count == 1 {
        format!("1 {word}")
    } else {
        format!("{count} {word}s")
    }
}

fn shorten_list(items: &[String], max: usize) -> String {
    if items.is_empty() {
        return "unnamed".to_string();
    }
    let mut text = items
        .iter()
        .take(max)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if items.len() > max {
        text.push_str(&format!(" +{}", items.len() - max));
    }
    text
}

// ---------------------------------------------------------------------------
// One watched PR.

/// What the watch keeps per PR (persisted in [`STATE_FILE_NAME`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchedPr {
    pub key: PrKey,
    #[serde(default)]
    pub snapshot: PrSnapshot,
    /// Request path -> ETag of the answer `snapshot` holds.
    #[serde(default)]
    pub etags: BTreeMap<String, String>,
    /// Keys of news already reported.
    #[serde(default)]
    pub reported: BTreeSet<String>,
    #[serde(default)]
    pub news: Vec<NewsItem>,
    /// Reviews and comments from others since the user last pressed Review.
    #[serde(default)]
    pub unseen_comments: u32,
    /// RFC 3339 UTC of the last poll, answered or failed.
    #[serde(default)]
    pub checked_at: Option<String>,
    /// Why the last poll failed.
    #[serde(default)]
    pub error: Option<String>,
}

impl WatchedPr {
    pub fn new(key: PrKey) -> Self {
        Self {
            key,
            snapshot: PrSnapshot::default(),
            etags: BTreeMap::new(),
            reported: BTreeSet::new(),
            news: Vec::new(),
            unseen_comments: 0,
            checked_at: None,
            error: None,
        }
    }

    /// Merged or closed: no longer polled.
    pub fn done(&self) -> bool {
        self.snapshot.state().is_some_and(PrState::is_final)
    }

    /// When the PR finished: the `at` of its Merged / Closed news if it has
    /// one, else the last read (a done PR is no longer polled, so that is
    /// when the watch saw it done). `None` while it is not done.
    pub fn done_at(&self) -> Option<&str> {
        if !self.done() {
            return None;
        }
        self.news
            .iter()
            .rev()
            .find(|item| matches!(item.kind, NewsKind::Merged | NewsKind::Closed))
            .map(|item| item.at.as_str())
            .or(self.checked_at.as_deref())
    }

    /// The checks gate of the latest read; a PR not read yet is pending.
    pub fn checks_gate(&self) -> ChecksGate {
        ChecksGate::from_checks(
            self.snapshot
                .core
                .as_ref()
                .map(|_| self.snapshot.gate_checks()),
        )
    }

    /// `interval`, shortened to [`PENDING_INTERVAL`] while the last read
    /// had pending checks or while an open, non-draft PR is waiting on review.
    pub fn interval_for(&self, interval: Duration) -> Duration {
        let Some(core) = self.snapshot.core.as_ref() else {
            return interval;
        };
        if core.state == Some(PrState::Draft) {
            return interval;
        }
        let pending_checks = self.snapshot.gate_checks() == ChecksState::Pending;
        let review_active = interval == OPEN_INTERVAL
            && core.state == Some(PrState::Open)
            && matches!(
                self.snapshot.review_decision(),
                ReviewDecision::ReviewRequested
                    | ReviewDecision::Approved
                    | ReviewDecision::ChangesRequested
            );
        if pending_checks || review_active {
            interval.min(PENDING_INTERVAL)
        } else {
            interval
        }
    }

    /// Whether a poll is due after `interval` at `now`.
    pub fn due(&self, interval: Duration, now: chrono::DateTime<chrono::Utc>) -> bool {
        if self.done() {
            return false;
        }
        let Some(at) = self
            .checked_at
            .as_deref()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
        else {
            return true;
        };
        let elapsed = now.signed_duration_since(at.with_timezone(&chrono::Utc));
        elapsed.to_std().is_ok_and(|elapsed| elapsed >= interval)
    }

    pub fn brief(&self) -> Option<PrBrief> {
        let core = self.snapshot.core.as_ref()?;
        Some(PrBrief {
            state: core.state?,
            head_repo: core.head_repo.clone(),
            head_ref: core.head_ref.clone(),
            base_ref: core.base_ref.clone(),
        })
    }

    /// News not dismissed, newest first. A merged or closed PR has none:
    /// its news is settled, though the stored items stay as they are.
    pub fn open_news(&self) -> impl Iterator<Item = &NewsItem> {
        let done = self.done();
        self.news
            .iter()
            .rev()
            .filter(move |item| !done && !item.dismissed)
    }

    /// Takes a fetched snapshot at `at` for user `me` and returns the news
    /// it brings. The first snapshot is the baseline: whatever it shows is
    /// marked reported, so only later changes are news.
    pub fn absorb(&mut self, fetched: Fetched, me: &str, at: &str) -> Vec<NewsItem> {
        let baseline = self.snapshot.core.is_none();
        let found = news_between(&self.snapshot, &fetched.snapshot, me);
        let (fresh_activity, approvals_only) = {
            let known: BTreeSet<&str> = self.snapshot.activity().map(|a| a.id.as_str()).collect();
            let fresh: Vec<&Activity> = fetched
                .snapshot
                .activity()
                .filter(|a| !known.contains(a.id.as_str()) && !a.author.eq_ignore_ascii_case(me))
                .collect();
            let approvals_only = !fresh.is_empty()
                && fresh
                    .iter()
                    .all(|a| a.id.starts_with("review:") && a.review_state == "APPROVED");
            (fresh.len() as u32, approvals_only)
        };
        self.snapshot = fetched.snapshot;
        self.etags = fetched.etags;
        self.checked_at = Some(at.to_string());
        self.error = None;
        let mut added = Vec::new();
        for (key, kind, text) in found {
            if !self.reported.insert(key.clone()) || baseline {
                continue;
            }
            let item = NewsItem {
                key,
                kind,
                text,
                at: at.to_string(),
                dismissed: false,
                told: false,
                approvals_only: kind == NewsKind::NewActivity && approvals_only,
            };
            self.news.push(item.clone());
            added.push(item);
        }
        if !baseline {
            self.unseen_comments = self.unseen_comments.saturating_add(fresh_activity);
        }
        let excess = self.news.len().saturating_sub(NEWS_KEPT);
        self.news.drain(..excess);
        added
    }

    /// A poll of this PR failed.
    pub fn failed(&mut self, error: String, at: &str) {
        self.error = Some(error);
        self.checked_at = Some(at.to_string());
    }
}

/// The watch state file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchFile {
    /// Keyed by [`PrKey::id`].
    #[serde(default)]
    pub prs: BTreeMap<String, WatchedPr>,
}

impl WatchFile {
    pub fn path_in(config_dir: &Path) -> PathBuf {
        config_dir.join(STATE_FILE_NAME)
    }

    /// The file at `path`; missing is empty, unreadable is logged and empty
    /// (the file is left alone until the next save replaces it).
    #[cfg(feature = "agent-host")]
    pub fn load(path: &Path) -> Self {
        let loaded = crate::file_read_cache::read(path, || match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
                format!(
                    "[pr-watch] {} is not a watch file ({error}); starting empty",
                    path.display()
                )
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(format!(
                "[pr-watch] cannot read {}: {error}; starting empty",
                path.display()
            )),
        });
        loaded.unwrap_or_else(|error| {
            eprintln!("{error}");
            Self::default()
        })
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
}

// ---------------------------------------------------------------------------
// Accounts and commands.

/// The gh account `owner`'s repos run as: the `github_accounts` mapping
/// (owner matched case-insensitively), else `None` for gh's active account.
pub fn account_for(owner: &str, accounts: &BTreeMap<String, String>) -> Option<String> {
    accounts
        .iter()
        .find(|(mapped, _)| mapped.trim().eq_ignore_ascii_case(owner))
        .map(|(_, user)| user.trim().to_string())
        .filter(|user| !user.is_empty())
}

/// A GitHub login that is safe to put on a command line unquoted.
pub fn valid_login(login: &str) -> bool {
    !login.is_empty()
        && login.len() <= 39
        && login
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// What the user can do to a PR from its row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrAction {
    Approve,
    Merge(MergeMethod),
    /// Mark a draft ready for review.
    Ready,
}

impl PrAction {
    pub fn verb(self) -> &'static str {
        match self {
            PrAction::Approve => "Approve",
            PrAction::Merge(_) => "Merge",
            PrAction::Ready => "Ready for review",
        }
    }
}

/// The `gh` arguments of `action` on `key`.
pub fn action_args(action: PrAction, key: &PrKey) -> Vec<String> {
    let number = key.number.to_string();
    match action {
        PrAction::Approve => vec![
            "pr".into(),
            "review".into(),
            number,
            "--repo".into(),
            key.repo.clone(),
            "--approve".into(),
        ],
        PrAction::Merge(method) => vec![
            "pr".into(),
            "merge".into(),
            number,
            "--repo".into(),
            key.repo.clone(),
            method.flag().into(),
        ],
        PrAction::Ready => vec![
            "pr".into(),
            "ready".into(),
            number,
            "--repo".into(),
            key.repo.clone(),
        ],
    }
}

/// The command exactly as it runs, for the confirmation:
/// `GH_TOKEN="$(gh auth token --user <user>)" gh pr merge 12 --repo acme/api --merge`,
/// without the token prefix for gh's active account.
pub fn action_command_line(action: PrAction, key: &PrKey, account: Option<&str>) -> String {
    let command = format!("gh {}", action_args(action, key).join(" "));
    match account {
        Some(user) => format!("GH_TOKEN=\"$(gh auth token --user {user})\" {command}"),
        None => command,
    }
}

/// A `gh` command with no token from GitTerm's own environment: `GH_TOKEN`
/// for `account` when given, else gh's active account.
#[cfg(feature = "agent-host")]
fn gh_async(token: Option<&str>) -> Result<tokio::process::Command, String> {
    poll_checkpoint()?;
    let std_command = crate::gh_identity::gh_command().map_err(|error| error.to_string())?;
    let mut command = tokio::process::Command::from(std_command);
    command
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(token) = token {
        command.env("GH_TOKEN", token);
    }
    Ok(command)
}

#[cfg(feature = "agent-host")]
tokio::task_local! {
    static POLL_CANCELLED: fn() -> bool;
}

/// The desktop supplies its shutdown flag; other consumers keep normal polling.
#[cfg(feature = "agent-host")]
pub async fn with_poll_cancellation<T>(
    cancelled: fn() -> bool,
    future: impl std::future::Future<Output = T>,
) -> T {
    POLL_CANCELLED.scope(cancelled, future).await
}

#[cfg(feature = "agent-host")]
fn poll_checkpoint() -> Result<(), String> {
    if POLL_CANCELLED
        .try_with(|cancelled| cancelled())
        .unwrap_or(false)
    {
        Err("PR poll cancelled at shutdown".into())
    } else {
        Ok(())
    }
}

#[cfg(feature = "agent-host")]
async fn output_within(
    mut command: tokio::process::Command,
    what: &str,
) -> Result<std::process::Output, String> {
    poll_checkpoint()?;
    let output = tokio::time::timeout(GH_TIMEOUT, command.output()).await;
    // Keep an in-flight child alive, but discard its result and start no more calls.
    poll_checkpoint()?;
    match output {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(error)) => Err(format!("{what}: {error}")),
        Err(_) => Err(format!("{what}: timed out after {}s", GH_TIMEOUT.as_secs())),
    }
}

/// `gh auth token --user <user>`: the token commands for `user` carry.
#[cfg(feature = "agent-host")]
pub async fn account_token(user: &str) -> Result<String, String> {
    if !valid_login(user) {
        return Err(format!("{user:?} is not a GitHub login"));
    }
    let mut command = gh_async(None)?;
    command.args(["auth", "token", "--user", user]);
    let what = format!("gh auth token --user {user}");
    let output = output_within(command, &what).await?;
    if !output.status.success() {
        return Err(format!(
            "{what}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if token.is_empty() {
        return Err(format!("{what} printed no token"));
    }
    Ok(token)
}

/// Runs `action` on `key` as `account` (gh's active account when `None`)
/// and returns what gh printed. Only ever called from the user's click in
/// the confirmation.
#[cfg(feature = "agent-host")]
pub async fn run_action(
    action: PrAction,
    key: PrKey,
    account: Option<String>,
) -> Result<String, String> {
    let token = match account.as_deref() {
        Some(user) => Some(account_token(user).await?),
        None => None,
    };
    run_action_with_token(action, key, token.as_deref(), account.as_deref(), None).await
}

/// Runs with the same credential that was verified by the Live confirmation.
/// Iced keeps its existing argv; Live supplies the guarded head.
#[cfg(feature = "agent-host")]
pub async fn run_action_with_token(
    action: PrAction,
    key: PrKey,
    token: Option<&str>,
    account: Option<&str>,
    expected_head: Option<&str>,
) -> Result<String, String> {
    run_action_using(action, &key, token, account, expected_head, &mut GhClient).await
}

// Keep the real command boundary replaceable without spawning gh in tests.
#[cfg(feature = "agent-host")]
trait PrClient {
    async fn read(
        &mut self,
        path: &str,
        etag: Option<&str>,
        token: Option<&str>,
    ) -> Result<ApiResponse, String>;
    async fn write(
        &mut self,
        args: &[String],
        what: &str,
        token: Option<&str>,
    ) -> Result<String, String>;
}

#[cfg(feature = "agent-host")]
struct GhClient;
#[cfg(feature = "agent-host")]
impl PrClient for GhClient {
    async fn read(
        &mut self,
        path: &str,
        etag: Option<&str>,
        token: Option<&str>,
    ) -> Result<ApiResponse, String> {
        gh_api(path, etag, token).await
    }
    async fn write(
        &mut self,
        args: &[String],
        what: &str,
        token: Option<&str>,
    ) -> Result<String, String> {
        let mut command = gh_async(token)?;
        command.args(args);
        let output = output_within(command, what).await?;
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if output.status.success() {
            Ok(if stdout.is_empty() { stderr } else { stdout })
        } else {
            Err(format!(
                "{what} failed: {}",
                if stderr.is_empty() { stdout } else { stderr }
            ))
        }
    }
}

#[cfg(feature = "agent-host")]
async fn run_action_using(
    action: PrAction,
    key: &PrKey,
    token: Option<&str>,
    account: Option<&str>,
    expected_head: Option<&str>,
    client: &mut impl PrClient,
) -> Result<String, String> {
    let mut args = action_args(action, key);
    if let Some(head) = expected_head {
        match action {
            PrAction::Approve => {
                args = vec![
                    "api".into(),
                    "--method".into(),
                    "POST".into(),
                    format!("repos/{}/pulls/{}/reviews", key.repo, key.number),
                    "-H".into(),
                    "Accept: application/vnd.github+json".into(),
                    "--raw-field".into(),
                    "event=APPROVE".into(),
                    "--raw-field".into(),
                    format!("commit_id={head}"),
                ];
            }
            PrAction::Merge(_) => args.extend(["--match-head-commit".into(), head.into()]),
            PrAction::Ready => {
                // Ready has no server-side head precondition. Minimize the race
                // with an unconditional read immediately before the write.
                let path = format!("repos/{}/pulls/{}", key.repo, key.number);
                let mut reader = Reader {
                    token,
                    previous: &BTreeMap::new(),
                    etags: BTreeMap::new(),
                };
                let Read::Changed(value) = reader.read(&path, client).await? else {
                    return Err("Fresh PR head is missing; refresh and reopen".into());
                };
                if parse_pull(&value)?.head_sha != head {
                    return Err("PR head moved before Ready; refresh and reopen".into());
                }
            }
        }
    }
    client
        .write(&args, &action_command_line(action, key, account), token)
        .await
}

/// A branch discovery retains creation time for delegation attribution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchPr {
    pub pr: PrRef,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// PRs on a delegated task's head branch, using the watch's account and
/// command isolation. An empty answer is successful and may be read again.
#[cfg(feature = "agent-host")]
pub async fn branch_prs(
    repo: &str,
    branch: &str,
    account: Option<String>,
) -> Result<Vec<BranchPr>, String> {
    if !crate::merge_plan::valid_repo(repo) || branch.is_empty() {
        return Err(format!(
            "invalid PR lookup repo {repo:?} or branch {branch:?}"
        ));
    }
    let token = match account.as_deref() {
        Some(user) => Some(account_token(user).await?),
        None => None,
    };
    let mut command = gh_async(token.as_deref())?;
    command.args([
        "pr",
        "list",
        "--repo",
        repo,
        "--head",
        branch,
        "--state",
        "all",
        "--json",
        "number,url,createdAt,headRepository",
    ]);
    let what = format!("gh pr list --repo {repo} --head {branch}");
    let output = output_within(command, &what).await?;
    if !output.status.success() {
        return Err(format!(
            "{what}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    parse_branch_prs(repo, &output.stdout).map_err(|error| format!("{what}: {error}"))
}

#[cfg(any(feature = "agent-host", test))]
fn parse_branch_prs(repo: &str, bytes: &[u8]) -> Result<Vec<BranchPr>, String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct HeadRepository {
        name_with_owner: String,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct BranchPrAnswer {
        number: u64,
        url: String,
        created_at: chrono::DateTime<chrono::Utc>,
        head_repository: Option<HeadRepository>,
    }
    let prs: Vec<BranchPrAnswer> =
        serde_json::from_slice(bytes).map_err(|error| format!("decode PRs: {error}"))?;
    prs.into_iter()
        // --repo selects the base repository; --head alone also matches forks.
        .filter(|pr| {
            pr.head_repository
                .as_ref()
                .is_some_and(|head| head.name_with_owner.eq_ignore_ascii_case(repo))
        })
        .map(|pr| {
            let key = PrKey::new(repo, pr.number);
            if pr.number == 0 || !pr.url.eq_ignore_ascii_case(&key.url()) {
                return Err(format!("invalid PR number or URL for {}", key.label()));
            }
            Ok(BranchPr {
                pr: PrRef {
                    extra: Default::default(),
                    repo: repo.to_string(),
                    number: pr.number,
                    url: pr.url,
                },
                created_at: pr.created_at,
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Conditional REST through `gh api -i`.

/// One answer of `gh api -i`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiResponse {
    pub status: u16,
    pub etag: Option<String>,
    pub body: String,
}

/// Parses `gh api -i` output: a status line (`HTTP/2.0 200 OK`), headers,
/// a blank line, the body. `None` when no status line leads it.
pub fn parse_api_response(output: &str) -> Option<ApiResponse> {
    let mut lines = output.split_inclusive('\n');
    let status_line = lines.next()?;
    let mut words = status_line.split_whitespace();
    if !words.next()?.starts_with("HTTP/") {
        return None;
    }
    let status: u16 = words.next()?.parse().ok()?;
    let mut etag = None;
    let mut offset = status_line.len();
    let mut body = String::new();
    for line in lines {
        offset += line.len();
        let header = line.trim_end_matches(['\r', '\n']);
        if header.is_empty() {
            body = output.get(offset..).unwrap_or_default().to_string();
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            if name.trim().eq_ignore_ascii_case("etag") {
                etag = Some(value.trim().to_string());
            }
        }
    }
    Some(ApiResponse { status, etag, body })
}

/// GETs `path` with `If-None-Match: etag` when one is known.
#[cfg(feature = "agent-host")]
async fn gh_api(
    path: &str,
    etag: Option<&str>,
    token: Option<&str>,
) -> Result<ApiResponse, String> {
    let mut command = gh_async(token)?;
    command.args(["api", "-i", "-H", "Accept: application/vnd.github+json"]);
    if let Some(etag) = etag {
        command.args(["-H", &format!("If-None-Match: {etag}")]);
    }
    command.arg(path);
    let what = format!("gh api {path}");
    let output = output_within(command, &what).await?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    match parse_api_response(&stdout) {
        Some(response) => Ok(response),
        None => Err(format!(
            "{what}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
    }
}

/// One conditional read in a poll: what came back, new or unchanged.
#[cfg(feature = "agent-host")]
enum Read {
    Changed(Value),
    Unchanged,
}

#[cfg(feature = "agent-host")]
struct Reader<'a> {
    token: Option<&'a str>,
    previous: &'a BTreeMap<String, String>,
    etags: BTreeMap<String, String>,
}

#[cfg(feature = "agent-host")]
impl Reader<'_> {
    /// Reads `path`; a 304 is `Unchanged` (the previous ETag carries over),
    /// anything but 200 or 304 an error naming the status.
    async fn read(&mut self, path: &str, client: &mut impl PrClient) -> Result<Read, String> {
        let known = self.previous.get(path).map(String::as_str);
        let response = client.read(path, known, self.token).await?;
        match response.status {
            304 => {
                if let Some(etag) = known {
                    self.etags.insert(path.to_string(), etag.to_string());
                }
                Ok(Read::Unchanged)
            }
            200 => {
                let value: Value = serde_json::from_str(&response.body)
                    .map_err(|error| format!("gh api {path}: answer is not JSON: {error}"))?;
                if let Some(etag) = response.etag {
                    self.etags.insert(path.to_string(), etag);
                }
                Ok(Read::Changed(value))
            }
            status => Err(format!(
                "gh api {path}: HTTP {status}: {}",
                api_message(&response.body)
            )),
        }
    }
}

#[cfg(feature = "agent-host")]
fn api_message(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| body.chars().take(200).collect())
}

fn str_at<'a>(value: &'a Value, path: &[&str]) -> &'a str {
    let mut current = value;
    for key in path {
        match current.get(key) {
            Some(next) => current = next,
            None => return "",
        }
    }
    current.as_str().unwrap_or("")
}

/// The pull JSON as a [`PullCore`].
pub fn parse_pull(value: &Value) -> Result<PullCore, String> {
    let state = match (
        str_at(value, &["state"]),
        value
            .get("merged")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || value.get("merged_at").is_some_and(|at| !at.is_null()),
        value.get("draft").and_then(Value::as_bool).unwrap_or(false),
    ) {
        ("open", _, true) => PrState::Draft,
        ("open", _, false) => PrState::Open,
        ("closed", true, _) => PrState::Merged,
        ("closed", false, _) => PrState::Closed,
        (other, _, _) => return Err(format!("pull has unknown state {other:?}")),
    };
    Ok(PullCore {
        title: str_at(value, &["title"]).to_string(),
        state: Some(state),
        url: str_at(value, &["html_url"]).to_string(),
        author: str_at(value, &["user", "login"]).to_string(),
        head_repo: str_at(value, &["head", "repo", "full_name"]).to_string(),
        head_ref: str_at(value, &["head", "ref"]).to_string(),
        head_sha: str_at(value, &["head", "sha"]).to_string(),
        base_ref: str_at(value, &["base", "ref"]).to_string(),
        mergeable: value.get("mergeable").and_then(Value::as_bool),
        mergeable_state: str_at(value, &["mergeable_state"]).to_string(),
        requested_reviewers: value
            .get("requested_reviewers")
            .and_then(Value::as_array)
            .map_or(0, |list| list.len() as u32)
            + value
                .get("requested_teams")
                .and_then(Value::as_array)
                .map_or(0, |list| list.len() as u32),
    })
}

/// `commits/{sha}/check-runs` as check items.
pub fn parse_check_runs(value: &Value) -> Vec<CheckItem> {
    value
        .get("check_runs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|run| {
            let outcome = if str_at(run, &["status"]) != "completed" {
                CheckOutcome::Pending
            } else {
                match str_at(run, &["conclusion"]) {
                    "success" | "neutral" | "skipped" => CheckOutcome::Pass,
                    _ => CheckOutcome::Fail,
                }
            };
            CheckItem {
                name: str_at(run, &["name"]).to_string(),
                outcome,
            }
        })
        .collect()
}

/// `commits/{sha}/status` (combined) as check items.
pub fn parse_statuses(value: &Value) -> Vec<CheckItem> {
    value
        .get("statuses")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|status| CheckItem {
            name: str_at(status, &["context"]).to_string(),
            outcome: match str_at(status, &["state"]) {
                "success" => CheckOutcome::Pass,
                "pending" => CheckOutcome::Pending,
                _ => CheckOutcome::Fail,
            },
        })
        .collect()
}

/// Required check names in `branches/{base}` (classic protection).
pub fn parse_branch_required(value: &Value) -> Vec<String> {
    let checks = value
        .get("protection")
        .and_then(|protection| protection.get("required_status_checks"));
    let mut names: Vec<String> = Vec::new();
    let contexts = checks
        .and_then(|checks| checks.get("contexts"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    let listed = checks
        .and_then(|checks| checks.get("checks"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|check| check.get("context").and_then(Value::as_str));
    for name in contexts.chain(listed) {
        if !names.iter().any(|known| known == name) {
            names.push(name.to_string());
        }
    }
    names
}

/// Required check names in `rules/branches/{base}` (rulesets).
pub fn parse_rules_required(value: &Value) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for rule in value.as_array().into_iter().flatten() {
        if str_at(rule, &["type"]) != "required_status_checks" {
            continue;
        }
        let checks = rule
            .get("parameters")
            .and_then(|parameters| parameters.get("required_status_checks"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|check| check.get("context").and_then(Value::as_str));
        for name in checks {
            if !names.iter().any(|known| known == name) {
                names.push(name.to_string());
            }
        }
    }
    names
}

/// A list of reviews (`prefix` "review") or comments ("comment", "line").
pub fn parse_activity(value: &Value, prefix: &str) -> Vec<Activity> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_u64)?;
            let review_state = str_at(item, &["state"]).to_string();
            // A review still being written is not news yet.
            if prefix == "review" && review_state == "PENDING" {
                return None;
            }
            Some(Activity {
                id: format!("{prefix}:{id}"),
                author: str_at(item, &["user", "login"]).to_string(),
                review_state: if prefix == "review" {
                    review_state
                } else {
                    String::new()
                },
            })
        })
        .collect()
}

/// A branch name as one path segment's worth of URL (slashes kept, as the
/// branches endpoints take them).
#[cfg(any(feature = "agent-host", test))]
fn branch_path(branch: &str) -> String {
    branch
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'/') {
                (byte as char).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

/// A snapshot and the ETags of the answers it is made of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetched {
    pub snapshot: PrSnapshot,
    pub etags: BTreeMap<String, String>,
}

#[cfg(any(feature = "agent-host", test))]
fn etags_for_pull(
    key: &PrKey,
    previous: &PrSnapshot,
    etags: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut usable = etags.clone();
    if previous
        .core
        .as_ref()
        .is_none_or(|core| core.head_repo.is_empty())
    {
        usable.remove(&format!("repos/{}/pulls/{}", key.repo, key.number));
    }
    usable
}

/// Fetches `key` given its previous snapshot and ETags. Merged or closed,
/// only the pull is read.
#[cfg(feature = "agent-host")]
pub async fn fetch_pr(
    key: &PrKey,
    previous: &PrSnapshot,
    etags: &BTreeMap<String, String>,
    token: Option<&str>,
) -> Result<Fetched, String> {
    fetch_pr_using(key, previous, etags, token, false, &mut GhClient).await
}

/// Live confirmation refuses incomplete required-check reads instead of
/// comparing the opening snapshot with stale fallback data.
#[cfg(feature = "agent-host")]
pub async fn fetch_pr_strict(
    key: &PrKey,
    previous: &PrSnapshot,
    token: Option<&str>,
) -> Result<Fetched, String> {
    fetch_pr_using(key, previous, &BTreeMap::new(), token, true, &mut GhClient).await
}

#[cfg(feature = "agent-host")]
async fn fetch_pr_using(
    key: &PrKey,
    previous: &PrSnapshot,
    etags: &BTreeMap<String, String>,
    token: Option<&str>,
    strict: bool,
    client: &mut impl PrClient,
) -> Result<Fetched, String> {
    let repo = &key.repo;
    let pull_path = format!("repos/{repo}/pulls/{}", key.number);
    let usable_etags = etags_for_pull(key, previous, etags);
    let mut reader = Reader {
        token,
        previous: &usable_etags,
        etags: BTreeMap::new(),
    };
    let mut snapshot = previous.clone();
    match reader.read(&pull_path, client).await? {
        Read::Changed(value) => snapshot.core = Some(parse_pull(&value)?),
        Read::Unchanged if previous.core.is_some() => {}
        Read::Unchanged => return Err(format!("gh api {pull_path}: 304 with nothing cached")),
    }
    let Some(core) = snapshot.core.clone() else {
        return Err(format!("gh api {pull_path}: no pull read"));
    };
    if core.state.is_some_and(PrState::is_final) {
        return Ok(Fetched {
            snapshot,
            etags: reader.etags,
        });
    }

    // Checks of the head commit; a new head starts them over.
    if snapshot.checks_sha != core.head_sha {
        snapshot.checks_sha = core.head_sha.clone();
        snapshot.check_runs.clear();
        snapshot.statuses.clear();
    }
    if !core.head_sha.is_empty() {
        let runs = format!("repos/{repo}/commits/{}/check-runs?{PAGE}", core.head_sha);
        if let Read::Changed(value) = reader.read(&runs, client).await? {
            snapshot.check_runs = parse_check_runs(&value);
        }
        let status = format!("repos/{repo}/commits/{}/status?{PAGE}", core.head_sha);
        if let Read::Changed(value) = reader.read(&status, client).await? {
            snapshot.statuses = parse_statuses(&value);
        }
        if !snapshot.check_runs.is_empty() || !snapshot.statuses.is_empty() {
            snapshot.had_checks = true;
        }
    }

    // Required checks of the base branch. A source the token cannot read
    // (protection is hidden from some tokens) keeps what it had and is
    // logged.
    if strict && (core.head_sha.is_empty() || core.base_ref.is_empty()) {
        return Err("PR head or base is unknown; refresh and reopen".into());
    }
    if !core.base_ref.is_empty() {
        let base = branch_path(&core.base_ref);
        let protection = format!("repos/{repo}/branches/{base}");
        match reader.read(&protection, client).await {
            Ok(Read::Changed(value)) => snapshot.required = parse_branch_required(&value),
            Ok(Read::Unchanged) => {}
            Err(error) if strict => return Err(format!("Cannot verify required checks: {error}")),
            Err(error) => eprintln!("[pr-watch] {}: required checks: {error}", key.label()),
        }
        let rules = format!("repos/{repo}/rules/branches/{base}");
        match reader.read(&rules, client).await {
            Ok(Read::Changed(value)) => snapshot.required_rules = parse_rules_required(&value),
            Ok(Read::Unchanged) => {}
            Err(error) if strict => return Err(format!("Cannot verify required checks: {error}")),
            Err(error) => eprintln!("[pr-watch] {}: ruleset checks: {error}", key.label()),
        }
    }

    // Reviews and comments.
    let reviews = format!("repos/{repo}/pulls/{}/reviews?{PAGE}", key.number);
    if let Read::Changed(value) = reader.read(&reviews, client).await? {
        snapshot.reviews = parse_activity(&value, "review");
    }
    let mut comments: Vec<Activity> = previous.comments.clone();
    let mut comments_changed = false;
    let mut by_prefix: HashMap<&str, Vec<Activity>> = HashMap::new();
    for (path, prefix) in [
        (
            format!("repos/{repo}/issues/{}/comments?{PAGE}", key.number),
            "comment",
        ),
        (
            format!("repos/{repo}/pulls/{}/comments?{PAGE}", key.number),
            "line",
        ),
    ] {
        if let Read::Changed(value) = reader.read(&path, client).await? {
            comments_changed = true;
            by_prefix.insert(prefix, parse_activity(&value, prefix));
        }
    }
    if comments_changed {
        for (prefix, fresh) in by_prefix {
            let tag = format!("{prefix}:");
            comments.retain(|activity| !activity.id.starts_with(&tag));
            comments.extend(fresh);
        }
        snapshot.comments = comments;
    }
    Ok(Fetched {
        snapshot,
        etags: reader.etags,
    })
}

/// The login a token (or gh's active account) authenticates as.
#[cfg(feature = "agent-host")]
pub async fn login_of(token: Option<&str>) -> Result<String, String> {
    let response = gh_api("user", None, token).await?;
    if response.status != 200 {
        return Err(format!(
            "gh api user: HTTP {}: {}",
            response.status,
            api_message(&response.body)
        ));
    }
    let value: Value = serde_json::from_str(&response.body)
        .map_err(|error| format!("gh api user: answer is not JSON: {error}"))?;
    let login = str_at(&value, &["login"]);
    if login.is_empty() {
        return Err("gh api user: no login in the answer".to_string());
    }
    Ok(login.to_string())
}

// ---------------------------------------------------------------------------
// The poll.

/// One PR a poll reads, with what the watch already has of it.
#[derive(Debug, Clone)]
pub struct PollItem {
    pub key: PrKey,
    /// The mapped account for the repo owner; `None` for gh's active one.
    pub account: Option<String>,
    pub snapshot: PrSnapshot,
    pub etags: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default)]
pub struct PollRequest {
    pub items: Vec<PollItem>,
}

/// What one PR's poll produced.
#[derive(Debug, Clone)]
pub struct PollResult {
    pub key: PrKey,
    /// The fetched snapshot and the login of the account that read it.
    pub fetched: Result<(Fetched, String), String>,
}

#[derive(Debug, Clone, Default)]
pub struct PollOutcome {
    pub results: Vec<PollResult>,
    /// Logins per account (`None` = gh's active account), for the
    /// confirmation's "runs as".
    pub logins: Vec<(Option<String>, String)>,
    /// PRs left for the next poll because the deadline passed.
    pub skipped: usize,
}

/// Reads every item, account by account, sequentially; never writes. An
/// account whose token or login cannot be read fails its items.
#[cfg(feature = "agent-host")]
pub async fn poll(request: PollRequest) -> PollOutcome {
    let started = Instant::now();
    let mut outcome = PollOutcome::default();
    let mut by_account: BTreeMap<Option<String>, Vec<PollItem>> = BTreeMap::new();
    for item in request.items {
        by_account
            .entry(item.account.clone())
            .or_default()
            .push(item);
    }
    for (account, items) in by_account {
        if poll_checkpoint().is_err() {
            break;
        }
        let identity = async {
            let token = match account.as_deref() {
                Some(user) => Some(account_token(user).await?),
                None => None,
            };
            let login = match account.as_deref() {
                Some(user) => user.to_string(),
                None => login_of(None).await?,
            };
            Ok::<_, String>((token, login))
        }
        .await;
        let (token, login) = match identity {
            Ok(identity) => identity,
            Err(error) => {
                let who = account.as_deref().unwrap_or("gh's active account");
                for item in items {
                    outcome.results.push(PollResult {
                        key: item.key,
                        fetched: Err(format!("{who}: {error}")),
                    });
                }
                continue;
            }
        };
        outcome.logins.push((account.clone(), login.clone()));
        for item in items {
            if poll_checkpoint().is_err() {
                break;
            }
            if started.elapsed() >= POLL_DEADLINE {
                outcome.skipped += 1;
                continue;
            }
            let fetched = fetch_pr(&item.key, &item.snapshot, &item.etags, token.as_deref())
                .await
                .map(|fetched| (fetched, login.clone()));
            outcome.results.push(PollResult {
                key: item.key,
                fetched,
            });
        }
    }
    outcome
}

/// `merge_plan_get`'s answer for `root`: the plan in merge order with live
/// state per PR from `watch`, the next to merge, and the `found` PRs the
/// plan does not list (`unplanned_prs`).
pub fn merge_plan_value(
    root: &str,
    plan: Option<&crate::merge_plan::MergePlan>,
    watch: &WatchFile,
    found: Vec<PrRef>,
) -> Value {
    use crate::merge_plan::{self, RowStatus};
    let live = |key: &PrKey| pr_live_value(watch.prs.get(&key.id()));
    let briefs: std::collections::HashMap<String, PrBrief> = watch
        .prs
        .iter()
        .filter_map(|(id, watched)| Some((id.clone(), watched.brief()?)))
        .collect();
    let rows = plan
        .map(|plan| merge_plan::order_plan(plan, &briefs))
        .unwrap_or_default();
    let entries: Vec<Value> = rows
        .iter()
        .map(|row| {
            let key = row.entry.key();
            let waits_for = match &row.status {
                RowStatus::Blocked(waits) => waits.clone(),
                _ => Vec::new(),
            };
            serde_json::json!({
                "position": row.entry.unordered_reason.is_none().then_some(row.position),
                "unordered_reason": row.entry.unordered_reason,
                "pr": key.label(),
                "repo": row.entry.repo,
                "number": row.entry.number,
                "url": key.url(),
                "step": row.entry.step,
                "after": row.entry.after,
                "stacked_on": if row.stacked { row.waits.first().cloned() } else { None },
                "hold": row.entry.hold,
                "method": row.entry.method.unwrap_or_default().label(),
                "note": row.entry.note,
                "status": row.status.label(),
                "waits_for": waits_for,
                "live": live(&key),
            })
        })
        .collect();
    let unplanned: Vec<Value> = found
        .into_iter()
        .filter(|pr| plan.is_none_or(|plan| plan.entry(&pr.key()).is_none()))
        .map(|pr| {
            serde_json::json!({
                "pr": pr.key().label(),
                "repo": pr.repo,
                "number": pr.number,
                "url": pr.url,
                "live": live(&pr.key()),
            })
        })
        .collect();
    serde_json::json!({
        "root_chat_id": root,
        "updated_at": plan.map(|plan| plan.updated_at.clone()),
        "source": plan.and_then(|plan| plan.source.as_deref()),
        "next": merge_plan::next_to_merge(&rows).map(|row| row.entry.key().label()),
        "entries": entries,
        "unplanned_prs": unplanned,
    })
}

/// One PR's live state for the merge plan tools; `null` when unwatched.
pub fn pr_live_value(watched: Option<&WatchedPr>) -> Value {
    let Some(watched) = watched else {
        return Value::Null;
    };
    let Some(core) = watched.snapshot.core.as_ref() else {
        return serde_json::json!({ "checked_at": watched.checked_at, "error": watched.error });
    };
    let s = &watched.snapshot;
    serde_json::json!({
        "title": core.title,
        "state": core.state.map(|state| state.label()),
        "head": core.head_ref,
        "base": core.base_ref,
        "checks": s.checks().label(),
        "failing_checks": s.failing_checks(),
        "required_checks_passed": s.required_passed(),
        "review": s.review_decision().label(),
        "conflicting": s.conflicting(),
        "checked_at": watched.checked_at,
        "error": watched.error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "agent-host")]
    #[derive(Default)]
    struct FakePrClient {
        head: String,
        fail_path: Option<String>,
        reads: Vec<String>,
        writes: Vec<Vec<String>>,
    }
    #[cfg(feature = "agent-host")]
    impl PrClient for FakePrClient {
        async fn read(
            &mut self,
            path: &str,
            etag: Option<&str>,
            token: Option<&str>,
        ) -> Result<ApiResponse, String> {
            assert_eq!(token, Some("fixture-token"));
            assert!(etag.is_none());
            self.reads.push(path.into());
            if self.fail_path.as_deref() == Some(path) {
                return Ok(ApiResponse {
                    status: 403,
                    etag: None,
                    body: r#"{"message":"fixture denied"}"#.into(),
                });
            }
            let body = if path == "repos/owner/repo/pulls/53" {
                serde_json::json!({"state":"open","head":{"sha":self.head},"base":{"ref":"main"}})
            } else if path.contains("/branches/main") && !path.contains("/rules/") {
                serde_json::json!({"protection":{"required_status_checks":{"contexts":["build"]}}})
            } else {
                serde_json::json!([])
            };
            Ok(ApiResponse {
                status: 200,
                etag: None,
                body: body.to_string(),
            })
        }
        async fn write(
            &mut self,
            args: &[String],
            _: &str,
            token: Option<&str>,
        ) -> Result<String, String> {
            assert_eq!(token, Some("fixture-token"));
            self.writes.push(args.to_vec());
            Ok("done".into())
        }
    }

    #[cfg(feature = "agent-host")]
    #[tokio::test]
    async fn live_pr_f1_actions_pin_guarded_commit_and_preserve_iced_argv() {
        let key = PrKey::new("owner/repo", 53);
        for action in [
            PrAction::Approve,
            PrAction::Ready,
            PrAction::Merge(MergeMethod::Squash),
        ] {
            // A push after the guard read, before the write runner starts.
            let mut client = FakePrClient {
                head: "head-two".into(),
                ..Default::default()
            };
            let result = run_action_using(
                action,
                &key,
                Some("fixture-token"),
                None,
                Some("head-one"),
                &mut client,
            )
            .await;
            match action {
                PrAction::Approve => {
                    result.unwrap();
                    assert_eq!(
                        client.writes[0],
                        [
                            "api",
                            "--method",
                            "POST",
                            "repos/owner/repo/pulls/53/reviews",
                            "-H",
                            "Accept: application/vnd.github+json",
                            "--raw-field",
                            "event=APPROVE",
                            "--raw-field",
                            "commit_id=head-one"
                        ]
                    );
                }
                PrAction::Merge(_) => {
                    result.unwrap();
                    assert!(client.writes[0]
                        .ends_with(&["--match-head-commit".into(), "head-one".into()]));
                }
                PrAction::Ready => {
                    assert!(result.unwrap_err().contains("head moved before Ready"));
                    assert!(client.writes.is_empty());
                    assert_eq!(client.reads, ["repos/owner/repo/pulls/53"]);
                    client.head = "head-one".into();
                    run_action_using(
                        action,
                        &key,
                        Some("fixture-token"),
                        None,
                        Some("head-one"),
                        &mut client,
                    )
                    .await
                    .unwrap();
                    assert_eq!(client.writes[0], action_args(action, &key));
                }
            }
            client.reads.clear();
            client.writes.clear();
            run_action_using(action, &key, Some("fixture-token"), None, None, &mut client)
                .await
                .unwrap();
            assert_eq!(client.writes, [action_args(action, &key)]);
            assert!(client.reads.is_empty());
        }
    }

    #[cfg(feature = "agent-host")]
    #[tokio::test]
    async fn live_pr_f2_incomplete_required_checks_fail_closed() {
        let key = PrKey::new("owner/repo", 53);
        let previous = PrSnapshot {
            required: vec!["opening-check".into()],
            required_rules: vec!["opening-rule".into()],
            ..Default::default()
        };
        for path in [
            "repos/owner/repo/branches/main",
            "repos/owner/repo/rules/branches/main",
        ] {
            let mut client = FakePrClient {
                head: "head-one".into(),
                fail_path: Some(path.into()),
                ..Default::default()
            };
            let error = fetch_pr_using(
                &key,
                &previous,
                &BTreeMap::new(),
                Some("fixture-token"),
                true,
                &mut client,
            )
            .await
            .unwrap_err();
            assert!(error.contains("Cannot verify required checks"), "{error}");
            assert!(error.contains(path), "{error}");
            assert!(client.writes.is_empty());
            // Iced still tolerates unreadable protection/rulesets and keeps
            // the corresponding previous list.
            let fetched = fetch_pr_using(
                &key,
                &previous,
                &BTreeMap::new(),
                Some("fixture-token"),
                false,
                &mut client,
            )
            .await
            .unwrap();
            if path.contains("/rules/") {
                assert_eq!(fetched.snapshot.required_rules, previous.required_rules);
            } else {
                assert_eq!(fetched.snapshot.required, previous.required);
            }
        }
    }

    #[cfg(feature = "agent-host")]
    #[tokio::test]
    async fn stage6_poll_reads_unchanged() {
        let mut client = FakePrClient {
            head: "head-one".into(),
            ..Default::default()
        };
        fetch_pr_using(
            &PrKey::new("owner/repo", 53),
            &PrSnapshot::default(),
            &BTreeMap::new(),
            Some("fixture-token"),
            false,
            &mut client,
        )
        .await
        .unwrap();
        assert_eq!(
            client.reads,
            [
                "repos/owner/repo/pulls/53",
                "repos/owner/repo/commits/head-one/check-runs?per_page=100",
                "repos/owner/repo/commits/head-one/status?per_page=100",
                "repos/owner/repo/branches/main",
                "repos/owner/repo/rules/branches/main",
                "repos/owner/repo/pulls/53/reviews?per_page=100",
                "repos/owner/repo/issues/53/comments?per_page=100",
                "repos/owner/repo/pulls/53/comments?per_page=100",
            ]
        );
        assert!(client.writes.is_empty());
    }

    fn branch_answer(number: u64, head: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "number": number,
            "url": format!("https://github.com/acme/api/pull/{number}"),
            "createdAt": "2026-10-20T00:00:00Z",
            "headRepository": head,
        })
    }

    #[test]
    fn branch_pr_answers_require_valid_numbers_and_matching_urls() {
        let valid = branch_answer(7, serde_json::json!({"nameWithOwner": "acme/api"}));
        let parse =
            |answer| parse_branch_prs("acme/api", &serde_json::to_vec(&vec![answer]).unwrap());
        let prs = parse(valid.clone()).unwrap();
        assert_eq!(prs[0].pr.key(), PrKey::new("acme/api", 7));
        assert_eq!(prs[0].created_at.to_rfc3339(), "2026-10-20T00:00:00+00:00");
        assert!(parse_branch_prs("acme/api", b"[]").unwrap().is_empty());
        for (field, value) in [
            ("number", serde_json::json!(0)),
            (
                "url",
                serde_json::json!("https://github.com/other/api/pull/7"),
            ),
            ("createdAt", serde_json::json!("invalid")),
        ] {
            let mut invalid = valid.clone();
            invalid[field] = value;
            assert!(parse(invalid).is_err());
        }
        assert!(parse_branch_prs("acme/api", br#"[{"number":7}]"#).is_err());
        assert!(parse_branch_prs("acme/api", b"not json").is_err());
    }

    #[test]
    fn branch_pr_answers_exclude_forks_and_unknown_heads() {
        let answers = serde_json::json!([
            branch_answer(7, serde_json::json!({"nameWithOwner": "Acme/API"})),
            branch_answer(8, serde_json::json!({"nameWithOwner": "other/api"})),
            branch_answer(9, serde_json::json!({"nameWithOwner": "acme/other"})),
            branch_answer(10, serde_json::Value::Null),
        ]);
        let prs = parse_branch_prs("acme/api", &serde_json::to_vec(&answers).unwrap()).unwrap();
        assert_eq!(prs.len(), 1);
        assert_eq!(prs[0].pr.key(), PrKey::new("acme/api", 7));
    }

    fn core(state: PrState, sha: &str) -> PullCore {
        PullCore {
            title: "PRJ-101: add the export".to_string(),
            state: Some(state),
            url: "https://github.com/acme/api/pull/12".to_string(),
            author: "dev".to_string(),
            head_repo: "acme/api".to_string(),
            head_ref: "prj-101".to_string(),
            head_sha: sha.to_string(),
            base_ref: "main".to_string(),
            mergeable: Some(true),
            mergeable_state: "clean".to_string(),
            requested_reviewers: 0,
        }
    }

    fn check(name: &str, outcome: CheckOutcome) -> CheckItem {
        CheckItem {
            name: name.to_string(),
            outcome,
        }
    }

    fn snapshot(state: PrState, sha: &str, checks: Vec<CheckItem>) -> PrSnapshot {
        PrSnapshot {
            core: Some(core(state, sha)),
            checks_sha: sha.to_string(),
            check_runs: checks,
            ..PrSnapshot::default()
        }
    }

    #[test]
    fn missing_head_repo_invalidates_only_the_pull_etag() {
        let key = PrKey::new("acme/api", 12);
        let pull = "repos/acme/api/pulls/12".to_string();
        let checks = "repos/acme/api/commits/sha/check-runs?per_page=100".to_string();
        let etags = BTreeMap::from([
            (pull.clone(), "pull-etag".to_string()),
            (checks.clone(), "checks-etag".to_string()),
        ]);
        let mut previous = snapshot(PrState::Open, "sha", vec![]);
        previous.core.as_mut().unwrap().head_repo.clear();

        let usable = etags_for_pull(&key, &previous, &etags);
        assert!(!usable.contains_key(&pull));
        assert_eq!(usable.get(&checks).map(String::as_str), Some("checks-etag"));

        previous.core.as_mut().unwrap().head_repo = "acme/api".to_string();
        assert_eq!(etags_for_pull(&key, &previous, &etags), etags);
    }

    fn fetched(snapshot: PrSnapshot) -> Fetched {
        Fetched {
            snapshot,
            etags: BTreeMap::new(),
        }
    }

    fn comment(id: &str, author: &str) -> Activity {
        Activity {
            id: id.to_string(),
            author: author.to_string(),
            review_state: String::new(),
        }
    }

    fn kinds(items: &[NewsItem]) -> Vec<NewsKind> {
        items.iter().map(|item| item.kind).collect()
    }

    #[test]
    fn the_first_snapshot_is_a_baseline_and_reports_nothing() {
        let mut pr = WatchedPr::new(PrKey::new("acme/api", 12));
        let failing = snapshot(PrState::Open, "a1", vec![check("test", CheckOutcome::Fail)]);
        let mut with_comment = failing.clone();
        with_comment.comments = vec![comment("comment:1", "reviewer")];
        assert!(pr
            .absorb(fetched(with_comment.clone()), "dev", "t1")
            .is_empty());
        assert_eq!(pr.unseen_comments, 0);
        // The same failure again is not news either: it was the baseline.
        assert!(pr.absorb(fetched(with_comment), "dev", "t2").is_empty());
    }

    #[test]
    fn news_is_reported_once_each() {
        let mut pr = WatchedPr::new(PrKey::new("acme/api", 12));
        let pending = snapshot(
            PrState::Open,
            "a1",
            vec![check("test", CheckOutcome::Pending)],
        );
        assert!(pr.absorb(fetched(pending.clone()), "dev", "t1").is_empty());

        let failing = snapshot(PrState::Open, "a1", vec![check("test", CheckOutcome::Fail)]);
        let news = pr.absorb(fetched(failing.clone()), "dev", "t2");
        assert_eq!(kinds(&news), vec![NewsKind::ChecksFailed]);
        assert_eq!(news[0].text, "checks failed: test");
        // Unchanged, and flapping back through pending on the same commit:
        // nothing new.
        assert!(pr.absorb(fetched(failing.clone()), "dev", "t3").is_empty());
        assert!(pr.absorb(fetched(pending), "dev", "t4").is_empty());
        assert!(pr.absorb(fetched(failing), "dev", "t5").is_empty());

        // A new head commit fails again: new news.
        let refailed = snapshot(PrState::Open, "b2", vec![check("test", CheckOutcome::Fail)]);
        assert_eq!(
            kinds(&pr.absorb(fetched(refailed), "dev", "t6")),
            vec![NewsKind::ChecksFailed]
        );
        let mut passing = snapshot(PrState::Open, "b3", vec![check("test", CheckOutcome::Pass)]);
        passing.required = vec!["test".to_string()];
        let news = pr.absorb(fetched(passing.clone()), "dev", "t7");
        assert_eq!(kinds(&news), vec![NewsKind::RequiredChecksPassed]);
        assert_eq!(news[0].text, "required checks passed");
        assert!(pr.absorb(fetched(passing.clone()), "dev", "t8").is_empty());

        // Comments: the user's own are not news; two from others are one
        // item, counted as unseen.
        let mut commented = passing.clone();
        commented.comments = vec![comment("comment:5", "dev")];
        assert!(pr
            .absorb(fetched(commented.clone()), "Dev", "t9")
            .is_empty());
        commented.comments.push(comment("line:6", "reviewer"));
        commented.reviews.push(Activity {
            id: "review:7".to_string(),
            author: "reviewer".to_string(),
            review_state: "CHANGES_REQUESTED".to_string(),
        });
        let news = pr.absorb(fetched(commented.clone()), "dev", "t10");
        assert_eq!(kinds(&news), vec![NewsKind::NewActivity]);
        assert_eq!(news[0].text, "new 1 review and 1 comment from reviewer");
        assert_eq!(pr.unseen_comments, 2);
        assert!(pr
            .absorb(fetched(commented.clone()), "dev", "t11")
            .is_empty());

        // Conflicts, news on the second read that shows them, then
        // merged; merged stops the watch.
        let mut conflicting = commented.clone();
        if let Some(core) = conflicting.core.as_mut() {
            core.mergeable = Some(false);
            core.mergeable_state = "dirty".to_string();
        }
        assert!(pr
            .absorb(fetched(conflicting.clone()), "dev", "t12")
            .is_empty());
        assert_eq!(
            kinds(&pr.absorb(fetched(conflicting.clone()), "dev", "t13")),
            vec![NewsKind::Conflicting]
        );
        let mut merged = conflicting;
        if let Some(core) = merged.core.as_mut() {
            core.state = Some(PrState::Merged);
        }
        assert_eq!(
            kinds(&pr.absorb(fetched(merged.clone()), "dev", "t14")),
            vec![NewsKind::Merged]
        );
        assert!(pr.done());
        assert!(!pr.due(Duration::ZERO, chrono::Utc::now()));
        assert!(pr.absorb(fetched(merged), "dev", "t15").is_empty());
        assert_eq!(pr.news.len(), 6);
    }

    fn dirty(mut snapshot: PrSnapshot) -> PrSnapshot {
        if let Some(core) = snapshot.core.as_mut() {
            core.mergeable = Some(false);
            core.mergeable_state = "dirty".to_string();
        }
        snapshot
    }

    #[test]
    fn a_conflict_is_settled_only_on_two_reads_of_the_same_head_and_base() {
        let clean = snapshot(PrState::Open, "a1", Vec::new());
        let conflicting = dirty(clean.clone());
        // One read after a clean one: GitHub may still be recomputing.
        assert!(!conflict_settled(&clean, &conflicting));
        assert!(conflict_settled(&conflicting, &conflicting));
        // Still computing in between: not two conflicting reads.
        let mut computing = clean.clone();
        if let Some(core) = computing.core.as_mut() {
            core.mergeable = None;
            core.mergeable_state = "unknown".to_string();
        }
        assert!(!conflict_settled(&computing, &conflicting));
        // Clean again: not a conflict at all.
        assert!(!conflict_settled(&conflicting, &clean));
        // A new head commit or a retargeted base starts over.
        let pushed = dirty(snapshot(PrState::Open, "b2", Vec::new()));
        assert!(!conflict_settled(&conflicting, &pushed));
        let mut retargeted = conflicting.clone();
        if let Some(core) = retargeted.core.as_mut() {
            core.base_ref = "release".to_string();
        }
        assert!(!conflict_settled(&conflicting, &retargeted));
        // No previous read: nothing to compare.
        assert!(!conflict_settled(&PrSnapshot::default(), &conflicting));

        // Through the watch: a transient conflict that clears is never news.
        let mut pr = WatchedPr::new(PrKey::new("acme/api", 12));
        assert!(pr.absorb(fetched(clean.clone()), "dev", "t1").is_empty());
        assert!(pr
            .absorb(fetched(conflicting.clone()), "dev", "t2")
            .is_empty());
        assert!(pr.absorb(fetched(clean.clone()), "dev", "t3").is_empty());
        assert!(pr.news.is_empty());
        // A conflict the baseline already showed is not news later either.
        let mut pr = WatchedPr::new(PrKey::new("acme/api", 13));
        assert!(pr
            .absorb(fetched(conflicting.clone()), "dev", "t1")
            .is_empty());
        assert!(pr.absorb(fetched(conflicting), "dev", "t2").is_empty());
    }

    fn news(kind: NewsKind, key: &str, at: &str) -> NewsItem {
        NewsItem {
            key: key.to_string(),
            kind,
            text: "text".to_string(),
            at: at.to_string(),
            dismissed: false,
            told: false,
            approvals_only: false,
        }
    }

    #[test]
    fn news_is_settled_once_the_pr_is_done() {
        let mut pr = WatchedPr::new(PrKey::new("acme/api", 12));
        pr.news.push(news(NewsKind::ChecksFailed, "a", "t1"));
        pr.news.push(news(NewsKind::NewActivity, "b", "t2"));
        pr.news[0].dismissed = true;
        pr.snapshot = snapshot(PrState::Open, "a1", Vec::new());
        assert_eq!(pr.open_news().count(), 1);
        for state in [PrState::Merged, PrState::Closed] {
            pr.snapshot = snapshot(state, "a1", Vec::new());
            assert_eq!(pr.open_news().count(), 0);
        }
        // Stored news is left as it was.
        assert_eq!(pr.news.len(), 2);
        assert!(!pr.news[1].dismissed);
    }

    #[test]
    fn done_prs_are_shown_for_a_day() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-02T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert!(done_pr_shown(Some("2026-11-01T13:00:00Z"), now));
        assert!(!done_pr_shown(Some("2026-11-01T12:00:00Z"), now));
        assert!(!done_pr_shown(Some("2026-10-20T12:00:00Z"), now));
        // Unknown or unreadable: kept, not dropped.
        assert!(done_pr_shown(None, now));
        assert!(done_pr_shown(Some("garbage"), now));
    }

    #[test]
    fn done_at_prefers_the_merged_news_then_the_last_read() {
        let mut pr = WatchedPr::new(PrKey::new("acme/api", 12));
        pr.checked_at = Some("t9".to_string());
        pr.snapshot = snapshot(PrState::Open, "a1", Vec::new());
        assert_eq!(pr.done_at(), None);
        pr.snapshot = snapshot(PrState::Merged, "a1", Vec::new());
        assert_eq!(pr.done_at(), Some("t9"));
        pr.news.push(news(NewsKind::Merged, "merged", "t5"));
        assert_eq!(pr.done_at(), Some("t5"));
    }

    #[test]
    fn only_actionable_kinds_tell_the_coordinator_by_themselves() {
        let tells = |kind| tells_by_itself(&news(kind, "k", "t"));
        assert!(tells(NewsKind::Conflicting));
        assert!(tells(NewsKind::ChecksFailed));
        assert!(tells(NewsKind::NewActivity));
        assert!(!tells(NewsKind::RequiredChecksPassed));
        assert!(!tells(NewsKind::Merged));
        assert!(!tells(NewsKind::Closed));
        let mut approved = news(NewsKind::NewActivity, "activity:review:1", "t");
        approved.approvals_only = true;
        assert!(!tells_by_itself(&approved));
    }

    #[test]
    fn activity_that_is_approvals_only_is_marked_so() {
        let mut pr = WatchedPr::new(PrKey::new("acme/api", 12));
        let mut s = snapshot(PrState::Open, "a1", Vec::new());
        pr.absorb(fetched(s.clone()), "dev", "t1");
        let review = |id: &str, state: &str| Activity {
            id: id.to_string(),
            author: "reviewer".to_string(),
            review_state: state.to_string(),
        };
        s.reviews.push(review("review:1", "APPROVED"));
        let added = pr.absorb(fetched(s.clone()), "dev", "t2");
        assert_eq!(kinds(&added), vec![NewsKind::NewActivity]);
        assert!(added[0].approvals_only);
        s.reviews.push(review("review:2", "CHANGES_REQUESTED"));
        let added = pr.absorb(fetched(s.clone()), "dev", "t3");
        assert!(!added[0].approvals_only);
        s.comments.push(comment("comment:3", "reviewer"));
        let added = pr.absorb(fetched(s), "dev", "t4");
        assert!(!added[0].approvals_only);
    }

    #[test]
    fn auto_tell_sends_recent_actionable_news_that_still_holds() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-01T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let recent = "2026-11-01T11:00:00Z";
        let old = "2026-11-01T09:59:00Z";
        let mut pr = WatchedPr::new(PrKey::new("acme/api", 12));
        pr.snapshot = dirty(snapshot(
            PrState::Open,
            "a1",
            vec![check("test", CheckOutcome::Fail)],
        ));
        let failed = news(NewsKind::ChecksFailed, "checks_failed:a1", recent);
        let conflict = news(NewsKind::Conflicting, "conflicting:a1", recent);
        let comments = news(NewsKind::NewActivity, "activity:comment:1", recent);
        assert!(auto_tell_due(&pr, &failed, now));
        assert!(auto_tell_due(&pr, &conflict, now));
        assert!(auto_tell_due(&pr, &comments, now));
        // Informational, told, dismissed, too old, or unreadable: not sent.
        let passed = news(NewsKind::RequiredChecksPassed, "required_passed:a1", recent);
        assert!(!auto_tell_due(&pr, &passed, now));
        let mut told = failed.clone();
        told.told = true;
        assert!(!auto_tell_due(&pr, &told, now));
        let mut dismissed = failed.clone();
        dismissed.dismissed = true;
        assert!(!auto_tell_due(&pr, &dismissed, now));
        assert!(!auto_tell_due(
            &pr,
            &news(NewsKind::ChecksFailed, "checks_failed:a1", old),
            now
        ));
        assert!(!auto_tell_due(
            &pr,
            &news(NewsKind::ChecksFailed, "checks_failed:a1", "t1"),
            now
        ));
        // Superseded by a newer head commit, or resolved: not sent late.
        assert!(!auto_tell_due(
            &pr,
            &news(NewsKind::ChecksFailed, "checks_failed:z9", recent),
            now
        ));
        pr.snapshot = snapshot(PrState::Open, "a1", vec![check("test", CheckOutcome::Pass)]);
        assert!(!auto_tell_due(&pr, &failed, now));
        assert!(!auto_tell_due(&pr, &conflict, now));
        assert!(auto_tell_due(&pr, &comments, now));
        // A merged PR's news is never sent by itself.
        pr.snapshot = snapshot(PrState::Merged, "a1", Vec::new());
        assert!(!auto_tell_due(&pr, &comments, now));
    }

    #[test]
    fn closed_is_news_and_drafts_still_report_checks() {
        let mut pr = WatchedPr::new(PrKey::new("acme/web", 3));
        pr.absorb(
            fetched(snapshot(
                PrState::Draft,
                "c1",
                vec![check("ci", CheckOutcome::Pending)],
            )),
            "dev",
            "t1",
        );
        assert_eq!(
            kinds(&pr.absorb(
                fetched(snapshot(
                    PrState::Draft,
                    "c1",
                    vec![check("ci", CheckOutcome::Pass)]
                )),
                "dev",
                "t2"
            )),
            vec![NewsKind::RequiredChecksPassed]
        );
        assert_eq!(pr.news[0].text, "checks passed");
        assert_eq!(
            kinds(&pr.absorb(
                fetched(snapshot(
                    PrState::Closed,
                    "c1",
                    vec![check("ci", CheckOutcome::Pass)]
                )),
                "dev",
                "t3"
            )),
            vec![NewsKind::Closed]
        );
    }

    #[test]
    fn required_checks_and_review_decision_derive_from_the_snapshot() {
        let mut s = snapshot(
            PrState::Open,
            "a1",
            vec![
                check("build", CheckOutcome::Pass),
                check("e2e", CheckOutcome::Pending),
            ],
        );
        assert_eq!(s.checks(), ChecksState::Pending);
        assert!(!s.required_passed());
        s.required = vec!["build".to_string()];
        assert!(s.required_passed());
        s.statuses = vec![check("deploy/preview", CheckOutcome::Fail)];
        assert_eq!(s.checks(), ChecksState::Fail);
        assert_eq!(s.failing_checks(), vec!["deploy/preview".to_string()]);

        let review = |author: &str, state: &str, id: u32| Activity {
            id: format!("review:{id}"),
            author: author.to_string(),
            review_state: state.to_string(),
        };
        assert_eq!(s.review_decision(), ReviewDecision::None);
        s.reviews = vec![
            review("a", "CHANGES_REQUESTED", 1),
            review("b", "COMMENTED", 2),
        ];
        assert_eq!(s.review_decision(), ReviewDecision::ChangesRequested);
        s.reviews.push(review("a", "APPROVED", 3));
        assert_eq!(s.review_decision(), ReviewDecision::Approved);
        s.reviews = Vec::new();
        if let Some(core) = s.core.as_mut() {
            core.requested_reviewers = 1;
            core.mergeable = None;
            core.mergeable_state = "unknown".to_string();
        }
        assert_eq!(s.review_decision(), ReviewDecision::ReviewRequested);
        assert_eq!(s.conflicting(), None);
    }

    #[test]
    fn due_follows_the_interval_and_never_for_finished_prs() {
        let mut pr = WatchedPr::new(PrKey::new("acme/api", 12));
        let now = chrono::DateTime::parse_from_rfc3339("2026-10-31T10:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert!(pr.due(OPEN_INTERVAL, now));
        pr.checked_at = Some("2026-10-31T09:59:00Z".to_string());
        assert!(!pr.due(OPEN_INTERVAL, now));
        pr.checked_at = Some("2026-10-31T09:57:00Z".to_string());
        assert!(pr.due(OPEN_INTERVAL, now));
        assert!(!pr.due(PARKED_INTERVAL, now));
        pr.failed("gh api: HTTP 502".to_string(), "2026-10-31T10:00:00Z");
        assert!(!pr.due(OPEN_INTERVAL, now));
        assert_eq!(pr.error.as_deref(), Some("gh api: HTTP 502"));
    }

    #[test]
    fn checks_gate_enables_only_when_passed() {
        assert_eq!(ChecksGate::from_checks(None), ChecksGate::Running);
        assert_eq!(
            ChecksGate::from_checks(Some(ChecksState::Pending)),
            ChecksGate::Running
        );
        assert_eq!(
            ChecksGate::from_checks(Some(ChecksState::Fail)),
            ChecksGate::Failed
        );
        assert_eq!(
            ChecksGate::from_checks(Some(ChecksState::Pass)),
            ChecksGate::Ready
        );
        assert_eq!(
            ChecksGate::from_checks(Some(ChecksState::None)),
            ChecksGate::Ready
        );
        assert_eq!(ChecksGate::Running.reason(), Some("checks running"));
        assert_eq!(ChecksGate::Failed.reason(), Some("checks failed"));
        assert_eq!(ChecksGate::Ready.reason(), None);

        let mut pr = WatchedPr::new(PrKey::new("acme/api", 12));
        assert_eq!(pr.checks_gate(), ChecksGate::Running);
        pr.snapshot = snapshot(PrState::Open, "a1", vec![]);
        assert_eq!(pr.checks_gate(), ChecksGate::Ready);
        pr.snapshot = snapshot(PrState::Open, "a1", vec![check("t", CheckOutcome::Fail)]);
        assert_eq!(pr.checks_gate(), ChecksGate::Failed);
        // Right after a push the new head has no checks yet: a PR that had
        // checks, or whose base requires some, waits rather than merging.
        pr.snapshot = snapshot(PrState::Open, "b2", vec![]);
        pr.snapshot.had_checks = true;
        assert_eq!(pr.checks_gate(), ChecksGate::Running);
        assert_eq!(pr.interval_for(OPEN_INTERVAL), PENDING_INTERVAL);
        pr.snapshot = snapshot(PrState::Open, "b2", vec![]);
        pr.snapshot.required = vec!["test".to_string()];
        assert_eq!(pr.checks_gate(), ChecksGate::Running);
    }

    #[test]
    fn pending_checks_are_read_again_after_thirty_seconds() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-10-31T10:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let mut pr = WatchedPr::new(PrKey::new("acme/api", 12));
        pr.snapshot = snapshot(PrState::Open, "a1", vec![check("t", CheckOutcome::Pending)]);
        pr.checked_at = Some("2026-10-31T09:59:20Z".to_string());
        assert_eq!(pr.interval_for(OPEN_INTERVAL), PENDING_INTERVAL);
        assert!(pr.due(pr.interval_for(OPEN_INTERVAL), now));
        pr.checked_at = Some("2026-10-31T09:59:50Z".to_string());
        assert!(!pr.due(pr.interval_for(OPEN_INTERVAL), now));
        // Passed checks keep the normal interval.
        pr.snapshot = snapshot(PrState::Open, "a1", vec![check("t", CheckOutcome::Pass)]);
        pr.checked_at = Some("2026-10-31T09:59:20Z".to_string());
        assert_eq!(pr.interval_for(OPEN_INTERVAL), OPEN_INTERVAL);
        assert!(!pr.due(pr.interval_for(OPEN_INTERVAL), now));
        // Never longer than the base interval.
        assert_eq!(
            pr.interval_for(Duration::from_secs(10)),
            Duration::from_secs(10)
        );
    }

    #[test]
    fn open_pr_interval_tracks_review_activity_and_keeps_drafts_and_idle_prs_slow() {
        let review = |author: &str, state: &str| Activity {
            id: format!("review:{author}"),
            author: author.to_string(),
            review_state: state.to_string(),
        };
        let mut pr = WatchedPr::new(PrKey::new("acme/api", 12));
        pr.snapshot = snapshot(
            PrState::Draft,
            "a1",
            vec![check("build", CheckOutcome::Pending)],
        );
        assert_eq!(pr.interval_for(OPEN_INTERVAL), OPEN_INTERVAL);

        pr.snapshot = snapshot(PrState::Open, "a1", vec![]);
        assert_eq!(pr.interval_for(OPEN_INTERVAL), OPEN_INTERVAL);

        if let Some(core) = pr.snapshot.core.as_mut() {
            core.requested_reviewers = 1;
        }
        assert_eq!(
            pr.snapshot.review_decision(),
            ReviewDecision::ReviewRequested
        );
        assert_eq!(pr.interval_for(OPEN_INTERVAL), PENDING_INTERVAL);

        pr.snapshot.core.as_mut().unwrap().requested_reviewers = 0;
        pr.snapshot.reviews = vec![review("reviewer", "APPROVED")];
        assert_eq!(pr.interval_for(OPEN_INTERVAL), PENDING_INTERVAL);

        pr.snapshot.reviews = vec![review("reviewer", "CHANGES_REQUESTED")];
        assert_eq!(pr.interval_for(OPEN_INTERVAL), PENDING_INTERVAL);
    }

    #[test]
    fn own_pr_needs_both_author_and_login() {
        assert!(is_own_pr(Some("dev"), Some("dev")));
        assert!(is_own_pr(Some("Dev"), Some("dev")));
        assert!(!is_own_pr(Some("dev"), Some("reviewer")));
        assert!(!is_own_pr(None, Some("dev")));
        assert!(!is_own_pr(Some("dev"), None));
        assert!(!is_own_pr(Some(""), Some("")));
    }

    #[test]
    fn accounts_map_by_owner_and_commands_show_exactly_what_runs() {
        let mut accounts = BTreeMap::new();
        accounts.insert("Acme".to_string(), " acme-dev ".to_string());
        accounts.insert("blank".to_string(), "  ".to_string());
        assert_eq!(account_for("acme", &accounts).as_deref(), Some("acme-dev"));
        assert_eq!(account_for("blank", &accounts), None);
        assert_eq!(account_for("other", &accounts), None);

        let key = PrKey::new("acme/api", 12);
        assert_eq!(
            action_command_line(PrAction::Merge(MergeMethod::Merge), &key, Some("acme-dev")),
            "GH_TOKEN=\"$(gh auth token --user acme-dev)\" gh pr merge 12 --repo acme/api --merge"
        );
        assert_eq!(
            action_command_line(PrAction::Merge(MergeMethod::Squash), &key, None),
            "gh pr merge 12 --repo acme/api --squash"
        );
        assert_eq!(
            action_command_line(PrAction::Approve, &key, None),
            "gh pr review 12 --repo acme/api --approve"
        );
        assert_eq!(
            action_command_line(PrAction::Ready, &key, None),
            "gh pr ready 12 --repo acme/api"
        );
        assert!(valid_login("acme-dev"));
        assert!(!valid_login("acme dev"));
        assert!(!valid_login("$(x)"));
    }

    #[test]
    fn parses_gh_api_include_output() {
        let ok = "HTTP/2.0 200 OK\r\nContent-Type: application/json\r\nEtag: W/\"abc\"\r\n\r\n{\"id\":1}";
        assert_eq!(
            parse_api_response(ok),
            Some(ApiResponse {
                status: 200,
                etag: Some("W/\"abc\"".to_string()),
                body: "{\"id\":1}".to_string(),
            })
        );
        let not_modified = "HTTP/2.0 304 Not Modified\nEtag: \"abc\"\n\n";
        let parsed = parse_api_response(not_modified).unwrap();
        assert_eq!(parsed.status, 304);
        assert_eq!(parsed.body, "");
        assert_eq!(parse_api_response("gh: Not Found"), None);
        assert_eq!(parse_api_response(""), None);
    }

    #[test]
    fn parses_rest_payloads() {
        let pull: Value = serde_json::json!({
            "title": "PRJ-101: export", "state": "closed", "merged": true, "draft": false,
            "html_url": "https://github.com/acme/api/pull/12", "user": {"login": "dev"},
            "head": {"ref": "prj-101", "sha": "a1", "repo": {"full_name": "alice/api"}}, "base": {"ref": "main"},
            "mergeable": null, "mergeable_state": "unknown",
            "requested_reviewers": [{"login": "r"}], "requested_teams": []
        });
        let core = parse_pull(&pull).unwrap();
        assert_eq!(core.state, Some(PrState::Merged));
        assert_eq!(core.head_repo, "alice/api");
        assert_eq!(core.mergeable, None);
        assert_eq!(core.requested_reviewers, 1);
        let draft = serde_json::json!({"state": "open", "draft": true});
        assert_eq!(parse_pull(&draft).unwrap().state, Some(PrState::Draft));
        assert!(parse_pull(&serde_json::json!({"state": "odd"})).is_err());

        let runs = serde_json::json!({"check_runs": [
            {"name": "build", "status": "completed", "conclusion": "success"},
            {"name": "lint", "status": "completed", "conclusion": "skipped"},
            {"name": "test", "status": "completed", "conclusion": "failure"},
            {"name": "e2e", "status": "in_progress", "conclusion": null}
        ]});
        assert_eq!(
            parse_check_runs(&runs)
                .iter()
                .map(|c| c.outcome)
                .collect::<Vec<_>>(),
            vec![
                CheckOutcome::Pass,
                CheckOutcome::Pass,
                CheckOutcome::Fail,
                CheckOutcome::Pending
            ]
        );
        let statuses = serde_json::json!({"state": "pending", "statuses": [
            {"context": "deploy", "state": "error"}, {"context": "preview", "state": "pending"}
        ]});
        assert_eq!(
            parse_statuses(&statuses),
            vec![
                check("deploy", CheckOutcome::Fail),
                check("preview", CheckOutcome::Pending)
            ]
        );
        let branch = serde_json::json!({"protection": {"required_status_checks": {
            "contexts": ["build"], "checks": [{"context": "build"}, {"context": "test"}]
        }}});
        assert_eq!(parse_branch_required(&branch), vec!["build", "test"]);
        let rules = serde_json::json!([
            {"type": "pull_request"},
            {"type": "required_status_checks", "parameters": {"required_status_checks": [{"context": "e2e"}]}}
        ]);
        assert_eq!(parse_rules_required(&rules), vec!["e2e"]);
        let reviews = serde_json::json!([
            {"id": 7, "user": {"login": "r"}, "state": "APPROVED"},
            {"id": 8, "user": {"login": "r"}, "state": "PENDING"}
        ]);
        assert_eq!(
            parse_activity(&reviews, "review"),
            vec![Activity {
                id: "review:7".to_string(),
                author: "r".to_string(),
                review_state: "APPROVED".to_string(),
            }]
        );
        assert_eq!(branch_path("release/2026 q4"), "release/2026%20q4");
    }

    #[test]
    #[cfg(feature = "agent-host")]
    fn watch_files_round_trip_and_old_files_load() {
        let mut file = WatchFile::default();
        let mut pr = WatchedPr::new(PrKey::new("acme/api", 12));
        pr.absorb(
            fetched(snapshot(PrState::Open, "a1", Vec::new())),
            "dev",
            "2026-10-31T10:00:00Z",
        );
        file.prs.insert(pr.key.id(), pr);
        let path = std::env::temp_dir()
            .join(format!("gitterm-pr-watch-{}", uuid::Uuid::new_v4()))
            .join(STATE_FILE_NAME);
        file.save(&path).unwrap();
        assert_eq!(WatchFile::load(&path), file);
        // A minimal entry loads with every other field defaulted.
        std::fs::write(
            &path,
            r#"{"prs":{"acme/api#3":{"key":{"repo":"acme/api","number":3}}}}"#,
        )
        .unwrap();
        let loaded = WatchFile::load(&path);
        assert_eq!(
            loaded.prs["acme/api#3"],
            WatchedPr::new(PrKey::new("acme/api", 3))
        );
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    /// Read-only, against GitHub: `GITTERM_REAL_PR=owner/repo#n cargo test
    /// --lib pr_watch::tests::real_pr -- --ignored --nocapture`. Optional
    /// `GITTERM_REAL_PR_ACCOUNT=<gh user>` reads as that account. Polls the
    /// PR twice through [`poll`], the second time with the first answers'
    /// ETags, and prints what it found.
    #[tokio::test]
    #[ignore = "reads a real PR from GitHub; set GITTERM_REAL_PR=owner/repo#n"]
    #[cfg(feature = "agent-host")]
    async fn real_pr() {
        let Ok(spec) = std::env::var("GITTERM_REAL_PR") else {
            eprintln!("GITTERM_REAL_PR is not set; nothing to read");
            return;
        };
        let key = PrKey::parse(&spec).expect("GITTERM_REAL_PR is owner/repo#n");
        let account = std::env::var("GITTERM_REAL_PR_ACCOUNT").ok();
        let mut watched = WatchedPr::new(key.clone());
        for round in 1..=2 {
            let started = Instant::now();
            let outcome = poll(PollRequest {
                items: vec![PollItem {
                    key: key.clone(),
                    account: account.clone(),
                    snapshot: watched.snapshot.clone(),
                    etags: watched.etags.clone(),
                }],
            })
            .await;
            let result = outcome.results.into_iter().next().expect("one result");
            let (fetched, login) = result.fetched.expect("the PR reads");
            let unchanged = fetched
                .etags
                .iter()
                .filter(|(path, etag)| watched.etags.get(*path) == Some(*etag))
                .count();
            let news = watched.absorb(fetched, &login, &chrono::Utc::now().to_rfc3339());
            let s = &watched.snapshot;
            let core = s.core.as_ref().expect("a pull");
            println!(
                "round {round} as {login} in {:?}: {} {:?} \"{}\" head {} -> base {}\n  {} ({} runs, {} statuses, required {:?})\n  {} · conflicting {:?} · {} reviews · {} comments\n  {} answers, {unchanged} with an unchanged ETag; news {:?}",
                started.elapsed(),
                key.label(),
                core.state,
                core.title,
                core.head_ref,
                core.base_ref,
                s.checks().label(),
                s.check_runs.len(),
                s.statuses.len(),
                s.required_checks(),
                s.review_decision().label(),
                s.conflicting(),
                s.reviews.len(),
                s.comments.len(),
                watched.etags.len(),
                news,
            );
        }
    }
}
