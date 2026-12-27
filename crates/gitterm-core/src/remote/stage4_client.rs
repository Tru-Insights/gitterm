//! The desktop half of device enrollment and the Stage 4 client (TRU-150,
//! slice 2 part C).
//!
//! The client dials the agent's local-owner listener (`local-owner-addr`)
//! with the agent root's `token` through `local_owner::channel`, so every
//! connection runs the mutual proof. It trusts one installation ID: the
//! first one it sees is recorded, and any other is refused until the owner
//! explicitly trusts it (device identity design, "A different ID requires
//! explicit local trust setup"). Its device secret is saved in the vault
//! (the login Keychain in the app) under that installation ID before
//! `EnrollDevice` is called, so a lost reply is retried with the same
//! request ID and secret. Every Stage 4 call carries the device proof and
//! the names of the handoffs this build has cut over to.
//!
//! This is a second channel beside the existing bearer one; nothing on the
//! bearer path changes.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tonic::metadata::{Ascii, MetadataValue};
use tonic::transport::Channel;
use tonic::{Request, Status};

use super::local_owner::{self, DESKTOP_IDENTITY_SETUP_CAPABILITY, DEVICE_METADATA};
use super::protocol::v6 as pb;
use crate::stage4;

/// Vault account holding the installation ID this desktop trusts.
pub const TRUSTED_ACCOUNT: &str = "trusted-installation";
/// The agent root's owner token file (mode 0600).
pub const TOKEN_FILE: &str = "token";

/// A small non-syncing secret store, keyed by account. The app uses the
/// login Keychain; tests use [`MemoryVault`].
pub trait DeviceVault: Send + Sync {
    fn read(&self, account: &str) -> Result<Option<Vec<u8>>, String>;
    fn write(&self, account: &str, value: &[u8]) -> Result<(), String>;
    fn delete(&self, account: &str) -> Result<(), String>;
}

#[derive(Default)]
pub struct MemoryVault(Mutex<HashMap<String, Vec<u8>>>);

impl DeviceVault for MemoryVault {
    fn read(&self, account: &str) -> Result<Option<Vec<u8>>, String> {
        Ok(self.0.lock().expect("vault poisoned").get(account).cloned())
    }
    fn write(&self, account: &str, value: &[u8]) -> Result<(), String> {
        self.0
            .lock()
            .expect("vault poisoned")
            .insert(account.to_owned(), value.to_vec());
        Ok(())
    }
    fn delete(&self, account: &str) -> Result<(), String> {
        self.0.lock().expect("vault poisoned").remove(account);
        Ok(())
    }
}

/// The saved enrollment for one installation. `device_id` is empty while
/// the enrollment's reply has not been seen.
#[derive(Clone, Serialize, Deserialize)]
struct DeviceCredential {
    request_id: String,
    /// Base64url, unpadded.
    secret: String,
    #[serde(default)]
    device_id: String,
}

impl DeviceCredential {
    fn secret_bytes(&self) -> Result<Vec<u8>, Stage4Error> {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(&self.secret)
            .map_err(|_| Stage4Error::Vault("the saved device secret is malformed".into()))
    }
}

#[derive(Debug)]
pub enum Stage4Error {
    /// The owner's endpoint is absent, refused the connection, or timed out.
    AgentUnavailable(String),
    /// The endpoint or the proof did not meet the local-owner contract.
    AgentDown(String),
    /// The agent presents another installation than the one trusted.
    NewInstallation {
        trusted: String,
        offered: String,
    },
    /// The agent root's installation binding needs the owner's setup.
    SetupRequired,
    /// This build is older than the agent's active handoffs.
    UpdateApp(String),
    Vault(String),
    Rpc(Box<Status>),
}

impl std::fmt::Display for Stage4Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AgentDown(reason) | Self::AgentUnavailable(reason) => {
                write!(f, "This Mac's agent is not available: {reason}")
            }
            Self::NewInstallation { .. } => f.write_str(
                "This Mac's agent has a new installation ID. Trust it only if you reinstalled or restored the agent.",
            ),
            Self::SetupRequired => f.write_str(
                "This Mac's agent needs its installation set up again (its root was copied or restored).",
            ),
            Self::UpdateApp(message) => f.write_str(message),
            Self::Vault(reason) => write!(f, "Keychain: {reason}"),
            Self::Rpc(status) => write!(f, "{}", status.message()),
        }
    }
}

impl std::error::Error for Stage4Error {}

impl Stage4Error {
    /// A conflict: the expected revision no longer matches.
    pub fn conflict(message: &str) -> Self {
        Self::Rpc(Box::new(Status::aborted(message)))
    }

    pub fn is_conflict(&self) -> bool {
        matches!(self, Self::Rpc(status) if status.code() == tonic::Code::Aborted)
    }

    /// The device was revoked or its proof refused.
    pub fn is_revoked(&self) -> bool {
        matches!(self, Self::Rpc(status) if status.code() == tonic::Code::Unauthenticated)
    }

    /// The agent is down or not answering.
    pub fn is_unavailable(&self) -> bool {
        match self {
            Self::AgentDown(_) | Self::AgentUnavailable(_) => true,
            Self::Rpc(status) => status.code() == tonic::Code::Unavailable,
            _ => false,
        }
    }

    pub fn is_startup_unavailable(&self) -> bool {
        match self {
            Self::AgentUnavailable(_) => true,
            Self::Rpc(status) => {
                status.code() == tonic::Code::Unavailable
                    && status.message() != stage4::AGENT_UNAVAILABLE
            }
            _ => false,
        }
    }

    fn owner_transport(error: tonic::transport::Error) -> Self {
        if local_owner::transport_unavailable(&error) {
            Self::AgentUnavailable(error.to_string())
        } else {
            Self::AgentDown(error.to_string())
        }
    }
}

impl From<Status> for Stage4Error {
    fn from(status: Status) -> Self {
        if status.code() == tonic::Code::FailedPrecondition
            && status.message().starts_with(stage4::UPDATE_APP)
        {
            Self::UpdateApp(status.message().to_owned())
        } else {
            Self::Rpc(Box::new(status))
        }
    }
}

/// Where the local agent's owner listener is, and its owner token.
#[derive(Clone)]
pub struct LocalAgent {
    pub address: SocketAddr,
    token: String,
    root: Option<std::path::PathBuf>,
}

impl LocalAgent {
    pub(super) fn token(&self) -> &str {
        &self.token
    }

    async fn owner_channel(
        &self,
        installation: Option<String>,
    ) -> Result<Channel, tonic::transport::Error> {
        if let Some(root) = &self.root {
            local_owner::channel_at_root(root, installation).await
        } else {
            local_owner::channel(self.address, self.token.clone(), installation).await
        }
    }

    pub fn new(address: SocketAddr, token: String) -> Self {
        Self {
            address,
            token,
            root: None,
        }
    }

    /// Read `local-owner-addr` and `token` from the agent root. A missing
    /// address file means the agent (or its owner listener) is down.
    pub fn read(agent_root: &Path) -> Result<Self, Stage4Error> {
        let address_path = agent_root.join(local_owner::ADDRESS_FILE);
        let address = std::fs::read_to_string(&address_path)
            .map_err(|error| {
                let message = format!("read {}: {error}", address_path.display());
                if error.kind() == std::io::ErrorKind::NotFound {
                    Stage4Error::AgentUnavailable(message)
                } else {
                    Stage4Error::AgentDown(message)
                }
            })?
            .trim()
            .parse::<SocketAddr>()
            .map_err(|_| {
                Stage4Error::AgentDown(format!("{} is malformed", address_path.display()))
            })?;
        if !address.ip().is_loopback() {
            return Err(Stage4Error::AgentDown(
                "the owner listener is not on loopback".into(),
            ));
        }
        let token_path = agent_root.join(TOKEN_FILE);
        let token = std::fs::read_to_string(&token_path)
            .map_err(|error| {
                Stage4Error::AgentDown(format!("read {}: {error}", token_path.display()))
            })?
            .trim()
            .to_owned();
        Ok(Self {
            address,
            token,
            root: Some(agent_root.to_owned()),
        })
    }
}

/// Headers every Stage 4 call carries.
#[derive(Clone)]
pub struct Stage4Headers {
    device: Option<MetadataValue<Ascii>>,
    stores: MetadataValue<Ascii>,
}

impl Stage4Headers {
    pub(super) fn new(stores: &[&str], device: Option<MetadataValue<Ascii>>) -> Self {
        Self {
            device,
            stores: stage4::stores_header_value(stores)
                .parse()
                .expect("handoff names are valid ASCII metadata"),
        }
    }

    fn apply<T>(&self, mut request: Request<T>) -> Request<T> {
        self.apply_to(&mut request);
        request
    }

    pub(super) fn apply_to<T>(&self, request: &mut Request<T>) {
        let metadata = request.metadata_mut();
        metadata.insert(
            stage4::REQUEST_CAPABILITY,
            MetadataValue::from_static(stage4::REQUEST_VERSION),
        );
        metadata.insert(stage4::STORES_HEADER, self.stores.clone());
        super::lifecycle::gpui_headers(metadata);
        if let Some(device) = &self.device {
            metadata.insert(DEVICE_METADATA, device.clone());
        }
    }
}

/// An enrolled desktop's connection to the local agent.
#[derive(Clone)]
pub struct Stage4Session {
    channel: Channel,
    headers: Stage4Headers,
    pub installation_id: String,
    pub device_id: String,
    pub capabilities: Vec<String>,
}

fn new_request_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn handshake_request() -> pb::HandshakeRequest {
    pb::HandshakeRequest {
        client_name: "GitTerm V6 desktop".into(),
        client_version: env!("CARGO_PKG_VERSION").into(),
        protocol_version: super::client::PROTOCOL_VERSION,
    }
}

async fn handshake(
    channel: Channel,
    headers: &Stage4Headers,
) -> Result<pb::HandshakeResponse, Stage4Error> {
    Ok(
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            pb::git_term_agent_client::GitTermAgentClient::new(channel)
                .handshake(headers.apply(Request::new(handshake_request())))
                .await
        })
        .await
        .map_err(|_| Stage4Error::AgentUnavailable("the handshake timed out".into()))??
        .into_inner(),
    )
}

/// Connect, check the installation, and enroll on first use. `stores` is
/// the handoff list this build names (`stage4::CLIENT_STORES` in the app).
/// With `trust_new`, an installation other than the trusted one replaces it
/// (the owner's explicit trust action); otherwise it is refused before any
/// device credential is sent.
pub async fn open(
    agent: &LocalAgent,
    vault: &dyn DeviceVault,
    stores: &[&str],
    trust_new: bool,
    label: &str,
) -> Result<Stage4Session, Stage4Error> {
    let probe = local_owner::channel(agent.address, agent.token.clone(), None)
        .await
        .map_err(Stage4Error::owner_transport)?;
    let unproven = Stage4Headers::new(stores, None);
    let hello = handshake(probe, &unproven).await?;
    if hello
        .capabilities
        .iter()
        .any(|capability| capability == DESKTOP_IDENTITY_SETUP_CAPABILITY)
    {
        return Err(Stage4Error::SetupRequired);
    }
    let installation_id = hello.installation_id.clone();
    if installation_id.is_empty() {
        return Err(Stage4Error::AgentDown(
            "the agent did not send its installation ID".into(),
        ));
    }
    let trusted = vault
        .read(TRUSTED_ACCOUNT)
        .map_err(Stage4Error::Vault)?
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
    match trusted {
        Some(trusted) if trusted == installation_id => {}
        Some(trusted) if !trust_new => {
            return Err(Stage4Error::NewInstallation {
                trusted,
                offered: installation_id,
            });
        }
        _ => vault
            .write(TRUSTED_ACCOUNT, installation_id.as_bytes())
            .map_err(Stage4Error::Vault)?,
    }
    // From here every connection must present the trusted installation.
    let channel = agent
        .owner_channel(Some(installation_id.clone()))
        .await
        .map_err(Stage4Error::owner_transport)?;
    let credential = enroll(&channel, &unproven, vault, &installation_id, label).await?;
    let secret = credential.secret_bytes()?;
    let device = local_owner::device_proof(&credential.device_id, &secret)
        .parse()
        .map_err(|_| Stage4Error::Vault("device proof is not valid metadata".into()))?;
    let headers = Stage4Headers::new(stores, Some(device));
    let hello = handshake(channel.clone(), &headers).await?;
    Ok(Stage4Session {
        channel,
        headers,
        installation_id,
        device_id: credential.device_id,
        capabilities: hello.capabilities,
    })
}

/// The saved device for `installation_id`, enrolling (or finishing an
/// enrollment whose reply was lost) when it has no device ID yet.
async fn enroll(
    channel: &Channel,
    headers: &Stage4Headers,
    vault: &dyn DeviceVault,
    installation_id: &str,
    label: &str,
) -> Result<DeviceCredential, Stage4Error> {
    let saved = vault
        .read(installation_id)
        .map_err(Stage4Error::Vault)?
        .map(|bytes| serde_json::from_slice::<DeviceCredential>(&bytes))
        .transpose()
        .map_err(|_| Stage4Error::Vault("the saved device record is malformed".into()))?;
    if let Some(saved) = saved.as_ref().filter(|saved| !saved.device_id.is_empty()) {
        return Ok(saved.clone());
    }
    let mut credential = match saved {
        Some(pending) => pending,
        None => {
            use base64::Engine;
            let secret = local_owner::new_device_secret()
                .map_err(|error| Stage4Error::Vault(error.to_string()))?;
            let credential = DeviceCredential {
                request_id: new_request_id(),
                secret: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(secret),
                device_id: String::new(),
            };
            // Saved before the call, so a lost reply retries the same request.
            save(vault, installation_id, &credential)?;
            credential
        }
    };
    let receipt = pb::desktop_identity_client::DesktopIdentityClient::new(channel.clone())
        .enroll_device(headers.apply(Request::new(pb::EnrollDeviceRequest {
            request_id: credential.request_id.clone(),
            secret: credential.secret_bytes()?,
            label: label.to_owned(),
        })))
        .await?
        .into_inner();
    if receipt.installation_id != installation_id || receipt.device_id.is_empty() {
        return Err(Stage4Error::Rpc(Box::new(Status::internal(
            "the enrollment receipt names another installation",
        ))));
    }
    credential.device_id = receipt.device_id;
    save(vault, installation_id, &credential)?;
    Ok(credential)
}

fn save(
    vault: &dyn DeviceVault,
    installation_id: &str,
    credential: &DeviceCredential,
) -> Result<(), Stage4Error> {
    let bytes = serde_json::to_vec(credential)
        .map_err(|error| Stage4Error::Vault(format!("encode device record: {error}")))?;
    vault
        .write(installation_id, &bytes)
        .map_err(Stage4Error::Vault)
}

/// Forget the device for `installation_id` (after the agent revoked it), so
/// the next `open` enrolls a fresh one.
pub fn forget_device(vault: &dyn DeviceVault, installation_id: &str) -> Result<(), String> {
    vault.delete(installation_id)
}

pub type WorkStream = tonic::Streaming<pb::WorkEvent>;

impl Stage4Session {
    pub(super) fn authorize<T>(&self, request: &mut Request<T>) {
        self.headers.apply_to(request);
    }

    pub(super) fn channel(&self) -> Channel {
        self.channel.clone()
    }

    pub fn remote_backend(
        &self,
        agent: super::config::RemoteAgentConfig,
    ) -> super::client::RemoteAgentBackend {
        super::client::RemoteAgentBackend::enrolled(agent.into(), self.clone(), true)
    }

    pub fn owner_backend(
        &self,
        config: super::client::RemoteAgentClientConfig,
    ) -> super::client::RemoteAgentBackend {
        super::client::RemoteAgentBackend::enrolled(config, self.clone(), false)
    }

    pub fn repo_scope(
        &self,
        workspace_uid: String,
        remote_id: Option<String>,
    ) -> super::repo::Scope {
        super::repo::Scope {
            backend: self.stage7_backend(remote_id),
            workspace_uid,
        }
    }

    pub fn stage7_backend(&self, remote_id: Option<String>) -> super::client::RemoteAgentBackend {
        let relay = remote_id.is_some();
        let config = super::client::RemoteAgentClientConfig {
            remote_id: remote_id.unwrap_or_default(),
            name: String::new(),
            endpoint: String::new(),
            token_ref: String::new(),
        };
        super::client::RemoteAgentBackend::enrolled(config, self.clone(), relay)
    }

    pub async fn connections(&self) -> Result<pb::ConnectionsSnapshot, Stage4Error> {
        Ok(
            pb::connections_client::ConnectionsClient::new(self.channel.clone())
                .list(self.request(pb::ConnectionsListRequest {}))
                .await?
                .into_inner(),
        )
    }

    pub async fn watch_connections(
        &self,
    ) -> Result<tonic::Streaming<pb::ConnectionsEvent>, Stage4Error> {
        Ok(
            pb::connections_client::ConnectionsClient::new(self.channel.clone())
                .watch(self.request(pb::ConnectionsWatchRequest {}))
                .await?
                .into_inner(),
        )
    }

    pub async fn watch_hosts(
        &self,
        from: Option<pb::Stage7Cursor>,
    ) -> Result<tonic::Streaming<pb::HostsWatchEvent>, Stage4Error> {
        let mut request = self.request(pb::HostsWatchRequest { from });
        request.metadata_mut().insert(
            super::metadata::STAGE7_CAPABILITY,
            tonic::metadata::MetadataValue::from_static("v1"),
        );
        Ok(pb::hosts_client::HostsClient::new(self.channel.clone())
            .watch(request)
            .await?
            .into_inner())
    }

    pub async fn upsert_connection(
        &self,
        request: pb::ConnectionUpsertRequest,
    ) -> Result<pb::ConnectionReceipt, Stage4Error> {
        Ok(
            pb::connections_client::ConnectionsClient::new(self.channel.clone())
                .upsert(self.request(request))
                .await?
                .into_inner(),
        )
    }

    pub async fn test_connection(
        &self,
        id: String,
    ) -> Result<pb::ConnectionTestResult, Stage4Error> {
        Ok(
            pb::connections_client::ConnectionsClient::new(self.channel.clone())
                .test(self.request(pb::ConnectionTestRequest { id }))
                .await?
                .into_inner(),
        )
    }

    pub fn has_capability(&self, name: &str) -> bool {
        self.capabilities
            .iter()
            .any(|capability| capability == name)
    }

    fn request<T>(&self, message: T) -> Request<T> {
        self.headers.apply(Request::new(message))
    }

    /// The agent's handshake, naming this build's handoffs.
    pub async fn handshake(&self) -> Result<pb::HandshakeResponse, Stage4Error> {
        handshake(self.channel.clone(), &self.headers).await
    }

    /// D, then P with the GPUI root.
    pub async fn activate_desktop_state(
        &self,
        gpui_root: &Path,
    ) -> Result<Vec<pb::Stage4HandoffReceipt>, Stage4Error> {
        let root = gpui_root.to_path_buf();
        let gpui_root = gpui_root.to_str().ok_or_else(|| {
            Stage4Error::Rpc(Box::new(Status::invalid_argument("GPUI root is not UTF-8")))
        })?;
        // Once P is active, neither side needs to read the historical root.
        let files = if self.has_capability(stage4::DEVICE_PRESENTATION_CAPABILITY) {
            Vec::new()
        } else {
            tokio::task::spawn_blocking(move || stage4::gpui_source_files(&root))
                .await
                .map_err(|error| Stage4Error::Rpc(Box::new(Status::internal(error.to_string()))))?
                .map_err(|error| {
                    Stage4Error::Rpc(Box::new(Status::internal(format!(
                        "read the GPUI root: {error}"
                    ))))
                })?
                .into_iter()
                .map(|file| pb::Stage4SourceFile {
                    name: file.name,
                    size: file.size,
                    modified_unix_nanos: file.modified_unix_nanos,
                    sha256: file.sha256,
                })
                .collect()
        };
        Ok(
            pb::stage4_activation_client::Stage4ActivationClient::new(self.channel.clone())
                .activate_desktop_state(self.request(pb::ActivateDesktopStateRequest {
                    gpui_root: gpui_root.to_owned(),
                    files,
                    confirmed: false,
                }))
                .await?
                .into_inner()
                .receipts,
        )
    }

    pub async fn activate_work(&self) -> Result<(), Stage4Error> {
        pb::stage4_activation_client::Stage4ActivationClient::new(self.channel.clone())
            .activate_store(self.request(pb::ActivateStoreRequest {
                handoff: stage4::HANDOFF_WORK.into(),
            }))
            .await?;
        Ok(())
    }

    pub async fn activate_review_marks(&self) -> Result<(), Stage4Error> {
        pb::stage4_activation_client::Stage4ActivationClient::new(self.channel.clone())
            .activate_store(self.request(pb::ActivateStoreRequest {
                handoff: stage4::HANDOFF_REVIEW_MARKS.into(),
            }))
            .await?;
        Ok(())
    }

    pub async fn review_marks(
        &self,
        checkout: String,
    ) -> Result<pb::ReviewMarksSnapshot, Stage4Error> {
        Ok(
            pb::review_marks_client::ReviewMarksClient::new(self.channel.clone())
                .get(self.request(pb::ReviewMarksRequest {
                    checkout,
                    catalog_id: String::new(),
                }))
                .await?
                .into_inner(),
        )
    }

    pub async fn patch_review_marks(
        &self,
        checkout: String,
        changes: Vec<pb::ReviewMarkChange>,
    ) -> Result<(), Stage4Error> {
        pb::review_marks_client::ReviewMarksClient::new(self.channel.clone())
            .patch(self.request(pb::ReviewMarksPatchRequest {
                request_id: new_request_id(),
                checkout,
                catalog_id: String::new(),
                changes,
            }))
            .await?;
        Ok(())
    }

    pub async fn watch_work(
        &self,
        keys: Vec<String>,
        documents_workspace_uid: Option<String>,
    ) -> Result<WorkStream, Stage4Error> {
        Ok(pb::work_client::WorkClient::new(self.channel.clone())
            .watch(self.request(pb::WorkWatchRequest {
                interest_keys: keys,
                documents_workspace_uid,
            }))
            .await?
            .into_inner())
    }

    pub async fn set_work_interest(
        &self,
        stream_id: &str,
        keys: Vec<String>,
        refresh_documents: bool,
    ) -> Result<(), Stage4Error> {
        pb::work_client::WorkClient::new(self.channel.clone())
            .set_interest(self.request(pb::WorkSetInterestRequest {
                stream_id: stream_id.into(),
                keys,
                refresh_documents,
            }))
            .await?;
        Ok(())
    }

    pub async fn host_settings(&self) -> Result<pb::HostSettingsSnapshot, Stage4Error> {
        Ok(
            pb::host_settings_client::HostSettingsClient::new(self.channel.clone())
                .get(self.request(pb::HostSettingsGetRequest {}))
                .await?
                .into_inner(),
        )
    }

    pub async fn patch_host_settings(
        &self,
        request_id: String,
        groups: Vec<pb::HostSettingsGroupPatch>,
    ) -> Result<pb::HostSettingsReceipt, Stage4Error> {
        Ok(
            pb::host_settings_client::HostSettingsClient::new(self.channel.clone())
                .patch(self.request(pb::HostSettingsPatchRequest { request_id, groups }))
                .await?
                .into_inner(),
        )
    }

    pub async fn remember_chat_pick(
        &self,
        request_id: String,
        pick: pb::remember_chat_pick_request::Pick,
    ) -> Result<pb::HostSettingsReceipt, Stage4Error> {
        Ok(
            pb::host_settings_client::HostSettingsClient::new(self.channel.clone())
                .remember_chat_pick(self.request(pb::RememberChatPickRequest {
                    request_id,
                    pick: Some(pick),
                }))
                .await?
                .into_inner(),
        )
    }

    pub async fn watch_host_settings(
        &self,
        from_revision: u64,
    ) -> Result<tonic::Streaming<pb::HostSettingsEvent>, Stage4Error> {
        Ok(
            pb::host_settings_client::HostSettingsClient::new(self.channel.clone())
                .watch(self.request(pb::HostSettingsWatchRequest {
                    from_revision,
                    groups: Vec::new(),
                }))
                .await?
                .into_inner(),
        )
    }

    pub async fn presentation(&self) -> Result<pb::PresentationSnapshot, Stage4Error> {
        Ok(
            pb::device_presentation_client::DevicePresentationClient::new(self.channel.clone())
                .get(self.request(pb::PresentationGetRequest {}))
                .await?
                .into_inner(),
        )
    }

    pub async fn patch_presentation(
        &self,
        request: pb::PresentationPatchRequest,
    ) -> Result<pb::PresentationReceipt, Stage4Error> {
        Ok(
            pb::device_presentation_client::DevicePresentationClient::new(self.channel.clone())
                .patch(self.request(request))
                .await?
                .into_inner(),
        )
    }

    pub async fn watch_presentation(
        &self,
    ) -> Result<tonic::Streaming<pb::PresentationEvent>, Stage4Error> {
        Ok(
            pb::device_presentation_client::DevicePresentationClient::new(self.channel.clone())
                .watch(self.request(pb::PresentationWatchRequest {}))
                .await?
                .into_inner(),
        )
    }

    /// The device's status stream; ends `Unauthenticated` once revoked.
    pub async fn watch_device(&self) -> Result<tonic::Streaming<pb::DeviceStatus>, Stage4Error> {
        Ok(
            pb::desktop_identity_client::DesktopIdentityClient::new(self.channel.clone())
                .watch_device(self.request(pb::WatchDeviceRequest {}))
                .await?
                .into_inner(),
        )
    }
}
