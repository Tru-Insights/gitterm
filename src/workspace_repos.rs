//! The repos a workspace lists (TRU-180), as pure rules: which repos its
//! chats bring in, and how manual adds and removes apply.
//!
//! A repo is a main checkout folder. Task worktrees are never repos: a
//! chat's touches are already folded to their main checkout by
//! `chat_facts`, and anything inside a task worktree is dropped here.
//!
//! Every other linked worktree folds to its main checkout by its git
//! common dir ([`main_checkout`]), wherever it lives: GitTerm's task root,
//! a `.claude/worktrees/` folder, or one an agent made beside the repo
//! (`<org>/.worktrees/<repo>-<branch>`). Folding runs git, blocking, and
//! only for a linked worktree.

use crate::chats::ChatIndexEntry;
use std::path::{Path, PathBuf};

/// The deepest ancestor of `path` (itself included) holding a `.git`
/// entry: a directory for a main checkout, a file for a linked worktree
/// or a submodule.
pub use gitterm_core::workers::checkout_root;

/// The git common dir of a checkout, and the main checkout a folder
/// belongs to; GPUI's fixture folds a delegated repo with the same copy.
pub use gitterm_core::workers::{git_common_dir, main_checkout};

/// `dirs` with every linked worktree folded to its main checkout, in
/// order, each once.
pub fn fold_worktrees(dirs: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut folded: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        let main = main_checkout(&dir);
        if !folded.contains(&main) {
            folded.push(main);
        }
    }
    folded
}

/// The main checkouts the chats `work` edited or ran a recognized write
/// command in, then `workers` and delegated targets, in first-touch order.
/// Reads (touches without edits) never count. A dir inside one of
/// `task_worktrees` is not a repo and is left out.
pub fn auto_repo_candidates(
    work: &[&ChatIndexEntry],
    workers: &[PathBuf],
    task_worktrees: &[PathBuf],
    delegated: &[PathBuf],
) -> Vec<PathBuf> {
    auto_repo_candidates_with(work, workers, task_worktrees, delegated, main_checkout)
}

/// The desktop already has canonical checkout identities in its agent facts.
pub fn auto_repo_candidates_from_facts(
    work: &[&ChatIndexEntry],
    workers: &[PathBuf],
    task_worktrees: &[PathBuf],
    delegated: &[PathBuf],
) -> Vec<PathBuf> {
    let roots: std::collections::HashMap<_, _> = work
        .iter()
        .filter_map(|chat| chat.facts.as_ref())
        .flat_map(|facts| &facts.checkouts)
        .map(|checkout| (checkout.dir.as_path(), checkout.repo.as_path()))
        .collect();
    let mut seen = std::collections::HashSet::new();
    auto_repo_candidates_with(work, workers, task_worktrees, delegated, |path| {
        roots.get(path).copied().unwrap_or(path).to_path_buf()
    })
    .into_iter()
    .map(|path| gitterm_core::guidelines::repo_key(&path))
    .filter(|path| seen.insert(path.clone()))
    .collect()
}

fn auto_repo_candidates_with(
    work: &[&ChatIndexEntry],
    workers: &[PathBuf],
    task_worktrees: &[PathBuf],
    delegated: &[PathBuf],
    main_checkout: impl Fn(&Path) -> PathBuf,
) -> Vec<PathBuf> {
    let mut chats: Vec<&ChatIndexEntry> = work.to_vec();
    chats.sort_by_key(|entry| entry.mtime);
    let mut found: Vec<PathBuf> = Vec::new();
    let mut push = |dir: &Path| {
        let in_task = task_worktrees.iter().any(|tree| dir.starts_with(tree));
        if !in_task && !found.iter().any(|known| known == dir) {
            found.push(dir.to_path_buf());
        }
    };
    for facts in chats.iter().filter_map(|entry| entry.facts.as_ref()) {
        for repo in facts.repos_touched.iter().filter(|repo| repo.edits > 0) {
            push(&repo.dir);
        }
        for checkout in facts.checkouts.iter().filter(|c| c.edits > 0) {
            push(&checkout.repo);
        }
        for repo in &facts.repo_work {
            push(repo);
        }
    }
    for dir in workers {
        push(dir);
    }
    let mut roots = std::collections::HashSet::new();
    let mut dirs = std::collections::HashSet::new();
    for dir in delegated {
        if !dirs.insert(dir) {
            continue;
        }
        let path = crate::worktree_follow::resolve_for_match(dir);
        if let Some(root) = checkout_root(&path) {
            // Many workers share one checkout; resolve each distinct root once.
            if roots.insert(root.clone()) {
                push(&main_checkout(&root));
            }
        }
    }
    found
}

/// Delegation targets belonging to chats in `work`: explicit checkout,
/// worker repository, and extra writable directories.
pub fn delegation_targets(
    work: &[&ChatIndexEntry],
    delegations: &[crate::tasks::Delegation],
    tasks: &[crate::tasks::TaskRecord],
) -> Vec<PathBuf> {
    delegation_targets_with(work, delegations, |id| {
        tasks
            .iter()
            .find(|task| task.task_id == id)
            .and_then(worker_repo)
    })
}

fn delegation_targets_with<'a>(
    work: &[&ChatIndexEntry],
    delegations: &[crate::tasks::Delegation],
    task_repo: impl Fn(&str) -> Option<&'a Path>,
) -> Vec<PathBuf> {
    let chats: std::collections::HashSet<&str> =
        work.iter().map(|entry| entry.id.as_str()).collect();
    let mut targets = Vec::new();
    for delegation in delegations {
        if !delegation
            .parent
            .chat_session_id
            .as_deref()
            .is_some_and(|chat| chats.contains(chat))
        {
            continue;
        }
        if let Some(checkout) = &delegation.options.checkout {
            targets.push(checkout.clone());
        }
        targets.extend(delegation.options.add_dirs.iter().cloned());
        if let crate::tasks::DelegationChild::TaskSession { task_id, .. } = &delegation.child {
            if let Some(repo) = task_repo(task_id) {
                targets.push(repo.to_path_buf());
            }
        }
    }
    targets
}

/// Reconcile a Find publication against the current workspace and task inputs.
/// The caller owns persistence. Checkout and directory probes require a
/// blocking worker.
pub fn sync_index_repos<'a>(
    workspaces: impl Iterator<
        Item = (
            usize,
            &'a gitterm_core::workspace_config::WorkspaceConfig,
            bool,
        ),
    >,
    tasks: &gitterm_core::tasks::TaskStore,
    index: &[ChatIndexEntry],
) -> Vec<(usize, Vec<PathBuf>)> {
    use gitterm_core::{chat_facts::ChildKind, remote::config::WorkspaceLocationConfig, work};

    let workspaces = workspaces.filter(|(_, workspace, claimed)| {
        workspace.active
            && workspace.parked.is_none()
            && workspace.done_at.is_none()
            && workspace.remote_session.is_none()
            && !matches!(
                workspace.location,
                Some(WorkspaceLocationConfig::RemoteAgent { .. })
            )
            && work::catalog::is_work(&workspace.chats, *claimed)
    });
    let task_worktrees: std::collections::HashSet<_> = tasks
        .tasks()
        .iter()
        .filter_map(|task| task.worktree.path.as_ref())
        .collect();
    let task_worktrees: Vec<_> = task_worktrees.into_iter().cloned().collect();
    let worker_repos: std::collections::HashMap<_, _> = tasks
        .tasks()
        .iter()
        .filter_map(|task| Some((task.task_id.as_str(), worker_repo(task)?)))
        .collect();
    let canonical = |dir: &Path| dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let mut joins = Vec::new();
    for (position, workspace, _) in workspaces {
        let chats = if workspace.chats.is_empty() {
            work::summary::work_chats(index, Path::new(&workspace.dir))
        } else {
            work::summary::chats_under(index, &workspace.chats)
        };
        let workers: Vec<_> = chats
            .iter()
            .filter_map(|entry| entry.facts.as_ref())
            .flat_map(|facts| &facts.children)
            .filter(|child| child.kind == ChildKind::Worker)
            .filter_map(|child| worker_repos.get(child.task_id.as_deref()?))
            .map(|dir| dir.to_path_buf())
            .collect();
        let delegated = delegation_targets_with(&chats, tasks.delegations(), |id| {
            worker_repos.get(id).copied()
        });
        let candidates =
            auto_repo_candidates_from_facts(&chats, &workers, &task_worktrees, &delegated);
        if candidates.is_empty() {
            continue;
        }
        let listed: Vec<_> = workspace
            .repos
            .iter()
            .map(|dir| canonical(Path::new(dir)))
            .collect();
        let removed: Vec<_> = workspace
            .repos_removed
            .iter()
            .map(|dir| canonical(Path::new(dir)))
            .collect();
        let (_, joined) = derive_repo_list(
            &canonical(Path::new(&workspace.dir)),
            &listed,
            &candidates,
            &[],
            &removed,
        );
        let joined: Vec<_> = joined.into_iter().filter(|dir| dir.is_dir()).collect();
        if !joined.is_empty() {
            joins.push((position, joined));
        }
    }
    joins
}

fn worker_repo(task: &gitterm_core::tasks::TaskRecord) -> Option<&Path> {
    let common = &task.repository.common_dir;
    (common.file_name()? == ".git")
        .then(|| common.parent())
        .flatten()
}

/// A workspace's repo list after applying what joined: `home` first,
/// then `current` in its order, then manual adds and auto `candidates`
/// not yet listed. Ancestors of home only appear when manually added: a
/// shared notes repo does not join through notes writes. A dir in `removed`
/// is never listed (home excepted).
/// Returns the list and the candidates that joined by this call.
pub fn derive_repo_list(
    home: &Path,
    current: &[PathBuf],
    candidates: &[PathBuf],
    added: &[PathBuf],
    removed: &[PathBuf],
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut list = vec![home.to_path_buf()];
    let listable = |dir: &Path, list: &[PathBuf]| {
        dir != home
            && !removed.iter().any(|gone| gone == dir)
            && !list.iter().any(|known| known == dir)
    };
    for dir in current.iter().chain(added) {
        if listable(dir, &list) && (!home.starts_with(dir) || added.contains(dir)) {
            list.push(dir.clone());
        }
    }
    let mut joined = Vec::new();
    for dir in candidates {
        // Notes written below a workspace home belong to its parent notes
        // repo for git identity, but never auto-join that repo to the work.
        if listable(dir, &list) && !home.starts_with(dir) {
            list.push(dir.clone());
            joined.push(dir.clone());
        }
    }
    (list, joined)
}

/// Records a manual add of `dir`: it is listed and no longer removed.
pub use gitterm_core::workspace_config::{add_manually, remove_manually};

/// The repo a path is in among `repos`: the deepest one containing it.
pub fn containing_repo<'a>(path: &Path, repos: &'a [PathBuf]) -> Option<&'a PathBuf> {
    repos
        .iter()
        .filter(|repo| path.starts_with(repo))
        .max_by_key(|repo| repo.components().count())
}

pub use gitterm_core::checkout_name::repo_name;

/// The Files panel's top-level folders (TRU-192): for a piece of work,
/// each listed repo, then the work's `docs` folder when `docs` exists.
/// `None` for a folder workspace, which browses its own dir as before.
pub fn files_roots(work: bool, repos: &[PathBuf], docs: Option<PathBuf>) -> Option<Vec<PathBuf>> {
    work.then(|| {
        let mut roots: Vec<PathBuf> = Vec::new();
        for dir in repos.iter().cloned().chain(docs) {
            if !roots.contains(&dir) {
                roots.push(dir);
            }
        }
        roots
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat_facts::{ChatFacts, CheckoutTouch, RepoTouch};
    use crate::chats::ChatBackend;
    use std::time::{Duration, SystemTime};

    fn entry(id: &str, age_secs: u64, facts: ChatFacts) -> ChatIndexEntry {
        ChatIndexEntry {
            id: id.to_string(),
            backend: ChatBackend::Claude,
            path: PathBuf::from(format!("/tmp/{id}.jsonl")),
            cwd: PathBuf::from("/w/home"),
            repo_root: None,
            is_worktree: false,
            branch: None,
            title: id.to_string(),
            latest: None,
            mtime: SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000 - age_secs),
            size: 0,
            dead_cwd: false,
            facts: Some(facts),
            root_id: None,
        }
    }

    fn touch(dir: &str, edits: u64) -> RepoTouch {
        RepoTouch {
            extra: Default::default(),
            dir: PathBuf::from(dir),
            edits,
        }
    }

    fn checkout(repo: &str, dir: &str, edits: u64) -> CheckoutTouch {
        CheckoutTouch {
            extra: Default::default(),
            repo: PathBuf::from(repo),
            dir: PathBuf::from(dir),
            branch: Some("feature".into()),
            edits,
            last: "2026-10-30T00:00:00Z".into(),
        }
    }

    fn paths(dirs: &[&str]) -> Vec<PathBuf> {
        dirs.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn candidates_are_edited_main_checkouts_in_first_touch_order() {
        let older = entry(
            "older",
            500,
            ChatFacts {
                repos_touched: vec![touch("/w/api", 3), touch("/w/read-only", 0)],
                // An edit in a linked worktree counts for its main checkout.
                checkouts: vec![checkout("/w/infra", "/w/infra-wt-feature", 2)],
                ..ChatFacts::default()
            },
        );
        let newer = entry(
            "newer",
            10,
            ChatFacts {
                repos_touched: vec![touch("/w/web", 1), touch("/w/api", 9)],
                ..ChatFacts::default()
            },
        );
        // Given newest first, as the index lists chats.
        let candidates = auto_repo_candidates(
            &[&newer, &older],
            &paths(&["/w/worker-repo", "/w/api"]),
            &[],
            &[],
        );
        assert_eq!(
            candidates,
            paths(&["/w/api", "/w/infra", "/w/web", "/w/worker-repo"])
        );
    }

    #[test]
    fn commit_and_pr_only_chat_repos_join_but_reads_do_not() {
        let chat = entry(
            "chat",
            1,
            ChatFacts {
                repos_touched: vec![touch("/w/read-only", 0), touch("/w/commit", 0)],
                repo_work: paths(&["/w/commit", "/w/pr"]),
                ..ChatFacts::default()
            },
        );
        assert_eq!(
            auto_repo_candidates(&[&chat], &[], &[], &[]),
            paths(&["/w/commit", "/w/pr"])
        );
    }

    #[test]
    fn notes_parent_does_not_join_from_writes_delegations_or_an_old_save() {
        let fixture = tempfile::tempdir().unwrap();
        let parent = fixture.path().join("notes");
        let home = parent.join("example-work");
        std::fs::create_dir_all(home.join("docs")).unwrap();
        git2::Repository::init(&parent).unwrap();
        let parent = std::fs::canonicalize(parent).unwrap();
        let home = std::fs::canonicalize(home).unwrap();
        let chat = entry(
            "notes-writer",
            1,
            ChatFacts {
                repos_touched: vec![RepoTouch {
                    extra: Default::default(),
                    dir: parent.clone(),
                    edits: 1,
                }],
                repo_work: vec![parent.clone()],
                ..ChatFacts::default()
            },
        );
        let candidates = auto_repo_candidates(&[&chat], &[], &[], std::slice::from_ref(&home));
        assert_eq!(candidates, vec![parent.clone()]);
        let (repos, joined) =
            derive_repo_list(&home, std::slice::from_ref(&parent), &candidates, &[], &[]);
        assert_eq!(repos, vec![home.clone()]);
        assert!(joined.is_empty());
        // An explicit manual add remains a deliberate choice.
        let (repos, _) = derive_repo_list(&home, &[], &[], std::slice::from_ref(&parent), &[]);
        assert_eq!(repos, vec![home, parent]);
    }

    #[test]
    fn removed_repo_does_not_rejoin_after_a_write() {
        let candidates = paths(&["/w/repo"]);
        let (repos, joined) =
            derive_repo_list(Path::new("/w/home"), &[], &candidates, &[], &candidates);
        assert_eq!(repos, paths(&["/w/home"]));
        assert!(joined.is_empty());
    }

    #[test]
    fn review_checkout_and_add_dirs_are_delegation_candidates_for_the_parent_chat() {
        use crate::tasks::{
            Delegation, DelegationChild, DelegationKind, DelegationParent, DelegationRunOptions,
            DelegationStatus, ExecutorTarget, GitBase, NewTaskRecord, RepositoryIdentity,
            StoppingBoundary, TaskRecord, WorkspaceIdentity, WorkspaceLocationIdentity,
        };
        let chat = entry("parent-chat", 1, ChatFacts::default());
        let delegation = Delegation {
            delegation_id: "d1".into(),
            kind: DelegationKind::Review,
            parent: DelegationParent {
                session_uid: "tab".into(),
                chat_session_id: Some("parent-chat".into()),
                workspace: "ws".into(),
                cwd: "/w/home".into(),
            },
            child: DelegationChild::CodexReview {
                thread_id: None,
                model: None,
            },
            brief: "review".into(),
            target: None,
            previous: None,
            status: DelegationStatus::Requested,
            superseded_by: None,
            result: None,
            created_at: "2026-11-05T00:00:00Z".into(),
            updated_at: "2026-11-05T00:00:00Z".into(),
            delivered_at: None,
            delivered: false,
            dismissed_at: None,
            options: DelegationRunOptions {
                checkout: Some("/w/reviewed".into()),
                add_dirs: paths(&["/w/extra"]),
                ..DelegationRunOptions::default()
            },
            time_limit_reached_at: None,
            time_limit_deadline_unix_ms: None,
            acp_close_deadline_unix_ms: None,
            extra: Default::default(),
            worker_recovery_required: false,
        };
        assert_eq!(
            delegation_targets(&[&chat], std::slice::from_ref(&delegation), &[]),
            paths(&["/w/reviewed", "/w/extra"])
        );
        let task = TaskRecord::new_draft(
            NewTaskRecord {
                task_id: "task-1".into(),
                title: "worker".into(),
                objective: "work".into(),
                workspace: WorkspaceIdentity {
                    name: "ws".into(),
                    location: WorkspaceLocationIdentity::Local {
                        directory: "/w/home".into(),
                    },
                },
                repository: RepositoryIdentity {
                    common_dir: "/w/task-repo/.git".into(),
                    remote_url: None,
                },
                issue: None,
                base: GitBase {
                    reference: "main".into(),
                    commit: "abc".into(),
                },
                branch: "feature".into(),
                executor: ExecutorTarget::Local,
                harness: None,
                stopping_boundary: StoppingBoundary::ImplementUntilTestsPass,
            },
            "2026-11-05T00:00:00Z",
        );
        let mut worker = delegation.clone();
        worker.kind = DelegationKind::Implement;
        worker.child = DelegationChild::TaskSession {
            task_id: "task-1".into(),
            task_session_id: None,
            conversation: None,
            preset_name: None,
            model: None,
            role: None,
        };
        worker.options = DelegationRunOptions::default();
        assert_eq!(
            delegation_targets(&[&chat], &[worker], &[task]),
            paths(&["/w/task-repo"])
        );
        let unrelated = entry("other-chat", 1, ChatFacts::default());
        assert!(delegation_targets(&[&unrelated], &[delegation], &[]).is_empty());
    }

    #[test]
    fn task_worktrees_are_never_repos() {
        let chat = entry(
            "chat",
            1,
            ChatFacts {
                repos_touched: vec![touch("/tasks/api-ops-1", 4), touch("/w/api", 1)],
                checkouts: vec![checkout("/tasks/api-ops-1/sub", "/tasks/api-ops-1/sub", 1)],
                ..ChatFacts::default()
            },
        );
        let candidates = auto_repo_candidates(&[&chat], &[], &paths(&["/tasks/api-ops-1"]), &[]);
        assert_eq!(candidates, paths(&["/w/api"]));
    }

    #[test]
    fn the_list_keeps_home_first_and_join_order_and_honours_manual_edits() {
        let home = Path::new("/w/home");
        let (list, joined) = derive_repo_list(
            home,
            &paths(&["/w/home", "/w/api"]),
            &paths(&["/w/home", "/w/api", "/w/web", "/w/infra"]),
            &[],
            &paths(&["/w/infra"]),
        );
        assert_eq!(list, paths(&["/w/home", "/w/api", "/w/web"]));
        assert_eq!(joined, paths(&["/w/web"]));

        // Nothing new: nothing joins, order stays.
        let (again, joined) = derive_repo_list(home, &list, &paths(&["/w/web"]), &[], &[]);
        assert_eq!(again, list);
        assert!(joined.is_empty());

        // Remove web by hand, add infra by hand.
        let mut added = Vec::new();
        let mut removed = paths(&["/w/infra"]);
        remove_manually(Path::new("/w/web"), &mut added, &mut removed);
        add_manually(Path::new("/w/infra"), &mut added, &mut removed);
        assert_eq!(added, paths(&["/w/infra"]));
        assert_eq!(removed, paths(&["/w/web"]));
        let current: Vec<PathBuf> = list.into_iter().filter(|d| d != "/w/web").collect();
        let (list, joined) = derive_repo_list(
            home,
            &current,
            &paths(&["/w/web", "/w/api"]),
            &added,
            &removed,
        );
        assert_eq!(list, paths(&["/w/home", "/w/api", "/w/infra"]));
        assert!(joined.is_empty());
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = crate::agentd::git::git_command()
            .args(args)
            .current_dir(dir)
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?} failed in {}", dir.display());
    }

    /// `<root>/<name>` with one empty commit on `main`.
    fn init_repo(root: &Path, name: &str) -> PathBuf {
        let repo = root.join(name);
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(
            &repo,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
        std::fs::canonicalize(repo).unwrap()
    }

    fn add_worktree(repo: &Path, path: &Path, branch: &str) {
        git(
            repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                branch,
                path.to_str().unwrap(),
            ],
        );
    }

    #[test]
    fn linked_worktrees_fold_to_their_main_checkout_wherever_they_live() {
        let temp = tempfile::tempdir().unwrap();
        let org = std::fs::canonicalize(temp.path()).unwrap().join("org");
        let api = init_repo(&org, "api");
        // An agent-made worktree beside the repo, outside any task root.
        let agent_made = org.join(".worktrees").join("api-feature");
        add_worktree(&api, &agent_made, "feature");
        // A Claude Code worktree inside the checkout.
        let nested = api.join(".claude").join("worktrees").join("agent-1");
        add_worktree(&api, &nested, "agent-1");
        let plain = org.join("plain");
        std::fs::create_dir_all(&plain).unwrap();

        assert_eq!(main_checkout(&api), api);
        assert_eq!(main_checkout(&agent_made), api);
        assert_eq!(main_checkout(&nested), api);
        std::fs::create_dir_all(agent_made.join("docs")).unwrap();
        assert_eq!(main_checkout(&agent_made.join("docs")), api.join("docs"));
        assert_eq!(main_checkout(&plain), plain);
        assert_eq!(
            git_common_dir(&agent_made).unwrap(),
            std::fs::canonicalize(api.join(".git")).unwrap()
        );

        // A saved list holding worktree paths folds, order kept, once each.
        let web = init_repo(&org, "web");
        assert_eq!(
            fold_worktrees(vec![
                agent_made.clone(),
                web.clone(),
                api.clone(),
                nested.clone()
            ]),
            vec![api.clone(), web.clone()]
        );

        // The chats' candidates fold before the list is derived.
        let chat = entry(
            "chat",
            1,
            ChatFacts {
                repos_touched: vec![RepoTouch {
                    extra: Default::default(),
                    dir: agent_made.clone(),
                    edits: 2,
                }],
                ..ChatFacts::default()
            },
        );
        let candidates = fold_worktrees(auto_repo_candidates(&[&chat], &[], &[], &[]));
        let (list, joined) = derive_repo_list(&org.join("home"), &[], &candidates, &[], &[]);
        assert_eq!(list, vec![org.join("home"), api.clone()]);
        assert_eq!(joined, vec![api]);
    }

    #[test]
    fn repo_write_finding_6_delegated_folders_are_repository_roots() {
        let temp = tempfile::tempdir().unwrap();
        let repo = init_repo(temp.path(), "api");
        let linked = temp.path().join("linked");
        add_worktree(&repo, &linked, "feature");
        let subdir = linked.join("src");
        std::fs::create_dir_all(&subdir).unwrap();
        let plain = temp.path().join("docs");
        std::fs::create_dir_all(&plain).unwrap();
        assert_eq!(
            fold_worktrees(auto_repo_candidates(&[], &[], &[], &[subdir, plain])),
            vec![repo]
        );
    }

    #[test]
    fn a_path_belongs_to_the_deepest_listed_repo() {
        let repos = paths(&["/w", "/w/api", "/w/api/vendor/lib"]);
        assert_eq!(
            containing_repo(Path::new("/w/api/src"), &repos),
            Some(&PathBuf::from("/w/api"))
        );
        assert_eq!(
            containing_repo(Path::new("/w/api/vendor/lib/x"), &repos),
            Some(&PathBuf::from("/w/api/vendor/lib"))
        );
        assert_eq!(containing_repo(Path::new("/elsewhere"), &repos), None);
    }

    #[test]
    fn files_roots_are_the_works_repos_then_its_docs() {
        let repos = [PathBuf::from("/w/api"), PathBuf::from("/w/web")];
        assert_eq!(
            files_roots(true, &repos, Some(PathBuf::from("/home/work/x/docs"))),
            Some(vec![
                PathBuf::from("/w/api"),
                PathBuf::from("/w/web"),
                PathBuf::from("/home/work/x/docs"),
            ])
        );
        // No docs folder; a repo listed twice shows once.
        let twice = [PathBuf::from("/w/api"), PathBuf::from("/w/api")];
        assert_eq!(
            files_roots(true, &twice, None),
            Some(vec![PathBuf::from("/w/api")])
        );
        // A folder workspace keeps browsing its own dir.
        assert_eq!(files_roots(false, &repos, None), None);
    }
}
