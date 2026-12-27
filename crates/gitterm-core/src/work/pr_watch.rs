//! The PR watch wire contract is shared. Only the agent runs the watch.

use crate::{chat_facts, merge_plan::PrRef, prs, work::pr_live::Guard};
use std::path::PathBuf;

#[cfg(feature = "agent-host")]
mod host;
#[cfg(feature = "agent-host")]
pub(super) use host::auto_tells;
#[cfg(feature = "agent-host")]
pub use host::*;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PullRequestGroup {
    pub root: String,
    pub title: String,
    pub prs: Vec<prs::WatchedPr>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub enum Command {
    Refresh,
    Wake,
    WorkerScan,
    RowOpened(String),
    WindowFocused,
    TaskBranch(crate::work::pr_discovery::TaskBranch),
    Control(crate::work::pr_actions::LocalControl),
    Note {
        chat: String,
        prs: Vec<PrRef>,
    },
    Review(crate::merge_plan::PrKey),
    Confirm {
        guard: Box<Guard>,
        confirm: crate::work::pr_actions::PrActionConfirm,
    },
    FlushFacts {
        chat: String,
        pending: Box<chat_facts::runtime::RawFacts>,
        children: Vec<chat_facts::ChatChild>,
        transcript: Option<PathBuf>,
        home: Option<PathBuf>,
        repos: Vec<PathBuf>,
    },
}
