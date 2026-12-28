//! Snapshot roots are shared with read-only review state. The agent owns the snapshot engine.

use std::path::PathBuf;

#[cfg(feature = "agent-host")]
mod host;
#[cfg(feature = "agent-host")]
pub use host::*;

/// Explicit snapshot store and temporary artifact roots. Construction performs
/// no writes and never discovers home or production state. Preview callers must additionally use
/// their validated isolation context; this value does not sandbox Git helpers.
#[derive(Debug, Clone)]
pub struct SnapshotRoots {
    // Review transports retain this value, but only the host consumes the roots.
    #[cfg_attr(not(feature = "agent-host"), allow(dead_code))]
    store: PathBuf,
    #[cfg_attr(not(feature = "agent-host"), allow(dead_code))]
    temporary: PathBuf,
}
impl SnapshotRoots {
    pub fn new(store: PathBuf, temporary: PathBuf) -> Result<Self, String> {
        if !store.is_absolute() || !temporary.is_absolute() {
            return Err("snapshot root must be absolute and explicitly supplied".into());
        }
        Ok(Self {
            store: crate::chat::tool_input::resolve_for_match(&store),
            temporary: crate::chat::tool_input::resolve_for_match(&temporary),
        })
    }
}

#[derive(Clone)]
pub enum FactsDirectory {
    Fixed(PathBuf),
    Current(std::sync::Arc<dyn Fn() -> PathBuf + Send + Sync>),
}

impl std::fmt::Debug for FactsDirectory {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fixed(path) => formatter.debug_tuple("Fixed").field(path).finish(),
            Self::Current(_) => formatter.write_str("Current"),
        }
    }
}

impl FactsDirectory {
    pub fn path(&self) -> PathBuf {
        match self {
            Self::Fixed(path) => path.clone(),
            Self::Current(resolve) => resolve(),
        }
    }
}
