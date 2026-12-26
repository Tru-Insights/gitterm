//! Encode/decode the public client DTOs, not a second set of fixture structs.
use super::{client::*, protocol::v6 as wire};
use prost::Message;

fn roundtrip<T: Message + Default + PartialEq + std::fmt::Debug>(value: T) -> T {
    let decoded = T::decode(value.encode_to_vec().as_slice()).unwrap();
    assert_eq!(decoded, value);
    decoded
}

#[test]
fn task_control_json_and_response_roundtrip() {
    use crate::task_mcp::{GetTaskRequest, TaskControlOperation};
    let operation = TaskControlOperation::Get(GetTaskRequest {
        task_id: "task-uuid".into(),
    });
    let operation_json = serde_json::to_string(&operation).unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&operation_json).unwrap(),
        serde_json::json!({"operation":"get", "request":{"task_id":"task-uuid"}})
    );
    let decoded = roundtrip(TaskControlRequest {
        caller: Some("session-uid".into()),
        operation_json,
    });
    assert!(
        matches!(serde_json::from_str::<TaskControlOperation>(&decoded.operation_json).unwrap(),
        TaskControlOperation::Get(request) if request.task_id == "task-uuid")
    );
    roundtrip(TaskControlRequest {
        caller: None,
        operation_json: serde_json::to_string(&TaskControlOperation::PlanLimits).unwrap(),
    });
    roundtrip(TaskControlResponse {
        result_json: r#"{"tasks":[]}"#.into(),
    });
}

#[test]
fn every_host_action_roundtrips() {
    for action in [
        HostAction::PrWatch(PrWatchAction {
            review_scope: None,
            command_json: serde_json::to_string(&crate::work::pr_watch::Command::Refresh).unwrap(),
        }),
        HostAction::StopTask(StopTaskAction {
            task_id: "task".into(),
        }),
        HostAction::CloseWorker(CloseWorkerAction {
            task_id: "task".into(),
            task_session_id: "session".into(),
        }),
        HostAction::SendDelegation(SendDelegationAction {
            session_uid: "uid".into(),
            delegation_id: "delegation".into(),
            finding_ids: vec!["finding".into()],
        }),
        HostAction::DismissDelegation(DismissDelegationAction {
            session_uid: "uid".into(),
            delegation_id: "delegation".into(),
        }),
        HostAction::LaunchFromUi(LaunchFromUiAction {
            task_id: "task".into(),
            preset_name: Some("Claude".into()),
        }),
        HostAction::LaunchFromUi(LaunchFromUiAction {
            task_id: "task".into(),
            preset_name: None,
        }),
    ] {
        roundtrip(HostActionRequest {
            action: Some(action),
        });
    }
    roundtrip(HostActionResponse {
        result_json: "null".into(),
    });
}

#[test]
fn watch_tasks_and_handshake_roundtrip_and_old_handshake_defaults() {
    roundtrip(WatchTasksRequest::default());
    roundtrip(WatchTasksEvent {
        pr_watch_json: Some(r#"{"watch":{"prs":{}}}"#.into()),
        revision: 42,
        workers: vec![TaskWorkerRow {
            task_id: "task".into(),
            task_session_id: "worker".into(),
            workspace: "workspace".into(),
            live: true,
            needs_input: true,
            agent_session_id: "attach-id".into(),
        }],
        ..Default::default()
    });
    roundtrip(WatchTasksEvent {
        pr_watch_json: None,
        revision: 43,
        workers: vec![],
        ..Default::default()
    });
    let handshake = roundtrip(wire::HandshakeResponse {
        protocol_version: PROTOCOL_VERSION,
        capabilities: vec![TASK_HOST_CAPABILITY.into()],
        owns_tasks: true,
        task_host_error: String::new(),
        task_activity: 3,
        ..Default::default()
    });
    assert!(handshake.owns_tasks);
    assert_eq!(handshake.task_activity, 3);
    assert_eq!(
        wire::HandshakeResponse::decode(&b"\x18\x01"[..])
            .unwrap()
            .task_activity,
        0
    );
    // Field 6 absent on pre-P3 agents.
    assert!(
        !wire::HandshakeResponse::decode(&b"\x18\x01"[..])
            .unwrap()
            .owns_tasks
    );
    assert_eq!(PROTOCOL_VERSION, 1);
}

use super::test_fixture as remote_fixture;

#[tokio::test]
async fn task_client_methods_roundtrip_over_loopback() {
    use tokio_stream::wrappers::TcpListenerStream;
    let fixture = remote_fixture::Fixture {
        task_activity: 3,
        ..Default::default()
    };
    let requests = fixture.requests.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(wire::git_term_agent_server::GitTermAgentServer::new(
                fixture,
            ))
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await
            .unwrap();
    });
    let client = RemoteAgentBackend::new(
        RemoteAgentClientConfig {
            remote_id: "fixture".into(),
            name: "fixture".into(),
            endpoint,
            token_ref: "fixture".into(),
        },
        |_| Ok("fixture-token".into()),
        "fixture",
    );
    let (handshake, activity) = client.handshake_with_task_activity().await.unwrap();
    assert!(handshake.owns_tasks);
    assert_eq!(activity, 3);
    requests.lock().unwrap().clear();
    let control = TaskControlRequest {
        caller: Some("session-uid".into()),
        operation_json: r#"{"operation":"plan_limits"}"#.into(),
    };
    assert_eq!(
        client
            .task_control(control.clone())
            .await
            .unwrap()
            .result_json,
        "null"
    );
    let action = HostAction::CloseWorker(CloseWorkerAction {
        task_id: "task".into(),
        task_session_id: "session".into(),
    });
    assert_eq!(
        client
            .host_action(action.clone())
            .await
            .unwrap()
            .result_json,
        "null"
    );
    let mut stream = client.watch_tasks().await.unwrap();
    assert_eq!(
        stream.message().await.unwrap(),
        Some(WatchTasksEvent {
            pr_watch_json: None,
            revision: 1,
            workers: vec![],
            ..Default::default()
        })
    );
    assert!(stream.message().await.unwrap().is_none());
    let recorded = requests.lock().unwrap();
    assert_eq!(recorded.len(), 3);
    assert_eq!(recorded[0].0, "task_control");
    assert_eq!(
        TaskControlRequest::decode(recorded[0].1.as_slice()).unwrap(),
        control
    );
    assert_eq!(recorded[1].0, "host_action");
    assert_eq!(
        HostActionRequest::decode(recorded[1].1.as_slice())
            .unwrap()
            .action,
        Some(action)
    );
    assert_eq!(recorded[2].0, "watch_tasks");
    assert_eq!(
        WatchTasksRequest::decode(recorded[2].1.as_slice()).unwrap(),
        WatchTasksRequest::default()
    );
    server.abort();
}
