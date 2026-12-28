//! Stage 4 (TRU-150, handoffs D and P): Live keeps no settings or layout
//! files of its own. It reads one host settings snapshot and its device's
//! presentation from the agent, held in memory and kept current by the
//! agent's watch streams, and sends every edit to the agent: owner groups
//! as `HostSettings.Patch`, chat picks as `RememberChatPick`, presentation
//! (theme, fonts, geometry, layout, selection) as shard patches through the
//! outbox, which survives the agent being down and the app quitting.
//!
//! Live connects here before anything mounts. The first proven handshake
//! moves the desktop settings (`ActivateDesktopState`); while this runs the
//! app holds no desktop lock and has no writer, and from then on the agent
//! holds the desktop `.task-host.lock` and is the only writer (review
//! finding 4).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gitterm_core::guidelines::GuidelinesSettings;
use gitterm_core::remote::protocol::v6 as pb;
use gitterm_core::remote::stage4_client::{
    self as client, DeviceVault, Stage4Error, Stage4Session,
};
use gitterm_core::settings::DesktopSettings;
use gitterm_core::stage4;
use gitterm_core::stage4_outbox::{self as outbox, Outbox, PendingPatch, SendOutcome};
use gitterm_core::stage4_settings::{self as view, GLOBAL_SHARD, GUIDELINES_GROUP};
use serde_json::{Map, Value};

/// Whether this build has cut over to the agent's settings and
/// presentation (the handoffs it names).
pub(crate) fn enabled() -> bool {
    stage4::CLIENT_STORES.contains(&stage4::HANDOFF_DESKTOP_SETTINGS)
}

/// A settings save in flight. Blocking: wait for it on a background thread.
pub(crate) type SettingsSave = Box<dyn FnOnce() -> Result<(), String> + Send>;

/// Save a settings edit in Live, to the agent: presentation keys to the
/// device shard, host groups as a `Patch`. `None` outside Live (Preview
/// saves no settings).
pub(crate) fn save_settings(
    cx: &gpui::App,
    edit: impl FnOnce(&mut DesktopSettings) + Send + 'static,
) -> Option<SettingsSave> {
    let live = cx.try_global::<Stage4Live>()?;
    let save = live.patch_settings(edit);
    let handle = live.0.runtime.handle().clone();
    Some(Box::new(move || handle.block_on(save)))
}

/// Save a chat pick (S17) in Live: `RememberChatPick`. `None` outside Live.
pub(crate) fn save_chat_pick(
    cx: &gpui::App,
    pick: pb::remember_chat_pick_request::Pick,
) -> Option<SettingsSave> {
    let live = cx.try_global::<Stage4Live>()?;
    let save = live.remember_chat_pick(pick);
    let handle = live.0.runtime.handle().clone();
    Some(Box::new(move || handle.block_on(save)))
}

/// Save a workspace sheet guidelines switch (S13) to the agent's
/// `guidelines` group. `None` for any other edit, or outside Live.
pub(crate) fn save_guidelines_edit(
    cx: &gpui::App,
    edit: &gitterm_core::workspace_settings::Edit,
    facts: Option<&pb::FolderGuidelines>,
) -> Option<SettingsSave> {
    use gitterm_core::workspace_settings::Edit;
    let live = cx.try_global::<Stage4Live>()?;
    if !matches!(
        edit,
        Edit::GuidelinesEnabled(_) | Edit::GuidelinesRepo { .. }
    ) {
        return None;
    }
    let edit = edit.clone();
    let facts = facts.cloned();
    let save = live.edit_guidelines(move |settings, revision| {
        match edit {
            Edit::GuidelinesEnabled(on) => settings.enabled = on,
            Edit::GuidelinesRepo { repo, enabled } => {
                let facts = facts
                    .filter(|facts| repo == Path::new(&facts.repo_path))
                    .ok_or("Loading guidelines for this repo…")?;
                if facts.settings_revision.is_none() {
                    return Err(gitterm_core::remote::content::UPDATE_AGENT.into());
                }
                if facts
                    .settings_revision
                    .is_some_and(|expected| expected != revision)
                {
                    return Err("The settings changed elsewhere; reopen them and try again.".into());
                }
                if enabled {
                    settings
                        .off_repos
                        .retain(|entry| !facts.exclusions.contains(entry));
                } else if !facts.off {
                    settings.off_repos.push(facts.repo_path);
                }
            }
            _ => unreachable!(),
        }
        Ok(())
    });
    let handle = live.0.runtime.handle().clone();
    Some(Box::new(move || handle.block_on(save)))
}

/// A workspace's device presentation shard key, as handoff P keyed its
/// layout: `ws-<workspace UID>` for a local workspace, the device-view key
/// for a remote one. `None` (legacy remote rows, or no UID yet): the layout
/// stays in memory.
pub(crate) fn workspace_shard(
    saved: &gitterm_core::workspace_config::WorkspaceConfig,
) -> Option<String> {
    use gitterm_core::remote::config::WorkspaceLocationConfig;
    if saved.is_legacy_remote() {
        return None;
    }
    match &saved.location {
        Some(WorkspaceLocationConfig::RemoteAgent {
            remote_id,
            workspace_id,
            ..
        }) => Some(format!("remote-{remote_id}-{workspace_id}")),
        _ => saved.workspace_uid.as_ref().map(|uid| format!("ws-{uid}")),
    }
}

/// The login Keychain, one generic password per account.
pub(crate) struct KeychainVault;

const KEYCHAIN_SERVICE: &str = "GitTerm V6 desktop device";

impl DeviceVault for KeychainVault {
    fn read(&self, account: &str) -> Result<Option<Vec<u8>>, String> {
        const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;
        match security_framework::passwords::get_generic_password(KEYCHAIN_SERVICE, account) {
            Ok(value) => Ok(Some(value)),
            Err(error) if error.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(None),
            Err(error) => Err(format!("read {account}: {error}")),
        }
    }
    fn write(&self, account: &str, value: &[u8]) -> Result<(), String> {
        security_framework::passwords::set_generic_password(KEYCHAIN_SERVICE, account, value)
            .map_err(|error| format!("save {account}: {error}"))
    }
    fn delete(&self, account: &str) -> Result<(), String> {
        const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;
        match security_framework::passwords::delete_generic_password(KEYCHAIN_SERVICE, account) {
            Ok(()) => Ok(()),
            Err(error) if error.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(()),
            Err(error) => Err(format!("delete {account}: {error}")),
        }
    }
}

/// How long the connect step waits for the agent.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Presentation changes go out once none arrived for this long, as one
/// patch per shard.
const COALESCE: Duration = Duration::from_millis(250);
const BACKOFF_MIN: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// Shown while the agent is down or refuses an edit.
pub(crate) const AGENT_DOWN_EDIT: &str =
    "Settings changes need this Mac's agent, which is not available. Start it and try again.";

/// The agent side, so tests can run without one.
#[derive(Clone)]
// The fake exists only in tests; boxing the real session would cost every call.
#[cfg_attr(test, allow(clippy::large_enum_variant))]
pub(crate) enum Transport {
    Agent(Stage4Session),
    #[cfg(test)]
    Fake(Arc<fake::FakeAgent>),
}

impl Transport {
    async fn patch_host_settings(
        &self,
        request_id: String,
        groups: Vec<pb::HostSettingsGroupPatch>,
    ) -> Result<Vec<pb::SettingsGroup>, Stage4Error> {
        match self {
            Self::Agent(session) => session
                .patch_host_settings(request_id, groups)
                .await
                .map(|receipt| receipt.groups),
            #[cfg(test)]
            Self::Fake(fake) => fake.patch_host_settings(groups),
        }
    }

    async fn remember_chat_pick(
        &self,
        request_id: String,
        pick: pb::remember_chat_pick_request::Pick,
    ) -> Result<Vec<pb::SettingsGroup>, Stage4Error> {
        match self {
            Self::Agent(session) => session
                .remember_chat_pick(request_id, pick)
                .await
                .map(|receipt| receipt.groups),
            #[cfg(test)]
            Self::Fake(fake) => fake.remember_chat_pick(pick),
        }
    }

    async fn patch_presentation(&self, patch: &PendingPatch) -> SendOutcome {
        let request = pb::PresentationPatchRequest {
            request_id: patch.request_id.clone(),
            shard: patch.shard.clone(),
            expected_revision: patch.expected_revision,
            fields_json: Value::Object(patch.fields.clone()).to_string(),
        };
        let result = match self {
            Self::Agent(session) => session
                .patch_presentation(request)
                .await
                .map(|receipt| receipt.shard.map_or(0, |shard| shard.revision)),
            #[cfg(test)]
            Self::Fake(fake) => fake.patch_presentation(request),
        };
        match result {
            Ok(revision) => SendOutcome::Applied(revision),
            Err(error) if error.is_conflict() => SendOutcome::Aborted,
            Err(error) if error.is_revoked() => SendOutcome::Revoked,
            Err(error) => SendOutcome::Retry(error.to_string()),
        }
    }

    async fn presentation(&self) -> Result<pb::PresentationSnapshot, Stage4Error> {
        match self {
            Self::Agent(session) => session.presentation().await,
            #[cfg(test)]
            Self::Fake(fake) => Ok(fake.presentation()),
        }
    }
}

/// What Live reads, in memory.
#[derive(Debug, Default)]
pub(crate) struct Snapshot {
    pub groups: BTreeMap<String, Value>,
    pub group_revisions: BTreeMap<String, u64>,
    pub shards: BTreeMap<String, Map<String, Value>>,
    /// Handoff P is active: shards are saved by the agent. Otherwise the
    /// device runs on defaults in memory (plan §2: a non-default GPUI root
    /// the owner has not confirmed does not count as supplied).
    pub presentation_saved: bool,
    pub settings: Arc<DesktopSettings>,
    pub guidelines: GuidelinesSettings,
}

impl Snapshot {
    fn rebuild(&mut self) -> Result<(), String> {
        let global = self.shards.get(GLOBAL_SHARD).cloned().unwrap_or_default();
        self.settings = Arc::new(view::client_settings(&self.groups, &global)?);
        self.guidelines = view::guidelines(&self.groups)?;
        Ok(())
    }

    fn accept_groups(&mut self, groups: Vec<pb::SettingsGroup>) -> Result<(), String> {
        for group in groups {
            if self
                .group_revisions
                .get(&group.name)
                .is_some_and(|known| *known >= group.revision)
            {
                continue;
            }
            let value: Value = serde_json::from_str(&group.json)
                .map_err(|error| format!("decode settings group {}: {error}", group.name))?;
            self.group_revisions
                .insert(group.name.clone(), group.revision);
            self.groups.insert(group.name, value);
        }
        self.rebuild()
    }
}

struct Inner {
    runtime: tokio::runtime::Runtime,
    transport: Transport,
    desktop_root: PathBuf,
    gpui_root: PathBuf,
    snapshot: Mutex<Snapshot>,
    notifications: tokio::sync::watch::Sender<bool>,
    connections: crate::connections_live::Inventory,
    session_online: tokio::sync::watch::Sender<Option<bool>>,
    outbox: Mutex<Outbox>,
    wake: tokio::sync::Notify,
    /// Bumped by every staged presentation change, so the sender waits for
    /// the changes to settle before it sends.
    staged: std::sync::atomic::AtomicU64,
    /// Patches the outbox sent, for tests and the idle budget.
    sent: std::sync::atomic::AtomicU64,
    /// Settings, chat pick and guidelines sends, for the idle budget.
    group_sends: std::sync::atomic::AtomicU64,
}

/// Live's connection to the agent's settings and presentation.
#[derive(Clone)]
pub(crate) struct Stage4Live(Arc<Inner>);
impl gpui::Global for Stage4Live {}

/// Why the connect step could not finish.
#[derive(Debug)]
pub(crate) enum ConnectError {
    /// The connection did not become available.
    AgentUnavailable(String),
    /// Retry is an explicit choice for move or data errors.
    Waiting(String),
    /// The agent presents a new installation ID; the owner decides.
    NewInstallation(String),
    /// This build is older than the agent's handoffs.
    UpdateApp(String),
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AgentUnavailable(message)
            | Self::Waiting(message)
            | Self::NewInstallation(message)
            | Self::UpdateApp(message) => f.write_str(message),
        }
    }
}

fn startup_connect_error(error: Stage4Error) -> ConnectError {
    if error.is_startup_unavailable() {
        ConnectError::AgentUnavailable(error.to_string())
    } else {
        connect_error(error)
    }
}

fn connect_error(error: Stage4Error) -> ConnectError {
    match error {
        Stage4Error::NewInstallation { .. } => ConnectError::NewInstallation(error.to_string()),
        Stage4Error::UpdateApp(message) => ConnectError::UpdateApp(message),
        other => ConnectError::Waiting(other.to_string()),
    }
}

/// Connect to the agent, move the desktop settings on first use, and read
/// both snapshots. Blocking; runs before anything mounts.
pub(crate) fn connect(
    agent_root: &Path,
    desktop_root: &Path,
    gpui_root: &Path,
    trust_new: bool,
    vault: &dyn DeviceVault,
) -> Result<Stage4Live, ConnectError> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("stage4-live")
        .enable_all()
        .build()
        .map_err(|error| {
            ConnectError::Waiting(format!("Start the settings connection: {error}"))
        })?;
    let agent = client::LocalAgent::read(agent_root).map_err(startup_connect_error)?;
    let label = format!(
        "GitTerm on {}",
        std::env::var("HOST").unwrap_or_else(|_| "this Mac".into())
    );
    let gpui = gpui_root.to_path_buf();
    let session = runtime.block_on(async {
        let mut session = tokio::time::timeout(
            CONNECT_TIMEOUT,
            client::open(&agent, vault, stage4::CLIENT_STORES, trust_new, &label),
        )
        .await
        .map_err(|_| {
            ConnectError::Waiting(
                "This Mac's agent did not answer. Start or update it, then retry.".into(),
            )
        })?
        .map_err(startup_connect_error)?;
        if !session.has_capability(gitterm_core::remote::lifecycle::GPUI_CLAIM_CAPABILITY) {
            return Err(ConnectError::Waiting("Update agent".into()));
        }
        // First use: D, then P. The agent decides whether this root counts
        // as supplied (its default root does, even with no P source file in
        // it; another root needs the owner's confirmation), so the app
        // offers it whenever P is not active. Nothing of this app writes
        // while it runs (nothing is mounted).
        let needs_stage6_transfer = session.has_capability(stage4::STAGE6_TRANSFER_CAPABILITY)
            && (!session.has_capability(stage4::WORK_DATA_MOVED_CAPABILITY)
                || !session.has_capability(stage4::BROWSER_DATA_MOVED_CAPABILITY)
                || !session.has_capability(stage4::PANE_RECEIPTS_MOVED_CAPABILITY));
        let desktop_move = needs_stage6_transfer
            || !session.has_capability(stage4::HOST_SETTINGS_CAPABILITY)
            || !session.has_capability(stage4::DEVICE_PRESENTATION_CAPABILITY)
            || !session.has_capability(stage4::CONNECTIONS_CAPABILITY);
        let receipts = if desktop_move {
            if !session.has_capability(stage4::DESKTOP_FENCE_CAPABILITY) {
                return Err(ConnectError::Waiting("Update agent".into()));
            }
            session
                .activate_desktop_state(&gpui)
                .await
                .map_err(connect_error)?
        } else {
            Vec::new()
        };
        let work_move = !session.has_capability(stage4::WORK_CAPABILITY);
        if work_move
            && !receipts
                .iter()
                .any(|receipt| receipt.handoff == stage4::HANDOFF_WORK)
        {
            session.activate_work().await.map_err(connect_error)?;
        }
        let marks_move = !session.has_capability(stage4::REVIEW_MARKS_CAPABILITY);
        if marks_move
            && !receipts
                .iter()
                .any(|receipt| receipt.handoff == stage4::HANDOFF_REVIEW_MARKS)
        {
            session
                .activate_review_marks()
                .await
                .map_err(connect_error)?;
        }
        if desktop_move || work_move || marks_move {
            session.capabilities = session
                .handshake()
                .await
                .map_err(connect_error)?
                .capabilities;
        }
        Ok(session)
    })?;
    if !session.has_capability(stage4::HOST_SETTINGS_CAPABILITY) {
        return Err(ConnectError::Waiting(
            "This Mac's agent has not moved the settings yet. Retry.".into(),
        ));
    }
    let transport = Transport::Agent(session.clone());
    let live = Stage4Live::new(runtime, transport, desktop_root, gpui_root);
    let (settings, presentation, connections) = live.0.runtime.block_on(async {
        let settings = session.host_settings().await.map_err(connect_error)?;
        let presentation = if session.has_capability(stage4::DEVICE_PRESENTATION_CAPABILITY) {
            Some(session.presentation().await.map_err(connect_error)?)
        } else {
            None
        };
        let connections = session.connections().await.map_err(connect_error)?;
        Ok::<_, ConnectError>((settings, presentation, connections))
    })?;
    live.0
        .connections
        .replace(connections)
        .map_err(ConnectError::Waiting)?;
    live.load(settings.groups, presentation)
        .map_err(ConnectError::Waiting)?;
    live.restore_outbox();
    Ok(live)
}

/// One connect attempt from the "Moving settings" window.
pub(crate) fn try_connect(source: &Path, trust_new: bool) -> Result<(), ConnectError> {
    let waiting = |error: anyhow::Error| ConnectError::Waiting(format!("{error:#}"));
    let roots = crate::preview::roots_from_environment(false).map_err(waiting)?;
    let agent_root = crate::live_catalog_startup::live_agent_root()
        .ok_or_else(|| ConnectError::Waiting("Cannot resolve this Mac's home directory".into()))?;
    connect(&agent_root, source, roots.root(), trust_new, &KeychainVault).map(drop)
}

/// "Moving settings": the first proven handshake could not move or read
/// this Mac's settings. Nothing is mounted and nothing is written locally
/// until a retry succeeds (modelled on "Moving workspaces").
struct MovingSettings {
    source: PathBuf,
    message: String,
    waiting_line: Option<&'static str>,
    new_installation: bool,
    running: bool,
    backoff: crate::startup_retry::Backoff,
    agent_health: Option<gpui::Entity<crate::local_agent::lifecycle::HealthPanel>>,
    #[cfg(test)]
    fixture: Option<SettingsFixture>,
}

#[cfg(test)]
type SettingsFixture = Arc<dyn Fn(bool) -> Result<(), ConnectError> + Send + Sync>;

impl MovingSettings {
    fn waiting(&mut self, cx: &mut gpui::Context<Self>) {
        use crate::startup_retry;
        let Some(delay) = self.backoff.take_delay() else {
            self.waiting_line = Some(startup_retry::RETRY);
            return;
        };
        self.waiting_line = Some(startup_retry::WAITING);
        let timer = cx.background_executor().timer(delay);
        self.backoff.timer = Some(cx.spawn(async move |view, cx| {
            timer.await;
            _ = view.update(cx, |view, cx| view.retry(false, true, cx));
        }));
    }

    fn retry(&mut self, trust_new: bool, automatic: bool, cx: &mut gpui::Context<Self>) {
        if self.running {
            return;
        }
        self.backoff.timer.take();
        self.running = true;
        if self.waiting_line.is_none() {
            self.message = "Moving this Mac's settings, PR and chat data to its agent…".into();
        }
        let source = self.source.clone();
        let marker = automatic
            .then(|| crate::startup_retry::auto_restart_marker(cx))
            .flatten();
        #[cfg(test)]
        let fixture = self.fixture.clone();
        let task = cx.background_executor().spawn(async move {
            let connect = || try_connect(&source, trust_new);
            #[cfg(test)]
            let connect = || fixture.map_or_else(connect, |test| test(trust_new));
            connect()?;
            crate::startup_retry::mark_restart(marker).map_err(|error| {
                ConnectError::Waiting(format!("Save automatic restart marker: {error}"))
            })
        });
        cx.spawn(async move |view, cx| {
            let result = task.await;
            _ = view.update(cx, |view, cx| match result {
                Ok(()) => cx.restart(),
                Err(error) => {
                    eprintln!("[gpui-startup] {error}");
                    view.running = false;
                    view.new_installation = matches!(error, ConnectError::NewInstallation(_));
                    view.message = error.to_string();
                    if matches!(error, ConnectError::AgentUnavailable(_)) {
                        view.waiting(cx);
                    } else {
                        view.waiting_line = None;
                        view.backoff.stop();
                    }
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }
}

impl gpui::Render for MovingSettings {
    fn render(
        &mut self,
        _: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) -> impl gpui::IntoElement {
        use gpui::{ParentElement as _, Styled as _};
        use gpui_component::{Disableable as _, button::Button};
        let mut buttons = gpui::div().flex().gap_2().child(
            Button::new("retry-settings-move")
                .label("Retry")
                .disabled(self.running)
                .on_click(cx.listener(|view, _, _, cx| view.retry(false, false, cx))),
        );
        if self.new_installation {
            buttons = buttons.child(
                Button::new("trust-new-agent")
                    .label("Trust this agent…")
                    .disabled(self.running)
                    .on_click(cx.listener(|_, _, window, cx| {
                        let answer = window.prompt(
                            gpui::PromptLevel::Warning,
                            "Trust this Mac's new agent installation?",
                            Some(
                                "Only do this if you reinstalled the agent yourself. \
                                 This Mac's device enrolls with it again.",
                            ),
                            &["Trust", "Cancel"],
                            cx,
                        );
                        cx.spawn(async move |view, cx| {
                            if answer.await.ok() == Some(0) {
                                _ = view.update(cx, |view, cx| view.retry(true, false, cx));
                            }
                        })
                        .detach();
                    })),
            );
        }
        let palette = crate::theme::Palette::current(cx);
        gpui::div()
            .size_full()
            .bg(gpui::rgb(palette.base))
            .text_color(gpui::rgb(palette.text))
            .p_6()
            .flex()
            .flex_col()
            .gap_4()
            .child(gpui::div().text_xl().child(if self.waiting_line.is_some() {
                crate::startup_retry::TITLE
            } else {
                "Moving settings"
            }))
            .children(self.waiting_line)
            .child(self.message.clone())
            .children(self.agent_health.clone())
            .child(buttons)
    }
}

pub(crate) fn show_window(
    source: PathBuf,
    error: ConnectError,
    cx: &mut gpui::App,
) -> anyhow::Result<()> {
    use gpui::AppContext as _;
    eprintln!("[gpui-startup] {error}");
    cx.open_window(gpui::WindowOptions::default(), |window, cx| {
        let view = cx.new(|cx| {
            let mut view = MovingSettings {
                source,
                new_installation: matches!(error, ConnectError::NewInstallation(_)),
                message: error.to_string(),
                waiting_line: None,
                running: false,
                backoff: crate::startup_retry::Backoff::new(
                    crate::startup_retry::auto_restart_marker(cx).is_some(),
                ),
                agent_health: crate::local_agent::lifecycle::health_panel(cx, false),
                #[cfg(test)]
                fixture: None,
            };
            if matches!(error, ConnectError::AgentUnavailable(_)) {
                view.waiting(cx);
            }
            view
        });
        cx.new(|cx| gpui_component::Root::new(view, window, cx))
    })?;
    Ok(())
}

/// The desktop store keeps this device's workspace selection, folds and
/// remote views in the `global` shard (decision I4–I6 (a)).
impl view::DeviceShard for Stage4Live {
    fn global(&self) -> Map<String, Value> {
        self.shard(GLOBAL_SHARD).unwrap_or_default()
    }

    fn stage_global(&self, fields: Map<String, Value>) {
        self.stage_presentation(GLOBAL_SHARD, fields);
    }

    fn connection_backend(
        &self,
        id: &str,
    ) -> Option<gitterm_core::remote::client::RemoteAgentBackend> {
        Some(
            self.agent_session()?
                .remote_backend(self.0.connections.get(id)?),
        )
    }
}

impl Stage4Live {
    fn new(
        runtime: tokio::runtime::Runtime,
        transport: Transport,
        desktop_root: &Path,
        gpui_root: &Path,
    ) -> Self {
        Self(Arc::new(Inner {
            runtime,
            transport,
            desktop_root: desktop_root.to_path_buf(),
            gpui_root: gpui_root.to_path_buf(),
            snapshot: Mutex::new(Snapshot::default()),
            notifications: tokio::sync::watch::Sender::new(false),
            connections: Default::default(),
            session_online: tokio::sync::watch::channel(None).0,
            outbox: Mutex::new(Outbox::default()),
            wake: tokio::sync::Notify::new(),
            staged: Default::default(),
            sent: Default::default(),
            group_sends: Default::default(),
        }))
    }

    fn load(
        &self,
        groups: Vec<pb::SettingsGroup>,
        presentation: Option<pb::PresentationSnapshot>,
    ) -> Result<(), String> {
        let mut snapshot = self.0.snapshot.lock().expect("stage 4 snapshot poisoned");
        let mut revisions = vec![];
        if let Some(presentation) = presentation {
            snapshot.presentation_saved = true;
            for shard in presentation.shards {
                let fields: Map<String, Value> = serde_json::from_str(&shard.json)
                    .map_err(|error| format!("decode presentation {}: {error}", shard.key))?;
                revisions.push((shard.key.clone(), shard.revision));
                snapshot.shards.insert(shard.key, fields);
            }
        }
        snapshot.accept_groups(groups)?;
        self.publish(&snapshot);
        *self.0.outbox.lock().expect("stage 4 outbox poisoned") = Outbox::new(revisions);
        Ok(())
    }

    /// The previous run's unsent presentation, replayed first. Called
    /// before anything mounts, so its fields are what the app reads: a
    /// replay the agent will apply (its revision still matches) is laid
    /// over the snapshot now, whether or not the agent answers. One that
    /// no longer matches was applied already (by request ID) or will be
    /// dropped, and the agent's shard stands.
    fn restore_outbox(&self) {
        if !self.presentation_saved() {
            return;
        }
        match outbox::read(&self.0.gpui_root) {
            Ok(patches) if !patches.is_empty() => {
                let mut outbox = self.0.outbox.lock().expect("stage 4 outbox poisoned");
                let mut snapshot = self.0.snapshot.lock().expect("stage 4 snapshot poisoned");
                let global = snapshot.shards.get(GLOBAL_SHARD).cloned();
                for patch in &patches {
                    if patch.expected_revision == outbox.revision(&patch.shard) {
                        snapshot
                            .shards
                            .entry(patch.shard.clone())
                            .or_default()
                            .extend(patch.fields.clone());
                    }
                }
                if snapshot.shards.get(GLOBAL_SHARD) != global.as_ref() {
                    match snapshot.rebuild() {
                        Ok(()) => self.publish(&snapshot),
                        Err(error) => {
                            // Unreadable settings fields: keep the agent's.
                            eprintln!("[stage4] presentation outbox: {error}");
                            match global {
                                Some(global) => snapshot.shards.insert(GLOBAL_SHARD.into(), global),
                                None => snapshot.shards.remove(GLOBAL_SHARD),
                            };
                        }
                    }
                }
                outbox.restore(patches);
                self.0.wake.notify_one();
            }
            Ok(_) => {}
            Err(error) => eprintln!("[stage4] {error}"),
        }
    }

    /// Readers in this process (`desktop_store::read_settings`,
    /// `load_iced_settings`, guidelines) see the agent's view.
    fn publish(&self, snapshot: &Snapshot) {
        self.0.notifications.send_if_modified(|enabled| {
            let next = snapshot.settings.notifications.needs_you;
            if *enabled == next {
                return false;
            }
            *enabled = next;
            true
        });
        gitterm_core::host_view::publish(
            &self.0.desktop_root,
            gitterm_core::host_view::HostView {
                settings: snapshot.settings.clone(),
                guidelines: snapshot.guidelines.clone(),
                profiles: snapshot.groups.get(view::PROFILES_GROUP).cloned(),
            },
        );
    }

    pub(crate) fn notification_changes(&self) -> tokio::sync::watch::Receiver<bool> {
        self.0.notifications.subscribe()
    }

    pub(crate) fn settings(&self) -> Arc<DesktopSettings> {
        self.0
            .snapshot
            .lock()
            .expect("stage 4 snapshot poisoned")
            .settings
            .clone()
    }

    pub(crate) fn presentation_saved(&self) -> bool {
        self.0
            .snapshot
            .lock()
            .expect("stage 4 snapshot poisoned")
            .presentation_saved
    }

    /// One presentation shard's fields as this device last saw them.
    pub(crate) fn shard(&self, key: &str) -> Option<Map<String, Value>> {
        self.0
            .snapshot
            .lock()
            .expect("stage 4 snapshot poisoned")
            .shards
            .get(key)
            .cloned()
    }

    /// Every presentation or settings write since start: staged changes,
    /// patches sent and settings sends (the idle budget's Stage 4 check).
    #[cfg(test)]
    pub(crate) fn writes(&self) -> u64 {
        use std::sync::atomic::Ordering::Relaxed;
        self.0.staged.load(Relaxed) + self.0.sent.load(Relaxed) + self.0.group_sends.load(Relaxed)
    }

    /// Presentation patches sent to the agent since start.
    #[cfg(test)]
    pub(crate) fn patches_sent(&self) -> u64 {
        self.0.sent.load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn presentation_pending(&self) -> bool {
        !self
            .0
            .outbox
            .lock()
            .expect("stage 4 outbox poisoned")
            .is_empty()
    }

    /// Change presentation fields of one shard: applied in memory now, sent
    /// once settled (one coalesced patch per shard), queued while the agent
    /// is down. With P not active they stay in memory.
    pub(crate) fn stage_presentation(&self, shard: &str, fields: Map<String, Value>) {
        if fields.is_empty() {
            return;
        }
        let changed = {
            let mut snapshot = self.0.snapshot.lock().expect("stage 4 snapshot poisoned");
            let current = snapshot.shards.entry(shard.to_owned()).or_default();
            let before = current.clone();
            current.extend(fields.clone());
            let changed = *current != before;
            if changed && shard == GLOBAL_SHARD {
                if let Err(error) = snapshot.rebuild() {
                    eprintln!("[stage4] presentation: {error}");
                }
                self.publish(&snapshot);
            }
            changed && snapshot.presentation_saved
        };
        if changed {
            self.0
                .outbox
                .lock()
                .expect("stage 4 outbox poisoned")
                .stage(shard, fields);
            self.0
                .staged
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.0.wake.notify_one();
        }
    }

    /// Edit the settings as one typed value. Presentation keys go to the
    /// device's `global` shard (through the outbox); changed host groups go
    /// to the agent as one `Patch`, which needs the agent. Resolves when
    /// the agent answered the group patch.
    pub(crate) fn patch_settings(
        &self,
        edit: impl FnOnce(&mut DesktopSettings),
    ) -> impl std::future::Future<Output = Result<(), String>> + Send + 'static {
        let (split, revisions) = {
            let snapshot = self.0.snapshot.lock().expect("stage 4 snapshot poisoned");
            let mut next = (*snapshot.settings).clone();
            edit(&mut next);
            // Iced clears the legacy combined size when saving a preference.
            next.font_size = None;
            let split = view::split_edit(&snapshot.settings, &next);
            (split, snapshot.group_revisions.clone())
        };
        let live = self.clone();
        let groups = match split {
            Ok(split) => {
                self.stage_presentation(GLOBAL_SHARD, split.presentation);
                Ok(split.groups)
            }
            Err(error) => Err(error),
        };
        async move {
            let groups = groups?;
            if groups.is_empty() {
                return Ok(());
            }
            let patches = groups
                .into_iter()
                .map(|(group, value)| pb::HostSettingsGroupPatch {
                    expected_revision: revisions.get(&group).copied().unwrap_or(0),
                    group,
                    json: value.to_string(),
                })
                .collect();
            live.send_groups(|transport, request_id| async move {
                transport.patch_host_settings(request_id, patches).await
            })
            .await
        }
    }

    /// The host-level chat pick (S17): `chat.last`, applied by the agent to
    /// its current `chat` group.
    pub(crate) fn remember_chat_pick(
        &self,
        pick: pb::remember_chat_pick_request::Pick,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send + 'static {
        let live = self.clone();
        async move {
            live.send_groups(|transport, request_id| async move {
                transport.remember_chat_pick(request_id, pick).await
            })
            .await
        }
    }

    /// Replace the `guidelines` group (S13).
    fn edit_guidelines(
        &self,
        edit: impl FnOnce(&mut GuidelinesSettings, u64) -> Result<(), String>,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send + 'static {
        let (value, revision) = {
            let snapshot = self.0.snapshot.lock().expect("stage 4 snapshot poisoned");
            let mut next = snapshot.guidelines.clone();
            let revision = snapshot
                .group_revisions
                .get(GUIDELINES_GROUP)
                .copied()
                .unwrap_or(0);
            let value = edit(&mut next, revision)
                .and_then(|()| serde_json::to_value(next).map_err(|error| error.to_string()));
            (value, revision)
        };
        let live = self.clone();
        async move {
            let patch = pb::HostSettingsGroupPatch {
                group: GUIDELINES_GROUP.into(),
                expected_revision: revision,
                json: value?.to_string(),
            };
            live.send_groups(|transport, request_id| async move {
                transport.patch_host_settings(request_id, vec![patch]).await
            })
            .await
        }
    }

    async fn send_groups<F, Fut>(&self, send: F) -> Result<(), String>
    where
        F: FnOnce(Transport, String) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<Vec<pb::SettingsGroup>, Stage4Error>>
            + Send
            + 'static,
    {
        self.0
            .group_sends
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let transport = self.0.transport.clone();
        let request_id = uuid::Uuid::new_v4().to_string();
        let result = self
            .0
            .runtime
            .spawn(async move { send(transport, request_id).await })
            .await
            .map_err(|error| error.to_string())?;
        match result {
            Ok(groups) => {
                let mut snapshot = self.0.snapshot.lock().expect("stage 4 snapshot poisoned");
                snapshot.accept_groups(groups)?;
                self.publish(&snapshot);
                Ok(())
            }
            Err(error) if error.is_conflict() => {
                Err("The settings changed elsewhere; reopen them and try again.".to_owned())
            }
            Err(error) if error.is_unavailable() => Err(AGENT_DOWN_EDIT.to_owned()),
            Err(error) => Err(error.to_string()),
        }
    }

    /// Start the watch streams and the outbox sender on the agent runtime.
    pub(crate) fn start(&self) {
        let live = self.clone();
        self.0.runtime.spawn(async move { live.send_loop().await });
        if let Some(session) = self.agent_session() {
            let live = self.clone();
            let watching = session.clone();
            self.0
                .runtime
                .spawn(async move { live.watch_settings(watching).await });
            let inventory = self.0.connections.clone();
            let watching = session.clone();
            self.0
                .runtime
                .spawn(async move { inventory.watch(watching).await });
            if self.presentation_saved() {
                let live = self.clone();
                self.0
                    .runtime
                    .spawn(async move { live.watch_presentation(session).await });
            }
        }
    }

    pub(crate) fn has_connection_service(&self) -> bool {
        matches!(&self.0.transport, Transport::Agent(_))
    }

    pub(crate) fn watch_work(
        &self,
        keys: Vec<String>,
        workspace_uid: Option<String>,
    ) -> Option<(
        crate::work_client::Watch,
        tokio::sync::mpsc::Receiver<crate::work_client::Update>,
    )> {
        let session = self.agent_session()?;
        Some(crate::work_client::Watch::start(
            self.0.runtime.handle(),
            session,
            keys,
            workspace_uid,
        ))
    }

    pub(crate) fn agent_session(&self) -> Option<Stage4Session> {
        match &self.0.transport {
            Transport::Agent(session) => Some(session.clone()),
            #[cfg(test)]
            Transport::Fake(_) => None,
        }
    }

    pub(crate) fn session_online(&self) -> tokio::sync::watch::Receiver<Option<bool>> {
        self.0.session_online.subscribe()
    }

    fn set_session_online(&self, online: bool) {
        self.0.session_online.send_if_modified(|held| {
            if *held == Some(online) {
                return false;
            }
            *held = Some(online);
            true
        });
    }

    pub(crate) fn find_access_probe(
        &self,
    ) -> Option<
        impl Future<Output = Result<gitterm_core::remote::client::RemoteAgentBackend, String>>
        + Send
        + 'static,
    > {
        let transport = self.0.transport.clone();
        #[cfg(test)]
        if let Transport::Fake(agent) = &transport
            && agent.find_access.lock().unwrap().is_none()
        {
            return None;
        }
        Some(async move {
            use crate::find_sidebar::search::UNAVAILABLE;
            #[cfg(not(test))]
            let Transport::Agent(session) = transport;
            #[cfg(test)]
            let session = match transport {
                Transport::Agent(session) => session,
                Transport::Fake(agent) => {
                    agent
                        .find_checks
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    return agent
                        .find_access
                        .lock()
                        .unwrap()
                        .clone()
                        .unwrap_or_else(|| Err(UNAVAILABLE.into()));
                }
            };
            let hello = session
                .handshake()
                .await
                .map_err(|_| UNAVAILABLE.to_owned())?;
            if hello
                .capabilities
                .iter()
                .any(|cap| cap == gitterm_core::remote::find::EXACT_CAPABILITY)
            {
                Ok(session.stage7_backend(None))
            } else {
                Err("Update agent".into())
            }
        })
    }

    #[cfg(test)]
    pub(crate) fn fixture_session_online(&self, online: bool) {
        self.set_session_online(online);
    }

    pub(crate) fn remote(
        &self,
        id: &str,
    ) -> Option<gitterm_core::remote::config::RemoteAgentConfig> {
        self.0.connections.get(id)
    }

    pub(crate) fn remotes(&self) -> Vec<gitterm_core::remote::config::RemoteAgentConfig> {
        self.0.connections.remotes()
    }

    pub(crate) fn remote_sessions(
        &self,
    ) -> Vec<gitterm_core::workspace_config::RemoteSessionConfig> {
        self.0.connections.remote_sessions()
    }

    pub(crate) fn connection_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.0.connections.changes()
    }

    pub(crate) fn save_connection(
        &self,
        name: String,
        endpoint: String,
        token: String,
        saved: Option<gitterm_core::remote::state::Identity>,
    ) -> Result<gitterm_core::remote::config::RemoteAgentConfig, String> {
        let session = self
            .agent_session()
            .ok_or("This Mac's agent is unavailable")?;
        self.0.runtime.handle().block_on(
            self.0
                .connections
                .save(session, name, endpoint, token, saved),
        )
    }

    pub(crate) fn test_connection(&self, id: String) -> Result<(), String> {
        let session = self
            .agent_session()
            .ok_or("This Mac's agent is unavailable")?;
        let tested = self
            .0
            .runtime
            .handle()
            .block_on(session.test_connection(id))
            .map_err(|error| error.to_string())?;
        if tested.ok { Ok(()) } else { Err(tested.error) }
    }

    async fn watch_settings(&self, session: Stage4Session) {
        let mut backoff = BACKOFF_MIN;
        loop {
            // Every watch starts with a snapshot; older groups are skipped.
            match session.watch_host_settings(0).await {
                Ok(mut stream) => {
                    self.set_session_online(true);
                    backoff = BACKOFF_MIN;
                    while let Ok(Some(event)) = stream.message().await {
                        let groups = match event.event {
                            Some(pb::host_settings_event::Event::Snapshot(snapshot))
                            | Some(pb::host_settings_event::Event::Reset(snapshot)) => {
                                snapshot.groups
                            }
                            Some(pb::host_settings_event::Event::Delta(group)) => vec![group],
                            None => continue,
                        };
                        let mut snapshot =
                            self.0.snapshot.lock().expect("stage 4 snapshot poisoned");
                        match snapshot.accept_groups(groups) {
                            Ok(()) => self.publish(&snapshot),
                            Err(error) => eprintln!("[stage4] settings watch: {error}"),
                        }
                    }
                }
                Err(error) if error.is_revoked() => {
                    self.set_session_online(false);
                    eprintln!(
                        "[stage4] This Mac's device was revoked; restart GitTerm to enroll again."
                    );
                    return;
                }
                Err(_) => {}
            }
            self.set_session_online(false);
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(BACKOFF_MAX);
        }
    }

    async fn watch_presentation(&self, session: Stage4Session) {
        let mut backoff = BACKOFF_MIN;
        loop {
            if let Ok(mut stream) = session.watch_presentation().await {
                backoff = BACKOFF_MIN;
                while let Ok(Some(event)) = stream.message().await {
                    let shards = match event.event {
                        Some(pb::presentation_event::Event::Snapshot(snapshot))
                        | Some(pb::presentation_event::Event::Reset(snapshot)) => snapshot.shards,
                        Some(pb::presentation_event::Event::Delta(shard)) => vec![shard],
                        None => continue,
                    };
                    self.accept_shards(shards);
                }
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(BACKOFF_MAX);
        }
    }

    /// Shards the agent reports. Only their revisions matter here: this
    /// device is the only writer of its shards, except the agent's own
    /// park transition, whose fields are taken when nothing local is
    /// pending for that shard.
    fn accept_shards(&self, shards: Vec<pb::PresentationShard>) {
        let mut outbox = self.0.outbox.lock().expect("stage 4 outbox poisoned");
        let mut snapshot = self.0.snapshot.lock().expect("stage 4 snapshot poisoned");
        for shard in shards {
            let newer = shard.revision > outbox.revision(&shard.key);
            outbox.observe(&shard.key, shard.revision);
            if !newer
                || outbox
                    .pending()
                    .iter()
                    .any(|patch| patch.shard == shard.key)
            {
                continue;
            }
            if let Ok(fields) = serde_json::from_str::<Map<String, Value>>(&shard.json) {
                snapshot.shards.insert(shard.key.clone(), fields);
                if shard.key == GLOBAL_SHARD && snapshot.rebuild().is_ok() {
                    self.publish(&snapshot);
                }
            }
        }
    }

    async fn send_loop(&self) {
        let mut backoff = BACKOFF_MIN;
        loop {
            self.0.wake.notified().await;
            // Send once settled: no new change for one coalescing window.
            loop {
                let seen = self.0.staged.load(std::sync::atomic::Ordering::Relaxed);
                tokio::time::sleep(COALESCE).await;
                if self.0.staged.load(std::sync::atomic::Ordering::Relaxed) == seen {
                    break;
                }
            }
            loop {
                let mut retry = false;
                loop {
                    let next = self
                        .0
                        .outbox
                        .lock()
                        .expect("stage 4 outbox poisoned")
                        .take_next();
                    let Some(patch) = next else { break };
                    let outcome = self.0.transport.patch_presentation(&patch).await;
                    self.0
                        .sent
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if outcome == SendOutcome::Aborted && !patch.replay {
                        self.refresh_revision(&patch.shard).await;
                    }
                    let note = {
                        let mut outbox = self.0.outbox.lock().expect("stage 4 outbox poisoned");
                        let outcome = outbox.escalate(&patch.shard, outcome);
                        retry |= matches!(outcome, SendOutcome::Retry(_));
                        outbox.answer(&patch.shard, outcome)
                    };
                    if let Some(note) = note {
                        eprintln!("[stage4] {note}");
                    }
                    if retry {
                        break;
                    }
                }
                let empty = {
                    // Held while removing, so the quit barrier's file for a
                    // later change is never the one that goes.
                    let outbox = self.0.outbox.lock().expect("stage 4 outbox poisoned");
                    let empty = outbox.is_empty();
                    if empty && let Err(error) = outbox::remove(&self.0.gpui_root) {
                        eprintln!("[stage4] {error}");
                    }
                    empty
                };
                if !retry || empty {
                    backoff = BACKOFF_MIN;
                    break;
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(BACKOFF_MAX);
            }
        }
    }

    /// After an `Aborted`: the agent's revision of `shard`, exactly (a
    /// shard it no longer has is at 0). A failed read leaves it; the
    /// repeated abort then backs off.
    async fn refresh_revision(&self, shard: &str) {
        if let Ok(snapshot) = self.0.transport.presentation().await {
            let revision = snapshot
                .shards
                .iter()
                .find(|known| known.key == shard)
                .map_or(0, |known| known.revision);
            self.0
                .outbox
                .lock()
                .expect("stage 4 outbox poisoned")
                .set_revision(shard, revision);
        }
    }

    /// The quit barrier: write what is still pending to the outbox file.
    /// Bounded (one file, one fsync); an error is logged and quit goes on.
    pub(crate) fn flush_outbox(&self) {
        let pending = self
            .0
            .outbox
            .lock()
            .expect("stage 4 outbox poisoned")
            .pending();
        if pending.is_empty() {
            return;
        }
        match outbox::write(&self.0.gpui_root, pending) {
            Ok(dropped) => {
                for shard in dropped {
                    eprintln!("[stage4] presentation outbox over 64 KB: dropped {shard}");
                }
            }
            Err(error) => eprintln!("[stage4] presentation outbox not saved: {error}"),
        }
    }
}

#[cfg(test)]
pub(crate) mod fake {
    //! An in-memory agent for the Stage 4 client tests.
    use super::*;

    /// A shard's revision and fields.
    pub(crate) type Revisioned = (u64, Map<String, Value>);

    #[derive(Default)]
    pub(crate) struct FakeAgent {
        pub down: std::sync::atomic::AtomicBool,
        pub find_access:
            Mutex<Option<Result<gitterm_core::remote::client::RemoteAgentBackend, String>>>,
        pub find_checks: std::sync::atomic::AtomicUsize,
        pub groups: Mutex<BTreeMap<String, (u64, Value)>>,
        pub shards: Mutex<BTreeMap<String, Revisioned>>,
        pub applied: Mutex<Vec<String>>,
        pub seen: Mutex<std::collections::HashSet<String>>,
    }

    fn down() -> Stage4Error {
        Stage4Error::AgentDown("fake agent down".into())
    }

    impl FakeAgent {
        fn is_down(&self) -> bool {
            self.down.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn group_messages(&self, names: &[String]) -> Vec<pb::SettingsGroup> {
            let groups = self.groups.lock().unwrap();
            names
                .iter()
                .filter_map(|name| {
                    groups.get(name).map(|(revision, value)| pb::SettingsGroup {
                        name: name.clone(),
                        revision: *revision,
                        json: value.to_string(),
                    })
                })
                .collect()
        }

        pub(crate) fn patch_host_settings(
            &self,
            patches: Vec<pb::HostSettingsGroupPatch>,
        ) -> Result<Vec<pb::SettingsGroup>, Stage4Error> {
            if self.is_down() {
                return Err(down());
            }
            let mut names = vec![];
            {
                let mut groups = self.groups.lock().unwrap();
                for patch in &patches {
                    let revision = groups
                        .get(&patch.group)
                        .map_or(0, |(revision, _)| *revision);
                    if revision != patch.expected_revision {
                        return Err(Stage4Error::conflict("stale"));
                    }
                }
                for patch in patches {
                    let value = serde_json::from_str(&patch.json).unwrap();
                    let revision = groups
                        .get(&patch.group)
                        .map_or(0, |(revision, _)| *revision);
                    groups.insert(patch.group.clone(), (revision + 1, value));
                    names.push(patch.group);
                }
            }
            Ok(self.group_messages(&names))
        }

        pub(crate) fn remember_chat_pick(
            &self,
            pick: pb::remember_chat_pick_request::Pick,
        ) -> Result<Vec<pb::SettingsGroup>, Stage4Error> {
            if self.is_down() {
                return Err(down());
            }
            {
                let mut groups = self.groups.lock().unwrap();
                let (revision, value) = groups
                    .entry("chat".into())
                    .or_insert((0, serde_json::json!({})));
                let mut chat: gitterm_core::settings::ChatDefaults =
                    serde_json::from_value(value.clone()).unwrap();
                match pick {
                    pb::remember_chat_pick_request::Pick::Model(model) => {
                        chat.remember_model(&model)
                    }
                    pb::remember_chat_pick_request::Pick::Effort(effort) => {
                        chat.remember_effort(Some(effort.as_str()).filter(|e| !e.is_empty()))
                    }
                }
                *value = serde_json::to_value(chat).unwrap();
                *revision += 1;
            }
            Ok(self.group_messages(&["chat".into()]))
        }

        pub(crate) fn patch_presentation(
            &self,
            request: pb::PresentationPatchRequest,
        ) -> Result<u64, Stage4Error> {
            if self.is_down() {
                return Err(down());
            }
            let mut shards = self.shards.lock().unwrap();
            if !self.seen.lock().unwrap().insert(request.request_id.clone()) {
                return Ok(shards
                    .get(&request.shard)
                    .map_or(0, |(revision, _)| *revision));
            }
            let (revision, fields) = shards.entry(request.shard.clone()).or_default();
            if *revision != request.expected_revision {
                self.seen.lock().unwrap().remove(&request.request_id);
                return Err(Stage4Error::conflict("stale"));
            }
            let patch: Map<String, Value> = serde_json::from_str(&request.fields_json).unwrap();
            fields.extend(patch);
            *revision += 1;
            self.applied.lock().unwrap().push(request.shard);
            Ok(*revision)
        }

        pub(crate) fn presentation(&self) -> pb::PresentationSnapshot {
            pb::PresentationSnapshot {
                device_id: "fake".into(),
                shards: self
                    .shards
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|(key, (revision, fields))| pb::PresentationShard {
                        key: key.clone(),
                        revision: *revision,
                        json: Value::Object(fields.clone()).to_string(),
                    })
                    .collect(),
                seeded: true,
            }
        }
    }

    /// A Live connection to a fake agent holding `settings` as handoff D
    /// split them (presentation keys in the `global` shard, every other
    /// top-level key a host group), installed as the app's global.
    pub(crate) fn install(
        desktop_root: &Path,
        settings: &DesktopSettings,
        cx: &mut gpui::App,
    ) -> (Arc<FakeAgent>, Stage4Live) {
        install_with(desktop_root, settings, Map::new(), cx)
    }

    /// `install`, with other host groups (`guidelines`, `profiles`).
    pub(crate) fn install_with(
        desktop_root: &Path,
        settings: &DesktopSettings,
        other_groups: Map<String, Value>,
        cx: &mut gpui::App,
    ) -> (Arc<FakeAgent>, Stage4Live) {
        let Value::Object(fields) = serde_json::to_value(settings).unwrap() else {
            unreachable!("settings are an object")
        };
        let (presentation, mut groups): (Map<String, Value>, Map<String, Value>) = fields
            .into_iter()
            .partition(|(key, _)| view::PRESENTATION_KEYS.contains(&key.as_str()));
        groups.extend(other_groups);
        let agent = Arc::new(FakeAgent::default());
        agent
            .shards
            .lock()
            .unwrap()
            .insert(GLOBAL_SHARD.into(), (1, presentation));
        let live = live(
            agent.clone(),
            desktop_root,
            desktop_root,
            Value::Object(groups),
        );
        cx.set_global(live.clone());
        (agent, live)
    }

    /// A Live connection to `agent`, presentation saved, settings from
    /// `groups`.
    pub(crate) fn live(
        agent: Arc<FakeAgent>,
        desktop_root: &Path,
        gpui_root: &Path,
        groups: Value,
    ) -> Stage4Live {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        {
            let mut held = agent.groups.lock().unwrap();
            for (name, value) in groups.as_object().cloned().unwrap_or_default() {
                held.insert(name, (1, value));
            }
        }
        let live = Stage4Live::new(
            runtime,
            Transport::Fake(agent.clone()),
            desktop_root,
            gpui_root,
        );
        let names: Vec<String> = agent.groups.lock().unwrap().keys().cloned().collect();
        live.load(agent.group_messages(&names), Some(agent.presentation()))
            .unwrap();
        live.restore_outbox();
        live
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{FakeAgent, live};
    use super::*;
    use serde_json::json;
    use std::sync::atomic::Ordering;

    fn fields(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    fn wait_until(what: &str, done: impl Fn() -> bool) {
        let started = std::time::Instant::now();
        while !done() {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "timed out: {what}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn settings_edits_split_into_presentation_and_owner_groups() {
        let dirs = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let agent = Arc::new(FakeAgent::default());
        let live = live(
            agent.clone(),
            dirs.0.path(),
            dirs.1.path(),
            json!({"editor": "zed"}),
        );
        live.start();
        live.0
            .runtime
            .block_on(live.patch_settings(|settings| {
                settings.theme = "light".into();
                settings.terminal_log_mirroring_enabled = true;
            }))
            .unwrap();
        // The owner group went to the agent, and the shared readers see it.
        assert_eq!(
            agent.groups.lock().unwrap()["terminal_log_mirroring_enabled"],
            (1, json!(true))
        );
        let view = gitterm_core::host_view::current(dirs.0.path()).unwrap();
        assert!(view.settings.terminal_log_mirroring_enabled);
        assert_eq!(view.settings.theme, "light");
        // The theme is presentation: one global shard patch, once settled.
        wait_until("theme patch", || {
            agent.shards.lock().unwrap().get(GLOBAL_SHARD).is_some()
        });
        assert_eq!(
            agent.shards.lock().unwrap()[GLOBAL_SHARD].1["theme"],
            json!("light")
        );
        // A chat pick goes through RememberChatPick into group chat.
        live.0
            .runtime
            .block_on(
                live.remember_chat_pick(pb::remember_chat_pick_request::Pick::Model(
                    "sonnet".into(),
                )),
            )
            .unwrap();
        assert_eq!(
            live.settings()
                .chat
                .last
                .as_ref()
                .map(|last| last.model.as_str()),
            Some("sonnet")
        );
    }

    #[test]
    fn owner_edits_fail_loudly_with_the_agent_down() {
        let dirs = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let agent = Arc::new(FakeAgent::default());
        let live = live(agent.clone(), dirs.0.path(), dirs.1.path(), json!({}));
        agent.down.store(true, Ordering::SeqCst);
        let error = live
            .0
            .runtime
            .block_on(live.patch_settings(|settings| settings.editor = "vim".into()))
            .unwrap_err();
        assert_eq!(error, AGENT_DOWN_EDIT);
        assert!(agent.groups.lock().unwrap().get("editor").is_none());
    }

    /// presentation_no_write_on_resize (plan slice 2): a burst of changes to
    /// one shard gives one write once it settles.
    /// `old_writers_fenced`, GPUI half: with the agent down (here, not
    /// installed) the connect step waits, and writes nothing to the desktop
    /// root, the GPUI root or the agent root, nor takes the desktop lock.
    #[test]
    fn agent_down_connect_writes_nothing() {
        let listing = |dir: &Path| {
            let mut names: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|entry| {
                    let entry = entry.unwrap();
                    (entry.file_name(), entry.metadata().unwrap().len())
                })
                .collect();
            names.sort();
            names
        };
        let (agent, desktop, gpui) = (
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        );
        std::fs::write(
            desktop.path().join("settings.json"),
            br#"{"theme":"light"}"#,
        )
        .unwrap();
        std::fs::write(gpui.path().join("layout-1.json"), b"{}").unwrap();
        let before = (listing(desktop.path()), listing(gpui.path()));
        let result = connect(
            agent.path(),
            desktop.path(),
            gpui.path(),
            false,
            &KeychainVault,
        );
        assert!(
            matches!(result, Err(ConnectError::AgentUnavailable(_))),
            "expected the agent-down wait"
        );
        assert_eq!((listing(desktop.path()), listing(gpui.path())), before);
        assert!(listing(agent.path()).is_empty());
        drop(gitterm_core::state_lock::StateLock::acquire(desktop.path()).unwrap());
    }

    /// F1: focus picks go to the device's `global` shard by workspace UID,
    /// in the shape handoff D imported, never to `overview-focus.json`.
    #[test]
    fn focus_picks_live_in_the_global_shard() {
        use gitterm_core::work::summary::Focus;
        let (desktop, gpui) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let agent = Arc::new(FakeAgent::default());
        agent.shards.lock().unwrap().insert(
            GLOBAL_SHARD.into(),
            (1, fields(json!({"overview_focus": {"ws-1": "all"}}))),
        );
        let live = live(agent.clone(), desktop.path(), gpui.path(), json!({}));
        assert_eq!(
            crate::work_focus::shard_focus(&live, Some("ws-1")),
            Focus::AllRecent
        );
        assert_eq!(crate::work_focus::shard_focus(&live, None), Focus::Latest);
        crate::work_focus::stage_focus(&live, "ws-2", &Focus::Coordinator("chat".into()));
        crate::work_focus::stage_focus(&live, "ws-1", &Focus::Latest);
        assert_eq!(
            live.shard(GLOBAL_SHARD).unwrap()["overview_focus"],
            json!({"ws-2": {"coordinator": "chat"}})
        );
        assert!(!desktop.path().join("overview-focus.json").exists());
    }

    #[test]
    fn presentation_no_write_on_resize() {
        let dirs = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let agent = Arc::new(FakeAgent::default());
        let live = live(agent.clone(), dirs.0.path(), dirs.1.path(), json!({}));
        live.start();
        for width in 0..1000 {
            live.stage_presentation(
                GLOBAL_SHARD,
                fields(json!({"sidebar_width": 200.0 + f64::from(width) / 10.0})),
            );
        }
        wait_until("one write", || agent.applied.lock().unwrap().len() == 1);
        std::thread::sleep(COALESCE * 3);
        assert_eq!(agent.applied.lock().unwrap().len(), 1);
        assert_eq!(
            agent.shards.lock().unwrap()[GLOBAL_SHARD].1["sidebar_width"],
            json!(299.9)
        );
        // An unchanged value sends nothing.
        live.stage_presentation(GLOBAL_SHARD, fields(json!({"sidebar_width": 299.9})));
        std::thread::sleep(COALESCE * 3);
        assert_eq!(agent.applied.lock().unwrap().len(), 1);
    }

    /// presentation_outbox (plan slice 2): patches made with the agent down
    /// survive a quit and are applied once, by request ID, on the next
    /// launch; an unwritable GPUI root still lets quit finish.
    #[test]
    fn presentation_outbox_survives_quit_with_the_agent_down() {
        let dirs = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let agent = Arc::new(FakeAgent::default());
        let first = live(agent.clone(), dirs.0.path(), dirs.1.path(), json!({}));
        agent.down.store(true, Ordering::SeqCst);
        first.start();
        first.stage_presentation("ws-a", fields(json!({"dock": {"center": 1}})));
        wait_until("a failed send", || first.patches_sent() >= 1);
        first.flush_outbox();
        let file = dirs.1.path().join(outbox::OUTBOX_FILE);
        // A send that fails after the quit barrier must not take the file.
        let sent = first.patches_sent();
        wait_until("another failed send", || first.patches_sent() > sent);
        std::thread::sleep(COALESCE);
        assert!(file.exists());
        drop(first);

        agent.down.store(false, Ordering::SeqCst);
        let second = live(agent.clone(), dirs.0.path(), dirs.1.path(), json!({}));
        second.start();
        second.0.wake.notify_one();
        wait_until("replay applied", || {
            agent.applied.lock().unwrap().len() == 1
        });
        wait_until("outbox removed", || !file.exists());
        assert_eq!(
            agent.shards.lock().unwrap()["ws-a"].1["dock"],
            json!({"center": 1})
        );
        // Applied once: the same request again is answered from its receipt.
        std::thread::sleep(COALESCE * 3);
        assert_eq!(agent.applied.lock().unwrap().len(), 1);

        // Quit with an unwritable root logs and returns.
        let gone = Stage4Live::new(
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap(),
            Transport::Fake(agent),
            dirs.0.path(),
            &dirs.1.path().join("missing"),
        );
        gone.0.snapshot.lock().unwrap().presentation_saved = true;
        gone.stage_presentation(GLOBAL_SHARD, fields(json!({"theme": "dark"})));
        gone.flush_outbox();
    }

    /// A replayed patch whose shard moved on is dropped; the agent's copy
    /// wins.
    #[test]
    fn an_aborted_replay_keeps_the_agents_shard() {
        let dirs = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let agent = Arc::new(FakeAgent::default());
        agent
            .shards
            .lock()
            .unwrap()
            .insert(GLOBAL_SHARD.into(), (5, fields(json!({"theme": "dark"}))));
        outbox::write(
            dirs.1.path(),
            vec![PendingPatch {
                shard: GLOBAL_SHARD.into(),
                request_id: "old".into(),
                expected_revision: 2,
                fields: fields(json!({"theme": "light"})),
                changed: 1,
                replay: false,
            }],
        )
        .unwrap();
        let live = live(agent.clone(), dirs.0.path(), dirs.1.path(), json!({}));
        live.start();
        live.0.wake.notify_one();
        wait_until("outbox removed", || {
            !dirs.1.path().join(outbox::OUTBOX_FILE).exists()
        });
        assert_eq!(
            agent.shards.lock().unwrap()[GLOBAL_SHARD],
            (5, fields(json!({"theme": "dark"})))
        );
    }

    /// Review fix 4: the agent's shard revision is below the one this
    /// device knows (its copy was restored). The patch lands after one
    /// refresh, with no hot loop of aborted sends.
    #[test]
    fn an_aborted_patch_lands_after_one_refresh() {
        let dirs = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let agent = Arc::new(FakeAgent::default());
        agent
            .shards
            .lock()
            .unwrap()
            .insert("ws-a".into(), (5, fields(json!({"dock": 0}))));
        let live = live(agent.clone(), dirs.0.path(), dirs.1.path(), json!({}));
        agent
            .shards
            .lock()
            .unwrap()
            .insert("ws-a".into(), (2, fields(json!({"dock": 0}))));
        live.start();
        live.stage_presentation("ws-a", fields(json!({"dock": 1})));
        wait_until("applied", || agent.applied.lock().unwrap().len() == 1);
        std::thread::sleep(COALESCE * 4);
        assert_eq!(live.patches_sent(), 2, "one abort, one refresh, one send");
        assert_eq!(
            agent.shards.lock().unwrap()["ws-a"],
            (3, fields(json!({"dock": 1})))
        );
    }

    #[test]
    fn without_p_presentation_stays_in_memory() {
        let dirs = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let agent = Arc::new(FakeAgent::default());
        let live = live(agent.clone(), dirs.0.path(), dirs.1.path(), json!({}));
        live.0.snapshot.lock().unwrap().presentation_saved = false;
        live.start();
        live.stage_presentation(GLOBAL_SHARD, fields(json!({"theme": "light"})));
        assert_eq!(live.settings().theme, "light");
        std::thread::sleep(COALESCE * 3);
        assert!(agent.applied.lock().unwrap().is_empty());
        live.flush_outbox();
        assert!(!dirs.1.path().join(outbox::OUTBOX_FILE).exists());
    }
}

#[cfg(test)]
mod startup_retry_tests {
    use super::*;
    use gpui::AppContext as _;
    use std::{
        cell::Cell,
        rc::Rc,
        sync::atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn startup_retry_is_for_the_connection_and_skips_floor_and_store_failures() {
        let unavailable = |message: &str| Stage4Error::from(tonic::Status::unavailable(message));
        assert!(matches!(
            startup_connect_error(unavailable(stage4::AGENT_UNAVAILABLE)),
            ConnectError::Waiting(message) if message.contains(stage4::AGENT_UNAVAILABLE)
        ));
        assert!(matches!(
            startup_connect_error(unavailable("fixture disconnected")),
            ConnectError::AgentUnavailable(message) if message.contains("fixture disconnected")
        ));
        for operation in ["HostSettings", "Presentation", "Connections"] {
            let message = format!("{operation} fixture unavailable");
            assert!(matches!(
                connect_error(unavailable(&message)),
                ConnectError::Waiting(detail) if detail.contains(&message)
            ));
        }
    }

    #[gpui::test]
    fn startup_retry_moving_settings_uses_neither_trust_nor_retries_after_refusal(
        cx: &mut gpui::TestAppContext,
    ) {
        let root = tempfile::tempdir().unwrap();
        let marker = root.path().join("fixture-restart");
        let restarts = Rc::new(Cell::new(0));
        let _restart = cx.update(|cx| {
            cx.set_global(crate::startup_retry::RestartChain(Some(marker.clone())));
            let restarts = restarts.clone();
            cx.on_app_restart(move |_| restarts.set(restarts.get() + 1))
        });
        for refused in [true, false] {
            let calls = Arc::new(AtomicUsize::new(0));
            let view = cx.update(|cx| {
                cx.new(|cx| {
                    let mut view = MovingSettings {
                        source: "/fixture".into(),
                        message: String::new(),
                        waiting_line: None,
                        running: false,
                        new_installation: false,
                        backoff: crate::startup_retry::Backoff::new(true),
                        agent_health: None,
                        fixture: Some(Arc::new({
                            let calls = calls.clone();
                            move |trust_new| {
                                assert!(!trust_new);
                                let count = calls.fetch_add(1, Ordering::Relaxed);
                                if refused {
                                    Err(ConnectError::NewInstallation("fixture needs trust".into()))
                                } else if count == 0 {
                                    Err(ConnectError::AgentUnavailable("fixture agent down".into()))
                                } else {
                                    Ok(())
                                }
                            }
                        })),
                    };
                    view.waiting(cx);
                    view
                })
            });
            cx.run_until_parked();
            for delay in [1, 2, 4, 60] {
                cx.background_executor
                    .advance_clock(Duration::from_secs(delay));
                cx.run_until_parked();
            }
            if refused {
                assert_eq!(restarts.get(), 0);
                assert_eq!(calls.load(Ordering::Relaxed), 1);
                assert!(cx.read(|cx| view.read(cx).new_installation));
            } else {
                assert_eq!(restarts.get(), 1);
                assert_eq!(calls.load(Ordering::Relaxed), 2);
                assert!(marker.exists());
            }
        }
    }
}
