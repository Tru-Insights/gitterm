use super::{
    client::RemoteAgentBackend,
    protocol::v6::{artifacts_client::ArtifactsClient, PrepareImageRequest, PrepareImageResponse},
};
use crate::chat::types::MAX_IMAGE_BYTES;
use tonic::{Request, Status};

// The reply carries base64 plus protobuf fields. Tonic's default 4 MiB
// decoder is smaller than the supported 5 MiB decoded image.
const IMAGE_RESPONSE_LIMIT: usize = MAX_IMAGE_BYTES.div_ceil(3) * 4 + 4096;

impl RemoteAgentBackend {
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
