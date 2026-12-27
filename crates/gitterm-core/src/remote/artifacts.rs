use super::{
    client::RemoteAgentBackend,
    protocol::v6::{
        artifacts_client::ArtifactsClient, CreateArtifactRequest, CreateArtifactResponse,
        OpenInEditorRequest, PrepareImagePart, PrepareImageRequest, PrepareImageResponse,
    },
};
use crate::chat::types::MAX_IMAGE_BYTES;
use tonic::{Request, Status};

pub const ARTIFACT_HTML_LIMIT: usize = 16 * 1024 * 1024;
pub const IMAGE_UNARY_INPUT_LIMIT: usize = 30 * 1024 * 1024;
pub const IMAGE_INPUT_LIMIT: u64 = 256 * 1024 * 1024;
pub const IMAGE_INPUT_CHUNK: usize = 256 * 1024;
pub const IMAGE_STREAM_CAPABILITY: &str = "image_stream_v1";

// The reply carries base64 plus protobuf fields. Tonic's default 4 MiB
// decoder is smaller than the supported 5 MiB decoded image.
const IMAGE_RESPONSE_LIMIT: usize = MAX_IMAGE_BYTES.div_ceil(3) * 4 + 4096;

#[allow(clippy::result_large_err)] // Preserve gRPC status codes and details for callers.
impl RemoteAgentBackend {
    pub async fn create_artifact(
        &self,
        input: CreateArtifactRequest,
    ) -> Result<CreateArtifactResponse, Status> {
        let mut request = Request::new(input);
        self.authorize_route(&mut request)
            .map_err(|error| Status::unavailable(error.to_string()))?;
        let channel = self
            .channel()
            .await
            .map_err(|error| Status::unavailable(error.to_string()))?;
        ArtifactsClient::new(channel)
            .create_artifact(request)
            .await
            .map(tonic::Response::into_inner)
    }

    pub async fn open_in_editor(&self, input: OpenInEditorRequest) -> Result<(), Status> {
        let mut request = Request::new(input);
        self.authorize_route(&mut request)
            .map_err(|error| Status::unavailable(error.to_string()))?;
        let channel = self
            .channel()
            .await
            .map_err(|error| Status::unavailable(error.to_string()))?;
        ArtifactsClient::new(channel)
            .open_in_editor(request)
            .await
            .map(|_| ())
    }

    pub async fn prepare_image_stream(
        &self,
        parts: impl tonic::IntoStreamingRequest<Message = PrepareImagePart>,
    ) -> Result<PrepareImageResponse, Status> {
        let mut request = parts.into_streaming_request();
        self.authorize_route(&mut request)
            .map_err(|error| Status::unavailable(error.to_string()))?;
        let channel = self
            .channel()
            .await
            .map_err(|error| Status::unavailable(error.to_string()))?;
        ArtifactsClient::new(channel)
            .max_decoding_message_size(IMAGE_RESPONSE_LIMIT)
            .prepare_image_stream(request)
            .await
            .map(tonic::Response::into_inner)
    }

    #[allow(clippy::result_large_err)] // Preserve the server's gRPC status and details.
    pub async fn prepare_image(
        &self,
        input: PrepareImageRequest,
    ) -> Result<PrepareImageResponse, Status> {
        let mut request = Request::new(input);
        self.authorize(&mut request)
            .map_err(|error| Status::unavailable(error.to_string()))?;
        let channel = self
            .channel()
            .await
            .map_err(|error| Status::unavailable(error.to_string()))?;
        ArtifactsClient::new(channel)
            .max_decoding_message_size(IMAGE_RESPONSE_LIMIT)
            .prepare_image(request)
            .await
            .map(tonic::Response::into_inner)
    }
}
