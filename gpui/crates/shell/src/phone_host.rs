//! This Mac's native-chat phone host. No terminal handles enter this module.
use gitterm_core::{
    chat::{
        state::AgentEvent,
        types::{HarnessCommand, HarnessEvent},
    },
    remote::{
        phone::{
            CommandFuture, PhoneHost,
            claude_chats::{Chat, ChatAttachment},
            phone_http::PhoneState,
            phones::PhoneRegistry,
        },
        phone_panel::{PairedPhoneInfo, PhonePairing},
    },
};
use gpui::{App, AppContext, Context, Entity, Global};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::sync::{mpsc, oneshot};

#[cfg(test)]
use gitterm_core::remote::phone::host_config::CONFIG_FILE;
use gitterm_core::remote::phone::host_config::{Config, interface_addresses};

pub(crate) fn native_session_ids(
    workspaces: &[gitterm_core::workspace_config::WorkspaceConfig],
) -> std::collections::HashSet<String> {
    use gitterm_core::remote::config::WorkspaceLocationConfig;
    workspaces
        .iter()
        .filter(|workspace| {
            !workspace.is_legacy_remote()
                && matches!(
                    workspace.location,
                    None | Some(WorkspaceLocationConfig::Local { .. })
                )
        })
        .flat_map(|workspace| &workspace.tabs)
        .filter(|tab| {
            tab.tab_kind.as_deref() == Some("agent")
                && tab
                    .agent_config
                    .as_ref()
                    .is_some_and(|config| config.backend().is_native())
        })
        .filter_map(|tab| tab.chat_session_id.clone())
        .collect()
}

pub(crate) struct Command {
    pub command: HarnessCommand,
    pub request: Option<gitterm_core::chat::state::RequestIdentity>,
    pub reply: oneshot::Sender<Result<(), String>>,
}
/// Core recording only mutates the final streaming fragment. History loading
/// and reset are separate replacement operations, signalled by the caller.
#[derive(Default)]
pub(crate) struct HistoryCursor {
    revision: Option<u64>,
    len: usize,
    // merge_fragment only appends bytes, including inside subagent events.
    fragment_len: Option<usize>,
}
impl HistoryCursor {
    pub fn changed_from(&mut self, history: &[AgentEvent], revision: u64, replace: bool) -> usize {
        let from = if replace || self.revision.is_none() || history.len() < self.len {
            0
        } else if self.revision == Some(revision) && history.len() == self.len {
            return self.len;
        } else if self.len > 0 && fragment_len(&history[self.len - 1]) != self.fragment_len {
            self.len - 1
        } else {
            self.len
        };
        self.len = history.len();
        self.revision = Some(revision);
        self.fragment_len = history.last().and_then(fragment_len);
        from
    }
}
fn fragment_len(event: &AgentEvent) -> Option<usize> {
    fn harness_len(event: &HarnessEvent) -> Option<usize> {
        match event {
            HarnessEvent::TextDelta(text) | HarnessEvent::ThinkingDelta(text) => Some(text.len()),
            HarnessEvent::ItemInputDelta { partial_json, .. } => Some(partial_json.len()),
            HarnessEvent::SubagentEvent { event, .. } => harness_len(event),
            _ => None,
        }
    }
    match event {
        AgentEvent::Harness(event) => harness_len(event),
        _ => None,
    }
}
struct NativeChat {
    chat: Arc<Chat>,
    backend: String,
    title: Option<String>,
    repo: String,
    // Keep one slot per source event, including events with no phone payload.
    history: Vec<Option<Value>>,
    requests: HashMap<String, gitterm_core::chat::state::RequestIdentity>,
    commands: mpsc::UnboundedSender<Command>,
    workspace: Option<u64>,
}
#[derive(Default)]
struct Workspaces {
    ordered: Vec<Value>,
    by_id: HashMap<u64, Value>,
    by_session: HashMap<String, Value>,
}
#[derive(Default)]
pub(crate) struct NativeHost {
    recordings: Option<PathBuf>,
    chats: Mutex<HashMap<String, NativeChat>>,
    recent: Mutex<Vec<Value>>,
    workspaces: Mutex<Workspaces>,
}
impl NativeHost {
    pub fn register(
        &self,
        id: &str,
        cwd: &Path,
        session: Option<String>,
        backend: String,
        commands: mpsc::UnboundedSender<Command>,
    ) -> Arc<Chat> {
        let chat = Chat::external(
            id.into(),
            cwd.to_string_lossy().into_owned(),
            session.or_else(|| Some(id.into())),
        );
        let repo = cwd
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.chats.lock().expect("phone chats poisoned").insert(
            id.into(),
            NativeChat {
                chat: chat.clone(),
                backend,
                title: None,
                repo,
                history: vec![],
                requests: HashMap::new(),
                commands,
                workspace: None,
            },
        );
        chat
    }
    pub fn set_chat_workspace(&self, id: &str, workspace: u64) {
        if let Some(chat) = self.chats.lock().expect("phone chats poisoned").get_mut(id) {
            chat.workspace = Some(workspace);
        }
    }
    fn set_workspaces(
        &self,
        catalog: &crate::workspace_config::IcedCatalog,
        visible: &[crate::WorkspaceId],
    ) {
        let by_id: HashMap<_, _> = catalog
            .open()
            .map(|(id, w)| {
                let token = id.token();
                (token, json!({"id": token, "name": w.name}))
            })
            .collect();
        let mut by_session = HashMap::new();
        for (workspace, saved) in catalog.open() {
            for id in native_session_ids(std::slice::from_ref(saved)) {
                by_session
                    .entry(id)
                    .and_modify(|owner| *owner = None)
                    .or_insert(Some(workspace));
            }
        }
        *self.workspaces.lock().expect("phone workspaces poisoned") = Workspaces {
            ordered: visible
                .iter()
                .filter_map(|id| by_id.get(&id.token()).cloned())
                .collect(),
            by_session: by_session
                .into_iter()
                .filter_map(|(uid, owner)| Some((uid, by_id.get(&owner?.token())?.clone())))
                .collect(),
            by_id,
        };
    }
    #[cfg(test)]
    pub(crate) fn listing_for_catalog(
        catalog: &crate::workspace_config::IcedCatalog,
        visible: &[crate::WorkspaceId],
    ) -> Vec<Value> {
        let host = Self::default();
        host.set_workspaces(catalog, visible);
        host.workspaces.lock().unwrap().ordered.clone()
    }

    pub fn remove(&self, id: &str) {
        if let Some(chat) = self.chats.lock().expect("phone chats poisoned").remove(id) {
            chat.chat
                .ingest(&HarnessEvent::ProcessExited { code: None });
        }
    }
    #[cfg(test)]
    pub fn publish(
        &self,
        id: &str,
        title: Option<String>,
        history: &[AgentEvent],
        requests: HashMap<String, gitterm_core::chat::state::RequestIdentity>,
        events: &[HarnessEvent],
        reset: bool,
    ) {
        self.publish_suffix(id, &title, (0, history), requests, events, reset);
    }
    /// History, authority, and numbered events share the attachment boundary.
    /// The prefix before `history.0` is unchanged; retain its payload allocations.
    pub fn publish_suffix(
        &self,
        id: &str,
        title: &Option<String>,
        history: (usize, &[AgentEvent]),
        requests: HashMap<String, gitterm_core::chat::state::RequestIdentity>,
        events: &[HarnessEvent],
        reset: bool,
    ) {
        if let Some(chat) = self.chats.lock().expect("phone chats poisoned").get_mut(id) {
            if history.0 == chat.history.len()
                && history.1.is_empty()
                && &chat.title == title
                && chat.requests == requests
                && events.is_empty()
                && !reset
            {
                return;
            }
            if &chat.title != title {
                chat.title = title.clone();
            }
            let (from, suffix) = history;
            debug_assert!(from <= chat.history.len());
            chat.history.truncate(from);
            chat.history.extend(
                suffix
                    .iter()
                    .map(gitterm_core::remote::phone::phone_http::history_payload),
            );
            if chat.requests != requests {
                chat.requests = requests;
            }
            if reset {
                chat.chat.reset_history();
            }
            for event in events {
                chat.chat.ingest(event);
            }
        }
    }
    pub fn indexed(
        &self,
        index: &[gitterm_core::chats::ChatIndexEntry],
        native_ids: &std::collections::HashSet<String>,
    ) {
        // Only conversations GPUI can resume natively. Terminal-backed indexed
        // Codex/pi entries never become phone history or command targets.
        *self.recent.lock().expect("phone recent poisoned") = index.iter().filter(|e| native_ids.contains(&e.id) && e.backend == gitterm_core::chats::ChatBackend::Claude).take(30).map(|e| json!({
            "session_id": e.id, "backend": "claude", "title": e.title, "cwd": e.cwd.to_string_lossy(), "repo": e.group_name(), "branch": e.branch,
            "mtime_unix_secs": e.mtime.duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs(), "running_chat_id": Value::Null,
        })).collect();
    }
}
impl PhoneHost for NativeHost {
    fn recordings_dir(&self) -> Option<PathBuf> {
        self.recordings.clone()
    }
    fn listing(&self) -> Result<Value, String> {
        let (mut running, mut recent) = self.list_chats()?;
        let chats = self.chats.lock().map_err(|_| "phone chats poisoned")?;
        let workspaces = self
            .workspaces
            .lock()
            .map_err(|_| "phone workspaces poisoned")?;
        // A runtime is discoverable after its native tab has an owning workspace.
        running.retain_mut(|row| {
            let workspace = row["chat_id"]
                .as_str()
                .and_then(|id| chats.get(id))
                .and_then(|chat| chat.workspace)
                .and_then(|id| workspaces.by_id.get(&id));
            if let Some(workspace) = workspace {
                row["workspace"] = workspace.clone();
            }
            workspace.is_some()
        });
        recent.retain_mut(|row| {
            let workspace = running
                .iter()
                .find(|chat| chat["claude_session_id"] == row["session_id"])
                .map(|chat| &chat["workspace"])
                .or_else(|| {
                    row["session_id"]
                        .as_str()
                        .and_then(|id| workspaces.by_session.get(id))
                });
            if let Some(workspace) = workspace {
                row["workspace"] = workspace.clone();
                true
            } else {
                false
            }
        });
        Ok(json!({"running": running, "recent": recent, "workspaces": workspaces.ordered}))
    }
    fn list_chats(&self) -> Result<(Vec<Value>, Vec<Value>), String> {
        let chats = self.chats.lock().map_err(|_| "phone chats poisoned")?;
        let mut running: Vec<_> = chats.values().filter_map(|chat| {
            let info = chat.chat.info()?;
            Some(json!({ "chat_id": info.chat_id, "claude_session_id": info.claude_session_id, "backend": chat.backend,
                "title": chat.title, "repo": chat.repo, "cwd": info.cwd, "state": match info.activity {
                    gitterm_core::remote::phone::claude_chats::ChatActivity::Idle => "idle",
                    gitterm_core::remote::phone::claude_chats::ChatActivity::TurnRunning => "turn_running",
                    gitterm_core::remote::phone::claude_chats::ChatActivity::AwaitingInput => "awaiting_input",
                }, "created_unix_secs": info.created_unix_secs, "last_activity_unix_secs": info.last_activity_unix_secs, "attached_clients": info.attached_clients }))
        }).collect();
        running.sort_by_key(|row| {
            (
                std::cmp::Reverse(row["last_activity_unix_secs"].as_u64().unwrap_or(0)),
                row["chat_id"].as_str().unwrap_or("").to_string(),
            )
        });
        let mut recent = self
            .recent
            .lock()
            .map_err(|_| "phone recent poisoned")?
            .clone();
        for row in &mut recent {
            row["running_chat_id"] = if let Some(chat) = running
                .iter_mut()
                .find(|chat| chat["claude_session_id"] == row["session_id"])
            {
                chat["title"] = row["title"].clone();
                chat["repo"] = row["repo"].clone();
                chat["chat_id"].clone()
            } else {
                Value::Null
            };
        }
        Ok((running, recent))
    }
    fn history(&self, id: &str) -> Result<Option<Vec<Value>>, String> {
        {
            let chats = self.chats.lock().map_err(|_| "phone chats poisoned")?;
            if let Some(chat) = chats.values().find(|chat| {
                chat.chat
                    .info()
                    .is_some_and(|i| i.chat_id == id || i.claude_session_id.as_deref() == Some(id))
            }) {
                return Ok(Some(chat.history.iter().flatten().cloned().collect()));
            }
        }
        // Authorization to read history comes from the native-only recent listing.
        if !self
            .recent
            .lock()
            .map_err(|_| "phone recent poisoned")?
            .iter()
            .any(|r| r["session_id"] == id)
        {
            return Ok(None);
        }
        gitterm_core::remote::phone::phone_http::history_events(id)
    }
    fn attach(&self, id: &str, after: Option<u64>) -> Option<ChatAttachment> {
        let chats = self.chats.lock().ok()?;
        let chat = chats.get(id)?;
        let mut attachment = chat.chat.attach(after, true)?;
        if after.is_none() || attachment.opened.gap {
            attachment.history = Some(chat.history.iter().flatten().cloned().collect());
        }
        Some(attachment)
    }
    fn command(&self, chat: Arc<Chat>, command: HarnessCommand) -> CommandFuture {
        let target = self.chats.lock().ok().and_then(|chats| {
            chats.get(chat.chat_id()).map(|c| {
                let request = match &command {
                    HarnessCommand::Answer { request_id, .. } => {
                        c.requests.get(request_id).cloned()
                    }
                    _ => None,
                };
                (c.commands.clone(), request)
            })
        });
        Box::pin(async move {
            let (sender, request) = target.ok_or("Native chat is closed")?;
            if matches!(command, HarnessCommand::Answer { .. }) && request.is_none() {
                return Err("that prompt was already answered".into());
            }
            let (reply, answer) = oneshot::channel();
            sender
                .send(Command {
                    command,
                    request,
                    reply,
                })
                .map_err(|_| "Native chat is closed")?;
            // Do not time out and retry a command which the UI may still admit.
            answer
                .await
                .map_err(|_| "Native chat closed before admitting the command".to_string())?
        })
    }
}

#[derive(Clone)]
pub(crate) struct PhoneAccess(pub Entity<Service>);
impl Global for PhoneAccess {}
pub(crate) enum PhoneReply {
    List(Result<Vec<PairedPhoneInfo>, String>),
    Pair(Result<PhonePairing, String>),
    Revoke(Result<bool, String>),
}

pub(crate) struct Service {
    pub host: Arc<NativeHost>,
    pub config: Config,
    pub status: String,
    pub phones: Option<Arc<PhoneRegistry>>,
    pub address: Option<SocketAddr>,
    root: PathBuf,
    executor: Arc<tokio::runtime::Runtime>,
    server: Option<gitterm_core::remote::phone::phone_http::Server>,
    generation: u64,
    valid: bool,
    /// Keeps the Mac from idle-sleeping on the power adapter while the server runs.
    awake: Option<KeepAwake>,
    pub(super) agent: Option<Arc<dyn crate::local_agent::LocalAgentLink>>,
    monitoring: bool,
}

/// `caffeinate -s` holds macOS's "prevent system sleep" assertion, which macOS
/// honours only on AC power (owner decision 2026-12-05: plugged in only), so on
/// battery or with the lid closed the Mac sleeps as usual. `-w` ends it if GPUI
/// exits without dropping it.
struct KeepAwake(std::process::Child);
impl KeepAwake {
    fn start() -> Option<Self> {
        if cfg!(test) || !cfg!(target_os = "macos") {
            return None;
        }
        match std::process::Command::new("/usr/bin/caffeinate")
            .args(["-s", "-w", &std::process::id().to_string()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(child) => Some(Self(child)),
            Err(error) => {
                eprintln!("[phone] could not keep this Mac awake on power: {error}");
                None
            }
        }
    }
}
impl Drop for KeepAwake {
    fn drop(&mut self) {
        _ = self.0.kill();
        _ = self.0.wait();
    }
}
impl Service {
    #[cfg(test)]
    pub(crate) fn server_is_stopped(&self) -> bool {
        self.server.is_none() && self.address.is_none()
    }

    pub fn install(root: PathBuf, cx: &mut App) -> Result<(), String> {
        // Isolated launches and tests never probe the user's real agent.
        let link = (!cfg!(test)
            && crate::local_agent::lifecycle::manages_root(&root, dirs::home_dir().as_deref()))
        .then(|| {
            Arc::new(crate::local_agent::SystemLink) as Arc<dyn crate::local_agent::LocalAgentLink>
        });
        let agent_config = link.as_ref().and_then(|_| {
            dirs::home_dir().map(|home| home.join(".config/gitterm-v6-agent/config.json"))
        });
        Self::install_with_link(root, link, agent_config, cx)
    }

    fn install_with_link(
        root: PathBuf,
        link: Option<Arc<dyn crate::local_agent::LocalAgentLink>>,
        agent_config: Option<PathBuf>,
        cx: &mut App,
    ) -> Result<(), String> {
        let configured_owner = agent_config
            .as_deref()
            .map(gitterm_core::remote::config::agent_owns_phone_host)
            .transpose()?
            .unwrap_or(false);
        let executor = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?,
        );
        let config = Config::load(&root);
        let valid = config.is_ok();
        let status = config
            .as_ref()
            .err()
            .cloned()
            .unwrap_or_else(|| "Phone access is off".into());
        let service = cx.new(|_| Self {
            host: Arc::new(NativeHost {
                recordings: Some(root.join("recordings")),
                ..Default::default()
            }),
            config: config.unwrap_or_default(),
            status,
            phones: None,
            address: None,
            root,
            executor,
            server: None,
            generation: 0,
            valid,
            awake: None,
            agent: link.clone().filter(|_| configured_owner),
            monitoring: link.is_some(),
        });
        cx.set_global(PhoneAccess(service.clone()));
        service.update(cx, |s, cx| {
            if !s.monitoring && s.valid && s.config.enabled {
                s.start(cx);
            }
        });
        if let Some(link) = link {
            service.update(cx, |_, cx| {
                cx.spawn(async move |service, cx| {
                    loop {
                        let transport = link.clone();
                        let agent_config = agent_config.clone();
                        let result = cx
                            .background_executor()
                            .spawn(async move {
                                let configured_owner = agent_config
                                    .as_deref()
                                    .map(gitterm_core::remote::config::agent_owns_phone_host)
                                    .transpose()?
                                    .unwrap_or(false);
                                let handshake = transport.handshake()?;
                                let owns = configured_owner
                                    || handshake.capabilities.iter().any(|c| {
                                        c == gitterm_core::remote::client::PHONE_HOST_CAPABILITY
                                    });
                                let status = if owns {
                                    Some(transport.phone_host(None))
                                } else {
                                    None
                                };
                                Ok::<_, String>(status)
                            })
                            .await;
                        if service
                            .update(cx, |s, cx| s.agent_probed(link.clone(), result, cx))
                            .is_err()
                        {
                            break;
                        }
                        cx.background_executor()
                            .timer(std::time::Duration::from_secs(5))
                            .await;
                    }
                })
                .detach();
            });
        }
        Ok(())
    }

    fn agent_probed(
        &mut self,
        link: Arc<dyn crate::local_agent::LocalAgentLink>,
        result: Result<
            Option<Result<gitterm_core::remote::client::PhoneHostResponse, String>>,
            String,
        >,
        cx: &mut Context<Self>,
    ) {
        let first = self.monitoring;
        self.monitoring = false;
        match result {
            Ok(Some(status)) => {
                if self.agent.is_none() {
                    self.generation += 1;
                }
                self.server = None;
                self.address = None;
                self.phones = None;
                self.awake = None;
                self.agent = Some(link);
                self.agent_status(status);
            }
            Ok(None) => {
                if self.agent.take().is_some() || first {
                    // Reload changes made by the agent so rollback keeps panel on/off.
                    match Config::load(&self.root) {
                        Ok(config) => {
                            self.config = config;
                            self.valid = true;
                            self.start(cx);
                        }
                        Err(error) => {
                            self.valid = false;
                            self.status = error;
                        }
                    }
                }
            }
            Err(error) => {
                // Loss of transport is not a transfer of ownership. Only a new
                // authenticated handshake without the capability restores local hosting.
                if self.agent.is_some() {
                    self.status = error;
                } else if first && self.valid {
                    self.start(cx);
                }
            }
        }
        cx.notify();
    }

    fn agent_status(
        &mut self,
        result: Result<gitterm_core::remote::client::PhoneHostResponse, String>,
    ) {
        match result {
            Ok(status) => {
                self.config.enabled = status.enabled;
                self.status = status.status;
            }
            Err(error) => self.status = error,
        }
    }

    pub fn set_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if let Some(link) = self.agent.clone() {
            let generation = self.generation;
            let call = cx
                .background_executor()
                .spawn(async move { link.phone_host(Some(enabled)) });
            cx.spawn(async move |service, cx| {
                let result = call.await;
                _ = service.update(cx, |s, cx| {
                    if s.generation == generation && s.agent.is_some() {
                        s.agent_status(result);
                        cx.notify();
                    }
                });
            })
            .detach();
            return;
        }
        if !self.valid || self.monitoring {
            return;
        }
        let config = Config {
            enabled,
            ..self.config.clone()
        };
        if let Err(error) = config.save(&self.root) {
            self.status = error;
            cx.notify();
            return;
        }
        self.config = config;
        self.start(cx);
    }
    fn start(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        self.server = None;
        self.address = None;
        self.awake = None;
        if self.agent.is_some() || self.monitoring {
            return;
        }
        if !self.config.enabled {
            self.status = "Phone access is off".into();
            cx.notify();
            return;
        }
        self.status = "Starting phone access…".into();
        let generation = self.generation;
        let config = self.config.clone();
        let started = cx.background_executor().spawn(async move {
            let address = config.address(interface_addresses()?)?;
            Ok::<_, String>(address)
        });
        cx.spawn(async move |service, cx| {
            let result = started.await;
            _ = service.update(cx, |service, cx| {
                service.finish_start(generation, result, cx)
            });
        })
        .detach();
        cx.notify();
    }
    fn finish_start(
        &mut self,
        generation: u64,
        result: Result<SocketAddr, String>,
        cx: &mut Context<Self>,
    ) {
        if self.generation != generation
            || !self.config.enabled
            || self.agent.is_some()
            || self.monitoring
        {
            return;
        }
        // Binding is quick and stays on the owner thread: a prepared start
        // cannot open a listener after the user has turned access off.
        let result = result.and_then(|address| {
            let phones = PhoneRegistry::load(&self.root)?;
            let state = PhoneState::new("This Mac".into(), phones.clone(), self.host.clone())?;
            let _entered = self.executor.enter();
            let server = gitterm_core::remote::phone::phone_http::spawn_owned(state, address)?;
            Ok((address, phones, server))
        });
        match result {
            Ok((address, phones, server)) => {
                self.address = Some(address);
                self.phones = Some(phones);
                self.server = Some(server);
                self.awake = KeepAwake::start();
                self.status =
                    "Phone access is on · native chats only · Mac stays awake while plugged in"
                        .into();
            }
            Err(error) => self.status = error,
        }
        cx.notify();
    }
    pub fn list(&self) -> Result<Vec<PairedPhoneInfo>, String> {
        let phones = match &self.phones {
            Some(phones) => phones.clone(),
            None => PhoneRegistry::load(&self.root)?,
        };
        Ok(phones
            .list()
            .into_iter()
            .map(|p| PairedPhoneInfo {
                id: p.id,
                name: p.name,
                scope: p.scope.label().into(),
                chat_start_grant: false,
                created_unix_secs: p.created_unix_secs,
                last_seen_unix_secs: p.last_seen_unix_secs,
            })
            .collect())
    }
    pub fn pair(&self, name: &str, scope: &str) -> Result<PhonePairing, String> {
        let address = self.address.ok_or_else(|| self.status.clone())?;
        let phones = self.phones.as_ref().ok_or_else(|| self.status.clone())?;
        let pairing = phones.create_pairing(
            name,
            gitterm_core::remote::phone::phones::PhoneScope::parse(scope)?,
        )?;
        Ok(PhonePairing {
            pairing_url: format!("http://{address}/pair#{}", pairing.code),
            short_code: pairing.short_code,
            expires_unix_secs: pairing
                .expires
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            scope: pairing.scope.label().into(),
        })
    }
    pub fn revoke(&self, id: &str) -> Result<bool, String> {
        let phones = match &self.phones {
            Some(phones) => phones.clone(),
            None => PhoneRegistry::load(&self.root)?,
        };
        phones.revoke(id)
    }
}

impl crate::Shell {
    pub(crate) fn sync_phone_workspaces(&self, cx: &App) {
        let Some(service) = cx.try_global::<PhoneAccess>() else {
            return;
        };
        if let Some(catalog) = self.owner.read(cx).iced_catalog() {
            service.0.read(cx).host.set_workspaces(
                catalog,
                &self
                    .visible_workspace_indices(cx)
                    .into_iter()
                    .map(|index| self.workspaces[index].workspace.id)
                    .collect::<Vec<_>>(),
            );
        }
    }
    pub(crate) fn open_local_phone_panel(
        &mut self,
        window: &mut gpui::Window,
        cx: &mut Context<Self>,
    ) {
        use crate::phone::{PhonePanel, PhonePanelOutcome};
        let key = gitterm_core::workspace::LOCAL_GROUP;
        let panel = cx.new(|cx| {
            let mut panel = PhonePanel::new(key.into(), "This Mac".into(), window, cx);
            panel.local = true;
            panel
        });
        if let Some(service) = cx.try_global::<PhoneAccess>().map(|s| s.0.clone()) {
            panel.update(cx, |panel, cx| panel.observe_access(&service, cx));
        }
        let subscription = cx.subscribe_in(
            &panel,
            window,
            |shell, _, outcome: &PhonePanelOutcome, window, cx| {
                match outcome {
                    PhonePanelOutcome::Close => {
                        shell.remote.phone = None;
                        shell.cover_sheet(
                            shell.new_work_sheet.is_some() || shell.folder_picker().is_some(),
                            window,
                            cx,
                        );
                    }
                    _ => shell.local_phone_call(Some(outcome.clone()), cx),
                }
                cx.notify();
            },
        );
        self.remote.phone = Some((panel, subscription));
        self.cover_sheet(true, window, cx);
        self.local_phone_call(None, cx);
        cx.notify();
    }
    fn local_phone_call(
        &mut self,
        outcome: Option<crate::phone::PhonePanelOutcome>,
        cx: &mut Context<Self>,
    ) {
        use crate::phone::PhonePanelOutcome;
        use gitterm_core::remote::phone_panel::PhoneRequest;
        let Some(panel) = self.phone_panel().cloned() else {
            return;
        };
        let service = cx.try_global::<PhoneAccess>().map(|s| s.0.clone());
        let call = panel.update(cx, |panel, cx| {
            panel.panel.set_device_name(panel.device_name(cx));
            let resolve = |_: &str| {
                service
                    .clone()
                    .ok_or_else(|| "Phone access is available in Live mode.".to_string())
            };
            let scope = if panel.full {
                "full"
            } else if panel.panel.allow_act {
                "act"
            } else {
                "view"
            };
            let call = match outcome {
                Some(PhonePanelOutcome::Create) => {
                    let grant = panel.chat_start_grant && panel.offers_chat_start_grant(cx);
                    panel.panel.create_with_scope(scope, grant, resolve)
                }
                Some(PhonePanelOutcome::Revoke(id)) => panel.panel.revoke(id, resolve),
                _ => panel.panel.list(resolve),
            };
            cx.notify();
            call
        });
        let Some(call) = call else {
            return;
        };
        let key = call.remote_id;
        if let Some(link) = call.client.read(cx).agent.clone() {
            let generation = call.client.read(cx).generation;
            let access = call.client.clone();
            let result = cx
                .background_executor()
                .spawn(async move { link.phone_call(call.request) });
            cx.spawn(async move |shell, cx| {
                let result = result.await;
                _ = shell.update(cx, |shell, cx| {
                    if access.read(cx).generation != generation || access.read(cx).agent.is_none() {
                        return;
                    }
                    let revoked = matches!(result, PhoneReply::Revoke(_));
                    panel.update(cx, |p, cx| match result {
                        PhoneReply::List(result) => p.phones_loaded(&key, result, cx),
                        PhoneReply::Pair(result) => p.pairing_created(&key, result, cx),
                        PhoneReply::Revoke(result) => {
                            p.panel.revoked(&key, result, |_| Ok(()));
                            cx.notify();
                        }
                    });
                    if revoked {
                        shell.local_phone_call(None, cx);
                    }
                });
            })
            .detach();
            return;
        }
        // Pair/revoke persist through the same registry used by the live server.
        // They never pass through the Iced DesktopStore/settings writer.
        match call.request {
            PhoneRequest::List => {
                let result = call.client.read(cx).list();
                panel.update(cx, |p, cx| p.phones_loaded(&key, result, cx));
            }
            PhoneRequest::Create {
                device_name, scope, ..
            } => {
                let result = call.client.read(cx).pair(&device_name, scope);
                panel.update(cx, |p, cx| p.pairing_created(&key, result, cx));
            }
            PhoneRequest::Revoke { id } => {
                let result = call.client.read(cx).revoke(&id);
                panel.update(cx, |p, cx| {
                    p.panel.revoked(&key, result, |_| Ok(()));
                    cx.notify();
                });
                self.local_phone_call(None, cx);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_agent::LocalAgentLink as _;
    use gitterm_core::chat::types::{RuntimeRequestKind, TurnStatus};
    use std::net::{IpAddr, Ipv4Addr};

    fn history_host() -> NativeHost {
        let host = NativeHost::default();
        let (commands, _receiver) = mpsc::unbounded_channel();
        host.register(
            "chat",
            Path::new("/fixture/repo"),
            None,
            "claude".into(),
            commands,
        );
        host
    }

    fn publish_state(
        host: &NativeHost,
        cursor: &mut HistoryCursor,
        state: &gitterm_core::chat::state::State,
        replace: bool,
    ) {
        let from = cursor.changed_from(&state.conversation, state.revision, replace);
        host.publish_suffix(
            "chat",
            &None,
            (from, &state.conversation[from..]),
            Default::default(),
            &[],
            false,
        );
    }

    fn assert_full_history(host: &NativeHost, state: &gitterm_core::chat::state::State) {
        let expected: Vec<_> = state
            .conversation
            .iter()
            .filter_map(AgentEvent::webview_payload)
            .collect();
        let actual = host.history("chat").unwrap().unwrap();
        assert_eq!(
            serde_json::to_vec(&actual).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
        let attachment = host.attach("chat", None).unwrap();
        let attached = attachment.history.as_ref().unwrap();
        assert_eq!(
            serde_json::to_vec(attached).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
    }

    #[test]
    fn phone_history_append_retains_all_existing_payloads_and_idle_does_nothing() {
        use gitterm_core::chat::state::{Intent, State};
        let host = history_host();
        let mut state = State::default();
        for i in 0..2048 {
            state.reduce(Intent::Record {
                event: AgentEvent::user_prompt(&format!("prompt {i}")),
                now_ms: None,
            });
        }
        // Keep a mergeable tail too: an append must retain that allocation.
        state.reduce(Intent::Record {
            event: AgentEvent::Harness(HarnessEvent::TextDelta("tail".into())),
            now_ms: None,
        });
        let mut cursor = HistoryCursor::default();
        publish_state(&host, &mut cursor, &state, false);
        let pointers = || {
            let chats = host.chats.lock().unwrap();
            chats["chat"]
                .history
                .iter()
                .map(|payload| {
                    let value = payload.as_ref().unwrap();
                    value["text"]
                        .as_str()
                        .or_else(|| value["event"]["data"].as_str())
                        .unwrap()
                        .as_ptr()
                })
                .collect::<Vec<_>>()
        };
        let original = pointers();
        state.reduce(Intent::Record {
            event: AgentEvent::user_prompt("one more"),
            now_ms: None,
        });
        publish_state(&host, &mut cursor, &state, false);
        assert_eq!(&pointers()[..original.len()], original);
        let appended = pointers();
        assert_eq!(
            cursor.changed_from(&state.conversation, state.revision, false),
            state.conversation.len()
        );
        publish_state(&host, &mut cursor, &state, false);
        assert_eq!(pointers(), appended);
        assert_full_history(&host, &state);
    }

    #[test]
    fn phone_history_merged_fragments_and_mixed_payloads_match_full_history() {
        use gitterm_core::chat::state::{Intent, State};
        let host = history_host();
        let mut state = State::default();
        let mut cursor = HistoryCursor::default();
        for event in [
            AgentEvent::user_prompt("mixed history"),
            AgentEvent::AssistantText("excluded typed variant".into()),
            AgentEvent::Other(json!({"kind":"turn_timing", "start_ms":1234})),
            AgentEvent::Harness(HarnessEvent::TextDelta("first".into())),
            AgentEvent::Harness(HarnessEvent::TextDelta(" second".into())),
            AgentEvent::Harness(HarnessEvent::ThinkingDelta("thinking".into())),
            AgentEvent::Harness(HarnessEvent::ThinkingDelta(" more".into())),
            AgentEvent::Harness(HarnessEvent::ItemInputDelta {
                id: "tool".into(),
                partial_json: "{".into(),
            }),
            AgentEvent::Harness(HarnessEvent::ItemInputDelta {
                id: "tool".into(),
                partial_json: "}".into(),
            }),
            AgentEvent::Harness(HarnessEvent::SubagentEvent {
                parent_tool_use_id: "worker".into(),
                event: Box::new(HarnessEvent::TextDelta("nested".into())),
            }),
            AgentEvent::Harness(HarnessEvent::SubagentEvent {
                parent_tool_use_id: "worker".into(),
                event: Box::new(HarnessEvent::TextDelta(" delta".into())),
            }),
        ] {
            state.reduce(Intent::Record {
                event,
                now_ms: Some(1234),
            });
            publish_state(&host, &mut cursor, &state, false);
            assert_full_history(&host, &state);
        }
        // Multiple records between publications can both merge the old tail
        // and append a new event.
        state.reduce(Intent::Record {
            event: AgentEvent::Harness(HarnessEvent::SubagentEvent {
                parent_tool_use_id: "worker".into(),
                event: Box::new(HarnessEvent::TextDelta(" final".into())),
            }),
            now_ms: None,
        });
        state.reduce(Intent::Record {
            event: AgentEvent::user_prompt("next"),
            now_ms: None,
        });
        publish_state(&host, &mut cursor, &state, false);
        assert_full_history(&host, &state);
    }

    #[test]
    fn phone_history_shrink_reset_and_prepend_replace_the_published_history() {
        use gitterm_core::chat::state::{Intent, State};
        let host = history_host();
        let mut state = State::default();
        let mut cursor = HistoryCursor::default();
        for text in ["first", "second", "third"] {
            state.reduce(Intent::Record {
                event: AgentEvent::user_prompt(text),
                now_ms: None,
            });
        }
        publish_state(&host, &mut cursor, &state, false);
        state.conversation.truncate(1);
        publish_state(&host, &mut cursor, &state, false);
        assert_full_history(&host, &state);
        state.reduce(Intent::HistoryLoaded(vec![AgentEvent::user_prompt(
            "prepended",
        )]));
        publish_state(&host, &mut cursor, &state, true);
        assert_full_history(&host, &state);
        // Same-length replacement must not be mistaken for an idle publish.
        state.reduce(Intent::ResetHistory);
        for text in ["replacement", "history"] {
            state.reduce(Intent::Record {
                event: AgentEvent::user_prompt(text),
                now_ms: None,
            });
        }
        publish_state(&host, &mut cursor, &state, true);
        assert_full_history(&host, &state);
        state.reduce(Intent::ResetHistory);
        publish_state(&host, &mut cursor, &state, false);
        assert_full_history(&host, &state);
    }

    #[test]
    fn gpui_phone_replies_match_mobile_bridge_fixtures() {
        use gitterm_core::{
            chats::{ChatBackend, ChatIndexEntry},
            workspace_config::WorkspacesFile,
        };

        let file: WorkspacesFile = serde_json::from_value(json!({"active_workspace":0,"workspaces":[
            {"name":"Product","abbrev":"P","color":"blue","dir":"/fixture/product","tabs":[
                {"dir":"/fixture/product","tab_kind":"agent","agent_config":{"backend":"claude","model":"fixture"},"chat_session_id":"running-session"}
            ]},
            {"name":"Archive","abbrev":"A","color":"blue","dir":"/fixture/archive","tabs":[
                {"dir":"/fixture/archive","tab_kind":"agent","agent_config":{"backend":"claude","model":"fixture"},"chat_session_id":"recent-session"}
            ]}
        ]})).unwrap();
        let catalog =
            crate::workspace_config::IcedCatalog::from_document(Path::new("/fixture/config"), file);
        let host = NativeHost::default();
        host.set_workspaces(
            &catalog,
            &[
                crate::WorkspaceId::fixture(1),
                crate::WorkspaceId::fixture(2),
            ],
        );
        let entry = |id: &str, title: &str, workspace: &str| ChatIndexEntry {
            id: id.into(),
            backend: ChatBackend::Claude,
            path: format!("/fixture/{id}.jsonl").into(),
            cwd: format!("/fixture/{workspace}").into(),
            repo_root: None,
            is_worktree: false,
            branch: Some("main".into()),
            title: title.into(),
            latest: None,
            mtime: std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_123),
            size: 1,
            dead_cwd: false,
            facts: None,
            root_id: None,
        };
        host.indexed(
            &[
                entry("running-session", "Running fixture", "product"),
                entry("recent-session", "Recent fixture", "archive"),
            ],
            &native_session_ids(catalog.workspaces()),
        );
        let (commands, _receiver) = mpsc::unbounded_channel();
        host.register(
            "fixture-chat",
            Path::new("/fixture/product"),
            Some("running-session".into()),
            "claude".into(),
            commands,
        );
        host.set_chat_workspace("fixture-chat", 1);
        let prompt = AgentEvent::user_prompt("Please inspect the fixture.");
        let tool_started = AgentEvent::Harness(HarnessEvent::ItemStarted {
            id: "tool-1".into(),
            kind: gitterm_core::chat::types::ItemKind::ToolCall {
                name: "Bash".into(),
                input: json!({"command":"pwd"}),
            },
        });
        let tool_completed = AgentEvent::Harness(HarnessEvent::ItemCompleted {
            id: "tool-1".into(),
            output: "/fixture/product".into(),
            is_error: false,
        });
        let delegation = AgentEvent::Other(json!({
            "kind":"delegation",
            "delegation": {
                "delegation_id":"worker-1", "kind":"implement",
                "parent":{"session_uid":"parent","workspace":"product","cwd":"/fixture/product"},
                "child":{"runner":"codex_review","model":"fixture"},
                "brief":"Inspect fixture", "status":{"state":"completed"},
                "created_at":"2026-12-05T00:00:00Z", "updated_at":"2026-12-05T00:01:00Z"
            }
        }));
        host.publish(
            "fixture-chat",
            Some("Running fixture".into()),
            &[prompt, tool_started, tool_completed, delegation,
                AgentEvent::Harness(HarnessEvent::TextDelta("| Feature | Result |\n| - | - |\n| Tables | **Ready** |\n\nhttps://github.com/Tru-Insights/gitterm".into())),
                AgentEvent::Harness(HarnessEvent::ItemStarted {
                    id: "recording-1".into(),
                    kind: gitterm_core::chat::types::ItemKind::ToolCall {
                        name: "mcp__gitterm_browser__browser_record_stop".into(), input: json!({}),
                    },
                }),
                AgentEvent::Harness(HarnessEvent::ItemCompleted {
                    id: "recording-1".into(), output: r#"{"recording":{"id":"0123456789abcdef","label":"Fixture recording","duration_ms":2500,"path":"/untrusted/fixture.mp4"}}"#.into(), is_error: false,
                }),
            ],
            Default::default(),
            &[],
            false,
        );

        let mut listing = host.listing().unwrap();
        // Match the metadata added by core's /api/chats handler.
        listing["protocol"] = json!(1);
        listing["agent"] = json!("Fixture Mac");
        listing["phone"] = json!({"id":"phone-fixture","name":"Fixture phone","scope":"full"});
        // Chat::external captures wall-clock creation/activity seconds.
        for row in listing["running"].as_array_mut().unwrap() {
            row["created_unix_secs"] = json!(0);
            row["last_activity_unix_secs"] = json!(0);
        }
        assert_eq!(
            listing,
            serde_json::from_str::<Value>(include_str!(
                "../../../../crates/gitterm-mobile/tests/fixtures/gpui/chats.json"
            ))
            .unwrap()
        );
        assert_eq!(
            host.history("running-session").unwrap().unwrap(),
            serde_json::from_str::<Vec<Value>>(include_str!(
                "../../../../crates/gitterm-mobile/tests/fixtures/gpui/history.json"
            ))
            .unwrap()
        );
    }
    #[test]
    fn remote_bar_phone_listing_keeps_picker_and_mirror_when_local_is_active() {
        use crate::workspace_config::IcedCatalog;
        use gitterm_core::workspace_config::WorkspacesFile;
        let file: WorkspacesFile = serde_json::from_value(json!({
            "active_workspace":0, "workspaces":[
                {"name":"Local", "abbrev":"L", "color":"blue", "dir":"/fixture/local", "tabs":[]},
                {"name":"Mirror", "abbrev":"M", "color":"blue", "dir":"/fixture/mirror", "tabs":[],
                    "agent_workspace":"Mirror", "location":{"kind":"remote_agent", "remote_id":"fixture", "workspace_id":"Mirror", "root":"/fixture/mirror"}},
                {"name":"Picker", "abbrev":"P", "color":"green", "dir":"/fixture/picker", "tabs":[],
                    "location":{"kind":"remote_agent", "remote_id":"fixture", "workspace_id":"/fixture/picker", "root":"/fixture/picker"}}
            ]
        })).unwrap();
        let catalog = IcedCatalog::from_document(Path::new("/fixture/config"), file);
        let host = NativeHost::default();
        host.set_workspaces(
            &catalog,
            &catalog.visible_order(Some(crate::WorkspaceId::fixture(1))),
        );
        assert_eq!(
            host.listing().unwrap()["workspaces"],
            json!([
                {"id":2, "name":"Mirror"}, {"id":3, "name":"Picker"}, {"id":1, "name":"Local"}
            ])
        );
    }

    #[test]
    fn workspace_listing_uses_bar_order_and_tab_identity_and_tracks_rename() {
        use gitterm_core::{
            chats::{ChatBackend, ChatIndexEntry},
            workspace_config::WorkspacesFile,
        };
        let file: WorkspacesFile = serde_json::from_value(json!({"active_workspace":0,"workspaces":[
            {"name":"First", "abbrev":"F", "color":"blue", "dir":"/fixture/repo", "tabs":[
                {"dir":"/fixture/repo", "tab_kind":"agent", "agent_config":{"backend":"claude", "model":"fixture"}, "chat_session_id":"recent"}
            ]},
            {"name":"Second", "abbrev":"S", "color":"blue", "dir":"/fixture/repo", "tabs":[]}
        ]})).unwrap();
        let mut catalog =
            crate::workspace_config::IcedCatalog::from_document(Path::new("/fixture/config"), file);
        catalog.set_order_for_test(vec![
            crate::WorkspaceId::fixture(2),
            crate::WorkspaceId::fixture(1),
        ]);
        let host = NativeHost::default();
        host.set_workspaces(&catalog, &catalog.visible_order(None));
        let entry = ChatIndexEntry {
            id: "recent".into(),
            backend: ChatBackend::Claude,
            path: "/fixture/recent.jsonl".into(),
            cwd: "/fixture/repo".into(),
            repo_root: None,
            is_worktree: false,
            branch: None,
            title: "Recent".into(),
            latest: None,
            mtime: std::time::SystemTime::UNIX_EPOCH,
            size: 0,
            dead_cwd: false,
            facts: None,
            root_id: None,
        };
        host.indexed(&[entry], &native_session_ids(catalog.workspaces()));
        let (commands, _receiver) = mpsc::unbounded_channel();
        host.register(
            "native-pi",
            Path::new("/fixture/repo"),
            Some("recent".into()),
            "pi".into(),
            commands,
        );
        host.set_chat_workspace("native-pi", 2);
        let listing = host.listing().unwrap();
        assert_eq!(
            listing["workspaces"],
            json!([{"id":2,"name":"Second"},{"id":1,"name":"First"}])
        );
        assert_eq!(listing["running"][0]["backend"], "pi");
        assert_eq!(listing["running"][0]["workspace"], listing["workspaces"][0]);
        // Running ownership takes precedence over an older saved tab identity.
        assert_eq!(listing["recent"][0]["workspace"], listing["workspaces"][0]);
        host.remove("native-pi");
        catalog.row_for_test(0).name = "Renamed".into();
        catalog.set_order_for_test(vec![
            crate::WorkspaceId::fixture(1),
            crate::WorkspaceId::fixture(2),
        ]);
        host.set_workspaces(&catalog, &[crate::WorkspaceId::fixture(1)]);
        let listing = host.listing().unwrap();
        assert!(listing["running"].as_array().unwrap().is_empty());
        assert_eq!(listing["workspaces"], json!([{"id":1,"name":"Renamed"}]));
        assert_eq!(
            listing["recent"][0]["workspace"],
            json!({"id":1,"name":"Renamed"})
        );
    }
    #[derive(Default)]
    struct PhoneAgent(std::sync::Mutex<Vec<String>>);
    impl crate::local_agent::LocalAgentLink for PhoneAgent {
        fn handshake(&self) -> Result<gitterm_core::remote::client::RemoteAgentHandshake, String> {
            Ok(gitterm_core::remote::client::RemoteAgentHandshake {
                owns_tasks: false,
                task_host_error: String::new(),
                remote_id: "fixture".into(),
                endpoint: "http://127.0.0.1:8797".into(),
                agent_name: "fixture".into(),
                agent_version: "fixture".into(),
                protocol_version: 1,
                capabilities: vec![gitterm_core::remote::client::PHONE_HOST_CAPABILITY.into()],
                home_dir: "/fixture".into(),
            })
        }
        fn connect(
            &self,
            _: crate::local_agent::Hello,
        ) -> Result<crate::local_agent::Connection, String> {
            Err("unused".into())
        }
        fn phone_host(
            &self,
            enabled: Option<bool>,
        ) -> Result<gitterm_core::remote::client::PhoneHostResponse, String> {
            self.0.lock().unwrap().push(format!("enabled {enabled:?}"));
            Ok(gitterm_core::remote::client::PhoneHostResponse {
                enabled: enabled.unwrap_or(true),
                address: "127.0.0.1:17778".into(),
                status: "agent fixture".into(),
            })
        }
        fn phone_call(
            &self,
            request: gitterm_core::remote::phone_panel::PhoneRequest,
        ) -> PhoneReply {
            use gitterm_core::remote::phone_panel::PhoneRequest;
            match request {
                PhoneRequest::List => {
                    self.0.lock().unwrap().push("list".into());
                    PhoneReply::List(Ok(vec![PairedPhoneInfo {
                        id: "fixture-phone".into(),
                        name: "fixture".into(),
                        scope: "act".into(),
                        chat_start_grant: false,
                        created_unix_secs: 0,
                        last_seen_unix_secs: 0,
                    }]))
                }
                PhoneRequest::Create {
                    scope,
                    chat_start_grant,
                    ..
                } => {
                    self.0.lock().unwrap().push(if chat_start_grant {
                        format!("pair {scope} with chat start")
                    } else {
                        format!("pair {scope}")
                    });
                    PhoneReply::Pair(Ok(PhonePairing {
                        pairing_url: "http://127.0.0.1:17778/pair#fixture".into(),
                        short_code: "ABCD-EFGH".into(),
                        scope: scope.into(),
                        expires_unix_secs: 0,
                    }))
                }
                PhoneRequest::Revoke { id } => {
                    self.0.lock().unwrap().push(format!("revoke {id}"));
                    PhoneReply::Revoke(Ok(true))
                }
            }
        }
    }

    #[gpui::test]
    fn configured_agent_unreachable_never_starts_native_host(cx: &mut gpui::TestAppContext) {
        struct Unreachable;
        impl crate::local_agent::LocalAgentLink for Unreachable {
            fn handshake(
                &self,
            ) -> Result<gitterm_core::remote::client::RemoteAgentHandshake, String> {
                Err("fixture agent unavailable".into())
            }
            fn connect(
                &self,
                _: crate::local_agent::Hello,
            ) -> Result<crate::local_agent::Connection, String> {
                Err("fixture agent unavailable".into())
            }
        }
        use crate::remote_shell_tests::{draw, fixture};
        let _test_app = crate::test_app::Cleanup::new(cx);
        let (f, cx) = fixture(cx);
        let root = f.root.path().join("phone");
        Config {
            enabled: true,
            port: 17778,
        }
        .save(&root)
        .unwrap();
        let config_path = f.root.path().join("agent.json");
        std::fs::write(&config_path, r#"{"phone_addr":"app"}"#).unwrap();
        cx.update(|_, cx| {
            Service::install_with_link(
                root.clone(),
                Some(Arc::new(Unreachable)),
                Some(config_path),
                cx,
            )
            .unwrap()
        });
        let service = cx.read(|cx| cx.global::<PhoneAccess>().0.clone());
        // Ownership is known even before the first failed handshake returns.
        assert!(service.read_with(cx, |s, _| s.agent.is_some()));
        draw(cx);
        service.update(cx, |s, cx| {
            assert!(s.agent.is_some());
            assert!(s.server_is_stopped());
            assert_eq!(s.status, "fixture agent unavailable");
            s.finish_start(s.generation, Ok("127.0.0.1:0".parse().unwrap()), cx);
            assert!(s.server_is_stopped());
            s.set_enabled(false, cx);
        });
        draw(cx);
        assert_eq!(
            service.read_with(cx, |s, _| s.status.clone()),
            "Agent phone host unavailable"
        );
        assert!(Config::load(&root).unwrap().enabled);
        f.shell.update_in(cx, |shell, window, cx| {
            shell.open_local_phone_panel(window, cx)
        });
        draw(cx);
        cx.read(|cx| {
            let panel = f.shell.read(cx).phone_panel().unwrap().read(cx);
            assert!(panel.panel.phones.as_ref().is_some_and(Vec::is_empty));
            assert!(
                panel
                    .panel
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("unavailable"))
            );
        });
        assert!(!root.join("phones.json").exists());
    }

    #[gpui::test]
    fn initial_phone_host_capability_prevents_native_start(cx: &mut gpui::TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        let dir = tempfile::tempdir().unwrap();
        Config {
            enabled: true,
            port: 17778,
        }
        .save(dir.path())
        .unwrap();
        let agent = Arc::new(PhoneAgent::default());
        cx.update(|cx| {
            Service::install_with_link(dir.path().into(), Some(agent.clone()), None, cx).unwrap()
        });
        cx.run_until_parked();
        cx.read_global::<PhoneAccess, _>(|access, cx| {
            let service = access.0.read(cx);
            assert!(service.agent.is_some());
            assert!(service.server_is_stopped());
            assert_eq!(service.status, "agent fixture");
        });
        assert_eq!(*agent.0.lock().unwrap(), ["enabled None"]);
        assert!(!dir.path().join("phones.json").exists());
    }

    #[gpui::test]
    fn agent_ownership_stops_native_listener_and_routes_the_local_panel(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::remote_shell_tests::{draw, fixture};
        let _test_app = crate::test_app::Cleanup::new(cx);
        let (f, cx) = fixture(cx);
        let root = f.root.path().join("phone");
        cx.update(|_, cx| Service::install(root.clone(), cx).unwrap());
        let service = cx.read(|cx| cx.global::<PhoneAccess>().0.clone());
        // Begin with a real isolated NativeHost listener, then cut it over.
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let agent = Arc::new(PhoneAgent::default());
        service.update(cx, |s, cx| {
            s.config.enabled = true;
            s.finish_start(0, Ok(address), cx);
            assert!(s.server.is_some());
            s.agent_probed(agent.clone(), Ok(Some(agent.phone_host(None))), cx);
            assert!(s.server_is_stopped());
            let generation = s.generation;
            s.finish_start(generation, Ok(address), cx);
            assert!(s.server_is_stopped());
            s.agent_probed(agent.clone(), Err("transport lost".into()), cx);
            assert!(s.agent.is_some());
        });
        f.shell.update_in(cx, |shell, window, cx| {
            shell.open_local_phone_panel(window, cx)
        });
        draw(cx);
        let panel = cx.read(|cx| f.shell.read(cx).phone_panel().unwrap().clone());
        assert!(cx.debug_bounds("phone-allow-new-chats").is_none());
        panel.update(cx, |p, cx| {
            p.panel.set_allow_act(true);
            cx.notify();
        });
        draw(cx);
        assert!(cx.debug_bounds("phone-allow-new-chats").is_some());
        crate::remote_shell_tests::click("phone-allow-new-chats", cx);
        assert!(panel.read_with(cx, |p, _| p.chat_start_grant));
        panel.update(cx, |p, cx| p.create(cx));
        draw(cx);
        cx.read(|cx| {
            assert!(panel.read(cx).panel.pairing.is_some());
            assert_eq!(panel.read(cx).panel.phones.as_ref().unwrap().len(), 1);
        });
        panel.update(cx, |p, cx| p.revoke("fixture-phone".into(), cx));
        draw(cx);
        service.update(cx, |s, cx| s.set_enabled(false, cx));
        draw(cx);
        assert_eq!(
            *agent.0.lock().unwrap(),
            [
                "enabled None",
                "list",
                "pair act with chat start",
                "revoke fixture-phone",
                "list",
                "enabled Some(false)"
            ]
        );
        assert!(!root.join("phones.json").exists());
        f.shell.update_in(cx, |shell, window, cx| {
            shell.open_phone_panel("agent:mini", window, cx)
        });
        let remote_panel = cx.read(|cx| f.shell.read(cx).phone_panel().unwrap().clone());
        remote_panel.update(cx, |p, cx| {
            p.panel.set_allow_act(true);
            cx.notify();
        });
        draw(cx);
        assert!(cx.debug_bounds("phone-allow-new-chats").is_none());
        service.update(cx, |s, cx| {
            assert!(!s.config.enabled);
            assert!(s.server_is_stopped());
            // A handshake without ownership restores the existing local path.
            s.agent_probed(agent.clone(), Ok(None), cx);
            assert!(s.agent.is_none());
            s.config.enabled = true;
            let generation = s.generation;
            s.finish_start(generation, Ok("127.0.0.1:0".parse().unwrap()), cx);
            assert!(s.server.is_some());
        });
        f.shell.update_in(cx, |shell, window, cx| {
            shell.open_local_phone_panel(window, cx)
        });
        let native_panel = cx.read(|cx| f.shell.read(cx).phone_panel().unwrap().clone());
        native_panel.update(cx, |p, cx| {
            p.panel.set_allow_act(true);
            cx.notify();
        });
        draw(cx);
        assert!(cx.debug_bounds("phone-allow-new-chats").is_none());
    }

    #[gpui::test]
    fn a_prepared_start_cannot_listen_after_access_is_off(cx: &mut gpui::TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        let dir = tempfile::tempdir().unwrap();
        cx.update(|cx| Service::install(dir.path().into(), cx).unwrap());
        let service = cx.read_global::<PhoneAccess, _>(|phone, _| phone.0.clone());
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        service.update(cx, |service, cx| {
            service.generation = 1;
            service.config.enabled = false;
            service.finish_start(0, Ok(address), cx);
            assert!(service.server_is_stopped());
        });
        assert!(std::net::TcpListener::bind(address).is_ok());
    }

    #[gpui::test]
    fn revocation_during_startup_is_seen_by_the_server_registry(cx: &mut gpui::TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        let dir = tempfile::tempdir().unwrap();
        cx.update(|cx| Service::install(dir.path().into(), cx).unwrap());
        let service = cx.read_global::<PhoneAccess, _>(|phone, _| phone.0.clone());
        let startup_registry = PhoneRegistry::load(dir.path()).unwrap();
        let pairing = startup_registry
            .create_pairing(
                "fixture",
                gitterm_core::remote::phone::phones::PhoneScope::Act,
            )
            .unwrap();
        let paired = startup_registry.redeem(&pairing.code).unwrap();
        assert!(startup_registry.authenticate(&paired.token).is_some());

        // The background startup has loaded its registry, but the service has
        // not installed it yet. Revocation loads and persists through the same
        // on-disk registry that finish_start will read.
        cx.update(|cx| service.read(cx).revoke(&paired.phone.id).unwrap());
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        service.update(cx, |service, cx| {
            service.generation = 1;
            service.config.enabled = true;
            service.finish_start(1, Ok(address), cx);
            let phones = service.phones.as_ref().unwrap();
            assert!(phones.authenticate(&paired.token).is_none());
        });
    }

    #[cfg(unix)]
    #[test]
    fn phone_config_atomic_writes_are_private_for_new_and_replaced_files() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CONFIG_FILE);
        let config = Config::default();
        config.save(dir.path()).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        Config {
            enabled: true,
            ..config
        }
        .save(dir.path())
        .unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    }

    #[test]
    fn phone_config_is_opt_in_tailnet_ipv4_only_and_keeps_settings_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let settings = b"{\"unknown_setting\":true}\n";
        std::fs::write(dir.path().join("settings.json"), settings).unwrap();
        let config = Config::load(dir.path()).unwrap();
        assert!(!config.enabled);
        assert_eq!(config.port, 17778);
        let tailnet = IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1));
        assert!(config.address([tailnet]).is_err());
        let config = Config {
            enabled: true,
            ..config
        };
        for address in [
            "127.0.0.1",
            "192.0.2.1",
            "100.63.255.255",
            "100.128.0.1",
            "::1",
            "fd7a:115c:a1e0::1",
        ] {
            assert!(config.address([address.parse().unwrap()]).is_err());
        }
        assert!(config.address([]).is_err());
        assert_eq!(
            config.address([tailnet]).unwrap(),
            SocketAddr::from((Ipv4Addr::new(100, 64, 0, 1), 17778))
        );
        assert!(config.address(["100.127.255.255".parse().unwrap()]).is_ok());
        config.save(dir.path()).unwrap();
        assert!(Config::load(dir.path()).unwrap().enabled);
        assert_eq!(
            std::fs::read(dir.path().join("settings.json")).unwrap(),
            settings
        );
        std::fs::write(dir.path().join(CONFIG_FILE), b"malformed").unwrap();
        assert!(Config::load(dir.path()).is_err());
        assert_eq!(
            std::fs::read(dir.path().join(CONFIG_FILE)).unwrap(),
            b"malformed"
        );
    }
    #[test]
    fn native_history_authority_excludes_cli_agent_and_legacy_remote_workspaces() {
        use gitterm_core::{
            remote::config::WorkspaceLocationConfig,
            workspace_config::{RemoteSessionConfig, WorkspaceConfig},
        };
        let local: WorkspaceConfig = serde_json::from_value(json!({
            "name":"Fixture", "abbrev":"F", "color":"blue", "dir":"/fixture/repo", "tabs":[
                {"dir":"/fixture/repo", "tab_kind":"agent", "agent_config":{"backend":"claude", "model":"fixture"}, "chat_session_id":"native"},
                {"dir":"/fixture/repo", "chat_session_id":"terminal"}
            ]
        })).unwrap();
        let mut agent = local.clone();
        agent.location = Some(WorkspaceLocationConfig::RemoteAgent {
            remote_id: "fixture".into(),
            workspace_id: "fixture".into(),
            root: "/fixture/repo".into(),
        });
        let mut legacy = local.clone();
        legacy.remote_session = Some(RemoteSessionConfig {
            label: "Fixture".into(),
            host_name: "fixture.invalid".into(),
            ssh_target: "fixture.invalid".into(),
            identity_file: String::new(),
            tmux_path: "tmux".into(),
            session_name: "fixture".into(),
            remote_dir: "/fixture/repo".into(),
            shell_command: "sh".into(),
            codex_command: None,
            claude_command: None,
        });
        assert!(native_session_ids(&[agent, legacy]).is_empty());
        assert_eq!(
            native_session_ids(&[local]),
            std::collections::HashSet::from(["native".into()])
        );
    }

    #[test]
    fn terminal_sessions_are_absent_even_when_the_backend_also_has_native_chats() {
        use gitterm_core::chats::{ChatBackend, ChatIndexEntry};
        let entry = |id: &str, backend| ChatIndexEntry {
            id: id.into(),
            backend,
            path: format!("/fixture/{id}.jsonl").into(),
            cwd: "/fixture/repo".into(),
            repo_root: None,
            is_worktree: false,
            branch: None,
            title: id.into(),
            latest: None,
            mtime: std::time::SystemTime::UNIX_EPOCH,
            size: 0,
            dead_cwd: false,
            facts: None,
            root_id: None,
        };
        let host = NativeHost::default();
        host.indexed(
            &[
                entry("native", ChatBackend::Claude),
                entry("claude-cli", ChatBackend::Claude),
                entry("codex-cli", ChatBackend::Codex),
                entry("pi-terminal", ChatBackend::Pi),
            ],
            &std::collections::HashSet::from([
                "native".into(),
                "codex-cli".into(),
                "pi-terminal".into(),
            ]),
        );
        let (running, recent) = host.list_chats().unwrap();
        assert!(running.is_empty());
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0]["session_id"], "native");
        let (commands, _receiver) = mpsc::unbounded_channel();
        host.register(
            "native-runtime",
            Path::new("/fixture/worktree"),
            Some("native".into()),
            "claude".into(),
            commands,
        );
        host.publish(
            "native-runtime",
            Some("initial prompt".into()),
            &[],
            Default::default(),
            &[],
            false,
        );
        let (running, recent) = host.list_chats().unwrap();
        assert_eq!(running[0]["title"], "native");
        assert_eq!(running[0]["repo"], "repo");
        assert_eq!(recent[0]["running_chat_id"], "native-runtime");
        for terminal in ["claude-cli", "codex-cli", "pi-terminal"] {
            assert!(host.history(terminal).unwrap().is_none());
            assert!(host.attach(terminal, None).is_none());
        }
    }

    #[tokio::test]
    async fn fresh_attach_freezes_history_at_its_replay_boundary() {
        let host = NativeHost::default();
        let (commands, _receiver) = mpsc::unbounded_channel();
        host.register(
            "chat",
            Path::new("/fixture/repo"),
            None,
            "claude".into(),
            commands,
        );
        host.publish(
            "chat",
            None,
            &[AgentEvent::Harness(HarnessEvent::TextDelta("first".into()))],
            Default::default(),
            &[HarnessEvent::TextDelta("first".into())],
            false,
        );
        let mut attachment = host.attach("chat", None).unwrap();
        assert_eq!(attachment.opened.head_seq, 1);
        host.publish(
            "chat",
            None,
            &[AgentEvent::Harness(HarnessEvent::TextDelta(
                "firstsecond".into(),
            ))],
            Default::default(),
            &[HarnessEvent::TextDelta("second".into())],
            false,
        );
        assert_eq!(
            attachment.history.as_ref().unwrap()[0]["event"]["data"],
            "first"
        );
        let live = attachment.live.recv().await.unwrap();
        assert_eq!(live.seq, 2);
        assert_eq!(
            serde_json::from_str::<Value>(&live.json).unwrap()["data"],
            "second"
        );
    }

    #[tokio::test]
    async fn two_native_backends_list_state_replay_standing_and_stream() {
        let host = NativeHost::default();
        let (commands, _receiver) = mpsc::unbounded_channel();
        let claude = host.register(
            "native-claude",
            Path::new("/fixture/repo"),
            Some("session-claude".into()),
            "claude".into(),
            commands.clone(),
        );
        let acp = host.register(
            "native-acp",
            Path::new("/fixture/repo"),
            Some("session-acp".into()),
            "acp".into(),
            commands,
        );
        claude.ingest(&HarnessEvent::TurnStarted {
            session_id: None,
            model: None,
        });
        acp.ingest(&HarnessEvent::RuntimeRequest {
            request_id: "permission".into(),
            tool_use_id: "tool".into(),
            kind: RuntimeRequestKind::Permission {
                tool_name: "Bash".into(),
                input: json!({}),
                suggestions: vec![],
                decision_reason: None,
            },
        });
        host.publish(
            "native-acp",
            Some("ACP title".into()),
            &[AgentEvent::user_prompt("fixture history")],
            Default::default(),
            &[],
            false,
        );
        let (rows, _) = host.list_chats().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter()
                .any(|r| r["backend"] == "claude" && r["state"] == "turn_running")
        );
        assert!(rows.iter().any(|r| r["backend"] == "acp"
            && r["state"] == "awaiting_input"
            && r["title"] == "ACP title"));
        assert!(host.attach("terminal", None).is_none());
        assert!(host.history("terminal").unwrap().is_none());
        let mut attached = host.attach("native-acp", Some(0)).unwrap();
        assert_eq!(attached.replay.len(), 1);
        assert_eq!(attached.replay[0].seq, 1);
        acp.ingest(&HarnessEvent::TextDelta("live".into()));
        assert_eq!(attached.live.recv().await.unwrap().seq, 2);
        let standing = host.attach("native-acp", Some(2)).unwrap();
        assert!(standing.replay.is_empty());
        assert_eq!(standing.redelivered.len(), 1);
        assert!(standing.redelivered[0].json.contains("runtime_request"));
        assert_eq!(
            host.history("session-acp").unwrap().unwrap()[0]["text"],
            "fixture history"
        );
        claude.ingest(&HarnessEvent::TurnCompleted {
            status: TurnStatus::Completed,
            usage: json!({}),
            cost_usd: None,
            rate_limit: None,
        });
        assert!(
            host.list_chats()
                .unwrap()
                .0
                .iter()
                .any(|r| r["backend"] == "claude" && r["state"] == "idle")
        );
        host.remove("native-acp");
        assert!(host.attach("native-acp", None).is_none());
    }
}
