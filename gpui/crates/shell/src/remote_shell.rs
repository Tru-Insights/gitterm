//! Shell hookup for remote machines: the in-app folder picker,
//! the connection form, legacy remote-session Refresh, "Show {machine}
//! chats", each configured agent's connection state and the phone panel's
//! controls. Live saves through core; Preview stays read-only.

use std::{
    cell::RefCell,
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

use gitterm_core::{
    folder_picker as rules,
    preview::service::{ServiceContext, classify_phone_request, preview_notice},
    remote::{
        config::{RemoteAgentConfig, WorkspaceLocationConfig},
        phone_panel::{PhoneCall, PhoneRequest},
        ssh_sessions::{
            RemoteHostConfig, RemoteSessionEntry, claude_session_name, codex_session_name,
            session_status,
        },
    },
};
use gpui::{
    AppContext as _, Context, Entity, Focusable as _, InteractiveElement as _, ParentElement as _,
    Styled as _, Subscription, Window, div, px, rgb,
};
use gpui_component::{
    Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
};

use crate::{
    Shell,
    connect_form::{ConnectForm, ConnectFormOutcome},
    folder_picker::{FolderPicker, FolderPickerOutcome, Machine, PickerFacts},
    phone::{PhonePanel, PhonePanelOutcome},
    remote_client::RemoteClient,
    theme::Palette,
    workspace_bar::{self, News},
    workspace_sheet::FolderPickerPurpose,
};

/// Iced's `PHONE_CAPABILITY` (src/agentd/server.rs): the agent serves the
/// phone web app, so its machine menu offers "Pair a phone…".
const PHONE_CAPABILITY: &str = "phone";

fn saved_remote_terminal_source(
    saved: &gitterm_core::workspace_config::WorkspaceConfig,
    connection: (&RemoteAgentConfig, Arc<dyn RemoteClient>),
    workspace: &str,
    uid: &str,
    startup: Option<&str>,
    conversation: Option<&str>,
    cwd: &str,
) -> Result<gitterm_terminal::AgentTerminal, String> {
    use gitterm_core::chats::{ChatBackend, ChatBackendResume};
    use gitterm_core::remote::launch::{self, SessionKind};
    use gitterm_terminal::AgentTerminalSource;

    let (remote, client) = connection;
    let startup = startup.ok_or("Saved remote terminal has no attach identity")?;
    // Iced saved attach requests as shell strings. Interpret the old DTO
    // only as an identifier and use the configured host's current token.
    if let Ok(words) = shell_words::split(startup)
        && let [
            binary,
            attach,
            endpoint_flag,
            endpoint,
            token_flag,
            _,
            session_flag,
            session_id,
        ] = words.as_slice()
        && Path::new(binary).file_name().and_then(|name| name.to_str()) == Some("gitterm-v6-agent")
        && attach == "attach"
        && endpoint_flag == "--endpoint"
        && token_flag == "--token-ref"
        && session_flag == "--session"
    {
        if endpoint != &remote.endpoint || session_id.is_empty() {
            return Err("Saved terminal does not match the configured agent".into());
        }
        return Ok(crate::terminal_setup::remote_pty(
            AgentTerminalSource::Attach {
                session_id: session_id.clone(),
                stop_on_close: session_id
                    .strip_prefix("sess-")
                    .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok()),
            },
            remote.clone(),
            client,
        ));
    }

    let direct = crate::task_host::prepare_saved_codex(startup, conversation, true)?;
    let direct = match (direct, conversation, remote.session_commands.get("codex")) {
        (None, Some(id), Some(base)) if ChatBackend::Codex.resume_command(base, id)? == startup => {
            Some((startup.to_owned(), id.to_owned()))
        }
        (direct, _, _) => direct,
    };
    if let Some((command, conversation)) = direct {
        let launch = launch::AgentSessionLaunch {
            kind: "codex".into(),
            cwd: cwd.into(),
            command: vec!["/bin/sh".into(), "-lc".into(), command],
            env: Vec::new(),
            cols: 0,
            rows: 0,
            adopt_codex_session_id: Some(conversation),
            local_browser: false,
            ensure_workspace_docs: false,
            preparation: None,
        };
        return Ok(crate::terminal_setup::remote_pty(
            AgentTerminalSource::Start {
                workspace: workspace.into(),
                catalog_workspace: saved.extra.contains_key("agent_workspace_uid"),
                launch: Box::new(launch),
                terminal_uid: uid.into(),
                reattach: true,
            },
            remote.clone(),
            client,
        ));
    }

    if let Some(legacy) = &saved.remote_session {
        let legacy = launch::RemoteSessionDefinition::from(legacy);
        if launch::remote_agent_for_session(std::slice::from_ref(remote), &legacy).is_none() {
            return Err("Saved legacy terminal belongs to a different host".into());
        }
        for kind in [SessionKind::Shell, SessionKind::Claude, SessionKind::Codex] {
            let Some((name, command, title)) = launch::session_command(&legacy, kind) else {
                continue;
            };
            if launch::remote_attach_command(&legacy, &name, &command) != startup {
                continue;
            }
            let adoption = crate::task_host::prepare_saved_codex(&command, conversation, true)?;
            let (runtime, adopt_codex_session_id) = match adoption.as_ref() {
                Some((resume, id)) if !id.is_empty() => (resume.clone(), Some(id.clone())),
                _ if matches!(kind, SessionKind::Codex) || adoption.is_some() => match conversation
                {
                    Some(id) => (
                        ChatBackend::Codex.resume_command(&command, id)?,
                        Some(id.into()),
                    ),
                    None => (
                        launch::tmux_session_script(&legacy, &name, &command),
                        Some(String::new()),
                    ),
                },
                _ => {
                    let command = gitterm_core::harness::claude::configure_terminal_chrome(
                        &command,
                        saved.claude_in_chrome,
                    );
                    (launch::tmux_session_script(&legacy, &name, &command), None)
                }
            };
            let launch = launch::AgentSessionLaunch {
                kind: title.to_ascii_lowercase(),
                cwd: legacy.remote_dir.clone(),
                command: vec!["/bin/sh".into(), "-lc".into(), runtime],
                env: Vec::new(),
                cols: 0,
                rows: 0,
                adopt_codex_session_id,
                local_browser: false,
                ensure_workspace_docs: false,
                preparation: None,
            };
            return Ok(crate::terminal_setup::remote_pty(
                AgentTerminalSource::Start {
                    workspace: workspace.into(),
                    catalog_workspace: saved.extra.contains_key("agent_workspace_uid"),
                    launch: Box::new(launch),
                    terminal_uid: uid.into(),
                    reattach: true,
                },
                remote.clone(),
                client,
            ));
        }
    }
    Err("Saved remote terminal does not identify a session on the configured agent".into())
}

#[cfg(test)]
#[test]
fn saved_terminal_uses_only_the_configured_agent() {
    use gitterm_core::remote::config::RemoteAgentAuthConfig;
    use gitterm_terminal::AgentTerminalSource;
    let saved = serde_json::from_value(serde_json::json!({
        "name":"Fixture","abbrev":"FX","dir":"/srv/fixture","color":"blue","tabs":[]
    }))
    .unwrap();
    let remote = RemoteAgentConfig {
        id: "fixture".into(),
        name: "Fixture agent".into(),
        endpoint: "http://fixture.invalid:7777".into(),
        auth: RemoteAgentAuthConfig::Token {
            token_ref: "env:FIXTURE_CURRENT_TOKEN".into(),
        },
        shell_command: None,
        session_commands: Default::default(),
    };
    let command = "'/old bundle/gitterm-v6-agent' attach --endpoint 'http://fixture.invalid:7777' --token-ref 'env:FIXTURE_OLD_TOKEN' --session 'fixture session'";
    let attached = saved_remote_terminal_source(
        &saved,
        (
            &remote,
            Arc::new(crate::remote_client::AgentClient::default()),
        ),
        "fixture",
        "uid",
        Some(command),
        None,
        &saved.dir,
    )
    .unwrap();
    assert!(
        matches!(attached.source, AgentTerminalSource::Attach { session_id, stop_on_close: false } if session_id == "fixture session")
    );
    let backend = (attached.backend)().unwrap();
    assert_eq!(backend.config().token_ref, "env:FIXTURE_CURRENT_TOKEN");
    let mismatched = command.replace("fixture.invalid", "elsewhere.invalid");
    assert!(
        saved_remote_terminal_source(
            &saved,
            (
                &remote,
                Arc::new(crate::remote_client::AgentClient::default())
            ),
            "fixture",
            "uid",
            Some(&mismatched),
            None,
            &saved.dir
        )
        .is_err()
    );
    assert!(
        saved_remote_terminal_source(
            &saved,
            (
                &remote,
                Arc::new(crate::remote_client::AgentClient::default())
            ),
            "fixture",
            "uid",
            Some("exec ssh fixture.invalid"),
            None,
            &saved.dir,
        )
        .is_err()
    );
}

#[cfg(test)]
#[test]
fn saved_legacy_shell_attaches_its_named_tmux_session_on_the_agent() {
    use gitterm_core::remote::config::RemoteAgentAuthConfig;
    use gitterm_core::remote::launch::{self, SessionKind};
    use gitterm_terminal::AgentTerminalSource;
    let saved: gitterm_core::workspace_config::WorkspaceConfig =
        serde_json::from_value(serde_json::json!({
            "name":"Fixture","abbrev":"FX","dir":"/srv/fixture","color":"blue","tabs":[],
            "remote_session":{
                "label":"Fixture","host_name":"fixture","ssh_target":"legacy@fixture.invalid",
                "identity_file":"/fixture-key","tmux_path":"/opt/tools/tmux",
                "session_name":"fixture-shell","remote_dir":"/srv/fixture",
                "shell_command":"/bin/sh -il"
            }
        }))
        .unwrap();
    let remote = RemoteAgentConfig {
        id: "fixture".into(),
        name: "Fixture agent".into(),
        endpoint: "http://fixture.invalid:7777".into(),
        auth: RemoteAgentAuthConfig::Token {
            token_ref: "env:FIXTURE_CURRENT_TOKEN".into(),
        },
        shell_command: None,
        session_commands: Default::default(),
    };
    let legacy = launch::RemoteSessionDefinition::from(saved.remote_session.as_ref().unwrap());
    let (name, command, _) = launch::session_command(&legacy, SessionKind::Shell).unwrap();
    let startup = launch::remote_attach_command(&legacy, &name, &command);
    let terminal = saved_remote_terminal_source(
        &saved,
        (
            &remote,
            Arc::new(crate::remote_client::AgentClient::default()),
        ),
        "fixture",
        "uid",
        Some(&startup),
        None,
        &saved.dir,
    )
    .unwrap();
    let AgentTerminalSource::Start { launch, .. } = terminal.source else {
        panic!("expected an agent PTY for the saved legacy session");
    };
    assert_eq!(&launch.command[..2], &["/bin/sh", "-lc"]);
    assert_eq!(launch.cwd, "/srv/fixture");
    let script = &launch.command[2];
    assert!(script.starts_with("SESSION='fixture-shell'"), "{script}");
    assert!(script.contains("exec '/opt/tools/tmux' attach -t"));
    assert!(!script.contains("legacy@fixture.invalid"));
}

/// A configured agent's connection, as Iced's `RemoteAgentConnectionStatus`
/// shows it on the bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Connection {
    Connecting,
    Connected { capabilities: Vec<String> },
    Unreachable,
    UpdateAgent,
}

pub(crate) const UPDATE_LOCAL_AGENT: &str = "Update agent on this Mac";

pub(crate) async fn watch_hosts(
    session: gitterm_core::remote::stage4_client::Stage4Session,
    updates: tokio::sync::mpsc::Sender<Option<gitterm_core::remote::protocol::v6::HostsWatchEvent>>,
) {
    let mut delay = std::time::Duration::from_secs(1);
    loop {
        let opened = tokio::select! {
            () = updates.closed() => return,
            opened = session.watch_hosts(None) => opened,
        };
        match opened {
            Ok(mut stream) => loop {
                let event = tokio::select! {
                    () = updates.closed() => return,
                    event = stream.message() => event,
                };
                let event = match event {
                    Ok(Some(event)) => event,
                    Err(error)
                        if error.code() == gitterm_core::remote::repo::Code::Unauthenticated =>
                    {
                        let _ = updates.send(None).await;
                        return;
                    }
                    _ => break,
                };
                delay = std::time::Duration::from_secs(1);
                if updates.send(Some(event)).await.is_err() {
                    return;
                }
            },
            Err(error) if error.is_revoked() => {
                let _ = updates.send(None).await;
                return;
            }
            Err(_) => {}
        }
        if updates.send(None).await.is_err() {
            return;
        }
        tokio::select! {
            () = updates.closed() => return,
            () = tokio::time::sleep(delay) => {}
        }
        delay = (delay * 2).min(std::time::Duration::from_secs(30));
    }
}

/// Iced's machine-wide legacy remote-session facts.
#[derive(Default)]
pub(crate) struct RemoteSessions {
    pub loading: bool,
    pub sessions: Vec<RemoteSessionEntry>,
    pub error: Option<String>,
}

pub(crate) struct RemoteState {
    pub client: Arc<dyn RemoteClient>,
    pub running_chats: crate::remote_client::RunningChats,
    pub homes: Rc<RefCell<HashMap<Machine, String>>>,
    pub last_dirs: Rc<RefCell<HashMap<Machine, String>>>,
    pub picker: Option<(Entity<FolderPicker>, Subscription)>,
    picker_recents: HashMap<Machine, Vec<PathBuf>>,
    pub(crate) picker_find: Option<gpui::Task<()>>,
    /// Focus to return to when the picker closes.
    pub picker_return_focus: Option<gpui::FocusHandle>,
    pub connect: Option<(Entity<ConnectForm>, Subscription)>,
    pub phone: Option<(Entity<PhonePanel>, Subscription)>,
    /// Closed forms keep their completion subscriptions until their write ends.
    pending_connect: Vec<(Entity<ConnectForm>, Subscription)>,
    #[cfg(test)]
    connection_generations: HashMap<String, u64>,
    host_health: Option<gpui::Task<()>>,
    host_health_device: Option<String>,
    pub sessions: RemoteSessions,
    pub mirrors: crate::remote_workspaces::State,
    pub remotes: Vec<RemoteAgentConfig>,
    /// Connecting/connected agents suppress automatic retries, as in Iced.
    pub connections: HashMap<String, Connection>,
}

impl Default for RemoteState {
    fn default() -> Self {
        Self {
            #[cfg(not(test))]
            client: Arc::new(crate::remote_client::AgentClient::default()),
            #[cfg(test)]
            client: Arc::new(crate::remote_client::Offline),
            running_chats: Default::default(),
            homes: Default::default(),
            last_dirs: Default::default(),
            picker: None,
            picker_recents: HashMap::new(),
            picker_find: None,
            picker_return_focus: None,
            connect: None,
            phone: None,
            pending_connect: Vec::new(),
            #[cfg(test)]
            connection_generations: HashMap::new(),
            host_health: None,
            host_health_device: None,
            sessions: RemoteSessions::default(),
            mirrors: Default::default(),
            remotes: vec![],
            connections: HashMap::new(),
        }
    }
}

#[cfg(test)]
impl RemoteState {
    fn begin_connection(&mut self, id: &str) -> u64 {
        let generation = self
            .connection_generations
            .entry(id.to_owned())
            .or_default();
        *generation += 1;
        self.connections
            .insert(id.to_owned(), Connection::Connecting);
        *generation
    }

    fn finish_connection(&mut self, id: &str, generation: u64, connection: Connection) -> bool {
        if self.connection_generations.get(id) != Some(&generation) {
            return false;
        }
        self.connections.insert(id.to_owned(), connection);
        true
    }
}

struct RemoteTabSave {
    binding: Option<crate::workspace_config::SavedWorkspaceTarget>,
    key: gitterm_core::park::Key,
    location: Option<WorkspaceLocationConfig>,
    tabs: Vec<gitterm_core::workspace_config::WorkspaceTabConfig>,
    active_tab: Option<usize>,
}

fn remote_workspace_index(
    file: &gitterm_core::workspace_config::WorkspacesFile,
    key: &gitterm_core::park::Key,
    location: &Option<WorkspaceLocationConfig>,
) -> Result<usize, String> {
    let indices: Vec<_> = file
        .workspaces
        .iter()
        .enumerate()
        .filter(|(_, w)| key.matches(w) && w.location == *location)
        .map(|(i, _)| i)
        .collect();
    if indices.is_empty() && file.workspaces.iter().any(|w| key.matches(w)) {
        return Err("Remote workspace changed before saving its terminals".into());
    }
    if indices.len() > 1 {
        return Err("Workspace identity is ambiguous".into());
    }
    if indices.is_empty() {
        return Err(format!("Remote workspace {} is missing", key.name));
    }
    let index = indices[0];
    Ok(index)
}

fn validate_remote_launch(
    store: &gitterm_core::desktop_store::DesktopStore,
    key: &gitterm_core::park::Key,
    location: &Option<WorkspaceLocationConfig>,
) -> Result<(), String> {
    use gitterm_core::desktop_store::LoadState;
    match store.snapshot().wait()?.workspaces.loaded {
        LoadState::Valid(file) => remote_workspace_index(&file, key, location).map(|_| ()),
        LoadState::Missing => Err(format!("Remote workspace {} is missing", key.name)),
        LoadState::Refused(error) => Err(error),
    }
}

fn save_remote_tabs(
    store: &gitterm_core::desktop_store::DesktopStore,
    save: RemoteTabSave,
) -> Result<crate::workspace_config::LiveWorkspaceSaved, String> {
    crate::workspace_config::LiveWorkspaceSaved::wait(store.transact_workspaces_with(
        move |file| {
            let index = if let Some(binding) = &save.binding {
                binding.index(file)?
            } else {
                remote_workspace_index(file, &save.key, &save.location)?
            };
            let workspace = &mut file.workspaces[index];
            workspace.tabs = save.tabs;
            workspace.active_tab = save.active_tab;
            Ok(index)
        },
        crate::workspace_config::LiveWorkspaceSaved::from_document,
    ))
}

impl Shell {
    #[cfg(test)]
    pub(crate) fn set_remote_client(&mut self, client: Arc<dyn RemoteClient>) {
        self.remote.client = client;
    }

    #[cfg(test)]
    pub(crate) fn set_local_home(&mut self, home: &Path) {
        self.remote
            .homes
            .borrow_mut()
            .insert(None, home.to_string_lossy().into_owned());
    }

    pub(crate) fn folder_picker(&self) -> Option<&Entity<FolderPicker>> {
        self.remote.picker.as_ref().map(|(picker, _)| picker)
    }

    pub(crate) fn connect_form(&self) -> Option<&Entity<ConnectForm>> {
        self.remote.connect.as_ref().map(|(form, _)| form)
    }

    pub(crate) fn phone_panel(&self) -> Option<&Entity<PhonePanel>> {
        self.remote.phone.as_ref().map(|(panel, _)| panel)
    }

    /// Iced's configured remotes as last read.
    pub(crate) fn configured_remotes(&self) -> &[RemoteAgentConfig] {
        &self.remote.remotes
    }

    pub(crate) fn reload_remotes(&mut self, cx: &mut Context<Self>) -> Vec<RemoteAgentConfig> {
        let remotes = crate::remote_client::read_remotes(cx, self.owner.read(cx).iced_catalog());
        if remotes != self.remote.remotes {
            self.remote
                .connections
                .retain(|id, _| remotes.iter().any(|remote| &remote.id == id));
            self.owner.update(cx, |owner, _| {
                owner.remote_content.retain(|id, content| {
                    let configured = remotes.iter().any(|remote| &remote.id == id);
                    if !configured {
                        content.disconnect();
                    }
                    configured
                });
            });
            self.remote.remotes = remotes;
            self.sync_mirror_workers(cx);
            cx.notify();
        }
        self.remote.remotes.clone()
    }

    /// The machine of the active workspace (None = this Mac).
    pub(crate) fn active_machine(&self, cx: &Context<Self>) -> Machine {
        let id = self.active_workspace(cx)?;
        match self.owner.read(cx).iced_workspace(id)?.location.as_ref()? {
            WorkspaceLocationConfig::RemoteAgent { remote_id, .. } => Some(remote_id.clone()),
            WorkspaceLocationConfig::Local { .. } => None,
        }
    }

    /// The picker's Recent folders on each machine: its chat index's repo
    /// roots, newest first, then the open workspaces on it.
    fn picker_recents(
        &self,
        remotes: &[RemoteAgentConfig],
        cx: &Context<Self>,
    ) -> HashMap<Machine, Vec<PathBuf>> {
        let owner = self.owner.read(cx);
        let saved = owner
            .iced_catalog()
            .map(|c| c.workspaces())
            .unwrap_or_default();
        std::iter::once(None)
            .chain(remotes.iter().map(|r| Some(r.id.clone())))
            .map(|machine| {
                let open: Vec<PathBuf> = saved
                    .iter()
                    .filter_map(|w| match (&w.location, &machine) {
                        (
                            Some(WorkspaceLocationConfig::RemoteAgent {
                                remote_id, root, ..
                            }),
                            Some(id),
                        ) if remote_id == id => Some(PathBuf::from(root)),
                        (Some(WorkspaceLocationConfig::RemoteAgent { .. }), _) => None,
                        (_, None) if !w.is_legacy_remote() => Some(PathBuf::from(&w.dir)),
                        _ => None,
                    })
                    .collect();
                let mut recents = self
                    .remote
                    .picker_recents
                    .get(&machine)
                    .cloned()
                    .unwrap_or_default();
                for dir in open {
                    if recents.len() >= crate::folder_picker::MAX_RECENT_FOLDERS {
                        break;
                    }
                    if !recents.contains(&dir) {
                        recents.push(dir);
                    }
                }
                (machine, recents)
            })
            .collect()
    }

    /// Open the in-app picker on `remote_id`'s machine (None = this Mac).
    pub(crate) fn open_folder_picker(
        &mut self,
        purpose: FolderPickerPurpose,
        remote_id: Machine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.bar_menu = None;
        // Tests set a fixture home; they never list the user's real one.
        #[cfg(not(test))]
        if !self.remote.homes.borrow().contains_key(&None)
            && let Some(home) = dirs::home_dir()
        {
            self.remote
                .homes
                .borrow_mut()
                .insert(None, home.to_string_lossy().into_owned());
        }
        let local_home = self.remote.homes.borrow().get(&None).cloned();
        let start_hint = match (purpose, local_home) {
            (FolderPickerPurpose::NewWork, Some(home)) => self
                .new_work_sheet
                .as_ref()
                .and_then(|sheet| {
                    rules::repos_common_parent_below_home(
                        &sheet.read(cx).draft().recent,
                        Path::new(&home),
                    )
                })
                .map(|dir| dir.to_string_lossy().into_owned()),
            _ => None,
        };
        let remotes = self.reload_remotes(cx);
        let facts = PickerFacts {
            recents: self.picker_recents(&remotes, cx),
            remotes,
            client: self.remote.client.clone(),
            homes: self.remote.homes.clone(),
            last_dirs: self.remote.last_dirs.clone(),
            start_hint,
        };
        if let Some(id) = remote_id.as_deref() {
            self.ensure_remote_connection(id, false, cx);
        }
        let picker = cx.new(|cx| FolderPicker::new_managed(purpose, remote_id, facts, window, cx));
        let subscription = cx.subscribe_in(
            &picker,
            window,
            |shell, _, outcome: &FolderPickerOutcome, window, cx| {
                shell.folder_picker_outcome(outcome, window, cx)
            },
        );
        // Opened from a menu, the focused element is the closing popover:
        // focus returns to the shell (a sheet beneath refocuses itself).
        self.remote.picker_return_focus = self.new_work_sheet.is_none().then(|| self.focus.clone());
        self.remote.picker = Some((picker, subscription));
        self.cover_sheet(true, window, cx);
        self.watch_picker_recents(window, cx);
        cx.notify();
    }

    pub(crate) fn watch_picker_recents(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use crate::find_sidebar::agent;
        self.remote.picker_find = None;
        let Some(picker) = self.folder_picker().cloned() else {
            return;
        };
        let machine = picker.read(cx).machine().clone();
        let Some(executor) = self.owner.read(cx).repo_executor() else {
            return;
        };
        let backend = match self.find_backend(cx, &machine) {
            Ok(backend) => backend,
            Err(error) => {
                let recents = self.picker_recents(self.configured_remotes(), cx);
                picker.update(cx, |picker, cx| {
                    picker.set_recents(recents, Some(error), cx)
                });
                return;
            }
        };
        let watcher = backend.clone();
        let (watch, mut updates) = agent::stream(executor.handle(), move || {
            agent::watch(watcher.clone(), agent::host_scope())
        });
        self.remote.picker_find = Some(cx.spawn_in(window, async move |shell, cx| {
            let _watch = watch;
            while let Some(update) = updates.recv().await {
                let result = if let Err(error) = update {
                    Err(error)
                } else {
                    let backend = backend.clone();
                    let mut job = agent::Job(executor.spawn(async move {
                        agent::recent_folders(
                            &backend,
                            crate::folder_picker::MAX_RECENT_FOLDERS,
                            std::future::ready,
                        )
                        .await
                    }));
                    match (&mut job.0).await {
                        Ok(result) => {
                            result.map_err(|error| gitterm_core::remote::repo::message(*error))
                        }
                        Err(_) => break,
                    }
                };
                if shell
                    .update_in(cx, |shell, _, cx| {
                        let error = match result {
                            Ok(folders) => {
                                shell.remote.picker_recents.insert(machine.clone(), folders);
                                None
                            }
                            Err(error) => Some(format!("Recent folders are stale · {error}")),
                        };
                        let recents = shell.picker_recents(shell.configured_remotes(), cx);
                        picker.update(cx, |picker, cx| picker.set_recents(recents, error, cx));
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
    }

    /// Drop the picker and give focus back to where it was opened from.
    pub(crate) fn drop_folder_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.remote.picker = None;
        self.remote.picker_find = None;
        if let Some(focus) = self.remote.picker_return_focus.take() {
            focus.focus(window, cx);
        }
    }

    fn close_folder_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.remote.picker.is_some() {
            self.drop_folder_picker(window, cx);
            self.cover_sheet(self.new_work_sheet.is_some(), window, cx);
            if let Some(sheet) = &self.new_work_sheet {
                sheet.update(cx, |sheet, cx| {
                    sheet.folder_picker_finished(None, window, cx)
                });
            }
        }
        cx.notify();
    }

    fn folder_picker_outcome(
        &mut self,
        outcome: &FolderPickerOutcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match outcome {
            FolderPickerOutcome::MachineSelected(machine) => {
                if let Some(id) = machine {
                    self.ensure_remote_connection(id, false, cx);
                }
                self.watch_picker_recents(window, cx);
            }
            FolderPickerOutcome::Cancel => self.close_folder_picker(window, cx),
            FolderPickerOutcome::ConnectMachine => self.open_connect_form(window, cx),
            FolderPickerOutcome::NativeDialog { purpose } => {
                // The sheet beneath stays in its picking state for the OS picker.
                self.drop_folder_picker(window, cx);
                self.pick_folder(
                    crate::folder_picker::native_dialog_title(*purpose),
                    *purpose,
                    window,
                    cx,
                );
            }
            FolderPickerOutcome::Confirm {
                purpose,
                remote_id,
                dir,
            } => {
                self.remote
                    .last_dirs
                    .borrow_mut()
                    .insert(remote_id.clone(), dir.clone());
                if let Some(remote_id) = remote_id {
                    self.close_folder_picker(window, cx);
                    self.use_remote_folder(*purpose, remote_id, dir, window, cx);
                    return;
                }
                // Today's behaviour for a folder on this Mac.
                self.drop_folder_picker(window, cx);
                let sheet = self.new_work_sheet.clone();
                self.finish_local_folder_pick(
                    Ok(Some(PathBuf::from(dir))),
                    sheet,
                    *purpose,
                    window,
                    cx,
                );
            }
        }
    }

    fn use_remote_folder(
        &mut self,
        purpose: FolderPickerPurpose,
        remote_id: &str,
        dir: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !crate::chat::policy::is_live(cx) {
            self.chrome_unavailable("Use this folder", cx);
            return;
        }
        // Iced only accepts remote folders for these two purposes.
        if !matches!(
            purpose,
            FolderPickerPurpose::NewWorkspace | FolderPickerPurpose::OpenFolder
        ) {
            self.owner.update(cx, |owner, cx| {
                owner.error = Some("Repos join from this Mac".into());
                cx.notify();
            });
            return;
        }
        if self.owner.read(cx).workspace_save_pending {
            return;
        }
        let remotes = self.reload_remotes(cx);
        let remote = remotes.iter().find(|r| r.id == remote_id).cloned();
        let store = cx
            .try_global::<crate::workspace_config::LiveWorkspaces>()
            .map(|s| s.0.clone());
        let (Some(remote), Some(store)) = (remote, store) else {
            self.owner.update(cx, |owner, cx| {
                owner.error =
                    Some("Use this folder: remote or Live workspace store unavailable".into());
                cx.notify();
            });
            return;
        };
        let active = self.active_saved_workspace_target(cx);
        let running: Vec<_> = self
            .workspaces
            .iter()
            .filter(|w| w.parked.as_ref().is_some_and(|p| p.running))
            .filter_map(|w| self.owner.read(cx).iced_workspace(w.workspace.id))
            .map(gitterm_core::workspace_config::WorkspaceTarget::of)
            .collect();
        let dir = dir.to_string();
        self.owner
            .update(cx, |owner, _| owner.begin_workspace_save());
        let client = self.remote.client.clone();
        cx.spawn_in(window, async move |shell, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let host = if store.uses_agent_catalog() {
                        let root = Path::new(&dir);
                        let uid = if purpose == FolderPickerPurpose::NewWorkspace {
                            client.open_host_folder(&remote, root)?
                        } else {
                            client
                                .resolve_workspace_checkout(&remote, root)
                                .map_err(|error| {
                                    format!(
                                        "{} needs a workspace on {} ({error})",
                                        root.display(),
                                        remote.name
                                    )
                                })?
                        };
                        client.admit_workspace_checkout(&remote, &uid, root)?;
                        let catalog = client.list_workspaces(&remote)?;
                        let mut rows = catalog
                            .into_iter()
                            .filter(|row| row.workspace_uid.as_ref() == Some(&uid));
                        let host = rows.next().ok_or("The host workspace is unavailable")?;
                        if rows.next().is_some() {
                            return Err("Host workspace UID is ambiguous".into());
                        }
                        let tabs = client
                            .workspace_tabs(&remote, vec![uid])?
                            .into_iter()
                            .next()
                            .ok_or("The host workspace tabs are unavailable")?;
                        Some((host, tabs))
                    } else {
                        None
                    };
                    let receipt = store.transact_workspaces_with(
                        move |file| {
                            if let Some((host, tabs)) = host {
                                return crate::remote_workspaces::open_host_folder(
                                    file, &remote, &host, &dir, tabs,
                                );
                            }
                            file.remote_agents = remotes;
                            let active = active
                                .and_then(|target| target.index(file).ok())
                                .unwrap_or(usize::MAX);
                            file.open_remote_folder(
                                &remote.id,
                                &remote.name,
                                &dir,
                                purpose == FolderPickerPurpose::NewWorkspace,
                                active,
                                &running,
                            )?;
                            file.workspaces
                                .iter()
                                .enumerate()
                                .filter(|(_, workspace)| workspace.active)
                                .nth(file.active_workspace)
                                .map(|(index, _)| index)
                                .ok_or_else(|| "Could not find the opened remote workspace".into())
                        },
                        crate::workspace_config::LiveWorkspaceSaved::from_document,
                    );
                    crate::workspace_config::LiveWorkspaceSaved::wait(receipt)
                })
                .await;
            _ = shell.update_in(cx, |shell, window, cx| {
                shell
                    .owner
                    .update(cx, |owner, cx| owner.finish_workspace_save(cx));
                let result = result.map_err(anyhow::Error::msg).and_then(|saved| {
                    let id = shell
                        .owner
                        .update(cx, |owner, cx| owner.publish_workspace(saved, false, cx))
                        .ok_or_else(|| anyhow::anyhow!("Remote workspace unavailable"))?;
                    shell.mount_workspace(id, window, cx)?;
                    shell.mount_remote_folder_browser(id, window, cx)?;
                    if let Some(state) = shell.workspaces.iter_mut().find(|w| w.workspace.id == id)
                    {
                        state.parked = None;
                    }
                    shell.owner.update(cx, |owner, _| {
                        owner.stopped_workspaces.remove(&id);
                    });
                    shell.select_workspace_id(id, window, cx);
                    if let Some(session) = shell.workspace(id).active_session {
                        shell.select_session_id(session, window, cx);
                    }
                    shell.sync_git_visibility(false, cx);
                    Ok(())
                });
                if let Err(error) = result {
                    shell.owner.update(cx, |owner, cx| {
                        owner.error = Some(format!("Use this folder: {error:#}"));
                        cx.notify();
                    });
                }
            });
        })
        .detach();
    }

    pub(crate) fn mount_remote_folder_browser(
        &mut self,
        workspace: crate::WorkspaceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let id = self
            .data
            .active_session(workspace, cx)
            .ok_or_else(|| anyhow::anyhow!("Remote browser identity unavailable"))?;
        self.mount_remote_saved_session(workspace, id, window, cx)?;
        self.workspace_mut(workspace).active_session = Some(id);
        Ok(())
    }

    pub(crate) fn mount_remote_saved_session(
        &mut self,
        workspace: crate::WorkspaceId,
        id: crate::SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let pane_id = crate::session_pane_id(id);
        if self.workspace(workspace).panes.contains_key(&pane_id) {
            return Ok(());
        }
        let session = self
            .data
            .sessions(workspace, cx)
            .into_iter()
            .find(|s| s.id == id)
            .ok_or_else(|| anyhow::anyhow!("Remote browser tab unavailable"))?;
        {
            let text = self
                .data
                .imported_session(workspace, id, cx)
                .ok_or_else(|| anyhow::anyhow!("Remote browser metadata unavailable"))?;
            let pane = cx.new(|cx| {
                crate::pane::Pane::new(
                    pane_id.clone(),
                    session.title.clone(),
                    crate::pane::PaneKind::IcedSession(text),
                    workspace,
                    self.data.clone(),
                    window,
                    cx,
                )
                .with_runtime_session(id)
            });
            self._subscriptions
                .push(crate::sessions::subscribe(&pane, window, cx));
            self.registry
                .borrow_mut()
                .insert(pane_id.clone(), pane.downgrade());
            let state = self
                .workspaces
                .iter_mut()
                .find(|w| w.workspace.id == workspace)
                .expect("mounted workspace");
            state.panes.insert(pane_id, pane.clone());
            state.sessions.push(session);
            state.dock.update(cx, |dock, cx| {
                dock.add_panel_view(
                    crate::panel_handle(pane),
                    gpui_component::dock::DockPlacement::Center,
                    None,
                    window,
                    cx,
                )
            });
        }
        Ok(())
    }

    pub(crate) fn open_connect_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.bar_menu = None;
        self.retain_pending_connect(cx);
        let live = cx
            .try_global::<crate::stage4_live::Stage4Live>()
            .filter(|live| live.has_connection_service())
            .cloned();
        let form = cx.new(|cx| {
            let mut form = ConnectForm::new(window, cx);
            if let Some(root) = live {
                form.enable_live(root);
            }
            form
        });
        let subscription = cx.subscribe_in(
            &form,
            window,
            |shell, form, outcome: &ConnectFormOutcome, window, cx| match outcome {
                ConnectFormOutcome::Saved { agent, attempt } => {
                    let remotes = shell.reload_remotes(cx);
                    if let Some(picker) = shell.folder_picker().cloned() {
                        picker.update(cx, |picker, cx| picker.set_remotes(remotes, cx));
                    }
                    shell.connect_saved_remote(agent.clone(), *attempt, form.clone(), cx);
                    shell
                        .remote
                        .pending_connect
                        .retain(|(pending, _)| pending != form);
                }
                ConnectFormOutcome::SaveFailed(error) => {
                    if shell.connect_form() != Some(form) {
                        shell.owner.update(cx, |owner, cx| {
                            owner.error = Some(format!("Save remote connection: {error}"));
                            cx.notify();
                        });
                    }
                    shell
                        .remote
                        .pending_connect
                        .retain(|(pending, _)| pending != form);
                    cx.notify();
                }
                ConnectFormOutcome::Close => {
                    if shell.connect_form() != Some(form) {
                        return;
                    }
                    shell.retain_pending_connect(cx);
                    // The picker beneath keeps its focus target.
                    if let Some(picker) = shell.folder_picker().cloned() {
                        let remotes = shell.reload_remotes(cx);
                        picker.update(cx, |picker, cx| picker.set_remotes(remotes, cx));
                        picker.focus_handle(cx).focus(window, cx);
                    } else {
                        shell.cover_sheet(shell.new_work_sheet.is_some(), window, cx);
                    }
                    cx.notify();
                }
            },
        );
        self.remote.connect = Some((form, subscription));
        self.cover_sheet(true, window, cx);
        cx.notify();
    }

    fn retain_pending_connect(&mut self, cx: &gpui::App) {
        if let Some((form, subscription)) = self.remote.connect.take()
            && form.read(cx).is_saving()
        {
            self.remote.pending_connect.push((form, subscription));
        }
    }

    /// A form retry forces a fresh handshake. Match the complete saved identity
    /// before consuming its answer or closing the form (including disk edits).
    fn connect_saved_remote(
        &mut self,
        remote: RemoteAgentConfig,
        attempt: u64,
        form: Entity<ConnectForm>,
        cx: &mut Context<Self>,
    ) {
        let live = cx.global::<crate::stage4_live::Stage4Live>().clone();
        cx.spawn(async move |shell, cx| {
            let request = remote.clone();
            let result =
                cx.background_executor()
                    .spawn(async move {
                        let result = live.test_connection(request.id.clone());
                        let current = live.remotes().iter().any(|agent| {
                            agent.id == request.id && agent.endpoint == request.endpoint
                        });
                        if !current {
                            Err(gitterm_core::remote::connect::IDENTITY_CHANGED.into())
                        } else {
                            result
                        }
                    })
                    .await;
            _ = shell.update(cx, |shell, cx| {
                if !shell
                    .configured_remotes()
                    .iter()
                    .any(|agent| agent.id == remote.id && agent.endpoint == remote.endpoint)
                {
                    return;
                }
                if form.read(cx).saved_matches(&remote, attempt) {
                    let active = shell.connect_form() == Some(&form);
                    match result {
                        Ok(_) if active => {
                            form.update(cx, |_, cx| cx.emit(ConnectFormOutcome::Close))
                        }
                        Ok(_) => {}
                        Err(error) => {
                            form.update(cx, |form, cx| form.connection_failed(&error, cx));
                            if !active {
                                let error = form.read(cx).status().map(str::to_owned);
                                shell.owner.update(cx, |owner, cx| {
                                    owner.error = error;
                                    cx.notify();
                                });
                            }
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn has_fixture_host_health(&self) -> bool {
        self.remote.host_health.is_some()
    }

    pub(crate) fn connect_remotes(&mut self, cx: &mut Context<Self>) {
        if crate::safe_mode::active(cx) {
            return;
        }
        let session = cx
            .try_global::<crate::stage4_live::Stage4Live>()
            .and_then(crate::stage4_live::Stage4Live::agent_session);
        let executor = self.owner.read(cx).repo_executor();
        if let (Some(session), Some(executor)) = (session, executor) {
            if !session.has_capability("hosts_v1") {
                self.remote.host_health = None;
                self.remote.host_health_device = None;
                self.remote.mirrors.disconnect_all();
                self.owner.update(cx, |owner, _| {
                    for content in owner.remote_content.values() {
                        content.disconnect();
                    }
                });
                let mut changed = false;
                for remote in &self.remote.remotes {
                    let connection = self
                        .remote
                        .connections
                        .entry(remote.id.clone())
                        .or_insert_with(|| {
                            changed = true;
                            Connection::UpdateAgent
                        });
                    if *connection != Connection::UpdateAgent {
                        *connection = Connection::UpdateAgent;
                        changed = true;
                    }
                }
                if changed {
                    for id in self.remote.connections.keys().cloned().collect::<Vec<_>>() {
                        self.note_find_remote_connection(&id, cx);
                    }
                    self.sync_machine_menus(cx);
                    if let Some(id) = self.active_workspace(cx) {
                        self.sync_mirror_worker(id, false, cx);
                    }
                    cx.notify();
                }
                return;
            }
            // Stage 4 re-enrollment issues a new device identity.
            if self.remote.host_health_device.as_ref() == Some(&session.device_id) {
                return;
            }
            self.remote.host_health = None;
            self.apply_host_health(None, cx);
            self.remote.host_health_device = Some(session.device_id.clone());
            self.remote.client = Arc::new(crate::remote_client::AgentClient::for_app(cx));
            let (send, mut updates) = tokio::sync::mpsc::channel(8);
            executor.spawn(watch_hosts(session, send));
            self.remote.host_health = Some(cx.spawn(async move |shell, cx| {
                loop {
                    let (event, receiver) = cx
                        .background_spawn(async move { (updates.recv().await, updates) })
                        .await;
                    updates = receiver;
                    let Some(event) = event else {
                        let _ = shell.update(cx, |shell, _| shell.remote.host_health = None);
                        break;
                    };
                    if shell
                        .update(cx, |shell, cx| shell.apply_host_health(event, cx))
                        .is_err()
                    {
                        break;
                    }
                }
            }));
        } else {
            #[cfg(test)]
            for remote in self.remote.remotes.clone() {
                if !self.remote.connections.contains_key(&remote.id) {
                    self.ensure_fixture_remote_connection(&remote.id, false, cx);
                }
            }
        }
    }

    pub(crate) fn apply_host_health(
        &mut self,
        event: Option<gitterm_core::remote::protocol::v6::HostsWatchEvent>,
        cx: &mut Context<Self>,
    ) {
        use gitterm_core::remote::protocol::v6::HostConnectionState;
        let mut changed = false;
        let active = self.active_machine(cx);
        let mut active_changed = false;
        let mut find_hosts = Vec::new();
        let reset = event.as_ref().is_none_or(|event| event.reset);
        if reset {
            self.owner.update(cx, |owner, _| {
                for content in owner.remote_content.values() {
                    content.disconnect();
                }
            });
        }
        if event
            .as_ref()
            .is_none_or(|event| event.snapshot || event.reset)
        {
            let incoming = event
                .as_ref()
                .map(|event| &event.rows[..])
                .unwrap_or_default();
            for (id, connection) in &mut self.remote.connections {
                if *connection != Connection::Unreachable
                    && !incoming.iter().any(|row| row.connection_id == *id)
                {
                    *connection = Connection::Unreachable;
                    self.remote.mirrors.host_disconnected(id);
                    self.owner.update(cx, |owner, _| {
                        if let Some(content) = owner.remote_content.get(id) {
                            content.disconnect();
                        }
                    });
                    active_changed |= active.as_ref() == Some(id);
                    find_hosts.push(id.clone());
                    changed = true;
                }
            }
        }
        if let Some(event) = event {
            for row in event.rows {
                let id = row.connection_id.clone();
                let connection = match row.state() {
                    HostConnectionState::Connected => Connection::Connected {
                        capabilities: row.capabilities,
                    },
                    HostConnectionState::Connecting => Connection::Connecting,
                    _ => Connection::Unreachable,
                };
                if let Connection::Connected { capabilities } = &connection {
                    let reconnected = !matches!(
                        self.remote.connections.get(&id),
                        Some(Connection::Connected { .. })
                    );
                    let changed = self.remote.connections.get(&id) != Some(&connection);
                    self.owner.update(cx, |owner, cx| {
                        if changed || reset || !owner.remote_content.contains_key(&id) {
                            match owner.remote_content.entry(id.clone()) {
                                std::collections::hash_map::Entry::Occupied(content) => {
                                    content.get().connect(capabilities);
                                }
                                std::collections::hash_map::Entry::Vacant(slot) => {
                                    slot.insert(Arc::new(
                                        crate::content::client::RemoteContent::new(capabilities),
                                    ));
                                }
                            }
                        }
                        owner.notification_agent_version(
                            Some(id.clone()),
                            row.agent_version,
                            capabilities.clone(),
                        );
                        if reconnected {
                            owner.notification_remote_reconnected(id.clone(), cx);
                        }
                    });
                }
                if self.remote.connections.get(&id) != Some(&connection) {
                    if !matches!(connection, Connection::Connected { .. }) {
                        self.remote.mirrors.host_disconnected(&id);
                        self.owner.update(cx, |owner, _| {
                            if let Some(content) = owner.remote_content.get(&id) {
                                content.disconnect();
                            }
                        });
                    }
                    active_changed |= active.as_ref() == Some(&id);
                    find_hosts.push(id.clone());
                    self.remote.connections.insert(id, connection);
                    changed = true;
                }
            }
        } else {
            self.remote.mirrors.disconnect_all();
        }
        if changed {
            for id in find_hosts {
                self.note_find_remote_connection(&id, cx);
            }
            self.sync_machine_menus(cx);
            if active_changed {
                if let Some(id) = self.active_workspace(cx) {
                    self.sync_mirror_worker(id, false, cx);
                }
                self.owner
                    .update(cx, |owner, cx| owner.refresh_repo_scope(cx));
                self.sync_git_visibility(false, cx);
            }
            cx.notify();
        }
    }

    pub(crate) fn ensure_active_remote_connection(&mut self, cx: &mut Context<Self>) {
        let id = self
            .active_workspace(cx)
            .and_then(|id| self.owner.read(cx).iced_workspace(id))
            .and_then(|saved| self.remote_agent_location(saved))
            .and_then(|location| match location {
                WorkspaceLocationConfig::RemoteAgent { remote_id, .. } => Some(remote_id),
                _ => None,
            });
        if let Some(id) = id {
            self.ensure_remote_connection(&id, false, cx);
        }
    }

    pub(crate) fn ensure_remote_connection(
        &mut self,
        id: &str,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        if self.remote.host_health.is_some() {
            return;
        }
        #[cfg(not(test))]
        {
            let _ = (id, force);
            self.connect_remotes(cx);
        }
        #[cfg(test)]
        self.ensure_fixture_remote_connection(id, force, cx);
    }

    #[cfg(test)]
    fn ensure_fixture_remote_connection(&mut self, id: &str, force: bool, cx: &mut Context<Self>) {
        if !force
            && matches!(
                self.remote.connections.get(id),
                Some(Connection::Connecting | Connection::Connected { .. })
            )
        {
            return;
        }
        let Some(remote) = self
            .remote
            .remotes
            .iter()
            .find(|remote| remote.id == id)
            .cloned()
        else {
            return;
        };
        let generation = self.remote.begin_connection(id);
        self.note_find_remote_connection(id, cx);
        self.sync_machine_menus(cx);
        let client = self.remote.client.clone();
        cx.spawn(async move |shell, cx| {
            let request = remote.clone();
            let result = cx
                .background_executor()
                .spawn(async move { client.handshake(&request) })
                .await;
            _ = shell.update(cx, |shell, cx| {
                if !shell.remote.remotes.iter().any(|saved| {
                    serde_json::to_value(saved).ok() == serde_json::to_value(&remote).ok()
                }) {
                    return;
                }
                let connection = match &result {
                    Ok(handshake) => Connection::Connected {
                        capabilities: handshake.capabilities.clone(),
                    },
                    Err(error) => {
                        eprintln!("[remote] handshake with {} failed: {error}", remote.id);
                        Connection::Unreachable
                    }
                };
                if !shell
                    .remote
                    .finish_connection(&remote.id, generation, connection)
                {
                    return;
                }
                shell.sync_machine_menus(cx);
                shell.note_find_remote_connection(&remote.id, cx);
                if let Ok(handshake) = &result
                    && handshake
                        .capabilities
                        .iter()
                        .any(|capability| capability == gitterm_core::remote::repo::CAPABILITY)
                    && shell
                        .active_workspace(cx)
                        .and_then(|id| shell.owner.read(cx).iced_workspace(id))
                        .and_then(crate::workspace_config::workspace_remote_id)
                        .as_deref()
                        == Some(remote.id.as_str())
                {
                    shell
                        .owner
                        .update(cx, |owner, cx| owner.refresh_repo_scope(cx));
                    shell.sync_git_visibility(false, cx);
                }
                if let Ok(handshake) = result
                    && !handshake.home_dir.is_empty()
                {
                    shell
                        .remote
                        .homes
                        .borrow_mut()
                        .insert(Some(remote.id), handshake.home_dir);
                    if let Some(picker) = shell.folder_picker() {
                        picker.update(cx, |_, cx| cx.notify());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Iced's connection words and colors, plus phone support from the handshake.
    pub(crate) fn apply_machine_connections(
        &self,
        machines: &mut [workspace_bar::Machine],
        colors: workspace_bar::Colors,
    ) {
        for machine in machines {
            let Some(connection) = machine
                .key
                .strip_prefix("agent:")
                .and_then(|id| self.remote.connections.get(id))
            else {
                continue;
            };
            let (label, color) = match connection {
                Connection::Connecting => ("connecting", colors.yellow),
                Connection::Connected { .. } => ("connected", colors.green),
                Connection::Unreachable => ("unreachable", colors.red),
                Connection::UpdateAgent => (UPDATE_LOCAL_AGENT, colors.yellow),
            };
            machine.status = Some(News {
                label: label.into(),
                color,
            });
            machine.connected = matches!(connection, Connection::Connected { .. });
            machine.serves_phones = matches!(connection, Connection::Connected { capabilities }
                if capabilities.iter().any(|c| c == PHONE_CAPABILITY));
        }
    }

    /// "Pair a phone…" (machine key): Iced's panel. It lists the paired
    /// phones as it opens; Live can pair and revoke through the same gate.
    pub(crate) fn open_phone_panel(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.bar_menu = None;
        if key == gitterm_core::workspace::LOCAL_GROUP {
            self.open_local_phone_panel(window, cx);
            return;
        }
        let remote_id = key.strip_prefix("agent:").unwrap_or(key);
        // Iced names the machine from its config, else by its id.
        let machine_name = self
            .configured_remotes()
            .iter()
            .find(|machine| machine.id == remote_id)
            .map_or_else(|| remote_id.to_owned(), |machine| machine.name.clone());
        let panel = cx.new(|cx| PhonePanel::new(remote_id.to_string(), machine_name, window, cx));
        let subscription = cx.subscribe_in(
            &panel,
            window,
            |shell, _, outcome: &PhonePanelOutcome, window, cx| match outcome {
                PhonePanelOutcome::SetEnabled(_) => {}
                PhonePanelOutcome::Close => {
                    shell.remote.phone = None;
                    shell.cover_sheet(
                        shell.new_work_sheet.is_some() || shell.folder_picker().is_some(),
                        window,
                        cx,
                    );
                    cx.notify();
                }
                PhonePanelOutcome::Create => {
                    shell.phone_panel_call(|panel, resolve| panel.create(resolve), cx)
                }
                PhonePanelOutcome::Revoke(id) => {
                    let id = id.clone();
                    shell.phone_panel_call(|panel, resolve| panel.revoke(id, resolve), cx)
                }
            },
        );
        self.remote.phone = Some((panel, subscription));
        self.cover_sheet(true, window, cx);
        // Iced lists the phones as the panel opens.
        self.phone_panel_call(|panel, resolve| panel.list(resolve), cx);
        cx.notify();
    }

    /// Run a panel rule with Iced's client lookup (the configured remote,
    /// re-read), then ask the preview gate before running the call it starts.
    fn phone_panel_call(
        &mut self,
        rule: impl FnOnce(
            &mut gitterm_core::remote::phone_panel::PhonePanel<crate::phone::PairingImage>,
            &dyn Fn(&str) -> Result<RemoteAgentConfig, String>,
        ) -> Option<PhoneCall<RemoteAgentConfig>>,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = self.phone_panel().cloned() else {
            return;
        };
        let remotes = self.reload_remotes(cx);
        // Iced's `remote_chat_client` text.
        let resolve = |id: &str| {
            remotes
                .iter()
                .find(|remote| remote.id == id)
                .cloned()
                .ok_or_else(|| format!("No remote agent named {id} is configured in Connections."))
        };
        let call = panel.update(cx, |panel, cx| {
            let call = rule(&mut panel.panel, &resolve);
            cx.notify();
            call
        });
        let Some(call) = call else {
            return;
        };
        if let Err(notice) = self.phone_gate(&call, cx) {
            panel.update(cx, |panel, cx| panel.refused(notice.clone(), cx));
            self.owner.update(cx, |owner, cx| {
                owner.error = Some(notice);
                cx.notify();
            });
            return;
        }
        self.run_phone_panel_call(panel, call, cx);
    }

    fn run_phone_panel_call(
        &mut self,
        panel: Entity<PhonePanel>,
        call: PhoneCall<RemoteAgentConfig>,
        cx: &mut Context<Self>,
    ) {
        let PhoneCall {
            remote_id,
            request,
            client: remote,
        } = call;
        enum Answer {
            List(Result<Vec<gitterm_core::remote::phone_panel::PairedPhoneInfo>, String>),
            Create(Result<gitterm_core::remote::phone_panel::PhonePairing, String>),
            Revoke(Result<bool, String>),
        }
        let list_generation = panel.update(cx, |panel, _| {
            if request == PhoneRequest::List {
                panel.list_generation += 1;
            }
            panel.list_generation
        });
        let client = self.remote.client.clone();
        cx.spawn(async move |shell, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    match request {
                        PhoneRequest::List => Answer::List(client.list_phones(&remote)),
                        PhoneRequest::Create {
                            device_name, scope, ..
                        } => Answer::Create(client.create_phone_pairing(
                            &remote,
                            device_name,
                            scope.into(),
                        )),
                        PhoneRequest::Revoke { id } => {
                            Answer::Revoke(client.revoke_phone(&remote, id))
                        }
                    }
                })
                .await;
            _ = shell.update(cx, |shell, cx| {
                // A closed/reopened panel on the same machine is a new owner.
                if shell.phone_panel() != Some(&panel) {
                    return;
                }
                match result {
                    Answer::List(result) => panel.update(cx, |panel, cx| {
                        panel.phones_loaded_at(list_generation, &remote_id, result, cx);
                    }),
                    Answer::Create(result) => panel.update(cx, |panel, cx| {
                        panel.pairing_created(&remote_id, result, cx)
                    }),
                    Answer::Revoke(result) => shell.phone_panel_call(
                        |panel, resolve| panel.revoked(&remote_id, result, resolve),
                        cx,
                    ),
                }
            });
        })
        .detach();
    }

    /// `ServiceContext::phone(&call)` on this shell's preview roots; the
    /// notice when it refuses, or when there are no roots to decide on.
    fn phone_gate(
        &self,
        call: &PhoneCall<RemoteAgentConfig>,
        cx: &Context<Self>,
    ) -> Result<(), String> {
        let refused = || preview_notice(classify_phone_request(&call.request).label);
        let Some(preview) = self.owner.read(cx).preview() else {
            return Err(refused());
        };
        let services = match crate::chat::policy::current(preview, cx) {
            crate::chat::policy::ChatLaunchPolicy::Live { services } => services,
            crate::chat::policy::ChatLaunchPolicy::Preview(preview) => {
                ServiceContext::preview(preview).map_err(|_| refused())?
            }
        };
        services
            .phone(call)
            .map_err(|denied| denied.notice().to_string())
    }

    /// "Show {machine} chats": Everywhere, only that machine's section open.
    pub(crate) fn show_machine_chats(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.bar_menu = None;
        let machine: Machine = match key.split_once(':') {
            Some(("agent", remote_id)) => Some(remote_id.to_string()),
            _ => None,
        };
        let mut filter = self.find_state.borrow().filter().clone();
        filter.scope = gitterm_core::chats::ChatScope::Everywhere;
        self.reduce_find(
            gitterm_core::find::state::Intent::SetFilter(filter),
            window,
            cx,
        );
        self.open_find_sidebar(window, cx);
        self.ensure_find_views(window, cx);
        let owner = self.find_owner(cx);
        if let Some(views) = self.find_views.get(&owner) {
            views.sidebar.update(cx, |sidebar, cx| {
                sidebar.show_only_machine(machine.clone(), cx)
            });
        }
        cx.notify();
    }

    /// Resolve Iced's legacy host inference without rewriting saved location bytes.
    fn remote_agent_location(
        &self,
        saved: &gitterm_core::workspace_config::WorkspaceConfig,
    ) -> Option<WorkspaceLocationConfig> {
        saved.location.clone().or_else(|| {
            let session = saved.remote_session.as_ref()?;
            gitterm_core::remote::launch::remote_agent_location_for_session(
                self.configured_remotes(),
                &gitterm_core::remote::launch::RemoteSessionDefinition::from(session),
            )
        })
    }

    /// The active workspace's legacy SSH remote session, if it is one.
    fn active_remote_session(
        &self,
        cx: &Context<Self>,
    ) -> Option<gitterm_core::workspace_config::RemoteSessionConfig> {
        let id = self.active_workspace(cx)?;
        let saved = self.owner.read(cx).iced_workspace(id)?;
        saved
            .is_legacy_remote()
            .then(|| saved.remote_session.clone())
            .filter(|_| {
                !matches!(
                    self.remote_agent_location(saved),
                    Some(WorkspaceLocationConfig::RemoteAgent { .. })
                )
            })
            .flatten()
    }

    fn remote_tab_save(
        &self,
        workspace: crate::WorkspaceId,
        cx: &gpui::App,
    ) -> Option<RemoteTabSave> {
        if !self.live_chat_enabled(cx) {
            return None;
        }
        let saved = self
            .owner
            .read(cx)
            .saved_workspace_for_edit(workspace)
            .ok()?;
        if !saved.is_legacy_remote()
            && !matches!(
                self.remote_agent_location(saved),
                Some(WorkspaceLocationConfig::RemoteAgent { .. })
            )
        {
            return None;
        }
        let state = self.workspace(workspace);
        if state.parked.as_ref().is_some_and(|parked| !parked.running) {
            return None;
        }
        Some(RemoteTabSave {
            binding: Some(
                crate::workspace_config::SavedWorkspaceTarget::of(saved)
                    .with_active(state.parked.is_none() && saved.active),
            ),
            key: gitterm_core::park::Key {
                name: saved.name.clone(),
                dir: saved.dir.clone(),
            },
            location: saved.location.clone(),
            tabs: self.live_workspace_tabs(state.runtime_uid, cx),
            active_tab: self.live_active_tab(state.runtime_uid, cx),
        })
    }

    pub(crate) fn persist_remote_tabs(
        &mut self,
        workspace: crate::WorkspaceId,
        cx: &mut Context<Self>,
    ) {
        if self.live_chat_enabled(cx)
            && let Err(error) = self.owner.read(cx).saved_workspace_for_edit(workspace)
        {
            self.bar_error(format!("Save remote terminals: {error}"), cx);
            return;
        }
        let Some(save) = self.remote_tab_save(workspace, cx) else {
            return;
        };
        let Some(store) = cx
            .try_global::<crate::workspace_config::LiveWorkspaces>()
            .map(|store| store.0.clone())
        else {
            self.owner.update(cx, |owner, cx| {
                owner.error =
                    Some("Save remote terminals: Live workspace store unavailable".into());
                cx.notify();
            });
            return;
        };
        self.owner
            .update(cx, |owner, _| owner.begin_workspace_save());
        let saved = cx
            .background_executor()
            .spawn(async move { save_remote_tabs(&store, save) });
        cx.spawn(async move |shell, cx| {
            let saved = saved.await;
            let _ = shell.update(cx, |shell, cx| {
                shell.owner.update(cx, |owner, cx| {
                    owner.finish_workspace_save(cx);
                    match saved {
                        Ok(saved) => {
                            owner.publish_workspace_for(saved, false, Some(workspace), cx);
                        }
                        Err(error) => {
                            owner.error = Some(format!("Save remote terminals: {error}"));
                            cx.notify();
                        }
                    }
                });
            });
        })
        .detach();
    }

    pub(crate) fn schedule_cwd_save(&mut self, cx: &mut Context<Self>) {
        if !self.live_chat_enabled(cx) {
            return;
        }
        self.cwd_save = Some(cx.spawn(async move |shell, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(1500))
                .await;
            if let Ok(save) = shell.update(cx, |shell, cx| shell.save_remote_tabs_on_quit(cx)) {
                save.await;
            }
        }));
    }

    pub(crate) fn save_remote_tabs_on_quit(&self, cx: &gpui::App) -> gpui::Task<()> {
        let store = cx
            .try_global::<crate::workspace_config::LiveWorkspaces>()
            .map(|s| s.0.clone());
        let saves: Vec<_> = self
            .workspaces
            .iter()
            .filter_map(|state| {
                if state.parked.as_ref().is_some_and(|p| !p.running) {
                    return None;
                }
                let id = state.workspace.id;
                let saved = self.owner.read(cx).iced_workspace(id)?;
                Some((
                    crate::workspace_config::SavedWorkspaceTarget::of(saved)
                        .with_active(state.parked.is_none() && saved.active),
                    saved.location.clone(),
                    self.live_mounted_tab_updates(id, cx),
                    self.live_workspace_bottom_terminals(state.runtime_uid, cx),
                    saved.bottom_terminals.clone(),
                ))
            })
            .collect();
        cx.background_executor().spawn(async move {
            if let Some(store) = store {
                let save = store
                    .edit_runtime_workspaces(move |file| {
                        for (binding, location, tabs, bottom, previous_bottom) in saves {
                            if !file.workspaces.iter().any(|row| binding.matches(row)) {
                                continue;
                            }
                            let index = binding.index(file)?;
                            let workspace = &mut file.workspaces[index];
                            // A saved close can precede its UI completion. Update only
                            // still-present identities, so quit cannot resurrect a tab.
                            for (binding, tab) in tabs {
                                if let Some(index) = binding.index(&workspace.tabs)? {
                                    let saved = &mut workspace.tabs[index];
                                    if saved.session_uid.is_none() {
                                        *saved = tab;
                                        continue;
                                    }
                                    saved.dir = tab.dir;
                                    if matches!(
                                        location,
                                        Some(WorkspaceLocationConfig::RemoteAgent { .. })
                                    ) {
                                        saved.repo_dir = tab.repo_dir;
                                        saved.startup_command = tab.startup_command;
                                        saved.chat_session_id = tab.chat_session_id;
                                    }
                                }
                            }
                            // Bottom terminals have no stable UID. Preserve an accepted
                            // inventory edit; its normal save already owns that change.
                            if workspace.bottom_terminals == previous_bottom
                                && bottom.len() == previous_bottom.len()
                            {
                                workspace.bottom_terminals = bottom;
                            }
                        }
                        Ok(())
                    })
                    .wait();
                if let Err(error) = save {
                    eprintln!("Save workspaces on quit: {error}");
                }
                // Two passes, after accepted producers, using the shared full-document
                // writer. It retries dirty settings as well as workspaces.
                for _ in 0..2 {
                    if let Err(error) = store.drain().wait() {
                        eprintln!("Final desktop save: {error}");
                    }
                }
            }
        })
    }

    pub(crate) fn remote_chat_binding(
        &mut self,
        workspace: crate::WorkspaceId,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<Option<crate::chat::remote::Binding>> {
        if !self.live_chat_enabled(cx) {
            return Ok(None);
        }
        let location = self
            .owner
            .read(cx)
            .iced_workspace(workspace)
            .and_then(|w| self.remote_agent_location(w));
        let Some(WorkspaceLocationConfig::RemoteAgent { remote_id, .. }) = location else {
            anyhow::ensure!(
                !self
                    .owner
                    .read(cx)
                    .iced_workspace(workspace)
                    .is_some_and(|w| w.is_legacy_remote()),
                "This remote workspace has no configured agent for native chats"
            );
            return Ok(None);
        };
        let agent = self
            .fresh_remote_launch_config(&remote_id, cx)
            .ok_or_else(|| {
                anyhow::anyhow!("No remote agent named {remote_id} is configured in Connections.")
            })?;
        Ok(Some(crate::chat::remote::Binding {
            agent_local: false,
            tools_workspace: self
                .owner
                .read(cx)
                .iced_workspace(workspace)
                .and_then(crate::remote_workspaces::name)
                .map(str::to_owned),
            agent,
            client: self.remote.client.clone(),
            running_chats: self.remote.running_chats.clone(),
        }))
    }

    fn fresh_remote_launch_config(
        &mut self,
        id: &str,
        cx: &mut Context<Self>,
    ) -> Option<RemoteAgentConfig> {
        // Iced prefers a current file entry, then its startup snapshot.
        let previous = self
            .remote
            .remotes
            .iter()
            .find(|remote| remote.id == id)
            .cloned();
        self.reload_remotes(cx)
            .into_iter()
            .find(|remote| remote.id == id)
            .or(previous)
    }

    /// Legacy rows use the agent configured for their original host.
    pub(crate) fn open_remote_session_terminal(
        &mut self,
        kind: gitterm_core::remote::launch::SessionKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use gitterm_core::remote::launch;
        if self.owner.read(cx).workspace_save_pending {
            return;
        }
        let (label, preset) = match kind {
            launch::SessionKind::Shell => ("Shell", None),
            launch::SessionKind::Codex => ("Codex", Some("Codex")),
            launch::SessionKind::Claude => ("Claude", Some("Claude")),
        };
        if !self.live_chat_enabled(cx) {
            self.chrome_unavailable(label, cx);
            return;
        }
        if matches!(kind, launch::SessionKind::Claude) {
            if let Err(error) = self.open_host_claude(window, cx) {
                self.owner.update(cx, |owner, cx| {
                    owner.error = Some(format!("Open remote Claude chat: {error:#}"));
                    cx.notify();
                });
            }
            return;
        }
        if !self.launch_remote_terminal(preset, Some(kind), None, window, cx) {
            self.owner.update(cx, |owner, cx| {
                owner.error = Some(format!(
                    "Configure a GitTerm agent for this host to open {label}"
                ));
                cx.notify();
            });
        }
    }

    /// Both the roster and task-session rows open the same normal terminal tab.
    pub(crate) fn attach_worker_session(
        &mut self,
        session: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        let Some(host) = cx
            .try_global::<crate::task_host::GpuiTaskHost>()
            .map(|host| host.0.clone())
        else {
            return Ok(false);
        };
        if !host.read(cx).mirrors_tasks() {
            return Ok(false);
        }
        if self.owner.read(cx).workspace_save_pending || !self.local {
            return Err("Worker terminal cannot open while the workspace is unavailable".into());
        }
        let worker = host
            .read(cx)
            .mirror_worker(session)
            .ok_or("Agent worker session is unavailable")?;
        let workspace = self
            .workspaces
            .iter()
            .find(|state| state.on_bar() && state.workspace.name == worker.workspace)
            .map(|state| state.workspace.id)
            .ok_or("Agent worker workspace is not open")?;
        let cwd = host
            .read(cx)
            .host()
            .store()
            .as_ref()
            .and_then(|store| store.get(&worker.task_id))
            .and_then(|task| task.worktree.path.clone())
            .or_else(|| self.data.terminal_cwd(workspace, cx))
            .ok_or("Agent worker directory is unavailable")?;
        let tab = gitterm_core::workspace_config::WorkspaceTabConfig {
            dir: cwd.to_string_lossy().into_owned(),
            task_id: Some(worker.task_id),
            task_session_id: Some(worker.task_session_id),
            startup_command: None,
            repo_dir: None,
            tab_kind: None,
            agent_config: None,
            chat_session_id: None,
            worker_shutdown_refused: false,
            session_uid: None,
            extra: Default::default(),
        };
        let launched = host.update(cx, |host, cx| {
            host.open_live_terminal(&worker.workspace, &tab, false, cx)
        })?;
        self.adopt_task_terminal_in(workspace, &host, &launched, window, cx)
            .ok_or("Agent worker terminal could not be adopted")?;
        self.select_workspace_id(workspace, window, cx);
        Ok(true)
    }

    fn open_host_claude(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        use anyhow::Context as _;
        let workspace = self.active_workspace(cx).context("Select a workspace")?;
        let saved = self
            .owner
            .read(cx)
            .iced_workspace(workspace)
            .context("Workspace unavailable")?;
        let Some(WorkspaceLocationConfig::RemoteAgent {
            remote_id,
            workspace_id,
            root,
        }) = self.remote_agent_location(saved)
        else {
            anyhow::bail!("This remote workspace has no configured agent for Claude chats");
        };
        let uid = self.host_workspace_uid(saved, &remote_id, &workspace_id, &root)?;
        let mut tab =
            crate::chat::resume::tab(Path::new(&root), uuid::Uuid::new_v4().to_string(), None);
        tab.agent_config = Some(gitterm_core::chats::new_claude_chat_config(
            &self.chat_defaults,
        ));
        tab.extra
            .insert(crate::local_agent::HOST_WORKSPACE_UID.into(), uid.into());
        self.mount_live_chat(workspace, tab, None, true, window, cx)
    }

    fn host_workspace_uid<'a>(
        &'a self,
        saved: &'a gitterm_core::workspace_config::WorkspaceConfig,
        remote_id: &str,
        workspace_id: &str,
        root: &str,
    ) -> anyhow::Result<&'a str> {
        use anyhow::Context as _;
        if let Some(uid) = saved
            .extra
            .get(crate::local_agent::HOST_WORKSPACE_UID)
            .and_then(serde_json::Value::as_str)
        {
            return Ok(uid);
        }
        let catalog = self
            .remote
            .mirrors
            .catalogs
            .get(remote_id)
            .and_then(|result| result.as_ref().ok())
            .context("Connect to the remote agent to load its workspaces")?;
        let selected = crate::remote_workspaces::name(saved).unwrap_or(workspace_id);
        let host = chat_host_workspace(catalog, selected, root).with_context(|| {
            let host = self
                .configured_remotes()
                .iter()
                .find(|remote| remote.id == remote_id)
                .map_or(remote_id, |remote| remote.name.as_str());
            format!("This folder needs a workspace on {host}")
        })?;
        host.workspace_uid
            .as_deref()
            .context("Update the remote agent to register Claude chats")
    }

    fn open_remote_attach_terminal(
        &mut self,
        workspace: crate::WorkspaceId,
        attach: (RemoteAgentConfig, String),
        cwd: PathBuf,
        title: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<crate::pane::Pane>> {
        let (remote, session_id) = attach;
        let command = gitterm_core::remote::launch::remote_session_attach_command(
            &gitterm_core::remote::launch::agent_binary(),
            &remote,
            &session_id,
        );
        let terminal = crate::terminal_setup::remote_pty(
            gitterm_terminal::AgentTerminalSource::Attach {
                session_id,
                stop_on_close: true,
            },
            remote,
            self.remote.client.clone(),
        );
        let tab = gitterm_core::workspace_config::WorkspaceTabConfig {
            dir: cwd.to_string_lossy().into_owned(),
            startup_command: Some(command),
            extra: Default::default(),
            repo_dir: None,
            tab_kind: None,
            agent_config: None,
            chat_session_id: None,
            task_id: None,
            task_session_id: None,
            worker_shutdown_refused: false,
            session_uid: None,
        };
        self.mount_remote_terminal(workspace, tab, terminal, title, window, cx)
    }

    fn mount_remote_terminal(
        &mut self,
        workspace: crate::WorkspaceId,
        tab: gitterm_core::workspace_config::WorkspaceTabConfig,
        terminal: gitterm_terminal::AgentTerminal,
        title: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<crate::pane::Pane>> {
        let host = cx
            .try_global::<crate::task_host::GpuiTaskHost>()
            .map(|h| h.0.clone())?;
        let cwd = PathBuf::from(&tab.dir);
        match host.update(cx, |host, cx| {
            host.open_remote_terminal(&tab, cwd, terminal, cx)
        }) {
            Ok(mut launched) => {
                launched.title = title;
                self.adopt_task_terminal_in(workspace, &host, &launched, window, cx)
            }
            Err(error) => {
                self.owner.update(cx, |owner, cx| {
                    owner.error = Some(format!("Remote terminal: {error}"));
                    cx.notify();
                });
                None
            }
        }
    }

    /// Returns true when this is a remote-agent workspace (including errors).
    /// Starting and attaching are separate: restart only replays the attach.
    pub(crate) fn launch_remote_agent_terminal(
        &mut self,
        preset: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.launch_remote_terminal(preset, None, None, window, cx)
    }

    pub(crate) fn launch_remote_agent_preset(
        &mut self,
        preset: &str,
        codex_resume: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.launch_remote_terminal(Some(preset), None, codex_resume, window, cx)
    }

    fn launch_remote_terminal(
        &mut self,
        preset: Option<&str>,
        legacy_kind: Option<gitterm_core::remote::launch::SessionKind>,
        codex_resume: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        use gitterm_core::remote::launch::{self, SessionKind};
        use gitterm_core::workers::{WorkerProvider, provider_for_command};
        let Some(workspace) = self.active_workspace(cx) else {
            return false;
        };
        let Some(saved) = self.owner.read(cx).iced_workspace(workspace).cloned() else {
            return false;
        };
        let Some(WorkspaceLocationConfig::RemoteAgent {
            remote_id, root, ..
        }) = self.remote_agent_location(&saved)
        else {
            return false;
        };
        if self.owner.read(cx).workspace_save_pending {
            return true;
        }
        if !self.live_chat_enabled(cx) {
            self.preview_unavailable("Remote terminal", cx);
            return true;
        }
        let Some(remote) = self.fresh_remote_launch_config(&remote_id, cx) else {
            self.owner.update(cx, |owner, cx| {
                owner.error = Some("Remote agent configuration unavailable".into());
                cx.notify();
            });
            return true;
        };
        // A terminal bridge browses locally. The Files tab's saved directory
        // is remote-native, just as Iced's SourcePath::Remote ownership test.
        // Session ids follow the owner's rename alias (go-live 12).
        let imported = self.owner.read(cx).iced_sessions(workspace);
        let state = self.active(cx);
        let remote_dir = state.active_session.and_then(|id| {
            let pane = state.panes.get(&crate::session_pane_id(id))?.read(cx);
            if pane.startup_command.is_some() {
                return None;
            }
            let index = imported.iter().position(|s| s.id == id)?;
            saved.tabs.get(index).map(|tab| tab.dir.as_str())
        });
        let mut launch = launch::agent_session_launch(
            preset,
            Some(&remote),
            &root,
            remote_dir,
            saved.claude_in_chrome,
        );
        if let Some(kind) = legacy_kind.or((launch.kind == "codex").then_some(SessionKind::Codex))
            && let Some(legacy) = saved
                .remote_session
                .as_ref()
                .map(launch::RemoteSessionDefinition::from)
            && launch::remote_agent_for_session(std::slice::from_ref(&remote), &legacy).is_some()
            && let Some((name, command, _)) = launch::session_command(&legacy, kind)
        {
            let command = gitterm_core::harness::claude::configure_terminal_chrome(
                &command,
                saved.claude_in_chrome,
            );
            launch.command[2] = if matches!(kind, SessionKind::Codex)
                || provider_for_command(&command) == WorkerProvider::Codex
            {
                // A fresh Codex action must never attach an unfenced tmux server.
                command
            } else {
                launch::tmux_session_script(&legacy, &name, &command)
            };
        }
        if let Some(command) = launch.command.last_mut() {
            match crate::task_host::prepare_saved_codex(command, None, false).and_then(|remote| {
                if let (None, Some(resume)) = (&remote, codex_resume) {
                    crate::task_host::prepare_saved_codex(resume, None, false)
                } else {
                    Ok(remote)
                }
            }) {
                Ok(Some((prepared, id))) => {
                    *command = prepared;
                    launch.adopt_codex_session_id = Some(id);
                }
                Ok(None) => {}
                Err(error) => {
                    self.owner.update(cx, |owner, cx| {
                        owner.error = Some(error);
                        cx.notify();
                    });
                    return true;
                }
            }
        }
        if let Err(error) = self.start_remote_agent_session(workspace, launch, None, window, cx) {
            self.owner.update(cx, |owner, cx| {
                owner.error = Some(error.to_string());
                cx.notify();
            });
        }
        true
    }

    pub(crate) fn remote_runs_claude_chat(&self, remote_id: &str) -> bool {
        matches!(self.remote.connections.get(remote_id), Some(Connection::Connected { capabilities })
            if capabilities.iter().any(|c| c == "claude_chat"))
    }

    pub(crate) fn resume_remote_indexed_chat(
        &mut self,
        id: &gitterm_core::chats::ChatRef,
        entry: gitterm_core::chats::ChatIndexEntry,
        mode: crate::find_sidebar::ResumeMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        use crate::find_sidebar::ResumeMode;
        use gitterm_core::{
            chats::{ChatMachine, can_resume_as_chat},
            remote::folders::{ChatWorkspace, chat_workspace_prefer_active},
        };
        let codex = entry.backend == gitterm_core::chats::ChatBackend::Codex;
        let mode = if codex && mode == ResumeMode::Chat {
            ResumeMode::Session
        } else {
            mode
        };
        let remote_id = id.remote_id.as_deref().expect("remote indexed chat");
        let agent = self
            .fresh_remote_launch_config(remote_id, cx)
            .ok_or_else(|| {
                anyhow::anyhow!("no config for remote {remote_id}; cannot resume {}", id.id)
            })?;
        if mode == ResumeMode::Chat {
            let machine = ChatMachine::Remote {
                claude_chat: self.remote_runs_claude_chat(remote_id),
            };
            anyhow::ensure!(
                can_resume_as_chat(&entry, machine, false),
                "cannot resume {} as a chat: only a Claude chat whose directory exists, on this Mac or on an agent that runs Claude chats, can be (backend {}, machine {machine:?}, remote {:?}, dead cwd {})",
                id.id,
                entry.backend.label(),
                id.remote_id,
                entry.dead_cwd
            );
        } else {
            anyhow::ensure!(
                !entry.dead_cwd,
                "not resuming {}: recorded cwd {} is gone on {remote_id}",
                id.id,
                entry.cwd.display()
            );
        }
        if mode == ResumeMode::Chat
            && self.live_chat_enabled(cx)
            && matches!(self.remote.connections.get(remote_id), Some(Connection::Connected {capabilities}) if capabilities.iter().any(|c| c == "workspaces"))
        {
            self.open_find_remote_chat(remote_id, entry, window, cx);
            return Ok(());
        }
        if let Some(store) = cx
            .try_global::<crate::workspace_config::LiveWorkspaces>()
            .map(|live| live.0.clone())
            .filter(|store| store.uses_agent_catalog())
        {
            if mode == ResumeMode::Chat {
                self.open_find_remote_chat(remote_id, entry, window, cx);
            } else {
                self.resume_catalog_terminal(store, agent, entry, window, cx);
            }
            return Ok(());
        }
        let catalog = self
            .owner
            .read(cx)
            .iced_catalog()
            .ok_or_else(|| anyhow::anyhow!("Workspace catalog unavailable"))?;
        let states = &self.workspaces;
        let locations = |open| {
            catalog.all().filter_map(move |(id, w)| {
                let on_bar = states.iter().any(|s| {
                    s.workspace.id == id
                        && (s.on_bar() || s.parked.as_ref().is_some_and(|p| p.running))
                });
                match &w.location {
                    Some(WorkspaceLocationConfig::RemoteAgent {
                        remote_id, root, ..
                    }) if on_bar == open => Some((id, remote_id.as_str(), root.as_str())),
                    _ => None,
                }
            })
        };
        let target = chat_workspace_prefer_active(
            locations(true),
            locations(false),
            self.active_workspace(cx),
            remote_id,
            &entry.cwd,
            entry.repo_root.as_deref(),
        );
        let workspace = match target {
            ChatWorkspace::Open(id) => {
                anyhow::ensure!(!catalog.is_ambiguous(id), "Workspace identity is ambiguous");
                id
            }
            ChatWorkspace::Closed(_) | ChatWorkspace::Create => {
                anyhow::ensure!(
                    cx.try_global::<crate::workspace_config::LiveWorkspaces>()
                        .is_some(),
                    "Live workspace persistence owner unavailable"
                );
                let running = self
                    .workspaces
                    .iter()
                    .filter(|s| s.parked.as_ref().is_some_and(|p| p.running))
                    .filter_map(|s| self.owner.read(cx).iced_workspace(s.workspace.id))
                    .map(gitterm_core::workspace_config::WorkspaceTarget::of)
                    .collect();
                self.change_live_workspace(
                    crate::workspace_config::LiveWorkspaceAction::RemoteChatFolder {
                        remote_id: remote_id.into(),
                        cwd: entry.cwd.clone(),
                        repo_root: entry.repo_root.clone(),
                        active: self.active_saved_workspace_target(cx),
                        running,
                    },
                    crate::sessions::WorkspaceCompletion::ResumeChat(Box::new(
                        crate::sessions::IndexedResume {
                            id: id.clone(),
                            entry: Some(entry),
                            mode,
                            work_sidebar: false,
                        },
                    )),
                    window,
                    cx,
                );
                return Ok(());
            }
        };
        if !self.workspace(workspace).on_bar() {
            self.reopen_workspace(workspace, window, cx);
        }
        self.select_workspace_id(workspace, window, cx);
        if mode == ResumeMode::Chat {
            return self.open_saved_live_chat(workspace, &id.id, Some(entry), window, cx);
        }
        self.resume_terminal_in(workspace, &agent, entry, window, cx)
    }

    fn resume_catalog_terminal(
        &mut self,
        store: gitterm_core::desktop_store::DesktopStore,
        remote: RemoteAgentConfig,
        entry: gitterm_core::chats::ChatIndexEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.owner.read(cx).workspace_save_pending {
            return;
        }
        self.owner
            .update(cx, |owner, _| owner.begin_workspace_save());
        let client = self.remote.client.clone();
        let requested = remote.clone();
        let cwd = entry.cwd.clone();
        let opened = cx.background_executor().spawn(async move {
            let uid = client
                .resolve_workspace_checkout(&requested, &cwd)
                .map_err(|error| {
                    format!(
                        "{} needs a workspace on {} ({error})",
                        cwd.display(),
                        requested.name
                    )
                })?;
            client.admit_workspace_checkout(&requested, &uid, &cwd)?;
            let mut candidates = client
                .list_workspaces(&requested)?
                .into_iter()
                .filter(|row| row.workspace_uid.as_deref() == Some(&uid));
            let host = candidates
                .next()
                .ok_or("The host workspace is unavailable")?;
            if candidates.next().is_some() {
                return Err("Host workspace UID is ambiguous".into());
            }
            let tabs = client
                .workspace_tabs(&requested, vec![uid])?
                .into_iter()
                .next()
                .ok_or("The host workspace tabs are unavailable")?;
            let receipt = store.project_device_views_with(
                move |file| {
                    let index = crate::remote_workspaces::open_mirror(file, &requested, &host)?;
                    crate::remote_workspaces::hydrate_host_tabs(&mut file.workspaces[index], tabs);
                    file.active_workspace = file.workspaces[..index]
                        .iter()
                        .filter(|row| row.active)
                        .count();
                    Ok(index)
                },
                crate::workspace_config::LiveWorkspaceSaved::from_document,
            );
            crate::workspace_config::LiveWorkspaceSaved::wait(receipt)
        });
        cx.spawn_in(window, async move |shell, cx| {
            let opened = opened.await;
            _ = shell.update_in(cx, |shell, window, cx| {
                shell
                    .owner
                    .update(cx, |owner, cx| owner.finish_workspace_save(cx));
                let result = opened.map_err(anyhow::Error::msg).and_then(|saved| {
                    let workspace = shell
                        .owner
                        .update(cx, |owner, cx| owner.publish_workspace(saved, false, cx))
                        .ok_or_else(|| anyhow::anyhow!("Remote workspace unavailable"))?;
                    shell.mount_workspace(workspace, window, cx)?;
                    shell.workspace_mut(workspace).parked = None;
                    shell.select_workspace_id(workspace, window, cx);
                    shell.resume_terminal_in(workspace, &remote, entry, window, cx)
                });
                if let Err(error) = result {
                    shell.bar_error(format!("Resume host terminal: {error:#}"), cx);
                }
            });
        })
        .detach();
    }

    fn resume_terminal_in(
        &mut self,
        workspace: crate::WorkspaceId,
        agent: &RemoteAgentConfig,
        entry: gitterm_core::chats::ChatIndexEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        use gitterm_core::chats::ChatEntryResume;

        let codex = entry.backend == gitterm_core::chats::ChatBackend::Codex;
        let kind = entry.backend.label().to_string();
        let base = agent
            .session_commands
            .get(&kind)
            .map(String::as_str)
            .unwrap_or(&kind);
        let launch = gitterm_core::remote::launch::AgentSessionLaunch {
            cwd: entry.cwd.to_string_lossy().into_owned(),
            command: vec![
                "/bin/sh".into(),
                "-lc".into(),
                entry
                    .resume_command_with(base)
                    .map_err(anyhow::Error::msg)?,
            ],
            kind,
            env: vec![],
            cols: 120,
            rows: 32,
            adopt_codex_session_id: codex.then(|| entry.id.clone()),
            local_browser: false,
            ensure_workspace_docs: false,
            preparation: None,
        };
        self.start_remote_agent_session(workspace, launch, Some(entry), window, cx)
    }

    fn start_remote_agent_session(
        &mut self,
        workspace: crate::WorkspaceId,
        launch: gitterm_core::remote::launch::AgentSessionLaunch,
        resume: Option<gitterm_core::chats::ChatIndexEntry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.live_chat_enabled(cx),
            "Conversation resume not available in preview"
        );
        let host = cx
            .try_global::<crate::task_host::GpuiTaskHost>()
            .ok_or_else(|| anyhow::anyhow!("Live task host unavailable"))?;
        host.0
            .read(cx)
            .authorize_remote_session()
            .map_err(anyhow::Error::msg)?;
        let saved = self
            .owner
            .read(cx)
            .iced_workspace(workspace)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Remote workspace unavailable"))?;
        let Some(WorkspaceLocationConfig::RemoteAgent {
            remote_id,
            workspace_id,
            ..
        }) = self.remote_agent_location(&saved)
        else {
            anyhow::bail!("Remote workspace unavailable");
        };
        let remote = self
            .fresh_remote_launch_config(&remote_id, cx)
            .ok_or_else(|| anyhow::anyhow!("Remote agent configuration unavailable"))?;
        let kind = launch.kind.clone();
        let runtime_uid = self.workspace(workspace).runtime_uid;
        let chat_id = resume.as_ref().map(|entry| entry.id.clone());
        let client = self.remote.client.clone();
        let store = cx
            .try_global::<crate::workspace_config::LiveWorkspaces>()
            .map(|s| s.0.clone());
        let key = gitterm_core::park::Key {
            name: saved.name.clone(),
            dir: saved.dir.clone(),
        };
        let location = saved.location.clone();
        let kind_for_start = kind.clone();
        let remote_cwd = launch.cwd.clone();
        let catalog_backed = store
            .as_ref()
            .is_some_and(|store| store.uses_agent_catalog());
        let running_chats = self.remote.running_chats.clone();
        enum Start {
            RunningClaude,
            Attached(String),
            AdoptCodex(
                String,
                Box<gitterm_core::remote::launch::AgentSessionLaunch>,
            ),
        }
        cx.spawn_in(window, async move |shell, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let store = store.ok_or_else(|| "Live workspace store unavailable".to_string())?;
                    validate_remote_launch(&store, &key, &location)?;
                    if launch.adopt_codex_session_id.is_some() {
                        return Ok((remote, Start::AdoptCodex(workspace_id, Box::new(launch))));
                    }
                    if kind_for_start == "claude" && let Some(chat) = &chat_id {
                        match running_chats.lookup(client.as_ref(), &remote, chat) {
                            Ok(Some(_)) => return Ok((remote, Start::RunningClaude)),
                            Ok(None) => {},
                            Err(error) => return Err(error),
                        }
                    }
                    let result = if catalog_backed {
                        client.start_workspace_terminal(&remote, workspace_id, launch)
                    } else {
                        client.start_session(&remote, workspace_id, launch)
                    };
                    result.map(|id| (remote, Start::Attached(id)))
                })
                .await;
            let mut result = Some(result);
            loop {
                let wait = shell.update_in(cx, |shell, window, cx| {
                    // A closed/replaced workspace cannot receive this completion.
                    if !shell.workspaces.iter().any(|state| {
                        state.workspace.id == workspace
                            && state.runtime_uid == runtime_uid
                            && (state.on_bar() || state.parked.as_ref().is_some_and(|p| p.running))
                    }) {
                        return None;
                    }
                    if shell.owner.read(cx).workspace_save_pending {
                        let (finished, waiting) = tokio::sync::oneshot::channel();
                        let mut finished = Some(finished);
                        let subscription = cx.subscribe(&shell.owner,
                            move |_, _, _: &crate::owner::WorkspaceSaveFinished, _| {
                                if let Some(finished) = finished.take() {
                                    _ = finished.send(());
                                }
                            },
                        );
                        return Some((waiting, subscription));
                    }
                    let result = result.take()?;
                    match result {
                        Ok((remote, start)) => {
                            if matches!(start, Start::RunningClaude) {
                                if let Some(entry) = resume.clone() {
                                    eprintln!("[chats] {} is running on {}; opening its chat instead of a second process", entry.id, remote.id);
                                    let chat = gitterm_core::chats::ChatRef::new(Some(&remote.id), &entry.id);
                                    if let Err(error) = shell.resume_remote_indexed_chat(&chat, entry, crate::find_sidebar::ResumeMode::Chat, window, cx) {
                                        shell.owner.update(cx, |owner, cx| {
                                            owner.error = Some(format!("Resume chat: {error:#}"));
                                            cx.notify();
                                        });
                                    }
                                }
                                return None;
                            }
                            let owner_endpoint = remote.endpoint;
                            let Some(remote) = shell.fresh_remote_launch_config(&remote.id, cx)
                                .filter(|remote| remote.endpoint == owner_endpoint)
                            else {
                                shell.owner.update(cx, |owner, cx| {
                                    owner.error = Some("The original remote agent configuration is unavailable".into());
                                    cx.notify();
                                });
                                return None;
                            };
                            if shell.workspace(workspace).on_bar() {
                                shell.select_workspace_id(workspace, window, cx);
                            }
                            let mut label = kind.clone();
                            if let Some(first) = label.get_mut(0..1) {
                                first.make_ascii_uppercase();
                            }
                            label = format!("{label} @ {}", remote.name);
                            let catalog_session = match &start {
                                Start::Attached(id) if catalog_backed => Some(id.clone()),
                                _ => None,
                            };
                            let pane = match start {
                                Start::Attached(id) => shell.open_remote_attach_terminal(
                                    workspace,
                                    (remote, id),
                                    dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")),
                                    label,
                                    window,
                                    cx,
                                ),
                                Start::AdoptCodex(remote_workspace, launch) => {
                                    let uid = crate::terminal_setup::fresh_terminal_uid();
                                    let mut tab = crate::chat::resume::tab(
                                        Path::new(&launch.cwd), uid.clone(),
                                        launch.adopt_codex_session_id.as_ref().filter(|id| !id.is_empty()).cloned(),
                                    );
                                    tab.tab_kind = None;
                                    tab.startup_command = launch.command.last().cloned();
                                    let terminal = crate::terminal_setup::remote_pty(
                                        gitterm_terminal::AgentTerminalSource::Start {
                                            workspace: remote_workspace,
                                            catalog_workspace: catalog_backed,
                                            launch,
                                            terminal_uid: uid,
                                            reattach: false,
                                        },
                                        remote,
                                        shell.remote.client.clone(),
                                    );
                                    shell.mount_remote_terminal(workspace, tab, terminal, label, window, cx)
                                }
                                Start::RunningClaude => unreachable!(),
                            };
                            if let Some(pane) = pane {
                                pane.update(cx, |pane, _| {
                                    pane.chat_session_id = resume.as_ref().map(|e| e.id.clone());
                                    if let Some(id) = catalog_session {
                                        use gitterm_core::{remote::catalog::CATALOG_TERMINAL_SESSION, workspace_config::WorkspaceTabConfig};
                                        pane.terminal_saved_dir = Some(PathBuf::from(&remote_cwd));
                                        pane.imported_tab = Some(WorkspaceTabConfig {
                                            extra: [(CATALOG_TERMINAL_SESSION.into(), id.clone().into())].into_iter().collect(),
                                            dir: remote_cwd.clone(),
                                            repo_dir: None,
                                            startup_command: None,
                                            tab_kind: None,
                                            agent_config: None,
                                            chat_session_id: pane.chat_session_id.clone(),
                                            task_id: None,
                                            task_session_id: None,
                                            worker_shutdown_refused: false,
                                            session_uid: pane.session.as_ref().map(|target| target.session_uid.clone()),
                                        });
                                    }
                                });
                                shell.persist_remote_tabs(workspace, cx);
                            }
                        }
                        Err(error) => shell.owner.update(cx, |owner, cx| {
                            owner.error = Some(format!("Could not start remote session: {error}"));
                            cx.notify();
                        }),
                    }
                    None
                }).ok().flatten();
                let Some((waiting, _subscription)) = wait else { break };
                if waiting.await.is_err() {
                    break;
                }
            }
        })
        .detach();
        Ok(())
    }

    pub(crate) fn restore_remote_terminals(
        &mut self,
        workspace: crate::WorkspaceId,
        saved: &gitterm_core::workspace_config::WorkspaceConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use gitterm_core::remote::config::WorkspaceLocationConfig;
        if !self.live_chat_enabled(cx) {
            return;
        }
        let check_local = !matches!(
            self.remote_agent_location(saved),
            Some(WorkspaceLocationConfig::RemoteAgent { .. }),
        );
        let paths: Vec<PathBuf> = saved
            .tabs
            .iter()
            .filter(|tab| check_local && tab.startup_command.is_none())
            .map(|tab| PathBuf::from(&tab.dir))
            .collect();
        if paths.is_empty() {
            self.restore_remote_terminals_with_folders(
                workspace,
                saved,
                &Default::default(),
                window,
                cx,
            );
            return;
        }
        let query = crate::content::client::FolderQuery::for_app(cx);
        let saved = saved.clone();
        cx.spawn_in(window, async move |shell, cx| {
            let folders = match query {
                Ok(query) => query.read(paths, None).await.unwrap_or_default(),
                Err(_) => Default::default(),
            };
            _ = shell.update_in(cx, |shell, window, cx| {
                if shell
                    .owner
                    .read(cx)
                    .iced_workspace(workspace)
                    .is_some_and(|current| {
                        current.tabs == saved.tabs && current.location == saved.location
                    })
                {
                    shell.restore_remote_terminals_with_folders(
                        workspace, &saved, &folders, window, cx,
                    );
                }
            });
        })
        .detach();
    }

    fn restore_remote_terminals_with_folders(
        &mut self,
        workspace: crate::WorkspaceId,
        saved: &gitterm_core::workspace_config::WorkspaceConfig,
        folders: &std::collections::HashMap<
            PathBuf,
            gitterm_core::remote::protocol::v6::FolderFact,
        >,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use gitterm_core::remote::{config::WorkspaceLocationConfig, launch};
        if !self.live_chat_enabled(cx) {
            return;
        }
        let Some(host) = cx
            .try_global::<crate::task_host::GpuiTaskHost>()
            .map(|h| h.0.clone())
        else {
            return;
        };
        let location = self.remote_agent_location(saved);
        let remote_agent = matches!(location, Some(WorkspaceLocationConfig::RemoteAgent { .. }));
        let configured = location.and_then(|location| {
            let WorkspaceLocationConfig::RemoteAgent {
                remote_id,
                workspace_id,
                ..
            } = location
            else {
                return None;
            };
            let remote = self.fresh_remote_launch_config(&remote_id, cx)?;
            Some((remote, workspace_id))
        });
        let imported = self.owner.read(cx).iced_sessions(workspace);
        let sessions = self.workspace(workspace).sessions.clone();
        for session in sessions {
            let pane = self.workspace(workspace).panes[&crate::session_pane_id(session.id)].clone();
            if pane.read(cx).session.is_some() {
                continue;
            }
            let Some(index) = imported.iter().position(|s| s.id == session.id) else {
                continue;
            };
            let Some(tab) = saved.tabs.get(index) else {
                continue;
            };
            let mut tab = tab.clone();
            let catalog_session = if remote_agent {
                tab.extra
                    .get(gitterm_core::remote::catalog::CATALOG_TERMINAL_SESSION)
                    .and_then(serde_json::Value::as_str)
                    .zip(configured.as_ref())
                    .map(|(id, (remote, _))| (remote.clone(), id.to_owned()))
            } else {
                None
            };
            pane.update(cx, |pane, _| pane.imported_tab = Some(tab.clone()));
            if let Some(config) = &saved.remote_session
                && let Some(command) = &tab.startup_command
                && command.starts_with("exec ssh -t -i ")
                && command.contains(
                    launch::shell_quote(&format!(
                        "SESSION={};",
                        launch::shell_quote(&claude_session_name(&config.session_name)),
                    ))
                    .trim_end_matches('\''),
                )
            {
                // Old Claude bridge commands can create a new remote process.
                // Preserve the saved row and keep it inert.
                let notice = "Open Claude through the remote agent to start a chat. This SSH tab is read-only.";
                if !matches!(&pane.read(cx).content, crate::pane::PaneContent::Error(message) if message == notice)
                {
                    pane.update(cx, |pane, cx| {
                        pane.replace_dictation_destination(
                            crate::pane::PaneContent::Error(notice.into()),
                            cx,
                        );
                        cx.notify();
                    });
                }
                continue;
            }
            if (remote_agent && tab.startup_command.is_none() && catalog_session.is_none())
                || (!remote_agent
                    && tab.tab_kind.as_deref() == Some("agent")
                    && tab.agent_config.is_some())
            {
                continue;
            }
            let saved_dir = PathBuf::from(&tab.dir);
            let is_local_shell = if !remote_agent && tab.startup_command.is_none() {
                let Some(is_directory) = folders.get(&saved_dir).and_then(|fact| fact.is_directory)
                else {
                    continue;
                };
                is_directory
            } else {
                false
            };
            let remote_display_cwd = || launch::attach_cwd(true, &saved_dir, dirs::home_dir());
            let result = if let Some((remote, id)) = catalog_session {
                let terminal = crate::terminal_setup::remote_pty(
                    gitterm_terminal::AgentTerminalSource::Attach {
                        session_id: id,
                        stop_on_close: true,
                    },
                    remote,
                    self.remote.client.clone(),
                );
                host.update(cx, |host, cx| {
                    host.open_remote_terminal(&tab, remote_display_cwd(), terminal, cx)
                })
            } else if is_local_shell {
                host.update(cx, |host, cx| {
                    host.open_live_terminal(&saved.name, &tab, true, cx)
                })
            } else {
                let agent_uid = tab
                    .session_uid
                    .as_ref()
                    .is_some_and(|uid| uid.starts_with("remote-") || uid.starts_with("pty-"));
                let uid = tab.session_uid.get_or_insert_with(|| {
                    let workspace = &self.workspace(workspace).workspace.layout_key;
                    let key = format!("{workspace}:remote-terminal:{index}");
                    format!(
                        "remote-{:016x}",
                        crate::layout::stable_path_hash(Path::new(&key))
                    )
                });
                let terminal = configured
                    .as_ref()
                    .ok_or_else(|| {
                        "Configure a GitTerm agent for this host to restore its terminals"
                            .to_owned()
                    })
                    .and_then(|(remote, remote_workspace)| {
                        saved_remote_terminal_source(
                            saved,
                            (remote, self.remote.client.clone()),
                            remote_workspace,
                            uid,
                            tab.startup_command.as_deref(),
                            tab.chat_session_id.as_deref(),
                            &tab.dir,
                        )
                    });
                terminal.and_then(|mut terminal| {
                    if let gitterm_terminal::AgentTerminalSource::Start { reattach, .. } =
                        &mut terminal.source
                    {
                        *reattach = agent_uid;
                    }
                    host.update(cx, |host, cx| {
                        host.open_remote_terminal(&tab, remote_display_cwd(), terminal, cx)
                    })
                })
            };
            match result {
                Ok(launched) => {
                    if let Some(view) =
                        host.update(cx, |host, _| host.take_terminal(&launched.session_id))
                    {
                        self.adopt_terminal_view(&pane, view, launched.target, window, cx);
                        pane.update(cx, |pane, cx| {
                            pane.terminal_cwd = Some(launched.cwd);
                            pane.terminal_saved_dir = Some(saved_dir);
                            pane.exited = false;
                            pane.startup_command = launched.startup_command;
                            pane.chat_session_id = launched.chat_session_id;
                            if let Some(config) = &saved.remote_session {
                                pane.title = launch::tab_title(
                                    &launch::RemoteSessionDefinition::from(config),
                                    pane.startup_command.as_deref(),
                                );
                            }
                            cx.notify();
                        });
                    }
                }
                Err(error) => pane.update(cx, |pane, cx| {
                    let mut target = crate::sessions::fresh_target();
                    if let Some(uid) = tab.session_uid {
                        target.session_uid = uid;
                    }
                    pane.session = Some(target);
                    pane.startup_command = tab.startup_command;
                    pane.chat_session_id = tab.chat_session_id;
                    pane.terminal_saved_dir = Some(saved_dir);
                    pane.exited = true;
                    pane.replace_dictation_destination(
                        crate::pane::PaneContent::Error(format!(
                            "Restore remote terminal: {error}"
                        )),
                        cx,
                    );
                    cx.notify();
                }),
            }
        }
    }

    /// Iced's remote-content Refresh: reload the host's tmux sessions.
    pub(crate) fn refresh_remote_sessions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.active_remote_session(cx) else {
            self.remote.sessions = RemoteSessions {
                loading: false,
                sessions: vec![],
                error: Some("Select a remote workspace to refresh sessions".into()),
            };
            cx.notify();
            return;
        };
        let host = RemoteHostConfig::from_session(&session);
        self.remote.sessions.loading = true;
        self.remote.sessions.error = None;
        let client = self.remote.client.clone();
        cx.spawn_in(window, async move |shell, cx| {
            let snapshot = cx
                .background_executor()
                .spawn(async move { client.list_sessions(&host) })
                .await;
            _ = shell.update(cx, |shell, cx| {
                let sessions = &mut shell.remote.sessions;
                sessions.loading = false;
                if let Some(error) = snapshot.error {
                    sessions.sessions.clear();
                    sessions.error = Some(format!("{}: {}", snapshot.host_name, error));
                } else {
                    sessions.sessions = snapshot.sessions;
                    sessions.error = None;
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Iced's legacy remote workspace home, or None for any other workspace.
    pub(crate) fn remote_session_home(
        &self,
        cx: &Context<Self>,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        let session = self.active_remote_session(cx)?;
        let name = self.active(cx).workspace.name.clone();
        let p = Palette::current(cx);
        let runtime = |name: &str| {
            self.remote
                .sessions
                .sessions
                .iter()
                .find(|s| s.name == name)
        };
        let main = runtime(&session.session_name);
        let codex = runtime(&codex_session_name(&session.session_name));
        let claude = runtime(&claude_session_name(&session.session_name));
        let line = |text: String, color: u32, size: f32| {
            div().text_size(px(size)).text_color(rgb(color)).child(text)
        };
        let terminal_button = |id: &'static str, label: &'static str, enabled: bool, kind| {
            Button::new(id)
                .debug_selector(move || id.into())
                .ghost()
                .small()
                .label(label)
                .disabled(!enabled)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_remote_session_terminal(kind, window, cx)
                }))
        };
        let mut detail = div()
            .flex()
            .flex_col()
            .gap(px(3.))
            .p(px(10.))
            .rounded(px(6.))
            .border_1()
            .border_color(rgb(p.border))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(div().flex_1().child(session.label.clone()))
                    .child(
                        line(session_status(main), p.subtext0, 10.)
                            .debug_selector(|| "remote-session-status".into()),
                    ),
            )
            .child(line(session.host_name.clone(), p.subtext0, 11.))
            .child(line(session.remote_dir.clone(), p.subtext0, 11.))
            .child(line(session.session_name.clone(), p.muted, 10.));
        if let Some(entry) = main {
            detail = detail.child(line(format!("windows: {}", entry.windows), p.muted, 10.));
        }
        if let Some(command) = &session.codex_command {
            detail = detail.child(line(
                format!("Codex {} - {command}", session_status(codex)),
                p.muted,
                10.,
            ));
        }
        if let Some(command) = &session.claude_command {
            detail = detail.child(line(
                format!("Claude {} - {command}", session_status(claude)),
                p.muted,
                10.,
            ));
        }
        let mut home = div()
            .id("remote-session-home")
            .debug_selector(|| "remote-session-home".into())
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .gap(px(12.))
            .p(px(24.))
            .child(line(name, p.text, 18.))
            .child(line(session.remote_dir.clone(), p.subtext0, 13.))
            .child(line(session.ssh_target.clone(), p.subtext0, 12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        Button::new("remote-session-refresh")
                            .debug_selector(|| "remote-session-refresh".into())
                            .ghost()
                            .small()
                            .label("Refresh")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.refresh_remote_sessions(window, cx)
                            })),
                    )
                    .child(terminal_button(
                        "remote-session-shell",
                        "Shell",
                        true,
                        gitterm_core::remote::launch::SessionKind::Shell,
                    ))
                    .child(terminal_button(
                        "remote-session-codex",
                        "Codex",
                        session.codex_command.is_some(),
                        gitterm_core::remote::launch::SessionKind::Codex,
                    ))
                    .child(terminal_button(
                        "remote-session-claude",
                        "Claude",
                        session.claude_command.is_some(),
                        gitterm_core::remote::launch::SessionKind::Claude,
                    )),
            )
            .child(detail);
        if self.remote.sessions.loading {
            home = home.child(line("Loading remote sessions...".into(), p.subtext0, 12.));
        }
        if let Some(error) = &self.remote.sessions.error {
            home = home.child(
                line(error.clone(), p.red, 12.).debug_selector(|| "remote-session-error".into()),
            );
        }
        Some(home)
    }

    /// Overlays above every other sheet: the picker, then the connect form.
    pub(crate) fn remote_overlays(&self) -> Vec<gpui::AnyView> {
        self.folder_picker()
            .map(|p| p.clone().into())
            .into_iter()
            .chain(self.connect_form().map(|f| f.clone().into()))
            .chain(self.phone_panel().map(|p| p.clone().into()))
            .collect()
    }
}

#[cfg(test)]
mod connect_tests {
    use super::*;

    #[test]
    fn golive19_remote_tab_save_rejects_changed_identity_without_overwrite() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("workspaces.json");
        let bytes = br#"{"active_workspace":0,"workspaces":[{"name":"Placeholder","abbrev":"PH","dir":"/srv/root","color":"blue","location":{"kind":"remote_agent","remote_id":"placeholder","workspace_id":"placeholder-workspace","root":"/srv/root"},"tabs":[]}]}"#;
        std::fs::write(&path, bytes).unwrap();
        let store = gitterm_core::desktop_store::DesktopStore::open(root.path()).unwrap();
        let result = save_remote_tabs(
            &store,
            RemoteTabSave {
                binding: None,
                key: gitterm_core::park::Key {
                    name: "Placeholder".into(),
                    dir: "/srv/root".into(),
                },
                location: None,
                tabs: vec![],
                active_tab: None,
            },
        );
        assert!(
            result
                .map(drop)
                .unwrap_err()
                .contains("changed before saving")
        );
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn obsolete_handshake_cannot_replace_a_newer_connection() {
        let mut state = RemoteState::default();
        let startup = state.begin_connection("mini");
        let retry = state.begin_connection("mini");
        let connected = Connection::Connected {
            capabilities: vec!["phone".into()],
        };
        assert!(state.finish_connection("mini", retry, connected.clone()));
        assert!(!state.finish_connection("mini", startup, Connection::Unreachable));
        assert_eq!(state.connections.get("mini"), Some(&connected));
        let other = state.begin_connection("other");
        assert!(state.finish_connection("other", other, Connection::Unreachable));
        assert_eq!(state.connections.get("mini"), Some(&connected));
        let newer = state.begin_connection("mini");
        assert!(!state.finish_connection("mini", retry, connected));
        assert!(state.finish_connection("mini", newer, Connection::Unreachable));
    }
}

#[cfg(test)]
mod parity_live_controls_tests {
    use super::*;
    use crate::remote_shell_tests::{FakeRemote, Fixture, click, draw, fixture, snapshot};
    use gitterm_core::remote::{
        client::RemoteAgentHandshake,
        phone_panel::{PairedPhoneInfo, PhonePairing},
        source::SourceDirListing,
        ssh_sessions::RemoteSessionsSnapshot,
    };
    use gpui::{TestAppContext, VisualTestContext};
    use std::sync::Mutex;

    struct Phones {
        reads: Arc<FakeRemote>,
        calls: Mutex<Vec<&'static str>>,
    }
    impl RemoteClient for Phones {
        fn handshake(&self, r: &RemoteAgentConfig) -> Result<RemoteAgentHandshake, String> {
            self.reads.handshake(r)
        }
        fn list_dir(&self, r: &RemoteAgentConfig, dir: String) -> SourceDirListing {
            self.reads.list_dir(r, dir)
        }
        fn list_sessions(&self, r: &RemoteHostConfig) -> RemoteSessionsSnapshot {
            self.reads.list_sessions(r)
        }
        fn list_phones(&self, _: &RemoteAgentConfig) -> Result<Vec<PairedPhoneInfo>, String> {
            self.calls.lock().unwrap().push("list");
            Ok(vec![])
        }
        fn create_phone_pairing(
            &self,
            _: &RemoteAgentConfig,
            device_name: String,
            scope: String,
        ) -> Result<PhonePairing, String> {
            assert_eq!(device_name, "iPhone");
            assert_eq!(scope, "view");
            self.calls.lock().unwrap().push("create");
            Ok(PhonePairing {
                pairing_url: "http://fixture.invalid/pair#placeholder".into(),
                short_code: "ABCD-EFGH".into(),
                scope,
                expires_unix_secs: 2000,
            })
        }
        fn revoke_phone(&self, _: &RemoteAgentConfig, id: String) -> Result<bool, String> {
            assert_eq!(id, "placeholder");
            self.calls.lock().unwrap().push("revoke");
            Ok(true)
        }
    }
    fn enable(f: &Fixture, cx: &mut VisualTestContext) {
        let root = f.iced();
        cx.update(|_, cx| {
            cx.set_global(crate::workspace_config::LiveWorkspaces(
                gitterm_core::desktop_store::DesktopStore::open(&root).unwrap(),
            ));
            let services = ServiceContext::production(&root, "parity-test")
                .unwrap()
                .for_gpui_live();
            crate::chat::policy::install_live(services, cx).unwrap();
        });
    }
    fn settle(f: &Fixture, cx: &mut VisualTestContext) {
        // DesktopStore owns an OS thread; yield until its acknowledgement lands.
        for _ in 0..1000 {
            draw(cx);
            if !f
                .shell
                .read_with(cx, |s, cx| s.owner.read(cx).workspace_save_pending)
            {
                return;
            }
            std::thread::yield_now();
        }
        panic!("workspace acknowledgement did not arrive");
    }
    fn disk(f: &Fixture) -> gitterm_core::workspace_config::WorkspacesFile {
        serde_json::from_slice(&std::fs::read(f.iced().join("workspaces.json")).unwrap()).unwrap()
    }

    #[gpui::test]
    fn tru274_review_f2_live_park_return_finishes_before_selection(cx: &mut TestAppContext) {
        let _cleanup = crate::test_app::Cleanup::new(cx);
        let (f, cx) = fixture(cx);
        enable(&f, cx);
        f.shell.update_in(cx, |s, window, cx| {
            s.folder_picker_outcome(
                &FolderPickerOutcome::Confirm {
                    purpose: FolderPickerPurpose::OpenFolder,
                    remote_id: Some("mini".into()),
                    dir: "/srv/placeholder".into(),
                },
                window,
                cx,
            )
        });
        settle(&f, cx);
        let id = f.shell.read_with(cx, |s, cx| s.active(cx).workspace.id);
        let panes = f.shell.read_with(cx, |s, cx| s.active(cx).panes.clone());
        f.shell.update_in(cx, |s, window, cx| {
            let target = s.active(cx).park_target(cx);
            s.park_workspace(&target, gitterm_core::park::Mode::KeepRunning, window, cx);
        });
        settle(&f, cx);
        f.shell.update_in(cx, |s, window, cx| {
            assert_ne!(s.active_workspace(cx), Some(id));
            s.select_workspace_id(id, window, cx);
            assert_ne!(
                s.active_workspace(cx),
                Some(id),
                "selection must wait for the persisted return"
            );
        });
        settle(&f, cx);
        let store = cx.read(|cx| {
            cx.global::<crate::workspace_config::LiveWorkspaces>()
                .0
                .clone()
        });
        store.drain().wait().unwrap();
        let saved = disk(&f);
        assert_eq!(
            saved.workspaces[saved.active_workspace].dir,
            "/srv/placeholder"
        );
        assert!(saved.workspaces[saved.active_workspace].active);
        f.shell.read_with(cx, |s, cx| {
            assert_eq!(s.active_workspace(cx), Some(id));
            assert!(s.active(cx).on_bar());
            assert_eq!(s.active(cx).panes, panes);
            assert!(
                s.owner.read(cx).error.is_none(),
                "{:?}",
                s.owner.read(cx).error
            );
        });
    }

    #[gpui::test]
    fn parity_live_remote_folder_picker_creates_and_opens_browser(cx: &mut TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        let (f, cx) = fixture(cx);
        enable(&f, cx);
        f.shell.update_in(cx, |s, window, cx| {
            s.open_folder_picker(
                FolderPickerPurpose::NewWorkspace,
                Some("mini".into()),
                window,
                cx,
            )
        });
        draw(cx);
        click("folder-picker-confirm", cx);
        settle(&f, cx);
        let file = disk(&f);
        let remote = file
            .workspaces
            .iter()
            .find(|w| w.name == "Mini:fixture")
            .unwrap();
        assert_eq!(remote.dir, "/home/fixture");
        assert_eq!(remote.tabs.len(), 1);
        assert_eq!(remote.tabs[0].dir, "/home/fixture");
        assert!(remote.tabs[0].startup_command.is_none());
        f.shell.update_in(cx, |s, window, cx| {
            let workspace = s.active(cx).workspace.id;
            let id = crate::data::SessionId::fixture(u64::MAX - 7);
            let pane_id = crate::session_pane_id(id);
            let pane = cx.new(|cx| {
                crate::pane::Pane::new(
                    pane_id.clone(),
                    "Ephemeral".into(),
                    crate::pane::PaneKind::IcedSession("placeholder".into()),
                    workspace,
                    s.data.clone(),
                    window,
                    cx,
                )
            });
            let state = s
                .workspaces
                .iter_mut()
                .find(|w| w.workspace.id == workspace)
                .expect("mounted workspace");
            state.sessions.push(crate::data::Session {
                id,
                title: "Ephemeral".into(),
                kind: crate::data::SessionKind::Terminal,
            });
            state.panes.insert(pane_id, pane);
        });
        f.shell.update_in(cx, |s, window, cx| {
            s.folder_picker_outcome(
                &FolderPickerOutcome::Confirm {
                    purpose: FolderPickerPurpose::OpenFolder,
                    remote_id: Some("mini".into()),
                    dir: "/home/fixture/code".into(),
                },
                window,
                cx,
            )
        });
        settle(&f, cx);
        let file = disk(&f);
        let remote = file
            .workspaces
            .iter()
            .find(|w| w.name == "Mini:fixture")
            .unwrap();
        assert_eq!(remote.tabs.len(), 2);
        assert_eq!(remote.active_tab, Some(1));
        assert_eq!(remote.tabs[1].dir, "/home/fixture/code");
        assert_eq!(remote.tabs[1].repo_dir.as_deref(), Some("/home/fixture"));
        f.shell.read_with(cx, |s, cx| {
            assert!(
                s.owner.read(cx).error.is_none(),
                "{:?}",
                s.owner.read(cx).error
            );
            let active = s.active(cx);
            assert_eq!(active.sessions.len(), 3);
            assert!(active.sessions.iter().any(|s| s.title == "Ephemeral"));
            assert_eq!(active.active_session, active.sessions.last().map(|s| s.id));
        });
    }

    #[gpui::test]
    fn parity_live_remote_folder_machine_identity_is_not_a_path(cx: &mut TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        let (f, cx) = fixture(cx);
        let path = f.iced().join("remote-agents.json");
        let mut remotes: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        remotes["remote_agents"].as_array_mut().unwrap().push(serde_json::json!({"id":"second","name":"Second","endpoint":"http://127.0.0.1:9","auth":{"type":"token","token_ref":"env:PLACEHOLDER_UNSET"}}));
        std::fs::write(path, serde_json::to_vec(&remotes).unwrap()).unwrap();
        enable(&f, cx);
        let mut ids = Vec::new();
        for remote in ["mini", "second"] {
            f.shell.update_in(cx, |s, window, cx| {
                s.folder_picker_outcome(
                    &FolderPickerOutcome::Confirm {
                        purpose: FolderPickerPurpose::OpenFolder,
                        remote_id: Some(remote.into()),
                        dir: "/srv/project".into(),
                    },
                    window,
                    cx,
                )
            });
            settle(&f, cx);
            f.shell.read_with(cx, |s, cx| {
                let id = s.active(cx).workspace.id;
                ids.push(id);
                assert_eq!(
                    crate::workspace_config::workspace_remote_id(
                        s.owner.read(cx).iced_workspace(id).unwrap()
                    )
                    .as_deref(),
                    Some(remote)
                );
                assert!(s.owner.read(cx).error.is_none());
            });
        }
        assert_ne!(ids[0], ids[1]);
        let file = disk(&f);
        assert_eq!(
            file.workspaces
                .iter()
                .filter(|w| w.name == "project")
                .count(),
            2
        );
    }

    #[gpui::test]
    fn parity_live_remote_folder_reopens_running_and_stopped_parks_once(cx: &mut TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        let (f, cx) = fixture(cx);
        enable(&f, cx);
        f.shell.update_in(cx, |s, window, cx| {
            s.folder_picker_outcome(
                &FolderPickerOutcome::Confirm {
                    purpose: FolderPickerPurpose::OpenFolder,
                    remote_id: Some("mini".into()),
                    dir: "/srv/project".into(),
                },
                window,
                cx,
            )
        });
        settle(&f, cx);
        let workspace = f.shell.read_with(cx, |s, cx| s.active(cx).workspace.id);
        for running in [true, false] {
            let store = cx.read(|cx| {
                cx.global::<crate::workspace_config::LiveWorkspaces>()
                    .0
                    .clone()
            });
            let saved = store
                .transact_workspaces_with(
                    |file| {
                        let (index, workspace) = file
                            .workspaces
                            .iter_mut()
                            .enumerate()
                            .find(|(_, w)| w.name == "project")
                            .unwrap();
                        workspace.active = false;
                        workspace.parked = Some(gitterm_core::workspace_config::ParkedInfo {
                            note: "placeholder".into(),
                            parked_at: "2026-01-01T00:00:00Z".into(),
                        });
                        Ok(index)
                    },
                    crate::workspace_config::LiveWorkspaceSaved::from_document,
                )
                .wait()
                .unwrap();
            f.shell.update_in(cx, |s, window, cx| {
                s.owner.update(cx, |owner, cx| {
                    owner.publish_workspace(saved, false, cx);
                    if !running {
                        owner.stopped_workspaces.insert(workspace);
                    }
                });
                s.workspaces
                    .iter_mut()
                    .find(|w| w.workspace.id == workspace)
                    .unwrap()
                    .parked = Some(crate::park::Parked {
                    info: gitterm_core::park::Info::new(
                        "placeholder",
                        "2026-01-01T00:00:00Z".into(),
                    ),
                    running,
                    done: false,
                });
                s.select_workspace(0, window, cx);
                s.folder_picker_outcome(
                    &FolderPickerOutcome::Confirm {
                        purpose: FolderPickerPurpose::OpenFolder,
                        remote_id: Some("mini".into()),
                        dir: "/srv/project/sub".into(),
                    },
                    window,
                    cx,
                );
            });
            settle(&f, cx);
            let file = disk(&f);
            let saved = file
                .workspaces
                .iter()
                .find(|w| w.name == "project")
                .unwrap();
            assert_eq!(saved.tabs.len(), if running { 2 } else { 1 });
            assert!(saved.active && saved.parked.is_none());
            f.shell.read_with(cx, |s, cx| {
                assert_eq!(s.active(cx).workspace.id, workspace);
                assert!(s.active(cx).parked.is_none());
                assert!(!s.owner.read(cx).stopped_workspaces.contains(&workspace));
                assert!(
                    s.owner.read(cx).error.is_none(),
                    "{:?}",
                    s.owner.read(cx).error
                );
            });
        }
    }

    #[gpui::test]
    fn parity_live_phone_pair_revoke_qr_and_closed_panel_reply(cx: &mut TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        let (f, cx) = fixture(cx);
        enable(&f, cx);
        let before = snapshot(&f.iced());
        let client = Arc::new(Phones {
            reads: f.fake.clone(),
            calls: Mutex::new(vec![]),
        });
        f.shell.update_in(cx, |s, window, cx| {
            s.set_remote_client(client.clone());
            s.open_phone_panel("agent:mini", window, cx);
        });
        draw(cx);
        click("phone-create", cx);
        assert!(cx.debug_bounds("phone-pairing-qr").is_some());
        f.shell.update(cx, |s, cx| {
            s.phone_panel_call(
                |panel, resolve| panel.revoke("placeholder".into(), resolve),
                cx,
            )
        });
        draw(cx);
        assert_eq!(
            *client.calls.lock().unwrap(),
            ["list", "create", "revoke", "list"]
        );
        // Finish the old create only after its originating panel was replaced.
        f.shell.update_in(cx, |s, window, cx| {
            s.phone_panel_call(|panel, resolve| panel.create(resolve), cx);
            s.open_phone_panel("agent:mini", window, cx);
        });
        draw(cx);
        f.shell.read_with(cx, |s, cx| {
            assert!(s.phone_panel().unwrap().read(cx).panel.pairing.is_none())
        });
        assert!(cx.debug_bounds("phone-pairing-qr").is_none());
        let panel = f
            .shell
            .read_with(cx, |s, _| s.phone_panel().unwrap().clone());
        panel.update(cx, |panel, cx| {
            let stale = panel.list_generation;
            panel.list_generation += 1;
            panel.phones_loaded_at(panel.list_generation, "mini", Ok(vec![]), cx);
            panel.phones_loaded_at(stale, "mini", Err("obsolete placeholder reply".into()), cx);
            assert!(panel.panel.error.is_none());
        });
        assert_eq!(snapshot(&f.iced()), before); // pairings live only on the agent.
    }

    #[gpui::test]
    fn parity_preview_refuses_all_three_writes_before_client_or_store(cx: &mut TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        let (f, cx) = fixture(cx);
        let before = snapshot(&f.iced());
        let client = Arc::new(Phones {
            reads: f.fake.clone(),
            calls: Mutex::new(vec![]),
        });
        f.shell.update_in(cx, |s, window, cx| {
            s.set_remote_client(client.clone());
            s.folder_picker_outcome(
                &FolderPickerOutcome::Confirm {
                    purpose: FolderPickerPurpose::NewWorkspace,
                    remote_id: Some("mini".into()),
                    dir: "/srv/placeholder".into(),
                },
                window,
                cx,
            );
        });
        f.shell.read_with(cx, |s, cx| {
            assert!(
                s.owner
                    .read(cx)
                    .error
                    .as_deref()
                    .unwrap()
                    .contains("not available in preview")
            )
        });
        f.shell.update_in(cx, |s, window, cx| {
            s.open_phone_panel("agent:mini", window, cx)
        });
        draw(cx);
        click("phone-create", cx);
        f.shell.update(cx, |s, cx| {
            s.phone_panel_call(|p, r| p.revoke("placeholder".into(), r), cx)
        });
        draw(cx);
        assert_eq!(*client.calls.lock().unwrap(), ["list"]);
        f.shell.update(cx, |s, cx| {
            s.usage_intent(
                crate::usage::UsageIntent::PinChanged(Some(
                    gitterm_core::plan_limits::RoutingPin {
                        provider: gitterm_core::plan_limits::Provider::Codex,
                        until: 2000,
                    },
                )),
                cx,
            )
        });
        f.shell.read_with(cx, |s, cx| {
            assert!(
                s.owner
                    .read(cx)
                    .error
                    .as_deref()
                    .unwrap()
                    .contains("not available in preview")
            )
        });
        assert_eq!(snapshot(&f.iced()), before);
    }
}

#[cfg(test)]
mod parity_tests {
    use super::*;
    use crate::remote_shell_tests::{FakeRemote, draw, fixture};
    use gitterm_core::remote::{
        client::RemoteAgentHandshake, phone_panel::PairedPhoneInfo, source::SourceDirListing,
        ssh_sessions::RemoteSessionsSnapshot,
    };
    use gpui::TestAppContext;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[derive(Default)]
    struct Flaky {
        fail: AtomicBool,
        attempts: AtomicUsize,
        reads: FakeRemote,
    }
    impl RemoteClient for Flaky {
        fn handshake(&self, r: &RemoteAgentConfig) -> Result<RemoteAgentHandshake, String> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            if self.fail.load(Ordering::SeqCst) {
                Err("fixture Mac is offline".into())
            } else {
                self.reads.handshake(r)
            }
        }
        fn list_dir(&self, r: &RemoteAgentConfig, d: String) -> SourceDirListing {
            self.reads.list_dir(r, d)
        }
        fn list_sessions(&self, h: &RemoteHostConfig) -> RemoteSessionsSnapshot {
            self.reads.list_sessions(h)
        }
        fn list_phones(&self, r: &RemoteAgentConfig) -> Result<Vec<PairedPhoneInfo>, String> {
            self.reads.list_phones(r)
        }
    }
    fn settle(
        f: &crate::remote_shell_tests::Fixture,
        attempts: usize,
        fake: &Flaky,
        cx: &mut gpui::VisualTestContext,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            draw(cx);
            if fake.attempts.load(Ordering::SeqCst) >= attempts
                && f.shell.read_with(cx, |s, _| {
                    !matches!(
                        s.remote.connections.get("mini"),
                        Some(Connection::Connecting)
                    )
                })
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "remote trigger did not retry"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(fake.attempts.load(Ordering::SeqCst), attempts);
    }
    #[gpui::test]
    fn connection_event_connects_remotes_independently_of_saved_facts(cx: &mut TestAppContext) {
        let _app = crate::test_app::Cleanup::new(cx);
        let (f, cx) = fixture(cx);
        cx.run_until_parked();
        let fake = Arc::new(Flaky::default());
        let before = f.shell.update(cx, |shell, cx| {
            shell.set_remote_client(fake.clone());
            shell.remote.connections.remove("mini");
            let before = shell.saved_facts.shared_snapshot();
            shell.refresh_saved_facts(cx);
            before
        });
        draw(cx);
        assert_eq!(fake.attempts.load(Ordering::SeqCst), 0);
        f.shell.update(cx, |shell, cx| shell.connect_remotes(cx));
        settle(&f, 1, &fake, cx);
        f.shell.read_with(cx, |shell, _| {
            assert!(
                Arc::ptr_eq(&before, &shell.saved_facts.shared_snapshot()),
                "unchanged facts must retain their snapshot"
            );
            assert!(matches!(
                shell.remote.connections.get("mini"),
                Some(Connection::Connected { .. })
            ));
        });
    }

    #[gpui::test]
    fn tru274_row94_workspace_select_retries_offline_mac_and_suppresses_connected(
        cx: &mut TestAppContext,
    ) {
        workspace_selection_retry(false, cx);
    }

    #[gpui::test]
    fn tru274_review_f6_same_remote_workspace_selection_does_not_retry(cx: &mut TestAppContext) {
        workspace_selection_retry(true, cx);
    }

    fn workspace_selection_retry(reselect: bool, cx: &mut TestAppContext) {
        let _app = crate::test_app::Cleanup::new(cx);
        let (f, cx) = fixture(cx);
        let fake = Arc::new(Flaky::default());
        fake.fail.store(true, Ordering::SeqCst);
        let source = f.iced();
        let mut file: gitterm_core::workspace_config::WorkspacesFile =
            serde_json::from_slice(&std::fs::read(source.join("workspaces.json")).unwrap())
                .unwrap();
        file.workspaces[1].remote_session = None;
        file.workspaces[1].location = Some(WorkspaceLocationConfig::RemoteAgent {
            remote_id: "mini".into(),
            workspace_id: "fixture".into(),
            root: "/srv/fixture".into(),
        });
        std::fs::write(
            source.join("workspaces.json"),
            serde_json::to_vec(&file).unwrap(),
        )
        .unwrap();
        let remote = f.shell.update(cx, |s, cx| {
            s.owner
                .update(cx, |o, cx| o.apply_desktop_document(&source, file, cx));
            s.set_remote_client(fake.clone());
            s.remote.connections.remove("mini");
            s.connect_remotes(cx);
            // Automatic triggers while connecting must not supersede the attempt.
            s.connect_remotes(cx);
            s.owner
                .read(cx)
                .iced_catalog()
                .unwrap()
                .open()
                .find(|(_, workspace)| {
                    crate::workspace_config::workspace_remote_id(workspace).as_deref()
                        == Some("mini")
                })
                .unwrap()
                .0
        });
        settle(&f, 1, &fake, cx);
        f.shell.update_in(cx, |s, window, cx| {
            s.select_workspace_id(remote, window, cx)
        });
        settle(&f, 2, &fake, cx);
        if reselect {
            f.shell.update_in(cx, |s, window, cx| {
                s.select_workspace_id(remote, window, cx);
            });
            settle(&f, 2, &fake, cx);
        }
        fake.fail.store(false, Ordering::SeqCst);
        f.shell.update_in(cx, |s, window, cx| {
            s.select_workspace_id(crate::WorkspaceId::fixture(1), window, cx);
            s.select_workspace_id(remote, window, cx);
        });
        settle(&f, 3, &fake, cx);
        f.shell.update_in(cx, |s, window, cx| {
            s.select_workspace_id(crate::WorkspaceId::fixture(1), window, cx);
            s.select_workspace_id(remote, window, cx);
        });
        draw(cx);
        assert_eq!(fake.attempts.load(Ordering::SeqCst), 3);
        assert!(f.shell.read_with(cx, |s, _| matches!(
            s.remote.connections.get("mini"),
            Some(Connection::Connected { .. })
        )));
    }
    #[gpui::test]
    fn tru274_review_f5_failed_index_does_not_start_handshake(cx: &mut TestAppContext) {
        let _app = crate::test_app::Cleanup::new(cx);
        let (f, cx) = fixture(cx);
        let fake = Arc::new(Flaky::default());
        fake.fail.store(true, Ordering::SeqCst);
        f.shell.update_in(cx, |s, window, cx| {
            s.set_remote_client(fake.clone());
            s.remote
                .connections
                .insert("mini".into(), Connection::Unreachable);
            s.open_find_sidebar(window, cx);
            let mut filter = s.find_state.borrow().filter().clone();
            filter.scope = gitterm_core::chats::ChatScope::Everywhere;
            s.reduce_find(
                gitterm_core::find::state::Intent::SetFilter(filter),
                window,
                cx,
            );
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            draw(cx);
            if f.shell.read_with(cx, |s, _| {
                s.find_state
                    .borrow()
                    .index(&Some("mini".into()))
                    .is_some_and(|i| i.error.is_some())
                    && !matches!(
                        s.remote.connections.get("mini"),
                        Some(Connection::Connecting)
                    )
            }) {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "index did not finish");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            fake.attempts.load(Ordering::SeqCst),
            0,
            "failed index reads must not retry the handshake"
        );
    }

    #[gpui::test]
    fn tru274_ev359_picker_machine_and_index_load_retry_without_timed_backoff(
        cx: &mut TestAppContext,
    ) {
        let _app = crate::test_app::Cleanup::new(cx);
        let (f, cx) = fixture(cx);
        let fake = Arc::new(Flaky::default());
        fake.fail.store(true, Ordering::SeqCst);
        f.shell.update(cx, |s, _| {
            s.set_remote_client(fake.clone());
            s.remote
                .connections
                .insert("mini".into(), Connection::Unreachable);
            // A known home must not suppress reconnection of an offline Mac.
            s.remote
                .homes
                .borrow_mut()
                .insert(Some("mini".into()), "/home/fixture".into());
        });
        f.shell.update_in(cx, |s, window, cx| {
            s.open_folder_picker(
                FolderPickerPurpose::OpenFolder,
                Some("mini".into()),
                window,
                cx,
            )
        });
        settle(&f, 1, &fake, cx);
        let picker = f
            .shell
            .read_with(cx, |s, _| s.folder_picker().unwrap().clone());
        picker.update_in(cx, |p, window, cx| {
            p.select_machine(None, window, cx);
            p.select_machine(Some("mini".into()), window, cx);
        });
        settle(&f, 2, &fake, cx);
        fake.fail.store(false, Ordering::SeqCst);
        f.shell.update_in(cx, |s, window, cx| {
            let picker = s.folder_picker().unwrap().clone();
            picker.update(cx, |p, cx| p.select_machine(None, window, cx));
            picker.update(cx, |p, cx| {
                p.select_machine(Some("mini".into()), window, cx)
            });
        });
        settle(&f, 3, &fake, cx);
        draw(cx);
        assert_eq!(fake.attempts.load(Ordering::SeqCst), 3);
    }
}

fn chat_host_workspace<'a>(
    catalog: &'a [gitterm_core::remote::client::AgentWorkspace],
    name: &str,
    root: &str,
) -> Option<&'a gitterm_core::remote::client::AgentWorkspace> {
    let checkout = Path::new(root);
    let contains_checkout = |workspace: &&gitterm_core::remote::client::AgentWorkspace| {
        std::iter::once(&workspace.dir)
            .chain(&workspace.repos)
            .any(|grant| checkout.starts_with(grant))
    };
    let mut named = catalog.iter().filter(|workspace| workspace.name == name);
    if let Some(workspace) = named.next() {
        return (named.next().is_none() && contains_checkout(&workspace)).then_some(workspace);
    }
    let mut granted = catalog.iter().filter(contains_checkout);
    let workspace = granted.next()?;
    granted.next().is_none().then_some(workspace)
}
