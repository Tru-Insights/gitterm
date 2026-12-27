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
            format!("# Agent plan\n\n{}\nEnd of plan", "x".repeat(2_100_000)),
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
        let start = root.join("restart-fixture-agent");
        let finish = root.join("finish-fixture-agent");
        let output = std::thread::scope(|scope| {
            scope.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(15);
                while !stop.is_file() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                drop(agent);
                let deadline = Instant::now() + Duration::from_secs(15);
                while !start.is_file() && !finish.is_file() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                if start.is_file() && !finish.is_file() {
                    fs::write(work.join("note.txt"), "read after owner recovery").unwrap();
                    let _replacement =
                        AgentFixture::restart_for_stage4_audit(&home, &source, root, &presentation);
                    fs::write(root.join("replacement-ready"), []).unwrap();
                    let deadline = Instant::now() + Duration::from_secs(12);
                    while !finish.is_file() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            });
            let output = std::process::Command::new("/usr/bin/sandbox-exec")
                .args(["-p", &policy])
                .arg(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "content::client::tests::viewer_reads_through_agent",
                    "--nocapture",
                ])
                .env(FIXTURE, root)
                .output()
                .unwrap();
            fs::write(&finish, []).unwrap();
            output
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
        let plans = work.join(".plans");
        let plan = Target::new(
            UID.into(),
            "plans".into(),
            &plans,
            &plans.join("example.md"),
        )
        .unwrap();
        let plan = agent.read_document(plan).await.unwrap();
        assert!(!plan.truncated && plan.bytes.ends_with(b"End of plan"));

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

    shell.update(cx, |shell, cx| {
        shell.owner.update(cx, |owner, _| owner.error = None)
    });
    for selector in ["viewer-open-browser", "viewer-open-editor"] {
        let control = cx.debug_bounds(selector).expect("retained viewer action");
        cx.simulate_click(control.center(), gpui::Modifiers::none());
    }
    assert!(
        cx.read(|cx| prepare_image_connection(cx).err().as_deref() == Some(PREVIEW_NEEDS_AGENT))
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut action_fired = false;
    while Instant::now() < deadline {
        cx.run_until_parked();
        if shell.read_with(cx, |shell, cx| {
            shell.owner.read(cx).error.as_deref() == Some(PREVIEW_NEEDS_AGENT)
        }) {
            action_fired = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    fs::write(root.join("restart-fixture-agent"), []).unwrap();
    let deadline = Instant::now() + Duration::from_secs(12);
    while !root.join("replacement-ready").is_file() {
        assert!(Instant::now() < deadline, "replacement owner did not start");
        std::thread::sleep(Duration::from_millis(10));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut recovered = false;
    while Instant::now() < deadline {
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        if shell.read_with(cx, |shell, cx| {
            let content = shell.content.read(cx);
            content.failure(&id).is_none()
                && content
                    .document(&id)
                    .is_some_and(|document| document.text.contains("read after owner recovery"))
        }) {
            recovered = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !action_fired && recovered,
        "offline browser action dispatched: {action_fired}; retained viewer recovered automatically: {recovered}"
    );
}

#[tokio::test]
async fn legacy_shape_sent_only_to_remote_without_content_v1() {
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
    struct Peer {
        scoped: bool,
    }
    impl NamedService for Peer {
        const NAME: &'static str = pb::git_term_agent_server::SERVICE_NAME;
    }
    impl Service<http::Request<BoxBody>> for Peer {
        type Response = http::Response<BoxBody>;
        type Error = Infallible;
        type Future = BoxFuture<Self::Response, Self::Error>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: http::Request<BoxBody>) -> Self::Future {
            let peer = *self;
            Box::pin(async move {
                assert_eq!(
                    request
                        .headers()
                        .contains_key(gitterm_core::remote::metadata::STAGE8_CAPABILITY),
                    peer.scoped && request.uri().path().ends_with("/ReadFile")
                );
                if request.uri().path().ends_with("/Handshake") {
                    Ok(Grpc::new(tonic::codec::ProstCodec::default())
                        .unary(peer, request)
                        .await)
                } else {
                    assert!(request.uri().path().ends_with("/ReadFile"));
                    Ok(Grpc::new(tonic::codec::ProstCodec::default())
                        .server_streaming(peer, request)
                        .await)
                }
            })
        }
    }
    impl UnaryService<pb::HandshakeRequest> for Peer {
        type Response = pb::HandshakeResponse;
        type Future = Ready<Result<Response<Self::Response>, Status>>;

        fn call(&mut self, _: Request<pb::HandshakeRequest>) -> Self::Future {
            ready(Ok(Response::new(pb::HandshakeResponse {
                protocol_version: PROTOCOL_VERSION,
                capabilities: self
                    .scoped
                    .then(|| content::CAPABILITY.into())
                    .into_iter()
                    .collect(),
                ..Default::default()
            })))
        }
    }
    impl ServerStreamingService<pb::ReadFileRequest> for Peer {
        type Response = pb::ReadFileChunk;
        type ResponseStream =
            tokio_stream::Iter<std::array::IntoIter<Result<Self::Response, Status>, 1>>;
        type Future = Ready<Result<Response<Self::ResponseStream>, Status>>;

        fn call(&mut self, request: Request<pb::ReadFileRequest>) -> Self::Future {
            let request = request.into_inner();
            if self.scoped {
                assert_eq!(request.workspace_uid, "fixture-workspace");
                assert_eq!(request.root_id, "workspace");
                assert_eq!(request.relative_path, "old.txt");
                assert!(
                    request.workspace_id.is_empty()
                        && request.root.is_empty()
                        && request.path.is_empty()
                );
                assert!(request.if_signature.is_some());
            } else {
                assert!(request.workspace_uid.is_empty() && request.if_signature.is_none());
                assert_eq!(request.workspace_id, "fixture-workspace");
                assert_eq!(request.root, "/fixture");
                assert_eq!(request.path, "/fixture/old.txt");
            }
            ready(Ok(Response::new(tokio_stream::iter([Ok(
                pb::ReadFileChunk {
                    data: b"legacy".to_vec(),
                    total_size: 6,
                    ..Default::default()
                },
            )]))))
        }
    }

    for scoped in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let token = temp.path().canonicalize().unwrap().join("token");
        fs::write(&token, "disposable-remote-fixture").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let job = crate::find_sidebar::agent::Job(tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(Peer { scoped })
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
                workspace_id: "fixture-workspace".into(),
                root: "/fixture".into(),
            },
            client: std::sync::Arc::new(crate::remote_client::AgentClient::default()),
            content: None,
            task_checkout: None,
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
        let path = Path::new("/fixture/old.txt");
        let target = Target::new(
            "fixture-workspace".into(),
            "workspace".into(),
            Path::new("/fixture"),
            path,
        )
        .unwrap();
        let agent = remote_agent(&source).await.unwrap();
        let local = target
            .read(&agent, path, Some(pb::FileSignature::default()))
            .await;
        if scoped {
            assert_eq!(local.unwrap().bytes, b"legacy");
        } else {
            assert_eq!(local.err().unwrap(), content::UPDATE_AGENT);
        }
        drop(job);
    }
}

#[test]
#[ignore = "requires the pinned pre-Stage 8 executable as GITTERM_V6_FIXTURE_AGENT"]
fn legacy_agent_serves_remote_content_and_plain_shells() {
    use crate::chat::agent_fixture::{AgentFixture, STAGE4_FIXTURE_KEYCHAIN_LIBRARY};
    use gitterm_core::remote::{
        launch::{AgentSessionLaunch, TERMINAL_PREPARATION_CAPABILITY},
        protocol::v6::{TerminalPreparation, TerminalShell},
    };

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let home = root.join("home");
    let desktop = root.join("desktop");
    let checkout = root.join("checkout");
    let presentation = root.join("presentation");
    for dir in [&home, &desktop, &checkout, &presentation] {
        fs::create_dir(dir).unwrap();
    }
    fs::write(checkout.join("legacy.txt"), "legacy remote fixture").unwrap();
    fs::write(
        desktop.join("workspaces.json"),
        serde_json::json!({
            "active_workspace": 0,
            "workspaces": [{
                "workspace_uid": UID, "name": "Fixture", "abbrev": "F",
                "color": "blue", "dir": checkout, "tabs": []
            }]
        })
        .to_string(),
    )
    .unwrap();
    crate::stage4_trace_tests::build_library(
        &root,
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
    let fixture = AgentFixture::start_for_stage4_audit(&home, &desktop, &root, &presentation);
    let source = RemoteSource {
        spec: crate::remote_client::source::Spec {
            remote: fixture.config.clone(),
            workspace_id: UID.into(),
            root: checkout.to_str().unwrap().into(),
        },
        client: Arc::new(crate::remote_client::AgentClient::default()),
        content: None,
        task_checkout: None,
    };
    let owner = RemoteAgentBackend::local_owner(
        fixture.config.clone().into(),
        fixture.state_dir.clone(),
        env!("CARGO_PKG_VERSION"),
    );
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let agent = remote_agent(&source).await.unwrap();
            assert!(!agent.has(content::CAPABILITY));
            assert!(!agent.has(TERMINAL_PREPARATION_CAPABILITY));
            let listing = list_remote(&source, &checkout, false).await.unwrap();
            assert!(
                listing
                    .entries
                    .iter()
                    .any(|entry| entry.name == "legacy.txt")
            );
            let file = read_remote(
                &source,
                &checkout.join("legacy.txt"),
                Some(pb::FileSignature::default()),
            )
            .await
            .unwrap();
            assert_eq!(file.bytes, b"legacy remote fixture");
            assert!(file.signature.is_none());

            let mut launch = AgentSessionLaunch {
                kind: "shell".into(),
                cwd: checkout.join("unavailable").to_str().unwrap().into(),
                command: Vec::new(),
                env: Vec::new(),
                cols: 80,
                rows: 24,
                adopt_codex_session_id: None,
                local_browser: false,
                ensure_workspace_docs: false,
                preparation: Some(TerminalPreparation {
                    fallback_cwd: Some(checkout.to_str().unwrap().into()),
                    shell: Some(TerminalShell {
                        shell: Some("/bin/sh".into()),
                        ..Default::default()
                    }),
                }),
            };
            let session = owner
                .start_managed_terminal_for(UID.into(), launch.clone(), "legacy-plain".into(), true)
                .await
                .unwrap();
            assert_eq!(Path::new(&session.cwd), checkout);
            let _ = owner.stop_session(session.session_id).await.unwrap();
            launch
                .preparation
                .as_mut()
                .unwrap()
                .shell
                .as_mut()
                .unwrap()
                .startup_command = Some("printf 'cannot silently drop this command'".into());
            let refused = owner
                .start_managed_terminal_for(UID.into(), launch, "legacy-scripted".into(), true)
                .await
                .unwrap_err();
            assert_eq!(refused.to_string(), content::UPDATE_AGENT);
        });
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

#[derive(Clone, Default)]
struct ContentPeer<const SERVICE: u8 = 0> {
    requests: Arc<Mutex<Vec<String>>>,
}

mod content_peer {
    use super::*;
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

    impl NamedService for ContentPeer<0> {
        const NAME: &'static str = pb::git_term_agent_server::SERVICE_NAME;
    }

    impl NamedService for ContentPeer<1> {
        const NAME: &'static str = pb::workspace_catalog_server::SERVICE_NAME;
    }

    impl NamedService for ContentPeer<2> {
        const NAME: &'static str = pb::artifacts_server::SERVICE_NAME;
    }

    impl<const SERVICE: u8> Service<http::Request<BoxBody>> for ContentPeer<SERVICE> {
        type Response = http::Response<BoxBody>;
        type Error = Infallible;
        type Future = BoxFuture<Self::Response, Self::Error>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: http::Request<BoxBody>) -> Self::Future {
            let service = self.clone();
            Box::pin(async move {
                let method = request.uri().path().rsplit('/').next().unwrap();
                service.requests.lock().unwrap().push(method.into());
                Ok(match method {
                    "Handshake" => {
                        Grpc::new(tonic::codec::ProstCodec::<
                            pb::HandshakeResponse,
                            pb::HandshakeRequest,
                        >::default())
                        .unary(service, request)
                        .await
                    }
                    "ReadFile" => {
                        Grpc::new(tonic::codec::ProstCodec::default())
                            .server_streaming(service, request)
                            .await
                    }
                    "ListHostRows" => {
                        Grpc::new(tonic::codec::ProstCodec::<
                            pb::CatalogHostRows,
                            pb::CatalogHostRowsRequest,
                        >::default())
                        .unary(service, request)
                        .await
                    }
                    "ResolveCheckout" => {
                        Grpc::new(tonic::codec::ProstCodec::<
                            pb::CatalogAdmission,
                            pb::CatalogResolveCheckoutRequest,
                        >::default())
                        .unary(service, request)
                        .await
                    }
                    "PrepareImage" => {
                        Grpc::new(tonic::codec::ProstCodec::<
                            pb::PrepareImageResponse,
                            pb::PrepareImageRequest,
                        >::default())
                        .apply_max_message_size_config(Some(31 * 1024 * 1024), None)
                        .unary(service, request)
                        .await
                    }
                    other => panic!("unexpected content RPC {other}"),
                })
            })
        }
    }

    impl<const SERVICE: u8> UnaryService<pb::HandshakeRequest> for ContentPeer<SERVICE> {
        type Response = pb::HandshakeResponse;
        type Future = Ready<Result<Response<Self::Response>, Status>>;

        fn call(&mut self, _: Request<pb::HandshakeRequest>) -> Self::Future {
            ready(Ok(Response::new(pb::HandshakeResponse {
                capabilities: vec![content::CAPABILITY.into()],
                ..Default::default()
            })))
        }
    }

    impl<const SERVICE: u8> UnaryService<pb::CatalogHostRowsRequest> for ContentPeer<SERVICE> {
        type Response = pb::CatalogHostRows;
        type Future = Ready<Result<Response<Self::Response>, Status>>;

        fn call(&mut self, _: Request<pb::CatalogHostRowsRequest>) -> Self::Future {
            ready(Ok(Response::new(pb::CatalogHostRows {
                catalog_id: "catalog".into(),
                rows: vec![pb::CatalogHostWorkspace {
                    workspace_uid: UID.into(),
                    root: "/fixture".into(),
                    ..Default::default()
                }],
                ..Default::default()
            })))
        }
    }

    impl<const SERVICE: u8> UnaryService<pb::CatalogResolveCheckoutRequest> for ContentPeer<SERVICE> {
        type Response = pb::CatalogAdmission;
        type Future = Ready<Result<Response<Self::Response>, Status>>;

        fn call(&mut self, request: Request<pb::CatalogResolveCheckoutRequest>) -> Self::Future {
            let request = request.into_inner();
            assert_eq!(
                (request.catalog_id.as_str(), request.cwd.as_str()),
                ("catalog", "/fixture")
            );
            ready(Ok(Response::new(pb::CatalogAdmission {
                workspace_uid: UID.into(),
                ..Default::default()
            })))
        }
    }

    impl<const SERVICE: u8> UnaryService<pb::PrepareImageRequest> for ContentPeer<SERVICE> {
        type Response = pb::PrepareImageResponse;
        type Future = Ready<Result<Response<Self::Response>, Status>>;

        fn call(&mut self, request: Request<pb::PrepareImageRequest>) -> Self::Future {
            let request = request.into_inner();
            assert_eq!(request.media_type, "image/png");
            assert_eq!(request.bytes[2], 2);
            assert_eq!(request.bytes.len(), 18 + 4 * 2048 * 3839);
            ready(Ok(Response::new(pb::PrepareImageResponse {
                media_type: "image/png".into(),
                data: "image from unary".into(),
            })))
        }
    }

    impl<const SERVICE: u8> ServerStreamingService<pb::ReadFileRequest> for ContentPeer<SERVICE> {
        type Response = pb::ReadFileChunk;
        type ResponseStream = std::pin::Pin<
            Box<dyn tokio_stream::Stream<Item = Result<Self::Response, Status>> + Send>,
        >;
        type Future = Ready<Result<Response<Self::ResponseStream>, Status>>;

        fn call(&mut self, request: Request<pb::ReadFileRequest>) -> Self::Future {
            use tokio_stream::StreamExt as _;
            assert_eq!(
                request
                    .metadata()
                    .get(gitterm_core::remote::metadata::STAGE8_CAPABILITY)
                    .unwrap(),
                "v1",
            );
            let request = request.into_inner();
            assert_eq!(request.workspace_uid, UID);
            assert!(request.path.is_empty());
            let mut data = b"example".to_vec();
            let stalls = request.relative_path == "endless.txt";
            if stalls {
                assert_eq!(request.max_bytes, 4);
                data = b"0123456789".to_vec();
            } else {
                assert_eq!(request.relative_path, "example.txt");
                assert_eq!(request.root_id, "task:remote-task");
            }
            let chunk = Ok(pb::ReadFileChunk {
                total_size: data.len() as u64,
                data,
                ..Default::default()
            });
            let stream = tokio_stream::iter([chunk]);
            let stream: Self::ResponseStream = if stalls {
                Box::pin(stream.chain(tokio_stream::pending()))
            } else {
                Box::pin(stream)
            };
            ready(Ok(Response::new(stream)))
        }
    }
}

async fn content_peer() -> (
    tempfile::TempDir,
    crate::find_sidebar::agent::Job<Result<(), tonic::transport::Error>>,
    RemoteSource,
    Arc<Mutex<Vec<String>>>,
) {
    use gitterm_core::remote::config::{RemoteAgentAuthConfig, RemoteAgentConfig};

    let temp = tempfile::tempdir().unwrap();
    let token = temp.path().canonicalize().unwrap().join("token");
    fs::write(&token, "disposable-content-peer").unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let job = crate::find_sidebar::agent::Job(tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(ContentPeer::<0> {
                requests: requests.clone(),
            })
            .add_service(ContentPeer::<1> {
                requests: requests.clone(),
            })
            .add_service(ContentPeer::<2> {
                requests: requests.clone(),
            })
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
    ));
    let source = RemoteSource {
        spec: crate::remote_client::source::Spec {
            remote: RemoteAgentConfig {
                id: "content-peer".into(),
                name: "Content peer".into(),
                endpoint,
                auth: RemoteAgentAuthConfig::Token {
                    token_ref: format!("file:{}", token.display()),
                },
                shell_command: None,
                session_commands: Default::default(),
            },
            workspace_id: "/fixture".into(),
            root: "/fixture".into(),
        },
        client: Arc::new(crate::remote_client::AgentClient::default()),
        content: Some(Arc::new(RemoteContent::new(&[content::CAPABILITY.into()]))),
        task_checkout: Some(("remote-task".into(), "/worktrees/checkout".into())),
    };
    (temp, job, source, requests)
}

#[gpui::test]
fn remote_viewer_rechecks_only_the_selected_file_when_its_link_recovers(cx: &mut TestAppContext) {
    let _cleanup = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    cx.update(gpui_component::init);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let (_temp, _job, remote, requests) = runtime.block_on(content_peer());
    let link = remote.content.as_ref().unwrap().clone();
    cx.update(|cx| {
        let health = crate::local_agent::lifecycle::HealthFixture::install(&runtime, cx);
        health.stopped(cx);
    });
    struct ViewerHarness;
    impl gpui::Render for ViewerHarness {
        fn render(
            &mut self,
            _: &mut gpui::Window,
            _: &mut gpui::Context<Self>,
        ) -> impl gpui::IntoElement {
            gpui::Empty
        }
    }
    let (_, cx) = cx.add_window_view(|_, _| ViewerHarness);
    let window_content =
        cx.update(|window, cx| cx.new(|cx| crate::content::window::ContentWindow::new(window, cx)));
    let wait = |cx: &mut gpui::VisualTestContext, condition: &dyn Fn(&App) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !cx.read(condition) {
            cx.executor().advance_clock(Duration::from_millis(40));
            cx.run_until_parked();
            assert!(Instant::now() < deadline, "remote viewer did not settle");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let reads = || {
        requests
            .lock()
            .unwrap()
            .iter()
            .filter(|method| *method == "ReadFile")
            .count()
    };
    for (id, pane) in [("background", 1), ("visible", 2)] {
        window_content.update_in(cx, |viewer, window, cx| {
            viewer.open(
                id.into(),
                crate::content::window::ContentRequest {
                    remote: Some(remote.clone()),
                    local: None,
                    root: "/worktrees/checkout".into(),
                    relative: "example.txt".into(),
                    workspace: 1,
                    pane,
                    dark: true,
                },
                window,
                cx,
            );
            viewer.select(Some(id.into()), cx);
        });
        wait(cx, &|cx| window_content.read(cx).document(id).is_some());
    }
    assert_eq!(reads(), 2);
    link.disconnect();
    wait(cx, &|cx| {
        window_content.read(cx).failure("visible") == Some(REMOTE_AGENT_DOWN)
    });
    assert!(cx.read(|cx| window_content.read(cx).failure("background").is_none()));
    link.connect(&[content::CAPABILITY.into()]);
    wait(cx, &|cx| {
        window_content.read(cx).failure("visible").is_none()
    });
    assert_eq!(reads(), 3);
    window_content.update(cx, |viewer, cx| {
        viewer.select(Some("background".into()), cx)
    });
    wait(cx, &|_| reads() == 4);
    assert!(cx.read(|cx| {
        window_content
            .read(cx)
            .action_reason("background", cx)
            .is_none()
    }));
}

#[tokio::test]
async fn remote_task_checkout_resolves_once_until_catalog_or_connection_changes() {
    let (_temp, _job, source, requests) = content_peer().await;
    let connection = source.content.as_ref().unwrap();
    connection.catalog_changed(true);
    let path = Path::new("/worktrees/checkout/example.txt");
    for _ in 0..2 {
        let result = read_remote(&source, path, None).await.unwrap();
        assert_eq!(result.bytes, b"example");
    }
    assert_eq!(
        std::mem::take(&mut *requests.lock().unwrap()),
        ["ListHostRows", "ResolveCheckout", "ReadFile", "ReadFile"],
    );
    connection.catalog_changed(true);
    read_remote(&source, path, None).await.unwrap();
    assert_eq!(
        std::mem::take(&mut *requests.lock().unwrap()),
        ["ListHostRows", "ResolveCheckout", "ReadFile"],
    );
    connection.disconnect();
    let reread = read_remote(&source, path, None).await.unwrap();
    assert_eq!(reread.bytes, b"example");
    assert_eq!(
        std::mem::take(&mut *requests.lock().unwrap()),
        ["Handshake", "ListHostRows", "ResolveCheckout", "ReadFile"],
    );
}

#[tokio::test]
async fn file_read_completes_at_the_client_limit_even_if_the_host_stalls() {
    let (_temp, _job, source, _) = content_peer().await;
    let mut client = remote_agent(&source)
        .await
        .unwrap()
        .content(false)
        .await
        .unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        client.read(pb::ReadFileRequest {
            workspace_uid: UID.into(),
            root_id: "workspace".into(),
            relative_path: "endless.txt".into(),
            max_bytes: 4,
            ..Default::default()
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.bytes, b"0123");
    assert!(result.truncated);
}

#[tokio::test]
async fn artifacts_only_host_accepts_unary_images_through_30_mib() {
    let (_temp, _job, source, requests) = content_peer().await;
    let agent = Agent {
        backend: source.client.backend(&source.spec.remote).unwrap(),
        capabilities: vec!["artifacts_v1".into()].into(),
    };
    let raster = |height| {
        let frame = image::Frame::new(image::RgbaImage::new(2048, height));
        gitterm_gpui_chat::ImageRaster::from_decoded(
            "image/png",
            Arc::new(gpui::RenderImage::new([frame])),
        )
        .unwrap()
    };
    assert_eq!(
        agent.prepare_image(raster(3839)).await.unwrap().data,
        "image from unary"
    );
    assert_eq!(
        agent.prepare_image(raster(3840)).await.unwrap_err(),
        content::UPDATE_AGENT
    );
    assert_eq!(*requests.lock().unwrap(), ["PrepareImage"]);
}

#[test]
fn a_truncated_local_image_distinguishes_an_old_agent_from_an_oversized_image() {
    use super::super::{Document, TextLook};
    let image_error = |total_size| {
        Document::from_agent(
            Path::new("photo.png"),
            FileBytes {
                bytes: vec![],
                total_size,
                truncated: true,
                signature: None,
                unchanged: false,
            },
            true,
            true,
            TextLook::standard(true),
        )
        .err()
        .unwrap()
    };
    assert_eq!(image_error(MAX_IMAGE_PREVIEW_BYTES), content::UPDATE_AGENT);
    assert_eq!(
        image_error(MAX_IMAGE_PREVIEW_BYTES + 1),
        "This image exceeds the 64 MiB preview limit."
    );
}

#[test]
fn large_local_text_keeps_the_pre_cutover_lossy_preview() {
    use super::super::{Document, TextLook};
    let root = tempfile::tempdir().unwrap();
    let path = Path::new("large.txt");
    let mut bytes = vec![b'x'; MAX_FULL_TEXT_LOAD_BYTES as usize + 1];
    bytes[5] = 0xff;
    fs::write(root.path().join(path), &bytes).unwrap();
    let original = Document::local_file(root.path(), path, true).unwrap();
    let total_size = bytes.len() as u64;
    bytes.truncate(MAX_FULL_TEXT_LOAD_BYTES as usize);
    let loaded = Document::from_agent(
        path,
        FileBytes {
            bytes,
            total_size,
            truncated: true,
            signature: None,
            unchanged: false,
        },
        true,
        true,
        TextLook::standard(true),
    )
    .unwrap();
    assert_eq!(loaded.text, original.text);
    assert_eq!(loaded.html(), original.html());
}
