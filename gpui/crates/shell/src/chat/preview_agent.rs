//! Launch an isolated GitTerm agent and connect through the normal Claude RPC.
use super::OwnedRuntime;
use crate::preview_launch::Launcher;
use anyhow::{Context as _, Result, ensure};
use gitterm_core::remote::protocol::v6::{PreviewClaude, preview_agent_request::Kind};
use gitterm_core::{
    chat::runtime::RuntimeEvent,
    remote::{
        client::{RemoteAgentBackend, RemoteAgentClientConfig, RemoteAgentClientError},
        preview_chat::{MAX_BOOTSTRAP_LINE, PreviewEndpoint, PreviewStartup, PreviewTools},
    },
};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    process::Command,
    sync::{mpsc, oneshot},
};

const STARTUP: Duration = Duration::from_secs(15);
const REAP: Duration = Duration::from_secs(10);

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

enum Launch {
    App(Launcher),
    #[cfg(test)]
    Fixture(PathBuf),
}

pub(super) async fn launch(
    launcher: Launcher,
    root: PathBuf,
    cwd: PathBuf,
    uid: String,
    tools: PreviewTools,
) -> Result<(OwnedRuntime, mpsc::UnboundedReceiver<RuntimeEvent>)> {
    launch_with(Launch::App(launcher), root, cwd, uid, tools).await
}

async fn launch_with(
    source: Launch,
    root: PathBuf,
    cwd: PathBuf,
    uid: String,
    tools: PreviewTools,
) -> Result<(OwnedRuntime, mpsc::UnboundedReceiver<RuntimeEvent>)> {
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
            deadline.block_on(open(source, request, open_tx, closed));
        })?;
    let endpoint = open_rx
        .await
        .context("Preview agent stopped before readiness")??;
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
    Ok((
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
    ))
}

pub(crate) enum Compatibility<'a> {
    Claude {
        root: &'a Path,
        cwd: &'a Path,
        uid: &'a str,
    },
    Tasks {
        scratch: &'a Path,
    },
}

pub(crate) fn spawn_compatibility(
    kind: Compatibility<'_>,
    #[cfg(test)] fixture: Option<PathBuf>,
) -> Result<tokio::process::Child> {
    #[cfg(not(test))]
    let mut command = Command::new(crate::preview_launch::bundled_binary()?);
    #[cfg(test)]
    let mut command = Command::new(
        fixture
            .or_else(|| std::env::var_os("GITTERM_V6_PREVIEW_TEST_AGENT").map(PathBuf::from))
            .filter(|exe| exe.is_absolute() && exe.is_file())
            .context("Preview agent is disabled for this fixture")?,
    );
    match kind {
        Compatibility::Claude { root, cwd, uid } => {
            command
                .args(["serve", "--preview-claude"])
                .arg(root)
                .arg(cwd)
                .arg(uid);
        }
        Compatibility::Tasks { scratch } => {
            command.env_clear();
            for name in [
                "HOME",
                "PATH",
                "GITTERM_V6_CONFIG_DIR",
                "GITTERM_V6_AGENT_CONFIG_DIR",
            ] {
                if let Some(value) = std::env::var_os(name) {
                    command.env(name, value);
                }
            }
            command
                .args(["serve", "--preview-tasks"])
                .arg(scratch)
                .env("TMPDIR", scratch)
                .current_dir(scratch);
        }
    }
    // STAGE9-FLOOR: Preview compatibility spawn (P1 and P2).
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("start Preview compatibility agent")
}

struct ChildRequest {
    root: PathBuf,
    cwd: PathBuf,
    uid: String,
    tools: PreviewTools,
}

async fn open(
    source: Launch,
    request: ChildRequest,
    opened: oneshot::Sender<Result<PreviewEndpoint>>,
    mut closed: oneshot::Receiver<()>,
) {
    #[cfg(not(test))]
    let Launch::App(launcher) = source;
    #[cfg(test)]
    let launcher = match source {
        Launch::App(launcher) => launcher,
        Launch::Fixture(executable) => {
            supervise(request, opened, closed, None, Some(executable)).await;
            return;
        }
    };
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
            if opened.send(endpoint).is_ok() && ready {
                let _running = launcher.running(true);
                tokio::select! {
                    _ = &mut closed => {}
                    _ = stream.message() => {}
                }
            }
        }
        Ok(None) => {
            supervise(
                request,
                opened,
                closed,
                Some(launcher),
                #[cfg(test)]
                None,
            )
            .await
        }
        Err(error) => {
            let _ = opened.send(Err(error));
        }
    }
}

async fn supervise(
    request: ChildRequest,
    opened: oneshot::Sender<Result<PreviewEndpoint>>,
    mut closed: oneshot::Receiver<()>,
    launcher: Option<Launcher>,
    #[cfg(test)] fixture: Option<PathBuf>,
) {
    let ChildRequest {
        root,
        cwd,
        uid,
        tools,
    } = request;
    let mut child = match spawn_compatibility(
        Compatibility::Claude {
            root: &root,
            cwd: &cwd,
            uid: &uid,
        },
        #[cfg(test)]
        fixture,
    ) {
        Ok(child) => child,
        Err(error) => {
            let _ = opened.send(Err(error).context("start Claude Preview agent"));
            return;
        }
    };
    let mut stdin = child.stdin.take().expect("preview agent stdin is piped");
    let stdout = child.stdout.take().expect("preview agent stdout is piped");
    let boot = async {
        let mut payload = serde_json::to_vec(&tools)?;
        ensure!(
            payload.len() < MAX_BOOTSTRAP_LINE,
            "Preview tool bootstrap is too large"
        );
        payload.push(b'\n');
        stdin.write_all(&payload).await?;
        let mut line = Vec::new();
        BufReader::new(stdout)
            .take(MAX_BOOTSTRAP_LINE as u64)
            .read_until(b'\n', &mut line)
            .await?;
        ensure!(
            line.last() == Some(&b'\n'),
            "Preview agent stopped before announcing its endpoint"
        );
        check_endpoint(&root, &line)
    };
    let endpoint = tokio::time::timeout(STARTUP, boot)
        .await
        .context("wait for Claude Preview agent")
        .and_then(|endpoint| endpoint);
    let ready = endpoint.is_ok();
    if opened.send(endpoint).is_ok() && ready {
        let _running = launcher.map(|launcher| launcher.running(false));
        tokio::select! {
            _ = &mut closed => {}
            status = child.wait() => {
                if let Err(error) = status {
                    eprintln!("Wait for Claude Preview agent: {error}");
                }
                return;
            }
        }
    }
    drop(stdin);
    if tokio::time::timeout(REAP, child.wait()).await.is_err()
        && let Err(error) = child.kill().await
    {
        eprintln!("Reap Claude Preview agent: {error}");
    }
}

fn check_endpoint(root: &Path, line: &[u8]) -> Result<PreviewEndpoint> {
    let endpoint = match serde_json::from_slice(line).context("invalid Preview agent readiness")? {
        PreviewStartup::Ready(endpoint) => endpoint,
        PreviewStartup::Failed { error } => return Err(anyhow::Error::msg(error)),
    };
    validate_endpoint(root, endpoint)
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
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn readiness_preserves_the_agents_startup_error() {
        let error = "Claude preview requires an independent clone";
        let failure = PreviewStartup::Failed {
            error: error.into(),
        };
        let message = serde_json::to_vec(&failure).unwrap();
        let Err(result) = check_endpoint(Path::new("/unrelated/preview"), &message) else {
            panic!("the client accepted a startup refusal as readiness");
        };
        assert_eq!(result.to_string(), error);
    }

    #[tokio::test]
    async fn launch_calls_serve_and_refuses_a_readiness_file_outside_preview() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("preview");
        let checkout = temp.path().join("checkout");
        let program = temp.path().join("fixture-agent");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&checkout).unwrap();
        // The parent must use its agent executable and pipe the bootstrap
        // before it accepts a readiness response.
        std::fs::write(
            &program,
            r#"#!/bin/sh
printf '%s\n' "$@" > "$3/agency-args"
IFS= read -r line
printf '%s\n' '{"addr":"127.0.0.1:4000","workspace_uid":"10000000-0000-4000-8000-000000000001","token_file":"/unrelated/token"}'
"#,
        ).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let uid = "gpui-100-1";
        let result = launch_with(
            Launch::Fixture(program),
            root.clone(),
            checkout.clone(),
            uid.into(),
            PreviewTools::default(),
        )
        .await;
        let Err(error) = result else {
            panic!("the client accepted a token outside Preview");
        };
        assert!(
            error.to_string().contains("escaped the isolated root"),
            "{error:#}"
        );
        let args = std::fs::read_to_string(root.join("agency-args")).unwrap();
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            [
                "serve",
                "--preview-claude",
                root.to_str().unwrap(),
                checkout.to_str().unwrap(),
                uid
            ]
        );
    }
}
