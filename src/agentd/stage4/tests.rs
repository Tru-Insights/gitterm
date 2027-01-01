//! Slice 1 contract tests: the proto change is additive, and the local
//! principal tells owner-only callers from verified devices.

use std::sync::Arc;

use prost::Message;
use prost_types::{FileDescriptorProto, FileDescriptorSet};
use tonic::Request;

use super::principal::LocalPrincipal;
use crate::agentd::device_identity::{DesktopIdentity, MemoryBinding, OsBinding, OwnerProof};
use crate::agentd::local_owner_server::LocalOwnerConnection;
use crate::agentd::protocol::v6::HandshakeResponse;
use gitterm_core::remote::local_owner::{device_proof, DEVICE_METADATA};

const CURRENT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/agent_v6_descriptor.bin"));
/// `proto/gitterm/agent/v6/agent.proto` as it was before Stage 4, kept in
/// `tests/fixtures/proto/pre-stage4`.
const BEFORE: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/agent_v6_pre_stage4_descriptor.bin"
));

fn agent_file(bytes: &[u8]) -> FileDescriptorProto {
    FileDescriptorSet::decode(bytes)
        .unwrap()
        .file
        .into_iter()
        .find(|file| file.package() == "gitterm.agent.v6")
        .expect("agent proto in descriptor set")
}

#[test]
fn stage4_proto_additive() {
    let before = agent_file(BEFORE);
    let after = agent_file(CURRENT);
    assert_eq!(before.package, after.package);
    assert_eq!(before.options, after.options);
    // Preserve earlier fields and message structure across later additive stages.
    for message in &before.message_type {
        let current = after
            .message_type
            .iter()
            .find(|candidate| candidate.name == message.name)
            .unwrap_or_else(|| panic!("message {} was removed", message.name()));
        let mut current = current.clone();
        let added_fields: &[(i32, &str)] = match message.name() {
            "HandshakeResponse" => &[(10, "subsystems")],
            "WatchTasksRequest" => &[(1, "pr_deltas"), (2, "progress"), (3, "presence")],
            "WatchTasksEvent" => &[
                (6, "subsystems"),
                (7, "task_progress"),
                (8, "task_presence"),
                (9, "durable_changes"),
                (10, "archive_busy_task_ids"),
                (11, "queued_limit_labels"),
                (12, "queued_delegation_limit_labels"),
            ],
            "CatalogSnapshotRequest" => &[(1, "repo_keys")],
            "CatalogDocument" => &[(5, "repo_keys_follow")],
            "CatalogWatchEvent" => &[(3, "repo_keys")],
            "PrWatchAction" => &[(2, "review_scope")],
            "TerminalOutput" => &[(4, "run_url"), (5, "folder")],
            "ListDirRequest" => &[(5, "workspace_uid"), (6, "root_id"), (7, "relative_path")],
            "ReadFileRequest" => &[
                (5, "workspace_uid"),
                (6, "root_id"),
                (7, "relative_path"),
                (8, "if_signature"),
                (9, "provider_checkout_id"),
            ],
            "ReadFileChunk" => &[(4, "signature"), (5, "unchanged")],
            "AgentActivity" => &[(8, "dictations")],
            "PreviewClaude" => &[(4, "search_path")],
            "Session" => &[(10, "git_root")],
            "StartSessionRequest" => &[
                (10, "local_browser"),
                (11, "placement"),
                (12, "ensure_workspace_docs"),
                (13, "preparation"),
            ],
            "AttachRequest" => &[(7, "placement"), (8, "folder_events")],
            "TaskHostEvent" => &[(10, "task_host_error_changed"), (11, "browser_revision")],
            "ChatRegistered" => &[(7, "acp_binding")],
            "ReplayDone" => &[(2, "link_generation")],
            "ClaudeChatServerMessage" => &[(5, "followed_checkout")],
            "HostActionRequest" => &[
                (15, "inspect_task_worktree"),
                (16, "archive_finished_tasks"),
                (17, "snapshot_maintenance"),
            ],
            _ => &[],
        };
        current
            .field
            .retain(|field| !added_fields.contains(&(field.number(), field.name())));
        // Each added map field also adds its generated entry message.
        if message.name() == "WatchTasksEvent" {
            current.nested_type.retain(|entry| {
                !matches!(
                    entry.name(),
                    "QueuedLimitLabelsEntry" | "QueuedDelegationLimitLabelsEntry"
                )
            });
        }
        assert_eq!(message, &current, "message {} changed", message.name());
    }
    for kind in &before.enum_type {
        let current = after
            .enum_type
            .iter()
            .find(|candidate| candidate.name == kind.name)
            .unwrap_or_else(|| panic!("enum {} was removed", kind.name()));
        assert_eq!(kind, current, "enum {} changed", kind.name());
    }
    // Every earlier service keeps every RPC with the same input, output and
    // streaming shape.
    for service in &before.service {
        let current = after
            .service
            .iter()
            .find(|candidate| candidate.name == service.name)
            .unwrap_or_else(|| panic!("service {} was removed", service.name()));
        for method in &service.method {
            let now = current
                .method
                .iter()
                .find(|candidate| candidate.name == method.name)
                .unwrap_or_else(|| panic!("rpc {}.{} was removed", service.name(), method.name()));
            assert_eq!(
                method,
                now,
                "rpc {}.{} changed",
                service.name(),
                method.name()
            );
        }
    }
    // Keep the service additions since the pre-Stage-4 fixture explicit.
    let mut added: Vec<_> = after
        .service
        .iter()
        .map(|service| service.name())
        .filter(|name| !before.service.iter().any(|old| old.name() == *name))
        .collect();
    added.sort_unstable();
    assert_eq!(
        added,
        [
            "Artifacts",
            "Attention",
            "Connections",
            "DevicePresentation",
            "Dictation",
            "Find",
            "HostSettings",
            "Hosts",
            "Lifecycle",
            "Preview",
            "Repo",
            "ReviewMarks",
            "Stage4Activation",
            "TerminalLogs",
            "Work"
        ]
    );
}

/// A `HandshakeResponse` as an agent from before Stage 4 encodes it.
fn old_handshake_bytes() -> Vec<u8> {
    fn string(field: u8, text: &str) -> Vec<u8> {
        let mut bytes = vec![field << 3 | 2, text.len() as u8];
        bytes.extend_from_slice(text.as_bytes());
        bytes
    }
    let mut bytes = Vec::new();
    bytes.extend(string(1, "agent"));
    bytes.extend(string(2, "6.0.0"));
    bytes.extend([3 << 3, 6]);
    bytes.extend(string(4, "handshake"));
    bytes.extend(string(4, "workspace_catalog_v1"));
    bytes.extend(string(5, "/Users/fixture"));
    bytes.extend([6 << 3, 1]);
    bytes.extend([7 << 3, 3]);
    bytes.extend(string(8, "busy"));
    bytes.extend(string(9, "installation"));
    bytes
}

#[test]
fn old_handshake_response_decodes_unchanged() {
    let bytes = old_handshake_bytes();
    let decoded = HandshakeResponse::decode(bytes.as_slice()).unwrap();
    assert_eq!(
        decoded,
        HandshakeResponse {
            agent_name: "agent".into(),
            agent_version: "6.0.0".into(),
            protocol_version: 6,
            capabilities: vec!["handshake".into(), "workspace_catalog_v1".into()],
            home_dir: "/Users/fixture".into(),
            owns_tasks: true,
            task_activity: 3,
            task_host_error: "busy".into(),
            installation_id: "installation".into(),
            subsystems: Vec::new(),
        }
    );
    assert_eq!(decoded.encode_to_vec(), bytes);
}

fn request(owner: bool, proof: Option<String>) -> Request<()> {
    let mut request = Request::new(());
    if owner {
        request.extensions_mut().insert(LocalOwnerConnection {
            peer: "127.0.0.1:9".parse().unwrap(),
            stores: Default::default(),
        });
    }
    if let Some(proof) = proof {
        request
            .metadata_mut()
            .insert(DEVICE_METADATA, proof.parse().unwrap());
    }
    request
}

#[tokio::test]
async fn local_principal_split() {
    let root = tempfile::tempdir().unwrap();
    let os = Arc::new(MemoryBinding::default());
    let identity = DesktopIdentity::new(root.path(), os as Arc<dyn OsBinding>);
    let owner = OwnerProof::from_local_owner_connection();
    let a = identity.enroll(&owner, "enroll-a", &[1; 32], "a").unwrap();
    let b = identity.enroll(&owner, "enroll-b", &[2; 32], "b").unwrap();
    assert_ne!(a.device_id, b.device_id);

    // Owner proof alone: a principal with no device.
    let owner_only = LocalPrincipal::extract(&request(true, None), Some(&identity))
        .await
        .unwrap()
        .expect("local principal");
    assert!(owner_only.device.is_none());
    assert_eq!(
        owner_only.device().unwrap_err().code(),
        tonic::Code::PermissionDenied
    );

    // Owner proof plus each device's own proof: that device, and only it.
    for (receipt, secret) in [(&a, [1; 32]), (&b, [2; 32])] {
        let principal = LocalPrincipal::extract(
            &request(true, Some(device_proof(&receipt.device_id, &secret))),
            Some(&identity),
        )
        .await
        .unwrap()
        .expect("local principal");
        assert_eq!(principal.device().unwrap().device_id, receipt.device_id);
    }

    // A forged proof (A's ID with B's secret, or an unknown ID) yields
    // neither device: it is refused, never downgraded to owner-only.
    for forged in [
        device_proof(&a.device_id, &[2; 32]),
        device_proof("00000000-0000-0000-0000-000000000000", &[1; 32]),
        "not-a-proof".to_string(),
    ] {
        let refused = LocalPrincipal::extract(&request(true, Some(forged)), Some(&identity)).await;
        assert!(refused.is_err());
    }

    // Without the owner proof there is no local principal, even with a
    // valid device proof.
    assert!(LocalPrincipal::extract(
        &request(false, Some(device_proof(&a.device_id, &[1; 32]))),
        Some(&identity)
    )
    .await
    .unwrap()
    .is_none());
}

pub(super) fn handshake(
    local_owner: bool,
    stores: Option<&str>,
) -> Request<crate::agentd::protocol::v6::HandshakeRequest> {
    let mut request =
        request(local_owner, None).map(|()| crate::agentd::protocol::v6::HandshakeRequest {
            client_name: "fixture".into(),
            client_version: "0".into(),
            protocol_version: crate::agentd::server::PROTOCOL_VERSION,
        });
    if let Some(stores) = stores {
        request
            .metadata_mut()
            .insert(gitterm_core::stage4::STORES_HEADER, stores.parse().unwrap());
    }
    request
}

#[tokio::test]
async fn floor_refuses_unnamed_local_desktop_handshakes() {
    use super::floor::Stage4Floor;
    use crate::agentd::protocol::v6::git_term_agent_server::GitTermAgent;
    use crate::agentd::server::GitTermAgentService;

    let service = GitTermAgentService::new("fixture".into())
        .with_stage4_floor(Stage4Floor::with_active(&["x"]));
    let refused = service.handshake(handshake(true, None)).await.unwrap_err();
    assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
    assert!(refused
        .message()
        .starts_with(gitterm_core::stage4::UPDATE_APP));
    assert!(service.handshake(handshake(true, Some("d"))).await.is_err());
    // Positive control: naming the active handoff is admitted.
    service.handshake(handshake(true, Some("x"))).await.unwrap();
    // Callers that are not a local desktop (here: no local-owner proof and
    // no desktop pid) are not subject to the floor.
    service.handshake(handshake(false, None)).await.unwrap();
    // An empty floor (slice 1) admits a client that names nothing.
    GitTermAgentService::new("fixture".into())
        .with_stage4_floor(Stage4Floor::with_active(&[]))
        .handshake(handshake(true, None))
        .await
        .unwrap();
}

#[test]
fn archive_stopped_request_is_fail_closed_for_older_agents() {
    use crate::agentd::protocol::v6::{ArchiveFinishedTasksAction, TaskWorkspaceScope};

    #[derive(Clone, PartialEq, prost::Message)]
    struct LegacyArchive {
        #[prost(message, optional, tag = "1")]
        workspace: Option<TaskWorkspaceScope>,
        #[prost(message, optional, tag = "2")]
        stopped: Option<LegacyStopped>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    struct LegacyStopped {
        #[prost(message, optional, tag = "1")]
        workspace: Option<TaskWorkspaceScope>,
    }

    let workspace = TaskWorkspaceScope {
        dir: "/fixture".into(),
        root: "/fixture".into(),
        remote_id: None,
    };
    let stopped = ArchiveFinishedTasksAction {
        workspace: None,
        stopped_task_ids: vec!["fixture-task".into()],
    };
    let old_request = LegacyArchive::decode(stopped.encode_to_vec().as_slice()).unwrap();
    assert!(old_request.workspace.is_none() && old_request.stopped.is_none());

    let legacy_stopped = LegacyArchive {
        workspace: None,
        stopped: Some(LegacyStopped {
            workspace: Some(workspace.clone()),
        }),
    };
    let decoded =
        ArchiveFinishedTasksAction::decode(legacy_stopped.encode_to_vec().as_slice()).unwrap();
    assert_eq!(decoded, ArchiveFinishedTasksAction::default());

    let old_request = LegacyArchive {
        workspace: Some(workspace.clone()),
        stopped: None,
    };
    let finished =
        ArchiveFinishedTasksAction::decode(old_request.encode_to_vec().as_slice()).unwrap();
    assert_eq!(finished.workspace, Some(workspace));
    assert!(finished.stopped_task_ids.is_empty());
}
