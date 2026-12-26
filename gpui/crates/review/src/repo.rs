//! Repo service adapters for both review renderers.
use crate::model::{Group, Patches};
use gitterm_core::{
    remote::repo::{BaseChoice, BaseSource, DiffSource},
    remote::{
        protocol::v6 as pb,
        repo::{self, Scope},
    },
    review::{
        model::{
            FileStatus, LineOp, ReviewCommit, ReviewDiff, ReviewFile, ReviewHunk, ReviewLine,
            ReviewLoad, ReviewSource, ReviewTarget, ReviewTotals, ReviewTurn, classify_path,
        },
        state::{CollectStamp, Intent},
    },
    status::GitStatusSnapshot,
};
use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
};

pub async fn review(
    scope: Scope,
    owner: usize,
    root: PathBuf,
    revision: u64,
) -> Result<Option<(GitStatusSnapshot, Patches)>, String> {
    match review_at(scope, owner, root, revision).await {
        Ok(review) => Ok(Some(review)),
        Err(error)
            if error.code() == repo::Code::Aborted
                && error.metadata().contains_key(repo::REVISION) =>
        {
            Ok(None)
        }
        Err(error) => Err(repo::message(*error)),
    }
}

async fn review_at(
    scope: Scope,
    owner: usize,
    root: PathBuf,
    revision: u64,
) -> Result<(GitStatusSnapshot, Patches), Box<repo::Status>> {
    use pb::{repo_file_change::Group as WireGroup, repo_review_event::Update};
    let request = scope.request(pb::RepoReviewRequest {
        workspace_uid: scope.workspace_uid.clone(),
        checkout: root.to_string_lossy().into_owned(),
        revision,
    })?;
    let mut stream = scope.client().await?.review(request).await?.into_inner();
    let mut status = None;
    let mut patches = Patches::new();
    let mut renames = BTreeMap::new();
    while let Some(event) = stream.message().await? {
        if event.revision != revision {
            return Err(repo::Status::internal("Repo review revision changed").into());
        }
        match event.update {
            Some(Update::Status(value)) => status = Some(repo::status_snapshot(value, owner)),
            Some(Update::Patch(patch)) => {
                let group = match WireGroup::try_from(patch.group) {
                    Ok(WireGroup::Staged) => Group::Staged,
                    Ok(WireGroup::Unstaged) => Group::Unstaged,
                    Ok(WireGroup::Untracked) => Group::Untracked,
                    _ => return Err(repo::Status::internal("Invalid Repo review group").into()),
                };
                let key = (group, patch.path);
                if let Some(old_path) = patch.old_path {
                    renames.insert((group, old_path), key.1.clone());
                }
                patches.insert(key, patch.patch.into());
            }
            None => return Err(repo::Status::internal("Empty Repo review event").into()),
        }
    }
    let mut status =
        status.ok_or_else(|| repo::Status::internal("Repo review contained no status"))?;
    for (group, files) in [
        (Group::Staged, &mut status.staged),
        (Group::Unstaged, &mut status.unstaged),
        (Group::Untracked, &mut status.untracked),
    ] {
        let mut seen = HashSet::new();
        files.retain_mut(|file| {
            let key = (group, file.path.clone());
            if !patches.contains_key(&key)
                && let Some(path) = renames.get(&key)
            {
                file.path.clone_from(path);
            }
            patches.contains_key(&(group, file.path.clone())) && seen.insert(file.path.clone())
        });
    }
    Ok((status, patches))
}

/// Resolve a chat file against its own checkout's latest status.
pub async fn edit(
    scope: Scope,
    checkout: PathBuf,
    file: PathBuf,
    known: Option<ReviewTarget>,
) -> Result<gitterm_core::review::model::EditReview, String> {
    use gitterm_core::review::{
        edit::checkout_relative,
        model::{EditReview, edit_review_source},
    };
    use pb::repo_checkout_event::Update;
    let focus = checkout_relative(&checkout, &file)?;
    let mut client = scope.client().await.map_err(repo::message)?;
    let mut stream = client
        .watch_checkout(
            scope
                .request(pb::RepoWatchCheckoutRequest {
                    workspace_uid: scope.workspace_uid.clone(),
                    checkout: checkout.to_string_lossy().into_owned(),
                    fields: vec![pb::RepoField::Status as i32],
                    focused: true,
                    from: None,
                })
                .map_err(repo::message)?,
        )
        .await
        .map_err(repo::message)?
        .into_inner();
    let status = match stream
        .message()
        .await
        .map_err(repo::message)?
        .and_then(|event| event.update)
    {
        Some(Update::Snapshot(snapshot)) => snapshot.status,
        _ => None,
    }
    .ok_or("Repo returned no checkout status")?;
    if !status.is_git_repo {
        return Err("The file is outside a Git checkout".into());
    }
    drop(stream);
    let uncommitted = status
        .staged
        .iter()
        .chain(&status.unstaged)
        .any(|row| row.path == focus)
        || status.untracked.iter().any(|row| {
            row.path == focus || row.path.ends_with('/') && focus.starts_with(&row.path)
        });
    let target = match known {
        Some(target) => target,
        None => {
            let (mut target, _) = target(&scope, status.root.into()).await?;
            target.owner = "opened from a chat".into();
            target
        }
    };
    let source = edit_review_source(uncommitted, target.base.is_some());
    Ok(EditReview {
        target,
        source,
        focus,
    })
}

pub async fn target(
    scope: &Scope,
    root: PathBuf,
) -> Result<(ReviewTarget, Vec<BaseChoice>), String> {
    let checkout = root.to_string_lossy().into_owned();
    let mut client = scope.client().await.map_err(repo::message)?;
    let branches = client
        .list_branches(
            scope
                .request(pb::RepoListBranchesRequest {
                    include_remote_refs: true,
                    workspace_uid: scope.workspace_uid.clone(),
                    checkout: checkout.clone(),
                    ..Default::default()
                })
                .map_err(repo::message)?,
        )
        .await
        .map_err(repo::message)?
        .into_inner();
    if branches.is_git_repo == Some(false) {
        return Err("Checkout is not a Git repository".into());
    }
    let mut stream = client
        .watch_branches(
            scope
                .request(pb::RepoWatchBranchesRequest {
                    workspace_uid: scope.workspace_uid.clone(),
                    branches: vec![pb::RepoWatchBranch {
                        checkout,
                        task_base: None,
                    }],
                    from: None,
                })
                .map_err(repo::message)?,
        )
        .await
        .map_err(repo::message)?
        .into_inner();
    let first = stream
        .message()
        .await
        .map_err(repo::message)?
        .and_then(|event| event.branches.into_iter().next())
        .ok_or("Repo returned no branch status")?;
    let mut references = std::collections::BTreeMap::new();
    for branch in branches.branches {
        references.insert(branch.name, BaseSource::Local);
        if let Some(upstream) = branch.upstream {
            references.entry(upstream).or_insert(BaseSource::Remote);
        }
    }
    for reference in branches.remote_refs {
        references.entry(reference).or_insert(BaseSource::Remote);
    }
    let choices = references
        .into_iter()
        .map(|(reference, source)| BaseChoice {
            reference,
            source,
            considered: 1,
        })
        .collect();
    Ok((
        ReviewTarget {
            checkout: first.checkout.into(),
            repo: root
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            branch: first.head.unwrap_or_else(|| "(detached)".into()),
            owner: "local review".into(),
            base: first.base.map(decode_base).transpose()?,
        },
        choices,
    ))
}

pub async fn aggregate(scope: Scope, stamp: CollectStamp) -> Intent {
    let result = collect(&scope, &stamp).await;
    Intent::CollectFinished {
        stamp,
        result: Box::new(result),
    }
}

async fn collect(scope: &Scope, stamp: &CollectStamp) -> Result<ReviewLoad, String> {
    use pb::repo_aggregate_review_request::Source;
    let source = match &stamp.source {
        ReviewSource::Uncommitted => Source::Uncommitted(true),
        ReviewSource::VsBase => Source::VsBase(true),
        ReviewSource::Commits(range) => Source::Commits(pb::RepoCommitReview {
            range: range.as_ref().map(|range| pb::RepoCommitRange {
                first: range.first.clone(),
                last: range.last.clone(),
                pending: range.pending,
            }),
        }),
        ReviewSource::Turns { chat, selected } => Source::Turns(pb::RepoTurnReview {
            chat: chat.clone(),
            selected: *selected,
        }),
    };
    let request = scope
        .request(pb::RepoAggregateReviewRequest {
            workspace_uid: scope.workspace_uid.clone(),
            checkout: stamp.target.checkout.to_string_lossy().into_owned(),
            base: stamp.target.base.as_ref().map(encode_base),
            source: Some(source),
        })
        .map_err(repo::message)?;
    let response = scope
        .client()
        .await
        .map_err(repo::message)?
        .aggregate_review(request)
        .await
        .map_err(repo::message)?
        .into_inner();
    let checkout = PathBuf::from(response.checkout);
    let files = response
        .files
        .into_iter()
        .map(review_file)
        .collect::<Result<Vec<_>, _>>()?;
    let source = if stamp.source == ReviewSource::Uncommitted {
        DiffSource::Uncommitted
    } else {
        DiffSource::VsBase
    };
    Ok(ReviewLoad {
        diff: ReviewDiff {
            checkout: checkout.clone(),
            branch: response.branch,
            base: response.base.map(decode_base).transpose()?,
            source,
            merge_base: response.merge_base,
            totals: ReviewTotals::of(&files),
            files,
            unlisted: response.unlisted as usize,
        },
        commits: response
            .commits
            .into_iter()
            .map(|commit| ReviewCommit {
                sha: commit.sha,
                short_sha: commit.short_sha,
                subject: commit.subject,
                author: commit.author,
                authored_at: commit.authored_at,
            })
            .collect(),
        turns: response
            .turns
            .into_iter()
            .map(|turn| ReviewTurn {
                number: turn.number,
                start: turn.start,
                end: turn.end,
                timestamp: turn.timestamp,
            })
            .collect(),
        commits_truncated: response.commits_truncated,
        commits_error: response.commits_error,
        canonical_checkout: checkout,
        live_paths: response
            .live_paths
            .map(|paths| paths.paths.into_iter().collect()),
    })
}

pub fn decode_base(base: pb::RepoReviewBase) -> Result<BaseChoice, String> {
    use pb::repo_review_base::Source;
    let source = match Source::try_from(base.source) {
        Ok(Source::Task) => BaseSource::Task,
        Ok(Source::Tracking) => BaseSource::Tracking,
        Ok(Source::Local) => BaseSource::Local,
        Ok(Source::Remote) => BaseSource::Remote,
        _ => return Err("Invalid Repo review base source".into()),
    };
    Ok(BaseChoice {
        reference: base.reference,
        source,
        considered: base.considered as usize,
    })
}

fn encode_base(base: &BaseChoice) -> pb::RepoReviewBase {
    use pb::repo_review_base::Source;
    let source = match base.source {
        BaseSource::Task => Source::Task,
        BaseSource::Tracking => Source::Tracking,
        BaseSource::Local => Source::Local,
        BaseSource::Remote => Source::Remote,
    };
    pb::RepoReviewBase {
        reference: base.reference.clone(),
        source: source as i32,
        considered: base.considered as u64,
    }
}

fn review_file(file: pb::RepoAggregateReviewFile) -> Result<ReviewFile, String> {
    let status = match file.status.as_str() {
        "A" => FileStatus::Added,
        "M" => FileStatus::Modified,
        "D" => FileStatus::Deleted,
        "R" => FileStatus::Renamed,
        "U" => FileStatus::Untracked,
        "B" => FileStatus::Binary,
        _ => return Err("Invalid Repo review file status".into()),
    };
    let hunks = file
        .hunks
        .into_iter()
        .map(|hunk| {
            let lines = hunk
                .lines
                .into_iter()
                .map(|line| {
                    let op = match pb::GitDiffLineKind::try_from(line.kind) {
                        Ok(pb::GitDiffLineKind::Context) => LineOp::Context,
                        Ok(pb::GitDiffLineKind::Addition) => LineOp::Add,
                        Ok(pb::GitDiffLineKind::Deletion) => LineOp::Del,
                        _ => return Err("Invalid Repo review line kind".to_owned()),
                    };
                    Ok(ReviewLine {
                        op,
                        old_no: line.old_no,
                        new_no: line.new_no,
                        text: line.text,
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(ReviewHunk {
                header: hunk.header,
                lines,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(ReviewFile {
        kind: classify_path(&file.path),
        path: file.path,
        old_path: file.old_path,
        status,
        additions: file.additions as usize,
        deletions: file.deletions as usize,
        truncated: file.truncated,
        omitted: file.omitted,
        note: file.note,
        hunks,
        content_id: file.content_id,
    })
}

#[cfg(test)]
#[path = "repo/legacy_tests.rs"]
mod legacy;
#[cfg(test)]
pub(crate) use legacy::*;
#[cfg(test)]
pub(crate) mod tests;
