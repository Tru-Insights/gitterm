use super::super::READ_FILE_DEFAULT_MAX_BYTES;
use super::*;
use crate::agentd::{
    protocol::v6::{
        git_term_agent_client::GitTermAgentClient, git_term_agent_server::GitTermAgent,
        HandshakeRequest, ListDocumentsRequest,
    },
    server::{
        serve_bound,
        tests::{catalog_capable, workspace_test_service},
    },
};
use futures_util::StreamExt;
use serde_json::json;
use std::{
    fs,
    os::unix::fs::symlink,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, SystemTime},
};
use tonic::{Code, Request};

const WORKSPACE: &str = "fixture-workspace";
const SHARED: &str = "fixture-shared";
const OWNER: &str = "fixture-owner";

struct Fixture {
    _temp: tempfile::TempDir,
    workspace: PathBuf,
    repo: PathBuf,
    outside: PathBuf,
    source: PathBuf,
    home: PathBuf,
    service: GitTermAgentService,
}

impl Fixture {
    async fn new() -> Self {
        Self::with_root(None).await
    }

    async fn with_root(root: Option<&Path>) -> Self {
        let temp = root
            .map_or_else(tempfile::tempdir, tempfile::tempdir_in)
            .unwrap();
        let workspace = temp.path().join("Workspace");
        let repo = temp.path().join("repo");
        let shared = temp.path().join("shared");
        let outside = temp.path().join("outside");
        let source = temp.path().join("source");
        let home = temp.path().join("home");
        for dir in [&workspace, &repo, &shared, &outside, &source, &home] {
            fs::create_dir(dir).unwrap();
        }
        let requested = if root.is_none() {
            workspace.with_file_name("wORKSPACE")
        } else {
            workspace.clone()
        };
        assert!(
            requested.is_dir(),
            "fixture requires a case-insensitive volume"
        );
        fs::write(
            source.join("workspaces.json"),
            json!({
                "active_workspace": 0,
                "workspaces": [
                    {"workspace_uid": WORKSPACE, "name": "Fixture", "abbrev": "FX", "color": "blue", "dir": requested, "repos": [repo, shared], "tabs": []},
                    {"workspace_uid": "other-fixture", "name": "Other", "abbrev": "OT", "color": "blue", "dir": outside, "repos": [], "tabs": []},
                    {"workspace_uid": "same-name-fixture", "name": "Fixture", "abbrev": "SF", "color": "blue", "dir": shared, "repos": [], "tabs": []},
                ]
            }).to_string(),
        ).unwrap();
        let service = GitTermAgentService::new("fixture".into())
            .with_workspace_config_root(source.clone())
            .with_local_host(&source, OWNER.into())
            .unwrap();
        let mut service = workspace_test_service(service, &source).await;
        service.transcript_fixture_home = Some(home.clone());
        Self {
            _temp: temp,
            workspace,
            repo,
            outside,
            source,
            home,
            service,
        }
    }

    fn read(root_id: impl Into<String>, path: &str) -> ReadFileRequest {
        ReadFileRequest {
            workspace_uid: WORKSPACE.into(),
            root_id: root_id.into(),
            relative_path: path.into(),
            ..Default::default()
        }
    }

    fn list(root_id: &str, path: &str) -> ListDirRequest {
        ListDirRequest {
            workspace_uid: WORKSPACE.into(),
            root_id: root_id.into(),
            relative_path: path.into(),
            ..Default::default()
        }
    }

    async fn chunks(&self, request: Request<ReadFileRequest>) -> Result<Vec<ReadFileChunk>> {
        let response = self.service.read_file(request).await?;
        response
            .into_inner()
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect()
    }

    async fn read_bytes(&self, root_id: impl Into<String>, name: &str) -> Vec<u8> {
        bytes(
            self.chunks(stage8(Self::read(root_id, name)))
                .await
                .unwrap(),
        )
    }

    async fn seed_checkout(&mut self, id: &str, name: &str, directory: PathBuf, checkout: PathBuf) {
        use gitterm_core::tasks::*;
        if self.service.task_host().is_none() {
            let agent = self._temp.path().join("agent");
            fs::create_dir(&agent).unwrap();
            self.service.try_task_host(&agent).unwrap();
        }
        let task_host = self.service.task_host().unwrap();
        task_host
            .update_test_task_store(|store| {
                let mut task = TaskRecord::new_draft(
                    NewTaskRecord {
                        task_id: id.into(),
                        title: "Fixture".into(),
                        objective: "Fixture".into(),
                        workspace: WorkspaceIdentity {
                            name: name.into(),
                            location: WorkspaceLocationIdentity::Local { directory },
                        },
                        repository: RepositoryIdentity {
                            common_dir: self.repo.join(".git"),
                            remote_url: None,
                        },
                        issue: None,
                        base: GitBase {
                            reference: "main".into(),
                            commit: "fixture".into(),
                        },
                        branch: "fixture".into(),
                        executor: ExecutorTarget::Local,
                        harness: None,
                        stopping_boundary: StoppingBoundary::ImplementUntilTestsPass,
                    },
                    "2026-12-26T00:00:00Z",
                );
                task.worktree = TaskWorktree {
                    state: TaskWorktreeState::Ready,
                    path: Some(checkout),
                };
                store.insert(task).unwrap();
            })
            .await;
    }
}

fn bytes(chunks: Vec<ReadFileChunk>) -> Vec<u8> {
    chunks.into_iter().flat_map(|chunk| chunk.data).collect()
}

fn stage8<T>(message: T) -> Request<T> {
    let mut request = Request::new(message);
    request.metadata_mut().insert(
        gitterm_core::remote::metadata::STAGE8_CAPABILITY,
        "v1".parse().unwrap(),
    );
    request
}

fn legacy_read(root: &Path, path: &Path) -> ReadFileRequest {
    ReadFileRequest {
        workspace_id: "fixture-legacy".into(),
        root: root.to_string_lossy().into_owned(),
        path: path.to_string_lossy().into_owned(),
        ..Default::default()
    }
}

fn legacy_list(root: &Path, path: &Path) -> ListDirRequest {
    ListDirRequest {
        workspace_id: "fixture-legacy".into(),
        root: root.to_string_lossy().into_owned(),
        current_dir: path.to_string_lossy().into_owned(),
        ..Default::default()
    }
}

#[tokio::test]
async fn grant_set_reads() {
    let mut fixture = Fixture::new().await;
    let checkout = fixture.source.join("checkout");
    let other_checkout = fixture.source.join("other-checkout");
    let ambiguous = fixture.source.join("ambiguous-checkout");
    let (plans, docs) = document_roots(&fixture.workspace);
    let git = git2::Repository::init(&fixture.repo).unwrap();
    let signature = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
    let tree = git
        .find_tree(git.index().unwrap().write_tree().unwrap())
        .unwrap();
    git.commit(Some("HEAD"), &signature, &signature, "Fixture", &tree, &[])
        .unwrap();
    git.worktree("fixture-task", &checkout, None).unwrap();
    git.worktree("other-task", &other_checkout, None).unwrap();
    git.worktree("ambiguous-task", &ambiguous, None).unwrap();
    for dir in [&plans, &docs] {
        fs::create_dir(dir).unwrap();
    }
    for path in [
        fixture.workspace.join("note.md"),
        fixture.repo.join("note.md"),
        checkout.join("note.md"),
        other_checkout.join("note.md"),
        ambiguous.join("note.md"),
        plans.join("note.md"),
        docs.join("note.md"),
        gitterm_core::guidelines::guidelines_path(&fixture.source),
        fixture.outside.join("outside.md"),
    ] {
        fs::write(path, b"# Fixture").unwrap();
    }
    fixture
        .seed_checkout("fixture-task", "Fixture", fixture.repo.clone(), checkout)
        .await;
    fixture
        .seed_checkout(
            "other-task",
            "Other",
            fixture.outside.clone(),
            other_checkout,
        )
        .await;
    fixture
        .seed_checkout(
            "ambiguous-task",
            "Fixture",
            fixture._temp.path().join("shared"),
            ambiguous,
        )
        .await;

    for root in [
        "workspace".to_owned(),
        format!("repo:{}", fixture.repo.display()),
        "task:fixture-task".into(),
        "plans".into(),
        "docs".into(),
    ] {
        assert_eq!(fixture.read_bytes(&root, "note.md").await, b"# Fixture");
    }
    let guidelines = gitterm_core::guidelines::guidelines_path(&fixture.source);
    assert_eq!(
        fixture
            .read_bytes(
                "guidelines",
                guidelines.file_name().unwrap().to_str().unwrap()
            )
            .await,
        b"# Fixture"
    );
    let home = fixture.home.join(".claude");
    fs::create_dir_all(home.join("commands")).unwrap();
    fs::write(home.join("commands/fixture.md"), "# Skill").unwrap();
    fs::write(
        home.join("settings.json"),
        r#"{"enabledPlugins":{"fixture":true},"hooks":{"fixture":[]},"model":"fixture"}"#,
    )
    .unwrap();
    fs::write(home.join(".mcp.json"), r#"{"mcpServers":{"fixture":{}}}"#).unwrap();
    fs::write(home.join("unlisted.md"), "private").unwrap();
    for name in ["commands/fixture.md", "settings.json", ".mcp.json"] {
        let path = home.join(name);
        let grant = format!("provider:{}", path.display());
        assert_eq!(
            fixture
                .read_bytes(&grant, path.file_name().unwrap().to_str().unwrap())
                .await,
            fs::read(&path).unwrap()
        );
        assert_eq!(
            fixture
                .service
                .list_dir(stage8(Fixture::list(&grant, "")))
                .await
                .unwrap_err()
                .code(),
            Code::PermissionDenied
        );
    }
    symlink(
        fixture.outside.join("outside.md"),
        fixture.workspace.join("escaped.md"),
    )
    .unwrap();
    symlink(
        fixture.workspace.join("note.md"),
        fixture.workspace.join("internal.md"),
    )
    .unwrap();
    assert_eq!(
        fixture.read_bytes("workspace", "internal.md").await,
        b"# Fixture"
    );
    for (grant, path, code) in [
        (
            format!("provider:{}", home.join("unlisted.md").display()),
            "unlisted.md",
            Code::PermissionDenied,
        ),
        (
            format!("repo:{}", fixture.outside.display()),
            "outside.md",
            Code::PermissionDenied,
        ),
        (
            "workspace".into(),
            "../outside/outside.md",
            Code::InvalidArgument,
        ),
        ("workspace".into(), "escaped.md", Code::PermissionDenied),
        ("task:other-task".into(), "note.md", Code::PermissionDenied),
        (
            "task:ambiguous-task".into(),
            "note.md",
            Code::PermissionDenied,
        ),
        ("workspace".into(), "/note.md", Code::InvalidArgument),
        ("workspace".into(), "dir//note.md", Code::InvalidArgument),
    ] {
        assert_eq!(
            fixture
                .chunks(stage8(Fixture::read(grant, path)))
                .await
                .unwrap_err()
                .code(),
            code,
            "{path}"
        );
    }
    let mut foreign = Fixture::read("workspace", "note.md");
    foreign.workspace_uid = "foreign-fixture-host-workspace".into();
    assert_eq!(
        fixture.chunks(stage8(foreign)).await.unwrap_err().code(),
        Code::PermissionDenied
    );

    let documents = fixture
        .service
        .list_documents(stage8(ListDocumentsRequest {
            workspace_uid: WORKSPACE.into(),
        }))
        .await
        .unwrap()
        .into_inner();
    for section in [documents.plans, documents.docs] {
        assert_eq!(
            section,
            [ContentDocument {
                name: "note.md".into(),
                title: "Fixture".into()
            }]
        );
    }
    let service = fixture.service.clone();
    tokio::task::spawn_blocking(move || {
        let mut renamed = service.content_workspace(WORKSPACE).unwrap();
        renamed.name = "Renamed fixture".into();
        assert_eq!(
            service
                .content_directory_grant(&renamed, "task:fixture-task")
                .err()
                .unwrap()
                .code(),
            Code::PermissionDenied
        );
    })
    .await
    .unwrap();
    let task_host = fixture.service.task_host().unwrap();
    task_host
        .update_test_task_store(|store| {
            let mut task = store.get("fixture-task").unwrap().clone();
            task.workspace_uid = Some(WORKSPACE.into());
            store.replace(task).unwrap();
        })
        .await;
    let service = fixture.service.clone();
    let mut renamed = service.content_workspace(WORKSPACE).unwrap();
    renamed.name = "Renamed fixture".into();
    tokio::task::spawn_blocking(move || {
        let grant = service
            .content_directory_grant(&renamed, "task:fixture-task")
            .unwrap();
        assert!(grant.path.ends_with("checkout"));
        let mut duplicate = renamed;
        duplicate.workspace_uid = Some("different-workspace".into());
        duplicate.name = "Fixture".into();
        assert_eq!(
            service
                .content_directory_grant(&duplicate, "task:fixture-task")
                .err()
                .unwrap()
                .code(),
            Code::PermissionDenied
        );
    })
    .await
    .unwrap();
    fixture
        .service
        .task_host()
        .unwrap()
        .shutdown()
        .await
        .unwrap();
}

#[tokio::test]
async fn home_provider_and_guidelines_symlinks_grant_only_the_listed_file() {
    let fixture = Fixture::new().await;
    let home = fixture.home.join(".claude");
    let guidelines = gitterm_core::guidelines::guidelines_path(&fixture.source);
    let target = fixture.outside.join("dotfiles");
    fs::create_dir(&target).unwrap();
    fs::create_dir_all(home.join("commands")).unwrap();
    fs::create_dir_all(fixture.workspace.join(".claude/commands")).unwrap();
    for (path, destination, body) in [
        (
            home.join("settings.json"),
            "settings",
            r#"{"model":"fixture"}"#,
        ),
        (
            home.join(".mcp.json"),
            "mcp",
            r#"{"mcpServers":{"fixture":{}}}"#,
        ),
        (
            home.join("commands/fixture.md"),
            "command",
            "# Fixture command",
        ),
        (guidelines.clone(), "guidelines", "# Fixture guidelines"),
    ] {
        let destination = target.join(destination);
        fs::write(&destination, body).unwrap();
        symlink(destination, path).unwrap();
    }
    fs::write(target.join("unlisted.md"), "fixture unlisted").unwrap();
    symlink(target.join("unlisted.md"), home.join("unlisted.md")).unwrap();

    for relative in ["settings.json", ".mcp.json", "commands/fixture.md"] {
        let path = home.join(relative);
        let grant = format!("provider:{}", path.display());
        assert_eq!(
            fixture
                .read_bytes(&grant, path.file_name().unwrap().to_str().unwrap())
                .await,
            fs::read(&path).unwrap()
        );
        assert_eq!(
            fixture
                .chunks(stage8(Fixture::read(grant, "unlisted.md")))
                .await
                .unwrap_err()
                .code(),
            Code::PermissionDenied
        );
    }
    assert_eq!(
        fixture
            .read_bytes(
                "guidelines",
                guidelines.file_name().unwrap().to_str().unwrap()
            )
            .await,
        b"# Fixture guidelines"
    );
    for (relative, destination) in [
        (".claude/commands/project.md", "command"),
        (".claude/settings.local.json", "settings"),
    ] {
        let path = fixture.workspace.with_file_name("wORKSPACE").join(relative);
        symlink(target.join(destination), &path).unwrap();
        assert_eq!(
            fixture
                .chunks(stage8(Fixture::read(
                    format!("provider:{}", path.display()),
                    path.file_name().unwrap().to_str().unwrap(),
                )))
                .await
                .unwrap_err()
                .code(),
            Code::PermissionDenied
        );
    }
    assert_eq!(
        fixture
            .chunks(stage8(Fixture::read(
                format!("provider:{}", home.join("unlisted.md").display()),
                "unlisted.md",
            )))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    let private = target.join(crate::agentd::stage4::connection_credentials::DIR);
    fs::create_dir(&private).unwrap();
    let credential = private.join(crate::agentd::stage4::connection_credentials::RANKING_ENTRY);
    fs::write(&credential, "fixture-only").unwrap();
    let command = home.join("commands/private.md");
    symlink(credential, &command).unwrap();
    assert_eq!(
        fixture
            .chunks(stage8(Fixture::read(
                format!("provider:{}", command.display()),
                "private.md",
            )))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
}

#[test]
fn document_titles_stop_reading_at_the_first_heading_or_cancellation() {
    use std::{cell::Cell, io::Cursor};

    for markdown in [
        "   ## Ignore\r\n  # Fixture \r\n# Later",
        "# ",
        "No headings",
    ] {
        assert_eq!(
            document_title(markdown.as_bytes(), "nested/note.md", &|| false),
            extract_title(markdown, "nested/note.md")
        );
    }
    let content = format!("# Fixture\n{}", "body\n".repeat(50_000));
    let mut reader = Cursor::new(content.as_bytes());
    assert_eq!(document_title(&mut reader, "note.md", &|| false), "Fixture");
    assert!(reader.position() < content.len() as u64);
    let late_heading = format!("{}  # Late heading\n", "body\n".repeat(10_000));
    assert_eq!(
        document_title(late_heading.as_bytes(), "note.md", &|| false),
        "Late heading"
    );

    struct CancelOnRead<'a>(&'a Cell<bool>);
    impl Read for CancelOnRead<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            assert!(
                !self.0.replace(true),
                "file still being read after cancellation"
            );
            buffer.fill(b'x');
            Ok(buffer.len())
        }
    }
    let cancelled = Cell::new(false);
    document_title(CancelOnRead(&cancelled), "note.md", &|| cancelled.get());
    assert!(cancelled.get());

    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("note.md"), "# Fixture").unwrap();
    let checks = Cell::new(0);
    let error = list_documents(dir.path(), || {
        checks.set(checks.get() + 1);
        checks.get() >= 3
    })
    .unwrap_err();
    assert_eq!(error.code(), Code::Cancelled);
}

#[test]
fn read_swap_race_refused() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let root_path = base.join("root");
    let outside = base.join("outside");
    fs::create_dir_all(root_path.join("inside")).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(root_path.join("inside/leaf"), "fixture inside").unwrap();
    fs::write(outside.join("leaf"), "fixture outside").unwrap();
    let root = directory_grant(&root_path).unwrap();
    let path = root_path.join("inside/leaf").canonicalize().unwrap();

    let parent = path.parent().unwrap();
    let saved = root_path.join("saved");
    let result = root.open_path_checked(
        path.clone(),
        Kind::File,
        &[],
        || {
            fs::rename(parent, &saved).unwrap();
            symlink(&outside, parent).unwrap();
        },
        || panic!("swapped parent reached the containment walk"),
    );
    assert!(
        result.is_err(),
        "a symlink inserted in the canonical parent was followed"
    );
    fs::remove_file(parent).unwrap();
    fs::rename(&saved, parent).unwrap();

    let result = root.open_path_checked(
        path.clone(),
        Kind::File,
        &[],
        || {
            fs::rename(&path, parent.join("saved")).unwrap();
            symlink(outside.join("leaf"), &path).unwrap();
        },
        || {},
    );
    assert!(
        result.is_err(),
        "a symlink inserted as the canonical leaf was followed"
    );
    fs::remove_file(&path).unwrap();
    fs::rename(parent.join("saved"), &path).unwrap();

    let result = root.open_path_checked(
        path.clone(),
        Kind::File,
        &[],
        || {},
        || {
            fs::rename(parent, outside.join("moved")).unwrap();
        },
    );
    assert!(
        result.is_err(),
        "the descriptor's parent moved outside the root"
    );
}

#[tokio::test]
async fn hard_link_inside_root_served() {
    let fixture = Fixture::new().await;
    let outside = fixture.outside.join("original");
    let inside = fixture.workspace.join("link");
    fs::write(&outside, b"fixture linked bytes").unwrap();
    fs::hard_link(&outside, &inside).unwrap();
    assert_eq!(
        fixture.read_bytes("workspace", "link").await,
        b"fixture linked bytes"
    );
    assert_eq!(
        bytes(
            fixture
                .chunks(Request::new(legacy_read(&fixture.workspace, &inside)))
                .await
                .unwrap()
        ),
        b"fixture linked bytes"
    );
    assert!(fixture
        .chunks(Request::new(legacy_read(&fixture.workspace, &outside)))
        .await
        .is_err());
    assert!(fixture
        .chunks(stage8(Fixture::read("workspace", "original")))
        .await
        .is_err());
    for source in [
        include_str!("../content.rs"),
        include_str!("../content_fd.rs"),
    ] {
        assert!(!source.contains("F_GETPATH"));
    }
}

#[test]
fn list_dir_from_descriptor() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let root_path = base.join("root");
    let inside = root_path.join("inside");
    let outside = base.join("outside");
    fs::create_dir_all(inside.join("inside-repo/.git")).unwrap();
    fs::create_dir_all(outside.join("outside-dir")).unwrap();
    let root = directory_grant(&root_path).unwrap();
    let opened = root.open_path(inside.clone(), Kind::Directory).unwrap();
    fs::rename(&inside, root_path.join("saved")).unwrap();
    symlink(&outside, &inside).unwrap();
    let listing = list_open_dir(WORKSPACE.into(), &root.path, opened, true, false, true).unwrap();
    assert_eq!(listing.entries.len(), 1);
    assert_eq!(listing.entries[0].name, "inside-repo");
    assert!(listing.entries[0].is_git_repo);
}

#[tokio::test]
async fn root_case_and_tmp_aliases() {
    for temp in [None, Some(Path::new("/tmp"))] {
        let fixture = Fixture::with_root(temp).await;
        let data = fixture.workspace.join("note.md");
        fs::write(&data, b"fixture").unwrap();
        fs::write(fixture.outside.join("outside.md"), b"outside").unwrap();
        symlink(
            fixture.outside.join("outside.md"),
            fixture.workspace.join("escaped"),
        )
        .unwrap();
        let alias = if temp.is_none() {
            fixture.workspace.with_file_name("wORKSPACE")
        } else {
            fixture.workspace.clone()
        };
        assert_ne!(alias, alias.canonicalize().unwrap());
        assert_eq!(fixture.read_bytes("workspace", "note.md").await, b"fixture");
        assert_eq!(
            fixture
                .service
                .list_dir(stage8(Fixture::list("workspace", "")))
                .await
                .unwrap()
                .into_inner()
                .entries
                .len(),
            2
        );
        assert_eq!(
            bytes(
                fixture
                    .chunks(Request::new(legacy_read(&alias, &data)))
                    .await
                    .unwrap()
            ),
            b"fixture"
        );
        assert_eq!(
            fixture
                .service
                .list_dir(Request::new(legacy_list(&alias, &fixture.workspace)))
                .await
                .unwrap()
                .into_inner()
                .entries
                .len(),
            2
        );
        for escape in ["../outside/outside.md", "escaped"] {
            assert!(fixture
                .chunks(stage8(Fixture::read("workspace", escape)))
                .await
                .is_err());
            assert!(fixture
                .chunks(Request::new(legacy_read(&alias, &alias.join(escape))))
                .await
                .is_err());
        }
    }
}

#[tokio::test]
async fn workspace_lists_symlinked_directories_and_streams_large_images() {
    let fixture = Fixture::new().await;
    fs::create_dir(fixture.workspace.join("inside")).unwrap();
    symlink(
        fixture.workspace.join("inside"),
        fixture.workspace.join("internal"),
    )
    .unwrap();
    symlink(&fixture.outside, fixture.workspace.join("external")).unwrap();
    let listing = fixture
        .service
        .list_dir(stage8(Fixture::list("workspace", "")))
        .await
        .unwrap()
        .into_inner();
    assert!(listing.entries.iter().all(|entry| entry.is_dir));
    assert!(fixture
        .service
        .list_dir(stage8(Fixture::list("workspace", "internal")))
        .await
        .is_ok());
    let error = fixture
        .service
        .list_dir(stage8(Fixture::list("workspace", "external")))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::PermissionDenied);
    assert!(!error
        .message()
        .contains(&*fixture.outside.to_string_lossy()));

    let photo = fixture.workspace.join("photo.png");
    let size = READ_FILE_DEFAULT_MAX_BYTES + 123;
    File::create(&photo).unwrap().set_len(size).unwrap();
    let chunks = fixture
        .chunks(stage8(Fixture::read("workspace", "photo.png")))
        .await
        .unwrap();
    assert!(chunks
        .iter()
        .all(|chunk| !chunk.truncated && chunk.data.len() <= READ_FILE_CHUNK_BYTES));
    assert_eq!(bytes(chunks).len() as u64, size);
    let chunks = fixture
        .chunks(Request::new(legacy_read(&fixture.workspace, &photo)))
        .await
        .unwrap();
    assert!(chunks.iter().all(|chunk| chunk.truncated));
    assert_eq!(bytes(chunks).len() as u64, READ_FILE_DEFAULT_MAX_BYTES);
}

#[test]
fn special_files_refused_without_blocking() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let outcomes = runtime.block_on(async {
        let fixture = Fixture::new().await;
        let fifo = fixture.workspace.join("fifo");
        let path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        fs::create_dir(fixture.workspace.join("folder")).unwrap();
        let mut outcomes = Vec::new();
        for name in ["fifo", "folder", "."] {
            outcomes.push(
                tokio::time::timeout(
                    Duration::from_millis(100),
                    fixture.chunks(stage8(Fixture::read("workspace", name))),
                )
                .await
                .map(|result| result.unwrap_err().code()),
            );
        }
        let dev = directory_grant(Path::new("/dev")).unwrap();
        outcomes.push(
            tokio::time::timeout(
                Duration::from_millis(100),
                tokio::task::spawn_blocking(move || {
                    dev.open_path(canonical_file(Path::new("/dev/zero"))?, Kind::File)
                }),
            )
            .await
            .map(|result| result.unwrap().err().unwrap().code()),
        );
        outcomes
    });
    // An open that regresses to blocking on a FIFO must fail the test
    // without also holding the test runtime in its destructor.
    runtime.shutdown_timeout(Duration::from_millis(250));
    for result in outcomes {
        assert_eq!(result.unwrap(), Code::InvalidArgument);
    }
}

#[tokio::test]
async fn legacy_read_refused_for_stage8_callers() {
    let fixture = Fixture::new().await;
    let file = fixture.workspace.join("note.md");
    fs::write(&file, "fixture").unwrap();
    fs::create_dir(fixture.workspace.join("folder")).unwrap();
    let read = legacy_read(&fixture.workspace, &file);
    let list = legacy_list(&fixture.workspace, &fixture.workspace);
    let mut picker = list.clone();
    picker.workspace_id = PICKER_WORKSPACE.into();
    let refusal = fixture.chunks(stage8(read.clone())).await.unwrap_err();
    assert_eq!(refusal.code(), Code::FailedPrecondition);
    assert_eq!(refusal.message(), "use_workspace_shape");
    let refusal = fixture
        .service
        .list_dir(stage8(list.clone()))
        .await
        .unwrap_err();
    assert_eq!(refusal.message(), "use_workspace_shape");
    let listing = fixture
        .service
        .list_dir(stage8(picker.clone()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listing.entries.len(), 1);
    assert_eq!(listing.entries[0].name, "folder");
    assert_eq!(
        bytes(fixture.chunks(Request::new(read)).await.unwrap()),
        b"fixture"
    );
    for request in [list, picker] {
        let before = fixture
            .service
            .list_dir(Request::new(request))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(before.entries.len(), 2);
        assert_eq!(before.entries[1].name, "note.md");
    }
}

#[tokio::test]
async fn reload_skips_unchanged() {
    let fixture = Fixture::new().await;
    let file = fixture.workspace.join("note.md");
    fs::write(&file, b"first").unwrap();
    let mut request = Fixture::read("workspace", "note.md");
    let chunks = fixture.chunks(stage8(request.clone())).await.unwrap();
    request.if_signature = chunks[0].signature;
    assert!(request.if_signature.is_some());
    let unchanged = fixture.chunks(stage8(request.clone())).await.unwrap();
    assert_eq!(unchanged.len(), 1);
    assert!(unchanged[0].unchanged && unchanged[0].data.is_empty());
    assert_eq!(unchanged[0].signature, request.if_signature);
    fs::write(&file, b"later").unwrap();
    let newer = SystemTime::now() + Duration::from_secs(2);
    File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(newer)
        .unwrap();
    let chunks = fixture.chunks(stage8(request.clone())).await.unwrap();
    request.if_signature = chunks[0].signature;
    assert_eq!(bytes(chunks), b"later");
    fs::write(&file, b"more bytes").unwrap();
    File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(newer)
        .unwrap();
    assert_eq!(
        bytes(fixture.chunks(stage8(request)).await.unwrap()),
        b"more bytes"
    );
}

#[tokio::test]
async fn read_stream_bounded_and_cancellable() {
    let fixture = Fixture::new().await;
    let path = fixture.workspace.join("large.bin");
    let file = File::create(&path).unwrap();
    let total = 50_000_000;
    file.set_len(total).unwrap();
    let chunks = fixture
        .chunks(stage8(Fixture::read("workspace", "large.bin")))
        .await
        .unwrap();
    assert_eq!(chunks[0].signature.unwrap().size, total);
    assert!(chunks
        .iter()
        .all(|chunk| chunk.total_size == total && chunk.truncated));
    assert!(chunks[1..].iter().all(|chunk| chunk.signature.is_none()));
    assert_eq!(bytes(chunks).len() as u64, READ_FILE_DEFAULT_MAX_BYTES);

    struct CountReads(File, Arc<AtomicUsize>);
    impl Read for CountReads {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            self.1.fetch_add(1, Ordering::SeqCst);
            self.0.read(out)
        }
    }

    let count = Arc::new(AtomicUsize::new(0));
    let read = CountReads(File::open(&path).unwrap(), count.clone());
    let depth = super::super::READ_FILE_CHANNEL_DEPTH;
    let (tx, mut rx) = tokio::sync::mpsc::channel(depth);
    let job = tokio::task::spawn_blocking(move || {
        stream_content(read, tx, path, total, READ_FILE_DEFAULT_MAX_BYTES, None)
    });
    assert_eq!(
        rx.recv().await.unwrap().unwrap().data.len(),
        READ_FILE_CHUNK_BYTES
    );
    drop(rx);
    let dropped = count.load(Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(1), job)
        .await
        .unwrap()
        .unwrap();
    assert!(count.load(Ordering::SeqCst) <= dropped + 1);
    assert!(count.load(Ordering::SeqCst) <= depth + 2);
}

#[tokio::test]
async fn legacy_shapes_unchanged() {
    let fixture = Fixture::new().await;
    let root = fixture.workspace.canonicalize().unwrap();
    let file = root.join("note.md");
    fs::write(&file, b"fixture").unwrap();
    let chunks = fixture
        .chunks(Request::new(legacy_read(&root, &file)))
        .await
        .unwrap();
    assert_eq!(
        chunks,
        [ReadFileChunk {
            data: b"fixture".to_vec(),
            total_size: 7,
            ..Default::default()
        }]
    );
    let listing = fixture
        .service
        .list_dir(Request::new(legacy_list(&root, &root)))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        listing,
        ListDirResponse {
            workspace_id: "fixture-legacy".into(),
            root: root.to_str().unwrap().into(),
            current_dir: root.to_str().unwrap().into(),
            entries: vec![DirEntry {
                name: "note.md".into(),
                path: file.to_str().unwrap().into(),
                ..Default::default()
            }],
        }
    );
    use std::os::unix::fs::PermissionsExt;
    let search_only = root.join("search");
    fs::create_dir(&search_only).unwrap();
    let searched = search_only.join("note");
    fs::write(&searched, b"search fixture").unwrap();
    fs::set_permissions(&search_only, fs::Permissions::from_mode(0o100)).unwrap();
    let chunks = fixture
        .chunks(Request::new(legacy_read(&root, &searched)))
        .await;
    fs::set_permissions(&search_only, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(bytes(chunks.unwrap()), b"search fixture");

    let credentials = root.join(crate::agentd::stage4::connection_credentials::DIR);
    fs::create_dir(&credentials).unwrap();
    let secret = credentials.join(crate::agentd::stage4::connection_credentials::RANKING_ENTRY);
    fs::write(&secret, "fixture-only").unwrap();
    let alias = root.join("secret-alias");
    symlink(secret, &alias).unwrap();
    assert_eq!(
        fixture
            .chunks(Request::new(legacy_read(&root, &alias)))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied,
    );
    assert_eq!(
        fixture
            .chunks(stage8(Fixture::read("workspace", "secret-alias")))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied,
    );
}

#[tokio::test]
async fn legacy_missing_workspace_reports_workspace_required_for_both_rpcs() {
    let fixture = Fixture::new().await;
    let missing = fixture.workspace.join("removed-folder");
    let mut list = legacy_list(&missing, &missing);
    let mut read = legacy_read(&missing, &missing.join("note.md"));
    let workspace = missing.to_str().unwrap();
    list.workspace_id = workspace.into();
    read.workspace_id = workspace.into();
    for status in [
        fixture
            .service
            .list_dir(catalog_capable(list))
            .await
            .unwrap_err(),
        fixture.chunks(catalog_capable(read)).await.unwrap_err(),
    ] {
        assert_eq!(status.code(), Code::FailedPrecondition);
        assert_eq!(status.message(), "This folder needs a workspace on fixture");
        assert_eq!(
            status.details(),
            gitterm_core::remote::protocol::WORKSPACE_REQUIRED
        );
    }
}

#[tokio::test]
async fn legacy_read_socket_and_list_unreadable_directory_keep_their_statuses() {
    use std::os::unix::{fs::PermissionsExt, net::UnixListener};

    let fixture = Fixture::new().await;
    let socket = fixture.workspace.join("socket");
    let _listener = UnixListener::bind(&socket).unwrap();
    assert_eq!(
        fixture
            .chunks(Request::new(legacy_read(&fixture.workspace, &socket)))
            .await
            .unwrap_err()
            .code(),
        Code::InvalidArgument
    );
    let unreadable = fixture.workspace.join("unreadable");
    fs::create_dir(&unreadable).unwrap();
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o100)).unwrap();
    let result = fixture
        .service
        .list_dir(Request::new(legacy_list(&fixture.workspace, &unreadable)))
        .await;
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(result.unwrap_err().code(), Code::NotFound);
}

#[tokio::test]
async fn terminal_launch_treats_docs_creation_as_best_effort_for_the_local_owner() {
    use super::super::LegacyContentOwner;
    use crate::agentd::protocol::v6::{StartSessionRequest, StopSessionRequest};
    use gitterm_core::remote::catalog::WORKSPACE_UID_SELECTOR;

    let fixture = Fixture::new().await;
    let path = fixture.source.join("workspaces.json");
    let mut workspaces: serde_json::Value =
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    workspaces["workspaces"][0]["chats"] = json!(["fixture-chat"]);
    fs::write(&path, workspaces.to_string()).unwrap();
    let service = workspace_test_service(
        GitTermAgentService::new("docs fixture".into()),
        &fixture.source,
    )
    .await;
    let docs = fixture.workspace.join("docs");
    for (owner, catalog) in [(false, true), (true, false), (true, true), (true, true)] {
        if docs.is_dir() {
            fs::remove_dir(&docs).unwrap();
            fs::write(&docs, "blocks directory creation").unwrap();
        }
        let mut request = catalog_capable(StartSessionRequest {
            workspace_id: WORKSPACE.into(),
            cwd: fixture.workspace.to_string_lossy().into_owned(),
            command: vec!["/bin/sleep".into(), "1".into()],
            kind: "terminal".into(),
            cols: 80,
            rows: 24,
            ensure_workspace_docs: true,
            preparation: None,
            ..Default::default()
        });
        if owner {
            request.extensions_mut().insert(LegacyContentOwner);
        }
        if catalog {
            request
                .metadata_mut()
                .insert(WORKSPACE_UID_SELECTOR, "1".parse().unwrap());
        }
        let launched = service.start_session(request).await.unwrap().into_inner();
        service
            .stop_session(Request::new(StopSessionRequest {
                session_id: launched.session_id,
            }))
            .await
            .unwrap();
        if docs.is_file() {
            assert_eq!(
                fs::read_to_string(&docs).unwrap(),
                "blocks directory creation"
            );
        } else {
            assert_eq!(docs.is_dir(), owner && catalog);
        }
    }
}

#[tokio::test]
async fn content_principal_matrix() {
    use crate::agentd::{
        mcp_credentials::Tokens,
        phones::{PhoneRegistry, PhoneScope},
    };
    use std::net::SocketAddr;

    fn authenticate<T>(message: T, token: &str) -> Request<T> {
        let mut request = stage8(message);
        request
            .metadata_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        request
    }

    let fixture = Fixture::new().await;
    let file = fixture.workspace.join("note.md");
    fs::write(&file, b"fixture").unwrap();
    let home = fixture.home.join(".claude");
    fs::create_dir_all(home.join("commands")).unwrap();
    fs::write(home.join("commands/skill.md"), "# Skill contents").unwrap();
    let phones = PhoneRegistry::load(&fixture.source).unwrap();
    let phone = phones
        .redeem(
            &phones
                .create_pairing("Fixture", PhoneScope::View)
                .unwrap()
                .code,
        )
        .unwrap();
    let mcp = Tokens::load_or_create(&fixture.source).unwrap();
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
        .await
        .unwrap();
    let addr = tcp.local_addr().unwrap();
    let server = tokio::spawn(serve_bound(
        fixture.service.clone(),
        Arc::new(SHARED.into()),
        Arc::new(OWNER.into()),
        tcp,
    ));
    let mut client = GitTermAgentClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    for (token, allowed) in [
        (OWNER, true),
        (SHARED, true),
        (phone.token.as_str(), false),
        (mcp.task.as_str(), false),
    ] {
        let contents = client
            .read_file(authenticate(Fixture::read("workspace", "note.md"), token))
            .await;
        let listing = client
            .list_dir(authenticate(Fixture::list("workspace", ""), token))
            .await;
        let documents = client
            .list_documents(authenticate(
                ListDocumentsRequest {
                    workspace_uid: WORKSPACE.into(),
                },
                token,
            ))
            .await;
        let config = client
            .list_provider_config(authenticate(
                ListProviderConfigRequest {
                    workspace_uid: WORKSPACE.into(),
                    root_id: "workspace".into(),
                },
                token,
            ))
            .await;
        if allowed {
            assert_eq!(
                contents
                    .unwrap()
                    .into_inner()
                    .message()
                    .await
                    .unwrap()
                    .unwrap()
                    .data,
                b"fixture"
            );
            assert_eq!(listing.unwrap().into_inner().entries[0].name, "note.md");
            assert!(documents.is_ok());
            if token == OWNER {
                assert_eq!(config.unwrap().into_inner().entries[0].name, "skill");
            } else {
                assert_eq!(config.unwrap_err().code(), Code::PermissionDenied);
            }
        } else {
            assert_eq!(contents.unwrap_err().code(), Code::Unauthenticated);
            assert_eq!(listing.unwrap_err().code(), Code::Unauthenticated);
            assert_eq!(documents.unwrap_err().code(), Code::Unauthenticated);
            assert_eq!(config.unwrap_err().code(), Code::Unauthenticated);
        }
    }
    for (kind, location) in [
        (GuidelinesKind::Shared, &fixture.source),
        (GuidelinesKind::Workspace, &fixture.workspace),
    ] {
        let request = EnsureGuidelinesRequest {
            workspace_uid: WORKSPACE.into(),
            kind: kind.into(),
        };
        let path = gitterm_core::guidelines::guidelines_path(location);
        assert_eq!(
            client
                .ensure_guidelines(authenticate(request.clone(), SHARED))
                .await
                .unwrap_err()
                .code(),
            Code::PermissionDenied
        );
        assert!(!path.exists());
        client
            .ensure_guidelines(authenticate(request.clone(), OWNER))
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            gitterm_core::guidelines::DEFAULT_GUIDELINES
        );
        use std::os::unix::fs::PermissionsExt as _;
        let previous = tempfile::tempdir().unwrap();
        let previous = gitterm_core::guidelines::ensure_guidelines_file(previous.path()).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            fs::metadata(previous).unwrap().permissions().mode() & 0o777
        );
        fs::write(&path, "Owner's text").unwrap();
        client
            .ensure_guidelines(authenticate(request, OWNER))
            .await
            .unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), "Owner's text");
    }
    let handshake = client
        .handshake(authenticate(HandshakeRequest::default(), SHARED))
        .await
        .unwrap()
        .into_inner();
    assert!(handshake.capabilities.iter().any(|cap| cap == CAPABILITY));
    server.abort();

    // The real bearer router also processes a non-loopback peer. The
    // fixture transport reports a documentation address without listening on
    // a public interface.
    use std::{
        pin::Pin,
        task::{Context, Poll},
    };
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    use tonic::transport::server::{Connected, TcpConnectInfo};
    struct RemotePeer(tokio::net::TcpStream);
    impl Connected for RemotePeer {
        type ConnectInfo = TcpConnectInfo;
        fn connect_info(&self) -> TcpConnectInfo {
            TcpConnectInfo {
                local_addr: self.0.local_addr().ok(),
                remote_addr: Some("192.0.2.1:1234".parse().unwrap()),
            }
        }
    }
    impl AsyncRead for RemotePeer {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_read(cx, buf)
        }
    }
    impl AsyncWrite for RemotePeer {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.0).poll_write(cx, buf)
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_flush(cx)
        }
        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_shutdown(cx)
        }
    }
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let incoming = tokio_stream::wrappers::TcpListenerStream::new(tcp).map(|io| io.map(RemotePeer));
    let server = tokio::spawn(
        crate::agentd::server::bearer_router(
            fixture.service.clone(),
            Arc::new(SHARED.into()),
            Arc::new(OWNER.into()),
        )
        .serve_with_incoming(incoming),
    );
    let mut client = GitTermAgentClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    assert_eq!(
        client
            .read_file(authenticate(Fixture::read("workspace", "note.md"), SHARED))
            .await
            .unwrap()
            .into_inner()
            .message()
            .await
            .unwrap()
            .unwrap()
            .data,
        b"fixture",
    );
    assert!(client
        .list_dir(authenticate(Fixture::list("workspace", ""), SHARED))
        .await
        .is_ok());
    assert!(client
        .list_documents(authenticate(
            ListDocumentsRequest {
                workspace_uid: WORKSPACE.into()
            },
            SHARED
        ))
        .await
        .is_ok());
    assert_eq!(
        client
            .read_file(authenticate(Fixture::read("workspace", "note.md"), OWNER))
            .await
            .unwrap_err()
            .code(),
        Code::Unauthenticated,
    );
    server.abort();
}
