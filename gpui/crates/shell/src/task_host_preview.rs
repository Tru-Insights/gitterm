use crate::preview_launch::Launcher;
use anyhow::{Context as _, Result, ensure};
use gitterm_core::remote::{
    client::{RemoteAgentBackend, RemoteAgentClientError},
    config::{RemoteAgentAuthConfig, RemoteAgentConfig},
    protocol::v6::{PreviewTasks, preview_agent_request::Kind},
};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::sync::{oneshot, watch};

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
            Ok(start(launcher, roots, stop)?.map(|(child, link, ended)| {
                *slot = Some(child);
                (link, ended)
            }))
        })
    }
}

fn start(
    launcher: Launcher,
    roots: Arc<gitterm_core::preview::Preview>,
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
            runtime.block_on(open(launcher, &roots, ready, stopping, closing))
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
                let _running = launcher.running();
                tokio::select! {
                    _ = &mut stopping => {}
                    _ = closing.wait_for(|stop| *stop) => {}
                    _ = stream.message() => {}
                }
            }
            Ok(())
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
