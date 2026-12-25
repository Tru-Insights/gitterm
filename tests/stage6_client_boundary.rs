use std::{fs, path::Path};

const RETIRED_CALLS: &[&str] = &[
    "save_watch",
    "write_facts",
    "flush_live",
    "note_live_prs",
    "backfill_claude",
    "catch_up_workspace_prs",
    "record_worker_prs",
    "PlanLimitsState",
    "fresh_token",
    "ListenerBind",
    "write_plan",
    "BrowserController",
    "BrowserLaunchOptions",
    "facts_dir",
    "load_facts",
    "saved_facts_index",
    "recorded_snapshot_checkouts",
    "PlanLimitsFile::load",
    "PlanLimitsFile::save",
    "PlanLimitsFile::path_in",
    "latest_codex_limits",
    "WatchFile::load",
    "WatchFile::path_in",
    "merge_plan::load_plans",
    "merge_plan::plans_dir",
    "task_mcp::prepare",
    "browser_mcp::prepare",
];

const RETIRED_PATHS: &[&str] = &[
    "pr-watch.json",
    "pr-actions.json",
    "pr-deliveries.json",
    "plan-limits.json",
    "github-accounts.json",
    "chat-meta",
    "worker-pr-scans",
    "merge-plans",
    "pane-deliveries.json",
    "browser-profile",
    "recordings",
    "browser.json",
    "delegations",
    "mcp-tokens.json",
];

fn violations(source: &str) -> Vec<&'static str> {
    let mut inline_tests_at = None;
    let source = source
        .lines()
        .filter(|line| {
            let trimmed = line.trim_start();
            let indent = line.len() - trimmed.len();
            if let Some(start) = inline_tests_at {
                if indent == start && (trimmed.starts_with('}') || trimmed.ends_with(';')) {
                    inline_tests_at = None;
                }
                return false;
            }
            if matches!(trimmed, "#[cfg(test)]" | "#[test]" | "#[gpui::test]") {
                inline_tests_at = Some(indent);
                return false;
            }
            !trimmed.starts_with("//")
        })
        .collect::<Vec<_>>()
        .join("\n");
    let compact: String = source.chars().filter(|ch| !ch.is_whitespace()).collect();
    let words: Vec<_> = source
        .split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
        .collect();
    RETIRED_CALLS
        .iter()
        .copied()
        .filter(|call| {
            if call.contains("::") {
                compact.contains(call)
            } else {
                words.contains(call)
            }
        })
        .chain(RETIRED_PATHS.iter().copied().filter(|name| {
            source.contains(&format!("\"{name}\""))
                || source.contains(&format!("\"{name}/"))
                || source.contains(&format!("/{name}\""))
                || source.contains(&format!("/{name}/"))
        }))
        .collect()
}

fn check_tree(root: &Path, failures: &mut Vec<String>) {
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if entry.file_type().unwrap().is_dir() {
            if name != "tests" && !name.ends_with("_tests") {
                check_tree(&path, failures);
            }
        } else if path.extension().is_some_and(|extension| extension == "rs")
            && name != "tests.rs"
            && !name.ends_with("_tests.rs")
        {
            let source = fs::read_to_string(&path).unwrap();
            for violation in violations(&source) {
                failures.push(format!("{}: {violation}", path.display()));
            }
        }
    }
}

#[test]
fn stage6_shipped_gpui_has_no_retired_store_or_service() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut failures = Vec::new();
    check_tree(&root.join("gpui/src"), &mut failures);
    for entry in fs::read_dir(root.join("gpui/crates")).unwrap() {
        let src = entry.unwrap().path().join("src");
        if src.is_dir() {
            check_tree(&src, &mut failures);
        }
    }
    assert!(
        failures.is_empty(),
        "Retired Stage 6 owner paths:\n{}",
        failures.join("\n")
    );
}

#[test]
fn stage6_guard_rejects_planted_writer_and_path() {
    let source = r#"
        #[cfg(test)]
        mod fixtures {
            const OLD: &str = "recordings";
        }
        fn planted(host: &LivePrs, dir: &Path) {
            let path = dir.join("pr-watch.json");
            host.save_watch(&path).unwrap();
            gitterm_browser::browser_mcp::
                prepare_on(listener);
        }
        fn preview(dir: &Path) {
            let markers = dir.join("worker-pr-scans");
            chat_facts::load_facts(&dir.join("chat-meta"));
            WatchFile::load(&WatchFile::path_in(dir));
            merge_plan::load_plans(&merge_plan::plans_dir(dir));
            PlanLimitsFile::load(&PlanLimitsFile::path_in(dir));
        }
    "#;
    let found = violations(source);
    for prohibited in ["pr-watch.json", "save_watch", "browser_mcp::prepare"] {
        assert!(found.contains(&prohibited), "{found:?}");
    }
    assert!(!found.contains(&"recordings"));
    for prohibited in [
        "load_facts",
        "worker-pr-scans",
        "WatchFile::load",
        "merge_plan::load_plans",
        "PlanLimitsFile::load",
    ] {
        assert!(found.contains(&prohibited), "{found:?}");
    }
    assert!(violations("agent.list_chat_facts(request);").is_empty());
}
