use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use anyhow::{bail, Context, Result};

use super::files::{account_home, AGENT_EXECUTABLE};
use crate::agentd::config::{AGENT_CONFIG_DIR_NAME, AGENT_SERVICE_LABEL};

pub(super) const GENERATION_ENV: &str = "GITTERM_V6_AGENT_UPDATE_GENERATION";

#[derive(Debug, Clone)]
pub struct Paths {
    pub home: PathBuf,
    pub root: PathBuf,
    pub binary: PathBuf,
    pub plist: PathBuf,
    pub label: String,
}

impl Paths {
    pub fn live() -> Result<Self> {
        if [
            "GITTERM_V6_CONFIG_DIR",
            "GITTERM_V6_AGENT_CONFIG_DIR",
            "GITTERM_GPUI_CONFIG_DIR",
        ]
        .iter()
        .any(|key| std::env::var_os(key).is_some())
        {
            bail!("agent updates require the default installation");
        }
        let paths = Self::under(account_home()?, AGENT_SERVICE_LABEL);
        let metadata = fs::symlink_metadata(&paths.root)
            .with_context(|| format!("verify agent root {}", paths.root.display()))?;
        // SAFETY: getuid has no preconditions.
        if !metadata.is_dir()
            || metadata.uid() != unsafe { libc::getuid() }
            || metadata.mode() & 0o077 != 0
        {
            bail!("agent updates require a private and owned installation root");
        }
        Ok(paths)
    }

    pub(super) fn under(home: PathBuf, label: &str) -> Self {
        let root = home.join(".config").join(AGENT_CONFIG_DIR_NAME);
        let binary = home.join(".local/bin").join(AGENT_EXECUTABLE);
        let plist = home
            .join("Library/LaunchAgents")
            .join(format!("{label}.plist"));
        Self {
            home,
            root,
            binary,
            plist,
            label: label.into(),
        }
    }

    pub fn same_root(&self, root: &Path) -> bool {
        self.root
            .canonicalize()
            .ok()
            .zip(root.canonicalize().ok())
            .is_some_and(|(pinned, current)| pinned == current)
    }

    pub fn guard_label(&self) -> String {
        format!("{}.update-guard", self.label)
    }
    pub fn guard_plist(&self) -> PathBuf {
        self.plist
            .with_file_name(format!("{}.plist", self.guard_label()))
    }
    pub fn guard_binary(&self) -> PathBuf {
        self.binary
            .with_file_name(format!("{AGENT_EXECUTABLE}-guard"))
    }
    pub fn next_binary(&self) -> PathBuf {
        self.binary.with_extension("next")
    }
    pub fn prev_binary(&self) -> PathBuf {
        self.binary.with_extension("prev")
    }
    pub fn prev_plist(&self) -> PathBuf {
        self.root.join(".agent-update-retained.plist")
    }
    pub fn next_plist(&self) -> PathBuf {
        self.root.join(".agent-update.plist.next")
    }
    pub fn old_plist(&self) -> PathBuf {
        self.root.join(".agent-update.plist.prev")
    }
    pub fn old_binary(&self) -> PathBuf {
        self.binary.with_extension("update-prev")
    }
    pub fn token(&self) -> PathBuf {
        self.root.join("token")
    }
}
