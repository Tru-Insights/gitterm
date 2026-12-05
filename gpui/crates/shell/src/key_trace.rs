//! Diagnostic for TRU-274 issue TB: in a long-running GPUI, letter keys
//! stopped reaching every text box (chat, find, terminals) while Cmd chords,
//! Backspace and dictation still worked, and only a restart cleared it.
//! Logs the key's class and modifiers at the window root, never the
//! character typed, so the next occurrence shows where keys are lost.
//! shortcut: stderr only and rate limited; remove once TB is fixed.
use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};

thread_local! {
    static LAST: RefCell<HashMap<&'static str, Instant>> = RefCell::new(HashMap::new());
}

/// The key's class and modifiers; a printable key never names its character.
pub(crate) fn describe(keystroke: &gpui::Keystroke) -> (String, bool) {
    let m = &keystroke.modifiers;
    let kind = match keystroke.key_char.as_deref() {
        _ if keystroke.key == "space" => "space".to_string(),
        Some(c) if c.chars().all(char::is_alphabetic) => "letter".to_string(),
        Some(c) if c.chars().all(|c| c.is_ascii_digit()) => "digit".to_string(),
        Some(_) => "symbol".to_string(),
        // Non-printing keys (backspace, enter, arrows) are not typed text.
        None if keystroke.key.chars().count() > 1 => keystroke.key.clone(),
        None => "letter".to_string(),
    };
    let mods: Vec<&str> = [
        (m.control, "ctrl"),
        (m.alt, "alt"),
        (m.shift, "shift"),
        (m.platform, "cmd"),
        (m.function, "fn"),
    ]
    .into_iter()
    .filter_map(|(on, name)| on.then_some(name))
    .collect();
    let printable = matches!(kind.as_str(), "space" | "letter" | "digit" | "symbol");
    // A printable key carrying ctrl/alt/fn is what TB looks like.
    let suspicious = printable && (m.control || m.alt || m.function);
    let mods = if mods.is_empty() {
        "none".to_string()
    } else {
        mods.join("+")
    };
    (format!("kind={kind} mods={mods}"), suspicious)
}

pub(crate) fn trace(phase: &'static str, keystroke: &gpui::Keystroke, focus: &str, note: &str) {
    let (described, suspicious) = describe(keystroke);
    let every = if suspicious {
        Duration::from_secs(1)
    } else {
        Duration::from_secs(10)
    };
    let now = Instant::now();
    let due = LAST.with(|last| {
        let mut last = last.borrow_mut();
        let due = last
            .get(phase)
            .is_none_or(|at| now.duration_since(*at) >= every);
        if due {
            last.insert(phase, now);
        }
        due
    });
    if due {
        eprintln!(
            "[keys] {phase} {described} focus={focus}{}{note}",
            if note.is_empty() { "" } else { " " }
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_are_classed_without_their_character_and_ctrl_letters_are_suspicious() {
        let plain = gpui::Keystroke::parse("q").unwrap();
        let (text, suspicious) = describe(&plain);
        assert_eq!(text, "kind=letter mods=none");
        assert!(!suspicious);
        let ctrl = gpui::Keystroke::parse("ctrl-q").unwrap();
        let (text, suspicious) = describe(&ctrl);
        assert_eq!(text, "kind=letter mods=ctrl");
        assert!(suspicious);
        let (text, _) = describe(&gpui::Keystroke::parse("ctrl-space").unwrap());
        assert_eq!(text, "kind=space mods=ctrl");
        let (text, suspicious) = describe(&gpui::Keystroke::parse("backspace").unwrap());
        assert_eq!(text, "kind=backspace mods=none");
        assert!(!suspicious);
    }
}
