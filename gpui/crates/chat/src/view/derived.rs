//! Transcript-only derivations. Composer, selection, folds and typography do
//! not change these inputs. Layout stays in the retained list/text entities.
use super::*;
use std::cell::RefCell;

#[derive(Default)]
pub(super) struct Cache {
    revision: std::cell::Cell<u64>,
    transcript: RefCell<Option<(TranscriptKey, Rc<Transcript>)>>,
    /// Per-message parse results survive appends and unrelated tool updates.
    markdown: RefCell<HashMap<u64, Rc<crate::markdown::Parsed>>>,
}

#[derive(PartialEq, Eq)]
struct TranscriptKey {
    revision: u64,
    rows: usize,
    completed_turns: usize,
    live: bool,
}

pub(super) struct Transcript {
    pub starts: Vec<usize>,
    pub work: Vec<turns::WorkFold>,
    pub runs: Vec<tool_runs::Run>,
    pub turns: Vec<turns::Turn>,
    pub pending: Vec<usize>,
    work_at: Vec<Option<usize>>,
    run_at: Vec<Option<usize>>,
    turn_at: Vec<Option<usize>>,
}

impl Cache {
    pub fn invalidate(&mut self) {
        self.revision.set(self.revision.get().wrapping_add(1));
    }

    fn markdown(&self, row: &Row) -> Rc<crate::markdown::Parsed> {
        let mut messages = self.markdown.borrow_mut();
        let parsed = messages.entry(row.id).or_insert_with(|| {
            #[cfg(test)]
            super::perf::MARKDOWN.set(super::perf::MARKDOWN.get() + 1);
            Rc::new(crate::markdown::Parsed::new(&row.body))
        });
        if parsed.source != row.body {
            #[cfg(test)]
            super::perf::MARKDOWN.set(super::perf::MARKDOWN.get() + 1);
            *parsed = Rc::new(crate::markdown::Parsed::new(&row.body));
        }
        parsed.clone()
    }

    pub fn markdown_body(&self, row: &Row) -> String {
        if row.kind == RowKind::Assistant && row.scope.is_empty() {
            self.markdown(row).assistant_source().to_owned()
        } else {
            copy::markdown_body(row)
        }
    }

    /// An external row adds a standalone block to the current turn. It
    /// cannot change an earlier fold, tool group, or permission request.
    pub fn append_external_rows(&self, model: &ChatModel, from: usize) {
        let mut cached = self.transcript.borrow_mut();
        let Some((key, transcript)) = cached.as_mut() else {
            return;
        };
        if key.revision != self.revision.get()
            || key.rows != from
            || key.completed_turns != model.completed_turns.len()
            || key.live != model.live
        {
            return;
        }
        let Some(transcript) = Rc::get_mut(transcript) else {
            return;
        };
        let end = model.rows.len();
        transcript.starts.extend(from..end);
        transcript.work_at.resize(end, None);
        transcript.run_at.resize(end, None);
        let last_turn = transcript.turns.len().checked_sub(1);
        if let Some(last) = last_turn {
            transcript.turns[last].end = end;
        }
        transcript.turn_at.resize(end, last_turn);
        key.rows = end;
    }

    pub fn get(&self, model: &ChatModel) -> Rc<Transcript> {
        let key = TranscriptKey {
            revision: self.revision.get(),
            rows: model.rows.len(),
            completed_turns: model.completed_turns.len(),
            live: model.live,
        };
        if let Some((previous, cached)) = self.transcript.borrow().as_ref()
            && *previous == key
        {
            return cached.clone();
        }
        let work = turns::work_folds_with(model, &mut |row| {
            if row.kind != RowKind::Assistant {
                return false;
            }
            row.body.encode_utf16().count() >= 280 || self.markdown(row).substantial()
        });
        let runs = tool_runs::group(model, &work);
        let turns = turns::group(&model.rows);
        let starts = scroll::block_starts_from(model, &work, &runs);
        let mut work_at = vec![None; model.rows.len()];
        let mut run_at = work_at.clone();
        let mut turn_at = work_at.clone();
        for (index, fold) in work.iter().enumerate() {
            work_at[fold.range.clone()].fill(Some(index));
        }
        for (index, run) in runs.iter().enumerate() {
            run_at[run.range.clone()].fill(Some(index));
        }
        for (index, turn) in turns.iter().enumerate() {
            turn_at[turn.user_row..turn.end].fill(Some(index));
        }
        let derived = Rc::new(Transcript {
            starts,
            work,
            runs,
            turns,
            pending: model.pending_rows(),
            work_at,
            run_at,
            turn_at,
        });
        *self.transcript.borrow_mut() = Some((key, derived.clone()));
        derived
    }
}

impl Transcript {
    pub fn work_at(&self, index: usize) -> Option<&turns::WorkFold> {
        self.work_at[index].map(|fold| &self.work[fold])
    }
    pub fn run_at(&self, index: usize) -> Option<&tool_runs::Run> {
        self.run_at[index].map(|run| &self.runs[run])
    }
    pub fn turn_at(&self, index: usize) -> Option<&turns::Turn> {
        self.turn_at[index].map(|turn| &self.turns[turn])
    }
    pub fn initial_start(&self) -> usize {
        self.starts
            .get(crate::interactions::history_start(self.starts.len()))
            .copied()
            .unwrap_or(0)
    }
}
