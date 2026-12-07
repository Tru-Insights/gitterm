//! Narrow remote projection of the host's on-disk worker snapshot.
use super::*;
use gitterm_core::remote::protocol::v6::WorkerSummary;
use gitterm_core::tasks::{
    DelegationChild, DelegationStatus, TaskLifecycle, TaskRecord, TaskStore,
    WorkspaceLocationIdentity,
};

impl GitTermAgentService {
    #[allow(clippy::result_large_err)] // Matches the tonic service error contract.
    pub(super) fn worker_summaries(&self, name: &str) -> Result<Vec<WorkerSummary>, Status> {
        let matches: Vec<_> = self
            .host_workspaces()?
            .into_iter()
            .filter(|w| w.name == name)
            .collect();
        if matches.len() != 1 {
            return Err(Status::permission_denied(
                "workspace is missing or has a duplicate name",
            ));
        }
        let workspace = &matches[0];
        if !workspace.agent_enabled {
            return Err(Status::permission_denied("workspace is not agent-enabled"));
        }
        let root = match &self.workspace_config_root {
            Some(root) => root.as_path(),
            None => gitterm_core::config_paths::desktop_config_dir()
                .map_err(|_| Status::internal("resolve worker store root failed"))?,
        };
        // load is read-only: no TaskStore mutations, task-host writer or task lock.
        let store = TaskStore::load(TaskStore::path_for_config_root(root)).map_err(|e| {
            eprintln!("[agent] list worker summaries: {e}");
            Status::internal("read host worker store failed")
        })?;
        let tasks: Vec<_> = store.tasks().iter().filter(|t| {
            t.workspace.name == name
                && matches!(&t.workspace.location, WorkspaceLocationIdentity::Local { directory } if directory == Path::new(&workspace.dir))
        }).collect();
        let mut rows: Vec<_> = tasks.iter().map(|task| task_summary(task)).collect();
        for delegation in store
            .delegations()
            .iter()
            .filter(|d| d.parent.workspace == name)
        {
            let task = match &delegation.child {
                DelegationChild::TaskSession { task_id, .. } => {
                    tasks.iter().find(|t| t.task_id == *task_id).copied()
                }
                _ => None,
            };
            let mut row = task.map(task_summary).unwrap_or_else(|| WorkerSummary {
                // A review/consult has no task or safe title: its brief is an objective.
                title: delegation.kind.label().into(),
                state: delegation.status.label().into(),
                ..Default::default()
            });
            row.delegation_id = safe_text(&delegation.delegation_id, usize::MAX);
            row.delegation_kind = delegation.kind.label().into();
            row.delegation_status = delegation.status.label().into();
            row.needs_input |= delegation.status == DelegationStatus::Blocked;
            row.attention |= row.needs_input;
            row.updated_at = safe_text(&delegation.updated_at, usize::MAX);
            let handoff = task
                .and_then(|t| t.handoff.as_ref())
                .into_iter()
                .chain(delegation.result.as_ref().and_then(|r| r.handoff.as_ref()))
                .max_by_key(|h| chrono::DateTime::parse_from_rfc3339(&h.updated_at).ok());
            if let Some(handoff) = handoff {
                row.handoff_summary = safe_text(&handoff.summary, 300);
            }
            rows.push(row);
        }
        Ok(rows)
    }
}

fn task_summary(task: &TaskRecord) -> WorkerSummary {
    use gitterm_core::tasks::TaskAttentionReason;
    WorkerSummary {
        task_id: safe_text(&task.task_id, usize::MAX),
        title: safe_text(&task.title, usize::MAX),
        issue_key: task
            .issue
            .as_ref()
            .map(|i| safe_text(&i.key, usize::MAX))
            .unwrap_or_default(),
        state: match task.lifecycle {
            TaskLifecycle::Draft => "draft",
            TaskLifecycle::Preparing => "preparing",
            TaskLifecycle::Ready => "ready",
            TaskLifecycle::Queued => "queued",
            TaskLifecycle::Running => "running",
            TaskLifecycle::WaitingForInput => "waiting_for_input",
            TaskLifecycle::Completed => "completed",
            TaskLifecycle::Failed => "failed",
            TaskLifecycle::Stopped => "stopped",
            TaskLifecycle::Interrupted => "interrupted",
            TaskLifecycle::Archived => "archived",
        }
        .into(),
        attention: task.attention.reason.is_some() || task.attention.unread,
        needs_input: task.lifecycle == TaskLifecycle::WaitingForInput
            || task.attention.reason == Some(TaskAttentionReason::RequiresInput),
        branch: safe_text(&task.branch, usize::MAX),
        handoff_summary: task
            .handoff
            .as_ref()
            .map(|h| safe_text(&h.summary, 300))
            .unwrap_or_default(),
        updated_at: safe_text(&task.updated_at, usize::MAX),
        ..Default::default()
    }
}

// Summaries can mention absolute paths in prose. Redact path-bearing words
// rather than exporting host filesystem locations through a display field.
fn safe_text(text: &str, limit: usize) -> String {
    let redacted = text
        .split_whitespace()
        .map(|word| {
            let absolute = word.match_indices('/').any(|(at, _)| {
                at == 0
                    || !word[..at]
                        .chars()
                        .next_back()
                        .is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'))
            });
            if absolute
                || word.contains(":\\")
                || word.starts_with("\\\\")
                || word.contains("../")
                || word.contains("..\\")
            {
                "[path]"
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let mut chars = redacted.chars();
    let mut result: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        result.push('…');
    }
    result
}

#[cfg(test)]
mod tests {
    use super::super::super::protocol::v6::{
        ListWorkerSummariesRequest, ListWorkerSummariesResponse,
    };
    use super::*;
    use gitterm_core::tasks::*;
    use prost::Message;
    use serde_json::json;
    use tokio_stream::wrappers::TcpListenerStream;

    fn workspace(root: &Path, enabled: bool, duplicate: bool) {
        let w = json!({"name":"Orchard","abbrev":"O","color":"blue","dir":"/host/orchard","repos":[],"tabs":[],"run_chats_in_agent":enabled,"env":{"API_TOKEN":"fixture-env-secret"}});
        let workspaces = if duplicate {
            vec![w.clone(), w]
        } else {
            vec![w]
        };
        std::fs::write(
            root.join("workspaces.json"),
            json!({"active_workspace":0,"workspaces":workspaces}).to_string(),
        )
        .unwrap();
    }
    fn task() -> TaskRecord {
        let mut task = TaskRecord::new_draft(
            NewTaskRecord {
                task_id: "orchard-task".into(),
                title: "Fix orchard".into(),
                objective: "private-objective-secret /private/objective".into(),
                workspace: WorkspaceIdentity {
                    name: "Orchard".into(),
                    location: WorkspaceLocationIdentity::Local {
                        directory: "/host/orchard".into(),
                    },
                },
                repository: RepositoryIdentity {
                    common_dir: "/private/repo/.git".into(),
                    remote_url: None,
                },
                issue: Some(IssueReference {
                    provider: IssueProvider::Linear,
                    key: "TRU-150".into(),
                    url: None,
                }),
                base: GitBase {
                    reference: "v6".into(),
                    commit: "abcdef".into(),
                },
                branch: "task/orchard".into(),
                executor: ExecutorTarget::Local,
                harness: None,
                stopping_boundary: StoppingBoundary::ImplementUntilTestsPass,
            },
            "2026-01-01T00:00:00Z",
        );
        task.attention.reason = Some(TaskAttentionReason::RequiresInput);
        task.handoff = Some(TaskHandoff {
            summary: format!("Read `/private/handoff` {}", "é".repeat(350)),
            decisions: vec!["private-decision".into()],
            next_steps: vec![],
            blockers: vec![],
            updated_by_session_id: None,
            updated_at: task.updated_at.clone(),
        });
        task
    }
    fn document() -> TaskStoreDocument {
        let task = task();
        let mut other = task.clone();
        other.task_id = "other-task".into();
        other.title = "private-other-title".into();
        other.workspace.name = "Other".into();
        let delegation = Delegation::new_requested(
            NewDelegation {
                kind: DelegationKind::Implement,
                parent: DelegationParent {
                    session_uid: "parent".into(),
                    chat_session_id: None,
                    workspace: "Orchard".into(),
                    cwd: "/host/orchard".into(),
                },
                child: DelegationChild::TaskSession {
                    task_id: task.task_id.clone(),
                    task_session_id: None,
                    conversation: None,
                    preset_name: None,
                    model: None,
                    role: None,
                },
                brief: "private-delegation-objective /private/brief".into(),
                target: None,
                previous: None,
                options: Default::default(),
            },
            "2026-01-01T00:00:00Z",
        );
        let mut other_delegation = delegation.clone();
        other_delegation.delegation_id = "other-delegation".into();
        other_delegation.parent.workspace = "Other".into();
        let mut consult = delegation.clone();
        consult.delegation_id = "consult".into();
        consult.kind = DelegationKind::Consult;
        consult.child = DelegationChild::CodexConsult {
            thread_id: None,
            model: None,
        };
        TaskStoreDocument {
            tasks: vec![task, other],
            delegations: vec![delegation, other_delegation, consult],
            ..Default::default()
        }
    }

    #[test]
    fn worker_summaries_redact_paths_in_display_fields() {
        for path in [
            "/private/file",
            "'/private/file'",
            "`/private/file`",
            "root=/private/file",
            "(x:/private/file)",
            "C:\\private\\file",
            "\\\\server\\file",
            "../../private/file",
            "~/private/file",
        ] {
            assert_eq!(
                safe_text(&format!("See {path} next"), 300),
                "See [path] next"
            );
        }
        assert_eq!(safe_text("task/orchard", usize::MAX), "task/orchard");
    }

    #[test]
    fn worker_summaries_scope_projection_and_read_only_store() {
        let root = tempfile::tempdir().unwrap();
        workspace(root.path(), true, false);
        let path = root.path().join("tasks.json");
        let mut value = serde_json::to_value(document()).unwrap();
        value["env"] = json!({"TOKEN":"fixture-env-secret"});
        let before = serde_json::to_vec(&value).unwrap();
        std::fs::write(&path, &before).unwrap();
        // A writer may be holding its lock. This route must neither acquire nor modify it.
        let _lock = gitterm_core::state_lock::StateLock::try_acquire(
            root.path(),
            gitterm_core::state_lock::TASK_LOCK_FILE,
        )
        .unwrap()
        .unwrap();
        let service = GitTermAgentService::new("fixture".into())
            .with_workspace_config_root(root.path().into());
        let rows = service.worker_summaries("Orchard").unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].task_id, "orchard-task");
        assert_eq!(rows[0].issue_key, "TRU-150");
        assert_eq!(rows[0].state, "draft");
        assert!(rows[0].attention && rows[0].needs_input);
        assert_eq!(rows[0].branch, "task/orchard");
        assert!(rows[0].handoff_summary.ends_with('…'));
        assert_eq!(rows[0].handoff_summary.chars().count(), 301);
        assert_eq!(rows[1].delegation_kind, "implement");
        assert_eq!(rows[1].delegation_status, "requested");
        assert_eq!(rows[2].title, "consult");
        assert!(rows[2].task_id.is_empty());
        let wire = ListWorkerSummariesResponse { workers: rows }.encode_to_vec();
        let wire = String::from_utf8_lossy(&wire);
        for private in [
            "private-objective",
            "private-delegation",
            "private-other",
            "private-decision",
            "fixture-env-secret",
            "/private/",
            "/host/",
        ] {
            assert!(!wire.contains(private), "exported {private}");
        }
        assert_eq!(std::fs::read(path).unwrap(), before);
        assert!(gitterm_core::state_lock::StateLock::try_acquire(
            root.path(),
            gitterm_core::state_lock::TASK_LOCK_FILE
        )
        .unwrap()
        .is_none());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 3);
    }

    #[test]
    fn worker_summaries_use_latest_handoff_for_delegation() {
        let root = tempfile::tempdir().unwrap();
        workspace(root.path(), true, false);
        let mut document = document();
        let mut older = document.tasks[0].handoff.clone().unwrap();
        older.summary = "Older delegation result".into();
        older.updated_at = "2025-01-01T00:00:00Z".into();
        document.delegations[0].status = DelegationStatus::Completed;
        document.delegations[0].result = Some(DelegationResult {
            handoff: Some(older),
            ..Default::default()
        });
        std::fs::write(
            root.path().join("tasks.json"),
            serde_json::to_vec(&document).unwrap(),
        )
        .unwrap();
        let service = GitTermAgentService::new("fixture".into())
            .with_workspace_config_root(root.path().into());
        let rows = service.worker_summaries("Orchard").unwrap();
        assert_eq!(rows[1].handoff_summary, rows[0].handoff_summary);
    }

    #[test]
    fn worker_summaries_refuse_disabled_ambiguous_missing_and_invalid_store() {
        let root = tempfile::tempdir().unwrap();
        let service = GitTermAgentService::new("fixture".into())
            .with_workspace_config_root(root.path().into());
        for (enabled, duplicate) in [(false, false), (true, true)] {
            workspace(root.path(), enabled, duplicate);
            assert_eq!(
                service.worker_summaries("Orchard").unwrap_err().code(),
                tonic::Code::PermissionDenied
            );
        }
        workspace(root.path(), true, false);
        assert_eq!(
            service.worker_summaries("Other").unwrap_err().code(),
            tonic::Code::PermissionDenied
        );
        assert!(service.worker_summaries("Orchard").unwrap().is_empty());
        std::fs::write(root.path().join("tasks.json"), b"invalid").unwrap();
        assert_eq!(
            service.worker_summaries("Orchard").unwrap_err().code(),
            tonic::Code::Internal
        );
    }

    #[tokio::test]
    #[allow(clippy::result_large_err)] // tonic interceptor signature
    async fn worker_summaries_authenticated_client_decodes_rows() {
        let root = tempfile::tempdir().unwrap();
        workspace(root.path(), true, false);
        std::fs::write(
            root.path().join("tasks.json"),
            serde_json::to_vec(&document()).unwrap(),
        )
        .unwrap();
        let service = GitTermAgentService::new("fixture".into())
            .with_workspace_config_root(root.path().into());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            Server::builder()
                .add_service(GitTermAgentServer::with_interceptor(
                    service,
                    |r: Request<()>| {
                        if is_authorized_metadata(r.metadata(), "fixture-token") {
                            Ok(r)
                        } else {
                            Err(Status::unauthenticated("bad token"))
                        }
                    },
                ))
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
                .unwrap();
        });
        let mut client =
            super::super::super::protocol::v6::git_term_agent_client::GitTermAgentClient::connect(
                format!("http://{addr}"),
            )
            .await
            .unwrap();
        assert_eq!(
            client
                .list_worker_summaries(Request::new(ListWorkerSummariesRequest {
                    workspace: "Orchard".into()
                }))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::Unauthenticated
        );
        let backend = gitterm_core::remote::client::RemoteAgentBackend::new(
            gitterm_core::remote::client::RemoteAgentClientConfig {
                remote_id: "fixture".into(),
                name: "fixture".into(),
                endpoint: format!("http://{addr}"),
                token_ref: "fixture".into(),
            },
            |_| Ok("fixture-token".into()),
            "fixture",
        );
        let handshake = backend.handshake().await.unwrap();
        assert_eq!(handshake.protocol_version, PROTOCOL_VERSION);
        assert!(handshake
            .capabilities
            .iter()
            .any(|c| c == "worker_summaries"));
        let rows = backend
            .list_worker_summaries("Orchard".into())
            .await
            .unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].title, "Fix orchard");
        assert!(rows[0].needs_input);
        server.abort();
    }
}
