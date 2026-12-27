use super::*;
use gitterm_core::work::{documents::ScanResult, summary::WorktreeInfo};
use std::{fs, future::Future, panic::Location, path::Path};

// FSEvents is process-wide on macOS. Keep fixtures that replace native
// streams out of each other's setup windows.
static NATIVE_WORK_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Clone, Default)]
struct FixtureGit(Vec<WorktreeInfo>);

impl GitDiscovery for FixtureGit {
    fn list_worktrees(&mut self, _: &Path) -> Result<Vec<WorktreeInfo>, String> {
        Ok(self.0.clone())
    }
    fn git_common_dir(&mut self, path: &Path) -> Result<PathBuf, String> {
        Ok(self
            .0
            .first()
            .map_or(path, |row| row.path.as_path())
            .join(".git"))
    }
}

#[track_caller]
fn visible<'a>(
    updates: &'a mut watch::Receiver<Option<Arc<View>>>,
    mut accept: impl FnMut(&ScanResult, Option<&str>) -> bool + 'a,
) -> impl Future<Output = ScanResult> + 'a {
    let caller = Location::caller();
    async move {
        let mut last = None;
        let observed = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let row = updates.borrow_and_update().clone();
                if let Some(row) = row {
                    let result: ScanResult = serde_json::from_slice(&row.json).unwrap();
                    if accept(&result, row.notice.as_deref()) {
                        return result;
                    }
                    last = Some((result, row.notice.clone()));
                }
                updates.changed().await.unwrap();
            }
        })
        .await;
        observed.unwrap_or_else(|_| {
            panic!("{caller}: expected Work documents; last publication: {last:?}")
        })
    }
}

fn request(home: &Path, written: Vec<PathBuf>) -> Inputs {
    Inputs {
        request: Some(ScanRequest {
            docs_dir: home.join("docs"),
            written,
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[tokio::test]
async fn work_documents_visible_owner_only() {
    let _native = NATIVE_WORK_TESTS.lock().await;
    let root = tempfile::tempdir().unwrap();
    let home = root.path().canonicalize().unwrap();
    let outside = home.join("written.md");
    fs::write(&outside, "# First outside").unwrap();
    let feed = Feed::open(
        Some(request(&home, vec![outside.clone()])),
        FixtureGit::default(),
    )
    .unwrap();
    let mut updates = feed.updates();
    visible(&mut updates, |rows, notice| {
        rows.documents.len() == 1 && notice.is_none()
    })
    .await;

    let docs = home.join("docs");
    fs::create_dir(&docs).unwrap();
    let design = docs.join("design.md");
    fs::write(&design, "# First").unwrap();
    visible(&mut updates, |rows, _| {
        rows.documents.iter().any(|d| d.title == "First")
    })
    .await;
    fs::write(&design, "# In-place edit").unwrap();
    visible(&mut updates, |rows, _| {
        rows.documents.iter().any(|d| d.title == "In-place edit")
    })
    .await;
    gitterm_core::atomic_file::write_atomically(&design, b"# Atomic save").unwrap();
    visible(&mut updates, |rows, _| {
        rows.documents.iter().any(|d| d.title == "Atomic save")
    })
    .await;
    fs::remove_file(&design).unwrap();
    visible(&mut updates, |rows, _| rows.documents.len() == 1).await;
    fs::write(&design, "# Recreated").unwrap();
    visible(&mut updates, |rows, _| {
        rows.documents.iter().any(|d| d.title == "Recreated")
    })
    .await;
    fs::rename(&design, docs.join("renamed.md")).unwrap();
    visible(&mut updates, |rows, _| {
        rows.documents.iter().any(|d| d.rel == "docs/renamed.md")
    })
    .await;

    let nested = docs.join("nested");
    fs::create_dir(&nested).unwrap();
    fs::write(nested.join("note.md"), "# New folder").unwrap();
    visible(&mut updates, |rows, _| rows.documents.len() == 3).await;
    fs::remove_dir_all(nested).unwrap();
    visible(&mut updates, |rows, _| rows.documents.len() == 2).await;

    for title in ["Second outside", "Third outside"] {
        gitterm_core::atomic_file::write_atomically(&outside, format!("# {title}").as_bytes())
            .unwrap();
        visible(&mut updates, |rows, _| {
            rows.documents.iter().any(|d| d.title == title)
        })
        .await;
    }
    fs::rename(&outside, home.join("backup.md")).unwrap();
    visible(&mut updates, |rows, _| rows.documents.len() == 1).await;
    fs::write(&outside, "# Recreated after move").unwrap();
    visible(&mut updates, |rows, _| {
        rows.documents
            .iter()
            .any(|d| d.title == "Recreated after move")
    })
    .await;

    let cloned = feed.instrumentation.clone();
    drop(feed);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !cloned.stopped.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(cloned.live_streams.load(Ordering::Acquire), 0);
    assert_eq!(cloned.direct_paths.load(Ordering::Acquire), 0);
}

#[tokio::test]
async fn work_document_roots_share_one_stream_and_keep_changes_during_rebind() {
    let _native = NATIVE_WORK_TESTS.lock().await;
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().unwrap();
    let home = root.path().canonicalize().unwrap();
    let mut worktrees = Vec::new();
    let physical = home.join("shared-docs");
    fs::create_dir(&physical).unwrap();
    fs::write(physical.join("DESIGN.md"), "# Shared roots").unwrap();
    for i in 0..100 {
        let path = home.join(format!("checkout-{i:03}"));
        fs::create_dir_all(path.join(".plans")).unwrap();
        if i < 2 {
            symlink(&physical, path.join("docs")).unwrap();
        } else {
            fs::create_dir(path.join("docs")).unwrap();
        }
        worktrees.push(WorktreeInfo {
            path: path.clone(),
            branch: Some(format!("branch-{i}")),
        });
    }
    fs::create_dir(worktrees[0].path.join(".git")).unwrap();
    let repo = worktrees[0].path.clone();
    let request = |written| Inputs {
        request: Some(ScanRequest {
            docs_dir: home.join("docs"),
            repos: vec![repo.clone()],
            written,
            ..Default::default()
        }),
        ..Default::default()
    };
    let feed = Feed::open(Some(request(Vec::new())), FixtureGit(worktrees)).unwrap();
    let mut updates = feed.updates();
    visible(&mut updates, |rows, _| {
        rows.documents.iter().any(|d| d.title == "Shared roots")
    })
    .await;
    assert_eq!(
        feed.instrumentation.stream_starts.load(Ordering::Acquire),
        1
    );
    assert_eq!(
        feed.instrumentation.physical_roots.load(Ordering::Acquire),
        199
    );
    let second = home.join("docs");
    fs::create_dir(&second).unwrap();
    fs::write(second.join("note.md"), "# New root").unwrap();
    feed.configure(request(Vec::new()));
    fs::write(physical.join("DESIGN.md"), "# Edited during rebind").unwrap();
    visible(&mut updates, |rows, _| {
        rows.documents.iter().any(|d| d.title == "New root")
            && rows
                .documents
                .iter()
                .any(|d| d.title == "Edited during rebind")
    })
    .await;

    let starts = feed.instrumentation.stream_starts.load(Ordering::Acquire);
    feed.test_stream_failure("Synthetic FSEvents error");
    visible(&mut updates, |_, notice| {
        notice == Some("Synthetic FSEvents error")
    })
    .await;
    visible(&mut updates, |rows, notice| {
        !rows.documents.is_empty() && notice.is_none()
    })
    .await;
    assert!(feed.instrumentation.stream_starts.load(Ordering::Acquire) > starts);
}

#[tokio::test]
async fn work_non_markdown_build_noise_does_not_open_documents() {
    let _native = NATIVE_WORK_TESTS.lock().await;
    let root = tempfile::tempdir().unwrap();
    let home = root.path().canonicalize().unwrap();
    let docs = home.join("docs");
    fs::create_dir(&docs).unwrap();
    fs::write(docs.join("notes.md"), "# Notes").unwrap();
    let feed = Feed::open(Some(request(&home, Vec::new())), FixtureGit::default()).unwrap();
    let mut updates = feed.updates();
    visible(&mut updates, |rows, _| rows.documents.len() == 1).await;
    let before = feed.instrumentation.walks.load(Ordering::Acquire);
    let opens = feed.instrumentation.opens.load(Ordering::Acquire);
    let modules = docs.join("node_modules");
    fs::create_dir(&modules).unwrap();
    for n in 0..5_000 {
        fs::write(modules.join(format!("item-{n}.js")), b"fixture").unwrap();
    }
    fs::write(docs.join("ordinary.log"), b"fixture").unwrap();
    // Refresh is the deterministic trailing boundary even on machines
    // where FSEvents delays the earlier directory event.
    feed.refresh();
    tokio::time::timeout(Duration::from_secs(5), async {
        while feed.instrumentation.walks.load(Ordering::Acquire) <= before {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(feed.instrumentation.walks.load(Ordering::Acquire) <= before + 2);
    assert_eq!(feed.instrumentation.opens.load(Ordering::Acquire), opens);
}

#[tokio::test]
async fn worktree_build_writes_do_not_wake_work_projections() {
    use crate::agentd::task_presence::{self, tests::fixture_task};
    use gitterm_core::tasks::{TaskStore, TaskStoreDocument};
    use tokio_stream::StreamExt;
    use tokio_util::sync::CancellationToken;

    let _native = NATIVE_WORK_TESTS.lock().await;

    let fixture = tempfile::tempdir().unwrap();
    let home = fixture.path().canonicalize().unwrap();
    let checkout = home.join("checkout");
    let target = checkout.join("target");
    fs::create_dir_all(&target).unwrap();
    fs::create_dir_all(checkout.join(".plans")).unwrap();
    fs::write(checkout.join(".plans/plan.md"), "# Fixture plan").unwrap();
    let task = fixture_task(0, &home, checkout.clone());
    let store_file = home.join("tasks.json");
    fs::write(
        &store_file,
        serde_json::to_vec(&TaskStoreDocument {
            tasks: vec![task],
            ..Default::default()
        })
        .unwrap(),
    )
    .unwrap();
    let tasks = task_presence::Hub::default();
    tasks.seed(&TaskStore::load(store_file).unwrap());
    let scope = task_presence::Scope::Local {
        dir: home.clone(),
        root: home.clone(),
    };
    let mut presence = tasks
        .watch(scope.clone(), CancellationToken::new())
        .unwrap();
    let _seed = presence.next().await.unwrap().unwrap();

    let feed = Feed::open(
        Some(Inputs {
            request: Some(ScanRequest {
                docs_dir: home.join("docs"),
                repos: vec![checkout.clone()],
                ..Default::default()
            }),
            ..Default::default()
        }),
        FixtureGit::default(),
    )
    .unwrap();
    let mut updates = feed.updates();
    visible(&mut updates, |result, _| {
        result
            .documents
            .iter()
            .any(|row| row.title == "Fixture plan")
    })
    .await;
    assert_eq!(feed.instrumentation.live_streams.load(Ordering::Acquire), 1);
    // Drain delayed FSEvents from setup before counting effects of the build.
    tokio::time::sleep(Duration::from_secs(15)).await;
    let walks = feed.instrumentation.walks.load(Ordering::Acquire);
    let initial = tasks.test_probes(&scope).unwrap();
    for index in 0..3_000 {
        fs::write(target.join(format!("build-{index}")), b"fixture").unwrap();
    }

    // Both native feeds stay leased. A direct-child boundary event is allowed
    // to check the task, and the build is outside every document root.
    assert!(
        tokio::time::timeout(Duration::from_secs(2), presence.next())
            .await
            .is_err()
    );
    assert!(tasks.test_probes(&scope).unwrap() <= initial + 1);
    assert_eq!(feed.instrumentation.walks.load(Ordering::Acquire), walks);
    assert!(!updates.has_changed().unwrap());
}

#[tokio::test]
async fn work_documents_authored_under_repo_docs_need_no_file_descriptor() {
    let _native = NATIVE_WORK_TESTS.lock().await;
    let root = tempfile::tempdir().unwrap();
    let home = root.path().canonicalize().unwrap();
    let repo = home.join("repo");
    let docs = repo.join("docs");
    fs::create_dir_all(&docs).unwrap();
    let file = docs.join("written.md");
    fs::write(&file, "# Written in repo docs").unwrap();
    let feed = Feed::open(
        Some(Inputs {
            request: Some(ScanRequest {
                docs_dir: home.join("docs"),
                repos: vec![repo],
                written: vec![file.clone()],
                ..Default::default()
            }),
            ..Default::default()
        }),
        FixtureGit::default(),
    )
    .unwrap();
    let mut updates = feed.updates();
    visible(&mut updates, |rows, _| {
        rows.documents
            .iter()
            .any(|row| row.title == "Written in repo docs")
    })
    .await;
    assert_eq!(feed.instrumentation.direct_paths.load(Ordering::Acquire), 2);
    fs::write(&file, "# Edited authored file").unwrap();
    visible(&mut updates, |rows, _| {
        rows.documents
            .iter()
            .any(|row| row.title == "Edited authored file")
    })
    .await;
    fs::remove_file(file).unwrap();
    visible(&mut updates, |rows, _| rows.documents.is_empty()).await;
}

#[tokio::test]
async fn work_documents_read_a_repos_worktrees_with_the_real_git() {
    let _native = NATIVE_WORK_TESTS.lock().await;
    let root = tempfile::tempdir().unwrap();
    let home = root.path().canonicalize().unwrap();
    let repo = home.join("repo");
    let linked = home.join("linked");
    fs::create_dir_all(repo.join("docs")).unwrap();
    fs::write(repo.join("docs/plan.md"), "# Repo plan").unwrap();
    let git = |args: &[&str]| {
        let output = gitterm_core::git_status::git_command()
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "first"]);
    git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "side",
        linked.to_str().unwrap(),
    ]);
    fs::create_dir(linked.join(".plans")).unwrap();
    fs::write(linked.join(".plans/side.md"), "# Side plan").unwrap();

    let mut inputs = request(&home, Vec::new());
    inputs.request.as_mut().unwrap().repos = vec![repo];
    let feed = Feed::open(
        Some(inputs),
        super::super::RepoGit(tokio::runtime::Handle::current()),
    )
    .unwrap();
    let mut updates = feed.updates();
    visible(&mut updates, |rows, _| {
        ["Repo plan", "Side plan"]
            .iter()
            .all(|title| rows.documents.iter().any(|d| d.title == *title))
    })
    .await;
}
