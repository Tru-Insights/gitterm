// The managed browser lives in `gitterm-browser`; these keep the root paths.
pub use gitterm_browser::{agent_browser, browser_control, browser_engine, browser_mcp};
pub mod agentd;
pub mod chat_facts;
pub mod chats;
pub mod codex_runner;
pub mod delegations;
pub mod guidelines;
pub mod harness;
#[cfg(target_os = "macos")]
pub mod iced_retirement;
pub mod issue_titles;
pub mod merge_plan;
pub mod plan_limits;
pub mod pr_watch;
pub mod review;
pub mod review_pane;
pub mod shutdown;
pub mod task_mcp;
pub mod task_worktree;
pub mod tasks;
pub mod turn_snapshots;
pub mod worker_prs;
pub mod workers;
pub mod workspace_overview;
pub mod workspace_repos;
pub mod worktree_follow;
