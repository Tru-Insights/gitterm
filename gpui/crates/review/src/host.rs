//! What the shell lends the native review: where marks live, the turn snapshot
//! source, the active chat and the file opener. A default host is in-memory only.
use gitterm_core::turn_snapshots::SnapshotRoots;
use gpui::App;
use std::{path::PathBuf, rc::Rc};

/// Opens a worktree file in the shell.
pub type OpenFile = Rc<dyn Fn(PathBuf, &mut App)>;

#[derive(Clone, Default)]
pub struct ReviewHost {
    pub marks: crate::ReviewMarks,
    /// Iced's turn snapshot store, read-only. None leaves turns unavailable.
    pub snapshot_roots: Option<SnapshotRoots>,
    /// The chat whose turns Turns lists.
    pub active_chat: Option<String>,
    /// Opens a worktree file the way the shell opens a file from the file tree.
    pub open_file: Option<OpenFile>,
}
