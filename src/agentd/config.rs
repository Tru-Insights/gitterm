use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub const AGENT_CONFIG_DIR_NAME: &str = "gitterm-v6-agent";
pub const AGENT_SERVICE_LABEL: &str = "com.cree8.gitterm.v6.agent";
/// Bundle builds include a sortable source revision after the package version.
pub const AGENT_VERSION: &str = match option_env!("GITTERM_V6_AGENT_BUILD_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

pub const AGENT_TOKEN_SERVICE: &str = "gitterm-v6-agent";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentConfigFile {
    #[serde(default, skip_serializing_if = "is_false")]
    pub phone_allow_auto_mode: bool,
    /// P3 opt-in. S0 defines storage only; ownership still requires the task lock.
    #[serde(default, skip_serializing_if = "is_false")]
    pub agent_owns_tasks: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bind_addr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    // Validate MCP settings only when starting the recoverable task host.
    pub task_mcp_bind_addr: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_mcp_bind_addr: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Off by default. "app" takes over the desktop phone listener; an explicit
    /// socket address is useful for isolated hosts. Restart to change ownership.
    pub phone_addr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apns: Option<ApnsConfig>,
}

pub use gitterm_core::remote::phone::ApnsConfig;

fn is_false(value: &bool) -> bool {
    !*value
}

impl AgentConfigFile {
    pub(super) fn phone_allows_auto(path: &std::path::Path) -> bool {
        match Self::load_from_path(path) {
            Ok(config) => config.is_some_and(|config| config.phone_allow_auto_mode),
            Err(error) => {
                eprintln!("[phone] auto mode disabled: {error}");
                false
            }
        }
    }

    pub(super) fn mcp_addresses(
        &self,
    ) -> Result<(std::net::SocketAddr, std::net::SocketAddr), String> {
        fn parse(
            key: &str,
            value: Option<&serde_json::Value>,
            default: &str,
        ) -> Result<std::net::SocketAddr, String> {
            let value = match value {
                Some(value) => value.as_str().ok_or_else(|| {
                    format!("invalid agent {key}: expected a loopback socket address string")
                })?,
                None => default,
            };
            let address: std::net::SocketAddr = value
                .parse()
                .map_err(|_| format!("invalid agent {key}: expected a loopback socket address"))?;
            if !address.ip().is_loopback() || address.port() == 0 {
                return Err(format!(
                    "invalid agent {key}: expected loopback with a nonzero port"
                ));
            }
            Ok(address)
        }
        Ok((
            parse(
                "task_mcp_bind_addr",
                self.task_mcp_bind_addr.as_ref(),
                "127.0.0.1:8798",
            )?,
            parse(
                "browser_mcp_bind_addr",
                self.browser_mcp_bind_addr.as_ref(),
                "127.0.0.1:8799",
            )?,
        ))
    }

    pub fn file_path() -> PathBuf {
        Self::file_path_under(&dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")))
    }

    /// The agent's config dir (`~/.config/gitterm-v6-agent`), which also
    /// holds its paired phones. `None` without a home directory.
    pub fn dir() -> Option<PathBuf> {
        dirs::home_dir().map(|home| Self::dir_under(&home))
    }

    fn dir_under(home: &std::path::Path) -> PathBuf {
        home.join(".config").join(AGENT_CONFIG_DIR_NAME)
    }

    fn file_path_under(home: &std::path::Path) -> PathBuf {
        Self::dir_under(home).join("config.json")
    }

    pub fn load() -> Result<Option<Self>, String> {
        Self::load_from_path(&Self::file_path())
    }

    pub fn load_from_path(path: &std::path::Path) -> Result<Option<Self>, String> {
        let contents = match std::fs::read_to_string(path) {
            Ok(contents) => contents,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(format!(
                    "could not read agent config {}: {err}",
                    path.display()
                ))
            }
        };
        serde_json::from_str(&contents).map(Some).map_err(|err| {
            // Parser diagnostics can echo credential input; report only its location.
            format!(
                "invalid agent config {} at line {}, column {}",
                path.display(),
                err.line(),
                err.column()
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tru150_mcp_addresses_require_loopback_and_nonzero_ports() {
        let defaults = AgentConfigFile::default().mcp_addresses().unwrap();
        assert_eq!(defaults.0.to_string(), "127.0.0.1:8798");
        assert_eq!(defaults.1.to_string(), "127.0.0.1:8799");
        for key in ["task_mcp_bind_addr", "browser_mcp_bind_addr"] {
            for value in ["0.0.0.0:8798", "[::]:8799", "127.0.0.1:0", "invalid"] {
                let config: AgentConfigFile =
                    serde_json::from_value(serde_json::json!({key:value})).unwrap();
                let error = config.mcp_addresses().unwrap_err();
                assert!(error.contains(key));
                assert!(!error.contains("invalid agent invalid"));
            }
        }
    }

    #[test]
    fn incomplete_apns_configuration_fails_instead_of_being_disabled_silently() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert!(AgentConfigFile::load_from_path(&path).unwrap().is_none());
        std::fs::write(&path, r#"{"apns":{"p8_path":"fixture.p8"}}"#).unwrap();
        assert!(AgentConfigFile::load_from_path(&path)
            .unwrap_err()
            .contains("invalid agent config"));
        std::fs::write(&path, r#"{"apns":"private credential input"}"#).unwrap();
        assert!(!AgentConfigFile::load_from_path(&path)
            .unwrap_err()
            .contains("private credential input"));
    }

    #[test]
    fn task_ownership_defaults_off_and_survives_config_save() {
        let config: AgentConfigFile = serde_json::from_str("{}").unwrap();
        assert!(!config.agent_owns_tasks);
        assert!(serde_json::to_value(config)
            .unwrap()
            .get("agent_owns_tasks")
            .is_none());
        let config: AgentConfigFile = serde_json::from_str(r#"{"agent_owns_tasks":true}"#).unwrap();
        assert!(serde_json::to_value(config).unwrap()["agent_owns_tasks"]
            .as_bool()
            .unwrap());
    }

    #[test]
    fn old_agent_config_has_no_apns_configuration() {
        let config: AgentConfigFile =
            serde_json::from_str(r#"{"bind_addr":"127.0.0.1:8797","agent_name":"fixture"}"#)
                .unwrap();
        assert!(config.apns.is_none());
    }

    #[test]
    fn agent_config_is_isolated_from_v5() {
        let path = AgentConfigFile::file_path_under(std::path::Path::new("/test-home"));
        assert_eq!(
            path,
            PathBuf::from("/test-home/.config/gitterm-v6-agent/config.json")
        );
        assert_ne!(
            path,
            PathBuf::from("/test-home/.config/gitterm-v5-agent/config.json")
        );
        assert_eq!(AGENT_SERVICE_LABEL, "com.cree8.gitterm.v6.agent");
        assert_eq!(AGENT_TOKEN_SERVICE, "gitterm-v6-agent");
        assert_ne!(AGENT_SERVICE_LABEL, "com.cree8.gitterm.v5.agent");
        assert_ne!(AGENT_TOKEN_SERVICE, "gitterm-v5-agent");
    }
}
