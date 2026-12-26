//! Counts actual commands launched by the core runners, in a subprocess with
//! fixture-only HOME/PATH. No ambient gh, credentials, config or transcripts.
use super::*;
use gitterm_core::{chat_facts, chats::ChatBackend, tasks::*, work::state::*, work::summary::*};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

fn commands(root: &Path, name: &str) -> Vec<String> {
    std::fs::read_to_string(root.join(name))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}
fn clear(root: &Path, name: &str) {
    std::fs::write(root.join(name), "").unwrap();
}
fn git(root: &Path, args: &[&str]) {
    let output = gitterm_core::git_status::git_command()
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn refresh_churn_start_and_three_minutes() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir_in("/private/tmp").unwrap();
    let bin = root.path().join("bin");
    let home = root.path().join("home");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    // Both sync and async core git runners resolve this executable. Log every
    // invocation, then use real git against synthetic repositories only.
    std::fs::write(bin.join("git"), "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$GITTERM_TEST_RECORD_ROOT/git.log\"\nexec /usr/bin/git \"$@\"\n").unwrap();
    std::fs::write(bin.join("gh"), r#"#!/bin/sh
printf '%s\n' "$*" >> "$GITTERM_TEST_RECORD_ROOT/gh.log"
case "$*" in
  --version) echo fixture-gh; exit 0;;
  'auth token'*) echo fixture-token; exit 0;;
  'api user'*) echo fixture-user; exit 0;;
  'pr list'*) echo '[]'; exit 0;;
esac
for arg in "$@"; do endpoint="$arg"; done
case "$endpoint" in
  user) body='{"login":"fixture-user"}';;
  */pulls/[0-9]*)
    case "$endpoint" in
      */reviews*|*/comments*) body='[]';;
      *) body='{"state":"open","title":"Fixture PR","user":{"login":"fixture-author"},"head":{"sha":"fixture-head","repo":{"full_name":"example/fixture"}},"base":{"ref":"main"}}';;
    esac;;
  */check-runs*) body='{"check_runs":[{"name":"fixture","status":"completed","conclusion":"success"}]}';;
  */status*) body='{"statuses":[]}';;
  */branches/main) body='{}';;
  *) body='[]';;
esac
case "$*" in
  *If-None-Match*) printf 'HTTP/2.0 304 Not Modified\r\n\r\n';;
  *) printf 'HTTP/2.0 200 OK\r\nETag: fixture\r\n\r\n%s\n' "$body";;
esac
"#).unwrap();
    for name in ["git", "gh"] {
        std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "data::refresh_churn_tests::refresh_churn_child",
            "--nocapture",
        ])
        .env("GITTERM_TEST_RECORD_ROOT", root.path())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("GITTERM_V6_CONFIG_DIR", root.path().join("catalog"))
        .env("GH_CONFIG_DIR", home.join("gh"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("CODEX_HOME")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .output()
        .unwrap();
    eprintln!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn refresh_churn_child() {
    let Some(root) = std::env::var_os("GITTERM_TEST_RECORD_ROOT").map(PathBuf::from) else {
        return;
    };
    let config = root.join("catalog");
    std::fs::create_dir_all(&config).unwrap();
    let mut repos = vec![];
    let mut trees = vec![];
    for i in 0..20 {
        let repo = root.join(format!("repo-{i:02}"));
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(
            &repo,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "fixture",
            ],
        );
        let tree = root.join(format!("tree-{i:02}"));
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "TRU-274-fixture",
                tree.to_str().unwrap(),
            ],
        );
        repos.push(repo.canonicalize().unwrap());
        trees.push(tree.canonicalize().unwrap());
    }
    let now = chrono::Utc::now();
    let at = (now - chrono::Duration::hours(1)).to_rfc3339();
    let mut document = TaskStoreDocument::default();
    for i in 0..800 {
        let r = i % 3;
        let created = if i < 3 {
            at.clone()
        } else {
            (now - chrono::Duration::days(30)).to_rfc3339()
        };
        let mut task = TaskRecord::new_draft(
            NewTaskRecord {
                task_id: format!("fixture-task-{i}"),
                title: "Fixture worker".into(),
                objective: "Fixture".into(),
                workspace: WorkspaceIdentity {
                    name: "Fixture".into(),
                    location: WorkspaceLocationIdentity::Local {
                        directory: repos[0].clone(),
                    },
                },
                repository: RepositoryIdentity {
                    common_dir: repos[r].join(".git"),
                    remote_url: Some(format!("https://github.com/example/repo-{r:02}.git")),
                },
                issue: None,
                base: GitBase {
                    reference: "main".into(),
                    commit: "fixture-sha".into(),
                },
                branch: "TRU-274-fixture".into(),
                executor: ExecutorTarget::Local,
                harness: None,
                stopping_boundary: StoppingBoundary::ImplementUntilTestsPass,
            },
            &at,
        );
        task.worktree.path = Some(trees[r].clone());
        task.worktree.state = TaskWorktreeState::Ready;
        document.tasks.push(task);
        document.delegations.push(Delegation {
            delegation_id: format!("fixture-delegation-{i}"),
            kind: DelegationKind::Implement,
            parent: DelegationParent {
                session_uid: "fixture-tab".into(),
                chat_session_id: Some("fixture-chat".into()),
                workspace: "Fixture".into(),
                cwd: repos[0].clone(),
            },
            child: DelegationChild::TaskSession {
                task_id: format!("fixture-task-{i}"),
                task_session_id: None,
                conversation: None,
                preset_name: None,
                model: None,
                role: None,
            },
            brief: "Fixture".into(),
            target: None,
            previous: None,
            status: DelegationStatus::Requested,
            superseded_by: None,
            result: None,
            created_at: created.clone(),
            updated_at: created,
            delivered_at: None,
            delivered: false,
            dismissed_at: None,
            options: DelegationRunOptions {
                checkout: Some(trees[r].clone()),
                ..Default::default()
            },
            time_limit_reached_at: None,
            time_limit_deadline_unix_ms: None,
            extra: Default::default(),
            worker_recovery_required: false,
        });
    }
    std::fs::write(
        config.join("tasks.json"),
        serde_json::to_vec(&document).unwrap(),
    )
    .unwrap();
    std::fs::write(config.join("workspaces.json"), serde_json::to_vec(&serde_json::json!({
        "active_workspace":0, "workspaces":[{"name":"Fixture","abbrev":"F","color":"blue","dir":repos[0],"repos":repos,"chats":["fixture-chat"],"tabs":[]}], "repos":[]
    })).unwrap()).unwrap();
    let facts = chat_facts::ChatFacts {
        repo_work: repos.clone(),
        checkouts: repos
            .iter()
            .zip(&trees)
            .map(|(repo, tree)| chat_facts::CheckoutTouch {
                extra: Default::default(),
                repo: repo.clone(),
                dir: tree.clone(),
                branch: Some("TRU-274-fixture".into()),
                edits: 1,
                last: at.clone(),
            })
            .collect(),
        prs: (0..20)
            .map(|i| chat_facts::PrRef {
                extra: Default::default(),
                repo: format!("example/repo-{i:02}"),
                number: 1,
                url: format!("https://github.com/example/repo-{i:02}/pull/1"),
            })
            .collect(),
        ..Default::default()
    };
    let indexed = vec![gitterm_core::chats::ChatIndexEntry {
        id: "fixture-chat".into(),
        backend: ChatBackend::Claude,
        path: root.join("placeholder.jsonl"),
        cwd: repos[0].clone(),
        repo_root: Some(repos[0].clone()),
        is_worktree: false,
        branch: Some("main".into()),
        title: "Fixture".into(),
        latest: None,
        mtime: SystemTime::now(),
        size: 0,
        dead_cwd: false,
        facts: Some(facts.clone()),
        root_id: None,
    }];
    let facts_dir = chat_facts::facts_dir(&config);
    std::fs::create_dir_all(&facts_dir).unwrap();
    std::fs::write(
        chat_facts::facts_path(&facts_dir, ChatBackend::Claude, "fixture-chat").unwrap(),
        serde_json::to_vec(&facts).unwrap(),
    )
    .unwrap();
    let home = root.join("home");
    let transcript = home.join(".claude/projects/fixture/fixture-chat.jsonl");
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    std::fs::write(
        &transcript,
        serde_json::json!({"type":"user", "cwd":repos[0],
        "timestamp":at, "message":{"content":"Fixture TRU-274 work"}})
        .to_string(),
    )
    .unwrap();
    let catalog = crate::workspace_config::IcedCatalog::read(&config).unwrap();
    let saved = &catalog.workspaces()[0];
    clear(&root, "git.log");
    clear(&root, "gh.log");
    // Production read() publishes a cheap saved-facts snapshot first, then
    // loads the index. Exercise both phases, including their command budget.
    IcedWorkData::read_with_progress(
        &config,
        &TaskSource::iced(&config),
        None,
        1,
        saved,
        Focus::Latest,
        None,
        false,
        |_| {},
    )
    .unwrap();
    let early_git = commands(&root, "git.log").len();
    eprintln!("churn early snapshot git={early_git}");
    let data = IcedWorkData::read_with_home(&config, Some(&home), 1, saved, Focus::Latest).unwrap();
    assert_eq!(data.facts.repos.len(), 20);
    assert_eq!(data.branches.len(), 20);
    assert!(data.errors.is_empty(), "{:?}", data.errors);
    assert!(
        data.branches.iter().all(|row| row.error.is_none()),
        "{:?}",
        data.branches
            .iter()
            .filter_map(|b| b.error.as_ref())
            .collect::<Vec<_>>()
    );
    let start = commands(&root, "git.log");
    // Iced initial: documents list/common-dir + overview list/status/base
    // per repo (work_documents::HostGit, workspace_overview::read_checkout).
    let startup_bound = 20 * 5 + 1; // One cold index repo probe; repo joins are counted below.
    eprintln!(
        "churn startup git={} Iced bound={startup_bound}",
        start.len()
    );

    // The agent's join uses the same committed task view and repo rules.
    // These 800 workers share three checkouts, so they must not fan out git.
    clear(&root, "git.log");
    let tasks = TaskSource::iced(&config).load().unwrap();
    let sync = |workspaces: &[gitterm_core::workspace_config::WorkspaceConfig], index: &[_]| {
        gitterm_core::workspace_repos::sync_index_repos(
            workspaces
                .iter()
                .enumerate()
                .map(|(i, row)| (i, row, false)),
            &tasks,
            index,
        )
    };
    assert!(sync(std::slice::from_ref(saved), &indexed).is_empty());
    let joins = commands(&root, "git.log");
    eprintln!("churn repo joins git={} for 800 workers", joins.len());

    clear(&root, "git.log");
    let mut workspaces = Vec::new();
    let mut chats = Vec::new();
    for (i, repo) in repos.iter().enumerate() {
        let mut row = saved.clone();
        row.dir = repo.to_string_lossy().into_owned();
        let mut entry = indexed[0].clone();
        if i != 0 {
            entry.id = format!("fixture-chat-{i}");
        }
        row.chats = vec![entry.id.clone()];
        // Include all existing repos to measure the no-write publication.
        workspaces.push(row);
        for j in 0..499 {
            let mut child = entry.clone();
            child.id = format!("fixture-child-{i}-{j}");
            child.root_id = Some(entry.id.clone());
            child.facts = None;
            chats.push(child);
        }
        chats.push(entry);
    }
    let started = Instant::now();
    assert!(sync(&workspaces, &chats).is_empty());
    let elapsed = started.elapsed();
    let large_joins = commands(&root, "git.log");
    assert!(
        large_joins.len() <= 3,
        "per-worker git fan-out: {}",
        large_joins.len()
    );
    eprintln!(
        "churn repo publication: {} chats, {} workspaces, {} tasks, {:?}, {} git launches",
        chats.len(),
        workspaces.len(),
        tasks.tasks().len(),
        elapsed,
        large_joins.len()
    );

    // Keep the Iced reducer cadence as a comparison. The visible launch
    // budget is exercised against the real Repo branch feed.
    for visible in [false, true] {
        clear(&root, "git.log");
        let mut state = State::default();
        data.apply(&mut state);
        let begin = Instant::now();
        let mut rounds = 0;
        for second in 1..=180 {
            for effect in state.reduce(Intent::Poll {
                workspace: 1,
                visible,
                now: begin + Duration::from_secs(second),
                wall_time: SystemTime::now(),
            }) {
                match effect {
                    Effect::Refresh { stamp, plan } => {
                        rounds += 1;
                        let result = RefreshOutcome {
                            mode: plan.mode,
                            branches: plan.previous,
                            errors: Vec::new(),
                            git_runs: 0,
                            skipped_unchanged: 0,
                            took: Duration::ZERO,
                        };
                        state.reduce(Intent::RefreshFinished {
                            stamp,
                            result,
                            now: begin + Duration::from_secs(second),
                            visible,
                        });
                    }
                    Effect::ScanDocuments { stamp, request } => {
                        let result = scan_work_documents(&request);
                        state.reduce(Intent::DocumentsFinished {
                            stamp,
                            result: Ok(result),
                            now: begin + Duration::from_secs(second),
                        });
                    }
                    _ => panic!("unchanged poll rebuilt index/summary"),
                }
            }
        }
        let counts = commands(&root, "git.log");
        eprintln!(
            "churn visible={visible} rounds={rounds} desktop git={}",
            counts.len()
        );
        if !visible {
            assert!(counts.is_empty());
        }
        assert_eq!(rounds, if visible { 7 } else { 3 });
    }
    assert_eq!(
        early_git, 0,
        "the early snapshot must not discover repos/documents"
    );
    assert!(
        start.len() <= startup_bound,
        "extra startup discovery: {} > {startup_bound}",
        start.len()
    );
    assert!(joins.len() <= 3, "per-worker git fan-out: {}", joins.len());
    assert!(
        commands(&root, "gh.log").is_empty(),
        "GPUI reads must not invoke the PR owner"
    );
}

#[test]
fn folder_inside_a_repo_lists_that_repos_worktrees() {
    use gitterm_core::work::documents::GitDiscovery;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let repo = root.join("repo");
    let folder = repo.join("work/docs");
    std::fs::create_dir_all(&folder).unwrap();
    git(&repo, &["init", "-qb", "main"]);
    git(&repo, &["config", "user.name", "Fixture"]);
    git(&repo, &["config", "user.email", "fixture@example.invalid"]);
    git(&repo, &["commit", "--allow-empty", "-qm", "fixture"]);
    git(&repo, &["worktree", "add", "-qb", "side", "../side"]);

    let rows = super::CatalogDocuments.list_worktrees(&folder).unwrap();
    let paths: Vec<_> = rows.into_iter().map(|row| row.path).collect();
    assert_eq!(paths, [repo.clone(), root.join("side")]);
    assert_eq!(
        super::CatalogDocuments.git_common_dir(&folder).unwrap(),
        repo.join(".git")
    );
    assert!(super::CatalogDocuments.list_worktrees(&root).is_err());
}
