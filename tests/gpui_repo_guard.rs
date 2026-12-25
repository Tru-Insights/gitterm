use std::{fs, path::Path};

// Stage 1(b) is deleting these four legacy task-host paths on its own branch.
// Remove this list when the branches are combined.
const STAGE_1B_TASK_HOST: &[&str] = &[
    "shell/src/task_host.rs",
    "shell/src/task_host_delegate.rs",
    "shell/src/task_host_panel.rs",
    "shell/src/task_host_runs.rs",
];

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
];

#[test]
fn gpui_repo_guard() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("gpui/crates");
    let mut failures = Vec::new();
    scan(&root, &root, &mut failures);
    assert!(
        failures.is_empty(),
        "GPUI repository operations:\n{}",
        failures.join("\n")
    );
}

fn scan(directory: &Path, root: &Path, failures: &mut Vec<String>) {
    for entry in fs::read_dir(directory).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if entry.file_type().unwrap().is_dir() {
            if name != "tests" && !name.ends_with("_tests") {
                scan(&path, root, failures);
            }
        } else if name != "tests.rs"
            && !name.ends_with("_tests.rs")
            && path.extension().is_some_and(|ext| ext == "rs")
        {
            let relative = path.strip_prefix(root).unwrap();
            if STAGE_1B_TASK_HOST
                .iter()
                .any(|entry| Path::new(entry) == relative)
            {
                continue;
            }
            let source = fs::read_to_string(&path).unwrap();
            for (line, operation) in operations(&source) {
                failures.push(format!("{}:{line}: {operation}", relative.display()));
            }
        }
    }
}

fn operations(source: &str) -> Vec<(usize, &'static str)> {
    let mut failures = Vec::new();
    let mut fixture = None;
    let mut production = String::new();
    let mut offsets = Vec::new();
    for (index, line) in source.lines().enumerate() {
        let trimmed = line.trim_start();
        let indentation = line.len() - trimmed.len();
        let code = trimmed.split_once("//").map_or(trimmed, |(code, _)| code);
        if let Some(level) = fixture {
            if indentation == level && (trimmed.starts_with('}') || trimmed.ends_with(';')) {
                fixture = None;
            }
        } else if matches!(trimmed, "#[cfg(test)]" | "#[test]" | "#[gpui::test]") {
            fixture = Some(indentation);
        } else {
            offsets.push((production.len(), index + 1));
            production.extend(code.chars().filter(|character| !character.is_whitespace()));
        }
    }
    for &operation in REPO_OPERATIONS {
        for (position, _) in production.match_indices(operation) {
            let index = offsets.partition_point(|(offset, _)| *offset <= position) - 1;
            failures.push((offsets[index].1, operation));
        }
    }
    failures.sort_unstable();
    failures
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
