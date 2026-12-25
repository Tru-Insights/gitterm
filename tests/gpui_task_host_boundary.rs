use std::{fs, path::Path};

const MIN_TASK_HOST_SOURCE_FILES: usize = 8;
const LOCAL_TASK_HOST: &[&str] = &[
    "git_status::",
    "git_diff::",
    "git_facts::",
    "git2::",
    "Command::new(\"git\")",
    "task_worktree::",
    "TaskHost::new(",
    "store_mut(",
    "admit_launch",
    "publish_launch",
    "Decision::Host",
];

fn local_task_host(source: &str) -> Vec<&'static str> {
    let compact: String = source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .flat_map(str::chars)
        .filter(|ch| !ch.is_whitespace())
        .collect();
    LOCAL_TASK_HOST
        .iter()
        .copied()
        .filter(|call| compact.contains(call))
        .collect()
}

#[test]
fn gpui_task_host_leaves_task_writes_and_git_to_the_agent() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("gpui/crates/shell/src");
    let mut scanned = 0;
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !name.starts_with("task_host") || !name.ends_with(".rs") || name.ends_with("_tests.rs") {
            continue;
        }
        let violations = local_task_host(&fs::read_to_string(&path).unwrap());
        scanned += 1;
        assert!(violations.is_empty(), "{}: {violations:?}", path.display());
    }
    assert!(
        scanned >= MIN_TASK_HOST_SOURCE_FILES,
        "scanned only {scanned} task-host source files"
    );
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
            let mut host = TaskHost::new(store, services, sender, desktop_root, work_root);
            host.store_mut();
            host.admit_launch(request);
            host.publish_launch(launch);
            let decision = Decision::Host;
        }
    "#;
    assert_eq!(local_task_host(fixture), LOCAL_TASK_HOST);
    assert!(local_task_host("self.mirror_action(HostAction::ArchiveTask(action), cx)").is_empty());
}
