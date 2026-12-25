use anyhow::{Context as _, Result, ensure};
use gitterm_core::remote::{
    client::{RemoteAgentBackend, RemoteAgentClientError},
    config::{RemoteAgentAuthConfig, RemoteAgentConfig},
};
use std::{net::SocketAddr, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader},
    process::Command,
    sync::oneshot,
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

pub(super) fn start(
    roots: &gitterm_core::preview::Preview,
    source: &Path,
) -> Result<(Child, crate::local_agent::PreviewTaskLink)> {
    #[cfg(not(test))]
    let executable = {
        let home = dirs::home_dir().context("resolve home for Preview task agent")?;
        crate::local_agent::attach_binary(&std::env::current_exe()?, &home)
    };
    #[cfg(test)]
    let executable = crate::chat::agent_fixture::fixture_binary();
    ensure!(
        executable.is_file(),
        "Install the GitTerm agent to use Preview tasks"
    );
    let scratch = tempfile::Builder::new()
        .prefix("task-agent-")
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
    let token = scratch.path().join("agent/token");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (ready, address) = std::sync::mpsc::sync_channel(1);
    let (stop, stopping) = oneshot::channel();
    let supervisor = std::thread::Builder::new()
        .name("preview-task-agent".into())
        .spawn(move || runtime.block_on(supervise(&executable, scratch.path(), ready, stopping)))?;
    let child = Child { stop, supervisor };
    let address = address
        .recv()
        .context("Preview task agent did not start")??;
    roots.scoped(&token)?;
    let metadata = std::fs::symlink_metadata(&token)?;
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
    Ok((
        child,
        crate::local_agent::PreviewTaskLink { agent, backend },
    ))
}

async fn supervise(
    executable: &Path,
    scratch: &Path,
    ready: std::sync::mpsc::SyncSender<Result<SocketAddr>>,
    mut stopping: oneshot::Receiver<()>,
) -> Result<()> {
    let mut command = Command::new(executable);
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
    let mut child = command
        .args(["serve", "--preview-tasks"])
        .arg(scratch)
        .env("TMPDIR", scratch)
        .current_dir(scratch)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("start Preview task agent")?;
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
    let started = address.is_ok();
    if ready.send(address).is_ok() && started {
        tokio::select! {
            _ = &mut stopping => {}
            status = child.wait() => {
                ensure!(status?.success(), "Preview task agent stopped unexpectedly");
                return Ok(());
            }
        }
    }
    drop(child.stdin.take());
    match tokio::time::timeout(Duration::from_secs(8), child.wait()).await {
        Ok(status) => ensure!(
            status?.success(),
            "Preview task agent failed during shutdown"
        ),
        Err(_) => child.kill().await.context("reap Preview task agent")?,
    }
    Ok(())
}
