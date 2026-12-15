//! The agent-held host settings view (TRU-150 Stage 4, handoff D).
//!
//! Once handoff D is active, the desktop root's `settings.json` and
//! `agent-guidelines.json` are historical: the agent's host settings store
//! is the source. Its owner publishes the current view here, keyed by the
//! desktop root it replaced, and the shared readers (`desktop_store::
//! read_settings`, `task_host::saved_task_worktree_root`, `guidelines::
//! load_settings`) return it instead of reading those files. A root is
//! never unpublished in a process: once agent-held, always agent-held.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

use crate::guidelines::GuidelinesSettings;
use crate::settings::DesktopSettings;

#[derive(Debug, Clone)]
pub struct HostView {
    pub settings: Arc<DesktopSettings>,
    pub guidelines: GuidelinesSettings,
    /// The read-only `profiles` group (imported once from `profiles.json`,
    /// S14). `None`: the host has no profiles.
    pub profiles: Option<serde_json::Value>,
}

fn views() -> &'static RwLock<HashMap<PathBuf, Arc<HostView>>> {
    static VIEWS: OnceLock<RwLock<HashMap<PathBuf, Arc<HostView>>>> = OnceLock::new();
    VIEWS.get_or_init(Default::default)
}

fn key(root: &Path) -> PathBuf {
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

/// Publish (or replace) the view for `desktop_root`.
pub fn publish(desktop_root: &Path, view: HostView) {
    views()
        .write()
        .expect("host settings views poisoned")
        .insert(key(desktop_root), Arc::new(view));
}

/// The agent-held view for `desktop_root`, if it has one in this process.
pub fn current(desktop_root: &Path) -> Option<Arc<HostView>> {
    let views = views().read().expect("host settings views poisoned");
    if views.is_empty() {
        return None;
    }
    views.get(&key(desktop_root)).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_view_replaces_the_file_for_that_root_only() {
        let held = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let settings = DesktopSettings {
            scrollback_lines: 42,
            ..Default::default()
        };
        publish(
            held.path(),
            HostView {
                settings: Arc::new(settings),
                guidelines: GuidelinesSettings::default(),
                profiles: None,
            },
        );
        assert_eq!(current(held.path()).unwrap().settings.scrollback_lines, 42);
        assert!(current(other.path()).is_none());
    }
}
