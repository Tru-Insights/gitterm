//! Recording metadata is untrusted transcript input; paths never cross this boundary.
use serde::Deserialize;
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RecordingRef {
    pub id: String,
    pub label: String,
    pub duration_ms: u64,
}
pub fn valid_id(id: &str) -> bool {
    id.len() == 16
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
pub fn from_tool(name: &str, output: &str, is_error: bool) -> Option<RecordingRef> {
    if is_error || !name.ends_with("browser_record_stop") {
        return None;
    }
    #[derive(Deserialize)]
    struct Result {
        recording: RecordingRef,
    }
    let result: Result = serde_json::from_str(output).ok()?;
    valid_id(&result.recording.id).then_some(result.recording)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strict_recording_contract_ignores_transcript_path() {
        let output = r#"{"recording":{"id":"0123456789abcdef","label":"Demo","duration_ms":1200,"path":"/etc/passwd"}}"#;
        assert_eq!(
            from_tool("mcp__gitterm_browser__browser_record_stop", output, false)
                .unwrap()
                .label,
            "Demo"
        );
        assert!(from_tool("browser_record_stop", output, false).is_some());
        assert!(from_tool("mcp__gitterm_browser.browser_record_stop", output, false).is_some());
        for name in ["Bash", "browser_record_start", "browser_record_stop_extra"] {
            assert!(from_tool(name, output, false).is_none());
        }
        assert!(from_tool("browser_record_stop", output, true).is_none());
        for id in [
            "../etc/passwd",
            "0123456789ABCDEF",
            "0123456789abcdef0",
            "",
            "0123456789abcde/",
        ] {
            assert!(!valid_id(id));
            assert!(from_tool(
                "browser_record_stop",
                &output.replace("0123456789abcdef", id),
                false
            )
            .is_none());
        }
    }
}
