use super::*;
use crate::agentd::{
    protocol::v6::git_term_agent_server::GitTermAgent,
    server::GitTermAgentService,
    stage4::{
        floor::{SessionStores, Stage4Floor, QUIT_OLDER_WORK},
        host::{DesktopSource, GpuiRoot, Stage4Host},
        receipt::{self, HandoffReceipt, ReceiptState},
    },
    state_handoff,
    workspace_catalog::{initialize, Activation, CatalogWriter},
};
use gitterm_core::{
    remote::catalog::{ChangedRow, Mutation, OwnerWorkspaceEdit},
    stage4::{self, HANDOFF_WORK},
    work_notes::{POLL_INTERVAL, PUSH_RETRY, QUIET_PERIOD},
};
use serde_json::{json, Map};
use std::{fs, os::unix::fs::PermissionsExt, process::Command, sync::atomic::Ordering};

struct Fixture {
    dir: tempfile::TempDir,
    source: DesktopSource,
    agent: PathBuf,
    host: Arc<Stage4Host>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let source_root = root.join("desktop");
        let agent = root.join("agent");
        let gpui = root.join("gpui");
        for path in [&source_root, &agent, &gpui] {
            fs::create_dir(path).unwrap();
        }
        fs::write(
            source_root.join("settings.json"),
            br#"{"work_notes":{"auto_commit":true}}"#,
        )
        .unwrap();
        let source = DesktopSource {
            identity: state_handoff::source_identity(&source_root).unwrap(),
            root: source_root,
        };
        let host = Stage4Host::open(&agent, Arc::new(Stage4Floor::load(&agent))).unwrap();
        host.activate_d(&source, &[]).unwrap();
        host.activate_p(
            &source,
            Some(&GpuiRoot {
                path: gpui,
                is_default: true,
                confirmed: false,
            }),
            &Map::new(),
            &|_, _| Ok(Default::default()),
        )
        .unwrap();
        let drain = host
            .drain_n(&source, Duration::from_secs(1), |_| Ok(false))
            .unwrap();
        host.activate_n(&source, &Map::new(), drain).unwrap();
        Self {
            dir,
            source,
            agent,
            host,
        }
    }

    fn work(
        &self,
        root: Option<PathBuf>,
        file: IssueTitlesFile,
        binary: Option<PathBuf>,
    ) -> Arc<WorkJobs> {
        let work = WorkJobs::start(
            IssueTitlesFile::path_in(&self.agent),
            file,
            self.host.host_settings().unwrap(),
            NotesConfig {
                allow_writes: root.is_some(),
                root,
            },
            move || binary.clone(),
        )
        .unwrap();
        self.host.install_test_work(work.clone());
        work
    }

    fn fake_linear(&self) -> PathBuf {
        let binary = self.dir.path().join("linear");
        fs::write(&binary, r#"#!/bin/sh
dir="${0%/*}"
if [ "$1" = auth ]; then
    printf 'auth\n' >> "$dir/linear-calls"
    printf 'WORKSPACE TOKEN\nfixture token\n'
else
    printf '%s\n' "$4" >> "$dir/linear-calls"
    if [ -f "$dir/offline" ]; then
        printf 'fixture credentials unavailable\n' >&2
        exit 1
    fi
    printf '{"data":{"issue":{"identifier":"%s","title":"Fixture title","url":"https://linear.app/fixture/issue/%s","state":{"name":"In Progress","type":"started"}}}}\n' "${4#id=}" "${4#id=}"
fi
"#).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        binary
    }

    fn calls(&self) -> String {
        fs::read_to_string(self.dir.path().join("linear-calls")).unwrap_or_default()
    }
}

fn keys(values: &[&str]) -> Keys {
    values.iter().map(|value| (*value).into()).collect()
}

async fn settle_until(condition: impl Fn() -> bool) {
    // A blocking turn keeps Tokio's automatic paused-time advance from
    // jumping over CLI or git subprocess output.
    for _ in 0..500 {
        if condition() {
            return;
        }
        tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(10)))
            .await
            .unwrap();
    }
    panic!("Work job did not reach the expected state");
}

fn git(path: &Path, args: &[&str]) -> String {
    let output = Command::new("/usr/bin/git")
        .args(args)
        .current_dir(path)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().into()
}

fn git_config(path: &Path) {
    for (key, value) in [
        ("user.name", "Fixture"),
        ("user.email", "work@example.test"),
        ("commit.gpgsign", "false"),
        ("core.hooksPath", "/dev/null"),
    ] {
        git(path, &["config", key, value]);
    }
}

fn notes_fixture(root: &Path) -> (PathBuf, PathBuf) {
    let remote = root.join("notes.git");
    let work = root.join("Work");
    git(root, &["init", "-q", "--bare", "-b", "main", "notes.git"]);
    git(root, &["clone", "-q", remote.to_str().unwrap(), "Work"]);
    git_config(&work);
    fs::create_dir(work.join("project")).unwrap();
    fs::write(work.join("project/note.md"), "base\n").unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "-qm", "seed"]);
    git(&work, &["push", "-qu", "origin", "HEAD"]);
    (remote, work)
}

fn head(repo: &Path) -> String {
    git(repo, &["rev-parse", "HEAD"])
}

#[tokio::test(start_paused = true)]
async fn notes_headless() {
    let f = Fixture::new();
    let (remote, root) = notes_fixture(f.dir.path());
    let before = head(&remote);
    fs::write(root.join("project/note.md"), "headless\n").unwrap();
    let work = f.work(Some(root.clone()), Default::default(), None);
    settle_until(|| work.state().notes.enabled).await;
    // The fixture does not open a Work stream. Drive the real notes cadence.
    for _ in 0..QUIET_PERIOD.as_secs() / POLL_INTERVAL.as_secs() + 2 {
        tokio::time::advance(POLL_INTERVAL).await;
        tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(60)))
            .await
            .unwrap();
    }
    settle_until(|| head(&remote) != before).await;
    assert_eq!(git(&remote, &["show", "HEAD:project/note.md"]), "headless");
    assert_eq!(head(&root), head(&remote));
    work.shutdown().await;
}

#[tokio::test]
async fn park_commits() {
    let f = Fixture::new();
    let (remote, root) = notes_fixture(f.dir.path());
    let before = head(&remote);
    fs::write(root.join("project/note.md"), "parked\n").unwrap();
    let work = f.work(Some(root.clone()), Default::default(), None);
    let row = json!({
        "workspace_uid":"project", "name":"Fixture", "abbrev":"FX",
        "dir":root.join("project"), "color":"blue", "tabs":[]
    });
    initialize(
        &f.agent,
        Activation {
            source: f.source.root.clone(),
            source_identity: f.source.identity,
            backup: None,
            source_file: None,
            replaces: None,
        },
        json!({"workspaces":[row],"active_workspace":0})
            .as_object()
            .unwrap()
            .clone(),
    )
    .unwrap();
    let writer = CatalogWriter::start(f.agent.clone()).await.unwrap();
    writer.install_work_host(&f.host);
    let mut parked = row;
    parked["active"] = false.into();
    parked["parked"] = json!({"note":"fixture","parked_at":"2026-12-17T00:00:00Z"});
    let operation = Mutation::CommitOwnerEdit(OwnerWorkspaceEdit {
        opened_folder: None,
        work_park_claim: Some("project".into()),
        claims_new_chats: None,
        workspaces: vec![ChangedRow {
            workspace_uid: "project".into(),
            row: parked,
        }],
        closed: vec![],
        order: None,
        active_workspace: None,
        repos: None,
        collapsed_repo_groups: None,
    });
    writer
        .mutate(None, "local-owner".into(), "park".into(), 1, operation)
        .await
        .unwrap();
    settle_until(|| head(&remote) != before).await;
    assert_eq!(git(&remote, &["show", "HEAD:project/note.md"]), "parked");
    assert_eq!(
        writer.snapshot().unwrap().document["workspaces"][0]["active"],
        false
    );
    work.shutdown().await;
}

#[tokio::test]
async fn notes_conflict_kept() {
    let f = Fixture::new();
    let (remote, root) = notes_fixture(f.dir.path());
    git(
        f.dir.path(),
        &["clone", "-q", remote.to_str().unwrap(), "other"],
    );
    let other = f.dir.path().join("other");
    git_config(&other);
    fs::write(other.join("project/note.md"), "from other\n").unwrap();
    git(&other, &["commit", "-qam", "other"]);
    git(&other, &["push", "origin", "HEAD"]);
    let remote_commit = head(&remote);
    fs::write(root.join("project/note.md"), "local notes\n").unwrap();
    let work = f.work(Some(root.clone()), Default::default(), None);
    work.park(&root.join("project"));
    settle_until(|| work.state().notes.text.contains("conflict")).await;
    assert_eq!(
        work.state().notes.text,
        "notes not pushed: notes conflict with another machine; resolve in ~/Work"
    );
    assert_eq!(head(&remote), remote_commit);
    assert_ne!(head(&root), remote_commit);
    assert_eq!(git(&root, &["show", "HEAD:project/note.md"]), "local notes");
    work.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn notes_env_failure_status() {
    let f = Fixture::new();
    let (remote, root) = notes_fixture(f.dir.path());
    let before = head(&remote);
    let helper = f.dir.path().join("blocked-receive-pack");
    fs::write(
        &helper,
        "#!/bin/sh\nprintf 'fatal: fixture credentials unavailable\\n' >&2\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
    git(
        &root,
        &[
            "config",
            "remote.origin.receivepack",
            helper.to_str().unwrap(),
        ],
    );
    fs::write(root.join("project/note.md"), "saved locally\n").unwrap();
    let work = f.work(Some(root.clone()), Default::default(), None);
    work.park(&root.join("project"));
    settle_until(|| work.state().notes.text.starts_with("notes not pushed")).await;
    assert_eq!(
        work.state().notes.text,
        "notes not pushed: Could not read from remote repository."
    );
    assert_ne!(head(&root), before);
    git(&root, &["config", "--unset", "remote.origin.receivepack"]);
    tokio::time::advance(PUSH_RETRY - Duration::from_secs(1)).await;
    tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(100)))
        .await
        .unwrap();
    assert_eq!(head(&remote), before);
    tokio::time::advance(Duration::from_secs(1)).await;
    settle_until(|| head(&remote) == head(&root) && work.state().notes.text.is_empty()).await;
    work.shutdown().await;
}

#[tokio::test]
async fn shutdown_drains_an_in_flight_notes_push() {
    let f = Fixture::new();
    let (remote, root) = notes_fixture(f.dir.path());
    let hook = remote.join("hooks/pre-receive");
    fs::write(
        &hook,
        r#"#!/bin/sh
dir="${0%/*}/.."
: > "$dir/push-in-progress"
i=0
while [ ! -f "$dir/release-push" ] && [ "$i" -lt 1000 ]; do
    /bin/sleep 0.01
    i=$((i + 1))
done
test -f "$dir/release-push"
"#,
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(root.join("project/note.md"), "drained\n").unwrap();
    let work = f.work(Some(root.clone()), Default::default(), None);
    work.park(&root.join("project"));
    settle_until(|| remote.join("push-in-progress").is_file()).await;
    let draining = work.clone();
    let shutdown = tokio::spawn(async move { draining.shutdown().await });
    work.stopping.cancelled().await;
    assert!(!shutdown.is_finished());
    fs::write(remote.join("release-push"), "").unwrap();
    shutdown.await.unwrap();
    assert_eq!(git(&remote, &["show", "HEAD:project/note.md"]), "drained");
}

#[tokio::test]
async fn issue_dedupe_across_clients() {
    let f = Fixture::new();
    let work = f.work(None, Default::default(), Some(f.fake_linear()));
    let _a = work.watch("a".into(), keys(&["TRU-1", "TRU-2"]));
    let _b = work.watch("b".into(), keys(&["TRU-2", "TRU-3"]));
    settle_until(|| work.state().issues.entries.len() == 3).await;
    work.shutdown().await;
    assert_eq!(f.calls(), "auth\nid=TRU-1\nid=TRU-2\nid=TRU-3\n");
}

#[tokio::test]
async fn issue_fanout_scoped() {
    let f = Fixture::new();
    let work = f.work(None, Default::default(), Some(f.fake_linear()));
    let a = work.watch("a".into(), keys(&["TRU-1"]));
    let b = work.watch("b".into(), keys(&["TRU-2"]));
    let c = work.watch("c".into(), Keys::new());
    settle_until(|| work.state().issues.entries.len() == 2).await;
    let rows = |id: &str| {
        work.state().watchers[id]
            .events
            .iter()
            .filter_map(|event| match event {
                Event::Issue(issue) => Some(issue.key.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(rows(&a.id), ["TRU-1"]);
    assert_eq!(rows(&b.id), ["TRU-2"]);
    assert!(rows(&c.id).is_empty());
    assert_eq!(
        work.set_interest(&a.id, "b", Keys::new())
            .unwrap_err()
            .code(),
        tonic::Code::NotFound
    );
    work.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn issue_failure_backoff() {
    let f = Fixture::new();
    let offline = f.dir.path().join("offline");
    fs::write(&offline, "").unwrap();
    let work = f.work(None, Default::default(), Some(f.fake_linear()));
    let _watch = work.watch("device".into(), keys(&["TRU-1"]));
    settle_until(|| work.state().issue_error.contains("credentials unavailable")).await;
    assert_eq!(f.calls().matches("id=TRU-1").count(), 1);
    fs::remove_file(offline).unwrap();
    tokio::time::advance(BACKOFF - Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    assert_eq!(f.calls().matches("id=TRU-1").count(), 1);
    tokio::time::advance(Duration::from_secs(1)).await;
    settle_until(|| work.state().issues.entries.contains_key("TRU-1")).await;
    assert_eq!(f.calls().matches("id=TRU-1").count(), 2);
    work.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn set_interest_bounded() {
    let f = Fixture::new();
    let work = f.work(None, Default::default(), None);
    let watch = work.watch("device".into(), Keys::new());
    let mut replies = Vec::new();
    for i in 0..100 {
        replies.push(
            work.set_interest(&watch.id, "device", keys(&[&format!("TRU-{i}")]))
                .unwrap(),
        );
        tokio::time::advance(Duration::from_millis(10)).await;
    }
    tokio::task::yield_now().await;
    let applied = replies
        .iter_mut()
        .filter_map(|reply| reply.try_recv().ok())
        .filter(|applied| *applied)
        .count();
    assert!((1..=4).contains(&applied), "applied {applied} sets");
    tokio::time::advance(DEBOUNCE + Duration::from_millis(2)).await;
    // The clock may advance before the timer task gets its turn.
    settle_until(|| work.state().watchers[&watch.id].keys.contains("TRU-99")).await;
    assert_eq!(
        interest((0..513).map(|i| format!("TRU-{i}")).collect())
            .unwrap_err()
            .code(),
        tonic::Code::ResourceExhausted
    );
    work.shutdown().await;
}

fn fresh_fixture() -> IssueTitlesFile {
    let stamp = chrono::Utc::now().to_rfc3339();
    IssueTitlesFile {
        prefixes: BTreeMap::from([("TRU".into(), "fixture".into())]),
        issues: (0..431)
            .map(|i| {
                (
                    format!("TRU-{i}"),
                    CachedIssue {
                        title: Some(format!("Issue {i}")),
                        workspace: Some("fixture".into()),
                        state: Some("Done".into()),
                        url: Some(format!("https://linear.app/fixture/issue/TRU-{i}")),
                        state_type: Some("completed".into()),
                        first_seen_done_at: Some(stamp.clone()),
                        assignee: Some("Example".into()),
                        fetched_at: stamp.clone(),
                        not_found: false,
                    },
                )
            })
            .collect(),
    }
}

#[tokio::test]
async fn import_k_round_trip() {
    let f = Fixture::new();
    let file = fresh_fixture();
    let source = IssueTitlesFile::path_in(&f.source.root);
    file.save(&source).unwrap();
    let original = fs::read(&source).unwrap();
    let receipt = f.host.activate_k(&f.source, Duration::ZERO).unwrap();
    assert_eq!(receipt.state, ReceiptState::Active);
    let path = IssueTitlesFile::path_in(&f.agent);
    assert_eq!(fs::read(&path).unwrap(), original);
    assert_eq!(IssueTitlesFile::load(&path), file);
    f.host.work().unwrap().shutdown().await;

    // The next active issue writer reads these same 431 rows, then
    // persists all of a 20-key Linear round in one replacement.
    let work = f.work(None, IssueTitlesFile::load(&path), Some(f.fake_linear()));
    let _watch = work.watch(
        "device".into(),
        (431..451).map(|i| format!("TRU-{i}")).collect(),
    );
    settle_until(|| IssueTitlesFile::load(&path).issues.len() == 451).await;
    work.shutdown().await;
    assert_eq!(work.saves.load(Ordering::Relaxed), 1);
    assert_eq!(fs::read(source).unwrap(), original);
    let saved = IssueTitlesFile::load(&path);
    for (key, issue) in file.issues {
        assert_eq!(saved.issues[&key], issue);
    }
    assert_eq!(saved.prefixes, file.prefixes);
}

#[tokio::test(start_paused = true)]
async fn idle_no_cli() {
    let f = Fixture::new();
    let file = fresh_fixture();
    let work = f.work(None, file.clone(), Some(f.fake_linear()));
    let _watch = work.watch("device".into(), file.issues.keys().cloned().collect());
    for _ in 0..5 {
        tokio::task::yield_now().await;
    }
    let wakes = work.issue_wakes.load(Ordering::Relaxed);
    for _ in 0..10 {
        tokio::time::advance(Duration::from_secs(60)).await;
        tokio::task::yield_now().await;
    }
    assert_eq!(work.issue_wakes.load(Ordering::Relaxed), wakes);
    assert_eq!(f.calls(), "");
    assert_eq!(work.saves.load(Ordering::Relaxed), 0);
    work.shutdown().await;
}

fn old_headers() -> tonic::metadata::MetadataMap {
    let mut headers = tonic::metadata::MetadataMap::new();
    headers.insert(stage4::STORES_HEADER, "d,p,n".parse().unwrap());
    headers
}

#[tokio::test]
async fn k_waits_for_old_sessions() {
    let f = Fixture::new();
    let old = Arc::<SessionStores>::default();
    f.host.floor().admit(&old_headers(), Some(&old)).unwrap();
    let wait = Duration::from_millis(80);
    let start = std::time::Instant::now();
    let refused = f.host.activate_k(&f.source, wait).unwrap_err();
    assert!(start.elapsed() >= wait);
    assert_eq!(refused.to_string(), QUIT_OLDER_WORK);
    assert!(f.host.work().is_none());
    assert!(!f.host.floor().is_active(HANDOFF_WORK));
    let receipt: HandoffReceipt =
        state_handoff::read_optional(&receipt::receipt_path(&f.agent, "k"))
            .unwrap()
            .unwrap();
    assert_eq!(receipt.state, ReceiptState::Staged);
    drop(old);
    assert_eq!(
        f.host.activate_k(&f.source, wait).unwrap().state,
        ReceiptState::Active
    );
    f.host.work().unwrap().shutdown().await;
}

#[tokio::test]
async fn old_writers_fenced_k() {
    let f = Fixture::new();
    let (_, root) = notes_fixture(f.dir.path());
    let before = head(&root);
    let note = root.join("project/note.md");
    fs::write(&note, "uncommitted").unwrap();
    let cache_path = IssueTitlesFile::path_in(&f.source.root);
    fresh_fixture().save(&cache_path).unwrap();
    let cache = fs::read(&cache_path).unwrap();
    f.host.activate_k(&f.source, Duration::ZERO).unwrap();
    let service =
        GitTermAgentService::new("fixture".into()).with_stage4_floor(Stage4Floor::load(&f.agent));
    let refused = service
        .handshake(super::super::tests::handshake(true, Some("d,p,n")))
        .await;
    assert_eq!(refused.unwrap_err().code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        stage4::launcher_check(&f.agent, &["d", "p", "n"]),
        stage4::LauncherFloor::UpdateApp {
            missing: vec!["k".into()]
        }
    );
    assert_eq!(
        stage4::launcher_check(&f.agent, stage4::CLIENT_STORES),
        stage4::LauncherFloor::Mount
    );
    assert_eq!(head(&root), before);
    assert_eq!(fs::read_to_string(&note).unwrap(), "uncommitted");
    assert_eq!(fs::read(&cache_path).unwrap(), cache);
    assert_eq!(fs::read(IssueTitlesFile::path_in(&f.agent)).unwrap(), cache);
    f.host.work().unwrap().shutdown().await;
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn k_resumes_after_a_restart_changed_the_device_number() {
    let f = Fixture::new();
    let mut receipt = f.host.activate_k(&f.source, Duration::ZERO).unwrap();
    f.host.work().unwrap().shutdown().await;
    let path = receipt::receipt_path(&f.agent, HANDOFF_WORK);
    let (device, inode) = f.source.identity.unwrap();
    for (saved, resumes) in [
        ((device + 2, inode), true),
        ((device + 2, inode + 1), false),
    ] {
        receipt.source_identity = Some(saved);
        fs::write(&path, serde_json::to_vec(&receipt).unwrap()).unwrap();
        let resumed = f.host.activate_k(&f.source, Duration::ZERO);
        assert_eq!(resumed.is_ok(), resumes, "{resumed:?}");
    }
}
