//! File requests carried over an existing agent connection.

use super::{client::RemoteAgentBackend, metadata::STAGE8_CAPABILITY, protocol::v6 as pb};
use pb::git_term_agent_client::GitTermAgentClient;
use tonic::{transport::Channel, Request, Status};

pub const WORKSPACE_FOLDER_CAPABILITY: &str = "workspace_folder_v1";
pub const FOLDER_FACTS_CAPABILITY: &str = "folder_facts_v1";
pub const MAX_FOLDER_FACT_PATHS: usize = 256;
pub const CAPABILITY: &str = "content_v1";
pub const PICKER_WORKSPACE: &str = "workspace-picker";
pub const UPDATE_AGENT: &str = "Update the agent to use this.";

pub struct ContentClient {
    backend: RemoteAgentBackend,
    client: GitTermAgentClient<Channel>,
    workspace_shape: bool,
}

pub struct FileBytes {
    pub bytes: Vec<u8>,
    pub total_size: u64,
    pub truncated: bool,
    pub signature: Option<pb::FileSignature>,
    pub unchanged: bool,
}

#[allow(clippy::result_large_err)] // Preserve gRPC status codes and details for callers.
impl ContentClient {
    pub async fn new(backend: RemoteAgentBackend, workspace_shape: bool) -> Result<Self, Status> {
        let channel = backend
            .channel()
            .await
            .map_err(|error| Status::unavailable(error.to_string()))?;
        Ok(Self {
            backend,
            client: GitTermAgentClient::new(channel),
            workspace_shape,
        })
    }

    #[allow(clippy::result_large_err)]
    fn request<T>(&self, input: T) -> Result<Request<T>, Status> {
        let mut request = Request::new(input);
        self.backend
            .authorize_route(&mut request)
            .map_err(|error| Status::unavailable(error.to_string()))?;
        if self.workspace_shape {
            request
                .metadata_mut()
                .insert(STAGE8_CAPABILITY, "v1".parse().expect("static metadata"));
        }
        Ok(request)
    }

    pub async fn workspace_folder(
        &mut self,
        operation: pb::workspace_folder_request::Operation,
    ) -> Result<pb::WorkspaceFolderResponse, Status> {
        let request = self.request(pb::WorkspaceFolderRequest {
            operation: Some(operation),
        })?;
        self.client
            .workspace_folder(request)
            .await
            .map(tonic::Response::into_inner)
    }

    pub async fn folder_facts(
        &mut self,
        input: pb::FolderFactsRequest,
    ) -> Result<pb::FolderFactsResponse, Status> {
        let request = self.request(input)?;
        self.client
            .folder_facts(request)
            .await
            .map(tonic::Response::into_inner)
    }

    pub async fn list(&mut self, input: pb::ListDirRequest) -> Result<pb::ListDirResponse, Status> {
        let request = self.request(input)?;
        self.client
            .list_dir(request)
            .await
            .map(tonic::Response::into_inner)
    }

    pub async fn read(&mut self, input: pb::ReadFileRequest) -> Result<FileBytes, Status> {
        // Zero leaves the cap to the host.
        let limit = match input.max_bytes {
            0 => usize::MAX,
            cap => usize::try_from(cap).unwrap_or(usize::MAX),
        };
        let request = self.request(input)?;
        let mut stream = self.client.read_file(request).await?.into_inner();
        let mut bytes = Vec::new();
        let mut total_size = 0;
        let mut truncated = false;
        let mut signature = None;
        let mut unchanged = false;
        while let Some(chunk) = stream.message().await? {
            total_size = chunk.total_size;
            truncated |= chunk.truncated;
            if signature.is_none() && self.workspace_shape {
                signature = chunk.signature;
            }
            unchanged |= self.workspace_shape && chunk.unchanged;
            let remaining = limit - bytes.len();
            let received = chunk.data.len();
            bytes.extend_from_slice(&chunk.data[..received.min(remaining)]);
            if bytes.len() == limit {
                truncated |= received > remaining || total_size > bytes.len() as u64;
                break;
            }
        }
        Ok(FileBytes {
            bytes,
            total_size,
            truncated,
            signature,
            unchanged,
        })
    }

    pub async fn documents(
        &mut self,
        input: pb::ListDocumentsRequest,
    ) -> Result<pb::ListDocumentsResponse, Status> {
        let request = self.request(input)?;
        self.client
            .list_documents(request)
            .await
            .map(tonic::Response::into_inner)
    }

    pub async fn provider_config(
        &mut self,
        input: pb::ListProviderConfigRequest,
    ) -> Result<pb::ListProviderConfigResponse, Status> {
        let request = self.request(input)?;
        self.client
            .list_provider_config(request)
            .await
            .map(tonic::Response::into_inner)
    }

    pub async fn ensure_guidelines(
        &mut self,
        input: pb::EnsureGuidelinesRequest,
    ) -> Result<(), Status> {
        let request = self.request(input)?;
        self.client.ensure_guidelines(request).await.map(|_| ())
    }
}
