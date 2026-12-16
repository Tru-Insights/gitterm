use super::config::{RemoteAgentAuthConfig, RemoteAgentConfig};
use super::protocol::v6::ConnectionRow;

/// Project only launch settings and identity from the redacted connection row.
/// The empty authentication ref is for compatibility with existing consumers
/// of the saved identity DTO. The relay selects the credential on the agent.
pub fn remote(row: &ConnectionRow) -> Result<RemoteAgentConfig, serde_json::Error> {
    #[derive(serde::Deserialize)]
    struct LaunchFields {
        shell_command: Option<String>,
        #[serde(default)]
        session_commands: std::collections::HashMap<String, String>,
    }
    let fields: LaunchFields = serde_json::from_str(&row.json)?;
    Ok(RemoteAgentConfig {
        id: row.id.clone(),
        name: row.name.clone(),
        endpoint: row.endpoint.clone(),
        auth: RemoteAgentAuthConfig::Token {
            token_ref: String::new(),
        },
        shell_command: fields.shell_command,
        session_commands: fields.session_commands,
    })
}
