use super::*;
use crate::agentd::{
    protocol::v6::{terminal_logs_client::TerminalLogsClient, TerminalArea, TerminalPlacement},
    server::serve_bound,
    stage4::rpc_tests::fixture_with,
};
use hyper::{body, Client};
use render::{Replay, Resize, LOG_BYTES};

fn get(uri: &str) -> Request<Body> {
    Request::get(uri).body(Body::empty()).unwrap()
}

async fn request(request: Request<Body>) -> (StatusCode, hyper::HeaderMap, String) {
    let response = Client::new().request(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let body = body::to_bytes(body).await.unwrap();
    (
        parts.status,
        parts.headers,
        String::from_utf8(body.to_vec()).unwrap(),
    )
}

fn main_tab(title: &str) -> TerminalPlacement {
    TerminalPlacement {
        area: TerminalArea::Main.into(),
        tab_title: title.into(),
    }
}

async fn start() -> (Arc<SessionManager>, Arc<State>, Option<Listener>, String) {
    let sessions = Arc::new(SessionManager::default());
    let state = State::new(sessions.clone()).unwrap();
    let listener = state.listen().await.unwrap();
    let url = state.url.read().unwrap().clone().unwrap();
    (sessions, state, Some(listener), url)
}

#[tokio::test]
async fn terminal_logs_on_request() {
    let (sessions, state, mut listener, url) = start().await;
    let handle = sessions.log_test_session("catalog", main_tab("Main"), true, false);
    sessions.log_test_session(
        "bottom",
        TerminalPlacement {
            area: TerminalArea::Bottom.into(),
            tab_title: "Bottom".into(),
        },
        true,
        false,
    );
    sessions.log_test_session("unadmitted", main_tab("Outside"), false, false);
    sessions.log_test_session("worker", main_tab("Task tab"), false, true);
    for _ in 0..33 {
        handle.log_test_write(&b"<&>>\r\n".repeat(10_000));
    }
    handle.log_test_write(b"displayed text\r\n");
    assert_eq!(state.rendered.load(Ordering::Relaxed), 0);
    let index = request(get(&url)).await;
    assert_eq!(index.0, StatusCode::OK);
    assert!(index.2.contains("Main"));
    assert!(!index.2.contains("fixture-checkout"));
    assert!(index.2.contains("fixture-task-folder"));
    assert!(!index.2.contains("Bottom") && !index.2.contains("Outside"));
    assert_eq!(state.rendered.load(Ordering::Relaxed), 0);
    let page = request(get(&format!("{url}s/catalog"))).await;
    assert_eq!(page.0, StatusCode::OK);
    assert!(page.2.len() <= LOG_BYTES);
    assert!(page.2.contains("Older terminal output was dropped."));
    assert!(page.2.contains("displayed text"));
    assert_eq!(state.rendered.load(Ordering::Relaxed), 1);

    let replacement = State::new(sessions.clone()).unwrap();
    let old_token = URL_SAFE_NO_PAD.encode(state.token);
    assert_ne!(replacement.token, state.token);
    state.stop(&mut listener).await;
    assert!(state.url.read().unwrap().is_none());
    assert!(Client::new().request(get(&url)).await.is_err());
    let mut replacement_listener = Some(replacement.listen().await.unwrap());
    let replacement_url = replacement.url.read().unwrap().clone().unwrap();
    let stale = replacement_url.replace(&URL_SAFE_NO_PAD.encode(replacement.token), &old_token);
    assert_eq!(request(get(&stale)).await.0, StatusCode::NOT_FOUND);
    replacement.stop(&mut replacement_listener).await;
}

#[tokio::test]
async fn terminal_log_index_links_use_one_path_segment() {
    let (sessions, state, mut listener, url) = start().await;
    let handle = sessions.log_test_session("a b+c%d/e", main_tab("Special ID"), true, false);
    handle.log_test_write(b"linked terminal output\r\n");
    let (_, _, index) = request(get(&url)).await;
    let link = "s/a%20b%2Bc%25d%2Fe";
    assert!(index.contains(&format!("href=\"{link}\"")));
    let (status, _, page) = request(get(&format!("{url}{link}"))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("linked terminal output"));
    state.stop(&mut listener).await;
}

#[tokio::test]
async fn terminal_logs_hardening() {
    const CAPTURE: &str = "GITTERM_STAGE8_LOG_CAPTURE";
    let Some(token_file) = std::env::var_os(CAPTURE) else {
        let fixture = tempfile::tempdir().unwrap();
        let token_file = fixture.path().join("capability");
        let output = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "agentd::terminal_logs::tests::terminal_logs_hardening",
                "--nocapture",
            ])
            .env(CAPTURE, &token_file)
            .output()
            .await
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let token = std::fs::read_to_string(token_file).unwrap();
        assert!(
            !stdout.contains(&token) && !stderr.contains(&token),
            "capability URL in diagnostics"
        );
        assert!(output.status.success(), "{stdout}\n{stderr}");
        assert!(stdout.contains("1 passed"));
        return;
    };
    let (sessions, state, mut listener, url) = start().await;
    std::fs::write(token_file, URL_SAFE_NO_PAD.encode(state.token)).unwrap();
    let handle = sessions.log_test_session("catalog", main_tab("<script>"), true, false);
    handle.log_test_write(b"</pre><script>Do not run</script>\r\n");
    let port = url.parse::<hyper::Uri>().unwrap().port_u16().unwrap();
    let base = format!("http://127.0.0.1:{port}");
    let mut wrong = state.token;
    wrong[31] ^= 1;
    let wrong = URL_SAFE_NO_PAD.encode(wrong);
    let unknown = Request::get(format!("{url}other"))
        .body(Body::empty())
        .unwrap();
    let foreign_host = Request::get(&url)
        .header(header::HOST, "outside.invalid")
        .body(Body::empty())
        .unwrap();
    let anonymous = [
        get(&format!("{base}/")),
        get(&format!("{base}/short/")),
        get(&format!("{base}/{wrong}/")),
        unknown,
        foreign_host,
        get(&format!("{url}s/missing")),
    ];
    for probe in anonymous {
        let (status, headers, body) = request(probe).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.is_empty());
        assert_security_headers(&headers, &state);
    }
    let non_loopback = state
        .respond(
            Request::get(&url)
                .header(HOST, format!("127.0.0.1:{port}"))
                .body(Body::empty())
                .unwrap(),
            "192.0.2.1:5000".parse().unwrap(),
            &[format!("127.0.0.1:{port}"), format!("localhost:{port}")],
            &CancellationToken::new(),
        )
        .await;
    assert_eq!(non_loopback.status(), StatusCode::NOT_FOUND);
    for method in [Method::POST, Method::OPTIONS] {
        let (status, headers, body) = request(
            Request::builder()
                .method(method)
                .uri(&url)
                .header(header::ORIGIN, "https://outside.invalid")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
        assert!(body.is_empty());
        assert!(!headers.contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
        assert_security_headers(&headers, &state);
    }
    let session = format!("{url}s/catalog");
    let (status, headers, html) = request(get(&session)).await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers, &state);
    assert!(html.contains("&lt;script&gt;"));
    assert!(html.contains("&lt;/pre&gt;&lt;script&gt;Do not run&lt;/script&gt;"));
    assert!(!html.contains("</pre><script>Do not run"));
    let (status, response, body) =
        request(Request::head(&session).body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
    assert_eq!(response[header::CONTENT_LENGTH], html.len().to_string());
    assert_security_headers(&response, &state);

    if std::env::var_os("GITTERM_STAGE8_LOG_PAGE_TEST").is_some() {
        let result = tokio::process::Command::new("node")
            .arg("tests/html_render_chrome.mjs")
            .env("GITTERM_V6_TERMINAL_LOG_TEST_URL", &session)
            .status()
            .await
            .unwrap();
        assert!(result.success());
    }
    state.stop(&mut listener).await;
}

fn assert_security_headers(headers: &hyper::HeaderMap, state: &State) {
    assert_eq!(headers[header::REFERRER_POLICY], "no-referrer");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(headers[header::CONTENT_SECURITY_POLICY], state.csp);
    assert!(state.csp.to_str().unwrap().contains("default-src 'none'"));
    assert!(!state.csp.to_str().unwrap().contains("unsafe-inline"));
}

#[tokio::test]
async fn terminal_logs_idle_zero() {
    let fixture = fixture_with(br#"{"terminal_log_mirroring_enabled":true}"#, false).await;
    let sessions = Arc::new(SessionManager::default());
    let state = State::new(sessions.clone()).unwrap();
    for i in 0..70 {
        sessions.log_test_session(&format!("fixture-{i}"), main_tab("Terminal"), true, false);
    }
    let stopping = CancellationToken::new();
    let job = tokio::spawn(state.clone().run(
        fixture.services.host.subscribe_to_host_settings(),
        stopping.clone(),
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while state.url.read().unwrap().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(sessions.log_index().len(), 70);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(600)).await;
    assert_eq!(state.rendered.load(Ordering::Relaxed), 0);
    stopping.cancel();
    job.await.unwrap();
    assert!(state.url.read().unwrap().is_none());
    assert!(sessions.log_index().is_empty());
}

#[tokio::test]
async fn stopping_logs_aborts_a_connection_that_does_not_read() {
    let (sessions, state, mut listener, url) = start().await;
    let handle = sessions.log_test_session("catalog", main_tab("Main"), true, false);
    handle.log_test_write(&b"stalled response\r\n".repeat(500));
    let session: hyper::Uri = format!("{url}s/catalog").parse().unwrap();
    let host = session.authority().unwrap().as_str();
    let socket = tokio::net::TcpStream::connect(host).await.unwrap();
    // Keep the write unfinished regardless of the loopback socket buffers.
    // The client never consumes the body or returns HTTP/2 flow-control credit.
    let (mut client, connection) = hyper::client::conn::Builder::new()
        .http2_only(true)
        .http2_initial_stream_window_size(1024)
        .handshake(socket)
        .await
        .unwrap();
    let connection = tokio::spawn(connection);
    let response = tokio::time::timeout(
        Duration::from_secs(10),
        client.send_request(
            Request::get(&session)
                .header(HOST, host)
                .body(Body::empty())
                .unwrap(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response.headers()[header::CONTENT_LENGTH]
            .to_str()
            .unwrap()
            .parse::<usize>()
            .unwrap()
            > 1024
    );

    let aborting = listener.as_ref().unwrap().aborting.clone();
    tokio::time::pause();
    let started = tokio::time::Instant::now();
    tokio::time::timeout(
        STOP_TIMEOUT + Duration::from_secs(1),
        state.stop(&mut listener),
    )
    .await
    .expect("stalled reader prevented listener shutdown");
    assert!(
        aborting.is_cancelled(),
        "the stalled response must reach the abort path"
    );
    assert!(started.elapsed() <= STOP_TIMEOUT + Duration::from_millis(1));
    assert!(state.url.read().unwrap().is_none());
    assert!(sessions.log_index().is_empty());

    tokio::time::resume();
    let result = tokio::time::timeout(Duration::from_secs(5), body::to_bytes(response.into_body()))
        .await
        .expect("aborted connection still open");
    assert!(result.is_err(), "the stalled response finished after abort");
    let _ = tokio::time::timeout(Duration::from_secs(5), connection)
        .await
        .expect("connection task did not exit after shutdown")
        .unwrap();
}

#[tokio::test]
async fn terminal_log_render_queue_is_bounded() {
    let (sessions, state, mut listener, url) = start().await;
    assert_eq!(state.renders.available_permits(), 2);
    assert_eq!(state.waiting.available_permits(), 8);
    let handle = sessions.log_test_session("catalog", main_tab("Main"), true, false);
    let held = handle.log_render_lane().acquire_owned().await.unwrap();
    let occupied = state.renders.clone().acquire_many_owned(2).await.unwrap();
    let session = format!("{url}s/catalog");
    let requests: Vec<_> = (0..8)
        .map(|_| {
            let session = session.clone();
            tokio::spawn(async move { request(get(&session)).await.0 })
        })
        .collect();
    tokio::time::timeout(Duration::from_secs(10), async {
        while state.waiting.available_permits() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        request(get(&session)).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(request(get(&url)).await.0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(state.rendered.load(Ordering::Relaxed), 0);
    drop(held);
    drop(occupied);
    for request in requests {
        assert_eq!(request.await.unwrap(), StatusCode::OK);
    }
    state.stop(&mut listener).await;
}

#[test]
fn replay_seeds_screen_and_uses_byte_offset_resizes_and_history_limit() {
    let alternate = Replay {
        bytes: b"partial\r\nalternate-only\r\n\x1b[?1049lnormal-only\r\n".to_vec(),
        offset: 100,
        resize: vec![Resize {
            offset: 0,
            cols: 20,
            rows: 4,
        }],
        alternate: false,
    }
    .render(10_000);
    assert!(alternate.dropped);
    assert!(!alternate.text.contains("partial") && !alternate.text.contains("alternate-only"));
    assert!(alternate.text.contains("normal-only"));

    let truncated = Replay {
        bytes: b"partial\r\nkeep".to_vec(),
        offset: 100,
        resize: vec![],
        alternate: false,
    }
    .render(25);
    assert!(truncated.dropped);
    assert!(!truncated.text.contains("partial"));
    assert!(truncated.text.contains("keep"));

    let resize = Replay {
        bytes: b"heading\r\nabcdef\rzzz".to_vec(),
        offset: 0,
        resize: vec![
            Resize {
                offset: 0,
                cols: 20,
                rows: 4,
            },
            Resize {
                offset: 9,
                cols: 4,
                rows: 4,
            },
        ],
        alternate: false,
    }
    .render(25);
    assert!(resize.text.contains("abcdzzz"), "{}", resize.text);
    assert!(!resize.text.contains("zzzdef"));

    let bytes = b"\x1b[1;72H!\r\n";
    let missing_resize_prefix = Replay {
        bytes: bytes.to_vec(),
        offset: 0,
        resize: vec![Resize {
            offset: bytes.len() as u64,
            cols: 12,
            rows: 4,
        }],
        alternate: false,
    }
    .render(25);
    assert!(missing_resize_prefix.text.starts_with("           !"));
    assert!(!missing_resize_prefix.dropped);

    let bytes = b"one\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix\r\n";
    let replay = Replay {
        bytes: bytes.to_vec(),
        offset: 0,
        resize: vec![
            Resize {
                offset: 0,
                cols: 20,
                rows: 4,
            },
            Resize {
                offset: 10,
                cols: 5,
                rows: 2,
            },
        ],
        alternate: false,
    }
    .render(1);
    assert!(replay.dropped);
    assert!(!replay.text.contains("one"));
    assert!(replay.text.contains("six"));
    let page = page::session(
        "fixture",
        render::Rendered {
            text: "a<&界".repeat(LOG_BYTES / 4),
            dropped: false,
        },
    );
    assert!(page.len() <= LOG_BYTES && page.len() > LOG_BYTES - 10);
    assert!(page.contains("Older terminal output was dropped."));
}

#[tokio::test]
async fn open_terminal_logs_is_owner_only_and_follows_host_settings() {
    let fixture = fixture_with(br#"{"terminal_log_mirroring_enabled":true}"#, false).await;
    let root = fixture.services.host.root();
    let mut agent = GitTermAgentService::new("fixture".into())
        .with_local_host(root, "fixture-owner".into())
        .unwrap()
        .with_stage4_fixture(fixture.services.clone(), None);
    let state = agent.install_terminal_logs().unwrap();
    let stop = CancellationToken::new();
    let settings = fixture.services.host.subscribe_to_host_settings();
    let store = fixture.services.host.host_settings().unwrap();
    let handle = tokio::spawn(state.clone().run(settings, stop.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let rpc = tokio::spawn(async move {
        serve_bound(
            agent,
            Arc::new("fixture-shared".into()),
            Arc::new("fixture-owner".into()),
            listener,
        )
        .await
        .unwrap();
    });
    let mut client = TerminalLogsClient::connect(endpoint).await.unwrap();
    let request = |token| {
        let mut r = tonic::Request::new(OpenTerminalLogsRequest {});
        r.metadata_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        r
    };
    let error = client
        .open_terminal_logs(request("fixture-shared"))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::PermissionDenied);
    for token in ["fixture-phone", "fixture-mcp"] {
        let error = client.open_terminal_logs(request(token)).await.unwrap_err();
        assert_eq!(error.code(), tonic::Code::Unauthenticated);
    }
    let url = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(response) = client.open_terminal_logs(request("fixture-owner")).await {
                break response.into_inner().url;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(super::tests::request(get(&url)).await.0, StatusCode::OK);
    assert_eq!(state.scrollback.load(Ordering::Relaxed), 10_000);
    let group = store
        .snapshot()
        .groups
        .iter()
        .find(|group| group.name == "terminal_log_mirroring_enabled")
        .unwrap()
        .clone();
    store
        .patch(
            "toggle",
            &[crate::agentd::stage4::store::GroupPatch {
                group: group.name,
                expected_revision: group.revision,
                value: serde_json::Value::Bool(false),
            }],
        )
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while Client::new().request(get(&url)).await.is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        client
            .open_terminal_logs(request("fixture-owner"))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::FailedPrecondition
    );
    stop.cancel();
    handle.await.unwrap();
    rpc.abort();
}

#[tokio::test]
async fn terminal_log_placement_flows_through_launch_and_attach() {
    use crate::agentd::{
        protocol::v6::{
            git_term_agent_client::GitTermAgentClient, terminal_input, AttachRequest,
            StartSessionRequest, StopSessionRequest, TerminalInput,
        },
        server::tests::{catalog_capable, workspace_test_service},
    };
    use gitterm_core::remote::catalog::WORKSPACE_UID_SELECTOR;

    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let workspace = root.join("fixture-checkout");
    std::fs::create_dir(&workspace).unwrap();
    let source = root.join("desktop");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(
        source.join("workspaces.json"),
        serde_json::json!({"active_workspace": 0, "workspaces": [{
            "workspace_uid": "fixture-workspace", "name": "Fixture", "abbrev": "F",
            "color": "blue", "dir": workspace, "tabs": []
        }]})
        .to_string(),
    )
    .unwrap();
    let agent = GitTermAgentService::new("fixture".into())
        .with_local_host(&root, "fixture-owner".into())
        .unwrap();
    let mut agent = workspace_test_service(agent, &source).await;
    let state = agent.install_terminal_logs().unwrap();
    let mut log_listener = Some(state.listen().await.unwrap());
    let rpc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", rpc_listener.local_addr().unwrap());
    let rpc = tokio::spawn(async move {
        serve_bound(
            agent,
            Arc::new("fixture-shared".into()),
            Arc::new("fixture-owner".into()),
            rpc_listener,
        )
        .await
        .unwrap();
    });
    let mut client = GitTermAgentClient::connect(endpoint.clone()).await.unwrap();
    fn authorize<T>(mut request: tonic::Request<T>) -> tonic::Request<T> {
        request
            .metadata_mut()
            .insert("authorization", "Bearer fixture-owner".parse().unwrap());
        request
    }
    let mut start = authorize(catalog_capable(StartSessionRequest {
        workspace_id: "fixture-workspace".into(),
        cwd: workspace.to_str().unwrap().into(),
        kind: "shell".into(),
        command: vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf 'retained after detach\n'; read line".into(),
        ],
        cols: 80,
        rows: 24,
        placement: Some(main_tab("Main terminal")),
        ..Default::default()
    }));
    start
        .metadata_mut()
        .insert(WORKSPACE_UID_SELECTOR, "1".parse().unwrap());
    let mut shared_start = tonic::Request::new(start.get_ref().clone());
    *shared_start.metadata_mut() = start.metadata().clone();
    shared_start
        .metadata_mut()
        .insert("authorization", "Bearer fixture-shared".parse().unwrap());
    let shared_id = client
        .start_session(shared_start)
        .await
        .unwrap()
        .into_inner()
        .session_id;
    assert!(state.sessions.log_index().is_empty());
    let session = client.start_session(start).await.unwrap().into_inner();
    let id = session.session_id;
    assert_eq!(
        state.sessions.log_index(),
        [(id.clone(), "Main terminal".into())]
    );
    let attach = |placement| {
        authorize(tonic::Request::new(tokio_stream::iter([TerminalInput {
            input: Some(terminal_input::Input::Attach(AttachRequest {
                session_id: id.clone(),
                safe_replay: true,
                placement,
                ..Default::default()
            })),
        }])))
    };
    let bottom = TerminalPlacement {
        area: TerminalArea::Bottom.into(),
        tab_title: "Bottom terminal".into(),
    };
    let mut shared_attach = attach(Some(bottom.clone()));
    shared_attach
        .metadata_mut()
        .insert("authorization", "Bearer fixture-shared".parse().unwrap());
    drop(client.attach_terminal(shared_attach).await.unwrap());
    assert_eq!(
        state.sessions.log_index(),
        [(id.clone(), "Main terminal".into())]
    );
    drop(client.attach_terminal(attach(Some(bottom))).await.unwrap());
    assert!(state.sessions.log_session(&id).is_none());
    drop(client.attach_terminal(attach(None)).await.unwrap());
    assert!(state.sessions.log_session(&id).is_none());
    drop(
        client
            .attach_terminal(attach(Some(main_tab("Restored"))))
            .await
            .unwrap(),
    );
    assert_eq!(
        state.sessions.log_index(),
        [(id.clone(), "Restored".into())]
    );
    drop(client);
    let url = state.url.read().unwrap().clone().unwrap();
    assert!(request(get(&url)).await.2.contains("Restored"));
    let page = format!("{url}s/{id}");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (status, _, body) = request(get(&page)).await;
            assert_eq!(status, StatusCode::OK);
            if body.contains("retained after detach") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("terminal logs remained readable with no desktop attachment");
    // A fresh attachment can still write to the same running PTY.
    let mut client = GitTermAgentClient::connect(endpoint).await.unwrap();
    let (input, requests) = tokio::sync::mpsc::channel(2);
    input
        .try_send(TerminalInput {
            input: Some(terminal_input::Input::Attach(AttachRequest {
                session_id: id.clone(),
                safe_replay: true,
                ..Default::default()
            })),
        })
        .unwrap();
    input
        .try_send(TerminalInput {
            input: Some(terminal_input::Input::Data(b"continue\r".to_vec())),
        })
        .unwrap();
    let mut stream = client
        .attach_terminal(authorize(tonic::Request::new(
            tokio_stream::wrappers::ReceiverStream::new(requests),
        )))
        .await
        .unwrap()
        .into_inner();
    tokio::time::timeout(Duration::from_secs(5), async {
        use crate::agentd::protocol::v6::terminal_output;
        loop {
            let event = stream
                .message()
                .await
                .unwrap()
                .expect("PTY exit after reattach");
            if let Some(terminal_output::Output::Exited(exit)) = event.output {
                assert_eq!(exit.exit_code, 0);
                break;
            }
        }
    })
    .await
    .unwrap();
    drop(input);
    drop(stream);
    client
        .stop_session(authorize(tonic::Request::new(StopSessionRequest {
            session_id: id,
        })))
        .await
        .unwrap();
    client
        .stop_session(authorize(tonic::Request::new(StopSessionRequest {
            session_id: shared_id,
        })))
        .await
        .unwrap();
    state.stop(&mut log_listener).await;
    rpc.abort();
}
