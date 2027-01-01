//! Host-fed projection of Iced's compact worker/task roster.
use crate::chat::transcript_model::composer::elapsed;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerState {
    Queued,
    Running,
    Waiting,
    /// Iced's `blocked`: reported it cannot go on; not live, so it can be hidden.
    Blocked,
    Done,
    Failed,
}
impl WorkerState {
    pub fn is_live(self) -> bool {
        matches!(self, Self::Queued | Self::Running | Self::Waiting)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterEntry {
    pub id: String,
    /// Iced's worker label, e.g. "Worker · Codex" or "Consult · Claude".
    pub name: String,
    pub model: String,
    pub checkout: String,
    pub activity: String,
    pub state: WorkerState,
    pub queued_limit_label: Option<String>,
    pub started_at_ms: Option<u64>,
    pub ended_at_ms: Option<u64>,
    /// Completion usage takes precedence over wall time, as in Iced.
    pub duration_ms: Option<u64>,
    pub tokens: Option<u64>,
    /// Appearance order, shared with transcript cards for missing/equal times.
    pub sequence: u64,
    pub recovery_held: bool,
}
#[derive(Debug, PartialEq, Eq)]
pub struct RosterRow {
    pub id: String,
    pub name: String,
    pub what: String,
    pub elapsed: String,
    pub state: WorkerState,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RosterCounts {
    pub waiting: usize,
    pub blocked: usize,
    pub failed: usize,
    pub running: usize,
    pub queued: usize,
    pub done: usize,
}

pub const STOPPED_ROW_MAX_AGE_MS: u64 = 24 * 60 * 60 * 1_000;

fn expired_stopped(row: &RosterEntry, now_ms: u64) -> bool {
    !row.recovery_held
        && matches!(row.state, WorkerState::Blocked | WorkerState::Failed)
        && row
            .ended_at_ms
            .is_some_and(|ended| now_ms.saturating_sub(ended) > STOPPED_ROW_MAX_AGE_MS)
}

/// Rows that survive display-time ageing. Keep a chat-owned parent while any
/// child remains visible, including a live or still-current stopped child.
fn retained_ids(input: &[RosterEntry], now_ms: u64) -> std::collections::HashSet<&str> {
    let mut retained: std::collections::HashSet<_> = input
        .iter()
        .filter(|row| !expired_stopped(row, now_ms))
        .map(|row| row.id.as_str())
        .collect();
    let parents: Vec<_> = input
        .iter()
        .filter(|row| retained.contains(row.id.as_str()))
        .filter_map(|row| exec_parent(&row.id))
        .collect();
    retained.extend(parents);
    retained
}

impl RosterCounts {
    pub fn total(self) -> usize {
        self.waiting + self.blocked + self.failed + self.running + self.queued + self.done
    }

    pub fn summary_state(self) -> Option<WorkerState> {
        if self.waiting + self.blocked > 0 {
            Some(WorkerState::Waiting)
        } else if self.failed > 0 {
            Some(WorkerState::Failed)
        } else if self.running + self.queued > 0 {
            Some(WorkerState::Running)
        } else if self.done > 0 {
            Some(WorkerState::Done)
        } else {
            None
        }
    }
}

/// Count exactly the rows that the visible roster list would render.
pub fn visible_counts(
    input: &[RosterEntry],
    hidden: &std::collections::HashSet<String>,
    now_ms: u64,
) -> RosterCounts {
    let mut counts = RosterCounts::default();
    let retained = retained_ids(input, now_ms);
    for row in input.iter().filter(|row| {
        retained.contains(row.id.as_str())
            && !hidden.contains(&row.id)
            && exec_parent(&row.id).is_none_or(|parent| !hidden.contains(parent))
    }) {
        match row.state {
            WorkerState::Waiting => counts.waiting += 1,
            WorkerState::Blocked => counts.blocked += 1,
            WorkerState::Failed => counts.failed += 1,
            WorkerState::Running => counts.running += 1,
            WorkerState::Queued => counts.queued += 1,
            WorkerState::Done => counts.done += 1,
        }
    }
    counts
}

/// Visible Done rows that can be hidden without hiding a non-Done child.
pub fn hideable_finished<'a>(
    input: &'a [RosterEntry],
    hidden: &'a std::collections::HashSet<String>,
) -> impl Iterator<Item = &'a str> {
    let protected_parents: std::collections::HashSet<_> = input
        .iter()
        .filter(|row| row.state != WorkerState::Done)
        .filter_map(|row| exec_parent(&row.id))
        .collect();
    input.iter().filter_map(move |row| {
        (row.state == WorkerState::Done
            && !hidden.contains(&row.id)
            && exec_parent(&row.id).is_none_or(|parent| !hidden.contains(parent))
            && !protected_parents.contains(row.id.as_str()))
        .then_some(row.id.as_str())
    })
}

/// Preserve host-only order; merge chat-owned rows like Iced: live, then newest.
pub fn rows(input: &[RosterEntry], now_ms: u64) -> Vec<RosterRow> {
    let retained = retained_ids(input, now_ms);
    let mut ordered: Vec<_> = input
        .iter()
        .filter(|row| retained.contains(row.id.as_str()))
        .collect();
    if input
        .iter()
        .any(|row| row.id.starts_with("cx:") || row.id.starts_with("sub:"))
    {
        let mut top: Vec<_> = ordered
            .iter()
            .copied()
            .filter(|row| exec_parent(&row.id).is_none())
            .collect();
        top.sort_by(|a, b| {
            b.state.is_live().cmp(&a.state.is_live()).then_with(|| {
                match (a.started_at_ms, b.started_at_ms) {
                    (Some(a), Some(b)) if a != b => b.cmp(&a),
                    _ => b.sequence.cmp(&a.sequence),
                }
            })
        });
        ordered = top
            .into_iter()
            .flat_map(|row| {
                std::iter::once(row).chain(input.iter().filter(|child| {
                    retained.contains(child.id.as_str())
                        && exec_parent(&child.id) == Some(row.id.as_str())
                }))
            })
            .collect();
    }
    ordered
        .into_iter()
        .map(|row| {
            let what = if row.id.starts_with("cx:") || row.id.starts_with("sub:") {
                row.activity.clone()
            } else if row.checkout.is_empty() {
                String::new()
            } else {
                let folder = row
                    .checkout
                    .rsplit(['/', '\\'])
                    .find(|part| !part.is_empty())
                    .unwrap_or(&row.checkout);
                format!("· in {folder}")
            };
            RosterRow {
                id: row.id.clone(),
                name: if row.model.is_empty() || row.name.ends_with(&format!(" · {}", row.model)) {
                    row.name.clone()
                } else {
                    format!("{} · {}", row.name, row.model)
                },
                what,
                elapsed: elapsed_text(row, now_ms),
                state: row.state,
            }
        })
        .collect()
}

pub fn elapsed_text(row: &RosterEntry, now_ms: u64) -> String {
    if row.state == WorkerState::Queued {
        return row
            .queued_limit_label
            .as_deref()
            .unwrap_or("queued")
            .to_owned();
    }

    let duration = match (row.state.is_live(), row.started_at_ms) {
        (true, Some(started_at_ms)) => Some(now_ms.saturating_sub(started_at_ms)),
        (false, start) => row.duration_ms.or_else(|| {
            start.and_then(|start| row.ended_at_ms.map(|end| end.saturating_sub(start)))
        }),
        (true, None) => None,
    };
    let mut parts = Vec::new();
    if let Some(duration) = duration {
        parts.push(elapsed(duration));
    }
    if let Some(tokens) = row.tokens {
        parts.push(format!("↓ {tokens} tokens"));
    }
    parts.join(" · ")
}

pub fn exec_parent(id: &str) -> Option<&str> {
    let rest = id.strip_prefix("cx:")?;
    Some(&id[..3 + rest.find(':')?])
}

/// Open reveals a card locally. Only explicit worker/file actions navigate the host;
/// dismissal hides this chat's roster row without changing the worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RosterOutcome {
    ArchiveStopped,
    Open {
        id: String,
    },
    OpenWorker {
        id: String,
    },
    OpenFile {
        path: std::path::PathBuf,
        review: bool,
        line: Option<usize>,
    },
    Dismiss {
        id: String,
    },
}

/// Iced hides the `×` on live rows and shows it on finished ones
/// (assets/agent_chat.html `v.x.style.display = row.live ? 'none' : ''`).
pub fn shows_dismiss(state: WorkerState) -> bool {
    !state.is_live()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn queued_worker() -> RosterEntry {
        RosterEntry {
            id: "queued-worker".into(),
            name: "Worker".into(),
            model: String::new(),
            checkout: String::new(),
            activity: String::new(),
            state: WorkerState::Queued,
            queued_limit_label: None,
            started_at_ms: Some(1_000),
            ended_at_ms: None,
            duration_ms: None,
            tokens: None,
            sequence: 0,
            recovery_held: false,
        }
    }

    #[test]
    fn queued_worker_waiting_for_a_slot_says_queued() {
        assert_eq!(elapsed_text(&queued_worker(), 60_000), "queued");
    }

    #[test]
    fn queued_worker_has_no_ticking_clock() {
        let row = queued_worker();
        assert_eq!(elapsed_text(&row, 60_000), elapsed_text(&row, 120_000));
    }

    #[test]
    fn queued_worker_with_plan_hold_and_known_reset() {
        use crate::plan_limits::{queued_limit_text, Provider};
        let mut row = queued_worker();
        // 1970-01-01 13:37 UTC.
        let reset = 13 * 3_600 + 37 * 60;
        row.queued_limit_label = Some(queued_limit_text(
            Provider::Codex,
            Some(reset),
            0,
            &chrono::Utc,
        ));
        assert_eq!(
            elapsed_text(&row, 60_000),
            "queued: Codex limit until 1:37 PM"
        );
        row.queued_limit_label = Some(queued_limit_text(
            Provider::Claude,
            Some(reset + 86_400),
            0,
            &chrono::Utc,
        ));
        assert_eq!(
            elapsed_text(&row, 60_000),
            "queued: Claude Code limit until Fri 1:37 PM"
        );
    }

    #[test]
    fn queued_worker_with_plan_hold_and_unknown_reset() {
        use crate::plan_limits::{queued_limit_text, Provider};
        let mut row = queued_worker();
        row.queued_limit_label = Some(queued_limit_text(Provider::Codex, None, 0, &chrono::Utc));
        assert_eq!(elapsed_text(&row, 60_000), "queued: Codex limit");
    }

    #[test]
    fn dismiss_shown_only_on_finished_rows() {
        for live in [
            WorkerState::Queued,
            WorkerState::Running,
            WorkerState::Waiting,
        ] {
            assert!(!shows_dismiss(live), "{live:?}");
        }
        for done in [WorkerState::Blocked, WorkerState::Done, WorkerState::Failed] {
            assert!(shows_dismiss(done), "{done:?}");
        }
    }
    #[test]
    fn visible_counts_match_roster_visibility_and_state_order_fields() {
        let entry = |id: &str, state| RosterEntry {
            id: id.into(),
            name: id.into(),
            model: String::new(),
            checkout: String::new(),
            activity: String::new(),
            state,
            started_at_ms: None,
            ended_at_ms: None,
            duration_ms: None,
            tokens: None,
            recovery_held: false,
            queued_limit_label: None,
            sequence: 0,
        };
        let input = [
            entry("waiting", WorkerState::Waiting),
            entry("blocked", WorkerState::Blocked),
            entry("failed", WorkerState::Failed),
            entry("running", WorkerState::Running),
            entry("queued", WorkerState::Queued),
            entry("done", WorkerState::Done),
            entry("cx:parent:child", WorkerState::Done),
            entry("cx:parent", WorkerState::Done),
        ];
        let hidden = ["done".to_owned()].into_iter().collect();
        assert_eq!(
            visible_counts(&input, &hidden, 0),
            RosterCounts {
                waiting: 1,
                blocked: 1,
                failed: 1,
                running: 1,
                queued: 1,
                done: 2,
            }
        );
        let counts = visible_counts(&input, &hidden, 0);
        assert_eq!(counts.summary_state(), Some(WorkerState::Waiting));
        assert_eq!(
            RosterCounts {
                failed: 1,
                running: 1,
                queued: 1,
                done: 1,
                ..Default::default()
            }
            .summary_state(),
            Some(WorkerState::Failed)
        );
        assert_eq!(
            RosterCounts {
                running: 1,
                queued: 1,
                done: 1,
                ..Default::default()
            }
            .summary_state(),
            Some(WorkerState::Running)
        );
        assert_eq!(
            RosterCounts {
                done: 1,
                ..Default::default()
            }
            .summary_state(),
            Some(WorkerState::Done)
        );
        assert_eq!(visible_counts(&[], &hidden, 0).total(), 0);
    }

    #[test]
    fn stopped_rows_age_at_draw_time_and_counts_match_rows() {
        let hour = 60 * 60 * 1_000;
        let now = 200 * hour;
        let row = |id: &str, state, ended_at_ms| RosterEntry {
            id: id.into(),
            name: id.into(),
            model: String::new(),
            checkout: String::new(),
            activity: String::new(),
            state,
            started_at_ms: None,
            ended_at_ms,
            duration_ms: None,
            tokens: None,
            recovery_held: false,
            queued_limit_label: None,
            sequence: 0,
        };
        let input = vec![
            row("blocked-23h", WorkerState::Blocked, Some(now - 23 * hour)),
            row("failed-23h", WorkerState::Failed, Some(now - 23 * hour)),
            row("blocked-24h", WorkerState::Blocked, Some(now - 24 * hour)),
            row("blocked-25h", WorkerState::Blocked, Some(now - 25 * hour)),
            row("failed-25h", WorkerState::Failed, Some(now - 25 * hour)),
            row("blocked-no-end", WorkerState::Blocked, None),
            row("live-5d", WorkerState::Running, Some(now - 5 * 24 * hour)),
        ];
        let hidden = std::collections::HashSet::new();
        let shown = rows(&input, now);
        assert_eq!(
            shown.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
            [
                "blocked-23h",
                "failed-23h",
                "blocked-24h",
                "blocked-no-end",
                "live-5d"
            ]
        );
        assert_eq!(visible_counts(&input, &hidden, now).total(), shown.len());

        // The same projection is re-evaluated when drawn later; it needs no
        // input mutation or timer to age out the previously current row.
        assert!(rows(&input, now + 2 * hour)
            .iter()
            .all(|row| row.id != "blocked-23h"));
        assert_eq!(
            visible_counts(&input, &hidden, now + 2 * hour).total(),
            rows(&input, now + 2 * hour).len()
        );
    }

    #[test]
    fn stopped_host_rows_age_in_a_chat_that_also_has_subagent_rows() {
        let hour = 60 * 60 * 1_000;
        let now = 100 * hour;
        let entry = |id: &str, state, ended_at_ms| RosterEntry {
            id: id.into(),
            name: id.into(),
            model: String::new(),
            checkout: String::new(),
            activity: String::new(),
            state,
            started_at_ms: None,
            ended_at_ms,
            duration_ms: None,
            tokens: None,
            recovery_held: false,
            queued_limit_label: None,
            sequence: 0,
        };
        let input = [
            entry("sub:reviewer", WorkerState::Running, None),
            entry("dlg:old", WorkerState::Failed, Some(now - 72 * hour)),
            entry("dlg:current", WorkerState::Blocked, Some(now - hour)),
        ];
        let shown = rows(&input, now);
        assert!(shown.iter().all(|row| row.id != "dlg:old"));
        assert_eq!(shown.len(), 2);
        assert_eq!(
            visible_counts(&input, &Default::default(), now).total(),
            shown.len()
        );
    }

    #[test]
    fn aged_chat_owned_child_does_not_remove_parent_with_current_child() {
        let hour = 60 * 60 * 1_000;
        let now = 100 * hour;
        let entry = |id: &str, state, ended_at_ms| RosterEntry {
            id: id.into(),
            name: id.into(),
            model: String::new(),
            checkout: String::new(),
            activity: String::new(),
            state,
            started_at_ms: None,
            ended_at_ms,
            duration_ms: None,
            tokens: None,
            recovery_held: false,
            queued_limit_label: None,
            sequence: 0,
        };
        let input = [
            entry("cx:parent", WorkerState::Failed, Some(now - 30 * hour)),
            entry("cx:parent:old", WorkerState::Failed, Some(now - 25 * hour)),
            entry("cx:parent:current", WorkerState::Blocked, Some(now - hour)),
        ];
        assert_eq!(
            rows(&input, now)
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            ["cx:parent", "cx:parent:current"]
        );
    }

    #[test]
    fn three_hundred_delegations_age_and_count_in_one_projection() {
        let now = 200 * 60 * 60 * 1_000;
        let input: Vec<_> = (0..300)
            .map(|index| RosterEntry {
                id: format!("dlg:{index}"),
                name: "Worker".into(),
                model: String::new(),
                checkout: String::new(),
                activity: String::new(),
                state: if index < 100 {
                    WorkerState::Failed
                } else if index < 200 {
                    WorkerState::Blocked
                } else {
                    WorkerState::Running
                },
                started_at_ms: None,
                ended_at_ms: Some(if index < 150 {
                    now - 25 * 60 * 60 * 1_000
                } else {
                    now
                }),
                duration_ms: None,
                tokens: None,
                recovery_held: false,
                queued_limit_label: None,
                sequence: index,
            })
            .collect();
        let counts = visible_counts(&input, &Default::default(), now);
        assert_eq!(rows(&input, now).len(), 150);
        assert_eq!(counts.failed, 0);
        assert_eq!(counts.blocked, 50);
        assert_eq!(counts.running, 100);
        assert_eq!(counts.total(), 150);
    }
    #[test]
    fn hide_finished_keeps_a_done_parent_with_a_non_done_child() {
        let entry = |id: &str, state| RosterEntry {
            id: id.into(),
            name: String::new(),
            model: String::new(),
            checkout: String::new(),
            activity: String::new(),
            state,
            started_at_ms: None,
            ended_at_ms: None,
            duration_ms: None,
            tokens: None,
            recovery_held: false,
            queued_limit_label: None,
            sequence: 0,
        };
        let mut input = [
            entry("done", WorkerState::Done),
            entry("cx:parent", WorkerState::Done),
            entry("cx:parent:child", WorkerState::Blocked),
            entry("cx:hidden", WorkerState::Done),
            entry("cx:hidden:child", WorkerState::Done),
        ];
        let hidden = ["cx:hidden".to_owned()].into_iter().collect();
        assert_eq!(
            hideable_finished(&input, &hidden).collect::<Vec<_>>(),
            ["done"]
        );
        input[2].state = WorkerState::Done;
        assert_eq!(
            hideable_finished(&input, &hidden).collect::<Vec<_>>(),
            ["done", "cx:parent", "cx:parent:child"]
        );
    }

    #[test]
    fn subagents_merge_with_delegations_by_live_then_start_or_appearance() {
        let entry = |id: &str, state, start, sequence| RosterEntry {
            id: id.into(),
            name: "Subagent".into(),
            model: String::new(),
            checkout: String::new(),
            activity: "starting".into(),
            state,
            started_at_ms: start,
            ended_at_ms: None,
            duration_ms: None,
            tokens: None,
            recovery_held: false,
            queued_limit_label: None,
            sequence,
        };
        let input = [
            entry("dlg:done", WorkerState::Done, Some(30_000), 1),
            entry("sub:older", WorkerState::Running, Some(10_000), 2),
            entry("dlg:live", WorkerState::Running, Some(20_000), 3),
            entry("sub:newer", WorkerState::Running, Some(20_000), 4),
        ];
        assert_eq!(
            rows(&input, 40_000)
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            ["sub:newer", "dlg:live", "sub:older", "dlg:done"]
        );
        let input = [
            entry("sub:unknown", WorkerState::Done, None, 10),
            entry("dlg:known", WorkerState::Done, Some(30_000), 8),
            entry("sub:unknown-newer", WorkerState::Done, None, 11),
        ];
        assert_eq!(
            rows(&input, 40_000)
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            ["sub:unknown-newer", "sub:unknown", "dlg:known"]
        );
    }
    #[test]
    fn worker_roster_shows_worktree_folder_name() {
        for path in [
            "/Users/placeholder/.config/placeholder/worktrees/repo/TRU-274-placeholder-worker",
            "/placeholder/worktrees/TRU-274-placeholder-worker/",
            r"C:\placeholder\worktrees\TRU-274-placeholder-worker",
        ] {
            let row = rows(
                &[RosterEntry {
                    id: "dlg:placeholder-worker".into(),
                    name: "Worker · Codex".into(),
                    model: "gpt-6.1-sol".into(),
                    checkout: path.into(),
                    activity: String::new(),
                    state: WorkerState::Running,
                    started_at_ms: None,
                    ended_at_ms: None,
                    duration_ms: None,
                    tokens: None,
                    recovery_held: false,
                    queued_limit_label: None,
                    sequence: 0,
                }],
                0,
            )
            .remove(0);
            assert_eq!(
                format!("{} {}", row.name, row.what),
                "Worker · Codex · gpt-6.1-sol · in TRU-274-placeholder-worker"
            );
        }
    }

    #[test]
    fn roster_matches_iced_role_backend_model_checkout_and_elapsed() {
        let worker = |id: &str, state, started_at_ms: Option<u64>, ended_at_ms| RosterEntry {
            id: id.into(),
            name: "Worker · Codex".into(),
            model: "gpt-6.1-sol".into(),
            checkout: "/tmp/TRU-274".into(),
            activity: "Running Bash".into(),
            state,
            started_at_ms,
            ended_at_ms,
            duration_ms: None,
            tokens: None,
            recovery_held: false,
            queued_limit_label: None,
            sequence: 0,
        };
        let input = vec![
            worker("new", WorkerState::Running, Some(2_000), None),
            worker("old", WorkerState::Running, Some(1_000), None),
            worker("done", WorkerState::Done, Some(10_000), Some(12_000)),
        ];
        let rows = rows(&input, 187_000);
        assert_eq!(
            rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
            ["new", "old", "done"]
        );
        assert_eq!(rows[0].name, "Worker · Codex · gpt-6.1-sol");
        assert_eq!(rows[0].what, "· in TRU-274");
        assert!(rows.iter().all(|row| row.what == "· in TRU-274"));
        assert_eq!(rows[1].elapsed, "3m 6s");
        assert_eq!(rows[2].elapsed, "2.0s");
        assert!(super::rows(&[], 0).is_empty());
        assert_eq!(elapsed(0), "0.0s");
        let row = super::rows(
            &[worker(
                "saved",
                WorkerState::Blocked,
                Some(0),
                Some(1_014_000),
            )],
            2_000_000,
        )
        .remove(0);
        assert_eq!(
            format!("{} {} {} ×", row.name, row.what, row.elapsed),
            "Worker · Codex · gpt-6.1-sol · in TRU-274 16m 54s ×"
        );
    }

    #[test]
    fn roster_keeps_review_and_consult_role_labels_and_iced_checkout_text() {
        let entry = |name: &str, model: &str| RosterEntry {
            id: name.into(),
            name: name.into(),
            model: model.into(),
            checkout: "/work/TRU-274-long-checkout".into(),
            activity: String::new(),
            state: WorkerState::Running,
            started_at_ms: Some(0),
            ended_at_ms: None,
            duration_ms: None,
            tokens: None,
            recovery_held: false,
            queued_limit_label: None,
            sequence: 0,
        };

        let rows = rows(
            &[
                entry("Review", "claude-sonnet"),
                entry("Consult", "claude-opus"),
                entry("Codex review", "gpt-6.1-sol"),
            ],
            1_000,
        );

        assert_eq!(rows[0].name, "Review · claude-sonnet");
        assert_eq!(rows[1].name, "Consult · claude-opus");
        assert_eq!(rows[2].name, "Codex review · gpt-6.1-sol");
        assert!(rows
            .iter()
            .all(|row| row.what == "· in TRU-274-long-checkout"));
        assert!(rows.iter().all(|row| row.elapsed == "1.0s"));

        let missing_time = RosterEntry {
            started_at_ms: None,
            ..entry("Worker · Codex", "gpt-6.1-sol")
        };
        assert!(super::rows(&[missing_time], 1_000)[0].elapsed.is_empty());
        let missing_end = RosterEntry {
            state: WorkerState::Done,
            started_at_ms: Some(0),
            ..entry("Worker · Codex", "gpt-6.1-sol")
        };
        assert!(super::rows(&[missing_end], 1_000)[0].elapsed.is_empty());
    }

    #[test]
    fn roster_preserves_iced_order_for_live_waiting_ended_and_finished_rows() {
        let worker = |id: &str, state, started_at_ms: Option<u64>, ended_at_ms| RosterEntry {
            id: id.into(),
            name: "Worker · Codex".into(),
            model: "gpt-6.1-sol".into(),
            checkout: String::new(),
            activity: String::new(),
            state,
            started_at_ms,
            ended_at_ms,
            duration_ms: None,
            tokens: None,
            recovery_held: false,
            queued_limit_label: None,
            sequence: 0,
        };
        let iced_order = vec![
            worker("live", WorkerState::Running, Some(3_000), None),
            worker("finished", WorkerState::Done, Some(4_000), Some(5_000)),
            worker(
                "waiting-ended",
                WorkerState::Blocked,
                Some(2_000),
                Some(6_000),
            ),
        ];

        let rows = rows(&iced_order, 10_000);

        assert_eq!(
            rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
            ["live", "finished", "waiting-ended"]
        );
    }
}

#[cfg(test)]
mod external_tests {
    use super::*;
    #[test]
    fn live_exec_roster_orders_running_then_newest_and_keeps_children_with_parent() {
        let row = |id: &str, state, start| RosterEntry {
            id: id.into(),
            name: "Synthetic".into(),
            model: String::new(),
            checkout: String::new(),
            activity: "running · in checkout — inspecting".into(),
            state,
            started_at_ms: Some(start),
            ended_at_ms: None,
            duration_ms: None,
            tokens: None,
            recovery_held: false,
            queued_limit_label: None,
            sequence: 0,
        };
        let entries = [
            row("done", WorkerState::Done, 9000),
            row("cx:1-1", WorkerState::Running, 1000),
            row("cx:1-1:child", WorkerState::Done, 1000),
            row("cx:2-2", WorkerState::Running, 2000),
        ];
        let actual = rows(&entries, 10000);
        assert_eq!(
            actual.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
            ["cx:2-2", "cx:1-1", "cx:1-1:child", "done"]
        );
        assert_eq!(actual[0].what, "running · in checkout — inspecting");
        assert_eq!(exec_parent("cx:1-1:child"), Some("cx:1-1"));
    }
}
