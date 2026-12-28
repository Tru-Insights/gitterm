use crate::{
    chat::preview_agent::{Compatibility, spawn_compatibility},
    preview_launch::Launcher,
};
use anyhow::{Context as _, Result, ensure};
use gitterm_core::remote::{
    client::{RemoteAgentBackend, RemoteAgentClientError},
    config::{RemoteAgentAuthConfig, RemoteAgentConfig},
    protocol::v6::{PreviewTasks, preview_agent_request::Kind},
};
use std::{
    net::SocketAddr,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader},
    sync::{oneshot, watch},
};

pub(super) struct Child {
    stop: oneshot::Sender<()>,
    supervisor: std::thread::JoinHandle<Result<()>>,
}

impl Child {
    pub(super) fn finish(self) -> Result<()> {
        drop(self.stop);
        self.supervisor
            .join()
            .map_err(|_| anyhow::anyhow!("Preview task agent supervisor panicked"))?
    }
}

pub(super) struct Agent {
    stop: watch::Sender<bool>,
    child: Arc<Mutex<Option<Child>>>,
    pub(super) attempt: Option<gpui::Task<()>>,
    pub(super) opened_tasks: bool,
}

type Link = crate::local_agent::PreviewTaskLink;
type Started = (Link, oneshot::Receiver<()>);

impl Agent {
    pub(super) fn new(barrier: &crate::lifetime::Barrier) -> Self {
        let (stop, _) = watch::channel(false);
        let child: Arc<Mutex<Option<Child>>> = Arc::default();
        let (close, join) = (stop.clone(), child.clone());
        barrier.register("preview-task-agent", move || {
            close.send_replace(true);
            if let Some(child) = join.lock().unwrap().take() {
                child.finish()?;
            }
            Ok(())
        });
        Self {
            stop,
            child,
            attempt: None,
            opened_tasks: false,
        }
    }

    pub(super) fn close(&mut self) {
        self.stop.send_replace(true);
        self.attempt.take();
    }

    pub(super) fn start(
        &self,
        launcher: Launcher,
        roots: Arc<gitterm_core::preview::Preview>,
        source: PathBuf,
        allow_compatibility: bool,
        cx: &gpui::App,
    ) -> gpui::Task<Result<Option<Started>>> {
        let slot = self.child.clone();
        let stop = self.stop.subscribe();
        cx.background_executor().spawn(async move {
            let mut slot = slot.lock().unwrap();
            if let Some(old) = slot.take() {
                old.finish()?;
            }
            ensure!(!*stop.borrow(), "Preview is closing");
            Ok(
                start(launcher, roots, source, allow_compatibility, stop)?.map(
                    |(child, link, ended)| {
                        *slot = Some(child);
                        (link, ended)
                    },
                ),
            )
        })
    }
}

fn start(
    launcher: Launcher,
    roots: Arc<gitterm_core::preview::Preview>,
    source: PathBuf,
    allow_compatibility: bool,
    closing: watch::Receiver<bool>,
) -> Result<Option<(Child, Link, oneshot::Receiver<()>)>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (ready, endpoint) = std::sync::mpsc::sync_channel(1);
    let (stop, stopping) = oneshot::channel();
    let (ended_tx, ended_rx) = oneshot::channel();
    let supervisor = std::thread::Builder::new()
        .name("preview-task-agent".into())
        .spawn(move || {
            let _ended = ended_tx;
            runtime.block_on(open(
                launcher,
                &roots,
                &source,
                allow_compatibility,
                ready,
                stopping,
                closing,
            ))
        })?;
    let child = Child { stop, supervisor };
    let link = endpoint
        .recv()
        .context("Preview task agent did not start")??;
    match link {
        Some(link) => Ok(Some((child, link, ended_rx))),
        None => {
            child.finish()?;
            Ok(None)
        }
    }
}

async fn open(
    launcher: Launcher,
    roots: &gitterm_core::preview::Preview,
    source: &Path,
    allow_compatibility: bool,
    ready: std::sync::mpsc::SyncSender<Result<Option<Link>>>,
    mut stopping: oneshot::Receiver<()>,
    mut closing: watch::Receiver<bool>,
) -> Result<()> {
    let route = tokio::select! {
        result = launcher.supervise(roots.root(), Kind::Tasks(PreviewTasks {})) => result,
        _ = &mut stopping => return Ok(()),
        _ = closing.wait_for(|stop| *stop) => return Ok(()),
    };
    match route {
        Ok(Some((endpoint, mut stream))) => {
            let link = endpoint
                .address
                .parse()
                .context("read Preview task agent address")
                .and_then(|address| task_link(roots, &PathBuf::from(endpoint.token_file), address));
            let started = link.is_ok();
            if ready.send(link.map(Some)).is_ok() && started {
                let _running = launcher.running(true);
                tokio::select! {
                    _ = &mut stopping => {}
                    _ = closing.wait_for(|stop| *stop) => {}
                    _ = stream.message() => {}
                }
            }
            Ok(())
        }
        Ok(None) if allow_compatibility => {
            compatibility(launcher, roots, source, ready, stopping, closing).await
        }
        Ok(None) => {
            let _ = ready.send(Ok(None));
            Ok(())
        }
        Err(error) => {
            let _ = ready.send(Err(error));
            Ok(())
        }
    }
}

async fn compatibility(
    launcher: Launcher,
    roots: &gitterm_core::preview::Preview,
    source: &Path,
    ready: std::sync::mpsc::SyncSender<Result<Option<Link>>>,
    stopping: oneshot::Receiver<()>,
    mut closing: watch::Receiver<bool>,
) -> Result<()> {
    let setup = compatibility_seed(roots, source);
    let scratch = match setup {
        Ok(setup) => setup,
        Err(error) => {
            let _ = ready.send(Err(error));
            return Ok(());
        }
    };
    supervise(
        scratch.path(),
        roots,
        ready,
        async move {
            tokio::select! { _ = stopping => {}, _ = closing.wait_for(|stop| *stop) => {} }
        },
        launcher,
    )
    .await
}

fn compatibility_seed(
    roots: &gitterm_core::preview::Preview,
    source: &Path,
) -> Result<tempfile::TempDir> {
    // STAGE9-FLOOR: P2 seeds the bundled compatibility child.
    let scratch = tempfile::Builder::new()
        .prefix("task-agent-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(roots.root())?;
    roots.scoped(scratch.path())?;
    let preview_desktop = scratch.path().join("desktop");
    roots.create_private_dir(&preview_desktop)?;
    let seed = gitterm_core::tasks::TaskStore::path_for_config_root(source);
    let seed_target = gitterm_core::tasks::TaskStore::path_for_config_root(&preview_desktop);
    match std::fs::copy(&seed, &seed_target) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("copy Preview tasks from {}", seed.display()));
        }
    }
    Ok(scratch)
}

fn task_link(
    roots: &gitterm_core::preview::Preview,
    token: &Path,
    address: SocketAddr,
) -> Result<crate::local_agent::PreviewTaskLink> {
    ensure!(
        address.ip().is_loopback()
            && address.port() != 0
            && !(8797..=8799).contains(&address.port()),
        "Preview task agent requires an ephemeral loopback address"
    );
    roots.scoped(token)?;
    let metadata = std::fs::symlink_metadata(token)?;
    use std::os::unix::fs::MetadataExt as _;
    ensure!(
        metadata.is_file()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.mode() & 0o077 == 0,
        "Preview task agent credential must be a private file"
    );
    let token = token
        .to_str()
        .context("Preview task agent token path must be UTF-8")?;
    let agent = RemoteAgentConfig {
        id: "preview-task-agent".into(),
        name: "Preview task agent".into(),
        endpoint: format!("http://{address}"),
        auth: RemoteAgentAuthConfig::Token {
            token_ref: format!("file:{token}"),
        },
        shell_command: None,
        session_commands: Default::default(),
    };
    let backend = RemoteAgentBackend::new(
        agent.clone().into(),
        |reference| {
            reference
                .strip_prefix("file:")
                .and_then(|path| std::fs::read_to_string(path).ok())
                .map(|token| token.trim().to_owned())
                .ok_or_else(|| {
                    RemoteAgentClientError::new("Preview task agent credential is unavailable")
                })
        },
        env!("CARGO_PKG_VERSION"),
    );
    Ok(crate::local_agent::PreviewTaskLink { agent, backend })
}

async fn supervise(
    scratch: &Path,
    roots: &gitterm_core::preview::Preview,
    ready: std::sync::mpsc::SyncSender<Result<Option<Link>>>,
    stopping: impl std::future::Future<Output = ()>,
    launcher: Launcher,
) -> Result<()> {
    let mut child = spawn_compatibility(
        Compatibility::Tasks { scratch },
        // The audit names its agent itself; do not look for another one.
        #[cfg(test)]
        std::env::var_os("GITTERM_V6_PREVIEW_TEST_AGENT")
            .is_none()
            .then(crate::chat::agent_fixture::fixture_binary),
    )
    .context("start Preview task agent")?;
    // Child::wait closes its stdin, which the task agent watches for EOF.
    let stdin = child.stdin.take();
    let stdout = child
        .stdout
        .take()
        .expect("Preview task agent stdout is piped");
    let boot = async {
        let mut line = String::new();
        BufReader::new(stdout)
            .take(128)
            .read_line(&mut line)
            .await?;
        let address: SocketAddr = line
            .trim()
            .parse()
            .context("read Preview task agent address")?;
        ensure!(
            address.ip().is_loopback()
                && address.port() != 0
                && !(8797..=8799).contains(&address.port()),
            "Preview task agent requires an ephemeral loopback address"
        );
        Ok(address)
    };
    let address = tokio::time::timeout(Duration::from_secs(8), boot)
        .await
        .context("wait for Preview task agent readiness")
        .and_then(|value| value);
    let link = address.and_then(|address| task_link(roots, &scratch.join("agent/token"), address));
    let started = link.is_ok();
    if ready.send(link.map(Some)).is_ok() && started {
        let _running = launcher.running(false);
        tokio::select! {
            () = stopping => {}
            status = child.wait() => {
                ensure!(status?.success(), "Preview task agent stopped unexpectedly");
                return Ok(());
            }
        }
    }
    drop(stdin);
    match tokio::time::timeout(Duration::from_secs(8), child.wait()).await {
        Ok(status) => ensure!(
            status?.success(),
            "Preview task agent failed during shutdown"
        ),
        Err(_) => child.kill().await.context("reap Preview task agent")?,
    }
    Ok(())
}
