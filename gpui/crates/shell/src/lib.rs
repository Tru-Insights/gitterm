//! The desktop links the ACP client transport and shared replay projection.
//!
//! ```
//! use gitterm_core::harness::acp::ACP_PROTOCOL_VERSION;
//! assert_eq!(ACP_PROTOCOL_VERSION, 1);
//! ```
//!
//! `scripts/check-agent-only-host-apis.sh` checks that the desktop's
//! production dependency graph excludes the ACP host entry points.

#![cfg(target_os = "macos")]
extern crate gpui_kit as gpui;

/// Automatic jobs report poisoned state rather than turning one failed worker
/// into another panic. Callers keep their existing skip/error-UI policy.
fn lock<'a, T>(
    mutex: &'a std::sync::Mutex<T>,
    operation: &str,
) -> Result<std::sync::MutexGuard<'a, T>, String> {
    mutex.lock().map_err(|error| {
        let error = format!("{operation}: {error}");
        eprintln!("{error}");
        error
    })
}

mod agent_sidebar;
#[cfg(test)]
mod agent_tests;
pub mod app_menus;
pub mod bottom_panel;
mod browser;
#[cfg(test)]
mod center_tests;
mod chat;
pub mod connect_form;
mod connections_live;
pub mod content;
#[cfg(test)]
mod content_shell_tests;
pub mod data;
mod dialogs;
mod dictation;
pub mod files;
mod files_view;
pub mod find_sidebar;
pub mod folder_picker;
#[cfg(test)]
mod h10_tests;
#[cfg(test)]
mod h2_tests;
#[cfg(test)]
mod h4_tests;
#[cfg(test)]
mod h5_tests;
#[cfg(test)]
mod h6_tests;
#[cfg(test)]
mod h7_tests;
#[cfg(test)]
mod h8_tests;
#[cfg(test)]
mod h9_tests;
#[cfg(test)]
mod hookup_tests;
mod key_trace;
#[path = "../../../src/launch.rs"]
pub mod launch;
mod layout;
mod legacy_workspace_import;
mod lifetime;
mod live;
mod live_catalog_startup;
mod os_activation;
mod safe_mode;
mod startup_failure;
mod startup_retry;
mod view_preferences;
pub use live::launch_mode;
pub use startup_failure::show_startup_failure;
pub use terminal_setup::standalone_terminal;
mod chrome_cache;
#[cfg(test)]
mod idle_redraw_tests;
mod local_agent;
#[cfg(test)]
mod modal_input_tests;
mod notifications;
mod owner;
#[cfg(test)]
mod page_tests;
mod pane;
mod park;
pub mod park_sheet;
pub mod phone;
mod plans_viewer;
mod pr_confirm;
mod pr_live;
pub mod preview;
mod preview_launch;
#[cfg(test)]
mod region_tests;
pub mod remote;
mod remote_catalog;
pub mod remote_client;
mod remote_shell;
#[cfg(test)]
mod remote_shell_tests;
mod remote_workspaces;
mod repo_client;
mod review_reload;
#[cfg(test)]
mod roster_sync_tests;
mod saved_facts;
pub mod session_picker;
pub mod session_strip;
mod sessions;
pub mod settings;
#[cfg(test)]
mod small_parity_tests;
pub mod spine;
mod stage4_live;
#[cfg(test)]
mod stage4_trace_tests;
mod task_host;
#[cfg(test)]
mod task_host_tests;
mod task_panel;
mod task_presence;
pub mod task_switcher;
pub mod tasks;
mod terminal_setup;
mod theme;
#[cfg(test)]
mod typing_redraw_tests;
pub mod usage;
#[cfg(test)]
mod w6b_tests;
mod work_client;
mod work_focus;
#[cfg(test)]
mod work_process_tests;
pub mod work_sidebar;
pub mod workspace_bar;
pub mod workspace_config;
mod workspace_navigation;
pub mod workspace_settings_sheet;
pub mod workspace_sheet;
pub mod workspace_status;
pub use owner::{FileOpen, WorkspaceOwner};
use std::{cell::RefCell, time::Instant};
use workspace_status::{Intent, WorkspaceStatus};

use anyhow::{Result, ensure};
use data::{Session, SessionId, ShellData, Workspace, WorkspaceId};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Bounds, Context, Entity, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, Styled as _, Subscription, TitlebarOptions, Window,
    WindowBounds, WindowOptions, actions, div, px, rgb, size,
};
use gpui_component::{
    Root, StyledExt,
    button::{Button, ButtonVariants},
    dock::{
        DockArea, DockEvent, DockLayout, DockPlacement, DockSkin, PanelId, PanelStyle,
        panel_handle, register_panel,
    },
};
use layout::{LayoutStore, SidebarMode};
use pane::{PANEL_NAME, Pane, PaneKind};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};
use theme::Palette;

actions!(
    gitterm_shell,
    [NewTerminal, NewClaudeChat, ToggleBottomPanel]
);

#[derive(Clone, Copy)]
struct PendingPick {
    workspace: WorkspaceId,
    session: Option<SessionId>,
}

#[derive(PartialEq, Eq)]
enum WorkspaceOpenTarget {
    Saved(WorkspaceId),
    ChatFolder(std::path::PathBuf),
}

type OpenWorkspace = Box<dyn FnOnce(&mut Shell, &mut Window, &mut Context<Shell>)>;

struct PendingWorkspaceOpen {
    target: WorkspaceOpenTarget,
    pick: u64,
    open: OpenWorkspace,
}

struct WorkspaceDock {
    runtime_uid: u64,
    parked: Option<park::Parked>,
    workspace: Workspace,
    sessions: Vec<Session>,
    active_session: Option<SessionId>,
    dock: Entity<DockArea>,
    // Lifetime owner: hiding retains the pane; explicit session close releases it.
    panes: HashMap<String, Entity<Pane>>,
    store: LayoutStore,
    error: Option<String>,
    /// Event delivery for task terminals a restore adopted into panes.
    _adopted: Vec<Subscription>,
}
/// Membership and saved identities used for roster ownership and worker-tab lookup.
#[derive(PartialEq, Eq)]
struct RosterPane {
    workspace: WorkspaceId,
    directory: Option<String>,
    local: bool,
    chat: Option<gpui::EntityId>,
    session_uid: Option<String>,
    task_id: Option<String>,
    task_session_id: Option<String>,
}
type RailWorktreeWatch = (
    (WorkspaceId, std::path::PathBuf, u64),
    repo_client::Watch,
    gpui::Task<()>,
);

pub struct Shell {
    chrome: chrome_cache::Chrome,
    task_directories: Rc<task_panel::DirectorySnapshot>,
    task_presence: task_presence::Presence,
    render_dirty: bool,
    render_viewport: Option<gpui::Size<gpui::Pixels>>,
    #[cfg(feature = "stt")]
    dictation: dictation::Dictation,
    data: Rc<dyn ShellData>,
    content: Entity<content::window::ContentWindow>,
    bottom: Entity<bottom_panel::BottomPanel>,
    run_tabs: HashMap<String, bottom_panel::RunTab>,
    cwd_save: Option<gpui::Task<()>>,
    rail_worktrees: Option<(std::path::PathBuf, Vec<task_panel::RailWorktree>)>,
    rail_worktrees_watch: Option<RailWorktreeWatch>,
    rail_worktree_revision: Option<u64>,
    #[cfg(test)]
    rail_worktrees_agent_stream_id: Option<String>,
    plans_open: bool,
    plans_content: Entity<content::window::ContentWindow>,
    plans_request: Option<plans_viewer::Request>,
    plans_return_focus: Option<FocusHandle>,
    usage_open: bool,
    usage_return_focus: Option<FocusHandle>,
    usage_page: Entity<usage::UsagePage>,
    usage_input: usage::UsageInput,
    usage_limits_generation: u64,
    usage_scan_task: Option<gpui::Task<()>>,
    #[cfg(test)]
    usage_home: Option<std::path::PathBuf>,
    #[cfg(test)]
    usage_settings_root: Option<std::path::PathBuf>,
    run_sidebar_subscriptions: HashMap<WorkspaceId, Subscription>,
    workspaces: Vec<WorkspaceDock>,
    owner: Entity<WorkspaceOwner>,
    registry: Rc<RefCell<HashMap<String, gpui::WeakEntity<Pane>>>>,
    config_dir: std::path::PathBuf,
    local: bool,
    selected_files: HashMap<WorkspaceId, FileOpen>,
    editor: String,
    #[cfg(test)]
    editor_requests: Vec<content::actions::OpenEditor>,
    chat_find: HashSet<gpui::EntityId>,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
    resize: Option<(bool, f32, f32)>,
    task_switcher: Option<Entity<task_switcher::TaskSwitcher>>,
    task_panel: Option<Entity<task_panel::TaskPanel>>,
    /// Iced's configured agent presets, read once with the host settings.
    agent_presets: Vec<gitterm_core::settings::AgentPreset>,
    chat_defaults: gitterm_core::settings::ChatDefaults,
    /// Background actions the modal guard refused, for the guard's tests.
    #[cfg(test)]
    blocked_actions: Vec<&'static str>,
    task_switcher_subscription: Option<Subscription>,
    task_switcher_return_focus: Option<FocusHandle>,
    task_last_session: HashMap<String, SessionId>,
    selected_task: Option<String>,
    context_mru: Vec<Option<String>>,
    roster_subscriptions: HashMap<gpui::EntityId, (Subscription, Subscription)>,
    roster_observers: HashMap<WorkspaceId, (Subscription, Subscription)>,
    roster_topology_seen: HashMap<String, RosterPane>,
    roster_inputs_seen: HashMap<gpui::EntityId, chat::RosterInputs>,
    roster_projections_seen: HashMap<gpui::EntityId, chat::RosterProjection>,
    /// Running chats the cached Work sidebars last showed (their "N running").
    work_running_seen: Vec<(std::path::PathBuf, Option<String>)>,
    roster_facts: Option<std::sync::Arc<data::RosterFacts>>,
    roster_facts_error: Option<String>,
    read_cache: std::sync::Arc<gitterm_core::file_read_cache::ReadCache>,
    session_picker: Option<Entity<session_picker::SessionPicker>>,
    picker_subscription: Option<Subscription>,
    park_sheet: Option<Entity<park_sheet::ParkSheet>>,
    park_subscription: Option<Subscription>,
    new_work_sheet: Option<Entity<workspace_sheet::WorkspaceSheet>>,
    settings_sheet: Option<Entity<workspace_settings_sheet::WorkspaceSettingsSheet>>,
    agent_banner: Option<Entity<local_agent::lifecycle::Banner>>,
    settings_subscription: Option<Subscription>,
    new_work_subscription: Option<Subscription>,
    find_state: Rc<RefCell<find_sidebar::State>>,
    strip_title_wait: Option<(gpui::Task<()>, HashMap<SessionId, String>)>,
    find_searches: find_sidebar::search::Searches,
    visible_chats: RefCell<HashMap<gpui::EntityId, gpui::WeakEntity<chat::ChatPane>>>,
    find_views: HashMap<String, find_sidebar::FindViews>,
    find_key: RefCell<Option<find_sidebar::FactsKey>>,
    find_recreate_pending: HashSet<gitterm_core::chats::ChatRef>,
    find_expiry: std::cell::Cell<Option<std::time::SystemTime>>,
    #[cfg(test)]
    find_home: Option<std::path::PathBuf>,
    chat_backfill_running: bool,
    chat_backfill_note: Option<String>,
    overview_reads: find_sidebar::OverviewReads,
    work_state: Rc<RefCell<gitterm_core::work::state::State>>,
    saved_facts: workspace_bar::SavedFactsCache,
    saved_projection: Arc<std::sync::Mutex<saved_facts::Projection>>,
    saved_pr_change: pr_live::SavedFactsChange,
    saved_task_changes: Option<Option<gitterm_core::remote::protocol::v6::TaskDurableChanges>>,
    saved_roster_catalog_key: Option<workspace_config::SavedCatalogKey>,
    saved_roots_deadline: Option<(std::time::SystemTime, gpui::Task<()>)>,
    saved_facts_error: Option<workspace_bar::News>,
    saved_pr_error: Option<String>,
    saved_facts_catalog_key: Option<workspace_config::SavedCatalogKey>,
    repo_snapshot: chrome_cache::RepoSnapshot,
    repo_snapshot_key: Option<chrome_cache::RepoCatalogKey>,
    repo_paths: HashMap<String, PathBuf>,
    repo_paths_error: Option<String>,
    saved_facts_generation: u64,
    saved_facts_running: bool,
    saved_facts_dirty: bool,
    bar_menu: Option<workspace_bar::Menu>,
    browser: browser::State,
    /// The last workspace or tab the user picked while a workspace save ran.
    pending_pick: Option<PendingPick>,
    pending_workspace_opens: std::collections::VecDeque<PendingWorkspaceOpen>,
    /// The same selection order covers queued opens and explicit bar or tab picks.
    workspace_pick: u64,
    replaying_workspace_open: Option<u64>,
    work_sidebars: HashMap<WorkspaceId, Entity<work_sidebar::WorkSidebar>>,
    visible_work_sidebar: Option<WorkspaceId>,
    work_subscriptions: HashMap<WorkspaceId, Subscription>,
    agent_sidebars: HashMap<WorkspaceId, Entity<agent_sidebar::AgentSidebar>>,
    agent_subscriptions: HashMap<WorkspaceId, (Subscription, Subscription)>,
    /// The branch checkout last opened in review per workspace; the sidebar
    /// marks it only while that review is still the visible viewer.
    branch_reviews: HashMap<WorkspaceId, std::path::PathBuf>,
    /// Sidebar panel width shared by every workspace, like Iced's one global
    /// setting. Read once from Iced's settings (read-only); a drag changes it
    /// for the session and is never written back to Iced.
    sidebar_width: f32,
    /// Remote machines, read-only: picker, connect form, sessions.
    remote: remote_shell::RemoteState,
    #[cfg(test)]
    dock_fixture: bool,
}
impl WorkspaceDock {
    fn resolve_session_token(&self, token: u64) -> Option<SessionId> {
        self.sessions
            .iter()
            .find(|session| session.id.token() == token)
            .map(|session| session.id)
    }
}

impl Shell {
    #[cfg(test)]
    pub fn new(
        data: Rc<dyn ShellData>,
        config_dir: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Self> {
        let model = WorkspaceStatus::sample(data.workspaces(cx).into_iter().map(|w| w.id));
        let owner = cx.new(|cx| WorkspaceOwner::new(model, None, cx));
        Self::with_owner(data, owner, config_dir, false, window, cx)
    }
    #[cfg(test)]
    fn with_owner(
        data: Rc<dyn ShellData>,
        owner: Entity<WorkspaceOwner>,
        config_dir: &Path,
        local: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Self> {
        Self::with_owner_settings(
            data,
            owner,
            config_dir,
            local,
            &Default::default(),
            window,
            cx,
        )
    }
    // Keep the host-loaded settings explicit; shell construction must not reread Iced state.
    #[allow(clippy::too_many_arguments)]
    fn with_owner_settings(
        data: Rc<dyn ShellData>,
        owner: Entity<WorkspaceOwner>,
        config_dir: &Path,
        local: bool,
        settings: &workspace_config::IcedSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Self> {
        cx.set_global(terminal_setup::Scrollback(settings.scrollback_lines));
        let client_height = f32::from(window.viewport_size().height);
        owner.update(cx, |owner, cx| {
            owner.set_notifications_enabled(settings.notifications.needs_you, cx);
            owner.watch_notification_setting(cx);
        });
        let bottom = cx.new(|cx| {
            let mut bottom = bottom_panel::BottomPanel::new(bottom_panel::Input::from_settings(
                settings,
                client_height,
            ));
            bottom.watch_log_availability(cx);
            bottom
        });
        let usage_input = usage::UsageInput {
            limits_unavailable: matches!(
                workspace_config::ChatFactsSource::resolve(cx),
                workspace_config::ChatFactsSource::Preview
            ),
            ..Default::default()
        };
        let usage_page = cx.new(|_| usage::UsagePage::from_input(usage_input.clone()));
        gitterm_gpui_review::init(cx);
        let content = cx.new(|cx| content::window::ContentWindow::new(window, cx));
        let plans_content = cx.new(|cx| content::window::ContentWindow::new(window, cx));
        let catalog = data.workspaces(cx);
        let saved_parked = if local {
            owner.read(cx).saved_parked()
        } else {
            vec![]
        };
        let stopped_workspaces = catalog
            .iter()
            .filter(|workspace| {
                data.terminal_cwd(workspace.id, cx).is_some_and(|dir| {
                    saved_parked
                        .iter()
                        .any(|record| record.matches(&workspace.name, &dir))
                })
            })
            .map(|workspace| workspace.id)
            .collect();
        owner.update(cx, |owner, _| owner.stopped_workspaces = stopped_workspaces);
        if owner.read(cx).model.active().is_none()
            && let Some(first) = catalog.first()
        {
            owner.update(cx, |owner, cx| {
                owner.dispatch(Intent::Activate(first.id), Instant::now(), cx)
            });
        }
        let mut workspace_ids = HashSet::new();
        let mut session_ids = HashSet::new();
        let mut workspaces = vec![];
        for workspace in catalog {
            ensure!(
                workspace_ids.insert(workspace.id),
                "duplicate workspace ID {:?}",
                workspace.id
            );
            workspaces.push(build_workspace(
                workspace,
                data.clone(),
                config_dir,
                owner.read(cx).writer(),
                &mut session_ids,
                window,
                cx,
            )?);
        }
        // Restoration resolves stable persisted IDs to the SAME entities. It never
        // constructs panes, even when a layout is loaded again within this process.
        let handles: HashMap<_, _> = workspaces
            .iter()
            .flat_map(|w| w.panes.iter().map(|(id, p)| (id.clone(), p.downgrade())))
            .collect();
        let registry = Rc::new(RefCell::new(handles));
        let handles = registry.clone();
        register_panel(cx, PANEL_NAME, move |context, _, _| {
            let gpui_component::dock::PanelInfo::Panel(value) = context.info() else {
                unreachable!("registry only builds leaves")
            };
            let id = value.as_str().expect("layout IDs validated before load");
            panel_handle(
                handles
                    .borrow()
                    .get(id)
                    .expect("layout IDs validated before load")
                    .upgrade()
                    .expect("shell owns pane until window closes"),
            )
        });
        let mut subscriptions = vec![cx.observe(&content, |this, content, cx| {
            if let Some(id) = &content.read(cx).selected
                && let Some(pane) = this
                    .registry
                    .borrow()
                    .get(id)
                    .and_then(|pane| pane.upgrade())
            {
                pane.update(cx, |_, cx| cx.notify());
            }
            cx.notify();
        })];
        subscriptions.push(
            cx.observe_in(&plans_content, window, |this, content, window, cx| {
                let close = content.update(cx, |content, _| {
                    std::mem::take(&mut content.close_requested)
                });
                if close && this.plans_open {
                    this.toggle_plans(window, cx);
                }
                cx.notify();
            }),
        );
        for state in &mut workspaces {
            if !state.store.path.exists() {
                state.store.regions.bottom_height = bottom.read(cx).input.height;
                state.store.regions.bottom_visible = settings.console_expanded;
            }
            load_workspace_layout(state, window, cx)?;
            if !bottom_pane_ids(state, cx).is_empty() {
                state.store.regions.bottom_opened = true;
            }
            subscriptions.push(subscribe_git(state, window, cx));
            if owner.read(cx).iced_workspace(state.workspace.id).is_some()
                && let Some(id) = state.active_session
                && let Some(pane) = state.panes.get(&session_pane_id(id))
            {
                let panel = PanelId::from(pane.entity_id());
                state
                    .dock
                    .update(cx, |dock, cx| dock.select_panel(panel, window, cx));
            }
            subscriptions.push(subscribe_dock(state, cx));
            subscriptions.push(observe_content_dock(&state.dock, cx));
            if local {
                for pane in state.panes.values() {
                    subscriptions.push(sessions::subscribe(pane, window, cx));
                    subscriptions.push(cx.observe_in(pane, window, |shell, pane, window, cx| {
                        shell.wake_terminal(pane.clone(), window, cx);
                        cx.notify();
                    }));
                }
            }
        }
        let sidebar_width = Self::restore_view_preferences(
            &mut workspaces,
            settings,
            bottom.read(cx).input.height,
            cx,
        );
        subscriptions.push(cx.on_app_quit(|shell: &mut Self, cx| {
            for state in &shell.workspaces {
                let bottom = bottom_pane_ids(state, cx);
                for (id, pane) in &state.panes {
                    let pane = pane.read(cx);
                    if !matches!(pane.content, pane::PaneContent::Terminal(_)) {
                        continue;
                    }
                    let Some(target) = &pane.session else {
                        continue;
                    };
                    if target.task_id.is_some() {
                        continue;
                    }
                    gitterm_core::shutdown::OwnedChild {
                        kind: if bottom.contains(id) {
                            format!("bottom terminal PTY {}", target.tab_id)
                        } else {
                            format!("terminal PTY tab {}", target.tab_id)
                        },
                        task_id: None,
                        delegation_id: None,
                        identity: None,
                    }
                    .log_if_running(|line| eprintln!("{line}"));
                }
            }
            shell.save_remote_tabs_on_quit(cx)
        }));
        subscriptions.push(cx.subscribe(
            &owner,
            |shell, _, _: &notifications::AttentionPulse, cx| {
                shell.chrome.invalidate_pulse(cx);
            },
        ));
        subscriptions.push(cx.subscribe(
            &owner,
            |shell, _, changed: &notifications::AttentionChanged, cx| {
                shell.chrome.invalidate_attention(*changed, cx);
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &owner,
            window,
            |shell, _, event: &notifications::HostAttentionChanged, window, cx| {
                shell.mirror_attention_changed(event, window, cx);
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &owner,
            window,
            |shell, _, event: &remote_workspaces::LocalChatAdopted, window, cx| {
                shell.mount_local_adoption(event, window, cx);
            },
        ));
        if cx.try_global::<remote_workspaces::ClosedChats>().is_none() {
            cx.set_global(remote_workspaces::ClosedChats::default());
        }
        subscriptions.push(
            cx.observe_global_in::<remote_workspaces::ClosedChats>(window, |shell, window, cx| {
                shell.consume_closed_chats(window, cx)
            }),
        );
        subscriptions.push(cx.subscribe_in(
            &owner,
            window,
            |shell, _, _: &owner::WorkspaceSaveFinished, window, cx| {
                shell.flush_mirror_chat_saves(window, cx);
                if !shell.pending_workspace_opens.is_empty() {
                    shell.apply_pending_pick(window, cx);
                }
                while !shell.owner.read(cx).workspace_save_pending
                    && let Some(pending) = shell.pending_workspace_opens.pop_front()
                {
                    shell.replaying_workspace_open = Some(pending.pick);
                    (pending.open)(shell, window, cx);
                    shell.replaying_workspace_open = None;
                }
            },
        ));
        subscriptions.push(cx.subscribe(
            &owner,
            |shell, _, event: &owner::RepoStatusChanged, cx| {
                if shell.active_workspace(cx) != Some(event.workspace) {
                    return;
                }
                let state = shell.workspace(event.workspace);
                if !state.store.regions.sidebar_collapsed
                    && state.store.regions.sidebar_mode == SidebarMode::Git
                    && let Some(view) = state
                        .panes
                        .get(&format!("workspace-{}-git", state.workspace.layout_key))
                        .and_then(|pane| pane.read(cx).git.clone())
                {
                    view.update(cx, |_, cx| cx.notify());
                }
                if event.branch_changed {
                    shell.chrome.redraw_strip(cx);
                }
            },
        ));
        subscriptions.push(cx.observe(&owner, |this, _, cx| {
            for workspace in &this.workspaces {
                for pane in workspace.panes.values() {
                    pane.update(cx, |_, cx| cx.notify());
                }
            }
            this.sync_work_running(cx);
            cx.notify();
        }));
        subscriptions.push(cx.subscribe_in(
            &owner,
            window,
            |shell, owner, event: &owner::CatalogPublished, window, cx| {
                owner.read(cx).notification_catalog_changed(None);
                for (id, name) in &event.renamed {
                    if let Some(state) = shell
                        .workspaces
                        .iter_mut()
                        .find(|state| state.workspace.id == *id)
                    {
                        state.workspace.name.clone_from(name);
                    }
                }
                if event.mount_new {
                    let existing: HashSet<_> = shell
                        .workspaces
                        .iter()
                        .map(|state| state.workspace.id)
                        .collect();
                    let new_rows: Vec<_> = shell
                        .owner
                        .read(cx)
                        .iced_catalog()
                        .into_iter()
                        .flat_map(|catalog| {
                            catalog.open().filter(|(id, _)| !catalog.is_ambiguous(*id))
                        })
                        .map(|(id, _)| id)
                        .filter(|id| !existing.contains(id))
                        .collect();
                    for id in new_rows {
                        if let Err(error) = shell.mount_workspace(id, window, cx) {
                            shell.bar_error(format!("Open workspace: {error:#}"), cx);
                        }
                    }
                }
                shell.sync_machine_menus(cx);
                shell.refresh_saved_facts_if_catalog_changed(event.work_catalog_changed, cx);
                if event.repo_scope_changed {
                    shell.sync_git_visibility(false, cx);
                }
                shell.sync_notification_panes(cx);
                shell.sync_task_panes(cx);
                cx.notify();
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &owner,
            window,
            |shell, _, event: &owner::LocalCatalogVisibilityChanged, window, cx| {
                let mut changed = false;
                for id in &event.0 {
                    let Some(saved) = shell.owner.read(cx).iced_workspace(*id) else {
                        continue;
                    };
                    let Some(state) = shell
                        .workspaces
                        .iter_mut()
                        .find(|state| state.workspace.id == *id)
                    else {
                        continue;
                    };
                    if saved.active
                        && state.parked.as_ref().is_some_and(|parked| parked.running)
                        && let Some(reason) = saved
                            .extra
                            .get("park_wake_reason")
                            .and_then(|value| serde_json::from_value(value.clone()).ok())
                    {
                        let uid = state.runtime_uid;
                        shell.apply_park_to(
                            gitterm_core::park::Effect::Return {
                                uid,
                                activate: false,
                                woke: Some(reason),
                            },
                            Some(*id),
                            window,
                            cx,
                        );
                        changed = true;
                        continue;
                    }
                    if state.on_bar() == saved.active {
                        continue;
                    }
                    if saved.active {
                        if let Err(error) = shell.show_reopened_workspace(*id, window, cx) {
                            shell.bar_error(format!("Open workspace: {error:#}"), cx);
                            continue;
                        }
                        shell.restore_live_workspace_sessions(*id, window, cx);
                    } else {
                        let (note, at) = saved.parked.as_ref().map_or(("", ""), |parked| {
                            (parked.note.as_str(), parked.parked_at.as_str())
                        });
                        state.parked = Some(park::Parked {
                            info: gitterm_core::park::Info::new(note, at.to_owned()),
                            running: saved.extra.contains_key("running_park_id"),
                            done: saved.done_at.is_some(),
                        });
                    }
                    changed = true;
                }
                if changed {
                    shell.sync_machine_menus(cx);
                    shell.select_bar_workspace(cx);
                    shell.sync_git_visibility(false, cx);
                    shell.sync_content_selection(cx);
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &owner,
            window,
            |this, _, event: &FileOpen, window, cx| {
                this.selected_files.insert(event.workspace, event.clone());
                this.open_file_viewer(event, window, cx);
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &bottom,
            window,
            |shell, _, outcome: &bottom_panel::Outcome, window, cx| {
                shell.bottom_outcome(outcome.clone(), window, cx);
            },
        ));
        subscriptions.push(cx.subscribe(
            &usage_page,
            |shell, _, intent: &usage::UsageIntent, cx| {
                shell.usage_intent(intent.clone(), cx);
            },
        ));
        let mut focus_history = FocusHistory::default();
        if window.is_window_active() {
            focus_history.focused(Instant::now());
        }
        subscriptions.push(
            cx.observe_window_activation(window, move |shell, window, cx| {
                if window.is_window_active() {
                    shell.refresh_notification_permission(cx);
                    shell.retry_visible_read_only_acp(cx);
                    let now = Instant::now();
                    if focus_history.focused(now) && !safe_mode::active(cx) {
                        shell.owner.update(cx, |owner, cx| {
                            owner.dispatch(workspace_status::Intent::Wake, now, cx)
                        });
                    }
                }
                if window.is_window_active()
                    && let Some(prs) = cx.try_global::<pr_live::LivePrs>()
                {
                    prs.window_focused(Instant::now());
                }
            }),
        );
        // Adopt attached agent terminals and project task snapshots.
        if let Some(host) = cx
            .try_global::<task_host::GpuiTaskHost>()
            .map(|host| host.0.clone())
        {
            if let Some(notice) = host.read(cx).notice.clone() {
                owner.update(cx, |owner, cx| {
                    owner.error = Some(notice);
                    cx.notify();
                });
            }
            subscriptions.push(cx.subscribe(
                &host,
                |shell, _, _: &task_host::BrowserLinkChanged, cx| {
                    shell.browser_link_changed(cx);
                },
            ));
            subscriptions.push(cx.subscribe(
                &host,
                |shell, _, revision: &task_host::BrowserRevision, cx| {
                    shell.browser_revision(revision.0, cx);
                },
            ));
            subscriptions.push(cx.subscribe(
                &host,
                |shell, _, event: &task_host::TaskNotice, cx| {
                    shell.owner.update(cx, |owner, cx| {
                        owner.error = Some(event.0.clone());
                        cx.notify();
                    });
                },
            ));
            subscriptions.push(cx.observe(&host, |shell, _, cx| {
                shell
                    .owner
                    .update(cx, |owner, cx| owner.sync_attention_pulse(cx));
                if !shell.owner_saved_facts(cx) {
                    shell.sync_rosters(cx);
                    if !safe_mode::active(cx) {
                        shell.refresh_saved_facts(cx);
                    }
                }
            }));
            subscriptions.push(cx.subscribe(
                &host,
                |shell, _, event: &task_host::MirrorWorkersChanged, cx| {
                    if event.queue_labels_only || shell.owner_saved_facts(cx) {
                        shell.sync_rosters(cx);
                    }
                },
            ));
            subscriptions.push(
                cx.subscribe(&host, |shell, _, _: &task_host::AgentReady, cx| {
                    if !safe_mode::active(cx) {
                        shell
                            .owner
                            .read(cx)
                            .chat_shutdown
                            .retry_snapshot_maintenance(cx);
                    }
                }),
            );
            subscriptions.push(cx.subscribe(
                &host,
                |shell, _, change: &task_host::DurableStoreChanged, cx| {
                    if !safe_mode::active(cx) && shell.owner_saved_facts(cx) {
                        shell.queue_saved_task_changes(change.0.clone());
                        shell.refresh_saved_facts(cx);
                    }
                },
            ));
            subscriptions.push(cx.subscribe_in(
                &host,
                window,
                |shell, host, launched: &task_host::TerminalLaunched, window, cx| {
                    shell.adopt_task_terminal(host, launched, window, cx);
                },
            ));
            subscriptions.push(cx.observe(&host, |_, _, cx| {
                if let Some(prs) = cx.try_global::<pr_live::LivePrs>() {
                    prs.request_worker_scan(cx);
                }
            }));
        }
        if local && !safe_mode::active(cx) {
            owner.update(cx, |owner, cx| {
                owner.dispatch(Intent::Opened, Instant::now(), cx)
            });
        }
        subscriptions
            .push(cx.observe(&owner, |shell, _, cx| shell.sync_settings_sheet_pending(cx)));
        subscriptions.push(cx.observe_in(&owner, window, |shell, _, window, cx| {
            shell.apply_pending_pick(window, cx)
        }));
        // Panes, their sessions and the active one change with the shell.
        subscriptions.push(cx.observe_self(|shell, cx| shell.sync_task_panes(cx)));
        subscriptions.push(cx.observe_self(|shell, cx| {
            shell.render_dirty = true;
            shell.sync_task_directories(cx);
            shell.sync_task_presence(cx);
            shell
                .chrome
                .set_task_rail_visible(shell.task_rail_visible(cx), cx);
            shell.chrome.invalidate(cx);
        }));
        subscriptions.push(cx.observe_global::<gpui_component::Theme>(|_, cx| cx.notify()));
        subscriptions.push(cx.observe_global_in::<local_agent::Access>(
            window,
            |shell, window, cx| {
                shell.refresh_find_access(window, cx);
                shell.sync_task_presence(cx);
                let offline = task_host::actions_offline(cx);
                if shell.usage_open {
                    shell
                        .usage_page
                        .update(cx, |page, cx| page.set_pin_offline(offline, cx));
                }
                if let Some(id) = shell.active_workspace(cx) {
                    let regions = &shell.workspace(id).store.regions;
                    if !regions.sidebar_collapsed {
                        match regions.sidebar_mode {
                            SidebarMode::Find => {
                                if let Some(views) = shell.find_views.get(&shell.find_owner(cx)) {
                                    views.sidebar.update(cx, |_, cx| cx.notify());
                                }
                            }
                            SidebarMode::Work => {
                                if let Some(view) = shell.work_sidebars.get(&id) {
                                    view.update(cx, |_, cx| cx.notify());
                                }
                            }
                            SidebarMode::Tasks => shell.chrome.redraw_task_rail(cx),
                            _ => {}
                        }
                    }
                }
                if shell.live_chat_enabled(cx)
                    && cx
                        .try_global::<local_agent::Access>()
                        .is_some_and(|access| access.0.is_some())
                {
                    shell.load_active_iced_history(false, window, cx);
                    if shell.usage_open && shell.usage_input.error.is_some() {
                        shell.request_usage_scan(cx);
                    }
                }
            },
        ));
        subscriptions.push(cx.observe_global_in::<find_sidebar::search::ExactAccess>(
            window,
            |shell, window, cx| shell.refresh_find_connections(window, cx),
        ));
        subscriptions.push(cx.subscribe_in(
            &cx.entity(),
            window,
            |shell, _, _: &find_sidebar::search::RemoteFindChanged, window, cx| {
                shell.refresh_remote_find(window, cx);
            },
        ));
        let chrome = chrome_cache::Chrome::new(cx);
        let mut shell = Self {
            chrome,
            task_directories: Default::default(),
            task_presence: Default::default(),
            render_dirty: true,
            render_viewport: None,
            data,
            content,
            bottom,
            run_tabs: HashMap::new(),
            cwd_save: None,
            rail_worktrees: None,
            rail_worktrees_watch: None,
            rail_worktree_revision: None,
            #[cfg(test)]
            rail_worktrees_agent_stream_id: None,
            plans_open: false,
            plans_content,
            plans_request: None,
            plans_return_focus: None,
            usage_open: false,
            usage_return_focus: None,
            usage_page,
            usage_input,
            usage_limits_generation: 0,
            usage_scan_task: None,
            #[cfg(test)]
            usage_home: None,
            #[cfg(test)]
            usage_settings_root: Some(config_dir.to_path_buf()),
            run_sidebar_subscriptions: HashMap::new(),
            workspaces,
            owner,
            registry,
            config_dir: config_dir.to_path_buf(),
            local,
            selected_files: HashMap::new(),
            editor: settings.editor.clone(),
            #[cfg(test)]
            editor_requests: Vec::new(),
            chat_find: HashSet::new(),
            focus: cx.focus_handle(),
            _subscriptions: subscriptions,
            resize: None,
            task_switcher: None,
            task_panel: None,
            #[cfg(feature = "stt")]
            dictation: dictation::Dictation::new(settings.stt_enabled, cx),
            agent_presets: settings.agent_presets.clone(),
            chat_defaults: settings.chat.clone(),
            #[cfg(test)]
            blocked_actions: vec![],
            task_switcher_subscription: None,
            task_switcher_return_focus: None,
            task_last_session: HashMap::new(),
            selected_task: None,
            context_mru: vec![None],
            roster_subscriptions: HashMap::new(),
            roster_observers: HashMap::new(),
            roster_topology_seen: HashMap::new(),
            roster_inputs_seen: HashMap::new(),
            roster_projections_seen: HashMap::new(),
            work_running_seen: Vec::new(),
            roster_facts: None,
            roster_facts_error: None,
            read_cache: Default::default(),
            session_picker: None,
            picker_subscription: None,
            park_sheet: None,
            park_subscription: None,
            new_work_sheet: None,
            settings_sheet: None,
            agent_banner: local_agent::lifecycle::Banner::mount(cx),
            settings_subscription: None,
            new_work_subscription: None,
            find_state: Default::default(),
            strip_title_wait: None,
            find_searches: Default::default(),
            visible_chats: RefCell::default(),
            find_views: HashMap::new(),
            find_key: RefCell::new(None),
            find_recreate_pending: HashSet::new(),
            find_expiry: std::cell::Cell::new(None),
            #[cfg(test)]
            find_home: None,
            chat_backfill_running: false,
            chat_backfill_note: None,
            overview_reads: Default::default(),
            work_state: Default::default(),
            saved_facts: workspace_bar::SavedFactsCache::default(),
            saved_projection: Default::default(),
            saved_pr_change: Default::default(),
            saved_task_changes: None,
            saved_roster_catalog_key: None,
            saved_roots_deadline: None,
            saved_facts_error: None,
            saved_pr_error: None,
            saved_facts_catalog_key: None,
            repo_snapshot: Default::default(),
            repo_snapshot_key: None,
            repo_paths: Default::default(),
            repo_paths_error: None,
            saved_facts_generation: 0,
            saved_facts_running: false,
            saved_facts_dirty: false,
            bar_menu: None,
            browser: browser::State::new(cx),
            pending_pick: None,
            pending_workspace_opens: Default::default(),
            workspace_pick: 0,
            replaying_workspace_open: None,
            work_sidebars: HashMap::new(),
            visible_work_sidebar: None,
            work_subscriptions: HashMap::new(),
            agent_sidebars: HashMap::new(),
            agent_subscriptions: HashMap::new(),
            branch_reviews: HashMap::new(),
            sidebar_width,
            remote: Default::default(),
            #[cfg(test)]
            dock_fixture: false,
        };
        cx.spawn_in(window, async move |shell, cx| {
            loop {
                cx.background_executor()
                    .timer(chrome_cache::AGE_INTERVAL)
                    .await;
                if shell
                    .update_in(cx, |shell, _, cx| {
                        if safe_mode::active(cx) {
                            return;
                        }
                        shell.chrome.tick(shell, cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        shell.observe_browser_visibility(window, cx);
        if let Some(live) = cx
            .try_global::<stage4_live::Stage4Live>()
            .filter(|live| live.has_connection_service())
        {
            let mut updates = live.connection_changes();
            shell.remote.client = std::sync::Arc::new(remote_client::AgentClient::for_app(cx));
            shell
                ._subscriptions
                .push(cx.observe_global::<stage4_live::Stage4Live>(|shell, cx| {
                    shell.connect_remotes(cx);
                    if shell.owner_saved_facts(cx) && !safe_mode::active(cx) {
                        shell.saved_pr_change.reset = true;
                        shell.refresh_saved_facts(cx);
                    }
                }));
            cx.spawn(async move |shell, cx| {
                while updates.changed().await.is_ok() {
                    if shell
                        .update(cx, |shell, cx| {
                            let remotes = shell.reload_remotes(cx);
                            if let Some(picker) = shell.folder_picker().cloned() {
                                picker.update(cx, |picker, cx| picker.set_remotes(remotes, cx));
                            }
                            shell.sync_notification_panes(cx);
                            shell.connect_remotes(cx);
                            shell.sync_machine_menus(cx);
                            if shell.owner_saved_facts(cx) && !safe_mode::active(cx) {
                                shell.refresh_saved_facts(cx);
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .detach();
        }
        shell.reload_remotes(cx);
        if cx
            .try_global::<stage4_live::Stage4Live>()
            .is_some_and(stage4_live::Stage4Live::has_connection_service)
        {
            shell.connect_remotes(cx);
        }
        shell.selected_task = shell
            .active_workspace(cx)
            .and_then(|_| shell.active(cx).active_session)
            .and_then(|id| shell.session_task(id, cx));
        shell.remember_context(shell.selected_task.clone());
        shell.restore_parked(saved_parked, cx);
        if cx
            .try_global::<stage4_live::Stage4Live>()
            .is_some_and(stage4_live::Stage4Live::has_connection_service)
        {
            shell.sync_notification_panes(cx);
        }
        shell.sync_machine_menus(cx);
        shell.sync_repo_snapshot(cx);
        if !safe_mode::active(cx) {
            shell.watch_repo_paths(cx);
            shell.watch_saved_pr_facts(cx);
            shell.refresh_saved_facts(cx);
        }
        shell
            ._subscriptions
            .push(cx.observe_global::<gpui_component::Theme>(|shell, cx| {
                if shell.owner_saved_facts(cx) && !safe_mode::active(cx) {
                    shell.sync_machine_menus(cx);
                    shell.refresh_saved_facts(cx);
                }
            }));
        if shell.live_chat_enabled(cx) {
            let workspaces: Vec<_> = shell
                .workspaces
                .iter()
                .filter(|w| w.parked.is_none())
                .map(|w| w.workspace.id)
                .collect();
            for workspace in workspaces {
                shell.restore_live_workspace(workspace, false, window, cx);
            }
        }
        shell.load_active_iced_history(false, window, cx);
        shell.sync_chat_visibility(true, cx);
        shell.watch_chat_background(window, cx);
        if let Some(fonts) = shell.workspaces.iter().find_map(|w| w.store.regions.fonts) {
            theme::set_font_sizes(fonts, cx);
        }
        if let Some(size) = shell
            .workspaces
            .iter()
            .find_map(|w| w.store.regions.chat_font_size)
        {
            theme::set_chat_font_size(size, cx);
        }
        if let Some(width) = shell
            .workspaces
            .iter()
            .find_map(|w| w.store.regions.chat_width)
        {
            theme::set_chat_width(width, cx);
        }
        if shell.active_chat_pane(cx).is_some() {
            shell.focus_active_chat_composer(window, cx);
        }
        shell.sync_task_directories(cx);
        Ok(shell)
    }
    fn sync_chat_visibility(&self, show: bool, cx: &mut App) {
        let active = self.active_workspace(cx);
        let next: HashMap<_, _> = self
            .workspaces
            .iter()
            .filter(|state| show && Some(state.workspace.id) == active)
            .flat_map(|state| {
                let app: &App = cx;
                state
                    .panes
                    .iter()
                    .filter_map(move |(id, pane)| match &pane.read(app).content {
                        pane::PaneContent::PreviewChat(chat)
                            if content_pane_visible(state, id, app) =>
                        {
                            Some((chat.entity_id(), chat.downgrade()))
                        }
                        _ => None,
                    })
            })
            .collect();
        let mut previous = self.visible_chats.borrow_mut();
        for (id, chat) in &*previous {
            if !next.contains_key(id)
                && let Some(chat) = chat.upgrade()
            {
                chat.update(cx, |chat, cx| chat.set_chat_visible(false, cx));
            }
        }
        for (id, chat) in &next {
            if !previous.contains_key(id)
                && let Some(chat) = chat.upgrade()
            {
                chat.update(cx, |chat, cx| chat.set_chat_visible(true, cx));
            }
        }
        *previous = next;
    }

    fn retry_visible_read_only_acp(&self, cx: &mut Context<Self>) {
        for chat in self
            .visible_chats
            .borrow()
            .values()
            .filter_map(|chat| chat.upgrade())
        {
            if chat.read(cx).can_reopen_acp_history(cx) {
                chat.update(cx, |chat, cx| chat.reopen_acp_history(cx));
            }
        }
    }

    fn sync_content_selection(&self, cx: &mut Context<Self>) {
        let find_selected = self.active_workspace(cx).is_some()
            && self
                .find_state
                .borrow()
                .selected(&self.find_owner(cx))
                .is_some();
        self.sync_chat_visibility(!find_selected, cx);
        let mut visible: Vec<String> = self
            .workspaces
            .iter()
            .filter(|w| {
                (!find_selected || self.find_preview_file_overlay(cx))
                    && Some(w.workspace.id) == self.active_workspace(cx)
            })
            .flat_map(|state| {
                state
                    .panes
                    .iter()
                    .filter(|(id, pane)| {
                        matches!(
                            pane.read(cx).content,
                            pane::PaneContent::Content(_) | pane::PaneContent::Review(_)
                        ) && content_pane_visible(state, id, cx)
                    })
                    .map(|(id, _)| id.clone())
            })
            .collect();
        visible.sort();
        let current = self.content.read(cx).selected.clone();
        let selected = current
            .filter(|id| visible.contains(id))
            .or_else(|| visible.into_iter().next());
        let focus = selected
            .as_ref()
            .and_then(|id| {
                self.workspaces
                    .iter()
                    .find_map(|state| state.panes.get(id).map(|pane| pane.focus_handle(cx)))
            })
            .unwrap_or_else(|| self.focus.clone());
        self.content.update(cx, |content, cx| {
            content.set_focus_target(self.focus.clone(), focus);
            content.select(selected, cx);
        });
    }
    fn open_review(&mut self, event: &FileOpen, window: &mut Window, cx: &mut Context<Self>) {
        let Some(file) = &event.changed else { return };
        if !self.local {
            return;
        }
        let Some(state) = self
            .workspaces
            .iter_mut()
            .find(|w| w.workspace.id == event.workspace)
        else {
            return;
        };
        let id = format!("workspace-{}-review", state.workspace.layout_key);
        let mut created = false;
        let pane = state
            .panes
            .entry(id.clone())
            .or_insert_with(|| {
                created = true;
                let review = cx
                    .new(|cx| gitterm_gpui_review::ReviewView::new(Default::default(), window, cx));
                self.owner.update(cx, |owner, _| {
                    owner.reviews.insert(event.workspace, review.clone());
                });
                let pane = cx.new(|cx| {
                    Pane::new(
                        id.clone(),
                        "Review".into(),
                        PaneKind::Review(review),
                        event.workspace,
                        self.data.clone(),
                        window,
                        cx,
                    )
                });
                self.registry
                    .borrow_mut()
                    .insert(id.clone(), pane.downgrade());
                pane
            })
            .clone();
        let pane::PaneContent::Review(review) = &pane.read(cx).content else {
            unreachable!()
        };
        let review = review.clone();
        use gitterm_gpui_review::model::Group;
        let group = if file.staged {
            Group::Staged
        } else if file.status == "??" {
            Group::Untracked
        } else {
            Group::Unstaged
        };
        review.update(cx, |review, cx| {
            review.select_file((group, file.path.clone()), cx)
        });
        if created || review.read(cx).model().error.is_some() {
            self.owner
                .update(cx, |owner, cx| owner.reload_review(event.workspace, cx));
        }
        // Use the event's workspace even if selection changed before delivery.
        self.show_workspace_pane(event.workspace, &id, window, cx);
    }
    /// The OS folder picker (Iced's "Use macOS dialog…").
    pub(crate) fn pick_folder(
        &mut self,
        prompt: &str,
        purpose: workspace_sheet::FolderPickerPurpose,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.content.update(cx, |content, cx| {
            content.picker = true;
            content.sync_covers(window, cx);
        });
        let sheet = self.new_work_sheet.clone();
        let response = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(prompt.to_owned().into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let picked = match response.await {
                Ok(Ok(Some(paths))) => Ok(paths.first().cloned()),
                Ok(Ok(None)) => Ok(None),
                Ok(Err(error)) => Err(error),
                Err(error) => Err(error.into()),
            };
            _ = this.update_in(cx, |this, window, cx| {
                if purpose == workspace_sheet::FolderPickerPurpose::OpenFolder {
                    this.finish_folder_pick(picked, sheet, window, cx);
                } else {
                    this.finish_local_folder_pick(picked, sheet, purpose, window, cx);
                }
            });
        })
        .detach();
    }
    /// A folder chosen on this Mac (OS picker or in-app picker): back to the
    /// New workspace sheet that asked for it, else added as a local folder.
    pub(crate) fn finish_folder_pick(
        &mut self,
        picked: Result<Option<std::path::PathBuf>>,
        sheet: Option<Entity<workspace_sheet::WorkspaceSheet>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.finish_local_folder_pick(
            picked,
            sheet,
            workspace_sheet::FolderPickerPurpose::OpenFolder,
            window,
            cx,
        );
    }
    pub(crate) fn finish_local_folder_pick(
        &mut self,
        picked: Result<Option<std::path::PathBuf>>,
        sheet: Option<Entity<workspace_sheet::WorkspaceSheet>>,
        purpose: workspace_sheet::FolderPickerPurpose,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let live = chat::policy::is_live(cx);
        let query = content::client::FolderQuery::for_app(cx);
        cx.spawn_in(window, async move |this, cx| {
            // Live catalog mutations independently resolve and validate the picker path.
            let result = match picked {
                Ok(Some(path)) if !live => {
                    async {
                        let facts = query
                            .map_err(anyhow::Error::msg)?
                            .read(vec![path.clone()], None)
                            .await
                            .map_err(anyhow::Error::msg)?;
                        let fact = facts
                            .get(&path)
                            .filter(|fact| fact.is_directory == Some(true));
                        fact.and_then(|fact| fact.canonical_path.as_ref())
                            .map(|path| Some(std::path::PathBuf::from(path)))
                            .ok_or_else(|| anyhow::anyhow!("The selected folder is unavailable"))
                    }
                    .await
                }
                result => result,
            };
            _ = this.update_in(cx, |this, window, cx| {
                this.cover_sheet(this.new_work_sheet.is_some(), window, cx);
                if let Some(sheet) = sheet {
                    if this.new_work_sheet.as_ref() != Some(&sheet) {
                        return;
                    }
                    let (folder, error) = match result {
                        Ok(folder) => (folder, None),
                        Err(error) => (None, Some(format!("Pick folder: {error:#}"))),
                    };
                    sheet.update(cx, |sheet, cx| {
                        sheet.folder_picker_finished(folder, window, cx);
                        if let Some(error) = error {
                            sheet.show_error(error, cx);
                        }
                    });
                    return;
                }
                let result = result.and_then(|folder| {
                    if let Some(folder) = folder {
                        if chat::policy::is_live(cx) {
                            this.use_local_folder(purpose, folder, window, cx);
                        } else {
                            this.add_folder(folder, window, cx)?;
                        }
                    }
                    Ok(())
                });
                if let Err(error) = result {
                    let error = format!("Add folder: {error:#}");
                    eprintln!("{error}");
                    this.owner.update(cx, |owner, cx| {
                        owner.error = Some(error);
                        cx.notify();
                    });
                }
            });
        })
        .detach();
    }
    fn add_folder(
        &mut self,
        folder: std::path::PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let id = self
            .owner
            .update(cx, |owner, cx| owner.add_folder(folder, cx))?;
        self.mount_workspace(id, window, cx)?;
        self.reopen_workspace(id, window, cx);
        self.sync_git_visibility(false, cx);
        self.focus.focus(window, cx);
        cx.notify();
        Ok(())
    }
    pub(crate) fn mount_workspace(
        &mut self,
        id: WorkspaceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        if cx
            .try_global::<workspace_config::LiveWorkspaces>()
            .is_some()
            && self.owner.read(cx).stopped_workspaces.contains(&id)
            && self.workspaces.iter().any(|w| w.workspace.id == id)
        {
            self.reconcile_stopped_workspace(id, window, cx);
        }
        if !self.workspaces.iter().any(|w| w.workspace.id == id) {
            let workspace = self
                .data
                .workspaces(cx)
                .into_iter()
                .find(|w| w.id == id)
                .expect("added workspace");
            let mut session_ids = self
                .workspaces
                .iter()
                .flat_map(|w| w.sessions.iter().map(|s| s.id.token()))
                .collect();
            let mut state = build_workspace(
                workspace,
                self.data.clone(),
                &self.config_dir,
                self.owner.read(cx).writer(),
                &mut session_ids,
                window,
                cx,
            )?;
            self.registry.borrow_mut().extend(
                state
                    .panes
                    .iter()
                    .map(|(id, p)| (id.clone(), p.downgrade())),
            );
            load_workspace_layout(&mut state, window, cx)?;
            state.store.regions.resize_sidebar(self.sidebar_width);
            self._subscriptions.push(subscribe_git(&state, window, cx));
            self._subscriptions.push(subscribe_dock(&state, cx));
            self._subscriptions
                .push(observe_content_dock(&state.dock, cx));
            for pane in state.panes.values() {
                self._subscriptions
                    .push(sessions::subscribe(pane, window, cx));
                self._subscriptions
                    .push(cx.observe_in(pane, window, |shell, pane, window, cx| {
                        shell.wake_terminal(pane.clone(), window, cx);
                        cx.notify();
                    }));
            }
            self.workspaces.push(state);
            self.sync_workspace_machine_menu(id, cx);
        }
        self.sync_git_visibility(false, cx);
        self.focus.focus(window, cx);
        cx.notify();
        Ok(())
    }
    fn sync_git_visibility(&mut self, enter: bool, cx: &mut Context<Self>) {
        self.sync_work_watch(cx);
        let visible = self
            .workspaces
            .iter()
            .find(|w| Some(w.workspace.id) == self.active_workspace(cx))
            .is_some_and(|w| {
                (!w.store.regions.sidebar_collapsed
                    && w.store.regions.sidebar_mode == SidebarMode::Git)
                    || self
                        .selected_files
                        .get(&w.workspace.id)
                        .is_some_and(|file| file.changed.is_some())
            });
        let active = self.active_workspace(cx);
        for state in &self.workspaces {
            if let Some(git) = state
                .panes
                .get(&format!("workspace-{}-git", state.workspace.layout_key))
                .and_then(|pane| pane.read(cx).git.clone())
            {
                let shown = active == Some(state.workspace.id)
                    && !state.store.regions.sidebar_collapsed
                    && state.store.regions.sidebar_mode == SidebarMode::Git
                    && !safe_mode::active(cx);
                git.update(cx, |git, cx| git.set_visible(shown, cx));
            }
        }
        self.sync_task_rail_worktrees(cx);
        let reviews: Vec<_> = self
            .workspaces
            .iter()
            .map(|w| {
                (
                    w.workspace.id,
                    Some(w.workspace.id) == self.active_workspace(cx)
                        && pane_visible(w, "review", cx),
                )
            })
            .collect();
        let files_workspace = self
            .workspaces
            .iter()
            .find(|state| {
                active == Some(state.workspace.id)
                    && !state.store.regions.sidebar_collapsed
                    && state.store.regions.sidebar_mode == SidebarMode::Files
            })
            .map(|state| state.workspace.id);
        self.owner.update(cx, |owner, cx| {
            owner.set_git_visible(visible, enter, cx);
            owner.set_files_visible(files_workspace, cx);
            for (workspace, visible) in reviews {
                owner.set_review_visible(workspace, visible, cx);
            }
        });
    }

    fn refresh_repo_capability(&mut self, cx: &mut Context<Self>) {
        use gitterm_core::remote::repo::CAPABILITY;
        let Some(session) = cx
            .try_global::<stage4_live::Stage4Live>()
            .and_then(stage4_live::Stage4Live::agent_session)
        else {
            return;
        };
        let Some(runtime) = self.owner.read(cx).repo_executor() else {
            return;
        };
        let previous = session.has_capability(CAPABILITY);
        let handshaking = session.clone();
        let handshake = runtime.spawn(async move { handshaking.handshake().await });
        cx.spawn(async move |shell, cx| {
            if let Ok(Ok(handshake)) = handshake.await {
                let capable = handshake
                    .capabilities
                    .iter()
                    .any(|capability| capability == CAPABILITY);
                _ = shell.update(cx, |shell, cx| {
                    if shell.owner.update(cx, |owner, cx| {
                        owner.notification_agent_version(
                            None,
                            handshake.agent_version,
                            handshake.capabilities,
                        );
                        owner.set_repo_capability(capable, previous, cx)
                    }) {
                        shell.sync_git_visibility(false, cx);
                    }
                });
            }
        })
        .detach();
    }
    /// Every pane holding a task session, in workspace and session order.
    fn task_panes(&self, cx: &App) -> Vec<task_host::TaskPane> {
        let active = self.active_workspace(cx);
        let catalog = self.owner.read(cx).iced_catalog();
        self.workspaces
            .iter()
            .flat_map(|state| {
                state.sessions.iter().filter_map(move |session| {
                    let pane = state.panes.get(&session_pane_id(session.id))?.read(cx);
                    let target = pane.task_session(cx)?;
                    let task_id = target.task_id?;
                    let label = catalog
                        .and_then(|catalog| {
                            catalog.tab_checkout_name(state.workspace.id, session.id)
                        })
                        .unwrap_or(&pane.title)
                        .to_owned();
                    Some(task_host::TaskPane {
                        task_id,
                        session: gitterm_core::task_host::OpenSession {
                            session_id: target.task_session_id,
                            label,
                            workspace: state.workspace.name.clone(),
                            is_active: active == Some(state.workspace.id)
                                && state.active_session == Some(session.id),
                        },
                    })
                })
            })
            .collect()
    }
    /// Pushes [`Self::task_panes`] to the task host when they changed.
    fn sync_task_panes(&mut self, cx: &mut Context<Self>) {
        #[cfg(test)]
        idle_redraw_tests::TASK_PANE_SYNCS.set(idle_redraw_tests::TASK_PANE_SYNCS.get() + 1);
        self.sync_notification_view(false, cx);
        let Some(host) = cx
            .try_global::<task_host::GpuiTaskHost>()
            .map(|host| host.0.clone())
        else {
            #[cfg(test)]
            if cx.try_global::<browser::FixtureHost>().is_some() {
                self.sync_browser_callers(cx);
            }
            return;
        };
        let callers = self.terminal_callers(cx);
        host.update(cx, |host, _| host.terminal_callers = callers);
        self.sync_browser_callers(cx);
        let panes = self.task_panes(cx);
        if host.read(cx).panes() != panes.as_slice() {
            host.update(cx, |host, cx| host.set_panes(panes, cx));
        }
    }
    fn terminal_callers(&self, cx: &App) -> Vec<gitterm_core::delegation_state::Caller> {
        let owner = &self.owner;
        self.workspaces
            .iter()
            .flat_map(|state| {
                let bottom = bottom_pane_ids(state, cx);
                state.sessions.iter().filter_map(move |session| {
                    let id = session_pane_id(session.id);
                    if bottom.contains(&id) {
                        return None;
                    }
                    let pane = state.panes.get(&id)?.read(cx);
                    if !matches!(pane.content, pane::PaneContent::Terminal(_)) || pane.exited {
                        return None;
                    }
                    let target = pane.session.clone()?;
                    let saved = owner.read(cx).iced_workspace(state.workspace.id)?;
                    let home = std::path::PathBuf::from(saved.home_dir());
                    Some(gitterm_core::delegation_state::Caller {
                        tab: gitterm_core::delegations::CallerTab {
                            session_uid: target.session_uid.clone(),
                            chat_session_id: pane.chat_session_id.clone(),
                            workspace: saved.name.clone(),
                            cwd: pane.task_folder(cx)?,
                            remote: false,
                            home: home.clone(),
                            repos: saved.repos.iter().map(std::path::PathBuf::from).collect(),
                        },
                        target,
                        workspace_uid: state.runtime_uid,
                        local_root: Some(home),
                    })
                })
            })
            .collect()
    }
    fn active_workspace(&self, cx: &App) -> Option<WorkspaceId> {
        self.owner.read(cx).model.active()
    }
    fn active(&self, cx: &App) -> &WorkspaceDock {
        self.workspaces
            .iter()
            .find(|w| Some(w.workspace.id) == self.active_workspace(cx))
            .expect("active workspace exists")
    }
    fn select_workspace(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self
            .visible_workspace_indices(cx)
            .get(index)
            .map(|&i| self.workspaces[i].workspace.id)
        {
            self.pick_workspace_id(id, window, cx);
        }
    }
    fn select_workspace_id(
        &mut self,
        id: WorkspaceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.owner.read(cx).workspace_save_pending {
            return;
        }
        self.pending_pick = None;
        if !self.settle_active_park(id, window, cx) {
            return;
        }
        let changed = Some(id) != self.active_workspace(cx);
        if changed || self.new_work_sheet.is_some() || self.settings_sheet.is_some() {
            self.session_picker = None;
            self.picker_subscription = None;
            self.park_sheet = None;
            self.park_subscription = None;
            self.new_work_sheet = None;
            self.new_work_subscription = None;
            self.settings_sheet = None;
            self.settings_subscription = None;
            self.cover_sheet(false, window, cx);
        }
        self.owner.update(cx, |owner, cx| {
            owner.dispatch(Intent::Activate(id), Instant::now(), cx)
        });
        if changed {
            self.ensure_active_remote_connection(cx);
            if cx
                .try_global::<workspace_config::LiveWorkspaces>()
                .is_some_and(|live| live.0.uses_agent_catalog())
                && self.live_chat_enabled(cx)
            {
                self.mount_saved_mirror_tabs(id, window, cx);
            }
        }
        self.refresh_saved_facts(cx);
        self.selected_task = self
            .active(cx)
            .active_session
            .and_then(|id| self.session_task(id, cx));
        self.remember_context(self.selected_task.clone());
        self.load_active_iced_history(true, window, cx);
        self.persist_live_selection(id, None, cx);
        self.sync_git_visibility(false, cx);
        self.sync_content_selection(cx);
        if !self.focus_active_chat_composer(window, cx) {
            self.focus.focus(window, cx);
        }
        cx.notify();
    }
    fn select_session(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.workspaces.is_empty() {
            return;
        }
        if let Some(session) = self.strip_input(cx).sessions.get(index) {
            self.select_session_id(session.id, window, cx);
        }
    }
    /// Makes session `id` of the active workspace the active one, the pane
    /// the dock shows, and its task the selected one. Callers holding an id
    /// use this: `select_session` indexes the strip, which lists only the
    /// selected task's sessions.
    fn select_session_id(&mut self, id: SessionId, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(workspace) = self.activate_session_id(id, window, cx) {
            if let Some(pane) = self.active_chat_pane(cx)
                && let pane::PaneContent::PreviewChat(chat) = &pane.read(cx).content
            {
                chat.clone()
                    .update(cx, |chat, cx| chat.reopen_acp_history(cx));
            }
            self.persist_live_selection(workspace, Some(id), cx);
        }
    }
    /// Runtime focus also serves failed-close recovery, which must not enqueue
    /// another write and replace the close failure with a selection-save error.
    fn activate_session_id(
        &mut self,
        id: SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<WorkspaceId> {
        if self.owner.read(cx).workspace_save_pending {
            return None;
        }
        self.pending_pick = None;
        let active = self.active_workspace(cx);
        let state = self
            .workspaces
            .iter_mut()
            .find(|w| Some(w.workspace.id) == active)
            .filter(|w| w.sessions.iter().any(|s| s.id == id))?;
        let workspace = state.workspace.id;
        self.activate_session_context(workspace, id, cx);
        self.workspace_mut_for_context(workspace).active_session = Some(id);
        self.selected_task = self.session_task(id, cx);
        self.remember_context(self.selected_task.clone());
        if let Some(task) = &self.selected_task {
            self.task_last_session.insert(task.clone(), id);
        }
        self.sync_task_git_changes(cx);
        self.show_pane(&session_pane_id(id), window, cx);
        if let Some(pane) = self.session_viewer_pane(workspace, cx) {
            self.show_workspace_pane(workspace, &pane, window, cx);
        }
        self.load_active_iced_history(true, window, cx);
        if self.active_chat_pane(cx).is_some() {
            self.focus_active_chat_composer(window, cx);
        }
        Some(workspace)
    }
    fn new_claude_chat(
        &mut self,
        history: Option<chat::SavedChat>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.owner.read(cx).workspace_save_pending {
            return;
        }
        if !self.local {
            return;
        }
        let Some(workspace) = self.active_workspace(cx) else {
            return;
        };
        if history.is_none()
            && self.live_chat_enabled(cx)
            && self
                .owner
                .read(cx)
                .iced_workspace(workspace)
                .is_some_and(|saved| {
                    saved.is_legacy_remote() || remote_workspaces::name(saved).is_some()
                })
        {
            self.open_remote_session_terminal(
                gitterm_core::remote::launch::SessionKind::Claude,
                window,
                cx,
            );
            return;
        }
        if self.live_chat_enabled(cx)
            && self
                .owner
                .read(cx)
                .iced_workspace(workspace)
                .is_some_and(|w| {
                    !w.is_legacy_remote() && workspace_config::workspace_remote_id(w).is_none()
                })
        {
            if let Err(error) = self.new_live_claude_chat(workspace, history, window, cx) {
                self.owner.update(cx, |owner, cx| {
                    owner.error = Some(format!("Open Claude chat: {error:#}"));
                    cx.notify();
                });
            }
            return;
        }
        let remote = match self.remote_chat_binding(workspace, cx) {
            Ok(binding) => binding,
            Err(error) => {
                self.owner.update(cx, |owner, cx| {
                    owner.error = Some(format!("Start remote chat: {error:#}"));
                    cx.notify();
                });
                return;
            }
        };
        let cwd = remote
            .as_ref()
            .and_then(|_| {
                self.owner
                    .read(cx)
                    .iced_workspace(workspace)
                    .map(|w| std::path::PathBuf::from(&w.dir))
            })
            .or_else(|| self.session_working_directory(workspace, cx))
            .or_else(|| self.data.terminal_cwd(workspace, cx));
        let Some(cwd) = cwd else {
            return;
        };
        let Some(preview) = self.owner.read(cx).preview() else {
            return;
        };
        let shutdown = self.owner.read(cx).chat_shutdown.clone();
        let view = cx.new(|cx| match history {
            Some(saved) => chat::ChatPane::history(shutdown, saved, window, cx),
            None => chat::ChatPane::new(shutdown, preview, cwd, window, cx),
        });
        view.update(cx, |view, cx| view.bind_remote(remote, cx));
        let target = view.read(cx).target();
        let owner = self.owner.clone();
        self._subscriptions.push(
            cx.subscribe(&view, move |_, _, saved: &chat::SavedChat, cx| {
                owner.update(cx, |owner, cx| owner.save_chat(saved.clone(), cx));
            }),
        );
        // Iced flushes a chat's held results when its turn ends.

        self.owner.update(cx, |owner, cx| {
            owner.chats.insert(target.session_uid.clone(), view.clone());
            cx.notify();
        });
        let id = SessionId::allocate();
        let pane_id = session_pane_id(id);
        let pane = cx.new(|cx| {
            Pane::new(
                pane_id.clone(),
                "Claude preview".into(),
                PaneKind::PreviewChat(view),
                workspace,
                self.data.clone(),
                window,
                cx,
            )
            .with_runtime_session(id)
        });
        self._subscriptions
            .push(sessions::subscribe(&pane, window, cx));
        self.registry
            .borrow_mut()
            .insert(pane_id.clone(), pane.downgrade());
        let state = self
            .workspaces
            .iter_mut()
            .find(|state| state.workspace.id == workspace)
            .expect("selected workspace");
        state.panes.insert(pane_id.clone(), pane);
        state.sessions.push(Session {
            id,
            title: "Claude preview".into(),
            kind: data::SessionKind::Chat,
        });
        self.activate_session_context(workspace, id, cx);
        self.workspace_mut_for_context(workspace).active_session = Some(id);
        self.show_pane(&pane_id, window, cx);
    }
    fn new_live_claude_chat(
        &mut self,
        workspace: WorkspaceId,
        history: Option<chat::SavedChat>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        use anyhow::Context as _;
        if let Some(saved) = history
            && let Some(id) = saved.session_id
        {
            let mut tab = self
                .owner
                .read(cx)
                .iced_workspace(workspace)
                .and_then(|row| {
                    row.tabs
                        .iter()
                        .find(|tab| tab.chat_session_id.as_ref() == Some(&id))
                })
                .cloned()
                .unwrap_or_else(|| {
                    chat::resume::tab(
                        &saved.cwd,
                        uuid::Uuid::new_v4().to_string(),
                        Some(id.clone()),
                    )
                });
            if let Some(config) = self.owner.read(cx).iced_catalog().and_then(|catalog| {
                chat::saved_history_config(catalog.workspaces(), Some(&id)).cloned()
            }) {
                tab.agent_config = Some(config);
            }
            return self.mount_opened_live_chat(workspace, tab, None, window, cx);
        }
        let cwd = self
            .session_working_directory(workspace, cx)
            .or_else(|| self.data.terminal_cwd(workspace, cx))
            .context("Chat checkout unavailable")?;
        let mut tab = chat::resume::tab(&cwd, uuid::Uuid::new_v4().to_string(), None);
        tab.agent_config = Some(chat::initial_live_config(cx));
        self.mount_live_chat(workspace, tab, None, true, window, cx)
    }

    fn active_saved_workspace_target(
        &self,
        cx: &App,
    ) -> Option<workspace_config::SavedWorkspaceTarget> {
        let workspace = self.active_workspace(cx)?;
        let saved = self
            .owner
            .read(cx)
            .saved_workspace_for_edit(workspace)
            .ok()?;
        Some(workspace_config::SavedWorkspaceTarget::of(saved))
    }

    fn persist_live_selection(
        &mut self,
        workspace: WorkspaceId,
        session: Option<SessionId>,
        cx: &mut Context<Self>,
    ) {
        if self
            .owner
            .read(cx)
            .saved_workspace_for_edit(workspace)
            .is_err()
        {
            return;
        }
        let tab = if let Some(session) = session {
            let state = self.workspace(workspace);
            if bottom_pane_ids(state, cx).contains(&session_pane_id(session))
                || self.run_tabs.contains_key(&session_pane_id(session))
            {
                return;
            }
            let owner = self.owner.read(cx);
            let Some(tab) = owner.iced_tab(workspace, session) else {
                return;
            };
            Some(workspace_config::SavedTabTarget::of(tab))
        } else {
            None
        };
        self.save_live_session_edit(
            workspace,
            gitterm_core::workspace_config::DesktopSessionEdit::Select(None),
            tab,
            cx,
        );
    }

    fn persist_live_local_terminal(
        &mut self,
        workspace: WorkspaceId,
        id: SessionId,
        bottom: bool,
        cx: &mut Context<Self>,
    ) {
        use gitterm_core::workspace_config::{DesktopSessionEdit, WorkspaceTabConfig};
        let Some(saved) = self.owner.read(cx).iced_workspace(workspace) else {
            return;
        };
        if saved.is_legacy_remote() || workspace_config::workspace_remote_id(saved).is_some() {
            return;
        }
        let state = self.workspace(workspace);
        let Some(pane) = state.panes.get(&session_pane_id(id)) else {
            return;
        };
        let pane = pane.read(cx);
        let Some(cwd) = pane.task_folder(cx) else {
            return;
        };
        let edit = if bottom {
            DesktopSessionEdit::OpenBottom {
                terminal: pane
                    .bottom_terminal_config(cx)
                    .expect("persisted terminal directory"),
                initial_tabs: if saved.tabs.is_empty() {
                    self.live_workspace_tabs(state.runtime_uid, cx)
                } else {
                    vec![]
                },
            }
        } else {
            let Some(target) = &pane.session else { return };
            let tab = WorkspaceTabConfig::from_terminal(
                &cwd,
                &cwd,
                pane.startup_command.as_deref(),
                target,
                pane.chat_session_id.clone(),
                false,
            );
            // An empty V6 inventory restores a default shell in Iced. Keep
            // that shell when its first additional tab makes the inventory explicit.
            let mut tabs = if saved.tabs.is_empty() {
                self.live_workspace_tabs(state.runtime_uid, cx)
                    .into_iter()
                    .filter(|t| t.session_uid != tab.session_uid)
                    .collect()
            } else {
                vec![]
            };
            tabs.push(tab);
            DesktopSessionEdit::OpenTabs(tabs)
        };
        self.save_live_session_edit(workspace, edit, None, cx);
    }

    fn live_mounted_tab_updates(
        &self,
        workspace: WorkspaceId,
        cx: &App,
    ) -> Vec<workspace_config::TabUpdate> {
        let owner = self.owner.read(cx);
        let Some(saved) = owner.iced_workspace(workspace) else {
            return vec![];
        };
        let state = self.workspace(workspace);
        self.live_workspace_tabs(state.runtime_uid, cx)
            .into_iter()
            .filter_map(|tab| {
                let at = tab
                    .session_uid
                    .as_ref()
                    .and_then(|uid| {
                        saved
                            .tabs
                            .iter()
                            .find(|saved| saved.session_uid.as_ref() == Some(uid))
                    })
                    .or_else(|| {
                        let pane_session = state.sessions.iter().find(|session| {
                            state
                                .panes
                                .get(&session_pane_id(session.id))
                                .is_some_and(|pane| {
                                    pane.read(cx).session.as_ref().is_some_and(|target| {
                                        tab.session_uid.as_ref() == Some(&target.session_uid)
                                    })
                                })
                        })?;
                        owner.iced_tab(workspace, pane_session.id)
                    })?;
                Some((workspace_config::SavedTabTarget::of(at), tab))
            })
            .collect()
    }

    fn save_live_session_edit(
        &mut self,
        workspace: WorkspaceId,
        edit: gitterm_core::workspace_config::DesktopSessionEdit,
        selected: Option<workspace_config::SavedTabTarget>,
        cx: &mut Context<Self>,
    ) {
        if !self.live_chat_enabled(cx) {
            return;
        }
        let saved = match self.owner.read(cx).saved_workspace_for_edit(workspace) {
            Ok(saved) => saved,
            Err(error) => {
                self.owner.update(cx, |owner, cx| {
                    owner.error = Some(format!("Save workspace sessions: {error}"));
                    cx.notify();
                });
                return;
            }
        };
        let binding = workspace_config::SavedWorkspaceTarget::of(saved);
        let Some(store) = cx
            .try_global::<workspace_config::LiveWorkspaces>()
            .map(|s| s.0.clone())
        else {
            self.owner.update(cx, |owner, cx| {
                owner.error =
                    Some("Save workspace sessions: Live workspace store unavailable".into());
                cx.notify();
            });
            return;
        };
        let selection = matches!(
            &edit,
            gitterm_core::workspace_config::DesktopSessionEdit::Select(_)
        );
        let expand_console = matches!(
            &edit,
            gitterm_core::workspace_config::DesktopSessionEdit::OpenBottom { .. }
        );
        let mounted = if !selection
            && !saved.is_legacy_remote()
            && workspace_config::workspace_remote_id(saved).is_none()
        {
            self.live_mounted_tab_updates(workspace, cx)
        } else {
            vec![]
        };
        let root = store.root().to_path_buf();
        let keys = store.repo_keys();
        // Enqueue on the UI turn so a later action cannot overtake this edit.
        let receipt = store.edit_runtime_workspaces(move |file| {
            use gitterm_core::workspace_config::DesktopSessionEdit;
            let key_for = |dir: &str,
                           location: Option<
                &gitterm_core::remote::config::WorkspaceLocationConfig,
            >| {
                workspace_config::catalog_repo_key(dir, location, keys.as_deref())
            };
            let (index, witness) = binding.write_address(file)?;
            let witness = witness.map(str::to_owned);
            let tabs = &file.workspaces[index].tabs;
            let edit = if let Some(selected) = selected {
                let at = selected
                    .index(tabs)?
                    .ok_or("Selected main tab is no longer open")?;
                DesktopSessionEdit::Select(Some(at))
            } else {
                edit
            };
            let mounted = workspace_config::resolve_tab_updates(tabs, mounted)?;
            if !mounted.is_empty() {
                file.edit_desktop_sessions_with_repo_keys(
                    binding.target(),
                    witness.as_deref(),
                    DesktopSessionEdit::RefreshTabs(mounted),
                    key_for,
                )?;
            }
            file.edit_desktop_sessions_with_repo_keys(
                binding.target(),
                witness.as_deref(),
                edit,
                key_for,
            )
        });
        // Iced add_bottom_terminal also saves the expanded console setting.
        let settings = expand_console
            .then(|| stage4_live::save_settings(cx, |settings| settings.console_expanded = true))
            .flatten();
        if !selection {
            self.owner
                .update(cx, |owner, _| owner.begin_workspace_save());
        }
        let saved = cx.background_executor().spawn(async move {
            let file = receipt.wait_ordered();
            let settings = settings.map(|receipt| receipt()).transpose();
            (file, settings)
        });
        cx.spawn(async move |shell, cx| {
            let (result, settings) = saved.await;
            let _ = shell.update(cx, |shell, cx| {
                shell.owner.update(cx, |owner, cx| {
                    if !selection {
                        owner.finish_workspace_save(cx);
                    }
                    match result {
                        // Selection already lives in the runtime model. Applying
                        // its old full snapshot could revert a later inventory
                        // acknowledgement, and Iced never blocks rapid picks.
                        Ok(file) if !selection => {
                            owner.apply_desktop_ack(&root, file, cx);
                        }
                        Ok(_) => {}
                        Err(error) => {
                            owner.error = Some(format!("Save workspace sessions: {error}"));
                            cx.notify();
                        }
                    }
                    if let Err(error) = settings {
                        owner.error = Some(format!("Save expanded console: {error}"));
                        cx.notify();
                    }
                });
            });
        })
        .detach();
    }

    fn new_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.launch_remote_agent_terminal(None, window, cx) {
            return;
        }
        if let Some(saved) = self
            .active_workspace(cx)
            .and_then(|id| self.owner.read(cx).iced_workspace(id))
            .filter(|saved| saved.is_legacy_remote())
        {
            if !self.live_chat_enabled(cx) {
                self.preview_unavailable("Remote terminal", cx);
                return;
            }
            // Iced NewPlainTab falls back to a local plain terminal for legacy SSH.
            let workspace = self.active(cx).workspace.id;
            let cwd = self
                .session_working_directory(workspace, cx)
                .unwrap_or_else(|| saved.dir.clone().into());
            self.new_terminal_at(DockPlacement::Center, Some(cwd), window, cx);
            self.persist_remote_tabs(workspace, cx);
            return;
        }
        self.new_terminal_in(DockPlacement::Center, window, cx);
    }
    fn new_terminal_in(
        &mut self,
        placement: DockPlacement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.new_terminal_at(placement, None, window, cx);
    }
    fn new_terminal_at(
        &mut self,
        placement: DockPlacement,
        cwd: Option<std::path::PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.new_terminal_launch(placement, cwd, None, window, cx);
    }
    fn new_terminal_launch(
        &mut self,
        placement: DockPlacement,
        cwd: Option<std::path::PathBuf>,
        launch: Option<PaneStart>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.workspaces.iter().any(|state| state.on_bar()) {
            return;
        }
        let Some(workspace) = self.active_workspace(cx) else {
            return;
        };
        self.new_terminal_launch_in(workspace, placement, cwd, launch, window, cx);
    }
    fn new_terminal_launch_in(
        &mut self,
        workspace: WorkspaceId,
        placement: DockPlacement,
        cwd: Option<std::path::PathBuf>,
        launch: Option<PaneStart>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.owner.read(cx).workspace_save_pending
            || !self.local
            || !self.workspaces.iter().any(|state| {
                state.workspace.id == workspace
                    && (state.on_bar() || state.parked.as_ref().is_some_and(|p| p.running))
            })
        {
            return;
        }
        let focus = !matches!(&launch, Some(PaneStart::Adopt { focus: false, .. }));
        let live = self.live_chat_enabled(cx);
        let transient_run =
            live && matches!(&launch, Some(PaneStart::Launch(_) | PaneStart::Run(_)));
        let used: HashSet<_> = self
            .workspaces
            .iter()
            .flat_map(|w| w.sessions.iter().map(|s| s.id.token()))
            .collect();
        let inherited = (placement == DockPlacement::Center && launch.is_none())
            .then(|| self.session_working_directory(workspace, cx))
            .flatten();
        let previous = self.workspace(workspace).active_session;
        let Some(cwd) = cwd
            .or(inherited)
            .or_else(|| self.data.terminal_cwd(workspace, cx))
        else {
            self.owner.update(cx, |owner, cx| {
                owner.error =
                    Some("Remote workspace sessions are read-only in this preview".into());
                cx.notify();
            });
            return;
        };
        // A Live action may have just added this tab to the V6 document.
        // Use its imported identity so the local layout cannot restore it twice.
        let imported = (placement == DockPlacement::Center)
            .then(|| {
                cx.try_global::<workspace_config::LiveWorkspaces>()
                    .and_then(|_| {
                        let owner = self.owner.read(cx);
                        let saved = owner.iced_workspace(workspace)?;
                        self.owner
                            .read(cx)
                            .iced_sessions(workspace)
                            .into_iter()
                            .zip(&saved.tabs)
                            .find(|(session, tab)| {
                                !used.contains(&session.id.token())
                                    && match &launch {
                                        Some(PaneStart::Adopt { target, .. }) => {
                                            tab.session_uid.as_deref() == Some(&target.session_uid)
                                        }
                                        _ => {
                                            self.known_repo_path(Path::new(&tab.dir))
                                                == self.known_repo_path(&cwd)
                                        }
                                    }
                            })
                            .map(|(session, tab)| (session.id, tab.clone()))
                    })
            })
            .flatten();
        let persisted_identity = imported
            .as_ref()
            .and_then(|(_, tab)| tab.session_uid.clone());
        let session_uid = match &launch {
            Some(PaneStart::Adopt { target, .. }) => target.session_uid.clone(),
            Some(PaneStart::RestoreBottom { session_uid, .. }) => session_uid.clone(),
            _ => persisted_identity
                .clone()
                .unwrap_or_else(terminal_setup::fresh_terminal_uid),
        };
        let id = imported
            .as_ref()
            .map(|(id, _)| *id)
            .unwrap_or_else(SessionId::allocate);
        let state = self
            .workspaces
            .iter_mut()
            .find(|w| w.workspace.id == workspace)
            .unwrap();
        let layout_seed = if placement == DockPlacement::Center && live {
            format!("{}:tab:{session_uid}", state.workspace.layout_key)
        } else {
            cwd.to_string_lossy().into_owned()
        };
        let layout_id = state.store.layout_id(id).unwrap_or_else(|| {
            let mut layout_id = layout::stable_path_hash(Path::new(&layout_seed));
            while state.store.has_layout_id(layout_id) {
                layout_id = layout_id.wrapping_add(1);
            }
            layout_id
        });
        if !transient_run {
            state.store.bind_session(layout_id, id);
            if placement == DockPlacement::Bottom {
                state.store.bind_bottom_source(id, cwd.clone());
            }
        }
        let title = cwd
            .file_name()
            .unwrap_or(cwd.as_os_str())
            .to_string_lossy()
            .into_owned();
        let pane_id = session_pane_id(id);
        let pane = cx.new(|cx| {
            Pane::new(
                pane_id.clone(),
                title.clone(),
                if matches!(
                    &launch,
                    Some(PaneStart::Launch(_) | PaneStart::Run(_) | PaneStart::Adopt { .. })
                ) {
                    PaneKind::StoppedTerminal(cwd.clone(), true)
                } else if placement == DockPlacement::Bottom {
                    PaneKind::BottomTerminal(
                        cwd.clone(),
                        Some((
                            session_uid.clone(),
                            matches!(
                                launch,
                                Some(PaneStart::RestoreBottom { reattach: true, .. })
                            ),
                        )),
                    )
                } else {
                    PaneKind::CenterTerminal(cwd.clone(), Some((session_uid.clone(), false)))
                },
                state.workspace.id,
                self.data.clone(),
                window,
                cx,
            )
            .with_runtime_session(id)
        });
        if placement == DockPlacement::Bottom {
            pane.update(cx, |pane, cx| {
                pane.browser_owner_label = Some(browser::bottom_label(&cwd));
                if let Some(PaneStart::RestoreBottom { extra, .. }) = &launch {
                    pane.bottom_extra = Some(extra.clone());
                } else if !transient_run
                    && cx
                        .try_global::<workspace_config::LiveWorkspaces>()
                        .is_some_and(|live| live.0.uses_agent_catalog())
                {
                    pane.bottom_extra
                        .get_or_insert_with(Default::default)
                        .insert(
                            gitterm_core::remote::catalog::CATALOG_TAB_ID.into(),
                            uuid::Uuid::new_v4().to_string().into(),
                        );
                }
            });
        }
        if let Some((_, tab)) = imported {
            pane.update(cx, |pane, _| pane.imported_tab = Some(tab));
        }
        self._subscriptions
            .push(sessions::subscribe(&pane, window, cx));
        self._subscriptions
            .push(cx.observe_in(&pane, window, |shell, pane, window, cx| {
                shell.wake_terminal(pane.clone(), window, cx);
                cx.notify();
            }));
        self.registry
            .borrow_mut()
            .insert(pane_id.clone(), pane.downgrade());
        state.panes.insert(pane_id.clone(), pane);
        state.sessions.push(Session {
            id,
            title,
            kind: data::SessionKind::Terminal,
        });
        // Run panes are transient, as Iced's BottomTerminal.run entries are.
        if !transient_run {
            state
                .store
                .terminals
                .as_mut()
                .expect("local sessions")
                .push(match &launch {
                    Some(PaneStart::Adopt {
                        startup_command,
                        target,
                        ..
                    }) => layout::TerminalSession {
                        id: layout_id,
                        cwd,
                        startup_command: startup_command.clone(),
                        task_id: target.task_id.clone(),
                        task_session_id: target.task_session_id.clone(),
                        bottom: placement == DockPlacement::Bottom,
                        session_uid: Some(target.session_uid.clone()),
                        chat_session_id: None,
                    },
                    _ => layout::TerminalSession {
                        id: layout_id,
                        cwd,
                        startup_command: None,
                        task_id: None,
                        task_session_id: None,
                        bottom: placement == DockPlacement::Bottom,
                        session_uid: state.panes[&pane_id]
                            .read(cx)
                            .session
                            .as_ref()
                            .map(|t| t.session_uid.clone()),
                        chat_session_id: None,
                    },
                });
        }
        if focus && placement == DockPlacement::Center {
            state.active_session = Some(id);
        }
        if placement == DockPlacement::Bottom {
            let pane = state.panes[&pane_id].clone();
            state.dock.update(cx, |dock, cx| {
                dock.add_panel_view(panel_handle(pane), placement, None, window, cx);
            });
            state.store.regions.bottom_visible = true;
            state.store.regions.bottom_opened = true;
        }
        let plain = launch.is_none();
        match launch {
            Some(PaneStart::Launch(launch)) => {
                let pane = self.workspace(workspace).panes[&pane_id].clone();
                self.launch_run_terminal(&pane, launch, None, placement, window, cx);
            }
            Some(PaneStart::Run(launch)) => {
                let pane = self.workspace(workspace).panes[&pane_id].clone();
                self.launch_run_terminal(&pane, launch, Some(id), placement, window, cx);
            }
            Some(PaneStart::Adopt { view, target, .. }) => {
                let pane = self.workspace(workspace).panes[&pane_id].clone();
                self.adopt_terminal_view(&pane, view, target, window, cx);
            }
            None | Some(PaneStart::RestoreBottom { .. }) => {}
        }
        if focus && placement == DockPlacement::Center {
            self.workspace_mut_for_context(workspace).active_session = previous;
            self.activate_session_context(workspace, id, cx);
            self.workspace_mut_for_context(workspace).active_session = Some(id);
        }
        if !focus {
            // A background worker belongs in the strip, outside the visible dock.
            cx.notify();
        } else if self.workspace(workspace).on_bar() {
            self.show_workspace_pane(workspace, &pane_id, window, cx);
        } else {
            // Keep-running workspaces receive their tab without taking focus.
            let state = self.workspace(workspace);
            let pane = state.panes[&pane_id].clone();
            state.dock.update(cx, |dock, cx| {
                dock.add_panel_view(panel_handle(pane), placement, None, window, cx);
            });
        }
        if placement == DockPlacement::Center && !transient_run {
            self.owner.update(cx, |owner, _| {
                owner.bind_mounted_caller(workspace, session_uid, id)
            });
        }
        if plain && persisted_identity.is_none() {
            self.persist_live_local_terminal(workspace, id, placement == DockPlacement::Bottom, cx);
        }
    }
    /// Iced opens a tab for a launched task session; GPUI adopts the task
    /// host's terminal into a new center pane of the active workspace. A
    /// shell that cannot hold one leaves it with the host, which stops it
    /// at quit.
    fn adopt_task_terminal(
        &mut self,
        host: &Entity<task_host::TaskHostOwner>,
        launched: &task_host::TerminalLaunched,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<Pane>> {
        if !self.workspaces.iter().any(|state| state.on_bar()) {
            return None;
        }
        let workspace = self.active_workspace(cx)?;
        self.adopt_task_terminal_in(workspace, host, launched, window, cx)
    }
    fn adopt_task_terminal_in(
        &mut self,
        workspace: WorkspaceId,
        host: &Entity<task_host::TaskHostOwner>,
        launched: &task_host::TerminalLaunched,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<Pane>> {
        if self.owner.read(cx).workspace_save_pending || !self.local {
            return None;
        }
        let view = host.update(cx, |host, _| host.take_terminal(&launched.session_id))?;
        let target = launched.target.clone();
        self.new_terminal_launch_in(
            workspace,
            DockPlacement::Center,
            Some(launched.cwd.clone()),
            Some(PaneStart::Adopt {
                view,
                target,
                startup_command: launched.startup_command.clone(),
                focus: launched.focus,
            }),
            window,
            cx,
        );
        // Update exactly the pane holding this launch, never a neighbour.
        let pane = self
            .workspace(workspace)
            .panes
            .values()
            .find(|pane| pane.read(cx).session.as_ref() == Some(&launched.target))?
            .clone();
        pane.update(cx, |pane, cx| {
            pane.startup_command = launched.startup_command.clone();
            pane.chat_session_id = launched.chat_session_id.clone();
            pane.title = launched.title.clone();
            pane.worker_attach = launched.worker_attach;
            cx.notify();
        });
        let id = self
            .workspace(workspace)
            .sessions
            .iter()
            .find(|s| self.workspace(workspace).panes.get(&session_pane_id(s.id)) == Some(&pane))
            .map(|s| s.id);
        if !launched.focus {
            // No dock event is emitted for a background tab; save its inventory explicitly.
            save_layout(self.workspace_mut_for_context(workspace), cx);
        }
        if let Some(id) = id {
            self.persist_live_local_terminal(workspace, id, false, cx);
            if !launched.focus {
                // OpenTabs selects its last tab; preserve the user's saved selection too.
                self.persist_live_selection(
                    workspace,
                    self.workspace(workspace).active_session,
                    cx,
                );
            }
        }
        Some(pane)
    }
    /// [`Self::launch_run_terminal`] for a terminal that is already running.
    fn adopt_terminal_view(
        &mut self,
        pane: &Entity<Pane>,
        view: Entity<gitterm_terminal::TerminalView>,
        target: gitterm_core::session::Target,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let subscription = adopt_view(pane, view, target, window, cx);
        self._subscriptions.push(subscription);
    }
    #[cfg(test)]
    fn close_session(&mut self, id: SessionId, window: &mut Window, cx: &mut Context<Self>) {
        let target = self
            .active(cx)
            .panes
            .get(&session_pane_id(id))
            .and_then(|pane| pane.read(cx).session.clone());
        if let Some(target) = target {
            self.close_target(&target, window, cx);
        }
    }
    fn show_pane(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = self.active(cx).workspace.id;
        self.show_workspace_pane(workspace, id, window, cx);
    }
    fn show_workspace_pane(
        &mut self,
        workspace: WorkspaceId,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = self.workspaces.iter().find(|w| w.workspace.id == workspace) else {
            return;
        };
        let Some(pane) = state.panes.get(id).cloned() else {
            return;
        };
        let panel_id = PanelId::from(pane.entity_id());
        let restoring = state.dock.read(cx).panel(panel_id).is_none();
        state.dock.update(cx, |dock, cx| {
            if dock.panel(panel_id).is_none() {
                dock.add_panel_view(
                    panel_handle(pane.clone()),
                    DockPlacement::Center,
                    None,
                    window,
                    cx,
                );
            }
            for placement in [
                DockPlacement::Left,
                DockPlacement::Right,
                DockPlacement::Bottom,
            ] {
                if dock
                    .layout(placement)
                    .is_some_and(|tree| tree.contains_panel(panel_id))
                    && !dock.is_dock_open(placement)
                {
                    dock.toggle_dock(placement, window, cx);
                }
            }
            dock.select_panel(panel_id, window, cx);
        });
        // Restoring a closed view retains the owner's jobs and last-poll clock.
        // Selecting an existing Git tab still dispatches the Git-entry intent.
        if restoring {
            self.sync_git_visibility(false, cx);
        }
        self.sync_content_selection(cx);
        pane.focus_handle(cx).focus(window, cx);
        cx.notify();
    }
}
fn terminal_alive(pane: &Pane, cx: &App) -> bool {
    match &pane.content {
        pane::PaneContent::Terminal(view) => {
            pane.terminal_alive()
                && matches!(
                    view.read(cx).backend().state(),
                    gitterm_terminal::SessionState::Running
                )
        }
        _ => false,
    }
}
fn load_workspace_layout(
    state: &mut WorkspaceDock,
    window: &mut Window,
    cx: &mut Context<Shell>,
) -> Result<()> {
    let known = state.panes.keys().cloned().collect();
    let loaded = match state.store.load(&known) {
        Ok(loaded) => loaded,
        Err(e) => {
            let error = format!("{e:#}");
            eprintln!("{error}");
            state.error = Some(format!(
                "{error} · Using the default layout. Saves disabled until this file is repaired."
            ));
            None
        }
    };
    if let Some(layout) = loaded {
        state
            .dock
            .update(cx, |dock, cx| dock.load(layout, window, cx))?;
    } else {
        default_layout(state, window, cx);
    }
    if state.store.terminals.is_some() {
        for session in &state.sessions {
            let pane = state.panes[&session_pane_id(session.id)].clone();
            state.dock.update(cx, |dock, cx| {
                if dock.panel(PanelId::from(pane.entity_id())).is_none() {
                    dock.add_panel_view(
                        panel_handle(pane),
                        DockPlacement::Center,
                        None,
                        window,
                        cx,
                    );
                }
            });
        }
        save_layout(state, cx);
    }
    Ok(())
}
fn save_layout(state: &mut WorkspaceDock, cx: &mut Context<Shell>) {
    if state.store.is_refused() {
        return;
    }
    if let Some(terminals) = &mut state.store.terminals {
        for terminal in terminals {
            if let Some(pane) = state
                .store
                .session_names
                .get(&terminal.id)
                .and_then(|id| state.panes.get(&session_pane_id(*id)))
            {
                let pane = pane.read(cx);
                if let Some(cwd) = pane.task_folder(cx) {
                    terminal.cwd = cwd;
                }
                if let Some(target) = &pane.session {
                    terminal.session_uid = Some(target.session_uid.clone());
                }
                if pane.startup_command.is_some() {
                    terminal.startup_command = pane.startup_command.clone();
                }
                terminal.chat_session_id = pane.chat_session_id.clone();
            }
        }
    }
    let save = state.store.save_async(&state.dock.read(cx).dump(cx));
    let id = state.workspace.id;
    cx.spawn(async move |shell, cx| {
        if let Err(error) = crate::preview::finish(save).await {
            let error = format!("Save layout: {error:#}");
            eprintln!("{error}");
            let _ = shell.update(cx, |shell, cx| {
                if let Some(state) = shell
                    .workspaces
                    .iter_mut()
                    .find(|state| state.workspace.id == id)
                {
                    state.error = Some(error);
                    cx.notify();
                }
            });
        }
    })
    .detach();
}
fn observe_content_dock(dock: &Entity<DockArea>, cx: &mut Context<Shell>) -> Subscription {
    // Zoom changes notify the dock without emitting a persisted layout change.
    cx.observe(dock, |shell, _, cx| {
        shell.sync_content_selection(cx);
        cx.notify();
    })
}
fn subscribe_git(
    state: &WorkspaceDock,
    window: &mut Window,
    cx: &mut Context<Shell>,
) -> Subscription {
    let workspace = state.workspace.id;
    let git = state.panes[&format!("workspace-{}-git", state.workspace.layout_key)]
        .read(cx)
        .git
        .clone()
        .expect("Git pane");
    cx.subscribe_in(
        &git,
        window,
        move |shell, _, action: &pane::git_view::GitAction, window, cx| {
            shell.git_action(workspace, action, window, cx);
        },
    )
}
fn subscribe_dock(state: &WorkspaceDock, cx: &mut Context<Shell>) -> Subscription {
    let id = state.workspace.id;
    cx.subscribe(&state.dock, move |this, dock, _: &DockEvent, cx| {
        let imported = this.owner.read(cx).iced_workspace(id).is_some();
        let Some(state) = this.workspaces.iter_mut().find(|w| w.workspace.id == id) else {
            eprintln!(
                "Deliver dock layout for workspace {}: workspace was removed",
                id.token()
            );
            return;
        };
        if let Some(terminals) = &mut state.store.terminals {
            let layout = dock.read(cx).dump(cx);
            let order = layout::pane_order(&layout);
            terminals.sort_by_key(|session| {
                order
                    .iter()
                    .position(|id| {
                        state
                            .store
                            .session_names
                            .get(&session.id)
                            .is_some_and(|session| *id == session_pane_id(*session))
                    })
                    .unwrap_or(usize::MAX)
            });
            state.sessions.sort_by_key(|session| {
                let position = terminals
                    .iter()
                    .position(|t| state.store.session_names.get(&t.id) == Some(&session.id));
                if imported {
                    (position.is_some(), position.unwrap_or(0))
                } else {
                    (false, position.unwrap_or(usize::MAX))
                }
            });
        }
        let removed: Vec<_> = state
            .panes
            .iter()
            .filter(|(id, pane)| {
                matches!(pane.read(cx).content, pane::PaneContent::Content(_))
                    && dock
                        .read(cx)
                        .panel(PanelId::from(pane.entity_id()))
                        .is_none()
                    // Iced keeps a closed Page hidden, not destroyed.
                    && this.content.read(cx).page(id).is_none()
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in removed {
            state.panes.remove(&id);
            this.registry.borrow_mut().remove(&id);
            this.content.update(cx, |content, _| content.close(&id));
        }
        save_layout(state, cx);
        this.sync_content_selection(cx);
        this.sync_git_visibility(true, cx);
        cx.notify();
    })
}
fn content_pane_id(workspace: WorkspaceId, path: &Path) -> String {
    format!("workspace-{}-content-{:?}", workspace.token(), path)
}
fn content_pane_visible(state: &WorkspaceDock, id: &str, cx: &App) -> bool {
    let dock = state.dock.read(cx);
    if let Some(zoomed) = dock.zoomed_group() {
        let panel = PanelId::from(state.panes[id].entity_id());
        return [
            DockPlacement::Center,
            DockPlacement::Left,
            DockPlacement::Right,
            DockPlacement::Bottom,
        ]
        .into_iter()
        .filter_map(|placement| dock.layout(placement)?.find_node(zoomed))
        .any(|node| {
            matches!(node.kind(), gpui_component::dock::PaneRef::Tabs { panels, active_ix }
                if panels.get(active_ix) == Some(&panel))
        });
    }
    pane_id_visible(state, id, cx)
}
fn pane_visible(state: &WorkspaceDock, kind: &str, cx: &App) -> bool {
    pane_id_visible(
        state,
        &format!("workspace-{}-{kind}", state.workspace.layout_key),
        cx,
    )
}
fn sidebar_tab_button(title: &'static str, label: &'static str, cx: &App) -> Button {
    let mut text = div()
        .w_full()
        .text_align(if label == title {
            gpui::TextAlign::Left
        } else {
            gpui::TextAlign::Center
        })
        .font_family(".SystemUIFont")
        .text_size(px(theme::font_sizes(cx).ui))
        .font_weight(gpui::FontWeight::NORMAL)
        .child(label);
    let style = text.style().clone();
    Button::new(title)
        .accessibility_label(label)
        .refine_style(&style)
        .child(text)
}

fn pane_id_visible(state: &WorkspaceDock, id: &str, cx: &App) -> bool {
    use gpui_component::dock::{PanelInfo, PanelState};
    fn visible(node: &PanelState, id: &str) -> bool {
        match &node.info {
            PanelInfo::Panel(value) => value.as_str() == Some(id),
            PanelInfo::Tabs { active_index } => node
                .children
                .get(*active_index)
                .is_some_and(|n| visible(n, id)),
            PanelInfo::Stack { .. } => node.children.iter().any(|n| visible(n, id)),
        }
    }
    let layout = state.dock.read(cx).dump(cx);
    visible(&layout.center, id)
        || [&layout.left_dock, &layout.right_dock, &layout.bottom_dock]
            .into_iter()
            .flatten()
            .any(|d| d.open() && visible(d.panel(), id))
}
fn build_workspace(
    workspace: Workspace,
    data: Rc<dyn ShellData>,
    config_dir: &Path,
    preview: Option<std::sync::Arc<crate::preview::Writer>>,
    session_ids: &mut HashSet<u64>,
    window: &mut Window,
    cx: &mut Context<Shell>,
) -> Result<WorkspaceDock> {
    let path = layout::workspace_layout_path(config_dir, &workspace.layout_key);
    // Stage 4 Live: a workspace's layout is its device presentation shard,
    // keyed as handoff P imported it; never the layout file.
    let shard = cx.try_global::<stage4_live::Stage4Live>().map(|live| {
        let key = data
            .local_owner()
            .and_then(|owner| owner.read(cx).iced_workspace(workspace.id).cloned())
            .and_then(|saved| stage4_live::workspace_shard(&saved));
        (live.clone(), key)
    });
    let mut store = match (shard, preview) {
        (Some((live, shard)), _) => LayoutStore::presented(path, live, shard),
        (None, Some(guard)) => LayoutStore::guarded(path, guard),
        (None, None) => {
            #[cfg(test)]
            {
                LayoutStore::new(path)
            }
            #[cfg(not(test))]
            anyhow::bail!("missing preview context before layout load")
        }
    };
    let local = data.local_owner().is_some();
    let stopped = safe_mode::active(cx)
        || data
            .local_owner()
            .is_some_and(|owner| owner.read(cx).stopped_workspaces.contains(&workspace.id));
    let imported = data
        .local_owner()
        .is_some_and(|owner| owner.read(cx).iced_workspace(workspace.id).is_some());
    if local {
        store.enable_runtime_bindings();
    }
    let live_remote = cx.try_global::<task_host::GpuiTaskHost>().is_some_and(|host| host.0.read(cx).is_live())
        && data.local_owner().is_some_and(|owner| owner.read(cx).iced_workspace(workspace.id).is_some_and(|saved| {
            saved.is_legacy_remote() || matches!(saved.location, Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent { .. }))
        }));
    let sessions = if local {
        let mut sessions = if imported {
            data.sessions(workspace.id, cx)
        } else {
            Vec::new()
        };
        let mut terminals = store
            .load_terminals()
            .unwrap_or_else(|error| {
                eprintln!("load terminal sessions {}: {error:#}", store.path.display());
                None
            })
            .unwrap_or_default();
        if imported {
            let owner = data.local_owner().expect("local workspace");
            let saved = owner
                .read(cx)
                .iced_workspace(workspace.id)
                .expect("imported workspace");
            for (index, session) in sessions.iter().enumerate() {
                let hint = layout::imported_tab_layout_id(&workspace.layout_key, saved, index);
                // Duplicate legacy hints cannot establish which pane owns the geometry.
                store.bind_imported_session(hint, session.id);
            }
        }
        let owner = data.local_owner();
        let imported_callers: HashSet<_> = owner
            .as_ref()
            .and_then(|owner| owner.read(cx).iced_workspace(workspace.id))
            .into_iter()
            .flat_map(|saved| {
                saved
                    .tabs
                    .iter()
                    .filter_map(|tab| tab.session_uid.as_deref())
            })
            .collect();
        terminals.retain(|terminal| {
            (!live_remote || terminal.bottom)
                && !store.has_layout_id(terminal.id)
                && (terminal.bottom
                    || !terminal
                        .session_uid
                        .as_deref()
                        .is_some_and(|uid| imported_callers.contains(uid)))
        });
        sessions.extend(terminals.iter().map(|terminal| {
            let id = store.bind_restored_terminal(terminal.id);
            if terminal.bottom {
                store.bind_bottom_source(id, terminal.cwd.clone());
            }
            Session {
                id,
                title: terminal
                    .cwd
                    .file_name()
                    .unwrap_or(terminal.cwd.as_os_str())
                    .to_string_lossy()
                    .into_owned(),
                kind: data::SessionKind::Terminal,
            }
        }));
        store.terminals = Some(terminals);
        sessions
    } else {
        data.sessions(workspace.id, cx)
    };
    let host = cx
        .try_global::<task_host::GpuiTaskHost>()
        .map(|host| host.0.clone());
    let mut panes = HashMap::new();
    let mut adopted = Vec::new();
    for session in &sessions {
        ensure!(
            session_ids.insert(session.id.token()),
            "duplicate session ID {:?}",
            session.id
        );
        let id = session_pane_id(session.id);
        let imported = data.imported_session(workspace.id, session.id, cx);
        let saved_id = store.layout_id(session.id);
        let saved = store
            .terminals
            .as_ref()
            .filter(|_| imported.is_none())
            .map(|terminals| {
                terminals
                    .iter()
                    .find(|t| Some(t.id) == saved_id)
                    .unwrap()
                    .clone()
            });
        let bottom_extra = saved
            .as_ref()
            .filter(|terminal| terminal.bottom)
            .map(|terminal| {
                let mut extra = serde_json::Map::new();
                let descriptor = data.local_owner().and_then(|owner| {
                    let saved = owner.read(cx).iced_workspace(workspace.id)?;
                    let (dir, occurrence) = store.bottom_source(session.id)?;
                    saved
                        .bottom_terminals
                        .iter()
                        .enumerate()
                        .filter(|(_, terminal)| Path::new(&terminal.dir) == dir)
                        .nth(occurrence)
                });
                let uid = if let Some((index, descriptor)) = descriptor {
                    extra.clone_from(&descriptor.extra);
                    if extra.contains_key("session_uid") || terminal.session_uid.is_none() {
                        terminal_setup::bottom_terminal_uid(
                            &workspace.layout_key,
                            index,
                            descriptor,
                        )
                    } else {
                        terminal
                            .session_uid
                            .clone()
                            .expect("saved bottom terminal identity")
                    }
                } else {
                    terminal
                        .session_uid
                        .clone()
                        .unwrap_or_else(terminal_setup::fresh_terminal_uid)
                };
                let reattach = terminal_setup::reattach_saved_bottom(&extra)
                    || terminal
                        .session_uid
                        .as_deref()
                        .is_some_and(|uid| uid.starts_with("pty-"));
                extra.insert("session_uid".into(), uid.into());
                (extra, reattach)
            });
        // Live uses Iced's restore rewrite. Preview retains its restricted
        // fixture restore, and ordinary bottom shells start without a caller.
        let restored = match (&saved, &host) {
            (Some(saved), Some(host)) if !stopped && !(host.read(cx).is_live() && saved.bottom) => {
                Some(host.update(cx, |host, cx| {
                    host.restore_terminal(&workspace.name, saved, cx)
                }))
            }
            _ => None,
        };
        let restore_error = host
            .as_ref()
            .filter(|h| h.read(cx).is_live())
            .and_then(|_| restored.as_ref()?.as_ref().err())
            .cloned();
        let restored = restored.and_then(Result::ok);
        let kind = if let Some(text) = imported {
            PaneKind::IcedSession(text)
        } else if let Some(restored) = &restored {
            // Its placeholder until the host's terminal is adopted below.
            PaneKind::StoppedTerminal(restored.cwd.clone(), true)
        } else if let Some(saved) = &saved {
            if stopped || restore_error.is_some() {
                PaneKind::StoppedTerminal(saved.cwd.clone(), !saved.bottom)
            } else if let Some((extra, reattach)) = &bottom_extra {
                let uid = extra["session_uid"]
                    .as_str()
                    .map(|uid| (uid.to_owned(), *reattach));
                PaneKind::BottomTerminal(saved.cwd.clone(), uid)
            } else {
                PaneKind::CenterTerminal(
                    saved.cwd.clone(),
                    saved.session_uid.clone().map(|uid| {
                        let reattach = uid.starts_with("pty-");
                        (uid, reattach)
                    }),
                )
            }
        } else {
            session.kind.into()
        };
        let pane = cx.new(|cx| {
            let mut pane = Pane::new(
                id.clone(),
                session.title.clone(),
                kind,
                workspace.id,
                data.clone(),
                window,
                cx,
            )
            .with_runtime_session(session.id);
            pane.bottom_extra = bottom_extra.map(|(extra, _)| extra);
            pane
        });
        if safe_mode::active(cx)
            && let Some(saved) = &saved
        {
            // A paused pane still owns its saved metadata through layout saves.
            pane.update(cx, |pane, _| {
                pane.startup_command = saved.startup_command.clone();
                pane.chat_session_id = saved.chat_session_id.clone();
            });
        }
        if let Some(saved) = &saved
            && restore_error.is_some()
        {
            pane.update(cx, |pane, cx| {
                pane.session = Some(gitterm_core::session::Target {
                    session_uid: saved
                        .session_uid
                        .clone()
                        .or_else(|| saved.task_session_id.clone())
                        .unwrap_or_else(|| sessions::fresh_target().session_uid),
                    task_id: saved.task_id.clone(),
                    task_session_id: saved.task_session_id.clone(),
                    ..sessions::fresh_target()
                });
                pane.startup_command = saved.startup_command.clone();
                pane.chat_session_id = saved.chat_session_id.clone();
                pane.exited = true;
                if let Some(error) = &restore_error {
                    pane.replace_dictation_destination(
                        pane::PaneContent::Error(format!("Restore terminal: {error}")),
                        cx,
                    );
                }
            });
        }
        if let (Some(restored), Some(host)) = (restored, &host)
            && let Some(view) = host.update(cx, |host, _| host.take_terminal(&restored.session_id))
        {
            adopted.push(adopt_view(&pane, view, restored.target.clone(), window, cx));
            pane.update(cx, |pane, _| {
                pane.title = restored.title.clone();
                pane.worker_attach = restored.worker_attach;
                pane.startup_command = restored.startup_command.clone();
                pane.chat_session_id = restored.chat_session_id.clone();
            });
            // Iced saves the tab as it restored it: its folder, rewritten
            // command and task session.
            if let Some(entry) = store
                .terminals
                .as_mut()
                .and_then(|terminals| terminals.iter_mut().find(|t| Some(t.id) == saved_id))
            {
                entry.cwd = restored.cwd;
                entry.startup_command = restored.startup_command;
                entry.task_session_id = restored.target.task_session_id;
            }
        }
        panes.insert(id, pane);
    }
    for (name, title, kind) in [
        ("git", "Git status", PaneKind::Git),
        ("files", "Files", PaneKind::Files),
    ] {
        let id = format!("workspace-{}-{name}", workspace.layout_key);
        panes.insert(
            id.clone(),
            cx.new(|cx| {
                Pane::new(
                    id,
                    title.into(),
                    kind,
                    workspace.id,
                    data.clone(),
                    window,
                    cx,
                )
            }),
        );
    }
    let (dock, skin) = DockSkin::dock_area(
        format!("workspace-{}", workspace.id.token()),
        Some(1),
        window,
        cx,
    );
    skin.set_panel_style(PanelStyle::TabBar, cx);
    skin.set_close_button_visible(true, cx);
    Ok(WorkspaceDock {
        runtime_uid: sessions::fresh_target().tab_id as u64,
        parked: None,
        active_session: data
            .active_session(workspace.id, cx)
            .or_else(|| sessions.first().map(|s| s.id)),
        store,
        workspace,
        sessions,
        panes,
        dock,
        error: None,
        _adopted: adopted,
    })
}

/// A running terminal becomes `pane`'s, which delivers its events; the
/// subscription keeps them flowing.
fn adopt_view(
    pane: &Entity<Pane>,
    view: Entity<gitterm_terminal::TerminalView>,
    target: gitterm_core::session::Target,
    window: &mut Window,
    cx: &mut Context<Shell>,
) -> Subscription {
    let (title_pane, exit_pane, cwd_pane) = (pane.downgrade(), pane.downgrade(), pane.downgrade());
    let (title_target, exit_target, cwd_target) = (target.clone(), target.clone(), target.clone());
    view.update(cx, |view, cx| {
        view.bind_window(window, cx);
        view.add_title_callback(move |_, cx, title| {
            _ = title_pane.update(cx, |pane, cx| {
                if pane.session.as_ref() == Some(&title_target) {
                    pane.terminal_title_changed(title, cx);
                    cx.notify();
                }
            });
        });
        view.add_exit_callback(move |_, cx| {
            _ = exit_pane.update(cx, |pane, cx| {
                if pane.session.as_ref() == Some(&exit_target) {
                    pane.mark_exited(cx);
                    cx.notify();
                }
            });
        });
        view.add_cwd_callback(move |_, cx, cwd| {
            _ = cwd_pane.update(cx, |pane, cx| {
                if pane.session.as_ref() == Some(&cwd_target) {
                    pane.terminal_directory_changed(cwd, cx);
                    cx.notify();
                }
            });
        });
    });
    let startup_target = target.clone();
    pane.update(cx, |_, cx| {
        cx.subscribe(
            &view,
            move |pane, _, startup: &gitterm_core::task_host::RestoredStartup, _| {
                if pane.session.as_ref() == Some(&startup_target) {
                    pane.startup_command.clone_from(&startup.startup_command);
                    pane.chat_session_id.clone_from(&startup.chat_session_id);
                }
            },
        )
        .detach();
    });
    // A new pane: its stopped placeholder holds no terminal to close.
    pane.update(cx, |pane, _| {
        pane.session = Some(target);
        pane.exited = false;
        pane.exit_pending = false;
    });
    let subscription = cx.observe_in(&view, window, |_, view, window, cx| {
        let view = view.clone();
        window.defer(cx, move |window, cx| {
            view.update(cx, |view, cx| view.process_events(window, cx));
        });
        cx.notify();
    });
    pane.update(cx, |pane, cx| {
        Pane::watch_terminal_input(&view, cx);
        pane.watch_launch_location(&view, cx);
        pane.replace_dictation_destination(pane::PaneContent::Terminal(view), cx);
        cx.notify();
    });
    subscription
}
fn session_pane_id(id: SessionId) -> String {
    format!("session-{}", id.token())
}
/// Whether session `id` of `state` is a launched task terminal needing the
/// user (Iced's tab attention `HumanInputRequired`).
#[cfg(test)]
fn session_needs_input(state: &WorkspaceDock, id: SessionId, cx: &App) -> bool {
    state
        .panes
        .get(&session_pane_id(id))
        .is_some_and(|pane| pane.read(cx).needs_input(cx))
}
fn default_layout(state: &WorkspaceDock, window: &mut Window, cx: &mut App) {
    let mut center = DockLayout::tabs();
    for session in &state.sessions {
        let pane = panel_handle(state.panes[&session_pane_id(session.id)].clone());
        center = center.panel_view(pane, cx);
    }
    state.dock.update(cx, |dock, cx| {
        dock.set_center(DockLayout::h_split().child(center, None), window, cx);
    });
}
impl Shell {
    fn visible_workspace_indices(&self, cx: &App) -> Vec<usize> {
        if let Some(catalog) = self.owner.read(cx).iced_catalog() {
            let on_bar: HashMap<_, _> = self
                .workspaces
                .iter()
                .enumerate()
                .filter(|(_, state)| state.on_bar())
                .map(|(index, state)| (state.workspace.id, index))
                .collect();
            return catalog
                .visible_order(self.active_workspace(cx))
                .into_iter()
                .filter_map(|id| on_bar.get(&id).copied())
                .collect();
        }
        self.workspaces
            .iter()
            .enumerate()
            .filter(|(_, w)| w.on_bar())
            .map(|(i, _)| i)
            .collect()
    }
    #[cfg(test)]
    fn chrome_workspaces(&self, cx: &App) -> Vec<workspace_bar::Workspace> {
        self.chrome_workspaces_with_attention(cx, &self.attention_snapshot(cx))
    }
    fn chrome_workspaces_with_attention(
        &self,
        cx: &App,
        attention: &notifications::AttentionSnapshot,
    ) -> Vec<workspace_bar::Workspace> {
        let mut workspaces =
            self.workspaces
                .iter()
                .map(|state| {
                    let saved = self.owner.read(cx).iced_workspace(state.workspace.id);
                    let group = Self::remote_machine_group(saved)
                        .unwrap_or_else(|| gitterm_core::workspace::LOCAL_GROUP.into());
                    let attention: Vec<_> = state
                        .sessions
                        .iter()
                        .filter_map(|session| {
                            self.projected_session_attention(state, session.id, cx, attention)
                                .kind
                        })
                        .collect();
                    workspace_bar::Workspace {
                        id: state.workspace.id,
                        name: state.workspace.name.clone(),
                        color: saved
                            .map(|w| w.color)
                            .unwrap_or(gitterm_core::settings::WorkspaceColor::Lavender),
                        placement: gitterm_core::workspace::BarChip {
                            group,
                            host_mirror: saved.is_some_and(crate::workspace_config::stays_on_bar),
                            work: saved.is_some_and(|w| {
                                crate::remote_workspaces::name(w).is_some()
                                    || gitterm_core::work::catalog::is_work(
                                        &w.chats,
                                        self.owner.read(cx).iced_catalog().is_some_and(|c| {
                                            c.claims.contains(&state.workspace.id)
                                        }),
                                    )
                            }),
                            parked: !state.on_bar(),
                        },
                        attention: attention
                            .iter()
                            .min_by_key(|kind| match kind {
                                workspace_bar::AttentionKind::NeedsYou => 0,
                                workspace_bar::AttentionKind::Failed => 1,
                                workspace_bar::AttentionKind::Review => 2,
                            })
                            .map(|kind| workspace_bar::Attention {
                                count: attention.len(),
                                kind: *kind,
                                reason: "Sessions need attention".into(),
                            }),
                        woke: self
                            .owner
                            .read(cx)
                            .notifications
                            .as_ref()
                            .and_then(|s| s.woke.get(&state.runtime_uid))
                            .copied(),
                        pr_news: None,
                    }
                })
                .collect::<Vec<_>>();
        if let Some(catalog) = self.owner.read(cx).iced_catalog() {
            let order = catalog.ordered_ids();
            workspaces.sort_by_key(|w| {
                order
                    .iter()
                    .position(|&id| id == w.id)
                    .unwrap_or(usize::MAX)
            });
        }
        workspaces
    }
    fn remote_machine_group(
        saved: Option<&gitterm_core::workspace_config::WorkspaceConfig>,
    ) -> Option<String> {
        match saved.and_then(|w| w.location.as_ref()) {
            Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent {
                remote_id,
                ..
            }) => Some(format!("agent:{remote_id}")),
            _ => saved
                .filter(|w| w.is_legacy_remote())
                .and_then(|w| w.remote_session.as_ref())
                .map(|session| format!("ssh:{}", session.session_name)),
        }
    }

    fn sync_workspace_machine_menu(&self, id: WorkspaceId, cx: &mut App) {
        if Self::remote_machine_group(self.owner.read(cx).iced_workspace(id)).is_some() {
            self.sync_machine_menus(cx);
        }
    }

    fn sync_machine_menus(&self, cx: &mut App) {
        if cx.try_global::<app_menus::MachinesMenu>().is_none() {
            return;
        }
        let owner = self.owner.read(cx);
        let mounted: HashSet<_> = self
            .workspaces
            .iter()
            .filter(|state| state.on_bar())
            .map(|state| state.workspace.id)
            .collect();
        let groups: Vec<_> = owner
            .iced_catalog()
            .into_iter()
            .flat_map(|catalog| catalog.ordered_ids())
            .filter(|id| mounted.contains(id))
            .filter_map(|&id| Self::remote_machine_group(owner.iced_workspace(id)))
            .collect();
        let colors = workspace_bar::Colors::new(gpui_component::Theme::global(cx).mode.is_dark());
        let mut configured = if cx
            .try_global::<stage4_live::Stage4Live>()
            .is_some_and(stage4_live::Stage4Live::has_connection_service)
        {
            workspace_bar::repo_machines(&self.remote.remotes, colors)
        } else {
            self.saved_facts.shared_snapshot().repo_machines.clone()
        };
        self.apply_machine_connections(&mut configured, colors);
        let machines = workspace_bar::ordered_machines(
            groups.iter().map(String::as_str),
            &configured,
            colors.muted,
        );
        app_menus::MachinesMenu::update(&machines, cx);
    }

    fn repos_on_bar(&self, cx: &App) -> bool {
        self.owner
            .read(cx)
            .iced_catalog()
            .is_none_or(|c| c.repos_on_bar)
    }
    fn bar_input(&self, cx: &App) -> workspace_bar::Input {
        self.bar_input_with_attention(cx, &self.attention_snapshot(cx))
    }
    fn bar_input_with_attention(
        &self,
        cx: &App,
        attention: &notifications::AttentionSnapshot,
    ) -> workspace_bar::Input {
        let active = self
            .workspaces
            .iter()
            .find(|w| Some(w.workspace.id) == self.active_workspace(cx));
        let colors = workspace_bar::Colors::new(gpui_component::Theme::global(cx).mode.is_dark());
        let mut workspaces = self.chrome_workspaces_with_attention(cx, attention);
        let mut facts = self.saved_facts.snapshot();
        if cx
            .try_global::<stage4_live::Stage4Live>()
            .is_some_and(stage4_live::Stage4Live::has_connection_service)
        {
            facts.repo_machines = workspace_bar::repo_machines(&self.remote.remotes, colors);
        }
        self.apply_machine_connections(&mut facts.repo_machines, colors);
        let mut news = facts.news;
        for workspace in &mut workspaces {
            workspace.pr_news = news.remove(&workspace.id);
        }
        let hidden = gitterm_core::workspace::bar_layout(
            &workspaces
                .iter()
                .map(|w| w.placement.clone())
                .collect::<Vec<_>>(),
            workspaces
                .iter()
                .position(|w| Some(w.id) == self.active_workspace(cx))
                .unwrap_or(usize::MAX),
            self.repos_on_bar(cx),
        )
        .hidden
        .len();
        workspace_bar::Input {
            workspaces,
            active: self.active_workspace(cx),
            repos_on_bar: self.repos_on_bar(cx),
            all_workspaces_open: self.bar_menu == Some(workspace_bar::Menu::AllWorkspaces),
            facts_error: self.saved_facts_error.clone().or_else(|| {
                self.saved_pr_error
                    .as_ref()
                    .or(self.repo_paths_error.as_ref())
                    .map(|error| workspace_bar::News {
                        label: error.clone(),
                        color: colors.muted,
                    })
            }),
            repo_machines: facts.repo_machines,
            remote_workspaces: facts.remote_workspaces,
            pulse_bright: self.attention_pulse(cx),
            ready_count: facts.ready,
            ready_news_count: facts.news_count,
            // Iced counts both saved parks and open work hidden in Repos.
            parked_count: park::parked_count(
                facts.parked,
                &self.owner.read(cx).saved_parked(),
                hidden,
                if cx
                    .try_global::<workspace_config::LiveWorkspaces>()
                    .is_some()
                {
                    0
                } else {
                    self.workspaces.iter().filter(|w| !w.on_bar()).count()
                },
            ),
            terminal_expanded: active.is_some_and(|w| w.store.regions.has_bottom(false)),
            terminal_running: active.is_some_and(|state| {
                bottom_pane_ids(state, cx).iter().any(|id| {
                    self.run_tabs.contains_key(id)
                        && state
                            .panes
                            .get(id)
                            .is_some_and(|pane| terminal_alive(pane.read(cx), cx))
                })
            }),
            // Preview keeps v6's idle button; its click reports the Iced label.
            browser: if chat::policy::is_live(cx) {
                self.browser.bar(colors)
            } else {
                workspace_bar::Browser {
                    color: colors.muted,
                    driving: false,
                    hint: "Browser idle".into(),
                    error: None,
                    action: Some(workspace_bar::BrowserAction::Open),
                    has_evidence: false,
                }
            },
            more_open: self.bar_menu == Some(workspace_bar::Menu::More),
        }
    }
    fn refresh_saved_facts_if_catalog_changed(
        &mut self,
        work_catalog_changed: bool,
        cx: &mut Context<Self>,
    ) {
        self.sync_repo_snapshot(cx);
        if safe_mode::active(cx) {
            return;
        }
        let key = self
            .owner
            .read(cx)
            .iced_catalog()
            .map(Self::saved_facts_catalog_key);
        if key != self.saved_facts_catalog_key {
            // A read already running only takes this key when it reruns.
            self.saved_facts_catalog_key = key;
            if work_catalog_changed && cx.try_global::<work_sidebar::IcedWorkSource>().is_some() {
                self.work_catalog_saved(cx);
            }
            self.refresh_saved_facts(cx);
        }
    }
    fn sync_repo_snapshot(&mut self, cx: &mut Context<Self>) {
        let catalog = self.owner.read(cx).iced_catalog();
        let key = catalog.map(chrome_cache::RepoSnapshot::catalog_key);
        if key != self.repo_snapshot_key {
            self.repo_snapshot = catalog.map_or_else(Default::default, |catalog| {
                #[cfg(test)]
                if !cx
                    .try_global::<workspace_config::LiveWorkspaces>()
                    .is_some_and(|live| live.0.uses_agent_catalog())
                {
                    return chrome_cache::RepoSnapshot::resolve(catalog);
                }
                chrome_cache::RepoSnapshot::project(catalog, |dir| {
                    self.repo_paths.get(dir).cloned()
                })
            });
            self.repo_snapshot_key = key;
        }
    }
    #[cfg(test)]
    fn apply_repo_snapshot(
        &mut self,
        key: &chrome_cache::RepoCatalogKey,
        snapshot: chrome_cache::RepoSnapshot,
        cx: &mut Context<Self>,
    ) {
        // Facts generations also change for host events and navigation. Only a
        // repo edit can make a resolved repo identity/settings result stale.
        let current_key = self
            .owner
            .read(cx)
            .iced_catalog()
            .map(chrome_cache::RepoSnapshot::catalog_key);
        if current_key.as_ref() == Some(key) && self.repo_snapshot != snapshot {
            self.repo_snapshot = snapshot;
            self.repo_snapshot_key = current_key;
            cx.notify();
        }
    }
    #[cfg(test)]
    fn refresh_repo_snapshot_in_background(&mut self, cx: &mut Context<Self>) {
        let Some(catalog) = self.owner.read(cx).iced_catalog().cloned() else {
            return;
        };
        let key = chrome_cache::RepoSnapshot::catalog_key(&catalog);
        cx.spawn(async move |shell, cx| {
            let snapshot = cx
                .background_executor()
                .spawn(async move { chrome_cache::RepoSnapshot::resolve(&catalog) })
                .await;
            let _ = shell.update(cx, |shell, cx| {
                shell.apply_repo_snapshot(&key, snapshot, cx)
            });
        })
        .detach();
    }

    fn known_repo_path<'a>(&'a self, path: &'a Path) -> &'a Path {
        path.to_str()
            .and_then(|configured| self.repo_paths.get(configured))
            .map_or(path, PathBuf::as_path)
    }

    fn watch_repo_paths(&mut self, cx: &mut Context<Self>) {
        let Some(paths) = cx
            .try_global::<workspace_config::LiveWorkspaces>()
            .and_then(|live| live.0.repo_keys())
        else {
            return;
        };
        let (initial, mut updates) = paths.subscribe();
        self.apply_repo_paths(&initial, cx);
        cx.spawn(async move |shell, cx| {
            loop {
                let update = match updates.recv().await {
                    Ok(update) => update,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let (snapshot, channel) = paths.subscribe();
                        updates = channel;
                        std::sync::Arc::new(snapshot)
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                };
                if shell
                    .update(cx, |shell, cx| shell.apply_repo_paths(&update, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn apply_repo_paths(
        &mut self,
        update: &gitterm_core::remote::protocol::v6::CatalogRepoKeys,
        cx: &mut Context<Self>,
    ) {
        use gitterm_core::{remote::config::WorkspaceLocationConfig, workspace_config::RepoKey};
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        let error = update.error.clone();
        let error_changed = self.repo_paths_error != error;
        self.repo_paths_error = error;
        let catalog = self.owner.read(cx).iced_catalog();
        let mut changed = chrome_cache::ChangedRepoPaths::default();
        if update.error.is_none() {
            if update.replace {
                self.repo_paths.clear();
            }
            for row in &update.rows {
                let next: Option<PathBuf> = row
                    .canonical_path
                    .as_ref()
                    .map(|path| OsString::from_vec(path.clone()).into());
                let old = if let Some(path) = &next {
                    self.repo_paths
                        .insert(row.configured_path.clone(), path.clone())
                } else {
                    self.repo_paths.remove(&row.configured_path)
                };
                if old != next {
                    changed.aliases.insert(row.configured_path.clone());
                    if catalog.is_some_and(|catalog| {
                        catalog.repos.iter().any(|repo| {
                            repo.dir == row.configured_path
                                && !matches!(
                                    repo.location,
                                    Some(WorkspaceLocationConfig::RemoteAgent { .. })
                                )
                        })
                    }) {
                        changed
                            .settings
                            .extend(old.into_iter().chain(next).map(RepoKey::Local));
                    }
                }
            }
        }
        if let Some(catalog) = catalog
            && (update.replace || !changed.aliases.is_empty())
        {
            let active = self.active_workspace(cx);
            let key = chrome_cache::RepoSnapshot::catalog_key(catalog);
            let resolve = |path: &str| self.repo_paths.get(path).cloned();
            let bottom_changed = if update.replace || self.repo_snapshot_key.as_ref() != Some(&key)
            {
                let snapshot = chrome_cache::RepoSnapshot::project(catalog, resolve);
                let changed = active.is_some_and(|id| {
                    self.repo_snapshot.workspaces.get(&id) != snapshot.workspaces.get(&id)
                });
                self.repo_snapshot = snapshot;
                self.repo_snapshot_key = Some(key);
                changed
            } else {
                self.repo_snapshot
                    .patch_paths(catalog, resolve, &changed, active)
            };
            if bottom_changed && self.bottom.read(cx).input.expanded {
                let mut input = self.bottom.read(cx).input.clone();
                let previous = std::mem::replace(&mut input.repos, self.bottom_repos(cx));
                for repo in &mut input.repos {
                    repo.url = previous
                        .iter()
                        .find(|old| old.key.is_some() && old.key == repo.key)
                        .and_then(|old| old.url.clone());
                }
                self.bottom
                    .update(cx, |panel, cx| panel.set_input(input, cx));
            }
        }
        if error_changed {
            self.chrome.redraw_bar(cx);
        }
    }
    fn saved_facts_catalog_key(
        catalog: &workspace_config::IcedCatalog,
    ) -> workspace_config::SavedCatalogKey {
        catalog.saved_key()
    }
    fn refresh_saved_facts(&mut self, cx: &mut Context<Self>) {
        self.sync_repo_snapshot(cx);
        let Some(catalog) = self.owner.read(cx).iced_catalog() else {
            self.saved_facts_generation = self.saved_facts_generation.wrapping_add(1);
            self.saved_facts_catalog_key = None;
            self.saved_roster_catalog_key = None;
            self.saved_projection = Default::default();
            self.saved_task_changes = None;
            self.saved_roots_deadline = None;
            self.saved_pr_error = None;
            let changed = self.roster_facts.is_some()
                || self.roster_facts_error.is_some()
                || self.saved_facts_error.is_some()
                || *self.saved_facts.shared_snapshot() != workspace_bar::SavedFacts::default();
            if changed {
                self.roster_facts = None;
                self.roster_facts_error = None;
                self.find_key.replace(None);
                self.sync_rosters(cx);
                self.saved_facts
                    .replace(workspace_bar::SavedFacts::default());
                self.saved_facts_error = None;
                self.sync_machine_menus(cx);
                self.render_dirty = true;
                cx.notify();
            }
            return;
        };
        if self.saved_facts_running {
            self.saved_facts_dirty = true;
            return;
        }
        self.saved_facts_running = true;
        #[cfg(test)]
        roster_sync_tests::FACTS_READS.set(roster_sync_tests::FACTS_READS.get() + 1);
        let source = catalog.source.clone();
        let snapshot = catalog.clone();
        let key = Self::saved_facts_catalog_key(catalog);
        self.saved_facts_catalog_key = Some(key.clone());
        self.saved_facts_generation = self.saved_facts_generation.wrapping_add(1);
        let generation = self.saved_facts_generation;
        let owner_facts = self.owner_saved_facts(cx);
        let (roots, next_root_expiry) = {
            let state = self.work_state.borrow();
            let mut expiry = None;
            let now = std::time::SystemTime::now();
            let roots = self
                .workspaces
                .iter()
                .map(|workspace| {
                    (
                        workspace.workspace.id,
                        state
                            .pane(workspace.workspace.id.token())
                            .map(|pane| {
                                pane.summary
                                    .coordinators
                                    .iter()
                                    .filter(|root| {
                                        if !owner_facts {
                                            return root.recent;
                                        }
                                        let until = root.active
                                            + gitterm_core::work::summary::RECENT_WINDOW;
                                        if until <= now {
                                            return false;
                                        }
                                        expiry = Some(
                                            expiry.map_or(until, |prior: std::time::SystemTime| {
                                                prior.min(until)
                                            }),
                                        );
                                        true
                                    })
                                    .map(|root| root.id.clone())
                                    .collect()
                            })
                            .unwrap_or_default(),
                    )
                })
                .collect();
            (roots, expiry)
        };
        if owner_facts {
            self.schedule_saved_roots(next_root_expiry, cx);
        }
        let dark = gpui_component::Theme::global(cx).mode.is_dark();
        let colors = workspace_bar::Colors::new(dark);
        let tasks = data::TaskSource::resolve(&source, cx);
        let shared_tasks = owner_facts.then(|| {
            crate::task_panel::host(cx)
                .and_then(|host| host.store().as_ref())
                .map(gitterm_core::tasks::TaskStore::shared_committed_view)
                .unwrap_or_else(|| Arc::new(gitterm_core::tasks::TaskStore::empty_read_only()))
        });
        let projection = self.saved_projection.clone();
        let pr_change = std::mem::take(&mut self.saved_pr_change);
        let durable = self.saved_task_changes.take();
        let seed_roster = !owner_facts
            || self.saved_roster_catalog_key.as_ref() != Some(&key)
            || matches!(durable, Some(None));
        let live_prs = cx.try_global::<pr_live::LivePrs>().cloned();
        let chat_facts = workspace_config::ChatFactsSource::resolve(cx);
        let cache = self.read_cache.clone();
        let previous_facts = self.saved_facts.shared_snapshot();
        let previous_roster = seed_roster.then(|| self.roster_facts.clone()).flatten();
        let previous_error = self.saved_facts_error.clone();
        let previous_roster_error = self.roster_facts_error.clone();
        let repo_keys = cx
            .try_global::<workspace_config::LiveWorkspaces>()
            .and_then(|store| store.0.repo_keys());
        let connections = cx
            .try_global::<stage4_live::Stage4Live>()
            .filter(|live| live.has_connection_service())
            .cloned();
        cx.spawn(async move |shell, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    cache.scope(|| {
                        let (facts, roster) = if let Some(store) = &shared_tasks {
                            let facts = crate::lock(&projection, "Project saved workspace facts")
                                .map_err(anyhow::Error::msg)
                                .and_then(|mut projection| {
                                    projection.project(saved_facts::Inputs {
                                        catalog: &snapshot,
                                        roots: &roots,
                                        colors,
                                        dark,
                                        tasks: store,
                                        task_changes: durable.as_ref().and_then(Option::as_ref),
                                        prs: live_prs.as_ref(),
                                        facts: &chat_facts,
                                        connections: connections.as_ref(),
                                        change: pr_change,
                                    })
                                });
                            let roster = if seed_roster {
                                Some(saved_facts::RosterUpdate::Complete(
                                    data::RosterFacts::from_store(
                                        &snapshot,
                                        store,
                                        repo_keys.as_deref(),
                                    ),
                                ))
                            } else if let Some(Some(delta)) = durable {
                                Some(
                                    saved_facts::RosterDelta::prepare(
                                        &snapshot,
                                        store,
                                        delta,
                                        repo_keys.as_deref(),
                                    )
                                    .map_or_else(
                                        || {
                                            saved_facts::RosterUpdate::Complete(
                                                data::RosterFacts::from_store(
                                                    &snapshot,
                                                    store,
                                                    repo_keys.as_deref(),
                                                ),
                                            )
                                        },
                                        saved_facts::RosterUpdate::Delta,
                                    ),
                                )
                            } else {
                                None
                            };
                            (facts, Ok(roster))
                        } else {
                            let facts = workspace_bar::SavedFacts::read_projected(
                                &snapshot,
                                &roots,
                                colors,
                                &tasks,
                                live_prs.as_ref(),
                                &chat_facts,
                                connections.as_ref(),
                            );
                            let roster = data::RosterFacts::read(&snapshot, &tasks)
                                .map(|roster| Some(saved_facts::RosterUpdate::Complete(roster)));
                            (facts, roster)
                        };
                        let facts_error = facts
                            .as_ref()
                            .err()
                            .map(|error| workspace_bar::News {
                                label: format!("Workspace bar: {error:#}"),
                                color: colors.red,
                            })
                            .or_else(|| {
                                matches!(chat_facts, workspace_config::ChatFactsSource::Preview)
                                    .then(|| workspace_bar::News {
                                        label: format!(
                                            "Saved chat facts, pull requests and merge plans · {}",
                                            workspace_config::PREVIEW_AGENT_UNAVAILABLE
                                        ),
                                        color: colors.muted,
                                    })
                            });
                        let roster_error = roster.as_ref().err().map(|error| format!("{error:#}"));
                        let facts_changed = facts
                            .as_ref()
                            .is_ok_and(|facts| facts != previous_facts.as_ref())
                            || facts_error != previous_error;
                        let bar_changed = facts_error != previous_error
                            || facts
                                .as_ref()
                                .is_ok_and(|facts| !facts.same_bar(&previous_facts));
                        let roster_changed = match &roster {
                            Ok(Some(saved_facts::RosterUpdate::Complete(facts))) => {
                                Some(facts) != previous_roster.as_deref()
                            }
                            Ok(Some(saved_facts::RosterUpdate::Delta(_))) => true,
                            _ => false,
                        } || roster_error != previous_roster_error;
                        (
                            facts,
                            roster,
                            facts_error,
                            roster_error,
                            facts_changed,
                            roster_changed,
                            bar_changed,
                        )
                    })
                })
                .await;
            let _ = shell.update(cx, |shell, cx| {
                // Finish the flight even when the result is stale or failed.
                (|| {
                    if shell.saved_facts_generation != generation {
                        return;
                    }
                    let Some(catalog) = shell.owner.read(cx).iced_catalog() else {
                        return;
                    };
                    if Self::saved_facts_catalog_key(catalog) != key {
                        return;
                    }
                    let source = catalog.source.clone();
                    if owner_facts && result.1.is_ok() {
                        shell.saved_roster_catalog_key = Some(key.clone());
                    }
                    if !result.4 && !result.5 {
                        return;
                    }
                    let mut roster_redraw = false;
                    if result.5 {
                        roster_redraw = shell.roster_facts_error != result.3;
                        shell.roster_facts_error = result.3;
                        let changed = match result.1 {
                            Ok(Some(saved_facts::RosterUpdate::Complete(facts))) => {
                                shell.roster_facts = Some(Arc::new(facts));
                                true
                            }
                            Ok(Some(saved_facts::RosterUpdate::Delta(delta))) => shell
                                .roster_facts
                                .as_mut()
                                .is_some_and(|roster| delta.apply(Arc::make_mut(roster))),
                            Ok(None) => false,
                            Err(error) => {
                                eprintln!("read Iced roster {}: {error:#}", source.display());
                                false
                            }
                        };
                        if changed {
                            roster_redraw = true;
                            shell.find_key.replace(None);
                            #[cfg(test)]
                            if shell.saved_facts_dirty {
                                roster_sync_tests::FACTS_APPLIED_WHILE_DIRTY
                                    .set(roster_sync_tests::FACTS_APPLIED_WHILE_DIRTY.get() + 1);
                            }
                            shell.sync_rosters(cx);
                        }
                    }
                    if result.4 {
                        shell.saved_facts_error = result.2;
                        match result.0 {
                            Ok(facts) => {
                                let previous = shell.saved_facts.shared_snapshot();
                                let machines_changed =
                                    facts.repo_machines != previous.repo_machines;
                                let ready_changed = facts.ready_groups != previous.ready_groups;
                                let parked_changed = facts.parked_rows != previous.parked_rows;
                                shell.saved_facts.replace(facts);
                                if machines_changed {
                                    shell.sync_machine_menus(cx);
                                }
                                if owner_facts && let Some(sheet) = &shell.park_sheet {
                                    if parked_changed && sheet.read(cx).parked_rows().is_some() {
                                        let rows = shell.parked_list_rows(cx);
                                        sheet.update(cx, |sheet, cx| sheet.set_rows(rows, cx));
                                    } else if ready_changed
                                        && sheet.read(cx).ready_groups().is_some()
                                    {
                                        let groups = shell
                                            .saved_facts
                                            .shared_snapshot()
                                            .ready_groups
                                            .iter()
                                            .map(|group| (**group).clone())
                                            .collect();
                                        sheet.update(cx, |sheet, cx| sheet.set_ready(groups, cx));
                                    }
                                }
                            }
                            Err(error) => {
                                eprintln!(
                                    "read workspace bar facts {}: {error:#}",
                                    source.display()
                                )
                            }
                        }
                    }
                    if owner_facts {
                        if result.6 {
                            shell.chrome.redraw_bar(cx);
                        }
                        if roster_redraw {
                            shell.render_dirty = true;
                            cx.notify();
                        }
                    } else {
                        cx.notify();
                    }
                })();
                shell.saved_facts_running = false;
                if std::mem::take(&mut shell.saved_facts_dirty) {
                    shell.refresh_saved_facts(cx);
                }
            });
        })
        .detach();
    }
    #[cfg(test)]
    fn spine_input(&self, cx: &App) -> spine::Input {
        self.spine_input_with_attention(cx, &self.attention_snapshot(cx))
    }
    fn spine_now() -> std::time::SystemTime {
        #[cfg(test)]
        if let Some(now) = typing_redraw_tests::NOW.get() {
            return now;
        }
        std::time::SystemTime::now()
    }

    fn spine_input_with_attention(
        &self,
        cx: &App,
        attention: &notifications::AttentionSnapshot,
    ) -> spine::Input {
        let now = Self::spine_now();
        let tab_attention: Vec<_> = self
            .workspaces
            .iter()
            .flat_map(|state| {
                state.sessions.iter().filter_map(|session| {
                    let facts = self.projected_session_attention(state, session.id, cx, attention);
                    let kind = facts.kind?;
                    Some(spine::AttentionRow {
                        workspace: state.workspace.id,
                        target: spine::Target::Tab(session.id.token()),
                        title: state.panes[&session_pane_id(session.id)]
                            .read(cx)
                            .tab_title(),
                        priority: facts.reason.map_or(
                            match kind {
                                workspace_bar::AttentionKind::NeedsYou => 0,
                                workspace_bar::AttentionKind::Failed => 1,
                                workspace_bar::AttentionKind::Review => 3,
                            },
                            |r| r.priority(),
                        ),
                        icon: facts
                            .reason
                            .map_or(
                                match kind {
                                    workspace_bar::AttentionKind::NeedsYou => "●",
                                    workspace_bar::AttentionKind::Failed => "!",
                                    workspace_bar::AttentionKind::Review => "✓",
                                },
                                |r| r.icon(),
                            )
                            .into(),
                        label: facts
                            .reason
                            .map_or(
                                match kind {
                                    workspace_bar::AttentionKind::NeedsYou => {
                                        "Input or approval needed"
                                    }
                                    workspace_bar::AttentionKind::Failed => "Task failed",
                                    workspace_bar::AttentionKind::Review => "Ready to review",
                                },
                                |r| r.label(),
                            )
                            .into(),
                        waiting: self.session_waiting_age(state, session.id, cx, &facts),
                        raised: None,
                    })
                })
            })
            .collect();
        let (mut usage_hint, mut usage_badge) = spine::usage_chrome(
            &self.usage_input.plan_limits,
            chrono::Utc::now().timestamp(),
            workspace_bar::Colors::new(gpui_component::Theme::global(cx).mode.is_dark()),
        );
        if self.usage_input.limits_unavailable {
            usage_hint = workspace_config::PREVIEW_AGENT_UNAVAILABLE.into();
            usage_badge = None;
        }
        let input = spine::Input {
            workspaces: self.chrome_workspaces_with_attention(cx, attention),
            active: self.active_workspace(cx),
            repos_on_bar: self.repos_on_bar(cx),
            attention: tab_attention
                .into_iter()
                .chain(self.spine_task_rows(cx, attention, now))
                .collect(),
            frontmost: self
                .workspaces
                .iter()
                .find(|w| Some(w.workspace.id) == self.active_workspace(cx))
                .and_then(|w| {
                    w.active_session
                        .map(|s| (w.workspace.id, spine::Target::Tab(s.token())))
                }),
            running: self
                .workspaces
                .iter()
                .flat_map(|state| {
                    state.sessions.iter().filter_map(|session| {
                        self.projected_session_attention(state, session.id, cx, attention)
                            .running
                            .then_some((state.workspace.id, spine::Target::Tab(session.id.token())))
                    })
                })
                .collect(),
            pulse_bright: self.attention_pulse(cx),
            usage_open: self.usage_open,
            usage_hint,
            usage_badge,
        };
        #[cfg(test)]
        typing_redraw_tests::ROWS.with_borrow_mut(|rows| *rows = input.attention.clone());
        input
    }
    fn spine_task_rows(
        &self,
        cx: &App,
        attention: &notifications::AttentionSnapshot,
        now: std::time::SystemTime,
    ) -> Vec<spine::AttentionRow> {
        #[cfg(test)]
        if typing_redraw_tests::LEGACY_PROJECTION.get() {
            let mut dates = HashMap::new();
            return self
                .workspaces
                .iter()
                .flat_map(|state| {
                    let root = self.data.terminal_cwd(state.workspace.id, cx);
                    let tasks = self.workspace_tasks(state.workspace.id, cx);
                    spine::task_rows_with_dates(
                        state.workspace.id,
                        tasks.into_iter().filter(|task| {
                            !self.workspaces.iter().any(|state| {
                                state.sessions.iter().any(|session| {
                                    self.session_task(session.id, cx).as_deref()
                                        == Some(&task.task_id)
                                        && self
                                            .session_attention(state, session.id, cx)
                                            .kind
                                            .is_some()
                                })
                            }) && matches!(&task.workspace.location,
                            gitterm_core::tasks::WorkspaceLocationIdentity::Local { directory }
                                if root.as_ref() == Some(directory))
                        }),
                        &mut dates,
                    )
                })
                .map(|row| row.with_age(now))
                .collect();
        }

        self.chrome
            .spine_tasks(self, cx, &attention.task_sessions, now)
    }
    fn strip_input(&self, cx: &App) -> session_strip::Input {
        self.strip_input_with_attention(cx, &self.attention_snapshot(cx))
    }
    fn strip_input_with_attention(
        &self,
        cx: &App,
        attention: &notifications::AttentionSnapshot,
    ) -> session_strip::Input {
        let state = self
            .workspaces
            .iter()
            .find(|w| Some(w.workspace.id) == self.active_workspace(cx));
        let saved = state.and_then(|w| self.owner.read(cx).iced_workspace(w.workspace.id));
        session_strip::Input {
            workspace: state.map(|w| w.workspace.id),
            workspace_name: state.map(|w| w.workspace.name.clone()).unwrap_or_default(),
            workspace_color: saved
                .map(|w| w.color)
                .unwrap_or(gitterm_core::settings::WorkspaceColor::Lavender),
            visible_workspace_count: self.visible_workspace_indices(cx).len(),
            sessions: state
                .into_iter()
                .flat_map(|w| &w.sessions)
                .filter(|s| !bottom_pane_ids(state.unwrap(), cx).contains(&session_pane_id(s.id)))
                .filter(|s| self.session_task(s.id, cx) == self.selected_task)
                .map(|s| {
                    let tab = state.and_then(|state| self.owner.read(cx).iced_tab(state.workspace.id, s.id));
                    // Imported UUIDs are identities, never chat titles. Until the
                    // index resolves one, use Iced's ordinary folder fallback.
                    let untitled = tab.is_some_and(|tab| {
                        tab.chat_session_id.as_deref() == Some(s.title.as_str())
                            || (tab.chat_session_id.is_some()
                                && s.title == gitterm_core::checkout_name::repo_name(Path::new(tab.repo_dir.as_deref().unwrap_or(&tab.dir)))
                                && state.and_then(|state| state.panes.get(&session_pane_id(s.id))).is_none_or(|pane| pane.read(cx).notification_chat_title.is_none()))
                    });
                    let tasks = state.map(|state| self.workspace_tasks(state.workspace.id, cx)).unwrap_or_default();
                    let task = tab
                        .and_then(|tab| tab.task_id.as_ref())
                        .and_then(|id| tasks.iter().find(|task| &task.task_id == id));
                    let attention = self.projected_session_attention(state.unwrap(), s.id, cx, attention);
                    session_strip::Session {
                        id: s.id,
                        kind: s.kind,
                        display_title: {
                            let pane = state.unwrap().panes[&session_pane_id(s.id)].read(cx);
                            let topic = pane.notification_terminal_title()
                                .map(gitterm_core::attention_notifications::strip_title_status_glyphs)
                                .filter(|title| !title.is_empty());
                            topic.map(str::to_owned).unwrap_or_else(|| {
                                if untitled {
                                    gitterm_core::checkout_name::repo_name(std::path::Path::new(&tab.unwrap().dir))
                                } else {
                                    pane.tab_title()
                                }
                            })
                        },
                        chat_title: (s.kind == data::SessionKind::Chat && !untitled && tab.is_none_or(|tab| tab.chat_session_id.is_some()))
                            .then(|| s.title.clone()),
                        task_session_label: task.and_then(|task| {
                            tab.and_then(|tab| tab.task_session_id.as_ref())
                                .and_then(|id| {
                                    task.sessions
                                        .iter()
                                        .find(|session| &session.task_session_id == id)
                                })
                                .map(|session| session.label.clone())
                        }),
                        attention: attention.kind,
                        running: attention.running,
                        pending_requests: attention.pending,
                    }
                })
                .collect(),
            active: state.and_then(|w| w.active_session),
            remote: state.is_some_and(|w| self.data.terminal_cwd(w.workspace.id, cx).is_none()),
            task: self
                .selected_task
                .as_ref()
                .and_then(|id| self.task_records(cx).into_iter().find(|t| &t.task_id == id))
                .map(|t| session_strip::TaskContext {
                    id: t.task_id,
                    title: t.title,
                    issue: t.issue.map(|i| i.key),
                }),
            branch: state
                .map(|w| self.data.status(w.workspace.id, cx).branch)
                .unwrap_or_default(),
            pulse_bright: self.attention_pulse(cx),
            attention_status: state.and_then(|state| self.owner.read(cx).attention_status(state.workspace.id)).map(str::to_owned),
            mic: self.dictation_indicator(cx),
            worktree_follow: self.session_worktree_follow(cx),
        }
    }
    fn spine(&self, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        #[cfg(test)]
        typing_redraw_tests::SPINES.set(typing_redraw_tests::SPINES.get() + 1);
        let weak = cx.weak_entity();
        let now = Self::spine_now();
        let input = self.spine_input_with_attention(cx, &self.chrome.attention(self, cx));
        let (rail, next_age_change) = spine::render(
            &input,
            now,
            workspace_bar::Colors::new(gpui_component::Theme::global(cx).mode.is_dark()),
            Rc::new(move |outcome, window, cx| {
                _ = weak.update(cx, |shell, cx| match outcome {
                    spine::Outcome::ToggleUsage => shell.toggle_usage(window, cx),
                    spine::Outcome::Jump {
                        target: spine::Target::Task(task),
                        ..
                    } => {
                        shell.activate_task(&task, window, cx);
                    }
                    outcome => shell.spine_outcome(outcome, window, cx),
                });
            }),
        );
        self.chrome
            .note_spine_clock(now, next_age_change, input.usage_hint);
        rail.w(px(layout::SPINE_WIDTH + 1.))
    }
    fn chrome_unavailable(&self, label: &str, cx: &mut Context<Self>) {
        self.owner.update(cx, |owner, cx| {
            owner.error = Some(format!("{label} · not available in preview"));
            cx.notify();
        });
    }
    fn workspace_bar(&self, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        #[cfg(test)]
        typing_redraw_tests::BARS.set(typing_redraw_tests::BARS.get() + 1);
        let weak = cx.weak_entity();
        let menu_owner = weak.clone();
        let input = self.chrome.bar_input(self, cx);
        let colors = workspace_bar::Colors::new(gpui_component::Theme::global(cx).mode.is_dark());
        let browser = if chat::policy::is_live(cx) {
            self.browser.bar(colors)
        } else {
            input.browser.clone()
        };
        self.browser.drew(&browser);
        workspace_bar::render(
            &input,
            &browser,
            colors,
            Rc::new(move |outcome, window, cx| {
                _ = weak.update(cx, |shell, cx| {
                    use workspace_bar::Outcome as O;
                    match outcome {
                        O::OpenSettings(id) => shell.open_settings_sheet(id, window, cx),
                        O::OpenReady => shell.open_ready_list(window, cx),
                        O::OpenParked => shell.open_parked_list(window, cx),
                        outcome => shell.bar_outcome(outcome, window, cx),
                    }
                });
            }),
            Rc::new(move |change, _, cx| {
                let _ = menu_owner.update(cx, |shell, cx| {
                    if change.open {
                        shell.bar_menu = Some(change.menu);
                    } else if shell.bar_menu == Some(change.menu) {
                        shell.bar_menu = None;
                    }
                    cx.notify();
                });
            }),
        )
        .h(px(layout::WORKSPACE_BAR_HEIGHT))
    }
    fn session_strip(&self, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        #[cfg(test)]
        typing_redraw_tests::STRIPS.set(typing_redraw_tests::STRIPS.get() + 1);
        let weak = cx.weak_entity();
        session_strip::render(
            &self.strip_input_with_attention(cx, &self.chrome.attention(self, cx)),
            workspace_bar::Colors::new(gpui_component::Theme::global(cx).mode.is_dark()),
            Rc::new(move |outcome, window, cx| {
                _ = weak.update(cx, |shell, cx| match outcome {
                    session_strip::Outcome::BackToWorkspace => {
                        shell.general_context(false, window, cx)
                    }
                    session_strip::Outcome::TaskOverview => shell.general_context(true, window, cx),
                    session_strip::Outcome::ToggleWorktreeFollow => {
                        if let Some(workspace) = shell.active_workspace(cx) {
                            shell.owner.update(cx, |owner, cx| {
                                owner.toggle_session_worktree_follow(workspace, cx)
                            });
                        }
                    }
                    outcome => shell.strip_outcome(outcome, window, cx),
                });
            }),
        )
        .h(px(layout::SESSION_HEIGHT + 1.))
    }
    fn update_regions(
        &mut self,
        change: impl FnOnce(&mut layout::RegionLayout),
        cx: &mut Context<Self>,
    ) {
        let active = self.active_workspace(cx);
        if let Some(state) = self
            .workspaces
            .iter_mut()
            .find(|w| Some(w.workspace.id) == active)
        {
            change(&mut state.store.regions);
            save_layout(state, cx);
        }
        self.save_global_geometry(cx);
        self.sync_git_visibility(true, cx);
        cx.notify();
    }
    const SIDEBAR_MODES: [(SidebarMode, &'static str, &'static str); 3] = [
        (SidebarMode::Work, "Work", "▦"),
        (SidebarMode::Files, "Files", "📁"),
        (SidebarMode::Find, "Find", "≋"),
    ];
    fn sidebar_chevron(collapsed: bool) -> &'static str {
        if collapsed { "▶" } else { "◀" }
    }
    fn sidebar(&self, state: &WorkspaceDock, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        let regions = &state.store.regions;
        let p = Palette::current(cx);
        let id = state.workspace.id;
        let active = Some(id) == self.active_workspace(cx);
        let mut sidebar = div()
            .id("sidebar")
            .debug_selector(move || {
                if active {
                    "sidebar".into()
                } else {
                    format!("workspace-sidebar-{}", id.token())
                }
            })
            .w(px(regions.sidebar_size()))
            .h_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .bg(rgb(p.mantle))
            .overflow_hidden();
        let mut modes = div()
            .flex()
            .items_center()
            .when(regions.sidebar_collapsed, |row| row.flex_col());
        for (mode, title, icon) in Self::SIDEBAR_MODES {
            let selected = regions.sidebar_mode == mode
                || (mode == SidebarMode::Work
                    && matches!(regions.sidebar_mode, SidebarMode::Git | SidebarMode::Agent));
            modes = modes.child(
                div()
                    .when(!regions.sidebar_collapsed, |s| s.flex_1().border_b_2())
                    .when(regions.sidebar_collapsed, |s| s.w_full().border_l_2())
                    .min_w_0()
                    .border_color(if selected {
                        rgb(p.blue).into()
                    } else {
                        gpui::transparent_black()
                    })
                    .child(
                        sidebar_tab_button(
                            title,
                            if regions.sidebar_collapsed {
                                icon
                            } else {
                                title
                            },
                            cx,
                        )
                        .debug_selector(move || title.into())
                        .ghost()
                        .h(px(if regions.sidebar_collapsed { 40. } else { 26. }))
                        .w_full()
                        .when(!regions.sidebar_collapsed, |s| {
                            s.justify_start().px(px(10.))
                        })
                        .when(regions.sidebar_collapsed, |s| s.justify_center().px_0())
                        .rounded_none()
                        .text_color(rgb(if selected { p.text } else { p.subtext0 }))
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                if mode == SidebarMode::Find && safe_mode::active(cx) {
                                    this.open_find_sidebar(window, cx);
                                    return;
                                }
                                this.update_regions(
                                    |regions| {
                                        regions.sidebar_mode = mode;
                                        regions.sidebar_collapsed = false;
                                    },
                                    cx,
                                );
                                if mode == SidebarMode::Work
                                    && safe_mode::active(cx)
                                    && let Some(sidebar) = this
                                        .active_workspace(cx)
                                        .and_then(|id| this.work_sidebars.get(&id))
                                {
                                    sidebar.update(cx, |sidebar, cx| sidebar.load(true, cx));
                                }
                            },
                        )),
                    ),
            );
        }
        let collapse = Button::new("collapse-sidebar")
            .debug_selector(|| "collapse-sidebar".into())
            .ghost()
            .label(Self::sidebar_chevron(regions.sidebar_collapsed))
            .text_size(px(10.))
            .text_color(rgb(p.subtext0))
            .h(px(if regions.sidebar_collapsed { 30. } else { 28. }))
            .when(regions.sidebar_collapsed, |s| s.w_full())
            .when(!regions.sidebar_collapsed, |s| {
                s.custom(
                    gpui_component::button::ButtonCustomVariant::new(cx)
                        .foreground(rgb(p.subtext0).into()),
                )
            })
            .on_click(cx.listener(|this, _, _, cx| {
                this.update_regions(|r| r.sidebar_collapsed = !r.sidebar_collapsed, cx)
            }));
        if regions.sidebar_collapsed {
            sidebar = sidebar.child(modes).child(div().flex_1()).child(collapse);
        } else {
            sidebar = sidebar.child(modes.child(collapse));
        }
        if !regions.sidebar_collapsed && regions.sidebar_mode == SidebarMode::Files {
            sidebar = self.files_sidebar(sidebar, state);
        }
        if !regions.sidebar_collapsed && regions.sidebar_mode == SidebarMode::Git {
            sidebar = self.git_sidebar(sidebar, state);
        }
        if !regions.sidebar_collapsed && regions.sidebar_mode == SidebarMode::Tasks {
            sidebar = sidebar.children(self.task_panel.as_ref().map(|_| self.chrome.task_rail()));
        }
        if !regions.sidebar_collapsed && regions.sidebar_mode == SidebarMode::Agent {
            sidebar = sidebar.children(self.agent_sidebars.get(&state.workspace.id).cloned());
        }
        if !regions.sidebar_collapsed && regions.sidebar_mode == SidebarMode::Work {
            sidebar = sidebar.child(div().flex_1().min_h_0().children(
                self.work_sidebars.get(&state.workspace.id).map(|sidebar| {
                    sidebar
                        .clone()
                        .cached(gpui::StyleRefinement::default().size_full())
                }),
            ));
        }
        if !regions.sidebar_collapsed && regions.sidebar_mode == SidebarMode::Find {
            sidebar = sidebar.child(
                div().flex_1().min_h_0().children(
                    self.find_views
                        .get(&self.find_owner_for(state, state.active_session, cx))
                        .map(|views| views.sidebar.clone()),
                ),
            );
        }
        sidebar
    }
    fn start_resize(
        &mut self,
        bottom: bool,
        position: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let regions = &self.active(cx).store.regions;
        self.resize = Some((
            bottom,
            position,
            if bottom {
                regions.bottom_height
            } else {
                regions.sidebar_width
            },
        ));
        self.content.update(cx, |content, cx| {
            content.resizing = true;
            content.sync_covers(window, cx);
        });
        cx.stop_propagation();
    }
    fn finish_resize(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.resize.take().is_none() {
            return;
        }
        let active = self.active_workspace(cx);
        if let Some(state) = self
            .workspaces
            .iter_mut()
            .find(|w| Some(w.workspace.id) == active)
        {
            save_layout(state, cx);
        }
        self.content.update(cx, |content, cx| {
            content.resizing = false;
            content.sync_covers(window, cx);
        });
    }
    fn sidebar_divider(
        &self,
        state: &WorkspaceDock,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let collapsed = state.store.regions.sidebar_collapsed;
        let id = state.workspace.id;
        let active = Some(id) == self.active_workspace(cx);
        div()
            .id("sidebar-divider")
            .debug_selector(move || {
                if active {
                    "sidebar-divider".into()
                } else {
                    format!("workspace-divider-{}", id.token())
                }
            })
            .w(px(if collapsed { 1. } else { 4. }))
            .h_full()
            .flex_shrink_0()
            .bg(rgb(Palette::current(cx).surface))
            .cursor_col_resize()
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                    if !collapsed {
                        this.start_resize(false, f32::from(event.position.x), window, cx);
                    }
                }),
            )
    }
    fn workspace_slide(&self, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        div()
            .id("workspace-slide-host")
            .debug_selector(|| "workspace-slide-host".into())
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(workspace_navigation::WorkspaceSlide {
                shell: cx.weak_entity(),
            })
    }
    /// One workspace's sidebar and content. The slide builds only those it
    /// shows, while drawing, so this must not notify.
    fn workspace_panel(
        &self,
        id: WorkspaceId,
        cx: &Context<Self>,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        #[cfg(test)]
        idle_redraw_tests::PANEL_BUILDS.set(idle_redraw_tests::PANEL_BUILDS.get() + 1);
        let state = self.workspaces.iter().find(|w| w.workspace.id == id)?;
        let active = Some(id) == self.active_workspace(cx);
        let main = if self.usage_open && active {
            div()
                .id("usage-host")
                .flex_1()
                .min_w_0()
                .h_full()
                .child(self.usage_page.clone())
        } else if self.plans_open && active {
            self.plans_viewer(cx)
        } else {
            self.find_content(state, cx)
        };
        Some(
            div()
                .id("workspace-panel")
                .size_full()
                .flex()
                .child(self.sidebar(state, cx))
                .child(self.sidebar_divider(state, cx))
                .child(
                    div()
                        .id("workspace-main")
                        .debug_selector(move || format!("workspace-main-{}", id.token()))
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .flex()
                        .child(main),
                ),
        )
    }
    fn session_content(
        &self,
        state: &WorkspaceDock,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let active = Some(state.workspace.id) == self.active_workspace(cx);
        if let Some(id) = self.mirror_root(state.workspace.id, cx) {
            return self.mirror_home(&id, cx);
        }
        if active
            && state.active_session.is_none()
            && let Some(home) = self.remote_session_home(cx)
        {
            return home;
        }
        self.slide_workspace_content(state, active, cx)
    }
    /// Looks for a run tab's web address in its output. True when one appeared.
    fn refresh_bottom_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_global_geometry(f32::from(window.viewport_size().height), cx);
        self.refresh_view_appearance(cx);
        self.run_tabs.retain(|id, _| {
            self.workspaces
                .iter()
                .any(|state| state.panes.contains_key(id))
        });
        let Some(state) = self
            .workspaces
            .iter()
            .find(|w| Some(w.workspace.id) == self.active_workspace(cx))
        else {
            return;
        };
        let ids = bottom_pane_ids(state, cx);
        let selected = ids
            .iter()
            .find(|id| pane_id_visible(state, id, cx))
            .or_else(|| ids.first());
        let mut input = self.bottom.read(cx).input.clone();
        input.opened = state.store.regions.bottom_opened || !ids.is_empty();
        input.expanded = state.store.regions.bottom_visible;
        input.window_height = f32::from(window.viewport_size().height);
        input.height =
            bottom_panel::clamp_height(state.store.regions.bottom_height, input.window_height);
        input.tabs = state
            .sessions
            .iter()
            .filter(|s| ids.contains(&session_pane_id(s.id)))
            .map(|s| {
                let pane = state.panes[&session_pane_id(s.id)].read(cx);
                bottom_panel::TerminalTab {
                    id: s.id.token() as usize,
                    title: Some(pane.tab_title()),
                    alive: terminal_alive(pane, cx),
                    run_repo: self
                        .run_tabs
                        .get(&session_pane_id(s.id))
                        .map(|run| run.repo.clone()),
                }
            })
            .collect();
        input.active = state
            .sessions
            .iter()
            .find(|s| selected == Some(&session_pane_id(s.id)))
            .map(|s| s.id.token() as usize);
        input.repos = self.bottom_repos(cx);
        if let Some(run) = selected.and_then(|id| self.run_tabs.get(id))
            && let Some(repo) = input
                .repos
                .iter_mut()
                .find(|repo| repo.key.as_ref() == Some(&run.repo))
        {
            repo.url.clone_from(&run.detected_url);
        }
        let content = selected
            .and_then(|id| state.panes.get(id))
            .cloned()
            .map(|pane| {
                Rc::new(move |_: &mut Window, _: &mut App| {
                    div()
                        .size_full()
                        .capture_any_mouse_down(|event, _, cx| {
                            if event.button == gpui::MouseButton::Right {
                                cx.stop_propagation();
                            }
                        })
                        .capture_any_mouse_up(|event, _, cx| {
                            if event.button == gpui::MouseButton::Right {
                                cx.stop_propagation();
                            }
                        })
                        .child(pane.clone())
                        .into_any_element()
                }) as bottom_panel::ContentSlot
            });
        self.bottom.update(cx, |panel, cx| {
            panel.set_input(input, cx);
            panel.set_content(content, cx);
        });
    }
    fn bottom_repos(&self, cx: &App) -> Vec<bottom_panel::Repo> {
        let state = self.active(cx);
        let owner = self.owner.read(cx);
        if owner.iced_workspace(state.workspace.id).is_some() {
            return self
                .repo_snapshot
                .workspaces
                .get(&state.workspace.id)
                .into_iter()
                .flatten()
                .map(|repo| {
                    let key = repo.key.clone();
                    let command = repo.command.clone();
                    let action = command.as_deref().zip(key.as_ref()).map(|(command, key)| {
                        gitterm_core::run::run_tab_action(self.bottom_facts(cx), key, command)
                    });
                    let run_state = match action {
                        Some(gitterm_core::run::RunTabAction::Focus(_)) => {
                            bottom_panel::RunState::Focus
                        }
                        Some(gitterm_core::run::RunTabAction::Restart(_)) => {
                            bottom_panel::RunState::Restart
                        }
                        _ => bottom_panel::RunState::Run,
                    };
                    bottom_panel::Repo {
                        key,
                        name: repo.name.clone(),
                        command,
                        run_state,
                        url: None,
                    }
                })
                .collect();
        }
        self.data
            .terminal_cwd(state.workspace.id, cx)
            .into_iter()
            .map(|dir| bottom_panel::Repo {
                key: Some(self.task_directories.repo_key(&dir)),
                name: state.workspace.name.clone(),
                command: None,
                run_state: bottom_panel::RunState::Run,
                url: None,
            })
            .collect()
    }
    fn open_bottom_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_workspace(cx).is_none() {
            return;
        }
        self.update_regions(
            |r| {
                r.bottom_visible = !r.bottom_opened || !r.bottom_visible;
                r.bottom_opened = true;
            },
            cx,
        );
        if !self.active(cx).store.regions.bottom_visible {
            self.focus_main_terminal(window, cx);
        } else {
            let state = self.active(cx);
            let ids = bottom_pane_ids(state, cx);
            if let Some(id) = ids
                .iter()
                .find(|id| pane_id_visible(state, id, cx))
                .or_else(|| ids.first())
            {
                self.show_pane(id, window, cx);
            }
        }
    }
    fn focus_main_terminal(&self, window: &mut Window, cx: &mut App) {
        let state = self.active(cx);
        let bottom = bottom_pane_ids(state, cx);
        let pane = state
            .active_session
            .map(session_pane_id)
            .filter(|id| !bottom.contains(id))
            .and_then(|id| state.panes.get(&id));
        pane.map(|p| p.focus_handle(cx))
            .unwrap_or_else(|| self.focus.clone())
            .focus(window, cx);
    }
    fn preview_unavailable(&self, label: &str, cx: &mut Context<Self>) {
        self.owner.update(cx, |owner, cx| {
            owner.error = Some(format!("{label} is not available in preview"));
            cx.notify();
        });
    }
    fn bottom_outcome(
        &mut self,
        outcome: bottom_panel::Outcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use bottom_panel::Outcome as O;
        if self.active_workspace(cx).is_none() {
            return;
        }
        match outcome {
            O::Toggle => self.open_bottom_terminal(window, cx),
            O::Resize { height } => self.update_regions(
                |r| {
                    r.bottom_height =
                        bottom_panel::clamp_height(height, f32::from(window.viewport_size().height))
                },
                cx,
            ),
            O::ToggleMirroring => self.toggle_log_mirroring(cx),
            O::OpenTerminalLogs => self.open_terminal_logs(cx),
            O::AddTerminal { repo } => {
                let cwd = match repo {
                    None => None,
                    Some(key)
                        if self
                            .bottom_repos(cx)
                            .iter()
                            .any(|r| r.key.as_ref() == Some(&key)) =>
                    {
                        match key {
                            gitterm_core::workspace_config::RepoKey::Local(dir) => Some(dir),
                            _ => {
                                self.preview_unavailable("Remote terminal", cx);
                                return;
                            }
                        }
                    }
                    Some(_) => {
                        self.preview_unavailable("Repository terminal", cx);
                        return;
                    }
                };
                let Some(home) = self.data.terminal_cwd(self.active(cx).workspace.id, cx) else {
                    return;
                };
                let cwd = gitterm_core::run::new_bottom_terminal_dir(&home, cwd);
                self.new_terminal_at(DockPlacement::Bottom, Some(cwd), window, cx);
            }
            O::SelectTab { id } | O::CloseTab { id } => {
                let Some(session) = self.active(cx).resolve_session_token(id as u64) else {
                    return;
                };
                let pane_id = session_pane_id(session);
                if !bottom_pane_ids(self.active(cx), cx).contains(&pane_id) {
                    return;
                }
                if matches!(outcome, O::SelectTab { .. }) {
                    self.show_pane(&pane_id, window, cx);
                } else {
                    let tabs = &self.bottom.read(cx).input;
                    let closed = tabs.tabs.iter().position(|tab| tab.id == id).unwrap();
                    let selected = tabs.tabs.iter().position(|tab| Some(tab.id) == tabs.active);
                    let after = gitterm_core::run::bottom_selection_after_close(
                        selected,
                        closed,
                        tabs.tabs.len() - 1,
                    );
                    let remaining: Vec<_> = tabs
                        .tabs
                        .iter()
                        .filter(|tab| tab.id != id)
                        .map(|tab| tab.id)
                        .collect();
                    let previous_focus = window.focused(cx);
                    let closed_had_focus = self.active(cx).panes[&pane_id]
                        .focus_handle(cx)
                        .contains_focused(window, cx);
                    let target = self.active(cx).panes[&pane_id].read(cx).session.clone();
                    if let Some(target) = target {
                        self.close_target(&target, window, cx);
                        self.run_tabs.remove(&pane_id);
                        if let Some(id) = after.and_then(|index| remaining.get(index)) {
                            if let Some(session) = self.active(cx).resolve_session_token(*id as u64)
                            {
                                self.show_pane(&session_pane_id(session), window, cx);
                            }
                            if selected == Some(closed) && closed_had_focus {
                                self.focus_main_terminal(window, cx);
                            } else if let Some(focus) = previous_focus {
                                focus.focus(window, cx);
                            }
                        } else {
                            self.focus_main_terminal(window, cx);
                        }
                    }
                }
            }
            O::OpenUrl { repo } => {
                let tabs = &self.bottom.read(cx).input;
                if let Some(index) = tabs.tabs.iter().position(|tab| {
                    Some(tab.id) == tabs.active && tab.run_repo.as_ref() == Some(&repo)
                }) && let Some(url) =
                    gitterm_core::run::run_tab_url(self.bottom_facts(cx).get(index).copied())
                {
                    cx.open_url(url);
                }
            }
            O::Run { repo } | O::Focus { repo } | O::Restart { repo } => {
                self.run_repo(repo, window, cx)
            }
            O::QuickCommand { id } => self.quick_command(id, window, cx),
        }
        cx.notify();
    }
    fn bottom_facts<'a>(
        &'a self,
        cx: &'a App,
    ) -> Vec<gitterm_core::run::BottomTerminalFact<'a, &'a gitterm_core::workspace_config::RepoKey>>
    {
        let state = self.active(cx);
        let ids = bottom_pane_ids(state, cx);
        state
            .sessions
            .iter()
            .filter_map(|session| {
                let id = session_pane_id(session.id);
                if !ids.contains(&id) {
                    return None;
                }
                let pane = state.panes[&id].read(cx);
                Some(gitterm_core::run::BottomTerminalFact {
                    alive: terminal_alive(pane, cx),
                    run: self
                        .run_tabs
                        .get(&id)
                        .map(|run| gitterm_core::run::RunTabFact {
                            repo: &run.repo,
                            command: &run.command,
                            detected_url: run.detected_url.as_deref(),
                        }),
                })
            })
            .collect()
    }
    fn run_repo(
        &mut self,
        key: gitterm_core::workspace_config::RepoKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use gitterm_core::run::{self, RunCommandUnavailable as U, RunTabAction};
        let repos = self.bottom_repos(cx);
        let repo = repos.iter().find(|repo| repo.key.as_ref() == Some(&key));
        let command = match run::resolve_run_command(
            repo.is_some(),
            repo.map(|repo| run::RunCommandFact {
                is_local: key.is_local(),
                command: repo.command.as_deref(),
            }),
        ) {
            Ok(command) => command.to_owned(),
            Err(reason) => {
                let message = match reason {
                    U::NotListed => "no such repo to run".to_owned(),
                    U::MissingRepo => return,
                    U::RemoteRepo => "only this Mac's repos run here".to_owned(),
                    U::MissingCommand => format!(
                        "{} has no run command",
                        match &key {
                            gitterm_core::workspace_config::RepoKey::Local(dir) =>
                                dir.display().to_string(),
                            _ => repo.map(|r| r.name.clone()).unwrap_or_default(),
                        }
                    ),
                };
                self.owner.update(cx, |owner, cx| {
                    owner.error = Some(message);
                    cx.notify();
                });
                return;
            }
        };
        let action = run::run_tab_action(self.bottom_facts(cx), &key, &command);
        let ids: Vec<_> = self
            .bottom
            .read(cx)
            .input
            .tabs
            .iter()
            .filter_map(|tab| {
                self.active(cx)
                    .resolve_session_token(tab.id as u64)
                    .map(session_pane_id)
            })
            .collect();
        if let RunTabAction::Focus(index) = action {
            self.update_regions(
                |regions| {
                    regions.bottom_visible = true;
                    regions.bottom_opened = true;
                },
                cx,
            );
            self.show_pane(&ids[index], window, cx);
            return;
        }
        let gitterm_core::workspace_config::RepoKey::Local(cwd) = &key else {
            return;
        };
        let owner = self.owner.read(cx);
        let env = self
            .repo_snapshot
            .env
            .get(&key)
            .cloned()
            .unwrap_or_default();
        let overrides = owner
            .iced_workspace(self.active(cx).workspace.id)
            .map(|ws| ws.env_overrides.clone())
            .unwrap_or_default();
        let launch = gitterm_terminal::TerminalLaunch {
            cwd: Some(cwd.clone()),
            env: gitterm_core::workspace_config::layered_env(&env, &overrides)
                .into_iter()
                .map(|(k, v)| (k, Some(v)))
                .collect(),
            startup_command: Some(command.clone()),
            ..Default::default()
        };
        let id = if let RunTabAction::Restart(index) = action {
            let id = ids[index].clone();
            let pane = self.active(cx).panes[&id].clone();
            let token = self.bottom.read(cx).input.tabs[index].id as u64;
            let session = self.active(cx).resolve_session_token(token);
            self.launch_run_terminal(&pane, launch, session, DockPlacement::Bottom, window, cx);
            id
        } else {
            self.new_terminal_launch(
                DockPlacement::Bottom,
                Some(cwd.clone()),
                Some(PaneStart::Run(launch)),
                window,
                cx,
            );
            let Some(id) = self
                .active(cx)
                .sessions
                .last()
                .map(|s| session_pane_id(s.id))
            else {
                return;
            };
            id
        };
        self.run_tabs.insert(
            id.clone(),
            bottom_panel::RunTab {
                repo: key,
                command: command.clone(),
                detected_url: None,
            },
        );
        self.active(cx).panes[&id].update(cx, |pane, cx| {
            pane.title = command;
            cx.notify();
        });
        self.update_regions(
            |regions| {
                regions.bottom_opened = true;
                regions.bottom_visible = true;
            },
            cx,
        );
        self.show_pane(&id, window, cx);
    }
    fn run_url_changed(
        &mut self,
        workspace: WorkspaceId,
        session: SessionId,
        url: &str,
        cx: &mut Context<Self>,
    ) {
        let active = self.active_workspace(cx) == Some(workspace);
        let Some(run) = self.run_tabs.get_mut(&session_pane_id(session)) else {
            return;
        };
        if run.detected_url.is_some() {
            return;
        }
        run.detected_url = Some(url.to_owned());
        if active {
            self.bottom.update(cx, |panel, cx| {
                panel.set_run_url(session.token() as usize, &run.repo, url, cx);
            });
        }
    }

    fn launch_run_terminal(
        &mut self,
        pane: &Entity<Pane>,
        launch: gitterm_terminal::TerminalLaunch,
        run_session: Option<SessionId>,
        placement: DockPlacement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let preview = self.owner.read(cx).preview();
        if let Err(error) = preview::executable(
            preview.as_deref(),
            gitterm_core::preview::Effect::Terminal,
            launch.cwd.as_deref().unwrap_or(Path::new("<terminal>")),
        ) {
            self.owner.update(cx, |owner, cx| {
                owner.error = Some(error.to_string());
                cx.notify();
            });
            return;
        }
        #[cfg(test)]
        let use_agent = self.live_chat_enabled(cx);
        let mut runtime_target = sessions::fresh_target();
        runtime_target.session_uid = terminal_setup::fresh_terminal_uid();
        let host = cx
            .try_global::<task_host::GpuiTaskHost>()
            .map(|h| h.0.clone())
            .filter(|h| h.read(cx).is_live());
        if host.is_none() && self.live_chat_enabled(cx) {
            self.owner.update(cx, |owner, cx| {
                owner.error = Some("Run terminal launch settings unavailable".into());
                cx.notify();
            });
            return;
        }
        let launch = if let Some(host) = &host {
            let name = self.active(cx).workspace.name.clone();
            match host.read(cx).live_terminal_launch(
                &name,
                launch.cwd.as_deref().unwrap_or(Path::new("<terminal>")),
                launch.startup_command.as_deref(),
                &runtime_target,
                true,
                cx,
            ) {
                Ok(launch) => launch,
                Err(error) => {
                    self.owner.update(cx, |owner, cx| {
                        owner.error = Some(error);
                        cx.notify();
                    });
                    return;
                }
            }
        } else {
            #[cfg(test)]
            {
                launch
            }
            #[cfg(not(test))]
            {
                let mut launch = launch;
                launch.prepare_on_agent(false, false);
                launch
            }
        };
        pane.update(cx, |pane, cx| {
            pane.close_terminal(cx);
            pane.session = Some(runtime_target);
            pane.transient_terminal = true;
            pane.exited = false;
            pane.exit_pending = false;
        });
        let target = pane.read(cx).session.clone();
        #[cfg(test)]
        let fixture = (!use_agent).then(|| {
            let mut fixture = launch.clone();
            fixture.program = "/bin/zsh".into();
            fixture.args = vec!["-d".into(), "-l".into()];
            fixture.env.insert(
                "HOME".into(),
                Some(self.config_dir.to_string_lossy().into_owned()),
            );
            fixture.env.insert(
                "ZDOTDIR".into(),
                Some(self.config_dir.to_string_lossy().into_owned()),
            );
            fixture
        });
        let workspace = &self.active(cx).workspace;
        let workspace_id = workspace.id;
        let workspace_uid = self
            .owner
            .read(cx)
            .iced_workspace(workspace.id)
            .and_then(|saved| saved.workspace_uid.clone());
        let catalog_workspace = workspace_uid.is_some()
            && cx
                .try_global::<workspace_config::LiveWorkspaces>()
                .is_some_and(|live| live.0.uses_agent_catalog());
        let uid = target
            .as_ref()
            .expect("run terminal identity")
            .session_uid
            .clone();
        let source = match terminal_setup::managed_start(
            launch,
            workspace_uid.unwrap_or_else(|| workspace.name.clone()),
            uid,
            if run_session.is_some() {
                "run"
            } else {
                "shell"
            }
            .into(),
            false,
            catalog_workspace,
            host.is_some(),
        ) {
            Ok(source) => terminal_setup::local_pty(source, cx),
            Err(error) => {
                pane.update(cx, |pane, cx| {
                    pane.replace_dictation_destination(
                        pane::PaneContent::Error(format!("Start run terminal: {error}")),
                        cx,
                    );
                    pane.mark_exited(cx);
                    cx.notify();
                });
                return;
            }
        };
        let weak = pane.downgrade();
        let run_pane = weak.clone();
        let run_target = target.clone();
        let shell = cx.weak_entity();
        let title = pane.read(cx).title.clone();
        let placement = if placement == DockPlacement::Bottom {
            terminal_setup::Placement::Bottom
        } else {
            terminal_setup::Placement::Main
        };
        let view = cx.new(|cx| {
            #[cfg(test)]
            let terminal = match fixture {
                Some(fixture) => {
                    terminal_setup::launch(fixture, terminal_setup::Placement::Main, cx)
                }
                None => terminal_setup::launch_agent(source, placement, &title, cx),
            };
            #[cfg(not(test))]
            let terminal = terminal_setup::launch_agent(source, placement, &title, cx);
            let terminal = if let Some(session) = run_session {
                let shell = shell.clone();
                terminal.with_run_url_callback(move |_, cx, url| {
                    if run_pane
                        .upgrade()
                        .is_some_and(|pane| pane.read(cx).session == run_target)
                    {
                        let _ = shell.update(cx, |shell, cx| {
                            shell.run_url_changed(workspace_id, session, url, cx);
                        });
                    }
                })
            } else {
                terminal
            };
            let mut terminal = terminal;
            terminal.bind_window(window, cx);
            terminal.with_exit_callback(move |_, cx| {
                if weak
                    .update(cx, |pane, cx| {
                        if pane.session == target {
                            pane.mark_exited(cx);
                            cx.notify();
                            return true;
                        }
                        false
                    })
                    .is_ok_and(|changed| changed)
                {
                    let _ = shell.update(cx, |_, cx| cx.notify());
                }
            })
        });
        self._subscriptions
            .push(cx.observe_in(&view, window, |_, view, window, cx| {
                let view = view.clone();
                window.defer(cx, move |window, cx| {
                    view.update(cx, |view, cx| view.process_events(window, cx));
                });
            }));
        pane.update(cx, |pane, cx| {
            Pane::watch_terminal_input(&view, cx);
            pane.watch_launch_location(&view, cx);
            pane.replace_dictation_destination(pane::PaneContent::Terminal(view), cx);
            cx.notify();
        });
    }
    fn quick_command(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        use gitterm_core::run::{self, QuickCommandTarget};
        let panel = &self.bottom.read(cx).input;
        let selected = panel
            .tabs
            .iter()
            .position(|tab| Some(tab.id) == panel.active);
        let home = self.data.terminal_cwd(self.active(cx).workspace.id, cx);
        let launch = run::resolve_quick_command(
            &panel.quick_commands,
            id,
            selected.and_then(|index| self.bottom_facts(cx).get(index).copied()),
            home.as_deref(),
        );
        let Ok(Some(launch)) = launch else {
            return;
        };
        let pane = match launch.target {
            QuickCommandTarget::SelectedPlainTerminal => {
                let Some(id) = panel.active else {
                    return;
                };
                let Some(session) = self.active(cx).resolve_session_token(id as u64) else {
                    return;
                };
                self.active(cx).panes[&session_pane_id(session)].clone()
            }
            QuickCommandTarget::Spawn { cwd } => {
                self.new_terminal_at(DockPlacement::Bottom, Some(cwd), window, cx);
                let Some(session) = self.active(cx).sessions.last() else {
                    return;
                };
                self.active(cx).panes[&session_pane_id(session.id)].clone()
            }
        };
        let view = match &pane.read(cx).content {
            pane::PaneContent::Terminal(view) => Some(view.clone()),
            _ => None,
        };
        if let Some(view) = view {
            view.update(cx, |view, _| {
                view.backend_mut()
                    .handle(gitterm_terminal::Command::Write(launch.bytes));
            });
        }
        self.update_regions(
            |regions| {
                regions.bottom_visible = true;
                regions.bottom_opened = true;
            },
            cx,
        );
        pane.focus_handle(cx).focus(window, cx);
    }
    fn git_action(
        &mut self,
        workspace: WorkspaceId,
        action: &pane::git_view::GitAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use pane::git_view::GitAction as A;
        match action {
            A::BackToWork => {
                if let Some(state) = self
                    .workspaces
                    .iter_mut()
                    .find(|w| w.workspace.id == workspace)
                {
                    state.store.regions.sidebar_mode = SidebarMode::Work;
                    save_layout(state, cx);
                }
                self.sync_git_visibility(true, cx);
            }
            A::EditFile(path) => self.open_editor(
                content::actions::OpenEditor::terminal(path.clone()),
                window,
                cx,
            ),
            A::OpenWorktree(_) | A::AdoptWorktree(_) | A::RemoveWorktree { .. } => {
                self.live_worktree_action(workspace, action, window, cx);
            }
        }
        cx.notify();
    }
}
fn bottom_pane_ids(state: &WorkspaceDock, cx: &App) -> Vec<String> {
    let mut layout = state.dock.read(cx).dump(cx);
    let Some(bottom) = layout.bottom_dock.take() else {
        return vec![];
    };
    layout.center = bottom.panel().clone();
    layout.left_dock = None;
    layout.right_dock = None;
    layout::pane_order(&layout)
        .into_iter()
        .filter(|id| {
            state.sessions.iter().any(|session| {
                session.kind == data::SessionKind::Terminal && session_pane_id(session.id) == *id
            })
        })
        .collect()
}

impl Shell {
    fn has_dialog(window: &mut Window, cx: &mut App) -> bool {
        use gpui_component::WindowExt;
        window.root::<Root>().flatten().is_some() && window.has_active_dialog(cx)
    }
    fn focused_terminal(
        &self,
        window: &Window,
        cx: &App,
    ) -> Option<Entity<gitterm_terminal::TerminalView>> {
        self.workspaces
            .iter()
            .flat_map(|state| state.panes.values())
            .find_map(|pane| {
                let pane::PaneContent::Terminal(view) = &pane.read(cx).content else {
                    return None;
                };
                view.read(cx)
                    .focus_handle()
                    .contains_focused(window, cx)
                    .then(|| view.clone())
            })
    }
    /// Iced's empty-content `Open Folder` button: the same folder flow as ⌥⇧T.
    fn open_folder_button(&self, cx: &Context<Self>) -> gpui::AnyElement {
        use gpui_component::button::{Button, ButtonVariants as _};
        div()
            .id("empty-open-folder")
            .debug_selector(|| "empty-open-folder".into())
            .child(
                Button::new("empty-open-folder-button")
                    .primary()
                    .label("Open Folder")
                    .on_click(cx.listener(|this, _, w, cx| {
                        this.bar_outcome(workspace_bar::Outcome::OpenFolder, w, cx)
                    })),
            )
            .into_any_element()
    }
    fn active_main_terminal(&self, cx: &App) -> Option<Entity<gitterm_terminal::TerminalView>> {
        let state = self
            .workspaces
            .iter()
            .find(|s| Some(s.workspace.id) == self.active_workspace(cx))?;
        let id = session_pane_id(state.active_session?);
        if bottom_pane_ids(state, cx).contains(&id) {
            return None;
        }
        match &state.panes.get(&id)?.read(cx).content {
            pane::PaneContent::Terminal(view) => Some(view.clone()),
            _ => None,
        }
    }
    /// Terminal menu target: a focused main-area terminal (GPUI can split the
    /// center), else Iced's active main tab, so a focused bottom shell never is.
    fn menu_terminal(
        &self,
        window: &Window,
        cx: &App,
    ) -> Option<Entity<gitterm_terminal::TerminalView>> {
        let focused_main = self.workspaces.iter().find_map(|state| {
            let bottom = bottom_pane_ids(state, cx);
            state.panes.iter().find_map(|(id, pane)| {
                let pane::PaneContent::Terminal(view) = &pane.read(cx).content else {
                    return None;
                };
                (!bottom.contains(id) && view.read(cx).focus_handle().contains_focused(window, cx))
                    .then(|| view.clone())
            })
        });
        focused_main.or_else(|| self.active_main_terminal(cx))
    }
    /// Where keyboard focus is, for the TB key trace.
    fn focus_kind(&self, window: &Window, cx: &App) -> &'static str {
        if self.focused_chat(window, cx).is_some() {
            "chat"
        } else if self.focused_terminal(window, cx).is_some() {
            "terminal"
        } else if window.focused(cx).is_some() {
            "other"
        } else {
            "none"
        }
    }
    fn focused_chat(&self, window: &Window, cx: &App) -> Option<gpui::EntityId> {
        self.workspaces
            .iter()
            .flat_map(|state| state.panes.values())
            .find_map(|pane| {
                (matches!(
                    pane.read(cx).content,
                    pane::PaneContent::Chat(_) | pane::PaneContent::PreviewChat(_)
                ) && pane.focus_handle(cx).contains_focused(window, cx))
                .then(|| pane.entity_id())
            })
    }
    fn active_chat_pane(&self, cx: &App) -> Option<Entity<Pane>> {
        let state = self
            .workspaces
            .iter()
            .find(|s| Some(s.workspace.id) == self.active_workspace(cx))?;
        let pane = state.panes.get(&session_pane_id(state.active_session?))?;
        matches!(
            pane.read(cx).content,
            pane::PaneContent::Chat(_) | pane::PaneContent::PreviewChat(_)
        )
        .then(|| pane.clone())
    }
    fn focus_active_chat_composer(&self, window: &mut Window, cx: &mut App) -> bool {
        let Some(pane) = self.active_chat_pane(cx) else {
            return false;
        };
        match &pane.read(cx).content {
            pane::PaneContent::Chat(view) => {
                let view = view.clone();
                view.update(cx, |view, cx| view.focus_composer(window, cx));
            }
            // Live and saved chats host their ChatView inside a ChatPane.
            pane::PaneContent::PreviewChat(view) => {
                let view = view.clone();
                view.update(cx, |view, cx| view.focus_composer(window, cx));
            }
            _ => return false,
        }
        true
    }
    fn active_agent_tab(&self, cx: &App) -> bool {
        let Some(state) = self
            .workspaces
            .iter()
            .find(|w| Some(w.workspace.id) == self.active_workspace(cx))
        else {
            return false;
        };
        state.sessions.iter().any(|session| {
            Some(session.id) == state.active_session
                && session.kind == data::SessionKind::Chat
                && self.session_task(session.id, cx) == self.selected_task
                && !bottom_pane_ids(state, cx).contains(&session_pane_id(session.id))
        })
    }
    fn menu_context(&self, window: &mut Window, cx: &mut App) -> String {
        use gpui_component::WindowExt;
        let mut context = String::from("GitTermShell");
        if self.dictation_enabled(cx) {
            context.push_str(" IcedStt");
        }
        if self.browser.evidence_open {
            return context;
        }
        if self.usage_open {
            context.push_str(" IcedUsage");
            return context;
        }
        if self.task_switcher.is_some() {
            context.push_str(" IcedTaskSwitcher");
            return context;
        }
        if self.selected_task.is_some() {
            context.push_str(" IcedTaskContext");
        }
        let chat_pane = self.focused_chat(window, cx);
        let chat = chat_pane.is_some();
        let modal = self.shell_modal(window, cx).is_some();
        if !modal {
            context.push_str(" IcedMain");
        }
        if Self::has_dialog(window, cx) {
            context.push_str(" IcedHelp");
        }
        if self.active_agent_tab(cx) {
            context.push_str(" IcedAgentTab");
        }
        let editable = window.root::<Root>().flatten().is_some() && window.has_focused_input(cx);
        if chat && editable {
            context.push_str(" IcedEditable");
        }
        if chat && !modal {
            context.push_str(" IcedChat");
            if chat_pane.is_some_and(|pane| self.chat_find.contains(&pane)) {
                context.push_str(" IcedChatFind");
            }
        }
        if !modal
            && (chat
                || (!editable
                    && self.focused_terminal(window, cx).is_none()
                    && self.active_chat_pane(cx).is_some()
                    && self.content.read(cx).selected.is_none()
                    && self
                        .find_state
                        .borrow()
                        .selected(&self.find_owner(cx))
                        .is_none()))
        {
            context.push_str(" IcedChatFindAllowed");
        }
        if self
            .focused_terminal(window, cx)
            .is_some_and(|v| v.read(cx).is_find_open())
        {
            context.push_str(" IcedTerminalSearch");
        }
        if !modal
            && !chat
            && self.focused_terminal(window, cx).is_none()
            && self
                .active_workspace(cx)
                .and_then(|id| self.selected_files.get(&id))
                .is_some_and(|file| file.changed.is_some())
            && (self.content.read(cx).selected.is_some()
                || self.workspaces.iter().any(|s| {
                    Some(s.workspace.id) == self.active_workspace(cx)
                        && s.panes.iter().any(|(id, p)| {
                            matches!(p.read(cx).content, pane::PaneContent::Review(_))
                                && pane_id_visible(s, id, cx)
                        })
                }))
        {
            context.push_str(" IcedDiff");
        }
        context
    }
    /// The open true modal, topmost first. While one is open, Iced consumes
    /// every background command except `app_menus::Modal::allows`.
    fn shell_modal(&self, window: &mut Window, cx: &mut App) -> Option<app_menus::Modal> {
        self.open_modal(Self::has_dialog(window, cx), cx)
    }
    fn open_modal(&self, dialog_open: bool, cx: &App) -> Option<app_menus::Modal> {
        use app_menus::Modal;
        [
            (self.browser.evidence_open, Modal::BrowserEvidence),
            (self.task_switcher.is_some(), Modal::TaskSwitcher),
            (self.usage_open, Modal::Usage),
            (dialog_open, Modal::Dialog),
            (self.task_panel_modal_open(cx), Modal::Task),
            (self.session_picker.is_some(), Modal::SessionPicker),
        ]
        .into_iter()
        .find_map(|(open, modal)| open.then_some(modal))
    }
    /// The open sheet, Plans view or phone panel. Iced catches only Escape
    /// there, so none of these guards a background command.
    fn open_sheet(&self) -> Option<app_menus::Sheet> {
        use app_menus::Sheet;
        [
            (self.park_sheet.is_some(), Sheet::Park),
            (self.new_work_sheet.is_some(), Sheet::NewWork),
            (self.settings_sheet.is_some(), Sheet::Settings),
            (self.phone_panel().is_some(), Sheet::Phone),
            (self.plans_open, Sheet::Plans),
        ]
        .into_iter()
        .find_map(|(open, sheet)| open.then_some(sheet))
    }
    #[cfg(feature = "stt")]
    fn dictation_target_covered(
        shell: &Entity<Self>,
        has_dispatch_tree: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        use gpui_component::WindowExt;

        if window.has_active_prompt()
            || (window.root::<Root>().flatten().is_some()
                && (window.has_active_dialog(cx) || window.has_active_sheet(cx)))
        {
            return true;
        }
        let shell = shell.read(cx);
        shell.open_sheet().is_some()
            || shell.open_modal(false, cx).is_some()
            || shell.content.read(cx).picker
            || shell.bar_menu.is_some()
            || shell.bottom.read(cx).quick_picker_open()
            || gpui::base::GlobalState::is_in_deferred_context(cx)
            // The first frame has no dispatch tree to inspect.
            || (has_dispatch_tree
                && window.context_stack().iter().any(|context| {
                    context.contains("PopupMenu") || context.contains("AppMenuBar")
                }))
    }
    /// Iced drops every PTY write while one of these is open (main.rs
    /// `Event::TerminalEvent` and `Event::BottomTerminalEvent`): the task
    /// switcher, the new-task form and task prompts, the New Work and Park
    /// sheets (not the Parked and Ready lists) and a PR action confirmation.
    fn pty_blocked(&self, cx: &App) -> bool {
        self.browser.evidence_open
            || self.task_switcher.is_some()
            || self.task_panel_modal_open(cx)
            || self.new_work_sheet.is_some()
            || self
                .park_sheet
                .as_ref()
                .is_some_and(|sheet| sheet.read(cx).is_workspace_sheet())
            || self
                .work_sidebars
                .values()
                .any(|sidebar| sidebar.read(cx).confirm_open())
    }
    /// Every shell action handler, behind the modal guard. GPUI dispatches a
    /// key's bound action before raw-key capture, and context-free bindings
    /// (and menu items) match behind a modal, so the guard sits on the
    /// handlers. A refused action is consumed, never passed to a PTY.
    fn background<A: gpui::Action>(
        cx: &mut Context<Self>,
        handler: impl Fn(&mut Self, &A, &mut Window, &mut Context<Self>) + 'static,
    ) -> impl Fn(&A, &mut Window, &mut App) + 'static {
        cx.listener(move |shell, action: &A, window, cx| {
            if shell
                .shell_modal(window, cx)
                .is_some_and(|modal| !modal.allows(action.name()))
            {
                #[cfg(test)]
                shell.blocked_actions.push(action.name());
                return;
            }
            handler(shell, action, window, cx)
        })
    }
    fn menu_root(&self, window: &mut Window, cx: &mut Context<Self>) -> gpui::Div {
        use app_menus::*;
        let mut menu_context = self
            .menu_context(window, cx)
            .replace(" IcedTerminalSearch", "");
        if self
            .menu_terminal(window, cx)
            .is_some_and(|view| view.read(cx).is_find_open())
        {
            menu_context.push_str(" IcedTerminalSearch");
        }
        div()
            .capture_any_mouse_down(|_, window, _| content::focus::mouse_down(window))
            .capture_any_mouse_up(cx.listener(|this, event: &gpui::MouseUpEvent, _, cx| {
                if event.button == gpui::MouseButton::Left {
                    this.finish_preference_resize(cx);
                }
            }))
            .on_mouse_up_out(
                gpui::MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    // Capture saves an active drag before the finish handler clears it.
                    this.finish_preference_resize(cx);
                }),
            )
            .track_focus(&self.focus)
            .key_context(menu_context.as_str())
            .capture_key_down(cx.listener(Self::guard_app_shortcut))
            // TB diagnostic: a key that reaches here was not consumed below.
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                key_trace::trace("bubble", &event.keystroke, this.focus_kind(window, cx), "");
            }))
            // Iced's key handler closes a modal on Escape before any page-local
            // Escape (the composer's slash menu, an input, find or review).
            .capture_action(cx.listener(Self::modal_escape::<gpui_component::input::Escape>))
            .capture_action(cx.listener(Self::modal_escape::<CloseSlash>))
            .capture_action(cx.listener(Self::modal_escape::<CloseFind>))
            .capture_action(cx.listener(Self::modal_escape::<CloseReview>))
            .on_action(Self::background(cx, |this, _: &SttToggle, w, cx| {
                this.toggle_dictation(w, cx)
            }))
            .on_action(Self::background(cx, |_, _: &Minimize, w, _| {
                w.minimize_window()
            }))
            .on_action(Self::background(cx, |_, _: &Maximize, w, _| {
                w.zoom_window()
            }))
            .on_action(Self::background(cx, |_, _: &Fullscreen, w, _| {
                w.toggle_fullscreen()
            }))
            .on_action(Self::background(
                cx,
                |this, a: &SetSelectionColor, window, cx| {
                    this.set_selection_color(a.color, window, cx)
                },
            ))
            .on_action(Self::background(cx, |this, a: &SetChatWidth, _, cx| {
                this.set_chat_width(a.width, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenNotificationSettings, _, cx| {
                settings::open_notifications(this.owner.clone(), cx);
            }))
            .on_action(Self::background(cx, |this, _: &OpenPlansViewer, w, cx| {
                this.toggle_plans(w, cx)
            }))
            .on_action(Self::background(
                cx,
                |this, _: &ChatsOverviewOpen, w, cx| {
                    if this.active_workspace(cx).is_none() {
                        return;
                    }
                    if this.usage_open {
                        this.toggle_usage(w, cx);
                    }
                    if this.plans_open {
                        this.toggle_plans(w, cx);
                    }
                    this.find_state.borrow_mut().reduce(
                        gitterm_core::find::state::Intent::ClosePreview(this.find_owner(cx)),
                    );
                    this.update_regions(
                        |r| {
                            r.sidebar_mode = SidebarMode::Find;
                            r.sidebar_collapsed = false;
                        },
                        cx,
                    );
                    if safe_mode::active(cx) {
                        this.open_find_sidebar(w, cx);
                    }
                    this.ensure_find_views(w, cx);
                    this.focus.focus(w, cx);
                },
            ))
            .on_action(Self::background(
                cx,
                |this, action: &LaunchAgentPreset, window, cx| {
                    this.launch_agent_preset(action.index, window, cx)
                },
            ))
            .on_action(Self::background(
                cx,
                |this, action: &TaskChildLaunchPreset, window, cx| {
                    this.launch_task_child_preset(action.index, window, cx)
                },
            ))
            .on_action(Self::background(cx, |this, _: &ParkSubmit, _, cx| {
                if let Some(sheet) = &this.park_sheet {
                    sheet.update(cx, |sheet, cx| sheet.submit(cx));
                }
            }))
            .on_action(Self::background(cx, |_, _: &CycleMode, w, cx| {
                Self::chat_action("native_chat::CycleMode", w, cx)
            }))
            .on_action(Self::background(cx, |_, _: &SubmitReview, w, cx| {
                Self::chat_action("native_chat::SubmitReview", w, cx)
            }))
            .on_action(Self::background(cx, |_, _: &CloseReview, w, cx| {
                // The page closes review before find; preserve the host's
                // chat-find marker until the next Escape closes find itself.
                Self::chat_action("native_chat::CloseFind", w, cx)
            }))
            .on_action(Self::background(cx, |_, _: &SubmitPrompt, w, cx| {
                Self::chat_action("native_chat::SubmitPrompt", w, cx)
            }))
            .on_action(Self::background(cx, |_, _: &Newline, w, cx| {
                Self::chat_action("native_chat::Newline", w, cx)
            }))
            .on_action(Self::background(cx, |_, _: &SlashNext, w, cx| {
                Self::chat_action("native_chat::SlashNext", w, cx)
            }))
            .on_action(Self::background(cx, |_, _: &SlashPrevious, w, cx| {
                Self::chat_action("native_chat::SlashPrevious", w, cx)
            }))
            .on_action(Self::background(cx, |_, _: &FillSlash, w, cx| {
                Self::chat_action("native_chat::FillSlash", w, cx)
            }))
            .on_action(Self::background(cx, |_, _: &SubmitSlash, w, cx| {
                Self::chat_action("native_chat::SubmitSlash", w, cx)
            }))
            .on_action(Self::background(cx, |_, _: &CloseSlash, w, cx| {
                Self::chat_action("native_chat::CloseSlash", w, cx)
            }))
            .on_action(Self::background(cx, |this, _: &ToggleSidebar, _, cx| {
                this.update_regions(|r| r.sidebar_collapsed = !r.sidebar_collapsed, cx);
            }))
            .on_action(Self::background(cx, |this, _: &ConsoleToggle, w, cx| {
                this.open_bottom_terminal(w, cx)
            }))
            .on_action(Self::background(cx, |this, a: &WorkspaceSelect, w, cx| {
                this.select_workspace(a.index, w, cx)
            }))
            .on_action(Self::background(cx, |this, a: &TabSelect, w, cx| {
                if let Some(id) = this.strip_input(cx).sessions.get(a.index).map(|s| s.id) {
                    this.pick_session_id(id, w, cx);
                }
            }))
            .on_action(Self::background(cx, |this, _: &WorkspaceClose, w, cx| {
                this.open_park_sheet(w, cx)
            }))
            .on_action(Self::background(
                cx,
                |this, action: &MachineCommand, w, cx| {
                    this.bar_outcome(action.outcome.clone(), w, cx);
                },
            ))
            .on_action(Self::background(cx, |this, _: &OpenFolder, w, cx| {
                // Iced's ⌥⇧T / ⌘O: the in-app folder picker, not the new-work sheet.
                this.bar_outcome(workspace_bar::Outcome::OpenFolder, w, cx)
            }))
            .on_action(Self::background(cx, |this, _: &ToggleHelp, w, cx| {
                use gpui_component::WindowExt;
                if Self::has_dialog(w, cx) {
                    w.close_dialog(cx);
                } else {
                    dialogs::shortcuts(w, cx);
                }
                this.content
                    .update(cx, |content, cx| content.sync_covers(w, cx));
            }))
            .on_action(Self::background(cx, |this, _: &IncreaseUiFont, _, cx| {
                this.resize_font(true, 1., cx)
            }))
            .on_action(Self::background(cx, |this, _: &DecreaseUiFont, _, cx| {
                this.resize_font(true, -1., cx)
            }))
            .on_action(Self::background(cx, |this, _: &IncreaseChatFont, _, cx| {
                this.resize_chat_font(1., cx)
            }))
            .on_action(Self::background(cx, |this, _: &DecreaseChatFont, _, cx| {
                this.resize_chat_font(-1., cx)
            }))
            .on_action(Self::background(
                cx,
                |this, _: &IncreaseTerminalFont, _, cx| this.resize_content_font(1., cx),
            ))
            .on_action(Self::background(
                cx,
                |this, _: &DecreaseTerminalFont, _, cx| this.resize_content_font(-1., cx),
            ))
            .on_action(Self::background(cx, |this, _: &UsageViewToggle, w, cx| {
                this.toggle_usage(w, cx)
            }))
            .on_action(Self::background(cx, |this, _: &RunRepoCommand, w, cx| {
                if let Some(repo) = this
                    .active_workspace(cx)
                    .and_then(|id| this.repo_snapshot.homes.get(&id))
                    .cloned()
                {
                    this.run_repo(repo, w, cx);
                }
            }))
            .on_action(Self::background(cx, |this, _: &ToggleTheme, w, cx| {
                this.toggle_view_theme(w, cx);
            }))
            .on_action(Self::background(
                cx,
                |this, _: &ToggleTerminalLogMirroring, _, cx| {
                    this.toggle_log_mirroring(cx);
                },
            ))
            .on_action(Self::background(
                cx,
                |this, action: &PreviewUnavailable, _, cx| {
                    this.chrome_unavailable(&action.label, cx);
                },
            ))
            .on_action(Self::background(cx, |this, _: &ClearTerminal, w, cx| {
                // Iced writes to the active main tab, never the bottom panel.
                if let Some(view) = this.menu_terminal(w, cx) {
                    view.update(cx, |v, _| {
                        v.backend_mut()
                            .handle(gitterm_terminal::Command::Write(b"clear\n".to_vec()));
                    });
                }
            }))
            .on_action(Self::background(cx, |this, _: &ToggleSearch, w, cx| {
                if let Some(view) = this.menu_terminal(w, cx) {
                    if view.read(cx).is_find_open() {
                        view.update(cx, |v, cx| v.close_find(w, cx));
                    } else {
                        view.update(cx, |v, cx| v.open_find(cx));
                    }
                }
                cx.notify();
            }))
            .on_action(Self::background(cx, |this, _: &SearchNext, w, cx| {
                if let Some(view) = this.menu_terminal(w, cx) {
                    view.update(cx, |v, cx| {
                        v.navigate_find(false, cx);
                    });
                }
            }))
            .on_action(Self::background(
                cx,
                |this, _: &view_preferences::SearchPrev, w, cx| {
                    if let Some(view) = this.menu_terminal(w, cx) {
                        view.update(cx, |v, cx| {
                            v.navigate_find(true, cx);
                        });
                    }
                },
            ))
            .on_action(Self::background(cx, |this, _: &TaskSwitcherOpen, w, cx| {
                this.open_task_switcher(w, cx)
            }))
            .on_action(Self::background(
                cx,
                |this, _: &TaskSwitcherClose, _, cx| {
                    this.switcher_command(task_switcher::Command::Close, cx)
                },
            ))
            .on_action(Self::background(cx, |this, _: &TaskSwitcherNext, _, cx| {
                this.switcher_command(task_switcher::Command::Next, cx)
            }))
            .on_action(Self::background(
                cx,
                |this, _: &TaskSwitcherPrevious, _, cx| {
                    this.switcher_command(task_switcher::Command::Previous, cx)
                },
            ))
            .on_action(Self::background(
                cx,
                |this, _: &TaskSwitcherActivateFirst, _, cx| {
                    this.switcher_command(task_switcher::Command::Activate, cx)
                },
            ))
            .on_action(Self::background(cx, |this, _: &TaskContextBack, w, cx| {
                this.general_context(false, w, cx)
            }))
            .on_action(Self::background(cx, |this, _: &TaskOverview, w, cx| {
                this.general_context(true, w, cx)
            }))
            .on_action(Self::background(
                cx,
                |this, _: &AttentionJumpNext, w, cx| this.attention_jump(w, cx),
            ))
            .on_action(Self::background(cx, Self::escape))
            .on_action(Self::background(
                cx,
                |this, a: &FileSelectByIndex, w, cx| this.select_file(&a.selection, w, cx),
            ))
            .on_action(Self::background(
                cx,
                |this, action: &content::actions::OpenEditor, window, cx| {
                    this.open_editor(action.clone(), window, cx);
                },
            ))
            .on_action(Self::background(
                cx,
                |this, action: &gitterm_gpui_chat::OpenCheckout, window, cx| {
                    this.open_chat_checkout(action.path.as_deref(), window, cx);
                },
            ))
            .on_action(Self::background(cx, |this, _: &EditFile, window, cx| {
                this.edit_selected_file(window, cx);
            }))
            .on_action(Self::background(cx, |this, _: &AgentFindOpen, w, cx| {
                let focused = this.focused_chat(w, cx);
                let pane = focused
                    .and_then(|id| {
                        this.workspaces
                            .iter()
                            .flat_map(|s| s.panes.values())
                            .find(|p| p.entity_id() == id)
                            .cloned()
                    })
                    .or_else(|| this.active_chat_pane(cx));
                if let Some(pane) = pane {
                    this.chat_find.insert(pane.entity_id());
                    pane.focus_handle(cx).focus(w, cx);
                    Self::chat_action("native_chat::Find", w, cx);
                    cx.notify();
                }
            }))
            .on_action(Self::background(cx, |_, _: &Copy, w, cx| {
                use gpui_component::WindowExt;
                if w.has_focused_input(cx) {
                    w.dispatch_action(Box::new(gpui_component::input::Copy), cx);
                } else {
                    Self::chat_action("native_chat::CopyPlain", w, cx);
                }
            }))
            .on_action(Self::background(cx, |_, _: &CopyMarkdown, w, cx| {
                Self::chat_action("native_chat::CopyMarkdown", w, cx)
            }))
            .on_action(Self::background(cx, |_, _: &FindNext, w, cx| {
                Self::chat_action("native_chat::NextMatch", w, cx)
            }))
            .on_action(Self::background(cx, |_, _: &FindPrevious, w, cx| {
                Self::chat_action("native_chat::PreviousMatch", w, cx)
            }))
            .on_action(Self::background(cx, |this, _: &CloseFind, w, cx| {
                if let Some(pane) = this.focused_chat(w, cx) {
                    this.chat_find.remove(&pane);
                }
                Self::chat_action("native_chat::CloseFind", w, cx);
                cx.notify();
            }))
            .on_action(Self::background(cx, |_, _: &Cut, w, cx| {
                w.dispatch_action(Box::new(gpui_component::input::Cut), cx)
            }))
            .on_action(Self::background(cx, |_, _: &Paste, w, cx| {
                w.dispatch_action(Box::new(gpui_component::input::Paste), cx)
            }))
            .on_action(Self::background(cx, |_, _: &SelectAll, w, cx| {
                w.dispatch_action(Box::new(gpui_component::input::SelectAll), cx)
            }))
            .on_action(Self::background(cx, |_, _: &Undo, w, cx| {
                w.dispatch_action(Box::new(gpui_component::input::Undo), cx)
            }))
            .on_action(Self::background(cx, |_, _: &Redo, w, cx| {
                w.dispatch_action(Box::new(gpui_component::input::Redo), cx)
            }))
            .on_action(Self::background(cx, |this, _: &NewTerminal, w, cx| {
                this.new_terminal(w, cx)
            }))
            .on_action(Self::background(
                cx,
                |this, _: &ToggleBottomPanel, w, cx| this.open_bottom_terminal(w, cx),
            ))
            .on_action(Self::background(cx, |this, _: &NewClaudeChat, w, cx| {
                this.new_claude_chat(None, w, cx)
            }))
    }
    fn chat_action(name: &str, window: &mut Window, cx: &mut App) {
        // The chat action types are private. Use GPUI's registered action contract
        // rather than duplicating the chat's find/copy/input implementation.
        let action = cx
            .build_action(name, None)
            .expect("native chat action is registered");
        window.dispatch_action(action, cx);
    }
    #[cfg(test)]
    fn usage_settings_root(&self) -> Result<std::path::PathBuf> {
        self.usage_settings_root
            .clone()
            .map_or_else(workspace_config::iced_config_dir, Ok)
    }

    fn request_usage_scan(&mut self, cx: &mut Context<Self>) {
        if !self.usage_open || self.usage_input.scanning {
            return;
        }
        let backend = match find_sidebar::search::backend(cx, &None) {
            Ok(backend) => backend,
            Err(error) => {
                self.usage_input.error = Some(error);
                self.sync_usage(cx);
                return;
            }
        };
        let Some(executor) = self.owner.read(cx).repo_executor() else {
            self.usage_input.error = Some("This Mac's agent is unavailable".into());
            self.sync_usage(cx);
            return;
        };
        let window = self.usage_input.window;
        self.usage_input.scanning = true;
        self.usage_input.error = None;
        self.sync_usage(cx);
        let job = find_sidebar::agent::Job(executor.spawn(async move {
            backend
                .get_usage_report(window)
                .await
                .map_err(|error| error.to_string())
        }));
        self.usage_scan_task = Some(cx.spawn(async move |shell, cx| {
            let mut job = job;
            let result = (&mut job.0)
                .await
                .unwrap_or_else(|_| Err("Agent Usage request ended".into()));
            let _ = shell.update(cx, |shell, cx| {
                shell.usage_scan_task = None;
                shell.usage_input.scanning = false;
                if let Some(next) = usage::follow_up_window(window, shell.usage_input.window) {
                    shell.usage_input.window = next;
                    shell.request_usage_scan(cx);
                    return;
                }
                match result {
                    Ok(report) => shell.usage_input.report = Some(std::sync::Arc::new(report)),
                    Err(error) => shell.usage_input.error = Some(error),
                }
                shell.sync_usage(cx);
            });
        }));
    }
    fn sync_usage(&self, cx: &mut Context<Self>) {
        self.usage_page.update(cx, |page, cx| {
            let mut input = self.usage_input.clone();
            input.pin_offline = task_host::actions_offline(cx);
            input.now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            page.set_input(input);
            cx.notify();
        });
        cx.notify();
    }
    /// Iced: choosing a workspace from the bar or Ctrl+digit closes Usage.
    pub(crate) fn pick_workspace_id(
        &mut self,
        id: WorkspaceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.usage_open {
            self.toggle_usage(window, cx);
        }
        if self.keep_pick(id, None, cx) {
            return;
        }
        self.select_workspace_id(id, window, cx);
    }
    pub(crate) fn pick_session_id(
        &mut self,
        id: SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(workspace) = self.active_workspace(cx)
            && self.keep_pick(workspace, Some(id), cx)
        {
            return;
        }
        self.select_session_id(id, window, cx);
    }
    fn queue_workspace_open(
        &mut self,
        target: WorkspaceOpenTarget,
        open: impl FnOnce(&mut Shell, &mut Window, &mut Context<Shell>) + 'static,
    ) {
        self.workspace_pick += 1;
        self.pending_pick = None;
        let pending = PendingWorkspaceOpen {
            target,
            pick: self.workspace_pick,
            open: Box::new(open),
        };
        if let Some(prior) = self
            .pending_workspace_opens
            .iter_mut()
            .find(|prior| prior.target == pending.target)
        {
            *prior = pending;
        } else {
            self.pending_workspace_opens.push_back(pending);
        }
    }

    fn wants_workspace_open_selection(&self, pick: Option<u64>) -> bool {
        pick.is_none_or(|pick| pick == self.workspace_pick)
    }

    /// Selection waits for a workspace save. True when one is running and the
    /// pick was kept for `apply_pending_pick`; the last pick wins.
    pub(crate) fn keep_pick(
        &mut self,
        workspace: WorkspaceId,
        session: Option<SessionId>,
        cx: &App,
    ) -> bool {
        self.workspace_pick += 1;
        let pending = self.owner.read(cx).workspace_save_pending;
        if pending {
            self.pending_pick = Some(PendingPick { workspace, session });
        }
        pending
    }
    /// A pick closes sheets and moves focus, so it lapses if one opened since.
    fn apply_pending_pick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.owner.read(cx).workspace_save_pending {
            return;
        }
        let Some(pick) = self.pending_pick.take() else {
            return;
        };
        if self.shell_modal(window, cx).is_some() || self.open_sheet().is_some() {
            return;
        }
        let Some(workspace) = self
            .workspaces
            .iter()
            .find(|w| w.workspace.id == pick.workspace)
        else {
            return;
        };
        if !workspace.on_bar()
            && self
                .pending_workspace_opens
                .iter()
                .any(|open| open.target == WorkspaceOpenTarget::Saved(pick.workspace))
        {
            self.pending_pick = Some(pick);
            return;
        }
        if self.active_workspace(cx) != Some(pick.workspace) || pick.session.is_none() {
            self.select_workspace_id(pick.workspace, window, cx);
        }
        if let Some(session) = pick.session
            && self.active_workspace(cx) == Some(pick.workspace)
        {
            self.select_session_id(session, window, cx);
        }
    }
    fn toggle_usage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.usage_open {
            self.usage_return_focus = window.focused(cx);
        }
        self.usage_open = !self.usage_open;
        self.content.update(cx, |content, cx| {
            content.picker = self.browser.evidence_open
                || self.plans_open
                || self.task_switcher.is_some()
                || self.usage_open;
            content.sync_covers(window, cx);
        });
        if self.usage_open {
            let offline = task_host::actions_offline(cx);
            self.usage_page
                .update(cx, |page, cx| page.set_pin_offline(offline, cx));
            self.refresh_usage_limits(cx);
            self.request_usage_scan(cx);
            self.focus.focus(window, cx);
        } else {
            self.usage_scan_task = None;
            self.usage_input.scanning = false;
            if let Some(focus) = self.usage_return_focus.take() {
                focus.focus(window, cx);
            }
        }
        cx.notify();
    }
    fn refresh_usage_limits(&mut self, cx: &mut Context<Self>) {
        if self.usage_input.limits_unavailable {
            return;
        }
        self.usage_limits_generation += 1;
        let generation = self.usage_limits_generation;
        let link = cx.try_global::<pr_live::LivePrs>().map(|live| live.link());
        let job = cx.background_spawn(async move {
            link.ok_or("Agent plan limits unavailable")??.plan_limits()
        });
        cx.spawn(async move |shell, cx| {
            let result = job.await;
            _ = shell.update(cx, |shell, cx| {
                if shell.usage_limits_generation != generation
                    || shell.usage_input.pin_saving
                    || !shell.usage_open
                {
                    return;
                }
                match result {
                    Ok(file) => shell.usage_input.plan_limits = file,
                    Err(error) => shell.usage_input.pin_error = Some(error),
                }
                shell.sync_usage(cx);
            });
        })
        .detach();
    }
    fn change_routing_pin(
        &mut self,
        pin: Option<gitterm_core::plan_limits::RoutingPin>,
        cx: &mut Context<Self>,
    ) {
        use gitterm_core::remote::client::{HostAction, SetRoutingPinAction};
        if self.usage_input.pin_saving {
            return;
        }
        self.usage_limits_generation += 1;
        self.usage_input.pin_error = None;
        let Some(host) = cx
            .try_global::<task_host::GpuiTaskHost>()
            .map(|host| host.0.clone())
        else {
            self.usage_input.pin_error = Some("Routing host unavailable".into());
            return;
        };
        let link = match host.read(cx).mirror_link() {
            Ok(link) => link,
            Err(error) => {
                self.usage_input.pin_error = Some(format!("Could not save routing pin: {error}"));
                self.sync_usage(cx);
                return;
            }
        };
        self.usage_input.pin_saving = true;
        let job = cx.background_spawn(async move {
            let pin_json = serde_json::to_string(&pin).map_err(|e| e.to_string())?;
            let saved =
                link.host_action(HostAction::SetRoutingPin(SetRoutingPinAction { pin_json }))?;
            serde_json::from_value(saved).map_err(|e| format!("Read saved plan limits: {e}"))
        });
        cx.spawn(async move |shell, cx| {
            let result = job.await;
            _ = shell.update(cx, |shell, cx| {
                shell.usage_input.pin_saving = false;
                match result {
                    Ok(saved) => shell.usage_input.plan_limits = saved,
                    Err(error) => {
                        shell.usage_input.pin_error =
                            Some(format!("Could not save routing pin: {error}"))
                    }
                }
                shell.sync_usage(cx);
            });
        })
        .detach();
    }

    fn usage_intent(&mut self, intent: usage::UsageIntent, cx: &mut Context<Self>) {
        use usage::UsageIntent as I;
        match intent {
            I::SelectWindow(window) => {
                if self.usage_input.window != window {
                    self.usage_input.window = window;
                    self.request_usage_scan(cx);
                }
            }
            I::Refresh => {
                self.refresh_usage_limits(cx);
                self.request_usage_scan(cx);
            }
            I::SelectRepo(repo) => self.usage_input.repo = repo,
            I::ChartTokens(tokens) => self.usage_input.chart_tokens = tokens,
            I::ToggleHeadless => self.usage_input.show_headless = !self.usage_input.show_headless,
            I::PinChanged(pin) => {
                if !crate::chat::policy::is_live(cx) {
                    self.preview_unavailable("Routing pin", cx);
                } else {
                    self.change_routing_pin(pin, cx);
                }
            }
        }
        self.sync_usage(cx);
    }
    fn resize_content_font(&mut self, delta: f32, cx: &mut Context<Self>) {
        if self.active_agent_tab(cx) {
            self.resize_chat_font(delta, cx);
        } else {
            self.resize_font(false, delta, cx);
        }
    }
    fn set_chat_width(&mut self, width: gitterm_core::settings::ChatWidth, cx: &mut Context<Self>) {
        theme::set_chat_width(width, cx);
        self.save_view_preferences(move |settings| settings.chat_width = width, cx);
        let live = Self::live_preferences(cx);
        for state in &mut self.workspaces {
            if !live {
                state.store.regions.chat_width = Some(width);
                save_layout(state, cx);
            }
            for pane in state.panes.values() {
                pane.update(cx, |pane, cx| {
                    if let pane::PaneContent::Chat(view) = &pane.content {
                        view.update(cx, |view, cx| view.set_width(width, cx));
                    } else if let pane::PaneContent::PreviewChat(view) = &pane.content {
                        view.update(cx, |view, cx| view.set_width(width, cx));
                    }
                    cx.notify();
                });
            }
        }
        cx.notify();
    }
    fn resize_chat_font(&mut self, delta: f32, cx: &mut Context<Self>) {
        let size = (theme::chat_appearance(cx).font_size + delta).clamp(11., 22.);
        if size == theme::chat_appearance(cx).font_size {
            return;
        }
        theme::set_chat_font_size(size, cx);
        self.save_view_preferences(move |settings| settings.chat_font_size = size, cx);
        let live = Self::live_preferences(cx);
        for state in &mut self.workspaces {
            if !live {
                state.store.regions.chat_font_size = Some(size);
                save_layout(state, cx);
            }
            for pane in state.panes.values() {
                pane.update(cx, |pane, cx| {
                    if let pane::PaneContent::Chat(view) = &pane.content {
                        view.update(cx, |view, cx| {
                            view.set_appearance(theme::chat_appearance(cx), cx)
                        });
                    }
                    cx.notify();
                });
            }
        }
        cx.notify();
    }
    fn resize_font(&mut self, ui: bool, delta: f32, cx: &mut Context<Self>) {
        let mut fonts = theme::font_sizes(cx);
        let value = if ui {
            &mut fonts.ui
        } else {
            &mut fonts.terminal
        };
        let next = (*value + delta).clamp(10., 24.);
        if next == *value {
            return;
        }
        *value = next;
        theme::set_font_sizes(fonts, cx);
        self.save_view_preferences(
            move |settings| {
                settings.ui_font_size = fonts.ui;
                settings.terminal_font_size = fonts.terminal;
            },
            cx,
        );
        let live = Self::live_preferences(cx);
        for state in &mut self.workspaces {
            if !live {
                state.store.regions.fonts = Some(fonts);
                save_layout(state, cx);
            }
            for pane in state.panes.values() {
                if let pane::PaneContent::Terminal(view) = &pane.read(cx).content {
                    theme::sync_terminal_typography(&view.clone(), cx);
                }
            }
        }
        cx.notify();
    }
    fn escape(&mut self, _: &app_menus::Escape, window: &mut Window, cx: &mut Context<Self>) {
        if self.close_browser_evidence(window, cx) {
            return;
        }
        if self.task_switcher.is_some() {
            self.task_switcher_outcome(&task_switcher::Outcome::Close, window, cx);
            return;
        }
        if self.usage_open {
            self.toggle_usage(window, cx);
            return;
        }
        if self.focused_terminal(window, cx).is_some()
            && self.close_sheet_behind_terminal(window, cx)
        {
            return;
        }
        if self.session_picker.is_some()
            || self.park_sheet.is_some()
            || self.new_work_sheet.is_some()
            || self.settings_sheet.is_some()
            || self.phone_panel().is_some()
            || Self::has_dialog(window, cx)
        {
            cx.propagate();
            return;
        }
        if self.dismiss_task_modal(window, cx) || self.close_pr_confirm(window, cx) {
            return;
        }
        if self.bar_menu.take().is_some() {
            cx.notify();
            return;
        }
        if self
            .bottom
            .update(cx, |bottom, cx| bottom.dismiss_quick_picker(cx))
        {
            return;
        }
        if self.plans_open {
            self.toggle_plans(window, cx);
            return;
        }
        if self
            .focused_terminal(window, cx)
            .is_some_and(|v| v.read(cx).is_find_open())
        {
            // Terminal search owns its Escape handler.
            cx.propagate();
        } else if self
            .focused_chat(window, cx)
            .is_some_and(|pane| self.chat_find.remove(&pane))
        {
            Self::chat_action("native_chat::CloseFind", window, cx);
            cx.notify();
        } else if let Some(workspace) = self.active_workspace(cx).filter(|id| {
            self.selected_files.contains_key(id) || self.content.read(cx).selected.is_some()
        }) {
            self.selected_files.remove(&workspace);
            self.close_file_viewer(workspace, window, cx);
            if let Some(session) = self
                .workspaces
                .iter()
                .find(|s| s.workspace.id == workspace)
                .and_then(|s| s.active_session)
            {
                self.show_workspace_pane(workspace, &session_pane_id(session), window, cx);
            }
            if self.active(cx).store.regions.sidebar_mode == SidebarMode::Find
                && self
                    .find_state
                    .borrow()
                    .selected(&self.find_owner(cx))
                    .is_some()
            {
                self.focus.focus(window, cx);
            }
            cx.notify();
        } else if self.active_workspace(cx).is_some()
            && self.active(cx).store.regions.sidebar_mode == SidebarMode::Find
            && self
                .find_state
                .borrow()
                .selected(&self.find_owner(cx))
                .is_some()
        {
            let owner = self.find_owner(cx);
            self.find_outcome(&owner, &find_sidebar::FindOutcome::ClosePreview, window, cx);
        } else {
            self.focus.focus(window, cx);
        }
    }
    /// Capture phase: while a modal is open, a child's Escape action runs
    /// the shell's Escape first. Where that defers to the modal itself (a
    /// sheet or dialog), the child action continues as before.
    fn modal_escape<A: gpui::Action>(
        &mut self,
        _: &A,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.shell_modal(window, cx).is_none() && self.open_sheet().is_none() {
            return;
        }
        cx.stop_propagation();
        self.escape(&app_menus::Escape, window, cx);
    }
    /// Iced's key handler closes a sheet on Escape wherever focus is (main.rs
    /// `Event::KeyPressed`); a sheet's own key handler only sees the key when
    /// focus is inside it. With a terminal holding focus behind the sheet,
    /// in Iced's order: New Work, Park, workspace settings, phone panel.
    fn close_sheet_behind_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if let Some(sheet) = self.new_work_sheet.clone() {
            sheet.update(cx, |sheet, cx| sheet.cancel(cx));
        } else if let Some(sheet) = self.park_sheet.clone() {
            sheet.update(cx, |sheet, cx| sheet.cancel(cx));
        } else if let Some(sheet) = self.settings_sheet.clone() {
            sheet.update(cx, |sheet, cx| sheet.escape(window, cx));
        } else if let Some(panel) = self.phone_panel().cloned() {
            panel.update(cx, |panel, cx| panel.close(cx));
        } else {
            return false;
        }
        true
    }
    /// Iced `PrEvent::ActionClose` on Escape (a running command keeps the
    /// confirmation open). It was open, so this reports true.
    fn close_pr_confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self
            .work_sidebars
            .values()
            .any(|sidebar| sidebar.read(cx).confirm_open())
        {
            return false;
        }
        for sidebar in self.work_sidebars.values() {
            sidebar.update(cx, |sidebar, cx| sidebar.confirm_close(cx));
        }
        self.focus.focus(window, cx);
        true
    }
    fn guard_app_shortcut(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let focus = self.focus_kind(window, cx);
        key_trace::trace("capture", &event.keystroke, focus, "");
        if self.browser.evidence_open {
            key_trace::trace("stopped", &event.keystroke, focus, "by=browser-evidence");
            if event.keystroke.key == "escape" {
                self.close_browser_evidence(window, cx);
            }
            cx.stop_propagation();
            return;
        }
        // A terminal can hold focus behind these (its focus is set in code,
        // or the sheet's field lost it); no key may reach its PTY.
        if self.pty_blocked(cx) && self.focused_terminal(window, cx).is_some() {
            key_trace::trace("stopped", &event.keystroke, focus, "by=pty-blocked");
            // Iced's key handler closes the surface on Escape wherever focus
            // is; only the PTY write is dropped.
            if event.keystroke.key == "escape" {
                self.escape(&app_menus::Escape, window, cx);
            }
            cx.stop_propagation();
            return;
        }
        if self.task_switcher.is_some() {
            return;
        }
        // Page-local review, composer pickers and find consume Escape before
        // the host's quick commands, viewers and navigation.
        if event.keystroke.key == "escape"
            && !self.plans_open
            && !self.usage_open
            && self.session_picker.is_none()
            && self.park_sheet.is_none()
            && self.new_work_sheet.is_none()
            && self.settings_sheet.is_none()
            && !Self::has_dialog(window, cx)
            && self.bar_menu.is_none()
            && !self.task_panel_modal_open(cx)
            && self.focused_chat(window, cx).is_some()
        {
            return;
        }
        if event.keystroke.key == "escape"
            && !self.usage_open
            && self.session_picker.is_none()
            && self.park_sheet.is_none()
            && self.new_work_sheet.is_none()
            && self.settings_sheet.is_none()
            && !Self::has_dialog(window, cx)
            && self
                .bottom
                .update(cx, |bottom, cx| bottom.dismiss_quick_picker(cx))
        {
            cx.stop_propagation();
            return;
        }
        if event.keystroke.key == "escape"
            && (self.session_picker.is_some()
                || self.park_sheet.is_some()
                || self.new_work_sheet.is_some()
                || self.settings_sheet.is_some()
                || self.phone_panel().is_some()
                || Self::has_dialog(window, cx)
                || self
                    .focused_terminal(window, cx)
                    .is_some_and(|v| v.read(cx).is_find_open()))
        {
            return;
        }
        let stroke = &event.keystroke;
        // Iced: Cmd+C / Cmd+V belong to whatever has focus; a terminal copies
        // and pastes them itself (src/main.rs chord table). The chat's own
        // Cmd+C/V bindings must not reserve them away from a PTY.
        let focus_owned = stroke.modifiers == gpui::Modifiers::command()
            && matches!(stroke.key.as_str(), "c" | "v");
        let reserved = !focus_owned
            && cx.key_bindings().borrow().bindings().any(|binding| {
                binding.action().name().starts_with("gitterm_iced::")
                    && binding.keystrokes().first().is_some_and(|key| {
                        key.key() == stroke.key && *key.modifiers() == stroke.modifiers
                    })
                    && (stroke.modifiers.platform
                        || stroke.modifiers.control
                        || stroke.modifiers.alt
                        || stroke.key == "escape")
            });
        if reserved {
            key_trace::trace("stopped", &event.keystroke, focus, "by=reserved-chord");
            // Unimplemented actions stay unavailable for native menu validation,
            // but their reserved chords must never fall through to a PTY.
            cx.stop_propagation();
        }
    }
    fn select_file(
        &mut self,
        selection: &app_menus::FileSelection,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use app_menus::FileSelection;
        let Some(workspace) = self.active_workspace(cx) else {
            return;
        };
        let files = self.data.status(workspace, cx).files;
        let current = self.selected_files.get(&workspace).and_then(|selected| {
            files.iter().position(|file| {
                selected
                    .changed
                    .as_ref()
                    .is_some_and(|s| s.path == file.path && s.staged == file.staged)
            })
        });
        let index = match selection {
            FileSelection::Next => current.and_then(|i| i.checked_add(1)),
            FileSelection::Previous => current.and_then(|i| i.checked_sub(1)),
            FileSelection::First => Some(0),
            FileSelection::Last => files.len().checked_sub(1),
        };
        if let Some(file) = index.and_then(|i| files.get(i)).cloned() {
            self.owner
                .update(cx, |owner, cx| owner.open_changed_file(workspace, file, cx));
        }
    }
}

impl Focusable for Shell {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.refresh_sheet_remote_groups(cx);
        #[cfg(test)]
        idle_redraw_tests::SHELL_RENDERS.set(idle_redraw_tests::SHELL_RENDERS.get() + 1);
        // GPUI visits ancestors of a dirty input. Only real Shell changes or
        // resize need the workspace/session walks and view synchronization.
        let viewport = window.viewport_size();
        if self.render_dirty || self.render_viewport != Some(viewport) {
            self.render_dirty = false;
            self.render_viewport = Some(viewport);
            self.prepare_render(window, cx);
        }
        // Plans replaces the dock in the rendered tree. A retained terminal
        // cannot keep keyboard focus there: its detached path misses Escape.
        if self.plans_open && self.focused_terminal(window, cx).is_some() {
            self.focus.focus(window, cx);
        }
        gitterm_terminal::InputGate::set(self.pty_blocked(cx), cx);
        let p = Palette::current(cx);
        if !self.workspaces.iter().any(|state| state.on_bar()) {
            return self
                .menu_root(window, cx)
                .relative()
                .size_full()
                .flex()
                .font_family(gpui_component::Theme::global(cx).font_family.clone())
                .text_size(gpui_component::Theme::global(cx).font_size)
                .bg(rgb(p.base))
                .text_color(rgb(p.text))
                .child(self.chrome.spine())
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .flex()
                        .flex_col()
                        .children(safe_mode::banner(cx))
                        .children(self.agent_banner.clone())
                        .child(self.chrome.session_strip())
                        .child(
                            div()
                                .flex_1()
                                .min_h_0()
                                .p_4()
                                .when(self.usage_open, |area| area.child(self.usage_page.clone()))
                                .when(!self.usage_open, |area| {
                                    area.child("No local workspaces yet")
                                        .child(self.open_folder_button(cx))
                                })
                                .children(
                                    self.owner
                                        .read(cx)
                                        .notice()
                                        .map(str::to_owned)
                                        .map(|error| div().text_color(rgb(p.red)).child(error)),
                                ),
                        )
                        .child(self.chrome.workspace_bar()),
                )
                .children(self.new_work_sheet.clone())
                .children(self.remote_overlays())
                .children(self.browser_evidence_element())
                .into_any_element();
        }
        let state = self.active(cx);
        // AppKit draws embedded pages over GPUI, so a floating notice would be
        // hidden behind one that reaches the bottom of the window.
        let native_below = !self.bottom.read(cx).input.visible()
            && (self.plans_open || self.content.read(cx).shows_viewer(state.workspace.id));
        let mut content = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .children(safe_mode::banner(cx))
            .children(self.agent_banner.clone())
            .child(self.chrome.session_strip());
        if let Some(error) = &state.error {
            content = content.child(div().p_2().text_color(rgb(p.red)).child(error.clone()));
        }
        self.menu_root(window, cx)
            .relative()
            .size_full()
            .flex()
            .font_family(gpui_component::Theme::global(cx).font_family.clone())
            .text_size(gpui_component::Theme::global(cx).font_size)
            .text_color(rgb(p.text))
            .bg(rgb(p.base))
            .on_mouse_move(
                cx.listener(|this, event: &gpui::MouseMoveEvent, window, cx| {
                    if let Some((bottom, start, original)) = this.resize {
                        if bottom {
                            let active = this.active_workspace(cx);
                            if let Some(state) = this
                                .workspaces
                                .iter_mut()
                                .find(|w| Some(w.workspace.id) == active)
                            {
                                state.store.regions.bottom_height =
                                    (original + start - f32::from(event.position.y)).clamp(
                                        32.,
                                        (f32::from(window.viewport_size().height) - 140.).max(32.),
                                    );
                            }
                        } else {
                            this.sidebar_width = layout::clamp_sidebar(
                                original + f32::from(event.position.x) - start,
                            );
                            for workspace in &mut this.workspaces {
                                workspace.store.regions.resize_sidebar(this.sidebar_width);
                            }
                        }
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up(
                gpui::MouseButton::Left,
                cx.listener(|this, _, window, cx| this.finish_resize(window, cx)),
            )
            .on_mouse_up_out(
                gpui::MouseButton::Left,
                cx.listener(|this, _, window, cx| this.finish_resize(window, cx)),
            )
            .child(self.chrome.spine())
            .child(
                content
                    .child(self.workspace_slide(cx))
                    .child(self.bottom.clone())
                    .children(self.owner.read(cx).notice().map(|error| {
                        let notice = div()
                            .id("preview-notice")
                            .debug_selector(|| "preview-notice".into())
                            .px_2()
                            .py_1()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_size(px(12.))
                            .text_color(rgb(p.red))
                            .child(div().flex_1().child(error.to_owned()))
                            .child(
                                Button::new("dismiss-preview-notice")
                                    .ghost()
                                    .label("×")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.owner.update(cx, |owner, _| owner.dismiss_notice());
                                        cx.notify();
                                    })),
                            );
                        if native_below {
                            return notice.into_any_element();
                        }
                        // Float over the page, so a notice never moves it.
                        div()
                            .relative()
                            .h_0()
                            .w_full()
                            .child(
                                notice
                                    .occlude()
                                    .absolute()
                                    .bottom(px(8.))
                                    .right(px(8.))
                                    .max_w(gpui::relative(0.7))
                                    .rounded(px(6.))
                                    .border_1()
                                    .border_color(rgb(p.border))
                                    .bg(rgb(p.mantle))
                                    .shadow_md(),
                            )
                            .into_any_element()
                    }))
                    .child(self.chrome.workspace_bar()),
            )
            .children(self.session_picker.clone())
            .children(self.park_sheet.clone())
            .children(self.new_work_sheet.clone())
            .children(self.settings_sheet.clone())
            .children(self.task_switcher.clone())
            .children(
                self.task_panel
                    .as_ref()
                    .filter(|_| self.task_panel_modal_open(cx))
                    .and_then(|panel| task_panel::modal_view(panel, self.task_inputs(cx), cx)),
            )
            .children(self.remote_overlays())
            .children(self.browser_evidence_element())
            .child(content::visual::reconciler(self.content.clone()))
            .into_any_element()
    }
}

#[cfg(test)]
fn load_local_workspaces(
    store: &mut workspace_config::WorkspaceStore,
    folders: Vec<std::path::PathBuf>,
) -> Result<(WorkspaceStatus, preview::SaveResult)> {
    let mut model = WorkspaceStatus::default();
    // A removed saved folder still reaches the normal status/error UI.
    for folder in store.load()? {
        model.add(folder, Instant::now());
    }
    for folder in folders {
        model.add(workspace_config::local_folder(&folder)?, Instant::now());
    }
    let save = store.save_async(&model.folders())?;
    Ok((model, save))
}

/// Bind before menus: native accelerators are derived from the installed keymap.
fn install_app_menus(cx: &mut App) {
    if cx.try_global::<lifetime::Shutdown>().is_some() {
        lifetime::watch_signals(cx);
    }
    cx.bind_keys(app_menus::key_bindings());
    app_menus::MachinesMenu::install(cx);
    cx.on_action(|_: &app_menus::Hide, cx| cx.hide());
    cx.on_action(|_: &app_menus::HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &app_menus::ShowAll, cx| cx.unhide_other_apps());
    cx.on_action(|_: &app_menus::Quit, cx| lifetime::quit(cx));
    cx.on_action(|_: &app_menus::About, _| {
        #[cfg(not(test))]
        {
            let mtm = objc2::MainThreadMarker::new().expect("GPUI runs on the main thread");
            objc2_app_kit::NSApplication::sharedApplication(mtm).orderFrontStandardAboutPanel(None);
        }
    });
}

struct LiveStartup {
    settings: workspace_config::IcedSettings,
    roots: std::sync::Arc<gitterm_core::preview::Preview>,
    lifetime: lifetime::CheckedLifetime,
    services: std::sync::Arc<gitterm_core::preview::service::ServiceContext>,
    desktop: gitterm_core::desktop_store::DesktopStore,
    workspaces: gitterm_core::workspace_config::WorkspacesFile,
    notice: Option<String>,
    /// Stage 4: the agent's settings and this device's presentation.
    stage4: stage4_live::Stage4Live,
}

/// Why Live startup is waiting for the owner.
enum StartupWait {
    Catalog(live_catalog_startup::Waiting),
    Settings(stage4_live::ConnectError),
}

impl std::fmt::Display for StartupWait {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Catalog(waiting) => formatter.write_str(&waiting.message),
            Self::Settings(error) => error.fmt(formatter),
        }
    }
}

impl StartupWait {
    fn unavailable(&self) -> bool {
        match self {
            Self::Catalog(waiting) => waiting.unavailable,
            Self::Settings(error) => {
                matches!(error, stage4_live::ConnectError::AgentUnavailable(_))
            }
        }
    }
}

fn prepare_catalog(source: &std::path::Path) -> Result<Result<LiveStartup, StartupWait>> {
    match live_catalog_startup::open(source) {
        Ok(prepared) => LiveStartup::prepare(source, prepared, &stage4_live::KeychainVault)
            .map(|prepared| prepared.map_err(StartupWait::Settings)),
        Err(waiting) => Ok(Err(StartupWait::Catalog(waiting))),
    }
}

impl LiveStartup {
    fn prepare(
        source: &std::path::Path,
        prepared: live_catalog_startup::Prepared,
        vault: &dyn gitterm_core::remote::stage4_client::DeviceVault,
    ) -> Result<Result<Self, stage4_live::ConnectError>> {
        use gitterm_core::desktop_store::DesktopStore;

        let roots = preview::roots_from_environment(false)?;
        let lifetime = lifetime::Lifetime::check_live_startup(&roots);
        let agent_root = live_catalog_startup::live_agent_root()
            .ok_or_else(|| anyhow::anyhow!("resolve the agent root"))?;
        let live = match stage4_live::connect(&agent_root, source, roots.root(), false, vault) {
            Ok(live) => live,
            Err(error) => return Ok(Err(error)),
        };
        let prepared_backend = live
            .agent_session()
            .map(|session| session.owner_backend(prepared.backend.config().clone()))
            .unwrap_or(prepared.backend);
        let desktop = DesktopStore::with_workspace_catalog(
            roots.root(),
            source,
            prepared_backend,
            prepared.document,
            Some(std::sync::Arc::new(live.clone())
                as std::sync::Arc<
                    dyn gitterm_core::stage4_settings::DeviceShard,
                >),
        )
        .map_err(anyhow::Error::msg)?;
        let settings = serde_json::from_value(serde_json::to_value(&*live.settings())?)?;
        let services = std::sync::Arc::new(
            gitterm_core::preview::service::ServiceContext::production(
                source,
                std::process::id().to_string(),
            )?
            .for_gpui_live(),
        );
        let workspaces = live::startup_workspaces(&desktop)?;
        Ok(Ok(Self {
            settings,
            roots,
            lifetime,
            services,
            desktop,
            workspaces,
            notice: prepared.notice,
            stage4: live,
        }))
    }
}

pub fn standalone_repo_review(
    mode: launch::LaunchMode,
    path: std::path::PathBuf,
) -> Result<(), String> {
    use gitterm_core::remote::{protocol::v6 as pb, repo, stage4_client};
    if mode != launch::LaunchMode::Live {
        return Err(
            "Repository review needs a Live agent. Use --live with an admitted checkout.".into(),
        );
    }
    let checkout = std::path::absolute(path).map_err(|error| format!("Open checkout: {error}"))?;
    let root = live_catalog_startup::live_agent_root().ok_or("Cannot resolve the agent root")?;
    let config = local_agent::agent_from_config_dir(&root)?;
    let agent = stage4_client::LocalAgent::read(&root).map_err(|error| error.to_string())?;
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("Start review executor: {error}"))?;
    let (status, patches) = executor.block_on(async {
        let session = stage4_client::open(
            &agent,
            &stage4_live::KeychainVault,
            gitterm_core::stage4::CLIENT_STORES,
            false,
            "GitTerm",
        )
        .await
        .map_err(|error| error.to_string())?;
        if !session.has_capability(repo::CAPABILITY) {
            return Err("Update agent".into());
        }
        let backend = session.owner_backend(config.into());
        let catalog = backend
            .catalog_snapshot()
            .await
            .map_err(|error| error.to_string())?;
        let admission = backend
            .resolve_catalog_checkout(catalog.catalog_id, checkout.to_string_lossy().into_owned())
            .await
            .map_err(|error| error.to_string())?;
        let checkout_string = admission.cwd;
        let checkout = std::path::PathBuf::from(&checkout_string);
        let scope = repo::Scope {
            backend,
            workspace_uid: admission.workspace_uid,
        };
        let mut stream = scope
            .client()
            .await
            .map_err(repo::message)?
            .watch_checkout(
                scope
                    .request(pb::RepoWatchCheckoutRequest {
                        workspace_uid: scope.workspace_uid.clone(),
                        checkout: checkout_string,
                        fields: vec![pb::RepoField::Status as i32],
                        focused: true,
                        from: None,
                    })
                    .map_err(repo::message)?,
            )
            .await
            .map_err(repo::message)?
            .into_inner();
        loop {
            let snapshot = stream
                .message()
                .await
                .map_err(repo::message)?
                .ok_or("Repo stream ended")?;
            if let Some(review) = gitterm_gpui_review::repo::review(
                scope.clone(),
                0,
                checkout.clone(),
                snapshot.revision,
            )
            .await?
            {
                break Ok::<_, String>(review);
            }
        }
    })?;
    gitterm_gpui_review::run_repo(&status, &patches)
}

pub fn run(
    mode: launch::LaunchMode,
    folders: Vec<std::path::PathBuf>,
    sample: bool,
    detect_catalog: bool,
) -> Result<()> {
    let started = Instant::now();
    let live_requested = mode == launch::LaunchMode::Live;
    ensure!(
        !live_requested || (!sample && folders.is_empty()),
        "Live uses the V6 workspace catalog; --sample and --workspace are Preview inputs"
    );
    let connect = live_requested || (detect_catalog && !sample && folders.is_empty());
    let source = connect.then(live::selected_root).transpose()?;
    let health_runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("agent-health")
        .enable_all()
        .build()?;
    let health_handle = health_runtime.handle().clone();
    let preview_roots = preview::roots_from_environment(sample)?;
    gitterm_core::remote::lifecycle::set_gpui_root((!connect).then(|| preview_roots.root()));
    let health_owner = std::sync::Arc::new(local_agent::lifecycle::OwnerTransport::default());
    let duplicate = health_runtime.block_on(health_owner.admit_startup()).err();
    let platform = gpui_kit::platform::current_platform(false);
    let (restart_chain, args) = startup_retry::configure();
    let app = gpui::Application::with_platform(platform.clone()).with_restart_arguments(args);
    let lifetime = Rc::new(std::cell::RefCell::<Option<lifetime::Shutdown>>::new(None));
    let active = lifetime.clone();
    app.run(move |cx| {
        gpui_kit::init(cx);
        if let Some(pid) = duplicate {
            startup_failure::already_running(cx, pid);
            return;
        }
        cx.set_global(restart_chain);
        cx.set_global(local_agent::lifecycle::HealthHub::with_owner(
            health_handle,
            health_owner,
        ));
        cx.set_global(gitterm_gpui_chat::ImagePreparation(
            content::client::prepare_image_connection,
        ));
        let pending_preview = Rc::new(std::cell::Cell::new(false));
        let opening = pending_preview.clone();
        cx.on_window_closed(move |cx, _| {
            if cx.windows().is_empty() && !opening.get() {
                lifetime::quit(cx);
            }
        })
        .detach();
        let open_shell =
            move |live, cx: &mut App| match safe_mode::enter(sample).and_then(|recovery| {
                open_shell(
                    live,
                    folders,
                    sample,
                    started,
                    recovery,
                    |cx| {
                        platform.on_quit(lifetime::native_quit_callback(cx));
                    },
                    cx,
                )
            }) {
                Ok(shutdown) => *active.borrow_mut() = Some(shutdown),
                Err(error) => startup_failure::show(cx, &format!("{error:#}")),
            };
        let open = move |live: Option<LiveStartup>, cx: &mut App| {
            if !connect || live.is_some() {
                open_shell(live, cx);
                return;
            }
            use local_agent::lifecycle::{HealthHub, OwnerTransport};
            let (runtime, _) = cx.global::<HealthHub>().owner_transport();
            gitterm_core::remote::lifecycle::set_gpui_root(Some(preview_roots.root()));
            let owner = std::sync::Arc::new(OwnerTransport::default());
            pending_preview.set(true);
            let admit = runtime.spawn({
                let owner = owner.clone();
                async move { owner.admit_startup().await }
            });
            cx.spawn(async move |cx| {
                let result = admit.await;
                pending_preview.set(false);
                cx.update(|cx| match result {
                    Ok(Err(pid)) => startup_failure::already_running(cx, pid),
                    Ok(Ok(())) => {
                        cx.set_global(HealthHub::with_owner(runtime, owner));
                        open_shell(None, cx);
                    }
                    Err(error) => {
                        startup_failure::show(cx, &format!("Check the GitTerm instance: {error}"))
                    }
                });
            })
            .detach();
        };
        let Some(source) = source else {
            open(None, cx);
            return;
        };
        start_from_catalog(source, live_requested, open, cx);
    });
    if let Some(shutdown) = lifetime.take() {
        shutdown.finish()?;
    }
    Ok(())
}

fn start_from_catalog(
    source: std::path::PathBuf,
    live_requested: bool,
    open: impl FnOnce(Option<LiveStartup>, &mut App) + 'static,
    cx: &mut App,
) {
    // Stage 4: a build that does not name every active handoff mounts
    // nothing Live, even with the agent down.
    if let Some(refusal) = live_catalog_startup::live_agent_root()
        .and_then(|root| live_catalog_startup::floor_refusal(&root))
    {
        if live_requested {
            startup_failure::show(cx, &refusal);
        } else {
            open(None, cx);
        }
        return;
    }
    let result = live_catalog_startup::connect_window(
        cx,
        {
            let source = source.clone();
            move || {
                let prepared = prepare_catalog(&source);
                let installed = !live_requested
                    && matches!(&prepared, Ok(Err(waiting)) if waiting.unavailable())
                    && os_activation::installed_for_auto_detection();
                (prepared, installed)
            }
        },
        move |(prepared, installed), cx| match prepared {
            Ok(Ok(ready)) => open(Some(ready), cx),
            Ok(Err(waiting)) if installed => {
                if let Err(error) =
                    live_catalog_startup::show_detection_window(source, waiting, open, cx)
                {
                    startup_failure::show(cx, &format!("{error:#}"));
                }
            }
            Ok(Err(_)) if !live_requested => open(None, cx),
            Ok(Err(StartupWait::Catalog(waiting))) => {
                if let Err(error) = live_catalog_startup::show_window(source, waiting, cx) {
                    startup_failure::show(cx, &format!("{error:#}"));
                }
            }
            Ok(Err(StartupWait::Settings(stage4_live::ConnectError::UpdateApp(message)))) => {
                startup_failure::show(cx, &message)
            }
            Ok(Err(StartupWait::Settings(error))) => {
                if let Err(error) = stage4_live::show_window(source, error, cx) {
                    startup_failure::show(cx, &format!("{error:#}"));
                }
            }
            Err(error) => startup_failure::show(cx, &format!("{error:#}")),
        },
    );
    if let Err(error) = result {
        startup_failure::show(cx, &format!("Connect to workspace catalog: {error:#}"));
    }
}

fn open_shell(
    live: Option<LiveStartup>,
    folders: Vec<std::path::PathBuf>,
    sample: bool,
    started: Instant,
    (safe_mode, launch_marker): (safe_mode::SafeMode, safe_mode::LaunchMarker),
    install_native_quit: impl FnOnce(&App),
    cx: &mut App,
) -> Result<lifetime::Shutdown> {
    let mode = if live.is_some() {
        launch::LaunchMode::Live
    } else {
        launch::LaunchMode::Preview
    };
    let (settings, roots, lifetime, live_services, live_desktop, live_workspaces, workspace_notice) =
        if let Some(ready) = live {
            // The connecting window can close while background preparation runs.
            let lifetime = ready.lifetime.publish();
            let stage4 = ready.stage4;
            stage4.start();
            let flushing = stage4.clone();
            // The quit barrier: unsent presentation goes to the outbox file
            // (bounded; an error is logged and quit goes on).
            lifetime.barrier.register("stage4-presentation", move || {
                flushing.flush_outbox();
                Ok(())
            });
            cx.set_global(stage4);
            let draining = ready.desktop.clone();
            lifetime.barrier.register("desktop-store", move || {
                draining.drain().wait().map_err(anyhow::Error::msg)
            });
            (
                ready.settings,
                ready.roots,
                lifetime,
                Some(ready.services),
                Some(ready.desktop),
                Some(ready.workspaces),
                ready.notice,
            )
        } else {
            let settings = workspace_config::load_iced_settings();
            let roots = preview::roots_from_environment(sample)?;
            let lifetime = lifetime::Lifetime::acquire(&roots)?;
            (settings, roots, lifetime, None, None, None, None)
        };
    let preview = preview::PreviewContext::from_roots(roots);
    let writer = preview.writer();
    lifetime
        .barrier
        .register("preview-writer", move || writer.drain());
    let barrier = lifetime.barrier.clone();
    let shutdown = lifetime::Shutdown::new(lifetime);
    let app_shutdown = shutdown.clone();
    let config = preview.roots.layout();
    let mut store = workspace_config::WorkspaceStore::guarded(preview.writer());
    store.presentation = cx.try_global::<stage4_live::Stage4Live>().cloned();
    let workspace_recovery = live_desktop
        .as_ref()
        .map(gitterm_core::desktop_store::DesktopStore::watch_workspace_recovery);
    let local_catalog_watch = live_desktop
        .as_ref()
        .and_then(|store| Some((store.root().to_owned(), store.watch_catalog()?)));
    let (mut model, startup_workspace_warning) =
        if let (Some(desktop), Some(file)) = (&live_desktop, live_workspaces) {
            store.load()?;
            store.parked.clear();
            let catalog = workspace_config::IcedCatalog::from_document_after(
                desktop.root(),
                file,
                None,
                None,
                desktop.repo_keys().as_deref(),
            );
            let model = WorkspaceStatus::from_iced(&catalog);
            store.iced = Some(catalog);
            (model, workspace_notice)
        } else if sample {
            (WorkspaceStatus::default(), None)
        } else {
            ensure!(
                folders.is_empty(),
                "Preview workspaces come from Iced; add work in Iced GitTerm"
            );
            let model = workspace_config::load_iced_workspaces(&mut store)?;
            (model, None)
        };
    let empty_preview_start =
        mode == launch::LaunchMode::Preview && !sample && model.workspaces.is_empty();
    if empty_preview_start {
        let catalog = store.iced.as_mut().expect("loaded Iced catalog");
        if catalog.source.as_os_str().is_empty() {
            catalog.source = workspace_config::iced_config_dir()?;
        }
        *catalog = workspace_config::IcedCatalog::from_document(
            &catalog.source,
            gitterm_core::workspace_config::WorkspacesFile {
                workspaces: vec![
                    gitterm_core::workspace_config::initial_workspace_with_run_command(
                        &gitterm_core::workspace_config::initial_directory(),
                        None,
                    ),
                ],
                ..Default::default()
            },
        );
        model = WorkspaceStatus::from_iced(catalog);
    }
    let (title_workspace, title_tab) = model
        .active()
        .and_then(|active| {
            model
                .workspaces
                .iter()
                .find(|workspace| workspace.id == active)
        })
        .map(|workspace| {
            (
                workspace.name.clone(),
                Some(workspace.status.repo_name.clone()),
            )
        })
        .unwrap_or_else(|| (if sample { "Sample data" } else { "GitTerm" }.into(), None));
    let window_title = window_title(
        if mode == launch::LaunchMode::Live {
            "GitTerm V6 Development"
        } else {
            "GitTerm GPUI Preview"
        },
        &title_workspace,
        title_tab.as_deref(),
    );
    let task_host = (!sample)
        .then(|| task_host::HostConfig::production(preview.roots.clone()))
        .transpose()?;
    cx.set_global(safe_mode);
    use local_agent::lifecycle::{HealthHub, Mode as HealthMode};
    HealthHub::mount(
        match mode {
            launch::LaunchMode::Preview => HealthMode::Preview,
            launch::LaunchMode::Live if safe_mode.0 => HealthMode::Safe,
            launch::LaunchMode::Live => HealthMode::Live,
        },
        cx,
    );
    launch_marker.install(started.elapsed(), cx);
    // AppKit termination does not return from run(), so the native
    // callback must own the drains.
    install_native_quit(cx);
    if let Some(desktop) = live_desktop {
        cx.set_global(workspace_config::LiveWorkspaces(desktop));
    }
    cx.set_global(barrier);
    cx.set_global(app_shutdown);
    preview.release_on_quit(cx);
    // Before the window's workspace owner, so the host's quit callback
    // runs ahead of its chat drains.
    if let Some(config) = task_host {
        // Live chat must use the host's own production context (its MCP
        // namespace included), so keep a copy of the one the host gets.
        let chat_services = live_services.as_deref().cloned();
        let pr_services = live_services.clone();
        let started = if let Some(services) = live_services {
            task_host::TaskHostOwner::start_live(config, services, cx)
        } else {
            task_host::TaskHostOwner::start_preview(config, cx)
        };
        match started {
            Ok(owner) => {
                if pr_services.is_some() {
                    let mirror = owner.read(cx).pr_watch_link();
                    pr_live::LivePrs::install(mirror, cx);
                }
                cx.set_global(task_host::GpuiTaskHost(owner));
            }
            Err(error) => {
                lifetime::shutdown(cx);
                startup_failure::show(cx, &format!("start GPUI task host: {error:#}"));
                return Ok(shutdown);
            }
        }
        if let Some(services) = chat_services
            && let Err(error) = chat::policy::install_live(services, cx)
        {
            lifetime::shutdown(cx);
            startup_failure::show(cx, &format!("start Live chat: {error:#}"));
            return Ok(shutdown);
        }
    }
    theme::apply_settings(&settings, None, cx);
    install_app_menus(cx);
    if mode == launch::LaunchMode::Preview {
        live::install_activation(cx);
    }
    let opened = cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(layout::WINDOW_WIDTH), px(layout::WINDOW_HEIGHT)),
                cx,
            ))),
            titlebar: Some(TitlebarOptions {
                title: Some(window_title.clone().into()),
                ..Default::default()
            }),
            ..Default::default()
        },
        move |window, cx| {
            let shell = cx.new(|cx| {
                if sample {
                    let data: Rc<dyn ShellData> = Rc::new(data::SampleData);
                    let model =
                        WorkspaceStatus::sample(data.workspaces(cx).into_iter().map(|w| w.id));
                    let owner = cx.new(|cx| WorkspaceOwner::new(model, Some(store), cx));
                    Shell::with_owner_settings(data, owner, &config, false, &settings, window, cx)
                        .expect("create sample shell")
                } else {
                    content::visual::install(cx);
                    let owner = cx.new(|cx| WorkspaceOwner::new(model, Some(store), cx));
                    let data = Rc::new(data::LocalData(owner.clone()));
                    let mut shell = Shell::with_owner_settings(
                        data, owner, &config, true, &settings, window, cx,
                    )
                    .expect("create local shell");
                    if let Some(warning) = startup_workspace_warning {
                        eprintln!("[live-startup] {warning}");
                        shell
                            .owner
                            .update(cx, |owner, _| owner.error = Some(warning));
                    }
                    if let Some(notices) = workspace_recovery {
                        shell._subscriptions.push(cx.subscribe(
                            &shell.owner,
                            |_, _, _: &owner::WorkspaceRecoveryNotice, cx| cx.notify(),
                        ));
                        shell
                            .owner
                            .update(cx, |owner, cx| owner.watch_workspace_recovery(notices, cx));
                    }
                    if let Some((root, updates)) = local_catalog_watch {
                        shell._subscriptions.push(cx.subscribe(
                            &shell.owner,
                            |shell, _, _: &owner::LocalCatalogReconnected, cx| {
                                shell.refresh_repo_capability(cx);
                            },
                        ));
                        shell
                            .owner
                            .update(cx, |owner, cx| owner.watch_local_catalog(root, updates, cx));
                    }
                    if empty_preview_start && !safe_mode::active(cx) {
                        terminal_setup::start_initial_terminal(&mut shell, window, cx);
                    }
                    shell.sync_git_visibility(false, cx);
                    shell
                }
            });
            shell.update(cx, |shell, cx| {
                if !shell.focus_active_chat_composer(window, cx) {
                    shell.focus_handle(cx).focus(window, cx);
                }
            });
            let shell = dictation::mount(shell, cx);
            cx.new(|cx| Root::new(shell, window, cx))
        },
    );
    if let Err(error) = opened {
        lifetime::shutdown(cx);
        startup_failure::show(cx, &format!("open GitTerm GPUI shell window: {error:#}"));
        return Ok(shutdown);
    }
    cx.activate(true);
    Ok(shutdown)
}

fn window_title(app_name: &str, workspace: &str, active_tab: Option<&str>) -> String {
    match active_tab {
        Some(tab) => format!("{app_name} - {workspace} - {tab}"),
        None => format!("{app_name} - {workspace}"),
    }
}

impl Shell {
    fn session_tab<'a>(
        &self,
        id: SessionId,
        cx: &'a App,
    ) -> Option<&'a gitterm_core::workspace_config::WorkspaceTabConfig> {
        let state = self
            .workspaces
            .iter()
            .find(|w| w.sessions.iter().any(|s| s.id == id))?;
        self.owner.read(cx).iced_tab(state.workspace.id, id)
    }

    fn session_task(&self, id: SessionId, cx: &App) -> Option<String> {
        self.session_tab(id, cx)
            .and_then(|t| t.task_id.clone())
            .or_else(|| {
                self.workspaces
                    .iter()
                    .find_map(|w| w.panes.get(&session_pane_id(id)))
                    .and_then(|p| p.read(cx).session.as_ref()?.task_id.clone())
            })
    }

    fn task_records(&self, cx: &App) -> Vec<gitterm_core::tasks::TaskRecord> {
        let mut records = vec![];
        for w in &self.workspaces {
            for task in self.workspace_tasks(w.workspace.id, cx) {
                if !records
                    .iter()
                    .any(|t: &gitterm_core::tasks::TaskRecord| t.task_id == task.task_id)
                {
                    records.push(task.clone());
                }
            }
        }
        records
    }

    fn workspace_tasks<'a>(
        &'a self,
        workspace: WorkspaceId,
        cx: &'a App,
    ) -> Vec<&'a gitterm_core::tasks::TaskRecord> {
        // Navigation and attention use the existing host/roster snapshot; a
        // collapsed Work pane must not scan transcripts just to list tasks.
        if let Some(facts) = &self.roster_facts
            && let Some(members) = facts.workspace_tasks.get(&workspace)
        {
            return self
                .roster_tasks(facts, cx)
                .iter()
                .filter(|task| members.contains(&task.task_id))
                .collect();
        }
        self.work_sidebars
            .get(&workspace)
            .map(|sidebar| sidebar.read(cx).tasks().iter().collect())
            .unwrap_or_default()
    }

    fn remember_context(&mut self, task: Option<String>) {
        self.context_mru.retain(|id| id != &task);
        self.context_mru.insert(0, task);
    }

    fn switcher_inputs(&self, cx: &App) -> task_switcher::Inputs {
        let active = self.active_workspace(cx);
        let tasks = active
            .map(|id| self.workspace_tasks(id, cx))
            .unwrap_or_default();
        task_switcher::Inputs {
            tasks: tasks.iter().filter_map(|task| {
                let open: Vec<_> = self.workspaces.iter().flat_map(|w| &w.sessions)
                    .filter_map(|s| self.session_tab(s.id, cx))
                    .filter(|t| t.task_id.as_deref() == Some(&task.task_id))
                    .filter_map(|t| t.task_session_id.as_deref()).collect();
                let streaming = self.workspaces.iter().flat_map(|w| &w.sessions)
                    .filter(|s| self.session_task(s.id, cx).as_deref() == Some(&task.task_id))
                    .any(|s| self.workspaces.iter().find_map(|w| w.panes.get(&session_pane_id(s.id))).is_some_and(|p| {
                        matches!(&p.read(cx).content, pane::PaneContent::PreviewChat(v) if v.read(cx).is_working(cx))
                    }));
                task_switcher::TaskRow::from_task(task, task_switcher::state_copy(task, &open, streaming))
            }).collect(),
            general_session_count: self.workspaces.iter().filter(|w| Some(w.workspace.id) == active).flat_map(|w| &w.sessions)
                .filter(|s| self.session_task(s.id, cx).is_none()).count(),
            current_task_id: self.selected_task.clone(),
            context_mru: self.context_mru.clone(),
        }
    }

    fn open_task_switcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.workspaces.is_empty() || self.task_switcher.is_some() {
            return;
        }
        self.task_switcher_return_focus = window.focused(cx);
        let inputs = self.switcher_inputs(cx);
        let switcher = cx.new(|cx| task_switcher::TaskSwitcher::new(inputs.clone(), window, cx));
        self.task_switcher_subscription = Some(cx.subscribe_in(
            &switcher,
            window,
            move |shell, _, outcome: &task_switcher::Outcome, window, cx| {
                shell.task_switcher_outcome(outcome, window, cx);
            },
        ));
        switcher.update(cx, |s, cx| s.open(inputs, window, cx));
        self.task_switcher = Some(switcher);
        self.cover_sheet(true, window, cx);
        cx.notify();
    }

    fn task_switcher_outcome(
        &mut self,
        outcome: &task_switcher::Outcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.task_switcher = None;
        self.task_switcher_subscription = None;
        self.cover_sheet(false, window, cx);
        let previous_focus = self.task_switcher_return_focus.take();
        match outcome {
            task_switcher::Outcome::Activate { task_id } => self.activate_task(task_id, window, cx),
            task_switcher::Outcome::ContextBack => self.general_context(false, window, cx),
            task_switcher::Outcome::Close => previous_focus
                .unwrap_or_else(|| self.focus.clone())
                .focus(window, cx),
        }
        cx.notify();
    }

    fn switcher_command(&mut self, command: task_switcher::Command, cx: &mut Context<Self>) {
        if let Some(switcher) = &self.task_switcher {
            switcher.update(cx, |s, cx| s.command(command, cx));
        }
    }

    fn select_host_session(
        &mut self,
        workspace: WorkspaceId,
        id: SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mru = self.context_mru.clone();
        if self.active_workspace(cx) != Some(workspace) {
            self.select_workspace_id(workspace, window, cx);
        }
        self.context_mru = mru;
        self.selected_task = self.session_task(id, cx);
        if let Some(index) = self
            .strip_input(cx)
            .sessions
            .iter()
            .position(|s| s.id == id)
        {
            self.select_session(index, window, cx);
        }
    }

    fn activate_task(&mut self, task: &str, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = self
            .workspaces
            .iter()
            .find(|w| {
                w.on_bar()
                    && self
                        .workspace_tasks(w.workspace.id, cx)
                        .iter()
                        .any(|t| t.task_id == task)
            })
            .map(|w| w.workspace.id);
        if let Some(workspace) = workspace {
            self.activate_task_in(workspace, task, window, cx);
        }
    }

    fn activate_task_in(
        &mut self,
        workspace: WorkspaceId,
        task: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mru = self.context_mru.clone();
        if self.active_workspace(cx) != Some(workspace) {
            self.select_workspace_id(workspace, window, cx);
        }
        let state = self.active(cx);
        let child = self
            .task_last_session
            .get(task)
            .copied()
            .filter(|id| {
                state.sessions.iter().any(|s| s.id == *id)
                    && self.session_task(*id, cx).as_deref() == Some(task)
            })
            .or_else(|| {
                state
                    .sessions
                    .iter()
                    .rev()
                    .find(|s| self.session_task(s.id, cx).as_deref() == Some(task))
                    .map(|s| s.id)
            });
        if let Some(id) = child {
            self.select_host_session(workspace, id, window, cx);
        } else {
            self.general_context(false, window, cx);
            self.selected_task = Some(task.into());
            self.remember_context(self.selected_task.clone());
            self.show_task_rail(cx);
        }
        self.context_mru = mru;
        self.remember_context(Some(task.into()));
        self.selected_files.remove(&workspace);
        self.close_file_viewer(workspace, window, cx);
        cx.notify();
    }

    fn general_context(&mut self, overview: bool, window: &mut Window, cx: &mut Context<Self>) {
        let task = self.selected_task.clone();
        if overview && task.is_none() {
            return;
        }
        let mru = self.context_mru.clone();
        let Some(workspace) = self.active_workspace(cx) else {
            return;
        };
        let general = self
            .active(cx)
            .sessions
            .iter()
            .find(|s| self.session_task(s.id, cx).is_none())
            .map(|s| s.id);
        self.selected_task = None;
        if let Some(id) = general {
            self.select_host_session(workspace, id, window, cx);
        } else if let Some(state) = self
            .workspaces
            .iter_mut()
            .find(|w| w.workspace.id == workspace)
        {
            state.active_session = None;
        }
        // A read-only preview never creates Iced's missing General host terminal.
        if overview {
            self.selected_task = task;
            self.context_mru = mru;
            self.show_task_rail(cx);
        }
        self.remember_context(self.selected_task.clone());
        self.selected_files.remove(&workspace);
        self.close_file_viewer(workspace, window, cx);
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn attention_jump(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use gitterm_core::tasks::TaskLifecycle;
        let Some(active) = self
            .workspaces
            .iter()
            .position(|w| Some(w.workspace.id) == self.active_workspace(cx))
        else {
            return;
        };
        let tab = self.workspaces[active]
            .sessions
            .iter()
            .position(|s| Some(s.id) == self.workspaces[active].active_session)
            .unwrap_or(0);
        let tasks = self.task_records(cx);
        let needs = |task: &gitterm_core::tasks::TaskRecord| {
            task.attention.reason.is_some() || task.attention.unread
        };
        let attention = self.attention_snapshot(cx);
        let found = gitterm_core::workspace::next_attention(
            &self.visible_workspace_indices(cx),
            active,
            tab,
            |w| self.workspaces[w].sessions.len(),
            |w, t| {
                attention
                    .sessions
                    .get(&self.workspaces[w].sessions[t].id)
                    .is_some_and(|facts| facts.kind.is_some())
            },
        );
        if self.usage_open {
            self.toggle_usage(window, cx);
        }
        if let Some((w, t)) = found {
            self.select_host_session(
                self.workspaces[w].workspace.id,
                self.workspaces[w].sessions[t].id,
                window,
                cx,
            );
            return;
        }
        let mut candidates: Vec<_> = tasks
            .iter()
            .filter(|task| task.lifecycle != TaskLifecycle::Archived && needs(task))
            .filter(|task| {
                !self
                    .workspaces
                    .iter()
                    .flat_map(|w| &w.sessions)
                    .any(|s| self.session_task(s.id, cx).as_deref() == Some(&task.task_id))
            })
            .map(|t| &t.task_id)
            .collect();
        if let Some(inputs) = self
            .work_state
            .borrow()
            .inputs(self.workspaces[active].workspace.id.token())
        {
            candidates.sort_by_key(|id| {
                inputs
                    .tasks
                    .iter()
                    .position(|t| &t.task_id == *id)
                    .unwrap_or(usize::MAX)
            });
        }
        let next = self
            .selected_task
            .as_ref()
            .and_then(|id| candidates.iter().position(|t| *t == id))
            .map(|i| (i + 1) % candidates.len())
            .unwrap_or(0);
        if let Some(task) = candidates.get(next) {
            self.activate_task(task, window, cx);
        }
    }

    fn recent_repo_candidates(&self, cx: &App) -> Vec<std::path::PathBuf> {
        use gitterm_core::remote::config::WorkspaceLocationConfig;
        let saved = self
            .owner
            .read(cx)
            .iced_catalog()
            .map(|c| c.workspaces())
            .unwrap_or_default();
        let local = |w: &gitterm_core::workspace_config::WorkspaceConfig| {
            !w.is_legacy_remote()
                && !matches!(
                    w.location,
                    Some(WorkspaceLocationConfig::RemoteAgent { .. })
                )
        };
        saved
            .iter()
            .filter(|w| local(w))
            .map(|w| std::path::PathBuf::from(&w.dir))
            .chain(
                saved
                    .iter()
                    .filter(|w| local(w))
                    .flat_map(|w| &w.tabs)
                    .filter(|t| t.task_id.is_none())
                    .map(|t| std::path::PathBuf::from(t.repo_dir.as_deref().unwrap_or(&t.dir))),
            )
            .collect()
    }

    #[cfg(test)]
    fn worker_tab(
        &self,
        worker: &gitterm_core::tasks::Delegation,
        cx: &App,
    ) -> gitterm_core::delegations::WorkerTab {
        use gitterm_core::{
            delegations::WorkerTab,
            tasks::{DelegationChild, TaskLifecycle},
        };
        let DelegationChild::TaskSession {
            task_id,
            task_session_id,
            ..
        } = &worker.child
        else {
            return WorkerTab::Closed;
        };
        if let Some(host) = cx.try_global::<task_host::GpuiTaskHost>()
            && let Some(tab) = host
                .0
                .read(cx)
                .worker_tab(task_id, task_session_id.as_deref(), cx)
        {
            return tab;
        }
        if let Some(facts) = &self.roster_facts {
            return facts.worker_tab_with_tasks(
                task_id,
                task_session_id.as_deref(),
                self.roster_tasks(facts, cx),
            );
        }
        let open = self.workspaces.iter().flat_map(|w| &w.sessions).find(|s| {
            self.session_tab(s.id, cx).is_some_and(|t| {
                t.task_id.as_ref() == Some(task_id)
                    && task_session_id
                        .as_ref()
                        .is_none_or(|id| t.task_session_id.as_ref() == Some(id))
            })
        });
        let Some(open) = open else {
            return WorkerTab::Closed;
        };
        let streaming = self.workspaces.iter().find_map(|w| w.panes.get(&session_pane_id(open.id))).is_some_and(|p| {
            matches!(&p.read(cx).content, pane::PaneContent::PreviewChat(v) if v.read(cx).is_working(cx))
        });
        if streaming {
            WorkerTab::Working
        } else if self
            .task_records(cx)
            .iter()
            .any(|t| &t.task_id == task_id && t.lifecycle == TaskLifecycle::WaitingForInput)
        {
            WorkerTab::AwaitingInput
        } else {
            WorkerTab::Idle
        }
    }

    /// The live store is reconciled at startup and updated at each process edge.
    /// Async disk facts can still describe the process from the previous launch.
    fn roster_tasks<'a>(
        &'a self,
        facts: &'a data::RosterFacts,
        cx: &'a App,
    ) -> &'a [gitterm_core::tasks::TaskRecord] {
        crate::task_panel::host(cx)
            .and_then(|host| host.store().as_ref())
            .map_or(facts.tasks.as_slice(), |store| store.tasks())
    }

    #[cfg(test)]
    fn roster_inputs_for_view(
        &self,
        view: &Entity<chat::ChatPane>,
        cx: &App,
    ) -> chat::RosterInputs {
        let Some(facts) = &self.roster_facts else {
            // Imported chats wait for the authoritative store; sample hosts
            // have no durable workers.
            return chat::RosterInputs::default();
        };
        let chats: Vec<_> = self
            .workspaces
            .iter()
            .filter(|w| {
                self.owner
                    .read(cx)
                    .iced_workspace(w.workspace.id)
                    .is_some_and(|saved| {
                        !saved.is_legacy_remote()
                            && !matches!(saved.location,
                    Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent { .. }))
                    })
            })
            .flat_map(|w| w.panes.iter().map(move |(key, pane)| (w, key, pane)))
            .filter_map(|(workspace, key, pane)| match &pane.read(cx).content {
                pane::PaneContent::PreviewChat(view) => {
                    let tab = workspace
                        .sessions
                        .iter()
                        .find(|session| session_pane_id(session.id) == *key)
                        .and_then(|session| self.session_tab(session.id, cx));
                    Some((view, tab))
                }
                _ => None,
            })
            .collect();
        let workers: Vec<_> = facts
            .workers
            .iter()
            .filter(|worker| {
                // An original Iced chat still owns its results even when its
                // history pane has not been mounted in the preview.
                if facts.tabs.iter().any(|tab| {
                    tab.tab_kind.as_deref() == Some("agent")
                        && tab.session_uid.as_deref() == Some(worker.parent.session_uid.as_str())
                }) {
                    return chats
                        .iter()
                        .find(|(v, _)| v.entity_id() == view.entity_id())
                        .is_some_and(|(v, tab)| {
                            // Newly opened panes keep their runtime ID after saving;
                            // it need not equal the restored tab's catalog ID.
                            v.read(cx).target().session_uid == worker.parent.session_uid
                                || tab.is_some_and(|tab| {
                                    tab.session_uid.as_deref()
                                        == Some(worker.parent.session_uid.as_str())
                                })
                        });
                }
                roster_chat_owner(
                    worker,
                    chats.iter().map(|(v, _)| v.entity_id()),
                    |id, identity| {
                        chats
                            .iter()
                            .find(|(v, _)| v.entity_id() == id)
                            .is_some_and(|(v, tab)| {
                                tab.is_some_and(|tab| tab.session_uid.as_deref() == Some(identity))
                                    || v.read(cx).matches_chat(identity)
                            })
                    },
                ) == Some(view.entity_id())
            })
            .cloned()
            .collect();
        chat::RosterInputs::new(self.roster_tasks(facts, cx), &workers, |worker| {
            self.worker_tab(worker, cx)
        })
    }

    fn roster_for_view(&self, inputs: &chat::RosterInputs) -> chat::RosterProjection {
        #[cfg(test)]
        roster_sync_tests::PROJECTIONS.set(roster_sync_tests::PROJECTIONS.get() + 1);
        let mut projection = chat::RosterProjection::new(
            &inputs.tasks,
            &inputs.workers,
            &inputs.archive_candidates,
            &inputs.queued_limit_labels,
            |worker| inputs.tabs[&worker.delegation_id],
        );
        projection.ready = inputs.ready;
        projection
    }

    fn changed_roster_inputs(
        &self,
        cx: &App,
    ) -> Vec<(Entity<chat::ChatPane>, Option<chat::RosterInputs>)> {
        use gitterm_core::{
            delegations::WorkerTab,
            tasks::{DelegationChild, TaskLifecycle},
        };
        use std::collections::HashSet;

        let owner = self.owner.read(cx);
        let mut views = Vec::new();
        let mut view_indexes = HashMap::new();
        let mut first_owner = HashMap::new();
        let mut agent_owners: HashMap<&str, Vec<usize>> = HashMap::new();
        let mut seen = HashSet::new();
        for workspace in &self.workspaces {
            let id = workspace.workspace.id;
            let local = owner.iced_workspace(id).is_some_and(|saved| {
                !saved.is_legacy_remote()
                    && !matches!(
                        saved.location,
                        Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent { .. })
                    )
            });
            let tabs: HashMap<_, _> = workspace
                .sessions
                .iter()
                .filter_map(|session| {
                    Some((session_pane_id(session.id), owner.iced_tab(id, session.id)?))
                })
                .collect();
            for (key, pane) in &workspace.panes {
                let pane::PaneContent::PreviewChat(view) = &pane.read(cx).content else {
                    continue;
                };
                let index = *view_indexes.entry(view.entity_id()).or_insert_with(|| {
                    let index = views.len();
                    views.push(view.clone());
                    index
                });
                if !local || !seen.insert(view.entity_id()) {
                    continue;
                }
                let (runtime_uid, saved_uid, conversation) = view.read(cx).roster_identity();
                let tab_uid = tabs.get(key).and_then(|tab| tab.session_uid.as_deref());
                for identity in [tab_uid, Some(saved_uid), conversation]
                    .into_iter()
                    .flatten()
                {
                    first_owner.entry(identity).or_insert(index);
                }
                agent_owners.entry(runtime_uid).or_default().push(index);
                if let Some(uid) = tab_uid.filter(|uid| *uid != runtime_uid) {
                    agent_owners.entry(uid).or_default().push(index);
                }
            }
        }

        let Some(facts) = &self.roster_facts else {
            return views
                .into_iter()
                .map(|view| {
                    let inputs = chat::RosterInputs::default();
                    let changed = self.roster_inputs_seen.get(&view.entity_id()) != Some(&inputs);
                    (view, changed.then_some(inputs))
                })
                .collect();
        };

        let mut agent_tabs = HashSet::new();
        let mut saved_worker_tabs = HashSet::new();
        for tab in &facts.tabs {
            if tab.tab_kind.as_deref() == Some("agent")
                && let Some(uid) = tab.session_uid.as_deref()
            {
                agent_tabs.insert(uid);
            }
            if let Some(task) = tab.task_id.as_deref() {
                saved_worker_tabs.insert((task, None));
                saved_worker_tabs.insert((task, tab.task_session_id.as_deref()));
            }
        }
        let tasks = self.roster_tasks(facts, cx);
        let mut task_rows: HashMap<&str, Vec<_>> = HashMap::new();
        let mut waiting = HashSet::new();
        for (index, task) in tasks.iter().enumerate() {
            task_rows
                .entry(&task.task_id)
                .or_default()
                .push((index, task));
            if task.lifecycle == TaskLifecycle::WaitingForInput {
                waiting.insert(task.task_id.as_str());
            }
        }
        let host = cx
            .try_global::<task_host::GpuiTaskHost>()
            .map(|host| host.0.read(cx));
        let mirror = host.and_then(|host| host.mirror_worker_rows());
        let limit_labels = host.and_then(|host| host.queued_limit_labels());
        let delegation_limit_labels = host.and_then(|host| host.queued_delegation_limit_labels());
        let mut mirror_tabs = HashMap::new();
        for row in mirror.into_iter().flatten() {
            let state = if row.needs_input {
                WorkerTab::AwaitingInput
            } else if row.live {
                WorkerTab::Working
            } else {
                // The mirror also includes historical sessions with no tab.
                continue;
            };
            mirror_tabs
                .entry((row.task_id.as_str(), None))
                .or_insert(state);
            mirror_tabs
                .entry((row.task_id.as_str(), Some(row.task_session_id.as_str())))
                .or_insert(state);
        }

        let archive_supported = host.is_some_and(|host| host.is_live());
        let mut archive_blocked = HashSet::new();
        let mut assigned = vec![Vec::new(); views.len()];
        for worker in &facts.workers {
            if archive_supported
                && worker.blocks_stopped_archive()
                && let Some(id) = worker.child.task_id()
            {
                archive_blocked.insert(id);
            }
            #[cfg(test)]
            roster_sync_tests::WORKERS_VISITED.set(roster_sync_tests::WORKERS_VISITED.get() + 1);
            let uid = worker.parent.session_uid.as_str();
            let owners = if agent_tabs.contains(uid) {
                // A saved parent can own results in multiple local panes, or
                // be unmounted. In either case it preempts the fallback.
                agent_owners.get(uid).map_or(&[][..], Vec::as_slice)
            } else {
                first_owner
                    .get(uid)
                    .or_else(|| first_owner.get(worker.parent.chat_session_id.as_deref()?))
                    .map_or(&[][..], std::slice::from_ref)
            };
            for &index in owners {
                assigned[index].push(worker);
            }
        }
        views
            .into_iter()
            .zip(assigned)
            .map(|(view, workers)| {
                let mut task_ids = HashSet::new();
                let mut tabs = HashMap::new();
                let mut queued_limit_labels = HashMap::new();
                for worker in &workers {
                    let tab = if let DelegationChild::TaskSession {
                        task_id,
                        task_session_id,
                        ..
                    } = &worker.child
                    {
                        let key = (task_id.as_str(), task_session_id.as_deref());
                        task_ids.insert(key.0);
                        if let Some(label) = limit_labels.and_then(|labels| labels.get(key.0)) {
                            queued_limit_labels
                                .insert(worker.delegation_id.as_str(), label.as_str());
                        }
                        if let Some(&tab) = mirror_tabs.get(&key) {
                            tab
                        } else if !saved_worker_tabs.contains(&key) {
                            WorkerTab::Closed
                        } else if waiting.contains(key.0) {
                            WorkerTab::AwaitingInput
                        } else {
                            WorkerTab::Idle
                        }
                    } else {
                        if let Some(label) = delegation_limit_labels
                            .and_then(|labels| labels.get(&worker.delegation_id))
                        {
                            queued_limit_labels
                                .insert(worker.delegation_id.as_str(), label.as_str());
                        }
                        WorkerTab::Closed
                    };
                    tabs.insert(worker.delegation_id.as_str(), tab);
                }
                let mut tasks: Vec<_> = task_ids
                    .into_iter()
                    .filter_map(|id| task_rows.get(id))
                    .flatten()
                    .copied()
                    .collect();
                tasks.sort_unstable_by_key(|(index, _)| *index);
                let archive_candidates = if archive_supported && !view.read(cx).is_remote() {
                    tasks
                        .iter()
                        .map(|(_, task)| *task)
                        .filter(|task| {
                            task.is_local_worker_archive_target()
                                && !saved_worker_tabs.contains(&(task.task_id.as_str(), None))
                                && task.can_archive_stopped(
                                    archive_blocked.contains(task.task_id.as_str()),
                                )
                        })
                        .map(|task| task.task_id.as_str())
                        .collect()
                } else {
                    HashSet::new()
                };
                let inputs = chat::RosterInputs::changed(
                    self.roster_inputs_seen.get(&view.entity_id()),
                    &workers,
                    &tasks,
                    tabs,
                    archive_candidates,
                    queued_limit_labels,
                );
                (view, inputs)
            })
            .collect()
    }

    fn sync_rosters(&mut self, cx: &mut Context<Self>) {
        #[cfg(test)]
        roster_sync_tests::SYNCS.set(roster_sync_tests::SYNCS.get() + 1);
        let changes = self.changed_roster_inputs(cx);
        let mounted: std::collections::HashSet<_> =
            changes.iter().map(|(view, _)| view.entity_id()).collect();
        self.roster_inputs_seen.retain(|id, _| mounted.contains(id));
        self.roster_projections_seen
            .retain(|id, _| mounted.contains(id));
        for (view, inputs) in changes {
            let Some(inputs) = inputs else {
                continue;
            };
            let id = view.entity_id();
            let rows = self.roster_for_view(&inputs);
            self.roster_inputs_seen.insert(id, inputs);
            if self.roster_projections_seen.get(&id) != Some(&rows) {
                self.roster_projections_seen.insert(id, rows.clone());
                view.update(cx, |view, cx| view.set_roster(rows, cx));
            }
        }
    }

    fn roster_topology(&self, cx: &App) -> HashMap<String, RosterPane> {
        let owner = self.owner.read(cx);
        self.workspaces
            .iter()
            .flat_map(|w| {
                let workspace = owner.iced_workspace(w.workspace.id);
                let local = workspace.is_some_and(|saved| {
                    !saved.is_legacy_remote()
                        && !matches!(saved.location,
                    Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent { .. }))
                });
                w.panes.iter().map(move |(key, pane)| {
                    let pane = pane.read(cx);
                    let tab = pane
                        .runtime_session
                        .and_then(|id| owner.iced_tab(w.workspace.id, id));
                    let target = pane.session_target_ref(cx);
                    (
                        key.clone(),
                        RosterPane {
                            workspace: w.workspace.id,
                            directory: workspace.map(|w| w.dir.clone()),
                            local,
                            chat: match &pane.content {
                                pane::PaneContent::PreviewChat(view) => Some(view.entity_id()),
                                _ => None,
                            },
                            session_uid: tab
                                .and_then(|t| t.session_uid.clone())
                                .or_else(|| target.map(|t| t.session_uid.clone())),
                            task_id: tab
                                .and_then(|t| t.task_id.clone())
                                .or_else(|| target.and_then(|t| t.task_id.clone())),
                            task_session_id: tab
                                .and_then(|t| t.task_session_id.clone())
                                .or_else(|| target.and_then(|t| t.task_session_id.clone())),
                        },
                    )
                })
            })
            .collect()
    }

    /// The Work sidebar is a cached view: a chat starting or finishing a turn
    /// changes its "N running" line without notifying it, so tell it here.
    fn sync_work_running(&mut self, cx: &mut Context<Self>) {
        let running = self.owner.read(cx).running_work_chats(cx);
        if running == self.work_running_seen {
            return;
        }
        self.work_running_seen = running;
        for sidebar in self.work_sidebars.values() {
            sidebar.update(cx, |_, cx| cx.notify());
        }
    }

    fn ensure_rosters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for (id, sidebar) in &self.work_sidebars {
            if !self.roster_observers.contains_key(id) {
                let mut seen = sidebar.read(cx).shell_inputs();
                let observer = cx.observe(sidebar, move |shell, sidebar, cx| {
                    let next = sidebar.read(cx).shell_inputs();
                    if seen == next {
                        return;
                    }
                    seen = next;
                    if let Some(switcher) = &shell.task_switcher {
                        let inputs = shell.switcher_inputs(cx);
                        switcher.update(cx, |s, cx| s.set_inputs(inputs, cx));
                    }
                    cx.notify();
                });
                let roots = cx.subscribe(
                    sidebar,
                    |shell, _, _: &work_sidebar::SavedRootsChanged, cx| {
                        if shell.owner_saved_facts(cx) && !safe_mode::active(cx) {
                            shell.refresh_saved_facts(cx);
                        }
                    },
                );
                self.roster_observers.insert(*id, (observer, roots));
            }
        }
        for w in &self.workspaces {
            for pane in w.panes.values() {
                let pane::PaneContent::PreviewChat(view) = &pane.read(cx).content else {
                    continue;
                };
                if self.roster_subscriptions.contains_key(&view.entity_id()) {
                    continue;
                }
                let view = view.clone();
                let subscription = cx.subscribe_in(
                    &view,
                    window,
                    |shell,
                     view,
                     outcome: &gitterm_gpui_chat::model::roster::RosterOutcome,
                     window,
                     cx| {
                        match chat::navigation(outcome) {
                            Some(chat::Navigation::Worker(id)) => {
                                if let Some(message) = shell.open_worker_tab(id, window, cx) {
                                    view.update(cx, |pane, cx| pane.show_notice(message, cx));
                                }
                            }
                            Some(chat::Navigation::File(path, review, line)) => {
                                shell.open_chat_file(view, path, (review, line), window, cx)
                            }
                            None => {}
                        }
                    },
                );
                let mut seen = view.read(cx).roster_activity(cx);
                let activity = cx.observe(&view, move |shell, view, cx| {
                    let next = view.read(cx).roster_activity(cx);
                    if next != seen {
                        seen = next;
                        shell.sync_rosters(cx);
                        shell.sync_work_running(cx);
                    }
                });
                self.roster_subscriptions
                    .insert(view.entity_id(), (subscription, activity));
            }
        }
        let topology = self.roster_topology(cx);
        if topology != self.roster_topology_seen {
            self.roster_topology_seen = topology;
            self.sync_rosters(cx);
            self.sync_notification_panes(cx);
        }
    }

    #[cfg(test)]
    fn open_roster(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.open_worker_tab(id, window, cx);
    }

    fn open_worker_tab(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        let worker = self
            .roster_facts
            .iter()
            .flat_map(|facts| facts.workers.iter())
            .find(|w| w.delegation_id == id.trim_start_matches("dlg:"))
            .cloned();
        let Some(worker) = worker else {
            return Some(format!("delegation {id} has no worker tab"));
        };
        let target = chat::worker_tab_target(&worker, |session| {
            self.workspaces
                .iter()
                .filter(|workspace| workspace.on_bar())
                .find_map(|workspace| {
                    workspace
                        .sessions
                        .iter()
                        .find(|tab| {
                            self.session_tab(tab.id, cx)
                                .is_some_and(|tab| tab.task_session_id.as_deref() == Some(session))
                        })
                        .map(|tab| (workspace.workspace.id, tab.id))
                })
        });
        match target {
            Ok((workspace, session)) => self.select_host_session(workspace, session, window, cx),
            Err(message) => {
                if let gitterm_core::tasks::DelegationChild::TaskSession {
                    task_session_id: Some(session),
                    ..
                } = &worker.child
                {
                    match self.attach_worker_session(session, window, cx) {
                        Ok(true) => return None,
                        Ok(false) => {}
                        Err(error) => return Some(error),
                    }
                }
                return Some(message);
            }
        }
        None
    }
}

// Prefer the original tab, then a resumed chat, as Iced's parent_tab_id does.
#[cfg(test)]
fn roster_chat_owner<Id: Copy>(
    worker: &gitterm_core::tasks::Delegation,
    chats: impl Iterator<Item = Id> + Clone,
    matches: impl Fn(Id, &str) -> bool,
) -> Option<Id> {
    chats
        .clone()
        .find(|id| matches(*id, &worker.parent.session_uid))
        .or_else(|| {
            let chat = worker.parent.chat_session_id.as_deref()?;
            chats.into_iter().find(|id| matches(*id, chat))
        })
}

#[cfg(test)]
fn roster_entries(
    tasks: &[gitterm_core::tasks::TaskRecord],
    workers: &[gitterm_core::tasks::Delegation],
    tab: impl Fn(&gitterm_core::tasks::Delegation) -> gitterm_core::delegations::WorkerTab,
) -> Vec<gitterm_gpui_chat::model::roster::RosterEntry> {
    project_roster(tasks, workers, tab, &HashMap::new(), |_| {})
}

fn project_roster(
    tasks: &[gitterm_core::tasks::TaskRecord],
    workers: &[gitterm_core::tasks::Delegation],
    tab: impl Fn(&gitterm_core::tasks::Delegation) -> gitterm_core::delegations::WorkerTab,
    queued_limit_labels: &HashMap<String, String>,
    mut stopped_task: impl FnMut(&str),
) -> Vec<gitterm_gpui_chat::model::roster::RosterEntry> {
    use gitterm_core::delegations::WorkerTab;
    use gitterm_core::tasks::{
        DelegationChild, DelegationKind, DelegationStatus, HarnessKind, TaskLifecycle,
    };
    use gitterm_gpui_chat::model::roster::{RosterEntry, WorkerState};
    let stamp = |s: &str| {
        gitterm_core::work::summary::parse_stamp(s)
            .and_then(|s| s.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
    };
    let tasks: HashMap<_, _> = tasks
        .iter()
        .map(|task| (task.task_id.as_str(), task))
        .collect();
    let mut workers: Vec<_> = workers.iter().collect();
    workers.sort_by_key(|worker| std::cmp::Reverse(stamp(&worker.created_at)));
    let mut newer_task_ids = std::collections::HashSet::new();
    let mut rows: Vec<_> = workers
        .into_iter()
        .filter_map(|worker| {
            let task_id = match &worker.child {
                DelegationChild::TaskSession { task_id, .. } => Some(task_id),
                _ => None,
            };
            let has_newer_worker =
                task_id.is_some_and(|task_id| !newer_task_ids.insert(task_id.as_str()));
            // A dismissed worker still replaces the older ones on its task.
            if worker.dismissed_at.is_some() {
                return None;
            }
            let (name, model, task) = match &worker.child {
                DelegationChild::TaskSession {
                    task_id,
                    preset_name,
                    model,
                    ..
                } => (
                    format!("Worker · {}", preset_name.as_deref().unwrap_or("agent")),
                    model.clone().unwrap_or_else(|| "default model".into()),
                    tasks.get(task_id.as_str()).copied(),
                ),
                DelegationChild::CodexReview { model, .. } => (
                    "Codex review".into(),
                    model.clone().unwrap_or_else(|| "default model".into()),
                    None,
                ),
                DelegationChild::CodexConsult { model, .. } => (
                    "Codex consult".into(),
                    model.clone().unwrap_or_else(|| "default model".into()),
                    None,
                ),
                DelegationChild::ClaudeSubagent { .. } => (
                    match worker.kind {
                        DelegationKind::Review => "Review",
                        DelegationKind::Consult => "Consult",
                        DelegationKind::Implement => "Worker",
                    }
                    .into(),
                    String::new(),
                    None,
                ),
            };
            if worker.status != DelegationStatus::Completed
                && task.is_some_and(|task| task.lifecycle == TaskLifecycle::Archived)
            {
                return None;
            }
            let recovery_held = worker.worker_recovery_required
                || task.is_some_and(|task| !task.worker_recovery_fences.is_empty());
            let worker_tab = if task_id.is_some() {
                tab(worker)
            } else {
                WorkerTab::Closed
            };
            let mut live = false;
            let state = if task_id.is_some() {
                match gitterm_core::delegations::worker_session_state(
                    &worker.status,
                    task.map(|t| t.lifecycle),
                    worker_tab,
                ) {
                    "queued" | "starting" => {
                        live = true;
                        WorkerState::Queued
                    }
                    "running" => {
                        live = true;
                        WorkerState::Running
                    }
                    "waiting" => {
                        live = true;
                        WorkerState::Waiting
                    }
                    "blocked" => WorkerState::Blocked,
                    "done" => WorkerState::Done,
                    _ => WorkerState::Failed,
                }
            } else {
                match worker.status {
                    DelegationStatus::Requested => {
                        live = true;
                        WorkerState::Queued
                    }
                    DelegationStatus::Running => {
                        live = true;
                        WorkerState::Running
                    }
                    DelegationStatus::Completed => WorkerState::Done,
                    DelegationStatus::Blocked => WorkerState::Blocked,
                    _ => WorkerState::Failed,
                }
            };
            // A finished row keeps its place unless it was explicitly superseded.
            let replaced =
                worker.superseded_by.is_some() || has_newer_worker && state != WorkerState::Done;
            if replaced && !state.is_live() {
                return None;
            }
            if !has_newer_worker
                && !recovery_held
                && state != WorkerState::Done
                && worker_tab == WorkerTab::Closed
                && let Some(id) = task_id
            {
                stopped_task(id);
            }
            // Kept after the worker ends, so its duration leaves out the queue.
            let session_started = match &worker.child {
                DelegationChild::TaskSession {
                    task_session_id: Some(id),
                    ..
                } if state != WorkerState::Queued => task
                    .and_then(|task| {
                        task.sessions
                            .iter()
                            .rev()
                            .find(|s| s.task_session_id == *id)
                    })
                    .and_then(|session| stamp(&session.created_at)),
                _ => None,
            };
            let queued_limit_label = (state == WorkerState::Queued)
                .then(|| queued_limit_labels.get(&worker.delegation_id))
                .flatten()
                .filter(|_| match &worker.child {
                    DelegationChild::TaskSession { preset_name: Some(preset), .. } => task
                        .filter(|task| !has_newer_worker && task.lifecycle == TaskLifecycle::Queued)
                        .and_then(|task| task.harness.as_ref())
                        .is_some_and(|harness| {
                            matches!(&harness.kind, HarnessKind::TerminalPreset { preset_name } if preset_name == preset)
                        }),
                    DelegationChild::TaskSession { preset_name: None, .. } => false,
                    _ => true,
                })
                .cloned();
            Some(RosterEntry {
                queued_limit_label,
                id: format!("dlg:{}", worker.delegation_id),
                name,
                model,
                checkout: roster_checkout(worker, task),
                activity: task
                    .and_then(|t| t.handoff.as_ref())
                    .or_else(|| worker.result.as_ref().and_then(|r| r.handoff.as_ref()))
                    .map(|h| {
                        h.summary
                            .trim()
                            .lines()
                            .next()
                            .unwrap_or_default()
                            .chars()
                            .take(200)
                            .collect()
                    })
                    .unwrap_or_default(),
                state,
                started_at_ms: session_started.or_else(|| {
                    stamp(
                        if !matches!(worker.child, DelegationChild::TaskSession { .. })
                            && worker.status == DelegationStatus::Running
                        {
                            &worker.updated_at
                        } else {
                            &worker.created_at
                        },
                    )
                }),
                ended_at_ms: (!live).then(|| stamp(&worker.updated_at)).flatten(),
                duration_ms: None,
                tokens: None,
                recovery_held,
                sequence: 0,
            })
        })
        .collect();
    // Input is newest first (including equal timestamps), matching card replay.
    rows.sort_by_key(|row| std::cmp::Reverse(row.ended_at_ms.is_none()));
    let mut finished = 0;
    rows.retain(|row| {
        if row.ended_at_ms.is_some() && row.state != WorkerState::Blocked && !row.recovery_held {
            finished += 1;
            finished <= 10
        } else {
            true
        }
    });
    rows
}

fn roster_checkout(
    worker: &gitterm_core::tasks::Delegation,
    task: Option<&gitterm_core::tasks::TaskRecord>,
) -> String {
    task.and_then(|task| task.worktree.path.as_ref())
        .or(worker.options.checkout.as_ref())
        .or(Some(&worker.parent.cwd))
        .map(|path| path.display().to_string())
        .unwrap_or_default()
}

/// What a new terminal pane starts with besides a fresh shell.
enum PaneStart {
    /// Restoring an inventory entry must not append it to V6 again.
    RestoreBottom {
        session_uid: String,
        extra: serde_json::Map<String, serde_json::Value>,
        reattach: bool,
    },
    Launch(gitterm_terminal::TerminalLaunch),
    Run(gitterm_terminal::TerminalLaunch),
    /// A running terminal another owner started (a task session).
    Adopt {
        focus: bool,
        view: Entity<gitterm_terminal::TerminalView>,
        target: gitterm_core::session::Target,
        /// What the terminal runs, kept on its layout entry as Iced keeps it
        /// on the tab.
        startup_command: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use gpui_component::dock::{InsertTarget, PaneRef};

    #[gpui::test]
    fn late_dock_event_for_removed_workspace_is_skipped(cx: &mut TestAppContext) {
        let _cleanup = crate::test_app::Cleanup::new(cx);
        cx.update(gpui_component::init);
        let root = tempfile::tempdir().unwrap();
        let (shell, cx) = cx.add_window_view(|window, cx| {
            Shell::new(Rc::new(data::SampleData), root.path(), window, cx).unwrap()
        });
        cx.run_until_parked();
        let (dock, path) = shell.update(cx, |shell, _| {
            let removed = shell.workspaces.pop().unwrap();
            (removed.dock, removed.store.path)
        });
        let before = std::fs::read(&path).ok();
        dock.update(cx, |_, cx| cx.emit(DockEvent::LayoutChanged));
        cx.run_until_parked();
        assert_eq!(std::fs::read(&path).ok(), before);
    }

    #[gpui::test]
    fn shell_open_with_active_chat_focuses_composer(cx: &mut TestAppContext) {
        let _cleanup = crate::test_app::Cleanup::new(cx);
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = cx.add_window_view(|window, cx| {
            Shell::new(Rc::new(data::SampleData), dir.path(), window, cx).unwrap()
        });
        cx.update(|window, cx| {
            let pane = shell
                .read(cx)
                .active_chat_pane(cx)
                .expect("sample active chat");
            let view = chat(&pane, cx);
            assert!(view.read(cx).composer_focus_handle(cx).is_focused(window));
        });
    }

    #[test]
    fn test_teardown_releases_window_terminals_before_the_next_test() {
        // Exercise the borrowed VisualTestContext path repeatedly in one
        // process; without Cleanup each window retains its live PTY.
        let mut cx = TestAppContext::single();
        cx.background_executor.allow_parking();
        for _ in 0..8 {
            let cleanup = crate::test_app::Cleanup::new(&cx);
            let (view, _) = cx.add_window_view(|_, cx| {
                gitterm_terminal::TerminalView::new(
                    gitterm_terminal::Backend::new(gitterm_terminal::BackendSettings {
                        program: "/bin/sh".into(),
                        args: vec!["-c".into(), "read fixture".into()],
                        ..Default::default()
                    })
                    .unwrap(),
                    Default::default(),
                    cx,
                )
            });
            let weak = view.downgrade();
            drop(view);
            drop(cleanup);
            assert!(
                weak.upgrade().is_none(),
                "test window retained its terminal"
            );
        }
    }

    #[test]
    fn roster_entries_project_delegation_and_task_checkouts() {
        let delegation: gitterm_core::tasks::Delegation = serde_json::from_value(serde_json::json!({
            "delegation_id": "checkout-option",
            "kind": "implement",
            "parent": {"session_uid":"parent", "workspace":"repo", "cwd":"/repo/session-checkout"},
            "child": {"runner":"codex_consult", "model":"gpt-6"},
            "brief":"fixture",
            "status": {"state":"running"},
            "created_at":"2026-01-01T00:00:00Z",
            "updated_at":"2026-01-01T00:00:00Z",
            "options": {"checkout":"/repo/delegation-checkout"}
        }))
        .unwrap();
        assert_eq!(
            roster_checkout(&delegation, None),
            "/repo/delegation-checkout"
        );

        let task: gitterm_core::tasks::TaskRecord = serde_json::from_value(serde_json::json!({
            "schema_version":1,
            "task_id":"task-1", "title":"fixture", "objective":"fixture",
            "created_at":"2026-01-01T00:00:00Z", "updated_at":"2026-01-01T00:00:00Z",
            "workspace":{"name":"repo","location":{"kind":"local","directory":"/repo"}},
            "repository":{"common_dir":"/repo/.git","remote_url":null},
            "base":{"reference":"main","commit":"abc"}, "branch":"worker",
            "worktree":{"state":"ready","path":"/repo/task-worktree"},
            "executor":{"kind":"local"}, "stopping_boundary":"implement_until_tests_pass",
            "lifecycle":"running", "attention":{}, "changes":{}, "verification":{"state":"unknown"}, "delivery":{}
        }))
        .unwrap();
        let mut task_delegation = delegation.clone();
        task_delegation.delegation_id = "task-worktree".into();
        task_delegation.child = gitterm_core::tasks::DelegationChild::TaskSession {
            task_id: "task-1".into(),
            task_session_id: None,
            conversation: None,
            preset_name: Some("Codex".into()),
            model: Some("gpt-6".into()),
            role: None,
        };
        task_delegation.options.checkout = None;
        let rows = roster_entries(&[task], &[delegation, task_delegation], |_| {
            gitterm_core::delegations::WorkerTab::Closed
        });
        assert_eq!(rows[0].checkout, "/repo/delegation-checkout");
        assert_eq!(rows[1].checkout, "/repo/task-worktree");
    }

    #[test]
    fn roster_entries_drop_replaced_stopped_workers_and_keep_live_workers() {
        use gitterm_core::tasks::{Delegation, TaskRecord};
        let worker = |id: &str,
                      task_id: &str,
                      state: &str,
                      created_at: &str,
                      superseded_by: Option<&str>| {
            let mut worker: Delegation = serde_json::from_value(serde_json::json!({
                "delegation_id": id,
                "kind": "implement",
                "parent": {"session_uid":"parent", "workspace":"repo", "cwd":"/repo"},
                "child": {"runner":"task_session", "task_id":task_id,
                    "task_session_id":"session", "preset_name":"Codex", "model":"gpt-6"},
                "brief":"fixture",
                "status":{"state":state},
                "created_at":created_at,
                "updated_at":created_at
            }))
            .unwrap();
            worker.superseded_by = superseded_by.map(str::to_owned);
            worker
        };
        let task = |task_id: &str| -> TaskRecord {
            serde_json::from_value(serde_json::json!({
                "schema_version":1,
                "task_id":task_id, "title":"fixture", "objective":"fixture",
                "created_at":"2099-01-01T00:00:00Z", "updated_at":"2099-01-01T00:00:00Z",
                "workspace":{"name":"repo","location":{"kind":"local","directory":"/repo"}},
                "repository":{"common_dir":"/repo/.git","remote_url":null},
                "base":{"reference":"main","commit":"abc"}, "branch":"worker",
                "worktree":{"state":"ready","path":"/repo/task"},
                "executor":{"kind":"local"}, "stopping_boundary":"implement_until_tests_pass",
                "lifecycle":"running", "attention":{}, "changes":{}, "verification":{"state":"unknown"}, "delivery":{}
            })).unwrap()
        };
        let tasks = [
            task("same-task"),
            task("superseded-task"),
            task("live-task"),
        ];
        let workers = [
            worker("old", "same-task", "blocked", "2099-01-01T00:00:00Z", None),
            worker(
                "old-done",
                "same-task",
                "completed",
                "2098-12-31T00:00:00Z",
                None,
            ),
            worker("new", "same-task", "running", "2099-01-02T00:00:00Z", None),
            worker(
                "superseded",
                "superseded-task",
                "completed",
                "2099-01-01T00:00:00Z",
                Some("replacement"),
            ),
            worker(
                "live-superseded",
                "live-task",
                "running",
                "2099-01-01T00:00:00Z",
                Some("replacement"),
            ),
        ];
        let rows = roster_entries(&tasks, &workers, |_| {
            gitterm_core::delegations::WorkerTab::Working
        });
        assert_eq!(
            rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
            ["dlg:new", "dlg:live-superseded", "dlg:old-done"]
        );
        assert_eq!(
            rows[1].state,
            gitterm_gpui_chat::model::roster::WorkerState::Running
        );

        // Dismissing the newest stopped worker must not bring back an older one.
        let mut dismissed = worker("b", "same-task", "blocked", "2099-01-02T00:00:00Z", None);
        dismissed.dismissed_at = Some("2099-01-02T01:00:00Z".into());
        let older = worker("a", "same-task", "blocked", "2099-01-01T00:00:00Z", None);
        assert!(
            roster_entries(&tasks, &[older, dismissed], |_| {
                gitterm_core::delegations::WorkerTab::Closed
            })
            .is_empty()
        );
    }

    fn roster_fixture(source: &Path) -> gitterm_core::tasks::TaskStoreDocument {
        use gitterm_core::tasks::*;
        let mut task = tasks::fixture_task("worker-task", "Fixture", "task/worker");
        task.worktree.path = Some("/other-repo/worktrees/real-worker-tree".into());
        task.worktree.state = TaskWorktreeState::Ready;
        let workers = (0..16).map(|i| {
            serde_json::from_value(serde_json::json!({
                "delegation_id": format!("worker-{i}"), "kind":"implement",
                "parent":{"session_uid":"original", "chat_session_id":"conversation", "workspace":"home", "cwd":"/parent-cwd"},
                "child":{"runner":"task_session", "task_id":"worker-task", "task_session_id":"child", "preset_name":"Codex", "model":"gpt-6-luna"},
                "brief":"fixture", "status":{"state": if i == 14 { "running" } else if i == 15 { "blocked" } else { "completed" }},
                "result": if i == 14 { serde_json::Value::Null } else { serde_json::json!({"handoff":{"summary":"Fixture result","updated_at":"2026-01-01T00:01:00Z"}}) },
                "created_at":format!("2026-01-01T00:00:{i:02}Z"),
                "updated_at":"2026-01-01T00:01:00Z",
                "options":{"checkout":"/requested-parent-checkout"}
            })).unwrap()
        }).collect();
        std::fs::write(source.join("workspaces.json"), serde_json::json!({
            "active_workspace":0,
            "workspaces":[{"name":"home", "abbrev":"H", "color":"blue", "dir":"/home", "tabs":[
                {"dir":"/other-repo/worktrees/real-worker-tree", "task_id":"worker-task", "task_session_id":"child"}
            ]}]
        }).to_string()).unwrap();
        TaskStoreDocument {
            tasks: vec![task],
            delegations: workers,
            ..Default::default()
        }
    }

    fn write_roster_fixture(source: &Path, document: &gitterm_core::tasks::TaskStoreDocument) {
        std::fs::write(
            source.join("tasks.json"),
            serde_json::to_vec(document).unwrap(),
        )
        .unwrap();
    }

    fn fixture_roster(
        facts: &data::RosterFacts,
    ) -> Vec<gitterm_gpui_chat::model::roster::RosterEntry> {
        roster_entries(&facts.tasks, &facts.workers, |_| {
            facts.worker_tab("worker-task", Some("child"))
        })
    }

    #[test]
    fn roster_store_matches_iced_rows_order_worktrees_and_parent_identity() {
        let source = tempfile::tempdir().unwrap();
        let mut document = roster_fixture(source.path());
        let mut unrelated = document.delegations[14].clone();
        unrelated.delegation_id = "other-chat".into();
        unrelated.parent.session_uid = "other".into();
        unrelated.parent.chat_session_id = Some("other-conversation".into());
        document.delegations.push(unrelated);
        write_roster_fixture(source.path(), &document);
        let before = std::fs::read(source.path().join("tasks.json")).unwrap();
        let mut facts = data::RosterFacts::read_from(source.path()).unwrap();
        let chats = [
            (1, "resumed", "conversation"),
            (2, "original", "conversation"),
            (3, "other", "other-conversation"),
        ];
        let owner = |worker: &gitterm_core::tasks::Delegation, with_original| {
            roster_chat_owner(
                worker,
                chats
                    .iter()
                    .filter(move |(id, _, _)| with_original || *id != 2)
                    .map(|(id, _, _)| *id),
                |id, identity| {
                    chats.iter().any(|(candidate, uid, chat)| {
                        *candidate == id && (*uid == identity || *chat == identity)
                    })
                },
            )
        };
        assert_eq!(owner(&facts.workers[1], true), Some(2));
        assert_eq!(owner(&facts.workers[1], false), Some(1));
        facts
            .workers
            .retain(|worker| owner(worker, true) == Some(2));
        let rows = fixture_roster(&facts);
        let expected: Vec<_> = [14, 15]
            .into_iter()
            .chain((4..14).rev())
            .map(|i| format!("dlg:worker-{i}"))
            .collect();
        assert_eq!(
            rows.iter().map(|row| row.id.clone()).collect::<Vec<_>>(),
            expected
        );
        assert!(
            rows.iter()
                .all(|row| row.checkout == "/other-repo/worktrees/real-worker-tree")
        );
        let rendered =
            gitterm_gpui_chat::model::roster::rows(&rows, rows[0].started_at_ms.unwrap() + 1_000);
        assert!(
            rendered
                .iter()
                .all(|row| row.what == "· in real-worker-tree")
        );
        assert_eq!(
            std::fs::read(source.path().join("tasks.json")).unwrap(),
            before
        );
    }

    #[test]
    fn roster_refresh_adds_new_workers_and_removes_dismissed_or_old_finished_rows() {
        use gitterm_core::tasks::DelegationStatus;
        let source = tempfile::tempdir().unwrap();
        let mut document = roster_fixture(source.path());
        write_roster_fixture(source.path(), &document);
        let first = data::RosterFacts::read_from(source.path()).unwrap();
        assert!(
            fixture_roster(&first)
                .iter()
                .any(|row| row.id == "dlg:worker-14")
        );
        document.delegations[14].status = DelegationStatus::Completed;
        document.delegations[14].result = document.delegations[13].result.clone();
        document.delegations[14].dismissed_at = Some("2026-01-01T00:02:00Z".into());
        document.delegations[15].status = DelegationStatus::Completed;
        let mut new = document.delegations[13].clone();
        new.delegation_id = "new-worker".into();
        new.status = DelegationStatus::Running;
        new.result = None;
        new.created_at = "2026-01-01T00:02:00Z".into();
        new.updated_at = new.created_at.clone();
        document.delegations.push(new);
        write_roster_fixture(source.path(), &document);
        let next = data::RosterFacts::read_from(source.path()).unwrap();
        let rows = fixture_roster(&next);
        assert_eq!(rows[0].id, "dlg:new-worker");
        assert!(!rows.iter().any(|row| row.id == "dlg:worker-14"));
        assert!(!rows.iter().any(|row| row.id == "dlg:worker-4"));
        assert_eq!(rows.len(), 11);
        assert!(
            rows.iter()
                .find(|row| row.id == "dlg:worker-15")
                .unwrap()
                .ended_at_ms
                .is_some()
        );
    }

    #[test]
    fn roster_uses_scheduler_label_then_times_the_linked_worker_session() {
        use gitterm_core::{
            delegations::WorkerTab,
            tasks::{HarnessKind, HarnessSelection, TaskLifecycle},
        };
        use gitterm_gpui_chat::model::roster::elapsed_text;
        let source = tempfile::tempdir().unwrap();
        let mut document = roster_fixture(source.path());
        let worker = document.delegations.swap_remove(14);
        let labels = HashMap::from([(
            worker.delegation_id.clone(),
            "queued: Codex limit".to_owned(),
        )]);
        document.tasks[0].lifecycle = TaskLifecycle::Queued;
        document.tasks[0].harness = Some(HarnessSelection {
            kind: HarnessKind::TerminalPreset {
                preset_name: "Codex".into(),
            },
            model: None,
        });
        let queued = project_roster(
            &document.tasks,
            std::slice::from_ref(&worker),
            |_| WorkerTab::Closed,
            &labels,
            |_| {},
        );
        assert_eq!(elapsed_text(&queued[0], 0), "queued: Codex limit");

        document.tasks[0].lifecycle = TaskLifecycle::Running;
        document.tasks[0].sessions.push(
            serde_json::from_value(serde_json::json!({
                "task_session_id": "child",
                "label": "Codex",
                "created_at": "2026-01-01T00:01:00Z",
                "updated_at": "2026-01-01T00:02:00Z"
            }))
            .unwrap(),
        );
        let running = project_roster(
            &document.tasks,
            std::slice::from_ref(&worker),
            |_| WorkerTab::Working,
            &labels,
            |_| {},
        );
        assert_eq!(elapsed_text(&running[0], 1_767_225_670_000), "10.0s");

        let mut done = worker;
        done.status = gitterm_core::tasks::DelegationStatus::Completed;
        done.updated_at = "2026-01-01T00:01:10Z".into();
        let done = project_roster(
            &document.tasks,
            &[done],
            |_| WorkerTab::Closed,
            &labels,
            |_| {},
        );
        assert_eq!(elapsed_text(&done[0], 1_767_229_200_000), "10.0s");
    }

    #[test]
    fn roster_elapsed_advances_while_running_and_stops_when_finished() {
        let source = tempfile::tempdir().unwrap();
        let document = roster_fixture(source.path());
        write_roster_fixture(source.path(), &document);
        let facts = data::RosterFacts::read_from(source.path()).unwrap();
        let rows = fixture_roster(&facts);
        let start = rows[0].started_at_ms.unwrap();
        let first = gitterm_gpui_chat::model::roster::rows(&rows, start + 10_000);
        let next = gitterm_gpui_chat::model::roster::rows(&rows, start + 11_000);
        let elapsed = |rows: &[gitterm_gpui_chat::model::roster::RosterRow], id: &str| {
            rows.iter()
                .find(|row| row.id == id)
                .unwrap()
                .elapsed
                .clone()
        };
        assert_eq!(elapsed(&first, "dlg:worker-14"), "10.0s");
        assert_eq!(elapsed(&next, "dlg:worker-14"), "11.0s");
        assert_eq!(
            elapsed(&first, "dlg:worker-13"),
            elapsed(&next, "dlg:worker-13")
        );
        assert_eq!(
            elapsed(&first, "dlg:worker-15"),
            elapsed(&next, "dlg:worker-15")
        );
        let mut closed = facts;
        closed.tabs.clear();
        // A newer worker on the same task would replace the stopped row.
        closed
            .workers
            .retain(|worker| worker.delegation_id != "worker-15");
        assert!(
            fixture_roster(&closed)
                .iter()
                .find(|row| row.id == "dlg:worker-14")
                .unwrap()
                .ended_at_ms
                .is_some()
        );
    }

    #[test]
    fn window_title_matches_iced_workspace_and_active_tab_format() {
        assert_eq!(
            window_title("GitTerm V6 Development", "GitTerm V6 Upgrade", Some("Work")),
            "GitTerm V6 Development - GitTerm V6 Upgrade - Work"
        );
        assert_eq!(
            window_title("GitTerm V6 Development", "GitRepo", Some("Keep going")),
            "GitTerm V6 Development - GitRepo - Keep going"
        );
        assert_eq!(
            window_title("GitTerm GPUI Preview", "Sample data", None),
            "GitTerm GPUI Preview - Sample data"
        );
    }

    #[gpui::test]
    fn live_local_status_crosses_application_bridge_and_survives_closed_git_pane(
        cx: &mut TestAppContext,
    ) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        cx.background_executor.allow_parking();
        cx.update(gpui_component::init);
        let repo = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let config_root = config.path().canonicalize().unwrap();
        let git = |args: &[&str]| {
            let output = gitterm_core::git_status::git_command()
                .args(args)
                .current_dir(repo.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-q", "-b", "live-fixture"]);
        std::fs::write(repo.path().join("staged.txt"), "staged").unwrap();
        std::fs::write(repo.path().join("untracked.txt"), "untracked").unwrap();
        git(&["add", "staged.txt"]);
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let owner = cx.new(|cx| {
                WorkspaceOwner::new(
                    WorkspaceStatus::default(),
                    Some(crate::preview::tests::guarded_store(config_root.as_path())),
                    cx,
                )
            });
            let data = Rc::new(data::LocalData(owner.clone()));
            Shell::with_owner(data, owner, config_root.as_path(), true, window, cx).unwrap()
        });
        draw(cx); // Empty state is renderable and has no implicit workspace.
        assert!(cx.read(|cx| shell.read(cx).active_workspace(cx)).is_none());
        let (_sandbox, _agent) = crate::repo_client::attach_fixture_scope(cx, repo.path(), &[]);
        cx.update(|window, cx| {
            shell.update(cx, |shell, cx| {
                shell
                    .add_folder(
                        workspace_config::local_folder(repo.path()).unwrap(),
                        window,
                        cx,
                    )
                    .unwrap();
                shell.select_workspace(0, window, cx);
            })
        });
        let (owner, dock, pane, git_id) = cx.read(|cx| {
            let shell = shell.read(cx);
            let state = shell.active(cx);
            (
                shell.owner.clone(),
                state.dock.clone(),
                state.panes[&format!("workspace-{}-git", state.workspace.layout_key)].clone(),
                format!("workspace-{}-git", state.workspace.layout_key),
            )
        });
        cx.update(|window, cx| {
            dock.update(cx, |dock, cx| dock.remove_panel(pane.clone(), window, cx))
        });
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            if cx.read(|cx| owner.read(cx).model.workspaces[0].status.branch_name == "live-fixture")
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "runtime outcome never reached the application owner"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let before = cx.read(|cx| owner.read(cx).model.workspaces[0].status.last_poll);
        cx.update(|window, cx| shell.update(cx, |shell, cx| shell.show_pane(&git_id, window, cx)));
        draw(cx);
        cx.read(|cx| {
            let status = pane.read(cx).status_view(cx);
            assert_eq!(status.branch, "live-fixture");
            assert!(!status.loading);
            assert!(status.error.is_none());
            assert!(
                status
                    .files
                    .iter()
                    .any(|f| f.path == "staged.txt" && f.staged)
            );
            assert!(
                status
                    .files
                    .iter()
                    .any(|f| f.path == "untracked.txt" && f.status == "??")
            );
            assert_eq!(owner.read(cx).model.workspaces[0].status.last_poll, before);
        });
        let mut store = crate::workspace_config::WorkspaceStore::guarded(
            cx.read(|cx| owner.read(cx).writer().unwrap()),
        );
        assert_eq!(store.load().unwrap(), [repo.path().canonicalize().unwrap()]);
        // Local terminals start in their workspace folder, not $HOME.
        let folder = repo.path().canonicalize().unwrap();
        cx.update(|window, cx| shell.update(cx, |shell, cx| shell.new_terminal(window, cx)));
        cx.read(|cx| {
            let state = shell.read(cx).active(cx);
            let terminals: Vec<_> = state
                .panes
                .values()
                .filter(|pane| matches!(pane.read(cx).content, pane::PaneContent::Terminal(_)))
                .collect();
            assert!(!terminals.is_empty());
            for terminal in terminals {
                assert!(
                    terminal
                        .read(cx)
                        .tab_title()
                        .contains(folder.file_name().unwrap().to_str().unwrap()),
                    "{}",
                    terminal.read(cx).tab_title()
                );
            }
        });
        // A new terminal gets its own status context and initial poll. Let that
        // finish before testing a subsequent maintenance request (as Iced's
        // per-tab status state rejects another request while one is in flight).
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            if cx.read(|cx| {
                let workspace = &owner.read(cx).model.workspaces[0];
                workspace.checked
                    && !workspace.status.git_status_loading
                    && workspace.status.branch_name == "live-fixture"
            }) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "new terminal status did not settle"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // A refresh request reaches the agent and sees a filesystem change.
        std::fs::write(repo.path().join("later.txt"), "later").unwrap();
        cx.update(|_, cx| {
            owner.update(cx, |owner, cx| {
                owner.dispatch(Intent::Wake, Instant::now(), cx);
            })
        });
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            if cx.read(|cx| {
                pane.read(cx)
                    .status_view(cx)
                    .files
                    .iter()
                    .any(|f| f.path == "later.txt")
            }) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the refresh request did not reach the live pane"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        eprintln!(
            "live status arrived via GPUI owner: staged.txt, untracked.txt, later.txt (isolated config)"
        );
    }

    fn terminal(pane: &Entity<Pane>, cx: &App) -> Entity<gitterm_terminal::TerminalView> {
        let pane::PaneContent::Terminal(view) = &pane.read(cx).content else {
            panic!("expected real terminal");
        };
        view.clone()
    }
    fn chat(pane: &Entity<Pane>, cx: &App) -> Entity<gitterm_gpui_chat::ChatView> {
        let pane::PaneContent::Chat(view) = &pane.read(cx).content else {
            panic!("expected native chat");
        };
        view.clone()
    }
    fn wait_for_text(
        view: &Entity<gitterm_terminal::TerminalView>,
        needle: &str,
        cx: &mut gpui::VisualTestContext,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        loop {
            if view.read_with(cx, |view, _| {
                view.backend()
                    .get_all_text()
                    .is_some_and(|text| text.contains(needle))
            }) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "terminal never produced {needle}"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    fn draw(cx: &mut gpui::VisualTestContext) {
        cx.run_until_parked();
        cx.update(|window, cx| {
            _ = window.draw(cx);
        });
        cx.run_until_parked();
    }

    // Test platform only: owned PTYs, no native window, clipboard or OS input.
    #[gpui::test]
    fn terminal_and_chat_survive_moves_grouping_close_reopen_workspace_and_restore(
        cx: &mut TestAppContext,
    ) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        cx.background_executor.allow_parking();
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = cx.add_window_view(|window, cx| {
            Shell::new(Rc::new(data::SampleData), dir.path(), window, cx).unwrap()
        });
        let (dock, held, git) = cx.read(|cx| {
            let state = shell.read(cx).active(cx);
            (
                state.dock.clone(),
                vec![
                    state.panes["session-11"].clone(),
                    state.panes["session-12"].clone(),
                ],
                state.panes["workspace-1-git"].clone(),
            )
        });
        cx.update(|window, cx| {
            dock.update(cx, |dock, cx| {
                dock.set_dock(
                    DockPlacement::Right,
                    DockLayout::tabs().panel_view(panel_handle(git.clone()), cx),
                    window,
                    cx,
                );
            })
        });
        let terminal = cx.read(|cx| terminal(&held[1], cx));
        terminal.update_in(cx, |view, _, _| {
            view.backend_mut().handle(gitterm_terminal::Command::Write(
                b"printf 'SURVIVAL_%s\\n' history\r".to_vec(),
            ));
        });
        wait_for_text(&terminal, "SURVIVAL_history", cx);
        let chat = cx.read(|cx| chat(&held[0], cx));
        // The showcase's requests live in the footer panel, not the
        // transcript: add prompts so the transcript is taller than its pane.
        cx.update(|_, cx| {
            chat.update(cx, |chat, cx| {
                for index in 0..40 {
                    chat.append_record(
                        &gitterm_gpui_chat::events::Record {
                            at_ms: None,
                            entry: gitterm_gpui_chat::events::Entry::UserPrompt(format!(
                                "padding {index}"
                            )),
                        },
                        cx,
                    );
                }
            })
        });
        let scroller = cx.read(|cx| chat.read(cx).scroller().clone());
        cx.update(|_, cx| scroller.update(cx, |state, cx| state.scroll_to_item(2, cx)));
        let scroll = cx.read(|cx| scroller.read(cx).logical_scroll_top());
        assert_eq!(scroll.item_ix, 2);
        cx.update(|window, cx| {
            for pane in &held {
                let id = PanelId::from(pane.entity_id());
                let node = dock
                    .read(cx)
                    .layout(DockPlacement::Right)
                    .unwrap()
                    .find_panel_node(PanelId::from(git.entity_id()))
                    .unwrap();
                dock.update(cx, |dock, cx| {
                    dock.move_panel(
                        id,
                        InsertTarget::Tabs {
                            node,
                            ix: None,
                            activate: true,
                        },
                        window,
                        cx,
                    )
                });
                assert!(
                    dock.read(cx)
                        .layout(DockPlacement::Right)
                        .unwrap()
                        .contains_panel(id)
                );
                assert_eq!(
                    dock.read(cx).panel(id).unwrap().view().entity_id(),
                    pane.entity_id()
                );
                dock.update(cx, |dock, cx| {
                    dock.toggle_dock(DockPlacement::Right, window, cx);
                    dock.toggle_dock(DockPlacement::Right, window, cx);
                    dock.remove_panel(pane.clone(), window, cx);
                });
                assert!(dock.read(cx).panel(id).is_none());
                let pane_id = pane.read(cx).id.clone();
                shell.update(cx, |s, cx| s.show_pane(&pane_id, window, cx));
                let saved = dock.read(cx).dump(cx);
                dock.update(cx, |dock, cx| dock.load(saved, window, cx).unwrap());
                assert_eq!(
                    dock.read(cx).panel(id).unwrap().view().entity_id(),
                    pane.entity_id()
                );
            }
            shell.update(cx, |s, cx| {
                s.select_workspace(1, window, cx);
                s.select_session(1, window, cx);
                assert_eq!(s.active(cx).active_session, Some(SessionId::fixture(22)));
                s.select_workspace(0, window, cx);
            });
            assert_eq!(
                self::terminal(&held[1], cx).entity_id(),
                terminal.entity_id()
            );
            assert_eq!(self::chat(&held[0], cx).entity_id(), chat.entity_id());
            assert_eq!(scroller.read(cx).logical_scroll_top(), scroll);
            for pane in &held {
                let tree = dock.read(cx).layout(DockPlacement::Center).unwrap();
                let id = PanelId::from(pane.entity_id());
                assert!(matches!(
                    tree.find_node(tree.find_panel_node(id).unwrap())
                        .unwrap()
                        .kind(),
                    PaneRef::Tabs { .. }
                ));
            }
        });
        wait_for_text(&terminal, "SURVIVAL_history", cx);
    }

    #[gpui::test]
    fn permanent_session_close_releases_terminal_and_removes_reopen_entry(cx: &mut TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        cx.background_executor.allow_parking();
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = cx.add_window_view(|w, cx| {
            Shell::new(Rc::new(data::SampleData), dir.path(), w, cx).unwrap()
        });
        let weak =
            cx.read(|cx| terminal(&shell.read(cx).active(cx).panes["session-12"], cx).downgrade());
        cx.update(|window, cx| {
            shell.update(cx, |s, cx| {
                s.close_session(SessionId::fixture(12), window, cx);
                assert!(!s.active(cx).panes.contains_key("session-12"));
                assert!(
                    s.active(cx)
                        .sessions
                        .iter()
                        .all(|s| s.id != SessionId::fixture(12))
                );
                s.show_pane("session-12", window, cx);
            })
        });
        cx.run_until_parked();
        cx.read(|_| {
            assert!(
                weak.upgrade().is_none(),
                "permanent close retained a terminal"
            )
        });
    }

    #[gpui::test]
    fn clicks_and_input_are_scoped_to_the_focused_terminal(cx: &mut TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        cx.background_executor.allow_parking();
        cx.update(|cx| {
            gpui_component::init(cx);
            install_app_menus(cx);
        });
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = cx.add_window_view(|w, cx| {
            Shell::new(Rc::new(data::SampleData), dir.path(), w, cx).unwrap()
        });
        shell.update(cx, |shell, cx| {
            shell.dock_fixture = true;
            shell.workspaces[0].active_session = Some(SessionId::fixture(12));
            cx.notify();
        });
        let (first, second, dock) = cx.read(|cx| {
            let shell = shell.read(cx);
            (
                shell.workspaces[0].panes["session-12"].clone(),
                shell.workspaces[1].panes["session-22"].clone(),
                shell.active(cx).dock.clone(),
            )
        });
        cx.update(|window, cx| {
            dock.update(cx, |dock, cx| {
                dock.remove_panel(first.clone(), window, cx);
                dock.set_center(
                    DockLayout::h_split()
                        .child(
                            DockLayout::tabs().panel_view(panel_handle(first.clone()), cx),
                            None,
                        )
                        .child(
                            DockLayout::tabs().panel_view(panel_handle(second.clone()), cx),
                            None,
                        ),
                    window,
                    cx,
                );
            })
        });
        cx.simulate_resize(size(px(layout::WINDOW_WIDTH), px(layout::WINDOW_HEIGHT)));
        draw(cx);
        let first_view = cx.read(|cx| terminal(&first, cx));
        let second_view = cx.read(|cx| terminal(&second, cx));
        for (selector, view, other, label) in [
            ("session-12", &first_view, &second_view, "FIRST"),
            ("session-22", &second_view, &first_view, "SECOND"),
        ] {
            let bounds = cx.debug_bounds(selector).expect("visible terminal pane");
            cx.simulate_click(bounds.center(), gpui::Modifiers::none());
            cx.update(|window, cx| {
                assert!(view.read(cx).focus_handle().is_focused(window));
                assert!(!other.read(cx).focus_handle().is_focused(window));
            });
            cx.simulate_keystrokes("cmd-f");
            draw(cx);
            cx.simulate_input("TERMINAL_FIND_ONLY");
            cx.read(|cx| {
                assert!(view.read(cx).is_find_open());
                assert_eq!(view.read(cx).find_query(), "TERMINAL_FIND_ONLY");
                assert!(!other.read(cx).is_find_open());
            });
            cx.simulate_keystrokes("cmd-g cmd-shift-g escape");
            draw(cx);
            cx.read(|cx| assert!(!view.read(cx).is_find_open()));
            cx.simulate_input(&format!("printf 'FOCUS_%s\\n' {label}"));
            cx.simulate_keystrokes("enter");
            wait_for_text(view, &format!("FOCUS_{label}"), cx);
            cx.simulate_input(
                "printf '\\033]7;file:///tmp/reported-pane\\007\\033]2;REPORTED_PANE\\007'\n",
            );
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
            loop {
                // PTY I/O runs on a real thread; its UI notification uses GPUI's
                // simulated 16ms timer. Deliver that timer while awaiting OSC.
                cx.executor()
                    .advance_clock(std::time::Duration::from_millis(20));
                draw(cx);
                let pane = if selector == "session-12" {
                    &first
                } else {
                    &second
                };
                if cx.read(|cx| pane.read(cx).tab_title()) == "REPORTED_PANE · /tmp/reported-pane"
                {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "pane reports not delivered"
                );
                std::thread::sleep(std::time::Duration::from_millis(2));
            }

            other.read_with(cx, |view, _| {
                assert!(
                    !view
                        .backend()
                        .get_all_text()
                        .unwrap()
                        .contains(&format!("FOCUS_{label}"))
                )
            });
        }
        let chat_pane = cx.read(|cx| shell.read(cx).active(cx).panes["session-11"].clone());
        cx.update(|window, cx| {
            dock.update(cx, |dock, cx| {
                dock.set_dock(
                    DockPlacement::Right,
                    DockLayout::tabs().panel_view(panel_handle(chat_pane.clone()), cx),
                    window,
                    cx,
                );
            });
        });
        draw(cx);
        let bounds = cx.debug_bounds("session-11").expect("visible chat pane");
        cx.simulate_click(
            bounds.origin + gpui::point(px(12.), px(100.)),
            gpui::Modifiers::none(),
        );
        shell.update(cx, |shell, cx| {
            shell.workspaces[0].active_session = Some(SessionId::fixture(11));
            cx.notify();
        });
        let chat = cx.read(|cx| chat(&chat_pane, cx));
        cx.update(|window, cx| {
            assert!(
                chat.focus_handle(cx).contains_focused(window, cx),
                "click must focus docked chat"
            )
        });
        draw(cx);
        cx.simulate_keystrokes("cmd-f");
        draw(cx);
        cx.simulate_input("CHAT_ONLY_QUERY");
        cx.update(|window, cx| {
            let focus = chat.focus_handle(cx);
            assert!(focus.contains_focused(window, cx));
            assert!(!focus.is_focused(window), "Find must focus its child input");
            for terminal in [&first_view, &second_view] {
                assert!(!terminal.read(cx).focus_handle().is_focused(window));
                assert!(
                    !terminal
                        .read(cx)
                        .backend()
                        .get_all_text()
                        .unwrap()
                        .contains("CHAT_ONLY_QUERY")
                );
            }
        });
    }

    #[gpui::test]
    fn corrupt_file_starts_default_dock_and_remains_intact(cx: &mut TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layout-1.json");
        std::fs::write(&path, "{corrupt").unwrap();
        let (shell, cx) = cx.add_window_view(|w, cx| {
            Shell::new(Rc::new(data::SampleData), dir.path(), w, cx).unwrap()
        });
        cx.update(|window, cx| {
            let state = shell.read(cx).active(cx);
            assert!(
                state
                    .error
                    .as_ref()
                    .unwrap()
                    .contains(path.to_str().unwrap())
            );
            let dock = state.dock.clone();
            assert!(!dock.read(cx).has_dock(DockPlacement::Bottom));
            assert!(!dock.read(cx).has_dock(DockPlacement::Right));
            assert!(
                dock.read(cx)
                    .panel(PanelId::from(state.panes["session-11"].entity_id()))
                    .is_some()
            );
            dock.update(cx, |dock, cx| {
                dock.toggle_dock(DockPlacement::Bottom, window, cx)
            });
        });
        cx.run_until_parked();
        assert_eq!(std::fs::read_to_string(path).unwrap(), "{corrupt");
    }

    #[gpui::test]
    fn saved_workspace_layout_restores_position_and_size(cx: &mut TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = cx.add_window_view(|w, cx| {
            Shell::new(Rc::new(data::SampleData), dir.path(), w, cx).unwrap()
        });
        cx.update(|window, cx| {
            let state = shell.read(cx).active(cx);
            let dock = state.dock.clone();
            dock.update(cx, |dock, cx| {
                dock.set_dock(DockPlacement::Bottom, DockLayout::tabs(), window, cx);
                dock.set_dock_size(DockPlacement::Bottom, px(321.), window, cx);
                dock.toggle_dock(DockPlacement::Bottom, window, cx);
            });
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            let restored =
                cx.new(|cx| Shell::new(Rc::new(data::SampleData), dir.path(), window, cx).unwrap());
            let dock = &restored.read(cx).active(cx).dock;
            assert_eq!(
                dock.read(cx).dock_size(DockPlacement::Bottom),
                Some(px(321.))
            );
            assert!(!dock.read(cx).is_dock_open(DockPlacement::Bottom));
        });
    }
}

#[cfg(test)]
#[path = "../../../test_app.rs"]
mod test_app;

#[derive(Default)]
struct FocusHistory(Option<Instant>);
impl FocusHistory {
    fn focused(&mut self, now: Instant) -> bool {
        let wake = self.0.is_some_and(|last| {
            now.saturating_duration_since(last) > std::time::Duration::from_secs(300)
        });
        self.0 = Some(now);
        wake
    }
}

fn title_with_machine(mut title: String, machine: Option<&str>) -> String {
    if let Some(machine) = machine {
        title.push_str(&format!(" @ {machine}"));
    }
    title
}

impl Shell {
    fn task_rail_visible(&self, cx: &App) -> bool {
        self.workspaces
            .iter()
            .find(|w| Some(w.workspace.id) == self.active_workspace(cx))
            .is_some_and(|w| {
                !w.store.regions.sidebar_collapsed
                    && w.store.regions.sidebar_mode == SidebarMode::Tasks
            })
    }
    fn active_window_title(&self, cx: &App) -> String {
        let state = self.active(cx);
        let active_tab = state
            .active_session
            .map(|_| self.data.repository(state.workspace.id, cx));
        let machine = self
            .owner
            .read(cx)
            .iced_workspace(state.workspace.id)
            .and_then(workspace_config::workspace_remote_id)
            .map(|id| {
                self.configured_remotes()
                    .iter()
                    .find(|remote| remote.id == id)
                    .map(|remote| remote.name.clone())
                    .unwrap_or(id)
            });
        let title = window_title(
            if chat::policy::is_live(cx) {
                "GitTerm V6 Development"
            } else {
                "GitTerm GPUI Preview"
            },
            &state.workspace.name,
            active_tab.as_deref(),
        );
        title_with_machine(title, machine.as_deref())
    }
    fn prepare_render(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_remote_view_streams(window, cx);
        self.chrome
            .set_task_rail_visible(self.task_rail_visible(cx), cx);
        #[cfg(test)]
        typing_redraw_tests::PREPARES.set(typing_redraw_tests::PREPARES.get() + 1);
        self.ensure_task_panel(window, cx);
        self.sync_task_presence(cx);
        if self.active_workspace(cx).is_some() {
            window.set_window_title(&self.active_window_title(cx));
        }
        for state in &self.workspaces {
            terminal_setup::sync_workspace_insets(state, cx);
            for pane in state.panes.values() {
                if let pane::PaneContent::Chat(view) = &pane.read(cx).content {
                    view.clone()
                        .update(cx, |view, cx| view.set_width(theme::chat_width(cx), cx));
                }
                let terminal = match &pane.read(cx).content {
                    pane::PaneContent::Terminal(view) => Some(view.clone()),
                    _ => None,
                };
                if let Some(view) = terminal {
                    theme::sync_terminal_typography(&view, cx);
                }
            }
        }
        self.sync_content_selection(cx);
        self.sync_plans_viewer(window, cx);
        if let Some(switcher) = &self.task_switcher {
            let inputs = self.switcher_inputs(cx);
            switcher.update(cx, |s, cx| s.set_inputs(inputs, cx));
        }
        self.content.update(cx, |content, cx| {
            content.picker = self.browser.evidence_open
                || self.plans_open
                || self.task_switcher.is_some()
                || self.usage_open
                || self.session_picker.is_some()
                || self.park_sheet.is_some()
                || self.new_work_sheet.is_some()
                || self.settings_sheet.is_some()
                || self.phone_panel().is_some()
                || self.task_panel_modal_open(cx);
            content.sync_covers(window, cx);
        });
        self.ensure_work_sidebars(window, cx);
        self.sync_work_watch(cx);
        self.sync_mirror_workers(cx);
        self.sync_review_selection(cx);
        self.ensure_rosters(window, cx);
        for (id, sidebar) in &self.work_sidebars {
            sidebar.update(cx, |sidebar, _| {
                sidebar.editor_name = gitterm_core::editor::display_name(&self.editor)
            });
            if !self.run_sidebar_subscriptions.contains_key(id) {
                let subscription = cx.subscribe_in(
                    sidebar,
                    window,
                    |shell, _, outcome: &work_sidebar::WorkSidebarOutcome, window, cx| {
                        if let work_sidebar::WorkSidebarOutcome::OpenTask { task } = outcome {
                            shell.activate_task(task, window, cx);
                        }
                        if let work_sidebar::WorkSidebarOutcome::OpenEditor { dir } = outcome {
                            shell.open_editor(
                                content::actions::OpenEditor::configured(dir.clone(), None),
                                window,
                                cx,
                            );
                        }
                        if let work_sidebar::WorkSidebarOutcome::OpenDocument { workspace, path } =
                            outcome
                            && let Some(id) =
                                shell.owner.read(cx).resolve_workspace_token(*workspace)
                        {
                            shell.open_work_document(id, path, window, cx);
                        }
                        shell.repo_outcome(outcome, window, cx);
                        // The repo row's ▶ is an explicit Run, as in Iced (RunRepoCommand).
                        if let work_sidebar::WorkSidebarOutcome::RunRepoCommand { repo } = outcome {
                            shell.run_repo(
                                gitterm_core::workspace_config::RepoKey::Local(
                                    shell.known_repo_path(repo).to_owned(),
                                ),
                                window,
                                cx,
                            );
                        }
                    },
                );
                self.run_sidebar_subscriptions.insert(*id, subscription);
            }
        }
        self.ensure_find_views(window, cx);
        self.refresh_bottom_panel(window, cx);
    }
}
