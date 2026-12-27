//! Disposable gRPC fixture, shared by root and core characterization tests.
use super::wire::*;
use prost::Message;
use std::sync::{Arc, Mutex};
use tonic::{Request, Response, Status};

#[derive(Clone, Default)]
pub struct Fixture {
    pub task_activity: u64,
    pub large_history_timeline_json: Option<String>,
    // Tests assert the raw protobuf request bytes recorded by the fixture.
    #[allow(clippy::type_complexity)]
    pub requests: Arc<Mutex<Vec<(String, Vec<u8>)>>>,
}
impl Fixture {
    fn record<T: Message>(&self, name: &str, request: Request<T>) -> T {
        assert_eq!(
            request.metadata().get("authorization").unwrap(),
            "Bearer fixture-token"
        );
        let request = request.into_inner();
        self.requests
            .lock()
            .unwrap()
            .push((name.into(), request.encode_to_vec()));
        request
    }
}
#[tonic::async_trait]
impl git_term_agent_server::GitTermAgent for Fixture {
    type WatchWorkerSummariesStream =
        tokio_stream::Empty<Result<WatchWorkerSummariesEvent, Status>>;

    async fn watch_worker_summaries(
        &self,
        _: Request<WatchWorkerSummariesRequest>,
    ) -> Result<Response<Self::WatchWorkerSummariesStream>, Status> {
        Err(Status::unimplemented(
            "fixture predates worker summary watches",
        ))
    }

    type WatchPrsStream = tokio_stream::Empty<Result<WatchPrsEvent, Status>>;

    async fn watch_prs(
        &self,
        _: Request<WatchPrsRequest>,
    ) -> Result<Response<Self::WatchPrsStream>, Status> {
        Err(Status::unimplemented("fixture predates PR deltas"))
    }

    async fn get_plan_limits(
        &self,
        _: Request<GetPlanLimitsRequest>,
    ) -> Result<Response<GetPlanLimitsResponse>, Status> {
        Err(Status::unimplemented("fixture predates plan limits"))
    }

    async fn get_usage_report(
        &self,
        _: Request<GetUsageReportRequest>,
    ) -> Result<Response<GetUsageReportResponse>, Status> {
        Err(Status::unimplemented("fixture predates usage report"))
    }

    async fn list_chat_facts(
        &self,
        _: Request<ListChatFactsRequest>,
    ) -> Result<Response<ListChatFactsResponse>, Status> {
        Err(Status::unimplemented("fixture predates chat facts"))
    }

    async fn browser_ui(
        &self,
        _: Request<BrowserUiRequest>,
    ) -> Result<Response<BrowserUiResponse>, Status> {
        Err(Status::unimplemented("fixture browser UI"))
    }

    async fn task_control(
        &self,
        request: Request<TaskControlRequest>,
    ) -> Result<Response<TaskControlResponse>, Status> {
        self.record("task_control", request);
        Ok(Response::new(TaskControlResponse {
            result_json: "null".into(),
        }))
    }
    async fn host_action(
        &self,
        request: Request<HostActionRequest>,
    ) -> Result<Response<HostActionResponse>, Status> {
        self.record("host_action", request);
        Ok(Response::new(HostActionResponse {
            result_json: "null".into(),
        }))
    }
    type WatchTasksStream = tokio_stream::Iter<std::vec::IntoIter<Result<WatchTasksEvent, Status>>>;
    async fn watch_tasks(
        &self,
        request: Request<WatchTasksRequest>,
    ) -> Result<Response<Self::WatchTasksStream>, Status> {
        self.record("watch_tasks", request);
        Ok(Response::new(tokio_stream::iter(vec![Ok(
            WatchTasksEvent {
                pr_watch_json: None,
                revision: 1,
                workers: vec![],
                ..Default::default()
            },
        )])))
    }

    type TaskHostLinkStream = tokio_stream::Empty<Result<TaskHostEvent, Status>>;
    async fn task_host_link(
        &self,
        _: Request<tonic::Streaming<TaskHostRequest>>,
    ) -> Result<Response<Self::TaskHostLinkStream>, Status> {
        Err(Status::unimplemented("fixture has no local host"))
    }

    async fn list_worker_summaries(
        &self,
        _request: Request<ListWorkerSummariesRequest>,
    ) -> Result<Response<ListWorkerSummariesResponse>, Status> {
        Ok(Response::new(ListWorkerSummariesResponse {
            workers: vec![],
            ..Default::default()
        }))
    }

    async fn list_workspaces(
        &self,
        _: Request<ListWorkspacesRequest>,
    ) -> Result<Response<ListWorkspacesResponse>, Status> {
        Err(Status::unimplemented("fixture predates workspaces"))
    }

    async fn handshake(
        &self,
        request: Request<HandshakeRequest>,
    ) -> Result<Response<HandshakeResponse>, Status> {
        let request = self.record("handshake", request);
        assert_eq!(request.protocol_version, 1);
        Ok(Response::new(HandshakeResponse {
            agent_name: "fixture-agent".into(),
            agent_version: "fixture-version".into(),
            protocol_version: 1,
            capabilities: vec![
                "read_file".into(),
                "future_capability".into(),
                "read_file".into(),
            ],
            home_dir: "Q:/opaque/home".into(),
            owns_tasks: self.task_activity > 0,
            task_host_error: String::new(),
            task_activity: self.task_activity,
            installation_id: String::new(),
            subsystems: Vec::new(),
        }))
    }
    async fn list_dir(
        &self,
        request: Request<ListDirRequest>,
    ) -> Result<Response<ListDirResponse>, Status> {
        let request = self.record("list_dir", request);
        Ok(Response::new(ListDirResponse {
            workspace_id: request.workspace_id,
            root: "Q:/canonical/repo".into(),
            current_dir: "Q:/canonical/repo/sub".into(),
            entries: vec![DirEntry {
                name: "bytes.bin".into(),
                path: "Q:/opaque/../bytes.bin".into(),
                is_dir: false,
                is_git_repo: false,
            }],
        }))
    }
    type ReadFileStream =
        std::pin::Pin<Box<dyn tokio_stream::Stream<Item = Result<ReadFileChunk, Status>> + Send>>;
    async fn read_file(
        &self,
        request: Request<ReadFileRequest>,
    ) -> Result<Response<Self::ReadFileStream>, Status> {
        self.record("read_file", request);
        Ok(Response::new(Box::pin(tokio_stream::iter(vec![
            Ok(ReadFileChunk {
                data: vec![0, 255],
                total_size: 9,
                truncated: true,
                ..Default::default()
            }),
            Ok(ReadFileChunk {
                data: vec![128],
                total_size: 9,
                truncated: true,
                ..Default::default()
            }),
        ]))))
    }
    async fn list_documents(
        &self,
        _request: Request<ListDocumentsRequest>,
    ) -> Result<Response<ListDocumentsResponse>, Status> {
        Err(Status::unimplemented("fixture"))
    }
    async fn workspace_folder(
        &self,
        _: Request<WorkspaceFolderRequest>,
    ) -> Result<Response<WorkspaceFolderResponse>, Status> {
        Err(Status::unimplemented("workspace folder"))
    }
    async fn folder_facts(
        &self,
        _: Request<FolderFactsRequest>,
    ) -> Result<Response<FolderFactsResponse>, Status> {
        Err(Status::unimplemented("folder facts"))
    }
    async fn list_provider_config(
        &self,
        _: Request<ListProviderConfigRequest>,
    ) -> Result<Response<ListProviderConfigResponse>, Status> {
        Err(Status::unimplemented("fixture"))
    }
    async fn ensure_guidelines(
        &self,
        _: Request<EnsureGuidelinesRequest>,
    ) -> Result<Response<EnsureGuidelinesResponse>, Status> {
        Err(Status::unimplemented("fixture"))
    }
    async fn git_status(
        &self,
        _request: Request<GitStatusRequest>,
    ) -> Result<Response<GitStatusResponse>, Status> {
        Err(Status::unimplemented("fixture"))
    }
    async fn git_diff(
        &self,
        _request: Request<GitDiffRequest>,
    ) -> Result<Response<GitDiffResponse>, Status> {
        Err(Status::unimplemented("fixture"))
    }
    async fn list_sessions(
        &self,
        _request: Request<ListSessionsRequest>,
    ) -> Result<Response<ListSessionsResponse>, Status> {
        Err(Status::unimplemented("fixture"))
    }
    async fn start_session(
        &self,
        _request: Request<StartSessionRequest>,
    ) -> Result<Response<Session>, Status> {
        Err(Status::unimplemented("fixture"))
    }
    async fn stop_session(
        &self,
        _request: Request<StopSessionRequest>,
    ) -> Result<Response<StopSessionResponse>, Status> {
        Err(Status::unimplemented("fixture"))
    }
    type AttachTerminalStream =
        std::pin::Pin<Box<dyn tokio_stream::Stream<Item = Result<TerminalOutput, Status>> + Send>>;
    async fn attach_terminal(
        &self,
        _request: Request<tonic::Streaming<TerminalInput>>,
    ) -> Result<Response<Self::AttachTerminalStream>, Status> {
        Err(Status::unimplemented("fixture"))
    }
    async fn list_chats(
        &self,
        request: Request<ListChatsRequest>,
    ) -> Result<Response<ListChatsResponse>, Status> {
        self.record("list_chats", request);
        Ok(Response::new(ListChatsResponse {
            chats: vec![ChatEntry {
                id: "fixture-chat".into(),
                backend: "claude".into(),
                path: "Q:/opaque/chat.jsonl".into(),
                cwd: "Q:/opaque/repo".into(),
                title: "Fixture".into(),
                ..Default::default()
            }],
        }))
    }
    async fn chat_preview(
        &self,
        request: Request<ChatPreviewRequest>,
    ) -> Result<Response<ChatPreviewResponse>, Status> {
        let request = self.record("chat_preview", request);
        if request.path != "Q:/opaque/chat.jsonl" {
            return Err(Status::permission_denied("outside fixture"));
        }
        Ok(Response::new(ChatPreviewResponse {
            messages: vec![ChatPreviewMessage {
                is_user: true,
                text: "fixture message".into(),
            }],
            message_count: Some(1),
        }))
    }
    type ClaudeChatStream = std::pin::Pin<
        Box<dyn tokio_stream::Stream<Item = Result<ClaudeChatServerMessage, Status>> + Send>,
    >;
    async fn claude_chat(
        &self,
        _request: Request<tonic::Streaming<ClaudeChatClientMessage>>,
    ) -> Result<Response<Self::ClaudeChatStream>, Status> {
        Err(Status::unimplemented("fixture"))
    }
    type AcpChatStream = Self::ClaudeChatStream;
    async fn acp_chat(
        &self,
        _request: Request<tonic::Streaming<ClaudeChatClientMessage>>,
    ) -> Result<Response<Self::AcpChatStream>, Status> {
        Err(Status::unimplemented("fixture"))
    }
    async fn stop_acp_chat(
        &self,
        _request: Request<StopAcpChatRequest>,
    ) -> Result<Response<StopAcpChatResponse>, Status> {
        Err(Status::unimplemented("fixture"))
    }
    async fn claude_chat_history(
        &self,
        request: Request<ClaudeChatHistoryRequest>,
    ) -> Result<Response<ClaudeChatHistoryResponse>, Status> {
        if request.into_inner().session_id != "large-history" {
            return Err(Status::unimplemented("fixture"));
        }
        let timeline_json = self
            .large_history_timeline_json
            .clone()
            .ok_or_else(|| Status::unimplemented("fixture has no large history"))?;
        Ok(Response::new(ClaudeChatHistoryResponse { timeline_json }))
    }
    async fn list_claude_chats(
        &self,
        _request: Request<ListClaudeChatsRequest>,
    ) -> Result<Response<ListClaudeChatsResponse>, Status> {
        Err(Status::unimplemented("fixture"))
    }
    async fn create_phone_pairing(
        &self,
        _request: Request<CreatePhonePairingRequest>,
    ) -> Result<Response<CreatePhonePairingResponse>, Status> {
        Err(Status::unimplemented("fixture"))
    }
    async fn list_phones(
        &self,
        _request: Request<ListPhonesRequest>,
    ) -> Result<Response<ListPhonesResponse>, Status> {
        Err(Status::unimplemented("fixture"))
    }
    async fn phone_host(
        &self,
        _: Request<PhoneHostRequest>,
    ) -> Result<Response<PhoneHostResponse>, Status> {
        Err(Status::unimplemented("fixture does not own phone host"))
    }

    async fn revoke_phone(
        &self,
        _request: Request<RevokePhoneRequest>,
    ) -> Result<Response<RevokePhoneResponse>, Status> {
        Err(Status::unimplemented("fixture"))
    }
}
