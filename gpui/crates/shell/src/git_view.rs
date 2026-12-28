//! Iced's Git sidebar: pinned mode/selection controls, independently scrolling rows.
use crate::{
    data::{ChangedFile, GitStatus, ShellData, WorkspaceId},
    repo_client,
    theme::Palette,
};
use gitterm_core::remote::protocol::v6 as pb;
use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_component::{
    Disableable, Selectable,
    button::{Button, ButtonVariants},
};
use std::{path::PathBuf, rc::Rc};

#[cfg(test)]
#[path = "git_view_tests.rs"]
mod tests;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Mode {
    #[default]
    Changes,
    Worktrees,
}

/// Worktree operations stay with the host, alongside task/session ownership.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum GitAction {
    BackToWork,
    OpenWorktree(PathBuf),
    AdoptWorktree(PathBuf),
    RemoveWorktree { path: PathBuf, force: bool },
    EditFile(PathBuf),
}
impl EventEmitter<GitAction> for GitView {}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Selection {
    Worktree(PathBuf),
    Branch(String),
}

type TabSelection = (Mode, Option<Selection>, Option<(String, bool)>);

pub(crate) struct GitView {
    workspace: WorkspaceId,
    data: Rc<dyn ShellData>,
    mode: Mode,
    selected: Option<Selection>,
    selected_file: Option<(String, bool)>,
    snapshot: Option<Snapshot>,
    loading: bool,
    visible: bool,
    watch: Option<((PathBuf, u64), repo_client::Watch, Task<()>)>,
    revision: Option<u64>,
    #[cfg(test)]
    pub(crate) agent_stream_id: Option<String>,
    operations: std::collections::HashMap<PathBuf, WorktreeOperation>,
    session: Option<crate::data::SessionId>,
    selections: std::collections::HashMap<Option<crate::data::SessionId>, TabSelection>,
}
impl GitView {
    pub(crate) fn new(
        workspace: WorkspaceId,
        data: Rc<dyn ShellData>,
        cx: &mut Context<Self>,
    ) -> Self {
        if let Some(owner) = data.local_owner() {
            cx.observe(&owner, |this, _, cx| {
                this.sync_session(cx);
                cx.notify();
            })
            .detach();
        }
        Self {
            workspace,
            data,
            mode: Mode::Changes,
            selected: None,
            selected_file: None,
            snapshot: None,
            loading: false,
            visible: false,
            watch: None,
            revision: None,
            #[cfg(test)]
            agent_stream_id: None,
            operations: Default::default(),
            session: None,
            selections: Default::default(),
        }
    }
    fn sync_session(&mut self, cx: &mut Context<Self>) {
        let session = self.data.local_owner().and_then(|owner| {
            owner
                .read(cx)
                .model
                .active_sessions
                .get(&self.workspace)
                .copied()
        });
        if session == self.session {
            return;
        }
        self.selections.insert(
            self.session,
            (self.mode, self.selected.clone(), self.selected_file.clone()),
        );
        self.session = session;
        let (mode, selected, file) = self.selections.get(&session).cloned().unwrap_or_default();
        self.mode = mode;
        self.selected = selected;
        self.selected_file = file;
        self.sync_worktrees(cx);
    }
    fn root(&self, cx: &App) -> Option<PathBuf> {
        if let Some(owner) = self.data.local_owner() {
            return owner
                .read(cx)
                .model
                .workspaces
                .iter()
                .find(|w| w.id == self.workspace)
                .map(|w| {
                    if self.mode == Mode::Worktrees {
                        w.folder.clone()
                    } else {
                        w.root.clone()
                    }
                });
        }
        self.data.terminal_cwd(self.workspace, cx)
    }
    pub(crate) fn show_changes(&mut self, cx: &mut Context<Self>) {
        self.sync_session(cx);
        self.set_mode(Mode::Changes, cx);
    }

    #[cfg(test)]
    pub(crate) fn changes_selected(&self) -> bool {
        self.mode == Mode::Changes
    }

    #[cfg(test)]
    pub(crate) fn show_worktrees_for_test(&mut self, cx: &mut Context<Self>) {
        self.set_mode(Mode::Worktrees, cx);
    }

    #[cfg(test)]
    pub(crate) fn has_worktree_feed(&self) -> bool {
        self.watch.is_some()
    }

    #[cfg(test)]
    pub(crate) fn available_worktree_for_test(&self, path: &std::path::Path) -> bool {
        self.has_worktree(path)
    }

    fn set_mode(&mut self, mode: Mode, cx: &mut Context<Self>) {
        if self.mode != mode {
            self.mode = mode;
            self.sync_worktrees(cx);
            cx.notify();
        }
    }
    pub(crate) fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        self.visible = visible;
        if visible || self.watch.is_some() {
            self.sync_worktrees(cx);
        }
    }

    fn sync_worktrees(&mut self, cx: &mut Context<Self>) {
        let root = (self.mode == Mode::Worktrees && self.visible)
            .then(|| self.root(cx))
            .flatten();
        let owner = self.data.local_owner();
        let owner = owner.as_ref().map(|owner| owner.read(cx));
        let key = root.zip(owner.map(|owner| owner.repo_scope_generation));
        if self.watch.as_ref().map(|(key, _, _)| key) == key.as_ref() {
            return;
        }
        self.watch = None;
        self.revision = None;
        self.loading = false;
        let Some((root, scope_generation)) = key else {
            return;
        };
        let Some(owner) = owner else {
            return;
        };
        let Some(runtime) = owner.repo_executor() else {
            return;
        };
        let scope = match owner.repo_scope(self.workspace, cx) {
            Ok(scope) => scope,
            Err(error) => {
                self.unavailable_worktrees(&root, error, cx);
                return;
            }
        };
        if self
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.root != root)
        {
            self.snapshot = None;
        }
        let (watch, mut incoming) = repo_client::Watch::start(
            runtime.handle(),
            scope,
            root.to_string_lossy().into_owned(),
            vec![pb::RepoField::Status, pb::RepoField::Worktrees],
            false,
        );
        let requested = root.clone();
        let delivery = cx.spawn(async move |view, cx| {
            while let Some(update) = incoming.recv().await {
                if view
                    .update(cx, |view, cx| view.worktree_update(&requested, update, cx))
                    .is_err()
                {
                    break;
                }
            }
        });
        self.loading = true;
        self.watch = Some(((root, scope_generation), watch, delivery));
    }

    fn unavailable_worktrees(
        &mut self,
        root: &std::path::Path,
        detail: String,
        cx: &mut Context<Self>,
    ) {
        self.revision = None;
        self.loading = false;
        let old = self.snapshot.take().filter(|old| old.root == root);
        self.snapshot = Some(match old {
            Some(mut old) => {
                old.error = Some(if old.worktrees.is_empty() {
                    detail
                } else {
                    format!("Stale · {detail}")
                });
                old
            }
            None => Snapshot {
                root: root.to_path_buf(),
                error: Some(detail),
                ..Default::default()
            },
        });
        cx.notify();
    }

    fn worktree_update(
        &mut self,
        root: &std::path::Path,
        update: repo_client::Update,
        cx: &mut Context<Self>,
    ) {
        if self
            .watch
            .as_ref()
            .is_none_or(|((watching, _), _, _)| watching != root)
        {
            return;
        }
        let event = match update {
            repo_client::Update::Unavailable { detail, .. } => {
                self.unavailable_worktrees(root, detail, cx);
                return;
            }
            repo_client::Update::Event(event) => event,
        };
        #[cfg(test)]
        {
            self.agent_stream_id = Some(event.stream_id.clone());
        }
        let mut ready = self.revision.is_some();
        let changed = match event.update {
            Some(pb::repo_checkout_event::Update::Snapshot(snapshot)) => {
                if let Some(rows) = snapshot.worktrees {
                    if let Some(error) = rows.error {
                        self.unavailable_worktrees(root, error, cx);
                        return;
                    }
                    ready = true;
                    let next = Snapshot::from_repo(root.to_path_buf(), rows);
                    let changed = self.snapshot.as_ref() != Some(&next) || self.loading;
                    self.snapshot = Some(next);
                    self.loading = false;
                    changed
                } else {
                    false
                }
            }
            Some(pb::repo_checkout_event::Update::Delta(delta)) => {
                let Some(rows) = delta.worktrees else {
                    self.revision = ready.then_some(event.revision);
                    return;
                };
                if let Some(error) = rows.error {
                    self.unavailable_worktrees(root, error, cx);
                    return;
                }
                self.snapshot.as_mut().is_some_and(|snapshot| {
                    snapshot.apply_delta(rows);
                    ready = true;
                    true
                })
            }
            None => false,
        };
        self.revision = ready.then_some(event.revision);
        if changed {
            cx.notify();
        }
    }

    fn has_worktree(&self, path: &std::path::Path) -> bool {
        self.revision.is_some()
            && self.snapshot.as_ref().is_some_and(|snapshot| {
                snapshot.error.is_none()
                    && snapshot
                        .worktrees
                        .iter()
                        .any(|row| row.path == path && row.available && !row.prunable)
            })
    }
    fn open_file(&mut self, file: ChangedFile, cx: &mut Context<Self>) {
        self.selected_file = Some((file.path.clone(), file.staged));
        if let Some(owner) = self.data.local_owner() {
            owner.update(cx, |owner, cx| {
                owner.open_changed_file(self.workspace, file, cx);
            });
        }
        cx.notify();
    }
    fn selection_panel(&self, snapshot: &Snapshot, cx: &Context<Self>) -> Option<Div> {
        let p = Palette::current(cx);
        let mut panel = div()
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .bg(rgb(p.base))
            .border_1()
            .border_color(rgb(p.border))
            .rounded_md();
        let mut actions = div().flex().gap_1();
        match self.selected.as_ref()? {
            Selection::Worktree(path) => {
                let row = snapshot.worktrees.iter().find(|row| &row.path == path)?;
                panel = panel
                    .child(
                        div()
                            .text_size(px(10.))
                            .text_color(rgb(p.muted))
                            .child("Selected worktree"),
                    )
                    .child(row.label())
                    .child(div().text_color(rgb(p.subtext0)).child(compact_path(path)));
                if row.available && !row.prunable {
                    actions = actions.child(self.open_button(path, cx));
                } else {
                    actions = actions.child("Unavailable");
                }
                let managed = managed_task(path, cx);
                let op = self.operations.get(path);
                if let Some(task) = &managed {
                    panel = panel.child(format!(
                        "task: {}",
                        task.issue
                            .as_ref()
                            .map(|i| i.key.as_str())
                            .unwrap_or(&task.title)
                    ));
                }
                if let Some(error) = op.and_then(|op| op.error.as_ref()) {
                    panel = panel.child(div().text_color(rgb(p.red)).child(error.clone()));
                }
                let can_change = self.revision.is_some()
                    && snapshot.error.is_none()
                    && self.data.terminal_cwd(self.workspace, cx).is_some();
                if !row.current && managed.is_none() && op.is_some_and(|op| op.busy) {
                    actions = actions.child("working…");
                } else if can_change && !row.current && managed.is_none() {
                    if row.available && !row.detached && !row.prunable {
                        let path = path.clone();
                        actions = actions.child(
                            Button::new("git-adopt")
                                .ghost()
                                .label("Adopt as task")
                                .text_color(rgb(p.blue))
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(GitAction::AdoptWorktree(path.clone()))
                                })),
                        );
                    }
                    let path = path.clone();
                    let force = op.is_some_and(|op| op.offer_force);
                    actions = actions.child(
                        Button::new("git-remove")
                            .ghost()
                            .label(if force { "Force remove" } else { "Remove" })
                            .text_color(rgb(if force { p.red } else { p.subtext0 }))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(GitAction::RemoveWorktree {
                                    path: path.clone(),
                                    force,
                                })
                            })),
                    );
                }
            }
            Selection::Branch(name) => {
                let row = snapshot.branches.iter().find(|row| &row.name == name)?;
                panel = panel
                    .child(
                        div()
                            .text_size(px(10.))
                            .text_color(rgb(p.muted))
                            .child("Selected branch"),
                    )
                    .child(name.clone())
                    .child(div().text_color(rgb(p.subtext0)).child(row.head_detail()));
                if let Some(path) = &row.worktree {
                    panel = panel.child(compact_path(path));
                    actions = actions.child(self.open_button(path, cx));
                } else {
                    actions = actions.child("No worktree");
                }
            }
        }
        Some(panel.child(actions))
    }
    pub(crate) fn begin_operation(
        &mut self,
        path: &std::path::Path,
        force: bool,
        cx: &mut Context<Self>,
    ) -> Result<Option<String>, String> {
        if self.operations.get(path).is_some_and(|op| op.busy) {
            return Err("Worktree operation is already running".into());
        }
        let previous = self
            .operations
            .get(path)
            .filter(|op| op.offer_force)
            .and_then(|op| op.error.clone());
        if force && previous.is_none() {
            return Err(
                "Force removal requires a previous refusal for modified or untracked files".into(),
            );
        }
        self.operations.insert(
            path.to_path_buf(),
            WorktreeOperation {
                busy: true,
                offer_force: false,
                error: None,
            },
        );
        cx.notify();
        Ok(previous)
    }
    pub(crate) fn finish_operation(
        &mut self,
        path: &std::path::Path,
        result: Result<(), String>,
        removing: bool,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(()) => {
                self.operations.remove(path);
            }
            Err(error) => {
                self.operations.insert(
                    path.to_path_buf(),
                    WorktreeOperation {
                        busy: false,
                        offer_force: removing
                            && gitterm_core::remote::repo::worktree_force_offered(&error),
                        error: Some(error),
                    },
                );
            }
        }
        cx.notify();
    }

    fn open_button(&self, path: &std::path::Path, cx: &Context<Self>) -> Button {
        let has_session = self.data.local_owner().is_some_and(|owner| {
            owner
                .read(cx)
                .iced_workspace(self.workspace)
                .is_some_and(|saved| {
                    saved.tabs.iter().any(|tab| {
                        std::path::Path::new(&tab.dir) == path
                            || tab
                                .repo_dir
                                .as_deref()
                                .is_some_and(|dir| std::path::Path::new(dir) == path)
                    })
                })
        });
        let path = path.to_path_buf();
        Button::new("git-open-worktree")
            .ghost()
            .disabled(!has_session && !self.has_worktree(&path))
            .label(if has_session {
                "Go to session"
            } else {
                "Open Terminal"
            })
            .on_click(
                cx.listener(move |_, _, _, cx| cx.emit(GitAction::OpenWorktree(path.clone()))),
            )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Group {
    Staged,
    Unstaged,
    Untracked,
}
impl Group {
    fn label(self) -> &'static str {
        match self {
            Self::Staged => "S T A G E D",
            Self::Unstaged => "U N S T A G E D",
            Self::Untracked => "U N T R A C K E D",
        }
    }
    fn of(file: &ChangedFile) -> Self {
        if file.staged {
            Self::Staged
        } else if file.status == "??" || file.status == "?" {
            Self::Untracked
        } else {
            Self::Unstaged
        }
    }
}
fn sections(status: &GitStatus) -> Vec<(Group, Vec<ChangedFile>)> {
    [Group::Staged, Group::Unstaged, Group::Untracked]
        .into_iter()
        .filter_map(|group| {
            let files: Vec<_> = status
                .files
                .iter()
                .filter(|file| Group::of(file) == group)
                .cloned()
                .collect();
            (!files.is_empty()).then_some((group, files))
        })
        .collect()
}
fn file_badge(file: &ChangedFile) -> &str {
    if file.status == "??" {
        "?"
    } else {
        &file.status
    }
}
fn heading(label: &'static str, count: usize, color: u32, p: Palette) -> Div {
    div()
        .flex()
        .gap_2()
        .text_size(px(10.))
        .text_color(rgb(p.muted))
        .child(label)
        .child(div().text_color(rgb(color)).child(count.to_string()))
}
fn compact_path(path: &std::path::Path) -> String {
    if let Some(home) = dirs::home_dir()
        && let Ok(relative) = path.strip_prefix(home)
    {
        return if relative.as_os_str().is_empty() {
            "~".into()
        } else {
            format!("~/{}", relative.display())
        };
    }
    path.display().to_string()
}
impl Render for GitView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::current(cx);
        let mauve = if gpui_component::Theme::global(cx).mode.is_dark() {
            0xcba6f7
        } else {
            0x8839ef
        };
        let mut toggle = div()
            .flex()
            .gap(px(2.))
            .p(px(2.))
            .border_1()
            .border_color(rgb(p.surface))
            .rounded_md()
            .bg(rgb(p.base));
        for (mode, label, id) in [
            (Mode::Changes, "Changes", "git-changes"),
            (Mode::Worktrees, "Worktrees", "git-worktrees"),
        ] {
            toggle = toggle.child(
                div().flex_1().debug_selector(move || id.into()).child(
                    Button::new(id)
                        .ghost()
                        .label(label)
                        .w_full()
                        .selected(self.mode == mode)
                        .on_click(cx.listener(move |this, _, _, cx| this.set_mode(mode, cx))),
                ),
            );
        }
        let mut header = div()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .child(
                Button::new("git-back-work")
                    .debug_selector(|| "git-back-work".into())
                    .ghost()
                    .label("← Work")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(GitAction::BackToWork))),
            )
            .child(toggle);
        let mut rows = div()
            .id("git-rows")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_2()
            .p_2();
        if let Some(note) = self.data.local_owner().and_then(|owner| {
            let owner = owner.read(cx);
            owner
                .model
                .active_sessions
                .get(&self.workspace)
                .and_then(|id| owner.model.session_contexts.get(id))
                .and_then(|tab| tab.follow.note.clone())
        }) {
            header = header.child(div().text_color(rgb(p.subtext0)).text_sm().child(note));
        }
        let status = self.data.status(self.workspace, cx);
        match self.mode {
            Mode::Changes => {
                if let Some(error) = status.error.clone() {
                    rows = rows.child(div().text_color(rgb(p.red)).child(error));
                }
                if status.is_git_repo {
                    rows = rows.child(
                        div()
                            .rounded_md()
                            .px_2()
                            .py_1()
                            .bg(rgb(p.base))
                            .text_color(rgb(mauve))
                            .child(format!("◆ {}", status.branch)),
                    );
                }
                let loading = status.loading && !status.checked;
                if loading {
                    rows = rows.child("Loading git status...");
                }
                for (group, files) in sections(&status) {
                    rows = rows.child(heading(
                        group.label(),
                        files.len(),
                        match group {
                            Group::Staged => p.green,
                            Group::Unstaged => p.yellow,
                            Group::Untracked => p.subtext0,
                        },
                        p,
                    ));
                    for file in files {
                        let selected =
                            self.selected_file.as_ref() == Some(&(file.path.clone(), file.staged));
                        let color = match file_badge(&file) {
                            "A" => p.green,
                            "M" => p.yellow,
                            "D" => p.red,
                            "R" => p.blue,
                            _ => p.subtext0,
                        };
                        let mut row = div().flex().items_center().child(
                            div()
                                .id(SharedString::from(format!(
                                    "git-file-{:?}-{}",
                                    group, file.path
                                )))
                                .debug_selector({
                                    let selector = format!("git-file-{:?}-{}", group, file.path);
                                    move || selector.clone()
                                })
                                .flex_1()
                                .flex()
                                .gap_2()
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .cursor_pointer()
                                .when(selected, |row| {
                                    row.bg(rgb(p.blue)).text_color(rgb(0xffffff))
                                })
                                .child(
                                    div()
                                        .w(px(20.))
                                        .text_color(rgb(color))
                                        .child(file_badge(&file).to_string()),
                                )
                                .child(file.path.clone())
                                .on_click(cx.listener({
                                    let file = file.clone();
                                    move |this, _, _, cx| this.open_file(file.clone(), cx)
                                })),
                        );
                        if file.status != "D"
                            && let Some(root) = self.root(cx)
                        {
                            let path = root.join(&file.path);
                            row = row.child(
                                Button::new(SharedString::from(format!(
                                    "git-edit-{:?}-{}",
                                    group, file.path
                                )))
                                .ghost()
                                .label("✎")
                                .on_click(cx.listener(
                                    move |_, _, _, cx| cx.emit(GitAction::EditFile(path.clone())),
                                )),
                            );
                        }
                        rows = rows.child(row);
                    }
                }
                if status.files.is_empty() && !loading {
                    rows = rows.child(if status.is_git_repo {
                        "No changes"
                    } else {
                        "Not a git repository"
                    });
                }
            }
            Mode::Worktrees => {
                let snapshot = self
                    .snapshot
                    .as_ref()
                    .filter(|snapshot| Some(&snapshot.root) == self.root(cx).as_ref());
                if let Some(snapshot) = snapshot {
                    if let Some(panel) = self.selection_panel(snapshot, cx) {
                        header = header.child(panel);
                    }
                    if let Some(error) = &snapshot.error {
                        rows = rows.child(div().text_color(rgb(p.red)).child(error.clone()));
                    }
                    if !snapshot.worktrees.is_empty() {
                        rows = rows.child(heading(
                            snapshot.section_counts()[0].0,
                            snapshot.section_counts()[0].1,
                            p.blue,
                            p,
                        ));
                        for row in &snapshot.worktrees {
                            let selection = Selection::Worktree(row.path.clone());
                            let selected = self.selected.as_ref() == Some(&selection);
                            let count = row.counts.iter().sum::<usize>();
                            let badge = row.badge();
                            rows = rows.child(
                                div()
                                    .id(SharedString::from(format!(
                                        "git-worktree-{}",
                                        row.path.display()
                                    )))
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .when(selected, |row| {
                                        row.bg(rgb(p.surface)).border_1().border_color(rgb(p.blue))
                                    })
                                    .child(
                                        div()
                                            .flex()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .text_color(rgb(if row.current {
                                                        mauve
                                                    } else {
                                                        p.subtext0
                                                    }))
                                                    .child(if row.current { "◆" } else { "◇" }),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .text_color(rgb(if row.current {
                                                        p.text
                                                    } else {
                                                        p.subtext0
                                                    }))
                                                    .child(row.label()),
                                            )
                                            .child(
                                                div()
                                                    .text_color(rgb(
                                                        if row.prunable || !row.available {
                                                            p.red
                                                        } else if count == 0 {
                                                            p.green
                                                        } else {
                                                            p.yellow
                                                        },
                                                    ))
                                                    .child(badge),
                                            )
                                            .children(row.current.then(|| {
                                                div()
                                                    .text_size(px(10.))
                                                    .text_color(rgb(p.blue))
                                                    .child("current")
                                            })),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .gap_2()
                                            .text_size(px(11.))
                                            .text_color(rgb(p.subtext0))
                                            .child(div().flex_1().child(compact_path(&row.path)))
                                            .children((count > 0).then(|| {
                                                div().text_size(px(10.)).child(format!(
                                                    "S {} U {} ? {}",
                                                    row.counts[0], row.counts[1], row.counts[2]
                                                ))
                                            })),
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.selected = Some(selection.clone());
                                        cx.notify();
                                    })),
                            );
                        }
                    } else if !self.loading && snapshot.error.is_none() {
                        rows = rows.child(if status.is_git_repo {
                            "No linked worktrees"
                        } else {
                            "Not a git repository"
                        });
                    }
                    if !snapshot.branches.is_empty() {
                        rows = rows.child(heading(
                            snapshot.section_counts().last().unwrap().0,
                            snapshot.section_counts().last().unwrap().1,
                            p.blue,
                            p,
                        ));
                        for row in &snapshot.branches {
                            let selection = Selection::Branch(row.name.clone());
                            let selected = self.selected.as_ref() == Some(&selection);
                            rows = rows.child(
                                div()
                                    .id(SharedString::from(format!("git-branch-{}", row.name)))
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .when(selected, |row| {
                                        row.bg(rgb(p.surface)).border_1().border_color(rgb(p.blue))
                                    })
                                    .child(
                                        div()
                                            .flex()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .text_color(rgb(if row.current {
                                                        mauve
                                                    } else if row.worktree.is_some() {
                                                        p.blue
                                                    } else {
                                                        p.subtext0
                                                    }))
                                                    .child(row.marker()),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .text_color(rgb(if row.current {
                                                        p.text
                                                    } else {
                                                        p.subtext0
                                                    }))
                                                    .child(row.name.clone()),
                                            )
                                            .children(row.worktree.as_ref().map(|_| {
                                                div()
                                                    .text_size(px(10.))
                                                    .text_color(rgb(p.blue))
                                                    .child(if row.current {
                                                        "current"
                                                    } else {
                                                        "worktree"
                                                    })
                                            })),
                                    )
                                    .child(
                                        div().text_size(px(11.)).text_color(rgb(p.subtext0)).child(
                                            row.worktree
                                                .as_ref()
                                                .map(|p| compact_path(p))
                                                .unwrap_or_else(|| row.head_detail()),
                                        ),
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.selected = Some(selection.clone());
                                        cx.notify();
                                    })),
                            );
                        }
                    }
                } else {
                    rows = rows.child(if self.root(cx).is_some() {
                        "Loading worktrees..."
                    } else {
                        "Worktrees unavailable for this source"
                    });
                }
            }
        }
        div()
            .id("git-view")
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(rgb(p.mantle))
            .text_color(rgb(p.text))
            .child(header)
            .child(rows)
    }
}

#[derive(Default, PartialEq, Eq)]
struct Snapshot {
    root: PathBuf,
    worktrees: Vec<Worktree>,
    branches: Vec<Branch>,
    error: Option<String>,
}
impl Snapshot {
    fn section_counts(&self) -> Vec<(&'static str, usize)> {
        [
            ("W O R K T R E E S", self.worktrees.len()),
            ("B R A N C H E S", self.branches.len()),
        ]
        .into_iter()
        .filter(|(_, count)| *count > 0)
        .collect()
    }
}
#[derive(Default, PartialEq, Eq)]
struct Worktree {
    path: PathBuf,
    branch: String,
    head: String,
    current: bool,
    detached: bool,
    prunable: bool,
    available: bool,
    counts: [usize; 3],
}
impl Worktree {
    fn label(&self) -> String {
        let head = self.head.get(..7).unwrap_or(&self.head);
        if self.detached {
            if head.is_empty() {
                "detached".into()
            } else {
                format!("detached {head}")
            }
        } else if !self.branch.is_empty() {
            self.branch.clone()
        } else if head.is_empty() {
            "(unknown)".into()
        } else {
            head.into()
        }
    }
    fn badge(&self) -> String {
        let count = self.counts.iter().sum::<usize>();
        if self.prunable {
            "prunable".into()
        } else if !self.available {
            "unavailable".into()
        } else if count == 0 {
            "clean".into()
        } else {
            format!("{count} changed")
        }
    }
}
#[derive(PartialEq, Eq)]
struct Branch {
    name: String,
    head: String,
    current: bool,
    upstream: Option<String>,
    worktree: Option<PathBuf>,
}
impl Branch {
    fn marker(&self) -> &'static str {
        if self.current {
            "◆"
        } else if self.worktree.is_some() {
            "◇"
        } else {
            "∙"
        }
    }
    fn head_detail(&self) -> String {
        let head = self.head.get(..7).unwrap_or(&self.head);
        match &self.upstream {
            Some(upstream) => format!("{head} → {upstream}"),
            None => head.into(),
        }
    }
}
impl Snapshot {
    fn from_repo(root: PathBuf, rows: pb::RepoWorktrees) -> Self {
        let mut snapshot = Self {
            root,
            worktrees: rows.worktrees.into_iter().map(Worktree::from).collect(),
            branches: rows.branches.into_iter().map(Branch::from).collect(),
            error: rows.error,
        };
        snapshot.sort_rows();
        snapshot
    }

    fn apply_delta(&mut self, delta: pb::RepoWorktreeDelta) {
        for path in delta.removed_worktrees {
            self.worktrees
                .retain(|row| row.path != std::path::Path::new(&path));
        }
        for row in delta.worktrees.into_iter().map(Worktree::from) {
            if let Some(previous) = self
                .worktrees
                .iter_mut()
                .find(|other| other.path == row.path)
            {
                *previous = row;
            } else {
                self.worktrees.push(row);
            }
        }
        for name in delta.removed_branches {
            self.branches.retain(|row| row.name != name);
        }
        for row in delta.branches.into_iter().map(Branch::from) {
            if let Some(previous) = self
                .branches
                .iter_mut()
                .find(|other| other.name == row.name)
            {
                *previous = row;
            } else {
                self.branches.push(row);
            }
        }
        if delta.cleared_error || delta.error.is_some() {
            self.error = delta.error;
        }
        self.sort_rows();
    }

    fn sort_rows(&mut self) {
        self.worktrees.sort_by(|a, b| {
            b.current
                .cmp(&a.current)
                .then_with(|| {
                    b.counts
                        .iter()
                        .sum::<usize>()
                        .cmp(&a.counts.iter().sum::<usize>())
                })
                .then_with(|| a.branch.cmp(&b.branch))
                .then_with(|| a.path.cmp(&b.path))
        });
        self.branches.sort_by(|a, b| {
            b.current
                .cmp(&a.current)
                .then_with(|| b.worktree.is_some().cmp(&a.worktree.is_some()))
                .then_with(|| a.name.cmp(&b.name))
        });
    }
}

impl From<pb::RepoWorktreeRow> for Worktree {
    fn from(row: pb::RepoWorktreeRow) -> Self {
        Self {
            path: row.path.into(),
            branch: row.branch,
            head: row.head,
            current: row.current,
            detached: row.detached,
            prunable: row.prunable,
            available: row.available,
            counts: [
                row.staged as usize,
                row.unstaged as usize,
                row.untracked as usize,
            ],
        }
    }
}

impl From<pb::RepoBranchRow> for Branch {
    fn from(row: pb::RepoBranchRow) -> Self {
        Self {
            name: row.name,
            head: row.head,
            current: row.current,
            upstream: row.upstream,
            worktree: row.worktree.map(PathBuf::from),
        }
    }
}
#[derive(Default)]
struct WorktreeOperation {
    busy: bool,
    offer_force: bool,
    error: Option<String>,
}

/// Shared by every Git view. Keep the lease through persistence acknowledgement.
#[derive(Clone, Default)]
pub(crate) struct WorktreeOperations(
    std::sync::Arc<std::sync::Mutex<std::collections::HashSet<PathBuf>>>,
);
pub(crate) struct WorktreeLease {
    operations: WorktreeOperations,
    path: PathBuf,
}
impl WorktreeOperations {
    pub(crate) fn begin(&self, path: &std::path::Path) -> Result<WorktreeLease, String> {
        let path = path.to_path_buf();
        if !crate::lock(&self.0, "Begin worktree operation")?.insert(path.clone()) {
            return Err("Worktree operation is already running".into());
        }
        Ok(WorktreeLease {
            operations: self.clone(),
            path,
        })
    }
}
impl Drop for WorktreeLease {
    fn drop(&mut self) {
        if let Ok(mut operations) = crate::lock(&self.operations.0, "Finish worktree operation") {
            operations.remove(&self.path);
        }
    }
}

#[cfg(test)]
fn recheck_removal_ownership(
    source: &crate::data::TaskSource,
    repository: &std::path::Path,
    path: &std::path::Path,
) -> Result<(), String> {
    if matches!(source, crate::data::TaskSource::Mirror(None)) {
        return Err("Agent task store is unavailable; reconnect before removing a worktree".into());
    }
    let tasks = source.load().map_err(|e| e.to_string())?;
    let managed = tasks.tasks().iter().find(|task| {
        task.worktree.path.as_deref().is_some_and(|owned| {
            gitterm_core::workspace_config::RepoKey::local(owned)
                == gitterm_core::workspace_config::RepoKey::local(path)
        })
    });
    gitterm_core::task_worktree::check_unmanaged_removal(
        Some(repository),
        path,
        managed.map(|task| task.title.as_str()),
    )
}

fn managed_task(path: &std::path::Path, cx: &App) -> Option<gitterm_core::tasks::TaskRecord> {
    let keys = cx
        .try_global::<crate::workspace_config::LiveWorkspaces>()
        .and_then(|store| store.0.repo_keys());
    let published = |path: &std::path::Path| {
        path.to_str()
            .and_then(|path| keys.as_ref()?.canonical_path(path))
    };
    let path = published(path).unwrap_or_else(|| path.to_owned());
    cx.try_global::<crate::task_host::GpuiTaskHost>()?
        .0
        .read(cx)
        .host()
        .store()
        .as_ref()?
        .tasks()
        .iter()
        .find(|t| {
            t.worktree
                .path
                .as_deref()
                .is_some_and(|p| p == path || published(p).as_ref() == Some(&path))
        })
        .cloned()
}

impl crate::Shell {
    pub(crate) fn live_worktree_action(
        &mut self,
        workspace: WorkspaceId,
        action: &GitAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use gitterm_core::workspace_config::WorkspaceTarget;
        let Some(desktop) = cx
            .try_global::<crate::workspace_config::LiveWorkspaces>()
            .cloned()
        else {
            self.owner.update(cx, |owner, cx| {
                owner.error = Some("Worktree actions are not available in preview".into());
                cx.notify();
            });
            return;
        };
        let Some(saved) = self.owner.read(cx).iced_workspace(workspace).cloned() else {
            return;
        };
        let target = WorkspaceTarget::of(&saved);
        let repository = PathBuf::from(&saved.dir);
        let path = match action {
            GitAction::OpenWorktree(path)
            | GitAction::AdoptWorktree(path)
            | GitAction::RemoveWorktree { path, .. } => path.clone(),
            _ => return,
        };
        let Some(view) = self
            .workspaces
            .iter()
            .find(|w| w.workspace.id == workspace)
            .and_then(|w| w.panes.values().find_map(|p| p.read(cx).git.clone()))
        else {
            return;
        };
        if view
            .read(cx)
            .operations
            .get(&path)
            .is_some_and(|op| op.busy)
        {
            return;
        }
        let local = !saved.is_legacy_remote()
            && !self
                .owner
                .read(cx)
                .model
                .workspaces
                .iter()
                .any(|row| row.id == workspace && row.remote)
            && !matches!(
                saved.location,
                Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent { .. })
            );
        if !matches!(action, GitAction::OpenWorktree(_)) {
            self.change_registered_worktree(workspace, repository, path, action, view, cx);
            return;
        }
        if !local {
            view.update(cx, |view, cx| {
                view.finish_operation(
                    &path,
                    Err("Open a worktree on its owning host".into()),
                    false,
                    cx,
                )
            });
            return;
        }
        let can_open = view.read(cx).has_worktree(&path);
        if !can_open
            && let Some((session, _)) = self
                .owner
                .read(cx)
                .iced_sessions(workspace)
                .into_iter()
                .zip(&saved.tabs)
                .find(|(_, tab)| {
                    std::path::Path::new(&tab.dir) == path
                        || tab
                            .repo_dir
                            .as_deref()
                            .is_some_and(|dir| std::path::Path::new(dir) == path)
                })
        {
            self.select_workspace_id(workspace, window, cx);
            self.select_session_id(session.id, window, cx);
            return;
        }
        if !can_open {
            view.update(cx, |view, cx| {
                view.finish_operation(
                    &path,
                    Err("Worktree data is stale or unavailable".into()),
                    false,
                    cx,
                )
            });
            return;
        }
        let lease = match self.owner.read(cx).worktree_operations.begin(&path) {
            Ok(lease) => lease,
            Err(error) => {
                self.owner.update(cx, |owner, cx| {
                    owner.error = Some(error);
                    cx.notify();
                });
                return;
            }
        };
        let checkout = self.known_repo_path(&path);
        let selected_before = self
            .owner
            .read(cx)
            .iced_sessions(workspace)
            .iter()
            .zip(&saved.tabs)
            .find(|(_, tab)| {
                self.known_repo_path(std::path::Path::new(&tab.dir)) == checkout
                    || tab.repo_dir.as_deref().is_some_and(|dir| {
                        self.known_repo_path(std::path::Path::new(dir)) == checkout
                    })
            })
            .map(|(session, _)| session.id);
        if let Err(error) = view.update(cx, |view, cx| view.begin_operation(&path, false, cx)) {
            view.update(cx, |view, cx| {
                view.finish_operation(&path, Err(error), false, cx)
            });
            return;
        }
        let path_for_job = path.clone();
        let store = desktop.0.clone();
        let keys = store.repo_keys();
        // Workspaces on another Mac were refused above.
        let folder_query = (selected_before.is_none() && store.uses_agent_catalog()).then(|| {
            let paths = std::iter::once(path.clone())
                .chain(saved.tabs.iter().flat_map(|tab| {
                    std::iter::once(PathBuf::from(&tab.dir))
                        .chain(tab.repo_dir.iter().map(PathBuf::from))
                }))
                .collect();
            (crate::content::client::FolderQuery::for_app(cx), paths)
        });
        let mounted = if local {
            self.live_mounted_tab_updates(workspace, cx)
        } else {
            vec![]
        };
        let target_for_job = target.clone();
        let work = cx.background_executor().spawn(async move {
            let facts = match folder_query {
                Some((Ok(query), paths)) => query.read(paths, None).await.unwrap_or_default(),
                _ => Default::default(),
            };
            store
                .try_edit_workspaces(move |file| {
                    let index = target_for_job.index(file)?;
                    let mounted = crate::workspace_config::resolve_tab_updates(
                        &file.workspaces[index].tabs,
                        mounted,
                    )?;
                    file.edit_desktop_sessions_with_repo_keys(
                        &target_for_job,
                        None,
                        gitterm_core::workspace_config::DesktopSessionEdit::RefreshTabs(mounted),
                        |dir, location| {
                            crate::workspace_config::catalog_repo_key(
                                dir,
                                location,
                                keys.as_deref(),
                            )
                        },
                    )?;
                    let canonical = |path: &std::path::Path| {
                        facts
                            .get(path)
                            .and_then(|row| row.canonical_path.as_deref())
                            .map(PathBuf::from)
                            .or_else(|| keys.as_ref()?.canonical_path(path.to_str()?))
                    };
                    let checkout = canonical(&path_for_job).unwrap_or_else(|| path_for_job.clone());
                    file.open_worktree_tab_matching(&target_for_job, &path_for_job, |dir| {
                        let dir = std::path::Path::new(dir);
                        dir == path_for_job
                            || dir == checkout
                            || canonical(dir).as_ref() == Some(&checkout)
                    })?;
                    Ok(())
                })
                .wait_ordered()
        });
        cx.spawn_in(window, async move |shell, cx| {
            let _lease = lease;
            let result = work.await;
            _ = shell.update_in(cx, |shell, window, cx| {
                let result = match result {
                    Ok(file) => {
                        let identity = target.index(&file.1).ok().and_then(|index| {
                            let ws = &file.1.workspaces[index];
                            ws.tabs
                                .get(ws.active_tab?)
                                .map(|tab| tab.session_identity())
                        });
                        shell.repo_document_saved(desktop.0.root(), file, cx);
                        let selected_imported = shell
                            .owner
                            .read(cx)
                            .iced_workspace(workspace)
                            .and_then(|saved| {
                                shell
                                    .owner
                                    .read(cx)
                                    .iced_sessions(workspace)
                                    .get(saved.active_tab?)
                                    .map(|session| session.id)
                            });
                        shell.select_workspace_id(workspace, window, cx);
                        let existing = shell
                            .workspaces
                            .iter()
                            .find(|w| w.workspace.id == workspace)
                            .and_then(|w| {
                                w.sessions
                                    .iter()
                                    .find(|s| {
                                        Some(s.id) == selected_before
                                            || Some(s.id) == selected_imported
                                            || w.panes
                                                .get(&crate::session_pane_id(s.id))
                                                .is_some_and(|pane| {
                                                    pane.read(cx).session.as_ref().is_some_and(
                                                        |target| {
                                                            identity.as_ref().and_then(|saved| {
                                                                saved.session_uid.as_deref()
                                                            }) == Some(target.session_uid.as_str())
                                                        },
                                                    )
                                                })
                                            || w.panes
                                                .get(&crate::session_pane_id(s.id))
                                                .and_then(|p| p.read(cx).task_folder(cx))
                                                .is_some_and(|cwd| {
                                                    shell.known_repo_path(&cwd)
                                                        == shell.known_repo_path(&path)
                                                })
                                            || w.store.terminals.as_ref().is_some_and(|tabs| {
                                                tabs.iter().any(|tab| {
                                                    w.store.session_names.get(&tab.id)
                                                        == Some(&s.id)
                                                        && shell.known_repo_path(&tab.cwd)
                                                            == shell.known_repo_path(&path)
                                                })
                                            })
                                    })
                                    .map(|s| s.id)
                            });
                        if let Some(session) = existing {
                            shell.select_session_id(session, window, cx);
                        } else {
                            shell.new_terminal_at(
                                gpui_component::dock::DockPlacement::Center,
                                Some(path.clone()),
                                window,
                                cx,
                            );
                        }
                        if let Some(identity) = identity {
                            let state = shell.active(cx);
                            if let Some(pane) = state
                                .active_session
                                .and_then(|id| state.panes.get(&crate::session_pane_id(id)))
                            {
                                pane.update(cx, |pane, cx| {
                                    if let Some(uid) = identity.session_uid {
                                        pane.session
                                            .get_or_insert_with(crate::sessions::fresh_target)
                                            .session_uid = uid;
                                    }
                                    cx.notify();
                                });
                            }
                        }
                        // The V6 tab is now the restore authority, including
                        // when Open focused an older GPUI-only terminal.
                        if let Some(state) = shell
                            .workspaces
                            .iter_mut()
                            .find(|w| w.workspace.id == workspace)
                        {
                            if let (Some(active), Some(terminals)) =
                                (state.active_session, &mut state.store.terminals)
                            {
                                terminals.retain(|terminal| {
                                    state.store.session_names.get(&terminal.id) != Some(&active)
                                });
                            }
                            crate::save_layout(state, cx);
                        }
                        Ok(())
                    }
                    Err(error) => Err(error),
                };
                view.update(cx, |v, cx| v.finish_operation(&path, result, false, cx));
                cx.notify();
            });
        })
        .detach();
    }

    fn change_registered_worktree(
        &mut self,
        workspace: WorkspaceId,
        repository: PathBuf,
        path: PathBuf,
        action: &GitAction,
        view: Entity<GitView>,
        cx: &mut Context<Self>,
    ) {
        use pb::repo_worktree_action_request::Action;
        let desktop = cx
            .global::<crate::workspace_config::LiveWorkspaces>()
            .0
            .clone();
        let rail = self
            .rail_worktrees_watch
            .as_ref()
            .filter(|((id, _, _), _, _)| *id == workspace);
        let (repository, revision) = if let Some(((_, root, _), _, _)) = rail {
            (root.clone(), self.rail_worktree_revision)
        } else {
            let view = view.read(cx);
            (
                view.watch
                    .as_ref()
                    .map_or(repository, |((root, _), _, _)| root.clone()),
                view.revision,
            )
        };
        let owner = self.owner.read(cx);
        let Some(runtime) = owner.repo_executor() else {
            return;
        };
        let result = owner.repo_scope(workspace, cx).and_then(|scope| {
            if owner
                .model
                .workspaces
                .iter()
                .any(|row| row.id == workspace && row.remote)
            {
                return Err("Worktree changes require a local workspace".into());
            }
            let revision = revision.ok_or("Worktree data is stale")?;
            let operation = match action {
                GitAction::AdoptWorktree(_) => Action::Adopt(pb::RepoAdoptWorktree::default()),
                GitAction::RemoveWorktree { force, .. } => Action::Remove(pb::RepoRemoveWorktree {
                    force: *force,
                    revision,
                }),
                _ => unreachable!(),
            };
            Ok((scope, operation))
        });
        let removing = matches!(action, GitAction::RemoveWorktree { .. });
        let (scope, mut operation) = match result {
            Ok(request) => request,
            Err(error) => {
                view.update(cx, |view, cx| {
                    view.finish_operation(&path, Err(error), removing, cx)
                });
                return;
            }
        };
        let force = matches!(&operation, Action::Remove(remove) if remove.force);
        if let Err(error) = view.update(cx, |view, cx| view.begin_operation(&path, force, cx)) {
            view.update(cx, |view, cx| {
                view.finish_operation(&path, Err(error), removing, cx)
            });
            return;
        }
        let request_id = uuid::Uuid::new_v4().to_string();
        let requested = path.clone();
        let legacy = if removing {
            Vec::new()
        } else {
            self.legacy_adoption_tabs(cx)
        };
        let promotion = if legacy.is_empty() {
            None
        } else {
            if self.owner.read(cx).workspace_save_pending {
                view.update(cx, |view, cx| {
                    view.finish_operation(
                        &path,
                        Err("A workspace save is in progress".into()),
                        false,
                        cx,
                    )
                });
                return;
            }
            let candidates = legacy
                .iter()
                .map(|row| (row.workspace_target.clone(), row.tab.clone()))
                .collect();
            let path = path.clone();
            self.owner
                .update(cx, |owner, _| owner.begin_workspace_save());
            let receipt = desktop
                .try_edit_workspaces(move |file| promote_adoption_tabs(file, &path, candidates));
            Some(
                cx.background_executor()
                    .spawn(async move { receipt.wait_ordered() }),
            )
        };
        let weak = view.downgrade();
        cx.spawn(async move |shell, cx| {
            if let Some(promotion) = promotion {
                let result = promotion.await;
                let _ = shell.update(cx, |shell, cx| {
                    if let Ok(ack) = &result {
                        shell.bind_promoted_tabs(&ack.1, legacy, cx);
                        shell.repo_document_saved(desktop.root(), ack.clone(), cx);
                    }
                    shell
                        .owner
                        .update(cx, |owner, cx| owner.finish_workspace_save(cx));
                });
                if let Err(error) = result {
                    let _ = weak.update(cx, |view, cx| {
                        view.finish_operation(
                            &path,
                            Err(format!("Save open worktree tabs: {error}")),
                            false,
                            cx,
                        )
                    });
                    return;
                }
            }
            if let Action::Adopt(adopt) = &mut operation {
                let _ = shell.update(cx, |shell, cx| {
                    use gitterm_core::remote::catalog::CATALOG_TAB_ID;
                    let owner = shell.owner.read(cx);
                    for state in shell
                        .workspaces
                        .iter()
                        .filter(|state| state.parked.is_some())
                    {
                        for session in &state.sessions {
                            if state
                                .panes
                                .contains_key(&crate::session_pane_id(session.id))
                                && let Some(id) = owner
                                    .iced_tab(state.workspace.id, session.id)
                                    .and_then(|tab| tab.extra.get(CATALOG_TAB_ID))
                                    .and_then(serde_json::Value::as_str)
                            {
                                adopt.mounted_parked_tab_ids.push(id.to_owned());
                            }
                        }
                    }
                });
            }
            let worker = runtime.spawn(async move {
                use gitterm_core::remote::repo;
                let mut client = scope.client().await.map_err(repo::message)?;
                let request = scope
                    .request(pb::RepoWorktreeActionRequest {
                        request_id,
                        workspace_uid: scope.workspace_uid.clone(),
                        checkout: repository.to_string_lossy().into_owned(),
                        worktree: requested.to_string_lossy().into_owned(),
                        action: Some(operation),
                    })
                    .map_err(repo::message)?;
                client
                    .worktree_action(request)
                    .await
                    .map(|receipt| receipt.into_inner())
                    .map_err(repo::message)
            });
            let result = worker
                .await
                .map_err(|error| format!("Worktree action: {error}"))
                .and_then(|result| result);
            let result = match result {
                Ok(receipt) if !receipt.adopted_tabs.is_empty() => {
                    let task_id = receipt
                        .task_id
                        .ok_or("Adoption receipt omitted its task ID");
                    let anchors = receipt.adopted_tabs;
                    let owns_save = shell
                        .update(cx, |shell, cx| {
                            shell.owner.update(cx, |owner, _| {
                                if owner.workspace_save_pending {
                                    return false;
                                }
                                owner.begin_workspace_save();
                                true
                            })
                        })
                        .unwrap_or(false);
                    let target = path.clone();
                    let store = desktop.clone();
                    // The agent has already saved the task. Queue the attachment
                    // behind any existing catalog edit without taking its flag.
                    let save = cx.background_executor().spawn(async move {
                        let task_id = task_id?;
                        store
                            .transact_workspaces_with(
                                move |file| attach_adopted_tabs(file, &target, &task_id, &anchors),
                                |file, attached| (file.clone(), attached),
                            )
                            .wait_ordered()
                    });
                    let result = save.await;
                    let _ = shell.update(cx, |shell, cx| {
                        if let Ok((order, (file, attached))) = &result {
                            shell.repo_document_saved(desktop.root(), (*order, file.clone()), cx);
                            shell.bind_adopted_panes(attached, cx);
                        }
                        if owns_save {
                            shell
                                .owner
                                .update(cx, |owner, cx| owner.finish_workspace_save(cx));
                        }
                    });
                    result
                        .map(|_| ())
                        .map_err(|error| format!("Save adopted sessions: {error}"))
                }
                result => result.map(|_| ()),
            };
            _ = weak.update(cx, |view, cx| {
                view.finish_operation(&path, result, removing, cx)
            });
        })
        .detach();
    }

    fn legacy_adoption_tabs(&self, cx: &App) -> Vec<LegacyAdoptionTab> {
        use gitterm_core::workspace_config::WorkspaceTabConfig;
        let owner = self.owner.read(cx);
        let mut tabs = Vec::new();
        for state in &self.workspaces {
            let workspace = state.workspace.id;
            let Some(saved) = owner.iced_workspace(workspace) else {
                continue;
            };
            if saved.is_legacy_remote()
                || crate::workspace_config::workspace_remote_id(saved).is_some()
            {
                continue;
            }
            for terminal in state.store.terminals.as_ref().into_iter().flatten() {
                if terminal.bottom || terminal.task_id.is_some() {
                    continue;
                }
                let Some(&session) = state.store.session_names.get(&terminal.id) else {
                    continue;
                };
                let Some(pane) = state.panes.get(&crate::session_pane_id(session)) else {
                    continue;
                };
                let pane = pane.read(cx);
                if owner.iced_tab(workspace, session).is_some() || pane.imported_tab.is_some() {
                    continue;
                }
                let mut target = pane
                    .session
                    .clone()
                    .unwrap_or_else(crate::sessions::fresh_target);
                if pane.session.is_none()
                    && let Some(uid) = &terminal.session_uid
                {
                    target.session_uid.clone_from(uid);
                }
                if target.task_id.is_some() {
                    continue;
                }
                let cwd = pane.task_folder(cx).unwrap_or_else(|| terminal.cwd.clone());
                let tab = WorkspaceTabConfig::from_terminal(
                    pane.terminal_saved_dir.as_deref().unwrap_or(&cwd),
                    &cwd,
                    pane.startup_command
                        .as_deref()
                        .or(terminal.startup_command.as_deref()),
                    &target,
                    pane.chat_session_id
                        .clone()
                        .or_else(|| terminal.chat_session_id.clone()),
                    false,
                );
                tabs.push(LegacyAdoptionTab {
                    workspace,
                    workspace_target: crate::workspace_config::SavedWorkspaceTarget::of(saved),
                    session,
                    layout_id: terminal.id,
                    target,
                    tab,
                });
            }
        }
        tabs
    }

    fn bind_promoted_tabs(
        &mut self,
        file: &gitterm_core::workspace_config::WorkspacesFile,
        legacy: Vec<LegacyAdoptionTab>,
        cx: &mut Context<Self>,
    ) {
        let mut changed = std::collections::HashSet::new();
        for row in legacy {
            let Some(tab) = row.workspace_target.index(file).ok().and_then(|index| {
                file.workspaces[index]
                    .tabs
                    .iter()
                    .find(|tab| tab.session_uid == row.tab.session_uid)
            }) else {
                continue;
            };
            let Some(state) = self
                .workspaces
                .iter_mut()
                .find(|state| state.workspace.id == row.workspace)
            else {
                continue;
            };
            let Some(pane) = state.panes.get(&crate::session_pane_id(row.session)) else {
                continue;
            };
            if pane.read(cx).session.as_ref().is_some_and(|target| {
                target.session_uid != row.target.session_uid || target.task_id.is_some()
            }) {
                continue;
            }
            self.owner.update(cx, |owner, _| {
                owner.bind_mounted_caller(
                    row.workspace,
                    row.target.session_uid.clone(),
                    row.session,
                );
            });
            pane.update(cx, |pane, _| {
                pane.session = Some(row.target);
                pane.imported_tab = Some(tab.clone());
            });
            if let Some(terminals) = &mut state.store.terminals {
                terminals.retain(|terminal| terminal.id != row.layout_id);
                changed.insert(row.workspace);
            }
        }
        for state in &mut self.workspaces {
            if changed.contains(&state.workspace.id) {
                crate::save_layout(state, cx);
            }
        }
    }

    fn bind_adopted_panes(
        &mut self,
        attached: &std::collections::HashSet<String>,
        cx: &mut Context<Self>,
    ) {
        let owner = self.owner.read(cx);
        let mut bindings = Vec::new();
        for state in &self.workspaces {
            for (&id, tab) in owner.iced_catalog().into_iter().flat_map(|catalog| {
                let workspace = state.workspace.id;
                catalog.tab_ids(workspace).iter().zip(
                    catalog
                        .get(workspace)
                        .into_iter()
                        .flat_map(|saved| &saved.tabs),
                )
            }) {
                let Some(pane) = state.panes.get(&crate::session_pane_id(id)) else {
                    continue;
                };
                if tab
                    .extra
                    .get(gitterm_core::remote::catalog::CATALOG_TAB_ID)
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|id| attached.contains(id))
                    && pane.read(cx).task_session(cx).is_none()
                {
                    bindings.push((pane.clone(), tab.clone()));
                }
            }
        }
        for (pane, tab) in bindings {
            pane.update(cx, |pane, cx| {
                if let crate::pane::PaneContent::PreviewChat(chat) = &pane.content {
                    chat.update(cx, |chat, cx| chat.attach_adopted_task(&tab, cx));
                } else {
                    let target = pane
                        .session
                        .get_or_insert_with(crate::sessions::fresh_target);
                    if let Some(uid) = &tab.session_uid {
                        target.session_uid.clone_from(uid);
                    }
                    target.task_id.clone_from(&tab.task_id);
                    target.task_session_id.clone_from(&tab.task_session_id);
                }
                pane.imported_tab = Some(tab);
                cx.notify();
            });
        }
        self.sync_task_panes(cx);
    }
}

struct LegacyAdoptionTab {
    workspace: WorkspaceId,
    workspace_target: crate::workspace_config::SavedWorkspaceTarget,
    session: crate::SessionId,
    layout_id: u64,
    target: gitterm_core::session::Target,
    tab: gitterm_core::workspace_config::WorkspaceTabConfig,
}

fn promote_adoption_tabs(
    file: &mut gitterm_core::workspace_config::WorkspacesFile,
    worktree: &std::path::Path,
    tabs: Vec<(
        crate::workspace_config::SavedWorkspaceTarget,
        gitterm_core::workspace_config::WorkspaceTabConfig,
    )>,
) -> Result<(), String> {
    for (target, tab) in tabs {
        let inside = tab
            .repo_dir
            .as_deref()
            .is_some_and(|cwd| std::path::Path::new(cwd).starts_with(worktree));
        if !inside {
            continue;
        }
        let index = target.index(file)?;
        let workspace = &mut file.workspaces[index];
        if !workspace
            .tabs
            .iter()
            .any(|saved| saved.session_uid == tab.session_uid)
        {
            workspace.tabs.push(tab);
        }
    }
    Ok(())
}

fn attach_adopted_tabs(
    file: &mut gitterm_core::workspace_config::WorkspacesFile,
    _worktree: &std::path::Path,
    task_id: &str,
    anchors: &[pb::RepoAdoptedTab],
) -> Result<std::collections::HashSet<String>, String> {
    use gitterm_core::remote::catalog::CATALOG_TAB_ID;
    let mut attached = std::collections::HashSet::new();
    for anchor in anchors {
        let Some(tab) = file
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.workspace_uid.as_ref() == Some(&anchor.workspace_uid))
            .and_then(|workspace| {
                workspace.tabs.iter_mut().find(|tab| {
                    tab.extra
                        .get(CATALOG_TAB_ID)
                        .and_then(serde_json::Value::as_str)
                        == Some(anchor.catalog_tab_id.as_str())
                })
            })
        else {
            continue;
        };
        if tab.task_id.as_deref().is_some_and(|id| id != task_id)
            || tab
                .session_uid
                .as_ref()
                .is_some_and(|uid| uid != &anchor.session_uid)
            || tab
                .task_session_id
                .as_ref()
                .is_some_and(|id| id != &anchor.task_session_id)
        {
            continue;
        }
        tab.session_uid = Some(anchor.session_uid.clone());
        tab.task_id = Some(task_id.to_owned());
        tab.task_session_id = Some(anchor.task_session_id.clone());
        attached.insert(anchor.catalog_tab_id.clone());
    }
    Ok(attached)
}

#[cfg(test)]
mod action_tests {
    use super::*;
    use ::core::prelude::v1::test;
    use gpui::TestAppContext;
    use std::path::Path;

    #[test]
    fn adoption_attaches_tabs_that_survive_the_request() {
        let root = tempfile::tempdir().unwrap();
        let worktree = root.path().join("worktree");
        std::fs::create_dir(&worktree).unwrap();
        let mut file: gitterm_core::workspace_config::WorkspacesFile =
            serde_json::from_value(serde_json::json!({
                "active_workspace": 0, "workspaces": [{
                    "workspace_uid": "fixture-workspace", "name": "Fixture",
                    "abbrev": "F", "color": "blue", "dir": root.path(),
                    "tabs": [
                        {"dir": worktree, "catalog_tab_id": "closed"},
                        {"dir": worktree, "catalog_tab_id": "kept"},
                        {"dir": worktree, "catalog_tab_id": "changed"}
                    ]
                }]
            }))
            .unwrap();
        let anchors = ["closed", "kept", "changed"].map(|id| pb::RepoAdoptedTab {
            workspace_uid: "fixture-workspace".into(),
            catalog_tab_id: id.into(),
            session_uid: format!("session-{id}"),
            task_session_id: format!("task-session-{id}"),
        });
        let tabs = &mut file.workspaces[0].tabs;
        tabs.remove(0);
        tabs[1].session_uid = Some("replacement".into());
        assert_eq!(
            attach_adopted_tabs(&mut file, &worktree, "fixture-task", &anchors).unwrap(),
            ["kept".into()].into()
        );
        let tabs = &file.workspaces[0].tabs;
        assert_eq!(tabs[0].task_id.as_deref(), Some("fixture-task"));
        assert_eq!(
            tabs[0].task_session_id.as_deref(),
            Some("task-session-kept")
        );
        assert_eq!(tabs[1].task_id, None);
    }

    #[test]
    fn live_open_uses_the_saved_tab_identity_without_duplicate_restoration() {
        let cx = &mut TestAppContext::single();
        let _test_app = crate::test_app::Cleanup::new(cx);
        let (root, shell, cx) = crate::h5_tests::fixture(cx);
        let main = root.path().join("work");
        let linked = root.path().join("linked");
        let git = |args: &[&str]| {
            let output = gitterm_core::git_status::git_command()
                .current_dir(&main)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&["add", "file.txt"]);
        git(&[
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "-qm",
            "initial",
        ]);
        git(&[
            "worktree",
            "add",
            "-q",
            "-b",
            "linked",
            linked.to_str().unwrap(),
        ]);
        let source = root.path().join("iced");
        let historical = std::fs::read(source.join("workspaces.json")).unwrap();
        let (_agent, desktop) =
            crate::chat::agent_fixture::AgentFixture::desktop(root.path(), &source);
        cx.update(|_, cx| cx.set_global(crate::workspace_config::LiveWorkspaces(desktop.clone())));
        let id = cx.read(|cx| shell.read(cx).active_workspace(cx).unwrap());
        let _repo = crate::repo_client::attach_fixture_scope(cx, &main, &[&linked]);
        let view = shell.read_with(cx, |shell, cx| {
            shell
                .active(cx)
                .panes
                .values()
                .find_map(|pane| pane.read(cx).git.clone())
                .unwrap()
        });
        view.update(cx, |view, cx| {
            view.set_visible(true, cx);
            view.show_worktrees_for_test(cx);
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !view.read_with(cx, |view, _| view.has_worktree(&linked)) {
            cx.run_until_parked();
            assert!(
                std::time::Instant::now() < deadline,
                "worktree feed did not arrive"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        for _ in 0..2 {
            cx.update(|window, cx| {
                shell.update(cx, |shell, cx| {
                    shell.git_action(id, &GitAction::OpenWorktree(linked.clone()), window, cx)
                })
            });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            loop {
                cx.run_until_parked();
                let complete = cx.read(|cx| {
                    let shell = shell.read(cx);
                    let state = shell.active(cx);
                    state.sessions.len() == 2
                        && state
                            .panes
                            .values()
                            .filter_map(|p| p.read(cx).git.as_ref())
                            .all(|view| {
                                !view
                                    .read(cx)
                                    .operations
                                    .get(&linked)
                                    .is_some_and(|op| op.busy)
                            })
                });
                if complete {
                    break;
                }
                assert!(std::time::Instant::now() < deadline, "Live open timed out");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        cx.read(|cx| {
            let shell = shell.read(cx);
            let state = shell.active(cx);
            let owner = shell.owner.read(cx);
            let saved = owner.iced_workspace(id).unwrap();
            assert_eq!(saved.tabs.len(), 1);
            let imported = owner.iced_sessions(id)[0].id;
            assert_eq!(state.active_session, Some(imported));
            assert!(
                !state.store.terminals.as_ref().unwrap().iter().any(|t| state
                    .store
                    .session_names
                    .get(&t.id)
                    == Some(&imported)),
                "V6 owns this tab's restore; no second local terminal entry"
            );
            assert_eq!(
                state.panes[&crate::session_pane_id(imported)]
                    .read(cx)
                    .session
                    .as_ref()
                    .unwrap()
                    .session_uid,
                saved.tabs[0].session_uid.as_deref().unwrap()
            );
            let committed = desktop.latest_catalog().unwrap();
            assert_eq!(committed.workspaces[0].tabs.len(), 1);
            assert_eq!(
                committed.workspaces[0].tabs[0].dir,
                linked.to_string_lossy()
            );
        });
        assert_eq!(
            std::fs::read(source.join("workspaces.json")).unwrap(),
            historical
        );
    }

    #[test]
    fn review_regression_f3_shared_canonical_guard_and_background_ownership_recheck() {
        let root = tempfile::tempdir_in("/private/tmp").unwrap();
        let path = root.path().join("linked");
        std::fs::create_dir(&path).unwrap();
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(&path, &alias).unwrap();
        let shared = WorktreeOperations::default();
        let other_workspace = shared.clone();
        // RepoWorktrees delivers a host-resolved checkout path to both views.
        let canonical = alias.canonicalize().unwrap();
        let adopting = shared.begin(&path).unwrap();
        assert!(other_workspace.begin(&canonical).is_err());
        drop(adopting);
        let _removing = other_workspace.begin(&canonical).unwrap();
        recheck_removal_ownership(
            &crate::data::TaskSource::iced(root.path()),
            root.path(),
            &path,
        )
        .unwrap();
        let mut tasks =
            gitterm_core::tasks::TaskStore::load(root.path().join("tasks.json")).unwrap();
        let mut task = crate::tasks::fixture_task("owned", "Placeholder", "task/placeholder");
        task.worktree.path = Some(path.clone());
        task.worktree.state = gitterm_core::tasks::TaskWorktreeState::Ready;
        tasks.insert(task).unwrap();
        assert!(
            recheck_removal_ownership(
                &crate::data::TaskSource::iced(root.path()),
                root.path(),
                &path
            )
            .unwrap_err()
            .contains("belongs to task")
        );
        assert!(path.is_dir());
    }

    fn saved_worktree_fixture(saved_linked: bool) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let root = tempfile::tempdir_in("/private/tmp").unwrap();
        let main = root.path().join("main");
        let linked = root.path().join("linked");
        std::fs::create_dir(&main).unwrap();
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec![
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "--allow-empty",
                "-qm",
                "initial",
            ],
            vec![
                "worktree",
                "add",
                "-q",
                "-b",
                "task/placeholder",
                linked.to_str().unwrap(),
            ],
        ] {
            let output = gitterm_core::git_status::git_command()
                .current_dir(&main)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let linked_alias = root.path().join("linked-alias");
        std::os::unix::fs::symlink(&linked, &linked_alias).unwrap();
        let source = root.path().join("iced");
        std::fs::create_dir(&source).unwrap();
        let mut tabs = vec![serde_json::json!({"dir":main, "session_uid":"main-shell"})];
        if saved_linked {
            tabs.push(serde_json::json!({
                "dir": linked_alias, "repo_dir": linked_alias, "session_uid": "linked-shell"
            }));
        }
        std::fs::write(source.join("workspaces.json"), serde_json::json!({"active_workspace":0,"workspaces":[{
            "name":"Placeholder", "abbrev":"P", "color":"blue", "dir":main, "repos":[main], "tabs":tabs
        }]}).to_string()).unwrap();
        (root, main, linked)
    }

    #[gpui::test]
    fn review_regression_f5_open_after_restart_focuses_imported_worktree_tab(
        cx: &mut TestAppContext,
    ) {
        open_worktree_through_agent(cx, false);
    }

    #[gpui::test]
    fn older_agent_without_folder_facts_still_opens_a_worktree(cx: &mut TestAppContext) {
        open_worktree_through_agent(cx, true);
    }

    fn open_worktree_through_agent(cx: &mut TestAppContext, older: bool) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        cx.background_executor.allow_parking();
        cx.update(gpui_component::init);
        let (root, main, linked) = saved_worktree_fixture(!older);
        let source = root.path().join("iced");
        use crate::chat::agent_fixture::{AgentFixture, STAGE4_FIXTURE_KEYCHAIN_LIBRARY};
        let home = root.path().join("home");
        let presentation = root.path().join("presentation");
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(&presentation).unwrap();
        crate::stage4_trace_tests::build_library(
            root.path(),
            &root.path().join(STAGE4_FIXTURE_KEYCHAIN_LIBRARY),
            "stage4_agent_isolation.c",
            &[
                "-Wno-deprecated-declarations",
                "-framework",
                "CoreFoundation",
                "-framework",
                "Security",
            ],
        );
        let agent =
            AgentFixture::start_for_stage4_audit(&home, &source, root.path(), &presentation);
        let desktop = agent.connect_desktop(&source, &root.path().join("desktop-presentation"));
        let file = desktop.committed_workspaces().wait().unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let mut owner_root = agent.state_dir.clone();
        let stop_old = older.then(|| {
            owner_root = root.path().join("old-agent");
            std::fs::create_dir(&owner_root).unwrap();
            runtime.block_on(crate::local_agent::lifecycle::agent_without_folder_facts(
                &owner_root,
            ))
        });
        cx.update(|cx| {
            cx.set_global(crate::local_agent::lifecycle::HealthHub::fixture(
                runtime.handle().clone(),
                owner_root,
            ));
            cx.set_global(crate::workspace_config::LiveWorkspaces(desktop.clone()));
        });
        let mut store = crate::preview::tests::guarded_store(&root.path().join("preview"));
        let catalog = crate::workspace_config::IcedCatalog::from_document(&source, file);
        let model = crate::WorkspaceStatus::from_iced(&catalog);
        store.iced = Some(catalog);
        let layout = store.guard.as_ref().unwrap().preview().layout();
        let (shell, cx) = cx.add_window_view(|window, cx| {
            let owner = cx.new(|cx| crate::WorkspaceOwner::new(model, Some(store), cx));
            crate::Shell::with_owner(
                Rc::new(crate::data::LocalData(owner.clone())),
                owner,
                &layout,
                true,
                window,
                cx,
            )
            .unwrap()
        });
        let _repo = crate::repo_client::attach_fixture_scope(cx, &main, &[&linked]);
        let view = shell.read_with(cx, |shell, cx| {
            shell
                .active(cx)
                .panes
                .values()
                .find_map(|pane| pane.read(cx).git.clone())
                .unwrap()
        });
        view.update(cx, |view, cx| {
            view.set_visible(true, cx);
            view.show_worktrees_for_test(cx);
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !view.read_with(cx, |view, _| view.has_worktree(&linked)) {
            cx.run_until_parked();
            assert!(
                std::time::Instant::now() < deadline,
                "worktree feed did not arrive"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let alias = root.path().join("linked-alias");
        // Only FolderFacts knows this spelling. The repo-key stream only
        // publishes the configured repo and workspace folders.
        let keys = desktop.repo_keys().unwrap();
        assert!(keys.canonical_path(alias.to_str().unwrap()).is_none());
        assert!(keys.canonical_path(linked.to_str().unwrap()).is_none());
        let imported = cx.read(|cx| {
            let shell = shell.read(cx);
            let session = shell.active(cx).sessions.get(1)?;
            assert!(
                shell.active(cx).panes[&crate::session_pane_id(session.id)]
                    .read(cx)
                    .task_folder(cx)
                    .is_none()
            );
            Some(session.id)
        });
        for _ in 0..2 {
            cx.update(|window, cx| {
                shell.update(cx, |shell, cx| {
                    shell.live_worktree_action(
                        WorkspaceId::fixture(1),
                        &GitAction::OpenWorktree(linked.clone()),
                        window,
                        cx,
                    )
                })
            });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            loop {
                cx.run_until_parked();
                if cx.read(|cx| {
                    let active = shell.read(cx).active(cx);
                    active.sessions.get(1).is_some_and(|session| {
                        active.active_session == Some(session.id)
                            && imported.is_none_or(|imported| session.id == imported)
                    })
                }) {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "saved tab did not focus: {:?}, {:?}",
                    cx.read(|cx| shell.read(cx).owner.read(cx).error.clone()),
                    desktop.committed_workspaces().wait().map(|file| (
                        file.workspaces[0].active_tab,
                        file.workspaces[0]
                            .tabs
                            .iter()
                            .map(|tab| tab.dir.clone())
                            .collect::<Vec<_>>(),
                    )),
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        cx.read(|cx| {
            let shell = shell.read(cx);
            assert_eq!(shell.active(cx).sessions.len(), 2);
            if let Some(imported) = imported {
                assert!(matches!(
                    shell.active(cx).panes[&crate::session_pane_id(imported)]
                        .read(cx)
                        .content,
                    crate::pane::PaneContent::IcedSession(_)
                ));
            }
        });
        let saved = desktop.committed_workspaces().wait().unwrap();
        assert_eq!(saved.workspaces[0].tabs.len(), 2);
        let expected = if older { linked } else { alias };
        assert_eq!(Path::new(&saved.workspaces[0].tabs[1].dir), expected);
        if let Some(stop) = stop_old {
            runtime
                .block_on(async {
                    tokio::time::timeout(std::time::Duration::from_secs(5), stop).await
                })
                .expect("Open Worktree should connect to the older agent");
        }
    }

    #[gpui::test]
    fn force_is_offered_only_for_a_failed_normal_removal(cx: &mut TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        let path = PathBuf::from("/fixture/linked");
        let view = cx.new(|cx| {
            GitView::new(
                WorkspaceId::fixture(1),
                Rc::new(crate::data::SampleData),
                cx,
            )
        });
        view.update(cx, |view, cx| {
            assert!(view.begin_operation(&path, true, cx).is_err());
            view.begin_operation(&path, false, cx).unwrap();
            assert!(view.begin_operation(&path, false, cx).is_err());
            view.finish_operation(
                &path,
                Err("contains modified or untracked files, use --force".into()),
                true,
                cx,
            );
            let error = view.begin_operation(&path, true, cx).unwrap();
            assert!(
                error
                    .as_deref()
                    .is_some_and(gitterm_core::task_worktree::offer_force)
            );
            view.finish_operation(&path, Err("not registered".into()), true, cx);
            assert!(view.begin_operation(&path, true, cx).is_err());
        });
    }
}

#[cfg(test)]
mod tab_context_tests {
    use super::*;
    use crate::{
        WorkspaceOwner,
        data::{LocalData, SessionId},
        workspace_status::WorkspaceStatus,
    };
    use ::core::prelude::v1::test;

    #[gpui::test]
    fn tab_context_gap3_git_mode_and_selection_return_with_the_tab(cx: &mut TestAppContext) {
        let _app = crate::test_app::Cleanup::new(cx);
        cx.background_executor.allow_parking();
        cx.update(gpui_component::init);
        let root = tempfile::tempdir().unwrap();
        let mut model = WorkspaceStatus::default();
        let workspace = model.add(root.path().into(), std::time::Instant::now());
        let first = SessionId::fixture(41);
        let second = SessionId::fixture(42);
        model.active_sessions.insert(workspace, first);
        let owner = cx.new(|cx| WorkspaceOwner::new(model, None, cx));
        let view = cx.new(|cx| GitView::new(workspace, Rc::new(LocalData(owner.clone())), cx));
        view.update(cx, |view, cx| {
            view.sync_session(cx);
            view.mode = Mode::Worktrees;
            view.selected = Some(Selection::Branch("feature".into()));
            view.selected_file = Some(("file.txt".into(), true));
        });
        for (id, expected) in [(second, false), (first, true)] {
            owner.update(cx, |owner, cx| {
                owner.model.active_sessions.insert(workspace, id);
                cx.notify();
            });
            cx.run_until_parked();
            view.read_with(cx, |view, _| {
                assert_eq!(view.mode == Mode::Worktrees, expected);
                assert_eq!(
                    view.selected,
                    expected.then(|| Selection::Branch("feature".into()))
                );
                assert_eq!(
                    view.selected_file,
                    expected.then(|| ("file.txt".into(), true))
                );
            });
        }
    }
    #[gpui::test]
    fn tab_context_task_changes_selects_the_new_tab_before_owner_notification(
        cx: &mut TestAppContext,
    ) {
        let _app = crate::test_app::Cleanup::new(cx);
        cx.background_executor.allow_parking();
        cx.update(gpui_component::init);
        let root = tempfile::tempdir().unwrap();
        let checkout = tempfile::tempdir().unwrap();
        let mut model = WorkspaceStatus::default();
        let workspace = model.add(root.path().into(), std::time::Instant::now());
        let first = SessionId::fixture(41);
        let second = SessionId::fixture(42);
        model.active_sessions.insert(workspace, first);
        let owner = cx.new(|cx| WorkspaceOwner::new(model, None, cx));
        let view = cx.new(|cx| GitView::new(workspace, Rc::new(LocalData(owner.clone())), cx));
        view.update(cx, |view, cx| {
            view.sync_session(cx);
            view.mode = Mode::Worktrees;
        });
        owner.update(cx, |owner, cx| {
            owner.model.active_sessions.insert(workspace, second);
            owner.model.workspaces[0].root = checkout.path().into();
            cx.notify();
        });
        // Task navigation opens Changes synchronously; the owner observer runs later.
        view.update(cx, |view, cx| view.show_changes(cx));
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert!(view.changes_selected());
            assert_eq!(view.root(cx).as_deref(), Some(checkout.path()));
        });
        owner.update(cx, |owner, cx| {
            owner.model.active_sessions.insert(workspace, first);
            owner.model.workspaces[0].root = root.path().into();
            cx.notify();
        });
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert_eq!(view.mode, Mode::Worktrees);
            assert_eq!(view.root(cx).as_deref(), Some(root.path()));
        });
    }
}
