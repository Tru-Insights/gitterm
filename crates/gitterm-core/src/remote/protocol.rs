// Generated tonic services return Result<_, tonic::Status> (176 bytes), which
// trips clippy >=1.98's result_large_err, and tonic's async_trait expansion
// stacks #[must_use] on already-must_use types, which trips clippy >=1.99's
// double_must_use. The code is regenerated every build, so neither is ours
// to fix — allow both for the whole generated module.
#[allow(clippy::result_large_err, clippy::double_must_use)]
pub mod v6 {
    tonic::include_proto!("gitterm.agent.v6");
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
    fn worker_summary_wire_roundtrip() {
        let request = ListWorkerSummariesRequest {
            workspace: "Orchard".into(),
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
                created_at: "2026-01-01T00:00:00Z".into(),
            }],
        };
        assert_eq!(
            ListWorkerSummariesResponse::decode(response.encode_to_vec().as_slice()).unwrap(),
            response
        );
    }

    #[test]
    fn older_worker_summary_has_unknown_creation_time() {
        let row = WorkerSummary::decode(b"\x52\x06review".as_slice()).unwrap();
        assert_eq!(row.delegation_id, "review");
        assert!(row.created_at.is_empty());
    }
}
