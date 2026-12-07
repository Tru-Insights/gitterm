//! Input revisions for Shell's retained pane projections. A notification from a
//! changed child must not turn an unrelated Shell action into a pane-set walk.
use super::*;
use std::ops::{Deref, DerefMut};

/// Every insertion/removal already goes through this shared layout registry,
/// including session restoration. Track writes without inspecting its entries.
pub(super) struct PaneRegistry {
    entries: HashMap<String, gpui::WeakEntity<Pane>>,
    revision: u64,
}
impl From<HashMap<String, gpui::WeakEntity<Pane>>> for PaneRegistry {
    fn from(entries: HashMap<String, gpui::WeakEntity<Pane>>) -> Self {
        Self {
            entries,
            revision: 0,
        }
    }
}
impl Deref for PaneRegistry {
    type Target = HashMap<String, gpui::WeakEntity<Pane>>;
    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}
impl DerefMut for PaneRegistry {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.revision = self.revision.wrapping_add(1);
        &mut self.entries
    }
}

#[derive(PartialEq, Eq)]
struct PaneInputs {
    title: String,
    target: Option<gitterm_core::session::Target>,
    task: Option<gitterm_core::session::Target>,
    folder: Option<std::path::PathBuf>,
    conversation: Option<String>,
    imported_uid: Option<String>,
    exited: bool,
    content: Option<gpui::EntityId>,
    tab_title: String,
    attention: (
        Option<workspace_bar::AttentionKind>,
        usize,
        bool,
        Option<gitterm_core::attention::AttentionReason>,
    ),
}
impl PaneInputs {
    fn read(pane: &Pane, cx: &App) -> Self {
        let attention = notifications::live_attention(pane, cx);
        Self {
            tab_title: pane.tab_title(),
            attention: (
                attention.kind,
                attention.pending,
                attention.running,
                attention.reason,
            ),
            title: pane.title.clone(),
            target: pane.session.clone(),
            task: pane.task_session(cx),
            folder: pane.task_folder(cx),
            conversation: pane.chat_session_id.clone(),
            imported_uid: pane
                .imported_tab
                .as_ref()
                .and_then(|tab| tab.session_uid.clone()),
            exited: pane.exited,
            content: match &pane.content {
                pane::PaneContent::Terminal(view) => Some(view.entity_id()),
                pane::PaneContent::PreviewChat(view) => Some(view.entity_id()),
                _ => None,
            },
        }
    }
}
#[derive(PartialEq)]
struct PrepareInputs {
    regions: Vec<(WorkspaceId, f32, bool, SidebarMode, f32, bool, bool)>,
    overlays: [bool; 10],
    editor: String,
    runs: Vec<(String, String, Option<String>)>,
    find_selection: Option<gitterm_core::find::state::PreviewStamp>,
}
struct ChromeInputs {
    menu: Option<workspace_bar::Menu>,
    usage_open: bool,
    mic: Option<workspace_bar::News>,
    browser: workspace_bar::Browser,
    connections: HashMap<String, remote_shell::Connection>,
    task_revision: Option<u64>,
    saved: std::sync::Arc<workspace_bar::SavedFacts>,
    roster: Option<std::sync::Arc<data::RosterFacts>>,
    parked: Vec<(WorkspaceId, bool, bool, bool)>,
}
#[derive(Default)]
pub(super) struct PaneSync {
    pub layout_revision: u64,
    pub catalog_revision: u64,
    find_owner: Option<String>,
    host_input_sessions: HashSet<String>,
    topology: Option<(u64, u64, Vec<(WorkspaceId, usize, usize)>)>,
    selection: Option<(
        Option<WorkspaceId>,
        Option<String>,
        bool,
        u64,
        Vec<(WorkspaceId, Option<SessionId>, String, String)>,
    )>,
    panes: HashMap<gpui::EntityId, (PaneInputs, Subscription)>,
    dirty: bool,
    notifications_dirty: bool,
    prepare: Option<PrepareInputs>,
    chrome: Option<ChromeInputs>,
}
impl Shell {
    /// O(workspaces) selection checks; only a membership/layout edge rebuilds
    /// the pane observers. Each child observer compares that child's inputs.
    pub(super) fn sync_pane_inputs(&mut self, cx: &mut Context<Self>) {
        let topology = (
            self.registry.borrow().revision,
            self.pane_sync.layout_revision,
            self.workspaces
                .iter()
                .map(|w| (w.workspace.id, w.sessions.len(), w.panes.len()))
                .collect(),
        );
        let topology_changed = self.pane_sync.topology.as_ref() != Some(&topology);
        if topology_changed {
            self.pane_sync.topology = Some(topology);
            let mut observers = HashMap::new();
            for state in &self.workspaces {
                for pane in state.panes.values() {
                    let id = pane.entity_id();
                    let inputs = PaneInputs::read(pane.read(cx), cx);
                    let workspace = state.workspace.id;
                    let subscription = cx.observe(pane, move |shell, pane, cx| {
                        let inputs = PaneInputs::read(pane.read(cx), cx);
                        if let Some((previous, _)) = shell.pane_sync.panes.get_mut(&id)
                            && *previous != inputs
                        {
                            let content_changed = previous.content != inputs.content;
                            let human_input =
                                Some(gitterm_core::attention::AttentionReason::HumanInputRequired);
                            let pulse_changed = (previous.attention.3 == human_input)
                                != (inputs.attention.3 == human_input);
                            let notification_changed = content_changed
                                || previous.target != inputs.target
                                || previous.task != inputs.task
                                || previous.imported_uid != inputs.imported_uid;
                            let host_changed = content_changed
                                || previous.title != inputs.title
                                || previous.target != inputs.target
                                || previous.task != inputs.task
                                || previous.folder != inputs.folder
                                || previous.conversation != inputs.conversation
                                || previous.imported_uid != inputs.imported_uid
                                || previous.exited != inputs.exited;
                            *previous = inputs;
                            shell.pane_sync.dirty |= host_changed;
                            shell.chrome_dirty = true;
                            shell.pane_sync.notifications_dirty |= notification_changed;
                            shell.pane_styles_dirty |= content_changed;
                            // A hidden title/output change does not synchronize
                            // the visible content, covers, sidebars and rosters.
                            shell.render_dirty |=
                                host_changed && shell.active_workspace(cx) == Some(workspace);
                            if pulse_changed {
                                shell
                                    .owner
                                    .update(cx, |owner, cx| owner.sync_attention_pulse(cx));
                            }
                        }
                    });
                    observers.insert(id, (inputs, subscription));
                }
            }
            self.pane_sync.panes = observers;
            self.pane_sync.dirty = true;
            self.pane_sync.notifications_dirty = true;
            self.pane_styles_dirty = true;
            self.render_dirty = true;
            self.chrome_dirty = true;
        }
        let selection = (
            self.active_workspace(cx),
            self.selected_task.clone(),
            self.owner.read(cx).notifications.is_some(),
            self.pane_sync.catalog_revision,
            self.workspaces
                .iter()
                .map(|w| {
                    (
                        w.workspace.id,
                        w.active_session,
                        w.workspace.name.clone(),
                        self.data.repository(w.workspace.id, cx),
                    )
                })
                .collect(),
        );
        let selection_changed = self.pane_sync.selection.as_ref() != Some(&selection);
        if selection_changed {
            self.pane_sync.selection = Some(selection);
            self.pane_sync.dirty = true;
            self.pane_sync.notifications_dirty = true;
            self.pane_styles_dirty = true;
            self.render_dirty = true;
            self.chrome_dirty = true;
            self.sync_phone_workspaces(cx);
        }
        if selection_changed || topology_changed || self.pane_sync.dirty {
            self.pane_sync.find_owner = self.active_workspace(cx).map(|_| self.find_owner(cx));
        }
        if std::mem::take(&mut self.pane_sync.notifications_dirty) {
            self.sync_notification_panes(cx);
        }
        if std::mem::take(&mut self.pane_sync.dirty) {
            self.sync_task_panes(cx);
        }
    }
    /// Shell-owned UI inputs are small. Child inputs arrive via their retained
    /// observer, so checking these does not read every pane on an output event.
    pub(super) fn sync_render_inputs(&mut self, cx: &mut Context<Self>) {
        let prepare = PrepareInputs {
            regions: self
                .workspaces
                .iter()
                .map(|w| {
                    let r = &w.store.regions;
                    (
                        w.workspace.id,
                        r.sidebar_width,
                        r.sidebar_collapsed,
                        r.sidebar_mode,
                        r.bottom_height,
                        r.bottom_visible,
                        r.bottom_opened,
                    )
                })
                .collect(),
            overlays: [
                self.browser.evidence_open,
                self.plans_open,
                self.task_switcher.is_some(),
                self.usage_open,
                self.session_picker.is_some(),
                self.park_sheet.is_some(),
                self.new_work_sheet.is_some(),
                self.settings_sheet.is_some(),
                self.phone_panel().is_some(),
                self.task_panel_modal_open(cx),
            ],
            editor: self.editor.clone(),
            runs: self
                .run_tabs
                .iter()
                .map(|(id, run)| (id.clone(), run.command.clone(), run.detected_url.clone()))
                .collect(),
            find_selection: self
                .pane_sync
                .find_owner
                .as_deref()
                .and_then(|owner| self.find_state.borrow().selected(owner).cloned()),
        };
        if self.pane_sync.prepare.as_ref() != Some(&prepare) {
            self.pane_sync.prepare = Some(prepare);
            self.render_dirty = true;
            self.chrome_dirty = true;
        }
        let colors = workspace_bar::Colors::new(gpui_component::Theme::global(cx).mode.is_dark());
        let chrome = ChromeInputs {
            menu: self.bar_menu,
            usage_open: self.usage_open,
            mic: self.dictation_indicator(cx),
            browser: self.browser.bar(colors),
            connections: self.remote.connections.clone(),
            task_revision: cx.try_global::<task_host::GpuiTaskHost>().and_then(|host| {
                host.0
                    .read(cx)
                    .host()
                    .store()
                    .as_ref()
                    .map(|store| store.revision())
            }),
            saved: self.saved_facts.shared_snapshot(),
            roster: self.roster_facts.clone(),
            parked: self
                .workspaces
                .iter()
                .map(|w| {
                    (
                        w.workspace.id,
                        w.on_bar(),
                        w.parked.as_ref().is_some_and(|p| p.running),
                        w.parked.as_ref().is_some_and(|p| p.done),
                    )
                })
                .collect(),
        };
        // Arc identity is an O(1) check; the background refresh compares contents.
        let same = self.pane_sync.chrome.as_ref().is_some_and(|old| {
            old.menu == chrome.menu
                && old.usage_open == chrome.usage_open
                && old.mic == chrome.mic
                && old.browser == chrome.browser
                && old.connections == chrome.connections
                && old.task_revision == chrome.task_revision
                && old.parked == chrome.parked
                && std::sync::Arc::ptr_eq(&old.saved, &chrome.saved)
                && match (&old.roster, &chrome.roster) {
                    (Some(a), Some(b)) => std::sync::Arc::ptr_eq(a, b),
                    (None, None) => true,
                    _ => false,
                }
        });
        if !same {
            if self.pane_sync.chrome.as_ref().map(|old| old.task_revision)
                != Some(chrome.task_revision)
            {
                self.render_dirty = true;
            }
            self.pane_sync.chrome = Some(chrome);
            self.chrome_dirty = true;
        }
        self.chrome
            .set_task_rail_visible(self.task_rail_visible(cx), cx);
        if std::mem::take(&mut self.chrome_dirty) {
            self.chrome.invalidate(cx);
        }
    }
    pub(super) fn sync_host_attention(
        &mut self,
        sessions: HashSet<String>,
        cx: &mut Context<Self>,
    ) {
        if self.pane_sync.host_input_sessions != sessions {
            self.pane_sync.host_input_sessions = sessions;
            self.chrome_dirty = true;
            self.owner
                .update(cx, |owner, cx| owner.sync_attention_pulse(cx));
            cx.notify();
        }
    }
    pub(super) fn task_rail_visible(&self, cx: &App) -> bool {
        self.workspaces
            .iter()
            .find(|w| Some(w.workspace.id) == self.active_workspace(cx))
            .is_some_and(|w| {
                !w.store.regions.sidebar_collapsed
                    && w.store.regions.sidebar_mode == SidebarMode::Tasks
            })
    }
}
