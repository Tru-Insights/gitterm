//! Late owner snapshots fill request anchors or insert at retained source boundaries.
use super::*;
use crate::chat::transcript_model::delegation::DelegationCard;

/// Read-only remote projection. It contains no task ownership or mutation contract.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DelegationSummary {
    pub id: String,
    pub created_at: String,
    pub title: String,
    pub body: String,
}

#[cfg(feature = "runtime")]
impl From<&crate::remote::protocol::v6::WorkerSummary> for DelegationSummary {
    fn from(worker: &crate::remote::protocol::v6::WorkerSummary) -> Self {
        Self {
            id: worker.delegation_id.clone(),
            created_at: worker.created_at.clone(),
            title: format!(
                "{} · {} · {}",
                worker.delegation_kind, worker.title, worker.delegation_status
            ),
            body: literal(
                &[worker.issue_key.as_str(), worker.branch.as_str()]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" · "),
            ),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct RowInsertion {
    pub index: usize,
    pub count: usize,
}

#[derive(Clone, Copy, Debug)]
struct Boundary {
    row: usize,
    offset: Option<usize>,
}
impl Boundary {
    fn coordinate(self) -> (usize, usize) {
        (self.row, self.offset.unwrap_or(0))
    }
}

struct PlacedBoundary {
    boundary: Boundary,
    at: Option<SourceTime>,
    index: usize,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct HistoryPosition {
    at: SourceTime,
    boundary: Boundary,
}

// Chrono keeps leap-second subseconds above 1e9 distinct from the next second.
pub(super) type SourceTime = (i64, u32);

pub(super) fn timestamp(value: &str) -> Option<SourceTime> {
    let instant = chrono::DateTime::parse_from_rfc3339(value).ok()?;
    Some((instant.timestamp(), instant.timestamp_subsec_nanos()))
}

impl ChatModel {
    pub fn delegations_match(&self, cards: &[DelegationCard]) -> bool {
        cards.iter().all(|card| {
            self.delegation_rows
                .get(&card.delegation.delegation_id)
                .is_some_and(|&index| self.rows[index].delegation.as_ref() == Some(card))
        })
    }

    pub fn upsert_delegations(&mut self, cards: Vec<DelegationCard>) -> Vec<usize> {
        let start = self.rows.len();
        let mut added = Vec::new();
        let mut changed = Vec::new();
        for card in cards {
            let id = &card.delegation.delegation_id;
            let index = match self.delegation_rows.get(id) {
                Some(&index) => index,
                None => {
                    let index = self.push(RowKind::Delegation, "", String::new(), String::new());
                    self.rows[index].roster_id = Some(format!("dlg:{id}"));
                    self.delegation_rows.insert(id.clone(), index);
                    added.push(timestamp(&card.delegation.created_at));
                    index
                }
            };
            let row = &mut self.rows[index];
            if row.delegation.as_ref() == Some(&card) {
                continue;
            }
            row.title = format!(
                "{} · {} · {}",
                card.header(),
                card.target(),
                card.state_text(crate::chat::transcript_model::composer::now_ms())
            );
            row.body = card.body();
            row.delegation = Some(card);
            changed.push(index);
        }
        self.place_added(start, added, changed)
    }

    pub fn upsert_delegation_summaries(&mut self, summaries: Vec<DelegationSummary>) -> Vec<usize> {
        let start = self.rows.len();
        let mut added = Vec::new();
        let mut changed = Vec::new();
        for summary in summaries {
            let index = match self.delegation_rows.get(&summary.id) {
                Some(&index) => index,
                None => {
                    let index = self.push(RowKind::Delegation, "", String::new(), String::new());
                    self.rows[index].roster_id = Some(format!("dlg:{}", summary.id));
                    self.delegation_rows.insert(summary.id, index);
                    added.push(timestamp(&summary.created_at));
                    index
                }
            };
            let row = &mut self.rows[index];
            if row.title != summary.title || row.body != summary.body {
                row.title = summary.title;
                row.body = summary.body;
                changed.push(index);
            }
        }
        self.place_added(start, added, changed)
    }

    pub(super) fn record_history_position(&mut self, record: &Record) {
        let Some(at) = self.recorded_source_time.take().or_else(|| {
            record
                .at_ms
                .map(|at| ((at / 1000) as i64, (at % 1000) as u32 * 1_000_000))
        }) else {
            return;
        };
        // Only record highs can be the first source event strictly after a
        // creation time. This also handles out-of-order transcript clocks.
        if self
            .history_positions
            .last()
            .is_some_and(|last| last.at >= at)
        {
            return;
        }
        // Even a non-rendering event (for example a subagent update) can
        // fall between two deltas that later merge into this root row.
        let boundary = match self.streams.get("") {
            Some(&(kind, row)) if row + 1 == self.rows.len() => Boundary {
                row,
                offset: Some(if kind == RowKind::Thinking {
                    self.thinking.get(&row).map_or(0, String::len)
                } else {
                    self.rows[row].body.len()
                }),
            },
            _ => Boundary {
                row: self.rows.len(),
                offset: None,
            },
        };
        self.history_positions
            .push(HistoryPosition { at, boundary });
    }

    fn place_added(
        &mut self,
        start: usize,
        times: Vec<Option<SourceTime>>,
        mut changed: Vec<usize>,
    ) -> Vec<usize> {
        if times.is_empty() {
            return changed;
        }
        let mut plans: Vec<_> = self
            .rows
            .split_off(start)
            .into_iter()
            .zip(times)
            .map(|(row, at)| {
                let boundary = at
                    .and_then(|at| {
                        self.history_positions
                            .get(self.history_positions.partition_point(|p| p.at <= at))
                    })
                    .map_or(
                        Boundary {
                            row: start,
                            offset: None,
                        },
                        |p| p.boundary,
                    );
                (boundary, at, row)
            })
            .collect();
        plans.sort_by_key(|(boundary, at, _)| {
            (boundary.coordinate(), at.unwrap_or((i64::MAX, u32::MAX)))
        });
        // The common live case is an append: do no transcript work.
        if plans.iter().all(|(boundary, _, _)| boundary.row == start) {
            self.streams.remove("");
            // Several non-rendering source events can share the tail boundary.
            // Keep them between cards created before and after those events.
            if plans
                .first()
                .and_then(|(_, at, _)| *at)
                .zip(self.history_positions.last())
                .is_some_and(|(at, last)| at < last.at)
            {
                for position in &mut self.history_positions {
                    if position.boundary.row == start {
                        position.boundary.row += plans
                            .partition_point(|(_, at, _)| at.is_some_and(|at| at < position.at));
                    }
                }
            }
            let mut positions = Vec::new();
            for (_, at, row) in plans {
                let index = self.rows.len();
                if let Some(at) = at {
                    positions.push(HistoryPosition {
                        at,
                        boundary: Boundary {
                            row: index,
                            offset: None,
                        },
                    });
                }
                self.delegation_rows.insert(
                    row.roster_id
                        .as_deref()
                        .unwrap()
                        .strip_prefix("dlg:")
                        .unwrap()
                        .into(),
                    index,
                );
                self.rows.push(row);
            }
            self.merge_positions(positions);
            changed.extend(start..self.rows.len());
            changed.sort_unstable();
            changed.dedup();
            return changed;
        }

        let old = std::mem::take(&mut self.rows);
        let mut plans = plans.into_iter().peekable();
        let mut first = vec![0; start + 1];
        let mut last = vec![0; start + 1];
        let mut segments: Vec<Vec<(usize, usize)>> = vec![vec![]; start];
        let mut positions = Vec::new();
        let mut inserted = Vec::new();
        let mut thinking = HashMap::new();
        let mut slots = Vec::new();
        let mut ended_streams = HashSet::new();
        for (index, mut row) in old.into_iter().enumerate() {
            while plans
                .peek()
                .is_some_and(|(b, _, _)| b.row == index && b.offset.unwrap_or(0) == 0)
            {
                let (boundary, at, card) = plans.next().unwrap();
                self.insert_placed(
                    card,
                    boundary,
                    at,
                    &mut positions,
                    &mut inserted,
                    &mut slots,
                );
            }
            first[index] = self.rows.len();
            let raw = if row.kind == RowKind::Thinking {
                self.thinking.remove(&index)
            } else {
                None
            };
            if !plans
                .peek()
                .is_some_and(|(boundary, _, _)| boundary.row == index)
            {
                last[index] = self.rows.len();
                if let Some(raw) = raw {
                    thinking.insert(self.rows.len(), raw);
                }
                self.rows.push(row);
                continue;
            }
            let is_thinking = raw.is_some();
            let body = std::mem::take(&mut row.body);
            let text = raw.unwrap_or(body);
            let source_id = row.id;
            let mut offset = 0;
            while let Some(&(boundary, _, _)) = plans.peek() {
                if boundary.row != index {
                    break;
                }
                let cut = boundary.offset.unwrap_or(0);
                debug_assert!(cut >= offset && text.is_char_boundary(cut));
                if cut > offset {
                    let mut prefix = row.clone();
                    prefix.body = if is_thinking {
                        preformatted(&text[offset..cut])
                    } else {
                        text[offset..cut].into()
                    };
                    segments[index].push((offset, self.rows.len()));
                    if is_thinking {
                        thinking.insert(self.rows.len(), text[offset..cut].into());
                    }
                    if offset > 0 {
                        inserted.push(self.rows.len());
                        self.split_rows.push((prefix.id, source_id));
                    }
                    self.rows.push(prefix);
                    row.id = self.next_id;
                    self.next_id += 1;
                }
                let (boundary, at, card) = plans.next().unwrap();
                self.insert_placed(
                    card,
                    boundary,
                    at,
                    &mut positions,
                    &mut inserted,
                    &mut slots,
                );
                offset = cut;
            }
            if offset == text.len() {
                segments[index].push((offset, self.rows.len()));
                ended_streams.insert(index);
                last[index] = first[index];
                changed.push(index);
                continue;
            }
            row.body = if is_thinking {
                preformatted(&text[offset..])
            } else {
                text[offset..].into()
            };
            segments[index].push((offset, self.rows.len()));
            if is_thinking {
                thinking.insert(self.rows.len(), text[offset..].into());
            }
            last[index] = self.rows.len();
            if offset > 0 {
                inserted.push(self.rows.len());
                self.split_rows.push((row.id, source_id));
                changed.push(index);
            }
            self.rows.push(row);
        }
        for (boundary, at, card) in plans {
            self.insert_placed(
                card,
                boundary,
                at,
                &mut positions,
                &mut inserted,
                &mut slots,
            );
        }
        first[start] = self.rows.len();
        last[start] = self.rows.len();
        for position in &mut self.history_positions {
            let boundary = &mut position.boundary;
            let coordinate = boundary.coordinate();
            let begin = slots.partition_point(|slot| slot.boundary.coordinate() < coordinate);
            let end = slots.partition_point(|slot| slot.boundary.coordinate() <= coordinate);
            let same = &slots[begin..end];
            let later = same.partition_point(|slot| slot.at.is_some_and(|at| at < position.at));
            if let Some(slot) = same.get(later) {
                *boundary = Boundary {
                    row: slot.index,
                    offset: None,
                };
                continue;
            }
            if let Some(offset) = boundary.offset {
                let parts = &segments[boundary.row];
                let at = parts.partition_point(|(begin, _)| *begin <= offset);
                let (begin, row) = at
                    .checked_sub(1)
                    .map_or((0, first[boundary.row]), |at| parts[at]);
                boundary.row = row;
                boundary.offset = Some(offset - begin);
            } else {
                boundary.row = first[boundary.row];
            }
        }
        self.merge_positions(positions);
        for index in self
            .turn_row_start
            .values_mut()
            .chain(self.items.values_mut())
            .chain(self.requests.values_mut())
            .chain(self.prompts.values_mut())
        {
            *index = first[*index];
        }
        self.streams
            .retain(|_, (_, index)| !ended_streams.contains(index));
        for (_, index) in self.streams.values_mut() {
            *index = last[*index];
        }
        for turn in &mut self.completed_turns {
            turn.rows = first[turn.rows.start]..first[turn.rows.end];
        }
        self.prompt_at = self
            .prompt_at
            .drain()
            .map(|(index, at)| (first[index], at))
            .collect();
        self.link_note = self.link_note.map(|index| first[index]);
        self.thinking = thinking;
        self.delegation_rows.clear();
        for (index, row) in self.rows.iter_mut().enumerate() {
            if let Some(id) = row
                .roster_id
                .as_deref()
                .and_then(|id| id.strip_prefix("dlg:"))
            {
                self.delegation_rows.insert(id.into(), index);
            }
            if let Some(request) = &mut row.request {
                request.tool_row = request.tool_row.map(|index| first[index]);
                request.badge_row = request.badge_row.map(|index| first[index]);
            }
        }
        changed.retain(|index| *index < start);
        for index in &mut changed {
            *index = first[*index];
        }
        inserted.sort_unstable();
        inserted.dedup();
        for &index in &inserted {
            if let Some(previous) = self
                .insertions
                .last_mut()
                .filter(|previous| previous.index + previous.count == index)
            {
                previous.count += 1;
            } else {
                self.insertions.push(RowInsertion { index, count: 1 });
            }
        }
        changed.extend(inserted);
        changed.sort_unstable();
        changed.dedup();
        changed
    }

    fn insert_placed(
        &mut self,
        row: Row,
        boundary: Boundary,
        at: Option<SourceTime>,
        positions: &mut Vec<HistoryPosition>,
        inserted: &mut Vec<usize>,
        slots: &mut Vec<PlacedBoundary>,
    ) {
        let index = self.rows.len();
        slots.push(PlacedBoundary {
            boundary,
            at,
            index,
        });
        if let Some(at) = at {
            positions.push(HistoryPosition {
                at,
                boundary: Boundary {
                    row: index,
                    offset: None,
                },
            });
        }
        inserted.push(index);
        self.rows.push(row);
    }

    fn merge_positions(&mut self, mut positions: Vec<HistoryPosition>) {
        positions.sort_by_key(|p| p.at);
        if positions
            .first()
            .zip(self.history_positions.last())
            .is_none_or(|(first, last)| first.at >= last.at)
        {
            self.history_positions.extend(positions);
            return;
        }
        let mut positions = positions.into_iter().peekable();
        let mut merged = Vec::with_capacity(self.history_positions.len() + positions.len());
        for position in self.history_positions.drain(..) {
            while positions.peek().is_some_and(|p| p.at < position.at) {
                merged.push(positions.next().unwrap());
            }
            merged.push(position);
        }
        merged.extend(positions);
        self.history_positions = merged;
    }
}
