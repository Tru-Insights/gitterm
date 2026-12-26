use std::collections::HashSet;

use crate::{
    attention_notifications::strip_title_status_glyphs,
    chat::types::{HarnessEvent, ItemKind},
};

use super::TaskProgress;

const LINE_LIMIT: usize = 120;

pub fn line(raw: &str) -> Option<String> {
    let text = raw.lines().find(|line| !line.trim().is_empty())?.trim();
    Some(match text.char_indices().nth(LINE_LIMIT) {
        Some((end, _)) => format!("{}…", text[..end].trim_end()),
        None => text.into(),
    })
}

pub fn terminal_line(title: &str) -> Option<String> {
    let text = strip_title_status_glyphs(title);
    if text.starts_with('/') || text.starts_with('~') {
        return None;
    }
    line(text)
}

#[derive(Default)]
pub struct ChatProgress {
    first_line: FirstLine,
    requests: HashSet<String>,
}

impl ChatProgress {
    pub fn observe(&mut self, progress: &mut TaskProgress, event: &HarnessEvent) -> bool {
        let mut line_changed = false;
        let phase = match event {
            HarnessEvent::ItemStarted {
                kind: ItemKind::ToolCall { name, .. },
                ..
            } => {
                self.first_line.reset();
                if !self.requests.is_empty() {
                    return false;
                }
                let phase = format!("Running {name}");
                if progress.phase.as_ref() == Some(&phase) {
                    return false;
                }
                progress.phase = Some(phase);
                return true;
            }
            HarnessEvent::ThinkingDelta(_) => {
                self.first_line.reset();
                Some("Thinking")
            }
            HarnessEvent::TextDelta(text) => {
                line_changed = self.first_line.append(text, &mut progress.last_update_line);
                if self.first_line.text.is_empty() {
                    return false;
                }
                Some("Responding")
            }
            HarnessEvent::RuntimeRequest { request_id, .. } => {
                self.requests.insert(request_id.clone());
                Some("Waiting for approval")
            }
            HarnessEvent::RuntimeRequestResolved { request_id } => {
                if !self.requests.remove(request_id) || !self.requests.is_empty() {
                    return false;
                }
                None
            }
            HarnessEvent::TurnStarted { .. }
            | HarnessEvent::TurnCompleted { .. }
            | HarnessEvent::ProcessExited { .. }
            | HarnessEvent::ConversationReset { .. } => {
                self.first_line.reset();
                self.requests.clear();
                None
            }
            _ => return false,
        };
        let phase = if self.requests.is_empty() {
            phase
        } else {
            Some("Waiting for approval")
        };
        if progress.phase.as_deref() != phase {
            progress.phase = phase.map(str::to_owned);
            return true;
        }
        line_changed
    }
}

#[derive(Default)]
struct FirstLine {
    text: String,
    chars: usize,
    complete: bool,
}

impl FirstLine {
    fn reset(&mut self) {
        self.text.clear();
        self.chars = 0;
        self.complete = false;
    }

    fn append(&mut self, text: &str, line: &mut Option<String>) -> bool {
        if self.complete {
            return false;
        }
        for ch in text.chars() {
            if ch == '\n' && !self.text.is_empty() {
                self.complete = true;
                break;
            }
            if self.text.is_empty() && ch.is_whitespace() {
                continue;
            }
            if self.chars < LINE_LIMIT {
                self.text.push(ch);
                self.chars += 1;
            } else if !ch.is_whitespace() {
                self.text.truncate(self.text.trim_end().len());
                self.text.push('…');
                self.complete = true;
                break;
            }
        }
        let visible = self.text.trim_end();
        if visible.is_empty() || line.as_deref() == Some(visible) {
            return false;
        }
        *line = Some(visible.to_owned());
        true
    }
}

pub fn counts([staged, unstaged, untracked]: [usize; 3]) -> (u32, u32) {
    (
        u32::try_from(unstaged.saturating_add(untracked)).unwrap_or(u32::MAX),
        u32::try_from(staged).unwrap_or(u32::MAX),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_lines_skip_blank_lines_and_cap_visible_characters() {
        let title = "界".repeat(120);
        assert_eq!(
            line(&format!("\n\t{title}x\nignored")),
            Some(format!("{title}…"))
        );
        assert_eq!(terminal_line("✳ ~/fixture"), None);
        assert_eq!(
            terminal_line("✳  Fixture task"),
            Some("Fixture task".into())
        );
    }

    #[test]
    fn streamed_progress_caps_the_first_nonblank_line_across_chunks() {
        let mut capture = ChatProgress::default();
        let mut progress = TaskProgress::default();
        let start = "界".repeat(LINE_LIMIT - 1);
        for chunk in [" \n", " \n ", &start, "字", " ", "語", "\nlater"] {
            capture.observe(&mut progress, &HarnessEvent::TextDelta(chunk.into()));
        }
        assert_eq!(progress.last_update_line, Some(format!("{start}字…")));
        assert!(capture.first_line.text.len() <= LINE_LIMIT * 4 + '…'.len_utf8());
    }

    #[test]
    fn file_counts_include_untracked_and_saturate() {
        assert_eq!(counts([1, 2, 3]), (5, 1));
        assert_eq!(counts([usize::MAX, usize::MAX, 1]), (u32::MAX, u32::MAX));
    }
}
