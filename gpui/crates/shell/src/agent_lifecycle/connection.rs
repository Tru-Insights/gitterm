use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use gitterm_core::remote::{
    client::{PROTOCOL_VERSION, local_desktop_headers, local_owner_headers},
    lifecycle::{PACKAGE_FAILED_BEFORE, automatic_id, decode_update_refusal, fingerprint},
    local_owner::{self, ConnectionState},
    protocol::v6::{
        self as pb, git_term_agent_client::GitTermAgentClient, lifecycle_client::LifecycleClient,
    },
    stage4_client::LocalAgent,
};
use tokio::{
    sync::{Mutex, OnceCell, mpsc, watch},
    time::Instant,
};
use tonic::{Code, Request, Status, Streaming, transport::Channel};

use super::{
    Mode,
    row::{self, APP_OLDER, Action, Environment, Row},
};
use crate::os_activation::{self, Installation};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RECONNECT: Duration = Duration::from_secs(30);
const STARTING: Duration = Duration::from_secs(15);
const BUILD: Option<&str> = option_env!("GITTERM_V6_AGENT_BUILD_VERSION");

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Command {
    Start,
    UpdateWhenIdle(String),
    UpdateNow(String),
    ConfirmUpdateNow(String, row::UpdateOffer),
    Cancel(String),
}

fn owner_request<T>(message: T) -> Request<T> {
    let mut request = Request::new(message);
    local_owner_headers(&mut request);
    request
}

pub(super) struct Bundle {
    sha256: String,
}

fn environment(owner: &OwnerTransport) -> Result<Environment, String> {
    let root = owner.root()?;
    let installation = (!os_activation::isolated())
        .then(os_activation::account_home)
        .and_then(Result::ok)
        .map(Installation::new)
        .filter(|installation| {
            gitterm_core::state_lock::resolve_root(&installation.root())
                .is_ok_and(|default| default == root)
        });
    let app = std::env::current_exe()
        .and_then(|exe| exe.canonicalize())
        .ok()
        .and_then(|exe| {
            let macos = exe.parent()?;
            let contents = macos.parent()?;
            let app = contents.parent()?;
            (macos.ends_with("MacOS")
                && contents.ends_with("Contents")
                && app.extension().is_some_and(|ext| ext == "app"))
            .then(|| app.to_owned())
        });
    Ok(Environment {
        root,
        installation,
        app,
        build: BUILD,
    })
}

#[derive(serde::Deserialize)]
struct RecordedPackage {
    package_path: Option<PathBuf>,
}

async fn is_recorded_package(root: PathBuf, app: PathBuf) -> bool {
    tokio::task::spawn_blocking(move || {
        fs::read(root.join("config.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<RecordedPackage>(&bytes).ok())
            .and_then(|config| config.package_path)
            .and_then(|path| path.canonicalize().ok())
            .is_some_and(|path| path == app)
    })
    .await
    .unwrap_or(false)
}

async fn target(
    package: &OnceCell<Option<Bundle>>,
    env: &Environment,
    hello: &pb::HandshakeResponse,
) -> Option<Target> {
    let to = env.build?;
    if !env.mutable(Mode::Live) || version_key(&hello.agent_version)? >= version_key(to)? {
        return None;
    }
    let app = env.app.clone()?;
    let bundle = package
        .get_or_init(|| async move {
            tokio::task::spawn_blocking(move || {
                let binary = app.join("Contents/MacOS/gitterm-v6-agent");
                let sha256 = fingerprint(fs::File::open(binary).ok()?).ok()?;
                Some(Bundle { sha256 })
            })
            .await
            .ok()
            .flatten()
        })
        .await
        .as_ref()?;
    Some(Target {
        id: automatic_id(&hello.agent_version, to, &bundle.sha256),
        version: to,
        sha256: bundle.sha256.clone(),
    })
}

fn version_key(version: &str) -> Option<(u64, u64, u64, u64)> {
    let (release, build) = version.split_once('+').unwrap_or((version, "0"));
    let mut parts = release.split('.');
    let key = (
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        build.split('.').next()?.parse().ok()?,
    );
    parts.next().is_none().then_some(key)
}

struct Target {
    id: String,
    version: &'static str,
    sha256: String,
}

#[derive(Debug)]
enum Down {
    Unavailable(String),
    Authentication,
    ClientFloor,
    AlreadyRunning(i32),
    Other(String),
}

#[derive(Clone)]
pub(crate) struct OwnerSocket {
    pub(crate) channel: Channel,
    pub(crate) hello: pb::HandshakeResponse,
    socket: watch::Receiver<ConnectionState>,
    generation: ConnectionState,
}

#[derive(Default)]
pub(crate) struct OwnerTransport {
    open: Mutex<Option<OwnerSocket>>,
    startup: Mutex<Option<Connection>>,
    #[cfg(feature = "stt")]
    dictation: watch::Sender<crate::dictation::Link>,
    #[cfg(test)]
    fixture_root: Option<PathBuf>,
}

impl OwnerTransport {
    #[cfg(not(test))]
    fn root(&self) -> Result<PathBuf, String> {
        super::super::system_agent_root()
    }

    /// Tests share the user's environment, so only a fixture names a root.
    #[cfg(test)]
    fn root(&self) -> Result<PathBuf, String> {
        self.fixture_root
            .clone()
            .ok_or_else(|| "tests never reach the installed agent".into())
    }

    async fn connect(&self, root: PathBuf) -> Result<OwnerSocket, Down> {
        let mut connection = self.open.lock().await;
        if let Some(open) = connection.as_ref().filter(|open| {
            matches!(open.generation, ConnectionState::Connected(_))
                && *open.socket.borrow() == open.generation
        }) {
            return Ok(open.clone());
        }
        *connection = None;
        let opened = OwnerSocket::open(root).await?;
        *connection = Some(opened.clone());
        Ok(opened)
    }

    pub(crate) async fn admit_startup(&self) -> Result<(), i32> {
        let Ok(root) = self.root() else { return Ok(()) };
        let attempt = tokio::time::timeout(CONNECT_TIMEOUT, async {
            let socket = self.connect(root).await?;
            if !capability(
                &socket.hello,
                gitterm_core::remote::lifecycle::GPUI_CLAIM_CAPABILITY,
            ) {
                return Ok(None);
            }
            Connection::open(socket).await.map(Some)
        })
        .await;
        match attempt {
            Ok(Err(Down::AlreadyRunning(pid))) => Err(pid),
            Ok(Ok(connection)) => {
                *self.startup.lock().await = connection;
                Ok(())
            }
            _ => Ok(()),
        }
    }

    async fn monitor_connection(&self, root: PathBuf) -> Result<Connection, Down> {
        let socket = self.connect(root).await?;
        #[cfg(feature = "stt")]
        self.dictation.send_replace(
            if capability(&socket.hello, "dictation_v1")
                && socket.hello.protocol_version >= PROTOCOL_VERSION
            {
                crate::dictation::Link::Connected(socket.channel.clone())
            } else {
                crate::dictation::Link::Unavailable(crate::dictation::Notice::UpdateAgent)
            },
        );
        if let Some(connection) = self.startup.lock().await.take()
            && *connection.socket.borrow() == socket.generation
        {
            return Ok(connection);
        }
        Connection::open(socket).await
    }

    pub(crate) async fn for_preview(&self) -> Result<OwnerSocket, String> {
        let unavailable = || crate::preview_launch::NEEDS_AGENT.to_owned();
        let root = self.root();
        let root = root.map_err(|_| unavailable())?;
        match tokio::time::timeout(CONNECT_TIMEOUT, self.connect(root)).await {
            Ok(Ok(connection)) => Ok(connection),
            Ok(Err(Down::ClientFloor)) => Err(APP_OLDER.into()),
            _ => Err(unavailable()),
        }
    }

    pub(crate) async fn preview_launch_socket(&self) -> Result<Option<OwnerSocket>, String> {
        match self.for_preview().await {
            Ok(socket) => Ok(Some(socket)),
            Err(error) if error == crate::preview_launch::NEEDS_AGENT => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn wait_for_close(&self) {
        let Some(connection) = self.open.lock().await.clone() else {
            return;
        };
        let mut socket = connection.socket;
        let _ = socket
            .wait_for(|state| *state != connection.generation)
            .await;
    }

    #[cfg(feature = "stt")]
    pub(crate) fn dictation_link(&self) -> watch::Receiver<crate::dictation::Link> {
        self.dictation.subscribe()
    }

    #[cfg(test)]
    pub(super) fn fixture(root: PathBuf) -> Self {
        Self {
            fixture_root: Some(root),
            ..Self::default()
        }
    }
}

impl From<Status> for Down {
    fn from(status: Status) -> Self {
        if let Some(pid) = gitterm_core::remote::lifecycle::other_gpui_pid(&status) {
            return Self::AlreadyRunning(pid);
        }
        match status.code() {
            Code::Unauthenticated => Self::Authentication,
            Code::FailedPrecondition
                if status
                    .message()
                    .starts_with(gitterm_core::stage4::UPDATE_APP) =>
            {
                Self::ClientFloor
            }
            Code::Unavailable => Self::Unavailable(status.message().into()),
            code => Self::Other(format!(
                "The agent did not answer the health request ({code}): {}",
                status.message()
            )),
        }
    }
}

struct Connection {
    client: LifecycleClient<Channel>,
    hello: pb::HandshakeResponse,
    socket: watch::Receiver<ConnectionState>,
    updates: Option<Streaming<pb::AgentHealth>>,
    health: Option<pb::AgentHealth>,
}

impl OwnerSocket {
    async fn open(root: PathBuf) -> Result<Self, Down> {
        let agent = tokio::task::spawn_blocking(move || LocalAgent::read(&root))
            .await
            .map_err(|error| Down::Other(error.to_string()))?
            .map_err(|error| {
                if error.is_startup_unavailable() {
                    Down::Unavailable(error.to_string())
                } else {
                    Down::Other(error.to_string())
                }
            })?;
        let (channel, socket) = local_owner::channel_with_connection(&agent, None)
            .await
            .map_err(|error| {
                if local_owner::transport_authentication_failed(&error) {
                    Down::Authentication
                } else if local_owner::transport_unavailable(&error) {
                    Down::Unavailable(error.to_string())
                } else {
                    Down::Other(error.to_string())
                }
            })?;
        let mut request = Request::new(pb::HandshakeRequest {
            client_name: "GitTerm V6 desktop".into(),
            client_version: BUILD.unwrap_or(env!("CARGO_PKG_VERSION")).into(),
            protocol_version: PROTOCOL_VERSION,
        });
        local_desktop_headers(&mut request, std::process::id());
        let hello = GitTermAgentClient::new(channel.clone())
            .handshake(request)
            .await?
            .into_inner();
        let generation = *socket.borrow();
        Ok(Self {
            channel,
            hello,
            socket,
            generation,
        })
    }
}

impl Connection {
    async fn open(
        OwnerSocket {
            channel,
            hello,
            socket,
            ..
        }: OwnerSocket,
    ) -> Result<Self, Down> {
        let mut client = LifecycleClient::new(channel);
        let updates = if capability(&hello, "lifecycle_v1") {
            match client.watch(owner_request(pb::WatchHealthRequest {})).await {
                Ok(response) => Some(response.into_inner()),
                Err(status) if status.code() == Code::Unimplemented => None,
                Err(status) => return Err(status.into()),
            }
        } else {
            None
        };
        Ok(Self {
            client,
            hello,
            socket,
            updates,
            health: None,
        })
    }

    async fn request(&mut self, command: Command) -> Result<(), Box<Status>> {
        let (request_id, policy, expected_activity) = match command {
            Command::UpdateWhenIdle(id) => (id, pb::AgentUpdatePolicy::WhenIdle, None),
            Command::ConfirmUpdateNow(id, offer) if offer.checks_activity => {
                (id, pb::AgentUpdatePolicy::Now, offer.activity)
            }
            Command::ConfirmUpdateNow(id, _) => (id, pb::AgentUpdatePolicy::Now, None),
            Command::UpdateNow(_) => return Ok(()),
            Command::Cancel(request_id) => {
                self.client
                    .cancel_update(owner_request(pb::CancelAgentUpdateRequest { request_id }))
                    .await
                    .map_err(Box::new)?;
                return Ok(());
            }
            Command::Start => return Ok(()),
        };
        self.client
            .request_update(owner_request(pb::RequestAgentUpdateRequest {
                request_id,
                policy: policy.into(),
                retry_failed_package: false,
                expected_activity,
            }))
            .await
            .map_err(Box::new)?;
        Ok(())
    }
}

fn capability(hello: &pb::HandshakeResponse, name: &str) -> bool {
    hello
        .capabilities
        .iter()
        .any(|capability| capability == name)
}

async fn next_health(
    updates: &mut Option<Streaming<pb::AgentHealth>>,
) -> Option<Result<pb::AgentHealth, Status>> {
    match updates {
        Some(updates) => updates.message().await.transpose(),
        None => std::future::pending().await,
    }
}

#[derive(serde::Deserialize)]
struct ReceiptStatus {
    state: String,
    last_error: Option<ReceiptFailure>,
}

#[derive(serde::Deserialize)]
struct ReceiptFailure {
    code: String,
    detail: String,
}

fn read_receipt(root: &Path) -> Option<ReceiptStatus> {
    let file =
        gitterm_core::state_lock::checked_state_file(&root.join(".agent-update.json")).ok()?;
    serde_json::from_reader(file).ok()
}

async fn classify(env: &Environment, mode: Mode, error: &Down, starting: Option<Instant>) -> Row {
    if mode == Mode::Preview {
        return env.preview_down();
    }
    if matches!(error, Down::Authentication) {
        return env.authentication(mode);
    }
    let Some(installation) = env.installation.clone() else {
        return Row::new(format!(
            "Start the agent for {} with its supervisor.",
            env.root.display()
        ));
    };
    let root = env.root.clone();
    let inspection = installation.clone();
    let result = tokio::task::spawn_blocking(move || {
        if !inspection.exists() {
            return None;
        }
        Some((inspection.validate_plist(), read_receipt(&root)))
    })
    .await;
    let (plist, receipt) = match result {
        Ok(Some(result)) => result,
        Ok(None) => return env.not_installed(mode),
        Err(error) => {
            return Row::new("Could not check the agent installation.").detail(error.to_string());
        }
    };
    if let Err(error) = plist {
        return env.plist_failed(mode, error);
    }
    if let Some(receipt) = receipt {
        if let Some(error) = receipt.last_error {
            let error = pb::AgentUpdateError {
                code: error.code,
                detail: error.detail,
                ..Default::default()
            };
            if let Some(row) = env.update_error(mode, &error) {
                return row;
            }
        }
        let state = match receipt.state.as_str() {
            "activating" => pb::LifecycleState::Activating,
            "starting" => pb::LifecycleState::Starting,
            "restoring" => pb::LifecycleState::Restoring,
            _ => pb::LifecycleState::Unspecified,
        };
        if let Some(row) = Environment::installing(state) {
            return row;
        }
    }
    if starting.is_some_and(|until| Instant::now() < until) {
        return Row::new("Starting the agent…");
    }
    match error {
        Down::Unavailable(reason) => match installation.job().await {
            Ok(job) => env.stopped(mode, job),
            Err(error) => {
                Row::new("Waiting for this Mac's agent.").detail(format!("{reason}\n{error}"))
            }
        },
        Down::Other(reason) => {
            Row::new("The agent's lifecycle status is unavailable.").detail(reason.clone())
        }
        Down::Authentication | Down::ClientFloor | Down::AlreadyRunning(_) => {
            unreachable!("handled before inspecting the installation")
        }
    }
}

fn publish(tx: &watch::Sender<Row>, row: Row) {
    tx.send_if_modified(|last| {
        if *last == row {
            return false;
        }
        *last = row;
        true
    });
}

pub(super) async fn run(
    package: Arc<OnceCell<Option<Bundle>>>,
    transport: Arc<OwnerTransport>,
    modes: watch::Receiver<Mode>,
    commands: mpsc::Receiver<Command>,
    rows: watch::Sender<Row>,
) {
    let owner = transport.clone();
    let env = match tokio::task::spawn_blocking(move || environment(&owner)).await {
        Ok(Ok(env)) => env,
        other => {
            let reason = match other {
                Ok(Err(reason)) => reason,
                Err(error) => error.to_string(),
                _ => unreachable!(),
            };
            publish(
                &rows,
                Row::new("Could not resolve this Mac's agent.").detail(reason),
            );
            return;
        }
    };
    monitor(env, package, transport, modes, commands, rows).await;
}

async fn monitor(
    env: Environment,
    package: Arc<OnceCell<Option<Bundle>>>,
    transport: Arc<OwnerTransport>,
    mut modes: watch::Receiver<Mode>,
    mut commands: mpsc::Receiver<Command>,
    rows: watch::Sender<Row>,
) {
    let mut delay = Duration::from_secs(1);
    let mut starting = None;
    let mut start_error = None;
    let mut rejected = None;
    loop {
        let result = match tokio::time::timeout(
            CONNECT_TIMEOUT,
            transport.monitor_connection(env.root.clone()),
        )
        .await
        {
            Ok(Ok(mut connection)) => {
                delay = Duration::from_secs(1);
                starting = None;
                start_error = None;
                connected(
                    &env,
                    &mut connection,
                    &package,
                    &mut modes,
                    &mut commands,
                    &rows,
                    &mut rejected,
                )
                .await
            }
            Ok(Err(error)) => error,
            Err(_) => Down::Unavailable("This Mac's agent did not answer in time.".into()),
        };
        #[cfg(feature = "stt")]
        transport
            .dictation
            .send_replace(crate::dictation::Link::Unavailable(match &result {
                Down::Authentication => crate::dictation::Notice::Authentication,
                Down::ClientFloor => crate::dictation::Notice::UpdateApp,
                _ => crate::dictation::Notice::AgentStopped,
            }));
        if let Down::AlreadyRunning(pid) = result {
            let mut row = Row::new(gitterm_core::remote::lifecycle::GPUI_ALREADY_RUNNING_MESSAGE);
            row.other_gpui = Some(pid);
            publish(&rows, row);
            return;
        }
        if matches!(result, Down::ClientFloor) {
            publish(&rows, Row::new(APP_OLDER));
            return;
        }
        let mode = *modes.borrow_and_update();
        let mut row = classify(&env, mode, &result, starting).await;
        if let Some(reason) = start_error.as_ref()
            && row.detail.is_none()
        {
            row = row.detail(reason);
        }
        let start_allowed = row
            .actions
            .iter()
            .any(|action| matches!(action, Action::Run(_, Command::Start)));
        publish(&rows, row);
        let sleep = starting
            .filter(|deadline| *deadline > Instant::now())
            .map_or(delay, |deadline| {
                delay.min(deadline.saturating_duration_since(Instant::now()))
            });
        let timer = tokio::time::sleep(sleep);
        tokio::pin!(timer);
        loop {
            tokio::select! {
                _ = &mut timer => {
                    delay = (delay * 2).min(MAX_RECONNECT);
                    break;
                }
                changed = modes.changed() => {
                    if changed.is_err() { return; }
                    break;
                }
                command = commands.recv() => {
                    let Some(command) = command else { return; };
                    if command != Command::Start || !start_allowed || !env.mutable(*modes.borrow()) {
                        continue;
                    }
                    publish(&rows, Row::new("Starting the agent…"));
                    let installation = env.installation.as_ref().expect("the Start action requires an installation");
                    let result = installation.start().await;
                    // The queue can hold one more click from the same Start offer.
                    let _ = commands.try_recv();
                    match result {
                        Ok(()) => {
                            starting = Some(Instant::now() + STARTING);
                            start_error = None;
                            delay = Duration::from_secs(1);
                        }
                        Err(error) => start_error = Some(error),
                    }
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) async fn audit_update(root: PathBuf) -> Box<Status> {
    let socket = OwnerTransport::fixture(root).for_preview().await.unwrap();
    let mut connection = Connection::open(socket).await.unwrap();
    // No package is recorded for this fixture. A structured agent refusal proves
    // that the real request arrived without handing off or restarting anything.
    connection
        .request(Command::ConfirmUpdateNow(
            "stage8-audit-no-package".into(),
            row::UpdateOffer {
                activity: None,
                checks_activity: true,
            },
        ))
        .await
        .unwrap_err()
}

#[cfg(test)]
#[path = "connection_tests.rs"]
mod tests;
#[cfg(test)]
pub(super) use tests::agent_without_folder_facts;

async fn connected(
    env: &Environment,
    connection: &mut Connection,
    package: &OnceCell<Option<Bundle>>,
    modes: &mut watch::Receiver<Mode>,
    commands: &mut mpsc::Receiver<Command>,
    rows: &watch::Sender<Row>,
    rejected: &mut Option<pb::AgentUpdateError>,
) -> Down {
    let can_update =
        capability(&connection.hello, "agent_update_v1") && connection.updates.is_some();
    let needs_protocol_update = connection.hello.protocol_version < PROTOCOL_VERSION;
    let is_older = env
        .build
        .and_then(version_key)
        .zip(version_key(&connection.hello.agent_version))
        .is_some_and(|(current, agent)| agent < current);
    let mut target = None;
    let mut package_matches = None;
    let mut auto_sent = false;
    // The agent answers a repeated id with the finished receipt, so each click needs its own.
    let mut click_id = uuid::Uuid::new_v4().to_string();
    let mut request_error = None;
    let mut content_epoch = None;
    loop {
        if !matches!(
            *connection.socket.borrow_and_update(),
            ConnectionState::Connected(_)
        ) {
            return Down::Unavailable("The agent connection closed.".into());
        }
        let mode = *modes.borrow_and_update();
        if can_update && env.mutable(mode) && package_matches.is_none() {
            let matched = match &env.app {
                Some(app) => is_recorded_package(env.root.clone(), app.clone()).await,
                None => false,
            };
            if matched && is_older {
                target = self::target(package, env, &connection.hello).await;
            }
            package_matches = Some(matched);
        }
        let failed = rejected.as_ref().filter(|failure| {
            target
                .as_ref()
                .is_some_and(|target| target.sha256 == failure.sha256)
        });
        let mut row = if mode == Mode::Preview {
            if !capability(
                &connection.hello,
                gitterm_core::remote::preview_chat::PREVIEW_AGENT_CAPABILITY,
            ) {
                env.preview_down()
            } else if let Some(health) = &connection.health {
                env.health(mode, health)
            } else {
                Row::new("Installed GitTerm agent reachable")
                    .detail(format!("Agent version {}", connection.hello.agent_version))
            }
        } else if let Some((failure, target)) = failed.zip(target.as_ref()) {
            env.failed_package(target.version, &failure.detail)
        } else if let Some(health) = connection.health.as_ref().filter(|health| {
            health.state() != pb::LifecycleState::Ready
                || health
                    .last_error
                    .as_ref()
                    .is_some_and(|error| env.update_error(mode, error).is_some())
                || (!is_older && !needs_protocol_update && can_update)
        }) {
            let mut row = env.health(mode, health);
            if package_matches != Some(true) {
                row.actions
                    .retain(|action| !matches!(action, Action::Run(_, Command::UpdateNow(_))));
            }
            row
        } else if target.is_some() && is_older && env.mutable(mode) {
            let mut row = Row::new("Update the agent to use this version of GitTerm.");
            row.actions.push(if mode == Mode::Safe {
                Action::Run("Update now", Command::UpdateNow(click_id.clone()))
            } else {
                Action::Run("Update agent", Command::UpdateWhenIdle(click_id.clone()))
            });
            if let Some(error) = connection
                .health
                .as_ref()
                .and_then(|health| health.last_error.as_ref())
            {
                row = row.detail(&error.detail);
            }
            row
        } else if !can_update || needs_protocol_update || (is_older && target.is_none()) {
            env.older(mode)
                .detail(format!("Agent version {}", connection.hello.agent_version))
        } else if let Some(health) = &connection.health {
            env.health(mode, health)
        } else {
            Row::connecting()
        };
        if let Some(reason) = request_error.as_ref() {
            row = row.detail(reason);
        }
        let accepting = connection.health.as_ref().is_none_or(|health| {
            matches!(
                health.state(),
                pb::LifecycleState::Ready | pb::LifecycleState::UpdatePending
            )
        });
        if accepting {
            use super::row::ContentActions;
            row.content_actions = if !needs_protocol_update
                && ["content_v1", "artifacts_v1", "logs_v1"]
                    .into_iter()
                    .all(|name| capability(&connection.hello, name))
            {
                ContentActions::Available(
                    *content_epoch
                        .get_or_insert_with(|| super::ActionAvailability::new(None).generation),
                )
            } else {
                ContentActions::UpdateAgent
            };
        } else {
            content_epoch = None;
        }
        let update_offer = row::UpdateOffer {
            activity: connection
                .health
                .as_ref()
                .and_then(|health| health.activity),
            checks_activity: capability(
                &connection.hello,
                gitterm_core::remote::lifecycle::CHECKED_UPDATE,
            ),
        };
        if row
            .actions
            .iter()
            .any(|action| matches!(action, Action::Run(_, Command::UpdateNow(_))))
        {
            row.update_offer = update_offer;
        }
        let allowed: Vec<_> = row
            .actions
            .iter()
            .filter_map(|action| match action {
                Action::Run(_, request) => Some(request.clone()),
                _ => None,
            })
            .collect();
        publish(rows, row);
        if mode == Mode::Live
            && !auto_sent
            && failed.is_none()
            && let Some(target) = &target
            && let Some(health) = &connection.health
            && !health
                .last_update
                .as_ref()
                .is_some_and(|last| last.state == "cancelled" && last.sha256 == target.sha256)
        {
            if !matches!(*connection.socket.borrow(), ConnectionState::Connected(_)) {
                return Down::Unavailable("The agent connection closed.".into());
            }
            auto_sent = true;
            request_error = update(
                connection,
                Command::UpdateWhenIdle(target.id.clone()),
                rejected,
            )
            .await;
            continue;
        }
        tokio::select! {
            biased;
            _ = connection.socket.changed() => (),
            health = next_health(&mut connection.updates) => match health {
                Some(Ok(health)) => { connection.health = Some(health); request_error = None; }
                Some(Err(error)) => return error.into(),
                None => return Down::Unavailable("The agent health stream ended.".into()),
            },
            changed = modes.changed() => if changed.is_err() { return Down::Other("The lifecycle panel closed.".into()); },
            command = commands.recv() => {
                let Some(command) = command else { return Down::Other("The lifecycle panel closed.".into()); };
                if !env.mutable(*modes.borrow()) {
                    continue;
                }
                match &command {
                    Command::ConfirmUpdateNow(id, offer) => {
                        if allowed.contains(&Command::UpdateNow(id.clone())) && offer.covers(update_offer) {
                            request_error = update(connection, command, rejected).await;
                            click_id = uuid::Uuid::new_v4().to_string();
                        } else {
                            request_error = Some(gitterm_core::remote::lifecycle::UPDATE_ACTIVITY_CHANGED_MESSAGE.into());
                        }
                    }
                    _ if allowed.contains(&command) && !matches!(command, Command::UpdateNow(_)) => {
                        request_error = update(connection, command, rejected).await;
                        click_id = uuid::Uuid::new_v4().to_string();
                    }
                    _ => {}
                }
            }
        }
    }
}

async fn update(
    connection: &mut Connection,
    command: Command,
    rejected: &mut Option<pb::AgentUpdateError>,
) -> Option<String> {
    let error = connection.request(command).await.err()?;
    if let Some(failure) =
        decode_update_refusal(&error).filter(|failure| failure.code == PACKAGE_FAILED_BEFORE)
    {
        *rejected = Some(failure);
        None
    } else {
        Some(error.message().to_owned())
    }
}
