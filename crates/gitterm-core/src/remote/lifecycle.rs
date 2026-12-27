use std::io::{self, Read};

use prost::Message as _;
use ring::digest::{Context, SHA256};
use tonic::{Code, Status};

use super::protocol::v6::{AgentActivity, AgentUpdateError};

pub const PACKAGE_FAILED_BEFORE: &str = "package_failed_before";
pub const CHECKED_UPDATE: &str = "checked_agent_update_v1";
pub const UPDATE_ACTIVITY_CHANGED: &str = "update_activity_changed";
pub const UPDATE_ACTIVITY_CHANGED_MESSAGE: &str =
    "Open work changed. Choose Update now again to review what will close.";

pub fn activity_within_confirmation(current: &AgentActivity, shown: &AgentActivity) -> bool {
    current.chats_busy <= shown.chats_busy
        && current.chats_awaiting_input <= shown.chats_awaiting_input
        && current.workers <= shown.workers
        && current.runs <= shown.runs
        && current.delegations_open <= shown.delegations_open
        && current.terminals <= shown.terminals
        && current.preview_agents <= shown.preview_agents
}

pub fn fingerprint(mut binary: impl Read) -> io::Result<String> {
    let mut digest = Context::new(&SHA256);
    let mut buffer = [0; 64 * 1024];
    loop {
        let read = binary.read(&mut buffer)?;
        if read == 0 {
            return Ok(hex(digest.finish().as_ref()));
        }
        digest.update(&buffer[..read]);
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(output, "{byte:02x}").expect("writing into a String cannot fail");
    }
    output
}

pub fn automatic_id(from: &str, to: &str, hash: &str) -> String {
    let identity = format!("{from}\0{to}\0{hash}");
    format!(
        "auto:{}",
        hex(ring::digest::digest(&SHA256, identity.as_bytes()).as_ref())
    )
}

pub fn update_refusal(error: &AgentUpdateError) -> Status {
    let description = format!("{} {}: {}", error.code, error.sha256, error.detail);
    Status::with_details(
        Code::FailedPrecondition,
        description,
        error.encode_to_vec().into(),
    )
}

pub fn decode_update_refusal(status: &Status) -> Option<AgentUpdateError> {
    (status.code() == Code::FailedPrecondition && !status.details().is_empty())
        .then(|| AgentUpdateError::decode(status.details()).ok())
        .flatten()
}
