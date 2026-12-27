//! Iced's flat directory browser; filesystem work stays with WorkspaceOwner.
use crate::{
    WorkspaceOwner,
    data::{FileNode, SessionId, ShellData, WorkspaceId},
    files::{Entry, Row},
    theme::{LABEL_FONT, LABEL_LINE_HEIGHT, Palette},
};
use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_component::ActiveTheme;
use std::{collections::HashMap, path::PathBuf, rc::Rc};

pub(crate) struct FileViewerClosed(pub WorkspaceId);
impl EventEmitter<FileViewerClosed> for WorkspaceOwner {}

#[derive(Clone)]
enum EntryAction {
    Directory(PathBuf),
    Open(PathBuf),
}
#[derive(Clone)]
struct Navigation {
    directory: PathBuf,
    source_root: PathBuf,
    browsing_root: Option<PathBuf>,
    selected_file: Option<PathBuf>,
}

pub(crate) struct FilesView {
    remote_navigation: Option<crate::files::RemoteNavigation>,
    remote: bool,
    owner: Option<Entity<WorkspaceOwner>>,
    workspace: WorkspaceId,
    actions: HashMap<SharedString, EntryAction>,
    rows: Vec<Row>,
    roots: Option<Vec<PathBuf>>,
    docs_target: Option<(String, PathBuf)>,
    docs_available: bool,
    browsing_root: Option<PathBuf>,
    directory: PathBuf,
    source_root: PathBuf,
    selected_file: Option<PathBuf>,
    samples: Vec<FileNode>,
    session: Option<SessionId>,
    terminal_dir: Option<PathBuf>,
    navigation: HashMap<Option<SessionId>, Navigation>,
}
#[cfg(test)]
impl EventEmitter<crate::content::actions::OpenEditor> for FilesView {}
impl FilesView {
    #[cfg(test)]
    pub(crate) fn selected_file(&self) -> Option<&std::path::Path> {
        self.selected_file.as_deref()
    }
    pub(crate) fn new(
        workspace: WorkspaceId,
        data: Rc<dyn ShellData>,
        cx: &mut Context<Self>,
    ) -> Self {
        let owner = data.local_owner();
        let remote = owner.as_ref().is_some_and(|owner| {
            owner
                .read(cx)
                .model
                .workspaces
                .iter()
                .any(|w| w.id == workspace && w.remote)
        });
        let roots = owner.as_ref().and_then(|owner| {
            let saved = owner.read(cx).iced_workspace(workspace)?;
            let work = !remote && gitterm_core::work::catalog::is_work(&saved.chats, false);
            work.then(|| work_roots(&saved.repos, None))
        });
        let directory = owner
            .as_ref()
            .and_then(|owner| {
                owner
                    .read(cx)
                    .files
                    .get(&workspace)
                    .map(|tree| tree.root.clone())
            })
            .or_else(|| {
                if !remote {
                    return None;
                }
                let owner = owner.as_ref()?.read(cx);
                Some(PathBuf::from(&owner.iced_workspace(workspace)?.dir))
            })
            .or_else(|| data.terminal_cwd(workspace, cx))
            .unwrap_or_default();
        let source_root = owner
            .as_ref()
            .and_then(|owner| {
                if !remote {
                    return None;
                }
                match &owner.read(cx).iced_workspace(workspace)?.location {
                    Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent {
                        root,
                        ..
                    }) => Some(PathBuf::from(root)),
                    _ => None,
                }
            })
            .or_else(|| {
                owner.as_ref().and_then(|owner| {
                    owner
                        .read(cx)
                        .model
                        .workspaces
                        .iter()
                        .find(|local| local.id == workspace)
                        .map(|local| local.root.clone())
                })
            })
            .unwrap_or_else(|| directory.clone());
        let mut this = Self {
            remote,
            remote_navigation: None,
            owner,
            workspace,
            actions: HashMap::new(),
            rows: vec![],
            roots,
            docs_target: None,
            docs_available: false,
            browsing_root: None,
            source_root,
            directory,
            selected_file: None,
            samples: vec![],
            session: None,
            terminal_dir: None,
            navigation: HashMap::new(),
        };
        if let Some(owner) = this.owner.clone() {
            cx.observe(&owner, |this, _, cx| this.sync(cx)).detach();
            cx.subscribe(
                &owner,
                |this, _, event: &crate::owner::FileListingStale, cx| {
                    if event.0 == this.workspace {
                        this.sync(cx);
                    }
                },
            )
            .detach();
            cx.subscribe(
                &owner,
                |this, _, published: &crate::owner::CatalogPublished, cx| {
                    if published.changed_files.contains(&this.workspace) {
                        this.sync(cx);
                    }
                },
            )
            .detach();
            cx.subscribe(&owner, |this, _, event: &crate::FileOpen, cx| {
                if event.workspace == this.workspace {
                    this.selected_file = event.from_files.then(|| event.path.clone());
                    cx.notify();
                }
            })
            .detach();
            cx.subscribe(&owner, |this, _, event: &FileViewerClosed, cx| {
                if event.0 == this.workspace {
                    this.selected_file = None;
                    cx.notify();
                }
            })
            .detach();
            let show_hidden = owner
                .read(cx)
                .iced_catalog()
                .map(|catalog| {
                    crate::workspace_config::load_iced_settings_from(&catalog.source).show_hidden
                })
                .unwrap_or(true);
            owner.update(cx, |owner, _| {
                owner
                    .files
                    .entry(workspace)
                    .or_default()
                    .set_show_hidden(show_hidden)
            });
            // Replace any startup listing requested before the saved setting was read.
            this.refresh_work_roots(cx);
            this.navigate(this.directory.clone(), cx);
        } else {
            this.samples = data.files(workspace, cx);
            this.sync(cx);
        }
        this
    }
    fn browse_root(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        self.browsing_root = Some(root.clone());
        self.source_root = root.clone();
        if let Some(owner) = &self.owner {
            owner.update(cx, |owner, cx| {
                if !self.remote
                    && let Some(tab) = self
                        .session
                        .and_then(|id| owner.model.session_contexts.get_mut(&id))
                {
                    tab.panel_repo = Some(root.clone());
                    let root = tab.panel_root();
                    owner.dispatch(
                        crate::workspace_status::Intent::ContextChanged {
                            workspace: self.workspace,
                            root,
                        },
                        std::time::Instant::now(),
                        cx,
                    );
                }
            });
        }
        self.navigate(root, cx);
    }
    fn all_folders(&mut self, cx: &mut Context<Self>) {
        self.browsing_root = None;
        if let Some(owner) = &self.owner {
            owner.update(cx, |owner, cx| {
                if !self.remote
                    && let Some(tab) = self
                        .session
                        .and_then(|id| owner.model.session_contexts.get_mut(&id))
                {
                    // Iced's OpenRepoPanel(Files, None) clears the panel override,
                    // not just the rendered list. Otherwise sync reopens the repo.
                    tab.panel_repo = None;
                    let root = tab.panel_root();
                    owner.dispatch(
                        crate::workspace_status::Intent::ContextChanged {
                            workspace: self.workspace,
                            root,
                        },
                        std::time::Instant::now(),
                        cx,
                    );
                }
                cx.notify();
            });
        }
        self.sync(cx);
    }
    fn navigate(&mut self, directory: PathBuf, cx: &mut Context<Self>) {
        self.directory = directory.clone();
        if let Some(owner) = &self.owner {
            let changed = owner.update(cx, |owner, cx| {
                let mut changed = false;
                if !self.remote
                    && let Some(tab) = self
                        .session
                        .and_then(|id| owner.model.session_contexts.get_mut(&id))
                    && tab.task_root.is_none()
                    && !tab
                        .panel_repo
                        .as_ref()
                        .is_some_and(|root| directory.starts_with(root))
                    && !tab
                        .follow
                        .panel_root()
                        .is_some_and(|root| directory.starts_with(root))
                {
                    changed = tab.cwd != directory;
                    tab.cwd = directory.clone();
                }
                owner
                    .files
                    .entry(self.workspace)
                    .or_default()
                    .set_root(directory.clone());
                owner.toggle_directory(self.workspace, directory.clone(), cx);
                changed
            });
            if changed {
                self.persist_directory(directory, cx);
            }
        }
        self.sync(cx);
    }
    fn persist_directory(&self, directory: PathBuf, cx: &mut Context<Self>) {
        let Some(store) = cx
            .try_global::<crate::workspace_config::LiveWorkspaces>()
            .map(|store| store.0.clone())
        else {
            return;
        };
        let Some(owner) = self.owner.clone() else {
            return;
        };
        let Some((binding, tab)) = self.session.and_then(|id| {
            let owner = owner.read(cx);
            let row = owner.saved_workspace_for_edit(self.workspace).ok()?;
            let tab = owner.iced_tab(self.workspace, id)?;
            Some((
                crate::workspace_config::SavedWorkspaceTarget::of(row),
                crate::workspace_config::SavedTabTarget::of(tab),
            ))
        }) else {
            return;
        };
        let root = store.root().to_path_buf();
        let save = store.try_edit_workspaces(move |file| {
            let index = binding.index(file)?;
            let tabs = &mut file.workspaces[index].tabs;
            let index = tab
                .index(tabs)?
                .ok_or("Browse directory: session is no longer saved")?;
            tabs[index].dir = directory.to_string_lossy().into_owned();
            Ok(())
        });
        let work = cx
            .background_executor()
            .spawn(async move { save.wait_ordered() });
        cx.spawn(async move |_, cx| {
            let saved = work.await;
            owner.update(cx, |owner, cx| match saved {
                Ok(file) => {
                    owner.apply_desktop_ack(&root, file, cx);
                }
                Err(error) => {
                    owner.error = Some(format!("Save session directory: {error}"));
                    cx.notify();
                }
            });
        })
        .detach();
    }
    fn parent(&self) -> Option<PathBuf> {
        if let Some(navigation) = &self.remote_navigation {
            return navigation.parent.clone();
        }
        self.directory
            .parent()
            .filter(|parent| parent.starts_with(&self.source_root))
            .map(|parent| parent.to_path_buf())
    }
    fn refresh_work_roots(&mut self, cx: &mut Context<Self>) {
        use crate::content::client::{OwnerAgent, Target, run};
        let Some(owner) = &self.owner else {
            return;
        };
        let host = owner.read(cx);
        let Some(saved) = host.iced_workspace(self.workspace) else {
            return;
        };
        let saved = (!self.remote && gitterm_core::work::catalog::is_work(&saved.chats, false))
            .then_some(saved);
        let target = saved.and_then(|saved| {
            Some((
                saved.workspace_uid.clone()?,
                PathBuf::from(&saved.dir).join("docs"),
            ))
        });
        let changed = target != self.docs_target;
        if changed {
            self.docs_available = false;
            self.docs_target = target.clone();
        }
        self.roots = saved.map(|saved| {
            let docs = PathBuf::from(&saved.dir).join("docs");
            let available = self.docs_available;
            #[cfg(test)]
            let available = available
                || cx
                    .try_global::<crate::content::client::FixtureFolders>()
                    .is_some_and(|fixture| docs.starts_with(&fixture.0) && docs.is_dir());
            work_roots(&saved.repos, available.then_some(docs))
        });
        if !changed {
            return;
        }
        let (Some((uid, dir)), Some(runtime), Ok(agent)) =
            (target, host.repo_executor(), OwnerAgent::for_app(cx))
        else {
            return;
        };
        let Ok(request) = Target::new(uid.clone(), "docs".into(), &dir, &dir) else {
            return;
        };
        cx.spawn(async move |view, cx| {
            if run(runtime.handle(), async move {
                request.list(&agent.connect().await?, false).await
            })
            .await
            .is_ok()
            {
                _ = view.update(cx, |view, cx| {
                    if view.docs_target.as_ref() == Some(&(uid, dir)) {
                        view.docs_available = true;
                        view.refresh_work_roots(cx);
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn sync(&mut self, cx: &mut Context<Self>) {
        self.actions.clear();
        if let Some(owner) = self.owner.clone() {
            let (session, root, initial, terminal_dir, overridden) = {
                let owner = owner.read(cx);
                let session = owner.model.active_sessions.get(&self.workspace).copied();
                let tab = session.and_then(|id| owner.model.session_contexts.get(&id));
                (
                    session,
                    if self.remote {
                        Some(self.source_root.clone())
                    } else {
                        tab.map(|tab| tab.panel_root())
                    },
                    tab.map(|tab| tab.cwd.clone()),
                    tab.and_then(|tab| tab.terminal_dir.clone()),
                    tab.is_some_and(|tab| {
                        tab.task_root.is_some()
                            || tab.panel_repo.is_some()
                            || tab.follow.panel_root().is_some()
                    }),
                )
            };
            if !self.remote
                && session == self.session
                && (terminal_dir != self.terminal_dir
                    || terminal_dir
                        .as_ref()
                        .is_some_and(|cwd| initial.as_ref() == Some(cwd) && self.directory != *cwd))
                && !overridden
                && let Some(cwd) = initial.as_ref()
            {
                self.directory = cwd.clone();
                self.browsing_root = None;
                self.selected_file = None;
            }
            self.terminal_dir = terminal_dir;
            if session != self.session {
                self.navigation.insert(
                    self.session,
                    Navigation {
                        directory: self.directory.clone(),
                        source_root: self.source_root.clone(),
                        browsing_root: self.browsing_root.clone(),
                        selected_file: self.selected_file.clone(),
                    },
                );
                self.session = session;
                if let Some(nav) = self.navigation.get(&session) {
                    self.directory = nav.directory.clone();
                    self.source_root = nav.source_root.clone();
                    self.browsing_root = nav.browsing_root.clone();
                    self.selected_file = nav.selected_file.clone();
                } else {
                    self.directory = if overridden {
                        root.clone()
                    } else {
                        initial.clone()
                    }
                    .unwrap_or_else(|| self.directory.clone());
                    self.source_root = root.clone().unwrap_or_else(|| self.source_root.clone());
                    self.browsing_root = None;
                    self.selected_file = None;
                }
            }
            if let Some(root) = root
                && root != self.source_root
            {
                if !self.directory.starts_with(&root)
                    || (overridden && self.directory.starts_with(&self.source_root))
                {
                    self.directory = root.clone();
                }
                self.source_root = root;
                self.browsing_root = None;
            }
            if !self.remote
                && let Some(tab) =
                    session.and_then(|id| owner.read(cx).model.session_contexts.get(&id))
            {
                // Iced shows All folders only for an explicit repo selection;
                // a task or followed worktree does not select a Files root.
                self.browsing_root = tab.panel_repo.clone();
            }
            self.refresh_work_roots(cx);
            if let Some(tree) = owner.read(cx).files.get(&self.workspace)
                && tree.root == self.directory
                && let Some(navigation) = tree.remote_navigation()
            {
                self.directory = navigation.current.clone();
            }
            if owner
                .read(cx)
                .files
                .get(&self.workspace)
                .is_some_and(|tree| tree.root != self.directory)
            {
                self.navigate(self.directory.clone(), cx);
                return;
            }
            self.remote_navigation = owner
                .read(cx)
                .files
                .get(&self.workspace)
                .and_then(|tree| tree.remote_navigation())
                .cloned();
            let rows = owner
                .read(cx)
                .files
                .get(&self.workspace)
                .map(|tree| tree.rows())
                .unwrap_or_default();
            // The owner's shared tree API pages reads. Finish them automatically:
            // Iced exposes the complete directory, never an actionable pager.
            let more = rows
                .iter()
                .any(|row| matches!(row, Row::More { depth: 0, .. }));
            let loading = rows
                .iter()
                .any(|row| matches!(row, Row::Loading { depth: 0 }));
            let error = rows
                .iter()
                .any(|row| matches!(row, Row::Error { depth: 0, .. }));
            if more && !error {
                self.rows = vec![Row::Loading { depth: 0 }];
                if !loading {
                    owner.update(cx, |owner, cx| {
                        owner.more_files(self.workspace, self.directory.clone(), cx)
                    });
                }
            } else {
                self.rows = rows
                    .into_iter()
                    .filter(|row| match row {
                        Row::Entry { depth, .. }
                        | Row::Loading { depth }
                        | Row::Empty { depth }
                        | Row::Error { depth, .. } => *depth == 0,
                        Row::More { .. } => false,
                    })
                    .collect();
            }
        } else {
            let mut nodes = &self.samples;
            if let Ok(relative) = self.directory.strip_prefix(&self.source_root) {
                for name in relative.components() {
                    nodes = nodes
                        .iter()
                        .find(|node| node.name == name.as_os_str().to_string_lossy())
                        .map(|node| &node.children)
                        .expect("sample navigation only uses existing directories");
                }
            }
            self.rows = nodes
                .iter()
                .map(|node| Row::Entry {
                    entry: Entry {
                        path: self.directory.join(&node.name),
                        name: node.name.clone(),
                        is_dir: !node.children.is_empty(),
                    },
                    expanded: false,
                    depth: 0,
                })
                .collect();
        }
        for row in &self.rows {
            if let Row::Entry { entry, .. } = row {
                self.actions.insert(
                    entry_id(entry),
                    if entry.is_dir {
                        EntryAction::Directory(entry.path.clone())
                    } else {
                        EntryAction::Open(entry.path.clone())
                    },
                );
            }
        }
        cx.notify();
    }
    fn activate(&mut self, id: &SharedString, cx: &mut Context<Self>) {
        match self.actions.get(id).cloned() {
            Some(EntryAction::Directory(path)) => self.navigate(path, cx),
            Some(EntryAction::Open(path)) => {
                self.selected_file = Some(path.clone());
                if let Some(owner) = &self.owner {
                    owner.update(cx, |owner, cx| owner.open_file(self.workspace, path, cx));
                }
                cx.notify();
            }
            None => {}
        }
    }
    fn edit_file(&self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if self.remote {
            return;
        }
        let request = crate::content::actions::OpenEditor::terminal(path);
        #[cfg(test)]
        cx.emit(request.clone());
        window.dispatch_action(Box::new(request), cx);
    }
}
fn entry_id(entry: &Entry) -> SharedString {
    format!("entry:{:?}", entry.path).into()
}

// Plain rows avoid Button's internally centered child. Iced uses an 8px
// outer inset and [4, 8] button padding, with no tree indentation.
fn file_button(id: impl Into<ElementId>) -> Stateful<Div> {
    div()
        .id(id)
        .role(Role::Button)
        .flex_shrink_0()
        .flex()
        .items_start()
        .gap(px(4.))
        .px(px(8.))
        .py(px(4.))
        .cursor_pointer()
}
fn file_icon_color(name: &str, p: Palette) -> u32 {
    match std::path::Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
    {
        "ts" | "tsx" => p.blue,
        "js" | "jsx" | "json" => p.yellow,
        "md" => p.green,
        "rs" => p.peach,
        "toml" | "yml" | "yaml" => p.teal,
        "css" | "scss" => {
            if p.base == Palette::for_mode(true).base {
                0xcba6f7
            } else {
                0x8839ef
            }
        }
        "html" => p.red,
        _ => p.subtext0,
    }
}
impl Render for FilesView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::current(cx);
        let font: f32 = cx.theme().font_size.into();
        let mut body = div()
            .id("files-browser")
            .size_full()
            .flex()
            .flex_col()
            .font_family(LABEL_FONT)
            .text_size(px(font))
            .line_height(relative(LABEL_LINE_HEIGHT))
            .text_color(rgb(p.text));
        let mut listing = div()
            .id("files-list")
            .debug_selector(|| "files-list".into())
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .items_start()
            .gap(px(2.))
            .p(px(8.));
        if let Some(roots) = &self.roots {
            if self.browsing_root.is_none() {
                for (ix, root) in roots.iter().enumerate() {
                    let root = root.clone();
                    let label = format!(
                        "{}/",
                        root.file_name()
                            .unwrap_or(root.as_os_str())
                            .to_string_lossy()
                    );
                    listing = listing.child(
                        file_button(("files-root", ix))
                            .debug_selector(move || format!("files-root-{ix}"))
                            .w_full()
                            .text_color(rgb(p.blue))
                            .aria_label(format!("📁 {label}"))
                            .child(
                                div()
                                    .w(px(24.))
                                    .flex_shrink_0()
                                    .debug_selector(move || format!("files-root-icon-{ix}"))
                                    .child("📁"),
                            )
                            .child(label)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.browse_root(root.clone(), cx)
                            })),
                    );
                }
                return body.child(listing);
            }
            body = body.child(
                div().flex().flex_shrink_0().p(px(4.)).child(
                    file_button("files-all-folders")
                        .debug_selector(|| "files-all-folders".into())
                        .aria_label("← All folders")
                        .hover(move |row| row.bg(rgb(p.overlay)))
                        .text_size(px(font - 1.))
                        .text_color(rgb(p.blue))
                        .child(
                            div()
                                .debug_selector(|| "files-all-folders-label".into())
                                .child("← All folders"),
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.all_folders(cx))),
                ),
            );
        }
        let root_name = self
            .source_root
            .file_name()
            .unwrap_or(self.source_root.as_os_str())
            .to_string_lossy();
        let relative = self
            .directory
            .strip_prefix(&self.source_root)
            .unwrap_or(&self.directory);
        let display = if let Some(navigation) = &self.remote_navigation {
            navigation.display.clone()
        } else if relative.as_os_str().is_empty() {
            format!("{root_name}/")
        } else {
            format!("{root_name}/{}/", relative.display())
        };
        listing = listing.child(
            div()
                .flex_shrink_0()
                .py(px(4.))
                .text_color(rgb(p.blue))
                .child(display),
        );
        if let Some(parent) = self.parent() {
            listing = listing.child(
                file_button("files-parent")
                    .debug_selector(|| "files-parent".into())
                    .gap(px(8.))
                    .text_color(rgb(p.subtext0))
                    .aria_label(".. (parent)")
                    .child(
                        div()
                            .w(px(20.))
                            .debug_selector(|| "files-parent-icon".into())
                            .child(".."),
                    )
                    .child(div().text_size(px(font - 1.)).child("(parent)"))
                    .on_click(cx.listener(move |this, _, _, cx| this.navigate(parent.clone(), cx))),
            );
        }
        for (ix, row) in self.rows.iter().enumerate() {
            match row {
                Row::Entry { entry, .. } => {
                    let id = entry_id(entry);
                    let selected =
                        !entry.is_dir && self.selected_file.as_ref() == Some(&entry.path);
                    let label = format!("{}{}", entry.name, if entry.is_dir { "/" } else { "" });
                    let button = file_button(id.clone())
                        .debug_selector(move || format!("files-entry-{ix}"))
                        .flex_1()
                        .min_w_0()
                        .when(selected, |row| {
                            row.bg(rgb(p.blue))
                                .rounded(px(6.))
                                .hover(move |row| row.bg(rgb(p.blue).blend(rgba(0xffffff26))))
                        })
                        .text_color(rgb(if selected {
                            0xffffff
                        } else if entry.is_dir {
                            p.blue
                        } else {
                            p.text
                        }))
                        .aria_label(if entry.is_dir {
                            format!("📁 {label}")
                        } else {
                            label.clone()
                        })
                        .child(
                            div()
                                .w(px(24.))
                                .flex_shrink_0()
                                .text_color(rgb(if entry.is_dir {
                                    p.blue
                                } else {
                                    file_icon_color(&entry.name, p)
                                }))
                                .debug_selector(move || format!("files-icon-{ix}"))
                                .child(if entry.is_dir { "📁" } else { "  " }),
                        )
                        .child(
                            div()
                                .debug_selector(move || format!("files-name-{ix}"))
                                .child(label),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| this.activate(&id, cx)));
                    let mut row = div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .w_full()
                        .when(entry.is_dir, |row| row.bg(rgb(p.base)))
                        .child(button);
                    if !entry.is_dir {
                        let edit_path = entry.path.clone();
                        row = row.child(
                            file_button(("files-edit", ix))
                                .debug_selector(move || format!("files-edit-{ix}"))
                                .px(px(6.))
                                .flex_shrink_0()
                                .text_size(px(font - 1.))
                                .text_color(rgb(p.subtext0))
                                .aria_label(format!("Edit {}", entry.name))
                                .child("✎")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.edit_file(edit_path.clone(), window, cx)
                                })),
                        );
                    }
                    listing = listing.child(row);
                }
                Row::Loading { .. } => {
                    listing = listing.child(
                        div()
                            .text_size(px(font - 1.))
                            .text_color(rgb(p.subtext0))
                            .child("Loading..."),
                    )
                }
                Row::Empty { .. } => {
                    listing =
                        listing.child(div().text_color(rgb(p.subtext0)).child("Empty directory"))
                }
                Row::Error { message, .. } => {
                    listing = listing.child(
                        div()
                            .w_full()
                            .px(px(8.))
                            .py(px(6.))
                            .rounded(px(6.))
                            .bg(rgb(p.red).opacity(0.12))
                            .text_size(px(font - 1.))
                            .text_color(rgb(p.red))
                            .child(message.clone()),
                    )
                }
                Row::More { .. } => unreachable!("pager rows are consumed by sync"),
            }
        }
        body.child(listing)
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "review_tests.rs"]
pub(crate) mod review_tests;

// Iced lists the work's repositories first, then its docs directory, once each.
fn work_roots(repos: &[String], docs: Option<PathBuf>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for root in repos.iter().map(PathBuf::from).chain(docs) {
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    roots
}

impl crate::Shell {
    pub(crate) fn files_sidebar(
        &self,
        sidebar: gpui::Stateful<gpui::Div>,
        state: &crate::WorkspaceDock,
    ) -> gpui::Stateful<gpui::Div> {
        sidebar.child(
            div().flex_1().min_h_0().child(
                state.panes[&format!("workspace-{}-files", state.workspace.layout_key)].clone(),
            ),
        )
    }
}
