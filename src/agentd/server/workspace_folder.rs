//! A legacy desktop creates through the agent and reports the outcome of its
//! serialized workspace save. The creation ID never grants arbitrary removal.
use std::{collections::HashMap, path::Path, sync::Mutex, time::Instant};

use gitterm_core::{
    remote::protocol::v6::{workspace_folder_request::Operation, WorkspaceFolderResponse},
    state_lock::StateLock,
    workspace_config::create_work_folder,
    workspace_document::LOCK_FILE,
};
use tonic::Status;

use super::GitTermAgentService;
use crate::agentd::workspace_catalog::{
    import::saved_legacy_rows,
    managed_folder::{saved_rows_use, CreatedFolder},
    rpc::status,
};

#[derive(Default)]
pub(super) struct Claims {
    pending: Mutex<HashMap<uuid::Uuid, (Instant, CreatedFolder)>>,
}

#[allow(clippy::result_large_err)]
impl GitTermAgentService {
    pub(super) fn change_workspace_folder(
        &self,
        operation: Operation,
    ) -> Result<WorkspaceFolderResponse, Status> {
        match operation {
            Operation::Create(input) => {
                let parent = Path::new(&input.parent);
                if !parent.is_absolute()
                    || input.name.trim().is_empty()
                    || input.name.contains('\0')
                {
                    return Err(Status::invalid_argument(
                        "A parent folder and workspace name are required",
                    ));
                }
                let mut pending = self.workspace_folders.pending.lock().unwrap();
                pending.retain(|_, (created, _)| created.elapsed().as_secs() < 86_400);
                if pending.len() >= 128 {
                    return Err(Status::resource_exhausted(
                        "Too many pending workspace saves",
                    ));
                }
                let parent = gitterm_core::state_lock::resolve_root(parent).map_err(|error| {
                    Status::invalid_argument(format!("Resolve workspace parent: {error}"))
                })?;
                let path = create_work_folder(&parent, &input.name).map_err(|error| {
                    Status::internal(format!("Create workspace folder: {error}"))
                })?;
                let claim = CreatedFolder::legacy(path.clone()).map_err(|error| {
                    Status::internal(format!("Identify workspace folder: {error}"))
                })?;
                let id = uuid::Uuid::new_v4();
                pending.insert(id, (Instant::now(), claim));
                Ok(WorkspaceFolderResponse {
                    directory: path.to_string_lossy().into_owned(),
                    creation_id: id.to_string(),
                })
            }
            Operation::Finish(input) => {
                let id = uuid::Uuid::parse_str(&input.creation_id).map_err(|_| {
                    Status::invalid_argument("Invalid workspace folder creation ID")
                })?;
                let Some((_, claim)) = self.workspace_folders.pending.lock().unwrap().remove(&id)
                else {
                    return Ok(WorkspaceFolderResponse::default());
                };
                if input.rollback {
                    let root = self.workspace_config_root()?;
                    // This lock is the same one the desktop document writer
                    // holds while saving. A busy writer leaves the folder in place.
                    let _document = StateLock::try_acquire(root, LOCK_FILE)
                        .map_err(|error| {
                            Status::internal(format!("Lock workspace document: {error}"))
                        })?
                        .ok_or_else(|| {
                            Status::failed_precondition(
                                "Workspace save still holds its document lock",
                            )
                        })?;
                    let legacy = saved_legacy_rows(root).map_err(status)?;
                    let catalog = self
                        .catalog
                        .as_ref()
                        .map(|catalog| catalog.phone_rows())
                        .transpose()?;
                    claim
                        .rollback(|path| {
                            saved_rows_use(&legacy, path)
                                || catalog
                                    .as_ref()
                                    .is_some_and(|rows| saved_rows_use(rows, path))
                        })
                        .map_err(|error| {
                            Status::internal(format!("Remove unsaved workspace folder: {error}"))
                        })?;
                }
                Ok(WorkspaceFolderResponse::default())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agentd::{
        protocol::v6::{
            git_term_agent_server::GitTermAgent as _, WorkspaceFolderCreate, WorkspaceFolderFinish,
            WorkspaceFolderRequest,
        },
        server::LegacyContentOwner,
    };
    use tonic::Request;

    fn owner(operation: Operation) -> Request<WorkspaceFolderRequest> {
        let mut request = Request::new(WorkspaceFolderRequest {
            operation: Some(operation),
        });
        request.extensions_mut().insert(LegacyContentOwner);
        request
    }

    #[tokio::test]
    async fn workspace_folder_rollback_requires_its_owner_and_leaves_used_folders() {
        let root = tempfile::tempdir().unwrap();
        let service =
            GitTermAgentService::new("test".into()).with_workspace_config_root(root.path().into());
        let operation = Operation::Create(WorkspaceFolderCreate {
            parent: root.path().join("work").to_string_lossy().into_owned(),
            name: "Fixture".into(),
        });
        for preserve in ["none", "nonempty", "saved"] {
            let created = service
                .workspace_folder(owner(operation.clone()))
                .await
                .unwrap()
                .into_inner();
            let path = Path::new(&created.directory);
            let finish = Operation::Finish(WorkspaceFolderFinish {
                creation_id: created.creation_id,
                rollback: true,
            });
            let denied = service
                .workspace_folder(Request::new(WorkspaceFolderRequest {
                    operation: Some(finish.clone()),
                }))
                .await
                .unwrap_err();
            assert_eq!(denied.code(), tonic::Code::PermissionDenied);
            assert!(path.is_dir());
            match preserve {
                "saved" => std::fs::write(
                    root.path().join("workspaces.json"),
                    serde_json::to_vec(&serde_json::json!({
                        "active_workspace": 0,
                        "workspaces": [{"name":"Fixture", "abbrev":"F", "dir":path, "color":"blue", "tabs":[]}]
                    }))
                    .unwrap(),
                )
                .unwrap(),
                "nonempty" => std::fs::write(path.join("keep"), "keep").unwrap(),
                _ => {}
            }
            service.workspace_folder(owner(finish)).await.unwrap();
            assert_eq!(path.exists(), preserve != "none");
        }
    }
}
