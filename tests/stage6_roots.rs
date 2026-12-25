//! The agent must choose store roots explicitly before a handoff changes them.

#[test]
fn stage6_work_root_is_explicit() {
    let files = [
        (
            "agent PR watch",
            include_str!("../src/agentd/pr_watch.rs"),
            0,
        ),
        (
            "agent browser host",
            include_str!("../src/agentd/browser_host.rs"),
            0,
        ),
        (
            "agent task host",
            include_str!("../src/agentd/task_host.rs"),
            0,
        ),
        (
            "agent task executor",
            include_str!("../src/agentd/task_executor.rs"),
            0,
        ),
        (
            "PR watch",
            include_str!("../crates/gitterm-core/src/work/pr_watch.rs"),
            0,
        ),
        (
            "task host",
            include_str!("../crates/gitterm-core/src/task_host.rs"),
            0,
        ),
        (
            "executor",
            include_str!("../crates/gitterm-core/src/task_host/exec/mod.rs"),
            0,
        ),
        (
            "launch",
            include_str!("../crates/gitterm-core/src/task_host/exec/launch.rs"),
            0,
        ),
        (
            "browser MCP",
            include_str!("../crates/gitterm-browser/src/browser_mcp.rs"),
            0,
        ),
        // The explicit Preview boundary compares the fixture and service roots.
        (
            "executor effects",
            include_str!("../crates/gitterm-core/src/task_host/exec/effects.rs"),
            1,
        ),
        // Preview child homes are scoped to the fixture's service directory.
        (
            "run launch",
            include_str!("../crates/gitterm-core/src/task_host/exec/runs.rs"),
            1,
        ),
    ];
    let mut inferred = Vec::new();
    for (label, source, allowed) in files {
        let production = source.split("\n#[cfg(test)]\nmod tests").next().unwrap();
        let found = production.matches(".state_root()").count();
        if found != allowed {
            inferred.push((label, found, allowed));
        }
    }
    assert!(inferred.is_empty(), "implicit store roots: {inferred:?}");
}
