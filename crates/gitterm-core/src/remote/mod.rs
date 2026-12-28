//! Remote identity DTOs and optional neutral transport/source adapters.
#[cfg(feature = "runtime")]
mod artifacts;
#[cfg(feature = "runtime")]
pub use artifacts::{
    ARTIFACT_HTML_LIMIT, IMAGE_INPUT_CHUNK, IMAGE_INPUT_LIMIT, IMAGE_STREAM_CAPABILITY,
    IMAGE_UNARY_INPUT_LIMIT,
};
#[cfg(feature = "runtime")]
pub mod attention;
#[cfg(feature = "runtime")]
pub mod catalog;
#[cfg(feature = "runtime")]
pub mod client;
pub mod config;
#[cfg(feature = "runtime")]
pub mod connect;
#[cfg(feature = "runtime")]
pub mod connection_snapshot;
#[cfg(feature = "runtime")]
pub mod content;
#[cfg(feature = "runtime")]
pub mod find;
pub mod folders;
#[cfg(feature = "runtime")]
pub mod launch;
#[cfg(feature = "runtime")]
pub mod lifecycle;
#[cfg(feature = "runtime")]
pub mod local_owner;
pub mod metadata;
pub mod phone_panel;
#[cfg(all(feature = "runtime", unix))]
pub mod preview_chat;
#[cfg(feature = "runtime")]
pub mod protocol;
#[cfg(feature = "runtime")]
pub mod repo;
#[cfg(feature = "runtime")]
pub mod source;
#[cfg(feature = "runtime")]
pub mod ssh_sessions;
#[cfg(feature = "runtime")]
pub mod stage4_client;
pub mod state;
#[cfg(any(all(test, feature = "runtime"), feature = "agent-connection-secrets"))]
pub mod token;

#[cfg(any(feature = "agent-host", all(test, feature = "runtime")))]
pub mod phone;

#[cfg(feature = "runtime")]
pub mod task_host_link;

#[cfg(all(test, feature = "runtime"))]
mod task_contract_tests;

#[cfg(all(test, feature = "runtime"))]
use self::protocol::v6 as wire;
#[cfg(all(test, feature = "runtime"))]
#[path = "../../../../tests/support/remote_fixture.rs"]
mod test_fixture;
