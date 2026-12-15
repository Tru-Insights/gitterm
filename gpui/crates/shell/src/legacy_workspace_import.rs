use std::path::Path;

use anyhow::{Context, Result};
use gitterm_core::workspace_config::WorkspacesFile;

/// Preview imports the historical desktop layout once and cannot persist it.
pub(crate) fn read_iced_document(config: &Path) -> Result<WorkspacesFile> {
    let path = config.join(gitterm_core::workspace_document::LEGACY_WORKSPACES_FILE);
    gitterm_core::file_read_cache::read(&path, || {
        let bytes = std::fs::read(&path)
            .with_context(|| format!("read Iced workspaces {}", path.display()))?;
        serde_json::from_slice(&bytes)
            .with_context(|| format!("parse Iced workspaces {}", path.display()))
    })
}
