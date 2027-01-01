//! Live-only outside-tool cards; deliberately absent from saved conversation.
use super::*;
use gitterm_core::chat::external::{RunState, RunView};

impl ChatView {
    pub fn finish_external_runs(&mut self, at_ms: i64, cx: &mut Context<Self>) {
        let runs = self
            .external_runs
            .values()
            .filter(|run| run.state == RunState::Running)
            .cloned()
            .map(|mut run| {
                run.finish(at_ms);
                run
            })
            .collect();
        self.set_external_runs(runs, cx);
    }

    pub fn set_external_runs(&mut self, runs: Vec<RunView>, cx: &mut Context<Self>) {
        let count = self.model.rows.len();
        let following = self.scroller.read(cx).is_following_tail();
        let mut changed = Vec::new();
        for run in runs {
            if self.external_runs.get(&run.key) == Some(&run) {
                continue;
            }
            let rows = self.model.upsert_codex_exec(&run);
            let sequence = self.model.rows[rows[0]].id;
            let id = format!("cx:{}", run.key);
            let child_prefix = format!("{id}:");
            let mut replacements = external_roster_rows(&run, sequence).into_iter();
            self.roster.retain_mut(|row| {
                if row.id != id && !row.id.starts_with(&child_prefix) {
                    return true;
                }
                let Some(replacement) = replacements.next() else {
                    return false;
                };
                *row = replacement;
                true
            });
            self.roster.extend(replacements);
            self.external_runs.insert(run.key.clone(), run);
            changed.extend(rows);
        }
        if changed.is_empty() {
            return;
        }
        if self.model.rows.len() > count {
            self.derived.append_external_rows(&self.model, count);
            self.row_views.resize(self.model.rows.len(), None);
        }
        if !following {
            self.new_messages = true;
        }
        self.scroller.update(cx, |state, cx| {
            state.append(self.model.rows.len() - count, cx);
            for &index in &changed {
                state.remeasure_items(index..index + 1, cx);
            }
            state.follow_output(cx);
        });
        let finding = self.find_open && !self.find.query.is_empty();
        if finding {
            self.find.refresh(&self.model, &changed, &[]);
        }
        for index in changed {
            if let Some(view) = &self.row_views[index] {
                let row = self.model.rows[index].clone();
                view.update(cx, |view, cx| view.set_row(row, cx));
            }
            if finding {
                self.update_row_find(index, cx);
            }
        }
        self.sync_activity_tick(cx);
        Self::notify_transcript(cx);
    }

    pub fn set_external_runs_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        self.external_runs_visible = visible;
        self.sync_activity_tick(cx);
    }

    pub(super) fn refresh_external_roster(&mut self) {
        self.roster
            .retain(|row| !row.id.starts_with("cx:") && !row.id.starts_with("sub:"));
        self.roster.extend(self.model.subagent_roster());
        let sequences: std::collections::HashMap<_, _> = self
            .model
            .rows
            .iter()
            .filter_map(|row| Some((row.roster_id.as_deref()?, row.id)))
            .collect();
        for row in &mut self.roster {
            if let Some(sequence) = sequences.get(row.id.as_str()) {
                row.sequence = *sequence;
            }
        }
        for run in self.external_runs.values() {
            let id = format!("cx:{}", run.key);
            let sequence = sequences.get(id.as_str()).copied().unwrap_or_default();
            self.roster.extend(external_roster_rows(run, sequence));
        }
    }
}

fn external_roster_rows(run: &RunView, sequence: u64) -> Vec<roster::RosterEntry> {
    let mut rows = Vec::with_capacity(run.subagents.len() + 1);
    let running = run.state == RunState::Running;
    let id = format!("cx:{}", run.key);
    rows.push(roster::RosterEntry {
        id: id.clone(),
        name: "Codex (exec)".into(),
        model: run.model.clone().unwrap_or_default(),
        checkout: run.checkout.clone().unwrap_or_default(),
        activity: format!(
            "{}{}{}",
            if running { "running" } else { "finished" },
            run.checkout
                .as_ref()
                .map(|checkout| format!(" · in {checkout}"))
                .unwrap_or_default(),
            run.activity
                .as_ref()
                .map(|a| format!(" — {}", a.text))
                .unwrap_or_default()
        ),
        state: if running {
            roster::WorkerState::Running
        } else {
            roster::WorkerState::Done
        },
        started_at_ms: u64::try_from(run.started_at_ms).ok(),
        ended_at_ms: run.ended_at_ms.and_then(|at| u64::try_from(at).ok()),
        duration_ms: None,
        tokens: None,
        recovery_held: false,
        queued_limit_label: None,
        sequence,
    });
    for sub in &run.subagents {
        rows.push(roster::RosterEntry {
            id: format!("{id}:{}", sub.thread_id),
            name: format!(
                "↳ {}",
                sub.nickname
                    .as_ref()
                    .or(sub.agent_path.as_ref())
                    .map(String::as_str)
                    .unwrap_or("subagent")
            ),
            model: String::new(),
            checkout: String::new(),
            activity: format!(
                "{}{}{}",
                if sub.nickname.is_some() {
                    sub.agent_path
                        .as_ref()
                        .map(|path| format!("{path} · "))
                        .unwrap_or_default()
                } else {
                    String::new()
                },
                sub.state,
                sub.activity
                    .as_ref()
                    .map(|a| format!(" — {}", a.text))
                    .unwrap_or_default()
            ),
            state: if sub.state == "running" {
                roster::WorkerState::Running
            } else {
                roster::WorkerState::Done
            },
            started_at_ms: None,
            ended_at_ms: None,
            duration_ms: None,
            tokens: None,
            recovery_held: false,
            queued_limit_label: None,
            sequence,
        });
    }
    rows
}

pub(super) fn display_title(row: &Row) -> String {
    let Some(run) = &row.external_run else {
        return row.title.clone();
    };
    let end = run
        .ended_at_ms
        .and_then(|at| u64::try_from(at).ok())
        .unwrap_or_else(crate::composer::now_ms);
    let duration = end.saturating_sub(u64::try_from(run.started_at_ms).unwrap_or(0));
    let state = if run.state == RunState::Running {
        let seconds = duration / 1000;
        format!("running {}:{:02}", seconds / 60, seconds % 60)
    } else {
        format!("finished · {}", crate::composer::elapsed(duration))
    };
    crate::model::codex_exec_title(run, &state)
}
