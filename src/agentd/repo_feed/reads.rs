use std::{collections::BTreeMap, path::PathBuf, sync::Arc, time::SystemTime};

use gitterm_core::{
    git_diff::{self, DiffRequest},
    git_facts::{base_candidates, choose_nearest, measure_bases, run_git_lines, GIT_TIMEOUT},
    review::{
        budget, collect,
        model::{CommitRange, LineOp, ReviewLoad, ReviewSource, ReviewTarget},
    },
    status::RepoStatus,
    turn_snapshots::SnapshotRoots,
    work::summary::{StatusCounts, STATUS_COUNT_CAP},
};
use tokio::sync::mpsc;
use tonic::Status;

use super::{
    admit,
    checkout::{self, Feeds},
    job, pb, wire, CatalogWriter, Scope,
};
use pb::{
    repo_aggregate_review_request::Source, repo_review_event::Update, GitDiffResponse,
    RepoAggregateReviewResponse, RepoReviewEvent, RepoWorkBranch,
};

pub(super) fn file_diff(
    scope: Scope,
    file: String,
    staged: bool,
    revision: u64,
    status: &RepoStatus,
    feeds: &Feeds,
) -> Result<GitDiffResponse, Status> {
    let root = scope.repo()?;
    checkout::validate_file(root, &file)?;
    if !wire::groups(status)
        .iter()
        .flat_map(|(_, files)| files.iter())
        .any(|row| row.path == file && row.is_staged == staged)
    {
        return Err(wire::stale(feeds.current_revision(root)));
    }
    let lines = git_diff::collect_scoped_file_diff(root, &file, staged, 3000)
        .into_iter()
        .map(super::super::server::proto_diff_line)
        .collect();
    feeds.status_at(root, revision)?;
    Ok(GitDiffResponse {
        workspace_id: scope.uid,
        file_path: file,
        staged,
        lines,
    })
}

pub(super) async fn review(
    tx: mpsc::Sender<Result<RepoReviewEvent, Status>>,
    uid: String,
    status: Arc<RepoStatus>,
    revision: u64,
    feeds: Arc<Feeds>,
) -> Result<(), Status> {
    if !status.is_git_repo {
        return Err(Status::failed_precondition(
            "checkout is not a Git repository",
        ));
    }
    let (header, paths) = job({
        let status = status.clone();
        move || {
            let paths: Vec<_> = wire::groups(&status)
                .into_iter()
                .flat_map(|(group, files)| {
                    files
                        .iter()
                        .map(move |file| (group, file.path.clone(), file.is_staged))
                })
                .take(budget::FILE_LIST_CAP)
                .collect();
            Ok((wire::status(&status, &uid), paths))
        }
    })
    .await?;
    if tx
        .send(Ok(RepoReviewEvent {
            revision,
            update: Some(Update::Status(header)),
        }))
        .await
        .is_err()
    {
        return Ok(());
    }

    let mut remaining_lines: usize = budget::TOTAL_LINE_CAP;
    let mut remaining_bytes: usize = budget::TOTAL_BYTE_CAP;
    let mut remaining_files: usize = budget::FILE_LIST_CAP;
    for (group, file, staged) in paths {
        let root = status.root.clone();
        feeds.status_at(&root, revision)?;
        if remaining_lines == 0 || remaining_bytes == 0 || remaining_files == 0 {
            break;
        }
        let (patches, lines, bytes) = job(move || {
            if let Err(error) = checkout::validate_file(&root, &file) {
                if error.code() != tonic::Code::PermissionDenied {
                    return Err(error);
                }
                // A status entry may name a symlink leaving the checkout.
                // Keep its row without opening any part of the target.
                return Ok((
                    vec![pb::RepoReviewPatch {
                        group: group as i32,
                        path: file,
                        truncated: true,
                        ..Default::default()
                    }],
                    0,
                    0,
                ));
            }
            let patches = git_diff::collect_review_patches(
                &DiffRequest {
                    root,
                    file_path: file,
                    staged,
                },
                remaining_files,
                remaining_lines,
                remaining_bytes,
            )
            .map_err(Status::failed_precondition)?;
            let mut lines = 0;
            let mut bytes = 0;
            let mut result = Vec::new();
            for patch in patches.into_iter().take(remaining_files) {
                let local_bytes = remaining_bytes
                    .saturating_sub(bytes)
                    .min(budget::FILE_BYTE_CAP);
                let local_lines = remaining_lines
                    .saturating_sub(lines)
                    .min(budget::FILE_LINE_CAP);
                if local_bytes == 0 || local_lines == 0 {
                    break;
                }
                let mut count = 0;
                let mut end = 0;
                for line in patch.patch.split_inclusive('\n').take(local_lines) {
                    if end + line.len() > local_bytes {
                        break;
                    }
                    end += line.len();
                    count += 1;
                }
                lines += count;
                bytes += end;
                result.push(pb::RepoReviewPatch {
                    group: group as i32,
                    path: patch.path,
                    old_path: patch.old_path,
                    truncated: patch.large || end < patch.patch.len(),
                    patch: patch.patch[..end].into(),
                    binary: patch.binary,
                });
            }
            Ok((result, lines, bytes))
        })
        .await?;
        feeds.status_at(&status.root, revision)?;
        remaining_lines -= lines;
        remaining_bytes -= bytes;
        remaining_files -= patches.len();
        for patch in patches {
            if tx
                .send(Ok(RepoReviewEvent {
                    revision,
                    update: Some(Update::Patch(patch)),
                }))
                .await
                .is_err()
            {
                return Ok(());
            }
        }
    }
    Ok(())
}

pub(super) async fn aggregate(
    scope: Scope,
    config: PathBuf,
    base: Option<pb::RepoReviewBase>,
    source: Option<Source>,
) -> Result<RepoAggregateReviewResponse, Status> {
    let checkout = scope.repo()?.to_path_buf();
    let source = match source {
        Some(Source::Uncommitted(true)) => ReviewSource::Uncommitted,
        Some(Source::VsBase(true)) => ReviewSource::VsBase,
        Some(Source::Commits(commits)) => {
            ReviewSource::Commits(commits.range.map(|range| CommitRange {
                first: range.first,
                last: range.last,
                pending: range.pending,
            }))
        }
        Some(Source::Turns(turns)) => ReviewSource::Turns {
            chat: turns.chat,
            selected: turns.selected,
        },
        _ => return Err(Status::invalid_argument("a Repo review source is required")),
    };
    let base = base.map(wire::base_from_wire).transpose()?;
    let (repo, branch) = job({
        let checkout = checkout.clone();
        move || {
            let status = gitterm_core::git_status::collect_repo_status_with(
                &checkout,
                gitterm_core::git_status::StatusReadOptions { fsmonitor: false },
            );
            Ok((status.repo_name, status.branch_name))
        }
    })
    .await?;
    let target = ReviewTarget {
        checkout,
        repo,
        branch,
        owner: scope.name,
        base,
    };
    let roots = SnapshotRoots::new(config.join("turn-snapshots"), std::env::temp_dir())
        .map_err(Status::internal)?;
    let load = collect::load_scoped_review_source(target, source, &roots)
        .await
        .map_err(Status::failed_precondition)?;
    job(move || Ok(aggregate_wire(load))).await
}

fn aggregate_wire(load: ReviewLoad) -> RepoAggregateReviewResponse {
    let diff = load.diff;
    RepoAggregateReviewResponse {
        checkout: load.canonical_checkout.to_string_lossy().into_owned(),
        branch: diff.branch,
        base: diff.base.map(wire::base_to_wire),
        merge_base: diff.merge_base,
        unlisted: diff.unlisted as u64,
        files: diff
            .files
            .into_iter()
            .map(|file| pb::RepoAggregateReviewFile {
                path: file.path,
                old_path: file.old_path,
                status: file.status.letter().into(),
                kind: file.kind.label().into(),
                additions: file.additions as u64,
                deletions: file.deletions as u64,
                truncated: file.truncated,
                omitted: file.omitted,
                note: file.note,
                content_id: file.content_id,
                hunks: file
                    .hunks
                    .into_iter()
                    .map(|hunk| pb::RepoReviewHunk {
                        header: hunk.header,
                        lines: hunk
                            .lines
                            .into_iter()
                            .map(|line| pb::RepoReviewLine {
                                kind: match line.op {
                                    LineOp::Context => pb::GitDiffLineKind::Context,
                                    LineOp::Add => pb::GitDiffLineKind::Addition,
                                    LineOp::Del => pb::GitDiffLineKind::Deletion,
                                } as i32,
                                old_no: line.old_no,
                                new_no: line.new_no,
                                text: line.text,
                            })
                            .collect(),
                    })
                    .collect(),
            })
            .collect(),
        commits: load
            .commits
            .into_iter()
            .map(|commit| pb::RepoReviewCommit {
                sha: commit.sha,
                short_sha: commit.short_sha,
                subject: commit.subject,
                author: commit.author,
                authored_at: commit.authored_at,
            })
            .collect(),
        turns: load
            .turns
            .into_iter()
            .map(|turn| pb::RepoReviewTurn {
                number: turn.number,
                start: turn.start,
                end: turn.end,
                timestamp: turn.timestamp,
            })
            .collect(),
        commits_truncated: load.commits_truncated,
        commits_error: load.commits_error,
        live_paths: load.live_paths.map(|paths| pb::RepoReviewLivePaths {
            paths: paths.into_iter().collect(),
        }),
    }
}

pub(super) fn admit_branches(
    writer: CatalogWriter,
    uid: String,
    branches: Vec<pb::RepoWatchBranch>,
    allow_linked: bool,
) -> Result<(Scope, Vec<pb::RepoWatchBranch>), Status> {
    let mut first = None;
    let mut admitted = BTreeMap::new();
    for mut branch in branches {
        let scope = match admit(writer.clone(), uid.clone(), &branch.checkout, allow_linked) {
            Ok(scope) => {
                scope.repo()?;
                scope
            }
            Err(error)
                if error.code() == tonic::Code::PermissionDenied
                    && std::fs::symlink_metadata(&branch.checkout)
                        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
            {
                missing_branch(writer.clone(), uid.clone(), &branch.checkout, allow_linked)?
            }
            Err(error) => return Err(error),
        };
        branch.checkout = scope.checkout.to_string_lossy().into_owned();
        if first.as_ref().is_some_and(|first: &Scope| {
            first.catalog_id != scope.catalog_id || first.authority != scope.authority
        }) {
            return Err(Status::aborted(
                "workspace checkout grants changed during Repo branch admission",
            ));
        }
        first.get_or_insert(scope);
        admitted.entry(branch.checkout.clone()).or_insert(branch);
    }
    let scope = match first {
        Some(scope) => scope,
        None => super::empty_branch_scope(writer, uid)?,
    };
    Ok((scope, admitted.into_values().collect()))
}

// Work keeps a removed-but-still-registered checkout as a folded row.
fn missing_branch(
    writer: CatalogWriter,
    uid: String,
    requested: &str,
    allow_linked: bool,
) -> Result<Scope, Status> {
    use super::workspace_catalog::{admission, rpc::status, CatalogError};
    use gitterm_core::worktree_follow::{list_worktrees, resolve_for_match};
    let path = std::path::Path::new(requested);
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err(status(CatalogError::Target));
    }
    let checkout = resolve_for_match(path);
    let snapshot = writer.snapshot().map_err(status)?;
    let row = admission::workspace(&snapshot, &snapshot.catalog_id, &uid).map_err(status)?;
    let grants = super::GitTermAgentService::checkout_grants(&row);
    let contained = checkout
        .ancestors()
        .any(|ancestor| grants.contains(ancestor));
    if !contained && !allow_linked {
        return Err(status(CatalogError::Target));
    }
    let registered = grants.iter().any(|repo| {
        list_worktrees(repo).is_ok_and(|rows| rows.iter().any(|row| row.path == checkout))
    });
    if !registered {
        return Err(status(CatalogError::Target));
    }
    Ok(Scope {
        writer,
        catalog_id: snapshot.catalog_id.clone(),
        authority: super::authority(&snapshot, &uid),
        uid,
        grants,
        is_repo: false,
        allow_linked,
        checkout,
        name: row.name,
    })
}

pub(super) async fn branch_status(branch: &pb::RepoWatchBranch) -> RepoWorkBranch {
    let root = std::path::Path::new(&branch.checkout);
    let stamp = job({
        let root = root.to_path_buf();
        move || {
            Ok(
                crate::workspace_overview::gitdir_of(&root).and_then(|path| {
                    ["index", "HEAD", "logs/HEAD"]
                        .into_iter()
                        .filter_map(|name| std::fs::metadata(path.join(name)).ok()?.modified().ok())
                        .max()
                }),
            )
        }
    })
    .await
    .ok()
    .flatten();
    if !tokio::fs::canonicalize(root)
        .await
        .is_ok_and(|canonical| canonical == root)
    {
        return RepoWorkBranch {
            checkout: branch.checkout.clone(),
            gone: true,
            checked_at_unix_millis: unix_millis(SystemTime::now()).unwrap_or_default(),
            ..Default::default()
        };
    }
    let mut counts = StatusCounts::default();
    let status = run_git_lines(
        root,
        &[
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "status",
            "--porcelain=v2",
            "--branch",
        ],
        GIT_TIMEOUT,
        |line| counts.observe(line, STATUS_COUNT_CAP),
    )
    .await;
    let mut candidates = base_candidates(
        branch.task_base.as_deref(),
        counts.head.as_deref(),
        counts.upstream.as_deref(),
    );
    let measured = if status.is_ok() {
        measure_bases(root, &mut candidates, &mut 0).await
    } else {
        Ok(Default::default())
    };
    let base = measured
        .as_ref()
        .ok()
        .and_then(|values| choose_nearest(&candidates, values));
    let error = status.as_ref().err().or(measured.as_ref().err()).cloned();
    RepoWorkBranch {
        checkout: branch.checkout.clone(),
        head: counts.head,
        upstream: counts.upstream,
        upstream_ab: counts
            .upstream_ab
            .map(|(ahead, behind)| pb::RepoAheadBehind { ahead, behind }),
        staged: counts.staged as u64,
        unstaged: counts.unstaged as u64,
        untracked: counts.untracked as u64,
        conflicted: counts.conflicted as u64,
        files: counts.files as u64,
        capped: counts.capped,
        base: base
            .as_ref()
            .map(|(base, _)| wire::base_to_wire(base.clone())),
        base_ab: base.map(|(_, (behind, ahead))| pb::RepoAheadBehind { ahead, behind }),
        error,
        status_available: status.is_ok(),
        git_activity_unix_millis: stamp.and_then(unix_millis),
        checked_at_unix_millis: unix_millis(SystemTime::now()).unwrap_or_default(),
        gone: false,
    }
}

fn unix_millis(time: SystemTime) -> Option<i64> {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .ok()?
        .as_millis()
        .try_into()
        .ok()
}
