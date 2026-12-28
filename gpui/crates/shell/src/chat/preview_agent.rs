//! Launch an isolated GitTerm agent and connect through the normal Claude RPC.
use super::OwnedRuntime;
use crate::preview_launch::Launcher;
use anyhow::{Context as _, Result, ensure};
use gitterm_core::remote::protocol::v6::{PreviewClaude, preview_agent_request::Kind};
use gitterm_core::{
    chat::runtime::RuntimeEvent,
    remote::{
        client::{RemoteAgentBackend, RemoteAgentClientConfig, RemoteAgentClientError},
        preview_chat::{PreviewEndpoint, PreviewTools},
    },
};
use std::path::{Path, PathBuf};
use tokio::sync::{mpsc, oneshot};

pub(super) struct ParentLink {
    stop: Option<oneshot::Sender<()>>,
    thread: std::thread::JoinHandle<()>,
    pub(super) ended: Option<oneshot::Receiver<()>>,
}

impl ParentLink {
    pub(super) fn stop(&mut self) {
        self.stop.take();
    }

    pub(super) fn join(mut self) -> Result<(), String> {
        self.stop();
        self.thread
            .join()
            .map_err(|_| "Preview agent supervisor panicked".into())
    }
}

pub(super) async fn launch(
    launcher: Launcher,
    root: PathBuf,
    cwd: PathBuf,
    uid: String,
    tools: PreviewTools,
) -> Result<Option<(OwnedRuntime, mpsc::UnboundedReceiver<RuntimeEvent>)>> {
    let deadline = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (open_tx, open_rx) = oneshot::channel();
    let (stop, closed) = oneshot::channel();
    let (finished, ended) = oneshot::channel();
    let request = ChildRequest {
        root: root.clone(),
        cwd: cwd.clone(),
        uid: uid.clone(),
        tools,
    };
    let thread = std::thread::Builder::new()
        .name("preview-agent".into())
        .spawn(move || {
            let _finished = finished;
            deadline.block_on(open(launcher, request, open_tx, closed));
        })?;
    let Some(endpoint) = open_rx
        .await
        .context("Preview agent stopped before readiness")??
    else {
        return Ok(None);
    };
    let config = super::live_config(cwd, &Default::default(), Vec::new(), false);
    let backend = RemoteAgentBackend::new(
        RemoteAgentClientConfig {
            remote_id: endpoint.workspace_uid.clone(),
            name: "Claude Preview agent".into(),
            endpoint: format!("http://{}", endpoint.addr),
            token_ref: endpoint.token_file.to_string_lossy().into_owned(),
        },
        |path| {
            std::fs::read_to_string(path)
                .map(|value| value.trim().to_owned())
                .map_err(|_| {
                    RemoteAgentClientError::new("Claude Preview agent credential is unavailable")
                })
        },
        env!("CARGO_PKG_VERSION"),
    );
    let (session, mut events) = crate::remote_client::local_chat_with_backend(
        backend,
        config,
        crate::local_agent::Start {
            workspace: "Preview".into(),
            workspace_uid: Some(endpoint.workspace_uid),
            session_uid: uid,
            persist: true,
            gitterm_tools: false,
            allowed_tools: vec![],
        },
        None,
    )
    .map_err(anyhow::Error::msg)?;
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("preview-chat-events".into())
        .spawn(move || {
            while let Some(event) = events.blocking_recv() {
                if tx.send(RuntimeEvent::Harness(event)).is_err() {
                    break;
                }
            }
        })?;
    Ok(Some((
        OwnedRuntime {
            session,
            #[cfg(test)]
            _lease: None,
            _conversation: None,
            _preview_agent: Some(Box::new(ParentLink {
                stop: Some(stop),
                thread,
                ended: Some(ended),
            })),
        },
        rx,
    )))
}

struct ChildRequest {
    root: PathBuf,
    cwd: PathBuf,
    uid: String,
    tools: PreviewTools,
}

async fn open(
    launcher: Launcher,
    request: ChildRequest,
    opened: oneshot::Sender<Result<Option<PreviewEndpoint>>>,
    mut closed: oneshot::Receiver<()>,
) {
    let launch = async {
        let kind = Kind::Claude(PreviewClaude {
            cwd: request
                .cwd
                .to_str()
                .context("Claude Preview checkout must be UTF-8")?
                .to_owned(),
            uid: request.uid.clone(),
            tools: serde_json::to_vec(&request.tools)?,
            search_path: std::env::var_os("PATH").map_or_else(Vec::new, |path| {
                let absolute = std::env::split_paths(&path).filter_map(|dir| {
                    std::path::absolute(if dir.as_os_str().is_empty() {
                        PathBuf::from(".")
                    } else {
                        dir
                    })
                    .ok()
                });
                std::env::join_paths(absolute)
                    .unwrap_or_default()
                    .into_encoded_bytes()
            }),
        });
        launcher.supervise(&request.root, kind).await
    };
    let result = tokio::select! {
        result = launch => result,
        _ = &mut closed => return,
    };
    match result {
        Ok(Some((endpoint, mut stream))) => {
            let endpoint = (|| {
                let endpoint = PreviewEndpoint {
                    addr: endpoint.address.parse()?,
                    token_file: endpoint.token_file.into(),
                    workspace_uid: endpoint.workspace_uid,
                };
                validate_endpoint(&request.root, endpoint)
            })();
            let ready = endpoint.is_ok();
            if opened.send(endpoint.map(Some)).is_ok() && ready {
                let _running = launcher.running();
                tokio::select! {
                    _ = &mut closed => {}
                    _ = stream.message() => {}
                }
            }
        }
        Ok(None) => {
            let _ = opened.send(Ok(None));
        }
        Err(error) => {
            let _ = opened.send(Err(error));
        }
    }
}

fn validate_endpoint(root: &Path, endpoint: PreviewEndpoint) -> Result<PreviewEndpoint> {
    let uid = uuid::Uuid::parse_str(&endpoint.workspace_uid)
        .context("invalid Preview workspace identity")?;
    let token_file = root
        .join("agents")
        .join(uid.to_string())
        .join("service/token");
    ensure!(
        endpoint.addr.ip().is_loopback()
            && endpoint.addr.port() != 0
            && endpoint.token_file == token_file
            && endpoint.token_file.canonicalize()? == token_file,
        "Preview agent endpoint escaped the isolated root"
    );
    use std::os::unix::fs::MetadataExt;
    let metadata = endpoint.token_file.symlink_metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.mode() & 0o077 == 0
            && metadata.uid() == unsafe { libc::geteuid() },
        "Preview agent credential is not a private file"
    );
    Ok(endpoint)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_endpoint_refuses_a_token_outside_its_root() {
        let endpoint = PreviewEndpoint {
            addr: "127.0.0.1:4000".parse().unwrap(),
            workspace_uid: "10000000-0000-4000-8000-000000000001".into(),
            token_file: "/unrelated/token".into(),
        };
        let error = validate_endpoint(Path::new("/unrelated/preview"), endpoint)
            .err()
            .expect("the token must stay inside Preview");
        assert!(error.to_string().contains("escaped the isolated root"));
    }
}
