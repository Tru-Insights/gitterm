use tonic::{Request, Response, Status};

use super::{job, pb, RepoService};

impl RepoService {
    pub(super) async fn popover_context(
        &self,
        request: Request<pb::RepoReviewContextRequest>,
    ) -> Result<Response<pb::RepoReviewContext>, Status> {
        let mut access = self.access(&request).await?;
        let request = request.into_inner();
        let scope = self
            .admit(request.workspace_uid, request.checkout, &access.principal)
            .await?;
        let result = tokio::select! {
            response = job(move || {
                let context = gitterm_core::review_request::review_context(scope.repo()?, None);
                if !scope.is_current() {
                    return Err(Status::failed_precondition("Review checkout changed"));
                }
                Ok(pb::RepoReviewContext {
                    base: context.base,
                    base_source: context.base_source,
                    ahead: context.ahead,
                    head: context.head,
                    dirty: context.dirty,
                    error: context.error,
                })
            }) => response?,
            () = access.ended() => return Err(Status::permission_denied("Review checkout access ended")),
        };
        Ok(Response::new(result))
    }
}
