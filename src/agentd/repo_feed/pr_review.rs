use std::{collections::HashMap, path::PathBuf};

use gitterm_core::{gh_identity, merge_plan::PrKey, work::pr_actions::review_checkout};
use tonic::Status;

use super::{job, pb, CatalogWriter, GitTermAgentService};

impl GitTermAgentService {
    pub(in crate::agentd) async fn pr_review_checkout(
        &self,
        scope: pb::PrReviewScope,
        head: Option<String>,
        key: PrKey,
    ) -> Result<Option<PathBuf>, Status> {
        let writer = self.workspace_catalog()?.writer();
        let uid = scope.workspace_uid;
        let rows = self
            .repo_feeds()
            .branches
            .review_snapshot(&uid, scope.branches.as_ref());
        job(move || resolve(writer, uid, rows.as_deref(), head.as_deref(), &key)).await
    }
}

#[allow(clippy::result_large_err)]
pub(super) fn resolve(
    writer: CatalogWriter,
    uid: String,
    rows: Option<&pb::RepoBranchesEvent>,
    head: Option<&str>,
    key: &PrKey,
) -> Result<Option<PathBuf>, Status> {
    use crate::agentd::workspace_catalog::{admission, rpc::status};
    let snapshot = writer.snapshot().map_err(status)?;
    let workspace = admission::workspace(&snapshot, &snapshot.catalog_id, &uid).map_err(status)?;
    let Some(head) = head else { return Ok(None) };
    let grants = GitTermAgentService::checkout_grants(&workspace);
    let mut candidates = rows
        .into_iter()
        .flat_map(|rows| &rows.branches)
        .filter(|row| !row.gone && row.head.as_deref() == Some(head))
        .filter_map(|row| {
            let checkout = PathBuf::from(admission::canonical_checkout(&row.checkout).ok()?);
            if checkout.as_os_str() != std::ffi::OsStr::new(&row.checkout) {
                return None;
            }
            let repo = git2::Repository::open(&checkout).ok()?;
            if repo.head().ok()?.shorthand() != Some(head) || repo.workdir()? != checkout {
                return None;
            }
            let main = gitterm_core::workers::main_checkout(&checkout);
            if !checkout
                .ancestors()
                .any(|ancestor| grants.contains(ancestor))
                && !(repo.is_worktree() && grants.contains(&main))
            {
                return None;
            }
            Some((main, repo.is_worktree(), checkout))
        })
        .collect::<Vec<_>>();
    candidates.sort_unstable();
    let candidates = candidates
        .into_iter()
        .map(|(repo, _, checkout)| (repo, checkout))
        .collect();
    let mut origins = HashMap::new();
    let found = review_checkout(
        candidates,
        &key.repo,
        |dir| {
            origins
                .entry(dir.to_owned())
                .or_insert_with(|| {
                    gh_identity::repository_slug_for(dir)
                        .map(|slug| slug.full_name())
                        .map_err(|_| format!("Cannot resolve the origin under {}", dir.display()))
                })
                .clone()
        },
        |error| eprintln!("[pr-watch] review: {error}"),
    );
    let current = writer.snapshot().map_err(status)?;
    if current.catalog_id != snapshot.catalog_id
        || super::authority(&current, &uid) != super::authority(&snapshot, &uid)
    {
        return Err(Status::failed_precondition("Review workspace changed"));
    }
    Ok(found)
}
