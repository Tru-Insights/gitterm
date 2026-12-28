use std::io::{self, Read};

use prost::Message as _;
use ring::digest::{Context, SHA256};
use tonic::{Code, Status};

use super::protocol::v6::{AgentActivity, AgentUpdateError};

pub const GPUI_CLAIM_CAPABILITY: &str = "gpui_claim_v1";
pub const GPUI_ALREADY_RUNNING: &str = "GPUI_ALREADY_RUNNING";
pub const GPUI_ALREADY_RUNNING_MESSAGE: &str = "GitTerm is already running";

struct GpuiHeaders {
    instance: tonic::metadata::MetadataValue<tonic::metadata::Ascii>,
    root: tonic::metadata::MetadataValue<tonic::metadata::Ascii>,
    pid: tonic::metadata::MetadataValue<tonic::metadata::Ascii>,
}

static GPUI: std::sync::RwLock<Option<GpuiHeaders>> = std::sync::RwLock::new(None);

/// Set the process's root before opening any local-owner connection.
pub fn set_gpui_root(preview: Option<&std::path::Path>) {
    static INSTANCE: std::sync::OnceLock<uuid::Uuid> = std::sync::OnceLock::new();
    let root = preview.map_or_else(
        || "live".into(),
        |root| {
            format!(
                "preview:{}",
                percent_encoding::percent_encode(
                    root.as_os_str().as_encoded_bytes(),
                    percent_encoding::NON_ALPHANUMERIC
                )
            )
        },
    );
    *GPUI.write().unwrap() = Some(GpuiHeaders {
        instance: INSTANCE
            .get_or_init(uuid::Uuid::new_v4)
            .to_string()
            .parse()
            .unwrap(),
        root: root.parse().unwrap(),
        pid: std::process::id().to_string().parse().unwrap(),
    });
}

pub(super) fn gpui_headers(metadata: &mut tonic::metadata::MetadataMap) {
    if let Some(gpui) = GPUI.read().unwrap().as_ref() {
        metadata.insert(super::metadata::GPUI_INSTANCE, gpui.instance.clone());
        metadata.insert(super::metadata::GPUI_ROOT, gpui.root.clone());
        metadata.insert(super::metadata::LOCAL_DESKTOP_PID, gpui.pid.clone());
    }
}

pub fn other_gpui_pid(status: &Status) -> Option<i32> {
    if status.code() != Code::FailedPrecondition || status.message() != GPUI_ALREADY_RUNNING {
        return None;
    }
    std::str::from_utf8(status.details()).ok()?.parse().ok()
}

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
