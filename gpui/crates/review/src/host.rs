//! What the shell lends the native review: where marks live, the turn snapshot
//! source, the active chat and the file opener. A default host is in-memory only.
use gpui::App;
use std::{path::PathBuf, rc::Rc};

/// Opens a worktree file in the shell.
pub type OpenFile = Rc<dyn Fn(PathBuf, &mut App)>;

#[derive(Clone, Default)]
pub struct ReviewHost {
    pub marks: crate::ReviewMarks,
    pub repo: Option<gitterm_core::remote::repo::Scope>,
    #[cfg(test)]
    pub snapshot_roots: Option<gitterm_core::turn_snapshots::SnapshotRoots>,
    /// The chat whose turns Turns lists.
    pub active_chat: Option<String>,
    /// Opens a worktree file the way the shell opens a file from the file tree.
    pub open_file: Option<OpenFile>,
}
