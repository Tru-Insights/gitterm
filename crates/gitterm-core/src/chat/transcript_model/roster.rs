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
    pub started_at_ms: Option<u64>,
    pub ended_at_ms: Option<u64>,
    /// Completion usage takes precedence over wall time, as in Iced.
    pub duration_ms: Option<u64>,
    pub tokens: Option<u64>,
    /// Appearance order, shared with transcript cards for missing/equal times.
    pub sequence: u64,
}
#[derive(Debug, PartialEq, Eq)]
pub struct RosterRow {
    pub id: String,
    pub name: String,
    pub what: String,
    pub elapsed: String,
    pub state: WorkerState,
}

/// Preserve host-only order; merge chat-owned rows like Iced: live, then newest.
pub fn rows(input: &[RosterEntry], now_ms: u64) -> Vec<RosterRow> {
    let mut ordered: Vec<_> = input.iter().collect();
    if input
        .iter()
        .any(|row| row.id.starts_with("cx:") || row.id.starts_with("sub:"))
    {
        let mut top: Vec<_> = input
            .iter()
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
                std::iter::once(row).chain(
                    input
                        .iter()
                        .filter(move |child| exec_parent(&child.id) == Some(row.id.as_str())),
                )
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
