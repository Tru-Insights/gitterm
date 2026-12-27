//! New and Open share a workspace draft and catalog.
//!
//! The host seeds `NewWorkSheet::recent` with core `new_work_recent_repos` and
//! supplies core `existing_work` in catalog order. Retain this entity while a
//! folder picker is above it; return its result through `folder_picker_finished`.
//! Subscribe to `WorkspaceSheetOutcome` before showing the sheet. On Create,
//! create the named workspace using `start`, then open its chat; on OpenExisting,
//! dispatch the core Switch/Resume/Reopen identity. Remove the sheet on success
//! or Cancel, and use `show_error` to retain the draft after a host failure.

use std::{
    collections::HashSet,
    ffi::OsString,
    os::unix::ffi::OsStringExt as _,
    path::{Path, PathBuf},
};

use gitterm_core::{
    checkout_name::repo_name,
    work::catalog::{
        ExistingWork, ExistingWorkAction, ExistingWorkStatus, NewWorkSheet, WorkNameMatch,
        WorkStart, existing_work_matches, validate_work_name,
    },
    workspace_config::work_folder_candidates,
};
use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px, rgb, rgba,
};
use gpui_component::{
    Disableable as _, IndexPath, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
    select::{Select, SelectEvent, SelectItem, SelectState},
};

use crate::theme::{self, Palette};

/// Why the folder picker is open; decides what "Use this folder" does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderPickerPurpose {
    /// A machine's "+" in the Repos menu.
    NewWorkspace,
    /// Add a repo to an existing workspace (the host retains its identity).
    AddRepo(u64),
    /// "Open a repo…".
    OpenFolder,
    /// This sheet's Other folder…: the folder comes back to the sheet.
    NewWork,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspaceSheetOutcome {
    Create {
        name: String,
        start: WorkStart,
    },
    /// A core identity: Switch(uid), Resume(key), or Reopen(key).
    OpenExisting {
        id: ExistingWorkAction,
    },
    OpenSaved {
        workspace: crate::WorkspaceId,
        reopen: bool,
    },
    AmbiguousWorkspace,
    OpenHost {
        remote_id: String,
        name: String,
    },
    BrowseRemote {
        remote_id: String,
    },
    Cancel,
    PickFolder {
        purpose: FolderPickerPurpose,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RemoteRowAction {
    Existing(ExistingWorkAction),
    OpenHost(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RemoteRow {
    pub name: String,
    pub status: String,
    pub action: RemoteRowAction,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RemoteGroup {
    pub id: String,
    pub name: String,
    pub status: String,
    pub rows: Vec<RemoteRow>,
    pub browse: bool,
}

#[derive(Clone)]
struct DecisionsChoice {
    dir: Option<PathBuf>,
    label: SharedString,
}

impl SelectItem for DecisionsChoice {
    type Value = Option<PathBuf>;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.dir
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    New,
    Open,
}

impl Mode {
    fn title(self) -> &'static str {
        match self {
            Self::New => "New workspace",
            Self::Open => "Open a workspace",
        }
    }

    fn placeholder(self) -> &'static str {
        match self {
            Self::New => "",
            Self::Open => "Search workspaces",
        }
    }
}

struct WorkFolders {
    base: PathBuf,
    occupied: HashSet<OsString>,
    ignores_case: bool,
}

impl WorkFolders {
    fn from_fact(
        base: PathBuf,
        fact: gitterm_core::remote::protocol::v6::FolderFact,
    ) -> Option<Self> {
        if !fact.entries_known {
            return None;
        }
        // No lookup is needed when the parent does not exist.
        let ignores_case = match fact.is_directory {
            Some(false) => false,
            Some(true) => fact.ignores_case?,
            None => return None,
        };
        let occupied = fact
            .entries
            .into_iter()
            .map(|name| {
                let name = OsString::from_vec(name);
                if ignores_case {
                    name.to_ascii_lowercase()
                } else {
                    name
                }
            })
            .collect();
        Some(Self {
            base,
            occupied,
            ignores_case,
        })
    }

    fn next_path(&self, name: &str) -> Option<PathBuf> {
        let name = validate_work_name(name).ok()?;
        work_folder_candidates(&self.base, &name).find(|dir| {
            dir.file_name().is_some_and(|name| {
                if self.ignores_case {
                    !self.occupied.contains(&name.to_ascii_lowercase())
                } else {
                    !self.occupied.contains(name)
                }
            })
        })
    }
}

type RowAction = (&'static str, WorkspaceSheetOutcome);

struct DuplicateRow<'a> {
    name: &'a str,
    status: &'a str,
    action: Option<RowAction>,
}

pub struct WorkspaceSheet {
    pub(crate) mode: Mode,
    sheet: NewWorkSheet,
    existing: Vec<ExistingWork>,
    targets:
        Option<std::collections::HashMap<(String, String, String), Option<crate::WorkspaceId>>>,
    remote_groups: Vec<RemoteGroup>,
    scroll: gpui::ScrollHandle,
    scroll_to_remote: Option<String>,
    home: Option<PathBuf>,
    name: Entity<InputState>,
    decisions: Entity<SelectState<Vec<DecisionsChoice>>>,
    decisions_expanded: bool,
    work_folders: Option<WorkFolders>,
    checking_work_folders: bool,
    picking_folder: bool,
    creating: bool,
    show_done: bool,
    pub(crate) recent_task: Option<gpui::Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<WorkspaceSheetOutcome> for WorkspaceSheet {}

impl WorkspaceSheet {
    pub(crate) fn new(
        mode: Mode,
        sheet: NewWorkSheet,
        existing: Vec<ExistingWork>,
        home: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let name = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder(mode.placeholder());
            input.set_value(sheet.name.clone(), window, cx);
            input.focus(window, cx);
            input
        });
        let choices = decisions_choices(&sheet, home.as_deref());
        let selected = choices
            .iter()
            .position(|choice| choice.dir == sheet.decisions_repo);
        let decisions = cx.new(|cx| {
            SelectState::new(
                choices,
                selected.map(|row| IndexPath::default().row(row)),
                window,
                cx,
            )
        });
        let subscriptions = vec![
            cx.subscribe_in(&name, window, |this, input, event, _, cx| match event {
                InputEvent::Change => {
                    let name = input.read(cx).value().to_string();
                    // GPUI can emit Change after Enter without changing the text.
                    // Keep a validation error until the user actually edits it.
                    if this.sheet.name != name {
                        this.sheet.name = name;
                        this.sheet.error = None;
                        cx.notify();
                    }
                }
                InputEvent::PressEnter { .. } => this.enter(cx),
                _ => {}
            }),
            cx.subscribe(&decisions, |this, _, event, cx| {
                let SelectEvent::Confirm(dir) = event;
                this.sheet.decisions_repo = dir.clone().flatten();
                this.sheet.error = None;
                cx.notify();
            }),
        ];
        Self {
            mode,
            sheet,
            existing,
            targets: None,
            remote_groups: vec![],
            scroll: gpui::ScrollHandle::new(),
            scroll_to_remote: None,
            home,
            name,
            decisions,
            decisions_expanded: false,
            work_folders: None,
            checking_work_folders: false,
            picking_folder: false,
            creating: false,
            show_done: false,
            recent_task: None,
            _subscriptions: subscriptions,
        }
    }

    pub(crate) fn update_recent(&mut self, recent: Vec<PathBuf>, cx: &mut Context<Self>) {
        if self.sheet.recent != recent {
            self.sheet.recent = recent;
            if self.mode == Mode::New {
                cx.notify();
            }
        }
    }

    /// The host supplies recent repos through `update_recent`.
    pub(crate) fn load_work_folders(&mut self, cx: &mut Context<Self>) {
        self.checking_work_folders = true;
        let Some(base) = self.home.as_ref().map(|home| home.join("Work")) else {
            return;
        };
        let Ok(query) = crate::content::client::FolderQuery::for_app(cx) else {
            return;
        };
        #[cfg(test)]
        if let crate::content::client::FolderQuery::Fixture(fixture) = &query {
            self.work_folders = fixture
                .read(vec![base.clone()], Some(base.clone()))
                .remove(&base)
                .and_then(|row| WorkFolders::from_fact(base, row));
            return;
        }
        cx.spawn(async move |sheet, cx| {
            let folders = query
                .read(vec![base.clone()], Some(base.clone()))
                .await
                .ok()
                .and_then(|mut rows| rows.remove(&base))
                .and_then(|row| WorkFolders::from_fact(base, row));
            _ = sheet.update(cx, |sheet, cx| {
                let visible_change =
                    folders.is_some() && validate_work_name(&sheet.sheet.name).is_ok();
                sheet.work_folders = folders;
                if sheet.mode == Mode::New && visible_change {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn creation_blocked(&self) -> bool {
        self.checking_work_folders
            && validate_work_name(&self.sheet.name).is_ok()
            && self.folder_preview().is_none()
    }

    fn switch_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        self.mode = match self.mode {
            Mode::New => Mode::Open,
            Mode::Open => Mode::New,
        };
        self.sheet.error = None;
        self.name.update(cx, |input, cx| {
            input.set_placeholder(self.mode.placeholder(), window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub(crate) fn existing(&self) -> &[ExistingWork] {
        &self.existing
    }

    pub(crate) fn set_remote_groups(&mut self, groups: Vec<RemoteGroup>, cx: &mut Context<Self>) {
        if self.remote_groups != groups {
            self.remote_groups = groups;
            cx.notify();
        }
    }

    pub(crate) fn scroll_to_remote(&mut self, id: String, cx: &mut Context<Self>) {
        self.scroll_to_remote = Some(id);
        cx.notify();
    }

    fn remote_outcome(&mut self, outcome: WorkspaceSheetOutcome, cx: &mut Context<Self>) {
        if !self.busy() {
            if matches!(outcome, WorkspaceSheetOutcome::BrowseRemote { .. }) {
                self.picking_folder = true;
            }
            cx.emit(outcome);
            cx.notify();
        }
    }

    fn matching_remote_rows<'a>(&self, group: &'a RemoteGroup) -> Vec<&'a RemoteRow> {
        let query = self
            .sheet
            .name
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        group
            .rows
            .iter()
            .filter(|row| row.name.to_lowercase().contains(&query))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn remote_groups_for_test(&self) -> &[RemoteGroup] {
        &self.remote_groups
    }

    #[cfg(test)]
    pub(crate) fn search_for_test(
        &mut self,
        query: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.name.update(cx, |input, cx| {
            input.replace_all(query.to_owned(), window, cx)
        });
    }

    #[cfg(test)]
    pub(crate) fn matching_counts_for_test(&self) -> (usize, Vec<usize>) {
        (
            self.matching_work().len(),
            self.remote_groups
                .iter()
                .map(|g| self.matching_remote_rows(g).len())
                .collect(),
        )
    }

    /// Read-only draft for the host; the emitted Create also carries its name.
    pub fn draft(&self) -> &NewWorkSheet {
        &self.sheet
    }

    pub fn show_error(&mut self, error: String, cx: &mut Context<Self>) {
        self.sheet.error = Some(error);
        cx.notify();
    }

    pub(crate) fn begin_create(&mut self, cx: &mut Context<Self>) {
        self.creating = true;
        self.sheet.error = None;
        cx.notify();
    }

    pub(crate) fn create_failed(&mut self, error: String, cx: &mut Context<Self>) {
        self.creating = false;
        self.show_error(error, cx);
    }

    fn busy(&self) -> bool {
        self.picking_folder || self.creating
    }

    /// Call with None when the picker is cancelled. The original draft survives.
    pub fn folder_picker_finished(
        &mut self,
        dir: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.picking_folder = false;
        if let Some(dir) = dir {
            self.add_repo(dir, window, cx);
        }
        self.name.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    fn sync_decisions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let choices = decisions_choices(&self.sheet, self.home.as_deref());
        self.decisions.update(cx, |select, cx| {
            select.set_items(choices, window, cx);
            select.set_selected_value(&self.sheet.decisions_repo, window, cx);
        });
    }

    fn add_repo(&mut self, dir: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.sheet.use_picked_folder(dir);
        self.sync_decisions(window, cx);
        cx.notify();
    }

    fn remove_repo(&mut self, dir: &Path, window: &mut Window, cx: &mut Context<Self>) {
        self.sheet.remove_repo(dir);
        if self.sheet.repos.is_empty() {
            self.decisions_expanded = false;
        }
        self.sync_decisions(window, cx);
        cx.notify();
    }

    fn enter(&mut self, cx: &mut Context<Self>) {
        if self.mode != Mode::New || self.busy() {
            return;
        }
        self.sheet.name = self.name.read(cx).value().to_string();
        let duplicates = self.duplicate_work();
        if duplicates.is_empty() {
            self.submit(cx);
        } else if let Some((_, outcome)) = duplicates.into_iter().find_map(|row| row.action) {
            cx.emit(outcome);
        }
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        if self.mode != Mode::New || self.busy() {
            return;
        }
        self.sheet.name = self.name.read(cx).value().to_string();
        match self.sheet.validate() {
            Ok((name, start)) if !self.creation_blocked() => {
                cx.emit(WorkspaceSheetOutcome::Create { name, start });
            }
            Ok(_) => {}
            Err(error) => self.show_error(error, cx),
        }
    }

    pub(crate) fn cancel(&mut self, cx: &mut Context<Self>) {
        if !self.busy() {
            cx.emit(WorkspaceSheetOutcome::Cancel);
        }
    }

    fn browse(&mut self, cx: &mut Context<Self>) {
        if !self.busy() {
            self.picking_folder = true;
            cx.emit(WorkspaceSheetOutcome::PickFolder {
                purpose: FolderPickerPurpose::NewWork,
            });
            cx.notify();
        }
    }

    pub(crate) fn set_workspace_targets(
        &mut self,
        rows: impl Iterator<Item = (String, String, String, crate::WorkspaceId)>,
    ) {
        let mut targets = std::collections::HashMap::new();
        for (machine, name, dir, id) in rows {
            targets
                .entry((machine, name, dir))
                .and_modify(|existing| *existing = None)
                .or_insert(Some(id));
        }
        self.targets = Some(targets);
    }

    fn existing_outcome(&self, machine: &str, id: ExistingWorkAction) -> WorkspaceSheetOutcome {
        use ExistingWorkAction::{Reopen, Resume};
        if let Some(targets) = &self.targets
            && let Resume(key) | Reopen(key) = &id
        {
            return match targets.get(&(machine.to_owned(), key.name.clone(), key.dir.clone())) {
                Some(Some(workspace)) => WorkspaceSheetOutcome::OpenSaved {
                    workspace: *workspace,
                    reopen: matches!(id, Reopen(_)),
                },
                Some(None) => WorkspaceSheetOutcome::AmbiguousWorkspace,
                None => WorkspaceSheetOutcome::OpenExisting { id },
            };
        }
        WorkspaceSheetOutcome::OpenExisting { id }
    }

    fn duplicate_work(&self) -> Vec<DuplicateRow<'_>> {
        if self.sheet.name.trim().is_empty() {
            return vec![];
        }
        let query = WorkNameMatch::new(&self.sheet.name);
        let mut rows = self
            .existing
            .iter()
            .filter(|item| query.matches(&item.name))
            .map(|item| DuplicateRow {
                name: &item.name,
                status: item.status.label(),
                action: item.action.as_ref().map(|id| {
                    (
                        existing_label(id, "Switch to it"),
                        self.existing_outcome(&item.machine, id.clone()),
                    )
                }),
            })
            .collect::<Vec<_>>();
        // Saved remote rows are already in existing; host-only rows have no saved identity.
        for group in &self.remote_groups {
            for row in &group.rows {
                if let RemoteRowAction::OpenHost(key) = &row.action
                    && query.matches(&row.name)
                {
                    rows.push(DuplicateRow {
                        name: &row.name,
                        status: &row.status,
                        action: Some(("Open", host_outcome(group, key))),
                    });
                }
            }
        }
        rows
    }

    fn create_label(&self, duplicate: bool) -> &'static str {
        if self.creating {
            "Creating…"
        } else if duplicate {
            "Create another"
        } else {
            "Create workspace"
        }
    }

    fn folder_preview(&self) -> Option<PathBuf> {
        self.work_folders.as_ref()?.next_path(&self.sheet.name)
    }

    fn matching_work(&self) -> Vec<&ExistingWork> {
        existing_work_matches(&self.existing, &self.sheet.name)
            .into_iter()
            .filter(|item| item.machine == gitterm_core::workspace::LOCAL_GROUP)
            .filter(|item| self.show_done || item.status != ExistingWorkStatus::Done)
            .collect()
    }
}

impl Focusable for WorkspaceSheet {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.name.focus_handle(cx)
    }
}

impl WorkspaceSheet {
    fn open_list(
        &mut self,
        style: SheetStyle,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let SheetStyle {
            p,
            small,
            muted,
            button_border,
        } = style;
        let hint = |text: &str| sheet_hint(text.to_owned(), small, muted);
        let matches = self.matching_work();
        let mut rows = div()
            .id("workspace-sheet-list")
            .debug_selector(|| "workspace-sheet-list".into())
            .flex()
            .flex_col()
            .gap(px(4.))
            .min_h_0()
            .max_h(px(240.))
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .flex_shrink_0()
                    .child(hint("THIS MAC"))
                    .child(
                        sheet_button(
                            "show-done",
                            if self.show_done {
                                "Hide done"
                            } else {
                                "Show done"
                            },
                            small,
                        )
                        .debug_selector(|| "workspace-sheet-show-done".into())
                        .ghost()
                        .disabled(self.busy())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_done = !this.show_done;
                            cx.notify();
                        })),
                    ),
            );
        if matches.is_empty() {
            rows = rows.child(hint("No matching workspaces"));
        }
        let mut child_index = 1 + matches.len().max(1);
        for (index, item) in matches.into_iter().enumerate() {
            let mut row = div()
                .flex()
                .flex_shrink_0()
                .items_center()
                .gap(px(8.))
                .py(px(4.))
                .px(px(8.))
                .bg(rgb(p.base))
                .rounded(px(6.))
                .child(div().flex_1().min_w_0().truncate().child(item.name.clone()))
                .child(
                    div()
                        .text_size(px(small - 1.))
                        .text_color(rgb(muted))
                        .child(item.status.label()),
                );
            if let Some(id) = &item.action {
                let label = existing_label(id, "Switch");
                let outcome = self.existing_outcome(&item.machine, id.clone());
                row = row.child(
                    sheet_button(("existing-work", index), label, small)
                        .debug_selector(|| format!("workspace-sheet-existing-{index}"))
                        .h(px(control_height(20., small)))
                        .px(px(10.))
                        .outline()
                        .border_color(rgb(button_border))
                        .disabled(self.busy())
                        .on_click(cx.listener(move |_, _, _, cx| cx.emit(outcome.clone()))),
                );
            }
            rows = rows.child(row);
        }
        for (group_index, group) in self.remote_groups.iter().enumerate() {
            if self.scroll_to_remote.as_deref() == Some(&group.id) {
                self.scroll.scroll_to_top_of_item(child_index);
                self.scroll_to_remote = None;
            }
            rows = rows.child(
                div()
                    .debug_selector(move || format!("workspace-sheet-remote-{group_index}"))
                    .flex_shrink_0()
                    .pt(px(8.))
                    .child(hint(&format!(
                        "{} ● {}",
                        group.name.to_uppercase(),
                        group.status
                    ))),
            );
            child_index += 1;
            for (index, row) in self.matching_remote_rows(group).into_iter().enumerate() {
                let (label, outcome) = match &row.action {
                    RemoteRowAction::Existing(id) => (
                        existing_label(id, "Switch"),
                        self.existing_outcome(&format!("agent:{}", group.id), id.clone()),
                    ),
                    RemoteRowAction::OpenHost(name) => ("Open", host_outcome(group, name)),
                };
                rows = rows.child(
                    div()
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(8.))
                        .py(px(4.))
                        .px(px(8.))
                        .bg(rgb(p.base))
                        .rounded(px(6.))
                        .child(div().flex_1().min_w_0().truncate().child(row.name.clone()))
                        .child(
                            div()
                                .text_size(px(small - 1.))
                                .text_color(rgb(muted))
                                .child(row.status.clone()),
                        )
                        .child(
                            sheet_button(
                                format!("remote-work-{group_index}-{index}"),
                                label,
                                small,
                            )
                            .debug_selector(move || {
                                format!("workspace-sheet-remote-{group_index}-row-{index}")
                            })
                            .h(px(control_height(20., small)))
                            .px(px(10.))
                            .outline()
                            .border_color(rgb(button_border))
                            .disabled(
                                self.busy()
                                    || (!group.browse
                                        && matches!(row.action, RemoteRowAction::OpenHost(_))),
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| this.remote_outcome(outcome.clone(), cx),
                            )),
                        ),
                );
                child_index += 1;
            }
            if group.browse {
                let id = group.id.clone();
                rows = rows.child(
                    sheet_button(
                        format!("browse-remote-{group_index}"),
                        format!("Browse folders on {}…", group.name),
                        small,
                    )
                    .debug_selector(move || format!("workspace-sheet-browse-{group_index}"))
                    .ghost()
                    .disabled(self.busy())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.remote_outcome(
                            WorkspaceSheetOutcome::BrowseRemote {
                                remote_id: id.clone(),
                            },
                            cx,
                        )
                    })),
                );
                child_index += 1;
            }
        }
        rows
    }

    fn new_form(
        &self,
        duplicates: Vec<DuplicateRow<'_>>,
        style: SheetStyle,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let SheetStyle {
            p,
            small,
            muted,
            button_border,
        } = style;
        let mut form = div()
            .id("workspace-sheet-new-form")
            .debug_selector(|| "workspace-sheet-new-form".into())
            .flex()
            .flex_col()
            .gap(px(10.))
            .min_h_0()
            .overflow_y_scroll();
        if let Some(path) = self.folder_preview() {
            form = form.child(
                sheet_hint(
                    format!("Folder: {}", shown(&path, self.home.as_deref())),
                    small,
                    muted,
                )
                .debug_selector(|| "workspace-sheet-folder".into())
                .truncate(),
            );
        }
        for (index, row) in duplicates.into_iter().enumerate() {
            let mut details = div()
                .flex()
                .flex_1()
                .flex_col()
                .min_w_0()
                .child(
                    div()
                        .truncate()
                        .child(format!("You already have “{}”", row.name)),
                )
                .child(sheet_hint(row.status.to_owned(), small - 1., muted).truncate());
            if let Some((label, outcome)) = row.action {
                details = details.pr(px(8.));
                form = form.child(
                    div()
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .p(px(6.))
                        .rounded(px(6.))
                        .bg(rgb(p.base))
                        .child(details)
                        .child(
                            sheet_button(("duplicate-work", index), label, small)
                                .debug_selector(move || {
                                    format!("workspace-sheet-duplicate-{index}")
                                })
                                .accessibility_label(format!(
                                    "{label} · {} · {}",
                                    row.name, row.status
                                ))
                                .primary()
                                .disabled(self.busy())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.remote_outcome(outcome.clone(), cx);
                                })),
                        ),
                );
            } else {
                form = form.child(details.flex_none());
            }
        }
        let recent = self.sheet.recent_shortcuts();
        let choices = recent
            .iter()
            .chain(self.sheet.repos.iter().filter(|dir| !recent.contains(dir)));
        let mut repos = div().flex().flex_wrap().gap(px(6.));
        for (index, dir) in choices.enumerate() {
            let picked = self.sheet.repos.contains(dir);
            let name = repo_name(dir);
            let label = if picked {
                format!("✓ {name}")
            } else {
                name.clone()
            };
            let dir = dir.clone();
            repos = repos.child(
                sheet_button(("repo-choice", index), label, small)
                    .debug_selector(move || format!("workspace-sheet-recent-{index}"))
                    .accessibility_label(name)
                    .outline()
                    .border_color(rgb(button_border))
                    .rounded(px(12.))
                    .h(px(control_height(24., small)))
                    .selected(picked)
                    .toggled(picked)
                    .tooltip(dir.display().to_string())
                    .disabled(self.busy())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if this.sheet.repos.contains(&dir) {
                            this.remove_repo(&dir, window, cx);
                        } else {
                            this.add_repo(dir.clone(), window, cx);
                        }
                    })),
            );
        }
        form = form.child(
            div()
                .flex()
                .flex_col()
                .flex_shrink_0()
                .gap(px(6.))
                .child(sheet_hint(
                    "Repos (optional). Click to add.",
                    small,
                    p.muted,
                ))
                .child(
                    repos.child(
                        sheet_button("add-repo", "Other folder…", small)
                            .debug_selector(|| "workspace-sheet-add-repo".into())
                            .h(px(control_height(24., small)))
                            .outline()
                            .border_color(rgb(button_border))
                            .disabled(self.busy())
                            .on_click(cx.listener(|this, _, _, cx| this.browse(cx))),
                    ),
                ),
        );
        if !self.sheet.repos.is_empty() {
            let summary = self.sheet.decisions_repo.as_deref().map_or_else(
                || "Team decisions: None".to_owned(),
                |dir| format!("Team decisions go to {}", repo_name(dir)),
            );
            form = form.child(
                div()
                    .flex()
                    .items_center()
                    .flex_shrink_0()
                    .gap(px(4.))
                    .child(
                        sheet_hint(summary, small, p.muted)
                            .flex_shrink_1()
                            .min_w_0()
                            .truncate(),
                    )
                    .child(
                        sheet_button("change-decisions", "Change", small)
                            .debug_selector(|| "workspace-sheet-change-decisions".into())
                            .accessibility_label("Change team decisions")
                            .link()
                            .disabled(self.busy())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.decisions_expanded = !this.decisions_expanded;
                                cx.notify();
                            })),
                    ),
            );
            if self.decisions_expanded {
                form = form.child(
                    div()
                        .debug_selector(|| "workspace-sheet-decisions".into())
                        .flex_shrink_0()
                        .child(
                            Select::new(&self.decisions)
                                .accessibility_label("Team decisions go to:")
                                .small()
                                .text_size(px(small))
                                .h(px(control_height(28., small)))
                                .w_full()
                                .disabled(self.busy()),
                        ),
                );
            }
        }
        form
    }
}

#[derive(Clone, Copy)]
struct SheetStyle {
    p: Palette,
    small: f32,
    muted: u32,
    button_border: u32,
}

impl Render for WorkspaceSheet {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::current(cx);
        let font = theme::font_sizes(cx).ui;
        let small = font - 1.;
        let dark = p.base == 0x1e1e2e;
        let style = SheetStyle {
            p,
            small,
            muted: if dark { 0x9399b2 } else { 0x7c7f93 },
            button_border: if dark { 0x6c7086 } else { 0x9ca0b0 },
        };
        let border = if dark { 0x45475a } else { 0xccd0da };
        let mut card = div()
            .debug_selector(|| "workspace-sheet-card".into())
            .flex()
            .flex_col()
            .gap(px(10.))
            .w(px(568.))
            .max_w_full()
            .max_h_full()
            // GPUI includes the border in layout; Iced draws it inside.
            .p(px(19.))
            .px(px(23.))
            .rounded(px(8.))
            .border_1()
            .border_color(rgb(border))
            .bg(rgb(p.mantle))
            .text_size(px(small))
            .line_height(gpui::relative(1.3))
            .text_color(rgb(p.text))
            .child(
                div()
                    .debug_selector(|| "workspace-sheet-title".into())
                    .flex_shrink_0()
                    .text_size(px(font))
                    .child(self.mode.title()),
            );
        let is_new = self.mode == Mode::New;
        if is_new {
            card = card.child(sheet_hint("Name", small, p.muted));
        }
        card = card.child(
            div()
                .debug_selector(|| "workspace-sheet-name".into())
                .flex_shrink_0()
                .child(
                    Input::new(&self.name)
                        .aria_label(if is_new {
                            "Name"
                        } else {
                            self.mode.placeholder()
                        })
                        .small()
                        .text_size(px(small))
                        .line_height(gpui::relative(1.3))
                        .h(px(control_height(28., small)))
                        .px(px(7.))
                        .bg(rgb(p.base))
                        .disabled(self.busy()),
                ),
        );
        let cancel = sheet_button("cancel-workspace", "Cancel", small)
            .debug_selector(|| "workspace-sheet-cancel".into())
            .outline()
            .border_color(rgb(style.button_border))
            .disabled(self.busy())
            .on_click(cx.listener(|this, _, _, cx| this.cancel(cx)));
        let switch = sheet_button(
            "switch-workspace-mode",
            if is_new {
                "Open a workspace…"
            } else {
                "New workspace…"
            },
            small,
        )
        .debug_selector(|| "workspace-sheet-switch-mode".into())
        .disabled(self.busy())
        .on_click(cx.listener(|this, _, window, cx| this.switch_mode(window, cx)));
        let actions = div().flex().flex_wrap().flex_shrink_0().gap(px(8.));
        let error = self.sheet.error.as_ref().map(|error| {
            div()
                .flex_shrink_0()
                .text_color(rgb(p.red))
                .child(error.clone())
        });
        if is_new {
            let duplicates = self.duplicate_work();
            let duplicate = !duplicates.is_empty();
            let create = sheet_button("create-workspace", self.create_label(duplicate), small)
                .debug_selector(|| "workspace-sheet-create".into())
                .disabled(
                    self.sheet.name.trim().is_empty() || self.busy() || self.creation_blocked(),
                )
                .on_click(cx.listener(|this, _, _, cx| this.submit(cx)));
            let create = if duplicate && !self.creating {
                create.outline().border_color(rgb(style.button_border))
            } else {
                create.primary()
            };
            card = card
                .child(self.new_form(duplicates, style, cx))
                .children(error)
                .child(actions.justify_end().child(cancel).child(create))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(4.))
                        .border_t_1()
                        .border_color(rgb(border))
                        .pt(px(4.))
                        .child(sheet_hint(
                            "Looking for one you already have?",
                            small,
                            p.muted,
                        ))
                        .child(switch.link()),
                );
        } else {
            card = card.child(self.open_list(style, cx)).children(error).child(
                actions
                    .justify_between()
                    .child(switch.outline().border_color(rgb(style.button_border)))
                    .child(cancel),
            );
        }

        div()
            .id("workspace-sheet")
            .occlude()
            .track_focus(&self.focus_handle(cx))
            .absolute()
            .inset_0()
            .p(px(8.))
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(if p.base == 0x1e1e2e {
                0x11111bcc
            } else {
                0xdce0e8cc
            }))
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" && !this.picking_folder {
                    this.cancel(cx);
                    cx.stop_propagation();
                }
            }))
            .child(card)
    }
}

fn host_outcome(group: &RemoteGroup, key: &str) -> WorkspaceSheetOutcome {
    WorkspaceSheetOutcome::OpenHost {
        remote_id: group.id.clone(),
        name: key.to_owned(),
    }
}

fn existing_label(action: &ExistingWorkAction, switch_label: &'static str) -> &'static str {
    match action {
        ExistingWorkAction::Switch(_) => switch_label,
        ExistingWorkAction::Resume(_) => "Resume",
        ExistingWorkAction::Reopen(_) => "Reopen",
    }
}

fn sheet_hint(text: impl Into<SharedString>, small: f32, color: u32) -> gpui::Div {
    div()
        .flex_shrink_0()
        .text_size(px(small))
        .text_color(rgb(color))
        .child(text.into())
}

fn control_height(minimum: f32, font: f32) -> f32 {
    minimum.max((font * 1.3 + 6.).ceil())
}

fn sheet_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    small: f32,
) -> Button {
    let label = label.into();
    // Native button labels have their own rem-based size; Iced uses ui_font_small.
    Button::new(id)
        .accessibility_label(label.clone())
        .child(div().min_w_0().truncate().text_size(px(small)).child(label))
        .small()
        .max_w_full()
        .h(px(control_height(28., small)))
        .px(px(12.))
        .rounded(px(6.))
}

fn decisions_choices(sheet: &NewWorkSheet, home: Option<&Path>) -> Vec<DecisionsChoice> {
    let mut choices = vec![DecisionsChoice {
        dir: None,
        label: "None".into(),
    }];
    choices.extend(sheet.repos.iter().map(|dir| DecisionsChoice {
        dir: Some(dir.clone()),
        label: format!("{} · {}", repo_name(dir), shown(dir, home)).into(),
    }));
    choices
}

fn shown(dir: &Path, home: Option<&Path>) -> String {
    match home
        .filter(|home| !home.as_os_str().is_empty())
        .and_then(|home| dir.strip_prefix(home).ok())
    {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~/{}", rest.display()),
        None => dir.display().to_string(),
    }
}

#[cfg(test)]
#[path = "workspace_sheet_tests.rs"]
mod tests;
