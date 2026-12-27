//! TRU-150 Stage 4 guard (handoffs D, P, N, K and V): the GPUI app has no write path
//! of its own for the settings, presentation and launch files the agent
//! now holds. A source scan of the production code of every GPUI crate and
//! the GPUI binary, so a writer that comes back fails here before it ships.
//! Comments are not code: they are blanked before any check.

use std::path::{Path, PathBuf};

/// Writers the cutover deleted, and the store calls that would reach the
/// desktop settings writer again (method and UFCS forms).
const FORBIDDEN: &[(&str, &str)] = &[
    ("shared_marks_writer", "the desktop review marks writer"),
    ("review-viewed.json", "the historical review marks file"),
    ("VIEWED_FILE", "the historical review marks filename"),
    ("ViewedMarks::save", "the historical review marks writer"),
    (".save_changes(", "the historical review marks writer"),
    ("work_background", "the desktop Work scheduler"),
    ("NotesWriter", "the desktop notes writer"),
    ("work_notes::run", "the desktop notes git runner"),
    ("issues::fetch_round", "the desktop Linear reader"),
    ("issues::save", "the desktop issue writer"),
    ("IssueTitlesFile::save", "the desktop issue writer"),
    ("IssueTitlesFile::load", "the desktop issue reader"),
    ("IssueTitlesFile::path_in", "the desktop issue file"),
    ("issue-titles.json", "the agent issue file"),
    ("remote-agents.json", "historical connections"),
    ("remotes.json", "historical SSH sessions"),
    ("tokens/", "historical connection credentials"),
    ("REMOTE_AGENTS_FILE", "historical connections"),
    ("remote::token", "the historical connection resolver"),
    ("resolve_token_ref", "the historical connection resolver"),
    ("save_remote_connect", "the historical connection writer"),
    ("save_remote_agents", "the historical connection writer"),
    (
        "write_remote_agent_token",
        "the historical connection credential writer",
    ),
    ("remember_live_source", "the live-source.json writer (I9)"),
    (
        "settings::save_to",
        "the historical settings writer (S2, S15)",
    ),
    (
        "save_desktop_to_keeping",
        "the historical settings writer (S2)",
    ),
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
    (
        "::edit_settings(",
        "the desktop store settings writer (S1-S5, S17)",
    ),
    (".save_settings()", "the desktop store settings writer (S2)"),
    (
        "DesktopStore::save_settings(",
        "the desktop store settings writer (S2)",
    ),
    (
        "DesktopStore::open(",
        "a file-mode desktop store on the desktop root",
    ),
    (
        "with_lock(",
        "a file-mode desktop store under the app's lock",
    ),
    ("remote-workspace-views.json", "the device views file (I7)"),
    (
        "SaveCommand::Replace",
        "the GPUI-root disk writer (try-list path 18)",
    ),
];

/// A function whose body holds one of these write calls and one of these
/// file names writes that file itself.
const WRITE_CALLS: &[&str] = &[
    "fs::write",
    "write_atomically",
    "replace_file_atomically",
    "replace_layout(",
    "File::create",
    "OpenOptions::new",
    "fs::rename",
    "fs::remove_file",
];
const AGENT_FILES: &[&str] = &[
    "settings.json",
    "profiles.json",
    "agent-guidelines.json",
    "workspaces.json",
    "local-workspaces.json",
    "layout-",
    "workspace-identities.json",
    "overview-focus.json",
    "live-activation.json",
    "host-settings.json",
    "host-settings.last-good.json",
    "connections.json",
    "stage4-floor.json",
    "stage4-receipt-",
    "stage4-presentation",
    "presentation-seed",
    "connection-credentials",
    "review-marks",
    "seed-claim.json",
    "catalog-tabs.json",
    "presentation-desktop.json",
    "recovery-focus.json",
    "presentation-outbox.json",
];

/// Production sources of the GPUI binary and every GPUI crate.
fn gpui_sources() -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if path.is_dir() {
                if !name.ends_with("tests") {
                    walk(&path, out);
                }
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let test_file = name.ends_with("tests.rs")
                    || name.ends_with("_test.rs")
                    || matches!(name.as_str(), "test_app.rs" | "agent_fixture.rs");
                if !test_file {
                    out.push(path);
                }
            }
        }
    }
    let gpui = Path::new(env!("CARGO_MANIFEST_DIR")).join("gpui");
    let mut out = Vec::new();
    walk(&gpui.join("src"), &mut out);
    let mut crates = 0;
    for entry in std::fs::read_dir(gpui.join("crates")).unwrap() {
        let src = entry.unwrap().path().join("src");
        if src.is_dir() {
            crates += 1;
            walk(&src, &mut out);
        }
    }
    assert!(crates >= 4, "found only {crates} GPUI crates");
    assert!(
        out.iter().any(|path| path.ends_with("gpui/src/main.rs")),
        "the GPUI binary is scanned"
    );
    assert!(out.len() > 100, "found only {} GPUI sources", out.len());
    out
}

/// If a string, raw string, char literal or comment starts at `at`: where
/// it ends (one past it), and whether it is a comment.
fn literal_or_comment(code: &str, at: usize) -> Option<(usize, bool)> {
    let bytes = code.as_bytes();
    let ident = |i: usize| bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_';
    match bytes[at] {
        b'/' if bytes.get(at + 1) == Some(&b'/') => Some((
            code[at..].find('\n').map_or(code.len(), |end| at + end),
            true,
        )),
        b'/' if bytes.get(at + 1) == Some(&b'*') => {
            // Block comments nest in Rust.
            let (mut depth, mut i) = (0usize, at);
            while i + 1 < bytes.len() {
                match (bytes[i], bytes[i + 1]) {
                    (b'/', b'*') => {
                        depth += 1;
                        i += 2;
                    }
                    (b'*', b'/') => {
                        depth -= 1;
                        i += 2;
                        if depth == 0 {
                            return Some((i, true));
                        }
                    }
                    _ => i += 1,
                }
            }
            Some((bytes.len(), true))
        }
        b'r' if at == 0
            || !ident(at - 1)
            || (bytes[at - 1] == b'b' && (at < 2 || !ident(at - 2))) =>
        {
            let hashes = bytes[at + 1..].iter().take_while(|&&b| b == b'#').count();
            if bytes.get(at + 1 + hashes) != Some(&b'"') {
                return None;
            }
            let end = format!("\"{}", "#".repeat(hashes));
            let start = at + 2 + hashes;
            Some((
                code[start..]
                    .find(&end)
                    .map_or(code.len(), |found| start + found + end.len()),
                false,
            ))
        }
        b'"' => {
            let mut i = at + 1;
            while i < bytes.len() && bytes[i] != b'"' {
                i += if bytes[i] == b'\\' { 2 } else { 1 };
            }
            Some(((i + 1).min(bytes.len()), false))
        }
        b'\'' if at + 2 < bytes.len() && bytes[at + 2] == b'\'' => Some((at + 3, false)),
        b'\'' if at + 3 < bytes.len() && bytes[at + 1] == b'\\' && bytes[at + 3] == b'\'' => {
            Some((at + 4, false))
        }
        _ => None,
    }
}

/// `text` with every comment blanked (newlines kept, so line numbers stay
/// right). Literals are kept: file names are checked inside them.
fn without_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < text.len() {
        if let Some((end, comment)) = literal_or_comment(text, at) {
            if comment {
                out.extend(
                    text[at..end]
                        .chars()
                        .map(|c| if c == '\n' { '\n' } else { ' ' }),
                );
            } else {
                out.push_str(&text[at..end]);
            }
            at = end;
            continue;
        }
        let c = text[at..].chars().next().unwrap();
        out.push(c);
        at += c.len_utf8();
    }
    out
}

/// Offset of the `close` matching the `open` at the start of `code`;
/// delimiters inside literals and comments are not counted.
fn matching(code: &str, open: u8, close: u8) -> Option<usize> {
    let bytes = code.as_bytes();
    let (mut depth, mut at) = (0usize, 0usize);
    while at < bytes.len() {
        if let Some((end, _)) = literal_or_comment(code, at) {
            at = end;
            continue;
        }
        if bytes[at] == open {
            depth += 1;
        } else if bytes[at] == close {
            depth -= 1;
            if depth == 0 {
                return Some(at);
            }
        }
        at += 1;
    }
    None
}

/// Offset of the body `{` (or the `;` of a bodiless item) at the start of
/// an item, outside parentheses and brackets.
fn item_end(code: &str) -> Option<(usize, u8)> {
    let bytes = code.as_bytes();
    let (mut depth, mut at) = (0usize, 0usize);
    while at < bytes.len() {
        if let Some((end, _)) = literal_or_comment(code, at) {
            at = end;
            continue;
        }
        match bytes[at] {
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth = depth.saturating_sub(1),
            b'{' | b';' if depth == 0 => return Some((at, bytes[at])),
            _ => {}
        }
        at += 1;
    }
    None
}

/// The production code of a file: comments blanked, and each
/// `#[cfg(test)]` module, function, impl or block blanked (newlines kept).
fn production(text: &str) -> String {
    const MARK: &str = "#[cfg(test)]";
    let code = without_comments(text);
    let mut out = String::new();
    let mut rest = code.as_str();
    while let Some(found) = rest.find(MARK) {
        let after = &rest[found + MARK.len()..];
        // Skip further attributes, then the visibility and qualifiers.
        let mut item = after.trim_start();
        while item.starts_with("#[") {
            match matching(&item[1..], b'[', b']') {
                Some(close) => item = item[close + 2..].trim_start(),
                None => break,
            }
        }
        let is_block = item.starts_with('{')
            || item
                .split_whitespace()
                .find(|word| {
                    !word.starts_with("pub") && !matches!(*word, "async" | "const" | "unsafe")
                })
                .is_some_and(|word| matches!(word, "mod" | "fn") || word.starts_with("impl"));
        let end = is_block
            .then(|| item_end(after))
            .flatten()
            .and_then(|(at, kind)| match kind {
                b'{' => matching(&after[at..], b'{', b'}').map(|close| at + close + 1),
                _ => Some(at + 1),
            });
        let Some(end) = end else {
            out.push_str(&rest[..found + MARK.len()]);
            rest = after;
            continue;
        };
        out.push_str(&rest[..found]);
        let blanked = &rest[found..found + MARK.len() + end];
        out.extend(std::iter::repeat_n('\n', blanked.matches('\n').count()));
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// Every function with a body in `code`: its name, first line and body.
fn functions(code: &str) -> Vec<(&str, usize, &str)> {
    let bytes = code.as_bytes();
    let mut found = Vec::new();
    for (at, _) in code.match_indices("fn ") {
        if at > 0 && (bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'_') {
            continue;
        }
        let name_start = at + 3;
        let name_len = code[name_start..]
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(0);
        if name_len == 0 {
            continue;
        }
        let Some((open, b'{')) = item_end(&code[at..]) else {
            continue;
        };
        let Some(close) = matching(&code[at + open..], b'{', b'}') else {
            continue;
        };
        found.push((
            &code[name_start..name_start + name_len],
            code[..at].matches('\n').count() + 1,
            &code[at + open..at + open + close + 1],
        ));
    }
    found
}

fn violations(path: &Path, code: &str) -> Vec<String> {
    let mut found = Vec::new();
    for &(token, what) in FORBIDDEN {
        for (number, line) in code.lines().enumerate() {
            if line.contains(token) {
                found.push(format!("{}:{}: {what}", path.display(), number + 1));
            }
        }
    }
    for (name, line, body) in functions(code) {
        if !WRITE_CALLS.iter().any(|call| body.contains(call)) {
            continue;
        }
        for file in AGENT_FILES {
            if body.match_indices(file).any(|(at, _)| {
                at == 0
                    || !matches!(
                        body.as_bytes()[at - 1],
                        b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_'
                    )
            }) {
                found.push(format!(
                    "{}:{line}: fn {name} writes {file}, which the agent holds",
                    path.display()
                ));
            }
        }
    }
    found
}

#[test]
fn gpui_has_no_pre_cutover_writers() {
    let mut found = Vec::new();
    for path in gpui_sources() {
        let text = std::fs::read_to_string(&path).unwrap();
        found.extend(violations(&path, &production(&text)));
    }
    assert!(
        found.is_empty(),
        "pre-cutover writers:\n{}",
        found.join("\n")
    );
}

/// The scan itself: each rule fires on a probe, in production code only,
/// and never on a comment.
#[test]
fn the_scan_catches_every_form_and_skips_comments_and_tests() {
    let path = Path::new("probe.rs");
    let caught = |text: &str| violations(path, &production(text));
    for probe in [
        "fn a(s: &S) { s.edit_settings(|_| {}); }",
        "fn a(marks: ViewedMarks, p: &Path) { ViewedMarks::save(&marks, p); }",
        "fn a(marks: ViewedMarks, p: &Path) { marks.save_changes(&marks, p); }",
        "fn a(p: &Path) { let _ = p.join(\"review-viewed.json\"); }",
        "fn a(p: &Path) { let _ = p.join(VIEWED_FILE); }",

        "use gitterm_core::remote::token;",
        "fn a() { save_remote_connect(draft); }",
        "fn a() { let _path = \"tokens/mini.token\"; }",

        "fn a(s: &S) { DesktopStore::edit_settings(s, |_| {}); }",
        "fn a(s: &S) { gitterm_core::desktop_store::DesktopStore::save_settings(s); }",
        "fn a(r: &Path) { let _ = DesktopStore::open(r); }",
        "fn a(r: &Path) { let _ = DesktopStore::with_lock(lock, r); }",
        "fn a(r: &Path) { std::fs::write(r.join(\"settings.json\"), b\"{}\").unwrap(); }",
        "fn a(r: &Path, k: &str) {\n    let p = r.join(format!(\"layout-{k}.json\"));\n    write_atomically(&p, b\"{}\");\n}",
        "fn a(r: &Path) { std::fs::File::create(r.join(\"overview-focus.json\")).unwrap(); }",
        "fn a(r: &Path) { gitterm_core::settings::save_to(r, &cfg).unwrap(); }",
        "fn a(r: &Path) { std::fs::rename(tmp, r.join(\"live-activation.json\")).unwrap(); }",
        "fn a(r: &Path) { OpenOptions::new().write(true).open(r.join(\"host-settings.json\")); }",
        "fn remember_first_live_source(p: &Path) { write_atomically(p, b\"settings.json\"); }",
    ] {
        assert_eq!(caught(probe).len(), 1, "{probe}");
    }
    for clean in [
        "// s.edit_settings(|_| {});\nfn a() {}",
        "/* DesktopStore::open(r) { */ fn a() {}",
        "fn read(r: &Path) { std::fs::read(r.join(\"settings.json\")); }",
        "#[cfg(test)]\nmod tests {\n    fn a(s: &S) { s.edit_settings(|_| {}); }\n}",
        "#[cfg(test)]\npub(crate) fn reopened(r: &Path) {\n    std::fs::write(r.join(\"layout-1.json\"), b\"\").unwrap();\n}",
        "fn a(r: &Path) {\n    let path = r.join(\"workspace-identities.json\");\n    #[cfg(test)]\n    { write_atomically(&path, b\"{}\"); }\n}",
        "#[cfg(test)]\n#[allow(dead_code, unused)]\nimpl S {\n    fn a(s: &S) { s.edit_settings(|_| {}); }\n}",
        // A brace in a comment does not end the test module early.
        "#[cfg(test)]\nmod tests {\n    // }\n    fn a(s: &S) { s.edit_settings(|_| {}); }\n}",
    ] {
        assert!(caught(clean).is_empty(), "{clean}: {:?}", caught(clean));
    }
    // A cfg(test) field or variant blanks nothing after it.
    assert_eq!(
        caught("enum T {\n    #[cfg(test)]\n    Fake(u8),\n}\nfn a(s: &S) { s.edit_settings(|_| {}); }")
            .len(),
        1
    );
}

#[test]
fn live_preference_and_outbox_writers_are_confined_to_their_boundaries() {
    let shell = Path::new(env!("CARGO_MANIFEST_DIR")).join("gpui/crates/shell/src");
    for path in gpui_sources() {
        let code = production(&std::fs::read_to_string(&path).unwrap());
        let calls = |token: &str| code.matches(token).count();
        assert_eq!(
            calls("live_selection_path("),
            if path == shell.join("live.rs") { 3 } else { 0 },
            "the pre-D path escaped its reader and migration writer in {}",
            path.display()
        );
        assert_eq!(
            calls(".flush_outbox("),
            usize::from(path == shell.join("lib.rs")),
            "the presentation outbox escaped the quit barrier in {}",
            path.display()
        );
        assert_eq!(
            calls("outbox::write("),
            usize::from(path == shell.join("stage4_live.rs")),
            "a second client outbox writer appeared in {}",
            path.display()
        );
    }
    let live = production(&std::fs::read_to_string(shell.join("live.rs")).unwrap());
    let (_, _, writer) = functions(&live)
        .into_iter()
        .find(|(name, _, _)| *name == "remember_first_live_source")
        .expect("pre-D Live source writer");
    assert!(
        writer
            .trim_start_matches('{')
            .trim_start()
            .starts_with("if stage4_floor_names_desktop() {\n        return Ok(());\n    }"),
        "the Live source writer must exit before I/O once D is active"
    );
    let startup = production(&std::fs::read_to_string(shell.join("lib.rs")).unwrap());
    assert!(
        startup.contains("barrier.register(\"stage4-presentation\", move || {\n                flushing.flush_outbox();"),
        "the only disk outbox flush belongs to the quit barrier"
    );
}

/// Live's desktop store is always built on the device's shard: selection,
/// folds and remote views never fall back to the catalog or the views file.
/// The shard must be an argument of the call, not a comment beside it.
#[test]
fn live_desktop_store_always_has_the_device_shard() {
    let mut calls = 0;
    for path in gpui_sources() {
        let text = std::fs::read_to_string(&path).unwrap();
        let code = production(&text);
        for (at, _) in code.match_indices("with_workspace_catalog(") {
            calls += 1;
            let open = at + "with_workspace_catalog".len();
            let close = matching(&code[open..], b'(', b')')
                .unwrap_or_else(|| panic!("{}: unbalanced call", path.display()));
            let arguments = &code[open..open + close];
            assert!(
                arguments.contains("DeviceShard"),
                "{}: Live desktop store without the device shard",
                path.display()
            );
        }
    }
    assert_eq!(calls, 1, "one Live desktop store construction");
}

/// The client names every handoff it has cut over to.
#[test]
fn client_names_stage4_and_stage6_handoffs() {
    use gitterm_core::stage4;
    assert_eq!(
        stage4::CLIENT_STORES,
        [
            stage4::HANDOFF_DESKTOP_SETTINGS,
            stage4::HANDOFF_PRESENTATION,
            stage4::HANDOFF_CONNECTIONS,
            stage4::HANDOFF_WORK,
            stage4::HANDOFF_REVIEW_MARKS,
            "r",
            "f",
            "l",
            "b",
            "q",
        ]
    );
}

// These reads inspect the model publisher's HTTP replies. Relay policy
// applies to the incoming request metadata handled by the agent.
const MODEL_DOWNLOAD_HEADERS: &[(&str, &str, &str)] = &[
    ("response", "contains_key(", "header::CONTENT_ENCODING"),
    ("response", "contains_key(", "header::CONTENT_RANGE"),
    ("response", "get(", "header::CONTENT_RANGE"),
    ("response", "get(", "header::CONTENT_LENGTH"),
    ("reply", "get(", "header::LOCATION"),
];

fn model_response_header(code: &str, offset: usize, method: &str, arg: &str) -> bool {
    let receiver = code
        .char_indices()
        .filter(|(_, ch)| !ch.is_whitespace())
        .nth(offset)
        .and_then(|(at, _)| code[..at].trim_end().strip_suffix('.'))
        .map(str::trim_end)
        .unwrap_or_default();
    MODEL_DOWNLOAD_HEADERS
        .iter()
        .any(|&(reply, accessor, key)| {
            method == accessor
                && arg == key
                && receiver.strip_suffix(reply).is_some_and(|before| {
                    !before.ends_with(|ch: char| ch.is_alphanumeric() || ch == '_')
                        && !before.trim_end().ends_with('.')
                })
        })
}

// Whitespace and comments are ignored. A relay key has to be a registry
// constant, even if an inline literal happens to have the same value.
fn unregistered_metadata_reads(path: &Path, source: &str, registered: &[&str]) -> Vec<String> {
    let code = production(source);
    let text: String = code.chars().filter(|ch| !ch.is_whitespace()).collect();
    let mut unknown = Vec::new();
    for receiver in ["metadata().", "metadata.", "headers()."] {
        for method in ["get(", "get_all(", "contains_key("] {
            for (at, after) in text
                .match_indices(&format!("{receiver}{method}"))
                .map(|(at, prefix)| (at, &text[at + prefix.len()..]))
            {
                let arg = after.split(')').next().unwrap();
                if arg.is_empty() {
                    continue;
                }
                if receiver == "headers()."
                    && path == Path::new("src/agentd/dictation/install.rs")
                    && model_response_header(&code, text[..at].chars().count(), method, arg)
                {
                    continue;
                }
                let key = arg.rsplit("::").next().unwrap();
                if !registered.contains(&key) {
                    unknown.push(arg.to_owned());
                }
            }
        }
    }
    unknown
}

#[test]
fn relay_allowlist_derived() {
    use gitterm_core::remote::metadata::{FORWARD, STRIP};
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let registry =
        std::fs::read_to_string(root.join("crates/gitterm-core/src/remote/metadata.rs")).unwrap();
    let mut registered: Vec<_> = registry
        .lines()
        .filter_map(|line| {
            let (name, value) = line.strip_prefix("pub const ")?.split_once(": &str = \"")?;
            let value = value.strip_suffix("\";")?;
            assert_eq!(
                usize::from(FORWARD.contains(&value)) + usize::from(STRIP.contains(&value)),
                1,
                "{name}"
            );
            Some(name)
        })
        .collect();
    // These public aliases preserve the catalog, phone and Stage 4 APIs.
    registered.extend(["REQUEST_CAPABILITY", "CAPABILITIES_HEADER"]);
    let mut paths = vec![
        root.join("src/agentd"),
        root.join("crates/gitterm-core/src/remote"),
    ];
    let mut unknown = Vec::new();
    while let Some(path) = paths.pop() {
        if path.is_dir() {
            paths.extend(
                std::fs::read_dir(path)
                    .unwrap()
                    .map(|entry| entry.unwrap().path()),
            );
        } else if path.extension().is_some_and(|ext| ext == "rs")
            && !path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with("tests.rs")
        {
            let source = std::fs::read_to_string(&path).unwrap();
            for key in
                unregistered_metadata_reads(path.strip_prefix(root).unwrap(), &source, &registered)
            {
                unknown.push(format!("{}: {key}", path.display()));
            }
        }
    }
    assert!(
        unknown.is_empty(),
        "metadata is missing relay policy: {unknown:?}"
    );
    assert_eq!(
        unregistered_metadata_reads(
            Path::new("src/agentd/server.rs"),
            "fn f(request: R) { request.metadata()\n.get(UNREGISTERED); request.metadata().contains_key(\"new-key\"); }",
            &registered,
        ),
        ["UNREGISTERED", "\"new-key\""]
    );
    let publisher = "fn f() { let size = response.headers().get(header::CONTENT_LENGTH); }";
    let planted = "fn relay(request: R) { request.headers().get(header::CONTENT_LENGTH); request.metadata().get(UNREGISTERED); }";
    assert_eq!(
        unregistered_metadata_reads(
            Path::new("src/agentd/dictation/install.rs"),
            &format!("{publisher}\n{planted}"),
            &registered,
        ),
        ["UNREGISTERED", "header::CONTENT_LENGTH"]
    );
    assert_eq!(
        unregistered_metadata_reads(
            Path::new("src/agentd/stage4/relay.rs"),
            publisher,
            &registered
        ),
        ["header::CONTENT_LENGTH"]
    );
}
