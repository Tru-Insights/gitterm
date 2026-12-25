/// gRPC FailedPrecondition details for a legacy path with no host workspace.
pub const WORKSPACE_REQUIRED: &[u8] = b"gitterm.v6.workspace_required";

// Generated tonic services return Result<_, tonic::Status> (176 bytes), which
// trips clippy >=1.98's result_large_err, and tonic's async_trait expansion
// stacks #[must_use] on already-must_use types, which trips clippy >=1.99's
// double_must_use. The code is regenerated every build, so neither is ours
// to fix — allow both for the whole generated module.
#[allow(clippy::result_large_err, clippy::double_must_use)]
pub mod v6 {
    tonic::include_proto!("gitterm.agent.v6");
}

impl std::fmt::Debug for v6::FindSetRankingKeyRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("FindSetRankingKeyRequest { [redacted] }")
    }
}

impl std::fmt::Debug for v6::find_set_ranking_key_request::Operation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Key(_) => "Key([redacted])",
            Self::Clear(_) => "Clear",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::v6::{ListWorkerSummariesRequest, ListWorkerSummariesResponse, WorkerSummary};
    use prost::Message;

    #[test]
    fn worker_summary_discards_reserved_handoff_field_from_older_peer() {
        let legacy = b"\x42\x17FIXTURE_HANDOFF_SECRET!";
        let row = WorkerSummary::decode(legacy.as_slice()).unwrap();
        assert!(row.encode_to_vec().is_empty());
    }

    #[test]
    fn summary_additions_preserve_single_name_wire_and_roundtrip_batches() {
        use super::v6::WorkspaceWorkerSummaries;
        // Original field 1 encoding remains identical for an old client/host.
        let legacy = b"\x0a\x07Orchard";
        let request = ListWorkerSummariesRequest::decode(legacy.as_slice()).unwrap();
        assert_eq!(request.workspace, "Orchard");
        assert!(request.workspaces.is_empty());
        assert_eq!(request.encode_to_vec(), legacy);
        let request = ListWorkerSummariesRequest {
            workspaces: vec!["Orchard".into(), "Garden".into()],
            ..Default::default()
        };
        assert_eq!(
            ListWorkerSummariesRequest::decode(request.encode_to_vec().as_slice()).unwrap(),
            request
        );
        let response = ListWorkerSummariesResponse {
            groups: vec![WorkspaceWorkerSummaries {
                workspace: "Orchard".into(),
                workers: vec![WorkerSummary::default()],
            }],
            ..Default::default()
        };
        assert_eq!(
            ListWorkerSummariesResponse::decode(response.encode_to_vec().as_slice()).unwrap(),
            response
        );
    }

    #[test]
    fn worker_summary_wire_roundtrip() {
        let request = ListWorkerSummariesRequest {
            workspace: "Orchard".into(),
            ..Default::default()
        };
        assert_eq!(
            ListWorkerSummariesRequest::decode(request.encode_to_vec().as_slice()).unwrap(),
            request
        );
        let response = ListWorkerSummariesResponse {
            workers: vec![WorkerSummary {
                task_id: "task".into(),
                title: "Prune orchard".into(),
                issue_key: "TRU-150".into(),
                state: "waiting_for_input".into(),
                attention: true,
                needs_input: true,
                branch: "task/orchard".into(),
                updated_at: "2026-01-01T00:00:00Z".into(),
                delegation_id: "delegation".into(),
                delegation_kind: "implement".into(),
                delegation_status: "blocked".into(),
                parent_session_uid: "10000000-0000-4000-8000-000000000001".into(),
            }],
            ..Default::default()
        };
        assert_eq!(
            ListWorkerSummariesResponse::decode(response.encode_to_vec().as_slice()).unwrap(),
            response
        );
    }
}
