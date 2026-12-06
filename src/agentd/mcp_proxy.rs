//! Stable authenticated loopback front for the app-owned MCP servers.
use std::sync::{Arc, Mutex};

use super::protocol::v6::TaskHostHello;
use hyper::service::{make_service_fn, service_fn};
use hyper::{Body, Client, Method, Request, Response, Server, StatusCode};

#[derive(Default)]
pub struct AppLink {
    pub hello: Mutex<Option<TaskHostHello>>,
}

pub struct McpProxy {
    pub endpoint: String,
    pub token: String,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for McpProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl McpProxy {
    pub fn start(machine: String, app: Arc<AppLink>) -> Result<Self, String> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("bind agent MCP proxy: {e}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("configure agent MCP proxy: {e}"))?;
        let endpoint = format!(
            "http://{}",
            listener.local_addr().map_err(|e| e.to_string())?
        );
        let token = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let auth = token.clone();
        let server = Server::from_tcp(listener).map_err(|e| format!("agent MCP proxy: {e}"))?;
        let client = Client::new(); // Direct HTTP, no redirects or environment proxy lookup.
        let task = tokio::spawn(async move {
            let service = make_service_fn(move |_| {
                let (app, auth, machine, client) =
                    (app.clone(), auth.clone(), machine.clone(), client.clone());
                async move {
                    Ok::<_, std::convert::Infallible>(service_fn(move |request| {
                        forward(
                            request,
                            app.clone(),
                            auth.clone(),
                            machine.clone(),
                            client.clone(),
                        )
                    }))
                }
            });
            if let Err(error) = server.serve(service).await {
                eprintln!("[agent] MCP proxy stopped: {error}");
            }
        });
        Ok(Self {
            endpoint,
            token,
            task,
        })
    }
}

// Preserve the gRPC status code for the link RPC.
#[allow(clippy::result_large_err)]
pub fn validate_hello(hello: &TaskHostHello) -> Result<(), tonic::Status> {
    for (url, token) in [
        (&hello.task_mcp_url, &hello.task_mcp_token),
        (&hello.browser_mcp_url, &hello.browser_mcp_token),
    ] {
        let parsed = url::Url::parse(url)
            .map_err(|_| tonic::Status::invalid_argument("invalid MCP backend URL"))?;
        let loopback = parsed
            .host_str()
            .and_then(|host| {
                host.trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .ok()
            })
            .is_some_and(|ip| ip.is_loopback());
        if parsed.scheme() != "http"
            || !loopback
            || parsed.path() != "/mcp"
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
            || token.is_empty()
        {
            return Err(tonic::Status::invalid_argument(
                "MCP backend must be loopback http /mcp with a bearer token",
            ));
        }
    }
    Ok(())
}
fn error(status: StatusCode, message: &str) -> Response<Body> {
    Response::builder().status(status).header("content-type", "application/json")
        .body(Body::from(serde_json::json!({"jsonrpc":"2.0","id":null,"error":{"code":-32000,"message":message}}).to_string())).unwrap()
}
async fn forward(
    mut request: Request<Body>,
    app: Arc<AppLink>,
    token: String,
    machine: String,
    client: Client<hyper::client::HttpConnector>,
) -> Result<Response<Body>, std::convert::Infallible> {
    if request
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        != Some(format!("Bearer {token}").as_str())
    {
        return Ok(error(StatusCode::UNAUTHORIZED, "invalid agent MCP bearer"));
    }
    if !matches!(
        *request.method(),
        Method::POST | Method::GET | Method::DELETE
    ) {
        return Ok(error(
            StatusCode::METHOD_NOT_ALLOWED,
            "MCP supports POST, GET and DELETE",
        ));
    }
    let backend = {
        let link = app.hello.lock().expect("app link poisoned");
        link.as_ref().map(|hello| match request.uri().path() {
            "/tasks/mcp" => Some((hello.task_mcp_url.clone(), hello.task_mcp_token.clone())),
            "/browser/mcp" => Some((
                hello.browser_mcp_url.clone(),
                hello.browser_mcp_token.clone(),
            )),
            _ => None,
        })
    };
    let (url, bearer) = match backend {
        None => {
            return Ok(error(
                StatusCode::SERVICE_UNAVAILABLE,
                &format!("GitTerm app is closed on {machine}"),
            ))
        }
        Some(None) => return Ok(error(StatusCode::NOT_FOUND, "unknown MCP endpoint")),
        Some(Some(backend)) => backend,
    };
    let uri = match request.uri().query() {
        Some(query) => format!("{url}?{query}"),
        None => url,
    };
    *request.uri_mut() = match uri.parse() {
        Ok(uri) => uri,
        Err(_) => {
            return Ok(error(
                StatusCode::BAD_GATEWAY,
                "invalid linked MCP endpoint",
            ))
        }
    };
    request.headers_mut().remove("host");
    request.headers_mut().remove("connection");
    request.headers_mut().insert(
        "authorization",
        match format!("Bearer {bearer}").parse() {
            Ok(value) => value,
            Err(_) => {
                return Ok(error(
                    StatusCode::BAD_GATEWAY,
                    "invalid linked MCP credential",
                ))
            }
        },
    );
    Ok(match client.request(request).await {
        Ok(response) => response, // Includes Mcp-Session-Id and backend 404 for a stale session.
        Err(_) => error(
            StatusCode::BAD_GATEWAY,
            &format!("GitTerm app MCP is unavailable on {machine}"),
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn hello(url: &str) -> TaskHostHello {
        TaskHostHello {
            task_mcp_url: url.into(),
            task_mcp_token: "backend-secret".into(),
            browser_mcp_url: url.into(),
            browser_mcp_token: "backend-secret".into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn forwards_methods_bearer_caller_and_session_id_and_closed_error() {
        let backend = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", backend.local_addr().unwrap());
        backend.set_nonblocking(true).unwrap();
        let task = tokio::spawn(Server::from_tcp(backend).unwrap().serve(make_service_fn(
            |_| async {
                Ok::<_, std::convert::Infallible>(service_fn(|request: Request<Body>| async move {
                    assert_eq!(request.uri(), "/mcp?caller=chat%2Fuid");
                    assert_eq!(request.headers()["authorization"], "Bearer backend-secret");
                    assert_eq!(request.headers()["mcp-session-id"], "session-one");
                    Ok::<_, std::convert::Infallible>(
                        Response::builder()
                            .header("mcp-session-id", "session-two")
                            .body(Body::from(request.method().to_string()))
                            .unwrap(),
                    )
                }))
            },
        )));
        let app = Arc::new(AppLink::default());
        *app.hello.lock().unwrap() = Some(hello(&url));
        let proxy = McpProxy::start("fixture-mac".into(), app.clone()).unwrap();
        let client = Client::new();
        for method in [Method::POST, Method::GET, Method::DELETE] {
            let response = client
                .request(
                    Request::builder()
                        .method(method.clone())
                        .uri(format!("{}/tasks/mcp?caller=chat%2Fuid", proxy.endpoint))
                        .header("authorization", format!("Bearer {}", proxy.token))
                        .header("mcp-session-id", "session-one")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.headers()["mcp-session-id"], "session-two");
            assert_eq!(
                hyper::body::to_bytes(response).await.unwrap(),
                method.as_str()
            );
        }
        *app.hello.lock().unwrap() = None;
        let response = client
            .request(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("{}/tasks/mcp", proxy.endpoint))
                    .header("authorization", format!("Bearer {}", proxy.token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            String::from_utf8(hyper::body::to_bytes(response).await.unwrap().to_vec())
                .unwrap()
                .contains("GitTerm app is closed on fixture-mac")
        );
        task.abort();
    }

    #[test]
    fn rejects_non_loopback_backend_and_credential_in_url() {
        for url in [
            "http://example.com/mcp",
            "https://127.0.0.1/mcp",
            "http://user@127.0.0.1/mcp",
            "http://127.0.0.1/mcp?caller=x",
        ] {
            assert!(validate_hello(&hello(url)).is_err());
        }
        assert!(validate_hello(&hello("http://127.0.0.1:123/mcp")).is_ok());
    }

    fn task_backend() -> (
        gitterm_core::task_mcp::TaskMcpConnection,
        tokio::task::JoinHandle<Result<(), String>>,
        tokio::task::JoinHandle<()>,
    ) {
        let (commands, mut requests) = gitterm_core::task_commands::runtime::command_channel();
        let (connection, server) = gitterm_core::task_mcp::prepare_on(
            gitterm_core::loopback::ListenerBind::LoopbackEphemeral,
            "backend-secret".into(),
            commands,
            Arc::new(|_| Box::pin(async { Err("unused".into()) })),
            "spike",
        )
        .unwrap();
        let bridge = tokio::spawn(async move {
            while let Some(request) = requests.recv().await {
                request
                    .reply
                    .send(Ok(json!({"tasks":[], "spike":"backend reached"})));
            }
        });
        (connection, tokio::spawn(server.run()), bridge)
    }

    /// Explicit real-client spike, never part of the ordinary test gate.
    #[tokio::test]
    #[ignore = "runs a real Claude client against disposable app task MCP servers"]
    async fn claude_backend_restart_spike() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let cwd = tempfile::tempdir().unwrap();
        let app = Arc::new(AppLink::default());
        let (connection, server, bridge) = task_backend();
        *app.hello.lock().unwrap() = Some(hello(connection.endpoint()));
        let proxy = McpProxy::start("spike".into(), app.clone()).unwrap();
        let config = json!({"mcpServers":{"gitterm_tasks":{"type":"http","url":format!("{}/tasks/mcp?caller=spike",proxy.endpoint),"headers":{"Authorization":"Bearer ${GITTERM_V6_AGENT_MCP_TOKEN}"}}}});
        let mut child = tokio::process::Command::new(
            gitterm_core::harness::local_launch::resolve_claude_program().unwrap(),
        )
        .args([
            "-p",
            "--verbose",
            "--output-format",
            "stream-json",
            "--input-format",
            "stream-json",
            "--model",
            "haiku",
            "--strict-mcp-config",
            "--no-chrome",
            "--allowedTools=mcp__gitterm_tasks__task_list",
        ])
        .arg(format!("--mcp-config={config}"))
        .env("GITTERM_V6_AGENT_MCP_TOKEN", &proxy.token)
        .env_remove("CLAUDECODE")
        .current_dir(cwd.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        async fn turn(
            input: &mut tokio::process::ChildStdin,
            lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
        ) -> Vec<serde_json::Value> {
            let prompt = json!({"type":"user","message":{"role":"user","content":"Call the gitterm_tasks task_list tool exactly once with {}. Do not use any other tools. Report the returned spike field."}});
            input
                .write_all(format!("{prompt}\n").as_bytes())
                .await
                .unwrap();
            let mut frames = Vec::new();
            loop {
                let line =
                    tokio::time::timeout(std::time::Duration::from_secs(60), lines.next_line())
                        .await
                        .unwrap()
                        .unwrap()
                        .expect("Claude exited before result");
                if let Ok(frame) = serde_json::from_str::<serde_json::Value>(&line) {
                    let done = frame["type"] == "result";
                    frames.push(frame);
                    if done {
                        return frames;
                    }
                }
            }
        }
        let first = turn(&mut input, &mut lines).await;
        assert!(
            first
                .iter()
                .any(|v| v.to_string().contains("backend reached")),
            "first tool did not reach backend"
        );
        drop(connection);
        server.abort();
        bridge.abort();
        let (connection, server, bridge) = task_backend();
        *app.hello.lock().unwrap() = Some(hello(connection.endpoint()));
        let second = turn(&mut input, &mut lines).await;
        let recovered = second
            .iter()
            .any(|v| v.to_string().contains("backend reached") && v["type"] == "user");
        println!("Claude MCP backend restart recovered via passthrough: {recovered}");
        for frame in second {
            if frame["type"] == "user" || frame["type"] == "result" {
                println!("{frame}");
            }
        }
        drop(input);
        child.kill().await.unwrap();
        drop(connection);
        server.abort();
        bridge.abort();
    }
}
