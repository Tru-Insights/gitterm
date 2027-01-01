// Keep the daemon's existing diagnostic sites on the same minute window.
// Commands and non-launchd instances still use their inherited stderr.
#[cfg(target_os = "macos")]
macro_rules! eprintln {
    ($($arg:tt)*) => {
        $crate::agentd::agent_logs::error(format_args!($($arg)*))
    };
}

#[cfg(target_os = "macos")]
mod agent_logs;
pub mod claude_chats;
#[cfg(unix)]
mod claude_preview;
pub mod client;
#[cfg(target_os = "macos")]
mod codex_runs;
pub mod config;
pub mod device_identity;
pub mod git;
pub mod phone_http;
pub mod phone_push;
pub mod phones;
pub mod protocol;
mod run_url;
pub mod server;
pub mod sessions;
#[cfg(target_os = "macos")]
pub mod stage4;
#[cfg(target_os = "macos")]
mod stage6;
pub mod state_handoff;
#[cfg(target_os = "macos")]
pub mod update;
mod usage_report;

pub mod local_host;
pub mod local_owner_server;
pub mod mcp_proxy;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod worker_guard;
pub mod worker_terminals;

#[cfg(target_os = "macos")]
mod attention_service;
mod browser_host;
#[cfg(target_os = "macos")]
mod chat_tools;
#[cfg(target_os = "macos")]
mod find_service;
#[cfg(all(feature = "find-test-fixture", target_os = "macos"))]
pub use find_service::fixture::FindFixture;
#[cfg(all(target_os = "macos", feature = "stt"))]
mod dictation;
#[cfg(target_os = "macos")]
mod gpui_claim;
mod keep_awake;
mod lifecycle;
mod mcp_credentials;
mod pr_stream;
mod pr_watch;
#[cfg(target_os = "macos")]
mod repo_feed;
#[cfg(target_os = "macos")]
mod stage7_stream;
pub mod task_host;
#[cfg(target_os = "macos")]
mod terminal_logs;

mod task_executor;

mod task_panel;
#[cfg(target_os = "macos")]
mod task_presence;
mod task_store_handoff;
#[cfg(target_os = "macos")]
mod vnode_watch;
mod worker_recovery;
pub mod workspace_catalog;

pub use task_store_handoff::recover_task_store;
