//! Saved remote identity and opaque workspace location; no credential IO.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAgentConfig {
    pub id: String,
    pub name: String,
    pub endpoint: String,
    pub auth: RemoteAgentAuthConfig,
    /// Shell command for plain sessions; run via `/bin/sh -lc` on the
    /// remote. Defaults to a login zsh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_command: Option<String>,
    /// Launch commands per agent-preset name (lowercased), e.g.
    /// {"claude": "/Users/me/.local/bin/claude"}. Unlisted presets fall
    /// back to their lowercase name on the remote PATH.
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub session_commands: std::collections::HashMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RemoteAgentAuthConfig {
    Token { token_ref: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkspaceLocationConfig {
    Local {
        root: String,
    },
    RemoteAgent {
        remote_id: String,
        workspace_id: String,
        root: String,
    },
}

/// `remote-agents.json` in the desktop config dir: the user-maintained list
/// of remote agents. Both desktop hosts share the connect-form writer.
pub const REMOTE_AGENTS_FILE: &str = "remote-agents.json";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RemoteAgentsFile {
    #[serde(default)]
    pub remote_agents: Vec<RemoteAgentConfig>,
}

/// Add `agent` unless one with its id is already known: the first source
/// read wins (remote-agents.json before workspaces.json's copy).
pub fn push_remote_agent_config(
    definitions: &mut Vec<RemoteAgentConfig>,
    agent: RemoteAgentConfig,
) {
    if !definitions.iter().any(|existing| existing.id == agent.id) {
        definitions.push(agent);
    }
}

/// The configured remotes in the order Iced builds them at startup:
/// remote-agents.json, then those saved in workspaces.json.
pub fn configured_remote_agents(
    remote_agents_file: Option<RemoteAgentsFile>,
    workspaces_file: &[RemoteAgentConfig],
) -> Vec<RemoteAgentConfig> {
    let mut agents = Vec::new();
    for agent in remote_agents_file
        .into_iter()
        .flat_map(|file| file.remote_agents)
        .chain(workspaces_file.iter().cloned())
    {
        push_remote_agent_config(&mut agents, agent);
    }
    agents
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(id: &str, name: &str) -> RemoteAgentConfig {
        RemoteAgentConfig {
            id: id.into(),
            name: name.into(),
            endpoint: format!("http://{id}:7777"),
            auth: RemoteAgentAuthConfig::Token {
                token_ref: format!("env:{id}"),
            },
            shell_command: None,
            session_commands: Default::default(),
        }
    }

    #[test]
    fn remote_agents_file_wins_and_workspaces_copies_append_in_order() {
        let file = RemoteAgentsFile {
            remote_agents: vec![agent("a", "From file"), agent("b", "B")],
        };
        let saved = [agent("a", "Stale copy"), agent("c", "C")];
        let agents = configured_remote_agents(Some(file), &saved);
        let names: Vec<_> = agents.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["From file", "B", "C"]);
        assert_eq!(configured_remote_agents(None, &saved).len(), 2);
    }
}

/// P3 per-Mac switch in `~/.config/gitterm-v6-agent/config.json` (the agent
/// config root, never desktop settings). Missing file/field means off. This
/// accessor performs no writes and confers no task-lock ownership by itself.
/// No runtime behavior consumes it until the P3 host/mirror slices are installed.
pub fn agent_owns_tasks(config_path: &std::path::Path) -> Result<bool, String> {
    #[derive(Default, Deserialize)]
    struct TaskOwnership {
        #[serde(default)]
        agent_owns_tasks: bool,
    }
    read_agent_ownership::<TaskOwnership>(config_path).map(|config| config.agent_owns_tasks)
}

/// Configured phone ownership survives an unavailable agent or failed handshake.
pub fn agent_owns_phone_host(config_path: &std::path::Path) -> Result<bool, String> {
    #[derive(Default, Deserialize)]
    struct PhoneOwnership {
        phone_addr: Option<String>,
    }
    read_agent_ownership::<PhoneOwnership>(config_path)
        .map(|config| config.phone_addr.as_deref().map(str::trim) == Some("app"))
}

fn read_agent_ownership<T: serde::de::DeserializeOwned + Default>(
    config_path: &std::path::Path,
) -> Result<T, String> {
    let bytes = match std::fs::read(config_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(T::default()),
        Err(error) => {
            return Err(format!(
                "read agent config {}: {error}",
                config_path.display()
            ))
        }
    };
    serde_json::from_slice::<T>(&bytes).map_err(|error| {
        format!(
            "invalid agent config {} at {}:{}",
            config_path.display(),
            error.line(),
            error.column()
        )
    })
}

#[cfg(test)]
mod task_ownership_tests {
    use super::*;
    #[test]
    fn phone_ownership_requires_app_and_rejects_invalid_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert!(!agent_owns_phone_host(&path).unwrap());
        for value in ["{}", r#"{"phone_addr":null}"#, r#"{"phone_addr":"off"}"#] {
            std::fs::write(&path, value).unwrap();
            assert!(!agent_owns_phone_host(&path).unwrap());
        }
        std::fs::write(&path, r#"{"phone_addr":" app "}"#).unwrap();
        assert!(agent_owns_phone_host(&path).unwrap());
        std::fs::write(&path, r#"{"phone_addr":123}"#).unwrap();
        assert!(agent_owns_phone_host(&path).is_err());
        assert!(!agent_owns_tasks(&path).unwrap());
    }

    #[test]
    fn ownership_is_off_by_default_and_invalid_config_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert!(!agent_owns_tasks(&path).unwrap());
        for json in [
            "{}",
            r#"{"bind_addr":"127.0.0.1:8797"}"#,
            r#"{"agent_owns_tasks":false}"#,
        ] {
            std::fs::write(&path, json).unwrap();
            assert!(!agent_owns_tasks(&path).unwrap());
        }
        std::fs::write(&path, r#"{"agent_owns_tasks":true}"#).unwrap();
        assert!(agent_owns_tasks(&path).unwrap());
        std::fs::write(&path, r#"{"agent_owns_tasks":"secret-input"}"#).unwrap();
        assert!(!agent_owns_tasks(&path)
            .unwrap_err()
            .contains("secret-input"));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            r#"{"agent_owns_tasks":"secret-input"}"#
        );
    }
}
