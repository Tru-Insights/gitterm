use crate::{
    attention_notifications::strip_title_status_glyphs,
    chat::types::{HarnessEvent, ItemKind},
};

use super::TaskProgress;

pub fn line(raw: &str) -> Option<String> {
    let text = raw.lines().find(|line| !line.trim().is_empty())?.trim();
    Some(match text.char_indices().nth(120) {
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

pub fn observe_chat(progress: &mut TaskProgress, event: &HarnessEvent) -> bool {
    let mut line_changed = false;
    let phase = match event {
        HarnessEvent::ItemStarted {
            kind: ItemKind::ToolCall { name, .. },
            ..
        } => {
            let phase = format!("Running {name}");
            if progress.phase.as_ref() == Some(&phase) {
                return false;
            }
            progress.phase = Some(phase);
            return true;
        }
        HarnessEvent::ThinkingDelta(_) => "Thinking",
        HarnessEvent::TextDelta(text) => {
            let Some(line) = line(text) else { return false };
            line_changed = progress.last_update_line.as_ref() != Some(&line);
            if line_changed {
                progress.last_update_line = Some(line);
            }
            "Responding"
        }
        HarnessEvent::RuntimeRequest { .. } => "Waiting for approval",
        _ => return false,
    };
    if progress.phase.as_deref() != Some(phase) {
        progress.phase = Some(phase.into());
        return true;
    }
    line_changed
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
    fn file_counts_include_untracked_and_saturate() {
        assert_eq!(counts([1, 2, 3]), (5, 1));
        assert_eq!(counts([usize::MAX, usize::MAX, 1]), (u32::MAX, u32::MAX));
    }
}
