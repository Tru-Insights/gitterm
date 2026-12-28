//! Private stdin/stdout bootstrap between the desktop and its Preview agent.
use serde::{Deserialize, Serialize};
use std::{net::SocketAddr, path::PathBuf};

pub const PREVIEW_AGENT_CAPABILITY: &str = "preview_agent_v1";

pub const MAX_BOOTSTRAP_LINE: usize = 8_192;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ToolEndpoint {
    pub endpoint: String,
    pub token: String,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewTools {
    pub task: Option<ToolEndpoint>,
    pub browser: Option<ToolEndpoint>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewEndpoint {
    pub addr: SocketAddr,
    pub workspace_uid: String,
    pub token_file: PathBuf,
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
pub enum PreviewStartup {
    Ready(PreviewEndpoint),
    Failed { error: String },
}
