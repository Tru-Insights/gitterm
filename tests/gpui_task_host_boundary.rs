use std::{fs, path::Path};

const LOCAL_GIT: &[&str] = &[
    "git_status::",
    "git_diff::",
    "git_facts::",
    "git2::",
    "Command::new(\"git\")",
    "task_worktree::",
];

fn local_git(source: &str) -> Vec<&'static str> {
    let compact: String = source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .flat_map(str::chars)
        .filter(|ch| !ch.is_whitespace())
        .collect();
    LOCAL_GIT
        .iter()
        .copied()
        .filter(|call| compact.contains(call))
        .collect()
}

#[test]
fn gpui_task_host_leaves_git_to_the_agent() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("gpui/crates/shell/src");
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !name.starts_with("task_host") || !name.ends_with(".rs") || name.ends_with("_tests.rs") {
            continue;
        }
        let violations = local_git(&fs::read_to_string(&path).unwrap());
        assert!(violations.is_empty(), "{}: {violations:?}", path.display());
    }
}

#[test]
fn guard_rejects_a_planted_local_task_host() {
    let fixture = r#"
        fn prepare() {
            gitterm_core::task_worktree::
                prepare_task_worktree_blocking(request);
            git_status::collect_repo_status_with(path, options);
            git_diff::collect_file_diff(path);
            git_facts::base_candidates(path);
            git2::Repository::open(path);
            std::process::Command::new(
                "git"
            ).status();
        }
    "#;
    assert_eq!(local_git(fixture), LOCAL_GIT);
    assert!(local_git("self.mirror_action(HostAction::ArchiveTask(action), cx)").is_empty());
}
