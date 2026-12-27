//! Frontend-independent workspace ordering and Git status transitions.
//!
//! The host retains the workspace catalog, selection,
//! and persistence. The optional runtime owns status jobs and remote transport;
//! hosts supply credential resolution and local path display.

extern crate self as gitterm_core;

pub mod attention;
pub mod attention_notifications;
#[cfg(all(unix, feature = "agent-host"))]
pub mod backup;
pub mod chat;
pub mod harness;
pub mod park;
pub mod preview;
pub mod session;
pub mod stage4;
pub mod stage4_outbox;
#[cfg(feature = "runtime")]
pub mod stage4_settings;
pub mod state_lock;
pub mod status;
pub mod workspace;

#[cfg(feature = "runtime")]
pub mod git_diff;
#[cfg(feature = "agent-host")]
pub mod git_status;
#[cfg(feature = "agent-host")]
pub mod runtime;

pub mod git_facts;
pub mod review;
pub mod run;
pub mod task_commands;
pub mod tasks;
#[cfg(feature = "runtime")]
pub mod worker_process;

/// Leave room for terminal descriptors and the ordinary desktop/agent workload.
#[cfg(unix)]
pub fn raise_open_file_limit() -> std::io::Result<()> {
    raise_open_file_limit_to(4096)
}

#[cfg(unix)]
pub fn raise_open_file_limit_to(requested: libc::rlim_t) -> std::io::Result<()> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: both calls use a valid rlimit for the process's open-file limit.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let target = limit.rlim_max.min(requested);
    if limit.rlim_cur < target {
        limit.rlim_cur = target;
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

pub mod content;
pub mod file_page;
pub mod plans;

#[cfg(any(feature = "agent-host", test))]
pub mod atomic_file;
pub mod file_read_cache;
pub mod json_splice;
pub mod limits;
pub mod plan_limits;
pub mod workers;

#[cfg(feature = "runtime")]
pub mod gh_identity;
#[cfg(feature = "agent-host")]
pub mod loopback;
#[cfg(feature = "runtime")]
pub mod task_host;
#[cfg(feature = "runtime")]
pub mod task_mcp;
#[cfg(feature = "runtime")]
pub mod task_worktree;

pub mod chat_facts;
pub mod chats;
pub mod find;
pub mod folder_picker;

pub mod work;
pub mod work_notes;
// The scanner lives in the root crate, which also hosts its tests.
#[cfg(feature = "agent-host")]
#[path = "../../../src/worker_prs.rs"]
pub mod worker_prs;

// Delegation services and runtime lifecycle authority; hosts execute effects.
#[cfg(feature = "runtime")]
pub mod checkout_name;
#[cfg(feature = "agent-host")]
pub mod codex_exec;
#[cfg(feature = "runtime")]
pub mod codex_review;
#[cfg(feature = "runtime")]
pub mod codex_runner;
#[cfg(feature = "runtime")]
pub mod delegation_request;
#[cfg(feature = "runtime")]
pub mod delegation_state;
#[cfg(all(test, feature = "runtime"))]
mod delegation_test_support;
#[cfg(feature = "runtime")]
pub mod delegations;
#[cfg(feature = "runtime")]
pub mod review_request;
#[cfg(feature = "runtime")]
pub mod runner_guidelines;

#[cfg(feature = "runtime")]
pub mod guidelines;
#[cfg(feature = "runtime")]
pub mod host_view;
#[cfg(feature = "runtime")]
pub mod turn_snapshots;

// PR/issue/merge-plan leaf state and optional runtime services.
pub mod issues;
pub mod merge_plan;
pub mod page_navigation;
pub mod page_store;
pub mod prs;

pub mod settings;

pub mod usage;

pub mod remote;

pub mod agent_config;
pub mod config_paths;
pub mod workspace_config;
pub mod workspace_document;
pub mod workspace_settings;

#[cfg(any(feature = "stt-capture", feature = "stt-inference"))]
pub mod dictation;

#[cfg(feature = "runtime")]
pub mod desktop_store;

pub mod editor;

#[cfg(feature = "runtime")]
pub mod shutdown;

#[cfg(feature = "runtime")]
pub mod chat_overview;
#[cfg(feature = "runtime")]
pub mod chat_summary;

pub mod terminal;

pub mod worktree_follow;

// Read-only Work services, compiled from the root crate. Their unit tests
// run in the root crate (they use its agentd); consumers test them here.
#[cfg(all(feature = "agent-host", not(test)))]
#[path = "../../../src/workspace_overview.rs"]
pub mod workspace_overview;
#[cfg(all(feature = "agent-host", not(test)))]
#[path = "../../../src/workspace_repos.rs"]
pub mod workspace_repos;
