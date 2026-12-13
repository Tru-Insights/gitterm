//! Stable authenticated loopback front for the agent's MCP servers.
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use super::protocol::v6::TaskHostHello;
use hyper::service::{make_service_fn, service_fn};
use hyper::{Body, Client, Method, Request, Response, Server, StatusCode};

#[derive(Default)]
pub struct AppLink {
    pub state: Mutex<AppConnection>,
    pub tasks: Mutex<Option<OwnedTasks>>,
    pub browser: Mutex<Option<(String, String)>>,
}
pub struct OwnedTasks {
    pub url: String,
    pub token: String,
    pub callers: Arc<dyn gitterm_core::task_host::exec::CallerFacts>,
}
#[derive(Default)]
pub struct AppConnection {
    pub hello: Option<TaskHostHello>,
    pub ready: bool,
    pub accepted: HashSet<String>,
    pub panes: Vec<super::protocol::v6::PaneChat>,
    pub browser_callers: HashMap<String, u64>,
    pub browser_generation: u64,
    pub link_generation: String,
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
pub fn validate_hello(hello: &TaskHostHello, tasks_ready: bool) -> Result<(), tonic::Status> {
    let mirror = hello.task_mcp_url.is_empty() && hello.task_mcp_token.is_empty();
    if mirror && !tasks_ready {
        return Err(tonic::Status::failed_precondition(
            "Agent tasks are unavailable; check the task lease and retry",
        ));
    }
    let browser_mirror = hello.browser_mcp_url.is_empty() && hello.browser_mcp_token.is_empty();
    #[cfg(not(test))]
    if !mirror || !browser_mirror {
        return Err(tonic::Status::failed_precondition(
            "Update GitTerm GPUI to use the agent-owned task and browser services",
        ));
    }
    #[cfg(test)]
    let task = (!mirror).then_some((&hello.task_mcp_url, &hello.task_mcp_token));
    #[cfg(test)]
    let browser = (!(tasks_ready && browser_mirror))
        .then_some((&hello.browser_mcp_url, &hello.browser_mcp_token));
    #[cfg(test)]
    for (url, token) in task.into_iter().chain(browser) {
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
    let owned = if request.uri().path() == "/tasks/mcp" {
        let tasks = app.tasks.lock().expect("task MCP poisoned");
        if let Some(tasks) = tasks.as_ref() {
            let caller = request.uri().query().and_then(|query| {
                url::form_urlencoded::parse(query.as_bytes())
                    .find(|(key, _)| key == "caller")
                    .map(|(_, value)| value.into_owned())
            });
            if caller
                .as_deref()
                .is_none_or(|uid| tasks.callers.caller(uid).is_err())
            {
                return Ok(error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "unknown or closed task caller",
                ));
            }
            Some((tasks.url.clone(), tasks.token.clone()))
        } else {
            None
        }
    } else if request.uri().path() == "/browser/mcp" {
        app.browser.lock().expect("browser MCP poisoned").clone()
    } else {
        None
    };
    #[cfg(not(test))]
    let (url, bearer) = match owned {
        Some(backend) => backend,
        None if matches!(request.uri().path(), "/tasks/mcp" | "/browser/mcp") => {
            return Ok(error(
                StatusCode::SERVICE_UNAVAILABLE,
                "The agent MCP service is unavailable",
            ));
        }
        None => return Ok(error(StatusCode::NOT_FOUND, "unknown MCP endpoint")),
    };
    #[cfg(test)]
    let backend = if let Some(backend) = owned {
        Some(Some(backend))
    } else {
        let link = app.state.lock().expect("app link poisoned");
        if link.hello.is_some() {
            let caller = request.uri().query().and_then(|query| {
                url::form_urlencoded::parse(query.as_bytes())
                    .find(|(key, _)| key == "caller")
                    .map(|(_, value)| value.into_owned())
            });
            if !link.ready
                || caller
                    .as_ref()
                    .is_none_or(|caller| !link.accepted.contains(caller))
            {
                return Ok(error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "agent link starting; caller is not acknowledged",
                ));
            }
        }
        link.hello.as_ref().map(|hello| match request.uri().path() {
            "/tasks/mcp" => Some((hello.task_mcp_url.clone(), hello.task_mcp_token.clone())),
            "/browser/mcp" => Some((
                hello.browser_mcp_url.clone(),
                hello.browser_mcp_token.clone(),
            )),
            _ => None,
        })
    };
    #[cfg(test)]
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
            &format!("GitTerm agent MCP is unavailable on {machine}"),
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
        {
            let mut link = app.state.lock().unwrap();
            link.hello = Some(hello(&url));
            link.ready = true;
            link.accepted.insert("chat/uid".into());
        }
        let proxy = McpProxy::start("fixture-mac".into(), app.clone()).unwrap();
        let client = Client::new();
        for (route, method) in [
            ("tasks", Method::POST),
            ("tasks", Method::GET),
            ("tasks", Method::DELETE),
            ("browser", Method::POST),
            ("browser", Method::GET),
            ("browser", Method::DELETE),
        ] {
            let response = client
                .request(
                    Request::builder()
                        .method(method.clone())
                        .uri(format!("{}/{route}/mcp?caller=chat%2Fuid", proxy.endpoint))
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
        *app.state.lock().unwrap() = AppConnection::default();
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

    #[tokio::test]
    async fn proxy_fences_unready_and_unacknowledged_callers() {
        let app = Arc::new(AppLink::default());
        app.state.lock().unwrap().hello = Some(hello("http://127.0.0.1:1/mcp"));
        let proxy = McpProxy::start("fixture".into(), app.clone()).unwrap();
        let request = || {
            Request::builder()
                .method(Method::POST)
                .uri(format!("{}/tasks/mcp?caller=uid", proxy.endpoint))
                .header("authorization", format!("Bearer {}", proxy.token))
                .body(Body::empty())
                .unwrap()
        };
        let client = Client::new();
        for ready in [false, true] {
            app.state.lock().unwrap().ready = ready;
            let response = client.request(request()).await.unwrap();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert!(
                String::from_utf8(hyper::body::to_bytes(response).await.unwrap().to_vec())
                    .unwrap()
                    .contains("agent link starting")
            );
        }
        app.state.lock().unwrap().accepted.insert("uid".into());
        // Now the same call reaches the intentionally unavailable backend.
        assert_eq!(
            client.request(request()).await.unwrap().status(),
            StatusCode::BAD_GATEWAY
        );
    }

    #[test]
    fn rejects_non_loopback_backend_and_credential_in_url() {
        for url in [
            "http://example.com/mcp",
            "https://127.0.0.1/mcp",
            "http://user@127.0.0.1/mcp",
            "http://127.0.0.1/mcp?caller=x",
        ] {
            assert!(validate_hello(&hello(url), false).is_err());
        }
        assert!(validate_hello(&hello("http://127.0.0.1:123/mcp"), false).is_ok());
    }

    #[test]
    fn mirror_hello_without_task_backend_needs_an_owning_agent() {
        let mut mirror = hello("http://127.0.0.1:123/mcp");
        mirror.task_mcp_url.clear();
        mirror.task_mcp_token.clear();
        assert_eq!(
            validate_hello(&mirror, false).unwrap_err().code(),
            tonic::Code::FailedPrecondition
        );
        assert!(validate_hello(&mirror, true).is_ok());
        mirror.browser_mcp_token.clear();
        assert!(validate_hello(&mirror, true).is_err());
        mirror.browser_mcp_url.clear();
        assert!(validate_hello(&mirror, true).is_ok());
        let mut browserless = hello("http://127.0.0.1:123/mcp");
        browserless.browser_mcp_url.clear();
        browserless.browser_mcp_token.clear();
        assert!(validate_hello(&browserless, false).is_err());
        let mut half = hello("http://127.0.0.1:123/mcp");
        half.task_mcp_token.clear();
        assert!(validate_hello(&half, true).is_err());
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
        {
            let mut link = app.state.lock().unwrap();
            link.hello = Some(hello(connection.endpoint()));
            link.ready = true;
            link.accepted.insert("spike".into());
        }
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
        {
            let mut link = app.state.lock().unwrap();
            link.hello = Some(hello(connection.endpoint()));
            link.ready = true;
            link.accepted.insert("spike".into());
        }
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
