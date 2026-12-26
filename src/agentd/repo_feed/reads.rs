use std::{collections::BTreeMap, path::PathBuf, sync::Arc, time::SystemTime};

use gitterm_core::{
    git_diff::{self, DiffRequest},
    git_facts::{
        base_candidates, choose_nearest, measure_bases, run_git_lines, BaseCandidate, BaseChoice,
        BaseSource, GIT_TIMEOUT,
    },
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
            if checkout::validate_file(&root, &file).is_err() {
                // An unsafe or unresolvable path affects only this file.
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
        let scope = match admit(
            writer.clone(),
            uid.clone(),
            &branch.checkout,
            allow_linked,
            false,
        ) {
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
        saved_tab_paths: Vec::new(),
        checkout,
        name: row.name,
    })
}

/// Everything a base measurement depends on: the refs asked about and the
/// commits they and HEAD name.
#[derive(PartialEq, Eq)]
pub(super) struct BaseKey {
    head: git2::Oid,
    candidates: Vec<(BaseCandidate, Option<git2::Oid>)>,
}

/// One branch's last base measurement, reused while its key is unchanged.
pub(super) type MeasuredBase = Option<(BaseKey, Option<(BaseChoice, (u32, u32))>)>;

/// Whether `git replace` is in use. A git2 ref listing would copy every packed
/// ref to answer this. `None` when it cannot be read.
fn has_replacements(common: &std::path::Path) -> Option<bool> {
    fn found<T>(read: std::io::Result<T>, test: impl Fn(T) -> bool) -> Option<bool> {
        match read {
            Ok(value) => Some(test(value)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(false),
            Err(_) => None,
        }
    }
    let loose = found(std::fs::read_dir(common.join("refs/replace")), |mut dir| {
        dir.next().is_some()
    })?;
    let needle = b" refs/replace/";
    let packed = found(std::fs::read(common.join("packed-refs")), |text| {
        text.windows(needle.len()).any(|part| part == needle)
    })?;
    Some(loose || packed)
}

/// Reads the key without launching git. `None` when the counts could change
/// while the key does not (shallow, replaced or grafted history), or git2
/// cannot read the repository; the caller then measures every time.
fn base_key(root: &std::path::Path, candidates: &[BaseCandidate]) -> Option<BaseKey> {
    // Opened afresh: a kept handle may serve old packed refs.
    let repo = git2::Repository::open(root).ok()?;
    // `Repository::is_shallow` looks in a linked worktree's own folder, but
    // git keeps the file in the shared one.
    let common = match std::fs::read_to_string(repo.path().join("commondir")) {
        Ok(shared) => repo.path().join(shared.trim_end_matches(['\r', '\n'])),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => repo.path().to_path_buf(),
        Err(_) => return None,
    };
    let absent = |path: &str| common.join(path).try_exists().is_ok_and(|exists| !exists);
    if !absent("shallow") || !absent("info/grafts") || has_replacements(&common)? {
        return None;
    }
    let mut ids = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let id = match repo.refname_to_id(&candidate.refname) {
            Ok(id) => Some(id),
            Err(error) if error.code() == git2::ErrorCode::NotFound => None,
            Err(_) => return None,
        };
        ids.push((candidate.clone(), id));
    }
    Some(BaseKey {
        head: repo.refname_to_id("HEAD").ok()?,
        candidates: ids,
    })
}

async fn read_base_key(root: &std::path::Path, candidates: &[BaseCandidate]) -> Option<BaseKey> {
    let (root, candidates) = (root.to_path_buf(), candidates.to_vec());
    job(move || Ok(base_key(&root, &candidates)))
        .await
        .ok()
        .flatten()
}

/// Whether the task's base is covered by the key: a ref in the candidate list,
/// or a full commit id. An abbreviation or expression could come to mean
/// another commit, and a base that was not measured may have timed out.
fn task_base_settled(
    task_base: Option<&str>,
    candidates: &[BaseCandidate],
    measured: &std::collections::HashMap<String, (u32, u32)>,
) -> bool {
    let Some(base) = task_base.map(str::trim).filter(|base| !base.is_empty()) else {
        return true;
    };
    let full_id =
        matches!(base.len(), 40 | 64) && base.bytes().all(|byte| byte.is_ascii_hexdigit());
    candidates.iter().any(|candidate| {
        candidate.source == BaseSource::Task
            && measured.contains_key(&candidate.refname)
            && (candidate.refname.starts_with("refs/") || full_id)
    })
}

async fn nearest_base(
    root: &std::path::Path,
    task_base: Option<&str>,
    mut candidates: Vec<BaseCandidate>,
    last: &mut MeasuredBase,
) -> Result<Option<(BaseChoice, (u32, u32))>, String> {
    let asked = candidates.clone();
    let key = read_base_key(root, &asked).await;
    if let (Some(key), Some((known, base))) = (&key, &*last) {
        if key == known {
            return Ok(base.clone());
        }
    }
    *last = None;
    let measured = measure_bases(root, &mut candidates, &mut 0).await?;
    let base = choose_nearest(&candidates, &measured);
    // A ref that moved while git ran leaves it unclear which commits were
    // counted, even if it has since moved back.
    if let Some(key) = key.filter(|_| task_base_settled(task_base, &candidates, &measured)) {
        if read_base_key(root, &asked).await.as_ref() == Some(&key) {
            *last = Some((key, base.clone()));
        }
    }
    Ok(base)
}

pub(super) async fn branch_status(
    branch: &pb::RepoWatchBranch,
    last: &mut MeasuredBase,
) -> RepoWorkBranch {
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
    let base = if status.is_ok() {
        let candidates = base_candidates(
            branch.task_base.as_deref(),
            counts.head.as_deref(),
            counts.upstream.as_deref(),
        );
        nearest_base(root, branch.task_base.as_deref(), candidates, last).await
    } else {
        Ok(None)
    };
    let error = status.as_ref().err().or(base.as_ref().err()).cloned();
    let base = base.ok().flatten();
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn git(root: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "protocol.file.allow=always",
            ])
            .args(args)
            .current_dir(root)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn commit(root: &Path) {
        git(root, &["commit", "-qm", "change", "--allow-empty"]);
    }

    /// `main`, and a linked worktree `work` one commit ahead of it.
    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let main = temp.path().canonicalize().unwrap().join("main");
        std::fs::create_dir(&main).unwrap();
        git(&main, &["init", "-qb", "main"]);
        commit(&main);
        let work = main.parent().unwrap().join("work");
        git(
            &main,
            &["worktree", "add", "-qb", "feature", work.to_str().unwrap()],
        );
        commit(&work);
        (temp, main, work)
    }

    fn watch(root: &Path, task_base: Option<&str>) -> pb::RepoWatchBranch {
        pb::RepoWatchBranch {
            checkout: root.to_string_lossy().into_owned(),
            task_base: task_base.map(str::to_owned),
        }
    }

    /// Replaces the stored counts, so a row that shows them was not measured.
    fn plant(last: &mut MeasuredBase) {
        last.as_mut().expect("stored").1.as_mut().expect("a base").1 = (77, 77);
    }

    /// Reads the row. True when it came from the planted counts; a measured
    /// row must equal one read with nothing stored.
    async fn reused(branch: &pb::RepoWatchBranch, last: &mut MeasuredBase) -> bool {
        let row = branch_status(branch, last).await;
        let planted = row
            .base_ab
            .as_ref()
            .is_some_and(|counts| (counts.ahead, counts.behind) == (77, 77));
        if !planted {
            let fresh = branch_status(branch, &mut None).await;
            assert_eq!((row.base, row.base_ab), (fresh.base, fresh.base_ab));
        }
        planted
    }

    #[tokio::test]
    async fn base_counts_are_measured_again_only_when_a_commit_moves() {
        let (_temp, main, work) = fixture();
        let branch = watch(&work, None);
        let mut last = None;
        assert!(!reused(&branch, &mut last).await);
        plant(&mut last);
        assert!(reused(&branch, &mut last).await);
        // Edits, other branches and packing move nothing this row compares.
        std::fs::write(work.join("edited"), "text").unwrap();
        git(&main, &["branch", "unrelated"]);
        git(&main, &["pack-refs", "--all"]);
        assert!(reused(&branch, &mut last).await);
        let steps: [(&str, &dyn Fn()); 7] = [
            ("base moved after packing", &|| commit(&main)),
            ("HEAD moved", &|| commit(&work)),
            ("a nearer base appeared", &|| {
                git(&work, &["update-ref", "refs/heads/develop", "HEAD"]);
            }),
            ("that base went away", &|| {
                git(&work, &["update-ref", "-d", "refs/heads/develop"]);
            }),
            ("branch switched at the same commit", &|| {
                git(&work, &["switch", "-qc", "develop"]);
            }),
            ("tracking ref set", &|| {
                git(&work, &["branch", "-q", "--set-upstream-to=unrelated"]);
                git(&work, &["config", "branch.develop.remote", "origin"]);
                git(
                    &work,
                    &["update-ref", "refs/remotes/origin/unrelated", "unrelated"],
                );
                git(
                    &work,
                    &[
                        "config",
                        "remote.origin.fetch",
                        "+refs/heads/*:refs/remotes/origin/*",
                    ],
                );
            }),
            ("detached and moved", &|| {
                git(&work, &["switch", "-q", "--detach", "HEAD~1"]);
            }),
        ];
        for (what, step) in steps {
            step();
            assert!(!reused(&branch, &mut last).await, "{what}");
            plant(&mut last);
            assert!(reused(&branch, &mut last).await, "{what}, then still");
        }
    }

    #[tokio::test]
    async fn task_bases_are_stored_only_when_they_cannot_change_meaning() {
        let (_temp, main, work) = fixture();
        let id = git(&main, &["rev-parse", "HEAD"]);
        for base in ["main", "refs/heads/main", id.as_str()] {
            let branch = watch(&work, Some(base));
            let mut last = None;
            assert!(!reused(&branch, &mut last).await);
            plant(&mut last);
            assert!(reused(&branch, &mut last).await, "{base}");
        }
        for base in ["main~0", &id[..8], "missing"] {
            let mut last = None;
            assert!(!reused(&watch(&work, Some(base)), &mut last).await);
            assert!(last.is_none(), "{base} stored");
        }
    }

    #[tokio::test]
    async fn history_that_can_change_under_the_same_commits_is_not_stored() {
        let (_temp, main, work) = fixture();
        let branch = watch(&work, None);
        let mut last = None;
        reused(&branch, &mut last).await;
        plant(&mut last);
        let tip = git(&main, &["rev-parse", "main"]);
        let other = git(&main, &["commit-tree", "-m", "other", "main^{tree}"]);
        git(&main, &["replace", &tip, &other]);
        assert!(!reused(&branch, &mut last).await);
        assert!(last.is_none(), "replaced history stored");
        git(&main, &["pack-refs", "--all"]);
        reused(&branch, &mut last).await;
        assert!(last.is_none(), "packed replacement missed");
        git(&main, &["replace", "-d", &tip]);
        for file in ["shallow", "info/grafts"] {
            reused(&branch, &mut last).await;
            plant(&mut last);
            let path = main.join(".git").join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, format!("{}\n", git(&main, &["rev-parse", "main"]))).unwrap();
            assert!(!reused(&branch, &mut last).await, "{file}");
            assert!(last.is_none(), "{file} stored");
            std::fs::remove_file(path).unwrap();
        }
    }
}
