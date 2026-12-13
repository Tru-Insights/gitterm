//! Narrow remote projection of the host's on-disk worker snapshot.
use super::*;
use gitterm_core::chat::tool_input::resolve_for_match;
use gitterm_core::remote::protocol::v6::WorkerSummary;
use gitterm_core::tasks::{
    DelegationChild, DelegationStatus, TaskLifecycle, TaskRecord, TaskStore,
    WorkspaceLocationIdentity,
};

#[cfg(test)]
#[derive(Default)]
pub(super) struct SummaryReads {
    catalogs: std::sync::atomic::AtomicUsize,
    stores: std::sync::atomic::AtomicUsize,
    tasks: std::sync::atomic::AtomicUsize,
    delegations: std::sync::atomic::AtomicUsize,
}

impl GitTermAgentService {
    #[cfg(test)]
    #[allow(clippy::result_large_err)]
    pub(super) fn worker_summaries(&self, name: &str) -> Result<Vec<WorkerSummary>, Status> {
        Ok(self
            .worker_summary_response(
                gitterm_core::remote::protocol::v6::ListWorkerSummariesRequest {
                    workspace: name.into(),
                    ..Default::default()
                },
            )?
            .workers)
    }

    #[allow(clippy::result_large_err)] // Matches the tonic service error contract.
    pub(super) fn worker_summary_response(
        &self,
        request: gitterm_core::remote::protocol::v6::ListWorkerSummariesRequest,
    ) -> Result<gitterm_core::remote::protocol::v6::ListWorkerSummariesResponse, Status> {
        use gitterm_core::remote::protocol::v6::{
            ListWorkerSummariesResponse, WorkspaceWorkerSummaries,
        };
        use std::collections::{HashMap, HashSet};
        let single = !request.workspace.is_empty();
        if single && !request.workspaces.is_empty() {
            return Err(Status::invalid_argument(
                "mixed single and batch workspace selection",
            ));
        }
        let names = if single {
            vec![request.workspace]
        } else {
            request.workspaces
        };
        let selected: HashSet<_> = names.iter().map(String::as_str).collect();
        if names.is_empty()
            || names.len() > 256
            || selected.len() != names.len()
            || selected.contains("")
        {
            return Err(Status::invalid_argument(
                "select 1 to 256 distinct nonempty workspace names",
            ));
        }
        #[cfg(test)]
        self.summary_reads
            .catalogs
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let catalog = self.host_workspaces()?;
        let mut by_name = HashMap::new();
        for workspace in &catalog {
            by_name
                .entry(workspace.name.as_str())
                .and_modify(|entry| *entry = None)
                .or_insert(Some(workspace));
        }
        let mut roots = Vec::with_capacity(names.len());
        let mut directories = Vec::with_capacity(names.len());
        let mut groups = Vec::with_capacity(names.len());
        let mut indices = HashMap::new();
        for name in &names {
            let workspace = by_name.get(name.as_str()).and_then(|w| *w).ok_or_else(|| {
                Status::permission_denied("workspace is missing or has a duplicate name")
            })?;
            if !workspace.agent_enabled {
                return Err(Status::permission_denied("workspace is not agent-enabled"));
            }
            indices.insert(name.as_str(), groups.len());
            directories.push(Path::new(&workspace.dir));
            roots.push(
                std::iter::once(&workspace.dir)
                    .chain(workspace.repos.iter())
                    .filter_map(|root| provenance_path(Path::new(root)))
                    .collect::<Vec<_>>(),
            );
            groups.push(WorkspaceWorkerSummaries {
                workspace: name.clone(),
                workers: vec![],
            });
        }
        let task_path = match &self.tasks {
            Some(tasks) => tasks.task_store_path(),
            #[cfg(test)]
            None if self.task_host_error.is_empty() => {
                TaskStore::path_for_config_root(self.workspace_config_root()?)
            }
            None => return Err(Status::unavailable("Agent task store is unavailable")),
        };
        // One read-only snapshot for the whole request, with no writer/host lock.
        #[cfg(test)]
        self.summary_reads
            .stores
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let store = TaskStore::load(task_path).map_err(|e| {
            eprintln!("[agent] list worker summaries: {e}");
            Status::internal("read host worker store failed")
        })?;
        let mut tasks = HashMap::new();
        for task in store.tasks() {
            #[cfg(test)]
            self.summary_reads
                .tasks
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // Keep the first ID match, as the single-name projection did.
            tasks.entry(task.task_id.as_str()).or_insert(task);
            if let Some(&i) = indices.get(task.workspace.name.as_str()) {
                if matches!(&task.workspace.location, WorkspaceLocationIdentity::Local { directory } if directory == directories[i])
                {
                    groups[i].workers.push(task_summary(task));
                }
            }
        }
        for delegation in store.delegations() {
            #[cfg(test)]
            self.summary_reads
                .delegations
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let Some(&i) = indices.get(delegation.parent.workspace.as_str()) else {
                continue;
            };
            if !provenance_path(&delegation.parent.cwd)
                .is_some_and(|cwd| roots[i].iter().any(|root| cwd.starts_with(root)))
            {
                continue;
            }
            let task = match &delegation.child {
                DelegationChild::TaskSession { task_id, .. } => {
                    tasks.get(task_id.as_str()).copied()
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
            groups[i].workers.push(row);
        }
        if single {
            Ok(ListWorkerSummariesResponse {
                workers: groups.remove(0).workers,
                groups: vec![],
            })
        } else {
            Ok(ListWorkerSummariesResponse {
                workers: vec![],
                groups,
            })
        }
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
    use super::*;
    use gitterm_core::remote::protocol::v6::{
        ListWorkerSummariesRequest, ListWorkerSummariesResponse,
    };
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
    fn fifty_workspace_batch_reads_catalog_and_store_once_and_scans_once() {
        use std::sync::atomic::Ordering::Relaxed;
        let root = tempfile::tempdir().unwrap();
        let rows = (0..50).map(|i| json!({
            "name":format!("Workspace {i}"), "abbrev":"W", "color":"blue",
            "dir":format!("/host/work-{i}"), "repos":[], "tabs":[], "run_chats_in_agent":true
        })).collect::<Vec<_>>();
        std::fs::write(
            root.path().join("workspaces.json"),
            json!({"active_workspace":0,"workspaces":rows}).to_string(),
        )
        .unwrap();
        let mut document = document();
        let template = document.tasks[0].clone();
        document.tasks = (0..50)
            .map(|i| {
                let mut task = template.clone();
                task.task_id = format!("task-{i}");
                task.workspace.name = format!("Workspace {i}");
                task.workspace.location = WorkspaceLocationIdentity::Local {
                    directory: format!("/host/work-{i}").into(),
                };
                task
            })
            .collect();
        std::fs::write(
            root.path().join("tasks.json"),
            serde_json::to_vec(&document).unwrap(),
        )
        .unwrap();
        let service = GitTermAgentService::new("fixture".into())
            .with_workspace_config_root(root.path().into());
        for count in [5, 50] {
            let response = service
                .worker_summary_response(ListWorkerSummariesRequest {
                    workspaces: (0..count).map(|i| format!("Workspace {i}")).collect(),
                    ..Default::default()
                })
                .unwrap();
            assert!(response.workers.is_empty());
            assert_eq!(response.groups.len(), count);
            for (i, group) in response.groups.iter().enumerate() {
                assert_eq!(group.workspace, format!("Workspace {i}"));
                assert_eq!(group.workers.len(), 1);
                assert_eq!(group.workers[0].task_id, format!("task-{i}"));
            }
            assert_eq!(service.summary_reads.catalogs.swap(0, Relaxed), 1);
            assert_eq!(service.summary_reads.stores.swap(0, Relaxed), 1);
            assert_eq!(service.summary_reads.tasks.swap(0, Relaxed), 50);
            assert_eq!(
                service.summary_reads.delegations.swap(0, Relaxed),
                document.delegations.len()
            );
        }
        for i in 0..50 {
            service.worker_summaries(&format!("Workspace {i}")).unwrap();
        }
        assert_eq!(service.summary_reads.catalogs.load(Relaxed), 50);
        assert_eq!(service.summary_reads.stores.load(Relaxed), 50);
        assert_eq!(service.summary_reads.tasks.load(Relaxed), 2500);
        assert_eq!(
            service.summary_reads.delegations.load(Relaxed),
            50 * document.delegations.len()
        );
    }

    #[test]
    fn invalid_batches_are_rejected_before_loading_tasks() {
        use std::sync::atomic::Ordering::Relaxed;
        let root = tempfile::tempdir().unwrap();
        workspace(root.path(), true, false);
        std::fs::write(root.path().join("tasks.json"), "invalid").unwrap();
        let service = GitTermAgentService::new("fixture".into())
            .with_workspace_config_root(root.path().into());
        for request in [
            ListWorkerSummariesRequest::default(),
            ListWorkerSummariesRequest {
                workspace: "Orchard".into(),
                workspaces: vec!["Orchard".into()],
            },
            ListWorkerSummariesRequest {
                workspaces: vec!["Orchard".into(); 2],
                ..Default::default()
            },
            ListWorkerSummariesRequest {
                workspaces: vec!["".into()],
                ..Default::default()
            },
            ListWorkerSummariesRequest {
                workspaces: (0..257).map(|i| format!("Workspace {i}")).collect(),
                ..Default::default()
            },
        ] {
            assert_eq!(
                service.worker_summary_response(request).unwrap_err().code(),
                tonic::Code::InvalidArgument
            );
        }
        for (enabled, duplicate, names) in [
            (true, false, vec!["Orchard", "Missing"]),
            (false, false, vec!["Orchard"]),
            (true, true, vec!["Orchard"]),
        ] {
            workspace(root.path(), enabled, duplicate);
            assert_eq!(
                service
                    .worker_summary_response(ListWorkerSummariesRequest {
                        workspaces: names.into_iter().map(str::to_owned).collect(),
                        ..Default::default()
                    })
                    .unwrap_err()
                    .code(),
                tonic::Code::PermissionDenied
            );
        }
        assert_eq!(service.summary_reads.stores.load(Relaxed), 0);
        workspace(root.path(), true, false);
        assert_eq!(
            service
                .worker_summary_response(ListWorkerSummariesRequest {
                    workspaces: vec!["Orchard".into()],
                    ..Default::default()
                })
                .unwrap_err()
                .code(),
            tonic::Code::Internal
        );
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
        assert_eq!(rows[2].title, "consult");
        assert!(rows[2].task_id.is_empty());
        assert_eq!(rows[1].parent_session_uid, "parent");
        assert_eq!(rows[2].parent_session_uid, "parent");
        assert!(rows[0].parent_session_uid.is_empty());
        let wire = ListWorkerSummariesResponse {
            workers: rows,
            ..Default::default()
        }
        .encode_to_vec();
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
            gitterm_core::remote::protocol::v6::git_term_agent_client::GitTermAgentClient::connect(
                format!("http://{addr}"),
            )
            .await
            .unwrap();
        assert_eq!(
            client
                .list_worker_summaries(Request::new(ListWorkerSummariesRequest {
                    workspace: "Orchard".into(),
                    ..Default::default()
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
        assert!(handshake
            .capabilities
            .iter()
            .any(|c| c == "worker_summaries_batch"));
        let groups = backend
            .list_worker_summaries_batch(vec!["Orchard".into()])
            .await
            .unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].workspace, "Orchard");
        assert_eq!(groups[0].workers, rows);
        server.abort();
    }
}
