//! Stage 4 (TRU-150) contract shared by the agent and its local clients:
//! request headers, capability names, handoff names and the client floor.
//!
//! Each Stage 4 handoff moves one group of desktop stores into the agent.
//! Once a handoff is active, a local client that has not cut over to it
//! would keep writing the old files, so the agent refuses its handshake
//! ("Update GitTerm") and records the active set in `stage4-floor.json`, which a
//! launcher reads while the agent is down.

use std::collections::BTreeSet;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Request header a Stage 4 client sends on every call (value `v1`).
pub use crate::remote::metadata::STAGE4_CAPABILITY as REQUEST_CAPABILITY;
pub const REQUEST_VERSION: &str = "v1";
/// Request header naming the handoffs a client has cut over to, as a comma
/// separated list such as `d,p`.
pub use crate::remote::metadata::STORES_HEADER;
/// The active handoffs, in the agent root. Missing means none.
pub const FLOOR_FILE: &str = "stage4-floor.json";
pub const FLOOR_SCHEMA: u32 = 1;
/// Held alongside the GPUI root lifetime lock by a Live build with no N
/// writer. Before activation the agent identifies it by the open descriptor.
pub const CONNECTIONS_CLIENT_LEASE: &str = ".stage4-n-client.lock";
/// Held by a GPUI build with no legacy review marks writer.
pub const REVIEW_MARKS_CLIENT_LEASE: &str = ".stage4-v-client.lock";

/// The five handoffs, in activation order.
pub const HANDOFF_DESKTOP_SETTINGS: &str = "d";
pub const HANDOFF_PRESENTATION: &str = "p";
pub const HANDOFF_CONNECTIONS: &str = "n";
pub const HANDOFF_WORK: &str = "k";
pub const HANDOFF_REVIEW_MARKS: &str = "v";
pub const HANDOFFS: [&str; 5] = [
    HANDOFF_DESKTOP_SETTINGS,
    HANDOFF_PRESENTATION,
    HANDOFF_CONNECTIONS,
    HANDOFF_WORK,
    HANDOFF_REVIEW_MARKS,
];

/// Runtime release marker for local clients. It never appears in the floor file.
pub const STAGE9_CLIENT: &str = "stage9";

/// The stores and release this client supports, named in the Stage 4 header.
pub const CLIENT_STORES: &[&str] = &[
    HANDOFF_DESKTOP_SETTINGS,
    HANDOFF_PRESENTATION,
    HANDOFF_CONNECTIONS,
    HANDOFF_WORK,
    HANDOFF_REVIEW_MARKS,
    "r",
    "f",
    "l",
    "b",
    "q",
    STAGE9_CLIENT,
];

/// Capabilities, each advertised only while its store is active.
pub const HOST_SETTINGS_CAPABILITY: &str = "host_settings_v1";
pub const DEVICE_PRESENTATION_CAPABILITY: &str = "device_presentation_v1";
pub const CONNECTIONS_CAPABILITY: &str = "connections_v1";
pub const CONNECTION_RELAY_CAPABILITY: &str = "connection_relay_v1";
pub const WORK_CAPABILITY: &str = "work_v1";
pub const REVIEW_MARKS_CAPABILITY: &str = "review_marks_v1";
pub const DESKTOP_FENCE_CAPABILITY: &str = "desktop_fence_v1";
pub const ACTIVATION_CAPABILITY: &str = "stage4_activation_v1";
pub const STAGE6_TRANSFER_CAPABILITY: &str = "stage6_transfer_v1";
pub const WORK_DATA_MOVED_CAPABILITY: &str = "stage6_rfl_active";
pub const BROWSER_DATA_MOVED_CAPABILITY: &str = "stage6_b_active";
pub const PANE_RECEIPTS_MOVED_CAPABILITY: &str = "stage6_q_active";

/// The diagnostic an older local client gets once a handoff it does not
/// name is active. Released apps recognise the refusal by this exact prefix,
/// so it never changes; [`update_app_text`] is what this app shows.
pub const UPDATE_APP: &str =
    "Update app: this GitTerm is older than the settings its agent now keeps";
/// Shown when the floor file exists but cannot be read; never "Update app".
pub const AGENT_UNAVAILABLE: &str = "Agent unavailable";

/// The header value naming `stores`.
pub fn stores_header_value(stores: &[&str]) -> String {
    stores.join(",")
}

/// The handoffs a `gitterm-stage4-stores` value names. Unknown names are
/// kept: they can only make a client look newer, never older.
pub fn parse_stores(value: &str) -> BTreeSet<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Active handoffs that `named` does not include, in sorted order.
pub fn missing(active: &BTreeSet<String>, named: &BTreeSet<String>) -> Vec<String> {
    active.difference(named).cloned().collect()
}

/// The refusal for a client that does not name every active handoff.
pub fn refusal(missing: &[String]) -> String {
    format!("{UPDATE_APP} (missing: {})", missing.join(","))
}

/// The refusal as the app shows it.
pub fn update_app_text(missing: &[String]) -> String {
    refusal(missing).replacen("Update app:", "Update GitTerm:", 1)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FloorFile {
    pub schema: u32,
    pub active: BTreeSet<String>,
}

/// Read the floor file. A missing file is an empty floor. Anything else
/// that cannot be read or parsed is an error the caller must not treat as
/// "no handoff active".
pub fn read_floor(agent_root: &Path) -> Result<BTreeSet<String>, String> {
    let path = agent_root.join(FLOOR_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(error) => return Err(format!("read {}: {error}", path.display())),
    };
    let file: FloorFile = serde_json::from_slice(&bytes)
        .map_err(|error| format!("parse {}: {error}", path.display()))?;
    if file.schema != FLOOR_SCHEMA {
        return Err(format!(
            "{} has unsupported schema {}",
            path.display(),
            file.schema
        ));
    }
    Ok(file.active)
}

/// What a launcher may do while the agent is down.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LauncherFloor {
    /// Every active handoff is named by this build.
    Mount,
    /// Show "Update GitTerm": these active handoffs are not named.
    UpdateApp { missing: Vec<String> },
    /// The floor file exists but cannot be read; mount nothing.
    AgentUnavailable { reason: String },
}

/// The launcher check: read-only, never creates or repairs the file.
pub fn launcher_check(agent_root: &Path, named: &[&str]) -> LauncherFloor {
    match read_floor(agent_root) {
        Ok(active) => {
            let named = named.iter().map(|name| (*name).to_owned()).collect();
            let missing = missing(&active, &named);
            if missing.is_empty() {
                LauncherFloor::Mount
            } else {
                LauncherFloor::UpdateApp { missing }
            }
        }
        Err(reason) => LauncherFloor::AgentUnavailable { reason },
    }
}

/// Handoff P's source files in a GPUI root besides `layout-*.json`.
pub const GPUI_SOURCE_NAMES: [&str; 4] = [
    "workspace-identities.json",
    "remote-workspace-views.json",
    "live-source.json",
    "live-activation.json",
];

/// Whether `name`, directly in a GPUI root, is one of handoff P's sources.
pub fn is_gpui_source(name: &str) -> bool {
    GPUI_SOURCE_NAMES.contains(&name)
        || name
            .strip_prefix("layout-")
            .is_some_and(|rest| rest.ends_with(".json"))
}

/// One P source file as `ActivateDesktopState` lists it (plan §2.2, GPUI
/// root fence): the GPUI reads these under its lifetime lease and the agent
/// requires the same digests before it imports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuiSourceFile {
    pub name: String,
    pub size: u64,
    pub modified_unix_nanos: i64,
    pub sha256: String,
}

/// Every P source file directly in `root`, sorted by name. A missing root
/// has none; entries that are not regular files are skipped (the import
/// refuses them itself).
pub fn gpui_source_files(root: &Path) -> io::Result<Vec<GpuiSourceFile>> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
        Err(error) => return Err(error),
    };
    let mut files = vec![];
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_gpui_source(&name) || !entry.file_type()?.is_file() {
            continue;
        }
        let path = entry.path();
        let bytes = std::fs::read(&path)?;
        let modified = std::fs::symlink_metadata(&path)?.modified()?;
        let modified_unix_nanos = modified
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| i64::try_from(since.as_nanos()).unwrap_or(i64::MAX))
            .unwrap_or(0);
        files.push(GpuiSourceFile {
            name,
            size: bytes.len() as u64,
            modified_unix_nanos,
            sha256: ring::digest::digest(&ring::digest::SHA256, &bytes)
                .as_ref()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        });
    }
    files.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpui_source_files_lists_only_p_sources() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("layout-a.json"), b"{}").unwrap();
        std::fs::write(dir.path().join("live-source.json"), b"\"/x\"").unwrap();
        std::fs::write(dir.path().join("local-workspaces.json"), b"[]").unwrap();
        std::fs::write(dir.path().join("layout-b.txt"), b"x").unwrap();
        let files = gpui_source_files(dir.path()).unwrap();
        let names: Vec<_> = files.iter().map(|file| file.name.as_str()).collect();
        assert_eq!(names, ["layout-a.json", "live-source.json"]);
        assert_eq!(files[0].size, 2);
        assert_eq!(files[0].sha256.len(), 64);
        assert!(gpui_source_files(&dir.path().join("missing"))
            .unwrap()
            .is_empty());
    }

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn parse_ignores_blanks_and_keeps_unknown_names() {
        assert_eq!(parse_stores(" d, p,,zz "), set(&["d", "p", "zz"]));
        assert!(parse_stores("").is_empty());
    }

    #[test]
    fn floor_refuses_unnamed() {
        let active = set(&["x"]);
        assert_eq!(missing(&active, &set(&[])), vec!["x".to_string()]);
        assert!(missing(&active, &set(&["x"])).is_empty());
        assert!(missing(&active, &set(&["x", "y"])).is_empty());
    }

    #[test]
    fn launcher_mounts_without_a_floor_file() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(launcher_check(dir.path(), &[]), LauncherFloor::Mount);
    }

    #[test]
    fn launcher_refuses_unknown_active_handoffs() {
        let dir = tempfile::tempdir().unwrap();
        let file = FloorFile {
            schema: FLOOR_SCHEMA,
            active: set(&["d", "q"]),
        };
        std::fs::write(
            dir.path().join(FLOOR_FILE),
            serde_json::to_vec(&file).unwrap(),
        )
        .unwrap();
        assert_eq!(
            launcher_check(dir.path(), &["d"]),
            LauncherFloor::UpdateApp {
                missing: vec!["q".into()]
            }
        );
        assert_eq!(
            launcher_check(dir.path(), &["d", "q"]),
            LauncherFloor::Mount
        );
    }

    #[test]
    fn floor_file_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FLOOR_FILE);
        // Truncated.
        std::fs::write(&path, b"{\"schema\":1,\"act").unwrap();
        assert!(matches!(
            launcher_check(dir.path(), &HANDOFFS),
            LauncherFloor::AgentUnavailable { .. }
        ));
        // Unknown schema.
        std::fs::write(&path, b"{\"schema\":9,\"active\":[]}").unwrap();
        assert!(matches!(
            launcher_check(dir.path(), &[]),
            LauncherFloor::AgentUnavailable { .. }
        ));
        // Unreadable: a directory in its place.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(matches!(
            launcher_check(dir.path(), &[]),
            LauncherFloor::AgentUnavailable { .. }
        ));
    }
}
