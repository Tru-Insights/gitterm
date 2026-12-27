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

/// The app was installed, but this agent cannot schedule the upgrade.
pub(super) const UPDATE_NEEDS_RESTART: i32 = 3;

#[derive(Debug)]
pub(super) struct UpdateNeedsRestart(String);

impl std::fmt::Display for UpdateNeedsRestart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} Use the installed bundle's agent update command with --restart-agent to end that work and apply the update.",
            self.0
        )
    }
}

impl std::error::Error for UpdateNeedsRestart {}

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
    let (hash, repeated, resumes_transition) = {
        let paths = paths.clone();
        let app = app.clone();
        let legacy = options.legacy_install;
        let retry = options.retry_failed;
        let restart = options.restart;
        tokio::task::spawn_blocking(move || -> Result<_> {
            let lock = UpdateLock::acquire(&paths.root, Duration::from_secs(10))?;
            let existing = lock.read()?;
            let hash = package::package_hash(&app)?;
            if existing
                .as_ref()
                .is_some_and(|receipt| update::resumes_staged_transition(receipt, &app, &hash))
            {
                return Ok((hash, None, true));
            }
            if let Some(receipt) = existing.as_ref() {
                if !receipt.state.can_cancel() && !receipt.finalized {
                    if receipt.sha256 != hash {
                        return Err("another agent update is unfinished".into());
                    }
                    return Ok((hash, Some(receipt.clone()), false));
                }
                if receipt.state == UpdateState::Done
                    && receipt.finalized
                    && receipt.sha256 == hash
                    && gitterm::agentd::update::files::hash_file(&paths.binary)
                        .is_ok_and(|installed| installed == hash)
                    && gitterm::agentd::update::files::hash_file(&paths.plist)
                        .is_ok_and(|plist| receipt.candidate_plist_sha256.as_ref() == Some(&plist))
                {
                    return Ok((hash, Some(receipt.clone()), false));
                }
            }
            if legacy {
                if let Some(receipt) = existing {
                    // An offline restore can leave a finalized receipt for an
                    // image that is no longer installed.
                    let same = receipt.state != UpdateState::Done
                        && repeated_install(&receipt, &hash, retry);
                    if same && !resumes_install(&receipt, restart) {
                        return Ok((hash, Some(receipt), false));
                    }
                    if !same && (!receipt.state.is_end() || !receipt.finalized) {
                        return Err("another agent update is unfinished".into());
                    }
                }
            }
            if let Some(failure) = previous_failure(&paths.root, &hash)? {
                if !retry {
                    return Err(format!("package_failed_before {hash}: {}", failure.detail).into());
                }
            }
            Ok((hash, None, false))
        })
        .await??
    };
    if let Some(receipt) = repeated {
        if !receipt.state.can_cancel() && !receipt.finalized {
            return wait_and_report(&paths, &receipt.request_id, &[]).await;
        }
        return report_receipt(&receipt);
    }
    let connection = tokio::time::timeout(Duration::from_secs(6), inspect(&paths)).await;
    let (running, connection) = match connection {
        Ok(Ok(value)) => value,
        _ => (None, None),
    };
    let install_paths = paths.clone();
    let installed =
        tokio::task::spawn_blocking(move || install::installed_files(&install_paths)).await??;
    // A serving process can outlive damage to its installed pair. Use the
    // installer's guarded repair so it can prepare rollback from the retained pair.
    let serving_update = running
        .as_ref()
        .filter(|running| !resumes_transition && can_request_update(running, installed));
    let usable_pair = serving_update.is_some() && update::installed_pair_usable(&paths).await?;
    if let Some(running) = serving_update.filter(|_| usable_pair) {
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
            expected_activity: None,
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
    let check = async {
        if let Some((running, connection)) = running.as_ref().zip(connection) {
            require_idle(read_legacy_activity(running, connection)).await?;
        } else if tokio::task::spawn_blocking(update::installed_agent_running).await?? {
            return Err(unreported_agent_work().into());
        }
        Ok(())
    };
    finish_transition(&receipt, options.restart, check, |receipt| async move {
        tokio::task::spawn_blocking(move || update::apply_staged_update(receipt)).await??;
        Ok(())
    })
    .await?;
    wait_and_report(&paths, &receipt.request_id, &[]).await?;
    if legacy_install {
        retire_iced(home).await?;
    }
    Ok(())
}

async fn finish_transition<F>(
    receipt: &Receipt,
    restart: bool,
    check: impl std::future::Future<Output = Result<()>>,
    apply: impl FnOnce(Receipt) -> F,
) -> Result<()>
where
    F: std::future::Future<Output = Result<()>>,
{
    if !restart {
        check.await?;
    }
    if receipt.state == UpdateState::Staged {
        apply(receipt.clone()).await?;
    }
    Ok(())
}

fn can_request_update(info: &HandshakeResponse, files: (bool, bool)) -> bool {
    files == (true, true)
        && info
            .capabilities
            .iter()
            .any(|value| value == "agent_update_v1")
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
    let (job, (has_binary, has_plist)) = tokio::task::spawn_blocking(move || -> Result<_> {
        Ok((
            update::installed_agent_job(&probe_paths)?,
            install::installed_files(&probe_paths)?,
        ))
    })
    .await??;
    let expected_hash = if has_binary {
        package::verify_reinstall_signature(&paths.binary, source).await?
    } else {
        None
    };
    if (has_binary || has_plist) && job.is_some_and(|pid| pid.is_some()) {
        return Err("The running agent has an incomplete installation and no verified backup. Stop it before reinstalling.".into());
    }
    let activity = async {
        let (running, connection) = inspect(paths).await?;
        let running = running.ok_or("running agent version unavailable")?;
        let connection = connection.ok_or("running agent connection unavailable")?;
        read_legacy_activity(&running, connection).await
    };
    check_reinstall(job, options.restart, activity).await?;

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
        install::install_first(
            &paths,
            &source,
            expected_hash.as_deref(),
            packaged.as_deref(),
            job,
            &lock,
        )
    })
    .await??;
    println!("done {AGENT_VERSION}");
    Ok(true)
}

async fn check_reinstall(
    job: Option<Option<i32>>,
    restart: bool,
    activity: impl std::future::Future<Output = Result<LegacyActivity>>,
) -> Result<()> {
    if restart || job.flatten().is_none() {
        return Ok(());
    }
    require_idle(activity).await
}

async fn require_idle(
    activity: impl std::future::Future<Output = Result<LegacyActivity>>,
) -> Result<()> {
    match tokio::time::timeout(Duration::from_secs(6), activity).await {
        Ok(Ok(status)) if !status.busy() => Ok(()),
        Ok(Ok(status)) => Err(UpdateNeedsRestart(status.open_work_message()).into()),
        _ => Err(unreported_agent_work().into()),
    }
}

fn unreported_agent_work() -> UpdateNeedsRestart {
    UpdateNeedsRestart("The running agent could not report its open work.".into())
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

    fn open_work_message(&self) -> String {
        format!(
            "The agent still has {} active tasks, {} busy chats and {} open terminals.",
            self.tasks, self.chats, self.terminals,
        )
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

fn repeated_install(receipt: &Receipt, hash: &str, retry: bool) -> bool {
    if receipt.sha256 != hash || (retry && receipt.finalized && receipt.state.is_end()) {
        return false;
    }
    let id = update::automatic_id(&receipt.from, AGENT_VERSION, hash);
    match receipt.kind {
        UpdateKind::Update => receipt.request_id.strip_prefix("install:") == Some(id.as_str()),
        UpdateKind::Transition => {
            receipt.request_id == update::automatic_id(&receipt.from, &receipt.to, hash)
        }
        UpdateKind::Rollback => false,
    }
}

/// A staged transition has nobody else to apply it: the old agent knows no
/// updates, so each repeated install checks its open work again.
fn resumes_install(receipt: &Receipt, restart: bool) -> bool {
    (restart && receipt.state.can_cancel())
        || (receipt.kind == UpdateKind::Transition && receipt.state == UpdateState::Staged)
}

fn report_receipt(receipt: &Receipt) -> Result<()> {
    let state = receipt.state.as_str();
    match receipt.state {
        UpdateState::RolledBack | UpdateState::Failed | UpdateState::Cancelled => {
            let detail = receipt
                .last_error
                .as_ref()
                .map_or("no cause recorded", |error| error.detail.as_str());
            Err(format!("{state}: {detail}").into())
        }
        UpdateState::Done => {
            println!("done {}", receipt.to);
            Ok(())
        }
        _ => {
            println!("{state}");
            Ok(())
        }
    }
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
        if receipt.finalized && receipt.state.is_end() {
            return report_receipt(&receipt);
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
    async fn installer_update_busy_repeat_applies_the_same_staged_receipt() {
        let root = tempfile::tempdir().unwrap();
        let package = root.path().join("Fixture.app");
        let hash = "fixture-digest";
        let id = update::automatic_id("5.0.0", AGENT_VERSION, hash);
        let mut receipt: Receipt = serde_json::from_value(serde_json::json!({
            "request_id": id, "kind": "transition", "from": "5.0.0", "to": AGENT_VERSION,
            "package": package, "sha256": hash, "staged_identity": {"device": 1, "inode": 2},
            "policy": "when_idle", "state": "staged", "deadline_secs": 90, "finalized": false,
        }))
        .unwrap();
        let first = options(["--retry-failed-package".into()].into_iter(), false).unwrap();
        assert!(first.retry_failed);
        let error = finish_transition(
            &receipt,
            first.restart,
            require_idle(async {
                Ok(LegacyActivity {
                    terminals: 1,
                    ..Default::default()
                })
            }),
            |_| async { panic!("a busy old agent must keep the staged receipt") },
        )
        .await
        .unwrap_err();
        assert!(error.is::<UpdateNeedsRestart>());
        assert_eq!(UPDATE_NEEDS_RESTART, 3);
        let plain = options(std::iter::empty(), false).unwrap();
        assert!(!plain.retry_failed);
        assert!(update::resumes_staged_transition(&receipt, &package, hash));
        finish_transition(
            &receipt,
            plain.restart,
            require_idle(async { Ok(LegacyActivity::default()) }),
            |applied| async move {
                assert_eq!(applied.request_id, id);
                assert_eq!(applied.staged_identity.inode, 2);
                Ok(())
            },
        )
        .await
        .unwrap();
        receipt.request_id = "a different transition".into();
        assert!(!update::resumes_staged_transition(&receipt, &package, hash));
    }

    #[test]
    fn missing_files_use_guarded_installer_repair_instead_of_the_running_agent() {
        let current = HandshakeResponse {
            capabilities: vec!["agent_update_v1".into()],
            ..Default::default()
        };
        assert!(can_request_update(&current, (true, true)));
        for files in [(true, false), (false, true), (false, false)] {
            assert!(!can_request_update(&current, files));
        }
    }

    #[test]
    fn repeated_install_matches_the_original_request_and_package() {
        let hash = "fixture-digest";
        let bytes = serde_json::json!({
            "request_id": format!("install:{}", update::automatic_id("0.0.0", AGENT_VERSION, hash)),
            "kind": "update",
            "from": "0.0.0",
            "to": AGENT_VERSION,
            "package": "/fixture.app",
            "sha256": hash,
            "staged_identity": { "device": 1, "inode": 1 },
            "use_retained_backup": false,
            "policy": "when_idle",
            "state": "update_pending",
            "deadline_secs": 90,
            "finalized": false,
        });
        let mut receipt: Receipt = serde_json::from_value(bytes).unwrap();
        assert!(repeated_install(&receipt, hash, false));
        assert!(!repeated_install(&receipt, "another-hash", false));
        assert!(!resumes_install(&receipt, false));
        assert!(resumes_install(&receipt, true));
        let mut transition = receipt.clone();
        transition.kind = UpdateKind::Transition;
        transition.request_id = update::automatic_id("0.0.0", AGENT_VERSION, hash);
        transition.state = UpdateState::Staged;
        assert!(repeated_install(&transition, hash, false));
        assert!(resumes_install(&transition, false));
        transition.state = UpdateState::Activating;
        assert!(!resumes_install(&transition, false));
        receipt.state = UpdateState::RolledBack;
        receipt.finalized = true;
        assert!(repeated_install(&receipt, hash, false));
        assert!(!repeated_install(&receipt, hash, true));
        receipt.request_id = "another-request".into();
        assert!(!repeated_install(&receipt, hash, false));
    }

    #[tokio::test]
    async fn missing_installation_files_do_not_bypass_a_loaded_agents_idle_gate() {
        let loaded = Some(Some(123));
        let terminals = || async {
            Ok(LegacyActivity {
                terminals: 1,
                ..Default::default()
            })
        };
        let error = check_reinstall(loaded, false, terminals())
            .await
            .unwrap_err();
        assert!(error.is::<UpdateNeedsRestart>());
        assert!(error.to_string().contains("1 open terminals"));
        assert!(check_reinstall(loaded, true, terminals()).await.is_ok());
        assert!(
            check_reinstall(loaded, false, async { Err("unreachable".into()) })
                .await
                .is_err()
        );
        assert!(
            check_reinstall(loaded, false, async { Ok(LegacyActivity::default()) })
                .await
                .is_ok()
        );
        assert!(check_reinstall(None, false, std::future::pending())
            .await
            .is_ok());
    }
}
