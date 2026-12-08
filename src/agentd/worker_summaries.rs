//! Narrow remote projection of the host's on-disk worker snapshot.
use super::*;
use gitterm_core::chat::tool_input::resolve_for_match;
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
        let roots: Vec<_> = std::iter::once(&workspace.dir)
            .chain(workspace.repos.iter())
            .filter_map(|root| provenance_path(Path::new(root)))
            .collect();
        for delegation in store.delegations().iter().filter(|d| {
            d.parent.workspace == name
                && provenance_path(&d.parent.cwd)
                    .is_some_and(|cwd| roots.iter().any(|root| cwd.starts_with(root)))
        }) {
            let task = match &delegation.child {
                DelegationChild::TaskSession { task_id, .. } => {
                    store.tasks().iter().find(|t| t.task_id == *task_id)
                }
                _ => None,
            };
            let mut row = task.map(task_summary).unwrap_or_else(|| WorkerSummary {
                // A review/consult has no task or safe title: its brief is an objective.
                title: delegation.kind.label().into(),
                state: delegation.status.label().into(),
                ..Default::default()
            });
            row.parent_session_uid = delegation.parent.session_uid.clone();
            row.delegation_id = safe_text(&delegation.delegation_id);
            row.delegation_kind = delegation.kind.label().into();
            row.delegation_status = delegation.status.label().into();
            row.needs_input |= delegation.status == DelegationStatus::Blocked;
            row.attention |= row.needs_input;
            row.updated_at = safe_text(&delegation.updated_at);
            row.created_at = safe_text(&delegation.created_at);
            rows.push(row);
        }
        Ok(rows)
    }
}

fn provenance_path(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    std::fs::canonicalize(path).ok().or_else(|| {
        // Removed work directories still have provenance. Reject unresolved `..`
        // rather than folding it before a symlink and admitting an outside path.
        (!path
            .components()
            .any(|part| part == std::path::Component::ParentDir))
        .then(|| resolve_for_match(path))
    })
}

fn task_summary(task: &TaskRecord) -> WorkerSummary {
    use gitterm_core::tasks::TaskAttentionReason;
    WorkerSummary {
        task_id: safe_text(&task.task_id),
        title: safe_text(&task.title),
        issue_key: task
            .issue
            .as_ref()
            .map(|i| safe_text(&i.key))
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
        branch: safe_text(&task.branch),
        updated_at: safe_text(&task.updated_at),
        created_at: safe_text(&task.created_at),
        ..Default::default()
    }
}

// Display fields can mention paths in prose; none may export host locations.
fn safe_text(text: &str) -> String {
    text.split_whitespace()
        .map(|word| {
            // Split prose delimiters before checking home and UNC prefixes.
            let private_path = word
                .split(['=', ':'])
                .map(|part| {
                    part.trim_matches(|c: char| {
                        !c.is_alphanumeric() && !matches!(c, '~' | '/' | '\\')
                    })
                })
                .any(|part| {
                    part.starts_with("\\\\") || (part.starts_with('~') && part.contains('/'))
                });
            let absolute = word.match_indices('/').any(|(at, _)| {
                at == 0
                    || !word[..at]
                        .chars()
                        .next_back()
                        .is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'))
            });
            if absolute
                || word.contains(":\\")
                || private_path
                || word.contains("../")
                || word.contains("..\\")
            {
                "[path]"
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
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
            assert_eq!(safe_text(&format!("See {path} next")), "See [path] next");
        }
        assert_eq!(safe_text("task/orchard"), "task/orchard");
    }

    #[test]
    fn worker_summaries_scope_projection_and_read_only_store() {
        let root = tempfile::tempdir().unwrap();
        workspace(root.path(), true, false);
        let path = root.path().join("tasks.json");
        let mut value = serde_json::to_value(document()).unwrap();
        value["env"] = json!({"TOKEN":"fixture-env-secret"});
        value["delegations"][0]["created_at"] = json!("2026-01-01T00:01:00Z");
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
        assert_eq!(rows[1].delegation_kind, "implement");
        assert_eq!(rows[1].delegation_status, "requested");
        assert_eq!(rows[0].created_at, "2026-01-01T00:00:00Z");
        assert_eq!(rows[1].created_at, "2026-01-01T00:01:00Z");
        assert_eq!(rows[2].created_at, "2026-01-01T00:00:00Z");
        assert_eq!(rows[2].title, "consult");
        assert!(rows[2].task_id.is_empty());
        assert_eq!(rows[1].parent_session_uid, "parent");
        assert_eq!(rows[2].parent_session_uid, "parent");
        assert!(rows[0].parent_session_uid.is_empty());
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
    fn worker_summaries_never_export_task_or_delegation_handoff_text() {
        let root = tempfile::tempdir().unwrap();
        workspace(root.path(), true, false);
        let mut document = document();
        document.tasks[0].handoff.as_mut().unwrap().summary =
            "FIXTURE_TASK_CREDENTIAL objective-from-screen".into();
        for delegation in &mut document.delegations {
            delegation.status = DelegationStatus::Completed;
            let mut handoff = document.tasks[0].handoff.clone().unwrap();
            handoff.summary = "FIXTURE_DELEGATION_CREDENTIAL objective-from-screen".into();
            delegation.result = Some(DelegationResult {
                handoff: Some(handoff),
                ..Default::default()
            });
        }
        std::fs::write(
            root.path().join("tasks.json"),
            serde_json::to_vec(&document).unwrap(),
        )
        .unwrap();
        let service = GitTermAgentService::new("fixture".into())
            .with_workspace_config_root(root.path().into());
        let rows = service.worker_summaries("Orchard").unwrap();
        assert_eq!(rows.len(), 3);
        for row in rows {
            let wire = row.encode_to_vec();
            let wire = String::from_utf8_lossy(&wire);
            assert!(!wire.contains("CREDENTIAL"));
            assert!(!wire.contains("objective-from-screen"));
        }
    }

    #[test]
    fn worker_summaries_reject_reused_workspace_name_with_wrong_parent_provenance() {
        let root = tempfile::tempdir().unwrap();
        workspace(root.path(), true, false);
        let mut document = document();
        let prototype = document.delegations[0].clone();
        document.delegations.clear();
        for (id, parent_workspace, cwd) in [
            ("nested", "Orchard", "/host/orchard/nested"),
            ("repo", "Orchard", "/host/repo/src"),
            ("old", "Orchard", "/host/old-orchard"),
            ("prefix", "Orchard", "/host/orchard-other"),
            ("escape", "Orchard", "/host/orchard/../elsewhere"),
            ("relative", "Orchard", "relative/path"),
            ("wrong-name", "Other", "/host/orchard"),
        ] {
            let mut delegation = prototype.clone();
            delegation.delegation_id = id.into();
            delegation.parent.workspace = parent_workspace.into();
            delegation.parent.cwd = cwd.into();
            document.delegations.push(delegation);
        }
        let path = root.path().join("workspaces.json");
        let mut config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        config["workspaces"][0]["repos"] = json!(["/host/repo"]);
        std::fs::write(path, serde_json::to_vec(&config).unwrap()).unwrap();
        std::fs::write(
            root.path().join("tasks.json"),
            serde_json::to_vec(&document).unwrap(),
        )
        .unwrap();
        let service = GitTermAgentService::new("fixture".into())
            .with_workspace_config_root(root.path().into());
        let rows = service.worker_summaries("Orchard").unwrap();
        assert_eq!(
            rows.iter()
                .filter(|r| !r.delegation_id.is_empty())
                .map(|r| r.delegation_id.as_str())
                .collect::<Vec<_>>(),
            ["nested", "repo"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn worker_summaries_reject_symlink_parent_escape() {
        let root = tempfile::tempdir().unwrap();
        let workspace_dir = root.path().join("workspace");
        let outside = root.path().join("outside/nested");
        std::fs::create_dir_all(&workspace_dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, workspace_dir.join("link")).unwrap();
        workspace(root.path(), true, false);
        let path = root.path().join("workspaces.json");
        let mut config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        config["workspaces"][0]["dir"] = json!(workspace_dir);
        std::fs::write(path, serde_json::to_vec(&config).unwrap()).unwrap();
        let mut document = document();
        document.tasks.clear();
        let prototype = document.delegations[2].clone();
        document.delegations.clear();
        for (index, cwd) in [
            workspace_dir.clone(),
            workspace_dir.join("link"),
            workspace_dir.join("link/.."),
            workspace_dir.join("link/../removed"),
        ]
        .into_iter()
        .enumerate()
        {
            let mut delegation = prototype.clone();
            delegation.delegation_id = index.to_string();
            delegation.parent.cwd = cwd;
            document.delegations.push(delegation);
        }
        std::fs::write(
            root.path().join("tasks.json"),
            serde_json::to_vec(&document).unwrap(),
        )
        .unwrap();
        let service = GitTermAgentService::new("fixture".into())
            .with_workspace_config_root(root.path().into());
        let rows = service.worker_summaries("Orchard").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].delegation_id, "0");
    }

    #[test]
    fn worker_summaries_resolve_admitted_child_from_full_store_only() {
        let root = tempfile::tempdir().unwrap();
        workspace(root.path(), true, false);
        let mut document = document();
        document.tasks[0].workspace.name = "repo-basename".into();
        document.tasks[0].workspace.location = WorkspaceLocationIdentity::Local {
            directory: "/host/repo".into(),
        };
        document.delegations[1].parent.workspace = "Orchard".into();
        document.delegations[1].parent.cwd = "/host/old-orchard".into();
        std::fs::write(
            root.path().join("tasks.json"),
            serde_json::to_vec(&document).unwrap(),
        )
        .unwrap();
        let service = GitTermAgentService::new("fixture".into())
            .with_workspace_config_root(root.path().into());
        let rows = service.worker_summaries("Orchard").unwrap();
        assert_eq!(
            rows.iter()
                .filter(|r| r.delegation_id != "other-delegation")
                .count(),
            2
        );
        let row = rows
            .iter()
            .find(|r| r.delegation_kind == "implement" && r.delegation_id != "other-delegation")
            .unwrap();
        assert_eq!(row.task_id, "orchard-task");
        assert_eq!(row.title, "Fix orchard");
        assert_eq!(row.issue_key, "TRU-150");
        assert_eq!(row.branch, "task/orchard");
        assert!(row.attention && row.needs_input);
        assert_eq!(
            rows.len(),
            2,
            "full-store lookup must not admit other delegations or tasks"
        );
    }

    #[test]
    fn worker_summaries_redact_qualified_homes_and_wrapped_unc_titles() {
        for path in [
            "~otheruser/private/file",
            "~other.user/private/file",
            r"\\server\share\file",
        ] {
            for (open, close) in [
                ("", ""),
                ("`", "`"),
                ("'", "'"),
                ("\"", "\""),
                ("(", "),"),
                ("[", "];"),
                ("root=", "!"),
                ("...", "."),
                ("“", "”),"),
            ] {
                let mut task = task();
                task.title = format!("Check {open}{path}{close} next");
                assert_eq!(task_summary(&task).title, "Check [path] next");
            }
        }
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
