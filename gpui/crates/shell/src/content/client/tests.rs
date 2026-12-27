use super::*;
use crate::{Shell, WorkspaceOwner, data, owner::FileOpen, preview, workspace_config};
use gpui::{AppContext as _, TestAppContext};
use std::{
    fs,
    rc::Rc,
    time::{Duration, Instant},
};

const FIXTURE: &str = "GITTERM_STAGE8_CONTENT_FIXTURE";
const UID: &str = "disposable-preview-workspace";

#[gpui::test]
fn viewer_reads_through_agent(cx: &mut TestAppContext) {
    let Some(root) = std::env::var_os(FIXTURE).map(PathBuf::from) else {
        let root = tempfile::tempdir_in("/private/tmp").unwrap();
        let root = root.path();
        let source = root.join("source");
        let work = root.join("work");
        fs::create_dir(&source).unwrap();
        fs::create_dir_all(work.join(".plans")).unwrap();
        fs::create_dir(work.join("folder")).unwrap();
        fs::create_dir(root.join("other")).unwrap();
        fs::write(work.join("note.txt"), "read through Preview").unwrap();
        fs::write(
            work.join(".plans/example.md"),
            "# Agent plan\n\nPlan contents",
        )
        .unwrap();
        fs::write(work.join("folder/child.txt"), "listed through Preview").unwrap();
        let secret = root.join("other/secret.txt");
        fs::write(&secret, "never read from Preview").unwrap();
        std::os::unix::fs::symlink(&secret, work.join("escape.txt")).unwrap();
        fs::write(source.join("workspaces.json"), serde_json::json!({
            "active_workspace": 0,
            "workspaces": [
                {"workspace_uid": UID, "name": "Preview", "abbrev": "P", "color": "blue", "dir": work, "tabs": []},
                {"workspace_uid": "other-preview-workspace", "name": "Other", "abbrev": "O", "color": "blue", "dir": root.join("other"), "tabs": []}
            ]
        }).to_string()).unwrap();
        let home = root.join("home");
        fs::create_dir(&home).unwrap();
        use crate::chat::agent_fixture::{AgentFixture, STAGE4_FIXTURE_KEYCHAIN_LIBRARY};
        crate::stage4_trace_tests::build_library(
            root,
            &root.join(STAGE4_FIXTURE_KEYCHAIN_LIBRARY),
            "stage4_agent_isolation.c",
            &[
                "-Wno-deprecated-declarations",
                "-framework",
                "CoreFoundation",
                "-framework",
                "Security",
            ],
        );
        let presentation = root.join("fixture-agent-presentation");
        fs::create_dir(&presentation).unwrap();
        let agent = AgentFixture::start_for_stage4_audit(&home, &source, root, &presentation);
        assert!(
            agent
                .state_dir
                .join(gitterm_core::remote::local_owner::ADDRESS_FILE)
                .is_file()
        );
        let policy = format!(
            "(version 1) (allow default) (deny file-read-data (subpath {}))",
            serde_json::to_string(&work).unwrap()
        );
        let stop = root.join("close-fixture-agent");
        let output = std::thread::scope(|scope| {
            scope.spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(15);
                while !stop.is_file() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                drop(agent);
            });
            std::process::Command::new("/usr/bin/sandbox-exec")
                .args(["-p", &policy])
                .arg(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "content::client::tests::viewer_reads_through_agent",
                    "--nocapture",
                ])
                .env(FIXTURE, root)
                .output()
                .unwrap()
        });
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    };

    let _cleanup = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    cx.update(gpui_component::init);
    let source = root.join("source");
    let work = root.join("work");
    let path = work.join("note.txt");
    assert_eq!(
        fs::read(&path).unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    cx.update(|cx| {
        cx.set_global(HealthHub::fixture(
            runtime.handle().clone(),
            root.join("home/.config/gitterm-v6-agent"),
        ))
    });
    let mut store = preview::tests::guarded_store(&root.join("preview"));
    let model = workspace_config::load_iced_workspaces_from(&mut store, &source);
    let layout = store.guard.as_ref().unwrap().preview().layout();
    let (shell, cx) = cx.add_window_view(|window, cx| {
        let owner = cx.new(|cx| WorkspaceOwner::new(model, Some(store), cx));
        Shell::with_owner(
            Rc::new(data::LocalData(owner.clone())),
            owner,
            &layout,
            true,
            window,
            cx,
        )
        .unwrap()
    });
    let (open, folder, agent) = shell.read_with(cx, |shell, cx| {
        let workspace = shell.active_workspace(cx).unwrap();
        let owner = shell.owner.read(cx);
        assert_eq!(
            owner
                .iced_workspace(workspace)
                .unwrap()
                .workspace_uid
                .as_deref(),
            Some(UID)
        );
        (
            FileOpen {
                workspace,
                path: path.clone(),
                changed: None,
                from_files: true,
            },
            local_target(owner, workspace, &work.join("folder")).unwrap(),
            OwnerAgent::for_app(cx).unwrap(),
        )
    });
    assert_eq!(folder.root_id, "workspace");
    shell.update_in(cx, |shell, window, cx| {
        shell.open_file_viewer(&open, window, cx)
    });
    let id = crate::content_pane_id(open.workspace, &path);
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        cx.executor().advance_clock(Duration::from_millis(40));
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let shown = shell.read_with(cx, |shell, cx| {
            let content = shell.content.read(cx);
            assert!(content.failure(&id).is_none(), "{:?}", content.failure(&id));
            content
                .document(&id)
                .is_some_and(|document| document.html().contains("read through Preview"))
        });
        if shown {
            break;
        }
        assert!(Instant::now() < deadline, "Preview file never appeared");
        std::thread::sleep(Duration::from_millis(5));
    }
    runtime.block_on(async {
        let agent = agent.connect().await.unwrap();
        assert_eq!(
            folder.list(&agent, false).await.unwrap().entries[0].name,
            "child.txt"
        );
        assert_eq!(
            agent.documents(UID.into()).await.unwrap().plans[0].title,
            "Agent plan"
        );
        let guidelines_path = gitterm_core::guidelines::guidelines_path(&source);
        let guidelines =
            Target::new(UID.into(), "guidelines".into(), &source, &guidelines_path).unwrap();
        assert_eq!(
            agent
                .preview_guidelines(guidelines.clone())
                .await
                .unwrap_err(),
            "Edit guidelines · not available in preview"
        );
        fs::write(guidelines_path, "# Fixture guidelines").unwrap();
        agent.preview_guidelines(guidelines).await.unwrap();
        let note = Target::new(UID.into(), "workspace".into(), &work, &path).unwrap();
        let file = note.read(&agent, &path, None).await.unwrap();
        let unchanged = note.read(&agent, &path, file.signature).await.unwrap();
        assert!(unchanged.unchanged && unchanged.bytes.is_empty());
        let forbidden = [
            ("workspace", work.join("escape.txt"), UID),
            ("workspace", work.join("../other/secret.txt"), UID),
            ("workspace", PathBuf::from("/private/etc/passwd"), UID),
            ("workspace", work.join("note.txt"), "unknown-workspace"),
        ];
        for (root_id, path, uid) in forbidden {
            let target = Target {
                workspace_uid: uid.into(),
                root_id: root_id.into(),
                relative: path.strip_prefix(&work).unwrap_or(&path).to_owned(),
                provider_checkout_id: String::new(),
            };
            let error = target
                .read(&agent, &path, None)
                .await
                .err()
                .expect("ungranted content succeeded");
            assert!(
                !error.contains(root.to_str().unwrap()) && !error.contains("/private/etc/passwd")
            );
        }
        let unlisted = root.join("home/.claude/unlisted.md");
        let target = Target {
            workspace_uid: UID.into(),
            root_id: format!("provider:{}", unlisted.display()),
            relative: "unlisted.md".into(),
            provider_checkout_id: "workspace".into(),
        };
        assert!(
            !target
                .read(&agent, &unlisted, None)
                .await
                .err()
                .unwrap()
                .contains(root.to_str().unwrap())
        );
    });

    fs::write(root.join("close-fixture-agent"), []).unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        cx.executor().advance_clock(Duration::from_millis(40));
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let stale = shell.read_with(cx, |shell, cx| {
            let content = shell.content.read(cx);
            assert!(content.document(&id).is_some());
            content.failure(&id) == Some(PREVIEW_NEEDS_AGENT)
        });
        if stale {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the retained document was not marked stale"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[tokio::test]
async fn remote_without_content_v1_reads_legacy_shape() {
    use gitterm_core::remote::{
        client::PROTOCOL_VERSION,
        config::{RemoteAgentAuthConfig, RemoteAgentConfig},
    };
    use std::{
        convert::Infallible,
        future::{Ready, ready},
        task::{Context, Poll},
    };
    use tonic::{
        Request, Response,
        body::BoxBody,
        codegen::{BoxFuture, Service, http},
        server::{Grpc, NamedService, ServerStreamingService, UnaryService},
    };

    #[derive(Clone, Copy)]
    struct Legacy;
    impl NamedService for Legacy {
        const NAME: &'static str = pb::git_term_agent_server::SERVICE_NAME;
    }
    impl Service<http::Request<BoxBody>> for Legacy {
        type Response = http::Response<BoxBody>;
        type Error = Infallible;
        type Future = BoxFuture<Self::Response, Self::Error>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: http::Request<BoxBody>) -> Self::Future {
            Box::pin(async move {
                assert!(
                    !request
                        .headers()
                        .contains_key(gitterm_core::remote::metadata::STAGE8_CAPABILITY)
                );
                if request.uri().path().ends_with("/Handshake") {
                    Ok(Grpc::new(tonic::codec::ProstCodec::default())
                        .unary(Legacy, request)
                        .await)
                } else {
                    assert!(request.uri().path().ends_with("/ReadFile"));
                    Ok(Grpc::new(tonic::codec::ProstCodec::default())
                        .server_streaming(Legacy, request)
                        .await)
                }
            })
        }
    }
    impl UnaryService<pb::HandshakeRequest> for Legacy {
        type Response = pb::HandshakeResponse;
        type Future = Ready<Result<Response<Self::Response>, Status>>;

        fn call(&mut self, _: Request<pb::HandshakeRequest>) -> Self::Future {
            ready(Ok(Response::new(pb::HandshakeResponse {
                protocol_version: PROTOCOL_VERSION,
                ..Default::default()
            })))
        }
    }
    impl ServerStreamingService<pb::ReadFileRequest> for Legacy {
        type Response = pb::ReadFileChunk;
        type ResponseStream =
            tokio_stream::Iter<std::array::IntoIter<Result<Self::Response, Status>, 1>>;
        type Future = Ready<Result<Response<Self::ResponseStream>, Status>>;

        fn call(&mut self, request: Request<pb::ReadFileRequest>) -> Self::Future {
            let request = request.into_inner();
            assert!(request.workspace_uid.is_empty() && request.if_signature.is_none());
            assert_eq!(request.workspace_id, "legacy-workspace");
            assert_eq!(request.root, "/fixture");
            assert_eq!(request.path, "/fixture/old.txt");
            ready(Ok(Response::new(tokio_stream::iter([Ok(
                pb::ReadFileChunk {
                    data: b"legacy".to_vec(),
                    total_size: 6,
                    ..Default::default()
                },
            )]))))
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let token = temp.path().canonicalize().unwrap().join("token");
    fs::write(&token, "disposable-remote-fixture").unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let job = crate::find_sidebar::agent::Job(tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(Legacy)
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
    ));
    let source = RemoteSource {
        spec: crate::remote_client::source::Spec {
            remote: RemoteAgentConfig {
                id: "legacy".into(),
                name: "Legacy fixture".into(),
                endpoint,
                auth: RemoteAgentAuthConfig::Token {
                    token_ref: format!("file:{}", token.display()),
                },
                shell_command: None,
                session_commands: Default::default(),
            },
            workspace_id: "legacy-workspace".into(),
            root: "/fixture".into(),
        },
        client: std::sync::Arc::new(crate::remote_client::AgentClient::default()),
    };
    let file = read_remote(
        &source,
        Path::new("/fixture/old.txt"),
        Some(pb::FileSignature::default()),
    )
    .await
    .unwrap();
    assert_eq!(file.bytes, b"legacy");
    assert!(file.signature.is_none() && !file.unchanged);
    drop(job);
}

#[gpui::test]
fn open_in_browser_writes_nothing_locally(cx: &mut TestAppContext) {
    use crate::{
        chat::agent_fixture::{AgentFixture, STAGE4_FIXTURE_KEYCHAIN_LIBRARY},
        content::{actions, window::BrowserContent},
    };
    use std::sync::Arc;

    let root = tempfile::tempdir_in("/private/tmp").unwrap();
    let root = root.path();
    let source = root.join("source");
    let home = root.join("home");
    let work = root.join("work");
    let presentation = root.join("presentation");
    for directory in [&source, &home, &work, &presentation] {
        fs::create_dir(directory).unwrap();
    }
    let original = work.join("original.html");
    fs::write(&original, "<p>Original content</p>").unwrap();
    fs::write(
        source.join("workspaces.json"),
        serde_json::json!({
            "active_workspace": 0,
            "workspaces": [{"workspace_uid":UID, "name":"Browser", "abbrev":"B", "color":"blue",
                            "dir":work, "tabs":[]}]
        })
        .to_string(),
    )
    .unwrap();

    crate::stage4_trace_tests::build_library(
        root,
        &root.join(STAGE4_FIXTURE_KEYCHAIN_LIBRARY),
        "stage4_agent_isolation.c",
        &[
            "-Wno-deprecated-declarations",
            "-framework",
            "CoreFoundation",
            "-framework",
            "Security",
        ],
    );
    let fixture = AgentFixture::start_for_stage4_audit(&home, &source, root, &presentation);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let hub = HealthHub::fixture(runtime.handle().clone(), fixture.state_dir.clone());
    let (_, socket) = hub.owner_transport();
    let owner = OwnerAgent::Preview(socket);
    let before = local_artifacts();
    let rendered = Arc::new(super::super::Document::plans_viewer(
        "<!doctype html><p>Rendered fixture</p>".into(),
    ));

    let artifact = runtime.block_on(async {
        let agent = owner.connect().await.unwrap();
        let artifact = agent
            .create_browser_page(
                &original,
                BrowserContent::Rendered {
                    document: rendered.clone(),
                    local: true,
                },
            )
            .await
            .unwrap();
        let admitted = Target::new(UID.into(), "workspace".into(), &work, &original).unwrap();
        assert_eq!(
            agent
                .create_browser_page(&original, BrowserContent::Original(admitted))
                .await
                .unwrap(),
            original
        );
        let outside = Target {
            workspace_uid: UID.into(),
            root_id: "workspace".into(),
            relative: "../source/workspaces.json".into(),
            provider_checkout_id: String::new(),
        };
        assert!(
            agent
                .create_browser_page(
                    &source.join("workspaces.json"),
                    BrowserContent::Original(outside)
                )
                .await
                .is_err()
        );
        artifact
    });
    assert!(artifact.starts_with(fixture.state_dir.join("artifacts")));
    assert_eq!(fs::read_to_string(&artifact).unwrap(), rendered.html());
    cx.update(|cx| actions::open_file(&artifact, cx).unwrap());
    assert!(actions::OPENED.lock().unwrap().contains(&artifact));
    assert_eq!(local_artifacts(), before);
}

fn local_artifacts() -> Vec<std::ffi::OsString> {
    let mut names: Vec<_> = fs::read_dir(std::env::temp_dir())
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name())
        .filter(|name| name.to_string_lossy().starts_with("gitterm-gpui-"))
        .collect();
    names.sort();
    names
}

#[test]
fn open_in_editor_sends_line_and_reports_exit() {
    use crate::chat::agent_fixture::{AgentFixture, STAGE4_FIXTURE_KEYCHAIN_LIBRARY};
    let root = tempfile::tempdir_in("/private/tmp").unwrap();
    let root = root.path();
    let home = root.join("home");
    let source = root.join("source");
    let work = root.join("work");
    let presentation = root.join("presentation");
    for directory in [&home, &source, &work, &presentation] {
        fs::create_dir(directory).unwrap();
    }
    let note = work.join("note with spaces.txt");
    fs::write(&note, "editor fixture").unwrap();
    fs::write(source.join("workspaces.json"), serde_json::json!({
        "active_workspace":0,
        "workspaces":[{"workspace_uid":UID,"name":"Editor","abbrev":"E","color":"blue","dir":work,"tabs":[]}]
    }).to_string()).unwrap();
    let editor = root.join("editor.sh");
    let argv = root.join("argv");
    fs::write(
        &editor,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nexit 7\n",
            argv.display()
        ),
    )
    .unwrap();
    let setting = format!("/bin/sh '{}' '{{path}}' '{{line}}'", editor.display());
    fs::write(
        source.join("settings.json"),
        serde_json::json!({"editor":setting}).to_string(),
    )
    .unwrap();
    crate::stage4_trace_tests::build_library(
        root,
        &root.join(STAGE4_FIXTURE_KEYCHAIN_LIBRARY),
        "stage4_agent_isolation.c",
        &[
            "-Wno-deprecated-declarations",
            "-framework",
            "CoreFoundation",
            "-framework",
            "Security",
        ],
    );
    let fixture = AgentFixture::start_for_stage4_audit(&home, &source, root, &presentation);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let vault = gitterm_core::remote::stage4_client::MemoryVault::default();
    let live =
        crate::stage4_live::connect(&fixture.state_dir, &source, &presentation, false, &vault)
            .unwrap();
    let session = live.agent_session().unwrap();
    runtime.block_on(async {
        let agent = OwnerAgent::live(session).connect().await.unwrap();
        let target = Target::new(UID.into(), "workspace".into(), &work, &note).unwrap();
        let error = agent
            .open_editor(target, Some(17), &setting)
            .await
            .unwrap_err();
        assert!(error.starts_with("Could not open in "), "{error}");
        assert!(error.contains("exit status: 7"), "{error}");
        assert_eq!(
            fs::read_to_string(argv).unwrap(),
            format!("{}\n17\n", note.display())
        );
    });
}

#[test]
fn terminal_logs_open_through_checkout_agent() {
    use crate::chat::agent_fixture::{AgentFixture, STAGE4_FIXTURE_KEYCHAIN_LIBRARY};
    let root = tempfile::tempdir_in("/private/tmp").unwrap();
    let root = root.path();
    let home = root.join("home");
    let source = root.join("source");
    let work = root.join("work");
    let presentation = root.join("presentation");
    for directory in [&home, &source, &work, &presentation] {
        fs::create_dir(directory).unwrap();
    }
    fs::write(
        source.join("settings.json"),
        r#"{"terminal_log_mirroring_enabled":true}"#,
    )
    .unwrap();
    fs::write(source.join("workspaces.json"), serde_json::json!({
        "active_workspace":0,
        "workspaces":[{"workspace_uid":UID,"name":"Logs","abbrev":"L","color":"blue","dir":work,"tabs":[]}]
    }).to_string()).unwrap();
    crate::stage4_trace_tests::build_library(
        root,
        &root.join(STAGE4_FIXTURE_KEYCHAIN_LIBRARY),
        "stage4_agent_isolation.c",
        &[
            "-Wno-deprecated-declarations",
            "-framework",
            "CoreFoundation",
            "-framework",
            "Security",
        ],
    );
    let fixture = AgentFixture::start_for_stage4_audit(&home, &source, root, &presentation);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let vault = gitterm_core::remote::stage4_client::MemoryVault::default();
    let live =
        crate::stage4_live::connect(&fixture.state_dir, &source, &presentation, false, &vault)
            .unwrap();
    runtime.block_on(async {
        let agent = OwnerAgent::live(live.agent_session().unwrap())
            .connect()
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let url = loop {
            if let Ok(url) = agent.open_terminal_logs().await {
                break url;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "agent did not serve logs"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        assert!(url.port().is_some());
    });
}
