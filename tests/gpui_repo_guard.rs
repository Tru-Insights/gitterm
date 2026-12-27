#[path = "support/gpui_source.rs"]
mod gpui_source;

use gpui_source::{guarded_operations, operations_in, walk};
use std::{path::Path, sync::LazyLock};

const REPO_OPERATIONS: &[&str] = &[
    "git_status::collect",
    "git_status::git_command",
    "git_diff::",
    "git_facts::",
    "task_worktree::",
    "workspace_overview::refresh",
    "worktree_follow::",
    "review::collect",
    "resolve_edit_review(",
    "git2::",
    "Command::new(\"git\"",
    "Command::new(\"/usr/bin/git\"",
    "workers::main_checkout",
    "delegations::current_head",
    "workers::git_common_dir",
    ".git_status(",
    ".git_diff(",
    "review_request::review_context",
    "launch::restored_terminal_paths",
    "turn_snapshots::maintain_projected_cancellable",
    "gh_identity::repository_slug_for",
    "task_worktree_missing",
    "missing_task_worktrees",
    "sync_task_worktree_presence",
    "ScanDocuments",
    "CatalogDocuments",
    "scan_work_documents",
    "DOCUMENTS_POLL",
    "poll_work_overview",
    "running_by_repo",
];

const FIND_OPERATIONS: &[&str] = &[
    "FixtureScope",
    "create_dir_all(&entry.cwd)",
    "entry.cwd.exists()",
    "find::shared_local_index",
    "claude_transcript_exists(",
    "load_claude_session_replay(",
    "chats::load_preview",
    "find::load_preview",
    "chat_facts::attach_facts",
    "plan_limits::latest_codex_limits",
    "usage::scan_usage_local",
    "api.typesafe.ai",
    ".claude/projects",
    ".codex/sessions",
    ".pi/agent/sessions",
];

// Both tests use the same immutable view of the shipped source.
static VIOLATIONS: LazyLock<(Vec<String>, Vec<String>)> = LazyLock::new(|| {
    static RULES: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
        REPO_OPERATIONS
            .iter()
            .chain(FIND_OPERATIONS)
            .copied()
            .collect()
    });
    let gpui = Path::new(env!("CARGO_MANIFEST_DIR")).join("gpui");
    let mut repo = Vec::new();
    let mut find = Vec::new();
    walk(&gpui, |path, source, ast| {
        let Ok(relative) = path.strip_prefix("crates") else {
            return;
        };
        for (line, operation) in operations_in(source, ast, &RULES) {
            let findings = if FIND_OPERATIONS.contains(&operation) {
                &mut find
            } else {
                &mut repo
            };
            findings.push(format!("{}:{line}: {operation}", relative.display()));
        }
    });
    (repo, find)
});

#[test]
fn gpui_repo_guard() {
    let failures = &VIOLATIONS.0;
    assert!(
        failures.is_empty(),
        "GPUI repository operations:\n{}",
        failures.join("\n")
    );
}

#[test]
fn gpui_find_guard() {
    let failures = &VIOLATIONS.1;
    assert!(
        failures.is_empty(),
        "GPUI Find operations:\n{}",
        failures.join("\n")
    );
}

#[test]
fn gpui_find_guard_rejects_a_production_reader_after_a_fixture() {
    let source = r#"
#[cfg(test)]
fn fixture() { gitterm_core::find::shared_local_index(home); }
fn open() { gitterm_core::find::shared_local_index(home); }
"#;
    assert_eq!(
        guarded_operations(source, FIND_OPERATIONS),
        [(4, "find::shared_local_index")]
    );
}

fn operations(source: &str) -> Vec<(usize, &'static str)> {
    guarded_operations(source, REPO_OPERATIONS)
}

#[test]
fn gpui_repo_guard_keeps_production_fields_arms_and_adjacent_items() {
    let source = r#"
struct Holder {
    #[cfg(test)]
    allowed: git2::Repository,
    hidden_before: git2::Repository,
}
#[cfg(test)] fn allowed() { git2::Repository::init("fixture").unwrap(); }
fn bad() {
    match true {
        #[cfg(test)]
        false => { git2::Repository::init("fixture").unwrap(); }
        _ => git2::Repository::init("production").unwrap(),
    };
}
"#;
    assert_eq!(operations(source), [(5, "git2::"), (12, "git2::")]);
}

#[test]
fn gpui_repo_guard_checks_aliases_and_nested_use_groups() {
    let source = r#"
use gitterm_core::{git_status as status, review::{collect as c}};
use gitterm_core::git_diff::{self as diffs, collect_file_diff};
use std::process::{Command as Process};
fn bad() { Process::new("git"); }
"#;
    assert_eq!(
        operations(source),
        [
            (2, "git_status::collect"),
            (2, "review::collect"),
            (3, "git_diff::"),
            (3, "git_diff::"),
            (5, "Command::new(\"git\""),
        ]
    );
}

#[test]
fn gpui_repo_guard_rejects_production_git_after_a_fixture() {
    let source = r#"
#[cfg(test)]
mod tests {
    fn fixture() {
        git2::Repository::init("fixture").unwrap();
    }
}
fn bad() {
    let _ = std::process::Command::new(
        "git"
    );
    gitterm_core::git_status::collect_repo_status(path);
}
"#;
    assert_eq!(
        operations(source),
        [(9, "Command::new(\"git\""), (12, "git_status::collect")]
    );
}
