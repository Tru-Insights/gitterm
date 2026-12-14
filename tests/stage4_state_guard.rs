//! TRU-150 Stage 4 guard (handoffs D and P): the GPUI app has no write path
//! of its own for the settings, presentation and launch files the agent
//! now holds. A source scan of the GPUI shell's production code, so a
//! writer that comes back fails here before it ships.

use std::path::{Path, PathBuf};

/// Writers the cutover deleted, and the store calls that would reach the
/// desktop settings writer again.
const FORBIDDEN: [(&str, &str); 9] = [
    ("remember_live_source", "the live-source.json writer (I9)"),
    (
        "hold_source(",
        "the desktop .task-host.lock taken by the app (finding 4)",
    ),
    ("save_focus(", "the overview-focus.json writer (F1)"),
    ("queue_focus(", "the overview-focus.json queue (F1)"),
    ("flush_focus(", "the overview-focus.json flush (F1)"),
    (
        ".edit_settings(",
        "the desktop store settings writer (S1-S5, S17)",
    ),
    (".save_settings()", "the desktop store settings writer (S2)"),
    ("remote-workspace-views.json", "the device views file (I7)"),
    (
        "SaveCommand::Replace",
        "the GPUI-root disk writer (try-list path 18)",
    ),
];

fn shell_sources() -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                if !name.ends_with("tests") {
                    walk(&path, out);
                }
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                let test_file = name.ends_with("tests.rs")
                    || name.ends_with("_test.rs")
                    || matches!(name.as_str(), "test_app.rs" | "agent_fixture.rs");
                if !test_file {
                    out.push(path);
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("gpui/crates/shell/src"),
        &mut out,
    );
    assert!(out.len() > 50, "found only {} shell sources", out.len());
    out
}

/// The file without its inline `#[cfg(test)] mod … { … }` blocks (module
/// declarations such as `mod foo_tests;` are separate files, skipped by
/// name). Braces inside string and char literals are not counted.
fn production(text: &str) -> String {
    const MARK: &str = "#[cfg(test)]\n";
    let mut out = String::new();
    let mut rest = text;
    while let Some(found) = rest.find(MARK) {
        let after = &rest[found + MARK.len()..];
        let line = after.trim_start().lines().next().unwrap_or_default();
        let is_mod = (line.starts_with("mod ") || line.starts_with("pub(crate) mod "))
            && line.ends_with('{');
        if !is_mod {
            out.push_str(&rest[..found + MARK.len()]);
            rest = after;
            continue;
        }
        out.push_str(&rest[..found]);
        let open = after.find('{').unwrap();
        let close = matching_brace(&after[open..])
            .unwrap_or_else(|| panic!("unbalanced test module: {line}"));
        // Keep the line count so reported line numbers stay right.
        out.extend(std::iter::repeat_n(
            '\n',
            rest[found..found + MARK.len() + open + close + 1]
                .matches('\n')
                .count(),
        ));
        rest = &after[open + close + 1..];
    }
    out.push_str(rest);
    out
}

/// Offset of the `}` closing the `{` at the start of `code`.
fn matching_brace(code: &str) -> Option<usize> {
    let bytes = code.as_bytes();
    let (mut depth, mut at) = (0usize, 0usize);
    while at < bytes.len() {
        let ident = |i: usize| bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_';
        let raw_start = bytes[at] == b'r'
            && (at == 0 || !ident(at - 1) || (bytes[at - 1] == b'b' && (at < 2 || !ident(at - 2))));
        if raw_start {
            let hashes = bytes[at + 1..].iter().take_while(|&&b| b == b'#').count();
            if bytes.get(at + 1 + hashes) == Some(&b'"') {
                let end = format!("\"{}", "#".repeat(hashes));
                at += 2 + hashes;
                at += code[at..].find(&end)? + end.len();
                continue;
            }
        }
        match bytes[at] {
            b'"' => {
                at += 1;
                while at < bytes.len() && bytes[at] != b'"' {
                    at += if bytes[at] == b'\\' { 2 } else { 1 };
                }
            }
            b'\'' if at + 2 < bytes.len() && bytes[at + 2] == b'\'' => at += 2,
            b'\'' if at + 3 < bytes.len() && bytes[at + 1] == b'\\' && bytes[at + 3] == b'\'' => {
                at += 3
            }
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(at);
                }
            }
            _ => {}
        }
        at += 1;
    }
    None
}

#[test]
fn gpui_has_no_pre_cutover_writers() {
    let mut found = Vec::new();
    for path in shell_sources() {
        let text = std::fs::read_to_string(&path).unwrap();
        let code = production(&text);
        for (token, what) in FORBIDDEN {
            for (number, line) in code.lines().enumerate() {
                if line.contains(token) && !line.trim_start().starts_with("//") {
                    found.push(format!("{}:{}: {what}", path.display(), number + 1));
                }
            }
        }
    }
    assert!(
        found.is_empty(),
        "pre-cutover writers:\n{}",
        found.join("\n")
    );
}

/// Live's desktop store is always built on the device's shard: selection,
/// folds and remote views never fall back to the catalog or the views file.
#[test]
fn live_desktop_store_always_has_the_device_shard() {
    let mut calls = 0;
    for path in shell_sources() {
        let text = std::fs::read_to_string(&path).unwrap();
        let code = production(&text);
        for (at, _) in code.match_indices("with_workspace_catalog(") {
            calls += 1;
            let call = &code[at..(at + 600).min(code.len())];
            assert!(
                call.contains("DeviceShard"),
                "{}: Live desktop store without the device shard",
                path.display()
            );
        }
    }
    assert_eq!(calls, 1, "one Live desktop store construction");
}

/// The cutover is on: this build names handoffs D and P.
#[test]
fn client_names_d_and_p() {
    use gitterm_core::stage4;
    assert_eq!(
        stage4::CLIENT_STORES,
        [
            stage4::HANDOFF_DESKTOP_SETTINGS,
            stage4::HANDOFF_PRESENTATION
        ]
    );
}
