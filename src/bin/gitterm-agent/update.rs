use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use gitterm::agentd::{
    config::{AgentConfigFile, AGENT_VERSION},
    protocol::v6::{
        git_term_agent_client::GitTermAgentClient, lifecycle_client::LifecycleClient,
        AgentUpdatePolicy, ClaudeChatState, HandshakeRequest, HandshakeResponse,
        ListClaudeChatsRequest, ListSessionsRequest, RequestAgentUpdateRequest,
    },
    server::PROTOCOL_VERSION,
    update::{
        self,
        files::account_home,
        package,
        paths::Paths,
        receipt::{previous_failure, Receipt, UpdateKind, UpdateLock, UpdatePolicy, UpdateState},
    },
};
use tonic::{
    transport::{Channel, Endpoint},
    Request,
};

use super::{install, DEFAULT_ADDR};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Debug, Default)]
struct Options {
    package: Option<PathBuf>,
    restart: bool,
    retry_failed: bool,
    legacy_install: bool,
}

fn options(mut args: impl Iterator<Item = String>, install: bool) -> Result<Options> {
    let mut options = Options {
        legacy_install: install,
        ..Options::default()
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--package" if !install && options.package.is_none() => {
                options.package = Some(PathBuf::from(super::next_arg(&mut args, "--package")?));
            }
            "--restart-agent" => options.restart = true,
            "--retry-failed-package" => options.retry_failed = true,
            _ => return Err(format!("unknown agent install option {arg}").into()),
        }
    }
    Ok(options)
}

pub(super) async fn run(args: impl Iterator<Item = String>, legacy_install: bool) -> Result<()> {
    let options = options(args, legacy_install)?;
    if [
        "GITTERM_V6_CONFIG_DIR",
        "GITTERM_V6_AGENT_CONFIG_DIR",
        "GITTERM_GPUI_CONFIG_DIR",
    ]
    .into_iter()
    .any(|key| std::env::var_os(key).is_some())
    {
        return Err("agent install and update require the default installation".into());
    }
    let (home, source, paths) = tokio::task::spawn_blocking(|| -> Result<_> {
        let home = account_home()?;
        if let Some(configured) = std::env::var_os("HOME") {
            if PathBuf::from(configured).canonicalize()? != home.canonicalize()? {
                return Err("agent install requires the account home".into());
            }
        }
        let source = std::env::current_exe()?.canonicalize()?;
        let root = home.join(".config/gitterm-v6-agent");
        if !root.try_exists()? {
            install::prepare_install_root(&home)?;
        }
        let paths = Paths::live()?;
        Ok((home, source, paths))
    })
    .await??;
    let packaged = options.package.clone().or_else(|| {
        let app = source.parent()?.parent()?.parent()?;
        (app.extension()?.to_str()? == "app").then(|| app.to_owned())
    });
    if try_first_install(&paths, &source, packaged.as_deref(), &options).await? {
        return Ok(());
    }
    let app =
        packaged.ok_or("run the verified GPUI bundle's installer to update the existing agent")?;
    let app = tokio::task::spawn_blocking(move || -> Result<_> {
        let app = package::resolve_package(&app, &app)?;
        if package::package_binary(&app).canonicalize()? != source {
            return Err("update must run from the requested app bundle".into());
        }
        Ok(app)
    })
    .await??;
    let hash = {
        let paths = paths.clone();
        let app = app.clone();
        let legacy = options.legacy_install;
        let retry = options.retry_failed;
        tokio::task::spawn_blocking(move || -> Result<String> {
            let lock = UpdateLock::acquire(&paths.root, Duration::from_secs(10))?;
            let existing = lock.read()?;
            if legacy
                && existing
                    .as_ref()
                    .is_some_and(|receipt| !receipt.state.is_end() || !receipt.finalized)
            {
                return Err("another agent update is unfinished".into());
            }
            let hash = package::package_hash(&app)?;
            if let Some(failure) = previous_failure(&paths.root, &hash)? {
                if !retry {
                    return Err(format!("package_failed_before {hash}: {}", failure.detail).into());
                }
            }
            Ok(hash)
        })
        .await??
    };
    let connection = tokio::time::timeout(Duration::from_secs(6), inspect(&paths)).await;
    let (running, connection) = match connection {
        Ok(Ok(value)) => value,
        _ => (None, None),
    };
    if let Some(running) = running.as_ref().filter(|running| {
        running
            .capabilities
            .iter()
            .any(|value| value == "agent_update_v1")
    }) {
        let connection = connection
            .as_ref()
            .ok_or("the running agent's update listener is unavailable")?;
        let channel = connection
            .owner
            .clone()
            .unwrap_or_else(|| connection.legacy.clone());
        record_package(&paths, &home, &app).await?;
        let mut request_id = update::automatic_id(&running.agent_version, AGENT_VERSION, &hash);
        if options.legacy_install {
            request_id.insert_str(0, "install:");
        }
        let mut request = Request::new(RequestAgentUpdateRequest {
            request_id,
            policy: if options.restart {
                AgentUpdatePolicy::Now
            } else {
                AgentUpdatePolicy::WhenIdle
            }
            .into(),
            retry_failed_package: options.retry_failed,
        });
        add_headers(&mut request, connection.bearer.as_deref())?;
        let receipt = LifecycleClient::new(channel)
            .request_update(request)
            .await?
            .into_inner();
        wait_and_report(&paths, &receipt.request_id, &receipt.blocked_by).await?;
        if legacy_install {
            retire_iced(home).await?;
        }
        return Ok(());
    }

    record_package(&paths, &home, &app).await?;
    let policy = if options.restart {
        UpdatePolicy::Now
    } else {
        UpdatePolicy::WhenIdle
    };
    let receipt = update::stage(
        &paths,
        &app,
        None,
        UpdateKind::Transition,
        policy,
        options.retry_failed,
        options.legacy_install,
    )
    .await?;
    if let Some(running) = running.as_ref() {
        let Some(connection) = connection else {
            return Err("agent status channel disappeared".into());
        };
        let activity = read_legacy_activity(running, connection).await?;
        if activity.busy() && !options.restart {
            println!("Agent update pending. Run the installer with --restart-agent when ready to interrupt the active work.");
            return Ok(());
        }
    } else if !options.restart
        && tokio::task::spawn_blocking(update::installed_agent_running).await??
    {
        println!("Agent update pending. The running agent did not report its activity. Use --restart-agent to approve a restart.");
        return Ok(());
    }
    if receipt.state == UpdateState::Staged {
        tokio::task::spawn_blocking(update::apply_update).await??;
    }
    wait_and_report(&paths, &receipt.request_id, &[]).await?;
    if legacy_install {
        retire_iced(home).await?;
    }
    Ok(())
}

async fn try_first_install(
    paths: &Paths,
    source: &Path,
    packaged: Option<&Path>,
    options: &Options,
) -> Result<bool> {
    let root = paths.root.clone();
    let lock =
        tokio::task::spawn_blocking(move || UpdateLock::acquire(&root, Duration::from_secs(10)))
            .await??;
    if !update::needs_first_install(paths, &lock).await? {
        return Ok(false);
    }

    let probe_paths = paths.clone();
    let (job, both_missing) = tokio::task::spawn_blocking(move || -> Result<_> {
        Ok((
            update::installed_agent_job(&probe_paths)?,
            install::missing_pair(&probe_paths)?,
        ))
    })
    .await??;
    if !both_missing && job.is_some_and(|pid| pid.is_some()) {
        return Err("The running agent has an incomplete installation and no verified backup. Stop it before reinstalling.".into());
    }
    let activity = async {
        let (running, connection) = inspect(paths).await?;
        let running = running.ok_or("running agent version unavailable")?;
        let connection = connection.ok_or("running agent connection unavailable")?;
        read_legacy_activity(&running, connection).await
    };
    if !may_reinstall(job, options.restart, activity).await {
        println!("Agent reinstall pending. Rerun with --restart-agent to end open agent work.");
        return Ok(true);
    }

    let paths = paths.clone();
    let source = source.to_owned();
    let packaged = packaged.map(Path::to_owned);
    let legacy = options.legacy_install;
    tokio::task::spawn_blocking(move || -> Result<()> {
        let source = match packaged.as_deref() {
            Some(package) => {
                let package = package::resolve_package(package, package)?;
                let binary = package::package_binary(&package);
                if binary.canonicalize()? != source {
                    return Err("first install must run from the requested app bundle".into());
                }
                binary
            }
            None if legacy => source,
            None => return Err("update requires --package <app>".into()),
        };
        install::install_first(&paths, &source, packaged.as_deref(), job, &lock)
    })
    .await??;
    println!("done {AGENT_VERSION}");
    Ok(true)
}

async fn may_reinstall(
    job: Option<Option<i32>>,
    restart: bool,
    activity: impl std::future::Future<Output = Result<LegacyActivity>>,
) -> bool {
    restart
        || job.flatten().is_none()
        || matches!(
            tokio::time::timeout(Duration::from_secs(6), activity).await,
            Ok(Ok(status)) if !status.busy()
        )
}

#[derive(Default)]
struct LegacyActivity {
    tasks: u64,
    chats: usize,
    terminals: usize,
}

impl LegacyActivity {
    fn busy(&self) -> bool {
        self.tasks != 0 || self.chats != 0 || self.terminals != 0
    }
}

async fn read_legacy_activity(
    running: &HandshakeResponse,
    connection: Connection,
) -> Result<LegacyActivity> {
    let activity = handshake(connection.legacy.clone(), connection.bearer.as_deref()).await?;
    let mut request = Request::new(ListSessionsRequest::default());
    add_headers(&mut request, connection.bearer.as_deref())?;
    let mut client = GitTermAgentClient::new(connection.legacy);
    let terminals = client
        .list_sessions(request)
        .await?
        .into_inner()
        .sessions
        .into_iter()
        .filter(|session| session.running)
        .count();
    let chats =
        if running.capabilities.iter().any(|item| {
            item == gitterm_core::harness::remote_chat::CLAUDE_CHAT_PERSISTENT_CAPABILITY
        }) {
            let mut request = Request::new(ListClaudeChatsRequest::default());
            add_headers(&mut request, connection.bearer.as_deref())?;
            client
                .list_claude_chats(request)
                .await?
                .into_inner()
                .chats
                .iter()
                .filter(|chat| chat.state() != ClaudeChatState::Idle)
                .count()
        } else {
            0
        };
    println!(
        "Agent {} has {} active tasks, {} busy chats and {} terminals",
        activity.agent_version, activity.task_activity, chats, terminals
    );
    Ok(LegacyActivity {
        tasks: activity.task_activity,
        chats,
        terminals,
    })
}

async fn retire_iced(home: PathBuf) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        super::desktop_install::retire_if_iced_closed(
            &home,
            None,
            gitterm::iced_retirement::ensure_not_running,
        );
    })
    .await?;
    Ok(())
}

async fn record_package(paths: &Paths, home: &Path, app: &Path) -> Result<()> {
    let root = paths.root.clone();
    let home = home.to_owned();
    let app = app.to_owned();
    tokio::task::spawn_blocking(move || {
        let lock = UpdateLock::acquire(&root, Duration::from_secs(10))?;
        if lock
            .read()?
            .is_none_or(|receipt| receipt.finalized && receipt.state.is_end())
        {
            install::write_install_settings(&home, Some(&app))?;
        }
        Ok(())
    })
    .await?
}

struct Connection {
    owner: Option<Channel>,
    legacy: Channel,
    bearer: Option<String>,
}

async fn inspect(paths: &Paths) -> Result<(Option<HandshakeResponse>, Option<Connection>)> {
    let token = tokio::fs::read_to_string(paths.token())
        .await?
        .trim()
        .to_owned();
    let root = paths.root.clone();
    let owner = tokio::task::spawn_blocking(move || {
        gitterm_core::remote::stage4_client::LocalAgent::read(&root)
    })
    .await?;
    if let Ok(owner) = owner {
        if let Ok(channel) =
            gitterm_core::remote::local_owner::channel(owner.address, token.clone(), None).await
        {
            let info = handshake(channel.clone(), None).await?;
            return Ok((
                Some(info),
                Some(Connection {
                    owner: Some(channel.clone()),
                    legacy: channel,
                    bearer: None,
                }),
            ));
        }
    }
    let config_path = paths.root.join("config.json");
    let config = tokio::task::spawn_blocking(move || AgentConfigFile::load_from_path(&config_path))
        .await??
        .unwrap_or_default();
    let addr = config
        .bind_addr
        .as_deref()
        .unwrap_or(DEFAULT_ADDR)
        .parse::<std::net::SocketAddr>()?;
    let addr = gitterm_core::remote::task_host_link::local_address(addr);
    let channel = Endpoint::from_shared(format!("http://{addr}"))?
        .connect()
        .await?;
    let info = handshake(channel.clone(), Some(&token)).await?;
    Ok((
        Some(info),
        Some(Connection {
            owner: None,
            legacy: channel,
            bearer: Some(token),
        }),
    ))
}

fn add_headers<T>(request: &mut Request<T>, bearer: Option<&str>) -> Result<()> {
    use gitterm_core::stage4;
    let metadata = request.metadata_mut();
    metadata.insert(stage4::REQUEST_CAPABILITY, stage4::REQUEST_VERSION.parse()?);
    metadata.insert(
        stage4::STORES_HEADER,
        stage4::stores_header_value(stage4::CLIENT_STORES).parse()?,
    );
    if let Some(bearer) = bearer {
        metadata.insert("authorization", format!("Bearer {bearer}").parse()?);
    }
    Ok(())
}

async fn handshake(channel: Channel, bearer: Option<&str>) -> Result<HandshakeResponse> {
    let mut request = Request::new(HandshakeRequest {
        client_name: "GitTerm installer".into(),
        client_version: AGENT_VERSION.into(),
        protocol_version: PROTOCOL_VERSION,
    });
    add_headers(&mut request, bearer)?;
    Ok(GitTermAgentClient::new(channel)
        .handshake(request)
        .await?
        .into_inner())
}

async fn wait_and_report(paths: &Paths, request: &str, blocked_by: &[String]) -> Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    loop {
        let Some(receipt) = read_receipt(paths).await? else {
            return Err("the agent update did not publish a receipt".into());
        };
        if receipt.request_id != request {
            return Err("the agent update receipt was superseded".into());
        }
        match receipt.state {
            UpdateState::Done if receipt.finalized => {
                println!("done {}", receipt.to);
                return Ok(());
            }
            UpdateState::RolledBack | UpdateState::Failed | UpdateState::Cancelled
                if receipt.finalized =>
            {
                let detail = receipt
                    .last_error
                    .as_ref()
                    .map(|error| error.detail.as_str())
                    .unwrap_or("no cause recorded");
                let state = match receipt.state {
                    UpdateState::RolledBack => "rolled_back",
                    UpdateState::Cancelled => "cancelled",
                    _ => "failed",
                };
                return Err(format!("{state}: {detail}").into());
            }
            _ => {}
        }
        if tokio::time::Instant::now() >= deadline {
            if matches!(
                receipt.state,
                UpdateState::Staged | UpdateState::UpdatePending
            ) {
                println!(
                    "Agent update pending. blocked_by: {}",
                    blocked_by.join(", ")
                );
                return Ok(());
            }
            return Err("agent update did not finish within two minutes".into());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

pub(super) async fn rollback_installed(before_done: bool) -> Result<()> {
    let paths = tokio::task::spawn_blocking(Paths::live).await??;
    let receipt = read_receipt(&paths)
        .await?
        .ok_or("no agent update receipt")?;
    let transition = receipt.kind == UpdateKind::Transition
        && matches!(
            receipt.state,
            UpdateState::Activating | UpdateState::Starting
        );
    update::rollback(before_done || transition).await?;
    let rolled = read_receipt(&paths).await?.ok_or("no rollback receipt")?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    while tokio::time::Instant::now() < deadline {
        let current = read_receipt(&paths)
            .await?
            .ok_or("rollback receipt disappeared")?;
        if current.request_id != rolled.request_id {
            return Err("rollback receipt was superseded".into());
        }
        if current.state == UpdateState::RolledBack && current.finalized {
            println!("rolled_back");
            return Ok(());
        }
        if current.state == UpdateState::Failed {
            return Err(current
                .last_error
                .map(|error| error.detail)
                .unwrap_or_else(|| "agent rollback failed".into())
                .into());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Err("agent rollback did not finish within two minutes".into())
}

async fn read_receipt(paths: &Paths) -> Result<Option<Receipt>> {
    let root = paths.root.clone();
    Ok(tokio::task::spawn_blocking(move || Receipt::read(&root)).await??)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn missing_installation_files_do_not_bypass_a_loaded_agents_idle_gate() {
        let loaded = Some(Some(123));
        let terminals = || async {
            Ok(LegacyActivity {
                terminals: 1,
                ..Default::default()
            })
        };
        assert!(!may_reinstall(loaded, false, terminals()).await);
        assert!(may_reinstall(loaded, true, terminals()).await);
        assert!(!may_reinstall(loaded, false, async { Err("unreachable".into()) }).await);
        assert!(may_reinstall(loaded, false, async { Ok(LegacyActivity::default()) }).await);
        assert!(may_reinstall(None, false, std::future::pending()).await);
    }
}
