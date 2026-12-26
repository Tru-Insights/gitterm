//! Typed Repo transport shared by the desktop's checkout and review views.
use super::{
    client::RemoteAgentBackend,
    metadata::STAGE7_CAPABILITY,
    protocol::v6::{self as pb, repo_client::RepoClient},
};
use crate::status::{GitFileStatus, GitStatusSnapshot};
use tonic::{transport::Channel, Request};
pub use tonic::{Code, Status};

pub use crate::git_diff::{LARGE_BYTES, LARGE_LINES};
pub use crate::git_facts::{BaseChoice, BaseSource, DiffSource};

pub const CAPABILITY: &str = "repo_feed_v1";
pub const CHECKOUT_MOVED: &str = "gitterm-repo-checkout-moved";
pub const REVISION: &str = "gitterm-repo-revision";

#[derive(Clone)]
pub struct Scope {
    pub backend: RemoteAgentBackend,
    pub workspace_uid: String,
}

impl Scope {
    #[allow(clippy::result_large_err)] // Match the generated Repo client error type.
    pub async fn client(&self) -> Result<RepoClient<Channel>, Status> {
        let channel = self
            .backend
            .channel()
            .await
            .map_err(|error| Status::unavailable(error.to_string()))?;
        Ok(RepoClient::new(channel).max_decoding_message_size(32 * 1024 * 1024))
    }

    #[allow(clippy::result_large_err)] // Share the RPC error path with transport setup.
    pub fn request<T>(&self, message: T) -> Result<Request<T>, Status> {
        let mut request = Request::new(message);
        self.backend
            .authorize(&mut request)
            .map_err(|error| Status::unavailable(error.to_string()))?;
        request
            .metadata_mut()
            .insert(STAGE7_CAPABILITY, "v1".parse().unwrap());
        Ok(request)
    }
}

pub fn message(error: Status) -> String {
    if error.code() == tonic::Code::Unimplemented {
        "Update agent".into()
    } else {
        error.message().to_owned()
    }
}

pub fn file_status(file: pb::GitFileStatus) -> GitFileStatus {
    GitFileStatus {
        path: file.path,
        status: file.status,
        is_staged: file.is_staged,
    }
}

pub fn status_snapshot(status: pb::GitStatusResponse, tab_id: usize) -> GitStatusSnapshot {
    GitStatusSnapshot {
        tab_id,
        repo_path: status.root.into(),
        repo_name: status.repo_name,
        branch_name: status.branch_name,
        is_git_repo: status.is_git_repo,
        staged: status.staged.into_iter().map(file_status).collect(),
        unstaged: status.unstaged.into_iter().map(file_status).collect(),
        untracked: status.untracked.into_iter().map(file_status).collect(),
        error: None,
    }
}

// The agent reports whether its removal safety check permits a force retry.
pub fn worktree_force_offered(error: &str) -> bool {
    crate::task_worktree::offer_force(error)
}
