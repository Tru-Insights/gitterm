//! URL candidates from the existing PTY parser's printable output.
//!
//! A completed logical line can be discarded as soon as it has been tested.
//! The first match therefore needs at most one of the last 200 lines, and a
//! single long line still cannot retain more than 64 KiB of text.
use alacritty_terminal::vte::ansi::LineClearMode;
use std::collections::VecDeque;

const MAX_BYTES: usize = 64 * 1024;
const URL_PREFIXES: [&str; 2] = ["http://", "https://localhost"];
const PORT_PREFIXES: [&str; 3] = ["listening on :", "port ", "on port "];

#[derive(Default)]
pub(super) struct Scanner {
    text: VecDeque<char>,
    bytes: usize,
    start: usize,
    column: usize,
    possible: bool,
    dirty: bool,
    delimited: bool,
    found: Option<String>,
}

fn url_end(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']')
}

impl Scanner {
    fn url(&self, settled: bool) -> Option<String> {
        if !self.possible {
            return None;
        }
        let text: String = self.text.iter().collect();
        for prefix in URL_PREFIXES {
            if let Some(start) = text.find(prefix) {
                let url = &text[start..];
                return url
                    .find(url_end)
                    .or_else(|| settled.then_some(url.len()))
                    .map(|end| url[..end].to_owned());
            }
        }
        let lower = text.to_ascii_lowercase();
        for pattern in PORT_PREFIXES {
            if let Some(pos) = lower.find(pattern) {
                let rest = &text[pos + pattern.len()..];
                let end = rest
                    .find(|c: char| !c.is_ascii_digit())
                    .or_else(|| settled.then_some(rest.len()));
                if let Some(port) = end.and_then(|end| rest[..end].parse::<u16>().ok()) {
                    if port > 0 {
                        return Some(format!("http://localhost:{port}"));
                    }
                }
            }
        }
        None
    }

    pub(super) fn take_delimited(&mut self) -> Option<String> {
        let delimited = std::mem::take(&mut self.delimited);
        self.found
            .take()
            .or_else(|| delimited.then(|| self.url(false)).flatten())
    }

    pub(super) fn needs_settle(&mut self) -> bool {
        std::mem::take(&mut self.dirty) && self.possible
    }

    pub(super) fn settle(&mut self) -> Option<String> {
        self.found.take().or_else(|| self.url(true))
    }

    pub(super) fn write(&mut self, c: char) {
        if self.found.is_some() {
            return;
        }
        if self.column < self.start {
            self.column += 1;
            return;
        }
        self.dirty = true;
        let offset = self.column - self.start;
        if let Some(old) = self.text.get_mut(offset) {
            self.bytes -= old.len_utf8();
            *old = c;
            // A cursor overwrite can complete a prefix anywhere in the line.
            self.possible = true;
        } else {
            let gap = offset - self.text.len();
            if gap >= MAX_BYTES {
                self.text.clear();
                self.start = self.column;
                self.bytes = 0;
                self.possible = false;
            } else {
                self.text.extend(std::iter::repeat_n(' ', gap));
                self.bytes += gap;
            }
            self.text.push_back(c);
            // Only a suffix ending at the new character can start a candidate.
            if !self.possible && matches!(c.to_ascii_lowercase(), '/' | 't' | ':' | ' ') {
                self.possible = URL_PREFIXES.into_iter().chain(PORT_PREFIXES).any(|prefix| {
                    self.text.len() >= prefix.len()
                        && self
                            .text
                            .iter()
                            .rev()
                            .zip(prefix.bytes().rev())
                            .all(|(ch, byte)| ch.to_ascii_lowercase() == char::from(byte))
                });
            }
        }
        self.delimited |= self.possible && url_end(c);
        self.column += 1;
        self.bytes += c.len_utf8();
        while self.bytes > MAX_BYTES {
            self.bytes -= self.text.pop_front().expect("nonempty run line").len_utf8();
            self.start += 1;
        }
    }

    pub(super) fn finish_line(&mut self) {
        let found = self.settle();
        self.text.clear();
        *self = Self {
            text: std::mem::take(&mut self.text),
            found,
            ..Default::default()
        };
    }

    pub(super) fn set_column(&mut self, column: usize) {
        self.column = column;
    }

    pub(super) fn forward(&mut self, count: usize) {
        self.column = self.column.saturating_add(count);
    }

    pub(super) fn backward(&mut self, count: usize) {
        self.column = self.column.saturating_sub(count);
    }

    pub(super) fn tab(&mut self, count: u16) {
        self.column = (self.column / 8 + usize::from(count)).saturating_mul(8);
    }

    pub(super) fn clear_line(&mut self, mode: LineClearMode) {
        match mode {
            LineClearMode::Right => {
                let keep = self.column.saturating_sub(self.start);
                self.bytes -= self
                    .text
                    .drain(keep.min(self.text.len())..)
                    .map(char::len_utf8)
                    .sum::<usize>();
            }
            LineClearMode::Left => {
                let count = self.column.saturating_add(1).saturating_sub(self.start);
                for ch in self.text.iter_mut().take(count) {
                    self.bytes -= ch.len_utf8() - 1;
                    *ch = ' ';
                }
            }
            LineClearMode::All => {
                self.text.clear();
                self.bytes = 0;
                self.start = 0;
                self.possible = false;
                self.delimited = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_url_scanner_preserves_port_and_prefix_precedence_with_bounded_text() {
        let mut scanner = Scanner::default();
        for ch in "https://localhost:3000 http://localhost:4567)".chars() {
            scanner.write(ch);
        }
        assert_eq!(
            scanner.take_delimited().as_deref(),
            Some("http://localhost:4567")
        );
        scanner.finish_line();
        assert_eq!(
            scanner.take_delimited().as_deref(),
            Some("http://localhost:4567")
        );

        for ch in "listening on :4000".chars() {
            scanner.write(ch);
        }
        assert_eq!(scanner.take_delimited(), None);
        assert_eq!(scanner.settle().as_deref(), Some("http://localhost:4000"));
        scanner.finish_line();
        assert!(scanner.take_delimited().is_some());

        for ch in "http://".chars().chain(std::iter::repeat_n('x', MAX_BYTES)) {
            scanner.write(ch);
        }
        assert_eq!(scanner.bytes, MAX_BYTES);
        assert_eq!(scanner.settle(), None);
        scanner.finish_line();
        for ch in "port 0".chars() {
            scanner.write(ch);
        }
        assert_eq!(scanner.settle(), None);
    }
}
