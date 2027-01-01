//! Stable authenticated loopback front for the agent's MCP servers.
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use super::protocol::v6::TaskHostHello;
use hyper::service::{make_service_fn, service_fn};
use hyper::{body::HttpBody, Body, Client, Method, Request, Response, Server, StatusCode};

#[derive(Default)]
pub struct AppLink {
    pub state: Mutex<AppConnection>,
    pub tasks: Mutex<Option<OwnedTasks>>,
    pub browser: Mutex<Option<(String, String)>>,
}
#[derive(Clone)]
pub struct OwnedTasks {
    pub url: String,
    pub token: String,
    pub callers: Arc<dyn gitterm_core::task_host::exec::CallerFacts>,
    pub proxy_admissions: gitterm_core::task_mcp::TaskProxyAdmissions,
}

pub(super) struct BrowserLaunchGrant {
    pub generation: u64,
    pub expires_at: tokio::time::Instant,
}

impl BrowserLaunchGrant {
    pub fn is_current(&self) -> bool {
        tokio::time::Instant::now() < self.expires_at
    }
}

#[derive(Default)]
pub struct AppConnection {
    pub ready: bool,
    pub accepted: HashSet<String>,
    pub browser_callers: HashMap<String, u64>,
    pub(super) browser_launches: HashMap<String, BrowserLaunchGrant>,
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
pub fn validate_hello(hello: &TaskHostHello) -> Result<(), tonic::Status> {
    if !hello.task_mcp_url.is_empty()
        || !hello.task_mcp_token.is_empty()
        || !hello.browser_mcp_url.is_empty()
        || !hello.browser_mcp_token.is_empty()
    {
        return Err(tonic::Status::failed_precondition(
            "Update GitTerm GPUI to use the agent-owned task and browser services",
        ));
    }
    Ok(())
}
fn error(status: StatusCode, message: &str) -> Response<Body> {
    Response::builder().status(status).header("content-type", "application/json")
        .body(Body::from(serde_json::json!({"jsonrpc":"2.0","id":null,"error":{"code":-32000,"message":message}}).to_string())).unwrap()
}
/// ACP providers can initialize MCP while session/load is still in progress.
/// Before confirmation, the proxy only forwards the protocol handshake.
async fn bootstrap_request(request: &mut Request<Body>) -> bool {
    if request.method() != Method::POST {
        return false;
    }
    const MAX_BOOTSTRAP_BYTES: usize = 16 * 1024;
    let mut bytes = Vec::new();
    while let Some(chunk) = request.body_mut().data().await {
        let Ok(chunk) = chunk else { return false };
        if chunk.len() > MAX_BOOTSTRAP_BYTES - bytes.len() {
            return false;
        }
        bytes.extend_from_slice(&chunk);
    }
    let Ok(message) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    let permitted = matches!(
        message["method"].as_str(),
        Some("initialize" | "notifications/initialized" | "tools/list" | "ping")
    );
    if permitted {
        // Forward exactly the method we validated, even with duplicate JSON keys.
        request.headers_mut().remove(hyper::header::CONTENT_LENGTH);
        *request.body_mut() = Body::from(message.to_string());
    }
    permitted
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
        .get(gitterm_core::remote::metadata::AUTHORIZATION)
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
    use gitterm_core::task_mcp::{caller_from_query, TASK_PROXY_ADMISSION_HEADER};

    request.headers_mut().remove(TASK_PROXY_ADMISSION_HEADER);
    let mut ticket = None;
    let owned = if request.uri().path() == "/tasks/mcp" {
        let tasks = app.tasks.lock().expect("task MCP poisoned").clone();
        if let Some(tasks) = tasks.as_ref() {
            let authorized = match caller_from_query(request.uri().query()) {
                Some(uid) => match tasks.callers.authorize_task_caller(&uid).await {
                    Ok((_, admission)) => {
                        ticket = admission.map(|admitted| tasks.proxy_admissions.issue(admitted));
                        true
                    }
                    Err(_) => {
                        bootstrap_request(&mut request).await
                            && tasks.callers.authorize_transport(&uid).await.is_ok()
                    }
                },
                None => false,
            };
            if !authorized {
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
    if let Some(ticket) = &ticket {
        request.headers_mut().insert(
            TASK_PROXY_ADMISSION_HEADER,
            ticket.header_value().parse().expect("UUID header"),
        );
    }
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
    #[tokio::test]
    async fn acp_bootstrap_only_accepts_transport_methods() {
        for (method, allowed) in [
            ("initialize", true),
            ("tools/list", true),
            ("notifications/initialized", true),
            ("tools/call", false),
        ] {
            let body = serde_json::json!({"jsonrpc":"2.0","method":method,"id":1}).to_string();
            let mut request = hyper::Request::post("/tasks/mcp")
                .body(hyper::Body::from(body.clone()))
                .unwrap();
            assert_eq!(super::bootstrap_request(&mut request).await, allowed);
            if allowed {
                assert_eq!(
                    hyper::body::to_bytes(request.into_body()).await.unwrap(),
                    body.as_bytes()
                );
            }
        }
    }

    use super::*;

    #[tokio::test]
    async fn forwards_browser_methods_bearer_caller_and_session_id_without_an_app() {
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
        *app.browser.lock().unwrap() = Some((url, "backend-secret".into()));
        let proxy = McpProxy::start("fixture-mac".into(), app.clone()).unwrap();
        let client = Client::new();
        for (route, method) in [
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
        *app.browser.lock().unwrap() = None;
        let response = client
            .request(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("{}/browser/mcp", proxy.endpoint))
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
                .contains("The agent MCP service is unavailable")
        );
        task.abort();
    }

    #[test]
    fn legacy_backend_forwarding_rejected() {
        assert!(validate_hello(&TaskHostHello::default()).is_ok());
        for hello in [
            TaskHostHello {
                task_mcp_url: "http://127.0.0.1:1/mcp".into(),
                ..Default::default()
            },
            TaskHostHello {
                task_mcp_token: "fixture".into(),
                ..Default::default()
            },
            TaskHostHello {
                browser_mcp_url: "http://127.0.0.1:2/mcp".into(),
                ..Default::default()
            },
            TaskHostHello {
                browser_mcp_token: "fixture".into(),
                ..Default::default()
            },
        ] {
            assert_eq!(
                validate_hello(&hello).unwrap_err().code(),
                tonic::Code::FailedPrecondition
            );
        }
    }
}
