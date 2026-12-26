//! Typed desktop transport and wire conversion for the agent's Find service.
use super::{client::RemoteAgentBackend, protocol::v6 as pb};
use crate::chats::ChatIndexEntry;
use prost::Message as _;
use std::time::{Duration, Instant};
pub use tonic::Streaming;
use tonic::{transport::Channel, Request, Status};

pub const CAPABILITY: &str = "find_v1";
pub const EXACT_CAPABILITY: &str = "find_exact_v1";
pub const UNPUBLISHED: &str = "Find index has not published yet";

#[derive(Default)]
pub struct Keystrokes(Option<Instant>);

impl Keystrokes {
    pub fn delay(&mut self, now: Instant) -> Duration {
        let previous = self.0.replace(now);
        if previous
            .is_some_and(|previous| now.duration_since(previous) < Duration::from_millis(200))
        {
            Duration::from_millis(50)
        } else {
            Duration::ZERO
        }
    }
}

impl RemoteAgentBackend {
    pub async fn find_client(&self) -> Result<pb::find_client::FindClient<Channel>, Box<Status>> {
        let channel = self
            .channel()
            .await
            .map_err(|error| Status::unavailable(error.to_string()))?;
        Ok(pb::find_client::FindClient::new(channel))
    }

    pub async fn find_exact(&self, ids: Vec<String>) -> Result<pb::FindQueryResponse, Box<Status>> {
        if ids.is_empty() {
            return Err(Status::invalid_argument("Find exact lookup needs IDs").into());
        }
        Ok(self
            .find_client()
            .await?
            .query(self.find_request(pb::FindQueryRequest {
                ids,
                ..Default::default()
            })?)
            .await?
            .into_inner())
    }

    pub async fn find_rank(
        &self,
        mut request: pb::FindRankRequest,
    ) -> Result<pb::FindRankResponse, Box<Status>> {
        let mut client = self.find_client().await?;
        let result = client.rank(self.find_request(request.clone())?).await;
        let result = match result {
            Err(status) if status.code() == tonic::Code::Aborted => {
                // The agent supplies the current revision before any paid request.
                request.revision =
                    Some(pb::FindRevision::decode(status.details()).map_err(|_| status)?);
                client.rank(self.find_request(request)?).await
            }
            result => result,
        };
        Ok(result?.into_inner())
    }

    pub fn find_request<T>(&self, message: T) -> Result<Request<T>, Box<Status>> {
        let mut request = Request::new(message);
        self.authorize_stage7(&mut request)
            .map_err(|error| Status::unavailable(error.to_string()))?;
        Ok(request)
    }
}

pub fn decode_chat(chat: pb::ChatEntry) -> Option<ChatIndexEntry> {
    super::client::chat_entry_from_proto(chat)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub id: String,
    pub chat: ChatIndexEntry,
    pub workspace_uid: Option<String>,
    pub session_uid: Option<String>,
    pub task_ids: Vec<String>,
}

impl Row {
    pub fn decode(wire: pb::FindEntry) -> Result<Option<Self>, serde_json::Error> {
        let Some(mut chat) = wire.chat.and_then(decode_chat) else {
            return Ok(None);
        };
        chat.latest = wire.latest;
        chat.root_id = wire.root_id;
        chat.facts = wire
            .facts_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?;
        Ok(Some(Self {
            id: wire.id,
            chat,
            workspace_uid: wire.workspace_uid,
            session_uid: wire.session_uid,
            task_ids: wire.task_ids,
        }))
    }
}
