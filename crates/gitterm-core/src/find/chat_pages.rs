//! Bounded reads of local JSONL transcripts selected by the agent.
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    path::Path,
};

use serde::Serialize;
use serde_json::Value;

use super::{codex_message, ChatBackend, LineMeta};

const SCAN_BYTES: usize = 512 * 1024;
const MODEL_BYTES: usize = 32 * 1024;
const TEXT_BYTES: usize = 8 * 1024;

#[derive(Debug, Serialize)]
pub struct Message {
    role: &'static str,
    pub timestamp: Option<String>,
    text: String,
    text_truncated: bool,
}

#[derive(Debug, Serialize)]
pub struct Page {
    pub messages: Vec<Message>,
    pub next_cursor: Option<u64>,
    pub scan_capped: bool,
    pub oversized_line_skipped: bool,
}

impl Message {
    pub fn from_text(is_user: bool, mut text: String, timestamp: Option<String>) -> Self {
        let text_truncated = text.len() > TEXT_BYTES;
        text.truncate(text.floor_char_boundary(TEXT_BYTES.min(text.len())));
        Self {
            role: if is_user { "user" } else { "assistant" },
            timestamp: timestamp
                .filter(|stamp| chrono::DateTime::parse_from_rfc3339(stamp).is_ok()),
            text,
            text_truncated,
        }
    }
}

fn open_transcript(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A replaced transcript could be a FIFO. Open without waiting for a writer.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a regular transcript file",
        ));
    }
    Ok(file)
}

pub fn read_page(
    path: &Path,
    backend: ChatBackend,
    cursor: Option<u64>,
    size: usize,
) -> io::Result<Page> {
    read_jsonl_page(&mut open_transcript(path)?, cursor, size, |line| {
        message(line, backend)
    })
}

pub fn read_jsonl_page(
    file: &mut File,
    cursor: Option<u64>,
    size: usize,
    decode: impl Fn(&[u8]) -> Option<Message>,
) -> io::Result<Page> {
    let len = file.metadata()?.len();
    if cursor.is_some_and(|offset| offset == 0 || offset > len) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid or stale chat cursor",
        ));
    }
    page(file, cursor.unwrap_or(len), cursor.is_none(), size, decode)
}

fn page(
    file: &mut (impl Read + Seek),
    end: u64,
    from_eof: bool,
    size: usize,
    decode: impl Fn(&[u8]) -> Option<Message>,
) -> io::Result<Page> {
    let start = end.saturating_sub(SCAN_BYTES as u64);
    // Read one leading byte so a newline aligned exactly at the window is
    // recognized as a boundary, even across a multi-window record.
    let read_from = start.saturating_sub(1);
    file.seek(SeekFrom::Start(read_from))?;
    let mut bytes = vec![0; (end - read_from) as usize];
    file.read_exact(&mut bytes)?;
    let mut out = Page {
        messages: Vec::new(),
        next_cursor: (start > 0).then_some(start),
        scan_capped: start > 0,
        oversized_line_skipped: false,
    };
    let mut right = bytes.len();
    if !from_eof && bytes.last() != Some(&b'\n') {
        // The previous window ended inside a record too large to decode.
        right = bytes
            .iter()
            .rposition(|&byte| byte == b'\n')
            .map_or(0, |i| i + 1);
        out.oversized_line_skipped = true;
    }
    let left = if start == 0 {
        0
    } else if let Some(i) = bytes[..right].iter().position(|&byte| byte == b'\n') {
        let left = i + 1;
        let boundary = read_from + left as u64;
        if boundary == end {
            out.oversized_line_skipped = true;
            return Ok(out);
        }
        out.next_cursor = Some(boundary);
        left
    } else {
        out.oversized_line_skipped = true;
        return Ok(out);
    };

    while right > left {
        let line_end = right - usize::from(bytes[right - 1] == b'\n');
        let line_start = bytes[left..line_end]
            .iter()
            .rposition(|&byte| byte == b'\n')
            .map_or(left, |i| left + i + 1);
        right = line_start;
        if let Some(message) = decode(&bytes[line_start..line_end]) {
            out.messages.push(message);
            if out.messages.len() == size {
                let remaining = read_from + right as u64;
                out.next_cursor = (remaining > 0).then_some(remaining);
                out.scan_capped = false;
                break;
            }
        }
    }
    Ok(out)
}

fn message(line: &[u8], backend: ChatBackend) -> Option<Message> {
    let (is_user, text, timestamp) = match backend {
        ChatBackend::Claude => {
            let line: LineMeta = serde_json::from_slice(line).ok()?;
            if !line.is_real_message() {
                return None;
            }
            (
                line.kind.as_deref()? == "user",
                line.message_text()?,
                line.timestamp,
            )
        }
        ChatBackend::Codex => {
            let value: Value = serde_json::from_slice(line).ok()?;
            let (is_user, text) = codex_message(&value)?;
            let timestamp = value
                .get("timestamp")
                .and_then(Value::as_str)
                .map(str::to_owned);
            (is_user, text, timestamp)
        }
        ChatBackend::Pi => return None,
    };
    Some(Message::from_text(is_user, text, timestamp))
}

/// Recover a recent model from at most two small windows. A rollout may
/// contain no model near either end.
pub fn transcript_model(path: &Path, backend: ChatBackend) -> io::Result<Option<String>> {
    let mut file = open_transcript(path)?;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(MODEL_BYTES as u64);
    let mut bytes = vec![0; (len - start) as usize];
    file.seek(SeekFrom::Start(start))?;
    file.read_exact(&mut bytes)?;
    let complete = if start == 0 {
        bytes.as_slice()
    } else {
        bytes
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(&[][..], |i| &bytes[i + 1..])
    };
    let model = complete
        .rsplit(|&byte| byte == b'\n')
        .find_map(|line| line_model(line, backend));
    if model.is_some() || start == 0 {
        return Ok(model);
    }
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut bytes)?;
    Ok(bytes
        .split_inclusive(|&byte| byte == b'\n')
        .filter(|line| line.ends_with(b"\n"))
        .filter_map(|line| line_model(line, backend))
        .next_back())
}

fn line_model(line: &[u8], backend: ChatBackend) -> Option<String> {
    let value: Value = serde_json::from_slice(line).ok()?;
    let model = match (backend, value.get("type")?.as_str()?) {
        (ChatBackend::Claude, "assistant") => value.get("message")?.get("model")?,
        (ChatBackend::Codex, "turn_context") => value.get("payload")?.get("model")?,
        _ => return None,
    }
    .as_str()?;
    (!model.is_empty() && model != "<synthetic>").then(|| model.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};

    fn page(
        file: &mut (impl Read + Seek),
        backend: ChatBackend,
        end: u64,
        from_eof: bool,
        size: usize,
    ) -> io::Result<Page> {
        super::page(file, end, from_eof, size, |line| message(line, backend))
    }
    const CLAUDE_USER: &str = r#"{"type":"user","timestamp":"2026-01-01T00:00:00Z","message":{"content":"Fixture question"}}"#;
    const CLAUDE_ASSISTANT: &str = r#"{"type":"assistant","timestamp":"2026-01-01T00:01:00Z","message":{"model":"fixture-claude","content":[{"type":"text","text":"Fixture answer"},{"type":"tool_use","input":{"text":"Tool input"}}]}}"#;

    #[test]
    fn claude_pages_return_only_visible_messages_newest_first() {
        let tool_result = r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"Tool output"}]}}"#;
        let sidechain =
            r#"{"type":"assistant","isSidechain":true,"message":{"content":"Sidechain"}}"#;
        let text = [CLAUDE_USER, CLAUDE_ASSISTANT, tool_result, sidechain, ""].join("\n");
        let mut file = Cursor::new(text.as_bytes());
        let newest = page(&mut file, ChatBackend::Claude, text.len() as u64, true, 1).unwrap();
        assert_eq!(newest.messages[0].role, "assistant");
        assert_eq!(newest.messages[0].text, "Fixture answer");
        assert_eq!(
            newest.messages[0].timestamp.as_deref(),
            Some("2026-01-01T00:01:00Z")
        );
        let older = page(
            &mut file,
            ChatBackend::Claude,
            newest.next_cursor.unwrap(),
            false,
            1,
        )
        .unwrap();
        assert_eq!(older.messages[0].role, "user");
        assert_eq!(older.messages[0].text, "Fixture question");
        assert_eq!(older.next_cursor, None);
    }

    #[test]
    fn codex_pages_and_model_use_the_rollout_shapes() {
        let path = tempfile::NamedTempFile::new().unwrap();
        let entries = [
            r#"{"type":"turn_context","payload":{"model":"fixture-codex"}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Fixture question"}]}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"Developer setup"}]}}"#,
            r#"{"type":"response_item","payload":{"type":"function_call_output","output":"Tool output"}}"#,
            r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Fixture answer"}]}}"#,
            "",
        ];
        std::fs::write(path.path(), entries.join("\n")).unwrap();
        assert_eq!(
            transcript_model(path.path(), ChatBackend::Codex)
                .unwrap()
                .as_deref(),
            Some("fixture-codex")
        );
        let page = read_page(path.path(), ChatBackend::Codex, None, 20).unwrap();
        assert_eq!(
            page.messages
                .iter()
                .map(|message| message.text.as_str())
                .collect::<Vec<_>>(),
            ["Fixture answer", "Fixture question"]
        );
        assert!(read_page(path.path(), ChatBackend::Codex, Some(u64::MAX), 20).is_err());
    }

    #[test]
    fn pages_advance_past_a_record_larger_than_the_scan_window() {
        let text = format!("{CLAUDE_USER}\n{}\n", "x".repeat(2 * SCAN_BYTES));
        let mut file = Cursor::new(text.as_bytes());
        let mut end = text.len() as u64;
        for first in [true, false] {
            let skipped = page(&mut file, ChatBackend::Claude, end, first, 20).unwrap();
            assert!(skipped.messages.is_empty());
            assert!(skipped.scan_capped);
            assert!(skipped.oversized_line_skipped);
            let next = skipped.next_cursor.unwrap();
            assert!(next < end);
            end = next;
        }
        let older = page(&mut file, ChatBackend::Claude, end, false, 20).unwrap();
        assert_eq!(older.messages[0].text, "Fixture question");
        assert!(older.oversized_line_skipped);
        assert_eq!(older.next_cursor, None);
    }

    #[test]
    fn keeps_the_message_before_an_oversized_record_when_its_tail_straddles_a_window() {
        let large = "x".repeat(2 * SCAN_BYTES - CLAUDE_USER.len() / 2);
        let text = format!("{CLAUDE_USER}\n{large}\n");
        let mut file = Cursor::new(text.as_bytes());
        let first = page(&mut file, ChatBackend::Claude, text.len() as u64, true, 20).unwrap();
        let second = page(
            &mut file,
            ChatBackend::Claude,
            first.next_cursor.unwrap(),
            false,
            20,
        )
        .unwrap();
        assert!(second.oversized_line_skipped);
        assert_eq!(second.next_cursor, Some(CLAUDE_USER.len() as u64 + 1));
        let third = page(
            &mut file,
            ChatBackend::Claude,
            second.next_cursor.unwrap(),
            false,
            20,
        )
        .unwrap();
        assert_eq!(third.messages[0].text, "Fixture question");
        assert_eq!(third.next_cursor, None);
    }

    #[test]
    fn page_reads_only_one_window_of_a_large_transcript() {
        struct CountRead(File, usize);
        impl Read for CountRead {
            fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
                let read = self.0.read(bytes)?;
                self.1 += read;
                Ok(read)
            }
        }
        impl Seek for CountRead {
            fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
                self.0.seek(position)
            }
        }
        let mut file = tempfile::tempfile().unwrap();
        file.seek(SeekFrom::Start(512 * 1024 * 1024)).unwrap();
        writeln!(file, "\n{CLAUDE_USER}\n{CLAUDE_ASSISTANT}").unwrap();
        let end = file.metadata().unwrap().len();
        let mut counted = CountRead(file, 0);
        let newest = page(&mut counted, ChatBackend::Claude, end, true, 2).unwrap();
        assert_eq!(newest.messages.len(), 2);
        assert_eq!(newest.messages[0].text, "Fixture answer");
        assert_eq!(counted.1, SCAN_BYTES + 1);
        let next = newest.next_cursor.unwrap();
        let older = page(&mut counted, ChatBackend::Claude, next, false, 2).unwrap();
        assert!(older.scan_capped);
        assert!(older.next_cursor.unwrap() < next);
        assert_eq!(counted.1, 2 * (SCAN_BYTES + 1));
    }
}
